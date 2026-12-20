//! The control channel: one TCP connection carrying newline-terminated ASCII lines.
//!
//! ```text
//! client -> server   RATTCP 1 proto=tcp dir=tx streams=4 len=65536 win=0 time=10.000 rate=0 nodelay=0 tos=0 mss=0 cong=- port=5101
//! server -> client   OK 5101            (the data port to connect to)  or  ERR <message>
//!   ... data streams run ...
//!   (diagnose probes only)  STEP .. and SAMPLE .. lines: what the receiver saw
//! server -> client   RESULT bytes=.. secs=.. cpu=.. retrans=.. pkts=.. lost=.. ooo=.. jitter=.. sndbuf=.. rcvbuf=..
//! ```
//!
//! A request with `diag=1` is a `--diagnose` probe. A server that knows the key
//! answers `OK <port> diag=1` (or `ERR` if started with `--no-diagnose`); an older
//! server ignores the key and answers a bare `OK <port>`, which tells the client it
//! cannot diagnose. Nothing is added to the reply unless the request asked.
//!
//! `dir` is from the client's point of view: `tx` means the client sends.
//! Everything read here may come from an untrusted peer, so every field is
//! range-checked and nothing is indexed or sized from it.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::Instant;

use crate::args;
use crate::diag::{Bin, StepRecv};
use crate::model::{Config, RemoteResult};

pub const MAGIC: &str = "RATTCP";
pub const PROTO_VERSION: u64 = 1;
/// A sensible `limit` for `read_line` on the control channel.
pub const MAX_LINE: usize = 1024;

/// Builds the request line (without the newline).
pub fn encode_request(cfg: &Config) -> String {
    let proto = if cfg.udp { "udp" } else { "tcp" };
    let dir = if cfg.reverse { "rx" } else { "tx" };
    let nodelay = if cfg.nodelay { 1 } else { 0 };
    let cong = if cfg.congestion.is_empty() { "-" } else { cfg.congestion.as_str() };
    let diag = if cfg.diag { " diag=1" } else { "" };
    format!(
        "{} {} proto={} dir={} streams={} len={} win={} time={:.3} rate={} nodelay={} tos={} mss={} cong={} port={}{}",
        MAGIC,
        PROTO_VERSION,
        proto,
        dir,
        cfg.streams,
        cfg.buflen,
        cfg.window,
        cfg.duration,
        cfg.rate_bps,
        nodelay,
        cfg.tos,
        cfg.mss,
        cong,
        cfg.data_port,
        diag
    )
}

/// The fields of a request, before defaults are applied.
struct Request {
    udp: Option<bool>,
    reverse: Option<bool>,
    streams: Option<usize>,
    buflen: Option<u64>,
    window: Option<u32>,
    duration: Option<f64>,
    rate: Option<u64>,
    nodelay: Option<bool>,
    tos: Option<u32>,
    mss: Option<u32>,
    congestion: Option<String>,
    port: Option<u16>,
    diag: Option<bool>,
}

impl Request {
    fn new() -> Request {
        Request {
            udp: None,
            reverse: None,
            streams: None,
            buflen: None,
            window: None,
            duration: None,
            rate: None,
            nodelay: None,
            tos: None,
            mss: None,
            congestion: None,
            port: None,
            diag: None,
        }
    }
}

/// Parses and validates a request line from a client.
///
/// `proto`, `dir`, `streams`, `len` and `time` are required; the other known
/// keys default as in `Config::new()`; unknown keys are ignored; a repeated
/// key is an error. `port` is parsed, but the server may ignore it.
pub fn parse_request(line: &str) -> Result<Config, String> {
    let mut words = line.split_ascii_whitespace();
    if words.next().unwrap_or("") != MAGIC {
        return Err(String::from("not a rattcp request"));
    }
    let version = words.next().unwrap_or("");
    if parse_u64(version) != Some(PROTO_VERSION) {
        return Err(format!("unsupported protocol version (this side speaks {})", PROTO_VERSION));
    }
    let mut req = Request::new();
    for word in words {
        let (key, value) = match word.split_once('=') {
            Some(kv) => kv,
            None => return Err(String::from("malformed request field")),
        };
        request_field(&mut req, key, value)?;
    }
    build_config(req)
}

