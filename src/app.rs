//! Application state machine: hover / click / pin logic, spring targets, workers, rendering.
//!
//! The main loop calls `update()` after every batch of OS messages. `update()` never blocks and
//! returns what the loop should do next:
//!   * `Next::Frame`  - something is animating, wait for the next vsync and call again;
//!   * `Next::At(d)`  - nothing moves, sleep until the next deadline (or any message);
//!   * `Next::Idle`   - nothing scheduled at all.
//! A collapsed, silent island therefore costs ~0 CPU: no polling, no timers except one tiny
//! 4-second housekeeping tick.

use crate::caret;
use crate::chime;
use crate::clip::{self, ClipCmd, ClipFlags, ClipItem};
use crate::display::{self, Blocked, Choice, Desk, Monitor, Reveal, Visibility};
use crate::config::{self, gb, sev, ChimeStyle, Config, Dnd, ExpandOn, FullscreenMode, ShelfExpire, ShelfMode};
use crate::ffi::{
    PostQuitMessage, HANDLE, VK_BACK, VK_CAPITAL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_TAB, VK_UP,
    WM_LBUTTONUP, WM_RBUTTONUP,
};
use crate::gfx::{pixmap_from_rgba, Canvas};
use crate::history::{Entry, History, Kind};
use crate::launcher::{self, Launcher};
use crate::layout::{
    self, Geo, Hit, Rect, Tab, CLIP_VISIBLE_ROWS, COLLAPSED, EXPANDED, PEEK, TAB_COUNT, TIMER_PRESETS, VISIBLE_ROWS,
};
use crate::convert::{self, RateStatus, RatesReply};
use crate::{agenda, weather};
use crate::google;
use crate::activity::{self, Device, Downloads, Link, Wifi, WifiEvent};
use crate::devices::{self, BtEvent, InUse};
use crate::media::{self, Cmd, MediaView, Msg, Shared};
use crate::nearby;
use crate::notify;
use crate::power::{PowerEvent, Watcher};
use crate::settings::{self, Action};
use crate::setup::{self, Effect, Setup};
use crate::shelf::{self, Added, Item, Shelf};
use crate::sound::{self, Sound, Sounds};
use crate::speech;
use crate::spring::Spring;
use crate::sys::{self, Sampler};
use crate::tasks::{self, AlertKind, Tasks};
use crate::timer::{add_reminder, add_reminder_secs, next_reminder_wake, take_due, Stopwatch, Timer, REMIND_PRESETS};
use crate::usage::{Kind as UseKind, Usage};
use crate::ui::{self, LauncherScene, PeekInfo, PeekKind, PowerIcon, Scene, TimerMode, TimerView};
use crate::util::{clamp01, fmt_bytes, lerp, single_line};
use crate::win::{self, Btn, Ev, Mirror, Tray, Win};
use crate::{fps, ping};
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_skia::Pixmap;

pub enum Next {
    Frame,
    At(Duration),
    Idle,
}

const DEFAULT_ACCENT: (u8, u8, u8) = (122, 168, 255);
/// First tray-menu id of the "Show on ..." entries.
const DISPLAY_MENU: usize = 100;
/// Wait this long after a window event before looking at the windows.
const DESK_SETTLE: Duration = Duration::from_millis(80);
/// A hidden pill comes out when the pointer is within this many logical pixels of the screen edge.
const REVEAL_EDGE: f32 = 3.0;
const PEEK_MS: u64 = 3200;
/// A spoken time that took longer than this to prepare is dropped.
const SPEECH_MAX_WAIT: Duration = Duration::from_secs(20);
/// How long a problem stays in its settings row.
const ROW_NOTE: Duration = Duration::from_secs(6);
const TIMER_PEEK_MS: u64 = 6000;
const VOLUME_PEEK_MS: u64 = 1500;
const LOCK_PEEK_MS: u64 = 1300;
/// Lock-key state is read this long after the key-down, once Windows has flipped it.
const LOCK_SETTLE: Duration = Duration::from_millis(60);
/// A dual-mode Bluetooth device shows up as classic and LE: one peek is enough.
const BT_DEDUP: Duration = Duration::from_secs(3);
/// "Saved" note in the Settings header: fully visible for this long, then it fades out.
const SAVED_HOLD: f32 = 1.0;
const SAVED_FADE: f32 = 0.6;
const FLASH_SECS: f32 = 0.8;
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
const HOUSEKEEPING_EVERY: Duration = Duration::from_secs(4);
/// Bigger files are only linked on the shelf, even in "copies" mode (copying would stall the island).
const SHELF_COPY_MAX: u64 = 512 * 1024 * 1024;
/// Launcher: wait this long after the last keystroke before asking the file index.
const FILE_DEBOUNCE: Duration = Duration::from_millis(140);
/// Launcher: rescan the Start Menu on open when the last scan is older than this.
const APPS_STALE: Duration = Duration::from_secs(60);
/// Launcher: if the window has not got the keyboard by then, close instead of lingering unusable.
const FOCUS_CHECK: Duration = Duration::from_millis(300);
/// Paste: earliest Ctrl+V after the focus went back, poll step, and when to give up.
const PASTE_MIN: Duration = Duration::from_millis(40);
const PASTE_POLL: Duration = Duration::from_millis(15);
const PASTE_GIVE_UP: Duration = Duration::from_millis(800);

/// A launcher "paste" that waits for the clipboard worker to finish writing, then types Ctrl+V.
#[derive(Clone, Copy)]
struct PasteJob {
    /// Clipboard change counter before the write; a different value means the write landed.
    seq0: u32,
    started: Instant,
    next: Instant,
}

pub struct App {
    cfg: Config,
    geo: Geo,
    win: Win,
    cv: Canvas,
    tray: Tray,

    /// The connected monitors, and the one the island is on.
    monitors: Vec<Monitor>,
    mon: usize,
    /// `display = all`: a passive pill (and its frame) per monitor, in `monitors` order. The one
    /// under the island stays hidden. Empty otherwise.
    mirrors: Vec<(Mirror, Pixmap)>,
    /// Where a full-screen app is, as of the last look.
    blocked: Blocked,
    /// Minute the date and time on the pill were last painted for.
    clock_min: u64,

    // ---- `visibility`: getting out of the way of other windows
    /// 0 = the pill is in place, 1 = slid up off the screen.
    hide_s: Spring,
    /// Whether the pointer pulled a hidden pill out.
    reveal: Reveal,
    /// Maximized windows and covered pills per monitor, as of the last scan.
    desk: Desk,
    /// A window changed: scan again at this instant.
    desk_due: Option<Instant>,

    // Springs: pill width / height, collapsed->peek blend, tab slide, clipboard scroll,
    // press "squash", and the three system gauges.
    sw: Spring,
    sh: Spring,
    peek_s: Spring,
    tab_s: Spring,
    scroll_s: Spring,
    sscroll_s: Spring,
    shelf_s: Spring,
    press_s: Spring,
    gauge: [Spring; 3],

    expanded: bool,
    /// Dev console (`demo`): keep the island open while it drives tabs, so the automatic
    /// collapse does not fold it between two posts. demo
    #[cfg(devconsole)]
    demo_hold: bool,
    /// Dev console (`demo`): fixed file hits to list instead of the index's, so the Files section
    /// can be shown where Windows Search returns nothing. demo
    #[cfg(devconsole)]
    demo_files: Option<Vec<String>>,
    pinned: bool,
    tab: Tab,
    peek: Option<(PeekInfo, Instant)>,
    hover_since: Option<Instant>,
    leave_since: Option<Instant>,
    press_until: Option<Instant>,
    hover: Hit,
    /// Cursor in logical pixels relative to the window's top-left corner.
    cursor: (f32, f32),
    scroll_target: f32,
    sscroll_target: f32,
    shelf_target: f32,
    /// Settings tab: the open category (`None` = the home page with the category cards).
    settings_cat: Option<settings::Cat>,
    /// The Settings home page's search field. Typing it filters rows across all categories.
    settings_search: String,
    /// Caret (character index) in `settings_search`.
    settings_caret: usize,
    /// The Settings text row being edited (Nearby PIN / receive folder).
    edit_setting: Option<settings::Id>,
    edit_text: String,
    flash: Option<(usize, Instant)>,
    /// Built-in and user sounds (`sound.rs`).
    sounds: Sounds,
    /// When the clock chime is due (`chime.rs`).
    chime: chime::Chime,
    /// The clock chime waiting for its voice: when it was asked for, and is it a Settings preview?
    chime_asked: Option<(Instant, bool)>,
    /// The settings row whose click started the chime; `None` for a scheduled one.
    chime_row: Option<settings::Id>,
    /// When to look whether the chime really played.
    chime_checks: Vec<Instant>,
    /// The problem last reported for a scheduled chime, so that it is not repeated every time.
    chime_told: Option<chime::Problem>,
    /// A problem shown in a settings row, and until when.
    row_note: Option<(settings::Id, &'static str, Instant)>,
    speech_in: speech::Inbox,

    /// The Shelf tab (`shelf.rs`): files waiting to be dragged out again.
    shelf: Shelf,
    /// A file drag is over the island right now.
    drag_over: bool,
    /// Shelf tile that was pressed and not yet released / dragged: (index, pointer at press).
    tile_press: Option<(usize, (f32, f32))>,
    /// Nearby rail: the discovered LocalSend devices, the worker's shared list and the transfer.
    nearby: Vec<nearby::Device>,
    nearby_shared: Arc<Mutex<nearby::Shared>>,
    nearby_transfer: Arc<Mutex<Option<nearby::Transfer>>>,
    nearby_view: Option<nearby::Transfer>,
    /// A transfer arriving right now, and the PIN peers must type (both from the worker).
    nearby_in: Option<nearby::Incoming>,
    /// A transfer asking to be accepted.
    nearby_ask: Option<nearby::Ask>,
    nearby_pin: String,
    /// Digits typed into the rail's PIN field while a receiver asks for one.
    pin_input: String,
    nearby_started: bool,
    /// Whether the worker's TCP listener (incoming transfers) has been started.
    nearby_receiving: bool,
    /// While a shelf tile is held: the device row under the pointer, if any.
    tile_drag_to: Option<usize>,
    /// Device row under an external file drag.
    drag_device: Option<usize>,

    media: MediaView,
    media_tx: Sender<Msg>,
    media_shared: Arc<Mutex<Shared>>,
    clip: History,
    clip_tx: Sender<ClipCmd>,
    clip_rx: Receiver<ClipItem>,
    clip_flags: Arc<ClipFlags>,
    sampler: Sampler,
    fps: fps::Tracker,
    frames: Option<fps::FrameStats>,
    pinger: ping::Pinger,
    timer: Timer,
    timer_mode: TimerMode,
    stopwatch: Stopwatch,
    reminders: Vec<u64>,
    /// Text of reminders set from the launcher, keyed by the moment they fire.
    reminder_texts: Vec<(u64, String)>,
    tasks: Tasks,
    /// The Tasks tab's add field: its text and whether it has the keyboard.
    task_input: String,
    task_caret: usize,
    task_active: bool,
    last_timer_secs: u64,
    power: Watcher,
    autostart: bool,
    saved_at: Option<Instant>,
    last_sample: Instant,

    /// Clipboard search box.
    search: String,
    search_caret: usize,
    search_active: bool,

    // ---- launcher (`launcher.rs`; Win32 parts in `win.rs`)
    launcher: Launcher,
    lau_open: bool,
    /// 0..1 blend of the launcher's content over the island's.
    lau_s: Spring,
    /// The overlay window is at its tall launcher size (until everything has settled again).
    lau_tall: bool,
    /// The window that had the keyboard before the launcher opened (0 = none).
    lau_prev: HANDLE,
    lau_apps: Vec<launcher::AppEntry>,
    lau_scanned: Option<Instant>,
    lau_files: Vec<String>,
    /// Open windows, listed when the launcher opened.
    lau_windows: Vec<launcher::WindowEntry>,
    /// Recently used files that still exist (checked on the index worker).
    lau_recent_files: Vec<String>,
    /// Launch counts behind the recent lists and the app ranking.
    usage: Usage,
    /// Exchange rates and the unix time they were downloaded.
    lau_rates: Option<(convert::Rates, u64)>,
    lau_rates_cache_read: bool,
    lau_rates_loading: bool,
    lau_rates_failed: Option<u64>,
    lau_shared: Arc<Mutex<launcher::Shared>>,
    /// The index worker; exists only while the launcher is open.
    lau_tx: Option<Sender<win::IndexReq>>,
    /// Number of the newest file query; answers for older ones are ignored.
    lau_gen: u64,
    lau_query_due: Option<Instant>,
    lau_cursor: (f32, f32),
    lau_focus_check: Option<Instant>,
    paste: Option<PasteJob>,

    notify_tx: Sender<notify::Msg>,
    notify_shared: Arc<Mutex<notify::Shared>>,
    notify_seen_gen: u64,
    /// The "notifications blocked" hint was already shown since peeks were switched on.
    notify_hint_shown: bool,

    privacy: Arc<Mutex<InUse>>,
    in_use: InUse,
    bt: Arc<Mutex<Vec<BtEvent>>>,
    last_bt: Option<(BtEvent, Instant)>,
    downloads: Downloads,
    /// Next folder rescan while a partial download is being followed.
    dl_next: Option<Instant>,
    wifi_link: Arc<Mutex<Link>>,
    wifi: Wifi,
    /// The Wi-Fi event whose peek may still receive a latency reading.
    wifi_shown: Option<WifiEvent>,
    wifi_probe: Arc<Mutex<Option<(u64, u32)>>>,
    wifi_probe_id: u64,
    agenda_events: Vec<agenda::Event>,
    agenda_ok: Option<u64>,
    agenda_try: Option<u64>,
    agenda_busy: bool,
    /// A refresh was requested while a fetch was running; it runs as soon as that fetch returns.
    agenda_queued: bool,
    /// Unix seconds of the last calendar-list read started from the Settings Data page.
    calendars_try: u64,
    agenda_failed: bool,
    /// Start times (unix) of events already announced.
    agenda_alerted: Vec<i64>,
    agenda_alert_at: Option<Instant>,
    agenda_refresh_at: Option<Instant>,
    /// The occurrence behind the Agenda peek currently on screen, if any: what a "Snooze" press
    /// would act on. In memory only.
    agenda_peek_occ: Option<agenda::Occurrence>,
    /// Agenda peeks the user snoozed instead of letting them time out. In memory only: a restart
    /// drops them, and the event (still upcoming) just gets its normal lead-time alert again.
    agenda_snoozed: Vec<agenda::Snooze>,
    /// Rows of the Agenda tab and the minute they were computed for.
    agenda_rows: Vec<ui::AgendaRow>,
    agenda_rows_min: u64,
    // ---- Agenda tab's month planner (`ui::AgendaView`)
    agenda_view: ui::AgendaView,
    agenda_year: i64,
    agenda_month: i64,
    agenda_day: i64,
    /// The day the month planner's side panel shows (selected by a click on a cell).
    agenda_sel: i64,
    agenda_cells: Vec<agenda::MonthDay>,
    agenda_month_title: String,
    agenda_day_title: String,
    agenda_day_rows: Vec<ui::AgendaRow>,
    agenda_day_more: usize,
    agenda_view_min: u64,
    weather: Option<weather::Weather>,
    weather_ok: Option<u64>,
    weather_try: Option<u64>,
    weather_busy: bool,
    weather_peek_day: Option<i64>,
    weather_refresh_at: Option<Instant>,
    inbox: Arc<Mutex<agenda::Inbox>>,
    /// The first-run setup while it is open, its background results and the hovered button.
    setup: Option<Setup>,
    setup_inbox: Arc<Mutex<setup::Inbox>>,
    setup_hover: Option<setup::Act>,
    /// Last reported screen brightness (the first report after start-up is only a baseline).
    brightness: Option<u32>,
    /// Caps / Num Lock key pressed: read its new state at this instant.
    lock_check: Option<(u16, Instant)>,

    /// Click-through "game bar" shown over full-screen apps when `fullscreen_mode` is
    /// `GameBar` instead of the normal hide behaviour.
    game_bar: bool,

    start: Instant,
    last_step: Instant,
    last_render: Instant,
    last_periodic: Instant,
    last_housekeeping: Instant,
    dirty: bool,
    was_moving: bool,
    trimmed: bool,
    /// The last frame had a scrolling title, so it needs ~30 fps while on screen.
    marquee: bool,
    fs_hidden: bool,
}

fn ms(v: u32) -> Duration {
    Duration::from_millis(v as u64)
}

/// `Hit::Seek` carries the pointer fraction, which changes constantly; it is the same target.
fn same_hit(a: Hit, b: Hit) -> bool {
    match (a, b) {
        (Hit::Seek(_), Hit::Seek(_)) => true,
        _ => a == b,
    }
}

impl App {
    pub fn new(cfg: Config) -> Option<App> {
        let mut win = Win::create()?;
        win.ui_scale = cfg.ui_scale as f32 / 100.0;
        win.reposition();
        let mut cv = Canvas::new(win.size_px.0 as u32, win.size_px.1 as u32, win.scale);
        cv.ts = cfg.text_scale as f32 / 100.0;
        let tray = Tray::add(win.hwnd);
        win.listen_clipboard();
        win.register_drop_target();
        win.register_hotkey(cfg.hotkey);
        let launcher_hotkey_ok = win.register_launcher_hotkey(cfg.launcher_hotkey);
        win.watch_lock_keys(cfg.lock_peek);
        devices::spawn_volume(win.hwnd);
        let privacy = devices::spawn_privacy(win.hwnd, cfg.privacy_poll_secs);
        let bt = devices::spawn_bluetooth(win.hwnd);
        if let Some(dir) = devices::downloads_dir(&cfg.downloads_dir) {
            devices::spawn_downloads(win.hwnd, dir);
        }
        let wifi_link = devices::spawn_wifi(win.hwnd);
        let (media_tx, media_shared) = media::spawn(win.hwnd, cfg.album_art);
        let clip_flags = ClipFlags::new(cfg.clip_images, cfg.privacy_filter);
        let (clip_tx, clip_rx) = clip::spawn(win.hwnd, clip_flags.clone());
        let _ = clip_tx.send(ClipCmd::Read); // seed the history with whatever is on the clipboard now
        // Best-effort: silently does nothing if access to the notification listener is denied
        // (common for an unpackaged .exe) - see notify.rs.
        let (notify_tx, notify_shared) = notify::spawn(win.hwnd, cfg.notifications);

        let now = Instant::now();
        let tab = cfg.start_tab;
        let mut clip = History::new(cfg.history_size);
        clip.set_budget(cfg.image_budget_mb as usize * 1024 * 1024);
        let sounds = Sounds::new(&cfg);
        let shelf = load_shelf(&cfg);
        let agenda_first = (cfg.agenda_peek && agenda::source_of(&cfg.agenda_source) != agenda::Source::None).then(Instant::now);
        let (agenda_year, agenda_month, agenda_day) = agenda::civil_from_days((unix_now() as i64 + win::local_utc_offset()).div_euclid(86_400));
        let weather_first = (cfg.weather_peek && cfg.weather_lat.is_some() && cfg.weather_lon.is_some()).then(Instant::now);
        let mut app = App {
            geo: layout::geo(cfg.style),
            clip,
            cfg,
            win,
            cv,
            tray,
            monitors: win::monitors(),
            mon: 0,
            mirrors: Vec::new(),
            blocked: Blocked::Nowhere,
            clock_min: 0,
            hide_s: Spring::new(0.0, 260.0, 1.0),
            reveal: Reveal::default(),
            desk: Desk::default(),
            desk_due: None,
            sw: Spring::new(COLLAPSED.0, 380.0, 0.80),
            sh: Spring::new(COLLAPSED.1, 340.0, 0.66),
            peek_s: Spring::new(0.0, 300.0, 1.0),
            tab_s: Spring::new(tab.index() as f32, 320.0, 0.85),
            scroll_s: Spring::new(0.0, 260.0, 1.0),
            sscroll_s: Spring::new(0.0, 260.0, 1.0),
            shelf_s: Spring::new(0.0, 260.0, 1.0),
            press_s: Spring::new(0.0, 520.0, 0.55),
            gauge: [Spring::new(0.0, 110.0, 1.0); 3],
            expanded: false,
            #[cfg(devconsole)]
            demo_hold: false,
            #[cfg(devconsole)]
            demo_files: None,
            pinned: false,
            tab,
            peek: None,
            hover_since: None,
            leave_since: None,
            press_until: None,
            hover: Hit::None,
            cursor: (-1000.0, -1000.0),
            scroll_target: 0.0,
            sscroll_target: 0.0,
            shelf_target: 0.0,
            settings_cat: None,
            settings_search: String::new(),
            settings_caret: 0,
            edit_setting: None,
            edit_text: String::new(),
            flash: None,
            sounds,
            chime: chime::Chime::default(),
            chime_asked: None,
            chime_row: None,
            chime_checks: Vec::new(),
            chime_told: None,
            row_note: None,
            speech_in: Default::default(),
            shelf,
            drag_over: false,
            tile_press: None,
            nearby: Vec::new(),
            nearby_shared: Arc::default(),
            nearby_transfer: Arc::default(),
            nearby_view: None,
            nearby_in: None,
            nearby_ask: None,
            nearby_pin: String::new(),
            pin_input: String::new(),
            nearby_started: false,
            nearby_receiving: false,
            tile_drag_to: None,
            drag_device: None,
            media: MediaView::new(),
            media_tx,
            media_shared,
            clip_tx,
            clip_rx,
            clip_flags,
            sampler: Sampler::new(),
            fps: fps::Tracker::new(),
            frames: None,
            pinger: ping::Pinger::new(),
            timer: Timer::default(),
            timer_mode: TimerMode::default(),
            stopwatch: Stopwatch::default(),
            reminders: Vec::new(),
            reminder_texts: Vec::new(),
            tasks: load_tasks(),
            task_input: String::new(),
            task_caret: 0,
            task_active: false,
            last_timer_secs: u64::MAX,
            power: Watcher::new(sys::power_now()),
            autostart: win::autostart_enabled(),
            saved_at: None,
            last_sample: now,
            search: String::new(),
            search_caret: 0,
            search_active: false,
            launcher: Launcher::new(),
            lau_open: false,
            lau_s: Spring::new(0.0, 300.0, 1.0),
            lau_tall: false,
            lau_prev: 0,
            lau_apps: Vec::new(),
            lau_scanned: None,
            lau_files: Vec::new(),
            lau_windows: Vec::new(),
            lau_recent_files: Vec::new(),
            usage: load_usage(),
            lau_rates: None,
            lau_rates_cache_read: false,
            lau_rates_loading: false,
            lau_rates_failed: None,
            lau_shared: Arc::new(Mutex::new(launcher::Shared::default())),
            lau_tx: None,
            lau_gen: 0,
            lau_query_due: None,
            lau_cursor: (-1000.0, -1000.0),
            lau_focus_check: None,
            paste: None,
            notify_tx,
            notify_hint_shown: false,
            notify_shared,
            notify_seen_gen: 0,
            privacy,
            in_use: InUse::default(),
            bt,
            last_bt: None,
            downloads: Downloads::default(),
            dl_next: None,
            wifi_link,
            wifi: Wifi::default(),
            wifi_shown: None,
            wifi_probe: Arc::default(),
            wifi_probe_id: 0,
            agenda_events: Vec::new(),
            agenda_ok: None,
            agenda_try: None,
            agenda_busy: false,
            agenda_queued: false,
            calendars_try: 0,
            agenda_failed: false,
            agenda_alerted: Vec::new(),
            agenda_alert_at: None,
            agenda_peek_occ: None,
            agenda_snoozed: Vec::new(),
            // With peeks on, the first read happens right after start-up; otherwise nothing runs
            // until the Agenda tab is opened.
            agenda_refresh_at: agenda_first,
            agenda_rows: Vec::new(),
            agenda_rows_min: u64::MAX,
            agenda_view: ui::AgendaView::List,
            agenda_year,
            agenda_month,
            agenda_day,
            agenda_sel: agenda_day,
            agenda_cells: Vec::new(),
            agenda_month_title: String::new(),
            agenda_day_title: String::new(),
            agenda_day_rows: Vec::new(),
            agenda_day_more: 0,
            agenda_view_min: u64::MAX,
            weather: None,
            weather_ok: None,
            weather_try: None,
            weather_busy: false,
            weather_peek_day: None,
            weather_refresh_at: weather_first,
            inbox: Arc::default(),
            setup: None,
            setup_inbox: Arc::default(),
            setup_hover: None,
            lock_check: None,
            brightness: None,
            game_bar: false,
            start: now,
            last_step: now,
            last_render: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
            last_periodic: now,
            last_housekeeping: now,
            dirty: true,
            was_moving: false,
            trimmed: false,
            marquee: false,
            fs_hidden: false,
        };
        app.sync_displays();
        app.apply_visibility();
        if !launcher_hotkey_ok {
            app.launcher_hotkey_taken(now);
        }
        if !app.cfg.setup_done {
            app.start_setup();
        }
        // Discovery (and, if the setting is on, the receive server) run even before the Shelf tab
        // is opened, so files can arrive while the island is collapsed. With the setting off,
        // nothing nearby-related starts until the Shelf tab is shown or a launcher send is typed.
        if app.cfg.nearby_receive {
            app.ensure_nearby();
        }
        #[cfg(target_os = "linux")]
        app.tray_menu(); // the desktop shows the menu itself: hand it the entries
        Some(app)
    }

