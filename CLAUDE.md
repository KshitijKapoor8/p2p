# p2ps: QUIC-native mesh P2P live streaming (research build)

This is a graduate networking research system, not a product. The research question:

> In a mesh P2P live-streaming overlay, how much does per-chunk QUIC stream multiplexing improve playback continuity and latency compared to a TCP-based design, and how do packet loss and RTT change that benefit?

Hypotheses H1–H4 are **frozen** in `docs/DESIGN.md` §1. Never edit them. Record any change of view in `docs/JOURNAL.md` and `docs/RESULTS.md` instead.

## Layout
- `crates/`: Cargo workspace (Rust, tokio, quinn, rustls). Crates: `p2ps-proto`, `p2ps-transport`, `p2ps-source`, `p2ps-rendezvous`, `p2ps-peer`, `p2ps-sched`, `p2ps-metrics`, `p2ps-harness`.
- `netlab/`: Linux netns, nftables NAT and tc netem testbed scripts. Needs root or `CAP_NET_ADMIN`.
- `configs/`: committed TOML experiment and sweep configs. Every run is defined by one of them.
- `results/`: raw JSONL and manifests. Gitignored and never hand-edited.
- `analysis/`: Python (uv, polars or pandas, matplotlib). Reads only `results/`.
- `docs/`: DESIGN, PLAN, JOURNAL (lab notebook), RELATED_WORK, THREATS, RESULTS, and `reviews/<milestone>.md`.

## Commands
```sh
cargo build --release
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
sudo netlab/up.sh configs/netlab/default.toml   # /netlab-up
sudo netlab/down.sh                             # /netlab-down
sudo ./target/release/p2ps-harness run configs/<exp>.toml      # /run-exp
sudo ./target/release/p2ps-harness sweep configs/<sweep>.toml  # /sweep
uv run --project analysis analysis/plots.py results            # /plots
```
`uv` is required for analysis. Install it with `pacman -S uv` or `pipx install uv`.

## Fairness rules (non-negotiable; the methodology-reviewer enforces them)
- **Same congestion control** on both transports: quinn is configured with Cubic to match Linux TCP's default (set `net.ipv4.tcp_congestion_control=cubic` in every netns). Record it in each manifest. If feasible, run one sensitivity sweep with BBR on both.
- **Same encryption:** TCP uses TLS 1.3 (rustls) with the same crypto provider, cipher suite (TLS13_AES_128_GCM_SHA256), certificate type, and no resumption or 0-RTT on either.
- `TCP_NODELAY` is on. Socket buffers and flow-control windows are set explicitly and equal across arms (see DESIGN §5).
- **Identical application logic:** peer, scheduler and playout code is transport-agnostic, generic over the `Transport` trait. Only the `Transport` impl changes between arms. No `match transport_kind` outside `p2ps-transport` and `p2ps-harness`.
- Same chunk sizes, neighbor sets, seeds and network conditions across arms. Use paired runs (same seed ⇒ same graph, same chunk trace, same join times).
- Report connection setup (handshake RTTs) separately from steady state, and exclude the warm-up from steady-state metrics.

## Rules
- **Never fabricate results.** If an experiment fails or the data looks wrong, record it in `docs/JOURNAL.md` and investigate. A surprising result is a finding, not a bug to tune away. Invalid runs are flagged, never deleted.
- Interfaces (the `Transport` trait, wire protocol, metrics schema) are frozen once committed. Changes go through the `architect` agent and get a JOURNAL entry.
- Use conventional commits, small and often. Tag milestones `m75`, `m100`, `m125` only after `docs/reviews/<m>.md` has no open blocking issues.
- Add one dated JOURNAL entry per significant decision, bug or surprising result: what, why, and the alternatives considered.

## Current budget defaults (2026-11-27 session; revisit later)
The stream lasts 30 s per run (120 s for the real sweep). N=10 peers, k=4. TCP-N is a secondary sweep only. The mini-sweep comes before the full core sweep; see `docs/PLAN.md`.

## Shell note
In this environment `ls` is aliased to `eza` and can hang under the agent shell. Use `command ls`.
