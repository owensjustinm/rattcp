//! Command-line parsing, in the style of nuttcp: short options take their value
//! either attached (`-w4m`) or as the next word (`-w 4m`), and every option has a
//! long form (`--window 4m` or `--window=4m`). Flags without values may be
//! bundled (`-tu`).
//!
//! The range checks are public because `proto` applies the same limits to what
//! a network peer asks for.

use crate::model::{
    Config, UiMode, DEFAULT_CTL_PORT, DEFAULT_DATA_PORT, MAX_STREAMS, UDP_HEADER, VERSION,
};
use crate::units;

/// The largest socket buffer (window) we ask for: 1 GiB.
pub const MAX_WINDOW: u64 = 1 << 30;
/// The largest TCP read/write length: 16 MiB.
pub const MAX_TCP_BUFLEN: u64 = 16 * 1024 * 1024;
/// The largest UDP payload over IPv4.
pub const MAX_UDP_BUFLEN: u64 = 65507;
pub const DEFAULT_TCP_BUFLEN: usize = 65536;
pub const DEFAULT_UDP_BUFLEN: usize = 1200;
/// The default per-stream rate for UDP, in bits per second.
pub const DEFAULT_UDP_RATE: u64 = 1_000_000;
pub const MIN_DURATION: f64 = 0.1;
pub const MAX_DURATION: f64 = 86400.0;
pub const MIN_INTERVAL: f64 = 0.1;
pub const MAX_INTERVAL: f64 = 86400.0;
pub const MIN_MSS: u64 = 88;
pub const MAX_MSS: u64 = 65495;
pub const MAX_CONGESTION_LEN: usize = 15;
pub const MAX_HOST_LEN: usize = 255;
/// The most buffer memory a test may ask for: `len` x `streams`, 256 MiB.
pub const MAX_BUFFER_MEMORY: u64 = 256 * 1024 * 1024;

