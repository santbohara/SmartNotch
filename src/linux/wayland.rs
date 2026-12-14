//! Wayland backend: every overlay window is a `wlr-layer-shell` surface anchored to the top edge
//! of one output (KDE Plasma, Sway, Hyprland and other wlroots compositors). The pointer is only
//! seen over our own input region, so the region is kept to what is drawn.

use super::backend::{self, key_event, Backend, Layer, NOWHERE};
use super::MonitorGeo;
use crate::display::Monitor;
use crate::ffi::RECT;
use crate::win::{self, Btn, Ev};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wayland_client::globals::{registry_queue_init, GlobalList, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_compositor::WlCompositor,
    wl_data_device::{self, WlDataDevice},
    wl_data_device_manager::{DndAction, WlDataDeviceManager},
    wl_data_offer::{self, WlDataOffer},
    wl_data_source::{self, WlDataSource},
    wl_keyboard::{self, WlKeyboard},
    wl_output::{self, WlOutput},
    wl_pointer::{self, WlPointer},
    wl_region::WlRegion,
    wl_registry::{self, WlRegistry},
    wl_seat::{self, WlSeat},
    wl_shm::{self, WlShm},
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_client::{delegate_noop, event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};
use xkbcommon_dl as xkb;

/// Spreads logical output positions apart, so that monitors with different scales never overlap in
/// the app's physical coordinates.
const SPREAD: i32 = 4;
const URI_LIST: &str = "text/uri-list";

struct Output {
    global: u32,
    wl: WlOutput,
    xdg: Option<ZxdgOutputV1>,
    mode: (i32, i32),
    rotated: bool,
    int_scale: i32,
    logical_pos: (i32, i32),
    logical_size: (i32, i32),
}

impl Output {
    fn handle(&self) -> isize {
        self.global as isize + 1
    }

    /// `(logical rectangle, physical size, scale)`.
    fn geometry(&self) -> Option<((i32, i32, i32, i32), (i32, i32), f32)> {
        let (mut w, mut h) = self.mode;
        if w <= 0 || h <= 0 {
            return None;
        }
        if self.rotated {
            std::mem::swap(&mut w, &mut h);
        }
        let (mut lw, mut lh) = self.logical_size;
        if lw <= 0 || lh <= 0 {
            (lw, lh) = (w / self.int_scale.max(1), h / self.int_scale.max(1));
        }
        Some(((self.logical_pos.0, self.logical_pos.1, lw, lh), (w, h), w as f32 / lw as f32))
    }
}

struct Buffer {
    wl: WlBuffer,
    map: *mut u8,
    len: usize,
    size: (i32, i32),
    busy: Arc<AtomicBool>,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.wl.destroy();
        unsafe { libc::munmap(self.map as *mut libc::c_void, self.len) };
    }
}

/// The protocol objects of a window while it is on screen.
struct Live {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: WpViewport,
    configured: bool,
    output: isize,
    buffers: Vec<Buffer>,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.viewport.destroy();
        self.layer.destroy();
        self.surface.destroy();
    }
}

struct Surf {
    interactive: bool,
    layer: Layer,
    visible: bool,
    monitor: isize,
    scale: f32,
    origin: (i32, i32),
    size: (i32, i32),
    input: Option<RECT>,
    keyboard: bool,
    focused: bool,
    /// The last frame as BGRA (what `wl_shm`'s ARGB8888 is in memory), and its size.
    frame: Vec<u8>,
    frame_size: (i32, i32),
    live: Option<Live>,
}

struct Keys {
    context: *mut xkb::xkb_context,
    keymap: *mut xkb::xkb_keymap,
    state: *mut xkb::xkb_state,
    /// Characters per second and delay before repeating (0 = no repeat).
    rate: u32,
    delay: Duration,
    held: Option<(u32, Instant)>,
}

#[derive(Default)]
struct Offer {
    mimes: Mutex<Vec<String>>,
}

struct State {
    qh: QueueHandle<State>,
    compositor: WlCompositor,
    shm: WlShm,
    shell: ZwlrLayerShellV1,
    viewporter: WpViewporter,
    xdg_outputs: Option<ZxdgOutputManagerV1>,
    cursor_shapes: Option<WpCursorShapeManagerV1>,
    data_manager: Option<WlDataDeviceManager>,
    seat: Option<WlSeat>,
    pointer: Option<WlPointer>,
    cursor_device: Option<WpCursorShapeDeviceV1>,
    keyboard: Option<WlKeyboard>,
    data_device: Option<WlDataDevice>,
    outputs: Vec<Output>,
    surfaces: HashMap<isize, Surf>,
    next_id: isize,
    /// Window under the pointer and the position in it, in logical units.
    hover: Option<(isize, f64, f64)>,
    buttons: u32,
    press_serial: u32,
    wheel: (f64, f64),
    wheel120: (i32, i32),
    keys: Keys,
    /// A file drag from another application over one of our windows.
    dnd: Option<WlDataOffer>,
    /// Our own drag out of the shelf: the source and the list it offers.
    drag: Option<(WlDataSource, String)>,
}

