//! Notification peeks: the session bus lets a monitoring connection see the `Notify` calls that
//! programs make to the desktop's notification service. The notifications themselves are shown by
//! the desktop as usual.

use super::{title_body, Access, Msg, Notif, Shared};
use crate::ffi::{PostMessageW, HANDLE};
use crate::win::WM_APP_NOTIFY;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::OwnedValue;

/// `app_name, replaces_id, app_icon, summary, body, actions, hints, expire_timeout`.
type Call = (String, u32, String, String, String, Vec<String>, HashMap<String, OwnedValue>, i32);

/// The body may carry a little HTML (`<b>`, `<a href>`, `&amp;`): keep the words.
fn plain(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        let tag = &rest[at + 1..];
        let looks_like_one = tag.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/');
        match tag.find('>').filter(|_| looks_like_one) {
            Some(end) => rest = &tag[end + 1..],
            None => {
                out.push('<');
                rest = tag;
            }
        }
    }
    out.push_str(rest);
    out.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

fn to_notif(call: Call) -> Option<Notif> {
    let (app, _, _, summary, body, _, hints, _) = call;
    let aumid = hints.get("desktop-entry").and_then(|v| <&str>::try_from(v).ok()).unwrap_or_default().to_string();
    let body = plain(&body);
    let (title, body) = title_body(std::iter::once(summary).chain(body.lines().map(str::to_string)));
    if title.is_empty() && body.is_empty() {
        return None;
    }
    Some(Notif { app, aumid, title, body })
}

fn monitor() -> zbus::Result<(Connection, MessageIterator)> {
    let conn = Connection::session()?;
    // Listen before asking, so that nothing slips through.
    let messages = MessageIterator::from(&conn);
    let rules = ["type='method_call',interface='org.freedesktop.Notifications',member='Notify'"];
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus.Monitoring"),
        "BecomeMonitor",
        &(&rules[..], 0u32),
    )?;
    Ok((conn, messages))
}

fn listen(hwnd: HANDLE, shared: Arc<Mutex<Shared>>, enabled: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new().name("notify".into()).stack_size(512 * 1024).spawn(move || {
        let set_access = |a: Access| {
            crate::linux::lock(&shared).access = a;
            unsafe { PostMessageW(hwnd, WM_APP_NOTIFY, 0, 0) };
        };
        let Ok((_conn, messages)) = monitor() else {
            set_access(Access::Unsupported);
            return;
        };
        set_access(Access::Allowed);
        let mut last: Option<(Notif, Instant)> = None;
        for message in messages.flatten() {
            let header = message.header();
            if header.member().is_none_or(|m| m.as_str() != "Notify") || !enabled.load(Ordering::Relaxed) {
                continue;
            }
            let Some(n) = message.body().deserialize::<Call>().ok().and_then(to_notif) else { continue };
            // Some desktops pass a notification on to a second service.
            let repeat = last.as_ref().is_some_and(|(l, at)| {
                l.title == n.title && l.body == n.body && at.elapsed() < Duration::from_secs(1)
            });
            if repeat {
                continue;
            }
            last = Some((n.clone(), Instant::now()));
            {
                let mut g = crate::linux::lock(&shared);
                g.generation += 1;
                g.latest = Some(n);
            }
            unsafe { PostMessageW(hwnd, WM_APP_NOTIFY, 0, 0) };
        }
    });
}

/// Returns the command sender and the shared slot the UI thread polls after each `Ev::Notify`.
/// Nothing is watched until peeks are switched on.
pub fn spawn(hwnd: HANDLE, enabled: bool) -> (Sender<Msg>, Arc<Mutex<Shared>>) {
    let (tx, rx) = channel::<Msg>();
    let shared = Arc::new(Mutex::new(Shared::default()));
    let out = shared.clone();
    let _ = std::thread::Builder::new().name("notify-control".into()).stack_size(64 * 1024).spawn(move || {
        let on = Arc::new(AtomicBool::new(enabled));
        let mut listening = false;
        loop {
            if on.load(Ordering::Relaxed) && !listening {
                listening = true;
                listen(hwnd, out.clone(), on.clone());
            }
            match rx.recv() {
                Ok(Msg::Enable(v)) => on.store(v, Ordering::Relaxed),
                Ok(Msg::Quit) | Err(_) => break,
            }
        }
    });
    (tx, shared)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_is_removed_but_text_stays() {
        assert_eq!(plain("<b>Hi</b> &amp; <a href=\"x\">bye</a>"), "Hi & bye");
        assert_eq!(plain("2 < 3 and 4 > 1"), "2 < 3 and 4 > 1");
    }
}