/// What the command line asks for.
pub enum Parsed {
    Run(Config),
    Help,
    Version,
    /// `--selftest-diag`: run the diagnosis arithmetic on synthetic traffic.
    SelfTest,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Opt {
    Server,
    Once,
    Transmit,
    Receive,
    Udp,
    Window,
    Buflen,
    Time,
    Interval,
    Streams,
    Rate,
    DataPort,
    CtlPort,
    NoDelay,
    Tos,
    Mss,
    Congestion,
    Tui,
    Plain,
    Diagnose,
    DiagnoseMaxRate,
    NoDiagnose,
    SelfTest,
    Help,
    Version,
}

fn short_opt(c: u8) -> Option<Opt> {
    match c {
        b'S' => Some(Opt::Server),
        b'1' => Some(Opt::Once),
        b't' => Some(Opt::Transmit),
        b'r' => Some(Opt::Receive),
        b'u' => Some(Opt::Udp),
        b'w' => Some(Opt::Window),
        b'l' => Some(Opt::Buflen),
        b'T' => Some(Opt::Time),
        b'i' => Some(Opt::Interval),
        b'N' => Some(Opt::Streams),
        b'R' => Some(Opt::Rate),
        b'p' => Some(Opt::DataPort),
        b'P' => Some(Opt::CtlPort),
        b'D' => Some(Opt::NoDelay),
        b'c' => Some(Opt::Tos),
        b'M' => Some(Opt::Mss),
        b'C' => Some(Opt::Congestion),
        b'h' => Some(Opt::Help),
        b'V' => Some(Opt::Version),
        _ => None,
    }
}

fn long_opt(name: &str) -> Option<Opt> {
    match name {
        "server" => Some(Opt::Server),
        "once" => Some(Opt::Once),
        "transmit" => Some(Opt::Transmit),
        "receive" => Some(Opt::Receive),
        "udp" => Some(Opt::Udp),
        "window" => Some(Opt::Window),
        "buflen" => Some(Opt::Buflen),
        "time" => Some(Opt::Time),
        "interval" => Some(Opt::Interval),
        "streams" => Some(Opt::Streams),
        "rate" => Some(Opt::Rate),
        "port" => Some(Opt::DataPort),
        "ctl-port" => Some(Opt::CtlPort),
        "nodelay" => Some(Opt::NoDelay),
        "tos" => Some(Opt::Tos),
        "mss" => Some(Opt::Mss),
        "congestion" => Some(Opt::Congestion),
        "tui" => Some(Opt::Tui),
        "plain" => Some(Opt::Plain),
        "diagnose" => Some(Opt::Diagnose),
        "diagnose-max-rate" => Some(Opt::DiagnoseMaxRate),
        "no-diagnose" => Some(Opt::NoDiagnose),
        "selftest-diag" => Some(Opt::SelfTest),
        "help" => Some(Opt::Help),
        "version" => Some(Opt::Version),
        _ => None,
    }
}

fn takes_value(opt: Opt) -> bool {
    match opt {
        Opt::Window
        | Opt::Buflen
        | Opt::Time
        | Opt::Interval
        | Opt::Streams
        | Opt::Rate
        | Opt::DataPort
        | Opt::CtlPort
        | Opt::Tos
        | Opt::Mss
        | Opt::DiagnoseMaxRate
        | Opt::Congestion => true,
        _ => false,
    }
}

/// What has been seen so far. Options whose default depends on others are kept
/// as `Option`s until the end.
struct State {
    cfg: Config,
    host: Option<String>,
    buflen: Option<u64>,
    rate: Option<u64>,
}

/// Parses the arguments after the program name.
pub fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut st = State { cfg: Config::new(), host: None, buflen: None, rate: None };
    let mut i: usize = 0;
    let mut options_done = false;
    while i < args.len() {
        let arg = match args.get(i) {
            Some(a) => a.as_str(),
            None => break,
        };
        i += 1;
        if options_done || !arg.starts_with("-") || arg.len() == 1 {
            set_host(&mut st, arg)?;
            continue;
        }
        if arg == "--" {
            options_done = true;
            continue;
        }
        let done = if arg.starts_with("--") {
            parse_long(&mut st, args, &mut i, arg)?
        } else {
            parse_short(&mut st, args, &mut i, arg)?
        };
        if let Some(early) = done {
            return Ok(early);
        }
    }
    finish(st)
}

/// Handles one `--name` or `--name=value` word. Returns `Some` for help/version.
fn parse_long(
    st: &mut State,
    args: &[String],
    i: &mut usize,
    arg: &str,
) -> Result<Option<Parsed>, String> {
    let body = arg.get(2..).unwrap_or("");
    let (name, inline) = match body.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (body, None),
    };
    let opt = match long_opt(name) {
        Some(o) => o,
        None => return Err(format!("unknown option '{}' (see --help)", arg)),
    };
    let label = format!("--{}", name);
    if !takes_value(opt) {
        if inline.is_some() {
            return Err(format!("option '{}' takes no value", label));
        }
        return apply_flag(st, opt);
    }
    let value = match inline {
        Some(v) => v,
        None => next_value(args, i, label.as_str())?,
    };
    apply_value(st, opt, label.as_str(), value)?;
    Ok(None)
}

/// Handles one `-x`, `-xVALUE`, or bundled `-xyz` word.
fn parse_short(
    st: &mut State,
    args: &[String],
    i: &mut usize,
    arg: &str,
) -> Result<Option<Parsed>, String> {
    let bytes = arg.as_bytes();
    let mut k: usize = 1;
    while k < bytes.len() {
        let c = match bytes.get(k) {
            Some(c) => *c,
            None => break,
        };
        let opt = match short_opt(c) {
            Some(o) => o,
            None => return Err(unknown_short(arg, c)),
        };
        // `c` is ASCII, so `k + 1` is a character boundary.
        let label = format!("-{}", c as char);
        if takes_value(opt) {
            let rest = arg.get(k + 1..).unwrap_or("");
            let value = if rest.is_empty() { next_value(args, i, label.as_str())? } else { rest };
            apply_value(st, opt, label.as_str(), value)?;
            return Ok(None);
        }
        if let Some(early) = apply_flag(st, opt)? {
            return Ok(Some(early));
        }
        k += 1;
    }
    Ok(None)
}

