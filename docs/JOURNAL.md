# Lab journal

## 2026-11-27: Phase 0 setup and scope decisions
- **Budget.** The PI gave a 2–3 h session for now, with more later. Defaults:
  - Runs stream for 30 s in this session and 120 s in the real sweep.
  - N=10 peers, k=4.
  - TCP-N is a secondary sweep only.
  - A 45-run exploratory mini-sweep comes before the 900-run core sweep.
  - *Alternatives considered:* a 60 s or 300 s run length, and N=20 or N=50. All were rejected as infeasible inside the budget.
- **Agent registration.** Agents defined in `.claude/agents/` do not register until the session reloads. In this session, delegated work runs as `general-purpose` agents told to follow the corresponding agent file. Literature research ran this way.
- **Related work** (RELATED_WORK.md §7). The gap is **narrow**: multistreaming is already known to remove HoL (SCTP, HTTP/3, MoQ/WARP). As a result:
  - The framing shifts to quantifying HoL in mesh-pull P2P.
  - **Hop amplification** (M5b) and **control-path latency** (M7) were added as metrics.
  - **QUIC-single-data** and **QUIC-multi-RR** were added as secondary ablations.
  - Deadline-ordered stream priorities are the QUIC-multi default.
  - RESET_STREAM cancellation is deferred as an M100+ extension, because it changes application behaviour.
- **NAT traversal: reimplement, not reuse.** A minimal DCUtR-style rendezvous is shared by both transports.
  - iroh was rejected: it has no TCP arm, uses a different QUIC stack, and relays over TCP.
  - libp2p was rejected: it forces yamux onto TCP, which changes the TCP arm.
- **NATs absent from the H1–H3 transport experiments.** Peers are public there, to remove the NAT confound. NATs are used only for the H4 matrix and the M75 punch demonstration.
- **Primary-metric choice.** M1 uses a fixed-lag deadline `pub(s)+Δ+slack` rather than the stall-adjusted playout schedule. With a fixed lag, the deadline cannot shift with each arm's stall history. Stall-based measures are reported separately (M4, M5).
- **Environment note.** In the agent shell, `ls` (aliased to eza) hangs; use `command ls`. `uv` is not installed yet.

## 2026-11-27: Interface freeze
- **Blocker found: netlab cannot run until a reboot.** The running kernel is 6.18.54, but `/lib/modules/6.18.54-1-lts` was removed by a package upgrade (6.18.65 is installed). As a result `veth`, `sch_netem`, `sch_tbf` and `nft_masq` cannot be loaded, even as root.
  - Rootless netns via `unshare --user --map-root-user --net --mount` (tmpfs on /run for `ip netns`) worked up to `ip link add type veth`.
  - So **after a reboot, netlab can run without sudo**, provided the modules are loaded. In a user namespace they won't autoload, so the PI may need a one-time `modprobe veth sch_netem sch_tbf nft_masq nft_chain_nat`, or a modules-load.d entry.
  - Until then, the smoke test runs on loopback with no emulation. That is valid only as the 0-loss sanity check, not as an experiment.
- **Neighbor graph computed by the harness, not the online rendezvous**, for the transport experiments. *Why:* this guarantees an identical graph per seed across arms and removes a moving part from H1–H3. *Alternative:* rendezvous-assigned neighbors, which are order-dependent at join time. The online rendezvous remains in scope for the H4 punching experiments.
- **`TransportKind` contents.** QuicMulti, QuicMultiRr, QuicSingle, QuicSingleData and Tcp. TCP-N is not in the enum yet; it is a secondary arm, added when needed through the architect agent.
- **`Conn` API.** `send_chunk(c, prio)` resolves on handoff to the transport, not on ACK. `sent_ns` is stamped by the application at enqueue time, so sender-side queueing (including HoL in the TCP send buffer) is counted in M7 and in the chunk's `rx − sent`.

## 2026-11-27: sched, source, rendezvous implementation notes
- **`build_graph` algorithm differs from the DESIGN §7 prose.** DESIGN describes join-order attachment ("`min(k, joined)` neighbors among peers already joined plus the source"). The implementation is instead a seeded greedy fill: nodes are visited in a random order, and each one links uniformly to non-adjacent nodes that still have spare degree, until it reaches its cap (k, or k_src for node 0). Attempt `a` uses seed `seed + a`, and we retry up to 1000 times until the graph is connected and the source has at least one neighbor. *Why:* the orchestrator specified it, and it does not depend on join times, which are drawn separately. *Alternative:* join-order attachment as in the prose. Both give the same graph in every arm for the same seed, so fairness is unaffected. The DESIGN wording should be reconciled by the architect.
- **Rarest-first ties.** A seeded shuffle followed by a stable sort on holder count. Ties are random, but deterministic per seed. EDF ties are broken by seq.
- **`assign` tie order.** The tied holders are deduplicated and sorted by ascending PeerId before `tiebreak(n)` picks among them. `tiebreak` is only called when n > 1, and its result is reduced mod n.