    pub fn shutdown(&mut self) {
        if self.cfg.shelf_expire == ShelfExpire::OnQuit {
            purge(self.shelf.clear());
        }
        save_shelf(&self.shelf);
        self.tray.remove();
        let _ = self.media_tx.send(Msg::Quit);
        let _ = self.notify_tx.send(notify::Msg::Quit);
        self.win.destroy();
    }

    pub fn arm_timer(&self, d: Duration) {
        self.win.arm_timer(d.as_millis().min(u32::MAX as u128) as u32);
    }

    pub fn disarm_timer(&self) {
        self.win.disarm_timer();
    }

    // ------------------------------------------------------------ main step
    pub fn update(&mut self) -> Next {
        let now = Instant::now();
        self.follow_pointer();
        self.cursor = self.win.cursor_logical();
        self.process_events(now);
        self.update_tile_press(now);
        self.update_timers(now);
        self.update_hover(now);
        self.restack();
        self.apply_targets();
        let moving = self.step_springs(now);
        if moving {
            self.dirty = true;
        }
        if self.lau_tall && !self.lau_open && !self.any_moving() {
            self.finish_launcher_close();
        }
        self.update_periodic(now);
        let hover_mode = !self.expanded && !self.lau_tall && self.cfg.expand_on == ExpandOn::Hover;
        // A file drag can only reach the island if the window is hit-testable: while the button
        // is held with the pointer on the collapsed island, stop being click-through.
        // The zone is generous (a drag is aimed less precisely than a hover) and, while the launcher
        // is open, ignored: the panel takes the pointer.
        let drag_armed = self.cfg.shelf_peek
            && !self.game_bar
            && !self.lau_tall
            && win::lmb_down()
            && self.hot_rect().inflate(24.0).contains(self.cursor.0, self.cursor.1);
        self.win.set_click_through(self.game_bar || (hover_mode && self.peek_link().is_none() && !drag_armed));
        #[cfg(target_os = "linux")]
        self.sync_input();

        // Render at most `fps_cap` times per second.
        let min_iv = Duration::from_secs_f32(1.0 / self.cfg.fps_cap.max(1) as f32);
        let mut wait_render = None;
        // Only `render` shows a mirror, but hiding must not wait for a repaint that may never come.
        self.hide_unwanted_mirrors();
        if self.dirty {
            if !self.on_screen() {
                self.dirty = false; // hidden behind a full-screen app: nothing to paint
            } else {
                let since = now.saturating_duration_since(self.last_render);
                if since + Duration::from_millis(1) >= min_iv {
                    self.render(now);
                } else {
                    wait_render = Some(min_iv - since);
                }
            }
        }

        let still_moving = self.any_moving();
        // One more pass once everything has settled: `follow_pointer` may be waiting for that.
        let just_settled = self.was_moving && !still_moving && !self.mirrors.is_empty();
        self.was_moving = still_moving;
        if still_moving || just_settled {
            return Next::Frame;
        }
        if let Some(d) = wait_render {
            return Next::At(d);
        }
        if !self.expanded && self.peek.is_none() && !self.dirty && !self.trimmed {
            win::trim_memory();
            self.trimmed = true;
        }
        match self.next_deadline(now) {
            Some(d) => Next::At(d),
            None => Next::Idle,
        }
    }

    /// Linux has no "click-through except while hovered": instead the window is told which part of
    /// it takes the pointer, whether it needs the keyboard and whether it belongs above
    /// full-screen windows.
    #[cfg(target_os = "linux")]
    fn sync_input(&mut self) {
        let area = if self.game_bar {
        None
        } else if self.lau_open {
            Some(layout::pill_rect(
                self.cfg.style,
                launcher::PANEL_W,
                self.launcher.height(),
            ).inflate(8.0))
        } else if self.expanded {
            Some(self.geo.pill.inflate(10.0))
        } else if self.tucked() {
            Some(self.tucked_rect())
        } else {
            Some(self.hot_rect())
        };
        let typing = self.lau_open
            || (self.expanded
                && (self.search_active
                    || self.task_active
                    || self.edit_setting.is_some()
                    || self.nearby_view.as_ref().is_some_and(|t| t.pin.is_some())));
        self.win.set_input(area, typing, self.game_bar || !self.cfg.hide_fullscreen);
        for (m, _) in &mut self.mirrors {
            let pill = layout::pill_rect(self.cfg.style, COLLAPSED.0, COLLAPSED.1);
            m.set_input(pill);
        }
    }

    fn any_moving(&self) -> bool {
        !(self.sw.at_rest()
            && self.sh.at_rest()
            && self.peek_s.at_rest()
            && self.tab_s.at_rest()
            && self.scroll_s.at_rest()
            && self.sscroll_s.at_rest()
            && self.shelf_s.at_rest()
            && self.press_s.at_rest()
            && self.lau_s.at_rest()
            && self.hide_s.at_rest()
            && self.gauge.iter().all(|g| g.at_rest()))
    }

    fn step_springs(&mut self, now: Instant) -> bool {
        let mut dt = now.saturating_duration_since(self.last_step).as_secs_f32();
        if !self.was_moving {
            dt = dt.min(1.0 / 60.0); // first frame after idle: do not jump ahead
        }
        self.last_step = now;
        let mut moving = false;
        for s in [
            &mut self.sw,
            &mut self.sh,
            &mut self.peek_s,
            &mut self.tab_s,
            &mut self.scroll_s,
            &mut self.sscroll_s,
            &mut self.shelf_s,
            &mut self.press_s,
            &mut self.lau_s,
            &mut self.hide_s,
        ] {
            if !s.at_rest() {
                s.step(dt);
                moving = true;
            }
        }
        for s in self.gauge.iter_mut() {
            if !s.at_rest() {
                s.step(dt);
                moving = true;
            }
        }
        moving
    }

    fn apply_targets(&mut self) {
        let want_peek = !self.expanded && !self.lau_open && self.peek.is_some();
        let (w, h) = if self.lau_open {
            (launcher::PANEL_W, self.launcher.height())
        } else if self.expanded {
            EXPANDED
        } else if want_peek {
            PEEK
        } else {
            COLLAPSED
        };
        self.sw.set_target(w);
        self.sh.set_target(h);
        self.peek_s.set_target(if want_peek { 1.0 } else { 0.0 });
        self.hide_s.set_target(if self.tucked() { 1.0 } else { 0.0 });
        self.lau_s.set_target(if self.lau_open { 1.0 } else { 0.0 });
        self.tab_s.set_target(self.tab.index() as f32);
        let list_len = if self.tab == Tab::Tasks { self.tasks.len() } else { self.filtered_clip().len() };
        let max_scroll = list_len.saturating_sub(CLIP_VISIBLE_ROWS) as f32;
        self.scroll_target = self.scroll_target.clamp(0.0, max_scroll);
        self.scroll_s.set_target(self.scroll_target);
        let max_s = settings::Page::new(self.settings_cat, &self.cfg).max_scroll();
        self.sscroll_target = self.sscroll_target.clamp(0.0, max_s);
        self.sscroll_s.set_target(self.sscroll_target);
        self.shelf_target = self.shelf_target.clamp(0.0, shelf::max_scroll(self.shelf.len()));
        self.shelf_s.set_target(self.shelf_target);
    }

    // ------------------------------------------------------- hover / modes
    /// Hot zone (logical window coordinates) that opens the island: the pill plus a small margin,
    /// reaching up to the screen edge so a fast flick to y = 0 still counts.
    fn hot_rect(&self) -> Rect {
        let (w, h) = if self.peek.is_some() { PEEK } else { COLLAPSED };
        let base = layout::pill_rect(self.cfg.style, w, h);
        Rect::new(base.x - 8.0, 0.0, base.w + 16.0, base.bottom() + 4.0)
    }
    fn tucked_rect(&self) -> Rect {
    let width = 48.0;
    let height = 4.0;

    let base = layout::pill_rect(self.cfg.style, COLLAPSED.0, COLLAPSED.1);

    Rect::new(
        base.x + (base.w - width) / 2.0,
        0.0,
        width,
        height,
    )
    }

    fn update_hover(&mut self, now: Instant) {
        if self.lau_open {
            // The launcher owns the pointer: no island hover / collapse logic; a moving pointer
            // selects the row under it.
            self.reveal.reset();
            self.hover_since = None;
            self.leave_since = None;
            self.hover = Hit::None;
            self.update_launcher_hover();
            return;
        }
        if !self.win.is_visible() || self.game_bar {
            // Click-through and mouse-blind by design while the game bar is up.
            self.reveal.reset();
            self.hover_since = None;
            return;
        }
        let (cx, cy) = self.cursor;
        self.update_reveal(now, cx, cy);
        if !self.expanded && self.peek_link().is_some() {
            // A clickable notification peek: hovering must not turn it into the expanded island.
            self.hover_since = None;
        } else if !self.expanded {
            if self.hot_rect().contains(cx, cy) && self.reachable() {
                let since = *self.hover_since.get_or_insert(now);
                if self.cfg.expand_on == ExpandOn::Hover && now.saturating_duration_since(since) >= ms(self.cfg.hover_delay_ms) {
                    self.expand();
                }
            } else {
                self.hover_since = None;
            }
        } else {
            let zone = self.geo.pill.inflate(10.0);
            // A transfer waiting for Accept / Decline keeps the island open, even when the
            // pointer is not on it: otherwise the question would disappear unanswered.
            if self.pinned || self.nearby_ask.is_some() || self.demo_holding() || zone.contains(cx, cy) {
                self.leave_since = None;
            } else {
                let since = *self.leave_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= ms(self.cfg.collapse_delay_ms) {
                    self.collapse();
                }
            }
            if self.setup.is_some() {
                let over = self.setup_hit(cx, cy);
                if over != self.setup_hover {
                    self.setup_hover = over;
                    self.dirty = true;
                }
            }
            let h = if self.expanded && self.setup.is_none() && self.sh.pos > EXPANDED.1 * 0.8 {
                self.hit_at(cx, cy)
            } else {
                Hit::None
            };
            if !same_hit(h, self.hover) {
                self.hover = h;
                self.dirty = true;
            }
        }
    }

    /// Absolute history indices of the entries that match the current search text, in display
    /// order. `Hit::Row` carries a position into *this* list, never a raw history index.
    fn filtered_clip(&self) -> Vec<usize> {
        self.clip.filter(&self.search)
    }

    /// What is under (x, y) on the current tab (logical window coordinates).
    fn hit_at(&self, x: f32, y: f32) -> Hit {
        let (scroll, rows) = match self.tab {
            Tab::Settings => (self.sscroll_s.pos, 0),
            Tab::Clipboard => (self.scroll_s.pos, self.filtered_clip().len()),
            Tab::Shelf => (self.shelf_s.pos, self.shelf.len()),
            Tab::Tasks => (self.scroll_s.pos, self.tasks.len()),
            _ => (self.scroll_s.pos, self.clip.len()),
        };
        let page = settings::Page::new_with_search(self.settings_cat, &self.cfg, &self.settings_search);
        // The incoming card covers the tile strip; its buttons win over anything under them.
        if self.tab == Tab::Shelf && self.nearby_ask.is_some() {
            let a = layout::ask_geo(self.geo.content);
            if a.accept.contains(x, y) {
                return Hit::AskAccept;
            }
            if a.decline.contains(x, y) {
                return Hit::AskDecline;
            }
            if a.card.contains(x, y) {
                return Hit::Body;
            }
        }
        let hit = layout::hit_test(&self.geo, self.tab, x, y, scroll, rows, &page);
        if self.tab != Tab::Agenda || hit != Hit::Body {
            return hit;
        }
        // The Agenda tab reuses the header's left slot for the month planner and adds controls of
        // its own; the layout stays the single source of truth for where they are.
        if self.geo.clear.contains(x, y) && self.agenda_state() != ui::AgendaState::NoSource {
            return Hit::AgendaMonth;
        }
        if self.agenda_can_connect() && layout::agenda_connect_rect(self.geo.content).contains(x, y) {
            return Hit::AgendaConnect;
        }
        if self.agenda_view == ui::AgendaView::Month {
            let g = layout::agenda_geo(self.geo.content, agenda::weeks(&self.agenda_cells));
            if g.prev.contains(x, y) {
                return Hit::AgendaPrev;
            }
            if g.next.contains(x, y) {
                return Hit::AgendaNext;
            }
            for (i, r) in g.cells.iter().enumerate() {
                if r.contains(x, y) && self.agenda_cells.get(i).is_some_and(|c| c.day != 0) {
                    return Hit::AgendaDay(i);
                }
            }
            if g.panel.contains(x, y) {
                return Hit::AgendaOpenDay;
            }
        }
        hit
    }

    pub(crate) fn expand(&mut self) {
        if self.expanded || self.lau_open {
            return;
        }
        self.expanded = true;
        self.sounds.opened(); // opening the island also dismisses a ringing alarm
        self.sounds.ui(Sound::Open, Instant::now());
        self.peek = None;
        self.hover_since = None;
        self.leave_since = None;
        self.trimmed = false;
        self.dirty = true;
        if self.tab == Tab::System {
            self.sample_now();
        }
        if self.tab == Tab::Shelf {
            self.shelf_prune();
            self.ensure_nearby();
        }
        if self.tab == Tab::Agenda {
            self.refresh_agenda_view();
        }
        if self.tab == Tab::Home {
            self.refresh_agenda_view();
        }
    }

    pub(crate) fn collapse(&mut self) {
        self.edit_setting = None;
        // Closing the island declines a transfer that was waiting for an answer.
        self.answer_incoming(false);
        self.expanded = false;
        self.sounds.ui(Sound::Close, Instant::now());
        self.hover = Hit::None;
        self.leave_since = None;
        self.trimmed = false;
        self.dirty = true;
    }

    fn toggle_pin(&mut self) {
        self.pinned = !self.pinned;
        if self.pinned {
            self.expand();
        } else {
            self.leave_since = None; // the hover logic starts the collapse countdown if needed
        }
        self.dirty = true;
    }

    pub(crate) fn set_tab(&mut self, t: Tab) {
        if t == self.tab {
            return;
        }
        if t != Tab::Settings {
            self.edit_setting = None;
        }
        if t == Tab::Shelf {
            self.ensure_nearby();
        }
        if self.tab == Tab::Clipboard {
            self.search_active = false; // leaving the tab drops the search box's keyboard focus
        }
        if self.tab == Tab::Tasks {
            self.task_active = false;
        }
        if self.tab == Tab::Settings {
            self.search_active = false; // leaving the tab drops the search box's keyboard focus
            self.settings_search.clear();
        }
        // The clipboard list and the task list share one scroll position.
        if t == Tab::Tasks || self.tab == Tab::Tasks {
            self.scroll_target = 0.0;
        }
        self.tab = t;
        if t == Tab::System {
            self.sample_now();
        }
        if t == Tab::Shelf {
            self.shelf_prune();
        }
        if t == Tab::Agenda {
            self.refresh_agenda_view();
        }
        if t == Tab::Home {
            self.refresh_agenda_view();
        }
        if t == Tab::Settings {
            self.autostart = win::autostart_enabled(); // may have been changed from the tray menu
            self.open_settings_cat(None); // always start on the category cards
        }
        self.dirty = true;
    }

    /// Shows a peek; `false` when it was skipped (island open, launcher open, Do not disturb).
    fn start_peek(&mut self, info: PeekInfo, for_ms: u64, now: Instant) -> bool {
        if self.expanded || self.lau_open {
            return false;
        }
        let quiet = matches!(
            info.kind,
            PeekKind::Track | PeekKind::Clip | PeekKind::Notification | PeekKind::Bluetooth(_)
                | PeekKind::Privacy(_)
                | PeekKind::Download(_)
                | PeekKind::Wifi(_)
                | PeekKind::Weather(_)
        );
        if quiet && self.dnd_active() {
            return false;
        }
        self.peek = Some((info, now + Duration::from_millis(for_ms)));
        self.trimmed = false;
        self.dirty = true;
        true
    }

    /// A peek from the dev console (`demo`): shown no matter what â€” the island may be open, Do not
    /// disturb may be on and its type switched off â€” because there is no real event behind it and
    /// the whole point is to see it. demo
    #[cfg(devconsole)]
    pub(crate) fn demo_peek(&mut self, info: PeekInfo, for_ms: u64, now: Instant) {
        self.expanded = false; // a peek only draws on the collapsed pill
        self.peek = Some((info, now + Duration::from_millis(for_ms)));
        self.trimmed = false;
        self.dirty = true;
    }

    /// A short real countdown from the dev console (`demo`): the Timer tab then ticks, drains its
    /// ring and rings at zero on its own, which a still peek cannot show. demo
    #[cfg(devconsole)]
    pub(crate) fn demo_timer(&mut self, secs: u64, now: Instant) {
        self.timer_mode = TimerMode::Countdown;
        self.timer.start_secs(secs, self.clock_ms(now));
        self.last_timer_secs = u64::MAX;
        self.expand();
        self.set_tab(Tab::Timer);
        self.dirty = true;
    }

    /// Whether a running demo holds the island open (always `false` in a normal build). demo
    #[cfg(devconsole)]
    fn demo_holding(&self) -> bool {
        self.demo_hold
    }
    #[cfg(not(devconsole))]
    fn demo_holding(&self) -> bool {
        false
    }

    /// Stand in a fixed set of file hits (`demo`), or `None` for the real ones. demo
    #[cfg(devconsole)]
    pub(crate) fn demo_set_files(&mut self, files: Option<Vec<String>>) {
        self.demo_files = files;
        if self.lau_open {
            self.refresh_launcher(false);
        }
    }

    /// Hold the island open / let it go again (dev console): the tab walk must not be cut short by
    /// the automatic collapse in the pauses between its posts. demo
    #[cfg(devconsole)]
    pub(crate) fn demo_set_hold(&mut self, hold: bool) {
        self.demo_hold = hold;
        if hold {
            self.leave_since = None;
            self.hover_since = None;
        }
        self.dirty = true;
    }

    /// The launcher from the dev console (`demo`): spring out the search panel, so it can be shown
    /// without the hotkey and without a keyboard. demo
    #[cfg(devconsole)]
    pub(crate) fn demo_launcher_open(&mut self, now: Instant) {
        self.open_launcher(now);
    }

    /// Fold the launcher away again and hand the keyboard back. demo
    #[cfg(devconsole)]
    pub(crate) fn demo_launcher_close(&mut self) {
        self.close_launcher(true);
    }

    /// Type one character into the launcher's field. demo
    #[cfg(devconsole)]
    pub(crate) fn demo_launcher_char(&mut self, c: char, now: Instant) {
        if self.lau_open {
            self.on_launcher_char(c, now);
        }
    }