fn unknown_short(arg: &str, c: u8) -> String {
    if c.is_ascii_graphic() {
        format!("unknown option '-{}' in '{}' (see --help)", c as char, arg)
    } else {
        format!("unknown option '{}' (see --help)", arg)
    }
}

/// Takes the next word as an option's value.
fn next_value<'a>(args: &'a [String], i: &mut usize, label: &str) -> Result<&'a str, String> {
    match args.get(*i) {
        Some(v) => {
            *i += 1;
            Ok(v.as_str())
        }
        None => Err(format!("option '{}' needs a value", label)),
    }
}

fn set_host(st: &mut State, arg: &str) -> Result<(), String> {
    if st.host.is_some() {
        return Err(format!("unexpected argument '{}' (only one HOST is allowed)", arg));
    }
    check_host(arg)?;
    st.host = Some(arg.to_string());
    Ok(())
}

/// A host is a name or an address: printable ASCII, no spaces, not an option.
pub fn check_host(host: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > MAX_HOST_LEN || host.starts_with("-") {
        return Err(format!("invalid HOST '{}'", host));
    }
    for b in host.bytes() {
        if !b.is_ascii_graphic() {
            return Err(String::from("invalid HOST: it must be printable ASCII without spaces"));
        }
    }
    Ok(())
}

/// Applies an option without a value. Returns `Some` for help/version.
fn apply_flag(st: &mut State, opt: Opt) -> Result<Option<Parsed>, String> {
    match opt {
        Opt::Server => st.cfg.server = true,
        Opt::Once => st.cfg.once = true,
        Opt::Transmit => st.cfg.reverse = false,
        Opt::Receive => st.cfg.reverse = true,
        Opt::Udp => st.cfg.udp = true,
        Opt::NoDelay => st.cfg.nodelay = true,
        Opt::Tui => st.cfg.ui = UiMode::Tui,
        Opt::Plain => st.cfg.ui = UiMode::Plain,
        Opt::Diagnose => st.cfg.diag = true,
        Opt::NoDiagnose => st.cfg.no_diag = true,
        Opt::SelfTest => return Ok(Some(Parsed::SelfTest)),
        Opt::Help => return Ok(Some(Parsed::Help)),
        Opt::Version => return Ok(Some(Parsed::Version)),
        _ => return Err(String::from("internal error: option needs a value")),
    }
    Ok(None)
}

/// Applies an option with a value, checking what can be checked on its own.
fn apply_value(st: &mut State, opt: Opt, label: &str, value: &str) -> Result<(), String> {
    match opt {
        Opt::Window => {
            let bytes = need(units::parse_size(value), label, value, "a size such as 256k or 4m")?;
            st.cfg.window = check_window(bytes)?;
        }
        Opt::Buflen => {
            let bytes = need(units::parse_size(value), label, value, "a size such as 1200 or 128k")?;
            st.buflen = Some(bytes);
        }
        Opt::Time => {
            let secs = need(units::parse_seconds(value), label, value, "seconds")?;
            st.cfg.duration = check_duration(secs)?;
        }
        Opt::Interval => {
            let secs = need(units::parse_seconds(value), label, value, "seconds")?;
            st.cfg.interval = check_interval(secs)?;
        }
        Opt::Streams => {
            let n = need(parse_decimal(value), label, value, "a whole number")?;
            st.cfg.streams = check_streams(n)?;
        }
        Opt::Rate => {
            let bps = need(units::parse_rate(value), label, value, "a rate such as 100m or 2.5g")?;
            st.rate = Some(bps);
        }
        Opt::DataPort => st.cfg.data_port = parse_port(label, value)?,
        Opt::CtlPort => st.cfg.ctl_port = parse_port(label, value)?,
        Opt::Tos => st.cfg.tos = parse_tos(value)?,
        Opt::Mss => {
            let n = need(parse_decimal(value), label, value, "a whole number")?;
            st.cfg.mss = check_mss(n)?;
        }
        Opt::Congestion => st.cfg.congestion = check_congestion(value)?,
        Opt::DiagnoseMaxRate => {
            let bps = need(units::parse_rate(value), label, value, "a rate such as 500m or 1g")?;
            if bps < 100_000 {
                return Err(String::from("--diagnose-max-rate must be at least 100k"));
            }
            st.cfg.diag_cap = bps;
        }
        _ => return Err(format!("option '{}' takes no value", label)),
    }
    Ok(())
}

