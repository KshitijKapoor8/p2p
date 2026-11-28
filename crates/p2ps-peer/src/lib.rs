//! Transport-agnostic node runtime (DESIGN §7): neighbors, buffer maps, pull loop, re-serve,
//! playout simulation. Used for both the source (role = Source) and peers.
//!
//! FAIRNESS: everything here is generic over `T: Transport`; there is no branch on transport kind.

use anyhow::{Context, Result};
use bytes::Bytes;
use p2ps_metrics::{now_ns, Event, EventLog};
use p2ps_proto::{bitmap_seqs, make_bitmap, Chunk, Msg, PeerId, Role, Seq};
use p2ps_sched::{assign, Candidate, SchedKind, Scheduler};
use p2ps_transport::{Conn, ConnStats, Transport};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const MS: u64 = 1_000_000;

#[derive(Clone, Debug)]
pub struct NodeConfig {
    pub id: PeerId,
    pub role: Role,
    /// Stream start (CLOCK_MONOTONIC ns). Chunk s is published at t0 + (s+1)*D.
    pub t0_ns: u64,
    pub join_ns: u64,
    pub end_ns: u64,
    pub chunk_ms: u64,
    /// Target live latency Δ (deadline = pub + Δ), used for scheduling priority.
    pub delta_ms: u64,
    pub window: u32,
    pub bm_interval_ms: u64,
    pub tick_ms: u64,
    pub max_inflight: usize,
    pub req_timeout_ms: u64,
    /// Startup threshold B (contiguous chunks from s0).
    pub startup_chunks: u32,
    /// s0 = newest advertised - start_lag.
    pub start_lag: u32,
    pub sched: SchedKind,
    pub seed: u64,
    /// Neighbors this node dials at join (they joined earlier).
    pub dial: Vec<(PeerId, SocketAddr)>,
    /// Source only: chunk sizes; seq i has size sizes[i].
    pub chunk_sizes: Vec<u32>,
}

impl NodeConfig {
    fn pub_ns(&self, s: Seq) -> u64 {
        p2ps_source::publish_ns(self.t0_ns, self.chunk_ms, s)
    }
}

enum Ev<C> {
    NewConn(PeerId, Arc<C>),
    Msg(PeerId, Msg, u64),
    Gone(PeerId),
    Published(Seq),
}

enum Out {
    Ctrl(Msg),
    Chunk(Chunk, i32),
}

struct Neighbor<C> {
    conn: Arc<C>,
    ctrl_tx: mpsc::UnboundedSender<Out>,
    data_tx: mpsc::UnboundedSender<Out>,
    avail: BTreeSet<Seq>,
}

struct Held {
    payload: Bytes,
    pub_ns: u64,
    /// hop value to put on the wire when we serve it.
    send_hop: u8,
}

#[derive(Default)]
struct Playout {
    s0: Option<Seq>,
    started: bool,
    play_seq: Seq,
    next_play_ns: u64,
    stalled: bool,
}

struct Node<C: Conn> {
    cfg: NodeConfig,
    log: Arc<EventLog>,
    nb: BTreeMap<PeerId, Neighbor<C>>,
    have: BTreeMap<Seq, Held>,
    newest_seen: Option<Seq>,
    inflight: HashMap<Seq, (PeerId, u64)>,
    timed_out_from: HashMap<Seq, PeerId>,
    sched: Box<dyn Scheduler>,
    rng: ChaCha8Rng,
    po: Playout,
    /// Neighbors whose link runs through a relay (NAT runs).
    relayed: HashSet<PeerId>,
}

