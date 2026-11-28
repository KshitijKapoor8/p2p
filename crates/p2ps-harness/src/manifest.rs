//! Run manifest (DESIGN §10) and host CPU sampling.

use crate::config::{NatConfig, RunConfig};
use anyhow::{bail, Result};
use p2ps_rendezvous::server::RdvConfig;
use p2ps_rendezvous::Graph;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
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
    /// NAT runs only (DESIGN §7, §10).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nat: Option<NatManifest>,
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
        nat: Option<NatManifest>,
    ) -> Result<Self> {
        // Processes run from 2 s before the first phase (setup in NAT runs, else t0) to the end.
        let start_ns = nat.as_ref().map_or(t0_ns, |n| n.setup_start_ns);
        let wall_s = (end_ns.saturating_sub(start_ns)) as f64 / 1e9 + 2.0;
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
        let relay_sysctls = nat
            .as_ref()
            .and_then(|n| n.relay_sysctls.as_ref())
            .map(|v| ("p2ps-relay".to_string(), v.clone()));
        for (ns, v) in node_sysctls.iter().chain(relay_sysctls.iter()) {
            if !sysctls_ok(v, want_cc, rc.transport_params.sock_buf as u64) {
                invalid.push(format!("{ns} sysctl mismatch: {v}"));
            }
        }
        if let Some(n) = &nat {
            invalid.extend(n.invalid_reasons());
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
            nat,
            invalid_reasons: invalid,
        })
    }
}

/// "cc ssai ecn rmem_max wmem_max" read back from a netns matches DESIGN §5.
pub fn sysctls_ok(v: &str, want_cc: &str, sock_buf: u64) -> bool {
    let f: Vec<&str> = v.split_whitespace().collect();
    f.len() == 5
        && f[0] == want_cc
        && f[1] == "0"
        && f[2] == "0"
        && f[3].parse::<u64>().unwrap_or(0) >= sock_buf
        && f[4].parse::<u64>().unwrap_or(0) >= sock_buf
}

/// A NAT gateway as found before the run.
#[derive(Serialize, Clone, Debug)]
pub struct Gateway {
    pub id: u32,
    pub netns: String,
    /// From the `p2ps-nat:<type>` comment of table `ip p2ps-nat`.
    pub label: String,
    /// SHA-256 of `nft -s -t list ruleset` (stateless, set contents omitted).
    pub ruleset_sha256: String,
}

/// The rendezvous process of a NAT run.
#[derive(Serialize, Clone, Debug)]
pub struct RdvManifest {
    /// `None` = loopback (runs in the harness's netns).
    pub netns: Option<String>,
    pub json: SocketAddr,
    pub data: SocketAddr,
    pub punch_timeout_ms: u64,
    pub relay_timeout_ms: u64,
    pub lead_rtts: u64,
    pub min_lead_ms: u64,
    pub wait_ms: u64,
    pub relay_idle_ms: u64,
    pub relay_sock_buf: usize,
    pub exit_code: i32,
    /// It exited before the harness stopped it.
    pub crashed: bool,
}

impl RdvManifest {
    pub fn new(netns: Option<String>, json: SocketAddr, data: SocketAddr, c: &RdvConfig) -> Self {
        Self {
            netns,
            json,
            data,
            punch_timeout_ms: c.punch_timeout_ms,
            relay_timeout_ms: c.relay_timeout_ms,
            lead_rtts: c.lead_rtts,
            min_lead_ms: c.min_lead_ms,
            wait_ms: c.wait_ms,
            relay_idle_ms: c.relay_idle_ms,
            relay_sock_buf: c.relay_sock_buf,
            exit_code: 0,
            crashed: false,
        }
    }
}

/// One overlay edge's setup outcome, from both sides' `<node>.punch.jsonl`.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct EdgeRecord {
    /// a < b.
    pub a: u32,
    pub b: u32,
    pub attempt: u32,
    /// "type(a)/type(b)".
    pub nat_pair: String,
    /// The common method of both sides (punched | relayed | ...), else "<a's>|<b's>".
    pub method: String,
    /// Max over both sides.
    pub punch_elapsed_ns: Option<u64>,
    pub relay_elapsed_ns: Option<u64>,
    /// When the edge was usable on both sides (max over sides); `None` = not established.
    pub up_ns: Option<u64>,
}

