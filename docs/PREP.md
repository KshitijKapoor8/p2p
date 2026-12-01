# Presentation prep: everything, explained simply

## Part 1: The basic ideas

**Live P2P streaming.** One computer, the *source*, makes a live video. Instead of sending it to everyone itself, it sends pieces to a few viewers, and the viewers pass pieces on to each other. Every viewer, a *peer*, downloads and uploads at the same time. In my setup:
- the video is cut into **1-second pieces called chunks**;
- there are **10 peers**, each connected to **4 neighbours**;
- peers ask neighbours for chunks they're missing. This is called "mesh-pull": a mesh of connections, and you pull what you need.

**The deadline.** It's live, so each chunk must arrive within **6 seconds** of being made, or it's too late to play. My main score is the **on-time ratio**: the percentage of chunks that arrived before their deadline. 100% means perfect playback; 20% means the video is mostly frozen.

**TCP vs QUIC.** Both are ways of sending data reliably over the internet.
- **TCP** is the old standard, built into the operating system. It is **one ordered pipe**: bytes come out in exactly the order they went in.
- **QUIC** is newer (it's what HTTP/3 uses). It runs on top of UDP and lives inside the application; I used a Rust library called **quinn**. Its key feature is **multiple independent streams inside one connection**, and it builds encryption into the handshake, so it connects faster.

**Head-of-line blocking: the textbook reason QUIC should win.** In TCP, if one packet is lost, everything sent after it waits until the lost packet is re-sent, even data that already arrived. That's like a single-lane road where one stalled car blocks everyone behind it. With QUIC, each chunk can get its own stream (its own lane), so a loss only delays that one chunk. For video with deadlines, this *should* matter.

**The two network conditions I varied:**
- **Packet loss:** the % of packets that just disappear (0%, 2%, 3.5%, 5%). Bad Wi-Fi or mobile might be 1–5%.
- **RTT (round-trip time):** how long a message takes to get there and back (20, 80, 160 ms). Same city is about 20 ms; across continents is about 160 ms.

## Part 1b: How the P2P system works (slide 4)
Think of each peer as running one loop, about 20 times a second:
1. **Know what the neighbours have.** Every 250 ms each neighbour sends a **buffer map**, a short list of the chunks it holds. When it gets a new chunk it also sends a quick **HAVE** message.
2. **Decide what's missing.** The peer looks at its **request window**: the next 10 chunks after the one playing now.
3. **Pick what to ask for first.** The **scheduler** decides:
   - **The 3 chunks about to play:** earliest deadline first. Get the urgent ones before they're late.
   - **Everything else:** rarest first, meaning the chunks the fewest neighbours have. This spreads rare chunks around, so no single peer becomes a bottleneck. (This is the same idea BitTorrent uses.)
4. **Ask someone.** It sends a REQUEST to the neighbour that has the chunk and the fewest pending requests, with at most 4 requests in flight per neighbour.
5. **Receive it, then share it.** The CHUNK arrives, the peer stores it, and it announces HAVE so neighbours can ask it for that chunk. **Every viewer is also an uploader. That's the "P2P" part.**
6. **If something goes wrong:** no reply within 3 s means ask a different neighbour. If a chunk is still missing when it's due, the video **stalls** until it arrives. Chunks are never skipped.

**Joining:** a **rendezvous server** gives each peer its neighbours, tells peers each other's addresses so they can hole-punch through home routers, and relays the traffic if punching fails. In the main experiment the neighbour graph is fixed by the seed, so every transport gets the identical graph.

**Why this design matters for the research:** steps 1–6 are the same code for every transport. Only *how the CHUNK in step 5 travels* changes: its own QUIC stream, one shared QUIC stream, or TCP. So any difference in results comes from the transport, not from the P2P logic.

**Design questions you might get:**
- **"Why pull instead of push?"** "With pull, each peer asks for exactly what it's missing, so there are no duplicates, and it adapts to which neighbours are fast. Push is faster when everything is stable but wastes bandwidth on duplicates. Pull is the standard for mesh streaming."
- **"Why a mesh instead of a tree?"** "In a tree, if one parent leaves or is slow, everyone below it loses the stream. In a mesh every peer has 4 neighbours, so it can get any chunk from whoever has it."
- **"Why mix deadline-first and rarest-first?"** "Deadline-first alone means everyone fetches the same urgent chunk from the same few peers. Rarest-first alone can let urgent chunks miss their deadline. The mix covers both: urgent first, then spread the rest."
- **"Is it real video?"** "No. The chunks are filler bytes with realistic sizes (600 or 1200 kbit/s), and playback is simulated: if a chunk is missing at its play time, that counts as a stall. For transport comparisons only the sizes and timing matter."

## Part 2: What I compared (the four "arms")
An *arm* is one version of the experiment.
1. **QUIC, stream per chunk:** the design being tested. Each chunk gets its own lane.
2. **QUIC, one stream:** **the control.** QUIC, but everything in one ordered lane, like TCP. It *has* head-of-line blocking.
3. **TCP + TLS 1.3:** the baseline.
4. **QUIC, stream per chunk, round-robin:** like #1, but it sends a little of each chunk in turn instead of finishing the most urgent chunk first. I only ran this in the smaller early sweep.

**Why the control matters.** If QUIC beats TCP, there are two possible reasons: "QUIC's lanes fixed head-of-line blocking", or "QUIC is just better at something else". Comparing #1 vs #2 separates the two. Both are QUIC; only the lanes differ.

## Part 3: The hypotheses (written down before collecting any data)
- **H1:** With packet loss, QUIC per-chunk beats TCP, and the gap gets bigger as loss and RTT increase.
- **H2:** With no loss, they perform the same.
- **H3:** The win comes from per-chunk streams, so single-stream QUIC should look like TCP.
- **H4:** Whether peers can connect through home routers depends on the router type, and TCP has a harder time than QUIC.

Writing them down first ("pre-registering") means I can't quietly change the question after seeing the answer.

## Part 4: How I built and tested it

**The software:** written in Rust. All the peer logic (what to request, from whom, when to play) is **the same code for every arm**. Only the transport plug-in changes.

**The test network: everything on one Linux machine.**
- **Network namespaces** make each peer behave like a separate computer with its own network.
- **netem** is a Linux tool that adds artificial delay and packet loss.
- **tbf** is a Linux tool that caps speed: 4 Mbit/s upload and 20 Mbit/s download, like home internet. The source gets 8 up.
- **nftables** imitates home routers (NATs) for the connection tests.
- **Why not the real internet?** It's not repeatable. Here I control the exact loss and delay, and I can run the exact same scenario for each arm.

**Making it fair**, so that only the transport differs:
- **Same congestion control (Cubic) on both.** Congestion control is the rule for "how fast should I send". Different rules would be an unfair comparison.
- **Same encryption** (TLS 1.3, same cipher). QUIC always encrypts, so TCP had to as well.
- **TCP_NODELAY on**, so TCP doesn't hold back small messages.
- **Equal buffer sizes** (4 MB).
- **Paired runs:** a "seed" is a number that fixes all the randomness. Same seed means the same neighbour graph, the same join times and the same loss pattern for every arm.
- **Warm-up excluded:** the first 5 seconds of startup aren't scored. Connection setup is measured separately.

**How much I ran:**
- **The main experiment** ran overnight: 3 arms × 4 loss levels × 3 RTTs × 5 seeds = **180 runs**, each a 2-minute stream. All 180 were valid.
- **An earlier smaller experiment** ran at RTT 80 ms with all four arms and two bitrates, 10 runs per point.

## Part 5: The results, and what they mean

**Result 1: Under heavy loss QUIC wins hugely, and with no loss everyone ties.** At 80 ms RTT:
- At 0–3.5% loss, every arm plays 100% on time, which supports **H2**.
- At 5% loss, **QUIC plays 100% and TCP 21%**: TCP's video is mostly frozen.

**Result 2: The surprise. Single-stream QUIC wins too.**
- Single-stream QUIC was as good as or *better than* per-chunk QUIC in every case.
- With a higher video bitrate (1.2 Mbit/s, 2% loss): **QUIC one stream 62%, QUIC per chunk 27%, TCP 18%, round-robin 12%**.
- So QUIC's advantage is **not** coming from per-chunk streams. **H3 is rejected.**
- Something else in QUIC is doing the work.

**Result 3: RTT moves the "cliff".**
- **20 ms:** nothing struggles; everyone is at 100%, even at 5% loss.
- **80 ms:** fine until 5% loss, where TCP collapses and QUIC doesn't.
- **160 ms:** problems start at 2% loss. QUIC one stream plays 73%, QUIC per chunk 45% and TCP 32%. At 3.5% loss and above, *everyone* fails (below 5%).
- **The picture:** QUIC's advantage appears in a **band just before the breaking point**. Before it, nobody needs help; far past it, nothing helps.
- That's why **H1 is only partly supported.** QUIC does win under loss, but the gap doesn't "grow steadily" with loss and RTT. It peaks and then vanishes.
- **Even when everyone is at 100%, QUIC is faster:** at 80 ms and 2% loss the typical chunk arrives in **0.72 s with QUIC vs 1.11 s with TCP**, about 35% sooner.

**Result 4: Getting through home routers (NAT traversal).**
- **What a NAT is:** your home router shares one public address among your devices. Outsiders can't connect in unless you first send something out.
- **Hole punching:** both peers send to each other at the same time, so each router thinks the other side is a reply and lets it in. A rendezvous server tells them each other's addresses.
- **Router types:**
  - "Cone" routers are friendly: they keep the same public port for you.
  - "Symmetric" routers pick a new random port for every destination, so the other side can't guess it.
- **Result:**
  - Friendly router combinations: 20/20 success for **both** TCP and QUIC.
  - A symmetric router paired with a strict (port-restricted) one: 0/20 for both. The **relay** (a server that passes the traffic along) rescued every one of those at 0% loss.
  - **The router type decides success, not TCP vs QUIC.** H4's "TCP is worse" part is **not supported**.
- **Speed:** QUIC connects in about **1 round trip (82 ms)**, or 1.5 with a symmetric NAT. TCP takes about **2.5 round trips (202 ms)**, because TCP and TLS each do their own handshake while QUIC combines them.
- **Bug found by testing:**
  - When both peers connect at once, you get two connections, and both sides must agree which one to keep (the "tie-break").
  - My first rule failed completely in one router combination, but only when the symmetric-NAT peer had the higher ID number.
  - I fixed it, and now success doesn't depend on the ID.
  - It still has a problem at 5% loss: the two sides sometimes disagree. That's open.

## Part 6: Why does QUIC win, if not because of the streams?
**Be honest: I haven't proven the cause.** The likely candidates:
1. **Better loss recovery.** QUIC never reuses packet numbers, so it always knows exactly what was lost and what arrived. Its acknowledgements also describe more of what arrived. TCP under heavy loss can fall into **retransmission timeouts**, where it waits a long time and then restarts slowly. That's a known cause of TCP "collapse".
2. **Sending behaviour.** quinn's QUIC sends more aggressively: at the upload bottleneck it lost about 2.5% of packets vs 1.4% for TCP, so it's pushing harder.
3. **It's not HyStart.** HyStart is a TCP feature that stops TCP's start-up speed-up early. quinn doesn't have it, so I turned it off and re-tested. TCP collapsed the same way (21% vs 23%).

**Why might per-chunk streams do *worse* than one stream?** A plausible (untested) explanation:
- With many lanes, bandwidth gets spread across several chunks at once, so they all finish later.
- One lane finishes one chunk at a time, so each chunk completes sooner.
- Round-robin, which spreads the most, was the worst (12%). That fits this explanation.

**Why is there a cliff at all?** A rough rule of thumb (the "Mathis formula") says TCP-style speed is roughly proportional to 1 ÷ (RTT × √loss). It's a back-of-envelope estimate, not something I measured.
- At **160 ms and 2% loss**, it predicts about 600 kbit/s per connection, right at the video bitrate, so it's borderline.
- At **160 ms and 3.5% loss**, it predicts about 480 kbit/s, below the bitrate, so everyone fails.
- At **20 ms**, the speed is 8× higher than at 160 ms, so there's no problem.

This roughly lines up with where the cliff appeared.

## Part 7: Limitations (say these before someone else does)
- It's an **emulated** network, not the real internet.
- Only **10 peers**.
- Only **random loss**. Real networks often lose packets in bursts.
- **One QUIC library (quinn) vs Linux TCP.** "QUIC" here means quinn specifically; other QUIC stacks might behave differently.
- **5–10 runs per condition**, so some error bars are wide (for example the 160 ms, 2% loss gaps).
- The cause of QUIC's win isn't isolated yet.

## Part 8: Likely questions, and simple answers

**"So should P2P streaming use QUIC?"**
"In my experiments, yes. It never did worse and sometimes did much better, and it connects faster. But the reason isn't the per-chunk streams, so you don't need that extra complexity."

**"Why did per-chunk streams not help? Isn't that the whole point of QUIC?"**
"Head-of-line blocking only costs you roughly one round trip per loss. That wasn't the bottleneck here. The bigger effect seems to be how each stack recovers from loss and how hard it sends. Spreading bandwidth over many chunks at once may even delay each one."

**"Is this a fair comparison? QUIC and TCP are different stacks."**
"I held everything I could equal: congestion control, encryption, buffers, Nagle off, identical application code, and paired seeds. What I can't equalise is the implementation itself: quinn vs the Linux kernel. That's why I say 'quinn vs Linux TCP', and why isolating the mechanism is the next step."

**"Why QUIC? Why not just use plain UDP?"**
"QUIC *is* built on UDP. It's UDP plus everything you'd otherwise have to build yourself: re-sending lost packets, congestion control, encryption, and streams. With raw UDP I'd be inventing my own protocol, and the comparison would test my protocol, not QUIC. A homemade protocol without congestion control could also 'win' just by flooding the network, which isn't a fair comparison. And interestingly, my results suggest QUIC's advantage comes from exactly those layers on top of UDP, especially loss recovery. Systems like WebRTC do use plain UDP for media, but they accept losing data and hide the gaps in the video. That's a different design, and a good comparison for future work."

**"Why emulation instead of real networks?"**
"Repeatability. Every arm sees the exact same delay and loss pattern. On the real internet conditions change between runs."

**"Why only 10 peers?"**
"Everything runs on one machine and each run is a real 2-minute stream. 10 peers kept the sweep to one night. Larger swarms are future work."

**"How confident are you in the numbers?"**
"Each condition ran 5 times (10 in the earlier sweep), and I report 95% confidence intervals. The big results, like 100% vs 21%, have tight intervals. The 160 ms numbers are noisier, but the gaps still exclude zero."

**"What's a confidence interval?"**
"A range that very likely contains the true average. If I re-ran everything, the average would almost certainly land in that range."

**"What's the p-value on the NAT test?"**
"I used Fisher's exact test, which is meant for small success/failure counts. It asks: 'is TCP's failure rate higher than QUIC's?' The p-value was 1, meaning no evidence at all, because they were identical."

**"Why does TCP collapse so suddenly at 5% loss?"**
"Under heavy loss, TCP keeps shrinking its sending rate and can hit retransmission timeouts, where it pauses and restarts slowly. Once it falls below the video bitrate, chunks pile up and miss deadlines. QUIC seems to stay above that line longer. I haven't isolated exactly why yet."

**"Did you consider BBR?"**
"BBR is a different congestion control that doesn't treat loss as a slow-down signal. I used Cubic on both for fairness. Running BBR on both is planned, and it would test whether the gap comes from loss handling."

**"Why is the RTT effect not a steady increase like you predicted?"**
"Because both arms hit a hard limit. When the network is good, nobody misses deadlines. When it's very bad, nobody makes them. The difference can only show in between."

**"What's the relay, and doesn't that defeat P2P?"**
"It's a fallback server that forwards traffic when direct connection is impossible, for example two strict routers. It's only used for the pairs that need it."

**"What was the bug?"**
"When two peers dial each other at the same time, they must agree which connection to keep. My original rule depended on which peer had the higher ID, and in one router combination it always failed when the symmetric-NAT peer had the higher ID. Testing both ID orders exposed it, and the new rule fixed it. There's still a rare disagreement at 5% loss that I'm working on."

**"What would you do next?"**
"Find the mechanism: swap loss-recovery settings and run BBR on both. Then add bursty loss and larger swarms."

**Fallback for any question you can't answer:**
"Good question. I didn't measure that directly, so I don't want to guess, but here's how I'd test it…"

## Part 9: Numbers cheat sheet
| What | Number |
|---|---|
| Swarm | 10 peers, 4 neighbours, 1 s chunks, 6 s deadline, 2-minute streams |
| Main sweep | 180 runs, all valid |
| 80 ms, 5% loss | QUIC 100% vs TCP 21% on time |
| 160 ms, 2% loss | QUIC one stream 73%, per chunk 45%, TCP 32% |
| 1.2 Mbit/s, 80 ms, 2% loss | one stream 62%, per chunk 27%, TCP 18%, round-robin 12% |
| Chunk arrival (80 ms, 2%) | QUIC 0.72 s vs TCP 1.11 s median (~35% faster) |
| Connection setup at 80 ms | QUIC 82 ms (1 RTT) vs TCP 202 ms (2.5 RTT) |
| NAT success | same for TCP and QUIC in every router combination |

## Part 10: The one-sentence summary
**"QUIC really does help live P2P streaming when the network is struggling, but not because of its per-chunk streams. A single QUIC stream does just as well, so the benefit comes from somewhere else in QUIC, and finding that is the next step."**
