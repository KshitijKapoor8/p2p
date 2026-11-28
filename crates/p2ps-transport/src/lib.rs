//! Transport abstraction (DESIGN §4). Trait + types FROZEN at interface-freeze commit.
//!
//! Application code (peer, sched, playout) is generic over [`Transport`] and must never branch on
//! [`TransportKind`]. Only this crate knows how messages map onto streams/connections.

use p2ps_proto::{Chunk, Msg};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

mod common;
pub mod quic;
pub mod tcp;
#[cfg(test)]
mod tests;
pub mod tls;

/// Which arm. Used for manifests/logging and in the harness's dispatch only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    /// Control on 1 bidi stream; one fresh uni stream per chunk, priority = deadline order.
    QuicMulti,
    /// QUIC-multi with equal stream priorities (secondary ablation).
    QuicMultiRr,
    /// Everything (control + chunks) on one ordered bidi stream; byte-identical framing to TCP.
    QuicSingle,
    /// Control on 1 bidi stream; all chunks in order on 1 separate uni stream (secondary).
    QuicSingleData,
    /// TLS 1.3 over one TCP connection per neighbor; everything framed sequentially.
    Tcp,
}

impl TransportKind {
    pub fn name(self) -> &'static str {
        match self {
            TransportKind::QuicMulti => "quic-multi",
            TransportKind::QuicMultiRr => "quic-multi-rr",
            TransportKind::QuicSingle => "quic-single",
            TransportKind::QuicSingleData => "quic-single-data",
            TransportKind::Tcp => "tcp",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [
            Self::QuicMulti,
            Self::QuicMultiRr,
            Self::QuicSingle,
            Self::QuicSingleData,
            Self::Tcp,
        ]
        .into_iter()
        .find(|k| k.name() == s)
    }
}

/// Congestion controller. Linux TCP CC is set per netns via sysctl by netlab; this selects quinn's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cc {
    Cubic,
    Bbr,
    NewReno,
}

/// Fairness-relevant knobs (DESIGN §5). One value is shared by all arms of an experiment.
#[derive(Clone, Debug)]
pub struct TransportConfig {
    pub kind: TransportKind,
    pub cc: Cc,
    /// SO_SNDBUF and SO_RCVBUF for UDP and TCP sockets (bytes).
    pub sock_buf: usize,
    /// QUIC connection/stream receive window and send window (bytes).
    pub quic_window: u64,
    /// QUIC max concurrent uni streams.
    pub max_uni_streams: u64,
    /// QUIC initial MTU (PMTUD disabled).
    pub quic_initial_mtu: u16,
    /// Idle timeout (ms) for both transports' liveness.
    pub idle_timeout_ms: u64,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            kind: TransportKind::QuicMulti,
            cc: Cc::Cubic,
            sock_buf: 4 << 20,
            quic_window: 4 << 20,
            max_uni_streams: 1024,
            // 1500 - 20 (IPv4) - 8 (UDP): full-size packets, like TCP (review N1).
            quic_initial_mtu: 1472,
            idle_timeout_ms: 30_000,
        }
    }
}

/// Shared TLS material: one self-signed ECDSA P-256 cert used by every node of a run.
#[derive(Clone)]
pub struct TlsMaterial {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
}

impl TlsMaterial {
    /// Generate fresh material (server name "p2ps").
    pub fn generate() -> io::Result<Self> {
        tls::generate()
    }
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        std::fs::write(dir.join("cert.der"), &self.cert_der)?;
        std::fs::write(dir.join("key.der"), &self.key_der)
    }
    pub fn load(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            cert_der: std::fs::read(dir.join("cert.der"))?,
            key_der: std::fs::read(dir.join("key.der"))?,
        })
    }
}

/// Coordinated hole-punch instruction from the rendezvous (M100; `None` = plain dial).
#[derive(Clone, Copy, Debug)]
pub struct PunchPlan {
    /// CLOCK_MONOTONIC ns at which both sides start the simultaneous open.
    pub at_ns: u64,
    /// Give up (caller then falls back to relay) after this long.
    pub timeout_ms: u64,
}

/// Per-connection counters (application-layer bytes incl. our 6-byte framing).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConnStats {
    pub ctrl_tx: u64,
    pub ctrl_rx: u64,
    pub data_tx: u64,
    pub data_rx: u64,
    /// Dial start -> connection usable (TCP: SYN..TLS finished; QUIC: Initial..handshake done).
    pub handshake_ns: u64,
}

pub trait Transport: Send + Sync + Sized + 'static {
    type Conn: Conn;

    /// Bind a listening endpoint. The same endpoint/port is used for dialing.
    fn bind(
        addr: SocketAddr,
        cfg: TransportConfig,
        tls: TlsMaterial,
    ) -> impl Future<Output = io::Result<Self>> + Send;

    fn connect(
        &self,
        remote: SocketAddr,
        punch: Option<PunchPlan>,
    ) -> impl Future<Output = io::Result<Self::Conn>> + Send;

    /// Next inbound connection.
    fn accept(&self) -> impl Future<Output = io::Result<(Self::Conn, SocketAddr)>> + Send;

    fn local_addr(&self) -> SocketAddr;
    fn kind(&self) -> TransportKind;
}

/// One neighbor link. Shared via `Arc`; `send_*` may be called concurrently from many tasks,
/// `recv` is called from a single reader task.
pub trait Conn: Send + Sync + 'static {
    /// Control message (anything except `Msg::Chunk`).
    fn send_ctrl(&self, m: &Msg) -> impl Future<Output = io::Result<()>> + Send;
    /// One chunk. `prio`: lower = more urgent. FIFO transports ignore it.
    /// Resolves when the chunk is handed to the transport (not when acked).
    fn send_chunk(&self, c: &Chunk, prio: i32) -> impl Future<Output = io::Result<()>> + Send;
    /// Next inbound message of either class. `Err` or `Ok(None)` = connection gone.
    fn recv(&self) -> impl Future<Output = io::Result<Option<Msg>>> + Send;
    fn stats(&self) -> ConnStats;
    fn close(&self);
}

pub type ArcConn<C> = Arc<C>;
