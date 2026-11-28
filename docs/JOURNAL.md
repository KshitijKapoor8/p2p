# Lab journal

## 2026-11-27: Phase 0 setup and scope decisions
- **Budget.** The PI gave a 2–3 h session for now, with more later. Defaults:
  - Runs stream for 30 s in this session and 120 s in the real sweep.
  - N=10 peers, k=4.
  - TCP-N is a secondary sweep only.
  - A 45-run exploratory mini-sweep comes before the 900-run core sweep.
  - *Alternatives considered:* a 60 s or 300 s run length, and N=20 or N=50. All were rejected as infeasible inside the budget.
- **Agent registration.** Agents defined in `.claude/agents/` do not register until the session reloads. In this session, delegated work runs as `general-purpose` agents told to follow the corresponding agent file. Literature research ran this way.
- **Related work** (RELATED_WORK.md §7). The gap is **narrow**: multistreaming is already known to remove HoL (SCTP, HTTP/3, MoQ/WARP). As a result:
  - The framing shifts to quantifying HoL in mesh-pull P2P.
  - **Hop amplification** (M5b) and **control-path latency** (M7) were added as metrics.
  - **QUIC-single-data** and **QUIC-multi-RR** were added as secondary ablations.
  - Deadline-ordered stream priorities are the QUIC-multi default.
  - RESET_STREAM cancellation is deferred as an M100+ extension, because it changes application behaviour.
- **NAT traversal: reimplement, not reuse.** A minimal DCUtR-style rendezvous is shared by both transports.
  - iroh was rejected: it has no TCP arm, uses a different QUIC stack, and relays over TCP.
  - libp2p was rejected: it forces yamux onto TCP, which changes the TCP arm.
- **NATs absent from the H1–H3 transport experiments.** Peers are public there, to remove the NAT confound. NATs are used only for the H4 matrix and the M75 punch demonstration.
- **Primary-metric choice.** M1 uses a fixed-lag deadline `pub(s)+Δ+slack` rather than the stall-adjusted playout schedule. With a fixed lag, the deadline cannot shift with each arm's stall history. Stall-based measures are reported separately (M4, M5).
- **Environment note.** In the agent shell, `ls` (aliased to eza) hangs; use `command ls`. `uv` is not installed yet.

## 2026-11-27: Interface freeze
- **Blocker found: netlab cannot run until a reboot.** The running kernel is 6.18.54, but `/lib/modules/6.18.54-1-lts` was removed by a package upgrade (6.18.65 is installed). As a result `veth`, `sch_netem`, `sch_tbf` and `nft_masq` cannot be loaded, even as root.
  - Rootless netns via `unshare --user --map-root-user --net --mount` (tmpfs on /run for `ip netns`) worked up to `ip link add type veth`.
  - So **after a reboot, netlab can run without sudo**, provided the modules are loaded. In a user namespace they won't autoload, so the PI may need a one-time `modprobe veth sch_netem sch_tbf nft_masq nft_chain_nat`, or a modules-load.d entry.
  - Until then, the smoke test runs on loopback with no emulation. That is valid only as the 0-loss sanity check, not as an experiment.
- **Neighbor graph computed by the harness, not the online rendezvous**, for the transport experiments. *Why:* this guarantees an identical graph per seed across arms and removes a moving part from H1–H3. *Alternative:* rendezvous-assigned neighbors, which are order-dependent at join time. The online rendezvous remains in scope for the H4 punching experiments.
- **`TransportKind` contents.** QuicMulti, QuicMultiRr, QuicSingle, QuicSingleData and Tcp. TCP-N is not in the enum yet; it is a secondary arm, added when needed through the architect agent.
- **`Conn` API.** `send_chunk(c, prio)` resolves on handoff to the transport, not on ACK. `sent_ns` is stamped by the application at enqueue time, so sender-side queueing (including HoL in the TCP send buffer) is counted in M7 and in the chunk's `rx − sent`.

