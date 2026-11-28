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
use p2ps_transport::quic::QuicTransport;
use p2ps_transport::tcp::TcpTransport;
use p2ps_transport::{TlsMaterial, TransportKind};
use rand::{Rng, SeedableRng};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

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
            let (json, data) = (json.context("--json")?, data.context("--data")?);
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            let tcp = cfg.kind == TransportKind::Tcp;
            rt.block_on(async move {
                match role.as_str() {
                    "rendezvous" => {
                        let rc = p2ps_rendezvous::server::RdvConfig {
                            punch_timeout_ms: timeout_ms,
                            relay_timeout_ms: timeout_ms,
                            ..Default::default()
                        };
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
        // Dispatch on transport kind: the ONLY place the arm is chosen.
        match tcfg.kind {
            TransportKind::Tcp => {
                p2ps_peer::bind_and_run::<TcpTransport>(ncfg, s.addr, tcfg, tls, log).await
            }
            _ => p2ps_peer::bind_and_run::<QuicTransport>(ncfg, s.addr, tcfg, tls, log).await,
        }
    })
}

/// Execute one run; returns its results directory.
fn run(rc: &RunConfig, config_path: &Path, out: &Path) -> Result<PathBuf> {
    rc.validate()?;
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
    let t0 = base;
    let mut join = vec![base; n];
    for j in join.iter_mut().skip(1) {
        *j = base + 1_000_000_000 + rng.gen_range(0..=rc.join_spread_ms) * 1_000_000;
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
        let dial = graph.adj[id]
            .iter()
            .filter(|&&j| join[j] < join[id] || (join[j] == join[id] && j < id))
            .map(|&j| (j as u32, rc.addr(j)))
            .collect();
        let spec = NodeSpec::new(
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
        let p = dir.join(format!("{}.spec.json", spec.name));
        std::fs::write(&p, serde_json::to_vec_pretty(&spec)?)?;
        specs.push((spec, p));
    }

    let exe = std::env::current_exe()?;
    let netlab = rc.net.mode == "netlab";
    if netlab {
        let msg = rc.net.shape(rc.seed)?;
        std::fs::write(dir.join("shape.txt"), &msg)?;
    }
    let q_before = netlab.then(|| manifest::snapshot_qdiscs(n));
    let cpu = manifest::CpuSampler::start();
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
    let cpu = cpu.stop();
    let loss_check = q_before
        .map(|b| manifest::LossCheck::compute(rc.net.loss_pct, b, manifest::snapshot_qdiscs(n)));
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
    )?;
    std::fs::write(dir.join("manifest.json"), serde_json::to_vec_pretty(&m)?)?;
    if !m.invalid_reasons.is_empty() {
        eprintln!("INVALID run {}: {:?}", dir.display(), m.invalid_reasons);
    }
    Ok(dir)
}

/// Wait for a child and return (exit code, user+sys CPU seconds) via wait4 (review N8).
fn wait_rusage(c: std::process::Child) -> (i32, f64) {
    let pid = c.id() as libc::pid_t;
    let mut status: libc::c_int = 0;
    // SAFETY: zeroed rusage is a valid out-parameter; pid is our own unreaped child.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::wait4(pid, &mut status, 0, &mut ru) };
    std::mem::forget(c); // already reaped
    if r < 0 {
        return (-1, f64::NAN);
    }
    let code = if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else {
        -1
    };
    let t = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
    (code, t(ru.ru_utime) + t(ru.ru_stime))
}