/// Turns a failed parse into a message that names the option.
fn need<T>(parsed: Option<T>, label: &str, value: &str, wanted: &str) -> Result<T, String> {
    match parsed {
        Some(v) => Ok(v),
        None => Err(format!("invalid value '{}' for {} (expected {})", value, label, wanted)),
    }
}

fn parse_port(label: &str, value: &str) -> Result<u16, String> {
    let n = need(parse_decimal(value), label, value, "a port number")?;
    check_port(n)
}

/// Checks the combination of options and fills in defaults.
fn finish(st: State) -> Result<Parsed, String> {
    let mut cfg = st.cfg;
    if cfg.data_port == cfg.ctl_port {
        return Err(format!(
            "the data port and the control port are both {}; they must differ",
            cfg.data_port
        ));
    }
    if cfg.server {
        if st.host.is_some() {
            return Err(String::from("HOST is not allowed with -S (the server listens on all addresses)"));
        }
        if cfg.diag {
            return Err(String::from("--diagnose is run from the client; a server takes its probes unless started with --no-diagnose"));
        }
        return Ok(Parsed::Run(server_config(&cfg)));
    }
    if cfg.no_diag {
        return Err(String::from("--no-diagnose applies only to the server (-S)"));
    }
    if cfg.diag {
        if cfg.reverse {
            return Err(String::from(
                "--diagnose tests the client-to-server direction only: to diagnose the other direction, run rattcp -S here and rattcp --diagnose on the other host",
            ));
        }
        if cfg.udp {
            return Err(String::from("--diagnose runs its own TCP and UDP probes: leave out -u"));
        }
        if st.rate.is_some() && st.rate != Some(0) {
            return Err(String::from("--diagnose cannot be combined with -R (a rate limit of your own would be the thing it finds)"));
        }
    }
    cfg.host = match st.host {
        Some(h) => h,
        None => return Err(String::from("missing HOST (or use -S to run a server); see --help")),
    };
    if cfg.once {
        return Err(String::from("-1/--once applies only to the server (-S)"));
    }
    cfg.buflen = match st.buflen {
        Some(len) => check_buflen(len, cfg.udp)?,
        None => default_buflen(cfg.udp),
    };
    check_memory(cfg.buflen, cfg.streams)?;
    cfg.rate_bps = match st.rate {
        Some(bps) => bps,
        None => default_rate(cfg.udp),
    };
    if cfg.udp {
        check_udp_options(&cfg)?;
    }
    Ok(Parsed::Run(cfg))
}

/// A server takes its test parameters from each client, so it keeps only the
/// ports, `-1` and the interface mode.
fn server_config(given: &Config) -> Config {
    let mut cfg = Config::new();
    cfg.server = true;
    cfg.once = given.once;
    cfg.ctl_port = given.ctl_port;
    cfg.data_port = given.data_port;
    cfg.ui = given.ui;
    cfg.no_diag = given.no_diag;
    cfg
}

fn check_udp_options(cfg: &Config) -> Result<(), String> {
    if cfg.nodelay {
        return Err(String::from("-D/--nodelay applies only to TCP"));
    }
    if cfg.mss != 0 {
        return Err(String::from("-M/--mss applies only to TCP"));
    }
    if !cfg.congestion.is_empty() {
        return Err(String::from("-C/--congestion applies only to TCP"));
    }
    Ok(())
}

pub fn default_buflen(udp: bool) -> usize {
    if udp { DEFAULT_UDP_BUFLEN } else { DEFAULT_TCP_BUFLEN }
}

pub fn default_rate(udp: bool) -> u64 {
    if udp { DEFAULT_UDP_RATE } else { 0 }
}

