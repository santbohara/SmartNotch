//! The Settings tab as data: the six categories, which rows each one holds, what control each row
//! has, where the control sits and what a click on it does to the `Config`. No OS calls and no
//! drawing, so the whole thing is unit-tested; `ui.rs` paints it and `layout.rs` hit-tests it
//! from the same numbers.
//!
//! The tab has two levels: a home page with one card per category, and a category page that
//! shows that category's rows (a list, or for Peeks a grid of switches).

use crate::agenda::WeekStart;
use crate::display::{Choice, Visibility};
use crate::config::{
    gb, sev, AlarmRepeat, AlarmTone, ChimeStyle, Config, Dnd, ExpandOn, FullscreenMode, ShelfExpire, ShelfMode, SoundPack, CHIME_STEPS, MIN_TEXT_SCALE,
};
use crate::google;
use crate::weather::Units;
use crate::layout::{settings_ctl_right, Rect, Style, ROW_H, VISIBLE_ROWS};

/// Accent swatches offered in the UI (sub-control 0 is "auto", 1.. map to these).
pub const ACCENTS: [(u8, u8, u8); 6] =
    [(122, 168, 255), (48, 209, 88), (255, 159, 10), (255, 95, 160), (191, 90, 242), (255, 69, 58)];

pub const FPS_STEPS: [u32; 3] = [30, 60, 120];

/// Game-bar readouts behind the two chip rows, in chip order.
pub const GB_FRAMES: [u16; 4] = [gb::FPS, gb::LOW1, gb::LOW01, gb::FRAMETIME];
pub const GB_SYSTEM: [u16; 5] = [gb::CPU, gb::GPU, gb::RAM, gb::PING, gb::NET];

/// Event-sound chips, in chip order (same order as `sound::EVENT_SOUNDS`).
pub const EVENT_BITS: [u8; 4] = [sev::NOTIFY, sev::POWER, sev::COPY, sev::BLUETOOTH];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Id {
    ExpandOn,
    Style,
    Accent,
    AlbumArt,
    Equalizer,
    Display,
    Visibility,
    IdleClock,
    AutoPeek,
    PowerAlerts,
    Privacy,
    HideFullscreen,
    ClipImages,
    HistorySize,
    HoverDelay,
    Fps,
    AgendaPeek,
    WeatherPeek,
    AgendaLead,
    AgendaDays,
    WeekStart,
    Clock24h,
    WeatherUnits,
    UiScale,
    TextScale,
    Autostart,
    ConfigFile,
    Notifications,
    FullscreenMode,
    GameFrames,
    GameSystem,
    NetSpeed,
    VolumePeek,
    BrightnessPeek,
    LockPeek,
    BtPeek,
    PrivacyDot,
    DownloadPeek,
    WifiPeek,
    Dnd,
    SoundsOn,
    SoundVolume,
    SoundPack,
    UiSounds,
    EventSounds,
    AlarmTone,
    AlarmRepeat,
    ChimeEvery,
    ChimeStyle,
    ChimeVoice,
    ChimeHours,
    ChimeFrom,
    ChimeUntil,
    ChimePlay,
    SoundFiles,
    ShelfPeek,
    ShelfMode,
    ShelfExpire,
    NearbyPin,
    NearbyFolder,
    NearbyReceive,
    NearbyOpenFolder,
    /// One chip per calendar of the account, named from `Config::google_calendar_list`.
    Calendars,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ctl {
    Toggle,
    /// Segmented control (exactly one option selected).
    Seg(&'static [&'static str]),
    /// "Auto" plus the six accent colours.
    Swatch,
    /// `-` value `+`.
    Step,
    /// Multi-select chips (any number on).
    Chips(&'static [&'static str]),
    /// Chips named after the account's calendars (see `Id::Calendars`).
    Calendars,
    /// "Main", one chip per connected display, "All".
    Displays,
    /// Plain buttons (no selected state).
    Buttons(&'static [&'static str]),
    /// A text field: clicking the row (or the field) starts editing in place.
    Text,
}

#[derive(Clone, Copy, Debug)]
pub struct Row {
    pub id: Id,
    pub label: &'static str,
    pub ctl: Ctl,
}

pub const ROWS: [Row; 63] = [
    Row { id: Id::ExpandOn, label: "Expand on", ctl: Ctl::Seg(&["Hover", "Click"]) },
    Row { id: Id::Style, label: "Style", ctl: Ctl::Seg(&["Notch", "Island"]) },
    Row { id: Id::Accent, label: "Accent colour", ctl: Ctl::Swatch },
    Row { id: Id::AlbumArt, label: "Album art", ctl: Ctl::Toggle },
    Row { id: Id::Equalizer, label: "Equalizer bars", ctl: Ctl::Toggle },
    Row { id: Id::Display, label: "Show on display", ctl: Ctl::Displays },
    Row { id: Id::Visibility, label: "Visibility", ctl: Ctl::Seg(&["On top", "Auto-hide", "Maximized", "Behind"]) },
    Row { id: Id::IdleClock, label: "Date & time on island", ctl: Ctl::Toggle },
    Row { id: Id::AutoPeek, label: "Peek on track / copy", ctl: Ctl::Toggle },
    Row { id: Id::PowerAlerts, label: "Battery & charger alerts", ctl: Ctl::Toggle },
    Row { id: Id::ClipImages, label: "Clipboard images", ctl: Ctl::Toggle },
    Row { id: Id::Notifications, label: "Notification peeks", ctl: Ctl::Toggle },
    Row { id: Id::VolumePeek, label: "Volume peek", ctl: Ctl::Toggle },
    Row { id: Id::BrightnessPeek, label: "Brightness peek", ctl: Ctl::Toggle },
    Row { id: Id::LockPeek, label: "Caps / Num Lock peek", ctl: Ctl::Toggle },
    Row { id: Id::BtPeek, label: "Bluetooth peek", ctl: Ctl::Toggle },
    Row { id: Id::PrivacyDot, label: "Mic & camera indicator", ctl: Ctl::Toggle },
    Row { id: Id::DownloadPeek, label: "Download progress peek", ctl: Ctl::Toggle },
    Row { id: Id::WifiPeek, label: "Wi-Fi peek", ctl: Ctl::Toggle },
    Row { id: Id::Dnd, label: "Do not disturb", ctl: Ctl::Seg(&["Off", "On", "Games"]) },
    Row { id: Id::Privacy, label: "Skip password managers", ctl: Ctl::Toggle },
    Row { id: Id::HistorySize, label: "Clipboard history", ctl: Ctl::Step },
    Row { id: Id::HideFullscreen, label: "Hide in full screen", ctl: Ctl::Toggle },
    Row { id: Id::FullscreenMode, label: "Full screen behaviour", ctl: Ctl::Seg(&["Hide", "Game bar"]) },
    Row { id: Id::GameFrames, label: "Game bar: frames", ctl: Ctl::Chips(&["FPS", "1%", "0.1%", "ms"]) },
    Row { id: Id::GameSystem, label: "Game bar: system", ctl: Ctl::Chips(&["CPU", "GPU", "RAM", "Ping", "Net"]) },
    Row { id: Id::HoverDelay, label: "Hover delay", ctl: Ctl::Step },
    Row { id: Id::AgendaPeek, label: "Agenda peek", ctl: Ctl::Toggle },
    Row { id: Id::AgendaLead, label: "Agenda lead time", ctl: Ctl::Step },
    Row { id: Id::AgendaDays, label: "Agenda range", ctl: Ctl::Step },
    Row { id: Id::WeekStart, label: "Week starts on", ctl: Ctl::Seg(&["Mon", "Sun"]) },
    Row { id: Id::Clock24h, label: "Clock", ctl: Ctl::Seg(&["12 h", "24 h"]) },
    Row { id: Id::WeatherPeek, label: "Weather peek", ctl: Ctl::Toggle },
    Row { id: Id::WeatherUnits, label: "Temperature", ctl: Ctl::Seg(&["\u{b0}C", "\u{b0}F"]) },
    Row { id: Id::UiScale, label: "Island size", ctl: Ctl::Step },
    Row { id: Id::TextScale, label: "Text size", ctl: Ctl::Step },
    Row { id: Id::Fps, label: "Frame rate", ctl: Ctl::Seg(&["30", "60", "120"]) },
    Row { id: Id::NetSpeed, label: "Live network speed", ctl: Ctl::Toggle },
    Row { id: Id::Autostart, label: if cfg!(windows) { "Start with Windows" } else { "Start at login" }, ctl: Ctl::Toggle },
    Row { id: Id::ConfigFile, label: "Config file", ctl: Ctl::Buttons(&["Open", "Reload"]) },
    Row { id: Id::SoundsOn, label: "Sounds", ctl: Ctl::Toggle },
    Row { id: Id::SoundVolume, label: "Volume", ctl: Ctl::Step },
    Row { id: Id::SoundPack, label: "Sound pack", ctl: Ctl::Seg(&["Soft", "Glass", "Retro"]) },
    Row { id: Id::UiSounds, label: "UI sounds", ctl: Ctl::Toggle },
    Row { id: Id::EventSounds, label: "Event sounds", ctl: Ctl::Chips(&["Notify", "Power", "Copy", "BT"]) },
    Row { id: Id::AlarmTone, label: "Timer alarm", ctl: Ctl::Seg(&["Off", "Chime", "Beep", "Bell"]) },
    Row { id: Id::AlarmRepeat, label: "Alarm repeat", ctl: Ctl::Seg(&["Once", "3\u{d7}", "Loop"]) },
    Row { id: Id::ChimeEvery, label: "Clock chime", ctl: Ctl::Step },
    Row { id: Id::ChimeStyle, label: "Clock chime plays", ctl: Ctl::Seg(&["Voice", "Tone", "Both"]) },
    Row { id: Id::ChimeVoice, label: "Chime voice", ctl: Ctl::Seg(&["Female", "Male"]) },
    Row { id: Id::ChimeHours, label: "Chime hours", ctl: Ctl::Seg(&["12 h", "24 h"]) },
    Row { id: Id::ChimeFrom, label: "Chime quiet from", ctl: Ctl::Step },
    Row { id: Id::ChimeUntil, label: "Chime quiet until", ctl: Ctl::Step },
    Row { id: Id::ChimePlay, label: "Play chime now", ctl: Ctl::Buttons(&["Play"]) },
    Row { id: Id::SoundFiles, label: "Own sounds (.wav)", ctl: Ctl::Buttons(&["Folder", "Reload"]) },
    Row { id: Id::ShelfPeek, label: "Open shelf on file drag", ctl: Ctl::Toggle },
    Row { id: Id::ShelfMode, label: "Shelf keeps", ctl: Ctl::Seg(&["Links", "Copies"]) },
    Row { id: Id::ShelfExpire, label: "Shelf clears", ctl: Ctl::Seg(&["Never", "1 h", "1 d", "Quit"]) },
    Row { id: Id::NearbyPin, label: "Nearby PIN", ctl: Ctl::Text },
    Row { id: Id::NearbyFolder, label: "Received files", ctl: Ctl::Text },
    Row { id: Id::NearbyReceive, label: "Accept incoming files", ctl: Ctl::Toggle },
    Row { id: Id::NearbyOpenFolder, label: "Open folder when received", ctl: Ctl::Toggle },
    Row { id: Id::Calendars, label: "Calendars", ctl: Ctl::Calendars },
];

