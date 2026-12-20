# rattcp

rattcp is a nuttcp-style TCP/UDP network throughput tester with a live terminal
dashboard. It is written in [Rattle](https://github.com/anthropics/rattle), a
Rust-like language, using Rattle's Rust dialect (`.rs` files) and only its
standard library.

One side runs as a server (`rattcp -S`). The other side, the client, connects to
it, agrees on the test over a small text control channel, runs one or more data
streams in either direction, then shows both sides' results.

## Status

Built and tested with the Rattle compiler bootstrapped from
[anthropics/rattle](https://github.com/anthropics/rattle) commit `3237c14`
(`build/rattle` SHA-256 `f33002fbf311d44a0c1d4df229dbcbed5bdb06e401a992fb12f615fdc35747e0`).
The source compiled unchanged.

Checked on loopback with the Rattle-built binary: TCP and UDP in both directions,
parallel streams, IPv6, the window, MSS, congestion and rate options (confirmed with
`ss -tin`), the live dashboard, Ctrl-C (exit 130), malformed requests and bad
arguments, and ordinary tests between this build and the previous one in both
roles.

`--diagnose` is new. It has been checked three ways, all on one machine: the
arithmetic on synthetic traffic (`--selftest-diag`, 19 checks); on loopback
(verdict: host limited); and across `tc` limiters in network namespaces with
`tools/diagtest` (48 of 48 runs across 16 cases gave an accepted verdict on the last full pass, after two rules were added for cases that failed earlier passes). The BBR case and IPv6 diagnosis are untested.

**One real-network check (2026-12-20).** rattcp runs in the ThousandEyes
containers of five Cisco C8000V routers in a lab (deployed with a separate,
private kit), and ordinary tests pass between all of them. Those routers report
`The current throughput level is 20000 kb/s`: the platform shapes traffic to
20 Mbit/s. Two `--diagnose` runs between different router pairs, made before
that setting was looked up, both answered *rate-limited queue (shaper-like, or a
slower link), high confidence*, at 18.16 and 18.17 Mbit/s of IP packets with
about 223 ms of queue (roughly 495 kB). The difference from 20 Mbit/s is
plausibly the encapsulation the routers add on that path, which the shaper counts
and the endpoints cannot see; that explanation is an inference, not something
measured. With the platform level then raised to 250 Mbit/s, the same run
answered *inconclusive*: delivered rate hovered around 180 Mbit/s, varied 11%
between windows, and loss did not match a limiter that drops exactly the excess,
so the tool declined to name a cause. One known shaper is one data point: the thresholds were tuned on the
namespace test bed, and **no real policer, wireless link or WAN has been
tested**, so treat other verdicts as unvalidated until compared with a known
configuration.

The build uses `--unproved`: no proofs are checked, so none of Rattle's guarantees
apply. `tools/rustcheck` builds the same source with plain `rustc` against a small
system-call shim, as a second check that needs no Rattle toolchain.

## Features

- TCP and UDP tests, client-to-server (`-t`, default) or reversed (`-r`)
- Parallel streams (`-N`), each with its own connection or socket
- Socket buffer (window) size (`-w`), buffer/datagram length (`-l`)
- Per-stream rate limiting (`-R`), for TCP and UDP
- UDP loss, out-of-order and jitter accounting from a sequence-numbered header
- TCP retransmits, congestion window and RTT from `TCP_INFO`
- TCP_NODELAY (`-D`), IP TOS (`-c`), TCP MSS (`-M`), congestion control (`-C`)
- Live dashboard with per-stream rows and a rate history, or plain
  line-per-interval output when stdout is not a terminal (or with `--plain`)
- Local and remote CPU use
- `--diagnose`: about a minute of probes that say *why* throughput is what it is
  (see [Diagnosing a path](#diagnosing-a-path))
- nuttcp-flavoured options: `-w 4m` and `-w4m` both work, plus long forms

## Quick start

On the server host:

```sh
rattcp -S            # serve forever on control port 5100, data port 5101
rattcp -S -1         # serve one test, then exit
```

On the client host:

```sh
rattcp server.example                 # 10 s TCP test, client sends
rattcp -w 4m server.example           # 4 MiB socket buffers
rattcp -N 4 -T 30 server.example      # 4 parallel streams for 30 s
rattcp -r server.example              # reverse: server sends, client receives
rattcp -u -R 100m server.example      # UDP at 100 Mbit/s per stream
rattcp -u -l 8000 -R 1g -N 2 server   # UDP, 8000-byte datagrams, 2 x 1 Gbit/s
rattcp --plain server.example | tee run.log
rattcp --diagnose server.example      # what is limiting throughput?
```

## Sample output

Plain output (`--plain`, or when stdout is not a terminal), 4 streams reversed with a 1 MiB window on loopback:

```
$ rattcp -T 2 -r -N4 -w 1m 127.0.0.1
rattcp 0.1.0: TCP RX from 127.0.0.1:5241: buflen 64.00 KB, window 1.00 MB (sndbuf 2.00 MB, rcvbuf 2.00 MB), 4 streams, mss 32768
11134.4375 MB /   1.00 sec = 93323.9460 Mbps     0 retrans
11016.3125 MB /   1.00 sec = 92540.8993 Mbps     0 retrans
22150.7500 MB /   2.00 sec = 92932.8611 Mbps 391 %TX 282 %RX 0 retrans 0.02 msRTT
```

UDP at 200 Mbit/s:

```
$ rattcp -T 2 -u -R 200m 127.0.0.1
rattcp 0.1.0: UDP TX to 127.0.0.1:5241: buflen 1.17 KB, window default (sndbuf 208.00 KB, rcvbuf 208.00 KB), 1 stream, rate limit 200.00 Mbps
   23.8667 MB /   1.00 sec =  199.9910 Mbps     0 /  20855 ~drop/pkt  0.00 ~%loss
   23.8129 MB /   1.00 sec =  199.7310 Mbps     0 /  20808 ~drop/pkt  0.00 ~%loss
   47.6795 MB /   2.00 sec =  200.0057 Mbps 21 %TX 14 %RX 0 / 41663 drop/pkt 0.00 %loss 0.074 msJitter
```

The live dashboard (`rattcp -T 3 -N 2 -w 1m 127.0.0.1` in a 90x24 terminal, final frame):

```
╭─ rattcp 0.1.0 ─ TCP TX → 127.0.0.1:5241 ────────────────────────────────────── ● done ─╮
│ buf 64.00 KB  win 1.00 MB → snd 2.00 MB rcv 2.00 MB  mss 65483  rate unlimited  stream │
│ ▕███████████████████████████████████████████████████████▏ 100%  3.0s / 3.0s  0.0s left │
├─ throughput ───────────────────────────────────────────────────────────────────────────┤
│  █ █ █▀▀   █▀█ █▀█  Gbps                                            avg    46.90 Gbps  │
│  ▀▀█ █▀█   ▀▀█ █ █                                                  peak   51.01 Gbps  │
│    ▀ ▀▀▀ ▀ ▀▀▀ ▀▀▀                                                  low    44.71 Gbps  │
│   51.0G ┤                                                              ▁▃▁ ▁  ▂▃▂ ▅██  │
│         │                                                              ██████████████  │
│         │                                                              ██████████████  │
│         │                                                              ██████████████  │
│   25.5G ┤                                                              ██████████████  │
│         │                                                              ██████████████  │
│         │                                                              ██████████████  │
│       0 ┤                                                              ██████████████  │
├─ streams ──────────────────────────────────────────────────────────────────────────────┤
│   #         rate share                                 bytes retrans   cwnd       rtt  │
│   0   24.39 Gbps ██████████████░░░░░░░░░░░░░  52%    8.52 GB       0     33     24 us  │
│   1   22.51 Gbps █████████████░░░░░░░░░░░░░░  48%    7.86 GB       0     33     29 us  │
├────────────────────────────────────────────────────────────────────────────────────────┤
│ total 16.37 GB   retrans 0   rtt 26 us   cwnd 66   cpu 196%                            │
│ remote RX   16.37 GB   46.93 Gbps   cpu 141%   retrans 0                               │
╰────────────────────────────────────────────────────────────────────────────────────────╯
```

## Diagnosing a path

`rattcp --diagnose HOST` runs five short probes towards a rattcp server and then
says what is holding throughput down, how sure it is, and what it could not tell.

```
$ rattcp --diagnose 10.213.3.2        # through a 50 Mbit/s policer, burst 500k, 10 ms away
rattcp diagnose: client -> 10.213.3.2 (plain output; no dashboard in this mode)
  It will send UDP faster than the path carries, on purpose. Use it only on networks you may test.
[1/5] baseline: UDP trickle for 2 s
      loss 0.00%, delay spread 11 us
[2/5] TCP: one stream for 10 s, TCP_INFO every 20 ms
      48.49 Mbps (477 samples), 2.98% retransmitted, RTT 10.1 ms, CPU 0% here / 2% there
[3/5] UDP steps: 3 s pause, then 6 x 2.5 s from 25.12 Mbps to 100.47 Mbps
      offered   25.12 Mbps  delivered   25.12 Mbps  loss   0.0%  delay +392 us
      offered   40.19 Mbps  delivered   40.19 Mbps  loss   0.0%  delay +245 us
      offered   47.72 Mbps  delivered   47.72 Mbps  loss   0.0%  delay +206 us
      offered   62.80 Mbps  delivered   51.59 Mbps  loss  17.8%  delay +158 us
      offered   75.35 Mbps  delivered   50.00 Mbps  loss  33.6%  delay +138 us
      offered  100.47 Mbps  delivered   50.00 Mbps  loss  50.2%  delay +190 us
[4/5] burst trains: 3 s at 100.00 Mbps after 2 s and after 8 s of silence
      above the ceiling before the first loss: 499.01 KB and 498.28 KB
[5/5] parallel TCP: 4 streams for 5 s
      48.06 Mbps in total

Diagnosis (client -> server, 1 stream, cubic, 58.2 s)
  Limit attribution: network/congestion-control 100%, receiver window 0%, send buffer 0%, application 0%
  Verdict: RATE POLICER-LIKE LIMIT  (high confidence)
    TCP: 48.49 Mbps over 10.7 s, 2.98% of segments retransmitted, RTT 10.1 ms vs minimum 10.0 ms.
    UDP probe, by step (all rates are IP-layer: whole IP packets, as a policer or shaper is configured):
      offered   25.12 Mbps  delivered   25.12 Mbps  loss   0.0%  delay +392 us
      offered   40.19 Mbps  delivered   40.19 Mbps  loss   0.0%  delay +245 us
      offered   47.72 Mbps  delivered   47.72 Mbps  loss   0.0%  delay +206 us
      offered   62.80 Mbps  delivered   51.59 Mbps  loss  17.8%  delay +158 us  limited
      offered   75.35 Mbps  delivered   50.00 Mbps  loss  33.6%  delay +138 us  limited
      offered  100.47 Mbps  delivered   50.00 Mbps  loss  50.2%  delay +190 us  limited
    Delivered rate while limited: 50.00 Mbps (95% interval 49.99 Mbps to 50.01 Mbps), varying 0.1% between 100 ms windows.
    Delivered against offered load: slope 0.00 (interval -0.00 to 0.00); a dedicated limit gives 0, a shared link more.
    One-way delay rose 0 us under overload (baseline spread 39 us).
    4 TCP streams together: 49.78 Mbps (1.0x the single-flow limit).
    Loss against 1 - rate/offered: within 0.0 points at every limited step (limit 2); arrivals within 1.2 datagrams of a straight line.
    Loss pattern at the highest rate: variance/mean 0.01 per 100 datagrams (independent random loss would give about 0.50; a rate limiter far less).
    Enforced rate 50.00 Mbps (95% interval 49.99 Mbps to 50.01 Mbps).
    Burst allowance about 499.01 KB (trains after 2 s and 8 s of silence agree, so the bucket was full).
    The TCP trace agrees: delivery in a straight line between losses, with no queue building first.
    This is a token-bucket policer, or a mechanism indistinguishable from one.
  Not determined: where on the path the limit is, or whether it is intentional.
  Scope: measured on one UDP flow and one TCP flow from this client to this server; other traffic classes, ports and the reverse direction may differ.
DIAG verdict=policer confidence=high rate_bps=49999798 burst_bytes=510989 qdelay_us=0 flow=aggregate
```

The last line is for scripts and always has this shape:

```
DIAG verdict=<slug> confidence=<high|moderate|consistent|inconclusive> rate_bps=<n> burst_bytes=<n> qdelay_us=<n> flow=<per-flow|aggregate|unknown>
```

Exit status is 0 when a diagnosis was made, 1 when it failed (no `DIAG` line), 130
on Ctrl-C. Rates and bursts in the report and on the `DIAG` line are **IP-layer**:
they count whole IP packets, which is how a policer or shaper is configured. The
ordinary test output above counts payload only, so it reads a few percent lower.

It tests the client-to-server direction only. For the other direction, swap the
roles. The UDP probes go faster than the path carries, on purpose, for a few
seconds each: use it only on networks you are allowed to test, cap it with
`--diagnose-max-rate`, and start a server with `--no-diagnose` to refuse them.
It prints plain lines; there is no dashboard in this mode.

### How it works, in plain terms

Each idea below is one small sum. The function that does it is named so you can
read it; [docs/diagnosis-design.md](docs/diagnosis-design.md) has the derivations
and sources.

**1. Ask the kernel where the time went.** While a TCP connection sends, Linux
keeps three stopwatches: time it was trying to send at all, time it was stuck
because the *receiver's window* was full, and time it was stuck because its own
*send buffer* was full. rattcp reads them every 20 ms during a 10 s TCP run
(`sys.rs: tcp_sample`, `worker.rs: tcp_send`) and turns them into shares
(`diag.rs: tcp_facts`):

- not trying = the application had nothing to send
- stuck on the receiver's window = the far end's buffer is too small
- stuck on the send buffer = this end's buffer is too small
- everything else = the network, or TCP's own caution about it

Example: in a 10 s test the kernel reports 10 s trying, 9 s of it stuck on the
receiver's window. That is 90% receiver window, 10% network, 0% application: the
window is the limit, and no amount of network tuning will help.

If one of the first three has half the time or more, that is the verdict and the
remaining probes are skipped (`diag.rs: first_cut`). The same goes for a host
using 85% or more of a CPU core, and for a path with no distance at all
(loopback): the machines are the limit, not the network.

**2. Check the window against the distance.** A window is how much data may be
"in flight" at once, and nothing more can be sent until some of it is
acknowledged, one round trip later. So the most a window can carry is
*window ÷ round-trip time*.

Example: a 256 kB window at 40 ms can carry at most 256,000 × 8 ÷ 0.040 =
51 Mbit/s, however fast the link is. If you measured 49, the window explains it,
and the report says so with the numbers (`diag.rs: first_cut`). Turned round: to
fill 1 Gbit/s at 40 ms you need 1,000,000,000 × 0.040 ÷ 8 = 5 MB of window, so
`-w 8m` is the fix, not a faster link.

**3. Check loss against what loss allows.** TCP slows down each time it loses a
packet. There are well-known formulas for how fast it can go at a given loss
rate. The simplest (Mathis): *rate ≈ (packet size ÷ round-trip time) × 1.22 ÷
√(loss)*. Linux's default, CUBIC, has its own; rattcp takes the larger of the two
(`diag.rs: mathis_bps`, `cubic_bps`, `model_bps`).

Example: 1448-byte packets, 20 ms, one loss in every 10,000 packets:
(1448 × 8 ÷ 0.020) × 1.22 ÷ √0.0001 = 71 Mbit/s. If you measured about that, loss
alone explains the rate. If you measured far less, something else is going on.

What counts as "a loss" here is a loss *event*: several packets dropped in the
same round trip count once, because TCP only slows down once for them. With fewer
than 10 events the formulas say nothing reliable, and rattcp says that instead of
quoting one. These formulas are a consistency check, never proof.

**4. Push harder and watch what comes out.** This is the main test. After the TCP
run, rattcp sends UDP at six set rates, from half the TCP rate up to twice it,
2.5 s each, without a gap (`diag.rs: plan_steps`, `worker.rs: udp_send_steps`).
The server records what arrives in 10 ms slices: how much, how much is missing,
and how late (`diag.rs: Collector`). Then (`diag.rs: probe_facts`, `decide`):

- **Everything arrives, even at twice the TCP rate.** Then nothing in the network
  caps the rate there. TCP was held back by something else: its own slow ramp-up,
  or a few losses.
- **The same amount arrives no matter how much is sent.** That is a fixed
  ceiling. A line fitted through "bytes arrived so far" against time gives the
  rate; how straight the line is, and whether the rate stays flat across the three
  over-the-limit steps, give the confidence.
- **More arrives when more is sent, but never all of it.** That is a link shared
  with other traffic: pushing harder wins a bigger share. Verdict: congestion.
- **The same percentage is lost at every rate.** That is loss that does not care
  about load (a bad link), not a rate limit.
- **What arrives jumps around.** A link whose speed changes (wireless).

**5. Policer or shaper? Dropped or delayed?** Two devices enforce a rate, and
they treat the excess differently:

- A **policer** throws the excess away at once. Offer 100 Mbit/s to a 50 Mbit/s
  policer: 50 arrives, half is dropped, and what arrives is not late at all.
  The loss is predictable: 1 − limit ÷ offered = 1 − 50 ÷ 100 = 50%. rattcp checks
  the measured loss against that sum at each step and wants them within 2 points.
- A **shaper** puts the excess in a queue and lets it out at the limit. Offer 100
  to a 50 Mbit/s shaper: 50 arrives, and every packet waits longer than the one
  before, until the queue is full; only then does it drop. So the tell-tale is
  delay climbing under overload. A queue that adds 200 ms at 50 Mbit/s holds
  50,000,000 × 0.2 ÷ 8 = 1.25 MB.

rattcp compares each packet's travel time with the fastest one it saw. If the
typical delay under overload is more than 5 ms above the delay at low rates (and
more than three times the ordinary wobble), it calls that queueing.

**6. Measure the burst.** A policer works like a bucket of tokens: tokens drip in
at the allowed rate, each byte sent spends one, and the bucket has a fixed size.
After a quiet spell the bucket is full, so a burst of that size gets through at
any speed before the clamp comes down (`diag.rs: bucket_step` is this rule in
four lines). rattcp stays silent for 2 s, sends at twice the limit, and counts
the bytes that arrive before the first loss; subtracting what the steady rate
would have carried in that time leaves the bucket size (`diag.rs: plan_trains`,
`burst_facts`).

Example: limit 50 Mbit/s, sending at 100. The first loss comes after 80 ms and
1,000 kB. The steady rate accounts for 50,000,000 × 0.08 ÷ 8 = 500 kB of that, so
the bucket held the other 500 kB.

It then repeats after 8 s of silence. If both give the same answer the bucket was
full both times and the figure is its size; if the second is larger, the bucket
was still filling and the figure is only "at least".

A ceiling that drops its excess but lets *no* burst through looks exactly like a
plain slow link with almost no buffer. rattcp does not pretend to tell those
apart: the verdict is "shallow-buffer bottleneck or small-burst policer".

**7. One flow or all of them?** Last, four TCP streams run together. If together
they get about what one got, the limit is shared by everything (`flow=aggregate`);
if they get about four times as much, each flow has its own (`flow=per-flow`).

### The verdicts

| `verdict=` | Headline | What it means | What it cannot tell you |
|---|---|---|---|
| `rwnd-limited` | Receiver window limited | The far end's socket buffer was full most of the time. Try a larger `-w`. | What the network could carry beyond that. |
| `sndbuf-limited` | Send buffer limited | This end's socket buffer was the limit. Try a larger `-w`. | Same. |
| `app-limited` | Application / host limited | The sender did not offer data fast enough. | Same. |
| `host-limited` | Application / host limited | A CPU was flat out, or the path has no distance (loopback). | Same. |
| `locally-paced` | Locally paced | This host's own pacing or queueing discipline caps the socket. | Same. |
| `policer` | Rate policer-like limit | A fixed ceiling that drops the excess without delay, after a burst. Gives rate and burst. | Where it is, who set it, whether it is on purpose. A slow link with a small buffer and a real burst allowance would look the same. |
| `shaper` | Rate-limited queue (shaper-like, or a slower link) | A fixed ceiling that queues the excess. Gives rate and queueing delay. | Whether it is a configured shaper or simply a slower link with a buffer: from the two ends these are the same thing. |
| `shallow` | Shallow-buffer bottleneck or small-burst policer | A fixed ceiling that drops the excess, with no burst worth the name. | Which of the two it is. |
| `congestion` | Congestion (shared bottleneck) | Pushing harder got more through: the link is shared. | The link's size, or how much other traffic there is. |
| `random-loss` | Loss-limited, consistent with random loss | No ceiling; loss at a level that would hold TCP to about what was measured. | What causes the loss. Never better than "consistent with". |
| `variable` | Variable-rate link | The ceiling moves on sub-second scales. | Why. |
| `no-limit` | No network limit found | UDP at twice the TCP rate arrived. Says up to what rate that was tested. | Whether a limit exists above that, or a policer whose burst allowance the test was too short to use up (the report gives that size). |
| `inconclusive` | Inconclusive | The evidence disagrees with itself; the report says how. | |

Confidence: **high** means every test that applies agreed, including TCP and UDP
seeing the same rate; **moderate** means one was missing or borderline;
**consistent** means the evidence fits but does not exclude other causes;
**inconclusive** means no claim.

Things no test from the two ends can show, and rattcp does not claim: where on
the path a limit is; whether it is intentional; any limit looser than the
tightest one; a policer that re-marks packets but does not drop them; and whether
the UDP result applies to other traffic classes. The "Not determined" and "Scope"
lines of every report say which of these apply.

### How it was checked

- `rattcp --selftest-diag` runs the arithmetic on made-up traffic from small
  models of a path (a token bucket, a fixed-rate queue, random loss, a shared
  link, nothing at all) and on sums with known answers (`src/selftest.rs`).
  19 checks; all pass in the Rattle build and the rustc build.
- `tools/diagtest/run.sh` builds a client - router - router - server path out of
  Linux network namespaces, puts one known limiter on it with `tc`, runs
  `--diagnose` across it and compares the `DIAG` line with what was configured.
  On the last full run (17 cases, 3 runs each) all 48 runs that could run gave
  an accepted verdict, none wrong at high confidence. The policer and shaper
  cases came out within 0.1% of the configured rate, the burst within 1% and the
  queue delay within 1%. Two rules were added to get there (cross traffic and
  bursty loss failed before them; see the design document's calibration notes),
  so that run is a fit to this test bed, not an independent test. The BBR case
  was skipped (the module is not loaded on the build host). See
  `tools/diagtest/README.md`.

The thresholds (5 ms, 2 points, 12% and so on) are in one block at the top of
`src/diag.rs` and in the design document's calibration notes. They were tuned on
that namespace test bed and on nothing else: no real policer, shaper, radio link
or WAN has been diagnosed with this yet.

## Options

| Short | Long | Value | Default | Meaning |
|---|---|---|---|---|
| `-S` | `--server` | | | Run as a server. Test parameters come from each client. |
| `-1` | `--once` | | | Server: exit after one test. |
| | `HOST` | name or address | required | The server to test against (client only; not allowed with `-S`). |
| `-t` | `--transmit` | | yes | Client sends, server receives. |
| `-r` | `--receive` | | | Reverse: server sends, client receives. |
| `-u` | `--udp` | | | Use UDP instead of TCP. |
| `-w` | `--window` | SIZE | system default | SO_SNDBUF and SO_RCVBUF, at most `1g`. |
| `-l` | `--buflen` | SIZE | 65536 TCP, 1200 UDP | Bytes per write, or per datagram. UDP 20..=65507, TCP 1..=16 MiB; `-l` × `-N` at most 256 MiB. |
| `-T` | `--time` | SECS | 10 | Test duration, 0.1..=86400. |
| `-i` | `--interval` | SECS | 1 | Report interval, at least 0.1. Sampling ticks (at most 0.2 s) divide it evenly. |
| `-N` | `--streams` | N | 1 | Parallel streams, 1..=64. |
| `-R` | `--rate` | RATE | unlimited TCP, `1m` UDP | Per-stream rate limit in bits/s. `0` is unlimited. |
| `-p` | `--port` | PORT | 5101 | Data port. The server's own data port is the one used. |
| `-P` | `--ctl-port` | PORT | 5100 | Control port. Must differ from the data port. |
| `-D` | `--nodelay` | | off | TCP_NODELAY (TCP only). |
| `-c` | `--tos` | TOS | unchanged | IP type-of-service byte, decimal or `0x` hex, 0..=255. |
| `-M` | `--mss` | MSS | unchanged | TCP maximum segment size, 88..=65495 (TCP only). |
| `-C` | `--congestion` | NAME | unchanged | TCP congestion control, e.g. `cubic`, `bbr` (TCP only; ASCII letters, digits, `_`, `-`; up to 15 chars). |
| | `--diagnose` | | | Client: diagnose what limits throughput to HOST. Client to server only; not with `-r`, `-u` or `-R`. `-w`, `-l`, `-M`, `-c`, `-C` apply to its TCP probes; `-N` sets the stream count of its last phase (default 4). Plain output only. The server must stay up between probes (no `-1`). |
| | `--diagnose-max-rate` | RATE | `1g` | The most any UDP probe of a diagnosis may offer (at least `100k`). |
| | `--no-diagnose` | | | Server: refuse diagnose probes. |
| | `--tui` | | | Force the live dashboard. |
| | `--plain` | | | Force plain output. Default: dashboard if stdout is a terminal. |
| `-h` | `--help` | | | Show help. |
| `-V` | `--version` | | | Show the version. |

SIZE takes `k`, `m` or `g` (powers of 1024): `64k`, `4m`. RATE takes `k`, `m` or
`g` (powers of 1000, bits per second): `100m`, `2.5g`. Short options take their
value attached or separate (`-w4m`, `-w 4m`); long options take `--window=4m` or
`--window 4m`. Flags may be bundled (`-ru`). `--` ends the options. In server
mode, only the ports, `-1`, `--no-diagnose` and the output flags matter; other test options are
checked but ignored.

Times and averages cover the test's active span: from the first stream's first
data to the last stream's last data (last write, end of stream, or last datagram
received), so connection setup and the UDP handshake are not counted. The client
gives up on a connection after 10 s; Ctrl-C during setup exits with status 130.

## Compared with nuttcp

rattcp borrows nuttcp's option letters where it can, but it is a separate tool
and is **not wire-compatible** with nuttcp: a rattcp client cannot test against
a nuttcp server or the reverse. The mapping below is approximate; check
nuttcp's manual page for its exact behaviour.

| Purpose | nuttcp | rattcp |
|---|---|---|
| Server mode | `-S` | `-S` |
| Serve one test | `-1` | `-1` |
| Transmit / receive | `-t` / `-r` | `-t` / `-r` |
| UDP | `-u` | `-u` |
| Window size | `-w` | `-w` |
| Buffer length | `-l` | `-l` |
| Duration | `-T` | `-T` |
| Report interval | `-i` | `-i` |
| Parallel streams | `-N` | `-N` |
| Rate limit | `-R` | `-R` (per stream) |
| Data / control port | `-p` / `-P` | `-p` / `-P` (defaults 5101 / 5100, so it can run beside nuttcp's) |
| TCP_NODELAY | `-D` | `-D` |
| TOS | `-c` | `-c` |
| MSS | `-M` | `-M` |
| Congestion control | — | `-C` |
| Live dashboard | — | `--tui` (automatic on a terminal) |
| IPv4 / IPv6 forcing, buffer count, format and many others | various | not supported |

## Control protocol

One TCP connection to the control port carries newline-terminated ASCII lines.
Each side caps the length of a line it reads (at most 1024 bytes) and rejects
non-printable bytes and
out-of-range values; unknown `key=value` fields are ignored for forward
compatibility.

```text
client: RATTCP 1 proto=tcp dir=tx streams=4 len=65536 win=0 time=10.000 rate=0 nodelay=0 tos=0 mss=0 cong=- port=5101
server: OK 5101                      (the data port to use)   or   ERR <message>
        ... data streams run ...
client: END                          (UDP send tests, and any test the client stops early)
server: RESULT bytes=.. secs=.. cpu=.. retrans=.. pkts=.. lost=.. ooo=.. jitter=.. sndbuf=.. rcvbuf=..
```

A `--diagnose` probe adds `diag=1` to its request. A server that knows the key
answers `OK 5101 diag=1` (or `ERR ...` if it was started with `--no-diagnose`, or
if the probe asks the server to send). A server from before this feature ignores
the unknown key and answers a bare `OK 5101`; the client takes that to mean it
cannot diagnose, calls the test off and says the server needs upgrading. The
extra word is sent only in answer to `diag=1`, because older clients accept
nothing after the port; ordinary tests are unchanged in both directions between
old and new builds. For a UDP probe the server then sends, before `RESULT`, what
its receiver saw, as lines of eight whole numbers:

```text
server: STEP   <step> <packets> <bytes> <first_us> <last_us> <lost> <bytes_before_first_loss> <us_before_first_loss>
server: SAMPLE <step> <bin> <bytes> <packets> <lost> <delay_min_us> <delay_median_us> <delay_max_us>
```

There is one `SAMPLE` per 10 ms of arrival time that held datagrams, counted
from the probe's first datagram. Delays are relative to the fastest datagram of
the probe, so the two hosts' clocks need not agree. The longest probe (18 s)
gives about 1,500 lines of about 40 bytes; a server keeps at most 20,000 bins.
A diagnosis is up to seven such tests, one after another, each on its own control
connection.

`dir` is from the client's point of view (`tx`: client sends). `win=0`,
`rate=0`, `tos=0`, `mss=0` and `cong=-` mean "leave as is" / unlimited.
The server refuses `len` × `streams` above 256 MiB, and drops a client whose
request line has not arrived in full within 10 s. `RESULT` `secs` is the
server's active span (see above); fields that are missing read as 0.

### UDP datagram header

Every UDP datagram starts with a 20-byte header; the rest of the datagram
(up to `-l` bytes in total) is filler.

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | message kind (u8) |
| 1 | 1 | stream number (u8) |
| 2 | 2 | zero; in a diagnose probe, the step number (u16, big-endian, from 1) |
| 4 | 8 | sequence number (u64, big-endian) |
| 12 | 8 | send time in microseconds (u64, big-endian) |

Kinds: 0 data, 1 FIN (sent 5 times at the end; its sequence field is the number
of data datagrams sent), 2 HELLO. For `-u -r`, the client sends three rounds of
one HELLO per stream, 10 ms apart, from each stream's socket; the server sends
each stream to the address its HELLO came from. The server takes HELLOs and
data only from the control connection's IP address, and ignores, for loss, a FIN
count more than 1,000,000 past the highest sequence number seen.

The receiver counts loss and reordering from the sequence numbers and
estimates jitter from the send times, RFC 3550-style.

## Building

You need Rattle's compiler and compiled standard library, on x86-64 Linux. Either:

- **Prebuilt:** any archive laid out like a Rattle checkout's `rattle/` folder
  (`build/rattle` plus `bazel-bin/library/<crate>/`). Extract it and point
  `RATTLE_HOME` at the folder. Anthropic publishes no binaries, so this means
  one you or someone you trust built.
- **From source:** follow <https://github.com/anthropics/rattle> ("Building from
  source"). The bootstrap took 2 h 44 min here; upstream quotes four to six hours
  on 12 cores. You also need [Bazelisk](https://bazel.build/install/bazelisk)
  installed as `bazel` to build the standard library once. `RATTLE_HOME` is then
  the checkout's `rattle/` folder.

### With `build.sh` (no Bazel for rattcp itself)

```sh
export RATTLE_HOME=/path/to/rattle      # holds build/rattle and library/
./build.sh                              # release build (-O3) -> build/rattcp
./build.sh dev                          # faster dev build
```

`build.sh` builds the library's `.rti` files with
`bazel build --output_groups=code //library/...` if they are missing, then runs
`rattle build --unproved`.

### With Bazel

Edit the Rattle path in `MODULE.bazel` (`local_path_override`) and `.bazelrc`,
then:

```sh
bazel build //:rattcp
bazel-bin/rattcp -h
```

## Checking the logic with rustc

rattcp's source is in Rattle's Rust dialect, and rustc accepts all of it except three
parts of Rattle's standard library. `tools/rustcheck/build.sh` swaps those for a shim
that makes the same system calls, and builds `build/rustcheck/rattcp-rs` in seconds.
That binary is a development aid for testing the logic, not the product.

## Limitations and caveats

- **CPU:** Rattle compiles for x86-64-v3, so the binary needs AVX2 and BMI2. On a
  CPU without them (for example a VM with QEMU's default CPU model) it dies with
  an illegal-instruction fault at start. Give the VM the host's CPU model.

- **No proofs are checked.** rattcp is built with `--unproved` (Bazel:
  `proved = False`), so none of Rattle's verification guarantees apply to it.
  Rattle's own README says it makes no guarantees for such builds and that even
  safe code can corrupt memory.
- **Rattle is an unmaintained research preview**, and neither it nor rattcp has
  been security audited. rattcp has **no authentication or encryption**: anyone
  who can reach the server's ports can make it send or absorb traffic. Do not
  expose the server to untrusted networks; prefer `rattcp -S -1` so it exits
  after one test.
- **x86-64 Linux only**, as that is Rattle's only target.
- **Panics abort.** Arithmetic overflow, a bad index or an internal error stops
  the process at once (SIGILL) with no cleanup; the terminal may be left with
  the dashboard's state until you run `reset`.
- **TOS, MSS and congestion control** (`-c`, `-M`, `-C`) have no wrapper in
  Rattle's standard library. rattcp sets them through std's raw `setsockopt`
  wrappers outside those wrappers' contracts, which only an unproved build
  permits. They are best-effort: if the kernel refuses one, the test runs
  without it. They may stop working with a future Rattle.
- **Host names** are resolved by Rattle's own resolver: `/etc/hosts`, then the servers
  in `/etc/resolv.conf`, IPv4 answers first. It does not read `nsswitch.conf`, so
  mDNS or LDAP names don't resolve. Give an address to force a family.
- **Not wire-compatible with nuttcp** (or iperf).
- **`--diagnose`** tests one direction (client to server) on one 5-tuple per
  probe, and its UDP probes may be treated differently from TCP by the network.
  It deliberately overloads the path for a few seconds at a time. Reordered
  datagrams are counted as lost in its 10 ms bins. A policer whose burst
  allowance is larger than the test can use up is not seen (the report says how
  large that is). See the verdict table for what each result cannot tell you.
- No IPv4/IPv6 forcing option, no CPU affinity, no multicast, no JSON output.
- Numbers are only as good as the machine running them: a dev build, a busy
  CPU or a small window will cap throughput well below line rate.

## Proved arithmetic (`diagmath/`)

`diagmath/` is a separate small Rattle crate with real proofs: five of the
diagnosis's arithmetic kernels (wrapping counter difference, parts-per-million
fraction, one token-bucket step, the Mathis rate as an exact integer floor, the
largest residual of a line fit) and the token-bucket bound "at most
burst + rate x time bytes pass". Rattle's prover checks that each cannot
overflow, divide by zero or read out of bounds for any allowed input, and that
it returns exactly what its specification says. `./check.sh` in that folder
re-checks everything (about three minutes from clean).

What that does and does not mean: the proofs are about the code, not the
network. They say the sums are done right; they do not say a verdict is true.
The `rattcp` binary itself is still an unproved build and does **not** call
this crate yet: `src/diag.rs` has its own Rust-dialect versions of the same
formulas. See `diagmath/README.md` for exactly what is proved and what is not.

## License

Apache-2.0. See [LICENSE](LICENSE).
