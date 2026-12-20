//! The client: asks a server for a test over the control connection, opens the
//! data streams, and shows the result.

use std::io;
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::signal::Signals;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::model::{Config, RemoteResult, Shared};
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

fn test(cfg: &Config, signals: Option<&Signals>) -> Result<u8, String> {
    let control_address = explain(sys::resolve(cfg.host.as_str(), cfg.ctl_port), "cannot resolve the server")?;
    let control = explain(
        TcpStream::connect_timeout(&control_address, Duration::from_secs(5)),
        "cannot reach the server's control port",
    )?;
    let _ = control.set_nodelay(true);
    let _ = control.set_read_timeout(Some(Duration::from_secs(10)));
    explain(proto::write_line(&control, proto::encode_request(cfg).as_str()), "cannot send the request")?;
    let reply = explain(proto::read_line(&control, 512), "no answer from the server")?;
    let data_port = match proto::parse_reply(reply.as_str()) {
        Ok(port) => port,
        Err(message) => return Err(format!("the server refused: {}", message)),
    };
    let data_address = SocketAddr::new(control_address.ip(), data_port);

    let shared = Arc::new(Shared::new(cfg.streams));
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::with_capacity(cfg.streams);

    // Every socket is opened before any stream starts, so that they share one clock.
    let start;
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
        start = Instant::now();
        let mut index = cfg.streams;
        while let Some(socket) = sockets.pop() {
            index -= 1;
            let shared = shared.clone();
            let (buflen, rate, duration, reverse) = (cfg.buflen, cfg.rate_bps, cfg.duration, cfg.reverse);
            workers.push(thread::spawn(move || {
                if reverse {
                    worker::udp_recv(socket, shared, Some(index), buflen);
                } else {
                    worker::udp_send(socket, None, shared, index, buflen, rate, start, duration);
                }
            }));
        }
        // The server starts sending at the last announcement, so the receivers are already running.
        let mut index = 0;
        for socket in announcers.iter() {
            if let Err(error) = worker::udp_hello(socket, index) {
                shared.fail(format!("cannot announce a stream: {}", error));
            }
            index += 1;
        }
    } else {
        let mut streams: Vec<TcpStream> = Vec::with_capacity(cfg.streams);
        let mut index = 0;
        while index < cfg.streams {
            let stream = explain(sys::tcp_connect(data_address, cfg), "cannot reach the server's data port")?;
            streams.push(stream);
            index += 1;
        }
        start = Instant::now();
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
    let mut ui = Ui::new(cfg.ui);
    let mut sampler = Sampler::new(start, cfg.streams);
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
        thread::sleep(Duration::from_millis(250));
        let _ = proto::write_line(&control, "END");
    }
    let remote = read_result(&control);

    let note = if interrupted {
        String::from("interrupted")
    } else {
        match &failure {
            Some(message) => message.clone(),
            None => String::new(),
        }
    };
    monitor::finish(&shared, &info, &mut sampler, &mut ui, remote, note);

    if let Some(message) = failure {
        return Err(message);
    }
    Ok(if interrupted { 130 } else { 0 })
}

/// The server's closing report, if it sends one in time.
fn read_result(control: &TcpStream) -> Option<RemoteResult> {
    let _ = control.set_read_timeout(Some(Duration::from_secs(15)));
    match proto::read_line(control, 1024) {
        Ok(line) => match proto::parse_result(line.as_str()) {
            Ok(result) => Some(result),
            Err(_) => None,
        },
        Err(_) => None,
    }
}
