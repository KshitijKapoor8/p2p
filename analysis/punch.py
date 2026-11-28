"""H4 / M10: hole-punch success per (NAT pair, transport) with Wilson 95% CIs.

Usage: uv run --project analysis analysis/punch.py [results/h4-punch]
Reads only the initiator-side per-attempt JSON lines written by `p2ps-harness punch`.
"""

from __future__ import annotations

import json
import math
import sys
from collections import defaultdict
from pathlib import Path

OUT = Path(__file__).parent / "out"


def wilson(k: int, n: int, z: float = 1.96) -> tuple[float, float]:
    if n == 0:
        return (float("nan"), float("nan"))
    p = k / n
    d = 1 + z * z / n
    c = (p + z * z / (2 * n)) / d
    h = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / d
    return (max(0.0, c - h), min(1.0, c + h))


def main() -> None:
    root = Path(sys.argv[1] if len(sys.argv) > 1 else "results/h4-punch")
    agg = defaultdict(lambda: {"n": 0, "ok": 0, "ms": []})
    for f in sorted(root.glob("*.jsonl")):
        parts = f.name.split(".")
        # initiator file: <tag>.p<a>.jsonl where tag ends with _n<a>n<b>
        if len(parts) != 3 or not parts[1].startswith("p"):
            continue
        tag = parts[0]
        a = tag.rsplit("_n", 1)[1].split("n")[0]
        if parts[1] != f"p{a}":
            continue
        for line in f.read_text().splitlines():
            d = json.loads(line)
            key = (d["transport"], d["nat_pair"])
            agg[key]["n"] += 1
            if d["ok"]:
                agg[key]["ok"] += 1
                agg[key]["ms"].append(d["elapsed_ns"] / 1e6)
    if not agg:
        sys.exit(f"no initiator records under {root}")
    OUT.mkdir(exist_ok=True)
    rows = []
    print(f"{'transport':<14}{'nat pair (initiator/target)':<28}{'ok/n':>8}  success [Wilson 95%]   median ms")
    for (t, np_), v in sorted(agg.items()):
        lo, hi = wilson(v["ok"], v["n"])
        ms = sorted(v["ms"])
        med = ms[len(ms) // 2] if ms else float("nan")
        rows.append({"transport": t, "nat_pair": np_, "ok": v["ok"], "n": v["n"],
                     "success": v["ok"] / v["n"], "lo": lo, "hi": hi, "median_ms": med})
        print(f"{t:<14}{np_:<28}{v['ok']:>4}/{v['n']:<3}  {v['ok'] / v['n']:.2f} [{lo:.2f}, {hi:.2f}]   {med:.1f}")
    (OUT / "punch.json").write_text(json.dumps(rows, indent=1))
    print(f"\nwrote {OUT / 'punch.json'}")


if __name__ == "__main__":
    main()
