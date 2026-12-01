"""Slide figures for the Tuesday talk (JOURNAL 2026-11-28 "quick core"). Reads results only.

Usage: uv run --project analysis analysis/slides.py [--core results/quick-core] [--mini results/mini]
       [--h4 results/h4-v4-loss0 results/h4-v4-loss5]
Writes analysis/out/slides/*.png (16:9-friendly, large type) and prints the numbers behind each figure.
A figure whose data are missing is skipped with a note. INVALID runs are always excluded.
"""

from __future__ import annotations

import argparse
import sys
from collections import defaultdict
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt  # noqa: E402
import numpy as np  # noqa: E402

sys.path.insert(0, str(Path(__file__).parent))
from metrics import bootstrap_ci, load_all  # noqa: E402
from punch import load as load_punch  # noqa: E402
from punch import wilson  # noqa: E402

OUT = Path(__file__).parent / "out" / "slides"
# Fixed categorical order (dataviz reference palette, first slots validate all-pairs).
STYLE = {
    "quic-multi": ("#257de0", "o", "QUIC, stream per chunk"),
    "tcp": ("#f47230", "s", "TCP + TLS"),
    "quic-single": ("#00b894", "^", "QUIC, one stream"),
    "quic-multi-rr": ("#6a4ce2", "D", "QUIC, per chunk (round-robin)"),
}
ARMS = ["quic-multi", "quic-single", "tcp"]
TEXT, MUTED, GRID = "#191919", "#666666", "#e6e6e6"
plt.rcParams.update({
    "font.size": 14, "axes.titlesize": 15, "axes.labelsize": 14, "legend.fontsize": 12,
    "axes.edgecolor": MUTED, "axes.labelcolor": TEXT, "xtick.color": MUTED, "ytick.color": MUTED,
    "axes.spines.top": False, "axes.spines.right": False, "axes.grid": True, "grid.color": GRID,
    "grid.linewidth": 0.8, "lines.linewidth": 2, "lines.markersize": 8, "savefig.dpi": 200,
})


def legend_below(fig, ax) -> None:
    """One legend under the whole figure, so it can never cover data."""
    h, l = ax.get_legend_handles_labels()
    fig.legend(h, l, frameon=False, loc="lower center", ncol=len(l), bbox_to_anchor=(0.5, 0.0))
    fig.tight_layout(rect=(0, 0.11, 1, 1))


def cell_series(runs, arm, key, x_of):
    """{x: (mean, lo, hi, n)} of on-time for one arm, grouped by x_of(run) within key(run)."""
    g = defaultdict(list)
    for r in runs:
        if r.transport == arm and key(r):
            g[x_of(r)].append(r.on_time)
    return {x: (*bootstrap_ci(v), len(v)) for x, v in sorted(g.items())}


def line_panel(ax, runs, arms, key, x_of, jitter=0.06):
    for j, t in enumerate(arms):
        s = cell_series(runs, t, key, x_of)
        if not s:
            continue
        c, m, name = STYLE[t]
        x = np.array(list(s), dtype=float) + (j - (len(arms) - 1) / 2) * jitter
        y, lo, hi = (np.array([v[i] for v in s.values()]) for i in range(3))
        ax.fill_between(x, lo, hi, color=c, alpha=0.15, lw=0)
        ax.plot(x, y, color=c, marker=m, label=name, markeredgecolor="white", markeredgewidth=1.5)
    ax.set_ylim(-0.03, 1.05)
    ax.set_yticks([0, 0.25, 0.5, 0.75, 1.0], ["0%", "25%", "50%", "75%", "100%"])


