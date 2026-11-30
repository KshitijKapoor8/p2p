"""Explanatory diagrams for the talk (no data): head-of-line blocking and the system/testbed.

uv run --project analysis analysis/diagrams.py  ->  analysis/out/slides/0a_hol_blocking.png, 0b_system.png
"""
import math
from pathlib import Path

import matplotlib.pyplot as plt
from matplotlib.patches import FancyArrowPatch, FancyBboxPatch, Rectangle

OUT = Path(__file__).parent / "out" / "slides"
TEXT, MUTED, LINE = "#191919", "#666666", "#b8b8b8"
PKT, BLOCK, OK, LOST = "#dbe7f7", "#d9480f", "#1e8a4c", "#d62828"
QUIC, TCP, SRC = "#257de0", "#f47230", "#444444"
plt.rcParams.update({"font.size": 14, "savefig.dpi": 200, "font.family": "DejaVu Sans"})


def box(ax, x, y, w, h, fc="white", ec=LINE, lw=1.5, r=0.12, ls="-"):
    ax.add_patch(FancyBboxPatch((x, y), w, h, boxstyle=f"round,pad=0,rounding_size={r}",
                                fc=fc, ec=ec, lw=lw, ls=ls))


def arrow(ax, a, b, color=MUTED, lw=1.8, ls="-", style="-|>"):
    ax.add_patch(FancyArrowPatch(a, b, arrowstyle=style, mutation_scale=16, color=color, lw=lw, ls=ls,
                                 shrinkA=0, shrinkB=0))


def packet(ax, x, y, label, lost=False, s=0.5):
    if lost:
        ax.add_patch(Rectangle((x - s / 2, y - s / 2), s, s, fc="white", ec=LOST, lw=2, ls="--"))
        ax.text(x, y, "✗", ha="center", va="center", color=LOST, fontsize=17, fontweight="bold")
    else:
        ax.add_patch(Rectangle((x - s / 2, y - s / 2), s, s, fc=PKT, ec="#7a9cc6", lw=1.2))
        ax.text(x, y, label, ha="center", va="center", color=TEXT, fontsize=12)


def hol():
    fig, ax = plt.subplots(figsize=(13, 6.4))
    ax.set_xlim(0, 13.85)
    ax.set_ylim(0, 10.4)
    ax.axis("off")
    # packet slots, left = sent last; chunk 5 is at the front, its middle packet is lost
    xs = [2.9 + 0.72 * i for i in range(9)]
    chunk = [7, 7, 7, 6, 6, 6, 5, 5, 5]
    lost_i = 7

    def ends(y0, h, title, color):
        box(ax, 0.2, y0, 1.7, h, ec=color, lw=2)
        ax.text(1.05, y0 + h / 2, "Sender", ha="center", va="center", color=TEXT)
        box(ax, 10.15, y0, 3.6, h, ec=color, lw=2)
        ax.text(0.2, y0 + h + 0.35, title, ha="left", va="bottom", color=color, fontsize=16, fontweight="bold")

    def recv(y, chunk_no, ok):
        word, c = ("delivered", OK) if ok else (("waits for resend" if chunk_no == 5 else "blocked by 5"), BLOCK)
        mark = "✓" if ok else "✗" if chunk_no == 5 else "…"
        ax.text(10.35, y, f"chunk {chunk_no}", ha="left", va="center", color=TEXT, fontsize=12)
        ax.text(11.35, y, f"{mark} {word}", ha="left", va="center", color=c, fontsize=11, fontweight="bold")

    # --- TCP: one ordered byte stream -----------------------------------------------------------
    y0, h = 6.0, 2.6
    ends(y0, h, "TCP: one ordered byte stream", TCP)
    yc = y0 + h / 2
    box(ax, 2.35, yc - 0.5, 7.4, 1.0, fc="#fbfbfb", ec=LINE, r=0.5)
    for i, (x, c) in enumerate(zip(xs, chunk)):
        packet(ax, x, yc, str(c), lost=(i == lost_i))
    arrow(ax, (1.95, yc), (2.3, yc))
    arrow(ax, (9.8, yc), (10.1, yc))
    for j, c in enumerate([5, 6, 7]):
        recv(yc + 0.75 - 0.75 * j, c, ok=False)
    ax.text(6.05, y0 - 0.15, "Chunks 6 and 7 have arrived, but TCP holds them until chunk 5's lost packet is resent (≥ 1 RTT)",
            ha="center", va="top", color=MUTED, fontsize=11.5)

    # --- QUIC: one stream per chunk -------------------------------------------------------------
    y0, h = 0.9, 3.4
    ends(y0, h, "QUIC: one stream per chunk", QUIC)
    lanes = {5: y0 + h - 0.65, 6: y0 + h / 2, 7: y0 + 0.65}
    for c, y in lanes.items():
        box(ax, 2.35, y - 0.38, 7.4, 0.76, fc="#fbfbfb", ec=LINE, r=0.38)
        lx, ha = (9.6, "right") if c == 7 else (2.55, "left")
        ax.text(lx, y, f"stream {c}", ha=ha, va="center", color=MUTED, fontsize=10.5)
        for i, (x, cc) in enumerate(zip(xs, chunk)):
            if cc == c:
                packet(ax, x, y, str(c), lost=(i == lost_i), s=0.46)
        arrow(ax, (9.8, y), (10.1, y))
        recv(y, c, ok=(c != 5))
    for y in lanes.values():
        arrow(ax, (1.95, y0 + h / 2), (2.3, y), lw=1.2)
    ax.text(6.05, y0 - 0.15, "A loss only delays its own chunk; 6 and 7 go straight to the player",
            ha="center", va="top", color=MUTED, fontsize=11.5)

    fig.savefig(OUT / "0a_hol_blocking.png", bbox_inches="tight", facecolor="white")
    plt.close(fig)


