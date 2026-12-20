//! The mathematics of `--diagnose`: pure functions from recorded numbers to a verdict.
//!
//! Nothing here opens a socket, reads a clock or prints. `diagnose.rs` gathers the
//! numbers (TCP_INFO samples, per-bin UDP arrivals) and calls in; `selftest.rs` feeds
//! the same functions synthetic traffic. docs/diagnosis-design.md has the derivations.
//!
//! In Rattle an overflow, a division by zero, a bad index or an out-of-range cast
//! aborts the process, so: counters are subtracted with `saturating_sub` (or
//! `delta_u32` for the kernel's wrapping 32-bit ones), every divisor is checked, slices
//! are read with `get`, and floats go through `f2u` before becoming integers.

use std::fmt::Write as _;

use crate::units::{fmt_bytes, fmt_micros, fmt_rate};

/// The width of one receiver bin, in microseconds.
pub const BIN_US: u64 = 10_000;
/// Bins per rate window (100 ms).
const WINDOW_BINS: u64 = 10;
/// The most bins a receiver keeps for one probe (200 s of traffic).
pub const MAX_BINS: usize = 20_000;
/// Delay samples kept per bin, for its median.
const BIN_SAMPLES: usize = 32;

// ---- thresholds (docs/diagnosis-design.md 2.4 and its calibration notes) ----
/// A limit is "dominant" from this share of the time (1.3).
const DOMINANT_PPM: u64 = 500_000;
const CONTRIBUTING_PPM: u64 = 100_000;
/// A host at or above this share of one core is taken to be the limit.
pub const HOST_CPU_PCT: f64 = 85.0;
/// A probe step counts as limited when less than this share of it arrived.
const LIMITED_SHARE: f64 = 0.95;
/// T1: delivered rate may rise by at most this much per unit of offered rate.
const FLAT_SLOPE: f64 = 0.1;
/// T1/variable link: the most that 100 ms rates may vary (sd / mean) under a limiter.
const FLAT_CV: f64 = 0.12;
/// T2: measured and predicted loss must agree this closely.
const LOSS_MATCH: f64 = 0.02;
/// T5: queueing delay must exceed this (and 3x the baseline spread) to count.
const QUEUE_US: u64 = 5_000;
/// A probe that loses this share at rates the path otherwise carries is on a lossy path.
const LOSSY: f64 = 0.001;
/// A dedicated ceiling lets one TCP flow reach at least this share of it.
const TCP_SHARE: f64 = 0.6;
/// Loss-model check: fewer loss events than this cannot test a model (1.4).
const MIN_EVENTS: u64 = 10;
/// T7: fewer retransmitted segments than this cannot show policing (Flach et al.).
const MIN_RETRANS: u64 = 15;
/// T6: windows needed, and packets per window.
const T6_WINDOWS: usize = 50;
const T6_PACKETS: u64 = 100;

/// One step of a UDP probe: `rate_bps` of payload for `micros`. Rate 0 is silence.
#[derive(Clone, Copy, Debug)]
pub struct Step {
    pub rate_bps: u64,
    pub micros: u64,
}

/// What the sender did in one step.
#[derive(Clone, Copy, Debug)]
pub struct StepSent {
    pub id: u32,
    pub rate_bps: u64,
    pub packets: u64,
    pub bytes: u64,
    pub micros: u64,
}

/// What the receiver saw of one step. Times are microseconds since its first datagram.
#[derive(Clone, Copy, Debug)]
pub struct StepRecv {
    pub id: u32,
    pub packets: u64,
    pub bytes: u64,
    pub first_us: u64,
    pub last_us: u64,
    /// Datagrams seen to be missing (sequence gaps) within the step.
    pub lost: u64,
    /// Bytes received, and time since the step's first datagram, when the first gap showed.
    pub fl_bytes: u64,
    pub fl_us: u64,
}

/// One 10 ms bin of arrivals. Delays are microseconds above the probe's smallest transit time.
#[derive(Clone, Copy, Debug)]
pub struct Bin {
    pub step: u32,
    pub index: u64,
    pub bytes: u64,
    pub packets: u64,
    pub lost: u64,
    pub dmin: u64,
    pub dmed: u64,
    pub dmax: u64,
}

/// One reading of `struct tcp_info` on the sending side. Counters are cumulative.
#[derive(Clone, Copy, Debug)]
pub struct TcpSample {
    pub t_us: u64,
    /// How many bytes of the structure the kernel filled in.
    pub filled: u64,
    pub ca_state: u64,
    pub rtt_us: u64,
    pub min_rtt_us: u64,
    pub cwnd: u64,
    pub mss: u64,
    pub snd_wnd: u64,
    /// 32-bit in the kernel: use `delta_u32`.
    pub total_retrans: u64,
    pub data_segs_out: u64,
    pub total_rto: u64,
    pub bytes_acked: u64,
    pub bytes_retrans: u64,
    pub dsack_dups: u64,
    pub pacing_rate: u64,
    pub max_pacing_rate: u64,
    pub delivery_rate: u64,
    pub busy_us: u64,
    pub rwnd_us: u64,
    pub sndbuf_us: u64,
    pub notsent: u64,
}

