//! Peer side of a coordinated punch (DCUtR-style, RELATED_WORK §4), generic over `Transport`.
//!
//! Both peers dial each other's reflexive address at the same instant while their accept loops
//! run. For QUIC the Initial packets are the punch packets and quinn retransmits them; each dial
//! is its own connection, so both sides may end up with a dialed AND an accepted connection. For
//! TCP the dial is a simultaneous open from the listening port: there is only ever one connection
//! per pair (one 4-tuple), which both sides may see as "dialed", or which one side accepted.
//!
//! One rule covers both ([`punch`]): keep the connection DIALED BY THE LOWER PEER ID, and confirm
//! it with one HELLO in each direction on it. A HELLO on a connection means "the sender uses this
//! connection", and every HELLO on the kept connection is consumed here, so the application sees
//! a clean connection. TLS roles on TCP: lower peer id = TLS client ([`PunchTransport`]).

use crate::relay::{RelayProto, Token};
use p2ps_metrics::now_ns;
use p2ps_proto::{Msg, Role};
use p2ps_transport::quic::QuicTransport;
use p2ps_transport::tcp::TcpTransport;
use p2ps_transport::{Conn, PunchPlan, Transport};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// The punch dial and the relay dial. `tls_client` is the TLS role rule (lower peer id = TLS
/// client) for transports where a punched or relayed connection has no well-defined initiator
/// (TCP simultaneous open; TCP relay, where both sides dial the relay).
pub trait PunchTransport: Transport {
    /// Which relay the rendezvous runs for this transport ([`crate::relay`]).
    const RELAY: RelayProto;

    fn punch_connect(
        &self,
        remote: SocketAddr,
        plan: PunchPlan,
        tls_client: bool,
    ) -> impl Future<Output = io::Result<Self::Conn>> + Send;

    /// Connect to the peer through the relay session at `relay` (M100 fallback), at `plan.at_ns`.
    fn relay_connect(
        &self,
        relay: SocketAddr,
        token: Token,
        plan: PunchPlan,
        tls_client: bool,
    ) -> impl Future<Output = io::Result<Self::Conn>> + Send;
}

/// QUIC: every dial is a separate connection with its own client/server roles, so the rule is
/// not needed; plain `connect` with the plan. Through the UDP relay, the dial to the relay
/// address IS the end-to-end QUIC handshake with the peer (the relay forwards datagrams
/// verbatim), and its first packets pin our relay-facing address; no token is sent.
impl PunchTransport for QuicTransport {
    const RELAY: RelayProto = RelayProto::Udp;

    async fn punch_connect(
        &self,
        remote: SocketAddr,
        plan: PunchPlan,
        _tls_client: bool,
    ) -> io::Result<Self::Conn> {
        self.connect(remote, Some(plan)).await
    }

    async fn relay_connect(
        &self,
        relay: SocketAddr,
        _token: Token,
        plan: PunchPlan,
        _tls_client: bool,
    ) -> io::Result<Self::Conn> {
        self.connect(relay, Some(plan)).await
    }
}

/// TCP: simultaneous open with the TLS role fixed by peer id; through the relay, a plain dial
/// plus the session token, then TLS end-to-end with the same role rule.
impl PunchTransport for TcpTransport {
    const RELAY: RelayProto = RelayProto::Tcp;

    async fn punch_connect(
        &self,
        remote: SocketAddr,
        plan: PunchPlan,
        tls_client: bool,
    ) -> io::Result<Self::Conn> {
        self.connect_punch(remote, plan, tls_client).await
    }

    async fn relay_connect(
        &self,
        relay: SocketAddr,
        token: Token,
        plan: PunchPlan,
        tls_client: bool,
    ) -> io::Result<Self::Conn> {
        self.connect_relay(relay, &token, plan, tls_client).await
    }
}