    /// One navigation key in the launcher (arrows, Tab, Backspace, Esc). Not Enter: a demo may show
    /// the list, but must never launch, open or paste anything by itself. demo
    #[cfg(devconsole)]
    pub(crate) fn demo_launcher_key(&mut self, vk: usize, now: Instant) {
        if !self.lau_open {
            return;
        }
        let nav = matches!(
            vk,
            VK_DOWN | VK_UP | VK_LEFT | VK_RIGHT | VK_TAB | VK_BACK | VK_ESCAPE | VK_NEXT | VK_PRIOR | VK_HOME | VK_END
        );
        if nav {
            self.on_launcher_key(vk, now);
        }
    }

    fn dnd_active(&self) -> bool {
        match self.cfg.dnd {
            Dnd::Off => false,
            Dnd::On => true,
            Dnd::Games => self.game_bar || self.fs_hidden || win::fullscreen_blocked() != Blocked::Nowhere,
        }
    }

    /// An event sound (`bit` = its chip in Settings > Sounds). Quiet events respect Do not disturb,
    /// exactly like their peeks do.
    fn event_sound(&mut self, bit: u8, s: Sound, quiet: bool, now: Instant) {
        if quiet && self.dnd_active() {
            return;
        }
        self.sounds.event(bit, s, now);
    }

    /// Refresh the account's calendar list for the Data page's calendar switches. Throttled to one
    /// read per five minutes, and only when a Google calendar is in use.
    fn ensure_calendars(&mut self) {
        if agenda::source_of(&self.cfg.agenda_source) != agenda::Source::Google {
            return;
        }
        let Some((id, secret)) = google::credentials(&self.cfg.google_client_id, &self.cfg.google_client_secret) else {
            return;
        };
        let t = unix_now();
        if t.saturating_sub(self.calendars_try) < 300 {
            return;
        }
        self.calendars_try = t;
        win::spawn_calendar_list(self.win.hwnd, self.inbox.clone(), id, secret);
    }

    /// Open a Settings category (`None` = back to the cards) from the top.
    fn open_settings_cat(&mut self, cat: Option<settings::Cat>) {
        if cat == Some(settings::Cat::Data) {
            self.ensure_calendars();
        }
        self.settings_cat = cat;
        self.edit_setting = None;
        self.sscroll_target = 0.0;
        self.sscroll_s.snap(0.0);
        self.hover = Hit::None;
        self.dirty = true;
    }

    /// A click in the tab's text field puts the caret where the click landed.
    fn place_field_caret(&mut self, x: f32) {
        let r = self.geo.search;
        let (text, at, origin, max_w) = if self.tab == Tab::Tasks {
            (&self.task_input, self.task_caret, r.x + 28.0, r.w - 76.0)
        } else if self.tab == Tab::Settings {
            (&self.settings_search, self.settings_caret, r.x + 26.0, r.w - 60.0)
        } else {
            (&self.search, self.search_caret, r.x + 26.0, r.w - 60.0)
        };
        let c = ui::field_caret_at(&mut self.cv, text, at, max_w, 12.5, x - origin);
        if self.tab == Tab::Tasks {
            self.task_caret = c;
        } else if self.tab == Tab::Settings {
            self.settings_caret = c;
        } else {
            self.search_caret = c;
        }
        self.dirty = true;
    }

    /// A Settings search result was clicked: open its category and scroll straight to its row.
    fn open_search_result(&mut self, i: usize) {
        let hits = settings::search(&self.settings_search, &self.cfg);
        let Some(hit) = hits.get(i) else { return };
        let cat = hit.cat;
        let row = hit.index;
        self.open_settings_cat(Some(cat));
        let max = settings::Page::new(Some(cat), &self.cfg).max_scroll();
        self.sscroll_target = (row as f32).min(max);
        self.sscroll_s.snap(self.sscroll_target);
    }

    /// AUMID of the app the current (notification) peek opens when clicked.
    fn peek_link(&self) -> Option<&str> {
        self.peek.as_ref().and_then(|(p, _)| p.open.as_deref())
    }

    // ------------------------------------------------------------- devices
    fn on_volume(&mut self, pct: u32, muted: bool, now: Instant) {
        if !self.cfg.volume_peek {
            return;
        }
        let line2 = if muted { "Muted".to_string() } else { format!("{pct}%") };
        let mut info = PeekInfo::new(PeekKind::Volume(muted), "Volume".to_string(), line2);
        info.level = Some(pct as f32 / 100.0);
        self.start_peek(info, VOLUME_PEEK_MS, now);
    }

    fn on_brightness(&mut self, pct: u32, now: Instant) {
        // Registration (and power-plan switches) re-send the current value: only real changes peek.
        let changed = self.brightness.is_some_and(|b| b != pct);
        self.brightness = Some(pct);
        if !changed || !self.cfg.brightness_peek {
            return;
        }
        let mut info = PeekInfo::new(PeekKind::Brightness, "Brightness".to_string(), format!("{pct}%"));
        info.level = Some(pct as f32 / 100.0);
        self.start_peek(info, VOLUME_PEEK_MS, now);
    }

    fn on_lock_settled(&mut self, vk: u16, now: Instant) {
        if !self.cfg.lock_peek {
            return;
        }
        let on = win::lock_key_on(vk);
        let caps = vk == VK_CAPITAL;
        let l1 = if caps { "Caps Lock" } else { "Num Lock" };
        let info = PeekInfo::new(PeekKind::Lock(caps, on), l1.to_string(), if on { "On" } else { "Off" }.to_string());
        self.start_peek(info, LOCK_PEEK_MS, now);
    }

    fn on_privacy(&mut self, now: Instant) {
        let cur = self.privacy.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let prev = std::mem::replace(&mut self.in_use, cur.clone());
        self.dirty = true;
        if !self.cfg.privacy_dot {
            return;
        }
        let pair = |u: &InUse| (u.mic.clone(), u.cam.clone());
        let (p, c) = (pair(&prev), pair(&cur));
        let started = activity::privacy_start((p.0.as_deref(), p.1.as_deref()), (c.0.as_deref(), c.1.as_deref()));
        if let Some((device, app)) = started {
            let (cam, title) = match device {
                Device::Camera => (true, "Camera in use"),
                Device::Microphone => (false, "Microphone in use"),
            };
            self.start_peek(PeekInfo::new(PeekKind::Privacy(cam), title.to_string(), app), PEEK_MS, now);
        }
    }

    /// Starts a calendar read unless none is configured, one is running, or the last good read
    /// is younger than `max_age` seconds.
    fn ensure_agenda(&mut self, max_age: u64) {
        let source = agenda::source_of(&self.cfg.agenda_source);
        if source == agenda::Source::None {
            return;
        }
        if self.agenda_busy {
            // Dropping this request would leave a stale failure on screen (e.g. a read started
            // before sign-in); run it once the running fetch has answered instead.
            self.agenda_queued = true;
            return;
        }
        let t = unix_now();
        let fresh = self.agenda_ok.is_some_and(|o| t.saturating_sub(o) < max_age);
        let just_tried = self.agenda_try.is_some_and(|o| t.saturating_sub(o) < 20);
        if fresh || just_tried {
            return;
        }
        self.agenda_busy = true;
        self.agenda_try = Some(t);
        win::spawn_agenda_fetch(
            self.win.hwnd,
            self.inbox.clone(),
            source,
            google::credentials(&self.cfg.google_client_id, &self.cfg.google_client_secret).unwrap_or_default(),
            google::calendar_ids(&self.cfg.google_calendars),
        );
    }

    /// Starts a weather read when a position is set, the island is on screen and the last reading
    /// is older than the refresh interval.
    fn ensure_weather(&mut self) {
        let (Some(lat), Some(lon)) = (self.cfg.weather_lat, self.cfg.weather_lon) else { return };
        if self.weather_busy || !self.win.is_visible() {
            return;
        }
        let t = unix_now();
        if !weather::should_fetch(self.weather_ok, self.weather_try, t) {
            return;
        }
        self.weather_busy = true;
        self.weather_try = Some(t);
        win::spawn_weather_fetch(self.win.hwnd, self.inbox.clone(), lat, lon, self.cfg.weather_units);
    }

    /// Opening the Agenda tab: refresh stale data and rebuild the rows.
    fn refresh_agenda_view(&mut self) {
        self.ensure_agenda(300);
        self.ensure_weather();
        self.agenda_rows_min = u64::MAX;
        self.agenda_view_min = u64::MAX;
    }

    /// Starts a calendar read unless none is configured, one is running, or the last good read
    /// is younger than `max_age` seconds.
    fn agenda_state(&self) -> ui::AgendaState {
        if agenda::source_of(&self.cfg.agenda_source) == agenda::Source::None {
            ui::AgendaState::NoSource
        } else if self.agenda_ok.is_none() {
            if self.agenda_failed {
                ui::AgendaState::Failed
            } else {
                ui::AgendaState::Loading
            }
        } else {
            ui::AgendaState::Ready
        }
    }

    /// No calendar at all, or a Google sign-in that stopped working: the Agenda tab offers
    /// "Connect Google" (or "Reconnect") instead of a dead end.
    fn agenda_can_connect(&self) -> bool {
        let source = agenda::source_of(&self.cfg.agenda_source);
        source == agenda::Source::None || (source == agenda::Source::Google && self.agenda_failed)
    }

    /// "Connect Google" in the Agenda tab: the wizard opens at its Google step, so the user never
    /// has to find the tray menu or the config file. With the OAuth client already saved, the
    /// sign-in starts immediately; otherwise the same step explains the one-time client first.
    fn connect_google(&mut self, now: Instant) {
        if self.setup.is_some() || self.game_bar {
            return;
        }
        let creds = google::credentials(&self.cfg.google_client_id, &self.cfg.google_client_secret);
        let mut s = Setup::at(setup::Step::Google);
        if let Some((id, secret)) = creds {
            s.sign = setup::SignState::Waiting;
            win::spawn_google_signin(self.win.hwnd, self.setup_inbox.clone(), id, secret);
        }
        self.setup = Some(s);
        self.setup_hover = None;
        self.peek = None;
        self.pinned = true;
        self.expand();
        self.sounds.ui(Sound::Open, now);
        self.dirty = true;
    }

    /// Header button of the Agenda tab: list -> month planner -> back.
    fn agenda_toggle_month(&mut self) {
        match self.agenda_view {
            ui::AgendaView::List => {
                let t = unix_now() as i64 + win::local_utc_offset();
                let (y, m, d) = agenda::civil_from_days(t.div_euclid(86_400));
                self.agenda_year = y;
                self.agenda_month = m;
                self.agenda_day = d;
                self.agenda_sel = d;
                self.agenda_view = ui::AgendaView::Month;
            }
            ui::AgendaView::Month => self.agenda_view = ui::AgendaView::List,
            ui::AgendaView::Day => {
                // Back to the grid with the day that was open selected.
                self.agenda_sel = self.agenda_day;
                self.agenda_view = ui::AgendaView::Month;
            }
        }
        self.agenda_view_min = u64::MAX;
        self.dirty = true;
    }

    fn agenda_shift_month(&mut self, delta: i64) {
        let mut year = self.agenda_year;
        let mut month = self.agenda_month + delta;
        while month < 1 {
            month += 12;
            year -= 1;
        }
        while month > 12 {
            month -= 12;
            year += 1;
        }
        self.agenda_year = year;
        self.agenda_month = month;
        // Keep today selected when the new month is the current one; otherwise start at the 1st.
        let today = unix_now() as i64 + win::local_utc_offset();
        let (ty, tm, td) = agenda::civil_from_days(today.div_euclid(86_400));
        self.agenda_sel = if (ty, tm) == (year, month) { td } else { 1 };
        self.agenda_view = ui::AgendaView::Month;
        self.agenda_view_min = u64::MAX;
        self.dirty = true;
    }

    /// A click on a day cell: show that day in the panel beside the grid.
    fn agenda_pick_day(&mut self, i: usize) {
        let Some(cell) = self.agenda_cells.get(i) else { return };
        if cell.day == 0 {
            return;
        }
        self.agenda_sel = cell.day as i64;
        self.agenda_view_min = u64::MAX;
        self.dirty = true;
    }

    /// A click on the day panel: the full list for the selected day.
    fn agenda_open_day(&mut self) {
        self.agenda_day = self.agenda_sel;
        self.agenda_view = ui::AgendaView::Day;
        self.agenda_view_min = u64::MAX;
        self.dirty = true;
    }

    /// Month cells and the day list, rebuilt when the minute changes or after a click.
    fn agenda_view_now(&mut self) {
        if self.agenda_view == ui::AgendaView::List {
            return;
        }
        let t = unix_now();
        if self.agenda_view_min == t / 60 {
            return;
        }
        self.agenda_view_min = t / 60;
        let offset = win::local_utc_offset();
        self.agenda_month_title = agenda::month_title(self.agenda_year, self.agenda_month);
        self.agenda_cells =
            agenda::month_grid(&self.agenda_events, self.agenda_year, self.agenda_month, t as i64, offset, self.cfg.week_start);
        if self.agenda_view == ui::AgendaView::List {
            return;
        }
        // The month view's panel and the day view share this block; only the chosen day differs.
        let day = if self.agenda_view == ui::AgendaView::Day { self.agenda_day } else { self.agenda_sel };
        self.agenda_day_rows.clear();
        self.agenda_day_more = 0;
        let days = agenda::days_from_civil(self.agenda_year, self.agenda_month, day);
        self.agenda_day_title = agenda::date_title(days);
        let occs = agenda::on_day(
            &self.agenda_events,
            self.agenda_year,
            self.agenda_month,
            day,
            offset,
            9,
        );
        self.agenda_day_more = occs.len().saturating_sub(4);
        for o in occs.into_iter().take(4) {
            self.agenda_day_rows.push(ui::AgendaRow {
                day: String::new(),
                time: agenda::time_label(&o, t as i64, offset, self.cfg.clock_24h),
                running: !o.all_day && o.start <= t as i64 && o.end > t as i64,
                title: o.title,
            });
        }
    }

    /// A calendar or weather fetch finished.
    fn on_agenda_data(&mut self, now: Instant) {
        let (cal, wx, cals) = {
            let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
            (inbox.agenda.take(), inbox.weather.take(), inbox.calendars.take())
        };
        let t = unix_now();
        if let Some(list) = cals {
            if list != self.cfg.google_calendar_list {
                self.cfg.google_calendar_list = list;
                config::save(&self.cfg);
                self.dirty = true;
            }
        }
        if let Some(result) = cal {
            self.agenda_busy = false;
            match result {
                Some(data) => {
                    self.agenda_events = match data {
                        agenda::AgendaData::Ics(text) => agenda::parse(&text, win::local_utc_offset()),
                        agenda::AgendaData::Events(events) => events,
                    };
                    self.agenda_ok = Some(t);
                    self.agenda_failed = false;
                }
                None => self.agenda_failed = true,
            }
            let retry = if self.agenda_failed { 5 * 60 } else { 30 * 60 };
            self.agenda_refresh_at = self.cfg.agenda_peek.then(|| now + Duration::from_secs(retry));
            self.agenda_rows_min = u64::MAX;
            self.update_agenda_alert(now);
            self.dirty = true;
            if std::mem::take(&mut self.agenda_queued) {
                self.agenda_try = None;
                self.ensure_agenda(0);
            }
        }
        if let Some(result) = wx {
            self.weather_busy = false;
            let mut next = weather::RETRY_SECS;
            if let Some(w) = result {
                self.weather_ok = Some(t);
                let offset = win::local_utc_offset();
                if self.cfg.weather_peek && weather::peek_due(self.weather_peek_day, t, offset) {
                    let (l1, l2) = weather::peek_lines(&w);
                    let kind = PeekKind::Weather(weather::describe(w.code).1);
                    if self.start_peek(PeekInfo::new(kind, l1, l2), PEEK_MS, now) {
                        self.weather_peek_day = Some(weather::day_of(t, offset));
                    }
                }
                next = weather::secs_to_next_day(t, offset) + 60;
                self.weather = Some(w);
            }
            self.weather_refresh_at = self.cfg.weather_peek.then(|| now + Duration::from_secs(next));
            self.dirty = true;
        }
    }

    /// Announces the next event once its lead time has begun and arms the wake-up for the one
    /// after. A snoozed peek whose delay has elapsed takes priority over a fresh lead-time alert.
    fn update_agenda_alert(&mut self, now: Instant) {
        self.agenda_alert_at = None;
        let t = unix_now() as i64;
        if self.show_due_snooze(now, t) {
            return;
        }
        let mut next_at = self.agenda_snoozed.iter().map(|s| s.until).min();
        if self.cfg.agenda_peek && !self.agenda_events.is_empty() {
            self.agenda_alerted.retain(|&s| s > t - 86_400);
            let upcoming = agenda::upcoming(&self.agenda_events, t, win::local_utc_offset(), 2, 12);
            let lead = self.cfg.agenda_lead_min as i64 * 60;
            if let Some(alert) = agenda::pending_alert(&upcoming, t, lead, &self.agenda_alerted) {
                if alert.at > t {
                    next_at = Some(next_at.map_or(alert.at, |n| n.min(alert.at)));
                } else if self.expanded || self.lau_open {
                    next_at = Some(next_at.map_or(t + 5, |n| n.min(t + 5))); // try again when it has closed
                } else {
                    let mut detail = agenda::starts_in(alert.occ.start, t);
                    if !alert.occ.location.is_empty() {
                        detail.push_str(" \u{b7} ");
                        detail.push_str(&alert.occ.location);
                    }
                    self.agenda_peek_occ = Some(alert.occ.clone());
                    self.start_peek(PeekInfo::new(PeekKind::Agenda, alert.occ.title.clone(), detail), 6000, now);
                    self.agenda_alerted.push(alert.occ.start);
                    self.update_agenda_alert(now);
                    return;
                }
            }
        }
        if let Some(at) = next_at {
            self.agenda_alert_at = Some(now + Duration::from_secs((at - t).max(0) as u64));
        }
    }

    /// Re-shows the earliest snoozed peek whose delay has elapsed, if any. Returns whether one was
    /// handled (shown, or held off because the island is open) so the caller skips the normal
    /// lead-time alert this tick.
    fn show_due_snooze(&mut self, now: Instant, t: i64) -> bool {
        let Some(occ) = agenda::due_snoozes(&self.agenda_snoozed, t).into_iter().next() else { return false };
        if self.expanded || self.lau_open {
            self.agenda_alert_at = Some(now + Duration::from_secs(5)); // try again when it has closed
            return true;
        }
        self.agenda_snoozed.retain(|s| s.occ != occ);
        let mut detail = agenda::starts_in(occ.start, t);
        if !occ.location.is_empty() {
            detail.push_str(" \u{b7} ");
            detail.push_str(&occ.location);
        }
        self.agenda_peek_occ = Some(occ.clone());
        self.start_peek(PeekInfo::new(PeekKind::Agenda, occ.title.clone(), detail), 6000, now);
        true
    }

    /// Puts off the Agenda peek currently showing: dismisses it and schedules it to peek again
    /// `minutes` from now. Does nothing if no Agenda peek is up (the button should not be hit then).
    fn snooze_agenda(&mut self, minutes: u32, now: Instant) {
        if let Some(occ) = self.agenda_peek_occ.take() {
            self.agenda_snoozed.push(agenda::Snooze { occ, until: agenda::snooze_until(unix_now() as i64, minutes) });
        }
        self.peek = None;
        self.dirty = true;
        self.update_agenda_alert(now);
    }

    /// Rows for the Agenda tab, recomputed once a minute while it is showing.
    fn agenda_rows_now(&mut self) {
        let t = unix_now();
        if self.agenda_rows_min == t / 60 {
            return;
        }
        self.agenda_rows_min = t / 60;
        let offset = win::local_utc_offset();
        let mut last_day = String::new();
        self.agenda_rows = agenda::upcoming(&self.agenda_events, t as i64, offset, self.cfg.agenda_days as i64, 5)
            .into_iter()
            .map(|o| {
                let day = agenda::day_label(&o, t as i64, offset);
                let shown = if day == last_day { String::new() } else { day.clone() };
                last_day = day;
                ui::AgendaRow {
                    day: shown,
                    time: agenda::time_label(&o, t as i64, offset, self.cfg.clock_24h),
                    running: !o.all_day && o.start <= t as i64 && o.end > t as i64,
                    title: o.title,
                }
            })
            .collect();
    }

    /// Re-reads the downloads folder (a change notification, or the periodic rescan while a
    /// partial file exists) and peeks when a download starts moving or completes.
    fn on_downloads(&mut self, now: Instant) {
        self.dl_next = None;
        if !self.cfg.download_peek {
            self.downloads = Downloads::default();
            return;
        }
        let Some(dir) = devices::downloads_dir(&self.cfg.downloads_dir) else { return };
        let parts = devices::scan_downloads(&dir);
        let exists = |name: &str| dir.join(name).is_file();
        let ms = self.clock_ms(now);
        let events = self.downloads.observe(&parts, ms, &exists);
        for ev in events {
            match ev {
                activity::Event::Progress(p) => {
                    let (l1, l2) = activity::progress_lines(&p);
                    if p.fresh {
                        self.start_peek(PeekInfo::new(PeekKind::Download(false), l1, l2), PEEK_MS, now);
                    } else if let Some((info, _)) = &mut self.peek {
                        // Keep a running readout current without extending how long it shows.
                        if info.kind == PeekKind::Download(false) {
                            (info.line1, info.line2) = (l1, l2);
                            self.dirty = true;
                        }
                    }
                }
                activity::Event::Done { name, size } => {
                    let (l1, l2) = activity::done_lines(&name, size);
                    self.start_peek(PeekInfo::new(PeekKind::Download(true), l1, l2), PEEK_MS, now);
                }
            }
        }
        if !self.downloads.idle() {
            self.dl_next = Some(now + Duration::from_millis(activity::SCAN_EVERY_MS));
        }
    }

