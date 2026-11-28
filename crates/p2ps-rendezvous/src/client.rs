//! Peer side of the rendezvous protocol: signalling connection, registration (reflexive address
//! discovery over the data transport) and one complete punch attempt, with optional relay
//! fallback (M100).

use crate::punch::{
    hello, method_for, overall_method, punch, punch_relayed, relay_method_for, spawn_acceptor,
    Inbound, Kept, PunchOutcome, PunchTransport, HELLO_TIMEOUT,
};
use crate::relay::{parse_token, Token};
use crate::signal::{read_signal, write_signal, Signal};
use p2ps_metrics::{Event, EventLog};
use p2ps_transport::{Conn, PunchPlan, TlsMaterial, Transport, TransportConfig};
use serde::Serialize;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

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
    t: &T,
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
    let (relay, token, plan) = await_relay_at(sig, attempt, remote, wait).await?;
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
        let reflexive = register(sig, &*t, spec.me, spec.rdv_data, spec.attempt, spec.wait).await?;
        if let Some(target_id) = spec.target {
            sig.send(&Signal::Connect {
                target_id,
                attempt: spec.attempt,
            })
            .await?;
        }
        let (remote, raddr, plan) = await_punch_at(sig, spec.attempt, spec.wait).await?;
        let out = punch(&*t, spec.me, remote, raddr, plan, &mut inbound).await;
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
                &*t,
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
    let (report, conn) = res?;
    Ok(Attempt {
        report,
        conn,
        transport: t,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
