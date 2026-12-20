//! The server: waits for clients on the control port and runs one test at a time.

use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::linux;
use std::signal::Signals;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::model::{Config, RemoteResult, Shared, VERSION};
use crate::monitor::{self, Info, Sampler, Ui};
use crate::proto;
use crate::sys;
use crate::worker;

/// How long a client has to send its request, and to open its data streams.
const SETUP_SECONDS: u64 = 10;
/// The read timeout while reading the request, so the overall deadline is noticed.
const REQUEST_SLICE_MS: u64 = 500;

/// Serves tests until a signal arrives, or after one test with `once`. Returns the exit status.
pub fn run(cfg: &Config, signals: Option<&Signals>) -> u8 {
    // One dual-stack socket serves both families where IPv6 is on.
    let (listener, ipv6) = match TcpListener::bind(sys::wildcard(cfg.ctl_port, true)) {
        Ok(listener) => (listener, true),
        Err(_) => match TcpListener::bind(sys::wildcard(cfg.ctl_port, false)) {
            Ok(listener) => (listener, false),
            Err(error) => {
                eprintln!("rattcp: cannot listen on control port {}: {}", cfg.ctl_port, error);
                return 1;
            }
        },
    };
    println!(
        "rattcp {} server: control port {}, data port {}, {}",
        VERSION,
        cfg.ctl_port,
        cfg.data_port,
        if ipv6 { "IPv4 and IPv6" } else { "IPv4" }
    );

    let mut ui = Ui::new(cfg.ui);
    loop {
        let (ready, signalled) = wait_either(sys::fd_of(&listener), signals, 1000);
        if signalled {
            println!("rattcp: stopping");
            return 0;
        }
        if !ready {
            continue;
        }
        let (control, peer) = match listener.accept() {
            Ok(pair) => pair,
            Err(_) => continue,
        };
        let interrupted = session(control, peer, cfg, ipv6, signals, &mut ui);
        if interrupted || cfg.once {
            return 0;
        }
    }
}

/// Waits for a connection or a signal. Returns which of the two are ready.
fn wait_either(listener: u32, signals: Option<&Signals>, ms: u32) -> (bool, bool) {
    // Two `struct pollfd`: a descriptor, the events asked for (POLLIN), and the answer.
    let mut entries = [0u8; 16];
    let [a, b, c, d] = listener.to_le_bytes();
    entries[0] = a;
    entries[1] = b;
    entries[2] = c;
    entries[3] = d;
    entries[4] = 1;
    let mut count = 1;
    if let Some(set) = signals {
        let [a, b, c, d] = sys::fd_of(set).to_le_bytes();
        entries[8] = a;
        entries[9] = b;
        entries[10] = c;
        entries[11] = d;
        entries[12] = 1;
        count = 2;
    }
    let answer = if count == 2 {
        linux::poll(&mut entries, 2, ms)
    } else {
        linux::poll(&mut entries[..8], 1, ms)
    };
    if answer <= 0 {
        return (false, false);
    }
    (entries[6] != 0, count == 2 && entries[14] != 0)
}

fn refuse(control: &TcpStream, message: &str) {
    println!("rattcp: refused: {}", message);
    let _ = proto::write_line(control, format!("ERR {}", message).as_str());
}

/// What a test sends its data over.
enum Carrier {
    Tcp(Vec<TcpStream>),
    Udp(UdpSocket, Vec<SocketAddr>),
}

