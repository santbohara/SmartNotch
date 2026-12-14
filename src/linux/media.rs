//! Now-playing data and transport control through MPRIS, the D-Bus interface Linux players and
//! browsers offer to media keys and desktop widgets. Sleeps until a player signals a change.

use super::{stale_cover, Art, Cmd, MediaInfo, Msg, Shared};
use crate::ffi::{PostMessageW, HANDLE};
use crate::util::{accent_from_avg, avg_color_premul, fnv1a, friendly_app, premultiply_rgba};
use crate::win::WM_APP_MEDIA;
use std::collections::HashMap;
use std::io::Read;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::MatchRule;

/// Edge length of the album-art texture kept in RAM (64 KB).
const ART_SIDE: u32 = 128;
/// Cover retries for a new track (one every `ART_RETRY`), before giving up.
const ART_TRIES: u32 = 6;
const ART_RETRY: Duration = Duration::from_millis(400);
/// Covers bigger than this are not loaded.
const ART_BYTES: u64 = 16 * 1024 * 1024;

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";

type Props = HashMap<String, OwnedValue>;

pub fn spawn(hwnd: HANDLE, want_art: bool) -> (Sender<Msg>, Arc<Mutex<Shared>>) {
    let (tx, rx) = channel();
    let shared = Arc::new(Mutex::new(Shared::default()));
    let (tx2, sh2) = (tx.clone(), shared.clone());
    let _ = std::thread::Builder::new()
        .name("media".into())
        .stack_size(1 << 20)
        .spawn(move || run(hwnd, tx2, rx, sh2, want_art));
    (tx, shared)
}

/// Send `Msg::Refresh` for every signal the rule matches.
fn watch(conn: &Connection, rule: Option<MatchRule<'static>>, tx: Sender<Msg>) {
    let Some(rule) = rule else { return };
    let Ok(signals) = MessageIterator::for_match_rule(rule, conn, Some(64)) else { return };
    let _ = std::thread::Builder::new().name("media-events".into()).stack_size(256 * 1024).spawn(move || {
        for _ in signals {
            if tx.send(Msg::Refresh).is_err() {
                break;
            }
        }
    });
}

fn run(hwnd: HANDLE, tx: Sender<Msg>, rx: Receiver<Msg>, shared: Arc<Mutex<Shared>>, want_art: bool) {
    let Ok(conn) = Connection::session() else { return };
    let signal = || MatchRule::builder().msg_type(zbus::message::Type::Signal);
    // Anything a player reports about itself, a jump within a track, and players coming and going.
    watch(&conn, signal().path(PATH).ok().map(|b| b.build()), tx.clone());
    let owners = signal()
        .sender("org.freedesktop.DBus")
        .and_then(|b| b.member("NameOwnerChanged"))
        .and_then(|b| b.arg0ns("org.mpris.MediaPlayer2"))
        .map(|b| b.build());
    watch(&conn, owners.ok(), tx);

    let mut w = Worker {
        conn,
        hwnd,
        shared,
        want_art,
        player: None,
        identity: String::new(),
        track: None,
        last_key: String::new(),
        track_id: 0,
        have_art: false,
        art_tries: 0,
        prev_art: None,
        cur_art: None,
        last_art_try: None,
        playing: false,
    };
    w.refresh();
    loop {
        // Signals wake us instantly; the timeout only re-syncs the position of a playing track.
        let wait = if w.art_pending() {
            ART_RETRY
        } else if w.playing {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(60)
        };
        match rx.recv_timeout(wait) {
            Ok(Msg::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Msg::Cmd(c)) => {
                w.command(c);
                std::thread::sleep(Duration::from_millis(120)); // let the player apply it
            }
            Ok(Msg::SetArt(v)) => w.set_art(v),
            Ok(Msg::Refresh) => std::thread::sleep(Duration::from_millis(40)), // coalesce bursts
            Err(RecvTimeoutError::Timeout) => {}
        }
        let mut quit = false;
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Cmd(c) => w.command(c),
                Msg::SetArt(v) => w.set_art(v),
                Msg::Quit => quit = true,
                Msg::Refresh => {}
            }
        }
        if quit {
            break;
        }
        w.refresh();
    }
}

struct Worker {
    conn: Connection,
    hwnd: HANDLE,
    shared: Arc<Mutex<Shared>>,
    want_art: bool,
    /// Bus name of the player being shown.
    player: Option<String>,
    identity: String,
    /// The current track's object path, needed to seek.
    track: Option<String>,
    last_key: String,
    track_id: u64,
    have_art: bool,
    art_tries: u32,
    prev_art: Option<(u64, String)>,
    cur_art: Option<(u64, String)>,
    last_art_try: Option<Instant>,
    playing: bool,
}

