//! Shared types: the test configuration, the live counters that workers update,
//! and the snapshot that the user interface draws.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use crate::diag::{Bin, Step, StepRecv, StepSent, TcpSample};

pub const VERSION: &str = "0.1.0";
pub const DEFAULT_CTL_PORT: u16 = 5100;
pub const DEFAULT_DATA_PORT: u16 = 5101;
pub const MAX_STREAMS: usize = 64;
pub const UDP_HEADER: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UiMode {
    Auto,
    Tui,
    Plain,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub server: bool,
    pub once: bool,
    pub host: String,
    pub ctl_port: u16,
    pub data_port: u16,
    pub udp: bool,
    /// The server sends and the client receives.
    pub reverse: bool,
    pub streams: usize,
    /// Bytes per read or write, or per datagram.
    pub buflen: usize,
    /// Requested SO_SNDBUF and SO_RCVBUF in bytes. 0 leaves the system's default.
    pub window: u32,
    pub duration: f64,
    pub interval: f64,
    /// Bits per second for each stream. 0 is unlimited.
    pub rate_bps: u64,
    pub nodelay: bool,
    /// The IP type of service byte. 0 leaves it alone.
    pub tos: u32,
    /// TCP maximum segment size. 0 leaves it alone.
    pub mss: u32,
    /// TCP congestion control algorithm. Empty leaves it alone.
    pub congestion: String,
    pub ui: UiMode,
    /// A `--diagnose` run (client), or a probe that is part of one (request).
    pub diag: bool,
    /// Server: refuse diagnose probes.
    pub no_diag: bool,
    /// The most any UDP probe of a diagnosis may offer, bits per second.
    pub diag_cap: u64,
    /// A stepped UDP probe: the sender follows these instead of `rate_bps`.
    pub steps: Vec<Step>,
    /// Keep the test off the screen (the diagnosis prints its own lines).
    pub quiet: bool,
}

impl Config {
    pub fn new() -> Config {
        Config {
            server: false,
            once: false,
            host: String::new(),
            ctl_port: DEFAULT_CTL_PORT,
            data_port: DEFAULT_DATA_PORT,
            udp: false,
            reverse: false,
            streams: 1,
            buflen: 0,
            window: 0,
            duration: 10.0,
            interval: 1.0,
            rate_bps: 0,
            nodelay: false,
            tos: 0,
            mss: 0,
            congestion: String::new(),
            ui: UiMode::Auto,
            diag: false,
            no_diag: false,
            diag_cap: 1_000_000_000,
            steps: Vec::new(),
            quiet: false,
        }
    }
}

/// One stream's counters. Its worker writes them and the interface reads them.
pub struct StreamStat {
    pub bytes: AtomicU64,
    pub packets: AtomicU64,
    /// UDP datagrams that never arrived, as far as the receiver can tell.
    pub lost: AtomicU64,
    /// UDP datagrams that arrived after a later one.
    pub out_of_order: AtomicU64,
    pub jitter_us: AtomicU64,
    pub retrans: AtomicU64,
    /// The congestion window, in segments.
    pub cwnd: AtomicU64,
    pub rtt_us: AtomicU64,
    pub mss: AtomicU64,
    pub sndbuf: AtomicU64,
    pub rcvbuf: AtomicU64,
    /// When the stream's first data was sent or received, in microseconds since
    /// `Shared::epoch` (at least 1). 0: not yet.
    pub started_us: AtomicU64,
    /// When the stream's data ended (last write, EOF, or the last datagram's
    /// arrival), in microseconds since `Shared::epoch`. 0: not yet. Stored before `done`.
    pub finished_us: AtomicU64,
    pub done: AtomicBool,
}

impl StreamStat {
    pub fn new() -> StreamStat {
        StreamStat {
            bytes: AtomicU64::new(0),
            packets: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            out_of_order: AtomicU64::new(0),
            jitter_us: AtomicU64::new(0),
            retrans: AtomicU64::new(0),
            cwnd: AtomicU64::new(0),
            rtt_us: AtomicU64::new(0),
            mss: AtomicU64::new(0),
            sndbuf: AtomicU64::new(0),
            rcvbuf: AtomicU64::new(0),
            started_us: AtomicU64::new(0),
            finished_us: AtomicU64::new(0),
            done: AtomicBool::new(false),
        }
    }

    /// Records the first data's time `us` (from `Shared::micros`), once.
    pub fn mark_started(&self, us: u64) {
        if self.started_us.load(Ordering::Relaxed) == 0 {
            self.started_us.store(if us == 0 { 1 } else { us }, Ordering::Relaxed);
        }
    }

    /// Records when the data ended, once, if any data was seen.
    pub fn mark_finished(&self, us: u64) {
        let started = self.started_us.load(Ordering::Relaxed);
        if started == 0 || self.finished_us.load(Ordering::Relaxed) != 0 {
            return;
        }
        self.finished_us.store(if us < started { started } else { us }, Ordering::Relaxed);
    }

    /// Marks the stream done; `finished_us` must already be stored.
    pub fn mark_done(&self) {
        self.done.store(true, Ordering::Release);
    }
}