impl TcpSample {
    pub fn new() -> TcpSample {
        TcpSample {
            t_us: 0,
            filled: 0,
            ca_state: 0,
            rtt_us: 0,
            min_rtt_us: 0,
            cwnd: 0,
            mss: 0,
            snd_wnd: 0,
            total_retrans: 0,
            data_segs_out: 0,
            total_rto: 0,
            bytes_acked: 0,
            bytes_retrans: 0,
            dsack_dups: 0,
            pacing_rate: 0,
            max_pacing_rate: 0,
            delivery_rate: 0,
            busy_us: 0,
            rwnd_us: 0,
            sndbuf_us: 0,
            notsent: 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Small total helpers
// ---------------------------------------------------------------------------

/// A float as a `u64`: NaN, negatives and infinities are 0, anything too large is the maximum.
pub fn f2u(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        0
    } else if value >= 1.8e19 {
        u64::MAX
    } else {
        value as u64
    }
}

/// `a / b`, or 0 when that is not a finite number.
fn div(a: f64, b: f64) -> f64 {
    if b > 0.0 && a.is_finite() && b.is_finite() {
        let q = a / b;
        if q.is_finite() { q } else { 0.0 }
    } else {
        0.0
    }
}

fn abs(value: f64) -> f64 {
    if value < 0.0 { value * -1.0 } else { value }
}

/// The increase of a kernel counter that is 32 bits wide and wraps (design 4.5, item 1).
pub fn delta_u32(previous: u64, current: u64) -> u64 {
    current.wrapping_sub(previous) & 0xffff_ffff
}

/// `floor(1e6 * part / whole)`, capped at 1e6; 0 when `whole` is 0 (design 4.5, item 2).
pub fn fraction_ppm(part: u64, whole: u64) -> u64 {
    if whole == 0 {
        return 0;
    }
    let scaled = (part as u128).saturating_mul(1_000_000) / (whole as u128);
    if scaled > 1_000_000 { 1_000_000 } else { scaled as u64 }
}

/// The integer square root: the largest `r` with `r * r <= n`.
pub fn isqrt(n: u128) -> u128 {
    if n < 2 {
        return n;
    }
    // Newton's iteration from above: it only ever decreases until it lands.
    let mut x: u128 = 1u128 << 64;
    if n < x {
        x = n;
    }
    loop {
        let y = (x + n / x) / 2;
        if y >= x {
            return x;
        }
        x = y;
    }
}

/// The median of `values` (which it sorts); 0 if empty.
fn median(values: &mut Vec<u64>) -> u64 {
    values.as_mut_slice().sort_unstable();
    match values.get(values.len() / 2) {
        Some(value) => *value,
        None => 0,
    }
}

/// The value below which `tenths`/10 of `values` lie (which it sorts); 0 if empty.
fn decile(values: &mut Vec<u64>, tenths: usize) -> u64 {
    values.as_mut_slice().sort_unstable();
    let at = values.len().saturating_mul(tenths) / 10;
    let at = if at >= values.len() { values.len().saturating_sub(1) } else { at };
    match values.get(at) {
        Some(value) => *value,
        None => 0,
    }
}

/// Mean and standard deviation; (0, 0) if empty.
fn mean_sd(values: &[f64]) -> (f64, f64) {
    let n = values.len();
    if n == 0 {
        return (0.0, 0.0);
    }
    let mut sum = 0.0;
    for value in values.iter() {
        sum += *value;
    }
    let mean = sum / (n as f64);
    if n < 2 {
        return (mean, 0.0);
    }
    let mut squares = 0.0;
    for value in values.iter() {
        let d = *value - mean;
        squares += d * d;
    }
    let variance = squares / ((n - 1) as f64);
    (mean, if variance > 0.0 { variance.sqrt() } else { 0.0 })
}

/// A least-squares line through the points.
#[derive(Clone, Copy, Debug)]
pub struct Fit {
    pub slope: f64,
    pub intercept: f64,
    /// The standard error of the slope.
    pub slope_se: f64,
    /// The largest distance of any point from the line.
    pub max_residual: f64,
}

/// Fits `y = intercept + slope * x`. None with fewer than 3 points or no spread in `x`.
pub fn linear_fit(xs: &[f64], ys: &[f64]) -> Option<Fit> {
    let n = if xs.len() < ys.len() { xs.len() } else { ys.len() };
    if n < 3 {
        return None;
    }
    let count = n as f64;
    let (mut sx, mut sy) = (0.0, 0.0);
    let mut i = 0;
    while i < n {
        if let (Some(x), Some(y)) = (xs.get(i), ys.get(i)) {
            sx += *x;
            sy += *y;
        }
        i += 1;
    }
    let (mx, my) = (sx / count, sy / count);
    let (mut sxx, mut sxy) = (0.0, 0.0);
    let mut i = 0;
    while i < n {
        if let (Some(x), Some(y)) = (xs.get(i), ys.get(i)) {
            sxx += (*x - mx) * (*x - mx);
            sxy += (*x - mx) * (*y - my);
        }
        i += 1;
    }
    if !(sxx > 0.0) || !sxx.is_finite() || !sxy.is_finite() {
        return None;
    }
    let slope = sxy / sxx;
    let intercept = my - slope * mx;
    let mut squares = 0.0;
    let mut worst = 0.0;
    let mut i = 0;
    while i < n {
        if let (Some(x), Some(y)) = (xs.get(i), ys.get(i)) {
            let r = abs(*y - (intercept + slope * *x));
            squares += r * r;
            if r > worst {
                worst = r;
            }
        }
        i += 1;
    }
    let variance = squares / ((n - 2) as f64) / sxx;
    let slope_se = if variance > 0.0 && variance.is_finite() { variance.sqrt() } else { 0.0 };
    if !slope.is_finite() || !intercept.is_finite() {
        return None;
    }
    Some(Fit { slope, intercept, slope_se, max_residual: worst })
}

// ---------------------------------------------------------------------------
// Loss models (design 1.4)
// ---------------------------------------------------------------------------

/// Mathis et al.: rate = (MSS / RTT) * sqrt(3/2) / sqrt(p), with p = events / packets.
/// Bits per second, in integers; 0 if any input is 0.
pub fn mathis_bps(mss: u64, rtt_us: u64, events: u64, packets: u64) -> u64 {
    if mss == 0 || rtt_us == 0 || events == 0 || packets == 0 {
        return 0;
    }
    // sqrt(3 * packets / (2 * events)), scaled by 1e6.
    let inside = (packets as u128).saturating_mul(3_000_000_000_000) / ((events as u128) * 2);
    let root = isqrt(inside);
    // (mss * 8 bits) / (rtt_us / 1e6 s) * root / 1e6
    let bps = (mss as u128).saturating_mul(8).saturating_mul(root) / (rtt_us as u128);
    if bps > u64::MAX as u128 { u64::MAX } else { bps as u64 }
}

/// CUBIC (RFC 9438): average window = 1.054 * (RTT / p)^0.75 segments.
/// Bits per second; 0 if any input is 0.
pub fn cubic_bps(mss: u64, rtt_us: u64, events: u64, packets: u64) -> u64 {
    if mss == 0 || rtt_us == 0 || events == 0 || packets == 0 {
        return 0;
    }
    let rtt = (rtt_us as f64) / 1.0e6;
    let p = (events as f64) / (packets as f64);
    let ratio = div(rtt, p);
    if !(ratio > 0.0) {
        return 0;
    }
    let window = 1.054 * ratio.powf(0.75);
    f2u(div(window * (mss as f64) * 8.0, rtt))
}

/// What a loss-based sender would manage at this loss: Linux CUBIC uses the larger of
/// its own curve and the Reno-like one.
pub fn model_bps(mss: u64, rtt_us: u64, events: u64, packets: u64) -> u64 {
    let reno = mathis_bps(mss, rtt_us, events, packets);
    let cubic = cubic_bps(mss, rtt_us, events, packets);
    if cubic > reno { cubic } else { reno }
}

// ---------------------------------------------------------------------------
// The token bucket (design 2.2), as a model to test against
// ---------------------------------------------------------------------------

/// One packet at a token-bucket policer: the bucket refills at `rate_bps` for `dt_us`,
/// up to `burst` bytes, and the packet passes if `size` tokens are there (design 4.5, item 3).
/// Returns the tokens left and whether it passed. Tokens never exceed `burst`.
pub fn bucket_step(tokens: u64, burst: u64, rate_bps: u64, dt_us: u64, size: u64) -> (u64, bool) {
    let refill = (rate_bps as u128).saturating_mul(dt_us as u128) / 8_000_000;
    let filled = (tokens as u128).saturating_add(refill);
    let filled = if filled > burst as u128 { burst } else { filled as u64 };
    if filled >= size { (filled - size, true) } else { (filled, false) }
}

// ---------------------------------------------------------------------------
// The receiver's collector: datagrams in, bins and step summaries out
// ---------------------------------------------------------------------------

struct OpenBin {
    step: u32,
    index: u64,
    bytes: u64,
    packets: u64,
    lost: u64,
    tmin: i64,
    tmax: i64,
    samples: Vec<i64>,
    stride: u64,
    count: u64,
}

struct RawBin {
    step: u32,
    index: u64,
    bytes: u64,
    packets: u64,
    lost: u64,
    tmin: i64,
    tmed: i64,
    tmax: i64,
}

/// Reduces a probe's datagrams to 10 ms bins and one summary per step.
pub struct Collector {
    origin: Option<u64>,
    seen: bool,
    highest: u64,
    min_transit: i64,
    open: Option<OpenBin>,
    bins: Vec<RawBin>,
    steps: Vec<StepRecv>,
}

impl Collector {
    pub fn new() -> Collector {
        Collector {
            origin: None,
            seen: false,
            highest: 0,
            min_transit: i64::MAX,
            open: None,
            bins: Vec::new(),
            steps: Vec::new(),
        }
    }

    /// Records one data datagram: its step, sequence number, arrival and send times
    /// (each on its own host's clock, in microseconds) and length.
    pub fn packet(&mut self, step: u32, sequence: u64, arrival_us: u64, sent_us: u64, length: u64) {
        let origin = match self.origin {
            Some(origin) => origin,
            None => {
                self.origin = Some(arrival_us);
                arrival_us
            }
        };
        let t = arrival_us.saturating_sub(origin);
        let index = t / BIN_US;
        let transit = (arrival_us as i64).wrapping_sub(sent_us as i64);
        if transit < self.min_transit {
            self.min_transit = transit;
        }

        // Datagrams missing just before this one. Late ones are not taken back out.
        let mut gap: u64 = 0;
        if self.seen {
            if sequence > self.highest {
                gap = sequence - self.highest - 1;
                self.highest = sequence;
            }
        } else {
            self.highest = sequence;
            self.seen = true;
        }
        if gap > 1_000_000_000 {
            gap = 0;
        }

        // A gap that shows at the first datagram of a new step is the old step's tail.
        let new_step = match self.steps.last() {
            Some(last) => last.id != step,
            None => true,
        };
        if new_step {
            if gap > 0 {
                if let Some(last) = self.steps.last_mut() {
                    if last.lost == 0 {
                        last.fl_bytes = last.bytes;
                        last.fl_us = last.last_us.saturating_sub(last.first_us);
                    }
                    last.lost = last.lost.saturating_add(gap);
                }
                if let Some(open) = self.open.as_mut() {
                    open.lost = open.lost.saturating_add(gap);
                }
                gap = 0;
            }
            if self.steps.len() < 4096 {
                self.steps.push(StepRecv { id: step, packets: 0, bytes: 0, first_us: t, last_us: t, lost: 0, fl_bytes: 0, fl_us: 0 });
            }
        }

        let same = match &self.open {
            Some(open) => open.step == step && open.index == index,
            None => false,
        };
        if !same {
            self.flush();
            self.open = Some(OpenBin {
                step,
                index,
                bytes: 0,
                packets: 0,
                lost: 0,
                tmin: transit,
                tmax: transit,
                samples: Vec::with_capacity(BIN_SAMPLES),
                stride: 1,
                count: 0,
            });
        }
        if let Some(open) = self.open.as_mut() {
            open.bytes = open.bytes.saturating_add(length);
            open.packets += 1;
            open.lost = open.lost.saturating_add(gap);
            if transit < open.tmin {
                open.tmin = transit;
            }
            if transit > open.tmax {
                open.tmax = transit;
            }
            // Keep an evenly spaced sample of the bin's delays: every `stride`th one,
            // thinning by half whenever the store is full.
            if open.stride > 0 && open.count % open.stride == 0 {
                if open.samples.len() >= BIN_SAMPLES {
                    let mut kept: Vec<i64> = Vec::with_capacity(BIN_SAMPLES);
                    let mut i = 0;
                    while i < open.samples.len() {
                        if let Some(value) = open.samples.get(i) {
                            kept.push(*value);
                        }
                        i += 2;
                    }
                    open.samples = kept;
                    open.stride = open.stride.saturating_mul(2);
                }
                if open.count % open.stride == 0 {
                    open.samples.push(transit);
                }
            }
            open.count += 1;
        }

        if let Some(last) = self.steps.last_mut() {
            if last.id == step {
                if gap > 0 {
                    if last.lost == 0 {
                        last.fl_bytes = last.bytes;
                        last.fl_us = t.saturating_sub(last.first_us);
                    }
                    last.lost = last.lost.saturating_add(gap);
                }
                last.bytes = last.bytes.saturating_add(length);
                last.packets += 1;
                last.last_us = t;
            }
        }
    }

    fn flush(&mut self) {
        if let Some(mut open) = self.open.take() {
            if self.bins.len() >= MAX_BINS {
                return;
            }
            open.samples.as_mut_slice().sort_unstable();
            let tmed = match open.samples.get(open.samples.len() / 2) {
                Some(value) => *value,
                None => open.tmin,
            };
            self.bins.push(RawBin {
                step: open.step,
                index: open.index,
                bytes: open.bytes,
                packets: open.packets,
                lost: open.lost,
                tmin: open.tmin,
                tmed,
                tmax: open.tmax,
            });
        }
    }

    /// The bins, with delays relative to the smallest transit time seen, and the steps.
    pub fn finish(mut self) -> (Vec<Bin>, Vec<StepRecv>) {
        self.flush();
        let base = self.min_transit;
        let mut bins: Vec<Bin> = Vec::with_capacity(self.bins.len());
        for raw in self.bins.iter() {
            bins.push(Bin {
                step: raw.step,
                index: raw.index,
                bytes: raw.bytes,
                packets: raw.packets,
                lost: raw.lost,
                dmin: above(raw.tmin, base),
                dmed: above(raw.tmed, base),
                dmax: above(raw.tmax, base),
            });
        }
        (bins, self.steps)
    }
}

/// `value - base` as microseconds, 0 if that is negative.
fn above(value: i64, base: i64) -> u64 {
    let d = value.wrapping_sub(base);
    if d < 0 { 0 } else { d as u64 }
}

// ---------------------------------------------------------------------------
// The TCP phase: where the time went (design 1.3), losses (1.4), passive check (T7)
// ---------------------------------------------------------------------------

/// What one TCP stream's samples say.
#[derive(Clone, Debug)]
pub struct TcpFacts {
    pub samples: usize,
    pub span_us: u64,
    /// Whether the kernel reported its limit timers (Linux 4.10 and later).
    pub timers: bool,
    pub app_ppm: u64,
    pub rwnd_ppm: u64,
    pub sndbuf_ppm: u64,
    pub net_ppm: u64,
    pub rtt_us: u64,
    pub min_rtt_us: u64,
    pub mss: u64,
    /// The peer's advertised window as the sender saw it (median), bytes. 0 if unknown.
    pub snd_wnd: u64,
    pub segments: u64,
    pub retrans: u64,
    pub retrans_ppm: u64,
    pub timeouts: u64,
    pub loss_events: u64,
    /// The sender's own pacing cap in bits/s, if one is set.
    pub pacing_cap_bps: u64,
    /// T7: 1 the trace looks policed, 0 it does not, -1 too little loss to say.
    pub passive: i8,
}

/// Reads the facts out of one stream's samples (oldest first).
pub fn tcp_facts(samples: &[TcpSample]) -> TcpFacts {
    let mut facts = TcpFacts {
        samples: samples.len(),
        span_us: 0,
        timers: false,
        app_ppm: 0,
        rwnd_ppm: 0,
        sndbuf_ppm: 0,
        net_ppm: 0,
        rtt_us: 0,
        min_rtt_us: 0,
        mss: 0,
        snd_wnd: 0,
        segments: 0,
        retrans: 0,
        retrans_ppm: 0,
        timeouts: 0,
        loss_events: 0,
        pacing_cap_bps: 0,
        passive: -1,
    };
    let (first, last) = match (samples.first(), samples.last()) {
        (Some(first), Some(last)) => (first, last),
        _ => return facts,
    };
    facts.span_us = last.t_us.saturating_sub(first.t_us);
    facts.mss = last.mss;
    facts.segments = delta_u32(first.data_segs_out, last.data_segs_out);
    facts.retrans = delta_u32(first.total_retrans, last.total_retrans);
    facts.retrans_ppm = fraction_ppm(facts.retrans, facts.segments);
    facts.timeouts = last.total_rto.saturating_sub(first.total_rto) & 0xffff;

    // The limit timers: the kernel's own account of why it was not sending (1.2).
    // tcpi_sndbuf_limited ends at byte 192 of the structure.
    facts.timers = last.filled >= 192 && facts.span_us > 0;
    if facts.timers {
        let busy = last.busy_us.saturating_sub(first.busy_us);
        let rwnd = last.rwnd_us.saturating_sub(first.rwnd_us);
        let sndbuf = last.sndbuf_us.saturating_sub(first.sndbuf_us);
        let span = facts.span_us;
        let busy = if busy > span { span } else { busy };
        facts.rwnd_ppm = fraction_ppm(rwnd, span);
        facts.sndbuf_ppm = fraction_ppm(sndbuf, span);
        facts.app_ppm = 1_000_000 - fraction_ppm(busy, span);
        facts.net_ppm = fraction_ppm(busy.saturating_sub(rwnd).saturating_sub(sndbuf), span);
    }

    let mut rtts: Vec<u64> = Vec::with_capacity(samples.len());
    let mut windows: Vec<u64> = Vec::with_capacity(samples.len());
    let mut min_rtt: u64 = 0;
    for sample in samples.iter() {
        if sample.rtt_us > 0 {
            rtts.push(sample.rtt_us);
        }
        if sample.snd_wnd > 0 {
            windows.push(sample.snd_wnd);
        }
        if sample.min_rtt_us > 0 && sample.min_rtt_us < 0xffff_ffff && (min_rtt == 0 || sample.min_rtt_us < min_rtt) {
            min_rtt = sample.min_rtt_us;
        }
    }
    let p10 = decile(&mut rtts, 1);
    facts.rtt_us = median(&mut rtts);
    facts.min_rtt_us = if min_rtt > 0 { min_rtt } else { p10 };
    facts.snd_wnd = median(&mut windows);

    // The sender's own pacing cap (SO_MAX_PACING_RATE or a qdisc): all ones means none.
    if last.max_pacing_rate > 0 && last.max_pacing_rate < (1u64 << 62) {
        facts.pacing_cap_bps = last.max_pacing_rate.saturating_mul(8);
    }

    // Loss events: a sample in which new retransmissions appeared, not sooner than one
    // round trip (or two samples) after the last such.
    let gap = if facts.rtt_us > 40_000 { facts.rtt_us } else { 40_000 };
    let mut events: u64 = 0;
    let mut last_event: Option<u64> = None;
    let mut loss_times: Vec<u64> = Vec::new();
    let mut calm: u64 = 0;
    let limit = p10.saturating_mul(13) / 10;
    let mut previous = first;
    for sample in samples.iter() {
        if delta_u32(previous.total_retrans, sample.total_retrans) > 0 && sample.t_us > previous.t_us {
            let fresh = match last_event {
                Some(at) => sample.t_us.saturating_sub(at) >= gap,
                None => true,
            };
            if fresh {
                events += 1;
            }
            last_event = Some(sample.t_us);
            loss_times.push(sample.t_us);
            // T7: was the round-trip time still near its floor just before the loss?
            if previous.rtt_us <= limit {
                calm += 1;
            }
        }
        previous = sample;
    }
    facts.loss_events = events;

    // T7 (after Flach et al.): enough losses, delivery in a straight line between the
    // first and last of them, and no queue building before them.
    if facts.retrans >= MIN_RETRANS && loss_times.len() >= 3 {
        let (from, to) = match (loss_times.first(), loss_times.last()) {
            (Some(from), Some(to)) => (*from, *to),
            _ => (0, 0),
        };
        let mut xs: Vec<f64> = Vec::new();
        let mut ys: Vec<f64> = Vec::new();
        let mut low: u64 = 0;
        let mut high: u64 = 0;
        for sample in samples.iter() {
            if sample.t_us >= from && sample.t_us <= to {
                if xs.is_empty() {
                    low = sample.bytes_acked;
                }
                high = sample.bytes_acked;
                xs.push((sample.t_us.saturating_sub(from)) as f64);
                ys.push((sample.bytes_acked.saturating_sub(low)) as f64);
            }
        }
        let moved = high.saturating_sub(low) as f64;
        let straight = match linear_fit(xs.as_slice(), ys.as_slice()) {
            Some(fit) => moved > 0.0 && fit.max_residual <= 0.05 * moved,
            None => false,
        };
        let calm_share = fraction_ppm(calm, loss_times.len() as u64);
        facts.passive = if straight && calm_share >= 800_000 { 1 } else { 0 };
    }
    facts
}

// ---------------------------------------------------------------------------
// The UDP probe: per-step figures and tests T1, T2, T3, T5, T6 (design 2.4)
// ---------------------------------------------------------------------------

/// One step of a probe, as sent and as received.
#[derive(Clone, Debug)]
pub struct StepFacts {
    pub id: u32,
    pub target_bps: u64,
    /// IP-layer bits per second.
    pub offered_bps: f64,
    pub delivered_bps: f64,
    /// The share of datagrams that did not arrive, 0..1.
    pub loss: f64,
    pub sent: u64,
    pub received: u64,
    /// The median of the bins' median delays, microseconds.
    pub delay_us: u64,
    pub limited: bool,
}

/// What a stepped probe shows.
#[derive(Clone, Debug)]
pub struct ProbeFacts {
    pub steps: Vec<StepFacts>,
    /// How many of the last steps were limited (delivered less than offered).
    pub limited: usize,
    /// T3: the rate that got through while limited, IP-layer bits per second, with a 95% interval.
    pub rate_bps: f64,
    pub rate_low: f64,
    pub rate_high: f64,
    /// T3: the largest distance of cumulative arrivals from a straight line, in datagrams.
    pub residual_packets: f64,
    /// T1: the slope of delivered against offered rate, and its 95% interval. NaN-free.
    pub slope: f64,
    pub slope_low: f64,
    pub slope_high: f64,
    pub slope_tested: bool,
    /// Standard deviation over mean of the 100 ms delivered rates while limited.
    pub cv: f64,
    /// T2: the largest gap between measured loss and 1 - rate/offered, over the limited steps.
    pub loss_gap: f64,
    /// Loss in the steps that were not limited.
    pub base_loss: f64,
    /// T5: median delay while not limited, its spread, and the delay in the last limited step.
    pub base_delay_us: u64,
    pub base_spread_us: u64,
    pub top_delay_us: u64,
    /// T6: variance over mean of losses per ~100 datagrams; negative if not tested.
    pub dispersion: f64,
    pub loss_share: f64,
    /// The mean datagram, IP layer, bytes.
    pub packet_bytes: f64,
    /// The largest burst allowance these steps would have used up, bytes (0 if unknown).
    pub burst_ceiling: u64,
}

struct Range {
    low: u64,
    high: u64,
    any: bool,
}

/// Works the per-step figures and the tests out of a stepped probe.
/// `overhead` is the IP and UDP header bytes per datagram (28 for IPv4, 48 for IPv6).
pub fn probe_facts(sent: &[StepSent], received: &[StepRecv], bins: &[Bin], overhead: u64) -> ProbeFacts {
    let mut steps: Vec<StepFacts> = Vec::with_capacity(sent.len());
    let mut total_bytes: u64 = 0;
    let mut total_packets: u64 = 0;

    for step in sent.iter() {
        if step.rate_bps == 0 || step.packets == 0 || step.micros == 0 {
            continue;
        }
        let wire = step.bytes.saturating_add(step.packets.saturating_mul(overhead));
        let offered = div((wire as f64) * 8.0e6, step.micros as f64);
        let mut got_packets: u64 = 0;
        for seen in received.iter() {
            if seen.id == step.id {
                got_packets = got_packets.saturating_add(seen.packets);
            }
        }
        // By arrival time, leaving out the step's first and last bins, which are partial.
        let range = step_range(bins, step.id);
        let mut bytes: u64 = 0;
        let mut packets: u64 = 0;
        let mut delays: Vec<u64> = Vec::new();
        let mut slots: u64 = 0;
        if range.any && range.high > range.low + 1 {
            slots = range.high - range.low - 1;
            for bin in bins.iter() {
                if bin.step == step.id && bin.index > range.low && bin.index < range.high {
                    bytes = bytes.saturating_add(bin.bytes);
                    packets = packets.saturating_add(bin.packets);
                    delays.push(bin.dmed);
                }
            }
        }
        let delivered = if slots >= 5 {
            let wire = bytes.saturating_add(packets.saturating_mul(overhead));
            div((wire as f64) * 8.0e6, (slots.saturating_mul(BIN_US)) as f64)
        } else {
            // Too few bins to trim: everything that arrived, over the time it was sent in.
            let mut all: u64 = 0;
            for seen in received.iter() {
                if seen.id == step.id {
                    all = all.saturating_add(seen.bytes).saturating_add(seen.packets.saturating_mul(overhead));
                }
            }
            for bin in bins.iter() {
                if bin.step == step.id {
                    delays.push(bin.dmed);
                }
            }
            div((all as f64) * 8.0e6, step.micros as f64)
        };
        let loss = if got_packets >= step.packets { 0.0 } else { div((step.packets - got_packets) as f64, step.packets as f64) };
        total_bytes = total_bytes.saturating_add(step.bytes);
        total_packets = total_packets.saturating_add(step.packets);
        steps.push(StepFacts {
            id: step.id,
            target_bps: step.rate_bps,
            offered_bps: offered,
            delivered_bps: delivered,
            loss,
            sent: step.packets,
            received: got_packets,
            delay_us: median(&mut delays),
            limited: offered > 0.0 && delivered < LIMITED_SHARE * offered,
        });
    }

    // The limited steps that count are the ones at the end, where the rate was highest.
    let mut limited: usize = 0;
    let mut i = steps.len();
    while i > 0 {
        i -= 1;
        match steps.get(i) {
            Some(step) if step.limited => limited += 1,
            _ => break,
        }
    }
    let first_limited = steps.len() - limited;

    let packet_bytes = if total_packets > 0 { (total_bytes as f64) / (total_packets as f64) + (overhead as f64) } else { 0.0 };
    let mut facts = ProbeFacts {
        steps,
        limited,
        rate_bps: 0.0,
        rate_low: 0.0,
        rate_high: 0.0,
        residual_packets: 0.0,
        slope: 0.0,
        slope_low: 0.0,
        slope_high: 0.0,
        slope_tested: false,
        cv: 0.0,
        loss_gap: 0.0,
        base_loss: 0.0,
        base_delay_us: 0,
        base_spread_us: 0,
        top_delay_us: 0,
        dispersion: -1.0,
        loss_share: 0.0,
        packet_bytes,
        burst_ceiling: 0,
    };

    // The steps that passed: their loss and delay are the baseline.
    let mut base_sent: u64 = 0;
    let mut base_got: u64 = 0;
    let mut base_delays: Vec<u64> = Vec::new();
    let mut index = 0;
    for step in facts.steps.iter() {
        if index < first_limited {
            base_sent = base_sent.saturating_add(step.sent);
            base_got = base_got.saturating_add(step.received);
            for bin in bins.iter() {
                if bin.step == step.id {
                    base_delays.push(bin.dmed);
                }
            }
        }
        index += 1;
    }
    facts.base_loss = if base_got >= base_sent { 0.0 } else { div((base_sent - base_got) as f64, base_sent as f64) };
    facts.base_delay_us = median(&mut base_delays);
    let mut spread: Vec<u64> = Vec::with_capacity(base_delays.len());
    for delay in base_delays.iter() {
        spread.push(if *delay > facts.base_delay_us { *delay - facts.base_delay_us } else { facts.base_delay_us - *delay });
    }
    facts.base_spread_us = median(&mut spread);

    if limited == 0 {
        return facts;
    }

    // The clamped region: from the first loss in the limited steps (or their second
    // bin) up to their last bin but one.
    let mut low = u64::MAX;
    let mut high: u64 = 0;
    let mut first_loss = u64::MAX;
    let mut index = 0;
    for step in facts.steps.iter() {
        if index >= first_limited {
            for bin in bins.iter() {
                if bin.step == step.id {
                    if bin.index < low {
                        low = bin.index;
                    }
                    if bin.index > high {
                        high = bin.index;
                    }
                    if bin.lost > 0 && bin.index < first_loss {
                        first_loss = bin.index;
                    }
                }
            }
        }
        index += 1;
    }
    if low == u64::MAX || high <= low + 2 {
        return facts;
    }
    let from = if first_loss != u64::MAX && first_loss < high { first_loss } else { low };
    // Bins `from + 1 ..= high - 1`, one slot each; a bin with no arrivals holds nothing.
    let start = from + 1;
    let end = high - 1;
    if end < start + 4 || end - start > (MAX_BINS as u64) {
        return facts;
    }
    let count = (end - start + 1) as usize;
    let mut slot_bytes: Vec<u64> = vec![0u64; count];
    let mut slot_packets: Vec<u64> = vec![0u64; count];
    let mut slot_lost: Vec<u64> = vec![0u64; count];
    // Which slots belong to the last (fastest) step: T6 looks at one offered rate only.
    let mut slot_top: Vec<bool> = vec![false; count];
    let top_id = match facts.steps.last() {
        Some(step) => step.id,
        None => 0,
    };
    for bin in bins.iter() {
        if bin.index >= start && bin.index <= end {
            let at = (bin.index - start) as usize;
            if bin.step == top_id {
                if let Some(slot) = slot_top.get_mut(at) {
                    *slot = true;
                }
            }
            if let Some(slot) = slot_bytes.get_mut(at) {
                *slot = slot.saturating_add(bin.bytes).saturating_add(bin.packets.saturating_mul(overhead));
            }
            if let Some(slot) = slot_packets.get_mut(at) {
                *slot = slot.saturating_add(bin.packets);
            }
            if let Some(slot) = slot_lost.get_mut(at) {
                *slot = slot.saturating_add(bin.lost);
            }
        }
    }

    // T3: cumulative arrivals against time should be a straight line whose slope is the rate.
    let mut xs: Vec<f64> = Vec::with_capacity(count);
    let mut ys: Vec<f64> = Vec::with_capacity(count);
    let mut running: u64 = 0;
    let mut at = 0;
    for bytes in slot_bytes.iter() {
        running = running.saturating_add(*bytes);
        xs.push(((at + 1) as f64) * (BIN_US as f64) / 1.0e6);
        ys.push(running as f64);
        at += 1;
    }
    if let Some(fit) = linear_fit(xs.as_slice(), ys.as_slice()) {
        facts.rate_bps = if fit.slope > 0.0 { fit.slope * 8.0 } else { 0.0 };
        facts.residual_packets = div(fit.max_residual, packet_bytes);
    }

    // 100 ms rates: how steady the delivered rate was, and an interval on it.
    let mut windows: Vec<f64> = Vec::new();
    let mut offered_at: Vec<f64> = Vec::new();
    let mut sum: u64 = 0;
    let mut held: u64 = 0;
    let mut at: u64 = 0;
    for bytes in slot_bytes.iter() {
        sum = sum.saturating_add(*bytes);
        held += 1;
        if held == WINDOW_BINS {
            windows.push((sum as f64) * 8.0e6 / ((WINDOW_BINS * BIN_US) as f64));
            offered_at.push(offered_near(&facts.steps, bins, start + at));
            sum = 0;
            held = 0;
        }
        at += 1;
    }
    let (mean, sd) = mean_sd(windows.as_slice());
    facts.cv = div(sd, mean);
    let half = if windows.len() > 1 { 2.0 * sd / (windows.len() as f64).sqrt() } else { mean };
    if !(facts.rate_bps > 0.0) {
        facts.rate_bps = mean;
    }
    facts.rate_low = if facts.rate_bps > half { facts.rate_bps - half } else { 0.0 };
    facts.rate_high = facts.rate_bps + half;

    // T1: does more offered load get more through? A dedicated limiter says no.
    if limited >= 2 {
        if let Some(fit) = linear_fit(offered_at.as_slice(), windows.as_slice()) {
            facts.slope = fit.slope;
            facts.slope_low = fit.slope - 2.0 * fit.slope_se;
            facts.slope_high = fit.slope + 2.0 * fit.slope_se;
            facts.slope_tested = true;
        }
    }

    // T2: a limiter that drops loses exactly the excess: 1 - rate / offered.
    // T5: the delay in the last limited step, against the baseline.
    let mut worst = 0.0;
    let mut ceiling = 0.0;
    let mut index = 0;
    let steps_len = facts.steps.len();
    for step in facts.steps.iter() {
        if index >= first_limited {
            let (lost, got) = clamped_loss(bins, step.id, from, high);
            let measured = if lost + got > 0 { div(lost as f64, (lost + got) as f64) } else { step.loss };
            let predicted = if step.offered_bps > facts.rate_bps { 1.0 - div(facts.rate_bps, step.offered_bps) } else { 0.0 };
            let gap = abs(measured - predicted);
            if gap > worst {
                worst = gap;
            }
            if step.offered_bps > facts.rate_bps {
                let seconds = div(step.sent as f64 * packet_bytes * 8.0, step.offered_bps);
                ceiling += (step.offered_bps - facts.rate_bps) * seconds / 8.0;
            }
            if index + 1 == steps_len {
                facts.top_delay_us = step.delay_us;
            }
        }
        index += 1;
    }
    facts.loss_gap = worst;
    facts.burst_ceiling = f2u(ceiling);

    // T6: losses per ~100 datagrams. A rate limiter drops like clockwork (variance far
    // below the mean); independent random loss gives variance / mean near 1 - p.
    let mut counts: Vec<f64> = Vec::new();
    let (mut n, mut lost_here, mut all_lost, mut all) = (0u64, 0u64, 0u64, 0u64);
    let mut at = 0;
    while at < count {
        let packets = match slot_packets.get(at) {
            Some(value) => *value,
            None => 0,
        };
        let lost = match slot_lost.get(at) {
            Some(value) => *value,
            None => 0,
        };
        let top = match slot_top.get(at) {
            Some(value) => *value,
            None => false,
        };
        if !top {
            at += 1;
            continue;
        }
        n = n.saturating_add(packets).saturating_add(lost);
        lost_here = lost_here.saturating_add(lost);
        if n >= T6_PACKETS {
            counts.push(lost_here as f64);
            all_lost = all_lost.saturating_add(lost_here);
            all = all.saturating_add(n);
            n = 0;
            lost_here = 0;
        }
        at += 1;
    }
    facts.loss_share = div(all_lost as f64, all as f64);
    if counts.len() >= T6_WINDOWS {
        let (mean, sd) = mean_sd(counts.as_slice());
        if mean > 0.0 {
            facts.dispersion = sd * sd / mean;
        }
    }
    facts
}

/// The lowest and highest bin index that holds datagrams of `step`.
fn step_range(bins: &[Bin], step: u32) -> Range {
    let mut range = Range { low: 0, high: 0, any: false };
    for bin in bins.iter() {
        if bin.step == step {
            if !range.any || bin.index < range.low {
                range.low = bin.index;
            }
            if !range.any || bin.index > range.high {
                range.high = bin.index;
            }
            range.any = true;
        }
    }
    range
}

/// The offered rate of the step whose datagrams were arriving in bin `index`.
fn offered_near(steps: &[StepFacts], bins: &[Bin], index: u64) -> f64 {
    let mut step: Option<u32> = None;
    for bin in bins.iter() {
        if bin.index <= index {
            step = Some(bin.step);
        } else {
            break;
        }
    }
    if let Some(id) = step {
        for facts in steps.iter() {
            if facts.id == id {
                return facts.offered_bps;
            }
        }
    }
    0.0
}

/// Datagrams lost and received in `step`'s bins strictly between `from` and `to`.
fn clamped_loss(bins: &[Bin], step: u32, from: u64, to: u64) -> (u64, u64) {
    let (mut lost, mut got) = (0u64, 0u64);
    for bin in bins.iter() {
        if bin.step == step && bin.index > from && bin.index < to {
            lost = lost.saturating_add(bin.lost);
            got = got.saturating_add(bin.packets);
        }
    }
    (lost, got)
}

// ---------------------------------------------------------------------------
// T4: the burst allowance, from trains sent after a pause
// ---------------------------------------------------------------------------

/// What the trains after a pause show.
#[derive(Clone, Copy, Debug)]
pub struct BurstFacts {
    /// Bytes that got through above the steady rate before the first loss, per train.
    pub first: u64,
    pub second: u64,
    pub trains: usize,
    /// Both trains agree, so the bucket was full: the figure is the burst size.
    pub saturated: bool,
    /// A train saw no loss at all, so its figure is only a lower bound.
    pub open_ended: bool,
}

impl BurstFacts {
    /// The best single figure: the larger train.
    pub fn bytes(&self) -> u64 {
        if self.second > self.first { self.second } else { self.first }
    }
}

/// `received` holds the trains' step summaries in order; `rate_bps` is the steady
/// (IP-layer) rate; `overhead` the header bytes per datagram.
pub fn burst_facts(sent: &[StepSent], received: &[StepRecv], rate_bps: f64, overhead: u64) -> BurstFacts {
    let mut facts = BurstFacts { first: 0, second: 0, trains: 0, saturated: false, open_ended: false };
    for step in sent.iter() {
        if step.rate_bps == 0 || step.packets == 0 {
            continue;
        }
        let mut found: Option<StepRecv> = None;
        for seen in received.iter() {
            if seen.id == step.id && found.is_none() {
                found = Some(*seen);
            }
        }
        let seen = match found {
            Some(seen) => seen,
            None => continue,
        };
        let size = if seen.packets > 0 { seen.bytes / seen.packets + overhead } else { overhead };
        let (bytes, micros) = if seen.lost > 0 {
            (seen.fl_bytes, seen.fl_us)
        } else {
            facts.open_ended = true;
            (seen.bytes, seen.last_us.saturating_sub(seen.first_us))
        };
        let packets = if size > overhead { bytes / (size - overhead) } else { 0 };
        let wire = bytes.saturating_add(packets.saturating_mul(overhead));
        let steady = f2u(rate_bps * (micros as f64) / 8.0e6);
        let above = wire.saturating_sub(steady);
        if facts.trains == 0 {
            facts.first = above;
        } else if facts.trains == 1 {
            facts.second = above;
        }
        facts.trains += 1;
    }
    if facts.trains >= 2 && !facts.open_ended {
        let (small, large) = if facts.first < facts.second { (facts.first, facts.second) } else { (facts.second, facts.first) };
        // Within 20%, or within a few datagrams when both are tiny.
        facts.saturated = large.saturating_sub(small) <= large / 5 || large.saturating_sub(small) <= 8_000;
    }
    facts
}

// ---------------------------------------------------------------------------
// Planning the probes
// ---------------------------------------------------------------------------

/// The stepped probe: 0.5, 0.8, 0.95, 1.25, 1.5 and 2.0 times `base_bps`, 2.5 s each,
/// scaled down together if the top would pass `cap_bps`. Returns the steps and whether it scaled.
pub fn plan_steps(base_bps: u64, cap_bps: u64) -> (Vec<Step>, bool) {
    let mut base = if base_bps < 20_000 { 20_000 } else { base_bps };
    let mut capped = false;
    if cap_bps > 0 && base.saturating_mul(2) > cap_bps {
        base = cap_bps / 2;
        capped = true;
    }
    if base < 10_000 {
        base = 10_000;
    }
    let mut steps: Vec<Step> = Vec::with_capacity(6);
    for hundredths in [50u64, 80, 95, 125, 150, 200].iter() {
        steps.push(Step { rate_bps: base.saturating_mul(*hundredths) / 100, micros: 2_500_000 });
    }
    (steps, capped)
}

/// The burst trains: 2 s of silence, 3 s at twice the limit, 8 s of silence, 3 s again.
pub fn plan_trains(rate_bps: u64, cap_bps: u64) -> Vec<Step> {
    let mut train = rate_bps.saturating_mul(2);
    if cap_bps > 0 && train > cap_bps {
        train = cap_bps;
    }
    if train < 20_000 {
        train = 20_000;
    }
    let mut steps: Vec<Step> = Vec::with_capacity(4);
    steps.push(Step { rate_bps: 0, micros: 2_000_000 });
    steps.push(Step { rate_bps: train, micros: 3_000_000 });
    steps.push(Step { rate_bps: 0, micros: 8_000_000 });
    steps.push(Step { rate_bps: train, micros: 3_000_000 });
    steps
}

/// A datagram size that gives the slowest step about 1000 datagrams a second,
/// between 100 and `most` bytes of payload.
pub fn probe_length(base_bps: u64, most: usize) -> usize {
    let wanted = base_bps / 2 / 8 / 1000;
    let most = if most < 100 { 100 } else { most };
    if wanted < 100 {
        100
    } else if wanted > most as u64 {
        most
    } else {
        wanted as usize
    }
}

// ---------------------------------------------------------------------------
// The verdict
// ---------------------------------------------------------------------------

/// Everything the phases found.
#[derive(Clone, Debug)]
pub struct Evidence {
    pub tcp: TcpFacts,
    /// The TCP phase's goodput, payload bits per second, and the same at the IP layer.
    pub tcp_bps: f64,
    pub tcp_ip_bps: f64,
    pub tcp_seconds: f64,
    /// CPU use during the TCP phase, percent of one core, on each host.
    pub cpu_local: f64,
    pub cpu_remote: f64,
    /// The congestion control algorithm, if it could be read.
    pub congestion: String,
    pub window_req: u32,
    pub sndbuf: u64,
    /// P0: loss and delay spread at a trickle.
    pub idle_loss: f64,
    pub idle_spread_us: u64,
    pub probe: Option<ProbeFacts>,
    /// The receiving host's CPU use during the stepped probe.
    pub probe_cpu_remote: f64,
    pub burst: Option<BurstFacts>,
    /// P4: streams, and their total IP-layer bits per second.
    pub parallel: Option<(usize, f64)>,
    /// The cap on probe rates, and whether it scaled the probe down.
    pub cap_bps: u64,
    pub capped: bool,
    /// Why the probes were not run, if they were not.
    pub skipped: String,
}

/// The outcome: one of a fixed set of verdicts, with what supports it.
#[derive(Clone, Debug)]
pub struct Diagnosis {
    pub slug: &'static str,
    pub confidence: &'static str,
    pub headline: &'static str,
    pub rate_bps: u64,
    pub burst_bytes: u64,
    pub qdelay_us: u64,
    pub flow: &'static str,
    /// The figures and evidence, one line each.
    pub lines: Vec<String>,
    pub not_determined: String,
    pub scope: String,
}

fn pct(ppm: u64) -> u64 {
    (ppm + 5_000) / 10_000
}

/// The share of time each kind of limit held the sender back, as a line.
pub fn attribution_line(tcp: &TcpFacts) -> String {
    if !tcp.timers {
        return String::from("Limit attribution: not available (the kernel did not report its limit timers)");
    }
    format!(
        "Limit attribution: network/congestion-control {}%, receiver window {}%, send buffer {}%, application {}%",
        pct(tcp.net_ppm),
        pct(tcp.rwnd_ppm),
        pct(tcp.sndbuf_ppm),
        pct(tcp.app_ppm)
    )
}

fn blank(slug: &'static str, confidence: &'static str, headline: &'static str) -> Diagnosis {
    Diagnosis {
        slug,
        confidence,
        headline,
        rate_bps: 0,
        burst_bytes: 0,
        qdelay_us: 0,
        flow: "unknown",
        lines: Vec::new(),
        not_determined: String::from("where on the path the limit is, or whether it is intentional."),
        scope: String::from("measured on one TCP flow from this client to this server; other traffic classes and the reverse direction may differ."),
    }
}

fn tcp_line(e: &Evidence) -> String {
    let mut line = format!(
        "TCP: {} over {:.1} s, {:.2}% of segments retransmitted, RTT {} vs minimum {}",
        fmt_rate(e.tcp_bps),
        e.tcp_seconds,
        (e.tcp.retrans_ppm as f64) / 10_000.0,
        fmt_micros(e.tcp.rtt_us),
        fmt_micros(e.tcp.min_rtt_us)
    );
    if e.tcp.timeouts > 0 {
        let _ = write!(line, ", {} timeouts", e.tcp.timeouts);
    }
    line.push('.');
    line
}

/// What limits the TCP flow before any probing: a host, the sender's own pacing, a
/// window or buffer, or the application (design 1.3). None means the network or the
/// congestion control, which the probes then look into.
pub fn first_cut(e: &Evidence) -> Option<Diagnosis> {
    let tcp = &e.tcp;
    let busy_local = e.cpu_local >= HOST_CPU_PCT;
    let busy_remote = e.cpu_remote >= HOST_CPU_PCT;
    if busy_local || busy_remote {
        let agree = tcp.timers && ((busy_local && tcp.app_ppm >= CONTRIBUTING_PPM) || (busy_remote && tcp.rwnd_ppm >= CONTRIBUTING_PPM));
        let mut d = blank("host-limited", if agree { "high" } else { "moderate" }, "APPLICATION / HOST LIMITED");
        d.rate_bps = f2u(e.tcp_ip_bps);
        d.lines.push(format!(
            "CPU: sender {:.0}% and receiver {:.0}% of one core; the {} could not go faster.",
            e.cpu_local,
            e.cpu_remote,
            if busy_local && busy_remote { "hosts" } else if busy_local { "sender" } else { "receiver" }
        ));
        d.lines.push(String::from("No loss or window model is applied to a host-limited path. Parallel streams (-N) use more cores."));
        d.not_determined = String::from("what the network could carry: the hosts ran out first.");
        return Some(d);
    }
    // No distance, no loss and gigabits: a path inside one machine (loopback, a veth
    // pair). Only the hosts' own speed is being measured.
    if tcp.rtt_us > 0 && tcp.rtt_us < 500 && tcp.retrans_ppm < 100 && e.tcp_bps > 1.0e9 {
        let mut d = blank("host-limited", "moderate", "APPLICATION / HOST LIMITED");
        d.rate_bps = f2u(e.tcp_ip_bps);
        d.lines.push(format!(
            "RTT {} with no loss at {}: nothing in the network held this back; the hosts' own speed did.",
            fmt_micros(tcp.rtt_us),
            fmt_rate(e.tcp_bps)
        ));
        d.lines.push(String::from("No loss or window model is applied to a host-limited path."));
        d.not_determined = String::from("what a real network path between these hosts could carry.");
        return Some(d);
    }
    if tcp.pacing_cap_bps > 0 && e.tcp_ip_bps >= 0.8 * (tcp.pacing_cap_bps as f64) {
        let mut d = blank("locally-paced", "high", "LOCALLY PACED");
        d.rate_bps = tcp.pacing_cap_bps;
        d.lines.push(format!("The sending socket is paced to {} by this host (a pacing rate or queueing discipline).", fmt_rate(tcp.pacing_cap_bps as f64)));
        d.not_determined = String::from("what the network could carry: the limit is on this host.");
        return Some(d);
    }
    if !tcp.timers {
        return None;
    }
    let quiet = tcp.retrans_ppm < 1_000;
    if tcp.rwnd_ppm >= DOMINANT_PPM {
        // The window allows at most window / RTT.
        let bound = if tcp.rtt_us > 0 { (tcp.snd_wnd as f64) * 8.0e6 / (tcp.rtt_us as f64) } else { 0.0 };
        let fits = bound > 0.0 && e.tcp_bps <= 2.0 * bound && e.tcp_bps >= 0.3 * bound;
        let mut d = blank("rwnd-limited", if quiet && fits { "high" } else { "moderate" }, "RECEIVER WINDOW LIMITED");
        d.rate_bps = f2u(e.tcp_ip_bps);
        if bound > 0.0 {
            d.lines.push(format!(
                "Window {} at {} RTT allows at most {}; measured {}.",
                fmt_bytes(tcp.snd_wnd),
                fmt_micros(tcp.rtt_us),
                fmt_rate(bound),
                fmt_rate(e.tcp_bps)
            ));
        }
        d.lines.push(String::from(if e.window_req > 0 {
            "The receiver's socket buffer is the limit: try a larger -w (and check net.core.rmem_max on the server)."
        } else {
            "The receiver's socket buffer is the limit: try -w 4m (and check net.core.rmem_max / tcp_rmem on the server)."
        }));
        d.not_determined = String::from("what the network could carry beyond this window.");
        return Some(d);
    }
    if tcp.sndbuf_ppm >= DOMINANT_PPM {
        let usable = (e.sndbuf / 2) as f64;
        let bound = if tcp.rtt_us > 0 { usable * 8.0e6 / (tcp.rtt_us as f64) } else { 0.0 };
        let mut d = blank("sndbuf-limited", if quiet { "high" } else { "moderate" }, "SEND BUFFER LIMITED");
        d.rate_bps = f2u(e.tcp_ip_bps);
        if bound > 0.0 {
            d.lines.push(format!(
                "Send buffer {} (about half usable) at {} RTT allows roughly {}; measured {}.",
                fmt_bytes(e.sndbuf),
                fmt_micros(tcp.rtt_us),
                fmt_rate(bound),
                fmt_rate(e.tcp_bps)
            ));
        }
        d.lines.push(String::from("The sender's socket buffer is the limit: try a larger -w (and check net.core.wmem_max / tcp_wmem here)."));
        d.not_determined = String::from("what the network could carry beyond this buffer.");
        return Some(d);
    }
    if tcp.app_ppm >= DOMINANT_PPM {
        let mut d = blank("app-limited", "high", "APPLICATION / HOST LIMITED");
        d.rate_bps = f2u(e.tcp_ip_bps);
        d.lines.push(format!("The sender had nothing queued {}% of the time: it did not offer data fast enough.", pct(tcp.app_ppm)));
        d.not_determined = String::from("what the network could carry: the sender did not fill it.");
        return Some(d);
    }
    None
}

/// How measured TCP throughput compares with what the loss models predict (design 1.4).
fn model_line(e: &Evidence) -> (String, f64) {
    let tcp = &e.tcp;
    if tcp.loss_events < MIN_EVENTS {
        return (format!("Loss model: {} loss events, too few to test a model (at least {} needed).", tcp.loss_events, MIN_EVENTS), 0.0);
    }
    let model = model_bps(tcp.mss, tcp.rtt_us, tcp.loss_events, tcp.segments);
    let rho = div(e.tcp_bps, model as f64);
    (
        format!(
            "Loss model: {} loss events in {} segments at {} RTT predict about {} (Mathis/CUBIC); measured is {:.2}x that.",
            tcp.loss_events,
            tcp.segments,
            fmt_micros(tcp.rtt_us),
            fmt_rate(model as f64),
            rho
        ),
        rho,
    )
}

fn step_lines(probe: &ProbeFacts, lines: &mut Vec<String>) {
    for step in probe.steps.iter() {
        lines.push(format!(
            "  offered {:>12}  delivered {:>12}  loss {:>5.1}%  delay +{}{}",
            fmt_rate(step.offered_bps),
            fmt_rate(step.delivered_bps),
            step.loss * 100.0,
            fmt_micros(step.delay_us),
            if step.limited { "  limited" } else { "" }
        ));
    }
}

/// The verdict from everything gathered (design 2.3, 3 and 5.3).
pub fn decide(e: &Evidence) -> Diagnosis {
    if let Some(mut early) = first_cut(e) {
        early.lines.insert(0, tcp_line(e));
        if !e.skipped.is_empty() {
            early.lines.push(e.skipped.clone());
        }
        return early;
    }
    let (model, rho) = model_line(e);
    let probe = match &e.probe {
        Some(probe) => probe,
        None => {
            let mut d = blank("inconclusive", "inconclusive", "INCONCLUSIVE");
            d.lines.push(tcp_line(e));
            d.lines.push(model);
            d.lines.push(if e.skipped.is_empty() { String::from("The UDP probe did not run.") } else { e.skipped.clone() });
            return d;
        }
    };
    let mut lines: Vec<String> = Vec::new();
    lines.push(tcp_line(e));
    lines.push(String::from("UDP probe, by step (all rates are IP-layer: whole IP packets, as a policer or shaper is configured):"));
    step_lines(probe, &mut lines);

    let top_offered = match probe.steps.last() {
        Some(step) => step.offered_bps,
        None => 0.0,
    };
    let udp_scope = String::from("measured on one UDP flow and one TCP flow from this client to this server; other traffic classes, ports and the reverse direction may differ.");

    // The receiving host has to keep up for the probe to mean anything.
    if e.probe_cpu_remote >= HOST_CPU_PCT {
        let mut d = blank("host-limited", "moderate", "APPLICATION / HOST LIMITED");
        d.rate_bps = f2u(e.tcp_ip_bps);
        lines.push(format!("The receiving host used {:.0}% of a core during the probe, so loss there is the host's, not the network's.", e.probe_cpu_remote));
        d.lines = lines;
        d.not_determined = String::from("what the network does above the rate the receiving host can take.");
        d.scope = udp_scope;
        return d;
    }

    if probe.limited == 0 {
        // Twice the TCP rate went through: no rate limit at this level.
        lines.push(model);
        let ceiling = match probe.steps.last() {
            Some(step) => f2u((step.offered_bps - e.tcp_ip_bps) * 2.5 / 8.0),
            None => 0,
        };
        // No ceiling reached, yet a queue stood on the path the whole time and TCP's
        // round trips were stretched by it: someone else's traffic is in that queue.
        if probe.base_delay_us >= QUEUE_US && e.tcp.rtt_us.saturating_mul(100) >= e.tcp.min_rtt_us.saturating_mul(115) && e.tcp.retrans_ppm >= 1_000 {
            let mut d = blank("congestion", "consistent", "CONGESTION (shared bottleneck)");
            d.qdelay_us = probe.base_delay_us;
            lines.push(format!(
                "UDP at up to {} arrived, so the probe did not reach the bottleneck's capacity; but a queue of about {} was standing throughout and TCP's RTT was {} against a minimum of {}.",
                fmt_rate(top_offered),
                fmt_micros(probe.base_delay_us),
                fmt_micros(e.tcp.rtt_us),
                fmt_micros(e.tcp.min_rtt_us)
            ));
            lines.push(String::from("Other traffic is filling a queue on this path, and TCP is sharing the bottleneck with it."));
            d.lines = lines;
            d.not_determined = String::from("the bottleneck's capacity (the probe did not reach it), how much other traffic there is, or where it is.");
            d.scope = udp_scope;
            return d;
        }
        // Loss that the probe itself saw at rates it was otherwise carried at, with
        // TCP retransmitting: loss, not a ceiling, even where it is too bursty for
        // the models to fit.
        let lossy = probe.base_loss >= LOSSY && e.tcp.retrans_ppm >= 1_000;
        let random = lossy || (e.tcp.loss_events >= MIN_EVENTS && rho >= 0.4 && rho <= 2.5);
        let mut d = if random {
            let mut d = blank("random-loss", "consistent", "LOSS-LIMITED, CONSISTENT WITH RANDOM LOSS");
            if lossy && !(rho >= 0.4 && rho <= 2.5) {
                d.lines.push(String::from("The loss does not fit the steady-loss models (bursty loss or timeouts do that), so no rate is predicted from it."));
            }
            d.lines.push(format!(
                "UDP at up to {} arrived ({:.2}% lost), so no rate limit holds TCP to {}; its own reaction to loss does.",
                fmt_rate(top_offered),
                probe.base_loss * 100.0,
                fmt_rate(e.tcp_bps)
            ));
            d
        } else {
            let mut d = blank("no-limit", if e.capped { "consistent" } else { "moderate" }, "NO NETWORK LIMIT FOUND");
            d.lines.push(format!(
                "No network limit found up to {}: UDP at that rate arrived ({:.2}% lost).",
                fmt_rate(top_offered),
                probe.base_loss * 100.0
            ));
            d.lines.push(format!(
                "TCP reached {}; with no rate limit at twice that, its own congestion control (ramp-up, or reaction to a few losses) set the pace.",
                fmt_rate(e.tcp_bps)
            ));
            d
        };
        d.lines.push(format!(
            "A policer with a burst allowance above about {} would not have been used up by this test.",
            fmt_bytes(ceiling)
        ));
        if e.capped {
            d.lines.push(format!(
                "The probe was capped at {} (--diagnose-max-rate), below twice the TCP rate: rates above the cap were not tested.",
                fmt_rate(e.cap_bps as f64)
            ));
        }
        let mut all = lines;
        all.append(&mut d.lines);
        d.lines = all;
        d.not_determined = String::from("whether a limit exists above the rates tested.");
        d.scope = udp_scope;
        return d;
    }

    // Something holds the probe back. Is it one steady rate?
    let rate = probe.rate_bps;
    let rising = probe.slope_tested && probe.slope_low > 0.0 && probe.slope > FLAT_SLOPE;
    let flat = probe.cv <= FLAT_CV && (!probe.slope_tested || probe.slope_high < FLAT_SLOPE || abs(probe.slope) < FLAT_SLOPE / 2.0);
    let queue_floor = if probe.base_spread_us.saturating_mul(3) > QUEUE_US { probe.base_spread_us.saturating_mul(3) } else { QUEUE_US };
    let added = probe.top_delay_us.saturating_sub(probe.base_delay_us);
    let queueing = added >= queue_floor;

    lines.push(format!(
        "Delivered rate while limited: {} (95% interval {} to {}), varying {:.1}% between 100 ms windows.",
        fmt_rate(rate),
        fmt_rate(probe.rate_low),
        fmt_rate(probe.rate_high),
        probe.cv * 100.0
    ));
    if probe.slope_tested {
        lines.push(format!(
            "Delivered against offered load: slope {:.2} (interval {:.2} to {:.2}); a dedicated limit gives 0, a shared link more.",
            probe.slope, probe.slope_low, probe.slope_high
        ));
    }
    lines.push(format!(
        "One-way delay rose {} under overload (baseline spread {}).",
        fmt_micros(added),
        fmt_micros(probe.base_spread_us)
    ));

    // Loss that takes the same share at every rate is not a ceiling at all.
    let (mut least, mut most) = (1.0, 0.0);
    let mut seen = 0;
    for step in probe.steps.iter() {
        if step.limited {
            if step.loss < least {
                least = step.loss;
            }
            if step.loss > most {
                most = step.loss;
            }
            seen += 1;
        }
    }
    if rising && seen >= 2 && most - least <= LOSS_MATCH && probe.slope >= 0.7 {
        let mut d = blank("random-loss", "consistent", "LOSS-LIMITED, CONSISTENT WITH RANDOM LOSS");
        lines.push(format!(
            "About {:.1}% of datagrams were lost at every rate offered: loss that does not depend on load, not a rate limit.",
            most * 100.0
        ));
        lines.push(model);
        d.lines = lines;
        d.not_determined = String::from("what causes the loss (a bad link, radio, or a device dropping at random).");
        d.scope = udp_scope;
        return d;
    }
    if rising {
        let mut d = blank("congestion", "moderate", "CONGESTION (shared bottleneck)");
        d.rate_bps = f2u(rate);
        d.qdelay_us = added;
        lines.push(String::from("Delivered rate rose with offered rate: the probe took a larger share of a link it shares with other traffic."));
        lines.push(model);
        d.lines = lines;
        d.not_determined = String::from("the link's capacity, how much other traffic there is, or where the bottleneck is.");
        d.scope = udp_scope;
        return d;
    }
    if !flat {
        let mut d = blank("variable", "moderate", "VARIABLE-RATE LINK (e.g. wireless)");
        d.rate_bps = f2u(rate);
        d.qdelay_us = added;
        lines.push(String::from("The delivered rate was not steady enough to be a fixed rate limit."));
        d.lines = lines;
        d.not_determined = String::from("why the rate varies (radio conditions, a changing shaper, or bursty cross traffic look alike from here).");
        d.scope = udp_scope;
        return d;
    }

    // A steady ceiling, but with a queue already standing below it and TCP getting
    // well under it: the ceiling is a link's capacity and other traffic is using it.
    // (The probe looked like it owned the link only because it does not back off.)
    if probe.base_delay_us >= QUEUE_US && e.tcp_ip_bps < TCP_SHARE * rate {
        let mut d = blank("congestion", "moderate", "CONGESTION (shared bottleneck)");
        d.rate_bps = f2u(rate);
        d.qdelay_us = probe.base_delay_us;
        lines.push(format!(
            "A bottleneck of about {} carried the probe, but a queue of {} was standing even below it and TCP got only {}: other traffic shares it.",
            fmt_rate(rate),
            fmt_micros(probe.base_delay_us),
            fmt_rate(e.tcp_ip_bps)
        ));
        if let Some((streams, total)) = e.parallel {
            lines.push(format!("{} TCP streams together: {}.", streams, fmt_rate(total)));
        }
        lines.push(model);
        d.lines = lines;
        d.not_determined = String::from("how much other traffic there is, whose it is, or where the bottleneck is.");
        d.scope = udp_scope;
        return d;
    }

    // A steady ceiling. Per-flow or shared between flows?
    let mut flow: &'static str = "unknown";
    if let Some((streams, total)) = e.parallel {
        let share = div(total, rate);
        lines.push(format!("{} TCP streams together: {} ({:.1}x the single-flow limit).", streams, fmt_rate(total), share));
        if share <= 1.3 {
            flow = "aggregate";
        } else if share >= 0.6 * (streams as f64) {
            flow = "per-flow";
        }
    }
    let two_steps = probe.limited >= 2 && probe.slope_tested;

    if queueing {
        // Excess is queued: a rate-limited queue. Whether it was configured or is just
        // a slower link cannot be told from the ends.
        let matches = e.tcp_ip_bps >= 0.85 * rate && e.tcp_ip_bps <= 1.15 * rate;
        let confidence = if two_steps && matches && probe.cv <= FLAT_CV * 0.75 { "high" } else { "moderate" };
        let mut d = blank("shaper", confidence, "RATE-LIMITED QUEUE (shaper-like, or a slower link)");
        d.rate_bps = f2u(rate);
        d.qdelay_us = added;
        d.flow = flow;
        let buffer = f2u(rate * (added as f64) / 8.0e6);
        lines.push(format!(
            "Rate {}; queueing delay rose to {} under overload (about {} of buffer).",
            fmt_rate(rate),
            fmt_micros(added),
            fmt_bytes(buffer)
        ));
        if !matches {
            lines.push(format!("TCP managed {} against the probe's {}: reported separately, not as one limit.", fmt_rate(e.tcp_ip_bps), fmt_rate(rate)));
        }
        lines.push(String::from("An endpoint cannot tell a configured shaper from a slower physical link with the same buffer."));
        d.lines = lines;
        d.not_determined = String::from("whether this is a configured shaper or a slower link, where it is, or whether it is intentional.");
        d.scope = udp_scope;
        return d;
    }

    // Excess is dropped without delay. Does the loss fit a drop-the-excess limiter?
    lines.push(format!(
        "Loss against 1 - rate/offered: within {:.1} points at every limited step (limit {:.0}); arrivals within {:.1} datagrams of a straight line.",
        probe.loss_gap * 100.0,
        LOSS_MATCH * 100.0,
        probe.residual_packets
    ));
    if probe.dispersion >= 0.0 {
        lines.push(format!(
            "Loss pattern at the highest rate: variance/mean {:.2} per 100 datagrams (independent random loss would give about {:.2}; a rate limiter far less).",
            probe.dispersion,
            1.0 - probe.loss_share
        ));
    }
    let loss_fits = probe.loss_gap <= LOSS_MATCH;
    let (burst_bytes, saturated, trains) = match &e.burst {
        Some(burst) => (burst.bytes(), burst.saturated, burst.trains),
        None => (0, false, 0),
    };
    // A burst worth the name: more than 5 ms at the rate, and more than a few datagrams.
    let burst_floor = {
        let by_time = f2u(rate * 0.005 / 8.0);
        if by_time > 32_000 { by_time } else { 32_000 }
    };
    if !loss_fits {
        let mut d = blank("inconclusive", "inconclusive", "INCONCLUSIVE");
        d.rate_bps = f2u(rate);
        d.flow = flow;
        lines.push(String::from("The delivered rate is steady and nothing is delayed, but the loss does not match a limiter that drops exactly the excess."));
        d.lines = lines;
        d.scope = udp_scope;
        return d;
    }
    if trains > 0 && burst_bytes >= burst_floor {
        let tcp_fits = e.tcp_ip_bps <= 1.15 * rate;
        let confidence = if two_steps && saturated && tcp_fits {
            "high"
        } else if two_steps && tcp_fits {
            "moderate"
        } else {
            "consistent"
        };
        let mut d = blank("policer", confidence, "RATE POLICER-LIKE LIMIT");
        d.rate_bps = f2u(rate);
        d.burst_bytes = burst_bytes;
        d.flow = flow;
        lines.push(format!(
            "Enforced rate {} (95% interval {} to {}).",
            fmt_rate(rate),
            fmt_rate(probe.rate_low),
            fmt_rate(probe.rate_high)
        ));
        lines.push(if saturated {
            format!("Burst allowance about {} (trains after 2 s and 8 s of silence agree, so the bucket was full).", fmt_bytes(burst_bytes))
        } else {
            format!("Burst allowance at least {} (the two trains disagree or saw no loss: a lower bound).", fmt_bytes(burst_bytes))
        });
        if e.tcp.passive == 1 {
            lines.push(String::from("The TCP trace agrees: delivery in a straight line between losses, with no queue building first."));
        }
        if !tcp_fits {
            lines.push(format!("TCP managed {}, above the probe's limit: the two may be treated differently.", fmt_rate(e.tcp_ip_bps)));
        }
        lines.push(String::from("This is a token-bucket policer, or a mechanism indistinguishable from one."));
        d.lines = lines;
        d.scope = udp_scope;
        return d;
    }
    let mut d = blank(
        "shallow",
        if two_steps { "moderate" } else { "consistent" },
        "SHALLOW-BUFFER BOTTLENECK OR SMALL-BURST POLICER (these cannot be told apart)",
    );
    d.rate_bps = f2u(rate);
    d.burst_bytes = burst_bytes;
    d.flow = flow;
    lines.push(format!(
        "Rate {}; excess is dropped with almost no delay and almost no burst gets through ({}).",
        fmt_rate(rate),
        if trains > 0 { fmt_bytes(burst_bytes) } else { String::from("burst not measured") }
    ));
    d.lines = lines;
    d.not_determined = String::from("whether this is a policer with a tiny burst or a link with almost no buffer, and where it is.");
    d.scope = udp_scope;
    d
}

/// The human-readable report.
pub fn render(title: &str, e: &Evidence, d: &Diagnosis) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", title);
    let _ = writeln!(out, "  {}", attribution_line(&e.tcp));
    let _ = writeln!(out, "  Verdict: {}  ({})", d.headline, confidence_text(d.confidence));
    for line in d.lines.iter() {
        let _ = writeln!(out, "    {}", line);
    }
    let _ = writeln!(out, "  Not determined: {}", d.not_determined);
    let _ = write!(out, "  Scope: {}", d.scope);
    out
}

fn confidence_text(confidence: &str) -> &'static str {
    match confidence {
        "high" => "high confidence",
        "moderate" => "moderate confidence",
        "consistent" => "consistent with, not confirmed",
        _ => "inconclusive",
    }
}

/// The last line of output, for scripts.
pub fn machine_line(d: &Diagnosis) -> String {
    format!(
        "DIAG verdict={} confidence={} rate_bps={} burst_bytes={} qdelay_us={} flow={}",
        d.slug, d.confidence, d.rate_bps, d.burst_bytes, d.qdelay_us, d.flow
    )
}
