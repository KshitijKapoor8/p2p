//! p2ps-harness: orchestrates runs (`run`, `sweep`) and runs single nodes (`node`).
//!
//! The only place outside p2ps-transport allowed to look at the transport kind (dispatch).

mod bulk;
mod config;
mod manifest;
mod punch;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use config::{NodeSpec, RunConfig};
use p2ps_metrics::{now_ns, Event, EventLog};
use p2ps_peer::Link;
use p2ps_rendezvous::client::establish_edges;
use p2ps_rendezvous::punch::PunchTransport;
use p2ps_rendezvous::server::RdvConfig;
use p2ps_transport::quic::QuicTransport;
use p2ps_transport::tcp::TcpTransport;
use p2ps_transport::{TlsMaterial, TransportConfig, TransportKind};
use rand::{Rng, SeedableRng};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(about = "p2ps experiment harness")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run one experiment from a TOML config.
    Run {
        config: PathBuf,
        #[arg(long, default_value = "results")]
        out: PathBuf,
        /// Override transport (for sweeps / quick checks).
        #[arg(long)]
        transport: Option<String>,
        #[arg(long)]
        seed: Option<u64>,
    },
    /// Run every cell x seed of a sweep TOML.
    Sweep {
        config: PathBuf,
        #[arg(long, default_value = "results")]
        out: PathBuf,
    },
    /// Internal: run a single node from its JSON spec.
    Node { spec: PathBuf },
    /// Stack calibration: single-connection bulk goodput (run server and client in two netns).
    Bulk {
        #[arg(long)]
        role: String,
        #[arg(long)]
        transport: String,
        /// server: listen addr; client: local bind addr
        #[arg(long)]
        addr: std::net::SocketAddr,
        /// client only: server addr
        #[arg(long)]
        remote: Option<std::net::SocketAddr>,
        #[arg(long)]
        tls_dir: PathBuf,
        #[arg(long, default_value_t = 30)]
        secs: u64,
        #[arg(long, default_value = "cubic")]
        cc: String,
    },
    /// Standalone hole-punch experiment (M10): `--role rendezvous|peer|gen-tls`.
    Punch {
        #[arg(long)]
        role: String,
        #[arg(long, default_value = "quic-multi")]
        transport: String,
        #[arg(long)]
        tls_dir: PathBuf,
        /// Rendezvous signalling (JSON-lines TCP) address: listen (rendezvous) or dial (peer).
        #[arg(long)]
        json: Option<std::net::SocketAddr>,
        /// Rendezvous data-transport address: listen (rendezvous) or dial (peer).
        #[arg(long)]
        data: Option<std::net::SocketAddr>,
        #[arg(long, default_value = "cubic")]
        cc: String,
        /// rendezvous: punch give-up time handed to peers.
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
        /// rendezvous: exit after this many seconds (default: run until Ctrl-C).
        #[arg(long)]
        secs: Option<u64>,
        /// peer: own peer id.
        #[arg(long)]
        id: Option<u32>,
        /// peer: id to request a punch to (omit on the passive side).
        #[arg(long)]
        target: Option<u32>,
        /// peer: local IP to bind (a fresh port is used per attempt).
        #[arg(long, default_value = "0.0.0.0")]
        bind: std::net::IpAddr,
        #[arg(long, default_value_t = 1)]
        attempts: u32,
        /// peer: NAT-pair label copied into the punch event (e.g. "eim-apdf/eim-apdf").
        #[arg(long, default_value = "none")]
        nat_pair: String,
        /// peer: max wait for each rendezvous step (registration, PunchAt), seconds.
        #[arg(long, default_value_t = 30)]
        wait_s: u64,
        /// peer: JSONL event log path.
        #[arg(long)]
        log: Option<PathBuf>,
        /// peer: fall back to the rendezvous's relay after a failed punch (M100).
        #[arg(long)]
        relay: bool,
        /// rendezvous: relay connect give-up time (default: --timeout-ms).
        #[arg(long)]
        relay_timeout_ms: Option<u64>,
        /// Socket buffers of the data transport and (rendezvous) the relay sockets.
        #[arg(long)]
        sock_buf: Option<usize>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Run {
            config,
            out,
            transport,
            seed,
        } => {
            let mut rc = RunConfig::load(&config)?;
            if let Some(t) = transport {
                rc.transport = t;
            }
            if let Some(s) = seed {
                rc.seed = s;
            }
            let dir = run(&rc, &config, &out)?;
            println!("{}", dir.display());
            Ok(())
        }
        Cmd::Sweep { config, out } => {
            config::sweep(&config, &out, |rc, src, out| run(rc, src, out).map(|_| ()))
        }
        Cmd::Node { spec } => node_main(&spec),
        Cmd::Bulk {
            role,
            transport,
            addr,
            remote,
            tls_dir,
            secs,
            cc,
        } => {
            if role == "gen-tls" {
                std::fs::create_dir_all(&tls_dir)?;
                return Ok(TlsMaterial::generate()?.save(&tls_dir)?);
            }
            let cfg = p2ps_transport::TransportConfig {
                kind: TransportKind::parse(&transport).context("transport")?,
                cc: config::parse_cc(&cc)?,
                ..Default::default()
            };
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            rt.block_on(async move {
                match (role.as_str(), cfg.kind) {
                    ("server", TransportKind::Tcp) => {
                        bulk::server::<TcpTransport>(addr, cfg, &tls_dir, secs).await
                    }
                    ("server", _) => bulk::server::<QuicTransport>(addr, cfg, &tls_dir, secs).await,
                    ("client", k) => {
                        let r = remote.context("--remote")?;
                        if k == TransportKind::Tcp {
                            bulk::client::<TcpTransport>(addr, r, cfg, &tls_dir, secs).await
                        } else {
                            bulk::client::<QuicTransport>(addr, r, cfg, &tls_dir, secs).await
                        }
                    }
                    _ => bail!("role must be server|client|gen-tls"),
                }
            })
        }
        Cmd::Punch {
            role,
            transport,
            tls_dir,
            json,
            data,
            cc,
            timeout_ms,
            secs,
            id,
            target,
            bind,
            attempts,
            nat_pair,
            wait_s,
            log,
            relay,
            relay_timeout_ms,
            sock_buf,
        } => {
            if role == "gen-tls" {
                std::fs::create_dir_all(&tls_dir)?;
                return Ok(TlsMaterial::generate()?.save(&tls_dir)?);
            }
            let mut cfg = p2ps_transport::TransportConfig {
                kind: TransportKind::parse(&transport).context("transport")?,
                cc: config::parse_cc(&cc)?,
                ..Default::default()
            };
            if let Some(b) = sock_buf {
                cfg.sock_buf = b;
            }
            let (json, data) = (json.context("--json")?, data.context("--data")?);
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            let tcp = cfg.kind == TransportKind::Tcp;
            rt.block_on(async move {
                match role.as_str() {
                    "rendezvous" => {
                        let rc = rdv_config(
                            timeout_ms,
                            relay_timeout_ms.unwrap_or(timeout_ms),
                            sock_buf,
                        );
                        if tcp {
                            punch::rendezvous::<TcpTransport>(json, data, cfg, &tls_dir, rc, secs)
                                .await
                        } else {
                            punch::rendezvous::<QuicTransport>(json, data, cfg, &tls_dir, rc, secs)
                                .await
                        }
                    }
                    "peer" => {
                        let a = punch::PeerArgs {
                            id: id.context("--id")?,
                            target,
                            bind,
                            json,
                            data,
                            attempts,
                            nat_pair,
                            wait: std::time::Duration::from_secs(wait_s),
                            log: log.as_deref(),
                            relay,
                        };
                        if tcp {
                            punch::peer::<TcpTransport>(a, cfg, &tls_dir).await
                        } else {
                            punch::peer::<QuicTransport>(a, cfg, &tls_dir).await
                        }
                    }
                    _ => bail!("role must be rendezvous|peer|gen-tls"),
                }
            })
        }
    }
}

