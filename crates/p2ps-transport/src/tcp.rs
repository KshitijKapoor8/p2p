//! TLS 1.3 over TCP arm (NODELAY, fixed socket buffers) (DESIGN §4).
//!
//! Every message (control and chunk) is framed sequentially on one TLS stream; `prio` is ignored.
//! Congestion control is the netns sysctl, not set here; see [`tcp_cc_name`].
//!
//! Hole punching (M100) is a TCP simultaneous open from the listening port, see
//! [`TcpTransport::connect_punch`]. With a punch, "who called connect" no longer says who is the
//! TLS client (both did, or the peer's SYN reached our listener), so the TLS role is passed in by
//! the caller (rule used by `p2ps-rendezvous`: lower peer id = TLS client) and is also applied to
//! an inbound connection from the punch target, or from another port of the target's IP if every
//! registered target on that IP has the same role (EDM NAT remapped the source port).
//!
//! Relay fallback (M100): [`TcpTransport::connect_relay`] dials a splice relay, writes a session
//! token, and runs TLS end-to-end through it with the same explicit role rule.

use crate::common::{inbox, instant_at, pump, wait_punch, Inbox, Stats, ALPN};
use crate::{
    tls, Conn, ConnStats, PunchPlan, TlsMaterial, Transport, TransportConfig, TransportKind,
};
use p2ps_metrics::now_ns;
use p2ps_proto::{write_frame, Chunk, Msg};
use rustls::pki_types::ServerName;
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, WriteHalf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Mutex, Notify};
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

/// Pause between simultaneous-open attempts after a refused/unreachable connect.
pub const PUNCH_RETRY: Duration = Duration::from_millis(200);

/// Connect errors after which a punch retries with a fresh socket on the same port: the peer's
/// side is not open yet (RST, ICMP unreachable) or a SYN timed out.
pub(crate) fn punch_retryable(e: &io::Error) -> bool {
    use io::ErrorKind::*;
    matches!(
        e.kind(),
        ConnectionRefused | ConnectionReset | TimedOut | HostUnreachable | NetworkUnreachable
    )
}

/// TLS roles of in-progress punches, keyed by the punch target's address; consulted by `accept`.
#[derive(Default)]
struct PunchRoles {
    /// remote -> (we are TLS client, entry valid until this CLOCK_MONOTONIC ns).
    roles: std::sync::Mutex<HashMap<SocketAddr, (bool, u64)>>,
    changed: Notify,
}

impl PunchRoles {
    fn set(&self, remote: SocketAddr, tls_client: bool, until_ns: u64) {
        let now = now_ns();
        let mut m = self.roles.lock().unwrap();
        m.retain(|_, (_, until)| *until > now);
        m.insert(remote, (tls_client, until_ns));
        drop(m);
        self.changed.notify_waiters();
    }

    /// Registered role for `remote`: the exact (ip, port) entry if live; otherwise the role of
    /// the live entries for `remote`'s IP if they all agree (an EDM NAT remapped the peer's
    /// source port, so its SYN arrives from a port we never registered); otherwise `None` (the
    /// peek path). Without the IP fallback both TLS ends wait for each other's first flight
    /// (JOURNAL 2026-11-28, punch tie-break v2).
    fn get(&self, remote: SocketAddr) -> Option<bool> {
        let now = now_ns();
        let m = self.roles.lock().unwrap();
        if let Some((c, _)) = m.get(&remote).filter(|(_, u)| *u > now) {
            return Some(*c);
        }
        let mut same_ip = m
            .iter()
            .filter(|(a, (_, u))| a.ip() == remote.ip() && *u > now)
            .map(|(_, (c, _))| *c);
        let first = same_ip.next()?;
        same_ip.all(|c| c == first).then_some(first)
    }

    /// TLS role for an accepted connection: the registered punch role if any ([`Self::get`],
    /// with its IP fallback); otherwise server
    /// as soon as the remote sends something (its ClientHello: the normal, non-punch case), or
    /// client if a punch to `remote` registering us as client starts first.
    async fn accept_role(&self, tcp: &TcpStream, remote: SocketAddr) -> bool {
        loop {
            let n = self.changed.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if let Some(c) = self.get(remote) {
                return c;
            }
            let mut b = [0u8; 1];
            tokio::select! {
                _ = tcp.peek(&mut b) => return false,
                _ = n => {}
            }
        }
    }
}

