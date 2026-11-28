//! quinn-based arms: QuicMulti, QuicMultiRr, QuicSingle, QuicSingleData (DESIGN §4).
//!
//! Receive side is identical for every QUIC arm: one task reads the control bidi stream and one
//! task accepts uni streams, reading each to its end in its own task. Arms differ only in where
//! `send_chunk` writes.

use crate::common::{inbox, pump, wait_punch, Inbox, Stats, Tx, ALPN};
use crate::{
    tls, Cc, Conn, ConnStats, PunchPlan, TlsMaterial, Transport, TransportConfig, TransportKind,
};
use p2ps_metrics::now_ns;
use p2ps_proto::{write_frame, Chunk, Msg};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{congestion, Connection, Endpoint, EndpointConfig, SendStream, VarInt};
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// How chunks are mapped onto streams; derived once from the [`TransportKind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChunkMode {
    /// One fresh uni stream per chunk; `prio` honoured iff `true`.
    PerStream(bool),
    /// On the control bidi stream, in call order.
    Shared,
    /// On one lazily opened uni stream, in call order.
    OneUni,
}

impl ChunkMode {
    fn of(kind: TransportKind) -> io::Result<Self> {
        match kind {
            TransportKind::QuicMulti => Ok(Self::PerStream(true)),
            TransportKind::QuicMultiRr => Ok(Self::PerStream(false)),
            TransportKind::QuicSingle => Ok(Self::Shared),
            TransportKind::QuicSingleData => Ok(Self::OneUni),
            TransportKind::Tcp => Err(io::Error::other("QuicTransport cannot run the tcp arm")),
        }
    }
}

/// Our `prio` is lower = more urgent; quinn sends higher `i32` first. Negate (saturating).
fn prio_to_quinn(prio: i32) -> i32 {
    prio.checked_neg().unwrap_or(i32::MAX)
}

fn quic_err(e: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::other(e)
}

/// quinn transport parameters per DESIGN §5.
/// Linux initial window: 10 segments x MSS 1448.
const LINUX_IW10: u64 = 14480;

fn transport_config(cfg: &TransportConfig) -> io::Result<quinn::TransportConfig> {
    let window = VarInt::from_u64(cfg.quic_window).map_err(quic_err)?;
    let mut t = quinn::TransportConfig::default();
    // Fairness (DESIGN §5): match Linux IW10 at MSS 1448 = 14480 B (quinn default is 12000 B).
    t.congestion_controller_factory(match cfg.cc {
        Cc::Cubic => {
            let mut c = congestion::CubicConfig::default();
            c.initial_window(LINUX_IW10);
            Arc::new(c)
        }
        Cc::Bbr => {
            let mut c = congestion::BbrConfig::default();
            c.initial_window(LINUX_IW10);
            Arc::new(c)
        }
        Cc::NewReno => {
            let mut c = congestion::NewRenoConfig::default();
            c.initial_window(LINUX_IW10);
            Arc::new(c)
        }
    })
    .receive_window(window)
    .stream_receive_window(window)
    .send_window(cfg.quic_window)
    .max_concurrent_uni_streams(VarInt::from_u64(cfg.max_uni_streams).map_err(quic_err)?)
    .max_concurrent_bidi_streams(4u32.into())
    .initial_mtu(cfg.quic_initial_mtu)
    // Pin the MTU: with PMTUD off quinn's black-hole detector would still drop to `min_mtu`
    // (default 1200) after loss bursts. See JOURNAL.
    .min_mtu(cfg.quic_initial_mtu)
    .mtu_discovery_config(None)
    .max_idle_timeout(Some(
        Duration::from_millis(cfg.idle_timeout_ms)
            .try_into()
            .map_err(quic_err)?,
    ))
    .keep_alive_interval(Some(Duration::from_secs(5)));
    Ok(t)
}

fn udp_socket(addr: SocketAddr, buf: usize) -> io::Result<std::net::UdpSocket> {
    let s = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    s.set_send_buffer_size(buf)?;
    s.set_recv_buffer_size(buf)?;
    s.bind(&addr.into())?;
    Ok(s.into())
}

