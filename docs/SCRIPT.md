# Presentation script (9 minutes, technical version)

Read the plain text. *[Brackets]* are cues. Sentences marked **(cut if long)** are the first to drop if you're over time.

---

## Slide 1: Title (0:15)
Hi everyone. Today I'm talking about peer-to-peer live streaming, and specifically whether QUIC's stream multiplexing makes it work better than TCP.

## Slide 2: Research question (0:35)
My research question: how much does per-chunk QUIC stream multiplexing improve playback continuity and latency compared with TCP in a mesh P2P live-streaming overlay, and how do packet loss and round-trip time change that benefit?

Concretely, continuity is the **on-time ratio**: the fraction of chunks that arrive before their playback deadline. Latency is how long a chunk takes to reach a peer after the source publishes it.

## Slide 3: Motivation (0:45)
Traditional live streaming is client–server: the platform sends every viewer their own copy, so egress bandwidth, and cost, scale linearly with the audience. A single origin is also a single point of failure and an easy target for blocking.

Peer-to-peer fixes that by having viewers forward chunks to each other. Every viewer contributes upload bandwidth, so capacity grows with the audience, and there's no single server to take down.

But most deployed P2P streaming systems were built on TCP, and TCP's delivery model is a poor fit for deadline-driven traffic.

## Slide 4: TCP's problem: head-of-line blocking (0:55)
*[Point at the TCP half.]*
TCP gives you one reliable, in-order byte stream. Say several chunks are in flight on one connection and a single packet from chunk 5 is lost. The packets for chunks 6 and 7 still arrive, but the kernel holds them in the receive buffer, because it can only hand bytes to the application in order. Nothing moves until the lost segment is retransmitted. That's at least one extra round trip, or much longer if it takes a retransmission timeout.

That's head-of-line blocking. For live streaming it's especially costly, because each chunk has a deadline, and a chunk that's fully arrived can still miss it because of someone else's loss.

*[Point at the QUIC half.]*
QUIC runs over UDP and multiplexes independent streams inside one connection. Ordering is enforced per stream, not per connection. So if each chunk gets its own stream, a loss in chunk 5 only blocks chunk 5. That's the hypothesis: per-chunk streams should beat TCP, more so as loss and RTT go up.

## Slide 5: System design (1:10)
*[Point at the left side.]*
I built the system from scratch in Rust, on tokio, quinn for QUIC, and rustls for TLS. It's a mesh-pull overlay. A source publishes one-second chunks, and ten peers each keep four neighbours. A chunk has a six-second playout deadline; if it isn't there when its turn comes, playback stalls.

Every 250 milliseconds each peer sends its neighbours a **buffer map**, a bitmap of which chunks it holds. It looks at a ten-chunk request window ahead of the playhead and uses a hybrid scheduler: **earliest deadline first** for the three chunks closest to playing, and **rarest first** for the rest, so scarce chunks spread through the swarm. It requests from the least-loaded neighbour that has the chunk, with at most four requests in flight per neighbour, and re-requests elsewhere after three seconds. Once it has a chunk, it announces it and serves it to others.

The rendezvous server handles signalling: it exchanges addresses, coordinates hole punching through NATs, and falls back to relaying when punching fails.

*[Point at the right side.]*
All of the peer logic is generic over one transport interface, so every arm runs literally the same code; only the transport implementation changes. I compared QUIC with a new stream per chunk, QUIC with a single stream, and TCP with TLS 1.3. The single-stream QUIC arm is the control: it's the full QUIC stack with head-of-line blocking put back in. If per-chunk streams are really the reason QUIC wins, that arm should look like TCP.

## Slide 6: Testbed and fairness (0:50)
Each run is a real ten-peer swarm streaming for two minutes. Every node gets its own Linux network namespace. netem adds delay and random loss, tbf caps each access link at 4 megabits up and 20 down, and nftables emulates four NAT behaviours.

For fairness:
- Both arms use Cubic congestion control, with the same initial window.
- Both use the same TLS 1.3 cipher suite, with no resumption or 0-RTT.
- Buffers and flow-control windows are an equal 4 MB, TCP_NODELAY is on, and ECN and segmentation offloads are off.
- Runs are paired by seed, so every arm sees the same overlay graph, the same join times and the same loss pattern.
- The first five seconds of warm-up are excluded, and connection setup is measured separately.

The main sweep was 180 runs: 3 transports, 4 loss rates, 3 RTTs, 5 seeds, all valid. Every point I'll show has a bootstrapped 95% confidence interval.

## Slide 7: Result 1: loss (1:20)
*[Figure: `4_ablation_by_bitrate.png`. Point at the left panel.]*

This is at 80 milliseconds RTT, ten seeds per point. The x-axis is the loss rate and the y-axis is the on-time ratio.

At zero and two percent loss, every arm is at 100%. There's no measurable difference without loss, which is what I predicted.

At five percent, TCP collapses to 23%, with a confidence interval of 15 to 32. Both QUIC arms stay at 100%. That's a gap of about 77 percentage points.