fn node_main(spec: &Path) -> Result<()> {
    let s: NodeSpec = serde_json::from_slice(&std::fs::read(spec)?)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let log = Arc::new(EventLog::create(&s.log_path, &s.name)?);
        log.emit(Event::RunStart {
            role: format!("{:?}", s.role()),
            peer_id: s.id,
            transport: s.transport.clone(),
            config_hash: s.config_hash.clone(),
        });
        let tls = TlsMaterial::load(&s.tls_dir)?;
        let tcfg = s.transport_config()?;
        let ncfg = s.node_config();
        // Dispatch on transport kind: the ONLY place the arm is chosen. NAT runs (rendezvous
        // set) take the same arm through the edge-setup path.
        match tcfg.kind {
            TransportKind::Tcp => {
                if s.rdv.is_some() {
                    node_nat::<TcpTransport>(&s, ncfg, tcfg, tls, log).await
                } else {
                    p2ps_peer::bind_and_run::<TcpTransport>(ncfg, s.addr, tcfg, tls, log).await
                }
            }
            _ => {
                if s.rdv.is_some() {
                    node_nat::<QuicTransport>(&s, ncfg, tcfg, tls, log).await
                } else {
                    p2ps_peer::bind_and_run::<QuicTransport>(ncfg, s.addr, tcfg, tls, log).await
                }
            }
        }
    })
}

