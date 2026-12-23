//! The clock chime's timing and wording: when it is due, when it stays quiet and what is said.
//! Pure: the app supplies the local time, `speech.rs` turns the words into sound.

/// A chime noticed later than this many seconds after its moment (the computer was asleep) is
/// skipped instead of announced late.
const GRACE_SECS: i64 = 30;
/// Two chimes are never closer together than this, even when the clock is set back a little.
const MIN_GAP_MS: u64 = 60_000;

/// Why a clock chime was not heard as it should have been.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The sound volume is 0.
    Muted,
    /// The system could not speak; the tone played instead.
    NoVoice,
    /// No program (Linux) that plays sounds could be started.
    NoPlayer,
    /// The sound system reported an error.
    Failed,
}

impl Problem {
    /// Shown in place of the label of the settings row that was clicked.
    pub fn short(self) -> &'static str {
        match self {
            Problem::Muted => "Volume is muted",
            Problem::NoVoice => "No voice, tone only",
            Problem::NoPlayer => "No sound player",
            Problem::Failed => "Playback failed",
        }
    }

    /// The two lines of the peek.
    pub fn peek(self) -> (&'static str, &'static str) {
        match self {
            Problem::Muted => ("Clock chime is muted", "Raise the volume in Settings"),
            Problem::NoVoice if cfg!(windows) => ("Clock chime has no voice", "Add one in Windows settings"),
            Problem::NoVoice => ("Clock chime has no voice", "Install flite to hear it"),
            Problem::NoPlayer => ("Clock chime can't play", "Install pw-play or paplay"),
            Problem::Failed => ("Clock chime can't play", "The sound system failed"),
        }
    }
}

/// Notices when the local clock passes a multiple of the chosen interval.
#[derive(Debug, Default)]
pub struct Chime {
    /// Interval in minutes and the number of the interval the clock was last seen in.
    seen: Option<(u32, i64)>,
    last_ms: Option<u64>,
}

impl Chime {
    /// Call regularly with the local time in seconds and a monotonic clock in milliseconds.
    /// Returns true once per boundary. `every` is in minutes and divides a day; 0 = off.
    pub fn tick(&mut self, every: u32, local: i64, now_ms: u64) -> bool {
        if every == 0 {
            self.seen = None;
            return false;
        }
        let len = every as i64 * 60;
        let slot = local.div_euclid(len);
        let before = self.seen.replace((every, slot));
        // Just started, or the interval was changed: wait for the next boundary.
        if !before.is_some_and(|(e, s)| e == every && s != slot) {
            return false;
        }
        if local.rem_euclid(len) > GRACE_SECS || self.last_ms.is_some_and(|t| now_ms.saturating_sub(t) < MIN_GAP_MS) {
            return false;
        }
        self.last_ms = Some(now_ms);
        true
    }
}

/// Milliseconds until the next boundary, for a local time in milliseconds. `None` while off.
pub fn next_wake_ms(every: u32, local_ms: i64) -> Option<u64> {
    let len = every as i64 * 60_000;
    (len > 0).then(|| (len - local_ms.rem_euclid(len)) as u64)
}

/// Is `hour` within the quiet hours? They may span midnight; `from == until` means none.
pub fn is_quiet(hour: u32, from: u32, until: u32) -> bool {
    if from <= until {
        (from..until).contains(&hour)
    } else {
        hour >= from || hour < until
    }
}

/// 0..=59 in words, so that every voice reads the time the same way.
fn number(n: u32) -> String {
    const SMALL: [&str; 20] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve",
        "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen",
    ];
    const TENS: [&str; 4] = ["twenty", "thirty", "forty", "fifty"];
    if n < 20 {
        return SMALL[n as usize].to_string();
    }
    let tens = TENS[(n as usize / 10 - 2).min(3)];
    match n % 10 {
        0 => tens.to_string(),
        unit => format!("{tens} {}", SMALL[unit as usize]),
    }
}