/// Stores one `key=value` pair.
fn request_field(req: &mut Request, key: &str, value: &str) -> Result<(), String> {
    match key {
        "proto" => set_once(&mut req.udp, key, parse_proto(value)?),
        "dir" => set_once(&mut req.reverse, key, parse_dir(value)?),
        "streams" => set_once(&mut req.streams, key, args::check_streams(field_u64(key, value)?)?),
        "len" => set_once(&mut req.buflen, key, field_u64(key, value)?),
        "win" => set_once(&mut req.window, key, args::check_window(field_u64(key, value)?)?),
        "time" => set_once(&mut req.duration, key, args::check_duration(parse_time(value)?)?),
        "rate" => set_once(&mut req.rate, key, field_u64(key, value)?),
        "nodelay" => set_once(&mut req.nodelay, key, parse_bool(key, value)?),
        "tos" => set_once(&mut req.tos, key, args::check_tos(field_u64(key, value)?)?),
        "mss" => set_once(&mut req.mss, key, parse_mss(value)?),
        "cong" => set_once(&mut req.congestion, key, parse_cong(value)?),
        "port" => set_once(&mut req.port, key, args::check_port(field_u64(key, value)?)?),
        "diag" => set_once(&mut req.diag, key, parse_bool(key, value)?),
        _ => Ok(()),
    }
}

fn set_once<T>(slot: &mut Option<T>, key: &str, value: T) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("request field '{}' is repeated", key));
    }
    *slot = Some(value);
    Ok(())
}

/// Applies defaults and the checks that need more than one field.
fn build_config(req: Request) -> Result<Config, String> {
    let mut cfg = Config::new();
    cfg.udp = required(req.udp, "proto")?;
    cfg.reverse = required(req.reverse, "dir")?;
    cfg.streams = required(req.streams, "streams")?;
    cfg.buflen = args::check_buflen(required(req.buflen, "len")?, cfg.udp)?;
    cfg.duration = required(req.duration, "time")?;
    args::check_memory(cfg.buflen, cfg.streams)?;
    cfg.window = req.window.unwrap_or(0);
    cfg.rate_bps = req.rate.unwrap_or(0);
    cfg.nodelay = req.nodelay.unwrap_or(false);
    cfg.tos = req.tos.unwrap_or(0);
    cfg.mss = req.mss.unwrap_or(0);
    cfg.congestion = req.congestion.unwrap_or(String::new());
    cfg.diag = req.diag.unwrap_or(false);
    if let Some(port) = req.port {
        cfg.data_port = port;
    }
    Ok(cfg)
}

fn required<T>(slot: Option<T>, key: &str) -> Result<T, String> {
    match slot {
        Some(v) => Ok(v),
        None => Err(format!("request lacks '{}'", key)),
    }
}

fn parse_proto(value: &str) -> Result<bool, String> {
    match value {
        "tcp" => Ok(false),
        "udp" => Ok(true),
        _ => Err(String::from("request has an unknown proto")),
    }
}

fn parse_dir(value: &str) -> Result<bool, String> {
    match value {
        "tx" => Ok(false),
        "rx" => Ok(true),
        _ => Err(String::from("request has an unknown dir")),
    }
}

fn parse_bool(key: &str, value: &str) -> Result<bool, String> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(format!("request field '{}' must be 0 or 1", key)),
    }
}

/// `0` leaves the MSS alone; anything else must be in range.
fn parse_mss(value: &str) -> Result<u32, String> {
    let n = field_u64("mss", value)?;
    if n == 0 { Ok(0) } else { args::check_mss(n) }
}

/// `-` means no congestion control was asked for.
fn parse_cong(value: &str) -> Result<String, String> {
    if value == "-" { Ok(String::new()) } else { args::check_congestion(value) }
}

/// Seconds as plain digits with an optional fraction: no sign, exponent, inf or nan.
fn parse_time(value: &str) -> Result<f64, String> {
    if value.is_empty() || value.len() > 32 {
        return Err(String::from("request has a malformed time"));
    }
    for b in value.bytes() {
        if !(b.is_ascii_digit() || b == b'.') {
            return Err(String::from("request has a malformed time"));
        }
    }
    match value.parse::<f64>() {
        Ok(secs) if secs.is_finite() => Ok(secs),
        _ => Err(String::from("request has a malformed time")),
    }
}

/// Strict decimal: digits only, no sign.
fn parse_u64(value: &str) -> Option<u64> {
    args::parse_decimal(value)
}

