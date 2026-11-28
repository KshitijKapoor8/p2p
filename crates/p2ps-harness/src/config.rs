//! Run / sweep TOML configs and the per-node JSON spec.

use anyhow::{bail, Context, Result};
use p2ps_peer::NodeConfig;
use p2ps_proto::Role;
use p2ps_sched::SchedKind;
use p2ps_transport::{Cc, TransportConfig, TransportKind};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunConfig {
    pub name: String,
    pub transport: String,
    pub seed: u64,
    pub n_peers: usize,
    pub k: usize,
    pub k_src: usize,
    pub stream_s: u64,
    pub chunk_ms: u64,
    pub bitrate_bps: u64,
    pub cov: f64,
    pub join_spread_ms: u64,
    /// "mesh" (default; seeded k-regular-ish P2P overlay) or "star" (client-server baseline:
    /// every peer's only neighbor is the source; same transport, same peer code).
    #[serde(default = "default_topology")]
    pub topology: String,
    pub peer: PeerParams,
    pub transport_params: TransportParams,
    pub net: NetConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerParams {
    pub delta_ms: u64,
    pub window: u32,
    pub bm_interval_ms: u64,
    pub tick_ms: u64,
    pub max_inflight: usize,
    pub req_timeout_ms: u64,
    pub startup_chunks: u32,
    pub start_lag: u32,
    /// random | rarest | edf | hybrid
    pub sched: String,
    pub urgent: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransportParams {
    /// cubic | bbr | newreno (quinn side; Linux TCP CC is a netns sysctl set by netlab)
    pub cc: String,
    pub sock_buf: usize,
    pub quic_window: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetConfig {
    /// loopback (no emulation; sanity only) | netlab
    pub mode: String,
    pub rtt_ms: u64,
    pub loss_pct: f64,
    /// random | ge
    pub burst: String,
    pub up_mbps: f64,
    pub down_mbps: f64,
    pub src_up_mbps: f64,
}

fn default_topology() -> String {
    "mesh".into()
}

impl RunConfig {
    pub fn load(p: &Path) -> Result<Self> {
        let s = std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?;
        Ok(toml::from_str(&s)?)
    }

    pub fn validate(&self) -> Result<()> {
        if TransportKind::parse(&self.transport).is_none() {
            bail!("unknown transport {}", self.transport);
        }
        parse_cc(&self.transport_params.cc)?;
        parse_sched(&self.peer.sched, self.peer.urgent)?;
        if self.net.mode == "loopback" && (self.net.loss_pct > 0.0 || self.net.rtt_ms > 0) {
            bail!("loopback mode cannot emulate loss/RTT; set them to 0 or use netlab");
        }
        if !matches!(self.topology.as_str(), "mesh" | "star") {
            bail!("topology must be mesh|star");
        }
        if !matches!(self.net.mode.as_str(), "loopback" | "netlab") {
            bail!("net.mode must be loopback|netlab");
        }
        Ok(())
    }

    pub fn cell_id(&self) -> String {
        format!(
            "{}{}_br{}k_loss{}_rtt{}_{}_s{}",
            self.transport,
            if self.topology == "star" { "_star" } else { "" },
            self.bitrate_bps / 1000,
            self.net.loss_pct,
            self.net.rtt_ms,
            self.net.burst,
            self.seed
        )
    }

    pub fn addr(&self, id: usize) -> SocketAddr {
        match self.net.mode.as_str() {
            "netlab" => format!("10.0.{}.{}:4433", id / 200, 10 + id % 200),
            _ => format!("127.0.0.1:{}", 21000 + id),
        }
        .parse()
        .unwrap()
    }
}

impl NetConfig {
    /// Apply this run's link conditions (netlab only), seeding netem with the run seed so the
    /// paired arms of a seed see identical per-qdisc loss PRNG streams. Returns the script output.
    pub fn shape(&self, seed: u64) -> Result<String> {
        let out = std::process::Command::new("netlab/shape.sh")
            .args([
                self.rtt_ms.to_string(),
                self.loss_pct.to_string(),
                self.burst.clone(),
                self.up_mbps.to_string(),
                self.down_mbps.to_string(),
                self.src_up_mbps.to_string(),
                (seed % 1_000_000).to_string(),
            ])
            .output()?;
        if !out.status.success() {
            bail!(
                "netlab/shape.sh failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn netns_for(&self, id: usize) -> Option<String> {
        (self.mode == "netlab").then(|| format!("p2ps-n{id}"))
    }
}

pub fn parse_cc(s: &str) -> Result<Cc> {
    Ok(match s {
        "cubic" => Cc::Cubic,
        "bbr" => Cc::Bbr,
        "newreno" => Cc::NewReno,
        _ => bail!("unknown cc {s}"),
    })
}

pub fn parse_sched(s: &str, urgent: usize) -> Result<SchedKind> {
    Ok(match s {
        "random" => SchedKind::Random,
        "rarest" => SchedKind::RarestFirst,
        "edf" => SchedKind::Edf,
        "hybrid" => SchedKind::Hybrid { urgent },
        _ => bail!("unknown scheduler {s}"),
    })
}

/// Everything one node process needs. Written as `<name>.spec.json` in the run dir.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeSpec {
    pub name: String,
    pub id: u32,
    pub is_source: bool,
    pub addr: SocketAddr,
    pub transport: String,
    pub cc: String,
    pub sock_buf: usize,
    pub quic_window: u64,
    pub config_hash: String,
    pub log_path: PathBuf,
    pub tls_dir: PathBuf,
    pub t0_ns: u64,
    pub join_ns: u64,
    pub end_ns: u64,
    pub chunk_ms: u64,
    pub peer: PeerParams,
    pub seed: u64,
    pub dial: Vec<(u32, SocketAddr)>,
    pub chunk_sizes: Vec<u32>,
}

impl NodeSpec {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        rc: &RunConfig,
        id: usize,
        config_hash: String,
        dir: &Path,
        t0_ns: u64,
        join_ns: u64,
        end_ns: u64,
        dial: Vec<(u32, SocketAddr)>,
        chunk_sizes: Vec<u32>,
    ) -> Self {
        let name = if id == 0 {
            "src".to_string()
        } else {
            format!("p{id}")
        };
        Self {
            log_path: dir.join(format!("{name}.jsonl")),
            name,
            id: id as u32,
            is_source: id == 0,
            addr: rc.addr(id),
            transport: rc.transport.clone(),
            cc: rc.transport_params.cc.clone(),
            sock_buf: rc.transport_params.sock_buf,
            quic_window: rc.transport_params.quic_window,
            config_hash,
            tls_dir: dir.to_path_buf(),
            t0_ns,
            join_ns,
            end_ns,
            chunk_ms: rc.chunk_ms,
            peer: rc.peer.clone(),
            // Per-node seed derived from the run seed: identical across arms.
            seed: rc.seed.wrapping_mul(1_000_003).wrapping_add(id as u64),
            dial,
            chunk_sizes,
        }
    }

    pub fn role(&self) -> Role {
        if self.is_source {
            Role::Source
        } else {
            Role::Peer
        }
    }

    pub fn transport_config(&self) -> Result<TransportConfig> {
        Ok(TransportConfig {
            kind: TransportKind::parse(&self.transport).context("transport")?,
            cc: parse_cc(&self.cc)?,
            sock_buf: self.sock_buf,
            quic_window: self.quic_window,
            ..TransportConfig::default()
        })
    }

    pub fn node_config(&self) -> NodeConfig {
        let p = &self.peer;
        NodeConfig {
            id: self.id,
            role: self.role(),
            t0_ns: self.t0_ns,
            join_ns: self.join_ns,
            end_ns: self.end_ns,
            chunk_ms: self.chunk_ms,
            delta_ms: p.delta_ms,
            window: p.window,
            bm_interval_ms: p.bm_interval_ms,
            tick_ms: p.tick_ms,
            max_inflight: p.max_inflight,
            req_timeout_ms: p.req_timeout_ms,
            startup_chunks: p.startup_chunks,
            start_lag: p.start_lag,
            sched: parse_sched(&p.sched, p.urgent).expect("validated"),
            seed: self.seed,
            dial: self.dial.clone(),
            chunk_sizes: self.chunk_sizes.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepConfig {
    pub base: PathBuf,
    pub name: String,
    pub transports: Vec<String>,
    pub loss_pct: Vec<f64>,
    pub rtt_ms: Vec<u64>,
    pub burst: Vec<String>,
    pub seeds: Vec<u64>,
    /// Optional bitrate axis (bits/s); defaults to the base config's bitrate.
    #[serde(default)]
    pub bitrate_bps: Vec<u64>,
}

/// Seeds outermost, transports innermost (rotated per seed): the arms of a pair run back-to-back.
pub fn sweep(
    path: &Path,
    out: &Path,
    mut run: impl FnMut(&RunConfig, &Path, &Path) -> Result<()>,
) -> Result<()> {
    let sc: SweepConfig = toml::from_str(&std::fs::read_to_string(path)?)?;
    let base = RunConfig::load(&sc.base)?;
    let bitrates = if sc.bitrate_bps.is_empty() {
        vec![base.bitrate_bps]
    } else {
        sc.bitrate_bps.clone()
    };
    let total = sc.seeds.len()
        * bitrates.len()
        * sc.loss_pct.len()
        * sc.rtt_ms.len()
        * sc.burst.len()
        * sc.transports.len();
    let mut i = 0;
    for (si, &seed) in sc.seeds.iter().enumerate() {
        for &br in &bitrates {
            for &loss in &sc.loss_pct {
                for &rtt in &sc.rtt_ms {
                    for burst in &sc.burst {
                        // Rotate arm order per seed so no arm always runs first (review N7).
                        let k = sc.transports.len();
                        let order: Vec<&String> =
                            (0..k).map(|j| &sc.transports[(j + si) % k]).collect();
                        for t in order {
                            i += 1;
                            let mut rc = base.clone();
                            rc.name = sc.name.clone();
                            rc.transport = t.clone();
                            rc.seed = seed;
                            rc.net.loss_pct = loss;
                            rc.net.rtt_ms = rtt;
                            rc.net.burst = burst.clone();
                            rc.bitrate_bps = br;
                            eprintln!("[{i}/{total}] {}", rc.cell_id());
                            if let Err(e) = run(&rc, &sc.base, out) {
                                eprintln!("run {} failed: {e:#}", rc.cell_id());
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
