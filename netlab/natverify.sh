#!/usr/bin/env bash
# Verify every netlab NAT against its label (DESIGN §9, RFC 4787 terms). A label is trusted only on PASS.
# Usage: P2PS_NAT="1:eim 2:edm 3:eim-eif" netlab/session.sh 4 netlab/natverify.sh [out.json]
#   Discovers NATed nodes from the p2ps-g<i> gateways (label = nft table comment set by up.sh), runs
#   a reflector (netlab/natprobe.py) in p2ps-n0 on 10.0.0.10 and 10.0.1.10, ports P and P+1, then:
#   1. UDP mapping + filtering and TCP mapping of each NATed node vs the label    (PASS/FAIL)
#   2. reachability: flat nodes <-> n0 and each other, NATed node -> n0          (PASS/FAIL)
#   3. UDP hole punch for every pair of NATed nodes, measured vs expected        (PASS/FAIL)
#   4. shape.sh still applies to a NATed node: shape 80 ms / 2% random, one-way UDP probe
#      NATed node -> n0 (5000 pkts) + ping RTT; same PASS rule as verify.sh       (PASS/FAIL)
#   Writes JSON to out.json (default results/netlab-natverify/natverify-<UTC>.json). Exit 1 on any FAIL.
# Idempotent: removes any shaping first (steps 1-3 run unshaped), leaves step 4's shaping in place.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=${1:-$(cd "$here/.." && pwd)/results/netlab-natverify/natverify-$(date -u +%Y%m%dT%H%M%SZ).json}
port=3478 ip1=10.0.0.10 ip2=10.0.1.10
mapfile -t gws < <(ip netns list 2>/dev/null | awk '{print $1}' | grep '^p2ps-g' | sort -V || true)
if ! ip netns exec p2ps-n0 true 2>/dev/null || ((${#gws[@]} == 0)); then
  echo "natverify.sh: no NAT testbed or no CAP_NET_ADMIN. Run: P2PS_NAT=\"1:eim 2:edm\" netlab/session.sh 3 netlab/natverify.sh" >&2
  exit 2
fi
if ! ip -n p2ps-n0 -4 addr show dev v0 | grep -q "inet $ip2/"; then
  echo "natverify.sh: p2ps-n0 lacks $ip2 (up.sh adds it only in NAT mode)" >&2
  exit 2
fi
tmp=$(mktemp -d)
pids=()
cleanup() { for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done; rm -rf "$tmp"; }
trap cleanup EXIT
: > "$tmp/nat.txt"
for g in "${gws[@]}"; do
  i=${g#p2ps-g}
  label=$(ip netns exec "$g" nft list table ip p2ps-nat | sed -n 's/.*comment "p2ps-nat:\(.*\)".*/\1/p')
  echo "$i $label" >> "$tmp/nat.txt"
done
mapfile -t flat < <(ip netns list | awk '{print $1}' | grep '^p2ps-n[0-9]' | sed 's/^p2ps-n//' | sort -n |
  while read -r j; do [[ $j != 0 && ! -e /run/netns/p2ps-g$j ]] && echo "$j"; done || true)

# Start unshaped (a previous run or sweep may have left netem/tbf on the access links).
for m in $(ip netns list | awk '{print $1}' | grep '^p2ps-m[0-9]'); do
  j=${m#p2ps-m}
  ip netns exec "$m" tc qdisc del dev "a$j" root 2>/dev/null || true
  ip netns exec "$m" tc qdisc del dev "b$j" root 2>/dev/null || true
done
ip netns exec p2ps-n0 python3 "$here/natprobe.py" reflect "$ip1" "$ip2" "$port" 900 2>/dev/null &
pids+=($!)
sleep 1

# 1. NAT behaviour.
while read -r i label; do
  ip netns exec "p2ps-n$i" ping -q -c 2 -i 0.2 -W 1 "$ip1" >/dev/null 2>&1 || true  # resolve ARP first
  ip netns exec "p2ps-n$i" python3 "$here/natprobe.py" udp "$ip1" "$ip2" "$port" > "$tmp/udp-$i.json"
  ip netns exec "p2ps-n$i" python3 "$here/natprobe.py" tcp "$ip1" "$ip2" "$port" > "$tmp/tcp-$i.json"
done < "$tmp/nat.txt"

# 2. Reachability (ping, 3 tries).
reach() { # name src_ns dst_ip expect(ok|fail)
  local r=fail
  ip netns exec "$2" ping -q -c 3 -i 0.2 -W 1 "$3" >/dev/null 2>&1 && r=ok
  echo "$1 $r $4" >> "$tmp/reach.txt"
}
: > "$tmp/reach.txt"
for j in "${flat[@]}"; do
  reach "n$j->n0" "p2ps-n$j" "$ip1" ok
  reach "n0->n$j" p2ps-n0 "10.0.0.$((10 + j))" ok
  for k in "${flat[@]}"; do ((k > j)) && reach "n$j->n$k" "p2ps-n$j" "10.0.0.$((10 + k))" ok; done
done
while read -r i _; do
  reach "n$i(NAT)->n0" "p2ps-n$i" "$ip1" ok
  reach "n0->n$i(NAT,unsolicited)" p2ps-n0 "10.0.0.$((10 + i))" fail
done < "$tmp/nat.txt"

# 3. Hole punching, every pair of NATed nodes, one pair at a time.
mapfile -t nodes < <(awk '{print $1}' "$tmp/nat.txt")
for ((x = 0; x < ${#nodes[@]}; x++)); do
  for ((y = x + 1; y < ${#nodes[@]}; y++)); do
    a=${nodes[x]} b=${nodes[y]} pair="${nodes[x]}-${nodes[y]}"
    ip netns exec "p2ps-n$a" python3 "$here/natprobe.py" punch "$ip1" "$port" "$pair" A 5 > "$tmp/punch-$pair-A.json" &
    pa=$!
    ip netns exec "p2ps-n$b" python3 "$here/natprobe.py" punch "$ip1" "$port" "$pair" B 5 > "$tmp/punch-$pair-B.json" &
    pb=$!
    wait "$pa" "$pb"
  done
done

# 4. Shaping still applies to a NATed node (first one): NATed node -> n0 crosses b<i> (upload) + a0.
si=${nodes[0]}
"$here/shape.sh" 80 2 random 4 20 8 4242 >&2
ip netns exec "p2ps-n$si" ping -q -c 3 -i 0.2 -W 1 "$ip1" >/dev/null 2>&1 || true
ip netns exec p2ps-n0 python3 "$here/probe.py" recv 9000 60 > "$tmp/shape-probe.json" 2>/dev/null &
rp=$!
pids+=("$rp")
sleep 1
ip netns exec "p2ps-n$si" python3 "$here/probe.py" send "$ip1" 9000 5000 200 1200 2>/dev/null
wait "$rp"
ip netns exec "p2ps-n$si" ping -q -c 50 -i 0.1 -W 2 "$ip1" > "$tmp/shape-ping.txt" 2>&1 || true
ip netns exec "p2ps-m$si" tc -s qdisc show dev "b$si" > "$tmp/shape-tc.txt"

mkdir -p "$(dirname "$out")"
python3 - "$tmp" "$si" "$out" <<'EOF'
import itertools, json, re, sys
tmp, si, out = sys.argv[1], sys.argv[2], sys.argv[3]
EXP = {"eim": ("EIM", "APDF"), "edm": ("APDM", "APDF"), "eim-adf": ("EIM", "ADF"), "eim-eif": ("EIM", "EIF")}
TCP_EXP = {"eim": "EIM", "edm": "APDM", "eim-adf": "EIM", "eim-eif": "EIM"}
nat = [l.split() for l in open(f"{tmp}/nat.txt")]
lab = dict(nat)
ok, res = True, {"nat": [], "reach": [], "punch": [], "shape": None}
pf = lambda b: "PASS" if b else "FAIL"

print("\n1. NAT behaviour (label vs measured; reflector 10.0.0.10/10.0.1.10 : 3478/3479)")
print(f"{'node':>4} {'label':>8} | {'UDP map exp':>11} {'meas':>5} {'UDP filt exp':>12} {'meas':>5} {'pres':>4} | {'TCP map exp':>11} {'meas':>5} {'pres':>4} | verdict")
for i, l in nat:
    u = json.load(open(f"{tmp}/udp-{i}.json")); t = json.load(open(f"{tmp}/tcp-{i}.json"))
    em, ef = EXP.get(l, ("?", "?")); et = TCP_EXP.get(l, "?")
    p = u.get("mapping") == em and u.get("filtering") == ef and t.get("mapping") == et
    ok &= p
    print(f"{i:>4} {l:>8} | {em:>11} {u.get('mapping','ERR'):>5} {ef:>12} {u.get('filtering','ERR'):>5} "
          f"{'y' if u.get('port_preserved') else 'n':>4} | {et:>11} {t.get('mapping','ERR'):>5} "
          f"{'y' if t.get('port_preserved') else 'n':>4} | {pf(p)}")
    res["nat"].append({"node": int(i), "label": l, "udp": u, "tcp": t, "pass": p})

print("\n2. Reachability (ping)")
for line in open(f"{tmp}/reach.txt"):
    name, got, exp = line.split()
    p = got == exp; ok &= p
    print(f"  {name:<28} expected {exp:<4} got {got:<4} {pf(p)}")
    res["reach"].append({"path": name, "expected": exp, "got": got, "pass": p})

def punch_expect(la, lb):
    (ma, fa), (mb, fb) = EXP[la], EXP[lb]
    if ma == "EIM" and mb == "EIM":
        return "ok"
    if ma != "EIM" and mb != "EIM":
        return "fail"
    f = fa if ma == "EIM" else fb  # the EIM side must admit the EDM side's fresh port
    return "ok" if f in ("EIF", "ADF") else "fail"

print("\n3. UDP hole punch (one socket each, peer-reflexive learning, 5 s budget)")
print(f"  {'pair':<22} {'expected':>8} {'A':>4} {'B':>4} {'t_A ms':>7} {'t_B ms':>7} verdict")
nodes = [i for i, _ in nat]
for a, b in itertools.combinations(nodes, 2):
    pair = f"{a}-{b}"
    A = json.load(open(f"{tmp}/punch-{pair}-A.json")); B = json.load(open(f"{tmp}/punch-{pair}-B.json"))
    got = "ok" if A["result"] == B["result"] == "ok" else "fail"
    exp = punch_expect(lab[a], lab[b])
    p = got == exp; ok &= p
    name = f"n{a}({lab[a]})-n{b}({lab[b]})"
    print(f"  {name:<22} {exp:>8} {A['result']:>4} {B['result']:>4} {str(A.get('elapsed_ms')):>7} {str(B.get('elapsed_ms')):>7} {pf(p)}")
    res["punch"].append({"a": int(a), "b": int(b), "labels": [lab[a], lab[b]], "expected": exp,
                         "got": got, "A": A, "B": B, "pass": p})

r = json.load(open(f"{tmp}/shape-probe.json"))
ping = open(f"{tmp}/shape-ping.txt").read()
m = re.search(r"= ([\d.]+)/([\d.]+)/([\d.]+)", ping)
rtt_min, rtt_avg = (float(m.group(1)), float(m.group(2))) if m else (None, None)
lp = abs(r["loss"] - 0.02) / 0.02 <= 0.30
dp = r["owd_ms"]["p50"] is not None and abs(r["owd_ms"]["p50"] - 40) / 40 <= 0.10
rp = rtt_min is not None and abs(rtt_min - 80) / 80 <= 0.10
bp = r["rx_udp_rcvbuferrors"] == 0
sp = lp and dp and rp and bp
ok &= sp
print(f"\n4. Shaping on NATed node n{si} (shape.sh 80 ms, 2% random): one-way UDP n{si} -> n0, {r['sent']} pkts")
print(f"  loss  configured 2.000%  measured {100*r['loss']:.3f}% wilson95 [{100*r['loss_wilson95'][0]:.3f},{100*r['loss_wilson95'][1]:.3f}]%  {pf(lp)}")
print(f"  OWD   configured 40.00 ms measured p50 {r['owd_ms']['p50']:.3f} ms p99 {r['owd_ms']['p99']:.3f} ms  {pf(dp)}")
print(f"  RTT   configured 80.00 ms ping min/avg {rtt_min} / {rtt_avg} ms  {pf(rp)}")
print(f"  rcvbuf errors {r['rx_udp_rcvbuferrors']}  {pf(bp)}")
res["shape"] = {"node": int(si), "probe": r, "ping_min_ms": rtt_min, "ping_avg_ms": rtt_avg,
                "tc_b": open(f"{tmp}/shape-tc.txt").read(), "pass": sp}
res["pass"] = ok
json.dump(res, open(out, "w"), indent=1)
print(("\nALL PASS" if ok else "\nSOME FAIL") + f"; JSON: {out}")
sys.exit(0 if ok else 1)
EOF
