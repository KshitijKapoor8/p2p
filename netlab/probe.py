#!/usr/bin/env python3
"""UDP one-way probe for netlab calibration (DESIGN §9, review m75-pre B4). Stdlib only.

  probe.py recv <port> <seconds> [--lost-out PATH]
  probe.py send <dst> <port> <count> <rate_pps> <size>

Each datagram carries (seq, CLOCK_MONOTONIC send ns, count). All netns share CLOCK_MONOTONIC, so
recv_ns - send_ns is a true one-way delay. The receiver stops at <seconds>, or 3 s after the last
packet once something has arrived, and prints one JSON object on stdout:
  sent, received, loss, Wilson 95% CI (assumes independent losses), batch-means 95% CI (robust to
  bursty/correlated loss), burst-length distribution of consecutive losses, one-way delay
  percentiles, duplicates/reordering, and the receiver netns' UDP RcvbufErrors/InErrors delta (a
  non-zero delta means the receiver itself dropped packets and the run is not a clean measurement).
--lost-out writes the lost sequence numbers, one per line (used for the seed-determinism check).
"""
import json
import math
import socket
import struct
import sys
import time

HDR = struct.Struct("!QQQ")  # seq, send_ns, count
IDLE_S = 3.0


def now_ns():
    return time.clock_gettime_ns(time.CLOCK_MONOTONIC)


def udp_snmp():
    """(InErrors, RcvbufErrors) from /proc/net/snmp of the current netns."""
    try:
        with open("/proc/net/snmp") as f:
            rows = [l.split() for l in f if l.startswith("Udp:")]
        d = dict(zip(rows[0][1:], map(int, rows[1][1:])))
        return d.get("InErrors", 0), d.get("RcvbufErrors", 0)
    except (OSError, IndexError, ValueError):
        return 0, 0


def wilson(k, n, z=1.959964):
    if n == 0:
        return (0.0, 1.0)
    p = k / n
    den = 1 + z * z / n
    c = (p + z * z / (2 * n)) / den
    h = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / den
    return (max(0.0, c - h), min(1.0, c + h))


def batch_ci(bitmap, batches=50):
    """95% CI for the loss rate from batch means (t, df = batches-1); tolerates correlation."""
    n = len(bitmap)
    if n < batches * 10:
        return None
    size = n // batches
    xs = [1 - sum(bitmap[i * size:(i + 1) * size]) / size for i in range(batches)]
    m = sum(xs) / batches
    sd = math.sqrt(sum((x - m) ** 2 for x in xs) / (batches - 1))
    t = 2.0096  # t_{0.975, 49}
    h = t * sd / math.sqrt(batches)
    return (max(0.0, m - h), m + h)


def pct(sorted_xs, q):
    if not sorted_xs:
        return None
    i = min(len(sorted_xs) - 1, max(0, math.ceil(q * len(sorted_xs)) - 1))
    return sorted_xs[i]


def recv(port, seconds, lost_out=None):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    for opt in (getattr(socket, "SO_RCVBUFFORCE", None), socket.SO_RCVBUF):
        if opt is None:
            continue
        try:
            s.setsockopt(socket.SOL_SOCKET, opt, 16 << 20)
            break
        except OSError:
            pass
    s.bind(("0.0.0.0", port))
    s.settimeout(0.5)
    snmp0 = udp_snmp()
    print(f"probe recv: listening on :{port} for {seconds}s", file=sys.stderr, flush=True)
    t_end = time.monotonic() + seconds
    got = {}  # seq -> one-way delay ns (first copy)
    count = 0
    dups = reord = 0
    max_seq = -1
    last_rx = None
    while True:
        t = time.monotonic()
        if t >= t_end or (last_rx is not None and t - last_rx > IDLE_S):
            break
        try:
            data = s.recv(65535)
        except socket.timeout:
            continue
        rx = now_ns()
        last_rx = time.monotonic()
        if len(data) < HDR.size:
            continue
        seq, tx, cnt = HDR.unpack_from(data)
        count = max(count, cnt)
        if seq in got:
            dups += 1
            continue
        if seq < max_seq:
            reord += 1
        max_seq = max(max_seq, seq)
        got[seq] = rx - tx
    snmp1 = udp_snmp()
    sent = count if count else max_seq + 1
    bitmap = bytearray(sent)
    for q in got:
        if q < sent:
            bitmap[q] = 1
    received = sum(bitmap)
    lost = sent - received
    # Runs of consecutive losses.
    hist = {}
    run = 0
    lost_seqs = []
    for i, b in enumerate(bitmap):
        if b:
            if run:
                hist[run] = hist.get(run, 0) + 1
            run = 0
        else:
            run += 1
            lost_seqs.append(i)
    if run:
        hist[run] = hist.get(run, 0) + 1
    nb = sum(hist.values())
    delays = sorted(v / 1e6 for v in got.values())
    lo, hi = wilson(lost, sent)
    bci = batch_ci(bitmap)
    out = {
        "sent": sent,
        "received": received,
        "lost": lost,
        "loss": lost / sent if sent else None,
        "loss_wilson95": [lo, hi],
        "loss_batch95": list(bci) if bci else None,
        "bursts": nb,
        "burst_mean": (lost / nb) if nb else 0.0,
        "burst_hist": {str(k): hist[k] for k in sorted(hist)},
        "owd_ms": {
            "min": delays[0] if delays else None,
            "p50": pct(delays, 0.50),
            "p95": pct(delays, 0.95),
            "p99": pct(delays, 0.99),
            "max": delays[-1] if delays else None,
            "mean": sum(delays) / len(delays) if delays else None,
        },
        "duplicates": dups,
        "reordered": reord,
        "rx_udp_inerrors": snmp1[0] - snmp0[0],
        "rx_udp_rcvbuferrors": snmp1[1] - snmp0[1],
    }
    if lost_out:
        with open(lost_out, "w") as f:
            f.write("".join(f"{q}\n" for q in lost_seqs))
    print(json.dumps(out))


def send(dst, port, count, rate, size):
    size = max(size, HDR.size)
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    pad = b"\0" * (size - HDR.size)
    gap = 1e9 / rate
    t0 = now_ns()
    errs = 0
    for seq in range(count):
        due = t0 + int(seq * gap)
        while True:
            d = due - now_ns()
            if d <= 0:
                break
            if d > 200_000:
                time.sleep((d - 100_000) / 1e9)
        try:
            s.sendto(HDR.pack(seq, now_ns(), count) + pad, (dst, port))
        except OSError:
            errs += 1
    dur = (now_ns() - t0) / 1e9
    print(json.dumps({"sent": count, "send_errors": errs, "duration_s": dur,
                      "achieved_pps": count / dur if dur else None}), file=sys.stderr)


def main(a):
    if len(a) >= 3 and a[0] == "recv":
        lost_out = None
        if "--lost-out" in a:
            lost_out = a[a.index("--lost-out") + 1]
        recv(int(a[1]), float(a[2]), lost_out)
    elif len(a) == 6 and a[0] == "send":
        send(a[1], int(a[2]), int(a[3]), float(a[4]), int(a[5]))
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