pub struct Wayland {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
}

impl Wayland {
    pub fn connect() -> Result<Wayland, String> {
        let err = |what: &str, e: &dyn std::fmt::Display| format!("{what}: {e}");
        let conn = Connection::connect_to_env().map_err(|e| err("connect", &e))?;
        let (globals, mut queue): (GlobalList, EventQueue<State>) =
            registry_queue_init(&conn).map_err(|e| err("registry", &e))?;
        let qh = queue.handle();
        let compositor: WlCompositor = globals.bind(&qh, 4..=5, ()).map_err(|e| err("wl_compositor", &e))?;
        let shm: WlShm = globals.bind(&qh, 1..=1, ()).map_err(|e| err("wl_shm", &e))?;
        let shell: ZwlrLayerShellV1 = globals.bind(&qh, 1..=4, ()).map_err(|e| err("zwlr_layer_shell_v1", &e))?;
        let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ()).map_err(|e| err("wp_viewporter", &e))?;
        let xkb_lib = xkb::xkbcommon_option().ok_or("libxkbcommon.so.0 is missing")?;
        let context = unsafe { (xkb_lib.xkb_context_new)(xkb::xkb_context_flags::XKB_CONTEXT_NO_FLAGS) };
        let mut state = State {
            qh: qh.clone(),
            compositor,
            shm,
            shell,
            viewporter,
            xdg_outputs: globals.bind(&qh, 1..=3, ()).ok(),
            cursor_shapes: globals.bind(&qh, 1..=1, ()).ok(),
            data_manager: globals.bind(&qh, 1..=3, ()).ok(),
            seat: globals.bind(&qh, 1..=8, ()).ok(),
            pointer: None,
            cursor_device: None,
            keyboard: None,
            data_device: None,
            outputs: Vec::new(),
            surfaces: HashMap::new(),
            next_id: 1,
            hover: None,
            buttons: 0,
            press_serial: 0,
            wheel: (0.0, 0.0),
            wheel120: (0, 0),
            keys: Keys {
                context,
                keymap: std::ptr::null_mut(),
                state: std::ptr::null_mut(),
                rate: 25,
                delay: Duration::from_millis(600),
                held: None,
            },
            dnd: None,
            drag: None,
        };
        let list = globals.contents().clone_list();
        for g in list.iter().filter(|g| g.interface == "wl_output") {
            state.add_output(globals.registry(), g.name, g.version);
        }
        if let (Some(m), Some(s)) = (&state.data_manager, &state.seat) {
            state.data_device = Some(m.get_data_device(s, &qh, ()));
        }
        // Outputs and seat capabilities arrive in answer to the binds above.
        for _ in 0..2 {
            queue.roundtrip(&mut state).map_err(|e| err("roundtrip", &e))?;
        }
        Ok(Wayland { conn, queue, state })
    }
}

impl State {
    fn add_output(&mut self, registry: &WlRegistry, global: u32, version: u32) {
        let wl: WlOutput = registry.bind(global, version.min(4), &self.qh, global);
        let xdg = self.xdg_outputs.as_ref().map(|m| m.get_xdg_output(&wl, &self.qh, global));
        self.outputs.push(Output {
            global,
            wl,
            xdg,
            mode: (0, 0),
            rotated: false,
            int_scale: 1,
            logical_pos: (0, 0),
            logical_size: (0, 0),
        });
    }

    fn output_mut(&mut self, global: u32) -> Option<&mut Output> {
        self.outputs.iter_mut().find(|o| o.global == global)
    }

    fn id_of(&self, surface: &WlSurface) -> Option<isize> {
        self.surfaces.iter().find(|(_, s)| s.live.as_ref().is_some_and(|l| &l.surface == surface)).map(|(id, _)| *id)
    }

    /// Physical position of the pointer inside window `id`.
    fn local(&self, id: isize) -> Option<(i32, i32)> {
        let (over, x, y) = self.hover?;
        let s = self.surfaces.get(&id).filter(|_| over == id)?;
        Some(((x * s.scale as f64).round() as i32, (y * s.scale as f64).round() as i32))
    }

