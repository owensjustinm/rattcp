//! OS glue: raw socket creation (so buffers and TCP options are set before
//! connect/listen), socket options, TCP_INFO, the terminal, CPU time and the
//! signalfd. Every raw call goes through `std::os::linux`, whose wrappers return
//! the kernel's answer (-4095..-1 is -errno).
//!
//! Constants are from this machine's /usr/include (asm-generic/socket.h,
//! linux/in.h, linux/in6.h, linux/tcp.h, bits/socket_type.h, asm-generic/errno*.h).

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::linux;
use std::signal::Signals;
use std::time::{Duration, Instant};

use crate::diag::TcpSample;
use crate::model::Config;

const AF_INET: u32 = 2;
const AF_INET6: u32 = 10;
/// SOCK_STREAM | SOCK_CLOEXEC, as std uses (net/socket.rt `STREAM`).
const SOCK_STREAM_CLOEXEC: u32 = 0x8_0001;
/// SOCK_DGRAM | SOCK_CLOEXEC, as std uses (net/socket.rt `DATAGRAMS`).
const SOCK_DGRAM_CLOEXEC: u32 = 0x8_0002;
/// SOCK_NONBLOCK, or'ed into the type for a connect that can time out.
const SOCK_NONBLOCK: u32 = 0x800;

const SOL_SOCKET: u32 = 1;
const SO_REUSEADDR: u32 = 2;
const SO_SNDBUF: u32 = 7;
const SO_RCVBUF: u32 = 8;
const IPPROTO_IP: u32 = 0;
const IP_TOS: u32 = 1;
const IPPROTO_IPV6: u32 = 41;
const IPV6_TCLASS: u32 = 67;
const SOL_TCP: u32 = 6;
const TCP_MAXSEG: u32 = 2;
const TCP_INFO: u32 = 11;
const TCP_CONGESTION: u32 = 13;

const TCGETS: u32 = 0x5401;
const TIOCGWINSZ: u32 = 0x5413;
const RUSAGE_SELF: u32 = 0;
const POLLIN: u8 = 1;
const POLLOUT: u8 = 4;
/// The longest single wait in `tcp_connect`, so a signal is noticed promptly.
const CONNECT_SLICE_MS: u128 = 200;

const EINTR: isize = -4;
const EISCONN: isize = -106;
const EALREADY: isize = -114;
const EINPROGRESS: isize = -115;
const LISTEN_BACKLOG: u32 = 128;

/// Turns a raw kernel answer into a result: negative means -errno.
pub fn check(answer: isize) -> io::Result<usize> {
    if answer < 0 {
        let code = answer.checked_neg().unwrap_or(isize::MAX);
        let code = if code > i32::MAX as isize { i32::MAX } else { code as i32 };
        Err(io::Error::from_raw_os_error(code))
    } else {
        Ok(answer as usize)
    }
}

/// The descriptor as the `std::os::linux` wrappers take it (u32::MAX if negative).
pub fn fd_of<S: AsRawFd>(socket: &S) -> u32 {
    u32::try_from(socket.as_raw_fd()).unwrap_or(u32::MAX)
}

/// The first address that `host` resolves to.
pub fn resolve(host: &str, port: u16) -> io::Result<SocketAddr> {
    let mut addresses = (host, port).to_socket_addrs()?;
    match addresses.next() {
        Some(address) => Ok(address),
        None => Err(io::Error::new(io::ErrorKind::InvalidInput, "could not resolve to any addresses")),
    }
}

/// 0.0.0.0:port or [::]:port.
pub fn wildcard(port: u16, ipv6: bool) -> SocketAddr {
    if ipv6 {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port)
    }
}

