//! The Linux watchers: volume and microphone through PulseAudio / PipeWire (`pactl`), camera by
//! who holds `/dev/video*`, Bluetooth through BlueZ, Wi-Fi through NetworkManager, downloads
//! through inotify, position through GeoClue, charger and brightness through kernel events.
//! Each sleeps until something happens.

use super::{BtEvent, InUse};
use crate::activity::Link;
use crate::ffi::{PostMessageW, HANDLE};
use crate::setup;
use crate::win::{
    WM_APP_BRIGHTNESS, WM_APP_BT, WM_APP_DOWNLOAD, WM_APP_POWER, WM_APP_PRIVACY, WM_APP_SETUP, WM_APP_VOLUME, WM_APP_WIFI,
};
use std::collections::HashMap;
use std::ffi::CString;
use std::io::{BufRead, BufReader};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    crate::linux::lock(m)
}

fn thread(name: &str, run: impl FnOnce() + Send + 'static) {
    let _ = std::thread::Builder::new().name(name.into()).stack_size(512 * 1024).spawn(run);
}

// ------------------------------------------------------------------ helpers

/// Wait until one of the descriptors is readable; returns which ones are.
fn wait<const N: usize>(fds: [i32; N], timeout: Option<Duration>) -> [bool; N] {
    let mut polled = fds.map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    let ms = timeout.map_or(-1, |d| d.as_millis().min(i32::MAX as u128) as i32);
    unsafe { libc::poll(polled.as_mut_ptr(), N as libc::nfds_t, ms) };
    polled.map(|p| p.revents != 0)
}

/// Read and throw away everything waiting on a non-blocking descriptor.
fn drain(fd: i32) {
    let mut buf = [0u8; 4096];
    while unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) } > 0 {}
}

struct Inotify(OwnedFd);

impl Inotify {
    fn new() -> Option<Inotify> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        (fd >= 0).then(|| Inotify(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn add(&self, path: &Path, mask: u32) -> bool {
        let Ok(path) = CString::new(path.as_os_str().as_bytes()) else { return false };
        unsafe { libc::inotify_add_watch(self.0.as_raw_fd(), path.as_ptr(), mask) >= 0 }
    }

    fn fd(&self) -> i32 {
        self.0.as_raw_fd()
    }
}

/// `pactl subscribe`: one line per change in the sound server. Ends with the thread that reads it.
struct PactlEvents {
    child: Child,
    lines: BufReader<ChildStdout>,
}

impl PactlEvents {
    fn start() -> Option<PactlEvents> {
        let mut cmd = Command::new("pactl");
        cmd.arg("subscribe").env("LC_ALL", "C").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            })
        };
        let mut child = cmd.spawn().ok()?;
        let lines = BufReader::new(child.stdout.take()?);
        Some(PactlEvents { child, lines })
    }

    fn next(&mut self) -> Option<String> {
        let mut line = String::new();
        self.lines.read_line(&mut line).ok().filter(|n| *n > 0).map(|_| line)
    }

    fn fd(&self) -> i32 {
        self.lines.get_ref().as_raw_fd()
    }
}