/// What one side of a test shares between its threads.
pub struct Shared {
    /// The clock that every stream's `started_us` and `finished_us` count from.
    pub epoch: Instant,
    pub stop: AtomicBool,
    pub streams: Vec<StreamStat>,
    pub error: Mutex<Option<String>>,
    /// Record the extra measurements of a diagnose probe (stream 0 only).
    pub diag: bool,
    pub data: Mutex<DiagData>,
}

/// What a diagnose probe records beyond the ordinary counters.
pub struct DiagData {
    /// The sender's TCP_INFO readings, about every 20 ms.
    pub tcp: Vec<TcpSample>,
    /// The congestion control algorithm in use, if it could be read.
    pub congestion: String,
    /// What a stepped UDP sender sent in each step.
    pub sent: Vec<StepSent>,
    /// What a UDP receiver saw: 10 ms bins and one summary per step.
    pub bins: Vec<Bin>,
    pub steps: Vec<StepRecv>,
}

impl DiagData {
    pub fn new() -> DiagData {
        DiagData { tcp: Vec::new(), congestion: String::new(), sent: Vec::new(), bins: Vec::new(), steps: Vec::new() }
    }
}

impl Shared {
    pub fn new(streams: usize) -> Shared {
        Shared::with_diag(streams, false)
    }

    pub fn with_diag(streams: usize, diag: bool) -> Shared {
        let mut list = Vec::with_capacity(streams);
        let mut i = 0;
        while i < streams {
            list.push(StreamStat::new());
            i += 1;
        }
        Shared { epoch: Instant::now(), stop: AtomicBool::new(false), streams: list, error: Mutex::new(None), diag, data: Mutex::new(DiagData::new()) }
    }

    /// Microseconds from `epoch` to `now`, at least 1 (0 means "not yet" in the stream stats).
    pub fn micros_at(&self, now: Instant) -> u64 {
        let micros = now.saturating_duration_since(self.epoch).as_micros();
        if micros > u64::MAX as u128 {
            u64::MAX
        } else if micros == 0 {
            1
        } else {
            micros as u64
        }
    }

    /// `micros_at(Instant::now())`.
    pub fn micros(&self) -> u64 {
        self.micros_at(Instant::now())
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Keeps the first error, which is usually the cause of the later ones.
    pub fn fail(&self, message: String) {
        let mut slot = self.error.lock().unwrap();
        if slot.is_none() {
            *slot = Some(message);
        }
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap().take()
    }

    pub fn total_bytes(&self) -> u64 {
        let mut total: u64 = 0;
        for stream in self.streams.iter() {
            total = total.saturating_add(stream.bytes.load(Ordering::Relaxed));
        }
        total
    }

    pub fn all_done(&self) -> bool {
        for stream in self.streams.iter() {
            if !stream.done.load(Ordering::Acquire) {
                return false;
            }
        }
        true
    }
}

/// What the far side reports when a test ends.
#[derive(Clone, Debug)]
pub struct RemoteResult {
    pub bytes: u64,
    pub seconds: f64,
    pub cpu_pct: f64,
    pub retrans: u64,
    pub packets: u64,
    pub lost: u64,
    pub out_of_order: u64,
    pub jitter_us: u64,
    pub sndbuf: u64,
    pub rcvbuf: u64,
}

impl RemoteResult {
    pub fn new() -> RemoteResult {
        RemoteResult {
            bytes: 0,
            seconds: 0.0,
            cpu_pct: 0.0,
            retrans: 0,
            packets: 0,
            lost: 0,
            out_of_order: 0,
            jitter_us: 0,
            sndbuf: 0,
            rcvbuf: 0,
        }
    }
}

/// One stream's row in the interface.
#[derive(Clone, Debug)]
pub struct StreamView {
    pub id: usize,
    pub bytes: u64,
    /// Bits per second over the last tick.
    pub bps: f64,
    pub retrans: u64,
    pub cwnd: u64,
    pub rtt_us: u64,
    pub packets: u64,
    pub lost: u64,
    pub jitter_us: u64,
    pub done: bool,
}

/// Everything that one frame of the interface shows. Rates are in bits per second.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// "connecting", "running", "finishing" or "done".
    pub state: &'static str,
    /// "TX" if this side sends, or "RX".
    pub role: &'static str,
    /// "TCP" or "UDP".
    pub proto: &'static str,
    pub peer: String,
    pub buflen: usize,
    pub window_req: u32,
    pub sndbuf: u64,
    pub rcvbuf: u64,
    pub mss: u64,
    pub rate_limit_bps: u64,
    pub elapsed: f64,
    pub duration: f64,
    pub total_bytes: u64,
    pub cur_bps: f64,
    pub avg_bps: f64,
    pub peak_bps: f64,
    pub low_bps: f64,
    /// One rate per tick, oldest first.
    pub history: Vec<f64>,
    pub streams: Vec<StreamView>,
    pub retrans: u64,
    pub rtt_us: u64,
    pub cwnd: u64,
    pub packets: u64,
    pub lost: u64,
    pub out_of_order: u64,
    pub jitter_us: u64,
    /// This process's CPU use, as a percentage of one core.
    pub cpu_pct: f64,
    pub remote: Option<RemoteResult>,
    pub note: String,
}
