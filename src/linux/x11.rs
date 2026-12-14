//! X11 backend (also XWayland, for Wayland compositors without layer-shell such as GNOME):
//! override-redirect ARGB windows, the Shape extension for the input region, RandR monitors,
//! XDND file drops in both directions and passive key grabs for the hotkeys.

use super::backend::{self, key_event, Backend, Layer, NOWHERE};
use super::MonitorGeo;
use crate::display::Monitor;
use crate::ffi::RECT;
use crate::win::{self, Btn, Ev};
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, RawFd};
use std::time::Instant;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::ReplyOrIdError;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ClipOrdering, ColormapAlloc, ConfigureWindowAux,
    ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, GrabMode, ImageFormat, InputFocus, KeyButMask,
    ModMask, NotifyMode, PropMode, Rectangle, SelectionNotifyEvent, StackMode, VisualClass, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

x11rb::atom_manager! {
    pub Atoms: AtomsCookie {
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_NAME,
        UTF8_STRING,
        XdndAware,
        XdndSelection,
        XdndEnter,
        XdndPosition,
        XdndStatus,
        XdndLeave,
        XdndDrop,
        XdndFinished,
        XdndActionCopy,
        XdndTypeList,
        TARGETS,
        URI_LIST: b"text/uri-list",
        NOTCH_DROP,
        _XWAYLAND_MAY_GRAB_KEYBOARD,
    }
}

struct Win {
    xid: Window,
    gc: u32,
    interactive: bool,
    layer: Layer,
    visible: bool,
    origin: (i32, i32),
    size: (i32, i32),
    moved: bool,
    focused: bool,
    /// Last frame, BGRA.
    frame: Vec<u8>,
    frame_size: (i32, i32),
}

struct DragOut {
    source: isize,
    data: Vec<u8>,
    target: Option<Window>,
    accepted: bool,
    dropped: bool,
}

pub struct X11 {
    conn: RustConnection,
    root: Window,
    visual: u32,
    colormap: u32,
    atoms: Atoms,
    scale: f32,
    composited: bool,
    windows: HashMap<isize, Win>,
    next_id: isize,
    /// Events read while waiting for a reply.
    pending: VecDeque<Event>,
    /// Window under the pointer and the pointer in root coordinates.
    hover: Option<(isize, i32, i32)>,
    buttons: u32,
    keysyms: Vec<u32>,
    per_keycode: usize,
    min_keycode: u8,
    /// The window that had the focus before we took it.
    previous_focus: Window,
    /// Source window of the file drag over us, and whether `DragEnter` was sent.
    drop_from: Option<(Window, bool)>,
    drop_target: isize,
    drag: Option<DragOut>,
    /// Grabbed hotkeys: id to (keycode, modifiers).
    grabs: HashMap<i32, (u8, u16)>,
}

/// `Xft.dpi` from the resource database, the desktop's scale setting.
fn xft_dpi(conn: &RustConnection, root: Window) -> Option<f32> {
    let reply = conn
        .get_property(false, root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, 0, 1 << 16)
        .ok()?
        .reply()
        .ok()?;
    let text = String::from_utf8_lossy(&reply.value).into_owned();
    text.lines().find_map(|l| l.strip_prefix("Xft.dpi:")?.trim().parse().ok())
}