/// A `sockaddr_in` (16 bytes) or `sockaddr_in6` (28 bytes), laid out as std's
/// private `encode` does (net/encoding.rt): family u16 LE, port BE, then the address.
fn sockaddr(address: SocketAddr) -> ([u8; 28], usize) {
    let mut raw = [0u8; 28];
    let port = address.port().to_be_bytes();
    raw[2] = port[0];
    raw[3] = port[1];
    match address {
        SocketAddr::V4(it) => {
            raw[0] = AF_INET as u8;
            let octets = it.ip().octets();
            let mut i = 0;
            while i < 4 {
                raw[4 + i] = octets[i];
                i += 1;
            }
            (raw, 16)
        }
        SocketAddr::V6(it) => {
            raw[0] = AF_INET6 as u8;
            let flow = it.flowinfo().to_le_bytes();
            let octets = it.ip().octets();
            let scope = it.scope_id().to_le_bytes();
            let mut i = 0;
            while i < 4 {
                raw[4 + i] = flow[i];
                raw[24 + i] = scope[i];
                i += 1;
            }
            let mut j = 0;
            while j < 16 {
                raw[8 + j] = octets[j];
                j += 1;
            }
            (raw, 28)
        }
    }
}

fn family_of(address: SocketAddr) -> u32 {
    if address.is_ipv4() { AF_INET } else { AF_INET6 }
}

/// A new raw socket's descriptor.
fn new_socket(family: u32, kind: u32) -> io::Result<u32> {
    let fd = check(linux::socket(family, kind, 0))?;
    if fd > i32::MAX as usize {
        return Err(io::Error::new(io::ErrorKind::Other, "descriptor out of range"));
    }
    Ok(fd as u32)
}

fn bind_raw(fd: u32, address: SocketAddr) -> io::Result<()> {
    let (raw, size) = sockaddr(address);
    check(linux::bind(fd, Some(&raw[..size]), size as u32))?;
    Ok(())
}

/// Starts a connect on a non-blocking socket. Ok(true): connected already;
/// Ok(false): in progress (EINPROGRESS/EALREADY). Retries EINTR; EISCONN is success.
fn connect_raw(fd: u32, address: SocketAddr) -> io::Result<bool> {
    let (raw, size) = sockaddr(address);
    loop {
        let answer = linux::connect(fd, Some(&raw[..size]), size as u32);
        if answer == EINTR {
            continue;
        }
        if answer == EISCONN {
            return Ok(true);
        }
        if answer == EINPROGRESS || answer == EALREADY {
            return Ok(false);
        }
        check(answer)?;
        return Ok(true);
    }
}

/// Waits until a connecting socket is writable (connected or failed), in slices of at
/// most 200 ms, looking at the signalfd between them. TimedOut once `deadline` passes;
/// Interrupted if a signal is pending (it is left for the caller).
fn wait_connected(fd: u32, deadline: Instant, signals: Option<&Signals>) -> io::Result<()> {
    let [a, b, c, d] = fd.to_le_bytes();
    loop {
        if let Some(set) = signals {
            if wait_signal(set, 0) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "connection timed out"));
        }
        let left = deadline.saturating_duration_since(now).as_millis();
        let slice = if left > CONNECT_SLICE_MS { CONNECT_SLICE_MS } else { left };
        let slice = if slice < 1 { 1 } else { slice as u32 };
        let mut entry = [a, b, c, d, POLLOUT, 0, 0, 0];
        let answer = linux::poll(&mut entry, 1, slice);
        if answer == EINTR || answer == 0 {
            continue;
        }
        check(answer)?;
        // POLLOUT, or POLLERR/POLLHUP for a failed connect: SO_ERROR tells which.
        if entry[6] != 0 || entry[7] != 0 {
            return Ok(());
        }
    }
}

fn set_reuseaddr(fd: u32) -> io::Result<()> {
    let one: u32 = 1;
    check(linux::setsockopt_reuseaddr(fd, SOL_SOCKET, SO_REUSEADDR, Some(&one.to_le_bytes()), 4))?;
    Ok(())
}