impl Drop for PactlEvents {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn pactl(args: &[&str]) -> Option<String> {
    let out = Command::new("pactl").args(args).env("LC_ALL", "C").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

// ---------------------------------------------------------------- location

/// Ask GeoClue for the computer's position once and report to the setup.
pub fn spawn_location(hwnd: HANDLE, inbox: Arc<Mutex<setup::Inbox>>) {
    thread("location", move || {
        let result = read_location();
        lock(&inbox).location = Some(result);
        unsafe { PostMessageW(hwnd, WM_APP_SETUP, 0, 0) };
    });
}

fn property(conn: &Connection, dest: &str, path: &str, interface: &str, name: &str) -> Option<OwnedValue> {
    conn.call_method(Some(dest), path, Some("org.freedesktop.DBus.Properties"), "Get", &(interface, name))
        .ok()?
        .body()
        .deserialize()
        .ok()
}

fn read_location() -> Result<(f32, f32), setup::LocState> {
    const DEST: &str = "org.freedesktop.GeoClue2";
    const CLIENT: &str = "org.freedesktop.GeoClue2.Client";
    let failed = |e: zbus::Error| {
        let denied = e.to_string().contains("AccessDenied");
        if denied { setup::LocState::Denied } else { setup::LocState::Failed }
    };
    let conn = Connection::system().map_err(failed)?;
    let client: OwnedObjectPath = conn
        .call_method(Some(DEST), "/org/freedesktop/GeoClue2/Manager", Some("org.freedesktop.GeoClue2.Manager"), "GetClient", &())
        .map_err(failed)?
        .body()
        .deserialize()
        .map_err(failed)?;
    let set = |name: &str, value: Value| {
        conn.call_method(Some(DEST), &client, Some("org.freedesktop.DBus.Properties"), "Set", &(CLIENT, name, value))
    };
    set("DesktopId", Value::from("notch-island")).map_err(failed)?;
    set("RequestedAccuracyLevel", Value::from(4u32)).map_err(failed)?; // city is plenty for weather
    conn.call_method(Some(DEST), &client, Some(CLIENT), "Start", &()).map_err(failed)?;
    let until = Instant::now() + Duration::from_secs(20);
    let mut found = Err(setup::LocState::Failed);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(400));
        let path = property(&conn, DEST, client.as_str(), CLIENT, "Location")
            .and_then(|v| OwnedObjectPath::try_from(v).ok())
            .filter(|p| p.as_str() != "/");
        let Some(path) = path else { continue };
        let number = |name: &str| {
            property(&conn, DEST, path.as_str(), "org.freedesktop.GeoClue2.Location", name).and_then(|v| f64::try_from(v).ok())
        };
        if let (Some(lat), Some(lon)) = (number("Latitude"), number("Longitude")) {
            found = Ok((lat as f32, lon as f32));
            break;
        }
    }
    let _ = conn.call_method(Some(DEST), &client, Some(CLIENT), "Stop", &());
    found
}

// ------------------------------------------------------------------ volume

fn read_volume() -> Option<(usize, bool)> {
    let volume = pactl(&["get-sink-volume", "@DEFAULT_SINK@"])?;
    let pct: usize = volume.split('%').next()?.rsplit([' ', '/']).find(|w| !w.is_empty())?.parse().ok()?;
    let muted = pactl(&["get-sink-mute", "@DEFAULT_SINK@"])?.contains("yes");
    Some((pct.min(100), muted))
}

/// Posts `WM_APP_VOLUME` whenever the default output's volume or mute changes.
pub fn spawn_volume(hwnd: HANDLE) {
    thread("volume", move || loop {
        let Some(mut events) = PactlEvents::start() else { return };
        let mut last = read_volume();
        while let Some(line) = events.next() {
            // "Event 'change' on sink #55", and "server" when the default output changes.
            if !(line.contains("on sink #") || line.contains("on server")) {
                continue;
            }
            let now = read_volume();
            if now != last {
                last = now;
                if let Some((pct, muted)) = now {
                    unsafe { PostMessageW(hwnd, WM_APP_VOLUME, pct, muted as isize) };
                }
            }
        }
        drop(events);
        std::thread::sleep(Duration::from_secs(10)); // the sound server restarted
    });
}

// ------------------------------------------------------- microphone / camera

/// The program recording from a real input (not the loudness meters of volume controls, not
/// recordings of what is playing).
fn mic_user() -> Option<String> {
    let outputs = pactl(&["list", "source-outputs"])?;
    if !outputs.contains("Source Output #") {
        return None;
    }
    let sources = pactl(&["list", "short", "sources"]).unwrap_or_default();
    let monitors: Vec<&str> = sources
        .lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let index = f.next()?;
            f.next()?.ends_with(".monitor").then_some(index)
        })
        .collect();
    recording_app(&outputs, &monitors)
}