impl X11 {
    pub fn connect() -> Result<X11, String> {
        fn e(err: impl std::fmt::Display) -> String {
            err.to_string()
        }
        let (conn, screen_num) = x11rb::connect(None).map_err(e)?;
        let screen = conn.setup().roots[screen_num].clone();
        let visual = screen
            .allowed_depths
            .iter()
            .filter(|d| d.depth == 32)
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.class == VisualClass::TRUE_COLOR)
            .map(|v| v.visual_id)
            .ok_or("no 32-bit visual")?;
        let colormap = conn.generate_id().map_err(e)?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, visual).map_err(e)?;
        let atoms = Atoms::new(&conn).map_err(e)?.reply().map_err(e)?;
        conn.extension_information(shape::X11_EXTENSION_NAME).map_err(e)?.ok_or("no Shape extension")?;
        if conn.extension_information(randr::X11_EXTENSION_NAME).map_err(e)?.is_some() {
            let _ = conn.randr_query_version(1, 5);
            let _ = conn.randr_select_input(screen.root, randr::NotifyMask::SCREEN_CHANGE);
        }
        let manager = conn.intern_atom(false, format!("_NET_WM_CM_S{screen_num}").as_bytes()).map_err(e)?.reply().map_err(e)?;
        let composited = conn.get_selection_owner(manager.atom).map_err(e)?.reply().map_err(e)?.owner != NONE;
        let setup = conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let map = conn.get_keyboard_mapping(min, max - min + 1).map_err(e)?.reply().map_err(e)?;
        let scale = xft_dpi(&conn, screen.root).map_or(1.0, |d| (d / 96.0).clamp(1.0, 4.0));
        conn.flush().map_err(e)?;
        Ok(X11 {
            root: screen.root,
            visual,
            colormap,
            atoms,
            scale,
            composited,
            windows: HashMap::new(),
            next_id: 1,
            pending: VecDeque::new(),
            hover: None,
            buttons: 0,
            keysyms: map.keysyms,
            per_keycode: map.keysyms_per_keycode as usize,
            min_keycode: min,
            previous_focus: NONE,
            drop_from: None,
            drop_target: 0,
            drag: None,
            grabs: HashMap::new(),
            conn,
        })
    }

    fn id_of(&self, xid: Window) -> Option<isize> {
        self.windows.iter().find(|(_, w)| w.xid == xid).map(|(id, _)| *id)
    }

    fn new_window(&mut self, interactive: bool) -> Result<Win, ReplyOrIdError> {
        let xid = self.conn.generate_id()?;
        let events = EventMask::EXPOSURE
            | EventMask::POINTER_MOTION
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW
            | EventMask::KEY_PRESS
            | EventMask::FOCUS_CHANGE;
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .border_pixel(0)
            .background_pixel(0)
            .colormap(self.colormap)
            .event_mask(events);
        self.conn.create_window(32, xid, self.root, 0, 0, 1, 1, 0, WindowClass::INPUT_OUTPUT, self.visual, &aux)?;
        let a = &self.atoms;
        self.conn.change_property8(PropMode::REPLACE, xid, AtomEnum::WM_CLASS, AtomEnum::STRING, b"notch-island\0notch-island\0")?;
        self.conn.change_property8(PropMode::REPLACE, xid, a._NET_WM_NAME, a.UTF8_STRING, b"Notch Island")?;
        self.conn.change_property32(PropMode::REPLACE, xid, a._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, &[a._NET_WM_WINDOW_TYPE_DOCK])?;
        if interactive {
            self.conn.change_property32(PropMode::REPLACE, xid, a.XdndAware, AtomEnum::ATOM, &[5])?;
        }
        // Nothing takes input until a region is set.
        self.conn.shape_rectangles(shape::SO::SET, shape::SK::INPUT, ClipOrdering::UNSORTED, xid, 0, 0, &[])?;
        let gc = self.conn.generate_id()?;
        self.conn.create_gc(gc, xid, &CreateGCAux::new())?;
        Ok(Win {
            xid,
            gc,
            interactive,
            layer: Layer::Top,
            visible: false,
            origin: (0, 0),
            size: (1, 1),
            moved: true,
            focused: false,
            frame: Vec::new(),
            frame_size: (0, 0),
        })
    }

    fn draw(&self, w: &Win) {
        let (width, height) = w.frame_size;
        if !w.visible || w.frame_size != w.size || width <= 0 || height <= 0 {
            return;
        }
        // Rows are sent in blocks below the server's request size limit.
        let row = width as usize * 4;
        let rows = (self.conn.maximum_request_bytes().saturating_sub(64) / row).max(1);
        for (i, chunk) in w.frame.chunks(rows * row).enumerate() {
            let _ = self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                w.xid,
                w.gc,
                width as u16,
                (chunk.len() / row) as u16,
                0,
                (i * rows) as i16,
                0,
                32,
                chunk,
            );
        }
    }

    fn raise(&self, w: &Win) {
        let mode = if w.layer == Layer::Bottom { StackMode::BELOW } else { StackMode::ABOVE };
        let _ = self.conn.configure_window(w.xid, &ConfigureWindowAux::new().stack_mode(mode));
    }

    fn keysym(&self, keycode: u8, column: usize) -> u32 {
        let base = (keycode.saturating_sub(self.min_keycode)) as usize * self.per_keycode;
        if column < self.per_keycode {
            self.keysyms.get(base + column).copied().unwrap_or(0)
        } else {
            0
        }
    }

    fn key_press(&self, keycode: u8, state: KeyButMask) {
        let bits = u16::from(state);
        let shift = bits & u16::from(KeyButMask::SHIFT) != 0;
        let caps = bits & u16::from(KeyButMask::LOCK) != 0;
        let numlock = bits & u16::from(KeyButMask::MOD2) != 0;
        let group = ((bits >> 13) & 3) as usize;
        let base = if self.keysym(keycode, group * 2) != 0 { group * 2 } else { 0 };
        let (plain, shifted) = (self.keysym(keycode, base), self.keysym(keycode, base + 1));
        let keypad = (0xff80..=0xffbd).contains(&shifted);
        let sym = if (keypad && (numlock != shift)) || (!keypad && shift && shifted != 0) { shifted } else { plain };
        let mut ch = keysym_char(sym);
        if caps != shift && ch.is_some_and(char::is_lowercase) {
            ch = ch.and_then(|c| c.to_uppercase().next());
        }
        let ctrl = bits & u16::from(KeyButMask::CONTROL) != 0;
        let alt = bits & u16::from(KeyButMask::MOD1) != 0;
        if let Some(ev) = key_event(sym, ch, ctrl, alt) {
            win::push(ev);
        }
    }

    /// Under XWayland the compositor only passes typed text to a window it does not manage when
    /// that window grabs the keyboard (GNOME additionally wants to be told the grab is wanted).
    fn xwayland_grab(&self, xid: Window) {
        let event = ClientMessageEvent::new(32, xid, self.atoms._XWAYLAND_MAY_GRAB_KEYBOARD, [1, 0, 0, 0, 0]);
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = self.conn.send_event(false, self.root, mask, event);
        let _ = self.conn.grab_keyboard(false, xid, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC);
    }

    fn send_client(&self, to: Window, kind: u32, data: [u32; 5]) {
        let event = ClientMessageEvent::new(32, to, kind, data);
        let _ = self.conn.send_event(false, to, EventMask::NO_EVENT, event);
    }

    /// The deepest drop-aware window under a root position, skipping our own.
    fn drop_aware_at(&self, x: i16, y: i16) -> Option<Window> {
        let mut window = self.root;
        for _ in 0..16 {
            let child = self.conn.translate_coordinates(self.root, window, x, y).ok()?.reply().ok()?.child;
            if child == NONE || self.id_of(child).is_some() {
                return None;
            }
            let aware = self.conn.get_property(false, child, self.atoms.XdndAware, AtomEnum::ANY, 0, 1).ok()?.reply().ok()?;
            if aware.value_len > 0 {
                return Some(child);
            }
            window = child;
        }
        None
    }

    fn drag_motion(&mut self, x: i16, y: i16, time: u32) {
        let target = self.drop_aware_at(x, y);
        let Some(mut drag) = self.drag.take() else { return };
        let Some(me) = self.windows.get(&drag.source).map(|w| w.xid) else { return };
        let a = self.atoms;
        if target != drag.target {
            if let Some(old) = drag.target {
                self.send_client(old, a.XdndLeave, [me, 0, 0, 0, 0]);
            }
            drag.target = target;
            drag.accepted = false;
            if let Some(new) = target {
                self.send_client(new, a.XdndEnter, [me, 5 << 24, a.URI_LIST, 0, 0]);
            }
        }
        if let Some(t) = drag.target {
            let at = ((x as u32) << 16) | (y as u16 as u32);
            self.send_client(t, a.XdndPosition, [me, 0, at, time, a.XdndActionCopy]);
        }
        self.drag = Some(drag);
    }

    fn drag_release(&mut self, time: u32) {
        let _ = self.conn.ungrab_pointer(CURRENT_TIME);
        let Some(mut drag) = self.drag.take() else { return };
        let Some(me) = self.windows.get(&drag.source).map(|w| w.xid) else { return };
        let Some(t) = drag.target else { return };
        if drag.accepted {
            self.send_client(t, self.atoms.XdndDrop, [me, 0, time, 0, 0]);
            drag.dropped = true;
            self.drag = Some(drag); // the target still has to read the selection
        } else {
            self.send_client(t, self.atoms.XdndLeave, [me, 0, 0, 0, 0]);
        }
    }

    fn client_message(&mut self, e: ClientMessageEvent) {
        let a = self.atoms;
        let data = e.data.as_data32();
        let source = data[0];
        if e.type_ == a.XdndEnter {
            let mut types = data[2..5].to_vec();
            if data[1] & 1 != 0 {
                if let Some(r) = self
                    .conn
                    .get_property(false, source, a.XdndTypeList, AtomEnum::ATOM, 0, 256)
                    .ok()
                    .and_then(|c| c.reply().ok())
                {
                    types = r.value32().map(|v| v.collect()).unwrap_or_default();
                }
            }
            // Our own drag passing over the island must not land on the shelf again.
            self.drop_from = (types.contains(&a.URI_LIST) && self.id_of(source).is_none()).then_some((source, false));
        } else if e.type_ == a.XdndPosition {
            let Some(id) = self.id_of(e.window) else { return };
            let ours = matches!(self.drop_from, Some((s, _)) if s == source);
            let (x, y) = ((data[2] >> 16) as i16 as i32, data[2] as u16 as i16 as i32);
            self.send_client(source, a.XdndStatus, [e.window, ours as u32, 0, 0, if ours { a.XdndActionCopy } else { NONE }]);
            if ours {
                self.hover = Some((id, x, y));
                self.drop_target = id;
                let entered = self.drop_from.is_some_and(|d| d.1);
                self.drop_from = Some((source, true));
                win::push(if entered { Ev::DragOver } else { Ev::DragEnter });
            }
        } else if e.type_ == a.XdndLeave {
            if self.drop_from.take().is_some_and(|d| d.1) {
                self.hover = None;
                win::push(Ev::DragLeave);
            }
        } else if e.type_ == a.XdndDrop {
            if self.drop_from.is_some() {
                let _ = self.conn.convert_selection(e.window, a.XdndSelection, a.URI_LIST, a.NOTCH_DROP, data[2]);
            }
        } else if e.type_ == a.XdndStatus {
            if let Some(d) = self.drag.as_mut().filter(|d| d.target == Some(source)) {
                d.accepted = data[1] & 1 != 0;
            }
        } else if e.type_ == a.XdndFinished {
            self.drag = None;
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Expose(e) if e.count == 0 => {
                if let Some(w) = self.id_of(e.window).and_then(|id| self.windows.get(&id)) {
                    self.draw(w);
                }
            }
            Event::MotionNotify(e) => {
                if self.drag.as_ref().is_some_and(|d| !d.dropped) {
                    self.drag_motion(e.root_x, e.root_y, e.time);
                } else if let Some(id) = self.id_of(e.event) {
                    self.hover = Some((id, e.root_x as i32, e.root_y as i32));
                    win::push(Ev::Mouse);
                }
            }
            Event::EnterNotify(e) => {
                if let Some(id) = self.id_of(e.event) {
                    self.hover = Some((id, e.root_x as i32, e.root_y as i32));
                    win::push(Ev::Mouse);
                }
            }
            Event::LeaveNotify(e) => {
                if e.mode == NotifyMode::NORMAL && self.buttons == 0 && self.id_of(e.event).is_some() {
                    self.hover = None;
                    win::push(Ev::Mouse);
                }
            }
            Event::ButtonPress(e) => {
                let Some(id) = self.id_of(e.event) else { return };
                self.hover = Some((id, e.root_x as i32, e.root_y as i32));
                let (x, y) = (e.event_x as i32, e.event_y as i32);
                match e.detail {
                    1..=3 => {
                        self.buttons |= 1 << (e.detail - 1);
                        let btn = match e.detail {
                            1 => Btn::Left,
                            2 => Btn::Middle,
                            _ => Btn::Right,
                        };
                        win::push(Ev::Down(btn, x, y));
                    }
                    4 => win::push(Ev::Wheel(120)),
                    5 => win::push(Ev::Wheel(-120)),
                    6 => win::push(Ev::HWheel(-120)),
                    7 => win::push(Ev::HWheel(120)),
                    _ => {}
                }
            }
            Event::ButtonRelease(e) => {
                if (1..=3).contains(&e.detail) {
                    self.buttons &= !(1 << (e.detail - 1));
                    if e.detail == 1 && self.drag.as_ref().is_some_and(|d| !d.dropped) {
                        self.drag_release(e.time);
                    }
                    win::push(Ev::Mouse);
                }
            }
            Event::KeyPress(e) => {
                if e.event == self.root {
                    let mods = u16::from(e.state) & HOTKEY_MODS;
                    if let Some((&id, _)) = self.grabs.iter().find(|(_, g)| **g == (e.detail, mods)) {
                        win::push(if id == win::LAUNCHER_HOTKEY_ID { Ev::LauncherHotkey } else { Ev::Hotkey });
                    }
                } else {
                    self.key_press(e.detail, e.state);
                }
            }
            Event::FocusIn(e) => {
                if let Some(w) = self.id_of(e.event).and_then(|id| self.windows.get_mut(&id)) {
                    w.focused = true;
                }
            }
            Event::FocusOut(e) => {
                if e.mode == NotifyMode::GRAB || e.mode == NotifyMode::UNGRAB {
                    return;
                }
                if let Some(w) = self.id_of(e.event).and_then(|id| self.windows.get_mut(&id)) {
                    if w.focused {
                        w.focused = false;
                        win::push(Ev::LostFocus);
                    }
                }
            }
            Event::ClientMessage(e) => self.client_message(e),
            Event::SelectionNotify(e) => {
                let a = self.atoms;
                if e.selection != a.XdndSelection {
                    return;
                }
                let text = self
                    .conn
                    .get_property(true, e.requestor, a.NOTCH_DROP, AtomEnum::ANY, 0, 1 << 18)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| String::from_utf8_lossy(&r.value).into_owned())
                    .unwrap_or_default();
                if let Some((source, _)) = self.drop_from.take() {
                    win::set_dropped(backend::uri_list_paths(&text));
                    self.send_client(source, a.XdndFinished, [e.requestor, 1, a.XdndActionCopy, 0, 0]);
                    win::push(Ev::Dropped);
                }
            }
            Event::SelectionRequest(e) => {
                let a = self.atoms;
                let property = if e.property == NONE { e.target } else { e.property };
                let mut sent = NONE;
                if let Some(d) = self.drag.as_ref().filter(|_| e.selection == a.XdndSelection) {
                    if e.target == a.URI_LIST {
                        let _ = self.conn.change_property8(PropMode::REPLACE, e.requestor, property, e.target, &d.data);
                        sent = property;
                    } else if e.target == a.TARGETS {
                        let _ = self.conn.change_property32(PropMode::REPLACE, e.requestor, property, AtomEnum::ATOM, &[a.URI_LIST]);
                        sent = property;
                    }
                }
                let reply = SelectionNotifyEvent {
                    response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: e.time,
                    requestor: e.requestor,
                    selection: e.selection,
                    target: e.target,
                    property: sent,
                };
                let _ = self.conn.send_event(false, e.requestor, EventMask::NO_EVENT, reply);
            }
            Event::RandrScreenChangeNotify(_) => win::push(Ev::DisplayChange),
            _ => {}
        }
    }

    fn drain(&mut self) {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(e)) => self.pending.push_back(e),
                Ok(None) => break,
                Err(e) => {
                    eprintln!("notch-island: lost the X11 connection: {e}");
                    super::quit();
                    break;
                }
            }
        }
    }
}

