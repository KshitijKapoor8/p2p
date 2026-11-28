//! TLS 1.3 over TCP arm (NODELAY, fixed socket buffers) (DESIGN §4).
//!
//! Every message (control and chunk) is framed sequentially on one TLS stream; `prio` is ignored.
//! Congestion control is the netns sysctl, not set here; see [`tcp_cc_name`].

use crate::common::{inbox, pump, wait_punch, Inbox, Stats, ALPN};
use crate::{
    tls, Conn, ConnStats, PunchPlan, TlsMaterial, Transport, TransportConfig, TransportKind,
};
use p2ps_metrics::now_ns;
use p2ps_proto::{write_frame, Chunk, Msg};
use rustls::pki_types::ServerName;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncWriteExt, WriteHalf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

/// Current Linux TCP congestion controller (for manifests).
pub fn tcp_cc_name() -> io::Result<String> {
    let s = std::fs::read_to_string("/proc/sys/net/ipv4/tcp_congestion_control")?;
    Ok(s.trim().to_string())
}

/// A TCP socket with SO_REUSEADDR/SO_REUSEPORT and fixed buffers, set before bind/listen/connect.
fn tcp_socket(addr: SocketAddr, buf: usize) -> io::Result<TcpSocket> {
    let s = match addr {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    s.set_reuseaddr(true)?;
    s.set_reuseport(true)?;
    s.set_send_buffer_size(buf as u32)?;
    s.set_recv_buffer_size(buf as u32)?;
    s.set_nodelay(true)?;
    Ok(s)
}

pub struct TcpTransport {
    listener: TcpListener,
    local: SocketAddr,
    sock_buf: usize,
    acceptor: TlsAcceptor,
    connector: TlsConnector,
}

impl TcpTransport {
    /// Dial from our listening port (so simultaneous open is possible later); if that port
    /// cannot be used for this 4-tuple, retry from an ephemeral port.
    async fn dial(&self, remote: SocketAddr) -> io::Result<TcpStream> {
        let s = tcp_socket(self.local, self.sock_buf)?;
        if s.bind(self.local).is_ok() {
            match s.connect(remote).await {
                Ok(c) => return Ok(c),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::AddrInUse | io::ErrorKind::AddrNotAvailable
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        tcp_socket(self.local, self.sock_buf)?.connect(remote).await
    }
}

impl Transport for TcpTransport {
    type Conn = TcpConn;

    async fn bind(addr: SocketAddr, cfg: TransportConfig, tls: TlsMaterial) -> io::Result<Self> {
        if cfg.kind != TransportKind::Tcp {
            return Err(io::Error::other("TcpTransport only runs the tcp arm"));
        }
        let s = tcp_socket(addr, cfg.sock_buf)?;
        s.bind(addr)?;
        let listener = s.listen(1024)?;
        Ok(Self {
            local: listener.local_addr()?,
            listener,
            sock_buf: cfg.sock_buf,
            acceptor: TlsAcceptor::from(Arc::new(tls::server_config(&tls, ALPN)?)),
            connector: TlsConnector::from(Arc::new(tls::client_config(&tls, ALPN)?)),
        })
    }

    async fn connect(&self, remote: SocketAddr, punch: Option<PunchPlan>) -> io::Result<TcpConn> {
        wait_punch(punch).await;
        let t0 = now_ns();
        let tcp = self.dial(remote).await?;
        let name = ServerName::try_from(tls::SERVER_NAME).map_err(io::Error::other)?;
        let s = self.connector.connect(name, tcp).await?;
        Ok(TcpConn::new(s.into(), now_ns() - t0))
    }

    /// Next inbound connection; `handshake_ns` = TCP accept .. TLS finished.
    async fn accept(&self) -> io::Result<(TcpConn, SocketAddr)> {
        loop {
            let (tcp, remote) = self.listener.accept().await?;
            let t0 = now_ns();
            tcp.set_nodelay(true)?;
            match self.acceptor.accept(tcp).await {
                Ok(s) => return Ok((TcpConn::new(s.into(), now_ns() - t0), remote)),
                Err(_) => continue, // failed handshake (e.g. bad cert): wait for the next one
            }
        }
    }

    fn local_addr(&self) -> SocketAddr {
        self.local
    }

    fn kind(&self) -> TransportKind {
        TransportKind::Tcp
    }
}

type Writer = Arc<Mutex<WriteHalf<TlsStream<TcpStream>>>>;

/// One TLS-over-TCP connection to a neighbor.
pub struct TcpConn {
    writer: Writer,
    reader: JoinHandle<()>,
    inbox: Inbox,
    stats: Arc<Stats>,
}

impl TcpConn {
    fn new(s: TlsStream<TcpStream>, hs: u64) -> Self {
        let (r, w) = tokio::io::split(s);
        let stats = Arc::new(Stats::with_handshake(hs));
        let (tx, inbox) = inbox();
        let reader = tokio::spawn({
            let stats = stats.clone();
            async move { pump(r, tx, &stats).await }
        });
        Self {
            writer: Arc::new(Mutex::new(w)),
            reader,
            inbox,
            stats,
        }
    }

    /// Whole frame written and flushed under the writer lock.
    async fn send(&self, m: &Msg) -> io::Result<()> {
        let mut w = self.writer.lock().await;
        let n = write_frame(&mut *w, m).await?;
        w.flush().await?;
        self.stats.tx(m.is_data(), n);
        Ok(())
    }
}

impl Conn for TcpConn {
    async fn send_ctrl(&self, m: &Msg) -> io::Result<()> {
        self.send(m).await
    }

    async fn send_chunk(&self, c: &Chunk, _prio: i32) -> io::Result<()> {
        self.send(&Msg::Chunk(c.clone())).await
    }

    async fn recv(&self) -> io::Result<Option<Msg>> {
        self.inbox.recv().await
    }

    fn stats(&self) -> ConnStats {
        self.stats.snapshot()
    }

    /// Stop reading and send close_notify + FIN in the background.
    fn close(&self) {
        self.reader.abort();
        let w = self.writer.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = w.lock().await.shutdown().await;
            });
        }
    }
}

impl Drop for TcpConn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cc_name_readable_on_linux() {
        if std::path::Path::new("/proc/sys/net/ipv4/tcp_congestion_control").exists() {
            assert!(!tcp_cc_name().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn bind_rejects_quic_kind() {
        let cfg = TransportConfig::default(); // QuicMulti
        let tls = TlsMaterial::generate().unwrap();
        let r = TcpTransport::bind("127.0.0.1:0".parse().unwrap(), cfg, tls).await;
        assert!(r.is_err());
    }
}