/// Sum over all relay sessions.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct RelayTotals {
    pub sessions: u64,
    pub relayed_bytes: u64,
    pub dropped_dgrams: u64,
    pub dropped_after_pair: u64,
    pub framing_bytes: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct NatManifest {
    pub types: BTreeMap<String, String>,
    pub gateways: Vec<Gateway>,
    pub rendezvous: RdvManifest,
    /// "cc ssai ecn rmem_max wmem_max" read back in p2ps-relay (netlab only).
    pub relay_sysctls: Option<String>,
    pub setup_start_ns: u64,
    pub t0_ns: u64,
    pub setup_ms: u64,
    pub edges: Vec<EdgeRecord>,
    /// (a, b), sorted.
    pub relayed_edges: Vec<(u32, u32)>,
    /// The rendezvous's `relayed` report lines, verbatim.
    pub relay_sessions: Vec<Value>,
    pub relay_totals: RelayTotals,
    /// rdv.jsonl was present with at least one report line.
    pub rdv_log_ok: bool,
}

/// Time the side's connection became usable: punch at_ns + elapsed, or relay at_ns + connect.
fn side_up(v: &Value) -> Option<u64> {
    let u = |k: &str| v.get(k).and_then(Value::as_u64);
    if v.get("ok") == Some(&Value::Bool(true)) {
        Some(u("at_ns")? + u("elapsed_ns")?)
    } else if v.get("relay_ok") == Some(&Value::Bool(true)) {
        Some(u("relay_at_ns")? + u("relay_connect_ns")?)
    } else {
        None
    }
}

/// Combine the two sides' attempt reports (`None` = missing) of edge (a, b).
pub fn edge_record(
    a: u32,
    b: u32,
    attempt: u32,
    nat_pair: String,
    ra: Option<&Value>,
    rb: Option<&Value>,
) -> EdgeRecord {
    let method = |r: Option<&Value>| {
        r.and_then(|v| v.get("method"))
            .and_then(Value::as_str)
            .unwrap_or("missing")
            .to_string()
    };
    let (ma, mb) = (method(ra), method(rb));
    let max_of = |k: &str| {
        [ra, rb]
            .iter()
            .filter_map(|r| r.and_then(|v| v.get(k)).and_then(Value::as_u64))
            .max()
    };
    let up = match (ra.and_then(side_up), rb.and_then(side_up)) {
        (Some(x), Some(y)) => Some(x.max(y)),
        _ => None,
    };
    EdgeRecord {
        a,
        b,
        attempt,
        nat_pair,
        method: if ma == mb { ma } else { format!("{ma}|{mb}") },
        punch_elapsed_ns: max_of("elapsed_ns"),
        relay_elapsed_ns: max_of("relay_elapsed_ns"),
        up_ns: up,
    }
}

/// Parse a JSON-lines file; `None` if it cannot be read. Unparseable lines are skipped.
pub fn read_jsonl(p: &Path) -> Option<Vec<Value>> {
    let s = std::fs::read_to_string(p).ok()?;
    Some(
        s.lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect(),
    )
}

pub fn relay_totals(sessions: &[Value]) -> RelayTotals {
    let sum = |k: &str| {
        sessions
            .iter()
            .filter_map(|v| v.get(k).and_then(Value::as_u64))
            .sum()
    };
    RelayTotals {
        sessions: sessions.len() as u64,
        relayed_bytes: sum("relayed_bytes"),
        dropped_dgrams: sum("dropped_dgrams"),
        dropped_after_pair: sum("dropped_after_pair"),
        framing_bytes: sum("framing_bytes"),
    }
}