/// One quinn endpoint (one UDP socket) acting as both server and client.
pub struct QuicTransport {
    endpoint: Endpoint,
    kind: TransportKind,
    mode: ChunkMode,
}

impl Transport for QuicTransport {
    type Conn = QuicConn;

    async fn bind(addr: SocketAddr, cfg: TransportConfig, tls: TlsMaterial) -> io::Result<Self> {
        let mode = ChunkMode::of(cfg.kind)?;
        let tc = Arc::new(transport_config(&cfg)?);
        let server_tls =
            QuicServerConfig::try_from(tls::server_config(&tls, ALPN)?).map_err(quic_err)?;
        let mut server = quinn::ServerConfig::with_crypto(Arc::new(server_tls));
        server.transport_config(tc.clone());
        let client_tls =
            QuicClientConfig::try_from(tls::client_config(&tls, ALPN)?).map_err(quic_err)?;
        let mut client = quinn::ClientConfig::new(Arc::new(client_tls));
        client.transport_config(tc);
        let mut endpoint = Endpoint::new(
            EndpointConfig::default(),
            Some(server),
            udp_socket(addr, cfg.sock_buf)?,
            Arc::new(quinn::TokioRuntime),
        )?;
        endpoint.set_default_client_config(client);
        Ok(Self {
            endpoint,
            kind: cfg.kind,
            mode,
        })
    }

    /// Dial and open the control bidi stream. The stream only becomes visible to the peer once
    /// bytes are written on it, so the caller must send its first control message (HELLO) right
    /// after dialing; the peer's [`Transport::accept`] resolves only then.
    async fn connect(&self, remote: SocketAddr, punch: Option<PunchPlan>) -> io::Result<QuicConn> {
        wait_punch(punch).await;
        let t0 = now_ns();
        let conn = self
            .endpoint
            .connect(remote, tls::SERVER_NAME)
            .map_err(quic_err)?
            .await
            .map_err(quic_err)?;
        let hs = now_ns() - t0;
        let (send, recv) = conn.open_bi().await.map_err(quic_err)?;
        Ok(QuicConn::new(conn, send, recv, self.mode, hs))
    }

    /// Next inbound connection. Resolves after the handshake AND after the dialer's control
    /// stream has delivered its first bytes (see [`QuicTransport::connect`]). `handshake_ns`
    /// covers Incoming..established only, not the wait for the control stream.
    async fn accept(&self) -> io::Result<(QuicConn, SocketAddr)> {
        loop {
            let incoming = self
                .endpoint
                .accept()
                .await
                .ok_or_else(|| io::Error::other("endpoint closed"))?;
            let t0 = now_ns();
            let Ok(conn) = incoming.await else {
                continue; // failed handshake (e.g. bad cert): wait for the next one
            };
            let hs = now_ns() - t0;
            let Ok((send, recv)) = conn.accept_bi().await else {
                continue;
            };
            let remote = conn.remote_address();
            return Ok((QuicConn::new(conn, send, recv, self.mode, hs), remote));
        }
    }

    fn local_addr(&self) -> SocketAddr {
        self.endpoint
            .local_addr()
            .expect("bound UDP socket has an address")
    }

    fn kind(&self) -> TransportKind {
        self.kind
    }
}

/// One QUIC connection to a neighbor.
pub struct QuicConn {
    conn: Connection,
    mode: ChunkMode,
    ctrl: Mutex<SendStream>,
    /// `ChunkMode::OneUni` only: the chunk stream, opened on first use.
    data: Mutex<Option<SendStream>>,
    inbox: Inbox,
    stats: Arc<Stats>,
}

