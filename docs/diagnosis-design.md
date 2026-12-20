# rattcp throughput diagnosis: what the maths can establish, and what Rattle adds

> Design study, 2026-12-20. `rattcp --diagnose` now implements section 5; what
> changed on the way, and what was left out, is in "Calibration notes" at the end.
> The study itself is unchanged below and describes the state before that. It was written by a
> research agent: items marked [SRC] were checked against the cited source by that
> agent, [LOCAL] against code or headers on the build host, [INF] is inference or
> proposal, [UNVERIFIED] could not be confirmed. Thresholds are proposals that
> need calibrating against the test matrix in section 5.5.

Evidence labels used throughout:
- **[SRC]** — a research sub-agent opened the primary source (paper PDF, RFC, kernel commit or code) and I am relaying it; I did not re-open these myself.
- **[LOCAL]** — I checked it in code or headers on this machine.
- **[INF]** — my own inference or design, not taken from a source.
- **[UNVERIFIED]** — could not be confirmed.

Nothing was changed, built, pushed or run against a network. The `tc` commands in section 5 were not executed.

## Executive summary

**Short answer:** yes, with limits. An endpoint tool with a cooperating far end (which rattcp has) can say with high confidence that a path enforces a token-bucket rate limit that drops without queueing ("policing"), and estimate its rate and burst. It can say with high confidence that the bottleneck is "a queue served at a stable rate". It cannot tell a configured shaper from a slower physical link with the same buffer.

- **Limit attribution (section 1)** is the cheapest and most reliable win. Linux already measures how long each connection was receiver-window-limited, send-buffer-limited or application-idle. All the needed `tcp_info` fields exist in this machine's 6.8 headers, and rattcp's existing 512-byte `TCP_INFO` read already returns them; it just parses four.
- **Loss models** (Mathis, PFTK, CUBIC) are useful as a consistency check ("is the measured loss enough to explain this rate?"), not as proof. They are invalid for BBR, loopback, very low loss counts and burst loss.
- **Policing detection** has a validated passive method (Flach et al.: 93% detection in the general lab case, 0–7% false positives on congestion) that needs per-packet traces. rattcp can do better than passive, because it controls both ends and can send UDP trains at stepped rates.
- **Policing versus shaping** comes down to one measurable: does one-way delay rise when the offered rate exceeds the limit? A policer does not delay; a shaper does until its buffer fills.
- **What Rattle adds:** proofs that the estimator code is free of overflow, panics and out-of-bounds reads, that it computes exactly the stated formula, and that a verdict is emitted only when its stated criteria hold. Proofs cannot make the inference about the network true.
- **Rattle float support is strong** (proved `sqrt`, correctly rounded `exp`/`ln`, rounding-error lemmas), but the default tactic knows no float laws. Integer arithmetic with `u128` and the proved `isqrt` is the practical route.
- **Proposed feature:** `rattcp --diagnose`, roughly 50 s, in five phases, with a netns/`tc` test matrix giving ground truth for each verdict.

One thing to flag: rattcp is currently a `proved = False` build because of a `setsockopt` workaround in `src/sys.rs`. Any proved diagnosis code would have to live in a separate proved crate, and its theorems only fully count when a proved program uses them (section 4).

## 1. Throughput-limit attribution from `struct tcp_info`

### 1.1 Fields, kernel versions and local availability

All fields below are present in `/usr/include/linux/tcp.h` on this machine (kernel 6.8.0-139, `sizeof(struct tcp_info)` = 248) **[LOCAL]**. Offsets come from a throwaway `offsetof` program compiled against those headers **[LOCAL]**. First-release versions were established by diffing the UAPI header across release tags **[SRC]**.

| Field | Offset, size | First kernel | Meaning and units |
|---|---|---|---|
| `tcpi_rtt`, `tcpi_rttvar` | 68, 72 (u32) | pre-git (in 2.6.12) | Smoothed RTT (`srtt_us >> 3`) and smoothed mean deviation (`mdev_us >> 2`), µs. `rttvar` is not the RTO variance term. |
| `tcpi_snd_ssthresh` | 76 (u32) | pre-git | Packets; 0x7fffffff means still in initial slow start. |
| `tcpi_snd_cwnd` | 80 (u32) | pre-git | Packets. |
| `tcpi_rcv_space` | 96 (u32) | pre-git | Receive-buffer autotuning estimate, not the free window. |
| `tcpi_total_retrans` | 100 (u32) | pre-git | Lifetime retransmitted segments. |
| `tcpi_pacing_rate`, `tcpi_max_pacing_rate` | 104, 112 (u64) | 3.15 | Bytes/s; all-ones means unlimited. |
| `tcpi_bytes_acked`, `tcpi_bytes_received` | 120, 128 (u64) | 4.1 | Cumulative bytes. |
| `tcpi_segs_out`, `tcpi_segs_in` | 136, 140 (u32) | 4.2 | All segments. |
| `tcpi_notsent_bytes`, `tcpi_min_rtt` | 144, 148 (u32) | 4.6 | Unsent bytes in the write queue; windowed minimum RTT in µs (default window 300 s). |
| `tcpi_data_segs_in`, `tcpi_data_segs_out` | 152, 156 (u32) | 4.6 | Data-bearing segments, including retransmits. |
| `tcpi_delivery_rate` | 160 (u64) | 4.9 | Bytes/s; see 1.2. |
| `tcpi_delivery_rate_app_limited` | bit in byte 7 | 4.9 | Whether the stored rate sample was application-limited. |
| `tcpi_busy_time`, `tcpi_rwnd_limited`, `tcpi_sndbuf_limited` | 168, 176, 184 (u64) | 4.10 | Cumulative µs; see 1.2. |
| `tcpi_delivered`, `tcpi_delivered_ce` | 192, 196 (u32) | 4.18 | Packets delivered including retransmits; the CE-marked subset. |
| `tcpi_bytes_sent`, `tcpi_bytes_retrans` | 200, 208 (u64) | 4.19 | Cumulative bytes. |
| `tcpi_dsack_dups`, `tcpi_reord_seen` | 216, 220 (u32) | 4.19 | DSACK blocks received; reordering events. |
| `tcpi_rcv_ooopack` | 224 (u32) | 5.4 | Out-of-order packets received. |
| `tcpi_snd_wnd` | 228 (u32) | 5.4 | Peer's advertised window as the sender sees it, bytes, already scaled. |
| `tcpi_rcv_wnd` | 232 (u32) | 6.2 | Local advertised window, bytes. |
| `tcpi_rehash` | 236 (u32) | 6.2 | PLB plus timeout rehash count. |
| `tcpi_total_rto`, `_recoveries`, `_time` | 240, 242 (u16), 244 (u32) | 6.7 | RTO count, RTO recoveries, ms spent in RTO recovery. |

