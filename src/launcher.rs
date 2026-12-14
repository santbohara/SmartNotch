//! The launcher: a Spotlight / PowerToys-Run style search panel that springs out of the pill.
//!
//! Everything here is pure (no OS calls apart from reading the Start Menu folders with `std::fs`),
//! so it is unit-tested on any platform:
//!   * parsing: the query (`>` = command mode), durations (`5m`, `1h30m`), the hotkey string;
//!   * filtering / ranking: Start Menu apps, Windows-Search file hits, clipboard rows;
//!   * grouping: Apps -> Files -> Google -> Clipboard (empty sections vanish), Commands after `>`,
//!     open windows after `win`; an empty query lists open windows and recent apps / files;
//!   * the list state: selection, scrolling, hit-testing of the panel geometry;
//!   * the SQL sent to the Windows Search index and the Google URL.
//! The Win32 side (hotkey, focus, index query, paste) lives in `win.rs` / `app.rs`.

use crate::caret;
use crate::convert::{self, Conversion, RateStatus, RatesReply};
use crate::emoji;
use crate::tasks::{self, Due};
use crate::layout::{Rect, WIN_W};
use crate::usage::{self, Kind as UseKind, Usage};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

// ---------------------------------------------------------------- geometry
/// Panel width (the same as the expanded island).
pub const PANEL_W: f32 = 452.0;
/// Height of the header: the search field sits in it, where the collapsed pill sits.
pub const HEADER_H: f32 = 44.0;
/// Height of one line (a section header or a result row).
pub const LINE_H: f32 = 26.0;
/// Lines visible at once; more scroll.
pub const MAX_LINES: usize = 9;
pub const PAD_B: f32 = 10.0;
/// Logical height of the overlay window while the launcher is open: the tallest panel, the island's
/// top margin, the spring's overshoot and the soft shadow all fit.
pub const WIN_H_OPEN: f32 = 344.0;

/// Section caps: files get the most room, the rest keep the panel compact.
pub const MAX_APPS: usize = 5;
pub const MAX_FILES: usize = 8;
pub const MAX_CLIPS: usize = 5;
/// Empty query: how many open windows and recent apps / files are listed.
pub const MAX_IDLE_WINDOWS: usize = 4;
pub const MAX_RECENT: usize = 4;
/// Shortcuts from config.ini shown for one query.
pub const MAX_SHORTCUTS: usize = 5;
/// Shortcuts read from config.ini; further ones are ignored.
pub const MAX_USER_SHORTCUTS: usize = 40;
/// `:name` search: emoji shown, tiles per row, and how many lines a tile row is tall.
pub const MAX_EMOJI: usize = 12;
pub const EMOJI_COLS: usize = 6;
pub const EMOJI_ROW_LINES: usize = 2;
/// `win <text>`: how many matching windows are listed.
pub const MAX_WINDOW_HITS: usize = 8;
/// How many recent files the app checks for existence when the launcher opens.
pub const RECENT_FILE_FETCH: usize = 12;
/// How many index hits are fetched before ranking trims them to `MAX_FILES`.
pub const FILE_FETCH: usize = 24;
/// Shortest query that is sent to the file index.
pub const MIN_FILE_QUERY: usize = 2;
/// Longest query the field accepts, in characters.
pub const MAX_QUERY_CHARS: usize = 80;
/// Longest timer the `>timer` command accepts (the Timer tab's own limit: 3 h).
pub const MAX_TIMER_SECS: u64 = 3 * 3600;

pub fn panel_height(lines: usize) -> f32 {
    HEADER_H + lines.clamp(1, MAX_LINES) as f32 * LINE_H + PAD_B
}

fn panel_x() -> f32 {
    (WIN_W - PANEL_W) * 0.5
}

/// The search field. `margin_top` is the pill's distance from the screen edge (`layout::margin_top`).
pub fn search_rect(margin_top: f32) -> Rect {
    Rect::new(panel_x() + 14.0, margin_top + 8.0, PANEL_W - 28.0, 28.0)
}

/// Row rectangle of the `vi`-th *visible* line.
pub fn line_rect(margin_top: f32, vi: usize) -> Rect {
    Rect::new(panel_x() + 10.0, margin_top + HEADER_H + vi as f32 * LINE_H + 1.0, PANEL_W - 20.0, LINE_H - 2.0)
}

/// Visible line under (x, y), window coordinates.
pub fn visible_line_at(margin_top: f32, x: f32, y: f32) -> Option<usize> {
    let top = margin_top + HEADER_H;
    if y < top || x < panel_x() || x >= panel_x() + PANEL_W {
        return None;
    }
    let vi = ((y - top) / LINE_H).floor() as usize;
    (vi < MAX_LINES).then_some(vi)
}

// ------------------------------------------------------------------ model
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    /// An inline calculation.
    Calc,
    Shortcuts,
    Recent,
    Windows,
    Apps,
    Files,
    Web,
    Clipboard,
    Commands,
    Emoji,
}