fn get_all(conn: &Connection, name: &str, interface: &str) -> Option<Props> {
    conn.call_method(Some(name), PATH, Some("org.freedesktop.DBus.Properties"), "GetAll", &(interface,))
        .ok()?
        .body()
        .deserialize()
        .ok()
}

fn value<'a>(props: &'a Props, key: &str) -> Option<&'a Value<'a>> {
    props.get(key).map(|v| &**v)
}

/// A value, looking through variant wrappers.
fn plain<'a, 'v>(mut v: &'a Value<'v>) -> &'a Value<'v> {
    while let Value::Value(inner) = v {
        v = inner;
    }
    v
}

fn text(v: Option<&Value>) -> String {
    match v.map(plain) {
        Some(Value::Str(s)) => s.to_string(),
        Some(Value::ObjectPath(p)) => p.to_string(),
        // `xesam:artist` is a list.
        Some(Value::Array(a)) => a.iter().map(|x| text(Some(x))).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", "),
        _ => String::new(),
    }
}

fn number(v: Option<&Value>) -> i64 {
    match v.map(plain) {
        Some(Value::I64(n)) => *n,
        Some(Value::U64(n)) => (*n).min(i64::MAX as u64) as i64,
        Some(Value::I32(n)) => *n as i64,
        Some(Value::U32(n)) => *n as i64,
        Some(Value::F64(n)) => *n as i64,
        _ => 0,
    }
}

fn flag(v: Option<&Value>) -> bool {
    matches!(v.map(plain), Some(Value::Bool(true)))
}

fn metadata(props: &Props) -> HashMap<String, OwnedValue> {
    props.get("Metadata").and_then(|v| v.try_clone().ok()).and_then(|v| HashMap::try_from(v).ok()).unwrap_or_default()
}

impl Worker {
    fn art_pending(&self) -> bool {
        self.want_art && !self.have_art && !self.last_key.is_empty() && self.art_tries < ART_TRIES
    }

    fn set_art(&mut self, on: bool) {
        self.want_art = on;
        if on {
            self.have_art = false;
            self.art_tries = 0;
            self.last_art_try = None;
        }
    }

    fn command(&mut self, c: Cmd) {
        let Some(name) = self.player.as_deref() else { return };
        let call = |method: &str| {
            let _ = self.conn.call_method(Some(name), PATH, Some(PLAYER), method, &());
        };
        match c {
            Cmd::TogglePlay => call("PlayPause"),
            Cmd::Next => call("Next"),
            Cmd::Prev => call("Previous"),
            Cmd::Seek(ms) => {
                let track = self.track.as_deref().and_then(|t| ObjectPath::try_from(t).ok());
                if let Some(track) = track {
                    let body = (track, ms.max(0) * 1000);
                    let _ = self.conn.call_method(Some(name), PATH, Some(PLAYER), "SetPosition", &body);
                }
            }
        }
    }

