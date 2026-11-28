---
description: Run a parameter sweep (many cells x seeds) from a committed sweep config
argument-hint: <sweep.toml>
---
Delegate to the experiment-runner agent: `cargo build --release`, then `sudo ./target/release/p2ps-harness sweep $ARGUMENTS`. Run it in the background and report progress per cell. When it finishes, write results/<sweep>/integrity.txt and summarize valid/invalid runs per cell. Never re-run cells with tweaked parameters to hide anomalies; report them.
