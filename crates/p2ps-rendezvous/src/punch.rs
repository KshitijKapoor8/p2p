//! Peer side of a coordinated punch (DCUtR-style, RELATED_WORK §4), generic over `Transport`.
//!
//! Both peers dial each other's reflexive address at the same instant while their accept loops
//! run. For QUIC the Initial packets are the punch packets and quinn retransmits them; each dial
//! is its own connection, so both sides may end up with a dialed AND an accepted connection. For
//! TCP the dial is a simultaneous open from the listening port: there is usually one connection
//! per pair (one 4-tuple), which both sides may see as "dialed", or which one side accepted.
//!
//! Tie-break v2 (DESIGN §7, JOURNAL 2026-11-28), one rule for both ([`punch`]): the lower id L
//! commits to exactly one connection per attempt by sending its only HELLO on it ([`LowerSm`]);
//! the higher id H keeps the first connection on which L's HELLO arrives. A HELLO on a
//! connection means "the sender uses this connection", and every HELLO on the kept connection is
//! consumed here, so the application sees a clean connection. Losers are closed after
//! [`LOSER_GRACE`]. TLS roles on TCP: lower peer id = TLS client ([`PunchTransport`]).

use crate::relay::{RelayProto, Token};
use p2ps_metrics::now_ns;
use p2ps_proto::{Msg, Role};
use p2ps_transport::quic::QuicTransport;
use p2ps_transport::tcp::TcpTransport;
use p2ps_transport::{Conn, PunchPlan, Transport};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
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

/// How long L, with its own dial still pending, waits after a connection from H arrived before
/// it adopts that connection instead (tie-break v2; JOURNAL 2026-11-28 for the value).
pub const ADOPT_GRACE: Duration = Duration::from_millis(250);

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
/// Connections that do not open with a HELLO within `hello_timeout` are closed; connections
/// whose HELLO arrives after the receiver is gone are tie-break losers (closed after
/// [`LOSER_GRACE`]).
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
                        let i = Inbound {
                            peer_id,
                            listen_port,
                            addr,
                            conn,
                        };
                        if let Err(e) = tx.send(i).await {
                            defer_close(Arc::new(e.0.conn));
                        }
                    }
                    _ => conn.close(),
                }
            });
        }
    });
    (h, rx)
}

/// After an attempt: every connection still queued in (or still arriving at) `inbound` is a
/// tie-break loser, closed after [`LOSER_GRACE`]. Call once the acceptor has been stopped; the
/// task ends when the acceptor's per-connection tasks are done (at most `HELLO_TIMEOUT`).
pub fn drain_losers<C: Conn>(mut inbound: mpsc::Receiver<Inbound<C>>) {
    tokio::spawn(async move {
        while let Some(i) = inbound.recv().await {
            defer_close(Arc::new(i.conn));
        }
    });
}

/// Peer-id order: the lower id L decides the tie-break (and is the TLS client on TCP).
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
    /// `at_ns` .. kept connection confirmed on this side (the remote's HELLO read and ours sent
    /// on it); includes the adopt wait when `grace_adopt`. `None` on failure.
    pub decided_ns: Option<u64>,
    /// L adopted the accepted connection while its own dial was still pending (the adopt
    /// instant [`adopt_at`] was reached; the wait is `ADOPT_GRACE`, or less near the deadline).
    /// Always false on H and on failure.
    pub grace_adopt: bool,
    /// A duplicate (a tie-break loser) was established before the outcome and is closed here
    /// after `LOSER_GRACE`.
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

/// L's adopt instant for a connection accepted from H at `t_acc` while L's dial is pending:
/// `min(t_acc + grace, max(t_acc, deadline - grace))`. Never later than `t_acc + grace`, never
/// later than `deadline - grace` unless that is already past (then `t_acc`: adopt at once).
pub fn adopt_at(t_acc: u64, deadline: u64, grace: u64) -> u64 {
    t_acc
        .saturating_add(grace)
        .min(t_acc.max(deadline.saturating_sub(grace)))
}

