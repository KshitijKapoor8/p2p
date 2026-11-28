# DESIGN: QUIC-native mesh P2P live streaming

Status: Phase 0 draft, 2026-11-27. §1 is **frozen**. Sections §2–§9 can change only through the `architect` agent, and each change gets a JOURNAL entry.

---

## 1. Research question and hypotheses (FROZEN 2026-11-27, do not edit)

> In a mesh P2P live-streaming overlay, how much does per-chunk QUIC stream multiplexing improve playback continuity and latency compared to a TCP-based design, and how do packet loss and RTT change that benefit?

- **H1:** Under random loss ≥1%, QUIC with one stream per chunk achieves a higher on-time chunk ratio than TCP with a single multiplexed connection, and the gap grows with loss rate and RTT.
- **H2:** At 0% loss, QUIC and TCP are statistically indistinguishable on on-time ratio. Any gap here points to an implementation artifact, not head-of-line (HoL) blocking.
- **H3:** The benefit comes from removing HoL blocking. QUIC run over a *single ordered stream* should perform close to TCP. (This ablation is mandatory.)
- **H4:** Hole-punching success depends on NAT type. Symmetric↔symmetric pairs fail and fall back to relay for both transports. TCP simultaneous-open succeeds less often than UDP punching.

Operationalisation (written alongside the freeze; it defines the tests, not the hypotheses):

- **"Statistically indistinguishable" (H2):** the 95% bootstrap CI of the paired difference in on-time ratio (QUIC-multi − TCP) contains 0 **and** lies within ±2 percentage points (equivalence margin).
- **"Higher" (H1):** the 95% CI of the paired difference lies strictly above 0 in that cell.
- **"Grows with loss/RTT" (H1):** the paired difference is monotone non-decreasing across loss levels at fixed RTT (and vice versa), and the slope coefficient in an OLS fit of diff ~ loss + RTT is positive with a CI excluding 0.
- **"Close to TCP" (H3):** the CI of (QUIC-single − TCP) contains 0, or its magnitude is < 25% of |QUIC-multi − TCP| in the same cell.
- **H4:** success is measured per (NAT-pair class, transport) over ≥ 20 attempts. "Less often" means a one-sided Fisher exact test at p < 0.05.

Related work shows the gap is narrow (RELATED_WORK §7). The contribution is therefore framed as **quantifying HoL in a mesh-pull overlay, including how it amplifies across overlay hops and how it splits between the control path and the data path**, rather than as a claim that multistreaming fixes HoL.

## 2. System overview

```
 source ──► mesh of N peers (each keeps k neighbors) ◄──► rendezvous (signalling, reflection, punch coordination, relay)
             pull protocol: BUFFERMAP / REQUEST / CHUNK / HAVE
```

- The source publishes chunk `s` at wall-clock time `pub(s) = t0 + (s+1)·D`. A chunk is complete when its interval ends. D is the chunk duration (1 s by default).
- The source is a node in the overlay with degree `k_src`. It is pull-only: it serves requests and never requests anything.
- Peers pull missing chunks inside a sliding window, re-serve what they hold, and run a playout simulation. Nothing is decoded.
- In NAT streaming runs the rendezvous and its relay run on the dedicated unshaped core node `p2ps-relay` (§9), never on the source node, so relayed bytes never share the source's uplink.

## 3. Crate layout (Cargo workspace `crates/`)

