//! Chunk source (DESIGN §2): seeded synthetic trace or an ffmpeg-segmented file.

use bytes::Bytes;
use p2ps_proto::Seq;

#[derive(Clone, Debug)]
pub struct TraceConfig {
    /// Mean bitrate (bits/s).
    pub bitrate_bps: u64,
    /// Chunk duration (ms).
    pub chunk_ms: u64,
    /// Coefficient of variation of the lognormal chunk size.
    pub cov: f64,
    pub n_chunks: u32,
    pub seed: u64,
}

/// Deterministic chunk sizes in bytes (same seed -> same trace in every arm).
pub fn synthetic_sizes(cfg: &TraceConfig) -> Vec<u32> {
    let _ = cfg;
    todo!("rust-implementer: source")
}

/// Sizes of pre-segmented files `dir/seg_%05d.*`, in seq order.
pub fn file_sizes(dir: &std::path::Path) -> std::io::Result<Vec<u32>> {
    let _ = dir;
    todo!("rust-implementer: source")
}

/// Deterministic filler payload for `seq` of `size` bytes.
pub fn payload(seq: Seq, size: u32) -> Bytes {
    let _ = (seq, size);
    todo!("rust-implementer: source")
}

/// Publish instant of `seq` given stream start `t0_ns`: chunk s is complete at t0 + (s+1)*D.
pub fn publish_ns(t0_ns: u64, chunk_ms: u64, seq: Seq) -> u64 {
    t0_ns + (seq as u64 + 1) * chunk_ms * 1_000_000
}
