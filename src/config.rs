//! Tiny `key = value` config file: `%APPDATA%\NotchIsland\config.ini`.
//! Missing file or unknown keys are fine; every value is clamped to a sane range.

use crate::display::{Choice, Visibility};
use crate::agenda::WeekStart;
use crate::launcher::{parse_shortcut, Hotkey, Shortcut, MAX_USER_SHORTCUTS};
use crate::layout::{Style, Tab};
use crate::weather::Units;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpandOn {
    Hover,
    Click,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullscreenMode {
    /// Hide the island entirely (previous, still-default behaviour).
    Hide,
    /// Shrink to a small always-click-through bar showing live CPU/GPU/RAM.
    GameBar,
}

/// Game-bar readouts, stored as a bit set in `Config::game_items`.
pub mod gb {
    pub const FPS: u16 = 1 << 0;
    pub const LOW1: u16 = 1 << 1;
    pub const LOW01: u16 = 1 << 2;
    pub const FRAMETIME: u16 = 1 << 3;
    pub const CPU: u16 = 1 << 4;
    pub const GPU: u16 = 1 << 5;
    pub const RAM: u16 = 1 << 6;
    pub const PING: u16 = 1 << 7;
    pub const NET: u16 = 1 << 8;
    /// Readouts that need the present-event (ETW) frame tracker.
    pub const FRAMES: u16 = FPS | LOW1 | LOW01 | FRAMETIME;
    pub const DEFAULT: u16 = FPS | LOW1 | CPU | GPU | RAM;
    /// Config-file names, in display order.
    pub const NAMES: [(&str, u16); 9] = [
        ("fps", FPS),
        ("low1", LOW1),
        ("low01", LOW01),
        ("frametime", FRAMETIME),
        ("cpu", CPU),
        ("gpu", GPU),
        ("ram", RAM),
        ("ping", PING),
        ("net", NET),
    ];

    pub fn parse(v: &str) -> u16 {
        v.split([',', ' ', ';'])
            .filter_map(|t| NAMES.iter().find(|(n, _)| n.eq_ignore_ascii_case(t.trim())).map(|(_, b)| *b))
            .fold(0, |a, b| a | b)
    }

    pub fn render(bits: u16) -> String {
        let v: Vec<&str> = NAMES.iter().filter(|(_, b)| bits & b != 0).map(|(n, _)| *n).collect();
        if v.is_empty() {
            "none".into()
        } else {
            v.join(",")
        }
    }
}

/// Do-not-disturb: mutes the informational peeks (track, clipboard, notification, Bluetooth,
/// mic / camera). Volume, lock-key, timer and battery peeks are direct feedback and stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dnd {
    Off,
    On,
    /// Only while a full-screen app or game is running.
    Games,
}

/// Character of the generated (built-in) sounds. Your own `.wav` files in the sounds folder
/// override the generated ones whatever the pack is - see `sound.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundPack {
    /// Round sine tones.
    Soft,
    /// Brighter, glassy triangle tones.
    Glass,
    /// Chunky 8-bit square tones.
    Retro,
}

/// Which alarm plays when the timer ends (and, once, for a reminder).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlarmTone {
    Off,
    Chime,
    Beep,
    Bell,
}

/// How often the timer alarm repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlarmRepeat {
    Once,
    Three,
    /// Repeats for up to 30 s, or until you click / open the island.
    Loop,
}

/// What the clock chime plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChimeStyle {
    /// Speaks the time.
    Voice,
    /// A short tone.
    Tone,
    /// The tone, then the time.
    Both,
}

/// Intervals of the clock chime in minutes (0 = off). Each divides a day, so chimes follow midnight.
pub const CHIME_STEPS: [u32; 7] = [0, 15, 30, 60, 180, 360, 720];

/// "15m", "6h" or plain minutes; anything that is not in `CHIME_STEPS` is off.
fn parse_chime(v: &str) -> u32 {
    let v = v.to_ascii_lowercase();
    let (digits, factor) = match v.strip_suffix('h') {
        Some(hours) => (hours, 60),
        None => (v.strip_suffix('m').unwrap_or(&v), 1),
    };
    let minutes = digits.trim().parse::<u32>().unwrap_or(0).saturating_mul(factor);
    if CHIME_STEPS.contains(&minutes) { minutes } else { 0 }
}

fn render_chime(minutes: u32) -> String {
    match minutes {
        0 => "off".to_string(),
        m if m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}m"),
    }
}

/// What the Shelf stores for a dropped file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShelfMode {
    /// Only the path: costs no disk space, but the original must stay where it is.
    Links,
    /// A private copy in `%APPDATA%\NotchIsland\shelf` (files only; folders stay links).
    Copies,
}

/// When shelf items disappear by themselves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShelfExpire {
    Never,
    Hour,
    Day,
    /// The shelf is emptied when the island quits (and at the next start, after a crash).
    OnQuit,
}

/// Event sounds, stored as a bit set in `Config::sound_events`.
pub mod sev {
    pub const NOTIFY: u8 = 1 << 0;
    pub const POWER: u8 = 1 << 1;
    pub const COPY: u8 = 1 << 2;
    pub const BLUETOOTH: u8 = 1 << 3;
    pub const ALL: u8 = NOTIFY | POWER | COPY | BLUETOOTH;
    /// Config-file names, in display order.
    pub const NAMES: [(&str, u8); 4] =
        [("notify", NOTIFY), ("power", POWER), ("copy", COPY), ("bluetooth", BLUETOOTH)];

    pub fn parse(v: &str) -> u8 {
        v.split([',', ' ', ';'])
            .filter_map(|t| NAMES.iter().find(|(n, _)| n.eq_ignore_ascii_case(t.trim())).map(|(_, b)| *b))
            .fold(0, |a, b| a | b)
    }

    pub fn render(bits: u8) -> String {
        let v: Vec<&str> = NAMES.iter().filter(|(_, b)| bits & b != 0).map(|(n, _)| *n).collect();
        if v.is_empty() {
            "none".into()
        } else {
            v.join(",")
        }
    }
}

