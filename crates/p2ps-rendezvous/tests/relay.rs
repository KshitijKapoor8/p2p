//! Loopback tests of relay fallback (M100): the punch is forced to fail (unreachable punch target,
//! or a zero punch timeout) while the rendezvous's relay is reachable.

use p2ps_metrics::EventLog;
use p2ps_proto::{Chunk, Msg};
use p2ps_rendezvous::client::{
    await_punch_at, peer_attempt, register, relay_fallback, AttemptSpec, RelayAttempt, Signaller,
};
use p2ps_rendezvous::punch::{punch, spawn_acceptor, PunchTransport, HELLO_TIMEOUT};
use p2ps_rendezvous::relay::{RelayProto, RelayStats};
use p2ps_rendezvous::server::{RdvConfig, Rendezvous, Report};
use p2ps_rendezvous::signal::Signal;
use p2ps_transport::quic::QuicTransport;
use p2ps_transport::tcp::TcpTransport;
use p2ps_transport::{Conn, TlsMaterial, Transport, TransportConfig, TransportKind};
use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

const LIMIT: Duration = Duration::from_secs(60);
const WAIT: Duration = Duration::from_secs(10);
/// Known plaintext in every chunk payload; must never be visible at the relay.
const MARKER: &[u8; 32] = b"P2PS-PLAINTEXT-MARKER-0123456789";

fn lo() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn cfg(kind: TransportKind) -> TransportConfig {
    TransportConfig {
        kind,
        ..Default::default()
    }
}

async fn start_rdv<T: PunchTransport>(
    kind: TransportKind,
    tls: &TlsMaterial,
    rc: RdvConfig,
) -> Rendezvous {
    let json = tokio::net::TcpListener::bind(lo()).await.unwrap();
    let data = T::bind(lo(), cfg(kind), tls.clone()).await.unwrap();
    Rendezvous::start(json, data, rc).await.unwrap()
}

fn chunk(seq: u32) -> Chunk {
    Chunk {
        sent_ns: 1,
        seq,
        pub_ns: 2,
        hop: 0,
        payload: MARKER.repeat(2000).into(),
    }
}

