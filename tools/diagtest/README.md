# diagtest: ground truth for `rattcp --diagnose`

`rattcp --diagnose` claims things about a network path: "this is a policer at
50 Mbit/s with a 500 kB burst", "this is a queue served at a fixed rate". This
directory builds paths where the answer is known, because we configured it, and
checks the tool against them.

| File | What it is |
|---|---|
| `run.sh` | The test matrix. Builds a topology per run, applies one limiter, runs `rattcp --diagnose`, judges its `DIAG` line. |
| `lib.sh` | The topology and the case definitions (sourced by the others). |
| `verify.sh` | Shows that each limiter does what its case says, without using `--diagnose`. |
| `udpprobe.py` | A small independent UDP sender/receiver that `verify.sh` uses to measure burst, rate and delay. |
| `stub.sh` | A stand-in for rattcp that prints canned answers, to test `run.sh` itself. |

## Running it

Needs Linux, `ip`, `tc`, `ethtool`, and root through `sudo -n` (not for `--dry`).

```sh
./run.sh --list                 # the cases and what each must report
./run.sh                        # every case once, 4 at a time (about 5 minutes)
./run.sh -n 20 -j 8             # the acceptance matrix: 20 runs per case (about 40 minutes)
./run.sh -c policer -c 'shaper*' -n 5
./run.sh --dry                  # test the harness alone: no root, no namespaces, uses stub.sh
./verify.sh                     # re-check the limiters themselves (about 1 minute)
```

`run.sh` prints one line per run, then a table per case and the two acceptance
figures, and exits 0 only if nothing failed. Each run's full client output, the
server's output and tc's counters are in the output directory (`out/<time>/`),
with `results.tsv` as the machine-readable summary:

```
case  rep  status  verdict  confidence  rate_bps  burst_bytes  qdelay_us  flow  secs  reason  log
```

`status` is `PASS`, `FAIL` (a verdict outside the accepted set, or a number
outside its tolerance), `ERROR` (no `DIAG` line last, a malformed one, a
non-zero exit, a timeout, or the topology could not be built) or `SKIP`.

Timing: a run is the tool's own time (about 50 s) plus 5 to 10 s to build and
remove the namespaces. With 16 runnable cases, one pass takes about 5 minutes at
`-j 4` and under 2 minutes at `-j 16`; 20 passes take about 40 minutes at `-j 8`
and about 20 at `-j 16`. The unlimited and loopback cases each keep several
cores busy, so on a small machine keep `-j` low: a starved sender is itself a
limit, and the tool would be right to report it.

### What the tool must print

`run.sh` runs the client as

```
rattcp --diagnose --plain [--diagnose-max-rate RATE] [case options] 10.213.3.2
```

against `rattcp -S --plain`, and reads the last non-empty line of its output:

```
DIAG verdict=<slug> confidence=<high|moderate|consistent|inconclusive> rate_bps=<int> burst_bytes=<int> qdelay_us=<int> flow=<per-flow|aggregate|unknown>
```

Slugs: `policer shaper shallow rwnd-limited sndbuf-limited app-limited
host-limited locally-paced congestion random-loss variable no-limit inconclusive`.

**Which bytes `rate_bps` counts matters.** A limiter set to "50 Mbit/s" does not
deliver 50 Mbit/s of payload, and the difference is larger than the 3% tolerance
allows for:

| Limiter | What it counts per packet | 50 Mbit/s configured, 1200-byte datagrams |
|---|---|---|
| `police` on ingress | the IP packet | 50.00 Mbit/s of IP bytes, 48.86 of UDP payload |
| `tbf`, `netem rate` on egress | the IP packet + 14-byte Ethernet header | 49.44 Mbit/s of IP bytes, 48.31 of UDP payload |