/// Smallest `text_scale`, percent.
pub const MIN_TEXT_SCALE: u32 = 60;
/// Text size of a new configuration, percent: at 100 the island's text reads too small.
pub const DEFAULT_TEXT_SCALE: u32 = 140;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub expand_on: ExpandOn,
    pub style: Style,
    pub start_tab: Tab,
    pub hover_delay_ms: u32,
    pub collapse_delay_ms: u32,
    pub history_size: usize,
    pub album_art: bool,
    pub equalizer: bool,
    /// Date and time on the collapsed pill.
    pub idle_clock: bool,
    /// Which display(s) the island is shown on.
    pub display: Choice,
    /// Whether the pill stays in front, hides, or goes under other windows.
    pub visibility: Visibility,
    /// Number of connected monitors. Filled in by the app for the Settings page; never saved.
    pub displays: u8,
    pub auto_peek: bool,
    pub privacy_filter: bool,
    pub hotkey: bool,
    pub hide_fullscreen: bool,
    pub fps_cap: u32,
    /// Size of the whole island in percent (100-150).
    pub ui_scale: u32,
    /// Text size across the island in percent (100-150).
    pub text_scale: u32,
    /// `None` = derive from album art.
    pub accent: Option<(u8, u8, u8)>,
    /// Keep images from the clipboard (stored compressed, bounded by `image_budget_mb`).
    pub clip_images: bool,
    /// Memory budget for clipboard images, in MiB (compressed size).
    pub image_budget_mb: u32,
    /// Peek when the charger is plugged / unplugged and when the battery runs low.
    pub power_alerts: bool,
    /// Master switch for every sound.
    pub sounds: bool,
    /// Volume of the island's own sounds, 0-100.
    pub sound_volume: u32,
    pub sound_pack: SoundPack,
    /// Small clicks when you use the island (tabs, buttons, settings) and open / close sounds.
    pub ui_sounds: bool,
    /// Which events make a sound (`sev::*` bits).
    pub sound_events: u8,
    pub alarm_tone: AlarmTone,
    pub alarm_repeat: AlarmRepeat,
    /// Announce the time every this many minutes (one of `CHIME_STEPS`; 0 = off).
    pub chime_every: u32,
    pub chime_style: ChimeStyle,
    /// The voice counts hours to 24 (`true`) or to 12, whatever the clock on screen shows.
    pub chime_24h: bool,
    /// Speak with a male voice instead of a female one, where the system has both.
    pub chime_male: bool,
    /// No clock chime from this hour until that hour (0-23; the same hour twice = never quiet).
    pub chime_quiet_from: u32,
    pub chime_quiet_until: u32,
    /// Peek on new Windows toast notifications. Requires notification-listener access, which is
    /// commonly denied to an unpackaged .exe - see the README.
    pub notifications: bool,
    /// What happens to the island while a full-screen app/game/presentation owns the screen.
    pub fullscreen_mode: FullscreenMode,
    /// Live upload / download speed on the System tab (Performance setting).
    pub net_speed: bool,
    /// Which readouts the game bar shows (`gb::*` bits).
    pub game_items: u16,
    /// Host pinged once a second while the game bar shows ping.
    pub ping_host: String,
    /// Calendar to show on the Agenda tab: a path to an .ics file or an https:// (or webcal://)
    /// address. Empty = no agenda.
    pub agenda_source: String,
    /// Peek shortly before an event starts.
    pub agenda_peek: bool,
    /// How many minutes before an event the peek appears.
    pub agenda_lead_min: u32,
    /// First column of the Agenda tab's month planner.
    pub week_start: WeekStart,
    /// Agenda times as a 24-hour clock (1) or 12-hour with AM/PM (0).
    pub clock_24h: bool,
    /// How many days ahead the Agenda tab's list view looks (7-60).
    pub agenda_days: u32,
    /// Position for the weather card and peek; both must be set.
    pub weather_lat: Option<f32>,
    pub weather_lon: Option<f32>,
    pub weather_units: Units,
    /// Peek with today's weather once per day.
    pub weather_peek: bool,
    /// The first-run setup has been completed (set to 0 to see it again).
    pub setup_done: bool,
    /// OAuth client of the Google Cloud project used for the live Google calendar.
    pub google_client_id: String,
    pub google_client_secret: String,
    /// Comma-separated calendar IDs to read; empty means only the account's own calendar (`primary`).
    pub google_calendars: String,
    /// The calendars the account has, as `(id, name)`, from the last read (see the Data page).
    pub google_calendar_list: Vec<(String, String)>,
    /// Peek with a level bar when the master volume changes.
    pub volume_peek: bool,
    /// Peek with a level bar when the (laptop) screen brightness changes.
    pub brightness_peek: bool,
    /// Peek when Caps Lock / Num Lock is switched.
    pub lock_peek: bool,
    /// Peek when a Bluetooth device connects or disconnects.
    pub bt_peek: bool,
    /// Coloured dot while an app uses the microphone (orange) or camera (green).
    pub privacy_dot: bool,
    /// Extra check of the microphone / camera state every this many seconds (0 = only when Windows
    /// reports a change). Read at start-up.
    pub privacy_poll_secs: u32,
    /// Peek with size and speed while a browser download is running, and when it finishes.
    pub download_peek: bool,
    /// Folder watched for partial downloads; empty = the user's Downloads folder.
    pub downloads_dir: String,
    /// Peek when Wi-Fi connects (network, link speed, latency) or disconnects.
    pub wifi_peek: bool,
    pub dnd: Dnd,
    /// Open the Shelf when you drag a file towards the island.
    pub shelf_peek: bool,
    pub shelf_mode: ShelfMode,
    pub shelf_expire: ShelfExpire,
    /// PIN a peer has to type to send files here. Empty = anyone on the local network may send.
    pub nearby_pin: String,
    /// Folder received files are written to. Empty = `Downloads\Notch Island`.
    pub nearby_folder: String,
    /// Accept incoming LocalSend transfers at all, including while every panel is closed. Off
    /// still lets this PC discover other devices and send to them (Shelf tab, launcher `send`
    /// command); it only refuses to listen for anything coming in, so there is no idle network
    /// thread for someone who never wants to receive files this way.
    pub nearby_receive: bool,
    /// Open the receive folder in Explorer once a Nearby transfer completes. Off by default: a
    /// window popping up on its own is the kind of thing this app otherwise never does.
    pub nearby_open_folder: bool,
    /// Global hotkey that toggles the launcher; `None` = launcher off.
    pub launcher_hotkey: Option<Hotkey>,
    /// Currency of the second row under a currency conversion ("gbp"); empty = no second row.
    pub currency_also: String,
    /// `cmd.<name>` and `web.<name>` lines, in file order.
    pub shortcuts: Vec<Shortcut>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            expand_on: ExpandOn::Hover,
            style: Style::Notch,
            start_tab: Tab::Media,
            hover_delay_ms: 80,
            collapse_delay_ms: 450,
            history_size: 30,
            album_art: true,
            equalizer: true,
            idle_clock: true,
            display: Choice::Main,
            visibility: Visibility::OnTop,
            displays: 0,
            auto_peek: true,
            privacy_filter: true,
            hotkey: true,
            hide_fullscreen: true,
            fps_cap: 60,
            ui_scale: 100,
            text_scale: DEFAULT_TEXT_SCALE,
            accent: None,
            clip_images: true,
            image_budget_mb: 64,
            power_alerts: true,
            sounds: true,
            sound_volume: 60,
            sound_pack: SoundPack::Soft,
            ui_sounds: true,
            sound_events: sev::ALL,
            alarm_tone: AlarmTone::Chime,
            alarm_repeat: AlarmRepeat::Three,
            chime_every: 0,
            chime_style: ChimeStyle::Voice,
            chime_24h: false,
            chime_male: false,
            chime_quiet_from: 22,
            chime_quiet_until: 7,
            notifications: false,
            fullscreen_mode: FullscreenMode::Hide,
            net_speed: true,
            game_items: gb::DEFAULT,
            ping_host: "1.1.1.1".into(),
            agenda_source: String::new(),
            agenda_peek: true,
            agenda_lead_min: 10,
            week_start: WeekStart::Monday,
            clock_24h: true,
            agenda_days: 14,
            weather_lat: None,
            weather_lon: None,
            weather_units: Units::Celsius,
            weather_peek: true,
            setup_done: false,
            google_client_id: String::new(),
            google_client_secret: String::new(),
            google_calendars: String::new(),
            google_calendar_list: Vec::new(),
            volume_peek: true,
            brightness_peek: true,
            lock_peek: true,
            bt_peek: true,
            privacy_dot: true,
            privacy_poll_secs: 0,
            download_peek: true,
            downloads_dir: String::new(),
            wifi_peek: true,
            dnd: Dnd::Off,
            shelf_peek: true,
            shelf_mode: ShelfMode::Links,
            shelf_expire: ShelfExpire::Day,
            nearby_pin: String::new(),
            nearby_folder: String::new(),
            nearby_receive: false,
            nearby_open_folder: false,
            launcher_hotkey: Some(Hotkey::DEFAULT),
            currency_also: String::new(),
            shortcuts: Vec::new(),
        }
    }
}