/// Parses plain decimal digits only: no sign, no spaces, at most 20 digits.
pub fn parse_decimal(text: &str) -> Option<u64> {
    if text.is_empty() || text.len() > 20 {
        return None;
    }
    for b in text.bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
    }
    text.parse::<u64>().ok()
}

pub fn check_window(bytes: u64) -> Result<u32, String> {
    if bytes > MAX_WINDOW {
        return Err(format!("window {} bytes is too large (at most 1g)", bytes));
    }
    Ok(bytes as u32)
}

pub fn check_buflen(len: u64, udp: bool) -> Result<usize, String> {
    if udp {
        if len < UDP_HEADER as u64 || len > MAX_UDP_BUFLEN {
            return Err(format!(
                "UDP buffer length {} is out of range ({}..={})",
                len, UDP_HEADER, MAX_UDP_BUFLEN
            ));
        }
    } else if len < 1 || len > MAX_TCP_BUFLEN {
        return Err(format!("TCP buffer length {} is out of range (1..=16m)", len));
    }
    Ok(len as usize)
}

/// Refuses a test whose buffers (`buflen` per stream) would total more than 256 MiB.
/// Used for both the command line and a client's request.
pub fn check_memory(buflen: usize, streams: usize) -> Result<(), String> {
    let total = (buflen as u64).saturating_mul(streams as u64);
    if total > MAX_BUFFER_MEMORY {
        return Err(format!(
            "buffer length {} x {} streams is {} MiB of buffers; at most 256 MiB is allowed (use a smaller -l or fewer -N)",
            buflen,
            streams,
            total / (1024 * 1024)
        ));
    }
    Ok(())
}

pub fn check_duration(secs: f64) -> Result<f64, String> {
    if secs >= MIN_DURATION && secs <= MAX_DURATION {
        Ok(secs)
    } else {
        Err(String::from("test time must be from 0.1 to 86400 seconds"))
    }
}

pub fn check_interval(secs: f64) -> Result<f64, String> {
    if secs >= MIN_INTERVAL && secs <= MAX_INTERVAL {
        Ok(secs)
    } else {
        Err(String::from("report interval must be from 0.1 to 86400 seconds"))
    }
}

pub fn check_streams(n: u64) -> Result<usize, String> {
    if n >= 1 && n <= MAX_STREAMS as u64 {
        Ok(n as usize)
    } else {
        Err(format!("streams must be from 1 to {}", MAX_STREAMS))
    }
}

pub fn check_port(n: u64) -> Result<u16, String> {
    if n >= 1 && n <= 65535 {
        Ok(n as u16)
    } else {
        Err(format!("port {} is out of range (1..=65535)", n))
    }
}

/// Accepts decimal (`184`) or hexadecimal (`0xb8`), 0..=255.
pub fn parse_tos(text: &str) -> Result<u32, String> {
    let bad = format!("invalid TOS '{}' (expected 0..=255, decimal or 0x hex)", text);
    let hex = match text.strip_prefix("0x") {
        Some(h) => Some(h),
        None => text.strip_prefix("0X"),
    };
    let value = match hex {
        Some(h) => parse_hex(h),
        None => parse_decimal(text),
    };
    match value {
        Some(v) if v <= 255 => Ok(v as u32),
        _ => Err(bad),
    }
}

/// Parses 1 to 8 hexadecimal digits.
fn parse_hex(text: &str) -> Option<u64> {
    if text.is_empty() || text.len() > 8 {
        return None;
    }
    for b in text.bytes() {
        if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    match u32::from_str_radix(text, 16) {
        Ok(v) => Some(v as u64),
        Err(_) => None,
    }
}

pub fn check_tos(n: u64) -> Result<u32, String> {
    if n <= 255 { Ok(n as u32) } else { Err(format!("TOS {} is out of range (0..=255)", n)) }
}

pub fn check_mss(n: u64) -> Result<u32, String> {
    if n >= MIN_MSS && n <= MAX_MSS {
        Ok(n as u32)
    } else {
        Err(format!("MSS {} is out of range ({}..={})", n, MIN_MSS, MAX_MSS))
    }
}

/// A congestion control name: 1 to 15 ASCII letters, digits, `_` or `-`.
pub fn check_congestion(name: &str) -> Result<String, String> {
    let bad = format!("invalid congestion control name '{}'", name);
    if name.is_empty() || name.len() > MAX_CONGESTION_LEN {
        return Err(bad);
    }
    for b in name.bytes() {
        if !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return Err(bad);
        }
    }
    Ok(name.to_string())
}

