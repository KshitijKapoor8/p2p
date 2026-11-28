//! Online rendezvous: registration, reflexive-address discovery and punch coordination.
//!
//! Two listeners: a plain-TCP JSON-lines signalling port ([`crate::signal`]) and a data-transport
//! port. A peer dials the data port with its own data `Transport` (the same endpoint it will punch
//! from) and sends HELLO; the address our `accept()` reports is its reflexive address. The
//! rendezvous then reports it on the signalling channel and closes that data connection.
//! Relay is M100 and not implemented here.

use crate::punch::{spawn_acceptor, HELLO_TIMEOUT};
use crate::signal::{read_signal, write_signal, Signal};
use p2ps_metrics::now_ns;
use p2ps_transport::{Conn, Transport};
use serde::Serialize;
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;

#[derive(Clone, Debug)]
pub struct RdvConfig {
    /// Punch give-up time handed to peers (M10: 5 s).
    pub punch_timeout_ms: u64,
    /// Punch instant = now + `lead_rtts` x max(RTT of either peer) ...
    pub lead_rtts: u64,
    /// ... but at least this far in the future.
    pub min_lead_ms: u64,
    /// How long Register waits for the data-path HELLO and Connect waits for the target.
    pub wait_ms: u64,
}

impl Default for RdvConfig {
    fn default() -> Self {
        Self {
            punch_timeout_ms: 5000,
            lead_rtts: 3,
            min_lead_ms: 20,
            wait_ms: 30_000,
        }
    }
}

/// CLOCK_MONOTONIC instant at which both peers fire. All netns share the clock, so one absolute
/// instant works for both; the lead must exceed the one-way delivery time of PunchAt to either.
pub fn punch_instant(now: u64, rtt_a_ns: u64, rtt_b_ns: u64, cfg: &RdvConfig) -> u64 {
    let lead = (cfg.lead_rtts * rtt_a_ns.max(rtt_b_ns)).max(cfg.min_lead_ms * 1_000_000);
    now + lead
}

/// Something the rendezvous did, for the harness to print/log.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "rdv", rename_all = "snake_case")]
pub enum Report {
    Registered {
        peer_id: u32,
        attempt: u32,
        reflexive: SocketAddr,
        rtt_ns: u64,
    },
    PunchAt {
        a: u32,
        b: u32,
        attempt: u32,
        at_ns: u64,
        a_addr: SocketAddr,
        b_addr: SocketAddr,
    },
    Result {
        from: u32,
        peer_id: u32,
        attempt: u32,
        ok: bool,
        method: String,
        elapsed_ns: u64,
    },
}

/// Reflexive address + RTT proxy (accept-side handshake time) from a data-path HELLO.
#[derive(Clone, Copy)]
struct Seen {
    addr: SocketAddr,
    rtt_ns: u64,
}

struct Reg {
    seen: Seen,
    out: mpsc::UnboundedSender<Signal>,
}

#[derive(Default)]
struct State {
    /// (peer_id, local data port) -> data-path observation, waiting for its Register.
    seen: HashMap<(u32, u16), Seen>,
    /// (peer_id, attempt) -> completed registration.
    regs: HashMap<(u32, u32), Reg>,
}

struct Shared {
    cfg: RdvConfig,
    st: Mutex<State>,
    changed: Notify,
    reports: mpsc::UnboundedSender<Report>,
}

impl Shared {
    /// Poll `f` against the state until it yields or `wait_ms` passes.
    async fn wait_for<R>(&self, mut f: impl FnMut(&mut State) -> Option<R>) -> Option<R> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(self.cfg.wait_ms);
        loop {
            let n = self.changed.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if let Some(r) = f(&mut self.st.lock().unwrap()) {
                return Some(r);
            }
            if tokio::time::timeout_at(deadline, n).await.is_err() {
                return None;
            }
        }
    }
}