/// The rendezvous configuration of NAT runs and the punch experiment (the rest is default).
fn rdv_config(punch_timeout_ms: u64, relay_timeout_ms: u64, sock_buf: Option<usize>) -> RdvConfig {
    let d = RdvConfig::default();
    RdvConfig {
        punch_timeout_ms,
        relay_timeout_ms,
        relay_sock_buf: sock_buf.unwrap_or(d.relay_sock_buf),
        ..d
    }
}

async fn sleep_until_ns(t_ns: u64) {
    let now = now_ns();
    if t_ns > now {
        tokio::time::sleep(Duration::from_nanos(t_ns - now)).await;
    }
}

/// One node of a NAT run (DESIGN §7): at setup_start, set up every overlay edge through the
/// rendezvous (punch, relay fallback), write one attempt report per edge to
/// `<node>.punch.jsonl`, then stream over the established links from join. A failed edge is
/// logged as `conn_down{reason: "setup failed"}` and the node runs without it.
async fn node_nat<T: PunchTransport>(
    s: &NodeSpec,
    ncfg: p2ps_peer::NodeConfig,
    tcfg: TransportConfig,
    tls: TlsMaterial,
    log: Arc<EventLog>,
) -> Result<()> {
    let rdv = s.rdv.context("NAT node without a rendezvous")?;
    sleep_until_ns(s.setup_start_ns).await;
    // Each wait on the rendezvous is bounded by the rest of the setup phase, but always leaves
    // room for one punch.
    let wait = Duration::from_nanos(ncfg.t0_ns.saturating_sub(now_ns()))
        .max(Duration::from_millis(s.punch_timeout_ms + 1000));
    let res = establish_edges::<T>(
        rdv.json,
        rdv.data,
        s.id,
        s.bind_ip,
        &s.edges,
        tcfg,
        tls,
        log.clone(),
        wait,
    )
    .await;
    let (mut lines, mut links, mut endpoints) = (String::new(), Vec::new(), Vec::new());
    for (e, r) in s.edges.iter().zip(res) {
        match r {
            Ok(est) => {
                lines += &serde_json::to_string(&est.report)?;
                endpoints.push(est.transport);
                links.push(Link {
                    peer: est.peer,
                    conn: est.conn,
                    relayed: est.relayed,
                });
            }
            Err(err) => {
                lines += &serde_json::json!({
                    "peer_id": s.id,
                    "remote": e.peer,
                    "attempt": e.attempt,
                    "nat_pair": e.nat_pair,
                    "ok": false,
                    "method": "setup-failed",
                    "error": err.to_string(),
                })
                .to_string();
                log.emit(Event::ConnDown {
                    remote: e.peer,
                    reason: "setup failed".into(),
                });
            }
        }
        lines.push('\n');
    }
    std::fs::write(s.punch_log_path(), lines)?;
    let r = p2ps_peer::run_established(ncfg, links, log).await;
    drop(endpoints); // the endpoints carry the links' connections until the end
    r
}

