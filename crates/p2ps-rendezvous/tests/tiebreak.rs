//! Punch tie-break v2 (DESIGN §7, JOURNAL 2026-11-28) on loopback, for quic-multi, quic-single
//! and tcp: blackhole decoys stand in for an unreachable direction, delay proxies for a slow one.
//! Peer 1 is the lower id L, peer 2 the higher id H. Every connection either side creates is
//! recorded by a wrapper transport ([`Rec`]), so HELLO counts and loser close times are checked
//! from the outside.
//!
//! - Blackholes. QUIC: a bound UDP socket that is never read. TCP: a `listen(0)` socket whose
//!   accept queue is filled by one parked connection, so further SYNs are dropped.
//! - Delay proxies (dialer -> acceptor direction only). QUIC: a UDP relay delaying datagrams
//!   towards the target. TCP: a splice proxy that accepts at once and connects to the target
//!   only after the delay (so the TLS handshake waits for it).

use p2ps_metrics::now_ns;
use p2ps_proto::{Chunk, Msg};
use p2ps_rendezvous::punch::{
    punch, spawn_acceptor, Kept, PunchOutcome, PunchTransport, ADOPT_GRACE, HELLO_TIMEOUT,
    LOSER_GRACE,
};
use p2ps_rendezvous::relay::{RelayProto, Token};
use p2ps_transport::{
    Conn, ConnStats, PunchPlan, TlsMaterial, Transport, TransportConfig, TransportKind,
};
use rand::{Rng, SeedableRng};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream, UdpSocket};

const LIMIT: Duration = Duration::from_secs(120);
const G: Duration = ADOPT_GRACE;
const MS: u64 = 1_000_000;

fn lo() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn cfg(kind: TransportKind) -> TransportConfig {
    TransportConfig {
        kind,
        ..Default::default()
    }
}

/// One connection created by a [`Rec`] transport.
#[derive(Default, Debug)]
struct ConnRec {
    dialed: bool,
    created_ns: u64,
    hellos: AtomicU32,
    closed_ns: AtomicU64,
}

/// Records every connection of the wrapped transport.
struct Rec<T> {
    inner: T,
    log: Mutex<Vec<Arc<ConnRec>>>,
}

struct RecConn<C> {
    inner: C,
    rec: Arc<ConnRec>,
}

impl<T> Rec<T> {
    fn wrap<C>(&self, inner: C, dialed: bool) -> RecConn<C> {
        let rec = Arc::new(ConnRec {
            dialed,
            created_ns: now_ns(),
            ..Default::default()
        });
        self.log.lock().unwrap().push(rec.clone());
        RecConn { inner, rec }
    }
    fn recs(&self) -> Vec<Arc<ConnRec>> {
        self.log.lock().unwrap().clone()
    }
    fn hellos(&self) -> u32 {
        self.recs().iter().map(|r| r.hellos.load(Relaxed)).sum()
    }
}

impl<C: Conn> Conn for RecConn<C> {
    async fn send_ctrl(&self, m: &Msg) -> io::Result<()> {
        if matches!(m, Msg::Hello { .. }) {
            self.rec.hellos.fetch_add(1, Relaxed);
        }
        self.inner.send_ctrl(m).await
    }
    async fn send_chunk(&self, c: &Chunk, prio: i32) -> io::Result<()> {
        self.inner.send_chunk(c, prio).await
    }
    async fn recv(&self) -> io::Result<Option<Msg>> {
        self.inner.recv().await
    }
    fn stats(&self) -> ConnStats {
        self.inner.stats()
    }
    fn close(&self) {
        let _ = self
            .rec
            .closed_ns
            .compare_exchange(0, now_ns(), Relaxed, Relaxed);
        self.inner.close();
    }
}

impl<T: Transport> Transport for Rec<T> {
    type Conn = RecConn<T::Conn>;

