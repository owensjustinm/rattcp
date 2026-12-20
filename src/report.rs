//! Plain-text output in nuttcp's style, for pipes and `--plain`.
//! Every function returns its text without a trailing newline.

use std::fmt::Write as _;

use crate::model::{Snapshot, VERSION};
use crate::units::{fmt_bytes, fmt_rate};

const MIB: f64 = 1024.0 * 1024.0;

/// NaN, infinities and negatives become 0.
fn clean(value: f64) -> f64 {
    if value.is_finite() && value > 0.0 { value } else { 0.0 }
}

/// Megabits per second, 0 when the time is not positive.
fn mbps(bytes: u64, seconds: f64) -> f64 {
    let s = clean(seconds);
    if s > 0.0 { bytes as f64 * 8.0 / s / 1e6 } else { 0.0 }
}

/// Percentage of datagrams lost, guarded for zero.
fn loss_pct(lost: u64, packets: u64) -> f64 {
    let total = packets.saturating_add(lost);
    if total == 0 { 0.0 } else { lost as f64 * 100.0 / total as f64 }
}

/// A CPU percentage as a whole number.
fn whole_pct(pct: f64) -> u64 {
    let v = clean(pct).round();
    if v >= 1e9 { 1_000_000_000 } else { v as u64 }
}

/// `  112.3125 MB /   1.00 sec =  942.1235 Mbps`
fn volume(out: &mut String, bytes: u64, seconds: f64) {
    let _ = write!(
        out,
        "{:>10.4} MB / {:>6.2} sec = {:>9.4} Mbps",
        bytes as f64 / MIB,
        clean(seconds),
        mbps(bytes, seconds)
    );
}

/// One line describing the test: protocol, role, peer, buffer and window sizes, streams.
pub fn header(snap: &Snapshot) -> String {
    let mut out = String::new();
    let toward = if snap.role == "TX" { "to" } else { "from" };
    let peer = if snap.peer.is_empty() { "-" } else { snap.peer.as_str() };
    let _ = write!(
        out,
        "rattcp {}: {} {} {} {}: buflen {}, window ",
        VERSION,
        snap.proto,
        snap.role,
        toward,
        peer,
        fmt_bytes(snap.buflen as u64)
    );
    if snap.window_req == 0 {
        out.push_str("default");
    } else {
        out.push_str(fmt_bytes(snap.window_req as u64).as_str());
    }
    let _ = write!(
        out,
        " (sndbuf {}, rcvbuf {}), {} stream",
        fmt_bytes(snap.sndbuf),
        fmt_bytes(snap.rcvbuf),
        snap.streams.len()
    );
    if snap.streams.len() != 1 {
        out.push('s');
    }
    if snap.rate_limit_bps > 0 {
        let _ = write!(out, ", rate limit {}", fmt_rate(snap.rate_limit_bps as f64));
    }
    if snap.proto != "UDP" && snap.mss > 0 {
        let _ = write!(out, ", mss {}", snap.mss);
    }
    out
}

/// One interval report covering `t0..t1` seconds, nuttcp-style:
/// TCP ends in `N retrans`, UDP in `lost / sent ~drop/pkt P ~%loss`.
pub fn interval_line(
    t0: f64,
    t1: f64,
    bytes: u64,
    retrans_delta: u64,
    lost_delta: u64,
    packets_delta: u64,
    udp: bool,
) -> String {
    let mut out = String::new();
    let seconds = if t0.is_finite() && t1.is_finite() { t1 - t0 } else { 0.0 };
    volume(&mut out, bytes, seconds);
    if udp {
        let _ = write!(
            out,
            " {:>5} / {:>6} ~drop/pkt {:>5.2} ~%loss",
            lost_delta,
            packets_delta.saturating_add(lost_delta),
            loss_pct(lost_delta, packets_delta)
        );
    } else {
        let _ = write!(out, " {:>5} retrans", retrans_delta);
    }
    out
}

/// The final nuttcp-style result line. When this side sends and the far side
/// has reported, the receiver's byte count and time are the headline figure.
pub fn summary(snap: &Snapshot) -> String {
    let tx = snap.role == "TX";
    let udp = snap.proto == "UDP";
    let mut bytes = snap.total_bytes;
    let mut seconds = snap.elapsed;
    if tx {
        if let Some(r) = &snap.remote {
            bytes = r.bytes;
            if clean(r.seconds) > 0.0 {
                seconds = r.seconds;
            }
        }
    }
    let mut out = String::new();
    volume(&mut out, bytes, seconds);

    // CPU: this side's for its own role, the far side's for the other.
    let remote_cpu = match &snap.remote {
        Some(r) => Some(r.cpu_pct),
        None => None,
    };
    let (tx_cpu, rx_cpu) = if tx { (Some(snap.cpu_pct), remote_cpu) } else { (remote_cpu, Some(snap.cpu_pct)) };
    if let Some(pct) = tx_cpu {
        let _ = write!(out, " {} %TX", whole_pct(pct));
    }
    if let Some(pct) = rx_cpu {
        let _ = write!(out, " {} %RX", whole_pct(pct));
    }

    if udp {
        // Loss and jitter are the receiver's figures.
        let (mut lost, mut packets, mut jitter) = (snap.lost, snap.packets, snap.jitter_us);
        if tx {
            if let Some(r) = &snap.remote {
                lost = r.lost;
                packets = r.packets;
                jitter = r.jitter_us;
            }
        }
        let _ = write!(
            out,
            " {} / {} drop/pkt {:.2} %loss {:.3} msJitter",
            lost,
            packets.saturating_add(lost),
            loss_pct(lost, packets),
            jitter as f64 / 1e3
        );
    } else {
        // Retransmissions are the sender's figure.
        let mut retrans = snap.retrans;
        if !tx {
            if let Some(r) = &snap.remote {
                retrans = r.retrans;
            }
        }
        let _ = write!(out, " {} retrans", retrans);
        if snap.rtt_us > 0 {
            let _ = write!(out, " {:.2} msRTT", snap.rtt_us as f64 / 1e3);
        }
    }
    out
}
