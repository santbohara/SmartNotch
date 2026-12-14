//! Pure calendar logic: an iCalendar (.ics) reader with daily / weekly repetition, the list of
//! upcoming occurrences, the labels shown for them and the "starts soon" alert rule. Fetching the
//! file (disk or HTTPS) lives in `win.rs` and `app.rs`.
//!
//! Times are unix seconds. Floating (zone-less) and `TZID` times are read as the viewer's local
//! time, so only the local UTC offset is needed; a calendar in another zone is shifted by that
//! difference. Repetition other than DAILY and WEEKLY (monthly, yearly, ordinal weekdays such as
//! `BYDAY=2MO`) shows the first occurrence only.

const DAY: i64 = 86_400;
/// Safety valve for malformed or very long-running rules.
const MAX_STEPS: usize = 4000;
/// Calendars bigger than this are not read at all.
pub const MAX_BYTES: usize = 4 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Repeat {
    None,
    Daily { interval: i64 },
    /// `days` is a Monday-first bit mask.
    Weekly { interval: i64, days: u8 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub title: String,
    pub location: String,
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    repeat: Repeat,
    count: Option<usize>,
    until: Option<i64>,
    exdates: Vec<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Occurrence {
    pub title: String,
    pub location: String,
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
}

// ------------------------------------------------------------------ date maths

/// Days since 1970-01-01 of a civil date.
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Monday = 0 .. Sunday = 6.
fn weekday(days: i64) -> i64 {
    (days + 3).rem_euclid(7)
}

// ---------------------------------------------------------------------- source

/// Where the calendar text comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// Nothing configured, or an address that cannot be used (plain http, a port, credentials).
    None,
    /// The signed-in Google account's primary calendar (`agenda_source = google`).
    Google,
    File(String),
    Https { host: String, path: String },
}

pub fn source_of(setting: &str) -> Source {
    let s = setting.trim().trim_matches('"').trim();
    if s.is_empty() {
        return Source::None;
    }
    let lower = s.to_ascii_lowercase();
    if lower == "google" {
        return Source::Google;
    }
    let rest = if lower.starts_with("https://") {
        &s[8..]
    } else if lower.starts_with("webcal://") {
        &s[9..]
    } else if lower.starts_with("http://") || lower.starts_with("webcals://") || lower.starts_with("ftp://") {
        return Source::None;
    } else {
        return Source::File(s.to_string());
    };
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (host, tail) = rest.split_at(split);
    if host.is_empty() || host.contains([':', '@', ' ']) {
        return Source::None;
    }
    let path = if tail.is_empty() {
        "/".to_string()
    } else if tail.starts_with('?') {
        format!("/{tail}")
    } else {
        tail.to_string()
    };
    Source::Https { host: host.to_string(), path }
}

/// Results of the background fetches, picked up by the UI thread. The outer `Option` says whether a
/// result is waiting, the inner one whether the fetch worked.
pub enum AgendaData {
    /// Raw iCalendar text, still to be parsed.
    Ics(String),
    /// Events already expanded by the calendar service.
    Events(Vec<Event>),
}

#[derive(Default)]
pub struct Inbox {
    pub agenda: Option<Option<AgendaData>>,
    pub weather: Option<Option<crate::weather::Weather>>,
    /// The account's calendars (`id`, `name`) from a finished calendar-list read.
    pub calendars: Option<Vec<(String, String)>>,
}

// --------------------------------------------------------------------- parsing

/// Content lines with folded continuations joined.
fn unfold(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.lines() {
        if let Some(rest) = raw.strip_prefix(' ').or_else(|| raw.strip_prefix('\t')) {
            if let Some(last) = out.last_mut() {
                last.push_str(rest);
                continue;
            }
        }
        out.push(raw.to_string());
    }
    out
}

/// `NAME;PARAM=x:value` -> (NAME, value); the colon inside quoted parameters is skipped and the
/// parameters themselves are not needed (times are told apart by their shape).
fn split_line(line: &str) -> Option<(String, &str)> {
    let mut quoted = false;
    let mut colon = None;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ':' if !quoted => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let (head, value) = (&line[..colon], &line[colon + 1..]);
    let name = head.split_once(';').map_or(head, |(n, _)| n);
    Some((name.to_ascii_uppercase(), value))
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') | Some('N') => out.push(' '),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out.trim().to_string()
}

/// `20261202`, `20261202T143000` or `20261202T143000Z` -> (unix seconds, all-day).
fn parse_time(value: &str, offset: i64) -> Option<(i64, bool)> {
    let v = value.trim();
    let num = |a: usize, b: usize| v.get(a..b)?.parse::<i64>().ok();
    let (y, m, d) = (num(0, 4)?, num(4, 6)?, num(6, 8)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    if v.len() == 8 {
        return Some((days * DAY - offset, true));
    }
    if v.as_bytes().get(8) != Some(&b'T') {
        return None;
    }
    let (hh, mm) = (num(9, 11)?, num(11, 13)?);
    let ss = num(13, 15).unwrap_or(0);
    let local = days * DAY + hh * 3600 + mm * 60 + ss;
    Some((if v.ends_with('Z') { local } else { local - offset }, false))
}

/// `PT1H30M`, `P1D`, `P1W` -> seconds.
fn parse_duration(v: &str) -> Option<i64> {
    let v = v.trim().strip_prefix('P')?;
    let (mut total, mut num, mut in_time) = (0i64, String::new(), false);
    for c in v.chars() {
        match c {
            'T' => in_time = true,
            '0'..='9' => num.push(c),
            'W' | 'D' | 'H' | 'M' | 'S' => {
                let n: i64 = num.parse().ok()?;
                num.clear();
                total += n * match (c, in_time) {
                    ('W', _) => 7 * DAY,
                    ('D', _) => DAY,
                    ('H', _) => 3600,
                    ('M', true) => 60,
                    ('S', _) => 1,
                    _ => return None,
                };
            }
            _ => return None,
        }
    }
    Some(total)
}

fn day_bit(code: &str) -> Option<u8> {
    let i = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"].iter().position(|d| *d == code)?;
    Some(1 << i)
}

#[derive(Default)]
struct Draft {
    title: String,
    location: String,
    start: Option<(i64, bool)>,
    end: Option<i64>,
    duration: Option<i64>,
    rrule: Option<String>,
    exdates: Vec<i64>,
    cancelled: bool,
}

impl Draft {
    fn finish(self, offset: i64) -> Option<Event> {
        if self.cancelled {
            return None;
        }
        let (start, all_day) = self.start?;
        let end = match (self.end, self.duration) {
            (Some(e), _) if e >= start => e,
            (_, Some(d)) => start + d,
            _ if all_day => start + DAY,
            _ => start,
        };
        let (mut repeat, mut count, mut until) = (Repeat::None, None, None);
        if let Some(rule) = &self.rrule {
            let (mut freq, mut interval, mut days) = ("", 1i64, 0u8);
            let mut supported = true;
            for part in rule.split(';') {
                let Some((k, v)) = part.split_once('=') else { continue };
                match k.to_ascii_uppercase().as_str() {
                    "FREQ" => freq = if v.eq_ignore_ascii_case("DAILY") { "D" } else if v.eq_ignore_ascii_case("WEEKLY") { "W" } else { "" },
                    "INTERVAL" => interval = v.parse::<i64>().unwrap_or(1).clamp(1, 520),
                    "COUNT" => count = v.parse().ok(),
                    "UNTIL" => until = parse_time(v, offset).map(|(t, all)| if all { t + DAY - 1 } else { t }),
                    "BYDAY" => {
                        for code in v.split(',') {
                            match day_bit(&code.to_ascii_uppercase()) {
                                Some(b) => days |= b,
                                None => supported = false, // ordinal weekdays such as 2MO
                            }
                        }
                    }
                    "BYMONTH" | "BYMONTHDAY" | "BYSETPOS" | "BYYEARDAY" | "BYWEEKNO" => supported = false,
                    _ => {}
                }
            }
            if supported {
                repeat = match freq {
                    "D" if days == 0 => Repeat::Daily { interval },
                    "W" => {
                        let local = start + offset;
                        let own = 1u8 << weekday(local.div_euclid(DAY));
                        Repeat::Weekly { interval, days: if days == 0 { own } else { days } }
                    }
                    _ => Repeat::None,
                };
            }
        }
        Some(Event {
            title: if self.title.is_empty() { "(no title)".to_string() } else { self.title },
            location: self.location,
            start,
            end,
            all_day,
            repeat,
            count,
            until,
            exdates: self.exdates,
        })
    }
}

/// All events of an .ics text. `offset` is the local zone's seconds east of UTC.
pub fn parse(text: &str, offset: i64) -> Vec<Event> {
    let mut events = Vec::new();
    let mut cur: Option<Draft> = None;
    let mut alarm = false;
    for line in unfold(text) {
        let Some((name, value)) = split_line(&line) else { continue };
        match (name.as_str(), value.trim().to_ascii_uppercase().as_str()) {
            ("BEGIN", "VEVENT") => {
                cur = Some(Draft::default());
                alarm = false;
                continue;
            }
            ("BEGIN", "VALARM") => {
                alarm = true;
                continue;
            }
            ("END", "VALARM") => {
                alarm = false;
                continue;
            }
            ("END", "VEVENT") => {
                if let Some(ev) = cur.take().and_then(|d| d.finish(offset)) {
                    events.push(ev);
                }
                continue;
            }
            _ => {}
        }
        let Some(d) = cur.as_mut() else { continue };
        if alarm {
            continue;
        }
        match name.as_str() {
            "SUMMARY" => d.title = unescape(value),
            "LOCATION" => d.location = unescape(value),
            "DTSTART" => d.start = parse_time(value, offset),
            "DTEND" => d.end = parse_time(value, offset).map(|(t, _)| t),
            "DURATION" => d.duration = parse_duration(value),
            "RRULE" => d.rrule = Some(value.trim().to_string()),
            "EXDATE" => d.exdates.extend(value.split(',').filter_map(|v| parse_time(v, offset)).map(|(t, _)| t)),
            "STATUS" => d.cancelled = value.trim().eq_ignore_ascii_case("CANCELLED"),
            _ => {}
        }
    }
    events
}

// ------------------------------------------------------------------ occurrences

impl Event {
    /// A single (non-repeating) event, e.g. one the calendar service already expanded.
    pub fn single(title: &str, location: &str, start: i64, end: i64, all_day: bool) -> Event {
        Event {
            title: if title.trim().is_empty() { "(no title)".to_string() } else { title.trim().to_string() },
            location: location.trim().to_string(),
            start,
            end: end.max(start),
            all_day,
            repeat: Repeat::None,
            count: None,
            until: None,
            exdates: Vec::new(),
        }
    }

    fn duration(&self) -> i64 {
        self.end - self.start
    }

    /// Start times of this event's occurrences that overlap `[from, to)`.
    fn starts_between(&self, from: i64, to: i64, offset: i64) -> Vec<i64> {
        let dur = self.duration();
        let keep = |s: i64, out: &mut Vec<i64>| {
            if s + dur.max(1) > from && s < to && !self.exdates.contains(&s) {
                out.push(s);
            }
        };
        let mut out = Vec::new();
        let past_until = |s: i64| self.until.is_some_and(|u| s > u);
        match self.repeat {
            Repeat::None => keep(self.start, &mut out),
            Repeat::Daily { interval } => {
                let step = interval * DAY;
                let mut k = if self.count.is_some() { 0 } else { ((from - dur - self.start) / step - 1).max(0) };
                for _ in 0..MAX_STEPS {
                    let s = self.start + k * step;
                    if s >= to || past_until(s) || self.count.is_some_and(|c| k as usize >= c) {
                        break;
                    }
                    keep(s, &mut out);
                    k += 1;
                }
            }
            Repeat::Weekly { interval, days } => {
                let local = self.start + offset;
                let first_day = local.div_euclid(DAY);
                let tod = local - first_day * DAY;
                let monday = first_day - weekday(first_day);
                let span = interval * 7;
                let from_day = (from - dur + offset).div_euclid(DAY);
                let mut w = if self.count.is_some() { 0 } else { ((from_day - monday).div_euclid(span) - 1).max(0) };
                let mut seen = 0usize;
                let mut steps = 0;
                'weeks: loop {
                    for d in 0..7 {
                        if days & (1 << d) == 0 {
                            continue;
                        }
                        let day = monday + w * span + d;
                        if day < first_day {
                            continue;
                        }
                        steps += 1;
                        let s = day * DAY + tod - offset;
                        if s >= to || past_until(s) || steps > MAX_STEPS || self.count.is_some_and(|c| seen >= c) {
                            break 'weeks;
                        }
                        seen += 1;
                        keep(s, &mut out);
                    }
                    w += 1;
                }
            }
        }
        out
    }
}

/// Occurrences that are running or start within the next `horizon_days`, soonest first.
pub fn upcoming(events: &[Event], now: i64, offset: i64, horizon_days: i64, limit: usize) -> Vec<Occurrence> {
    let to = now + horizon_days * DAY;
    let mut out: Vec<Occurrence> = events
        .iter()
        .flat_map(|e| {
            e.starts_between(now, to, offset).into_iter().map(move |s| Occurrence {
                title: e.title.clone(),
                location: e.location.clone(),
                start: s,
                end: s + e.duration(),
                all_day: e.all_day,
            })
        })
        .collect();
    out.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.title.cmp(&b.title)));
    out.truncate(limit);
    out
}

