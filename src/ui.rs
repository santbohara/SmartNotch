//! Everything that is drawn: the pill silhouette, the compact (collapsed / peek) content and the
//! three tab pages. Pure drawing: it reads a `Scene` snapshot and paints into the `Canvas`.
//! All coordinates are logical pixels; positions of controls come from `layout::Geo`, the same
//! source the hit-testing uses, so drawing and clicking can never disagree.

use crate::agenda::{self, MonthDay};
use crate::config::{gb, Config};
use crate::fps::{FrameStats, State as FpsState};
use crate::gfx::{self, pixmap_from_rgba, rgba, Canvas, Weight};
use crate::history::{History, Kind};
use crate::launcher::{self, Action, Launcher, Line, Query, Section};
use crate::layout::{
    self, agenda_connect_rect, agenda_geo, ask_geo, game_bar_rect_w, margin_top, nearby_geo, settings_ctl_right, shelf_split, Geo, Hit,
    Rect, Style, Tab,
    CLIP_LIST_OFFSET, CLIP_VISIBLE_ROWS, ROW_H,
    TAB_COUNT, TASK_X_W, TIMER_PRESETS, VISIBLE_ROWS, WIN_W,
};
use crate::media::MediaView;
use crate::nearby;
use crate::settings::{self, Ctl};
use crate::setup::{self, Setup, Step};
use crate::shelf::{self, Shelf};
use crate::sys::Stats;
use crate::tasks::{self, DueState, Tasks};
use crate::timer::fmt_clock;
use crate::weather::{self, Kind as Sky, Weather};
use crate::util::{fmt_bytes, fmt_rate, fmt_time, lerp, marquee_offset, smoothstep};
use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, TAU};
use tiny_skia::{Color, Pixmap};

const WHITE: (u8, u8, u8) = (255, 255, 255);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PeekKind {
    Track,
    Clip,
    Timer,
    Power(PowerIcon),
    /// A toast notification (app name is drawn as the line1/line2 already carry the text).
    Notification,
    /// Master volume changed (muted?); `level` carries the volume.
    Volume(bool),
    /// Screen brightness changed; `level` carries it.
    Brightness,
    /// Caps Lock (`true`) or Num Lock switched; line2 says on / off.
    Lock(bool, bool),
    /// An app started using the camera (`true`) or microphone.
    Privacy(bool),
    /// A Bluetooth device connected (`true`) or disconnected.
    Bluetooth(bool),
    /// A task is due (`true`) or about to be.
    Task(bool),
    /// A download is running, or (`true`) has just finished.
    Download(bool),
    /// Wi-Fi connected (`true`) or disconnected.
    Wifi(bool),
    /// A calendar event is about to start.
    Agenda,
    /// Today's weather.
    Weather(Sky),
}