pub struct TcpTransport {
    listener: TcpListener,
    local: SocketAddr,
    sock_buf: usize,
    acceptor: TlsAcceptor,
    connector: TlsConnector,
    punch_roles: PunchRoles,
}

impl TcpTransport {
    /// TLS handshake on an established TCP connection in the given role.
    async fn tls(&self, tcp: TcpStream, client: bool) -> io::Result<TlsStream<TcpStream>> {
        Ok(if client {
            let name = ServerName::try_from(tls::SERVER_NAME).map_err(io::Error::other)?;
            self.connector.connect(name, tcp).await?.into()
        } else {
            self.acceptor.accept(tcp).await?.into()
        })
    }

    /// Simultaneous open towards `remote` from our listening port, retrying with a fresh socket
    /// every [`PUNCH_RETRY`] on [`punch_retryable`] errors. Returns the stream and the start time
    /// of the successful connect. `last` receives the latest retryable error.
    async fn open_from_port(
        &self,
        remote: SocketAddr,
        last: &mut Option<io::Error>,
    ) -> io::Result<(TcpStream, u64)> {
        loop {
            let t0 = now_ns();
            let s = tcp_socket(self.local, self.sock_buf)?;
            s.bind(self.local)?;
            match s.connect(remote).await {
                Ok(c) => return Ok((c, t0)),
                Err(e) if punch_retryable(&e) => {
                    *last = Some(e);
                    tokio::time::sleep(PUNCH_RETRY).await;
                }
                // AddrNotAvailable here = the 4-tuple is taken: the peer's SYN reached our
                // listener first, so the connection arrives via `accept` instead.
                Err(e) => return Err(e),
            }
        }
    }