/// The row definition for an id.
pub fn row(id: Id) -> &'static Row {
    ROWS.iter().find(|r| r.id == id).unwrap_or(&ROWS[0])
}

/// Number of calendar chips on the Data page (none until the calendar list has been read).
pub fn chip_count(c: &Config) -> usize {
    c.google_calendar_list.len().min(CAL_CHIPS)
}

/// Display numbers offered as chips (more can be set in the config file or the tray menu).
pub const DISPLAY_LABELS: [&str; 6] = ["1", "2", "3", "4", "5", "6"];

/// Number of display chips between "Main" and "All".
pub fn display_count(c: &Config) -> usize {
    (c.displays as usize).min(DISPLAY_LABELS.len())
}

/// Text of chip `k` of the display row, with `n` chips in all.
pub fn display_label(k: usize, n: usize) -> &'static str {
    if k == 0 {
        "Main"
    } else if k + 1 == n {
        "All"
    } else {
        DISPLAY_LABELS[(k - 1).min(DISPLAY_LABELS.len() - 1)]
    }
}

/// The selected chip of the display row (`None`: a display that is not connected right now).
pub fn display_selected(c: &Config) -> Option<usize> {
    let n = display_count(c);
    match c.display {
        Choice::Main => Some(0),
        Choice::Nth(k) => Some(k as usize).filter(|&k| k >= 1 && k <= n),
        Choice::All => Some(n + 1),
    }
}

/// Calendar chips on the Data page: four at most, so the row still leaves room for its label.
pub const CAL_CHIPS: usize = 4;
/// Wider than the Game bar chips, since calendar names are longer.
pub const CAL_CHIP_W: f32 = 58.0;

// ------------------------------------------------------------------------------- categories

/// The six categories on the Settings home page, in display order (3 x 2 cards).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cat {
    Look,
    General,
    Peeks,
    Sounds,
    Focus,
    Data,
}

impl Cat {
    pub const ALL: [Cat; 6] = [Cat::Look, Cat::General, Cat::Peeks, Cat::Sounds, Cat::Focus, Cat::Data];

    pub fn from_index(i: usize) -> Cat {
        Self::ALL[i.min(Self::ALL.len() - 1)]
    }

    pub fn title(self) -> &'static str {
        match self {
            Cat::Look => "Look & feel",
            Cat::General => "General",
            Cat::Peeks => "Peeks",
            Cat::Sounds => "Sounds",
            Cat::Focus => "Focus & games",
            Cat::Data => "Data",
        }
    }

    /// Peeks are all switches: they are drawn as a compact grid instead of a list.
    pub fn is_grid(self) -> bool {
        self == Cat::Peeks
    }
}

/// Short label for a switch in the Peeks grid.
pub fn grid_label(id: Id) -> &'static str {
    match id {
        Id::AutoPeek => "Track / copy",
        Id::PowerAlerts => "Battery",
        Id::Notifications => "Notifications",
        Id::VolumePeek => "Volume",
        Id::BrightnessPeek => "Brightness",
        Id::LockPeek => "Caps / Num Lock",
        Id::BtPeek => "Bluetooth",
        Id::PrivacyDot => "Mic & camera",
        Id::DownloadPeek => "Downloads",
        Id::WifiPeek => "Wi-Fi",
        Id::ShelfPeek => "Drag to shelf",
        _ => row(id).label,
    }
}

pub const MAX_PAGE_ROWS: usize = 15;

/// The rows currently shown on a category page (some depend on other settings).
#[derive(Clone, Copy, Debug)]
pub struct RowList {
    ids: [Id; MAX_PAGE_ROWS],
    n: usize,
}

impl RowList {
    fn from(list: &[Id]) -> RowList {
        let mut ids = [Id::ExpandOn; MAX_PAGE_ROWS];
        let n = list.len().min(MAX_PAGE_ROWS);
        ids[..n].copy_from_slice(&list[..n]);
        RowList { ids, n }
    }
    pub fn as_slice(&self) -> &[Id] {
        &self.ids[..self.n]
    }
    pub fn len(&self) -> usize {
        self.n
    }
}

/// Rows of a category. Sounds shows only the master switch while sounds are off and the clock
/// chime's details only while it is on, and Focus shows
/// the game-bar chips only while "Full screen behaviour" is "Game bar".
pub fn rows_of(cat: Cat, c: &Config) -> RowList {
    match cat {
        Cat::Look => RowList::from(&[
            Id::Style,
            Id::Display,
            Id::Visibility,
            Id::IdleClock,
            Id::UiScale,
            Id::TextScale,
            Id::Accent,
            Id::AlbumArt,
            Id::Equalizer,
        ]),
        Cat::General => RowList::from(&[
            Id::ExpandOn,
            Id::HoverDelay,
            Id::Fps,
            Id::AgendaPeek,
            Id::AgendaLead,
            Id::AgendaDays,
            Id::WeekStart,
            Id::Clock24h,
            Id::WeatherPeek,
            Id::WeatherUnits,
            Id::Autostart,
            Id::ConfigFile,
        ]),
        Cat::Peeks => RowList::from(&[
            Id::AutoPeek,
            Id::PowerAlerts,
            Id::Notifications,
            Id::VolumePeek,
            Id::BrightnessPeek,
            Id::LockPeek,
            Id::BtPeek,
            Id::PrivacyDot,
            Id::DownloadPeek,
            Id::WifiPeek,
            Id::ShelfPeek,
        ]),
        Cat::Sounds => {
            if c.sounds {
                let mut ids = vec![
                    Id::SoundsOn,
                    Id::SoundVolume,
                    Id::SoundPack,
                    Id::UiSounds,
                    Id::EventSounds,
                    Id::AlarmTone,
                    Id::AlarmRepeat,
                    Id::ChimeEvery,
                ];
                if c.chime_every != 0 {
                    ids.extend([Id::ChimeStyle, Id::ChimeVoice, Id::ChimeHours, Id::ChimeFrom, Id::ChimeUntil, Id::ChimePlay]);
                }
                ids.push(Id::SoundFiles);
                RowList::from(&ids)
            } else {
                RowList::from(&[Id::SoundsOn])
            }
        }
        Cat::Focus => {
            if c.fullscreen_mode == FullscreenMode::GameBar {
                RowList::from(&[Id::Dnd, Id::HideFullscreen, Id::FullscreenMode, Id::GameFrames, Id::GameSystem])
            } else {
                RowList::from(&[Id::Dnd, Id::HideFullscreen, Id::FullscreenMode])
            }
        }
        Cat::Data => {
            let mut ids = vec![Id::NearbyPin, Id::NearbyFolder, Id::NearbyReceive, Id::NearbyOpenFolder];
            if !c.google_calendar_list.is_empty() {
                ids.push(Id::Calendars);
            }
            ids.extend([Id::ClipImages, Id::Privacy, Id::HistorySize, Id::NetSpeed, Id::ShelfMode, Id::ShelfExpire]);
            RowList::from(&ids)
        }
    }
}