// ------------------------------------------------------------------ month grid

/// First column of the Agenda tab's month grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WeekStart {
    Monday,
    Sunday,
}

/// One cell of the Agenda tab's month grid. `day == 0` pads the first / last week;
/// `events` counts the occurrences that start that day.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MonthDay {
    pub day: u8,
    pub events: u8,
    pub today: bool,
}

/// Column `first` (a Monday-first weekday 0-6) sits in, for the chosen grid start.
fn lead_days(first: i64, start: WeekStart) -> i64 {
    match start {
        WeekStart::Monday => weekday(first),
        WeekStart::Sunday => (weekday(first) + 1).rem_euclid(7),
    }
}

/// Single-letter weekday headers for the month grid, in the order its columns run.
pub fn weekday_letters(start: WeekStart) -> [&'static str; 7] {
    const MONDAY_FIRST: [&str; 7] = ["M", "T", "W", "T", "F", "S", "S"];
    match start {
        WeekStart::Monday => MONDAY_FIRST,
        WeekStart::Sunday => {
            let mut out = MONDAY_FIRST;
            out.rotate_right(1);
            out
        }
    }
}

/// Six weeks (42 cells) of `month`, starting on `week_start`, with today marked and a count per day.
pub fn month_grid(events: &[Event], year: i64, month: i64, now: i64, offset: i64, week_start: WeekStart) -> Vec<MonthDay> {
    let month = month.clamp(1, 12);
    let first = days_from_civil(year, month, 1);
    let next = if month == 12 { days_from_civil(year + 1, 1, 1) } else { days_from_civil(year, month + 1, 1) };
    let len = (next - first).max(28);
    let lead = lead_days(first, week_start);
    let today = (now + offset).div_euclid(DAY);
    let mut out: Vec<MonthDay> = (0..42)
        .map(|i| {
            let d = i as i64 - lead + 1;
            MonthDay {
                day: if (1..=len).contains(&d) { d as u8 } else { 0 },
                events: 0,
                today: first + d - 1 == today,
            }
        })
        .collect();
    let from = (first - 7) * DAY - offset;
    for o in upcoming(events, from, offset, len + 14, 400) {
        let d = (o.start + offset).div_euclid(DAY) - first;
        if (0..len).contains(&d) {
            let cell = &mut out[(lead + d) as usize];
            cell.events = cell.events.saturating_add(1);
        }
    }
    out
}

