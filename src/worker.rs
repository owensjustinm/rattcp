//! The data-path loops. Each runs on its own thread (the caller spawns it),
//! updates `shared.streams[..]` with relaxed atomics, leaves within ~250 ms of
//! `shared.stopped()`, and marks its stream(s) done when it returns. Each stream
//! records when its data started and ended (`started_us`/`finished_us`, against
//! `shared.epoch`) before it is marked done; the monitor times the test from those.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use crate::diag::{Collector, Step, StepSent, TcpSample};
use crate::model::{Shared, StreamStat, UDP_HEADER};
use crate::sys;

const KIND_DATA: u8 = 0;
const KIND_FIN: u8 = 1;
const KIND_HELLO: u8 = 2;

const ENOBUFS: i32 = 105;
const EAGAIN: i32 = 11;

/// How long a blocking socket call may wait before the loop looks at `stop` again.
const POLL_MS: u64 = 200;
const INFO_EVERY_MS: u64 = 100;
/// The gap between the wide TCP_INFO readings of a diagnose probe.
const DIAG_EVERY_MS: u64 = 20;
/// The most of them kept (20 minutes' worth).
const DIAG_SAMPLES: usize = 60_000;
/// Smallest pacing sleep worth taking.
const MIN_SLEEP_US: u128 = 50;
/// Longest single pacing sleep, so `stop` is still noticed promptly.
const MAX_SLEEP_US: u128 = 100_000;
/// How far behind schedule a paced sender may fall before forgiving the debt.
const MAX_DEBT_US: u128 = 100_000;
const FIN_COUNT: u32 = 5;
const FIN_GAP_MS: u64 = 20;
/// Rounds of HELLOs the client sends (one per stream per round), and the gap between rounds.
pub const HELLO_ROUNDS: u32 = 3;
pub const HELLO_GAP_MS: u64 = 10;
/// A FIN whose count is further than this past the highest sequence seen is
/// not believed for loss accounting.
const FIN_SLACK: u64 = 1_000_000;
const RECV_BUFFER: usize = 65536;
/// Reads between TCP_INFO samples on the receiving side.
const RECV_INFO_EVERY: u32 = 1024;

/// A non-trivial repeating payload.
fn fill_pattern(buffer: &mut [u8]) {
    let mut i = 0;
    let mut value: u8 = 0x5a;
    while i < buffer.len() {
        buffer[i] = value;
        value = value.wrapping_mul(13).wrapping_add(7);
        i += 1;
    }
}

/// `seconds` after `start`; None means no deadline (a duration that is not positive).
fn deadline_of(start: Instant, seconds: f64) -> Option<Instant> {
    if !(seconds > 0.0) {
        return None;
    }
    let capped = if seconds > 1.0e9 { 1.0e9 } else { seconds };
    let micros = (capped * 1.0e6) as u64;
    match start.checked_add(Duration::from_micros(micros)) {
        Some(instant) => Some(instant),
        None => None,
    }
}

fn is_past(now: Instant, deadline: Option<Instant>) -> bool {
    match deadline {
        Some(end) => now >= end,
        None => false,
    }
}

fn micros_since(now: Instant, start: Instant) -> u64 {
    let micros = now.saturating_duration_since(start).as_micros();
    if micros > u64::MAX as u128 { u64::MAX } else { micros as u64 }
}

fn later(now: Instant, millis: u64) -> Instant {
    match now.checked_add(Duration::from_millis(millis)) {
        Some(instant) => instant,
        None => now,
    }
}

/// Keeps a sender at `rate_bps`, measured from its own first send.
struct Pacer {
    rate_bps: u64,
    origin: Instant,
    started: bool,
    bytes: u64,
}

impl Pacer {
    fn new(rate_bps: u64) -> Pacer {
        Pacer { rate_bps, origin: Instant::now(), started: false, bytes: 0 }
    }

    fn sent(&mut self, count: usize) {
        self.bytes = self.bytes.saturating_add(count as u64);
    }

