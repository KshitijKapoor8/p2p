//! Run / sweep TOML configs and the per-node JSON spec.

use anyhow::{bail, Context, Result};
use p2ps_peer::NodeConfig;
use p2ps_proto::Role;
use p2ps_rendezvous::client::{edge_attempt, EdgeSpec};
use p2ps_sched::SchedKind;
use p2ps_transport::{Cc, TransportConfig, TransportKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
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
    /// NAT-enabled streaming run (DESIGN §7): every overlay edge is set up through the
    /// rendezvous (punch, then relay fallback) in a fixed setup phase before t0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nat: Option<NatConfig>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NatConfig {
    /// Node id (as a string, a TOML key) -> NAT type (eim | edm | eim-adf | eim-eif). Nodes not
    /// listed are public. Must match the netlab gateways (`P2PS_NAT`), checked before the run.
    #[serde(default)]
    pub types: BTreeMap<String, String>,
    /// Length of the setup phase [setup_start, t0), identical for every arm and seed.
    #[serde(default = "default_setup_ms")]
    pub setup_ms: u64,
    #[serde(default = "default_5000")]
    pub punch_timeout_ms: u64,
    #[serde(default = "default_5000")]
    pub relay_timeout_ms: u64,
}

fn default_setup_ms() -> u64 {
    20_000
}

fn default_5000() -> u64 {
    5000
}

/// The NAT types netlab/up.sh can build.
pub const NAT_TYPES: [&str; 4] = ["eim", "edm", "eim-adf", "eim-eif"];

/// One-letter cell-id code of a NAT type.
pub fn nat_code(t: &str) -> char {
    match t {
        "eim" => 'e',
        "edm" => 'd',
        "eim-adf" => 'a',
        "eim-eif" => 'f',
        _ => '?',
    }
}

impl NatConfig {
    /// (id, type) in numeric id order. Keys are validated by [`RunConfig::validate`].
    pub fn sorted(&self) -> Vec<(u32, &str)> {
        let mut v: Vec<(u32, &str)> = self
            .types
            .iter()
            .filter_map(|(k, t)| Some((k.parse().ok()?, t.as_str())))
            .collect();
        v.sort_unstable();
        v
    }

    /// NAT type of node `id`, `None` if it is public.
    pub fn type_of(&self, id: usize) -> Option<&str> {
        self.sorted()
            .into_iter()
            .find(|&(i, _)| i as usize == id)
            .map(|(_, t)| t)
    }

    /// NAT label of node `id`: its type, or "none" for a public node.
    pub fn label(&self, id: usize) -> &str {
        self.type_of(id).unwrap_or("none")
    }

    /// "mytype/remotetype" for the edge me -> remote.
    pub fn nat_pair(&self, me: usize, remote: usize) -> String {
        format!("{}/{}", self.label(me), self.label(remote))
    }
}

