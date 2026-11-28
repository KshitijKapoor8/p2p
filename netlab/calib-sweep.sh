#!/usr/bin/env bash
# Per-cell stack calibration for a sweep (run inside netlab/session.sh 3): single-connection bulk
# goodput of TCP vs QUIC-single, no rate cap, 30 s, for each loss x rtt x burst x seed.
# Usage: calib-sweep.sh <out.jsonl> "<losses>" "<rtts>" "<bursts>" "<seeds>"
set -euo pipefail
out=$1 losses=$2 rtts=$3 bursts=$4 seeds=$5
mkdir -p "$(dirname "$out")"
for s in $seeds; do for l in $losses; do for r in $rtts; do for b in $bursts; do
  BULK_OUT=$out netlab/bulk.sh "$r" "$l" "$b" 100 100 30 "$s" tcp quic-single
done; done; done; done