Also useful: `tcpi_ca_state` (byte 1; Open 0, Disorder 1, CWR 2, Recovery 3, Loss 4) **[SRC]**.

Implementation facts **[LOCAL]**:
- `src/sys.rs` `tcp_info()` already asks for 512 bytes and checks only `filled >= 104`. Reading more is a matter of new offsets plus a per-field `filled >= offset + size` check, so older kernels degrade gracefully.
- Rattle's std has no `TCP_CC_INFO` wrapper (its `getsockopt_*` list stops at `tcp_info` and a few others). BBR's own bandwidth estimate (`tcp_bbr_info`) would need either the same unproved-build trick `sys.rs` already uses for TOS/MSS, or a std addition.
- This machine offers only `reno` and `cubic` at present; `tcp_bbr.ko` exists but is not loaded.

### 1.2 What the kernel's limit timers actually mean **[SRC]**

- At any time the sender is in exactly one of: idle, busy, rwnd-limited, sndbuf-limited. Priority when several apply: sndbuf-limited over rwnd-limited over busy.
- `tcpi_busy_time` as exported is the sum of all three non-idle states.
- **Busy** runs from data being buffered until the write queue is drained by ACKs.
- **Rwnd-limited** is time TCP stopped sending because the advertised window was too small.
- **Sndbuf-limited** is deliberately conservative and under-estimates.
- `busy − rwnd_limited − sndbuf_limited` is "busy for other reasons". The commits do not call it cwnd-limited; it also covers pacing, TSQ, Nagle and loss recovery. Treating it as "network or congestion-control limited" is an interpretation **[INF]**.
- `tcpi_delivery_rate` is the most recent non-app-limited sample, or the highest app-limited sample while app-limited. Each sample is `delivered / max(send interval, ack interval)`. It is not a max filter.

### 1.3 Attribution formulas **[INF, built on 1.2]**

Per sampling interval of length Δt (and over the whole test), with Δ meaning the change in a counter:

- f_app = 1 − Δbusy_time/Δt
- f_rwnd = Δrwnd_limited/Δt
- f_sndbuf = Δsndbuf_limited/Δt
- f_net = (Δbusy_time − Δrwnd_limited − Δsndbuf_limited)/Δt

These four sum to 1. Proposed rule: name a limit "dominant" if its fraction is at least 0.5 and "contributing" if at least 0.1. M-Lab's ndt7 specification recommends the same reading of these three timers **[SRC]**.

Corroborating bounds for each case:

| Limit | Bound | Corroboration |
|---|---|---|
| Receiver window | rate ≤ 8 · snd_wnd / RTT | `snd_cwnd · mss` well above `snd_wnd`; raising `-w` on the receiver raises throughput. |
| Send buffer | rate ≲ 8 · (usable sndbuf) / RTT, usable ≈ half of `SO_SNDBUF` as an approximation | `notsent_bytes` near 0 while the application is blocked in write. |
| Application | f_app large, or `delivery_rate_app_limited` set | rattcp's own `-R` limiter, or local CPU near 100% of a core per stream. |
| Network / congestion control | f_net dominant | Proceed to the loss models and section 2. |
| Local pacing | `pacing_rate` ≈ `max_pacing_rate` ≠ unlimited | A local cap; do not blame the network. |

Kernel buffer facts **[SRC]**: `setsockopt` doubles the requested buffer size; setting it disables autotuning for that direction; since 6.6 the advertised window is `rcvbuf × scaling_ratio`, default about 50%. So `-w W` gives roughly W of advertised window.

Bandwidth-delay product (RFC 6349) **[SRC]**: BDP bits = rate × RTT, minimum receive window = BDP / 8 bytes. Example: 1 Gbit/s at 40 ms needs a 5 MB window. The RFC 7323 maximum window is 2^30 bytes.

Queue estimate **[INF]**: standing queue delay ≈ `tcpi_rtt − tcpi_min_rtt`; queued bytes ≈ that delay × delivery rate.

### 1.4 Loss-based throughput models

**Mathis et al. 1997 [SRC]**
- Formula: rate = (MSS / RTT) · C / √p.
- C = 1.22 (√(3/2)) for periodic loss with an ACK per packet, 0.87 with delayed ACKs; 1.31 and 0.93 for random loss.
- p is the probability of a congestion signal per packet, not raw packet loss; several losses in one RTT count once.
- Assumes Reno/SACK congestion avoidance only, no timeouts, enough receiver window and sender data, constant RTT.
- Inversion: p = (C · MSS / (rate · RTT))², with rate in bytes/s.
- Worked example **[INF arithmetic]**: MSS 1448, RTT 20 ms, p = 10^-4 gives about 70.7 Mbit/s. Conversely, 1 Gbit/s at 20 ms requires p ≈ 5 × 10^-7, one loss event per 2 million packets.

**PFTK (Padhye et al. 1998), approximate form [SRC]**
- B ≈ min( Wmax/RTT , 1 / ( RTT·√(2bp/3) + T0·min(1, 3·√(3bp/8))·p·(1 + 32p²) ) ) packets/s.
- b is packets per ACK (typically 2), T0 the initial timeout, Wmax the receiver's window in packets.
- Adds timeouts and the receiver-window cap, so it is the better model above roughly 1% loss.
- Assumes Reno, losses correlated within a round and independent across rounds.
- The full Eq. 31 was not cleanly verified; use only the approximate form or RFC 5348's version.

