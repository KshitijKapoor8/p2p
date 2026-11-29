#!/usr/bin/env bash
# Unattended overnight chain (JOURNAL 2026-11-28). Each step logs to results/overnight-logs/<step>.txt
# and prints "STEP <name> EXIT <code>" to results/overnight-logs/status.txt. A failing step does not
# stop later independent steps. Run from the repo root.
set -uo pipefail
cd "$(dirname "$0")/../.."
L=results/overnight-logs; mkdir -p "$L"
st() { echo "$(date -u +%FT%TZ) STEP $1 EXIT $2" | tee -a "$L/status.txt"; }
step() { local n=$1; shift; "$@" > "$L/$n.txt" 2>&1; st "$n" $?; }

# 0. Wait for the running mini-sweep + calibration chain (its command line mentions mini-logs).
while pgrep -f 'mini-logs/verify.txt' >/dev/null; do sleep 30; done
st wait-mini 0

# 1. Preserve the mini-sweep binary (87ad37e) before any rebuild.
mkdir -p target-mini
cp -p target/release/p2ps-harness target-mini/p2ps-harness
n=$(strings target-mini/p2ps-harness | grep -c 87ad37e4fe80cb7817bf22f46f0e7b11b5e5a16c); [[ $n -gt 0 ]]; st keep-87ad37e-binary $?  # no grep -q under pipefail (SIGPIPE, m75 R-N7)
OLD=target-mini/p2ps-harness

# 2. Re-run the CPU-INVALID mini cell, all 4 arms, same binary.
step mini-rerun netlab/session.sh 11 $OLD sweep configs/sweeps/mini-rerun.toml --out results

# 3. M75 gate B6: clean tree -> release build, tests, clippy at HEAD.
if [[ -z "$(git status --porcelain)" ]]; then st clean-tree 0; else git status --porcelain > "$L/dirty.txt"; st clean-tree 1; fi
echo "HEAD $(git rev-parse HEAD)" > "$L/head.txt"
step build cargo build --release
step test cargo test --workspace
step clippy cargo clippy --workspace --all-targets -- -D warnings
NEW=target/release/p2ps-harness

# 4. M75 gate B4: NAT behaviour verification with raw JSON kept.
step natverify env P2PS_NAT="1:eim 2:edm 3:eim-eif 4:eim 5:edm 6:eim-adf" netlab/session.sh 9 netlab/natverify.sh

# 5. M75 gate B6: RTT 20 ms QUIC-multi smoke (PLAN).
step smoke-rtt20 netlab/session.sh 11 $NEW run configs/smoke-rtt20.toml --out results

# 6. H4 re-run with provenance: both directions, relay on, 0% and 5% loss (current tie-break rule).
for loss in 0 5; do
  step h4-loss$loss env RELAY=1 PUNCH_LOSS=$loss P2PS_NAT="1:eim 2:eim 3:edm 4:edm 5:eim-eif 6:eim-adf" \
    netlab/session.sh 7 netlab/punch-matrix.sh $NEW results/h4-v3-loss$loss 20 tcp quic-multi
done

# 7. Mini-sweep seeds 6-10 with the same 87ad37e binary (pooled n=10 per cell), ~4.5 h.
step mini-s6-10 netlab/session.sh 11 $OLD sweep configs/sweeps/mini-s6-10.toml --out results

# 8. Analysis (reads results only).
step plots uv run --project analysis analysis/plots.py results/mini
step load uv run --project analysis analysis/load.py results/mini results/mini-calib/calib.jsonl
for loss in 0 5; do step punch-loss$loss uv run --project analysis analysis/punch.py results/h4-v3-loss$loss; done
st done 0
