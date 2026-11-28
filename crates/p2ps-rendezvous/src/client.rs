//! Peer side of the rendezvous protocol: signalling connection, registration (reflexive address
//! discovery over the data transport) and one complete punch attempt, with optional relay
//! fallback (M100).

use crate::punch::{
    drain_losers, hello, method_for, overall_method, punch, punch_relayed, relay_method_for,
    spawn_acceptor, Inbound, Kept, PunchOutcome, PunchTransport, HELLO_TIMEOUT,
};
use crate::relay::{parse_token, Token};
use crate::signal::{read_signal, write_signal, Signal};
use p2ps_metrics::{Event, EventLog};
use p2ps_transport::{Conn, PunchPlan, TlsMaterial, Transport, TransportConfig};
use serde::{Deserialize, Serialize};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

/// Long-lived JSON-lines connection to the rendezvous.
pub struct Signaller {
    r: BufReader<OwnedReadHalf>,
    w: OwnedWriteHalf,
}

impl Signaller {
    pub async fn connect(addr: SocketAddr) -> io::Result<Self> {
        let s = TcpStream::connect(addr).await?;
        s.set_nodelay(true)?;
        let (r, w) = s.into_split();
        Ok(Self {
            r: BufReader::new(r),
            w,
        })
    }

    pub async fn send(&mut self, s: &Signal) -> io::Result<()> {
        write_signal(&mut self.w, s).await
    }

    /// Next signal for which `f` returns `Some`, skipping others (stale attempts). A
    /// [`Signal::Error`] from the rendezvous, EOF, or `timeout` is an error.
    pub async fn expect<R>(
        &mut self,
        timeout: Duration,
        mut f: impl FnMut(&Signal) -> Option<R>,
    ) -> io::Result<R> {
        let fut = async {
            loop {
                match read_signal(&mut self.r).await? {
                    None => return Err(io::Error::other("rendezvous closed")),
                    Some(Signal::Error { msg }) => {
                        return Err(io::Error::other(format!("rendezvous: {msg}")))
                    }
                    Some(s) => {
                        if let Some(r) = f(&s) {
                            return Ok(r);
                        }
                    }
                }
            }
        };
        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "waiting for rendezvous"))?
    }
}

/// Register `t`'s endpoint for `attempt`: dial the rendezvous data port with `t` itself (so the
/// NAT mapping is the data path's), send HELLO, send Register, and return the reflexive address
/// reported back. The data connection is dropped afterwards.
pub async fn register<T: Transport>(
    sig: &mut Signaller,
    t: &T,
    me: u32,
    rdv_data: SocketAddr,
    attempt: u32,
    timeout: Duration,
) -> io::Result<SocketAddr> {
    let port = t.local_addr().port();
    let c = tokio::time::timeout(timeout, t.connect(rdv_data, None))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "dial rendezvous data port"))??;
    c.send_ctrl(&hello(me, port)).await?;
    sig.send(&Signal::Register {
        peer_id: me,
        data_port: port,
        attempt,
    })
    .await?;
    let addr = sig
        .expect(timeout, |s| match s {
            Signal::Observed { addr, attempt: a } if *a == attempt => Some(*addr),
            _ => None,
        })
        .await;
    c.close();
    addr
}

/// Prefix an error with the attempt step it happened in (kind kept).
fn step(name: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{name}: {e}"))
}

/// Wait for this attempt's PunchAt: (remote peer id, remote reflexive addr, plan).
pub async fn await_punch_at(
    sig: &mut Signaller,
    attempt: u32,
    timeout: Duration,
) -> io::Result<(u32, SocketAddr, PunchPlan)> {
    sig.expect(timeout, |s| match s {
        Signal::PunchAt {
            peer_id,
            addr,
            at_ns,
            timeout_ms,
            attempt: a,
        } if *a == attempt => Some((
            *peer_id,
            *addr,
            PunchPlan {
                at_ns: *at_ns,
                timeout_ms: *timeout_ms,
            },
        )),
        _ => None,
    })
    .await
}

