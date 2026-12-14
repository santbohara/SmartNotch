//! The other windows on the desktop: for the launcher's window switcher, the "behind / hide"
//! visibility settings and for staying out of the way of full-screen windows.
//!
//! There is no single way to ask. KWin reports them to a small script loaded into it, wlroots
//! compositors (Sway, Hyprland) have the foreign-toplevel protocol, X11 window managers publish
//! EWMH properties. Elsewhere (GNOME on Wayland) only XWayland programs are seen.

use crate::ffi::RECT;
use crate::util::fnv1a;
use crate::win::WM_APP_WINDOWS;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowInfo {
    pub id: isize,
    pub title: String,
    pub app: String,
    pub fullscreen: bool,
    pub maximized: bool,
    /// Not on screen: minimized or on another virtual desktop.
    pub minimized: bool,
    pub focused: bool,
    /// `linux::MonitorGeo` handle, 0 when unknown.
    pub monitor: isize,
    /// Physical pixels; empty when the compositor does not say.
    pub rect: RECT,
}

/// Most recently used first.
static WINDOWS: Mutex<Vec<WindowInfo>> = Mutex::new(Vec::new());
static WATCHING: AtomicBool = AtomicBool::new(false);
/// A change was posted and not yet handled.
static PENDING: AtomicBool = AtomicBool::new(false);

enum Provider {
    Kde(kde::Kde),
    Wlr(wlr::Wlr),
    X11,
}

static PROVIDER: Mutex<Option<Provider>> = Mutex::new(None);

pub fn windows() -> Vec<WindowInfo> {
    super::lock(&WINDOWS).clone()
}

pub fn set_watching(on: bool) {
    WATCHING.store(on, Ordering::SeqCst);
}

pub fn acknowledge() {
    PENDING.store(false, Ordering::SeqCst);
}

fn publish(list: Vec<WindowInfo>) {
    {
        let mut current = super::lock(&WINDOWS);
        if *current == list {
            return;
        }
        *current = list;
    }
    if WATCHING.load(Ordering::SeqCst) && !PENDING.swap(true, Ordering::SeqCst) {
        super::post(WM_APP_WINDOWS, 0, 0);
    }
}

/// A stable non-zero number for a textual window id.
fn id_of(text: &str) -> isize {
    (fnv1a(text.as_bytes()) as isize).max(1)
}

/// "org.kde.dolphin" -> "Dolphin".
fn app_name(class: &str) -> String {
    let short = class.rsplit('.').find(|p| !p.is_empty()).unwrap_or(class);
    let mut chars = short.chars();
    chars.next().map_or(String::new(), |c| c.to_uppercase().chain(chars).collect())
}

/// Start following windows with whatever this desktop offers.
pub fn start() {
    let provider = if !super::wayland_session() {
        x11::start().then_some(Provider::X11)
    } else if super::desktop_name().contains("kde") {
        kde::Kde::start().map(Provider::Kde)
    } else {
        wlr::Wlr::start().map(Provider::Wlr).or_else(|| x11::start().then_some(Provider::X11))
    };
    *super::lock(&PROVIDER) = provider;
}

pub fn stop() {
    if let Some(Provider::Kde(k)) = super::lock(&PROVIDER).take() {
        k.stop();
    }
}

pub fn activate(id: isize) {
    match super::lock(&PROVIDER).as_ref() {
        Some(Provider::Kde(k)) => k.activate(id),
        Some(Provider::Wlr(w)) => w.activate(id),
        Some(Provider::X11) => x11::activate(id),
        None => {}
    }
}

// ---------------------------------------------------------------------- KDE

mod kde {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use zbus::blocking::Connection;

    const OBJECT: &str = "/org/notchisland/Desktop";
    const WATCH: &str = "notch-island-watch";
    const ACTIVATE: &str = "notch-island-activate";