    fn logical_size(s: &Surf) -> (u32, u32) {
        let f = |v: i32| ((v as f32 / s.scale.max(0.1)).round() as u32).max(1);
        (f(s.size.0), f(s.size.1))
    }

    fn layer_of(l: Layer) -> zwlr_layer_shell_v1::Layer {
        match l {
            Layer::Bottom => zwlr_layer_shell_v1::Layer::Bottom,
            Layer::Top => zwlr_layer_shell_v1::Layer::Top,
            Layer::Overlay => zwlr_layer_shell_v1::Layer::Overlay,
        }
    }

    fn apply_input(&self, s: &Surf) {
        let Some(live) = &s.live else { return };
        let region = self.compositor.create_region(&self.qh, ());
        if let Some(r) = s.input.filter(|_| s.interactive) {
            let f = s.scale.max(0.1);
            let (x, y) = ((r.left as f32 / f).floor() as i32, (r.top as f32 / f).floor() as i32);
            let (right, bottom) = ((r.right as f32 / f).ceil() as i32, (r.bottom as f32 / f).ceil() as i32);
            region.add(x, y, right - x, bottom - y);
        }
        live.surface.set_input_region(Some(&region));
        region.destroy();
    }

    /// Create the protocol objects of a visible window; the first frame follows the configure.
    fn map(&mut self, id: isize) {
        let Some(s) = self.surfaces.get(&id) else { return };
        if s.live.is_some() || !s.visible || s.size.0 <= 0 {
            return;
        }
        let output = self.outputs.iter().find(|o| o.handle() == s.monitor).map(|o| o.wl.clone());
        let surface = self.compositor.create_surface(&self.qh, ());
        let layer = self.shell.get_layer_surface(
            &surface,
            output.as_ref(),
            Self::layer_of(s.layer),
            "notch-island".to_string(),
            &self.qh,
            id,
        );
        let (w, h) = Self::logical_size(s);
        layer.set_anchor(Anchor::Top);
        layer.set_size(w, h);
        // -1: at the very top edge, over panels, and reserving no space.
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(if s.keyboard { KeyboardInteractivity::Exclusive } else { KeyboardInteractivity::None });
        let viewport = self.viewporter.get_viewport(&surface, &self.qh, ());
        let monitor = s.monitor;
        let live = Live { surface, layer, viewport, configured: false, output: monitor, buffers: Vec::new() };
        if let Some(s) = self.surfaces.get_mut(&id) {
            s.live = Some(live);
        }
        if let Some(s) = self.surfaces.get(&id) {
            self.apply_input(s);
            if let Some(live) = &s.live {
                live.surface.commit();
            }
        }
    }

    fn unmap(&mut self, id: isize) {
        if let Some(s) = self.surfaces.get_mut(&id) {
            s.live = None;
            s.focused = false;
        }
        if self.hover.is_some_and(|h| h.0 == id) {
            self.hover = None;
            self.buttons = 0;
        }
    }

