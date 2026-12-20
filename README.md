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
arguments. It has not been run across a real network link yet.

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
| | `--tui` | | | Force the live dashboard. |
| | `--plain` | | | Force plain output. Default: dashboard if stdout is a terminal. |
| `-h` | `--help` | | | Show help. |
| `-V` | `--version` | | | Show the version. |

SIZE takes `k`, `m` or `g` (powers of 1024): `64k`, `4m`. RATE takes `k`, `m` or
`g` (powers of 1000, bits per second): `100m`, `2.5g`. Short options take their
value attached or separate (`-w4m`, `-w 4m`); long options take `--window=4m` or
`--window 4m`. Flags may be bundled (`-ru`). `--` ends the options. In server
mode, only the ports, `-1` and the output flags matter; other test options are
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
| 2 | 2 | zero |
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

- **Prebuilt:** download the archive from the
  [rattle-toolchain](https://example.invalid/internal/rattle-toolchain)
  release, extract it, and point `RATTLE_HOME` at the extracted folder. Nothing
  else is needed.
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
- No IPv4/IPv6 forcing option, no CPU affinity, no multicast, no JSON output.
- Numbers are only as good as the machine running them: a dev build, a busy
  CPU or a small window will cap throughput well below line rate.

## Diagnosis (design only)

[docs/diagnosis-design.md](docs/diagnosis-design.md) is a design study for a
`--diagnose` mode: attributing throughput to window, buffer, application or
network limits from `TCP_INFO`, checking loss against the Mathis/PFTK/CUBIC
models, and detecting policer-like and shaper-like rate limits with stepped UDP
probes. None of it is implemented.

## License

Apache-2.0. See [LICENSE](LICENSE).