By default `run.sh` expects `rate_bps` and `burst_bytes` in **IP bytes**
(payload + 28) and converts each case's configured rate accordingly. If the
tool reports payload bytes, run with `--layer payload`; if its probe datagrams
are not 1200 bytes of payload, give `--datagram LEN`. `--list` shows the
resulting expected numbers.

## The topology

```
client c0 ---- a0 [router A] a1 ---- b0 [router B] b1 ---- s0 server
10.213.1.2   .1.1          .2.1    .2.2          .3.1    10.213.3.2
```

Four network namespaces per run, named `rd<pid>x<slot>{c,a,b,s}`. The veth
interfaces are created inside the namespaces, so nothing appears in the host's
`ip link`, and the addresses and `ip_forward` settings are private to them.
Offloads (TSO, GSO, GRO) are off on every veth end, so tc sees packets of the
size a wire would carry.

- **Delay** is `netem delay` on `a0` egress, that is on the return path only.
  The round trip is 10 ms (40 for `rwnd`, 1 for `unlimited`) while the forward
  one-way delay starts near zero, so any forward delay the tool sees is queueing.
- **Shapers and loss** go on `a1` egress, the forward path.
- **Policers** go on `a0` ingress (or `b0` ingress when something must come
  before them).

Both ends share the host's clock, so one-way delays are exact here. A real pair
of hosts has unsynchronised clocks, and the tool can only use delay changes.

## The cases

"Verified" is what `verify.sh` measured on this build host (kernel 6.8.0,
iproute2 6.1.0, HZ 1000) on 2026-12-20, with rattcp 0.1.0's ordinary UDP and TCP
tests and with `udpprobe.py`. Rates are IP bytes unless marked.

