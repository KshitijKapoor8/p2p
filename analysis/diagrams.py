"""Explanatory diagrams for the talk (no data): head-of-line blocking, the system/testbed, and the peer design.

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


def p2p():
    """How one peer works: its buffer, the scheduler's choice, and the pull protocol."""
    fig, ax = plt.subplots(figsize=(14, 8.4))
    fig.subplots_adjust(0, 0, 1, 1)
    ax.set_xlim(0, 14)
    ax.set_ylim(0, 8.4)
    ax.axis("off")
    HELD, PLAYED, MISS = PKT, "#eeeeee", "white"

    # --- top: peer A's buffer ---------------------------------------------------------------------
    ax.text(0.2, 8.25, "Inside one peer: its buffer, and what it asks for next", ha="left", va="top",
            fontsize=17, fontweight="bold", color=TEXT)
    seqs = list(range(20, 33))
    state = {20: "played", 21: "played", 22: "held", 23: "held", 24: "urgent", 25: "held", 26: "miss",
             27: "miss", 28: "held", 29: "miss", 30: "miss", 31: "future", 32: "future"}
    x0, sw, y0, sh = 1.0, 0.92, 5.95, 0.8
    xs = {q: x0 + i * sw for i, q in enumerate(seqs)}
    for q in seqs:
        st = state[q]
        fc = {"played": PLAYED, "held": HELD}.get(st, MISS)
        ec = {"urgent": LOST, "miss": MUTED, "future": LINE}.get(st, "#7a9cc6")
        ls = {"urgent": "--", "miss": "--", "future": ":"}.get(st, "-")
        ax.add_patch(Rectangle((xs[q], y0), sw - 0.08, sh, fc=fc, ec=ec, lw=2.2 if st == "urgent" else 1.3, ls=ls))
        ax.text(xs[q] + (sw - 0.08) / 2, y0 + sh / 2, str(q), ha="center", va="center", fontsize=13,
                color=MUTED if st in ("played", "future") else TEXT,
                fontweight="bold" if st == "urgent" else "normal")
    ax.text(0.85, y0 + sh / 2, "chunk", ha="right", va="center", fontsize=11, color=MUTED)
    # playhead
    px = xs[22] + (sw - 0.08) / 2
    arrow(ax, (px, y0 + sh + 0.55), (px, y0 + sh + 0.05), color=TEXT, lw=2)
    ax.text(px, y0 + sh + 0.6, "playing now", ha="center", va="bottom", fontsize=12, color=TEXT)

    def bracket(a, b, y, label, color, up=False):
        xa, xb = xs[a] + 0.04, xs[b] + sw - 0.12
        d = 0.15 if up else -0.15
        ax.plot([xa, xa, xb, xb], [y - d, y, y, y - d], color=color, lw=1.8)
        ax.text((xa + xb) / 2, y + (0.08 if up else -0.1), label, ha="center", va="bottom" if up else "top",
                fontsize=11.5, color=color, fontweight="bold")

    bracket(23, 32, y0 + sh + 0.3, "request window: the next 10 chunks", MUTED, up=True)
    bracket(23, 25, y0 - 0.2, "next 3 to play:\nearliest deadline first", LOST)
    bracket(26, 30, y0 - 0.2, "the rest: rarest first\n(fewest neighbours have it)", QUIC)
    ax.text(xs[24] + (sw - 0.08) / 2, y0 - 0.95, "\u2192 ask for 24 now", ha="center", va="top", fontsize=12,
            color=LOST, fontweight="bold")
    # key
    kx, ky = 13.3, y0 + sh - 0.05
    for i, (lbl, fc, ec, ls) in enumerate([("have it", HELD, "#7a9cc6", "-"), ("missing", MISS, MUTED, "--"),
                                            ("already played", PLAYED, "#7a9cc6", "-"), ("not made yet", MISS, LINE, ":")]):
        yy = ky - i * 0.36
        ax.add_patch(Rectangle((kx - 0.05, yy - 0.12), 0.26, 0.24, fc=fc, ec=ec, ls=ls, lw=1.2))
        ax.text(kx + 0.3, yy, lbl, ha="left", va="center", fontsize=10.5, color=TEXT)
    ax.set_xlim(0, 15.0)

    # --- bottom left: the pull protocol -----------------------------------------------------------
    ax.text(0.2, 3.65, "The pull protocol between two neighbours", ha="left", va="top", fontsize=15,
            fontweight="bold", color=TEXT)
    ax_, bx = 1.5, 6.9
    for x, name in ((ax_, "Peer A"), (bx, "Neighbour B")):
        box(ax, x - 0.75, 2.75, 1.5, 0.5, ec=QUIC, lw=2)
        ax.text(x, 3.0, name, ha="center", va="center", fontsize=12.5, color=TEXT)
        ax.plot([x, x], [2.75, 0.25], color=LINE, lw=1.5, ls="--")
    msgs = [(bx, ax_, "BUFFERMAP: \u201cI have 18\u201330\u201d  (every 250 ms)"),
            (ax_, bx, "REQUEST 24"),
            (bx, ax_, "CHUNK 24  (the only step that differs by transport)"),
            (ax_, bx, "HAVE 24  (to every neighbour: now A can serve it)")]
    for i, (a, b, lbl) in enumerate(msgs):
        y = 2.35 - i * 0.62
        arrow(ax, (a, y - 0.1), (b, y - 0.1), color=TCP if i == 2 else MUTED, lw=2)
        ax.text((ax_ + bx) / 2, y - 0.02, lbl, ha="center", va="bottom", fontsize=11.5, color=TEXT)
        ax.add_patch(plt.Circle((ax_ - 1.05, y - 0.1), 0.17, fc=TEXT, ec=TEXT))
        ax.text(ax_ - 1.05, y - 0.1, str(i + 1), ha="center", va="center", fontsize=10, color="white")

    # --- bottom right: the rules ------------------------------------------------------------------
    rx = 8.4
    box(ax, rx, 0.2, 6.0, 3.45, fc="#f7f9fc", ec=LINE)
    ax.text(rx + 0.2, 3.5, "Rules every peer follows", ha="left", va="top", fontsize=14, fontweight="bold", color=TEXT)
    rules = ["Ask the neighbour with the fewest pending requests\n(at most 4 requests in flight per neighbour)",
             "No reply within 3 s \u2192 ask a different neighbour",
             "Still missing when it's due \u2192 the video stalls\n(chunks are never skipped)",
             "Everyone re-serves what they have: viewers are uploaders",
             "Joining: a rendezvous server assigns 4 neighbours,\nhelps hole-punch through NATs, relays if that fails"]
    y = 2.95
    for r in rules:
        ax.text(rx + 0.25, y, "\u2022", ha="left", va="top", fontsize=12, color=TEXT)
        ax.text(rx + 0.5, y, r, ha="left", va="top", fontsize=11.5, color=TEXT, linespacing=1.25)
        y -= 0.2 + 0.24 * (r.count("\n") + 1)

    fig.savefig(OUT / "0c_p2p_design.png", bbox_inches="tight", facecolor="white")
    plt.close(fig)


if __name__ == "__main__":
    OUT.mkdir(parents=True, exist_ok=True)
    hol()
    system()
    p2p()
    print("wrote", OUT / "0a_hol_blocking.png", OUT / "0b_system.png", OUT / "0c_p2p_design.png")