/// Execute one run; returns its results directory.
fn run(rc: &RunConfig, config_path: &Path, out: &Path) -> Result<PathBuf> {
    rc.validate()?;
    let netlab = rc.net.mode == "netlab";
    // NAT runs on netlab: the gateways must match the config before anything is written.
    let gateways = match &rc.nat {
        Some(nat) if netlab => manifest::nat_preflight(nat, rc.n_peers)?,
        _ => vec![],
    };
    let dir = out.join(&rc.name).join(rc.cell_id());
    if dir.exists() {
        bail!(
            "{} exists; refusing to overwrite raw results",
            dir.display()
        );
    }
    std::fs::create_dir_all(&dir)?;
    let dir = dir.canonicalize()?;
    TlsMaterial::generate()?.save(&dir)?;

    let n = rc.n_peers + 1;
    let graph = match rc.topology.as_str() {
        "star" => p2ps_rendezvous::Graph {
            n,
            adj: (0..n)
                .map(|i| if i == 0 { (1..n).collect() } else { vec![0] })
                .collect(),
        },
        _ => p2ps_rendezvous::build_graph(n, rc.k, rc.k_src, rc.seed),
    };
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(rc.seed ^ 0x101e_0001);
    let base = now_ns() + 2_000_000_000; // time for processes to start
                                         // NAT runs: a fixed setup phase [setup_start, t0) for every arm and seed (DESIGN §7).
    let setup_start = base;
    let t0 = base + rc.nat.as_ref().map_or(0, |n| n.setup_ms * 1_000_000);
    let mut join = vec![t0; n];
    for j in join.iter_mut().skip(1) {
        *j = t0 + 1_000_000_000 + rng.gen_range(0..=rc.join_spread_ms) * 1_000_000;
    }
    let n_chunks = (rc.stream_s * 1000 / rc.chunk_ms) as u32;
    let end = t0 + rc.stream_s * 1_000_000_000 + (rc.peer.delta_ms + 3000) * 1_000_000;
    let sizes = p2ps_source::synthetic_sizes(&p2ps_source::TraceConfig {
        bitrate_bps: rc.bitrate_bps,
        chunk_ms: rc.chunk_ms,
        cov: rc.cov,
        n_chunks,
        seed: rc.seed,
    });
    let config_hash = manifest::sha256_file(config_path)?;

    let mut specs = Vec::new();
    for id in 0..n {
        // Later joiner dials earlier one (ties: higher id dials).
        let dial = match rc.nat {
            Some(_) => vec![],
            None => graph.adj[id]
                .iter()
                .filter(|&&j| join[j] < join[id] || (join[j] == join[id] && j < id))
                .map(|&j| (j as u32, rc.addr(j)))
                .collect(),
        };
        let mut spec = NodeSpec::new(
            rc,
            id,
            config_hash.clone(),
            &dir,
            t0,
            join[id],
            end,
            dial,
            if id == 0 { sizes.clone() } else { vec![] },
        );
        if let Some(nat) = &rc.nat {
            spec.setup_start_ns = setup_start;
            spec.bind_ip = rc.bind_ip(id);
            spec.rdv = Some(rc.rdv_addrs());
            spec.edges = rc.edges_of(id, &graph.adj[id], &join);
            spec.punch_timeout_ms = nat.punch_timeout_ms;
        }
        let p = dir.join(format!("{}.spec.json", spec.name));
        std::fs::write(&p, serde_json::to_vec_pretty(&spec)?)?;
        specs.push((spec, p));
    }

    let exe = std::env::current_exe()?;
    if netlab {
        let msg = rc.net.shape(rc.seed)?;
        std::fs::write(dir.join("shape.txt"), &msg)?;
    }
    let q_before = netlab.then(|| manifest::snapshot_qdiscs(n));
    let cpu = manifest::CpuSampler::start();
    let mut rdv = match &rc.nat {
        Some(nat) => Some(RdvProc::spawn(rc, nat, &dir, &exe, netlab)?),
        None => None,
    };
    let mut children = Vec::new();
    for (spec, p) in &specs {
        let mut cmd = match rc.net.netns_for(spec.id as usize) {
            Some(ns) => {
                let mut c = Command::new("ip");
                c.args(["netns", "exec", &ns]).arg(&exe);
                c
            }
            None => Command::new(&exe),
        };
        cmd.arg("node").arg(p);
        cmd.stdout(std::fs::File::create(
            dir.join(format!("{}.stdout", spec.name)),
        )?);
        cmd.stderr(std::fs::File::create(
            dir.join(format!("{}.stderr", spec.name)),
        )?);
        children.push((spec.name.clone(), cmd.spawn().context("spawn node")?));
    }
    let mut exits = Vec::new();
    let mut node_cpu = Vec::new();
    for (name, c) in children {
        let (code, cpu_s) = wait_rusage(c);
        exits.push((name.clone(), code));
        node_cpu.push((name, cpu_s));
    }
    // The rendezvous outlives the nodes; stop it now so it flushes its relay reports.
    let rdv_exit = rdv.as_mut().map(RdvProc::stop);
    let cpu = cpu.stop();
    let loss_check = q_before
        .map(|b| manifest::LossCheck::compute(rc.net.loss_pct, b, manifest::snapshot_qdiscs(n)));
    let nat = match (&rc.nat, rdv_exit) {
        (Some(nat), Some(x)) => {
            exits.push(("rdv".into(), x.code));
            node_cpu.push(("rdv".into(), x.cpu_s));
            let a = rc.rdv_addrs();
            let rcfg = nat_rdv_config(rc, nat);
            let mut r = manifest::RdvManifest::new(
                netlab.then(|| RELAY_NETNS.to_string()),
                a.json,
                a.data,
                &rcfg,
            );
            (r.exit_code, r.crashed) = (x.code, x.crashed);
            Some(manifest::NatManifest::collect(
                nat,
                &dir,
                &graph,
                gateways,
                r,
                netlab.then(|| manifest::ns_sysctls(RELAY_NETNS)),
                setup_start,
                t0,
            ))
        }
        _ => None,
    };
    let m = manifest::Manifest::build(
        rc,
        config_path,
        &config_hash,
        t0,
        end,
        &join,
        &graph,
        cpu,
        exits,
        loss_check,
        node_cpu,
        nat,
    )?;
    std::fs::write(dir.join("manifest.json"), serde_json::to_vec_pretty(&m)?)?;
    if !m.invalid_reasons.is_empty() {
        eprintln!("INVALID run {}: {:?}", dir.display(), m.invalid_reasons);
    }
    Ok(dir)
}

