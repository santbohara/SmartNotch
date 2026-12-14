//! What a Wayland application may only do by asking the desktop: global shortcuts, typing into
//! another window (for "paste") and the "Open with" chooser, through `xdg-desktop-portal`.

use crate::ffi::WM_HOTKEY;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Mutex;
use std::time::Duration;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

const DEST: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const APP_ID: &str = "org.notchisland.NotchIsland";

type Options<'a> = HashMap<&'a str, Value<'a>>;
type Results = HashMap<String, OwnedValue>;

/// A token unique within this process.
fn token() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    format!("notch{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// A connection on which the portal knows who is asking.
fn connect() -> zbus::Result<Connection> {
    let conn = Connection::session()?;
    let options = Options::new();
    // Older portals have no registry; they go by the process instead.
    let _ = conn.call_method(Some(DEST), PATH, Some("org.freedesktop.host.portal.Registry"), "Register", &(APP_ID, options));
    Ok(conn)
}

/// Call a portal method that answers through a `Request` object, and wait for the answer (which
/// may wait for the user). `body` gets the request's token for its options.
fn request<B>(conn: &Connection, interface: &str, method: &str, body: impl FnOnce(&str) -> B) -> zbus::Result<Results>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let token = token();
    let sender = conn.unique_name().map_or_else(String::new, |n| n.trim_start_matches(':').replace('.', "_"));
    let path = format!("{PATH}/request/{sender}/{token}");
    let object = Proxy::new(conn, DEST, path, "org.freedesktop.portal.Request")?;
    let mut responses = object.receive_signal("Response")?;
    conn.call_method(Some(DEST), PATH, Some(interface), method, &body(&token))?;
    let message = responses.next().ok_or_else(|| zbus::Error::Failure("the portal went away".into()))?;
    let (code, results): (u32, Results) = message.body().deserialize()?;
    if code == 0 {
        Ok(results)
    } else {
        Err(zbus::Error::Failure(format!("{method} was declined")))
    }
}

