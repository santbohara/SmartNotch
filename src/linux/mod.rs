//! What Linux needs around the app that Windows gives for free: a message queue other threads can
//! post to (and that wakes the sleeping main loop), a single-instance socket that doubles as the
//! command line for compositor key bindings, and the window-system backend.

pub mod backend;
pub mod desktop;
pub mod portal;
mod wayland;
mod x11;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::fd::RawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Messages posted from any thread: `(message, wparam, lparam)`, as `PostMessageW` takes them.
static POSTED: Mutex<VecDeque<(u32, usize, isize)>> = Mutex::new(VecDeque::new());
/// Write end of the self-pipe that interrupts the main loop's `poll`.
static WAKE_TX: AtomicI32 = AtomicI32::new(-1);
static WAKE_RX: AtomicI32 = AtomicI32::new(-1);
static QUIT: AtomicBool = AtomicBool::new(false);

/// Where one monitor sits, in the compositor's logical units and in the physical pixels the app
/// counts in. Kept so that window geometry reported by the desktop can be converted.
#[derive(Clone, Copy, Debug)]
pub struct MonitorGeo {
    pub handle: isize,
    pub logical: (i32, i32, i32, i32),
    pub scale: f32,
    /// Top-left corner in the app's physical coordinates.
    pub phys: (i32, i32),
}

static GEO: Mutex<Vec<MonitorGeo>> = Mutex::new(Vec::new());

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set_geometry(list: Vec<MonitorGeo>) {
    *lock(&GEO) = list;
}

pub fn geometry() -> Vec<MonitorGeo> {
    lock(&GEO).clone()
}

/// Is this a Wayland session (as opposed to plain X11)?
pub fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

/// Lower-cased `XDG_CURRENT_DESKTOP` ("kde", "gnome", "sway", ...).
pub fn desktop_name() -> String {
    std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_ascii_lowercase()
}

pub fn init() {
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } == 0 {
        WAKE_RX.store(fds[0], Ordering::SeqCst);
        WAKE_TX.store(fds[1], Ordering::SeqCst);
    }
    // Players and helper programs are not waited for one by one.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }
}

extern "C" fn on_signal(_: libc::c_int) {
    // Only async-signal-safe calls here.
    QUIT.store(true, Ordering::SeqCst);
    wake();
}

fn wake() {
    let fd = WAKE_TX.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = 1u8;
        unsafe { libc::write(fd, &byte as *const u8 as *const libc::c_void, 1) };
    }
}

pub fn post(msg: u32, wp: usize, lp: isize) {
    lock(&POSTED).push_back((msg, wp, lp));
    wake();
}

pub fn take_posted() -> Vec<(u32, usize, isize)> {
    let fd = WAKE_RX.load(Ordering::SeqCst);
    if fd >= 0 {
        let mut buf = [0u8; 64];
        while unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) } > 0 {}
    }
    lock(&POSTED).drain(..).collect()
}

pub fn quit() {
    QUIT.store(true, Ordering::SeqCst);
    wake();
}

pub fn quit_requested() -> bool {
    QUIT.load(Ordering::SeqCst)
}

/// Sleep until window-system input, a posted message or the timeout.
pub fn wait(timeout: Option<Duration>) {
    // Events already read off the socket would not make it readable again.
    if backend::has_pending() || !lock(&POSTED).is_empty() || quit_requested() {
        return;
    }
    let repeat = backend::next_deadline().map(|t| t.saturating_duration_since(Instant::now()));
    let timeout = match (timeout, repeat) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let mut fds = [
        libc::pollfd { fd: WAKE_RX.load(Ordering::SeqCst), events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: backend::fd(), events: libc::POLLIN, revents: 0 },
    ];
    let ms = timeout.map_or(-1, |d| d.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32);
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
}

/// Pace an animation at about 120 frames per second (`fps_cap` limits the actual drawing).
pub fn wait_frame() {
    std::thread::sleep(Duration::from_millis(8));
}

// ------------------------------------------------------- single instance and command line

const COMMANDS: [(&str, &str); 4] =
    [("--toggle", "toggle"), ("--launcher", "launcher"), ("--settings", "settings"), ("--quit", "quit")];

fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| {
        let uid = unsafe { libc::getuid() };
        PathBuf::from(format!("/tmp/notch-island-{uid}"))
    });
    let _ = std::fs::create_dir_all(&dir);
    let display = std::env::var("WAYLAND_DISPLAY").or_else(|_| std::env::var("DISPLAY")).unwrap_or_default();
    let display: String = display.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    dir.join(format!("notch-island-{display}.sock"))
}

/// `None` when this process has nothing more to do: it forwarded its command to the running copy,
/// printed help, or a copy is already running.
pub fn single_instance(args: &[String]) -> Option<UnixListener> {
    if let Some(bad) = args.iter().find(|a| !COMMANDS.iter().any(|c| c.0 == a.as_str())) {
        if bad != "--help" && bad != "-h" {
            eprintln!("notch-island: unknown option {bad}");
        }
        println!("Usage: notch-island [--toggle | --launcher | --settings | --quit]");
        return None;
    }
    let path = socket_path();
    if let Ok(mut running) = UnixStream::connect(&path) {
        for arg in args {
            if let Some((_, word)) = COMMANDS.iter().find(|c| c.0 == arg.as_str()) {
                let _ = writeln!(running, "{word}");
            }
        }
        return None;
    }
    if args.iter().any(|a| a == "--quit") {
        return None;
    }
    let _ = std::fs::remove_file(&path); // left behind by a crash
    match UnixListener::bind(&path) {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("notch-island: cannot create {}: {e}", path.display());
            None
        }
    }
}

/// Act on a command line option or a line received from a second copy.
pub fn run_command(command: &str) {
    use crate::ffi::{WM_HOTKEY, WM_LBUTTONUP};
    use crate::win::{HOTKEY_ID, LAUNCHER_HOTKEY_ID, TRAY_SETTINGS, WM_APP_TRAY};
    match command.trim_start_matches('-') {
        "toggle" => post(WM_HOTKEY, HOTKEY_ID as usize, 0),
        "launcher" => post(WM_HOTKEY, LAUNCHER_HOTKEY_ID as usize, 0),
        "settings" => post(WM_APP_TRAY, TRAY_SETTINGS, crate::ffi::WM_RBUTTONUP as isize),
        "quit" => quit(),
        "tray-click" => post(WM_APP_TRAY, 0, WM_LBUTTONUP as isize),
        _ => {}
    }
}

pub fn serve_commands(listener: UnixListener) {
    let _ = std::thread::Builder::new().name("commands".into()).stack_size(128 * 1024).spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let mut text = String::new();
            let _ = stream.take(256).read_to_string(&mut text);
            for line in text.lines() {
                run_command(line);
            }
        }
    });
}