/// SO_SNDBUF and SO_RCVBUF to `bytes` (the kernel doubles it and caps it at
/// net.core.{w,r}mem_max). 0 leaves both alone.
fn set_window(fd: u32, bytes: u32) -> io::Result<()> {
    if bytes == 0 {
        return Ok(());
    }
    let value = bytes.to_le_bytes();
    let sent = check(linux::setsockopt_sndbuf(fd, SOL_SOCKET, SO_SNDBUF, Some(&value), 4));
    let received = check(linux::setsockopt_rcvbuf(fd, SOL_SOCKET, SO_RCVBUF, Some(&value), 4));
    sent?;
    received?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Options that Rattle's std has no wrapper for: IP_TOS, IPV6_TCLASS, TCP_MAXSEG,
// TCP_CONGESTION.
//
// HACK — only valid in unproved builds (`rattle build --unproved`, Bazel
// `proved = False`). Each `std::os::linux::setsockopt_*` wrapper is a thin body
// that passes its five arguments unchanged to a `#[system_call = "..."]`
// declaration (e.g. library/std/src/os/linux.rt: `setsockopt_ip_ttl` forwards
// `number_1..number_5` and the slice's pointer to `raw::setsockopt_ip_ttl`). The
// runtime's call table (compiler/backend/runtime/src/calls.rt) maps every
// `setsockopt_*` name to the same Linux syscall 54 (setsockopt), and the routine
// is only `mov eax, 54; syscall` (compiler/backend/runtime/src/linux.rt `call`).
// The wrapper's fixed (level, optname) pair lives solely in its `requires
// may_pass` clause, a proof obligation that nothing checks at run time
// (docs/GUIDE.md). So calling, say, `setsockopt_ip_ttl(fd, 0, 1, ..)` issues a
// real `setsockopt(fd, IPPROTO_IP, IP_TOS, ..)`. A proved build would reject
// these calls. All three are best-effort: callers ignore the result.
// ---------------------------------------------------------------------------

/// IP_TOS (IPv4) or IPV6_TCLASS (IPv6; IP_TOS too, for v4-mapped peers). 0 leaves it alone.
fn set_tos(fd: u32, ipv4: bool, tos: u32) -> io::Result<()> {
    if tos == 0 {
        return Ok(());
    }
    let value = (tos & 0xff).to_le_bytes();
    if ipv4 {
        check(linux::setsockopt_ip_ttl(fd, IPPROTO_IP, IP_TOS, Some(&value), 4))?;
    } else {
        let _ = check(linux::setsockopt_ip_ttl(fd, IPPROTO_IP, IP_TOS, Some(&value), 4));
        check(linux::setsockopt_ipv6_unicast_hops(fd, IPPROTO_IPV6, IPV6_TCLASS, Some(&value), 4))?;
    }
    Ok(())
}

/// TCP_MAXSEG; only meaningful before connect/listen. 0 leaves it alone.
fn set_mss(fd: u32, mss: u32) -> io::Result<()> {
    if mss == 0 {
        return Ok(());
    }
    check(linux::setsockopt_nodelay(fd, SOL_TCP, TCP_MAXSEG, Some(&mss.to_le_bytes()), 4))?;
    Ok(())
}

/// TCP_CONGESTION by name (e.g. "bbr"). Empty leaves it alone.
fn set_congestion(fd: u32, name: &str) -> io::Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 255 {
        return Ok(());
    }
    check(linux::setsockopt_nodelay(fd, SOL_TCP, TCP_CONGESTION, Some(bytes), bytes.len() as u32))?;
    Ok(())
}

/// Options for a TCP socket that must be in place before connect or listen.
fn prepare_tcp(fd: u32, ipv4: bool, cfg: &Config) {
    let _ = set_window(fd, cfg.window);
    let _ = set_mss(fd, cfg.mss);
    let _ = set_congestion(fd, cfg.congestion.as_str());
    let _ = set_tos(fd, ipv4, cfg.tos);
}

