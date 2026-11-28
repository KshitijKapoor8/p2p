#!/usr/bin/env bash
# Short netlab calibration (DESIGN §9, review m75-pre B4): one-way UDP probe n1 -> n2 (crosses
# m1 upload + m2 download = 2 netem qdiscs) for random loss 0/2/5% at one RTT, then a PASS/FAIL
# table of measured vs configured one-way loss and one-way delay (configured = RTT/2).
#   PASS loss:  |measured - p| / p <= 30%   (p = 0: measured < 0.1%)
#   PASS delay: |OWD p50 - RTT/2| / (RTT/2) <= 10%
#   FAIL also if the receiver socket itself dropped packets (UDP RcvbufErrors > 0).
# Usage: netlab/session.sh 3 netlab/verify.sh [count=5000] [rtt_ms=80] [out.json]
#   Needs a live testbed with >= 3 nodes (session.sh provides it). Writes per-cell JSON to out.json
#   (default results/netlab-verify/verify-<UTC>.json). Exit status 1 if any cell FAILs.
# Idempotent: re-shapes every cell from scratch; leaves the last cell's shaping in place.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
count=${1:-5000} rtt=${2:-80}
out=${3:-$(cd "$here/.." && pwd)/results/netlab-verify/verify-$(date -u +%Y%m%dT%H%M%SZ).json}
pps=200 size=1200 port=9000 seed=4242
if ! ip netns list 2>/dev/null | grep -q '^p2ps-n2\b' || ! ip netns exec p2ps-m1 true 2>/dev/null; then
  echo "verify.sh: testbed not up or no CAP_NET_ADMIN. Run: netlab/session.sh 3 netlab/verify.sh" >&2
  exit 2
fi
tmp=$(mktemp -d)
rp=
cleanup() { [[ -n $rp ]] && kill "$rp" 2>/dev/null; rm -rf "$tmp"; }
trap cleanup EXIT
dur=$(( count / pps + 30 ))
for loss in 0 2 5; do
  "$here/shape.sh" "$rtt" "$loss" random 4 20 8 "$seed" >&2
  ip netns exec p2ps-n1 ping -q -c 5 -i 0.2 -W 1 10.0.0.12 >/dev/null 2>&1 || true  # resolve ARP first
  ip netns exec p2ps-n2 python3 "$here/probe.py" recv "$port" "$dur" > "$tmp/$loss.json" &
  rp=$!
  sleep 1
  ip netns exec p2ps-n1 python3 "$here/probe.py" send 10.0.0.12 "$port" "$count" "$pps" "$size" 2>/dev/null
  wait "$rp"; rp=
done
mkdir -p "$(dirname "$out")"
python3 - "$tmp" "$rtt" "$count" "$out" <<'EOF'
import json, sys
tmp, rtt, count, out = sys.argv[1], float(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
cells, ok = [], True
print(f"netlab verify: n1->n2, RTT {rtt:g} ms, random loss, {count} pkts/cell, 1200 B @ 200 pps")
print(f"{'cfg loss':>8} {'meas loss':>9} {'wilson95':>17} {'loss':>4} | {'cfg OWD':>7} {'p50 OWD':>8} {'p99 OWD':>8} {'delay':>5} | rcvbuf")
for p in (0, 2, 5):
    r = json.load(open(f"{tmp}/{p}.json"))
    m, (lo, hi) = r["loss"], r["loss_wilson95"]
    c = p / 100
    lpass = m < 0.001 if c == 0 else abs(m - c) / c <= 0.30
    owd, p50 = rtt / 2, r["owd_ms"]["p50"]
    dpass = p50 is not None and abs(p50 - owd) / owd <= 0.10
    bpass = r["rx_udp_rcvbuferrors"] == 0
    ok &= lpass and dpass and bpass
    print(f"{100*c:7.2f}% {100*m:8.3f}% [{100*lo:6.3f},{100*hi:6.3f}]% {'PASS' if lpass else 'FAIL':>4} | "
          f"{owd:6.2f}ms {p50:7.3f}ms {r['owd_ms']['p99']:7.3f}ms {'PASS' if dpass else 'FAIL':>5} | "
          f"{r['rx_udp_rcvbuferrors']}{'' if bpass else ' FAIL'}")
    cells.append({"rtt_ms": rtt, "loss_cfg": c, "model": "random", "probe": r,
                  "pass_loss": lpass, "pass_delay": dpass, "pass_rcvbuf": bpass})
json.dump({"cells": cells, "pass": ok}, open(out, "w"), indent=1)
print(("ALL PASS" if ok else "SOME FAIL") + f"; per-cell JSON: {out}")
sys.exit(0 if ok else 1)
EOF