/// The modifiers a hotkey is matched on (locks do not count).
const HOTKEY_MODS: u16 = 1 | 4 | 8 | 64; // Shift, Control, Mod1 (Alt), Mod4 (Super)

/// The character a keysym types (Latin-1, direct Unicode and the keypad).
fn keysym_char(sym: u32) -> Option<char> {
    match sym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(sym),
        0x0100_0100..=0x0110_ffff => char::from_u32(sym - 0x0100_0000),
        0xffaa..=0xffb9 | 0xff80 | 0xffbd => char::from_u32(sym - 0xff80),
        _ => None,
    }
}

/// The keysym of a Win32 virtual-key code, for the hotkeys.
pub fn vk_keysym(vk: u32) -> Option<u32> {
    Some(match vk {
        0x41..=0x5A => vk + 0x20, // letters: the lower-case keysym
        0x30..=0x39 | 0x20 => vk,
        0x70..=0x87 => 0xffbe + (vk - 0x70),
        0x0D => 0xff0d,
        0x09 => 0xff09,
        0x08 => 0xff08,
        0x1B => 0xff1b,
        0x25 => 0xff51,
        0x26 => 0xff52,
        0x27 => 0xff53,
        0x28 => 0xff54,
        0x24 => 0xff50,
        0x23 => 0xff57,
        0x21 => 0xff55,
        0x22 => 0xff56,
        0x2D => 0xff63,
        0x2E => 0xffff,
        0x13 => 0xff13,
        0xC0 => 0x60,
        0xBD => 0x2d,
        0xBB => 0x3d,
        0xBC => 0x2c,
        0xBE => 0x2e,
        0xBF => 0x2f,
        0xDC => 0x5c,
        0xBA => 0x3b,
        0xDE => 0x27,
        0xDB => 0x5b,
        0xDD => 0x5d,
        _ => return None,
    })
}