/// Run one node until `cfg.end_ns`.
pub async fn run<T: Transport>(cfg: NodeConfig, transport: T, log: Arc<EventLog>) -> Result<()> {
    let transport = Arc::new(transport);
    let (tx, rx) = mpsc::unbounded_channel::<Ev<T::Conn>>();

    sleep_until(cfg.join_ns).await;
    log.emit(Event::Join);

    // Accept loop.
    {
        let (t, tx, log) = (transport.clone(), tx.clone(), log.clone());
        tokio::spawn(async move {
            loop {
                let Ok((conn, _addr)) = t.accept().await else {
                    break;
                };
                let (tx, log) = (tx.clone(), log.clone());
                tokio::spawn(async move {
                    let conn = Arc::new(conn);
                    match conn.recv().await {
                        Ok(Some(Msg::Hello { peer_id, .. })) => {
                            log.emit(Event::ConnUp {
                                remote: peer_id,
                                method: "direct".into(),
                                handshake_ns: conn.stats().handshake_ns,
                                initiator: false,
                            });
                            let _ = tx.send(Ev::NewConn(peer_id, conn));
                        }
                        _ => conn.close(),
                    }
                });
            }
        });
    }
    // Dials.
    for &(pid, addr) in &cfg.dial {
        let (t, tx, log, me, role) = (transport.clone(), tx.clone(), log.clone(), cfg.id, cfg.role);
        tokio::spawn(async move {
            match t.connect(addr, None).await {
                Ok(conn) => {
                    let conn = Arc::new(conn);
                    let hello = Msg::Hello {
                        peer_id: me,
                        role,
                        listen_port: 0,
                    };
                    if conn.send_ctrl(&hello).await.is_ok() {
                        log.emit(Event::ConnUp {
                            remote: pid,
                            method: "direct".into(),
                            handshake_ns: conn.stats().handshake_ns,
                            initiator: true,
                        });
                        let _ = tx.send(Ev::NewConn(pid, conn));
                    }
                }
                Err(e) => log.emit(Event::ConnDown {
                    remote: pid,
                    reason: format!("dial failed: {e}"),
                }),
            }
        });
    }
    event_loop(cfg, tx, rx, log, HashSet::new()).await
}

/// An overlay link set up before the run (NAT runs: punched or relayed by the rendezvous). The
/// connection must be clean: any HELLO exchange is already consumed.
pub struct Link<C> {
    pub peer: PeerId,
    pub conn: C,
    /// The link runs through a relay: its `Event::Bytes` carry `relayed` = all four counters.
    pub relayed: bool,
}

/// Run one node over pre-established `links` until `cfg.end_ns` (`cfg.dial` is ignored). At
/// join every link becomes a neighbor; there is no accept loop, no dial and no `ConnUp` (the
/// setup phase logged those). Everything after that is the same code as [`run`].
pub async fn run_established<C: Conn>(
    cfg: NodeConfig,
    links: Vec<Link<C>>,
    log: Arc<EventLog>,
) -> Result<()> {
    let (tx, rx) = mpsc::unbounded_channel::<Ev<C>>();
    sleep_until(cfg.join_ns).await;
    log.emit(Event::Join);
    let mut relayed = HashSet::new();
    for l in links {
        if l.relayed {
            relayed.insert(l.peer);
        }
        let _ = tx.send(Ev::NewConn(l.peer, Arc::new(l.conn)));
    }
    event_loop(cfg, tx, rx, log, relayed).await
}