/// One-line live summary on a category card.
pub fn summary(cat: Cat, c: &Config) -> String {
    match cat {
        Cat::Look => format!(
            "{} \u{b7} {}",
            if c.style == Style::Island { "Island" } else { "Notch" },
            if c.accent.is_some() { "custom" } else { "auto" }
        ),
        Cat::General => format!(
            "{} \u{b7} {} fps",
            if c.expand_on == ExpandOn::Click { "Click" } else { "Hover" },
            c.fps_cap
        ),
        Cat::Peeks => {
            let on = rows_of(Cat::Peeks, c).as_slice().iter().filter(|&&id| toggle_cfg(id, c)).count();
            format!("{on} of {} on", rows_of(Cat::Peeks, c).len())
        }
        Cat::Sounds => {
            if c.sounds {
                let pack = match c.sound_pack {
                    SoundPack::Soft => "Soft",
                    SoundPack::Glass => "Glass",
                    SoundPack::Retro => "Retro",
                };
                format!("{pack} \u{b7} {}", volume_text(c))
            } else {
                "Off".to_string()
            }
        }
        Cat::Focus => format!(
            "DND {} \u{b7} {}",
            match c.dnd {
                Dnd::Off => "off",
                Dnd::On => "on",
                Dnd::Games => "games",
            },
            if c.fullscreen_mode == FullscreenMode::GameBar { "bar" } else { "hide" }
        ),
        Cat::Data => format!("{} clips \u{b7} {}", c.history_size, if c.clip_images { "images" } else { "text" }),
    }
}

/// What the Settings tab currently shows: the home page (`cat` = None) or a category.
#[derive(Clone, Debug)]
pub struct Page {
    pub cat: Option<Cat>,
    pub rows: RowList,
    /// Calendar chips shown on this page (Data only).
    pub chips: usize,
    /// Chips of the display row: "Main", the connected displays, "All".
    pub display_chips: usize,
    /// Rows across every category matching the home page's search field, in display order.
    /// Empty unless `cat` is `None` and a query was given to `Page::new_with_search`.
    pub search_hits: Vec<SearchHit>,
}

impl Page {
    pub fn new(cat: Option<Cat>, c: &Config) -> Page {
        Self::new_with_search(cat, c, "")
    }

    /// Like `new`, but also runs the home page's search field against every category (`query` is
    /// ignored unless `cat` is `None`).
    pub fn new_with_search(cat: Option<Cat>, c: &Config, query: &str) -> Page {
        Page {
            cat,
            rows: cat.map_or(RowList::from(&[]), |k| rows_of(k, c)),
            chips: if cat == Some(Cat::Data) { chip_count(c) } else { 0 },
            display_chips: display_count(c) + 2,
            search_hits: if cat.is_none() { search(query, c) } else { Vec::new() },
        }
    }

    pub fn is_grid(&self) -> bool {
        self.cat.is_some_and(Cat::is_grid)
    }

    /// The chip count `sub_rects_with` needs for a control of this kind.
    pub fn chips_for(&self, ctl: Ctl) -> usize {
        if ctl == Ctl::Displays {
            self.display_chips
        } else {
            self.chips
        }
    }

    /// How far a list page can scroll, in rows (home page and grid never scroll).
    pub fn max_scroll(&self) -> f32 {
        match self.cat {
            Some(k) if !k.is_grid() => self.rows.len().saturating_sub(VISIBLE_ROWS) as f32,
            _ => 0.0,
        }
    }
}

// ------------------------------------------------------------------------------------ geometry

pub const CARD_W: f32 = 132.0;
/// Shrunk from the content area's natural two-row height to leave room for the search field
/// above the cards (see `home_content`).
pub const CARD_H: f32 = 38.0;
const CARD_GAP_X: f32 = 10.0;
const CARD_GAP_Y: f32 = 8.0;

/// Category card `i` (3 per row) on the home page. Pass `home_content(content)`, not `content`
/// directly - the cards sit below the search field, not flush with the top of the tab.
pub fn card_rect(content: Rect, i: usize) -> Rect {
    let (col, line) = ((i % 3) as f32, (i / 3) as f32);
    Rect::new(content.x + col * (CARD_W + CARD_GAP_X), content.y + line * (CARD_H + CARD_GAP_Y), CARD_W, CARD_H)
}

/// Height of the search field at the top of the Settings home page, and the gap before whatever
/// sits below it. Must match `layout::Geo::search`, whose rect this field reuses.
pub const HOME_SEARCH_H: f32 = 24.0;
pub const HOME_SEARCH_GAP: f32 = 4.0;

/// The home page's content area below the search field: category cards normally, or up to
/// `MAX_SEARCH_RESULTS` matching rows while a query is typed.
pub fn home_content(content: Rect) -> Rect {
    let y = content.y + HOME_SEARCH_H + HOME_SEARCH_GAP;
    Rect::new(content.x, y, content.w, content.bottom() - y)
}

/// There is no second scroll area under the home page's search field, so results beyond this
/// many are simply not shown.
pub const MAX_SEARCH_RESULTS: usize = 3;

/// Row `i` of the search results list (`i < MAX_SEARCH_RESULTS`).
pub fn search_result_rect(content: Rect, i: usize) -> Rect {
    let c = home_content(content);
    Rect::new(c.x, c.y + i as f32 * ROW_H, c.w, ROW_H)
}

pub const CHIP_W_GRID: f32 = 134.0;
pub const CHIP_H_GRID: f32 = 25.0;
const GRID_GAP_X: f32 = 7.0;
const GRID_GAP_Y: f32 = 4.0;