/// The help text.
pub fn usage() -> String {
    format!(
        "rattcp {} - TCP/UDP throughput tester with a live terminal dashboard

USAGE:
    rattcp -S [-1] [-P PORT] [-p PORT] [--tui|--plain]     run a server
    rattcp [OPTIONS] HOST                                  run a test against HOST
    rattcp --diagnose [OPTIONS] HOST                       say what limits throughput to HOST

MODES:
    -S, --server             Run as a server; test parameters come from each client
    -1, --once               Server: exit after one test
    -t, --transmit           Client sends, server receives (default)
    -r, --receive            Reverse: server sends, client receives
    -u, --udp                Use UDP instead of TCP

TEST PARAMETERS (client):
    -T, --time SECS          Test duration (default 10, 0.1..=86400)
    -i, --interval SECS      Report interval (default 1, at least 0.1)
    -N, --streams N          Parallel streams (default 1, at most {})
    -l, --buflen SIZE        Bytes per write, or per datagram
                             (default 65536 TCP, 1200 UDP; UDP 20..=65507, TCP up to 16m;
                             buflen x streams at most 256m)
    -w, --window SIZE        Socket send/receive buffer (default: system's; at most 1g)
    -R, --rate RATE          Per-stream rate limit in bits/s
                             (default unlimited for TCP, 1m for UDP; 0 = unlimited)

TCP / IP OPTIONS (client):
    -D, --nodelay            Disable Nagle's algorithm (TCP_NODELAY)
    -c, --tos TOS            IP type-of-service byte, decimal or 0x hex (0..=255)
    -M, --mss MSS            TCP maximum segment size (88..=65495)
    -C, --congestion NAME    TCP congestion control, e.g. cubic or bbr

DIAGNOSIS:
        --diagnose           Client: run about a minute of TCP and UDP probes towards HOST
                             and report what limits throughput (window, buffer, host,
                             a policer-like limit, a rate-limited queue, loss, ...).
                             Client-to-server only; -w, -l, -M, -c, -C apply to its TCP
                             probes. It sends UDP above the measured rate on purpose:
                             use it only on networks you are allowed to test. The server must
                             keep running between probes (not -1).
        --diagnose-max-rate RATE
                             The most any UDP probe may offer (default 1g)
        --no-diagnose        Server: refuse diagnose probes

PORTS:
    -P, --ctl-port PORT      Control port (default {})
    -p, --port PORT          Data port (default {}); the server's choice wins

OUTPUT:
        --tui                Force the live dashboard
        --plain              Force plain line-per-interval output
                             (default: dashboard if stdout is a terminal)
    -h, --help               Show this help
    -V, --version            Show the version

SIZE takes k, m or g (x1024): 64k, 4m. RATE takes k, m or g (x1000 bits/s): 100m, 2.5g.
Short options accept the value attached or separate: -w4m or -w 4m.
Long options accept --window=4m or --window 4m.

EXAMPLES:
    rattcp -S                       server on the default ports
    rattcp server.example           10 s TCP test, client sends
    rattcp -w 4m -N 4 server        4 streams with 4 MiB socket buffers
    rattcp -r -T 30 server          server sends for 30 s
    rattcp -u -R 100m server        UDP at 100 Mbit/s per stream
    rattcp -u -l 8000 -R 1g server  UDP, 8000-byte datagrams, 1 Gbit/s
    rattcp --diagnose server        what is limiting throughput to server?",
        VERSION, MAX_STREAMS, DEFAULT_CTL_PORT, DEFAULT_DATA_PORT
    )
}
