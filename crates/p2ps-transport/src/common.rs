//! Private helpers shared by the QUIC and TCP arms: byte counters, the inbound message queue fed
//! by background reader tasks, and the punch-time wait.

use crate::{ConnStats, PunchPlan};
use p2ps_proto::{read_frame, Msg};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::sync::{mpsc, Mutex};

/// ALPN shared by both transports (identical TLS handshake contents).
pub(crate) const ALPN: &[u8] = b"p2ps/1";

/// Inbound queue depth (messages). Bounded so a slow consumer backpressures the reader tasks
/// and, through them, the transport's own flow control.
const INBOX_DEPTH: usize = 256;

pub(crate) type Tx = mpsc::Sender<io::Result<Msg>>;

/// Application-layer byte counters, split by class (`Msg::is_data`).
#[derive(Default)]
pub(crate) struct Stats {
    ctrl_tx: AtomicU64,
    ctrl_rx: AtomicU64,
    data_tx: AtomicU64,
    data_rx: AtomicU64,
    handshake_ns: AtomicU64,
}

impl Stats {
    pub(crate) fn with_handshake(ns: u64) -> Self {
        let s = Self::default();
        s.handshake_ns.store(ns.max(1), Relaxed);
        s
    }
    pub(crate) fn tx(&self, data: bool, n: usize) {
        let c = if data { &self.data_tx } else { &self.ctrl_tx };
        c.fetch_add(n as u64, Relaxed);
    }
    pub(crate) fn rx(&self, data: bool, n: usize) {
        let c = if data { &self.data_rx } else { &self.ctrl_rx };
        c.fetch_add(n as u64, Relaxed);
    }
    pub(crate) fn snapshot(&self) -> ConnStats {
        ConnStats {
            ctrl_tx: self.ctrl_tx.load(Relaxed),
            ctrl_rx: self.ctrl_rx.load(Relaxed),
            data_tx: self.data_tx.load(Relaxed),
            data_rx: self.data_rx.load(Relaxed),
            handshake_ns: self.handshake_ns.load(Relaxed),
        }
    }
}

/// Single-consumer end of the inbound queue.
pub(crate) struct Inbox(Mutex<mpsc::Receiver<io::Result<Msg>>>);

pub(crate) fn inbox() -> (Tx, Inbox) {
    let (tx, rx) = mpsc::channel(INBOX_DEPTH);
    (tx, Inbox(Mutex::new(rx)))
}

impl Inbox {
    /// Next message; `Ok(None)` once every reader task has ended.
    pub(crate) async fn recv(&self) -> io::Result<Option<Msg>> {
        self.0.lock().await.recv().await.transpose()
    }
}

/// Read frames from `r` until EOF, counting and forwarding each one. A read error is forwarded
/// once and ends the pump.
pub(crate) async fn pump<R: AsyncRead + Unpin>(mut r: R, tx: Tx, stats: &Stats) {
    loop {
        match read_frame(&mut r).await {
            Ok(Some((m, n))) => {
                stats.rx(m.is_data(), n);
                if tx.send(Ok(m)).await.is_err() {
                    return;
                }
            }
            Ok(None) => return,
            Err(e) => {
                let _ = tx.send(Err(e)).await;
                return;
            }
        }
    }
}

/// The tokio instant corresponding to CLOCK_MONOTONIC `ns` (now if `ns` is in the past).
pub(crate) fn instant_at(ns: u64) -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_nanos(ns.saturating_sub(p2ps_metrics::now_ns()))
}

/// Wait until the coordinated punch instant, if any. QUIC then relies on quinn retransmitting
/// its Initial packets; TCP performs a simultaneous open (`TcpTransport::connect_punch`).
pub(crate) async fn wait_punch(punch: Option<PunchPlan>) {
    if let Some(p) = punch {
        let now = p2ps_metrics::now_ns();
        if p.at_ns > now {
            tokio::time::sleep(Duration::from_nanos(p.at_ns - now)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2ps_proto::{write_frame, Chunk};

    #[test]
    fn stats_split_by_class() {
        let s = Stats::with_handshake(0);
        s.tx(true, 10);
        s.tx(false, 3);
        s.rx(true, 7);
        s.rx(false, 1);
        let c = s.snapshot();
        assert_eq!((c.data_tx, c.ctrl_tx, c.data_rx, c.ctrl_rx), (10, 3, 7, 1));
        assert_eq!(c.handshake_ns, 1, "handshake clamped to nonzero");
    }

    #[tokio::test]
    async fn pump_forwards_counts_and_ends() {
        let (mut a, b) = tokio::io::duplex(1 << 16);
        let msgs = [
            Msg::Have { sent_ns: 1, seq: 2 },
            Msg::Chunk(Chunk {
                sent_ns: 1,
                seq: 3,
                pub_ns: 4,
                hop: 0,
                payload: vec![9; 100].into(),
            }),
        ];
        let mut sizes = vec![];
        for m in &msgs {
            sizes.push(write_frame(&mut a, m).await.unwrap());
        }
        drop(a);
        let (tx, inbox) = inbox();
        let stats = Stats::default();
        pump(b, tx, &stats).await;
        assert_eq!(inbox.recv().await.unwrap().unwrap(), msgs[0]);
        assert_eq!(inbox.recv().await.unwrap().unwrap(), msgs[1]);
        assert!(inbox.recv().await.unwrap().is_none());
        let c = stats.snapshot();
        assert_eq!((c.ctrl_rx, c.data_rx), (sizes[0] as u64, sizes[1] as u64));
    }

    #[tokio::test]
    async fn pump_forwards_error() {
        let (tx, inbox) = inbox();
        pump(&[0u8, 0, 0, 0, 0, 0][..], tx, &Stats::default()).await;
        assert!(inbox.recv().await.is_err());
    }

    #[tokio::test]
    async fn wait_punch_waits() {
        let t = std::time::Instant::now();
        wait_punch(None).await;
        let at_ns = p2ps_metrics::now_ns() + 20_000_000;
        wait_punch(Some(PunchPlan {
            at_ns,
            timeout_ms: 0,
        }))
        .await;
        assert!(t.elapsed() >= Duration::from_millis(19));
    }

    #[tokio::test]
    async fn instant_at_maps_clock() {
        let now = tokio::time::Instant::now();
        let i = instant_at(p2ps_metrics::now_ns() + 50_000_000);
        let d = i - now;
        assert!(
            d > Duration::from_millis(40) && d <= Duration::from_millis(51),
            "{d:?}"
        );
        assert!(instant_at(0) <= tokio::time::Instant::now());
    }
}