/// Number of weeks the grid actually needs (4-6), so the cells can grow on a short month.
pub fn weeks(cells: &[MonthDay]) -> usize {
    match cells.iter().rposition(|c| c.day != 0) {
        Some(i) => (i / 7 + 1).clamp(4, 6),
        None => 5,
    }
}

/// The occurrences that run or start on the civil date, soonest first.
pub fn on_day(events: &[Event], year: i64, month: i64, day: i64, offset: i64, limit: usize) -> Vec<Occurrence> {
    let start = days_from_civil(year, month.clamp(1, 12), day.clamp(1, 31)) * DAY - offset;
    upcoming(events, start, offset, 1, limit)
}

/// "Dec 2026".
pub fn month_title(year: i64, month: i64) -> String {
    format!("{} {year}", MONTHS[(month.clamp(1, 12) - 1) as usize])
}

/// "Wed 3 Dec" for a day count since 1970-01-01.
pub fn date_title(days: i64) -> String {
    let (_, m, d) = civil_from_days(days);
    format!("{} {d} {}", DAYS[weekday(days) as usize], MONTHS[(m - 1) as usize])
}

// ---------------------------------------------------------------------- labels

const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// "14:05" (`h24`) or "2:05 PM".
pub(crate) fn clock(t: i64, offset: i64, h24: bool) -> String {
    let s = (t + offset).rem_euclid(DAY);
    let (h, m) = (s / 3600, s % 3600 / 60);
    if h24 {
        format!("{h:02}:{m:02}")
    } else {
        let h12 = match h % 12 {
            0 => 12,
            x => x,
        };
        format!("{h12}:{m:02} {}", if h < 12 { "AM" } else { "PM" })
    }
}

