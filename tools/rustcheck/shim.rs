//! Stand-ins for the parts of Rattle's standard library that Rust lacks, so that rustc can
//! check and run rattcp. See build.sh beside this file. Not part of the Rattle build.

#![allow(dead_code)]
use std::arch::asm;
fn sc(n: usize, a: usize, b: usize, c: usize, d: usize, e: usize, f: usize) -> isize {
    let r: isize;
    unsafe { asm!("syscall", inlateout("rax") n as isize => r, in("rdi") a, in("rsi") b, in("rdx") c, in("r10") d, in("r8") e, in("r9") f, out("rcx") _, out("r11") _, options(nostack)); }
    r
}
fn op(b: Option<&[u8]>) -> usize { match b { Some(s) => s.as_ptr() as usize, None => 0 } }
pub fn write_all(fd: u32, mut bytes: &[u8]) -> std::io::Result<()> {
    while !bytes.is_empty() { let n = sc(1, fd as usize, bytes.as_ptr() as usize, bytes.len(), 0, 0, 0); if n < 0 { return Err(std::io::Error::from_raw_os_error(-n as i32)); } bytes = &bytes[n as usize..]; }
    Ok(())
}
pub mod linux {
    use super::{sc, op};
    pub fn socket(a: u32, b: u32, c: u32) -> isize { sc(41, a as usize, b as usize, c as usize, 0, 0, 0) }
    pub fn bind(a: u32, b: Option<&[u8]>, c: u32) -> isize { sc(49, a as usize, op(b), c as usize, 0, 0, 0) }
    pub fn connect(a: u32, b: Option<&[u8]>, c: u32) -> isize { sc(42, a as usize, op(b), c as usize, 0, 0, 0) }
    pub fn listen(a: u32, b: u32) -> isize { sc(50, a as usize, b as usize, 0, 0, 0, 0) }
    pub fn getrusage(a: u32, b: &mut [u8]) -> isize { sc(98, a as usize, b.as_mut_ptr() as usize, 0, 0, 0, 0) }
    pub fn poll(b: &mut [u8], n: u32, ms: u32) -> isize { sc(7, b.as_mut_ptr() as usize, n as usize, ms as usize, 0, 0, 0) }
    fn ioctl(a: u32, b: u32, c: &mut [u8]) -> isize { sc(16, a as usize, b as usize, c.as_mut_ptr() as usize, 0, 0, 0) }
    pub fn ioctl_tcgets(a: u32, b: u32, c: &mut [u8]) -> isize { ioctl(a, b, c) }
    pub fn ioctl_tiocgwinsz(a: u32, b: u32, c: &mut [u8]) -> isize { ioctl(a, b, c) }
    fn set(a: u32, b: u32, c: u32, d: Option<&[u8]>, e: u32) -> isize { sc(54, a as usize, b as usize, c as usize, op(d), e as usize, 0) }
    fn get(a: u32, b: u32, c: u32, d: &mut [u8], e: &mut [u8]) -> isize { sc(55, a as usize, b as usize, c as usize, d.as_mut_ptr() as usize, e.as_mut_ptr() as usize, 0) }
    pub fn setsockopt_ip_ttl(a: u32, b: u32, c: u32, d: Option<&[u8]>, e: u32) -> isize { set(a, b, c, d, e) }
    pub fn setsockopt_ipv6_unicast_hops(a: u32, b: u32, c: u32, d: Option<&[u8]>, e: u32) -> isize { set(a, b, c, d, e) }
    pub fn setsockopt_nodelay(a: u32, b: u32, c: u32, d: Option<&[u8]>, e: u32) -> isize { set(a, b, c, d, e) }
    pub fn setsockopt_sndbuf(a: u32, b: u32, c: u32, d: Option<&[u8]>, e: u32) -> isize { set(a, b, c, d, e) }
    pub fn setsockopt_rcvbuf(a: u32, b: u32, c: u32, d: Option<&[u8]>, e: u32) -> isize { set(a, b, c, d, e) }
    pub fn setsockopt_reuseaddr(a: u32, b: u32, c: u32, d: Option<&[u8]>, e: u32) -> isize { set(a, b, c, d, e) }
    pub fn getsockopt_sndbuf(a: u32, b: u32, c: u32, d: &mut [u8], e: &mut [u8]) -> isize { get(a, b, c, d, e) }
    pub fn getsockopt_rcvbuf(a: u32, b: u32, c: u32, d: &mut [u8], e: &mut [u8]) -> isize { get(a, b, c, d, e) }
    pub fn getsockopt_tcp_info(a: u32, b: u32, c: u32, d: &mut [u8], e: &mut [u8]) -> isize { get(a, b, c, d, e) }
}
pub mod signal {
    use super::sc;
    use std::os::fd::{AsRawFd, RawFd};
    #[derive(Clone, Copy, Debug)]
    pub enum Signal { Hangup, Interrupt, Quit, User1, User2, Terminate, WindowChange }
    impl Signal { pub fn number(self) -> u32 { match self { Signal::Hangup => 1, Signal::Interrupt => 2, Signal::Quit => 3, Signal::User1 => 10, Signal::User2 => 12, Signal::Terminate => 15, Signal::WindowChange => 28 } } }
    pub struct Signals(i32);
    impl Signals {
        pub fn new(signals: &[Signal]) -> std::io::Result<Signals> {
            let mut mask: u64 = 0;
            for s in signals { mask |= 1u64 << (s.number() - 1); }
            let m = mask.to_le_bytes();
            sc(14, 0, m.as_ptr() as usize, 0, 8, 0, 0);
            let fd = sc(289, usize::MAX, m.as_ptr() as usize, 8, 0o2000000, 0, 0);
            if fd < 0 { return Err(std::io::Error::from_raw_os_error(-fd as i32)); }
            Ok(Signals(fd as i32))
        }
        pub fn wait(&self) -> std::io::Result<Signal> { let mut b = [0u8; 128]; sc(0, self.0 as usize, b.as_mut_ptr() as usize, 128, 0, 0, 0); Ok(Signal::Interrupt) }
    }
    impl AsRawFd for Signals { fn as_raw_fd(&self) -> RawFd { self.0 } }
}
