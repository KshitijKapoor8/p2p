# Talk outline: 9 minutes, Tuesday

Every number here comes from `results/` via `analysis/`. All figures are in `analysis/out/slides/`:
- data figures: `uv run --project analysis analysis/slides.py`;
- the two diagrams: `uv run --project analysis analysis/diagrams.py`.

## Deck at a glance

| # | Slide | Time | Visual | One-line headline |
|---|-------|------|--------|-------------------|
| 1 | Title and question | 0:30 | none | Does QUIC's stream multiplexing help P2P live streaming? |
| 2 | Head-of-line blocking | 1:00 | `0a_hol_blocking.png` | In TCP one lost packet stalls later chunks; with QUIC streams it shouldn't |
| 3 | Hypotheses | 0:40 | none (4 bullets) | Fixed before any data; H3 is the control that tests *why* |
| 4 | What I built | 1:00 | `0b_system.png` | A real 10-peer swarm, four transports, one shared codebase |
| 5 | Making it fair | 0:50 | none (6 bullets) | Same congestion control, same TLS, same buffers, paired seeds |
| 6 | Result 1: loss | 1:15 | `4_ablation_by_bitrate.png` (left) | At 5% loss: QUIC 100%, TCP 23% on time |
| 7 | Result 2: ablation | 1:15 | `4_ablation_by_bitrate.png` (right) | QUIC with *one* stream wins too, so it isn't multiplexing (H3 rejected) |
| 8 | Result 3: RTT | 0:50 | `1_ontime_vs_loss_by_rtt.png` (+ `3_arrival_latency_cdf.png`) | QUIC helps in a band just before the cliff, and delivers ~35% sooner |
| 9 | Result 4: NAT traversal | 0:50 | `5_nat_traversal.png`, `6_punch_time.png` | NAT type decides success, not transport; QUIC connects 1.5 RTT faster |
| 10 | Caveats and takeaways | 0:50 | none (3 takeaways) | QUIC helps a lot, but not for the textbook reason |

The times add up to exactly 9:00, so there is no slack. If you run long, cut the latency CDF on slide 8 and the punch-time figure on slide 9 first.

## Slide text (paste-ready)

Short bullets for the slides themselves. The detailed numbers and what to say are in the per-slide sections below.

**1. Does QUIC's stream multiplexing help P2P live streaming?**
- Mesh P2P live streaming: every viewer downloads and uploads at once
- Question: how much does a QUIC stream per chunk improve on-time playback vs TCP?
- And how do packet loss and round-trip time change that?

**2. Why it might matter: head-of-line blocking** (`0a_hol_blocking.png`)
- TCP delivers bytes strictly in order: one lost packet stalls every later chunk
- QUIC with a stream per chunk: a loss only delays its own chunk
- Live video has deadlines, so a stalled chunk can miss playback

**3. Hypotheses (fixed before any data)**
- H1: Under loss, QUIC per-chunk beats TCP, and the gap grows with loss and RTT
- H2: With no loss, they are indistinguishable
- H3: The gain comes from per-chunk streams, so single-stream QUIC ≈ TCP (the control)
- H4: NAT type decides hole-punching success; TCP punches less reliably

**4. What I built** (`0b_system.png`)
- Rust mesh-pull overlay: 10 peers, 4 neighbours, 1 s chunks, 6 s deadline
- 4 transports behind one interface: QUIC per chunk, QUIC round-robin, QUIC one stream, TCP + TLS 1.3
- NAT traversal: rendezvous, hole punching for both transports, relay fallback
- Linux-namespace testbed: delay, random loss, 4/20 Mbit/s links, 4 NAT types

**5. Making it fair**
- Same congestion control (Cubic) and the same TLS 1.3 cipher suite
- TCP_NODELAY on; equal 4 MB buffers
- Identical peer and scheduler code; only the transport changes
- Paired runs: same seed ⇒ same graph, joins and loss pattern
- Warm-up excluded; connection setup reported separately

