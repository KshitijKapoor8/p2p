#!/usr/bin/env bash
# Measure RTT and loss between node 1 and node 2 (configured vs measured). Usage: verify.sh [count]
set -euo pipefail
c=${1:-2000}
ip netns exec p2ps-n1 ping -q -c "$c" -i 0.005 -s 1200 10.0.0.12 | tail -n 2
