//! Parsing and formatting of sizes, rates and times.
//!
//! Every function here is total: bad input gives `None` or a harmless text,
//! never a panic (a panic aborts the whole process in Rattle).

use std::fmt::Write as _;

/// 2^64 as a float; anything at or above this does not fit in a `u64`.
const U64_LIMIT: f64 = 18446744073709551616.0;

/// Turns NaN, infinities and negatives into 0.
fn clean(value: f64) -> f64 {
    if value.is_finite() && value > 0.0 { value } else { 0.0 }
}

/// Splits an optional trailing ASCII letter off `text` (already trimmed).
/// Returns the number part and the lowercased letter, or 0 if there was none.
fn split_suffix(text: &str) -> (&str, u8) {
    let bytes = text.as_bytes();
    let n = bytes.len();
    if n == 0 {
        return (text, 0);
    }
    let last = match bytes.get(n - 1) {
        Some(b) => *b,
        None => return (text, 0),
    };
    if !last.is_ascii_alphabetic() {
        return (text, 0);
    }
    match text.get(0..n - 1) {
        Some(head) => (head.trim_end(), last.to_ascii_lowercase()),
        None => (text, 0),
    }
}

/// Parses a non-negative number (integer or decimal) and multiplies it by `mult`.
fn parse_scaled(number: &str, mult: u64) -> Option<u64> {
    if number.is_empty() {
        return None;
    }
    if let Ok(whole) = number.parse::<u64>() {
        return whole.checked_mul(mult);
    }
    let value = match number.parse::<f64>() {
        Ok(v) => v,
        Err(_) => return None,
    };
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let scaled = value * (mult as f64);
    if !scaled.is_finite() || scaled >= U64_LIMIT {
        return None;
    }
    Some(scaled.round() as u64)
}

/// Parses a byte count: a plain number is bytes; `k`, `m`, `g` (any case)
/// multiply by 1024, 1024^2, 1024^3. Decimals such as `1.5m` are accepted.
pub fn parse_size(text: &str) -> Option<u64> {
    let (number, suffix) = split_suffix(text.trim());
    let mult: u64 = match suffix {
        0 => 1,
        b'k' => 1024,
        b'm' => 1024 * 1024,
        b'g' => 1024 * 1024 * 1024,
        _ => return None,
    };
    parse_scaled(number, mult)
}

/// Parses a rate in bits per second: `k`, `m`, `g` (any case) multiply by
/// 1000, 10^6, 10^9. `0` means unlimited and parses as 0.
pub fn parse_rate(text: &str) -> Option<u64> {
    let (number, suffix) = split_suffix(text.trim());
    let mult: u64 = match suffix {
        0 => 1,
        b'k' => 1_000,
        b'm' => 1_000_000,
        b'g' => 1_000_000_000,
        _ => return None,
    };
    parse_scaled(number, mult)
}

/// Parses a positive, finite number of seconds, with an optional `s`, `m`
/// (minutes) or `h` (hours) suffix.
pub fn parse_seconds(text: &str) -> Option<f64> {
    let (number, suffix) = split_suffix(text.trim());
    let mult: f64 = match suffix {
        0 => 1.0,
        b's' => 1.0,
        b'm' => 60.0,
        b'h' => 3600.0,
        _ => return None,
    };
    if number.is_empty() {
        return None;
    }
    let value = match number.parse::<f64>() {
        Ok(v) => v,
        Err(_) => return None,
    };
    let seconds = value * mult;
    if seconds.is_finite() && seconds > 0.0 { Some(seconds) } else { None }
}

/// Splits a rate into its number text and unit: (`"943.21"`, `"Mbps"`).
/// Below 1000 bps the number is a whole count of bits.
pub fn rate_parts(bps: f64) -> (String, &'static str) {
    // Capped so an absurd value still prints as a short number.
    let v = clean(bps).min(1e18);
    let mut number = String::new();
    if v < 1_000.0 {
        let _ = write!(number, "{}", v.round() as u64);
        return (number, "bps");
    }
    let (scaled, unit) = if v < 1e6 {
        (v / 1e3, "Kbps")
    } else if v < 1e9 {
        (v / 1e6, "Mbps")
    } else if v < 1e12 {
        (v / 1e9, "Gbps")
    } else {
        (v / 1e12, "Tbps")
    };
    let _ = write!(number, "{:.2}", scaled);
    (number, unit)
}

/// Formats bits per second: `"943.21 Mbps"`, `"1.25 Gbps"`, `"0 bps"`.
pub fn fmt_rate(bps: f64) -> String {
    let (mut number, unit) = rate_parts(bps);
    number.push(' ');
    number.push_str(unit);
    number
}

/// Formats a byte count with 1024-based units: `"1.10 GB"`, `"512.00 KB"`, `"999 B"`.
pub fn fmt_bytes(bytes: u64) -> String {
    let mut out = String::new();
    if bytes < 1024 {
        let _ = write!(out, "{} B", bytes);
        return out;
    }
    let v = bytes as f64;
    let (scaled, unit) = if v < 1024.0 * 1024.0 {
        (v / 1024.0, "KB")
    } else if v < 1024.0 * 1024.0 * 1024.0 {
        (v / (1024.0 * 1024.0), "MB")
    } else if v < 1024.0 * 1024.0 * 1024.0 * 1024.0 {
        (v / (1024.0 * 1024.0 * 1024.0), "GB")
    } else {
        (v / (1024.0 * 1024.0 * 1024.0 * 1024.0), "TB")
    };
    let _ = write!(out, "{:.2} {}", scaled, unit);
    out
}

/// Formats a duration: `"12.3s"` under a minute, then `"1m05s"`, then `"2h03m05s"`.
pub fn fmt_time(seconds: f64) -> String {
    let s = clean(seconds);
    let mut out = String::new();
    if s < 59.95 {
        let _ = write!(out, "{:.1}s", s);
        return out;
    }
    let total: u64 = if s >= U64_LIMIT { u64::MAX } else { s.round() as u64 };
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        let _ = write!(out, "{}h{:02}m{:02}s", hours, minutes, secs);
    } else {
        let _ = write!(out, "{}m{:02}s", minutes, secs);
    }
    out
}

/// Formats microseconds: `"850 us"` below a millisecond, then `"1.25 ms"`,
/// `"12.4 ms"`, `"125 ms"`, and seconds from 10 s up.
pub fn fmt_micros(us: u64) -> String {
    let mut out = String::new();
    if us < 1_000 {
        let _ = write!(out, "{} us", us);
    } else if us < 10_000 {
        let _ = write!(out, "{:.2} ms", us as f64 / 1e3);
    } else if us < 100_000 {
        let _ = write!(out, "{:.1} ms", us as f64 / 1e3);
    } else if us < 10_000_000 {
        let _ = write!(out, "{} ms", (us + 500) / 1_000);
    } else {
        let _ = write!(out, "{:.1} s", us as f64 / 1e6);
    }
    out
}
