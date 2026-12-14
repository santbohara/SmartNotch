//! Which display(s) the island lives on, and when it gets out of the way. No OS calls, so it is
//! unit-tested; `win.rs` lists the monitors and owns the windows.

use std::time::{Duration, Instant};

/// One connected monitor. Coordinates are physical pixels on the virtual desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Monitor {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub dpi: u32,
    /// Windows' main display.
    pub primary: bool,
    /// The `n` of the device name `\\.\DISPLAYn`: what the list is ordered by.
    pub device: u32,
    /// The `HMONITOR`, to match it against the monitor a window is on.
    pub handle: isize,
}

impl Monitor {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    /// Does a window with these edges cover the whole monitor?
    pub fn covered_by(&self, left: i32, top: i32, right: i32, bottom: i32) -> bool {
        left <= self.left && top <= self.top && right >= self.right && bottom >= self.bottom
    }
}

/// The `display` setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Choice {
    /// Windows' main display, whichever that is.
    #[default]
    Main,
    /// The n-th display (from 1), in Windows' device order.
    Nth(u8),
    /// A pill on every display; the one on the pointer's display is the island you can use.
    All,
}

impl Choice {
    pub fn parse(v: &str) -> Choice {
        let v = v.trim();
        if v.eq_ignore_ascii_case("all") {
            return Choice::All;
        }
        match v.parse::<u8>() {
            Ok(n) if n >= 1 => Choice::Nth(n),
            _ => Choice::Main,
        }
    }

    pub fn render(self) -> String {
        match self {
            Choice::Main => "main".to_string(),
            Choice::Nth(n) => n.to_string(),
            Choice::All => "all".to_string(),
        }
    }
}

/// Put the monitors in the order `Choice::Nth` counts them in.
pub fn sort(monitors: &mut [Monitor]) {
    monitors.sort_by_key(|m| (m.device, m.left, m.top));
}

/// Position of Windows' main display in the list.
pub fn main_index(monitors: &[Monitor]) -> usize {
    monitors.iter().position(|m| m.primary).unwrap_or(0)
}

/// The monitor under a screen position.
pub fn index_at(monitors: &[Monitor], x: i32, y: i32) -> Option<usize> {
    monitors.iter().position(|m| m.contains(x, y))
}

/// The monitor the island belongs on. A display that is not connected falls back to the main one.
/// `pointer` only matters for `All`.
pub fn target(choice: Choice, monitors: &[Monitor], pointer: (i32, i32)) -> usize {
    let main = main_index(monitors);
    match choice {
        Choice::Main => main,
        Choice::Nth(n) => {
            let i = (n as usize).saturating_sub(1);
            if i < monitors.len() {
                i
            } else {
                main
            }
        }
        Choice::All => index_at(monitors, pointer.0, pointer.1).unwrap_or(main),
    }
}

/// Where a full-screen app is, i.e. which displays the island must keep off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Blocked {
    #[default]
    Nowhere,
    /// The monitor with this handle.
    On(isize),
    /// Somewhere that cannot be pinned down (presentation mode): every display.
    Everywhere,
}

impl Blocked {
    pub fn covers(self, m: &Monitor) -> bool {
        match self {
            Blocked::Nowhere => false,
            Blocked::On(h) => m.handle == h,
            Blocked::Everywhere => true,
        }
    }
}

/// The `visibility` setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Visibility {
    /// Always in front.
    #[default]
    OnTop,
    /// Slid off the screen until the pointer pushes against the edge (or a peek arrives).
    AutoHide,
    /// Like `AutoHide`, but only on a display with a maximized window.
    HideMaximized,
    /// In place, but under other windows; in front only while it is open.
    Behind,
}

impl Visibility {
    pub const ALL: [Visibility; 4] = [Visibility::OnTop, Visibility::AutoHide, Visibility::HideMaximized, Visibility::Behind];

    pub fn parse(v: &str) -> Visibility {
        match v.trim().to_ascii_lowercase().as_str() {
            "autohide" | "auto-hide" | "auto" => Visibility::AutoHide,
            "maximized" | "maximised" => Visibility::HideMaximized,
            "behind" | "bottom" => Visibility::Behind,
            _ => Visibility::OnTop,
        }
    }

    pub fn render(self) -> &'static str {
        match self {
            Visibility::OnTop => "top",
            Visibility::AutoHide => "autohide",
            Visibility::HideMaximized => "maximized",
            Visibility::Behind => "behind",
        }
    }

    /// Does the app need to know what other programs' windows are doing?
    pub fn watches_windows(self) -> bool {
        matches!(self, Visibility::HideMaximized | Visibility::Behind)
    }
}

/// What other programs' windows are doing, as monitor handles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Desk {
    /// Monitors with a maximized window.
    pub maximized: Vec<isize>,
    /// Monitors with a window where the pill is.
    pub covered: Vec<isize>,
}

/// How long the pointer must push against the screen edge to pull a hidden pill out.
pub const REVEAL_DWELL: Duration = Duration::from_millis(150);

/// Whether the pointer has pulled a hidden pill out.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reveal {
    out: bool,
    /// Since when the pointer has been doing what would change `out`.
    since: Option<Instant>,
}

