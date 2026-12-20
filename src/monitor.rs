//! Watches a running test: samples the shared counters on a timer, and shows them
//! either as a live dashboard or as one line per interval.
//!
//! The test's elapsed time is its active span: from the first stream's first data
//! to the last stream's last data (or now, while any stream runs), taken from the
//! streams' own timestamps rather than from the sampling ticks.

use std::signal::Signals;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use crate::model::{RemoteResult, Shared, Snapshot, StreamView, UiMode};
use crate::report;
use crate::sys;
use crate::tui;

/// How many ticks of history the graph keeps.
const HISTORY: usize = 512;
/// How many ticks the headline rate is averaged over.
const SMOOTH: usize = 5;

/// The parts of a test that don't change while it runs.
pub struct Info {
    pub role: &'static str,
    pub proto: &'static str,
    pub udp: bool,
    pub peer: String,
    pub buflen: usize,
    pub window_req: u32,
    pub rate_limit_bps: u64,
    pub duration: f64,
    pub interval: f64,
}

/// Where output goes: a redrawn dashboard, or plain lines.
pub struct Ui {
    pub tui: bool,
    /// Print nothing: a diagnosis reports its probes itself.
    pub quiet: bool,
    color: bool,
    entered: bool,
    frame: String,
}

impl Ui {
    pub fn new(mode: UiMode) -> Ui {
        let tui = match mode {
            UiMode::Tui => true,
            UiMode::Plain => false,
            UiMode::Auto => sys::stdout_is_tty(),
        };
        let color = tui && std::env::var("NO_COLOR").is_err();
        Ui { tui, quiet: false, color, entered: false, frame: String::with_capacity(8192) }
    }

    /// Redraws the dashboard. Does nothing in plain mode.
    pub fn draw(&mut self, snapshot: &Snapshot) {
        if !self.tui {
            return;
        }
        if !self.entered {
            let _ = std::io::write_all(1, tui::ENTER.as_bytes());
            self.entered = true;
        }
        let (columns, rows) = sys::term_size();
        tui::render(&mut self.frame, snapshot, columns, rows, self.color);
        let _ = std::io::write_all(1, self.frame.as_bytes());
    }

    /// Gives the terminal back, leaving the last frame on screen.
    pub fn close(&mut self) {
        if self.entered {
            let _ = std::io::write_all(1, tui::LEAVE.as_bytes());
            self.entered = false;
        }
    }
}

/// Turns the counters into rates. It remembers the last sample of each stream.
pub struct Sampler {
    /// The shared clock's start (`Shared::epoch`).
    start: Instant,
    cpu_start: u64,
    /// `start`-relative clock time of the last tick that advanced the rates.
    last_time: f64,
    last_total: u64,
    last_bytes: Vec<u64>,
    last_rates: Vec<f64>,
    history: Vec<f64>,
    peak: f64,
    low: f64,
    /// The first data's time in µs since `start`; 0 until a stream has started.
    begin_us: u64,
    /// The active span at the last sample, in seconds.
    elapsed: f64,
    /// The active span at which the last interval line ended.
    mark_time: f64,
    mark_bytes: u64,
    mark_retrans: u64,
    mark_lost: u64,
    mark_packets: u64,
}

impl Sampler {
    pub fn new(start: Instant, streams: usize) -> Sampler {
        let mut last_bytes = Vec::with_capacity(streams);
        let mut last_rates = Vec::with_capacity(streams);
        let mut i = 0;
        while i < streams {
            last_bytes.push(0u64);
            last_rates.push(0.0f64);
            i += 1;
        }
        Sampler {
            start,
            cpu_start: sys::cpu_micros(),
            last_time: 0.0,
            last_total: 0,
            last_bytes,
            last_rates,
            history: Vec::with_capacity(HISTORY),
            peak: 0.0,
            low: -1.0,
            begin_us: 0,
            elapsed: 0.0,
            mark_time: 0.0,
            mark_bytes: 0,
            mark_retrans: 0,
            mark_lost: 0,
            mark_packets: 0,
        }
    }

    /// The seconds that the test has been active as of the last sample: from the first
    /// data to the last (or to that sample, while any stream runs). Same as `Snapshot::elapsed`.
    pub fn active_seconds(&self) -> f64 {
        self.elapsed
    }

