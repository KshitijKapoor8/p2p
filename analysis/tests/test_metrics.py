"""Synthetic-log test of the steady-state window (review m75 B1).

Run: uv run --project analysis --with pytest pytest analysis/tests -q
"""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parents[1]))
from metrics import NS, peer_metrics  # noqa: E402

CFG = {"chunk_ms": 1000, "stream_s": 30, "peer": {"delta_ms": 6000}}
T0 = 0
END = 30 * NS  # end_ns; ss_end = end - Δ = 24 s
JOIN = 1 * NS  # ss_start = join + 5 s = 6 s
pub = lambda s: T0 + (s + 1) * NS  # noqa: E731


def chunk(seq, t, dup=False):
    return {"ev": "chunk_rx", "t": t, "seq": seq, "dup": dup, "size": 100, "hop": 1, "pub_ns": pub(seq)}


def ctrl(sent, t):
    return {"ev": "ctrl_rx", "t": t, "type": "request", "sent_ns": sent}


def bytes_(t, ctrl_rx):
    return {"ev": "bytes", "t": t, "neighbor": 1, "ctrl_rx": ctrl_rx, "data_tx": 0, "ctrl_tx": 0}


def run():
    evs = [{"ev": "join", "t": JOIN}, {"ev": "play_start", "t": 2 * NS}]
    # Warm-up chunks 0..4 (pub 1..5 s) arrive out of order; steady-state 5..22 (pub 6..23 s) in order.
    for i, s in enumerate([1, 0, 3, 2, 4]):  # arrival order differs from seq order
        evs.append(chunk(s, 2 * NS + i * 300_000_000))
    for s in range(5, 23):
        evs.append(chunk(s, pub(s) + NS // 2))
    evs.append(chunk(10, pub(10) + NS, dup=True))  # steady-state duplicate
    evs.append(chunk(1, pub(1) + NS, dup=True))  # warm-up duplicate (excluded)
    # Control: one warm-up message, one steady-state, one in the tail after end - Δ.
    evs += [ctrl(3 * NS, 3 * NS + 100_000_000), ctrl(10 * NS, 10 * NS + 50_000_000),
            ctrl(26 * NS, 26 * NS + 900_000_000)]
    # Stalls: fully in warm-up (2-3 s), straddling ss_start (5-7 s), fully in steady state (12-12.5 s).
    for a, b in [(2, 3), (5, 7), (12, 12.5)]:
        evs += [{"ev": "stall_start", "t": int(a * NS), "seq": 0}, {"ev": "stall_end", "t": int(b * NS)}]
    # Control-byte counters: baseline at ss_start, last in-window at 24 s, tail sample excluded.
    evs += [bytes_(5 * NS, 1000), bytes_(6 * NS, 1500), bytes_(24 * NS, 4500), bytes_(29 * NS, 99_999)]
    evs.append({"ev": "run_end", "t": 30 * NS})
    evs.sort(key=lambda e: e["t"])
    return peer_metrics(evs, "p1", CFG, T0, END, 0.0)


def test_warmup_chunks_excluded():
    m = run()
    assert m.in_order == 1.0  # the reordering happened in warm-up only
    assert m.in_order_warm < 1.0
    assert m.dup_bytes == 100  # warm-up duplicate not counted
    assert m.data_bytes_unique == 100 * len(range(5, 23))  # window seqs 5..23 (pub 6..24 s), received 5..22


def test_ctrl_window():
    m = run()
    assert m.ctrl_lat_s == [0.05]  # warm-up and tail messages excluded
    assert m.ctrl_lat_warm_s == [0.1]
    assert m.ctrl_bytes == 4500 - 1500  # delta over [ss_start, end - Δ]


def test_stalls_clipped():
    m = run()
    assert m.stalls == 2  # straddling + steady-state; warm-up-only stall excluded
    assert abs(m.stall_s - 1.5) < 1e-9  # 1 s (6-7, clipped) + 0.5 s
    assert abs(m.stall_warm_s - 2.0) < 1e-9  # 1 s (2-3) + 1 s (5-6)