    /// Runs inside KWin. Records are separated by U+001E, fields by U+001F.
    const SCRIPT: &str = r#"
function report() {
    const all = workspace.windowList ? workspace.windowList() : workspace.clientList();
    const active = workspace.activeWindow !== undefined ? workspace.activeWindow : workspace.activeClient;
    const current = workspace.currentDesktop;
    const list = [];
    for (let i = 0; i < all.length; i++) {
        const w = all[i];
        if (w.deleted || w.skipTaskbar || !(w.normalWindow || w.dialog)) continue;
        const g = w.frameGeometry;
        const area = workspace.clientArea(KWin.MaximizeArea, w);
        const out = w.output ? w.output.geometry : area;
        const elsewhere = !w.onAllDesktops && w.desktops !== undefined && w.desktops.length > 0
            && w.desktops.indexOf(current) < 0;
        let flags = "";
        if (w.fullScreen) flags += "F";
        if (g.width >= area.width && g.height >= area.height) flags += "M";
        if (w.minimized || elsewhere) flags += "h";
        if (w === active) flags += "a";
        list.push([String(w.internalId), w.caption, String(w.resourceClass), flags,
            g.x, g.y, g.width, g.height, out.x, out.y, w.stackingOrder].join("\u001f"));
    }
    callDBus(SERVICE, "/org/notchisland/Desktop", "org.notchisland.Desktop", "Update", list.join("\u001e"));
}

function follow(w) {
    if (!w || !(w.normalWindow || w.dialog)) return;
    const changed = ["fullScreenChanged", "minimizedChanged", "captionChanged", "maximizedChanged",
        "desktopsChanged", "outputChanged", "interactiveMoveResizeFinished"];
    for (let i = 0; i < changed.length; i++) {
        if (w[changed[i]]) w[changed[i]].connect(report);
    }
    // While a window is being dragged this would fire on every frame.
    w.frameGeometryChanged.connect(function () {
        if (!w.move && !w.resize) report();
    });
}

(workspace.windowList ? workspace.windowList() : workspace.clientList()).forEach(follow);
(workspace.windowAdded || workspace.clientAdded).connect(function (w) { follow(w); report(); });
(workspace.windowRemoved || workspace.clientRemoved).connect(report);
(workspace.windowActivated || workspace.clientActivated).connect(report);
workspace.currentDesktopChanged.connect(report);
report();
"#;

    /// KWin's window id (a UUID) by our number.
    type Ids = Arc<Mutex<HashMap<isize, String>>>;

    struct Receiver {
        ids: Ids,
    }

    #[zbus::interface(name = "org.notchisland.Desktop")]
    impl Receiver {
        fn update(&self, report: &str) {
            let geometry = crate::linux::geometry();
            let mut ids = HashMap::new();
            let mut list: Vec<(i64, WindowInfo)> = Vec::new();
            for record in report.split('\u{1e}') {
                let f: Vec<&str> = record.split('\u{1f}').collect();
                if f.len() != 11 {
                    continue;
                }
                let n = |i: usize| f[i].parse::<f64>().unwrap_or(0.0);
                let (x, y, w, h) = (n(4), n(5), n(6), n(7));
                let at = |px: f64, py: f64| {
                    geometry.iter().find(|m| {
                        let (l, t, mw, mh) = m.logical;
                        px >= l as f64 && py >= t as f64 && px < (l + mw) as f64 && py < (t + mh) as f64
                    })
                };
                let monitor = geometry
                    .iter()
                    .find(|m| (m.logical.0 as f64 - n(8)).abs() < 1.0 && (m.logical.1 as f64 - n(9)).abs() < 1.0)
                    .or_else(|| at(x + w / 2.0, y + h / 2.0));
                let rect = monitor.map_or(RECT::default(), |m| {
                    let px = |v: f64, from: i32, to: i32| to + ((v - from as f64) * m.scale as f64).round() as i32;
                    RECT {
                        left: px(x, m.logical.0, m.phys.0),
                        top: px(y, m.logical.1, m.phys.1),
                        right: px(x + w, m.logical.0, m.phys.0),
                        bottom: px(y + h, m.logical.1, m.phys.1),
                    }
                });
                let id = id_of(f[0]);
                ids.insert(id, f[0].to_string());
                let has = |c: char| f[3].contains(c);
                list.push((
                    n(10) as i64,
                    WindowInfo {
                        id,
                        title: f[1].to_string(),
                        app: app_name(f[2]),
                        fullscreen: has('F'),
                        maximized: has('M'),
                        minimized: has('h'),
                        focused: has('a'),
                        monitor: monitor.map_or(0, |m| m.handle),
                        rect,
                    },
                ));
            }
            list.sort_by_key(|(order, w)| (std::cmp::Reverse(w.focused), std::cmp::Reverse(*order)));
            *crate::linux::lock(&self.ids) = ids;
            publish(list.into_iter().map(|(_, w)| w).collect());
        }
    }

