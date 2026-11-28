//! Peer side of a coordinated punch (DCUtR-style, RELATED_WORK §4), generic over `Transport`.
//!
//! Both peers call `Transport::connect(other_reflexive, Some(plan))` at the same instant while
//! their accept loops run. For QUIC the Initial packets are the punch packets and quinn retransmits
//! them. Both sides may end up with a dialed AND an accepted connection to each other; the one
//! DIALED by the lower peer id is kept and the other is closed ([`keep_dialed`]).

use p2ps_metrics::now_ns;
use p2ps_proto::{Msg, Role};
use p2ps_transport::{Conn, PunchPlan, Transport};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// How long an accepted connection may take to deliver its HELLO.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// An inbound connection whose HELLO has been read.
pub struct Inbound<C> {
    pub peer_id: u32,
    /// `listen_port` field of the HELLO (the dialer's local data port).
    pub listen_port: u16,
    /// Remote address as seen by our `accept()` (the dialer's reflexive address).
    pub addr: SocketAddr,
    pub conn: C,
}

/// The HELLO a dialer sends right after `connect` (QUIC: makes the control stream visible).
pub fn hello(peer_id: u32, listen_port: u16) -> Msg {
    Msg::Hello {
        peer_id,
        role: Role::Peer,
        listen_port,
    }
}

/// Accept connections on `t` forever, read each one's HELLO (in its own task) and forward it.
/// Connections that do not open with a HELLO within `hello_timeout` are closed.
pub fn spawn_acceptor<T: Transport>(
    t: Arc<T>,
    hello_timeout: Duration,
) -> (JoinHandle<()>, mpsc::Receiver<Inbound<T::Conn>>) {
    let (tx, rx) = mpsc::channel(64);
    let h = tokio::spawn(async move {
        while let Ok((conn, addr)) = t.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                match tokio::time::timeout(hello_timeout, conn.recv()).await {
                    Ok(Ok(Some(Msg::Hello {
                        peer_id,
                        listen_port,
                        ..
                    }))) => {
                        let _ = tx
                            .send(Inbound {
                                peer_id,
                                listen_port,
                                addr,
                                conn,
                            })
                            .await;
                    }
                    _ => conn.close(),
                }
            });
        }
    });
    (h, rx)
}

/// Tie-break: both peers keep the connection dialed by the lower peer id.
pub fn keep_dialed(me: u32, remote: u32) -> bool {
    me < remote
}

/// Event/report label for an outcome. Relay is M100, so a failure only says it is needed.
pub fn method_for(ok: bool) -> &'static str {
    if ok {
        "punched"
    } else {
        "relay-needed"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kept {
    Dialed,
    Accepted,
}

impl Kept {
    pub fn name(self) -> &'static str {
        match self {
            Kept::Dialed => "dialed",
            Kept::Accepted => "accepted",
        }
    }
}

pub struct PunchOutcome<C> {
    /// The single connection kept after the tie-break; `None` = punch failed.
    pub conn: Option<C>,
    pub kept: Option<Kept>,
    /// `at_ns` .. first usable connection (dialed or accepted) on success; `at_ns` .. give-up
    /// on failure.
    pub elapsed_ns: u64,
    /// A duplicate (the tie-break loser) was established and closed here.
    pub closed_duplicate: bool,
    /// Dial error, if the dial failed before the deadline.
    pub dial_error: Option<String>,
}

/// Punch towards `remote_id` at `remote` per `plan`. `inbound` must be fed by an acceptor on the
/// same transport ([`spawn_acceptor`]); inbound connections from other peers are closed.
///
/// Waits for the preferred connection ([`keep_dialed`]) until `at_ns + timeout_ms`; if only the
/// other one came up by then (or our dial failed), that one is kept instead. Both sides reach the
/// same choice unless the preferred connection completes within a few ms of the deadline.
pub async fn punch<T: Transport>(
    t: &T,
    me: u32,
    remote_id: u32,
    remote: SocketAddr,
    plan: PunchPlan,
    inbound: &mut mpsc::Receiver<Inbound<T::Conn>>,
) -> PunchOutcome<T::Conn> {
    let deadline_ns = plan.at_ns + plan.timeout_ms * 1_000_000;
    let deadline =
        tokio::time::Instant::now() + Duration::from_nanos(deadline_ns.saturating_sub(now_ns()));
    let port = t.local_addr().port();
    let dial = async {
        let c = t.connect(remote, Some(plan)).await?;
        c.send_ctrl(&hello(me, port)).await?;
        Ok::<_, std::io::Error>(c)
    };
    tokio::pin!(dial);
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);

    let prefer_dialed = keep_dialed(me, remote_id);
    let (mut dialed, mut accepted) = (None, None);
    let (mut dial_done, mut dial_error, mut first_ns) = (false, None, None);
    loop {
        let preferred_up = if prefer_dialed {
            dialed.is_some()
        } else {
            accepted.is_some()
        };
        let dial_failed_but_accepted = prefer_dialed && dial_done && accepted.is_some();
        if preferred_up || dial_failed_but_accepted {
            break;
        }
        tokio::select! {
            r = &mut dial, if !dial_done => {
                dial_done = true;
                match r {
                    Ok(c) => {
                        first_ns.get_or_insert_with(now_ns);
                        dialed = Some(c);
                    }
                    Err(e) => dial_error = Some(e.to_string()),
                }
            }
            Some(i) = inbound.recv() => {
                if i.peer_id == remote_id && accepted.is_none() {
                    first_ns.get_or_insert_with(now_ns);
                    accepted = Some(i.conn);
                } else {
                    i.conn.close();
                }
            }
            _ = &mut sleep => break,
        }
    }
    let (keep, other, kept) = match (prefer_dialed, dialed, accepted) {
        (true, Some(d), a) => (Some(d), a, Some(Kept::Dialed)),
        (false, d, Some(a)) => (Some(a), d, Some(Kept::Accepted)),
        (_, Some(d), None) => (Some(d), None, Some(Kept::Dialed)),
        (_, None, Some(a)) => (Some(a), None, Some(Kept::Accepted)),
        (_, None, None) => (None, None, None),
    };
    let closed_duplicate = other.is_some();
    if let Some(o) = other {
        o.close();
    }
    let end = if keep.is_some() {
        first_ns.unwrap_or_else(now_ns)
    } else {
        now_ns()
    };
    PunchOutcome {
        conn: keep,
        kept,
        elapsed_ns: end.saturating_sub(plan.at_ns),
        closed_duplicate,
        dial_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tie_break_is_antisymmetric() {
        assert!(keep_dialed(1, 2));
        assert!(!keep_dialed(2, 1));
        for (a, b) in [(0, 7), (9, 3), (5, 6)] {
            assert_ne!(keep_dialed(a, b), keep_dialed(b, a));
        }
    }

    #[test]
    fn labels() {
        assert_eq!(method_for(true), "punched");
        assert_eq!(method_for(false), "relay-needed");
        assert_eq!(Kept::Dialed.name(), "dialed");
        assert_eq!(Kept::Accepted.name(), "accepted");
        assert_eq!(
            hello(3, 9),
            Msg::Hello {
                peer_id: 3,
                role: Role::Peer,
                listen_port: 9
            }
        );
    }
}