## 2026-11-27: sched, source, rendezvous implementation notes
- **`build_graph` algorithm differs from the DESIGN §7 prose.** DESIGN describes join-order attachment ("`min(k, joined)` neighbors among peers already joined plus the source"). The implementation is instead a seeded greedy fill: nodes are visited in a random order, and each one links uniformly to non-adjacent nodes that still have spare degree, until it reaches its cap (k, or k_src for node 0). Attempt `a` uses seed `seed + a`, and we retry up to 1000 times until the graph is connected and the source has at least one neighbor. *Why:* the orchestrator specified it, and it does not depend on join times, which are drawn separately. *Alternative:* join-order attachment as in the prose. Both give the same graph in every arm for the same seed, so fairness is unaffected. The DESIGN wording should be reconciled by the architect.
- **Rarest-first ties.** A seeded shuffle followed by a stable sort on holder count. Ties are random, but deterministic per seed. EDF ties are broken by seq.
- **`assign` tie order.** The tied holders are deduplicated and sorted by ascending PeerId before `tiebreak(n)` picks among them. `tiebreak` is only called when n > 1, and its result is reduced mod n.
## 2026-11-27: p2ps-transport implementation
- **QUIC MTU pinned with `min_mtu = initial_mtu`.** With PMTUD off (`mtu_discovery_config(None)`), quinn's black-hole detector still runs. After loss bursts it drops `current_mtu` to `min_mtu` (default 1200) (quinn-proto 0.11.19 `connection/mtud.rs:155-160`). Under netem loss this would silently shrink QUIC packets to 1200 B while TCP keeps MSS 1448. Setting `min_mtu = initial_mtu = 1452` keeps the MTU fixed. *Alternative:* leave the default, which was rejected because it would make the packet size loss-dependent on one arm only.
- **quinn's Cubic initial window is 12000 B, not 14720 B.** `CubicConfig::default()` is `14720.clamp(2*1200, 10*1200)` = 12000 (`congestion/cubic.rs:266`, `congestion.rs:105`). DESIGN §5 assumes 14720. Linux IW10 at MSS 1448 is 14480 B. Left at quinn's default and flagged for the architect; matching would mean setting `CubicConfig::initial_window(14480)`.
- **No slow-start restart after idle in quinn.** Neither quinn's Cubic nor the `Controller` trait resets cwnd after idle (grep shows no idle handling in `congestion/`). ACKs of app-limited flights do not grow cwnd (`cubic.rs:102`). This matches the `tcp_slow_start_after_idle=0` setting. Residual asymmetry: quinn's cubic time `t = now - ca_start_time` (`cubic.rs:131`) keeps running through idle periods. Linux shifts the epoch after idle. Growth is still capped at 1 MTU per ACK (`cubic.rs:160-163`).
- **Pacing is always on in quinn** (`connection/mod.rs:625-640`, burst = cwnd×2 ms/RTT, clamped to 10..256 MTU, `pacing.rs:132-151`). It cannot be disabled. Linux TCP paces only with fq/BBR. This is an inherent stack difference to record in THREATS.
- **GSO on by default** (`config/transport.rs:351,402`, `connection/mod.rs:467`). It is left on per DESIGN §5.
- **Equal-priority QUIC streams are round-robined** (`send_fairness` default true, `config/transport.rs:380`). So QUIC-multi-RR interleaves concurrent chunks rather than sending them FIFO.
- **QUIC `accept()` resolves only after the dialer's first control bytes.** quinn announces a stream to the peer only when data arrives, so the app must send HELLO right after `connect()`. `handshake_ns` excludes that wait.
- **TCP dials from the listening port** (SO_REUSEADDR + SO_REUSEPORT) for later simultaneous open. It falls back to an ephemeral port on bind failure or on `EADDRINUSE`/`EADDRNOTAVAIL` (4-tuple collision or TIME_WAIT). Consequence: if A and B dial each other concurrently, both dials share one 4-tuple. The peer must have exactly one side dial each pair.
- **Inbound queue bounded (256 msgs)** so a slow consumer backpressures into TCP/QUIC flow control, identically on both arms.

