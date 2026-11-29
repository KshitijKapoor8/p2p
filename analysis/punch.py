"""H4 / M10: hole-punch outcome per (NAT pair, transport), judged from BOTH sides (review m75 B3).

An attempt succeeds only if both peers report ok; disagreements are counted and flagged.
Time to connection = max over the two sides of elapsed_ns (DESIGN M10). Percentiles use numpy's
linear interpolation and are only printed for n >= 20.

Usage:
  uv run --project analysis analysis/punch.py <root> [--compare <root2>]
--compare prints a two-sided Fisher exact test of success (and of p(time > 1 s)) per cell, root vs root2.
"""

from __future__ import annotations

import argparse
import json
import math
from collections import defaultdict
from pathlib import Path

import numpy as np
from scipy.stats import fisher_exact

OUT = Path(__file__).parent / "out"

# Data recorded with known-bad code. Committed here so labels travel with the analysis; raw files
# are never edited (CLAUDE.md). Key: results dir name -> transport -> label.
LABELS = {
    "h4-punch-loss5": {"quic-multi": "PRE-FIX: tie-break loser closed immediately (fixed in 5a5c1da)"},
}


def wilson(k: int, n: int, z: float = 1.96) -> tuple[float, float]:
    if n == 0:
        return (float("nan"), float("nan"))
    p = k / n
    d = 1 + z * z / n
    c = (p + z * z / (2 * n)) / d
    h = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / d
    return (max(0.0, c - h), min(1.0, c + h))


def load(root: Path) -> dict:
    """(transport, nat_pair, "n<a>n<b>") -> per-attempt dicts with both sides merged.

    nat_pair is "<initiator label>/<target label>"; the node ids keep the two id orders of one
    NAT pair apart (review R-N5). Attempts present on only one side count as disagreements.
    """
    cells = defaultdict(list)
    tags = {f.name.split(".")[0] for f in root.glob("*.p*.jsonl") if ".events." not in f.name}
    for tag in sorted(tags):
        a, b = tag.rsplit("_n", 1)[1].split("n")
        sides = {}
        for pid in (a, b):
            f = root / f"{tag}.p{pid}.jsonl"
            sides[pid] = {d["attempt"]: d for d in map(json.loads, f.read_text().splitlines())} if f.exists() else {}
        for att in sorted(set(sides[a]) | set(sides[b])):
            ini, tgt = sides[a].get(att), sides[b].get(att)
            any_ = ini or tgt
            rec = {"transport": any_["transport"], "nat_pair": any_["nat_pair"], "ids": f"n{a}n{b}",
                   "attempt": att, "ini_ok": bool(ini and ini["ok"]), "tgt_ok": bool(tgt and tgt["ok"]),
                   "relay_ok": bool(ini and ini.get("relay_ok")) and bool(tgt and tgt.get("relay_ok"))}
            rec["ok"] = rec["ini_ok"] and rec["tgt_ok"]
            rec["disagree"] = ini is None or tgt is None or ini["ok"] != tgt["ok"]
            if rec["ok"]:
                rec["ms"] = max(ini["elapsed_ns"], tgt["elapsed_ns"]) / 1e6
            if rec["relay_ok"]:
                rec["relay_ms"] = max(ini["relay_elapsed_ns"], tgt["relay_elapsed_ns"]) / 1e6
            cells[(rec["transport"], rec["nat_pair"], rec["ids"])].append(rec)
    return cells


def tiebreak(root: Path) -> str:
    """Punch tie-break rule of a root (review R-B7): manifest field, else v1 (pre-v2 data)."""
    man = root / "manifest.json"
    return json.loads(man.read_text()).get("tiebreak", "v1") if man.exists() else "v1"


def nat_class(pair: str) -> str:
    return "/".join(sorted(pair.split("/")))


