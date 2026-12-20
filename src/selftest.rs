//! `--selftest-diag`: runs the diagnosis arithmetic (`diag`) on made-up traffic whose
//! cause is known, and on a few sums with known answers. No sockets.
//!
//! The traffic comes from small models of a path: a token-bucket policer, a queue
//! drained at a fixed rate, random loss, a link shared with other traffic, and
//! nothing at all. Each is probed the way `diagnose` probes a real path.

use crate::diag::{self, Collector, Evidence, Step, StepRecv, StepSent, TcpFacts, TcpSample};
use crate::diagnose::payload_steps;

const OVERHEAD: u64 = 28;
/// The made-up path's one-way delay, microseconds.
const PATH_US: u64 = 10_000;

#[derive(Clone, Copy)]
enum Net {
    Open,
    /// Rate in bits/s, burst in bytes.
    Policer(u64, u64),
    /// Rate in bits/s, queue in bytes.
    Shaper(u64, u64),
    /// Loss in parts per million.
    Random(u64),
    /// Capacity and other traffic, bits/s: a FIFO that drops in proportion.
    Shared(u64, u64),
}

struct Path {
    net: Net,
    tokens: u64,
    last_us: u64,
    /// When the queue's last byte leaves, nanoseconds.
    free_ns: u64,
    seed: u64,
    clock_us: u64,
    sequence: u64,
    collector: Collector,
}

impl Path {
    fn new(net: Net) -> Path {
        let tokens = match net {
            Net::Policer(_, burst) => burst,
            _ => 0,
        };
        Path { net, tokens, last_us: 0, free_ns: 0, seed: 0x2545_f491_4f6c_dd1d, clock_us: 0, sequence: 0, collector: Collector::new() }
    }

    /// A pseudo-random number below 1,000,000.
    fn random(&mut self) -> u64 {
        self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.seed >> 33) % 1_000_000
    }

    /// Sends `steps` (payload rates) with `length`-byte datagrams; returns what was sent.
    fn send(&mut self, steps: &[Step], length: u64) -> Vec<StepSent> {
        let wire = length + OVERHEAD;
        let mut sent: Vec<StepSent> = Vec::new();
        let mut id: u32 = 0;
        for step in steps.iter() {
            id += 1;
            if step.rate_bps == 0 {
                self.clock_us += step.micros;
                continue;
            }
            let begin = self.clock_us;
            let mut record = StepSent { id, rate_bps: step.rate_bps, packets: 0, bytes: 0, micros: step.micros };
            let offered = step.rate_bps.saturating_mul(wire) / length;
            loop {
                // The time the next datagram is due, as the real pacer works it out.
                let due = (record.bytes as u128) * 8_000_000 / (step.rate_bps as u128);
                if due >= step.micros as u128 {
                    break;
                }
                let t = begin + (due as u64);
                let jitter = self.random() % 200;
                let arrival = match self.net {
                    Net::Open => Some(t + PATH_US + jitter),
                    Net::Policer(rate, burst) => {
                        let (left, pass) = diag::bucket_step(self.tokens, burst, rate, t - self.last_us, wire);
                        self.tokens = left;
                        self.last_us = t;
                        if pass { Some(t + PATH_US + jitter) } else { None }
                    }
                    Net::Shaper(rate, queue) => {
                        let now = t * 1000;
                        let backlog = self.free_ns.saturating_sub(now);
                        let queued = ((backlog as u128) * (rate as u128) / 8_000_000_000) as u64;
                        if queued > queue {
                            None
                        } else {
                            let service = wire * 8_000_000_000 / rate;
                            let from = if self.free_ns > now { self.free_ns } else { now };
                            self.free_ns = from + service;
                            Some(self.free_ns / 1000 + PATH_US)
                        }
                    }
                    Net::Random(ppm) => {
                        if self.random() < ppm { None } else { Some(t + PATH_US + jitter) }
                    }
                    Net::Shared(capacity, cross) => {
                        let load = offered + cross;
                        let drop = if load > capacity { (load - capacity) * 1_000_000 / load } else { 0 };
                        let wait = if load > capacity { 20_000 } else { 0 };
                        if self.random() < drop { None } else { Some(t + PATH_US + wait + jitter * 20) }
                    }
                };
                if let Some(arrival) = arrival {
                    self.collector.packet(id, self.sequence, arrival, t, length);
                }
                self.sequence += 1;
                record.packets += 1;
                record.bytes += length;
            }
            self.clock_us = begin + step.micros;
            sent.push(record);
        }
        sent
    }
}

