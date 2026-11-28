//! Online rendezvous: registration, reflexive-address discovery and punch coordination.
//!
//! Two listeners: a plain-TCP JSON-lines signalling port ([`crate::signal`]) and a data-transport
//! port. A peer dials the data port with its own data `Transport` (the same endpoint it will punch
//! from) and sends HELLO; the address our `accept()` reports is its reflexive address. The
//! rendezvous then reports it on the signalling channel and closes that data connection.
//!
//! Relay fallback (M100): on [`Signal::Relay`] from either peer of a failed punch, one relay
//! session per (pair, attempt) is opened on a fresh port ([`crate::relay`]; UDP for QUIC, TCP
//! splice for TCP, chosen by [`PunchTransport::RELAY`]) and both peers get [`Signal::RelayAt`].
//! When the session ends its byte accounting is reported as [`Report::Relayed`].

use crate::punch::{spawn_acceptor, PunchTransport, HELLO_TIMEOUT};
use crate::relay::{self, RelayParams, RelayProto, RelayStats, RelayTap};
use crate::signal::{read_signal, write_signal, Signal};
use p2ps_metrics::now_ns;
use p2ps_transport::Conn;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Notify};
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
    /// Relay connect give-up time handed to peers (same rule as the punch: 5 s).
    pub relay_timeout_ms: u64,
    /// UDP relay: end a session after this long without a datagram. Must exceed quinn's 5 s
    /// keep-alive, and should stay below its 30 s idle timeout.
    pub relay_idle_ms: u64,
    /// SO_SNDBUF/SO_RCVBUF of relay sockets (same value as the data path, DESIGN §5).
    pub relay_sock_buf: usize,
    /// Address relay sessions bind to and advertise; `None` = the data listener's IP.
    pub relay_ip: Option<IpAddr>,
    /// Inspection hook: receives a copy of every relayed payload (tests).
    pub relay_tap: Option<RelayTap>,
}