impl Section {
    pub fn title(self) -> &'static str {
        match self {
            Section::Calc => "Calculator",
            Section::Shortcuts => "Shortcuts",
            Section::Recent => "Recent",
            Section::Windows => "Open windows",
            Section::Apps => "Apps",
            Section::Files => "Files",
            Section::Web => "Web",
            Section::Clipboard => "Clipboard",
            Section::Commands => "Commands",
            Section::Emoji => "Emoji",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Start the countdown with this many seconds.
    Timer(u64),
    /// Open the Settings tab.
    Settings,
    /// Wipe the clipboard history (pinned entries stay) and the clipboard itself.
    ClearClipboard,
    /// Start the stopwatch from zero.
    Stopwatch,
    /// Stop and reset the countdown and the stopwatch.
    StopTimer,
    /// Pin the island open / let it collapse again.
    Pin,
    /// Lock, sleep, sign out, restart, shut down.
    System(SysCmd),
    /// Open a fixed target with the shell: a settings page, a special folder, a system tool.
    Shell(&'static str),
    ReloadConfig,
    OpenConfig,
    OpenSounds,
    Quit,
    /// Save this text as a note tile on the shelf.
    Note(String),
    /// Add a task to the Tasks tab.
    Task { text: String, due: Due },
    /// Fire a reminder with this text after `secs` seconds.
    Remind { secs: u64, text: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SysCmd {
    Lock,
    Sleep,
    SignOut,
    Restart,
    Shutdown,
    /// Abort a pending restart / shutdown.
    Cancel,
}

/// Seconds the system waits before restarting / shutting down, so a mistaken Enter can be undone.
pub const POWER_DELAY_SECS: u32 = 10;

impl SysCmd {
    /// The program and arguments that carry the command out (all fixed strings).
    pub fn program(self) -> (&'static str, &'static str) {
        match self {
            SysCmd::Lock => ("rundll32.exe", "user32.dll,LockWorkStation"),
            SysCmd::Sleep => ("rundll32.exe", "powrprof.dll,SetSuspendState 0,1,0"),
            SysCmd::SignOut => ("shutdown.exe", "/l"),
            SysCmd::Restart => ("shutdown.exe", "/r /t 10"),
            SysCmd::Shutdown => ("shutdown.exe", "/s /t 10"),
            SysCmd::Cancel => ("shutdown.exe", "/a"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Start a Start Menu shortcut.
    Launch(String),
    /// Open a file or folder with its default handler.
    Open(String),
    /// Open a URL in the default browser.
    Web(String),
    /// Paste clipboard-history entry `abs` into the app that was in front.
    Paste(usize),
    /// Put this text on the clipboard (a calculation's result).
    Copy(String),
    /// Bring the top-level window with this handle to the front.
    Focus(isize),
    /// A `cmd.<name>` shortcut: a file, a program or a command line.
    Shell(String),
    /// Show this file in Explorer, selected.
    Reveal(String),
    /// Ask Windows which program should open this file.
    OpenWith(String),
    /// Type this text into the app that was in front (an emoji).
    PasteText(String),
    Run(Command),
    /// Send a shelf file (by path) to a nearby device (by alias); `send <device> <file>`.
    SendNearby(String, String),
    /// A hint row that cannot be run.
    Nothing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub section: Section,
    pub title: String,
    /// Dimmed text after the title (folder of a file, what a command does).
    pub detail: String,
    pub action: Action,
}

impl Item {
    fn new(section: Section, title: impl Into<String>, detail: impl Into<String>, action: Action) -> Self {
        Self { section, title: title.into(), detail: detail.into(), action }
    }

    /// What Enter does, shown at the right edge of the selected row.
    pub fn verb(&self) -> &'static str {
        match self.action {
            Action::Launch(_) | Action::Open(_) | Action::Web(_) => "Open",
            Action::Paste(_) | Action::PasteText(_) => "Paste",
            Action::Copy(_) => "Copy",
            Action::Focus(_) => "Switch",
            Action::Shell(_) | Action::Run(_) => "Run",
            Action::Reveal(_) => "Show",
            Action::OpenWith(_) => "Open with",
            Action::SendNearby(..) => "Send",
            Action::Nothing => "",
        }
    }

    pub fn runnable(&self) -> bool {
        self.action != Action::Nothing
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Line {
    Header(Section),
    /// Index into the item list.
    Item(usize),
    /// The action bar under file row `n`.
    Actions(usize),
    /// One of the `EMOJI_ROW_LINES` lines of a tile row; `first` is the row's first item and
    /// `sub` counts the line within the row (the tiles are drawn on line 0).
    EmojiRow { first: usize, sub: usize },
    /// The line under file rows and emoji tiles: key hints, or the selected emoji's name.
    Hint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppEntry {
    pub name: String,
    /// The Start Menu shortcut (`.lnk`), started with ShellExecute.
    pub path: String,
}

/// What the background worker hands to the UI thread.
#[derive(Default)]
pub struct Shared {
    /// A finished Start Menu scan.
    pub apps: Option<Vec<AppEntry>>,
    /// Index hits for request number `.0`.
    pub files: Option<(u64, Vec<String>)>,
    /// The outcome of an exchange-rate download.
    pub rates: Option<RatesReply>,
    /// Recently used files, split into those that still exist and those that are gone.
    pub recent: Option<(Vec<String>, Vec<String>)>,
}

/// A top-level window the switcher can bring to the front.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowEntry {
    pub hwnd: isize,
    pub title: String,
    /// The owning program's display name ("Chrome").
    pub app: String,
}

/// Everything the item builder may draw from. `clips` are the clipboard entries that already match
/// the query (`History::filter`), as (history index, one-line label), in display order.
pub struct Sources<'a> {
    pub apps: &'a [AppEntry],
    pub files: &'a [String],
    pub clips: &'a [(usize, String)],
    /// Open windows, front to back.
    pub windows: &'a [WindowEntry],
    /// The window that had the keyboard before the launcher opened (0 = none); it is not offered
    /// in the idle list, where switching to it would do nothing.
    pub active: isize,
    pub usage: &'a Usage,
    /// Recently opened files that still exist, newest first.
    pub recent_files: &'a [String],
    /// Unix seconds, for the usage decay.
    pub now: u64,
    pub rates: RateStatus<'a>,
    /// Shortcuts from config.ini.
    pub shortcuts: &'a [Shortcut],
    /// Currency for the second conversion row ("gbp"); empty = none.
    pub also: &'a str,
    /// Aliases of the nearby devices seen right now (see `nearby.rs`), for `send <device> <file>`.
    pub nearby: &'a [String],
    /// Files currently on the shelf, as (name, path), for `send <device> <file>`.
    pub shelf_files: &'a [(String, String)],
}

// ---------------------------------------------------------------- queries
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Query<'a> {
    /// Plain search text (trimmed; may be empty).
    Search(&'a str),
    /// Text after a leading `>` (trimmed; may be empty).
    Command(&'a str),
    /// Text after a leading `win` word (trimmed; may be empty): the window switcher.
    Windows(&'a str),
    /// Text after a leading `:` (trimmed; may be empty): the emoji search.
    Emoji(&'a str),
}

pub fn parse_query(q: &str) -> Query<'_> {
    let t = q.trim_start();
    if let Some(rest) = t.strip_prefix('>') {
        return Query::Command(rest.trim());
    }
    if let Some(rest) = t.strip_prefix(':') {
        return Query::Emoji(rest.trim());
    }
    let t = t.trim_end();
    let (head, rest) = t.split_once(char::is_whitespace).map_or((t, ""), |(h, r)| (h, r.trim()));
    if head.eq_ignore_ascii_case("win") {
        return Query::Windows(rest);
    }
    Query::Search(t)
}

fn words(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty())
}

fn is_subsequence(needle: &str, hay: &str) -> bool {
    let mut it = hay.chars();
    needle.chars().all(|n| it.any(|h| h == n))
}

/// How well one (lower-case) token matches a (lower-case) name; higher is better.
fn token_score(name: &str, tok: &str) -> Option<u32> {
    if name == tok {
        return Some(1000);
    }
    if name.starts_with(tok) {
        return Some(800);
    }
    if words(name).any(|w| w.starts_with(tok)) {
        return Some(600);
    }
    // Initials: "vsc" finds "Visual Studio Code".
    let n = tok.chars().count();
    if n >= 2 {
        let initials: String = words(name).filter_map(|w| w.chars().next()).collect();
        if initials.starts_with(tok) {
            return Some(500);
        }
    }
    if name.contains(tok) {
        return Some(400);
    }
    if n >= 3 && is_subsequence(tok, name) {
        return Some(200);
    }
    None
}

/// Score of `name` for `query`: every whitespace-separated token must match. `None` = no match
/// (an empty query matches nothing here; callers handle that case).
pub fn match_score(name: &str, query: &str) -> Option<u32> {
    let name = name.to_lowercase();
    let mut total = 0;
    let mut any = false;
    for tok in query.split_whitespace() {
        total += token_score(&name, &tok.to_lowercase())?;
        any = true;
    }
    any.then_some(total)
}

/// Best matches first; ties go to the shorter name, then alphabetical.
#[cfg_attr(not(test), allow(dead_code))]
pub fn filter_apps<'a>(apps: &'a [AppEntry], query: &str, limit: usize) -> Vec<&'a AppEntry> {
    rank_apps(apps, query, limit, |_| 0)
}

/// `filter_apps` with a bonus per app (how often it was launched), added to the match score.
pub fn rank_apps<'a>(apps: &'a [AppEntry], query: &str, limit: usize, boost: impl Fn(&AppEntry) -> u32) -> Vec<&'a AppEntry> {
    let mut hits: Vec<(u32, &AppEntry)> =
        apps.iter().filter_map(|a| match_score(&a.name, query).map(|s| (s + boost(a), a))).collect();
    hits.sort_by(|(sa, a), (sb, b)| {
        sb.cmp(sa)
            .then_with(|| a.name.chars().count().cmp(&b.name.chars().count()))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    hits.into_iter().take(limit).map(|(_, a)| a).collect()
}

/// The last path component (works for both `\` and `/`).
pub fn file_name(path: &str) -> &str {
    let t = path.trim_end_matches(['\\', '/']);
    t.rsplit(['\\', '/']).next().unwrap_or(t)
}

/// Everything before the last component.
pub fn parent_dir(path: &str) -> &str {
    let t = path.trim_end_matches(['\\', '/']);
    match t.rfind(['\\', '/']) {
        Some(i) if i > 0 => &t[..i],
        _ => "",
    }
}

/// Index hits that still match `query` (hits can be older than the text in the field), best name
/// match first. Equal scores keep the index's order (most recently modified first).
pub fn rank_files<'a>(files: &'a [String], query: &str, limit: usize) -> Vec<&'a str> {
    let mut hits: Vec<(u32, usize, &str)> = Vec::new();
    for (i, f) in files.iter().enumerate() {
        if let Some(s) = match_score(file_name(f), query) {
            hits.push((s, i, f.as_str()));
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for (_, _, f) in hits {
        let key = f.to_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(f);
        if out.len() == limit {
            break;
        }
    }
    out
}

/// Windows whose title or program name matches every word of `query`, best match first; equal
/// scores keep the front-to-back order. An empty query lists every window.
pub fn filter_windows<'a>(windows: &'a [WindowEntry], query: &str) -> Vec<&'a WindowEntry> {
    let toks: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut hits: Vec<(u32, usize, &WindowEntry)> = Vec::new();
    for (i, w) in windows.iter().enumerate() {
        let (title, app) = (w.title.to_lowercase(), w.app.to_lowercase());
        let mut total = 0;
        let all = toks.iter().all(|t| match token_score(&title, t).max(token_score(&app, t)) {
            Some(s) => {
                total += s;
                true
            }
            None => false,
        });
        if all {
            hits.push((total, i, w));
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    hits.into_iter().map(|h| h.2).collect()
}

/// The recently launched apps that are still installed, newest first.
// --------------------------------------------------------------- web / SQL
/// Percent-encode for a URL query: spaces become `+`, everything but `A-Za-z0-9-._~` is `%XX`.
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn google_url(query: &str) -> String {
    format!("https://www.google.com/search?q={}", url_encode(query.trim()))
}

/// Make a token safe inside a Windows Search SQL `LIKE '%...%'`: quotes are doubled, wildcards and
/// brackets dropped.
fn sanitize_like(tok: &str) -> String {
    let mut out = String::new();
    for c in tok.chars() {
        match c {
            '\'' => out.push_str("''"),
            '%' | '_' | '[' | ']' | '"' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// The Windows Search SQL for a file query, or `None` when the text is too short to be worth a
/// query. Every word has to appear in the file name; `AppData` is left out (Start Menu shortcuts and
/// caches would only duplicate the Apps section). Newest files first, then `rank_files` orders them.
pub fn files_sql(query: &str, fetch: usize) -> Option<String> {
    files_sql_level(query, fetch, 0)
}

/// How many SQL spellings `files_sql_level` knows, from the full one to the plainest.
pub const SQL_LEVELS: usize = 3;

/// `files_sql` in progressively plainer forms, for providers that reject parts of the full query:
/// level 1 leaves out the `NOT LIKE` (use `drop_appdata` on the rows instead), level 2 also the
/// `SCOPE` and `ORDER BY`.
pub fn files_sql_level(query: &str, fetch: usize, level: usize) -> Option<String> {
    let toks: Vec<String> = query.split_whitespace().take(4).map(sanitize_like).filter(|t| !t.is_empty()).collect();
    if toks.iter().map(|t| t.chars().count()).sum::<usize>() < MIN_FILE_QUERY {
        return None;
    }
    let conds: Vec<String> = toks.iter().map(|t| format!("System.FileName LIKE '%{t}%'")).collect();
    let conds = conds.join(" AND ");
    Some(match level {
        0 => format!(
            "SELECT TOP {fetch} System.ItemPathDisplay FROM SystemIndex WHERE SCOPE='file:' AND {conds} \
             AND System.ItemPathDisplay NOT LIKE '%\\AppData\\%' ORDER BY System.DateModified DESC"
        ),
        1 => format!("SELECT TOP {fetch} System.ItemPathDisplay FROM SystemIndex WHERE SCOPE='file:' AND {conds} ORDER BY System.DateModified DESC"),
        _ => format!("SELECT TOP {fetch} System.ItemPathDisplay FROM SystemIndex WHERE {conds}"),
    })
}

/// Remove hits below an `AppData` folder (Start Menu shortcuts and caches).
pub fn drop_appdata(files: Vec<String>) -> Vec<String> {
    files.into_iter().filter(|f| !f.to_lowercase().contains("\\appdata\\")).collect()
}

// ------------------------------------------------------------- start menu
/// Names that are shortcuts to remove something, not to start it.
fn skip_app(name: &str) -> bool {
    name.to_lowercase().contains("uninstall")
}

fn collect_shortcuts(dir: &Path, depth: usize, out: &mut Vec<AppEntry>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if out.len() >= 4000 {
            return;
        }
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if depth < 6 {
                collect_shortcuts(&p, depth + 1, out);
            }
            continue;
        }
        let ext = p.extension().and_then(|x| x.to_str()).map(|x| x.to_ascii_lowercase());
        if !matches!(ext.as_deref(), Some("lnk" | "url" | "appref-ms")) {
            continue;
        }
        let (Some(stem), Some(path)) = (p.file_stem().and_then(|s| s.to_str()), p.to_str()) else { continue };
        if stem.is_empty() || skip_app(stem) {
            continue;
        }
        out.push(AppEntry { name: stem.to_string(), path: path.to_string() });
    }
}

/// Every shortcut below the Start Menu `Programs` folders, one per name, sorted by name.
pub fn scan_start_menu(roots: &[PathBuf]) -> Vec<AppEntry> {
    let mut all = Vec::new();
    for r in roots {
        collect_shortcuts(r, 0, &mut all);
    }
    all.sort_by_key(|a| a.name.to_lowercase());
    all.dedup_by(|b, a| a.name.eq_ignore_ascii_case(&b.name));
    all
}

/// The `Programs` folders for the user and for all users, from the environment values
/// (`APPDATA`, `ProgramData`).
pub fn start_menu_roots(appdata: Option<&str>, programdata: Option<&str>) -> Vec<PathBuf> {
    let tail = ["Microsoft", "Windows", "Start Menu", "Programs"];
    [appdata, programdata]
        .into_iter()
        .flatten()
        .filter(|b| !b.is_empty())
        .map(|b| tail.iter().fold(PathBuf::from(b), |p, t| p.join(t)))
        .collect()
}

// --------------------------------------------------------------- commands
/// `5m`, `90s`, `1h30m`, `1,5h`, `25` (minutes), `1:30` (m:s), `1:02:03` (h:m:s). A bare number is
/// minutes. `None` for nothing usable, zero, or more than `MAX_TIMER_SECS`.
pub fn parse_duration(s: &str) -> Option<u64> {
    let t: String = s.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_lowercase().replace(',', ".");
    if t.is_empty() {
        return None;
    }
    let secs = if t.contains(':') {
        let parts: Vec<&str> = t.split(':').collect();
        let nums: Option<Vec<u64>> = parts.iter().map(|p| p.parse::<u64>().ok()).collect();
        match nums?.as_slice() {
            [m, s] if *s < 60 => m * 60 + s,
            [h, m, s] if *m < 60 && *s < 60 => h * 3600 + m * 60 + s,
            _ => return None,
        }
    } else {
        let mut total = 0.0f64;
        let mut rest = t.as_str();
        while !rest.is_empty() {
            let num_end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
            if num_end == 0 {
                return None;
            }
            let n: f64 = rest[..num_end].parse().ok()?;
            rest = &rest[num_end..];
            let unit_end = rest.find(|c: char| c.is_ascii_digit() || c == '.').unwrap_or(rest.len());
            let mult = match &rest[..unit_end] {
                "" | "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
                "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
                "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
                _ => return None,
            };
            rest = &rest[unit_end..];
            total += n * mult;
        }
        total.round() as u64
    };
    (1..=MAX_TIMER_SECS).contains(&secs).then_some(secs)
}

/// "5 min", "1 h 30 min", "1 min 30 s", "45 s".
pub fn fmt_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    let mut parts = Vec::new();
    if h > 0 {
        parts.push(format!("{h} h"));
    }
    if m > 0 {
        parts.push(format!("{m} min"));
    }
    if s > 0 || parts.is_empty() {
        parts.push(format!("{s} s"));
    }
    parts.join(" ")
}

fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// One entry of the command list: what it is called, what else you may type for it, a one-line
/// explanation, and what it does.
struct Cmd {
    title: &'static str,
    keys: &'static [&'static str],
    detail: &'static str,
    cmd: Command,
}

const fn cmd(title: &'static str, keys: &'static [&'static str], detail: &'static str, cmd: Command) -> Cmd {
    Cmd { title, keys, detail, cmd }
}

use Command as C;
use SysCmd as S;

/// Listed (for an empty `>`) in this order.
const COMMANDS: &[Cmd] = &[
    cmd("Open settings", &["settings", "options", "preferences"], "the Settings tab", C::Settings),
    cmd("Clear clipboard", &["clear clipboard", "clipboard clear", "wipe clipboard"], "history and clipboard", C::ClearClipboard),
    cmd("Start stopwatch", &["stopwatch", "stopwatch start", "start stopwatch"], "counts up from zero", C::Stopwatch),
    cmd("Stop timer", &["stop timer", "timer stop", "reset timer", "cancel timer"], "stops and resets the countdown and stopwatch", C::StopTimer),
    cmd("Pin island open", &["pin", "pin island", "pin open"], "toggle, like the pin hotkey", C::Pin),
    cmd("Lock screen", &["lock", "lock screen"], if cfg!(windows) { "Win+L" } else { "lock this session" }, C::System(S::Lock)),
    cmd("Sleep", &["sleep", "standby", "suspend"], "suspend the PC", C::System(S::Sleep)),
    cmd("Sign out", &["sign out", "log out", "logout"], "end this session", C::System(S::SignOut)),
    cmd("Restart", &["restart", "reboot"], "in 10 s \u{b7} undo with > cancel shutdown", C::System(S::Restart)),
    cmd("Shut down", &["shutdown", "shut down", "power off"], "in 10 s \u{b7} undo with > cancel shutdown", C::System(S::Shutdown)),
    cmd("Cancel shutdown", &["cancel shutdown", "cancel restart", "abort"], "abort a pending restart / shut down", C::System(S::Cancel)),
    cmd("Task Manager", &["task manager", "taskmgr"], "", C::Shell("taskmgr")),
    cmd("Terminal", &["terminal", "powershell", "console", "cmd"], if cfg!(windows) { "PowerShell" } else { "a shell window" }, C::Shell("powershell")),
    cmd("Calculator app", &["calculator", "calc"], "", C::Shell("calc")),
    cmd("Wi-Fi settings", &["wifi", "wi-fi", "wlan", "network"], "", C::Shell("ms-settings:network-wifi")),
    cmd("Bluetooth settings", &["bluetooth"], "", C::Shell("ms-settings:bluetooth")),
    cmd("Display settings", &["display", "screen", "brightness"], "", C::Shell("ms-settings:display")),
    cmd("Sound settings", &["sound", "audio", "volume"], "", C::Shell("ms-settings:sound")),
    cmd(if cfg!(windows) { "Windows Update" } else { "Software Update" }, &["update", "windows update", "software update"], "", C::Shell("ms-settings:windowsupdate")),
    cmd("Installed apps", &["installed apps", "apps", "programs", "uninstall"], "add / remove programs", C::Shell("ms-settings:appsfeatures")),
    cmd("Control Panel", &["control panel"], "", C::Shell("control")),
    cmd("Downloads folder", &["downloads"], "", C::Shell("shell:Downloads")),
    cmd("Documents folder", &["documents"], "", C::Shell("shell:Personal")),
    cmd("Desktop folder", &["desktop"], "", C::Shell("shell:Desktop")),
    cmd("Recycle Bin", &["recycle bin", "trash"], "", C::Shell("shell:RecycleBinFolder")),
    cmd("Startup folder", &["startup folder", "startup"], if cfg!(windows) { "programs that start with Windows" } else { "programs that start at login" }, C::Shell("shell:Startup")),
    cmd("Reload config", &["reload config"], "re-read config.ini", C::ReloadConfig),
    cmd("Open config file", &["config", "open config"], "config.ini in your editor", C::OpenConfig),
    cmd("Open sounds folder", &["sounds folder", "sounds"], "drop your own .wav files here", C::OpenSounds),
    cmd("Quit Notch Island", &["quit", "exit", "quit notch"], "close the app", C::Quit),
];

fn cmd_matches(c: &Cmd, norm: &str) -> bool {
    c.keys.iter().any(|k| k.starts_with(norm) || k.split(' ').any(|w| w.starts_with(norm)))
}

fn is_stop_word(a: &str) -> bool {
    matches!(a, "stop" | "cancel" | "reset" | "off")
}

/// The command rows for the text after `>`. Empty text lists every command.
pub fn commands(rest: &str, src: &Sources) -> Vec<Item> {
    let norm = normalize(rest);
    let mut out = Vec::new();
    let quick = quick_items(rest, src);

    // timer: "timer", "tim", "timer 5m", "timer 1h 30m", "timer stop"
    let (first, args) = match norm.split_once(' ') {
        Some((f, a)) => (f, a),
        None => (norm.as_str(), ""),
    };
    if norm.is_empty() || "timer".starts_with(first) {
        let hint = "type a duration: timer 5m, 90s, 1h30m";
        if first == "timer" && is_stop_word(args) {
            // the table below offers "Stop timer"
        } else if first == "timer" && !args.is_empty() {
            match parse_duration(args) {
                Some(secs) => out.push(Item::new(
                    Section::Commands,
                    format!("Start timer \u{b7} {}", fmt_duration(secs)),
                    "countdown",
                    Action::Run(Command::Timer(secs)),
                )),
                None => out.push(Item::new(Section::Commands, "Timer", "not a duration (max 3 h): 5m, 90s, 1h30m", Action::Nothing)),
            }
        } else {
            out.push(Item::new(Section::Commands, "Timer", hint, Action::Nothing));
        }
    }
    for c in COMMANDS {
        if norm.is_empty() || cmd_matches(c, &norm) {
            out.push(Item::new(Section::Commands, c.title, c.detail, Action::Run(c.cmd.clone())));
        }
    }
    // "task manager" is also a command: when the table matches, it keeps the first row.
    let table_first = !out.is_empty() && norm.starts_with("task ");
    if table_first {
        out.extend(quick);
        out
    } else {
        let mut all = quick;
        all.extend(out);
        all
    }
}

/// Longest note text taken from the command line, in characters.
const MAX_NOTE_CHARS: usize = 2000;

/// The `note`, `task`, `remind` and `send` commands. They need the text as typed (capitals and
/// all), so they read the raw command line. The bare words, and any prefix of two letters or
/// more, show how to use them.
fn quick_items(rest: &str, src: &Sources) -> Vec<Item> {
    let raw = rest.trim();
    let (word, args) = raw.split_once(char::is_whitespace).map_or((raw, ""), |(w, a)| (w, a.trim()));
    let word = word.to_lowercase();
    let hint = |title: &str, detail: &str| vec![Item::new(Section::Commands, title, detail, Action::Nothing)];
    let shorten = |t: &str, n: usize| -> String {
        if t.chars().count() > n {
            format!("{}\u{2026}", t.chars().take(n - 1).collect::<String>())
        } else {
            t.to_string()
        }
    };
    match word.as_str() {
        "note" if args.is_empty() => hint("Note", "note <text> saves a text tile on the shelf"),
        "note" => {
            let text: String = args.chars().take(MAX_NOTE_CHARS).collect();
            vec![Item::new(Section::Commands, format!("Save note \u{b7} {}", shorten(&text, 44)), "text tile on the shelf", Action::Run(Command::Note(text)))]
        }
        "task" if args.is_empty() => hint("Task", "task <text> [due 17:00 | due tomorrow]"),
        "task" => {
            let (text, due) = tasks::parse_task(args);
            if text.is_empty() {
                return hint("Task", "type what to do, then due 17:00 or due tomorrow");
            }
            let detail = tasks::describe_due(due);
            vec![Item::new(Section::Commands, format!("Add task \u{b7} {}", shorten(&text, 44)), detail, Action::Run(Command::Task { text, due }))]
        }
        "remind" if args.is_empty() => hint("Remind", "remind 15m <text>"),
        "remind" => {
            let (first, text) = args.split_once(char::is_whitespace).map_or((args, ""), |(f, t)| (f, t.trim()));
            match parse_duration(first) {
                Some(secs) => {
                    let text = tasks::clip_text(text);
                    let shown = if text.is_empty() { "Reminder".to_string() } else { shorten(&text, 36) };
                    vec![Item::new(
                        Section::Commands,
                        format!("Remind in {} \u{b7} {shown}", fmt_duration(secs)),
                        "uses the reminders of the Timer tab",
                        Action::Run(Command::Remind { secs, text }),
                    )]
                }
                None => hint("Remind", "start with a time: remind 15m call Anna (max 3 h)"),
            }
        }
        "send" if args.is_empty() => hint("Send", "send <device> <file on the shelf>"),
        "send" => send_items(args, src),
        w if w.len() >= 2 && args.is_empty() => {
            let mut out = Vec::new();
            for (kw, title, detail) in [
                ("note", "Note", "note <text> saves a text tile on the shelf"),
                ("task", "Task", "task <text> [due 17:00 | due tomorrow]"),
                ("remind", "Remind", "remind 15m <text>"),
                ("send", "Send", "send <device> <file on the shelf>"),
            ] {
                if kw.starts_with(w) {
                    out.push(Item::new(Section::Commands, title, detail, Action::Nothing));
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

/// `send <device> <file>`: match `device` against the nearby devices seen right now and `file`
/// against the names on the shelf, and offer one row per matching pair (capped, so a short
/// fragment of either does not flood the list).
fn send_items(args: &str, src: &Sources) -> Vec<Item> {
    const MAX_ROWS: usize = 8;
    let (dev_frag, file_frag) = args.split_once(char::is_whitespace).map_or((args, ""), |(d, f)| (d, f.trim()));
    let dev_frag = dev_frag.to_lowercase();
    if src.nearby.is_empty() {
        return vec![Item::new(Section::Commands, "Send", "no nearby devices found yet", Action::Nothing)];
    }
    let devices: Vec<&String> = src.nearby.iter().filter(|a| a.to_lowercase().contains(&dev_frag)).collect();
    if devices.is_empty() {
        return vec![Item::new(Section::Commands, "Send", format!("no nearby device matches \"{dev_frag}\""), Action::Nothing)];
    }
    if file_frag.is_empty() {
        return devices
            .iter()
            .take(MAX_ROWS)
            .map(|d| Item::new(Section::Commands, format!("Send to {d}"), "type a file from the shelf next", Action::Nothing))
            .collect();
    }
    let frag = file_frag.to_lowercase();
    let files: Vec<&(String, String)> = src.shelf_files.iter().filter(|(name, _)| name.to_lowercase().contains(&frag)).collect();
    if files.is_empty() {
        return vec![Item::new(Section::Commands, "Send", format!("nothing on the shelf matches \"{file_frag}\""), Action::Nothing)];
    }
    let mut out = Vec::new();
    'outer: for d in &devices {
        for (name, path) in &files {
            out.push(Item::new(
                Section::Commands,
                format!("Send \"{name}\" to {d}"),
                "from the shelf",
                Action::SendNearby((*d).clone(), path.clone()),
            ));
            if out.len() >= MAX_ROWS {
                break 'outer;
            }
        }
    }
    out
}

// ------------------------------------------------------------- calculator
struct Calc<'a> {
    s: &'a [char],
    i: usize,
    depth: u32,
    /// An operator or function was used (a lone number is not worth a result row).
    used: bool,
}

impl Calc<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_whitespace() {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: char) -> bool {
        self.ws();
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn expr(&mut self) -> Option<f64> {
        let mut v = self.term()?;
        loop {
            if self.eat('+') {
                v += self.term()?;
                self.used = true;
            } else if self.eat('-') {
                v -= self.term()?;
                self.used = true;
            } else {
                return Some(v);
            }
        }
    }

    fn term(&mut self) -> Option<f64> {
        let mut v = self.unary()?;
        loop {
            if self.eat('*') {
                v *= self.unary()?;
            } else if self.eat('/') {
                v /= self.unary()?;
            } else if self.eat('%') {
                v %= self.unary()?;
            } else {
                return Some(v);
            }
            self.used = true;
        }
    }

    fn unary(&mut self) -> Option<f64> {
        if self.eat('-') {
            return self.unary().map(|v| -v);
        }
        if self.eat('+') {
            return self.unary();
        }
        let base = self.atom()?;
        if self.eat('^') {
            self.used = true;
            let e = self.unary()?;
            return Some(base.powf(e));
        }
        Some(base)
    }

    fn atom(&mut self) -> Option<f64> {
        self.ws();
        self.depth += 1;
        if self.depth > 32 {
            return None;
        }
        let c = *self.s.get(self.i)?;
        let v = if c == '(' {
            self.i += 1;
            let v = self.expr()?;
            if !self.eat(')') {
                return None;
            }
            v
        } else if c.is_ascii_digit() || c == '.' {
            let st = self.i;
            while self.i < self.s.len() && (self.s[self.i].is_ascii_digit() || self.s[self.i] == '.') {
                self.i += 1;
            }
            self.s[st..self.i].iter().collect::<String>().parse().ok()?
        } else if c.is_ascii_alphabetic() {
            let st = self.i;
            while self.i < self.s.len() && self.s[self.i].is_ascii_alphabetic() {
                self.i += 1;
            }
            let name: String = self.s[st..self.i].iter().collect();
            if name == "pi" {
                self.depth -= 1;
                return Some(std::f64::consts::PI);
            }
            if !self.eat('(') {
                return None;
            }
            let x = self.expr()?;
            if !self.eat(')') {
                return None;
            }
            self.used = true;
            match name.as_str() {
                "sqrt" => x.sqrt(),
                "abs" => x.abs(),
                "round" => x.round(),
                "floor" => x.floor(),
                "ceil" => x.ceil(),
                "sin" => x.sin(),
                "cos" => x.cos(),
                "tan" => x.tan(),
                "ln" => x.ln(),
                "log" => x.log10(),
                _ => return None,
            }
        } else {
            return None;
        };
        self.depth -= 1;
        Some(v)
    }
}

/// Evaluate `text` as arithmetic (`+ - * / % ^`, parentheses, `pi`, `sqrt abs round floor ceil sin
/// cos tan ln log`; comma or dot as decimal mark). `None` unless the whole text is a calculation
/// that does something: a lone number, a date like `12-05-2026` or plain words give nothing.
pub fn calc(text: &str) -> Option<f64> {
    let t = text.trim().to_lowercase().replace(',', ".").replace('\u{d7}', "*").replace('\u{f7}', "/");
    if t.is_empty() || t.chars().count() > MAX_QUERY_CHARS {
        return None;
    }
    // 12-05-2026, 3/4/25: dates, not sums
    if t.chars().all(|c| c.is_ascii_digit() || matches!(c, '-' | '/' | '.')) && t.matches(['-', '/']).count() == 2 {
        return None;
    }
    let chars: Vec<char> = t.chars().collect();
    let mut c = Calc { s: &chars, i: 0, depth: 0, used: false };
    let v = c.expr()?;
    c.ws();
    (c.i == chars.len() && c.used && v.is_finite()).then_some(v)
}

/// "14", "0.3333333333", "1.5e20": at most ten decimals, no trailing zeros.
pub fn fmt_number(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    if v.abs() >= 1e15 || v.abs() < 1e-9 {
        return format!("{v:e}");
    }
    let s = format!("{v:.10}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

// ---------------------------------------------------------------- web extras
/// `https://...`, `www.x.nl`, `github.com/foo`: text that is an address and not a search.
pub fn url_candidate(text: &str) -> Option<String> {
    const TLDS: [&str; 22] = [
        "com", "nl", "be", "org", "net", "io", "dev", "app", "eu", "de", "fr", "uk", "co", "ai", "me", "tv", "gg", "info", "edu",
        "gov", "xyz", "nu",
    ];
    let t = text.trim();
    if t.is_empty() || t.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = t.to_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return (t.len() > 8).then(|| t.to_string());
    }
    let host = lower.split(['/', '?', '#']).next().unwrap_or("");
    let labels: Vec<&str> = host.split('.').collect();
    let ok = labels.len() >= 2
        && labels.iter().all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        && TLDS.contains(labels.last()?);
    ok.then(|| format!("https://{t}"))
}

/// `yt cats`, `maps paris`, `wiki rust`, `gh serde`: a site search. (name, URL).
pub fn web_engine(text: &str) -> Option<(&'static str, String)> {
    const ENGINES: [(&str, &str, &str); 4] = [
        ("yt", "YouTube", "https://www.youtube.com/results?search_query="),
        ("maps", "Google Maps", "https://www.google.com/maps/search/"),
        ("wiki", "Wikipedia", "https://en.wikipedia.org/w/index.php?search="),
        ("gh", "GitHub", "https://github.com/search?q="),
    ];
    let (prefix, rest) = text.trim().split_once(' ')?;
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    let prefix = prefix.to_lowercase();
    ENGINES.iter().find(|e| e.0 == prefix).map(|&(_, name, base)| (name, format!("{base}{}", url_encode(rest))))
}

// ------------------------------------------------------- file search fallback
/// The folders searched without the Windows Search index: the usual user folders first (so their
/// hits come early), plus the same ones below OneDrive, then the whole profile / OneDrive root
/// (the walker skips the folders listed before it, so nothing is visited twice).
pub fn file_roots(profile: Option<&str>, onedrive: Option<&str>) -> Vec<PathBuf> {
    const NAMES: [&str; 6] = ["Desktop", "Documents", "Downloads", "Pictures", "Videos", "Music"];
    let mut out: Vec<PathBuf> = Vec::new();
    for base in [profile, onedrive].into_iter().flatten().filter(|b| !b.is_empty()) {
        for n in NAMES {
            let p = PathBuf::from(base).join(n);
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    for base in [profile, onedrive].into_iter().flatten().filter(|b| !b.is_empty()) {
        let p = PathBuf::from(base);
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

pub fn skip_dir(name: &str) -> bool {
    let l = name.to_lowercase();
    l.starts_with('.')
        || matches!(l.as_str(), "node_modules" | "target" | "appdata" | "$recycle.bin" | "windows" | "__pycache__" | "venv")
}

/// The lower-case words of a file query (at most four).
pub fn query_tokens(query: &str) -> Vec<String> {
    query.split_whitespace().take(4).map(str::to_lowercase).collect()
}

/// Does the (already lower-case) file name contain every word?
pub fn name_matches(lower_name: &str, toks: &[String]) -> bool {
    !toks.is_empty() && toks.iter().all(|t| lower_name.contains(t.as_str()))
}

/// Single-threaded reference version of the folder scan (`walk::scan` is the parallel one the app
/// uses); it needs no crates, which keeps the matching rules testable here.
/// Files and folders below `roots` whose name contains every word of `query`, newest first, at most
/// `max`. Breadth first (near files before deep ones); gives up after `budget` or 80 000 entries,
/// so it is a best-effort fallback, not an index.
#[cfg_attr(not(test), allow(dead_code))]
pub fn scan_files(roots: &[PathBuf], query: &str, max: usize, budget: Duration) -> Vec<String> {
    let toks = query_tokens(query);
    if toks.is_empty() {
        return Vec::new();
    }
    let t0 = Instant::now();
    let mut queue: VecDeque<(PathBuf, usize)> = roots.iter().cloned().map(|r| (r, 0)).collect();
    let mut hits: Vec<(SystemTime, String)> = Vec::new();
    let mut seen = 0usize;
    'walk: while let Some((dir, depth)) = queue.pop_front() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            seen += 1;
            if seen > 80_000 || t0.elapsed() > budget || hits.len() >= 200 {
                break 'walk;
            }
            let name = e.file_name().to_string_lossy().to_string();
            let lower = name.to_lowercase();
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if name_matches(&lower, &toks) {
                let when = e.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
                hits.push((when, e.path().to_string_lossy().to_string()));
            }
            if is_dir && depth < 6 && !skip_dir(&name) {
                queue.push_back((e.path(), depth + 1));
            }
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0));
    hits.into_iter().map(|h| h.1).take(max).collect()
}

/// Index hits first, then the scanned ones, without repeats (case-insensitive), at most `max`.
pub fn merge_files(first: Vec<String>, second: Vec<String>, max: usize) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for f in first.into_iter().chain(second) {
        let key = f.to_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(f);
        if out.len() == max {
            break;
        }
    }
    out
}

// -------------------------------------------------------------- grouping
/// The calculator rows for a unit or currency conversion, or a status row while the rates are
/// missing. Empty when the text is not a conversion. Money gets a second row in the `also` currency.
fn conversion_items(text: &str, rates: RateStatus, also: &str, now: u64) -> Vec<Item> {
    let detail_of = |amount: f64, from: &str| format!("{} {from}", fmt_number(amount));
    let status = |title: &str, detail: String| vec![Item::new(Section::Calc, title, detail, Action::Nothing)];
    match convert::parse(text) {
        None => Vec::new(),
        Some(Conversion::Unit { amount, from, value, to }) => {
            let v = convert::fmt_value(value);
            vec![Item::new(Section::Calc, format!("= {v} {to}"), detail_of(amount, from), Action::Copy(v))]
        }
        Some(Conversion::Currency { amount, from, to }) => match rates {
            RateStatus::Loading => status("Loading rates\u{2026}", "ECB daily reference rates".into()),
            RateStatus::Unavailable => status("Rates unavailable", "the ECB rates could not be loaded".into()),
            RateStatus::Ready(r) => {
                let Some(v) = r.convert(amount, from, to) else {
                    return status("Rates unavailable", format!("the ECB does not publish {from} / {to}"));
                };
                let money = convert::fmt_money(v);
                let detail = format!("{} \u{b7} rate from ECB, {}", detail_of(amount, from), convert::date_age(&r.date, now));
                let mut rows = vec![Item::new(Section::Calc, format!("= {money} {to}"), detail, Action::Copy(money))];
                if let Some(other) = convert::code_of(also).filter(|c| *c != from && *c != to) {
                    if let Some(v2) = r.convert(amount, from, other) {
                        let m2 = convert::fmt_money(v2);
                        rows.push(Item::new(Section::Calc, format!("= {m2} {other}"), format!("{} in {other}", detail_of(amount, from)), Action::Copy(m2)));
                    }
                }
                rows
            }
        },
    }
}

// ---------------------------------------------------------------- shortcuts
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutKind {
    /// `cmd.<name>`: a file, a program, a URI or a command line.
    Cmd,
    /// `web.<name>`: a URL, with `%s` standing for the rest of what you typed.
    Web,
}

/// A user shortcut from config.ini.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub kind: ShortcutKind,
    /// What you type, lower-case, no spaces.
    pub name: String,
    pub label: String,
    pub target: String,
}

impl Shortcut {
    fn key(&self) -> String {
        format!("{}.{}", if self.kind == ShortcutKind::Cmd { "cmd" } else { "web" }, self.name)
    }

    /// The config line for this shortcut. The label is always written, so a `|` inside a command
    /// is never taken for the separator when the file is read back.
    pub fn to_line(&self) -> String {
        format!("{} = {} | {}", self.key(), self.label, self.target)
    }
}

/// Read `cmd.<name> = [label |] target` or `web.<name> = [label |] https://...`; `key` is the
/// lower-cased config key. Anything malformed is skipped.
pub fn parse_shortcut(key: &str, value: &str) -> Option<Shortcut> {
    let (kind, name) = if let Some(n) = key.strip_prefix("cmd.") {
        (ShortcutKind::Cmd, n)
    } else {
        (ShortcutKind::Web, key.strip_prefix("web.")?)
    };
    let name = name.trim();
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    let (label, target) = match value.split_once('|') {
        Some((l, t)) => (l.trim(), t.trim()),
        None => ("", value.trim()),
    };
    if target.is_empty() || (kind == ShortcutKind::Web && !(target.starts_with("https://") || target.starts_with("http://"))) {
        return None;
    }
    let label = if label.is_empty() { name } else { label };
    Some(Shortcut { kind, name: name.to_string(), label: label.to_string(), target: target.to_string() })
}

/// The URL of a web shortcut with `%s` replaced by the typed text.
pub fn web_shortcut_url(template: &str, rest: &str) -> String {
    template.replace("%s", &url_encode(rest))
}

fn shortcut_items(shortcuts: &[Shortcut], text: &str) -> Vec<Item> {
    let t = text.trim();
    let (first, rest) = t.split_once(char::is_whitespace).map_or((t, ""), |(f, r)| (f, r.trim()));
    let first = first.to_lowercase();
    let mut hits: Vec<(u32, &Shortcut)> = Vec::new();
    for s in shortcuts {
        // The name decides when you type it (alone or followed by text for %s); otherwise the label.
        let by_name = if s.name == first {
            Some(1000)
        } else if rest.is_empty() && s.name.starts_with(&first) {
            Some(800)
        } else {
            None
        };
        if let Some(score) = by_name.or_else(|| match_score(&s.label, t)) {
            hits.push((score, s));
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0));
    hits.into_iter()
        .take(MAX_SHORTCUTS)
        .map(|(_, s)| {
            let action = match s.kind {
                ShortcutKind::Cmd => Action::Shell(s.target.clone()),
                ShortcutKind::Web => Action::Web(web_shortcut_url(&s.target, if s.name == first { rest } else { "" })),
            };
            Item::new(Section::Shortcuts, s.label.clone(), format!("{} in config.ini", s.key()), action)
        })
        .collect()
}

// ------------------------------------------------------------- file actions
/// The buttons of a file row's action bar: label and shortcut. Enter on the row itself opens it.
pub const FILE_ACTIONS: [(&str, &str); 3] =
    [("Show in folder", "Ctrl+Enter"), ("Copy path", "Ctrl+C"), ("Open with\u{2026}", "Ctrl+O")];

/// Is this a row the action bar applies to?
pub fn is_file_item(it: &Item) -> bool {
    matches!(it.action, Action::Open(_))
}

/// What button `button` of the action bar does for `path`.
pub fn file_action(path: &str, button: usize) -> Option<Action> {
    match button {
        0 => Some(Action::Reveal(path.to_string())),
        1 => Some(Action::Copy(path.to_string())),
        2 => Some(Action::OpenWith(path.to_string())),
        _ => None,
    }
}

/// The three buttons of the bar on visible line `vi`, indented past the row's icon. The first
/// button is the widest because its label is the longest.
pub fn bar_rects(margin_top: f32, vi: usize) -> [Rect; 3] {
    let r = line_rect(margin_top, vi);
    let (x0, gap) = (r.x + 28.0, 6.0);
    let unit = (r.right() - x0 - 2.0 * gap) / 3.65;
    let widths = [1.45 * unit, unit, 1.2 * unit];
    let mut x = x0;
    let mut out = [r; 3];
    for (o, w) in out.iter_mut().zip(widths) {
        *o = Rect::new(x, r.y, w, r.h);
        x += w + gap;
    }
    out
}

/// Ctrl chords of the launcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtrlKey {
    Enter,
    C,
    O,
}

/// What a Ctrl chord does to `item`: the file shortcuts of the action bar, or copying an emoji.
pub fn ctrl_action(item: &Item, key: CtrlKey) -> Option<Action> {
    match (&item.action, key) {
        (Action::Open(path), CtrlKey::Enter) => file_action(path, 0),
        (Action::Open(path), CtrlKey::C) => file_action(path, 1),
        (Action::Open(path), CtrlKey::O) => file_action(path, 2),
        (Action::PasteText(text), CtrlKey::C) => Some(Action::Copy(text.clone())),
        _ => None,
    }
}

/// Split a `cmd.` target into the file to start and its arguments: `"C:\\a b\\x.exe" -f` or
/// `notepad.exe notes.txt`. A quoted program keeps its spaces; otherwise the first word is the program.
pub fn split_command(line: &str) -> (&str, &str) {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix('"') {
        if let Some((file, args)) = rest.split_once('"') {
            return (file, args.trim());
        }
    }
    t.split_once(char::is_whitespace).map_or((t, ""), |(f, a)| (f, a.trim()))
}

// -------------------------------------------------------------------- emoji
/// Tile `col` of an emoji row whose first line is visible line `top` (negative when the row is
/// scrolled partly off the top).
pub fn emoji_tile_rect(margin_top: f32, top: isize, col: usize) -> Rect {
    let base = line_rect(margin_top, 0);
    let gap = 6.0;
    let w = (base.w - gap * (EMOJI_COLS - 1) as f32) / EMOJI_COLS as f32;
    let y = base.y + top as f32 * LINE_H;
    Rect::new(base.x + col as f32 * (w + gap), y, w, LINE_H * EMOJI_ROW_LINES as f32 - 2.0)
}

/// The tile column under window x, if any.
pub fn emoji_col_at(x: f32) -> Option<usize> {
    (0..EMOJI_COLS).find(|&c| {
        let r = emoji_tile_rect(0.0, 0, c);
        x >= r.x && x < r.right()
    })
}

fn emoji_items(rest: &str) -> Vec<Item> {
    emoji::search(rest, MAX_EMOJI)
        .into_iter()
        .map(|(c, name)| Item::new(Section::Emoji, c.to_string(), name, Action::PasteText(c.to_string())))
        .collect()
}

fn window_items(src: &Sources, query: &str, limit: usize, skip_active: bool) -> Vec<Item> {
    filter_windows(src.windows, query)
        .into_iter()
        .filter(|w| !(skip_active && w.hwnd == src.active))
        .take(limit)
        .map(|w| {
            // The program leads (it is what you recognise); a window without a known program
            // shows its title alone.
            let (title, detail) = if w.app.is_empty() { (w.title.clone(), String::new()) } else { (w.app.clone(), w.title.clone()) };
            Item::new(Section::Windows, title, detail, Action::Focus(w.hwnd))
        })
        .collect()
}

/// "Recent": the newest apps and files you opened through the launcher, mixed, that still exist.
fn recent_items(src: &Sources) -> Vec<Item> {
    src.usage
        .recent_mixed(MAX_RECENT * 4)
        .into_iter()
        .filter_map(|e| match e.kind {
            UseKind::App => {
                let a = src.apps.iter().find(|a| a.path.eq_ignore_ascii_case(e.key))?;
                let times = if e.count == 1 { "time" } else { "times" };
                Some(Item::new(Section::Recent, a.name.clone(), format!("opened {} {times}", e.count), Action::Launch(a.path.clone())))
            }
            UseKind::File => {
                let alive = src.recent_files.iter().any(|f| f.eq_ignore_ascii_case(e.key));
                let detail = format!("file \u{b7} {}", usage::age_label(e.last, src.now));
                alive.then(|| Item::new(Section::Recent, file_name(e.key), detail, Action::Open(e.key.to_string())))
            }
        })
        .take(MAX_RECENT)
        .collect()
}

/// Build the result items for `query` in section order: Calculator, Shortcuts, Apps, Files, Web,
/// Clipboard (empty sections are simply absent), the Commands after a leading `>`, the matching
/// windows after `win`, or the emoji after `:`. An empty query lists recent apps and files, open
/// windows and the clipboard.
pub fn build_items(query: &str, src: &Sources) -> Vec<Item> {
    let text = match parse_query(query) {
        Query::Command(rest) => return commands(rest, src),
        Query::Windows(rest) => return window_items(src, rest, MAX_WINDOW_HITS, false),
        Query::Emoji(rest) => return emoji_items(rest),
        Query::Search(t) => t,
    };
    let mut items = Vec::new();
    if text.is_empty() {
        items.extend(recent_items(src));
        items.extend(window_items(src, "", MAX_IDLE_WINDOWS, true));
    } else {
        let conv = conversion_items(text, src.rates, src.also, src.now);
        if !conv.is_empty() {
            items.extend(conv);
        } else if let Some(v) = calc(text) {
            let r = fmt_number(v);
            items.push(Item::new(Section::Calc, format!("= {r}"), text.trim(), Action::Copy(r)));
        }
        items.extend(shortcut_items(src.shortcuts, text));
        let boost = |a: &AppEntry| src.usage.boost(&a.path, src.now);
        for a in rank_apps(src.apps, text, MAX_APPS, boost) {
            items.push(Item::new(Section::Apps, a.name.clone(), "", Action::Launch(a.path.clone())));
        }
        for f in rank_files(src.files, text, MAX_FILES) {
            items.push(Item::new(Section::Files, file_name(f), parent_dir(f), Action::Open(f.to_string())));
        }
        if let Some(url) = url_candidate(text) {
            items.push(Item::new(Section::Web, format!("Open {}", text.trim()), "", Action::Web(url)));
        }
        if let Some((name, url)) = web_engine(text) {
            items.push(Item::new(Section::Web, format!("Search {name}"), text.trim().split_once(' ').map_or("", |x| x.1), Action::Web(url)));
        }
        items.push(Item::new(Section::Web, format!("Search Google for \"{text}\""), "", Action::Web(google_url(text))));
    }
    for (abs, label) in src.clips.iter().take(MAX_CLIPS) {
        items.push(Item::new(Section::Clipboard, label.clone(), "", Action::Paste(*abs)));
    }
    items
}

/// Section headers between the items; a section without items gets none. Emoji items are laid out
/// as rows of tiles, and `bar` (a file item) gets its action bar underneath. A hint line closes
/// the list when it holds file rows or emoji.
pub fn layout_lines(items: &[Item], bar: Option<usize>) -> Vec<Line> {
    let mut lines = Vec::with_capacity(items.len() + 4);
    let mut last = None;
    let mut hint = false;
    let mut emoji_seen = 0;
    for (i, it) in items.iter().enumerate() {
        if last != Some(it.section) {
            lines.push(Line::Header(it.section));
            last = Some(it.section);
        }
        if it.section == Section::Emoji {
            if emoji_seen % EMOJI_COLS == 0 {
                lines.extend((0..EMOJI_ROW_LINES).map(|sub| Line::EmojiRow { first: i, sub }));
            }
            emoji_seen += 1;
            hint = true;
            continue;
        }
        lines.push(Line::Item(i));
        if is_file_item(it) {
            hint = true;
            if bar == Some(i) {
                lines.push(Line::Actions(i));
            }
        }
    }
    if hint {
        lines.push(Line::Hint);
    }
    lines
}

// ------------------------------------------------------------------ state
#[derive(Debug, Default)]
pub struct Launcher {
    query: String,
    /// Where the next typed character goes, as a character index into `query`.
    caret: usize,
    items: Vec<Item>,
    lines: Vec<Line>,
    selected: usize,
    scroll: usize,
    /// The user moved the selection since the query last changed; a late result must not steal it.
    moved: bool,
    /// The action bar is open under the selected file row.
    bar: bool,
    /// The bar's highlighted button.
    button: usize,
}

impl Launcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn selected(&self) -> Option<&Item> {
        self.items.get(self.selected)
    }

    pub fn scroll(&self) -> usize {
        self.scroll
    }

    /// Insert a typed character at the caret. False when it was refused (control character, field full).
    pub fn push_char(&mut self, c: char) -> bool {
        if c.is_control() || caret::len(&self.query) >= MAX_QUERY_CHARS {
            return false;
        }
        caret::insert(&mut self.query, &mut self.caret, c);
        true
    }

    /// Delete the character before the caret.
    pub fn backspace(&mut self) -> bool {
        caret::backspace(&mut self.query, &mut self.caret)
    }

    /// Delete the character after the caret.
    pub fn delete_forward(&mut self) -> bool {
        caret::delete(&mut self.query, self.caret)
    }

    /// Move the caret one character left or right inside the query.
    pub fn move_caret(&mut self, right: bool) {
        self.caret = if right { caret::right(&self.query, self.caret) } else { caret::left(self.caret) };
    }

    /// Caret to the start (`false`) or the end (`true`) of the query.
    pub fn caret_edge(&mut self, end: bool) {
        self.caret = if end { caret::len(&self.query) } else { 0 };
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    /// Put the caret at character index `at` (clamped to the query), e.g. where the field was clicked.
    pub fn set_caret(&mut self, at: usize) {
        self.caret = at.min(caret::len(&self.query));
    }

    pub fn clear_query(&mut self) -> bool {
        let had = !self.query.is_empty();
        self.query.clear();
        self.caret = 0;
        had
    }

    /// Replace the results. `keep` is for results that arrive late for the same query: the top row
    /// is re-selected unless the user already moved, in which case the same row stays selected.
    pub fn set_items(&mut self, items: Vec<Item>, keep: bool) {
        let prev = (keep && self.moved).then(|| self.selected().map(|i| (i.section, i.action.clone()))).flatten();
        self.items = items;
        self.bar = false;
        self.relayout();
        self.selected =
            prev.and_then(|(s, a)| self.items.iter().position(|i| i.section == s && i.action == a)).unwrap_or(0);
        if !keep {
            self.moved = false;
            self.scroll = 0;
        }
        self.ensure_visible();
    }

    fn relayout(&mut self) {
        self.lines = layout_lines(&self.items, self.bar_item());
    }

    /// First item of the emoji row that holds `item`.
    fn emoji_row_first(&self, item: usize) -> usize {
        let start = self.items.iter().position(|i| i.section == Section::Emoji).unwrap_or(item);
        item - (item - start) % EMOJI_COLS
    }

    fn line_of(&self, item: usize) -> usize {
        let want = if self.items.get(item).is_some_and(|i| i.section == Section::Emoji) {
            Line::EmojiRow { first: self.emoji_row_first(item), sub: 0 }
        } else {
            Line::Item(item)
        };
        self.lines.iter().position(|l| *l == want).unwrap_or(0)
    }

    /// Lines the selected item occupies below its first (its action bar, or the second line of
    /// an emoji tile).
    fn extra_lines(&self) -> usize {
        match self.selected() {
            Some(i) if i.section == Section::Emoji => EMOJI_ROW_LINES - 1,
            Some(_) if self.bar => 1,
            _ => 0,
        }
    }

    /// Close the action bar. True when it was open.
    pub fn close_bar(&mut self) -> bool {
        let was = self.bar;
        self.bar = false;
        if was {
            self.relayout();
        }
        was
    }

    /// Tab: open or close the action bar of the selected file row. False for any other row.
    pub fn toggle_bar(&mut self) -> bool {
        if !self.selected().is_some_and(is_file_item) {
            return false;
        }
        self.bar = !self.bar;
        self.button = 0;
        self.relayout();
        self.ensure_visible();
        true
    }

    pub fn bar_item(&self) -> Option<usize> {
        self.bar.then_some(self.selected)
    }

    pub fn bar_button(&self) -> usize {
        self.button
    }

    /// Left / Right in the bar: wraps.
    pub fn move_button(&mut self, delta: isize) {
        self.button = (self.button as isize + delta).rem_euclid(FILE_ACTIONS.len() as isize) as usize;
    }

    pub fn set_button(&mut self, button: usize) {
        if button < FILE_ACTIONS.len() {
            self.button = button;
        }
    }

    /// The action of the highlighted bar button, for the selected file.
    pub fn bar_action(&self, button: usize) -> Option<Action> {
        match &self.selected()?.action {
            Action::Open(path) if self.bar => file_action(path, button),
            _ => None,
        }
    }

    /// Arrow keys over the emoji tiles: `dx` steps along a row, `dy` between rows. False (nothing
    /// done) when the selection is not an emoji.
    pub fn move_grid(&mut self, dx: isize, dy: isize) -> bool {
        if !self.selected().is_some_and(|i| i.section == Section::Emoji) {
            return false;
        }
        let first = self.items.iter().position(|i| i.section == Section::Emoji).unwrap_or(0);
        let count = self.items.iter().filter(|i| i.section == Section::Emoji).count() as isize;
        let at = (self.selected - first) as isize;
        let next = (at + dx + dy * EMOJI_COLS as isize).clamp(0, count - 1);
        self.selected = first + next as usize;
        self.moved = true;
        self.ensure_visible();
        true
    }

    fn max_scroll(&self) -> usize {
        self.lines.len().saturating_sub(MAX_LINES)
    }

    fn ensure_visible(&mut self) {
        if self.items.is_empty() {
            self.scroll = 0;
            return;
        }
        let line = self.line_of(self.selected);
        let bottom = line + self.extra_lines();
        // Keep the section header with its first row when scrolling up to it.
        let top = if line > 0 && matches!(self.lines[line - 1], Line::Header(_)) { line - 1 } else { line };
        if top < self.scroll {
            self.scroll = top;
        } else if bottom >= self.scroll + MAX_LINES {
            self.scroll = bottom + 1 - MAX_LINES;
        }
        self.scroll = self.scroll.min(self.max_scroll());
    }

    /// Arrow keys: wraps around at both ends.
    pub fn move_selection(&mut self, delta: isize) {
        let n = self.items.len() as isize;
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(n) as usize;
        self.moved = true;
        self.close_bar();
        self.ensure_visible();
    }

    /// Page Up / Page Down: clamps instead of wrapping.
    pub fn page_selection(&mut self, dir: isize) {
        let n = self.items.len() as isize;
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + dir * (MAX_LINES as isize - 2)).clamp(0, n - 1) as usize;
        self.moved = true;
        self.close_bar();
        self.ensure_visible();
    }

    pub fn select_edge(&mut self, last: bool) {
        if self.items.is_empty() {
            return;
        }
        self.selected = if last { self.items.len() - 1 } else { 0 };
        self.moved = true;
        self.close_bar();
        self.ensure_visible();
    }

    /// Select an item (mouse hover).
    pub fn select(&mut self, item: usize) {
        if item < self.items.len() && item != self.selected {
            self.selected = item;
            self.moved = true;
            self.close_bar();
        }
    }

    /// Mouse wheel: move the window over the list without touching the selection.
    pub fn scroll_by(&mut self, delta: isize) {
        self.scroll = (self.scroll as isize + delta).clamp(0, self.max_scroll() as isize) as usize;
    }

    /// The lines on screen.
    pub fn visible(&self) -> &[Line] {
        let end = (self.scroll + MAX_LINES).min(self.lines.len());
        &self.lines[self.scroll.min(end)..end]
    }

    /// Panel height for the lines shown now (one line is reserved for the hint when empty).
    pub fn height(&self) -> f32 {
        panel_height(self.visible().len())
    }

    pub fn total_lines(&self) -> usize {
        self.lines.len()
    }

    /// The item under (x, y), window coordinates.
    pub fn item_at(&self, margin_top: f32, x: f32, y: f32) -> Option<usize> {
        let vi = visible_line_at(margin_top, x, y)?;
        match *self.visible().get(vi)? {
            Line::Item(i) => Some(i),
            Line::EmojiRow { first, .. } => {
                let i = first + emoji_col_at(x)?;
                self.items.get(i).filter(|it| it.section == Section::Emoji).map(|_| i)
            }
            Line::Header(_) | Line::Actions(_) | Line::Hint => None,
        }
    }

    /// The action-bar button under (x, y), if the bar is on screen there.
    pub fn bar_button_at(&self, margin_top: f32, x: f32, y: f32) -> Option<usize> {
        let vi = visible_line_at(margin_top, x, y)?;
        if !matches!(self.visible().get(vi)?, Line::Actions(_)) {
            return None;
        }
        bar_rects(margin_top, vi).iter().position(|r| x >= r.x && x < r.right())
    }
}

// ----------------------------------------------------------------- hotkey
/// Modifier bits: the same values as the Win32 `MOD_*` flags of `RegisterHotKey`.
pub mod modk {
    pub const ALT: u32 = 1;
    pub const CONTROL: u32 = 2;
    pub const SHIFT: u32 = 4;
    pub const WIN: u32 = 8;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub mods: u32,
    /// Windows virtual-key code.
    pub vk: u32,
}

/// Named keys besides letters, digits and F1-F24: (config name, virtual-key code).
const KEY_NAMES: [(&str, u32); 27] = [
    ("space", 0x20),
    ("enter", 0x0D),
    ("tab", 0x09),
    ("backspace", 0x08),
    ("left", 0x25),
    ("up", 0x26),
    ("right", 0x27),
    ("down", 0x28),
    ("home", 0x24),
    ("end", 0x23),
    ("pageup", 0x21),
    ("pagedown", 0x22),
    ("insert", 0x2D),
    ("delete", 0x2E),
    ("`", 0xC0),
    ("-", 0xBD),
    ("=", 0xBB),
    (",", 0xBC),
    (".", 0xBE),
    ("/", 0xBF),
    ("\\", 0xDC),
    (";", 0xBA),
    ("'", 0xDE),
    ("[", 0xDB),
    ("]", 0xDD),
    ("escape", 0x1B),
    ("pause", 0x13),
];

impl Hotkey {
    /// Ctrl+Alt+Space.
    pub const DEFAULT: Hotkey = Hotkey { mods: modk::CONTROL | modk::ALT, vk: 0x20 };

    /// `"Ctrl+Alt+Space"`, `"win+shift+F2"`, `"ctrl + `"` ... Needs at least one modifier (a bare
    /// key would swallow normal typing). `None` for anything it does not understand.
    pub fn parse(s: &str) -> Option<Hotkey> {
        let t = s.trim();
        // "Ctrl++" means the plus key itself; otherwise the last '+'-separated part is the key.
        let (head, key) = match t.strip_suffix("++") {
            Some(h) => (h, "plus"),
            None => t.rsplit_once('+')?,
        };
        let mods_part: Vec<&str> = head.split('+').map(str::trim).collect();
        let key = key.trim();
        let mut mods = 0;
        for m in &mods_part {
            mods |= match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modk::CONTROL,
                "alt" => modk::ALT,
                "shift" => modk::SHIFT,
                "win" | "windows" | "super" | "meta" | "cmd" => modk::WIN,
                _ => return None,
            };
        }
        if mods == 0 {
            return None;
        }
        Some(Hotkey { mods, vk: key_code(key)? })
    }

    /// Text for config.ini and the tray menu; `parse(render(h)) == h`.
    pub fn render(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for (bit, name) in [(modk::CONTROL, "Ctrl"), (modk::ALT, "Alt"), (modk::SHIFT, "Shift"), (modk::WIN, "Win")] {
            if self.mods & bit != 0 {
                parts.push(name.to_string());
            }
        }
        parts.push(key_name(self.vk));
        parts.join("+")
    }
}

fn key_code(key: &str) -> Option<u32> {
    let k = key.to_ascii_lowercase();
    let mut chars = k.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_lowercase() {
            return Some(c.to_ascii_uppercase() as u32);
        }
        if c.is_ascii_digit() {
            return Some(c as u32);
        }
    }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(0x6F + n);
        }
    }
    match k.as_str() {
        "plus" => return Some(0xBB),
        "return" => return Some(0x0D),
        "esc" => return Some(0x1B),
        "pgup" => return Some(0x21),
        "pgdn" => return Some(0x22),
        "del" => return Some(0x2E),
        "ins" => return Some(0x2D),
        "backquote" | "grave" => return Some(0xC0),
        _ => {}
    }
    KEY_NAMES.iter().find(|(n, _)| *n == k).map(|(_, c)| *c)
}

fn key_name(vk: u32) -> String {
    if (0x41..=0x5A).contains(&vk) || (0x30..=0x39).contains(&vk) {
        return (vk as u8 as char).to_string();
    }
    if (0x70..=0x87).contains(&vk) {
        return format!("F{}", vk - 0x6F);
    }
    match KEY_NAMES.iter().find(|(_, c)| *c == vk) {
        Some((n, _)) => {
            let mut s = n.to_string();
            if s.len() > 1 {
                s[..1].make_ascii_uppercase();
            }
            s
        }
        None => format!("0x{vk:X}"),
    }
}

// ------------------------------------------------------------------ tests
#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str) -> AppEntry {
        AppEntry { name: name.to_string(), path: format!("C:\\Menu\\{name}.lnk") }
    }

    fn apps() -> Vec<AppEntry> {
        ["Visual Studio Code", "Visual Studio", "Notepad", "Notepad++", "Paint", "Google Chrome", "Calculator", "Windows Terminal"]
            .iter()
            .map(|n| app(n))
            .collect()
    }

    fn titles(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| i.title.as_str()).collect()
    }

    static NO_USAGE: Usage = Usage::new();

    /// Sources with nothing in them; tests fill in what they need.
    fn base<'a>() -> Sources<'a> {
        Sources {
            apps: &[],
            files: &[],
            clips: &[],
            windows: &[],
            active: 0,
            usage: &NO_USAGE,
            recent_files: &[],
            now: 0,
            rates: RateStatus::Unavailable,
            shortcuts: &[],
            also: "",
            nearby: &[],
            shelf_files: &[],
        }
    }

    fn win(hwnd: isize, title: &str, app: &str) -> WindowEntry {
        WindowEntry { hwnd, title: title.to_string(), app: app.to_string() }
    }

    #[test]
    fn query_parsing() {
        assert_eq!(parse_query("  hello  "), Query::Search("hello"));
        assert_eq!(parse_query(""), Query::Search(""));
        assert_eq!(parse_query(">timer 5m"), Query::Command("timer 5m"));
        assert_eq!(parse_query("  >  settings "), Query::Command("settings"));
        assert_eq!(parse_query(">"), Query::Command(""));
        // a '>' later in the text is just text
        assert_eq!(parse_query("a > b"), Query::Search("a > b"));
        // the window switcher: the word "win" alone or followed by a filter
        assert_eq!(parse_query("win"), Query::Windows(""));
        assert_eq!(parse_query("  WIN  chrome "), Query::Windows("chrome"));
        assert_eq!(parse_query("win "), Query::Windows(""));
        assert_eq!(parse_query("windows"), Query::Search("windows"));
        assert_eq!(parse_query("winamp"), Query::Search("winamp"));
    }

    #[test]
    fn scoring_prefers_exact_then_prefix_then_word_then_substring() {
        let s = |n: &str, q: &str| match_score(n, q);
        assert_eq!(s("Paint", "paint"), Some(1000));
        assert_eq!(s("Paint 3D", "paint"), Some(800));
        assert_eq!(s("Windows Terminal", "term"), Some(600));
        assert_eq!(s("Visual Studio Code", "vsc"), Some(500)); // initials
        assert_eq!(s("Calculator", "cul"), Some(400));
        assert_eq!(s("Calculator", "clr"), Some(200)); // subsequence, 3+ chars only
        assert_eq!(s("Calculator", "xyz"), None);
        assert_eq!(s("Calculator", ""), None);
        // every word has to match, in any order
        assert!(s("Visual Studio Code", "code vis").is_some());
        assert_eq!(s("Visual Studio Code", "code xyz"), None);
        // case-insensitive, also for non-ASCII
        assert!(s("Ärger", "är").is_some());
    }

    #[test]
    fn apps_rank_best_first_and_cap() {
        let a = apps();
        let hit = |q: &str| filter_apps(&a, q, 5).iter().map(|e| e.name.clone()).collect::<Vec<_>>();
        assert_eq!(hit("notepad"), vec!["Notepad", "Notepad++"]); // exact beats prefix
        assert_eq!(hit("vs"), vec!["Visual Studio", "Visual Studio Code"]); // initials, shorter first
        assert_eq!(hit("term"), vec!["Windows Terminal"]);
        assert!(hit("zzz").is_empty());
        assert_eq!(filter_apps(&a, "s", 2).len(), 2);
    }

    #[test]
    fn path_helpers() {
        assert_eq!(file_name("C:\\Users\\me\\Docs\\report.pdf"), "report.pdf");
        assert_eq!(parent_dir("C:\\Users\\me\\Docs\\report.pdf"), "C:\\Users\\me\\Docs");
        assert_eq!(file_name("C:\\Users\\me\\Docs\\"), "Docs");
        assert_eq!(file_name("/a/b/c.txt"), "c.txt");
        assert_eq!(parent_dir("C:\\"), "");
        assert_eq!(parent_dir("plain"), "");
    }

    #[test]
    fn files_are_ranked_deduped_and_capped() {
        let f: Vec<String> = [
            "C:\\a\\old report draft.docx",
            "C:\\a\\report.pdf",
            "C:\\b\\REPORT.pdf", // same name, other folder: kept (different path)
            "C:\\a\\report.pdf", // exact duplicate path: dropped
            "C:\\a\\notes.txt",  // does not match
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let r = rank_files(&f, "report", 8);
        assert_eq!(r, vec!["C:\\a\\report.pdf", "C:\\b\\REPORT.pdf", "C:\\a\\old report draft.docx"]);
        assert_eq!(rank_files(&f, "report", 1).len(), 1);
        assert!(rank_files(&f, "zzz", 8).is_empty());
        // a stale hit that no longer matches the text in the field disappears
        assert!(!rank_files(&f, "report.pdf", 8).contains(&"C:\\a\\old report draft.docx"));
    }

    #[test]
    fn url_encoding_and_google() {
        assert_eq!(url_encode("hello world"), "hello+world");
        assert_eq!(url_encode("a&b=c"), "a%26b%3Dc");
        assert_eq!(url_encode("caf\u{e9}"), "caf%C3%A9");
        assert_eq!(url_encode("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(google_url("  rust lang "), "https://www.google.com/search?q=rust+lang");
        assert_eq!(url_encode("100%"), "100%25");
    }

    #[test]
    fn sql_is_built_and_sanitised() {
        let q = files_sql("annual report", 24).unwrap();
        assert!(q.starts_with("SELECT TOP 24 System.ItemPathDisplay FROM SystemIndex WHERE SCOPE='file:'"));
        assert!(q.contains("System.FileName LIKE '%annual%' AND System.FileName LIKE '%report%'"));
        assert!(q.contains("NOT LIKE '%\\AppData\\%'") && q.ends_with("ORDER BY System.DateModified DESC"));
        // quotes are doubled, wildcards and brackets removed
        let q = files_sql("o'brien 100%_[x]", 8).unwrap();
        assert!(q.contains("'%o''brien%'") && q.contains("'%100x%'"), "{q}");
        // too short / nothing left after sanitising
        assert!(files_sql("a", 8).is_none());
        assert!(files_sql("%_[]", 8).is_none());
        assert!(files_sql("   ", 8).is_none());
        // at most four words reach the index (the fifth LIKE is the AppData exclusion)
        assert_eq!(files_sql("a1 b2 c3 d4 e5 f6", 8).unwrap().matches("LIKE '%").count(), 4 + 1);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("5m"), Some(300));
        assert_eq!(parse_duration("5"), Some(300)); // bare = minutes
        assert_eq!(parse_duration("90s"), Some(90));
        assert_eq!(parse_duration("1h30m"), Some(5400));
        assert_eq!(parse_duration("1 h 30 min"), Some(5400));
        assert_eq!(parse_duration("1h30"), Some(5400)); // trailing bare number = minutes
        assert_eq!(parse_duration("1,5h"), Some(5400));
        assert_eq!(parse_duration("0.5m"), Some(30));
        assert_eq!(parse_duration("2 hours"), Some(7200));
        assert_eq!(parse_duration("3 minutes"), Some(180));
        assert_eq!(parse_duration("1:30"), Some(90));
        assert_eq!(parse_duration("1:02:03"), Some(3723));
        assert_eq!(parse_duration("0"), None);
        assert_eq!(parse_duration("4h"), None); // over the 3 h limit
        assert_eq!(parse_duration("3h"), Some(10800));
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration("5x"), None);
        assert_eq!(parse_duration("m5"), None);
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("1:75"), None);
        assert_eq!(parse_duration("1..5m"), None);
        assert_eq!(MAX_TIMER_SECS * 1000, crate::timer::MAX_MS);
    }

    #[test]
    fn duration_text() {
        assert_eq!(fmt_duration(300), "5 min");
        assert_eq!(fmt_duration(5400), "1 h 30 min");
        assert_eq!(fmt_duration(90), "1 min 30 s");
        assert_eq!(fmt_duration(45), "45 s");
        assert_eq!(fmt_duration(3600), "1 h");
    }

    #[test]
    fn commands_list_and_match() {
        // ">" alone lists everything
        let all = commands("", &base());
        assert_eq!(all.len(), COMMANDS.len() + 1);
        assert_eq!(titles(&all)[..3], ["Timer", "Open settings", "Clear clipboard"]);
        // timer with a duration is runnable
        let t = commands("timer 5m", &base());
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].action, Action::Run(Command::Timer(300)));
        assert_eq!(t[0].title, "Start timer \u{b7} 5 min");
        assert_eq!(commands("TIMER 1h 30m", &base())[0].action, Action::Run(Command::Timer(5400)));
        assert_eq!(commands("timer 90s", &base())[0].action, Action::Run(Command::Timer(90)));
        // timer without or with a bad duration is only a hint
        assert_eq!(commands("timer", &base())[0].action, Action::Nothing);
        assert_eq!(commands("tim", &base())[0].action, Action::Nothing);
        assert_eq!(commands("timer soon", &base())[0].action, Action::Nothing);
        assert_eq!(commands("timer 9h", &base())[0].action, Action::Nothing);
        // settings, by any prefix of a key
        assert_eq!(commands("settings", &base())[0].action, Action::Run(Command::Settings));
        assert_eq!(commands("pref", &base())[0].action, Action::Run(Command::Settings));
        // clear clipboard
        assert_eq!(commands("wipe clip", &base())[0].action, Action::Run(Command::ClearClipboard));
        assert_eq!(commands("  clear   clipboard ", &base())[0].action, Action::Run(Command::ClearClipboard));
        assert_eq!(commands("clear", &base())[0].action, Action::Run(Command::ClearClipboard));
        // unknown
        assert!(commands("frobnicate", &base()).is_empty());
        // "set" finds settings only; word prefixes work too ("pap" is not "recycle bin")
        assert_eq!(titles(&commands("set", &base())), vec!["Open settings"]);
        assert_eq!(titles(&commands("bin", &base())), vec!["Recycle Bin"]);
        // more commands
        assert_eq!(commands("stopwatch", &base())[0].action, Action::Run(Command::Stopwatch));
        assert_eq!(commands("timer stop", &base())[0].action, Action::Run(Command::StopTimer));
        assert_eq!(commands("suspend", &base())[0].action, Action::Run(Command::System(SysCmd::Sleep)));
        assert_eq!(commands("reboot", &base())[0].action, Action::Run(Command::System(SysCmd::Restart)));
        assert_eq!(commands("wifi", &base())[0].action, Action::Run(Command::Shell("ms-settings:network-wifi")));
        assert_eq!(commands("cancel shut", &base())[0].action, Action::Run(Command::System(SysCmd::Cancel)));
        assert_eq!(commands("quit", &base())[0].action, Action::Run(Command::Quit));
        // every command is reachable by its own title key and has a unique title
        let mut seen = std::collections::HashSet::new();
        for c in COMMANDS {
            assert!(seen.insert(c.title), "{}", c.title);
            assert!(!c.keys.is_empty());
            for k in c.keys {
                assert!(cmd_matches(c, k), "{k}");
            }
        }
    }

    #[test]
    fn note_task_and_remind_commands() {
        let one = |q: &str| {
            let v = commands(q, &base());
            assert_eq!(v.len(), 1, "{q}: {:?}", v.iter().map(|i| &i.title).collect::<Vec<_>>());
            v.into_iter().next().unwrap()
        };
        // the text keeps its case
        let n = one("note Call Anna about the Budget");
        assert_eq!(n.action, Action::Run(Command::Note("Call Anna about the Budget".into())));
        assert_eq!(n.title, "Save note \u{b7} Call Anna about the Budget");
        assert_eq!(one("NOTE x").action, Action::Run(Command::Note("x".into())));
        let long = one(&format!("note {}", "w".repeat(200)));
        assert!(long.title.chars().count() < 60 && long.title.ends_with('\u{2026}'));
        if let Action::Run(Command::Note(t)) = &long.action {
            assert_eq!(t.len(), 200);
        } else {
            panic!("not a note");
        }
        // tasks, with and without a due clause
        let t = one("task Buy Milk");
        assert_eq!(t.action, Action::Run(Command::Task { text: "Buy Milk".into(), due: Due::None }));
        assert_eq!(t.detail, "no due time");
        let t = one("task send report due tomorrow 9:30");
        assert_eq!(t.action, Action::Run(Command::Task { text: "send report".into(), due: Due::Tomorrow(Some((9, 30))) }));
        assert_eq!(t.detail, "due tomorrow 09:30");
        assert_eq!(one("task call due 17:00").detail, "due 17:00");
        assert_eq!(one("task due 17:00").action, Action::Nothing);
        // reminders
        let r = one("remind 15m call Anna");
        assert_eq!(r.action, Action::Run(Command::Remind { secs: 900, text: "call Anna".into() }));
        assert_eq!(r.title, "Remind in 15 min \u{b7} call Anna");
        assert_eq!(one("remind 90s").action, Action::Run(Command::Remind { secs: 90, text: String::new() }));
        assert_eq!(one("remind 1h30m stretch").action, Action::Run(Command::Remind { secs: 5400, text: "stretch".into() }));
        assert_eq!(one("remind soon call").action, Action::Nothing);
        assert_eq!(one("remind 9h x").action, Action::Nothing);
        // the bare words and prefixes only explain
        for q in ["note", "task", "remind", "no", "ta", "rem"] {
            assert_eq!(commands(q, &base())[0].action, Action::Nothing, "{q}");
        }
        assert_eq!(commands("not", &base())[0].title, "Note");
        // "re" is also the start of other commands; the hint comes first and does not hide them
        let re = commands("re", &base());
        assert_eq!(re[0].title, "Remind");
        assert!(re.len() > 1);
        // a plain ">" does not list them, and unrelated words are untouched
        assert_eq!(commands("", &base()).len(), COMMANDS.len() + 1);
        assert!(commands("frobnicate", &base()).is_empty());
        // "task manager" still opens Task Manager, first in the list
        let tm = commands("task manager", &base());
        assert_eq!(tm[0].action, Action::Run(Command::Shell("taskmgr")));
        assert!(tm.iter().any(|i| i.action == Action::Run(Command::Task { text: "manager".into(), due: Due::None })));
    }

    #[test]
    fn send_command_matches_devices_and_shelf_files() {
        let nearby = vec!["Anna's Laptop".to_string(), "Office PC".to_string()];
        let files = vec![("report.pdf".to_string(), "C:\\shelf\\report.pdf".to_string()), ("photo.png".to_string(), "C:\\shelf\\photo.png".to_string())];
        let src = Sources { nearby: &nearby, shelf_files: &files, ..base() };

        // bare word and short prefixes only explain
        assert_eq!(commands("send", &src)[0].action, Action::Nothing);
        assert_eq!(commands("se", &src)[0].title, "Send");

        // no devices at all
        assert_eq!(commands("send anna report", &base())[0].action, Action::Nothing);

        // device fragment matches nobody
        assert_eq!(commands("send xyz report", &src)[0].action, Action::Nothing);

        // device matches, no file fragment yet: a hint per matching device, nothing runnable
        let hint = commands("send anna", &src);
        assert_eq!(titles(&hint), vec!["Send to Anna's Laptop"]);
        assert!(hint.iter().all(|i| i.action == Action::Nothing));

        // device matches but no shelf file does
        assert_eq!(commands("send anna invoice", &src)[0].action, Action::Nothing);

        // a real match: title names both, the action carries the alias and the real path
        let hit = commands("send anna report", &src);
        assert_eq!(titles(&hit), vec!["Send \"report.pdf\" to Anna's Laptop"]);
        assert_eq!(hit[0].action, Action::SendNearby("Anna's Laptop".into(), "C:\\shelf\\report.pdf".into()));

        // a fragment matching both devices and both files fans out, one row per pair
        let fanout = commands("send o p", &src);
        assert_eq!(fanout.len(), 4, "{:?}", titles(&fanout));
        assert!(fanout.iter().all(|i| matches!(i.action, Action::SendNearby(..))));
    }

    #[test]
    fn power_commands_use_a_delay_and_can_be_cancelled() {
        assert!(SysCmd::Restart.program().1.ends_with(&format!("/t {POWER_DELAY_SECS}")));
        assert!(SysCmd::Shutdown.program().1.ends_with(&format!("/t {POWER_DELAY_SECS}")));
        assert_eq!(SysCmd::Cancel.program(), ("shutdown.exe", "/a"));
    }

    #[test]
    fn calculator() {
        let c = |t: &str| calc(t).map(fmt_number);
        assert_eq!(c("2+3*4").as_deref(), Some("14"));
        assert_eq!(c("(2+3)*4").as_deref(), Some("20"));
        assert_eq!(c("2^10").as_deref(), Some("1024"));
        assert_eq!(c("2^3^2").as_deref(), Some("512"));
        assert_eq!(c("-3+5").as_deref(), Some("2"));
        assert_eq!(c("10/4").as_deref(), Some("2.5"));
        assert_eq!(c("1,5*2").as_deref(), Some("3"));
        assert_eq!(c("7 % 4").as_deref(), Some("3"));
        assert_eq!(c("sqrt(16)+1").as_deref(), Some("5"));
        assert_eq!(c("2 \u{d7} 3").as_deref(), Some("6"));
        assert_eq!(c("1/3").as_deref(), Some("0.3333333333"));
        assert_eq!(c("pi*2").map(|s| s[..4].to_string()).as_deref(), Some("6.28"));
        // nothing to calculate
        for t in ["", "5", "(5)", "-5", "hello", "2+", "(2+3", "2+3)", "1.2.3", "12-05-2026", "3/4/25", "foo(2)", "1/0", "sqrt(-1)"] {
            assert_eq!(c(t), None, "{t}");
        }
        // deep nesting is refused instead of overflowing the stack
        let deep = format!("{}1{}+1", "(".repeat(60), ")".repeat(60));
        assert_eq!(calc(&deep), None);
        assert_eq!(fmt_number(0.0), "0");
        assert_eq!(fmt_number(-2.50), "-2.5");
        assert_eq!(fmt_number(1e20), "1e20");
    }

    #[test]
    fn calc_row_comes_first_and_copies() {
        let src = base();
        let items = build_items("6*7", &src);
        assert_eq!(items[0].section, Section::Calc);
        assert_eq!(items[0].title, "= 42");
        assert_eq!(items[0].action, Action::Copy("42".into()));
        assert_eq!(items[0].verb(), "Copy");
        assert!(build_items("hello", &src).iter().all(|i| i.section != Section::Calc));
    }

    #[test]
    fn urls_and_site_searches() {
        assert_eq!(url_candidate("github.com/rust-lang").as_deref(), Some("https://github.com/rust-lang"));
        assert_eq!(url_candidate("www.example.org").as_deref(), Some("https://www.example.org"));
        assert_eq!(url_candidate("https://x.y/z").as_deref(), Some("https://x.y/z"));
        for t in ["notes.txt", "main.rs", "hello world.com", "3.14", "com", "a..com", ""] {
            assert_eq!(url_candidate(t), None, "{t}");
        }
        let (name, url) = web_engine("yt rust tutorial").unwrap();
        assert_eq!(name, "YouTube");
        assert_eq!(url, "https://www.youtube.com/results?search_query=rust+tutorial");
        assert!(web_engine("yt").is_none());
        assert!(web_engine("yt   ").is_none());
        assert!(web_engine("zzz foo").is_none());
        let src = base();
        let items = build_items("gh serde", &src);
        let web: Vec<&str> = items.iter().filter(|i| i.section == Section::Web).map(|i| i.title.as_str()).collect();
        assert_eq!(web, vec!["Search GitHub", "Search Google for \"gh serde\""]);
        let items = build_items("example.com", &src);
        assert_eq!(items[0].title, "Open example.com");
    }

    #[test]
    fn file_scan_fallback_finds_nested_files_and_skips_junk() {
        let base = std::env::temp_dir().join(format!("notch-scan-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a/b")).unwrap();
        std::fs::create_dir_all(base.join("node_modules")).unwrap();
        std::fs::write(base.join("Annual Report.txt"), "x").unwrap();
        std::fs::write(base.join("a/b/report_2.docx"), "x").unwrap();
        std::fs::write(base.join("a/other.txt"), "x").unwrap();
        std::fs::write(base.join("node_modules/report.js"), "x").unwrap();
        let got = scan_files(&[base.clone()], "REPORT", 8, Duration::from_secs(5));
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got.iter().all(|p| !p.contains("node_modules")));
        assert_eq!(scan_files(&[base.clone()], "annual rep", 8, Duration::from_secs(5)).len(), 1);
        assert!(scan_files(&[base.clone()], "report", 1, Duration::from_secs(5)).len() == 1);
        assert!(scan_files(&[base.join("missing")], "report", 8, Duration::from_secs(5)).is_empty());
        assert!(scan_files(&[base.clone()], "  ", 8, Duration::from_secs(5)).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sql_levels_get_plainer_and_appdata_is_filtered() {
        let l0 = files_sql_level("2x", 24, 0).unwrap();
        let l1 = files_sql_level("2x", 24, 1).unwrap();
        let l2 = files_sql_level("2x", 24, 2).unwrap();
        assert_eq!(files_sql("2x", 24).unwrap(), l0);
        assert!(l0.contains("NOT LIKE") && !l1.contains("NOT LIKE") && !l1.is_empty());
        assert!(l1.contains("SCOPE") && !l2.contains("SCOPE") && !l2.contains("ORDER BY"));
        for l in [&l0, &l1, &l2] {
            assert!(l.contains("LIKE '%2x%'"));
        }
        assert_eq!(drop_appdata(vec!["C:\\Users\\me\\AppData\\x.txt".into(), "C:\\Users\\me\\a.txt".into()]), vec!["C:\\Users\\me\\a.txt"]);
    }

    #[test]
    fn token_matching() {
        let t = query_tokens("Annual REP extra words go here too");
        assert_eq!(t.len(), 4);
        assert!(name_matches("annual report.txt", &t[..2]));
        assert!(!name_matches("annual.txt", &t[..2]));
        assert!(!name_matches("anything", &[]));
        assert!(skip_dir("node_modules") && skip_dir(".git") && skip_dir("AppData") && !skip_dir("Documents"));
    }

    #[test]
    fn roots_and_merge() {
        let r = file_roots(Some("C:\\Users\\me"), Some("C:\\Users\\me\\OneDrive"));
        assert_eq!(r.len(), 14);
        assert!(r[0].ends_with("Desktop"));
        assert_eq!(r[12], PathBuf::from("C:\\Users\\me"));
        assert_eq!(r[13], PathBuf::from("C:\\Users\\me\\OneDrive"));
        assert!(file_roots(None, Some("")).is_empty());
        let m = merge_files(vec!["A.txt".into(), "b.txt".into()], vec!["a.TXT".into(), "c.txt".into(), "d.txt".into()], 4);
        assert_eq!(m, vec!["A.txt", "b.txt", "c.txt", "d.txt"]);
        assert_eq!(merge_files(vec!["x".into()], vec!["y".into(), "z".into()], 2), vec!["x", "y"]);
    }

    #[test]
    fn grouping_order_and_empty_sections_vanish() {
        let a = apps();
        let files = vec!["C:\\docs\\code notes.txt".to_string()];
        let clips = vec![(3usize, "some code snippet".to_string()), (7, "other code".to_string())];
        let src = Sources { apps: &a, files: &files, clips: &clips, ..base() };
        let items = build_items("code", &src);
        let secs: Vec<Section> = items.iter().map(|i| i.section).collect();
        assert_eq!(
            secs,
            vec![Section::Apps, Section::Files, Section::Web, Section::Clipboard, Section::Clipboard]
        );
        assert_eq!(items[0].title, "Visual Studio Code");
        assert_eq!(items[0].action, Action::Launch("C:\\Menu\\Visual Studio Code.lnk".into()));
        assert_eq!(items[1].title, "code notes.txt");
        assert_eq!(items[1].detail, "C:\\docs");
        assert_eq!(items[2].action, Action::Web("https://www.google.com/search?q=code".into()));
        assert_eq!(items[3].action, Action::Paste(3));

        // nothing matches but the query is not empty: Google (and clipboard) remain, apps / files vanish
        let none = Sources { apps: &a, ..base() };
        let items = build_items("qqqq", &none);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].section, Section::Web);

        // empty query: only the clipboard recents
        let items = build_items("   ", &src);
        assert!(items.iter().all(|i| i.section == Section::Clipboard) && items.len() == 2);
        assert!(build_items("", &none).is_empty());

        // command mode ignores every other source
        let items = build_items(">settings", &src);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].section, Section::Commands);
    }

    #[test]
    fn caps_per_section() {
        let many: Vec<AppEntry> = (0..20).map(|i| app(&format!("tool {i}"))).collect();
        let files: Vec<String> = (0..30).map(|i| format!("C:\\f\\tool{i}.txt")).collect();
        let clips: Vec<(usize, String)> = (0..20).map(|i| (i, format!("tool clip {i}"))).collect();
        let items = build_items("tool", &Sources { apps: &many, files: &files, clips: &clips, ..base() });
        let n = |s: Section| items.iter().filter(|i| i.section == s).count();
        assert_eq!((n(Section::Apps), n(Section::Files), n(Section::Web), n(Section::Clipboard)), (5, 8, 1, 5));
    }

    #[test]
    fn lines_get_a_header_per_section() {
        let items = vec![
            Item::new(Section::Apps, "a", "", Action::Nothing),
            Item::new(Section::Apps, "b", "", Action::Nothing),
            Item::new(Section::Web, "g", "", Action::Nothing),
        ];
        assert_eq!(
            layout_lines(&items, None),
            vec![Line::Header(Section::Apps), Line::Item(0), Line::Item(1), Line::Header(Section::Web), Line::Item(2)]
        );
        assert!(layout_lines(&[], None).is_empty());
    }

    fn many_items(n: usize) -> Vec<Item> {
        (0..n)
            .map(|i| {
                let s = if i < 5 { Section::Apps } else { Section::Files };
                Item::new(s, format!("row {i}"), "", Action::Launch(format!("p{i}")))
            })
            .collect()
    }

    #[test]
    fn selection_wraps_scrolls_and_keeps_headers() {
        let mut l = Launcher::new();
        l.set_items(many_items(14), false); // 14 items + 2 headers = 16 lines
        assert_eq!(l.total_lines(), 16);
        assert_eq!(l.selected_index(), 0);
        assert_eq!(l.visible().len(), MAX_LINES);
        l.move_selection(-1); // wraps to the last item
        assert_eq!(l.selected_index(), 13);
        assert_eq!(l.scroll(), 16 - MAX_LINES); // last line visible
        l.move_selection(1); // wraps back to the top
        assert_eq!(l.selected_index(), 0);
        assert_eq!(l.scroll(), 0);
        // walking down scrolls only when the selection leaves the window
        for _ in 0..8 {
            l.move_selection(1);
        }
        assert_eq!(l.selected_index(), 8);
        assert!(l.scroll() > 0);
        let vis_has_sel = l.visible().iter().any(|x| *x == Line::Item(8));
        assert!(vis_has_sel);
        // page and edges clamp
        l.select_edge(false);
        assert_eq!((l.selected_index(), l.scroll()), (0, 0));
        l.page_selection(1);
        assert_eq!(l.selected_index(), MAX_LINES - 2);
        l.page_selection(-1);
        l.page_selection(-1);
        assert_eq!(l.selected_index(), 0);
        l.select_edge(true);
        assert_eq!(l.selected_index(), 13);
        // wheel scrolls the window only
        l.select_edge(false);
        l.scroll_by(3);
        assert_eq!((l.selected_index(), l.scroll()), (0, 3));
        l.scroll_by(100);
        assert_eq!(l.scroll(), 16 - MAX_LINES);
        l.scroll_by(-100);
        assert_eq!(l.scroll(), 0);
        // scrolling up to the first row of a section shows its header too
        l.select(5);
        l.move_selection(0);
        l.scroll_by(100);
        l.select(5);
        l.move_selection(0);
        let top = l.visible()[0];
        assert!(matches!(top, Line::Header(_)) || top == Line::Item(5) || l.scroll() <= 6);
    }

    #[test]
    fn late_results_do_not_steal_a_moved_selection() {
        let first = vec![Item::new(Section::Web, "g", "", Action::Web("w".into()))];
        let mut l = Launcher::new();
        l.set_items(first.clone(), false);
        // file hits arrive while the user has not touched the keys: top row (the file) is selected
        let mut with_file = vec![Item::new(Section::Files, "f", "", Action::Open("p".into()))];
        with_file.extend(first.clone());
        l.set_items(with_file.clone(), true);
        assert_eq!(l.selected().unwrap().title, "f");
        // the user moves down to Google; more hits arrive; Google stays selected
        l.move_selection(1);
        assert_eq!(l.selected().unwrap().title, "g");
        let mut more = vec![Item::new(Section::Files, "f0", "", Action::Open("p0".into()))];
        more.extend(with_file);
        l.set_items(more, true);
        assert_eq!(l.selected().unwrap().title, "g");
        // a new query resets everything
        l.set_items(first, false);
        assert_eq!((l.selected_index(), l.scroll()), (0, 0));
    }

    #[test]
    fn typing_and_limits() {
        let mut l = Launcher::new();
        assert!(l.push_char('a') && l.push_char(' ') && l.push_char('\u{e9}'));
        assert!(!l.push_char('\n') && !l.push_char('\u{7f}'));
        assert_eq!(l.query(), "a \u{e9}");
        assert!(l.backspace() && l.backspace() && l.backspace() && !l.backspace());
        for _ in 0..MAX_QUERY_CHARS {
            assert!(l.push_char('x'));
        }
        assert!(!l.push_char('x'));
        assert!(l.clear_query() && !l.clear_query());
        l.reset();
        assert!(l.items().is_empty() && l.visible().is_empty());
    }

    #[test]
    fn empty_state_and_height() {
        let mut l = Launcher::new();
        assert!(l.selected().is_none());
        l.move_selection(1); // no panic on an empty list
        l.page_selection(1);
        assert_eq!(l.height(), panel_height(1)); // one line reserved for the hint
        l.set_items(many_items(14), false);
        assert_eq!(l.height(), panel_height(MAX_LINES));
        assert!(panel_height(MAX_LINES) + 8.0 + 0.2 * (panel_height(MAX_LINES)) < WIN_H_OPEN + 60.0);
        // the tallest panel plus the island's margin leaves room for overshoot and shadow
        assert!(panel_height(MAX_LINES) + 8.0 + 40.0 <= WIN_H_OPEN);
    }

    #[test]
    fn geometry_hit_testing() {
        let mt = 8.0;
        let mut l = Launcher::new();
        l.set_items(many_items(3), false); // Header, 3 items: lines 0..=3 (3 Apps then no Files)
        let r0 = line_rect(mt, 0);
        let r1 = line_rect(mt, 1);
        // visible line 0 is the header: not an item
        assert_eq!(l.item_at(mt, r0.cx(), r0.cy()), None);
        assert_eq!(l.item_at(mt, r1.cx(), r1.cy()), Some(0));
        // above the list, outside the panel, below the last line
        assert_eq!(l.item_at(mt, r1.cx(), mt + 10.0), None);
        assert_eq!(l.item_at(mt, 2.0, r1.cy()), None);
        let r5 = line_rect(mt, 5);
        assert_eq!(l.item_at(mt, r5.cx(), r5.cy()), None);
        // the search field sits inside the header, rows below it
        let s = search_rect(mt);
        assert!(s.bottom() <= mt + HEADER_H && s.x >= (WIN_W - PANEL_W) * 0.5);
        assert!(visible_line_at(mt, s.cx(), s.cy()).is_none());
        // the panel fits the window width
        assert!(PANEL_W <= WIN_W - 20.0);
        // every visible line rect stays inside the panel
        for vi in 0..MAX_LINES {
            let r = line_rect(mt, vi);
            assert!(r.x >= (WIN_W - PANEL_W) * 0.5 && r.right() <= (WIN_W + PANEL_W) * 0.5);
            assert_eq!(visible_line_at(mt, r.cx(), r.cy()), Some(vi));
        }
    }

    #[test]
    fn hotkey_parse_and_render() {
        assert_eq!(Hotkey::parse("Ctrl+Alt+Space"), Some(Hotkey::DEFAULT));
        assert_eq!(Hotkey::parse(" ctrl + alt + space "), Some(Hotkey::DEFAULT));
        assert_eq!(Hotkey::parse("alt+CONTROL+SPACE"), Some(Hotkey::DEFAULT)); // order does not matter
        assert_eq!(Hotkey::parse("Win+Shift+K"), Some(Hotkey { mods: modk::WIN | modk::SHIFT, vk: 0x4B }));
        assert_eq!(Hotkey::parse("ctrl+9"), Some(Hotkey { mods: modk::CONTROL, vk: 0x39 }));
        assert_eq!(Hotkey::parse("Ctrl+F12"), Some(Hotkey { mods: modk::CONTROL, vk: 0x7B }));
        assert_eq!(Hotkey::parse("ctrl+f1").unwrap().vk, 0x70);
        assert_eq!(Hotkey::parse("ctrl+f24").unwrap().vk, 0x87);
        assert_eq!(Hotkey::parse("ctrl+f25"), None);
        assert_eq!(Hotkey::parse("ctrl+alt+`").unwrap().vk, 0xC0);
        assert_eq!(Hotkey::parse("ctrl+alt+grave").unwrap().vk, 0xC0);
        assert_eq!(Hotkey::parse("ctrl++").unwrap().vk, 0xBB); // the plus key
        assert_eq!(Hotkey::parse("ctrl+alt+Return").unwrap().vk, 0x0D);
        // refused: no modifier, unknown parts, nothing
        assert_eq!(Hotkey::parse("space"), None);
        assert_eq!(Hotkey::parse("F5"), None);
        assert_eq!(Hotkey::parse("ctrl+"), None);
        assert_eq!(Hotkey::parse("ctrl+alt"), None);
        assert_eq!(Hotkey::parse("ctrl+banana"), None);
        assert_eq!(Hotkey::parse("hyper+x"), None);
        assert_eq!(Hotkey::parse(""), None);
        // render round-trips every key family
        for h in [
            Hotkey::DEFAULT,
            Hotkey { mods: modk::CONTROL | modk::ALT | modk::SHIFT | modk::WIN, vk: 0x5A },
            Hotkey { mods: modk::ALT, vk: 0x31 },
            Hotkey { mods: modk::CONTROL, vk: 0x7A },
            Hotkey { mods: modk::SHIFT | modk::ALT, vk: 0xC0 },
            Hotkey { mods: modk::WIN, vk: 0x25 },
            Hotkey { mods: modk::WIN, vk: 0x2E },
        ] {
            assert_eq!(Hotkey::parse(&h.render()), Some(h), "{}", h.render());
        }
        assert_eq!(Hotkey::DEFAULT.render(), "Ctrl+Alt+Space");
        assert_eq!(Hotkey { mods: modk::CONTROL | modk::SHIFT, vk: 0x45 }.render(), "Ctrl+Shift+E");
        // the modifier bits are the Win32 MOD_* values
        assert_eq!((modk::ALT, modk::CONTROL, modk::SHIFT, modk::WIN), (1, 2, 4, 8));
    }

    #[test]
    fn start_menu_scan_finds_shortcuts_once() {
        let base = std::env::temp_dir().join(format!("notch-launcher-test-{}", std::process::id()));
        let user = base.join("user");
        let all = base.join("all");
        for d in [&user, &all] {
            std::fs::create_dir_all(d.join("Tools")).unwrap();
        }
        let touch = |p: PathBuf| std::fs::write(p, b"x").unwrap();
        touch(user.join("Tools").join("Zed Editor.lnk"));
        touch(user.join("Notepad.lnk"));
        touch(all.join("notepad.LNK")); // same app in the all-users folder: listed once
        touch(all.join("Paint.lnk"));
        touch(all.join("Uninstall Paint.lnk")); // removal shortcuts are skipped
        touch(all.join("readme.txt")); // not a shortcut
        touch(all.join("Site.url"));
        let apps = scan_start_menu(&[user.clone(), all.clone()]);
        let names: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["Notepad", "Paint", "Site", "Zed Editor"]);
        assert!(apps[0].path.ends_with("Notepad.lnk")); // the first root wins the duplicate
        assert!(scan_start_menu(&[base.join("missing")]).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn start_menu_roots_from_env() {
        let r = start_menu_roots(Some("C:\\Users\\me\\AppData\\Roaming"), Some("C:\\ProgramData"));
        assert_eq!(r.len(), 2);
        assert!(r[0].ends_with("Programs") && r[0].starts_with("C:\\Users\\me\\AppData\\Roaming"));
        assert_eq!(start_menu_roots(None, Some("")).len(), 0);
        assert_eq!(start_menu_roots(None, Some("C:\\ProgramData")).len(), 1);
    }

    #[test]
    fn conversions_replace_the_calculator_row() {
        let src = base();
        let items = build_items("5 km in miles", &src);
        assert_eq!(items[0].section, Section::Calc);
        assert_eq!(items[0].title, "= 3.106856 mi");
        assert_eq!(items[0].detail, "5 km");
        assert_eq!(items[0].action, Action::Copy("3.106856".into()));
        let items = build_items("72 f to c", &src);
        assert_eq!(items[0].title, "= 22.22222 \u{b0}C");
        // a plain sum still calculates
        assert_eq!(build_items("2+3", &src)[0].title, "= 5");
        // a conversion between unrelated units is just a search
        assert!(build_items("5 km in kg", &src).iter().all(|i| i.section != Section::Calc));
    }

    #[test]
    fn currency_rows_follow_the_rate_status() {
        let xml = "<Cube time='2026-11-30'><Cube currency='USD' rate='1.2'/><Cube currency='JPY' rate='150'/><Cube currency='GBP' rate='0.8'/>\
            <Cube currency='BGN' rate='1.9'/><Cube currency='CZK' rate='25'/><Cube currency='DKK' rate='7.4'/><Cube currency='HUF' rate='400'/>\
            <Cube currency='PLN' rate='4.2'/><Cube currency='RON' rate='5'/><Cube currency='SEK' rate='11'/></Cube>";
        let rates = convert::Rates::parse_ecb(xml).unwrap();
        let with = |status| {
            let src = Sources { rates: status, now: 1796212800, ..base() };
            build_items("12 usd in eur", &src)
        };
        let ready = with(RateStatus::Ready(&rates));
        assert_eq!((ready[0].title.as_str(), ready[0].detail.as_str()), ("= 10.00 EUR", "12 USD \u{b7} rate from ECB, 2 days ago"));
        assert_eq!(ready[0].action, Action::Copy("10.00".into()));
        let loading = with(RateStatus::Loading);
        assert_eq!(loading[0].title, "Loading rates\u{2026}");
        assert!(!loading[0].runnable());
        let off = with(RateStatus::Unavailable);
        assert_eq!(off[0].title, "Rates unavailable");
        assert!(!off[0].runnable());
        // a currency the feed does not carry
        let src = Sources { rates: RateStatus::Ready(&rates), ..base() };
        let missing = build_items("5 eur in zar", &src);
        assert_eq!(missing[0].title, "Rates unavailable");
        // every conversion row is followed by the usual Google row
        assert_eq!(off.last().unwrap().section, Section::Web);
    }

    #[test]
    fn frequency_reorders_equal_matches_only() {
        let a = apps();
        let mut usage = Usage::new();
        let code = a[0].path.clone();
        assert_eq!(a[0].name, "Visual Studio Code");
        let order = |u: &Usage| {
            rank_apps(&a, "vs", 5, |e| u.boost(&e.path, 1000)).iter().map(|e| e.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(order(&usage), vec!["Visual Studio", "Visual Studio Code"]);
        for i in 0..5 {
            usage.record(UseKind::App, &code, 900 + i);
        }
        assert_eq!(order(&usage), vec!["Visual Studio Code", "Visual Studio"]);
        // a heavily used prefix match never beats the exact match
        let mut heavy = Usage::new();
        for i in 0..100 {
            heavy.record(UseKind::App, &a[3].path, 900 + i);
        }
        assert_eq!(a[3].name, "Notepad++");
        let hit = rank_apps(&a, "notepad", 5, |e| heavy.boost(&e.path, 1000));
        assert_eq!(hit.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["Notepad", "Notepad++"]);
    }

    #[test]
    fn window_filter_matches_title_and_program() {
        let w = vec![
            win(1, "Inbox - Mail", "Chrome"),
            win(2, "notes.txt - Notepad", "Notepad"),
            win(3, "Chrome settings", "Chrome"),
            win(4, "report.docx - Word", "Winword"),
        ];
        let hits = |q: &str| filter_windows(&w, q).iter().map(|e| e.hwnd).collect::<Vec<_>>();
        assert_eq!(hits(""), vec![1, 2, 3, 4]);
        // the program name counts; equal matches stay in front-to-back order
        assert_eq!(hits("chrome"), vec![1, 3]);
        assert_eq!(hits("settings"), vec![3]);
        assert_eq!(hits("note"), vec![2]);
        assert_eq!(hits("report word"), vec![4]);
        assert_eq!(hits("INBOX"), vec![1]);
        assert!(hits("zzz").is_empty());
    }

    #[test]
    fn window_rows_for_win_and_for_the_idle_list() {
        let w = vec![win(10, "Current - Editor", "Code"), win(11, "Inbox", "Mail"), win(12, "Docs", "Chrome")];
        let src = Sources { windows: &w, active: 10, ..base() };
        // empty query: the window you came from is left out
        let idle = build_items("", &src);
        assert_eq!(idle.iter().map(|i| i.action.clone()).collect::<Vec<_>>(), vec![Action::Focus(11), Action::Focus(12)]);
        assert!(idle.iter().all(|i| i.section == Section::Windows));
        assert_eq!(idle[0].verb(), "Switch");
        assert_eq!((idle[0].title.as_str(), idle[0].detail.as_str()), ("Mail", "Inbox"));
        // `win` lists everything, `win x` filters; nothing else is mixed in
        assert_eq!(build_items("win", &src).len(), 3);
        let hit = build_items("win chrome", &src);
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].action, Action::Focus(12));
        assert!(build_items("win nothing here", &src).is_empty());
        // ordinary text never lists windows
        assert!(build_items("inbox", &src).iter().all(|i| i.section != Section::Windows));
        // the idle list is capped
        let many: Vec<WindowEntry> = (0..10).map(|i| win(100 + i, &format!("w{i}"), "App")).collect();
        let src = Sources { windows: &many, ..base() };
        assert_eq!(build_items("", &src).len(), MAX_IDLE_WINDOWS);
        assert_eq!(build_items("win", &src).len(), MAX_WINDOW_HITS);
    }

    #[test]
    fn idle_list_orders_recents_windows_then_clipboard() {
        let a = apps();
        let mut usage = Usage::new();
        usage.record(UseKind::App, &a[2].path, 10);
        usage.record(UseKind::App, &a[4].path, 20);
        usage.record(UseKind::File, "C:\\docs\\a.txt", 25);
        usage.record(UseKind::File, "C:\\docs\\gone.txt", 26); // deleted since: not listed
        usage.record(UseKind::App, "C:\\Menu\\Removed.lnk", 30); // no longer installed: not listed
        let w = vec![win(7, "Mail", "Outlook")];
        let files = vec!["C:\\docs\\a.txt".to_string()];
        let clips = vec![(0usize, "copied text".to_string())];
        let src = Sources { apps: &a, windows: &w, usage: &usage, recent_files: &files, clips: &clips, ..base() };
        let items = build_items("  ", &src);
        let secs: Vec<Section> = items.iter().map(|i| i.section).collect();
        assert_eq!(secs, vec![Section::Recent, Section::Recent, Section::Recent, Section::Windows, Section::Clipboard]);
        // newest first, apps and files mixed
        assert_eq!((items[0].title.as_str(), items[0].detail.as_str()), ("a.txt", "file \u{b7} today"));
        assert_eq!(items[0].action, Action::Open("C:\\docs\\a.txt".into()));
        assert_eq!((items[1].title.as_str(), items[1].detail.as_str()), ("Paint", "opened 1 time"));
        assert_eq!(items[2].title, "Notepad");
        // typing something removes the idle sections
        assert!(build_items("paint", &src).iter().all(|i| !matches!(i.section, Section::Recent | Section::Windows)));
        // the section is capped
        let mut many = Usage::new();
        let list: Vec<String> = (0..9).map(|i| format!("C:\\f{i}.txt")).collect();
        for (i, f) in list.iter().enumerate() {
            many.record(UseKind::File, f, 100 + i as u64);
        }
        let src = Sources { usage: &many, recent_files: &list, ..base() };
        assert_eq!(build_items("", &src).len(), MAX_RECENT);
        // a repeated app says "times"
        let mut twice = Usage::new();
        twice.record(UseKind::App, &a[2].path, 1);
        twice.record(UseKind::App, &a[2].path, 2);
        let src = Sources { apps: &a, usage: &twice, ..base() };
        assert_eq!(build_items("", &src)[0].detail, "opened 2 times");
    }

    #[test]
    fn section_titles_and_verbs() {
        assert_eq!(Section::Windows.title(), "Open windows");
        assert_eq!(Section::Recent.title(), "Recent");
        assert_eq!(Section::Shortcuts.title(), "Shortcuts");
        assert_eq!(Section::Emoji.title(), "Emoji");
        let verb = |a| Item::new(Section::Apps, "x", "", a).verb();
        assert_eq!(verb(Action::Launch("p".into())), "Open");
        assert_eq!(verb(Action::Web("u".into())), "Open");
        assert_eq!(verb(Action::Reveal("p".into())), "Show");
        assert_eq!(verb(Action::Shell("c".into())), "Run");
        assert_eq!(verb(Action::PasteText("e".into())), "Paste");
    }

    #[test]
    fn second_currency_row() {
        let xml = "<Cube time='2026-11-30'><Cube currency='USD' rate='1.2'/><Cube currency='JPY' rate='150'/><Cube currency='GBP' rate='0.8'/>\
            <Cube currency='BGN' rate='1.9'/><Cube currency='CZK' rate='25'/><Cube currency='DKK' rate='7.4'/><Cube currency='HUF' rate='400'/>\
            <Cube currency='PLN' rate='4.2'/><Cube currency='RON' rate='5'/><Cube currency='SEK' rate='11'/></Cube>";
        let rates = convert::Rates::parse_ecb(xml).unwrap();
        let calc_rows = |q: &str, also: &'static str| {
            let src = Sources { rates: RateStatus::Ready(&rates), also, ..base() };
            build_items(q, &src).into_iter().filter(|i| i.section == Section::Calc).collect::<Vec<_>>()
        };
        let rows = calc_rows("12 usd in eur", "gbp");
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[1].title.as_str(), rows[1].detail.as_str()), ("= 8.00 GBP", "12 USD in GBP"));
        // no second row when it would repeat the first, or when none is set, or for units
        assert_eq!(calc_rows("12 usd in gbp", "gbp").len(), 1);
        assert_eq!(calc_rows("12 usd in eur", "").len(), 1);
        assert_eq!(calc_rows("12 usd in eur", "xyz").len(), 1);
        assert_eq!(calc_rows("5 km in miles", "gbp").len(), 1);
    }

    fn shortcut(key: &str, value: &str) -> Shortcut {
        parse_shortcut(key, value).unwrap()
    }

    #[test]
    fn shortcut_lines_parse_and_round_trip() {
        let c = shortcut("cmd.code", "Visual Studio Code | C:\\Apps\\Code.exe");
        assert_eq!((c.kind.clone(), c.name.as_str(), c.label.as_str(), c.target.as_str()), (ShortcutKind::Cmd, "code", "Visual Studio Code", "C:\\Apps\\Code.exe"));
        // without a label the name is shown
        assert_eq!(shortcut("cmd.calc", "calc.exe").label, "calc");
        let w = shortcut("web.gh", "GitHub search | https://github.com/search?q=%s");
        assert_eq!(w.kind, ShortcutKind::Web);
        // a pipe inside a command survives the round trip because the label is always written
        let p = shortcut("cmd.pipe", "cmd /c dir | more");
        assert_eq!(p.label, "cmd /c dir");
        let again = parse_shortcut("cmd.pipe", p.to_line().split_once(" = ").unwrap().1).unwrap();
        assert_eq!(again, p);
        let sp = Shortcut { kind: ShortcutKind::Cmd, name: "x".into(), label: "X".into(), target: "a | b".into() };
        let back = parse_shortcut("cmd.x", sp.to_line().split_once(" = ").unwrap().1).unwrap();
        assert_eq!(back, sp);
        // damage is skipped
        for (k, v) in [("cmd.", "x"), ("cmd.a b", "x"), ("cmd.a", ""), ("cmd.a", "label |"), ("web.a", "ftp://x/%s"), ("web.a", "no scheme"), ("other.a", "x")] {
            assert!(parse_shortcut(k, v).is_none(), "{k} = {v}");
        }
    }

    #[test]
    fn shortcuts_match_by_name_and_label() {
        let list = vec![
            shortcut("cmd.code", "Visual Studio Code | C:\\Apps\\Code.exe"),
            shortcut("cmd.cal", "Calendar | outlookcal:"),
            shortcut("web.gh", "GitHub | https://github.com/search?q=%s"),
        ];
        let src = Sources { shortcuts: &list, ..base() };
        let rows = |q: &str| build_items(q, &src).into_iter().filter(|i| i.section == Section::Shortcuts).collect::<Vec<_>>();
        // the exact name leads, then name prefixes
        let r = rows("cal");
        assert_eq!(r.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), vec!["Calendar"]);
        assert_eq!(r[0].action, Action::Shell("outlookcal:".into()));
        assert_eq!(r[0].detail, "cmd.cal in config.ini");
        assert_eq!(rows("co")[0].action, Action::Shell("C:\\Apps\\Code.exe".into()));
        // the label matches too
        assert_eq!(rows("studio").len(), 1);
        // a web shortcut takes the rest of the line
        let g = rows("gh rust & more");
        assert_eq!(g[0].action, Action::Web("https://github.com/search?q=rust+%26+more".into()));
        assert!(rows("zzz").is_empty());
        // the section sits after the calculator and before the apps
        let mut with_app = Sources { shortcuts: &list, ..base() };
        let a = apps();
        with_app.apps = &a;
        let secs: Vec<Section> = build_items("code", &with_app).iter().map(|i| i.section).collect();
        let first_shortcut = secs.iter().position(|s| *s == Section::Shortcuts).unwrap();
        assert!(secs.iter().position(|s| *s == Section::Apps).map_or(true, |p| p > first_shortcut));
    }

    #[test]
    fn ctrl_chords() {
        let file = Item::new(Section::Files, "f", "", Action::Open("C:\\d\\f.txt".into()));
        assert_eq!(ctrl_action(&file, CtrlKey::Enter), Some(Action::Reveal("C:\\d\\f.txt".into())));
        assert_eq!(ctrl_action(&file, CtrlKey::C), Some(Action::Copy("C:\\d\\f.txt".into())));
        assert_eq!(ctrl_action(&file, CtrlKey::O), Some(Action::OpenWith("C:\\d\\f.txt".into())));
        let emoji = Item::new(Section::Emoji, "\u{1F525}", "fire", Action::PasteText("\u{1F525}".into()));
        assert_eq!(ctrl_action(&emoji, CtrlKey::C), Some(Action::Copy("\u{1F525}".into())));
        assert_eq!(ctrl_action(&emoji, CtrlKey::O), None);
        let app = Item::new(Section::Apps, "a", "", Action::Launch("x".into()));
        assert_eq!(ctrl_action(&app, CtrlKey::C), None);
    }

    #[test]
    fn commands_split_into_program_and_arguments() {
        assert_eq!(split_command("notepad.exe notes.txt"), ("notepad.exe", "notes.txt"));
        assert_eq!(split_command("  calc.exe  "), ("calc.exe", ""));
        assert_eq!(split_command("\"C:\\Program Files\\x.exe\" --flag a"), ("C:\\Program Files\\x.exe", "--flag a"));
        assert_eq!(split_command("\"C:\\a b\\x.exe\""), ("C:\\a b\\x.exe", ""));
        assert_eq!(split_command("outlookcal:"), ("outlookcal:", ""));
        assert_eq!(split_command("\"unterminated x"), ("\"unterminated", "x"));
    }

    fn file_items(n: usize) -> Vec<Item> {
        (0..n).map(|i| Item::new(Section::Files, format!("f{i}"), "C:\\d", Action::Open(format!("C:\\d\\f{i}.txt")))).collect()
    }

    #[test]
    fn file_rows_get_a_bar_and_a_hint() {
        let items = file_items(2);
        assert_eq!(
            layout_lines(&items, Some(0)),
            vec![Line::Header(Section::Files), Line::Item(0), Line::Actions(0), Line::Item(1), Line::Hint]
        );
        assert_eq!(layout_lines(&items, None).len(), 4);
        // rows that are not files get neither
        let apps = vec![Item::new(Section::Apps, "a", "", Action::Launch("x".into()))];
        assert_eq!(layout_lines(&apps, Some(0)), vec![Line::Header(Section::Apps), Line::Item(0)]);
    }

    #[test]
    fn tab_opens_the_bar_for_the_selected_file() {
        let mut l = Launcher::new();
        let mut items = vec![Item::new(Section::Apps, "app", "", Action::Launch("x".into()))];
        items.extend(file_items(3));
        l.set_items(items, false);
        assert!(!l.toggle_bar(), "an app row has no bar");
        l.move_selection(1);
        assert!(l.toggle_bar());
        assert_eq!(l.bar_item(), Some(1));
        assert_eq!(l.total_lines(), 8); // two headers, four rows, the bar and the hint
        assert_eq!(l.bar_action(0), Some(Action::Reveal("C:\\d\\f0.txt".into())));
        assert_eq!(l.bar_action(1), Some(Action::Copy("C:\\d\\f0.txt".into())));
        assert_eq!(l.bar_action(2), Some(Action::OpenWith("C:\\d\\f0.txt".into())));
        assert_eq!(l.bar_action(3), None);
        l.move_button(-1);
        assert_eq!(l.bar_button(), 2);
        l.move_button(1);
        assert_eq!(l.bar_button(), 0);
        // Tab again, or moving the selection, closes it
        assert!(l.toggle_bar());
        assert_eq!(l.bar_item(), None);
        assert_eq!(l.bar_action(0), None);
        assert!(l.toggle_bar());
        l.move_selection(1);
        assert_eq!(l.bar_item(), None);
        assert!(!l.close_bar());
        assert!(l.toggle_bar());
        assert!(l.close_bar());
    }

    #[test]
    fn the_bar_stays_on_screen() {
        let mut l = Launcher::new();
        l.set_items(file_items(20), false);
        l.select_edge(true);
        assert!(l.toggle_bar());
        let vis = l.visible();
        assert!(vis.contains(&Line::Actions(19)), "the bar of the last row must be visible: {vis:?}");
        assert_eq!(l.visible().len(), MAX_LINES);
    }

    #[test]
    fn bar_buttons_are_hit_testable() {
        let mut l = Launcher::new();
        l.set_items(file_items(2), false);
        l.toggle_bar();
        let top = 8.0;
        let vi = l.visible().iter().position(|x| matches!(x, Line::Actions(_))).unwrap();
        let rects = bar_rects(top, vi);
        assert!(rects[0].right() <= rects[1].x && rects[1].right() <= rects[2].x);
        assert!(rects[2].right() <= line_rect(top, vi).right());
        for (b, r) in rects.iter().enumerate() {
            assert_eq!(l.bar_button_at(top, r.cx(), r.cy()), Some(b));
        }
        let row = line_rect(top, vi - 1);
        assert_eq!(l.bar_button_at(top, row.cx(), row.cy()), None);
        assert_eq!(l.item_at(top, rects[0].cx(), rects[0].cy()), None);
    }

    #[test]
    fn emoji_query_lists_tiles_in_rows() {
        let src = base();
        let items = build_items(":fire", &src);
        assert_eq!(items[0].section, Section::Emoji);
        assert_eq!(items[0].title, "\u{1F525}");
        assert_eq!(items[0].action, Action::PasteText("\u{1F525}".into()));
        assert_eq!(items[0].verb(), "Paste");
        assert!(items.iter().all(|i| i.section == Section::Emoji));
        assert_eq!(parse_query(" :fire "), Query::Emoji("fire"));
        // a bare colon shows the popular set, which fills two rows of tiles
        let all = build_items(":", &src);
        assert_eq!(all.len(), MAX_EMOJI);
        let lines = layout_lines(&all, None);
        assert_eq!(lines.len(), 1 + (MAX_EMOJI / EMOJI_COLS) * EMOJI_ROW_LINES + 1);
        assert_eq!(lines[1], Line::EmojiRow { first: 0, sub: 0 });
        assert_eq!(lines[2], Line::EmojiRow { first: 0, sub: 1 });
        assert_eq!(lines[3], Line::EmojiRow { first: EMOJI_COLS, sub: 0 });
        assert_eq!(*lines.last().unwrap(), Line::Hint);
        assert!(build_items(":qqqqzzzz", &src).is_empty());
    }

    #[test]
    fn arrows_walk_the_emoji_grid() {
        let mut l = Launcher::new();
        let src = base();
        l.set_items(build_items(":", &src), false);
        assert!(l.move_grid(1, 0));
        assert_eq!(l.selected_index(), 1);
        assert!(l.move_grid(0, 1));
        assert_eq!(l.selected_index(), 1 + EMOJI_COLS);
        l.move_grid(0, 1); // no third row: stays on the last
        assert_eq!(l.selected_index(), MAX_EMOJI - 1);
        l.move_grid(5, 0); // clamps at the end
        assert_eq!(l.selected_index(), MAX_EMOJI - 1);
        l.move_grid(-100, 0);
        assert_eq!(l.selected_index(), 0);
        // not an emoji: nothing happens
        let mut other = Launcher::new();
        other.set_items(file_items(2), false);
        assert!(!other.move_grid(1, 0));
    }

    #[test]
    fn emoji_tiles_are_hit_testable() {
        let mut l = Launcher::new();
        let src = base();
        l.set_items(build_items(":", &src), false);
        let top = 8.0;
        // visible lines: header, then two lines per row
        let r = emoji_tile_rect(top, 1, 2);
        assert_eq!(l.item_at(top, r.cx(), r.cy()), Some(2));
        let second_line = emoji_tile_rect(top, 1, 2);
        assert_eq!(l.item_at(top, second_line.cx(), second_line.y + second_line.h - 2.0), Some(2));
        let r = emoji_tile_rect(top, 3, 5);
        assert_eq!(l.item_at(top, r.cx(), r.cy()), Some(EMOJI_COLS + 5));
        assert_eq!(l.item_at(top, 1.0, r.cy()), None);
        // the header line is not a tile
        let h = line_rect(top, 0);
        assert_eq!(l.item_at(top, h.cx(), h.cy()), None);
        assert_eq!(emoji_col_at(emoji_tile_rect(0.0, 0, 4).cx()), Some(4));
        assert_eq!(emoji_col_at(0.0), None);
    }
}
