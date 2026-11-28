# Pre-M75 methodology review (HEAD 66a2a9f)

Scope: code and docs only. No netlab data exists yet. `cargo test --workspace` passes (all green). DESIGN §1 is byte-identical to 295aa45: all later DESIGN hunks start at line 95 or below.

## Blocking issues

**B1. The manifest does not record what DESIGN §10 requires, and the sysctl readback comes from the wrong namespace.** `manifest.rs:388-391` reads `tcp_congestion_control` and `tcp_slow_start_after_idle` from the harness's own netns, not from each `p2ps-n<i>`. The loopback manifest shows `tcp_slow_start_after_idle_host: "1"`. Several other required fields are missing: the netem/tbf command lines, measured RTT and loss, quinn IW/MTU/stream limits, the effective `SO_SNDBUF`/`SO_RCVBUF` (Linux doubles the requested value; quinn's `send_window` is not doubled), the offload state, and the ECN readback.
*Fix-it:* the manifest has a per-node map containing the sysctl values read with `ip netns exec p2ps-n<i> sysctl`, the getsockopt-read effective buffer sizes, the exact `tc qdisc show` output for every port, the `ethtool -k` state, and the full quinn TransportConfig. A run is INVALID if any node reads back CC≠cubic, ssai≠0 or ecn≠0.

**B2. The stream-priority confound is not controlled in the mini-sweep.** QUIC-multi sets chunk priority to `−seq` (`quic.rs:254`, `peer/lib.rs:415`). The control stream keeps quinn's default priority 0, so in QUIC-multi control strictly preempts data and lower seqs preempt chunks already queued. TCP and QUIC-single are FIFO. A QUIC-multi win therefore mixes HoL removal with EDF and control-over-data prioritisation, and H1/H3 attribute the whole gap to HoL. `configs/sweeps/mini.toml:4` omits `quic-multi-rr`, and even that arm still gives control and data equal priority.
*Fix-it:* add `quic-multi-rr` to the mini-sweep arms and report (multi − multi-rr) alongside (multi − single). Add a THREATS entry stating that QUIC-multi = multiplexing + prioritisation.

**B3. The run is too short to resolve the H2 margin.** `stream_s=30` (`base-netlab.toml:7`) with warmup 5 s and joins at t0+1..3 s gives about 23 counted seqs per peer (`metrics.py:130`). That is a granularity of 4.3 pp per peer, against a ±2 pp equivalence margin, with only 5 seeds.
*Fix-it:* before running, write a JOURNAL precision calculation. Then set `stream_s` (≥120 suggested) so that the expected half-width of the paired-diff CI at 0% loss is ≤ 2 pp, or explicitly label the mini-sweep as unable to test H2.

**B4. The netlab shaping and loss check are unvalidated.** `LossCheck` (`manifest.rs:486-508`) is **implemented**, contrary to the brief. But it only re-measures netem's own RNG; it is not an end-to-end path measurement. It also depends on the unverified assumption that tbf child drops are counted in the parent netem `dropped` counter (`:491`), and its denominator `sent+drop` omits tbf-dropped packets, so link loss is slightly overestimated. `verify.sh:5` checks one pair with ICMP, which gives round-trip loss ≈ 2p (not p), and records nothing.
*Fix-it:* on first boot, a bring-up log in JOURNAL shows: (a) for a 0/2/5% × random/GE matrix, iperf/UDP probe one-way loss within ±10% relative of p, plus GE mean burst length ≈ 4 measured from the probe sequence numbers; (b) min RTT within ±2 ms of the configured value; (c) the tbf-drop accounting confirmed or fixed, with the denominator including tbf drops; (d) verify.sh converting round-trip loss to one-way loss and writing to the manifest per cell.

**B5. The tbf queue makes "configured RTT" fiction.** `shape.sh:24` sets `tbf ... latency 500ms`, so a 4 Mbps peer uplink can add up to 500 ms of queueing (about 250 KB). That is more than 6× the 80 ms cell RTT, and arm-dependent: Linux TCP without fq bursts into it, while quinn paces. Tail drops land in tbf and are excluded from the loss check.
*Fix-it:* either size tbf latency to about 1 BDP at the cell RTT (≤ 100 ms) and justify it in DESIGN §9, or keep 500 ms but log per-run tbf drops and backlog per arm and add a THREATS entry. In both cases report the per-arm tbf drop rate next to M1.

## Non-blocking issues