/// The netns of the rendezvous and relay in netlab NAT runs (`P2PS_RELAY=1`, 10.0.2.250).
const RELAY_NETNS: &str = "p2ps-relay";

fn nat_rdv_config(rc: &RunConfig, nat: &config::NatConfig) -> RdvConfig {
    rdv_config(
        nat.punch_timeout_ms,
        nat.relay_timeout_ms,
        Some(rc.transport_params.sock_buf),
    )
}

/// How the rendezvous process ended.
struct RdvExit {
    code: i32,
    cpu_s: f64,
    /// It had exited before the harness stopped it.
    crashed: bool,
}

/// The rendezvous process of a NAT run (`punch --role rendezvous`, stdout = `rdv.jsonl`).
/// Killed on drop if it was never stopped (error paths).
struct RdvProc(Option<Child>);

impl RdvProc {
    fn spawn(
        rc: &RunConfig,
        nat: &config::NatConfig,
        dir: &Path,
        exe: &Path,
        netlab: bool,
    ) -> Result<Self> {
        let a = rc.rdv_addrs();
        let mut cmd = if netlab {
            let mut c = Command::new("ip");
            c.args(["netns", "exec", RELAY_NETNS]).arg(exe);
            c
        } else {
            Command::new(exe)
        };
        cmd.args([
            "punch",
            "--role",
            "rendezvous",
            "--transport",
            &rc.transport,
        ])
        .arg("--tls-dir")
        .arg(dir)
        .args(["--json", &a.json.to_string(), "--data", &a.data.to_string()])
        .args(["--cc", &rc.transport_params.cc])
        .args(["--timeout-ms", &nat.punch_timeout_ms.to_string()])
        .args(["--relay-timeout-ms", &nat.relay_timeout_ms.to_string()])
        .args(["--sock-buf", &rc.transport_params.sock_buf.to_string()]);
        cmd.stdout(std::fs::File::create(dir.join("rdv.jsonl"))?);
        cmd.stderr(std::fs::File::create(dir.join("rdv.stderr"))?);
        Ok(Self(Some(cmd.spawn().context("spawn rendezvous")?)))
    }

