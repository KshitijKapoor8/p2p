//! Chunk source (DESIGN §2): seeded synthetic trace or an ffmpeg-segmented file.

use bytes::Bytes;
use p2ps_proto::Seq;
use rand::{Rng, RngCore, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rand_distr::LogNormal;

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
    let mean = cfg.bitrate_bps as f64 / 8.0 * cfg.chunk_ms as f64 / 1000.0;
    let sigma2 = (1.0 + cfg.cov * cfg.cov).ln();
    let mu = mean.ln() - sigma2 / 2.0;
    let dist = LogNormal::new(mu, sigma2.sqrt()).expect("valid lognormal parameters");
    let mut rng = ChaCha8Rng::seed_from_u64(cfg.seed);
    let (lo, hi) = (mean / 4.0, mean * 4.0);
    (0..cfg.n_chunks)
        .map(|_| rng.sample(dist).clamp(lo, hi).round() as u32)
        .collect()
}

/// Parses `seg_NNNNN.ext` into `NNNNN`.
fn seg_number(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("seg_")?;
    let (num, _ext) = rest.split_once('.')?;
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    num.parse().ok()
}

/// Sizes of pre-segmented files `dir/seg_%05d.*`, in seq order.
pub fn file_sizes(dir: &std::path::Path) -> std::io::Result<Vec<u32>> {
    let mut segs = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Some(n) = entry.file_name().to_str().and_then(seg_number) else {
            continue;
        };
        let meta = entry.metadata()?;
        if !meta.is_file() {
            continue;
        }
        let size = u32::try_from(meta.len()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "segment larger than 4 GiB")
        })?;
        segs.push((n, size));
    }
    segs.sort_unstable_by_key(|&(n, _)| n);
    Ok(segs.into_iter().map(|(_, s)| s).collect())
}

/// Deterministic filler payload for `seq` of `size` bytes.
pub fn payload(seq: Seq, size: u32) -> Bytes {
    let mut buf = vec![0u8; size as usize];
    ChaCha8Rng::seed_from_u64(seq as u64).fill_bytes(&mut buf);
    Bytes::from(buf)
}

/// Publish instant of `seq` given stream start `t0_ns`: chunk s is complete at t0 + (s+1)*D.
pub fn publish_ns(t0_ns: u64, chunk_ms: u64, seq: Seq) -> u64 {
    t0_ns + (seq as u64 + 1) * chunk_ms * 1_000_000
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(seed: u64) -> TraceConfig {
        TraceConfig {
            bitrate_bps: 2_000_000,
            chunk_ms: 1000,
            cov: 0.3,
            n_chunks: 2000,
            seed,
        }
    }

    #[test]
    fn synthetic_deterministic_per_seed() {
        assert_eq!(synthetic_sizes(&cfg(1)), synthetic_sizes(&cfg(1)));
        assert_ne!(synthetic_sizes(&cfg(1)), synthetic_sizes(&cfg(2)));
        assert_eq!(synthetic_sizes(&cfg(1)).len(), 2000);
    }

    #[test]
    fn synthetic_mean_and_cov() {
        let target = 250_000.0;
        let s = synthetic_sizes(&cfg(3));
        let n = s.len() as f64;
        let mean = s.iter().map(|&x| x as f64).sum::<f64>() / n;
        let var = s.iter().map(|&x| (x as f64 - mean).powi(2)).sum::<f64>() / (n - 1.0);
        let cov = var.sqrt() / mean;
        assert!((mean / target - 1.0).abs() < 0.05, "mean {mean}");
        assert!((cov - 0.3).abs() < 0.05, "cov {cov}");
        assert!(s.iter().all(|&x| (62_500..=1_000_000).contains(&x)));
    }

    #[test]
    fn seg_number_parses() {
        assert_eq!(seg_number("seg_00012.ts"), Some(12));
        assert_eq!(seg_number("seg_00012"), None);
        assert_eq!(seg_number("seg_x.ts"), None);
        assert_eq!(seg_number("other.ts"), None);
    }

    #[test]
    fn file_sizes_sorted_by_number() {
        let dir = std::env::temp_dir().join(format!(
            "p2ps-source-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("seg_00002.ts"), vec![0u8; 30]).unwrap();
        std::fs::write(dir.join("seg_00000.ts"), vec![0u8; 10]).unwrap();
        std::fs::write(dir.join("seg_00001.m4s"), vec![0u8; 20]).unwrap();
        std::fs::write(dir.join("playlist.m3u8"), b"x").unwrap();
        let got = file_sizes(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got.unwrap(), vec![10, 20, 30]);
    }

    #[test]
    fn payload_deterministic_and_sized() {
        assert_eq!(payload(5, 1000), payload(5, 1000));
        assert_ne!(payload(5, 1000), payload(6, 1000));
        assert_eq!(payload(5, 1000).len(), 1000);
        assert_eq!(payload(5, 0).len(), 0);
    }

    #[test]
    fn publish_ns_formula() {
        assert_eq!(publish_ns(10, 1000, 0), 10 + 1_000_000_000);
        assert_eq!(publish_ns(0, 500, 3), 2_000_000_000);
    }
}
