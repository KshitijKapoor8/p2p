#!/usr/bin/env bash
# Remove every p2ps- netns (veths die with them), including the gateways p2ps-g<i> and the relay
# node p2ps-relay (P2PS_RELAY=1). Safe to run repeatedly.
set -uo pipefail
for ns in $(ip netns list 2>/dev/null | awk '{print $1}' | grep '^p2ps-'); do
  ip netns del "$ns"
done
exit 0
