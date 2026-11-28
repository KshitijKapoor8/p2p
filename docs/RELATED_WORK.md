# Related Work

Scope: a mesh-pull P2P live-streaming overlay (k≈4 neighbours, buffer maps, 1 s chunks pulled from a sliding window). The question is whether giving each chunk its own QUIC unidirectional stream improves on-time delivery and latency over TCP+TLS 1.3, with a QUIC single-ordered-stream ablation that isolates head-of-line (HoL) blocking. A secondary question is NAT traversal.

Citations marked `[unverified]` have a detail (DOI, venue, page, exact claim) that I could not confirm from a primary source while writing this. Treat those details as provisional.

---

## 1. Mesh-pull P2P live streaming

- **CoolStreaming/DONet.** Zhang, Liu, Li, Yum, "CoolStreaming/DONet: A Data-driven Overlay Network for Peer-to-Peer Live Media Streaming", IEEE INFOCOM 2005. DOI 10.1109/INFCOM.2005.1498486 `[unverified DOI]`. This is the design our system follows: random partner sets, periodic buffer-map exchange, and a receiver-driven pull scheduler that fetches rarest/most-urgent segments first, within a sliding window.
- **PPLive measurement.** Hei, Liang, Liang, Liu, Ross, "A Measurement Study of a Large-Scale P2P IPTV System", IEEE Trans. Multimedia 9(8), 2007. DOI 10.1109/TMM.2007.907451 `[unverified DOI]`. It reports playback lags of tens of seconds between peers and heavy reliance on a small set of high-capacity peers. Several later papers state that PPLive, PPStream and CoolStreaming carried video over TCP, e.g. the IEICE Trans. letter on NAT-aware peer grouping (https://www.jstage.jst.go.jp/article/transinf/E95.D/12/E95.D_2958/_pdf) `[unverified for the exact per-system attribution]`. This matters because it makes TCP the historically realistic baseline.
- **PPLive/SopCast.** Ali, Mathur, Zhang, "Measurement of Commercial Peer-to-Peer Live Video Streaming", Workshop on Recent Advances in P2P Streaming, 2006 `[unverified venue details]`.
- **PRIME.** Magharei & Rejaie, "PRIME: Peer-to-Peer Receiver-drIven MEsh-based Streaming", IEEE INFOCOM 2007 `[unverified DOI]`. It separates a diffusion phase from a swarming phase and shows that bandwidth and content bottlenecks dominate delivery quality.
- **Mesh vs. tree.** Magharei, Rejaie, Guo, "Mesh or Multiple-Tree: A Comparative Study of Live P2P Streaming Approaches", IEEE INFOCOM 2007 (http://mirage.cs.uoregon.edu/pub/infocom07-treemesh.pdf). Mesh designs consistently outperform multi-tree designs.
- **mTreebone.** Wang, Xiong, Liu, "mTreebone: A Hybrid Tree/Mesh Overlay for Application-Layer Live Video Multicast", IEEE ICDCS 2007 `[unverified venue/year]`. It pushes along a stable-node tree and uses the mesh for recovery.
- **BitTorrent-style live variants.** BiToS: Vlavianos, Iliofotou, Faloutsos, IEEE Global Internet Symposium 2006 `[unverified DOI]`. It splits pieces into a high-priority set (near deadline) and a remaining set. Give-to-Get: Mol, Pouwelse, Meulpolder, Epema, Sips, SPIE/ACM MMCN 2008 `[unverified]`.

**Relevance.** All of this work treats the transport as a black box, almost always TCP, and attributes lateness to scheduling, capacity, or churn. None of it separates transport-induced HoL delay from scheduling delay. That missing separation is the opening for our study.

## 2. QUIC HoL blocking, multiplexing, and QUIC vs. TCP+TLS

**Specs.** QUIC: RFC 9000 (transport), RFC 9001 (TLS), RFC 9002 (loss detection and congestion control). TLS 1.3: RFC 8446. SCTP: RFC 9260 (obsoletes RFC 4960).

**QUIC vs. TCP comparisons, and the pitfalls they flag:**
- **Kakhki et al. (IMC 2017).** Kakhki, Jero, Choffnes, Nita-Rotaru, Mislove, "Taking a Long Look at QUIC", DOI 10.1145/3131365.3131368. QUIC's advantage depended on configuration and was partly explained by different congestion-control state (e.g., gQUIC's MACW). The paper calls for state-machine inference and statistically rigorous, calibrated comparisons. A key lesson is that untuned or mismatched implementations produce misleading verdicts.
- **Rüth et al.** "A First Look at QUIC in the Wild", PAM 2018 (arXiv:1801.05168). Wolsing, Rüth, Wehrle, Hohlfeld, "A Performance Perspective on Web Optimized Protocol Stacks: TCP+TLS+HTTP/2 vs. QUIC", ANRW 2019 (arXiv:1906.07415). Rüth, Wolsing, Wehrle, Hohlfeld, "Perceiving QUIC: Do Users Notice or Even Care?", CoNEXT 2019 (arXiv:1910.07729). Comparing stock TCP to a tuned QUIC is unfair. Tuned TCP ("TCP+": IW32, pacing, tuned buffers, no slow-start-after-idle) closes most of the gap.
- **Yu & Benson (WWW 2021).** "Dissecting Performance of Production QUIC", DOI 10.1145/3442381.3450103. Measured QUIC gains are dominated by implementation and configuration choices and bugs, not by protocol design.
- **Marx et al. (EPIQ 2020).** Marx, Herbots, Lamotte, Quax, "Same Standards, Different Decisions: A Study of QUIC and HTTP/3 Implementation Diversity", DOI 10.1145/3405796.3405828. Fifteen implementations differ widely in congestion control, flow control, and multiplexing/stream scheduling. Root-cause analysis with qlog/qvis is required.
- **Marx et al.** "Resource Multiplexing and Prioritization in HTTP/2 over TCP versus HTTP/3 over QUIC" (https://h3.edm.uhasselt.be/files/ResourceMultiplexing_H2andH3_Marx2020.pdf) `[unverified venue: WEBIST 2019?]`. Independent streams remove transport HoL only for streams whose data was not lost. The stream scheduler (round-robin vs. sequential) can matter as much as, or more than, HoL removal, because round-robin delays the completion of every resource.

**QUIC for media and HoL:**
- **Perkins & Ott.** "Real-time Audio-Visual Media Transport over QUIC", ACM EPIQ 2018, DOI 10.1145/3284850.3284856. This analysis led to RTP-over-QUIC (draft-ietf-avtcore-rtp-over-quic).
- **FlEC.** Michel & Bonaventure `[unverified authors/venue]`, arXiv:2208.07741. It sends one QUIC stream per video frame and shows that per-frame streams alone, with the default round-robin scheduler, still miss deadlines at higher RTTs. Deadline-aware recovery is what fixes it. This is the closest single-path precedent to "one stream per media unit".

**SCTP multistreaming: the direct precedent for our hypothesis.** SCTP introduced the "independent streams within one association" model that QUIC inherits.
- Natarajan et al., "SCTP: An Innovative Transport Layer Protocol for the Web", WWW 2006 (https://www.eecis.udel.edu/~amer/PEL/poc/pdf/WWW2006-SCTPfortheWeb-natarajan.pdf), argues multistreaming removes TCP HoL for HTTP.
- Scharf & Kiesel, "Quantifying Head-of-Line Blocking in TCP and SCTP", draft-scharf-tcpm-reordering-00 (expired), gives analytic models of HoL delay as a function of loss and RTT. We should validate against it: our single-stream ablation vs. per-chunk streams should track that model.
- Rajiullah et al., "Understanding Multistreaming for Web Traffic: An Experimental Study", IFIP Networking/FIT 2017 (slides: https://networking.ifip.org/2017/images/FIT2017-slides/Mohammad-FIT2017.pdf) `[full paper not checked]`. Multistreaming reduces HoL, but SCTP's conservative congestion control inflated page-load times. This is again a congestion-control confound.
- SCTP for scalable video: EURASIP J. Adv. Signal Process. 2013:115 (https://doi.org/10.1186/1687-6180-2013-115) `[unverified authors]`.
- A 2012 httpbis mailing-list post (Belshe, https://lists.w3.org/Archives/Public/ietf-http-wg/2012AprJun/0189.html) argues that multistreaming wins under uniform random loss are an artifact of unrealistic loss models. This is opinion, not a study, but it is the right warning for our loss models.

**WebRTC data channels (SCTP/DTLS, RFC 8831)** are the de facto browser P2P transport and support multiple, optionally unordered, channels. P2P live systems over WebRTC exist, e.g. fybrrStream (arXiv:2105.07558). I found **no study that quantifies per-chunk multistreaming vs. single-stream HoL inside a mesh-pull overlay**, over SCTP or anything else.

## 3. Media over QUIC (MoQ) and WARP

- **WARP.** Curley et al., draft-lcurley-warp-04 (https://datatracker.ietf.org/doc/html/draft-lcurley-warp-04). Segments and groups are sent on independent QUIC streams with priorities, so newer media can preempt older media under congestion.
- **moq-transport.** draft-ietf-moq-transport, latest seen -20 (Aug 2026; https://datatracker.ietf.org/doc/draft-ietf-moq-transport/). It defines a publish/subscribe object model (track → group → subgroup → object). Each subgroup maps to a QUIC stream, and priorities and delivery timeouts can drop stale groups.

**Positioning.** MoQ already standardises the core mechanism we study, "independent QUIC stream per media unit to avoid HoL, with priorities", but in a different topology and control model:

| | MoQ | This project |
|---|---|---|
| Topology | Publisher → relay/CDN tree (fan-out) | Unstructured mesh, peers are both clients and servers |
| Control | Push via subscriptions; relays cache | Receiver-driven pull via buffer maps |
| Endpoints | Public relays (no NAT traversal) | NATed peers (hole punching required) |
| Unit | Group/subgroup (GoP-sized) streams | 1 s chunk = 1 uni stream |

We therefore cannot claim novelty for "stream per media object over QUIC". What remains open is whether that mechanism pays off when (a) each chunk crosses multiple lossy peer hops, (b) the scheduler is pull-based and its control messages (buffer maps, requests) share the connection with bulk data, and (c) degree is small (k≈4), so a single HoL stall on one neighbour link can starve a peer. A thin pointer: arXiv:2505.08990 (distributed filtering with MoQ) still uses relays, not a P2P mesh.

**P2P over QUIC.** libp2p's QUIC transport (rust-libp2p uses quinn) and iroh use QUIC streams for general P2P application traffic, and patents mention QUIC-signalled P2P live streaming. I found no peer-reviewed evaluation of mesh-pull live streaming over QUIC streams vs. TCP. A negative search result is not proof, so treat this as `[searched, not found]`.

## 4. QUIC NAT traversal in Rust

- **draft-seemann-quic-nat-traversal** (-00 Jul 2023, -01 Oct 2023, -02 Mar 2024 with Kinnear; https://datatracker.ietf.org/doc/html/draft-seemann-quic-nat-traversal-02). It does NAT traversal inside QUIC via path validation, adding the ADD_ADDRESS, PUNCH_ME_NOW and REMOVE_ADDRESS frames. It also has an ICE-based mode. Individual draft, not adopted as far as I could verify.
- **QUIC address discovery**: draft-ietf-quic-address-discovery (https://quicwg.org/address-discovery/draft-ietf-quic-address-discovery.html). This is a STUN-equivalent inside QUIC.
- **iroh (n0).** Rust (https://github.com/n0-computer/iroh). It now runs on n0's own QUIC stack "noq" with QUIC multipath and in-QUIC NAT traversal (https://iroh.computer/blog/noq-announcement), documented in draft-bruynooghe-n0-quic-nat-traversal-00 (Jul 2026, informational). Peers start on a relay path, and the relay carries QUIC datagrams over HTTPS/TCP. They learn addresses via QUIC-ADDR-DISCOVERY, probe with off-path PATH_CHALLENGE, then migrate to a direct path.
- **libp2p DCUtR + Circuit Relay v2.** The specs are in github.com/libp2p/specs. Trautwein et al. measured 4.4M traversal attempts in IPFS: arXiv:2510.27500, later the IMC 2026 paper arXiv:2604.12484. Hole-punch success was about 70% ± 7% conditional on relay and address discovery, and **TCP and QUIC success rates were statistically indistinguishable**. This contradicts the folklore that UDP punching is much easier. It is the strongest external reference point for our secondary question.
- **Liang et al.** "Implementing NAT Hole Punching with QUIC", arXiv:2408.01791 `[unverified full author list/venue]`. It compares QUIC and TCP punching and reports that QUIC migration saves 2–3 RTTs on reconnection.

**Recommendation: reimplement a minimal shared punching layer, modelled on DCUtR. Do not reuse iroh, and do not use libp2p as the transport.**

1. **iroh is disqualified for fairness.** It has no TCP arm. Its QUIC stack (noq, multipath, congestion control aware of hole punching) differs from vanilla quinn, so the QUIC arm would gain behaviour that is unrelated to stream multiplexing. Its relay fallback tunnels QUIC over TCP/HTTPS, which reintroduces TCP HoL into the "QUIC" arm whenever a peer is relayed.
2. **libp2p supports both TCP and QUIC under one DCUtR mechanism, but it distorts the TCP arm.** rust-libp2p TCP must be upgraded with Noise or TLS plus a muxer (yamux). The TCP arm would then carry yamux framing and per-stream flow-control windows rather than "one TLS 1.3 connection per neighbour". Its swarm and dial logic also adds timing that we cannot control per arm.
3. **A minimal layer is small and fully symmetric.** One rendezvous server, reached over a long-lived control connection, does three things. It reports each peer's observed reflexive address (STUN binding semantics, RFC 8489). It relays an RTT-timed "Connect/Sync" exchange copied from DCUtR. It tells both peers to fire at the same instant. For the UDP arm, punch probes go from the same `std::net::UdpSocket` that is then handed to `quinn::Endpoint::new`; the designated initiator calls `connect`. For the TCP arm, use TCP simultaneous open: `SO_REUSEADDR`/`SO_REUSEPORT` and connect from the advertised local port, with a listener fallback. The relay fallback should forward UDP datagrams for QUIC and splice TCP for TCP (TURN-like, RFC 8656 semantics), so neither arm is tunnelled over the other's transport.
4. **Validation.** Report our per-NAT-type success matrix next to Ford et al. (below) and Trautwein et al., to show our minimal implementation is not unusually weak.

## 5. NAT behaviour classification and TCP punching

- **RFC 4787** (UDP NAT behavioural requirements). Mapping is endpoint-independent (EIM), address-dependent (ADM), or address-and-port-dependent (APDM). Filtering is classified the same way (EIF/ADF/APDF). It replaces the RFC 3489 "cone/symmetric" taxonomy, which we should report only as aliases.
- **RFC 5382** (TCP NAT behavioural requirements). It covers simultaneous-open handling and unsolicited-SYN behaviour. This is essential for the TCP arm.
- **RFC 5128** (Srisuresh, Ford, Kegel, 2008). State of P2P communication across NATs, including TCP hole punching.
- **RFC 5389**, obsoleted by **RFC 8489** (STUN). **RFC 5780** (NAT behaviour discovery via STUN; classify our netns NATs with it). **RFC 8445** (ICE), **RFC 8656** (TURN).
- **Ford, Srisuresh, Kegel.** "Peer-to-Peer Communication Across Network Address Translators", USENIX ATC 2005 (https://www.usenix.org/legacy/event/usenix05/tech/general/ford.html; arXiv:cs/0603074). About 82% of tested NATs supported UDP hole punching and about 64% supported TCP. That is 2005 hardware. Trautwein et al. (2025/26) find no TCP/QUIC gap in today's wild.

**Testbed note.** Linux netfilter masquerade typically preserves ports, giving EIM-like mapping, and conntrack gives APDF filtering. `random-fully` approximates APDM ("symmetric"). EIF needs explicit DNAT rules `[unverified; confirm with an RFC 5780 probe per configuration]`. Emulated NATs are approximations of home-router behaviour, so they can establish internal validity but not prevalence.

## 6. Implications for our methodology

Pitfalls from the literature that we must control for:

1. **Congestion-control parity** (Kakhki'17; Rajiullah'17). Use the same algorithm in both stacks (CUBIC in quinn and in Linux TCP, or BBR in both). Match the initial window. Enable pacing on both: `fq` qdisc for TCP, quinn's pacer for QUIC. Log cwnd from qlog and from `ss -ti`/tcp_probe.
2. **Slow-start-after-idle and burstiness** (Rüth/Wolsing'19). Chunks are 1 s bursts with idle gaps. Linux `tcp_slow_start_after_idle=1` resets cwnd, and quinn's idle behaviour differs. Set it explicitly and report it, or it will masquerade as a HoL effect.
3. **Stream scheduling and prioritization** (Marx; FlEC). With many concurrent per-chunk streams, round-robin bandwidth sharing can make *all* chunks late, which is worse than sequential delivery. Set quinn stream priority by chunk deadline (earliest-deadline-first). Include a round-robin variant so the HoL benefit is not confounded with scheduler choice.
4. **Flow-control and stream-limit parity.** quinn's per-stream and connection receive windows and `max_concurrent_uni_streams` must exceed the in-flight chunk count. TCP rcvbuf autotuning must not be the binding limit either. A hidden window cap can look like HoL.
5. **Single-stream ablation fidelity.** The QUIC single-stream arm must use byte-identical framing to the TCP arm. Ideally it should share the whole code path above the transport, so that the only difference is that the transport has one ordered byte stream. Also put buffer maps and requests on a separate stream in the multistream arm, and analyse "control HoL" separately.
6. **Loss model realism** (Belshe's critique). Uniform i.i.d. loss flatters multistreaming. Add Gilbert–Elliott bursty loss (`netem loss gemodel`). Apply netem only on egress, or use ifb for ingress. Avoid netem jitter that causes unintended reordering, or report reordering explicitly. Put the rate limit in a separate qdisc (tbf/htb) from netem delay.
7. **Packetization and overhead.** quinn's conservative initial MTU (1200 B) vs. TCP MSS (~1448 B) changes packet counts under loss. Enable PLPMTUD or fix the MTU in both, and report goodput overhead.
8. **Handshake exclusion.** Use long-lived connections with TLS 1.3 on both arms, no 0-RTT, and no TCP Fast Open. Measure setup time separately, as part of the NAT experiments.
9. **Userspace vs. kernel cost** (Yu & Benson; Kakhki). At live-stream bitrates this is unlikely to matter, but log CPU per process and confirm neither arm is CPU-bound, especially with many peers per host.
10. **Implementation diversity** (Marx'20). Results describe quinn plus Linux TCP, not "QUIC vs. TCP". Pin versions, publish configs, and keep qlog/pcaps.
11. **Statistics** (Kakhki'17). Use many seeds per cell and per-chunk lateness distributions (CDFs, tail percentiles), not only means. Give confidence intervals and paired comparisons on identical loss traces where netem seeding allows.
12. **Model check.** Compare the measured single-stream vs. multistream gap to the Scharf & Kiesel analytic HoL model. Large deviations signal a confound.

## 7. Gap statement

The gap is narrow, and we should say so. That independent streams remove transport HoL blocking is established: by SCTP multistreaming studies, by HTTP/3 vs. HTTP/2 work, and for live media specifically by WARP/MoQ and per-frame QUIC streaming. In its bare form our study reduces to "QUIC/SCTP multistreaming is known to fix HoL; we quantify it in mesh-pull P2P." What is genuinely unmeasured, as far as I could find, is the following. (i) How transport HoL on one neighbour link **propagates through a small-degree pull mesh**: delayed chunks delay buffer-map advertisements and downstream requests, so the effect can compound over hops. (ii) How it interacts with a **receiver-driven deadline scheduler**. (iii) Whether the benefit survives **bursty loss, matched congestion control, and NAT-traversed or relayed paths**.

To sharpen the contribution:

- (a) Make the per-hop vs. end-to-end amplification of HoL across overlay depth the headline metric.
- (b) Add a mechanism TCP cannot express: deadline-ordered stream priorities plus `RESET_STREAM`/`STOP_SENDING` cancellation of chunks that will miss playback, re-requested from another neighbour. That turns a measurement into a design result.
- (c) Separate data HoL from control-message HoL.
- (d) For NAT traversal, contribute a controlled, same-mechanism UDP-vs-TCP punching matrix by RFC 4787 class. It complements Trautwein et al.'s in-the-wild finding of TCP/QUIC parity.
