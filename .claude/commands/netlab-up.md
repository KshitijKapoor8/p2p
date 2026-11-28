---
description: Bring up the netlab emulation testbed (namespaces, NATs, netem)
argument-hint: [topology-config]
---
Run `sudo netlab/up.sh $ARGUMENTS` (default topology: configs/netlab/default.toml). Then run `sudo netlab/verify.sh` and show the NAT-behaviour PASS/FAIL table and measured-vs-configured loss/RTT. If any check FAILs, stop and report; do not proceed to experiments.
