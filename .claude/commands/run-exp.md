---
description: Run a single experiment from a committed TOML config
argument-hint: <config.toml>
---
Delegate to the experiment-runner agent: run `sudo ./target/release/p2ps-harness run $ARGUMENTS` for the committed config `$ARGUMENTS` (refuse if the config or crates/ is dirty in git). Build first with `cargo build --release`. Afterwards, run the integrity checks (manifest fields, per-peer JSONL present, measured loss vs configured, CPU < 80%) and report the results directory plus any INVALID flags.