    /// The default connection changed, or a latency probe reported.
    fn on_wifi(&mut self, now: Instant) {
        let probe = self.wifi_probe.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let (Some((id, ms)), Some(ev @ WifiEvent::Connected { .. })) = (probe, &self.wifi_shown) {
            if id == self.wifi_probe_id {
                if let Some((info, _)) = &mut self.peek {
                    if info.kind == PeekKind::Wifi(true) {
                        info.line2 = activity::wifi_lines(ev, Some(ms)).1;
                        self.dirty = true;
                    }
                }
            }
        }
        let link = self.wifi_link.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let ms = self.clock_ms(now);
        let Some(ev) = self.wifi.observe(link, ms) else { return };
        self.wifi_shown = Some(ev.clone());
        if !self.cfg.wifi_peek {
            return;
        }
        let connected = matches!(ev, WifiEvent::Connected { .. });
        let (l1, l2) = activity::wifi_lines(&ev, None);
        self.start_peek(PeekInfo::new(PeekKind::Wifi(connected), l1, l2), PEEK_MS, now);
        if connected {
            self.wifi_probe_id += 1;
            let hwnd = self.win.hwnd;
            ping::probe(hwnd, self.cfg.ping_host.clone(), self.wifi_probe_id, self.wifi_probe.clone(), win::WM_APP_WIFI);
        }
    }

    fn on_bluetooth(&mut self, now: Instant) {
        let events = std::mem::take(&mut *self.bt.lock().unwrap_or_else(|e| e.into_inner()));
        for ev in events {
            let dup = self.last_bt.as_ref().is_some_and(|(e, t)| *e == ev && now.saturating_duration_since(*t) < BT_DEDUP);
            if dup || !self.cfg.bt_peek {
                continue;
            }
            let line2 = if ev.connected { "Connected" } else { "Disconnected" };
            let info = PeekInfo::new(PeekKind::Bluetooth(ev.connected), ev.name.clone(), line2.to_string());
            self.event_sound(sev::BLUETOOTH, Sound::Bluetooth, true, now);
            self.start_peek(info, PEEK_MS, now);
            self.last_bt = Some((ev, now));
        }
    }

    // ------------------------------------------------------------- sampling
    fn sample_now(&mut self) {
        self.update_game_workers();
        self.sampler.sample();
        self.frames = self.fps.stats();
        self.last_sample = Instant::now();
        let s = &self.sampler.stats;
        self.gauge[0].set_target(s.cpu / 100.0);
        self.gauge[1].set_target(s.ram_pct / 100.0);
        self.gauge[2].set_target(s.battery.map_or(0.0, |b| b as f32 / 100.0));
        self.dirty = true;
    }

    /// Network counters follow the "Live network speed" setting; the ETW frame tracker and the
    /// pinger only run while the game bar is on screen and shows their readout.
    fn update_game_workers(&mut self) {
        let items = self.cfg.game_items;
        self.sampler.set_net(self.cfg.net_speed);
        self.fps.set(self.game_bar && items & gb::FRAMES != 0);
        self.pinger.set(self.game_bar && items & gb::PING != 0, &self.cfg.ping_host);
        if self.fps.state != fps::State::Running {
            self.frames = None;
        }
    }

    // --------------------------------------------------------------- timers
    fn update_timers(&mut self, now: Instant) {
        if let Some((_, until)) = &self.peek {
            if now >= *until {
                self.peek = None;
                self.dirty = true;
            }
        }
        if let Some((vk, t)) = self.lock_check {
            if now >= t {
                self.lock_check = None;
                self.on_lock_settled(vk, now);
            }
        }
        if self.dl_next.is_some_and(|t| now >= t) {
            self.on_downloads(now);
        }
        if self.agenda_alert_at.is_some_and(|t| now >= t) {
            self.update_agenda_alert(now);
        }
        if self.agenda_refresh_at.is_some_and(|t| now >= t) {
            self.agenda_refresh_at = None;
            self.ensure_agenda(0);
        }
        if self.weather_refresh_at.is_some_and(|t| now >= t) {
            self.weather_refresh_at = None;
            self.weather_ok = None; // a new day: take a fresh reading
            self.ensure_weather();
        }
        if let Some(t) = self.press_until {
            if now >= t {
                self.press_until = None;
                self.press_s.set_target(0.0);
            }
        }
        if let Some((_, t0)) = self.flash {
            if now.saturating_duration_since(t0).as_secs_f32() > FLASH_SECS {
                self.flash = None;
                self.dirty = true;
            }
        }
        let want_sample = (self.expanded && self.tab == Tab::System) || self.game_bar;
        if want_sample && now.saturating_duration_since(self.last_sample) >= SAMPLE_EVERY {
            self.sample_now();
        }
        if self.cfg.idle_clock && Self::local_minute() != self.clock_min {
            self.dirty = true;
        }
        if self.desk_due.is_some_and(|t| now >= t) {
            self.scan_desk();
        }
        self.update_timer(now);
        self.update_tasks(now);
        self.update_chime(now);
        self.update_launcher_timers(now);
        if let Some(t0) = self.saved_at {
            if now.saturating_duration_since(t0).as_secs_f32() > SAVED_HOLD + SAVED_FADE {
                self.saved_at = None;
                self.dirty = true;
            }
        }
        if now.saturating_duration_since(self.last_housekeeping) >= HOUSEKEEPING_EVERY {
            self.last_housekeeping = now;
            self.housekeeping();
        }
    }