## 2026-11-27: Merge transport; QUIC/TCP parity fixes
- **Initial window.** Set quinn's IW to 14480 B for all CCs, matching Linux IW10 at MSS 1448. The default was 12000 B; leaving it would hand TCP a 20% head start on every 1 s chunk burst.
- **MTU.** The implementer pinned `min_mtu = initial_mtu`. Without that, quinn's black-hole detector shrinks packets to 1200 B under netem loss while TCP keeps MSS 1448: an unequal per-packet loss exposure.
- **Pacing asymmetry accepted.** quinn cannot disable pacing. *Alternative considered:* adding fq pacing to TCP. Rejected for the core sweep because Linux default TCP is the stated baseline. Documented in THREATS #2; possible sensitivity run later with `fq` on TCP.
- **Equal-priority QUIC streams are round-robined** (`send_fairness`). That is exactly what the QuicMultiRr arm tests.

## 2026-11-27: Testbed fairness bug caught before any data (qdisc placement)
- **What.** The first netlab draft put netem and tbf on the sender's own veth egress, inside the netns holding the TCP or QUIC socket. In that position Linux TCP gets local signals that UDP never sees: TSQ backpressure, and qdisc drop return codes treated as local congestion. Upload shaping would then have been lossless backpressure for TCP but silent drops for QUIC.
- **Fix.** Each node now has a socket-free access netns `p2ps-m<i>` (an L2 bridge), which holds all qdiscs. *Alternative:* ifb redirect. Rejected: the ifb module isn't loaded either, and the result is harder to reason about.
- No data had been collected with the old layout.

## 2026-11-27: Provenance and integrity fixes in the harness
- **Build SHA.** `git_sha` and `git_dirty` were read at run end, so a long sweep running an older binary would have been labelled with a newer commit. They are now embedded at build time via `build.rs`. The loopback sanity runs made before this fix carry the run-time SHA; they are sanity-only, which is acceptable.
- **Measured-loss check implemented** (DESIGN §8 INVALID criterion). Per run, the harness snapshots `tc -s qdisc` for every access port before and after, pools netem drops over offered packets, converts to path loss as 1−(1−link)², and flags the run INVALID if this is more than 30% off the configured value. **To verify after reboot:** whether tbf child drops are also counted in the parent netem `dropped` counter; the code currently assumes they are and subtracts them.

## 2026-11-27: Loopback sanity sweep; pre-M75 methodology review
- **Sanity sweep** (`results/smoke-loopback-arms`; 3 arms × 2 seeds, 30 s, N=10, loopback without emulation; INVALID by design, sanity only):
  - Every arm reaches on-time 1.000 with 0 stalls.
  - Within a seed, e2e percentiles are identical across arms to the millisecond (s1: p50 1.963 s, p99 2.773 s), so pairing reproduces graph, joins and trace exactly.
  - Handshake p50: TCP+TLS ≈ 0.50 ms vs QUIC ≈ 0.58 ms on loopback. RTT ≈ 0 here, so this reflects CPU cost, not round trips.
  - Peak CPU ≤ 24%.
- **Review `docs/reviews/m75-pre.md`: 5 blocking issues.** Actions:
  - **B1** (sysctls read from the wrong netns; manifest incomplete): fixed partly. The manifest now reads back cc/ssai/ecn/rmem_max/wmem_max per node netns, marks a run INVALID on mismatch, and stores raw `tc -s qdisc` text. Still open: socket buffer sizes read back via getsockopt.
  - **B2** (priority confounded with multiplexing): quic-multi-rr added to the mini-sweep; THREATS #16.
  - **B3** (30 s too short for the ±2 pp test of H2): netlab base raised to `stream_s=120`. Per peer that gives ≈ 120 − 5 (warmup) − 9 (Δ+tail) ≈ 106 counted chunks. Even so, 5 seeds cannot support the H2 equivalence test; **the mini-sweep is declared exploratory and cannot test H2**. H2 is tested only in the full sweep with ≥ 10 seeds, preceded by a power and precision check on mini-sweep variance.
  - **B5**: tbf latency changed from 500 ms to 100 ms; THREATS #17.
  - **B4** (shaping and loss check not validated): OPEN. This needs the real testbed after the reboot. It is the first task next session (PLAN).
  - The 10 non-blocking items are tracked in the review file.

