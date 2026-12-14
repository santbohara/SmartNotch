//! Background downloads shared by both platforms: exchange rates, calendars, weather and the
//! Google sign-in. The HTTPS request itself is `win::http_request`.

use crate::agenda;
use crate::convert;
use crate::ffi::{PostMessageW, HANDLE};
use crate::google;
use crate::launcher;
use crate::setup;
use crate::weather;
use crate::win::{http_request, local_utc_offset, open_url, WM_APP_AGENDA, WM_APP_LAUNCH, WM_APP_SETUP};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ECB_HOST: &str = "www.ecb.europa.eu";
const ECB_PATH: &str = "/stats/eurofxref/eurofxref-daily.xml";
/// The daily feed is about 2 KB; anything far bigger is not it.
const HTTP_MAX_BODY: usize = 256 * 1024;

/// GET `https://host/path` through the system's proxy settings. `None` on any failure, a status
/// other than 200, or a body over `HTTP_MAX_BODY`.
fn https_get(host: &str, path: &str) -> Option<Vec<u8>> {
    https_get_max(host, path, HTTP_MAX_BODY)
}

/// `https_get` with a different body size limit.
fn https_get_max(host: &str, path: &str, max_body: usize) -> Option<Vec<u8>> {
    http_request("GET", host, path, "", &[], max_body).filter(|(status, _)| *status == 200).map(|(_, body)| body)
}

/// Download the ECB daily rates on a short-lived thread, cache them on success and tell the UI
/// thread either way. Nothing runs between fetches.
pub fn spawn_rates_fetch(hwnd: HANDLE, shared: Arc<Mutex<launcher::Shared>>, cache: Option<std::path::PathBuf>) {
    let _ = std::thread::Builder::new().name("rates-fetch".into()).stack_size(256 * 1024).spawn(move || {
        let parsed = https_get(ECB_HOST, ECB_PATH).and_then(|b| convert::Rates::parse_ecb(&String::from_utf8_lossy(&b)));
        let reply = match parsed {
            Some(rates) => {
                if let Some(path) = &cache {
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                    convert::save(path, &rates, now);
                }
                convert::RatesReply::Fresh(rates)
            }
            None => convert::RatesReply::Failed,
        };
        shared.lock().unwrap_or_else(|e| e.into_inner()).rates = Some(reply);
        unsafe { PostMessageW(hwnd, WM_APP_LAUNCH, 0, 0) };
    });
}

/// Read the calendar from disk, HTTPS or the Google API on a short-lived thread and tell the UI
/// thread. `google` is the (client id, client secret) pair of the configured OAuth client.
pub fn spawn_agenda_fetch(
    hwnd: HANDLE,
    inbox: Arc<Mutex<agenda::Inbox>>,
    source: agenda::Source,
    google: (String, String),
    calendars: Vec<String>,
) {
    let _ = std::thread::Builder::new().name("agenda-fetch".into()).stack_size(256 * 1024).spawn(move || {
        let data = match &source {
            agenda::Source::File(p) => std::fs::read(p)
                .ok()
                .filter(|b| b.len() <= agenda::MAX_BYTES)
                .map(|b| agenda::AgendaData::Ics(String::from_utf8_lossy(&b).into_owned())),
            agenda::Source::Https { host, path } => https_get_max(host, path, agenda::MAX_BYTES)
                .map(|b| agenda::AgendaData::Ics(String::from_utf8_lossy(&b).into_owned())),
            agenda::Source::Google => fetch_google_events(&google.0, &google.1, &calendars).map(agenda::AgendaData::Events),
            agenda::Source::None => None,
        };
        inbox.lock().unwrap_or_else(|e| e.into_inner()).agenda = Some(data);
        unsafe { PostMessageW(hwnd, WM_APP_AGENDA, 0, 0) };
    });
}

// ------------------------------------------------------------------ Nearby
/// Discover LocalSend devices and, when `receive` is set, accept incoming transfers on the
/// LocalSend port (see `nearby.rs`).
pub fn spawn_nearby(hwnd: HANDLE, shared: Arc<Mutex<crate::nearby::Shared>>, pin: String, folder: String, receive: bool) {
    crate::nearby::spawn(hwnd, shared, pin, folder, receive);
}

