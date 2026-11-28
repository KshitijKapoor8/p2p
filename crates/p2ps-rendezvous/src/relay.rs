//! Relay fallback (M100, M10 "relayed bytes / total"): minimal TURN-like relays run inside the
//! rendezvous process (a public node), one per (peer A, peer B, attempt) session, each on its own
//! port. Neither relay terminates TLS: QUIC and TLS-over-TCP stay end-to-end between the peers;
//! the relay only moves opaque bytes and counts them.
//!
//! - **UDP** ([`udp_session`], QUIC arms). No registration message (quinn owns the peers' data
//!   sockets): the first datagram from an address pins it as side 1, the first datagram from a
//!   second address pins side 2, and from then on datagrams are forwarded between the two
//!   addresses only. Until both are pinned, side 1's datagrams are buffered (at most
//!   [`MAX_BUFFERED`]) and flushed to side 2 when it pins. Datagrams from any third address are
//!   dropped. The session ends after `idle` without traffic (longer than quinn's 5 s keep-alive).
//! - **TCP** ([`tcp_session`], TCP arm). The relay accepts connections on the session port, reads
//!   a [`TOKEN_LEN`]-byte session token from each (relay framing, counted as `framing_bytes`, not
//!   relayed bytes), pairs the first two with the right token, and splices bytes both ways. The
//!   session ends when both directions have closed.
//!
//! Bytes are counted at the relay's sockets: UDP payloads (whole QUIC packets, without IP/UDP
//! headers) and TCP stream bytes (TLS records). Both include transport overhead on top of the
//! application bytes. "first"/"second" are the sides in pinning/pairing order; the rendezvous
//! report carries both peers' reflexive addresses to map them.

use rand::RngCore;
use serde::Serialize;
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

/// Session token length (TCP relay framing).
pub const TOKEN_LEN: usize = 16;
pub type Token = [u8; TOKEN_LEN];

/// UDP datagrams buffered from side 1 before side 2 pins (QUIC Initials and their retransmits).
pub const MAX_BUFFERED: usize = 64;

/// How long a TCP relay waits for a connection's token.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(2);

/// A copy of every relayed payload, for inspection in tests (e.g. "no plaintext visible").
pub type RelayTap = mpsc::UnboundedSender<Vec<u8>>;

/// Which relay a transport needs (see `PunchTransport::RELAY`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayProto {
    Udp,
    Tcp,
}

pub fn new_token() -> Token {
    let mut t = [0u8; TOKEN_LEN];
    rand::thread_rng().fill_bytes(&mut t);
    t
}

pub fn token_hex(t: &Token) -> String {
    t.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_token(s: &str) -> Option<Token> {
    if s.len() != 2 * TOKEN_LEN || !s.is_ascii() {
        return None;
    }
    let mut t = [0u8; TOKEN_LEN];
    for (i, b) in t.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(t)
}

/// Per-session knobs.
#[derive(Clone, Debug)]
pub struct RelayParams {
    /// UDP: end the session after this long without a datagram (once paired).
    pub idle: Duration,
    /// End the session if the second side has not arrived within this long.
    pub pair_timeout: Duration,
    pub tap: Option<RelayTap>,
}

/// Byte accounting for one relayed session (one JSON report line).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RelayStats {
    pub start_ns: u64,
    /// When the second side arrived (UDP: pinned; TCP: token read).
    pub paired_ns: Option<u64>,
    pub end_ns: u64,
    pub duration_ns: u64,
    pub first_addr: Option<SocketAddr>,
    /// Bytes received from the first side and forwarded to the second.
    pub first_bytes: u64,
    /// UDP datagrams forwarded from the first side (0 for TCP).
    pub first_dgrams: u64,
    pub second_addr: Option<SocketAddr>,
    pub second_bytes: u64,
    pub second_dgrams: u64,
    /// first_bytes + second_bytes.
    pub relayed_bytes: u64,
    /// UDP datagrams not forwarded (buffer full, third address, send error).
    pub dropped_dgrams: u64,
    pub dropped_bytes: u64,
    /// Of `dropped_dgrams`, those dropped after both sides were pinned (a relayed connection
    /// lost them: INVALID for streaming runs, DESIGN §8).
    pub dropped_after_pair: u64,
    /// Relay framing consumed by the relay (TCP tokens); not part of `relayed_bytes`.
    pub framing_bytes: u64,
    /// "idle" | "closed" | "stopped" | "unpaired".
    pub end: &'static str,
}