fn field_u64(key: &str, value: &str) -> Result<u64, String> {
    match parse_u64(value) {
        Some(n) => Ok(n),
        None => Err(format!("request field '{}' is not a whole number", key)),
    }
}

/// Builds the result line (without the newline).
pub fn encode_result(result: &RemoteResult) -> String {
    format!(
        "RESULT bytes={} secs={:.6} cpu={:.2} retrans={} pkts={} lost={} ooo={} jitter={} sndbuf={} rcvbuf={}",
        result.bytes,
        clean_float(result.seconds),
        clean_float(result.cpu_pct),
        result.retrans,
        result.packets,
        result.lost,
        result.out_of_order,
        result.jitter_us,
        result.sndbuf,
        result.rcvbuf
    )
}

/// NaN, infinities and negatives would be rejected by `parse_result`, so send 0.
fn clean_float(value: f64) -> f64 {
    if value.is_finite() && value >= 0.0 { value } else { 0.0 }
}

/// Parses a result line. Missing keys are 0 and unknown keys are ignored.
pub fn parse_result(line: &str) -> Result<RemoteResult, String> {
    let mut words = line.split_ascii_whitespace();
    if words.next().unwrap_or("") != "RESULT" {
        return Err(String::from("expected a RESULT line from the peer"));
    }
    let mut result = RemoteResult::new();
    for word in words {
        let (key, value) = match word.split_once('=') {
            Some(kv) => kv,
            None => return Err(String::from("malformed result field")),
        };
        result_field(&mut result, key, value)?;
    }
    Ok(result)
}

fn result_field(result: &mut RemoteResult, key: &str, value: &str) -> Result<(), String> {
    match key {
        "bytes" => result.bytes = result_u64(key, value)?,
        "secs" => result.seconds = result_f64(key, value)?,
        "cpu" => result.cpu_pct = result_f64(key, value)?,
        "retrans" => result.retrans = result_u64(key, value)?,
        "pkts" => result.packets = result_u64(key, value)?,
        "lost" => result.lost = result_u64(key, value)?,
        "ooo" => result.out_of_order = result_u64(key, value)?,
        "jitter" => result.jitter_us = result_u64(key, value)?,
        "sndbuf" => result.sndbuf = result_u64(key, value)?,
        "rcvbuf" => result.rcvbuf = result_u64(key, value)?,
        _ => {}
    }
    Ok(())
}

fn result_u64(key: &str, value: &str) -> Result<u64, String> {
    match parse_u64(value) {
        Some(n) => Ok(n),
        None => Err(format!("result field '{}' is not a whole number", key)),
    }
}

/// A finite, non-negative number.
fn result_f64(key: &str, value: &str) -> Result<f64, String> {
    if value.len() > 64 {
        return Err(format!("result field '{}' is too long", key));
    }
    match value.parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => Ok(v),
        _ => Err(format!("result field '{}' is not a finite non-negative number", key)),
    }
}

/// Parses the server's reply to a request: `OK <dataport>` or `ERR <message>`.
/// Also says whether the server confirmed a diagnose probe (`OK <dataport> diag=1`);
/// other words after the port are ignored.
pub fn parse_reply(line: &str) -> Result<(u16, bool), String> {
    if let Some(rest) = line.strip_prefix("OK ") {
        let mut words = rest.split_ascii_whitespace();
        let port = match parse_u64(words.next().unwrap_or("")) {
            Some(n) if n >= 1 && n <= 65535 => n as u16,
            _ => return Err(String::from("server sent an invalid data port")),
        };
        let mut diag = false;
        for word in words {
            if word == "diag=1" {
                diag = true;
            }
        }
        return Ok((port, diag));
    }
    if line == "ERR" {
        return Err(String::from("server refused the test"));
    }
    if let Some(message) = line.strip_prefix("ERR ") {
        return Err(format!("server refused the test: {}", message.trim()));
    }
    Err(String::from("unexpected reply from the server (is it a rattcp server?)"))
}

/// One receiver bin of a diagnose probe, as a line.
pub fn encode_sample(bin: &Bin) -> String {
    format!("SAMPLE {} {} {} {} {} {} {} {}", bin.step, bin.index, bin.bytes, bin.packets, bin.lost, bin.dmin, bin.dmed, bin.dmax)
}