impl QuicConn {
    fn new(
        conn: Connection,
        send: SendStream,
        recv: quinn::RecvStream,
        mode: ChunkMode,
        hs: u64,
    ) -> Self {
        let stats = Arc::new(Stats::with_handshake(hs));
        let (tx, inbox) = inbox();
        tokio::spawn({
            let (tx, stats) = (tx.clone(), stats.clone());
            async move { pump(recv, tx, &stats).await }
        });
        tokio::spawn(accept_uni_loop(conn.clone(), tx, stats.clone()));
        Self {
            conn,
            mode,
            ctrl: Mutex::new(send),
            data: Mutex::new(None),
            inbox,
            stats,
        }
    }

    async fn write_on(&self, s: &Mutex<SendStream>, m: &Msg) -> io::Result<()> {
        let n = write_frame(&mut *s.lock().await, m).await?;
        self.stats.tx(m.is_data(), n);
        Ok(())
    }
}

/// Accept peer-opened uni streams until the connection ends; read each one concurrently.
async fn accept_uni_loop(conn: Connection, tx: Tx, stats: Arc<Stats>) {
    while let Ok(recv) = conn.accept_uni().await {
        let (tx, stats) = (tx.clone(), stats.clone());
        tokio::spawn(async move { pump(recv, tx, &stats).await });
    }
}

impl Conn for QuicConn {
    async fn send_ctrl(&self, m: &Msg) -> io::Result<()> {
        self.write_on(&self.ctrl, m).await
    }

    async fn send_chunk(&self, c: &Chunk, prio: i32) -> io::Result<()> {
        let m = Msg::Chunk(c.clone());
        match self.mode {
            ChunkMode::Shared => self.write_on(&self.ctrl, &m).await,
            ChunkMode::PerStream(use_prio) => {
                let mut s = self.conn.open_uni().await.map_err(quic_err)?;
                s.set_priority(if use_prio { prio_to_quinn(prio) } else { 0 })
                    .map_err(quic_err)?;
                let n = write_frame(&mut s, &m).await?;
                s.finish().map_err(quic_err)?;
                self.stats.tx(true, n);
                Ok(())
            }
            ChunkMode::OneUni => {
                let mut g = self.data.lock().await;
                if g.is_none() {
                    *g = Some(self.conn.open_uni().await.map_err(quic_err)?);
                }
                let n = write_frame(g.as_mut().expect("opened above"), &m).await?;
                self.stats.tx(true, n);
                Ok(())
            }
        }
    }

    async fn recv(&self) -> io::Result<Option<Msg>> {
        self.inbox.recv().await
    }

    fn stats(&self) -> ConnStats {
        self.stats.snapshot()
    }

    fn close(&self) {
        self.conn.close(0u32.into(), b"close");
    }
}

impl Drop for QuicConn {
    /// Background tasks hold `Connection` clones, so close explicitly.
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prio_more_urgent_maps_higher() {
        assert!(prio_to_quinn(1) > prio_to_quinn(5));
        assert_eq!(prio_to_quinn(0), 0);
        assert_eq!(prio_to_quinn(i32::MIN), i32::MAX);
        assert_eq!(prio_to_quinn(i32::MAX), -i32::MAX);
    }

    #[test]
    fn chunk_mode_per_kind() {
        assert_eq!(
            ChunkMode::of(TransportKind::QuicMulti).unwrap(),
            ChunkMode::PerStream(true)
        );
        assert_eq!(
            ChunkMode::of(TransportKind::QuicMultiRr).unwrap(),
            ChunkMode::PerStream(false)
        );
        assert_eq!(
            ChunkMode::of(TransportKind::QuicSingle).unwrap(),
            ChunkMode::Shared
        );
        assert_eq!(
            ChunkMode::of(TransportKind::QuicSingleData).unwrap(),
            ChunkMode::OneUni
        );
        assert!(ChunkMode::of(TransportKind::Tcp).is_err());
    }

    #[test]
    fn transport_config_accepts_defaults() {
        assert!(transport_config(&TransportConfig::default()).is_ok());
        let bad = TransportConfig {
            quic_window: u64::MAX,
            ..Default::default()
        };
        assert!(transport_config(&bad).is_err());
    }
}