/// Rendezvous addresses of a NAT run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RdvAddrs {
    /// JSON-lines signalling (TCP).
    pub json: SocketAddr,
    /// Data-transport listener (reflexive-address discovery).
    pub data: SocketAddr,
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
        if let Some(nat) = &self.nat {
            for (k, t) in &nat.types {
                let id: usize = k
                    .parse()
                    .with_context(|| format!("nat.types key {k:?} is not a node id"))?;
                if id < 1 || id > self.n_peers || id > 199 {
                    bail!(
                        "nat.types: node {id} out of range 1..={}",
                        self.n_peers.min(199)
                    );
                }
                if !NAT_TYPES.contains(&t.as_str()) {
                    bail!("nat.types: node {id}: unknown NAT type {t:?} (want {NAT_TYPES:?})");
                }
            }
            if !nat.types.is_empty() && self.net.mode != "netlab" {
                bail!("nat.types needs net.mode = netlab (loopback NAT runs: types = {{}})");
            }
            if nat.setup_ms == 0 {
                bail!("nat.setup_ms must be > 0");
            }
        }
        Ok(())
    }

    pub fn cell_id(&self) -> String {
        let nat = match &self.nat {
            None => String::new(),
            Some(n) if n.types.is_empty() && self.net.mode != "netlab" => "_natlo".into(),
            Some(n) if n.types.is_empty() => "_nat_pub".into(),
            Some(n) => {
                let codes: String = n
                    .sorted()
                    .into_iter()
                    .map(|(i, t)| format!("{i}{}", nat_code(t)))
                    .collect();
                format!("_nat_{codes}")
            }
        };
        format!(
            "{}{}_br{}k_loss{}_rtt{}_{}_s{}{nat}",
            self.transport,
            if self.topology == "star" { "_star" } else { "" },
            self.bitrate_bps / 1000,
            self.net.loss_pct,
            self.net.rtt_ms,
            self.net.burst,
            self.seed
        )
    }

    /// Local IP node `id` binds its data endpoints to: 192.168.id.2 behind a netlab NAT
    /// gateway, otherwise its public address.
    pub fn bind_ip(&self, id: usize) -> IpAddr {
        match &self.nat {
            Some(n) if self.net.mode == "netlab" && n.type_of(id).is_some() => {
                IpAddr::from([192, 168, id as u8, 2])
            }
            _ => self.addr(id).ip(),
        }
    }

    /// Rendezvous addresses: the p2ps-relay netns in netlab, 127.0.0.1 on loopback.
    pub fn rdv_addrs(&self) -> RdvAddrs {
        let (json, data) = match self.net.mode.as_str() {
            "netlab" => ("10.0.2.250:3480", "10.0.2.250:4433"),
            _ => ("127.0.0.1:20998", "127.0.0.1:20999"),
        };
        RdvAddrs {
            json: json.parse().unwrap(),
            data: data.parse().unwrap(),
        }
    }

    /// The overlay edges node `id` sets up in a NAT run. The later joiner of an edge is the
    /// initiator (ties: higher id), the same rule that picks the dialer in flat runs.
    pub fn edges_of(&self, id: usize, adj: &[usize], join: &[u64]) -> Vec<EdgeSpec> {
        let nat = self.nat.as_ref().expect("NAT run");
        adj.iter()
            .map(|&j| EdgeSpec {
                peer: j as u32,
                initiator: join[j] < join[id] || (join[j] == join[id] && j < id),
                attempt: edge_attempt(id as u32, j as u32),
                nat_pair: nat.nat_pair(id, j),
            })
            .collect()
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
    /// NAT runs: start of the edge setup phase (t0 = setup_start_ns + setup_ms).
    #[serde(default)]
    pub setup_start_ns: u64,
    /// NAT runs: local IP for the per-edge endpoints.
    pub bind_ip: IpAddr,
    /// NAT runs only: the rendezvous. `Some` selects the NAT node path.
    #[serde(default)]
    pub rdv: Option<RdvAddrs>,
    #[serde(default)]
    pub edges: Vec<EdgeSpec>,
    #[serde(default)]
    pub punch_timeout_ms: u64,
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
            setup_start_ns: 0,
            bind_ip: rc.addr(id).ip(),
            rdv: None,
            edges: vec![],
            punch_timeout_ms: 0,
        }
    }

    /// Path of this node's setup-phase attempt reports (one JSON line per edge).
    pub fn punch_log_path(&self) -> PathBuf {
        self.log_path
            .with_file_name(format!("{}.punch.jsonl", self.name))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn base(mode: &str) -> RunConfig {
        let mut rc: RunConfig =
            toml::from_str(include_str!("../../../configs/smoke-loopback.toml")).unwrap();
        rc.net.mode = mode.into();
        rc
    }

    fn nat(types: &[(&str, &str)]) -> NatConfig {
        toml::from_str::<NatConfig>(&format!(
            "types = {{ {} }}",
            types
                .iter()
                .map(|(k, v)| format!("\"{k}\" = \"{v}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .unwrap()
    }

    #[test]
    fn nat_config_defaults_and_unknown_fields() {
        let n: NatConfig = toml::from_str("").unwrap();
        assert!(n.types.is_empty());
        assert_eq!(
            (n.setup_ms, n.punch_timeout_ms, n.relay_timeout_ms),
            (20_000, 5000, 5000)
        );
        let n: NatConfig = toml::from_str("punch_timeout_ms = 0\n[types]\n1 = \"edm\"").unwrap();
        assert_eq!(n.punch_timeout_ms, 0);
        assert_eq!(n.type_of(1), Some("edm"));
        assert!(toml::from_str::<NatConfig>("setup = 1").is_err());
        // A flat config has no [nat] table and stays flat.
        assert!(base("loopback").nat.is_none());
    }

    #[test]
    fn nat_validation() {
        let check = |mode: &str, types: &[(&str, &str)]| {
            let mut rc = base(mode);
            rc.nat = Some(nat(types));
            rc.validate()
        };
        assert!(check("netlab", &[("1", "eim"), ("10", "eim-eif")]).is_ok());
        assert!(check("netlab", &[]).is_ok());
        assert!(
            check("loopback", &[]).is_ok(),
            "loopback only without types"
        );
        assert!(check("loopback", &[("1", "eim")]).is_err());
        assert!(
            check("netlab", &[("0", "eim")]).is_err(),
            "source is public"
        );
        assert!(check("netlab", &[("11", "eim")]).is_err(), "n_peers = 10");
        assert!(check("netlab", &[("x", "eim")]).is_err());
        assert!(check("netlab", &[("1", "cone")]).is_err());
        let mut rc = base("netlab");
        rc.nat = Some(NatConfig {
            setup_ms: 0,
            ..nat(&[])
        });
        assert!(rc.validate().is_err());
    }

    #[test]
    fn cell_id_nat_suffix() {
        let mut rc = base("netlab");
        let flat = rc.cell_id();
        assert!(flat.ends_with("_s1"), "{flat}");
        let types = [
            ("10", "eim-adf"),
            ("2", "edm"),
            ("1", "eim"),
            ("4", "eim-eif"),
        ];
        rc.nat = Some(nat(&types));
        assert_eq!(
            rc.cell_id(),
            format!("{flat}_nat_1e2d4f10a"),
            "numeric id order"
        );
        rc.nat = Some(nat(&[]));
        assert_eq!(rc.cell_id(), format!("{flat}_nat_pub"));
        let mut lo = base("loopback");
        lo.nat = Some(nat(&[]));
        assert_eq!(
            lo.cell_id(),
            format!("{}_natlo", base("loopback").cell_id())
        );
        assert_eq!(nat_code("x"), '?');
    }

    #[test]
    fn nat_pair_labels_and_addresses() {
        let mut rc = base("netlab");
        rc.nat = Some(nat(&[("1", "eim"), ("3", "edm")]));
        let n = rc.nat.as_ref().unwrap();
        assert_eq!(n.nat_pair(1, 3), "eim/edm");
        assert_eq!(n.nat_pair(3, 1), "edm/eim");
        assert_eq!(n.nat_pair(0, 3), "none/edm");
        assert_eq!(n.nat_pair(2, 0), "none/none");
        assert_eq!(rc.bind_ip(3), IpAddr::from([192, 168, 3, 2]));
        assert_eq!(
            rc.bind_ip(2),
            rc.addr(2).ip(),
            "public node binds its address"
        );
        assert_eq!(rc.rdv_addrs().json, "10.0.2.250:3480".parse().unwrap());
        assert_eq!(rc.rdv_addrs().data, "10.0.2.250:4433".parse().unwrap());
        let mut lo = base("loopback");
        lo.nat = Some(nat(&[]));
        assert_eq!(lo.bind_ip(1), IpAddr::from([127, 0, 0, 1]));
        assert_eq!(lo.rdv_addrs().json, "127.0.0.1:20998".parse().unwrap());
        assert_eq!(lo.rdv_addrs().data, "127.0.0.1:20999".parse().unwrap());
    }

    #[test]
    fn edges_initiator_is_later_joiner_and_attempts_match() {
        let mut rc = base("netlab");
        rc.nat = Some(nat(&[("1", "eim")]));
        let join = [0, 30, 20, 20];
        let adj = [vec![1, 2, 3], vec![0, 2], vec![0, 1, 3], vec![0, 2]];
        let all: Vec<Vec<EdgeSpec>> = (0..4).map(|i| rc.edges_of(i, &adj[i], &join)).collect();
        for (i, es) in all.iter().enumerate() {
            for e in es {
                let back = all[e.peer as usize]
                    .iter()
                    .find(|b| b.peer as usize == i)
                    .unwrap();
                assert_ne!(e.initiator, back.initiator, "exactly one initiator");
                assert_eq!(e.attempt, back.attempt);
            }
        }
        assert!(all[1][0].initiator, "1 joins after 0");
        assert_eq!(all[1][0].nat_pair, "eim/none");
        // Equal join times: the higher id initiates.
        assert!(all[3].iter().find(|e| e.peer == 2).unwrap().initiator);
    }
}