fn recording_app(outputs: &str, monitors: &[&str]) -> Option<String> {
    outputs.split("Source Output #").skip(1).find_map(|block| {
        let field = |key: &str| {
            block.lines().find_map(|l| l.trim().strip_prefix(key)).map(|v| v.trim().trim_matches('"').to_string())
        };
        let source = field("Source: ").unwrap_or_default();
        let ignored = monitors.contains(&source.as_str())
            || field("Corked: ").as_deref() == Some("yes")
            || field("media.name = ").as_deref() == Some("Peak detect")
            || field("resample.method = ").as_deref() == Some("peaks")
            || field("application.id = ").as_deref() == Some("org.PulseAudio.pavucontrol");
        (!ignored).then(|| {
            field("application.name = ")
                .or_else(|| field("application.process.binary = "))
                .unwrap_or_else(|| "An application".to_string())
        })
    })
}

fn cameras() -> Vec<PathBuf> {
    std::fs::read_dir("/dev")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().strip_prefix("video").is_some_and(|n| n.parse::<u32>().is_ok()))
        .map(|e| e.path())
        .collect()
}

/// The program that has a camera open. Programs going through PipeWire are only seen as PipeWire
/// holding the device, so they cannot be named.
fn camera_user() -> Option<String> {
    let me = std::process::id().to_string();
    let mut shared = false;
    for process in std::fs::read_dir("/proc").ok()?.flatten() {
        let pid = process.file_name().to_string_lossy().into_owned();
        if pid == me || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // Other users' processes are not readable and fall out here.
        let Ok(files) = std::fs::read_dir(process.path().join("fd")) else { continue };
        let holds = files.flatten().any(|f| {
            std::fs::read_link(f.path()).is_ok_and(|t| t.to_str().is_some_and(|t| t.starts_with("/dev/video")))
        });
        if !holds {
            continue;
        }
        let name = std::fs::read_to_string(process.path().join("comm")).unwrap_or_default().trim().to_string();
        match name.as_str() {
            "pipewire" => shared = true,
            // Looks at cameras without using them.
            "wireplumber" => {}
            _ => return Some(crate::util::friendly_app(&name)),
        }
    }
    shared.then(|| "An application".to_string())
}

/// Posts `WM_APP_PRIVACY` when microphone / camera use changes.
pub fn spawn_privacy(hwnd: HANDLE, poll_secs: u32) -> Arc<Mutex<InUse>> {
    let shared = Arc::new(Mutex::new(InUse::default()));
    let out = shared.clone();
    thread("privacy", move || {
        let mut events = PactlEvents::start();
        let video = Inotify::new();
        if let Some(v) = &video {
            for camera in cameras() {
                v.add(&camera, libc::IN_OPEN | libc::IN_CLOSE_WRITE | libc::IN_CLOSE_NOWRITE);
            }
            v.add(Path::new("/dev"), libc::IN_CREATE); // a camera plugged in later
        }
        let publish = |now: InUse| {
            let mut g = lock(&out);
            if *g != now {
                *g = now;
                drop(g);
                unsafe { PostMessageW(hwnd, WM_APP_PRIVACY, 0, 0) };
            }
        };
        let mut now = InUse { mic: mic_user(), cam: camera_user() };
        publish(now.clone());
        let every = Duration::from_secs(if poll_secs == 0 { 60 } else { poll_secs as u64 });
        loop {
            let fds = [events.as_ref().map_or(-1, |e| e.fd()), video.as_ref().map_or(-1, |v| v.fd())];
            // Lines already buffered do not make the pipe readable again.
            let buffered = events.as_ref().is_some_and(|e| !e.lines.buffer().is_empty());
            let [sound, camera] = if buffered { [true, false] } else { wait(fds, Some(every)) };
            if sound {
                match events.as_mut().and_then(|e| e.next()) {
                    Some(line) if line.contains("source-output") => now.mic = mic_user(),
                    Some(_) => continue,
                    None => events = None, // fall back to looking every so often
                }
            }
            if camera {
                std::thread::sleep(Duration::from_millis(300)); // probing programs close it at once
                if let Some(v) = &video {
                    drain(v.fd());
                    for camera in cameras() {
                        v.add(&camera, libc::IN_OPEN | libc::IN_CLOSE_WRITE | libc::IN_CLOSE_NOWRITE);
                    }
                }
                now.cam = camera_user();
            }
            if !sound && !camera {
                now = InUse { mic: mic_user(), cam: camera_user() };
            }
            publish(now.clone());
        }
    });
    shared
}