    async fn bind(addr: SocketAddr, cfg: TransportConfig, tls: TlsMaterial) -> io::Result<Self> {
        Ok(Self {
            inner: T::bind(addr, cfg, tls).await?,
            log: Mutex::new(Vec::new()),
        })
    }
    async fn connect(&self, remote: SocketAddr, p: Option<PunchPlan>) -> io::Result<Self::Conn> {
        let c = self.inner.connect(remote, p).await?;
        Ok(self.wrap(c, true))
    }
    async fn accept(&self) -> io::Result<(Self::Conn, SocketAddr)> {
        let (c, a) = self.inner.accept().await?;
        Ok((self.wrap(c, false), a))
    }
    fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr()
    }
    fn kind(&self) -> TransportKind {
        self.inner.kind()
    }
}

impl<T: PunchTransport> PunchTransport for Rec<T> {
    const RELAY: RelayProto = T::RELAY;

    async fn punch_connect(
        &self,
        remote: SocketAddr,
        plan: PunchPlan,
        tls_client: bool,
    ) -> io::Result<Self::Conn> {
        let c = self.inner.punch_connect(remote, plan, tls_client).await?;
        Ok(self.wrap(c, true))
    }
    async fn relay_connect(
        &self,
        relay: SocketAddr,
        token: Token,
        plan: PunchPlan,
        tls_client: bool,
    ) -> io::Result<Self::Conn> {
        let c = self
            .inner
            .relay_connect(relay, token, plan, tls_client)
            .await?;
        Ok(self.wrap(c, true))
    }
}

/// Keeps a blackhole alive.
#[allow(dead_code)]
enum Decoy {
    Udp(std::net::UdpSocket),
    Tcp(socket2::Socket, std::net::TcpStream),
}

/// An address that swallows the dial: it never completes and never errors.
fn blackhole(proto: RelayProto) -> (SocketAddr, Decoy) {
    match proto {
        RelayProto::Udp => {
            let s = std::net::UdpSocket::bind(lo()).unwrap();
            (s.local_addr().unwrap(), Decoy::Udp(s))
        }
        RelayProto::Tcp => {
            use socket2::{Domain, Socket, Type};
            let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            s.bind(&lo().into()).unwrap();
            s.listen(0).unwrap();
            let a = s.local_addr().unwrap().as_socket().unwrap();
            let parked = std::net::TcpStream::connect(a).unwrap();
            (a, Decoy::Tcp(s, parked))
        }
    }
}

/// QUIC: datagrams from anyone but `target` reach `target` `delay` later; the reverse direction
/// is immediate.
async fn udp_delay_proxy(target: SocketAddr, delay: Duration) -> SocketAddr {
    let s = Arc::new(UdpSocket::bind(lo()).await.unwrap());
    let addr = s.local_addr().unwrap();
    tokio::spawn(async move {
        let mut client = None;
        let mut buf = vec![0u8; 65536];
        while let Ok((n, from)) = s.recv_from(&mut buf).await {
            let d = buf[..n].to_vec();
            if from == target {
                if let Some(c) = client {
                    let _ = s.send_to(&d, c).await;
                }
            } else {
                client = Some(from);
                let s = s.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = s.send_to(&d, target).await;
                });
            }
        }
    });
    addr
}

/// TCP: accept at once, connect to `target` after `delay`, then splice.
async fn tcp_delay_proxy(target: SocketAddr, delay: Duration) -> SocketAddr {
    let l = TcpListener::bind(lo()).await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut a, _)) = l.accept().await {
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                if let Ok(mut b) = TcpStream::connect(target).await {
                    let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                }
            });
        }
    });
    addr
}

async fn delay_proxy(proto: RelayProto, target: SocketAddr, delay: Duration) -> SocketAddr {
    match proto {
        RelayProto::Udp => udp_delay_proxy(target, delay).await,
        RelayProto::Tcp => tcp_delay_proxy(target, delay).await,
    }
}

/// Where one side dials.
#[derive(Clone, Copy, Debug)]
enum Dst {
    /// The other side's real address.
    Peer,
    /// A fixed address (a blackhole, or one whose dial fails at once).
    Fixed(SocketAddr),
    /// The other side through a delay proxy.
    Delayed(Duration),
}

type Out<T> = PunchOutcome<RecConn<<T as Transport>::Conn>>;

struct Pair<T: PunchTransport> {
    l: Arc<Rec<T>>,
    h: Arc<Rec<T>>,
    ol: Out<T>,
    oh: Out<T>,
}