fn tcp(retrans_ppm: u64, events: u64, segments: u64) -> TcpFacts {
    TcpFacts {
        samples: 500,
        span_us: 10_000_000,
        timers: true,
        app_ppm: 10_000,
        rwnd_ppm: 20_000,
        sndbuf_ppm: 0,
        net_ppm: 970_000,
        rtt_us: 21_000,
        min_rtt_us: 20_000,
        mss: 1448,
        snd_wnd: 3_000_000,
        segments,
        retrans: segments * retrans_ppm / 1_000_000,
        retrans_ppm,
        timeouts: 0,
        loss_events: events,
        pacing_cap_bps: 0,
        passive: -1,
    }
}

fn evidence(facts: TcpFacts, tcp_ip_bps: f64) -> Evidence {
    Evidence {
        tcp: facts,
        tcp_bps: tcp_ip_bps * 1448.0 / 1500.0,
        tcp_ip_bps,
        tcp_seconds: 10.0,
        cpu_local: 12.0,
        cpu_remote: 9.0,
        congestion: String::from("cubic"),
        window_req: 0,
        sndbuf: 2_000_000,
        idle_loss: 0.0,
        idle_spread_us: 60,
        probe: None,
        probe_cpu_remote: 20.0,
        burst: None,
        parallel: None,
        cap_bps: 1_000_000_000,
        capped: false,
        skipped: String::new(),
    }
}

/// Probes a made-up path the way `diagnose` does and returns the verdict.
fn probe(net: Net, facts: TcpFacts, tcp_ip_bps: f64) -> diag::Diagnosis {
    let mut e = evidence(facts, tcp_ip_bps);
    let (mut plan, _) = diag::plan_steps(diag::f2u(tcp_ip_bps), e.cap_bps);
    let length = diag::probe_length(diag::f2u(tcp_ip_bps), 1200);
    plan.insert(0, Step { rate_bps: 0, micros: 3_000_000 });
    let mut path = Path::new(net);
    let sent = path.send(payload_steps(plan.as_slice(), length, OVERHEAD).as_slice(), length as u64);
    let (bins, steps) = path.collector.finish();
    let found = diag::probe_facts(sent.as_slice(), steps.as_slice(), bins.as_slice(), OVERHEAD);
    let rate = found.rate_bps;
    e.probe = Some(found);
    if diag::decide(&e).slug == "shallow" {
        let trains = diag::plan_trains(diag::f2u(rate), e.cap_bps);
        let length = diag::probe_length(diag::f2u(rate * 2.0), 1200);
        // The same path, carried on: whatever it holds (tokens, queue) is as the steps left it.
        let mut again = Path::new(net);
        again.tokens = 0;
        let sent = again.send(payload_steps(trains.as_slice(), length, OVERHEAD).as_slice(), length as u64);
        let (_, steps): (Vec<diag::Bin>, Vec<StepRecv>) = again.collector.finish();
        e.burst = Some(diag::burst_facts(sent.as_slice(), steps.as_slice(), rate, OVERHEAD));
    }
    let slug = diag::decide(&e).slug;
    if slug == "policer" || slug == "shaper" || slug == "shallow" {
        e.parallel = Some((4, rate * 0.97));
    }
    diag::decide(&e)
}