| Crate | Responsibility | Depends on |
|---|---|---|
| `p2ps-proto` | Message types, encode/decode, version byte | – |
| `p2ps-metrics` | Monotonic clock, JSONL event writer, event schema | – |
| `p2ps-transport` | `Transport` / `Conn` traits; `quic_multi`, `quic_single`, `quic_single_data` (secondary ablation), `tcp`, `tcp_n` (secondary); shared TLS config | proto, metrics |
| `p2ps-sched` | `Scheduler` trait: random, rarest-first, EDF, hybrid | proto |
| `p2ps-source` | Synthetic chunk trace (seeded), or an ffmpeg-segmented file; wall-clock publisher | proto |
| `p2ps-peer` | Neighbor management, buffer maps, pull loop, re-serve, playout simulation. **Generic over `T: Transport`.** Two entry points share one event loop: `run<T>` (flat runs: accept loop + dials) and `run_established<C: Conn>(cfg, Vec<Link{peer, conn, relayed}>, log)` (NAT runs: links set up before t0; no accept loop, no dials, no `conn_up`; `bytes.relayed` = all four counters on relayed links). The public entry points are architect-gated. | proto, transport (trait only), sched, metrics |
| `p2ps-rendezvous` | Registration, neighbor assignment, address reflection (UDP and TCP), punch coordination, relay fallback with byte accounting (inside the rendezvous process, one session per pair and attempt on its own port: a UDP datagram relay for the QUIC arms, a token-paired TCP splice for TCP; it never terminates QUIC/TLS, which stays end-to-end; one `relayed` JSON line per session). `client::establish_edges<T>` sets up all of a node's overlay edges concurrently for NAT streaming runs: one signalling connection and one endpoint on `(bind_ip, 0)` per edge, attempt id `(lo<<16)\|hi`, the later joiner initiates, punch then relay. Punch tie-break v2 (§7). In streaming runs the rendezvous process runs in `p2ps-relay` (netlab) or on 127.0.0.1 (loopback) | proto, metrics, transport (traits + `PunchTransport` impls for QuicTransport/TcpTransport, whose `RELAY` const picks the relay type; no kind dispatch), tokio, serde_json, socket2; JSON-lines signalling over TCP (out-of-band, identical for all arms); reflexive address observed via the data transport itself |
| `p2ps-harness` | Binary: `run` / `sweep` / `node` subcommands, TOML config, netns exec, manifest | all |

**One binary:** `p2ps-harness node --role {source,peer,rendezvous} ...` runs inside a netns. `run` spawns these processes via `ip netns exec`. Using one binary means one build and one git SHA in every manifest.

## 4. Transport abstraction (FROZEN at interface-freeze commit)

```rust
pub enum TransportKind { QuicMulti, QuicSingle, QuicSingleData, Tcp, TcpN(u8) } // manifest only

pub trait Transport: Send + Sync + 'static {
    type Conn: Conn;
    /// Dial; `punch` = Some(..) means a simultaneous-open/punch at the coordinated instant.
    async fn connect(&self, remote: SocketAddr, punch: Option<PunchPlan>) -> io::Result<Self::Conn>;
    async fn accept(&self) -> io::Result<(Self::Conn, SocketAddr)>;
    fn local_addr(&self) -> SocketAddr;
    fn kind(&self) -> TransportKind;
}

pub trait Conn: Send + Sync + 'static {
    /// Control messages (HELLO, BUFFERMAP, REQUEST, HAVE).
    async fn send_ctrl(&self, m: &Msg) -> io::Result<()>;
    /// One chunk. `prio` is lower = more urgent (deadline order). It is a hint; FIFO transports ignore it.
    async fn send_chunk(&self, c: &Chunk, prio: i32) -> io::Result<()>;
    /// Next inbound message of either class, already decoded.
    async fn recv(&self) -> io::Result<Msg>;
    fn stats(&self) -> ConnStats; // bytes tx/rx by class, handshake_ns, path RTT estimate if available
}
```

Async fn in traits is used natively (Rust ≥1.75). The peer is generic over `T`, which monomorphizes into identical source code across arms.

### Arm semantics

| Arm | Control channel | Chunk channel | What it isolates |
|---|---|---|---|
| **QUIC-multi** (treatment) | 1 bidi stream | **1 fresh uni stream per chunk**, stream priority = −deadline (EDF) | full multiplexing |
| **QUIC-single** (mandatory ablation, H3) | the same single bidi stream | the same single bidi stream, framing byte-identical to TCP | QUIC stack minus multiplexing |
| **TCP** (baseline) | 1 TLS 1.3 over TCP connection | same connection | kernel TCP + TLS |
| QUIC-single-data (secondary) | 1 bidi stream | 1 separate uni stream carrying all chunks in order | control-path HoL vs data-path HoL |
| TCP-N (secondary) | conn 0 | round-robin across N conns (N=4) | stronger TCP baseline |
| QUIC-multi-RR (secondary) | 1 bidi | uni stream per chunk, **equal** priority | stream-scheduler sensitivity (RELATED_WORK §6) |