But the single-stream QUIC arm, in green, is also at 100%. That's the arm that still has head-of-line blocking.

*[Point at the right panel.]*
At 1.2 megabits, closer to link capacity, it's even clearer. At two percent loss, single-stream QUIC plays 62%, per-chunk QUIC 27%, TCP 18%, and a round-robin per-chunk variant just 12%.

So the ablation says the benefit isn't coming from per-chunk streams; that hypothesis is rejected. My best explanation for the ordering is that spreading bandwidth across many concurrent streams delays the completion of every chunk, while one ordered stream finishes chunks one at a time. Round-robin, which spreads the most, does the worst. **(cut if long)**

## Slide 8: Result 2: RTT (1:15)
*[Figure: `1_ontime_vs_loss_by_rtt.png`.]*

Here I varied round-trip time: 20, 80 and 160 milliseconds, at 600 kilobits.

At 20 milliseconds, every arm is at 100% even at five percent loss.

At 80, TCP breaks at five percent: 21% on time versus 100% for QUIC, a gap of 79 points with a confidence interval of 70 to 88.

At 160, the cliff moves earlier. At two percent loss, single-stream QUIC is at 73%, per-chunk QUIC at 45%, and TCP at 32%. By three and a half percent, every arm is below 5%.

That fits how loss-based congestion control behaves: throughput falls roughly with RTT times the square root of the loss rate. Higher RTT pushes everyone below the stream bitrate at a lower loss rate. QUIC's advantage lives in the band just before that point.

So H1 is only partly supported: QUIC wins under loss, but the gap doesn't grow monotonically. It peaks and then vanishes.

Latency shows the same thing even where on-time ratios tie. At 80 milliseconds and two percent loss, the median chunk arrives in 0.72 seconds with QUIC versus 1.11 with TCP, and the 95th percentile is 1.3 versus 2.2 seconds. **(cut if long)**

## Slide 9: Result 3: NAT traversal (0:50)
*[Figure: `5_nat_traversal.png`.]*

Peers sit behind NATs, so I implemented hole punching for both transports: UDP punching for QUIC and TCP simultaneous open for TCP, coordinated by the rendezvous.

NATs differ in two ways. **Mapping** is whether the public port stays the same for every destination: cone NATs keep it, symmetric NATs pick a new one per destination. **Filtering** is who's allowed back in.

At zero loss, every pair with at least one cone-mapping NAT whose filtering allows it connects 20 out of 20 times, for both transports. Symmetric paired with port-restricted, and symmetric paired with symmetric, fail for both, because the other side can't predict the port. The relay rescues every one of those attempts.

Fisher's exact test gives p = 1 for "TCP punches less often". The NAT type decides success, not the transport.

Testing also caught a protocol bug. When both sides dial at once, they have to agree on which connection to keep. My original tie-break rule failed whenever the symmetric side had the higher peer ID. The fixed rule succeeds in both orders at zero loss. At five percent loss it still sometimes disagrees, which is the QUIC dip on the right; that's still open.

## Slide 10: Result 3: connection setup (0:30)
*[Figure: `6_punch_time.png`.]*

Setup time is where QUIC clearly wins. QUIC folds the transport and TLS 1.3 handshakes into one, so it connects in 82 milliseconds at an 80 millisecond RTT, about one round trip. TCP has to finish its own handshake before TLS can even start, so it takes 202 milliseconds, about two and a half round trips. Through a symmetric NAT it's 122 versus 261.

## Slide 11: Takeaways (0:55)
*[Suggested slide text:*
- *QUIC beats TCP in a band of loss × RTT just before the cliff: 100% vs 21–23% at 80 ms / 5%*
- *Not from per-chunk streams: single-stream QUIC is equal or better (H3 rejected)*
- *Likely mechanism: loss recovery (unique packet numbers, more ACK ranges, PTO vs RTO)*
- *QUIC connects ~1.5 RTT faster; NAT success is transport-independent*
- *Caveats: emulation, N = 10, random loss, quinn vs Linux TCP]*

So, to wrap up.

QUIC does substantially improve P2P live streaming under loss, but only in a band just before the network's breaking point.

And it isn't because of per-chunk multiplexing. Single-stream QUIC is as good or better, so head-of-line blocking isn't the bottleneck here.

The likely mechanism is loss recovery. QUIC never reuses packet numbers, so it always knows exactly what was lost. Its ACKs can report many gaps at once, where TCP's SACK covers about three. And on a timeout, QUIC sends probes without resetting its congestion window, while TCP's retransmission timeout backs off exponentially and drops it to one packet. At five percent loss TCP hits those timeouts repeatedly. I haven't isolated which factor dominates; that's the next experiment, along with BBR on both arms, bursty loss and larger swarms.

The caveats: this is an emulated network with ten peers and random loss, and the comparison is specifically quinn versus Linux TCP.

Thank you. I'm happy to take questions.
