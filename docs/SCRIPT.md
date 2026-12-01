# Presentation script (9 minutes)

About 3½ minutes of setup, then about 5½ on results. *[Brackets]* are cues, not things to say.

---

## Slide 1: Title (0:15)
Hi everyone. Today I'm going to talk about peer-to-peer live streaming, and whether switching the transport from TCP to QUIC actually makes the video play better, and if it does, why.

## Slide 2: Research question (0:30)
The question I set out to answer is how much per-chunk QUIC stream multiplexing improves playback continuity and latency compared with TCP in a P2P live-streaming system, and how packet loss and round-trip time change that benefit. The main thing I measure is the on-time ratio, which is simply the percentage of video chunks that arrive before they're due to play.

## Slide 3: Motivation (0:40)
The reason this matters is that traditional live streaming is expensive to run. The platform has to send every viewer their own copy of the stream, so the cost grows with every person who tunes in, and having a single source also makes it easy to block or censor. Peer-to-peer streaming gets around that by having viewers pass chunks of the video along to each other, so the audience itself provides the bandwidth and there's no one server to shut down. The catch is that most of these systems were built on TCP, and TCP has a problem that's especially bad for live video.

## Slide 4: Head-of-line blocking (0:50)
That problem is head-of-line blocking. TCP delivers data as one ordered stream of bytes, so if a single packet from chunk 5 gets lost, chunks 6 and 7 can already be sitting on the receiver, but TCP won't hand them to the application until that missing packet is resent, which takes at least another round trip. In live streaming every chunk has a deadline, so a chunk that arrived perfectly can still end up late just because of someone else's loss.

QUIC handles this differently, because it lets you run many independent streams inside one connection, and ordering is only enforced within each stream. So if you give every chunk its own stream, a lost packet only holds up the chunk it belongs to. That was my hypothesis going in: per-chunk QUIC streams should beat TCP, and the gap should get bigger as loss and delay go up.

## Slide 5: System design (0:55)
To test that, I built a mesh-pull streaming system in Rust. There's a source that publishes the video in one-second chunks, and ten peers that are each connected to four neighbours. Every quarter of a second, peers tell their neighbours which chunks they have, and each peer then requests the chunks it's missing, starting with the ones that are about to play and then the rarest ones, before passing them on to others. Each chunk has six seconds to arrive before playback stalls. There's also a rendezvous server that helps peers connect through home routers and relays their traffic when a direct connection isn't possible.

The key design decision is that all of the peer logic is shared, so the only thing that changes between experiments is the transport underneath. I compared QUIC with a stream per chunk, TCP with TLS, and one more version that acts as a control, which is QUIC with just a single stream. That version is still QUIC, but it has TCP's head-of-line blocking put back in, so if per-chunk streams are really what makes the difference, the control should end up looking like TCP.

## Slide 6: Testbed and fairness (0:40)
Every run is a real ten-peer swarm streaming for two minutes, with each peer in its own Linux network namespace, so I can control the delay, packet loss, link speeds and router types exactly. To keep the comparison fair, both transports use the same congestion control, the same TLS 1.3 encryption and the same buffer sizes. Runs are also paired, meaning the same seed gives every transport the same neighbours, the same join times and the same packet losses. I leave out the warm-up period, and the shaded bands on every graph are 95% confidence intervals.

---

## Slide 7: Result 1: loss (1:30)
*[Figure: `4_ablation_by_bitrate.png`. Point at the left panel.]*

This first graph is at an 80 millisecond round trip, with ten runs behind every point.

At zero and two percent loss, every version plays 100% of chunks on time, so when the network is healthy there's no difference at all, which is what I expected. At five percent loss, though, TCP drops to 23%, with a confidence interval from 15 to 32, while both QUIC versions stay at 100%. Those intervals aren't anywhere close to overlapping, so this is a real 77-point gap, and in practice it means the TCP viewer's video is frozen most of the time.

What surprised me is the green line, which is the single-stream control. It also stays at 100%, even though it has exactly the head-of-line blocking that per-chunk streams are supposed to fix.