- **N1. MTU asymmetry** (`lib.rs:426`). With `initial_mtu=1452`, the IP packet is 1480 B and carries about 1415 B of stream payload. TCP carries about 1446 B per 1500 B packet. QUIC therefore sends about 2-3% more packets, and so takes more loss events per chunk. *Fix:* use 1472, or document the asymmetry in THREATS.
- **N2. `sent_ns` is stamped at enqueue, not at write** (`peer/lib.rs:408,534`; HAVE `:320`). This is identical across arms. M7 therefore includes app-queue plus transport-buffer wait. Document it in DESIGN §6.
- **N3. Metric drift from DESIGN §8.** M7 includes `have` (`metrics.py:109`), whereas DESIGN lists BUFFERMAP and REQUEST only. M8 omits chunk framing bytes and source-side control (`:147,67`). The M5 denominator uses the run_end or end-of-stream stall time, not t_end (`:150-152`). M6 is not implemented. *Fix:* reconcile DESIGN with the code via an architect JOURNAL entry.
- **N4. Request window semantics differ from DESIGN §7.** The code uses `[play_pos+1, min(newest, lo+W−1)]` (`peer/lib.rs:493`); DESIGN says "W behind newest". Update the doc.
- **N5. M9 mixes initiator and acceptor handshake times.** The acceptor clocks differ (TCP starts after the 3WHS, `tcp.rs:361`; QUIC starts at Incoming). *Fix:* report initiator-only values.
- **N6. Statistics gaps.** The percentile bootstrap at n=5 has only 126 distinct resamples and undercovers. Wilcoxon, the (multi − single) contrast and the H3 25% rule are not implemented (`plots.py:69-77`).
- **N7. Arm order is fixed** within each seed (`config.rs:282`). Rotate it per seed (a Latin square).
- **N8. CPU is checked at host level only** (500 ms samples). Saturation of a single node's 2-thread runtime is invisible. Record per-child rusage.
- **N9. Offloads.** DESIGN §5 says "GSO/GRO default on", but `up.sh:39` disables all device offloads, and `|| true` hides failures. Reconcile the doc and record the actual state. Also, DESIGN §5 line 99 has a duplicated cell.
- **N10. THREATS is incomplete.** Missing entries: B2, B5, N1, N2, run-length granularity, fixed arm order, and the app writer `Mutex` serialising ctrl behind a whole 150 KB chunk write in TCP and QUIC-single (`tcp.rs:408`, `quic.rs:229`). The last one is a legitimate single-bytestream HoL effect, but it should be stated as part of the measured construct.

## Verified OK

- **Peer code is transport-agnostic.** The only `TransportKind` branch outside p2ps-transport is the dispatch at `harness/main.rs:94-99` plus config parsing.
- **TLS parity.** One provider (ring) with a single suite, TLS13_AES_128_GCM_SHA256. Both arms restrict to TLS 1.3, disable tickets, resumption and 0-RTT, and use the same ALPN (`tls.rs`, `common.rs:13`).
- **QUIC-single framing** is byte-identical to TCP: the same `write_frame`/`encode_vec` on one ordered stream (`quic.rs:251`, `tcp.rs:409`). The receive path is the same `pump` and the same bounded inbox (256) for every arm. QUIC-multi differs only in per-stream pump tasks feeding that same inbox (`quic.rs:236-240`).
- **CC parity.** Cubic with IW 14480 B in quinn (`quic.rs:62-67`), and cubic, ssai=0, ecn=0 set in every node netns (`up.sh:35`). PMTUD is off and min_mtu equals initial_mtu.
- **Buffer requests** are equal: 4 MiB requested on both sides. Host `rmem_max`/`wmem_max` = 4 MiB, so no clamping occurs (effective values still need recording, see B1). TCP_NODELAY is set on both the dial and accept paths.
- **Shaping maths.** The R/4 delay per qdisc and `p_link = 1−sqrt(1−p)` give per-direction loss p. The GE parameters `p = pl·r/(1−pl)`, r = 25%, 1−h = 100%, 1−k = 0% give mean loss pl and mean burst 4. Qdiscs live only in the socket-free `p2ps-m<i>`. Sysctls are applied where the sockets live.
- **Clocks and on-time metric.** One CLOCK_MONOTONIC is shared across netns. The rx timestamp is taken at frame completion, before app queues (`peer/lib.rs:257`). M1 uses `rx ≤ pub+Δ+slack`, S_p uses warmup 5 s and `pub ≤ t_end−Δ`, and the run value is the mean over peers (`metrics.py:130-132`). This matches DESIGN. M2, M3 and M4 match.
- **Pairing.** Graph, join times, chunk trace and per-node seeds derive from the run seed only (`main.rs:118-134`, `config.rs:193`). Arms run back-to-back per (seed, cell), and diffs are paired on (cell, seed).
- **INVALID handling.** The CPU > 80%, crash/exit≠0, missing-log/no-run_end and loopback checks exist. INVALID runs are kept in `runs.csv` and excluded from the summary.