    /// Sleeps until the bytes counted so far are due. `now` is the caller's
    /// fresh reading. False if the test stopped or the deadline passed meanwhile.
    fn wait(&mut self, now: Instant, shared: &Shared, deadline: Option<Instant>) -> bool {
        if self.rate_bps == 0 {
            return true;
        }
        if !self.started {
            self.started = true;
            self.origin = now;
            return true;
        }
        let mut now = now;
        loop {
            let due_us = (self.bytes as u128).saturating_mul(8_000_000) / (self.rate_bps as u128);
            let elapsed_us = now.saturating_duration_since(self.origin).as_micros();
            if due_us <= elapsed_us {
                let behind = elapsed_us - due_us;
                if behind > MAX_DEBT_US {
                    let forgive = behind - MAX_DEBT_US;
                    let forgive = if forgive > u64::MAX as u128 { u64::MAX } else { forgive as u64 };
                    if let Some(moved) = self.origin.checked_add(Duration::from_micros(forgive)) {
                        self.origin = moved;
                    }
                }
                return true;
            }
            let ahead = due_us - elapsed_us;
            if ahead < MIN_SLEEP_US {
                return true;
            }
            if shared.stopped() || is_past(now, deadline) {
                return false;
            }
            let nap = if ahead > MAX_SLEEP_US { MAX_SLEEP_US } else { ahead };
            thread::sleep(Duration::from_micros(nap as u64));
            now = Instant::now();
        }
    }
}

fn store_info(stat: &StreamStat, fd: u32) {
    if let Some(info) = sys::tcp_info(fd) {
        stat.retrans.store(info.retrans, Ordering::Relaxed);
        stat.cwnd.store(info.cwnd, Ordering::Relaxed);
        stat.rtt_us.store(info.rtt_us, Ordering::Relaxed);
        stat.mss.store(info.mss, Ordering::Relaxed);
    }
}

fn store_buffers(stat: &StreamStat, fd: u32) {
    stat.sndbuf.store(sys::sndbuf(fd), Ordering::Relaxed);
    stat.rcvbuf.store(sys::rcvbuf(fd), Ordering::Relaxed);
}

/// Errors that just mean the other side went away.
fn is_disconnect(kind: io::ErrorKind) -> bool {
    match kind {
        io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::NotConnected
        | io::ErrorKind::UnexpectedEof => true,
        _ => false,
    }
}

/// Writes `buflen`-byte buffers until `duration` seconds after `start` (no limit if
/// `duration` <= 0) or stop, paced to `rate_bps` if non-zero. Samples TCP_INFO about
/// every 100 ms. Ends with shutdown(Write) and a final TCP_INFO sample.
pub fn tcp_send(mut stream: TcpStream, shared: Arc<Shared>, index: usize, buflen: usize, rate_bps: u64, start: Instant, duration: f64) {
    let stat = match shared.streams.get(index) {
        Some(stat) => stat,
        None => return,
    };
    let fd = sys::fd_of(&stream);
    // A write that cannot progress (receiver stalled) gives up after POLL_MS
    // with WouldBlock, so the loop can still notice `stop`.
    let _ = stream.set_write_timeout(Some(Duration::from_millis(POLL_MS)));
    store_buffers(stat, fd);
    store_info(stat, fd);

    let size = if buflen == 0 { 1 } else { buflen };
    let mut buffer = vec![0u8; size];
    fill_pattern(&mut buffer);
    let deadline = deadline_of(start, duration);
    let mut pacer = Pacer::new(rate_bps);
    let pacing = rate_bps != 0;
    let mut next_info = later(Instant::now(), INFO_EVERY_MS);
    let mut started = false;
    // A diagnose probe keeps a series of wide TCP_INFO readings for its first stream.
    let tracing = shared.diag && index == 0;
    let mut trace: Vec<TcpSample> = Vec::new();
    let mut next_trace = Instant::now();
    if tracing {
        // Shorter waits in a stalled write, so the series has no long holes.
        let _ = stream.set_write_timeout(Some(Duration::from_millis(DIAG_EVERY_MS)));
    }

    loop {
        if shared.stopped() {
            break;
        }
        let now = Instant::now();
        if is_past(now, deadline) {
            break;
        }
        if now >= next_info {
            store_info(stat, fd);
            next_info = later(now, INFO_EVERY_MS);
        }
        if tracing && started && now >= next_trace && trace.len() < DIAG_SAMPLES {
            if let Some(sample) = sys::tcp_sample(fd, micros_since(now, start)) {
                trace.push(sample);
            }
            next_trace = later(now, DIAG_EVERY_MS);
        }
        if pacing && !pacer.wait(now, &*shared, deadline) {
            break;
        }
        match stream.write(&buffer) {
            Ok(0) => {
                if !shared.stopped() {
                    shared.fail(format!("stream {index}: TCP write returned 0 bytes"));
                }
                break;
            }
            Ok(count) => {
                if !started {
                    started = true;
                    stat.mark_started(shared.micros_at(now));
                }
                stat.bytes.fetch_add(count as u64, Ordering::Relaxed);
                if pacing {
                    pacer.sent(count);
                }
            }
            Err(error) => {
                let kind = error.kind();
                if kind == io::ErrorKind::Interrupted || kind == io::ErrorKind::WouldBlock || kind == io::ErrorKind::TimedOut {
                    continue;
                }
                if !shared.stopped() {
                    shared.fail(format!("stream {index}: TCP send: {error}"));
                }
                break;
            }
        }
    }

    // The data ended with the last write, before the shutdown.
    stat.mark_finished(shared.micros());
    if tracing {
        if let Some(sample) = sys::tcp_sample(fd, micros_since(Instant::now(), start)) {
            trace.push(sample);
        }
        if let Ok(mut data) = shared.data.lock() {
            data.tcp = trace;
            data.congestion = sys::tcp_congestion(fd);
        }
    }
    let _ = stream.shutdown(Shutdown::Write);
    store_info(stat, fd);
    stat.mark_done();
}