/// Wait for this attempt's RelayAt from `remote`: (relay address, token, plan).
pub async fn await_relay_at(
    sig: &mut Signaller,
    attempt: u32,
    remote: u32,
    timeout: Duration,
) -> io::Result<(SocketAddr, Token, PunchPlan)> {
    let (relay, token, plan) = sig
        .expect(timeout, |s| match s {
            Signal::RelayAt {
                peer_id,
                relay,
                token,
                at_ns,
                timeout_ms,
                attempt: a,
            } if *a == attempt && *peer_id == remote => Some((
                *relay,
                token.clone(),
                PunchPlan {
                    at_ns: *at_ns,
                    timeout_ms: *timeout_ms,
                },
            )),
            _ => None,
        })
        .await?;
    let token = parse_token(&token)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad relay token"))?;
    Ok((relay, token, plan))
}

/// Outcome of [`relay_fallback`].
pub struct RelayAttempt<C> {
    pub relay: SocketAddr,
    pub plan: PunchPlan,
    /// Same rules and fields as a punch; `elapsed_ns` counts from `plan.at_ns`.
    pub out: PunchOutcome<C>,
}

/// After a failed punch: ask the rendezvous for a relay to `remote` (both sides do; the
/// rendezvous opens one session and ignores the duplicate request), wait for RelayAt, and
/// connect through the relay with the punch rules ([`punch_relayed`]).
pub async fn relay_fallback<T: PunchTransport>(
    sig: &mut Signaller,
    t: &Arc<T>,
    me: u32,
    remote: u32,
    attempt: u32,
    wait: Duration,
    inbound: &mut mpsc::Receiver<Inbound<T::Conn>>,
) -> io::Result<RelayAttempt<T::Conn>> {
    sig.send(&Signal::Relay {
        target_id: remote,
        attempt,
    })
    .await?;
    let (relay, token, plan) = await_relay_at(sig, attempt, remote, wait)
        .await
        .map_err(|e| step("relay_at", e))?;
    let out = punch_relayed(t, me, remote, relay, token, plan, inbound).await;
    Ok(RelayAttempt { relay, plan, out })
}

/// Time from the punch give-up instant (`punch_at_ns + punch_timeout_ms`) to the end of the relay
/// attempt (first usable relayed connection, or relay give-up).
pub fn relay_elapsed_ns(punch: PunchPlan, relay_at_ns: u64, relay_out_elapsed_ns: u64) -> u64 {
    let punch_deadline = punch.at_ns + punch.timeout_ms * 1_000_000;
    (relay_at_ns + relay_out_elapsed_ns).saturating_sub(punch_deadline)
}

/// One printed result line per attempt (M10).
#[derive(Clone, Debug, Serialize)]
pub struct AttemptReport {
    pub attempt: u32,
    pub peer_id: u32,
    pub remote: u32,
    pub transport: &'static str,
    pub nat_pair: String,
    /// The PUNCH succeeded (M10 success = direct connection); relay outcome is `relay_ok`.
    pub ok: bool,
    /// "punched" | "relay-needed" (no relay tried) | "relayed" | "relay-failed".
    pub method: &'static str,
    pub elapsed_ns: u64,
    /// Punch instant .. kept connection confirmed on this side (includes `ADOPT_GRACE` when
    /// `grace_adopt`); `None` if the punch failed.
    pub decided_ns: Option<u64>,
    /// The lower id adopted the accepted connection while its own dial was still pending
    /// (tie-break v2, DESIGN §7).
    pub grace_adopt: bool,
    /// Which of our connections survived the tie-break ("dialed"/"accepted").
    pub kept: Option<&'static str>,
    pub closed_duplicate: bool,
    pub at_ns: u64,
    pub timeout_ms: u64,
    pub local: SocketAddr,
    pub reflexive: SocketAddr,
    pub remote_reflexive: SocketAddr,
    /// Remote address of the kept connection as seen here; equals `remote_reflexive` unless the
    /// remote's NAT mapping for the punch differs from the one the rendezvous observed.
    pub remote_seen: Option<SocketAddr>,
    pub error: Option<String>,
    /// Relay fallback, only if the punch failed and relay is enabled.
    pub relay_ok: Option<bool>,
    /// Punch give-up instant .. first usable relayed connection (or relay give-up).
    pub relay_elapsed_ns: Option<u64>,
    /// Relay `at_ns` .. first usable relayed connection (or give-up).
    pub relay_connect_ns: Option<u64>,
    pub relay_at_ns: Option<u64>,
    pub relay: Option<SocketAddr>,
    pub relay_kept: Option<&'static str>,
    pub relay_closed_duplicate: Option<bool>,
    pub relay_error: Option<String>,
}

