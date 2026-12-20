//! `rattcp --diagnose`: runs the probes, one test after another over the ordinary
//! control protocol, and hands what they measured to `diag` for the verdict.
//!
//! | phase | what it sends                                   | what it is for            |
//! |-------|-------------------------------------------------|---------------------------|
//! | 1     | UDP trickle, 2 s                                | baseline loss and delay   |
//! | 2     | one TCP stream, 10 s, TCP_INFO every 20 ms      | where the time went       |
//! | 3     | UDP stepped from 0.5x to 2x the TCP rate, 18 s  | is there a fixed ceiling? |
//! | 4     | two UDP trains after 2 s and 8 s of silence     | how big a burst passes    |
//! | 5     | four TCP streams, 5 s                           | per flow, or all flows?   |
//!
//! Phases 3 to 5 run only when phase 2 leaves the network as the suspect, and phases
//! 4 and 5 only when phase 3 finds a ceiling. Client to server only.

use std::signal::Signals;
use std::time::Instant;

use crate::client::{self, Outcome};
use crate::diag::{self, Evidence, ProbeFacts, Step};
use crate::model::Config;
use crate::sys;
use crate::units::{fmt_bytes, fmt_micros, fmt_rate};

/// The UDP probes' payload, at most: fits any ordinary path without fragmenting.
const PROBE_PAYLOAD: usize = 1200;
/// The socket buffer asked for on UDP probe sockets, so the hosts drop nothing themselves.
const PROBE_WINDOW: u32 = 4 * 1024 * 1024;
const TCP_SECONDS: f64 = 10.0;
const PARALLEL_SECONDS: f64 = 5.0;
const PARALLEL_STREAMS: usize = 4;

/// IP and UDP header bytes on every probe datagram.
pub fn udp_overhead(ipv6: bool) -> u64 {
    if ipv6 { 48 } else { 28 }
}

/// IP and TCP header bytes (with timestamps) on every full segment.
fn tcp_overhead(ipv6: bool) -> u64 {
    if ipv6 { 72 } else { 52 }
}

/// Turns IP-layer rates into the payload rates the sender paces by.
pub fn payload_steps(steps: &[Step], length: usize, overhead: u64) -> Vec<Step> {
    let mut out: Vec<Step> = Vec::with_capacity(steps.len());
    let whole = (length as u64).saturating_add(overhead);
    for step in steps.iter() {
        let rate = if whole == 0 { step.rate_bps } else { ((step.rate_bps as u128) * (length as u128) / (whole as u128)) as u64 };
        out.push(Step { rate_bps: if step.rate_bps > 0 && rate == 0 { 1 } else { rate }, micros: step.micros });
    }
    out
}

fn total_seconds(steps: &[Step]) -> f64 {
    let mut micros: u64 = 0;
    for step in steps.iter() {
        micros = micros.saturating_add(step.micros);
    }
    (micros as f64) / 1.0e6
}

fn udp_config(base: &Config, steps: Vec<Step>, length: usize) -> Config {
    let mut cfg = base.clone();
    cfg.udp = true;
    cfg.reverse = false;
    cfg.streams = 1;
    cfg.buflen = length;
    cfg.window = if base.window > PROBE_WINDOW { base.window } else { PROBE_WINDOW };
    cfg.duration = total_seconds(steps.as_slice()) + 0.5;
    let mut top: u64 = 0;
    for step in steps.iter() {
        if step.rate_bps > top {
            top = step.rate_bps;
        }
    }
    cfg.rate_bps = top;
    cfg.nodelay = false;
    cfg.mss = 0;
    cfg.congestion = String::new();
    cfg.diag = true;
    cfg.steps = steps;
    cfg.quiet = true;
    cfg
}

fn tcp_config(base: &Config, streams: usize, seconds: f64, diag: bool) -> Config {
    let mut cfg = base.clone();
    cfg.udp = false;
    cfg.reverse = false;
    cfg.streams = streams;
    cfg.duration = seconds;
    cfg.rate_bps = 0;
    cfg.diag = diag;
    cfg.steps = Vec::new();
    cfg.quiet = true;
    cfg
}

/// The receiver's rate if it reported one, else the sender's: payload bits per second.
fn goodput(outcome: &Outcome) -> (f64, f64) {
    if let Some(remote) = &outcome.remote {
        if remote.seconds > 0.0 && remote.bytes > 0 {
            return ((remote.bytes as f64) * 8.0 / remote.seconds, remote.seconds);
        }
    }
    (outcome.local.avg_bps, outcome.local.elapsed)
}

fn remote_cpu(outcome: &Outcome) -> f64 {
    match &outcome.remote {
        Some(remote) => remote.cpu_pct,
        None => 0.0,
    }
}

fn signalled(signals: Option<&Signals>) -> bool {
    match signals {
        Some(set) => sys::wait_signal(set, 0),
        None => false,
    }
}

enum Stop {
    Interrupted,
    Failed(String),
}

