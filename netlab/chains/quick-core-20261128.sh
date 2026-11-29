#!/usr/bin/env bash
# Tonight's quick core sweep (JOURNAL 2026-11-28 "quick core"): 180 runs, ~6.6 h, then figures.
# Start it with:  netlab/chains/quick-core-20261128.sh   (from the repo root, leave the machine idle)
# Logs: results/quick-core-logs/; status.txt gets one "STEP <name> EXIT <code>" line per step.
set -uo pipefail
cd "$(dirname "$0")/../.."
L=results/quick-core-logs; mkdir -p "$L"
st() { echo "$(date -u +%FT%TZ) STEP $1 EXIT $2" | tee -a "$L/status.txt"; }
step() { local n=$1; shift; "$@" > "$L/$n.txt" 2>&1; st "$n" $?; }

# 0. Wait for the H4 v4 chain if it is still running (one testbed at a time).
while pgrep -f 'chains/h4-v4-20261128.sh' >/dev/null; do sleep 30; done
st wait-h4v4 0

# 1. Provenance: HEAD, binary hash, HyStart state (THREATS #28; 0 = off = fair to quinn Cubic).
{ echo "HEAD $(git rev-parse HEAD) dirty=[$(git status --porcelain -- crates netlab configs | tr '\n' ' ')]"
  sha256sum target/release/p2ps-harness
  echo "tcp_cubic.hystart=$(cat /sys/module/tcp_cubic/parameters/hystart)"; } > "$L/provenance.txt"
st provenance 0

# 2. The sweep (binary built from a clean tree at f32d6c8's crates).
step sweep netlab/session.sh 11 target/release/p2ps-harness sweep configs/sweeps/quick-core.toml --out results

# 3. Analysis and slide figures (read results only).
step plots uv run --project analysis analysis/plots.py results/quick-core
step slides uv run --project analysis analysis/slides.py
st done 0
