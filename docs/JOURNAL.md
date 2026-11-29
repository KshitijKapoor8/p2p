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

## 2026-11-27: netlab calibration (review B4)
- **Setup.** 3 nodes, rootless `session.sh`, kernel 6.18.65, iproute2 7.3.0. One-way UDP probe `netlab/probe.py` from n1 to n2. Each probe packet carries its seq and a CLOCK_MONOTONIC send time. The path crosses netem+tbf on m1/b1 (upload, 4 Mbps) and on m2/a2 (download, 20 Mbps), so 2 netem qdiscs. Probe: 1200 B UDP payload at 200 pps (≈ 2 Mbps, below the 4 Mbps bottleneck), seeded `shape.sh`, one isolated session per cell, cells run in parallel.
  - Calibration-only "quiet" mode: IPv6 disabled in all p2ps netns and static ARP between n1 and n2, so netem PRNG draws map onto probe packets. Even so, 0–3 unidentified non-probe frames per qdisc per run remained.
  - Receiver UDP `RcvbufErrors` delta was 0 in every cell, so no loss happened at the receiver socket. Reordering was 0 in every cell.
  - Wilson CIs assume independent losses. The batch-means CI (50 batches) is the honest one for GE.
- **Loss and delay matrix** (RTT 80 ms; configured one-way delay = 40 ms):

  | cell | cfg path loss | pkts | measured one-way loss | Wilson 95% | batch-means 95% | rel. err | mean burst | OWD min / p50 / p99 (ms) |
  |---|---|---|---|---|---|---|---|---|
  | random 0% | 0 | 50000 | 0.000% | [0.000, 0.008]% | – | – | – | 40.014 / 40.024 / 40.045 |
  | random 2% | 2% | 50000 | 2.028% | [1.908, 2.155]% | [1.923, 2.133]% | +1.4% | 1.012 | 40.014 / 40.025 / 40.045 |
  | random 5% | 5% | 50000 | 5.008% | [4.820, 5.203]% | [4.787, 5.229]% | +0.2% | 1.055 | 40.014 / 40.025 / 40.042 |
  | GE 2% | 2% | 50000 | 2.000% | [1.881, 2.126]% | [1.752, 2.248]% | +0.0% | 4.348 (230 bursts) | 40.014 / 40.024 / 40.041 |
  | GE 5% | 5% | 50000 | 5.006% | [4.818, 5.201]% | [4.556, 5.456]% | +0.1% | 3.942 (635 bursts) | 40.014 / 40.025 / 40.042 |

  GE 0% is the same qdisc configuration as random 0% (shape.sh emits no loss argument), so it was not run separately. Per-qdisc own netem loss (configured `p_link` = 1.0051% / 2.5321%):
  - random 2%: b1 1.008%, a2 1.030%.
  - random 5%: b1 2.520%, a2 2.552%.
  - GE 2%: b1 1.116%, a2 0.894%.
  - GE 5%: b1 2.434%, a2 2.636%.

  GE per-link spread is wider, as expected for correlated loss. The GE burst-length histogram tracks the geometric distribution with r = 25%: GE 5% gives P(1..4) = 0.255 / 0.181 / 0.146 / 0.110 against 0.250 / 0.188 / 0.141 / 0.105. A path-level mean slightly above 4 is expected, because bursts from the two qdiscs occasionally merge.
- **RTT check** (0% loss, 50000 pkts): at RTT 20 ms, OWD min/p50/p99 = 10.013 / 10.025 / 10.041 ms; at RTT 200 ms, 100.014 / 100.025 / 100.044 ms. OWD ≈ RTT/2 + 0.025 ms in all cells, so the implied min RTT is within 0.03 ms of the configured value (review asked for ±2 ms).
- **Verdict on review B4 (a), (b).** All loss cells are within ±3.5% relative of the configured p (±10% asked). The GE mean burst is 3.9–4.3, against a target of 4. The `shape.sh` loss formula `p_link = 1−sqrt(1−p)` and the GE parameterisation are **confirmed**. No shape.sh change is needed.
- **Seed determinism** (20000 pkts per run):
  - Same seed (7) twice gives identical per-qdisc drop counts: random 2% b1 216 / a2 191 in both runs; GE 5% b1 521 / a2 514 in both runs. Same total loss (407 and 1035 lost).
  - The lost-index sets are **not identical**: Jaccard 0.32 (random) and 0.44 (GE). The patterns are the same up to a 1–3 packet index offset per qdisc. Example: the first lost seqs are 82, 160, 333, 409 in one run and 81, 159, 333, 408 in the other. One stream is shifted by 1 because the 1–3 non-probe frames consumed PRNG draws at different positions.
  - A different seed (8) overlaps only at chance level: 9 common losses out of about 410, against ≈ 8 expected for independent patterns.
  - **Conclusion.** The seed fixes the per-qdisc PRNG draw sequence exactly. The mapping from draws to packets shifts with any foreign traffic. This reinforces the THREATS #5 caveat: pairing gives the same loss *process realisation*, not the same lost packets.
- **tbf accounting** (review B4 (c)). Drove 1200 B at 800 pps (7.7 Mbps) into the 4 Mbps upload, 20000 pkts. Real counters:
  - 0% netem loss: b1 netem `Sent 10157 pkt (dropped 9844)`, tbf `Sent 10157 pkt (dropped 9844)`. The probe measured 9844 / 20000 lost (49.22%).
  - 5% path loss: b1 netem `Sent 10157 pkt (dropped 9844)`, tbf `dropped 9339`, so own netem drops = 505. a2 netem `Sent 9846 pkt (dropped 313)`, no tbf drops.
  - **Kernel fact 1.** tbf child drops ARE counted in the parent netem `dropped`. The assumption in `LossCheck` was right.
  - **Kernel fact 2.** netem `Sent pkt` EXCLUDES packets later dropped by the child tbf, because netem counts at dequeue from the child. Offered to netem = `Sent + dropped` = 20001 (20000 probe packets + 1 non-probe frame).
  - **Bug in `LossCheck::compute` (fixed).** The denominator was `Sent + (dropped − tbf)`, which omits tbf drops. In the 5% overflow cell this reported link loss 505 / 10662 = **4.74%**, against configured 2.53% and true 505 / 20001 = 2.525%. Any run with heavy tbf drops would have overstated its netem loss and could have been spuriously flagged INVALID.
  - Fix: offered = Σ(`Sent` + `dropped`), loss = Σ(`dropped` − tbf `dropped`) / offered. Unit test `real_kernel_tbf_drops_are_in_parent_netem_dropped` uses the pasted real tc output. Runs analysed with the old binary are not re-labelled automatically; re-derive their loss from the raw tc text stored in each manifest.
- **GSO counter semantics** (confirming the smoke-run diagnosis above). In a calibration session with `tx-udp-segmentation` re-enabled on v1 only, I sent 1000 `UDP_SEGMENT` sends of 12000 B (10 × 1200 B segments) at 20% per-qdisc netem loss.
  - v1 tx = a1 rx = 1000 skbs.
  - b1 netem: `Sent 10122300 bytes 8150 pkt (dropped 186)`.
  - Reconciliation: (1001 − 186) skbs × 10 = 8150 segments (plus 1 non-probe frame offered). So **`Sent pkt` counts GSO segments while `dropped` counts skbs, and netem drops a whole GSO skb as one unit.**
  - b1's xmit segments the skb, so a2 then saw segments: 1664 / 8152 dropped (20.4%).
  - At 0% loss the counters were `Sent 10001 pkt`, with 10000 datagrams received.
  - Caveat: a first, non-quiet attempt at the same test (IPv6 and dynamic ARP left on, 3 pings) did not reconcile: `Sent 7508 pkt (dropped 172)`, about 78 skbs short. It is unexplained and was not chased, because the quiet rerun reconciled exactly and up.sh now forbids UDP GSO on the path.
- **Finding, not fixed: the tbf queue bound is larger than "latency 100ms" suggests.** In the overflow cells, OWD p50 was 203.3 ms against a 40 ms base, so the standing queue at the 4 Mbps tbf was ≈ 163 ms.
  - iproute2 sets the tbf `limit = rate·latency + burst`, which is 50000 + 32768 B = 82768 B. At 4 Mbps that is 165.5 ms of queue. The worst-case queue is therefore `latency + burst/rate`: ≈ 165 ms at 4 Mbps, ≈ 133 ms at 8 Mbps and ≈ 113 ms at 20 Mbps, not ≤ 100 ms as THREATS #17 and the B5 fix state.
  - Proposed fix: pass an explicit byte `limit` (e.g. `limit $((rate_bps/8 * 100/1000))`, i.e. 100 ms at line rate, with burst kept separate), or set `latency` to (100 ms − burst/rate). Then update THREATS #17.
  - **Left unchanged**, because shape.sh is invoked per run by the harness while a smoke sweep is in progress. Changing it now would mix two queue sizes in one sweep. This needs an architect / methodology decision.
- **verify.sh rewritten** (review B4 (d)). It runs the one-way probe for random 0/2/5% at 80 ms, 5000 pkts each, prints a PASS/FAIL table, and writes per-cell JSON to `results/netlab-verify/`. PASS criteria: loss within ±30% relative (< 0.1% when p = 0), p50 OWD within ±10% of RTT/2, receiver RcvbufErrors = 0. The exit status is non-zero on any FAIL.
  - First run: 0.000% / 1.860% / 4.780% measured, OWD p50 40.022–40.023 ms, ALL PASS.
  - Not done: harness manifests do not yet embed the verify JSON. That needs a harness change outside the LossCheck scope.

