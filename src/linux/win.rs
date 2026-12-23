//! The Linux side of the module `src/win.rs` provides on Windows, with the same names: the overlay
//! window, the event queue, the tray icon and menu, autostart, launching things and the launcher's
//! index worker. The window system itself is in `linux/`.

use crate::display::{self, Blocked, Desk, Monitor};
use crate::ffi::{HANDLE, RECT, VK_CAPITAL, VK_NUMLOCK, WM_APP, WM_HOTKEY, WM_LBUTTONUP, WM_RBUTTONUP};
use crate::launcher::{self, Hotkey};
use crate::layout::{Rect, WIN_H, WIN_W};
use crate::linux::backend::{self, Layer};
use crate::linux::{self, desktop, portal};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use crate::fetch::{
    spawn_agenda_fetch, spawn_calendar_list, spawn_google_signin, spawn_nearby, spawn_rates_fetch, spawn_weather_fetch,
    start_nearby_receiving,
};

pub const WM_APP_MEDIA: u32 = WM_APP + 1;
pub const WM_APP_CLIP: u32 = WM_APP + 2;
pub const WM_APP_TRAY: u32 = WM_APP + 3;
pub const WM_APP_NOTIFY: u32 = WM_APP + 4;
/// wParam = volume 0..=100, lParam = muted.
pub const WM_APP_VOLUME: u32 = WM_APP + 5;
pub const WM_APP_PRIVACY: u32 = WM_APP + 6;
pub const WM_APP_BT: u32 = WM_APP + 7;
pub const WM_APP_LAUNCH: u32 = WM_APP + 8;
pub const WM_APP_DOWNLOAD: u32 = WM_APP + 9;
pub const WM_APP_WIFI: u32 = WM_APP + 10;
pub const WM_APP_AGENDA: u32 = WM_APP + 11;
pub const WM_APP_SETUP: u32 = WM_APP + 12;
pub const WM_APP_NEARBY: u32 = WM_APP + 13;
/// A spoken text is ready (see `speech::spawn`).
pub const WM_APP_SPEECH: u32 = WM_APP + 19;
pub const WM_APP_WINDOWS: u32 = WM_APP + 14;
/// Charger or battery level changed.
pub const WM_APP_POWER: u32 = WM_APP + 15;
/// wParam = panel brightness 0..=100.
pub const WM_APP_BRIGHTNESS: u32 = WM_APP + 16;
/// wParam = the lock key that changed.
pub const WM_APP_LOCK: u32 = WM_APP + 17;
/// A demo command posted by `devconsole.exe` (see `demo`). demo
#[cfg(devconsole)]
pub const WM_APP_DEMO: u32 = WM_APP + 18;
pub const HOTKEY_ID: i32 = 1;
pub const LAUNCHER_HOTKEY_ID: i32 = 2;
/// The tray menu's "Open settings" entry (see `App::tray_menu`).
pub const TRAY_SETTINGS: usize = 6;

// ------------------------------------------------------------------ events
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Btn {
    Left,
    Right,
    Middle,
}

/// Everything the window system hands to the application (see `src/win.rs` for each).
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)]
pub enum Ev {
    Mouse,
    Down(Btn, i32, i32),
    Wheel(i32),
    HWheel(i32),
    MediaChanged,
    ClipUpdate,
    ClipReady,
    Tray(u32),
    Hotkey,
    LauncherHotkey,
    LauncherData,
    DisplayChange,
    TaskbarCreated,
    Power,
    Download,
    Wifi,
    Agenda,
    Windows,
    Nearby,
    Setup,
    Speech,
    Char(char),
    Key(usize),
    CtrlKey(launcher::CtrlKey),
    LostFocus,
    Notify,
    Brightness(u32),
    Volume(u32, bool),
    Lock(u16),
    Privacy,
    Bluetooth,
    DragEnter,
    DragOver,
    DragLeave,
    Dropped,
    #[cfg(devconsole)]
    Demo(u32, i32),
}

thread_local! {
    static QUEUE: RefCell<VecDeque<Ev>> = const { RefCell::new(VecDeque::new()) };
    static DROPPED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// The menu entry chosen in the tray, until `popup_menu` collects it.
    static CHOSEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn push(ev: Ev) {
    QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        if (ev == Ev::Mouse || ev == Ev::DragOver) && q.back() == Some(&ev) {
            return;
        }
        q.push_back(ev);
    });
}

pub fn pop() -> Option<Ev> {
    QUEUE.with(|q| q.borrow_mut().pop_front())
}

pub fn set_dropped(paths: Vec<String>) {
    DROPPED.with(|d| *d.borrow_mut() = paths);
}

/// Paths of the last drop (empties the list).
pub fn take_dropped() -> Vec<String> {
    DROPPED.with(|d| std::mem::take(&mut *d.borrow_mut()))
}