def system():
    fig, ax = plt.subplots(figsize=(14, 7.4))
    fig.subplots_adjust(0, 0, 1, 1)  # 1 data unit = 1 inch on both axes, so circles stay round
    ax.set_xlim(0, 14)
    ax.set_ylim(0, 7.4)
    ax.axis("off")

    # --- left: the overlay ----------------------------------------------------------------------
    ax.text(0.2, 7.25, "Overlay: mesh-pull swarm", ha="left", va="top", fontsize=17, fontweight="bold", color=TEXT)
    cx, cy, r, n = 2.9, 3.6, 2.3, 10
    pos = [(cx + r * math.cos(math.pi / 2 - 2 * math.pi * i / n), cy + r * math.sin(math.pi / 2 - 2 * math.pi * i / n))
           for i in range(n)]
    for i in range(n):  # illustrative degree-4 mesh
        for d in (1, 2):
            j = (i + d) % n
            ax.plot([pos[i][0], pos[j][0]], [pos[i][1], pos[j][1]], color=LINE, lw=1.3, zorder=1)
    for i in (0, 3, 5, 8):  # source feeds k_src = 4 peers
        ax.plot([cx, pos[i][0]], [cy, pos[i][1]], color=SRC, lw=2, zorder=1)
    for i, (x, y) in enumerate(pos):
        ax.add_patch(plt.Circle((x, y), 0.3, fc="white", ec=QUIC, lw=2, zorder=3))
        ax.text(x, y, str(i + 1), ha="center", va="center", fontsize=13, zorder=4, color=TEXT)
    ax.add_patch(plt.Circle((cx, cy), 0.52, fc=SRC, ec=SRC, zorder=3))
    ax.text(cx, cy, "source", ha="center", va="center", color="white", fontsize=12, zorder=4)
    box(ax, 4.85, 5.75, 1.6, 0.8, fc="#f4f4f4", ec=MUTED, ls="--")
    ax.text(5.65, 6.15, "rendezvous\n+ relay", ha="center", va="center", fontsize=12, color=TEXT)
    ax.text(0.2, 0.55, "10 peers, 4 neighbours each, 1 s chunks, 6 s playout deadline\n"
                       "Same seed \u21d2 same graph, joins and loss for every transport",
            ha="left", va="center", fontsize=12.5, color=MUTED, linespacing=1.4)

    # --- right: one node's path through the testbed --------------------------------------------
    x0, w = 7.3, 6.5
    ax.text(x0, 7.25, "Testbed: one node (Linux namespaces)", ha="left", va="top", fontsize=17,
            fontweight="bold", color=TEXT)
    layers = [
        ("Peer process", "Same scheduler, buffer and playout code for every arm\n"
                         "Transport, the only part that changes:\n"
                         "   QUIC per chunk \u00b7 QUIC round-robin\n   QUIC one stream \u00b7 TCP + TLS 1.3", QUIC, 1.5),
        ("NAT gateway (NAT runs only)", "nftables: full cone, restricted, port-restricted, symmetric", MUTED, 0.82),
        ("Access link", "tbf: 4 Mbit/s up, 20 Mbit/s down (source: 8 up)\n"
                        "netem: delay and random loss, both directions", TCP, 1.08),
        ("Core router", "connects all nodes, the rendezvous and the relay", MUTED, 0.82),
    ]
    y = 6.65
    for k, (title, body, color, h) in enumerate(layers):
        y -= h
        box(ax, x0, y, w, h, ec=color, lw=2)
        ax.text(x0 + 0.18, y + h - 0.12, title, ha="left", va="top", fontsize=14, fontweight="bold", color=TEXT)
        ax.text(x0 + 0.18, y + h - 0.45, body, ha="left", va="top", fontsize=12.5, color=TEXT, linespacing=1.3)
        if k < len(layers) - 1:
            ax.plot([x0 + w / 2] * 2, [y, y - 0.3], color=MUTED, lw=2.5)
            y -= 0.3
    ax.text(x0, y - 0.18, "Fairness: Cubic on both, equal 4 MB buffers, TCP_NODELAY,\nsame TLS 1.3 cipher suite",
            ha="left", va="top", fontsize=12.5, color=MUTED, linespacing=1.3)

    fig.savefig(OUT / "0b_system.png", bbox_inches="tight", facecolor="white")
    plt.close(fig)


if __name__ == "__main__":
    OUT.mkdir(parents=True, exist_ok=True)
    hol()
    system()
    print("wrote", OUT / "0a_hol_blocking.png", OUT / "0b_system.png")