/// Runs one client's test. Returns true if a signal interrupted it.
fn session(
    control: TcpStream,
    peer: SocketAddr,
    base: &Config,
    ipv6: bool,
    signals: Option<&Signals>,
    ui: &mut Ui,
) -> bool {
    let _ = control.set_nodelay(true);
    let _ = control.set_read_timeout(Some(Duration::from_millis(REQUEST_SLICE_MS)));
    // The whole request must arrive within SETUP_SECONDS, however slowly it trickles in.
    let deadline = later(Instant::now(), SETUP_SECONDS);
    let line = match proto::read_line(&control, 512, Some(deadline)) {
        Ok(line) => line,
        Err(_) => return false,
    };
    let mut cfg = match proto::parse_request(line.as_str()) {
        Ok(cfg) => cfg,
        Err(message) => {
            refuse(&control, message.as_str());
            return false;
        }
    };
    cfg.data_port = base.data_port;
    cfg.interval = base.interval;
    if cfg.diag {
        if base.no_diag {
            refuse(&control, "this server does not take --diagnose probes (it was started with --no-diagnose)");
            return false;
        }
        if cfg.reverse {
            refuse(&control, "a diagnose probe must be sent by the client (run --diagnose from the other end)");
            return false;
        }
    }

    let carrier = match open_carrier(&control, peer, &cfg, ipv6) {
        Ok(carrier) => carrier,
        Err(message) => {
            refuse(&control, message.as_str());
            return false;
        }
    };

    // The shared clock starts once the data sockets are open, just before the workers.
    let shared = Arc::new(Shared::with_diag(cfg.streams, cfg.diag));
    let sends = cfg.reverse;
    let start = shared.epoch;
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::with_capacity(cfg.streams);
    match carrier {
        Carrier::Tcp(mut streams) => {
            let mut index = streams.len();
            while let Some(stream) = streams.pop() {
                index -= 1;
                let shared = shared.clone();
                let (buflen, rate, duration) = (cfg.buflen, cfg.rate_bps, cfg.duration);
                workers.push(thread::spawn(move || {
                    if sends {
                        worker::tcp_send(stream, shared, index, buflen, rate, start, duration);
                    } else {
                        worker::tcp_recv(stream, shared, index, buflen);
                    }
                }));
            }
        }
        Carrier::Udp(socket, mut targets) => {
            if sends {
                let mut index = targets.len();
                while let Some(target) = targets.pop() {
                    index -= 1;
                    let copy = match socket.try_clone() {
                        Ok(copy) => copy,
                        Err(error) => {
                            shared.fail(format!("cannot share the UDP socket: {}", error));
                            break;
                        }
                    };
                    let shared = shared.clone();
                    let (buflen, rate, duration) = (cfg.buflen, cfg.rate_bps, cfg.duration);
                    workers.push(thread::spawn(move || {
                        worker::udp_send(copy, Some(target), shared, index, buflen, rate, start, duration);
                    }));
                }
            } else {
                let shared = shared.clone();
                let buflen = cfg.buflen;
                // The socket is not connected: take datagrams only from the client's address.
                let from = peer.ip();
                workers.push(thread::spawn(move || {
                    worker::udp_recv(socket, shared, None, buflen, Some(from));
                }));
            }
        }
    }

    // The client says END, or hangs up, to call the test off.
    let finished = Arc::new(AtomicBool::new(false));
    let listener = match control.try_clone() {
        Ok(copy) => {
            let shared = shared.clone();
            let finished = finished.clone();
            Some(thread::spawn(move || hear_client(copy, shared, finished)))
        }
        Err(_) => None,
    };

    let info = Info {
        role: if sends { "TX" } else { "RX" },
        proto: if cfg.udp { "UDP" } else { "TCP" },
        udp: cfg.udp,
        peer: peer.to_string(),
        buflen: cfg.buflen,
        window_req: cfg.window,
        rate_limit_bps: cfg.rate_bps,
        duration: cfg.duration,
        interval: cfg.interval,
    };
    let mut sampler = Sampler::new(start, cfg.streams);
    let interrupted = monitor::watch(&shared, &info, &mut sampler, ui, signals, cfg.duration + 15.0);

    shared.request_stop();
    while let Some(handle) = workers.pop() {
        let _ = handle.join();
    }
    finished.store(true, Ordering::Relaxed);
    if let Some(handle) = listener {
        let _ = handle.join();
    }

    let failure = shared.take_error();
    let note = match &failure {
        Some(message) => message.clone(),
        None => String::new(),
    };
    let snapshot = monitor::finish(&shared, &info, &mut sampler, ui, None, note);
    let result = RemoteResult {
        bytes: snapshot.total_bytes,
        seconds: snapshot.elapsed,
        cpu_pct: snapshot.cpu_pct,
        retrans: snapshot.retrans,
        packets: snapshot.packets,
        lost: snapshot.lost,
        out_of_order: snapshot.out_of_order,
        jitter_us: snapshot.jitter_us,
        sndbuf: snapshot.sndbuf,
        rcvbuf: snapshot.rcvbuf,
    };
    if cfg.diag && cfg.udp {
        send_samples(&control, &shared);
    }
    let _ = proto::write_line(&control, proto::encode_result(&result).as_str());
    if let Some(message) = failure {
        println!("rattcp: {}", message);
    }
    interrupted
}