impl NatManifest {
    /// Assemble from the run directory after all processes exited: `<node>.punch.jsonl` per
    /// node (node names: "src", "p<i>") and the rendezvous's `rdv.jsonl`.
    #[allow(clippy::too_many_arguments)]
    pub fn collect(
        nat: &NatConfig,
        dir: &Path,
        graph: &Graph,
        gateways: Vec<Gateway>,
        rendezvous: RdvManifest,
        relay_sysctls: Option<String>,
        setup_start_ns: u64,
        t0_ns: u64,
    ) -> Self {
        let mut reports: HashMap<(u32, u32), Value> = HashMap::new();
        for i in 0..graph.n {
            let name = if i == 0 {
                "src".into()
            } else {
                format!("p{i}")
            };
            for v in read_jsonl(&dir.join(format!("{name}.punch.jsonl"))).unwrap_or_default() {
                let id = |k: &str| v.get(k).and_then(Value::as_u64).map(|x| x as u32);
                if let (Some(me), Some(r)) = (id("peer_id"), id("remote")) {
                    reports.insert((me, r), v);
                }
            }
        }
        let mut edges = Vec::new();
        for (a, adj) in graph.adj.iter().enumerate() {
            for &b in adj.iter().filter(|&&b| b > a) {
                let (a, b) = (a as u32, b as u32);
                edges.push(edge_record(
                    a,
                    b,
                    p2ps_rendezvous::client::edge_attempt(a, b),
                    nat.nat_pair(a as usize, b as usize),
                    reports.get(&(a, b)),
                    reports.get(&(b, a)),
                ));
            }
        }
        let mut relayed_edges: Vec<(u32, u32)> = edges
            .iter()
            .filter(|e| e.method == "relayed")
            .map(|e| (e.a, e.b))
            .collect();
        relayed_edges.sort_unstable();
        let rdv = read_jsonl(&dir.join("rdv.jsonl"));
        let rdv_log_ok = rdv.as_ref().is_some_and(|v| !v.is_empty());
        let relay_sessions: Vec<Value> = rdv
            .unwrap_or_default()
            .into_iter()
            .filter(|v| v.get("rdv").and_then(Value::as_str) == Some("relayed"))
            .collect();
        Self {
            types: nat.types.clone(),
            gateways,
            rendezvous,
            relay_sysctls,
            setup_start_ns,
            t0_ns,
            setup_ms: nat.setup_ms,
            edges,
            relayed_edges,
            relay_totals: relay_totals(&relay_sessions),
            relay_sessions,
            rdv_log_ok,
        }
    }

    /// NAT INVALID reasons (DESIGN §8).
    pub fn invalid_reasons(&self) -> Vec<String> {
        let mut v = Vec::new();
        let list = |f: &dyn Fn(&EdgeRecord) -> bool| {
            self.edges
                .iter()
                .filter(|e| f(e))
                .map(|e| format!("{}-{}", e.a, e.b))
                .collect::<Vec<_>>()
        };
        let down = list(&|e| e.up_ns.is_none());
        if !down.is_empty() {
            v.push(format!("edge_not_established: {}", down.join(" ")));
        }
        let late = list(&|e| e.up_ns.is_some_and(|u| u > self.t0_ns));
        if !late.is_empty() {
            v.push(format!("edge_up_after_t0: {}", late.join(" ")));
        }
        if self.relay_totals.dropped_after_pair > 0 {
            v.push(format!(
                "relay_drops_after_pair: {} datagrams",
                self.relay_totals.dropped_after_pair
            ));
        }
        if self.rendezvous.crashed {
            v.push(format!(
                "rendezvous_crashed: exited {} before the end of the run",
                self.rendezvous.exit_code
            ));
        }
        if !self.rdv_log_ok {
            v.push("rdv_log_missing".into());
        }
        v
    }
}

/// Names of all network namespaces (`ip netns list`).
pub fn netns_list() -> Vec<String> {
    sh("ip", &["netns", "list"])
        .lines()
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .collect()
}

/// The `p2ps-nat:<type>` label in `nft list table ip p2ps-nat` output.
pub fn parse_nat_label(table: &str) -> Option<String> {
    let i = table.find("comment \"p2ps-nat:")? + "comment \"p2ps-nat:".len();
    let rest = &table[i..];
    Some(rest[..rest.find('"')?].to_string())
}