fn truthy(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

fn parse_hex(v: &str) -> Option<(u8, u8, u8)> {
    let h = v.trim().trim_start_matches('#');
    if h.len() != 6 || !h.is_ascii() {
        return None;
    }
    let p = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some((p(0)?, p(2)?, p(4)?))
}

pub fn parse(text: &str) -> Config {
    let mut c = Config::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        match k.as_str() {
            "expand_on" => {
                c.expand_on = if v.eq_ignore_ascii_case("click") { ExpandOn::Click } else { ExpandOn::Hover }
            }
            "style" => {
                c.style = if v.eq_ignore_ascii_case("island") { Style::Island } else { Style::Notch }
            }
            "start_tab" => {
                if let Some(t) = Tab::parse(v) {
                    c.start_tab = t;
                }
            }
            "hover_delay_ms" => c.hover_delay_ms = v.parse::<u32>().unwrap_or(c.hover_delay_ms).min(2000),
            "collapse_delay_ms" => {
                c.collapse_delay_ms = v.parse::<u32>().unwrap_or(c.collapse_delay_ms).clamp(100, 5000)
            }
            "history_size" => c.history_size = v.parse::<usize>().unwrap_or(c.history_size).clamp(5, 200),
            "album_art" => c.album_art = truthy(v),
            "equalizer" => c.equalizer = truthy(v),
            "idle_clock" => c.idle_clock = truthy(v),
            "display" => c.display = Choice::parse(v),
            "visibility" => c.visibility = Visibility::parse(v),
            "auto_peek" => c.auto_peek = truthy(v),
            "privacy_filter" => c.privacy_filter = truthy(v),
            "hotkey" => c.hotkey = truthy(v),
            "hide_fullscreen" => c.hide_fullscreen = truthy(v),
            "ui_scale" => c.ui_scale = v.trim_end_matches('%').parse::<u32>().unwrap_or(c.ui_scale).clamp(80, 200),
            "text_scale" => c.text_scale = v.trim_end_matches('%').parse::<u32>().unwrap_or(c.text_scale).clamp(MIN_TEXT_SCALE, 200),
            "fps_cap" => c.fps_cap = v.parse::<u32>().unwrap_or(c.fps_cap).clamp(15, 240),
            "accent" => c.accent = if v.eq_ignore_ascii_case("auto") { None } else { parse_hex(v) },
            "clip_images" => c.clip_images = truthy(v),
            "image_budget_mb" => c.image_budget_mb = v.parse::<u32>().unwrap_or(c.image_budget_mb).clamp(8, 512),
            "power_alerts" => c.power_alerts = truthy(v),
            // Old key from before the Sounds page: "0" silences the timer alarm.
            "timer_sound" => {
                if !truthy(v) {
                    c.alarm_tone = AlarmTone::Off;
                }
            }
            "sounds" => c.sounds = truthy(v),
            "sound_volume" => c.sound_volume = v.parse::<u32>().unwrap_or(c.sound_volume).min(100),
            "sound_pack" => {
                c.sound_pack = match v.to_ascii_lowercase().as_str() {
                    "glass" => SoundPack::Glass,
                    "retro" => SoundPack::Retro,
                    _ => SoundPack::Soft,
                }
            }
            "ui_sounds" => c.ui_sounds = truthy(v),
            "sound_events" => c.sound_events = sev::parse(v),
            "alarm_tone" => {
                c.alarm_tone = match v.to_ascii_lowercase().as_str() {
                    "off" | "none" | "0" => AlarmTone::Off,
                    "beep" => AlarmTone::Beep,
                    "bell" => AlarmTone::Bell,
                    _ => AlarmTone::Chime,
                }
            }
            "alarm_repeat" => {
                c.alarm_repeat = match v.to_ascii_lowercase().as_str() {
                    "once" | "1" => AlarmRepeat::Once,
                    "loop" | "until_clicked" => AlarmRepeat::Loop,
                    _ => AlarmRepeat::Three,
                }
            }
            "chime" => c.chime_every = parse_chime(v),
            "chime_style" => {
                c.chime_style = match v.to_ascii_lowercase().as_str() {
                    "tone" => ChimeStyle::Tone,
                    "both" => ChimeStyle::Both,
                    _ => ChimeStyle::Voice,
                }
            }
            "chime_24h" => c.chime_24h = truthy(v),
            "chime_voice" => c.chime_male = v.eq_ignore_ascii_case("male"),
            "chime_quiet_from" => c.chime_quiet_from = v.parse::<u32>().unwrap_or(c.chime_quiet_from).min(23),
            "chime_quiet_until" => c.chime_quiet_until = v.parse::<u32>().unwrap_or(c.chime_quiet_until).min(23),
            "notifications" => c.notifications = truthy(v),
            "fullscreen_mode" => {
                c.fullscreen_mode = if v.eq_ignore_ascii_case("gamebar") || v.eq_ignore_ascii_case("game_bar") {
                    FullscreenMode::GameBar
                } else {
                    FullscreenMode::Hide
                }
            }
            "net_speed" => c.net_speed = truthy(v),
            "volume_peek" => c.volume_peek = truthy(v),
            "brightness_peek" => c.brightness_peek = truthy(v),
            "lock_peek" => c.lock_peek = truthy(v),
            "bt_peek" => c.bt_peek = truthy(v),
            "privacy_dot" => c.privacy_dot = truthy(v),
            "privacy_poll_secs" => c.privacy_poll_secs = v.parse::<u32>().unwrap_or(c.privacy_poll_secs).min(60),
            "download_peek" => c.download_peek = truthy(v),
            "downloads_dir" if v.len() <= 260 => c.downloads_dir = v.to_string(),
            "wifi_peek" => c.wifi_peek = truthy(v),
            "dnd" => {
                c.dnd = match v.to_ascii_lowercase().as_str() {
                    "on" | "1" | "true" | "yes" => Dnd::On,
                    "games" | "game" | "fullscreen" => Dnd::Games,
                    _ => Dnd::Off,
                }
            }
            "shelf_peek" => c.shelf_peek = truthy(v),
            "shelf_mode" => {
                c.shelf_mode =
                    if v.eq_ignore_ascii_case("copies") || v.eq_ignore_ascii_case("copy") { ShelfMode::Copies } else { ShelfMode::Links }
            }
            "shelf_expire" => {
                c.shelf_expire = match v.to_ascii_lowercase().as_str() {
                    "never" | "off" | "0" => ShelfExpire::Never,
                    "1h" | "hour" => ShelfExpire::Hour,
                    "quit" | "on_quit" | "exit" => ShelfExpire::OnQuit,
                    _ => ShelfExpire::Day,
                }
            }
            "nearby_pin" => {
                let p = v.trim();
                if p.is_empty() {
                    c.nearby_pin.clear();
                } else if p.len() <= 12 && p.chars().all(|ch| ch.is_ascii_digit()) {
                    c.nearby_pin = p.to_string();
                }
            }
            "nearby_folder" if v.len() <= 260 => c.nearby_folder = v.trim().trim_matches('"').to_string(),
            "nearby_receive" => c.nearby_receive = truthy(v),
            "nearby_open_folder" => c.nearby_open_folder = truthy(v),
            "launcher_hotkey" => {
                if matches!(v.to_ascii_lowercase().as_str(), "off" | "none" | "0" | "no" | "disabled") {
                    c.launcher_hotkey = None;
                } else if let Some(h) = Hotkey::parse(v) {
                    c.launcher_hotkey = Some(h);
                }
            }
            "currency_also" => {
                let code = v.trim().to_ascii_lowercase();
                c.currency_also = if crate::convert::code_of(&code).is_some() { code } else { String::new() };
            }
            _ if k.starts_with("cmd.") || k.starts_with("web.") => {
                if let Some(sc) = parse_shortcut(&k, v) {
                    // A repeated key replaces the earlier line.
                    c.shortcuts.retain(|o| !(o.kind == sc.kind && o.name == sc.name));
                    if c.shortcuts.len() < MAX_USER_SHORTCUTS {
                        c.shortcuts.push(sc);
                    }
                }
            }
            "gamebar_items" => c.game_items = gb::parse(v),
            "agenda_source" if v.len() <= 512 => c.agenda_source = v.to_string(),
            "agenda_peek" => c.agenda_peek = truthy(v),
            "agenda_lead_min" => c.agenda_lead_min = v.parse::<u32>().unwrap_or(c.agenda_lead_min).clamp(1, 120),
            "week_start" => {
                c.week_start = if v.eq_ignore_ascii_case("sun") || v.eq_ignore_ascii_case("sunday") {
                    WeekStart::Sunday
                } else {
                    WeekStart::Monday
                }
            }
            "clock_24h" => c.clock_24h = truthy(v),
            "agenda_days" => c.agenda_days = v.parse::<u32>().unwrap_or(c.agenda_days).clamp(7, 60),
            "weather_lat" => c.weather_lat = v.parse::<f32>().ok().filter(|x| (-90.0..=90.0).contains(x)),
            "weather_lon" => c.weather_lon = v.parse::<f32>().ok().filter(|x| (-180.0..=180.0).contains(x)),
            "weather_units" => {
                c.weather_units = if v.eq_ignore_ascii_case("f") || v.eq_ignore_ascii_case("fahrenheit") {
                    Units::Fahrenheit
                } else {
                    Units::Celsius
                }
            }
            "weather_peek" => c.weather_peek = truthy(v),
            "setup_done" => c.setup_done = truthy(v),
            "google_client_id" if v.len() <= 256 && !v.contains(char::is_whitespace) => c.google_client_id = v.to_string(),
            "google_client_secret" if v.len() <= 256 && !v.contains(char::is_whitespace) => c.google_client_secret = v.to_string(),
            "google_calendars" if v.len() <= 1024 => c.google_calendars = v.trim().trim_matches('"').to_string(),
            "google_calendar_list" if v.len() <= 4096 => {
                c.google_calendar_list = v
                    .split(';')
                    .filter_map(|entry| entry.split_once('|'))
                    .map(|(id, name)| (id.trim().to_string(), name.trim().to_string()))
                    .filter(|(id, _)| !id.is_empty())
                    .take(8)
                    .collect();
            }
            "ping_host" if !v.is_empty() && v.len() <= 253 && !v.contains(char::is_whitespace) => {
                c.ping_host = v.to_string()
            }
            _ => {}
        }
    }
    c
}