/// Read the window system and turn posted messages into events (the window procedure's job).
pub fn pump() {
    backend::with(|b| b.pump());
    for (msg, wp, lp) in linux::take_posted() {
        let ev = match msg {
            WM_APP_MEDIA => Ev::MediaChanged,
            WM_APP_CLIP => Ev::ClipReady,
            WM_APP_TRAY => {
                CHOSEN.with(|c| c.set(wp));
                Ev::Tray(lp as u32)
            }
            WM_HOTKEY if wp as i32 == LAUNCHER_HOTKEY_ID => Ev::LauncherHotkey,
            WM_HOTKEY => Ev::Hotkey,
            WM_APP_NOTIFY => Ev::Notify,
            WM_APP_VOLUME => Ev::Volume(wp.min(100) as u32, lp != 0),
            WM_APP_PRIVACY => Ev::Privacy,
            WM_APP_BT => Ev::Bluetooth,
            WM_APP_LAUNCH => Ev::LauncherData,
            WM_APP_DOWNLOAD => Ev::Download,
            WM_APP_WIFI => Ev::Wifi,
            WM_APP_AGENDA => Ev::Agenda,
            WM_APP_SETUP => Ev::Setup,
            WM_APP_SPEECH => Ev::Speech,
            WM_APP_NEARBY => Ev::Nearby,
            WM_APP_WINDOWS => {
                desktop::acknowledge();
                Ev::Windows
            }
            WM_APP_POWER => Ev::Power,
            WM_APP_BRIGHTNESS => Ev::Brightness(wp.min(100) as u32),
            WM_APP_LOCK => Ev::Lock(wp as u16),
            #[cfg(devconsole)]
            WM_APP_DEMO => Ev::Demo(wp as u32, lp as i32),
            _ => continue,
        };
        push(ev);
    }
}

/// Is the left mouse button held on one of our windows (or a drag begun there)?
pub fn lmb_down() -> bool {
    backend::with(|b| b.button_down()).unwrap_or(false)
}

/// Offer a shelf file to other applications; the drop is finished by the window system.
pub fn drag_out(path: &str) -> bool {
    let id = ISLAND.load(Ordering::Relaxed);
    backend::with(|b| b.drag_out(id, path)).is_some()
}

// ----------------------------------------------------------------- process
pub fn trim_memory() {
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }
}

/// The display with a full-screen window that has the keyboard. Unknown on compositors that do not
/// list windows; there the island is still under full-screen windows (layer "top").
pub fn fullscreen_blocked() -> Blocked {
    desktop::windows().iter().find(|w| w.focused && w.fullscreen).map_or(Blocked::Nowhere, |w| match w.monitor {
        0 => Blocked::Everywhere,
        m => Blocked::On(m),
    })
}

fn led_files(name: &str) -> Vec<PathBuf> {
    let suffix = format!("::{name}");
    std::fs::read_dir("/sys/class/leds")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(&suffix))
        .map(|e| e.path().join("brightness"))
        .collect()
}

fn led_on(files: &[PathBuf]) -> bool {
    files.iter().any(|f| std::fs::read_to_string(f).is_ok_and(|v| v.trim() != "0"))
}

/// Caps / Num Lock as the keyboard lights show it.
pub fn lock_key_on(vk: u16) -> bool {
    led_on(&led_files(if vk == VK_CAPITAL { "capslock" } else { "numlock" }))
}

static LOCK_WATCH: AtomicBool = AtomicBool::new(false);

/// Keys typed into other programs are not visible here, but the keyboard lights are: look at them
/// five times a second while lock-key peeks are on.
fn watch_locks() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("lock-keys".into()).stack_size(128 * 1024).spawn(|| {
            let keys = [(VK_CAPITAL, led_files("capslock")), (VK_NUMLOCK, led_files("numlock"))];
            if keys.iter().all(|k| k.1.is_empty()) {
                return;
            }
            let mut state: Option<[bool; 2]> = None;
            loop {
                if !LOCK_WATCH.load(Ordering::Relaxed) {
                    state = None;
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
                let now = [led_on(&keys[0].1), led_on(&keys[1].1)];
                if let Some(before) = state {
                    for i in 0..2 {
                        if before[i] != now[i] {
                            linux::post(WM_APP_LOCK, keys[i].0 as usize, 0);
                        }
                    }
                }
                state = Some(now);
                std::thread::sleep(Duration::from_millis(200));
            }
        });
    });
}

/// Start a helper or application on its own, detached from our terminal signals.
pub fn start(cmd: &mut Command) -> bool {
    match cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0).spawn() {
        Ok(mut child) => {
            let _ = std::thread::Builder::new().stack_size(64 * 1024).spawn(move || child.wait());
            true
        }
        Err(_) => false,
    }
}

fn run(program: &str, args: &[&str]) -> bool {
    in_path(program).is_some() && start(Command::new(program).args(args))
}

pub fn in_path(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        return Some(PathBuf::from(program)).filter(|p| p.is_file());
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(program)).find(|p| p.is_file())
}

fn xdg_open(target: &str) -> bool {
    run("xdg-open", &[target])
}

/// Start the first of these that is installed.
fn first_of(choices: &[(&str, &[&str])]) -> bool {
    choices.iter().any(|(program, args)| run(program, args))
}

/// Start an application from its `.desktop` file.
fn launch_desktop_file(path: &str) -> bool {
    if run("kioclient", &["exec", path]) && linux::desktop_name().contains("kde") {
        return true;
    }
    if run("gio", &["launch", path]) {
        return true;
    }
    let Some(entry) = std::fs::read_to_string(path).ok().and_then(|t| DesktopEntry::parse(&t)) else { return false };
    let words: Vec<String> = shell_words(&entry.exec).into_iter().filter(|w| !w.starts_with('%')).collect();
    words.split_first().is_some_and(|(program, args)| start(Command::new(program).args(args)))
}

/// Split a command line at blanks, keeping quoted parts together.
fn shell_words(line: &str) -> Vec<String> {
    let (mut words, mut word, mut quote, mut any) = (Vec::new(), String::new(), None, false);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('\\', Some('"')) | ('\\', None) => {
                word.extend(chars.next());
                any = true;
            }
            (c, Some(q)) if c == q => quote = None,
            ('"' | '\'', None) => {
                quote = Some(c);
                any = true;
            }
            (c, None) if c.is_whitespace() => {
                if any {
                    words.push(std::mem::take(&mut word));
                    any = false;
                }
            }
            (c, _) => {
                word.push(c);
                any = true;
            }
        }
    }
    if any {
        words.push(word);
    }
    words
}

