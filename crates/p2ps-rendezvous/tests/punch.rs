//! Loopback (no NAT) tests of registration, reflexive-address discovery and coordinated punching.

use p2ps_metrics::{now_ns, EventLog};
use p2ps_proto::{Chunk, Msg};
use p2ps_rendezvous::client::{peer_attempt, register, AttemptSpec, Signaller};
use p2ps_rendezvous::punch::{punch, spawn_acceptor, PunchOutcome, PunchTransport, HELLO_TIMEOUT};
use p2ps_rendezvous::server::{RdvConfig, Rendezvous, Report};
use p2ps_rendezvous::signal::Signal;
use p2ps_transport::quic::QuicTransport;
use p2ps_transport::tcp::TcpTransport;
use p2ps_transport::{Conn, PunchPlan, TlsMaterial, Transport, TransportConfig, TransportKind};
use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(60);
const WAIT: Duration = Duration::from_secs(10);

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

async fn reflexive_is_local<T: PunchTransport>(kind: TransportKind) {
    let tls = TlsMaterial::generate().unwrap();
    let rdv = start_rdv::<T>(kind, &tls, RdvConfig::default()).await;
    let mut sig = Signaller::connect(rdv.json_addr).await.unwrap();
    let t = T::bind(lo(), cfg(kind), tls).await.unwrap();
    let addr = register(&mut sig, &t, 7, rdv.data_addr, 0, WAIT)
        .await
        .unwrap();
    assert_eq!(addr, t.local_addr(), "no NAT: reflexive == local");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reflexive_quic() {
    tokio::time::timeout(
        LIMIT,
        reflexive_is_local::<QuicTransport>(TransportKind::QuicMulti),
    )
    .await
    .unwrap();
}

/// TCP reflection works because tcp.rs dials from the listening port (SO_REUSEPORT).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reflexive_tcp() {
    tokio::time::timeout(
        LIMIT,
        reflexive_is_local::<TcpTransport>(TransportKind::Tcp),
    )
    .await
    .unwrap();
}