/// Switch `i` (3 per row) of the Peeks grid.
pub fn grid_rect(content: Rect, i: usize) -> Rect {
    let (col, line) = ((i % 3) as f32, (i / 3) as f32);
    Rect::new(
        content.x + col * (CHIP_W_GRID + GRID_GAP_X),
        content.y + line * (CHIP_H_GRID + GRID_GAP_Y),
        CHIP_W_GRID,
        CHIP_H_GRID,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageHit {
    /// A category card on the home page.
    Cat(usize),
    /// (position in `Page::rows`, sub-control).
    Row(usize, usize),
    /// A row in the home page's search results list (position in `Page::search_hits`).
    Result(usize),
}

/// What is under (x, y) on the Settings page. `scroll` is the list scroll in rows.
pub fn page_hit(page: &Page, content: Rect, scroll: f32, x: f32, y: f32) -> Option<PageHit> {
    if !content.contains(x, y) {
        return None;
    }
    match page.cat {
        None if !page.search_hits.is_empty() => (0..page.search_hits.len().min(MAX_SEARCH_RESULTS))
            .find(|&i| search_result_rect(content, i).contains(x, y))
            .map(PageHit::Result),
        None => (0..Cat::ALL.len()).find(|&i| card_rect(home_content(content), i).contains(x, y)).map(PageHit::Cat),
        Some(k) if k.is_grid() => {
            (0..page.rows.len()).find(|&i| grid_rect(content, i).contains(x, y)).map(|i| PageHit::Row(i, 0))
        }
        Some(_) => {
            let idx = (scroll + (y - content.y) / ROW_H).floor();
            if idx < 0.0 {
                return None;
            }
            let i = idx as usize;
            let id = *page.rows.as_slice().get(i)?;
            let row_y = content.y + (i as f32 - scroll) * ROW_H;
            hit(row(id), page.chips_for(row(id).ctl), settings_ctl_right(content), row_y, x, y).map(|s| PageHit::Row(i, s))
        }
    }
}

const CTL_H: f32 = 20.0;
const CHIP_W: f32 = 42.0;

fn seg_w(labels: &[&str]) -> f32 {
    if labels.iter().all(|l| l.chars().count() <= 3) {
        38.0
    } else if labels.iter().any(|l| l.chars().count() > 8) {
        64.0
    } else {
        56.0
    }
}

/// Rectangles of a row's sub-controls, for controls whose right edge is `right` and whose row
/// starts at `y`. Returns the rectangles and how many are used.
pub fn sub_rects(ctl: Ctl, right: f32, y: f32) -> ([Rect; 8], usize) {
    sub_rects_with(ctl, 0, right, y)
}

/// Like `sub_rects`, with `chips` calendar chips for `Ctl::Calendars` (the other controls ignore it).
pub fn sub_rects_with(ctl: Ctl, chips: usize, right: f32, y: f32) -> ([Rect; 8], usize) {
    let mut out = [Rect::default(); 8];
    let ty = y + (ROW_H - CTL_H) * 0.5;
    let n = match ctl {
        Ctl::Calendars => {
            let n = chips.min(CAL_CHIPS);
            let x0 = right - CAL_CHIP_W * n as f32;
            for i in 0..n {
                out[i] = Rect::new(x0 + i as f32 * CAL_CHIP_W, ty, CAL_CHIP_W, CTL_H);
            }
            n
        }
        Ctl::Toggle => {
            out[0] = Rect::new(right - 36.0, ty, 36.0, CTL_H);
            1
        }
        Ctl::Displays => {
            let n = chips.clamp(2, 8);
            let w = (240.0 / n as f32).min(44.0);
            let x0 = right - w * n as f32;
            for i in 0..n {
                out[i] = Rect::new(x0 + i as f32 * w, ty, w, CTL_H);
            }
            n
        }
        Ctl::Seg(labels) => {
            let w = seg_w(labels);
            let x0 = right - w * labels.len() as f32;
            for i in 0..labels.len().min(8) {
                out[i] = Rect::new(x0 + i as f32 * w, ty, w, CTL_H);
            }
            labels.len().min(8)
        }
        Ctl::Chips(labels) => {
            let n = labels.len().min(8);
            let x0 = right - CHIP_W * n as f32;
            for i in 0..n {
                out[i] = Rect::new(x0 + i as f32 * CHIP_W, ty, CHIP_W, CTL_H);
            }
            n
        }
        Ctl::Swatch => {
            // Auto + six colours, 20 px pitch.
            let x0 = right - 7.0 * 20.0;
            for i in 0..7 {
                out[i] = Rect::new(x0 + i as f32 * 20.0, ty, 20.0, CTL_H);
            }
            7
        }
        Ctl::Step => {
            out[0] = Rect::new(right - 24.0 - 48.0 - 24.0, ty, 24.0, CTL_H);
            out[1] = Rect::new(right - 24.0, ty, 24.0, CTL_H);
            2
        }
        Ctl::Buttons(labels) => {
            let n = labels.len().min(8);
            let (w, gap) = (60.0, 6.0);
            let x0 = right - (w * n as f32 + gap * (n as f32 - 1.0));
            for i in 0..n {
                out[i] = Rect::new(x0 + i as f32 * (w + gap), ty, w, CTL_H);
            }
            n
        }
        Ctl::Text => {
            out[0] = Rect::new(right - 150.0, ty, 150.0, CTL_H);
            1
        }
    };
    (out, n)
}

/// Which sub-control of `row` is under (x, y)? Toggles react on the whole row.
pub fn hit(row: &Row, chips: usize, right: f32, row_y: f32, x: f32, y: f32) -> Option<usize> {
    let (rects, n) = sub_rects_with(row.ctl, chips, right, row_y);
    for (i, r) in rects.iter().take(n).enumerate() {
        if r.inflate_xy(1.0, 3.0).contains(x, y) {
            return Some(i);
        }
    }
    if matches!(row.ctl, Ctl::Toggle | Ctl::Text) && y >= row_y && y < row_y + ROW_H {
        return Some(0);
    }
    None
}

// --------------------------------------------------------------------------------------- state

/// Read-only state the rows need besides the config.
#[derive(Clone, Copy, Debug)]
pub struct View<'a> {
    pub cfg: &'a Config,
    pub autostart: bool,
}

fn toggle_cfg(id: Id, c: &Config) -> bool {
    match id {
        Id::AlbumArt => c.album_art,
        Id::Equalizer => c.equalizer,
        Id::IdleClock => c.idle_clock,
        Id::AutoPeek => c.auto_peek,
        Id::PowerAlerts => c.power_alerts,
        Id::ClipImages => c.clip_images,
        Id::Privacy => c.privacy_filter,
        Id::HideFullscreen => c.hide_fullscreen,
        Id::Notifications => c.notifications,
        Id::NetSpeed => c.net_speed,
        Id::VolumePeek => c.volume_peek,
        Id::BrightnessPeek => c.brightness_peek,
        Id::LockPeek => c.lock_peek,
        Id::BtPeek => c.bt_peek,
        Id::PrivacyDot => c.privacy_dot,
        Id::AgendaPeek => c.agenda_peek,
        Id::WeatherPeek => c.weather_peek,
        Id::DownloadPeek => c.download_peek,
        Id::WifiPeek => c.wifi_peek,
        Id::ShelfPeek => c.shelf_peek,
        Id::SoundsOn => c.sounds,
        Id::UiSounds => c.ui_sounds,
        Id::NearbyReceive => c.nearby_receive,
        Id::NearbyOpenFolder => c.nearby_open_folder,
        _ => false,
    }
}

pub fn toggle_on(id: Id, v: &View) -> bool {
    if id == Id::Autostart {
        v.autostart
    } else {
        toggle_cfg(id, v.cfg)
    }
}

/// Selected option of a segmented control.
pub fn seg_selected(id: Id, c: &Config) -> Option<usize> {
    match id {
        Id::ExpandOn => Some((c.expand_on == ExpandOn::Click) as usize),
        Id::Style => Some((c.style == Style::Island) as usize),
        Id::Visibility => Visibility::ALL.iter().position(|&v| v == c.visibility),
        Id::Fps => FPS_STEPS.iter().position(|&f| f == c.fps_cap),
        Id::WeatherUnits => Some((c.weather_units == Units::Fahrenheit) as usize),
        Id::WeekStart => Some((c.week_start == WeekStart::Sunday) as usize),
        Id::Clock24h => Some(c.clock_24h as usize),
        Id::ChimeHours => Some(c.chime_24h as usize),
        Id::ChimeVoice => Some(c.chime_male as usize),
        Id::FullscreenMode => Some((c.fullscreen_mode == FullscreenMode::GameBar) as usize),
        Id::Dnd => Some(match c.dnd {
            Dnd::Off => 0,
            Dnd::On => 1,
            Dnd::Games => 2,
        }),
        Id::SoundPack => Some(match c.sound_pack {
            SoundPack::Soft => 0,
            SoundPack::Glass => 1,
            SoundPack::Retro => 2,
        }),
        Id::AlarmTone => Some(match c.alarm_tone {
            AlarmTone::Off => 0,
            AlarmTone::Chime => 1,
            AlarmTone::Beep => 2,
            AlarmTone::Bell => 3,
        }),
        Id::ShelfMode => Some((c.shelf_mode == ShelfMode::Copies) as usize),
        Id::ShelfExpire => Some(match c.shelf_expire {
            ShelfExpire::Never => 0,
            ShelfExpire::Hour => 1,
            ShelfExpire::Day => 2,
            ShelfExpire::OnQuit => 3,
        }),
        Id::AlarmRepeat => Some(match c.alarm_repeat {
            AlarmRepeat::Once => 0,
            AlarmRepeat::Three => 1,
            AlarmRepeat::Loop => 2,
        }),
        Id::ChimeStyle => Some(match c.chime_style {
            ChimeStyle::Voice => 0,
            ChimeStyle::Tone => 1,
            ChimeStyle::Both => 2,
        }),
        _ => None,
    }
}

fn chip_bits(id: Id) -> &'static [u16] {
    match id {
        Id::GameFrames => &GB_FRAMES,
        Id::GameSystem => &GB_SYSTEM,
        _ => &[],
    }
}

/// Is chip `k` of row `id` switched on?
pub fn chip_on(id: Id, c: &Config, k: usize) -> bool {
    if id == Id::Calendars {
        return c.google_calendar_list.get(k).is_some_and(|(id, _)| google::calendar_selected(&c.google_calendars, id));
    }
    if id == Id::EventSounds {
        return EVENT_BITS.get(k).is_some_and(|b| c.sound_events & b != 0);
    }
    chip_bits(id).get(k).is_some_and(|b| c.game_items & b != 0)
}

/// Selected swatch: 0 = auto, 1.. = `ACCENTS`, `None` = a custom colour from the file.
pub fn swatch_selected(c: &Config) -> Option<usize> {
    match c.accent {
        None => Some(0),
        Some(a) => ACCENTS.iter().position(|&x| x == a).map(|i| i + 1),
    }
}

/// Raw value of a text row, as the editor starts with it.
pub fn text_value(id: Id, c: &Config) -> String {
    match id {
        Id::NearbyPin => c.nearby_pin.clone(),
        Id::NearbyFolder => c.nearby_folder.clone(),
        _ => String::new(),
    }
}

/// What an empty text row shows: it is a valid value, not a missing one.
pub fn text_hint(id: Id) -> &'static str {
    match id {
        Id::NearbyPin => "open",
        Id::NearbyFolder => "Downloads\\Notch Island",
        _ => "",
    }
}

/// Characters a text row accepts while typing.
pub fn text_accepts(id: Id, c: char) -> bool {
    match id {
        Id::NearbyPin => c.is_ascii_digit(),
        Id::NearbyFolder => !c.is_control(),
        _ => false,
    }
}

/// Longest value a text row holds.
pub fn text_max(id: Id) -> usize {
    match id {
        Id::NearbyPin => 12,
        Id::NearbyFolder => 260,
        _ => 0,
    }
}