/// The fixed Windows targets of the launcher's commands, as their equivalents here.
fn system_target(target: &str) -> Option<bool> {
    let settings = |kcm: &str, gnome: &str| {
        first_of(&[("systemsettings", &[kcm]), ("gnome-control-center", &[gnome]), ("xfce4-settings-manager", &[])])
    };
    let folder = |name: &str| crate::config::user_dir(name).is_some_and(|p| xdg_open(&p.to_string_lossy()));
    Some(match target {
        "taskmgr" => first_of(&[
            ("plasma-systemmonitor", &[]),
            ("gnome-system-monitor", &[]),
            ("xfce4-taskmanager", &[]),
            ("ksysguard", &[]),
        ]),
        "powershell" => {
            std::env::var("TERMINAL").is_ok_and(|t| run(&t, &[]))
                || first_of(&[
                    ("konsole", &[]),
                    ("ptyxis", &["--new-window"]),
                    ("gnome-terminal", &[]),
                    ("kgx", &[]),
                    ("xfce4-terminal", &[]),
                    ("foot", &[]),
                    ("kitty", &[]),
                    ("alacritty", &[]),
                    ("xterm", &[]),
                ])
        }
        "calc" => first_of(&[("kcalc", &[]), ("gnome-calculator", &[]), ("galculator", &[]), ("qalculate-gtk", &[])]),
        "ms-settings:network-wifi" => settings("kcm_networkmanagement", "wifi"),
        "ms-settings:bluetooth" => settings("kcm_bluetooth", "bluetooth"),
        "ms-settings:display" => settings("kcm_kscreen", "display"),
        "ms-settings:sound" => settings("kcm_pulseaudio", "sound"),
        "ms-settings:windowsupdate" => {
            first_of(&[("plasma-discover", &["--mode", "update"]), ("gnome-software", &["--mode=updates"])])
        }
        "ms-settings:appsfeatures" => {
            first_of(&[("plasma-discover", &["--mode", "installed"]), ("gnome-software", &["--mode=installed"])])
        }
        "control" => first_of(&[("systemsettings", &[]), ("gnome-control-center", &[]), ("xfce4-settings-manager", &[])]),
        "shell:Downloads" => folder("Downloads"),
        "shell:Personal" => folder("Documents"),
        "shell:Desktop" => folder("Desktop"),
        "shell:RecycleBinFolder" => xdg_open("trash:///"),
        "shell:Startup" => autostart_file().and_then(|f| f.parent().map(Path::to_path_buf)).is_some_and(|d| {
            let _ = std::fs::create_dir_all(&d);
            xdg_open(&d.to_string_lossy())
        }),
        _ => return None,
    })
}

/// Start / focus an app by its desktop entry id (what a notification carries).
pub fn open_app(id: &str) {
    if id.is_empty() || id.contains('/') {
        return;
    }
    let file = format!("{id}.desktop");
    if let Some(path) = application_dirs().iter().map(|d| d.join(&file)).find(|p| p.is_file()) {
        launch_desktop_file(&path.to_string_lossy());
    }
}

/// Open a file, folder or address with whatever handles it; applications are started.
pub fn open_in_editor(path: &Path) {
    let text = path.to_string_lossy();
    if system_target(&text).is_some() {
        return;
    }
    if path.extension().is_some_and(|e| e == "desktop") {
        launch_desktop_file(&text);
    } else {
        xdg_open(&text);
    }
}

/// Run a `cmd.<name>` shortcut: a file, a URI, or a program with arguments.
pub fn run_shortcut(target: &str) {
    let target = target.trim();
    if system_target(target).is_some() {
        return;
    }
    if Path::new(target).exists() || target.contains("://") || target.starts_with("mailto:") {
        // An executable file is run; everything else is opened.
        use std::os::unix::fs::PermissionsExt;
        let runnable = std::fs::metadata(target).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
        if !(runnable && start(&mut Command::new(target))) {
            open_in_editor(Path::new(target));
        }
        return;
    }
    let words = shell_words(target);
    if let Some((program, args)) = words.split_first() {
        start(Command::new(program).args(args));
    }
}

/// Seconds the local time is ahead of UTC right now (daylight saving included).
pub fn local_utc_offset() -> i64 {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            0
        } else {
            tm.tm_gmtoff as i64
        }
    }
}

/// Show a file in the file manager with it selected.
pub fn reveal_in_folder(path: &str) {
    let path = path.to_string();
    let _ = std::thread::Builder::new().name("reveal".into()).spawn(move || {
        if portal::show_in_file_manager(&path).is_err() {
            if let Some(dir) = Path::new(&path).parent() {
                xdg_open(&dir.to_string_lossy());
            }
        }
    });
}

/// The desktop's "Open with" chooser for a file.
pub fn open_with(path: &str) {
    let path = path.to_string();
    let _ = std::thread::Builder::new().name("open-with".into()).spawn(move || {
        if portal::open_with(&path).is_err() {
            xdg_open(&path);
        }
    });
}

/// Cancels a restart or shutdown that is still counting down.
static POWER_GENERATION: AtomicUsize = AtomicUsize::new(0);

