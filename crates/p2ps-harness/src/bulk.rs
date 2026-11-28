//! Stack calibration: single-connection bulk goodput through the same `Transport` impls
//! (one sender saturating one connection). Separates congestion-control/loss-recovery behaviour of
//! the two stacks from any streaming-overlay effect (THREATS #1/#2).

use anyhow::Result;
use bytes::Bytes;
use p2ps_metrics::now_ns;
use p2ps_proto::{Chunk, Msg, Role};
use p2ps_transport::{Conn, TlsMaterial, Transport, TransportConfig};
use std::net::SocketAddr;
use std::path::Path;

const CHUNK: usize = 150_000;

pub async fn server<T: Transport>(
    addr: SocketAddr,
    cfg: TransportConfig,
    tls_dir: &Path,
    secs: u64,
) -> Result<()> {
    let tls = TlsMaterial::load(tls_dir)?;
    let t = T::bind(addr, cfg, tls).await?;
    let (c, _) = t.accept().await?;
    let start = now_ns();
    let (mut bytes, mut per_sec) = (0u64, vec![0u64; secs as usize + 1]);
    let deadline = start + secs * 1_000_000_000;
    loop {
        let r = tokio::time::timeout(std::time::Duration::from_secs(2), c.recv()).await;
        match r {
            Ok(Ok(Some(Msg::Chunk(ch)))) => {
                let n = ch.payload.len() as u64;
                bytes += n;
                let s = ((now_ns() - start) / 1_000_000_000) as usize;
                if s < per_sec.len() {
                    per_sec[s] += n;
                }
            }
            Ok(Ok(Some(_))) => {}
            _ => break,
        }
        if now_ns() >= deadline {
            break;
        }
    }
    let dur = (now_ns().min(deadline) - start) as f64 / 1e9;
    let mbps: Vec<f64> = per_sec.iter().map(|b| *b as f64 * 8.0 / 1e6).collect();
    println!(
        "{}",
        serde_json::json!({
            "bytes": bytes, "secs": dur, "goodput_mbps": bytes as f64 * 8.0 / 1e6 / dur,
            "per_sec_mbps": mbps, "handshake_ns": c.stats().handshake_ns,
        })
    );
    Ok(())
}

pub async fn client<T: Transport>(
    local: SocketAddr,
    remote: SocketAddr,
    cfg: TransportConfig,
    tls_dir: &Path,
    secs: u64,
) -> Result<()> {
    let tls = TlsMaterial::load(tls_dir)?;
    let t = T::bind(local, cfg, tls).await?;
    let c = t.connect(remote, None).await?;
    c.send_ctrl(&Msg::Hello {
        peer_id: 1,
        role: Role::Peer,
        listen_port: 0,
    })
    .await?;
    let payload = Bytes::from(vec![0x5a; CHUNK]);
    let end = now_ns() + (secs + 1) * 1_000_000_000;
    let mut seq = 0u32;
    while now_ns() < end {
        let ch = Chunk {
            sent_ns: now_ns(),
            seq,
            pub_ns: 0,
            hop: 0,
            payload: payload.clone(),
        };
        if c.send_chunk(&ch, seq as i32).await.is_err() {
            break;
        }
        seq += 1;
    }
    Ok(())
}