def pcts(v: list[float]) -> str:
    if len(v) < 20:
        return f"med {np.median(v):7.1f}" if v else "    -"
    p50, p90, p99 = np.percentile(v, [50, 90, 99])
    return f"{p50:7.1f} {p90:7.1f} {p99:7.1f}"


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("root")
    ap.add_argument("--compare")
    a = ap.parse_args()
    root = Path(a.root)
    cells = load(root)
    if not cells:
        raise SystemExit(f"no punch records under {root}")
    labels = LABELS.get(root.name, {})
    man = root / "manifest.json"
    print(f"{root}: manifest {'present' if man.exists() else 'MISSING (pre-provenance run)'}; "
          f"tie-break {tiebreak(root)}")
    OUT.mkdir(exist_ok=True)
    rows = []
    print(f"{'transport':<12}{'nat pair (ini/tgt)':<20}{'ids':<7}{'ini':>6}{'tgt':>6}{'both':>7}  "
          f"both [Wilson 95%]  disagree  ms p50/p90/p99 (max side)   relayed  label")
    for (t, np_, ids), v in sorted(cells.items()):
        n, k = len(v), sum(r["ok"] for r in v)
        ki, kt = sum(r["ini_ok"] for r in v), sum(r["tgt_ok"] for r in v)
        lo, hi = wilson(k, n)
        dis = sum(r["disagree"] for r in v)
        ms = [r["ms"] for r in v if "ms" in r]
        rl = sum(r["relay_ok"] for r in v if not r["ok"])
        lab = labels.get(t, "")
        rows.append({"transport": t, "nat_pair": np_, "ids": ids, "ini_ok": ki, "tgt_ok": kt, "ok": k, "n": n,
                     "lo": lo, "hi": hi, "disagree": dis, "ms": ms, "relay_ok": rl, "label": lab,
                     "tiebreak": tiebreak(root)})
        print(f"{t:<12}{np_:<20}{ids:<7}{ki:>6}{kt:>6}{k:>4}/{n:<3} {k / n:.2f} [{lo:.2f}, {hi:.2f}]   {dis:>5}     "
              f"{pcts(ms):<26} {rl:>3}/{n - k:<3}  {lab}")
    (OUT / f"punch_{root.name}.json").write_text(json.dumps(rows, indent=1))

    # Order independence (H4 v4 pre-registration step 2): within a NAT-pair class with two different
    # labels, compare cells where label X holds the lower node id against those where it holds the
    # higher one. Two-sided Fisher; must not be significant before id orders are pooled.
    order = defaultdict(lambda: defaultdict(list))
    for (t, np_, ids), v in cells.items():
        la, lb = np_.split("/")
        if la == lb:
            continue
        a_id, b_id = map(int, ids[1:].split("n"))
        low = la if a_id < b_id else lb
        order[(t, nat_class(np_))][low] += v
    rows_o = [(k, g) for k, g in sorted(order.items()) if len(g) == 2]
    if rows_o:
        print("\nId-order independence: two-sided Fisher, lower-id label A vs lower-id label B")
        for (t, cl), g in rows_o:
            (l1, v1), (l2, v2) = sorted(g.items())
            k1, k2 = sum(r["ok"] for r in v1), sum(r["ok"] for r in v2)
            p = fisher_exact([[k1, len(v1) - k1], [k2, len(v2) - k2]])[1]
            print(f"  {t:<12}{cl:<18} lower={l1:<8} {k1:>3}/{len(v1):<3}  lower={l2:<8} {k2:>3}/{len(v2):<3}  p={p:.3g}")

    # H4 proper (DESIGN §1): one-sided Fisher, TCP succeeds less often than QUIC, per NAT-pair class.
    # Pools both initiator directions and id orders; under v4 run the order test (--compare/ids) first.
    quic = [t for t in ("quic-multi", "quic-single") if any(k[0] == t for k in cells)]
    if "tcp" in {k[0] for k in cells} and quic:
        print("\nH4: one-sided Fisher exact, H_a: P(success | TCP) < P(success | QUIC), per class (pooled)")
        for q in quic:
            pool = defaultdict(lambda: defaultdict(list))
            for (t, np_, _), v in cells.items():
                pool[nat_class(np_)][t] += v
            for cl, d in sorted(pool.items()):
                if "tcp" not in d or q not in d:
                    continue
                kt_, nt = sum(r["ok"] for r in d["tcp"]), len(d["tcp"])
                kq, nq = sum(r["ok"] for r in d[q]), len(d[q])
                p = fisher_exact([[kt_, nt - kt_], [kq, nq - kq]], alternative="less")[1]
                print(f"  {cl:<18} tcp {kt_:>3}/{nt:<3} vs {q} {kq:>3}/{nq:<3}  p={p:.3g}")

    if a.compare:
        other = load(Path(a.compare))
        print(f"\nFisher exact (two-sided): {root.name} [{tiebreak(root)}] vs {Path(a.compare).name} "
              f"[{tiebreak(Path(a.compare))}]")
        for key in sorted(set(cells) & set(other)):
            x, y = cells[key], other[key]
            k1, k2 = sum(r["ok"] for r in x), sum(r["ok"] for r in y)
            p_ok = fisher_exact([[k1, len(x) - k1], [k2, len(y) - k2]])[1]
            s1 = sum(r.get("ms", 0) > 1000 for r in x if r["ok"])
            s2 = sum(r.get("ms", 0) > 1000 for r in y if r["ok"])
            p_slow = fisher_exact([[s1, k1 - s1], [s2, k2 - s2]])[1] if k1 and k2 else float("nan")
            print(f"  {key[0]:<12}{key[1]:<18}{key[2]:<7} ok {k1}/{len(x)} vs {k2}/{len(y)}  p={p_ok:.3g}   "
                  f">1s {s1}/{k1} vs {s2}/{k2}  p={p_slow:.3g}")
    print(f"\nwrote {OUT / f'punch_{root.name}.json'}")


if __name__ == "__main__":
    main()