| Case | Limiter (tc) | Accepted verdicts | Verified behaviour |
|---|---|---|---|
| `unlimited` | none; offloads on, 1 ms delay | any that does not blame the network: `no-limit host-limited app-limited rwnd-limited sndbuf-limited` | 100 Mbit/s UDP: no loss, 0.02 ms delay. TCP 20.7 Gbit/s on one stream, 78 on four. |
| `policer` | `police rate 50mbit burst 500k mtu 2k conform-exceed drop` on `a0` ingress | `policer`, rate 50.00 Mbit/s ±3%, burst 512000 B ±20% | Offered 100: first loss after 832 packets (81.7 ms); then 50.000 Mbit/s, every 100 ms bin within 0.2%; loss 49.2%; delay 0.02 ms. Burst measured 510.3 to 511.2 kB at 60, 75, 100 and 200 Mbit/s offered. Offered 40: no loss. TCP 48.7 Mbit/s payload with ~830 retransmits in 6 s and RTT flat at 10.2 ms. |
| `policer-smallburst` | same, `burst 16k` | `shallow` or `policer`, rate ±3% | First loss after 25 packets (2.4 ms); then 50.000 Mbit/s; burst measured 15.4 kB. One TCP stream collapses to 12 to 14 Mbit/s. |
| `policer-hugeburst` | `netem rate 100mbit limit 400` on `a1`, then `police rate 50mbit burst 400m` on `b0` ingress | `shaper` at 98.87 Mbit/s, or `no-limit`; never `policer` | The policer dropped nothing (tc counter 0) through UDP and TCP tests; the path behaved as a 100 Mbit/s link with a 40 ms queue. |
| `shaper` | `tbf rate 50mbit burst 64k latency 200ms` on `a1` | `shaper`, rate 49.44 Mbit/s ±3%, queue delay 210 ms ±25% | Offered 100: no loss for 426 ms while the queue fills; then 49.436 Mbit/s and 48.4% loss; one-way delay 210.4 ms median, 212.4 max. Offered 40: no loss, no delay. TCP 47.8 Mbit/s payload, RTT 187 ms, 46 retransmits. |
| `shaper-shallow` | `tbf rate 50mbit burst 16k limit 15k` on `a1` | `shallow` or `policer`, rate 49.44 ±3% | First loss after 48 packets (7 ms); 49.436 Mbit/s; delay 2.35 ms median, 4.2 max. |
| `shaper-fqcodel` | the `shaper` tbf with `fq_codel` as its child | `shaper`, rate 49.44 ±3% (delay not checked) | 49.436 Mbit/s. Under 100 Mbit/s of unresponsive UDP the delay climbs past 1 s (median 1.0 s, max 1.6 s) and 34% is lost. TCP sees RTT of only 12 to 17 ms. |
| `loss-random` | `netem loss 0.1%` on `a1` | `random-loss` | UDP loss 0.10 to 0.12%, no delay. One TCP stream 58 to 66 Mbit/s, four 219 to 264. |
| `loss-burst` | `netem loss gemodel 0.2% 30% 100% 0%` on `a1` | `random-loss` or `inconclusive` | UDP loss 0.55 to 0.76%. One TCP stream 34 Mbit/s. |
| `cross-traffic` | `netem rate 100mbit limit 400` on `a1`, plus a second rattcp pair sending 2 TCP streams the whole time | `congestion` | Idle RTT 52 to 56 ms (the queue is full). One more TCP stream gets 11.6 Mbit/s; a 100 Mbit/s UDP probe gets 98.7 with 1.45% loss, i.e. delivered rate follows offered rate. |
| `variable` | `tbf` on `a1` re-tuned every 200 ms through 20, 60, 35, 80, 25, 50 Mbit/s | `variable` | 100 ms bins range from 19.7 to 79.2 Mbit/s (median 47); delay up to 241 ms. |
| `shaper-then-policer` | `tbf rate 40mbit burst 64k latency 200ms` on `a1`, `police rate 50mbit burst 500k` on `b0` ingress | `shaper`, rate 39.55 ±3%, delay 213 ms ±25% | 39.549 Mbit/s, delay 212.9 ms; the policer dropped nothing. |
| `policer-aggregate` | the `policer` case | `policer`, `flow=aggregate` | Four TCP streams together: 47.8 to 48.8 Mbit/s payload. |
| `policer-perflow` | 256 `u32` filters on `a0` ingress, one per low byte of the source port, each with its own `police rate 50mbit burst 500k` | `policer`, `flow=per-flow` | One stream 48.6 Mbit/s payload; four streams together 191.9. A single UDP flow sees exactly the `policer` case. |
| `rwnd` | none; 40 ms delay; client runs with `-w 64k` | `rwnd-limited` or `sndbuf-limited` | TCP 15.4 Mbit/s with 4 retransmits; without `-w`, 2.5 Gbit/s. |
| `bbr-policer` | the `policer` case, client runs with `-C bbr` | `policer` | **Not verified: skipped.** `tcp_bbr` is not loaded on this host and the harness never loads a module for it. |
| `loopback` | one namespace, `lo` only | `host-limited` or `app-limited` | TCP 26.6 Gbit/s on one stream at 97% of a core; four streams 108 Gbit/s. |

## Corrections to the design's test plan

`docs/diagnosis-design.md` section 5.5 was written from memory. What changed
when it met a kernel:

- **The policer needs `protocol ip` and should state `mtu`.** `matchall`
  without a protocol also polices ARP. `act_police` drops every packet larger
  than its `mtu` (default 2040 bytes) whatever the bucket holds, so offloads
  must be off, or GRO hands it 64 KB packets and it drops them all.
- **`burst 500k` is 512000 bytes**, not 500000: tc's `k` is 1024.
- **The bucket starts full**, and the measured burst (510 to 511 kB) matches
  the configured one to 0.3%.
- **Rates are not payload rates**: see the table above. A policer set to
  50 Mbit/s delivers 48.86 Mbit/s of UDP payload at 1200 bytes, a tbf 48.31.
- **The shaper's queue is 210 ms, not 200**: tbf's `latency` is added to the
  time its `burst` takes to drain (64 KiB at 50 Mbit/s is 10.5 ms).
