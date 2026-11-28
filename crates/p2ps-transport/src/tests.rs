//! Loopback integration tests, written once over `T: Transport` and run for every arm.

use crate::quic::QuicTransport;
use crate::tcp::TcpTransport;
use crate::{Conn, TlsMaterial, Transport, TransportConfig, TransportKind};
use p2ps_proto::{Chunk, Msg, Role};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const CHUNKS: u32 = 20;
const CHUNK_LEN: usize = 150_000;
const CTRL: u32 = 8;
const LIMIT: Duration = Duration::from_secs(60);

fn lo() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn hello(id: u32) -> Msg {
    Msg::Hello {
        peer_id: id,
        role: Role::Peer,
        listen_port: 1,
    }
}

fn chunk(from: u8, seq: u32) -> Chunk {
    Chunk {
        sent_ns: seq as u64,
        seq,
        pub_ns: 7,
        hop: from,
        payload: (0..CHUNK_LEN)
            .map(|i| (i as u32 ^ seq) as u8 ^ from)
            .collect::<Vec<_>>()
            .into(),
    }
}

/// Send `CTRL` control msgs and `CHUNKS` chunks (mixed prios, interleaved) while receiving the
/// peer's HELLO + the same. Returns (control msgs, chunks) received, in arrival order.
async fn run_side<C: Conn>(c: Arc<C>, me: u8) -> (Vec<Msg>, Vec<Chunk>) {
    let tx = c.clone();
    let sender = tokio::spawn(async move {
        for seq in 0..CHUNKS {
            if seq % 3 == 0 {
                let m = Msg::Have {
                    sent_ns: 0,
                    seq: seq / 3,
                };
                tx.send_ctrl(&m).await.unwrap();
            }
            tx.send_chunk(&chunk(me, seq), (seq % 4) as i32 - 2)
                .await
                .unwrap();
        }
        for seq in (CHUNKS / 3 + 1)..CTRL {
            let m = Msg::Request { sent_ns: 0, seq };
            tx.send_ctrl(&m).await.unwrap();
        }
    });
    let (mut ctrl, mut data) = (vec![], vec![]);
    while ctrl.len() < 1 + CTRL as usize || data.len() < CHUNKS as usize {
        match c.recv().await.unwrap().expect("connection ended early") {
            Msg::Chunk(ch) => data.push(ch),
            m => ctrl.push(m),
        }
    }
    sender.await.unwrap();
    (ctrl, data)
}

fn check_received(got: &(Vec<Msg>, Vec<Chunk>), peer: u8, ordered: bool) {
    let (ctrl, data) = got;
    assert_eq!(ctrl[0], hello(peer as u32), "HELLO first");
    let ctrl_seqs: Vec<_> = ctrl[1..]
        .iter()
        .map(|m| match m {
            Msg::Have { seq, .. } | Msg::Request { seq, .. } => *seq,
            m => panic!("unexpected {m:?}"),
        })
        .collect();
    assert_eq!(ctrl_seqs, (0..CTRL).collect::<Vec<_>>(), "control order");
    let mut seqs: Vec<_> = data.iter().map(|c| c.seq).collect();
    if ordered {
        assert_eq!(seqs, (0..CHUNKS).collect::<Vec<_>>(), "chunk order");
    }
    seqs.sort_unstable();
    assert_eq!(seqs, (0..CHUNKS).collect::<Vec<_>>(), "chunk set");
    for c in data {
        assert_eq!(*c, chunk(peer, c.seq), "chunk {} intact", c.seq);
    }
}

async fn exercise<T: Transport>(kind: TransportKind, ordered: bool) {
    let cfg = TransportConfig {
        kind,
        ..Default::default()
    };
    let tls = TlsMaterial::generate().unwrap();
    let a = T::bind(lo(), cfg.clone(), tls.clone()).await.unwrap();
    let b = T::bind(lo(), cfg, tls).await.unwrap();
    assert_eq!(a.kind(), kind);
    let b_addr = b.local_addr();
    let acc = tokio::spawn(async move {
        let (c, _) = b.accept().await.unwrap();
        (b, c)
    });
    let ca = Arc::new(a.connect(b_addr, None).await.unwrap());
    ca.send_ctrl(&hello(1)).await.unwrap();
    let (_b, cb) = acc.await.unwrap();
    let cb = Arc::new(cb);
    cb.send_ctrl(&hello(2)).await.unwrap();

    let (got_a, got_b) = tokio::join!(run_side(ca.clone(), 1), run_side(cb.clone(), 2));
    check_received(&got_a, 2, ordered);
    check_received(&got_b, 1, ordered);

    let (sa, sb) = (ca.stats(), cb.stats());
    for s in [sa, sb] {
        assert!(s.handshake_ns > 0);
        assert!(s.data_tx > (CHUNKS as usize * CHUNK_LEN) as u64);
        assert!(s.ctrl_tx > 0 && s.ctrl_rx > 0);
    }
    assert_eq!(sa.data_tx, sb.data_rx);
    assert_eq!(sb.data_tx, sa.data_rx);
    assert_eq!(sa.ctrl_tx, sb.ctrl_rx);
    assert_eq!(sb.ctrl_tx, sa.ctrl_rx);
    ca.close();
    cb.close();
}

async fn run<T: Transport>(kind: TransportKind, ordered: bool) {
    tokio::time::timeout(LIMIT, exercise::<T>(kind, ordered))
        .await
        .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quic_multi() {
    run::<QuicTransport>(TransportKind::QuicMulti, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quic_multi_rr() {
    run::<QuicTransport>(TransportKind::QuicMultiRr, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quic_single() {
    run::<QuicTransport>(TransportKind::QuicSingle, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quic_single_data() {
    run::<QuicTransport>(TransportKind::QuicSingleData, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp() {
    run::<TcpTransport>(TransportKind::Tcp, true).await;
}

/// The dialer trusts only the run's cert, so a listener with other material is refused.
async fn refuses_foreign_cert<T: Transport>(kind: TransportKind) {
    let cfg = TransportConfig {
        kind,
        ..Default::default()
    };
    let a = T::bind(lo(), cfg.clone(), TlsMaterial::generate().unwrap())
        .await
        .unwrap();
    let b = Arc::new(
        T::bind(lo(), cfg, TlsMaterial::generate().unwrap())
            .await
            .unwrap(),
    );
    let bb = b.clone();
    let acc = tokio::spawn(async move { bb.accept().await.map(|_| ()) });
    let r = tokio::time::timeout(LIMIT, a.connect(b.local_addr(), None))
        .await
        .expect("dial timed out");
    assert!(r.is_err(), "foreign cert must be refused");
    acc.abort();
}

#[tokio::test]
async fn quic_refuses_foreign_cert() {
    refuses_foreign_cert::<QuicTransport>(TransportKind::QuicMulti).await;
}

#[tokio::test]
async fn tcp_refuses_foreign_cert() {
    refuses_foreign_cert::<TcpTransport>(TransportKind::Tcp).await;
}