/// Carry out a launcher system command, given as the Windows program and arguments it names (see
/// `launcher::SysCmd::program`).
pub fn run_hidden(exe: &str, args: &str) {
    let later = |action: &'static str| {
        let mine = POWER_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = std::thread::Builder::new().name("power-command".into()).spawn(move || {
            std::thread::sleep(Duration::from_secs(launcher::POWER_DELAY_SECS as u64));
            if POWER_GENERATION.load(Ordering::SeqCst) == mine {
                run("systemctl", &[action]);
            }
        });
    };
    match (exe, args) {
        ("rundll32.exe", a) if a.starts_with("user32.dll") => {
            run("loginctl", &["lock-session"]);
        }
        ("rundll32.exe", _) => {
            run("systemctl", &["suspend"]);
        }
        ("shutdown.exe", "/l") => {
            let session = std::env::var("XDG_SESSION_ID").unwrap_or_default();
            let desktop = linux::desktop_name();
            let done = if desktop.contains("kde") {
                first_of(&[("qdbus-qt6", &["org.kde.Shutdown", "/Shutdown", "logout"]), ("qdbus6", &["org.kde.Shutdown", "/Shutdown", "logout"])])
            } else if desktop.contains("gnome") {
                run("gnome-session-quit", &["--logout", "--no-prompt"])
            } else {
                false
            };
            if !done {
                run("loginctl", &["terminate-session", &session]);
            }
        }
        ("shutdown.exe", "/a") => {
            POWER_GENERATION.fetch_add(1, Ordering::SeqCst);
        }
        ("shutdown.exe", a) if a.starts_with("/r") => later("reboot"),
        ("shutdown.exe", a) if a.starts_with("/s") => later("poweroff"),
        _ => {}
    }
}

/// Open a web address in the default browser (only http / https, nothing else is ever launched).
pub fn open_url(url: &str) {
    if url.starts_with("https://") || url.starts_with("http://") {
        xdg_open(url);
    }
}

/// The clipboard's change counter: it moves whenever anything sets the clipboard.
pub fn clipboard_seq() -> u32 {
    crate::clip::sequence()
}

/// Type Ctrl+V into whatever window has the keyboard focus.
pub fn send_ctrl_v() {
    let _ = std::thread::Builder::new().name("ctrl-v".into()).spawn(|| {
        // The compositor first has to hand the keyboard back (see `restore_focus`).
        std::thread::sleep(Duration::from_millis(80));
        if !linux::wayland_session() {
            let _ = xtest_paste();
            return;
        }
        let desktop = linux::desktop_name();
        // wlroots compositors accept a virtual keyboard; KDE and GNOME want the portal's permission.
        if !(desktop.contains("kde") || desktop.contains("gnome")) && run("wtype", &["-M", "ctrl", "v", "-m", "ctrl"]) {
            return;
        }
        portal::paste();
    });
}

fn xtest_paste() -> Option<()> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
    use x11rb::protocol::xtest::ConnectionExt as _;
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots[screen].root;
    let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
    let map = conn.get_keyboard_mapping(min, max - min + 1).ok()?.reply().ok()?;
    let per = map.keysyms_per_keycode.max(1) as usize;
    let code = |sym: u32| map.keysyms.chunks(per).position(|k| k[0] == sym).map(|i| i as u8 + min);
    let (ctrl, v) = (code(0xffe3)?, code(0x76)?);
    for (kind, key) in [(KEY_PRESS_EVENT, ctrl), (KEY_PRESS_EVENT, v), (KEY_RELEASE_EVENT, v), (KEY_RELEASE_EVENT, ctrl)] {
        conn.xtest_fake_input(kind, key, 0, root, 0, 0, 0).ok()?;
    }
    conn.flush().ok()
}

/// The window that was active before the launcher opened gets the keyboard back by itself as soon
/// as ours lets go of it.
pub fn restore_focus(_prev: HANDLE) {
    let id = ISLAND.load(Ordering::Relaxed);
    backend::with(|b| {
        b.set_keyboard(id, false);
        b.flush();
    });
}

/// The windows the switcher offers. Empty where the compositor does not list them.
pub fn list_windows(_skip: HANDLE) -> Vec<launcher::WindowEntry> {
    desktop::windows()
        .into_iter()
        .filter(|w| !w.title.is_empty())
        .map(|w| launcher::WindowEntry { hwnd: w.id, title: w.title, app: w.app })
        .collect()
}

pub fn focus_window(hwnd: HANDLE) {
    restore_focus(0);
    desktop::activate(hwnd);
}

// ------------------------------------------------------------------- HTTPS

/// One HTTPS request. `headers` is a CRLF-separated block (or empty). Returns the status code and
/// the body (`None` on a transport failure or a body over `max_body`).
pub(crate) fn http_request(method: &str, host: &str, path: &str, headers: &str, body: &[u8], max_body: usize) -> Option<(u32, Vec<u8>)> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(4))
        .timeout(Duration::from_secs(12))
        .try_proxy_from_env(true)
        .build();
    let mut request = agent.request(method, &format!("https://{host}{path}")).set("User-Agent", "NotchIsland");
    for line in headers.split("\r\n") {
        if let Some((key, value)) = line.split_once(':') {
            request = request.set(key.trim(), value.trim());
        }
    }
    let result = if body.is_empty() { request.call() } else { request.send_bytes(body) };
    let response = match result {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(_) => return None,
    };
    let status = response.status() as u32;
    let mut out = Vec::new();
    response.into_reader().take(max_body as u64 + 1).read_to_end(&mut out).ok()?;
    (out.len() <= max_body).then_some((status, out))
}

// ------------------------------------------------------------------ autostart
fn autostart_file() -> Option<PathBuf> {
    Some(crate::config::path()?.parent()?.parent()?.join("autostart").join("notch-island.desktop"))
}

pub fn autostart_enabled() -> bool {
    autostart_file().is_some_and(|p| p.is_file())
}

