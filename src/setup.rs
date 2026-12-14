//! The first-run setup: which steps there are, what each shows, which buttons it has and what a
//! click changes. Pure state and layout; drawing is in `ui.rs`, the OS side (location, sign-in,
//! clipboard) in `app.rs` and `win.rs`.

use crate::config::{Config, MIN_TEXT_SCALE};
use crate::google;
use crate::layout::Rect;
use crate::settings::step;
use crate::weather::Units;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Size,
    Location,
    Google,
    Peeks,
    Done,
}

pub const STEPS: [Step; 5] = [Step::Size, Step::Location, Step::Google, Step::Peeks, Step::Done];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle {
    Wifi,
    Downloads,
    Privacy,
    Weather,
    Agenda,
}

pub const TOGGLES: [Toggle; 5] = [Toggle::Wifi, Toggle::Downloads, Toggle::Privacy, Toggle::Weather, Toggle::Agenda];

impl Toggle {
    pub fn label(self) -> &'static str {
        match self {
            Toggle::Wifi => "Wi-Fi",
            Toggle::Downloads => "Downloads",
            Toggle::Privacy => "Mic & camera",
            Toggle::Weather => "Weather",
            Toggle::Agenda => "Agenda",
        }
    }

    pub fn on(self, c: &Config) -> bool {
        match self {
            Toggle::Wifi => c.wifi_peek,
            Toggle::Downloads => c.download_peek,
            Toggle::Privacy => c.privacy_dot,
            Toggle::Weather => c.weather_peek,
            Toggle::Agenda => c.agenda_peek,
        }
    }

    fn flip(self, c: &mut Config) {
        let f = match self {
            Toggle::Wifi => &mut c.wifi_peek,
            Toggle::Downloads => &mut c.download_peek,
            Toggle::Privacy => &mut c.privacy_dot,
            Toggle::Weather => &mut c.weather_peek,
            Toggle::Agenda => &mut c.agenda_peek,
        };
        *f = !*f;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Back,
    Next,
    Finish,
    /// -1 / +1
    IslandSize(i8),
    TextSize(i8),
    UseLocation,
    Units(Units),
    PasteClientId,
    PasteClientSecret,
    SignIn,
    Toggle(Toggle),
}