/// Starts accepting incoming transfers on a discovery run that was started with `receive: false`.
pub fn start_nearby_receiving(hwnd: HANDLE, shared: Arc<Mutex<crate::nearby::Shared>>) {
    crate::nearby::start_receiving(hwnd, shared);
}

// ------------------------------------------------------------------ Google
static GOOGLE_ACCESS: Mutex<Option<(String, u64)>> = Mutex::new(None);

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn remember_access(t: &google::Tokens) {
    let until = now_secs() + t.expires_in.saturating_sub(google::TOKEN_MARGIN_SECS);
    *GOOGLE_ACCESS.lock().unwrap_or_else(|e| e.into_inner()) = Some((t.access.clone(), until));
}

fn token_post(form: &str) -> Option<google::Tokens> {
    let headers = "Content-Type: application/x-www-form-urlencoded\r\n";
    let (status, body) = http_request("POST", google::TOKEN_HOST, google::TOKEN_PATH, headers, form.as_bytes(), HTTP_MAX_BODY)?;
    if status != 200 {
        return None;
    }
    google::parse_tokens(&String::from_utf8_lossy(&body))
}

/// A valid access token: the cached one, or a fresh one from the stored refresh token.
fn google_access_token(client_id: &str, secret: &str) -> Option<String> {
    if let Some((token, until)) = GOOGLE_ACCESS.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        if now_secs() < until {
            return Some(token);
        }
    }
    let refresh = std::fs::read_to_string(crate::config::google_token_file()?).ok()?;
    let tokens = token_post(&google::refresh_form(refresh.trim(), client_id, secret))?;
    remember_access(&tokens);
    Some(tokens.access)
}

/// Read the account's calendar list on a short-lived thread; the result goes to the agenda inbox
/// (`calendars`) and the UI thread is poked. A failed read leaves the previous list in place.
pub fn spawn_calendar_list(hwnd: HANDLE, inbox: Arc<Mutex<agenda::Inbox>>, client_id: String, secret: String) {
    let _ = std::thread::Builder::new().name("calendar-list".into()).stack_size(256 * 1024).spawn(move || {
        if let Some(list) = fetch_calendar_list(&client_id, &secret) {
            inbox.lock().unwrap_or_else(|e| e.into_inner()).calendars = Some(list);
            unsafe { PostMessageW(hwnd, WM_APP_AGENDA, 0, 0) };
        }
    });
}

fn fetch_calendar_list(client_id: &str, secret: &str) -> Option<Vec<(String, String)>> {
    if client_id.is_empty() || secret.is_empty() {
        return None;
    }
    let token = google_access_token(client_id, secret)?;
    let headers = format!("Authorization: Bearer {token}\r\n");
    let (status, body) = http_request("GET", google::API_HOST, google::CALENDAR_LIST_PATH, &headers, &[], HTTP_MAX_BODY)?;
    if status == 401 {
        *GOOGLE_ACCESS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        return None;
    }
    if status != 200 {
        return None;
    }
    google::parse_calendar_list(&String::from_utf8_lossy(&body))
}

/// Events of every calendar in `calendars`. One failing calendar fails the whole read, so the
/// Agenda tab shows the error instead of quietly missing part of the schedule.
fn fetch_google_events(client_id: &str, secret: &str, calendars: &[String]) -> Option<Vec<agenda::Event>> {
    if client_id.is_empty() || secret.is_empty() {
        return None;
    }
    let token = google_access_token(client_id, secret)?;
    let headers = format!("Authorization: Bearer {token}\r\n");
    let mut events = Vec::new();
    for calendar in calendars {
        let (status, body) = http_request(
            "GET",
            google::API_HOST,
            &google::events_path(now_secs() as i64, calendar),
            &headers,
            &[],
            4 * agenda::MAX_BYTES,
        )?;
        if status == 401 {
            *GOOGLE_ACCESS.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return None;
        }
        if status != 200 {
            return None;
        }
        events.extend(google::parse_events(&String::from_utf8_lossy(&body), local_utc_offset())?);
    }
    Some(events)
}

