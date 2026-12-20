//! Watches a running test: samples the shared counters on a timer, and shows them
//! either as a live dashboard or as one line per interval.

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
        Ui { tui, color, entered: false, frame: String::with_capacity(8192) }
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
    start: Instant,
    cpu_start: u64,
    last_time: f64,
    last_total: u64,
    last_bytes: Vec<u64>,
    last_rates: Vec<f64>,
    history: Vec<f64>,
    peak: f64,
    low: f64,
    /// When every stream was first seen done. Negative while any still runs.
    end_time: f64,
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
            end_time: -1.0,
            mark_time: 0.0,
            mark_bytes: 0,
            mark_retrans: 0,
            mark_lost: 0,
            mark_packets: 0,
        }
    }

    /// The seconds that the test has run, which stop counting once every stream is done.
    pub fn active_seconds(&self) -> f64 {
        if self.end_time >= 0.0 {
            self.end_time
        } else {
            self.start.elapsed().as_secs_f64()
        }
    }

    /// Reads every counter and works out the rates since the last call.
    pub fn sample(&mut self, shared: &Shared, info: &Info, state: &'static str) -> Snapshot {
        let now = self.start.elapsed().as_secs_f64();
        let all_done = shared.all_done();
        if all_done && self.end_time < 0.0 {
            self.end_time = now;
        }
        let step = now - self.last_time;
        let advance = step >= 0.02 && self.end_time < 0.0;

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
            if self.end_time > 0.001 {
                // Once the test is over, a stream shows its average.
                rate = (bytes as f64) * 8.0 / self.end_time;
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
            if now >= 1.0 && (self.low < 0.0 || rate < self.low) {
                self.low = rate;
            }
        }

        let elapsed = if self.end_time >= 0.0 { self.end_time } else { now };
        let average = if elapsed > 0.001 { (total as f64) * 8.0 / elapsed } else { 0.0 };
        let current = if self.end_time >= 0.0 { average } else { self.recent() };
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
    pub fn interval_line(&mut self, snapshot: &Snapshot, info: &Info, force: bool) -> Option<String> {
        let span = snapshot.elapsed - self.mark_time;
        if span < 0.01 {
            return None;
        }
        if !force && span + 0.001 < info.interval {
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

/// How often to sample, in milliseconds.
fn tick_ms(info: &Info) -> u32 {
    if info.interval < 0.2 {
        let ms = info.interval * 1000.0;
        if ms < 50.0 { 50 } else { ms as u32 }
    } else {
        200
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
    let tick = tick_ms(info);
    // The header waits for the first sample, by when the sockets' real sizes are known.
    let mut headed = ui.tui;
    loop {
        let signalled = match signals {
            Some(set) => sys::wait_signal(set, tick),
            None => {
                thread::sleep(Duration::from_millis(tick as u64));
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
        if !headed {
            println!("{}", report::header(&snapshot));
            headed = true;
        }
        if ui.tui {
            ui.draw(&snapshot);
        } else if let Some(line) = sampler.interval_line(&snapshot, info, false) {
            println!("{}", line);
        }
        if shared.all_done() || shared.stopped() {
            return false;
        }
        if snapshot.elapsed > limit {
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
    if ui.tui {
        ui.draw(&snapshot);
        ui.close();
    } else if let Some(line) = sampler.interval_line(&snapshot, info, true) {
        println!("{}", line);
    }
    println!("{}", report::summary(&snapshot));
    snapshot
}
