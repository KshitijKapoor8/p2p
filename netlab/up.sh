#!/usr/bin/env bash
# Flat topology (DESIGN §9): router netns p2ps-rt with bridge br0; node netns p2ps-n<i> (i=0 is the
# source) attached by veth v<i> (node side, 10.0.<i/200>.<10+i%200>/16) <-> r<i> (router side, on br0).
# Idempotent: tears down any previous p2ps- state first. Cleans up on failure.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
n=${1:?usage: up.sh <n_nodes>}
trap 'echo "up.sh failed; tearing down" >&2; "$here/down.sh"' ERR
"$here/down.sh" >/dev/null 2>&1 || true
for m in veth sch_netem sch_tbf; do
  [[ -d /sys/module/$m ]] || { echo "kernel module $m not loaded (run: sudo modprobe veth sch_netem sch_tbf)" >&2; exit 1; }
done
ip netns add p2ps-rt
ip -n p2ps-rt link add br0 type bridge
ip -n p2ps-rt link set br0 up
ip -n p2ps-rt link set lo up
for ((i = 0; i < n; i++)); do
  ns=p2ps-n$i
  ip netns add "$ns"
  ip link add "v$i" type veth peer name "r$i"
  ip link set "v$i" netns "$ns"
  ip link set "r$i" netns p2ps-rt
  ip -n p2ps-rt link set "r$i" master br0 up
  ip -n "$ns" addr add "10.0.$((i / 200)).$((10 + i % 200))/16" dev "v$i"
  ip -n "$ns" link set "v$i" up mtu 1500
  ip -n "$ns" link set lo up
  # Fairness (DESIGN §5): same CC and no slow-start-after-idle for kernel TCP, ECN off.
  ip netns exec "$ns" sysctl -qw net.ipv4.tcp_congestion_control=cubic \
    net.ipv4.tcp_slow_start_after_idle=0 net.ipv4.tcp_ecn=0
  # Disable offloads that would make netem see super-packets.
  ip netns exec "$ns" ethtool -K "v$i" tso off gso off gro off >/dev/null 2>&1 || true
  ip netns exec p2ps-rt ethtool -K "r$i" tso off gso off gro off >/dev/null 2>&1 || true
done
echo "netlab up: $n nodes"