/// A random URL-safe string of `len` characters (std's per-process random hash keys, mixed with
/// the clock; used for the OAuth `state` and PKCE verifier).
fn random_token(len: usize) -> String {
    use std::hash::{BuildHasher, Hasher};
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut out = String::with_capacity(len);
    let mut n = 0u64;
    while out.len() < len {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(n);
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        let mut v = h.finish();
        for _ in 0..8 {
            if out.len() < len {
                out.push(ALPHABET[(v % ALPHABET.len() as u64) as usize] as char);
            }
            v /= ALPHABET.len() as u64;
        }
        n += 1;
    }
    out
}

fn reply_page(stream: &mut std::net::TcpStream, status: &str, text: &str) {
    use std::io::Write;
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Notch Island</title><body style=\"background:#000;color:#fff;font:16px Segoe UI,sans-serif;display:grid;place-items:center;height:100vh;margin:0\"><p>{text}</p>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

const SIGNIN_TIMEOUT: Duration = Duration::from_secs(180);

fn google_signin(client_id: &str, secret: &str) -> Result<(), String> {
    use std::io::Read;
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|_| "Couldn't open a local port".to_string())?;
    let port = listener.local_addr().map_err(|_| "Couldn't open a local port".to_string())?.port();
    listener.set_nonblocking(true).map_err(|_| "Couldn't open a local port".to_string())?;
    let state = random_token(32);
    let verifier = random_token(64);
    open_url(&google::auth_url(client_id, port, &state, &verifier));
    let started = std::time::Instant::now();
    let code = loop {
        if started.elapsed() > SIGNIN_TIMEOUT {
            return Err("Sign-in timed out".to_string());
        }
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(150));
                continue;
            }
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap_or(0);
        match google::parse_redirect(&String::from_utf8_lossy(&buf[..n]), &state) {
            Ok(code) => {
                reply_page(&mut stream, "200 OK", "Signed in. You can close this tab.");
                break code;
            }
            Err(google::RedirectError::Ignore) => reply_page(&mut stream, "404 Not Found", "Not found"),
            Err(e) => {
                reply_page(&mut stream, "400 Bad Request", "Sign-in failed. You can close this tab.");
                return Err(google::error_text(e).to_string());
            }
        }
    };
    let tokens = token_post(&google::code_form(&code, client_id, secret, &verifier, port))
        .ok_or_else(|| "Google refused the client ID or secret".to_string())?;
    let refresh = tokens.refresh.clone().ok_or_else(|| "Google sent no refresh token, try again".to_string())?;
    let file = crate::config::google_token_file().ok_or_else(|| "No config folder".to_string())?;
    std::fs::write(file, refresh).map_err(|_| "Couldn't store the sign-in".to_string())?;
    remember_access(&tokens);
    Ok(())
}

/// Run the browser sign-in on a short-lived thread (it ends with the sign-in or after three
/// minutes) and report to the setup.
pub fn spawn_google_signin(hwnd: HANDLE, inbox: Arc<Mutex<setup::Inbox>>, client_id: String, secret: String) {
    let _ = std::thread::Builder::new().name("google-signin".into()).stack_size(256 * 1024).spawn(move || {
        let result = google_signin(&client_id, &secret);
        inbox.lock().unwrap_or_else(|e| e.into_inner()).sign = Some(result);
        unsafe { PostMessageW(hwnd, WM_APP_SETUP, 0, 0) };
    });
}

/// Fetch the current weather on a short-lived thread and tell the UI thread.
pub fn spawn_weather_fetch(hwnd: HANDLE, inbox: Arc<Mutex<agenda::Inbox>>, lat: f32, lon: f32, units: weather::Units) {
    let _ = std::thread::Builder::new().name("weather-fetch".into()).stack_size(256 * 1024).spawn(move || {
        let reading = https_get(weather::HOST, &weather::request_path(lat, lon, units))
            .and_then(|b| weather::parse(&String::from_utf8_lossy(&b), units));
        inbox.lock().unwrap_or_else(|e| e.into_inner()).weather = Some(reading);
        unsafe { PostMessageW(hwnd, WM_APP_AGENDA, 0, 0) };
    });
}