/// L (id 1) dials `l_dst`, H (id 2) dials `h_dst`; H calls `punch` `h_late` after `at_ns`.
async fn pair<T: PunchTransport>(
    kind: TransportKind,
    l_dst: Dst,
    h_dst: Dst,
    timeout_ms: u64,
    h_late: Duration,
) -> Pair<T> {
    pair_late(kind, l_dst, h_dst, timeout_ms, Duration::ZERO, h_late).await
}

/// [`pair`], with L calling `punch` `l_late` after `at_ns`.
async fn pair_late<T: PunchTransport>(
    kind: TransportKind,
    l_dst: Dst,
    h_dst: Dst,
    timeout_ms: u64,
    l_late: Duration,
    h_late: Duration,
) -> Pair<T> {
    let tls = TlsMaterial::generate().unwrap();
    let l = Arc::new(Rec::<T>::bind(lo(), cfg(kind), tls.clone()).await.unwrap());
    let h = Arc::new(Rec::<T>::bind(lo(), cfg(kind), tls).await.unwrap());
    let resolve = |d: Dst, peer: SocketAddr| async move {
        match d {
            Dst::Peer => peer,
            Dst::Fixed(a) => a,
            Dst::Delayed(x) => delay_proxy(T::RELAY, peer, x).await,
        }
    };
    let l_remote = resolve(l_dst, h.local_addr()).await;
    let h_remote = resolve(h_dst, l.local_addr()).await;
    let (_la, mut li) = spawn_acceptor(l.clone(), HELLO_TIMEOUT);
    let (_ha, mut hi) = spawn_acceptor(h.clone(), HELLO_TIMEOUT);
    let plan = PunchPlan {
        at_ns: now_ns() + 50 * MS,
        timeout_ms,
    };
    let (ol, oh) = tokio::join!(
        async {
            tokio::time::sleep(Duration::from_millis(50) + l_late).await;
            punch(&l, 1, 2, l_remote, plan, &mut li).await
        },
        async {
            tokio::time::sleep(Duration::from_millis(50) + h_late).await;
            punch(&h, 2, 1, h_remote, plan, &mut hi).await
        }
    );
    Pair { l, h, ol, oh }
}

fn chunk(seq: u32, len: usize) -> Chunk {
    Chunk {
        sent_ns: 1,
        seq,
        pub_ns: 2,
        hop: 0,
        payload: vec![seq as u8; len].into(),
    }
}

/// `a` and `b` are the two ends of one connection: what one sends, the other receives.
async fn same_conn<C: Conn>(a: &C, b: &C, seq: u32, len: usize) {
    for (x, y) in [(a, b), (b, a)] {
        let have = Msg::Have { sent_ns: 3, seq };
        x.send_ctrl(&have).await.unwrap();
        x.send_chunk(&chunk(seq, len), 0).await.unwrap();
        let mut got = vec![];
        while got.len() < 2 {
            let m = tokio::time::timeout(Duration::from_secs(5), y.recv())
                .await
                .expect("kept connections differ (nothing arrived)")
                .unwrap()
                .expect("conn ended");
            got.push(m);
        }
        assert!(got.contains(&have), "first app message is ours");
        assert!(got.contains(&Msg::Chunk(chunk(seq, len))));
    }
}

/// Both succeeded on the same connection, which carried exactly one HELLO from L.
async fn check_ok<T: PunchTransport>(p: &Pair<T>) {
    let (ol, oh) = (&p.ol, &p.oh);
    assert!(
        ol.conn.is_some() && oh.conn.is_some(),
        "L {:?} {:?} / H {:?} {:?}",
        ol.kept,
        ol.dial_error,
        oh.kept,
        oh.dial_error
    );
    for o in [ol, oh] {
        let d = o.decided_ns.expect("decided on success");
        assert!(d >= o.elapsed_ns, "decided {d} < elapsed {}", o.elapsed_ns);
    }
    assert!(!oh.grace_adopt, "H never adopts by grace");
    assert_eq!(p.l.hellos(), 1, "exactly one HELLO from L");
    same_conn(
        ol.conn.as_ref().unwrap(),
        oh.conn.as_ref().unwrap(),
        5,
        1000,
    )
    .await;
}

