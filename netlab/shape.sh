#!/usr/bin/env bash
# Apply link conditions (DESIGN §9) to every access link.
# Usage: shape.sh <rtt_ms> <loss_pct> <random|ge> <up_mbps> <down_mbps> <src_up_mbps> [seed]
# seed: netem PRNG seed base; qdisc (node i, dir d) gets seed*1000 + 2i + d, so paired arms of a
# run see the same per-qdisc loss PRNG streams (THREATS #5). Omitted = kernel-random.
# Qdiscs live only in the socket-free access netns p2ps-m<i>: b<i> egress = upload, a<i> egress =
# download. A node-to-node packet crosses 2 netem qdiscs (sender upload, receiver download), so each qdisc gets one-way delay rtt/4 and loss p_link = 1 - sqrt(1 - p).
# GE: simple Gilbert model, loss 100% in Bad, mean burst 4 packets (r = 25%), p = L*r/(1-L).
set -euo pipefail
rtt=$1 loss=$2 burst=$3 up=$4 down=$5 srcup=$6 seed=${7:-}
read -r d pl gp gr <<<"$(python3 -c "
import math
rtt,L=$rtt,$loss/100
pl=1-math.sqrt(1-L)
r=0.25
p=pl*r/(1-pl) if pl<1 else 1
print(f'{rtt/4:.3f} {100*pl:.6f} {100*p:.6f} {100*r:.6f}')")"
lossarg=()
if [[ $(python3 -c "print(1 if $loss>0 else 0)") == 1 ]]; then
  if [[ $burst == ge ]]; then lossarg=(loss gemodel "${gp}%" "${gr}%" 100% 0%); else lossarg=(loss random "${pl}%"); fi
fi
# tbf queue: explicit byte limit = 100 ms at line rate (not latency=, which iproute2 sizes as
# rate*latency + burst, i.e. up to ~165 ms at 4 Mbps; calibration 2026-11-27).
apply() { # ns dev rate_mbps qdisc_index
  local ns=$1 dev=$2 rate=$3 qi=$4
  local seedarg=()
  [[ -n $seed ]] && seedarg=(seed $((seed * 1000 + qi)))
  ip netns exec "$ns" tc qdisc del dev "$dev" root 2>/dev/null || true
  ip netns exec "$ns" tc qdisc add dev "$dev" root handle 1: netem delay "${d}ms" "${lossarg[@]}" "${seedarg[@]}" limit 100000
  ip netns exec "$ns" tc qdisc add dev "$dev" parent 1: handle 10: tbf rate "${rate}mbit" burst 32kb limit "$(awk -v r="$rate" 'BEGIN{l=int(r*1e6/8*0.1); if (l<33000) l=33000; print l}')"
}
for ns in $(ip netns list | awk '{print $1}' | grep '^p2ps-n'); do
  i=${ns#p2ps-n}
  if [[ $i == 0 ]]; then apply "p2ps-m$i" "b$i" "$srcup" $((2 * i)); else apply "p2ps-m$i" "b$i" "$up" $((2 * i)); fi
  apply "p2ps-m$i" "a$i" "$down" $((2 * i + 1))
done
echo "shaped: rtt=${rtt}ms loss=${loss}% ($burst) per-qdisc delay=${d}ms loss=${pl}% seed=${seed:-random}"
