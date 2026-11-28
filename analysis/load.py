"""Normalised-load view of the mini-sweep (JOURNAL 2026-11-27 load-regime decision).

rho_stack = stream bitrate / mean single-connection bulk goodput of that stack in the same
(loss, rtt, burst) cell, from results/mini-calib/calib.jsonl. QUIC arms use the quic-single
calibration (same stack); TCP uses tcp. Plots on-time ratio vs rho per arm.

Usage: uv run --project analysis analysis/load.py [results/mini] [results/mini-calib/calib.jsonl]
"""

from __future__ import annotations

import json
import sys
from collections import defaultdict
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt  # noqa: E402
import numpy as np  # noqa: E402

sys.path.insert(0, str(Path(__file__).parent))
from metrics import bootstrap_ci, load_all  # noqa: E402

OUT = Path(__file__).parent / "out"


def main() -> None:
    runs_root = Path(sys.argv[1] if len(sys.argv) > 1 else "results/mini")
    calib = Path(sys.argv[2] if len(sys.argv) > 2 else "results/mini-calib/calib.jsonl")
    if not calib.exists():
        sys.exit(f"{calib} missing (calibration runs after the sweep)")
    cap = defaultdict(list)  # (stack, loss, rtt, burst) -> goodput Mbps
    for line in calib.read_text().splitlines():
        d = json.loads(line)
        cap[(d["transport"], float(d["loss_pct"]), int(d["rtt_ms"]), d["burst"])].append(d["goodput_mbps"])
    runs = [r for r in load_all(runs_root) if not r.invalid]
    OUT.mkdir(exist_ok=True)
    pts = defaultdict(list)
    print(f"{'arm':<16}{'kbps':>6}{'loss':>6}  capacity Mbps (mean of n)   rho    on-time mean [95% CI]")
    by = defaultdict(list)
    for r in runs:
        by[(r.transport, r.bitrate, r.loss, r.rtt, r.burst)].append(r.on_time)
    for (t, br, loss, rtt, burst), v in sorted(by.items()):
        stack = "tcp" if t == "tcp" else "quic-single"
        c = cap.get((stack, float(loss), int(rtt), burst))
        if not c:
            continue
        mcap = float(np.mean(c))
        rho = (br / 1e6) / mcap
        m, lo, hi = bootstrap_ci(v)
        pts[t].append((rho, m, lo, hi))
        print(f"{t:<16}{br // 1000:>6}{loss:>6}  {mcap:>8.2f} ({len(c)})               {rho:.2f}   {m:.3f} [{lo:.3f}, {hi:.3f}]")
    fig, ax = plt.subplots(figsize=(5.5, 3.8))
    for t, p in sorted(pts.items()):
        p.sort()
        x, y, lo, hi = map(np.array, zip(*p))
        ax.errorbar(x, y, yerr=[y - lo, hi - y], marker="o", capsize=3, label=t, linestyle="none")
    ax.axvline(1.0, color="grey", lw=0.8, ls="--")
    ax.set_xscale("log")
    ax.set_xlabel("normalised load ρ = bitrate / single-connection capacity (log)")
    ax.set_ylabel("on-time ratio")
    ax.set_ylim(-0.02, 1.02)
    ax.grid(alpha=0.3)
    ax.legend(fontsize=8)
    fig.tight_layout()
    fig.savefig(OUT / "on_time_vs_rho.png", dpi=150)
    print(f"\nwrote {OUT / 'on_time_vs_rho.png'}")


if __name__ == "__main__":
    main()