/// Tie-break losers are closed only after this grace period, never immediately. With QUIC both
/// dials share one 4-tuple; closing the duplicate while the kept connection's handshake was still
/// completing under loss made the kept connection fail on the lower-id side in 4/60 EIM-pair
/// attempts at 5% loss (JOURNAL 2026-11-27, H4 loss5).
pub const LOSER_GRACE: Duration = Duration::from_secs(2);

fn defer_close<C: Conn>(c: Arc<C>) {
    tokio::spawn(async move {
        tokio::time::sleep(LOSER_GRACE).await;
        c.close();
    });
}

/// After the deadline, how long to wait for the dial's own give-up error (report only).
const DEADLINE_GRACE: Duration = Duration::from_millis(100);

/// How long an accepted connection may take to deliver its HELLO.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// An inbound connection whose HELLO has been read.
pub struct Inbound<C> {
    pub peer_id: u32,
    /// `listen_port` field of the HELLO (the dialer's local data port).
    pub listen_port: u16,
    /// Remote address as seen by our `accept()` (the dialer's reflexive address).
    pub addr: SocketAddr,
    pub conn: C,
}

/// The HELLO a dialer sends right after `connect` (QUIC: makes the control stream visible).
pub fn hello(peer_id: u32, listen_port: u16) -> Msg {
    Msg::Hello {
        peer_id,
        role: Role::Peer,
        listen_port,
    }
}

/// Accept connections on `t` forever, read each one's HELLO (in its own task) and forward it.
/// Connections that do not open with a HELLO within `hello_timeout` are closed.
pub fn spawn_acceptor<T: Transport>(
    t: Arc<T>,
    hello_timeout: Duration,
) -> (JoinHandle<()>, mpsc::Receiver<Inbound<T::Conn>>) {
    let (tx, rx) = mpsc::channel(64);
    let h = tokio::spawn(async move {
        while let Ok((conn, addr)) = t.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                match tokio::time::timeout(hello_timeout, conn.recv()).await {
                    Ok(Ok(Some(Msg::Hello {
                        peer_id,
                        listen_port,
                        ..
                    }))) => {
                        let _ = tx
                            .send(Inbound {
                                peer_id,
                                listen_port,
                                addr,
                                conn,
                            })
                            .await;
                    }
                    _ => conn.close(),
                }
            });
        }
    });
    (h, rx)
}

/// Tie-break: both peers keep the connection dialed by the lower peer id.
pub fn keep_dialed(me: u32, remote: u32) -> bool {
    me < remote
}

/// Event/report label for a punch outcome; a failure says a relay is needed.
pub fn method_for(ok: bool) -> &'static str {
    if ok {
        "punched"
    } else {
        "relay-needed"
    }
}

/// Label for the relay-fallback outcome.
pub fn relay_method_for(ok: bool) -> &'static str {
    if ok {
        "relayed"
    } else {
        "relay-failed"
    }
}

/// Overall attempt label: the punch result, or the relay result if a relay was tried.
pub fn overall_method(punched: bool, relay_ok: Option<bool>) -> &'static str {
    match (punched, relay_ok) {
        (true, _) => method_for(true),
        (false, None) => method_for(false),
        (false, Some(ok)) => relay_method_for(ok),
    }
}

/// Where a [`punch`]-style attempt dials.
#[derive(Clone, Copy, Debug)]
enum Via {
    /// The peer's reflexive address (hole punch). Inbound from any address is considered
    /// (an EDM peer arrives from a fresh port).
    Direct(SocketAddr),
    /// A relay session. Only inbound connections arriving from the relay address are
    /// considered, so a late direct connection from the failed punch is never kept.
    Relay(SocketAddr, Token),
}

