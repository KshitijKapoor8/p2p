"""Compute DESIGN §8 metrics from raw run directories (JSONL + manifest.json only)."""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from pathlib import Path

import numpy as np

NS = 1_000_000_000
WARMUP_S = 5.0


@dataclass
class PeerMetrics:
    node: str
    on_time: float  # M1
    n_counted: int
    in_order: float  # M2
    reorder_dist: list[int]
    startup_s: float | None  # M3
    e2e_s: list[float]  # M4 samples
    stalls: int  # M5
    stall_s: float
    stall_ratio: float
    hop_delay: dict[int, list[float]]  # M5b: hop -> [rx - pub] seconds
    ctrl_lat_s: list[float]  # M7
    ctrl_bytes: int
    data_bytes_unique: int
    dup_bytes: int
    handshake_s: list[float]  # M9
    # Warm-up values, reported next to M3/M9 (review m75 B1): chunks published, stalls and control
    # messages before ss_start.
    in_order_warm: float = float("nan")
    stall_warm_s: float = 0.0
    ctrl_lat_warm_s: list[float] = field(default_factory=list)


@dataclass
class RunMetrics:
    dir: Path
    transport: str
    seed: int
    loss: float
    rtt: int
    burst: str
    bitrate: int
    topology: str
    src_upload_bytes: int  # M6: source data+ctrl bytes sent (last cumulative counters)
    invalid: list[str]
    cpu_peak: float
    tbf_drop_rate: float = float("nan")  # bottleneck (tbf) drops / packets offered (review m75 B2)
    tbf_drop_up: float = float("nan")  # access uplinks (b<i>, up_mbps / src_up_mbps)
    tbf_drop_down: float = float("nan")  # access downlinks (a<i>, down_mbps)
    peers: list[PeerMetrics] = field(default_factory=list)

    @property
    def on_time(self) -> float:
        return float(np.mean([p.on_time for p in self.peers])) if self.peers else float("nan")

    def pct(self, attr: str, q: float) -> float:
        v = [x for p in self.peers for x in getattr(p, attr)]
        return float(np.percentile(v, q)) if v else float("nan")

    def mean(self, attr: str) -> float:
        v = [getattr(p, attr) for p in self.peers]
        v = [x for x in v if not np.isnan(x)]
        return float(np.mean(v)) if v else float("nan")

    @property
    def stall_ratio(self) -> float:
        return float(np.mean([p.stall_ratio for p in self.peers])) if self.peers else float("nan")

    @property
    def startup(self) -> float:
        v = [p.startup_s for p in self.peers if p.startup_s is not None]
        return float(np.mean(v)) if v else float("nan")

    @property
    def overhead(self) -> float:
        u = sum(p.data_bytes_unique for p in self.peers)
        return (sum(p.ctrl_bytes + p.dup_bytes for p in self.peers) / u) if u else float("nan")

    @property
    def cell(self) -> tuple:
        return (self.bitrate // 1000, self.loss, self.rtt, self.burst) + (
            (self.topology,) if self.topology != "mesh" else ()
        )


def load_events(p: Path) -> list[dict]:
    with p.open() as f:
        return [json.loads(line) for line in f if line.strip()]