    /// The player to show: one that is playing, else the one shown before, else one that is paused
    /// on a track.
    fn choose(&self) -> Option<(String, Props)> {
        let names: Vec<String> = self
            .conn
            .call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "ListNames", &())
            .ok()?
            .body()
            .deserialize()
            .ok()?;
        let mut best: Option<(u8, String, Props)> = None;
        // `playerctld` only repeats another player.
        for name in names.into_iter().filter(|n| n.starts_with(PREFIX) && !n.ends_with(".playerctld")) {
            let Some(props) = get_all(&self.conn, &name, PLAYER) else { continue };
            let status = text(value(&props, "PlaybackStatus"));
            let current = self.player.as_deref() == Some(name.as_str());
            let titled = !text(metadata(&props).get("xesam:title").map(|v| &**v)).is_empty();
            let rank = match (status.as_str(), current) {
                ("Playing", true) => 5,
                ("Playing", false) => 4,
                (_, true) if titled => 3,
                ("Paused", _) if titled => 2,
                _ => continue,
            };
            if best.as_ref().is_none_or(|b| rank > b.0) {
                best = Some((rank, name, props));
            }
        }
        best.map(|(_, name, props)| (name, props))
    }

    fn refresh(&mut self) {
        let chosen = self.choose();
        let name = chosen.as_ref().map(|c| c.0.clone());
        if name != self.player {
            self.identity = name.as_deref().map(|n| self.identity_of(n)).unwrap_or_default();
            self.player = name;
            self.last_key.clear();
            self.have_art = false;
            self.art_tries = 0;
        }
        let mut info = MediaInfo::default();
        let mut art_update: Option<Option<Art>> = None;
        match &chosen {
            Some((_, props)) => self.read(props, &mut info, &mut art_update),
            None => {
                self.track = None;
                self.have_art = false;
                if self.want_art && self.cur_art.take().is_some() {
                    art_update = Some(None);
                }
            }
        }
        info.track_id = self.track_id;
        self.playing = info.playing;
        {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            g.info = info;
            if art_update.is_some() {
                g.art_update = art_update;
            }
        }
        unsafe { PostMessageW(self.hwnd, WM_APP_MEDIA, 0, 0) };
    }

    fn identity_of(&self, name: &str) -> String {
        let props = get_all(&self.conn, name, "org.mpris.MediaPlayer2").unwrap_or_default();
        let identity = text(value(&props, "Identity"));
        if identity.is_empty() {
            let short = name.trim_start_matches(PREFIX);
            friendly_app(short.split('.').next().unwrap_or(short))
        } else {
            identity
        }
    }

    fn read(&mut self, props: &Props, info: &mut MediaInfo, art_update: &mut Option<Option<Art>>) {
        let meta = metadata(props);
        let field = |key: &str| meta.get(key).map(|v| &**v);
        info.has_session = true;
        info.app = self.identity.clone();
        info.playing = text(value(props, "PlaybackStatus")) == "Playing";
        info.can_prev = flag(value(props, "CanGoPrevious"));
        info.can_next = flag(value(props, "CanGoNext"));
        info.can_toggle = flag(value(props, "CanPause")) || flag(value(props, "CanPlay"));
        info.can_seek = flag(value(props, "CanSeek"));
        info.title = text(field("xesam:title"));
        info.artist = text(field("xesam:artist"));
        info.album = text(field("xesam:album"));
        info.dur_ms = number(field("mpris:length")).max(0) / 1000;
        info.pos_ms = number(value(props, "Position")).max(0) / 1000;
        if info.dur_ms > 0 {
            info.pos_ms = info.pos_ms.min(info.dur_ms);
        }
        self.track = Some(text(field("mpris:trackid"))).filter(|t| !t.is_empty());
        if info.dur_ms <= 0 || self.track.is_none() {
            info.can_seek = false;
        }

        let key = format!("{}\u{1}{}\u{1}{}\u{1}{}", info.app, info.title, info.artist, info.album);
        if key != self.last_key {
            self.last_key = key;
            self.track_id += 1;
            self.have_art = false;
            self.art_tries = 0;
            self.last_art_try = None;
            if self.cur_art.is_some() {
                self.prev_art = self.cur_art.take();
            }
            if self.want_art {
                *art_update = Some(None); // never show the previous track's cover
            }
        }
        // Players often publish the cover a moment after the text: retry for a few seconds.
        let due = self.last_art_try.is_none_or(|t| t.elapsed() >= ART_RETRY);
        if self.want_art && !self.have_art && self.art_tries < ART_TRIES && due {
            self.art_tries += 1;
            self.last_art_try = Some(Instant::now());
            if let Some(a) = load_art(&text(field("mpris:artUrl"))) {
                let h = fnv1a(&a.rgba);
                if !stale_cover(self.prev_art.as_ref(), h, &info.album, self.art_tries >= ART_TRIES) {
                    self.cur_art = Some((h, info.album.clone()));
                    *art_update = Some(Some(a));
                    self.have_art = true;
                }
            }
        }
    }
}

/// Load the cover a player points at (a local file or a web address), centre-crop it to a square
/// and shrink it to the art texture size.
fn load_art(url: &str) -> Option<Art> {
    let mut bytes = Vec::new();
    if let Some(path) = crate::linux::backend::uri_list_paths(url).first() {
        std::fs::File::open(path).ok()?.take(ART_BYTES).read_to_end(&mut bytes).ok()?;
    } else if url.starts_with("https://") || url.starts_with("http://") {
        let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).try_proxy_from_env(true).build();
        agent.get(url).call().ok()?.into_reader().take(ART_BYTES).read_to_end(&mut bytes).ok()?;
    } else {
        return None;
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let picture = reader.decode().ok()?;
    let mut rgba = picture.resize_to_fill(ART_SIDE, ART_SIDE, image::imageops::FilterType::Triangle).to_rgba8().into_raw();
    premultiply_rgba(&mut rgba);
    let (r, g, b) = avg_color_premul(&rgba);
    Some(Art { rgba, side: ART_SIDE, accent: accent_from_avg(r, g, b) })
}