fn chunk(seq: u32) -> Chunk {
    Chunk {
        sent_ns: 1,
        seq,
        pub_ns: 2,
        hop: 0,
        payload: vec![seq as u8; 50_000].into(),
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

/// `quic_kept`: QUIC always yields the dialed/accepted pair below; TCP may give either view
/// (simultaneous open: both "dialed"; SYN reached the listener: dialed/accepted).
async fn punch_flow<T: PunchTransport>(kind: TransportKind, quic_kept: bool) {
    let tls = TlsMaterial::generate().unwrap();
    let mut rdv = start_rdv::<T>(kind, &tls, RdvConfig::default()).await;
    let spec = |me, target| AttemptSpec {
        me,
        target,
        attempt: 3,
        bind: lo(),
        rdv_data: rdv.data_addr,
        nat_pair: "none".into(),
        wait: WAIT,
        relay: false,
    };
    let (sa, sb) = (spec(1, Some(2)), spec(2, None));
    let (la, lb) = (Buf::default(), Buf::default());
    let log_a = EventLog::from_writer(Box::new(la.clone()), "p1");
    let log_b = EventLog::from_writer(Box::new(lb.clone()), "p2");
    let mut sig_a = Signaller::connect(rdv.json_addr).await.unwrap();
    let mut sig_b = Signaller::connect(rdv.json_addr).await.unwrap();
    // B registers first and waits; A then asks for B.
    let (ra, rb) = tokio::join!(
        async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            peer_attempt::<T>(&mut sig_a, &sa, cfg(kind), tls.clone(), &log_a).await
        },
        peer_attempt::<T>(&mut sig_b, &sb, cfg(kind), tls.clone(), &log_b),
    );
    let (a, b) = (ra.unwrap(), rb.unwrap());
    let (pa, pb) = (&a.report, &b.report);
    assert!(pa.ok && pb.ok, "{pa:?} {pb:?}");
    assert_eq!(pa.at_ns, pb.at_ns, "same punch instant on both sides");
    assert_eq!((pa.remote, pb.remote), (2, 1));
    assert_eq!(pa.reflexive, pa.local);
    assert_eq!(pb.reflexive, pb.local);
    assert_eq!(pa.remote_reflexive, pb.local);
    assert_eq!(pb.remote_reflexive, pa.local);
    assert_eq!(pa.method, "punched");
    assert_eq!(pa.transport, kind.name());
    // Tie-break: both keep the connection dialed by peer 1.
    if quic_kept {
        assert_eq!(pa.kept, Some("dialed"));
        assert_eq!(pb.kept, Some("accepted"));
    } else {
        assert!(
            !pa.closed_duplicate && !pb.closed_duplicate,
            "one TCP 4-tuple"
        );
    }
    assert_eq!(pa.remote_seen, Some(pa.remote_reflexive));
    assert_eq!(pb.remote_seen, Some(pb.remote_reflexive));
    let (ca, cb) = (a.conn.unwrap(), b.conn.unwrap());
    exchange(&ca, &cb, 10).await;
    exchange(&cb, &ca, 11).await;

    for (l, remote) in [(&la, 2), (&lb, 1)] {
        let ev = l.lines();
        assert_eq!(ev.len(), 2, "punch + conn_up");
        assert_eq!(ev[0]["ev"], "punch");
        assert_eq!(ev[0]["result"], "ok");
        assert_eq!(ev[0]["remote"], remote);
        assert_eq!(ev[0]["transport"], kind.name());
        assert_eq!(ev[1]["ev"], "conn_up");
        assert_eq!(ev[1]["method"], "punched");
        assert_eq!(ev[1]["remote"], remote);
    }

    let mut reports = vec![];
    while reports.len() < 5 {
        reports.push(rdv.reports.recv().await.unwrap());
    }
    let n = |f: fn(&Report) -> bool| reports.iter().filter(|r| f(r)).count();
    assert_eq!(n(|r| matches!(r, Report::Registered { .. })), 2);
    assert_eq!(n(|r| matches!(r, Report::PunchAt { .. })), 1);
    assert_eq!(n(|r| matches!(r, Report::Result { ok: true, .. })), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn punch_quic_multi() {
    tokio::time::timeout(
        LIMIT,
        punch_flow::<QuicTransport>(TransportKind::QuicMulti, true),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn punch_tcp() {
    tokio::time::timeout(LIMIT, punch_flow::<TcpTransport>(TransportKind::Tcp, false))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn punch_quic_single() {
    tokio::time::timeout(
        LIMIT,
        punch_flow::<QuicTransport>(TransportKind::QuicSingle, true),
    )
    .await
    .unwrap();
}

/// Several back-to-back attempts over one signalling connection, fresh port each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_attempts_fresh_ports() {
    let kind = TransportKind::QuicMulti;
    let tls = TlsMaterial::generate().unwrap();
    let rdv = start_rdv::<QuicTransport>(kind, &tls, RdvConfig::default()).await;
    let mut sig_a = Signaller::connect(rdv.json_addr).await.unwrap();
    let mut sig_b = Signaller::connect(rdv.json_addr).await.unwrap();
    let mut ports = std::collections::HashSet::new();
    let sink = EventLog::sink();
    for attempt in 0..3 {
        let spec = |me, target| AttemptSpec {
            me,
            target,
            attempt,
            bind: lo(),
            rdv_data: rdv.data_addr,
            nat_pair: "none".into(),
            wait: WAIT,
            relay: false,
        };
        let (sa, sb) = (spec(1, Some(2)), spec(2, None));
        let (ra, rb) = tokio::time::timeout(LIMIT, async {
            tokio::join!(
                peer_attempt::<QuicTransport>(&mut sig_a, &sa, cfg(kind), tls.clone(), &sink),
                peer_attempt::<QuicTransport>(&mut sig_b, &sb, cfg(kind), tls.clone(), &sink),
            )
        })
        .await
        .unwrap();
        let (a, b) = (ra.unwrap(), rb.unwrap());
        assert!(a.report.ok && b.report.ok);
        assert!(ports.insert(a.report.local.port()));
        assert!(ports.insert(b.report.local.port()));
    }
}

/// Two TCP endpoints punch each other directly (no rendezvous); `late` = id of the side that
/// calls `punch` 300 ms after `at_ns`. Returns both outcomes after checking the link.
async fn tcp_pair(
    late: Option<u32>,
) -> (
    PunchOutcome<p2ps_transport::tcp::TcpConn>,
    PunchOutcome<p2ps_transport::tcp::TcpConn>,
) {
    let tls = TlsMaterial::generate().unwrap();
    let kind = TransportKind::Tcp;
    let ta = Arc::new(
        TcpTransport::bind(lo(), cfg(kind), tls.clone())
            .await
            .unwrap(),
    );
    let tb = Arc::new(TcpTransport::bind(lo(), cfg(kind), tls).await.unwrap());
    let (acc_a, mut ia) = spawn_acceptor(ta.clone(), HELLO_TIMEOUT);
    let (acc_b, mut ib) = spawn_acceptor(tb.clone(), HELLO_TIMEOUT);
    let plan = PunchPlan {
        at_ns: now_ns() + 30_000_000,
        timeout_ms: 3000,
    };
    let delay = |id| async move {
        if late == Some(id) {
            tokio::time::sleep(Duration::from_millis(330)).await;
        }
    };
    let (oa, ob) = tokio::join!(
        async {
            delay(1).await;
            punch(&*ta, 1, 2, tb.local_addr(), plan, &mut ia).await
        },
        async {
            delay(2).await;
            punch(&*tb, 2, 1, ta.local_addr(), plan, &mut ib).await
        },
    );
    acc_a.abort();
    acc_b.abort();
    let (ca, cb) = (oa.conn.as_ref().expect("a"), ob.conn.as_ref().expect("b"));
    exchange(ca, cb, 20).await;
    exchange(cb, ca, 21).await;
    for o in [&oa, &ob] {
        assert!(!o.closed_duplicate, "exactly one TCP connection per side");
        assert!(o.elapsed_ns < 3_000_000_000, "{}", o.elapsed_ns);
    }
    assert_eq!(oa.remote_seen, Some(tb.local_addr()));
    assert_eq!(ob.remote_seen, Some(ta.local_addr()));
    (oa, ob)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_simultaneous_same_instant() {
    let (a, b) = tokio::time::timeout(LIMIT, tcp_pair(None)).await.unwrap();
    eprintln!("kept a={:?} b={:?}", a.kept, b.kept);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_higher_id_300ms_late() {
    let (a, b) = tokio::time::timeout(LIMIT, tcp_pair(Some(2)))
        .await
        .unwrap();
    // Peer 1's SYN reached peer 2's listener before peer 2 dialed.
    assert_eq!(a.kept.map(|k| k.name()), Some("dialed"));
    assert_eq!(b.kept.map(|k| k.name()), Some("accepted"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_lower_id_300ms_late() {
    let (a, b) = tokio::time::timeout(LIMIT, tcp_pair(Some(1)))
        .await
        .unwrap();
    // Peer 2's SYN reached peer 1's listener (peer 1 is TLS client there); peer 1 falls back.
    assert_eq!(a.kept.map(|k| k.name()), Some("accepted"));
    assert_eq!(b.kept.map(|k| k.name()), Some("dialed"));
    assert!(a.dial_error.is_some());
}

/// Nobody listens at the TCP target (RST each time): retries until `timeout_ms`, then fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_unreachable_target_fails_after_timeout() {
    let tls = TlsMaterial::generate().unwrap();
    let dead = std::net::TcpListener::bind(lo())
        .unwrap()
        .local_addr()
        .unwrap();
    let t = Arc::new(
        TcpTransport::bind(lo(), cfg(TransportKind::Tcp), tls)
            .await
            .unwrap(),
    );
    let (acc, mut inbound) = spawn_acceptor(t.clone(), HELLO_TIMEOUT);
    let plan = PunchPlan {
        at_ns: now_ns() + 10_000_000,
        timeout_ms: 600,
    };
    let out = tokio::time::timeout(LIMIT, punch(&*t, 1, 2, dead, plan, &mut inbound))
        .await
        .unwrap();
    acc.abort();
    assert!(out.conn.is_none() && out.kept.is_none() && out.remote_seen.is_none());
    assert_eq!(
        p2ps_rendezvous::punch::method_for(out.conn.is_some()),
        "relay-needed"
    );
    assert!(out.elapsed_ns >= 600_000_000, "{}", out.elapsed_ns);
    assert!(out.elapsed_ns < 2_000_000_000, "{}", out.elapsed_ns);
    let e = out.dial_error.unwrap_or_default();
    assert!(e.contains("refused"), "{e}");
}

/// Nobody listens at the target: the punch gives up after `timeout_ms` with no connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreachable_target_fails_after_timeout() {
    let tls = TlsMaterial::generate().unwrap();
    let dead = std::net::UdpSocket::bind(lo())
        .unwrap()
        .local_addr()
        .unwrap(); // closed again
    let t = Arc::new(
        QuicTransport::bind(lo(), cfg(TransportKind::QuicMulti), tls)
            .await
            .unwrap(),
    );
    let (acc, mut inbound) = spawn_acceptor(t.clone(), HELLO_TIMEOUT);
    let plan = PunchPlan {
        at_ns: now_ns() + 10_000_000,
        timeout_ms: 300,
    };
    let out = tokio::time::timeout(LIMIT, punch(&*t, 1, 2, dead, plan, &mut inbound))
        .await
        .unwrap();
    acc.abort();
    assert!(out.conn.is_none());
    assert!(out.kept.is_none());
    assert!(out.elapsed_ns >= 300_000_000, "{}", out.elapsed_ns);
    assert!(out.elapsed_ns < 2_000_000_000, "{}", out.elapsed_ns);
}

/// Connect to a peer that never registers: the rendezvous answers with an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_to_unknown_target_errors() {
    let kind = TransportKind::QuicMulti;
    let tls = TlsMaterial::generate().unwrap();
    let rc = RdvConfig {
        wait_ms: 200,
        ..Default::default()
    };
    let rdv = start_rdv::<QuicTransport>(kind, &tls, rc).await;
    let mut sig = Signaller::connect(rdv.json_addr).await.unwrap();
    let t = QuicTransport::bind(lo(), cfg(kind), tls).await.unwrap();
    register(&mut sig, &t, 1, rdv.data_addr, 0, WAIT)
        .await
        .unwrap();
    sig.send(&Signal::Connect {
        target_id: 9,
        attempt: 0,
    })
    .await
    .unwrap();
    let r = sig.expect(WAIT, |_| Some(())).await;
    assert!(r.unwrap_err().to_string().contains("not registered"));
}