/// Connects with SO_SNDBUF/SO_RCVBUF, MSS, congestion control and TOS set before
/// connect (so window scaling is negotiated for the requested window), then applies nodelay.
/// Gives up with `TimedOut` after `timeout`, and with `Interrupted` (leaving the signal
/// pending) as soon as a signal arrives on `signals`. The stream it returns is blocking.
pub fn tcp_connect(address: SocketAddr, cfg: &Config, timeout: Duration, signals: Option<&Signals>) -> io::Result<TcpStream> {
    let started = Instant::now();
    let deadline = match started.checked_add(timeout) {
        Some(instant) => instant,
        None => started,
    };
    let fd = new_socket(family_of(address), SOCK_STREAM_CLOEXEC | SOCK_NONBLOCK)?;
    // The stream owns the descriptor from here on, so an early return closes it.
    let stream = unsafe { TcpStream::from_raw_fd(fd as i32) };
    prepare_tcp(fd, address.is_ipv4(), cfg);
    if !connect_raw(fd, address)? {
        wait_connected(fd, deadline, signals)?;
        if let Some(error) = stream.take_error()? {
            return Err(error);
        }
    }
    stream.set_nonblocking(false)?;
    if cfg.nodelay {
        let _ = stream.set_nodelay(true);
    }
    Ok(stream)
}

/// Listens with SO_REUSEADDR and the same pre-listen options; accepted sockets inherit them.
pub fn tcp_listen(address: SocketAddr, cfg: &Config) -> io::Result<TcpListener> {
    let fd = new_socket(family_of(address), SOCK_STREAM_CLOEXEC)?;
    let listener = unsafe { TcpListener::from_raw_fd(fd as i32) };
    set_reuseaddr(fd)?;
    prepare_tcp(fd, address.is_ipv4(), cfg);
    bind_raw(fd, address)?;
    check(linux::listen(fd, LISTEN_BACKLOG))?;
    Ok(listener)
}

/// Options for an accepted connection: nodelay, TOS, and the window again (harmless).
pub fn tune_accepted(stream: &TcpStream, cfg: &Config) {
    let fd = fd_of(stream);
    if cfg.nodelay {
        let _ = stream.set_nodelay(true);
    }
    let ipv4 = match stream.local_addr() {
        Ok(address) => address.is_ipv4(),
        Err(_) => false,
    };
    let _ = set_tos(fd, ipv4, cfg.tos);
    let _ = set_window(fd, cfg.window);
}

/// A bound UDP socket with SO_REUSEADDR, the window and TOS set before bind.
pub fn udp_bind(address: SocketAddr, cfg: &Config) -> io::Result<UdpSocket> {
    let fd = new_socket(family_of(address), SOCK_DGRAM_CLOEXEC)?;
    let socket = unsafe { UdpSocket::from_raw_fd(fd as i32) };
    let _ = set_reuseaddr(fd);
    let _ = set_window(fd, cfg.window);
    let _ = set_tos(fd, address.is_ipv4(), cfg.tos);
    bind_raw(fd, address)?;
    Ok(socket)
}

/// SO_SNDBUF as the kernel reports it (the doubled value); 0 on error.
pub fn sndbuf(fd: u32) -> u64 {
    let mut value = [0u8; 128];
    let mut size = [128u8, 0, 0, 0];
    if linux::getsockopt_sndbuf(fd, SOL_SOCKET, SO_SNDBUF, &mut value, &mut size) < 0 {
        return 0;
    }
    u32::from_le_bytes([value[0], value[1], value[2], value[3]]) as u64
}

/// SO_RCVBUF as the kernel reports it (the doubled value); 0 on error.
pub fn rcvbuf(fd: u32) -> u64 {
    let mut value = [0u8; 128];
    let mut size = [128u8, 0, 0, 0];
    if linux::getsockopt_rcvbuf(fd, SOL_SOCKET, SO_RCVBUF, &mut value, &mut size) < 0 {
        return 0;
    }
    u32::from_le_bytes([value[0], value[1], value[2], value[3]]) as u64
}