impl Backend for X11 {
    fn fd(&self) -> RawFd {
        self.conn.stream().as_raw_fd()
    }

    fn pump(&mut self) {
        let _ = self.conn.flush();
        self.drain();
        while let Some(e) = self.pending.pop_front() {
            self.handle(e);
        }
        let _ = self.conn.flush();
    }

    fn has_pending(&mut self) -> bool {
        self.drain();
        !self.pending.is_empty()
    }

    fn next_deadline(&self) -> Option<Instant> {
        None
    }

    fn monitors(&mut self) -> Vec<Monitor> {
        let listed = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.monitors)
            .unwrap_or_default();
        let dpi = (self.scale * 96.0).round() as u32;
        let mut out: Vec<Monitor> = listed
            .iter()
            .enumerate()
            .map(|(i, m)| Monitor {
                left: m.x as i32,
                top: m.y as i32,
                right: m.x as i32 + m.width as i32,
                bottom: m.y as i32 + m.height as i32,
                dpi,
                primary: m.primary,
                device: i as u32 + 1,
                handle: m.name as isize,
            })
            .collect();
        if out.is_empty() {
            let screen = self.conn.setup().roots.iter().find(|s| s.root == self.root);
            let (w, h) = screen.map_or((1920, 1080), |s| (s.width_in_pixels as i32, s.height_in_pixels as i32));
            out.push(Monitor { left: 0, top: 0, right: w, bottom: h, dpi, primary: true, device: 1, handle: 1 });
        }
        super::set_geometry(
            out.iter()
                .map(|m| MonitorGeo {
                    handle: m.handle,
                    logical: (m.left, m.top, m.right - m.left, m.bottom - m.top),
                    scale: 1.0,
                    phys: (m.left, m.top),
                })
                .collect(),
        );
        out
    }

    fn create(&mut self, interactive: bool) -> isize {
        let id = self.next_id;
        self.next_id += 1;
        match self.new_window(interactive) {
            Ok(w) => {
                self.windows.insert(id, w);
            }
            Err(e) => eprintln!("notch-island: cannot create a window: {e}"),
        }
        id
    }

    fn destroy(&mut self, id: isize) {
        if let Some(w) = self.windows.remove(&id) {
            let _ = self.conn.free_gc(w.gc);
            let _ = self.conn.destroy_window(w.xid);
        }
        if self.hover.is_some_and(|h| h.0 == id) {
            self.hover = None;
        }
    }

    fn place(&mut self, id: isize, _monitor: &Monitor, origin: (i32, i32), size: (i32, i32)) {
        let Some(w) = self.windows.get_mut(&id) else { return };
        if w.origin != origin || w.size != size || w.moved {
            w.origin = origin;
            w.size = size;
            w.moved = false;
            let aux = ConfigureWindowAux::new()
                .x(origin.0)
                .y(origin.1)
                .width(size.0.max(1) as u32)
                .height(size.1.max(1) as u32);
            let _ = self.conn.configure_window(w.xid, &aux);
        }
    }

    fn present(&mut self, id: isize, rgba: &[u8]) {
        let Some(w) = self.windows.get_mut(&id) else { return };
        w.frame.resize(rgba.len(), 0);
        for (d, p) in w.frame.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
            d.copy_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
        w.frame_size = w.size;
        let w = &self.windows[&id];
        self.draw(w);
        let _ = self.conn.flush();
    }

    fn set_visible(&mut self, id: isize, on: bool) {
        let Some(w) = self.windows.get_mut(&id) else { return };
        if w.visible == on {
            return;
        }
        w.visible = on;
        let w = &self.windows[&id];
        if on {
            let _ = self.conn.map_window(w.xid);
            self.raise(w);
            self.draw(w);
        } else {
            let _ = self.conn.unmap_window(w.xid);
            if self.hover.is_some_and(|h| h.0 == id) {
                self.hover = None;
            }
        }
        let _ = self.conn.flush();
    }

    fn set_input_rect(&mut self, id: isize, rect: Option<RECT>) {
        let Some(w) = self.windows.get(&id) else { return };
        let rects: Vec<Rectangle> = rect
            .filter(|_| w.interactive)
            .map(|r| Rectangle {
                x: r.left as i16,
                y: r.top as i16,
                width: (r.right - r.left).max(0) as u16,
                height: (r.bottom - r.top).max(0) as u16,
            })
            .into_iter()
            .collect();
        let set = |kind| {
            let _ = self.conn.shape_rectangles(shape::SO::SET, kind, ClipOrdering::UNSORTED, w.xid, 0, 0, &rects);
        };
        set(shape::SK::INPUT);
        // Without a compositor transparent pixels would be black: cut the window to the pill.
        if !self.composited && rect.is_some() {
            set(shape::SK::BOUNDING);
        }
    }

    fn set_layer(&mut self, id: isize, layer: Layer) {
        let Some(w) = self.windows.get_mut(&id) else { return };
        if w.layer != layer {
            w.layer = layer;
            let w = &self.windows[&id];
            self.raise(w);
        }
    }

    fn restack(&mut self, id: isize) {
        if let Some(w) = self.windows.get(&id).filter(|w| w.visible) {
            self.raise(w);
        }
    }

    fn set_keyboard(&mut self, id: isize, on: bool) {
        let Some((xid, focused)) = self.windows.get(&id).map(|w| (w.xid, w.focused)) else { return };
        if on && !focused {
            if let Some(f) = self.conn.get_input_focus().ok().and_then(|c| c.reply().ok()) {
                if self.id_of(f.focus).is_none() {
                    self.previous_focus = f.focus;
                }
            }
            let _ = self.conn.set_input_focus(InputFocus::PARENT, xid, CURRENT_TIME);
            if crate::linux::wayland_session() {
                self.xwayland_grab(xid);
            }
        } else if !on && focused {
            if crate::linux::wayland_session() {
                let _ = self.conn.ungrab_keyboard(CURRENT_TIME);
            }
            if let Some(w) = self.windows.get_mut(&id) {
                w.focused = false;
            }
            let back = if self.previous_focus == NONE { u32::from(InputFocus::POINTER_ROOT) } else { self.previous_focus };
            let _ = self.conn.set_input_focus(InputFocus::PARENT, back, CURRENT_TIME);
        }
        let _ = self.conn.flush();
    }

    fn has_keyboard(&self, id: isize) -> bool {
        self.windows.get(&id).is_some_and(|w| w.focused)
    }

    fn pointer(&self) -> (i32, i32) {
        self.hover.map_or(NOWHERE, |h| (h.1, h.2))
    }

    fn pointer_on(&self, id: isize) -> Option<(i32, i32)> {
        let (over, x, y) = self.hover?;
        let w = self.windows.get(&id).filter(|_| over == id)?;
        Some((x - w.origin.0, y - w.origin.1))
    }

    fn button_down(&self) -> bool {
        self.buttons & 1 != 0
    }

    fn drag_out(&mut self, id: isize, path: &str) {
        let Some(xid) = self.windows.get(&id).map(|w| w.xid) else { return };
        let _ = self.conn.set_selection_owner(xid, self.atoms.XdndSelection, CURRENT_TIME);
        let grabbed = self
            .conn
            .grab_pointer(
                false,
                xid,
                EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                NONE,
                NONE,
                CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok());
        if grabbed.is_some() {
            let data = format!("{}\r\n", backend::file_uri(path)).into_bytes();
            self.drag = Some(DragOut { source: id, data, target: None, accepted: false, dropped: false });
        }
    }

    fn flush(&mut self) {
        let _ = self.conn.flush();
    }

    fn grab_key(&mut self, id: i32, hotkey: Option<(u32, u32)>) -> Option<bool> {
        // Root grabs only see keys typed into X windows on XWayland: the portal is used there.
        if super::wayland_session() {
            return None;
        }
        let locks = [0u16, 2, 16, 18]; // Caps Lock and Num Lock must not matter
        if let Some((code, mods)) = self.grabs.remove(&id) {
            for l in locks {
                let _ = self.conn.ungrab_key(code, self.root, ModMask::from(mods | l));
            }
        }
        let Some((win_mods, vk)) = hotkey else { return Some(true) };
        let Some(sym) = vk_keysym(vk) else { return Some(false) };
        let code = (0..self.keysyms.len() / self.per_keycode.max(1))
            .find(|i| self.keysyms[i * self.per_keycode] == sym)
            .map(|i| i as u8 + self.min_keycode);
        let Some(code) = code else { return Some(false) };
        use crate::launcher::modk;
        let mods = [(modk::SHIFT, 1u16), (modk::CONTROL, 4), (modk::ALT, 8), (modk::WIN, 64)]
            .iter()
            .filter(|(bit, _)| win_mods & bit != 0)
            .fold(0, |a, (_, x)| a | x);
        for l in locks {
            let done = self
                .conn
                .grab_key(true, self.root, ModMask::from(mods | l), code, GrabMode::ASYNC, GrabMode::ASYNC)
                .ok()
                .map(|c| c.check().is_ok());
            if done != Some(true) {
                return Some(false); // another program owns it
            }
        }
        self.grabs.insert(id, (code, mods));
        Some(true)
    }
}