/// Input to [`LowerSm`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LowerEvent {
    /// Our dial connected.
    DialUp,
    /// Our dial failed before it connected.
    DialErr,
    /// A connection from H arrived (H's HELLO on it has been read).
    Inbound,
    /// The adopt timer armed by [`LowerAction::ArmTimer`] fired.
    Timer,
    /// H's HELLO arrived on our dialed connection (after we committed to it).
    DialHello,
    /// The dialed connection failed after we committed to it (HELLO send or read).
    DialBroken,
    /// The attempt deadline passed.
    Deadline,
}

/// Output of [`LowerSm::on`]: what the driver does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LowerAction {
    /// Nothing yet.
    Wait,
    /// Hold the inbound connection that just arrived; fire `Timer` at this instant (ns).
    ArmTimer(u64),
    /// Commit to the dialed connection: send our HELLO on it. A held accepted connection is a
    /// loser.
    CommitDial,
    /// Commit to the accepted connection (the held one, or the one that just arrived): send our
    /// HELLO on it; done. `grace`: our dial is still pending and moves to a loser task.
    AdoptAccepted { grace: bool },
    /// H's HELLO arrived on our committed dial; done.
    Confirmed,
    /// The inbound connection that just arrived is a loser.
    LoseInbound,
    /// Give up; every held connection is a loser. There is no fallback after a commit.
    Fail,
}

/// States of [`LowerSm`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LowerState {
    /// No accepted connection yet; `dial_failed` once our dial errored.
    U0 {
        dial_failed: bool,
    },
    /// Dial pending, accepted connection held; adopt it at `adopt_at`.
    U1 {
        adopt_at: u64,
    },
    /// Our HELLO went out on our dial; waiting for H's.
    CommittedDial,
    Done,
    Failed,
}

/// The lower id's tie-break as a pure state machine (tie-break v2, DESIGN §7). L commits to
/// exactly one connection by sending its only HELLO on it: its dial as soon as it connects; an
/// accepted connection as soon as the dial has failed, or at [`adopt_at`] while the dial is still
/// pending. Every event at or after the deadline fails the attempt: the deadline is enforced on
/// every completion, not only by the timer (tokio timers fire up to ~1 ms late, and a connection
/// completing in that slop on one side only would make the sides disagree; JOURNAL 2026-11-27,
/// NAT streaming runs).
#[derive(Clone, Copy, Debug)]
pub struct LowerSm {
    pub state: LowerState,
    deadline_ns: u64,
    grace_ns: u64,
}

impl LowerSm {
    pub fn new(deadline_ns: u64, grace_ns: u64) -> Self {
        Self {
            state: LowerState::U0 { dial_failed: false },
            deadline_ns,
            grace_ns,
        }
    }

    /// Apply `ev`, observed at `now` (CLOCK_MONOTONIC ns).
    pub fn on(&mut self, ev: LowerEvent, now: u64) -> LowerAction {
        use LowerAction as A;
        use LowerEvent as E;
        use LowerState as S;
        if matches!(self.state, S::Done | S::Failed) {
            return if ev == E::Inbound {
                A::LoseInbound
            } else {
                A::Wait
            };
        }
        if ev == E::Deadline || now >= self.deadline_ns {
            self.state = S::Failed;
            return A::Fail;
        }
        let (next, act) = match (self.state, ev) {
            (S::U0 { dial_failed: false }, E::DialUp) => (S::CommittedDial, A::CommitDial),
            (S::U0 { dial_failed: false }, E::DialErr) => (S::U0 { dial_failed: true }, A::Wait),
            (S::U0 { dial_failed: false }, E::Inbound) => {
                let at = adopt_at(now, self.deadline_ns, self.grace_ns);
                if at <= now {
                    (S::Done, A::AdoptAccepted { grace: true })
                } else {
                    (S::U1 { adopt_at: at }, A::ArmTimer(at))
                }
            }
            (S::U0 { dial_failed: true }, E::Inbound) => {
                (S::Done, A::AdoptAccepted { grace: false })
            }
            (S::U1 { .. }, E::DialUp) => (S::CommittedDial, A::CommitDial),
            (S::U1 { .. }, E::DialErr) => (S::Done, A::AdoptAccepted { grace: false }),
            (S::U1 { .. }, E::Timer) => (S::Done, A::AdoptAccepted { grace: true }),
            (s @ (S::U1 { .. } | S::CommittedDial), E::Inbound) => (s, A::LoseInbound),
            (S::CommittedDial, E::DialHello) => (S::Done, A::Confirmed),
            (S::CommittedDial, E::DialBroken) => (S::Failed, A::Fail),
            (s, _) => (s, A::Wait),
        };
        self.state = next;
        act
    }
}