pub fn set_autostart(on: bool) {
    let Some(file) = autostart_file() else { return };
    if !on {
        let _ = std::fs::remove_file(file);
        return;
    }
    // An AppImage runs from a temporary mount: start the image itself.
    let exe = std::env::var_os("APPIMAGE").map(PathBuf::from).or_else(|| std::env::current_exe().ok());
    let (Some(exe), Some(dir)) = (exe, file.parent()) else { return };
    let _ = std::fs::create_dir_all(dir);
    let quoted = exe.display().to_string().replace('\\', "\\\\").replace('"', "\\\"");
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=Notch Island\nComment=Dynamic island overlay\nExec=\"{quoted}\"\n\
         X-GNOME-Autostart-enabled=true\n"
    );
    let _ = std::fs::write(file, entry);
}

// --------------------------------------------------------------------- window

/// The island's window, for the calls that do not name one.
static ISLAND: AtomicIsize = AtomicIsize::new(0);

pub struct Win {
    pub hwnd: HANDLE,
    /// Physical pixels per logical pixel.
    pub scale: f32,
    /// User size factor on top of the display's scale (1.0 = 100 %).
    pub ui_scale: f32,
    /// Position of the window's top-left corner, physical pixels.
    pub origin: (i32, i32),
    pub size_px: (i32, i32),
    visible: bool,
    /// Window height in logical pixels: `WIN_H`, taller while the launcher is open.
    logical_h: f32,
    monitor: Monitor,
    on_top: bool,
    /// Stay above full-screen windows too.
    over_fullscreen: bool,
    /// The keyboard was asked for by the last `set_input`.
    typing: bool,
}

/// The connected monitors in the order the `display` setting counts them. Never empty.
pub fn monitors() -> Vec<Monitor> {
    let mut list = backend::with(|b| b.monitors()).unwrap_or_default();
    if list.is_empty() {
        list.push(Monitor { right: 1920, bottom: 1080, dpi: 96, primary: true, ..Monitor::default() });
    }
    display::sort(&mut list);
    list
}

fn placement(m: &Monitor, ui_scale: f32, logical_h: f32) -> (f32, (i32, i32), (i32, i32)) {
    let scale = m.dpi.max(96) as f32 / 96.0 * ui_scale;
    let (w, h) = ((WIN_W * scale).round() as i32, (logical_h * scale).round() as i32);
    (scale, (m.left + (m.right - m.left - w) / 2, m.top), (w, h))
}

/// Which monitors have a maximized window. "Behind" needs no detection here: the bottom layer is
/// under every window wherever they are, so every pill counts as one a window may cover.
pub fn scan_desk(pills: &[(isize, RECT)]) -> Desk {
    let mut desk = Desk::default();
    for w in desktop::windows() {
        if w.maximized && !w.minimized && !desk.maximized.contains(&w.monitor) {
            desk.maximized.push(w.monitor);
        }
    }
    desk.covered = pills.iter().map(|p| p.0).collect();
    desk.maximized.sort_unstable();
    desk.covered.sort_unstable();
    desk
}

/// The screen area of a pill `pill` (logical window coordinates) on monitor `m`.
pub fn pill_screen_rect(m: &Monitor, ui_scale: f32, pill: Rect) -> RECT {
    let (scale, (x, y), _) = placement(m, ui_scale, WIN_H);
    let px = |v: f32| (v * scale).round() as i32;
    RECT { left: x + px(pill.x), top: y + px(pill.y), right: x + px(pill.right()), bottom: y + px(pill.bottom()) }
}

/// Pointer input only reaches a window that is visible under the pointer, so there is nothing to
/// check.
pub fn desktop_at_cursor() -> bool {
    true
}

fn pixels(area: Rect, scale: f32) -> RECT {
    RECT {
        left: (area.x.max(0.0) * scale).floor() as i32,
        top: (area.y.max(0.0) * scale).floor() as i32,
        right: (area.right().max(0.0) * scale).ceil() as i32,
        bottom: (area.bottom().max(0.0) * scale).ceil() as i32,
    }
}

// ------------------------------------------------------------------- mirrors
/// A passive copy of the collapsed pill on a display the island is not on.
pub struct Mirror {
    id: HANDLE,
    pub monitor: Monitor,
    /// Physical pixels per logical pixel.
    pub scale: f32,
    pub size_px: (i32, i32),
}

impl Mirror {
    /// Hidden until `show`.
    pub fn create(monitor: Monitor, ui_scale: f32) -> Option<Mirror> {
        let (scale, origin, size_px) = placement(&monitor, ui_scale, WIN_H);
        let id = backend::with(|b| {
            let id = b.create(true);
            b.place(id, &monitor, origin, size_px);
            id
        })?;
        Some(Mirror { id, monitor, scale, size_px })
    }

    pub fn present(&mut self, rgba: &[u8]) {
        backend::with(|b| b.present(self.id, rgba));
    }

    pub fn show(&mut self) {
        backend::with(|b| b.set_visible(self.id, true));
    }

    pub fn hide(&mut self) {
        backend::with(|b| b.set_visible(self.id, false));
    }

    pub fn restack(&self) {
        backend::with(|b| b.restack(self.id));
    }

    pub fn set_on_top(&mut self, on: bool) {
        backend::with(|b| b.set_layer(self.id, if on { Layer::Top } else { Layer::Bottom }));
    }

    /// The pointer over the pill is how the island follows it to this display.
    pub fn set_input(&mut self, pill: Rect) {
        let rect = pixels(pill, self.scale);
        backend::with(|b| b.set_input_rect(self.id, Some(rect)));
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        backend::with(|b| b.destroy(self.id));
    }
}