/// Parameters of one attempt.
#[derive(Clone, Debug)]
pub struct AttemptSpec {
    pub me: u32,
    /// `Some(id)`: we ask the rendezvous to connect us to `id`; `None`: we wait to be asked.
    pub target: Option<u32>,
    pub attempt: u32,
    /// Local bind address; use port 0 for a fresh port (fresh NAT mapping) per attempt.
    pub bind: SocketAddr,
    pub rdv_data: SocketAddr,
    pub nat_pair: String,
    /// Bound on each wait for the rendezvous (registration, PunchAt, RelayAt).
    pub wait: Duration,
    /// Fall back to the rendezvous's relay if the punch fails (M100).
    pub relay: bool,
}

/// Result of [`peer_attempt`]. Keep `transport` alive as long as `conn` is used.
pub struct Attempt<T: Transport> {
    pub report: AttemptReport,
    pub conn: Option<T::Conn>,
    pub transport: Arc<T>,
}

fn conn_up<C: Conn>(log: &EventLog, remote: u32, method: &str, c: &C, kept: Option<Kept>) {
    log.emit(Event::ConnUp {
        remote,
        method: method.into(),
        handshake_ns: c.stats().handshake_ns,
        initiator: kept == Some(Kept::Dialed),
    });
}

/// Bind a fresh endpoint, register, (optionally) request the target, punch at the coordinated
/// instant, emit `Event::Punch`, and report the result to the rendezvous. If the punch fails and
/// `spec.relay` is set, fall back to the relay ([`relay_fallback`]) and report that too (a second
/// `Result` with method "relayed"/"relay-failed"). `Event::ConnUp` is emitted for the kept
/// connection ("punched" or "relayed").
pub async fn peer_attempt<T: PunchTransport>(
    sig: &mut Signaller,
    spec: &AttemptSpec,
    tcfg: TransportConfig,
    tls: TlsMaterial,
    log: &EventLog,
) -> io::Result<Attempt<T>> {
    let t = Arc::new(T::bind(spec.bind, tcfg, tls).await?);
    let (acceptor, mut inbound) = spawn_acceptor(t.clone(), HELLO_TIMEOUT);
    let res = async {
        let reflexive = register(sig, &*t, spec.me, spec.rdv_data, spec.attempt, spec.wait)
            .await
            .map_err(|e| step("register", e))?;
        if let Some(target_id) = spec.target {
            sig.send(&Signal::Connect {
                target_id,
                attempt: spec.attempt,
            })
            .await?;
        }
        let (remote, raddr, plan) = await_punch_at(sig, spec.attempt, spec.wait)
            .await
            .map_err(|e| step("punch_at", e))?;
        let out = punch(&t, spec.me, remote, raddr, plan, &mut inbound).await;
        let ok = out.conn.is_some();
        let transport = t.kind().name();
        log.emit(Event::Punch {
            remote,
            nat_pair: spec.nat_pair.clone(),
            transport: transport.into(),
            result: if ok { "ok" } else { "fail" }.into(),
            elapsed_ns: out.elapsed_ns,
        });
        if let Some(c) = &out.conn {
            conn_up(log, remote, method_for(true), c, out.kept);
        }
        sig.send(&Signal::Result {
            peer_id: remote,
            attempt: spec.attempt,
            ok,
            method: method_for(ok).into(),
            elapsed_ns: out.elapsed_ns,
        })
        .await?;
        let mut report = AttemptReport {
            attempt: spec.attempt,
            peer_id: spec.me,
            remote,
            transport,
            nat_pair: spec.nat_pair.clone(),
            ok,
            method: method_for(ok),
            elapsed_ns: out.elapsed_ns,
            decided_ns: out.decided_ns,
            grace_adopt: out.grace_adopt,
            kept: out.kept.map(|k| k.name()),
            closed_duplicate: out.closed_duplicate,
            at_ns: plan.at_ns,
            timeout_ms: plan.timeout_ms,
            local: t.local_addr(),
            reflexive,
            remote_reflexive: raddr,
            remote_seen: out.remote_seen,
            error: out.dial_error,
            relay_ok: None,
            relay_elapsed_ns: None,
            relay_connect_ns: None,
            relay_at_ns: None,
            relay: None,
            relay_kept: None,
            relay_closed_duplicate: None,
            relay_error: None,
        };
        let mut conn = out.conn;
        if !ok && spec.relay {
            let r = relay_fallback(
                sig,
                &t,
                spec.me,
                remote,
                spec.attempt,
                spec.wait,
                &mut inbound,
            )
            .await;
            let relay_ok = matches!(&r, Ok(ra) if ra.out.conn.is_some());
            report.relay_ok = Some(relay_ok);
            report.method = overall_method(false, Some(relay_ok));
            match r {
                Ok(ra) => {
                    let elapsed = relay_elapsed_ns(plan, ra.plan.at_ns, ra.out.elapsed_ns);
                    report.relay_elapsed_ns = Some(elapsed);
                    report.relay_connect_ns = Some(ra.out.elapsed_ns);
                    report.relay_at_ns = Some(ra.plan.at_ns);
                    report.relay = Some(ra.relay);
                    report.relay_kept = ra.out.kept.map(|k| k.name());
                    report.relay_closed_duplicate = Some(ra.out.closed_duplicate);
                    report.relay_error = ra.out.dial_error;
                    if let Some(c) = &ra.out.conn {
                        conn_up(log, remote, relay_method_for(true), c, ra.out.kept);
                    }
                    sig.send(&Signal::Result {
                        peer_id: remote,
                        attempt: spec.attempt,
                        ok: relay_ok,
                        method: relay_method_for(relay_ok).into(),
                        elapsed_ns: elapsed,
                    })
                    .await?;
                    conn = ra.out.conn;
                }
                Err(e) => report.relay_error = Some(e.to_string()),
            }
        }
        Ok::<_, io::Error>((report, conn))
    }
    .await;
    acceptor.abort();
    drain_losers(inbound);
    let (report, conn) = res?;
    Ok(Attempt {
        report,
        conn,
        transport: t,
    })
}