/// A running rendezvous. Dropping it stops both listeners.
pub struct Rendezvous {
    pub json_addr: SocketAddr,
    pub data_addr: SocketAddr,
    pub reports: mpsc::UnboundedReceiver<Report>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Rendezvous {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Rendezvous {
    /// Start serving: `json` is the signalling listener, `data` the bound data transport.
    pub async fn start<T: Transport>(
        json: TcpListener,
        data: T,
        cfg: RdvConfig,
    ) -> io::Result<Self> {
        let (rtx, reports) = mpsc::unbounded_channel();
        let sh = Arc::new(Shared {
            cfg,
            st: Mutex::default(),
            changed: Notify::new(),
            reports: rtx,
        });
        let json_addr = json.local_addr()?;
        let data = Arc::new(data);
        let data_addr = data.local_addr();
        let (acc, mut inbound) = spawn_acceptor(data, HELLO_TIMEOUT);
        let observe = tokio::spawn({
            let sh = sh.clone();
            async move {
                while let Some(i) = inbound.recv().await {
                    let seen = Seen {
                        addr: i.addr,
                        rtt_ns: i.conn.stats().handshake_ns,
                    };
                    i.conn.close();
                    sh.st
                        .lock()
                        .unwrap()
                        .seen
                        .insert((i.peer_id, i.listen_port), seen);
                    sh.changed.notify_waiters();
                }
            }
        });
        let listen = tokio::spawn({
            let sh = sh.clone();
            async move {
                while let Ok((s, _)) = json.accept().await {
                    tokio::spawn(session(s, sh.clone()));
                }
            }
        });
        Ok(Self {
            json_addr,
            data_addr,
            reports,
            tasks: vec![acc, observe, listen],
        })
    }
}

/// One peer's signalling connection.
async fn session(s: TcpStream, sh: Arc<Shared>) {
    let _ = s.set_nodelay(true);
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    let (out, mut out_rx) = mpsc::unbounded_channel::<Signal>();
    let writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if write_signal(&mut w, &m).await.is_err() {
                break;
            }
        }
    });
    let mut me: Option<u32> = None;
    while let Ok(Some(m)) = read_signal(&mut r).await {
        match m {
            Signal::Register {
                peer_id,
                data_port,
                attempt,
            } => {
                me = Some(peer_id);
                let got = sh
                    .wait_for(|st| st.seen.remove(&(peer_id, data_port)))
                    .await;
                let Some(seen) = got else {
                    let msg = format!("no data-path HELLO from {peer_id} port {data_port}");
                    let _ = out.send(Signal::Error { msg });
                    continue;
                };
                sh.st.lock().unwrap().regs.insert(
                    (peer_id, attempt),
                    Reg {
                        seen,
                        out: out.clone(),
                    },
                );
                sh.changed.notify_waiters();
                let _ = out.send(Signal::Observed {
                    addr: seen.addr,
                    attempt,
                });
                let _ = sh.reports.send(Report::Registered {
                    peer_id,
                    attempt,
                    reflexive: seen.addr,
                    rtt_ns: seen.rtt_ns,
                });
            }
            Signal::Connect { target_id, attempt } => {
                let Some(a) = me else {
                    let _ = out.send(Signal::Error {
                        msg: "connect before register".into(),
                    });
                    continue;
                };
                let pair = sh
                    .wait_for(|st| {
                        let ra = st.regs.get(&(a, attempt))?;
                        let rb = st.regs.get(&(target_id, attempt))?;
                        Some((ra.seen, ra.out.clone(), rb.seen, rb.out.clone()))
                    })
                    .await;
                let Some((sa, oa, sb, ob)) = pair else {
                    let msg = format!("target {target_id} not registered for attempt {attempt}");
                    let _ = out.send(Signal::Error { msg });
                    continue;
                };
                let at_ns = punch_instant(now_ns(), sa.rtt_ns, sb.rtt_ns, &sh.cfg);
                let timeout_ms = sh.cfg.punch_timeout_ms;
                let _ = ob.send(Signal::PunchAt {
                    peer_id: a,
                    addr: sa.addr,
                    at_ns,
                    timeout_ms,
                    attempt,
                });
                let _ = oa.send(Signal::PunchAt {
                    peer_id: target_id,
                    addr: sb.addr,
                    at_ns,
                    timeout_ms,
                    attempt,
                });
                let _ = sh.reports.send(Report::PunchAt {
                    a,
                    b: target_id,
                    attempt,
                    at_ns,
                    a_addr: sa.addr,
                    b_addr: sb.addr,
                });
            }
            Signal::Result {
                peer_id,
                attempt,
                ok,
                method,
                elapsed_ns,
            } => {
                let _ = sh.reports.send(Report::Result {
                    from: me.unwrap_or(u32::MAX),
                    peer_id,
                    attempt,
                    ok,
                    method,
                    elapsed_ns,
                });
            }
            other => {
                let _ = out.send(Signal::Error {
                    msg: format!("unexpected from peer: {other:?}"),
                });
            }
        }
    }
    // Peer gone: forget its registrations (they hold senders into this session) and stop writing.
    sh.st
        .lock()
        .unwrap()
        .regs
        .retain(|_, r| !r.out.same_channel(&out));
    writer.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn punch_instant_uses_max_rtt_and_floor() {
        let cfg = RdvConfig::default();
        // Loopback-small RTTs: floor of 20 ms wins.
        assert_eq!(
            punch_instant(1_000, 100_000, 50_000, &cfg),
            1_000 + 20_000_000
        );
        // 80 ms and 20 ms RTT: 3 x 80 ms.
        assert_eq!(
            punch_instant(5, 20_000_000, 80_000_000, &cfg),
            5 + 240_000_000
        );
    }
}