impl Win {
    pub fn create() -> Option<Win> {
        if !backend::connect() {
            return None;
        }
        let id = backend::with(|b| b.create(true))?;
        ISLAND.store(id, Ordering::Relaxed);
        desktop::start();
        crate::devices::spawn_power(id);
        let list = monitors();
        let mut w = Win {
            hwnd: id,
            scale: 1.0,
            ui_scale: 1.0,
            origin: (0, 0),
            size_px: (0, 0),
            visible: true,
            logical_h: WIN_H,
            monitor: list[display::main_index(&list)],
            on_top: true,
            over_fullscreen: false,
            typing: false,
        };
        w.reposition();
        backend::with(|b| b.set_visible(id, true));
        Some(w)
    }

    /// Recompute scale, size and the top-centre position on the window's monitor.
    /// Returns true when the pixel size changed (the caller must resize its canvas).
    pub fn reposition(&mut self) -> bool {
        let changed = self.measure();
        self.apply_position();
        changed
    }

    pub fn set_monitor(&mut self, m: Monitor) -> bool {
        self.monitor = m;
        let changed = self.measure();
        self.apply_position();
        changed
    }

    fn measure(&mut self) -> bool {
        let (scale, origin, size_px) = placement(&self.monitor, self.ui_scale, self.logical_h);
        let changed = self.size_px != size_px;
        self.scale = scale;
        self.origin = origin;
        self.size_px = size_px;
        changed
    }

    fn apply_position(&self) {
        backend::with(|b| b.place(self.hwnd, &self.monitor, self.origin, self.size_px));
    }

    pub fn set_logical_height(&mut self, h: f32) -> bool {
        if (h - self.logical_h).abs() < 0.5 {
            return false;
        }
        self.logical_h = h;
        self.reposition()
    }

    /// Pointer position in logical pixels relative to the window's top-left corner.
    pub fn cursor_logical(&self) -> (f32, f32) {
        match backend::with(|b| b.pointer_on(self.hwnd)).flatten() {
            Some((x, y)) => (x as f32 / self.scale, y as f32 / self.scale),
            None => (backend::NOWHERE.0 as f32, backend::NOWHERE.1 as f32),
        }
    }

    /// Windows' whole-window switch has no counterpart: see `set_input`.
    pub fn set_click_through(&mut self, _on: bool) {}

    /// What takes the pointer (`None`: nothing), whether the keyboard is wanted and whether to stay
    /// above full-screen windows. Called on every update.
    pub fn set_input(&mut self, area: Option<Rect>, typing: bool, over_fullscreen: bool) {
        let rect = area.map(|a| pixels(a, self.scale));
        backend::with(|b| b.set_input_rect(self.hwnd, rect));
        // Only changes are passed on: a click elsewhere must not be answered by grabbing again.
        if typing != self.typing {
            self.typing = typing;
            backend::with(|b| b.set_keyboard(self.hwnd, typing));
        }
        if over_fullscreen != self.over_fullscreen {
            self.over_fullscreen = over_fullscreen;
            self.apply_layer();
        }
    }

    fn apply_layer(&self) {
        let layer = match (self.on_top, self.over_fullscreen) {
            (false, _) => Layer::Bottom,
            (true, true) => Layer::Overlay,
            (true, false) => Layer::Top,
        };
        backend::with(|b| b.set_layer(self.hwnd, layer));
    }