/// Check gateway `p2ps-g<id>` against the config: it must exist iff the node is NATed, with
/// the configured label.
pub fn check_gateway(
    id: u32,
    want: Option<&str>,
    exists: bool,
    label: Option<&str>,
) -> std::result::Result<(), String> {
    match (want, exists) {
        (None, false) => Ok(()),
        (None, true) => Err(format!(
            "p2ps-g{id} exists but node {id} is public in the config"
        )),
        (Some(t), false) => Err(format!(
            "p2ps-g{id} missing; the config says node {id} is {t} (set P2PS_NAT)"
        )),
        (Some(t), true) if label == Some(t) => Ok(()),
        (Some(t), true) => Err(format!(
            "p2ps-g{id} is labelled {label:?}, the config says {t}"
        )),
    }
}

/// Before a netlab NAT run: verify every gateway's label against `nat.types`, and that the
/// relay netns exists. Any mismatch is an error (no run, no data).
pub fn nat_preflight(nat: &NatConfig, n_peers: usize) -> Result<Vec<Gateway>> {
    let ns = netns_list();
    if !ns.iter().any(|n| n == "p2ps-relay") {
        bail!("netns p2ps-relay missing: bring netlab up with P2PS_RELAY=1");
    }
    let mut gws = Vec::new();
    for id in 1..=n_peers as u32 {
        let gw = format!("p2ps-g{id}");
        let exists = ns.contains(&gw);
        let want = nat.type_of(id as usize);
        let label = exists
            .then(|| {
                parse_nat_label(&sh(
                    "ip",
                    &[
                        "netns", "exec", &gw, "nft", "list", "table", "ip", "p2ps-nat",
                    ],
                ))
            })
            .flatten();
        if let Err(e) = check_gateway(id, want, exists, label.as_deref()) {
            bail!("NAT preflight: {e}");
        }
        if let Some(label) = label {
            let rules = sh(
                "ip",
                &["netns", "exec", &gw, "nft", "-s", "-t", "list", "ruleset"],
            );
            gws.push(Gateway {
                id,
                netns: gw,
                label,
                ruleset_sha256: format!("{:x}", Sha256::digest(rules.as_bytes())),
            });
        }
    }
    Ok(gws)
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
            let v = ns_sysctls(&ns);
            (ns, v)
        })
        .collect()
}