    /// Seconds since the shared clock started (setup included).
    pub fn clock(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    /// When the first data moved, in seconds on the shared clock, once known.
    pub fn begin_secs(&self) -> Option<f64> {
        if self.begin_us == 0 { None } else { Some((self.begin_us as f64) / 1.0e6) }
    }

    /// Reads every counter and works out the rates since the last call.
    pub fn sample(&mut self, shared: &Shared, info: &Info, state: &'static str) -> Snapshot {
        let since = self.start.elapsed();
        let now = since.as_secs_f64();
        let now_micros = since.as_micros();
        let now_us = if now_micros > u64::MAX as u128 { u64::MAX } else { now_micros as u64 };
        // Read `done` first: each stream stores `finished_us` before it.
        let all_done = shared.all_done();
        let mut begin_us: u64 = 0;
        let mut last_us: u64 = 0;
        for stat in shared.streams.iter() {
            let started = stat.started_us.load(Ordering::Relaxed);
            if started > 0 && (begin_us == 0 || started < begin_us) {
                begin_us = started;
            }
            let finished = stat.finished_us.load(Ordering::Relaxed);
            if finished > last_us {
                last_us = finished;
            }
        }
        let end_us = if all_done { last_us } else { now_us };
        let span_us = if begin_us == 0 { 0 } else { end_us.saturating_sub(begin_us) };
        let elapsed = (span_us as f64) / 1.0e6;
        self.begin_us = begin_us;
        self.elapsed = elapsed;

        let step = now - self.last_time;
        let advance = step >= 0.02 && !all_done;

        let mut streams: Vec<StreamView> = Vec::with_capacity(shared.streams.len());
        let mut total: u64 = 0;
        let mut retrans: u64 = 0;
        let mut cwnd: u64 = 0;
        let mut rtt_sum: u64 = 0;
        let mut rtt_count: u64 = 0;
        let mut packets: u64 = 0;
        let mut lost: u64 = 0;
        let mut out_of_order: u64 = 0;
        let mut jitter: u64 = 0;
        let mut sndbuf: u64 = 0;
        let mut rcvbuf: u64 = 0;
        let mut mss: u64 = 0;

        let mut id = 0;
        for stat in shared.streams.iter() {
            let bytes = stat.bytes.load(Ordering::Relaxed);
            let before = match self.last_bytes.get(id) {
                Some(value) => *value,
                None => 0,
            };
            let mut rate = match self.last_rates.get(id) {
                Some(value) => *value,
                None => 0.0,
            };
            if advance {
                rate = (bytes.saturating_sub(before) as f64) * 8.0 / step;
                if let Some(slot) = self.last_bytes.get_mut(id) {
                    *slot = bytes;
                }
                if let Some(slot) = self.last_rates.get_mut(id) {
                    *slot = rate;
                }
            }
            let done = stat.done.load(Ordering::Relaxed);
            if all_done {
                // Once the test is over, a stream shows its average.
                rate = if elapsed > 0.001 { (bytes as f64) * 8.0 / elapsed } else { 0.0 };
            } else if done {
                rate = 0.0;
            }
            let view = StreamView {
                id,
                bytes,
                bps: rate,
                retrans: stat.retrans.load(Ordering::Relaxed),
                cwnd: stat.cwnd.load(Ordering::Relaxed),
                rtt_us: stat.rtt_us.load(Ordering::Relaxed),
                packets: stat.packets.load(Ordering::Relaxed),
                lost: stat.lost.load(Ordering::Relaxed),
                jitter_us: stat.jitter_us.load(Ordering::Relaxed),
                done,
            };
            total = total.saturating_add(bytes);
            retrans = retrans.saturating_add(view.retrans);
            cwnd = cwnd.saturating_add(view.cwnd);
            if view.rtt_us > 0 {
                rtt_sum = rtt_sum.saturating_add(view.rtt_us);
                rtt_count += 1;
            }
            packets = packets.saturating_add(view.packets);
            lost = lost.saturating_add(view.lost);
            out_of_order = out_of_order.saturating_add(stat.out_of_order.load(Ordering::Relaxed));
            if view.jitter_us > jitter {
                jitter = view.jitter_us;
            }
            if sndbuf == 0 {
                sndbuf = stat.sndbuf.load(Ordering::Relaxed);
            }
            if rcvbuf == 0 {
                rcvbuf = stat.rcvbuf.load(Ordering::Relaxed);
            }
            if mss == 0 {
                mss = stat.mss.load(Ordering::Relaxed);
            }
            streams.push(view);
            id += 1;
        }

        if advance {
            let rate = (total.saturating_sub(self.last_total) as f64) * 8.0 / step;
            self.last_total = total;
            self.last_time = now;
            if self.history.len() >= HISTORY {
                self.history.remove(0);
            }
            self.history.push(rate);
            if rate > self.peak {
                self.peak = rate;
            }
            // The first second is ramp-up, which would make the low meaningless.
            if elapsed >= 1.0 && (self.low < 0.0 || rate < self.low) {
                self.low = rate;
            }
        }

        // A span under a millisecond says too little to divide by.
        let average = if elapsed > 0.001 { (total as f64) * 8.0 / elapsed } else { 0.0 };
        let current = if all_done { average } else { self.recent() };
        let cpu = sys::cpu_micros().saturating_sub(self.cpu_start);
        let cpu_pct = if now > 0.001 { (cpu as f64) / (now * 1_000_000.0) * 100.0 } else { 0.0 };
        let rtt_us = if rtt_count > 0 { rtt_sum / rtt_count } else { 0 };

        Snapshot {
            state,
            role: info.role,
            proto: info.proto,
            peer: info.peer.clone(),
            buflen: info.buflen,
            window_req: info.window_req,
            sndbuf,
            rcvbuf,
            mss,
            rate_limit_bps: info.rate_limit_bps,
            elapsed,
            duration: info.duration,
            total_bytes: total,
            cur_bps: current,
            avg_bps: average,
            peak_bps: self.peak,
            low_bps: if self.low < 0.0 { 0.0 } else { self.low },
            history: self.history.clone(),
            streams,
            retrans,
            rtt_us,
            cwnd,
            packets,
            lost,
            out_of_order,
            jitter_us: jitter,
            cpu_pct,
            remote: None,
            note: String::new(),
        }
    }

    /// The mean of the last few ticks, which is steadier than one tick.
    fn recent(&self) -> f64 {
        let count = if self.history.len() < SMOOTH { self.history.len() } else { SMOOTH };
        if count == 0 {
            return 0.0;
        }
        let mut sum = 0.0;
        let mut i = self.history.len() - count;
        while i < self.history.len() {
            if let Some(value) = self.history.get(i) {
                sum += *value;
            }
            i += 1;
        }
        sum / (count as f64)
    }

    /// The line for the interval that just ended, if one did. `force` ends it early.
    /// Intervals end at whole multiples of `info.interval` of active time, give or
    /// take half a tick, so they don't drift.
    pub fn interval_line(&mut self, snapshot: &Snapshot, info: &Info, force: bool) -> Option<String> {
        let span = snapshot.elapsed - self.mark_time;
        if span < 0.01 {
            return None;
        }
        if !force && snapshot.elapsed + tick_secs(info) * 0.5 < next_boundary(self.mark_time, info) {
            return None;
        }
        let bytes = snapshot.total_bytes.saturating_sub(self.mark_bytes);
        if force && bytes == 0 {
            return None;
        }
        let line = report::interval_line(
            self.mark_time,
            snapshot.elapsed,
            bytes,
            snapshot.retrans.saturating_sub(self.mark_retrans),
            snapshot.lost.saturating_sub(self.mark_lost),
            snapshot.packets.saturating_sub(self.mark_packets),
            info.udp,
        );
        self.mark_time = snapshot.elapsed;
        self.mark_bytes = snapshot.total_bytes;
        self.mark_retrans = snapshot.retrans;
        self.mark_lost = snapshot.lost;
        self.mark_packets = snapshot.packets;
        Some(line)
    }
}

/// The report interval, sanitised.
fn interval_of(info: &Info) -> f64 {
    if info.interval.is_finite() && info.interval > 0.0 { info.interval } else { 1.0 }
}

/// How often to sample, in seconds: at most 0.2 s, at least 0.05 s, and dividing the
/// interval evenly so interval lines fall on ticks.
fn tick_secs(info: &Info) -> f64 {
    let interval = interval_of(info);
    let mut parts = (interval / 0.2).ceil();
    if !(parts >= 1.0) {
        parts = 1.0;
    }
    if parts > 1.0e7 {
        parts = 1.0e7;
    }
    let tick = interval / parts;
    if tick < 0.05 { 0.05 } else { tick }
}

/// The first whole multiple of the interval after `mark` (the end of the last
/// interval line), allowing half a tick of lateness in `mark`.
fn next_boundary(mark: f64, info: &Info) -> f64 {
    let interval = interval_of(info);
    let mut done = ((mark + tick_secs(info) * 0.5) / interval).floor();
    if !(done >= 0.0) {
        done = 0.0;
    }
    if done > 1.0e12 {
        done = 1.0e12;
    }
    (done + 1.0) * interval
}

/// Milliseconds to wait from `now` until the next tick, with ticks at `anchor + k * tick`
/// (k >= 1) in seconds on the shared clock. A tick less than a quarter-tick away is skipped.
fn wait_ms(now: f64, anchor: f64, tick: f64) -> u32 {
    let mut ahead = (now - anchor) / tick;
    if !(ahead >= 0.0) {
        ahead = 0.0;
    }
    if ahead > 1.0e12 {
        ahead = 1.0e12;
    }
    let mut target = anchor + (ahead.floor() + 1.0) * tick;
    if target - now < tick * 0.25 {
        target += tick;
    }
    let ms = ((target - now) * 1000.0).ceil();
    if !(ms >= 1.0) {
        1
    } else if ms > 10_000.0 {
        10_000
    } else {
        ms as u32
    }
}

/// Shows the test until every stream is done, something fails, a signal arrives or `limit` seconds pass.
/// Returns true if a signal ended it.
pub fn watch(
    shared: &Arc<Shared>,
    info: &Info,
    sampler: &mut Sampler,
    ui: &mut Ui,
    signals: Option<&Signals>,
    limit: f64,
) -> bool {
    let tick = tick_secs(info);
    // Ticks run on a fixed grid: from the shared clock's start until the first data
    // moves, then from that moment, so the active time is a whole number of ticks.
    let mut anchor: f64 = 0.0;
    let mut anchored = false;
    // The header waits for the first sample, by when the sockets' real sizes are known.
    let mut headed = ui.tui;
    loop {
        if !anchored {
            if let Some(begin) = sampler.begin_secs() {
                anchor = begin;
                anchored = true;
            }
        }
        let ms = wait_ms(sampler.clock(), anchor, tick);
        let signalled = match signals {
            Some(set) => sys::wait_signal(set, ms),
            None => {
                thread::sleep(Duration::from_millis(ms as u64));
                false
            }
        };
        if signalled {
            if let Some(set) = signals {
                let _ = set.wait();
            }
            shared.request_stop();
            return true;
        }
        let snapshot = sampler.sample(shared, info, "running");
        if !headed && !ui.quiet {
            println!("{}", report::header(&snapshot));
            headed = true;
        }
        if ui.quiet {
        } else if ui.tui {
            ui.draw(&snapshot);
        } else if let Some(line) = sampler.interval_line(&snapshot, info, false) {
            println!("{}", line);
        }
        if shared.all_done() || shared.stopped() {
            return false;
        }
        if sampler.clock() > limit {
            shared.fail(String::from("the test did not finish in time"));
            return false;
        }
    }
}

/// Shows the end of a test: the last frame or interval, then the summary.
pub fn finish(
    shared: &Arc<Shared>,
    info: &Info,
    sampler: &mut Sampler,
    ui: &mut Ui,
    remote: Option<RemoteResult>,
    note: String,
) -> Snapshot {
    let mut snapshot = sampler.sample(shared, info, "done");
    snapshot.remote = remote;
    snapshot.note = note;
    if ui.quiet {
        return snapshot;
    }
    if ui.tui {
        ui.draw(&snapshot);
        ui.close();
    } else if let Some(line) = sampler.interval_line(&snapshot, info, true) {
        println!("{}", line);
    }
    println!("{}", report::summary(&snapshot));
    snapshot
}