/// One line of the Agenda tab.
#[derive(Clone, Debug, PartialEq)]
pub struct AgendaRow {
    /// Day column; empty when the row belongs to the same day as the one above.
    pub day: String,
    pub time: String,
    pub title: String,
    pub running: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgendaState {
    /// No calendar configured.
    NoSource,
    Loading,
    Failed,
    Ready,
}

/// What the Agenda tab shows: the upcoming list (`agenda_days` ahead), the month planner or one day of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgendaView {
    #[default]
    List,
    Month,
    Day,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PowerIcon {
    Plugged,
    Unplugged,
    Low,
    Full,
}

/// Text shown in the widened "peek" pill (new track / new clipboard item / timer / power).
#[derive(Clone)]
pub struct PeekInfo {
    pub kind: PeekKind,
    pub line1: String,
    pub line2: String,
    /// Clipboard image thumbnail.
    pub thumb: Option<Pixmap>,
    /// Clipboard colour swatch.
    pub color: Option<(u8, u8, u8)>,
    /// Battery level 0..=1 for power peeks, volume for volume peeks.
    pub level: Option<f32>,
    /// AUMID of the app a click on this peek opens (notifications).
    pub open: Option<String>,
}

impl PeekInfo {
    pub fn new(kind: PeekKind, line1: String, line2: String) -> Self {
        Self { kind, line1, line2, thumb: None, color: None, level: None, open: None }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimerMode {
    #[default]
    Countdown,
    Stopwatch,
    Reminders,
}

/// What the Timer tab looks like right now (computed by the app from `timer::{Timer,Stopwatch}`
/// and the reminder list).
#[derive(Clone, Debug, Default)]
pub struct TimerView {
    pub mode: TimerMode,
    pub running: bool,
    pub finished: bool,
    pub secs: u64,
    /// 1.0 = full, 0.0 = done. Always 1.0 in Stopwatch mode (nothing to count down from).
    pub frac: f32,
    pub total_min: u32,
    /// Remaining seconds of each pending reminder, soonest first.
    pub reminders: Vec<u64>,
}

/// The collapsed pill's date ("Mon 14 Dec") and time ("22:42" or "10:42 PM").
pub struct Clock {
    pub date: String,
    pub time: String,
}

pub struct Scene<'a> {
    pub cfg: &'a Config,
    /// Date and time for the collapsed pill; `None` when switched off.
    pub clock: Option<&'a Clock>,
    pub geo: &'a Geo,
    /// Current (animated) pill rectangle.
    pub pill: Rect,
    /// 0 = collapsed height, 1 = fully expanded height.
    pub t_open: f32,
    /// 0 = collapsed content, 1 = peek content.
    pub peek_mix: f32,
    /// Fractional tab index while the highlight slides.
    pub tab_pos: f32,
    pub hover: Hit,
    pub pinned: bool,
    /// Seconds since start; drives the equalizer and title marquee phases.
    pub now: f32,
    pub media: &'a MediaView,
    pub media_pos_ms: i64,
    pub clip: &'a History,
    /// Clipboard scroll position in rows.
    pub scroll: f32,
    /// Settings scroll position in rows.
    pub sscroll: f32,
    /// Which category the Settings tab shows (`None` = the home page with the category cards).
    pub scat: Option<settings::Cat>,
    /// The Settings home page's search field. Typing it filters rows across all categories.
    pub settings_search: &'a str,
    pub settings_caret: usize,
    /// The text row being edited, and the digits / path typed so far.
    pub edit_row: Option<settings::Id>,
    pub edit_text: &'a str,
    pub autostart: bool,
    /// 1 -> 0 fade of the "Saved" note after a settings change.
    pub saved: f32,
    /// A problem to show in place of this settings row's label.
    pub row_note: Option<(settings::Id, &'static str)>,
    pub timer: TimerView,
    /// (row index, 0..1 intensity) of the row that was just copied.
    pub flash: Option<(usize, f32)>,
    /// Displayed (spring-smoothed) CPU / RAM / battery fractions.
    pub gauges: [f32; 3],
    pub stats: &'a Stats,
    pub accent: (u8, u8, u8),
    pub peek: Option<&'a PeekInfo>,
    /// Current clipboard search text (empty = no filter).
    pub search: &'a str,
    /// Caret position (character index) in `search`.
    pub search_caret: usize,
    /// The search box has keyboard focus (used only for the cursor-blink affordance).
    pub search_active: bool,
    /// Draw the tiny always-click-through game bar instead of the normal pill.
    pub game_bar: bool,
    /// Game-bar frame numbers (`None` = the game is not presenting) and tracker state.
    pub frames: Option<FrameStats>,
    pub fps_state: FpsState,
    pub ping_ms: Option<u32>,
    /// Privacy dots on the collapsed pill: an app uses the microphone / camera.
    pub mic_on: bool,
    pub cam_on: bool,
    /// The Shelf tab: its items, strip scroll (in tiles), unix time (for the footer) and whether a
    /// file is being dragged over the island right now.
    pub shelf: &'a Shelf,
    pub shelf_scroll: f32,
    pub unix_now: u64,
    pub drag_over: bool,
    /// The Shelf tab's Nearby rail: discovered LocalSend devices, the current transfer and the
    /// device row under a file drag (for the drop highlight).
    pub nearby: &'a [nearby::Device],
    pub nearby_xfer: Option<&'a nearby::Transfer>,
    /// A transfer arriving right now, and the PIN this app wants before accepting one.
    pub nearby_in: Option<&'a nearby::Incoming>,
    /// A transfer waiting for Accept / Decline.
    pub nearby_ask: Option<&'a nearby::Ask>,
    pub nearby_pin: &'a str,
    /// Digits typed into the rail's PIN field.
    pub pin_input: &'a str,
    pub drag_device: Option<usize>,
    /// The Tasks tab: the list, the text typed into its add field, whether that field has the
    /// keyboard, and the local UTC offset in seconds (for the due-time chips).
    pub tasks: &'a Tasks,
    pub task_input: &'a str,
    pub task_caret: usize,
    /// Caret position in the launcher's query.
    pub launcher_caret: usize,
    pub task_active: bool,
    pub utc_offset: i64,
    /// The Agenda tab: upcoming events, the state of the calendar read, the latest weather and
    /// whether a location is configured at all.
    pub agenda_rows: &'a [AgendaRow],
    pub agenda_state: AgendaState,
    pub agenda_view: AgendaView,
    /// The 42 cells of the month planner (empty until the first frame has computed them).
    pub agenda_cells: &'a [MonthDay],
    /// The day the month planner's panel shows.
    pub agenda_sel: i64,
    pub agenda_month_title: &'a str,
    pub agenda_day_title: &'a str,
    pub agenda_day_rows: &'a [AgendaRow],
    pub agenda_day_more: usize,
    /// The OAuth client is saved, so "Connect Google" can sign in straight away.
    pub agenda_creds: bool,
    /// No calendar at all, or a Google sign-in that failed: show the connect button.
    pub agenda_can_connect: bool,
    pub weather: Option<&'a Weather>,
    pub weather_configured: bool,
    /// The launcher panel while it is open or closing; `None` = the island as usual.
    pub launcher: Option<LauncherScene<'a>>,
    /// The first-run setup while it is open; it replaces the island's tabs.
    pub setup: Option<SetupScene<'a>>,
}

pub struct SetupScene<'a> {
    pub state: &'a Setup,
    pub hover: Option<setup::Act>,
}

/// What the launcher page needs to be painted.
pub struct LauncherScene<'a> {
    pub state: &'a Launcher,
    /// 0..1: how far the panel's content has taken over from the island's (springs with the pill).
    pub mix: f32,
}

fn white(a: f32) -> Color {
    rgba(WHITE, a)
}

/// Paints one frame. Returns true when something needs continuous redraws (scrolling title).
pub fn draw(cv: &mut Canvas, sc: &Scene) -> bool {
    cv.begin();
    if sc.game_bar {
        draw_game_bar(cv, sc);
        return false;
    }
    let p = sc.pill;
    let notch = sc.cfg.style == Style::Notch;
    let r_bot = (p.h * 0.5).min(30.0);
    let ear = if notch { lerp(8.0, 12.0, sc.t_open) } else { 0.0 };
    let silhouette = |r: Rect| {
        if notch {
            gfx::notch_path(r, r_bot, ear)
        } else {
            gfx::rrect(r, r_bot)
        }
    };

    // Soft shadow: a few translucent, slightly larger silhouettes underneath.
    let sh = smoothstep(0.02, 0.5, sc.t_open);
    if sh > 0.01 {
        for i in (1..=5).rev() {
            let d = i as f32 * 2.6;
            if let Some(path) = silhouette(p.inflate_xy(d, d * 0.9)) {
                cv.fill(&path, rgba((0, 0, 0), 0.045 * sh));
            }
        }
    }

    // The matte black body.
    if let Some(path) = silhouette(p) {
        cv.fill(&path, rgba((0, 0, 0), 1.0));
        if !notch {
            cv.stroke(&path, 1.0, white(0.07), false);
        }
    }
    if let Some(path) = silhouette(p) {
        cv.set_clip(path);
    }

    // The launcher's content cross-fades with whatever the island was showing.
    let lau_a = sc.launcher.as_ref().map_or(0.0, |l| smoothstep(0.35, 0.90, l.mix));
    let compact_a = (1.0 - smoothstep(0.12, 0.40, sc.t_open)) * (1.0 - lau_a);
    let exp_a = smoothstep(0.50, 0.92, sc.t_open) * (1.0 - lau_a);
    let mut marquee = false;
    if compact_a > 0.01 {
        draw_compact(cv, sc, compact_a);
    }
    if exp_a > 0.01 {
        marquee = draw_expanded(cv, sc, exp_a);
    }
    if let (Some(l), true) = (&sc.launcher, lau_a > 0.01) {
        draw_launcher(cv, sc, l, lau_a);
    }
    marquee
}

// ----------------------------------------------------------------- launcher
/// The launcher panel: the search field where the pill sits, the grouped results below it.
/// Positions come from `launcher.rs` (the same functions the mouse hit-testing uses).
fn draw_launcher(cv: &mut Canvas, sc: &Scene, l: &LauncherScene, a: f32) {
    let st = l.state;
    let mt = margin_top(sc.cfg.style);

    // Search field.
    let f = launcher::search_rect(mt);
    cv.fill_rrect(f, 10.0, white(0.10 * a));
    if let Some(p) = gfx::rrect(f.inflate(0.5), 10.5) {
        cv.stroke(&p, 1.0, rgba(sc.accent, 0.55 * a), false);
    }
    draw_magnifier(cv, f.x + 14.0, f.cy(), a);
    let tx = f.x + 26.0;
    if st.query().is_empty() {
        cv.text("Search apps, files, the web  \u{b7}  > commands  \u{b7}  : emoji", tx, f.cy() + 4.0, 12.0, Weight::Regular, WHITE, 0.38 * a);
    }
    draw_field_text(
        cv,
        tx,
        f.cy() + 4.5,
        f.w - 72.0,
        st.query(),
        sc.launcher_caret,
        13.0,
        Weight::Regular,
        0.95 * a,
        (sc.now * 2.0).fract() < 0.5,
        f.cy() - 7.5,
        15.0,
    );
    cv.text_centered("Esc", f.right() - 20.0, f.cy() + 3.5, 9.5, Weight::Semibold, WHITE, 0.35 * a);

    // Results.
    let cx = WIN_W * 0.5;
    if st.items().is_empty() {
        let msg = match launcher::parse_query(st.query()) {
            Query::Command(_) => "No matching command",
            Query::Windows(_) => "No matching window",
            Query::Emoji(_) => "No matching emoji",
            Query::Search(_) => "Type to search  \u{b7}  > commands  \u{b7}  win windows  \u{b7}  : emoji",
        };
        cv.text_centered(msg, cx, mt + launcher::HEADER_H + 17.0, 11.5, Weight::Regular, WHITE, 0.42 * a);
        return;
    }
    for (vi, line) in st.visible().iter().enumerate() {
        let r = launcher::line_rect(mt, vi);
        match *line {
            Line::Header(sec) => {
                cv.text(&sec.title().to_uppercase(), r.x + 12.0, r.y + 17.0, 9.5, Weight::Semibold, WHITE, 0.38 * a);
            }
            Line::Item(i) => {
                let it = &st.items()[i];
                let selected = i == st.selected_index();
                if selected {
                    cv.fill_rrect(r, 9.0, rgba(sc.accent, 0.26 * a));
                }
                // A recent entry looks like what it is: a file or an app.
                let kind = match (it.section, &it.action) {
                    (Section::Recent, Action::Open(_)) => Section::Files,
                    (Section::Recent, _) => Section::Apps,
                    (s, _) => s,
                };
                draw_launcher_badge(cv, kind, &it.title, Rect::new(r.x + 10.0, r.cy() - 9.0, 18.0, 18.0), sc.accent, a);
                let tx = r.x + 38.0;
                let verb = if selected { it.verb() } else { "" };
                let verb_w = if verb.is_empty() { 0.0 } else { cv.text_width(verb, 10.5, Weight::Semibold) + 10.0 };
                let avail = r.right() - tx - 12.0 - verb_w;
                let ty = r.y + 16.5;
                let title = cv.fit(&it.title, 12.5, Weight::Regular, avail);
                let tw = cv.text_width(&title, 12.5, Weight::Regular);
                cv.text(&title, tx, ty, 12.5, Weight::Regular, WHITE, 0.92 * a);
                if !it.detail.is_empty() && avail - tw > 40.0 {
                    let detail = cv.fit(&it.detail, 11.0, Weight::Regular, avail - tw - 10.0);
                    cv.text(&detail, tx + tw + 10.0, ty, 11.0, Weight::Regular, WHITE, 0.40 * a);
                }
                if !verb.is_empty() {
                    let w = cv.text_width(verb, 10.5, Weight::Semibold);
                    cv.text(verb, r.right() - 10.0 - w, r.y + 16.0, 10.5, Weight::Semibold, WHITE, 0.6 * a);
                }
            }
            Line::Actions(_) => {
                for (b, (rect, (label, _))) in launcher::bar_rects(mt, vi).iter().zip(launcher::FILE_ACTIONS).enumerate() {
                    let inner = rect.inflate(-1.5);
                    let on = b == st.bar_button();
                    cv.fill_rrect(inner, 7.0, if on { rgba(sc.accent, 0.55 * a) } else { white(0.10 * a) });
                    cv.text_centered(label, inner.cx(), inner.cy() + 4.0, 10.5, Weight::Semibold, WHITE, if on { 0.98 * a } else { 0.70 * a });
                }
            }
            Line::EmojiRow { first, sub } => {
                // A row scrolled half out of view is drawn from its visible line.
                if sub != 0 && vi != 0 {
                    continue;
                }
                for col in 0..launcher::EMOJI_COLS {
                    let Some(it) = st.items().get(first + col).filter(|it| it.section == Section::Emoji) else { break };
                    let tile = launcher::emoji_tile_rect(mt, vi as isize - sub as isize, col);
                    let on = first + col == st.selected_index();
                    cv.fill_rrect(tile, 10.0, if on { rgba(sc.accent, 0.30 * a) } else { white(0.07 * a) });
                    if on {
                        if let Some(p) = gfx::rrect(tile.inflate(0.5), 10.5) {
                            cv.stroke(&p, 1.0, rgba(sc.accent, 0.8 * a), false);
                        }
                    }
                    cv.text_centered(&it.title, tile.cx(), tile.cy() + 8.0, 24.0, Weight::Regular, WHITE, 0.95 * a);
                }
            }
            Line::Hint => {
                let text = match st.selected() {
                    Some(it) if it.section == Section::Emoji => format!("{}  \u{b7}  Enter paste  \u{b7}  Ctrl+C copy", it.detail),
                    _ if st.bar_item().is_some() => "\u{2190} \u{2192} choose  \u{b7}  Enter run  \u{b7}  Tab or Esc close".to_string(),
                    _ => "Tab actions  \u{b7}  Ctrl+Enter show in folder  \u{b7}  Ctrl+C copy path".to_string(),
                };
                cv.text(&text, r.x + 12.0, r.y + 17.0, 10.0, Weight::Regular, WHITE, 0.38 * a);
            }
        }
    }

    // Scroll indicator when there are more lines than fit.
    let total = st.total_lines();
    if total > launcher::MAX_LINES {
        let top = mt + launcher::HEADER_H;
        let h = launcher::MAX_LINES as f32 * launcher::LINE_H;
        let th = (h * launcher::MAX_LINES as f32 / total as f32).max(16.0);
        let max_scroll = (total - launcher::MAX_LINES) as f32;
        let ty = top + (h - th) * (st.scroll() as f32 / max_scroll).clamp(0.0, 1.0);
        let x = (WIN_W + launcher::PANEL_W) * 0.5 - 8.0;
        cv.fill_rrect(Rect::new(x, ty, 3.0, th), 1.5, white(0.22 * a));
    }
}

/// The small icon in front of a result row, one look per section.
fn draw_launcher_badge(cv: &mut Canvas, sec: Section, title: &str, b: Rect, accent: (u8, u8, u8), a: f32) {
    match sec {
        Section::Calc => {
            cv.fill_rrect(b, 5.0, rgba(accent, 0.34 * a));
            cv.text_centered("=", b.cx(), b.cy() + 4.5, 13.0, Weight::Semibold, WHITE, 0.95 * a);
        }
        Section::Windows => {
            let body = Rect::new(b.x + 1.0, b.y + 3.0, 16.0, 12.0);
            cv.fill_rrect(body, 2.5, white(0.24 * a));
            cv.fill_rrect(Rect::new(body.x, body.y, body.w, 3.5), 2.0, rgba(accent, 0.9 * a));
        }
        Section::Shortcuts => {
            cv.fill_rrect(b, 5.0, rgba(accent, 0.34 * a));
            cv.text_centered("/", b.cx(), b.cy() + 4.0, 12.0, Weight::Semibold, WHITE, 0.95 * a);
        }
        Section::Apps | Section::Recent => {
            cv.fill_rrect(b, 5.0, rgba(accent, 0.34 * a));
            let letter: String = title.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
            cv.text_centered(&letter, b.cx(), b.cy() + 4.0, 11.0, Weight::Semibold, WHITE, 0.95 * a);
        }
        Section::Files => {
            let page = Rect::new(b.x + 3.0, b.y + 1.0, 12.0, 16.0);
            cv.fill_rrect(page, 2.5, white(0.24 * a));
            for k in 0..3 {
                cv.fill_rrect(Rect::new(page.x + 2.5, page.y + 6.0 + k as f32 * 3.0, 7.0, 1.2), 0.6, white(0.55 * a));
            }
        }
        Section::Web => {
            cv.fill_circle(b.cx(), b.cy(), 8.5, white(0.14 * a));
            cv.text_centered("G", b.cx(), b.cy() + 4.0, 11.0, Weight::Semibold, WHITE, 0.9 * a);
        }
        Section::Clipboard => {
            cv.fill_rrect(Rect::new(b.x + 3.0, b.y + 2.5, 12.0, 14.5), 2.5, white(0.24 * a));
            cv.fill_rrect(Rect::new(b.x + 6.0, b.y + 0.5, 6.0, 4.0), 1.5, rgba(accent, 0.9 * a));
        }
        Section::Emoji => {}
        Section::Commands => {
            cv.fill_rrect(b, 5.0, white(0.16 * a));
            cv.text_centered(">", b.cx(), b.cy() + 4.0, 12.0, Weight::Semibold, accent, 0.95 * a);
        }
    }
}


// ------------------------------------------------------------------ compact
fn draw_compact(cv: &mut Canvas, sc: &Scene, a: f32) {
    let p = sc.pill;
    let m = &sc.media.info;
    let show_media = m.has_session && !(m.title.is_empty() && m.artist.is_empty());
    let ca = a * (1.0 - sc.peek_mix);
    let pa = a * sc.peek_mix;

    // Privacy dots at the far right (camera green, microphone orange, like iOS). They stay
    // through peeks; the peek content makes room for them.
    let mut dots_w = 0.0;
    for (on, col) in [(sc.cam_on, CAM_GREEN), (sc.mic_on, MIC_ORANGE)] {
        if on {
            cv.fill_circle(p.right() - 11.0 - dots_w, p.cy(), 3.2, rgba(col, a));
            dots_w += 9.0;
        }
    }
    if ca > 0.01 {
        let cy = p.cy();
        let right = p.right() - dots_w;
        // Running timer: a small ring and the remaining time. It sits on the right next to the
        // equalizer, or in the middle when nothing is playing.
        let mut eq_right = right - 14.0;
        if sc.timer.running {
            let txt = fmt_clock(sc.timer.secs);
            let tw = cv.text_width(&txt, 12.0, Weight::Semibold);
            let (ring_cx, text_x) = if show_media {
                let tx = right - 12.0 - tw;
                eq_right = tx - 18.0 - 12.0;
                (tx - 11.0, tx)
            } else {
                let gw = 12.0 + 6.0 + tw;
                let x0 = p.cx() - gw * 0.5;
                (x0 + 6.0, x0 + 18.0)
            };
            draw_ring(cv, ring_cx, cy, 5.5, 2.2, sc.timer.frac, sc.accent, ca);
            cv.text(&txt, text_x, cy + 4.3, 12.0, Weight::Semibold, WHITE, ca);
        }
        if show_media {
            if let Some(img) = &sc.media.art {
                cv.draw_image(img, Rect::new(p.x + 11.0, cy - 10.0, 20.0, 20.0), 6.0, ca);
            }
            draw_eq(cv, eq_right, cy, m.playing, sc.now, sc.accent, ca);
        } else if !sc.shelf.is_empty() {
            // Something waits on the shelf: a tiny tray and the item count on the left.
            let (x, n) = (p.x + 12.0, sc.shelf.len().to_string());
            draw_tray_icon(cv, x + 6.0, cy, 0.8, sc.accent, ca);
            cv.text(&n, x + 17.0, cy + 4.0, 11.0, Weight::Semibold, WHITE, 0.8 * ca);
        }
        // Date and time in the room the rest leaves: the middle when idle, between the cover art
        // and the equalizer while media is there. A timer without media already has the middle.
        if let Some(clock) = sc.clock.filter(|_| show_media || !sc.timer.running) {
            let (left, right) = if show_media {
                (p.x + 37.0, eq_right - 23.0)
            } else {
                (p.x + if sc.shelf.is_empty() { 12.0 } else { 42.0 }, right - 12.0)
            };
            draw_clock(cv, clock, p.cx(), cy, left, right, ca);
        }
    }
    if pa > 0.01 {
        if let Some(pk) = sc.peek {
            draw_peek(cv, sc, pk, pa, dots_w);
        }
    }
}

/// Date (dimmed) and time, centred on `cx` but kept inside `left..right`. When space is tight the
/// weekday goes first, then the whole date.
fn draw_clock(cv: &mut Canvas, clock: &Clock, cx: f32, cy: f32, left: f32, right: f32, a: f32) {
    const SIZE: f32 = 12.0;
    const GAP: f32 = 7.0;
    let room = right - left;
    let time_w = cv.text_width(&clock.time, SIZE, Weight::Semibold);
    if time_w > room {
        return;
    }
    let short = clock.date.split_once(' ').map_or(clock.date.as_str(), |(_, d)| d);
    let date = [clock.date.as_str(), short].into_iter().find(|d| cv.text_width(d, SIZE, Weight::Regular) + GAP + time_w <= room);
    let date_w = date.map_or(0.0, |d| cv.text_width(d, SIZE, Weight::Regular) + GAP);
    let x = (cx - (date_w + time_w) * 0.5).min(right - date_w - time_w).max(left);
    if let Some(d) = date {
        cv.text(d, x, cy + 4.3, SIZE, Weight::Regular, WHITE, 0.62 * a);
    }
    cv.text(&clock.time, x + date_w, cy + 4.3, SIZE, Weight::Semibold, WHITE, 0.95 * a);
}

/// Draw a pre-sized image inside `area`, keeping its aspect ratio.
fn draw_thumb(cv: &mut Canvas, px: &Pixmap, area: Rect, radius: f32, a: f32) {
    let (iw, ih) = (px.width() as f32, px.height() as f32);
    let s = (area.w / iw).min(area.h / ih);
    let (w, h) = (iw * s, ih * s);
    let r = Rect::new(area.cx() - w * 0.5, area.cy() - h * 0.5, w, h);
    cv.draw_image(px, r, radius.min(w * 0.5).min(h * 0.5), a);
}

/// Circular progress: a faint full track plus an arc of `frac` of the circle from 12 o'clock.
fn draw_ring(cv: &mut Canvas, cx: f32, cy: f32, r: f32, width: f32, frac: f32, color: (u8, u8, u8), a: f32) {
    if let Some(track) = gfx::circle(cx, cy, r) {
        cv.stroke(&track, width, white(0.14 * a), false);
    }
    let f = frac.clamp(0.0, 1.0);
    if f > 0.004 {
        if let Some(arc) = gfx::arc_path(cx, cy, r, -FRAC_PI_2, TAU * f.min(0.9999)) {
            cv.stroke(&arc, width, rgba(color, a), true);
        }
    }
}

/// `reserved`: width kept free at the right edge (privacy dots).
fn draw_peek(cv: &mut Canvas, sc: &Scene, pk: &PeekInfo, a: f32, reserved: f32) {
    let p = sc.pill;
    let pr = p.right() - reserved;
    let cy = p.cy();
    let mut x = p.x + 10.0;
    let cell = Rect::new(x, cy - 15.0, 30.0, 30.0);
    match pk.kind {
        PeekKind::Track => match &sc.media.art {
            Some(img) => cv.draw_image(img, cell, 8.0, a),
            None => {
                cv.fill_rrect(cell, 8.0, white(0.10 * a));
                draw_note(cv, cell.cx(), cell.cy(), 0.55, 0.40 * a);
            }
        },
        PeekKind::Clip => {
            if let Some(px) = &pk.thumb {
                cv.fill_rrect(cell, 8.0, white(0.08 * a));
                draw_thumb(cv, px, cell, 6.0, a);
            } else if let Some(c) = pk.color {
                cv.fill_rrect(cell.inflate(0.8), 9.0, white(0.18 * a));
                cv.fill_rrect(cell, 8.0, rgba(c, a));
            } else {
                draw_clip_icon(cv, cell.cx(), cy, a, sc.accent);
            }
        }
        PeekKind::Timer => {
            draw_ring(cv, cell.cx(), cy, 11.0, 3.0, 1.0, sc.accent, a);
            cv.fill_circle(cell.cx(), cy, 3.2, white(a));
        }
        PeekKind::Power(icon) => draw_power_icon(cv, cell.cx(), cy, icon, pk.level.unwrap_or(1.0), a),
        PeekKind::Notification => {
            cv.fill_rrect(cell, 8.0, white(0.10 * a));
            draw_bell(cv, cell.cx(), cell.cy(), 0.55, 0.85 * a);
        }
        PeekKind::Volume(muted) => {
            cv.fill_rrect(cell, 8.0, white(0.10 * a));
            draw_speaker(cv, cell.cx(), cy, muted, a);
        }
        PeekKind::Brightness => {
            cv.fill_rrect(cell, 8.0, white(0.10 * a));
            draw_sun(cv, cell.cx(), cy, a);
        }
        PeekKind::Lock(caps, on) => {
            cv.fill_rrect(cell, 8.0, white(0.10 * a));
            let glyph = match (caps, on) {
                (true, true) => "A",
                (true, false) => "a",
                _ => "1",
            };
            let (col, ga) = if on { (sc.accent, a) } else { (WHITE, 0.5 * a) };
            cv.text_centered(glyph, cell.cx(), cy + 5.0, 15.0, Weight::Semibold, col, ga);
        }
        PeekKind::Privacy(cam) => {
            cv.fill_rrect(cell, 8.0, white(0.10 * a));
            cv.fill_circle(cell.cx(), cy, 6.0, rgba(if cam { CAM_GREEN } else { MIC_ORANGE }, a));
        }
        PeekKind::Agenda => {
            cv.fill_rrect(cell, 8.0, white(0.10 * a));
            draw_calendar(cv, cell.cx(), cy, rgba(sc.accent, a));
        }
        PeekKind::Weather(sky) => {
            cv.fill_rrect(cell, 8.0, white(0.10 * a));
            draw_weather_icon(cv, cell.cx(), cy, sky, true, 0.9, a);
        }
        PeekKind::Bluetooth(connected) => {
            cv.fill_rrect(cell, 8.0, white(0.10 * a));
            let col = if connected { rgba(sc.accent, a) } else { white(0.5 * a) };
            draw_bt_rune(cv, cell.cx(), cy, col);
        }
        PeekKind::Download(done) => {
            cv.fill_rrect(cell, 8.0, white(0.10 * a));
            if done {
                if let Some(ring) = gfx::circle(cell.cx(), cy, 8.5) {
                    cv.stroke(&ring, 1.8, rgba(sc.accent, a), false);
                }
                draw_check(cv, cell.cx(), cy, 0.9, rgba(sc.accent, a));
            } else {
                draw_download(cv, cell.cx(), cy, rgba(sc.accent, a));
            }
        }
        PeekKind::Wifi(connected) => {
            cv.fill_rrect(cell, 8.0, white(0.10 * a));
            let col = if connected { rgba(sc.accent, a) } else { white(0.5 * a) };
            draw_wifi(cv, cell.cx(), cy, connected, col);
        }
        PeekKind::Task(due) => {
            cv.fill_rrect(cell, 8.0, white(0.10 * a));
            let col = if due { TASK_RED } else { sc.accent };
            if let Some(ring) = gfx::circle(cell.cx(), cy, 8.5) {
                cv.stroke(&ring, 1.8, rgba(col, a), false);
            }
            draw_check(cv, cell.cx(), cy, 0.9, rgba(col, a));
        }
    }
    x += 40.0;
    let right_pad = match pk.kind {
        PeekKind::Track => 38.0,
        PeekKind::Volume(_) | PeekKind::Brightness => 14.0 + VOL_BAR_W + 10.0,
        PeekKind::Agenda => layout::SNOOZE_AREA_W,
        _ => 14.0,
    };
    let bar_level = match pk.kind {
        PeekKind::Volume(muted) => Some(muted),
        PeekKind::Brightness => Some(false),
        _ => None,
    };
    if let (Some(muted), Some(level)) = (bar_level, pk.level) {
        let bar = Rect::new(pr - 14.0 - VOL_BAR_W, cy - 2.0, VOL_BAR_W, 4.0);
        cv.fill_rrect(bar, 2.0, white(0.15 * a));
        let f = if muted { 0.0 } else { level.clamp(0.0, 1.0) };
        if f > 0.0 {
            cv.fill_rrect(Rect::new(bar.x, bar.y, (bar.w * f).max(4.0), bar.h), 2.0, rgba(sc.accent, a));
        }
    }
    let w = (pr - right_pad - x).max(20.0);
    let l1 = cv.fit(&pk.line1, 13.0, Weight::Semibold, w);
    cv.text(&l1, x, cy - 2.0, 13.0, Weight::Semibold, WHITE, a);
    let l2 = cv.fit(&pk.line2, 11.0, Weight::Regular, w);
    cv.text(&l2, x, cy + 12.0, 11.0, Weight::Regular, WHITE, 0.55 * a);
    if pk.kind == PeekKind::Track {
        draw_eq(cv, pr - 14.0, cy, sc.media.info.playing, sc.now, sc.accent, a);
    }
    if pk.kind == PeekKind::Agenda {
        let (five, ten) = layout::agenda_snooze_rects(p);
        draw_snooze_btn(cv, five, "5m", a);
        draw_snooze_btn(cv, ten, "10m", a);
    }
}

/// A small "Snooze 5m / 10m" pill button on the Agenda peek.
fn draw_snooze_btn(cv: &mut Canvas, r: Rect, label: &str, a: f32) {
    cv.fill_rrect(r, r.h / 2.0, white(0.12 * a));
    cv.text_centered(label, r.cx(), r.cy() + 3.5, 10.0, Weight::Semibold, WHITE, 0.8 * a);
}

/// Battery outline with a level bar; a bolt for "plugged in".
fn draw_power_icon(cv: &mut Canvas, cx: f32, cy: f32, icon: PowerIcon, level: f32, a: f32) {
    let pct = (level.clamp(0.0, 1.0) * 100.0).round() as u8;
    let charging = matches!(icon, PowerIcon::Plugged | PowerIcon::Full);
    let col = battery_color(pct, charging);
    let body = Rect::new(cx - 13.0, cy - 7.0, 24.0, 14.0);
    if let Some(path) = gfx::rrect(body, 4.0) {
        cv.stroke(&path, 1.5, white(0.75 * a), false);
    }
    cv.fill_rrect(Rect::new(body.right() + 1.5, cy - 2.5, 2.2, 5.0), 1.0, white(0.6 * a));
    let fill_w = ((body.w - 5.0) * level.clamp(0.0, 1.0)).max(2.0);
    cv.fill_rrect(Rect::new(body.x + 2.5, body.y + 2.5, fill_w, body.h - 5.0), 2.0, rgba(col, a));
    if charging {
        let s = 5.5;
        tri(
            cv,
            &[
                (cx - 1.0 + 0.4 * s, cy - 1.0 * s),
                (cx - 1.0 - 0.6 * s, cy + 0.15 * s),
                (cx - 1.0 - 0.05 * s, cy + 0.15 * s),
                (cx - 1.0 - 0.35 * s, cy + 1.0 * s),
                (cx - 1.0 + 0.65 * s, cy - 0.25 * s),
                (cx - 1.0 + 0.1 * s, cy - 0.25 * s),
            ],
            rgba((0, 0, 0), 0.85 * a),
        );
    }
}

/// A small notification bell: body + clapper, for the notification peek.
const TASK_RED: (u8, u8, u8) = (255, 69, 58);
const TASK_ORANGE: (u8, u8, u8) = (255, 159, 10);
const CAM_GREEN: (u8, u8, u8) = (48, 209, 88);
const MIC_ORANGE: (u8, u8, u8) = (255, 159, 10);
const VOL_BAR_W: f32 = 72.0;

/// Speaker cone with sound waves, or a cross when muted.
fn draw_speaker(cv: &mut Canvas, cx: f32, cy: f32, muted: bool, a: f32) {
    let x = cx - 6.0;
    let cone = [(x, cy - 2.5), (x + 3.0, cy - 2.5), (x + 7.0, cy - 6.0), (x + 7.0, cy + 6.0), (x + 3.0, cy + 2.5), (x, cy + 2.5)];
    if let Some(body) = gfx::poly(&cone) {
        cv.fill(&body, white(0.9 * a));
    }
    if muted {
        for (dx, dy) in [(1.0, 1.0), (1.0, -1.0)] {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(x + 10.0, cy - 3.0 * dy);
            pb.line_to(x + 10.0 + 6.0 * dx, cy + 3.0 * dy);
            if let Some(l) = pb.finish() {
                cv.stroke(&l, 1.6, white(0.9 * a), true);
            }
        }
    } else {
        for r in [4.5, 8.0] {
            if let Some(arc) = gfx::arc_path(x + 6.0, cy, r, -0.8, 1.6) {
                cv.stroke(&arc, 1.5, white(0.9 * a), true);
            }
        }
    }
}

/// Sun: a disc with eight short rays.
fn draw_sun(cv: &mut Canvas, cx: f32, cy: f32, a: f32) {
    cv.fill_circle(cx, cy, 3.6, white(0.9 * a));
    for k in 0..8 {
        let ang = k as f32 * std::f32::consts::FRAC_PI_4;
        let (s, c) = ang.sin_cos();
        let mut pb = tiny_skia::PathBuilder::new();
        pb.move_to(cx + c * 6.0, cy + s * 6.0);
        pb.line_to(cx + c * 8.5, cy + s * 8.5);
        if let Some(l) = pb.finish() {
            cv.stroke(&l, 1.5, white(0.9 * a), true);
        }
    }
}

/// The Bluetooth rune.
fn draw_bt_rune(cv: &mut Canvas, cx: f32, cy: f32, col: Color) {
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(cx - 4.5, cy - 4.0);
    pb.line_to(cx + 4.0, cy + 4.0);
    pb.line_to(cx, cy + 8.0);
    pb.line_to(cx, cy - 8.0);
    pb.line_to(cx + 4.0, cy - 4.0);
    pb.line_to(cx - 4.5, cy + 4.0);
    if let Some(path) = pb.finish() {
        cv.stroke(&path, 1.6, col, true);
    }
}

/// A small calendar page.
fn draw_calendar(cv: &mut Canvas, cx: f32, cy: f32, col: Color) {
    if let Some(p) = gfx::rrect(Rect::new(cx - 8.0, cy - 7.0, 16.0, 15.0), 3.0) {
        cv.stroke(&p, 1.6, col, false);
    }
    cv.fill_rrect(Rect::new(cx - 8.0, cy - 7.0, 16.0, 5.0), 2.0, col);
    for (dx, dy) in [(-4.0, 2.0), (0.0, 2.0), (4.0, 2.0), (-4.0, 5.0)] {
        cv.fill_circle(cx + dx, cy + dy, 1.0, col);
    }
}

fn cloud_shape(cv: &mut Canvas, x: f32, y: f32, k: f32, col: Color) {
    cv.fill_circle(x - 4.5 * k, y + 1.0 * k, 4.5 * k, col);
    cv.fill_circle(x + 1.0 * k, y - 2.0 * k, 5.5 * k, col);
    cv.fill_circle(x + 6.0 * k, y + 1.5 * k, 4.0 * k, col);
    cv.fill_rrect(Rect::new(x - 9.0 * k, y + 1.0 * k, 19.0 * k, 5.0 * k), 2.5 * k, col);
}

fn sun_shape(cv: &mut Canvas, x: f32, y: f32, k: f32, col: Color) {
    cv.fill_circle(x, y, 4.5 * k, col);
    let mut pb = tiny_skia::PathBuilder::new();
    for i in 0..8 {
        let ang = i as f32 * FRAC_PI_4;
        pb.move_to(x + ang.cos() * 7.0 * k, y + ang.sin() * 7.0 * k);
        pb.line_to(x + ang.cos() * 9.5 * k, y + ang.sin() * 9.5 * k);
    }
    if let Some(p) = pb.finish() {
        cv.stroke(&p, 1.5 * k, col, true);
    }
}

/// Weather glyph centred on (cx, cy); `k` = 1.0 fits a 28 px box.
fn draw_weather_icon(cv: &mut Canvas, cx: f32, cy: f32, sky: Sky, day: bool, k: f32, a: f32) {
    const SUN: (u8, u8, u8) = (255, 204, 64);
    const MOON: (u8, u8, u8) = (190, 205, 235);
    const CLOUD: (u8, u8, u8) = (205, 212, 224);
    const RAIN: (u8, u8, u8) = (110, 170, 255);
    let cloud = rgba(CLOUD, a);
    let strokes = |cv: &mut Canvas, segs: &[((f32, f32), (f32, f32))], col: Color, w: f32| {
        let mut pb = tiny_skia::PathBuilder::new();
        for &((x0, y0), (x1, y1)) in segs {
            pb.move_to(cx + x0 * k, cy + y0 * k);
            pb.line_to(cx + x1 * k, cy + y1 * k);
        }
        if let Some(p) = pb.finish() {
            cv.stroke(&p, w * k, col, true);
        }
    };
    match sky {
        Sky::Clear if day => sun_shape(cv, cx, cy, k, rgba(SUN, a)),
        Sky::Clear => cv.fill_circle(cx, cy, 6.0 * k, rgba(MOON, a)),
        Sky::PartlyCloudy => {
            if day {
                sun_shape(cv, cx - 4.0 * k, cy - 4.0 * k, 0.8 * k, rgba(SUN, a));
            } else {
                cv.fill_circle(cx - 4.0 * k, cy - 4.0 * k, 4.5 * k, rgba(MOON, a));
            }
            cloud_shape(cv, cx + 1.0 * k, cy + 3.0 * k, 0.9 * k, cloud);
        }
        Sky::Cloudy => cloud_shape(cv, cx, cy, 1.1 * k, cloud),
        Sky::Fog => {
            cloud_shape(cv, cx, cy - 4.0 * k, 0.9 * k, cloud);
            strokes(cv, &[((-8.0, 5.0), (8.0, 5.0)), ((-5.0, 9.0), (10.0, 9.0))], cloud, 1.6);
        }
        Sky::Drizzle | Sky::Rain => {
            cloud_shape(cv, cx, cy - 4.0 * k, 0.9 * k, cloud);
            let drops: &[((f32, f32), (f32, f32))] = if sky == Sky::Rain {
                &[((-5.0, 5.0), (-7.0, 10.0)), ((0.0, 5.0), (-2.0, 10.0)), ((5.0, 5.0), (3.0, 10.0))]
            } else {
                &[((-3.0, 6.0), (-4.0, 8.5)), ((3.0, 6.0), (2.0, 8.5))]
            };
            strokes(cv, drops, rgba(RAIN, a), 1.6);
        }
        Sky::Snow => {
            cloud_shape(cv, cx, cy - 4.0 * k, 0.9 * k, cloud);
            for dx in [-5.0, 0.0, 5.0] {
                cv.fill_circle(cx + dx * k, cy + 8.0 * k, 1.3 * k, white(0.9 * a));
            }
        }
        Sky::Thunder => {
            cloud_shape(cv, cx, cy - 4.0 * k, 0.9 * k, rgba((150, 158, 175), a));
            strokes(cv, &[((1.0, 3.0), (-3.0, 8.0)), ((-3.0, 8.0), (2.0, 8.0)), ((2.0, 8.0), (-2.0, 13.0))], rgba(SUN, a), 1.7);
        }
    }
}

/// Arrow into a tray.
fn draw_download(cv: &mut Canvas, cx: f32, cy: f32, col: Color) {
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(cx, cy - 7.5);
    pb.line_to(cx, cy + 3.0);
    pb.move_to(cx - 4.5, cy - 1.5);
    pb.line_to(cx, cy + 3.0);
    pb.line_to(cx + 4.5, cy - 1.5);
    pb.move_to(cx - 7.0, cy + 7.5);
    pb.line_to(cx + 7.0, cy + 7.5);
    if let Some(path) = pb.finish() {
        cv.stroke(&path, 1.8, col, true);
    }
}

/// Three signal arcs over a dot; struck through when disconnected.
fn draw_wifi(cv: &mut Canvas, cx: f32, cy: f32, connected: bool, col: Color) {
    let base = cy + 6.0;
    for r in [4.5, 8.0, 11.5] {
        if let Some(p) = gfx::arc_path(cx, base, r, -3.0 * FRAC_PI_4, FRAC_PI_2) {
            cv.stroke(&p, 1.7, col, true);
        }
    }
    if let Some(dot) = gfx::circle(cx, base, 1.5) {
        cv.fill(&dot, col);
    }
    if !connected {
        let mut pb = tiny_skia::PathBuilder::new();
        pb.move_to(cx - 8.0, cy - 7.0);
        pb.line_to(cx + 8.0, cy + 9.0);
        if let Some(path) = pb.finish() {
            cv.stroke(&path, 1.7, col, true);
        }
    }
}

fn draw_bell(cv: &mut Canvas, cx: f32, cy: f32, scale: f32, a: f32) {
    let col = white(a);
    if let Some(p) = gfx::arc_path(cx, cy - 1.5 * scale, 7.0 * scale, std::f32::consts::PI, std::f32::consts::PI) {
        cv.stroke(&p, 1.8 * scale, col, false);
    }
    cv.fill_rrect(Rect::new(cx - 7.5 * scale, cy - 1.5 * scale, 15.0 * scale, 2.0 * scale), 1.0 * scale, col);
    cv.fill_circle(cx, cy + 3.3 * scale, 1.8 * scale, col);
}

/// The whole overlay in "game bar" mode: a tiny, always-click-through strip with no hover or
/// expand state at all, just three mini readouts. Never animated (there is nothing to spring
/// towards - it is either on screen like this, or not on screen).
/// One game-bar readout: optional load ring, dim label, bright value.
struct GbCell {
    ring: Option<f32>,
    label: &'static str,
    value: String,
    color: (u8, u8, u8),
}

const GB_LABEL: f32 = 8.5;
const GB_VALUE: f32 = 10.5;
const GB_GAP: f32 = 10.0;

/// Green / amber / red for a frame rate, like the load colours.
fn fps_color(fps: f32) -> (u8, u8, u8) {
    if fps < 30.0 {
        (255, 69, 58)
    } else if fps < 55.0 {
        (255, 159, 10)
    } else {
        (48, 209, 88)
    }
}

fn ping_color(ms: u32) -> (u8, u8, u8) {
    if ms >= 120 {
        (255, 69, 58)
    } else if ms >= 60 {
        (255, 159, 10)
    } else {
        (48, 209, 88)
    }
}

/// Short rate for the bar: "830K", "12.4M".
fn fmt_rate_short(bps: f64) -> String {
    let k = bps.max(0.0) / 1024.0;
    if k < 1000.0 {
        format!("{k:.0}K")
    } else {
        format!("{:.1}M", k / 1024.0)
    }
}

fn game_bar_cells(sc: &Scene) -> Vec<GbCell> {
    let items = sc.cfg.game_items;
    let st = sc.stats;
    let dim = (200, 200, 205);
    let mut v = Vec::new();
    let on = |b: u16| items & b != 0;
    if items & gb::FRAMES != 0 {
        match (sc.fps_state, sc.frames) {
            (FpsState::Denied, _) => v.push(GbCell { ring: None, label: "FPS", value: "admin".into(), color: dim }),
            (FpsState::Failed, _) => v.push(GbCell { ring: None, label: "FPS", value: "n/a".into(), color: dim }),
            (_, Some(f)) => {
                if on(gb::FPS) {
                    v.push(GbCell {
                        ring: None,
                        label: "FPS",
                        value: format!("{:.0}", f.fps),
                        color: fps_color(f.fps),
                    });
                }
                if on(gb::LOW1) {
                    v.push(GbCell {
                        ring: None,
                        label: "1%",
                        value: format!("{:.0}", f.low1),
                        color: fps_color(f.low1),
                    });
                }
                if on(gb::LOW01) {
                    v.push(GbCell {
                        ring: None,
                        label: "0.1%",
                        value: format!("{:.0}", f.low01),
                        color: fps_color(f.low01),
                    });
                }
                if on(gb::FRAMETIME) {
                    v.push(GbCell { ring: None, label: "ms", value: format!("{:.1}", f.frametime_ms), color: WHITE });
                }
            }
            (_, None) => v.push(GbCell { ring: None, label: "FPS", value: "\u{2013}".into(), color: dim }),
        }
    }
    let gpu = st.gpu_pct.unwrap_or(0.0);
    for (bit, label, pct, base) in [
        (gb::CPU, "C", st.cpu, (90, 200, 250)),
        (gb::GPU, "G", gpu, (255, 159, 10)),
        (gb::RAM, "R", st.ram_pct, (191, 90, 242)),
    ] {
        if on(bit) {
            let value =
                if bit == gb::GPU && st.gpu_pct.is_none() { "n/a".into() } else { format!("{}", pct.round() as i32) };
            v.push(GbCell { ring: Some(pct / 100.0), label, value, color: load_color(base, pct) });
        }
    }
    if on(gb::PING) {
        match sc.ping_ms {
            Some(ms) => v.push(GbCell { ring: None, label: "ms", value: ms.to_string(), color: ping_color(ms) }),
            None => v.push(GbCell { ring: None, label: "ms", value: "\u{2013}".into(), color: dim }),
        }
    }
    if on(gb::NET) {
        let value = if st.net_ok {
            format!("\u{2193}{} \u{2191}{}", fmt_rate_short(st.net_down_bps), fmt_rate_short(st.net_up_bps))
        } else {
            "\u{2193}\u{2191} off".into()
        };
        v.push(GbCell { ring: None, label: "", value, color: WHITE });
    }
    v
}

fn draw_game_bar(cv: &mut Canvas, sc: &Scene) {
    let cells = game_bar_cells(sc);
    // Measure: [ring 15 px] label value, cells separated by GB_GAP.
    let widths: Vec<(f32, f32)> = cells
        .iter()
        .map(|c| {
            let lw = if c.label.is_empty() { 0.0 } else { cv.text_width(c.label, GB_LABEL, Weight::Semibold) + 2.5 };
            let ring = if c.ring.is_some() { 15.0 } else { 0.0 };
            (ring + lw, cv.text_width(&c.value, GB_VALUE, Weight::Semibold))
        })
        .collect();
    let content: f32 = widths.iter().map(|w| w.0 + w.1).sum::<f32>() + GB_GAP * cells.len().saturating_sub(1) as f32;
    let r = game_bar_rect_w(content + 24.0);
    if let Some(path) = gfx::rrect(r, r.h * 0.5) {
        cv.fill(&path, rgba((0, 0, 0), 0.82));
        cv.stroke(&path, 1.0, white(0.10), false);
        cv.set_clip(path);
    }
    let base = r.cy() + 4.0;
    let mut x = r.cx() - content * 0.5;
    for (c, (pre, vw)) in cells.iter().zip(widths) {
        let mut lx = x;
        if let Some(frac) = c.ring {
            draw_ring(cv, x + 6.5, r.cy(), 6.5, 2.2, frac, c.color, 1.0);
            lx += 15.0;
        }
        if !c.label.is_empty() {
            cv.text(c.label, lx, base - 0.5, GB_LABEL, Weight::Semibold, WHITE, 0.5);
        }
        let vc = if c.ring.is_some() { WHITE } else { c.color };
        cv.text(&c.value, x + pre, base, GB_VALUE, Weight::Semibold, vc, 0.9);
        x += pre + vw + GB_GAP;
    }
    cv.unclip_rect();
}

/// Four bouncing bars while playing, four resting bars while paused. `right` is the bars' right edge.
fn draw_eq(cv: &mut Canvas, right: f32, cy: f32, playing: bool, t: f32, color: (u8, u8, u8), a: f32) {
    const N: usize = 4;
    const REST: [f32; N] = [0.25, 0.50, 0.35, 0.20];
    let (bw, gap, max_h) = (2.6f32, 2.2f32, 14.0f32);
    let x0 = right - (N as f32 * bw + (N as f32 - 1.0) * gap);
    for i in 0..N {
        let f = if playing {
            0.5 + 0.5 * (t * (5.0 + 1.7 * i as f32) + i as f32 * 1.9).sin()
        } else {
            REST[i]
        };
        let h = (0.22 + 0.78 * f) * max_h;
        let alpha = if playing { a } else { a * 0.55 };
        cv.fill_rrect(Rect::new(x0 + i as f32 * (bw + gap), cy + max_h * 0.5 - h, bw, h), 1.3, rgba(color, alpha));
    }
}

// ----------------------------------------------------------------- expanded
fn draw_expanded(cv: &mut Canvas, sc: &Scene, a: f32) -> bool {
    if let Some(s) = &sc.setup {
        draw_setup(cv, sc, s, a);
        return false;
    }
    let g = sc.geo;
    let last = (TAB_COUNT - 1) as f32;

    // Sliding tab highlight + labels.
    let step = g.tabs[1].x - g.tabs[0].x;
    let hx = g.tabs[0].x + sc.tab_pos.clamp(0.0, last) * step;
    cv.fill_rrect(Rect::new(hx, g.tabs[0].y, g.tabs[0].w, g.tabs[0].h), 12.0, white(0.13 * a));
    for (i, tab) in Tab::ALL.iter().enumerate() {
        let r = g.tabs[i];
        let act = 1.0 - (sc.tab_pos - i as f32).abs().min(1.0);
        let hov = if matches!(sc.hover, Hit::Tab(j) if j == i) { 1.0 } else { 0.0 };
        let alpha = (0.45 + 0.55 * act + 0.25 * hov * (1.0 - act)).min(1.0) * a;
        draw_tab_icon(cv, *tab, r.cx(), r.cy(), alpha);
    }

    draw_pin(cv, g.pin, sc.pinned, sc.hover == Hit::Pin, sc.accent, a);

    // Left slot of the header: "Clear" on the clipboard tab, the mode name on the Timer tab
    // (click to cycle Countdown / Stopwatch / Reminders), "Saved" after a settings change.
    let clip_vis = 1.0 - (sc.tab_pos - Tab::Clipboard.index() as f32).abs().min(1.0);
    if clip_vis > 0.01 && !sc.clip.is_empty() {
        let al = if sc.hover == Hit::Clear { 0.9 } else { 0.5 };
        cv.text("Clear", g.clear.x + 2.0, g.clear.y + 16.0, 11.5, Weight::Semibold, WHITE, al * clip_vis * a);
    }
    let timer_vis = 1.0 - (sc.tab_pos - Tab::Timer.index() as f32).abs().min(1.0);
    if timer_vis > 0.01 {
        let label = match sc.timer.mode {
            TimerMode::Countdown => "Timer",
            TimerMode::Stopwatch => "Stopwatch",
            TimerMode::Reminders => "Reminders",
        };
        let al = if sc.hover == Hit::Clear { 0.9 } else { 0.55 };
        let label = cv.fit(label, 10.5, Weight::Semibold, g.clear.w);
        cv.text(&label, g.clear.x + 2.0, g.clear.y + 16.0, 10.5, Weight::Semibold, sc.accent, al * timer_vis * a);
    }
    // Shelf: "Clear" empties the shelf.
    let tasks_vis = 1.0 - (sc.tab_pos - Tab::Tasks.index() as f32).abs().min(1.0);
    if tasks_vis > 0.01 && sc.tasks.done_count() > 0 {
        let al = if sc.hover == Hit::Clear { 0.9 } else { 0.5 };
        cv.text("Clear", g.clear.x + 2.0, g.clear.y + 16.0, 11.5, Weight::Semibold, WHITE, al * tasks_vis * a);
    }
    let shelf_vis = 1.0 - (sc.tab_pos - Tab::Shelf.index() as f32).abs().min(1.0);
    if shelf_vis > 0.01 && !sc.shelf.is_empty() {
        let al = if sc.hover == Hit::Clear { 0.9 } else { 0.5 };
        cv.text("Clear", g.clear.x + 2.0, g.clear.y + 16.0, 11.5, Weight::Semibold, WHITE, al * shelf_vis * a);
    }
    // Agenda: "Month" opens the planner in the header's left slot; "List" / "Month" goes back.
    let agenda_vis = 1.0 - (sc.tab_pos - Tab::Agenda.index() as f32).abs().min(1.0);
    if agenda_vis > 0.01 && sc.agenda_state != AgendaState::NoSource {
        let hov = sc.hover == Hit::AgendaMonth;
        cv.fill_rrect(g.clear, 12.0, white((if hov { 0.20 } else { 0.10 }) * agenda_vis * a));
        let label = match sc.agenda_view {
            AgendaView::List => "Month",
            AgendaView::Month => "\u{2039} List",
            AgendaView::Day => "\u{2039} Month",
        };
        cv.text_centered(label, g.clear.cx(), g.clear.y + 16.0, 11.0, Weight::Semibold, WHITE, 0.85 * agenda_vis * a);
    }
    // Settings: "Back" inside a category (it flashes in the accent colour after a change, which
    // replaces the old "Saved" note), the "Saved" note on the home page.
    let set_vis = 1.0 - (sc.tab_pos - Tab::Settings.index() as f32).abs().min(1.0);
    if set_vis > 0.01 {
        if sc.scat.is_some() {
            let hov = sc.hover == Hit::Back;
            cv.fill_rrect(g.clear, 12.0, white((if hov { 0.20 } else { 0.10 }) * set_vis * a));
            if sc.saved > 0.01 {
                cv.fill_rrect(g.clear, 12.0, rgba(sc.accent, 0.30 * sc.saved * set_vis * a));
            }
            cv.text_centered("\u{2039} Back", g.clear.cx(), g.clear.y + 16.0, 11.5, Weight::Semibold, WHITE, 0.9 * set_vis * a);
        } else if sc.saved > 0.01 {
            cv.text("Saved", g.clear.x + 2.0, g.clear.y + 16.0, 11.5, Weight::Semibold, sc.accent, sc.saved * set_vis * a);
        }
    }

    // Pages: neighbours slide and cross-fade while the highlight moves.
    let mut marquee = false;
    for i in 0..TAB_COUNT {
        let d = i as f32 - sc.tab_pos;
        if d.abs() >= 1.0 {
            continue;
        }
        let pa = a * (1.0 - d.abs());
        let ox = d * 40.0;
        match Tab::from_index(i) {
            Tab::Home => page_home(cv, sc, ox, pa),
            Tab::Media => marquee = page_media(cv, sc, ox, pa),
            Tab::Clipboard => page_clip(cv, sc, ox, pa),
            Tab::System => page_system(cv, sc, ox, pa),
            Tab::Timer => page_timer(cv, sc, ox, pa),
            Tab::Tasks => page_tasks(cv, sc, ox, pa),
            Tab::Agenda => page_agenda(cv, sc, ox, pa),
            Tab::Shelf => page_shelf(cv, sc, ox, pa),
            Tab::Settings => page_settings(cv, sc, ox, pa),
        }
    }
    marquee
}

// ------------------------------------------------------------------- agenda
fn page_agenda(cv: &mut Canvas, sc: &Scene, ox: f32, a: f32) {
    let c = sc.geo.content;
    match sc.agenda_view {
        AgendaView::Month => {
            page_month(cv, sc, ox, a);
            return;
        }
        AgendaView::Day => {
            page_day(cv, sc, ox, a);
            return;
        }
        AgendaView::List => {}
    }
    let card = Rect::new(c.right() - 142.0 + ox, c.y, 142.0, c.h);
    let x0 = c.x + ox;
    let list_w = card.x - x0 - 12.0;
    let msg = |cv: &mut Canvas, l1: &str, l2: &str| {
        let cx = x0 + list_w * 0.5;
        cv.text_centered(l1, cx, c.y + 46.0, 13.0, Weight::Semibold, WHITE, 0.7 * a);
        let shown = cv.fit(l2, 11.0, Weight::Regular, list_w);
        cv.text_centered(&shown, cx, c.y + 64.0, 11.0, Weight::Regular, WHITE, 0.4 * a);
    };
    match sc.agenda_state {
        AgendaState::NoSource => {
            let cx = x0 + list_w * 0.5;
            let hint = if sc.agenda_creds { "One click, right here" } else { "Google needs a one-time OAuth client" };
            cv.text_centered("No calendar yet", cx, c.y + 32.0, 13.0, Weight::Semibold, WHITE, 0.75 * a);
            let shown = cv.fit(hint, 10.5, Weight::Regular, list_w);
            cv.text_centered(&shown, cx, c.y + 50.0, 10.5, Weight::Regular, WHITE, 0.42 * a);
            if sc.agenda_can_connect {
                let label = if sc.agenda_creds { "Connect Google" } else { "Set up Google" };
                let r = agenda_connect_rect(c);
                draw_connect(cv, sc, Rect::new(r.x + ox, r.y, r.w, r.h), label, a);
            }
        }
        AgendaState::Loading => msg(cv, "Loading\u{2026}", ""),
        AgendaState::Failed if sc.agenda_can_connect => {
            let cx = x0 + list_w * 0.5;
            cv.text_centered("Couldn't read the calendar", cx, c.y + 32.0, 13.0, Weight::Semibold, WHITE, 0.75 * a);
            cv.text_centered("The Google sign-in may have expired", cx, c.y + 50.0, 10.5, Weight::Regular, WHITE, 0.42 * a);
            let r = agenda_connect_rect(c);
            draw_connect(cv, sc, Rect::new(r.x + ox, r.y, r.w, r.h), "Reconnect Google", a);
        }
        AgendaState::Failed => msg(cv, "Couldn't read the calendar", "Check the address in agenda_source (config.ini)"),
        AgendaState::Ready if sc.agenda_rows.is_empty() => {
            msg(cv, "Nothing coming up", &format!("The next {} days are clear", sc.cfg.agenda_days))
        }
        AgendaState::Ready => {
            let (day_w, time_w) = (62.0, 44.0);
            let tx = x0 + day_w + time_w + 8.0;
            for (i, row) in sc.agenda_rows.iter().enumerate() {
                let base = c.y + 17.0 + i as f32 * 22.0;
                if i > 0 && !row.day.is_empty() {
                    cv.fill_rrect(Rect::new(x0, base - 18.0, list_w, 1.0), 0.5, white(0.06 * a));
                }
                let day = cv.fit(&row.day, 11.0, Weight::Semibold, day_w - 6.0);
                cv.text(&day, x0, base, 11.0, Weight::Semibold, WHITE, 0.8 * a);
                let (time_col, time_al) = if row.running { (sc.accent, 0.95) } else { (WHITE, 0.5) };
                let time = cv.fit(&row.time, 11.0, Weight::Regular, time_w);
                cv.text(&time, x0 + day_w, base, 11.0, Weight::Regular, time_col, time_al * a);
                let title = cv.fit(&row.title, 12.5, Weight::Regular, (x0 + list_w - tx).max(20.0));
                cv.text(&title, tx, base, 12.5, Weight::Regular, WHITE, 0.9 * a);
            }
        }
    }

    cv.fill_rrect(card, 14.0, white(0.07 * a));
    match sc.weather {
        Some(w) => {
            let (text, sky) = weather::describe(w.code);
            draw_weather_icon(cv, card.x + 30.0, card.y + 30.0, sky, w.day, 1.3, a);
            cv.text(&weather::temp_text(w.temp), card.x + 62.0, card.y + 41.0, 30.0, Weight::Semibold, WHITE, 0.95 * a);
            let shown = cv.fit(text, 12.0, Weight::Semibold, card.w - 24.0);
            cv.text(&shown, card.x + 14.0, card.y + 68.0, 12.0, Weight::Semibold, WHITE, 0.8 * a);
            let range = match (w.hi, w.lo) {
                (Some(hi), Some(lo)) => format!("H {}  L {}", weather::temp_text(hi), weather::temp_text(lo)),
                _ => String::new(),
            };
            cv.text(&range, card.x + 14.0, card.y + 85.0, 11.0, Weight::Regular, WHITE, 0.55 * a);
            cv.text(&weather::wind_text(w.wind, w.units), card.x + 14.0, card.y + 101.0, 11.0, Weight::Regular, WHITE, 0.4 * a);
        }
        None => {
            let (l1, l2) = if sc.weather_configured {
                ("Weather", "Loading\u{2026}")
            } else {
                ("Weather", "Set weather_lat and weather_lon")
            };
            cv.text_centered(l1, card.cx(), card.cy() - 2.0, 12.0, Weight::Semibold, WHITE, 0.6 * a);
            let shown = cv.fit(l2, 10.0, Weight::Regular, card.w - 16.0);
            cv.text_centered(&shown, card.cx(), card.cy() + 15.0, 10.0, Weight::Regular, WHITE, 0.35 * a);
        }
    }
}

fn draw_connect(cv: &mut Canvas, sc: &Scene, r: Rect, label: &str, a: f32) {
    let hov = sc.hover == Hit::AgendaConnect;
    cv.fill_rrect(r, 13.0, rgba(sc.accent, (if hov { 0.32 } else { 0.18 }) * a));
    cv.text_centered(label, r.cx(), r.cy() + 4.0, 11.5, Weight::Semibold, sc.accent, 0.95 * a);
}

/// The month planner: the grid on the left, the selected day's events on the right.
/// Clicking a day fills the panel; clicking the panel opens that day's full list.
fn page_month(cv: &mut Canvas, sc: &Scene, ox: f32, a: f32) {
    let c = sc.geo.content;
    let g = agenda_geo(c, agenda::weeks(sc.agenda_cells));
    let x0 = c.x + ox;
    cv.text(sc.agenda_month_title, x0 + 2.0, c.y + 12.0, 12.5, Weight::Semibold, WHITE, 0.92 * a);
    for (r, label, hov) in [
        (g.prev, "\u{2039}", sc.hover == Hit::AgendaPrev),
        (g.next, "\u{203a}", sc.hover == Hit::AgendaNext),
    ] {
        let r = Rect::new(r.x + ox, r.y, r.w, r.h);
        cv.fill_rrect(r, 8.0, white((if hov { 0.18 } else { 0.07 }) * a));
        cv.text_centered(label, r.cx(), r.cy() + 4.0, 12.0, Weight::Semibold, WHITE, 0.75 * a);
    }
    for (i, day) in agenda::weekday_letters(sc.cfg.week_start).iter().enumerate() {
        let cell = g.cells[i];
        cv.text_centered(day, cell.cx() + ox, c.y + 24.0, 8.0, Weight::Semibold, WHITE, 0.32 * a);
    }
    for (i, cell) in g.cells.iter().enumerate() {
        let Some(d) = sc.agenda_cells.get(i) else { continue };
        if d.day == 0 {
            continue;
        }
        let r = Rect::new(cell.x + ox, cell.y, cell.w, cell.h);
        let hov = matches!(sc.hover, Hit::AgendaDay(j) if j == i);
        let picked = d.day as i64 == sc.agenda_sel;
        if hov || picked || d.today {
            let fill = if hov { 0.26 } else if d.today { 0.18 } else { 0.10 };
            cv.fill_rrect(r.inflate(-1.5), 6.0, rgba(sc.accent, fill * a));
        }
        let n = d.day.to_string();
        let (col, alpha) = if d.today || picked {
            (sc.accent, 0.95)
        } else if d.events > 0 {
            (WHITE, 0.95)
        } else {
            (WHITE, 0.62)
        };
        cv.text_centered(&n, r.cx(), r.cy() + 3.5, 10.0, Weight::Semibold, col, alpha * a);
        if d.events > 0 {
            cv.fill_circle(r.right() - 5.0, r.cy(), 1.5, rgba(sc.accent, 0.9 * a));
        }
    }

    // The selected day, as a small card: date, the first events and how many more there are.
    let p = Rect::new(g.panel.x + ox, g.panel.y, g.panel.w, g.panel.h);
    let hov = sc.hover == Hit::AgendaOpenDay;
    cv.fill_rrect(p, 12.0, white((if hov { 0.10 } else { 0.06 }) * a));
    let title = cv.fit(sc.agenda_day_title, 9.5, Weight::Semibold, p.w - 20.0);
    cv.text(&title, p.x + 10.0, p.y + 16.0, 9.5, Weight::Semibold, sc.accent, 0.9 * a);
    if sc.agenda_day_rows.is_empty() {
        cv.text("No events", p.x + 10.0, p.y + 36.0, 9.5, Weight::Regular, WHITE, 0.35 * a);
    }
    for (i, row) in sc.agenda_day_rows.iter().take(3).enumerate() {
        let base = p.y + 36.0 + i as f32 * 17.0;
        let time = cv.fit(&row.time, 8.5, Weight::Regular, 32.0);
        let (col, al) = if row.running { (sc.accent, 0.95) } else { (WHITE, 0.45) };
        cv.text(&time, p.x + 10.0, base, 8.5, Weight::Regular, col, al * a);
        let title = cv.fit(&row.title, 9.5, Weight::Regular, p.w - 52.0);
        cv.text(&title, p.x + 44.0, base, 9.5, Weight::Regular, WHITE, 0.9 * a);
    }
    let extra = sc.agenda_day_rows.len().saturating_sub(3) + sc.agenda_day_more;
    if extra > 0 {
        cv.text(&format!("+{extra} more"), p.x + 10.0, p.y + 76.0, 8.0, Weight::Regular, WHITE, 0.4 * a);
    }
    cv.text("Open day \u{203a}", p.x + 10.0, p.bottom() - 8.0, 8.0, Weight::Regular, WHITE, 0.3 * a);
}

/// One day of the planner: its date, the first events and how many more there are.
fn page_day(cv: &mut Canvas, sc: &Scene, ox: f32, a: f32) {
    let c = sc.geo.content;
    let x0 = c.x + ox;
    cv.text(sc.agenda_day_title, x0 + 2.0, c.y + 12.0, 12.5, Weight::Semibold, WHITE, 0.9 * a);
    if sc.agenda_day_more > 0 {
        let s = format!("+{} more", sc.agenda_day_more);
        let w = cv.text_width(&s, 10.0, Weight::Regular);
        cv.text(&s, c.right() - w + ox, c.y + 12.0, 10.0, Weight::Regular, WHITE, 0.45 * a);
    }
    if sc.agenda_day_rows.is_empty() {
        cv.text_centered("Nothing on this day", c.cx() + ox, c.y + 58.0, 12.0, Weight::Semibold, WHITE, 0.55 * a);
        return;
    }
    for (i, row) in sc.agenda_day_rows.iter().enumerate().take(4) {
        let base = c.y + 32.0 + i as f32 * 19.0;
        let time = cv.fit(&row.time, 10.5, Weight::Regular, 46.0);
        let (col, al) = if row.running { (sc.accent, 0.95) } else { (WHITE, 0.5) };
        cv.text(&time, x0 + 2.0, base, 10.5, Weight::Regular, col, al * a);
        let title = cv.fit(&row.title, 12.0, Weight::Regular, c.w - 58.0);
        cv.text(&title, x0 + 54.0, base, 12.0, Weight::Regular, WHITE, 0.9 * a);
    }
}

// --------------------------------------------------------------------- home
/// The Home tab: five cards in the layout of the design mock-up. Media runs the full height on the
/// left; Weather and Timer form the middle column, Agenda and Shelf the right. Tapping a card opens
/// its tab (`Hit::HomeCard`, wired in `layout::hit_test`).
fn page_home(cv: &mut Canvas, sc: &Scene, ox: f32, a: f32) {
    let h = layout::home_geo(sc.geo.content);
    let off = |r: Rect| Rect::new(r.x + ox, r.y, r.w, r.h);
    home_media_card(cv, sc, off(h.media), a);
    home_weather_card(cv, sc, off(h.weather), a);
    home_agenda_card(cv, sc, off(h.agenda), a);
    home_timer_card(cv, sc, off(h.timer), a);
    home_shelf_card(cv, sc, off(h.shelf), a);
}

fn home_card_bg(cv: &mut Canvas, r: Rect, hov: bool, a: f32) {
    cv.fill_rrect(r, 16.0, white((if hov { 0.11 } else { 0.06 }) * a));
}

fn home_card_label(cv: &mut Canvas, r: Rect, text: &str, a: f32) {
    cv.text(text, r.x + 12.0, r.y + 16.0, 10.0, Weight::Semibold, WHITE, 0.45 * a);
}

fn home_media_card(cv: &mut Canvas, sc: &Scene, r: Rect, a: f32) {
    home_card_bg(cv, r, sc.hover == Hit::HomeCard(Tab::Media), a);
    let m = &sc.media.info;
    cv.clip_rect(r);
    let t = layout::home_media_transport(r);
    if !m.has_session {
        draw_note(cv, r.cx(), r.cy() - 8.0, 0.9, 0.26 * a);
        cv.text_centered("Nothing playing", r.cx(), r.cy() + 20.0, 11.0, Weight::Semibold, WHITE, 0.7 * a);
    } else {
        let art = layout::home_media_art(r);
        match &sc.media.art {
            Some(img) => cv.draw_image(img, art, 8.0, a),
            None => {
                cv.fill_rrect(art, 8.0, white(0.08 * a));
                draw_note(cv, art.cx(), art.cy(), 0.6, 0.3 * a);
            }
        }
        let tx = art.right() + 8.0;
        let tw = (r.right() - 12.0 - tx).max(10.0);
        let title = if m.title.is_empty() { "Empty" } else { m.title.as_str() };
        let title = cv.fit(title, 11.5, Weight::Semibold, tw);
        cv.text(&title, tx, art.y + 11.0, 11.5, Weight::Semibold, WHITE, a);
        if !m.artist.is_empty() {
            let artist = cv.fit(&m.artist, 10.0, Weight::Regular, tw);
            cv.text(&artist, tx, art.y + 23.0, 10.0, Weight::Regular, WHITE, 0.55 * a);
        }
        cv.fill_rrect(t.bar, 1.5, white(0.14 * a));
        if m.dur_ms > 0 {
            let f = (sc.media_pos_ms as f32 / m.dur_ms as f32).clamp(0.0, 1.0);
            if f > 0.002 {
                cv.fill_rrect(Rect::new(t.bar.x, t.bar.y, (t.bar.w * f).max(t.bar.h), t.bar.h), 1.5, rgba(sc.accent, a));
            }
        }
    }

    // Transport row, same behaviour as the Media tab's buttons.
    let (pr, pl, nx) = (t.prev, t.play, t.next);
    if sc.hover == Hit::HomeMediaPrev && m.can_prev {
        cv.fill_circle(pr.cx(), pr.cy(), pr.w * 0.5 + 2.0, white(0.10 * a));
    }
    draw_prev(cv, pr.cx(), pr.cy(), 9.0, white((if m.can_prev { 0.95 } else { 0.28 }) * a));
    if sc.hover == Hit::HomeMediaNext && m.can_next {
        cv.fill_circle(nx.cx(), nx.cy(), nx.w * 0.5 + 2.0, white(0.10 * a));
    }
    draw_next(cv, nx.cx(), nx.cy(), 9.0, white((if m.can_next { 0.95 } else { 0.28 }) * a));
    let radius = pl.w * 0.5 + if sc.hover == Hit::HomeMediaPlay { 1.5 } else { 0.0 };
    let pa = if m.can_toggle { a } else { a * 0.5 };
    cv.fill_circle(pl.cx(), pl.cy(), radius, white(pa));
    draw_play_pause(cv, pl.cx(), pl.cy(), 9.0, m.playing, rgba((0, 0, 0), pa));
    cv.unclip_rect();
}

/// Current conditions. Its card opens the Agenda tab, where the weather strip lives.
fn home_weather_card(cv: &mut Canvas, sc: &Scene, r: Rect, a: f32) {
    home_card_bg(cv, r, sc.hover == Hit::HomeWeather, a);
    home_card_label(cv, r, "Weather", a);
    match sc.weather {
        Some(w) => {
            let (text, sky) = weather::describe(w.code);
            draw_weather_icon(cv, r.right() - 18.0, r.y + 16.0, sky, w.day, 0.8, a);
            let temp = weather::temp_text(w.temp);
            cv.text(&temp, r.x + 12.0, r.bottom() - 12.0, 22.0, Weight::Semibold, WHITE, 0.95 * a);
            let temp_w = cv.text_width(&temp, 22.0, Weight::Semibold);
            let tx = r.x + 12.0 + temp_w + 8.0;
            let shown = cv.fit(text, 10.5, Weight::Semibold, (r.right() - 12.0 - tx).max(10.0));
            cv.text(&shown, tx, r.bottom() - 15.0, 10.5, Weight::Semibold, WHITE, 0.7 * a);
        }
        None => {
            let msg = if sc.weather_configured { "Loading\u{2026}" } else { "Set weather_lat and weather_lon" };
            let shown = cv.fit(msg, 10.0, Weight::Regular, r.w - 24.0);
            cv.text(&shown, r.x + 12.0, r.bottom() - 14.0, 10.0, Weight::Regular, WHITE, 0.4 * a);
        }
    }
}

/// The next two events, reusing the rows the Agenda tab computes (`agenda_rows_now`).
fn home_agenda_card(cv: &mut Canvas, sc: &Scene, r: Rect, a: f32) {
    home_card_bg(cv, r, sc.hover == Hit::HomeCard(Tab::Agenda), a);
    home_card_label(cv, r, "Agenda", a);
    cv.clip_rect(r);
    if sc.agenda_day_rows.is_empty() {
        cv.text(
            "Nothing coming up",
            r.x + 12.0,
            r.y + 34.0,
            11.0,
            Weight::Regular,
            WHITE,
            0.45 * a,
        );
    } else {
        for (i, row) in sc.agenda_day_rows.iter().take(2).enumerate() {
            let base = r.y + 32.0 + i as f32 * 15.0;
            let (col, al) = if row.running { (sc.accent, 0.95) } else { (WHITE, 0.55) };
            let time = cv.fit(&row.time, 10.0, Weight::Regular, 44.0);
            cv.text(&time, r.x + 12.0, base, 10.0, Weight::Regular, col, al * a);
            let title = cv.fit(&row.title, 11.0, Weight::Regular, (r.right() - 60.0 - r.x).max(10.0));
            cv.text(&title, r.x + 60.0, base, 11.0, Weight::Regular, WHITE, 0.9 * a);
        }
    }
    cv.unclip_rect();
}

fn home_timer_card(cv: &mut Canvas, sc: &Scene, r: Rect, a: f32) {
    home_card_bg(cv, r, sc.hover == Hit::HomeCard(Tab::Timer), a);
    home_card_label(cv, r, "Timer", a);
    let t = &sc.timer;
    match t.mode {
        TimerMode::Reminders => {
            let label = if t.reminders.is_empty() { "No reminders".to_string() } else { format!("{} reminders", t.reminders.len()) };
            cv.text(&label, r.x + 12.0, r.bottom() - 12.0, 12.0, Weight::Semibold, WHITE, 0.8 * a);
        }
        TimerMode::Stopwatch => {
            let state = if t.running { "Running" } else { "Paused" };
            home_timer_text(cv, r, &fmt_clock(t.secs), state, WHITE, a);
        }
        TimerMode::Countdown => {
            let color = if t.finished { (255, 159, 10) } else { sc.accent };
            let state = if t.finished {
                "Time is up"
            } else if t.running {
                "Running"
            } else {
                "Paused"
            };
            home_timer_text(cv, r, &fmt_clock(t.secs), state, color, a);
        }
    }
}

/// The clock on the left of a timer card, its state right-aligned on the same baseline.
fn home_timer_text(cv: &mut Canvas, r: Rect, clock: &str, state: &str, color: (u8, u8, u8), a: f32) {
    let base = r.bottom() - 12.0;
    cv.text(clock, r.x + 12.0, base, 19.0, Weight::Semibold, color, a);
    let sw = cv.text_width(state, 10.0, Weight::Regular);
    cv.text(state, r.right() - 12.0 - sw, base - 2.0, 10.0, Weight::Regular, WHITE, 0.5 * a);
}

fn home_shelf_card(cv: &mut Canvas, sc: &Scene, r: Rect, a: f32) {
    home_card_bg(cv, r, sc.hover == Hit::HomeCard(Tab::Shelf), a);
    home_card_label(cv, r, "Shelf", a);
    let base = r.bottom() - 12.0;
    if sc.shelf.is_empty() {
        cv.text("Empty", r.x + 12.0, base, 13.0, Weight::Regular, WHITE, 0.45 * a);
    } else {
        let label = if sc.shelf.len() == 1 { "1 item".to_string() } else { format!("{} items", sc.shelf.len()) };
        cv.text(&label, r.x + 12.0, base, 13.0, Weight::Semibold, WHITE, 0.85 * a);
    }
}

// -------------------------------------------------------------------- media
fn page_media(cv: &mut Canvas, sc: &Scene, ox: f32, a: f32) -> bool {
    let g = sc.geo;
    let m = &sc.media.info;

    if !m.has_session {
        let cx = g.content.cx() + ox;
        let cy = g.content.y + 38.0;
        draw_note(cv, cx, cy, 1.0, 0.28 * a);
        cv.text_centered("Nothing playing", cx, cy + 40.0, 14.0, Weight::Semibold, WHITE, 0.85 * a);
        cv.text_centered("Play something in any app", cx, cy + 58.0, 11.5, Weight::Regular, WHITE, 0.45 * a);
        return false;
    }

    // Cover art.
    let art = Rect::new(g.art.x + ox, g.art.y, g.art.w, g.art.h);
    match &sc.media.art {
        Some(img) => cv.draw_image(img, art, 14.0, a),
        None => {
            cv.fill_rrect(art, 14.0, white(0.08 * a));
            draw_note(cv, art.cx(), art.cy(), 1.1, 0.30 * a);
        }
    }

    // Title (scrolls when it does not fit) and subtitle.
    let tx = g.text_x + ox;
    // Missing metadata reads "Empty" - never the previous track's title.
    let title = if m.title.is_empty() { "Empty" } else { m.title.as_str() };
    let tw = cv.text_width(title, 16.0, Weight::Semibold);
    let mut marquee = false;
    if tw <= g.text_w {
        cv.text(title, tx, g.title_y, 16.0, Weight::Semibold, WHITE, a);
    } else {
        marquee = true;
        let off = marquee_offset(tw - g.text_w, sc.now);
        cv.clip_rect(Rect::new(tx, g.title_y - 18.0, g.text_w, 24.0));
        cv.text(title, tx - off, g.title_y, 16.0, Weight::Semibold, WHITE, a);
        cv.unclip_rect();
    }
    let sub = match (m.artist.is_empty(), m.album.is_empty()) {
        (false, false) => format!("{} \u{b7} {}", m.artist, m.album),
        (false, true) => m.artist.clone(),
        (true, false) => m.album.clone(),
        (true, true) => String::new(),
    };
    let sub = cv.fit(&sub, 12.5, Weight::Regular, g.text_w);
    cv.text(&sub, tx, g.artist_y, 12.5, Weight::Regular, WHITE, 0.62 * a);

    // Progress bar and times.
    let bar = Rect::new(g.bar.x + ox, g.bar.y, g.bar.w, g.bar.h);
    cv.fill_rrect(bar, 2.5, white(0.14 * a));
    if m.dur_ms > 0 {
        let f = (sc.media_pos_ms as f32 / m.dur_ms as f32).clamp(0.0, 1.0);
        if f > 0.002 {
            cv.fill_rrect(Rect::new(bar.x, bar.y, (bar.w * f).max(bar.h), bar.h), 2.5, rgba(sc.accent, a));
        }
        if m.can_seek && matches!(sc.hover, Hit::Seek(_)) {
            cv.fill_circle(bar.x + bar.w * f, bar.cy(), 5.0, white(a));
        }
        let left = fmt_time(sc.media_pos_ms);
        let right = fmt_time(m.dur_ms);
        let rw = cv.text_width(&right, 10.5, Weight::Regular);
        cv.text(&left, tx, g.time_y, 10.5, Weight::Regular, WHITE, 0.5 * a);
        cv.text(&right, tx + g.text_w - rw, g.time_y, 10.5, Weight::Regular, WHITE, 0.5 * a);
    }
    if !m.app.is_empty() {
        cv.text_centered(&m.app, tx + g.text_w * 0.5, g.time_y, 10.5, Weight::Regular, WHITE, 0.28 * a);
    }

    // Transport controls.
    let (pr, pl, nx) = (g.prev, g.play, g.next);
    if sc.hover == Hit::Prev && m.can_prev {
        cv.fill_circle(pr.cx() + ox, pr.cy(), 15.0, white(0.10 * a));
    }
    draw_prev(cv, pr.cx() + ox, pr.cy(), 12.0, white(if m.can_prev { 0.95 } else { 0.28 } * a));
    if sc.hover == Hit::Next && m.can_next {
        cv.fill_circle(nx.cx() + ox, nx.cy(), 15.0, white(0.10 * a));
    }
    draw_next(cv, nx.cx() + ox, nx.cy(), 12.0, white(if m.can_next { 0.95 } else { 0.28 } * a));
    let radius = pl.w * 0.5 + if sc.hover == Hit::Play { 1.5 } else { 0.0 };
    let pa = if m.can_toggle { a } else { a * 0.5 };
    cv.fill_circle(pl.cx() + ox, pl.cy(), radius, white(pa));
    draw_play_pause(cv, pl.cx() + ox, pl.cy(), 13.0, m.playing, rgba((0, 0, 0), pa));

    marquee
}

// ---------------------------------------------------------------- clipboard
/// Leading icon of a clipboard row, inside `cell` (30 x 20).
fn draw_kind_icon(cv: &mut Canvas, e: &crate::history::Entry, cell: Rect, a: f32) {
    let (cx, cy) = (cell.cx(), cell.cy());
    match e.kind {
        Kind::Image => {
            cv.fill_rrect(cell, 5.0, white(0.07 * a));
            if let Some(img) = &e.image {
                if let Some(px) = pixmap_from_rgba(img.thumb.clone(), img.thumb_w, img.thumb_h) {
                    draw_thumb(cv, &px, cell, 4.0, a);
                }
            }
        }
        Kind::Color(c) => {
            let sw = Rect::new(cx - 10.0, cy - 10.0, 20.0, 20.0);
            cv.fill_rrect(sw.inflate(0.8), 6.5, white(0.20 * a));
            cv.fill_rrect(sw, 6.0, rgba(c, a));
        }
        Kind::Link(_) => {
            // Globe: outline, equator and meridian.
            let col = rgba((120, 190, 255), 0.95 * a);
            if let Some(c) = gfx::circle(cx, cy, 7.0) {
                cv.stroke(&c, 1.4, col, false);
            }
            cv.fill_rrect(Rect::new(cx - 7.0, cy - 0.6, 14.0, 1.2), 0.6, col);
            cv.fill_rrect(Rect::new(cx - 0.6, cy - 7.0, 1.2, 14.0), 0.6, col);
            if let Some(c) = gfx::circle(cx, cy, 3.2) {
                cv.stroke(&c, 1.0, col, false);
            }
        }
        Kind::Files(_) => {
            let col = rgba((255, 204, 90), 0.95 * a);
            cv.fill_rrect(Rect::new(cx - 9.0, cy - 6.5, 7.0, 4.0), 1.5, col);
            cv.fill_rrect(Rect::new(cx - 9.0, cy - 4.5, 18.0, 11.5), 2.5, col);
        }
        Kind::Text => {
            for (k, w) in [12.0f32, 9.0, 11.0].iter().enumerate() {
                cv.fill_rrect(Rect::new(cx - 6.0, cy - 5.5 + k as f32 * 4.4, *w, 1.6), 0.8, white(0.45 * a));
            }
        }
    }
}

fn page_clip(cv: &mut Canvas, sc: &Scene, ox: f32, a: f32) {
    let g = sc.geo;
    let c = g.content;

    if sc.clip.is_empty() {
        let cx = c.cx() + ox;
        draw_clip_icon(cv, cx, c.y + 34.0, 0.30 * a, sc.accent);
        cv.text_centered("Nothing copied yet", cx, c.y + 72.0, 14.0, Weight::Semibold, WHITE, 0.85 * a);
        cv.text_centered("Text, links, colours, files and images show up here", cx, c.y + 90.0, 11.5, Weight::Regular, WHITE, 0.45 * a);
        return;
    }

    let r = Rect::new(sc.geo.search.x + ox, sc.geo.search.y, sc.geo.search.w, sc.geo.search.h);
    draw_search_box(cv, r, sc.search, sc.search_caret, "Search", sc.search_active, sc.accent, sc.now, a);

    let filtered = sc.clip.filter(sc.search);
    let items = sc.clip.items();
    if filtered.is_empty() {
        let cx = c.cx() + ox;
        let cy = c.y + CLIP_LIST_OFFSET + 30.0;
        cv.text_centered("No matches", cx, cy, 13.0, Weight::Semibold, WHITE, 0.6 * a);
        return;
    }

    let list_y = c.y + CLIP_LIST_OFFSET;
    cv.clip_rect(Rect::new(c.x - 8.0, list_y, c.w + 16.0, c.h - CLIP_LIST_OFFSET));
    let first = sc.scroll.floor().max(0.0) as usize;
    let last = (first + CLIP_VISIBLE_ROWS + 1).min(filtered.len());
    for pos in first..last {
        let abs = filtered[pos];
        let e = &items[abs];
        let y = list_y + (pos as f32 - sc.scroll) * ROW_H;
        let row = Rect::new(c.x + ox, y + 2.0, c.w, ROW_H - 4.0);
        let hov = matches!(sc.hover, Hit::Row(j) if j == pos);
        if hov {
            cv.fill_rrect(row, 9.0, white(0.08 * a));
        }
        let flash = match sc.flash {
            Some((fi, v)) if fi == abs => v,
            _ => 0.0,
        };
        if flash > 0.0 {
            cv.fill_rrect(row, 9.0, rgba(sc.accent, 0.28 * flash * a));
        }
        if e.pinned {
            cv.fill_circle(row.x + 6.0, row.cy(), 2.3, rgba(sc.accent, a));
        }
        draw_kind_icon(cv, e, Rect::new(row.x + 12.0, row.y + 2.0, 30.0, row.h - 4.0), a);

        let tx = row.x + 12.0 + 30.0 + 8.0;
        let avail = row.w - (tx - row.x) - 64.0;
        let ty = row.y + 16.5;
        match e.kind {
            Kind::Link(hl) => {
                // Host in full strength, path and query dimmed.
                let hl = if e.preview.is_char_boundary(hl) { hl } else { e.preview.len() };
                let (host, rest) = e.preview.split_at(hl);
                let host = cv.fit(host, 12.5, Weight::Semibold, avail);
                let hw = cv.text_width(&host, 12.5, Weight::Semibold);
                cv.text(&host, tx, ty, 12.5, Weight::Semibold, WHITE, 0.92 * a);
                if avail - hw > 12.0 && !rest.is_empty() {
                    let rest = cv.fit(rest, 12.5, Weight::Regular, avail - hw);
                    cv.text(&rest, tx + hw, ty, 12.5, Weight::Regular, WHITE, 0.45 * a);
                }
            }
            Kind::Color((r, gr, b)) => {
                let hex = format!("#{r:02X}{gr:02X}{b:02X}");
                let hw = cv.text_width(&hex, 12.5, Weight::Semibold);
                cv.text(&hex, tx, ty, 12.5, Weight::Semibold, WHITE, 0.92 * a);
                let rgb = format!("rgb({r}, {gr}, {b})");
                cv.text(&rgb, tx + hw + 10.0, ty, 11.5, Weight::Regular, WHITE, 0.45 * a);
            }
            _ => {
                let txt = cv.fit(&e.preview, 12.5, Weight::Regular, avail);
                cv.text(&txt, tx, ty, 12.5, Weight::Regular, WHITE, 0.88 * a);
            }
        }

        let label: Option<(&str, (u8, u8, u8), f32)> = if flash > 0.05 {
            Some(("Copied", sc.accent, flash.min(1.0) * a))
        } else if hov {
            Some(("Copy", WHITE, 0.5 * a))
        } else {
            None
        };
        if let Some((s, rgb, al)) = label {
            let w = cv.text_width(s, 10.5, Weight::Semibold);
            cv.text(s, row.right() - 10.0 - w, row.y + 16.0, 10.5, Weight::Semibold, rgb, al);
        }
    }
    cv.unclip_rect();

    scroll_thumb(cv, Rect::new(c.x, list_y, c.w, c.h - CLIP_LIST_OFFSET), filtered.len(), CLIP_VISIBLE_ROWS, sc.scroll, ox, a);
}

/// Search box above the clipboard list: placeholder text, typed text, and a blinking caret
/// while it has keyboard focus.
/// A search field: the magnifier, the typed text (or `placeholder`), a caret at `caret` while
/// `focused`, and an "Esc" hint once there is something to clear. Shared by Clipboard's search and
/// the Settings home page's search.
fn draw_search_box(cv: &mut Canvas, r: Rect, text: &str, caret: usize, placeholder: &str, focused: bool, accent: (u8, u8, u8), now: f32, a: f32) {
    cv.fill_rrect(r, 10.0, white((if focused { 0.14 } else { 0.08 }) * a));
    if focused {
        if let Some(p) = gfx::rrect(r.inflate(0.5), 10.5) {
            cv.stroke(&p, 1.0, rgba(accent, 0.8 * a), false);
        }
    }
    draw_magnifier(cv, r.x + 14.0, r.cy(), a);
    let tx = r.x + 26.0;
    if text.is_empty() {
        cv.text(placeholder, tx, r.cy() + 4.0, 12.0, Weight::Regular, WHITE, 0.35 * a);
    }
    draw_field_text(cv, tx, r.cy() + 4.0, r.w - 60.0, text, caret, 12.5, Weight::Regular, 0.9 * a, focused && (now * 2.0).fract() < 0.5, r.cy() - 7.0, 14.0);
    if !text.is_empty() {
        cv.text_centered("Esc", r.right() - 20.0, r.cy() + 3.5, 9.5, Weight::Semibold, WHITE, 0.35 * a);
    }
}

/// The character index a click at `rel_x` (from the text's left edge) lands on, for a field whose
/// text is scrolled the way `draw_field_text` scrolls it for `caret`.
pub fn field_caret_at(cv: &mut Canvas, text: &str, caret: usize, max_w: f32, size: f32, rel_x: f32) -> usize {
    let before = crate::caret::byte_at(text, caret);
    let w_before = cv.text_width(&text[..before], size, Weight::Regular);
    let target = rel_x + (w_before - max_w + 4.0).max(0.0);
    let mut best = (0usize, f32::MAX);
    for i in 0..=crate::caret::len(text) {
        let w = cv.text_width(&text[..crate::caret::byte_at(text, i)], size, Weight::Regular);
        if (w - target).abs() < best.1 {
            best = (i, (w - target).abs());
        }
    }
    best.0
}

/// Draws a single-line field's text with the caret at character index `caret`. Text wider than
/// `max_w` scrolls so the caret stays in view. The caret is drawn only when `caret_on`.
#[allow(clippy::too_many_arguments)]
fn draw_field_text(cv: &mut Canvas, x: f32, base: f32, max_w: f32, text: &str, caret: usize, size: f32, weight: Weight, alpha: f32, caret_on: bool, caret_top: f32, caret_h: f32) {
    let before = crate::caret::byte_at(text, caret);
    let w_before = cv.text_width(&text[..before], size, weight);
    let scroll = (w_before - max_w + 4.0).max(0.0);
    cv.clip_rect(Rect::new(x, caret_top, max_w, caret_h));
    cv.text(text, x - scroll, base, size, weight, WHITE, alpha);
    cv.unclip_rect();
    if caret_on {
        cv.fill_rrect(Rect::new(x + w_before - scroll, caret_top, 1.3, caret_h), 0.6, white(0.85 * alpha));
    }
}

/// Small magnifying-glass icon.
fn draw_magnifier(cv: &mut Canvas, cx: f32, cy: f32, a: f32) {
    let col = white(0.5 * a);
    if let Some(p) = gfx::circle(cx - 1.0, cy - 1.0, 4.0) {
        cv.stroke(&p, 1.4, col, false);
    }
    tri(cv, &[(cx + 2.6, cy + 2.6), (cx + 4.4, cy + 4.4), (cx + 3.5, cy + 5.3), (cx + 1.7, cy + 3.5)], col);
}

/// Thin scroll indicator to the right of a list page.
fn scroll_thumb(cv: &mut Canvas, c: Rect, total: usize, visible: usize, scroll: f32, ox: f32, a: f32) {
    if total > visible {
        let max_scroll = (total - visible) as f32;
        let th = (c.h * visible as f32 / total as f32).max(16.0);
        let ty = c.y + (c.h - th) * (scroll / max_scroll).clamp(0.0, 1.0);
        cv.fill_rrect(Rect::new(c.right() + 6.0 + ox, ty, 3.0, th), 1.5, white(0.22 * a));
    }
}

// -------------------------------------------------------------------- tasks
/// A check mark centred on (cx, cy); `k` scales it (1.0 is about 10 px wide).
fn draw_check(cv: &mut Canvas, cx: f32, cy: f32, k: f32, color: Color) {
    let pts = [(-5.0, 0.5), (-3.4, -1.1), (-1.3, 1.0), (3.6, -4.2), (5.2, -2.6), (-1.3, 4.2)];
    let pts: Vec<(f32, f32)> = pts.iter().map(|&(x, y)| (cx + x * k, cy + y * k)).collect();
    tri(cv, &pts, color);
}

/// The Tasks tab: an add field, then the list. A circle ticks a task, the chip on the right shows
/// when it is due, and the cross (shown while hovering) removes it.
fn page_tasks(cv: &mut Canvas, sc: &Scene, ox: f32, a: f32) {
    let c = sc.geo.content;
    let r = Rect::new(sc.geo.search.x + ox, sc.geo.search.y, sc.geo.search.w, sc.geo.search.h);
    let focused = sc.task_active;
    cv.fill_rrect(r, 10.0, white((if focused { 0.14 } else { 0.08 }) * a));
    if focused {
        if let Some(p) = gfx::rrect(r.inflate(0.5), 10.5) {
            cv.stroke(&p, 1.0, rgba(sc.accent, 0.8 * a), false);
        }
    }
    cv.text_centered("+", r.x + 15.0, r.cy() + 5.0, 16.0, Weight::Regular, WHITE, 0.55 * a);
    let tx = r.x + 28.0;
    if sc.task_input.is_empty() {
        cv.text("Add a task  \u{b7}  due 17:00 or due tomorrow", tx, r.cy() + 4.0, 12.0, Weight::Regular, WHITE, 0.35 * a);
    }
    draw_field_text(
        cv,
        tx,
        r.cy() + 4.0,
        r.w - 76.0,
        sc.task_input,
        sc.task_caret,
        12.5,
        Weight::Regular,
        0.9 * a,
        focused && (sc.now * 2.0).fract() < 0.5,
        r.cy() - 7.0,
        14.0,
    );
    if !sc.task_input.is_empty() {
        cv.text_centered("Enter", r.right() - 24.0, r.cy() + 3.5, 9.5, Weight::Semibold, WHITE, 0.35 * a);
    }

    let list = sc.tasks.items();
    if list.is_empty() {
        let cx = c.cx() + ox;
        let cy = c.y + CLIP_LIST_OFFSET + 28.0;
        cv.text_centered("Nothing to do", cx, cy, 13.0, Weight::Semibold, WHITE, 0.7 * a);
        cv.text_centered("Type above, or use > task in the launcher", cx, cy + 18.0, 11.0, Weight::Regular, WHITE, 0.4 * a);
        return;
    }

    let list_y = c.y + CLIP_LIST_OFFSET;
    cv.clip_rect(Rect::new(c.x - 8.0, list_y, c.w + 16.0, c.h - CLIP_LIST_OFFSET));
    let first = sc.scroll.floor().max(0.0) as usize;
    let last = (first + CLIP_VISIBLE_ROWS + 1).min(list.len());
    for pos in first..last {
        let t = &list[pos];
        let y = list_y + (pos as f32 - sc.scroll) * ROW_H;
        let row = Rect::new(c.x + ox, y + 2.0, c.w, ROW_H - 4.0);
        let hov = matches!(sc.hover, Hit::TaskRow(j) | Hit::TaskX(j) if j == pos);
        if hov {
            cv.fill_rrect(row, 9.0, white(0.08 * a));
        }
        // The tick circle.
        let (bx, by) = (row.x + 20.0, row.cy());
        if t.done {
            cv.fill_circle(bx, by, 7.5, rgba(sc.accent, 0.95 * a));
            draw_check(cv, bx, by, 0.7, rgba((0, 0, 0), 0.9 * a));
        } else if let Some(ring) = gfx::circle(bx, by, 7.0) {
            cv.stroke(&ring, 1.5, white((if hov { 0.7 } else { 0.4 }) * a), false);
        }

        // The due chip, right-aligned before the remove button.
        let right = row.right() - TASK_X_W - 2.0;
        let mut chip_w = 0.0;
        if let (Some(due), false) = (t.due, t.done) {
            let (label, state) = tasks::due_label(due, sc.unix_now, sc.utc_offset);
            let col = match state {
                DueState::Overdue => TASK_RED,
                DueState::Soon => TASK_ORANGE,
                DueState::Later => WHITE,
            };
            let al = if state == DueState::Later { 0.5 } else { 0.95 };
            chip_w = cv.text_width(&label, 10.5, Weight::Semibold);
            cv.text(&label, right - chip_w, row.y + 16.0, 10.5, Weight::Semibold, col, al * a);
        }

        let tx = row.x + 38.0;
        let avail = right - tx - chip_w - 10.0;
        let text = cv.fit(&t.text, 12.5, Weight::Regular, avail);
        let alpha = if t.done { 0.38 } else { 0.9 };
        cv.text(&text, tx, row.y + 16.5, 12.5, Weight::Regular, WHITE, alpha * a);
        if t.done {
            let w = cv.text_width(&text, 12.5, Weight::Regular);
            cv.fill_rrect(Rect::new(tx, row.y + 12.0, w, 1.2), 0.6, white(0.38 * a));
        }

        if hov {
            let xr = Rect::new(row.right() - TASK_X_W, row.y, TASK_X_W, row.h);
            let col = if matches!(sc.hover, Hit::TaskX(_)) { 0.9 } else { 0.4 };
            cv.text_centered("\u{d7}", xr.cx(), xr.cy() + 5.0, 15.0, Weight::Regular, WHITE, col * a);
        }
    }
    cv.unclip_rect();

    scroll_thumb(cv, Rect::new(c.x, list_y, c.w, c.h - CLIP_LIST_OFFSET), list.len(), CLIP_VISIBLE_ROWS, sc.scroll, ox, a);
}

// ------------------------------------------------------------------- system
fn load_color(base: (u8, u8, u8), pct: f32) -> (u8, u8, u8) {
    if pct >= 90.0 {
        (255, 69, 58)
    } else if pct >= 75.0 {
        (255, 159, 10)
    } else {
        base
    }
}

fn battery_color(pct: u8, charging: bool) -> (u8, u8, u8) {
    if charging || pct > 30 {
        (48, 209, 88)
    } else if pct > 15 {
        (255, 159, 10)
    } else {
        (255, 69, 58)
    }
}

fn battery_sub(st: &Stats) -> String {
    if st.charging {
        "Charging".to_string()
    } else if st.on_ac {
        "Plugged in".to_string()
    } else if let Some(s) = st.secs_left {
        format!("{}h {:02}m left", s / 3600, (s % 3600) / 60)
    } else {
        "On battery".to_string()
    }
}

// -------------------------------------------------------------------- shelf
/// Dashed rounded outline (the strokes are tiny rounded bars along the four edges).
fn dashed_frame(cv: &mut Canvas, r: Rect, color: (u8, u8, u8), alpha: f32) {
    let (dash, gap, t) = (6.0f32, 5.0f32, 1.5f32);
    let col = rgba(color, alpha);
    let mut x = r.x + 10.0;
    while x + dash <= r.right() - 10.0 {
        cv.fill_rrect(Rect::new(x, r.y, dash, t), 0.7, col);
        cv.fill_rrect(Rect::new(x, r.bottom() - t, dash, t), 0.7, col);
        x += dash + gap;
    }
    let mut y = r.y + 10.0;
    while y + dash <= r.bottom() - 10.0 {
        cv.fill_rrect(Rect::new(r.x, y, t, dash), 0.7, col);
        cv.fill_rrect(Rect::new(r.right() - t, y, t, dash), 0.7, col);
        y += dash + gap;
    }
}

/// A small open tray with a down arrow: "drop here".
fn draw_tray_icon(cv: &mut Canvas, cx: f32, cy: f32, scale: f32, accent: (u8, u8, u8), a: f32) {
    let k = scale;
    cv.fill_rrect(Rect::new(cx - 7.0 * k, cy + 2.5 * k, 14.0 * k, 3.0 * k), 1.5 * k, white(0.9 * a));
    cv.fill_rrect(Rect::new(cx - 0.9 * k, cy - 7.0 * k, 1.8 * k, 8.0 * k), 0.9 * k, rgba(accent, a));
    if let Some(head) = gfx::poly(&[(cx - 4.5 * k, cy - 1.5 * k), (cx + 4.5 * k, cy - 1.5 * k), (cx, cy + 3.0 * k)]) {
        cv.fill(&head, rgba(accent, a));
    }
}

/// The right-hand Nearby rail of the Shelf tab: device rows and the transfer slot below them.
fn draw_nearby(cv: &mut Canvas, sc: &Scene, content: Rect, ox: f32, a: f32) {
    let g = nearby_geo(content);
    let x = g.area.x + ox;
    cv.fill_rrect(Rect::new(x - 5.0, content.y, 1.0, content.h - 4.0), 0.5, white(0.07 * a));
    cv.text("NEARBY", x + 2.0, content.y + 9.0, 8.0, Weight::Semibold, WHITE, 0.35 * a);
    let count = sc.nearby.len();
    if count > 0 {
        let s = count.to_string();
        let w = cv.text_width(&s, 8.5, Weight::Semibold);
        cv.text(&s, g.area.right() + ox - 2.0 - w, content.y + 9.0, 8.5, Weight::Semibold, WHITE, 0.3 * a);
    }
    if count == 0 {
        cv.text("Looking for devices\u{2026}", x + 2.0, content.y + 30.0, 9.5, Weight::Regular, WHITE, 0.4 * a);
        cv.text("LocalSend on this Wi-Fi", x + 2.0, content.y + 43.0, 8.5, Weight::Regular, WHITE, 0.25 * a);
    }
    for (i, d) in sc.nearby.iter().take(g.rows.len()).enumerate() {
        let r = Rect::new(g.rows[i].x + ox, g.rows[i].y, g.rows[i].w, g.rows[i].h);
        let hov = sc.drag_device == Some(i);
        cv.fill_rrect(r, 9.0, if hov { rgba(sc.accent, 0.20 * a) } else { white(0.05 * a) });
        if hov {
            cv.fill_rrect(Rect::new(r.x, r.y + 5.0, 2.0, r.h - 10.0), 1.0, rgba(sc.accent, 0.9 * a));
        }
        let ix = r.x + 18.0;
        cv.fill_circle(ix, r.cy(), 8.0, rgba(sc.accent, 0.22 * a));
        let initial = d.alias.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
        cv.text_centered(&initial, ix, r.cy() + 3.0, 8.5, Weight::Semibold, sc.accent, 0.95 * a);
        let name = cv.fit(&d.alias, 9.5, Weight::Semibold, r.w - 32.0);
        cv.text(&name, r.x + 28.0, r.y + 12.5, 9.5, Weight::Semibold, WHITE, 0.9 * a);
        // "encrypted" here means the transfer will use HTTPS, not that the device is unusable.
        let meta = cv.fit(&d.meta(), 8.0, Weight::Regular, r.w - 32.0);
        cv.text(&meta, r.x + 28.0, r.y + 23.0, 8.0, Weight::Regular, WHITE, 0.35 * a);
    }
    let ty = content.y + 84.0;
    if let Some(t) = sc.nearby_xfer {
        if t.pin.is_some() {
            // The receiver wants a PIN: type digits in the notch, Enter sends them.
            cv.text("PIN needed", x + 2.0, ty + 7.0, 8.0, Weight::Semibold, sc.accent, 0.95 * a);
            let shown = if sc.pin_input.is_empty() {
                "\u{2022}\u{2022}\u{2022}\u{2022}".to_string()
            } else {
                sc.pin_input.to_string()
            };
            cv.text(&shown, x + 2.0, ty + 19.0, 11.5, Weight::Semibold, WHITE, 0.95 * a);
            let hint = cv.fit("Type digits \u{b7} Enter", 7.0, Weight::Regular, g.area.w - 4.0);
            cv.text(&hint, x + 2.0, ty + 26.0, 7.0, Weight::Regular, WHITE, 0.35 * a);
        } else {
            let name = cv.fit(&t.name, 8.5, Weight::Semibold, g.area.w - 4.0);
            cv.text(&name, x + 2.0, ty + 8.0, 8.5, Weight::Semibold, WHITE, 0.8 * a);
            let (text, col) = match &t.state {
                nearby::State::Sending => (format!("Sending to {} \u{b7} {}%", t.to, t.percent()), sc.accent),
                nearby::State::Sent => (format!("Sent to {}", t.to), (48, 209, 88)),
                nearby::State::Declined => (format!("Declined by {}", t.to), WHITE),
                nearby::State::Failed(m) => (m.clone(), (255, 69, 58)),
            };
            let shown = cv.fit(&text, 8.0, Weight::Regular, g.area.w - 4.0);
            cv.text(&shown, x + 2.0, ty + 19.0, 8.0, Weight::Regular, col, 0.8 * a);
            if matches!(t.state, nearby::State::Sending) && t.total > 0 {
                let bar = Rect::new(x + 2.0, ty + 24.0, g.area.w - 4.0, 2.0);
                cv.fill_rrect(bar, 1.0, white(0.10 * a));
                let fw = bar.w * (t.percent() as f32 / 100.0);
                cv.fill_rrect(Rect::new(bar.x, bar.y, fw, 2.0), 1.0, rgba(sc.accent, 0.9 * a));
            }
        }
    } else if let Some(rx) = sc.nearby_in {
        // A transfer is being written right now.
        let name = cv.fit(&format!("From {}", rx.from), 8.5, Weight::Semibold, g.area.w - 4.0);
        cv.text(&name, x + 2.0, ty + 8.0, 8.5, Weight::Semibold, sc.accent, 0.9 * a);
        let line = cv.fit(&format!("{} \u{b7} {}%", rx.name, rx.percent()), 7.5, Weight::Regular, g.area.w - 4.0);
        cv.text(&line, x + 2.0, ty + 19.0, 7.5, Weight::Regular, WHITE, 0.5 * a);
        let bar = Rect::new(x + 2.0, ty + 24.0, g.area.w - 4.0, 2.0);
        cv.fill_rrect(bar, 1.0, white(0.10 * a));
        let fw = bar.w * (rx.percent() as f32 / 100.0);
        cv.fill_rrect(Rect::new(bar.x, bar.y, fw, 2.0), 1.0, rgba(sc.accent, 0.9 * a));
    } else if !sc.nearby_pin.is_empty() {
        cv.text("Ready to receive", x + 2.0, ty + 8.0, 8.0, Weight::Regular, WHITE, 0.45 * a);
        let pin = cv.fit(&format!("PIN {}", sc.nearby_pin), 9.0, Weight::Semibold, g.area.w - 4.0);
        cv.text(&pin, x + 2.0, ty + 21.0, 9.0, Weight::Semibold, sc.accent, 0.9 * a);
    } else if count > 0 {
        let shown = cv.fit("Drop on a device to send", 8.0, Weight::Regular, g.area.w - 4.0);
        cv.text(&shown, x + 2.0, ty + 12.0, 8.0, Weight::Regular, WHITE, 0.3 * a);
    }
}

/// A transfer is waiting: sender, size, and Accept / Decline over the tile strip.
fn draw_ask(cv: &mut Canvas, sc: &Scene, ask: &nearby::Ask, ox: f32, a: f32) {
    let g = ask_geo(sc.geo.content);
    let card = Rect::new(g.card.x + ox, g.card.y, g.card.w, g.card.h);
    cv.fill_rrect(card, 16.0, rgba(sc.accent, 0.10 * a));
    dashed_frame(cv, card, sc.accent, 0.55 * a);
    cv.text("INCOMING", card.x + 14.0, card.y + 16.0, 8.0, Weight::Semibold, sc.accent, 0.85 * a);
    let from = cv.fit(&ask.from, 13.0, Weight::Semibold, card.w - 28.0);
    cv.text(&from, card.x + 14.0, card.y + 36.0, 13.0, Weight::Semibold, WHITE, 0.95 * a);
    let meta = format!(
        "{} {} \u{b7} {}",
        ask.files,
        if ask.files == 1 { "file" } else { "files" },
        fmt_bytes(ask.bytes as usize)
    );
    cv.text(&meta, card.x + 14.0, card.y + 52.0, 10.0, Weight::Regular, WHITE, 0.55 * a);

    let accept = Rect::new(g.accept.x + ox, g.accept.y, g.accept.w, g.accept.h);
    let decline = Rect::new(g.decline.x + ox, g.decline.y, g.decline.w, g.decline.h);
    let ha = sc.hover == Hit::AskAccept;
    let hd = sc.hover == Hit::AskDecline;
    cv.fill_rrect(accept, 11.0, rgba(sc.accent, (if ha { 0.38 } else { 0.22 }) * a));
    cv.text_centered("Accept", accept.cx(), accept.cy() + 4.0, 11.0, Weight::Semibold, sc.accent, 0.95 * a);
    cv.fill_rrect(decline, 11.0, white((if hd { 0.18 } else { 0.08 }) * a));
    cv.text_centered("Decline", decline.cx(), decline.cy() + 4.0, 11.0, Weight::Semibold, WHITE, 0.8 * a);
}

fn page_shelf(cv: &mut Canvas, sc: &Scene, ox: f32, a: f32) {
    let (c, _) = shelf_split(sc.geo.content);
    draw_nearby(cv, sc, sc.geo.content, ox, a);
    if let Some(ask) = sc.nearby_ask {
        draw_ask(cv, sc, ask, ox, a);
        return;
    }
    let area = Rect::new(c.x + ox, c.y, c.w, c.h - 6.0);
    let over = sc.drag_over && sc.drag_device.is_none();

    if sc.shelf.is_empty() {
        let tint = if over { 0.14 } else { 0.0 };
        if tint > 0.0 {
            cv.fill_rrect(area, 16.0, rgba(sc.accent, tint * a));
        }
        dashed_frame(cv, area, if over { sc.accent } else { WHITE }, (if over { 1.0 } else { 0.26 }) * a);
        let cx = area.cx();
        draw_tray_icon(cv, cx, area.y + 32.0, 1.5, if over { WHITE } else { sc.accent }, (if over { 1.0 } else { 0.8 }) * a);
        let title = if over { "Release to add" } else { "Drop files here" };
        cv.text_centered(title, cx, area.y + 66.0, 14.0, Weight::Semibold, WHITE, 0.9 * a);
        let sub = if sc.drag_over && sc.drag_device.is_some() {
            "Release on a device to send"
        } else if !sc.nearby.is_empty() {
            "or drop one on a device \u{2192}"
        } else {
            "A temporary place \u{b7} drag them out again later"
        };
        cv.text_centered(sub, cx, area.y + 84.0, 11.0, Weight::Regular, WHITE, 0.45 * a);
        return;
    }

    cv.clip_rect(Rect::new(c.x - 8.0 + ox, c.y, c.w + 16.0, c.h));
    let first = sc.shelf_scroll.floor().max(0.0) as usize;
    let last = (first + shelf::VISIBLE_TILES + 2).min(sc.shelf.len());
    for i in first..last {
        let it = &sc.shelf.items()[i];
        let mut t = shelf::tile_rect(c, i, sc.shelf_scroll);
        t.x += ox;
        let hov = matches!(sc.hover, Hit::Tile(j) | Hit::TileX(j) if j == i);
        cv.fill_rrect(t, 14.0, white((if hov { 0.14 } else { 0.07 }) * a));
        let kind = it.kind();
        let icon = Rect::new(t.cx() - 17.0, t.y + 9.0, 34.0, 34.0);
        cv.fill_rrect(icon, 9.0, rgba(kind.color(), 0.95 * a));
        cv.text_centered(kind.label(), icon.cx(), icon.y + 21.0, if kind.label().len() > 3 { 8.5 } else { 9.5 }, Weight::Semibold, (0, 0, 0), 0.8 * a);
        let name = cv.fit(&it.name, 10.5, Weight::Regular, shelf::TILE_W - 8.0);
        cv.text_centered(&name, t.cx(), t.y + 58.0, 10.5, Weight::Regular, WHITE, 0.92 * a);
        let size = if it.dir { "Folder".to_string() } else { fmt_bytes(it.size as usize) };
        cv.text_centered(&size, t.cx(), t.y + 72.0, 9.5, Weight::Regular, WHITE, 0.45 * a);
        if hov {
            let x = shelf::x_rect(t);
            let hx = matches!(sc.hover, Hit::TileX(j) if j == i);
            cv.fill_circle(x.cx(), x.cy(), 8.0, if hx { rgba((229, 72, 77), 0.95 * a) } else { rgba((0, 0, 0), 0.65 * a) });
            cv.text_centered("\u{d7}", x.cx(), x.cy() + 4.0, 12.0, Weight::Semibold, WHITE, a);
        }
    }
    cv.unclip_rect();

    if over {
        cv.fill_rrect(area, 16.0, rgba(sc.accent, 0.16 * a));
        dashed_frame(cv, area, sc.accent, a);
        cv.text_centered("Release to add", area.cx(), area.cy() + 4.0, 14.0, Weight::Semibold, WHITE, a);
    } else {
        let foot = sc.shelf.footer(sc.cfg.shelf_expire, sc.unix_now);
        let hint = if sc.shelf.len() > shelf::VISIBLE_TILES { "scroll \u{b7} drag out to use" } else { "drag out to use" };
        let hw = cv.text_width(hint, 10.0, Weight::Regular);
        let avail = c.w - hw - 12.0;
        let foot = cv.fit(&foot, 10.0, Weight::Regular, avail);
        cv.text(&foot, c.x + ox + 2.0, c.y + 104.0, 10.0, Weight::Regular, WHITE, 0.45 * a);
        cv.text(hint, c.right() + ox - 2.0 - hw, c.y + 104.0, 10.0, Weight::Regular, WHITE, 0.32 * a);
    }
}

fn page_system(cv: &mut Canvas, sc: &Scene, ox: f32, a: f32) {
    let g = sc.geo;
    let st = sc.stats;
    let (cy, r) = (g.ring_y, g.ring_r);

    let (batt_center, batt_sub, batt_col) = match st.battery {
        Some(b) => (format!("{b}%"), battery_sub(st), battery_color(b, st.charging)),
        None => ("\u{2014}".to_string(), "No battery".to_string(), (120, 120, 128)),
    };
    let (gpu_center, gpu_sub, gpu_col) = match st.gpu_pct {
        Some(p) => (format!("{p:.0}%"), String::new(), load_color((255, 159, 10), p)),
        None => ("\u{2014}".to_string(), "n/a".to_string(), (120, 120, 128)),
    };
    let cols: [(&str, String, String, (u8, u8, u8), f32); 4] = [
        ("CPU", format!("{:.0}%", st.cpu), format!("{} threads", st.threads), load_color((90, 200, 250), st.cpu), sc.gauges[0]),
        ("GPU", gpu_center, gpu_sub, gpu_col, st.gpu_pct.unwrap_or(0.0) / 100.0),
        (
            "Memory",
            format!("{:.0}%", st.ram_pct),
            format!("{:.1}/{:.0} GB", st.ram_used_gb, st.ram_total_gb),
            load_color((191, 90, 242), st.ram_pct),
            sc.gauges[1],
        ),
        ("Battery", batt_center, batt_sub, batt_col, sc.gauges[2]),
    ];

    for (i, (label, center, sub, color, frac)) in cols.iter().enumerate() {
        let cx = g.content.x + g.col_w * (i as f32 + 0.5) + ox;
        if let Some(track) = gfx::circle(cx, cy, r) {
            cv.stroke(&track, 5.0, white(0.10 * a), false);
        }
        let f = frac.clamp(0.0, 1.0);
        if f > 0.004 {
            if let Some(arc) = gfx::arc_path(cx, cy, r, -FRAC_PI_2, TAU * f.min(0.9999)) {
                cv.stroke(&arc, 5.0, rgba(*color, a), true);
            }
        }
        cv.text_centered(center, cx, cy + 4.5, 12.5, Weight::Semibold, WHITE, a);
        cv.text_centered(label, cx, cy + r + 18.0, 10.5, Weight::Semibold, WHITE, 0.9 * a);
        if !sub.is_empty() {
            cv.text_centered(sub, cx, cy + r + 31.0, 9.0, Weight::Regular, WHITE, 0.42 * a);
        }
    }

    // Network speed, centred under the rings.
    let cx = g.content.cx() + ox;
    let line = if !sc.cfg.net_speed {
        "Network speed off \u{b7} Settings".to_string()
    } else if !st.net_ok {
        "\u{2193} \u{2013}   \u{2191} \u{2013}".to_string()
    } else {
        format!("\u{2193} {}   \u{2191} {}", fmt_rate(st.net_down_bps), fmt_rate(st.net_up_bps))
    };
    cv.text_centered(&line, cx, g.net_y, 11.0, Weight::Regular, WHITE, 0.55 * a);
}

// -------------------------------------------------------------------- timer
fn pill_button(cv: &mut Canvas, r: Rect, label: &str, hover: bool, primary: bool, a: f32) {
    if primary {
        cv.fill_rrect(r, r.h * 0.5, white((if hover { 1.0 } else { 0.92 }) * a));
        cv.text_centered(label, r.cx(), r.y + r.h * 0.5 + 4.5, 12.5, Weight::Semibold, (0, 0, 0), a);
    } else {
        cv.fill_rrect(r, r.h * 0.5, white((if hover { 0.18 } else { 0.09 }) * a));
        cv.text_centered(label, r.cx(), r.y + r.h * 0.5 + 4.5, 12.0, Weight::Semibold, WHITE, 0.9 * a);
    }
}

fn page_timer(cv: &mut Canvas, sc: &Scene, ox: f32, a: f32) {
    use crate::timer::REMIND_PRESETS;
    let g = sc.geo;
    let t = &sc.timer;
    let ring = g.t_ring;
    let (cx, cy) = (ring.cx() + ox, ring.cy());
    let off = |r: Rect| Rect::new(r.x + ox, r.y, r.w, r.h);

    match t.mode {
        TimerMode::Reminders => {
            // The ring area becomes a short list of pending reminders instead of a clock.
            if t.reminders.is_empty() {
                draw_bell(cv, cx, cy - 6.0, 1.3, 0.35 * a);
                cv.text_centered("No reminders set", cx, cy + 24.0, 12.0, Weight::Regular, WHITE, 0.5 * a);
            } else {
                for (i, secs) in t.reminders.iter().take(3).enumerate() {
                    let y = ring.y + 14.0 + i as f32 * 20.0;
                    cv.text_centered(&format!("Reminder \u{b7} {}", fmt_clock(*secs)), cx, y, 12.5, Weight::Semibold, WHITE, a);
                }
                if t.reminders.len() > 3 {
                    cv.text_centered(&format!("+{} more", t.reminders.len() - 3), cx, ring.y + 14.0 + 60.0, 10.0, Weight::Regular, WHITE, 0.45 * a);
                }
            }
        }
        TimerMode::Stopwatch => {
            draw_ring(cv, cx, cy, 40.0, 7.0, 1.0, sc.accent, if t.running { a } else { 0.35 * a });
            let clock = fmt_clock(t.secs);
            let size = if t.secs >= 3600 { 16.0 } else { 21.0 };
            cv.text_centered(&clock, cx, cy + 4.0, size, Weight::Semibold, WHITE, a);
            cv.text_centered(if t.running { "Running" } else { "Paused" }, cx, cy + 22.0, 10.5, Weight::Regular, WHITE, 0.5 * a);
        }
        TimerMode::Countdown => {
            let color = if t.finished { (255, 159, 10) } else { sc.accent };
            if sc.hover == Hit::TimerToggle {
                cv.fill_circle(cx, cy, 33.0, white(0.05 * a));
            }
            draw_ring(cv, cx, cy, 40.0, 7.0, if t.finished { 1.0 } else { t.frac }, color, a);
            let clock = fmt_clock(t.secs);
            let size = if t.secs >= 3600 { 16.0 } else { 21.0 };
            cv.text_centered(&clock, cx, cy + 4.0, size, Weight::Semibold, WHITE, a);
            let state = if t.finished {
                "Time is up"
            } else if t.running {
                "Running"
            } else if t.frac < 0.999 {
                "Paused"
            } else {
                "Ready"
            };
            cv.text_centered(state, cx, cy + 22.0, 10.5, Weight::Regular, WHITE, 0.5 * a);
        }
    }

    // Preset chips: minutes to count down to (Countdown) or to add as a reminder (Reminders).
    if t.mode != TimerMode::Stopwatch {
        let n = if t.mode == TimerMode::Reminders { REMIND_PRESETS.len() } else { TIMER_PRESETS.len() };
        for i in 0..n {
            let r = off(g.t_presets[i]);
            let hov = sc.hover == Hit::Preset(i);
            let sel = t.mode == TimerMode::Countdown && t.total_min == TIMER_PRESETS[i];
            if sel {
                cv.fill_rrect(r, 13.0, rgba(sc.accent, 0.25 * a));
            } else {
                cv.fill_rrect(r, 13.0, white((if hov { 0.16 } else { 0.08 }) * a));
            }
            let al = if sel || hov { 1.0 } else { 0.75 };
            let mins = if t.mode == TimerMode::Reminders { REMIND_PRESETS[i] } else { TIMER_PRESETS[i] };
            let label = if t.mode == TimerMode::Reminders { format!("+{mins}m") } else { format!("{mins}m") };
            cv.text_centered(&label, r.cx(), r.y + 17.5, 12.0, Weight::Semibold, WHITE, al * a);
        }
    }

    // Transport row: Countdown gets the full set; Stopwatch only start/reset; Reminders only
    // a "clear all" (via the reset button) once something is pending.
    match t.mode {
        TimerMode::Countdown => {
            pill_button(cv, off(g.t_minus), "-1m", sc.hover == Hit::TimerMinus, false, a);
            let label = if t.finished {
                "Restart"
            } else if t.running {
                "Pause"
            } else if t.frac < 0.999 {
                "Resume"
            } else {
                "Start"
            };
            pill_button(cv, off(g.t_toggle), label, sc.hover == Hit::TimerToggle, true, a);
            pill_button(cv, off(g.t_plus), "+1m", sc.hover == Hit::TimerPlus, false, a);
            pill_button(cv, off(g.t_reset), "Reset", sc.hover == Hit::TimerReset, false, a);
            cv.text("Scroll to change the time", g.t_presets[0].x + ox, g.content.y + 104.0, 10.5, Weight::Regular, WHITE, 0.32 * a);
        }
        TimerMode::Stopwatch => {
            let label = if t.running { "Pause" } else { "Start" };
            pill_button(cv, off(g.t_toggle), label, sc.hover == Hit::TimerToggle, true, a);
            pill_button(cv, off(g.t_reset), "Reset", sc.hover == Hit::TimerReset, false, a);
        }
        TimerMode::Reminders => {
            if !t.reminders.is_empty() {
                pill_button(cv, off(g.t_reset), "Clear all", sc.hover == Hit::TimerReset, false, a);
            }
        }
    }
}

// ----------------------------------------------------------------- settings
/// Settings has two levels: the home page (one card per category) and a category page.
fn page_settings(cv: &mut Canvas, sc: &Scene, ox: f32, a: f32) {
    let page = settings::Page::new_with_search(sc.scat, sc.cfg, sc.settings_search);
    match sc.scat {
        None => settings_home(cv, sc, &page, ox, a),
        Some(k) if k.is_grid() => settings_grid(cv, sc, &page, ox, a),
        Some(_) => settings_list(cv, sc, &page, ox, a),
    }
}

/// The tab-strip icon of a tab, stroked in white (the highlighted tab is brighter via `alpha`).
fn draw_tab_icon(cv: &mut Canvas, tab: Tab, cx: f32, cy: f32, alpha: f32) {
    let ink = white(alpha);
    let stroke = |cv: &mut Canvas, p| {
        if let Some(p) = p {
            cv.stroke(&p, 1.4, ink, true);
        }
    };
    match tab {
        Tab::Home => {
            stroke(cv, gfx::poly(&[(cx - 6.5, cy - 0.5), (cx, cy - 6.5), (cx + 6.5, cy - 0.5)]));
            stroke(cv, gfx::polyline(&[(cx - 4.5, cy - 1.5), (cx - 4.5, cy + 6.0), (cx + 4.5, cy + 6.0), (cx + 4.5, cy - 1.5)]));
        }
        Tab::Media => {
            cv.fill_circle(cx - 2.6, cy + 3.6, 2.4, ink);
            stroke(cv, gfx::polyline(&[(cx - 0.2, cy + 3.6), (cx - 0.2, cy - 5.5)]));
            stroke(cv, gfx::polyline(&[(cx - 0.2, cy - 5.5), (cx + 1.5, cy - 4.6), (cx + 3.4, cy - 2.8), (cx + 3.6, cy - 0.6)]));
        }
        Tab::Clipboard => {
            stroke(cv, gfx::rrect(Rect::new(cx - 4.5, cy - 4.0, 9.0, 10.0), 2.0));
            stroke(cv, gfx::rrect(Rect::new(cx - 2.2, cy - 6.0, 4.4, 3.0), 1.0));
            stroke(cv, gfx::polyline(&[(cx - 2.5, cy + 0.5), (cx + 2.5, cy + 0.5)]));
            stroke(cv, gfx::polyline(&[(cx - 2.5, cy + 3.0), (cx + 2.5, cy + 3.0)]));
        }
        Tab::System => {
            for (y, knob) in [(cy - 4.5, cx - 3.0), (cy, cx + 3.0), (cy + 4.5, cx - 1.5)] {
                stroke(cv, gfx::polyline(&[(cx - 6.0, y), (cx + 6.0, y)]));
                cv.fill_circle(knob, y, 1.9, ink);
            }
        }
        Tab::Timer => {
            stroke(cv, gfx::circle(cx, cy, 6.0));
            stroke(cv, gfx::polyline(&[(cx, cy - 3.5), (cx, cy), (cx + 2.5, cy + 1.0)]));
        }
        Tab::Tasks => {
            stroke(cv, gfx::circle(cx, cy, 6.5));
            stroke(cv, gfx::polyline(&[(cx - 3.0, cy), (cx - 0.8, cy + 2.2), (cx + 3.2, cy - 2.4)]));
        }
        Tab::Agenda => {
            stroke(cv, gfx::rrect(Rect::new(cx - 6.0, cy - 5.0, 12.0, 11.0), 2.0));
            stroke(cv, gfx::polyline(&[(cx - 6.0, cy - 1.5), (cx + 6.0, cy - 1.5)]));
            stroke(cv, gfx::polyline(&[(cx - 2.5, cy - 7.0), (cx - 2.5, cy - 3.5)]));
            stroke(cv, gfx::polyline(&[(cx + 2.5, cy - 7.0), (cx + 2.5, cy - 3.5)]));
        }
        Tab::Shelf => stroke(
            cv,
            gfx::poly(&[(cx - 6.5, cy - 4.0), (cx - 2.0, cy - 4.0), (cx - 0.5, cy - 2.2), (cx + 6.5, cy - 2.2), (cx + 6.5, cy + 4.5), (cx - 6.5, cy + 4.5)]),
        ),
        Tab::Settings => {
            // A gear: eight trapezoid teeth around a body, with a hole in the middle.
            let mut pts = Vec::with_capacity(32);
            for k in 0..8 {
                let a = k as f32 * std::f32::consts::FRAC_PI_4;
                for (da, r) in [(-0.42_f32, 4.8_f32), (-0.22, 6.8), (0.22, 6.8), (0.42, 4.8)] {
                    pts.push((cx + r * (a + da).cos(), cy + r * (a + da).sin()));
                }
            }
            stroke(cv, gfx::poly(&pts));
            stroke(cv, gfx::circle(cx, cy, 2.2));
        }
    }
}

/// One icon per settings category, drawn with primitives in the accent colour, centred on `(cx, cy)`.
fn draw_cat_icon(cv: &mut Canvas, cat: settings::Cat, cx: f32, cy: f32, accent: (u8, u8, u8), a: f32) {
    use crate::settings::Cat;
    match cat {
        Cat::Look => {
            cv.fill_circle(cx, cy, 7.0, rgba(accent, a));
            cv.fill_circle(cx - 1.5, cy - 1.5, 2.4, white(0.9 * a));
        }
        Cat::General => {
            for (y, knob) in [(cy - 5.0, cx - 4.0), (cy, cx + 3.0), (cy + 5.0, cx - 1.0)] {
                cv.fill_rrect(Rect::new(cx - 7.0, y - 0.75, 14.0, 1.5), 0.75, white(0.6 * a));
                cv.fill_circle(knob, y, 2.2, rgba(accent, a));
            }
        }
        Cat::Peeks => {
            for (dx, dy) in [(-4.5, -4.5), (0.5, -4.5), (-4.5, 0.5), (0.5, 0.5)] {
                cv.fill_rrect(Rect::new(cx + dx, cy + dy, 4.0, 4.0), 1.2, rgba(accent, a));
            }
        }
        Cat::Sounds => {
            if let Some(body) = gfx::poly(&[
                (cx - 7.0, cy - 2.5),
                (cx - 3.5, cy - 2.5),
                (cx + 0.5, cy - 6.0),
                (cx + 0.5, cy + 6.0),
                (cx - 3.5, cy + 2.5),
                (cx - 7.0, cy + 2.5),
            ]) {
                cv.fill(&body, white(0.9 * a));
            }
            if let Some(wave) = gfx::arc_path(cx + 0.5, cy, 4.5, -0.9, 1.8) {
                cv.stroke(&wave, 1.6, rgba(accent, a), true);
            }
        }
        Cat::Focus => {
            cv.fill_circle(cx, cy, 7.0, rgba(accent, a));
            cv.fill_circle(cx + 3.5, cy - 2.5, 6.0, rgba((14, 16, 22), a));
        }
        Cat::Data => draw_clip_icon(cv, cx, cy, a, accent),
    }
}

/// Home page: six category cards, each with an icon tile, its title and a live one-line summary.
fn settings_home(cv: &mut Canvas, sc: &Scene, page: &settings::Page, ox: f32, a: f32) {
    let c = sc.geo.content;
    let r = Rect::new(sc.geo.search.x + ox, sc.geo.search.y, sc.geo.search.w, sc.geo.search.h);
    draw_search_box(cv, r, sc.settings_search, sc.settings_caret, "Search settings", sc.search_active, sc.accent, sc.now, a);

    if !page.search_hits.is_empty() {
        settings_search_results(cv, sc, page, ox, a);
        return;
    }
    if !sc.settings_search.is_empty() {
        let cx = c.cx() + ox;
        cv.text_centered("No matches", cx, settings::home_content(c).y + 30.0, 13.0, Weight::Semibold, WHITE, 0.6 * a);
        return;
    }

    let hc = settings::home_content(c);
    for (i, cat) in settings::Cat::ALL.iter().enumerate() {
        let mut r = settings::card_rect(hc, i);
        r.x += ox;
        let hov = matches!(sc.hover, Hit::Cat(j) if j as usize == i);
        cv.fill_rrect(r, 14.0, white((if hov { 0.13 } else { 0.07 }) * a));
        cv.clip_rect(r);
        let tile = Rect::new(r.x + 8.0, r.cy() - 14.0, 28.0, 28.0);
        cv.fill_rrect(tile, 9.0, rgba(sc.accent, (if hov { 0.28 } else { 0.16 }) * a));
        draw_cat_icon(cv, *cat, tile.cx(), tile.cy(), sc.accent, a);
        cv.text(cat.title(), r.x + 44.0, r.y + 16.0, 11.5, Weight::Semibold, WHITE, 0.95 * a);
        cv.text(&settings::summary(*cat, sc.cfg), r.x + 44.0, r.y + 30.0, 10.0, Weight::Regular, WHITE, 0.5 * a);
        cv.unclip_rect();
    }
}

/// Settings home page while a search is typed: up to `MAX_SEARCH_RESULTS` matching rows, each
/// showing its category, label and current value.
fn settings_search_results(cv: &mut Canvas, sc: &Scene, page: &settings::Page, ox: f32, a: f32) {
    let c = sc.geo.content;
    for (i, hit) in page.search_hits.iter().take(settings::MAX_SEARCH_RESULTS).enumerate() {
        let mut r = settings::search_result_rect(c, i);
        r.x += ox;
        let hov = matches!(sc.hover, Hit::SearchResult(j) if j == i);
        cv.fill_rrect(r, 10.0, white((if hov { 0.11 } else { 0.0 }) * a));
        let row = settings::row(hit.id);
        cv.text(row.label, r.x + 4.0, r.y + 12.0, 11.5, Weight::Semibold, WHITE, 0.92 * a);
        cv.text(hit.cat.title(), r.x + 4.0, r.y + 24.0, 9.5, Weight::Regular, WHITE, 0.45 * a);
        let val = settings::row_summary(hit.id, sc.cfg);
        if !val.is_empty() {
            let w = cv.fit(&val, 10.0, Weight::Regular, 90.0);
            let tw = cv.text_width(&w, 10.0, Weight::Regular);
            cv.text(&w, r.right() - 4.0 - tw, r.y + 24.0, 10.0, Weight::Regular, WHITE, 0.45 * a);
        }
    }
}

/// Peeks: every switch as a compact chip in a 3-column grid.
fn settings_grid(cv: &mut Canvas, sc: &Scene, page: &settings::Page, ox: f32, a: f32) {
    let c = sc.geo.content;
    let view = settings::View { cfg: sc.cfg, autostart: sc.autostart };
    for (i, &id) in page.rows.as_slice().iter().enumerate() {
        let mut r = settings::grid_rect(c, i);
        r.x += ox;
        let on = settings::toggle_on(id, &view);
        let hov = matches!(sc.hover, Hit::Set(j, _) if j == i);
        if on {
            cv.fill_rrect(r, 9.0, rgba(sc.accent, (if hov { 0.30 } else { 0.20 }) * a));
        } else {
            cv.fill_rrect(r, 9.0, white((if hov { 0.12 } else { 0.07 }) * a));
        }
        cv.text(settings::grid_label(id), r.x + 9.0, r.cy() + 4.0, 11.5, Weight::Regular, WHITE, (if on { 1.0 } else { 0.6 }) * a);
        let (dx, dy) = (r.right() - 14.0, r.cy());
        if on {
            cv.fill_circle(dx, dy, 6.0, rgba(sc.accent, 0.22 * a));
            cv.fill_circle(dx, dy, 3.5, rgba(sc.accent, a));
        } else {
            cv.fill_circle(dx, dy, 3.5, white(0.22 * a));
        }
    }
}

/// A problem reported in a settings row.
const NOTE_RED: (u8, u8, u8) = (255, 120, 110);

/// A category page: its rows, one per line (scrolls when there are more than four).
fn settings_list(cv: &mut Canvas, sc: &Scene, page: &settings::Page, ox: f32, a: f32) {
    let g = sc.geo;
    let c = g.content;
    let view = settings::View { cfg: sc.cfg, autostart: sc.autostart };
    let right = settings_ctl_right(c) + ox;

    cv.clip_rect(Rect::new(c.x - 8.0, c.y, c.w + 16.0, c.h));
    let first = sc.sscroll.floor().max(0.0) as usize;
    let last = (first + VISIBLE_ROWS + 1).min(page.rows.len());
    for i in first..last {
        let row = settings::row(page.rows.as_slice()[i]);
        let y = c.y + (i as f32 - sc.sscroll) * ROW_H;
        let hov_row = matches!(sc.hover, Hit::Set(j, _) if j == i);
        if hov_row && row.ctl == Ctl::Toggle {
            cv.fill_rrect(Rect::new(c.x + ox, y + 2.0, c.w, ROW_H - 4.0), 9.0, white(0.06 * a));
        }
        match sc.row_note.filter(|(id, _)| *id == row.id) {
            Some((_, note)) => cv.text(note, c.x + ox + 8.0, y + 18.5, 12.5, Weight::Semibold, NOTE_RED, a),
            None => cv.text(row.label, c.x + ox + 8.0, y + 18.5, 12.5, Weight::Regular, WHITE, 0.88 * a),
        };

        let (rects, n) = settings::sub_rects_with(row.ctl, page.chips_for(row.ctl), right, y);
        let hov_sub = |k: usize| matches!(sc.hover, Hit::Set(j, s) if j == i && s as usize == k);
        match row.ctl {
            Ctl::Toggle => {
                let on = settings::toggle_on(row.id, &view);
                let r = rects[0];
                let track = Rect::new(r.x + 1.0, r.y + 1.0, 34.0, 18.0);
                if on {
                    cv.fill_rrect(track, 9.0, rgba(sc.accent, a));
                } else {
                    cv.fill_rrect(track, 9.0, white((if hov_row { 0.24 } else { 0.16 }) * a));
                }
                let kx = if on { track.right() - 9.0 } else { track.x + 9.0 };
                cv.fill_circle(kx, track.cy(), 7.0, white(a));
            }
            Ctl::Seg(labels) => {
                let sel = settings::seg_selected(row.id, sc.cfg);
                let whole = Rect::new(rects[0].x, rects[0].y, rects[n - 1].right() - rects[0].x, rects[0].h);
                cv.fill_rrect(whole, 10.0, white(0.08 * a));
                for k in 0..n {
                    let r = rects[k];
                    let is_sel = sel == Some(k);
                    if is_sel {
                        cv.fill_rrect(r.inflate(-2.0), 8.0, white(0.20 * a));
                    }
                    let al = if is_sel { 1.0 } else if hov_sub(k) { 0.85 } else { 0.5 };
                    cv.text_centered(labels[k], r.cx(), r.y + 14.5, 11.5, Weight::Semibold, WHITE, al * a);
                }
            }
            Ctl::Displays => {
                let sel = settings::display_selected(sc.cfg);
                let whole = Rect::new(rects[0].x, rects[0].y, rects[n - 1].right() - rects[0].x, rects[0].h);
                cv.fill_rrect(whole, 10.0, white(0.08 * a));
                for k in 0..n {
                    let r = rects[k];
                    let is_sel = sel == Some(k);
                    if is_sel {
                        cv.fill_rrect(r.inflate(-2.0), 8.0, white(0.20 * a));
                    }
                    let al = if is_sel { 1.0 } else if hov_sub(k) { 0.85 } else { 0.5 };
                    cv.text_centered(settings::display_label(k, n), r.cx(), r.y + 14.5, 11.0, Weight::Semibold, WHITE, al * a);
                }
            }
            Ctl::Calendars => {
                if n > 0 {
                    let whole = Rect::new(rects[0].x, rects[0].y, rects[n - 1].right() - rects[0].x, rects[0].h);
                    cv.fill_rrect(whole, 10.0, white(0.08 * a));
                }
                for k in 0..n {
                    let r = rects[k];
                    let on = settings::chip_on(row.id, sc.cfg, k);
                    if on {
                        cv.fill_rrect(r.inflate(-2.0), 8.0, rgba(sc.accent, 0.85 * a));
                    } else if hov_sub(k) {
                        cv.fill_rrect(r.inflate(-2.0), 8.0, white(0.10 * a));
                    }
                    let al = if on {
                        1.0
                    } else if hov_sub(k) {
                        0.85
                    } else {
                        0.5
                    };
                    let name = sc.cfg.google_calendar_list.get(k).map_or("", |(_, name)| name.as_str());
                    let shown = cv.fit(name, 11.0, Weight::Semibold, r.w - 8.0);
                    cv.text_centered(&shown, r.cx(), r.y + 14.5, 11.0, Weight::Semibold, WHITE, al * a);
                }
            }
            Ctl::Chips(labels) => {
                let whole = Rect::new(rects[0].x, rects[0].y, rects[n - 1].right() - rects[0].x, rects[0].h);
                cv.fill_rrect(whole, 10.0, white(0.08 * a));
                for k in 0..n {
                    let r = rects[k];
                    let on = settings::chip_on(row.id, sc.cfg, k);
                    if on {
                        cv.fill_rrect(r.inflate(-2.0), 8.0, rgba(sc.accent, 0.85 * a));
                    } else if hov_sub(k) {
                        cv.fill_rrect(r.inflate(-2.0), 8.0, white(0.10 * a));
                    }
                    let al = if on {
                        1.0
                    } else if hov_sub(k) {
                        0.85
                    } else {
                        0.5
                    };
                    cv.text_centered(labels[k], r.cx(), r.y + 14.5, 11.0, Weight::Semibold, WHITE, al * a);
                }
            }
            Ctl::Swatch => {
                let sel = settings::swatch_selected(sc.cfg);
                for k in 0..n {
                    let r = rects[k];
                    let (cx, cy) = (r.cx(), r.cy());
                    if k == 0 {
                        if let Some(ring) = gfx::circle(cx, cy, 5.5) {
                            cv.stroke(&ring, 1.4, white(0.6 * a), false);
                        }
                        cv.text_centered("A", cx, cy + 3.2, 8.5, Weight::Semibold, WHITE, 0.7 * a);
                    } else {
                        let col = settings::ACCENTS[k - 1];
                        cv.fill_circle(cx, cy, if hov_sub(k) { 7.2 } else { 6.5 }, rgba(col, a));
                    }
                    if sel == Some(k) {
                        if let Some(ring) = gfx::circle(cx, cy, 9.0) {
                            cv.stroke(&ring, 1.5, white(0.9 * a), false);
                        }
                    }
                }
            }
            Ctl::Step => {
                for k in 0..2 {
                    let r = rects[k];
                    cv.fill_rrect(r, 10.0, white((if hov_sub(k) { 0.20 } else { 0.10 }) * a));
                    cv.fill_rrect(Rect::new(r.cx() - 4.0, r.cy() - 0.8, 8.0, 1.6), 0.8, white(a));
                    if k == 1 {
                        cv.fill_rrect(Rect::new(r.cx() - 0.8, r.cy() - 4.0, 1.6, 8.0), 0.8, white(a));
                    }
                }
                let mid = (rects[0].right() + rects[1].x) * 0.5;
                cv.text_centered(&settings::step_text(row.id, sc.cfg), mid, rects[0].y + 14.5, 12.0, Weight::Semibold, WHITE, a);
            }
            Ctl::Buttons(labels) => {
                for k in 0..n {
                    let r = rects[k];
                    cv.fill_rrect(r, 10.0, white((if hov_sub(k) { 0.20 } else { 0.10 }) * a));
                    cv.text_centered(labels[k], r.cx(), r.y + 14.5, 11.5, Weight::Semibold, WHITE, 0.9 * a);
                }
            }
            Ctl::Text => {
                let r = rects[0];
                let editing = sc.edit_row == Some(row.id);
                cv.fill_rrect(
                    r,
                    9.0,
                    if editing { rgba(sc.accent, 0.16 * a) } else { white((if hov_row { 0.12 } else { 0.07 }) * a) },
                );
                let stored = settings::text_value(row.id, sc.cfg);
                let raw = if editing { sc.edit_text } else { stored.as_str() };
                let empty = raw.is_empty();
                let shown = cv.fit(if empty { settings::text_hint(row.id) } else { raw }, 10.5, Weight::Regular, r.w - 12.0);
                cv.text(
                    &shown,
                    r.x + 6.0,
                    r.y + 14.0,
                    10.5,
                    Weight::Regular,
                    if editing { sc.accent } else { WHITE },
                    (if empty { 0.38 } else { 0.9 }) * a,
                );
                if editing {
                    let w = cv.text_width(&shown, 10.5, Weight::Regular);
                    let cx = r.x + 6.0 + w + 1.5;
                    cv.fill_rrect(Rect::new(cx.min(r.right() - 4.0), r.y + 4.0, 1.2, r.h - 8.0), 0.6, rgba(sc.accent, a));
                }
            }
        }
    }
    cv.unclip_rect();
    scroll_thumb(cv, c, page.rows.len(), VISIBLE_ROWS, sc.sscroll, ox, a);
}


// -------------------------------------------------------------------- icons
fn tri(cv: &mut Canvas, pts: &[(f32, f32)], col: Color) {
    if let Some(p) = gfx::poly(pts) {
        cv.fill(&p, col);
    }
}

fn draw_next(cv: &mut Canvas, cx: f32, cy: f32, s: f32, col: Color) {
    tri(cv, &[(cx - 0.62 * s, cy - 0.5 * s), (cx + 0.2 * s, cy), (cx - 0.62 * s, cy + 0.5 * s)], col);
    cv.fill_rrect(Rect::new(cx + 0.32 * s, cy - 0.5 * s, 0.2 * s, s), 0.08 * s, col);
}

fn draw_prev(cv: &mut Canvas, cx: f32, cy: f32, s: f32, col: Color) {
    tri(cv, &[(cx + 0.62 * s, cy - 0.5 * s), (cx - 0.2 * s, cy), (cx + 0.62 * s, cy + 0.5 * s)], col);
    cv.fill_rrect(Rect::new(cx - 0.52 * s, cy - 0.5 * s, 0.2 * s, s), 0.08 * s, col);
}

/// Shows the *action*: a pause glyph while playing, a play triangle while paused.
fn draw_play_pause(cv: &mut Canvas, cx: f32, cy: f32, s: f32, playing: bool, col: Color) {
    if playing {
        cv.fill_rrect(Rect::new(cx - 0.5 * s, cy - 0.5 * s, 0.3 * s, s), 0.1 * s, col);
        cv.fill_rrect(Rect::new(cx + 0.2 * s, cy - 0.5 * s, 0.3 * s, s), 0.1 * s, col);
    } else {
        tri(cv, &[(cx - 0.4 * s, cy - 0.58 * s), (cx + 0.62 * s, cy), (cx - 0.4 * s, cy + 0.58 * s)], col);
    }
}

fn draw_note(cv: &mut Canvas, cx: f32, cy: f32, s: f32, a: f32) {
    cv.fill_circle(cx - 4.5 * s, cy + 9.0 * s, 5.0 * s, white(a));
    cv.fill_rrect(Rect::new(cx - 0.4 * s, cy - 13.0 * s, 2.6 * s, 22.0 * s), 1.2 * s, white(a));
    tri(
        cv,
        &[(cx + 2.2 * s, cy - 13.0 * s), (cx + 11.0 * s, cy - 8.0 * s), (cx + 11.0 * s, cy - 2.5 * s), (cx + 2.2 * s, cy - 6.5 * s)],
        white(a),
    );
}

fn draw_clip_icon(cv: &mut Canvas, cx: f32, cy: f32, a: f32, accent: (u8, u8, u8)) {
    cv.fill_rrect(Rect::new(cx - 7.0, cy - 8.5, 14.0, 17.0), 3.0, white(0.92 * a));
    cv.fill_rrect(Rect::new(cx - 3.5, cy - 10.5, 7.0, 4.5), 1.8, rgba(accent, a));
    for k in 0..3 {
        cv.fill_rrect(Rect::new(cx - 4.0, cy - 2.5 + k as f32 * 4.2, 8.0, 1.5), 0.7, rgba((0, 0, 0), 0.55 * a));
    }
}

/// Thumbtack: lit with the accent colour while the island is pinned open.
/// The first-run setup: a title, the current step's controls and the Back / Next row.
fn draw_setup(cv: &mut Canvas, sc: &Scene, s: &SetupScene, a: f32) {
    let c = sc.geo.content;
    let st = s.state;
    cv.text(st.title(), c.x + 14.0, c.y + 16.0, 14.0, Weight::Semibold, WHITE, a);
    let hint = format!("Setup \u{b7} {} / {}", st.step + 1, setup::STEPS.len());
    let w = cv.text_width(&hint, 10.5, Weight::Regular);
    cv.text(&hint, c.right() - 14.0 - w, c.y + 16.0, 10.5, Weight::Regular, WHITE, 0.4 * a);

    let buttons = st.buttons(sc.cfg, c);
    for b in &buttons {
        let hov = s.hover == Some(b.act) && b.enabled;
        let (fill, text) = if b.on && !matches!(b.act, setup::Act::Next | setup::Act::Finish) {
            (rgba(sc.accent, if hov { 0.42 } else { 0.30 }), WHITE)
        } else if matches!(b.act, setup::Act::Next | setup::Act::Finish) {
            (rgba(sc.accent, if hov { 0.95 } else { 0.80 }), WHITE)
        } else {
            (white(if hov { 0.17 } else { 0.09 }), WHITE)
        };
        let k = if b.enabled { 1.0 } else { 0.35 };
        cv.fill_rrect(b.rect, (b.rect.h * 0.5).min(12.0), scale_alpha(fill, k * a));
        let shown = cv.fit(&b.label, 11.5, Weight::Semibold, b.rect.w - 8.0);
        cv.text_centered(&shown, b.rect.cx(), b.rect.cy() + 4.2, 11.5, Weight::Semibold, text, k * a);
    }

    let lines = st.status(sc.cfg);
    match st.current() {
        Step::Size => {
            for (col, (label, value)) in [("Island size", sc.cfg.ui_scale), ("Text size", sc.cfg.text_scale)].into_iter().enumerate() {
                let cx = c.x + c.w * (0.25 + 0.5 * col as f32);
                cv.text_centered(label, cx, c.y + 46.0, 11.0, Weight::Regular, WHITE, 0.55 * a);
                cv.text_centered(&format!("{value}%"), cx, c.y + 72.0, 13.0, Weight::Semibold, WHITE, a);
            }
        }
        Step::Location => {
            let t = cv.fit(&lines[0], 11.0, Weight::Regular, c.w - 28.0);
            cv.text(&t, c.x + 14.0, c.y + 82.0, 11.0, Weight::Regular, WHITE, 0.55 * a);
        }
        Step::Google => {
            for (i, l) in lines.iter().enumerate() {
                let t = cv.fit(l, 10.5, Weight::Regular, c.w - 28.0);
                cv.text(&t, c.x + 14.0, c.y + 72.0 + 11.0 * i as f32, 10.5, Weight::Regular, WHITE, (0.6 - 0.1 * i as f32) * a);
            }
        }
        Step::Peeks => {
            cv.text("Quick notices that slide out of the island", c.x + 14.0, c.y + 82.0, 10.5, Weight::Regular, WHITE, 0.45 * a);
        }
        Step::Done => {
            cv.text_centered("You're ready to go", c.cx(), c.y + 50.0, 14.0, Weight::Semibold, WHITE, a);
            for l in &lines {
                cv.text_centered(l, c.cx(), c.y + 68.0, 11.0, Weight::Regular, WHITE, 0.5 * a);
            }
        }
    }
}

fn scale_alpha(c: Color, k: f32) -> Color {
    Color::from_rgba(c.red(), c.green(), c.blue(), (c.alpha() * k).clamp(0.0, 1.0)).unwrap_or(c)
}

fn draw_pin(cv: &mut Canvas, r: Rect, on: bool, hover: bool, accent: (u8, u8, u8), a: f32) {
    let (cx, cy) = (r.cx(), r.cy());
    if hover {
        cv.fill_circle(cx, cy, 12.0, white(0.10 * a));
    }
    let (col, al) = if on { (accent, 1.0) } else { (WHITE, if hover { 0.85 } else { 0.5 }) };
    cv.fill_circle(cx, cy - 2.5, 3.6, rgba(col, al * a));
    cv.fill_rrect(Rect::new(cx - 0.8, cy + 0.5, 1.6, 7.0), 0.8, rgba(col, al * a));
}