/// What the app has to do after a click (the setup itself only changes `Config` and its own state).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The config changed: apply and save it.
    Changed,
    Location,
    PasteClientId,
    PasteClientSecret,
    SignIn,
    Finish,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocState {
    Idle,
    Asking,
    Done,
    Denied,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignState {
    Idle,
    Waiting,
    Done,
    Failed(String),
}

/// Results of the background jobs the setup starts, picked up by the UI thread.
#[derive(Default)]
pub struct Inbox {
    pub location: Option<Result<(f32, f32), LocState>>,
    pub sign: Option<Result<(), String>>,
}

pub struct Setup {
    pub step: usize,
    pub loc: LocState,
    pub sign: SignState,
}

pub struct Button {
    pub rect: Rect,
    pub act: Act,
    pub label: String,
    /// Toggled on / the current choice.
    pub on: bool,
    pub enabled: bool,
}

const MARGIN: f32 = 14.0;
const NAV_H: f32 = 22.0;

impl Setup {
    pub fn new() -> Setup {
        Setup { step: 0, loc: LocState::Idle, sign: SignState::Idle }
    }

    /// The wizard opened straight at one step (the Agenda tab's "Connect Google").
    pub fn at(step: Step) -> Setup {
        Setup { step: STEPS.iter().position(|&s| s == step).unwrap_or(0), ..Setup::new() }
    }

    pub fn current(&self) -> Step {
        STEPS[self.step.min(STEPS.len() - 1)]
    }

    pub fn title(&self) -> &'static str {
        match self.current() {
            Step::Size => "Make it yours",
            Step::Location => "Weather location",
            Step::Google => "Google Calendar",
            Step::Peeks => "What may pop up",
            Step::Done => "All set",
        }
    }

    /// Click handling. Navigation and config changes happen here; anything that needs the OS is
    /// returned as an `Effect`.
    pub fn act(&mut self, act: Act, c: &mut Config) -> Option<Effect> {
        match act {
            Act::Back => {
                self.step = self.step.saturating_sub(1);
                None
            }
            Act::Next => {
                self.step = (self.step + 1).min(STEPS.len() - 1);
                None
            }
            Act::Finish => {
                c.setup_done = true;
                Some(Effect::Finish)
            }
            Act::IslandSize(d) => {
                c.ui_scale = step(c.ui_scale as i64, d as i64, 5, 80, 150) as u32;
                Some(Effect::Changed)
            }
            Act::TextSize(d) => {
                c.text_scale = step(c.text_scale as i64, d as i64, 5, MIN_TEXT_SCALE as i64, 150) as u32;
                Some(Effect::Changed)
            }
            Act::UseLocation => {
                if self.loc == LocState::Asking {
                    return None;
                }
                self.loc = LocState::Asking;
                Some(Effect::Location)
            }
            Act::Units(u) => {
                c.weather_units = u;
                Some(Effect::Changed)
            }
            Act::PasteClientId => Some(Effect::PasteClientId),
            Act::PasteClientSecret => Some(Effect::PasteClientSecret),
            Act::SignIn => {
                if self.sign == SignState::Waiting || google::credentials(&c.google_client_id, &c.google_client_secret).is_none() {
                    return None;
                }
                self.sign = SignState::Waiting;
                Some(Effect::SignIn)
            }
            Act::Toggle(t) => {
                t.flip(c);
                Some(Effect::Changed)
            }
        }
    }

    /// A location result arrived. On success the coordinates go into the config.
    pub fn location_result(&mut self, r: Result<(f32, f32), LocState>, c: &mut Config) -> bool {
        match r {
            Ok((lat, lon)) => {
                c.weather_lat = Some(lat);
                c.weather_lon = Some(lon);
                self.loc = LocState::Done;
                true
            }
            Err(state) => {
                self.loc = state;
                false
            }
        }
    }

    /// A sign-in result arrived. On success the agenda switches to the Google calendar.
    pub fn sign_result(&mut self, r: Result<(), String>, c: &mut Config) -> bool {
        match r {
            Ok(()) => {
                c.agenda_source = "google".to_string();
                self.sign = SignState::Done;
                true
            }
            Err(msg) => {
                self.sign = SignState::Failed(msg);
                false
            }
        }
    }

    /// Text lines under the buttons of the current step.
    pub fn status(&self, c: &Config) -> Vec<String> {
        match self.current() {
            Step::Size => vec![],
            Step::Location => vec![match (self.loc, c.weather_lat, c.weather_lon) {
                (LocState::Asking, ..) => "Asking the system for your location\u{2026}".to_string(),
                (LocState::Denied, ..) => if cfg!(windows) { "Windows blocked it: Settings > Privacy > Location" } else { "Location access was blocked" }.to_string(),
                (LocState::Failed, ..) => "Couldn't get a position, try again".to_string(),
                (_, Some(lat), Some(lon)) => format!("Location set: {lat:.2}, {lon:.2}"),
                _ => "Optional: needed for the weather".to_string(),
            }],
            Step::Google => {
                let creds = if google::has_bundled_client() {
                    "Ready: click Sign in with Google"
                } else {
                    match (c.google_client_id.is_empty(), c.google_client_secret.is_empty()) {
                        (false, false) => "Ready: click Sign in with Google",
                        (false, true) => "Client ID saved. Now copy the client secret, then click Paste client secret",
                        (true, false) => "Client secret saved. Now copy the client ID, then click Paste client ID",
                        (true, true) => "Enable Calendar API, then create an OAuth client (Desktop)",
                    }
                };
                let sign = match &self.sign {
                    SignState::Idle if c.agenda_source == "google" => "Signed in".to_string(),
                    SignState::Idle => String::new(),
                    SignState::Waiting => "Waiting for the browser\u{2026}".to_string(),
                    SignState::Done => "Signed in".to_string(),
                    SignState::Failed(m) => m.clone(),
                };
                let mut out = vec![creds.to_string()];
                if !google::has_bundled_client() && c.google_client_id.is_empty() && c.google_client_secret.is_empty() {
                    out.push("console.cloud.google.com > Credentials".to_string());
                }
                out.push(sign);
                out
            }
            Step::Peeks => vec![],
            Step::Done => vec!["Everything can be changed later in Settings.".to_string()],
        }
    }

    /// The buttons of the current step inside the island's content area `c`.
    pub fn buttons(&self, cfg: &Config, c: Rect) -> Vec<Button> {
        let mut out = Vec::new();
        let btn = |x: f32, y: f32, w: f32, h: f32, act: Act, label: &str, on: bool, enabled: bool| Button {
            rect: Rect::new(x, y, w, h),
            act,
            label: label.to_string(),
            on,
            enabled,
        };
        let left = c.x + MARGIN;
        match self.current() {
            Step::Size => {
                for (col, (minus, plus)) in [(Act::IslandSize(-1), Act::IslandSize(1)), (Act::TextSize(-1), Act::TextSize(1))]
                    .into_iter()
                    .enumerate()
                {
                    let cx = c.x + c.w * (0.25 + 0.5 * col as f32);
                    out.push(btn(cx - 66.0, c.y + 54.0, 30.0, 26.0, minus, "-", false, true));
                    out.push(btn(cx + 36.0, c.y + 54.0, 30.0, 26.0, plus, "+", false, true));
                }
            }
            Step::Location => {
                out.push(btn(left, c.y + 38.0, 150.0, 28.0, Act::UseLocation, "Use my location", false, self.loc != LocState::Asking));
                let on_f = cfg.weather_units == Units::Fahrenheit;
                let right = c.x + c.w - MARGIN;
                out.push(btn(right - 90.0, c.y + 38.0, 42.0, 28.0, Act::Units(Units::Celsius), "\u{b0}C", !on_f, true));
                out.push(btn(right - 42.0, c.y + 38.0, 42.0, 28.0, Act::Units(Units::Fahrenheit), "\u{b0}F", on_f, true));
            }
            Step::Google => {
                let ready = google::credentials(&cfg.google_client_id, &cfg.google_client_secret).is_some();
                if google::has_bundled_client() {
                    // The build already has its own OAuth client: nothing to paste.
                    out.push(btn(left, c.y + 32.0, 160.0, 26.0, Act::SignIn, "Sign in with Google", self.sign == SignState::Done, ready && self.sign != SignState::Waiting));
                } else {
                    out.push(btn(left, c.y + 32.0, 108.0, 26.0, Act::PasteClientId, "Paste client ID", !cfg.google_client_id.is_empty(), true));
                    out.push(btn(left + 116.0, c.y + 32.0, 128.0, 26.0, Act::PasteClientSecret, "Paste client secret", !cfg.google_client_secret.is_empty(), true));
                    out.push(btn(left + 252.0, c.y + 32.0, 134.0, 26.0, Act::SignIn, "Sign in with Google", self.sign == SignState::Done, ready && self.sign != SignState::Waiting));
                }
            }
            Step::Peeks => {
                let w = (c.w - 2.0 * MARGIN - 16.0) / 3.0;
                for (i, t) in TOGGLES.iter().enumerate() {
                    let (row, col) = (i / 3, i % 3);
                    let x = left + col as f32 * (w + 8.0);
                    out.push(btn(x, c.y + 32.0 + row as f32 * 28.0, w, 24.0, Act::Toggle(*t), t.label(), t.on(cfg), true));
                }
            }
            Step::Done => {}
        }
        let ny = c.y + c.h - NAV_H - 2.0;
        if self.step > 0 {
            out.push(btn(left, ny, 70.0, NAV_H, Act::Back, "Back", false, true));
        }
        let (act, label) = match self.current() {
            Step::Done => (Act::Finish, "Finish"),
            Step::Location if self.loc != LocState::Done => (Act::Next, "Skip"),
            Step::Google if self.sign != SignState::Done && cfg.agenda_source != "google" => (Act::Next, "Skip"),
            _ => (Act::Next, "Next"),
        };
        out.push(btn(c.x + c.w - MARGIN - 90.0, ny, 90.0, NAV_H, act, label, true, true));
        out
    }
}