/// Reads until EOF or stop, with a 200 ms read timeout so it notices `stop`.
/// Stores sndbuf/rcvbuf once and samples TCP_INFO now and then for rtt/mss.
pub fn tcp_recv(mut stream: TcpStream, shared: Arc<Shared>, index: usize, buflen: usize) {
    let stat = match shared.streams.get(index) {
        Some(stat) => stat,
        None => return,
    };
    let fd = sys::fd_of(&stream);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(POLL_MS)));
    store_buffers(stat, fd);

    let size = if buflen == 0 { RECV_BUFFER } else { buflen };
    let mut buffer = vec![0u8; size];
    let mut reads: u32 = 0;

    loop {
        if shared.stopped() {
            break;
        }
        match stream.read(&mut buffer) {
            Ok(0) => {
                stat.mark_finished(shared.micros());
                break;
            }
            Ok(count) => {
                if reads == 0 {
                    stat.mark_started(shared.micros());
                }
                stat.bytes.fetch_add(count as u64, Ordering::Relaxed);
                reads = reads.wrapping_add(1);
                if reads % RECV_INFO_EVERY == 1 {
                    store_info(stat, fd);
                }
            }
            Err(error) => {
                let kind = error.kind();
                if kind == io::ErrorKind::WouldBlock || kind == io::ErrorKind::TimedOut {
                    store_info(stat, fd);
                    continue;
                }
                if kind == io::ErrorKind::Interrupted {
                    continue;
                }
                if !shared.stopped() {
                    shared.fail(format!("stream {index}: TCP receive: {error}"));
                }
                break;
            }
        }
    }

    // Stopped or failed before EOF: the data ended now. (No-op after EOF.)
    stat.mark_finished(shared.micros());
    store_info(stat, fd);
    stat.mark_done();
}

/// Writes the 20-byte header: kind, stream id, two zero bytes, sequence (BE u64),
/// microseconds since the sender's start (BE u64).
fn write_header(buffer: &mut [u8], kind: u8, id: usize, sequence: u64, micros: u64) {
    if buffer.len() < UDP_HEADER {
        return;
    }
    buffer[0] = kind;
    buffer[1] = (id & 0xff) as u8;
    buffer[2] = 0;
    buffer[3] = 0;
    let sequence = sequence.to_be_bytes();
    let micros = micros.to_be_bytes();
    let mut i = 0;
    while i < 8 {
        buffer[4 + i] = sequence[i];
        buffer[12 + i] = micros[i];
        i += 1;
    }
}

