# Presentation script (9 minutes)

About 3 minutes of setup, then 6 minutes on results. *[Brackets]* are cues, not things to say.

---

## Slide 1: Title (0:10)
Hi everyone. I'm going to talk about whether QUIC actually improves peer-to-peer live streaming, and why.

## Slide 2: Research question (0:25)
The question is how much per-chunk QUIC stream multiplexing improves playback continuity and latency compared with TCP, and how loss and RTT change that. My main metric is the **on-time ratio**: the percentage of chunks that arrive before their playback deadline.

## Slide 3: Motivation (0:30)
Centralized streaming costs scale with every viewer, and one origin is easy to block. P2P spreads that load: viewers forward chunks to each other. But most P2P streaming systems run on TCP, and TCP has a specific problem with this kind of traffic.

## Slide 4: Head-of-line blocking (0:40)
TCP delivers one in-order byte stream. If one packet from chunk 5 is lost, chunks 6 and 7 can be sitting in the receive buffer, but TCP won't release them until chunk 5 is retransmitted. That's at least a round trip. For live video with deadlines, that's exactly the wrong behaviour.

QUIC orders data per stream, not per connection. Give each chunk its own stream, and a loss only delays that chunk. That's the hypothesis I tested.

## Slide 5: System design (0:45)
I built a mesh-pull overlay in Rust: a source, ten peers, four neighbours each, one-second chunks and a six-second playout deadline. Peers swap buffer maps every 250 ms and request missing chunks, the most urgent first and then the rarest, and then re-serve them. A rendezvous server handles NAT hole punching and relays when that fails.

The important part: all peer logic is shared, and only the transport changes. I compared per-chunk QUIC, TCP with TLS, and a control: **QUIC with a single stream**. That's QUIC with head-of-line blocking put back in. If per-chunk streams are what helps, the control should look like TCP.

## Slide 6: Testbed and fairness (0:35)
Each run is a real ten-peer swarm, two minutes long, in Linux network namespaces with controlled delay, loss, link rates and NAT types. Both transports use Cubic, the same TLS 1.3 suite and equal buffers, and runs are paired by seed so every arm sees the same graph and the same losses. Warm-up is excluded. All error bands are 95% confidence intervals.

---

## Slide 7: Result 1: loss (1:40)
*[Figure: `4_ablation_by_bitrate.png`. Point at the left panel.]*

This is at 80 ms RTT, ten runs per point.

**First, no loss.** At zero and two percent, every arm plays 100%. So QUIC doesn't cost anything when the network is healthy, and there's no difference to find. That supports H2.

**Then five percent loss.** TCP drops to 23%, with a confidence interval of 15 to 32, while QUIC stays at 100%. The intervals don't come close to overlapping, so a 77-point gap is a real effect, not noise. In practice, TCP's video is frozen most of the time.

**Now the control.** Single-stream QUIC, in green, is also at 100%. It has exactly the head-of-line blocking that per-chunk streams are supposed to fix, and it doesn't matter.

*[Point at the right panel.]*
At 1.2 megabits, closer to link capacity, the arms separate. At 2% loss, single-stream QUIC plays 62%, per-chunk QUIC 27%, TCP 18%, and a round-robin per-chunk variant 12%.

Here's how I read that. Going from TCP to per-chunk QUIC gains about 9 points. Going from per-chunk to single-stream gains another 35. So most of QUIC's advantage comes from the QUIC stack itself, and per-chunk streams actually **cost** performance under load. My explanation is that many concurrent streams split the bandwidth, so every chunk finishes later, while one stream completes chunks one at a time. Round-robin spreads the most and does the worst, which fits.

So H3 is rejected: the benefit is not coming from removing head-of-line blocking.

What is it, then? Two things I checked. I turned off TCP's HyStart, which quinn doesn't have, and TCP still collapsed the same way. And at the upload bottleneck, QUIC sees about 2.5% drops versus 1.4% for TCP, so QUIC is sending more aggressively through loss. That points at loss recovery and congestion behaviour, which I'll come back to.

## Slide 8: Result 2: RTT (1:35)
*[Figure: `1_ontime_vs_loss_by_rtt.png`.]*