/// A diagnose probe: what the receiver saw, step by step and bin by bin, ahead of the
/// result line. At most `diag::MAX_BINS` lines of about 40 bytes each.
fn send_samples(control: &TcpStream, shared: &Shared) {
    let _ = control.set_write_timeout(Some(Duration::from_secs(SETUP_SECONDS)));
    let mut text = String::new();
    if let Ok(data) = shared.data.lock() {
        for step in data.steps.iter() {
            text.push_str(proto::encode_step(step).as_str());
            text.push('\n');
        }
        for bin in data.bins.iter() {
            text.push_str(proto::encode_sample(bin).as_str());
            text.push('\n');
        }
    }
    let mut writer: &TcpStream = control;
    let _ = writer.write_all(text.as_bytes());
}

/// Opens the data port, tells the client to go ahead, and waits for its streams.
fn open_carrier(control: &TcpStream, peer: SocketAddr, cfg: &Config, ipv6: bool) -> Result<Carrier, String> {
    let local = sys::wildcard(cfg.data_port, ipv6);
    // Only a request that asked gets the extra word: older clients take nothing after the port.
    let go_ahead = if cfg.diag { format!("OK {} diag=1", cfg.data_port) } else { format!("OK {}", cfg.data_port) };
    if cfg.udp {
        let socket = match sys::udp_bind(local, cfg) {
            Ok(socket) => socket,
            Err(error) => return Err(format!("cannot open data port {}: {}", cfg.data_port, error)),
        };
        if proto::write_line(control, go_ahead.as_str()).is_err() {
            return Err(String::from("the client went away"));
        }
        let mut targets: Vec<SocketAddr> = Vec::new();
        if cfg.reverse {
            targets = match worker::udp_wait_hellos(&socket, cfg.streams, Duration::from_secs(SETUP_SECONDS), peer.ip()) {
                Ok(targets) => targets,
                Err(error) => return Err(format!("the client's UDP streams did not arrive: {}", error)),
            };
        }
        return Ok(Carrier::Udp(socket, targets));
    }

    let listener = match sys::tcp_listen(local, cfg) {
        Ok(listener) => listener,
        Err(error) => return Err(format!("cannot open data port {}: {}", cfg.data_port, error)),
    };
    if proto::write_line(control, go_ahead.as_str()).is_err() {
        return Err(String::from("the client went away"));
    }
    match accept_streams(&listener, peer, cfg) {
        Ok(streams) => Ok(Carrier::Tcp(streams)),
        Err(error) => Err(format!("the client's data streams did not arrive: {}", error)),
    }
}

/// `seconds` after `now` (or `now`, if that cannot be represented).
fn later(now: Instant, seconds: u64) -> Instant {
    match now.checked_add(Duration::from_secs(seconds)) {
        Some(instant) => instant,
        None => now,
    }
}

/// Accepts the client's data connections. Anyone else's are dropped.
fn accept_streams(listener: &TcpListener, peer: SocketAddr, cfg: &Config) -> io::Result<Vec<TcpStream>> {
    listener.set_nonblocking(true)?;
    let deadline = later(Instant::now(), SETUP_SECONDS);
    let mut streams: Vec<TcpStream> = Vec::with_capacity(cfg.streams);
    while streams.len() < cfg.streams {
        match listener.accept() {
            Ok((stream, from)) => {
                if from.ip() == peer.ip() {
                    let _ = stream.set_nonblocking(false);
                    sys::tune_accepted(&stream, cfg);
                    streams.push(stream);
                }
            }
            Err(error) => {
                if error.kind() != io::ErrorKind::WouldBlock && error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
    Ok(streams)
}

/// Stops the test when the client says anything or hangs up. Leaves once the test is over.
fn hear_client(control: TcpStream, shared: Arc<Shared>, finished: Arc<AtomicBool>) {
    let _ = control.set_read_timeout(Some(Duration::from_millis(250)));
    loop {
        if finished.load(Ordering::Relaxed) {
            return;
        }
        match proto::read_line(&control, 64, None) {
            Ok(_) => {
                shared.request_stop();
                return;
            }
            Err(error) => {
                let kind = error.kind();
                if kind == io::ErrorKind::WouldBlock || kind == io::ErrorKind::TimedOut {
                    continue;
                }
                shared.request_stop();
                return;
            }
        }
    }
}