fn u64_be_at(buffer: &[u8], offset: usize) -> u64 {
    u64::from_be_bytes([
        buffer[offset],
        buffer[offset + 1],
        buffer[offset + 2],
        buffer[offset + 3],
        buffer[offset + 4],
        buffer[offset + 5],
        buffer[offset + 6],
        buffer[offset + 7],
    ])
}

fn send_datagram(socket: &UdpSocket, target: Option<SocketAddr>, buffer: &[u8]) -> io::Result<usize> {
    match target {
        Some(address) => socket.send_to(buffer, address),
        None => socket.send(buffer),
    }
}

/// Sends `buflen`-byte datagrams (at least the header) until the deadline or stop,
/// paced to `rate_bps` (0 = flat out); then 5 FINs 20 ms apart. `target` None means
/// the socket is connected.
pub fn udp_send(socket: UdpSocket, target: Option<SocketAddr>, shared: Arc<Shared>, index: usize, buflen: usize, rate_bps: u64, start: Instant, duration: f64) {
    let stat = match shared.streams.get(index) {
        Some(stat) => stat,
        None => return,
    };
    let fd = sys::fd_of(&socket);
    store_buffers(stat, fd);

    let size = if buflen < UDP_HEADER { UDP_HEADER } else { buflen };
    let mut buffer = vec![0u8; size];
    fill_pattern(&mut buffer);
    let deadline = deadline_of(start, duration);
    let mut pacer = Pacer::new(rate_bps);
    let pacing = rate_bps != 0;
    let mut sequence: u64 = 0;

    loop {
        if shared.stopped() {
            break;
        }
        let now = Instant::now();
        if is_past(now, deadline) {
            break;
        }
        if pacing && !pacer.wait(now, &*shared, deadline) {
            break;
        }
        write_header(&mut buffer, KIND_DATA, index, sequence, micros_since(now, start));
        match send_datagram(&socket, target, &buffer) {
            Ok(count) => {
                if sequence == 0 {
                    stat.mark_started(shared.micros_at(now));
                }
                stat.bytes.fetch_add(count as u64, Ordering::Relaxed);
                stat.packets.fetch_add(1, Ordering::Relaxed);
                sequence = sequence.wrapping_add(1);
                if pacing {
                    pacer.sent(count);
                }
            }
            Err(error) => {
                let code = error.raw_os_error();
                let kind = error.kind();
                if code == Some(ENOBUFS) || code == Some(EAGAIN) || kind == io::ErrorKind::WouldBlock {
                    thread::sleep(Duration::from_micros(100));
                    continue;
                }
                if kind == io::ErrorKind::Interrupted {
                    continue;
                }
                // Fatal on a connected socket (nobody listening); a stray report on an unconnected one is not.
                if kind == io::ErrorKind::ConnectionRefused && target.is_some() {
                    continue;
                }
                if !shared.stopped() {
                    shared.fail(format!("stream {index}: UDP send: {error}"));
                }
                break;
            }
        }
    }

    // The data ended with the last datagram, before the FINs.
    stat.mark_finished(shared.micros());
    // FIN carries the number of data datagrams sent. Errors no longer matter.
    let mut fins = 0;
    while fins < FIN_COUNT {
        write_header(&mut buffer, KIND_FIN, index, sequence, micros_since(Instant::now(), start));
        let _ = send_datagram(&socket, target, &buffer);
        fins += 1;
        if fins < FIN_COUNT {
            thread::sleep(Duration::from_millis(FIN_GAP_MS));
        }
    }
    stat.mark_done();
}

/// Waits `micros`, looking at `stop` every 50 ms. False if the test stopped.
fn quiet_wait(shared: &Shared, micros: u64) -> bool {
    let begun = Instant::now();
    loop {
        if shared.stopped() {
            return false;
        }
        let gone = micros_since(Instant::now(), begun);
        if gone >= micros {
            return true;
        }
        let left = micros - gone;
        thread::sleep(Duration::from_micros(if left > 50_000 { 50_000 } else { left }));
    }
}

