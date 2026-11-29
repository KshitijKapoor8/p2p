#!/usr/bin/env bash
# H4 / M10 punch matrix. Run as:
#   P2PS_NAT="1:eim 2:eim 3:edm 4:edm 5:eim-eif 6:eim-adf" netlab/session.sh 7 netlab/punch-matrix.sh <bin> <out_dir> <attempts> <transports...>
# Rendezvous on public node 0. Each NAT pair x transport: fresh rendezvous, passive target + initiator,
# <attempts> attempts each from fresh ports (fresh NAT mappings). Path: 80 ms RTT, PUNCH_LOSS% loss (default 0).
# NAT labels come from P2PS_NAT ("<node>:<type> ..."); the default is the map above. PAIRS overrides
# the pair list. The manifest records the binary's built-from SHA and its tie-break rule (derived from that SHA, DESIGN §7; TIEBREAK overrides).
# RELAY=1: peers fall back to the rendezvous's relay after a failed punch (--relay); the rendezvous
# prints one "relayed" JSON line per relay session (byte accounting) when it ends or on SIGTERM.
set -euo pipefail
bin=$1 out=$2 n=$3; shift 3
mkdir -p "$out"
# Provenance (review m75 B3): one manifest per matrix run.
python3 - "$out/manifest.json" "$bin" "$n" "$*" <<'PY'
import hashlib, json, os, subprocess, sys, time
out, b, n, ts = sys.argv[1:]
g = lambda *c: subprocess.run(c, capture_output=True, text=True).stdout.strip()
import re
# SHA the binary was BUILT from (build.rs embeds it): 40-hex strings in the binary that are commits.
cand = set(re.findall(rb"[0-9a-f]{40}", open(b, "rb").read()))
bsha = sorted(c.decode() for c in cand if g("git", "cat-file", "-t", c.decode()) == "commit")
tb = os.environ.get("TIEBREAK")
if tb is None:
    # v2 landed in ac4cf55: a binary built from a commit containing it is v2, otherwise v1.
    tb = "v2" if bsha and subprocess.run(["git", "merge-base", "--is-ancestor", "ac4cf55", bsha[0]]).returncode == 0 else "v1"
json.dump({"kind": "punch-matrix", "tiebreak": tb, "bin_git_sha": bsha, "utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
           "git_sha": g("git", "rev-parse", "HEAD"), "git_dirty": bool(g("git", "status", "--porcelain", "--", "crates", "netlab")),
           "bin": b, "bin_sha256": hashlib.sha256(open(b, "rb").read()).hexdigest(),
           "attempts": int(n), "transports": ts.split(), "nat": os.environ.get("P2PS_NAT", ""),
           "punch_loss_pct": float(os.environ.get("PUNCH_LOSS", "0")), "relay": os.environ.get("RELAY", "0") == "1",
           "rtt_ms": 80, "shape_seed": 1, "punch_timeout_ms": 5000,
           "pairs": os.environ.get("PAIRS", "1,2 1,5 1,6 1,3 3,1 3,4 5,3 3,5 6,3 3,6")}, open(out, "w"), indent=1)
PY
tls=$(mktemp -d)
"$bin" punch --role gen-tls --tls-dir "$tls"
# Optional path loss via PUNCH_LOSS (percent, random), default 0.
netlab/shape.sh 80 "${PUNCH_LOSS:-0}" random 100 100 100 1 >/dev/null
relay=(); [[ "${RELAY:-0}" == 1 ]] && relay=(--relay)
# Node -> NAT label, parsed from P2PS_NAT (the same map session.sh applies).
declare -A lab=()
for e in ${P2PS_NAT:-1:eim 2:eim 3:edm 4:edm 5:eim-eif 6:eim-adf}; do lab[${e%%:*}]=${e#*:}; done
# Cone-symmetric pairs run in both directions (review m75 B5). PAIRS overrides.
pairs="${PAIRS:-1,2 1,5 1,6 1,3 3,1 3,4 5,3 3,5 6,3 3,6}"
for p in $pairs; do
  a=${p%,*} b=${p#*,}
  [[ -n "${lab[$a]:-}" && -n "${lab[$b]:-}" ]] || { echo "pair $p: node not in P2PS_NAT" >&2; exit 1; }
done
for t in "$@"; do for p in $pairs; do
  a=${p%,*} b=${p#*,}; np="${lab[$a]}/${lab[$b]}"; tag="${t}_${lab[$a]}-${lab[$b]}_n${a}n${b}"
  ip netns exec p2ps-n0 "$bin" punch --role rendezvous --transport "$t" --tls-dir "$tls" \
     --json 10.0.0.10:7000 --data 10.0.0.10:7001 --timeout-ms 5000 > "$out/$tag.rdv.jsonl" 2>"$out/$tag.rdv.err" &
  rp=$!; sleep 0.5
  ip netns exec "p2ps-n$b" "$bin" punch --role peer --id "$b" --transport "$t" --tls-dir "$tls" \
     --json 10.0.0.10:7000 --data 10.0.0.10:7001 --bind "192.168.$b.2" --attempts "$n" --nat-pair "$np" "${relay[@]}" \
     --log "$out/$tag.p$b.events.jsonl" > "$out/$tag.p$b.jsonl" 2>"$out/$tag.p$b.err" &
  bp=$!; sleep 0.3
  ip netns exec "p2ps-n$a" "$bin" punch --role peer --id "$a" --target "$b" --transport "$t" --tls-dir "$tls" \
     --json 10.0.0.10:7000 --data 10.0.0.10:7001 --bind "192.168.$a.2" --attempts "$n" --nat-pair "$np" "${relay[@]}" \
     --log "$out/$tag.p$a.events.jsonl" > "$out/$tag.p$a.jsonl" 2>"$out/$tag.p$a.err" || true
  wait "$bp" || true
  kill "$rp" 2>/dev/null || true; wait "$rp" 2>/dev/null || true
  ok=$(grep -c '"ok":true' "$out/$tag.p$a.jsonl" || true)
  if [[ ${#relay[@]} -gt 0 ]]; then
    rl=$(grep -c '"relay_ok":true' "$out/$tag.p$a.jsonl" || true)
    echo "$tag: punched $ok/$n, relayed $rl/$n (initiator view)"
  else
    echo "$tag: $ok/$n ok (initiator view)"
  fi
done; done
rm -rf "$tls"