/// Punch towards `remote_id` at `remote` per `plan`. `inbound` must be fed by an acceptor on the
/// same transport ([`spawn_acceptor`]); inbound connections from other peers are closed.
///
/// Tie-break v2 (DESIGN §7):
/// - Lower id L ([`LowerSm`]) sends its only HELLO on the connection it commits to: its dial as
///   soon as it connects; or the connection accepted from H (H's HELLO read) as soon as its dial
///   has failed, or at [`adopt_at`] (`ADOPT_GRACE` after it arrived, less near the deadline)
///   while its dial is still pending. L never falls back after committing.
/// - Higher id H keeps the first connection on which L's HELLO arrives and replies with a HELLO
///   if it accepted it. H sends its own HELLO on its dial when the dial connects before H's
///   decision.
/// - Every kept connection carries exactly one HELLO each way. Losers, including dials that
///   complete after the decision (handled by a spawned task; this is why `t` is an `Arc`),
///   carry no HELLO from the deciding side and are closed [`LOSER_GRACE`] after the decision or
///   after their completion, whichever is later.
///
/// Gives up at `at_ns + timeout_ms`. A one-sided outcome is possible when L commits within about
/// 0.5 RTT of the deadline (THREATS #29).
pub async fn punch<T: PunchTransport>(
    t: &Arc<T>,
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
/// tie-break (normally L's dial is kept, the other closed after [`LOSER_GRACE`]).
/// TCP over the splice relay: both dial the relay, which joins the two legs into one byte
/// stream; each side sees exactly one "dialed" connection, TLS client = lower id.
/// Inbound connections not from `relay` are closed. `elapsed_ns` counts from `plan.at_ns`.
pub async fn punch_relayed<T: PunchTransport>(
    t: &Arc<T>,
    me: u32,
    remote_id: u32,
    relay: SocketAddr,
    token: Token,
    plan: PunchPlan,
    inbound: &mut mpsc::Receiver<Inbound<T::Conn>>,
) -> PunchOutcome<T::Conn> {
    punch_via(t, me, remote_id, Via::Relay(relay, token), plan, inbound).await
}

type DialTask<C> = JoinHandle<io::Result<C>>;
type HelloFut = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

/// Our dial as its own task, so a dial still pending at the decision can outlive the attempt.
fn spawn_dial<T: PunchTransport>(
    t: &Arc<T>,
    via: Via,
    plan: PunchPlan,
    tls_client: bool,
) -> DialTask<T::Conn> {
    let t = t.clone();
    tokio::spawn(async move {
        match via {
            Via::Direct(a) => t.punch_connect(a, plan, tls_client).await,
            Via::Relay(a, tok) => t.relay_connect(a, tok, plan, tls_client).await,
        }
    })
}

/// A dial still pending at the decision: if it connects, it is a loser (no HELLO), closed
/// `LOSER_GRACE` after its completion.
fn lose_dial<C: Conn>(h: DialTask<C>) {
    tokio::spawn(async move {
        if let Ok(Ok(c)) = h.await {
            tokio::time::sleep(LOSER_GRACE).await;
            c.close();
        }
    });
}

/// Wait for the remote's HELLO on `c` (boxed so it can sit in a `select!` across iterations).
fn hello_on<C: Conn>(c: &Arc<C>, remote_id: u32) -> HelloFut {
    let c = c.clone();
    Box::pin(async move { expect_hello(&*c, remote_id).await })
}

/// `f` if present, else never.
async fn maybe<F: Future + Unpin>(f: Option<&mut F>) -> F::Output {
    match f {
        Some(f) => f.await,
        None => std::future::pending().await,
    }
}

async fn maybe_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn instant_at(ns: u64) -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_nanos(ns.saturating_sub(now_ns()))
}