impl Default for Setup {
    fn default() -> Self {
        Setup::new()
    }
}

/// The enabled button under a click, if any.
pub fn hit(buttons: &[Button], x: f32, y: f32) -> Option<Act> {
    buttons.iter().find(|b| b.enabled && b.rect.contains(x, y)).map(|b| b.act)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTENT: Rect = Rect::new(18.0, 60.0, 416.0, 112.0);

    fn at(step: usize) -> Setup {
        Setup { step, ..Setup::new() }
    }

    #[test]
    fn every_button_fits_and_none_overlap() {
        let cfg = Config::default();
        for step in 0..STEPS.len() {
            let s = at(step);
            let bs = s.buttons(&cfg, CONTENT);
            for b in &bs {
                let r = b.rect;
                assert!(r.x >= CONTENT.x && r.right() <= CONTENT.right(), "step {step} {}", b.label);
                assert!(r.y >= CONTENT.y && r.bottom() <= CONTENT.bottom(), "step {step} {}", b.label);
            }
            for (i, a) in bs.iter().enumerate() {
                for b in &bs[i + 1..] {
                    let (p, q) = (a.rect, b.rect);
                    let apart = p.right() <= q.x || q.right() <= p.x || p.bottom() <= q.y || q.bottom() <= p.y;
                    assert!(apart, "step {step}: {} overlaps {}", a.label, b.label);
                }
            }
        }
    }

    #[test]
    fn navigation_buttons() {
        let cfg = Config::default();
        let labels = |s: &Setup| s.buttons(&cfg, CONTENT).iter().map(|b| b.label.clone()).collect::<Vec<_>>();
        assert!(!labels(&at(0)).contains(&"Back".to_string()));
        assert!(labels(&at(0)).contains(&"Next".to_string()));
        assert!(labels(&at(1)).contains(&"Skip".to_string()), "location not set yet");
        assert!(labels(&at(2)).contains(&"Skip".to_string()), "not signed in yet");
        assert!(labels(&at(4)).contains(&"Finish".to_string()));
        let mut done = at(1);
        done.loc = LocState::Done;
        assert!(labels(&done).contains(&"Next".to_string()));
    }

    #[test]
    fn next_and_back_are_clamped() {
        let mut c = Config::default();
        let mut s = Setup::new();
        s.act(Act::Back, &mut c);
        assert_eq!(s.step, 0);
        for _ in 0..10 {
            s.act(Act::Next, &mut c);
        }
        assert_eq!(s.current(), Step::Done);
        assert_eq!(s.act(Act::Finish, &mut c), Some(Effect::Finish));
        assert!(c.setup_done);
    }

    #[test]
    fn sizes_step_and_clamp() {
        let mut c = Config::default();
        let mut s = Setup::new();
        assert_eq!(s.act(Act::IslandSize(1), &mut c), Some(Effect::Changed));
        assert_eq!(c.ui_scale, 105);
        for _ in 0..30 {
            s.act(Act::IslandSize(-1), &mut c);
            s.act(Act::TextSize(1), &mut c);
        }
        assert_eq!((c.ui_scale, c.text_scale), (80, 150));
        for _ in 0..30 {
            s.act(Act::TextSize(-1), &mut c);
        }
        assert_eq!(c.text_scale, 60);
    }

    #[test]
    fn toggles_and_units() {
        let mut c = Config::default();
        let mut s = at(3);
        assert!(c.wifi_peek);
        s.act(Act::Toggle(Toggle::Wifi), &mut c);
        assert!(!c.wifi_peek);
        s.act(Act::Toggle(Toggle::Agenda), &mut c);
        assert!(!c.agenda_peek);
        s.act(Act::Units(Units::Fahrenheit), &mut c);
        assert_eq!(c.weather_units, Units::Fahrenheit);
        let on: Vec<bool> = s.buttons(&c, CONTENT).iter().filter(|b| matches!(b.act, Act::Toggle(_))).map(|b| b.on).collect();
        assert_eq!(on, vec![false, true, true, true, false]);
    }

    #[test]
    fn location_flow() {
        let mut c = Config::default();
        let mut s = at(1);
        assert_eq!(s.act(Act::UseLocation, &mut c), Some(Effect::Location));
        assert_eq!(s.loc, LocState::Asking);
        assert_eq!(s.act(Act::UseLocation, &mut c), None, "already asking");
        assert!(!s.buttons(&c, CONTENT)[0].enabled);
        assert!(!s.location_result(Err(LocState::Denied), &mut c));
        assert!(s.status(&c)[0].contains("blocked"));
        assert!(s.location_result(Ok((50.85, 4.35)), &mut c));
        assert_eq!((c.weather_lat, c.weather_lon), (Some(50.85), Some(4.35)));
        assert_eq!(s.status(&c)[0], "Location set: 50.85, 4.35");
    }

    #[test]
    fn sign_in_needs_credentials() {
        let mut c = Config::default();
        let mut s = at(2);
        assert_eq!(s.act(Act::SignIn, &mut c), None);
        assert!(!s.buttons(&c, CONTENT).iter().find(|b| b.act == Act::SignIn).unwrap().enabled);
        c.google_client_id = "id".into();
        c.google_client_secret = "secret".into();
        assert!(s.buttons(&c, CONTENT).iter().find(|b| b.act == Act::SignIn).unwrap().enabled);
        assert_eq!(s.act(Act::SignIn, &mut c), Some(Effect::SignIn));
        assert_eq!(s.act(Act::SignIn, &mut c), None, "already waiting");
        assert!(!s.sign_result(Err("Sign-in was cancelled".into()), &mut c));
        assert_eq!(s.status(&c)[1], "Sign-in was cancelled");
        assert_eq!(s.act(Act::SignIn, &mut c), Some(Effect::SignIn), "can retry");
        assert!(s.sign_result(Ok(()), &mut c));
        assert_eq!(c.agenda_source, "google");
        assert_eq!(s.status(&c)[1], "Signed in");
    }

    #[test]
    fn hit_testing_ignores_disabled_buttons() {
        let c = Config::default();
        let s = at(2);
        let bs = s.buttons(&c, CONTENT);
        let sign = bs.iter().find(|b| b.act == Act::SignIn).unwrap();
        assert_eq!(hit(&bs, sign.rect.cx(), sign.rect.cy()), None);
        let paste = bs.iter().find(|b| b.act == Act::PasteClientId).unwrap();
        assert_eq!(hit(&bs, paste.rect.cx(), paste.rect.cy()), Some(Act::PasteClientId));
        assert_eq!(hit(&bs, 0.0, 0.0), None);
    }
}