/// A diagnose probe's sender: follows `steps` one after another on one socket, with
/// one run of sequence numbers, so whatever limits the path sees one continuous
/// flow. A step at rate 0 is silence. Each datagram carries its step's number
/// (1, 2, ..) in header bytes 2 and 3. Records what each step sent in
/// `shared.data.sent`, then sends the FINs.
pub fn udp_send_steps(socket: UdpSocket, shared: Arc<Shared>, buflen: usize, steps: Vec<Step>, start: Instant) {
    let stat = match shared.streams.get(0) {
        Some(stat) => stat,
        None => return,
    };
    let fd = sys::fd_of(&socket);
    store_buffers(stat, fd);
    let size = if buflen < UDP_HEADER { UDP_HEADER } else { buflen };
    let mut buffer = vec![0u8; size];
    fill_pattern(&mut buffer);
    let mut sequence: u64 = 0;
    let mut sent: Vec<StepSent> = Vec::with_capacity(steps.len());
    let mut id: u32 = 0;
    let mut alive = true;

    for step in steps.iter() {
        id += 1;
        if !alive || shared.stopped() {
            break;
        }
        if step.rate_bps == 0 {
            alive = quiet_wait(&*shared, step.micros);
            continue;
        }
        let began = Instant::now();
        let deadline = began.checked_add(Duration::from_micros(step.micros));
        let mut pacer = Pacer::new(step.rate_bps);
        let mut record = StepSent { id, rate_bps: step.rate_bps, packets: 0, bytes: 0, micros: 0 };
        loop {
            if shared.stopped() {
                alive = false;
                break;
            }
            let now = Instant::now();
            if is_past(now, deadline) {
                break;
            }
            if !pacer.wait(now, &*shared, deadline) {
                break;
            }
            write_header(&mut buffer, KIND_DATA, 0, sequence, micros_since(now, start));
            buffer[2] = ((id >> 8) & 0xff) as u8;
            buffer[3] = (id & 0xff) as u8;
            match socket.send(&buffer) {
                Ok(count) => {
                    if sequence == 0 {
                        stat.mark_started(shared.micros_at(now));
                    }
                    stat.bytes.fetch_add(count as u64, Ordering::Relaxed);
                    stat.packets.fetch_add(1, Ordering::Relaxed);
                    sequence = sequence.wrapping_add(1);
                    pacer.sent(count);
                    record.packets += 1;
                    record.bytes = record.bytes.saturating_add(count as u64);
                }
                Err(error) => {
                    let code = error.raw_os_error();
                    let kind = error.kind();
                    if code == Some(ENOBUFS) || code == Some(EAGAIN) || kind == io::ErrorKind::WouldBlock {
                        thread::sleep(Duration::from_micros(100));
                        continue;
                    }
                    if kind == io::ErrorKind::Interrupted {
                        continue;
                    }
                    if !shared.stopped() {
                        shared.fail(format!("UDP probe send: {error}"));
                    }
                    alive = false;
                    break;
                }
            }
        }
        // The step lasted as long as it was given, unless it was cut short.
        let ran = micros_since(Instant::now(), began);
        record.micros = if ran < step.micros { ran } else { step.micros };
        sent.push(record);
    }

    stat.mark_finished(shared.micros());
    if let Ok(mut data) = shared.data.lock() {
        data.sent = sent;
    }
    let mut fins = 0;
    while fins < FIN_COUNT {
        write_header(&mut buffer, KIND_FIN, 0, sequence, micros_since(Instant::now(), start));
        let _ = socket.send(&buffer);
        fins += 1;
        if fins < FIN_COUNT {
            thread::sleep(Duration::from_millis(FIN_GAP_MS));
        }
    }
    stat.mark_done();
}

/// A receiver's private view of one stream, for loss and jitter.
struct Track {
    seen: bool,
    highest: u64,
    packets: u64,
    /// The previous datagram's transit time (arrival - send), microseconds.
    transit: i64,
    jitter: f64,
    /// When the latest data datagram arrived, µs since `shared.epoch`; 0 if none yet.
    last_us: u64,
}

impl Track {
    fn new() -> Track {
        Track { seen: false, highest: 0, packets: 0, transit: 0, jitter: 0.0, last_us: 0 }
    }
}

/// Marks a receiver's stream done, its data having ended with the last datagram that arrived.
fn end_stream(stat: &StreamStat, track: Option<&Track>) {
    if let Some(track) = track {
        if track.last_us > 0 {
            stat.mark_finished(track.last_us);
        }
    }
    stat.mark_done();
}