    fn new_buffer(shm: &WlShm, qh: &QueueHandle<State>, w: i32, h: i32) -> Option<Buffer> {
        let len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        let fd = unsafe { libc::memfd_create(c"notch-island".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
            return None;
        }
        let map = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0)
        };
        if map == libc::MAP_FAILED {
            return None;
        }
        let busy = Arc::new(AtomicBool::new(false));
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let wl = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, qh, busy.clone());
        pool.destroy();
        Some(Buffer { wl, map: map as *mut u8, len, size: (w, h), busy })
    }

    /// Put the last frame on screen.
    fn commit(&mut self, id: isize) {
        let Some(s) = self.surfaces.get_mut(&id) else { return };
        let (w, h) = s.frame_size;
        let logical = Self::logical_size(s);
        // A frame of an old size would be stretched: wait for one that fits.
        if s.frame_size != s.size || s.frame.len() != (w.max(0) as usize) * (h.max(0) as usize) * 4 || w <= 0 {
            return;
        }
        let Some(live) = s.live.as_mut().filter(|l| l.configured) else { return };
        live.buffers.retain(|b| b.size == (w, h) || b.busy.load(Ordering::Relaxed));
        let free = live.buffers.iter().position(|b| b.size == (w, h) && !b.busy.load(Ordering::Relaxed));
        let i = match free {
            Some(i) => i,
            None if live.buffers.len() < 6 => {
                let Some(b) = Self::new_buffer(&self.shm, &self.qh, w, h) else { return };
                live.buffers.push(b);
                live.buffers.len() - 1
            }
            None => return,
        };
        let b = &live.buffers[i];
        unsafe { std::ptr::copy_nonoverlapping(s.frame.as_ptr(), b.map, s.frame.len()) };
        b.busy.store(true, Ordering::Relaxed);
        live.viewport.set_destination(logical.0 as i32, logical.1 as i32);
        live.surface.attach(Some(&b.wl), 0, 0);
        live.surface.damage_buffer(0, 0, w, h);
        live.surface.commit();
    }

    fn key(&mut self, key: u32) {
        let Some(x) = xkb::xkbcommon_option() else { return };
        if self.keys.state.is_null() {
            return;
        }
        let code = key + 8; // evdev to X keycodes
        let active = |name: &std::ffi::CStr| unsafe {
            (x.xkb_state_mod_name_is_active)(self.keys.state, name.as_ptr(), xkb::xkb_state_component::XKB_STATE_MODS_EFFECTIVE) > 0
        };
        let sym = unsafe { (x.xkb_state_key_get_one_sym)(self.keys.state, code) };
        let ch = char::from_u32(unsafe { (x.xkb_state_key_get_utf32)(self.keys.state, code) }).filter(|c| *c != '\0');
        if let Some(ev) = key_event(sym, ch, active(c"Control"), active(c"Mod1")) {
            win::push(ev);
        }
    }

    fn set_keymap(&mut self, fd: OwnedFd, size: u32) {
        let Some(x) = xkb::xkbcommon_option() else { return };
        let len = size as usize;
        if len == 0 {
            return;
        }
        let map = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, fd.as_raw_fd(), 0) };
        if map == libc::MAP_FAILED {
            return;
        }
        unsafe {
            let keymap = (x.xkb_keymap_new_from_string)(
                self.keys.context,
                map as *const libc::c_char,
                xkb::xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                xkb::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            );
            libc::munmap(map, len);
            if keymap.is_null() {
                return;
            }
            if !self.keys.state.is_null() {
                (x.xkb_state_unref)(self.keys.state);
                (x.xkb_keymap_unref)(self.keys.keymap);
            }
            self.keys.keymap = keymap;
            self.keys.state = (x.xkb_state_new)(keymap);
        }
    }

    /// Read the file list of a drop. The other side writes while we read, with a time limit.
    fn receive(conn: &Connection, offer: &WlDataOffer) -> Vec<String> {
        let mut fds = [0 as RawFd; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Vec::new();
        }
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        offer.receive(URI_LIST.to_string(), write.as_fd());
        let _ = conn.flush();
        drop(write);
        let mut file = std::fs::File::from(read);
        let mut text = Vec::new();
        let mut chunk = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(2);
        while text.len() < 1 << 20 {
            let mut p = libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let left = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
            if unsafe { libc::poll(&mut p, 1, left) } <= 0 {
                break;
            }
            match file.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => text.extend_from_slice(&chunk[..n]),
            }
        }
        backend::uri_list_paths(&String::from_utf8_lossy(&text))
    }
}

impl Backend for Wayland {
    fn fd(&self) -> RawFd {
        self.conn.backend().poll_fd().as_raw_fd()
    }

    fn pump(&mut self) {
        let _ = self.conn.flush();
        if let Some(guard) = self.queue.prepare_read() {
            let _ = guard.read(); // WouldBlock when there is nothing to read
        }
        if let Err(e) = self.queue.dispatch_pending(&mut self.state) {
            eprintln!("notch-island: lost the Wayland connection: {e}");
            super::quit();
        }
        if self.conn.protocol_error().is_some() {
            super::quit();
        }
        // Key repeat is the client's job on Wayland.
        if let Some((key, at)) = self.state.keys.held {
            let now = Instant::now();
            if now >= at {
                self.state.key(key);
                let every = Duration::from_millis(1000 / self.state.keys.rate.max(1) as u64);
                self.state.keys.held = Some((key, now + every));
            }
        }
        let _ = self.conn.flush();
    }

    fn has_pending(&mut self) -> bool {
        self.queue.dispatch_pending(&mut self.state).map_or(true, |n| n > 0)
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.state.keys.held.map(|h| h.1)
    }

