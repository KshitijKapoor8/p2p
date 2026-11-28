//! Standalone punch experiment (M10, H4): one rendezvous and two peers, each in its own netns.
//! The rendezvous prints one JSON line per report (incl. one `relayed` line per relay session with
//! its byte accounting); each peer prints one JSON line per attempt and emits `Event::Punch`,
//! `Event::ConnUp` and, for a relayed connection, `Event::Bytes` to its JSONL log. `--relay` on
//! the peers enables relay fallback after a failed punch (M100).

use anyhow::{Context, Result};
use p2ps_metrics::{Event, EventLog};
use p2ps_rendezvous::client::{peer_attempt, AttemptSpec, Signaller};
use p2ps_rendezvous::punch::PunchTransport;
use p2ps_rendezvous::server::{RdvConfig, Rendezvous};
use p2ps_transport::{Conn, TlsMaterial, TransportConfig};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Duration;

/// Quiet period after which the shutdown drain of relay reports stops.
const DRAIN_QUIET: Duration = Duration::from_millis(500);

/// Resolves on Ctrl-C or SIGTERM (`kill` from netlab scripts), so relay reports get flushed.
async fn terminated() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("install SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

pub async fn rendezvous<T: PunchTransport>(
    json: SocketAddr,
    data: SocketAddr,
    tcfg: TransportConfig,
    tls_dir: &Path,
    rc: RdvConfig,
    secs: Option<u64>,
) -> Result<()> {
    let tls = TlsMaterial::load(tls_dir)?;
    let listener = tokio::net::TcpListener::bind(json).await?;
    let mut rdv = Rendezvous::start(listener, T::bind(data, tcfg, tls).await?, rc).await?;
    eprintln!("rendezvous json={} data={}", rdv.json_addr, rdv.data_addr);
    let stop = async {
        match secs {
            Some(s) => {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(s)) => {}
                    _ = terminated() => {}
                }
            }
            None => terminated().await,
        }
    };
    tokio::pin!(stop);
    loop {
        tokio::select! {
            r = rdv.reports.recv() => match r {
                Some(r) => println!("{}", serde_json::to_string(&r)?),
                None => break,
            },
            _ = &mut stop => break,
        }
    }
    // End open relay sessions so each prints its byte accounting before we exit.
    rdv.stop_relays();
    while let Ok(Some(r)) = tokio::time::timeout(DRAIN_QUIET, rdv.reports.recv()).await {
        println!("{}", serde_json::to_string(&r)?);
    }
    Ok(())
}

pub struct PeerArgs<'a> {
    pub id: u32,
    pub target: Option<u32>,
    pub bind: IpAddr,
    pub json: SocketAddr,
    pub data: SocketAddr,
    pub attempts: u32,
    pub nat_pair: String,
    pub wait: Duration,
    pub log: Option<&'a Path>,
    /// Fall back to the rendezvous's relay after a failed punch.
    pub relay: bool,
}

pub async fn peer<T: PunchTransport>(
    a: PeerArgs<'_>,
    tcfg: TransportConfig,
    tls_dir: &Path,
) -> Result<()> {
    let tls = TlsMaterial::load(tls_dir)?;
    let node = format!("p{}", a.id);
    let log = match a.log {
        Some(p) => EventLog::create(p, &node)?,
        None => EventLog::sink(),
    };
    log.emit(Event::RunStart {
        role: "punch-peer".into(),
        peer_id: a.id,
        transport: tcfg.kind.name().into(),
        config_hash: String::new(),
    });
    let mut sig = Signaller::connect(a.json)
        .await
        .context("connect rendezvous signalling port")?;
    for attempt in 0..a.attempts {
        let spec = AttemptSpec {
            me: a.id,
            target: a.target,
            attempt,
            // Port 0: fresh local port, hence a fresh NAT mapping, per attempt.
            bind: SocketAddr::new(a.bind, 0),
            rdv_data: a.data,
            nat_pair: a.nat_pair.clone(),
            wait: a.wait,
            relay: a.relay,
        };
        match peer_attempt::<T>(&mut sig, &spec, tcfg.clone(), tls.clone(), &log).await {
            Ok(r) => {
                println!("{}", serde_json::to_string(&r.report)?);
                // Let the remote finish its side before tearing the connection down.
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let (Some(c), true) = (&r.conn, r.report.relay_ok == Some(true)) {
                    let s = c.stats();
                    log.emit(Event::Bytes {
                        neighbor: r.report.remote,
                        ctrl_tx: s.ctrl_tx,
                        ctrl_rx: s.ctrl_rx,
                        data_tx: s.data_tx,
                        data_rx: s.data_rx,
                        relayed: s.ctrl_tx + s.ctrl_rx + s.data_tx + s.data_rx,
                    });
                }
            }
            Err(e) => println!(
                "{}",
                serde_json::json!({"attempt": attempt, "peer_id": a.id, "error": e.to_string()})
            ),
        }
    }
    log.emit(Event::RunEnd);
    Ok(())
}