/// True when every stream this call answers for is done.
fn finished(shared: &Shared, only: Option<usize>) -> bool {
    match only {
        Some(index) => match shared.streams.get(index) {
            Some(stat) => stat.done.load(Ordering::Relaxed),
            None => true,
        },
        None => shared.all_done(),
    }
}

/// Receives datagrams and demultiplexes them by stream id into `shared.streams`:
/// bytes, packets, lost, out_of_order and RFC 3550 jitter (µs). A FIN marks its
/// stream done; HELLOs are ignored. `only`: Some(i) returns when stream i is done,
/// None when all are. Always returns on stop, and marks its stream(s) done.
/// `peer`: Some(ip) drops datagrams from any other address (for an unconnected
/// socket); None takes everything (a connected socket, which the kernel filters).
pub fn udp_recv(socket: UdpSocket, shared: Arc<Shared>, only: Option<usize>, buflen: usize, peer: Option<IpAddr>) {
    let count = shared.streams.len();
    let _ = socket.set_read_timeout(Some(Duration::from_millis(POLL_MS)));
    let fd = sys::fd_of(&socket);
    match only {
        Some(index) => {
            if let Some(stat) = shared.streams.get(index) {
                store_buffers(stat, fd);
            }
        }
        None => {
            for stat in shared.streams.iter() {
                store_buffers(stat, fd);
            }
        }
    }

    let size = if buflen > RECV_BUFFER { buflen } else { RECV_BUFFER };
    let mut buffer = vec![0u8; size];
    let mut tracks: Vec<Track> = Vec::with_capacity(count);
    let mut i = 0;
    while i < count {
        tracks.push(Track::new());
        i += 1;
    }
    let base = Instant::now();
    // A diagnose probe: also reduce stream 0's datagrams to bins and steps.
    let mut collector = if shared.diag { Some(Collector::new()) } else { None };

    loop {
        if shared.stopped() || finished(&*shared, only) {
            break;
        }
        let received = match peer {
            Some(want) => match socket.recv_from(&mut buffer) {
                Ok((length, from)) => {
                    if from.ip() != want {
                        continue;
                    }
                    Ok(length)
                }
                Err(error) => Err(error),
            },
            None => socket.recv(&mut buffer),
        };
        let length = match received {
            Ok(length) => length,
            Err(error) => {
                let kind = error.kind();
                if kind == io::ErrorKind::WouldBlock
                    || kind == io::ErrorKind::TimedOut
                    || kind == io::ErrorKind::Interrupted
                    || kind == io::ErrorKind::ConnectionRefused
                {
                    continue;
                }
                if !shared.stopped() {
                    shared.fail(format!("UDP receive: {error}"));
                }
                break;
            }
        };
        if length < UDP_HEADER || length > buffer.len() {
            continue;
        }
        let kind = buffer[0];
        let id = buffer[1] as usize;
        let (stat, track) = match (shared.streams.get(id), tracks.get_mut(id)) {
            (Some(stat), Some(track)) => (stat, track),
            _ => continue,
        };
        let sequence = u64_be_at(&buffer, 4);
        if kind == KIND_HELLO {
            continue;
        }
        if kind == KIND_FIN {
            // The FIN's count also catches loss at the tail of the test, unless it is
            // implausibly far past anything seen.
            let next = if track.seen { track.highest.saturating_add(1) } else { 0 };
            if track.packets <= sequence && sequence <= next.saturating_add(FIN_SLACK) {
                let lost = sequence - track.packets;
                let by_highest = if track.seen { next.saturating_sub(track.packets) } else { 0 };
                stat.lost.store(if lost > by_highest { lost } else { by_highest }, Ordering::Relaxed);
            }
            end_stream(stat, Some(&*track));
            continue;
        }
        if kind != KIND_DATA {
            continue;
        }

        let sent_us = u64_be_at(&buffer, 12);
        let arrived = Instant::now();
        let arrival_us = micros_since(arrived, base);
        let at_us = shared.micros_at(arrived);
        if id == 0 {
            if let Some(collector) = collector.as_mut() {
                let step = ((buffer[2] as u32) << 8) | (buffer[3] as u32);
                collector.packet(step, sequence, arrival_us, sent_us, length as u64);
            }
        }
        stat.mark_started(at_us);
        track.last_us = at_us;
        stat.bytes.fetch_add(length as u64, Ordering::Relaxed);
        stat.packets.fetch_add(1, Ordering::Relaxed);
        track.packets = track.packets.saturating_add(1);
        if track.seen && sequence <= track.highest {
            stat.out_of_order.fetch_add(1, Ordering::Relaxed);
        } else {
            track.highest = sequence;
        }
        stat.lost.store(track.highest.saturating_add(1).saturating_sub(track.packets), Ordering::Relaxed);

        // RFC 3550 6.4.1: J += (|D| - J) / 16, with D the change in transit time.
        // The two clocks differ by a constant, which cancels in D.
        let transit = (arrival_us as i64).wrapping_sub(sent_us as i64);
        if track.seen {
            let change = transit.wrapping_sub(track.transit);
            let change = if change < 0 { (change as f64) * -1.0 } else { change as f64 };
            track.jitter += (change - track.jitter) / 16.0;
            let jitter = if track.jitter > 0.0 { track.jitter as u64 } else { 0 };
            stat.jitter_us.store(jitter, Ordering::Relaxed);
        }
        track.transit = transit;
        track.seen = true;
    }

    if let Some(collector) = collector {
        let (bins, steps) = collector.finish();
        if let Ok(mut data) = shared.data.lock() {
            data.bins = bins;
            data.steps = steps;
        }
    }
    match only {
        Some(index) => {
            if let Some(stat) = shared.streams.get(index) {
                end_stream(stat, tracks.get(index));
            }
        }
        None => {
            let mut index = 0;
            for stat in shared.streams.iter() {
                end_stream(stat, tracks.get(index));
                index += 1;
            }
        }
    }
}