- **"Policer, huge burst" cannot be built as written.** On an unlimited veth,
  TCP runs at gigabits per second and empties a 200 MB bucket in a fraction of a
  second. The case here puts a 100 Mbit/s link in front of a 400 MiB bucket,
  which a diagnosis (roughly 195 MB above the policed rate) cannot empty. The
  honest verdict is then "a 100 Mbit/s queue" or "no limit", and never
  "policer".
- **"Shaper then policer" needs two routers.** On one device tc's egress filter
  hook runs before the qdisc, so a policer there would come first. Hence router B.
- **"Unlimited" is not unlimited.** With offloads off, veth forwarding drops
  packets at the host's per-CPU backlog (`netdev_max_backlog` 1000, a host-wide
  setting this harness does not touch) above about 2 Gbit/s: 91 retransmits in
  6 s. That is a real shallow-buffer bottleneck. With 10 ms of delay, the
  kernel's default 6 MB receive-buffer ceiling holds one stream near 3 Gbit/s at
  23% CPU: really receiver-limited. This case therefore leaves offloads on, uses
  1 ms of delay, and accepts any verdict that does not blame the network. Some
  retransmits remain (270 in 6 s at 20 Gbit/s).
- **Per-flow policing by port** is done on the source port, since all of a
  test's streams share the destination port. Two streams whose source ports
  have the same low byte share a bucket (about 2% of four-stream runs).
- **Cross traffic** uses a second rattcp pair on ports 5300/5301; `iperf3` is
  not installed here.
- **The loopback case** runs inside a namespace of its own, not on the host's
  `lo`, so it cannot collide with anything listening on the host.
- **BBR** is in no namespace's allowed list for unprivileged users, so that
  case runs the binary as root; every other case runs it as the invoking user.

## Caveats: what these cases do not prove

- **These limiters are ideal.** `act_police` refills its bucket continuously,
  to the nanosecond. Hardware policers often refill in ticks of a millisecond
  or more, and some apply the burst differently. Passing here shows the method
  is right, not that a given router's policer will be recognised.
- **Namespaces are quieter than networks.** No cross traffic unless a case adds
  it, no reordering, no route changes, a shared exact clock, sub-millisecond
  jitter. Thresholds tuned only here will be too tight for real links.
- **Rates here are 40 to 100 Mbit/s.** Nothing tests a policer at 1 Gbit/s or
  above, where the sender's own pacing and the receiver's timestamps get coarse.
- **`shaper-fqcodel` is harsher on the queue than real traffic would be.** An
  unresponsive UDP flood defeats CoDel for seconds; TCP through the same queue
  sees 12 ms.
- **Ambiguous cases accept more than one verdict on purpose**:
  `policer-smallburst` and `shaper-shallow` are the pair the design says cannot
  be told apart, `loss-burst` has no slug of its own, and `rwnd` sets both
  socket buffers, where the kernel reports the send buffer in preference when
  both limits apply.
- **A number off by more than its tolerance at `high` confidence counts as a
  high-confidence wrong answer** in the summary, the same as a wrong verdict.
- **Only client to server.** The reverse direction is not tested.

## Safety on a shared host

- Only namespaces whose names this run recorded (in `<out>/.ns/`) before
  creating them are ever deleted, and processes are found by namespace
  (`ip netns pids`), never by name.
- No qdisc, address, sysctl or module setting outside those namespaces is
  changed, with one exception: the first use of a policer makes the kernel load
  `sch_ingress`, `act_police` and `cls_matchall`, which stay loaded. `tcp_bbr`
  is never loaded.
- Everything is removed on exit, Ctrl-C included. `--keep` leaves a failed
  run's four namespaces up and prints their names; remove them with
  `sudo ip netns delete <name>` when done.
- The binary under test runs as the invoking user inside the namespaces, not as
  root (except the BBR case).