    /// Milliseconds on the app clock (what `Timer` is driven with).
    fn clock_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.start).as_millis() as u64
    }

    fn update_timer(&mut self, now: Instant) {
        let t = self.clock_ms(now);
        if self.timer.tick(t) {
            self.on_timer_done(now);
        }
        // The shown time only changes once per second: repaint exactly then, whichever mode
        // is currently on screen (the countdown, or the stopwatch while it is running).
        let secs = match self.timer_mode {
            TimerMode::Stopwatch => self.stopwatch.elapsed(t) / 1000,
            _ => self.timer.display_secs(t),
        };
        if secs != self.last_timer_secs {
            self.last_timer_secs = secs;
            if self.timer.running() || (self.timer_mode == TimerMode::Stopwatch && self.stopwatch.running()) {
                self.dirty = true;
            }
        }
        let due = take_due(&mut self.reminders, t);
        if !due.is_empty() {
            self.on_reminder_due(&due, now);
        }
    }

    /// Alerts for tasks that are about to be due or are due now.
    fn update_tasks(&mut self, now: Instant) {
        for alert in self.tasks.take_alerts(unix_now()) {
            let (kind, title) = match alert.kind {
                AlertKind::Soon => (PeekKind::Task(false), "Task due soon"),
                AlertKind::Due => (PeekKind::Task(true), "Task due"),
            };
            if alert.kind == AlertKind::Due {
                self.sounds.reminder(now);
            }
            self.start_peek(PeekInfo::new(kind, title.to_string(), alert.text), TIMER_PEEK_MS, now);
            self.dirty = true;
        }
    }

    /// Local wall-clock time in milliseconds.
    fn local_ms() -> i64 {
        let utc = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        utc + win::local_utc_offset() * 1000
    }

    /// The clock chime: due now, and not in the quiet hours or Do not disturb?
    fn update_chime(&mut self, now: Instant) {
        if self.row_note.is_some_and(|(_, _, until)| now >= until) {
            self.row_note = None;
            self.dirty = true;
        }
        if self.chime_checks.iter().any(|&t| now >= t) {
            self.chime_checks.retain(|&t| now < t);
            match self.sounds.chime_result(now) {
                Err(problem) => {
                    self.chime_checks.clear();
                    self.chime_problem(problem, now);
                }
                // It played: a later failure is news again.
                Ok(()) if self.chime_checks.is_empty() && self.chime_told != Some(chime::Problem::NoVoice) => self.chime_told = None,
                Ok(()) => {}
            }
        }
        if let Some((asked, preview)) = self.chime_asked {
            if now.saturating_duration_since(asked) >= SPEECH_MAX_WAIT {
                self.chime_asked = None; // the voice hangs: do without it
                self.play_chime(None, true, preview, now);
            }
        }
        let every = if self.cfg.sounds { self.cfg.chime_every } else { 0 };
        let local = Self::local_ms() / 1000;
        if !self.chime.tick(every, local, self.clock_ms(now)) {
            return;
        }
        let hour = (local.rem_euclid(86_400) / 3600) as u32;
        if !chime::is_quiet(hour, self.cfg.chime_quiet_from, self.cfg.chime_quiet_until) && !self.dnd_active() {
            self.start_chime(None, now);
        }
    }

    /// Announce the current time in the chosen style. The voice is prepared on another thread, so
    /// it is heard at `Ev::Speech`. `row` is the settings row that was clicked for it, if any.
    fn start_chime(&mut self, row: Option<settings::Id>, now: Instant) {
        let preview = row.is_some();
        self.chime_row = row;
        self.row_note = None;
        if self.cfg.chime_style == ChimeStyle::Tone {
            self.chime_asked = None;
            self.play_chime(None, false, preview, now);
            return;
        }
        let minute = Self::local_ms().div_euclid(60_000).rem_euclid(1440) as u32;
        self.chime_asked = Some((now, preview));
        let text = chime::phrase(minute / 60, minute % 60, self.cfg.chime_24h);
        speech::spawn(self.win.hwnd, self.speech_in.clone(), text, self.cfg.chime_male);
    }

    fn on_speech(&mut self, now: Instant) {
        let done = self.speech_in.lock().unwrap_or_else(|e| e.into_inner()).take();
        let (Some(wav), Some((asked, preview))) = (done, self.chime_asked.take()) else { return };
        if now.saturating_duration_since(asked) < SPEECH_MAX_WAIT {
            self.play_chime(wav.as_deref().filter(|b| sound::is_usable(b)), true, preview, now);
        }
    }

    /// Play the chime and tell the user if it cannot be heard, or (`want_voice`) not be spoken.
    fn play_chime(&mut self, speech: Option<&[u8]>, want_voice: bool, preview: bool, now: Instant) {
        let result = self.sounds.chime(speech, self.cfg.chime_style != ChimeStyle::Voice, preview, now);
        self.chime_checks = self.sounds.chime_checks(now).to_vec();
        match result {
            Err(problem) => {
                self.chime_checks.clear();
                self.chime_problem(problem, now);
            }
            Ok(()) if want_voice && speech.is_none() => self.chime_problem(chime::Problem::NoVoice, now),
            Ok(()) if self.chime_told == Some(chime::Problem::NoVoice) => self.chime_told = None,
            Ok(()) => {}
        }
    }

    /// Report a problem: in the settings row that was clicked, else as a peek (once per problem).
    fn chime_problem(&mut self, problem: chime::Problem, now: Instant) {
        if let Some(id) = self.chime_row {
            self.row_note = Some((id, problem.short(), now + ROW_NOTE));
        } else if self.chime_told != Some(problem) {
            let (line1, line2) = problem.peek();
            if self.start_peek(PeekInfo::new(PeekKind::Notification, line1.to_string(), line2.to_string()), TIMER_PEEK_MS, now) {
                self.chime_told = Some(problem);
            }
        }
        self.dirty = true;
    }

    fn on_timer_done(&mut self, now: Instant) {
        self.sounds.alarm(now);
        let secs = self.timer.total_ms() / 1000;
        let mut len = if secs % 60 == 0 { format!("{} min", secs / 60) } else { launcher::fmt_duration(secs) };
        if self.cfg.sounds && self.cfg.sound_volume == 0 {
            len.push_str(" \u{b7} sound is muted");
        }
        let info = PeekInfo::new(PeekKind::Timer, "Timer finished".to_string(), len);
        self.start_peek(info, TIMER_PEEK_MS, now);
        self.dirty = true;
    }

    fn on_reminder_due(&mut self, due: &[u64], now: Instant) {
        self.sounds.reminder(now);
        let mut texts = Vec::new();
        for d in due {
            if let Some(i) = self.reminder_texts.iter().position(|(t, _)| t == d) {
                let (_, text) = self.reminder_texts.remove(i);
                if !text.is_empty() {
                    texts.push(text);
                }
            }
        }
        let line2 = match (due.len(), texts.as_slice()) {
            (1, [only]) => only.clone(),
            (1, _) => "Reminder".to_string(),
            (n, _) => format!("{n} reminders"),
        };
        let info = PeekInfo::new(PeekKind::Timer, "Time's up".to_string(), line2);
        self.start_peek(info, TIMER_PEEK_MS, now);
        self.dirty = true;
    }

    /// Cycle Countdown -> Stopwatch -> Reminders -> Countdown (the Timer tab's "Clear" slot).
    fn cycle_timer_mode(&mut self) {
        self.timer_mode = match self.timer_mode {
            TimerMode::Countdown => TimerMode::Stopwatch,
            TimerMode::Stopwatch => TimerMode::Reminders,
            TimerMode::Reminders => TimerMode::Countdown,
        };
        self.last_timer_secs = u64::MAX;
        self.dirty = true;
    }

    fn timer_view(&self, now: Instant) -> TimerView {
        let t = self.clock_ms(now);
        let (running, finished, secs, frac) = match self.timer_mode {
            TimerMode::Countdown => (self.timer.running(), self.timer.finished(), self.timer.display_secs(t), self.timer.fraction(t)),
            TimerMode::Stopwatch => (self.stopwatch.running(), false, self.stopwatch.elapsed(t) / 1000, 1.0),
            TimerMode::Reminders => (false, false, 0, 1.0),
        };
        let reminders = self.reminders.iter().map(|&due| due.saturating_sub(t).div_ceil(1000)).collect();
        TimerView {
            mode: self.timer_mode,
            running,
            finished,
            secs,
            frac,
            // A launcher timer in seconds (`timer 90s`) highlights no minute preset.
            total_min: if self.timer.total_ms() % 60_000 == 0 { (self.timer.total_ms() / 60_000) as u32 } else { 0 },
            reminders,
        }
    }

    // --------------------------------------------------------- notifications
    fn on_notify(&mut self, now: Instant) {
        let (gen, notif, access) = {
            let g = self.notify_shared.lock().unwrap_or_else(|e| e.into_inner());
            (g.generation, g.latest.clone(), g.access)
        };
        let blocked = matches!(access, notify::Access::Denied | notify::Access::Unsupported);
        if self.cfg.notifications && blocked && !self.notify_hint_shown {
            self.notify_hint_shown = true;
            let line2 = if cfg!(target_os = "linux") {
                "The session bus did not allow watching notifications"
            } else if access == notify::Access::Denied {
                "Allow it: Settings \u{203a} Privacy \u{203a} Notifications \u{203a} desktop apps"
            } else {
                "This Windows version has no notification listener"
            };
            let info =
                PeekInfo::new(PeekKind::Notification, "Notification access blocked".to_string(), line2.to_string());
            self.start_peek(info, PEEK_MS * 2, now);
        }
        if gen == self.notify_seen_gen {
            return;
        }
        self.notify_seen_gen = gen;
        if !self.cfg.notifications {
            return;
        }
        if let Some(n) = notif {
            let line2 = if n.body.is_empty() { n.app.clone() } else { format!("{} \u{b7} {}", n.app, single_line(&n.body, 60)) };
            let title = if n.title.is_empty() { n.app.clone() } else { single_line(&n.title, 60) };
            let mut info = PeekInfo::new(PeekKind::Notification, title, line2);
            info.open = Some(n.aumid).filter(|a| !a.is_empty());
            self.event_sound(sev::NOTIFY, Sound::Notify, true, now);
            self.start_peek(info, PEEK_MS, now);
        }
    }

    /// Hide for full-screen apps, or show a tiny click-through game bar instead - keep the
    /// window above other topmost windows either way.
    fn housekeeping(&mut self) {
        if !self.shelf.is_empty() && shelf::expiry_secs(self.cfg.shelf_expire).is_some() {
            self.shelf_prune();
        }
        self.refresh_blocked();
        if self.cfg.visibility.watches_windows() {
            self.scan_desk(); // in case an event was missed
        }
        #[cfg(target_os = "linux")]
        self.tray_menu(); // keep the tray's ticks current
        self.win.restack();
        for (m, _) in &self.mirrors {
            m.restack();
        }
    }

    // ----------------------------------------------------------- visibility
    /// Start or stop watching other windows, according to the setting.
    fn apply_visibility(&mut self) {
        self.win.watch_windows(self.cfg.visibility.watches_windows());
        self.reveal.reset();
        self.scan_desk();
        self.dirty = true;
    }

    fn scan_desk(&mut self) {
        self.desk_due = None;
        let desk = if self.cfg.visibility.watches_windows() {
            let pill = layout::pill_rect(self.cfg.style, COLLAPSED.0, COLLAPSED.1);
            let pills: Vec<_> = self.monitors.iter().map(|m| (m.handle, win::pill_screen_rect(m, self.win.ui_scale, pill))).collect();
            win::scan_desk(&pills)
        } else {
            Desk::default()
        };
        if desk != self.desk {
            self.desk = desk;
            self.dirty = true;
        }
    }

    /// Is the pill on this monitor kept off screen until something calls for it?
    fn tucks_on(&self, m: &Monitor) -> bool {
        match self.cfg.visibility {
            Visibility::AutoHide => true,
            Visibility::HideMaximized => self.desk.maximized.contains(&m.handle),
            Visibility::OnTop | Visibility::Behind => false,
        }
    }

    fn tucks_here(&self) -> bool {
        self.monitors.get(self.mon).is_some_and(|m| self.tucks_on(m))
    }

    /// Is the island to be out of sight right now?
    fn tucked(&self) -> bool {
        self.tucks_here()
            && !self.reveal.is_out()
            && !self.expanded
            && !self.lau_open
            && !self.lau_tall
            && !self.drag_over
            && !self.game_bar
            && self.peek.is_none()
            && self.setup.is_none()
    }

    /// May hovering open the island: the pill is there, and no window lies over that spot.
    fn reachable(&self) -> bool {
        !self.tucked() && (self.win.is_on_top() || win::desktop_at_cursor())
    }

    fn update_reveal(&mut self, now: Instant, cx: f32, cy: f32) {
        if !self.tucks_here() {
            self.reveal.reset();
        } else if self.expanded {
            self.reveal.hold();
        } else {
            let over = if self.tucked() {
    self.tucked_rect().contains(cx, cy)
} else {
    self.hot_rect().contains(cx, cy)
};
            self.reveal.update(now, over && cy < REVEAL_EDGE, over, ms(self.cfg.collapse_delay_ms));
        }
    }

    /// `behind`: does a window lie over this monitor's pill?
    fn under_windows(&self, m: &Monitor) -> bool {
        self.cfg.visibility == Visibility::Behind && self.desk.covered.contains(&m.handle)
    }

    /// Put each window in front or behind.
    fn restack(&mut self) {
        // In front while open (and until it has shrunk again), whatever the setting.
        let open = self.expanded
            || self.lau_open
            || self.lau_tall
            || self.game_bar
            || self.setup.is_some()
            || self.sh.pos > PEEK.1 + 1.0;
        let front = open || !self.monitors.get(self.mon).is_some_and(|m| self.under_windows(m));
        self.win.set_on_top(front);
        for i in 0..self.mirrors.len() {
            let front = !self.under_windows(&self.mirrors[i].0.monitor);
            self.mirrors[i].0.set_on_top(front);
        }
    }

    fn hide_unwanted_mirrors(&mut self) {
        for i in 0..self.mirrors.len() {
            if !self.mirror_wanted(&self.mirrors[i].0.monitor) {
                self.mirrors[i].0.hide();
            }
        }
    }

    // ------------------------------------------------------------- displays
    /// Look for a full-screen app again and act on what changed.
    fn refresh_blocked(&mut self) {
        let blocked = if self.cfg.hide_fullscreen { win::fullscreen_blocked() } else { Blocked::Nowhere };
        if blocked != self.blocked {
            self.blocked = blocked;
            self.dirty = true;
        }
        self.apply_fullscreen();
    }

    /// Hide the island, or turn it into the game bar, when a full-screen app is on *its* display.
    fn apply_fullscreen(&mut self) {
        let here = self.monitors.get(self.mon).is_some_and(|m| self.blocked.covers(m));
        if here && self.lau_open {
            self.close_launcher(false);
        }
        let game_bar = here && self.cfg.fullscreen_mode == FullscreenMode::GameBar;
        let hidden = here && self.cfg.fullscreen_mode == FullscreenMode::Hide;
        if game_bar != self.game_bar {
            self.game_bar = game_bar;
            self.update_game_workers();
            self.dirty = true;
        }
        if hidden != self.fs_hidden {
            self.fs_hidden = hidden;
            self.win.set_visible(!hidden);
            self.dirty = true;
        }
    }

    /// Read the monitor list again, put the island where the `display` setting wants it and give
    /// the other displays their mirrors (`all`) or none.
    fn sync_displays(&mut self) {
        self.monitors = win::monitors();
        self.cfg.displays = self.monitors.len().min(u8::MAX as usize) as u8;
        let i = display::target(self.cfg.display, &self.monitors, win_cursor());
        self.mirrors.clear();
        self.move_island(i);
        if self.cfg.display == Choice::All && self.monitors.len() > 1 {
            let ui_scale = self.win.ui_scale;
            self.mirrors = self
                .monitors
                .iter()
                .filter_map(|&m| {
                    let mirror = Mirror::create(m, ui_scale)?;
                    let pm = Pixmap::new(mirror.size_px.0 as u32, mirror.size_px.1 as u32)?;
                    Some((mirror, pm))
                })
                .collect();
        }
        self.scan_desk();
        self.dirty = true;
    }

    fn move_island(&mut self, i: usize) {
        // Put a pill on the display being left before the island goes, so it never blinks.
        if let Some(&left) = self.monitors.get(self.mon).filter(|_| i != self.mon) {
            if self.mirror_allowed(&left) {
                if let Some((mirror, _)) = self.mirrors.iter_mut().find(|(m, _)| m.monitor.handle == left.handle) {
                    mirror.show();
                }
            }
        }
        self.mon = i;
        if self.win.set_monitor(self.monitors[i]) {
            self.cv.resize(self.win.size_px.0 as u32, self.win.size_px.1 as u32, self.win.scale);
        } else {
            self.cv.s = self.win.scale;
        }
        self.apply_fullscreen();
        self.hover_since = None;
        // The pill on the new display is where that display wants it, without sliding there.
        self.reveal.reset();
        self.hide_s.snap(if self.tucked() { 1.0 } else { 0.0 });
        self.restack();
        // Painted at once: the frame is what moves the window (see `Win::set_monitor`).
        self.render(Instant::now());
    }

    /// `display = all`: the island moves to the display the pointer is on, once it is closed.
    fn follow_pointer(&mut self) {
        if self.mirrors.is_empty() || self.expanded || self.lau_open || self.lau_tall || self.setup.is_some() {
            return;
        }
        // Still shrinking: moving now would carry the closing panel to the other display.
        if !(self.sw.at_rest() && self.sh.at_rest()) {
            return;
        }
        let (x, y) = win_cursor();
        if let Some(i) = display::index_at(&self.monitors, x, y) {
            if i != self.mon {
                self.move_island(i);
            }
        }
    }

    /// Does this display show a mirror right now?
    fn mirror_wanted(&self, m: &Monitor) -> bool {
        self.monitors.get(self.mon).is_some_and(|own| own.handle != m.handle) && self.mirror_allowed(m)
    }

    /// Would a mirror show on this display if the island were elsewhere?
    fn mirror_allowed(&self, m: &Monitor) -> bool {
        !self.blocked.covers(m) && !(self.tucks_on(m) && self.peek.is_none())
    }

    /// Is any window of the app visible?
    fn on_screen(&self) -> bool {
        self.win.is_visible() || self.mirrors.iter().any(|(m, _)| self.mirror_wanted(&m.monitor))
    }

    /// The minute on the local clock (what the pill shows changes with it).
    fn local_minute() -> u64 {
        (unix_now() as i64 + win::local_utc_offset()).max(0) as u64 / 60
    }

    /// How often the (otherwise static) frame must be repainted right now.
    fn periodic_interval(&self) -> Option<Duration> {
        let hidden = !self.expanded
            && self.hide_s.at_rest()
            && self.hide_s.pos >= 1.0
            && !self.mirrors.iter().any(|(m, _)| self.mirror_wanted(&m.monitor));
        if !self.on_screen() || hidden {
            return None;
        }
        if self.lau_open {
            return Some(Duration::from_millis(250)); // the caret in the search field blinks
        }
        let m = &self.media.info;
        let playing = m.has_session && m.playing;
        let bars = playing && self.cfg.equalizer && !(m.title.is_empty() && m.artist.is_empty());
        // Mirrors keep showing the collapsed pill, equalizer included, while the island is open.
        let mirrored = self.mirrors.iter().any(|(m, _)| self.mirror_wanted(&m.monitor));
        if self.expanded {
            let own = if self.flash.is_some() || self.saved_at.is_some() || (self.marquee && self.tab == Tab::Media) {
                Some(Duration::from_millis(33))
            } else if self.tab == Tab::Media && playing && m.dur_ms > 0 {
                Some(Duration::from_millis(250)) // progress bar + elapsed time
            } else {
                None
            };
            if mirrored && bars {
                Some(own.map_or(Duration::from_millis(50), |d| d.min(Duration::from_millis(50))))
            } else {
                own
            }
        } else if bars {
            Some(Duration::from_millis(50)) // equalizer bars
        } else {
            None
        }
    }

    fn update_periodic(&mut self, now: Instant) {
        if let Some(p) = self.periodic_interval() {
            if now.saturating_duration_since(self.last_periodic) >= p {
                self.last_periodic = now;
                self.dirty = true;
            }
        }
    }

    fn next_deadline(&self, now: Instant) -> Option<Duration> {
        let mut best: Option<Instant> = None;
        let mut consider = |t: Instant| {
            best = Some(match best {
                Some(b) if b <= t => b,
                _ => t,
            });
        };
        if !self.expanded && self.cfg.expand_on == ExpandOn::Hover {
            if let Some(t) = self.hover_since {
                consider(t + ms(self.cfg.hover_delay_ms));
            }
        }
        if self.expanded && !self.pinned {
            if let Some(t) = self.leave_since {
                consider(t + ms(self.cfg.collapse_delay_ms));
            }
        }
        if let Some((_, until)) = &self.peek {
            consider(*until);
        }
        if let Some((_, t)) = self.lock_check {
            consider(t);
        }
        if let Some(t) = self.reveal.deadline(ms(self.cfg.collapse_delay_ms)) {
            consider(t);
        }
        if let Some(t) = self.desk_due {
            consider(t);
        }
        if let Some(t) = self.press_until {
            consider(t);
        }
        if let Some(p) = self.periodic_interval() {
            consider(self.last_periodic + p);
        }
        if (self.expanded && self.tab == Tab::System) || self.game_bar {
            consider(self.last_sample + SAMPLE_EVERY);
        }
        if let Some(w) = self.timer.next_wake_ms(self.clock_ms(now)) {
            consider(now + Duration::from_millis(w));
        }
        if self.timer_mode == TimerMode::Stopwatch && self.stopwatch.running() {
            let t = self.clock_ms(now);
            let to_boundary = match self.stopwatch.elapsed(t) % 1000 {
                0 => 1000,
                r => 1000 - r,
            };
            consider(now + Duration::from_millis(to_boundary + 2));
        }
        if let Some(w) = next_reminder_wake(&self.reminders, self.clock_ms(now)) {
            consider(now + Duration::from_millis(w));
        }
        if let Some(t0) = self.saved_at {
            consider(t0 + Duration::from_secs_f32(SAVED_HOLD + SAVED_FADE + 0.02));
        }
        if let Some(at) = self.tasks.next_wake() {
            consider(now + Duration::from_secs(at.saturating_sub(unix_now())) + Duration::from_millis(30));
        }
        for &t in &self.chime_checks {
            consider(t);
        }
        if let Some((_, _, until)) = self.row_note {
            consider(until);
        }
        if self.cfg.sounds {
            if let Some(ms) = chime::next_wake_ms(self.cfg.chime_every, Self::local_ms()) {
                consider(now + Duration::from_millis(ms + 20));
            }
        }
        if let Some(t) = self.dl_next {
            consider(t);
        }
        for t in [self.agenda_alert_at, self.agenda_refresh_at, self.weather_refresh_at].into_iter().flatten() {
            consider(t);
        }
        if let Some(t) = self.lau_query_due {
            consider(t);
        }
        if let Some(t) = self.lau_focus_check {
            consider(t);
        }
        if let Some(job) = self.paste {
            consider(job.next);
        }
        consider(self.last_housekeeping + HOUSEKEEPING_EVERY);
        if self.cfg.idle_clock && self.on_screen() {
            let into_minute = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| (d.as_millis() % 60_000) as u64);
            consider(now + Duration::from_millis(60_000 - into_minute + 20));
        }
        best.map(|t| t.saturating_duration_since(now))
    }

    // --------------------------------------------------------------- events
    fn process_events(&mut self, now: Instant) {
        let scale = self.win.scale;
        while let Some(ev) = win::pop() {
            match ev {
                Ev::Mouse => {} // the cursor is re-read at the top of every update
                Ev::Down(btn, x, y) => self.on_down(btn, x as f32 / scale, y as f32 / scale, now),
                Ev::Wheel(d) => self.on_wheel(d),
                Ev::HWheel(d) => self.on_hwheel(d),
                Ev::MediaChanged => self.on_media(now),
                Ev::ClipUpdate => {
                    let _ = self.clip_tx.send(ClipCmd::Read);
                }
                Ev::ClipReady => self.on_clip_ready(now),
                Ev::Tray(m) => {
                    if m == WM_LBUTTONUP {
                        self.toggle_pin();
                    } else if m == WM_RBUTTONUP {
                        self.tray_menu();
                    }
                }
                Ev::Hotkey => {
                    if !self.lau_open {
                        self.toggle_pin();
                    }
                }
                Ev::LauncherHotkey => {
                    if self.lau_open {
                        self.close_launcher(true);
                    } else {
                        self.open_launcher(now);
                    }
                }
                Ev::LauncherData => self.on_launcher_data(),
                Ev::DisplayChange => {
                    // Also sent when the island itself lands on a display with another scale, so
                    // only rebuild when the monitors really changed.
                    if win::monitors() != self.monitors {
                        self.sync_displays();
                    } else if self.win.reposition() {
                        self.cv.resize(self.win.size_px.0 as u32, self.win.size_px.1 as u32, self.win.scale);
                    }
                    self.dirty = true;
                }
                Ev::TaskbarCreated => self.tray.re_add(),
                Ev::Power => self.on_power(now),
                Ev::Char(c) if self.lau_open => self.on_launcher_char(c, now),
                Ev::Key(vk) if self.lau_open => self.on_launcher_key(vk, now),
                Ev::CtrlKey(k) if self.lau_open => self.on_launcher_ctrl(k, now),
                Ev::CtrlKey(_) => {}
                Ev::Char(c) => self.on_search_char(c),
                Ev::Key(vk) => self.on_search_key(vk),
                Ev::LostFocus => {
                    self.search_active = false;
                    self.edit_setting = None;
                    // Clicking another window (or Alt+Tab) closes the launcher; a stray focus
                    // message while this window still owns the keyboard does not.
                    if self.lau_open && !self.win.is_foreground() {
                        self.close_launcher(false);
                    }
                }
                Ev::Notify => self.on_notify(now),
                Ev::Volume(pct, muted) => self.on_volume(pct, muted, now),
                Ev::Brightness(pct) => self.on_brightness(pct, now),
                Ev::Lock(vk) => self.lock_check = Some((vk, now + LOCK_SETTLE)),
                Ev::Privacy => self.on_privacy(now),
                Ev::Download => self.on_downloads(now),
                Ev::Wifi => self.on_wifi(now),
                Ev::Agenda => self.on_agenda_data(now),
                Ev::Setup => self.on_setup_event(),
                Ev::Speech => self.on_speech(now),
                Ev::Bluetooth => self.on_bluetooth(now),
                Ev::DragEnter => self.on_drag_enter(),
                Ev::DragOver => {
                    let (x, y) = self.win.cursor_logical();
                    let over = self.device_at(x, y);
                    if over != self.drag_device {
                        self.drag_device = over;
                        self.dirty = true;
                    }
                }
                Ev::DragLeave => {
                    self.drag_over = false;
                    self.drag_device = None;
                    self.dirty = true;
                }
                Ev::Dropped => {
                    self.drag_over = false;
                    self.drag_device = None;
                    let files = win::take_dropped();
                    let (x, y) = self.win.cursor_logical();
                    // Right side: a device row sends the files; anywhere else they wait on the shelf.
                    match self.device_at(x, y) {
                        Some(d) => self.nearby_send_paths(files, d),
                        None => self.shelf_add(files, now),
                    }
                }
                Ev::Nearby => self.on_nearby(),
                Ev::Windows => {
                    // Let the window finish what it is doing before looking.
                    self.desk_due.get_or_insert(now + DESK_SETTLE);
                }
                // demo
                #[cfg(devconsole)]
                Ev::Demo(id, arg) => crate::demo::run(self, id, arg, now),
            }
        }
    }

    // ---------------------------------------------------------------- shelf
    /// A file drag reached the island: show the shelf (if "Open shelf on file drag" is on).
    fn on_drag_enter(&mut self) {
        self.drag_over = true;
        if self.cfg.shelf_peek {
            self.set_tab(Tab::Shelf);
            self.expand();
        }
        self.dirty = true;
    }

    /// Put dropped files on the shelf (links, or private copies in "copies" mode).
    fn shelf_add(&mut self, paths: Vec<String>, now: Instant) {
        let t = unix_now();
        let dir = config::shelf_dir();
        let mut added = 0;
        for p in paths {
            let Some(mut item) = shelf::scan(Path::new(&p), t) else { continue };
            if self.cfg.shelf_mode == ShelfMode::Copies && !item.dir && item.size <= SHELF_COPY_MAX {
                if let Some(copy) = dir.as_deref().and_then(|d| shelf::copy_into(d, Path::new(&p)).ok()) {
                    if let Some(c) = copy.to_str() {
                        item = Item::new(c, item.size, false, t, true);
                    }
                }
                // A failed copy simply stays a link.
            }
            match self.shelf.add(item.clone()) {
                Added::New(old) => {
                    added += 1;
                    purge(old.into_iter().collect());
                }
                Added::Duplicate => purge(vec![item]), // a fresh copy of something already there
            }
        }
        if added > 0 {
            self.sounds.ui(Sound::Shelf, now);
            self.shelf_target = shelf::max_scroll(self.shelf.len()); // show the newest
            save_shelf(&self.shelf);
            if self.expanded {
                self.set_tab(Tab::Shelf);
            }
        }
        self.dirty = true;
    }

    /// Save `text` as a text file in the shelf folder and put it on the shelf as a tile.
    fn save_note(&mut self, text: &str, now: Instant) {
        let t = unix_now();
        let saved = config::shelf_dir().and_then(|dir| {
            std::fs::create_dir_all(&dir).ok()?;
            let name = shelf::unique_name(&|n| dir.join(n).exists(), &tasks::note_file_name(text, t, win::local_utc_offset()));
            let path = dir.join(name);
            std::fs::write(&path, format!("{text}\r\n")).ok()?;
            let size = std::fs::metadata(&path).map_or(0, |m| m.len());
            Some(Item::new(path.to_str()?, size, false, t, true))
        });
        let info = match saved {
            Some(item) => {
                if let Added::New(old) = self.shelf.add(item) {
                    purge(old.into_iter().collect());
                }
                save_shelf(&self.shelf);
                self.shelf_target = shelf::max_scroll(self.shelf.len());
                self.sounds.ui(Sound::Shelf, now);
                PeekInfo::new(PeekKind::Clip, "Note saved".to_string(), "on the shelf".to_string())
            }
            None => PeekInfo::new(PeekKind::Clip, "Could not save the note".to_string(), "the shelf folder is not writable".to_string()),
        };
        self.start_peek(info, PEEK_MS, now);
        self.dirty = true;
    }

    fn shelf_remove(&mut self, i: usize) {
        if let Some(it) = self.shelf.remove(i) {
            purge(vec![it]);
            save_shelf(&self.shelf);
        }
        self.dirty = true;
    }

    fn shelf_clear(&mut self) {
        purge(self.shelf.clear());
        save_shelf(&self.shelf);
        self.shelf_target = 0.0;
        self.dirty = true;
    }

    /// Forget items whose file has disappeared, and items past their expiry.
    fn shelf_prune(&mut self) {
        let mut gone = self.shelf.take_expired(unix_now(), self.cfg.shelf_expire);
        gone.extend(self.shelf.take_missing(|i| Path::new(&i.path).exists()));
        if !gone.is_empty() {
            purge(gone);
            save_shelf(&self.shelf);
            self.dirty = true;
        }
    }

    /// A pressed shelf tile becomes a click (release in place: open the file), a drop on a Nearby
    /// device (release over its row: send it) or a drag-out (the pointer leaves the island with the
    /// button still held: hand the file to whatever app is under it).
    fn update_tile_press(&mut self, now: Instant) {
        let Some((i, down)) = self.tile_press else { return };
        let moved = shelf::drag_started(down, self.cursor);
        let released = !win::lmb_down();
        if !moved && !released {
            return;
        }
        let over_device = self.device_at(self.cursor.0, self.cursor.1);
        if !released {
            if let Some(d) = over_device {
                if self.tile_drag_to != Some(d) {
                    self.tile_drag_to = Some(d);
                    self.dirty = true;
                }
                return;
            }
            if self.geo.pill.inflate(10.0).contains(self.cursor.0, self.cursor.1) {
                return; // still inside the island: an internal drag
            }
            // Left the island: from here the OS drag-and-drop takes over.
            self.tile_press = None;
            self.tile_drag_to = None;
            if let Some(it) = self.shelf.get(i).cloned() {
                if Path::new(&it.path).exists() {
                    win::drag_out(&it.path);
                } else {
                    self.shelf_remove(i);
                }
            }
            self.dirty = true;
            return;
        }
        self.tile_press = None;
        if let Some(d) = over_device.or(self.tile_drag_to.take()) {
            self.nearby_send_tile(i, d);
            return;
        }
        let Some(it) = self.shelf.get(i).cloned() else { return };
        if !Path::new(&it.path).exists() {
            self.shelf_remove(i);
            return;
        }
        if moved {
            self.dirty = true; // let go inside the island without a device: nothing to do
            return;
        }
        self.sounds.ui(Sound::Tick, now);
        win::open_in_editor(Path::new(&it.path));
    }

    // ----------------------------------------------------------------- nearby
    /// Start the LocalSend worker the first time it's needed (Shelf tab shown, or a launcher
    /// "send" lookup). Incoming transfers are only accepted when "Accept incoming files" is on,
    /// so a fresh install with the setting off keeps no socket open and no idle thread running
    /// until the person opts in.
    fn ensure_nearby(&mut self) {
        self.on_nearby();
        if self.nearby_started {
            return;
        }
        self.nearby_started = true;
        self.nearby_receiving = self.cfg.nearby_receive;
        win::spawn_nearby(
            self.win.hwnd,
            self.nearby_shared.clone(),
            self.cfg.nearby_pin.clone(),
            self.cfg.nearby_folder.clone(),
            self.cfg.nearby_receive,
        );
    }

    /// Take over the worker's device list, transfer state and anything that arrived.
    fn on_nearby(&mut self) {
        let had_pin = self.nearby_view.as_ref().is_some_and(|t| t.pin.is_some());
        let had_ask = self.nearby_ask.is_some();
        let (devices, received, incoming, pin, ask) = {
            let mut g = self.nearby_shared.lock().unwrap_or_else(|e| e.into_inner());
            (g.devices.clone(), std::mem::take(&mut g.received), g.incoming.clone(), g.pin.clone(), g.ask.clone())
        };
        self.nearby = devices;
        self.nearby.sort_by_key(|d| d.alias.to_lowercase());
        self.nearby_view = self.nearby_transfer.lock().unwrap_or_else(|e| e.into_inner()).clone();
        self.nearby_in = incoming;
        self.nearby_ask = ask;
        self.nearby_pin = pin;
        if self.nearby_view.as_ref().is_some_and(|t| t.pin.is_none()) {
            self.pin_input.clear();
        }
        // A receiver asking for a PIN opens the shelf and takes the keyboard, so the digits land
        // in the field without the user hunting for it.
        if !had_pin && self.nearby_view.as_ref().is_some_and(|t| t.pin.is_some()) {
            // The rail's PIN field is modal: a Settings text row must not eat the digits.
            self.edit_setting = None;
            self.set_tab(Tab::Shelf);
            self.expand();
            self.win.focus_for_typing();
        }
        // A transfer asking to come in needs the card visible.
        if !had_ask && self.nearby_ask.is_some() {
            self.set_tab(Tab::Shelf);
            self.expand();
        }
        if self.drag_device.is_some_and(|i| i >= self.nearby.len()) {
            self.drag_device = None;
        }
        if !received.is_empty() {
            self.received_to_shelf(received);
        }
        self.dirty = true;
    }

    /// A transfer that finished arriving is one folder; put it on the shelf as a tile.
    fn received_to_shelf(&mut self, paths: Vec<String>) {
        let t = unix_now();
        let mut added = 0;
        for p in &paths {
            let Some(item) = shelf::scan(Path::new(p), t) else { continue };
            if let Added::New(_) = self.shelf.add(item) {
                added += 1;
            }
        }
        for folder in shelf::folders_to_open(self.cfg.nearby_open_folder, &paths) {
            win::open_in_editor(Path::new(&folder));
        }
        if added > 0 {
            save_shelf(&self.shelf);
            self.shelf_target = shelf::max_scroll(self.shelf.len());
            self.sounds.ui(Sound::Shelf, Instant::now());
            if self.expanded {
                self.set_tab(Tab::Shelf);
            }
        }
    }

    /// Accept or decline the transfer waiting in the incoming card.
    fn answer_incoming(&mut self, yes: bool) {
        let Some(ask) = self.nearby_ask.take() else { return };
        if yes {
            ask.gate.reply(true);
        } else {
            ask.gate.cancel();
        }
        // The worker still holds its copy: clear it so a repaint cannot show the card again while
        // the waiting request finishes. Only our own question, not one a later sender put there.
        {
            let mut g = self.nearby_shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.ask.as_ref().is_some_and(|current| current.gate.same(&ask.gate)) {
                g.ask = None;
            }
        }
        self.dirty = true;
    }

    /// True while the rail is waiting for a PIN from the keyboard.
    fn pin_prompt(&self) -> bool {
        self.expanded
            && self.tab == Tab::Shelf
            && self.nearby_view.as_ref().is_some_and(|t| t.pin.is_some())
    }

    fn nearby_pin_key(&mut self, vk: usize) -> bool {
        if !self.pin_prompt() {
            return false;
        }
        match vk {
            VK_BACK => {
                self.pin_input.pop();
            }
            VK_ESCAPE => {
                if let Some(g) = self.nearby_view.as_ref().and_then(|t| t.pin.as_ref()) {
                    g.cancel();
                }
                self.pin_input.clear();
            }
            VK_RETURN => {
                let pin = std::mem::take(&mut self.pin_input);
                if !pin.is_empty() {
                    if let Some(g) = self.nearby_view.as_ref().and_then(|t| t.pin.as_ref()) {
                        g.reply(pin);
                    }
                }
            }
            _ => return true,
        }
        self.dirty = true;
        true
    }

    /// The device row under (x, y), if the Shelf tab is open and the rail has one there.
    fn device_at(&self, x: f32, y: f32) -> Option<usize> {
        if !self.expanded || self.tab != Tab::Shelf {
            return None;
        }
        let g = layout::nearby_geo(self.geo.content);
        g.rows.iter().position(|r| r.contains(x, y)).filter(|i| *i < self.nearby.len())
    }

    /// Files dropped on a device row: send them right away. A folder is expanded to its files.
    fn nearby_send_paths(&mut self, paths: Vec<String>, device: usize) {
        let Some(dev) = self.nearby.get(device).cloned() else { return };
        if paths.is_empty() {
            nearby::failed(self.win.hwnd, self.nearby_transfer.clone(), "Nearby", &dev.alias, "Nothing to send");
            return;
        }
        nearby::send(self.win.hwnd, self.nearby_transfer.clone(), dev, paths);
        self.dirty = true;
    }

    /// A shelf tile dropped on a device row (a folder tile sends everything inside it).
    fn nearby_send_tile(&mut self, tile: usize, device: usize) {
        let Some(it) = self.shelf.get(tile).cloned() else { return };
        let Some(dev) = self.nearby.get(device).cloned() else { return };
        if !Path::new(&it.path).exists() {
            self.shelf_remove(tile);
            return;
        }
        nearby::send(self.win.hwnd, self.nearby_transfer.clone(), dev, vec![it.path]);
        self.dirty = true;
    }

    // ---------------------------------------------------------- clip search
    fn on_search_char(&mut self, c: char) {
        if self.edit_setting.is_some() {
            self.on_edit_char(c);
            return;
        }
        if self.pin_prompt() {
            if c.is_ascii_digit() && self.pin_input.len() < 12 {
                self.pin_input.push(c);
                self.dirty = true;
            }
            return;
        }
        if self.tab == Tab::Tasks {
            self.on_task_char(c);
            return;
        }
        if self.tab == Tab::Settings {
            self.on_settings_search_char(c);
            return;
        }
        if !self.search_active {
            return;
        }
        // One extra line of defence beyond the OS-level length limits further up the chain.
        if caret::len(&self.search) < 60 {
            caret::insert(&mut self.search, &mut self.search_caret, c);
            self.scroll_target = 0.0;
            self.dirty = true;
        }
    }

    /// Typing in the Settings home page's search field (only live while on the home page, where
    /// `settings_cat` is `None`). Takes keyboard focus the same way the Clipboard search does.
    fn on_settings_search_char(&mut self, c: char) {
        if !self.search_active || self.settings_cat.is_some() {
            return;
        }
        if caret::len(&self.settings_search) < 60 {
            caret::insert(&mut self.settings_search, &mut self.settings_caret, c);
            self.dirty = true;
        }
    }

    fn on_settings_search_key(&mut self, vk: usize) {
        if !self.search_active || self.settings_cat.is_some() {
            return;
        }
        match vk {
            VK_ESCAPE => {
                self.settings_search.clear();
                self.settings_caret = 0;
                self.search_active = false;
            }
            VK_RETURN | VK_UP => self.search_active = false,
            _ => {
                edit_field_key(&mut self.settings_search, &mut self.settings_caret, vk);
            }
        }
        self.dirty = true;
    }

    fn on_search_key(&mut self, vk: usize) {
        if self.edit_setting.is_some() {
            self.on_edit_key(vk);
            return;
        }
        if self.nearby_pin_key(vk) {
            return;
        }
        if self.tab == Tab::Tasks {
            self.on_task_key(vk);
            return;
        }
        if self.tab == Tab::Settings {
            self.on_settings_search_key(vk);
            return;
        }
        if !self.search_active {
            return;
        }
        match vk {
            VK_ESCAPE => {
                self.search.clear();
                self.search_caret = 0;
                self.search_active = false;
                self.scroll_target = 0.0;
            }
            VK_RETURN | VK_UP => self.search_active = false,
            _ => {
                if edit_field_key(&mut self.search, &mut self.search_caret, vk) {
                    self.scroll_target = 0.0;
                }
            }
        }
        self.dirty = true;
    }

    fn on_task_char(&mut self, c: char) {
        if self.task_active && caret::len(&self.task_input) < tasks::MAX_TEXT_CHARS + 24 {
            caret::insert(&mut self.task_input, &mut self.task_caret, c);
            self.dirty = true;
        }
    }

    fn on_task_key(&mut self, vk: usize) {
        if !self.task_active {
            return;
        }
        match vk {
            VK_ESCAPE => {
                self.task_input.clear();
                self.task_caret = 0;
                self.task_active = false;
            }
            VK_UP => self.task_active = false,
            VK_RETURN => {
                let line = std::mem::take(&mut self.task_input);
                self.task_caret = 0;
                let (text, due) = tasks::parse_task(&line);
                if !self.add_task(&text, due) {
                    self.task_caret = caret::len(&line);
                    self.task_input = line; // nothing usable, or the list is full: keep what was typed
                }
            }
            _ => {
                if !edit_field_key(&mut self.task_input, &mut self.task_caret, vk) {
                    return;
                }
            }
        }
        self.dirty = true;
    }

    /// Add a task from the field or the launcher. False for an empty title or a full list.
    fn add_task(&mut self, text: &str, due: tasks::Due) -> bool {
        let now = unix_now();
        let due = tasks::resolve_due(due, now, win::local_utc_offset());
        if !self.tasks.add(text, due, now) {
            return false;
        }
        save_tasks(&self.tasks);
        self.scroll_target = 0.0;
        self.dirty = true;
        true
    }

    fn on_down(&mut self, btn: Btn, x: f32, y: f32, now: Instant) {
        self.sounds.stop(); // any click on the island silences a ringing alarm
        if self.lau_open {
            self.on_launcher_down(btn, x, y, now);
            return;
        }
        if self.setup.is_some() && self.expanded {
            if btn == Btn::Left {
                self.on_setup_down(x, y, now);
            }
            return;
        }
        if !self.expanded && btn == Btn::Left && matches!(&self.peek, Some((p, _)) if p.kind == PeekKind::Agenda) {
            let (five, ten) = layout::agenda_snooze_rects(self.geo.pill);
            if five.contains(x, y) {
                self.snooze_agenda(5, now);
                return;
            }
            if ten.contains(x, y) {
                self.snooze_agenda(10, now);
                return;
            }
        }
        if !self.expanded && btn == Btn::Left && self.hot_rect().contains(x, y) {
            if let Some(aumid) = self.peek_link().map(str::to_string) {
                win::open_app(&aumid);
                self.peek = None;
                self.dirty = true;
                return;
            }
        }
        if !self.expanded {
            // Click mode: the collapsed pill itself receives the click.
            if btn == Btn::Left && self.cfg.expand_on == ExpandOn::Click && self.hot_rect().contains(x, y) {
                self.expand();
            }
            return;
        }
        let hit = self.hit_at(x, y);
        if hit == Hit::None {
            return;
        }
        if hit != Hit::Search && (self.search_active || self.task_active) {
            self.search_active = false; // clicking anything else drops the text field's focus
            self.task_active = false;
        }
        // Tiny "squash" feedback for any press inside the pill; released by a timer, so a button
        // released outside the window cannot leave it stuck.
        self.press_s.set_target(1.0);
        self.press_until = Some(now + Duration::from_millis(110));
        // Click sound. Settings controls and the search box make their own (or no) sound.
        if btn == Btn::Left && !matches!(hit, Hit::Set(..) | Hit::Seek(_) | Hit::Search | Hit::Tile(_)) {
            self.sounds.ui(Sound::Tick, now);
        }

        match (btn, hit) {
            (Btn::Left, Hit::Tab(i)) => self.set_tab(Tab::from_index(i)),
            (Btn::Left, Hit::Pin) => self.toggle_pin(),
            (Btn::Left, Hit::AgendaMonth) => self.agenda_toggle_month(),
            (Btn::Left, Hit::AgendaPrev) => self.agenda_shift_month(-1),
            (Btn::Left, Hit::AgendaNext) => self.agenda_shift_month(1),
            (Btn::Left, Hit::AgendaDay(i)) => self.agenda_pick_day(i),
            (Btn::Left, Hit::AgendaOpenDay) => self.agenda_open_day(),
            (Btn::Left, Hit::AskAccept) => self.answer_incoming(true),
            (Btn::Left, Hit::AskDecline) => self.answer_incoming(false),
            (Btn::Left, Hit::AgendaConnect) => self.connect_google(now),
            (Btn::Left, Hit::Tile(i)) => self.tile_press = Some((i, (x, y))),
            (Btn::Left, Hit::TileX(i)) | (Btn::Middle, Hit::Tile(i)) => self.shelf_remove(i),
            (Btn::Left, Hit::Clear) => {
                if self.tab == Tab::Timer {
                    self.cycle_timer_mode();
                } else if self.tab == Tab::Shelf {
                    self.shelf_clear();
                } else if self.tab == Tab::Tasks {
                    if self.tasks.clear_done() > 0 {
                        save_tasks(&self.tasks);
                    }
                } else {
                    self.clip.clear_unpinned();
                    self.scroll_target = 0.0;
                }
            }
            (Btn::Left, Hit::Search) => {
                self.search_caret = caret::len(&self.search);
                self.settings_caret = caret::len(&self.settings_search);
                self.task_caret = caret::len(&self.task_input);
                if self.tab == Tab::Tasks {
                    self.task_active = true;
                } else {
                    self.search_active = true;
                }
                self.win.focus_for_typing();
                self.place_field_caret(x);
            }
            (Btn::Left, Hit::TaskRow(i)) => {
                self.tasks.toggle(i, unix_now());
                save_tasks(&self.tasks);
            }
            (Btn::Left, Hit::TaskX(i)) | (Btn::Middle, Hit::TaskRow(i)) | (Btn::Right, Hit::TaskRow(i)) => {
                self.tasks.remove(i);
                save_tasks(&self.tasks);
            }
            (Btn::Left, Hit::Prev) | (Btn::Left, Hit::HomeMediaPrev) => self.media_cmd(Cmd::Prev),
            (Btn::Left, Hit::Next) | (Btn::Left, Hit::HomeMediaNext) => self.media_cmd(Cmd::Next),
            (Btn::Left, Hit::Play) | (Btn::Left, Hit::HomeMediaPlay) => {
                if self.media.info.has_session {
                    // Optimistic flip so the button reacts instantly; the real state follows.
                    self.media.info.pos_ms = self.media.pos_ms(now);
                    self.media.at = now;
                    self.media.info.playing = !self.media.info.playing;
                }
                self.media_cmd(Cmd::TogglePlay);
            }
            (Btn::Left, Hit::Seek(f)) => {
                let (can_seek, dur) = (self.media.info.can_seek, self.media.info.dur_ms);
                if can_seek && dur > 0 {
                    let target = (f * dur as f32) as i64;
                    self.media_cmd(Cmd::Seek(target));
                    self.media.info.pos_ms = target;
                    self.media.at = now;
                }
            }
            (Btn::Left, Hit::Row(pos)) => {
                if let Some(&abs) = self.filtered_clip().get(pos) {
                    self.copy_row(abs, now);
                }
            }
            (Btn::Left, Hit::Set(row, sub)) => self.on_setting(row, sub as usize, now),
            (Btn::Left, Hit::Cat(i)) => self.open_settings_cat(Some(settings::Cat::from_index(i as usize))),
            (Btn::Left, Hit::Back) => self.open_settings_cat(None),
            (Btn::Left, Hit::HomeCard(t)) => self.set_tab(t),
            (Btn::Left, Hit::HomeWeather) => self.set_tab(Tab::Agenda),
            (Btn::Left, Hit::SearchResult(i)) => self.open_search_result(i),
            (Btn::Left, Hit::Preset(i)) => match self.timer_mode {
                TimerMode::Countdown => {
                    self.timer.start_preset(TIMER_PRESETS[i.min(TIMER_PRESETS.len() - 1)], self.clock_ms(now));
                    self.last_timer_secs = u64::MAX;
                }
                TimerMode::Reminders => {
                    let mins = REMIND_PRESETS[i.min(REMIND_PRESETS.len() - 1)];
                    let t = self.clock_ms(now);
                    add_reminder(&mut self.reminders, t, mins);
                }
                TimerMode::Stopwatch => {}
            },
            (Btn::Left, Hit::TimerToggle) => match self.timer_mode {
                TimerMode::Countdown => {
                    self.timer.toggle(self.clock_ms(now));
                    self.last_timer_secs = u64::MAX;
                }
                TimerMode::Stopwatch => {
                    self.stopwatch.toggle(self.clock_ms(now));
                    self.last_timer_secs = u64::MAX;
                }
                TimerMode::Reminders => {}
            },
            (Btn::Left, Hit::TimerMinus) => {
                if self.timer_mode == TimerMode::Countdown {
                    self.timer.adjust(-1, self.clock_ms(now));
                }
            }
            (Btn::Left, Hit::TimerPlus) => {
                if self.timer_mode == TimerMode::Countdown {
                    self.timer.adjust(1, self.clock_ms(now));
                }
            }
            (Btn::Left, Hit::TimerReset) => match self.timer_mode {
                TimerMode::Countdown => self.timer.reset(),
                TimerMode::Stopwatch => self.stopwatch.reset(),
                TimerMode::Reminders => {
                    self.reminders.clear();
                    self.reminder_texts.clear();
                }
            },
            (Btn::Right, Hit::Row(pos)) => {
                if let Some(&abs) = self.filtered_clip().get(pos) {
                    self.clip.toggle_pin(abs);
                }
            }
            (Btn::Middle, Hit::Row(pos)) => {
                if let Some(&abs) = self.filtered_clip().get(pos) {
                    self.clip.remove(abs);
                }
            }
            _ => {}
        }
        self.dirty = true;
    }

    fn on_wheel(&mut self, delta: i32) {
        if self.lau_open {
            if delta != 0 {
                self.launcher.scroll_by(-(delta.signum() as isize) * 2);
                self.dirty = true;
            }
            return;
        }
        if !self.expanded || delta == 0 {
            return;
        }
        let (x, y) = self.cursor;
        if !self.geo.pill.contains(x, y) {
            return;
        }
        let notches = delta as f32 / 120.0;
        if y < self.geo.content.y {
            // Over the tab strip: the wheel flips tabs.
            let next = (self.tab.index() as i32 - notches.signum() as i32).clamp(0, TAB_COUNT as i32 - 1) as usize;
            self.set_tab(Tab::from_index(next));
        } else if self.tab == Tab::Clipboard {
            let max = self.filtered_clip().len().saturating_sub(CLIP_VISIBLE_ROWS) as f32;
            self.scroll_target = (self.scroll_target - notches).clamp(0.0, max);
        } else if self.tab == Tab::Tasks {
            let max = self.tasks.len().saturating_sub(CLIP_VISIBLE_ROWS) as f32;
            self.scroll_target = (self.scroll_target - notches).clamp(0.0, max);
        } else if self.tab == Tab::Shelf {
            self.shelf_target = (self.shelf_target - notches).clamp(0.0, shelf::max_scroll(self.shelf.len()));
        } else if self.tab == Tab::Settings {
            let max = settings::Page::new(self.settings_cat, &self.cfg).max_scroll();
            self.sscroll_target = (self.sscroll_target - notches).clamp(0.0, max);
        } else if self.tab == Tab::Timer && self.timer_mode == TimerMode::Countdown {
            let now = Instant::now();
            self.timer.adjust(notches.signum() as i32, self.clock_ms(now));
            self.last_timer_secs = u64::MAX;
        }
        self.dirty = true;
    }

    /// Swipe / horizontal scroll: moves the shelf strip left or right (vertical wheel also works).
    fn on_hwheel(&mut self, delta: i32) {
        if !self.expanded || self.lau_open || delta == 0 || self.tab != Tab::Shelf {
            return;
        }
        let (x, y) = self.cursor;
        if !self.geo.pill.contains(x, y) || y < self.geo.content.y {
            return;
        }
        let notches = delta as f32 / 120.0;
        self.shelf_target = (self.shelf_target + notches).clamp(0.0, shelf::max_scroll(self.shelf.len()));
        self.dirty = true;
    }

    fn media_cmd(&self, c: Cmd) {
        let _ = self.media_tx.send(Msg::Cmd(c));
    }

    fn on_media(&mut self, now: Instant) {
        let (info, art_update) = {
            let mut g = self.media_shared.lock().unwrap_or_else(|e| e.into_inner());
            (g.info.clone(), g.art_update.take())
        };
        let prev_track = self.media.info.track_id;
        self.media.info = info;
        self.media.at = now;
        if let Some(update) = art_update {
            match update {
                Some(a) => {
                    self.media.art = pixmap_from_rgba(a.rgba, a.side, a.side);
                    self.media.accent = Some(a.accent);
                }
                None => {
                    self.media.art = None;
                    self.media.accent = None;
                }
            }
        }
        let m = &self.media.info;
        if self.cfg.auto_peek && m.has_session && m.playing && m.track_id != prev_track && !m.title.is_empty() {
            let (l1, l2) = (m.title.clone(), if m.artist.is_empty() { m.app.clone() } else { m.artist.clone() });
            self.start_peek(PeekInfo::new(PeekKind::Track, l1, l2), PEEK_MS, now);
        }
        self.dirty = true;
    }

    fn on_clip_ready(&mut self, now: Instant) {
        // The first read after launch only seeds the history with what is already on the
        // clipboard; announcing that as "Copied" would be wrong.
        let seeding = now.saturating_duration_since(self.start) < Duration::from_secs(2);
        while let Ok(item) = self.clip_rx.try_recv() {
            let changed = match item {
                ClipItem::Text(t) => self.clip.push(&t),
                ClipItem::Files(paths) => self.clip.push_files(&paths),
                ClipItem::Image(img) => self.clip.push_image(img),
            };
            if changed {
                if !seeding {
                    self.event_sound(sev::COPY, Sound::Copy, true, now);
                    if self.cfg.auto_peek {
                        if let Some(e) = self.clip.newest() {
                            let info = peek_for_entry(e);
                            self.start_peek(info, PEEK_MS, now);
                        }
                    }
                }
                self.dirty = true;
            }
        }
        if self.lau_open {
            self.refresh_launcher(true); // history indices moved
        }
    }

    /// Put history row `i` back on the clipboard and move it to the front.
    fn copy_row(&mut self, i: usize, now: Instant) {
        let Some(e) = self.clip.get(i) else { return };
        let cmd = match &e.image {
            Some(img) => ClipCmd::WriteImage(img.clone()),
            None => ClipCmd::Write(e.text.clone()),
        };
        let _ = self.clip_tx.send(cmd);
        let idx = self.clip.bump(i);
        self.flash = Some((idx, now));
    }

    // ------------------------------------------------------------- settings
    fn on_setting(&mut self, row: usize, sub: usize, now: Instant) {
        // `row` is a position on the page that is open, not an index into all rows.
        let page = settings::Page::new(self.settings_cat, &self.cfg);
        let Some(&id) = page.rows.as_slice().get(row) else {
            return;
        };
        // A click on a text row opens its field instead of applying a value.
        if settings::row(id).ctl == settings::Ctl::Text {
            self.begin_text_edit(id);
            return;
        }
        self.edit_setting = None;
        let old = self.cfg.clone();
        match settings::apply(&mut self.cfg, self.autostart, id, sub) {
            Action::Nothing => {}
            Action::Changed => {
                self.apply_config(&old); // also rebuilds the sounds when a sound setting changed
                config::save(&self.cfg);
                self.saved_at = Some(now);
                self.setting_sound(id, sub, now);
            }
            Action::Autostart(on) => {
                win::set_autostart(on);
                self.autostart = win::autostart_enabled();
                self.sounds.ui(Sound::Tick, now);
            }
            Action::OpenConfig => {
                config::save(&self.cfg); // the file then shows exactly what the UI shows
                if let Some(p) = config::ensure_template() {
                    win::open_in_editor(&p);
                }
            }
            Action::PlayChime => self.start_chime(Some(id), now),
            Action::OpenSounds => {
                if let Some(p) = sound::prepare_folder() {
                    win::open_in_editor(&p);
                }
            }
            Action::Reload => self.reload_config(),
        }
        self.dirty = true;
    }

    /// Start editing a Settings text row in place (keyboard focus moves to the island).
    fn begin_text_edit(&mut self, id: settings::Id) {
        self.edit_setting = Some(id);
        self.edit_text = settings::text_value(id, &self.cfg);
        self.search_active = false;
        self.task_active = false;
        self.win.focus_for_typing();
        self.dirty = true;
    }

    /// Store what was typed and let the LocalSend worker use it right away.
    fn commit_text_edit(&mut self) {
        let Some(id) = self.edit_setting.take() else { return };
        let value = settings::text_store(id, &self.edit_text);
        match id {
            settings::Id::NearbyPin => {
                self.cfg.nearby_pin = value;
                self.nearby_pin = self.cfg.nearby_pin.clone();
                self.nearby_shared.lock().unwrap_or_else(|e| e.into_inner()).pin = self.cfg.nearby_pin.clone();
            }
            settings::Id::NearbyFolder => {
                self.cfg.nearby_folder = value;
                self.nearby_shared.lock().unwrap_or_else(|e| e.into_inner()).folder = self.cfg.nearby_folder.clone();
            }
            _ => return,
        }
        config::save(&self.cfg);
        self.saved_at = Some(Instant::now());
        self.dirty = true;
    }

    fn on_edit_char(&mut self, c: char) {
        let Some(id) = self.edit_setting else { return };
        if settings::text_accepts(id, c) && self.edit_text.chars().count() < settings::text_max(id) {
            self.edit_text.push(c);
            self.dirty = true;
        }
    }

    fn on_edit_key(&mut self, vk: usize) {
        match vk {
            VK_BACK => {
                self.edit_text.pop();
                self.dirty = true;
            }
            VK_ESCAPE => {
                self.edit_setting = None;
                self.edit_text.clear();
                self.dirty = true;
            }
            VK_RETURN => self.commit_text_edit(),
            _ => {}
        }
    }

    /// Audible feedback for a changed setting: settings that are about sound let you hear the
    /// result, everything else gives the normal click.
    fn setting_sound(&mut self, id: settings::Id, sub: usize, now: Instant) {
        use settings::Id;
        match id {
            Id::SoundsOn | Id::SoundVolume | Id::SoundPack => self.sounds.preview(Sound::Notify, now),
            Id::AlarmTone => self.sounds.preview_alarm(now),
            Id::ChimeEvery | Id::ChimeStyle | Id::ChimeVoice | Id::ChimeHours if self.cfg.chime_every != 0 => self.start_chime(Some(id), now),
            Id::EventSounds => {
                if let Some(&(bit, s)) = sound::EVENT_SOUNDS.get(sub) {
                    self.sounds.event(bit, s, now); // plays only when the chip is now on
                }
            }
            _ => self.sounds.ui(Sound::Tick, now),
        }
    }

    /// Make the running app match `self.cfg`; `old` is what was in effect before.
    fn apply_config(&mut self, old: &Config) {
        if self.cfg.weather_units != old.weather_units {
            self.weather = None;
            self.weather_ok = None;
        }
        if self.cfg.agenda_source != old.agenda_source
            || self.cfg.google_client_id != old.google_client_id
            || self.cfg.google_client_secret != old.google_client_secret
            || self.cfg.google_calendars != old.google_calendars
        {
            self.agenda_ok = None;
            self.agenda_try = None;
            self.agenda_failed = false;
            self.ensure_agenda(0);
        }
        if self.cfg.weather_lat != old.weather_lat || self.cfg.weather_lon != old.weather_lon {
            self.weather = None;
            self.weather_ok = None;
            self.weather_try = None;
        }
        if self.cfg.agenda_peek && !old.agenda_peek {
            self.update_agenda_alert(Instant::now());
        }
        if self.cfg.agenda_days != old.agenda_days || self.cfg.clock_24h != old.clock_24h || self.cfg.week_start != old.week_start {
            self.agenda_rows_min = u64::MAX;
            self.agenda_view_min = u64::MAX;
        }
        // Switching the toggle on mid-session starts the listener on the worker that's already
        // running (or starts discovery too, if nothing was running yet). Switching it off again
        // only stops new transfers from being accepted after a restart: the worker has no
        // "stop listening" call, since the socket is cheap to keep and the alternative is a second
        // discovery/announce thread to tear down and recreate.
        if self.cfg.nearby_receive && !old.nearby_receive {
            if self.nearby_started {
                if !self.nearby_receiving {
                    self.nearby_receiving = true;
                    win::start_nearby_receiving(self.win.hwnd, self.nearby_shared.clone());
                }
            } else {
                self.ensure_nearby();
            }
        }
        let c = &self.cfg;
        self.clip.set_cap(c.history_size);
        self.clip.set_budget(c.image_budget_mb as usize * 1024 * 1024);
        self.clip_flags.images.store(c.clip_images, std::sync::atomic::Ordering::Relaxed);
        self.clip_flags.privacy.store(c.privacy_filter, std::sync::atomic::Ordering::Relaxed);
        if c.style != old.style {
            self.geo = layout::geo(c.style);
        }
        self.cv.ts = c.text_scale as f32 / 100.0;
        self.win.ui_scale = c.ui_scale as f32 / 100.0;
        if c.hotkey != old.hotkey {
            self.win.register_hotkey(c.hotkey);
        }
        if c.lock_peek != old.lock_peek {
            self.win.watch_lock_keys(c.lock_peek);
        }
        if c.album_art != old.album_art {
            let _ = self.media_tx.send(Msg::SetArt(c.album_art));
            if !c.album_art {
                self.media.art = None;
                self.media.accent = None;
            } else {
                let _ = self.media_tx.send(Msg::Refresh);
            }
        }
        if sound::config_differs(old, c) {
            self.sounds.rebuild(c);
        }
        if c.notifications != old.notifications {
            let _ = self.notify_tx.send(notify::Msg::Enable(c.notifications));
            self.notify_hint_shown = false;
            if c.notifications {
                self.on_notify(Instant::now()); // access may already be known to be blocked
            }
        }
        // A reloaded file knows nothing about the monitors, and the mirrors are sized by `ui_scale`.
        if self.cfg.displays == 0 || self.cfg.display != old.display || self.cfg.ui_scale != old.ui_scale {
            self.sync_displays();
        }
        // "Hide in full screen" and its behaviour apply at once.
        if self.cfg.hide_fullscreen != old.hide_fullscreen || self.cfg.fullscreen_mode != old.fullscreen_mode {
            self.refresh_blocked();
        }
        let c = &self.cfg;
        if c.visibility != old.visibility || c.ui_scale != old.ui_scale || c.style != old.style {
            self.apply_visibility();
        }
        self.update_game_workers();
        // Keep the Settings page inside its range if the history shrank, etc.
        self.scroll_target = self.scroll_target.min(self.clip.len().saturating_sub(VISIBLE_ROWS) as f32);
        self.trimmed = false;
        self.dirty = true;
    }

    // ---------------------------------------------------------------- power
    fn on_power(&mut self, now: Instant) {
        let ev = self.power.update(sys::power_now());
        if !self.cfg.power_alerts {
            return;
        }
        let pct_text = |p: Option<u8>| p.map_or(String::new(), |v| format!("{v}%"));
        let level = |p: Option<u8>| p.map(|v| v as f32 / 100.0);
        let (icon, l1, l2, lvl) = match ev {
            Some(PowerEvent::Plugged(p)) => (PowerIcon::Plugged, "Charger connected".to_string(), pct_text(p), level(p)),
            Some(PowerEvent::Unplugged(p)) => (PowerIcon::Unplugged, "On battery".to_string(), pct_text(p), level(p)),
            Some(PowerEvent::Low(p)) => (PowerIcon::Low, "Battery low".to_string(), format!("{p}% left"), level(Some(p))),
            Some(PowerEvent::Critical(p)) => {
                (PowerIcon::Low, "Battery critical".to_string(), format!("{p}% \u{b7} plug in now"), level(Some(p)))
            }
            Some(PowerEvent::Full) => (PowerIcon::Full, "Fully charged".to_string(), "100%".to_string(), Some(1.0)),
            None => return,
        };
        let mut info = PeekInfo::new(PeekKind::Power(icon), l1, l2);
        info.level = lvl;
        self.event_sound(sev::POWER, Sound::Power, false, now);
        self.start_peek(info, PEEK_MS, now);
        if self.expanded && self.tab == Tab::System {
            self.sample_now(); // refresh the battery ring right away
        }
    }

    fn tray_menu(&mut self) {
        let autostart = win::autostart_enabled();
        let launcher_label = match self.cfg.launcher_hotkey {
            Some(h) => format!("Launcher  ({})", h.render()),
            None => "Launcher".to_string(),
        };
        // With more than one monitor: where to show the island.
        let choices: Vec<(Choice, String)> = if self.monitors.len() > 1 {
            let mut v = vec![(Choice::Main, "Show on main display".to_string())];
            v.extend(self.monitors.iter().enumerate().map(|(i, m)| {
                let main = if m.primary { ", main" } else { "" };
                let label = format!("Show on display {}  ({}\u{d7}{}{main})", i + 1, m.right - m.left, m.bottom - m.top);
                (Choice::Nth(i.min(u8::MAX as usize - 1) as u8 + 1), label)
            }));
            v.push((Choice::All, "Show on all displays".to_string()));
            v
        } else {
            Vec::new()
        };
        let mut items = vec![
            (1usize, "Pin open  (Ctrl+Alt+N)", self.pinned),
            (8, launcher_label.as_str(), false),
            (6, "Open settings", false),
            (9, "Run setup", false),
            (2, if cfg!(windows) { "Start with Windows" } else { "Start at login" }, autostart),
            (0, "", false),
            (3, "Reload config", false),
            (4, "Open config file", false),
            (7, "Open sounds folder", false),
            (0, "", false),
            (5, "Quit", false),
        ];
        if !choices.is_empty() {
            let at = items.len() - 1; // above "Quit"
            let entries = choices.iter().enumerate().map(|(k, (c, label))| (DISPLAY_MENU + k, label.as_str(), self.cfg.display == *c));
            items.splice(at..at, entries.chain(std::iter::once((0, "", false))));
        }
        let chosen = win::popup_menu(self.win.hwnd, &items);
        self.win.restack(); // the menu brought the window forward
        match chosen {
            1 => self.toggle_pin(),
            2 => {
                win::set_autostart(!autostart);
                self.autostart = win::autostart_enabled();
            }
            3 => self.reload_config(),
            4 => {
                if let Some(p) = config::ensure_template() {
                    win::open_in_editor(&p);
                }
            }
            7 => {
                if let Some(p) = sound::prepare_folder() {
                    win::open_in_editor(&p);
                }
            }
            5 => unsafe { PostQuitMessage(0) },
            8 => self.open_launcher(Instant::now()),
            9 => self.start_setup(),
            6 => {
                self.set_tab(Tab::Settings);
                if !self.pinned {
                    self.toggle_pin();
                }
            }
            id if id >= DISPLAY_MENU => {
                if let Some(&(choice, _)) = choices.get(id - DISPLAY_MENU) {
                    let old = self.cfg.clone();
                    self.cfg.display = choice;
                    self.apply_config(&old);
                    config::save(&self.cfg);
                }
            }
            _ => {}
        }
    }

    fn reload_config(&mut self) {
        let old = std::mem::replace(&mut self.cfg, config::load());
        self.apply_config(&old);
        self.sounds.rebuild(&self.cfg); // also picks up .wav files added or removed meanwhile
        self.win.register_hotkey(self.cfg.hotkey);
        if !self.win.register_launcher_hotkey(self.cfg.launcher_hotkey) {
            self.launcher_hotkey_taken(Instant::now());
        }
        if self.cfg.launcher_hotkey.is_none() {
            self.close_launcher(true);
        }
        if !self.cfg.setup_done && self.setup.is_none() {
            self.start_setup();
        }
    }

    // ---------------------------------------------------------------- setup
    /// Open the first-run setup: the island expands and stays open until it is finished.
    fn start_setup(&mut self) {
        if self.setup.is_some() || self.game_bar {
            return;
        }
        if self.lau_open {
            self.close_launcher(true);
        }
        self.setup = Some(Setup::new());
        self.setup_hover = None;
        self.pinned = true;
        self.expand();
        self.dirty = true;
    }

    fn setup_hit(&self, x: f32, y: f32) -> Option<setup::Act> {
        let s = self.setup.as_ref()?;
        setup::hit(&s.buttons(&self.cfg, self.geo.content), x, y)
    }

    /// Save the config after the setup changed it and let the rest of the app follow.
    fn setup_commit(&mut self, old: &Config) {
        config::save(&self.cfg);
        self.apply_config(old);
        self.dirty = true;
    }

    fn on_setup_down(&mut self, x: f32, y: f32, now: Instant) {
        let Some(act) = self.setup_hit(x, y) else { return };
        self.sounds.ui(Sound::Tick, now);
        let old = self.cfg.clone();
        let Some(mut s) = self.setup.take() else { return };
        let effect = s.act(act, &mut self.cfg);
        self.setup = Some(s);
        self.dirty = true;
        match effect {
            Some(Effect::Changed) => self.setup_commit(&old),
            Some(Effect::Location) => devices::spawn_location(self.win.hwnd, self.setup_inbox.clone()),
            Some(Effect::PasteClientId) => self.paste_client(true, &old),
            Some(Effect::PasteClientSecret) => self.paste_client(false, &old),
            Some(Effect::SignIn) => {
                if let Some((id, secret)) = google::credentials(&self.cfg.google_client_id, &self.cfg.google_client_secret) {
                    win::spawn_google_signin(self.win.hwnd, self.setup_inbox.clone(), id, secret);
                }
            }
            Some(Effect::Finish) => {
                self.setup = None;
                self.setup_hover = None;
                self.pinned = false;
                self.leave_since = None;
                self.setup_commit(&old);
            }
            None => {}
        }
    }

    /// Take the OAuth client ID or secret from the clipboard.
    fn paste_client(&mut self, id: bool, old: &Config) {
        let text = arboard::Clipboard::new().ok().and_then(|mut c| c.get_text().ok()).unwrap_or_default();
        let text = text.trim();
        let valid = !text.is_empty() && text.len() <= 256 && !text.contains(char::is_whitespace);
        if !valid {
            if let Some(s) = self.setup.as_mut() {
                s.sign = setup::SignState::Failed("Copy the value first, then click again".to_string());
            }
            return;
        }
        if id {
            self.cfg.google_client_id = text.to_string();
        } else {
            self.cfg.google_client_secret = text.to_string();
        }
        if let Some(s) = self.setup.as_mut() {
            s.sign = setup::SignState::Idle;
        }
        self.setup_commit(old);
    }

    /// A location or sign-in job of the setup finished.
    fn on_setup_event(&mut self) {
        let (loc, sign) = {
            let mut inbox = self.setup_inbox.lock().unwrap_or_else(|e| e.into_inner());
            (inbox.location.take(), inbox.sign.take())
        };
        let old = self.cfg.clone();
        let mut changed = false;
        if let Some(s) = self.setup.as_mut() {
            if let Some(r) = loc {
                changed |= s.location_result(r, &mut self.cfg);
            }
            if let Some(r) = sign {
                changed |= s.sign_result(r, &mut self.cfg);
            }
        }
        if changed {
            self.setup_commit(&old);
        }
        self.dirty = true;
    }

    // ------------------------------------------------------------- launcher
    fn launcher_hotkey_taken(&mut self, now: Instant) {
        let name = self.cfg.launcher_hotkey.map_or_else(String::new, |h| h.render());
        let info = PeekInfo::new(
            PeekKind::Notification,
            "Launcher hotkey unavailable".to_string(),
            format!("{name} is taken \u{b7} see config.ini"),
        );
        self.start_peek(info, PEEK_MS * 2, now);
    }

    /// Spring the pill out into the search panel and give it the keyboard.
    fn open_launcher(&mut self, now: Instant) {
        if self.lau_open || !self.win.is_visible() || self.game_bar || self.cfg.launcher_hotkey.is_none() {
            return;
        }
        self.sounds.opened();
        self.sounds.ui(Sound::Open, now);
        self.search_active = false;
        self.peek = None;
        self.hover_since = None;
        self.leave_since = None;
        self.hover = Hit::None;
        self.launcher.reset();
        self.lau_files.clear();
        self.lau_query_due = None;
        self.lau_gen += 1;
        self.lau_cursor = self.cursor;
        // The window is only as tall as the island needs; the panel needs more room.
        if self.win.set_logical_height(launcher::WIN_H_OPEN) {
            self.cv.resize(self.win.size_px.0 as u32, self.win.size_px.1 as u32, self.win.scale);
        }
        self.lau_tall = true;
        self.lau_open = true;
        // Apps come from a Start Menu scan on the index worker (only when the list is stale).
        let tx = win::spawn_index_worker(self.win.hwnd, self.lau_shared.clone());
        if self.lau_scanned.map_or(true, |t| now.saturating_duration_since(t) > APPS_STALE) {
            let _ = tx.send(win::IndexReq::Scan);
            self.lau_scanned = Some(now);
        }
        self.lau_tx = Some(tx);
        self.lau_prev = self.win.take_focus();
        self.lau_focus_check = Some(now + FOCUS_CHECK);
        self.lau_windows = win::list_windows(self.win.hwnd);
        let recent: Vec<String> =
            self.usage.recent(UseKind::File, launcher::RECENT_FILE_FETCH).into_iter().map(str::to_string).collect();
        if !recent.is_empty() {
            if let Some(tx) = &self.lau_tx {
                let _ = tx.send(win::IndexReq::Recent(recent));
            }
        }
        self.trimmed = false;
        self.refresh_launcher(false);
        self.dirty = true;
    }

    /// Spring back into the pill. `restore_focus`: hand the keyboard back to the window that had
    /// it (not wanted after the user clicked another window, which has the keyboard already).
    fn close_launcher(&mut self, restore_focus: bool) {
        if !self.lau_open {
            return;
        }
        self.lau_open = false;
        self.lau_tx = None; // ends the index worker: nothing runs while the launcher is closed
        self.lau_query_due = None;
        self.lau_focus_check = None;
        self.lau_files = Vec::new();
        self.lau_windows = Vec::new();
        self.lau_recent_files = Vec::new();
        self.sounds.ui(Sound::Close, Instant::now());
        if restore_focus {
            win::restore_focus(self.lau_prev);
        }
        self.lau_prev = 0;
        self.trimmed = false;
        self.dirty = true;
    }

    /// The panel has folded back into the pill: shrink the window again and drop the results.
    fn finish_launcher_close(&mut self) {
        self.lau_tall = false;
        self.launcher.reset();
        if self.win.set_logical_height(layout::WIN_H) {
            self.cv.resize(self.win.size_px.0 as u32, self.win.size_px.1 as u32, self.win.scale);
        }
        self.trimmed = false;
        self.dirty = true;
    }

    /// Rebuild the rows from the query and what the index has delivered so far. `keep`: the query
    /// did not change (late results), so a selection the user made stays.
    fn refresh_launcher(&mut self, keep: bool) {
        let q = self.launcher.query().to_string();
        if let launcher::Query::Command(c) = launcher::parse_query(&q) {
            let word = c.trim().split_once(char::is_whitespace).map_or(c.trim(), |(w, _)| w);
            if word.eq_ignore_ascii_case("send") {
                self.ensure_nearby();
            }
        }
        let clips: Vec<(usize, String)> = match launcher::parse_query(&q) {
            launcher::Query::Search(t) => self
                .clip
                .filter(t)
                .into_iter()
                .take(launcher::MAX_CLIPS)
                .filter_map(|i| self.clip.get(i).map(|e| (i, single_line(&e.preview, 90))))
                .collect(),
            launcher::Query::Command(_) | launcher::Query::Windows(_) | launcher::Query::Emoji(_) => Vec::new(),
        };
        let rates = match &self.lau_rates {
            Some((r, _)) => RateStatus::Ready(r),
            None if self.lau_rates_loading => RateStatus::Loading,
            None => RateStatus::Unavailable,
        };
        // The dev console can stand in a fixed set, so the Files section shows without an index.
        #[cfg(devconsole)]
        let files: &[String] = self.demo_files.as_deref().unwrap_or(&self.lau_files);
        #[cfg(not(devconsole))]
        let files: &[String] = &self.lau_files;
        let nearby_aliases: Vec<String> = self.nearby.iter().map(|d| d.alias.clone()).collect();
        let shelf_files: Vec<(String, String)> =
            self.shelf.items().iter().filter(|it| !it.dir).map(|it| (it.name.clone(), it.path.clone())).collect();
        let sources = launcher::Sources {
            apps: &self.lau_apps,
            files,
            clips: &clips,
            windows: &self.lau_windows,
            active: self.lau_prev,
            usage: &self.usage,
            recent_files: &self.lau_recent_files,
            now: unix_now(),
            rates,
            shortcuts: &self.cfg.shortcuts,
            also: &self.cfg.currency_also,
            nearby: &nearby_aliases,
            shelf_files: &shelf_files,
        };
        let items = launcher::build_items(&q, &sources);
        self.launcher.set_items(items, keep);
        self.dirty = true;
    }

    fn on_launcher_query_changed(&mut self, now: Instant) {
        self.lau_gen += 1; // answers for the older text are stale
        let (wants_files, wants_rates) = match launcher::parse_query(self.launcher.query()) {
            launcher::Query::Search(t) => (launcher::files_sql(t, 1).is_some(), convert::wants_rates(t)),
            launcher::Query::Command(_) | launcher::Query::Windows(_) | launcher::Query::Emoji(_) => (false, false),
        };
        if wants_rates {
            self.ensure_rates();
        }
        if wants_files {
            self.lau_query_due = Some(now + FILE_DEBOUNCE);
        } else {
            self.lau_query_due = None;
            self.lau_files.clear();
        }
        self.refresh_launcher(false);
    }

    fn on_launcher_char(&mut self, c: char, now: Instant) {
        if self.launcher.push_char(c) {
            self.on_launcher_query_changed(now);
        }
    }

    fn on_launcher_key(&mut self, vk: usize, now: Instant) {
        let bar = self.launcher.bar_item().is_some();
        match vk {
            VK_ESCAPE if bar => {
                self.launcher.close_bar();
            }
            VK_ESCAPE => self.close_launcher(true),
            VK_RETURN if bar => {
                if let Some(a) = self.launcher.bar_action(self.launcher.bar_button()) {
                    self.run_action(a, now);
                }
            }
            VK_RETURN => self.run_selected(now),
            VK_BACK => {
                if self.launcher.backspace() {
                    self.on_launcher_query_changed(now);
                }
            }
            VK_TAB => {
                // Tab opens the action bar on a file row and walks down on any other.
                if !self.launcher.toggle_bar() {
                    self.launcher.move_selection(1);
                }
            }
            VK_DELETE => {
                if self.launcher.delete_forward() {
                    self.on_launcher_query_changed(now);
                }
            }
            // Left and Right edit the query while it has text; with an empty query they still move
            // through the results grid.
            VK_LEFT if !bar && !self.launcher.query().is_empty() => self.launcher.move_caret(false),
            VK_RIGHT if !bar && !self.launcher.query().is_empty() => self.launcher.move_caret(true),
            VK_LEFT if bar => self.launcher.move_button(-1),
            VK_RIGHT if bar => self.launcher.move_button(1),
            VK_LEFT => {
                self.launcher.move_grid(-1, 0);
            }
            VK_RIGHT => {
                self.launcher.move_grid(1, 0);
            }
            VK_DOWN => {
                if !self.launcher.move_grid(0, 1) {
                    self.launcher.move_selection(1);
                }
            }
            VK_UP => {
                if !self.launcher.move_grid(0, -1) {
                    self.launcher.move_selection(-1);
                }
            }
            VK_NEXT => self.launcher.page_selection(1),
            VK_PRIOR => self.launcher.page_selection(-1),
            VK_HOME => self.launcher.select_edge(false),
            VK_END => self.launcher.select_edge(true),
            _ => {}
        }
        self.dirty = true;
    }

    /// Ctrl+Enter / Ctrl+C / Ctrl+O on the selected row.
    fn on_launcher_ctrl(&mut self, key: launcher::CtrlKey, now: Instant) {
        if let Some(a) = self.launcher.selected().and_then(|it| launcher::ctrl_action(it, key)) {
            self.run_action(a, now);
        }
    }

    fn on_launcher_down(&mut self, btn: Btn, x: f32, y: f32, now: Instant) {
        if btn != Btn::Left {
            return;
        }
        let mt = layout::margin_top(self.cfg.style);
        let field = launcher::search_rect(mt);
        if field.contains(x, y) {
            let at = ui::field_caret_at(&mut self.cv, self.launcher.query(), self.launcher.caret(), field.w - 72.0, 13.0, x - (field.x + 26.0));
            self.launcher.set_caret(at);
            self.dirty = true;
            return;
        }
        if let Some(b) = self.launcher.bar_button_at(mt, x, y) {
            self.launcher.set_button(b);
            if let Some(a) = self.launcher.bar_action(b) {
                self.run_action(a, now);
            }
            return;
        }
        if let Some(i) = self.launcher.item_at(mt, x, y) {
            self.launcher.select(i);
            if let Some(item) = self.launcher.items().get(i).cloned() {
                self.run_action(item.action, now);
            }
            return;
        }
        // A click that lands in the window but beside the panel closes it.
        let panel = layout::pill_rect(self.cfg.style, launcher::PANEL_W, self.launcher.height());
        if !panel.contains(x, y) {
            self.close_launcher(true);
        }
    }

    /// A moving pointer selects the row under it; a still one leaves the keyboard selection alone.
    fn update_launcher_hover(&mut self) {
        let (cx, cy) = self.cursor;
        if (cx, cy) == self.lau_cursor {
            return;
        }
        self.lau_cursor = (cx, cy);
        let mt = layout::margin_top(self.cfg.style);
        if let Some(i) = self.launcher.item_at(mt, cx, cy) {
            if i != self.launcher.selected_index() {
                self.launcher.select(i);
                self.dirty = true;
            }
        }
    }

    fn run_selected(&mut self, now: Instant) {
        if let Some(item) = self.launcher.selected().cloned() {
            self.run_action(item.action, now);
        }
    }

    fn run_action(&mut self, action: launcher::Action, now: Instant) {
        use launcher::Action as A;
        match action {
            A::Nothing => {}
            // The keyboard goes back first: the launched window then takes it from there.
            A::Launch(path) => {
                self.record_use(UseKind::App, &path);
                self.close_launcher(true);
                win::open_in_editor(Path::new(&path));
            }
            A::Open(path) => {
                self.record_use(UseKind::File, &path);
                self.close_launcher(true);
                win::open_in_editor(Path::new(&path));
            }
            // The island owns the keyboard until the window is switched, so nothing is handed back.
            A::Focus(hwnd) => {
                self.close_launcher(false);
                win::focus_window(hwnd);
            }
            A::Web(url) => {
                self.close_launcher(true);
                win::open_url(&url);
            }
            A::Paste(i) => {
                self.close_launcher(true);
                self.paste_row(i, now);
            }
            A::Copy(text) => {
                self.close_launcher(true);
                let info = PeekInfo::new(PeekKind::Clip, "Copied".to_string(), single_line(&text, 40));
                let _ = self.clip_tx.send(ClipCmd::Write(text));
                self.start_peek(info, PEEK_MS, now);
            }
            A::Run(cmd) => {
                self.close_launcher(true);
                self.run_command(cmd, now);
            }
            A::Shell(target) => {
                self.close_launcher(true);
                win::run_shortcut(&target);
            }
            // Explorer and the chooser take the keyboard themselves.
            A::Reveal(path) => {
                self.close_launcher(false);
                win::reveal_in_folder(&path);
            }
            A::OpenWith(path) => {
                self.close_launcher(false);
                win::open_with(&path);
            }
            A::PasteText(text) => {
                self.close_launcher(true);
                self.paste_text(text, now);
            }
            A::SendNearby(alias, path) => {
                self.close_launcher(true);
                if let Some(d) = self.nearby.iter().position(|dev| dev.alias == alias) {
                    self.nearby_send_paths(vec![path], d);
                }
            }
        }
    }

    /// Put `text` on the clipboard and type Ctrl+V into the window that had the keyboard.
    fn paste_text(&mut self, text: String, now: Instant) {
        let seq0 = win::clipboard_seq();
        let _ = self.clip_tx.send(ClipCmd::Write(text));
        self.paste = Some(PasteJob { seq0, started: now, next: now + PASTE_MIN });
    }

    /// Put history row `i` on the clipboard and type Ctrl+V into the window that had the keyboard.
    /// The write happens on the clipboard worker, so Ctrl+V waits until the clipboard changed.
    fn paste_row(&mut self, i: usize, now: Instant) {
        let Some(e) = self.clip.get(i) else { return };
        let cmd = match &e.image {
            Some(img) => ClipCmd::WriteImage(img.clone()),
            None => ClipCmd::Write(e.text.clone()),
        };
        let seq0 = win::clipboard_seq();
        let _ = self.clip_tx.send(cmd);
        self.clip.bump(i);
        self.paste = Some(PasteJob { seq0, started: now, next: now + PASTE_MIN });
    }

    fn run_command(&mut self, cmd: launcher::Command, now: Instant) {
        use launcher::Command as C;
        match cmd {
            C::Timer(secs) => {
                self.timer_mode = TimerMode::Countdown;
                let t = self.clock_ms(now);
                self.timer.start_secs(secs, t);
                self.last_timer_secs = u64::MAX;
                let info = PeekInfo::new(PeekKind::Timer, "Timer started".to_string(), launcher::fmt_duration(secs));
                self.start_peek(info, PEEK_MS, now);
            }
            C::Settings => {
                self.set_tab(Tab::Settings);
                if !self.pinned {
                    self.toggle_pin();
                } else {
                    self.expand();
                }
            }
            C::Stopwatch => {
                self.timer_mode = TimerMode::Stopwatch;
                self.stopwatch.reset();
                let t = self.clock_ms(now);
                self.stopwatch.toggle(t); // from stopped to running
                self.last_timer_secs = u64::MAX;
                let info = PeekInfo::new(PeekKind::Timer, "Stopwatch started".to_string(), "see the Timer tab".to_string());
                self.start_peek(info, PEEK_MS, now);
            }
            C::StopTimer => {
                self.timer.reset();
                self.stopwatch.reset();
                self.last_timer_secs = u64::MAX;
                let info = PeekInfo::new(PeekKind::Timer, "Timer stopped".to_string(), "countdown and stopwatch reset".to_string());
                self.start_peek(info, PEEK_MS, now);
            }
            C::Pin => self.toggle_pin(),
            C::System(sc) => {
                let (exe, args) = sc.program();
                win::run_hidden(exe, args);
                if matches!(sc, launcher::SysCmd::Restart | launcher::SysCmd::Shutdown) {
                    let what = if sc == launcher::SysCmd::Restart { "Restarting" } else { "Shutting down" };
                    let info = PeekInfo::new(
                        PeekKind::Timer,
                        format!("{what} in {} s", launcher::POWER_DELAY_SECS),
                        "undo: > cancel shutdown".to_string(),
                    );
                    self.start_peek(info, (launcher::POWER_DELAY_SECS as u64) * 1000, now);
                }
            }
            C::Shell(target) => win::open_in_editor(Path::new(target)),
            C::ReloadConfig => {
                self.reload_config();
                let info = PeekInfo::new(PeekKind::Notification, "Config reloaded".to_string(), "config.ini".to_string());
                self.start_peek(info, PEEK_MS, now);
            }
            C::OpenConfig => {
                if let Some(p) = config::ensure_template() {
                    win::open_in_editor(&p);
                }
            }
            C::OpenSounds => {
                if let Some(p) = sound::prepare_folder() {
                    win::open_in_editor(&p);
                }
            }
            C::Quit => unsafe { PostQuitMessage(0) },
            C::Note(text) => self.save_note(&text, now),
            C::Task { text, due } => {
                let info = if self.add_task(&text, due) {
                    PeekInfo::new(PeekKind::Task(false), "Task added".to_string(), single_line(&text, 60))
                } else {
                    PeekInfo::new(PeekKind::Task(false), "Task list is full".to_string(), format!("at most {} tasks", tasks::MAX_TASKS))
                };
                self.start_peek(info, PEEK_MS, now);
            }
            C::Remind { secs, text } => {
                let t = self.clock_ms(now);
                let info = match add_reminder_secs(&mut self.reminders, t, secs) {
                    Some(due) => {
                        self.reminder_texts.push((due, text.clone()));
                        let line2 = if text.is_empty() { launcher::fmt_duration(secs) } else { format!("{} \u{b7} {}", launcher::fmt_duration(secs), single_line(&text, 50)) };
                        PeekInfo::new(PeekKind::Timer, "Reminder set".to_string(), line2)
                    }
                    None => PeekInfo::new(PeekKind::Timer, "Too many reminders".to_string(), format!("at most {} at a time", crate::timer::MAX_REMINDERS)),
                };
                self.start_peek(info, PEEK_MS, now);
            }
            C::ClearClipboard => {
                self.clip.clear_unpinned();
                self.scroll_target = 0.0;
                let _ = self.clip_tx.send(ClipCmd::Clear);
                let info = PeekInfo::new(PeekKind::Clip, "Clipboard cleared".to_string(), "history and clipboard".to_string());
                self.start_peek(info, PEEK_MS, now);
            }
        }
        self.dirty = true;
    }

    /// Start the once-a-day exchange-rate download when a currency conversion has been typed and
    /// the cached rates are missing or old. Failures are not retried for a few minutes.
    fn ensure_rates(&mut self) {
        let now = unix_now();
        if !self.lau_rates_cache_read {
            self.lau_rates_cache_read = true;
            self.lau_rates = config::rates_file().and_then(|p| convert::load(&p));
        }
        let fetched = self.lau_rates.as_ref().map(|(_, t)| *t);
        if self.lau_rates_loading || !convert::should_fetch(fetched, self.lau_rates_failed, now) {
            return;
        }
        self.lau_rates_loading = true;
        win::spawn_rates_fetch(self.win.hwnd, self.lau_shared.clone(), config::rates_file());
    }

    fn record_use(&mut self, kind: UseKind, key: &str) {
        self.usage.record(kind, key, unix_now());
        save_usage(&self.usage);
    }

    /// The worker posted new data: a Start Menu scan, file hits, recent files or exchange rates.
    fn on_launcher_data(&mut self) {
        let (apps, files, recent, rates) = {
            let mut sh = self.lau_shared.lock().unwrap_or_else(|e| e.into_inner());
            (sh.apps.take(), sh.files.take(), sh.recent.take(), sh.rates.take())
        };
        let mut changed = false;
        match rates {
            Some(RatesReply::Fresh(r)) => {
                self.lau_rates = Some((r, unix_now()));
                self.lau_rates_loading = false;
                self.lau_rates_failed = None;
                changed = true;
            }
            Some(RatesReply::Failed) => {
                self.lau_rates_loading = false;
                self.lau_rates_failed = Some(unix_now());
                changed = true;
            }
            None => {}
        }
        if let Some((alive, gone)) = recent {
            if !gone.is_empty() {
                for k in &gone {
                    self.usage.forget(UseKind::File, k);
                }
                save_usage(&self.usage);
            }
            if self.lau_open {
                self.lau_recent_files = alive;
                changed = true;
            }
        }
        if let Some(a) = apps {
            self.lau_apps = a;
            changed = true;
        }
        if let Some((gen, hits)) = files {
            if self.lau_open && gen == self.lau_gen {
                self.lau_files = hits;
                changed = true;
            }
        }
        if changed && self.lau_open {
            self.refresh_launcher(true);
        }
    }

    /// Debounced file query, focus check and the pending paste.
    fn update_launcher_timers(&mut self, now: Instant) {
        if let Some(t) = self.lau_query_due {
            if now >= t {
                self.lau_query_due = None;
                if let (Some(tx), launcher::Query::Search(text)) = (&self.lau_tx, launcher::parse_query(self.launcher.query())) {
                    let _ = tx.send(win::IndexReq::Files(self.lau_gen, text.to_string()));
                }
            }
        }
        if let Some(t) = self.lau_focus_check {
            if now >= t {
                self.lau_focus_check = None;
                // The keyboard never arrived (another app holds the foreground lock): do not
                // leave a panel that cannot be typed into on screen.
                if self.lau_open && !self.win.is_foreground() {
                    self.close_launcher(false);
                }
            }
        }
        if let Some(job) = self.paste {
            if now >= job.next {
                let waited = now.saturating_duration_since(job.started);
                if win::clipboard_seq() != job.seq0 && !self.win.is_foreground() {
                    win::send_ctrl_v();
                    self.paste = None;
                } else if waited > PASTE_GIVE_UP {
                    self.paste = None; // the write never landed: pasting would paste the old clipboard
                } else {
                    self.paste = Some(PasteJob { next: now + PASTE_POLL, ..job });
                }
            }
        }
    }

    // --------------------------------------------------------------- render
    fn render(&mut self, now: Instant) {
        if self.expanded && self.tab == Tab::Agenda {
            self.agenda_rows_now();
            self.agenda_view_now();
        }
        if self.expanded && self.tab == Tab::Home {
            self.agenda_rows_now(); // keeps the Home card's "next 2 events" fresh
        }
        let press = self.press_s.pos;
        let w = (self.sw.pos * (1.0 - 0.012 * press)).max(40.0);
        let h = (self.sh.pos * (1.0 - 0.020 * press)).max(20.0);
        let mut pill = layout::pill_rect(self.cfg.style, w, h);
        // Hidden: slid up past the screen edge.
        pill.y -= clamp01(self.hide_s.pos) * (pill.bottom() + 2.0);
        let mut t_open = clamp01((self.sh.pos - COLLAPSED.1) / (EXPANDED.1 - COLLAPSED.1));
        let lau_mix = clamp01(self.lau_s.pos);
        if self.lau_tall {
            t_open = t_open.max(lau_mix); // the notch ears and the shadow follow the launcher too
        }
        let flash = self
            .flash
            .map(|(i, t0)| (i, clamp01(1.0 - now.saturating_duration_since(t0).as_secs_f32() / FLASH_SECS)));
        let accent = self.cfg.accent.or(self.media.accent).unwrap_or(DEFAULT_ACCENT);
        let clock = self.cfg.idle_clock.then(|| {
            self.clock_min = Self::local_minute();
            let secs = self.clock_min as i64 * 60;
            ui::Clock { date: agenda::date_title(secs.div_euclid(86_400)), time: agenda::clock(secs, 0, self.cfg.clock_24h) }
        });

        let wanted: Vec<bool> = self.mirrors.iter().map(|(m, _)| self.mirror_wanted(&m.monitor)).collect();

        let mut scene = Scene {
            cfg: &self.cfg,
            clock: clock.as_ref(),
            geo: &self.geo,
            pill,
            t_open,
            peek_mix: clamp01(self.peek_s.pos),
            tab_pos: self.tab_s.pos,
            hover: self.hover,
            pinned: self.pinned,
            now: now.saturating_duration_since(self.start).as_secs_f32(),
            media: &self.media,
            media_pos_ms: self.media.pos_ms(now),
            clip: &self.clip,
            scroll: self.scroll_s.pos,
            sscroll: self.sscroll_s.pos,
            scat: self.settings_cat,
            settings_search: &self.settings_search,
            settings_caret: self.settings_caret,
            edit_row: self.edit_setting,
            edit_text: &self.edit_text,
            autostart: self.autostart,
            saved: self.saved_at.map_or(0.0, |t0| {
                let e = now.saturating_duration_since(t0).as_secs_f32();
                clamp01(1.0 - (e - SAVED_HOLD) / SAVED_FADE)
            }),
            row_note: self.row_note.map(|(id, note, _)| (id, note)),
            timer: self.timer_view(now),
            flash,
            gauges: [self.gauge[0].pos, self.gauge[1].pos, self.gauge[2].pos],
            stats: &self.sampler.stats,
            accent,
            peek: self.peek.as_ref().map(|(p, _)| p),
            search: &self.search,
            search_caret: self.search_caret,
            search_active: self.search_active,
            game_bar: self.game_bar,
            frames: self.frames,
            fps_state: self.fps.state,
            ping_ms: self.pinger.ms(),
            mic_on: self.cfg.privacy_dot && self.in_use.mic.is_some(),
            cam_on: self.cfg.privacy_dot && self.in_use.cam.is_some(),
            shelf: &self.shelf,
            shelf_scroll: self.shelf_s.pos,
            unix_now: unix_now(),
            drag_over: self.drag_over,
            nearby: &self.nearby,
            nearby_xfer: self.nearby_view.as_ref(),
            nearby_in: self.nearby_in.as_ref(),
            nearby_ask: self.nearby_ask.as_ref(),
            nearby_pin: &self.nearby_pin,
            pin_input: &self.pin_input,
            drag_device: self.drag_device,
            tasks: &self.tasks,
            task_input: &self.task_input,
            task_caret: self.task_caret,
            launcher_caret: self.launcher.caret(),
            task_active: self.task_active,
            utc_offset: if self.expanded && self.tab == Tab::Tasks { win::local_utc_offset() } else { 0 },
            agenda_rows: &self.agenda_rows,
            agenda_state: self.agenda_state(),
            agenda_view: self.agenda_view,
            agenda_cells: &self.agenda_cells,
            agenda_sel: self.agenda_sel,
            agenda_month_title: &self.agenda_month_title,
            agenda_day_title: &self.agenda_day_title,
            agenda_day_rows: &self.agenda_day_rows,
            agenda_day_more: self.agenda_day_more,
            agenda_creds: google::credentials(&self.cfg.google_client_id, &self.cfg.google_client_secret).is_some(),
            agenda_can_connect: self.agenda_can_connect(),
            weather: self.weather.as_ref(),
            weather_configured: self.cfg.weather_lat.is_some() && self.cfg.weather_lon.is_some(),
            setup: self.setup.as_ref().map(|s| ui::SetupScene { state: s, hover: self.setup_hover }),
            launcher: (self.lau_tall && lau_mix > 0.001).then_some(LauncherScene { state: &self.launcher, mix: lau_mix }),
        };
        if self.win.is_visible() {
            self.marquee = ui::draw(&mut self.cv, &scene);
            self.win.present(self.cv.pm.data());
        }
        if !self.mirrors.is_empty() {
            // Mirrors are the collapsed pill, growing for a peek. They never copy the island's
            // opening and closing, which would make them twitch.
            let peeking = clamp01(self.peek_s.pos);
            let (w, h) = (lerp(COLLAPSED.0, PEEK.0, peeking), lerp(COLLAPSED.1, PEEK.1, peeking));
            scene.pill = layout::pill_rect(self.cfg.style, w, h);
            scene.peek_mix = peeking;
            scene.t_open = 0.0;
            scene.hover = Hit::None;
            scene.launcher = None;
            scene.game_bar = false;
            // The one under the island is painted too, hidden: ready the moment the island leaves.
            for ((mirror, pm), show) in self.mirrors.iter_mut().zip(wanted) {
                let mut scale = mirror.scale;
                self.cv.swap_target(pm, &mut scale);
                ui::draw(&mut self.cv, &scene);
                mirror.present(self.cv.pm.data());
                self.cv.swap_target(pm, &mut scale);
                if show {
                    mirror.show();
                } else {
                    mirror.hide();
                }
            }
        }
        self.last_render = now;
        self.dirty = false;
    }
}

