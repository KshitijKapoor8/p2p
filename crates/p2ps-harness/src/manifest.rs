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
/// Mean cores used by one node over the run above which it is considered CPU-bound (INVALID).
pub const NODE_CORES_INVALID: f64 = 1.5;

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
    pub loss_check: Option<LossCheck>,
    /// (netns, "cc ssai ecn rmem_max wmem_max") per node; netlab mode only.
    pub node_sysctls: Vec<(String, String)>,
    /// (node, user+sys CPU seconds) and mean cores used over the run window.
    pub node_cpu: Vec<(String, f64, f64)>,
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
        loss_check: Option<LossCheck>,
        node_cpu: Vec<(String, f64)>,
    ) -> Result<Self> {
        let wall_s = (end_ns.saturating_sub(t0_ns)) as f64 / 1e9 + 2.0;
        let node_cpu: Vec<(String, f64, f64)> = node_cpu
            .into_iter()
            .map(|(n, c)| (n, c, c / wall_s))
            .collect();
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
        if let Some(r) = loss_check.as_ref().and_then(|l| l.invalid_reason()) {
            invalid.push(r);
        }
        let node_sysctls = if rc.net.mode == "netlab" {
            node_sysctls(join.len())
        } else {
            vec![]
        };
        let want_cc = if rc.transport_params.cc == "bbr" {
            "bbr"
        } else {
            "cubic"
        };
        for (ns, v) in &node_sysctls {
            let f: Vec<&str> = v.split_whitespace().collect();
            let mx = (rc.transport_params.sock_buf as u64).to_string();
            if f.len() != 5
                || f[0] != want_cc
                || f[1] != "0"
                || f[2] != "0"
                || f[3].parse::<u64>().unwrap_or(0) < mx.parse().unwrap()
                || f[4].parse::<u64>().unwrap_or(0) < mx.parse().unwrap()
            {
                invalid.push(format!("{ns} sysctl mismatch: {v}"));
            }
        }
        for (n, _, cores) in &node_cpu {
            // Each node runs a 2-worker tokio runtime; sustained >1.5 cores means it was CPU-bound.
            if *cores > NODE_CORES_INVALID {
                invalid.push(format!(
                    "{n} used {cores:.2} cores (> {NODE_CORES_INVALID})"
                ));
            }
        }
        if rc.net.mode == "loopback" {
            invalid.push("loopback mode: sanity only, no network emulation".into());
        }
        Ok(Self {
            git_sha: env!("P2PS_BUILD_SHA").to_string(),
            git_dirty: env!("P2PS_BUILD_DIRTY") == "true",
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
            loss_check,
            node_sysctls,
            node_cpu,
            invalid_reasons: invalid,
        })
    }
}

/// Raw qdisc counters for one access-link port (netlab mode).
#[derive(Serialize, Clone, Debug, Default)]
pub struct QdiscCounters {
    pub ns: String,
    pub dev: String,
    pub netem_sent_pkts: u64,
    pub netem_dropped: u64,
    pub tbf_dropped: u64,
    /// Raw `tc -s qdisc show` text (records the exact netem/tbf parameters applied).
    pub raw: String,
}