    pub struct Kde {
        conn: Connection,
        ids: Ids,
    }

    fn scripting<B>(conn: &Connection, method: &str, body: &B) -> zbus::Result<zbus::Message>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        conn.call_method(Some("org.kde.KWin"), "/Scripting", Some("org.kde.kwin.Scripting"), method, body)
    }

    /// Load `source` into KWin under `name` and run it.
    fn run_script(conn: &Connection, name: &str, source: &str) -> Option<()> {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
        let path = std::path::Path::new(&dir).join(format!("{name}.js"));
        std::fs::write(&path, source).ok()?;
        let _ = scripting(conn, "unloadScript", &name);
        scripting(conn, "loadScript", &(path.to_str()?, name)).ok()?;
        scripting(conn, "start", &()).ok()?;
        Some(())
    }

    impl Kde {
        pub fn start() -> Option<Kde> {
            let conn = Connection::session().ok()?;
            let ids = Ids::default();
            conn.object_server().at(OBJECT, Receiver { ids: ids.clone() }).ok()?;
            let name = conn.unique_name()?.to_string();
            let source = format!("const SERVICE = \"{name}\";\n{SCRIPT}");
            run_script(&conn, WATCH, &source)?;
            Some(Kde { conn, ids })
        }

        pub fn activate(&self, id: isize) {
            let Some(uuid) = crate::linux::lock(&self.ids).get(&id).cloned() else { return };
            let uuid: String = uuid.chars().filter(|c| c.is_ascii_hexdigit() || "{}-".contains(*c)).collect();
            let source = format!(
                r#"(workspace.windowList ? workspace.windowList() : workspace.clientList()).forEach(function (w) {{
    if (String(w.internalId) !== "{uuid}") return;
    if (!w.onAllDesktops && w.desktops && w.desktops.length) workspace.currentDesktop = w.desktops[0];
    w.minimized = false;
    if (workspace.activeWindow !== undefined) workspace.activeWindow = w; else workspace.activeClient = w;
}});"#
            );
            run_script(&self.conn, ACTIVATE, &source);
        }

        pub fn stop(&self) {
            let _ = scripting(&self.conn, "unloadScript", &WATCH);
            let _ = scripting(&self.conn, "unloadScript", &ACTIVATE);
        }
    }
}

// ----------------------------------------------------------------- wlroots

