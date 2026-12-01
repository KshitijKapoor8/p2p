# Presentation script

**How to read this:** one sentence per line. Lines starting with ▶ are cues; don't say them. **Bold** marks the key numbers to stress. "Be here by" is where the clock should be when you leave that slide.

---

## 1 · Title
⏱ 0:15 · be here by **0:15**

Hi everyone.

Today I'm going to talk about peer-to-peer live streaming, and whether switching from TCP to QUIC actually makes the video play better.

---

## 2 · Research question
⏱ 0:25 · be here by **0:40**

My research question is: how much does per-chunk QUIC multiplexing improve continuity and latency when compared with TCP, for a peer-to-peer live streaming system?

Along the way, I also looked at how packet loss and round-trip time change that answer.

---

## 3 · Motivation
⏱ 0:45 · be here by **1:25**

So first, let's talk about the problems with traditional live streaming.

The first is that live streaming is expensive, because the platform has to send every single viewer their own copy of the stream.

It's expensive enough that a single four-hour stream, on average, actually loses money.

The second problem is that a single source is easy to block, which puts the stream at risk of censorship.

So, let's decentralize.

In peer-to-peer streaming, viewers relay chunks of the video to each other instead of all pulling from one server.

That brings costs down significantly, because the audience itself is providing the bandwidth.

It also makes censorship a much larger challenge, because there's no single server to shut down.

The problem is that existing P2P systems are built on TCP, and that comes with several issues.

---

## 4 · Head-of-line blocking
⏱ 0:50 · be here by **2:15**

The biggest one is TCP's **head-of-line blocking**, where one lost packet stalls every later chunk.

TCP delivers data as one ordered stream of bytes, so if a single packet from chunk 5 gets lost, chunks 6 and 7 can already be sitting on the receiver, but TCP won't hand them over until that missing packet is resent, which takes at least another round trip.

That's uniquely problematic for live streaming, because only the latest data matters, and a chunk that arrived perfectly can still miss its deadline just because of someone else's loss.

The solution I tested is to use QUIC with one stream per chunk.

QUIC lets you run many independent streams inside one connection, and ordering is only enforced within each stream.

So with a stream per chunk, a loss only delays its own chunk, and everything else keeps flowing.

---

## 5 · System design
⏱ 0:50 · be here by **3:05**

▶ *Point at the left side of the figure.*

To test that, I built a mesh-pull streaming system in Rust.

There's a source that publishes the video in **one-second chunks**, and **ten peers** that are each connected to **four neighbours**.

Every quarter of a second, peers tell their neighbours which chunks they have, and each peer then requests the chunks it's missing, starting with the ones that are about to play and then the rarest ones, before passing them on to others.

Each chunk has **six seconds** to arrive before playback stalls.

A rendezvous server helps peers connect through home routers and relays traffic when it has to.

▶ *Point at the right side of the figure.*

Underneath each peer sits the transport, and I compared three of them: QUIC with a stream per chunk, TCP with TLS, and one more version that acts as a control, which is **QUIC with just a single stream**.

That version is still QUIC, but it has TCP's head-of-line blocking put back in, so if per-chunk streams are really what makes the difference, the control should end up looking like TCP.

---

## 6 · Testbed and fairness
⏱ 0:45 · be here by **3:50**

For the testbed, each run is a real ten-peer swarm streaming for two minutes, with every peer in its own Linux network namespace.

That lets me control the delay, the random packet loss, the link rates and the NAT types exactly.

My main metric is the **percentage of chunks that were played on time**, meaning they arrived before their playback deadline.

For fairness, both transports use the same congestion control, which is Cubic, and the same TLS cipher suite.

The peer and scheduler code is identical, so the only thing that changes between runs is the underlying transport.

Runs are also paired, so the same seed means the same neighbour graph, the same join times and the same loss pattern for every transport.

And finally, I exclude the warm-up period, so connection startup doesn't skew the results.

---

## 7 · Result 1: loss
⏱ 1:30 · be here by **5:20**
▶ *Figure: `4_ablation_by_bitrate.png`. Start on the left panel.*

This graph is at an 80 millisecond round trip, with ten runs per point, and the shaded bands are 95% confidence intervals.

At zero and two percent loss, every version plays **100%** of chunks on time, so when the network is healthy there's no difference at all, which is what I expected.

At five percent loss, though, TCP drops to **23%**, with a confidence interval from 15 to 32, while both QUIC versions stay at **100%**.

The intervals don't come close to overlapping, so that's a real **77-point gap**, and it means the TCP viewer's video is frozen most of the time.