- **Request cancellation (`RESET_STREAM`):** excluded from the core arms, because it would change application behaviour. It is listed as the M100+ extension (RELATED_WORK §7(b)).
- **Duplicate delivery:** possible after a re-request. Duplicates are counted as overhead.

## 5. Fairness controls (enforced and recorded in the manifest)

| Control | QUIC (quinn 0.11) | TCP (tokio + tokio-rustls) |
|---|---|---|
| CC | `CubicConfig` | `net.ipv4.tcp_congestion_control=cubic`, set in every netns |
| Initial window | set explicitly to 14480 B (quinn's default is 12000 B), matching Linux IW10 at MSS 1448 | IW10 (kernel default) |
| Slow start after idle | quinn never resets cwnd on idle (verified in quinn-proto 0.11.19) | `net.ipv4.tcp_slow_start_after_idle=0` in every netns |
| TLS | rustls 0.23, same provider (ring), TLS13_AES_128_GCM_SHA256 only, ECDSA P-256 self-signed, no resumption or 0-RTT | identical |
| Nagle | n/a | `TCP_NODELAY` |
| Buffers / windows | `SO_SNDBUF`/`SO_RCVBUF` = 4 MiB (the effective value is determined by `rmem_max`/`wmem_max`, which are read back per node netns into the manifest; the run is INVALID if they are below the request); `receive_window` = `stream_receive_window` = `send_window` = 4 MiB; `max_concurrent_uni_streams` = 1024 | `SO_SNDBUF`/`SO_RCVBUF` = 4 MiB (this disables autotuning on both sides) |
| ECN | off | `net.ipv4.tcp_ecn=0` |
| MTU | 1500 on all veths; quinn PMTUD off, `initial_mtu` = `min_mtu` = 1472 (full 1500 B IP packets, review N1), so the black-hole detector cannot drop to 1200 under loss | MSS 1448 (1500 B IP packets) |
| Offloads | quinn uses UDP GSO at the socket. TSO, GSO and GRO are **off on every veth** (`up.sh`), so the kernel segments in software and netem sees MTU-sized packets for both arms | same |
| Pacing | **always on in quinn, cannot be disabled** | none (Cubic without fq); a known asymmetry, see THREATS #2 |

The 4 MiB buffers exceed the BDP for the largest cell (200 ms × 20 Mbps = 500 KB) by 8×, so flow control should never bind. The harness logs whether it does, via quinn stats or `ss -ti`.

## 6. Wire protocol (`p2ps-proto`, FROZEN at interface-freeze commit)

Each frame has a 6-byte header followed by a body:

```
| ver u8 = 1 | type u8 | len u32 BE (body length) | body ... |
```

The same framing is used on every channel. A QUIC-multi uni stream carries exactly one CHUNK frame and is then finished. Integers are big-endian, encoded by hand with no serde. Unknown `ver` is a hard error.

| type | Name | Body |
|---|---|---|
| 1 | HELLO | peer_id u32, role u8, listen_port u16 |
| 2 | BUFFERMAP | sent_ns u64, base_seq u32, nbits u16, bitmap bytes (bit i = seq base+i held) |
| 3 | REQUEST | sent_ns u64, seq u32 |
| 4 | CHUNK | sent_ns u64, seq u32, pub_ns u64, hop u8, payload_len u32, payload |
| 5 | HAVE | sent_ns u64, seq u32 |

- `sent_ns` is the sender's `CLOCK_MONOTONIC` reading. All netns share one clock, so `recv_ns − sent_ns` is the exact one-way message latency. It is used for the control-path HoL metric (M7). It is stamped by the application at **enqueue** time, identically for all arms, so M7 includes app-queue and transport send-buffer wait. That wait is part of the HoL construct being measured (review N2).
- `hop` = 0 at the source, incremented on each re-serve. Used for the hop-amplification analysis (M5b).
- Payload is filler (a seeded PRNG), not video. Only sizes matter.

## 7. Peer algorithm (transport-agnostic)

Parameters, identical across arms, live in the `[peer]` TOML section. Defaults are shown.

- `k=4` neighbors. Neighbor assignment is computed **offline by the harness** with `p2ps_rendezvous::build_graph(n, k, k_src, seed)` and handed to each node. This guarantees identical graphs across arms. For each edge, the endpoint that joins later dials. (The online rendezvous is only needed for NAT/punching experiments.)
  - **NAT streaming runs** (`[nat]` in the run config): no dials at join. Every edge is set up in a fixed **setup phase** `[setup_start, t0)` with `setup_ms` = 20 s, identical for every arm and seed: rendezvous registration, a coordinated punch (5 s timeout), then relay fallback (5 s), with the later joiner as initiator. Joins and the stream start after t0 (joins at t0 + 1 s + stagger, as in flat runs), so connection setup never overlaps steady state. Each node writes one attempt report per edge to `<node>.punch.jsonl`; a failed edge is logged as `conn_down{reason: "setup failed"}` and the run is INVALID. NAT and flat cells are never pooled (one endpoint per link vs one per node). The graph is a seeded greedy-fill random graph: nodes are visited in random order and each takes random eligible partners until it reaches degree k. The source is capped at `k_src=4`, links are bidirectional, and the graph is retried with seed+i until it is connected. The same seed gives the same graph in every arm.
  - **Punch tie-break (v2, 2026-11-28).** Both peers dial at `at_ns` and accept. The lower id L commits to exactly one connection per attempt by sending its only HELLO on it: its own dial as soon as it connects; or the accepted connection (whose HELLO from H was read) as soon as its own dial has failed, or at `min(t_acc + G, max(t_acc, deadline − G))` while its dial is still pending (`ADOPT_GRACE` G = 250 ms). L never falls back after committing. The higher id H keeps the first connection on which L's HELLO arrives and replies with a HELLO if it accepted it. Every kept connection carries exactly one HELLO each way. Losers, including dials that complete after the decision, carry no HELLO and are closed `LOSER_GRACE` (2 s) after the decision or after their completion. Whether a direct path is found does not depend on id order. TCP punch TLS roles: lower id = client; an inbound connection whose source port does not match a registered punch target uses the role registered for its IP if that is unambiguous. v1 (L keeps its own dial unless it fails) was id-order dependent; H4 data from v1 are labelled `tiebreak=v1`.
- **Buffer map:** sent every `bm_interval=250 ms`, plus a HAVE on each new chunk. It advertises the `2W` seqs ending at the newest held seq.
- **Request window:** `[lo, min(newest_seen, lo+W−1)]` with `W=10`, where `lo = play_seq+1` after startup and `s0` before (review N4).
- **Pull loop** (tick 50 ms): candidates are the missing seqs in `[play_pos, newest_seen]` held by ≥1 neighbor.
  - The scheduler orders the candidates and chooses a neighbor.
  - At most `max_inflight_per_neighbor=4` outstanding requests per neighbor. This cap sets how many chunks are concurrently in flight on one connection, the precondition for inter-chunk HoL. It is reported in the manifest and swept in a secondary sweep.
- **Request timeout:** `req_timeout = 3 s`. On expiry the chunk is re-requested from a different holder if one exists. Fixed rather than RTT-adaptive, so both arms use the same rule.
- **Serving:** requests are served FIFO per neighbor connection, with `prio = seq` passed as a hint. The upload rate is limited only by tbf in netlab, not by the application.
- **Default scheduler:** hybrid. EDF for the 3 seqs nearest the playout deadline, rarest-first for the rest. Neighbor choice is the holder with the fewest outstanding requests, ties broken by seeded RNG.

### Playout simulation

The peer's join time `t_join` is staggered, uniformly drawn by seed over [0, 2] s.

- **Start seq:** `s0` = the newest seq advertised by any neighbor within 1 s of join, minus `L0=2`.
- **Startup:** playout starts once seqs `s0..s0+B-1` (`B=2`) are all held. Call that time `t_start`.
- **Playback:** the playhead plays seq `s` for D seconds. If `s+1` is missing when its turn comes, a **stall** begins and lasts until it arrives. Seqs are never skipped.

## 8. Metrics (definitions; each is computed from JSONL only)

Notation: `pub(s)` = the source publish time (event `publish`); `rx_p(s)` = the first time peer p holds the complete chunk s (event `chunk_rx`, `dup=false`). Steady-state set `S_p` = the seqs with `pub(s) ≥ t_join_p + warmup` (warmup = 5 s) and `pub(s) ≤ t_end − Δ` (so every counted chunk had its full deadline before the run ended).

| ID | Metric | Definition |
|---|---|---|
| **M1** | **On-time delivery ratio (primary)** | Per peer: `OT_p = |{s ∈ S_p : rx_p(s) ≤ pub(s) + Δ + slack}| / |S_p|`. Δ = target live latency (default 6 s); slack configurable (report 0 and 1 s). Run value = mean over peers. This is a fixed-lag deadline, independent of stall dynamics, so the arms are compared against the same deadline. |
| M2 | In-order arrival ratio; reorder distance | Order peer p's first arrivals by `rx`. In-order ratio = the fraction of arrivals whose seq is greater than every earlier seq. Reorder distance of s = `max(seq seen before s) − s` when that is positive. Report the CDF. |
| M3 | Startup delay | `t_start − t_join`. |
| M4 | End-to-end latency | For each played seq s ∈ S_p: `play_p(s) − pub(s)`, where `play_p(s)` is when the playhead begins s. Report p50, p95 and p99 over all (p, s) in the run, and per-peer p95. |
| M5 | Stalls | Count, total stall time, and stall ratio = stall time / (t_last − t_start) per peer, where t_last = the end of playback of the last published chunk (run_end otherwise). Waiting for the nonexistent chunk after the end of the stream is not a stall. |
| M5b | Hop amplification | `rx_p(s) − pub(s)` grouped by the `hop` of the copy received. For each hop count h, report the per-hop increment between QUIC-multi and TCP. |
| M6 | Source upload bytes (**not yet implemented**; M100) | Payload and control bytes sent by the source, against N. P2P vs the client–server baseline (every peer's only neighbor is the source; same transport). |
| M7 | Control-path latency | `recv_ns − sent_ns` for BUFFERMAP and REQUEST. Isolates control-path HoL. |
| M8 | Overhead | (control bytes received + duplicate chunk payload bytes) / unique payload bytes delivered, summed over peers. As implemented, chunk framing (6 B header + 25 B chunk header per chunk, < 0.03%) is omitted. Measured at the application layer; transport header overhead (QUIC and TLS records) is reported separately from interface counters (`ip -s link`). |
| M9 | Connection setup | `handshake_ns` per connection (TCP: SYN to TLS finished; QUIC: Initial to handshake confirmed), also expressed in RTTs. Reported separately and never mixed into M1–M5. In NAT runs the `conn_up` events come from the setup phase (method punched\|relayed) and the per-edge punch/relay times from the manifest's `edges[]`; both lie before t0. |
| M10 | Hole-punch success | Per (NAT-pair class, transport): success = a direct connection established within 5 s of the punch instant. Otherwise relay. Report success / attempts, Wilson 95% CI, and relayed bytes / total bytes. `elapsed_ns` = punch instant .. first usable connection on this side; `decided_ns` = punch instant .. kept connection confirmed on this side (includes `ADOPT_GRACE` when `grace_adopt`). Success is counted per side and both-sides; disagreements are reported. Each cone–symmetric class is measured in both id orders. In NAT streaming runs, **primary:** app-level, receiver-side relayed bytes / total bytes over the steady-state window (from `bytes` events: `ctrl_rx + data_rx` on relayed links / on all links). **Secondary:** wire-level relay-session bytes (rendezvous `relayed` lines), which differ per arm by construction (QUIC duplicate handshakes, TLS vs QUIC framing). |

**Unit of analysis:** one run (peers within a run are correlated). The statistic is the mean of paired differences across seeds, with a 95% bootstrap CI (10,000 resamples, percentile method) and Wilcoxon signed-rank as a secondary test. A run is **INVALID** (kept and reported, but excluded) if any of these holds:

- peak host CPU > 80% of the cores,
- measured loss outside ±30% (relative) of the configured value,
- any process crashed,
- any peer log is missing.

NAT streaming runs are also INVALID on:

- `edge_not_established`: an overlay edge has no usable connection on both sides after setup;
- `edge_up_after_t0`: an edge became usable after t0 (setup overlapped the stream);
- `relay_drops_after_pair`: the UDP relay dropped a datagram after both sides were pinned (`dropped_after_pair` > 0);
- `rendezvous_crashed`: the rendezvous exited before the harness stopped it;
- `rdv_log_missing`: `rdv.jsonl` is missing or empty.

A gateway label that does not match `nat.types`, or a missing `p2ps-relay`, aborts the run before anything is written.

### JSONL schema (`p2ps-metrics`, one file per node: `results/<run>/<node>.jsonl`)

Each line looks like `{"t": <ns CLOCK_MONOTONIC>, "node": "p3", "ev": "<type>", ...fields}`.

| ev | Fields |
|---|---|
| run_start | role, peer_id, transport, config_hash |
| join | (none) |
| publish | seq, size |
| conn_up | remote, method (direct\|punched\|relayed), handshake_ns, initiator (bool) |
| conn_down | remote, reason |
| punch | remote, nat_pair, transport, result (ok\|fail), elapsed_ns |
| req | seq, to |
| req_timeout | seq, to |
| chunk_rx | seq, from, size, pub_ns, sent_ns, hop, dup |
| ctrl_rx | type, from, sent_ns |
| play_start | seq |
| play | seq |
| stall_start / stall_end | seq |
| bytes | (every 1 s) per neighbor: ctrl_tx, ctrl_rx, data_tx, data_rx, relayed |
| run_end | (none) |

## 9. Testbed (netlab)

- **Router netns:** `p2ps-rt` has a Linux bridge `br0` (the "internet", 10.0.0.0/16, no NAT).
- **Node netns:** each node `p2ps-n<i>` (node 0 = source) connects through its access netns `p2ps-m<i>` to `br0` in the core `p2ps-rt`. Peers are public in the **transport experiments (H1–H3)**. NATs are deliberately absent there, to keep NAT behaviour from confounding the transport comparison.
- **NAT experiments (H4):** opt-in with `P2PS_NAT="<i>:<type> ..."` (for example `P2PS_NAT="1:eim 2:edm 3:eim-eif" netlab/session.sh 4 …`). If it is unset or empty, the flat topology is unchanged: the netns state was diffed byte-identical against the pre-NAT `up.sh`.
  - **Topology.** A NATed node i (1 ≤ i ≤ 199, never node 0) gets a gateway netns `p2ps-g<i>` between `p2ps-n<i>` and `p2ps-m<i>`:
    - `p2ps-n<i>` has v<i> 192.168.i.2/24, with its default route via 192.168.i.1.
    - It connects to `p2ps-g<i>` on l<i> (192.168.i.1). The gateway's public side w<i> is 10.0.0.(10+i)/16 and connects to a<i> in `p2ps-m<i>`.
    - The public address, the access bridge and every qdisc are therefore unchanged, and `shape.sh` applies as before.
    - The gateway forwards (`ip_forward=1`) and adds no delay.
    - Offloads, including tx-udp-segmentation, are off on l<i> and w<i>, with the same loud check as the other veths.
  - **NAT types** (nftables table `ip p2ps-nat` in the gateway; the table comment carries the label):
    - `eim`: EIM + APDF ("port-restricted cone"). `masquerade persistent` (port-preserving; `persistent` is a no-op with one public IP) with conntrack's default filtering.
    - `edm`: APDM + APDF ("symmetric"). `masquerade random,fully-random`, so each new 5-tuple gets a random port.
    - `eim-adf`: EIM + ADF ("restricted cone"). The same as `eim`, plus a `dnat` to the node for inbound packets whose (source IP . destination port) is in a dynamic set. Outbound packets fill and refresh the set with (remote IP . source port), with a 120 s timeout. UDP and TCP.
    - `eim-eif`: EIM + EIF ("full cone"). The same as `eim`, plus a `dnat` for inbound packets to any port in a dynamic set of ports the node has sent from (120 s timeout, refreshed by outbound packets). UDP and TCP.
      - This is a true mapping-gated full cone, not a DMZ host: inbound traffic to a port that has never been used outbound is dropped (verified).
  - **Unsolicited inbound is silently dropped** by every gateway: no ICMP unreachable and no RST, per RFC 5382 REQ-4.
    - This is load-bearing for punching. If an early punch packet were answered locally, its conntrack entry would be confirmed. That entry collides with the node's later outbound mapping to the same peer, which forces a port remap and breaks EIM.
  - **Reflector.** In NAT mode, node 0 (public) gets a second address 10.0.1.10/16 on v0. `netlab/natprobe.py` runs an RFC 5780-style reflector there, on 10.0.0.10 and 10.0.1.10 × UDP/TCP ports 3478 and 3479.
  - **Verification.** `netlab/natverify.sh` classifies each NAT and checks it against its label:
    - UDP mapping (EIM/ADM/APDM) and UDP filtering (EIF/ADF/APDF). Filtering is tested before ip2 and P+1 are contacted.
    - TCP mapping, from one local port to three destinations.
    - Reachability.
    - A UDP hole punch for every NAT pair.
    - Shaping on a NATed node.
    - **Labels are trusted only after a PASS.**
  - **Not emulated:**
    - Port-overloading pools with several inside hosts (one host per NAT).
    - Hairpinning.
    - Mapping timeouts other than the kernel and set defaults.
    - ADM ("address-dependent mapping"), which is rare.
    - TCP filtering classes beyond the set rules (not probed).
- **Relay node (NAT streaming runs):** opt-in with `P2PS_RELAY=1`. Netns `p2ps-relay` at 10.0.2.250/16 is attached directly to `br0` (veth `vr`–`cr`) with no access netns and no qdisc. It runs the rendezvous and relay (signalling 10.0.2.250:3480, data 10.0.2.250:4433). A relayed path therefore crosses the same two shaped access links as a direct path. It has the endpoint sysctls (cubic, slow-start-after-idle 0, ECN 0, rmem/wmem_max ≥ 4 MiB, read back into the manifest) and offloads off with the same check. The relay is not rate-limited; a peer-shaped relay link is future work.
- **Link conditions:** applied in a per-node, socket-free access netns `p2ps-m<i>` (an L2 bridge between the node's veth and the core's veth), on both of its egress ports. No qdisc ever sits in a namespace with endpoint sockets (THREATS #4).
  - The egress toward the core is upload and the egress toward the node is download. A peer-to-peer packet therefore crosses 2 netem qdiscs.
  - For a configured path RTT R and path loss p: each qdisc gets one-way delay R/4, and loss `p_link = 1 − sqrt(1 − p)`, so the end-to-end per-direction loss is p.
  - Jitter is off by default (it reorders under netem).
  - GE bursty loss is `loss gemodel` with parameters chosen so the mean loss equals p and the mean burst length is 4 packets.
  - Rate: a tbf child under netem.
    - Peer upload: 4 Mbps; download: 20 Mbps.
    - Source upload: 8 Mbps.
    - Bitrate: 1.2 Mbps (mean chunk 150 KB, lognormal size with CoV 0.25, seeded).
- **Verification before each sweep:** ping, or a UDP probe, across each configured cell to measure RTT and loss (configured vs measured goes into the manifest). The manifest also records `tc -s qdisc` drop counters after each run.

## 10. Manifest (`results/<run>/manifest.json`)

The manifest records:

- the git SHA and dirty flag, the config path and its SHA-256, the seed, `uname -r`, and the CPU model and core count;
- CC per arm (quinn config, plus sysctl read back from each netns);
- the TLS suite, socket buffer sizes and quinn windows;
- the netem and tbf command lines plus measured RTT and loss;
- per-run CPU (peak and mean from `/proc/stat`), process exit codes and the INVALID reasons;
- the timestamps for start and end;
- NAT runs (`nat`): `types` plus each gateway's label and `nft -s -t list ruleset` SHA-256; the rendezvous config (netns, addresses, timeouts, lead, relay idle and buffers) and its exit; the `p2ps-relay` sysctls; `setup_start_ns`, `t0_ns`, `setup_ms`; `edges[]` (a, b, attempt, nat_pair, method, punch elapsed, relay elapsed, up_ns); the sorted `relayed_edges`; the `relay_sessions` lines and their totals.

## 11. Threats to validity

See `docs/THREATS.md`.