fn near(value: u64, target: u64, percent: u64) -> bool {
    let gap = if value > target { value - target } else { target - value };
    gap.saturating_mul(100) <= target.saturating_mul(percent)
}

struct Tally {
    failed: u32,
    run: u32,
}

impl Tally {
    fn check(&mut self, name: &str, ok: bool, detail: String) {
        self.run += 1;
        if !ok {
            self.failed += 1;
        }
        println!("{}  {}: {}", if ok { "ok  " } else { "FAIL" }, name, detail);
    }
}

fn verdict_text(d: &diag::Diagnosis) -> String {
    diag::machine_line(d)
}

/// Runs every check, printing one line each. Returns the exit status.
pub fn run() -> u8 {
    let mut t = Tally { failed: 0, run: 0 };

    // ---- sums with known answers ----
    t.check("isqrt", diag::isqrt(0) == 0 && diag::isqrt(15) == 3 && diag::isqrt(16) == 4 && diag::isqrt(u128::MAX) == u64::MAX as u128, String::from("0, 15, 16, 2^128-1"));
    t.check("delta_u32 wraps", diag::delta_u32(0xffff_fff0, 0x10) == 0x20 && diag::delta_u32(5, 9) == 4, String::from("0xfffffff0 -> 0x10 is 32"));
    t.check(
        "fraction_ppm",
        diag::fraction_ppm(1, 0) == 0 && diag::fraction_ppm(5, 10) == 500_000 && diag::fraction_ppm(20, 10) == 1_000_000 && diag::fraction_ppm(u64::MAX, u64::MAX) == 1_000_000,
        String::from("zero whole, half, over, extremes"),
    );
    // 1448-byte segments, 20 ms, one loss event per 10,000: (1448*8/0.02) * 1.2247 * 100 = 70.9 Mbit/s.
    let mathis = diag::mathis_bps(1448, 20_000, 1, 10_000);
    t.check("mathis", near(mathis, 70_940_000, 1) && diag::mathis_bps(0, 1, 1, 1) == 0 && diag::mathis_bps(1448, 0, 1, 1) == 0, format!("{} bit/s (expected about 70.9 Mbit/s)", mathis));
    // CUBIC at 100 ms and 1e-6: 1.054 * (0.1/1e-6)^0.75 = 5927 segments -> 686.6 Mbit/s.
    let cubic = diag::cubic_bps(1448, 100_000, 1, 1_000_000);
    t.check("cubic", near(cubic, 686_600_000, 2), format!("{} bit/s (expected about 687 Mbit/s)", cubic));
    // The bucket never holds more than its burst and never passes what it lacks.
    let mut tokens: u64 = 3000;
    let mut held = true;
    let mut passed: u64 = 0;
    let mut i = 0;
    while i < 20_000 {
        let (left, pass) = diag::bucket_step(tokens, 3000, 8_000_000, 500, 1000);
        held = held && left <= 3000 && (!pass || left <= 2000);
        tokens = left;
        if pass {
            passed += 1;
        }
        i += 1;
    }
    // 1000-byte packets every 500 us offer 16 Mbit/s to an 8 Mbit/s bucket: half pass.
    t.check("bucket_step", held && near(passed, 10_000, 1), format!("{} of 20000 passed (expected about 10000)", passed));
    let line = diag::linear_fit(&[1.0, 2.0, 3.0, 4.0], &[3.0, 5.0, 7.0, 9.0]);
    t.check(
        "linear_fit",
        match line {
            Some(fit) => fit.slope > 1.999 && fit.slope < 2.001 && fit.max_residual < 0.001,
            None => false,
        } && diag::linear_fit(&[1.0, 1.0, 1.0], &[1.0, 2.0, 3.0]).is_none(),
        String::from("y = 1 + 2x; no spread in x gives no fit"),
    );

    // ---- where the time went, from made-up TCP_INFO samples ----
    let mut samples: Vec<TcpSample> = Vec::new();
    let mut i: u64 = 0;
    while i <= 500 {
        let mut s = TcpSample::new();
        s.t_us = i * 20_000;
        s.filled = 248;
        s.rtt_us = 40_000;
        s.min_rtt_us = 39_500;
        s.mss = 1448;
        s.snd_wnd = 262_144;
        s.busy_us = i * 20_000;
        s.rwnd_us = i * 18_000;
        s.data_segs_out = (0xffff_ff00u64 + i * 90) & 0xffff_ffff;
        s.bytes_acked = i * 90 * 1448;
        samples.push(s);
        i += 1;
    }
    let facts = diag::tcp_facts(samples.as_slice());
    t.check(
        "attribution",
        facts.rwnd_ppm == 900_000 && facts.app_ppm == 0 && facts.net_ppm == 100_000 && facts.segments == 45_000 && facts.loss_events == 0,
        format!("rwnd {} ppm, net {} ppm, app {} ppm, {} segments across a counter wrap", facts.rwnd_ppm, facts.net_ppm, facts.app_ppm, facts.segments),
    );
    let mut e = evidence(facts, 52_000_000.0);
    let d = diag::decide(&e);
    t.check("receiver window", d.slug == "rwnd-limited" && d.confidence == "high", verdict_text(&d));
    e.cpu_local = 99.0;
    let d = diag::decide(&e);
    t.check("busy host", d.slug == "host-limited", verdict_text(&d));
    let empty = diag::tcp_facts(&[]);
    t.check("no samples", empty.samples == 0 && !empty.timers, String::from("an empty series gives no claims"));

    // ---- made-up paths ----
    let d = probe(Net::Policer(50_000_000, 500_000), tcp(80_000, 40, 35_000), 42_000_000.0);
    t.check(
        "ideal policer",
        d.slug == "policer" && d.confidence == "high" && near(d.rate_bps, 50_000_000, 3) && near(d.burst_bytes, 500_000, 20) && d.flow == "aggregate",
        verdict_text(&d),
    );
    let d = probe(Net::Shaper(50_000_000, 1_250_000), tcp(2_000, 6, 40_000), 49_500_000.0);
    t.check(
        "ideal shaper",
        d.slug == "shaper" && near(d.rate_bps, 50_000_000, 3) && near(d.qdelay_us, 200_000, 15),
        verdict_text(&d),
    );
    let d = probe(Net::Policer(50_000_000, 3_000), tcp(120_000, 60, 30_000), 30_000_000.0);
    t.check("small-burst policer", d.slug == "shallow" && near(d.rate_bps, 50_000_000, 3), verdict_text(&d));
    let d = probe(Net::Shaper(50_000_000, 6_000), tcp(60_000, 50, 30_000), 36_000_000.0);
    t.check("shallow queue", d.slug == "shallow", verdict_text(&d));
    let d = probe(Net::Open, tcp(0, 0, 80_000), 95_000_000.0);
    t.check("open path", d.slug == "no-limit" && d.rate_bps == 0, verdict_text(&d));
    // 0.1% loss in 80,000 segments is 80 events; the models then predict about
    // 22 Mbit/s at 21 ms, so a measured 20 Mbit/s is "what loss allows".
    let d = probe(Net::Random(1_000), tcp(1_000, 80, 80_000), 20_000_000.0);
    t.check("random loss", d.slug == "random-loss" && d.confidence == "consistent", verdict_text(&d));
    let d = probe(Net::Random(80_000), tcp(80_000, 400, 20_000), 3_000_000.0);
    t.check("heavy random loss", d.slug == "random-loss", verdict_text(&d));
    let d = probe(Net::Shared(100_000_000, 60_000_000), tcp(5_000, 30, 40_000), 45_000_000.0);
    t.check("shared link", d.slug == "congestion", verdict_text(&d));

    println!("{} checks, {} failed", t.run, t.failed);
    if t.failed == 0 { 0 } else { 1 }
}