/// The day column of an agenda row: "Today", "Tomorrow", "Sat" within the week, else "14 Dec".
pub fn day_label(o: &Occurrence, now: i64, offset: i64) -> String {
    let today = (now + offset).div_euclid(DAY);
    let day = (o.start + offset).div_euclid(DAY);
    if day <= today {
        "Today".to_string()
    } else if day == today + 1 {
        "Tomorrow".to_string()
    } else if day < today + 7 {
        DAYS[weekday(day) as usize].to_string()
    } else {
        let (_, m, d) = civil_from_days(day);
        format!("{d} {}", MONTHS[(m - 1) as usize])
    }
}

/// The time column of an agenda row: "Now" while it runs, "All day", else the start time
/// (`h24` picks between a 24-hour clock and a 12-hour one with AM/PM).
pub fn time_label(o: &Occurrence, now: i64, offset: i64, h24: bool) -> String {
    if o.all_day {
        "All day".to_string()
    } else if o.start <= now && o.end > now {
        "Now".to_string()
    } else {
        clock(o.start, offset, h24)
    }
}

/// "in 25 min", "in 2 h", "in 1 h 5 min", "now".
pub fn starts_in(start: i64, now: i64) -> String {
    let mins = ((start - now).max(0) + 59) / 60;
    match (mins / 60, mins % 60) {
        (0, 0) => "now".to_string(),
        (0, m) => format!("in {m} min"),
        (h, 0) => format!("in {h} h"),
        (h, m) => format!("in {h} h {m} min"),
    }
}