/// Per-node readback of fairness-relevant sysctls from inside each node netns.
pub fn node_sysctls(n: usize) -> Vec<(String, String)> {
    (0..n)
        .map(|i| {
            let ns = format!("p2ps-n{i}");
            let v = sh(
                "ip",
                &[
                    "netns",
                    "exec",
                    &ns,
                    "sysctl",
                    "-n",
                    "net.ipv4.tcp_congestion_control",
                    "net.ipv4.tcp_slow_start_after_idle",
                    "net.ipv4.tcp_ecn",
                    "net.core.rmem_max",
                    "net.core.wmem_max",
                ],
            );
            (ns, v.split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .collect()
}

/// Parse `tc -s qdisc show` output: (netem sent pkts, netem dropped, tbf dropped).
pub fn parse_tc_stats(s: &str) -> (u64, u64, u64) {
    let (mut kind, mut out) = ("", (0, 0, 0));
    for line in s.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("qdisc ") {
            kind = if rest.starts_with("netem") {
                "netem"
            } else if rest.starts_with("tbf") {
                "tbf"
            } else {
                ""
            };
        } else if let Some(rest) = l.strip_prefix("Sent ") {
            let w: Vec<&str> = rest.split_whitespace().collect();
            let pkts = w.get(2).and_then(|x| x.parse().ok()).unwrap_or(0);
            let dropped = w
                .iter()
                .position(|x| *x == "(dropped")
                .and_then(|i| w.get(i + 1))
                .and_then(|x| x.trim_end_matches(',').parse().ok())
                .unwrap_or(0);
            match kind {
                "netem" => {
                    out.0 = pkts;
                    out.1 = dropped;
                }
                "tbf" => out.2 = dropped,
                _ => {}
            }
        }
    }
    out
}

/// Snapshot counters of every access-link port for nodes 0..n.
pub fn snapshot_qdiscs(n: usize) -> Vec<QdiscCounters> {
    let mut v = Vec::new();
    for i in 0..n {
        for dev in [format!("a{i}"), format!("b{i}")] {
            let ns = format!("p2ps-m{i}");
            let out = sh(
                "ip",
                &[
                    "netns", "exec", &ns, "tc", "-s", "qdisc", "show", "dev", &dev,
                ],
            );
            let (s, d, t) = parse_tc_stats(&out);
            v.push(QdiscCounters {
                ns,
                dev,
                netem_sent_pkts: s,
                netem_dropped: d,
                tbf_dropped: t,
                raw: out,
            });
        }
    }
    v
}

/// Measured vs configured loss for one run (netlab mode).
#[derive(Serialize, Clone, Debug, Default)]
pub struct LossCheck {
    pub configured_path_loss: f64,
    /// Netem's own (PRNG) drops / packets offered to netem, pooled over all ports. tbf drops are
    /// excluded from the numerator but included in the denominator (they were offered to netem).
    pub measured_link_loss: f64,
    /// 1 - (1 - link)^2: a path crosses two netem qdiscs.
    pub implied_path_loss: f64,
    /// Packets offered to netem (= netem Sent + netem dropped, the latter including tbf drops).
    pub packets: u64,
    pub tbf_dropped: u64,
    pub before: Vec<QdiscCounters>,
    pub after: Vec<QdiscCounters>,
}

impl LossCheck {
    pub fn compute(
        configured_pct: f64,
        before: Vec<QdiscCounters>,
        after: Vec<QdiscCounters>,
    ) -> Self {
        // Kernel accounting, verified on 6.18 (JOURNAL 2026-11-27, netlab calibration): a tbf
        // child drop is also counted in the parent netem's `dropped`, and netem's `Sent` counts
        // only packets dequeued from the child, i.e. it excludes tbf drops. So
        //   offered to netem = netem Sent + netem dropped   (dropped includes tbf drops)
        //   netem's own loss = netem dropped - tbf dropped.
        let (mut offered, mut drop, mut tbf) = (0u64, 0u64, 0u64);
        for (b, a) in before.iter().zip(&after) {
            let sent = a.netem_sent_pkts.saturating_sub(b.netem_sent_pkts);
            let nd = a.netem_dropped.saturating_sub(b.netem_dropped);
            let td = a.tbf_dropped.saturating_sub(b.tbf_dropped);
            offered += sent + nd;
            drop += nd.saturating_sub(td);
            tbf += td;
        }
        let link = if offered > 0 {
            drop as f64 / offered as f64
        } else {
            0.0
        };
        Self {
            configured_path_loss: configured_pct / 100.0,
            measured_link_loss: link,
            implied_path_loss: 1.0 - (1.0 - link).powi(2),
            packets: offered,
            tbf_dropped: tbf,
            before,
            after,
        }
    }

    /// DESIGN §8: INVALID if measured is outside ±30% (relative) of configured.
    pub fn invalid_reason(&self) -> Option<String> {
        let (c, m) = (self.configured_path_loss, self.implied_path_loss);
        let bad = if c == 0.0 {
            m > 0.001
        } else {
            (m - c).abs() / c > 0.30
        };
        bad.then(|| format!("measured path loss {m:.4} vs configured {c:.4}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tc_output() {
        let s = "qdisc netem 1: root refcnt 2 limit 100000 delay 20ms loss 1%\n Sent 150000 bytes 1000 pkt (dropped 12, overlimits 0 requeues 0)\n backlog 0b 0p requeues 0\nqdisc tbf 10: parent 1: rate 4Mbit burst 32Kb lat 500ms\n Sent 140000 bytes 988 pkt (dropped 2, overlimits 5 requeues 0)\n";
        assert_eq!(parse_tc_stats(s), (1000, 12, 2));
    }

    #[test]
    fn loss_check_flags() {
        let q = |s, d| QdiscCounters {
            netem_sent_pkts: s,
            netem_dropped: d,
            ..Default::default()
        };
        let ok = LossCheck::compute(2.0, vec![q(0, 0)], vec![q(99_000, 1_000)]);
        assert!((ok.implied_path_loss - 0.0199).abs() < 1e-3);
        assert!(ok.invalid_reason().is_none());
        let bad = LossCheck::compute(5.0, vec![q(0, 0)], vec![q(99_000, 1_000)]);
        assert!(bad.invalid_reason().is_some());
    }

    /// Real `tc -s qdisc show dev b1` in p2ps-m1 (kernel 6.18.65, iproute2 7.3.0) after 20000
    /// probe packets at 7.7 Mbps into a 4 Mbps tbf, netem link loss 2.53206%. Probe receiver saw
    /// 10157 lost of 20000. netem dropped 9844 = 505 own + 9339 tbf; Sent 10157 excludes tbf drops.
    const REAL_B1: &str =
        "qdisc netem 1: root refcnt 17 limit 100000 delay 20ms loss 2.53206% seed 21002
 Sent 12613806 bytes 10157 pkt (dropped 9844, overlimits 0 requeues 0) 
 backlog 0b 0p requeues 0
qdisc tbf 10: parent 1: rate 4Mbit burst 32Kb lat 100ms 
 Sent 12613806 bytes 10157 pkt (dropped 9339, overlimits 113105 requeues 0) 
 backlog 0b 0p requeues 0
";
    /// Same run, `dev a2` in p2ps-m2 (20 Mbps tbf, no tbf drops).
    const REAL_A2: &str =
        "qdisc netem 1: root refcnt 17 limit 100000 delay 20ms loss 2.53206% seed 21005
 Sent 12225168 bytes 9846 pkt (dropped 313, overlimits 0 requeues 0) 
 backlog 0b 0p requeues 0
qdisc tbf 10: parent 1: rate 20Mbit burst 32Kb lat 100ms 
 Sent 12225168 bytes 9846 pkt (dropped 0, overlimits 0 requeues 0) 
 backlog 0b 0p requeues 0
";

    fn counters(raw: &str) -> QdiscCounters {
        let (s, d, t) = parse_tc_stats(raw);
        QdiscCounters {
            netem_sent_pkts: s,
            netem_dropped: d,
            tbf_dropped: t,
            ..Default::default()
        }
    }

    #[test]
    fn real_kernel_tbf_drops_are_in_parent_netem_dropped() {
        assert_eq!(parse_tc_stats(REAL_B1), (10157, 9844, 9339));
        assert_eq!(parse_tc_stats(REAL_A2), (9846, 313, 0));
        let zero = QdiscCounters::default();
        let one = LossCheck::compute(5.0, vec![zero.clone()], vec![counters(REAL_B1)]);
        // 20000 probe packets + 1 background packet were offered to this netem.
        assert_eq!(one.packets, 20_001);
        assert_eq!(one.tbf_dropped, 9339);
        assert!((one.measured_link_loss - 505.0 / 20_001.0).abs() < 1e-12);
        // Within 1% relative of the configured per-qdisc 2.53206%. The old formula, whose
        // denominator omitted tbf drops, gave 505 / 10662 = 4.74% here.
        assert!((one.measured_link_loss - 0.0253206).abs() / 0.0253206 < 0.01);
        let both = LossCheck::compute(
            5.0,
            vec![zero.clone(), zero],
            vec![counters(REAL_B1), counters(REAL_A2)],
        );
        assert_eq!(both.packets, 20_001 + 10_159);
        assert!((both.measured_link_loss - 818.0 / 30_160.0).abs() < 1e-12);
    }
}