/// The node event loop shared by [`run`] and [`run_established`]: source publisher, then
/// neighbors, pull loop, buffer maps, playout and byte logging until `cfg.end_ns`.
async fn event_loop<C: Conn>(
    cfg: NodeConfig,
    tx: mpsc::UnboundedSender<Ev<C>>,
    mut rx: mpsc::UnboundedReceiver<Ev<C>>,
    log: Arc<EventLog>,
    relayed: HashSet<PeerId>,
) -> Result<()> {
    // Source publisher.
    if cfg.role == Role::Source {
        let (tx, c) = (tx.clone(), cfg.clone());
        tokio::spawn(async move {
            for s in 0..c.chunk_sizes.len() as Seq {
                sleep_until(c.pub_ns(s)).await;
                if tx.send(Ev::Published(s)).is_err() {
                    break;
                }
            }
        });
    }

    let mut node = Node {
        sched: p2ps_sched::make(cfg.sched, cfg.seed ^ 0x5c4e_d000),
        rng: ChaCha8Rng::seed_from_u64(cfg.seed ^ 0x7a11_b0b0),
        cfg,
        log,
        nb: BTreeMap::new(),
        have: BTreeMap::new(),
        newest_seen: None,
        inflight: HashMap::new(),
        timed_out_from: HashMap::new(),
        po: Playout::default(),
        relayed,
    };

    let mut tick = tokio::time::interval(Duration::from_millis(node.cfg.tick_ms));
    let mut bm = tokio::time::interval(Duration::from_millis(node.cfg.bm_interval_ms));
    let mut bytes_iv = tokio::time::interval(Duration::from_secs(1));
    let end = sleep_until(node.cfg.end_ns);
    tokio::pin!(end);
    loop {
        tokio::select! {
            _ = &mut end => break,
            ev = rx.recv() => match ev {
                Some(Ev::NewConn(pid, conn)) => node.add_neighbor(pid, conn, tx.clone()),
                Some(Ev::Msg(pid, m, t)) => node.on_msg(pid, m, t),
                Some(Ev::Gone(pid)) => node.drop_neighbor(pid),
                Some(Ev::Published(s)) => node.on_published(s),
                None => break,
            },
            _ = tick.tick() => node.on_tick(),
            _ = bm.tick() => node.send_buffermaps(),
            _ = bytes_iv.tick() => node.log_bytes(),
        }
    }
    node.log_bytes();
    node.log.emit(Event::RunEnd);
    node.log.flush();
    for n in node.nb.values() {
        n.conn.close();
    }
    Ok(())
}

/// `relayed` field of `Event::Bytes`: every app byte of a relayed link, 0 otherwise.
fn relayed_bytes(relayed: bool, s: &ConnStats) -> u64 {
    if relayed {
        s.ctrl_tx + s.ctrl_rx + s.data_tx + s.data_rx
    } else {
        0
    }
}

async fn sleep_until(t_ns: u64) {
    let now = now_ns();
    if t_ns > now {
        tokio::time::sleep(Duration::from_nanos(t_ns - now)).await;
    }
}

fn spawn_writer<C: Conn>(conn: Arc<C>, mut rx: mpsc::UnboundedReceiver<Out>) {
    tokio::spawn(async move {
        while let Some(o) = rx.recv().await {
            let r = match o {
                Out::Ctrl(m) => conn.send_ctrl(&m).await,
                Out::Chunk(c, p) => conn.send_chunk(&c, p).await,
            };
            if r.is_err() {
                break;
            }
        }
    });
}

impl<C: Conn> Node<C> {
    fn add_neighbor(&mut self, pid: PeerId, conn: Arc<C>, tx: mpsc::UnboundedSender<Ev<C>>) {
        if self.nb.contains_key(&pid) {
            conn.close();
            return;
        }
        // Reader.
        {
            let conn = conn.clone();
            tokio::spawn(async move {
                loop {
                    match conn.recv().await {
                        Ok(Some(m)) => {
                            if tx.send(Ev::Msg(pid, m, now_ns())).is_err() {
                                break;
                            }
                        }
                        _ => {
                            let _ = tx.send(Ev::Gone(pid));
                            break;
                        }
                    }
                }
            });
        }
        // Separate control and data writers so app-level queueing never puts control behind
        // data; any HoL between them is then purely a property of the transport.
        let (ctrl_tx, crx) = mpsc::unbounded_channel();
        let (data_tx, drx) = mpsc::unbounded_channel();
        spawn_writer(conn.clone(), crx);
        spawn_writer(conn.clone(), drx);
        self.nb.insert(
            pid,
            Neighbor {
                conn,
                ctrl_tx,
                data_tx,
                avail: BTreeSet::new(),
            },
        );
        self.send_buffermap(pid);
    }

