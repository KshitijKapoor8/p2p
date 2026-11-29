"""Regenerate every figure + summary table from raw results.

Usage: uv run --project analysis analysis/plots.py [results_root] [--slack S] [--include-invalid]
Reads only JSONL + manifest.json. Writes analysis/out/.
"""

from __future__ import annotations

import argparse
import csv
import sys
from collections import defaultdict
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt  # noqa: E402
import numpy as np  # noqa: E402

sys.path.insert(0, str(Path(__file__).parent))
from metrics import bootstrap_ci, load_all, paired_stats  # noqa: E402

OUT = Path(__file__).parent / "out"
ARMS = ["quic-multi", "quic-single", "quic-single-data", "quic-multi-rr", "tcp"]


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("root", nargs="?", default="results")
    ap.add_argument("--slack", type=float, default=0.0)
    ap.add_argument("--include-invalid", action="store_true",
                    help="include INVALID runs (e.g. loopback sanity runs)")
    a = ap.parse_args()
    root = Path(a.root)
    runs = load_all(root, a.slack)
    if not runs:
        sys.exit(f"no runs under {root}")
    OUT.mkdir(exist_ok=True)

    # Per-run summary table (all runs, validity flagged).
    rows = []
    for r in runs:
        rows.append({
            "dir": str(r.dir.relative_to(root)), "transport": r.transport, "seed": r.seed,
            "kbps": r.bitrate // 1000, "loss": r.loss, "rtt": r.rtt, "burst": r.burst,
            "on_time": r.on_time, "e2e_p50": r.pct("e2e_s", 50), "e2e_p95": r.pct("e2e_s", 95),
            "e2e_p99": r.pct("e2e_s", 99), "startup_s": r.startup, "stall_ratio": r.stall_ratio,
            "ctrl_lat_p95_ms": 1000 * r.pct("ctrl_lat_s", 95),
            "handshake_p50_ms": 1000 * r.pct("handshake_s", 50),
            "overhead": r.overhead, "src_upload_MB": r.src_upload_bytes / 1e6,
            "topology": r.topology, "tbf_drop_pct": 100 * r.tbf_drop_rate,
            "tbf_drop_up_pct": 100 * r.tbf_drop_up, "tbf_drop_down_pct": 100 * r.tbf_drop_down,
            # Warm-up values next to M3/M9 (review m75 B1); steady-state metrics exclude them.
            "warm_in_order": r.mean("in_order_warm"), "warm_stall_s": r.mean("stall_warm_s"),
            "warm_ctrl_lat_p95_ms": 1000 * r.pct("ctrl_lat_warm_s", 95), "cpu_peak": r.cpu_peak, "invalid": "; ".join(r.invalid),
        })
    with (OUT / "runs.csv").open("w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=list(rows[0]))
        w.writeheader()
        w.writerows(rows)

    use = [r for r in runs if a.include_invalid or not r.invalid]
    print(f"{len(runs)} runs, {len(use)} used ({len(runs) - len(use)} INVALID excluded)")

    # Cell summary: mean + 95% bootstrap CI of on-time ratio, plus paired diffs vs TCP.
    by = defaultdict(dict)  # (cell, seed) -> transport -> run
    for r in use:
        by[(r.cell, r.seed)][r.transport] = r
    cells = sorted({r.cell for r in use})
    arms = [t for t in ARMS if any(r.transport == t for r in use)]
    summary = []
    print(f"\n{'cell':<26}{'arm':<18}{'n':>3}  on-time mean [95% CI]        paired diff vs tcp [95% CI]")
    for c in cells:
        for t in arms:
            v = [x[t].on_time for (cc, _), x in by.items() if cc == c and t in x]
            m, lo, hi = bootstrap_ci(v)
            d = [x[t].on_time - x["tcp"].on_time for (cc, _), x in by.items()
                 if cc == c and t in x and "tcp" in x]
            dm, dlo, dhi = bootstrap_ci(d) if t != "tcp" else (np.nan,) * 3
            summary.append({"kbps": c[0], "loss": c[1], "rtt": c[2], "burst": c[3], "arm": t, "n": len(v),
                            "on_time": m, "lo": lo, "hi": hi, "diff_vs_tcp": dm,
                            "diff_lo": dlo, "diff_hi": dhi})
            tb = {k: [100 * getattr(x[t], f) for (cc, _), x in by.items() if cc == c and t in x]
                  for k, f in (("tbf", "tbf_drop_rate"), ("tbf_up", "tbf_drop_up"), ("tbf_down", "tbf_drop_down"))}
            for k, vv in tb.items():  # per-arm bottleneck drops next to M1 (review m75 B2)
                summary[-1].update({f"{k}_pct_mean": np.mean(vv) if vv else np.nan,
                                    f"{k}_pct_min": min(vv, default=np.nan), f"{k}_pct_max": max(vv, default=np.nan)})
            ds = f"{dm:+.4f} [{dlo:+.4f}, {dhi:+.4f}]" if t != "tcp" else "-"
            print(f"{str(c):<26}{t:<18}{len(v):>3}  {m:.4f} [{lo:.4f}, {hi:.4f}]   {ds}")
    if summary:
        with (OUT / "summary.csv").open("w", newline="") as f:
            w = csv.DictWriter(f, fieldnames=list(summary[0]))
            w.writeheader()
            w.writerows(summary)

    # Bottleneck (tbf) drop rate per arm per cell, reported next to M1 (review m75 B2).
    print(f"\n{'cell':<26}{'arm':<18}  tbf drop % mean [min, max]       uplink    downlink")
    for s in summary:
        if not np.isnan(s["tbf_pct_mean"]):
            c = (s["kbps"], s["loss"], s["rtt"], s["burst"])
            print(f"{str(c):<26}{s['arm']:<18}  {s['tbf_pct_mean']:.2f} [{s['tbf_pct_min']:.2f}, {s['tbf_pct_max']:.2f}]"
                  f"     {s['tbf_up_pct_mean']:.2f}      {s['tbf_down_pct_mean']:.2f}")

    # Paired contrasts for H1/H3 (review N6): multi-tcp, single-tcp, multi-single, multi-rr.
    contrasts = [("quic-multi", "tcp"), ("quic-single", "tcp"), ("quic-multi", "quic-single"),
                 ("quic-multi", "quic-multi-rr"), ("quic-multi-rr", "quic-single")]
    crow = []
    print(f"\n{'cell':<26}{'contrast':<30}{'n':>3}  mean   boot95            t95               wilcoxon p")
    for c in cells:
        for a1, a2 in contrasts:
            d = [x[a1].on_time - x[a2].on_time for (cc, _), x in by.items() if cc == c and a1 in x and a2 in x]
            if not d:
                continue
            ps = paired_stats(d)
            crow.append({"kbps": c[0], "loss": c[1], "rtt": c[2], "burst": c[3], "contrast": f"{a1} - {a2}", **ps})
            print(f"{str(c):<26}{a1 + ' - ' + a2:<30}{ps['n']:>3}  {ps['mean']:+.4f} "
                  f"[{ps['boot_lo']:+.4f},{ps['boot_hi']:+.4f}] [{ps['t_lo']:+.4f},{ps['t_hi']:+.4f}] "
                  f"{ps['wilcoxon_p']:.3g}")
    if crow:
        with (OUT / "contrasts.csv").open("w", newline="") as f:
            w = csv.DictWriter(f, fieldnames=list(crow[0]))
            w.writeheader()
            w.writerows(crow)

    # Fig 1: on-time ratio vs loss, one line per arm, per (rtt, burst) panel.
    panels = sorted({(c[0], c[2], c[3]) for c in cells})
    fig, axes = plt.subplots(1, len(panels), figsize=(4.5 * len(panels), 3.6), squeeze=False)
    for ax, (kbps, rtt, burst) in zip(axes[0], panels):
        for t in arms:
            pts = sorted((s["loss"], s["on_time"], s["lo"], s["hi"]) for s in summary
                         if s["arm"] == t and s["kbps"] == kbps and s["rtt"] == rtt and s["burst"] == burst)
            if not pts:
                continue
            x, y, lo, hi = map(np.array, zip(*pts))
            ax.errorbar(x, y, yerr=[y - lo, hi - y], marker="o", capsize=3, label=t)
        ax.set_title(f"{kbps} kbps, RTT {rtt} ms, {burst} loss")
        ax.set_xlabel("path loss (%)")
        ax.set_ylabel(f"on-time ratio (slack {a.slack:g} s)")
        ax.set_ylim(-0.02, 1.02)
        ax.grid(alpha=0.3)
        ax.legend(fontsize=8)
    fig.tight_layout()
    fig.savefig(OUT / "on_time_vs_loss.png", dpi=150)

    # Fig 2: per-peer arrival latency (rx - pub) CDF per arm (all runs pooled).
    fig, ax = plt.subplots(figsize=(5, 3.6))
    for t in arms:
        v = np.sort([x for r in use if r.transport == t for p in r.peers
                     for xs in p.hop_delay.values() for x in xs])
        if len(v):
            ax.plot(v, np.arange(1, len(v) + 1) / len(v), label=t)
    ax.set_xlabel("chunk arrival latency rx − pub (s)")
    ax.set_ylabel("CDF")
    ax.grid(alpha=0.3)
    ax.legend(fontsize=8)
    fig.tight_layout()
    fig.savefig(OUT / "arrival_latency_cdf.png", dpi=150)
    print(f"\nwrote {OUT}/runs.csv, summary.csv, on_time_vs_loss.png, arrival_latency_cdf.png")


if __name__ == "__main__":
    main()
