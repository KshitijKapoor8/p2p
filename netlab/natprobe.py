#!/usr/bin/env python3
"""NAT behaviour probe for netlab (DESIGN §9, RFC 4787 terminology, RFC 5780-style tests). Stdlib only.

  natprobe.py reflect <ip1> <ip2> <port> <seconds>
      Reflector (run in the public netns p2ps-n0). UDP on {ip1,ip2} x {P,P+1}, TCP listeners on the
      same four endpoints. Every UDP request gets a JSON reply carrying the observed source ip:port,
      sent from the endpoint named in the request's "from" field ("same", "port" = (same ip, other
      port), "both" = (other ip, other port)). Each TCP connection gets "<ip>:<port>\\n" and is closed.
      Also a tiny punch rendezvous: {"op":"reg","pair":..,"name":..} is answered with the peer's
      observed address once both names of a pair have registered.
  natprobe.py udp <ip1> <ip2> <port>
      UDP client, ONE socket. Filtering first (before ip2 or port P+1 has ever been contacted, so no
      conntrack/set state for them exists): reply-from (ip2,P+1) received => EIF; else reply-from
      (ip1,P+1) received => ADF; else APDF. Then mapping: mapped addresses seen by (ip1,P), (ip2,P),
      (ip2,P+1): all equal => EIM; (ip1,P) != (ip2,P) and (ip2,P) == (ip2,P+1) => ADM; else APDM.
  natprobe.py tcp <ip1> <ip2> <port>
      TCP mapping: three simultaneous connections from ONE local port (SO_REUSEADDR/SO_REUSEPORT) to
      (ip1,P), (ip2,P), (ip2,P+1); same classification as UDP. (TCP filtering is not tested.)
  natprobe.py punch <ip1> <port> <pair> <name> <seconds>
      UDP hole punch with ONE socket: register at (ip1,P), learn the peer's reflexive address, then
      send to it every 50 ms. Like ICE, a packet arriving from an unknown peer address adds that
      address as a target (peer-reflexive candidate). Success = a packet from the peer that says the
      peer has already heard us (a two-way path), within <seconds> of learning the peer address.
Every client prints one JSON object on stdout.
"""
import json
import selectors
import socket
import sys
import time

TIMEOUT = 0.4
TRIES = 3


def jdump(o):
    return json.dumps(o, sort_keys=True).encode()


def reflect(ip1, ip2, port, seconds):
    ips, ports = (ip1, ip2), (port, port + 1)
    sel = selectors.DefaultSelector()
    udp = {}
    for ip in ips:
        for p in ports:
            u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            u.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            u.bind((ip, p))
            udp[(ip, p)] = u
            sel.register(u, selectors.EVENT_READ, ("udp", (ip, p)))
            t = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            t.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            t.bind((ip, p))
            t.listen(64)
            sel.register(t, selectors.EVENT_READ, ("tcp", (ip, p)))
    other_ip = {ip1: ip2, ip2: ip1}
    other_port = {port: port + 1, port + 1: port}
    regs = {}  # pair -> {name: "ip:port"}
    print(f"natprobe reflect: {ips} x {ports} for {seconds}s", file=sys.stderr, flush=True)
    t_end = time.monotonic() + seconds
    while time.monotonic() < t_end:
        for key, _ in sel.select(timeout=0.5):
            kind, (lip, lp) = key.data
            if kind == "tcp":
                try:
                    c, (rip, rp) = key.fileobj.accept()
                    c.sendall(f"{rip}:{rp}\n".encode())
                    c.close()
                except OSError:
                    pass
                continue
            try:
                data, (rip, rp) = key.fileobj.recvfrom(2048)
                req = json.loads(data)
            except (OSError, ValueError):
                continue
            obs = f"{rip}:{rp}"
            if req.get("op") == "reg":
                pr = regs.setdefault(req["pair"], {})
                pr[req["name"]] = obs
                peers = [v for k, v in pr.items() if k != req["name"]]
                rep = {"id": req.get("id"), "mapped": obs, "peer": peers[0] if peers else None}
                key.fileobj.sendto(jdump(rep), (rip, rp))
                continue
            frm = req.get("from", "same")
            src = {"same": (lip, lp), "port": (lip, other_port[lp]),
                   "both": (other_ip[lip], other_port[lp])}.get(frm)
            if src is None:
                continue
            rep = {"id": req.get("id"), "mapped": obs, "replied_from": f"{src[0]}:{src[1]}"}
            try:
                udp[src].sendto(jdump(rep), (rip, rp))
            except OSError:
                pass


def classify(m1, m2, m3):
    if None in (m1, m2, m3):
        return "UNKNOWN"
    if m1 == m2 == m3:
        return "EIM"
    if m1 != m2 and m2 == m3:
        return "ADM"
    return "APDM"