**6. Result 1: loss** (`4_ablation_by_bitrate.png`, left; RTT 80 ms, 10 runs per point)
- 0% and 2% loss: every arm plays 100% on time (H2 ✓)
- 5% loss: QUIC 100% vs TCP 23%
- But single-stream QUIC is just as good…

**7. Result 2: the surprise** (`4_ablation_by_bitrate.png`, right; 1.2 Mbit/s, 2% loss)
- QUIC, one stream: 62% on time
- QUIC, stream per chunk: 27%
- TCP: 18%
- ⇒ The advantage is not from per-chunk streams (H3 rejected)
- It is likely from QUIC's loss recovery and sending behaviour; not yet isolated

**8. Result 3: RTT** (`1_ontime_vs_loss_by_rtt.png`; 180 runs, all valid)
- 20 ms: everyone 100% on time, even at 5% loss
- 80 ms, 5% loss: QUIC 100% vs TCP 21%
- 160 ms, 2% loss: QUIC one stream 73%, per chunk 45%, TCP 32%
- Past the cliff (160 ms, ≥3.5% loss): everyone fails
- Even when tied, QUIC chunks arrive ~35% sooner (0.72 s vs 1.11 s median)

**9. Result 4: NAT traversal** (`5_nat_traversal.png`, `6_punch_time.png`)
- NAT type decides success, not the transport: TCP = QUIC (H4's "TCP worse" not supported)
- Symmetric NAT + port-restricted: direct fails for both; the relay rescues every attempt
- QUIC connects in 1–1.5 RTT vs TCP's 2.5 RTT
- Testing found a tie-break bug (success depended on peer id); fixed

**10. Takeaways**
- QUIC beats TCP in a band just before the network breaks: 100% vs 21% at 80 ms and 5% loss
- Not because of per-chunk streams: single-stream QUIC does as well or better
- QUIC also connects through NATs faster; success rates are the same
- Caveats: emulated network, 10 peers, random loss only, one QUIC stack (quinn)
- Next: isolate the mechanism (loss recovery, BBR), bursty loss, larger swarms

---

---

### 1. Title and question (0:30)
**On slide:** "Does QUIC's stream multiplexing help P2P live streaming?" Below it, the research question in one line: how much does a QUIC stream per chunk improve on-time playback vs TCP in a mesh P2P overlay, and how do loss and RTT change that?

**Say:** "Live-streaming swarms send video between viewers. Every peer is downloading and uploading at once, over lossy home links. QUIC was designed partly to fix one specific TCP problem. I wanted to measure whether that fix actually matters here."

### 2. Why it might matter: head-of-line blocking (1:00)
**Figure:** `analysis/out/slides/0a_hol_blocking.png`.
- **TCP:** chunks 5, 6, 7 travel in one ordered byte stream. One lost packet in chunk 5 holds back 6 and 7 until it is retransmitted.
- **QUIC, stream per chunk:** each chunk has its own stream, so a loss in chunk 5 only delays chunk 5.

**Say:** "That's head-of-line blocking. In live streaming each chunk has a deadline, so a chunk stuck behind someone else's lost packet can miss its deadline even though its own data arrived. The prediction is that QUIC should help more as loss and round-trip time go up."

### 3. Hypotheses (0:40)
**On slide:** the hypotheses, fixed before any data was collected.
- **H1:** Under loss, QUIC with a stream per chunk beats TCP on on-time ratio, and the gap grows with loss and RTT.
- **H2:** At 0% loss they are indistinguishable.
- **H3:** The gain comes from removing head-of-line blocking, so QUIC over a *single* stream should look like TCP. This is the control.
- **H4:** NAT hole-punching success depends on NAT type, and TCP punches less reliably than UDP.

**Say:** "H3 is the important one. It separates 'QUIC helps' from 'multiplexing is why QUIC helps'."

### 4. What I built (1:00)
**Figure:** `analysis/out/slides/0b_system.png`. It already shows most of these bullets, so keep the slide text short:
- A Rust mesh-pull overlay. 1-second chunks, a 6 s playout deadline, and a deadline-first scheduler that also favours rare chunks.
- Four transport arms, all behind one interface:
  - QUIC with a stream per chunk;
  - QUIC stream per chunk with round-robin sending;
  - QUIC with one stream;
  - TCP + TLS 1.3.
- NAT traversal: a rendezvous server, simultaneous-open hole punching for both transports, and a relay fallback.
- The testbed is Linux network namespaces:
  - netem adds delay and random loss;
  - access links are capped at 4 Mbit/s up and 20 Mbit/s down;
  - nftables emulates four NAT behaviours.

**Say:** "Each run is a real 10-peer swarm on one machine, streaming for two minutes. Every run is logged, and invalid runs are flagged, not deleted."

### 5. Making it fair (0:50)
**On slide:**
- Same congestion control on both (Cubic).
- Same TLS 1.3 cipher suite, with no resumption or 0-RTT.
- TCP_NODELAY on. Socket and flow-control buffers are equal (4 MB).
- The peer and scheduler code is identical; only the transport changes.
- Runs are paired: the same seed gives the same overlay graph, the same join times and the same loss pattern.
- The first 5 s of warm-up is excluded. Connection setup is reported separately.

**Say:** "Most QUIC-vs-TCP comparisons are really comparisons of two whole stacks. I held everything I could constant, and I'll come back to what I couldn't."

### 6. Result 1: loss (1:15)
**Figure:** `analysis/out/slides/4_ablation_by_bitrate.png`, left panel (600 kbps).

**Numbers** (RTT 80 ms, 10 seeds, 95% CI):
- 0% and 2% loss: every arm plays 100% of chunks on time. This supports H2: no gap without loss.
- 5% loss:
  - QUIC stream per chunk: 100%.
  - QUIC one stream: 100%.
  - TCP: 23% [15%, 32%].

**Say:** "At 5% loss TCP collapses and QUIC doesn't. That's a 77-point gap. So far that matches H1. But look at the green line, QUIC with *one* stream: it's just as good."

### 7. Result 2: the ablation surprise (1:15)
**Figure:** the same figure, right panel (1200 kbps, closer to link capacity).

**Numbers** at 2% loss:
| Arm | On time |
|-----|---------|
| QUIC, one stream | 62% |
| QUIC, stream per chunk | 27% |
| TCP | 18% |
| QUIC, per chunk, round-robin | 12% |

At 5% loss every arm is near 0%: the link is simply overloaded.

**Say:**
- "This is the main finding, and it goes against H3."
- "QUIC over a single ordered stream, which has exactly TCP's head-of-line blocking, beats TCP. Sometimes it also beats QUIC with a stream per chunk."
- "So in this system QUIC's advantage does *not* come from removing head-of-line blocking. It comes from something else in the QUIC stack."
- "Likely candidates are loss recovery and sending behaviour: quinn's QUIC and Linux TCP differ in how they detect losses and grow the congestion window."
- "One clue: QUIC loses about 2.5% of packets at the upload bottleneck, against 1.4% for TCP. It is pushing harder."
- "I haven't isolated the mechanism yet, and I'm not claiming one."

### 8. Result 3: RTT (0:50)
**Figures:** `1_ontime_vs_loss_by_rtt.png` is the main one. `3_arrival_latency_cdf.png` is optional, if time allows.

**Numbers** (600 kbps, 5 seeds per cell, all 180 runs valid, HyStart off):
- **RTT 20 ms:** every arm plays 100% on time at every loss level up to 5%.
- **RTT 80 ms:** every arm is at 100% up to 3.5% loss. At 5%, TCP plays 21% [12%, 30%] and both QUIC arms 100%. QUIC − TCP is +79 points [70, 88]. This is the same as the trial run (23%), which had HyStart on, so HyStart is not the cause.
- **RTT 160 ms:** everything degrades earlier. At 2% loss:
  - QUIC one stream: 73%;
  - QUIC stream per chunk: 45%;
  - TCP: 32%.
  The gaps vs TCP are +40 [15, 66] and +13 [2, 28] points. At 3.5% and 5%, every arm is below 5%.
- **Latency, even where on-time ties:** at RTT 80 and 2% loss all arms are at 100%, but the median chunk arrives 0.72 s after publish with QUIC and 1.11 s with TCP. The 95th percentiles are 1.3 s and 2.2 s.

**Say:**
- "Higher RTT moves the cliff to lower loss rates for everyone."
- "QUIC's advantage shows up in a band just before the cliff. At low RTT nobody struggles; far past the cliff, everybody fails."
- "Single-stream QUIC is again at least as good as stream-per-chunk at every RTT."
- "And even when on-time playback is tied, QUIC delivers chunks about 35% sooner."

### 9. Result 4: NAT traversal (0:50)
**Figures:** `5_nat_traversal.png` and `6_punch_time.png`.

**Numbers:**
- Cone NATs, and a symmetric NAT paired with a full-cone or address-filtering NAT: direct punching succeeds 20/20 per direction for **both** TCP and QUIC.
- Symmetric paired with a port-restricted cone, and symmetric↔symmetric: 0/20 for both transports. The relay rescues every attempt at 0% loss.
- H4's "TCP punches less often" is **not supported**: one-sided Fisher p = 1 in every NAT class.
- Connection setup including TLS, at RTT 80 ms:
  - QUIC: 82 ms (1.0 RTT) between cone NATs, 122 ms (1.5 RTT) with a symmetric NAT.
  - TCP: 202 ms (2.5 RTT).
- **The testing caught a protocol bug.** Under the old rule, when both peers connect at once, one of them must keep one connection and drop the other (the "tie-break"). That rule made a symmetric NAT paired with a full-cone or address-filtering NAT fail 0/20 whenever the symmetric side happened to have the higher peer id. The fixed rule (v2) gives 20/20 in both id orders at 0% loss, so success no longer depends on id order (Fisher p = 1).
- **Open issue, if asked:** at 5% loss the v2 rule sometimes ends with the two sides disagreeing. QUIC cone↔symmetric drops to 69/80 vs TCP's 80/80. The cause is still being investigated.

**Say:** "NAT type decides success, not the transport. QUIC's real win here is setup time: about one and a half fewer round trips."

### 10. Caveats and takeaways (0:50)
**On slide, caveats:**
- An emulated network with 10 peers and random loss only (no bursty loss yet).
- One QUIC stack (quinn) vs one TCP stack (Linux). "QUIC" here means quinn.
- HyStart: Linux TCP has it and quinn doesn't. It was off for the RTT sweep (recorded) and on for the trial runs; the TCP result at 80 ms and 5% loss was the same either way (21% vs 23%).
- 5–10 seeds per cell.

**On slide, takeaways:**
1. QUIC beats TCP in a band of loss × RTT just before the network's breaking point. At 80 ms and 5% loss it plays 100% vs 21% on time. At 160 ms and 2% loss it is +13 to +40 points. Even when both play everything, QUIC delivers chunks sooner.
2. The gain is **not** from per-chunk streams. A single QUIC stream does as well or better at every RTT, so head-of-line blocking isn't the bottleneck here (H3 rejected). The gap doesn't grow steadily with loss and RTT either: it peaks, then vanishes when everything fails (H1 only partly supported).
3. QUIC sets up connections through NATs about 1.5 RTT faster, and NAT traversal succeeds or fails the same way for both.

**Future work:** isolate the mechanism (swap loss-recovery settings, use BBR on both), bursty loss, larger swarms.

**Say:** "The headline isn't 'multiplexing fixes streaming'. It's 'QUIC helps a lot, for a different reason than the textbook one'. That's the next thing to pin down."

---

## Backup slides (only if asked)
- Fairness details: buffers, cipher suite, `TCP_NODELAY`, paired seeds.
- Bottleneck drops by direction: all drops happen on uplinks; downlinks show 0.00%.
- The methodology review process: adversarial review before each milestone, and the corrections it forced.
