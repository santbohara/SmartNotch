//! The window system behind the overlay: Wayland (layer-shell) or X11. All of it lives on the
//! UI thread.

use crate::display::Monitor;
use crate::ffi::RECT;
use std::cell::RefCell;
use std::os::fd::RawFd;
use std::time::Instant;

/// Coordinates of a pointer that is not over any of our windows.
pub const NOWHERE: (i32, i32) = (-1_000_000, -1_000_000);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layer {
    /// Under all other windows.
    Bottom,
    /// Above windows, below full-screen ones.
    Top,
    /// Above everything.
    Overlay,
}

pub trait Backend {
    fn fd(&self) -> RawFd;
    /// Read and handle whatever the window system has sent, without blocking.
    fn pump(&mut self);
    /// Are there events already read but not yet handled?
    fn has_pending(&mut self) -> bool;
    /// When `pump` must run again without input (key repeat).
    fn next_deadline(&self) -> Option<Instant>;
    fn monitors(&mut self) -> Vec<Monitor>;

    /// A new overlay window, not yet on screen. `interactive` ones take input and file drops.
    fn create(&mut self, interactive: bool) -> isize;
    fn destroy(&mut self, id: isize);
    /// Where the window belongs: monitor, top-left corner and size, all in physical pixels.
    fn place(&mut self, id: isize, monitor: &Monitor, origin: (i32, i32), size: (i32, i32));
    /// Show a frame (premultiplied RGBA of the placed size). Ignored while hidden.
    fn present(&mut self, id: isize, rgba: &[u8]);
    fn set_visible(&mut self, id: isize, on: bool);
    /// The part of the window (physical pixels) that takes the pointer; `None`: none of it.
    fn set_input_rect(&mut self, id: isize, rect: Option<RECT>);
    fn set_layer(&mut self, id: isize, layer: Layer);
    fn set_keyboard(&mut self, id: isize, on: bool);
    fn has_keyboard(&self, id: isize) -> bool;
    /// Raise again if something moved above (X11 only).
    fn restack(&mut self, _id: isize) {}

    fn pointer(&self) -> (i32, i32);
    /// The pointer relative to window `id`, physical pixels.
    fn pointer_on(&self, id: isize) -> Option<(i32, i32)>;
    fn button_down(&self) -> bool;
    /// Start dragging a file out of window `id` (needs the left button held on it).
    fn drag_out(&mut self, id: isize, path: &str);
    fn flush(&mut self);

    /// Grab a global key combination (`hotkey`: Win32 `MOD_*` bits and virtual-key code; `None`
    /// releases it). `None` when this backend cannot (Wayland: the portal does it), else whether
    /// the combination was free.
    fn grab_key(&mut self, _id: i32, _hotkey: Option<(u32, u32)>) -> Option<bool> {
        None
    }
}

thread_local! {
    static BACKEND: RefCell<Option<Box<dyn Backend>>> = const { RefCell::new(None) };
}

/// Connect: Wayland with layer-shell when the compositor has it, else X11 (XWayland on GNOME).
/// `NOTCH_BACKEND=x11` or `wayland` forces one.
pub fn connect() -> bool {
    let forced = std::env::var("NOTCH_BACKEND").unwrap_or_default();
    let mut found: Option<Box<dyn Backend>> = None;
    if forced != "x11" && crate::linux::wayland_session() {
        match super::wayland::Wayland::connect() {
            Ok(w) => found = Some(Box::new(w)),
            Err(e) => eprintln!("notch-island: Wayland backend not usable ({e}); trying X11"),
        }
    }
    if found.is_none() && forced != "wayland" {
        match super::x11::X11::connect() {
            Ok(x) => found = Some(Box::new(x)),
            Err(e) => eprintln!("notch-island: X11 backend not usable ({e})"),
        }
    }
    let ok = found.is_some();
    BACKEND.with(|b| *b.borrow_mut() = found);
    ok
}

pub fn with<R>(f: impl FnOnce(&mut dyn Backend) -> R) -> Option<R> {
    BACKEND.with(|b| b.borrow_mut().as_mut().map(|b| f(b.as_mut())))
}

pub fn fd() -> RawFd {
    with(|b| b.fd()).unwrap_or(-1)
}

pub fn has_pending() -> bool {
    with(|b| {
        b.flush();
        b.has_pending()
    })
    .unwrap_or(false)
}

pub fn next_deadline() -> Option<Instant> {
    with(|b| b.next_deadline()).flatten()
}

pub fn pointer() -> (i32, i32) {
    with(|b| b.pointer()).unwrap_or(NOWHERE)
}

pub fn shutdown() {
    BACKEND.with(|b| *b.borrow_mut() = None);
}

/// Paths of the files in a `text/uri-list` (other schemes and remote hosts are left out).
pub fn uri_list_paths(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let rest = l.strip_prefix("file://")?;
            let rest = rest.strip_prefix("localhost").unwrap_or(rest);
            rest.starts_with('/').then(|| percent_decode(rest))
        })
        .collect()
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if let Some(v) = b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `file://` URI of an absolute path.
pub fn file_uri(path: &str) -> String {
    let mut out = String::from("file://");
    for &b in path.as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The app event for a key press, from its X keysym and the character it types. The same keys as
/// the Windows window procedure forwards.
pub fn key_event(sym: u32, ch: Option<char>, ctrl: bool, alt: bool) -> Option<crate::win::Ev> {
    use crate::ffi::*;
    use crate::launcher::CtrlKey;
    use crate::win::Ev;
    let vk = match sym {
        0xff08 => VK_BACK,
        0xff09 | 0xfe20 => VK_TAB,
        0xff0d | 0xff8d => VK_RETURN,
        0xff1b => VK_ESCAPE,
        0xff50 | 0xff95 => VK_HOME,
        0xff51 | 0xff96 => VK_LEFT,
        0xff52 | 0xff97 => VK_UP,
        0xff53 | 0xff98 => VK_RIGHT,
        0xff54 | 0xff99 => VK_DOWN,
        0xff55 | 0xff9a => VK_PRIOR,
        0xff56 | 0xff9b => VK_NEXT,
        0xff57 | 0xff9c => VK_END,
        0xffff | 0xff9f => VK_DELETE,
        _ => 0,
    };
    if ctrl {
        let chord = match sym {
            _ if vk == VK_RETURN => Some(CtrlKey::Enter),
            0x63 | 0x43 => Some(CtrlKey::C),
            0x6f | 0x4f => Some(CtrlKey::O),
            _ => None,
        };
        if let Some(k) = chord {
            return Some(Ev::CtrlKey(k));
        }
    }
    if vk != 0 {
        return Some(Ev::Key(vk));
    }
    ch.filter(|c| !c.is_control() && !ctrl && !alt).map(Ev::Char)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_lists_round_trip() {
        let path = "/home/me/My Files/r\u{e9}sum\u{e9} #1.pdf";
        assert_eq!(uri_list_paths(&file_uri(path)), [path]);
        assert_eq!(uri_list_paths("# c\r\nfile://localhost/a\r\nhttps://x/y\r\nfile://host/b\r\n"), ["/a"]);
    }
}