fn text(results: &Results, key: &str) -> Option<String> {
    let value = results.get(key)?;
    match &**value {
        Value::Str(s) => Some(s.to_string()),
        Value::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

fn create_session(conn: &Connection, interface: &str) -> zbus::Result<String> {
    let results = request(conn, interface, "CreateSession", |handle| {
        let options: HashMap<&str, Value> =
            HashMap::from([("handle_token", Value::from(handle.to_string())), ("session_handle_token", Value::from(token()))]);
        (options,)
    })?;
    text(&results, "session_handle").ok_or_else(|| zbus::Error::Failure("no session".into()))
}

// ---------------------------------------------------------- global shortcuts

/// `(mods, vk)` of the two shortcuts, by hot-key id.
type Wanted = [Option<(u32, u32)>; 2];
const IDS: [(&str, &str); 2] = [("toggle", "Show or hide the island"), ("launcher", "Open the launcher")];

/// The key part of a shortcut as the portal writes it (an XKB keysym name).
fn key_name(vk: u32) -> Option<String> {
    let name = match vk {
        0x41..=0x5A => return Some(((vk as u8 + 32) as char).to_string()),
        0x30..=0x39 => return Some((vk as u8 as char).to_string()),
        0x70..=0x87 => return Some(format!("F{}", vk - 0x6F)),
        0x20 => "space",
        0x0D => "Return",
        0x09 => "Tab",
        0x08 => "BackSpace",
        0x1B => "Escape",
        0x25 => "Left",
        0x26 => "Up",
        0x27 => "Right",
        0x28 => "Down",
        0x24 => "Home",
        0x23 => "End",
        0x21 => "Prior",
        0x22 => "Next",
        0x2D => "Insert",
        0x2E => "Delete",
        0x13 => "Pause",
        0xC0 => "grave",
        0xBD => "minus",
        0xBB => "equal",
        0xBC => "comma",
        0xBE => "period",
        0xBF => "slash",
        0xDC => "backslash",
        0xBA => "semicolon",
        0xDE => "apostrophe",
        0xDB => "bracketleft",
        0xDD => "bracketright",
        _ => return None,
    };
    Some(name.to_string())
}

fn trigger((mods, vk): (u32, u32)) -> Option<String> {
    use crate::launcher::modk;
    let mut s = String::new();
    for (bit, name) in [(modk::CONTROL, "CTRL"), (modk::ALT, "ALT"), (modk::SHIFT, "SHIFT"), (modk::WIN, "LOGO")] {
        if mods & bit != 0 {
            s.push_str(name);
            s.push('+');
        }
    }
    s.push_str(&key_name(vk)?);
    Some(s)
}

fn bind(conn: &Connection, wanted: Wanted) -> zbus::Result<String> {
    const GLOBAL: &str = "org.freedesktop.portal.GlobalShortcuts";
    let session = create_session(conn, GLOBAL)?;
    let shortcuts: Vec<(&str, HashMap<&str, Value>)> = IDS
        .iter()
        .zip(wanted)
        .filter_map(|((id, description), key)| {
            let trigger = trigger(key?)?;
            Some((*id, HashMap::from([("description", Value::from(*description)), ("preferred_trigger", Value::from(trigger))])))
        })
        .collect();
    let path = ObjectPath::try_from(session.as_str())?;
    request(conn, GLOBAL, "BindShortcuts", |handle| {
        let options: HashMap<&str, Value> = HashMap::from([("handle_token", Value::from(handle.to_string()))]);
        (path.clone(), &shortcuts, "", options)
    })?;
    Ok(session)
}

fn listen(conn: Connection) {
    let _ = std::thread::Builder::new().name("shortcut-events".into()).stack_size(256 * 1024).spawn(move || {
        let Ok(proxy) = Proxy::new(&conn, DEST, PATH, "org.freedesktop.portal.GlobalShortcuts") else { return };
        let Ok(signals) = proxy.receive_signal("Activated") else { return };
        for message in signals {
            let Ok((_, id, _, _)) = message.body().deserialize::<(ObjectPath, String, u64, Results)>() else { continue };
            let hotkey = match IDS.iter().position(|i| i.0 == id) {
                Some(0) => crate::win::HOTKEY_ID,
                Some(1) => crate::win::LAUNCHER_HOTKEY_ID,
                _ => continue,
            };
            super::post(WM_HOTKEY, hotkey as usize, 0);
        }
    });
}

fn shortcut_worker() -> Option<Sender<(usize, Option<(u32, u32)>)>> {
    let (tx, rx) = channel::<(usize, Option<(u32, u32)>)>();
    std::thread::Builder::new()
        .name("shortcuts".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            let Ok(conn) = connect() else { return };
            let mut wanted: Wanted = [None, None];
            let mut bound: Option<(Wanted, String)> = None;
            let mut listening = false;
            while let Ok((slot, key)) = rx.recv() {
                wanted[slot] = key;
                // Both shortcuts are registered at start-up: ask once for the two.
                while let Ok((slot, key)) = rx.recv_timeout(Duration::from_millis(300)) {
                    wanted[slot] = key;
                }
                if bound.as_ref().is_some_and(|b| b.0 == wanted) || (bound.is_none() && wanted == [None, None]) {
                    continue;
                }
                if let Some((_, session)) = bound.take() {
                    let _ = conn.call_method(Some(DEST), session.as_str(), Some("org.freedesktop.portal.Session"), "Close", &());
                }
                if wanted == [None, None] {
                    continue;
                }
                if !listening {
                    listen(conn.clone());
                    listening = true;
                }
                match bind(&conn, wanted) {
                    Ok(session) => bound = Some((wanted, session)),
                    Err(e) => eprintln!(
                        "notch-island: no global shortcuts ({e}); bind `notch-island --toggle` and \
                         `notch-island --launcher` in your desktop's keyboard settings"
                    ),
                }
            }
        })
        .ok()?;
    Some(tx)
}

/// Register, change or (`None`) release the shortcut with hot-key id `id`.
pub fn set_shortcut(id: i32, key: Option<(u32, u32)>) {
    static WORKER: Mutex<Option<Sender<(usize, Option<(u32, u32)>)>>> = Mutex::new(None);
    let slot = usize::from(id == crate::win::LAUNCHER_HOTKEY_ID);
    let mut worker = super::lock(&WORKER);
    if worker.is_none() {
        *worker = shortcut_worker();
    }
    if let Some(tx) = worker.as_ref() {
        let _ = tx.send((slot, key));
    }
}

// -------------------------------------------------------------------- paste

const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";

fn token_file() -> Option<std::path::PathBuf> {
    Some(crate::config::path()?.parent()?.join("portal-token"))
}

/// A session allowed to press keys. The first time the desktop asks the user; the permission is
/// kept in a token for the next runs.
fn keyboard_session(conn: &Connection) -> zbus::Result<String> {
    let session = create_session(conn, REMOTE)?;
    let path = ObjectPath::try_from(session.as_str())?;
    let saved = token_file().and_then(|f| std::fs::read_to_string(f).ok()).map(|s| s.trim().to_string()).unwrap_or_default();
    request(conn, REMOTE, "SelectDevices", |handle| {
        let mut options: HashMap<&str, Value> = HashMap::from([
            ("handle_token", Value::from(handle.to_string())),
            ("types", Value::from(1u32)),        // keyboard
            ("persist_mode", Value::from(2u32)), // until revoked
        ]);
        if !saved.is_empty() {
            options.insert("restore_token", Value::from(saved.clone()));
        }
        (path.clone(), options)
    })?;
    let results = request(conn, REMOTE, "Start", |handle| {
        let options: HashMap<&str, Value> = HashMap::from([("handle_token", Value::from(handle.to_string()))]);
        (path.clone(), "", options)
    })?;
    if let (Some(value), Some(file)) = (text(&results, "restore_token"), token_file()) {
        let _ = std::fs::write(file, value);
    }
    Ok(session)
}

fn press_ctrl_v(conn: &Connection, session: &str) -> zbus::Result<()> {
    let path = ObjectPath::try_from(session)?;
    for (keysym, down) in [(0xffe3i32, 1u32), (0x76, 1), (0x76, 0), (0xffe3, 0)] {
        conn.call_method(Some(DEST), PATH, Some(REMOTE), "NotifyKeyboardKeysym", &(&path, Options::new(), keysym, down))?;
    }
    Ok(())
}

/// Type Ctrl+V through the portal.
pub fn paste() {
    static WORKER: Mutex<Option<Sender<()>>> = Mutex::new(None);
    let mut worker = super::lock(&WORKER);
    if worker.is_none() {
        let (tx, rx) = channel::<()>();
        let spawned = std::thread::Builder::new().name("paste".into()).stack_size(512 * 1024).spawn(move || {
            let Ok(conn) = connect() else { return };
            let mut session: Option<String> = None;
            while rx.recv().is_ok() {
                if session.as_deref().is_some_and(|s| press_ctrl_v(&conn, s).is_ok()) {
                    continue;
                }
                session = match keyboard_session(&conn) {
                    Ok(s) => {
                        std::thread::sleep(Duration::from_millis(200)); // the dialog gives the keyboard back
                        let _ = press_ctrl_v(&conn, &s);
                        Some(s)
                    }
                    Err(e) => {
                        eprintln!("notch-island: cannot paste for you ({e}); the text is on the clipboard");
                        None
                    }
                };
            }
        });
        if spawned.is_ok() {
            *worker = Some(tx);
        }
    }
    if let Some(tx) = worker.as_ref() {
        let _ = tx.send(());
    }
}

// -------------------------------------------------------------------- files

pub fn open_with(path: &str) -> zbus::Result<()> {
    let file = std::fs::File::open(path).map_err(|e| zbus::Error::Failure(e.to_string()))?;
    let conn = connect()?;
    let options: HashMap<&str, Value> = HashMap::from([("ask", Value::from(true))]);
    let fd = zbus::zvariant::Fd::from(&file);
    conn.call_method(Some(DEST), PATH, Some("org.freedesktop.portal.OpenURI"), "OpenFile", &("", fd, options))?;
    Ok(())
}

pub fn show_in_file_manager(path: &str) -> zbus::Result<()> {
    let conn = Connection::session()?;
    let uris = [super::backend::file_uri(path)];
    conn.call_method(
        Some("org.freedesktop.FileManager1"),
        "/org/freedesktop/FileManager1",
        Some("org.freedesktop.FileManager1"),
        "ShowItems",
        &(&uris[..], ""),
    )?;
    Ok(())
}