impl Default for RdvConfig {
    fn default() -> Self {
        Self {
            punch_timeout_ms: 5000,
            lead_rtts: 3,
            min_lead_ms: 20,
            wait_ms: 30_000,
            relay_timeout_ms: 5000,
            relay_idle_ms: 15_000,
            relay_sock_buf: 4 << 20,
            relay_ip: None,
            relay_tap: None,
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
    /// A relay session was opened for (a, b); `a` requested it.
    RelayAt {
        a: u32,
        b: u32,
        attempt: u32,
        at_ns: u64,
        proto: RelayProto,
        relay: SocketAddr,
        a_addr: SocketAddr,
        b_addr: SocketAddr,
    },
    /// A relay session ended: byte accounting (M10 relayed bytes). `a_addr`/`b_addr` are the
    /// peers' reflexive addresses, to map the stats' first/second sides.
    Relayed {
        a: u32,
        b: u32,
        attempt: u32,
        proto: RelayProto,
        relay: SocketAddr,
        a_addr: SocketAddr,
        b_addr: SocketAddr,
        #[serde(flatten)]
        stats: RelayStats,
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
    /// (lower id, higher id, attempt) of relay sessions already opened.
    relays: HashSet<(u32, u32, u32)>,
}

struct Shared {
    cfg: RdvConfig,
    proto: RelayProto,
    relay_ip: IpAddr,
    stop: watch::Receiver<bool>,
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
    stop: watch::Sender<bool>,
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
    pub async fn start<T: PunchTransport>(
        json: TcpListener,
        data: T,
        cfg: RdvConfig,
    ) -> io::Result<Self> {
        let (rtx, reports) = mpsc::unbounded_channel();
        let (stop, stop_rx) = watch::channel(false);
        let json_addr = json.local_addr()?;
        let data = Arc::new(data);
        let data_addr = data.local_addr();
        let sh = Arc::new(Shared {
            proto: T::RELAY,
            relay_ip: cfg.relay_ip.unwrap_or(data_addr.ip()),
            stop: stop_rx,
            cfg,
            st: Mutex::default(),
            changed: Notify::new(),
            reports: rtx,
        });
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
            stop,
        })
    }

    /// End every relay session now; each still sends its [`Report::Relayed`]. New sessions
    /// end immediately too.
    pub fn stop_relays(&self) {
        let _ = self.stop.send(true);
    }
}

/// Open a relay session for (a, b, attempt): bind, spawn the session (it reports
/// [`Report::Relayed`] when it ends), and return the relay address and token.
fn open_relay(
    sh: &Arc<Shared>,
    a: (u32, SocketAddr),
    b: (u32, SocketAddr),
    attempt: u32,
    at_ns: u64,
) -> io::Result<(SocketAddr, relay::Token)> {
    if sh.relay_ip.is_unspecified() {
        return Err(io::Error::other("relay needs a concrete IP (relay_ip)"));
    }
    let token = relay::new_token();
    let lead = Duration::from_nanos(at_ns.saturating_sub(now_ns()));
    let p = RelayParams {
        idle: Duration::from_millis(sh.cfg.relay_idle_ms),
        // Both sides should arrive at at_ns; allow the full connect timeout plus 1 s.
        pair_timeout: lead + Duration::from_millis(sh.cfg.relay_timeout_ms + 1000),
        tap: sh.cfg.relay_tap.clone(),
    };
    let stop = sh.stop.clone();
    let (addr, task): (
        SocketAddr,
        std::pin::Pin<Box<dyn std::future::Future<Output = RelayStats> + Send>>,
    ) = match sh.proto {
        RelayProto::Udp => {
            let s = relay::bind_udp(sh.relay_ip, sh.cfg.relay_sock_buf)?;
            (s.local_addr()?, Box::pin(relay::udp_session(s, p, stop)))
        }
        RelayProto::Tcp => {
            let l = relay::bind_tcp(sh.relay_ip, sh.cfg.relay_sock_buf)?;
            (
                l.local_addr()?,
                Box::pin(relay::tcp_session(l, token, p, stop)),
            )
        }
    };
    let (proto, reports) = (sh.proto, sh.reports.clone());
    tokio::spawn(async move {
        let stats = task.await;
        let _ = reports.send(Report::Relayed {
            a: a.0,
            b: b.0,
            attempt,
            proto,
            relay: addr,
            a_addr: a.1,
            b_addr: b.1,
            stats,
        });
    });
    Ok((addr, token))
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
                // Observed must be queued BEFORE the registration becomes visible: a waiting
                // Connect from the other peer then sends PunchAt, and a PunchAt queued ahead of
                // Observed would be skipped by the peer's `register` (it waits for Observed)
                // and lost (JOURNAL 2026-11-27, NAT streaming runs).
                let _ = out.send(Signal::Observed {
                    addr: seen.addr,
                    attempt,
                });
                sh.st.lock().unwrap().regs.insert(
                    (peer_id, attempt),
                    Reg {
                        seen,
                        out: out.clone(),
                    },
                );
                sh.changed.notify_waiters();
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
            Signal::Relay { target_id, attempt } => {
                let Some(a) = me else {
                    let _ = out.send(Signal::Error {
                        msg: "relay before register".into(),
                    });
                    continue;
                };
                let key = (a.min(target_id), a.max(target_id), attempt);
                let pair = {
                    let mut st = sh.st.lock().unwrap();
                    let ra = st.regs.get(&(a, attempt));
                    let rb = st.regs.get(&(target_id, attempt));
                    match (ra, rb) {
                        _ if st.relays.contains(&key) => Ok(None), // the other side asked first
                        (Some(ra), Some(rb)) => {
                            let p = (ra.seen, ra.out.clone(), rb.seen, rb.out.clone());
                            st.relays.insert(key);
                            Ok(Some(p))
                        }
                        _ => Err(format!(
                            "relay: {a} or {target_id} not registered for attempt {attempt}"
                        )),
                    }
                };
                let (sa, oa, sb, ob) = match pair {
                    Ok(Some(p)) => p,
                    Ok(None) => continue,
                    Err(msg) => {
                        let _ = out.send(Signal::Error { msg });
                        continue;
                    }
                };
                let at_ns = punch_instant(now_ns(), sa.rtt_ns, sb.rtt_ns, &sh.cfg);
                let (relay, token) =
                    match open_relay(&sh, (a, sa.addr), (target_id, sb.addr), attempt, at_ns) {
                        Ok(x) => x,
                        Err(e) => {
                            let msg = format!("relay: {e}");
                            let _ = oa.send(Signal::Error { msg: msg.clone() });
                            let _ = ob.send(Signal::Error { msg });
                            continue;
                        }
                    };
                let timeout_ms = sh.cfg.relay_timeout_ms;
                let token = relay::token_hex(&token);
                for (o, peer_id) in [(&ob, a), (&oa, target_id)] {
                    let _ = o.send(Signal::RelayAt {
                        peer_id,
                        relay,
                        token: token.clone(),
                        at_ns,
                        timeout_ms,
                        attempt,
                    });
                }
                let _ = sh.reports.send(Report::RelayAt {
                    a,
                    b: target_id,
                    attempt,
                    at_ns,
                    proto: sh.proto,
                    relay,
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
    fn relayed_report_is_flat_json() {
        let a: SocketAddr = "10.0.0.11:1".parse().unwrap();
        let r = Report::Relayed {
            a: 1,
            b: 2,
            attempt: 0,
            proto: RelayProto::Udp,
            relay: a,
            a_addr: a,
            b_addr: a,
            stats: RelayStats {
                first_bytes: 5,
                ..Default::default()
            },
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["rdv"], "relayed");
        assert_eq!(v["proto"], "udp");
        assert_eq!(v["first_bytes"], 5);
    }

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