/// The parts of `struct tcp_info` that rattcp shows.
#[derive(Clone, Copy)]
pub struct TcpInfo {
    /// tcpi_total_retrans.
    pub retrans: u64,
    /// tcpi_snd_cwnd, in segments.
    pub cwnd: u64,
    /// tcpi_rtt, microseconds.
    pub rtt_us: u64,
    /// tcpi_snd_mss.
    pub mss: u64,
}

// Offsets in struct tcp_info (/usr/include/linux/tcp.h): 8 single bytes, then u32s
// rto@8 ato@12 snd_mss@16 rcv_mss@20 unacked@24 sacked@28 lost@32 retrans@36
// fackets@40 last_*@44..56 pmtu@60 rcv_ssthresh@64 rtt@68 rttvar@72
// snd_ssthresh@76 snd_cwnd@80 advmss@84 reordering@88 rcv_rtt@92 rcv_space@96
// total_retrans@100, then u64 pacing_rate@104 ... bytes_received@128 (which
// tests/programs/linux/tcp also reads at 128).
const TI_SND_MSS: usize = 16;
const TI_RTT: usize = 68;
const TI_SND_CWND: usize = 80;
const TI_TOTAL_RETRANS: usize = 100;
const TI_NEEDED: usize = 104;

fn u32_at(bytes: &[u8; 512], offset: usize) -> u64 {
    u32::from_le_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]]) as u64
}

/// TCP_INFO for a connected TCP socket; None on error or a too-short answer.
pub fn tcp_info(fd: u32) -> Option<TcpInfo> {
    let mut info = [0u8; 512];
    let mut size = [0u8, 2, 0, 0];
    if linux::getsockopt_tcp_info(fd, SOL_TCP, TCP_INFO, &mut info, &mut size) < 0 {
        return None;
    }
    let filled = u32::from_le_bytes(size) as usize;
    if filled < TI_NEEDED {
        return None;
    }
    Some(TcpInfo {
        retrans: u32_at(&info, TI_TOTAL_RETRANS),
        cwnd: u32_at(&info, TI_SND_CWND),
        rtt_us: u32_at(&info, TI_RTT),
        mss: u32_at(&info, TI_SND_MSS),
    })
}

fn wide_at(bytes: &[u8; 512], offset: usize) -> u64 {
    u32_at(bytes, offset) | (u32_at(bytes, offset + 4) << 32)
}

/// The wider reading of `struct tcp_info` that `--diagnose` analyses. Each field is
/// taken only if the kernel filled the structure that far (older kernels return a
/// shorter one); the rest stay 0. `filled` says how far it went.
pub fn tcp_sample(fd: u32, t_us: u64) -> Option<TcpSample> {
    let mut info = [0u8; 512];
    let mut size = [0u8, 2, 0, 0];
    if linux::getsockopt_tcp_info(fd, SOL_TCP, TCP_INFO, &mut info, &mut size) < 0 {
        return None;
    }
    let filled = u32::from_le_bytes(size) as usize;
    if filled < TI_NEEDED || filled > 512 {
        return None;
    }
    let mut s = TcpSample::new();
    s.t_us = t_us;
    s.filled = filled as u64;
    s.ca_state = info[1] as u64;
    s.mss = u32_at(&info, TI_SND_MSS);
    s.rtt_us = u32_at(&info, TI_RTT);
    s.cwnd = u32_at(&info, TI_SND_CWND);
    s.total_retrans = u32_at(&info, TI_TOTAL_RETRANS);
    // (offset, size) of each later field, checked against what was filled.
    if filled >= 112 {
        s.pacing_rate = wide_at(&info, 104);
    }
    if filled >= 120 {
        s.max_pacing_rate = wide_at(&info, 112);
    }
    if filled >= 128 {
        s.bytes_acked = wide_at(&info, 120);
    }
    if filled >= 152 {
        s.notsent = u32_at(&info, 144);
        s.min_rtt_us = u32_at(&info, 148);
    }
    if filled >= 160 {
        s.data_segs_out = u32_at(&info, 156);
    }
    if filled >= 168 {
        s.delivery_rate = wide_at(&info, 160);
    }
    if filled >= 192 {
        s.busy_us = wide_at(&info, 168);
        s.rwnd_us = wide_at(&info, 176);
        s.sndbuf_us = wide_at(&info, 184);
    }
    if filled >= 216 {
        s.bytes_retrans = wide_at(&info, 208);
    }
    if filled >= 220 {
        s.dsack_dups = u32_at(&info, 216);
    }
    if filled >= 232 {
        s.snd_wnd = u32_at(&info, 228);
    }
    if filled >= 242 {
        s.total_rto = (info[240] as u64) | ((info[241] as u64) << 8);
    }
    Some(s)
}