    /// SIGTERM (the rendezvous then ends its relay sessions and prints their reports), wait up
    /// to 10 s, then SIGKILL.
    fn stop(&mut self) -> RdvExit {
        let c = self.0.take().expect("stopped once");
        let pid = c.id() as libc::pid_t;
        std::mem::forget(c); // reaped below via wait4
        if let Some((code, cpu_s)) = wait4_rusage(pid, libc::WNOHANG) {
            return RdvExit {
                code,
                cpu_s,
                crashed: true,
            };
        }
        // SAFETY: pid is our own unreaped child.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some((code, cpu_s)) = wait4_rusage(pid, libc::WNOHANG) {
                return RdvExit {
                    code,
                    cpu_s,
                    crashed: false,
                };
            }
            if std::time::Instant::now() >= deadline {
                // SAFETY: as above.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                let (code, cpu_s) = wait4_rusage(pid, 0).unwrap_or((-1, f64::NAN));
                return RdvExit {
                    code,
                    cpu_s,
                    crashed: false,
                };
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for RdvProc {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Wait for a child and return (exit code, user+sys CPU seconds) via wait4 (review N8).
fn wait_rusage(c: std::process::Child) -> (i32, f64) {
    let pid = c.id() as libc::pid_t;
    std::mem::forget(c); // reaped by wait4
    wait4_rusage(pid, 0).unwrap_or((-1, f64::NAN))
}

/// wait4(pid, flags): `None` if `WNOHANG` and the child is still running. Exit code -1 if it
/// did not exit normally (signal) or wait4 failed.
fn wait4_rusage(pid: libc::pid_t, flags: libc::c_int) -> Option<(i32, f64)> {
    let mut status: libc::c_int = 0;
    // SAFETY: zeroed rusage is a valid out-parameter; pid is our own unreaped child.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::wait4(pid, &mut status, flags, &mut ru) };
    if r == 0 {
        return None;
    }
    if r < 0 {
        return Some((-1, f64::NAN));
    }
    let code = if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else {
        -1
    };
    let t = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
    Some((code, t(ru.ru_utime) + t(ru.ru_stime)))
}