/// Send one control message + one chunk on `a`, receive them on `b`.
async fn exchange<C: Conn>(a: &C, b: &C, seq: u32) {
    let have = Msg::Have { sent_ns: 3, seq };
    a.send_ctrl(&have).await.unwrap();
    a.send_chunk(&chunk(seq), 0).await.unwrap();
    let mut got = vec![];
    while got.len() < 2 {
        got.push(b.recv().await.unwrap().expect("conn ended"));
    }
    assert!(got.contains(&have));
    assert!(got.contains(&Msg::Chunk(chunk(seq))));
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// App bytes sent by both ends (our framing included).
fn app_bytes<C: Conn>(a: &C, b: &C) -> u64 {
    [a.stats(), b.stats()]
        .iter()
        .map(|s| s.ctrl_tx + s.data_tx)
        .sum()
}

/// Wait for the session's `Relayed` report (after `stop_relays`), checking there was one
/// `RelayAt` (both sides asked; the duplicate is ignored).
async fn relayed_report(rdv: &mut Rendezvous) -> (RelayProto, SocketAddr, RelayStats) {
    let mut relay_at = 0;
    loop {
        match rdv.reports.recv().await.unwrap() {
            Report::RelayAt { .. } => relay_at += 1,
            Report::Relayed {
                proto,
                relay,
                stats,
                ..
            } => {
                assert_eq!(relay_at, 1, "one session per (pair, attempt)");
                return (proto, relay, stats);
            }
            _ => {}
        }
    }
}

/// Both peers register and get a PunchAt, punch an unreachable address (fails), then fall back
/// to the relay. Checks the link, the tie-break, the byte accounting and that the relay sees no
/// plaintext.
async fn relay_flow<T: PunchTransport>(kind: TransportKind, proto: RelayProto) {
    let tls = TlsMaterial::generate().unwrap();
    let (tap, mut tapped) = mpsc::unbounded_channel();
    let rc = RdvConfig {
        punch_timeout_ms: 300,
        relay_tap: Some(tap),
        ..Default::default()
    };
    let mut rdv = start_rdv::<T>(kind, &tls, rc).await;
    // Nothing listens here (UDP and TCP): the punch towards it cannot succeed.
    let dead = std::net::TcpListener::bind(lo())
        .unwrap()
        .local_addr()
        .unwrap();
    let rdv_data = rdv.data_addr;
    let json = rdv.json_addr;
    let side = |me: u32, target: Option<u32>, tls: TlsMaterial| async move {
        let mut sig = Signaller::connect(json).await.unwrap();
        let t = Arc::new(T::bind(lo(), cfg(kind), tls).await.unwrap());
        let (acc, mut inbound) = spawn_acceptor(t.clone(), HELLO_TIMEOUT);
        register(&mut sig, &*t, me, rdv_data, 0, WAIT)
            .await
            .unwrap();
        if let Some(target_id) = target {
            sig.send(&Signal::Connect {
                target_id,
                attempt: 0,
            })
            .await
            .unwrap();
        }
        let (remote, _, plan) = await_punch_at(&mut sig, 0, WAIT).await.unwrap();
        let p = punch(&*t, me, remote, dead, plan, &mut inbound).await;
        assert!(p.conn.is_none(), "punch to a dead address must fail");
        let r = relay_fallback(&mut sig, &*t, me, remote, 0, WAIT, &mut inbound)
            .await
            .unwrap();
        acc.abort();
        (r, t)
    };
    let ((ra, _ta), (rb, _tb)) = tokio::join!(
        async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            side(1, Some(2), tls.clone()).await
        },
        side(2, None, tls.clone()),
    );
    let (RelayAttempt { out: oa, relay, .. }, RelayAttempt { out: ob, .. }) = (ra, rb);
    let (ca, cb) = (oa.conn.expect("a relayed"), ob.conn.expect("b relayed"));
    assert_eq!(oa.remote_seen, Some(relay));
    assert_eq!(
        ob.remote_seen,
        Some(relay),
        "kept connection runs via the relay"
    );
    let kept = (oa.kept.unwrap().name(), ob.kept.unwrap().name());
    match proto {
        // Both dial the relay; both see the other's dial as inbound: same tie-break as a punch.
        RelayProto::Udp => assert_eq!(kept, ("dialed", "accepted")),
        // Both dial the splice relay: one connection, "dialed" on both sides.
        RelayProto::Tcp => assert_eq!(kept, ("dialed", "dialed")),
    }
    exchange(&ca, &cb, 10).await;
    exchange(&cb, &ca, 11).await;
    exchange(&ca, &cb, 12).await;
    let app = app_bytes(&ca, &cb);
    drop((ca, cb));
    tokio::time::sleep(Duration::from_millis(300)).await;
    rdv.stop_relays();
    let (got_proto, got_relay, st) = relayed_report(&mut rdv).await;
    assert_eq!((got_proto, got_relay), (proto, relay));
    assert!(st.paired_ns.is_some());
    assert!(
        st.relayed_bytes >= app,
        "relay counted {} < app {app}",
        st.relayed_bytes
    );
    assert_eq!(st.relayed_bytes, st.first_bytes + st.second_bytes);
    assert!(st.first_bytes > 0 && st.second_bytes > 0, "{st:?}");
    if proto == RelayProto::Tcp {
        assert_eq!(st.framing_bytes, 32, "two tokens, not counted as relayed");
        assert_eq!((st.first_dgrams, st.second_dgrams), (0, 0));
    } else {
        assert!(st.first_dgrams > 0 && st.second_dgrams > 0);
    }
    // TLS / QUIC stay end-to-end: the relay never sees the payload in the clear.
    let mut seen = Vec::new();
    while let Ok(b) = tapped.try_recv() {
        seen.extend_from_slice(&b);
    }
    assert_eq!(
        seen.len() as u64,
        st.relayed_bytes,
        "tap sees every relayed byte"
    );
    assert!(contains(&chunk(0).payload, MARKER), "marker check works");
    assert!(!contains(&seen, MARKER), "plaintext visible at the relay");
    assert!(!contains(&seen, &MARKER[..16]), "partial plaintext visible");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_quic_multi() {
    tokio::time::timeout(
        LIMIT,
        relay_flow::<QuicTransport>(TransportKind::QuicMulti, RelayProto::Udp),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_tcp() {
    tokio::time::timeout(
        LIMIT,
        relay_flow::<TcpTransport>(TransportKind::Tcp, RelayProto::Tcp),
    )
    .await
    .unwrap();
}

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);
impl Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Buf {
    fn lines(&self) -> Vec<serde_json::Value> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

/// `peer_attempt` with relay enabled and a zero punch timeout (the punch gives up at `at_ns`):
/// the whole attempt falls back to the relay; reports, events and signalling say so.
async fn attempt_falls_back<T: PunchTransport>(kind: TransportKind) {
    let tls = TlsMaterial::generate().unwrap();
    let rc = RdvConfig {
        punch_timeout_ms: 0,
        ..Default::default()
    };
    let mut rdv = start_rdv::<T>(kind, &tls, rc).await;
    let spec = |me, target| AttemptSpec {
        me,
        target,
        attempt: 1,
        bind: lo(),
        rdv_data: rdv.data_addr,
        nat_pair: "none".into(),
        wait: WAIT,
        relay: true,
    };
    let (sa, sb) = (spec(1, Some(2)), spec(2, None));
    let (la, lb) = (Buf::default(), Buf::default());
    let log_a = EventLog::from_writer(Box::new(la.clone()), "p1");
    let log_b = EventLog::from_writer(Box::new(lb.clone()), "p2");
    let mut sig_a = Signaller::connect(rdv.json_addr).await.unwrap();
    let mut sig_b = Signaller::connect(rdv.json_addr).await.unwrap();
    let (ra, rb) = tokio::join!(
        async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            peer_attempt::<T>(&mut sig_a, &sa, cfg(kind), tls.clone(), &log_a).await
        },
        peer_attempt::<T>(&mut sig_b, &sb, cfg(kind), tls.clone(), &log_b),
    );
    let (a, b) = (ra.unwrap(), rb.unwrap());
    for r in [&a.report, &b.report] {
        assert!(!r.ok, "punch must fail: {r:?}");
        assert_eq!(r.relay_ok, Some(true), "{r:?}");
        assert_eq!(r.method, "relayed");
        assert!(r.relay_elapsed_ns.unwrap() > 0);
        assert!(r.relay_elapsed_ns >= r.relay_connect_ns);
        assert_eq!(r.relay, a.report.relay);
    }
    let (ca, cb) = (a.conn.unwrap(), b.conn.unwrap());
    exchange(&ca, &cb, 1).await;
    exchange(&cb, &ca, 2).await;
    for (l, remote) in [(&la, 2), (&lb, 1)] {
        let ev = l.lines();
        let kinds: Vec<_> = ev.iter().map(|e| e["ev"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["punch", "conn_up"], "{ev:?}");
        assert_eq!(ev[0]["result"], "fail");
        assert_eq!(ev[1]["method"], "relayed");
        assert_eq!(ev[1]["remote"], remote);
    }
    let mut results = vec![];
    while results.len() < 4 {
        if let Report::Result { method, ok, .. } = rdv.reports.recv().await.unwrap() {
            results.push((method, ok));
        }
    }
    results.sort();
    assert_eq!(
        results,
        [
            ("relay-needed".to_string(), false),
            ("relay-needed".to_string(), false),
            ("relayed".to_string(), true),
            ("relayed".to_string(), true),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attempt_falls_back_quic_multi() {
    tokio::time::timeout(
        LIMIT,
        attempt_falls_back::<QuicTransport>(TransportKind::QuicMulti),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attempt_falls_back_tcp() {
    tokio::time::timeout(
        LIMIT,
        attempt_falls_back::<TcpTransport>(TransportKind::Tcp),
    )
    .await
    .unwrap();
}

/// A Relay request for a pair not registered for that attempt is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_unknown_pair_errors() {
    let kind = TransportKind::QuicMulti;
    let tls = TlsMaterial::generate().unwrap();
    let rdv = start_rdv::<QuicTransport>(kind, &tls, RdvConfig::default()).await;
    let mut sig = Signaller::connect(rdv.json_addr).await.unwrap();
    let t = QuicTransport::bind(lo(), cfg(kind), tls).await.unwrap();
    register(&mut sig, &t, 1, rdv.data_addr, 0, WAIT)
        .await
        .unwrap();
    sig.send(&Signal::Relay {
        target_id: 9,
        attempt: 0,
    })
    .await
    .unwrap();
    let r = sig.expect(WAIT, |_| Some(())).await;
    assert!(r.unwrap_err().to_string().contains("not registered"));
}