// --------------------------------------------------------------- Bluetooth

/// Every change to a property of one of `service`'s objects.
fn changes(conn: &Connection, service: &'static str, interface: Option<&'static str>) -> Option<MessageIterator> {
    let mut rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(service)
        .ok()?
        .interface("org.freedesktop.DBus.Properties")
        .ok()?
        .member("PropertiesChanged")
        .ok()?;
    if let Some(interface) = interface {
        rule = rule.add_arg(interface).ok()?;
    }
    MessageIterator::for_match_rule(rule.build(), conn, Some(64)).ok()
}

pub fn spawn_bluetooth(hwnd: HANDLE) -> Arc<Mutex<Vec<BtEvent>>> {
    let shared: Arc<Mutex<Vec<BtEvent>>> = Arc::default();
    let out = shared.clone();
    thread("bluetooth", move || {
        const DEVICE: &str = "org.bluez.Device1";
        let Ok(conn) = Connection::system() else { return };
        let Some(signals) = changes(&conn, "org.bluez", Some(DEVICE)) else { return };
        for message in signals.flatten() {
            let Ok((_, changed, _)) = message.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>() else {
                continue;
            };
            let Some(connected) = changed.get("Connected").and_then(|v| bool::try_from(v).ok()) else { continue };
            let header = message.header();
            let Some(path) = header.path() else { continue };
            let name = property(&conn, "org.bluez", path.as_str(), DEVICE, "Alias")
                .and_then(|v| String::try_from(v).ok())
                .unwrap_or_default();
            if name.trim().is_empty() {
                continue;
            }
            lock(&out).push(BtEvent { name, connected });
            unsafe { PostMessageW(hwnd, WM_APP_BT, 0, 0) };
        }
    });
    shared
}

// --------------------------------------------------------------- downloads