▶ *Point at the green line.*

What surprised me is the green line, which is the single-stream control.

It also stays at 100%, even though it has exactly the head-of-line blocking that per-chunk streams are supposed to fix.

▶ *Move to the right panel.*

When I double the bitrate, so the network is closer to capacity, the versions finally separate.

At two percent loss, single-stream QUIC plays **62%**, per-chunk QUIC **27%**, TCP **18%**, and a round-robin version of per-chunk QUIC only **12%**.

So going from TCP to per-chunk QUIC gains about 9 points, but going from per-chunk to single-stream gains another 35, which tells me most of the benefit comes from QUIC itself and the per-chunk streams actually hurt under load.

*(Skip if running long.)* My explanation is that many streams split the bandwidth across several chunks at once, so they all finish later, which is why round-robin does the worst.

That means my third hypothesis is **rejected**: the benefit isn't coming from removing head-of-line blocking.

---

## 8 · Result 2: RTT
⏱ 1:30 · be here by **6:50**
▶ *Figure: `1_ontime_vs_loss_by_rtt.png`.*

This is the main sweep, **180 runs** across three round-trip times and four loss rates, all valid.

▶ *Left panel.*

At **20 milliseconds**, every version plays 100% even at five percent loss, because recovery is quick and nothing is under stress.

▶ *Middle panel.*

At **80 milliseconds**, everything holds until five percent, and then TCP falls to **21%** while QUIC stays at **100%**, which closely matches the 23% from the separate runs on the last slide.

▶ *Right panel.*

At **160 milliseconds**, the cliff moves much earlier.

At only two percent loss, single-stream QUIC plays **73%**, per-chunk QUIC **45%** and TCP **32%**, and by three and a half percent every version is below five percent.

So QUIC's advantage lives in a **band**.

As delay and loss go up, throughput falls, and while it's above the video bitrate everyone is fine, but once it's below, nobody keeps up.

QUIC wins in between, where TCP falls below that line first.

That means my first hypothesis is only **partly supported**, because QUIC does win under loss, but the gap doesn't keep growing like I predicted.

It peaks and then disappears.

*(Skip if running long.)* And even where everyone plays 100%, QUIC is faster: at 80 milliseconds and two percent loss, the typical chunk arrives in **0.72 seconds** with QUIC versus **1.11** with TCP.

---

## 9 · Result 3: NAT traversal
⏱ 0:50 · be here by **7:40**
▶ *Figure: `5_nat_traversal.png`.*

Real peers sit behind home routers, so I implemented hole punching for both transports, where both peers reach out at the same moment so their routers let each other in.

Each row is a pair of router types, with 20 attempts each way.

What decides success is how the router assigns ports.

Cone routers keep the same public port for every destination, so the other peer knows where to aim, while symmetric routers pick a new port each time, so it can't be predicted.

▶ *Left panel.*

At zero loss, every pair where punching can work connects **100%** of the time with both transports, and the pairs that can't fail for both, with the relay picking up every one.

The statistical test for TCP being worse gives a **p-value of 1**, so my fourth hypothesis isn't supported, because the router type decides the outcome, not the transport.

▶ *Right panel.*

On the right, at five percent loss, QUIC dips on a few pairs.

That's actually a bug in my own logic for deciding which connection to keep when both sides dial at once, rather than anything about QUIC, and it's still open.

---

## 10 · Result 3: connection setup
⏱ 0:30 · be here by **8:10**
▶ *Figure: `6_punch_time.png`.*

Where QUIC clearly does win is setup time.

QUIC combines its connection and encryption handshakes, so it connects in about one round trip, **82 milliseconds** here, while TCP has to finish its own handshake before TLS can start, which takes about two and a half round trips, or **202 milliseconds**.

It's small next to a six-second buffer, but it's paid on every new connection.

---

## 11 · Takeaways
⏱ 0:50 · be here by **9:00**

So, coming back to the question of how much per-chunk multiplexing helps: in this system it doesn't really help at all, and under heavy load it actually makes things worse.

QUIC as a whole helps a lot, but only in a band just before the network breaks down.

The most likely reason is the way QUIC recovers from loss.

It never reuses packet numbers, so it always knows exactly what was lost, its acknowledgements can report many gaps at once, and when it times out it sends a probe instead of cutting its sending rate all the way down like TCP does.

I haven't isolated which of those matters most yet, and that's my next experiment.

The main caveats are that this is an emulated network with ten peers and random loss, and the comparison is specifically quinn against Linux TCP.

Thank you, and I'm happy to take any questions.