fn unwrap_kept<C>(c: Arc<C>) -> C {
    Arc::try_unwrap(c)
        .ok()
        .expect("kept connection: HELLO future dropped, no other references")
}

/// Losers are held until the decision, then closed `LOSER_GRACE` later; after the decision a
/// loser is closed `LOSER_GRACE` after it is added (its completion).
struct Losers<C: Conn> {
    held: Vec<Arc<C>>,
    decided: bool,
    count: usize,
}

impl<C: Conn> Losers<C> {
    fn new() -> Self {
        Self {
            held: Vec::new(),
            decided: false,
            count: 0,
        }
    }
    fn add(&mut self, c: Arc<C>) {
        self.count += 1;
        if self.decided {
            defer_close(c);
        } else {
            self.held.push(c);
        }
    }
    fn decide(&mut self) {
        self.decided = true;
        for c in self.held.drain(..) {
            defer_close(c);
        }
    }
}

/// Per-attempt state shared by the L and H drivers.
struct Cx<C: Conn> {
    me: u32,
    remote_id: u32,
    via: Via,
    port: u16,
    deadline_ns: u64,
    /// Our dial, while pending.
    dial: Option<DialTask<C>>,
    first_ns: u64,
    dial_error: Option<String>,
    losers: Losers<C>,
    grace_adopt: bool,
}

impl<C: Conn> Cx<C> {
    fn mark(&mut self) {
        if self.first_ns == 0 {
            self.first_ns = now_ns();
        }
    }
    fn late(&self) -> bool {
        now_ns() >= self.deadline_ns
    }
    fn hello(&self) -> Msg {
        hello(self.me, self.port)
    }
    fn admits(&self, i: &Inbound<C>) -> bool {
        i.peer_id == self.remote_id && self.via.admits(i.addr)
    }
    fn note(&mut self, what: String) {
        self.dial_error = Some(match self.dial_error.take() {
            Some(d) => format!("{d}; {what}"),
            None => what,
        });
    }
    /// Our dial finished: the connection, or `None` with the error noted.
    fn dial_result(&mut self, r: Result<io::Result<C>, tokio::task::JoinError>) -> Option<C> {
        self.dial = None;
        match r {
            Ok(Ok(c)) => Some(c),
            Ok(Err(e)) => {
                self.note(e.to_string());
                None
            }
            Err(e) => {
                self.note(format!("dial task: {e}"));
                None
            }
        }
    }
}

struct Decided<C> {
    conn: C,
    kept: Kept,
    addr: SocketAddr,
    at_ns: u64,
}