    pub fn set_visible(&mut self, on: bool) {
        if on != self.visible {
            self.visible = on;
            backend::with(|b| b.set_visible(self.hwnd, on));
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn restack(&self) {
        backend::with(|b| b.restack(self.hwnd));
    }

    pub fn set_on_top(&mut self, on: bool) {
        if on != self.on_top {
            self.on_top = on;
            self.apply_layer();
        }
    }

    pub fn is_on_top(&self) -> bool {
        self.on_top
    }

    pub fn watch_windows(&mut self, on: bool) {
        desktop::set_watching(on);
    }

    pub fn present(&mut self, rgba: &[u8]) {
        backend::with(|b| b.present(self.hwnd, rgba));
    }

    /// The main loop sleeps with a time limit, so there is no timer object.
    pub fn arm_timer(&self, _ms: u32) {}

    pub fn disarm_timer(&self) {}

    pub fn watch_lock_keys(&self, on: bool) {
        LOCK_WATCH.store(on, Ordering::Relaxed);
        if on {
            watch_locks();
        }
    }

    pub fn register_hotkey(&self, on: bool) {
        let hotkey = on.then_some((launcher::modk::CONTROL | launcher::modk::ALT, b'N' as u32));
        if backend::with(|b| b.grab_key(HOTKEY_ID, hotkey)).flatten().is_none() {
            portal::set_shortcut(HOTKEY_ID, hotkey);
        }
    }

    /// False when another program already owns the combination (X11; a Wayland compositor asks the
    /// user instead).
    pub fn register_launcher_hotkey(&self, hk: Option<Hotkey>) -> bool {
        let hotkey = hk.map(|h| (h.mods, h.vk));
        match backend::with(|b| b.grab_key(LAUNCHER_HOTKEY_ID, hotkey)).flatten() {
            Some(free) => free,
            None => {
                portal::set_shortcut(LAUNCHER_HOTKEY_ID, hotkey);
                true
            }
        }
    }

    pub fn is_foreground(&self) -> bool {
        backend::with(|b| b.has_keyboard(self.hwnd)).unwrap_or(false)
    }

    pub fn take_focus(&self) -> HANDLE {
        backend::with(|b| b.set_keyboard(self.hwnd, true));
        0
    }

    /// The clipboard worker watches for changes itself.
    pub fn listen_clipboard(&self) {}

    pub fn focus_for_typing(&self) {
        backend::with(|b| b.set_keyboard(self.hwnd, true));
    }

    /// Every interactive window accepts file drops from the start.
    pub fn register_drop_target(&self) {}

    pub fn destroy(&mut self) {
        desktop::stop();
        backend::with(|b| {
            b.destroy(self.hwnd);
            b.flush();
        });
        backend::shutdown();
    }
}

// ------------------------------------------------------------ launcher index

/// What the UI thread asks of the worker.
pub enum IndexReq {
    /// Rescan the installed applications.
    Scan,
    /// Files whose name contains every word of the text; the number identifies the request.
    Files(u64, String),
    /// Which of these recently used files still exist.
    Recent(Vec<String>),
}

/// Start the worker. Dropping the returned sender ends the thread.
pub fn spawn_index_worker(_hwnd: HANDLE, shared: Arc<Mutex<launcher::Shared>>) -> Sender<IndexReq> {
    let (tx, rx) = channel::<IndexReq>();
    let _ = std::thread::Builder::new().name("launcher-index".into()).stack_size(1024 * 1024).spawn(move || {
        let done = || linux::post(WM_APP_LAUNCH, 0, 0);
        while let Ok(first) = rx.recv() {
            let (mut scan, mut files, mut recent) = (false, None, None);
            for req in std::iter::once(first).chain(std::iter::from_fn(|| rx.try_recv().ok())) {
                match req {
                    IndexReq::Scan => scan = true,
                    IndexReq::Files(generation, q) => files = Some((generation, q)),
                    IndexReq::Recent(list) => recent = Some(list),
                }
            }
            if let Some(list) = recent {
                let (alive, gone): (Vec<String>, Vec<String>) = list.into_iter().partition(|p| Path::new(p).exists());
                linux::lock(&shared).recent = Some((alive, gone));
                done();
            }
            if scan {
                let apps = scan_applications();
                linux::lock(&shared).apps = Some(apps);
                done();
            }
            if let Some((generation, q)) = files {
                let post = |hits: Vec<String>| {
                    linux::lock(&shared).files = Some((generation, hits));
                    done();
                };
                if launcher::files_sql(&q, 1).is_none() {
                    post(Vec::new());
                    continue;
                }
                let home = std::env::var("HOME").ok();
                let roots = launcher::file_roots(home.as_deref(), None);
                let scanned = crate::walk::scan(&roots, &q, launcher::FILE_FETCH, Duration::from_millis(600));
                post(scanned.clone());
                let indexed = index_files(&q, home.as_deref().unwrap_or("/"));
                if !indexed.is_empty() {
                    post(launcher::merge_files(indexed, scanned, launcher::FILE_FETCH));
                }
            }
        }
    });
    tx
}

/// Ask KDE's file index, else the `locate` database, for files under `home`.
fn index_files(q: &str, home: &str) -> Vec<String> {
    let tokens = launcher::query_tokens(q);
    let output = |program: &str, args: Vec<String>| {
        let out = Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let baloo = ["baloosearch6", "baloosearch"].iter().find(|p| in_path(p).is_some());
    let text = match baloo {
        Some(p) => output(p, ["-l", "200", "--"].iter().map(|s| s.to_string()).chain(tokens.clone()).collect()),
        None => output("locate", ["-i", "-l", "500", "--"].iter().map(|s| s.to_string()).chain(tokens.clone()).collect()),
    };
    text.unwrap_or_default()
        .lines()
        .filter(|line| {
            line.strip_prefix(home).is_some_and(|rest| {
                rest.starts_with('/') && !rest.split('/').any(|part| !part.is_empty() && launcher::skip_dir(part))
            }) && launcher::name_matches(&launcher::file_name(line).to_lowercase(), &tokens)
        })
        .take(launcher::FILE_FETCH)
        .map(str::to_string)
        .collect()
}

/// The parts of a `.desktop` file the launcher needs.
struct DesktopEntry {
    name: String,
    exec: String,
    shown: bool,
}

impl DesktopEntry {
    fn parse(text: &str) -> Option<DesktopEntry> {
        let desktop = linux::desktop_name();
        let listed = |v: &str| v.split(';').any(|d| !d.is_empty() && desktop.split(':').any(|c| c.eq_ignore_ascii_case(d)));
        let (mut inside, mut app, mut shown) = (false, false, true);
        let (mut name, mut exec) = (String::new(), String::new());
        for line in text.lines() {
            if line.starts_with('[') {
                inside = line.trim() == "[Desktop Entry]";
                continue;
            }
            let Some((key, value)) = line.split_once('=').filter(|_| inside) else { continue };
            let value = value.trim();
            match key.trim() {
                "Type" => app = value == "Application",
                "Name" => name = value.to_string(),
                "Exec" => exec = value.to_string(),
                "NoDisplay" | "Hidden" if value == "true" => shown = false,
                "OnlyShowIn" if !listed(value) => shown = false,
                "NotShowIn" if listed(value) => shown = false,
                _ => {}
            }
        }
        (app && !name.is_empty()).then_some(DesktopEntry { name, exec, shown })
    }
}

/// `applications` folders, the user's first.
fn application_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
    let system = std::env::var("XDG_DATA_DIRS").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let mut dirs = vec![data_home.join("applications"), data_home.join("flatpak/exports/share/applications")];
    dirs.extend(system.split(':').map(|d| Path::new(d).join("applications")));
    dirs.push("/var/lib/flatpak/exports/share/applications".into());
    dirs.push("/var/lib/snapd/desktop/applications".into());
    dirs
}

fn scan_applications() -> Vec<launcher::AppEntry> {
    let mut seen = std::collections::HashSet::new();
    let mut apps = Vec::new();
    for dir in application_dirs() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            // A user's copy of a file (also a hiding one) replaces the system's.
            if path.extension().is_none_or(|e| e != "desktop") || !seen.insert(entry.file_name()) {
                continue;
            }
            let Some(d) = std::fs::read_to_string(&path).ok().and_then(|t| DesktopEntry::parse(&t)) else { continue };
            if d.shown {
                apps.push(launcher::AppEntry { name: d.name, path: path.to_string_lossy().into_owned() });
            }
        }
    }
    apps.sort_by_key(|a| a.name.to_lowercase());
    apps.dedup_by(|b, a| a.name.eq_ignore_ascii_case(&b.name));
    apps
}