fn kept<T: PunchTransport>(o: &Out<T>) -> Option<&'static str> {
    o.kept.map(Kept::name)
}

// ---- T2 / T3: one direction blackholed ------------------------------------------------------

async fn one_way_blackholed<T: PunchTransport>(kind: TransportKind) {
    let (decoy, _keep) = blackhole(T::RELAY);
    // T2: L's dial is blackholed; only H -> L works.
    let p2 = pair::<T>(kind, Dst::Fixed(decoy), Dst::Peer, 3000, Duration::ZERO).await;
    check_ok(&p2).await;
    assert_eq!(kept::<T>(&p2.ol), Some("accepted"));
    assert_eq!(kept::<T>(&p2.oh), Some("dialed"));
    assert!(p2.ol.grace_adopt, "L adopted with its dial pending");
    let wait = p2.ol.decided_ns.unwrap() - p2.ol.elapsed_ns;
    let g = G.as_nanos() as u64;
    assert!(
        (g..=g + 50 * MS).contains(&wait),
        "decided - elapsed = {wait} ns"
    );
    // TCP: L's accepted connection came from H's listening port, which L never registered (it
    // registered the decoy): it played TLS client through the IP fallback, else the handshake
    // would have deadlocked (both TLS servers) and the punch failed.
    // T3: the mirror, H's dial blackholed; only L -> H works.
    let p3 = pair::<T>(kind, Dst::Peer, Dst::Fixed(decoy), 3000, Duration::ZERO).await;
    check_ok(&p3).await;
    assert_eq!(kept::<T>(&p3.ol), Some("dialed"));
    assert_eq!(kept::<T>(&p3.oh), Some("accepted"));
    assert!(!p3.ol.grace_adopt);
    assert_eq!(
        p2.ol.conn.is_some() && p2.oh.conn.is_some(),
        p3.ol.conn.is_some() && p3.oh.conn.is_some(),
        "order independent"
    );
}

// ---- T4: both blackholed --------------------------------------------------------------------

async fn both_blackholed<T: PunchTransport>(kind: TransportKind) {
    let (dl, _k1) = blackhole(T::RELAY);
    let (dh, _k2) = blackhole(T::RELAY);
    let t = std::time::Instant::now();
    let p = pair::<T>(kind, Dst::Fixed(dl), Dst::Fixed(dh), 800, Duration::ZERO).await;
    for o in [&p.ol, &p.oh] {
        assert!(o.conn.is_none() && o.kept.is_none() && o.decided_ns.is_none());
        assert!(!o.grace_adopt);
        assert!(o.elapsed_ns >= 800 * MS, "{}", o.elapsed_ns);
        assert!(o.elapsed_ns < 1500 * MS, "{}", o.elapsed_ns);
    }
    assert!(t.elapsed() < Duration::from_secs(3));
    assert_eq!(p.l.hellos(), 0, "L never committed");
}

// ---- T5: one direction slow -----------------------------------------------------------------

/// T5a (QUIC) / T5c (TCP): L's dial is G + 200 ms late. L adopts the accepted connection; the
/// late dial carries no HELLO and is closed at least LOSER_GRACE after it completed; the kept
/// connection still carries a 64 KB chunk both ways 3 s later.
async fn late_dial_adopts<T: PunchTransport>(kind: TransportKind) {
    let late = G + Duration::from_millis(200);
    let p = pair::<T>(kind, Dst::Delayed(late), Dst::Peer, 3000, Duration::ZERO).await;
    check_ok(&p).await;
    assert_eq!(kept::<T>(&p.ol), Some("accepted"));
    assert_eq!(kept::<T>(&p.oh), Some("dialed"));
    assert!(p.ol.grace_adopt);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let dials: Vec<_> = p.l.recs().into_iter().filter(|r| r.dialed).collect();
    assert_eq!(
        dials.len(),
        1,
        "L's late dial completed (in the loser task)"
    );
    let d = &dials[0];
    assert_eq!(d.hellos.load(Relaxed), 0, "the late dial carries no HELLO");
    let closed = d.closed_ns.load(Relaxed);
    assert!(closed > 0, "late dial closed");
    let lg = LOSER_GRACE.as_nanos() as u64;
    assert!(closed - d.created_ns >= lg, "closed after LOSER_GRACE");
    assert!(
        d.created_ns >= p.l.recs()[0].created_ns,
        "dial completed after the accepted one"
    );
    let (cl, ch) = (p.ol.conn.as_ref().unwrap(), p.oh.conn.as_ref().unwrap());
    same_conn(cl, ch, 7, 64 * 1024).await;
}

