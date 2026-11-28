//! Peer side of the rendezvous protocol: signalling connection, registration (reflexive address
//! discovery over the data transport) and one complete punch attempt.

use crate::punch::{hello, method_for, punch, spawn_acceptor, PunchTransport, HELLO_TIMEOUT};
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

/// One printed result line per attempt (M10).
#[derive(Clone, Debug, Serialize)]
pub struct AttemptReport {
    pub attempt: u32,
    pub peer_id: u32,
    pub remote: u32,
    pub transport: &'static str,
    pub nat_pair: String,
    pub ok: bool,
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
    /// Bound on each wait for the rendezvous (registration, PunchAt).
    pub wait: Duration,
}

/// Result of [`peer_attempt`]. Keep `transport` alive as long as `conn` is used.
pub struct Attempt<T: Transport> {
    pub report: AttemptReport,
    pub conn: Option<T::Conn>,
    pub transport: Arc<T>,
}

/// Bind a fresh endpoint, register, (optionally) request the target, punch at the coordinated
/// instant, emit `Event::Punch`, and report the result to the rendezvous.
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
        sig.send(&Signal::Result {
            peer_id: remote,
            attempt: spec.attempt,
            ok,
            method: method_for(ok).into(),
            elapsed_ns: out.elapsed_ns,
        })
        .await?;
        let report = AttemptReport {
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
        };
        Ok::<_, io::Error>((report, out.conn))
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