def peer_metrics(evs: list[dict], node: str, cfg: dict, t0: int, end: int, slack_s: float) -> PeerMetrics:
    D = cfg["chunk_ms"] * 1_000_000
    delta = cfg["peer"]["delta_ms"] * 1_000_000
    pub = lambda s: t0 + (s + 1) * D  # noqa: E731
    join = next(e["t"] for e in evs if e["ev"] == "join")
    n_chunks = cfg["stream_s"] * 1000 // cfg["chunk_ms"]
    run_end = next((e["t"] for e in evs if e["ev"] == "run_end"), end)
    # Steady-state window (review m75 B1): every metric except M3/M9 excludes the warm-up.
    ss_start = join + int(WARMUP_S * NS)
    ss_end = end - delta
    in_ss = lambda seq: ss_start <= pub(seq) <= ss_end  # noqa: E731

    rx: dict[int, int] = {}
    order: list[int] = []
    order_warm: list[int] = []
    hop_delay: dict[int, list[float]] = {}
    ctrl_lat, ctrl_lat_warm, hs = [], [], []
    dup_bytes = uniq = 0
    play: dict[int, int] = {}
    stall_open = None
    stalls, stall_ns, stall_warm_ns = 0, 0, 0
    play_start = None
    stall_end_of_stream = None
    for e in evs:
        ev = e["ev"]
        if ev == "chunk_rx":
            s = e["seq"]
            if e["dup"]:
                if in_ss(s):
                    dup_bytes += e["size"]
                continue
            if s not in rx:
                rx[s] = e["t"]
                if pub(s) < ss_start:
                    order_warm.append(s)
                if in_ss(s):
                    order.append(s)
                    uniq += e["size"]
                    hop_delay.setdefault(e["hop"], []).append((e["t"] - e["pub_ns"]) / NS)
        elif ev == "ctrl_rx" and e["type"] in ("request", "buffermap"):  # M7 per DESIGN §8
            lat = (e["t"] - e["sent_ns"]) / NS
            if ss_start <= e["sent_ns"] <= ss_end:  # sent in steady state (JOURNAL 2026-11-28; m75 B1)
                ctrl_lat.append(lat)
            elif e["sent_ns"] < ss_start:
                ctrl_lat_warm.append(lat)
        elif ev == "conn_up" and e["initiator"]:  # M9: dial side only (review N5)
            hs.append(e["handshake_ns"] / NS)
        elif ev == "play_start":
            play_start = e["t"]
        elif ev == "play":
            play.setdefault(e["seq"], e["t"])
        elif ev == "stall_start":
            if e["seq"] >= n_chunks:  # end of stream, not a stall
                stall_end_of_stream = e["t"]
                continue
            stall_open = e["t"]
        elif ev == "stall_end" and stall_open is not None:
            stall_warm_ns += max(0, min(e["t"], ss_start) - stall_open)
            a = max(stall_open, ss_start)  # clip stalls to the steady-state window
            if e["t"] > a:
                stalls += 1  # stall overlapping the window counts once
                stall_ns += e["t"] - a
            stall_open = None
    if stall_open is not None and run_end > max(stall_open, ss_start):
        stalls += 1
        stall_ns += run_end - max(stall_open, ss_start)

    # S_p: seqs with pub(s) >= join + warmup and pub(s) <= end - Δ, and published at all.
    counted = [s for s in range(n_chunks) if pub(s) >= join + WARMUP_S * NS and pub(s) <= end - delta]
    deadline_slack = delta + int(slack_s * NS)
    ok = sum(1 for s in counted if s in rx and rx[s] <= pub(s) + deadline_slack)

    def in_order(seqs: list[int]) -> tuple[int, list[int]]:
        mx, k, dist = -1, 0, []
        for s in seqs:
            if s > mx:
                k += 1
                mx = s
            else:
                dist.append(mx - s)
        return k, dist

    inord, dist = in_order(order)
    inord_w, _ = in_order(order_warm)

    # M8 control bytes: delta of cumulative counters across [ss_start, end - Δ] (same window as the
    # data-byte denominator; review m75 B1).
    last_bytes: dict[int, dict] = {}
    base_bytes: dict[int, int] = {}
    for e in evs:
        if e["ev"] == "bytes" and e["t"] <= ss_end:
            last_bytes[e["neighbor"]] = e
            if e["t"] <= ss_start:
                base_bytes[e["neighbor"]] = e["ctrl_rx"]
    ctrl_bytes = sum(b["ctrl_rx"] - base_bytes.get(n, 0) for n, b in last_bytes.items())

    e2e = [(play[s] - pub(s)) / NS for s in counted if s in play]
    if stall_end_of_stream is not None:
        run_end = stall_end_of_stream
    played_for = (run_end - max(play_start, ss_start)) if play_start else 0
    return PeerMetrics(
        node=node,
        on_time=ok / len(counted) if counted else float("nan"),
        n_counted=len(counted),
        in_order=inord / len(order) if order else float("nan"),
        reorder_dist=dist,
        startup_s=(play_start - join) / NS if play_start else None,
        e2e_s=e2e,
        stalls=stalls,
        stall_s=stall_ns / NS,
        stall_ratio=stall_ns / played_for if played_for else float("nan"),
        hop_delay=hop_delay,
        ctrl_lat_s=ctrl_lat,
        ctrl_bytes=ctrl_bytes,
        data_bytes_unique=uniq,
        dup_bytes=dup_bytes,
        handshake_s=hs,
        in_order_warm=inord_w / len(order_warm) if order_warm else float("nan"),
        stall_warm_s=stall_warm_ns / NS,
        ctrl_lat_warm_s=ctrl_lat_warm,
    )