    /// Hole punch by TCP simultaneous open (M100). Waits until `plan.at_ns`, then connects from
    /// the listening port P to `remote` (the peer does the same towards our reflexive address).
    /// Without a NAT, or once the peer's NAT mapping exists, the SYNs cross (or one reaches the
    /// peer's listener) and both sides end up with the same single connection. Gives up with
    /// `TimedOut` at `at_ns + timeout_ms`.
    ///
    /// `tls_client` fixes our TLS role on this connection regardless of who sent the first SYN;
    /// both sides must pass opposite values. The role is also remembered until the deadline for
    /// an inbound connection from `remote` (see [`Transport::accept`]).
    /// `handshake_ns` = start of the successful connect() .. TLS finished.
    pub async fn connect_punch(
        &self,
        remote: SocketAddr,
        plan: PunchPlan,
        tls_client: bool,
    ) -> io::Result<TcpConn> {
        let deadline_ns = plan.at_ns + plan.timeout_ms * 1_000_000;
        self.punch_roles.set(remote, tls_client, deadline_ns);
        wait_punch(Some(plan)).await;
        let deadline = instant_at(deadline_ns);
        let mut last = None;
        let opened =
            tokio::time::timeout_at(deadline, self.open_from_port(remote, &mut last)).await;
        let (tcp, t0) = match opened {
            Ok(r) => r?,
            Err(_) => {
                let last = last.map_or("none".into(), |e| e.to_string());
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("tcp punch: no connection by deadline (last error: {last})"),
                ));
            }
        };
        let s = tokio::time::timeout_at(deadline, self.tls(tcp, tls_client))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tcp punch: TLS by deadline"))??;
        Ok(TcpConn::new(s, now_ns() - t0))
    }

    /// Connect through a TCP splice relay (M100 fallback): at `plan.at_ns`, open a TCP connection
    /// to `relay` from our listening port (ephemeral if that 4-tuple is taken), write `token`
    /// (relay framing that the relay consumes; not counted in [`ConnStats`]), then run TLS
    /// end-to-end with the peer in the given role. The relay only splices bytes, so the TLS
    /// handshake completes once the peer has also arrived. Gives up with `TimedOut` at
    /// `at_ns + timeout_ms`. `handshake_ns` = start of the connect() .. TLS finished.
    pub async fn connect_relay(
        &self,
        relay: SocketAddr,
        token: &[u8],
        plan: PunchPlan,
        tls_client: bool,
    ) -> io::Result<TcpConn> {
        let deadline = instant_at(plan.at_ns + plan.timeout_ms * 1_000_000);
        wait_punch(Some(plan)).await;
        let t0 = now_ns();
        let open = async {
            let mut tcp = self.dial(relay).await?;
            tcp.write_all(token).await?;
            self.tls(tcp, tls_client).await
        };
        let s = tokio::time::timeout_at(deadline, open)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tcp relay: TLS by deadline"))??;
        Ok(TcpConn::new(s, now_ns() - t0))
    }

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
            punch_roles: PunchRoles::default(),
        })
    }

    /// `punch = Some(plan)`: simultaneous open as TLS client, i.e.
    /// [`TcpTransport::connect_punch`]`(remote, plan, true)`; use that directly to choose the role.
    async fn connect(&self, remote: SocketAddr, punch: Option<PunchPlan>) -> io::Result<TcpConn> {
        if let Some(plan) = punch {
            return self.connect_punch(remote, plan, true).await;
        }
        let t0 = now_ns();
        let tcp = self.dial(remote).await?;
        let s = self.tls(tcp, true).await?;
        Ok(TcpConn::new(s, now_ns() - t0))
    }

    /// Next inbound connection; `handshake_ns` = TCP accept .. TLS finished. TLS server unless
    /// a punch to the remote registered us as TLS client ([`TcpTransport::connect_punch`]).
    async fn accept(&self) -> io::Result<(TcpConn, SocketAddr)> {
        loop {
            let (tcp, remote) = self.listener.accept().await?;
            let t0 = now_ns();
            tcp.set_nodelay(true)?;
            let client = self.punch_roles.accept_role(&tcp, remote).await;
            match self.tls(tcp, client).await {
                Ok(s) => return Ok((TcpConn::new(s, now_ns() - t0), remote)),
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

    fn tcp_cfg() -> TransportConfig {
        TransportConfig {
            kind: TransportKind::Tcp,
            ..Default::default()
        }
    }

    async fn bind(tls: &TlsMaterial) -> Arc<TcpTransport> {
        let lo = "127.0.0.1:0".parse().unwrap();
        Arc::new(
            TcpTransport::bind(lo, tcp_cfg(), tls.clone())
                .await
                .unwrap(),
        )
    }

    fn plan(lead_ms: u64, timeout_ms: u64) -> PunchPlan {
        PunchPlan {
            at_ns: now_ns() + lead_ms * 1_000_000,
            timeout_ms,
        }
    }

    /// The one connection a side ends up with: its own dial, else its first accepted one.
    async fn one_conn(t: Arc<TcpTransport>, remote: SocketAddr, p: PunchPlan, c: bool) -> TcpConn {
        let acc = {
            let t = t.clone();
            async move { t.accept().await.map(|(c, _)| c) }
        };
        tokio::pin!(acc);
        tokio::select! {
            r = t.connect_punch(remote, p, c) => match r {
                Ok(c) => c,
                Err(_) => acc.await.unwrap(), // tuple taken by the inbound connection
            },
            r = &mut acc => r.unwrap(),
        }
    }

    #[test]
    fn retryable_errors() {
        use io::ErrorKind::*;
        for k in [
            ConnectionRefused,
            TimedOut,
            HostUnreachable,
            ConnectionReset,
        ] {
            assert!(punch_retryable(&io::Error::from(k)), "{k:?}");
        }
        for k in [AddrNotAvailable, AddrInUse, PermissionDenied, InvalidData] {
            assert!(!punch_retryable(&io::Error::from(k)), "{k:?}");
        }
    }

    #[test]
    fn roles_expire_and_overwrite() {
        let r = PunchRoles::default();
        let a: SocketAddr = "10.0.0.1:5".parse().unwrap();
        let b: SocketAddr = "10.0.0.2:5".parse().unwrap();
        assert_eq!(r.get(a), None);
        r.set(a, true, now_ns() + 1_000_000_000);
        r.set(b, false, now_ns().saturating_sub(1));
        assert_eq!(r.get(a), Some(true));
        assert_eq!(r.get(b), None, "expired");
        r.set(a, false, now_ns() + 1_000_000_000);
        assert_eq!(r.get(a), Some(false));
    }

    /// T9: an unregistered port of a registered IP gets that IP's role if it is unambiguous.
    #[test]
    fn roles_ip_fallback() {
        let r = PunchRoles::default();
        let live = now_ns() + 1_000_000_000;
        let at = |s: &str| -> SocketAddr { s.parse().unwrap() };
        r.set(at("10.0.0.1:5"), true, live);
        assert_eq!(r.get(at("10.0.0.1:6")), Some(true), "IP fallback");
        assert_eq!(r.get(at("10.0.0.2:5")), None, "other IP: peek path");
        // A second live entry for the IP with the opposite role: exact still wins, the rest
        // is ambiguous.
        r.set(at("10.0.0.1:7"), false, live);
        assert_eq!(r.get(at("10.0.0.1:5")), Some(true), "exact beats fallback");
        assert_eq!(r.get(at("10.0.0.1:7")), Some(false), "exact beats fallback");
        assert_eq!(r.get(at("10.0.0.1:6")), None, "mixed roles: peek path");
        // Same role on every live entry: unambiguous again.
        r.set(at("10.0.0.1:7"), true, live);
        assert_eq!(r.get(at("10.0.0.1:6")), Some(true));
        // Expired entries are ignored, by the exact match and by the fallback.
        let r = PunchRoles::default();
        r.set(at("10.0.0.3:5"), false, now_ns().saturating_sub(1));
        r.set(at("10.0.0.3:6"), true, live);
        assert_eq!(
            r.get(at("10.0.0.3:5")),
            Some(true),
            "expired exact: fallback"
        );
        assert_eq!(
            r.get(at("10.0.0.3:9")),
            Some(true),
            "expired entry not mixed in"
        );
        let r = PunchRoles::default();
        r.set(at("10.0.0.4:5"), true, now_ns().saturating_sub(1));
        assert_eq!(r.get(at("10.0.0.4:6")), None, "only expired: peek path");
    }

    /// Both sides punch at the same instant with opposite TLS roles: one working connection each.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simultaneous_open_both_ways() {
        let tls = TlsMaterial::generate().unwrap();
        let (a, b) = (bind(&tls).await, bind(&tls).await);
        let p = plan(30, 3000);
        let (ca, cb) = tokio::join!(
            one_conn(a.clone(), b.local_addr(), p, true),
            one_conn(b.clone(), a.local_addr(), p, false),
        );
        let m = Msg::Have { sent_ns: 1, seq: 7 };
        ca.send_ctrl(&m).await.unwrap();
        assert_eq!(cb.recv().await.unwrap(), Some(m.clone()));
        cb.send_ctrl(&m).await.unwrap();
        assert_eq!(ca.recv().await.unwrap(), Some(m));
    }

    /// Nothing listens at first (RST): the punch keeps retrying from the same port and succeeds
    /// once the peer's endpoint appears.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn retries_until_peer_listens() {
        let tls = TlsMaterial::generate().unwrap();
        let a = bind(&tls).await;
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap();
        drop(free);
        let late = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let b = TcpTransport::bind(addr, tcp_cfg(), tls.clone())
                .await
                .unwrap();
            b.accept().await.unwrap()
        };
        let (ra, (cb, from)) = tokio::join!(a.connect_punch(addr, plan(10, 3000), true), late);
        let ca = ra.unwrap();
        assert_eq!(from, a.local_addr(), "dialed from the listening port");
        let m = Msg::Have { sent_ns: 1, seq: 1 };
        ca.send_ctrl(&m).await.unwrap();
        assert_eq!(cb.recv().await.unwrap(), Some(m));
    }

    #[tokio::test]
    async fn gives_up_at_deadline() {
        let tls = TlsMaterial::generate().unwrap();
        let a = bind(&tls).await;
        let dead = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let t = std::time::Instant::now();
        let e = a
            .connect_punch(dead, plan(10, 500), true)
            .await
            .err()
            .unwrap();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(e.to_string().contains("refused"), "{e}");
        assert!(t.elapsed() >= Duration::from_millis(500));
        assert!(t.elapsed() < Duration::from_millis(1500));
    }

    /// The peer's SYN reached our listener while we are the punch's TLS client: `accept` must
    /// play TLS client, the dialer TLS server.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn accept_uses_registered_client_role() {
        let tls = TlsMaterial::generate().unwrap();
        let (a, b) = (bind(&tls).await, bind(&tls).await);
        let p = plan(0, 3000);
        let acc = async { a.accept().await.unwrap() };
        // Register our role only after the inbound connection is waiting in accept.
        let reg = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            a.punch_roles
                .set(b.local_addr(), true, p.at_ns + 3_000_000_000);
        };
        let (rb, (ca, _), ()) = tokio::join!(b.connect_punch(a.local_addr(), p, false), acc, reg);
        let cb = rb.unwrap();
        let m = Msg::Have { sent_ns: 1, seq: 2 };
        cb.send_ctrl(&m).await.unwrap();
        assert_eq!(ca.recv().await.unwrap(), Some(m));
    }

    /// Through a minimal splice relay: each side's token arrives first and is consumed by the
    /// relay, then TLS runs end-to-end with the given roles.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn connect_relay_token_then_tls() {
        use tokio::io::AsyncReadExt;
        let tls = TlsMaterial::generate().unwrap();
        let (a, b) = (bind(&tls).await, bind(&tls).await);
        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let raddr = relay.local_addr().unwrap();
        let splice = tokio::spawn(async move {
            let mut socks = vec![];
            for _ in 0..2 {
                let (mut s, from) = relay.accept().await.unwrap();
                let mut tok = [0u8; 4];
                s.read_exact(&mut tok).await.unwrap();
                assert_eq!(&tok, b"tokn");
                socks.push((s, from));
            }
            let (mut x, fx) = socks.remove(0);
            let (mut y, fy) = socks.remove(0);
            let _ = tokio::io::copy_bidirectional(&mut x, &mut y).await;
            (fx, fy)
        });
        let p = plan(10, 3000);
        let (ra, rb) = tokio::join!(
            a.connect_relay(raddr, b"tokn", p, true),
            b.connect_relay(raddr, b"tokn", p, false),
        );
        let (ca, cb) = (ra.unwrap(), rb.unwrap());
        let m = Msg::Have { sent_ns: 1, seq: 3 };
        ca.send_ctrl(&m).await.unwrap();
        assert_eq!(cb.recv().await.unwrap(), Some(m.clone()));
        cb.send_ctrl(&m).await.unwrap();
        assert_eq!(ca.recv().await.unwrap(), Some(m));
        assert_eq!(ca.stats().ctrl_tx, cb.stats().ctrl_rx, "token not counted");
        drop((ca, cb));
        let (fx, fy) = splice.await.unwrap();
        let mut from = [fx, fy];
        from.sort();
        let mut want = [a.local_addr(), b.local_addr()];
        want.sort();
        assert_eq!(from, want, "dialed from the listening ports");
    }

    #[tokio::test]
    async fn connect_relay_times_out_without_peer() {
        let tls = TlsMaterial::generate().unwrap();
        let a = bind(&tls).await;
        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let raddr = relay.local_addr().unwrap();
        // Accepts and holds the connection but never pairs it: TLS cannot complete.
        let hold = tokio::spawn(async move {
            let s = relay.accept().await;
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(s);
        });
        let e = a.connect_relay(raddr, b"t", plan(0, 300), true).await;
        assert_eq!(e.err().unwrap().kind(), io::ErrorKind::TimedOut);
        hold.abort();
    }

    /// A peer with a different certificate is rejected (TLS authenticates the punched link).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn punch_rejects_foreign_cert() {
        let a = bind(&TlsMaterial::generate().unwrap()).await;
        let b = bind(&TlsMaterial::generate().unwrap()).await;
        let bb = b.clone();
        tokio::spawn(async move { while bb.accept().await.is_ok() {} });
        let r = a.connect_punch(b.local_addr(), plan(0, 1000), true).await;
        assert!(r.is_err());
    }
}