/// One step of a diagnose probe as the receiver saw it, as a line.
pub fn encode_step(step: &StepRecv) -> String {
    format!(
        "STEP {} {} {} {} {} {} {} {}",
        step.id, step.packets, step.bytes, step.first_us, step.last_us, step.lost, step.fl_bytes, step.fl_us
    )
}

/// Eight whole numbers after `prefix`; None if the line is anything else.
fn eight(line: &str, prefix: &str) -> Option<[u64; 8]> {
    let rest = line.strip_prefix(prefix)?;
    let mut values = [0u64; 8];
    let mut count = 0;
    for word in rest.split_ascii_whitespace() {
        if count >= 8 {
            return None;
        }
        values[count] = parse_u64(word)?;
        count += 1;
    }
    if count == 8 { Some(values) } else { None }
}

pub fn parse_sample(line: &str) -> Option<Bin> {
    let v = eight(line, "SAMPLE ")?;
    if v[0] > 65535 {
        return None;
    }
    Some(Bin { step: v[0] as u32, index: v[1], bytes: v[2], packets: v[3], lost: v[4], dmin: v[5], dmed: v[6], dmax: v[7] })
}

pub fn parse_step(line: &str) -> Option<StepRecv> {
    let v = eight(line, "STEP ")?;
    if v[0] > 65535 {
        return None;
    }
    Some(StepRecv { id: v[0] as u32, packets: v[1], bytes: v[2], first_us: v[3], last_us: v[4], lost: v[5], fl_bytes: v[6], fl_us: v[7] })
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Reads one line, a byte at a time so nothing past the newline is consumed.
///
/// Strips a trailing `\r`. Fails with `InvalidData` if the line is longer than
/// `limit` bytes or holds anything but printable ASCII and tabs, and with
/// `UnexpectedEof` if the peer closes first.
///
/// With `deadline` None, a read timeout set on `stream` surfaces as the read's
/// own error (usually `WouldBlock`). With Some, read timeouts are retried and the
/// call fails with `TimedOut` once the deadline has passed; it is checked after
/// every read attempt, so set a short read timeout for it to be noticed promptly.
pub fn read_line(stream: &TcpStream, limit: usize, deadline: Option<Instant>) -> io::Result<String> {
    let mut reader: &TcpStream = stream;
    let mut line: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let attempt = reader.read(&mut byte);
        if let Some(end) = deadline {
            if Instant::now() >= end {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out reading a control line"));
            }
        }
        let n = match attempt {
            Ok(n) => n,
            Err(e) => {
                let kind = e.kind();
                if kind == io::ErrorKind::Interrupted {
                    continue;
                }
                if deadline.is_some() && (kind == io::ErrorKind::WouldBlock || kind == io::ErrorKind::TimedOut) {
                    continue;
                }
                return Err(e);
            }
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before the end of a line",
            ));
        }
        let b = byte[0];
        if b == b'\n' {
            break;
        }
        if line.len() >= limit {
            return Err(invalid_data("control line too long"));
        }
        if !allowed_byte(b) {
            return Err(invalid_data("control line is not printable ASCII"));
        }
        line.push(b);
    }
    strip_cr(&mut line)?;
    match String::from_utf8(line) {
        Ok(text) => Ok(text),
        Err(_) => Err(invalid_data("control line is not ASCII")),
    }
}

/// Printable ASCII, tab, and carriage return (checked again by `strip_cr`).
fn allowed_byte(b: u8) -> bool {
    b.is_ascii_graphic() || b == b' ' || b == b'\t' || b == b'\r'
}

/// Removes one trailing `\r`; a `\r` anywhere else is an error.
fn strip_cr(line: &mut Vec<u8>) -> io::Result<()> {
    let ends_with_cr = match line.as_slice().last() {
        Some(c) => *c == b'\r',
        None => false,
    };
    if ends_with_cr {
        line.pop();
    }
    for b in line.iter() {
        if *b == b'\r' {
            return Err(invalid_data("stray carriage return in control line"));
        }
    }
    Ok(())
}

/// Writes `line` and a newline in one `write_all`. Refuses a line holding a newline.
pub fn write_line(stream: &TcpStream, line: &str) -> io::Result<()> {
    for b in line.bytes() {
        if b == b'\n' || b == b'\r' {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "line holds a line break"));
        }
    }
    let mut out = String::with_capacity(line.len().saturating_add(1));
    out.push_str(line);
    out.push('\n');
    let mut writer: &TcpStream = stream;
    writer.write_all(out.as_bytes())
}