/// What a text row stores after editing: digits only for the PIN, a trimmed path otherwise.
pub fn text_store(id: Id, s: &str) -> String {
    match id {
        Id::NearbyPin => s.chars().filter(|c| c.is_ascii_digit()).take(12).collect(),
        Id::NearbyFolder => s.trim().chars().take(260).collect(),
        _ => s.to_string(),
    }
}

/// The sound volume. Zero silences everything, the timer alarm included, so it is spelled out.
fn volume_text(c: &Config) -> String {
    if c.sound_volume == 0 {
        "Muted".to_string()
    } else {
        format!("{}%", c.sound_volume)
    }
}

/// A full hour in the clock's own form: "22:00" or "10 PM".
fn hour_text(hour: u32, c: &Config) -> String {
    if c.clock_24h {
        format!("{hour:02}:00")
    } else {
        format!("{} {}", if hour % 12 == 0 { 12 } else { hour % 12 }, if hour < 12 { "AM" } else { "PM" })
    }
}

pub fn step_text(id: Id, c: &Config) -> String {
    match id {
        Id::HistorySize => c.history_size.to_string(),
        Id::HoverDelay => format!("{} ms", c.hover_delay_ms),
        Id::SoundVolume => volume_text(c),
        Id::ChimeEvery => match c.chime_every {
            0 => "Off".to_string(),
            m if m % 60 == 0 => format!("{} h", m / 60),
            m => format!("{m} min"),
        },
        Id::ChimeFrom => hour_text(c.chime_quiet_from, c),
        Id::ChimeUntil => hour_text(c.chime_quiet_until, c),
        Id::UiScale => format!("{}%", c.ui_scale),
        Id::AgendaLead => format!("{} min", c.agenda_lead_min),
        Id::AgendaDays => format!("{} days", c.agenda_days),
        Id::TextScale => format!("{}%", c.text_scale),
        _ => String::new(),
    }
}

/// The row's current value, in the same words a person would use for it - "on", "Click", "60
/// fps". Used only to widen what the Settings search field can match; it is not shown anywhere.
pub fn row_summary(id: Id, c: &Config) -> String {
    match row(id).ctl {
        Ctl::Toggle => if toggle_cfg(id, c) { "on" } else { "off" }.to_string(),
        Ctl::Seg(labels) => seg_selected(id, c).and_then(|i| labels.get(i)).map(|s| s.to_string()).unwrap_or_default(),
        Ctl::Swatch => match swatch_selected(c) {
            Some(0) => "auto".to_string(),
            Some(_) | None => "custom".to_string(),
        },
        Ctl::Step => step_text(id, c),
        Ctl::Text => text_value(id, c),
        Ctl::Buttons(labels) => labels.join(" "),
        Ctl::Chips(labels) => {
            (0..labels.len()).filter(|&k| chip_on(id, c, k)).filter_map(|k| labels.get(k).copied()).collect::<Vec<_>>().join(" ")
        }
        Ctl::Calendars => (0..chip_count(c))
            .filter(|&k| chip_on(id, c, k))
            .filter_map(|k| c.google_calendar_list.get(k))
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        Ctl::Displays => c.display.render(),
    }
}

/// A row that matched the Settings home page's search field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub cat: Cat,
    /// Position in that category's own row list (`rows_of(cat, c)`), for scrolling to it.
    pub index: usize,
    pub id: Id,
}

/// Rows across every category whose label or current value match every (whitespace-separated)
/// word of `query`, case-insensitively. An empty or all-whitespace query matches nothing.
pub fn search(query: &str, c: &Config) -> Vec<SearchHit> {
    let words: Vec<String> = query.split_whitespace().map(|w| w.to_ascii_lowercase()).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for cat in Cat::ALL {
        for (index, &id) in rows_of(cat, c).as_slice().iter().enumerate() {
            let hay = format!("{} {}", row(id).label, row_summary(id, c)).to_ascii_lowercase();
            if words.iter().all(|w| hay.contains(w.as_str())) {
                out.push(SearchHit { cat, index, id });
            }
        }
    }
    out
}

/// What the application has to do besides updating the config it passed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// The config changed: apply and save it.
    Changed,
    Autostart(bool),
    OpenConfig,
    /// Open the folder for your own `.wav` files (created on demand).
    OpenSounds,
    /// Play the clock chime for the current time.
    PlayChime,
    Reload,
}

pub(crate) fn step(v: i64, dir: i64, by: i64, lo: i64, hi: i64) -> i64 {
    // Snap to the grid first, so a hand-edited 33 steps to 40, not 43.
    let snapped = if dir > 0 { (v / by + 1) * by } else { ((v + by - 1) / by - 1) * by };
    snapped.clamp(lo, hi)
}