    fn monitors(&mut self) -> Vec<Monitor> {
        let mut found: Vec<_> = self.state.outputs.iter().filter_map(|o| Some((o.handle(), o.geometry()?))).collect();
        found.sort_by_key(|(_, (l, _, _))| (l.0, l.1));
        // Wayland has no "main display": take the one at the origin of the layout.
        let primary = found.iter().position(|(_, (l, _, _))| l.0 == 0 && l.1 == 0).unwrap_or(0);
        let mut geo = Vec::new();
        let mut out = Vec::new();
        for (i, (handle, (logical, phys, scale))) in found.into_iter().enumerate() {
            let (left, top) = (logical.0 * SPREAD, logical.1 * SPREAD);
            geo.push(MonitorGeo { handle, logical, scale, phys: (left, top) });
            out.push(Monitor {
                left,
                top,
                right: left + phys.0,
                bottom: top + phys.1,
                dpi: (scale * 96.0).round() as u32,
                primary: i == primary,
                device: i as u32 + 1,
                handle,
            });
        }
        super::set_geometry(geo);
        out
    }

    fn create(&mut self, interactive: bool) -> isize {
        let id = self.state.next_id;
        self.state.next_id += 1;
        self.state.surfaces.insert(
            id,
            Surf {
                interactive,
                layer: Layer::Top,
                visible: false,
                monitor: 0,
                scale: 1.0,
                origin: (0, 0),
                size: (0, 0),
                input: None,
                keyboard: false,
                focused: false,
                frame: Vec::new(),
                frame_size: (0, 0),
                live: None,
            },
        );
        id
    }

    fn destroy(&mut self, id: isize) {
        self.state.unmap(id);
        self.state.surfaces.remove(&id);
    }

    fn place(&mut self, id: isize, monitor: &Monitor, origin: (i32, i32), size: (i32, i32)) {
        let Some(s) = self.state.surfaces.get_mut(&id) else { return };
        let scale = monitor.dpi.max(96) as f32 / 96.0;
        let resized = s.size != size || s.scale != scale;
        s.monitor = monitor.handle;
        s.origin = origin;
        s.size = size;
        s.scale = scale;
        // A layer surface cannot move to another output: it is made anew by the next frame.
        if s.live.as_ref().is_some_and(|l| l.output != monitor.handle) {
            self.state.unmap(id);
            return;
        }
        if resized {
            let (w, h) = State::logical_size(s);
            if let Some(live) = &s.live {
                live.layer.set_size(w, h);
            }
            if let Some(s) = self.state.surfaces.get(&id) {
                self.state.apply_input(s);
                if let Some(live) = &s.live {
                    live.surface.commit();
                }
            }
        }
    }

    fn present(&mut self, id: isize, rgba: &[u8]) {
        let Some(s) = self.state.surfaces.get_mut(&id) else { return };
        s.frame.resize(rgba.len(), 0);
        for (d, p) in s.frame.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
            d.copy_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
        s.frame_size = s.size;
        if !s.visible {
            return;
        }
        if s.live.is_none() {
            self.state.map(id);
        } else {
            self.state.commit(id);
        }
    }

    fn set_visible(&mut self, id: isize, on: bool) {
        let Some(s) = self.state.surfaces.get_mut(&id) else { return };
        if s.visible == on {
            return;
        }
        s.visible = on;
        if on {
            self.state.map(id);
        } else {
            self.state.unmap(id);
        }
    }