/// L's driver around [`LowerSm`].
async fn run_lower<C: Conn>(
    cx: &mut Cx<C>,
    inbound: &mut mpsc::Receiver<Inbound<C>>,
) -> Option<Decided<C>> {
    use LowerAction as A;
    use LowerEvent as E;
    let mut sm = LowerSm::new(cx.deadline_ns, ADOPT_GRACE.as_nanos() as u64);
    let deadline = tokio::time::sleep_until(instant_at(cx.deadline_ns));
    tokio::pin!(deadline);
    let mut d: Option<Arc<C>> = None;
    let mut d_hello: Option<HelloFut> = None;
    let mut accepted: Option<(C, SocketAddr)> = None;
    let mut timer: Option<tokio::time::Instant> = None;
    let mut queued: Option<LowerEvent> = None;
    loop {
        let mut fresh: Option<Inbound<C>> = None;
        let ev = match queued.take() {
            Some(e) => e,
            None => tokio::select! {
                r = maybe(cx.dial.as_mut()) => match cx.dial_result(r) {
                    Some(c) => {
                        d = Some(Arc::new(c));
                        E::DialUp
                    }
                    None => E::DialErr,
                },
                r = maybe(d_hello.as_mut()) => {
                    d_hello = None;
                    match r {
                        Ok(()) => E::DialHello,
                        Err(e) => {
                            cx.note(format!("dialed after HELLO: {e}"));
                            E::DialBroken
                        }
                    }
                }
                Some(i) = inbound.recv() => {
                    if !cx.admits(&i) {
                        i.conn.close();
                        continue;
                    }
                    fresh = Some(i);
                    E::Inbound
                }
                _ = maybe_until(timer) => {
                    timer = None;
                    E::Timer
                }
                _ = &mut deadline => E::Deadline,
            },
        };
        let act = sm.on(ev, now_ns());
        // First usable connection: a dial or an inbound that the state machine took up.
        if matches!(
            act,
            A::ArmTimer(_) | A::CommitDial | A::AdoptAccepted { .. }
        ) {
            cx.mark();
        }
        match act {
            A::Wait | A::LoseInbound => {
                if let Some(i) = fresh {
                    cx.losers.add(Arc::new(i.conn));
                }
            }
            A::ArmTimer(at) => {
                let i = fresh.expect("ArmTimer answers Inbound");
                accepted = Some((i.conn, i.addr));
                timer = Some(instant_at(at));
            }
            A::CommitDial => {
                cx.losers.decide();
                timer = None;
                if let Some((c, _)) = accepted.take() {
                    cx.losers.add(Arc::new(c));
                }
                let c = d.as_ref().expect("CommitDial answers DialUp");
                match c.send_ctrl(&cx.hello()).await {
                    Ok(()) => d_hello = Some(hello_on(c, cx.remote_id)),
                    Err(e) => {
                        cx.note(format!("HELLO on dialed: {e}"));
                        queued = Some(E::DialBroken);
                    }
                }
            }
            A::AdoptAccepted { grace } => {
                let (c, addr) = match fresh {
                    Some(i) => (i.conn, i.addr),
                    None => accepted.take().expect("held accepted connection"),
                };
                cx.grace_adopt = grace;
                cx.losers.decide();
                if let Some(h) = cx.dial.take() {
                    lose_dial(h);
                }
                return match c.send_ctrl(&cx.hello()).await {
                    Ok(()) => Some(Decided {
                        conn: c,
                        kept: Kept::Accepted,
                        addr,
                        at_ns: now_ns(),
                    }),
                    Err(e) => {
                        cx.note(format!("HELLO on accepted: {e}"));
                        c.close();
                        None
                    }
                };
            }
            A::Confirmed => {
                cx.losers.decide();
                let c = d.take().expect("Confirmed answers DialHello");
                return Some(Decided {
                    conn: unwrap_kept(c),
                    kept: Kept::Dialed,
                    addr: cx.via.addr(),
                    at_ns: now_ns(),
                });
            }
            A::Fail => {
                if ev == E::DialUp {
                    cx.note("connected after the deadline".into());
                }
                drop(d_hello);
                let held = d
                    .into_iter()
                    .chain(fresh.map(|i| Arc::new(i.conn)))
                    .chain(accepted.map(|(c, _)| Arc::new(c)));
                for c in held {
                    cx.losers.add(c);
                }
                return None;
            }
        }
    }
}

/// H's driver: keep the first connection on which L's HELLO arrives.
async fn run_higher<C: Conn>(
    cx: &mut Cx<C>,
    inbound: &mut mpsc::Receiver<Inbound<C>>,
) -> Option<Decided<C>> {
    let deadline = tokio::time::sleep_until(instant_at(cx.deadline_ns));
    tokio::pin!(deadline);
    let mut d: Option<Arc<C>> = None;
    let mut d_hello: Option<HelloFut> = None;
    loop {
        tokio::select! {
            r = maybe(cx.dial.as_mut()) => {
                let Some(c) = cx.dial_result(r) else { continue };
                let c = Arc::new(c);
                if cx.late() {
                    cx.note("connected after the deadline".into());
                    cx.losers.add(c);
                    break;
                }
                cx.mark();
                match c.send_ctrl(&cx.hello()).await {
                    Ok(()) => {
                        d_hello = Some(hello_on(&c, cx.remote_id));
                        d = Some(c);
                    }
                    Err(e) => {
                        cx.note(format!("HELLO on dialed: {e}"));
                        cx.losers.add(c);
                    }
                }
            }
            r = maybe(d_hello.as_mut()) => {
                d_hello = None;
                let c = d.take().expect("HELLO future implies a dialed connection");
                match r {
                    Ok(()) if !cx.late() => {
                        cx.losers.decide();
                        return Some(Decided {
                            conn: unwrap_kept(c),
                            kept: Kept::Dialed,
                            addr: cx.via.addr(),
                            at_ns: now_ns(),
                        });
                    }
                    Ok(()) => {
                        cx.losers.add(c);
                        break;
                    }
                    Err(e) => {
                        cx.note(format!("dialed: {e}"));
                        cx.losers.add(c);
                    }
                }
            }
            Some(i) = inbound.recv() => {
                if !cx.admits(&i) {
                    i.conn.close();
                    continue;
                }
                if cx.late() {
                    cx.losers.add(Arc::new(i.conn));
                    break;
                }
                cx.mark();
                if i.conn.send_ctrl(&cx.hello()).await.is_err() {
                    i.conn.close();
                    continue;
                }
                cx.losers.decide();
                if let Some(c) = d.take() {
                    cx.losers.add(c);
                }
                return Some(Decided {
                    conn: i.conn,
                    kept: Kept::Accepted,
                    addr: i.addr,
                    at_ns: now_ns(),
                });
            }
            _ = &mut deadline => break,
        }
    }
    drop(d_hello);
    if let Some(c) = d {
        cx.losers.add(c);
    }
    None
}