impl Reveal {
    pub fn is_out(&self) -> bool {
        self.out
    }

    /// `at_edge`: the pointer is on the screen edge over the pill. `over`: it is on the pill's
    /// zone. `linger`: how long the pill stays after the pointer left.
    pub fn update(&mut self, now: Instant, at_edge: bool, over: bool, linger: Duration) {
        let changing = if self.out { !over } else { at_edge };
        if !changing {
            self.since = None;
            return;
        }
        let since = *self.since.get_or_insert(now);
        if now.saturating_duration_since(since) >= self.wait(linger) {
            self.out = !self.out;
            self.since = None;
        }
    }

    /// The island is open: the pill counts as out until the pointer leaves it again.
    pub fn hold(&mut self) {
        self.out = true;
        self.since = None;
    }

    pub fn reset(&mut self) {
        *self = Reveal::default();
    }

    /// When `update` has to run again even if nothing else happens.
    pub fn deadline(&self, linger: Duration) -> Option<Instant> {
        self.since.map(|t| t + self.wait(linger))
    }

    fn wait(&self, linger: Duration) -> Duration {
        if self.out {
            linger
        } else {
            REVEAL_DWELL
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Main display in the middle of a row, a second one to its left, a third to its right.
    fn three() -> Vec<Monitor> {
        let m = |left: i32, device: u32, primary: bool| Monitor {
            left,
            top: 0,
            right: left + 1920,
            bottom: 1080,
            dpi: 96,
            primary,
            device,
            handle: device as isize * 10,
        };
        let mut v = vec![m(1920, 3, false), m(0, 1, true), m(-1920, 2, false)];
        sort(&mut v);
        v
    }

    #[test]
    fn choice_round_trips_and_rejects_junk() {
        for c in [Choice::Main, Choice::Nth(1), Choice::Nth(4), Choice::All] {
            assert_eq!(Choice::parse(&c.render()), c);
        }
        assert_eq!(Choice::parse(" ALL "), Choice::All);
        assert_eq!(Choice::parse("0"), Choice::Main);
        assert_eq!(Choice::parse("left"), Choice::Main);
    }

    #[test]
    fn numbers_follow_device_order() {
        let v = three();
        assert_eq!(v.iter().map(|m| m.device).collect::<Vec<_>>(), [1, 2, 3]);
    }

    #[test]
    fn target_follows_the_choice() {
        let v = three();
        assert_eq!(target(Choice::Main, &v, (2000, 10)), 0);
        assert_eq!(target(Choice::Nth(3), &v, (0, 0)), 2);
        assert_eq!(target(Choice::All, &v, (-5, 10)), 1);
        assert_eq!(target(Choice::All, &v, (2000, 10)), 2);
    }

    #[test]
    fn a_missing_display_falls_back_to_the_main_one() {
        let v = three();
        assert_eq!(target(Choice::Nth(5), &v, (0, 0)), 0);
        assert_eq!(target(Choice::All, &v, (9000, 9000)), 0);
    }

    #[test]
    fn visibility_round_trips_and_rejects_junk() {
        for v in Visibility::ALL {
            assert_eq!(Visibility::parse(v.render()), v);
        }
        assert_eq!(Visibility::parse(" Bottom "), Visibility::Behind);
        assert_eq!(Visibility::parse("sometimes"), Visibility::OnTop);
    }

    #[test]
    fn a_hidden_pill_needs_a_push_on_the_edge_and_lingers_after() {
        let (t, linger) = (Instant::now(), Duration::from_millis(450));
        let at = |ms: u64| t + Duration::from_millis(ms);
        let mut r = Reveal::default();
        // passing over the pill's zone, below the edge, does nothing
        r.update(at(0), false, true, linger);
        assert!(!r.is_out() && r.deadline(linger).is_none());
        // a brush against the edge is not enough
        r.update(at(10), true, true, linger);
        assert_eq!(r.deadline(linger), Some(at(10) + REVEAL_DWELL));
        r.update(at(60), false, true, linger);
        r.update(at(300), true, true, linger);
        assert!(!r.is_out());
        // resting there is
        r.update(at(450), true, true, linger);
        assert!(r.is_out());
        // it stays while the pointer is on it, and for a moment after
        r.update(at(2000), false, true, linger);
        r.update(at(2100), false, false, linger);
        r.update(at(2300), false, false, linger);
        assert!(r.is_out());
        r.update(at(2550), false, false, linger);
        assert!(!r.is_out());
    }

    #[test]
    fn an_opened_island_counts_as_pulled_out() {
        let mut r = Reveal::default();
        r.hold();
        assert!(r.is_out());
        r.reset();
        assert!(!r.is_out());
    }

    #[test]
    fn full_screen_blocks_only_its_own_display() {
        let v = three();
        let on = Blocked::On(v[1].handle);
        assert!(on.covers(&v[1]) && !on.covers(&v[0]));
        assert!(Blocked::Everywhere.covers(&v[0]));
        assert!(!Blocked::Nowhere.covers(&v[0]));
        assert!(v[0].covered_by(0, 0, 1920, 1080));
        assert!(!v[0].covered_by(0, 0, 1920, 1040));
    }
}
