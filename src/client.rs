//! The client: asks a server for a test over the control connection, opens the
//! data streams, and shows the result.

use std::io;
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::signal::Signals;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::model::{Config, DiagData, RemoteResult, Shared, Snapshot, UiMode};
use crate::monitor::{self, Info, Sampler, Ui};
use crate::proto;
use crate::sys;
use crate::worker;

/// Runs one test and returns the process's exit status.
pub fn run(cfg: &Config, signals: Option<&Signals>) -> u8 {
    match test(cfg, signals) {
        Ok(status) => status,
        Err(message) => {
            eprintln!("rattcp: {}", message);
            1
        }
    }
}

fn explain<T>(result: io::Result<T>, what: &str) -> Result<T, String> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => Err(format!("{}: {}", what, error)),
    }
}

/// How long to wait for a TCP connection, the server's reply, and its closing report.
const CONNECT_SECONDS: u64 = 10;
const REPLY_SECONDS: u64 = 10;
const RESULT_SECONDS: u64 = 15;
/// The read timeout while waiting on the control connection, so Ctrl-C is noticed.
const WAIT_SLICE_MS: u64 = 250;

/// Ctrl-C (or SIGTERM) before the test started: no summary to show.
fn stopped() -> Option<Outcome> {
    eprintln!("rattcp: interrupted");
    None
}

fn is_interrupted(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Interrupted
}

fn test(cfg: &Config, signals: Option<&Signals>) -> Result<u8, String> {
    match exchange(cfg, signals)? {
        Some(_) => Ok(0),
        None => Ok(130),
    }
}

/// What one finished test produced.
pub struct Outcome {
    /// This side's closing figures.
    pub local: Snapshot,
    /// The server's closing report, if it sent one.
    pub remote: Option<RemoteResult>,
    /// A diagnose probe's extra measurements: this side's (TCP samples, steps sent)
    /// with the server's (bins and steps received) filled in.
    pub data: DiagData,
    pub ipv6: bool,
}