*[Point at the right panel.]*
When I double the bitrate, so the network is closer to capacity, the versions finally separate. At two percent loss, single-stream QUIC plays 62%, per-chunk QUIC 27%, TCP 18%, and a round-robin version of per-chunk QUIC only 12%. So going from TCP to per-chunk QUIC gains about 9 points, but going from per-chunk to single-stream gains another 35, which tells me most of the benefit comes from QUIC itself and the per-chunk streams actually hurt under load. My explanation is that with many streams the bandwidth gets split across several chunks at once, so they all finish later, and round-robin, which spreads things out the most, does the worst. That means my third hypothesis is rejected: the benefit isn't coming from removing head-of-line blocking.

## Slide 8: Result 2: RTT (1:30)
*[Figure: `1_ontime_vs_loss_by_rtt.png`.]*

This is the main sweep, which is 180 runs across three round-trip times and four loss rates, and every one of them was valid.

At 20 milliseconds, every version plays 100% even at five percent loss, because recovery is quick and nothing is under stress. At 80 milliseconds, everything holds until five percent, and then TCP falls to 21% while QUIC stays at 100%, which closely matches the 23% from the separate runs on the last slide. At 160 milliseconds, the cliff moves much earlier. At only two percent loss, single-stream QUIC plays 73%, per-chunk QUIC 45% and TCP 32%, and by three and a half percent every version is below five percent. The intervals at 160 are wider because there are fewer runs, but both QUIC gaps over TCP still stay above zero.

The way I read this is that QUIC's advantage lives in a band. Throughput with this kind of congestion control falls as delay and loss go up, so when it's comfortably above the video bitrate everyone is fine, and when it drops below, nobody can keep up. QUIC wins in the region in between, where TCP falls below that line first. So my first hypothesis is only partly supported, because QUIC does win under loss, but the gap doesn't keep growing like I predicted. It peaks and then disappears.

Even where everyone plays 100%, QUIC is still faster. At 80 milliseconds and two percent loss, the typical chunk arrives in 0.72 seconds with QUIC compared with 1.11 with TCP, which is margin against the deadline that would matter on a worse network.

## Slide 9: Result 3: NAT traversal (0:55)
*[Figure: `5_nat_traversal.png`.]*

Since real peers sit behind home routers, I implemented hole punching for both transports, where the two peers reach out at the same moment so their routers let each other in. Each row here is a pair of router types, with 20 attempts in each direction.

What decides success is how the router assigns ports. Cone routers keep the same public port for every destination, so the other peer knows where to aim, while symmetric routers pick a new port each time, so it can't be predicted. At zero loss, every pair where punching can work connects 100% of the time with both TCP and QUIC, and the pairs involving a symmetric router and a strict one fail for both, with the relay picking up every one of them. The statistical test for TCP being worse gives a p-value of 1, so my fourth hypothesis isn't supported, because the router type decides the outcome, not the transport.

On the right, at five percent loss, QUIC dips on a few pairs. That's actually a bug in my own logic for deciding which connection to keep when both sides dial at once, rather than anything about QUIC, and it's still open.

## Slide 10: Result 3: connection setup (0:30)
*[Figure: `6_punch_time.png`.]*

Where QUIC clearly does win is setup time. QUIC combines its connection and encryption handshakes, so it connects in about one round trip, 82 milliseconds here, while TCP has to finish its own handshake before TLS can start, which takes about two and a half round trips, or 202 milliseconds. That's small compared with a six-second buffer, but it's paid every time a peer connects to a new neighbour, so it adds up as people join and leave.

## Slide 11: Takeaways (1:05)
So, coming back to the question of how much per-chunk multiplexing helps: in this system it doesn't really help at all, and under heavy load it actually makes things worse.

QUIC as a whole helps a lot, but only in a band just before the network breaks down. The most likely reason is the way QUIC recovers from loss. It never reuses packet numbers, so it always knows exactly what was lost, its acknowledgements can report many gaps at once, and when it times out it sends a probe instead of cutting its sending rate all the way down like TCP does. I haven't isolated which of those matters most yet, and that's the next experiment, along with trying a different congestion control on both sides and testing bursty loss.

The main caveats are that this is an emulated network with ten peers and random loss, and the comparison is specifically quinn against Linux TCP. The practical lesson is that if you build P2P streaming on QUIC, you get the benefit without needing the extra complexity of per-chunk streams.

Thank you, and I'm happy to take any questions.