pub fn spawn_downloads(hwnd: HANDLE, dir: PathBuf) {
    thread("downloads", move || {
        let Some(watch) = Inotify::new() else { return };
        let mask = libc::IN_CREATE | libc::IN_MODIFY | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO;
        if !watch.add(&dir, mask) {
            return; // folder missing
        }
        loop {
            wait([watch.fd()], None);
            drain(watch.fd());
            unsafe { PostMessageW(hwnd, WM_APP_DOWNLOAD, 0, 0) };
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

// ------------------------------------------------------------------- Wi-Fi

const NM: &str = "org.freedesktop.NetworkManager";

fn read_link(conn: &Connection) -> Link {
    let nm = "/org/freedesktop/NetworkManager";
    let get = |path: &str, interface: &str, name: &str| property(conn, NM, path, interface, name);
    let object = |path: &str, interface: &str, name: &str| {
        get(path, interface, name).and_then(|v| OwnedObjectPath::try_from(v).ok()).filter(|p| p.as_str() != "/")
    };
    let Some(active) = object(nm, NM, "PrimaryConnection") else { return Link::Down };
    const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
    let kind = get(active.as_str(), ACTIVE, "Type").and_then(|v| String::try_from(v).ok()).unwrap_or_default();
    if kind != "802-11-wireless" {
        return Link::Other;
    }
    let device = get(active.as_str(), ACTIVE, "Devices")
        .and_then(|v| Vec::<OwnedObjectPath>::try_from(v).ok())
        .and_then(|d| d.into_iter().next());
    let Some(device) = device else { return Link::Other };
    const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
    let ssid = object(device.as_str(), WIRELESS, "ActiveAccessPoint")
        .and_then(|ap| get(ap.as_str(), "org.freedesktop.NetworkManager.AccessPoint", "Ssid"))
        .and_then(|v| Vec::<u8>::try_from(v).ok())
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    if ssid.is_empty() {
        return Link::Other;
    }
    let kbps = get(device.as_str(), WIRELESS, "Bitrate").and_then(|v| u32::try_from(v).ok()).unwrap_or(0);
    Link::Wifi { ssid, mbps: kbps / 1000 }
}

/// The network's name and whether there is a connection at all; the link speed drifts all the time
/// and is not a change.
fn same_link(a: &Link, b: &Link) -> bool {
    match (a, b) {
        (Link::Wifi { ssid: a, .. }, Link::Wifi { ssid: b, .. }) => a == b,
        _ => a == b,
    }
}

pub fn spawn_wifi(hwnd: HANDLE) -> Arc<Mutex<Link>> {
    let shared = Arc::new(Mutex::new(Link::Down));
    let out = shared.clone();
    thread("wifi", move || {
        let Ok(conn) = Connection::system() else { return };
        let Some(mut signals) = changes(&conn, NM, None) else { return };
        let mut last = None;
        loop {
            let link = read_link(&conn);
            if !last.as_ref().is_some_and(|l| same_link(l, &link)) {
                last = Some(link.clone());
                *lock(&out) = link;
                unsafe { PostMessageW(hwnd, WM_APP_WIFI, 0, 0) };
            }
            // Signal strength reports arrive constantly: only the connection's own objects count.
            loop {
                let Some(Ok(message)) = signals.next() else { return };
                let header = message.header();
                let path = header.path().map_or("", |p| p.as_str());
                if !path.contains("/AccessPoint/") {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    shared
}

// --------------------------------------------------------- power and screen

fn sys_text(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn brightness() -> Option<usize> {
    let dir = std::fs::read_dir("/sys/class/backlight").ok()?.flatten().next()?.path();
    let number = |name: &str| sys_text(&dir.join(name))?.parse::<u64>().ok();
    let max = number("max_brightness").filter(|m| *m > 0)?;
    let now = number("brightness")?;
    Some(((now * 100 + max / 2) / max).min(100) as usize)
}

/// A socket that receives the kernel's device events (what `udevadm monitor` listens to).
fn uevents() -> Option<OwnedFd> {
    unsafe {
        let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, libc::NETLINK_KOBJECT_UEVENT);
        if fd < 0 {
            return None;
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let mut address: libc::sockaddr_nl = std::mem::zeroed();
        address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        address.nl_groups = 1;
        let size = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;
        let bound = libc::bind(fd.as_raw_fd(), &address as *const libc::sockaddr_nl as *const libc::sockaddr, size);
        (bound == 0).then_some(fd)
    }
}

/// Posts `WM_APP_POWER` on charger and battery changes and `WM_APP_BRIGHTNESS` on backlight ones.
pub fn spawn_power(hwnd: HANDLE) {
    thread("power", move || {
        let events = uevents();
        let fd = events.as_ref().map_or(-1, |e| e.as_raw_fd());
        let read = || {
            let p = crate::sys::power_now();
            (p.pct, p.on_ac, p.charging)
        };
        let (mut power, mut light) = (read(), brightness());
        // Windows sends the current value once, which the app takes as the starting point.
        if let Some(pct) = light {
            unsafe { PostMessageW(hwnd, WM_APP_BRIGHTNESS, pct, 0) };
        }
        loop {
            // Not every battery driver announces a new percentage, so look now and then too.
            wait([fd], Some(Duration::from_secs(if fd < 0 { 3 } else { 30 })));
            drain(fd);
            let now = read();
            if now != power {
                power = now;
                unsafe { PostMessageW(hwnd, WM_APP_POWER, 0, 0) };
            }
            let now = brightness();
            if now != light {
                light = now;
                if let Some(pct) = now {
                    unsafe { PostMessageW(hwnd, WM_APP_BRIGHTNESS, pct, 0) };
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meters_and_monitor_recordings_are_not_the_microphone() {
        let list = "Source Output #1\n\tSource: 9\n\tCorked: no\n\t\tapplication.name = \"Recorder\"\n\
                    Source Output #2\n\tSource: 4\n\tCorked: no\n\t\tmedia.name = \"Peak detect\"\n\
                    Source Output #3\n\tSource: 4\n\tCorked: no\n\t\tapplication.name = \"Zoom\"\n";
        assert_eq!(recording_app(list, &["9"]).as_deref(), Some("Zoom"));
        assert_eq!(recording_app(list, &["9", "4"]), None);
    }
}