// ---------------------------------------------------------------------- alerts

/// The next timed occurrence that has not been announced yet: when to announce it (`at`) and which.
#[derive(Clone, Debug, PartialEq)]
pub struct Alert {
    pub at: i64,
    pub occ: Occurrence,
}

/// `alerted` holds the start times already announced. An event whose lead window has begun
/// (`at <= now`) is returned with its `at` in the past so the caller fires it immediately.
pub fn pending_alert(occs: &[Occurrence], now: i64, lead: i64, alerted: &[i64]) -> Option<Alert> {
    occs.iter()
        .filter(|o| !o.all_day && o.start > now && !alerted.contains(&o.start))
        .map(|o| Alert { at: o.start - lead, occ: o.clone() })
        .min_by_key(|a| a.at)
}

// --------------------------------------------------------------------- snooze

/// An Agenda peek the user snoozed instead of letting it time out. Kept in memory only: a
/// restart drops it, and the event (still upcoming) simply gets its normal lead-time alert again.
#[derive(Clone, Debug, PartialEq)]
pub struct Snooze {
    pub occ: Occurrence,
    pub until: i64,
}

/// The unix time a "Snooze 5 / Snooze 10" press wakes the peek back up.
pub fn snooze_until(now: i64, minutes: u32) -> i64 {
    now + minutes as i64 * 60
}