// ------------------------------------------------------------------ tray

type MenuEntries = Vec<(usize, String, bool)>;

struct TrayIcon {
    items: MenuEntries,
}

/// The tray icon: the pill with the blue dot, as ARGB.
fn icon() -> ksni::Icon {
    use crate::gfx::{circle, rgba, rrect};
    use tiny_skia::{FillRule, Paint, Pixmap, Stroke, Transform};
    let mut data = Vec::new();
    if let Some(mut pm) = Pixmap::new(32, 32) {
        let mut paint = Paint { anti_alias: true, ..Paint::default() };
        if let Some(p) = rrect(Rect::new(2.5, 9.5, 27.0, 13.0), 6.5) {
            paint.set_color(rgba((0, 0, 0), 1.0));
            pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
            paint.set_color(rgba((255, 255, 255), 1.0));
            pm.stroke_path(&p, &paint, &Stroke { width: 1.5, ..Stroke::default() }, Transform::identity(), None);
        }
        if let Some(p) = circle(22.5, 16.0, 2.4) {
            paint.set_color(rgba((122, 168, 255), 1.0));
            pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
        }
        for px in pm.pixels() {
            let c = px.demultiply();
            data.extend_from_slice(&[c.alpha(), c.red(), c.green(), c.blue()]);
        }
    }
    ksni::Icon { width: 32, height: 32, data }
}

impl ksni::Tray for TrayIcon {
    fn id(&self) -> String {
        "notch-island".into()
    }

    fn title(&self) -> String {
        "Notch Island".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![icon()]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        linux::post(WM_APP_TRAY, 0, WM_LBUTTONUP as isize);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};
        self.items
            .iter()
            .map(|(id, label, checked)| {
                let id = *id;
                let choose = move || linux::post(WM_APP_TRAY, id, WM_RBUTTONUP as isize);
                if id == 0 {
                    MenuItem::Separator
                } else if *checked || id <= 2 {
                    CheckmarkItem {
                        label: label.clone(),
                        checked: *checked,
                        activate: Box::new(move |_: &mut Self| choose()),
                        ..Default::default()
                    }
                    .into()
                } else {
                    StandardItem { label: label.clone(), activate: Box::new(move |_: &mut Self| choose()), ..Default::default() }.into()
                }
            })
            .collect()
    }
}

thread_local! {
    static TRAY: RefCell<Option<(ksni::blocking::Handle<TrayIcon>, MenuEntries)>> = const { RefCell::new(None) };
}

pub struct Tray;

impl Tray {
    /// A StatusNotifierItem. Desktops without one (plain GNOME) simply show no icon: the hotkeys
    /// and `notch-island --settings` still work.
    pub fn add(_hwnd: HANDLE) -> Tray {
        use ksni::blocking::TrayMethods;
        match (TrayIcon { items: Vec::new() }).assume_sni_available(true).spawn() {
            Ok(handle) => TRAY.with(|t| *t.borrow_mut() = Some((handle, Vec::new()))),
            Err(e) => eprintln!("notch-island: no tray icon: {e}"),
        }
        Tray
    }

    pub fn re_add(&self) {}

    pub fn remove(&self) {
        if let Some((handle, _)) = TRAY.with(|t| t.borrow_mut().take()) {
            handle.shutdown().wait();
        }
    }
}

/// The desktop shows the menu itself, so it is given the entries in advance: `App` calls this to
/// keep them current, and again after a choice, which is then returned (else 0).
pub fn popup_menu(_hwnd: HANDLE, items: &[(usize, &str, bool)]) -> usize {
    let entries: MenuEntries = items.iter().map(|(id, label, on)| (*id, label.to_string(), *on)).collect();
    TRAY.with(|t| {
        if let Some((handle, shown)) = t.borrow_mut().as_mut() {
            if *shown != entries {
                *shown = entries.clone();
                handle.update(|tray| tray.items = entries);
            }
        }
    });
    CHOSEN.with(|c| c.take())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines_keep_quoted_parts() {
        assert_eq!(shell_words(r#"code --new-window "/home/me/My Files" a\ b ''"#), ["code", "--new-window", "/home/me/My Files", "a b", ""]);
    }

    #[test]
    fn desktop_entries() {
        let d = DesktopEntry::parse("[Desktop Entry]\nType=Application\nName=Files\nExec=nautilus %U\n[Desktop Action x]\nName=Other\n");
        let d = d.expect("an application");
        assert_eq!((d.name.as_str(), d.exec.as_str(), d.shown), ("Files", "nautilus %U", true));
        assert!(!DesktopEntry::parse("[Desktop Entry]\nType=Application\nName=x\nNoDisplay=true\n").unwrap().shown);
        assert!(DesktopEntry::parse("[Desktop Entry]\nType=Link\nName=x\n").is_none());
    }
}
