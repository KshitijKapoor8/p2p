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
    """(transport, nat_pair) -> list of per-attempt dicts with both sides merged."""
    cells = defaultdict(list)
    tags = {f.name.split(".")[0] for f in root.glob("*.p*.jsonl") if ".events." not in f.name}
    for tag in sorted(tags):
        a, b = tag.rsplit("_n", 1)[1].split("n")
        sides = {}
        for pid in (a, b):
            f = root / f"{tag}.p{pid}.jsonl"
            sides[pid] = {d["attempt"]: d for d in map(json.loads, f.read_text().splitlines())} if f.exists() else {}
        for att, ini in sorted(sides[a].items()):
            tgt = sides[b].get(att)
            rec = {"transport": ini["transport"], "nat_pair": ini["nat_pair"], "attempt": att,
                   "ini_ok": ini["ok"], "tgt_ok": tgt["ok"] if tgt else None,
                   "relay_ok": bool(ini.get("relay_ok")) and bool(tgt and tgt.get("relay_ok"))}
            rec["ok"] = ini["ok"] and bool(tgt and tgt["ok"])
            rec["disagree"] = tgt is None or ini["ok"] != tgt["ok"]
            if rec["ok"]:
                rec["ms"] = max(ini["elapsed_ns"], tgt["elapsed_ns"]) / 1e6
            if rec["relay_ok"]:
                rec["relay_ms"] = max(ini["relay_elapsed_ns"], tgt["relay_elapsed_ns"]) / 1e6
            cells[(rec["transport"], rec["nat_pair"])].append(rec)
    return cells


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
    print(f"{root}: manifest {'present' if man.exists() else 'MISSING (pre-provenance run)'}")
    OUT.mkdir(exist_ok=True)
    rows = []
    print(f"{'transport':<12}{'nat pair':<16}{'ok/n':>7}  success [Wilson 95%]  disagree  "
          f"ms p50/p90/p99 (max side)   relayed  label")
    for (t, np_), v in sorted(cells.items()):
        n, k = len(v), sum(r["ok"] for r in v)
        lo, hi = wilson(k, n)
        dis = sum(r["disagree"] for r in v)
        ms = [r["ms"] for r in v if "ms" in r]
        rl = sum(r["relay_ok"] for r in v if not r["ok"])
        lab = labels.get(t, "")
        rows.append({"transport": t, "nat_pair": np_, "ok": k, "n": n, "lo": lo, "hi": hi,
                     "disagree": dis, "ms": ms, "relay_ok": rl, "label": lab})
        print(f"{t:<12}{np_:<16}{k:>3}/{n:<3}  {k / n:.2f} [{lo:.2f}, {hi:.2f}]   {dis:>5}     "
              f"{pcts(ms):<26} {rl:>3}/{n - k:<3}  {lab}")
    (OUT / f"punch_{root.name}.json").write_text(json.dumps(rows, indent=1))
    if a.compare:
        other = load(Path(a.compare))
        print(f"\nFisher exact (two-sided): {root.name} vs {Path(a.compare).name}")
        for key in sorted(set(cells) & set(other)):
            x, y = cells[key], other[key]
            k1, k2 = sum(r["ok"] for r in x), sum(r["ok"] for r in y)
            p_ok = fisher_exact([[k1, len(x) - k1], [k2, len(y) - k2]])[1]
            s1 = sum(r.get("ms", 0) > 1000 for r in x if r["ok"])
            s2 = sum(r.get("ms", 0) > 1000 for r in y if r["ok"])
            p_slow = fisher_exact([[s1, k1 - s1], [s2, k2 - s2]])[1] if k1 and k2 else float("nan")
            print(f"  {key[0]:<12}{key[1]:<16} ok {k1}/{len(x)} vs {k2}/{len(y)}  p={p_ok:.3g}   "
                  f">1s {s1}/{k1} vs {s2}/{k2}  p={p_slow:.3g}")
    print(f"\nwrote {OUT / f'punch_{root.name}.json'}")


if __name__ == "__main__":
    main()