#[cfg(windows)]
pub fn path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(base).join("NotchIsland").join("config.ini"))
}

/// `$XDG_CONFIG_HOME/NotchIsland/config.ini`, normally `~/.config/NotchIsland/config.ini`.
#[cfg(target_os = "linux")]
pub fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("NotchIsland").join("config.ini"))
}

/// A user folder by its English name ("Downloads", "Documents", ...).
#[cfg(windows)]
pub fn user_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(name))
}

/// A user folder, honouring the (possibly translated) names in `user-dirs.dirs`.
#[cfg(target_os = "linux")]
pub fn user_dir(name: &str) -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let key = match name {
        "Downloads" => "XDG_DOWNLOAD_DIR".to_string(),
        other => format!("XDG_{}_DIR", other.to_uppercase()),
    };
    let dirs = path().and_then(|p| std::fs::read_to_string(p.parent()?.parent()?.join("user-dirs.dirs")).ok());
    let configured = dirs.as_deref().and_then(|text| {
        let line = text.lines().find_map(|l| l.trim().strip_prefix(&key)?.strip_prefix('='))?;
        let value = line.trim().trim_matches('"');
        match value.strip_prefix("$HOME/") {
            Some(rest) => Some(home.join(rest)),
            None => Some(PathBuf::from(value)).filter(|p| p.is_absolute()),
        }
    });
    Some(configured.unwrap_or_else(|| home.join(name)))
}

/// Folder for your own sound files: `%APPDATA%\NotchIsland\sounds`.
pub fn sounds_dir() -> Option<PathBuf> {
    Some(path()?.parent()?.join("sounds"))
}

/// Folder for the shelf's private copies: `%APPDATA%\NotchIsland\shelf`.
pub fn shelf_dir() -> Option<PathBuf> {
    Some(path()?.parent()?.join("shelf"))
}

/// Folder received LocalSend transfers are written to, one subfolder per transfer.
/// Empty setting = `%USERPROFILE%\Downloads\Notch Island`.
pub fn nearby_dir(setting: &str) -> Option<PathBuf> {
    let s = setting.trim().trim_matches('"').trim();
    if !s.is_empty() {
        return Some(PathBuf::from(s));
    }
    Some(user_dir("Downloads")?.join("Notch Island"))
}

/// The shelf's item list (paths only), so the shelf survives a restart.
pub fn shelf_list() -> Option<PathBuf> {
    Some(path()?.parent()?.join("shelf.txt"))
}

/// How often and how recently the launcher opened each app and file.
pub fn usage_file() -> Option<PathBuf> {
    Some(path()?.parent()?.join("usage.txt"))
}

/// The task list of the Tasks tab.
pub fn tasks_file() -> Option<PathBuf> {
    Some(path()?.parent()?.join("tasks.txt"))
}

/// Where the Google refresh token is kept, next to `config.ini`.
pub fn google_token_file() -> Option<PathBuf> {
    Some(path()?.parent()?.join("google.txt"))
}

/// The cached ECB exchange rates.
pub fn rates_file() -> Option<PathBuf> {
    Some(path()?.parent()?.join("rates.txt"))
}

pub fn load() -> Config {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| parse(&t))
        .unwrap_or_default()
}

fn b(v: bool) -> u8 {
    v as u8
}