/// Attempt id of the overlay edge {a, b} in a NAT run: `(lo << 16) | hi`. Symmetric, and unique
/// per edge for ids below 2^16, so concurrent edges of one node never share an attempt.
pub fn edge_attempt(a: u32, b: u32) -> u32 {
    let (lo, hi) = (a.min(b), a.max(b));
    debug_assert!(hi < 1 << 16, "peer ids must fit in 16 bits");
    (lo << 16) | hi
}

/// One overlay edge to set up before the stream starts (NAT runs, DESIGN §7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeSpec {
    /// The remote peer id.
    pub peer: u32,
    /// We ask the rendezvous to connect us (the later joiner of the edge); the other side waits.
    pub initiator: bool,
    /// [`edge_attempt`] of the edge.
    pub attempt: u32,
    /// "mytype/remotetype" ("none" for a public node).
    pub nat_pair: String,
}

/// An established overlay edge. Keep `transport` alive as long as `conn` is used.
pub struct Established<T: Transport> {
    pub peer: u32,
    pub conn: T::Conn,
    /// The connection runs through the rendezvous's relay.
    pub relayed: bool,
    pub report: AttemptReport,
    pub transport: Arc<T>,
}

/// Retry the signalling connect until `wait` passes (the rendezvous process may still be
/// starting).
async fn connect_signaller(json: SocketAddr, wait: Duration) -> io::Result<Signaller> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match Signaller::connect(json).await {
            Ok(s) => return Ok(s),
            Err(e) if tokio::time::Instant::now() >= deadline => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// Set up every edge in `edges` concurrently: each gets its own signalling connection and its
/// own endpoint bound to `(bind_ip, 0)` (a fresh NAT mapping), then a coordinated punch with
/// relay fallback ([`peer_attempt`] with `relay = true`). Results are in `edges` order; an edge
/// whose punch and relay both failed is an `Err`.
#[allow(clippy::too_many_arguments)]
pub async fn establish_edges<T: PunchTransport>(
    json: SocketAddr,
    data: SocketAddr,
    me: u32,
    bind_ip: IpAddr,
    edges: &[EdgeSpec],
    tcfg: TransportConfig,
    tls: TlsMaterial,
    log: Arc<EventLog>,
    wait: Duration,
) -> Vec<io::Result<Established<T>>> {
    let mut set = JoinSet::new();
    for (i, e) in edges.iter().enumerate() {
        let spec = AttemptSpec {
            me,
            target: e.initiator.then_some(e.peer),
            attempt: e.attempt,
            bind: SocketAddr::new(bind_ip, 0),
            rdv_data: data,
            nat_pair: e.nat_pair.clone(),
            wait,
            relay: true,
        };
        let (tcfg, tls, log, peer) = (tcfg.clone(), tls.clone(), log.clone(), e.peer);
        set.spawn(async move {
            let r = async {
                let mut sig = connect_signaller(json, wait).await?;
                let a = peer_attempt::<T>(&mut sig, &spec, tcfg, tls, &log).await?;
                established(peer, a)
            }
            .await;
            (i, r)
        });
    }
    let mut out: Vec<Option<io::Result<Established<T>>>> = edges.iter().map(|_| None).collect();
    while let Some(j) = set.join_next().await {
        match j {
            Ok((i, r)) => out[i] = Some(r),
            Err(e) => std::panic::resume_unwind(e.into_panic()),
        }
    }
    out.into_iter()
        .map(|r| r.expect("every edge joined"))
        .collect()
}

fn established<T: Transport>(peer: u32, a: Attempt<T>) -> io::Result<Established<T>> {
    let r = &a.report;
    if r.remote != peer {
        return Err(io::Error::other(format!(
            "edge to {peer}: rendezvous paired us with {}",
            r.remote
        )));
    }
    let Some(conn) = a.conn else {
        return Err(io::Error::other(format!(
            "edge to {peer}: {} (punch: {}; relay: {})",
            r.method,
            r.error.as_deref().unwrap_or("-"),
            r.relay_error.as_deref().unwrap_or("-"),
        )));
    };
    Ok(Established {
        peer,
        conn,
        relayed: r.relay_ok == Some(true),
        report: a.report,
        transport: a.transport,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_attempt_is_symmetric_and_unique() {
        assert_eq!(edge_attempt(1, 3), edge_attempt(3, 1));
        assert_eq!(edge_attempt(0, 4), 4);
        assert_eq!(edge_attempt(2, 1), (1 << 16) | 2);
        let mut seen = std::collections::HashSet::new();
        for a in 0..20 {
            for b in a + 1..20 {
                assert_eq!(edge_attempt(a, b), edge_attempt(b, a));
                assert!(seen.insert(edge_attempt(a, b)), "collision {a}-{b}");
            }
        }
    }

    #[test]
    fn relay_elapsed_counts_from_punch_deadline() {
        let punch = PunchPlan {
            at_ns: 1_000,
            timeout_ms: 5,
        };
        // Punch deadline 5_001_000; relay at 6_000_000, connected 2_000_000 later.
        assert_eq!(relay_elapsed_ns(punch, 6_000_000, 2_000_000), 2_999_000);
        assert_eq!(relay_elapsed_ns(punch, 0, 0), 0, "saturates");
    }
}
