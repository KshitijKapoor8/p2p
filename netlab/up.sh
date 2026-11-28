#!/usr/bin/env bash
# Topology (DESIGN §9): core netns p2ps-rt with bridge br0. Node i (i=0 is the source):
#   p2ps-n<i> [v<i>] ==veth== [a<i>] p2ps-m<i> (L2 bridge "acc") [b<i>] ==veth== [c<i>] p2ps-rt/br0
# p2ps-m<i> is an "access link" namespace with NO sockets: all netem/tbf qdiscs live there
# (b<i> egress = upload, a<i> egress = download), so neither TCP nor UDP endpoints can observe
# local qdisc drops/backpressure (fairness, THREATS #4).
# Idempotent: tears down any previous p2ps- state first. Cleans up on failure.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
n=${1:?usage: up.sh <n_nodes>}
trap 'echo "up.sh failed; tearing down" >&2; "$here/down.sh"' ERR
"$here/down.sh" >/dev/null 2>&1 || true
ip netns add p2ps-rt
ip -n p2ps-rt link add br0 type bridge
ip -n p2ps-rt link set br0 up
ip -n p2ps-rt link set lo up
for ((i = 0; i < n; i++)); do
  ns=p2ps-n$i acc=p2ps-m$i
  ip netns add "$ns"
  ip netns add "$acc"
  ip link add "v$i" netns "$ns" type veth peer name "a$i" netns "$acc"
  ip link add "b$i" netns "$acc" type veth peer name "c$i" netns p2ps-rt
  ip -n "$acc" link add acc type bridge
  ip -n "$acc" link set "a$i" master acc up mtu 1500
  ip -n "$acc" link set "b$i" master acc up mtu 1500
  ip -n "$acc" link set acc up
  ip -n p2ps-rt link set "c$i" master br0 up mtu 1500
  ip -n "$ns" addr add "10.0.$((i / 200)).$((10 + i % 200))/16" dev "v$i"
  ip -n "$ns" link set "v$i" up mtu 1500
  ip -n "$ns" link set lo up
  # Fairness (DESIGN §5): same CC and no slow-start-after-idle for kernel TCP, ECN off.
  ip netns exec "$ns" sysctl -qw net.ipv4.tcp_congestion_control=cubic \
    net.ipv4.tcp_slow_start_after_idle=0 net.ipv4.tcp_ecn=0
  # No segmentation offloads anywhere on the path, so every qdisc sees individual MTU-sized packets
  # for BOTH transports. tx-udp-segmentation is separate from gso/tso: left on, quinn's UDP-GSO
  # super-packets reach netem unsegmented and are dropped as a unit (correlated loss for QUIC only).
  for x in "$ns v$i" "$acc a$i" "$acc b$i" "p2ps-rt c$i"; do
    set -- $x
    ip netns exec "$1" ethtool -K "$2" tso off gso off gro off tx-udp-segmentation off >/dev/null
    if ip netns exec "$1" ethtool -k "$2" | grep -Eq '^(tcp-segmentation-offload|generic-segmentation-offload|generic-receive-offload|tx-udp-segmentation): on'; then
      echo "offload still on for $2 in $1" >&2; exit 1
    fi
  done
done
echo "netlab up: $n nodes"
