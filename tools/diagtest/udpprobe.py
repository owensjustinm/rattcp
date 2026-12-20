#!/usr/bin/env python3
"""Independent UDP probe used by verify.sh to measure a limiter's ground truth
without rattcp: burst size, sustained rate and queueing delay.

  udpprobe.py recv PORT SECONDS
  udpprobe.py send HOST PORT RATE_BPS SECONDS [PAYLOAD_BYTES]

RATE_BPS counts IP bytes (payload + 28).  Each datagram carries a sequence
number and its send time; both ends run on one host, so they share a clock and
the one-way delay is exact.  The receiver prints one summary line.
"""
import socket, struct, sys, time

def recv(port, secs):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8 << 20)
    s.bind(("0.0.0.0", port)); s.settimeout(0.2)
    rows = []; end = time.monotonic() + secs
    while time.monotonic() < end:
        try: d = s.recv(65535)
        except socket.timeout:
            if rows and time.monotonic() - rows[-1][1] > 1.0: break
            continue
        now = time.monotonic()
        seq, sent = struct.unpack("!Qd", d[:16])
        rows.append((seq, now, now - sent, len(d) + 28))
    if not rows: print("PROBE received=0"); return
    n = len(rows); top = max(r[0] for r in rows); lost = top + 1 - n
    first_gap = None; expect = 0; before = 0
    for seq, now, dly, ln in rows:
        if seq != expect: first_gap = (expect, now); break
        before += ln; expect += 1
    out = {"received": n, "lost": lost, "loss_pct": "%.2f" % (100.0 * lost / (top + 1))}
    dl = sorted(r[2] for r in rows)
    out["delay_ms_min"] = "%.2f" % (dl[0] * 1e3); out["delay_ms_med"] = "%.2f" % (dl[n // 2] * 1e3)
    out["delay_ms_max"] = "%.2f" % (dl[-1] * 1e3)
    span = rows[-1][1] - rows[0][1]
    if span > 0: out["rate_ip_bps"] = int(sum(r[3] for r in rows[1:]) * 8 / span)
    if first_gap:
        t0 = rows[0][1]; tg = first_gap[1]
        after = [r for r in rows if r[1] >= tg]
        out["first_loss_seq"] = first_gap[0]
        out["first_loss_ms"] = "%.1f" % ((tg - t0) * 1e3)
        if len(after) > 2 and after[-1][1] > after[0][1]:
            r_after = sum(r[3] for r in after[1:]) * 8 / (after[-1][1] - after[0][1])
            out["rate_after_loss_ip_bps"] = int(r_after)
            # bucket estimate: IP bytes delivered before the first loss, minus
            # what the sustained rate alone would have let through in that time
            out["burst_est_bytes"] = int(before - r_after * (tg - t0) / 8)
        bins = {}
        for seq, now, dly, ln in after: bins[int((now - tg) / 0.1)] = bins.get(int((now - tg) / 0.1), 0) + ln
        v = sorted(b * 80 for k, b in bins.items() if k < max(bins))
        if v: out["bin100ms_ip_bps_min_med_max"] = "%d/%d/%d" % (v[0], v[len(v) // 2], v[-1])
    print("PROBE " + " ".join("%s=%s" % kv for kv in out.items()))

def send(host, port, rate, secs, size=1200):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4 << 20)
    gap = (size + 28) * 8.0 / rate; pad = b"\0" * (size - 16)
    t0 = time.monotonic(); seq = 0
    while True:
        due = t0 + seq * gap
        now = time.monotonic()
        if now - t0 >= secs: break
        if now < due:
            if due - now > 0.0005: time.sleep(due - now - 0.0003)
            while time.monotonic() < due: pass
        s.sendto(struct.pack("!Qd", seq, time.monotonic()) + pad, (host, port)); seq += 1

if __name__ == "__main__":
    a = sys.argv
    if len(a) >= 4 and a[1] == "recv": recv(int(a[2]), float(a[3]))
    elif len(a) >= 6 and a[1] == "send": send(a[2], int(a[3]), float(a[4]), float(a[5]), *(int(x) for x in a[6:7]))
    else: sys.exit(__doc__)
