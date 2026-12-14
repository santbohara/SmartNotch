//! Game-bar ping: one ICMP echo per second to `ping_host` on a background thread (no admin
//! rights needed). Only runs while the game bar shows the ping readout.

#[cfg(windows)]
use crate::ffi::*;
#[cfg(target_os = "linux")]
use crate::ffi::{PostMessageW, HANDLE};
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// No reply yet / host unreachable.
pub const NONE: u32 = u32::MAX;

pub struct Pinger {
    rtt: Arc<AtomicU32>,
    gen: Arc<AtomicU64>,
    host: String,
    on: bool,
}

fn resolve(host: &str) -> Option<u32> {
    (host, 0).to_socket_addrs().ok()?.find_map(|a| match a.ip() {
        IpAddr::V4(v4) => Some(u32::from_ne_bytes(v4.octets())), // IPAddr is network byte order
        IpAddr::V6(_) => None,
    })
}

#[cfg(windows)]
fn echo(h: HANDLE, dest: u32) -> Option<u32> {
    let data = *b"notch-island-ping";
    // ICMP_ECHO_REPLY (40 bytes on x64) + payload + room for an ICMP error.
    let mut reply = [0u64; 16];
    let n = unsafe {
        IcmpSendEcho(
            h,
            dest,
            data.as_ptr().cast(),
            data.len() as u16,
            std::ptr::null(),
            reply.as_mut_ptr().cast(),
            128,
            1000,
        )
    };
    // Layout: Address u32, Status u32, RoundTripTime u32.
    let words = reply.as_ptr() as *const u32;
    let (status, rtt) = unsafe { (*words.add(1), *words.add(2)) };
    (n > 0 && status == 0).then_some(rtt)
}

/// An open ICMP channel.
#[cfg(windows)]
struct Icmp(HANDLE);

#[cfg(windows)]
impl Icmp {
    fn open() -> Option<Icmp> {
        let h = unsafe { IcmpCreateFile() };
        (h != 0 && h != -1).then_some(Icmp(h))
    }
    fn echo(&self, dest: u32) -> Option<u32> {
        echo(self.0, dest)
    }
}

#[cfg(windows)]
impl Drop for Icmp {
    fn drop(&mut self) {
        unsafe { IcmpCloseHandle(self.0) };
    }
}

/// An unprivileged "ping socket" (allowed by `net.ipv4.ping_group_range`, the default on current
/// distributions).
#[cfg(target_os = "linux")]
struct Icmp(std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
impl Icmp {
    fn open() -> Option<Icmp> {
        use std::os::fd::FromRawFd;
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::IPPROTO_ICMP) };
        if fd < 0 {
            return None;
        }
        let tv = libc::timeval { tv_sec: 1, tv_usec: 0 };
        unsafe {
            libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVTIMEO, &tv as *const _ as *const libc::c_void, std::mem::size_of_val(&tv) as u32)
        };
        Some(Icmp(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }))
    }

    fn echo(&self, dest: u32) -> Option<u32> {
        use std::os::fd::AsRawFd;
        static SEQ: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        // Echo request: type 8, code 0, checksum and id (both filled in by the kernel), sequence.
        let mut packet = [0u8; 8 + 17];
        packet[0] = 8;
        packet[6..8].copy_from_slice(&seq.to_be_bytes());
        packet[8..].copy_from_slice(b"notch-island-ping");
        let mut to: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        to.sin_family = libc::AF_INET as libc::sa_family_t;
        to.sin_addr.s_addr = dest;
        let start = std::time::Instant::now();
        let sent = unsafe {
            libc::sendto(
                self.0.as_raw_fd(),
                packet.as_ptr().cast(),
                packet.len(),
                0,
                &to as *const _ as *const libc::sockaddr,
                std::mem::size_of_val(&to) as u32,
            )
        };
        if sent < 0 {
            return None;
        }
        let mut reply = [0u8; 128];
        while start.elapsed() < Duration::from_secs(1) {
            let n = unsafe { libc::recv(self.0.as_raw_fd(), reply.as_mut_ptr().cast(), reply.len(), 0) };
            if n < 8 {
                return None;
            }
            // Type 0 is the echo reply; a late answer to an earlier request is skipped.
            if reply[0] == 0 && reply[6..8] == seq.to_be_bytes() {
                return Some(start.elapsed().as_millis() as u32);
            }
        }
        None
    }
}

/// One-shot latency check for the Wi-Fi peek: up to four echoes 1.5 s apart (a fresh link needs a
/// moment before DNS and the first hop answer), then the thread ends. The result is stored as
/// `(id, ms)` and `msg` is posted to `hwnd`.
pub fn probe(hwnd: HANDLE, host: String, id: u64, out: Arc<std::sync::Mutex<Option<(u64, u32)>>>, msg: u32) {
    let _ = std::thread::Builder::new().name("probe".into()).stack_size(256 << 10).spawn(move || {
        let Some(icmp) = Icmp::open() else { return };
        for attempt in 0..4 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(1500));
            }
            if let Some(ms) = resolve(&host).and_then(|d| icmp.echo(d)) {
                *out.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, ms));
                unsafe { PostMessageW(hwnd, msg, 0, 0) };
                break;
            }
        }
    });
}

impl Pinger {
    pub fn new() -> Self {
        Self { rtt: Arc::new(AtomicU32::new(NONE)), gen: Arc::new(AtomicU64::new(0)), host: String::new(), on: false }
    }

    /// Start, stop or retarget the worker. Cheap to call every second.
    pub fn set(&mut self, on: bool, host: &str) {
        if on == self.on && host == self.host {
            return;
        }
        let gen = self.gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.on = on;
        self.host = host.to_string();
        self.rtt.store(NONE, Ordering::Relaxed);
        if !on {
            return;
        }
        let (rtt, cur, host) = (self.rtt.clone(), self.gen.clone(), self.host.clone());
        let _ = std::thread::Builder::new().name("ping".into()).spawn(move || {
            let Some(icmp) = Icmp::open() else { return };
            let mut dest = None;
            while cur.load(Ordering::SeqCst) == gen {
                if dest.is_none() {
                    dest = resolve(&host);
                }
                let r = dest.and_then(|d| icmp.echo(d));
                if cur.load(Ordering::SeqCst) != gen {
                    break;
                }
                rtt.store(r.unwrap_or(NONE), Ordering::Relaxed);
                if r.is_none() {
                    dest = None; // re-resolve next time (DNS change, network switch)
                }
                std::thread::sleep(Duration::from_millis(1000));
            }
        });
    }

    /// Last round-trip time in ms, `None` while unknown or unreachable.
    pub fn ms(&self) -> Option<u32> {
        let v = self.rtt.load(Ordering::Relaxed);
        (self.on && v != NONE).then_some(v)
    }
}

impl Drop for Pinger {
    fn drop(&mut self) {
        self.gen.fetch_add(1, Ordering::SeqCst);
    }
}