/// Apply a click on `sub` of row `id` to `c`.
pub fn apply(c: &mut Config, autostart: bool, id: Id, sub: usize) -> Action {
    let before = c.clone();
    match id {
        Id::ExpandOn => c.expand_on = if sub == 1 { ExpandOn::Click } else { ExpandOn::Hover },
        Id::Style => c.style = if sub == 1 { Style::Island } else { Style::Notch },
        Id::Accent => c.accent = if sub == 0 { None } else { ACCENTS.get(sub - 1).copied().or(c.accent) },
        Id::AlbumArt => c.album_art = !c.album_art,
        Id::Equalizer => c.equalizer = !c.equalizer,
        Id::IdleClock => c.idle_clock = !c.idle_clock,
        Id::Visibility => c.visibility = Visibility::ALL.get(sub).copied().unwrap_or(c.visibility),
        Id::Display => {
            let n = display_count(c);
            c.display = match sub {
                0 => Choice::Main,
                k if k <= n => Choice::Nth(k as u8),
                _ => Choice::All,
            }
        }
        Id::AutoPeek => c.auto_peek = !c.auto_peek,
        Id::PowerAlerts => c.power_alerts = !c.power_alerts,
        Id::ClipImages => c.clip_images = !c.clip_images,
        Id::Notifications => c.notifications = !c.notifications,
        Id::NetSpeed => c.net_speed = !c.net_speed,
        Id::VolumePeek => c.volume_peek = !c.volume_peek,
        Id::BrightnessPeek => c.brightness_peek = !c.brightness_peek,
        Id::LockPeek => c.lock_peek = !c.lock_peek,
        Id::BtPeek => c.bt_peek = !c.bt_peek,
        Id::PrivacyDot => c.privacy_dot = !c.privacy_dot,
        Id::AgendaPeek => c.agenda_peek = !c.agenda_peek,
        Id::WeatherPeek => c.weather_peek = !c.weather_peek,
        Id::DownloadPeek => c.download_peek = !c.download_peek,
        Id::WifiPeek => c.wifi_peek = !c.wifi_peek,
        Id::ShelfPeek => c.shelf_peek = !c.shelf_peek,
        Id::NearbyReceive => c.nearby_receive = !c.nearby_receive,
        Id::NearbyOpenFolder => c.nearby_open_folder = !c.nearby_open_folder,
        Id::Calendars => {
            if let Some((id, _)) = c.google_calendar_list.get(sub).cloned() {
                c.google_calendars = google::toggle_calendar(&c.google_calendars, &id);
            }
        }
        Id::ShelfMode => c.shelf_mode = if sub == 1 { ShelfMode::Copies } else { ShelfMode::Links },
        Id::ShelfExpire => {
            c.shelf_expire = match sub {
                0 => ShelfExpire::Never,
                1 => ShelfExpire::Hour,
                3 => ShelfExpire::OnQuit,
                _ => ShelfExpire::Day,
            }
        }
        Id::Dnd => {
            c.dnd = match sub {
                1 => Dnd::On,
                2 => Dnd::Games,
                _ => Dnd::Off,
            }
        }
        Id::GameFrames | Id::GameSystem => {
            if let Some(b) = chip_bits(id).get(sub) {
                c.game_items ^= b;
            }
        }
        Id::Privacy => c.privacy_filter = !c.privacy_filter,
        Id::HideFullscreen => c.hide_fullscreen = !c.hide_fullscreen,
        Id::FullscreenMode => c.fullscreen_mode = if sub == 1 { FullscreenMode::GameBar } else { FullscreenMode::Hide },
        Id::HistorySize => {
            let d = if sub == 0 { -1 } else { 1 };
            c.history_size = step(c.history_size as i64, d, 10, 10, 100) as usize;
        }
        Id::HoverDelay => {
            let d = if sub == 0 { -1 } else { 1 };
            c.hover_delay_ms = step(c.hover_delay_ms as i64, d, 20, 0, 400) as u32;
        }
        Id::Fps => {
            if let Some(&f) = FPS_STEPS.get(sub) {
                c.fps_cap = f;
            }
        }
        Id::AgendaLead => {
            let d = if sub == 0 { -1 } else { 1 };
            c.agenda_lead_min = step(c.agenda_lead_min as i64, d, 5, 5, 120) as u32;
        }
        Id::WeatherUnits => c.weather_units = if sub == 1 { Units::Fahrenheit } else { Units::Celsius },
        Id::AgendaDays => {
            let d = if sub == 0 { -1 } else { 1 };
            c.agenda_days = step(c.agenda_days as i64, d, 7, 7, 60) as u32;
        }
        Id::WeekStart => c.week_start = if sub == 1 { WeekStart::Sunday } else { WeekStart::Monday },
        Id::Clock24h => c.clock_24h = sub == 1,
        Id::ChimeHours => c.chime_24h = sub == 1,
        Id::ChimeVoice => c.chime_male = sub == 1,
        Id::UiScale => {
            let d = if sub == 0 { -1 } else { 1 };
            c.ui_scale = step(c.ui_scale as i64, d, 5, 80, 150) as u32;
        }
        Id::TextScale => {
            let d = if sub == 0 { -1 } else { 1 };
            c.text_scale = step(c.text_scale as i64, d, 5, MIN_TEXT_SCALE as i64, 150) as u32;
        }
        Id::SoundsOn => c.sounds = !c.sounds,
        Id::SoundVolume => {
            let d = if sub == 0 { -1 } else { 1 };
            c.sound_volume = step(c.sound_volume as i64, d, 10, 0, 100) as u32;
        }
        Id::SoundPack => {
            c.sound_pack = match sub {
                1 => SoundPack::Glass,
                2 => SoundPack::Retro,
                _ => SoundPack::Soft,
            }
        }
        Id::UiSounds => c.ui_sounds = !c.ui_sounds,
        Id::EventSounds => {
            if let Some(b) = EVENT_BITS.get(sub) {
                c.sound_events ^= b;
            }
        }
        Id::AlarmTone => {
            c.alarm_tone = match sub {
                1 => AlarmTone::Chime,
                2 => AlarmTone::Beep,
                3 => AlarmTone::Bell,
                _ => AlarmTone::Off,
            }
        }
        Id::AlarmRepeat => {
            c.alarm_repeat = match sub {
                0 => AlarmRepeat::Once,
                2 => AlarmRepeat::Loop,
                _ => AlarmRepeat::Three,
            }
        }
        Id::ChimeEvery => {
            let i = CHIME_STEPS.iter().position(|&m| m == c.chime_every).unwrap_or(0);
            let next = if sub == 0 { i.saturating_sub(1) } else { (i + 1).min(CHIME_STEPS.len() - 1) };
            c.chime_every = CHIME_STEPS[next];
        }
        Id::ChimeStyle => {
            c.chime_style = match sub {
                1 => ChimeStyle::Tone,
                2 => ChimeStyle::Both,
                _ => ChimeStyle::Voice,
            }
        }
        // Hours wrap around midnight.
        Id::ChimeFrom => c.chime_quiet_from = (c.chime_quiet_from + if sub == 0 { 23 } else { 1 }) % 24,
        Id::ChimeUntil => c.chime_quiet_until = (c.chime_quiet_until + if sub == 0 { 23 } else { 1 }) % 24,
        Id::Autostart => return Action::Autostart(!autostart),
        Id::ConfigFile => return if sub == 0 { Action::OpenConfig } else { Action::Reload },
        Id::ChimePlay => return Action::PlayChime,
        Id::SoundFiles => return if sub == 0 { Action::OpenSounds } else { Action::Reload },
        // Text rows are edited in the island itself; the app stores the typed value.
        Id::NearbyPin | Id::NearbyFolder => {}
    }
    if *c != before {
        Action::Changed
    } else {
        Action::Nothing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{geo, Style as LStyle};

    #[test]
    fn display_chips_map_to_choices_and_back() {
        let mut c = Config { displays: 2, ..Config::default() };
        assert_eq!(Page::new(Some(Cat::Look), &c).display_chips, 4);
        for (sub, want) in [(0, Choice::Main), (1, Choice::Nth(1)), (2, Choice::Nth(2)), (3, Choice::All)] {
            apply(&mut c, false, Id::Display, sub);
            assert_eq!(c.display, want);
            assert_eq!(display_selected(&c), Some(sub));
        }
        assert_eq!((display_label(0, 4), display_label(2, 4), display_label(3, 4)), ("Main", "2", "All"));
        // a display that was unplugged selects nothing
        c.display = Choice::Nth(3);
        assert_eq!(display_selected(&c), None);
    }

    /// Switches that fit the Peeks grid, which does not scroll.
    const GRID_CELLS: usize = 12;

    fn all_on() -> Config {
        Config { sounds: true, chime_every: 60, fullscreen_mode: FullscreenMode::GameBar, ..Config::default() }
    }

    #[test]
    fn every_row_has_rects_inside_the_row() {
        let right = 400.0;
        for row in ROWS.iter() {
            let (rects, n) = sub_rects_with(row.ctl, CAL_CHIPS, right, 100.0);
            assert!(n >= 1);
            for r in rects.iter().take(n) {
                assert!(r.right() <= right + 0.01, "{:?}", row.id);
                assert!(r.y >= 100.0 && r.bottom() <= 100.0 + ROW_H);
            }
            for w in rects[..n].windows(2) {
                assert!(w[0].right() <= w[1].x + 0.01, "{:?} overlaps", row.id);
            }
        }
    }

    #[test]
    fn labels_leave_room_for_controls() {
        // Row content is 416 wide; the widest control block must leave 150 px for the label.
        let right = 416.0 - 8.0;
        for row in ROWS.iter() {
            let (rects, n) = sub_rects_with(row.ctl, CAL_CHIPS, right, 0.0);
            assert!(rects[0].x > 150.0, "{:?} control starts at {}", row.id, rects[0].x);
            assert!(n <= 8);
        }
    }

    #[test]
    fn row_ids_are_unique_and_found() {
        for (i, a) in ROWS.iter().enumerate() {
            assert_eq!(row(a.id).id, a.id);
            for b in ROWS.iter().skip(i + 1) {
                assert_ne!(a.id, b.id);
            }
        }
    }

    #[test]
    fn every_row_lives_in_exactly_one_category() {
        let mut c = all_on();
        c.google_calendar_list = vec![("primary".into(), "Lander".into())];
        let mut seen: Vec<Id> = Vec::new();
        for cat in Cat::ALL {
            let list = rows_of(cat, &c);
            assert!(list.len() >= 1 && list.len() <= MAX_PAGE_ROWS, "{cat:?}");
            for &id in list.as_slice() {
                assert!(!seen.contains(&id), "{id:?} appears twice");
                seen.push(id);
            }
        }
        for r in ROWS.iter() {
            assert!(seen.contains(&r.id), "{:?} is in no category", r.id);
        }
        assert_eq!(seen.len(), ROWS.len());
    }

    #[test]
    fn pages_stay_small_and_hidden_rows_follow_their_switch() {
        let mut c = Config::default();
        assert_eq!(rows_of(Cat::Focus, &c).len(), 3); // game-bar chips hidden
        c.fullscreen_mode = FullscreenMode::GameBar;
        assert_eq!(rows_of(Cat::Focus, &c).len(), 5);
        assert_eq!(rows_of(Cat::Sounds, &c).len(), 9);
        c.chime_every = 15;
        assert_eq!(rows_of(Cat::Sounds, &c).len(), 15);
        assert_eq!(rows_of(Cat::Sounds, &c).as_slice()[14], Id::SoundFiles);
        c.chime_every = 0;
        c.sounds = false;
        assert_eq!(rows_of(Cat::Sounds, &c).as_slice(), &[Id::SoundsOn]);
        // Focus (game bar on), General, Sounds and Data scroll; Look and the Peeks grid fit exactly.
        assert_eq!(Page::new(Some(Cat::Look), &c).max_scroll(), 5.0); // +3 rows: display, visibility, date & time
        assert_eq!(Page::new(Some(Cat::Data), &c).max_scroll(), 6.0); // +2 rows: accept incoming files, open folder when received
        assert_eq!(Page::new(Some(Cat::General), &c).max_scroll(), 8.0); // +3 rows: agenda range, week start, clock
        assert_eq!(Page::new(Some(Cat::Peeks), &c).max_scroll(), 0.0);
        assert_eq!(Page::new(None, &c).max_scroll(), 0.0);
        c.sounds = true;
        assert_eq!(Page::new(Some(Cat::Sounds), &c).max_scroll(), 5.0);
    }

    #[test]
    fn calendar_chips_follow_the_fetched_list() {
        let mut c = Config::default();
        assert!(!rows_of(Cat::Data, &c).as_slice().contains(&Id::Calendars), "no row before the list is read");
        c.google_calendar_list = vec![("primary".into(), "Lander".into()), ("fam@x".into(), "Family".into())];
        assert!(rows_of(Cat::Data, &c).as_slice().contains(&Id::Calendars));
        assert_eq!(Page::new(Some(Cat::Data), &c).chips, 2);
        assert!(chip_on(Id::Calendars, &c, 0), "own calendar is on by default");
        assert!(!chip_on(Id::Calendars, &c, 1));
        apply(&mut c, false, Id::Calendars, 1);
        assert!(chip_on(Id::Calendars, &c, 1));
        assert_eq!(c.google_calendars, "primary,fam@x");
        apply(&mut c, false, Id::Calendars, 0);
        assert_eq!(c.google_calendars, "fam@x");
        apply(&mut c, false, Id::Calendars, 1);
        assert_eq!(c.google_calendars, "fam@x", "the last calendar cannot be switched off");
        let (rects, n) = sub_rects_with(Ctl::Calendars, 9, 300.0, 0.0);
        assert_eq!(n, CAL_CHIPS, "capped");
        assert!(rects[n - 1].right() <= 300.0 + 0.01);
    }

    #[test]
    fn peeks_are_all_switches() {
        let c = Config::default();
        for &id in rows_of(Cat::Peeks, &c).as_slice() {
            assert_eq!(row(id).ctl, Ctl::Toggle, "{id:?}");
            assert!(!grid_label(id).is_empty());
        }
        assert!(rows_of(Cat::Peeks, &c).len() <= GRID_CELLS);
    }

    #[test]
    fn cards_and_grid_fit_the_content_area_without_overlap() {
        let content = geo(LStyle::Notch).content;
        let rects: Vec<Rect> = (0..6).map(|i| card_rect(content, i)).collect();
        let grid: Vec<Rect> = (0..GRID_CELLS).map(|i| grid_rect(content, i)).collect();
        for set in [&rects, &grid] {
            for (i, r) in set.iter().enumerate() {
                assert!(r.x >= content.x - 0.01 && r.right() <= content.right() + 0.01, "{i}");
                assert!(r.y >= content.y - 0.01 && r.bottom() <= content.bottom() + 0.01, "{i}");
                for o in set.iter().skip(i + 1) {
                    let apart = r.right() <= o.x || o.right() <= r.x || r.bottom() <= o.y || o.bottom() <= r.y;
                    assert!(apart, "cells overlap");
                }
            }
        }
    }

    #[test]
    fn home_page_hits_cards() {
        let g = geo(LStyle::Notch);
        let page = Page::new(None, &Config::default());
        let hc = home_content(g.content);
        for i in 0..6 {
            let r = card_rect(hc, i);
            assert_eq!(page_hit(&page, g.content, 0.0, r.cx(), r.cy()), Some(PageHit::Cat(i)));
        }
        // the gap between two cards is nothing
        let a = card_rect(hc, 0);
        assert_eq!(page_hit(&page, g.content, 0.0, a.right() + 4.0, a.cy()), None);
        assert_eq!(page_hit(&page, g.content, 0.0, 1.0, 1.0), None);
    }

    #[test]
    fn grid_page_hits_switches() {
        let g = geo(LStyle::Island);
        let c = Config::default();
        let page = Page::new(Some(Cat::Peeks), &c);
        for i in 0..page.rows.len() {
            let r = grid_rect(g.content, i);
            assert_eq!(page_hit(&page, g.content, 0.0, r.cx(), r.cy()), Some(PageHit::Row(i, 0)));
        }
        // the gap between two chips is nothing
        let a = grid_rect(g.content, 0);
        assert_eq!(page_hit(&page, g.content, 0.0, a.right() + 3.0, a.cy()), None);
    }

    #[test]
    fn list_page_hits_controls_and_follows_scroll() {
        let g = geo(LStyle::Notch);
        let c = all_on();
        let page = Page::new(Some(Cat::Sounds), &c);
        let right = settings_ctl_right(g.content);
        for (i, &id) in page.rows.as_slice().iter().enumerate().take(4) {
            let y = g.content.y + i as f32 * ROW_H;
            let (rects, count) = sub_rects(row(id).ctl, right, y);
            for k in 0..count {
                let r = rects[k];
                assert_eq!(page_hit(&page, g.content, 0.0, r.cx(), r.cy()), Some(PageHit::Row(i, k)), "row {i} sub {k}");
            }
        }
        // Scrolled by two rows, the third visible row is row 4 (event chips).
        let (rects, _) = sub_rects(row(page.rows.as_slice()[4]).ctl, right, g.content.y + 2.0 * ROW_H);
        assert_eq!(page_hit(&page, g.content, 2.0, rects[1].cx(), rects[1].cy()), Some(PageHit::Row(4, 1)));
        // Below the last row is nothing.
        let small = Page::new(Some(Cat::Sounds), &Config { sounds: false, ..c });
        assert_eq!(page_hit(&small, g.content, 0.0, g.content.cx(), g.content.y + 2.0 * ROW_H), None);
    }

    #[test]
    fn summaries_fit_a_card() {
        let mut c = all_on();
        c.accent = Some((1, 2, 3));
        c.dnd = Dnd::Games;
        c.history_size = 100;
        for cat in Cat::ALL {
            let s = summary(cat, &c);
            assert!(!s.is_empty() && s.chars().count() <= 20, "{cat:?}: {s}");
        }
        assert_eq!(summary(Cat::Sounds, &Config { sounds: false, ..c.clone() }), "Off");
        assert_eq!(summary(Cat::Peeks, &Config::default()), "10 of 11 on".to_string());
    }

    #[test]
    fn new_rows_toggle_and_dnd_cycles() {
        let mut c = Config::default();
        assert_eq!(apply(&mut c, false, Id::VolumePeek, 0), Action::Changed);
        assert!(!c.volume_peek);
        assert_eq!(apply(&mut c, false, Id::Dnd, 2), Action::Changed);
        assert_eq!(c.dnd, Dnd::Games);
        assert_eq!(seg_selected(Id::Dnd, &c), Some(2));
        assert_eq!(apply(&mut c, false, Id::Dnd, 2), Action::Nothing);
    }

    #[test]
    fn shelf_rows_edit_the_shelf_config() {
        let mut c = Config::default();
        assert!(c.shelf_peek);
        assert_eq!(apply(&mut c, false, Id::ShelfPeek, 0), Action::Changed);
        assert!(!c.shelf_peek);
        assert!(rows_of(Cat::Peeks, &c).as_slice().contains(&Id::ShelfPeek));
        assert_eq!(rows_of(Cat::Peeks, &c).len(), 11);
        assert_eq!(grid_label(Id::ShelfPeek), "Drag to shelf");
        assert_eq!(apply(&mut c, false, Id::ShelfMode, 1), Action::Changed);
        assert_eq!(c.shelf_mode, ShelfMode::Copies);
        assert_eq!(seg_selected(Id::ShelfMode, &c), Some(1));
        assert_eq!(apply(&mut c, false, Id::ShelfMode, 1), Action::Nothing);
        for (sub, e) in [(0, ShelfExpire::Never), (1, ShelfExpire::Hour), (2, ShelfExpire::Day), (3, ShelfExpire::OnQuit)] {
            apply(&mut c, false, Id::ShelfExpire, sub);
            assert_eq!(c.shelf_expire, e);
            assert_eq!(seg_selected(Id::ShelfExpire, &c), Some(sub));
        }
        let data = rows_of(Cat::Data, &c);
        assert!(data.as_slice().contains(&Id::ShelfMode) && data.as_slice().contains(&Id::ShelfExpire));
    }

    #[test]
    fn toggles_hit_anywhere_in_the_row() {
        let r = row(Id::AlbumArt);
        assert_eq!(hit(r, 0, 400.0, 50.0, 10.0, 60.0), Some(0));
        assert_eq!(hit(r, 0, 400.0, 50.0, 10.0, 49.0), None);
        assert_eq!(hit(&ROWS[0], 0, 400.0, 50.0, 10.0, 60.0), None);
    }

    #[test]
    fn segmented_and_swatch_selection() {
        let mut c = Config::default();
        assert_eq!(seg_selected(Id::ExpandOn, &c), Some(0));
        assert_eq!(apply(&mut c, false, Id::ExpandOn, 1), Action::Changed);
        assert_eq!(seg_selected(Id::ExpandOn, &c), Some(1));
        assert_eq!(apply(&mut c, false, Id::ExpandOn, 1), Action::Nothing); // already selected
        assert_eq!(apply(&mut c, false, Id::Style, 1), Action::Changed);
        assert_eq!(c.style, Style::Island);
        assert_eq!(apply(&mut c, false, Id::Fps, 2), Action::Changed);
        assert_eq!(c.fps_cap, 120);
        assert_eq!(seg_selected(Id::Fps, &c), Some(2));
        c.ui_scale = 125;
        assert_eq!(apply(&mut c, false, Id::UiScale, 1), Action::Changed);
        assert_eq!(c.ui_scale, 130);
        assert_eq!(step_text(Id::UiScale, &c), "130%");
        c.ui_scale = 80;
        assert_eq!(apply(&mut c, false, Id::UiScale, 0), Action::Nothing);
        c.ui_scale = 150;
        assert_eq!(apply(&mut c, false, Id::UiScale, 1), Action::Nothing);
        c.text_scale = 100;
        assert_eq!(apply(&mut c, false, Id::TextScale, 1), Action::Changed);
        assert_eq!(c.text_scale, 105);
        c.text_scale = 137;
        apply(&mut c, false, Id::TextScale, 1);
        assert_eq!(c.text_scale, 140, "hand-edited values snap to the grid");
        assert_eq!(step_text(Id::TextScale, &c), "140%");

        assert_eq!(swatch_selected(&c), Some(0));
        apply(&mut c, false, Id::Accent, 3);
        assert_eq!(c.accent, Some(ACCENTS[2]));
        assert_eq!(swatch_selected(&c), Some(3));
        apply(&mut c, false, Id::Accent, 0);
        assert_eq!(c.accent, None);
        c.accent = Some((1, 2, 3));
        assert_eq!(swatch_selected(&c), None);
    }

    #[test]
    fn toggles_flip_and_report() {
        let mut c = Config::default();
        assert!(toggle_on(Id::ClipImages, &View { cfg: &c, autostart: false }));
        assert_eq!(apply(&mut c, false, Id::ClipImages, 0), Action::Changed);
        assert!(!toggle_on(Id::ClipImages, &View { cfg: &c, autostart: false }));
        assert_eq!(apply(&mut c, false, Id::Autostart, 0), Action::Autostart(true));
        assert_eq!(apply(&mut c, true, Id::Autostart, 0), Action::Autostart(false));
        assert!(toggle_on(Id::Autostart, &View { cfg: &c, autostart: true }));
        assert_eq!(apply(&mut c, false, Id::ConfigFile, 0), Action::OpenConfig);
        assert_eq!(apply(&mut c, false, Id::ConfigFile, 1), Action::Reload);
        assert_eq!(apply(&mut c, false, Id::SoundFiles, 0), Action::OpenSounds);
        assert_eq!(apply(&mut c, false, Id::SoundFiles, 1), Action::Reload);
    }

    #[test]
    fn steppers_snap_and_clamp() {
        let mut c = Config::default();
        c.history_size = 33;
        apply(&mut c, false, Id::HistorySize, 1);
        assert_eq!(c.history_size, 40);
        c.history_size = 33;
        apply(&mut c, false, Id::HistorySize, 0);
        assert_eq!(c.history_size, 30);
        c.history_size = 100;
        assert_eq!(apply(&mut c, false, Id::HistorySize, 1), Action::Nothing);
        c.history_size = 10;
        assert_eq!(apply(&mut c, false, Id::HistorySize, 0), Action::Nothing);
        c.hover_delay_ms = 0;
        assert_eq!(apply(&mut c, false, Id::HoverDelay, 0), Action::Nothing);
        apply(&mut c, false, Id::HoverDelay, 1);
        assert_eq!(c.hover_delay_ms, 20);
        assert_eq!(step_text(Id::HoverDelay, &c), "20 ms");
        c.history_size = 30;
        assert_eq!(step_text(Id::HistorySize, &c), "30");
    }

    #[test]
    fn notifications_and_fullscreen_mode() {
        let mut c = Config::default();
        assert!(!toggle_on(Id::Notifications, &View { cfg: &c, autostart: false }));
        assert_eq!(apply(&mut c, false, Id::Notifications, 0), Action::Changed);
        assert!(toggle_on(Id::Notifications, &View { cfg: &c, autostart: false }));

        assert_eq!(seg_selected(Id::FullscreenMode, &c), Some(0));
        assert_eq!(apply(&mut c, false, Id::FullscreenMode, 1), Action::Changed);
        assert_eq!(c.fullscreen_mode, FullscreenMode::GameBar);
        assert_eq!(seg_selected(Id::FullscreenMode, &c), Some(1));
        assert_eq!(apply(&mut c, false, Id::FullscreenMode, 1), Action::Nothing);
    }

    #[test]
    fn chips_flip_game_items() {
        let mut c = Config::default();
        assert!(chip_on(Id::GameFrames, &c, 0)); // FPS on by default
        assert!(!chip_on(Id::GameSystem, &c, 3)); // ping off by default
        assert_eq!(apply(&mut c, false, Id::GameSystem, 3), Action::Changed);
        assert!(c.game_items & gb::PING != 0);
        assert_eq!(apply(&mut c, false, Id::GameFrames, 0), Action::Changed);
        assert!(c.game_items & gb::FPS == 0);
        assert_eq!(apply(&mut c, false, Id::GameFrames, 9), Action::Nothing);
        assert!(toggle_on(Id::NetSpeed, &View { cfg: &c, autostart: false }));
        apply(&mut c, false, Id::NetSpeed, 0);
        assert!(!c.net_speed);
    }

    #[test]
    fn chime_rows_edit_the_chime() {
        let mut c = Config::default();
        assert_eq!(step_text(Id::ChimeEvery, &c), "Off");
        assert_eq!(apply(&mut c, false, Id::ChimeEvery, 0), Action::Nothing);
        let mut seen = Vec::new();
        while apply(&mut c, false, Id::ChimeEvery, 1) == Action::Changed {
            seen.push(step_text(Id::ChimeEvery, &c));
        }
        assert_eq!(seen, ["15 min", "30 min", "1 h", "3 h", "6 h", "12 h"]);
        apply(&mut c, false, Id::ChimeStyle, 2);
        assert_eq!(c.chime_style, ChimeStyle::Both);
        assert_eq!(seg_selected(Id::ChimeStyle, &c), Some(2));
        assert_eq!(step_text(Id::ChimeFrom, &c), "22:00");
        assert_eq!(apply(&mut c, false, Id::ChimePlay, 0), Action::PlayChime);
        assert_eq!(seg_selected(Id::ChimeHours, &c), Some(0));
        apply(&mut c, false, Id::ChimeHours, 1);
        apply(&mut c, false, Id::ChimeVoice, 1);
        assert!(c.chime_male && seg_selected(Id::ChimeVoice, &c) == Some(1));
        assert!(c.chime_24h && c.clock_24h);
        c.clock_24h = false;
        assert_eq!((step_text(Id::ChimeFrom, &c), step_text(Id::ChimeUntil, &c)), ("10 PM".into(), "7 AM".into()));
        c.chime_quiet_until = 0;
        assert_eq!(step_text(Id::ChimeUntil, &c), "12 AM");
        apply(&mut c, false, Id::ChimeUntil, 0);
        assert_eq!(c.chime_quiet_until, 23);
        apply(&mut c, false, Id::ChimeUntil, 1);
        assert_eq!(c.chime_quiet_until, 0);
    }

    #[test]
    fn sound_rows_edit_the_sound_config() {
        let mut c = Config::default();
        assert!(toggle_on(Id::SoundsOn, &View { cfg: &c, autostart: false }));
        assert_eq!(apply(&mut c, false, Id::SoundVolume, 1), Action::Changed);
        assert_eq!(c.sound_volume, 70);
        assert_eq!(step_text(Id::SoundVolume, &c), "70%");
        c.sound_volume = 100;
        assert_eq!(apply(&mut c, false, Id::SoundVolume, 1), Action::Nothing);
        c.sound_volume = 0;
        assert_eq!(apply(&mut c, false, Id::SoundVolume, 0), Action::Nothing);
        assert_eq!(step_text(Id::SoundVolume, &c), "Muted");
        assert!(summary(Cat::Sounds, &c).ends_with("Muted"));

        assert_eq!(apply(&mut c, false, Id::SoundPack, 2), Action::Changed);
        assert_eq!(c.sound_pack, SoundPack::Retro);
        assert_eq!(seg_selected(Id::SoundPack, &c), Some(2));
        assert_eq!(apply(&mut c, false, Id::SoundPack, 2), Action::Nothing);

        assert_eq!(seg_selected(Id::AlarmTone, &c), Some(1)); // chime by default
        assert_eq!(apply(&mut c, false, Id::AlarmTone, 3), Action::Changed);
        assert_eq!(c.alarm_tone, AlarmTone::Bell);
        assert_eq!(apply(&mut c, false, Id::AlarmTone, 0), Action::Changed);
        assert_eq!(c.alarm_tone, AlarmTone::Off);

        assert_eq!(seg_selected(Id::AlarmRepeat, &c), Some(1)); // 3x by default
        apply(&mut c, false, Id::AlarmRepeat, 2);
        assert_eq!(c.alarm_repeat, AlarmRepeat::Loop);
        apply(&mut c, false, Id::AlarmRepeat, 0);
        assert_eq!(c.alarm_repeat, AlarmRepeat::Once);

        assert!(chip_on(Id::EventSounds, &c, 2));
        assert_eq!(apply(&mut c, false, Id::EventSounds, 2), Action::Changed);
        assert!(!chip_on(Id::EventSounds, &c, 2));
        assert_eq!(c.sound_events, sev::NOTIFY | sev::POWER | sev::BLUETOOTH);
        assert_eq!(apply(&mut c, false, Id::EventSounds, 9), Action::Nothing);

        assert_eq!(apply(&mut c, false, Id::UiSounds, 0), Action::Changed);
        assert!(!c.ui_sounds);
        assert_eq!(apply(&mut c, false, Id::SoundsOn, 0), Action::Changed);
        assert!(!c.sounds);
    }
}