/// Runs one test against the server. `Ok(None)` means a signal interrupted it (and
/// has been reported); `Err` is a failure to report.
pub fn exchange(cfg: &Config, signals: Option<&Signals>) -> Result<Option<Outcome>, String> {
    let control_address = explain(sys::resolve(cfg.host.as_str(), cfg.ctl_port), "cannot resolve the server")?;
    // A default Config sets no socket options on the control connection.
    let control = match sys::tcp_connect(control_address, &Config::new(), Duration::from_secs(CONNECT_SECONDS), signals) {
        Ok(stream) => stream,
        Err(error) if is_interrupted(&error) => return Ok(stopped()),
        Err(error) => return Err(format!("cannot reach the server's control port: {}", error)),
    };
    let _ = control.set_nodelay(true);
    explain(proto::write_line(&control, proto::encode_request(cfg).as_str()), "cannot send the request")?;
    let reply = match wait_line(&control, 512, REPLY_SECONDS, signals) {
        Ok(line) => line,
        Err(error) if is_interrupted(&error) => return Ok(stopped()),
        Err(error) => return Err(format!("no answer from the server: {}", error)),
    };
    let (data_port, confirmed) = match proto::parse_reply(reply.as_str()) {
        Ok(answer) => answer,
        Err(message) => return Err(format!("the server refused: {}", message)),
    };
    if cfg.diag && !confirmed {
        // An older server ignored `diag=1` and is setting up an ordinary test: call it off.
        let _ = proto::write_line(&control, "END");
        return Err(String::from("the server does not support --diagnose (it is an older rattcp): upgrade the server"));
    }
    let data_address = SocketAddr::new(control_address.ip(), data_port);

    let mut workers: Vec<thread::JoinHandle<()>> = Vec::with_capacity(cfg.streams);

    // Every socket is opened before the shared clock starts and any stream starts. The
    // test is timed from the streams' own first and last data, not from this clock.
    let shared: Arc<Shared>;
    if cfg.udp {
        let mut sockets: Vec<UdpSocket> = Vec::with_capacity(cfg.streams);
        let mut announcers: Vec<UdpSocket> = Vec::with_capacity(cfg.streams);
        let mut index = 0;
        while index < cfg.streams {
            let local = sys::wildcard(0, data_address.is_ipv6());
            let socket = explain(sys::udp_bind(local, cfg), "cannot open a UDP socket")?;
            explain(socket.connect(data_address), "cannot reach the server's data port")?;
            if cfg.reverse {
                announcers.push(explain(socket.try_clone(), "cannot share a UDP socket")?);
            }
            sockets.push(socket);
            index += 1;
        }
        shared = Arc::new(Shared::with_diag(cfg.streams, cfg.diag));
        let start = shared.epoch;
        let mut index = cfg.streams;
        while let Some(socket) = sockets.pop() {
            index -= 1;
            let shared = shared.clone();
            let (buflen, rate, duration, reverse) = (cfg.buflen, cfg.rate_bps, cfg.duration, cfg.reverse);
            let steps = if index == 0 && !reverse { cfg.steps.clone() } else { Vec::new() };
            workers.push(thread::spawn(move || {
                if reverse {
                    // Connected sockets: the kernel drops datagrams from anyone else.
                    worker::udp_recv(socket, shared, Some(index), buflen, None);
                } else if !steps.is_empty() {
                    worker::udp_send_steps(socket, shared, buflen, steps, start);
                } else {
                    worker::udp_send(socket, None, shared, index, buflen, rate, start, duration);
                }
            }));
        }
        // The server starts sending once it has heard from every stream, so the
        // receivers are already running.
        announce(announcers.as_slice(), &*shared);
    } else {
        let mut streams: Vec<TcpStream> = Vec::with_capacity(cfg.streams);
        let mut index = 0;
        while index < cfg.streams {
            let stream = match sys::tcp_connect(data_address, cfg, Duration::from_secs(CONNECT_SECONDS), signals) {
                Ok(stream) => stream,
                Err(error) if is_interrupted(&error) => return Ok(stopped()),
                Err(error) => return Err(format!("cannot reach the server's data port: {}", error)),
            };
            streams.push(stream);
            index += 1;
        }
        shared = Arc::new(Shared::with_diag(cfg.streams, cfg.diag));
        let start = shared.epoch;
        let mut index = cfg.streams;
        while let Some(stream) = streams.pop() {
            index -= 1;
            let shared = shared.clone();
            let (buflen, rate, duration, reverse) = (cfg.buflen, cfg.rate_bps, cfg.duration, cfg.reverse);
            workers.push(thread::spawn(move || {
                if reverse {
                    worker::tcp_recv(stream, shared, index, buflen);
                } else {
                    worker::tcp_send(stream, shared, index, buflen, rate, start, duration);
                }
            }));
        }
    }

    let info = Info {
        role: if cfg.reverse { "RX" } else { "TX" },
        proto: if cfg.udp { "UDP" } else { "TCP" },
        udp: cfg.udp,
        peer: data_address.to_string(),
        buflen: cfg.buflen,
        window_req: cfg.window,
        rate_limit_bps: cfg.rate_bps,
        duration: cfg.duration,
        interval: cfg.interval,
    };
    let mut ui = Ui::new(if cfg.quiet { UiMode::Plain } else { cfg.ui });
    ui.quiet = cfg.quiet;
    let mut sampler = Sampler::new(shared.epoch, cfg.streams);
    let interrupted = monitor::watch(&shared, &info, &mut sampler, &mut ui, signals, cfg.duration + 15.0);

    shared.request_stop();
    while let Some(handle) = workers.pop() {
        let _ = handle.join();
    }

    // A TCP sender's end of stream tells the server that it has everything. Datagrams can't say
    // that reliably, and an interrupted test has to be called off, so those say END.
    let failure = shared.take_error();
    if interrupted || failure.is_some() {
        let _ = proto::write_line(&control, "END");
    } else if cfg.udp && !cfg.reverse {
        // Datagrams still queued on the path (a shaper holds a fraction of a second's
        // worth) must reach the server before it is told to stop; a probe waits longer.
        thread::sleep(Duration::from_millis(if cfg.diag { 1500 } else { 250 }));
        let _ = proto::write_line(&control, "END");
    }
    let mut data = DiagData::new();
    if let Ok(mut held) = shared.data.lock() {
        data.tcp = std::mem::take(&mut held.tcp);
        data.sent = std::mem::take(&mut held.sent);
        data.congestion = std::mem::take(&mut held.congestion);
    }
    let remote = read_result(&control, signals, &mut data);

    let note = if interrupted {
        String::from("interrupted")
    } else {
        match &failure {
            Some(message) => message.clone(),
            None => String::new(),
        }
    };
    let local = monitor::finish(&shared, &info, &mut sampler, &mut ui, remote.clone(), note);

    if let Some(message) = failure {
        return Err(message);
    }
    if interrupted {
        if cfg.quiet {
            eprintln!("rattcp: interrupted");
        }
        return Ok(None);
    }
    Ok(Some(Outcome { local, remote, data, ipv6: data_address.is_ipv6() }))
}