/// The pointer in screen pixels.
fn win_cursor() -> (i32, i32) {
    crate::ffi::cursor_pos()
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Delete the private copies behind removed shelf items (links are never touched).
fn purge(items: Vec<Item>) {
    if let Some(dir) = config::shelf_dir() {
        for it in &items {
            shelf::remove_owned(it, &dir);
        }
    }
}

/// The shelf as it was left, minus what expired or vanished meanwhile.
fn load_shelf(cfg: &Config) -> Shelf {
    let mut s = config::shelf_list()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| shelf::from_text(&t))
        .unwrap_or_default();
    if cfg.shelf_expire == ShelfExpire::OnQuit {
        purge(s.clear()); // a crash skipped the clean-up at quit
    } else {
        purge(s.take_expired(unix_now(), cfg.shelf_expire));
        purge(s.take_missing(|i| Path::new(&i.path).exists()));
    }
    save_shelf(&s);
    s
}

fn save_shelf(s: &Shelf) {
    let Some(p) = config::shelf_list() else { return };
    if s.is_empty() {
        let _ = std::fs::remove_file(&p);
        return;
    }
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = p.with_extension("txt.tmp");
    if std::fs::write(&tmp, shelf::to_text(s)).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

fn load_tasks() -> Tasks {
    config::tasks_file()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| Tasks::from_text(&t, unix_now()))
        .unwrap_or_default()
}

