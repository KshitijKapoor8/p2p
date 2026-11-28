//! Loopback tests of `client::establish_edges` (NAT streaming runs): three nodes set up all
//! three edges concurrently through one rendezvous, once with the default punch (direct on
//! loopback) and once with a zero punch timeout (every edge relayed).

use p2ps_metrics::EventLog;
use p2ps_proto::Msg;
use p2ps_rendezvous::client::{edge_attempt, establish_edges, EdgeSpec, Established};
use p2ps_rendezvous::punch::PunchTransport;
use p2ps_rendezvous::server::{RdvConfig, Rendezvous, Report};
use p2ps_transport::quic::QuicTransport;
use p2ps_transport::tcp::TcpTransport;
use p2ps_transport::{Conn, TlsMaterial, TransportConfig, TransportKind};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(60);
const WAIT: Duration = Duration::from_secs(10);
const IDS: [u32; 3] = [1, 2, 3];

fn cfg(kind: TransportKind) -> TransportConfig {
    TransportConfig {
        kind,
        ..Default::default()
    }
}

/// Edges of node `me` in the triangle: the higher id is the initiator (the later joiner).
fn edges_of(me: u32) -> Vec<EdgeSpec> {
    IDS.iter()
        .filter(|&&p| p != me)
        .map(|&p| EdgeSpec {
            peer: p,
            initiator: me > p,
            attempt: edge_attempt(me, p),
            nat_pair: "none/none".into(),
        })
        .collect()
}

async fn triangle<T: PunchTransport>(kind: TransportKind, punch_timeout_ms: u64) {
    let tls = TlsMaterial::generate().unwrap();
    let lo: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let json = tokio::net::TcpListener::bind(lo).await.unwrap();
    let data = T::bind(lo, cfg(kind), tls.clone()).await.unwrap();
    let rc = RdvConfig {
        punch_timeout_ms,
        ..Default::default()
    };
    let mut rdv = Rendezvous::start(json, data, rc).await.unwrap();
    let ip: IpAddr = [127, 0, 0, 1].into();
    let runs = IDS.map(|me| {
        let (j, d, tls) = (rdv.json_addr, rdv.data_addr, tls.clone());
        tokio::spawn(async move {
            let edges = edges_of(me);
            let log = Arc::new(EventLog::sink());
            let r = establish_edges::<T>(j, d, me, ip, &edges, cfg(kind), tls, log, WAIT).await;
            (me, edges, r)
        })
    });
    let mut conns: HashMap<(u32, u32), Established<T>> = HashMap::new();
    let mut results = Vec::new();
    for h in runs {
        results.push(h.await.unwrap());
    }
    let errors: Vec<String> = results
        .iter()
        .flat_map(|(me, edges, res)| {
            edges.iter().zip(res).filter_map(move |(e, r)| {
                r.as_ref()
                    .err()
                    .map(|err| format!("{me}->{}: {err}", e.peer))
            })
        })
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    for (me, edges, res) in results {
        assert_eq!(res.len(), 2);
        for (e, r) in edges.iter().zip(res) {
            let est = r.unwrap();
            assert_eq!(est.peer, e.peer, "results are in edges order");
            assert_eq!(est.report.attempt, e.attempt);
            let want_relayed = punch_timeout_ms == 0;
            assert_eq!(est.relayed, want_relayed, "{:?}", est.report);
            assert_eq!(est.report.ok, !want_relayed);
            let method = if want_relayed { "relayed" } else { "punched" };
            assert_eq!(est.report.method, method);
            conns.insert((me, e.peer), est);
        }
    }
    // Every edge is clean: the first application message on it is what the app sent first.
    for &a in &IDS {
        for &b in &IDS {
            if a >= b {
                continue;
            }
            for (from, to) in [(a, b), (b, a)] {
                let bm = Msg::BufferMap {
                    sent_ns: 7,
                    base_seq: from,
                    nbits: 8,
                    bitmap: vec![0xff],
                };
                conns[&(from, to)].conn.send_ctrl(&bm).await.unwrap();
                let got = tokio::time::timeout(WAIT, conns[&(to, from)].conn.recv())
                    .await
                    .expect("recv timed out")
                    .unwrap();
                assert_eq!(got, Some(bm), "first app message on {from}->{to}");
            }
        }
    }
    if punch_timeout_ms == 0 {
        drop(conns);
        tokio::time::sleep(Duration::from_millis(200)).await;
        rdv.stop_relays();
        let mut sessions = 0;
        while sessions < 3 {
            if let Report::Relayed { stats, .. } = rdv.reports.recv().await.unwrap() {
                assert!(stats.paired_ns.is_some());
                assert_eq!(stats.dropped_after_pair, 0);
                sessions += 1;
            }
        }
    }
}

macro_rules! case {
    ($name:ident, $t:ty, $kind:expr, $timeout:expr) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $name() {
            tokio::time::timeout(LIMIT, triangle::<$t>($kind, $timeout))
                .await
                .unwrap();
        }
    };
}

case!(
    punched_quic_multi,
    QuicTransport,
    TransportKind::QuicMulti,
    5000
);
case!(punched_tcp, TcpTransport, TransportKind::Tcp, 5000);
case!(
    relayed_quic_multi,
    QuicTransport,
    TransportKind::QuicMulti,
    0
);
case!(relayed_tcp, TcpTransport, TransportKind::Tcp, 0);
