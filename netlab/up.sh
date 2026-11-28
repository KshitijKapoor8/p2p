#!/usr/bin/env bash
# Topology (DESIGN §9): core netns p2ps-rt with bridge br0. Node i (i=0 is the source):
#   p2ps-n<i> [v<i>] ==veth== [a<i>] p2ps-m<i> (L2 bridge "acc") [b<i>] ==veth== [c<i>] p2ps-rt/br0
# p2ps-m<i> is an "access link" namespace with NO sockets: all netem/tbf qdiscs live there
# (b<i> egress = upload, a<i> egress = download), so neither TCP nor UDP endpoints can observe
# local qdisc drops/backpressure (fairness, THREATS #4).
#
# NAT mode (H4, opt-in): P2PS_NAT="<i>:<type> ..." with type in eim | edm | eim-adf | eim-eif, e.g.
#   P2PS_NAT="1:eim 2:edm 3:eim-eif" netlab/session.sh 4 <cmd>
# A NATed node i gets a gateway netns p2ps-g<i> between n<i> and m<i>:
#   p2ps-n<i> [v<i> 192.168.i.2/24] ==veth== [l<i> 192.168.i.1] p2ps-g<i> [w<i> 10.0.0.(10+i)/16]
#     ==veth== [a<i>] p2ps-m<i> ...
# so the public address, m<i> and its qdiscs are unchanged (shape.sh works as before). NAT types
# (RFC 4787; a label is only trusted after netlab/natverify.sh PASSes):
#   eim      EIM + APDF  ("port-restricted cone"): masquerade (port-preserving), conntrack filtering
#   edm      APDM + APDF ("symmetric"): masquerade random,fully-random
#   eim-adf  EIM + ADF   ("restricted cone"): eim + dnat of inbound from (remote ip . mapped port)
#            pairs the node has sent to (nft set, refreshed by outbound packets, 120 s timeout)
#   eim-eif  EIM + EIF   ("full cone"): eim + dnat of inbound to any port the node has sent from
#            (nft set, refreshed by outbound packets, 120 s timeout); UDP and TCP
# All gateways silently drop unsolicited inbound (no ICMP unreachable / RST; RFC 5382 REQ-4). This
# also stops a stray early punch packet from confirming a conntrack entry that would collide with
# (and force a remap of) the node's later outbound mapping.
# NAT mode also gives node 0 (public, never NATed) a second address 10.0.1.10/16 on v0 for the
# RFC 5780-style reflector (netlab/natprobe.py). P2PS_NAT unset or empty = flat topology, unchanged.
#
# P2PS_RELAY=1 (NAT streaming runs, opt-in, independent of P2PS_NAT) adds the rendezvous/relay node
#   p2ps-relay [vr 10.0.2.250/16] ==veth== [cr] p2ps-rt/br0   (no access netns, no qdisc)
# with the endpoint sysctls (cubic, ssai 0, ecn 0, rmem/wmem_max >= 4 MiB) and offloads off.
# Idempotent: tears down any previous p2ps- state first. Cleans up on failure.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
n=${1:?usage: up.sh <n_nodes>}
declare -A nat=()
for spec in ${P2PS_NAT:-}; do
  i=${spec%%:*} t=${spec#*:}
  if ! [[ $spec == *:* && $i =~ ^[0-9]+$ && $t =~ ^(eim|edm|eim-adf|eim-eif)$ ]]; then
    echo "up.sh: bad P2PS_NAT entry '$spec' (want <i>:eim|edm|eim-adf|eim-eif)" >&2
    exit 2
  fi
  if ((i < 1 || i >= n || i > 199)); then
    echo "up.sh: P2PS_NAT node $i out of range 1..$((n - 1)) (max 199; node 0 is the public reflector)" >&2
    exit 2
  fi
  nat[$i]=$t
done
if ((${#nat[@]} > 0 && n > 200)); then
  echo "up.sh: NAT mode needs n <= 200 (10.0.1.10 is the reflector's second address)" >&2
  exit 2
fi
offloads_off() { # <netns> <dev>: no TSO/GSO/GRO/UDP-GSO, and fail loudly if any stays on
  ip netns exec "$1" ethtool -K "$2" tso off gso off gro off tx-udp-segmentation off >/dev/null
  if ip netns exec "$1" ethtool -k "$2" | grep -Eq '^(tcp-segmentation-offload|generic-segmentation-offload|generic-receive-offload|tx-udp-segmentation): on'; then
    echo "offload still on for $2 in $1" >&2; exit 1
  fi
}
trap 'echo "up.sh failed; tearing down" >&2; "$here/down.sh"' ERR
"$here/down.sh" >/dev/null 2>&1 || true
ip netns add p2ps-rt
ip -n p2ps-rt link add br0 type bridge
ip -n p2ps-rt link set br0 up
ip -n p2ps-rt link set lo up
nat_ruleset() { # <i> <type>: nft ruleset for gateway p2ps-g<i>
  local i=$1 t=$2 priv="192.168.$1.2" masq="masquerade persistent" pre="" fwd=""
  [[ $t == edm ]] && masq="masquerade random,fully-random"
  case $t in
  eim-eif)
    pre="iifname \"w$i\" udp dport @udp_map dnat to $priv
    iifname \"w$i\" tcp dport @tcp_map dnat to $priv"
    fwd="iifname \"l$i\" oifname \"w$i\" udp sport != 0 update @udp_map { udp sport }
    iifname \"l$i\" oifname \"w$i\" tcp sport != 0 update @tcp_map { tcp sport }" ;;
  eim-adf)
    pre="iifname \"w$i\" ip saddr . udp dport @udp_adf dnat to $priv
    iifname \"w$i\" ip saddr . tcp dport @tcp_adf dnat to $priv"
    fwd="iifname \"l$i\" oifname \"w$i\" udp sport != 0 update @udp_adf { ip daddr . udp sport }
    iifname \"l$i\" oifname \"w$i\" tcp sport != 0 update @tcp_adf { ip daddr . tcp sport }" ;;
  esac
  cat <<NFT
table ip p2ps-nat {
  comment "p2ps-nat:$t"
  set udp_map { type inet_service; flags timeout; timeout 120s; }
  set tcp_map { type inet_service; flags timeout; timeout 120s; }
  set udp_adf { type ipv4_addr . inet_service; flags timeout; timeout 120s; }
  set tcp_adf { type ipv4_addr . inet_service; flags timeout; timeout 120s; }
  chain nat_pre {
    type nat hook prerouting priority dstnat; policy accept;
    $pre
  }
  chain nat_post {
    type nat hook postrouting priority srcnat; policy accept;
    oifname "w$i" ip saddr 192.168.$i.0/24 $masq
  }
  chain filter_fwd {
    type filter hook forward priority filter; policy drop;
    $fwd
    ct state established,related accept
    iifname "l$i" oifname "w$i" accept
    iifname "w$i" oifname "l$i" ct status dnat accept
  }
  chain filter_in {
    type filter hook input priority filter; policy accept;
    iifname "w$i" ct state established,related accept
    iifname "w$i" drop
  }
}
NFT
}
for ((i = 0; i < n; i++)); do
  ns=p2ps-n$i acc=p2ps-m$i gw=p2ps-g$i
  ip netns add "$ns"
  ip netns add "$acc"
  if [[ -n ${nat[$i]:-} ]]; then
    ip netns add "$gw"
    ip link add "v$i" netns "$ns" type veth peer name "l$i" netns "$gw"
    ip link add "w$i" netns "$gw" type veth peer name "a$i" netns "$acc"
  else
    ip link add "v$i" netns "$ns" type veth peer name "a$i" netns "$acc"
  fi
  ip link add "b$i" netns "$acc" type veth peer name "c$i" netns p2ps-rt
  ip -n "$acc" link add acc type bridge
  ip -n "$acc" link set "a$i" master acc up mtu 1500
  ip -n "$acc" link set "b$i" master acc up mtu 1500
  ip -n "$acc" link set acc up
  ip -n p2ps-rt link set "c$i" master br0 up mtu 1500
  offl=("$ns v$i" "$acc a$i" "$acc b$i" "p2ps-rt c$i")
  if [[ -n ${nat[$i]:-} ]]; then
    ip -n "$gw" addr add "192.168.$i.1/24" dev "l$i"
    ip -n "$gw" addr add "10.0.0.$((10 + i))/16" dev "w$i"
    ip -n "$gw" link set "l$i" up mtu 1500
    ip -n "$gw" link set "w$i" up mtu 1500
    ip -n "$gw" link set lo up
    ip netns exec "$gw" sysctl -qw net.ipv4.ip_forward=1
    nat_ruleset "$i" "${nat[$i]}" | ip netns exec "$gw" nft -f -
    ip -n "$ns" addr add "192.168.$i.2/24" dev "v$i"
    ip -n "$ns" link set "v$i" up mtu 1500
    ip -n "$ns" route add default via "192.168.$i.1"
    offl+=("$gw l$i" "$gw w$i")
  else
    ip -n "$ns" addr add "10.0.$((i / 200)).$((10 + i % 200))/16" dev "v$i"
    ip -n "$ns" link set "v$i" up mtu 1500
  fi
  if ((i == 0 && ${#nat[@]} > 0)); then
    ip -n "$ns" addr add 10.0.1.10/16 dev v0
  fi
  ip -n "$ns" link set lo up
  # Fairness (DESIGN §5): same CC and no slow-start-after-idle for kernel TCP, ECN off.
  ip netns exec "$ns" sysctl -qw net.ipv4.tcp_congestion_control=cubic \
    net.ipv4.tcp_slow_start_after_idle=0 net.ipv4.tcp_ecn=0
  # No segmentation offloads anywhere on the path, so every qdisc sees individual MTU-sized packets
  # for BOTH transports. tx-udp-segmentation is separate from gso/tso: left on, quinn's UDP-GSO
  # super-packets reach netem unsegmented and are dropped as a unit (correlated loss for QUIC only).
  # In NAT mode this includes the gateway's two veth ends (l<i>, w<i>).
  for x in "${offl[@]}"; do
    offloads_off $x
  done
done
# P2PS_RELAY=1 (NAT streaming runs, DESIGN §9): rendezvous + relay node p2ps-relay, 10.0.2.250/16,
# attached DIRECTLY to br0 (veth vr <-> cr) with no access netns and no qdisc: a relayed path then
# crosses the same two shaped access links as a direct one, and relay traffic never shares the
# source's uplink. Same sysctls and offload rules as the endpoint netns.
relay=""
if [[ ${P2PS_RELAY:-0} == 1 ]]; then
  ip netns add p2ps-relay
  ip link add vr netns p2ps-relay type veth peer name cr netns p2ps-rt
  ip -n p2ps-rt link set cr master br0 up mtu 1500
  ip -n p2ps-relay addr add 10.0.2.250/16 dev vr
  ip -n p2ps-relay link set vr up mtu 1500
  ip -n p2ps-relay link set lo up
  ip netns exec p2ps-relay sysctl -qw net.ipv4.tcp_congestion_control=cubic \
    net.ipv4.tcp_slow_start_after_idle=0 net.ipv4.tcp_ecn=0
  for k in rmem_max wmem_max; do
    if (($(ip netns exec p2ps-relay sysctl -n "net.core.$k") < 4194304)); then
      ip netns exec p2ps-relay sysctl -qw "net.core.$k=4194304" || true
    fi
    v=$(ip netns exec p2ps-relay sysctl -n "net.core.$k")
    if ((v < 4194304)); then
      echo "net.core.$k = $v < 4 MiB in p2ps-relay" >&2; exit 1
    fi
  done
  offloads_off p2ps-relay vr
  offloads_off p2ps-rt cr
  relay=", relay 10.0.2.250"
fi
if ((${#nat[@]} > 0)); then
  echo "netlab up: $n nodes, NAT:$(for k in $(printf '%s\n' "${!nat[@]}" | sort -n); do printf ' %s:%s' "$k" "${nat[$k]}"; done)$relay"
else
  echo "netlab up: $n nodes$relay"
fi