async fn punch_via<T: PunchTransport>(
    t: &Arc<T>,
    me: u32,
    remote_id: u32,
    via: Via,
    plan: PunchPlan,
    inbound: &mut mpsc::Receiver<Inbound<T::Conn>>,
) -> PunchOutcome<T::Conn> {
    let lower = keep_dialed(me, remote_id);
    let mut cx = Cx {
        me,
        remote_id,
        via,
        port: t.local_addr().port(),
        deadline_ns: plan.at_ns + plan.timeout_ms * 1_000_000,
        dial: Some(spawn_dial(t, via, plan, lower)),
        first_ns: 0,
        dial_error: None,
        losers: Losers::new(),
        grace_adopt: false,
    };
    let decided = if lower {
        run_lower(&mut cx, inbound).await
    } else {
        run_higher(&mut cx, inbound).await
    };
    if let Some(mut h) = cx.dial.take() {
        if decided.is_some() {
            lose_dial(h);
        } else {
            // The transport gives up at the same deadline: collect its error for the report (a
            // connection completing in this grace period is not used).
            match tokio::time::timeout(DEADLINE_GRACE, &mut h).await {
                Ok(Ok(Err(e))) => cx.dial_error = Some(e.to_string()),
                Ok(Ok(Ok(c))) => {
                    cx.dial_error = Some("connected after the deadline".into());
                    cx.losers.add(Arc::new(c));
                }
                Ok(Err(e)) => cx.dial_error = Some(format!("dial task: {e}")),
                Err(_) => {
                    cx.dial_error = Some("dial still pending at deadline".into());
                    lose_dial(h);
                }
            }
        }
    }
    let closed_duplicate = decided.is_some() && cx.losers.count > 0;
    cx.losers.decide();
    let end = match &decided {
        Some(_) if cx.first_ns > 0 => cx.first_ns,
        _ => now_ns(),
    };
    let (conn, kept, remote_seen, decided_ns) = match decided {
        Some(d) => (
            Some(d.conn),
            Some(d.kept),
            Some(d.addr),
            Some(d.at_ns.saturating_sub(plan.at_ns)),
        ),
        None => (None, None, None, None),
    };
    PunchOutcome {
        conn,
        kept,
        elapsed_ns: end.saturating_sub(plan.at_ns),
        decided_ns,
        grace_adopt: cx.grace_adopt && kept.is_some(),
        closed_duplicate,
        dial_error: cx.dial_error,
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

    const G: u64 = 250;
    const DL: u64 = 5_000;

    #[test]
    fn adopt_at_boundaries() {
        // Far from the deadline: t_acc + G.
        assert_eq!(adopt_at(0, DL, G), G);
        assert_eq!(adopt_at(100, DL, G), 100 + G);
        // Exactly at the boundary t_acc = deadline - 2G: still t_acc + G = deadline - G.
        assert_eq!(adopt_at(DL - 2 * G, DL, G), DL - G);
        // Within the last 2G: capped at deadline - G.
        assert_eq!(adopt_at(DL - 2 * G + 1, DL, G), DL - G);
        assert_eq!(adopt_at(DL - G - 1, DL, G), DL - G);
        // From deadline - G on: at once.
        assert_eq!(adopt_at(DL - G, DL, G), DL - G);
        assert_eq!(adopt_at(DL - 1, DL, G), DL - 1);
        // Degenerate deadlines and grace.
        assert_eq!(adopt_at(10, 100, G), 10, "deadline < G");
        assert_eq!(adopt_at(10, DL, 0), 10, "G = 0");
        assert_eq!(
            adopt_at(u64::MAX - 1, u64::MAX, G),
            u64::MAX - 1,
            "no overflow"
        );
        // Never after t_acc + G and never before t_acc.
        for t in (0..DL).step_by(37) {
            let a = adopt_at(t, DL, G);
            assert!(a >= t && a <= t + G, "{t} -> {a}");
            assert!(a <= (DL - G).max(t), "{t} -> {a}");
        }
    }

    use LowerAction as A;
    use LowerEvent as E;
    use LowerState as S;

    fn sm() -> LowerSm {
        LowerSm::new(DL, G)
    }

    /// Apply a sequence of (event, time) and return the actions.
    fn run(m: &mut LowerSm, evs: &[(LowerEvent, u64)]) -> Vec<LowerAction> {
        evs.iter().map(|&(e, t)| m.on(e, t)).collect()
    }

    #[test]
    fn sm_dial_first_then_confirmed() {
        let mut m = sm();
        let acts = run(&mut m, &[(E::DialUp, 10), (E::DialHello, 20)]);
        assert_eq!(acts, [A::CommitDial, A::Confirmed]);
        assert_eq!(m.state, S::Done);
        // Later accepted connections are losers; nothing else does anything.
        assert_eq!(m.on(E::Inbound, 30), A::LoseInbound);
        assert_eq!(m.on(E::DialUp, 30), A::Wait);
        assert_eq!(m.on(E::Deadline, DL), A::Wait);
    }

    #[test]
    fn sm_committed_dial_never_falls_back() {
        let mut m = sm();
        assert_eq!(m.on(E::DialUp, 10), A::CommitDial);
        assert_eq!(
            m.on(E::Inbound, 20),
            A::LoseInbound,
            "accepted after commit"
        );
        assert_eq!(m.on(E::Timer, 30), A::Wait);
        assert_eq!(m.on(E::DialErr, 30), A::Wait);
        assert_eq!(m.on(E::DialBroken, 40), A::Fail, "no fallback to accepted");
        assert_eq!(m.state, S::Failed);
        assert_eq!(m.on(E::Inbound, 50), A::LoseInbound);
        let mut m = sm();
        assert_eq!(m.on(E::DialUp, 10), A::CommitDial);
        assert_eq!(m.on(E::Deadline, DL), A::Fail);
        let mut m = sm();
        m.on(E::DialUp, 10);
        assert_eq!(
            m.on(E::DialHello, DL),
            A::Fail,
            "confirmation at the deadline"
        );
    }

    #[test]
    fn sm_dial_failed_then_accepted_adopts_at_once() {
        let mut m = sm();
        assert_eq!(m.on(E::DialErr, 10), A::Wait);
        assert_eq!(m.state, S::U0 { dial_failed: true });
        assert_eq!(m.on(E::Timer, 15), A::Wait, "no timer armed");
        assert_eq!(m.on(E::Inbound, 20), A::AdoptAccepted { grace: false });
        assert_eq!(m.state, S::Done);
        let mut m = sm();
        m.on(E::DialErr, 10);
        assert_eq!(m.on(E::Deadline, DL), A::Fail);
    }

    #[test]
    fn sm_accepted_first_then_dial_wins_within_grace() {
        let mut m = sm();
        assert_eq!(m.on(E::Inbound, 100), A::ArmTimer(100 + G));
        assert_eq!(m.state, S::U1 { adopt_at: 100 + G });
        assert_eq!(m.on(E::Inbound, 110), A::LoseInbound, "second accepted");
        assert_eq!(m.on(E::DialUp, 100 + G - 1), A::CommitDial);
        assert_eq!(m.state, S::CommittedDial);
        assert_eq!(m.on(E::Timer, 100 + G), A::Wait, "stale timer");
        assert_eq!(m.on(E::DialHello, 400), A::Confirmed);
    }

    #[test]
    fn sm_accepted_first_then_dial_fails() {
        let mut m = sm();
        m.on(E::Inbound, 100);
        assert_eq!(m.on(E::DialErr, 120), A::AdoptAccepted { grace: false });
        assert_eq!(m.state, S::Done);
    }

    #[test]
    fn sm_accepted_first_grace_expires() {
        let mut m = sm();
        assert_eq!(m.on(E::Inbound, 100), A::ArmTimer(350));
        assert_eq!(m.on(E::Timer, 350), A::AdoptAccepted { grace: true });
        assert_eq!(m.state, S::Done);
        assert_eq!(
            m.on(E::DialUp, 400),
            A::Wait,
            "late dial: driver's loser task"
        );
    }

    #[test]
    fn sm_accepted_in_last_grace_adopts_at_once() {
        // T7: H's connection arrives at or after deadline - G: commit at t_acc.
        for t in [DL - G, DL - G + 1, DL - 1] {
            let mut m = sm();
            assert_eq!(m.on(E::Inbound, t), A::AdoptAccepted { grace: true }, "{t}");
        }
        // Within the last 2G: the timer is capped at deadline - G.
        let mut m = sm();
        assert_eq!(m.on(E::Inbound, DL - G - 10), A::ArmTimer(DL - G));
    }

    #[test]
    fn sm_deadline_fails_every_open_state() {
        for pre in [vec![], vec![E::DialErr], vec![E::Inbound], vec![E::DialUp]] {
            for ev in [
                E::DialUp,
                E::DialErr,
                E::Inbound,
                E::Timer,
                E::DialHello,
                E::DialBroken,
                E::Deadline,
            ] {
                let mut m = sm();
                for &p in &pre {
                    m.on(p, 10);
                }
                assert_eq!(m.on(ev, DL), A::Fail, "{pre:?} then {ev:?} at the deadline");
                assert_eq!(m.state, S::Failed);
                let mut m = sm();
                for &p in &pre {
                    m.on(p, 10);
                }
                assert_eq!(m.on(E::Deadline, 20), A::Fail, "explicit deadline event");
            }
        }
    }

    /// Exhaustive over every event sequence of length <= 4 (times increasing, before the
    /// deadline): L commits at most once, and only to a connection it has.
    #[test]
    fn sm_commits_at_most_once() {
        let evs = [
            E::DialUp,
            E::DialErr,
            E::Inbound,
            E::Timer,
            E::DialHello,
            E::DialBroken,
        ];
        let mut seqs: Vec<Vec<LowerEvent>> = vec![vec![]];
        for _ in 0..4 {
            let mut next = vec![];
            for s in &seqs {
                for &e in &evs {
                    let mut s = s.clone();
                    s.push(e);
                    next.push(s);
                }
            }
            seqs.extend(next);
        }
        for s in seqs {
            let mut m = sm();
            let mut commits = 0;
            let (mut have_dial, mut dial_done, mut have_acc) = (false, false, false);
            for (i, &e) in s.iter().enumerate() {
                // Only feasible sequences: one dial outcome, at most once.
                if matches!(e, E::DialUp | E::DialErr) {
                    if dial_done {
                        continue;
                    }
                    dial_done = true;
                    have_dial = e == E::DialUp;
                }
                if e == E::Inbound {
                    have_acc = true;
                }
                match m.on(e, 10 + i as u64) {
                    A::CommitDial => {
                        commits += 1;
                        assert!(have_dial, "{s:?}");
                    }
                    A::AdoptAccepted { .. } => {
                        commits += 1;
                        assert!(have_acc, "{s:?}");
                    }
                    A::Confirmed => assert!(have_dial, "{s:?}"),
                    _ => {}
                }
            }
            assert!(commits <= 1, "{s:?}");
        }
    }
}
