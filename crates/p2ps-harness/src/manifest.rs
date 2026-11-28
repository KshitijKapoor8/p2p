//! Run manifest (DESIGN §10) and host CPU sampling.

use crate::config::RunConfig;
use anyhow::Result;
use p2ps_rendezvous::Graph;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Peak host CPU (fraction of all cores) above which a run is INVALID.
pub const CPU_INVALID: f64 = 0.80;

pub fn sha256_file(p: &Path) -> Result<String> {
    let b = std::fs::read(p)?;
    Ok(format!("{:x}", Sha256::digest(&b)))
}

fn sh(cmd: &str, args: &[&str]) -> String {
    Command::new(cmd)
        .args(args)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn read_trim(p: &str) -> String {
    std::fs::read_to_string(p)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

#[derive(Serialize, Clone, Copy, Default, Debug)]
pub struct CpuStats {
    pub peak: f64,
    pub mean: f64,
    pub samples: usize,
}

pub struct CpuSampler {
    stop: Arc<AtomicBool>,
    out: Arc<Mutex<Vec<f64>>>,
    h: JoinHandle<()>,
}

fn proc_stat() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    let v: Vec<u64> = s
        .lines()
        .next()?
        .split_whitespace()
        .skip(1)
        .filter_map(|x| x.parse().ok())
        .collect();
    let idle = v.get(3)? + v.get(4).unwrap_or(&0);
    Some((v.iter().sum(), idle))
}

impl CpuSampler {
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let out = Arc::new(Mutex::new(Vec::new()));
        let (s, o) = (stop.clone(), out.clone());
        let h = std::thread::spawn(move || {
            let mut prev = proc_stat();
            while !s.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                let cur = proc_stat();
                if let (Some((t0, i0)), Some((t1, i1))) = (prev, cur) {
                    let dt = (t1 - t0) as f64;
                    if dt > 0.0 {
                        o.lock().unwrap().push(1.0 - (i1 - i0) as f64 / dt);
                    }
                }
                prev = cur;
            }
        });
        Self { stop, out, h }
    }
    pub fn stop(self) -> CpuStats {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.h.join();
        let v = self.out.lock().unwrap();
        CpuStats {
            peak: v.iter().cloned().fold(0.0, f64::max),
            mean: if v.is_empty() {
                0.0
            } else {
                v.iter().sum::<f64>() / v.len() as f64
            },
            samples: v.len(),
        }
    }
}

#[derive(Serialize)]
pub struct Manifest {
    pub git_sha: String,
    pub git_dirty: bool,
    pub config_path: String,
    pub config_sha256: String,
    pub config: RunConfig,
    pub seed: u64,
    pub kernel: String,
    pub cpu_model: String,
    pub cores: usize,
    pub quic_cc: String,
    pub tcp_cc_host: String,
    pub tcp_slow_start_after_idle_host: String,
    pub tls: &'static str,
    pub sock_buf: usize,
    pub quic_window: u64,
    pub t0_ns: u64,
    pub end_ns: u64,
    pub join_ns: Vec<u64>,
    pub graph: Graph,
    pub cpu: CpuStats,
    pub exits: Vec<(String, i32)>,
    pub invalid_reasons: Vec<String>,
}

impl Manifest {
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        rc: &RunConfig,
        config_path: &Path,
        config_sha: &str,
        t0_ns: u64,
        end_ns: u64,
        join: &[u64],
        graph: &Graph,
        cpu: CpuStats,
        exits: Vec<(String, i32)>,
    ) -> Result<Self> {
        let cpu_model = std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("model name"))
                    .and_then(|l| l.split(':').nth(1))
                    .map(|x| x.trim().to_string())
            })
            .unwrap_or_default();
        let mut invalid = Vec::new();
        if cpu.peak > CPU_INVALID {
            invalid.push(format!("cpu peak {:.2} > {CPU_INVALID}", cpu.peak));
        }
        for (n, c) in &exits {
            if *c != 0 {
                invalid.push(format!("{n} exited {c}"));
            }
        }
        if rc.net.mode == "loopback" {
            invalid.push("loopback mode: sanity only, no network emulation".into());
        }
        Ok(Self {
            git_sha: sh("git", &["rev-parse", "HEAD"]),
            git_dirty: !sh("git", &["status", "--porcelain", "--", "crates", "configs"]).is_empty(),
            config_path: config_path.display().to_string(),
            config_sha256: config_sha.to_string(),
            config: rc.clone(),
            seed: rc.seed,
            kernel: sh("uname", &["-r"]),
            cpu_model,
            cores: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(0),
            quic_cc: rc.transport_params.cc.clone(),
            tcp_cc_host: read_trim("/proc/sys/net/ipv4/tcp_congestion_control"),
            tcp_slow_start_after_idle_host: read_trim(
                "/proc/sys/net/ipv4/tcp_slow_start_after_idle",
            ),
            tls: "TLS1.3 TLS13_AES_128_GCM_SHA256 ring ECDSA-P256 no-resumption",
            sock_buf: rc.transport_params.sock_buf,
            quic_window: rc.transport_params.quic_window,
            t0_ns,
            end_ns,
            join_ns: join.to_vec(),
            graph: graph.clone(),
            cpu,
            exits,
            invalid_reasons: invalid,
        })
    }
}