**CUBIC (RFC 9438) [SRC]**
- Average window = 1.054 · (RTT/p)^0.75 segments, for C = 0.4, β = 0.7, deterministic loss.
- So rate = 1.054 · MSS / (RTT^0.25 · p^0.75), and p = (1.054 · MSS / (rate · RTT^0.25))^(4/3).
- CUBIC uses the larger of this and the Reno-equivalent window (about 1.2/√p).
- Crossover **[INF, consistent with the RFC's tables]**: CUBIC's own curve applies when p < about 0.56 · RTT³ (RTT in seconds). At 100 ms that is p < 5.6 × 10^-4; at 10 ms, p < 5.6 × 10^-7. On short-RTT paths Linux CUBIC behaves like Reno, so use Mathis.
- Linux uses β = 717/1024 and classic HyStart, which can exit slow start early.

**BBR [SRC]**
- BBRv1 (still what mainline Linux ships at v6.12) paces at a max-filtered delivery rate over 10 rounds, with cwnd about 2 × bandwidth × min RTT.
- Throughput is not a function of loss: the paper reports goodput ≈ link rate × (1 − loss) up to 5% loss and close to that up to 15%.
- BBRv1 has its own policer detector: two consecutive intervals of 4–16 round trips with loss at least 20% and rates within 12.5% (or 4 kbit/s). It then paces at that rate for 48 round trips.
- BBRv3 (draft-ietf-ccwg-bbr) uses a 2% loss threshold and has no policer model.

**Using the models [INF]**
- Estimate loss events, not retransmitted packets: cluster sample ticks with new retransmits, or count entries into `ca_state` Recovery/Loss, at most one per RTT. Subtract `dsack_dups` as spurious.
- Compute ρ = measured rate / model rate at the measured p.
  - ρ between about 0.5 and 2: loss explains the throughput.
  - ρ well below 1: something else limits (window, application, timeouts, a policer).
  - ρ well above 1: the flow is not Reno-like, or losses are bursty.
- Report a Poisson confidence interval on the event count. With 10 events the 95% interval is roughly 4.8 to 18.4, so below 10 events say "too few loss events to test the model". Flach et al. required at least 15 losses **[SRC]**.
- To see any loss with 95% probability needs about 3/p packets. At p = 10^-4 that is 30,000 packets (about 43 MB).

**When each model is invalid**

| Situation | Problem |
|---|---|
| Loopback | RTT in tens of µs, MSS 65483, no loss; the limit is CPU. Report "host-limited", apply no model. |
| Very low loss | Too few events in a 10 s test; the model cannot be tested. |
| BBR | Loss does not determine rate; none of the three formulas apply. |
| Burst loss | Packet loss far exceeds loss-event rate; plugging raw loss in under-predicts badly. |
| Policers | Heavy loss with timeouts; Mathis fails, PFTK partly applies. |
| Window- or app-limited flows | Mathis assumes neither; check 1.3 first. |

## 2. Policing versus shaping

### 2.1 What the literature establishes

**Definitions (RFC 2475) [SRC]:** shaping delays packets to conform to a profile; policing discards them. The RFC also notes a dropper is a shaper with a buffer of zero or a few packets. That sentence is the root of the indistinguishability discussed in section 3.

**Flach et al., SIGCOMM 2016 [SRC]**
- Passive, from server-side packet traces.
- Rate estimate: goodput between the first and last loss.
- It then replays a token bucket at that rate and requires all of:
  - lost packets have fewer available tokens than passed ones (mean and median);
  - at least 90% of losses occur with the bucket about empty;
  - at least 97% of passed packets occur with tokens available;
  - RTT did not inflate before the losses.
- Released-code constants: at least 15 losses; RTT counts as inflated above 1.3 × its 10th percentile; up to 20% of losses may be preceded by inflation.
- Lab accuracy: 93.1% for general policing, 48% for special cases, 12.3% when multiple flows share a policer. Congestion and random-loss scenarios were classed correctly 93.2–100% of the time.
- Findings: 2–7% of lossy transfers policed depending on region; policed flows saw over 20% loss against at most 4.1% otherwise.
- On shapers without a burst: "we cannot infer these shapers with any reasonable accuracy", because they look like any bottleneck of that rate.
- The paper does not mention BBR. Code: github.com/USC-NSL/policing-detection.

**ShaperProbe, IMC 2011 [SRC]**
- Active: a constant-rate UDP train at the estimated path capacity for up to 60 s, received rate binned at 300 ms.
- It detects a level shift with a rank test: every rate before the shift at least every rate after, and median before > 1.1 × median after.
- Rate = median after the shift; burst = sum of (rate − shaped rate) × bin width before it.
- Reported false positives and negatives under 5%.
- It does not distinguish shapers from policers; the paper says so and calls both "shapers". It aborts on loss.

**Other differentiation tools [SRC]**
- **Glasnost (NSDI 2010):** compares two flows differing only in payload or port; flags a more than 20% difference in maximum throughput. Detects differentiation, not the mechanism.
- **DiffProbe (INFOCOM 2010):** compares delay distributions (Kullback–Leibler test with bootstrap) and loss rates (two-proportion z-test) of an application flow and a probe flow. Detects scheduling discrimination, not token buckets.
- **Wehe (SIGCOMM 2019):** replays application traffic against a bit-inverted control; KS test on throughput samples (p < 0.05, stable under resampling) plus at least 10% mean difference; change-point detection for "burst then throttle". Does not classify policer versus shaper.
- **WeHeY (IMC 2023):** states its localisation works for policers and shallow shapers but not deep shapers that avoid loss.

**Dispersion and delay-trend methods [SRC]**
- **Packet pairs under a token bucket (Lakshminarayanan et al., IMC 2004):** a burst within the bucket depth passes at raw link speed, so Pathrate measured 26 Mbit/s on a link with a 6 Mbit/s token rate. Pairs measure peak rate, not committed rate.
- **Pathload (Jain and Dovrolis, SIGCOMM 2002):** one-way delays of a periodic stream trend upward when its rate exceeds available bandwidth. Thresholds: pairwise-comparison statistic above 0.55 or pairwise-difference statistic above 0.4, on 100-packet streams.

**M-Lab ndt7 [SRC]:** records full `tcp_info` plus a BBR extension, and documents the limit timers. No M-Lab documentation on identifying policing or shaping from those fields was found.

**Not verified:** methods of Packsen (Weinsberg et al.), BonaFide and ChkDiff were seen only in search snippets. No newer (2020+) endpoint policer detector was located; that is "none found", not "none exists".

### 2.2 The token-bucket model **[INF, standard]**

A policer with rate r and burst b, bucket full at start, passes at most b + r·t bytes in any window of length t. Offered a constant rate λ > r:

- the bucket empties at t* = b / (λ − r);
- before t*, delivered rate = λ with no loss;
- after t*, delivered rate = r and loss fraction = 1 − r/λ;
- no packet is delayed.

A shaper with the same r and a queue of Q bytes, offered λ > r:

- delivered rate = r throughout (after any burst allowance);
- queue delay grows at (λ − r)/r seconds per second, up to Q/r;
- the queue fills after Q/(λ − r), then tail loss at 1 − r/λ begins.

So the two differ in one measurable: delay under overload.

### 2.3 Signatures rattcp can implement **[INF unless marked]**

| Cause | TCP passive signature | UDP over-rate signature |
|---|---|---|
| Token-bucket policer | Initial burst above the plateau; then heavy retransmits (several %, often over 20% **[SRC]**) in bursts; goodput linear in time at r; RTT flat near minimum; cwnd repeatedly collapsing; possible RTOs. | Delivered flat at r regardless of offered rate; loss = 1 − r/λ; one-way delay flat; regular loss pattern. |
| Shaper / rate-limited queue | Flat rate; RTT rises above minimum and stays there; few retransmits until the queue overflows; smooth arrivals. | Delivered flat at r; delay ramps at (λ − r)/r up to a plateau Q/r; loss only after the ramp. |
| Shared congested link | Rate varies; RTT inflates before losses; loss bursty. | Delivered rate rises with offered rate (the probe takes a bigger share); delay rises; loss irregular. |
| Small-buffer bottleneck | Loss with little RTT inflation; sawtooth below capacity. | Like a policer, except no burst passes at above r (see below). |
| Receiver / sender / app limited | f_rwnd, f_sndbuf or f_app dominant; essentially no retransmits. | UDP achieves well above the TCP rate with no loss. |
| Wi-Fi / variable link | Rate and RTT vary on sub-second scales; bursty loss. | Delivered rate not flat (window-to-window variation over about 10–15%); token-bucket fit rejected. |

Burst allowance separates a policer from a small-buffer link: after an idle period, a policer passes b bytes at the full offered rate before clamping; a plain slow link never delivers faster than its capacity. Back-to-back trains make this visible as a dispersion rate well above the sustained rate **[SRC for the effect]**.

### 2.4 Active probing: statistics, confidence, sample sizes **[INF]**

rattcp's UDP header already carries a sequence number and a sender timestamp **[LOCAL: `write_header` in `src/worker.rs`]**. So the receiver can compute per-packet loss and relative one-way delay (transit minus minimum transit). No clock sync is needed for trends over tens of seconds.

**T1. Delivered rate versus offered rate**
- Method: steps at λ = 0.5, 0.8, 0.95, 1.25, 1.5 and 2.0 × the candidate rate r0, over-rate steps contiguous so the bucket stays empty.
- Statistic: slope of delivered rate against offered rate over the over-rate steps. A dedicated limiter gives slope ≈ 0; a shared FIFO gives a positive slope.
- Confidence: bootstrap interval on the slope from 100 ms bins. Require the interval to include 0 and exclude 0.1.
- Size: 3 s per step gives 30 bins.

**T2. Loss versus prediction**
- Statistic: at each over-rate step, |measured loss − (1 − r̂/λ)|.
- Sample size: at 5,000 packets per step the binomial standard error near 33% loss is about 0.7 percentage points.
- Threshold: require agreement within 2 points at every over-rate step, and loss indistinguishable from baseline at every sub-rate step.

**T3. Rate estimate and linearity**
- Method: least-squares fit of cumulative delivered bytes against receive time after the first loss.
- Statistic: the maximum absolute residual, expressed in packets. An ideal policer fed a constant over-rate stream stays within about one or two packets of a straight line, plus r̂ × timestamp jitter. Congestion residuals wander and grow with duration.
- Confidence: compare the residual band with the band from the sub-rate baseline; report r̂ with a bootstrap interval. Some hardware refills tokens in ticks, widening the band to r × tick; this is from general knowledge **[UNVERIFIED]**.

**T4. Level shift and burst size**
- Method: after an idle period, send at 2 × r̂ and record time and bytes to the first loss.
- Estimate: b̂ = bytes delivered before first loss − r̂ × elapsed time (the same intercept Flach's code computes **[SRC]**).
- Saturation check: repeat after a 2 s and an 8 s idle. If b̂ agrees, the bucket was full and b̂ estimates the burst size; if it grew, report a lower bound.
- Changepoint confidence: ShaperProbe's rank rule **[SRC]**, or a two-segment versus one-segment fit compared by permutation test.
- Detectable burst ceiling: (λ − r) × train duration. Print it.

**T5. Delay increment (policer versus shaper)**
- Statistic: median relative one-way delay in over-rate steps minus median in sub-rate steps.
- Threshold: call it "queueing" if above max(5 ms, 3 × baseline median absolute deviation) and the delay ramps at about (λ − r)/r.
- Cross-check: Pathload's trend statistics **[SRC]**.
- Shaper buffer estimate: Q̂ = plateau delay × r̂.

**T6. Loss-process regularity**
- Statistic: index of dispersion of loss counts over fixed windows of n packets, variance / mean. Independent random loss gives about (1 − p); a rate limiter gives near 0; bursty congestion gives above 1.
- Confidence: (W − 1) × index / (1 − p̂) against chi-square with W − 1 degrees of freedom; or a KS test of loss-run lengths against geometric.
- Size: at least 50 windows of at least 100 packets.
- Caveat: a full shaper queue also drops regularly, so this separates "rate limiter" from "random loss", not policer from shaper.

**T7. Passive TCP check**
- Flach's conditions adapted to 20 ms `tcp_info` samples: linear `bytes_acked` between first and last retransmit tick, at least 15 retransmits, RTT below 1.3 × its 10th percentile before at least 80% of loss ticks, positive burst intercept.
- This is weaker than the original, which used per-packet traces. Treat it as supporting evidence only.

**Failure modes and false positives**

| Cause | Effect | Mitigation |
|---|---|---|
| ECMP / different 5-tuple | UDP probes may take another path, or be classified differently from TCP (UDP-specific rate limits exist). | Require UDP r̂ to match the TCP plateau within about 15% before claiming the TCP rate is explained; otherwise report both. |
| Cross traffic | Mimics level shifts and loss. | T1 slope; repeat the over-rate steps and require agreement. |
| AQM (CoDel, fq_codel, PIE) | Low delay plus loss looks policer-like to TCP. Flach still scored 100% on AQM congestion **[SRC]**. Under unresponsive UDP, delay usually still rises. | Rely on T5; word as "queue". |
| Fair queueing | Per-flow fair share looks like a flat per-flow limit. | Parallel-stream phase; state the ambiguity. |
| BBR | BBRv1 detects the policer and paces at its rate, giving low loss, flat rate, flat RTT — it looks like an uncongested link or a zero-delay shaper. | Run the diagnostic TCP phase with CUBIC or Reno; label BBR runs. |
| Local pacing / `-R` / local qdisc | Self-inflicted flat rate. | Check `max_pacing_rate`, f_app, and refuse a network verdict. |
| Large-burst policers | Bucket never empties within the test; no limit seen. | Print the maximum burst the test could have exhausted. |
| Shaper upstream of a policer | Only the tighter one is visible. | Say "tightest limit". |
| Hierarchical QoS / two-rate policers | Two level shifts; class-dependent results. | Report multiple shifts; note DSCP used. |
| Aggregate versus per-flow policing | Flach's accuracy fell to 12.3% with several flows on one policer **[SRC]**. | Diagnose single-stream first; then N streams: total ≈ r means aggregate, ≈ N·r means per-flow. |
| Remarking policers | Invisible unless something downstream drops remarked traffic. | Cannot detect; say so. |
| Receiver timestamp noise | Userspace timestamps and GRO blur gap-level tests above roughly 1 Gbit/s; std has no `recvmsg` for kernel timestamps **[LOCAL]**. | Use delay medians and long trains, not packet pairs. |

## 3. Can we confidently detect policing or shaping?

**High confidence** (when T1–T5 agree across repeats, UDP and TCP rates match, and the host is not the limit):
- The connection was receiver-window-, send-buffer- or application-limited for X% of the time. This is the kernel's own accounting.
- The path enforces a stable rate ceiling r̂ ± interval on this 5-tuple, independent of offered load.
- That ceiling drops excess without delaying it, after a burst of about b̂: "a token-bucket policer, or a mechanism indistinguishable from one".
- That ceiling queues excess, adding up to D ms: "a rate-limited queue of about Q̂ bytes".
- With parallel streams: whether the limit is per-flow or aggregate.

**Only "consistent with":**
- Passive TCP-only policing evidence without UDP confirmation.
- Loss explaining throughput under Mathis, PFTK or CUBIC.
- Congestion from cross traffic versus a variable-rate link.
- Burst size when the saturation check fails (lower bound only).

**Cannot be distinguished from an endpoint:**
- A configured shaper versus a physical link of the same rate and buffer. Flach et al. say this explicitly **[SRC]**. A round-number rate, or packet trains dispersing well above the sustained rate, are hints only.
- A policer with a tiny burst versus a link with almost no buffer. RFC 2475 treats them as the same thing.
- Who applied the limit, where on the path, and whether it is intentional.
- Limits looser than the tightest one; remark-only policers; a policer whose bucket never emptied.
- Whether the UDP result applies to TCP when the two disagree.

So the honest wording is "policer-like" and "shaper-like or slower link", with the rate, burst and delay numbers attached.

## 4. What Rattle adds over C or Rust

### 4.1 What the documentation says **[LOCAL: `rattle/docs/GUIDE.md`, `REFERENCE.md`, `THREAT_MODEL.md`, `skills/rattle/SKILL.md`, library sources]**

- Every `+`, `-`, `*`, `/`, shift, index, slice and `as` cast is a proof obligation in plain Rattle; nothing is checked at run time. In the Rust dialect (`.rs` files, which rattcp uses) they panic instead.
- Contracts (`requires`, `ensures`) are AnTT propositions over mathematical values: `u64` is a natural number, `Vec` a list. `#[total]` adds no-panic and termination.
- Types can carry ghost invariants and a mathematical model.
- **Floats:**
  - Arithmetic on `f64` requires proving the result is not NaN. `MaybeNan<f64>` opts out.
  - `f64::sqrt` has an exact contract. `exp_nearest`, `ln_nearest` and `cbrt_nearest` are proved correctly rounded. `powf` is proved within one part in 2^56 of the true value.
  - There are lemma libraries on rounding error that treat a float's value as a rational.
  - The default tactic "knows no float laws", so float proofs are manual and lemma-by-lemma.
- **Integers:** `u128` exists; `isqrt` is proved with `result² ≤ n < (result+1)²`; checked and saturating arithmetic have exact contracts; `omega` and `grind` automate linear integer goals.
- I found no big-integer or rational runtime type in `core`, `alloc` or `std` by grep (not an exhaustive audit).
- **Limits of a verdict:**
  - A build with `proved = False` or `--unproved` guarantees nothing, even for safe code.
  - A proved crate cannot depend on an unproved one.
  - A library's theorems "count only once a proved program uses them".
  - Contracts must be reviewed by a human; a contract "can be too weak and still prove".
  - The trusted base includes the new AnTT kernel and the front end, which is known to miscompile some programs.

### 4.2 What can be stated and proved **[INF]**

- No overflow, division by zero, out-of-range cast or out-of-bounds read anywhere in the diagnosis arithmetic, for all inputs in stated ranges. This is real value: the code multiplies byte counts by microseconds and squares rates.
- Estimator code equals its mathematical specification exactly, when written in integer or rational arithmetic.
- Output bounds (a loss fraction is at most 1; a confidence label is one of a fixed set).
- Token-bucket invariants: tokens never exceed the burst size, and bytes passed in any window never exceed b + r·t.
- **Verdict soundness relative to its definition:** "if the tool prints `policer, high confidence`, then criteria T1–T5 as written in `specs/` all held on the recorded data, and sample counts met the minimums". This is the most useful theorem for users, because it makes the spec file the complete definition of each verdict.
- Units safety via newtypes with invariants (for example, a rate type bounded so that later products fit in `u128`). Rattle has no built-in units system; this is the Rust newtype pattern plus proved invariants.

### 4.3 What proofs cannot give

- They do not make the inference true. "Criteria held" is proved; "there is a policer" is a statistical claim about the network that depends on the model fitting reality.
- They do not validate thresholds (2 points, 1.3×, 15 losses). Those come from the literature and the test matrix.
- They say nothing about timing accuracy, kernel behaviour or the meaning of `tcp_info` fields.
- Float-heavy statistics (p-values, chi-square tails) are provable only with substantial manual effort. The practical route is integer arithmetic with tabulated critical values; for example, compare D²·n·m against c²·(n+m) for KS rather than taking a square root.

### 4.4 Practical structure **[INF from the docs]**

rattcp must stay unproved while `src/sys.rs` calls `setsockopt_*` wrappers outside their contracts **[LOCAL: comment at `src/sys.rs` ~line 219, `BUILD.bazel`]**. So:

- Put the diagnosis maths in a separate `.rt` library crate with `#![total]` and `#![targets("x86_64-linux")]`, built and proved with Bazel.
- Give that crate proved `#[test]` functions, and ideally a small proved offline analyser binary that reads a recorded trace on stdin and prints the verdict. That is a fully verified program on the analysis path.
- The live rattcp binary links the same crate unproved. Its verdicts then rest on the proved crate's source being the same, not on a theorem about the rattcp executable.

### 4.5 First candidates for real contracts

1. **`delta_u32(prev, cur) -> u32`** for wrapping kernel counters. Property: result = (cur − prev) mod 2^32, and equals the true increase when it is below 2^32. Relevant because `data_segs_out` and `delivered` are u32 and wrap in about 83 minutes at 10 Gbit/s, while `-T` allows 86,400 s.
2. **`fraction_ppm(part, whole) -> u32`** for loss and time fractions. Property: result = floor(10^6 · part / whole) when whole > 0, 0 otherwise; result ≤ 10^6 when part ≤ whole; no overflow.
3. **`bucket_step(tokens, burst, rate, dt_us, size) -> (tokens', passed)`**. Properties: tokens' ≤ burst; passed implies tokens' = refilled − size. Plus a lemma by induction: over any packet list, bytes passed ≤ burst + rate·T. This is the model every fit is tested against.
4. **`mathis_rate(mss, rtt_us, events, packets) -> u64`** using `u128` and `isqrt`. Property: result is the exact floor of the Mathis formula with C² = 3/2; no overflow for stated ranges; non-increasing in RTT and in events.
5. **`max_residual(samples, slope, intercept) -> u64`**. Property: result is at least every |Dᵢ − (a + r·tᵢ)| and equals one of them. This underpins the soundness theorem for the T3 linearity test.

A sixth, cheap one: the `tcp_info` byte decoders (`u32_at`, `u64_at`), proving every read is inside the `filled` length.

## 5. Proposal: `rattcp --diagnose`

### 5.1 Extra data to sample

- **Per TCP stream, sender side:** `ca_state`, `rtt`, `rttvar`, `min_rtt`, `snd_cwnd`, `snd_ssthresh`, `snd_wnd`, `total_retrans`, `bytes_retrans`, `bytes_sent`, `bytes_acked`, `data_segs_out`, `delivered`, `dsack_dups`, `reord_seen`, `pacing_rate`, `max_pacing_rate`, `delivery_rate` and its app-limited bit, `busy_time`, `rwnd_limited`, `sndbuf_limited`, `notsent_bytes`, `total_rto`.
- **Per TCP stream, receiver side:** `rcv_space`, `rcv_wnd`, `rcv_ooopack`, `bytes_received`.
- **Interval:** 20 ms in diagnose mode. The current tick is 50–200 ms **[LOCAL: `tick_secs` in `src/monitor.rs`]**. Keep the raw series in memory; at 50 Hz for a minute it is small.
- **UDP receiver:** per-packet sequence, send time and receive time, reduced to 10 ms bins (bytes, packets, lost, delay min/median/max) plus first-loss time and bytes per train.

### 5.2 Phases (about 50 s)

| Phase | Duration | Purpose |
|---|---|---|
| P0 baseline | 2 s | Low-rate UDP (about 100 packets/s): baseline delay spread and loss. |
| P1 TCP bulk | 10 s | One stream, CUBIC: attribution (1.3), model check (1.4), plateau r0, passive check T7. |
| P2 UDP steps | 3 s idle, then 6 × 2.5 s | 0.5, 0.8, 0.95, 1.25, 1.5, 2.0 × r0, contiguous: T1, T2, T3, T5, T6. |
| P3 burst | 2 s idle + 3 s, 8 s idle + 3 s | Trains at 2 × r̂: T4 burst estimate with saturation check. |
| P4 parallel | 5 s | N TCP streams: per-flow versus aggregate. |

Rules:
- If P1 finds the flow window-, buffer-, app- or CPU-limited, say so, recommend the fix (for example a `-w` value from the BDP), and skip P2–P4 unless `--diagnose-max-rate` is given.
- Over-rate UDP is deliberately unfriendly. Cap it with `--diagnose-max-rate`, require the server to opt in, and document that it is for networks the user is authorised to test.
- Direction matters; a reverse run (`-r`) is a separate diagnosis.

### 5.3 Verdicts and wording

Confidence qualifiers: **high** (all applicable tests pass, repeats agree, UDP matches TCP), **moderate** (one test inconclusive), **consistent with** (passive only or thin data), **inconclusive**.

```
Diagnosis (client -> server, 1 stream, cubic, 48.2 s)
  Limit attribution: network/congestion-control 97%, receiver window 2%, send buffer 0%, application 1%
  Verdict: RATE POLICER-LIKE LIMIT  (high confidence)
    Enforced rate   49.8 Mbit/s  (95% interval 49.5-50.1)
    Burst allowance ~510 kB      (saturated: 2 s and 8 s idle agree within 4%)
    Evidence: delivered rate flat across 1.25x-2.0x offered load (slope 0.00, interval -0.02..0.02);
              loss matched 1 - rate/offered within 1.1 points at every step;
              one-way delay rose 0.3 ms under overload (baseline spread 0.4 ms);
              TCP: 14.2% of segments retransmitted, RTT 21.0 ms vs minimum 20.4 ms.
  Not determined: where on the path the limit is, or whether it is intentional.
  Scope: measured on UDP port 5101 and one TCP flow; other traffic classes may differ.
```

Other verdict headlines, each followed by the same evidence block:

- `RATE-LIMITED QUEUE (shaper-like, or a slower link) (high confidence)` — "Rate 50.0 Mbit/s; queueing delay rose to 198 ms under overload (about 1.2 MB of buffer). An endpoint cannot tell a configured shaper from a slower physical link."
- `RECEIVER WINDOW LIMITED (high confidence)` — "Window 256 kB at 40 ms RTT allows at most 51 Mbit/s; measured 49 Mbit/s. Try -w 4m."
- `SEND BUFFER LIMITED`, `APPLICATION / HOST LIMITED (CPU 99% of one core)`, `LOCALLY PACED`.
- `CONGESTION (shared bottleneck) (moderate confidence)` — "Delivered rate rose with offered rate; delay rose before loss."
- `LOSS-LIMITED, CONSISTENT WITH RANDOM LOSS` — "Measured rate is 0.9x the Mathis prediction for 23 loss events; loss pattern not distinguishable from independent."
- `SHALLOW-BUFFER BOTTLENECK OR SMALL-BURST POLICER (these cannot be told apart)`.
- `VARIABLE-RATE LINK (e.g. wireless)`.
- `NO NETWORK LIMIT FOUND UP TO x Mbit/s` — "A policer with a burst above y MB would not have been exhausted by this test."
- `INCONCLUSIVE` — with the reason (too few loss events, UDP and TCP disagree, repeats disagree).

### 5.4 Protocol changes **[LOCAL: `src/proto.rs`, `src/worker.rs`, README "Control protocol"]**

Current state: version 1; unknown request keys are ignored; the server replies `OK <port>` and a single `RESULT` line of totals; lines are capped at 1024 bytes.

Needed:
1. **Capability signal.** A new request key `diag=1` is silently ignored by old servers, so the server must confirm, for example `OK 5101 diag=1`. I have not checked whether today's client tolerates extra text after the port; if it does not, bump the protocol version instead.
2. **Sample return.** Per-bin UDP receiver records and, for reverse tests, the sender-side `tcp_info` series live on the server. Add `SAMPLE ...` lines before `RESULT`, sent only when `diag=1` was requested.
3. **Rate schedule for reverse tests.** When the server sends, it needs the step schedule: a key such as `sched=25m:2.5,40m:2.5,...`. For client-sends tests no change is needed.
4. **Step marking.** The UDP header has two zero bytes (`buffer[2]`, `buffer[3]`) that can carry a step id, so bins can be assigned without relying on timing.
5. **Consent and cap.** A server flag to allow over-rate probing, with a maximum rate; the server answers `ERR` otherwise.

Phases P1, P2+P3 and P4 can run as separate sequential tests over the existing one-test-per-control-connection design. P2 and P3 must each stay within one test so the bucket state is continuous.

### 5.5 Test plan with ground truth (not executed)

Topology: three namespaces, client — router — server, joined by veth pairs. Needs root. Disable offloads so `tc` sees real packets: `ethtool -K <veth> tso off gso off gro off` on every veth. Put a fixed delay on one router interface (`netem delay 10ms`) and the limiter on the other.

| Case | Router configuration (sketch) | Expected verdict |
|---|---|---|
| Unlimited | delay only | No network limit found |
| Policer | `tc qdisc add dev R-in handle ffff: ingress; tc filter add dev R-in parent ffff: matchall action police rate 50mbit burst 500k conform-exceed drop` | Policer-like, r within 3%, burst within 20% |
| Policer, small burst | same, `burst 16k` | Shallow-buffer / small-burst policer |
| Policer, huge burst | same, `burst 200m` | No limit found, with the burst caveat |
| Shaper | `tc qdisc add dev R-out root tbf rate 50mbit burst 64k latency 200ms` | Rate-limited queue, delay about 200 ms |
| Shallow shaper | `tbf rate 50mbit burst 16k limit 15k` | Shallow-buffer / small-burst policer |
| Shaper with AQM | `tbf` with `fq_codel` child | Rate-limited queue (moderate) |
| Random loss | `netem delay 10ms loss 0.1%` | Loss-limited, consistent with random loss |
| Burst loss | `netem loss gemodel ...` | Loss-limited; Mathis check flagged unreliable |
| Cross traffic | a second flow through an unshaped 100 Mbit/s `netem rate` hop | Congestion |
| Variable link | script changing `tbf rate` every 200 ms | Variable-rate link |
| Shaper then policer | `tbf 40mbit` upstream of `police 50mbit` | Rate-limited queue at 40 |
| Aggregate versus per-flow | one policer for all flows; then one per flow by port | Correct per-flow/aggregate call |
| Receiver-limited | `-w 64k` with 40 ms delay | Receiver window limited |
| BBR | `modprobe tcp_bbr`, `-C bbr` against the policer | TCP phase labelled BBR; UDP phase still finds the policer |
| Loopback | none | Host limited; no model applied |

Acceptance criteria:
- 20 runs per case.
- Zero wrong verdicts at "high confidence".
- At least 90% correct at any confidence for the policer and shaper cases.
- Rate within 3% and burst within 20% of the configured values.

The `tc police` and `tbf` parameters above are from memory of the man pages; check them (especially `mtu` and minimum `burst`) when building the harness.

## Open items and caveats

- Sub-agent findings marked [SRC] were verified by them against opened sources; I did not re-open the papers. Their stated gaps: PFTK's full Eq. 31; the ShaperProbe technical report (minimum points each side of the shift, capacity estimation); Cisco wording (fetched through a summariser); ToN journal versions of the dispersion and Pathload papers; BBR in kernels after 6.12.
- "BBRv2/v3 dropped policer detection" rests on its absence from the code and the draft, not an author statement.
- The thresholds in 2.4 and the wording in 5.3 are my proposals and need calibrating against the test matrix.
- I did not check whether the rattcp client accepts trailing fields on the `OK` line.

## Calibration notes (implementation, 2026-12-20)

What `rattcp --diagnose` does differently from the proposal above, and why. The
only ground truth so far is `tools/diagtest` (Linux `tc` in network namespaces on
one host); nothing here has been calibrated against real network equipment.

**Thresholds as built** (constants at the top of `src/diag.rs`):

| Test | Proposal | As built | Why |
|---|---|---|---|
| Attribution | dominant at 0.5 | same | |
| Host limit | "CPU near 100%" | 85% of a core on either host, or RTT under 500 us with no loss above 1 Gbit/s | The second catches loopback and veth paths where neither side quite saturates. |
| "Limited" step | not defined | delivered below 95% of offered | Needed to decide which steps the tests run over. |
| T1 slope | bootstrap interval includes 0, excludes 0.1 | least-squares slope of 100 ms delivered rate on offered rate, interval of two standard errors; flat if the upper end is below 0.1 or the slope is within 0.05 of 0; also requires the 100 ms rates to vary by under 12% | No bootstrap: the closed form is enough at 25 points a step and costs nothing. The 12% is the proposal's "10-15%" variable-link figure. |
| T2 loss | within 2 points | same, over the clamped region only (from the first loss) | Before the first loss a policer is still spending its burst, which is not the steady state the formula describes. |
| T3 linearity | residual against a baseline band | residual reported in datagrams; not used as a gate | On the test bed a tbf shaper's residual is tens of datagrams (it releases in bursts), a policer's about one; a single threshold would have been tuned to one host. Reported as evidence only. |
| T4 burst | agree => saturated | agree within 20% (or 8 kB) | |
| T4 "has a burst" | not defined | at least 32 kB and at least 5 ms at the enforced rate | Below that it is called shallow, as the proposal's indistinguishability argument requires. |
| T5 queueing | max(5 ms, 3 x baseline MAD), and the delay ramps at (offered - rate)/rate | max(5 ms, 3 x baseline MAD) only; delay taken from the last step | The ramp is over within one 2.5 s step for realistic queues, so the plateau is what is measured. The ramp slope is not checked. |
| T6 dispersion | chi-square test | computed for the fastest step and printed; not used as a gate | It separates a limiter from random loss, which T1/T2 already do. |
| T7 passive | supporting only | same; straightness within 5% of the bytes moved | |
| Loss model | 10 events | same; "consistent" when measured is 0.4 to 2.5 times the larger of Mathis and CUBIC | PFTK is not implemented (timeouts are counted and printed instead). |

**Rules added during calibration:**

1. *Second, higher probe.* If TCP is retransmitting (0.1% or more) but nothing
   limited the first probe, a second runs at 3, 4.2 and 6 times the TCP rate.
   TCP under a small-burst policer sat at 35-40% of the policed rate on the test
   bed, so twice its rate never reached the ceiling.
2. *Shared bottleneck by standing queue.* A flat ceiling with 5 ms or more of
   delay already present at sub-ceiling rates, and one TCP flow reaching under
   60% of the ceiling, is called congestion. The proposal's T1 (delivered rises
   with offered) did not fire against two competing TCP flows: unresponsive UDP
   pushes them off the link, so delivered rate is flat at capacity.
   When the probe never reaches the capacity at all (TCP squeezed to a tenth of
   the link), the same standing queue plus a TCP round-trip time 15% or more
   above its minimum gives congestion at "consistent" confidence, with no rate.
3. *Loss without a ceiling.* If the probe itself loses 0.1% or more at rates the
   path otherwise carries and TCP is retransmitting, the verdict is loss-limited
   even when the models do not fit (bursty loss, timeouts). Loss taking the same
   share at every offered rate (within 2 points) is called loss, not congestion.
4. *Order of phases.* The baseline UDP probe runs first, so that an older
   server is found by a probe it can abandon at once.

**Not built:** reverse-direction diagnosis and the `sched=` key (5.4 item 3);
receiver-side TCP_INFO (5.1); a server-side rate cap (the server has an on/off
switch only); PFTK; bootstrap intervals; the changepoint tests of T4; repeats of
the over-rate steps. `rttvar`, `snd_ssthresh`, `delivered`, `reord_seen` and
the app-limited bit are not read, because no test uses them.

**Found wrong or different in the proposal:**

- 5.4 item 1: today's client does *not* tolerate text after the port, so the
  confirmation is sent only in reply to a request carrying `diag=1`. No version
  bump was needed.
- 5.5: `tc police` needs `mtu` above the packet size or it drops everything;
  the harness uses `mtu 2k`. `tbf` counts the Ethernet header, so `tbf rate
  50mbit` passes 49.44 Mbit/s of IP packets at 1200-byte payloads.
- 2.4 T1 against cross traffic: see rule 2.
- Rates are reported at the IP layer; the proposal did not say which layer.

## Sources

**Policing and shaping**
- Flach et al., "An Internet-Wide Analysis of Traffic Policing", SIGCOMM 2016: https://research.google.com/pubs/archive/45411.pdf
- Detector code: https://github.com/USC-NSL/policing-detection
- Cheng and Cardwell, "Traffic Policing in the Internet", IETF 97 maprg: https://www.ietf.org/proceedings/97/slides/slides-97-maprg-traffic-policing-in-the-internet-yuchung-cheng-and-neal-cardwell-00.pdf
- Kanuparthy and Dovrolis, "ShaperProbe", IMC 2011: https://faculty.cc.gatech.edu/~dovrolis/Papers/shaperprobe-IMC11.pdf
- Kanuparthy and Dovrolis, "DiffProbe", INFOCOM 2010: https://kanuparthy.wordpress.com/wp-content/uploads/2016/05/diffprobe-infocom10.pdf
- Dischinger et al., "Glasnost", NSDI 2010: https://www.usenix.org/legacy/event/nsdi10/tech/full_papers/dischinger.pdf
- Li et al., "A Large-Scale Analysis of Deployed Traffic Differentiation Practices" (Wehe), SIGCOMM 2019: https://people.cs.umass.edu/~phillipa/papers/Differentiation-SIGCOMM.pdf
- Shmeis et al., "Localizing Traffic Differentiation" (WeHeY), IMC 2023: https://infoscience.epfl.ch/server/api/core/bitstreams/55d03ece-4757-46c6-96d0-3bb1954820ea/content
- Sundaresan et al., "TCP Congestion Signatures", IMC 2017: https://www.caida.org/catalog/papers/2017_tcp_congestion_signatures/tcp_congestion_signatures.pdf
- Lakshminarayanan et al., "Bandwidth Estimation in Broadband Access Networks", IMC 2004: https://www.microsoft.com/en-us/research/wp-content/uploads/2016/07/imc2004.pdf
- Dovrolis et al., "What do packet dispersion techniques measure?", INFOCOM 2001: https://www-old.caida.org/publications/papers/2001/consti/consti.pdf
- Jain and Dovrolis, Pathload, SIGCOMM 2002: https://conferences.sigcomm.org/sigcomm/2002/papers/e2ebw.pdf
- M-Lab ndt7 specification: https://github.com/m-lab/ndt-server/blob/main/spec/ndt7-protocol.md
- RFC 2475: https://www.rfc-editor.org/rfc/rfc2475 ; RFC 2697: https://www.rfc-editor.org/rfc/rfc2697 ; RFC 2698: https://www.rfc-editor.org/rfc/rfc2698
- Cisco, policing versus shaping: https://www.cisco.com/c/en/us/support/docs/quality-of-service-qos/qos-policing/19645-policevsshape.html
- Juniper, policer overview: https://www.juniper.net/documentation/us/en/software/junos/routing-policy/topics/concept/policer-overview.html

**Throughput models and TCP**
- Mathis et al., 1997: https://cseweb.ucsd.edu/classes/wi01/cse222/papers/mathis-tcpmodel-ccr97.pdf
- Padhye et al., 1998: https://conferences.sigcomm.org/sigcomm/1998/tp/paper25.pdf
- RFC 5348: https://www.rfc-editor.org/rfc/rfc5348.txt ; RFC 9438: https://www.rfc-editor.org/rfc/rfc9438.txt ; RFC 8312: https://www.rfc-editor.org/rfc/rfc8312.txt
- RFC 6349: https://www.rfc-editor.org/rfc/rfc6349.txt ; RFC 7323: https://www.rfc-editor.org/rfc/rfc7323.txt ; RFC 6534: https://www.rfc-editor.org/rfc/rfc6534.txt
- Cardwell et al., "BBR: Congestion-Based Congestion Control", ACM Queue 2016: https://queue.acm.org/detail.cfm?id=3022184 (read via web.archive.org)
- BBR draft: https://datatracker.ietf.org/doc/draft-ietf-ccwg-bbr/

**Linux kernel**
- Commits (hashes in the sub-agent's notes, e.g. `efd90174167530` for the limit timers, `eb8329e0a04d` for delivery rate): https://github.com/torvalds/linux/commit/<hash>
- Source at v6.12 (`net/ipv4/tcp.c`, `tcp_rate.c`, `tcp_bbr.c`, `tcp_cubic.c`): https://raw.githubusercontent.com/torvalds/linux/v6.12/
- socket(7): https://man7.org/linux/man-pages/man7/socket.7.html

**Local files read**
- ~/rattcp/src/sys.rs, ~/rattcp/src/model.rs, ~/rattcp/src/proto.rs, ~/rattcp/src/worker.rs, ~/rattcp/src/monitor.rs, ~/rattcp/README.md, ~/rattcp/BUILD.bazel, ~/rattcp/build.sh
- ~/work/rattle-src/upstream/skills/rattle/SKILL.md and ~/work/rattle-src/upstream/skills/rattle/references/lemmas.md
- ~/work/rattle-src/upstream/rattle/docs/GUIDE.md, REFERENCE.md, THREAT_MODEL.md, THREAT_MODEL_DETAILS.md (searched, not read whole)
- ~/work/rattle-src/upstream/rattle/library/core/src/num.rt, num/unsigned/roots.rt, num/elementary/, and ~/work/rattle-src/upstream/rattle/library/std/src/os/linux.rt
- /usr/include/linux/tcp.h, /usr/include/linux/inet_diag.h