/// The config file as text, with comments. Used for the first-run file and whenever the
/// Settings tab saves, so the file on disk always documents every key.
pub fn render(c: &Config) -> String {
    let accent = match c.accent {
        Some((r, g, bl)) => format!("#{r:02X}{g:02X}{bl:02X}"),
        None => "auto".to_string(),
    };
    let mut out = format!(
        "\
# Notch Island settings. Lines starting with # are comments.
# Most of these can also be changed in the Settings tab; use the tray menu -> \"Reload config\"
# after editing this file by hand.

# hover = expands when the pointer touches the notch, click = expands on click.
expand_on = {expand}

# notch  = fused to the top edge with concave ears (like a hardware notch)
# island = floating pill, a few pixels below the top edge
style = {style}

# Tab shown first: media | clipboard | system | timer | tasks | shelf | settings
start_tab = {tab}

# Milliseconds the pointer must rest on the notch before it expands (hover mode).
hover_delay_ms = {hover}

# Milliseconds after the pointer leaves before the island collapses.
collapse_delay_ms = {collapse}

# Clipboard entries kept in memory (pinned entries do not count). History is never written to disk.
history_size = {history}

# Keep images copied to the clipboard (1/0). Stored compressed, in memory only.
clip_images = {images}

# Memory budget for clipboard images in MiB (8-512, compressed size). Oldest unpinned images go first.
image_budget_mb = {budget}

# Fetch and show album art (1/0).
album_art = {art}

# Animated equalizer bars in the collapsed pill while media is playing (1/0).
# Costs a few redraws per second only while music plays.
equalizer = {eq}

# Show the date and time on the collapsed pill (1/0). The 12 / 24 hour form follows clock_24h.
idle_clock = {idleclock}

# Which display shows the island: main (Windows' main display), a number (1, 2, ... in Windows'
# display order) or all (a pill on every display; the one your pointer is on opens).
display = {display}

# When the pill gets out of the way: top (always in front), autohide (hidden until the pointer
# rests on the screen edge), maximized (hidden while a window on that display is maximized) or
# behind (other windows cover it). Peeks still slide in with autohide and maximized.
visibility = {visibility}

# Briefly widen the pill on track change and on new clipboard content (1/0).
auto_peek = {peek}

# Peek when the charger is plugged in / removed and when the battery is low (1/0).
power_alerts = {power}

# ---- Sounds ------------------------------------------------------------------------------
# Want your own sounds? Tray menu -> \"Open sounds folder\", drop a .wav in with one of these
# names (tick, open, close, notify, power, copy, bluetooth, alarm, reminder, shelf, chime) and choose
# \"Reload config\". A file there always wins over the generated sound.

# Master switch for every sound (1/0).
sounds = {sounds}

# Volume of the island's own sounds, 0-100.
sound_volume = {sndvol}

# Character of the generated sounds: soft | glass | retro
sound_pack = {sndpack}

# Small clicks on tabs, buttons and settings, plus open / close sounds (1/0).
ui_sounds = {uisounds}

# Events that make a sound, comma separated: notify, power, copy, bluetooth - or \"none\"
sound_events = {sndevents}

# Timer alarm: off | chime | beep | bell. A reminder plays the same tone once.
alarm_tone = {alarmtone}

# How often the timer alarm repeats: once | 3 | loop (loop = up to 30 s, or until you click the island)
alarm_repeat = {alarmrepeat}

# Clock chime: announce the time every 15m | 30m | 1h | 3h | 6h | 12h, or off. Counted from
# midnight, so 6h means 00:00, 06:00, 12:00 and 18:00. Silent during Do not disturb.
chime = {chime}

# What the clock chime plays: voice (speaks the time) | tone | both. On Linux the voice needs flite
# or espeak-ng; without them the tone plays.
chime_style = {chimestyle}

# The voice counts hours to 12 (0: \"four o'clock\") or to 24 (1: \"sixteen o'clock\").
chime_24h = {chime24}

# Voice: female | male. If the system only has the other one, that one speaks.
chime_voice = {chimevoice}

# No clock chime from this hour until that hour (0-23). The same hour twice = no quiet hours.
chime_quiet_from = {chimefrom}
chime_quiet_until = {chimeuntil}

# Skip clipboard content that password managers flag as sensitive (1/0).
privacy_filter = {privacy}

# Ctrl+Alt+N toggles the island pinned open (1/0).
hotkey = {hotkey}

# ---- Launcher ----------------------------------------------------------------------------
# A search panel that springs out of the notch: apps (Start Menu), files (Windows Search index),
# Google and your clipboard history; start with > for commands (timer 5m, settings, clear
# clipboard), win to switch windows or : for emoji (:fire). Tab on a file row opens its actions.
# This global hotkey opens and closes it. Modifiers ctrl, alt, shift, win plus one key
# (a-z, 0-9, f1-f24, space, enter, tab, `, ...), e.g. ctrl+alt+space or win+shift+k. \"off\" turns the
# launcher off. If another program already owns the combination, the island says so - pick another.
launcher_hotkey = {launcher}

# A second row under currency conversions, in this currency (e.g. gbp). Empty = off.
currency_also = {also}

# Hide the island while a full-screen app, game or presentation is running (1/0).
hide_fullscreen = {hide}

# What happens instead of hiding, if hide_fullscreen is on and this is \"gamebar\":
# hide    = the island disappears completely (default)
# gamebar = it shrinks to a tiny click-through bar with live FPS / CPU / GPU / RAM (gamebar_items), never reacts to
#           the mouse and never expands - so it never gets in the way of a game.
fullscreen_mode = {fsmode}

# Game-bar readouts, comma separated, in any combination:
# fps, low1 (1% low), low01 (0.1% low), frametime, cpu, gpu, ram, ping, net  - or \"none\"
gamebar_items = {gbitems}

# Host for the game bar's ping readout (IPv4 address or name, e.g. your game server).
ping_host = {pinghost}

# Agenda tab: your calendar as an .ics file (C:\\Users\\you\\calendar.ics) or an https:// address
# (a calendar's secret iCal address; webcal:// works too). Leave empty for no agenda.
# Daily and weekly repetition is supported; other repeat rules show their first event only.
agenda_source = {agsrc}

# Peek shortly before an event starts (1/0) and how many minutes before (1-120).
agenda_peek = {agpeek}
agenda_lead_min = {aglead}

# How many days ahead the Agenda tab's list view looks (7-60).
agenda_days = {agdays}

# First column of the Agenda tab's month planner: mon or sun.
week_start = {weekstart}

# Agenda times as a 24-hour clock (1) or 12-hour with AM/PM (0).
clock_24h = {clock24}

# Weather card (Agenda tab) and peek, from Open-Meteo. Both coordinates must be set, e.g. for
# Brussels: weather_lat = 50.85, weather_lon = 4.35. Units: c or f. The peek shows once a day (1/0).
weather_lat = {wlat}
weather_lon = {wlon}
weather_units = {wunits}
weather_peek = {wpeek}

# First-run setup: 1 once it has been completed. Set it to 0 to see the setup again.
setup_done = {setupdone}

# Live Google Calendar: the OAuth client (type Desktop app) of your own Google Cloud project,
# see the README. After signing in, agenda_source is set to google.
google_client_id = {gid}
google_client_secret = {gsecret}
# Extra calendars to show next to yours, comma-separated calendar IDs (Calendar settings > Integrate
# calendar > Calendar ID). Empty = your own calendar only.
google_calendars = {gcals}
# The calendars your account has, as id|name pairs (refreshed from Settings > Data).
google_calendar_list = {gcallist}

# Live upload / download speed on the System tab (1/0). Off = network counters are never opened.
net_speed = {netspeed}

# Peek on new Windows toast notifications (1/0). Needs notification-listener permission, which
# an unpackaged .exe like this one is commonly denied - see the README. Off by default.
notifications = {notif}

# Peek with a level bar when the volume changes (1/0).
volume_peek = {volpeek}

# Peek with a level bar when the screen brightness changes (1/0). Laptop panels; external
# monitors usually do not report brightness to Windows.
brightness_peek = {brightpeek}

# Peek when Caps Lock / Num Lock is switched (1/0).
lock_peek = {lockpeek}

# Peek when a Bluetooth device (earbuds, controller, ...) connects or disconnects (1/0).
bt_peek = {btpeek}

# Dot on the collapsed island while an app uses the microphone (orange) or camera (green) (1/0).
privacy_dot = {privdot}

# Normally the microphone / camera state is read when Windows reports a change and nothing runs in
# between. If the dot or peek never shows, set a number of seconds (1-60) to also check on that
# interval. 0 = off. Applies after a restart.
privacy_poll_secs = {privpoll}

# Peek with size and speed while a browser download runs (Chrome, Edge, Firefox partial files),
# and when it is finished (1/0).
download_peek = {dlpeek}

# Folder to watch for downloads. Empty = your Downloads folder. Applies after a restart.
downloads_dir = {dldir}

# Peek when Wi-Fi connects (network name, link speed, latency) or disconnects (1/0).
wifi_peek = {wifipeek}

# Do not disturb: off | on | games (only while a full-screen app runs). Mutes track, clipboard,
# notification, Bluetooth and mic / camera peeks; volume, lock keys, timer and battery stay.
dnd = {dnd}

# ---- Shelf -------------------------------------------------------------------------------
# Drag a file onto the island and it waits on the Shelf tab; drag it out into any app later.
# Open the Shelf automatically when you drag a file towards the island (1/0).
shelf_peek = {shelfpeek}

# What the shelf keeps of a dropped file: links | copies
# links  = just the path (no disk space; the original must stay where it is)
# copies = a private copy in %APPDATA%\\NotchIsland\\shelf (files only; folders stay links)
shelf_mode = {shelfmode}

# When shelf items clear themselves: never | 1h | 1d | quit
shelf_expire = {shelfexpire}

# ---- Nearby (LocalSend) -------------------------------------------------------------------
# Files sent from a phone or another computer to this one are saved in a new folder per
# transfer and appear on the Shelf. Empty folder = Downloads\\Notch Island.
nearby_folder = {nearbyfolder}

# PIN a sender has to type here (digits, up to 12). Empty = anyone on the local network.
# The PIN is shown on the Shelf's Nearby rail so you can read it out. Both this and the folder are
# also editable in the island: Settings > Data > Nearby PIN / Received files.
nearby_pin = {nearbypin}

# Accept incoming transfers at all (1), including while every panel is closed, or only let this PC
# discover other devices and send to them, never listen for anything coming in (0).
nearby_receive = {nearbyreceive}

# Open the receive folder in Explorer once a transfer finishes (1), or don't (0, default). Also
# in the island: Settings > Data, next to \"Accept incoming files\".
nearby_open_folder = {nearbyopenfolder}

# Size of the whole island in percent (80-200). The Settings page steps it by 5 between 80 and 150.
ui_scale = {uiscale}

# Text size across the island in percent (60-200), independent of ui_scale.
text_scale = {textscale}

# Animation frame cap (15-240). The loop is vsync-paced, so this only limits very high refresh rates.
fps_cap = {fps}

# auto = taken from the album art, or a fixed colour such as #7AA8FF
accent = {accent}

# ---- Launcher shortcuts -------------------------------------------------------------------
# cmd.<name> = [label |] <file, program, URI or command line>   (type the name, Enter runs it)
# web.<name> = [label |] https://host/?q=%s                    (type: name some text; %s is the text)
# Examples:
#   cmd.code = Visual Studio Code | C:\\Users\\you\\AppData\\Local\\Programs\\Microsoft VS Code\\Code.exe
#   web.gh = GitHub search | https://github.com/search?q=%s
",
        expand = if c.expand_on == ExpandOn::Click { "click" } else { "hover" },
        style = if c.style == Style::Island { "island" } else { "notch" },
        tab = c.start_tab.label().to_ascii_lowercase(),
        hover = c.hover_delay_ms,
        collapse = c.collapse_delay_ms,
        history = c.history_size,
        images = b(c.clip_images),
        budget = c.image_budget_mb,
        art = b(c.album_art),
        eq = b(c.equalizer),
        idleclock = b(c.idle_clock),
        display = c.display.render(),
        visibility = c.visibility.render(),
        peek = b(c.auto_peek),
        power = b(c.power_alerts),
        sounds = b(c.sounds),
        sndvol = c.sound_volume,
        sndpack = match c.sound_pack {
            SoundPack::Soft => "soft",
            SoundPack::Glass => "glass",
            SoundPack::Retro => "retro",
        },
        uisounds = b(c.ui_sounds),
        sndevents = sev::render(c.sound_events),
        alarmtone = match c.alarm_tone {
            AlarmTone::Off => "off",
            AlarmTone::Chime => "chime",
            AlarmTone::Beep => "beep",
            AlarmTone::Bell => "bell",
        },
        alarmrepeat = match c.alarm_repeat {
            AlarmRepeat::Once => "once",
            AlarmRepeat::Three => "3",
            AlarmRepeat::Loop => "loop",
        },
        chime = render_chime(c.chime_every),
        chimestyle = match c.chime_style {
            ChimeStyle::Voice => "voice",
            ChimeStyle::Tone => "tone",
            ChimeStyle::Both => "both",
        },
        chime24 = b(c.chime_24h),
        chimevoice = if c.chime_male { "male" } else { "female" },
        chimefrom = c.chime_quiet_from,
        chimeuntil = c.chime_quiet_until,
        privacy = b(c.privacy_filter),
        hotkey = b(c.hotkey),
        launcher = c.launcher_hotkey.map_or_else(|| "off".to_string(), |h| h.render()),
        also = c.currency_also,
        hide = b(c.hide_fullscreen),
        fsmode = if c.fullscreen_mode == FullscreenMode::GameBar { "gamebar" } else { "hide" },
        notif = b(c.notifications),
        fps = c.fps_cap,
        uiscale = c.ui_scale,
        textscale = c.text_scale,
        accent = accent,
        gbitems = gb::render(c.game_items),
        pinghost = c.ping_host,
        agsrc = c.agenda_source,
        agpeek = b(c.agenda_peek),
        aglead = c.agenda_lead_min,
        agdays = c.agenda_days,
        weekstart = if c.week_start == WeekStart::Sunday { "sun" } else { "mon" },
        clock24 = b(c.clock_24h),
        wlat = c.weather_lat.map_or(String::new(), |v| v.to_string()),
        wlon = c.weather_lon.map_or(String::new(), |v| v.to_string()),
        wunits = if c.weather_units == Units::Fahrenheit { "f" } else { "c" },
        wpeek = b(c.weather_peek),
        setupdone = b(c.setup_done),
        gid = c.google_client_id,
        gsecret = c.google_client_secret,
        gcals = c.google_calendars,
        gcallist = c
            .google_calendar_list
            .iter()
            .map(|(id, name)| format!("{}|{}", id, name.replace(['|', ';', '\n', '\r'], " ")))
            .collect::<Vec<_>>()
            .join(";"),
        volpeek = b(c.volume_peek),
        brightpeek = b(c.brightness_peek),
        lockpeek = b(c.lock_peek),
        btpeek = b(c.bt_peek),
        privdot = b(c.privacy_dot),
        privpoll = c.privacy_poll_secs,
        dlpeek = b(c.download_peek),
        dldir = c.downloads_dir,
        wifipeek = b(c.wifi_peek),
        dnd = match c.dnd {
            Dnd::Off => "off",
            Dnd::On => "on",
            Dnd::Games => "games",
        },
        netspeed = b(c.net_speed),
        shelfpeek = b(c.shelf_peek),
        shelfmode = if c.shelf_mode == ShelfMode::Copies { "copies" } else { "links" },
        nearbypin = c.nearby_pin,
        nearbyfolder = c.nearby_folder,
        nearbyreceive = b(c.nearby_receive),
        nearbyopenfolder = b(c.nearby_open_folder),
        shelfexpire = match c.shelf_expire {
            ShelfExpire::Never => "never",
            ShelfExpire::Hour => "1h",
            ShelfExpire::Day => "1d",
            ShelfExpire::OnQuit => "quit",
        },
    );
    // Written back so saving the settings never drops the user's shortcuts.
    for sc in &c.shortcuts {
        out.push_str(&sc.to_line());
        out.push('\n');
    }
    out
}