## 2026-11-27 (post-reboot): Rootless netlab works; netem is seedable
- Kernel 6.18.65. `sch_netem` and `sch_tbf` **autoload from inside an unprivileged user namespace**, so the whole testbed runs without sudo through `netlab/session.sh`. The module pre-check in `up.sh` was removed.
- First check: 3 nodes, 20 ms / 2%. Ping RTT min 20.03 ms, avg 21.09 ms. Node netns sysctls read back cubic / ssai 0 / ecn 0 / rmem_max = wmem_max = 4 MiB. Teardown is clean.
- **netem on this kernel takes a `seed`.** Shaping now happens per run inside the harness, not per sweep cell. Each qdisc's seed is `seed·1000 + 2·node + dir`, so the paired arms of a seed see identical per-qdisc loss PRNG streams. *Caveat:* the arms send different packet sequences, so the same PRNG stream means the same loss pattern by packet index, not the same packets. Pairing gets tighter but is not perfect. THREATS #5 has been updated.

## 2026-11-27 (post-reboot): Non-blocking review items addressed (m75-pre)
- **N1:** QUIC `initial_mtu` = `min_mtu` = 1472, giving full 1500 B packets like TCP. Previously 1452, a 1.4% higher packet count.
- **N2, N4, N9:** DESIGN reconciled with the code: `sent_ns` is stamped at enqueue time, the request-window definition is written out, and offloads are off on veths (UDP GSO at the socket is still used).
- **N3:** M7 is now BUFFERMAP + REQUEST only (HAVE dropped), matching DESIGN. The M5 denominator and M8 are documented as implemented. M6 is marked not implemented.
- **N5:** M9 handshake is reported for the initiator side only.
- **N6:** paired t-interval and Wilcoxon p are reported next to the bootstrap CI. Contrasts added: multi−tcp, single−tcp, multi−single (H3), multi−rr (priority), rr−single (pure multiplexing). The H3 25% rule is still to be computed in RESULTS.
- **N7:** arm order rotates per seed.
- **N8:** per-node CPU via `wait4` rusage. A node using > 1.5 cores on average makes the run INVALID.
- **N10:** THREATS #18–21 added.
- **B1 leftover (socket buffer readback):** closed by argument rather than getsockopt. The effective buffer is min(request, rmem/wmem_max), with the kernel doubling for bookkeeping. `rmem_max`/`wmem_max` are now read back per node netns, and the run is INVALID if they are below the request. That pins the effective size.

## 2026-11-27 (post-reboot): First netlab smoke. The measured-loss check caught a QUIC-only loss bias
- **Run.** `results/smoke-netlab-arms`, binary cbe12fd: 4 arms × {0, 2}% × 80 ms, 30 s, seed 1.
- **Symptom.** At 0% loss, every arm passed. At 2% configured loss:
  - TCP: measured path loss **2.09%** (valid).
  - QUIC-multi, QUIC-multi-RR, QUIC-single: **0.96–0.97%**, all flagged INVALID by `LossCheck`.
- **Root cause.** veth has a separate `tx-udp-segmentation` feature that `up.sh` did not disable (it only disabled tso/gso/gro). quinn's UDP-GSO super-packets therefore reached the netem qdiscs in the access netns unsegmented.
  - qdisc `Sent pkt` counts GSO segments, but a netem loss event drops the whole skb and counts 1 in `dropped`. So the counter under-reported loss.
  - **More importantly, QUIC's "random" loss was really correlated burst loss:** every datagram in a GSO batch was lost together. TCP saw true per-packet random loss.
  - Evidence: one qdisc showed 26 drops out of 5132 packets at a configured 1.005% per qdisc (about 51 expected). `ethtool -k v1` showed `tx-udp-segmentation: on`.
- **Fix.** `up.sh` now disables `tx-udp-segmentation` and fails loudly if any segmentation or GRO offload stays on (previously a silent `|| true`). Verified: `tx-udp-segmentation: off` on node and access veths.
- **Data status.** The QUIC runs of this smoke are INVALID; they are kept on disk and flagged. Had the loss check not existed, every QUIC arm would have faced a different loss process than TCP. This would have **biased H1 in an unknown direction**: fewer loss events, but burstier ones. That justifies the integrity check (review B4/N9).