    fn set_input_rect(&mut self, id: isize, rect: Option<RECT>) {
        let Some(s) = self.state.surfaces.get_mut(&id) else { return };
        let same = match (s.input, rect) {
            (Some(a), Some(b)) => (a.left, a.top, a.right, a.bottom) == (b.left, b.top, b.right, b.bottom),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        s.input = rect;
        if let Some(s) = self.state.surfaces.get(&id) {
            self.state.apply_input(s);
            if let Some(live) = &s.live {
                live.surface.commit();
            }
        }
    }

    fn set_layer(&mut self, id: isize, layer: Layer) {
        let Some(s) = self.state.surfaces.get_mut(&id) else { return };
        if s.layer == layer {
            return;
        }
        s.layer = layer;
        let Some(live) = &s.live else { return };
        if live.layer.version() >= 2 {
            live.layer.set_layer(State::layer_of(layer));
            live.surface.commit();
        } else {
            self.state.unmap(id);
            self.state.map(id);
        }
    }

    fn set_keyboard(&mut self, id: isize, on: bool) {
        let Some(s) = self.state.surfaces.get_mut(&id) else { return };
        if s.keyboard == on && (!on || s.focused) {
            return;
        }
        s.keyboard = on;
        if !on {
            s.focused = false;
        }
        if let Some(live) = &s.live {
            live.layer.set_keyboard_interactivity(if on { KeyboardInteractivity::Exclusive } else { KeyboardInteractivity::None });
            live.surface.commit();
        }
    }

    fn has_keyboard(&self, id: isize) -> bool {
        self.state.surfaces.get(&id).is_some_and(|s| s.focused)
    }

    fn pointer(&self) -> (i32, i32) {
        let Some((id, _, _)) = self.state.hover else { return NOWHERE };
        match (self.state.surfaces.get(&id), self.state.local(id)) {
            (Some(s), Some((x, y))) => (s.origin.0 + x, s.origin.1 + y),
            _ => NOWHERE,
        }
    }

    fn pointer_on(&self, id: isize) -> Option<(i32, i32)> {
        self.state.local(id)
    }

    fn button_down(&self) -> bool {
        self.state.buttons & 1 != 0
    }

    fn drag_out(&mut self, id: isize, path: &str) {
        let state = &mut self.state;
        let (Some(manager), Some(device)) = (&state.data_manager, &state.data_device) else { return };
        let Some(live) = state.surfaces.get(&id).and_then(|s| s.live.as_ref()) else { return };
        let source = manager.create_data_source(&state.qh, ());
        source.offer(URI_LIST.to_string());
        if source.version() >= 3 {
            source.set_actions(DndAction::Copy);
        }
        device.start_drag(Some(&source), &live.surface, None, state.press_serial);
        state.drag = Some((source, format!("{}\r\n", backend::file_uri(path))));
        // The compositor owns the pointer from here: no release event will follow.
        state.buttons = 0;
        state.hover = None;
        let _ = self.conn.flush();
    }

    fn flush(&mut self) {
        let _ = self.conn.flush();
    }
}

// ------------------------------------------------------------------ protocol events

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut State,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } if interface == "wl_output" => {
                state.add_output(registry, name, version);
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(i) = state.outputs.iter().position(|o| o.global == name) {
                    let gone = state.outputs.remove(i);
                    if let Some(x) = gone.xdg {
                        x.destroy();
                    }
                    let on_it: Vec<isize> =
                        state.surfaces.iter().filter(|(_, s)| s.monitor == name as isize + 1).map(|(id, _)| *id).collect();
                    for id in on_it {
                        state.unmap(id);
                    }
                    win::push(Ev::DisplayChange);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for State {
    fn event(state: &mut State, _: &WlOutput, event: wl_output::Event, global: &u32, _: &Connection, _: &QueueHandle<State>) {
        let Some(o) = state.output_mut(*global) else { return };
        match event {
            wl_output::Event::Geometry { x, y, transform, .. } => {
                if o.xdg.is_none() {
                    o.logical_pos = (x, y);
                }
                o.rotated = matches!(
                    transform,
                    WEnum::Value(
                        wl_output::Transform::_90
                            | wl_output::Transform::_270
                            | wl_output::Transform::Flipped90
                            | wl_output::Transform::Flipped270
                    )
                );
            }
            wl_output::Event::Mode { flags: WEnum::Value(f), width, height, .. } if f.contains(wl_output::Mode::Current) => {
                o.mode = (width, height);
            }
            wl_output::Event::Scale { factor } => o.int_scale = factor,
            wl_output::Event::Done => win::push(Ev::DisplayChange),
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut State,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        let Some(o) = state.output_mut(*global) else { return };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => o.logical_pos = (x, y),
            zxdg_output_v1::Event::LogicalSize { width, height } => o.logical_size = (width, height),
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, isize> for State {
    fn event(
        state: &mut State,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        id: &isize,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                if let Some(live) = state.surfaces.get_mut(id).and_then(|s| s.live.as_mut()).filter(|l| &l.layer == layer) {
                    live.configured = true;
                    state.commit(*id);
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                if state.surfaces.get(id).and_then(|s| s.live.as_ref()).is_some_and(|l| &l.layer == layer) {
                    state.unmap(*id);
                    win::push(Ev::DisplayChange);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, Arc<AtomicBool>> for State {
    fn event(_: &mut State, _: &WlBuffer, event: wl_buffer::Event, busy: &Arc<AtomicBool>, _: &Connection, _: &QueueHandle<State>) {
        if let wl_buffer::Event::Release = event {
            busy.store(false, Ordering::Relaxed);
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(state: &mut State, seat: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<State>) {
        let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = event else { return };
        if c.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
            let p = seat.get_pointer(qh, ());
            state.cursor_device = state.cursor_shapes.as_ref().map(|m| m.get_pointer(&p, qh, ()));
            state.pointer = Some(p);
        }
        if c.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
            state.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(state: &mut State, _: &WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<State>) {
        use wl_pointer::Event as E;
        match event {
            E::Enter { serial, surface, surface_x, surface_y } => {
                state.hover = state.id_of(&surface).map(|id| (id, surface_x, surface_y));
                if let Some(d) = &state.cursor_device {
                    d.set_shape(serial, Shape::Default);
                }
                win::push(Ev::Mouse);
            }
            E::Leave { .. } => {
                state.hover = None;
                state.buttons = 0;
                win::push(Ev::Mouse);
            }
            E::Motion { surface_x, surface_y, .. } => {
                if let Some(h) = &mut state.hover {
                    (h.1, h.2) = (surface_x, surface_y);
                }
                win::push(Ev::Mouse);
            }
            E::Button { serial, button, state: pressed, .. } => {
                let (btn, bit) = match button {
                    0x110 => (Btn::Left, 1),
                    0x111 => (Btn::Right, 2),
                    0x112 => (Btn::Middle, 4),
                    _ => return,
                };
                if matches!(pressed, WEnum::Value(wl_pointer::ButtonState::Pressed)) {
                    state.buttons |= bit;
                    state.press_serial = serial;
                    if let Some((x, y)) = state.hover.and_then(|h| state.local(h.0)) {
                        win::push(Ev::Down(btn, x, y));
                    }
                } else {
                    state.buttons &= !bit;
                    win::push(Ev::Mouse);
                }
            }
            E::Axis { axis: WEnum::Value(axis), value, .. } => {
                match axis {
                    wl_pointer::Axis::VerticalScroll => state.wheel.1 += value,
                    wl_pointer::Axis::HorizontalScroll => state.wheel.0 += value,
                    _ => {}
                }
                // Before version 5 there is no frame event to wait for.
                if state.pointer.as_ref().is_some_and(|p| p.version() < 5) {
                    state.flush_wheel();
                }
            }
            E::AxisDiscrete { axis: WEnum::Value(axis), discrete } => match axis {
                wl_pointer::Axis::VerticalScroll => state.wheel120.1 += discrete * 120,
                wl_pointer::Axis::HorizontalScroll => state.wheel120.0 += discrete * 120,
                _ => {}
            },
            E::AxisValue120 { axis: WEnum::Value(axis), value120 } => match axis {
                wl_pointer::Axis::VerticalScroll => state.wheel120.1 += value120,
                wl_pointer::Axis::HorizontalScroll => state.wheel120.0 += value120,
                _ => {}
            },
            E::Frame => state.flush_wheel(),
            _ => {}
        }
    }
}

impl State {
    /// Wayland scrolls down with positive values and about 10 units a notch; the app counts
    /// Windows' 120 per notch, positive away from the user.
    fn flush_wheel(&mut self) {
        let units = |steps: i32, smooth: f64| if steps != 0 { steps } else { (smooth * 12.0).round() as i32 };
        let v = units(self.wheel120.1, self.wheel.1);
        let h = units(self.wheel120.0, self.wheel.0);
        self.wheel = (0.0, 0.0);
        self.wheel120 = (0, 0);
        if v != 0 {
            win::push(Ev::Wheel(-v));
        }
        if h != 0 {
            win::push(Ev::HWheel(h));
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(state: &mut State, kb: &WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<State>) {
        use wl_keyboard::Event as E;
        match event {
            E::Keymap { format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1), fd, size } => state.set_keymap(fd, size),
            E::Enter { surface, .. } => {
                let Some(id) = state.id_of(&surface) else { return };
                if let Some(s) = state.surfaces.get_mut(&id) {
                    s.focused = true;
                    // "Exclusive" got us the keyboard; "on demand" lets a click elsewhere take it.
                    if let Some(live) = s.live.as_ref().filter(|l| l.layer.version() >= 4) {
                        live.layer.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
                        live.surface.commit();
                    }
                }
            }
            E::Leave { surface, .. } => {
                state.keys.held = None;
                let Some(id) = state.id_of(&surface) else { return };
                if let Some(s) = state.surfaces.get_mut(&id) {
                    if s.focused {
                        s.focused = false;
                        s.keyboard = false;
                        if let Some(live) = &s.live {
                            live.layer.set_keyboard_interactivity(KeyboardInteractivity::None);
                            live.surface.commit();
                        }
                        win::push(Ev::LostFocus);
                    }
                }
            }
            E::Key { key, state: pressed, .. } => {
                if matches!(pressed, WEnum::Value(wl_keyboard::KeyState::Pressed)) {
                    state.key(key);
                    let repeats = xkb::xkbcommon_option().is_some_and(|x| {
                        !state.keys.keymap.is_null() && unsafe { (x.xkb_keymap_key_repeats)(state.keys.keymap, key + 8) } != 0
                    });
                    state.keys.held = (repeats && state.keys.rate > 0).then(|| (key, Instant::now() + state.keys.delay));
                } else if state.keys.held.is_some_and(|h| h.0 == key) {
                    state.keys.held = None;
                }
            }
            E::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. } => {
                if let Some(x) = xkb::xkbcommon_option().filter(|_| !state.keys.state.is_null()) {
                    unsafe {
                        (x.xkb_state_update_mask)(state.keys.state, mods_depressed, mods_latched, mods_locked, 0, 0, group)
                    };
                }
            }
            E::RepeatInfo { rate, delay } => {
                state.keys.rate = rate.max(0) as u32;
                state.keys.delay = Duration::from_millis(delay.max(0) as u64);
            }
            _ => {}
        }
        let _ = kb;
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(state: &mut State, _: &WlDataDevice, event: wl_data_device::Event, _: &(), conn: &Connection, _: &QueueHandle<State>) {
        use wl_data_device::Event as E;
        match event {
            E::Enter { serial, surface, x, y, id } => {
                let target = state.id_of(&surface).filter(|i| state.surfaces.get(i).is_some_and(|s| s.interactive));
                let Some(offer) = id else { return };
                let files = offer.data::<Offer>().is_some_and(|d| super::lock(&d.mimes).iter().any(|m| m == URI_LIST));
                match target.filter(|_| files && state.drag.is_none()) {
                    Some(target) => {
                        offer.accept(serial, Some(URI_LIST.to_string()));
                        if offer.version() >= 3 {
                            offer.set_actions(DndAction::Copy, DndAction::Copy);
                        }
                        state.hover = Some((target, x, y));
                        state.dnd = Some(offer);
                        win::push(Ev::DragEnter);
                    }
                    None => {
                        offer.accept(serial, None);
                        offer.destroy();
                    }
                }
            }
            E::Motion { x, y, .. } => {
                if state.dnd.is_some() {
                    if let Some(h) = &mut state.hover {
                        (h.1, h.2) = (x, y);
                    }
                    win::push(Ev::DragOver);
                }
            }
            E::Leave => {
                if let Some(offer) = state.dnd.take() {
                    offer.destroy();
                    state.hover = None;
                    win::push(Ev::DragLeave);
                }
            }
            E::Drop => {
                if let Some(offer) = state.dnd.take() {
                    win::set_dropped(State::receive(conn, &offer));
                    if offer.version() >= 3 {
                        offer.finish();
                    }
                    offer.destroy();
                    win::push(Ev::Dropped);
                }
            }
            // The clipboard is watched by its own connection (see `clip`).
            E::Selection { id: Some(offer) } => offer.destroy(),
            _ => {}
        }
    }

    event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, Offer::default()),
    ]);
}

impl Dispatch<WlDataOffer, Offer> for State {
    fn event(_: &mut State, _: &WlDataOffer, event: wl_data_offer::Event, data: &Offer, _: &Connection, _: &QueueHandle<State>) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            super::lock(&data.mimes).push(mime_type);
        }
    }
}

impl Dispatch<WlDataSource, ()> for State {
    fn event(state: &mut State, source: &WlDataSource, event: wl_data_source::Event, _: &(), _: &Connection, _: &QueueHandle<State>) {
        use wl_data_source::Event as E;
        match event {
            E::Send { fd, .. } => {
                if let Some((_, list)) = &state.drag {
                    // A short text into a fresh pipe never blocks.
                    let _ = std::fs::File::from(fd).write_all(list.as_bytes());
                }
            }
            E::Cancelled | E::DndFinished => {
                source.destroy();
                state.drag = None;
                win::push(Ev::Mouse);
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore ZwlrLayerShellV1);
delegate_noop!(State: ignore ZxdgOutputManagerV1);
delegate_noop!(State: ignore WpViewporter);
delegate_noop!(State: ignore WpViewport);
delegate_noop!(State: ignore WpCursorShapeManagerV1);
delegate_noop!(State: ignore WpCursorShapeDeviceV1);
delegate_noop!(State: ignore WlDataDeviceManager);
