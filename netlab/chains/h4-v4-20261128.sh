#!/usr/bin/env bash
# Pre-registered H4 v4 plan (JOURNAL 2026-11-28, tie-break v2), run before the quick-core sweep.
# Logs: results/h4v4-logs/<step>.txt, one "STEP <name> EXIT <code>" line per step in status.txt.
set -uo pipefail
cd "$(dirname "$0")/../.."
L=results/h4v4-logs; mkdir -p "$L"
st() { echo "$(date -u +%FT%TZ) STEP $1 EXIT $2" | tee -a "$L/status.txt"; }
step() { local n=$1; shift; "$@" > "$L/$n.txt" 2>&1; st "$n" $?; }
MAP="1:eim 2:eim 3:edm 4:edm 5:eim-eif 6:eim-adf 7:edm 8:eim"
V3P="1,2 1,5 1,6 1,3 3,1 3,4 5,3 3,5 6,3 3,6"; NEWP="5,7 7,5 6,7 7,6 3,8 8,3"
NEW=target/release/p2ps-harness OLD=target-v3/p2ps-harness
echo "HEAD $(git rev-parse HEAD) dirty=[$(git status --porcelain -- crates netlab | tr '\n' ' ')]" > "$L/head.txt"

# 1. Old-rule binary (h4-v3 = 6901387) for the control, built in a throwaway worktree.
if [[ ! -x $OLD ]]; then
  W=$(mktemp -d); git worktree add -q --detach "$W" 6901387
  ( cd "$W" && taskset -c 14,15 nice -n 19 cargo build --release -j 2 -p p2ps-harness ) > "$L/build-v3.txt" 2>&1
  mkdir -p target-v3 && cp -p "$W/target/release/p2ps-harness" $OLD; st build-v3 $?
  git worktree remove -f -f "$W"
fi

# 2. natverify on the v4 map (must PASS first).
step natverify env P2PS_NAT="$MAP" netlab/session.sh 9 netlab/natverify.sh
grep -q "ALL PASS" "$L/natverify.txt" || { st natverify-gate 1; exit 1; }

# 3. H4 v4 (tie-break v2). quic-single only at 0% (check).
step h4-v4-loss0 env RELAY=1 PUNCH_LOSS=0 P2PS_NAT="$MAP" PAIRS="$V3P $NEWP" \
  netlab/session.sh 9 netlab/punch-matrix.sh $NEW results/h4-v4-loss0 20 tcp quic-multi quic-single
step h4-v4-loss5 env RELAY=1 PUNCH_LOSS=5 P2PS_NAT="$MAP" PAIRS="$V3P $NEWP" \
  netlab/session.sh 9 netlab/punch-matrix.sh $NEW results/h4-v4-loss5 20 tcp quic-multi

# 4. Old-rule control: the 6 new pairs with the h4-v3 binary. Its embedded punch-matrix.sh is the
#    current one, so TIEBREAK=v1 sets the manifest label.
for loss in 0 5; do
  step h4-v3b-loss$loss env TIEBREAK=v1 RELAY=1 PUNCH_LOSS=$loss P2PS_NAT="$MAP" PAIRS="$NEWP" \
    netlab/session.sh 9 netlab/punch-matrix.sh $OLD results/h4-v3b-loss$loss 20 tcp quic-multi
done
for r in h4-v4-loss0 h4-v4-loss5 h4-v3b-loss0 h4-v3b-loss5; do
  step punch-$r uv run --project analysis analysis/punch.py results/$r
done
st done 0