/// "cc ssai ecn rmem_max wmem_max" as read inside netns `ns`.
pub fn ns_sysctls(ns: &str) -> String {
    let v = sh(
        "ip",
        &[
            "netns",
            "exec",
            ns,
            "sysctl",
            "-n",
            "net.ipv4.tcp_congestion_control",
            "net.ipv4.tcp_slow_start_after_idle",
            "net.ipv4.tcp_ecn",
            "net.core.rmem_max",
            "net.core.wmem_max",
        ],
    );
    v.split_whitespace().collect::<Vec<_>>().join(" ")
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
    use serde_json::json;

    #[test]
    fn sysctl_check() {
        assert!(sysctls_ok("cubic 0 0 4194304 4194304", "cubic", 4 << 20));
        assert!(!sysctls_ok("cubic 0 0 212992 4194304", "cubic", 4 << 20));
        assert!(!sysctls_ok("bbr 0 0 4194304 4194304", "cubic", 4 << 20));
        assert!(!sysctls_ok("cubic 1 0 4194304 4194304", "cubic", 4 << 20));
        assert!(!sysctls_ok("", "cubic", 4 << 20));
    }

    #[test]
    fn nat_label_and_gateway_check() {
        let t = "table ip p2ps-nat {\n\tcomment \"p2ps-nat:eim-eif\"\n\tset udp_map {";
        assert_eq!(parse_nat_label(t).as_deref(), Some("eim-eif"));
        assert_eq!(parse_nat_label("Error: No such file"), None);
        assert!(check_gateway(1, None, false, None).is_ok());
        assert!(check_gateway(1, Some("edm"), true, Some("edm")).is_ok());
        assert!(check_gateway(1, None, true, Some("eim")).is_err());
        assert!(check_gateway(1, Some("edm"), false, None).is_err());
        assert!(check_gateway(1, Some("edm"), true, Some("eim")).is_err());
        assert!(check_gateway(1, Some("edm"), true, None).is_err());
    }

    fn punched(me: u32, remote: u32, at: u64, el: u64) -> Value {
        json!({"peer_id": me, "remote": remote, "ok": true, "method": "punched",
               "at_ns": at, "elapsed_ns": el, "relay_ok": null})
    }

    fn relayed(me: u32, remote: u32, el: u64, rat: u64, rc: u64, rel: u64) -> Value {
        json!({"peer_id": me, "remote": remote, "ok": false, "method": "relayed",
               "at_ns": 10, "elapsed_ns": el, "relay_ok": true, "relay_at_ns": rat,
               "relay_connect_ns": rc, "relay_elapsed_ns": rel})
    }

    #[test]
    fn edge_records() {
        let (a, b) = (punched(1, 2, 100, 5), punched(2, 1, 100, 9));
        let e = edge_record(1, 2, 7, "eim/eim".into(), Some(&a), Some(&b));
        assert_eq!(e.method, "punched");
        assert_eq!((e.punch_elapsed_ns, e.relay_elapsed_ns), (Some(9), None));
        assert_eq!(e.up_ns, Some(109));
        let (a, b) = (
            relayed(1, 3, 50, 200, 30, 70),
            relayed(3, 1, 50, 200, 40, 80),
        );
        let e = edge_record(1, 3, 3, "eim/edm".into(), Some(&a), Some(&b));
        assert_eq!(e.method, "relayed");
        assert_eq!(
            (e.punch_elapsed_ns, e.relay_elapsed_ns),
            (Some(50), Some(80))
        );
        assert_eq!(e.up_ns, Some(240));
        let e = edge_record(1, 3, 3, "eim/edm".into(), Some(&a), None);
        assert_eq!(e.method, "relayed|missing");
        assert_eq!(e.up_ns, None);
        let f = json!({"peer_id": 3, "remote": 1, "ok": false, "method": "relay-failed"});
        let e = edge_record(1, 3, 3, "eim/edm".into(), Some(&a), Some(&f));
        assert_eq!((e.method.as_str(), e.up_ns), ("relayed|relay-failed", None));
    }

    fn nat_manifest(edges: Vec<EdgeRecord>, sessions: Vec<Value>) -> NatManifest {
        let rc = RdvConfig::default();
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        NatManifest {
            types: BTreeMap::new(),
            gateways: vec![],
            rendezvous: RdvManifest::new(None, addr, addr, &rc),
            relay_sysctls: None,
            setup_start_ns: 0,
            t0_ns: 1000,
            setup_ms: 1,
            edges,
            relayed_edges: vec![],
            relay_totals: relay_totals(&sessions),
            relay_sessions: sessions,
            rdv_log_ok: true,
        }
    }

    #[test]
    fn nat_invalid_reasons() {
        let up = |a, b, up_ns| EdgeRecord {
            a,
            b,
            attempt: 0,
            nat_pair: String::new(),
            method: "punched".into(),
            punch_elapsed_ns: None,
            relay_elapsed_ns: None,
            up_ns,
        };
        let s = |d| json!({"rdv": "relayed", "relayed_bytes": 10, "dropped_after_pair": d});
        let ok = nat_manifest(vec![up(0, 1, Some(999))], vec![s(0), s(0)]);
        assert!(ok.invalid_reasons().is_empty());
        assert_eq!(ok.relay_totals.sessions, 2);
        assert_eq!(ok.relay_totals.relayed_bytes, 20);
        let mut bad = nat_manifest(
            vec![up(0, 1, None), up(1, 2, Some(1001)), up(0, 2, Some(5))],
            vec![s(0), s(3)],
        );
        bad.rendezvous.crashed = true;
        bad.rdv_log_ok = false;
        let r = bad.invalid_reasons();
        assert_eq!(r.len(), 5, "{r:?}");
        assert_eq!(r[0], "edge_not_established: 0-1");
        assert_eq!(r[1], "edge_up_after_t0: 1-2");
        assert!(r[2].starts_with("relay_drops_after_pair: 3"));
        assert!(r[3].starts_with("rendezvous_crashed"));
        assert_eq!(r[4], "rdv_log_missing");
    }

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