    fn drop_neighbor(&mut self, pid: PeerId) {
        if self.nb.remove(&pid).is_some() {
            self.log.emit(Event::ConnDown {
                remote: pid,
                reason: "closed".into(),
            });
            self.inflight.retain(|_, (to, _)| *to != pid);
        }
    }

    fn see(&mut self, s: Seq) {
        if self.newest_seen.is_none_or(|n| s > n) {
            self.newest_seen = Some(s);
        }
    }

    fn on_published(&mut self, s: Seq) {
        let size = self.cfg.chunk_sizes[s as usize];
        self.log.emit(Event::Publish { seq: s, size });
        let payload = p2ps_source::payload(s, size);
        self.store(s, payload, self.cfg.pub_ns(s), 0);
    }

    fn store(&mut self, s: Seq, payload: Bytes, pub_ns: u64, send_hop: u8) {
        self.have.insert(
            s,
            Held {
                payload,
                pub_ns,
                send_hop,
            },
        );
        self.see(s);
        let t = now_ns();
        for n in self.nb.values() {
            let _ = n.ctrl_tx.send(Out::Ctrl(Msg::Have { sent_ns: t, seq: s }));
        }
        // Bound memory: keep 4 windows behind the newest.
        if let Some(n) = self.newest_seen {
            let floor = n.saturating_sub(4 * self.cfg.window);
            while self.have.first_key_value().is_some_and(|(k, _)| *k < floor) {
                self.have.pop_first();
            }
        }
    }

    fn on_msg(&mut self, from: PeerId, m: Msg, rx_ns: u64) {
        match m {
            Msg::Chunk(c) => {
                let dup = self.have.contains_key(&c.seq);
                self.log.emit_at(
                    rx_ns,
                    Event::ChunkRx {
                        seq: c.seq,
                        from,
                        size: c.payload.len() as u32,
                        pub_ns: c.pub_ns,
                        sent_ns: c.sent_ns,
                        hop: c.hop,
                        dup,
                    },
                );
                if let Some((to, _)) = self.inflight.get(&c.seq) {
                    if *to == from || !dup {
                        self.inflight.remove(&c.seq);
                    }
                }
                if !dup && self.cfg.role == Role::Peer {
                    self.store(c.seq, c.payload, c.pub_ns, c.hop.saturating_add(1));
                    self.advance_playout(rx_ns);
                }
            }
            other => {
                let (ty, sent_ns) = match &other {
                    Msg::BufferMap { sent_ns, .. } => ("buffermap", *sent_ns),
                    Msg::Request { sent_ns, .. } => ("request", *sent_ns),
                    Msg::Have { sent_ns, .. } => ("have", *sent_ns),
                    Msg::Hello { .. } => ("hello", 0),
                    Msg::Chunk(_) => unreachable!(),
                };
                self.log.emit_at(
                    rx_ns,
                    Event::CtrlRx {
                        ty: ty.into(),
                        from,
                        sent_ns,
                    },
                );
                match other {
                    Msg::BufferMap {
                        base_seq,
                        nbits,
                        bitmap,
                        ..
                    } => {
                        let seqs: Vec<_> = bitmap_seqs(base_seq, nbits, &bitmap).collect();
                        if let Some(n) = self.nb.get_mut(&from) {
                            n.avail.extend(seqs.iter().copied());
                        }
                        if let Some(&mx) = seqs.last() {
                            self.see(mx);
                        }
                    }
                    Msg::Have { seq, .. } => {
                        if let Some(n) = self.nb.get_mut(&from) {
                            n.avail.insert(seq);
                        }
                        self.see(seq);
                    }
                    Msg::Request { seq, .. } => self.serve(from, seq),
                    _ => {}
                }
            }
        }
    }

    fn serve(&mut self, to: PeerId, seq: Seq) {
        let (Some(h), Some(n)) = (self.have.get(&seq), self.nb.get(&to)) else {
            return;
        };
        let c = Chunk {
            sent_ns: now_ns(),
            seq,
            pub_ns: h.pub_ns,
            hop: h.send_hop,
            payload: h.payload.clone(),
        };
        // prio: lower = more urgent; deadline order == seq order.
        let _ = n.data_tx.send(Out::Chunk(c, seq as i32));
    }