fn save_tasks(t: &Tasks) {
    let Some(p) = config::tasks_file() else { return };
    if t.is_empty() {
        let _ = std::fs::remove_file(&p);
        return;
    }
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = p.with_extension("txt.tmp");
    if std::fs::write(&tmp, t.to_text()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

fn load_usage() -> Usage {
    config::usage_file()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| Usage::from_text(&t))
        .unwrap_or_default()
}

fn save_usage(u: &Usage) {
    let Some(p) = config::usage_file() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = p.with_extension("txt.tmp");
    if std::fs::write(&tmp, u.to_text()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

/// The "Copied ..." peek for a freshly added clipboard entry.
fn peek_for_entry(e: &Entry) -> PeekInfo {
    let mut info = match e.kind {
        Kind::Text => PeekInfo::new(PeekKind::Clip, "Copied".to_string(), single_line(&e.text, 80)),
        Kind::Link(_) => PeekInfo::new(PeekKind::Clip, "Copied link".to_string(), single_line(&e.preview, 80)),
        Kind::Color((r, g, b)) => {
            let mut i = PeekInfo::new(PeekKind::Clip, "Copied colour".to_string(), format!("#{r:02X}{g:02X}{b:02X}"));
            i.color = Some((r, g, b));
            i
        }
        Kind::Files(n) => {
            let title = if n == 1 { "Copied file".to_string() } else { format!("Copied {n} files") };
            PeekInfo::new(PeekKind::Clip, title, single_line(&e.preview, 80))
        }
        Kind::Image => {
            let (line2, thumb) = match &e.image {
                Some(img) => (
                    format!("{}\u{d7}{} \u{b7} {}", img.w, img.h, fmt_bytes(img.raw_len)),
                    pixmap_from_rgba(img.thumb.clone(), img.thumb_w, img.thumb_h),
                ),
                None => (String::new(), None),
            };
            let mut i = PeekInfo::new(PeekKind::Clip, "Copied image".to_string(), line2);
            i.thumb = thumb;
            i
        }
    };
    if info.line2.is_empty() {
        info.line2 = " ".to_string();
    }
    info
}

/// Caret keys for a single-line field: Backspace, Delete, Left, Right, Home and End. False for any
/// other key, which the caller handles itself.
fn edit_field_key(text: &mut String, at: &mut usize, vk: usize) -> bool {
    match vk {
        VK_BACK => {
            caret::backspace(text, at);
        }
        VK_DELETE => {
            caret::delete(text, *at);
        }
        VK_LEFT => *at = caret::left(*at),
        VK_RIGHT => *at = caret::right(text.as_str(), *at),
        VK_HOME => *at = 0,
        VK_END => *at = caret::len(text.as_str()),
        _ => return false,
    }
    true
}
