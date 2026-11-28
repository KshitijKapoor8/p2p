# PLAN

Each phase ends with a verification item. Milestones are tagged only after the methodology review has no blocking issues.

## Phase 0: Research and design (this commit)
- [x] Agent team (`.claude/agents/`), hooks, slash commands, CLAUDE.md
- [x] RELATED_WORK.md (with gap statement), DESIGN.md (H1–H4 frozen), THREATS.md, JOURNAL.md
- [ ] **Verify:** approval from the PI → then the interface-freeze commit

## Interface freeze (first step after approval, ~20 min, main thread)
1. Create the workspace skeleton: all 8 crates compile with empty bodies.
2. `p2ps-proto`: message types plus the encode/decode signatures.
3. `p2ps-transport`: the `Transport` / `Conn` / `ConnStats` / `PunchPlan` traits and types.
4. `p2ps-metrics`: the event enum (DESIGN §8 schema) and the `Clock` type.
5. `p2ps-sched`: the `Scheduler` trait.
6. Commit as `feat: freeze interfaces` and add a JOURNAL entry.
7. **Verify:** `cargo clippy -D warnings` and `cargo test` both pass.

## M75: QUIC data path, end to end

Parallel worktrees, one `rust-implementer` each. Wave 1 is independent; wave 2 depends on wave 1.

| Wave | Task | Owner |
|---|---|---|
| 1 | `p2ps-proto`: codec plus round-trip and fuzz-ish tests | rust-implementer |
| 1 | `p2ps-metrics`: JSONL writer, CLOCK_MONOTONIC | rust-implementer |
| 1 | `p2ps-sched`: 4 schedulers plus tests | rust-implementer |
| 1 | `p2ps-source`: seeded lognormal trace, publisher | rust-implementer |
| 1 | `netlab/`: up/down for the flat topology, netem/tbf per DESIGN §9, loss/RTT verify | netlab-engineer |
| 2 | `p2ps-transport`: QUIC-multi and QUIC-single (TLS config shared); loopback tests | rust-implementer |
| 2 | `p2ps-rendezvous`: registration, seeded neighbor graph, UDP reflection | rust-implementer |
| 3 | `p2ps-peer`: pull loop and playout (generic over `T`) | main thread + rust-implementer |
| 3 | `p2ps-harness`: run/node, manifest, netns spawn | main thread |
| 4 | NAT netns (port-restricted cone, symmetric) plus natprobe; UDP punch via rendezvous | netlab-engineer + rust-implementer |
| 4 | `analysis/`: load JSONL → M1–M5 → one on-time-ratio plot | main thread |

**Verify M75:**
- Unit tests and clippy pass.
- Smoke: N=10, 0% loss, RTT 20 ms, QUIC-multi, 30 s. On-time ratio is about 100% (sanity), and one plot is produced.
- Measured netem loss matches the configured value.
- natprobe labels the cone and symmetric NATs correctly.
- A punch between two cone peers succeeds.
- methodology-reviewer → `docs/reviews/m75.md`, then tag `m75`.

## M100: Comparison
- TCP transport (TLS 1.3, NODELAY, buffers), TCP simultaneous open, relay fallback (UDP datagram relay for QUIC, TCP splice for TCP), and relayed-byte accounting.
- Client–server baseline config (k=1 to the source).
- **Sanity sweep:** every arm at 0 loss and 20 ms reaches about 100% on-time; CPU < 80%.
- **Budget mini-sweep (exploratory):** 3 arms × loss {0, 2, 5}% × RTT 80 ms × random × 5 seeds = 45 runs × ~40 s ≈ 30 min.
- **Full core sweep (confirmatory):** 3 arms × loss {0, 0.5, 1, 2, 5}% × RTT {20, 80, 200} × {random, GE} × 10 seeds = 900 runs × ~130 s ≈ 33 h serial.
- **Secondary sweeps:**
  - TCP-N, QUIC-single-data and QUIC-multi-RR at the 2% / 80 ms cell.
  - k ∈ {2, 4, 8}.
  - Scheduler ∈ 4.
  - D ∈ {0.5, 1, 2} s.
  - N ∈ {10, 20, 50}.
  - Churn.
  - `max_inflight` ∈ {1, 2, 4, 8}.
  - BBR (if feasible).
- **H4 matrix:** NAT pair classes {cone–cone, cone–sym, sym–sym} × {UDP, TCP} × 20 attempts.
- `docs/RESULTS.md`: H1–H4 with figures and CIs, plus a list of what an optimal system would need.
- **Verify:** methodology review passes, then tag `m100`.

## M125 (optional)
Run the same harness on ≥ 3 cloud regions (with no netem) and compare against emulation cells with matched RTT and loss.

## Status at stop (2026-11-27, late)
Done:
- Phase 0 complete.
- All crates implemented, including the rendezvous and QUIC punching.
- Netlab runs rootless and is calibrated (review B4 closed). NAT emulation is verified for eim, edm, eim-adf and eim-eif.
- Pre-M75 review: blocking items B1–B5 are closed (B1 by argument), and non-blocking N1–N10 are addressed.

Running unattended: the mini-sweep (`configs/sweeps/mini.toml`, 120 runs, about 4.4 h), followed by stack calibration (`results/mini-calib/calib.jsonl`). Logs are in `results/mini-logs/`.
- Check progress with `tail results/mini-logs/sweep.txt`.
- Stop it with `pkill -f "p2ps-harness sweep"`. Completed runs are kept, and session.sh tears down the netns.

## Next session: first tasks, in order
1. Check `results/mini-logs/` for VERIFY-PASS, SWEEP-EXIT, and CALIB-EXIT. Run `uv run --project analysis analysis/plots.py results/mini`, then the integrity review (experiment-runner).
2. Add a normalised-load analysis: join `results/mini-calib/calib.jsonl` (per-stack goodput per loss level) so that on-time can be plotted against ρ = bitrate / capacity. Write the exploratory findings for H1 and H3 in `docs/RESULTS.md`, and state that H2 is not testable at n=5.
3. H4 punch matrix (UDP). Build to a separate target dir: `CARGO_TARGET_DIR=target-punch cargo build --release`. Then run `P2PS_NAT="1:eim 2:eim 3:edm 4:edm 5:eim-eif 6:eim-adf" netlab/session.sh 7 netlab/punch-matrix.sh target-punch/release/p2ps-harness results/h4-punch 20 quic-multi`. **The script is untested.**
4. Harness NAT integration. NATed nodes have private address 192.168.i.2, so `config.rs` `addr()` must use rendezvous-learned addresses for streaming runs behind NATs. This goes through the architect.
5. Methodology review for M75, then tag `m75`.
6. M100: TCP simultaneous open (a manual test already works for eim↔eim), relay fallback, the client–server baseline, and M6.

## This session's budget (~2–3 h total)
Phase 0 takes about 45 min, followed by the interface freeze and M75 waves 1–3 plus a smoke plot. NAT punching, TCP and the sweeps are expected to carry over to the next session.