/// What the voice says at `hour`:`minute`: "It's four o'clock, twenty five minutes."
pub fn phrase(hour: u32, minute: u32, h24: bool) -> String {
    let hour = match (h24, hour % 12) {
        (true, _) => hour,
        (false, 0) => 12,
        (false, h) => h,
    };
    match minute {
        0 => format!("It's {} o'clock.", number(hour)),
        1 => format!("It's {} o'clock, one minute.", number(hour)),
        _ => format!("It's {} o'clock, {} minutes.", number(hour), number(minute)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3600;

    #[test]
    fn fires_once_per_boundary() {
        let mut c = Chime::default();
        assert!(!c.tick(15, 10 * H - 5, 0)); // first look only remembers
        assert!(!c.tick(15, 10 * H - 1, 4_000));
        assert!(c.tick(15, 10 * H, 5_000));
        assert!(!c.tick(15, 10 * H + 4, 9_000));
        assert!(!c.tick(15, 10 * H + 899, 904_000));
        assert!(c.tick(15, 10 * H + 900, 905_000));
    }

    #[test]
    fn starting_or_changing_the_interval_does_not_chime() {
        let mut c = Chime::default();
        assert!(!c.tick(60, 10 * H, 0));
        assert!(!c.tick(15, 10 * H + 900, 900_000));
        assert!(!c.tick(0, 10 * H + 1800, 1_800_000));
        assert!(!c.tick(15, 10 * H + 2700, 2_700_000));
        assert!(c.tick(15, 11 * H, 3_600_000));
    }

    #[test]
    fn late_chimes_and_clock_corrections_stay_silent() {
        let mut c = Chime::default();
        c.tick(60, 10 * H - 10, 0);
        assert!(!c.tick(60, 12 * H + 300, 20_000)); // slept through two of them
        assert!(c.tick(60, 13 * H + 2, 3_400_000));
        assert!(!c.tick(60, 13 * H - 1, 3_401_000)); // the clock is set back a few seconds ...
        assert!(!c.tick(60, 13 * H, 3_402_000)); // ... and passes the hour again
        assert!(c.tick(60, 14 * H, 7_002_000));
    }

    #[test]
    fn long_intervals_follow_local_midnight() {
        for (every, hours) in [(180, 3), (360, 6), (720, 12)] {
            let fired: Vec<i64> = {
                let mut c = Chime::default();
                (-1..24 * 60).filter(|&m| c.tick(every, m * 60, (m + 1) as u64 * 60_000)).map(|m| m / 60).collect()
            };
            assert_eq!(fired, (0..24).step_by(hours).collect::<Vec<i64>>());
        }
    }

    #[test]
    fn wake_up_is_at_the_boundary() {
        assert_eq!(next_wake_ms(0, 5), None);
        assert_eq!(next_wake_ms(15, 899_000), Some(1000));
        assert_eq!(next_wake_ms(15, 900_000), Some(900_000));
    }

    #[test]
    fn quiet_hours() {
        assert!(is_quiet(22, 22, 7) && is_quiet(0, 22, 7) && is_quiet(6, 22, 7));
        assert!(!is_quiet(7, 22, 7) && !is_quiet(21, 22, 7));
        assert!(is_quiet(13, 13, 15) && !is_quiet(15, 13, 15));
        assert!((0..24).all(|h| !is_quiet(h, 7, 7)));
    }

    #[test]
    fn phrases() {
        assert_eq!(phrase(16, 25, false), "It's four o'clock, twenty five minutes.");
        assert_eq!(phrase(16, 25, true), "It's sixteen o'clock, twenty five minutes.");
        assert_eq!(phrase(16, 0, false), "It's four o'clock.");
        assert_eq!(phrase(9, 1, false), "It's nine o'clock, one minute.");
        assert_eq!(phrase(0, 0, false), "It's twelve o'clock.");
        assert_eq!(phrase(12, 30, false), "It's twelve o'clock, thirty minutes.");
        assert_eq!(phrase(0, 15, true), "It's zero o'clock, fifteen minutes.");
    }
}
