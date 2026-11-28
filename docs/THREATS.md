# Threats to validity

Each threat below gives its mitigation and the residual risk that remains after it. Update this file whenever a new threat is found, and add a JOURNAL entry.

## Internal validity
1. **Kernel TCP vs userspace QUIC.**
   - *The threat:* the two stacks differ in more than multiplexing. Loss recovery (RACK-TLP and PRR in Linux, RFC 9002 in quinn), pacing, HyStart, ACK frequency, GSO and CPU cost all differ.
   - *Mitigation:* the **QUIC-single** ablation (H3) is the main control. QUIC-multi vs QUIC-single shares the whole stack and differs only in stream use.
   - *Residual:* TCP vs QUIC-single differences are stack effects. They are reported as such and not attributed to HoL.
2. **Congestion-control parity.** Both stacks are set to Cubic, but the two Cubic implementations are not identical. Known differences: quinn always paces and Linux TCP does not (without fq); quinn's cubic epoch keeps running through idle periods; loss recovery differs (RACK-TLP vs RFC 9002). QUIC-single shares all of these with QUIC-multi, so the H3 contrast is unaffected; only the TCP-vs-QUIC-single gap absorbs them. A BBR sensitivity sweep is run if feasible. The initial window and slow-start-after-idle settings are aligned and recorded.
3. **Single-host emulation and CPU contention.**
   - *The threat:* all nodes share 16 cores. Userspace QUIC and TLS cost more CPU, and saturation would masquerade as network loss.
   - *Mitigation:* per-run CPU is recorded, and any run above 80% is INVALID. Runs execute serially.
   - *Residual:* scheduler jitter, below what netem resolves.
4. **netem artefacts.** Jitter causes reordering, so it is off by default. Qdiscs placed in the sender's own netns would let kernel TCP sense local drops and backpressure (TSQ, local congestion signals) that UDP/QUIC cannot. All netem and tbf qdiscs therefore sit in socket-free access netns (`p2ps-m<i>`), so both transports see identical, purely in-network loss and queueing. Measured loss is checked against the configured value in every run.
5. **netem loss pattern pairing is approximate.** netem is seeded per qdisc from the run seed (kernel 6.18 supports `seed`), so paired arms draw the same loss PRNG stream per qdisc. The arms send different packet sequences, though, so the same draw sequence hits different packets. Pairing reduces variance but does not equalise exact losses; more repetitions compensate.
6. **Application parameter choices.**
   - `max_inflight_per_neighbor`, `req_timeout`, Δ and the scheduler all shape how much HoL can matter. With 1 in flight there is no inter-chunk HoL at all.
   - *Mitigation:* these are swept in secondary sweeps. The defaults are fixed before the data is seen (DESIGN §7).
7. **Intra-chunk HoL persists in QUIC-multi.** A 150 KB chunk is about 100 packets on one stream, so loss still blocks within a chunk. QUIC-multi removes only *inter-chunk* HoL. The study therefore measures the benefit at chunk granularity; finer granularity (per-frame streams, as in MoQ) is future work.

## External validity
8. **Synthetic video.** Lognormal chunk sizes stand in for real GOP structure. A validation run uses an ffmpeg-segmented real clip.
9. **Scale.** N ≤ 50 on one host, against thousands of peers in real deployments. Overlay depth is small, so hop amplification (M5b) is measured only up to the depths that occur.
10. **Loss models.** Random and Gilbert–Elliott loss approximate, but do not reproduce, real wireless or bufferbloat behaviour. Queueing delay is produced only by tbf queues. M125 (geo-distributed VMs) partly addresses this.
11. **NAT emulation.** Linux conntrack NATs are not consumer CPE: they differ in timeouts, port allocation, and hairpinning. Results for H4 are about RFC 4787 classes, not about device populations. Trautwein et al. give in-the-wild data to compare against.

## Construct validity
12. **On-time ratio uses a fixed lag Δ.** Real players adapt their latency instead. Stall-based metrics (M4, M5) are reported alongside to cover adaptive behaviour.
13. **Overhead is measured at the application layer.** Transport header overhead is reported separately from interface counters.

## Statistical conclusion validity
14. **The budget session uses only 5 repetitions per cell.** Those CIs are wide, so mini-sweep results are exploratory. Confirmatory claims for H1–H3 need the full sweep with ≥ 10 repetitions.
15. **Multiple comparisons across many cells.** Results are reported as effect sizes with CIs rather than counts of significant cells. The H1 trend test uses a single regression.
16. **Prioritisation confounded with multiplexing** (review m75-pre B2). QUIC-multi gives chunk streams deadline priority and lets the control stream preempt data. TCP and QUIC-single are strictly FIFO. *Mitigation:* QUIC-multi-RR (equal priority for all streams) is in the mini-sweep. Results report `multi − rr` (the effect of priority) separately from `rr − single` (the effect of multiplexing alone).
17. **Bottleneck queue size interacts with pacing** (B5). Unpaced Linux TCP bursts into the tbf queue, while quinn paces. tbf latency is capped at 100 ms, and tbf drops are recorded per run.