def udp_client(ip1, ip2, port):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("0.0.0.0", 0))
    lport = s.getsockname()[1]
    nid = [0]

    def ask(dst, frm):
        """Send a request to dst asking for a reply from `frm`; return (reply, reply_src) or None."""
        for _ in range(TRIES):
            nid[0] += 1
            rid = nid[0]
            s.sendto(jdump({"id": rid, "from": frm}), dst)
            end = time.monotonic() + TIMEOUT
            while (left := end - time.monotonic()) > 0:
                s.settimeout(left)
                try:
                    data, src = s.recvfrom(2048)
                except socket.timeout:
                    break
                try:
                    rep = json.loads(data)
                except ValueError:
                    continue
                if rep.get("id") == rid:
                    return rep, f"{src[0]}:{src[1]}"
        return None

    # Test I: liveness and the first mapping toward (ip1, P).
    r1 = ask((ip1, port), "same")
    if r1 is None:
        print(json.dumps({"proto": "udp", "error": "no reply from reflector", "local_port": lport}))
        return
    # Filtering (before ip2 or P+1 is contacted): change-both, then change-port.
    eif = ask((ip1, port), "both")
    adf = ask((ip1, port), "port") if eif is None else None
    filtering = "EIF" if eif else ("ADF" if adf else "APDF")
    # Mapping.
    r2 = ask((ip2, port), "same")
    r3 = ask((ip2, port + 1), "same")
    m = [r[0]["mapped"] if r else None for r in (r1, r2, r3)]
    mapping = classify(*m)
    print(json.dumps({
        "proto": "udp", "local_port": lport, "mapped": m, "mapping": mapping, "filtering": filtering,
        "port_preserved": m[0] is not None and m[0].endswith(f":{lport}"),
        "filter_replies": {"both": eif[1] if eif else None, "port": adf[1] if adf else None},
    }))


def tcp_client(ip1, ip2, port):
    socks, mapped, err = [], [], None
    lport = 0
    for dst in ((ip1, port), (ip2, port), (ip2, port + 1)):
        t = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        t.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        t.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
        t.settimeout(2.0)
        try:
            t.bind(("0.0.0.0", lport))
            lport = t.getsockname()[1]
            t.connect(dst)
            buf = b""
            while not buf.endswith(b"\n"):
                chunk = t.recv(256)
                if not chunk:
                    break
                buf += chunk
            mapped.append(buf.decode().strip() or None)
        except OSError as e:
            err = f"{dst}: {e}"
            mapped.append(None)
        socks.append(t)  # keep all three open so the mappings coexist
    for t in socks:
        t.close()
    print(json.dumps({"proto": "tcp", "local_port": lport, "mapped": mapped,
                      "mapping": classify(*mapped), "error": err,
                      "port_preserved": mapped[0] is not None and mapped[0].endswith(f":{lport}")}))


def punch(ip1, port, pair, name, seconds):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("0.0.0.0", 0))
    refl = (ip1, port)
    t0 = time.monotonic()
    peer, mapped = None, None
    while peer is None and time.monotonic() - t0 < 10:
        s.sendto(jdump({"op": "reg", "pair": pair, "name": name}), refl)
        s.settimeout(0.2)
        try:
            data, src = s.recvfrom(2048)
            if src == refl:
                rep = json.loads(data)
                mapped, peer = rep.get("mapped"), rep.get("peer")
        except (socket.timeout, ValueError):
            pass
        if peer is None:
            time.sleep(0.05)
    if peer is None:
        print(json.dumps({"name": name, "result": "fail", "error": "peer never registered"}))
        return
    pip, pp = peer.rsplit(":", 1)
    targets = {(pip, int(pp))}
    heard_from = set()  # peer addresses we have received from
    peer_heard_us = False
    t1 = time.monotonic()
    success_at = None
    sent = 0
    while True:
        now = time.monotonic()
        if success_at is not None and now - success_at > 1.0:  # linger so the peer also succeeds
            break
        if success_at is None and now - t1 > seconds:
            break
        for t in list(targets):
            s.sendto(jdump({"punch": pair, "from": name, "heard": bool(heard_from)}), t)
            sent += 1
        end = now + 0.05
        while (left := end - time.monotonic()) > 0:
            s.settimeout(left)
            try:
                data, src = s.recvfrom(2048)
            except socket.timeout:
                break
            except OSError:
                continue  # e.g. ICMP-induced errors; keep punching
            try:
                msg = json.loads(data)
            except ValueError:
                continue
            if msg.get("punch") != pair or msg.get("from") == name:
                continue
            heard_from.add(f"{src[0]}:{src[1]}")
            targets.add(src)
            if msg.get("heard"):
                peer_heard_us = True
            if peer_heard_us and success_at is None:
                success_at = time.monotonic()
    print(json.dumps({
        "name": name, "result": "ok" if success_at is not None else "fail",
        "elapsed_ms": round(1000 * (success_at - t1), 1) if success_at is not None else None,
        "mapped": mapped, "peer_registered": peer, "heard_from": sorted(heard_from),
        "targets": sorted(f"{a}:{b}" for a, b in targets), "sent": sent,
    }))


def main(a):
    if len(a) == 5 and a[0] == "reflect":
        reflect(a[1], a[2], int(a[3]), float(a[4]))
    elif len(a) == 4 and a[0] == "udp":
        udp_client(a[1], a[2], int(a[3]))
    elif len(a) == 4 and a[0] == "tcp":
        tcp_client(a[1], a[2], int(a[3]))
    elif len(a) == 6 and a[0] == "punch":
        punch(a[1], int(a[2]), a[3], a[4], float(a[5]))
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