/// One probe: `Err(Stop)` ends the diagnosis.
fn probe(cfg: &Config, signals: Option<&Signals>) -> Result<Outcome, Stop> {
    if signalled(signals) {
        eprintln!("rattcp: interrupted");
        return Err(Stop::Interrupted);
    }
    match client::exchange(cfg, signals) {
        Ok(Some(outcome)) => Ok(outcome),
        Ok(None) => Err(Stop::Interrupted),
        Err(message) => Err(Stop::Failed(message)),
    }
}

fn udp_probe(base: &Config, ip_steps: &[Step], length: usize, overhead: u64, signals: Option<&Signals>) -> Result<(Outcome, ProbeFacts), Stop> {
    let cfg = udp_config(base, payload_steps(ip_steps, length, overhead), length);
    let outcome = probe(&cfg, signals)?;
    if outcome.data.bins.is_empty() {
        return Err(Stop::Failed(String::from("the UDP probe did not arrive: the server saw none of its datagrams (is UDP to the data port blocked?)")));
    }
    let facts = diag::probe_facts(outcome.data.sent.as_slice(), outcome.data.steps.as_slice(), outcome.data.bins.as_slice(), overhead);
    Ok((outcome, facts))
}

/// Runs the diagnosis and returns the exit status: 0 with a verdict, 1 on failure, 130 on a signal.
pub fn run(base: &Config, signals: Option<&Signals>) -> u8 {
    match diagnose(base, signals) {
        Ok(()) => 0,
        Err(Stop::Interrupted) => 130,
        Err(Stop::Failed(message)) => {
            eprintln!("rattcp: {}", message);
            1
        }
    }
}