/// T5b: L's dial is only G - 100 ms late: L keeps its dial.
async fn early_dial_kept<T: PunchTransport>(kind: TransportKind) {
    let late = G - Duration::from_millis(100);
    let p = pair::<T>(kind, Dst::Delayed(late), Dst::Peer, 3000, Duration::ZERO).await;
    check_ok(&p).await;
    assert_eq!(kept::<T>(&p.ol), Some("dialed"));
    assert_eq!(kept::<T>(&p.oh), Some("accepted"));
    assert!(!p.ol.grace_adopt);
    assert!(p.ol.closed_duplicate, "H's dial was a loser on L");
}

// ---- T6: L's dial fails fast ----------------------------------------------------------------

async fn dial_fails_fast<T: PunchTransport>(kind: TransportKind) {
    let p = match T::RELAY {
        // An IPv6 target from an IPv4 endpoint: quinn refuses it at once.
        RelayProto::Udp => {
            let bad: SocketAddr = "[::1]:9".parse().unwrap();
            pair::<T>(kind, Dst::Fixed(bad), Dst::Peer, 3000, Duration::ZERO).await
        }
        // TCP's realistic fast failure: L is 300 ms late, H's SYN already reached L's
        // listener, so L's simultaneous open finds the 4-tuple taken (AddrNotAvailable). (An
        // IPv6 decoy would also fail at once, but then the IP fallback rightly does not cover
        // H's connection from 127.0.0.1 and TLS deadlocks.)
        RelayProto::Tcp => {
            let late = Duration::from_millis(300);
            pair_late::<T>(kind, Dst::Peer, Dst::Peer, 3000, late, Duration::ZERO).await
        }
    };
    check_ok(&p).await;
    assert_eq!(kept::<T>(&p.ol), Some("accepted"));
    assert!(p.ol.dial_error.is_some());
    assert!(!p.ol.grace_adopt, "dial already failed: no grace");
    let wait = p.ol.decided_ns.unwrap() - p.ol.elapsed_ns;
    assert!(wait < 50 * MS, "no G wait: {wait} ns");
}

// ---- T7: accepted within the last G before the deadline -------------------------------------

async fn accepted_near_deadline<T: PunchTransport>(kind: TransportKind) {
    let (decoy, _keep) = blackhole(T::RELAY);
    // Deadline at_ns + 1000 ms; H starts at at_ns + 800 ms, after deadline - G = 750 ms.
    let h_late = Duration::from_millis(800);
    let p = pair::<T>(kind, Dst::Fixed(decoy), Dst::Peer, 1000, h_late).await;
    check_ok(&p).await;
    assert_eq!(kept::<T>(&p.ol), Some("accepted"));
    assert!(p.ol.elapsed_ns >= 750 * MS, "{}", p.ol.elapsed_ns);
    let wait = p.ol.decided_ns.unwrap() - p.ol.elapsed_ns;
    assert!(wait < 50 * MS, "commit at t_acc: {wait} ns");
    assert!(
        p.ol.grace_adopt,
        "adopted with the dial pending (zero wait)"
    );
}

// ---- T8: random per-direction delays --------------------------------------------------------

