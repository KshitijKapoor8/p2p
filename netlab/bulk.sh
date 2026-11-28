#!/usr/bin/env bash
# Stack calibration (run inside netlab/session.sh 3): single-connection bulk goodput n1 -> n2 for
# each transport under one shaping cell. Usage: bulk.sh <rtt> <loss%> <burst> <up> <down> <secs> <seed> <transports...>
set -euo pipefail
rtt=$1 loss=$2 burst=$3 up=$4 down=$5 secs=$6 seed=$7; shift 7
bin=./target/release/p2ps-harness
tls=$(mktemp -d)
$bin bulk --role gen-tls --transport tcp --addr 0.0.0.0:0 --tls-dir "$tls"
for t in "$@"; do
  netlab/shape.sh "$rtt" "$loss" "$burst" "$up" "$down" "$up" "$seed" >/dev/null
  ip netns exec p2ps-n2 $bin bulk --role server --transport "$t" --addr 10.0.0.12:5000 --tls-dir "$tls" --secs "$secs" > "$tls/$t.json" &
  sp=$!
  sleep 0.5
  ip netns exec p2ps-n1 $bin bulk --role client --transport "$t" --addr 10.0.0.11:0 --remote 10.0.0.12:5000 --tls-dir "$tls" --secs "$secs" || true
  wait $sp || true
  python3 -c "import json,sys; d=json.load(open('$tls/$t.json')); print(f'$t rtt=$rtt loss=$loss% up=$up: goodput {d[\"goodput_mbps\"]:.2f} Mbps over {d[\"secs\"]:.1f}s')"
  if [[ -n ${BULK_OUT:-} ]]; then
    python3 -c "import json; d=json.load(open('$tls/$t.json')); d.update(transport='$t', rtt_ms=$rtt, loss_pct=$loss, burst='$burst', up_mbps=$up, down_mbps=$down, seed=$seed); print(json.dumps(d))" >> "$BULK_OUT"
  fi
done
rm -rf "$tls"