    fn send_buffermap(&self, pid: PeerId) {
        let Some(n) = self.nb.get(&pid) else { return };
        let nbits = (2 * self.cfg.window) as u16;
        let top = self.have.last_key_value().map(|(k, _)| *k).unwrap_or(0);
        let base = top.saturating_sub(nbits as u32 - 1);
        let bitmap = make_bitmap(base, nbits, |s| self.have.contains_key(&s));
        let _ = n.ctrl_tx.send(Out::Ctrl(Msg::BufferMap {
            sent_ns: now_ns(),
            base_seq: base,
            nbits,
            bitmap,
        }));
    }

    fn send_buffermaps(&self) {
        for &pid in self.nb.keys() {
            self.send_buffermap(pid);
        }
    }

    fn log_bytes(&self) {
        for (&pid, n) in &self.nb {
            let s = n.conn.stats();
            self.log.emit(Event::Bytes {
                neighbor: pid,
                ctrl_tx: s.ctrl_tx,
                ctrl_rx: s.ctrl_rx,
                data_tx: s.data_tx,
                data_rx: s.data_rx,
                relayed: relayed_bytes(self.relayed.contains(&pid), &s),
            });
        }
    }

    fn on_tick(&mut self) {
        if self.cfg.role != Role::Peer {
            return;
        }
        let now = now_ns();
        // Choose s0 once we have seen an advertisement and >= 1 s has passed since join.
        if self.po.s0.is_none() && now >= self.cfg.join_ns + 1000 * MS {
            if let Some(n) = self.newest_seen {
                self.po.s0 = Some(n.saturating_sub(self.cfg.start_lag));
            }
        }
        let Some(s0) = self.po.s0 else { return };
        self.expire_requests(now);
        self.advance_playout(now);
        self.request(now, s0);
    }

    fn expire_requests(&mut self, now: u64) {
        let to = self.cfg.req_timeout_ms * MS;
        let expired: Vec<_> = self
            .inflight
            .iter()
            .filter(|(_, (_, t))| now.saturating_sub(*t) >= to)
            .map(|(&s, &(p, _))| (s, p))
            .collect();
        for (s, p) in expired {
            self.inflight.remove(&s);
            self.timed_out_from.insert(s, p);
            self.log.emit(Event::ReqTimeout { seq: s, to: p });
        }
    }

    fn request(&mut self, now: u64, s0: Seq) {
        let Some(newest) = self.newest_seen else {
            return;
        };
        let lo = if self.po.started {
            self.po.play_seq + 1
        } else {
            s0
        };
        let hi = newest.min(lo + self.cfg.window - 1);
        let mut cands = Vec::new();
        for s in lo..=hi {
            if self.have.contains_key(&s) || self.inflight.contains_key(&s) {
                continue;
            }
            let mut holders: Vec<PeerId> = self
                .nb
                .iter()
                .filter(|(_, n)| n.avail.contains(&s))
                .map(|(&p, _)| p)
                .collect();
            if holders.len() > 1 {
                if let Some(bad) = self.timed_out_from.get(&s) {
                    holders.retain(|p| p != bad);
                }
            }
            if holders.is_empty() {
                continue;
            }
            cands.push(Candidate {
                seq: s,
                deadline_ns: self.cfg.pub_ns(s) + self.cfg.delta_ms * MS,
                holders,
            });
        }
        if cands.is_empty() {
            return;
        }
        self.sched.order(now, &mut cands);
        let mut load: HashMap<PeerId, usize> = self.nb.keys().map(|&p| (p, 0)).collect();
        for (to, _) in self.inflight.values() {
            *load.entry(*to).or_default() += 1;
        }
        let rng = &mut self.rng;
        let picks = assign(&cands, &mut load, self.cfg.max_inflight, &mut |n| {
            rng.gen_range(0..n)
        });
        for (s, to) in picks {
            if let Some(n) = self.nb.get(&to) {
                let _ = n.ctrl_tx.send(Out::Ctrl(Msg::Request {
                    sent_ns: now_ns(),
                    seq: s,
                }));
                self.inflight.insert(s, (to, now));
                self.log.emit(Event::Req { seq: s, to });
            }
        }
    }