/// Reverse UDP: announces every stream to the server, one HELLO per socket per round,
/// `HELLO_ROUNDS` rounds `HELLO_GAP_MS` apart. A stream none of whose HELLOs could be
/// sent fails the test.
fn announce(announcers: &[UdpSocket], shared: &Shared) {
    let mut sent: Vec<bool> = vec![false; announcers.len()];
    let mut last_error: Option<io::Error> = None;
    let mut round = 0;
    while round < worker::HELLO_ROUNDS {
        let mut index = 0;
        for socket in announcers.iter() {
            match worker::udp_hello(socket, index) {
                Ok(()) => {
                    if let Some(slot) = sent.get_mut(index) {
                        *slot = true;
                    }
                }
                Err(error) => last_error = Some(error),
            }
            index += 1;
        }
        round += 1;
        if round < worker::HELLO_ROUNDS {
            thread::sleep(Duration::from_millis(worker::HELLO_GAP_MS));
        }
    }
    for ok in sent.iter() {
        if !*ok {
            let reason = match &last_error {
                Some(error) => format!("{}", error),
                None => String::from("unknown error"),
            };
            shared.fail(format!("cannot announce a stream: {}", reason));
            return;
        }
    }
}

/// Waits up to `seconds` for a line on the control connection, in read-timeout
/// slices of `WAIT_SLICE_MS`. Fails with `Interrupted` (leaving the signal pending)
/// if a signal arrives first, and `TimedOut` at the deadline.
fn wait_line(control: &TcpStream, limit: usize, seconds: u64, signals: Option<&Signals>) -> io::Result<String> {
    let now = Instant::now();
    let deadline = match now.checked_add(Duration::from_secs(seconds)) {
        Some(instant) => instant,
        None => now,
    };
    control.set_read_timeout(Some(Duration::from_millis(WAIT_SLICE_MS)))?;
    // Wait for the first byte (or EOF) with `peek`, which consumes nothing.
    let mut probe = [0u8; 1];
    loop {
        if let Some(set) = signals {
            if sys::wait_signal(set, 0) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
        }
        match control.peek(&mut probe) {
            Ok(_) => break,
            Err(error) => {
                let kind = error.kind();
                if kind == io::ErrorKind::WouldBlock || kind == io::ErrorKind::TimedOut || kind == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
        }
    }
    proto::read_line(control, limit, Some(deadline))
}

/// The most STEP and SAMPLE lines taken from one probe.
const MAX_SAMPLE_LINES: usize = 25_000;

/// The server's closing report, if it sends one within `RESULT_SECONDS` and no
/// (further) signal arrives meanwhile. A diagnose probe's STEP and SAMPLE lines
/// come first and go into `data`.
fn read_result(control: &TcpStream, signals: Option<&Signals>, data: &mut DiagData) -> Option<RemoteResult> {
    let mut lines = 0;
    loop {
        let line = match wait_line(control, proto::MAX_LINE, RESULT_SECONDS, signals) {
            Ok(line) => line,
            Err(_) => return None,
        };
        if let Some(bin) = proto::parse_sample(line.as_str()) {
            data.bins.push(bin);
        } else if let Some(step) = proto::parse_step(line.as_str()) {
            data.steps.push(step);
        } else {
            return match proto::parse_result(line.as_str()) {
                Ok(result) => Some(result),
                Err(_) => None,
            };
        }
        lines += 1;
        if lines > MAX_SAMPLE_LINES {
            return None;
        }
    }
}
