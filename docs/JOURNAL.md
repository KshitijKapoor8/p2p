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