def fig_core(core: Path) -> None:
    runs = [r for r in load_all(core) if not r.invalid]
    if not runs:
        print(f"[core] no valid runs under {core}; skipped")
        return
    rtts = sorted({r.rtt for r in runs})
    fig, axes = plt.subplots(1, len(rtts), figsize=(4.6 * len(rtts), 4.4), sharey=True, squeeze=False)
    print(f"\n[core] on-time ratio, {core}  (mean [95% bootstrap CI] n)")
    for ax, rtt in zip(axes[0], rtts):
        line_panel(ax, runs, ARMS, lambda r, rtt=rtt: r.rtt == rtt, lambda r: r.loss)
        ax.set_title(f"RTT {rtt} ms", color=TEXT)
        ax.set_xlabel("random packet loss (%)")
        for t in ARMS:
            for x, (m, lo, hi, n) in cell_series(runs, t, lambda r, rtt=rtt: r.rtt == rtt, lambda r: r.loss).items():
                print(f"  rtt {rtt:>3} loss {x:>4} {t:<12} {m:.3f} [{lo:.3f}, {hi:.3f}] n={n}")
    axes[0][0].set_ylabel("chunks played on time")
    kbps = sorted({r.bitrate // 1000 for r in runs})
    fig.suptitle(f"On-time playback vs loss and RTT ({'/'.join(map(str, kbps))} kbps, 10 peers)", color=TEXT)
    legend_below(fig, axes[0][-1])
    fig.savefig(OUT / "1_ontime_vs_loss_by_rtt.png", bbox_inches="tight")
    plt.close(fig)

    # Paired gap QUIC-multi - TCP and QUIC-single - TCP vs loss, one line per RTT.
    by = defaultdict(dict)
    for r in runs:
        by[(r.rtt, r.loss, r.seed)][r.transport] = r.on_time
    fig, axes = plt.subplots(1, 2, figsize=(10, 4.2), sharey=True)
    rtt_col = dict(zip(rtts, ["#9ec5f0", "#257de0", "#0b3d7a"]))
    print("\n[core] paired gap vs TCP (percentage points)")
    for ax, arm in zip(axes, ["quic-multi", "quic-single"]):
        for rtt in rtts:
            pts = []
            for loss in sorted({r.loss for r in runs}):
                d = [x[arm] - x["tcp"] for (rt, lo_, _), x in by.items() if rt == rtt and lo_ == loss and arm in x and "tcp" in x]
                if d:
                    m, lo, hi = bootstrap_ci(d)
                    pts.append((loss, 100 * m, 100 * lo, 100 * hi))
                    print(f"  {arm:<12} rtt {rtt:>3} loss {loss:>4}: {100 * m:+6.1f} [{100 * lo:+6.1f}, {100 * hi:+6.1f}] n={len(d)}")
            if pts:
                x, y, lo, hi = map(np.array, zip(*pts))
                ax.fill_between(x, lo, hi, color=rtt_col.get(rtt, MUTED), alpha=0.15, lw=0)
                ax.plot(x, y, marker="o", color=rtt_col.get(rtt, MUTED), label=f"RTT {rtt} ms",
                        markeredgecolor="white", markeredgewidth=1.5)
        ax.axhline(0, color=MUTED, lw=1)
        ax.set_title(f"{STYLE[arm][2]} minus TCP", color=TEXT)
        ax.set_xlabel("random packet loss (%)")
    axes[0].set_ylabel("on-time gap (percentage points)")
    legend_below(fig, axes[1])
    fig.savefig(OUT / "2_gap_vs_tcp.png", bbox_inches="tight")
    plt.close(fig)

    # Arrival latency (rx - pub) CDF per arm at the hardest cell where TCP still delivers.
    fig, axes = plt.subplots(1, len(rtts), figsize=(4.6 * len(rtts), 4.0), sharey=True, squeeze=False)
    loss = 2.0 if any(r.loss == 2.0 for r in runs) else max(r.loss for r in runs)
    print(f"\n[core] chunk arrival latency at {loss}% loss: median / p95 (s)")
    for ax, rtt in zip(axes[0], rtts):
        for t in ARMS:
            v = np.sort([x for r in runs if r.transport == t and r.rtt == rtt and r.loss == loss
                         for p in r.peers for xs in p.hop_delay.values() for x in xs])
            if len(v):
                c, _, name = STYLE[t]
                ax.plot(v, np.arange(1, len(v) + 1) / len(v), color=c, label=name)
                print(f"  rtt {rtt:>3} {t:<12} {np.median(v):.2f} / {np.percentile(v, 95):.2f}")
        ax.set_title(f"RTT {rtt} ms, {loss:g}% loss", color=TEXT)
        ax.set_xlabel("chunk arrival delay after publish (s)")
        ax.set_xlim(left=0)
    axes[0][0].set_ylabel("fraction of chunks")
    legend_below(fig, axes[0][-1])
    fig.savefig(OUT / "3_arrival_latency_cdf.png", bbox_inches="tight")
    plt.close(fig)


def fig_mini(mini: Path) -> None:
    runs = [r for r in load_all(mini) if not r.invalid]
    if not runs:
        print(f"[mini] no valid runs under {mini}; skipped")
        return
    brs = sorted({r.bitrate for r in runs})
    arms = [a for a in ["quic-multi", "quic-multi-rr", "quic-single", "tcp"] if any(r.transport == a for r in runs)]
    fig, axes = plt.subplots(1, len(brs), figsize=(5.2 * len(brs), 4.4), sharey=True, squeeze=False)
    print(f"\n[mini] on-time ratio, RTT 80 ms, {mini}")
    for ax, br in zip(axes[0], brs):
        line_panel(ax, runs, arms, lambda r, br=br: r.bitrate == br, lambda r: r.loss)
        ax.set_title(f"{br // 1000} kbps stream", color=TEXT)
        ax.set_xlabel("random packet loss (%)")
        for t in arms:
            for x, (m, lo, hi, n) in cell_series(runs, t, lambda r, br=br: r.bitrate == br, lambda r: r.loss).items():
                print(f"  {br // 1000:>5}k loss {x:>4} {t:<14} {m:.3f} [{lo:.3f}, {hi:.3f}] n={n}")
    axes[0][0].set_ylabel("chunks played on time")
    fig.suptitle("Stream-per-chunk vs one stream vs TCP (RTT 80 ms, 10 seeds)", color=TEXT)
    legend_below(fig, axes[0][-1])
    fig.savefig(OUT / "4_ablation_by_bitrate.png", bbox_inches="tight")
    plt.close(fig)


def fig_h4(roots: list[Path]) -> None:
    roots = [r for r in roots if r.exists() and any(r.glob("*.p*.jsonl"))]
    if not roots:
        print("[h4] no punch data; skipped")
        return
    fig, axes = plt.subplots(1, len(roots), figsize=(6.2 * len(roots), 4.8), sharey=True, squeeze=False)
    for ax, root in zip(axes[0], roots):
        cells = load_punch(root)
        # Pool per NAT-pair class (unordered pair) and transport.
        pool = defaultdict(list)
        for (t, np_, _), v in cells.items():
            pool[(t, "/".join(sorted(np_.split("/"))))] += v
        classes = sorted({c for _, c in pool}, key=lambda c: (c.count("edm"), c))
        ts = [t for t in ["quic-multi", "tcp", "quic-single"] if any(k[0] == t for k in pool)]
        w = 0.8 / len(ts)
        print(f"\n[h4] {root}: direct punch success and relay rescue per class")
        for i, t in enumerate(ts):
            c, _, name = STYLE[t]
            ys, rs = [], []
            for cl in classes:
                v = pool.get((t, cl), [])
                k = sum(r["ok"] for r in v)
                rl = sum(r["relay_ok"] for r in v if not r["ok"])
                ys.append(k / len(v) if v else np.nan)
                rs.append((k + rl) / len(v) if v else np.nan)
                lo, hi = wilson(k, len(v))
                ms = [r["ms"] for r in v if "ms" in r]
                print(f"  {t:<12}{cl:<16} punched {k}/{len(v)} [{lo:.2f},{hi:.2f}]  +relay {rl}  "
                      f"median {np.median(ms) if ms else float('nan'):.0f} ms")
            y = np.arange(len(classes)) + (i - (len(ts) - 1) / 2) * w
            ax.barh(y, rs, height=w * 0.9, color=c, alpha=0.3, edgecolor="white", lw=1)
            ax.barh(y, ys, height=w * 0.9, color=c, edgecolor="white", lw=1, label=name)
        ax.set_yticks(np.arange(len(classes)), classes)
        ax.set_xlim(0, 1.02)
        ax.set_xticks([0, 0.5, 1], ["0%", "50%", "100%"])
        ax.grid(axis="y", visible=False)
        loss = root.name.rsplit("loss", 1)[-1]
        ax.set_title(f"{loss}% loss  (solid: direct punch, faded: + relay)", color=TEXT, fontsize=13)
        ax.set_xlabel("connection success (20 attempts per direction)")
        ax.invert_yaxis()
    fig.legend(*axes[0][0].get_legend_handles_labels(), frameon=False, loc="lower center", ncol=3, fontsize=12)
    fig.subplots_adjust(bottom=0.2)
    fig.suptitle("NAT traversal: hole punching vs NAT pair (eim = cone, edm = symmetric)", color=TEXT)
    fig.tight_layout(rect=(0, 0.07, 1, 1))
    fig.savefig(OUT / "5_nat_traversal.png", bbox_inches="tight")
    plt.close(fig)

    # Time to connect (max of the two sides), successful direct punches, 0%-loss root.
    cells = load_punch(roots[0])
    ts = [t for t in ["quic-multi", "quic-single", "tcp"] if any(k[0] == t for k in cells)]
    groups = [("cone / cone", lambda p: "edm" not in p), ("cone / symmetric", lambda p: "edm" in p)]
    fig, ax = plt.subplots(figsize=(8, 3.8))
    w = 0.8 / len(ts)
    for i, t in enumerate(ts):
        c, _, name = STYLE[t]
        for gi, (_, f) in enumerate(groups):
            d = [r["ms"] for (tt, p, _), v in cells.items() if tt == t and f(p) for r in v if "ms" in r]
            if not d:
                continue
            y = gi + (i - (len(ts) - 1) / 2) * w
            m = float(np.median(d))
            ax.barh(y, m, height=w * 0.9, color=c, edgecolor="white", label=name if gi == 0 else None)
            ax.text(m + 4, y, f"{m:.0f} ms  ({m / 80:.1f} RTT)", va="center", color=TEXT, fontsize=12)
    ax.set_yticks(range(len(groups)), [g for g, _ in groups])
    ax.invert_yaxis()
    ax.set_xlabel("median time to direct connection (ms), path RTT 80 ms")
    ax.set_xlim(0, 340)
    ax.grid(axis="y", visible=False)
    ax.set_title("Connection setup through NATs (incl. TLS handshake)", color=TEXT)
    legend_below(fig, ax)
    fig.savefig(OUT / "6_punch_time.png", bbox_inches="tight")
    plt.close(fig)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--core", default="results/quick-core")
    ap.add_argument("--mini", default="results/mini")
    ap.add_argument("--h4", nargs="*", default=["results/h4-v4-loss0", "results/h4-v4-loss5"])
    a = ap.parse_args()
    OUT.mkdir(parents=True, exist_ok=True)
    fig_core(Path(a.core))
    fig_mini(Path(a.mini))
    fig_h4([Path(p) for p in a.h4])
    print(f"\nwrote {OUT}")


if __name__ == "__main__":
    main()