mod wlr {
    use super::*;
    use std::collections::HashMap;
    use wayland_client::globals::{registry_queue_init, GlobalListContents};
    use wayland_client::protocol::{wl_output, wl_registry, wl_seat};
    use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle};
    use wayland_protocols_wlr::foreign_toplevel::v1::client::{
        zwlr_foreign_toplevel_handle_v1::{self as handle, ZwlrForeignToplevelHandleV1 as Handle},
        zwlr_foreign_toplevel_manager_v1::{self as manager, ZwlrForeignToplevelManagerV1 as Manager},
    };

    #[derive(Default)]
    struct Top {
        title: String,
        app: String,
        maximized: bool,
        minimized: bool,
        fullscreen: bool,
        active: bool,
        /// Global names of the outputs it is on.
        outputs: Vec<u32>,
    }

    #[derive(Default)]
    struct State {
        /// Most recently activated first.
        tops: Vec<(Handle, Top)>,
        /// Handles that can be activated, shared with the UI thread.
        handles: std::sync::Arc<Mutex<HashMap<isize, Handle>>>,
    }

    impl State {
        fn top(&mut self, h: &Handle) -> Option<&mut Top> {
            self.tops.iter_mut().find(|t| &t.0 == h).map(|t| &mut t.1)
        }

        fn report(&self) {
            let geometry = crate::linux::geometry();
            let mut handles = HashMap::new();
            let list = self
                .tops
                .iter()
                .map(|(h, t)| {
                    let id = id_of(&h.id().to_string());
                    handles.insert(id, h.clone());
                    // The same handle number as `wayland.rs` gives the output.
                    let monitor = t.outputs.first().map_or(0, |g| *g as isize + 1);
                    let rect = geometry.iter().find(|m| m.handle == monitor && (t.maximized || t.fullscreen)).map_or(
                        RECT::default(),
                        |m| RECT {
                            left: m.phys.0,
                            top: m.phys.1,
                            right: m.phys.0 + (m.logical.2 as f32 * m.scale) as i32,
                            bottom: m.phys.1 + (m.logical.3 as f32 * m.scale) as i32,
                        },
                    );
                    WindowInfo {
                        id,
                        title: t.title.clone(),
                        app: app_name(&t.app),
                        fullscreen: t.fullscreen,
                        maximized: t.maximized,
                        minimized: t.minimized,
                        focused: t.active,
                        monitor,
                        rect,
                    }
                })
                .collect();
            *crate::linux::lock(&self.handles) = handles;
            publish(list);
        }
    }

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
        fn event(
            _: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global { name, interface, version } = event {
                if interface == "wl_output" {
                    registry.bind::<wl_output::WlOutput, _, _>(name, version.min(2), qh, name);
                }
            }
        }
    }

    impl Dispatch<wl_output::WlOutput, u32> for State {
        fn event(_: &mut Self, _: &wl_output::WlOutput, _: wl_output::Event, _: &u32, _: &Connection, _: &QueueHandle<Self>) {}
    }

    impl Dispatch<wl_seat::WlSeat, ()> for State {
        fn event(_: &mut Self, _: &wl_seat::WlSeat, _: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }

    impl Dispatch<Manager, ()> for State {
        fn event(state: &mut Self, _: &Manager, event: manager::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            if let manager::Event::Toplevel { toplevel } = event {
                state.tops.push((toplevel, Top::default()));
            }
        }

        event_created_child!(State, Manager, [
            manager::EVT_TOPLEVEL_OPCODE => (Handle, ()),
        ]);
    }

    impl Dispatch<Handle, ()> for State {
        fn event(state: &mut Self, h: &Handle, event: handle::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            match event {
                handle::Event::Title { title } => {
                    if let Some(t) = state.top(h) {
                        t.title = title;
                    }
                }
                handle::Event::AppId { app_id } => {
                    if let Some(t) = state.top(h) {
                        t.app = app_id;
                    }
                }
                handle::Event::OutputEnter { output } => {
                    let name = output.data::<u32>().copied();
                    if let (Some(t), Some(name)) = (state.top(h), name) {
                        t.outputs.push(name);
                    }
                }
                handle::Event::OutputLeave { output } => {
                    let name = output.data::<u32>().copied();
                    if let Some(t) = state.top(h) {
                        t.outputs.retain(|o| Some(*o) != name);
                    }
                }
                handle::Event::State { state: raw } => {
                    let flags: Vec<u32> = raw.chunks_exact(4).map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]])).collect();
                    if let Some(t) = state.top(h) {
                        t.maximized = flags.contains(&0);
                        t.minimized = flags.contains(&1);
                        t.active = flags.contains(&2);
                        t.fullscreen = flags.contains(&3);
                    }
                }
                handle::Event::Done => {
                    if let Some(i) = state.tops.iter().position(|t| &t.0 == h && t.1.active) {
                        let top = state.tops.remove(i);
                        state.tops.insert(0, top);
                    }
                    state.report();
                }
                handle::Event::Closed => {
                    state.tops.retain(|t| &t.0 != h);
                    h.destroy();
                    state.report();
                }
                _ => {}
            }
        }
    }

    pub struct Wlr {
        conn: Connection,
        seat: wl_seat::WlSeat,
        handles: std::sync::Arc<Mutex<HashMap<isize, Handle>>>,
    }

    impl Wlr {
        pub fn start() -> Option<Wlr> {
            let conn = Connection::connect_to_env().ok()?;
            let (globals, mut queue) = registry_queue_init::<State>(&conn).ok()?;
            let qh = queue.handle();
            let _manager: Manager = globals.bind(&qh, 1..=3, ()).ok()?;
            let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ()).ok()?;
            for g in globals.contents().clone_list() {
                if g.interface == "wl_output" {
                    globals.registry().bind::<wl_output::WlOutput, _, _>(g.name, g.version.min(2), &qh, g.name);
                }
            }
            let mut state = State::default();
            let handles = state.handles.clone();
            std::thread::Builder::new()
                .name("toplevels".into())
                .stack_size(256 * 1024)
                .spawn(move || while queue.blocking_dispatch(&mut state).is_ok() {})
                .ok()?;
            Some(Wlr { conn, seat, handles })
        }

        pub fn activate(&self, id: isize) {
            if let Some(h) = crate::linux::lock(&self.handles).get(&id) {
                h.unset_minimized();
                h.activate(&self.seat);
                let _ = self.conn.flush();
            }
        }
    }
}