/// Write the default file if there is no config yet; returns the file path.
pub fn ensure_template() -> Option<PathBuf> {
    let p = path()?;
    if !p.exists() {
        std::fs::create_dir_all(p.parent()?).ok()?;
        std::fs::write(&p, for_this_os(render(&Config::default()))).ok()?;
    }
    Some(p)
}

/// The comments of the file name Windows places; say where things are on this system instead.
#[cfg(windows)]
fn for_this_os(text: String) -> String {
    text
}

#[cfg(target_os = "linux")]
fn for_this_os(text: String) -> String {
    let explain = |line: &str| {
        line.replace("%APPDATA%\\NotchIsland\\", "~/.config/NotchIsland/")
            .replace("%APPDATA%\\NotchIsland", "~/.config/NotchIsland")
            .replace("C:\\Users\\you\\AppData\\Local\\Programs\\Microsoft VS Code\\Code.exe", "/usr/bin/code")
            .replace("C:\\Users\\you\\calendar.ics", "/home/you/calendar.ics")
            .replace("Start Menu", "installed applications")
            .replace("Windows Search index", "Baloo / locate index")
            .replace("Windows", "the system")
    };
    // Comments only: values are the user's own.
    text.split_inclusive('\n')
        .map(|line| if line.trim_start().starts_with(['#', ';']) { explain(line) } else { line.to_string() })
        .collect()
}