This is the main sweep: 180 runs across three RTTs, four loss rates and three arms, all valid.

At **20 ms**, every arm is at 100%, even at five percent loss. Short round trips mean fast recovery, so nothing is stressed.

At **80 ms**, everything holds until five percent, then TCP falls to 21% and QUIC stays at 100%: a 79-point gap, with an interval of 70 to 88. That matches the previous slide's 23% from separate runs, so the result reproduces.

At **160 ms**, the cliff moves left. At just 2% loss, single-stream QUIC plays 73%, per-chunk QUIC 45%, and TCP 32%. The intervals are wider here because it's five seeds, but both gaps still exclude zero. By 3.5% loss, every arm is below 5%.

So the pattern is a **band**. With loss-based congestion control, throughput drops as RTT and loss go up. When it's comfortably above the stream bitrate, everyone is fine. When it's below, nobody can keep up. QUIC's advantage lives in the band between, where TCP falls below the line first.

That means H1 is only partly supported. QUIC wins under loss, but the gap doesn't grow steadily with loss and RTT like I predicted. It peaks and then disappears.

And even where on-time ratios tie, QUIC is faster. At 80 ms and 2% loss, everyone plays 100%, but the median chunk arrives in 0.72 seconds with QUIC versus 1.11 with TCP, and the 95th percentile is 1.3 versus 2.2 seconds. That's margin against the deadline that a viewer doesn't see yet, but would on a worse network.

## Slide 9: Result 3: NAT traversal (1:00)
*[Figure: `5_nat_traversal.png`.]*

Each row is a pair of NAT types, with 20 punch attempts per direction.

The deciding factor is the NAT's **mapping** behaviour. Cone NATs reuse the same public port, so the other peer can aim at it. Symmetric NATs pick a new port per destination, so they can't. At zero loss, every pair that punching can work for succeeds 100% of the time with both TCP and QUIC. Symmetric paired with port-restricted, or with symmetric, fails for both, and the relay picks up every one of those.

TCP versus QUIC makes no difference: Fisher's exact test gives p = 1. So H4's claim that TCP punches less reliably is not supported. The NAT type decides.

On the right, at 5% loss, QUIC dips to around 86 to 96% on some pairs while TCP stays at 100%. That's not QUIC. It's a bug in my tie-break logic, where both sides dial at once and have to agree which connection to keep. Testing both peer-ID orders is how I caught the first version of that bug, and this one is still open.

## Slide 10: Result 3: connection setup (0:35)
*[Figure: `6_punch_time.png`.]*

Where QUIC does win is setup time. QUIC combines the transport and TLS handshakes, so it connects in about one round trip: 82 ms at an 80 ms RTT. TCP needs its own handshake and then TLS, about two and a half round trips, or 202 ms. Through a symmetric NAT it's 122 versus 261.

To be fair about scale, saving about 120 ms is small next to a six-second buffer. But it's paid on every new neighbour, so it adds up when peers join and leave.

## Slide 11: Takeaways (1:05)
*[Slide text:*
- *Per-chunk streams: no gain over single-stream QUIC, and worse under load (H3 rejected)*
- *QUIC overall: large gain in a band before the cliff, 100% vs 21% at 80 ms and 5% loss (H1 partial, H2 holds)*
- *NAT success depends on NAT type, not transport (H4 not supported); QUIC connects ~1.5 RTT faster*
- *Next: isolate loss recovery, BBR on both, bursty loss, larger swarms]*

So, back to the question: how much does per-chunk multiplexing help? In this system, essentially not at all, and under load it hurts.

QUIC as a whole helps a lot, but only in a band just before the network breaks. The likely reason is loss recovery. QUIC never reuses packet numbers, so it knows exactly what was lost. Its ACKs report many gaps at once. And when it times out, it sends a probe instead of resetting its window to one packet like TCP's retransmission timeout does. I haven't isolated which of those matters most; that's the next experiment, along with BBR on both sides and bursty loss.

The caveats: it's emulated, it's ten peers with random loss, and it's specifically quinn versus Linux TCP.

The practical lesson is that if you're building P2P streaming on QUIC, you get the benefit without the per-chunk stream complexity.

Thanks. I'm happy to take questions.