/// 50 repetitions with L->H and H->L dial delays drawn from [0, 2G] (seeded): both sides
/// always end on one and the same connection, and L sends exactly one HELLO in total, so H sees
/// at most one HELLO from L across all its connections.
async fn random_delays<T: PunchTransport>(kind: TransportKind, seed: u64) {
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
    let two_g = 2 * G.as_millis() as u64;
    let delays: Vec<(u64, u64)> = (0..50)
        .map(|_| (rng.gen_range(0..=two_g), rng.gen_range(0..=two_g)))
        .collect();
    let mut kept_counts = std::collections::BTreeMap::new();
    // Five at a time to bound the wall time.
    for batch in delays.chunks(5) {
        let mut set = tokio::task::JoinSet::new();
        for &(dl, dh) in batch {
            set.spawn(async move {
                let ms = Duration::from_millis;
                let p = pair::<T>(
                    kind,
                    Dst::Delayed(ms(dl)),
                    Dst::Delayed(ms(dh)),
                    4000,
                    ms(0),
                )
                .await;
                check_ok(&p).await;
                assert!(p.h.recs().iter().all(|r| r.hellos.load(Relaxed) <= 1));
                (dl, dh, kept::<T>(&p.ol), kept::<T>(&p.oh), p.ol.grace_adopt)
            });
        }
        while let Some(r) = set.join_next().await {
            let (dl, dh, kl, kh, g) = r.unwrap();
            assert_ne!(kl, None, "{dl} {dh}");
            *kept_counts.entry((kl, kh, g)).or_insert(0) += 1;
        }
    }
    eprintln!("{} kept (L, H, grace) counts: {kept_counts:?}", kind.name());
}

macro_rules! all_kinds {
    ($f:ident, $($name:ident: $t:ty, $kind:expr;)+) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $name() {
                tokio::time::timeout(LIMIT, $f::<$t>($kind)).await.unwrap();
            }
        )+
    };
}

use p2ps_transport::quic::QuicTransport as Q;
use p2ps_transport::tcp::TcpTransport as Tcp;
use TransportKind::{QuicMulti, QuicSingle, Tcp as TcpKind};

all_kinds!(one_way_blackholed,
    t2_t3_one_way_quic_multi: Q, QuicMulti;
    t2_t3_one_way_quic_single: Q, QuicSingle;
    t2_t3_one_way_tcp: Tcp, TcpKind;
);
all_kinds!(both_blackholed,
    t4_both_blackholed_quic_multi: Q, QuicMulti;
    t4_both_blackholed_quic_single: Q, QuicSingle;
    t4_both_blackholed_tcp: Tcp, TcpKind;
);
all_kinds!(late_dial_adopts,
    t5a_late_dial_quic_multi: Q, QuicMulti;
    t5a_late_dial_quic_single: Q, QuicSingle;
    t5c_late_dial_tcp: Tcp, TcpKind;
);
all_kinds!(early_dial_kept,
    t5b_early_dial_quic_multi: Q, QuicMulti;
    t5b_early_dial_quic_single: Q, QuicSingle;
    t5b_early_dial_tcp: Tcp, TcpKind;
);
all_kinds!(dial_fails_fast,
    t6_fast_fail_quic_multi: Q, QuicMulti;
    t6_fast_fail_quic_single: Q, QuicSingle;
    t6_fast_fail_tcp: Tcp, TcpKind;
);
all_kinds!(accepted_near_deadline,
    t7_near_deadline_quic_multi: Q, QuicMulti;
    t7_near_deadline_quic_single: Q, QuicSingle;
    t7_near_deadline_tcp: Tcp, TcpKind;
);

macro_rules! t8 {
    ($($name:ident: $t:ty, $kind:expr, $seed:expr;)+) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $name() {
                let seed = std::env::var("P2PS_T8_SEED")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or($seed);
                tokio::time::timeout(Duration::from_secs(300), random_delays::<$t>($kind, seed))
                    .await
                    .unwrap();
            }
        )+
    };
}

t8!(
    t8_random_delays_quic_multi: Q, QuicMulti, 1;
    t8_random_delays_quic_single: Q, QuicSingle, 2;
    t8_random_delays_tcp: Tcp, TcpKind, 3;
);

/// The TCP blackhole really swallows SYNs (neither connects nor errors).
#[tokio::test]
async fn tcp_blackhole_swallows_syn() {
    let (a, _keep) = blackhole(RelayProto::Tcp);
    let r = tokio::time::timeout(Duration::from_millis(500), TcpStream::connect(a)).await;
    assert!(r.is_err(), "connect must hang: {r:?}");
}