def src_upload(p: Path) -> int:
    """M6: total bytes the source sent (data + control), from its last per-neighbor counters."""
    if not p.exists():
        return 0
    last: dict[int, dict] = {}
    for e in load_events(p):
        if e["ev"] == "bytes":
            last[e["neighbor"]] = e
    return sum(b["data_tx"] + b["ctrl_tx"] for b in last.values())


def tbf_split(lc: dict) -> tuple[float, float]:
    """tbf drops / packets per direction from per-device after-before counters (review m75 B2).

    Device b<i> carries node i's upload (rate up_mbps, src_up_mbps for node 0), a<i> its download.
    """
    before = {d["dev"]: d for d in lc.get("before", [])}
    acc = {"b": [0, 0], "a": [0, 0]}
    for d in lc.get("after", []):
        b0 = before.get(d["dev"], {})
        k = d["dev"][0]
        if k in acc:
            acc[k][0] += d["tbf_dropped"] - b0.get("tbf_dropped", 0)
            acc[k][1] += d["netem_sent_pkts"] - b0.get("netem_sent_pkts", 0)
    f = lambda x: x[0] / x[1] if x[1] else float("nan")  # noqa: E731
    return f(acc["b"]), f(acc["a"])


def load_run(d: Path, slack_s: float = 0.0) -> RunMetrics:
    m = json.loads((d / "manifest.json").read_text())
    cfg = m["config"]
    r = RunMetrics(
        dir=d,
        transport=cfg["transport"],
        seed=cfg["seed"],
        loss=cfg["net"]["loss_pct"],
        rtt=cfg["net"]["rtt_ms"],
        burst=cfg["net"]["burst"],
        bitrate=cfg["bitrate_bps"],
        topology=cfg.get("topology", "mesh"),
        src_upload_bytes=src_upload(d / "src.jsonl"),
        invalid=list(m["invalid_reasons"]),
        cpu_peak=m["cpu"]["peak"],
        tbf_drop_rate=(lc["tbf_dropped"] / lc["packets"]) if (lc := m.get("loss_check")) and lc.get("packets")
        else float("nan"),
    )
    r.tbf_drop_up, r.tbf_drop_down = tbf_split(m.get("loss_check") or {})
    # Peer event logs only: NAT runs also write p<i>.punch.jsonl (setup-phase attempt reports).
    for f in sorted(x for x in d.glob("p*.jsonl") if x.name[1:-6].isdigit()):
        evs = load_events(f)
        if not any(e["ev"] == "run_end" for e in evs):
            r.invalid.append(f"{f.stem}: no run_end")
        r.peers.append(peer_metrics(evs, f.stem, cfg, m["t0_ns"], m["end_ns"], slack_s))
    if len(r.peers) != cfg["n_peers"]:
        r.invalid.append(f"expected {cfg['n_peers']} peer logs, found {len(r.peers)}")
    return r


def load_all(root: Path, slack_s: float = 0.0) -> list[RunMetrics]:
    return [load_run(p.parent, slack_s) for p in sorted(root.rglob("manifest.json"))]


def bootstrap_ci(x, n=10_000, seed=0, alpha=0.05) -> tuple[float, float, float]:
    x = np.asarray([v for v in x if not np.isnan(v)], dtype=float)
    if len(x) == 0:
        return (float("nan"),) * 3
    rng = np.random.default_rng(seed)
    means = rng.choice(x, size=(n, len(x)), replace=True).mean(axis=1)
    return float(x.mean()), float(np.quantile(means, alpha / 2)), float(np.quantile(means, 1 - alpha / 2))


def paired_stats(d) -> dict:
    """Paired-difference summary: mean, bootstrap CI, t CI, Wilcoxon p (review N6).

    With n<=5 the percentile bootstrap undercovers; the t interval is reported alongside and the
    wider of the two should be used for claims.
    """
    from scipy import stats

    x = np.asarray([v for v in d if not np.isnan(v)], dtype=float)
    n = len(x)
    out = {"n": n, "mean": float("nan"), "boot_lo": float("nan"), "boot_hi": float("nan"),
           "t_lo": float("nan"), "t_hi": float("nan"), "wilcoxon_p": float("nan")}
    if n == 0:
        return out
    m, blo, bhi = bootstrap_ci(x)
    out.update(mean=m, boot_lo=blo, boot_hi=bhi)
    if n >= 2:
        se = x.std(ddof=1) / np.sqrt(n)
        h = stats.t.ppf(0.975, n - 1) * se
        out.update(t_lo=m - h, t_hi=m + h)
        if np.any(x != 0):
            out["wilcoxon_p"] = float(stats.wilcoxon(x).pvalue)
    return out