    fn advance_playout(&mut self, now: u64) {
        let Some(s0) = self.po.s0 else { return };
        let d = self.cfg.chunk_ms * MS;
        if !self.po.started {
            if (s0..s0 + self.cfg.startup_chunks).all(|s| self.have.contains_key(&s)) {
                self.po.started = true;
                self.po.play_seq = s0;
                self.po.next_play_ns = now + d;
                self.log.emit_at(now, Event::PlayStart { seq: s0 });
                self.log.emit_at(now, Event::Play { seq: s0 });
            }
            return;
        }
        loop {
            let next = self.po.play_seq + 1;
            if self.po.stalled {
                if self.have.contains_key(&next) {
                    self.po.stalled = false;
                    self.po.play_seq = next;
                    self.po.next_play_ns = now + d;
                    self.log.emit_at(now, Event::StallEnd { seq: next });
                    self.log.emit_at(now, Event::Play { seq: next });
                    continue;
                }
                return;
            }
            if now < self.po.next_play_ns {
                return;
            }
            let t = self.po.next_play_ns;
            if self.have.contains_key(&next) {
                self.po.play_seq = next;
                self.po.next_play_ns = t + d;
                self.log.emit_at(t, Event::Play { seq: next });
            } else {
                self.po.stalled = true;
                self.log.emit_at(t, Event::StallStart { seq: next });
                return;
            }
        }
    }
}

