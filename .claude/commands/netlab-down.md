---
description: Tear down all p2ps- netlab namespaces, links and nftables state
---
Run `sudo netlab/down.sh`. Then confirm with `ip netns list | grep p2ps- || echo clean` that nothing remains.