/// Persist the settings (called by the Settings tab after a change).
pub fn save(c: &Config) -> bool {
    let Some(p) = path() else { return false };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Write beside the file and rename, so a crash cannot leave a half-written config.
    let tmp = p.with_extension("ini.tmp");
    std::fs::write(&tmp, for_this_os(render(c))).is_ok() && std::fs::rename(&tmp, &p).is_ok()
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn only_comments_are_reworded() {
        let text = "# Lives in %APPDATA%\\NotchIsland\\ on Windows\ncmd.w = Windows VM | virt-manager\n".to_string();
        assert_eq!(super::for_this_os(text), "# Lives in ~/.config/NotchIsland/ on the system\ncmd.w = Windows VM | virt-manager\n");
    }

    use super::*;

    #[test]
    fn defaults_when_empty() {
        assert_eq!(parse(""), Config::default());
    }

    #[test]
    fn default_file_parses_to_defaults() {
        assert_eq!(parse(&render(&Config::default())), Config::default());
    }

    #[test]
    fn render_round_trips_every_field() {
        let c = Config {
            expand_on: ExpandOn::Click,
            style: Style::Island,
            start_tab: Tab::Settings,
            hover_delay_ms: 140,
            collapse_delay_ms: 900,
            history_size: 70,
            album_art: false,
            equalizer: false,
            idle_clock: false,
            display: Choice::Nth(2),
            visibility: Visibility::Behind,
            displays: 0,
            auto_peek: false,
            privacy_filter: false,
            hotkey: false,
            hide_fullscreen: false,
            fps_cap: 120,
            ui_scale: 130,
            text_scale: 110,
            accent: Some((1, 2, 250)),
            clip_images: false,
            image_budget_mb: 200,
            power_alerts: false,
            sounds: false,
            sound_volume: 35,
            sound_pack: SoundPack::Retro,
            ui_sounds: false,
            sound_events: sev::POWER | sev::BLUETOOTH,
            alarm_tone: AlarmTone::Bell,
            alarm_repeat: AlarmRepeat::Loop,
            chime_every: 360,
            chime_style: ChimeStyle::Both,
            chime_24h: true,
            chime_male: true,
            chime_quiet_from: 23,
            chime_quiet_until: 6,
            notifications: true,
            fullscreen_mode: FullscreenMode::GameBar,
            net_speed: false,
            game_items: gb::FPS | gb::LOW01 | gb::PING | gb::NET,
            ping_host: "eu.game.example".into(),
            agenda_source: "C:\\Users\\me\\cal.ics".into(),
            agenda_peek: false,
            agenda_lead_min: 15,
            week_start: WeekStart::Sunday,
            clock_24h: false,
            agenda_days: 30,
            weather_lat: Some(50.85),
            weather_lon: Some(-4.5),
            weather_units: Units::Fahrenheit,
            weather_peek: false,
            setup_done: true,
            google_client_id: "123.apps.googleusercontent.com".into(),
            google_client_secret: "GOCSPX-abc".into(),
            volume_peek: false,
            brightness_peek: false,
            lock_peek: false,
            bt_peek: false,
            privacy_dot: false,
            privacy_poll_secs: 7,
            download_peek: false,
            downloads_dir: "D:\\Incoming".into(),
            wifi_peek: false,
            dnd: Dnd::Games,
            shelf_peek: false,
            shelf_mode: ShelfMode::Copies,
            shelf_expire: ShelfExpire::OnQuit,
            nearby_pin: "1234".into(),
            nearby_folder: "D:\\Received".into(),
            nearby_receive: true,
            nearby_open_folder: true,
            google_calendars: "family@example.com, work@example.com".into(),
            google_calendar_list: vec![("primary".into(), "Lander".into()), ("family@example.com".into(), "Family".into())],
            launcher_hotkey: Some(Hotkey { mods: crate::launcher::modk::WIN | crate::launcher::modk::SHIFT, vk: 0x4B }),
            currency_also: "gbp".into(),
            shortcuts: vec![
                parse_shortcut("cmd.code", "Code | C:\\Apps\\Code.exe").unwrap(),
                parse_shortcut("web.gh", "GitHub | https://github.com/search?q=%s").unwrap(),
                parse_shortcut("cmd.pipe", "Dir | cmd /c dir | more").unwrap(),
            ],
        };
        assert_eq!(parse(&render(&c)), c);
        let off = Config { launcher_hotkey: None, ..Config::default() };
        assert_eq!(parse(&render(&off)), off);
    }

    #[test]
    fn shortcuts_and_second_currency_parse() {
        let c = parse("currency_also = GBP\ncmd.a = A | x.exe\nweb.w = https://w.example/?q=%s\nCMD.A = Again | y.exe\ncmd.bad =\nweb.bad = nothing");
        assert_eq!(c.currency_also, "gbp");
        assert_eq!(c.shortcuts.len(), 2);
        // the repeated key replaced the first line
        assert_eq!((c.shortcuts[1].label.as_str(), c.shortcuts[1].target.as_str()), ("Again", "y.exe"));
        assert_eq!(parse("currency_also = zzz").currency_also, "");
        assert!(parse("").shortcuts.is_empty());
        // the shipped template still carries them after a settings save
        let text = render(&c);
        assert!(text.contains("web.w = w | https://w.example/?q=%s"));
        assert_eq!(parse(&text).shortcuts, c.shortcuts);
        // the examples in the template are comments, not shortcuts
        assert!(parse(&render(&Config::default())).shortcuts.is_empty());
        // the list is capped
        let many: String = (0..60).map(|i| format!("cmd.n{i} = x\n")).collect();
        assert_eq!(parse(&many).shortcuts.len(), crate::launcher::MAX_USER_SHORTCUTS);
    }

    #[test]
    fn launcher_hotkey_key() {
        use crate::launcher::modk;
        assert_eq!(Config::default().launcher_hotkey, Some(Hotkey::DEFAULT));
        assert_eq!(parse("").launcher_hotkey, Some(Hotkey::DEFAULT));
        let h = parse("launcher_hotkey = Alt + F2").launcher_hotkey.unwrap();
        assert_eq!((h.mods, h.vk), (modk::ALT, 0x71));
        assert_eq!(parse("launcher_hotkey = ctrl+shift+P").launcher_hotkey.unwrap().vk, 0x50);
        // off in any spelling disables it
        assert_eq!(parse("launcher_hotkey = off").launcher_hotkey, None);
        assert_eq!(parse("launcher_hotkey = None").launcher_hotkey, None);
        assert_eq!(parse("launcher_hotkey = 0").launcher_hotkey, None);
        // nonsense (or a key without a modifier) keeps the default instead of breaking the launcher
        assert_eq!(parse("launcher_hotkey = banana").launcher_hotkey, Some(Hotkey::DEFAULT));
        assert_eq!(parse("launcher_hotkey = space").launcher_hotkey, Some(Hotkey::DEFAULT));
        assert_eq!(parse("launcher_hotkey =").launcher_hotkey, Some(Hotkey::DEFAULT));
        // the written file names the key in a form it reads back
        assert!(render(&Config::default()).contains("launcher_hotkey = Ctrl+Alt+Space"));
        assert!(render(&Config { launcher_hotkey: None, ..Config::default() }).contains("launcher_hotkey = off"));
    }

    #[test]
    fn game_items_parse() {
        assert_eq!(gb::parse("fps, LOW1 ,ping,bogus"), gb::FPS | gb::LOW1 | gb::PING);
        assert_eq!(gb::parse("none"), 0);
        assert_eq!(parse(&render(&Config { game_items: 0, ..Config::default() })).game_items, 0);
        assert_eq!(parse("ping_host = a b").ping_host, "1.1.1.1");
    }

    #[test]
    fn agenda_and_weather_keys() {
        let c = parse("weather_lat = 95\nweather_lon = x\nagenda_lead_min = 999\nweather_units = F");
        assert_eq!((c.weather_lat, c.weather_lon), (None, None));
        assert_eq!(c.agenda_lead_min, 120);
        assert_eq!(c.weather_units, Units::Fahrenheit);
        let c = parse("agenda_source = C:\\My Docs\\a b.ics\nweather_lat = 50.85\nweather_lon = 4.35");
        assert_eq!(c.agenda_source, "C:\\My Docs\\a b.ics");
        assert_eq!((c.weather_lat, c.weather_lon), (Some(50.85), Some(4.35)));
        assert_eq!(parse(&render(&Config::default())).weather_lat, None);
    }

    #[test]
    fn week_start_clock_and_agenda_days() {
        assert_eq!(Config::default().week_start, WeekStart::Monday);
        assert_eq!(Config::default().clock_24h, true);
        assert_eq!(Config::default().agenda_days, 14);
        let c = parse("week_start = sun\nclock_24h = 0\nagenda_days = 400");
        assert_eq!(c.week_start, WeekStart::Sunday);
        assert_eq!(c.clock_24h, false);
        assert_eq!(c.agenda_days, 60, "clamped to the 7-60 range");
        let c = parse("week_start = Sunday\nagenda_days = 1");
        assert_eq!(c.week_start, WeekStart::Sunday);
        assert_eq!(c.agenda_days, 7, "clamped to the 7-60 range");
        assert_eq!(parse("week_start = bogus").week_start, WeekStart::Monday);
    }

    #[test]
    fn google_calendar_list_round_trips_and_skips_damage() {
        let c = parse("google_calendar_list = primary|Lander;fam@x|Gezin | a;|nameless;fam@x|dup");
        assert_eq!(c.google_calendar_list, vec![("primary".into(), "Lander".into()), ("fam@x".into(), "Gezin | a".into()), ("fam@x".into(), "dup".into())]);
        let mut c = Config::default();
        c.google_calendar_list = vec![("primary".into(), "Lander; work".into())];
        assert_eq!(parse(&render(&c)).google_calendar_list, vec![("primary".into(), "Lander  work".into())]);
    }

    #[test]
    fn google_calendars_default_empty_and_round_trip() {
        assert_eq!(Config::default().google_calendars, "");
        assert_eq!(parse("google_calendars = a@x.com, b@group.calendar.google.com").google_calendars, "a@x.com, b@group.calendar.google.com");
        let mut c = Config::default();
        c.google_calendars = "family@group.calendar.google.com".into();
        assert_eq!(parse(&render(&c)).google_calendars, "family@group.calendar.google.com");
    }

    #[test]
    fn nearby_receive_defaults_off_and_round_trips() {
        assert_eq!(Config::default().nearby_receive, false);
        assert_eq!(parse("nearby_receive = 1").nearby_receive, true);
        let mut c = Config::default();
        c.nearby_receive = true;
        assert_eq!(parse(&render(&c)).nearby_receive, true);
    }

    #[test]
    fn nearby_open_folder_defaults_off_and_round_trips() {
        assert_eq!(Config::default().nearby_open_folder, false);
        assert_eq!(parse("nearby_open_folder = 1").nearby_open_folder, true);
        let mut c = Config::default();
        c.nearby_open_folder = true;
        assert_eq!(parse(&render(&c)).nearby_open_folder, true);
    }

    #[test]
    fn new_keys_parse_and_clamp() {
        let c = parse("clip_images = 0\nimage_budget_mb = 1\npower_alerts = no\ntimer_sound = off\nstart_tab = timer");
        assert!(!c.clip_images && !c.power_alerts);
        assert_eq!(c.alarm_tone, AlarmTone::Off); // legacy key still silences the alarm
        assert_eq!(c.image_budget_mb, 8);
        assert_eq!(c.start_tab, Tab::Timer);
        assert_eq!(parse("image_budget_mb = 99999").image_budget_mb, 512);
        let c = parse("notifications = yes\nfullscreen_mode = gamebar");
        assert!(c.notifications);
        assert_eq!(c.fullscreen_mode, FullscreenMode::GameBar);
        assert_eq!(parse("fullscreen_mode = hide").fullscreen_mode, FullscreenMode::Hide);
        assert_eq!(parse("fullscreen_mode = bogus").fullscreen_mode, FullscreenMode::Hide);
    }

    #[test]
    fn sound_keys_parse_and_clamp() {
        let c = parse(
            "sounds = 0\nsound_volume = 900\nsound_pack = GLASS\nui_sounds = no\n\
             sound_events = copy, notify\nalarm_tone = bell\nalarm_repeat = loop",
        );
        assert!(!c.sounds && !c.ui_sounds);
        assert_eq!(c.sound_volume, 100);
        assert_eq!(c.sound_pack, SoundPack::Glass);
        assert_eq!(c.sound_events, sev::COPY | sev::NOTIFY);
        assert_eq!(c.alarm_tone, AlarmTone::Bell);
        assert_eq!(c.alarm_repeat, AlarmRepeat::Loop);
        assert_eq!(parse("sound_events = none").sound_events, 0);
        assert_eq!(parse("alarm_repeat = 3").alarm_repeat, AlarmRepeat::Three);
        assert_eq!(parse("alarm_repeat = once").alarm_repeat, AlarmRepeat::Once);
        assert_eq!(parse("alarm_tone = nonsense").alarm_tone, AlarmTone::Chime);
        // an explicit alarm_tone line after the legacy key wins
        assert_eq!(parse("timer_sound = 0\nalarm_tone = beep").alarm_tone, AlarmTone::Beep);
    }

    #[test]
    fn chime_keys_parse_and_round_trip() {
        for m in CHIME_STEPS {
            assert_eq!(parse_chime(&render_chime(m)), m);
        }
        assert_eq!(parse("chime = 30").chime_every, 30);
        assert_eq!(parse("chime = 6H").chime_every, 360);
        for bad in ["7m", "2h", "often", "", "99999999999h", "4294967295h"] {
            assert_eq!(parse(&format!("chime = {bad}")).chime_every, 0, "{bad}");
        }
        assert_eq!(parse("chime_style = Tone").chime_style, ChimeStyle::Tone);
        let c = parse("chime_quiet_from = 99\nchime_quiet_until = x");
        assert_eq!((c.chime_quiet_from, c.chime_quiet_until), (23, 7));
    }

    #[test]
    fn shelf_keys_parse() {
        let c = parse("shelf_peek = 0\nshelf_mode = Copies\nshelf_expire = 1h");
        assert!(!c.shelf_peek);
        assert_eq!(c.shelf_mode, ShelfMode::Copies);
        assert_eq!(c.shelf_expire, ShelfExpire::Hour);
        assert_eq!(parse("shelf_expire = never").shelf_expire, ShelfExpire::Never);
        assert_eq!(parse("shelf_expire = quit").shelf_expire, ShelfExpire::OnQuit);
        assert_eq!(parse("shelf_expire = 1d").shelf_expire, ShelfExpire::Day);
        assert_eq!(parse("shelf_expire = bogus").shelf_expire, ShelfExpire::Day);
        assert_eq!(parse("shelf_mode = bogus").shelf_mode, ShelfMode::Links);
        assert_eq!(parse("start_tab = shelf").start_tab, Tab::Shelf);
        assert_eq!(parse("start_tab = home").start_tab, Tab::Home);
        let mut c = Config::default();
        c.start_tab = Tab::Home;
        assert_eq!(parse(&render(&c)).start_tab, Tab::Home);
        let d = Config::default();
        assert!(d.shelf_peek && d.shelf_mode == ShelfMode::Links && d.shelf_expire == ShelfExpire::Day);
    }

    #[test]
    fn parses_and_clamps() {
        let c = parse(
            "expand_on = CLICK\nstyle=island\nstart_tab = system\nhover_delay_ms = 99999\n\
             collapse_delay_ms = 1\nhistory_size = 5000\nalbum_art = 0\nfps_cap = 5\naccent = #FF8800\n\
             bogus = 1\n; comment\n[section]\n",
        );
        assert_eq!(c.expand_on, ExpandOn::Click);
        assert_eq!(c.style, Style::Island);
        assert_eq!(c.start_tab, Tab::System);
        assert_eq!(c.hover_delay_ms, 2000);
        assert_eq!(c.collapse_delay_ms, 100);
        assert_eq!(c.history_size, 200);
        assert!(!c.album_art);
        assert_eq!(c.fps_cap, 15);
        assert_eq!(c.accent, Some((0xFF, 0x88, 0x00)));
    }

    #[test]
    fn bad_values_keep_defaults() {
        let c = parse("history_size = lots\naccent = #12\nstart_tab = nope");
        assert_eq!(c, Config::default());
    }
}