/// Snoozed peeks whose wake time has arrived, earliest start first. The caller is expected to
/// remove the ones it takes from its own list; this does not mutate `snoozed`.
pub fn due_snoozes(snoozed: &[Snooze], now: i64) -> Vec<Occurrence> {
    let mut due: Vec<Occurrence> = snoozed.iter().filter(|s| s.until <= now).map(|s| s.occ.clone()).collect();
    due.sort_by_key(|o| o.start);
    due
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFF: i64 = 3600; // UTC+1

    fn t(y: i64, m: i64, d: i64, hh: i64, mm: i64) -> i64 {
        days_from_civil(y, m, d) * DAY + hh * 3600 + mm * 60 - OFF
    }

    fn cal(body: &str) -> String {
        format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n{body}END:VCALENDAR\r\n")
    }

    #[test]
    fn sources() {
        assert_eq!(source_of("  "), Source::None);
        assert_eq!(source_of(" Google "), Source::Google);
        assert_eq!(source_of(r#""C:\Cal\me.ics""#), Source::File(r"C:\Cal\me.ics".into()));
        assert_eq!(
            source_of("https://calendar.example.com/ical/abc/basic.ics"),
            Source::Https { host: "calendar.example.com".into(), path: "/ical/abc/basic.ics".into() }
        );
        assert_eq!(
            source_of("webcal://cal.example.com?id=7"),
            Source::Https { host: "cal.example.com".into(), path: "/?id=7".into() }
        );
        assert_eq!(source_of("HTTPS://a.b"), Source::Https { host: "a.b".into(), path: "/".into() });
        assert_eq!(source_of("http://a.b/x.ics"), Source::None);
        assert_eq!(source_of("https://user@a.b/x.ics"), Source::None);
        assert_eq!(source_of("https://a.b:8443/x.ics"), Source::None);
    }

    #[test]
    fn civil_round_trip() {
        for d in [-800_000, -1, 0, 1, 11_000, 20_790, 800_000] {
            let (y, m, dd) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(weekday(0), 3, "1970-01-01 was a Thursday");
        assert_eq!(weekday(days_from_civil(2026, 12, 2)), 2, "Wednesday");
    }

    #[test]
    fn plain_event_with_all_time_forms() {
        let ics = cal("BEGIN:VEVENT\r\nSUMMARY:Standup\r\nDTSTART:20261202T090000Z\r\nDTEND:20261202T093000Z\r\nLOCATION:Room 4\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nSUMMARY:Local\r\nDTSTART;TZID=Europe/Brussels:20261202T140000\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nSUMMARY:Holiday\r\nDTSTART;VALUE=DATE:20261225\r\nEND:VEVENT\r\n");
        let ev = parse(&ics, OFF);
        assert_eq!(ev.len(), 3);
        assert_eq!((ev[0].title.as_str(), ev[0].location.as_str()), ("Standup", "Room 4"));
        assert_eq!(ev[0].start, t(2026, 12, 2, 10, 0));
        assert_eq!(ev[0].end - ev[0].start, 1800);
        assert_eq!(ev[1].start, t(2026, 12, 2, 14, 0));
        assert_eq!(ev[1].end, ev[1].start);
        assert!(ev[2].all_day);
        assert_eq!(ev[2].start, t(2026, 12, 25, 0, 0));
        assert_eq!(ev[2].end - ev[2].start, DAY);
    }

    #[test]
    fn folding_escapes_and_quoted_params() {
        let ics = cal("BEGIN:VEVENT\r\nSUMMARY:Lunch\\, with\r\n  Anna\\; bring\\nnotes\r\nDTSTART;TZID=\"(UTC+01:00) Brussels\":20261202T120000\r\nEND:VEVENT\r\n");
        let ev = parse(&ics, OFF);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].title, "Lunch, with Anna; bring notes");
        assert_eq!(ev[0].start, t(2026, 12, 2, 12, 0));
    }

    #[test]
    fn alarms_cancelled_and_broken_events_are_skipped() {
        let ics = cal("BEGIN:VEVENT\r\nSUMMARY:A\r\nDTSTART:20261202T090000Z\r\nBEGIN:VALARM\r\nSUMMARY:Alarm\r\nDTSTART:20000101T000000Z\r\nEND:VALARM\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nSUMMARY:Gone\r\nSTATUS:CANCELLED\r\nDTSTART:20261203T090000Z\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nSUMMARY:No start\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nSUMMARY:Bad\r\nDTSTART:2026-12-02\r\nEND:VEVENT\r\n");
        let ev = parse(&ics, 0);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].title, "A");
        assert_eq!(ev[0].start, t(2026, 12, 2, 10, 0));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("PT1H30M"), Some(5400));
        assert_eq!(parse_duration("P1D"), Some(DAY));
        assert_eq!(parse_duration("P1W"), Some(7 * DAY));
        assert_eq!(parse_duration("PT45M"), Some(2700));
        assert_eq!(parse_duration("1H"), None);
        let ev = parse(&cal("BEGIN:VEVENT\r\nSUMMARY:D\r\nDTSTART:20261202T090000Z\r\nDURATION:PT2H\r\nEND:VEVENT\r\n"), 0);
        assert_eq!(ev[0].end - ev[0].start, 7200);
    }

    fn occ_days(events: &[Event], from: i64, days: i64) -> Vec<i64> {
        upcoming(events, from, OFF, days, 500).iter().map(|o| o.start).collect()
    }

    #[test]
    fn daily_with_count_until_and_exdate() {
        let base = "BEGIN:VEVENT\r\nSUMMARY:Daily\r\nDTSTART:20261201T080000Z\r\n";
        let ev = parse(&cal(&format!("{base}RRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\n")), OFF);
        let got = occ_days(&ev, t(2026, 11, 1, 0, 0), 60);
        assert_eq!(got, vec![t(2026, 12, 1, 9, 0), t(2026, 12, 2, 9, 0), t(2026, 12, 3, 9, 0)]);

        let ev = parse(&cal(&format!("{base}RRULE:FREQ=DAILY;INTERVAL=2;UNTIL=20261207T000000Z\r\nEND:VEVENT\r\n")), OFF);
        let got = occ_days(&ev, t(2026, 11, 1, 0, 0), 60);
        assert_eq!(got, vec![t(2026, 12, 1, 9, 0), t(2026, 12, 3, 9, 0), t(2026, 12, 5, 9, 0)]);

        let ev = parse(&cal(&format!("{base}RRULE:FREQ=DAILY;COUNT=4\r\nEXDATE:20261202T080000Z\r\nEND:VEVENT\r\n")), OFF);
        let got = occ_days(&ev, t(2026, 11, 1, 0, 0), 60);
        assert_eq!(got.len(), 3);
        assert!(!got.contains(&t(2026, 12, 2, 9, 0)));
    }

    #[test]
    fn open_ended_daily_skips_ahead_correctly() {
        let ev = parse(&cal("BEGIN:VEVENT\r\nSUMMARY:D\r\nDTSTART:20200101T080000Z\r\nRRULE:FREQ=DAILY\r\nEND:VEVENT\r\n"), OFF);
        let now = t(2026, 12, 2, 12, 0);
        let got = occ_days(&ev, now, 3);
        assert_eq!(got, vec![t(2026, 12, 3, 9, 0), t(2026, 12, 4, 9, 0), t(2026, 12, 5, 9, 0)]);
    }

    #[test]
    fn weekly_byday_and_interval() {
        // Mondays and Wednesdays, every second week, starting Mon 2026-11-30
        let ev = parse(
            &cal("BEGIN:VEVENT\r\nSUMMARY:W\r\nDTSTART:20261130T080000Z\r\nRRULE:FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE\r\nEND:VEVENT\r\n"),
            OFF,
        );
        let got = occ_days(&ev, t(2026, 11, 29, 0, 0), 30);
        assert_eq!(
            got,
            vec![t(2026, 11, 30, 9, 0), t(2026, 12, 2, 9, 0), t(2026, 12, 14, 9, 0), t(2026, 12, 16, 9, 0), t(2026, 12, 28, 9, 0)]
        );
        // The same rule seen from far in the future must agree with the brute-force walk.
        let late = t(2027, 3, 1, 0, 0);
        let all = occ_days(&ev, t(2026, 11, 29, 0, 0), 200);
        let tail: Vec<i64> = all.iter().copied().filter(|&s| s + 1 > late).take(4).collect();
        assert_eq!(occ_days(&ev, late, 40).into_iter().take(4).collect::<Vec<_>>(), tail);
    }

    #[test]
    fn weekly_without_byday_uses_the_start_weekday_and_count() {
        let ev = parse(&cal("BEGIN:VEVENT\r\nSUMMARY:W\r\nDTSTART:20261202T080000Z\r\nRRULE:FREQ=WEEKLY;COUNT=3\r\nEND:VEVENT\r\n"), OFF);
        let got = occ_days(&ev, t(2026, 12, 1, 0, 0), 100);
        assert_eq!(got, vec![t(2026, 12, 2, 9, 0), t(2026, 12, 9, 9, 0), t(2026, 12, 16, 9, 0)]);
    }

    #[test]
    fn weekly_count_with_byday_counts_every_day() {
        let ev = parse(&cal("BEGIN:VEVENT\r\nSUMMARY:W\r\nDTSTART:20261202T080000Z\r\nRRULE:FREQ=WEEKLY;BYDAY=WE,FR;COUNT=3\r\nEND:VEVENT\r\n"), OFF);
        let got = occ_days(&ev, t(2026, 12, 1, 0, 0), 100);
        assert_eq!(got, vec![t(2026, 12, 2, 9, 0), t(2026, 12, 4, 9, 0), t(2026, 12, 9, 9, 0)]);
    }

    #[test]
    fn unsupported_rules_keep_the_first_occurrence_only() {
        for rule in ["FREQ=MONTHLY", "FREQ=YEARLY", "FREQ=WEEKLY;BYDAY=2MO", "FREQ=DAILY;BYMONTH=12"] {
            let ics = cal(&format!("BEGIN:VEVENT\r\nSUMMARY:M\r\nDTSTART:20261202T080000Z\r\nRRULE:{rule}\r\nEND:VEVENT\r\n"));
            let ev = parse(&ics, OFF);
            assert_eq!(occ_days(&ev, t(2026, 12, 1, 0, 0), 400), vec![t(2026, 12, 2, 9, 0)], "{rule}");
        }
    }

    #[test]
    fn upcoming_is_sorted_limited_and_keeps_running_events() {
        let ics = cal("BEGIN:VEVENT\r\nSUMMARY:Later\r\nDTSTART:20261203T090000Z\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nSUMMARY:Running\r\nDTSTART:20261202T110000Z\r\nDTEND:20261202T130000Z\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nSUMMARY:Over\r\nDTSTART:20261202T080000Z\r\nDTEND:20261202T090000Z\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nSUMMARY:Soon\r\nDTSTART:20261202T150000Z\r\nEND:VEVENT\r\n");
        let ev = parse(&ics, OFF);
        let now = t(2026, 12, 2, 13, 0);
        let up = upcoming(&ev, now, OFF, 7, 10);
        let names: Vec<&str> = up.iter().map(|o| o.title.as_str()).collect();
        assert_eq!(names, ["Running", "Soon", "Later"]);
        assert_eq!(upcoming(&ev, now, OFF, 7, 2).len(), 2);
        assert_eq!(upcoming(&ev, now, OFF, 0, 10).len(), 1, "only the running one");
    }

    #[test]
    fn labels() {
        let now = t(2026, 12, 2, 13, 0); // Wednesday
        let o = |start: i64, all_day: bool| Occurrence { title: "x".into(), location: String::new(), start, end: start + 3600, all_day };
        let day = |x: i64, all: bool| day_label(&o(x, all), now, OFF);
        let time = |x: i64, all: bool| time_label(&o(x, all), now, OFF, true);
        assert_eq!(time(t(2026, 12, 2, 12, 30), false), "Now");
        assert_eq!(time(t(2026, 12, 2, 15, 5), false), "15:05");
        assert_eq!(time(t(2026, 12, 3, 9, 0), true), "All day");
        assert_eq!(time_label(&o(t(2026, 12, 2, 15, 5), false), now, OFF, false), "3:05 PM");
        assert_eq!(time_label(&o(t(2026, 12, 3, 0, 5), false), now, OFF, false), "12:05 AM");
        assert_eq!(time_label(&o(t(2026, 12, 3, 12, 5), false), now, OFF, false), "12:05 PM");
        assert_eq!(day(t(2026, 12, 2, 12, 30), false), "Today", "a running event belongs to today");
        assert_eq!(day(t(2026, 12, 2, 15, 5), false), "Today");
        assert_eq!(day(t(2026, 12, 3, 9, 0), false), "Tomorrow");
        assert_eq!(day(t(2026, 12, 5, 9, 0), false), "Sat");
        assert_eq!(day(t(2026, 12, 14, 18, 45), false), "14 Dec");
        assert_eq!(day(t(2026, 12, 25, 0, 0), true), "25 Dec");
    }

    #[test]
    fn month_grid_week_start_shifts_the_grid() {
        // Dec 1 2026 is a Tuesday.
        let mon = month_grid(&[], 2026, 12, 0, 0, WeekStart::Monday);
        let sun = month_grid(&[], 2026, 12, 0, 0, WeekStart::Sunday);
        assert_eq!(mon.iter().position(|c| c.day == 1), Some(1), "Tue is column 1 of a Monday-first week");
        assert_eq!(sun.iter().position(|c| c.day == 1), Some(2), "Tue is column 2 of a Sunday-first week");
    }

    #[test]
    fn weekday_letters_rotate() {
        assert_eq!(weekday_letters(WeekStart::Monday), ["M", "T", "W", "T", "F", "S", "S"]);
        assert_eq!(weekday_letters(WeekStart::Sunday), ["S", "M", "T", "W", "T", "F", "S"]);
    }

    #[test]
    fn starts_in_text() {
        assert_eq!(starts_in(1000, 1000), "now");
        assert_eq!(starts_in(1000 + 61, 1000), "in 2 min");
        assert_eq!(starts_in(1000 + 600, 1000), "in 10 min");
        assert_eq!(starts_in(1000 + 3600, 1000), "in 1 h");
        assert_eq!(starts_in(1000 + 3900, 1000), "in 1 h 5 min");
        assert_eq!(starts_in(500, 1000), "now");
    }

    #[test]
    fn alert_rule() {
        let now = 10_000;
        let o = |start: i64, all_day: bool| Occurrence { title: format!("e{start}"), location: String::new(), start, end: start + 60, all_day };
        let occs = [o(now + 300, false), o(now + 5000, false), o(now + 100, true)];
        let a = pending_alert(&occs, now, 600, &[]).unwrap();
        assert_eq!((a.at, a.occ.start), (now - 300, now + 300), "inside the lead window: due now");
        let a = pending_alert(&occs, now, 600, &[now + 300]).unwrap();
        assert_eq!((a.at, a.occ.start), (now + 4400, now + 5000));
        assert_eq!(pending_alert(&occs, now, 600, &[now + 300, now + 5000]), None, "all-day events never alert");
        assert_eq!(pending_alert(&[o(now - 5, false)], now, 600, &[]), None, "already started");
    }

    #[test]
    fn snooze_until_adds_minutes() {
        assert_eq!(snooze_until(1_000, 5), 1_300);
        assert_eq!(snooze_until(1_000, 10), 1_600);
        assert_eq!(snooze_until(0, 0), 0);
    }

    #[test]
    fn due_snoozes_filters_and_sorts_by_start() {
        let o = |start: i64| Occurrence { title: format!("e{start}"), location: String::new(), start, end: start + 60, all_day: false };
        let snoozed = vec![
            Snooze { occ: o(100), until: 1_000 }, // later start, due first
            Snooze { occ: o(50), until: 500 },
        ];
        assert!(due_snoozes(&snoozed, 400).is_empty(), "neither is due yet");
        assert_eq!(due_snoozes(&snoozed, 500), vec![o(50)], "only the one whose wake time arrived");
        assert_eq!(due_snoozes(&snoozed, 1_000), vec![o(50), o(100)], "both due, earliest occurrence first");
        assert!(due_snoozes(&[], 1_000).is_empty());
    }
}