/// Reverse-mode hole punching, client side: sends one HELLO for stream `index` from
/// `socket` (connected to the server's data port). The client sends `HELLO_ROUNDS`
/// rounds, one HELLO per stream each, `HELLO_GAP_MS` apart.
pub fn udp_hello(socket: &UdpSocket, index: usize) -> io::Result<()> {
    let mut buffer = [0u8; UDP_HEADER];
    write_header(&mut buffer, KIND_HELLO, index, 0, 0);
    socket.send(&buffer)?;
    Ok(())
}

/// Server side: waits up to `timeout` for a HELLO from each of `streams` stream ids
/// and returns each one's source address (index = id). TimedOut if any is missing.
/// HELLOs from any address but `peer` (the control connection's) are ignored.
pub fn udp_wait_hellos(socket: &UdpSocket, streams: usize, timeout: Duration, peer: IpAddr) -> io::Result<Vec<SocketAddr>> {
    let mut found: Vec<Option<SocketAddr>> = Vec::with_capacity(streams);
    let mut i = 0;
    while i < streams {
        found.push(None);
        i += 1;
    }
    let mut missing = streams;
    let started = Instant::now();
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    let mut buffer = vec![0u8; RECV_BUFFER];

    while missing > 0 {
        if started.elapsed() >= timeout {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out waiting for UDP hello datagrams"));
        }
        match socket.recv_from(&mut buffer) {
            Ok((length, from)) => {
                if from.ip() != peer {
                    continue;
                }
                if length >= UDP_HEADER && buffer[0] == KIND_HELLO {
                    let id = buffer[1] as usize;
                    if let Some(slot) = found.get_mut(id) {
                        if slot.is_none() {
                            *slot = Some(from);
                            missing -= 1;
                        }
                    }
                }
            }
            Err(error) => {
                let kind = error.kind();
                if kind == io::ErrorKind::WouldBlock
                    || kind == io::ErrorKind::TimedOut
                    || kind == io::ErrorKind::Interrupted
                    || kind == io::ErrorKind::ConnectionRefused
                {
                    continue;
                }
                return Err(error);
            }
        }
    }

    let mut addresses = Vec::with_capacity(streams);
    for slot in found.iter() {
        match *slot {
            Some(address) => addresses.push(address),
            None => return Err(io::Error::from(io::ErrorKind::TimedOut)),
        }
    }
    Ok(addresses)
}