fn diagnose(base: &Config, signals: Option<&Signals>) -> Result<(), Stop> {
    let began = Instant::now();
    println!("rattcp diagnose: client -> {} (plain output; no dashboard in this mode)", base.host);
    println!("  It will send UDP faster than the path carries, on purpose. Use it only on networks you may test.");

    // Phase 1: a trickle, for the path's resting loss and delay spread. It goes first
    // because a UDP probe is also the kindest way to find an older server.
    println!("[1/5] baseline: UDP trickle for 2 s");
    let trickle = [Step { rate_bps: 200_000, micros: 2_000_000 }];
    let (first, idle) = udp_probe(base, &trickle, 200, 28, signals)?;
    let overhead = udp_overhead(first.ipv6);
    println!("      loss {:.2}%, delay spread {}", idle.base_loss * 100.0, fmt_micros(idle.base_spread_us));

    // Phase 2: one TCP stream.
    println!("[2/5] TCP: one stream for {:.0} s, TCP_INFO every 20 ms", TCP_SECONDS);
    let bulk = probe(&tcp_config(base, 1, TCP_SECONDS, true), signals)?;
    let tcp = diag::tcp_facts(bulk.data.tcp.as_slice());
    let (tcp_bps, tcp_seconds) = goodput(&bulk);
    let segment = if tcp.mss > 0 { tcp.mss } else { 1448 };
    let tcp_ip_bps = tcp_bps * ((segment + tcp_overhead(bulk.ipv6)) as f64) / (segment as f64);
    let algorithm = bulk.data.congestion.clone();
    println!(
        "      {} ({} samples), {:.2}% retransmitted, RTT {}, CPU {:.0}% here / {:.0}% there",
        fmt_rate(tcp_bps),
        tcp.samples,
        (tcp.retrans_ppm as f64) / 10_000.0,
        fmt_micros(tcp.rtt_us),
        bulk.local.cpu_pct,
        remote_cpu(&bulk)
    );
    if !(tcp_bps > 0.0) || tcp.samples < 2 {
        return Err(Stop::Failed(String::from("the TCP probe moved no data, so there is nothing to diagnose")));
    }

    let mut evidence = Evidence {
        tcp,
        tcp_bps,
        tcp_ip_bps,
        tcp_seconds,
        cpu_local: bulk.local.cpu_pct,
        cpu_remote: remote_cpu(&bulk),
        congestion: algorithm.clone(),
        window_req: base.window,
        sndbuf: bulk.local.sndbuf,
        idle_loss: idle.base_loss,
        idle_spread_us: idle.base_spread_us,
        probe: None,
        probe_cpu_remote: 0.0,
        burst: None,
        parallel: None,
        cap_bps: base.diag_cap,
        capped: false,
        skipped: String::new(),
    };

    if diag::first_cut(&evidence).is_some() {
        println!("[3/5] UDP steps: skipped");
        println!("[4/5] burst trains: skipped");
        println!("[5/5] parallel TCP: skipped");
        evidence.skipped = String::from("UDP probes skipped: the limit is not in the network, so they would only measure past it.");
    } else {
        // Phase 3: steps from half to twice the TCP rate, after a pause that lets any
        // token bucket refill.
        let (mut steps, capped) = diag::plan_steps(f2rate(tcp_ip_bps), base.diag_cap);
        evidence.capped = capped;
        let reference = match steps.first() {
            Some(step) => step.rate_bps.saturating_mul(2),
            None => 0,
        };
        let length = diag::probe_length(reference, PROBE_PAYLOAD);
        let (low, high) = match (steps.first(), steps.last()) {
            (Some(low), Some(high)) => (low.rate_bps, high.rate_bps),
            _ => (0, 0),
        };
        steps.insert(0, Step { rate_bps: 0, micros: 3_000_000 });
        println!(
            "[3/5] UDP steps: 3 s pause, then 6 x 2.5 s from {} to {}{}",
            fmt_rate(low as f64),
            fmt_rate(high as f64),
            if capped { " (held down by --diagnose-max-rate)" } else { "" }
        );
        let (stepped, mut facts) = udp_probe(base, steps.as_slice(), length, overhead, signals)?;
        evidence.probe_cpu_remote = remote_cpu(&stepped);
        describe(&facts);

        // TCP that is losing packets may sit far below the ceiling that causes the
        // loss, so twice its rate proves little: look higher once.
        if facts.limited == 0 && !capped && evidence.tcp.retrans_ppm >= 1_000 {
            let mut higher: Vec<Step> = Vec::with_capacity(4);
            higher.push(Step { rate_bps: 0, micros: 1_000_000 });
            let mut top = f2rate(tcp_ip_bps * 6.0);
            if top > base.diag_cap {
                top = base.diag_cap;
            }
            if (top as f64) > 2.4 * tcp_ip_bps {
                for hundredths in [50u64, 70, 100].iter() {
                    higher.push(Step { rate_bps: top.saturating_mul(*hundredths) / 100, micros: 2_500_000 });
                }
                println!("      TCP is losing packets but nothing limited the probe: trying up to {}", fmt_rate(top as f64));
                let length = diag::probe_length(top, PROBE_PAYLOAD);
                let (again, more) = udp_probe(base, higher.as_slice(), length, overhead, signals)?;
                evidence.probe_cpu_remote = remote_cpu(&again);
                describe(&more);
                facts = more;
            }
        }
        let rate = facts.rate_bps;
        let limited = facts.limited > 0;
        evidence.probe = Some(facts);

        // Phase 4: trains after silence, when the ceiling drops its excess: the bytes
        // that pass above the ceiling before the first loss are the burst allowance.
        if limited && diag::decide(&evidence).slug == "shallow" {
            let trains = diag::plan_trains(f2rate(rate), base.diag_cap);
            let train_rate = match trains.get(1) {
                Some(step) => step.rate_bps,
                None => 0,
            };
            println!("[4/5] burst trains: 3 s at {} after 2 s and after 8 s of silence", fmt_rate(train_rate as f64));
            let length = diag::probe_length(train_rate, PROBE_PAYLOAD);
            let cfg = udp_config(base, payload_steps(trains.as_slice(), length, overhead), length);
            let outcome = probe(&cfg, signals)?;
            let burst = diag::burst_facts(outcome.data.sent.as_slice(), outcome.data.steps.as_slice(), rate, overhead);
            println!(
                "      above the ceiling before the first loss: {} and {}{}",
                fmt_bytes(burst.first),
                fmt_bytes(burst.second),
                if burst.open_ended { " (a train saw no loss)" } else { "" }
            );
            evidence.burst = Some(burst);
        } else {
            println!("[4/5] burst trains: skipped (no drop-the-excess ceiling to measure)");
        }

        // Phase 5: several TCP streams, to see whether the ceiling is shared.
        let slug = diag::decide(&evidence).slug;
        if slug == "policer" || slug == "shaper" || slug == "shallow" {
            let streams = if base.streams > 1 { base.streams } else { PARALLEL_STREAMS };
            println!("[5/5] parallel TCP: {} streams for {:.0} s", streams, PARALLEL_SECONDS);
            let outcome = probe(&tcp_config(base, streams, PARALLEL_SECONDS, false), signals)?;
            let (bps, _) = goodput(&outcome);
            let total = bps * ((segment + tcp_overhead(outcome.ipv6)) as f64) / (segment as f64);
            println!("      {} in total", fmt_rate(bps));
            evidence.parallel = Some((streams, total));
        } else {
            println!("[5/5] parallel TCP: skipped (no fixed ceiling found)");
        }
    }

    let mut verdict = diag::decide(&evidence);
    if algorithm.starts_with("bbr") {
        verdict.lines.push(String::from(
            "The TCP probe used BBR, which paces itself under a policer: its low loss says little. Re-run with -C cubic for the TCP evidence.",
        ));
    }
    let title = format!(
        "Diagnosis (client -> server, 1 stream{}{}, {:.1} s)",
        if algorithm.is_empty() { "" } else { ", " },
        algorithm,
        (began.elapsed().as_millis() as f64) / 1000.0
    );
    println!();
    println!("{}", diag::render(title.as_str(), &evidence, &verdict));
    println!("{}", diag::machine_line(&verdict));
    Ok(())
}

fn f2rate(bps: f64) -> u64 {
    diag::f2u(bps)
}

fn describe(facts: &ProbeFacts) {
    for step in facts.steps.iter() {
        println!(
            "      offered {:>12}  delivered {:>12}  loss {:>5.1}%  delay +{}",
            fmt_rate(step.offered_bps),
            fmt_rate(step.delivered_bps),
            step.loss * 100.0,
            fmt_micros(step.delay_us)
        );
    }
}
