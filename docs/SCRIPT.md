# Presentation script (9 minutes)

Read the plain text. Lines in *[brackets]* are cues, not things to say.

---

## Slide 1: Title (0:20)
Hi everyone. Today I'm talking about peer-to-peer live streaming over QUIC, and whether a newer transport protocol actually makes live video work better.

## Slide 2: Research question (0:30)
Here's my research question: how much does per-chunk QUIC multiplexing improve playback continuity and latency compared with TCP, in a peer-to-peer live streaming system?

I also looked at how packet loss and network delay change that answer. If "per-chunk multiplexing" doesn't mean anything to you yet, don't worry. I'll explain it in two slides.

## Slide 3: Motivation (0:50)
So why care? Live streaming is expensive. The platform has to send every single viewer their own copy of the video, so the cost grows with the audience. It's also centralized: one source is one point that can be blocked or censored.

So, let's decentralize. In peer-to-peer streaming, viewers pass chunks of the video to each other. Every viewer is also an uploader, so the cost gets spread across everyone, and there's no single server to shut down.

The catch is that most existing P2P systems run on TCP, and TCP has a real problem with this kind of traffic.

## Slide 4: TCP's problem: head-of-line blocking (0:50)
That problem is called head-of-line blocking. TCP delivers everything as one ordered stream of bytes. So if one packet from chunk 5 gets lost, chunks 6 and 7 might already be here, but TCP won't hand them over until that one packet is resent. One loss stalls everything behind it.

For live streaming that's especially bad, because every chunk has a deadline. Late video is useless.

QUIC is a newer protocol that lets you open many independent streams inside one connection. So the idea is: give every chunk its own stream. Then a loss only delays its own chunk, and everything else keeps flowing. That's the theory I set out to test.

## Slide 5: System design (1:00)
*[Point at the left side.]*
Here's what I built. In the middle is the source, which creates the live video, and around it are ten peers. Each peer has four neighbours. The video is cut into one-second chunks, and each chunk has to arrive within six seconds or the video stalls.

Peers keep telling their neighbours which chunks they have. They request the ones they're missing, most urgent first, and then pass them on to others. The rendezvous server up here helps peers find each other and get through home routers, and it relays the traffic if that fails.

*[Point at the right side.]*
This is what one peer looks like. The peer code, meaning the scheduling, the buffering and the playback, is exactly the same in every version. The only thing that changes is the transport underneath.

I compared QUIC with a stream per chunk, QUIC with just one stream, and TCP with encryption. The one-stream QUIC version is important. It's still QUIC, but it has TCP's head-of-line blocking put back in. So if per-chunk streams are really what helps, that version shouldn't do well.

## Slide 6: Testbed and fairness (0:50)
Every run is a real ten-peer swarm, streaming for two minutes on one Linux machine. I control the delay, the packet loss, the link speeds and the type of home router.

The main thing I measure is simple: what percentage of chunks played on time.

I worked hard to keep it fair. Both transports use the same congestion control and the same encryption, and the peer code is identical. Runs are paired: the same seed gives every transport the same neighbours, the same join times and the same packet losses. And I skip the warm-up at the start so it doesn't skew the numbers.

## Slide 7: Result 1: loss (1:15)
*[Figure: `4_ablation_by_bitrate.png`.]*

Across the bottom is packet loss, and up the side is the percentage of chunks played on time. Each line is one transport averaged over ten runs, and the shaded areas are 95% confidence intervals.

*[Point at the left panel.]*
At zero and two percent loss, everything is at 100%. With a healthy network, it doesn't matter which one you use.

At five percent loss, TCP, the orange line, falls to 23%. That's a video that's frozen most of the time. Both QUIC versions stay at 100%. So QUIC wins, and it wins big.

But look at the green line. That's QUIC with just one stream, the version that still has head-of-line blocking, and it does just as well.

*[Point at the right panel.]*
When I doubled the bitrate, single-stream QUIC did the best of all: 62% on time, versus 27% for per-chunk QUIC and 18% for TCP.

So QUIC's advantage isn't coming from the per-chunk streams. It's coming from something else in QUIC, most likely how it recovers from lost packets.

## Slide 8: Result 2: RTT (1:15)
*[Figure: `1_ontime_vs_loss_by_rtt.png`.]*

Next I added network delay, the round-trip time. Each panel is a different delay: 20, 80 and 160 milliseconds.

At 20 milliseconds, everyone plays 100%, even at five percent loss.

At 80, TCP breaks at five percent loss and QUIC doesn't.

At 160, things fall apart much sooner. At just two percent loss, single-stream QUIC plays 73%, per-chunk QUIC 45%, and TCP 32%. By three and a half percent, everyone has failed.

So more delay moves the breaking point earlier, and QUIC's advantage shows up in a band just before that point. When the network is fine, nobody needs help. When it's terrible, nothing helps. And once again, single-stream QUIC is at least as good as per-chunk QUIC everywhere.

## Slide 9: Result 3: NAT traversal (0:50)
*[Figure: `5_nat_traversal.png`.]*

Real peers sit behind home routers, called NATs, so they can't just connect to each other directly. I used hole punching, where both peers reach out at the same moment so each router lets the other one in.

Each row here is a pair of router types. With no loss, on the left, almost every pair connects 100% of the time with both TCP and QUIC. The two pairs that fail involve a "symmetric" router, and they fail for both transports. The faded bars show the relay server rescuing those.

So the router type decides whether you connect, not TCP versus QUIC.

On the right, at five percent loss, QUIC dips a little. That's a bug in my own connection logic, not in QUIC, and I'm still fixing it.

## Slide 10: Result 3: connection time (0:30)
*[Figure: `6_punch_time.png`.]*

Where QUIC does win here is speed. QUIC connects in about 80 milliseconds, which is one round trip. TCP with encryption takes about 200, two and a half round trips, because TCP and TLS each do their own handshake and QUIC does both at once. For someone joining a stream, that's a faster start.

## Slide 11: Takeaways (0:50)
*[Suggested slide text:*
- *QUIC helps when the network struggles: 100% vs 23% on time at 5% loss*
- *But not because of per-chunk streams: single-stream QUIC does just as well or better*
- *QUIC connects faster; NAT success is the same for both*
- *Caveats: emulated network, 10 peers, random loss, one QUIC implementation]*

So, three takeaways.

One: QUIC really does help peer-to-peer live streaming when the network is struggling. At five percent loss it's 100% versus 23%.

Two: it's not for the reason I expected. The per-chunk streams aren't what helps. Single-stream QUIC does just as well or better.

Three: QUIC connects faster, and getting through home routers works the same for both.

A few caveats: this is an emulated network with ten peers, random loss only, and one QUIC implementation. The next step is figuring out exactly what inside QUIC is doing the work.

Thank you. I'm happy to take questions.