/// Convenience used by the harness and tests: bind + run.
pub async fn bind_and_run<T: Transport>(
    cfg: NodeConfig,
    addr: SocketAddr,
    tcfg: p2ps_transport::TransportConfig,
    tls: p2ps_transport::TlsMaterial,
    log: Arc<EventLog>,
) -> Result<()> {
    let t = T::bind(addr, tcfg, tls).await.context("bind")?;
    run(cfg, t, log).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2ps_transport::quic::QuicTransport;
    use p2ps_transport::tcp::TcpTransport;
    use p2ps_transport::{TlsMaterial, TransportConfig, TransportKind};
    use std::io::Write;
    use std::sync::Mutex;

    #[test]
    fn relayed_bytes_counts_all_four_only_on_relayed_links() {
        let s = ConnStats {
            ctrl_tx: 1,
            ctrl_rx: 2,
            data_tx: 30,
            data_rx: 400,
            handshake_ns: 9,
        };
        assert_eq!(relayed_bytes(true, &s), 433);
        assert_eq!(relayed_bytes(false, &s), 0);
    }

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Buf {
        fn events(&self) -> Vec<serde_json::Value> {
            String::from_utf8(self.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }
    }

    /// A clean connected pair (the dialer's HELLO, which makes a QUIC control stream visible,
    /// is consumed), as the punch/relay setup hands it over.
    async fn pair<T: Transport>(kind: TransportKind) -> (T, T, T::Conn, T::Conn) {
        let tls = TlsMaterial::generate().unwrap();
        let tcfg = TransportConfig {
            kind,
            ..Default::default()
        };
        let lo: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let a = T::bind(lo, tcfg.clone(), tls.clone()).await.unwrap();
        let b = T::bind(lo, tcfg, tls).await.unwrap();
        let (ca, cb) = tokio::join!(
            async {
                let c = a.connect(b.local_addr(), None).await.unwrap();
                c.send_ctrl(&Msg::Hello {
                    peer_id: 0,
                    role: Role::Source,
                    listen_port: 0,
                })
                .await
                .unwrap();
                c
            },
            async {
                let (c, _) = b.accept().await.unwrap();
                assert!(matches!(c.recv().await, Ok(Some(Msg::Hello { .. }))));
                c
            }
        );
        (a, b, ca, cb)
    }

    fn node_cfg(id: PeerId, role: Role, t0: u64, join: u64, end: u64) -> NodeConfig {
        NodeConfig {
            id,
            role,
            t0_ns: t0,
            join_ns: join,
            end_ns: end,
            chunk_ms: 200,
            delta_ms: 1000,
            window: 10,
            bm_interval_ms: 100,
            tick_ms: 20,
            max_inflight: 4,
            req_timeout_ms: 1000,
            startup_chunks: 2,
            start_lag: 2,
            sched: SchedKind::Hybrid { urgent: 3 },
            seed: id as u64,
            dial: vec![],
            chunk_sizes: if role == Role::Source {
                vec![20_000; 15]
            } else {
                vec![]
            },
        }
    }

    /// Source and one peer over a pre-established link that the peer marks relayed: chunks
    /// flow, `relayed` in the peer's byte events is the sum of all four counters (0 at the
    /// source), and no `conn_up` is logged.
    async fn established_flow<T: Transport>(kind: TransportKind) {
        let (_ta, _tb, c_src, c_peer) = pair::<T>(kind).await;
        let t0 = now_ns() + 300 * MS;
        let end = t0 + 4500 * MS;
        let (ls, lp) = (Buf::default(), Buf::default());
        let log_s = Arc::new(EventLog::from_writer(Box::new(ls.clone()), "src"));
        let log_p = Arc::new(EventLog::from_writer(Box::new(lp.clone()), "p1"));
        let src = run_established(
            node_cfg(0, Role::Source, t0, t0, end),
            vec![Link {
                peer: 1,
                conn: c_src,
                relayed: false,
            }],
            log_s,
        );
        let peer = run_established(
            node_cfg(1, Role::Peer, t0, t0 + 100 * MS, end),
            vec![Link {
                peer: 0,
                conn: c_peer,
                relayed: true,
            }],
            log_p,
        );
        let (a, b) = tokio::join!(src, peer);
        a.unwrap();
        b.unwrap();
        let (es, ep) = (ls.events(), lp.events());
        let kind_of = |e: &serde_json::Value| e["ev"].as_str().unwrap().to_string();
        for ev in [&es, &ep] {
            assert!(!ev.iter().any(|e| kind_of(e) == "conn_up"), "no conn_up");
            assert_eq!(kind_of(&ev[0]), "join");
        }
        let rx = ep
            .iter()
            .filter(|e| kind_of(e) == "chunk_rx" && e["dup"] == false)
            .count();
        assert!(rx >= 8, "only {rx} chunks received");
        let first_ctrl = ep.iter().find(|e| kind_of(e) == "ctrl_rx").unwrap();
        assert_eq!(first_ctrl["type"], "buffermap", "clean link: no HELLO");
        let total = |e: &serde_json::Value| {
            ["ctrl_tx", "ctrl_rx", "data_tx", "data_rx"]
                .iter()
                .map(|k| e[k].as_u64().unwrap())
                .sum::<u64>()
        };
        let pb: Vec<_> = ep.iter().filter(|e| kind_of(e) == "bytes").collect();
        let sb: Vec<_> = es.iter().filter(|e| kind_of(e) == "bytes").collect();
        assert!(!pb.is_empty() && !sb.is_empty());
        for e in &pb {
            assert_eq!(e["relayed"].as_u64().unwrap(), total(e), "{e}");
        }
        assert!(pb.last().unwrap()["relayed"].as_u64().unwrap() > 100_000);
        assert!(sb.iter().all(|e| e["relayed"] == 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn run_established_quic_multi() {
        established_flow::<QuicTransport>(TransportKind::QuicMulti).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn run_established_tcp() {
        established_flow::<TcpTransport>(TransportKind::Tcp).await;
    }
}
