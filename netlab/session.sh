#!/usr/bin/env bash
# Run a command inside a private (rootless) user+net+mount namespace that hosts the whole testbed.
# Usage: netlab/session.sh <n_nodes> <command...>
#   e.g. netlab/session.sh 11 ./target/release/p2ps-harness sweep configs/sweeps/mini.toml
#   NAT streaming run: P2PS_RELAY=1 P2PS_NAT="1:eim 2:edm" netlab/session.sh 5 <bin> run <cfg with [nat]>
# Needs (once per boot, as root): modprobe veth sch_netem sch_tbf  (user namespaces cannot autoload modules)
# If unprivileged user namespaces are unavailable, run as root instead: the same scripts work.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
n=$1; shift
if [[ $(id -u) -ne 0 ]]; then
  exec unshare --user --map-root-user --net --mount --propagation private -- "$0" "$n" "$@"
fi
if ! mountpoint -q /run/netns 2>/dev/null; then
  mkdir -p /run/netns 2>/dev/null || mount -t tmpfs none /run
  mkdir -p /run/netns
  mount -t tmpfs none /run/netns
fi
trap '"$here/down.sh" || true' EXIT
# Topology options for up.sh (see there): P2PS_NAT="<i>:<type> ...", P2PS_RELAY=1.
P2PS_NAT="${P2PS_NAT:-}" P2PS_RELAY="${P2PS_RELAY:-0}" "$here/up.sh" "$n"
"$@"