impl Via {
    fn addr(self) -> SocketAddr {
        match self {
            Via::Direct(a) | Via::Relay(a, _) => a,
        }
    }
    fn admits(self, from: SocketAddr) -> bool {
        match self {
            Via::Direct(_) => true,
            Via::Relay(a, _) => from == a,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kept {
    Dialed,
    Accepted,
}

impl Kept {
    pub fn name(self) -> &'static str {
        match self {
            Kept::Dialed => "dialed",
            Kept::Accepted => "accepted",
        }
    }
}

pub struct PunchOutcome<C> {
    /// The single connection kept after the tie-break; `None` = punch failed.
    pub conn: Option<C>,
    pub kept: Option<Kept>,
    /// `at_ns` .. first usable connection to the remote (dialed or accepted) on success;
    /// `at_ns` .. give-up on failure.
    pub elapsed_ns: u64,
    /// A duplicate (the tie-break loser) was established and closed here.
    pub closed_duplicate: bool,
    /// Dial error, if the dial failed before the deadline.
    pub dial_error: Option<String>,
    /// Remote address of the kept connection: the dialed address, or the source address our
    /// `accept()` saw (then a check of the remote's mapping against its reflexive address).
    pub remote_seen: Option<SocketAddr>,
}

/// Read the next message on `c`; it must be `remote_id`'s HELLO.
async fn expect_hello<C: Conn>(c: &C, remote_id: u32) -> io::Result<()> {
    match c.recv().await? {
        Some(Msg::Hello { peer_id, .. }) if peer_id == remote_id => Ok(()),
        Some(_) => Err(io::Error::other(format!(
            "expected HELLO from {remote_id} first"
        ))),
        None => Err(io::Error::other("connection closed before HELLO")),
    }
}

fn mark(t: &AtomicU64) {
    let _ = t.compare_exchange(0, now_ns(), Relaxed, Relaxed);
}

/// Punch towards `remote_id` at `remote` per `plan`. `inbound` must be fed by an acceptor on the
/// same transport ([`spawn_acceptor`]); inbound connections from other peers are closed.
///
/// Lower id L decides, higher id H follows ([`keep_dialed`]):
/// - L keeps its dialed connection, or, only if that dial failed, the connection accepted from
///   H. L sends its HELLO only on the connection it keeps.
/// - H keeps the first connection on which L's HELLO arrives: one accepted from L, or H's own
///   dialed one (TCP simultaneous open, or L's fallback). H dials and sends HELLO as well.
/// - Every kept connection carries exactly one HELLO each way; the side that did not dial a
///   kept connection replies with a HELLO on it. L only reports success once H's HELLO arrived
///   on the kept connection (confirmation), H once L's did.
///
/// Gives up at `at_ns + timeout_ms`. Known edge: if L's confirmation arrives within a few ms of
/// the deadline, H may succeed and L fail.
pub async fn punch<T: PunchTransport>(
    t: &T,
    me: u32,
    remote_id: u32,
    remote: SocketAddr,
    plan: PunchPlan,
    inbound: &mut mpsc::Receiver<Inbound<T::Conn>>,
) -> PunchOutcome<T::Conn> {
    punch_via(t, me, remote_id, Via::Direct(remote), plan, inbound).await
}

/// Connect to `remote_id` through the relay session at `relay` (M100 fallback), with exactly
/// the [`punch`] rules (tie-break, HELLO confirmation, LOSER_GRACE, TLS role = lower id client).
///
/// QUIC over the UDP relay: both peers dial the relay address at `plan.at_ns`. Each dial is an
/// end-to-end handshake with the other peer, and the first packets of each also pin that peer's
/// relay-facing address (and open its NAT mapping towards the relay). The relay forwards every
/// datagram, so each side also receives the other's dial as an inbound connection from the relay
/// address: two connections over one path, as with an EIM/EIM punch, resolved by the same
/// tie-break (the lower id's dial is kept, the other closed after [`LOSER_GRACE`]).
/// TCP over the splice relay: both dial the relay, which joins the two legs into one byte
/// stream; each side sees exactly one "dialed" connection, TLS client = lower id.
/// Inbound connections not from `relay` are closed. `elapsed_ns` counts from `plan.at_ns`.
pub async fn punch_relayed<T: PunchTransport>(
    t: &T,
    me: u32,
    remote_id: u32,
    relay: SocketAddr,
    token: Token,
    plan: PunchPlan,
    inbound: &mut mpsc::Receiver<Inbound<T::Conn>>,
) -> PunchOutcome<T::Conn> {
    punch_via(t, me, remote_id, Via::Relay(relay, token), plan, inbound).await
}

async fn punch_via<T: PunchTransport>(
    t: &T,
    me: u32,
    remote_id: u32,
    via: Via,
    plan: PunchPlan,
    inbound: &mut mpsc::Receiver<Inbound<T::Conn>>,
) -> PunchOutcome<T::Conn> {
    let remote = via.addr();
    let deadline_ns = plan.at_ns + plan.timeout_ms * 1_000_000;
    let deadline =
        tokio::time::Instant::now() + Duration::from_nanos(deadline_ns.saturating_sub(now_ns()));
    let port = t.local_addr().port();
    let lower = keep_dialed(me, remote_id);
    let (first_ns, dial_up) = (AtomicU64::new(0), AtomicBool::new(false));
    // The dialed connection is published here as soon as it is up, so a tie-break loser can be
    // closed after LOSER_GRACE instead of being dropped with this future.
    let dialed_slot: std::sync::Mutex<Option<Arc<T::Conn>>> = std::sync::Mutex::new(None);
    let dial = async {
        let c = match via {
            Via::Direct(a) => t.punch_connect(a, plan, lower).await?,
            Via::Relay(a, tok) => t.relay_connect(a, tok, plan, lower).await?,
        };
        let c = Arc::new(c);
        mark(&first_ns);
        dial_up.store(true, Relaxed);
        *dialed_slot.lock().unwrap() = Some(c.clone());
        c.send_ctrl(&hello(me, port)).await?;
        expect_hello(&*c, remote_id).await?;
        Ok::<_, io::Error>(c)
    };
    tokio::pin!(dial);
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);

    let mut accepted: Option<(T::Conn, SocketAddr)> = None; // L only: fallback
    let mut dialed_kept: Option<Arc<T::Conn>> = None;
    let (mut dial_done, mut dial_error) = (false, None);
    let mut chosen: Option<(T::Conn, Kept, SocketAddr)> = None;
    loop {
        if lower && dial_done && accepted.is_some() {
            if now_ns() >= deadline_ns {
                break; // too late to adopt it; closed after LOSER_GRACE below
            }
            if let Some((c, addr)) = accepted.take() {
                match c.send_ctrl(&hello(me, port)).await {
                    Ok(()) => chosen = Some((c, Kept::Accepted, addr)),
                    Err(e) => {
                        let d = dial_error.take().unwrap_or_default();
                        dial_error = Some(format!("{d}; reply HELLO on accepted: {e}"));
                    }
                }
                break;
            }
        }
        // The deadline is enforced on every completion, not only by `sleep`: tokio timers fire
        // up to ~1 ms late, and a connection completing in that slop on one side only would
        // make the two sides disagree (one punched, one giving up). Decisive with a zero
        // timeout on loopback (JOURNAL 2026-11-27, NAT streaming runs).
        let late = || now_ns() >= deadline_ns;
        tokio::select! {
            r = &mut dial, if !dial_done => {
                dial_done = true;
                match r {
                    // Still in the slot: closed after LOSER_GRACE below.
                    Ok(_) if late() => {
                        dial_error = Some("connected after the deadline".into());
                        break;
                    }
                    Ok(c) => {
                        dialed_kept = Some(c);
                        break;
                    }
                    Err(e) => dial_error = Some(e.to_string()),
                }
            }
            Some(i) = inbound.recv() => {
                if i.peer_id != remote_id || accepted.is_some() || !via.admits(i.addr) {
                    i.conn.close();
                    continue;
                }
                if late() {
                    defer_close(Arc::new(i.conn));
                    break;
                }
                mark(&first_ns);
                if lower {
                    accepted = Some((i.conn, i.addr));
                } else if i.conn.send_ctrl(&hello(me, port)).await.is_ok() {
                    chosen = Some((i.conn, Kept::Accepted, i.addr));
                    break;
                } else {
                    i.conn.close();
                }
            }
            _ = &mut sleep => break,
        }
    }
    if chosen.is_none() && !dial_done {
        // The transport gives up at the same deadline: collect its error for the report (a
        // connection completing in this grace period is not used).
        dial_error = Some(
            match tokio::time::timeout(DEADLINE_GRACE, &mut dial).await {
                Ok(Err(e)) => e.to_string(),
                _ => "dial still pending at deadline".into(),
            },
        );
    }
    // A completed dial future holds no reference; take the slot's, then unwrap the kept one.
    let slot = dialed_slot.lock().unwrap().take();
    if let Some(c) = dialed_kept {
        drop(slot);
        match Arc::try_unwrap(c) {
            Ok(c) => chosen = Some((c, Kept::Dialed, remote)),
            Err(_) => unreachable!("dial future dropped; no other references"),
        }
    } else if let Some(c) = slot {
        // Dialed connection is a tie-break loser (or unconfirmed): close it after a grace period.
        defer_close(c);
    }
    // Losers: an unused accepted connection is also closed after the grace period.
    let closed_duplicate = match &chosen {
        Some((_, Kept::Dialed, _)) => accepted.is_some(),
        Some((_, Kept::Accepted, _)) => dial_up.load(Relaxed),
        None => false,
    };
    if let Some((c, _)) = accepted {
        defer_close(Arc::new(c));
    }
    let first = first_ns.load(Relaxed);
    let end = if chosen.is_some() && first > 0 {
        first
    } else {
        now_ns()
    };
    let (conn, kept, remote_seen) = match chosen {
        Some((c, k, a)) => (Some(c), Some(k), Some(a)),
        None => (None, None, None),
    };
    PunchOutcome {
        conn,
        kept,
        elapsed_ns: end.saturating_sub(plan.at_ns),
        closed_duplicate,
        dial_error,
        remote_seen,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tie_break_is_antisymmetric() {
        assert!(keep_dialed(1, 2));
        assert!(!keep_dialed(2, 1));
        for (a, b) in [(0, 7), (9, 3), (5, 6)] {
            assert_ne!(keep_dialed(a, b), keep_dialed(b, a));
        }
    }

    #[test]
    fn via_filters_inbound_only_for_relay() {
        let r: SocketAddr = "10.0.0.10:9000".parse().unwrap();
        let other: SocketAddr = "10.0.0.11:5000".parse().unwrap();
        assert!(Via::Direct(r).admits(other));
        assert!(Via::Relay(r, [0; 16]).admits(r));
        assert!(!Via::Relay(r, [0; 16]).admits(other));
        assert_eq!(Via::Relay(r, [0; 16]).addr(), r);
    }

    #[test]
    fn labels() {
        assert_eq!(method_for(true), "punched");
        assert_eq!(method_for(false), "relay-needed");
        assert_eq!(relay_method_for(true), "relayed");
        assert_eq!(relay_method_for(false), "relay-failed");
        assert_eq!(overall_method(true, None), "punched");
        assert_eq!(overall_method(true, Some(false)), "punched");
        assert_eq!(overall_method(false, None), "relay-needed");
        assert_eq!(overall_method(false, Some(true)), "relayed");
        assert_eq!(overall_method(false, Some(false)), "relay-failed");
        assert_eq!(Kept::Dialed.name(), "dialed");
        assert_eq!(Kept::Accepted.name(), "accepted");
        assert_eq!(
            hello(3, 9),
            Msg::Hello {
                peer_id: 3,
                role: Role::Peer,
                listen_port: 9
            }
        );
    }
}