## 2026-11-27 (post-reboot): Netlab smoke rerun; the operating point sits on a throughput cliff
- **Rerun** `results/rerun1/smoke-netlab-arms` (binary ec452da, after the UDP-GSO fix). All 2% cells measure 2.05–2.10% path loss with the corrected LossCheck formula. Node CPU is about 0.1 s per node per run.
- **2% / 80 ms, one seed (n=1, exploratory only):**

  | arm | on-time | e2e p50 / p99 | stall ratio | control p95 |
  |---|---|---|---|---|
  | QUIC-multi | 97.8% | 3.9 / 8.0 s | 3.7% | 103 ms |
  | QUIC-single | 100% | 3.6 / 5.5 s | 2.3% | 898 ms |
  | QUIC-multi-RR | 42.4% | 6.9 / 14.3 s | 29.4% | 184 ms |
  | TCP | 49.3% | 5.5 / 11.7 s | 22.1% | 2129 ms |

  - TCP had 61 request timeouts and 44 duplicate chunks, against 2 and 2 for QUIC-single. Even at hop 0 (direct from the source), TCP's p50 arrival latency was 2.9 s against 1.75 s.
  - At 0% loss every arm was at 100% on-time. Control-path p95 was still about 2× higher on single-bytestream arms (≈ 270 ms against ≈ 145 ms), because control messages wait behind chunk writes (THREATS #19).
- **Stack calibration** (`netlab/bulk.sh`, a new `p2ps-harness bulk` mode): single-connection bulk goodput n1 → n2, 80 ms, no rate cap.
  - At 0% loss: TCP 93.6 vs QUIC-single 92.7 Mbps.
  - At 2% loss over 5 paired seeds: **TCP 1.16 / 1.16 / 1.06 / 1.32 / 1.28 Mbps (mean 1.20)** against **QUIC 1.36 / 1.28 / 1.20 / 1.44 / 1.36 (mean 1.33)**. QUIC is ahead in 5 of 5 seeds, by about +11%.
  - The Mathis estimate is about 1.25 Mbps. In one TCP run the receiver saw a > 2 s silence and stopped at 23.7 s, which looks like RTO backoff.
- **Interpretation (hypothesis, not yet a result).** The stream bitrate (1.2 Mbps) sits between the two stacks' loss-limited per-connection throughput. A source→peer connection must carry close to the full bitrate, so at 2% / 80 ms TCP crosses a throughput cliff (timeouts, then re-requests, then more load) and quinn just clears it.
  - The large TCP vs QUIC-single gap is therefore most likely a **congestion-control implementation and capacity effect, not HoL**. This is exactly the Kakhki et al. pitfall.
  - The within-stack contrast (QUIC-multi vs QUIC-single) is unaffected and remains the clean HoL test. Here it is −2 pp, not positive.
  - The RR result (42%) shows that equal-priority stream interleaving is harmful: every in-flight chunk is late.
- **Also changed:** tbf now uses an explicit byte limit of 100 ms at line rate. Previously `latency 100ms` allowed up to about 165 ms, as the calibration found.
- **Decision needed from the PI** before the mini-sweep: how to handle the throughput regime (normalised load ρ = bitrate / per-connection capacity).

## 2026-11-27: Decision on the load regime for the mini-sweep
- **Decision:** add a **bitrate axis {1.2, 0.6} Mbps** to the mini-sweep, plus **per-cell stack calibration**: single-connection bulk goodput of TCP vs QUIC-single at each loss × seed, 30 s, no rate cap (`netlab/calib-sweep.sh` → `results/mini-calib/calib.jsonl`).
- **How results will be read:** against normalised load ρ = bitrate / per-connection capacity of each stack. The HoL claim (H1/H3) rests on the within-stack contrasts (multi − single, rr − single). TCP − QUIC-single is reported as a stack/capacity effect.
- *Alternatives considered:* lowering the bitrate only (5% loss would still cross the cliff); keeping 1.2 Mbps (TCP vs QUIC would be dominated by the CC cliff).
- **Cost:** 4 arms × 2 bitrates × 3 losses × 5 seeds = 120 runs × ~131 s ≈ 4.4 h, plus about 15 min of calibration.
- The PI asked to keep going without stopping for a choice; this was the recommended option.

## 2026-11-27: Online rendezvous and QUIC hole punching (M10 tooling, H4)
- **What.** `p2ps-rendezvous` gained `signal` (JSON-lines over plain TCP), `server` (registration, reflection, punch coordination), `punch` (acceptor + coordinated dial + tie-break) and `client` (one full attempt). `p2ps-harness punch --role {rendezvous,peer,gen-tls}` runs the standalone experiment. All of it is generic over `Transport`; the arm is chosen only in the harness. No frozen interface changed (`Transport`/`Conn`, `PunchPlan`, wire protocol, `Event::Punch` are used as-is).
- **Signalling is out-of-band and identical for both arms.** Plain TCP JSON lines, never on the measured data path. *Alternative:* carry signalling over the data transport, which would make it differ per arm.
- **Reflexive address comes from the data transport itself.** The peer dials the rendezvous's data listener from the same endpoint it later punches from and sends HELLO (`listen_port` = its local port); the rendezvous's `accept()` address is the reflexive address, matched to the JSON `Register{peer_id, data_port}` by (peer_id, port). So the NAT mapping observed is exactly the data path's. *Alternative:* a separate STUN-like UDP socket, which would observe a different mapping under EDM NATs. Works for TCP too (loopback test), because tcp.rs dials from the listening port.
- **`attempt` field added to Register/Observed/Connect/PunchAt/Result** (not in the original message sketch). *Why:* one long-lived signalling connection runs many attempts, each from a fresh port; without it a Connect could be paired with the target's previous-attempt registration (stale address, spurious fail), and a late PunchAt could be taken for the next attempt. Result also carries `elapsed_ns`. An `Error{msg}` message reports unservable requests (target never registered within `wait_ms`).
- **Punch instant** = now + max(3 x max(RTT_a, RTT_b), 20 ms), one absolute CLOCK_MONOTONIC instant for both (shared clock across netns). RTT proxy = the rendezvous's accept-side handshake time of the reflection connection (≈ 1 RTT for both arms).
- **Tie-break.** Both peers dial each other at `at_ns` while their acceptors run, so both may get a dialed and an accepted connection (on loopback this happens most of the time). Both keep the one dialed by the lower peer id and close the other. If the preferred one is not up by `at_ns + timeout_ms` (or our own dial failed) the other one is kept. Known edge: if the preferred connection completes within a few ms of the deadline, the sides can disagree; it was not observed and is left documented rather than adding a confirmation round.
- **`elapsed_ns`** = `at_ns` .. first usable connection (dialed or accepted, whichever came first), not the kept one, matching the M10 definition "a direct connection established within 5 s". On failure it is `at_ns` .. give-up (≥ timeout).
- **Failure.** After `timeout_ms` (default 5000, M10) result = `fail`, method = `relay-needed`; relay itself is M100. TCP simultaneous open is M100: the harness punch mode refuses `--transport tcp` (the library code is transport-generic so it slots in).
- **Fresh mapping per attempt.** Each attempt binds a new endpoint on port 0, so every attempt gets a new NAT mapping.
- **Not yet done.** No test under netns/NAT here (a separate worktree is building NAT emulation); loopback tests only. `p2ps-rendezvous` now depends on `p2ps-transport` (trait use) and `p2ps-metrics`; DESIGN §3's dependency column still lists only proto and metrics, for the architect to update.
## 2026-11-27: NAT emulation in netlab for H4 / M75 (verified, ALL PASS)
- **What.** Added an opt-in NAT mode to `netlab/up.sh`: `P2PS_NAT="<i>:<type> ..."`, with type one of `eim | edm | eim-adf | eim-eif`.
  - A NATed node gets a gateway netns `p2ps-g<i>` between `p2ps-n<i>` (now 192.168.i.2/24) and `p2ps-m<i>`. The gateway's public side keeps 10.0.0.(10+i), so the access netns and `shape.sh` are untouched.
  - Node 0 gets a second address 10.0.1.10 for the reflector.
  - New files: `netlab/natprobe.py` (reflector, UDP/TCP classification client, punch client) and `netlab/natverify.sh`. Topology details are in DESIGN §9.
- **Why.** H4 and M10 need NAT classes whose behaviour is measured, not assumed (rule: never trust a NAT label).
- **Flat mode unchanged.** With `P2PS_NAT` unset or empty, a normalised dump of the 4-node state is byte-identical to the one from the previous `up.sh`. The dump covered links, addresses, routes, sysctls, nft rulesets, offloads and qdiscs.
- **Design decisions** (alternatives considered):
  - **EIF.** I used a dynamic nft set of ports the node has sent from (120 s, refreshed by outbound packets) that gates a prerouting `dnat`. The rejected alternative was a blanket 1:1 dnat (a "DMZ host"). That accepts inbound traffic on ports never used outbound, which is more permissive than a full cone and would inflate punch success.
    - An ad-hoc check confirmed the gating: n7 → n3:41000 with no prior outbound from that port was dropped. After n3 sent from 41001 to n0, an n7 → n3:41001 packet was received.
  - **eim-adf (restricted cone).** Added because it is cheap with the same set mechanism (key: remote IP . source port). The ad-hoc check was correct: an uncontacted IP was dropped, while the contacted IP from a different port was received.
  - **Silent drop of unsolicited inbound** (input chain on the public interface).
    - Without it, the gateway's own stack answers an early punch packet with ICMP or RST and confirms a conntrack entry. Its tuple collides with the node's later outbound mapping to the same peer, so Linux NAT remaps the source port and EIM breaks exactly when punching.
    - The drop happens before conntrack confirmation, so no entry survives. It also matches RFC 5382 REQ-4 for TCP simultaneous open.
  - **Probe test order.** Filtering is tested first, from the same socket, before ip2 or port P+1 has ever been contacted. In RFC 5780's order (mapping first), the mapping test to (ip2, P+1) creates the very conntrack or set state that would admit the later "change IP and port" reply, so APDF and ADF would be misread as EIF.
- **Result** (`P2PS_NAT="1:eim 2:edm 3:eim-eif 4:eim 5:edm 6:eim-adf" netlab/session.sh 9 netlab/natverify.sh`; nodes 7 and 8 flat; worktree HEAD 87ad37e plus these changes; JSON in `results/netlab-natverify/natverify-20261128T021715Z.json`):

  | node | label | UDP mapping exp / meas | UDP filtering exp / meas | port preserved | TCP mapping exp / meas | verdict |
  |---|---|---|---|---|---|---|
  | 1 | eim | EIM / EIM | APDF / APDF | yes | EIM / EIM | PASS |
  | 2 | edm | APDM / APDM | APDF / APDF | no | APDM / APDM | PASS |
  | 3 | eim-eif | EIM / EIM | EIF / EIF | yes | EIM / EIM | PASS |
  | 4 | eim | EIM / EIM | APDF / APDF | yes | EIM / EIM | PASS |
  | 5 | edm | APDM / APDM | APDF / APDF | no | APDM / APDM | PASS |
  | 6 | eim-adf | EIM / EIM | ADF / ADF | yes | EIM / EIM | PASS |

  - **Reachability (17 ping checks, all PASS).** Flat ↔ n0, flat ↔ flat and NATed → n0 all work. n0 → NATed public address (unsolicited) fails, as expected.
  - **UDP hole punch.** Each side uses one socket, learns the peer's reflexive address from the reflector, and sends every 50 ms. Peer-reflexive addresses are learned the way ICE does. Success means two-way within 5 s. All 15 pairs matched the expectation:
    - Any EIM ↔ EIM pair succeeded (eim / eim-adf / eim-eif in all combinations).
    - EDM ↔ eim-eif and EDM ↔ eim-adf succeeded: the EIM side admits the EDM side's fresh port, because its filter is not port-dependent.
    - EDM ↔ eim (APDF) failed, in 4 of 4 pairs.
    - EDM ↔ EDM failed (1 of 1 pair).
    - Times to success were 0.1–151 ms unshaped. These reflect the 50 ms send cadence and the start skew between the two clients, **not** a latency measurement.
  - **Shaping on a NATed node** (`shape.sh 80 2 random 4 20 8 4242`; one-way UDP n1 → n0, 5000 pkts; same PASS rules as verify.sh):

    | check | configured | measured | verdict |
    |---|---|---|---|
    | loss | 2.000% | 1.780%, Wilson 95% [1.449, 2.185]% | PASS |
    | OWD p50 / p99 | 40 ms | 40.030 / 40.043 ms | PASS |
    | ping RTT min / avg | 80 ms | 80.03 / 80.043 ms | PASS |
    | receiver RcvbufErrors | 0 | 0 | PASS |

  - The 4-node config `P2PS_NAT="1:eim 2:edm 3:eim-eif"` (the documented invocation) also gave ALL PASS, run 3 times. In the two runs whose output was kept, loss was 1.820% both times (same seed, same topology). That is consistent with the seed-determinism finding above.
  - One of the 3 runs started with the previous run's 80 ms / 2% shaping still in place. It still passed, but natverify.sh now clears all access qdiscs before starting, so NAT classification always runs unshaped.
- **TCP simultaneous open (ad-hoc, informational, for M100).** Both sides bind port 42000 and connect to the other's public address and 42000, retrying for 5 s.
  - n1 (eim) ↔ n4 (eim): OK.
  - n1 (eim) ↔ n3 (eim-eif): OK.
  - n1 (eim) ↔ n2 (edm) and n2 ↔ n5 (edm ↔ edm): FAIL (timeouts). This is expected: EDM's port is random, so the guessed port is wrong.
  - This is not yet in natverify.sh. M100 should add it with the real reflexive-address exchange.
- **Not emulated, or limitations:**
  - Address-dependent mapping (ADM) is rare in practice and no NAT type here produces it. The classifier can report it.
  - Hairpinning is not tested or configured.
  - There is one inside host per NAT, so there are no port-collision remaps. A real multi-host EIM NAT can lose port preservation under collisions.
  - Mapping lifetime follows conntrack defaults (UDP 30 s unreplied / 120 s stream) and the 120 s set timeout. It was not measured.
  - TCP filtering behaviour was not probed (only TCP mapping).
  - IPv6 is not NATed.
  - The punch success criterion here is the probe's, not M10's QUIC/TCP connection-established criterion.
- **Harness integration is still to do (M75).** In NAT mode a NATed node's own address is 192.168.i.2, not the 10.0.0.(10+i) that `config.rs` assumes. Its dialable address is the reflexive one learned via the rendezvous.

## 2026-11-27 (late): Stopping point
- **Merged:** online rendezvous and QUIC punching (loopback-tested). Also NAT emulation, which verified PASS for all labels, with a manual UDP punch matrix matching expectations (EIM-family pairs succeed; edm↔eim(APDF) and edm↔edm fail).
- **The mini-sweep keeps running unattended** after this session stops. Pre-sweep `verify.sh` was ALL PASS (0 / 1.86 / 4.76% measured for 0 / 2 / 5%; one-way delay 40.02 ms).
- `netlab/punch-matrix.sh` is committed **untested**. Its release build was interrupted, and it must use a separate `CARGO_TARGET_DIR` so the sweep's binary is not replaced mid-run.
- No results from the mini-sweep have been analysed yet.

## 2026-11-27 (resumed): H4 UDP punch matrix (QUIC)
- **Setup.** `results/h4-punch`, binary from `target-punch` (HEAD 18b7a11). NATs `1:eim 2:eim 3:edm 4:edm 5:eim-eif 6:eim-adf`. Rendezvous on public node 0. 80 ms RTT, 0% loss. 20 attempts per pair, each from a fresh port (fresh mapping). Initiator view. Analysis: `analysis/punch.py`.

  | initiator / target | ok / n | success [Wilson 95%] | median time to connection |
  |---|---|---|---|
  | eim / eim | 20/20 | 1.00 [0.84, 1.00] | 81.5 ms |
  | eim / eim-adf | 20/20 | 1.00 [0.84, 1.00] | 81.5 ms |
  | eim / eim-eif | 20/20 | 1.00 [0.84, 1.00] | 81.6 ms |
  | eim-adf / edm | 20/20 | 1.00 [0.84, 1.00] | 121.7 ms |
  | eim-eif / edm | 20/20 | 1.00 [0.84, 1.00] | 121.6 ms |
  | eim / edm | 0/20 | 0.00 [0.00, 0.16] | – (5 s timeout → relay-needed) |
  | edm / edm | 0/20 | 0.00 [0.00, 0.16] | – |

- **Reading.** Outcomes are deterministic per NAT class and match RFC 4787 theory and the manual probe matrix. The symmetric↔symmetric part of H4 holds for UDP.
  - Pairs involving EDM succeed only when the other side filters by address or not at all (ADF/EIF). That costs about 0.5 RTT extra, because the first Initial toward the EDM side's predicted port is lost and the retransmission or reverse path completes.
  - An EIM-APDF target behind an EDM peer fails: the EDM side's new external port never matches what the APDF filter allows.
- **Limits.** 0% loss only, and a single host. Mapping lifetimes are not exercised. The TCP half of H4 (simultaneous open) is in progress.

## 2026-11-27 (resumed): A dev build invalidated one sweep run (the integrity check worked)
- **What happened.** `results/mini/tcp_br600k_loss0_rtt80_random_s1` peaked at 100% host CPU and was flagged INVALID by the harness. The cause was my concurrent `nice -n 19 cargo build -j 2` of the punch binary: nice does not limit rustc's internal threads.
- **Policy.** While a sweep runs, any other work is pinned to 2 cores (`taskset -c 14,15`). The run stays on disk, flagged. It will be re-run into a separate output root after the sweep and paired by seed. Nothing is deleted.
- **Added:** the client–server baseline as `topology = "star"` (every peer's only neighbor is the source; same transport, same peer code; cell id gains `_star`), and M6 source upload bytes in the analysis (`src_upload_MB`).
## 2026-11-27: TCP simultaneous-open hole punching (M100)
- **What.** `TcpTransport::connect_punch(remote, plan, tls_client)` waits until `at_ns`, then connects from the listening port P (SO_REUSEADDR + SO_REUSEPORT, same as the listener) to the peer's reflexive address. `connect(remote, Some(plan))` = `connect_punch(.., tls_client = true)`. `p2ps-harness punch --transport tcp` is enabled. No frozen interface changed (`Transport`/`Conn`, `PunchPlan`, proto and `Event` unchanged).
- **Retry policy.** On ECONNREFUSED / ECONNRESET / ETIMEDOUT / EHOSTUNREACH / ENETUNREACH a fresh socket on the same port P is used after 200 ms (`PUNCH_RETRY`), until `at_ns + timeout_ms`. The TLS handshake is bounded by the same deadline. A silently dropped SYN (our NATs drop unsolicited inbound, RFC 5382 REQ-4) does not error: the socket stays in SYN_SENT, and the peer's SYN, which arrives later through our own mapping, turns it into a simultaneous open, so no retry is needed. EADDRNOTAVAIL/EADDRINUSE are not retried. They mean the 4-tuple is already taken because the peer's SYN reached our listener first, so the connection arrives via `accept`.
- **TLS role rule: lower peer id = TLS client**, independent of who called connect. With a simultaneous open both sides "dialed" the one connection, so "dialer = client" is undefined.
  - The role is passed in by `p2ps-rendezvous` through a small helper trait `punch::PunchTransport` (`punch_connect(remote, plan, tls_client)`), implemented there for `TcpTransport` (`connect_punch`) and `QuicTransport` (plain `connect`: every QUIC dial is its own connection with its own roles).
  - The role also has to hold when the peer's SYN lands on our listener. `connect_punch` therefore records (remote → role) until the deadline, and `accept()` plays TLS client for an inbound connection from a registered punch target. With no registration, `accept()` waits for the first inbound byte (the ClientHello, via `peek`) and plays server, or for a registration that arrives first (we are late and the peer, as TLS server, waits for us).
  - *Effect on the H1–H3 TCP arm:* non-punch inbound connections behave as before (server on the ClientHello), apart from one extra `peek`. There are no extra bytes and no extra RTT.
  - *Alternatives rejected:* a pre-TLS role byte (it would change the TCP arm's wire bytes for every connection); inferring simultaneous open from socket state (no reliable API).
- **Tie-break generalised, with a HELLO confirmation (changes the QUIC punch too).** QUIC can give two connections per pair. TCP has exactly one 4-tuple, which both sides may see as "dialed", or which one side accepted. The old rule (prefer dialed/accepted by id) would make the higher id wait the full 5 s for an "accepted" connection that never comes in the simultaneous-open case.
  - New rule: keep the connection dialed by the lower id L. L sends its HELLO only on the connection it keeps: its dialed one, or the accepted one only if its own dial failed. The higher id H keeps the first connection on which L's HELLO arrives (accepted, or its own dialed one). The side that did not dial the kept connection replies with a HELLO.
  - Every kept connection therefore carries exactly one HELLO in each direction, all consumed by `punch`, so the application gets a clean connection. L reports success only once H's HELLO arrived on it, which removes most of the old "sides disagree near the deadline" edge.
  - `elapsed_ns` keeps its M10 definition (at_ns .. first usable connection on this side).
  - `AttemptReport` gains `remote_seen`, the remote address of the kept connection.
- **Dependency note for the architect.** `p2ps-rendezvous` now names `QuicTransport`/`TcpTransport` (for the two `PunchTransport` impls), not only the trait. DESIGN §3 says "transport (trait only)". There is no `match` on the transport kind.
- **Loopback finding.** In the "both at the same `at_ns`" test, the SYNs never actually crossed on loopback in 7+ runs. The first connect() reaches the other side's listener synchronously, and the other side's connect gets EADDRNOTAVAIL. So the loopback tests exercise the listener + role-registry path. Genuine SYN crossing needs path delay; it is observed under netlab below. The 300 ms-late tests cover both orders (late lower id: it plays TLS client on an accepted socket and falls back to accepted).
- **NAT matrix smoke** (`P2PS_NAT="1:eim 2:eim 3:edm 4:edm 5:eim-eif 6:eim-adf" netlab/session.sh 7 netlab/punch-matrix.sh <worktree bin> results/h4-punch-tcp-test 5 tcp quic-multi`; 80 ms RTT, 0% loss, worktree HEAD d6c9a98; raw output in that worktree's `results/h4-punch-tcp-test/`). Initiator-view success, 5 attempts each (a smoke test, not H4 data: H4 needs ≥ 20 attempts):

  | pair (initiator/target) | tcp | quic-multi | how (TCP) |
  |---|---|---|---|
  | eim / eim (n1,n2) | 5/5 | 5/5 | true simultaneous open: both sides `kept=dialed`, no duplicate |
  | eim / eim-eif (n1,n5) | 5/5 | 5/5 | same |
  | eim / eim-adf (n1,n6) | 5/5 | 5/5 | same |
  | eim / edm (n1,n3) | 0/5 | 0/5 | no connection by deadline (no RST/ICMP, "last error: none") |
  | edm / edm (n3,n4) | 0/5 | 0/5 | same |
  | eim-eif / edm (n5,n3) | 5/5 | 5/5 | edm side (id 3, lower) dials; eif side accepts from a **new** EDM port |
  | eim-adf / edm (n6,n3) | 5/5 | 5/5 | same as eif |

  - Both sides agreed in every attempt (each side's ok count matched).
  - **Mapping check.** For EIM sides, `remote_seen == remote_reflexive` in 100% of successful attempts on both sides, so the reflection connection's teardown did not change the external port. For the EDM side seen from an eim-eif/eim-adf peer, `remote_seen != remote_reflexive` in 5/5. This is expected: APDM gives the punch a fresh port. The punch succeeds only because ADF/EIF filtering admits it, and the reverse dial to the stale reflexive port goes nowhere. This matches the UDP punch result in natverify.
  - The expectations (eim↔eim and eim↔eim-eif succeed; eim↔edm and edm↔edm fail) hold. The edm↔{eif, adf} successes are what natverify predicted for UDP.
  - QUIC under the new tie-break: unchanged picture. EIM pairs: both sides got a dialed and an accepted connection and closed the duplicate (5/5).
  - **Surprising vs H4's prediction.** TCP simultaneous open succeeded exactly as often as QUIC in every pair here. On this testbed's NATs (Linux conntrack, which handles simultaneous open, and silent drop of unsolicited inbound) TCP is not disadvantaged. H4 is unchanged: this is n=5 per cell, and the real sweep decides. Real-world NATs that RST unsolicited SYNs would differ; that belongs in THREATS.
  - Elapsed (median, ms; not a latency result): TCP 161 on the TLS-client side and 201 on the TLS-server side (≈ 1 RTT SYN crossing + 1 RTT TLS, + 0.5 RTT for the server's view); QUIC ≈ 82. Elapsed depends on role, so M10 should report it per side, or as the max of the two.

## 2026-11-27 (resumed): Merged TCP simultaneous-open punching; notes for the architect and methodology
- **Merged** a392ca4, d6c9a98 and 995c975 (cherry-picked). In a 5-attempt smoke, the TCP and QUIC punch matrices are identical per NAT pair. The H4 TCP matrix at 20 attempts is still to run.
- **The TCP arm for H1–H3 changed in code path:** an inbound connection now `peek`s its first byte to choose a TLS role. This adds no bytes and no RTT. **The running mini-sweep binary (87ad37e) predates this change.** Before any further TCP data is pooled with the mini-sweep, a paired 0% / 2% smoke against the old binary must show no difference in TCP handshake time or on-time ratio.
- **DESIGN §3:** `p2ps-rendezvous` now names `QuicTransport` and `TcpTransport` directly, for the `PunchTransport` helper impls. There is no match on transport kind, so this is accepted; DESIGN has been updated.
- **M10 reporting:** TCP punch time depends on role (TLS client about 161 ms, server about 201 ms; QUIC about 82 ms). Report max(side A, side B) per attempt.
- **THREATS:** the NATs here silently drop unsolicited SYNs. NATs that send RST or ICMP would hurt TCP simultaneous open more than UDP punching.

## 2026-11-27 (resumed): H4 punch matrix, TCP vs QUIC (0% loss)
- **Setup.** `results/h4-punch-v2`, build 9c1bbd7 (target-punch), NATs as before, 80 ms RTT, 0% loss, 20 attempts per pair per transport.
- **Results.** Success is **identical for TCP and QUIC in every pair**:
  - eim/eim, eim/eim-adf, eim/eim-eif, eim-adf/edm and eim-eif/edm: 20/20 for both, Wilson [0.84, 1].
  - eim/edm and edm/edm: 0/20 for both, Wilson [0, 0.16].
  - Side agreement: 0 disagreements in 140 attempt pairs per transport.
  - Time to connection, the slower side's median: TCP **201.7 ms** (≈ 2.5 RTT: SYN crossing, then the TLS 1.3 handshake) against QUIC **82.4 ms** (≈ 1 RTT).
- **H4 status (exploratory, this testbed):** "symmetric↔symmetric fails and falls back to relay for both transports" is supported. **"TCP simultaneous-open succeeds less often than UDP punching" is not supported** with silent-drop NATs at 0% loss, which is consistent with Trautwein et al. (RELATED_WORK §5). The hypothesis text is unchanged (frozen); the verdict goes in RESULTS.
- **Next:** the same matrix at 5% loss (`PUNCH_LOSS=5`). TCP's 1 s initial SYN retransmission timer could make it miss the 5 s deadline more often than QUIC with its 3×PTO.

## 2026-11-27 (resumed): H4 at 5% loss. A QUIC punch failure that was our bug, not QUIC's
- **First run** (`results/h4-punch-loss5`, 9c1bbd7). TCP 60/60 on EIM-family pairs. QUIC **56/60**: eim/eim-eif 17/20, eim/eim-adf 19/20.
  - Every QUIC failure showed the higher-id side succeeding (it kept the lower side's dialed connection and closed its own dialed duplicate). The lower side's dialed connection, the same connection, was then reported "connection lost".
  - **Diagnosis:** closing the duplicate immediately, while both QUIC connections share one 4-tuple and handshakes are slowed by loss, killed the kept connection on one side. The exact quinn mechanism was not isolated.
- **Fix** (punch.rs): tie-break losers are now closed after `LOSER_GRACE` = 2 s, never immediately.
- **Rerun** (`results/h4-punch-loss5-fix`): QUIC **60/60** on EIM-family pairs. eim/edm and edm/edm remain 0/20. **This confirms the failures were an implementation artifact; reporting them as a QUIC property would have been wrong.** The first run is kept on disk and labelled pre-fix. The TCP numbers from that run are unaffected (TCP has a single connection, so no duplicate).
- **Time to connection, max over both sides, successful attempts on the 5 punchable pairs (n=100 each):**

  | | p50 | p90 | p99 |
  |---|---|---|---|
  | TCP, 0% loss | 202 ms | 202 ms | 242 ms |
  | QUIC, 0% loss | 82 ms | 122 ms | 123 ms |
  | TCP, 5% loss | 202 ms | 1163 ms | 2241 ms |
  | QUIC, 5% loss | 122 ms | 734 ms | 2203 ms |

- **H4 reading so far (exploratory):** success rates are identical for TCP and UDP per NAT class at 0% and 5% loss. Loss inflates the time tail of both; TCP's 1 s SYN retransmission timer gives it a fatter p90. "TCP simultaneous-open succeeds less often" is **not supported** on silent-drop emulated NATs within a 5 s deadline. With a shorter deadline (< 1.2 s), TCP would fail more often. Deadline sensitivity can be computed from these same data.

## 2026-11-27 (resumed): Relay fallback (M100) and the NAT matrix with relay
- **What.** New `p2ps-rendezvous::relay`. The relay runs inside the rendezvous process (public node 0), one session per (pair, attempt), each on its own fresh port. Neither relay terminates QUIC or TLS. No frozen interface changed: `Transport`/`Conn`, `PunchPlan`, the proto wire format and `Event` are unchanged. New signalling messages are `Relay{target_id, attempt}` and `RelayAt{peer_id, relay, token, at_ns, timeout_ms, attempt}`. `TcpTransport` gains an inherent `connect_relay`. `PunchTransport` gains `const RELAY` (Udp/Tcp) and `relay_connect`, so the rendezvous picks the relay type from the type, with no kind match.
- **UDP relay (QUIC arms), TURN-like, no auth.** quinn owns the peers' data sockets, so there is no registration datagram.
  - The first datagram from an address pins side 1. The first from a different address pins side 2. After that, only those two are forwarded, verbatim, from the session socket. Datagrams from any third address are dropped.
  - Side 1's datagrams that arrive before side 2 pins are buffered (≤ 64) and flushed when it pins. The alternative, dropping them, would cost a quinn Initial PTO (about 1 s) whenever one side is early.
  - Both peers `connect()` to the relay address at `at_ns`. Each dial is an end-to-end QUIC handshake with the other peer, and its first Initial pins that peer's relay-facing address and opens its NAT mapping toward the relay. The relay forwards everything, so each side also gets the other's dial as an inbound connection from the relay address. That gives two connections on one path, exactly the EIM/EIM punch situation.
  - Those two connections are resolved by the **unchanged punch tie-break** (`punch_relayed` = `punch` with a different dial): keep the lower id's dial, confirm with HELLO each way, and close the loser after `LOSER_GRACE`.
  - Inbound connections in the relay phase are admitted only from the relay address. This stops a late direct connection from the failed punch being kept.
  - A session ends after 15 s without datagrams. That is above quinn's 5 s keep-alive and below its 30 s idle timeout.
- **TCP relay.** The relay accepts on the session port and reads a 16-byte token from each leg (relay framing: counted as `framing_bytes`, never as relayed or app bytes, and not in `ConnStats`). It pairs the first two legs with the right token and splices both directions with its own counted copy loop. `copy_bidirectional` was not used because it loses its counts on an error/RST.
  - Peers dial from their data port (SO_REUSEPORT), write the token, then run TLS end-to-end. The role rule is the one from TCP punching: lower id = TLS client.
  - Relay sockets use the same 4 MiB buffers as the data path, and NODELAY.
- **Trigger.** When a punch fails, **both** sides send `Relay`, not only the initiator. The rendezvous opens one session per (pair, attempt) and ignores the duplicate. Neither side waits on the other's request, and if only one side failed (the documented tie-break edge), the other side ignores the RelayAt as stale. The relay instant uses the punch rule: now + max(3 × RTT, 20 ms). The relay connect timeout is 5 s, the same as the punch.
- **Reporting.**
  - The peer attempt JSON keeps `ok` = punch success, so the M10 punch rate and `analysis/punch.py` are unchanged. New fields: `relay_ok`, `relay_elapsed_ns` (punch give-up instant `at_ns + timeout` → first usable relayed connection), `relay_connect_ns` (relay `at_ns` → usable), `relay`, `relay_kept`, `relay_error`. `method` is now punched | relay-needed | relayed | relay-failed.
  - Peers now emit `conn_up{method: punched|relayed}`, plus a `bytes` event with `relayed` for relayed links in the punch harness.
  - The rendezvous prints one `{"rdv":"relayed", ...}` line per session: bytes and datagrams per side, dropped, framing, duration and end reason. Its counts are UDP payloads (whole QUIC packets, without IP/UDP headers) or TCP stream bytes (TLS records). The harness rendezvous now handles SIGTERM: it stops open sessions so their lines are flushed.
- **Honest limit on "end-to-end".** The relay code never holds session keys and never terminates TLS. The loopback tests tap every relayed byte and find no trace of a known plaintext pattern in the chunk payloads, for either transport. But in this research build every node, the rendezvous included, loads the same self-signed cert and key, so a malicious rendezvous *could* MITM. This is a property of the shared test PKI, not of the relay, and it does not matter for the measurements.
- **Loopback tests** (`crates/p2ps-rendezvous/tests/relay.rs`, plus unit tests):
  - The punch is forced to fail toward an unreachable address while the relay is reachable, for quic-multi and tcp.
  - Control messages and 64 KB chunks cross both ways.
  - Relayed bytes ≥ app bytes, and the tap sees exactly the relayed bytes.
  - Tie-break views: QUIC is dialed/accepted, TCP is dialed/dialed.
  - One session despite two requests.
  - `peer_attempt` with `punch_timeout_ms = 0` falls back end to end.
  - The relay and punch tests passed 15 of 15 repeats.
- **NAT matrix with relay** (`RELAY=1 P2PS_NAT="1:eim 2:eim 3:edm 4:edm 5:eim-eif 6:eim-adf" netlab/session.sh 7 netlab/punch-matrix.sh <worktree bin> results/h4-relay-test 5 tcp quic-multi`; 80 ms RTT, 0% loss, 5 attempts per cell, a smoke test, not H4 data; raw output in this worktree's `results/h4-relay-test/`):

  | pair (init/target) | tcp punched | tcp relayed | quic punched | quic relayed |
  |---|---|---|---|---|
  | eim / eim | 5/5 | – | 5/5 | – |
  | eim / eim-eif | 5/5 | – | 5/5 | – |
  | eim / eim-adf | 5/5 | – | 5/5 | – |
  | eim / edm | 0/5 | **5/5** | 0/5 | **5/5** |
  | edm / edm | 0/5 | **5/5** | 0/5 | **5/5** |
  | eim-eif / edm | 5/5 | – | 5/5 | – |
  | eim-adf / edm | 5/5 | – | 5/5 | – |

  - Both sides agreed in every attempt (70 of 70 per transport). No relay datagram was dropped.
  - EIM sides reached the relay from their reflexive port. EDM sides used a fresh port, as expected. Pinning by first datagram handled both.
  - **Times, max over both sides, median.** Relay connect: QUIC **162 ms** (one relayed RTT, 2 × 80 ms). TCP **322 ms** (TCP connect to the relay, 80 ms, then a TLS 1.3 handshake across the 160 ms relayed path; the TLS server side finishes half a relayed RTT after the client, which sees 242 ms).
  - Punch give-up → usable relayed connection: QUIC **546 ms**, TCP **604 ms**. That breaks down as about 100 ms DEADLINE_GRACE (QUIC only; the TCP dial returns its own timeout), about 40 ms one-way to the rendezvous, a 240 ms lead (3 × RTT), and the connect.
- **Surprising, and worth keeping in mind for M10's "relayed bytes / total".** With no application data, a QUIC relay session carried about **10 KB in about 27 datagrams**, against about **1.0 KB** for TCP (plus 32 B of tokens).
  - The cause is the duplicate connection. Both QUIC dials do a full handshake through the relay (Initials padded to the 1472 B MTU) before the tie-break closes one.
  - This is a fixed per-session cost, negligible against 1.2 Mbps of stream data. But it means relayed-byte overhead differs per transport by construction, and has to be reported as such, not tuned away.
  - The alternative of letting only the lower id dial was rejected: the higher id's NAT (APDF) would then drop the relayed Initial, because that side has no mapping toward the relay port until it sends something.
- **Not done.**
  - The relay is wired only into the punch harness, not into `run` / peer overlays. The relayed share of stream bytes in real runs (M10) needs that integration.
  - Not yet run at 20 attempts per cell or under loss.
  - There is no relay rate limiting: the relay node's access link (node 0, tbf) is the only cap, and it is shared by every relayed session.

## 2026-11-27 (resumed): H4 matrix with relay fallback (0% loss, 20 attempts)
- **Setup.** `results/h4-relay`, build 6031f54 (target-punch), `RELAY=1`, 80 ms RTT, 0% loss. Workspace tests all pass on the merged tree.
- **Results.** Every attempt in all 7 NAT pairs, for both transports, ended with a usable connection (280/280).
  - **Punched:** the 5 EIM-family pairs, 20/20 each for TCP and QUIC. Times as before: QUIC 81.6 / 121.6 ms, TCP 161.7 / 201.7 ms.
  - **Relayed:** eim/edm and edm/edm, 20/20 each for both transports.
  - Median from the punch deadline to a usable relayed connection: QUIC ~545 ms, TCP ~524 ms.
  - **So for symmetric NAT pairs, the 5 s punch timeout dominates connection time on both transports.** A shorter punch deadline is the obvious lever, and it is not transport-specific.
- **H4 (exploratory) is now fully covered on this testbed:**
  - The relay-fallback part is supported: symmetric↔symmetric and cone↔symmetric (eim/edm) need the relay, and the relay always works.
  - The TCP-less-often part is not supported.
- **Open:** the relay is not yet in the streaming `run` path, so M10 "relayed bytes / total" exists only for punch sessions. That needs the harness NAT integration (architect).

## 2026-11-27 (resumed): Architect decision on NAT-enabled streaming runs (approved with changes)
- **Decision.** Every overlay edge in a NAT run goes through rendezvous, then a coordinated punch, then relay fallback. This happens in a fixed setup phase `[setup_start, t0)` with `setup_ms = 20 s`, the same for every arm and seed. Joins and the stream start after t0, so connection setup never overlaps steady state.
  - `client::establish_edges<T: PunchTransport>` sets up each edge with its own endpoint and signalling connection, using attempt id `(lo<<16)|hi`.
  - `p2ps-peer` gains `run_established<C: Conn>(cfg, Vec<Link{peer, conn, relayed}>, log)`. The existing `run<T>` is unchanged, so mini-sweep code paths are not affected.
  - The public entry points of `p2ps-peer` are now architect-gated.
- **The relay moves off node 0.** The rendezvous and relay for streaming runs go on a dedicated unshaped core node, `p2ps-relay` (10.0.2.250), enabled with `P2PS_RELAY=1`. A relayed path then crosses the same two shaped stages as a direct path, and relay traffic never shares the source's uplink. If it stayed on node 0, M6 and M1 would be confounded by relayed bytes, and those bytes could differ per arm.
- **M10, primary measure:** app-level receiver-side relayed bytes / total bytes over the steady-state window. **Secondary:** wire-level relay-session bytes, which differ per arm by construction (QUIC duplicate handshakes).
- **New INVALID reasons:** `edge_not_established`, `edge_up_after_t0`, `relay_drops_after_pair`, `rendezvous_crashed`, `rdv_log_missing`.
- **Known asymmetries:**
  - R2: the TCP relay is a split-TCP proxy, which favours TCP on relayed links (conservative for H1).
  - R3: the UDP relay can drop datagrams (caught by INVALID).
  - R5: NAT runs use one endpoint per link, flat runs one endpoint per node. Do not pool NAT and flat cells.
  - R7: a shared test PKI.
- **Rejected alternatives:**
  - one shared endpoint with demultiplexing (concurrent punches would close each other's connections);
  - an adaptive "start when all links are up" barrier (t0 would differ per arm);
  - a longer warm-up;
  - the relay on node 0;
  - a peer-shaped relay link (future work);
  - a kernel L4 relay (future work).

## 2026-11-27 (resumed): M75 review (docs/reviews/m75.md): 6 blocking items; corrections to earlier entries
The review found 6 BLOCKING and 16 non-blocking items. **Earlier entries are corrected here, not edited.**

**B5: corrections to my H4 claims**
- **"Confirms the failures were an implementation artifact" was too strong.**
  - Counting both sides, the pre-fix QUIC run had **95/100** two-sided successes on the 5 punchable pairs, not "56/60" (which was initiator view, 3 pairs). The fifth failure is eim-adf/edm, visible only on the target side.
  - Post-fix is 100/100. Fisher one-sided p ≈ 0.06.
  - The fix is plausible, and the failure signature matches it: the target succeeded while the initiator's kept connection was lost. But it is **not demonstrated**, and the quinn mechanism was not isolated.
  - Status: "consistent with an implementation artifact; mechanism unconfirmed".
- **"TCP has a fatter p90 under loss" is not supported.**
  - P(time > 1 s) is 10/100 vs 8/100 (p = 0.40); P(> 1.2 s) is 9/100 vs 4/100 (p = 0.13).
  - The percentiles I quoted came from an uncommitted script using a fragile index estimator. `analysis/punch.py` now computes two-sided, max-side, numpy-linear percentiles (printed only for n ≥ 20) and has `--compare` with Fisher tests.
  - The only robust timing difference is the floor: TCP's median is ≈ 2.5 RTT against QUIC's ≈ 1–1.5 RTT, at both 0% and 5% loss.
- **"H4 fully covered" was wrong.**
  - Each cone–symmetric pair ran in one direction only.
  - quic-multi was the only QUIC arm.
  - The relay was tested only at 0% loss.
  - `punch-matrix.sh` now runs cone–sym pairs both ways (PAIRS overridable) and writes a provenance manifest (git SHA, binary sha256, NAT map, loss, relay, seed, pairs).
  - **B3:** the existing H4 directories have no manifest. They are labelled pre-provenance by `punch.py`, and the pre-fix QUIC data in `h4-punch-loss5` is labelled `PRE-FIX` through a committed table in `punch.py` (raw files untouched).
  - **All H4 cells will be re-run** with provenance after the mini-sweep: both directions, 0/5% loss, relay on.

**B1: warm-up is now excluded from every metric except M3/M9.**
- M2, M5, M5b, M7 and M8 previously included warm-up.
- Re-analysis of the 96 valid mini runs:
  - M1 and M4: unchanged, as expected.
  - Stall ratio: +0.003 mean.
  - ctrl-latency p95: **+125 ms mean, up to +1.66 s.** Steady state is worse than warm-up, because queues build once the stream runs.
  - Overhead (M8): +0.09 mean.

**B2: bottleneck (tbf) drops differ by arm. This is a finding, now reported next to M1 in `plots.py`.**
- At 0% configured loss, QUIC arms drop **1.1–1.3%** of packets at tbf, against **0.46–0.64%** for TCP (both bitrates, 5 seeds; ranges do not overlap).
- At 2% loss: QUIC about 0.1–0.16%, TCP about 0.03–0.08%. At 5% loss: about 0 for all arms.
- **Candidate causes (none tested yet):**
  - Linux TCP's HyStart++ exits slow start earlier than quinn's Cubic (which has no HyStart).
  - TCP Small Queues and qdisc backpressure on the sender host do not apply to UDP.
  - Packet-size differences: QUIC fixed at 1472 B, TCP MSS with GRO/TSO off.
- It matters for H2 (the 0% cell), because QUIC arms see self-induced loss that TCP does not. Added to THREATS #27.
- **Next:** check whether quinn exposes HyStart; compare per-flow drop counts in a 2-node bulk test.

**Non-blocking N (H3 premise):** in the 1200k/2% cell, QUIC-multi is **below** QUIC-single in 4/4 seeds checked by the reviewer (−0.05 to −0.64). This contradicts H3's premise that multiplexing helps. Recorded as a finding, to be investigated with the full sweep data. H3 text unchanged.

**Still open:**
- B4: the natverify raw JSON cited earlier is not on disk. Re-run natverify after the sweep and commit the evidence path.
- B6: tests and clippy on the commit to be tagged, plus the PLAN's RTT 20 ms QUIC-multi smoke. Both wait until the sweep is idle.

## 2026-11-27 (resumed): Cubic is not identical across arms: Linux has HyStart, quinn 0.11.19 does not
- **Evidence.** `/sys/module/tcp_cubic/parameters/hystart = 1` on the host (and therefore in every netns, since it is a module parameter). `quinn-proto-0.11.19/src/congestion/cubic.rs` has plain slow start until loss and no HyStart.
- **This is the leading explanation for B2**, QUIC's 2–3× tbf drop rate at 0% loss: QUIC overshoots the bottleneck queue at each slow start, while TCP exits slow start on delay increase. It would also explain QUIC arms reaching higher bulk goodput (≈ +11%), since a more aggressive start gives more throughput at a lossy start.
- **Fairness status.** CLAUDE.md requires "same congestion control". The algorithm family matches; the slow-start exit rule does not. This must be stated in THREATS (#28) and every RESULTS claim.
- **Options considered:**
  - (a) Disable HyStart on the host: `echo 0 | sudo tee /sys/module/tcp_cubic/parameters/hystart`. This makes both arms "Cubic without HyStart". It is host-wide and **needs real root** (not possible from our user namespace), so it is the user's action.
  - (b) Implement HyStart++ (RFC 9406) in a custom quinn controller. That changes the QUIC stack under study and is a bigger effort.
  - (c) The BBR sensitivity sweep, which avoids the question for the BBR arms.
- **Decision.** Keep the mini-sweep data as is (flagged as HyStart-asymmetric). Before the full core sweep, ask the user to apply (a), and run a paired 0%/2% check with HyStart on and off to measure the effect on M1 and tbf drops. (b) is future work. Record `tcp_cubic.hystart` in every manifest (harness change, queued for after the sweep).
## 2026-11-28: NAT-enabled streaming runs implemented; smoke results and three findings
- **What.** The architect decision above, implemented as specified. Frozen items are unchanged: `Transport`/`Conn`, `PunchPlan`, the proto wire format, the `Event` enum, and the signature and behaviour of `p2ps_peer::run<T>`.
  - `client::establish_edges<T>`: one signaller and one endpoint per edge, attempt `(lo<<16)|hi` (`edge_attempt`), the later joiner initiates.
  - `p2ps_peer::run_established` shares a private `event_loop` with `run<T>`. `run<T>` passes an empty relayed set.
  - The harness gets `[nat]`, the `node_nat` path, a rendezvous process (`punch --role rendezvous`, now with `--relay-timeout-ms` and `--sock-buf`), the NAT preflight, the manifest `nat` section and the five NAT INVALID reasons. `RelayStats` gains `dropped_after_pair`.
  - netlab gets `P2PS_RELAY=1`.
- **Small decisions.**
  - A netlab NAT run with empty `types` (all public) gets cell suffix `_nat_pub`. The spec named only `_natlo` and `_nat_<id><code>…`.
  - A failed edge's line in `<node>.punch.jsonl` has `method: "setup-failed"` and the error. The manifest combines both sides' lines per edge, and `up_ns` is the later side's "usable" instant.
  - The per-edge rendezvous wait is the rest of the setup phase, at least `punch_timeout + 1 s`. The signalling connect is retried for that long, because the rendezvous process may still be starting.
  - `analysis/metrics.py` now loads only `p<i>.jsonl` as peer logs. Without this it would have read `p<i>.punch.jsonl` as a peer log.
- **Bug 1 (rendezvous, latent since M10).** Register published the registration (`regs.insert` + notify) before it queued `Observed`. A waiting Connect from the other peer could then queue `PunchAt` ahead of `Observed`. The target's `register()` skips everything that is not `Observed`, so it dropped the PunchAt and timed out later in `punch_at`.
  - It never showed in the punch matrix, where the target registers long before the initiator connects. With concurrent edge setup both sides register at once, and it hit about 1 in 4 loopback test runs.
  - Fix: queue `Observed` first. Afterwards: 60/60 edge tests and 15/15 full rendezvous suites passed.
- **Bug 2 (punch deadline).** Tokio timers fire up to about 1 ms late. A connection completing in that slop on one side only made the two sides disagree, one "punched" and one giving up. That is the documented tie-break edge, but with `punch_timeout_ms = 0` on loopback it hit almost every run (TCP 0-1 and QUIC-single 1-2 were lost in the first `nat-loopback` runs, kept in `results/natlo-prefix`).
  - Fix: the deadline is now checked on every completion (dial, inbound, L's fallback). A completion at or after the deadline is a give-up, and the connection is closed after LOSER_GRACE.
  - This makes "success within the timeout" strict. Punch-matrix successes were 80–200 ms against a 5 s deadline, so the H4 data are unaffected.
- **Bug 3 (provenance, pre-existing, affects every manifest so far).** `crates/p2ps-harness/build.rs` ran `git status --porcelain -- crates Cargo.toml Cargo.lock` in the package dir, which is where Cargo runs build scripts. Git pathspecs are relative to the cwd, so they matched nothing and **`git_dirty` was always false**.
  - Its `rerun-if-changed` on `.git/HEAD` and `.git/index` also missed unstaged edits, and those paths do not exist in a worktree, where `.git` is a file.
  - Fixed (2780dc3): status now runs from the repo root, with reruns via `--git-path` and on any source change. Checked: an uncommitted build.rs gave `dirty=true`, the commit after it `false`.
  - **Consequence: `git_dirty: false` in earlier manifests, including the running sweep's, proves nothing.** Only `git_sha` is reliable, and only if the build was made from a clean tree.
  - My first smoke binary recorded "08f4767, clean" but contained the then-uncommitted harness code, committed unchanged as dbd2290/00cdd90. Those runs (`results/nat-smoke`, `results/natlo`, `results/flat-new`) are kept. All numbers below are from the reruns with the clean 2780dc3 build (`results/nat-smoke-v2`, `results/natlo-v2`).
- **Loopback** (`configs/nat-loopback.toml`, all 10 edges forced through the relay): quic-multi, quic-single and tcp each had 10/10 edges relayed, every edge up about 19.8 s before t0, on-time 1.0, 0 relay drops, and only the loopback INVALID reason. Wire relay bytes / app bytes received: QUIC 1.06, TCP 1.01.
- **Netlab smoke** (`configs/nat-netlab-smoke.toml`, `P2PS_RELAY=1 P2PS_NAT="1:eim 2:edm 3:edm 4:eim-eif"`, 5 nodes, complete graph of 10 edges, 80 ms, 0% loss, 30 s, seed 1; build 2780dc3, raw data in this worktree's `results/nat-smoke-v2/`). All three arms are **valid** (no INVALID reason) with on-time 1.0, and every arm got the same edge methods:

  | pair | edges | method |
  |---|---|---|
  | none/eim, none/eim-eif, eim/eim-eif | 0-1, 0-4, 1-4 | punched (max over sides: QUIC 122 ms, TCP 241 ms) |
  | edm/eim-eif | 2-4, 3-4 | punched (QUIC 162 ms, TCP 242 ms) |
  | eim/edm, edm/edm | 1-2, 1-3, 2-3 | relayed, as H4 predicts |
  | **none/edm** | **0-2, 0-3** | **relayed (not expected, see finding 1)** |

  - The last edge was up 13.6–13.8 s before t0. Punch give-up → usable relay: QUIC about 326 ms, TCP about 304 ms. There were 5 relay sessions per arm with 0 drops after pairing.
  - **M10, primary** (receiver-side relayed / total app bytes, steady-state window): quic-multi 0.520, quic-single 0.513, tcp 0.514. **Secondary** (wire relay bytes / app bytes received, whole run): QUIC 0.520, TCP 0.497.
- **Finding 1: the punch tie-break is order-dependent. A public (or full-cone) lower id cannot punch an EDM higher id.**
  - The lower id L keeps its own dial. It adopts the connection it accepted only if that dial *fails* before the deadline.
  - Toward an EDM peer, L's dial targets the mapping the rendezvous observed, which the EDM gateway drops silently (APDF). The dial does not fail. It stays pending until the deadline.
  - Meanwhile the EDM side's dial from a fresh port reaches L and is accepted, but never adopted. Both sides time out, and the edge goes to the relay although a direct path exists.
  - On TCP the EDM side's error is "TLS by deadline": its TCP connection reached L's listener, but L never ran the punch TLS role on it.
  - In the H4 matrix, the EDM node always had the *lower* id in the pairs where this matters (eim-eif/edm and eim-adf/edm were nodes 5/3 and 6/3). So "eim-eif/edm is punchable" holds there only because of the id order. With the ids reversed it would have been relayed.
  - **Not changed here.** It is a punch-protocol change, and it changes H4 semantics, so it goes to the architect. Candidate fix: L adopts an accepted connection after a short grace if its dial is still pending. This needs an H4 matrix rerun with both id orders.
  - Until then, NAT runs relay more edges than the NAT types need (here 5/10 instead of 3/10), equally in every arm.
- **Finding 2: pre-join control messages inflate M7 in NAT runs.**
  - Links exist before either end joins, so an earlier joiner's BUFFERMAP/HAVE to a not-yet-joined neighbor waits in the transport until that neighbor joins and starts reading. In flat runs no such link exists yet.
  - In the smoke these are 60–63 of about 3140 M7 samples per arm (2%), with latencies up to 2.5 s. They dominate the tail.

    | arm | M7 p99, all samples | M7 p99, excluding `sent_ns < receiver join` |
    |---|---|---|
    | quic-multi | 770 ms | 154 ms |
    | quic-single | 826 ms | 531 ms |
    | tcp | 797 ms | 521 ms |

  - Paired arms are affected alike, but the artifact masks most of the arm difference in the M7 tail. **M7 from NAT runs must exclude `ctrl_rx` with `sent_ns` before the receiver's join** (analysis), or the peer must defer the non-initiator's link activation. This is an architect / methodology decision. Not done here.
- **Flat regression.** `configs/smoke-loopback.toml`, seed 1, all three arms, run with the base build (74e3f7f, built separately) and with this branch. The branch build here is the first one. It differs from 2780dc3 only in build.rs provenance, not in run behaviour.
  - Identical: on-time (1.0), INVALID reasons, graph, join offsets, end − t0, dial lists, chunk sizes, `conn_up` counts (42 direct), and `bytes.relayed` = 0 everywhere. There is no `nat` section in the manifest.
  - The new spec fields are inert in flat runs (`rdv: null`, `edges: []`).
  - Only `conn_down` counts differ (1–5). All of them fall within 4 ms after `end_ns`: teardown races between nodes closing, present in the base build too.
- **Preflight.** A session whose gateways do not match the config (`2:eim` against `2 = "edm"`), or one without `P2PS_RELAY=1`, aborts before writing anything (0 paths created).

## 2026-11-28: Merged NAT streaming runs. Two consequences for earlier data
- **Merged:** the 14 commits (establish_edges, run_established, the [nat] config, P2PS_RELAY, smoke configs, and three bug fixes).
  - Netlab smoke (`results/nat-smoke-v2`, built clean at 2780dc3): all 3 arms valid with on-time 1.0, the same edge methods in every arm, and no relay drops.
  - That smoke has not been reproduced on main yet.
- **1. Provenance: `git_dirty` was always false until 2780dc3** (build.rs ran its git pathspecs in the package dir).
  - **Every manifest so far, including all mini-sweep runs, proves only `git_sha`, not a clean tree.**
  - The mini-sweep binary was built at 87ad37e. I believe the tree was clean at the time, since the sweep was started right after a commit, but that is my recollection, not evidence.
  - The mini-sweep is therefore labelled "provenance: sha only" in RESULTS. The full sweep will be built from a clean, verified tree.
- **2. H4: punch success depends on id order** (implementer finding, not yet changed).
  - The lower id keeps its own dial and adopts an accepted connection only if that dial *fails*. Toward an EDM peer, the lower id's dial is silently dropped and stays pending until the deadline. So the pair falls back to the relay even though the EDM side's dial got through.
  - In the H4 matrix the EDM node (3) always had the *lower* id in eim-eif/edm and eim-adf/edm. Those pairs "punched" partly **because of** id order. With the reverse order (public 0 ↔ EDM 2/3 in the smoke), the same class needed the relay.
  - **The H4 cone–symmetric results therefore reflect our tie-break rule as well as NAT behaviour.** This is not a property of TCP vs QUIC (both arms behave identically), but the reported "punchable" set is protocol-dependent.
  - Fix (architect-gated): while the own dial is pending, adopt the accepted connection after a short grace. Then rerun H4 with both id orders. The new punch-matrix PAIRS default already includes both directions.
- **3. M7 in NAT runs:** about 2% of control messages are sent before the receiver joins and sit queued for up to 2.5 s. They dominate p99 and mask the arm difference: quic-multi p99 770 → 154 ms and tcp 797 → 521 ms when those messages are excluded.
  - **Decision:** M7 counts only messages with `sent_ns` ≥ receiver join + warm-up. This already follows from the B1 steady-state rule, but metrics.py checks the *receive* time. Changing it to the send time is an analysis-only change, applied next.
- The PLAN is updated accordingly.

## 2026-11-28: Overnight unattended chain (`netlab/chains/overnight-20261128.sh`)
The user is leaving the machine on overnight. Steps run in order; per-step logs and exit codes go to `results/overnight-logs/`.
1. Wait for the mini-sweep and calibration to finish.
2. Preserve the 87ad37e binary as `target-mini/p2ps-harness`.
3. Re-run the CPU-INVALID cell, all 4 arms (`configs/sweeps/mini-rerun.toml`), with the same binary.
4. Close **M75 B6**: check the tree is clean, then release build, workspace tests and clippy at HEAD.
5. Close **M75 B4**: natverify, keeping the raw JSON.
6. Close **M75 B6**: the RTT 20 ms QUIC-multi smoke (`configs/smoke-rtt20.toml`).
7. Re-run the H4 matrix with provenance, both directions, relay on, at 0% and 5% loss (`results/h4-v3-loss{0,5}`). This uses the **current** id-order-dependent tie-break and serves as the documented baseline before the architect-gated fix.
8. Mini-sweep seeds 6–10 with the 87ad37e binary (`configs/sweeps/mini-s6-10.toml`, about 4.5 h), so that pooled mini cells reach n = 10 from one binary.
   - The flat netlab path (`up.sh` without P2PS_NAT/P2PS_RELAY, `shape.sh`, `base-netlab.toml`) is unchanged since 87ad37e (checked with `git diff`).
9. Analysis.

**Not run overnight, and why:**
- **The full core sweep.** HyStart is still asymmetric (THREATS #28). Disabling it needs real root, which is the user's action, and 33 h on a known-confounded configuration is a poor use of time.
- **A BBR sweep.** `up.sh` hard-codes cubic, so it needs netlab and harness changes first.

## 2026-11-28: Punch tie-break v2 (architect: approve with changes). Pre-registered H4 v4 plan
- **What.** The lower id L commits to exactly one connection per attempt with its single HELLO:
  - its own dial, as soon as it connects; or
  - the accepted connection, once its own dial has failed; or
  - the accepted connection at `min(t_acc + G, max(t_acc, deadline − G))` while its dial is still pending, with `ADOPT_GRACE` G = 250 ms.
  - L never falls back after committing.
  - H keeps the first connection that carries L's HELLO.
  - Losers carry no HELLO and are closed after LOSER_GRACE, including dials that complete late (which now move to a spawned task).
  - New report fields: `decided_ns` and `grace_adopt`. M10 `elapsed_ns` is unchanged.
- **Fairness-critical companion change.** The TCP `PunchRoles` lookup falls back to the IP when the source port is remapped by EDM and every live entry for that IP has the same role. Without it, TCP deadlocks in TLS (both sides wait) while QUIC works. H4 would then show a TCP/QUIC gap that our code caused, not the transports. Flat H1–H3 runs never register roles, so they are unaffected.
- **Why G = 250 ms:**
  - above the 200 ms maximum sweep RTT;
  - below quinn's initial PTO and Linux's 1 s SYN RTO;
  - at 0% loss a viable L dial always wins, so the kept connection is the same as under v1.
- **Rejected alternatives:**
  - G = 0 (no jitter margin; changes the kept connection on near-ties);
  - a second HELLO as an acknowledgement (changes the per-connection HELLO count);
  - an adaptive G from an RTT field in PunchPlan (frozen interface);
  - only the EDM side dials (needs NAT-type knowledge in the protocol).
- **No frozen interface changes.**
- **Pre-registered H4 v4 plan** (written before any v2 data exist):
  - NAT map `1:eim 2:eim 3:edm 4:edm 5:eim-eif 6:eim-adf 7:edm 8:eim`, `session.sh 9`. natverify must PASS first, with raw JSON kept.
  - PAIRS = h4-v3 pairs plus `5,7 7,5 6,7 7,6 3,8 8,3`, so each cone–symmetric class runs in both id orders.
  - RELAY=1, 0% and 5% loss, n = 20 per cell, tcp and quic-multi; quic-single at 0% as a check. Output `results/h4-v4-loss{0,5}`, built from a clean tree.
  - Old-rule control: the 6 new pairs with the h4-v3 binary, into `results/h4-v3b-loss{0,5}`.
- **Analysis** (both-sides success throughout):
  1. v4 vs v1 per (class, id order, transport), two-sided Fisher. **Predicted:** eif/edm and adf/edm with EDM higher go from 0/20 to 20/20, and every other cell is unchanged. Any EIM-family regression is blocking.
  2. Order independence under v4: EDM-lower vs EDM-higher, two-sided Fisher. It must not be significant.
  3. H4 proper: one-sided Fisher TCP < QUIC per class, v4 only. Id orders are pooled only if (2) passes.
  4. Disagreements: expected 0.
  5. `decided_ns` in grace cells: expected ≈ elapsed + G + 0.5 RTT.
- **Reporting.** RESULTS states the H4 verdict from v4 only. Earlier "eim-eif/edm and eim-adf/edm punchable" claims become "under v1, only with EDM as the lower id".
## 2026-11-28: Punch tie-break v2 implemented (loopback only; netlab validation pending)
- **What.** The architect decision above, implemented in `p2ps-rendezvous` (`punch.rs`, `client.rs`) and `p2ps-transport` (`tcp.rs`). No netlab session ran (the overnight chain owns the testbed). Frozen items are unchanged: `Transport`/`Conn`, `PunchPlan`, the wire format and the `Event` enum.
  - L's rule is a pure `LowerSm::on(event, now) -> LowerAction` with states U0{dial_failed}, U1{adopt_at}, CommittedDial, Done and Failed, plus `adopt_at(t_acc, deadline, G)`. Every event at or after the deadline returns `Fail`. Unit tests cover the formula at its boundaries (`deadline − 2G`, `deadline − G`, `deadline < G`, G = 0, overflow), each transition, and an exhaustive check over all feasible event sequences of length ≤ 4 that L commits at most once, and only to a connection it holds.
  - Dials run in their own task (`spawn_dial`). A dial still pending at the decision goes to `lose_dial`: no HELLO, closed `LOSER_GRACE` after it completes. This is why `punch`, `punch_relayed` and `relay_fallback` now take `&Arc<T>`. The spec's name `relay_attempt` matches no function; `relay_fallback` is the one that dials.
  - `PunchOutcome` and `AttemptReport` gain `decided_ns: Option<u64>` (null on failure) and `grace_adopt: bool`.
  - TCP `PunchRoles::get` tries the exact (ip, port) entry, then the IP if every live entry for it has the same role, then gives `None` (the peek path).
  - `netlab/punch-matrix.sh` parses the labels from `P2PS_NAT`, writes `"tiebreak": "v2"` to the manifest, and aborts before any run if a pair names a node that is not in the map. The old hard-coded map had no labels for nodes 7 and 8 of the v4 plan.
- **Interpretations of the spec** (no interface impact):
  - `grace_adopt` is true whenever L adopts the accepted connection with its own dial still pending, including the zero-wait case near the deadline (T7, `adopt_at = t_acc`). `decided_ns − elapsed_ns` then gives the actual wait, between 0 and G. In grace cells at mid-attempt it is ≈ G.
  - H sends its HELLO on its own dial only if the dial connects before H's decision. A dial of H's that connects later is a loser like any other and carries no HELLO. "Always" in the spec reads as "regardless of which connection H later keeps".
  - Pre-decision losers (a second accepted connection; L's accepted one when L commits to its dial) are held and closed `LOSER_GRACE` after the decision. v1 closed a second accepted connection at once.
  - `closed_duplicate` = some loser was established before the outcome returned (any of them, not just "the other one").
- **Bug fixed along the way.** Connections accepted after `punch` returned were dropped, not closed after a grace period. The cases are: the acceptor's per-connection task finding the receiver gone, and Inbounds still queued when `peer_attempt` dropped the receiver. For QUIC, dropping the last handle closes the connection at once, the same hazard as the 4/60 loss-5 failures (2026-11-27). Under v2 this happens on every EIM pair, because H's dial usually reaches L after L has committed. Now the acceptor defer-closes on a failed send, and `peer_attempt` hands the receiver to `drain_losers`.
- **Loopback tests** (`tests/tiebreak.rs`, quic-multi, quic-single and tcp). A wrapper transport `Rec<T>` records each connection's HELLOs sent and when it was closed.
  - Blackholes are as specified. A separate test checks that the TCP one swallows SYNs (connect neither completes nor errors within 500 ms).
  - Delay proxies act on the dialer→acceptor direction only. UDP delays datagrams to the target. TCP accepts at once and connects to the target only after the delay, so TLS waits for it.
  - T2–T7 behave as specified. T2: `decided − elapsed ∈ [G, G + 50 ms]`. In the TCP T2, L's accepted connection comes from H's listening port while L registered only the decoy, so its success means the IP fallback chose TLS client.
  - **T6 for TCP deviates:** it uses the realistic TCP fast failure. L calls `punch` 300 ms late, H's SYN has already reached L's listener, and L's simultaneous open finds the 4-tuple taken (`AddrNotAvailable`). An IPv6 decoy (used for QUIC, which quinn refuses at once) also fails at once on TCP. But then H's connection from 127.0.0.1 does not share an IP with any registered target, the fallback rightly does not apply, and TLS deadlocks. **Consequence for netlab:** the fallback assumes H's SYN comes from the IP that the rendezvous observed. That holds for our single-IP masquerade NATs. A NAT without IP pairing (RFC 4787 REQ-2) would break TCP but not QUIC (THREATS #22).
  - T8 runs 50 seeded pairs per transport with delays drawn uniformly from [0, 2G] in each direction. Every pair succeeded on one shared connection, checked by a message and a chunk each way, and L sent exactly one HELLO in total. One run's (L kept, H kept, grace) counts: quic-multi 48 dialed/accepted and 2 accepted/dialed with grace; quic-single 44 and 6; tcp 44 and 6. Both branches are exercised.
  - T10: the existing punch, relay and edges suites pass unchanged, apart from `&t` replacing `&*t` at the call sites.
- **Flakiness:** 20 consecutive runs each of `tiebreak`, `punch`, `relay` and `edges` (pinned to 2 cores at nice 19 while the chain ran): 80/80 passed, 0 failures. T8 counts with the same seeds vary from run to run because of timing near the tie. Over the 20 runs, quic-multi adopted by grace in 0–3 of 50 pairs, quic-single in 5–7 and tcp in 6 every time. Both branches occurred in every run except 3 quic-multi runs, which kept L's dial in all 50 pairs.
- **Next.** The pre-registered H4 v4 plan above (natverify first), with a binary built from a clean tree that contains these commits.

## 2026-11-28 (overnight): Chain results so far; tie-break v2 merged; H4 v3 baseline (tie-break v1)
- **Chain steps** (`results/overnight-logs/status.txt`):
  - `keep-87ad37e-binary` EXIT 141 is a **false alarm**: SIGPIPE from `strings | grep -q` under pipefail. Verified by hand: the copy is byte-identical to the sweep binary and contains the full 87ad37e SHA. Fix the script before reuse; it was not edited while running.
  - mini-rerun: 4/4 valid, on-time 1.0 for all arms.
  - **M75 B6 closed:** clean tree at 6901387 → release build, workspace tests and clippy all EXIT 0; `smoke-rtt20` valid, on-time 1.0, cpu 3.9%.
  - **M75 B4 closed:** natverify ALL PASS, raw JSON `results/netlab-natverify/natverify-20261128T065501Z.json`.
- **H4 v3 (tie-break v1)** in `results/h4-v3-loss{0,5}`, with provenance manifests. Cone–sym pairs run with both initiators, but the EDM node (3) always has the lower id, so this baseline does **not** test id order (v4 adds nodes 7 and 8 for that).
  - At 0%: TCP = QUIC in every cell. All EIM-family and edm↔{eif, adf} pairs succeed 20/20 in both initiator directions. eim↔edm and edm/edm fail 0/20 and relay 20/20. No disagreements.
    - Times (max side): QUIC 82 ms (eim-family) / 122 ms (with EDM); TCP 202 ms. p99 up to 235 ms.
  - At 5%: success rates are again identical, except two QUIC events.
    - edm/eim-eif 19/20 with 1 disagreement; that attempt also did not relay (0/1).
    - edm/edm relayed 19/20.
    - Both are single events (Fisher vs TCP is not significant). Recorded, not explained.
- **Tie-break v2 merged** by fast-forward (421a6e1..69a34c7) after the H4 v3 steps finished. The branch changes only rendezvous/transport code, `punch-matrix.sh` and docs, none of which the still-running mini-s6-10 step uses (it runs the preserved 87ad37e binary).
  - Implementer: 142 tests pass; tiebreak, punch, relay and edges suites 20/20 each.
  - Deviations noted by the implementer: T6 on TCP; `grace_adopt` also true for zero-wait adoption; H sends no HELLO on a late dial; accepted-after-return connections are now closed after LOSER_GRACE (this was a bug).
  - **New threat:** the TCP IP-fallback assumes H's SYN comes from the IP the rendezvous saw. A NAT without IP pairing would break TCP but not QUIC.
- **Procedure note.** Commits trigger the clippy hook *outside* my CPU pinning (the hook runs in the harness, not as a child of my command). So no commits while an experiment runs. 6901387 was committed while the mini-sweep was on its last run, so that run's CPU validity must be checked (plots.py flags it automatically).

## 2026-11-28 (evening): Quick core sweep for the presentation, replacing the 900-run core sweep

- **What.** The user presents on Tuesday morning and has one ~9 h overnight window. The full core sweep (900 runs, ~33 h) does not fit. `configs/sweeps/quick-core.toml`: 3 arms (quic-multi, quic-single, tcp) × 600 kbps × loss {0, 2, 3.5, 5}% × RTT {20, 80, 160} ms × random × seeds 1–5 = 180 runs of 120 s streams. At the mini-sweep's measured ~131 s per run that is ~6.6 h. It runs via `netlab/chains/quick-core-20261128.sh` after the H4 v4 chain.
- **Why this grid.**
  - The mini-sweep (RTT 80 only) already shows that 600 kbps is the load at which loss separates the arms without saturating every arm; at 1200 kbps all arms fall to ~0 at 5%.
  - The missing dimension for the research question is RTT, so RTT gets 3 levels.
  - 3.5% is added because the mini data show the TCP cliff lies between 2% and 5%.
  - quic-single stays (the mandatory H3 ablation). quic-multi-rr is dropped: it is a scheduler variant, and the mini-sweep already characterises it.
- **Consequences.**
  - n = 5 per cell, not 10. H1's "grows with RTT" OLS test becomes feasible but weakly powered.
  - Bursty loss, BBR and larger swarms are not run, and are reported as future work.
  - RTT 80 cells overlap the mini-sweep but use a different binary (HEAD vs 87ad37e). They are reported separately, not pooled.
- **Pre-flight.** `configs/smoke-rtt160.toml` (tcp, 160 ms, 5%, 30 s): valid, CPU peak 0.15, measured path loss 4.97%. On-time was 0.029: TCP already collapses in the hardest cell.
- **HyStart (THREATS #28).** It needs root. The chain records `tcp_cubic.hystart` in `results/quick-core-logs/provenance.txt`. If it is still 1, the TCP arm keeps HyStart while quinn has none, and the results carry that caveat.
- **Figures.** `analysis/slides.py` writes `analysis/out/slides/` and prints the numbers behind every figure.
- **Alternatives considered.**
  - A 30 s stream with more seeds: rejected. The warm-up and Δ would leave only ~19 s of steady state.
  - Keeping 1200 kbps: rejected, because it is the throughput cliff and not HoL.

## 2026-11-28 (evening): M75 closure re-review: fixes for B1, B2, B3 and R-B7

The re-review (`docs/reviews/m75.md`, "Closure re-review") closed B4, B5 and B6 and left B1, B2, B3 and a new R-B7 open. The fixes:

- **B1** (`analysis/metrics.py`):
  - M7 now counts only control messages sent in `[ss_start, end − Δ]`, and the M8 control-byte delta is taken over the same window as its data denominator.
  - Warm-up values (in-order fraction, stall seconds, control p95) are reported in `runs.csv` as `warm_*`.
  - `analysis/tests/test_metrics.py` uses a synthetic peer log to check exclusion of warm-up chunks, duplicates, control messages and stalls, clipping of a straddling stall, and the tail bound. 3 tests pass (`uv run --project analysis --with pytest pytest analysis/tests -q`).
- **B2** (`metrics.py`, `plots.py`):
  - `summary.csv` carries the per-arm tbf drop % (mean, min and max), overall and split into uplink (`b<i>`) and downlink (`a<i>`) from the per-device after − before counters. `runs.csv` has the same split.
  - The reviewer's fix-it called `a<i>` the uplink. The manifests show the opposite: `b<i>` is shaped at up_mbps or src_up_mbps (4 or 8 Mbit) and `a<i>` at down_mbps (20 Mbit).
  - **Finding:** in the pooled mini-sweep, every tbf drop is on the uplinks; the downlinks show 0.00% in every cell. At 600k/0%, uplink drops are QUIC ≈ 2.5% and TCP 1.4%. So the asymmetry (THREATS #27) lives entirely at the 4 Mbit upload bottleneck.
- **B3** (`analysis/punch.py`):
  - Prints initiator, target and both-sides k/n per (transport, NAT pair, node ids).
  - Attempts present on only one side now count as disagreements; they were previously dropped.
  - Computes the pre-registered H4 test: one-sided Fisher, TCP < QUIC per NAT-pair class.
  - Cells are keyed by node ids, so the two id orders are no longer pooled silently (R-N5).
  - On h4-v3-loss5 the H4 test gives p = 1 in every class: TCP is never below QUIC.
- **R-B7:**
  - `punch-matrix.sh` records `bin_git_sha`, the commit the binary was built from, found by scanning it for 40-hex strings that are commits.
  - It derives `tiebreak` from that SHA (v2 if ac4cf55 is an ancestor); `TIEBREAK` overrides.
  - `punch.py` prints the rule per root, and treats a missing field as v1.
  - **Labels:** `h4-punch*`, `h4-relay`, `h4-v3-loss0` and `h4-v3-loss5` are all **tie-break v1**. `h4-v4-*` is v2, and `h4-v3b-*` (old-rule control, 6901387 binary) is v1.
  - The H4 v4 chain started before this commit, so the v4 manifests use the derivation and v3b sets `TIEBREAK=v1` explicitly.
- **Non-blocking:**
  - **R-N1:** B4's natverify ran with map `1:eim 2:edm 3:eim-eif 4:eim 5:edm 6:eim-adf`, not the H4 v3 map. This is accepted because the gateways come from a per-type template indexed only by node. The v4 run did a same-map natverify (ALL PASS, `results/h4v4-logs/natverify.txt`).
  - **R-N2 correction:** the one-sided Fisher p for 95/100 vs 100/100 is **0.030**, not ≈0.06; that value belongs to 56/60 vs 60/60. The conclusion "consistent with, not demonstrated" stands, since the pre/post comparison was not a pre-registered test.
  - **R-N7:** the overnight chain's binary check no longer uses `grep -q` under pipefail.

## 2026-11-29: H4 v4 results (pre-registered); the v2 tie-break fixes id order but loses QUIC punches at 5% loss

The chain is `netlab/chains/h4-v4-20261128.sh`; status, natverify and logs are in `results/h4v4-logs/`.
- natverify on the v4 map passed: `results/netlab-natverify/natverify-20261129T041427Z.json`.
- Binaries: v4 is the 53a0bd9 build (tiebreak v2); the old-rule control is 6901387 (tiebreak v1).
- Analysis: `analysis/punch.py`, which now has the pre-registered order test.

**Pre-registered test 1 (v4 vs v1, by class and id order).**
- The prediction is confirmed exactly at 0% loss. Under v1, edm/eif and edm/adf with the EDM node holding the *higher* id (node 7) fail 0/20 in both initiator directions, for both transports and at both loss levels (relay 20/20, except QUIC at 5% loss: 19, 18 and 19 of 20). Under v2 the same pairs reach 20/20 at 0%.
- At 0%, every other cell is unchanged: EIM-family 20/20, eim↔edm and edm/edm 0/20 with relay 20/20, across all three transports.

**Pre-registered test 2 (order independence under v2).** It passes: two-sided Fisher p = 1 in every (transport, class), at both loss levels.

**Pre-registered test 3 (H4 proper, TCP < QUIC).**
- p = 1 in every class at 0% and at 5%. TCP never punches less often than QUIC.
- At 5% the difference runs the **other way** for QUIC on cone↔symmetric:
  - edm/eim-eif: 69/80 vs TCP 80/80;
  - edm/eim-adf: 77/80 vs 80/80.
  The reverse direction was not pre-registered, so it is reported descriptively only.
- Cone-family cells at 5% also drop: eim/eim 18/20 and eim/eim-eif 19/20. Under v1 (h4-v3-loss5) they were 20/20.

**New failure mode (open bug, v2 under loss).**
- In v4 at 5% loss, QUIC has 17 two-sided disagreements over 320 attempts. In h4-v3-loss5 under v1 it had 1 over 140.
- In a disagreement, one side reports success and the other reports `connection lost` on a connection it had committed to: "dialed after HELLO: connection lost" 9 times, "dialed: connection lost" 6 times, against once under v1.
- The failing side then falls back to the relay, but the other side never joins it, so the attempt ends with no connection at all (`relay-failed`).
- Example: `quic-multi_eim-eif-edm_n5n3` attempt 2.
  - H (node 5) keeps the accepted connection at 735 ms.
  - L (node 3) loses its committed dial at 876 ms, then reports "relay dial still pending at deadline".
- **Hypothesis, untested:** closing the loser (LOSER_GRACE) or a lost HELLO/close under loss tears down the connection the other side kept. Alternatively, the two sides commit to different connections when a HELLO is lost.
- TCP is unaffected (80/80).
- **Pre-registration consequence.** The plan called any EIM-family regression blocking for *adopting* v2. EIM-family is 57/60 under v4 vs 60/60 under v1 at 5% (two-sided Fisher p ≈ 0.24), so it is not significant. The mechanism, however, is a real protocol bug.
- **Decision:**
  - v2 stays merged; it fixes a deterministic 0/20 failure.
  - The loss bug is an open issue for M100, to be fixed and re-run after the presentation.
  - It does not touch the quick-core sweep, which runs with no NAT and no punching.
  - H4 statements at 5% loss must carry this caveat.

**Timing observations.**
- TCP pairs where the EDM node has the higher id connect in 281.7 ms (3.5 RTT), against 201.7 ms (2.5 RTT) when the EDM node has the lower id. That is one extra RTT on the v2 adopt path.
- QUIC takes 121.6 ms in both orders.

**Contention check (review note).**
- Commits cbabbba and 3686285, with their unpinned clippy hook, overlapped the first h4-v4-loss0 cells, which are TCP.
- Those cells (n3n1, n1n3, n1n2) have the same success counts and time distributions as later TCP cells: p50 201.6–201.7 ms, p99 234–235 ms, the same as eim/eim-adf at the end of the TCP block. There is no sign of contention, so the cells are not marked.

**M75 gate.** At 3686285 + docs (crates unchanged since 53a0bd9): `cargo test --workspace` gives 142 passed, 0 failed; clippy `-D warnings` exits 0; the analysis pytest gives 3 passed.

## 2026-11-29: Quick core sweep results (180/180 valid)

- **Run.** `results/quick-core`, chain status all EXIT 0 (07:38 to 14:13Z). Provenance: HEAD 5857454, clean, the 53a0bd9 build. `tcp_cubic.hystart=0` both at launch and at the end, so HyStart was off for the TCP arm (THREATS #28 addressed for this sweep). There are no INVALID runs, and CPU peaks are ≤ 0.05 in the samples checked.
- **On-time, H1 and H2.**
  - **H2 is supported at every RTT.** At 0% loss every paired difference is exactly 0, with the CI inside ±2 pp.
  - **H1 ("higher") holds in only two cells:**
    - RTT 80 / 5%: QUIC-multi − TCP = +79.0 pp [70.4, 87.7];
    - RTT 160 / 2%: +12.8 pp [1.6, 28.1].
  - In every other loss cell the gap is 0. That covers RTT 20 at all losses, RTT 80 up to 3.5%, and RTT 160 at 3.5% and 5%, where every arm is below 5% on time.
  - **H1 "grows with loss and RTT" is not supported.** The gap is non-monotone: it appears in a band just before the throughput cliff, and the cliff moves to lower loss as RTT grows. The pre-registered OLS slope test is not meaningful on this shape and is not reported as support.
- **H3 is rejected again.**
  - QUIC-single − TCP = +79.0 at 80/5%, the same as multi.
  - At 160/2% it is +40.4 [14.9, 65.8], larger than multi's +12.8.
  - So the advantage does not come from removing HoL blocking. This extends the mini-sweep finding (multi < single at 1200k/2%) to the RTT axis.
- **HyStart check.** TCP at 80/5% is 0.210 here with HyStart off, against 0.231 in the mini-sweep with HyStart on (different binary, n = 5 vs 10). HyStart does not explain TCP's collapse.
- **Latency (M5b, steady state, 2% loss).** Median chunk arrival delay, in seconds:

  | RTT | QUIC-multi | QUIC-single | TCP |
  |---|---|---|---|
  | 20 ms | 0.41 | 0.41 | 0.45 |
  | 80 ms | 0.72 | 0.73 | 1.11 |
  | 160 ms | 3.19 | 3.03 | 5.90 |

  At 80 ms, where on-time is tied at 1.0, QUIC still delivers chunks ~35% sooner (p95: 1.31 s vs 2.18 s).
- **Not done.** No mechanism analysis yet. The candidates are loss recovery (quinn vs Linux RACK/TLP), pacing (quinn and Linux TCP pace differently; not yet measured) and the uplink-drop asymmetry (THREATS #27). Bursty loss, BBR and larger N are also not run. n = 5 per cell.