impl RelayStats {
    fn finish(&mut self, end: &'static str) {
        self.end_ns = p2ps_metrics::now_ns();
        self.duration_ns = self.end_ns.saturating_sub(self.start_ns);
        self.relayed_bytes = self.first_bytes + self.second_bytes;
        self.end = end;
    }

    /// Count one datagram of `n` bytes that was not forwarded.
    fn drop_dgram(&mut self, n: usize) {
        self.dropped_dgrams += 1;
        self.dropped_bytes += n as u64;
        if self.paired_ns.is_some() {
            self.dropped_after_pair += 1;
        }
    }
}

/// UDP pinning state: who is side 1 and side 2.
#[derive(Default, Debug)]
pub struct Pins {
    pub first: Option<SocketAddr>,
    pub second: Option<SocketAddr>,
}

/// What to do with a datagram from `from`.
#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    /// From side 1 while side 2 is unknown.
    Buffer,
    /// `from` just pinned as side 2: flush the buffer to it, forward this datagram to `to`.
    Paired {
        to: SocketAddr,
    },
    /// Forward to the other side.
    To {
        to: SocketAddr,
        from_first: bool,
    },
    Drop,
}

impl Pins {
    pub fn route(&mut self, from: SocketAddr) -> Route {
        match (self.first, self.second) {
            (None, _) => {
                self.first = Some(from);
                Route::Buffer
            }
            (Some(f), None) if from == f => Route::Buffer,
            (Some(f), None) => {
                self.second = Some(from);
                Route::Paired { to: f }
            }
            (Some(f), Some(s)) if from == f => Route::To {
                to: s,
                from_first: true,
            },
            (Some(f), Some(s)) if from == s => Route::To {
                to: f,
                from_first: false,
            },
            _ => Route::Drop,
        }
    }
}

/// A UDP socket on `ip`, ephemeral port, with explicit buffers (same value as the data path).
pub fn bind_udp(ip: IpAddr, sock_buf: usize) -> io::Result<UdpSocket> {
    let addr = SocketAddr::new(ip, 0);
    let s = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    s.set_send_buffer_size(sock_buf)?;
    s.set_recv_buffer_size(sock_buf)?;
    s.set_nonblocking(true)?;
    s.bind(&addr.into())?;
    UdpSocket::from_std(s.into())
}

/// A TCP listener on `ip`, ephemeral port. Buffers set on the listener are inherited by
/// accepted sockets (Linux), so both relay legs use `sock_buf` like the data path.
pub fn bind_tcp(ip: IpAddr, sock_buf: usize) -> io::Result<TcpListener> {
    let s = match ip {
        IpAddr::V4(_) => TcpSocket::new_v4()?,
        IpAddr::V6(_) => TcpSocket::new_v6()?,
    };
    s.set_send_buffer_size(sock_buf as u32)?;
    s.set_recv_buffer_size(sock_buf as u32)?;
    s.bind(SocketAddr::new(ip, 0))?;
    s.listen(16)
}

fn tap(p: &RelayParams, b: &[u8]) {
    if let Some(t) = &p.tap {
        let _ = t.send(b.to_vec());
    }
}

