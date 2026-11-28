//! Out-of-band signalling between peers and the rendezvous: JSON lines over plain TCP.
//!
//! Identical for every transport arm and never part of the measured data path. `attempt` lets one
//! long-lived signalling connection run many punch attempts, each from a fresh data port, without
//! a late message from attempt i being mistaken for attempt i+1.

use serde::{Deserialize, Serialize};
use std::io;
use std::net::SocketAddr;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Longest accepted signalling line (bytes). Guards against a runaway peer.
const MAX_LINE: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Signal {
    /// peer -> rdv. `data_port` is the peer's LOCAL data port; it is matched against the
    /// `listen_port` of the HELLO the peer sends over its data transport.
    Register {
        peer_id: u32,
        data_port: u16,
        attempt: u32,
    },
    /// rdv -> peer: reflexive address of the peer's data endpoint as seen by the rendezvous.
    Observed { addr: SocketAddr, attempt: u32 },
    /// peer -> rdv: please coordinate a punch to `target_id` (same attempt).
    Connect { target_id: u32, attempt: u32 },
    /// rdv -> both peers: dial `addr` (the other peer's reflexive address) at `at_ns`.
    PunchAt {
        peer_id: u32,
        addr: SocketAddr,
        at_ns: u64,
        timeout_ms: u64,
        attempt: u32,
    },
    /// peer -> rdv: outcome of the punch towards `peer_id`.
    Result {
        peer_id: u32,
        attempt: u32,
        ok: bool,
        method: String,
        elapsed_ns: u64,
    },
    /// peer -> rdv: the punch to `target_id` failed; please relay (M100). Either side may send
    /// it; the rendezvous sets up one session per (pair, attempt) and ignores duplicates.
    Relay { target_id: u32, attempt: u32 },
    /// rdv -> both peers: connect to the relay session at `relay` at `at_ns` (the punch
    /// tie-break and TLS role rule apply unchanged). `token` (hex) is the session token; only the
    /// TCP relay uses it.
    RelayAt {
        peer_id: u32,
        relay: SocketAddr,
        token: String,
        at_ns: u64,
        timeout_ms: u64,
        attempt: u32,
    },
    /// rdv -> peer: a request could not be served (e.g. target never registered).
    Error { msg: String },
}

/// Write one signal as a JSON line.
pub async fn write_signal<W: AsyncWrite + Unpin>(w: &mut W, s: &Signal) -> io::Result<()> {
    let mut b = serde_json::to_vec(s).map_err(io::Error::other)?;
    b.push(b'\n');
    w.write_all(&b).await?;
    w.flush().await
}

/// Read one signal; `Ok(None)` on EOF. Malformed or oversized lines are errors.
pub async fn read_signal<R: AsyncBufRead + Unpin>(r: &mut R) -> io::Result<Option<Signal>> {
    let mut line = String::new();
    let n = (&mut *r)
        .take(MAX_LINE as u64 + 1)
        .read_line(&mut line)
        .await?;
    if n == 0 {
        return Ok(None);
    }
    if n > MAX_LINE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "signal line too long",
        ));
    }
    serde_json::from_str(line.trim_end())
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    fn all() -> Vec<Signal> {
        let addr: SocketAddr = "10.0.0.3:4433".parse().unwrap();
        vec![
            Signal::Register {
                peer_id: 1,
                data_port: 5000,
                attempt: 2,
            },
            Signal::Observed { addr, attempt: 2 },
            Signal::Connect {
                target_id: 2,
                attempt: 2,
            },
            Signal::PunchAt {
                peer_id: 2,
                addr,
                at_ns: 123,
                timeout_ms: 5000,
                attempt: 2,
            },
            Signal::Result {
                peer_id: 2,
                attempt: 2,
                ok: true,
                method: "punched".into(),
                elapsed_ns: 9,
            },
            Signal::Relay {
                target_id: 2,
                attempt: 2,
            },
            Signal::RelayAt {
                peer_id: 2,
                relay: addr,
                token: "00".repeat(16),
                at_ns: 5,
                timeout_ms: 5000,
                attempt: 2,
            },
            Signal::Error { msg: "x".into() },
        ]
    }

    #[tokio::test]
    async fn roundtrip_lines() {
        let mut buf = Vec::new();
        for s in all() {
            write_signal(&mut buf, &s).await.unwrap();
        }
        assert_eq!(buf.iter().filter(|&&b| b == b'\n').count(), all().len());
        let mut r = BufReader::new(&buf[..]);
        for s in all() {
            assert_eq!(read_signal(&mut r).await.unwrap(), Some(s));
        }
        assert_eq!(read_signal(&mut r).await.unwrap(), None);
    }

    #[test]
    fn wire_shape() {
        let v = serde_json::to_value(&all()[3]).unwrap();
        assert_eq!(v["type"], "punch_at");
        assert_eq!(v["addr"], "10.0.0.3:4433");
        let v = serde_json::to_value(&all()[6]).unwrap();
        assert_eq!(v["type"], "relay_at");
        assert_eq!(v["relay"], "10.0.0.3:4433");
    }

    #[tokio::test]
    async fn rejects_garbage_and_long_lines() {
        let mut r = BufReader::new(&b"{\"type\":\"nope\"}\n"[..]);
        assert!(read_signal(&mut r).await.is_err());
        let long = vec![b'a'; MAX_LINE + 10];
        let mut r = BufReader::new(&long[..]);
        assert!(read_signal(&mut r).await.is_err());
    }
}