// --------------------------------------------------------------------- X11

mod x11 {
    use super::*;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, EventMask, Window,
    };
    use x11rb::rust_connection::RustConnection;

    x11rb::atom_manager! {
        Atoms: AtomsCookie {
            _NET_CLIENT_LIST_STACKING,
            _NET_ACTIVE_WINDOW,
            _NET_CURRENT_DESKTOP,
            _NET_WM_DESKTOP,
            _NET_WM_NAME,
            _NET_WM_STATE,
            _NET_WM_STATE_MAXIMIZED_VERT,
            _NET_WM_STATE_MAXIMIZED_HORZ,
            _NET_WM_STATE_FULLSCREEN,
            _NET_WM_STATE_HIDDEN,
            _NET_WM_STATE_SKIP_TASKBAR,
            UTF8_STRING,
        }
    }

    struct Display {
        conn: RustConnection,
        root: Window,
        atoms: Atoms,
    }

    fn open() -> Option<Display> {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn).ok()?.reply().ok()?;
        Some(Display { conn, root, atoms })
    }

    impl Display {
        fn bytes(&self, window: Window, property: u32, kind: u32) -> Vec<u8> {
            self.conn
                .get_property(false, window, property, kind, 0, 4096)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.value)
                .unwrap_or_default()
        }

        fn numbers(&self, window: Window, property: u32, kind: AtomEnum) -> Vec<u32> {
            self.bytes(window, property, kind.into()).chunks_exact(4).map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]])).collect()
        }

        fn follow(&self, window: Window) {
            let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY);
            let _ = self.conn.change_window_attributes(window, &aux);
        }

        fn read(&self, window: Window, active: u32, desktop: Option<u32>) -> Option<WindowInfo> {
            let a = &self.atoms;
            let state = self.numbers(window, a._NET_WM_STATE, AtomEnum::ATOM);
            if state.contains(&a._NET_WM_STATE_SKIP_TASKBAR) {
                return None;
            }
            let mut title = self.bytes(window, a._NET_WM_NAME, a.UTF8_STRING);
            if title.is_empty() {
                title = self.bytes(window, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into());
            }
            // "instance\0class\0"
            let class = self.bytes(window, AtomEnum::WM_CLASS.into(), AtomEnum::STRING.into());
            let class = class.split(|b| *b == 0).filter(|p| !p.is_empty()).last().unwrap_or_default();
            let size = self.conn.get_geometry(window).ok()?.reply().ok()?;
            let origin = self.conn.translate_coordinates(window, self.root, 0, 0).ok()?.reply().ok()?;
            let rect = RECT {
                left: origin.dst_x as i32,
                top: origin.dst_y as i32,
                right: origin.dst_x as i32 + size.width as i32,
                bottom: origin.dst_y as i32 + size.height as i32,
            };
            let (cx, cy) = ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
            let monitor = crate::linux::geometry().iter().find_map(|m| {
                let (l, t, w, h) = m.logical;
                (cx >= l && cy >= t && cx < l + w && cy < t + h).then_some(m.handle)
            });
            let own_desktop = self.numbers(window, a._NET_WM_DESKTOP, AtomEnum::CARDINAL).first().copied();
            let elsewhere = matches!((own_desktop, desktop), (Some(o), Some(c)) if o != c && o != u32::MAX);
            Some(WindowInfo {
                id: window as isize,
                title: String::from_utf8_lossy(&title).into_owned(),
                app: app_name(&String::from_utf8_lossy(class)),
                fullscreen: state.contains(&a._NET_WM_STATE_FULLSCREEN),
                maximized: state.contains(&a._NET_WM_STATE_MAXIMIZED_VERT) && state.contains(&a._NET_WM_STATE_MAXIMIZED_HORZ),
                minimized: state.contains(&a._NET_WM_STATE_HIDDEN) || elsewhere,
                focused: window == active,
                monitor: monitor.unwrap_or(0),
                rect,
            })
        }

        fn list(&self) -> Vec<WindowInfo> {
            let a = &self.atoms;
            let active = self.numbers(self.root, a._NET_ACTIVE_WINDOW, AtomEnum::WINDOW).first().copied().unwrap_or(0);
            let desktop = self.numbers(self.root, a._NET_CURRENT_DESKTOP, AtomEnum::CARDINAL).first().copied();
            let clients = self.numbers(self.root, a._NET_CLIENT_LIST_STACKING, AtomEnum::WINDOW);
            // Stacking order is bottom to top.
            let mut list: Vec<WindowInfo> = clients
                .iter()
                .rev()
                .filter_map(|w| {
                    self.follow(*w);
                    self.read(*w, active, desktop)
                })
                .collect();
            list.sort_by_key(|w| !w.focused);
            list
        }
    }

    /// False when there is no X server or its window manager does not list windows.
    pub fn start() -> bool {
        let Some(d) = open() else { return false };
        let listed = d.conn.get_property(false, d.root, d.atoms._NET_CLIENT_LIST_STACKING, AtomEnum::WINDOW, 0, 1);
        if !listed.ok().and_then(|c| c.reply().ok()).is_some_and(|r| r.type_ != 0) {
            return false;
        }
        std::thread::Builder::new()
            .name("x11-windows".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                d.follow(d.root);
                loop {
                    publish(d.list());
                    if d.conn.flush().is_err() || d.conn.wait_for_event().is_err() {
                        break;
                    }
                    // A burst of changes needs one rebuild.
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    while let Ok(Some(_)) = d.conn.poll_for_event() {}
                }
            })
            .is_ok()
    }

    pub fn activate(id: isize) {
        let Some(d) = open() else { return };
        // Source 2 = a pager: window managers honour it.
        let event = ClientMessageEvent::new(32, id as Window, d.atoms._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = d.conn.send_event(false, d.root, mask, event);
        let _ = d.conn.flush();
    }
}