/// Run one UDP relay session on `sock` until idle, unpaired, or `stop`.
pub async fn udp_session(
    sock: UdpSocket,
    p: RelayParams,
    mut stop: watch::Receiver<bool>,
) -> RelayStats {
    let mut st = RelayStats {
        start_ns: p2ps_metrics::now_ns(),
        ..Default::default()
    };
    let start = tokio::time::Instant::now();
    let mut last = start;
    let mut pins = Pins::default();
    let mut pending: Vec<Vec<u8>> = Vec::new();
    let mut buf = vec![0u8; 65536];
    let end = loop {
        let paired = pins.second.is_some();
        let deadline = if paired {
            last + p.idle
        } else {
            start + p.pair_timeout
        };
        let (n, from) = tokio::select! {
            r = tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)) => match r {
                Err(_) => break if paired { "idle" } else { "unpaired" },
                Ok(Err(_)) => continue, // e.g. a stray ICMP error; keep relaying
                Ok(Ok(x)) => x,
            },
            _ = stop.changed() => break "stopped",
        };
        last = tokio::time::Instant::now();
        let d = &buf[..n];
        match pins.route(from) {
            Route::Buffer if pending.len() < MAX_BUFFERED => pending.push(d.to_vec()),
            Route::Buffer | Route::Drop => {
                st.drop_dgram(n);
            }
            Route::Paired { to } => {
                st.paired_ns = Some(p2ps_metrics::now_ns());
                (st.first_addr, st.second_addr) = (pins.first, pins.second);
                for b in pending.drain(..) {
                    forward(&sock, &b, from, true, &mut st, &p).await;
                }
                forward(&sock, d, to, false, &mut st, &p).await;
            }
            Route::To { to, from_first } => forward(&sock, d, to, from_first, &mut st, &p).await,
        }
    };
    st.first_addr = pins.first;
    st.finish(end);
    st
}

async fn forward(
    sock: &UdpSocket,
    d: &[u8],
    to: SocketAddr,
    from_first: bool,
    st: &mut RelayStats,
    p: &RelayParams,
) {
    if sock.send_to(d, to).await.is_err() {
        st.drop_dgram(d.len());
        return;
    }
    tap(p, d);
    let (b, n) = if from_first {
        (&mut st.first_bytes, &mut st.first_dgrams)
    } else {
        (&mut st.second_bytes, &mut st.second_dgrams)
    };
    *b += d.len() as u64;
    *n += 1;
}

/// Read the session token from a fresh relay connection; `Ok(true)` iff it matches.
async fn read_token(s: &mut TcpStream, token: &Token) -> io::Result<bool> {
    let mut t = [0u8; TOKEN_LEN];
    tokio::time::timeout(TOKEN_TIMEOUT, s.read_exact(&mut t))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    Ok(&t == token)
}

/// Copy `r` to `w` until EOF or error, counting bytes into `n`; then shut `w` down (FIN).
pub async fn copy_counted<R, W>(mut r: R, mut w: W, n: &AtomicU64, p: &RelayParams)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let k = match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(k) => k,
        };
        if w.write_all(&buf[..k]).await.is_err() {
            break;
        }
        n.fetch_add(k as u64, Relaxed);
        tap(p, &buf[..k]);
    }
    let _ = w.shutdown().await;
}

