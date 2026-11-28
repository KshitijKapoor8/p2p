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
18. **Packet size** (review N1). QUIC now uses 1472 B UDP payloads, i.e. full 1500 B IP packets, the same as TCP. QUIC's per-packet overhead (short header plus 16 B AEAD tag) still leaves about 1.5% less payload per packet than TCP, so QUIC sends slightly more packets per chunk and sees proportionally more loss events.
19. **Single-bytestream writer serialisation is part of the construct** (review N10). On TCP and QUIC-single, a control message queued behind a 150 KB chunk write waits for the whole write (transport writer mutex). This is real single-bytestream HoL at the sender and is deliberately included in what H1/H3 measure. M7 quantifies it.
20. **Run-length granularity** (review B3). Each run contributes about 106 counted chunks per peer at 120 s. Per-peer on-time resolution is therefore about 1 pp, and the run mean (over 10 peers) is the unit of analysis.
21. **Arm order** (review N7). Within a seed, arms run back-to-back in an order that rotates per seed, so slow drift (thermal, background load) does not systematically favour one arm.
22. **NAT reaction to unsolicited packets.** Emulated NATs silently drop unsolicited inbound packets. Real NATs that answer an early SYN with RST or ICMP can break TCP simultaneous open while leaving UDP punching intact. H4's TCP-vs-UDP comparison holds only for silent-drop NATs. The TCP punch also depends on our TLS-role rule (lower id = client, IP fallback for remapped ports); a remapped SYN without that fallback deadlocks the TLS handshake.
23. **Split-TCP relay (NAT streaming runs).** The TCP relay splices two TCP connections, so loss recovery on each leg runs over about half the RTT. The QUIC UDP relay stays end-to-end. This favours TCP on relayed links, which is conservative for H1. Results are reported split by link method.
24. **UDP relay drops.** The QUIC arm's relay can drop datagrams under bursts that the qdisc loss check does not see. Any drop after pairing makes the run INVALID.
25. **Endpoint-per-link in NAT runs** versus endpoint-per-node in flat runs: socket buffers differ in how they are shared. NAT and flat cells are never pooled.
26. **Shared test PKI.** Every node, the rendezvous included, has the same cert and key, so a malicious rendezvous could MITM. This does not affect the measurements.
27. **Arm-dependent bottleneck drops.** At 0% configured loss, QUIC arms see 2–3× TCP's tbf drop rate, which is self-induced loss from more aggressive queue filling. "0% loss" cells are therefore not loss-free for QUIC. Every M1 result is reported with per-arm tbf drop rates.
28. **HyStart asymmetry.** Linux Cubic uses HyStart (enabled host-wide), but quinn 0.11.19's Cubic has none. Slow-start exit differs, which plausibly causes threat #27 and QUIC's higher bulk goodput. Mitigation: disable HyStart host-wide for the core sweep, needing real root (`/sys/module/tcp_cubic/parameters/hystart = 0`), and run a paired on/off sensitivity check. Record the value in manifests.
29. **Punch protocol shapes H4.** Which NAT pairs "punch" depends on our tie-break, not only on NAT behaviour. Tie-break v1 (before 2026-11-28) found a direct path toward an EDM peer only when the EDM side had the lower id. v2 is id-order independent, and H4 cells are run in both id orders. A residual asymmetry remains: an H→L-only path must deliver its HELLO by the deadline (plus up to `ADOPT_GRACE` = 250 ms of added latency, never added beyond `deadline − G`). A one-sided outcome remains possible when L commits within about 0.5 RTT of the deadline; it is counted as a disagreement. All arms run the same rule.