/// The name of the socket's congestion control algorithm ("cubic", "bbr"), or "".
/// std has no wrapper for this option, so the TCP_INFO one carries it (it passes
/// level, name and buffer straight to getsockopt; see the note on TOS above).
pub fn tcp_congestion(fd: u32) -> String {
    let mut name = [0u8; 16];
    let mut size = [16u8, 0, 0, 0];
    let mut out = String::new();
    if linux::getsockopt_tcp_info(fd, SOL_TCP, TCP_CONGESTION, &mut name, &mut size) < 0 {
        return out;
    }
    for byte in name.iter() {
        if *byte == 0 || !byte.is_ascii_graphic() {
            break;
        }
        out.push(*byte as char);
    }
    out
}

/// (cols, rows) of the terminal on stdout, or (80, 24).
pub fn term_size() -> (usize, usize) {
    let mut size = [0u8; 8];
    if linux::ioctl_tiocgwinsz(1, TIOCGWINSZ, &mut size) != 0 {
        return (80, 24);
    }
    // struct winsize: rows, cols, xpixel, ypixel as u16 LE.
    let rows = u16::from_le_bytes([size[0], size[1]]) as usize;
    let cols = u16::from_le_bytes([size[2], size[3]]) as usize;
    let cols = if cols == 0 { 80 } else { cols };
    let rows = if rows == 0 { 24 } else { rows };
    (cols, rows)
}

/// True if stdout is a terminal (TCGETS succeeds). `Stdout` has no `AsFd` in
/// Rattle's std, so `IsTerminal` cannot be used on it.
pub fn stdout_is_tty() -> bool {
    let mut settings = [0u8; 36];
    linux::ioctl_tcgets(1, TCGETS, &mut settings) == 0
}

fn u64_at(bytes: &[u8; 144], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

/// User + system CPU time of this process in microseconds; 0 on error.
pub fn cpu_micros() -> u64 {
    let mut usage = [0u8; 144];
    if linux::getrusage(RUSAGE_SELF, &mut usage) != 0 {
        return 0;
    }
    // ru_utime {sec @0, usec @8}, ru_stime {sec @16, usec @24}.
    let seconds = u64_at(&usage, 0).saturating_add(u64_at(&usage, 16));
    let micros = u64_at(&usage, 8).saturating_add(u64_at(&usage, 24));
    seconds.saturating_mul(1_000_000).saturating_add(micros)
}

/// Waits up to `ms` for a signal on the signalfd. True if one is pending
/// (the caller then calls `signals.wait()`).
pub fn wait_signal(signals: &std::signal::Signals, ms: u32) -> bool {
    let fd = fd_of(signals).to_le_bytes();
    let mut entry = [fd[0], fd[1], fd[2], fd[3], POLLIN, 0, 0, 0];
    let answer = linux::poll(&mut entry, 1, ms);
    answer > 0 && (entry[6] & POLLIN) != 0
}