/// Run one TCP relay session on `l` until both directions close, unpaired, or `stop`.
pub async fn tcp_session(
    l: TcpListener,
    token: Token,
    p: RelayParams,
    mut stop: watch::Receiver<bool>,
) -> RelayStats {
    let mut st = RelayStats {
        start_ns: p2ps_metrics::now_ns(),
        ..Default::default()
    };
    let pair_deadline = tokio::time::Instant::now() + p.pair_timeout;
    let mut checks: JoinSet<(TcpStream, SocketAddr, io::Result<bool>)> = JoinSet::new();
    let mut sides: Vec<(TcpStream, SocketAddr)> = Vec::new();
    while sides.len() < 2 {
        tokio::select! {
            r = l.accept() => if let Ok((mut s, from)) = r {
                let _ = s.set_nodelay(true);
                checks.spawn(async move {
                    let ok = read_token(&mut s, &token).await;
                    (s, from, ok)
                });
            },
            Some(Ok((s, from, ok))) = checks.join_next() => {
                if ok.is_ok() {
                    st.framing_bytes += TOKEN_LEN as u64;
                }
                if matches!(ok, Ok(true)) {
                    sides.push((s, from));
                }
            }
            _ = tokio::time::sleep_until(pair_deadline) => {
                st.first_addr = sides.first().map(|s| s.1);
                st.finish("unpaired");
                return st;
            }
            _ = stop.changed() => {
                st.first_addr = sides.first().map(|s| s.1);
                st.finish("stopped");
                return st;
            }
        }
    }
    drop(l);
    st.paired_ns = Some(p2ps_metrics::now_ns());
    let (b, fb) = sides.pop().expect("two sides");
    let (a, fa) = sides.pop().expect("two sides");
    (st.first_addr, st.second_addr) = (Some(fa), Some(fb));
    let (ar, aw) = a.into_split();
    let (br, bw) = b.into_split();
    let (na, nb) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let both = async {
        tokio::join!(copy_counted(ar, bw, &na, &p), copy_counted(br, aw, &nb, &p));
    };
    let end = tokio::select! {
        _ = both => "closed",
        _ = stop.changed() => "stopped",
    };
    st.first_bytes = na.load(Relaxed);
    st.second_bytes = nb.load(Relaxed);
    st.finish(end);
    st
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(p: u16) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, 1], p))
    }

    #[test]
    fn token_hex_roundtrip() {
        let t = new_token();
        let h = token_hex(&t);
        assert_eq!(h.len(), 32);
        assert_eq!(parse_token(&h), Some(t));
        assert_ne!(new_token(), t, "random");
        assert_eq!(parse_token("00"), None);
        assert_eq!(parse_token(&"zz".repeat(16)), None);
        assert_eq!(token_hex(&[0xab; 16]), "ab".repeat(16));
    }

    #[test]
    fn pins_route() {
        let mut p = Pins::default();
        assert_eq!(p.route(a(1)), Route::Buffer);
        assert_eq!(p.route(a(1)), Route::Buffer);
        assert_eq!(p.route(a(2)), Route::Paired { to: a(1) });
        assert_eq!(
            p.route(a(1)),
            Route::To {
                to: a(2),
                from_first: true
            }
        );
        assert_eq!(
            p.route(a(2)),
            Route::To {
                to: a(1),
                from_first: false
            }
        );
        assert_eq!(p.route(a(3)), Route::Drop);
        assert_eq!((p.first, p.second), (Some(a(1)), Some(a(2))));
    }

    fn params() -> RelayParams {
        RelayParams {
            idle: Duration::from_millis(300),
            pair_timeout: Duration::from_millis(500),
            tap: None,
        }
    }

    #[test]
    fn drops_after_pair_are_counted_separately() {
        let mut s = RelayStats::default();
        s.drop_dgram(10);
        assert_eq!(
            (s.dropped_dgrams, s.dropped_bytes, s.dropped_after_pair),
            (1, 10, 0)
        );
        s.paired_ns = Some(1);
        s.drop_dgram(5);
        assert_eq!(
            (s.dropped_dgrams, s.dropped_bytes, s.dropped_after_pair),
            (2, 15, 1)
        );
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["dropped_after_pair"], 1);
    }

    #[test]
    fn stats_serialize_flat() {
        let mut s = RelayStats {
            first_bytes: 3,
            second_bytes: 4,
            ..Default::default()
        };
        s.finish("idle");
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["relayed_bytes"], 7);
        assert_eq!(v["end"], "idle");
    }

    /// Side 1's early datagrams are buffered and flushed when side 2 pins; then both ways.
    #[tokio::test]
    async fn udp_buffers_then_forwards() {
        let lo: IpAddr = [127, 0, 0, 1].into();
        let relay = bind_udp(lo, 1 << 20).unwrap();
        let raddr = relay.local_addr().unwrap();
        let (_tx, stop) = watch::channel(false);
        let sess = tokio::spawn(udp_session(relay, params(), stop));
        let x = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let y = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        x.send_to(b"x1", raddr).await.unwrap();
        x.send_to(b"x2", raddr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        y.send_to(b"y1", raddr).await.unwrap();
        let mut b = [0u8; 16];
        for want in [&b"x1"[..], b"x2"] {
            let (n, f) = y.recv_from(&mut b).await.unwrap();
            assert_eq!((&b[..n], f), (want, raddr));
        }
        let (n, _) = x.recv_from(&mut b).await.unwrap();
        assert_eq!(&b[..n], b"y1");
        x.send_to(b"x3", raddr).await.unwrap();
        let (n, _) = y.recv_from(&mut b).await.unwrap();
        assert_eq!(&b[..n], b"x3");
        let st = sess.await.unwrap();
        assert_eq!(st.end, "idle");
        assert_eq!((st.first_dgrams, st.first_bytes), (3, 6));
        assert_eq!((st.second_dgrams, st.second_bytes), (1, 2));
        assert_eq!(st.relayed_bytes, 8);
        assert_eq!(st.first_addr, Some(x.local_addr().unwrap()));
        assert_eq!(st.second_addr, Some(y.local_addr().unwrap()));
        assert!(st.paired_ns.is_some());
    }

    #[tokio::test]
    async fn udp_unpaired_and_stopped() {
        let lo: IpAddr = [127, 0, 0, 1].into();
        let (_tx, stop) = watch::channel(false);
        let st = udp_session(bind_udp(lo, 1 << 20).unwrap(), params(), stop).await;
        assert_eq!(st.end, "unpaired");
        assert!(st.duration_ns >= 500_000_000);
        let (tx, stop) = watch::channel(false);
        let sess = tokio::spawn(udp_session(bind_udp(lo, 1 << 20).unwrap(), params(), stop));
        tx.send(true).unwrap();
        assert_eq!(sess.await.unwrap().end, "stopped");
    }

    /// Wrong token is refused; the two right ones are spliced and counted without the token.
    #[tokio::test]
    async fn tcp_pairs_by_token_and_counts() {
        let lo: IpAddr = [127, 0, 0, 1].into();
        let l = bind_tcp(lo, 1 << 20).unwrap();
        let raddr = l.local_addr().unwrap();
        let tok = new_token();
        let (_tx, stop) = watch::channel(false);
        let sess = tokio::spawn(tcp_session(l, tok, params(), stop));
        let mut bad = TcpStream::connect(raddr).await.unwrap();
        bad.write_all(&[0u8; TOKEN_LEN]).await.unwrap();
        let mut x = TcpStream::connect(raddr).await.unwrap();
        x.write_all(&tok).await.unwrap();
        x.write_all(b"hello").await.unwrap();
        let mut y = TcpStream::connect(raddr).await.unwrap();
        y.write_all(&tok).await.unwrap();
        let mut b = [0u8; 5];
        y.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"hello");
        y.write_all(b"hi").await.unwrap();
        let mut b = [0u8; 2];
        x.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"hi");
        let mut rest = vec![];
        assert_eq!(bad.read_to_end(&mut rest).await.unwrap_or(0), 0, "refused");
        drop((x, y));
        let st = sess.await.unwrap();
        assert_eq!(st.end, "closed");
        assert_eq!(
            (st.first_bytes, st.second_bytes, st.relayed_bytes),
            (5, 2, 7)
        );
        assert_eq!(st.framing_bytes, 3 * TOKEN_LEN as u64);
    }

    #[tokio::test]
    async fn tcp_unpaired() {
        let lo: IpAddr = [127, 0, 0, 1].into();
        let l = bind_tcp(lo, 1 << 20).unwrap();
        let (_tx, stop) = watch::channel(false);
        let st = tcp_session(l, new_token(), params(), stop).await;
        assert_eq!(st.end, "unpaired");
        assert_eq!(st.relayed_bytes, 0);
    }
}
