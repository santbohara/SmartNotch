//! The clipboard. On Wayland a data-control protocol (KDE, wlroots) lets a background program see
//! and set it; elsewhere (X11, and GNOME through XWayland) XFixes reports the changes. Either way
//! the worker notices changes by itself and keeps serving what it has copied.

use super::{make_image, ClipCmd, ClipFlags, ClipItem, MAX_RAW_BYTES};
use crate::ffi::{PostMessageW, HANDLE};
use crate::util::fnv1a;
use crate::win::WM_APP_CLIP;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

/// At most this many paths are kept from one file copy.
const MAX_FILES: usize = 64;
/// Text bigger than this is not kept.
const MAX_TEXT: usize = 8 * 1024 * 1024;

/// Moves whenever the clipboard changes, by us or by anyone (`GetClipboardSequenceNumber`).
static SEQUENCE: AtomicU32 = AtomicU32::new(1);

pub fn sequence() -> u32 {
    SEQUENCE.load(Ordering::SeqCst)
}

fn changed() {
    SEQUENCE.fetch_add(1, Ordering::SeqCst);
}

struct Out {
    hwnd: HANDLE,
    flags: Arc<ClipFlags>,
    items: Sender<ClipItem>,
}

impl Out {
    fn send(&self, item: ClipItem) {
        if self.items.send(item).is_ok() {
            unsafe { PostMessageW(self.hwnd, WM_APP_CLIP, 0, 0) };
        }
    }
}

pub fn spawn(hwnd: HANDLE, flags: Arc<ClipFlags>) -> (Sender<ClipCmd>, Receiver<ClipItem>) {
    let (cmd_tx, cmd_rx) = channel::<ClipCmd>();
    let (item_tx, item_rx) = channel::<ClipItem>();
    let out = Out { hwnd, flags, items: item_tx };
    let _ = std::thread::Builder::new().name("clipboard".into()).stack_size(1024 * 1024).spawn(move || {
        let mut pending = Some((cmd_rx, out));
        if crate::linux::wayland_session() {
            pending = pending.and_then(|(rx, out)| wayland::run(rx, out));
        }
        if let Some((rx, out)) = pending {
            x11::run(rx, out);
        }
    });
    (cmd_tx, item_rx)
}

/// The uncompressed picture as a PNG file, the form other programs ask for.
fn png(img: &crate::history::ImageData) -> Option<Vec<u8>> {
    let raw = miniz_oxide::inflate::decompress_to_vec(&img.packed).ok().filter(|r| r.len() == img.raw_len)?;
    let buffer = image::RgbaImage::from_raw(img.w, img.h, raw)?;
    let mut out = std::io::Cursor::new(Vec::new());
    buffer.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

fn decode(bytes: &[u8]) -> Option<ClipItem> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_RAW_BYTES as u64 * 2);
    reader.limits(limits);
    let picture = reader.decode().ok()?.into_rgba8();
    let (w, h) = (picture.width() as usize, picture.height() as usize);
    make_image(w, h, picture.as_raw()).map(ClipItem::Image)
}

// ----------------------------------------------------------------- Wayland

mod wayland {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use wayland_client::globals::{registry_queue_init, GlobalListContents};
    use wayland_client::protocol::{wl_registry, wl_seat};
    use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle};

    /// Marks our own selections, so that they are not read back as something new.
    const OWN: &str = "application/x-notch-island";
    const SECRET: &str = "x-kde-passwordManagerHint";
    const URI_LIST: &str = "text/uri-list";
    const TEXT: [&str; 5] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "TEXT", "STRING"];
    const PICTURES: [&str; 5] = ["image/png", "image/bmp", "image/jpeg", "image/webp", "image/gif"];

    type Offered = Mutex<Vec<String>>;

    fn pipe() -> Option<(OwnedFd, OwnedFd)> {
        let mut fds = [0 as RawFd; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return None;
        }
        unsafe { Some((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
    }

    fn readable(fds: &mut [libc::pollfd], timeout: i32) -> bool {
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) > 0 }
    }

    /// Everything the other program writes, unless it is too much or takes too long.
    fn read_all(from: OwnedFd, limit: usize) -> Option<Vec<u8>> {
        let until = Instant::now() + Duration::from_secs(3);
        let mut fd = [libc::pollfd { fd: from.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        let mut file = std::fs::File::from(from);
        let (mut out, mut chunk) = (Vec::new(), vec![0u8; 64 * 1024]);
        loop {
            let left = until.saturating_duration_since(Instant::now()).as_millis() as i32;
            if left == 0 || !readable(&mut fd, left) {
                return None;
            }
            match file.read(&mut chunk).ok()? {
                0 => return Some(out),
                n => out.extend_from_slice(&chunk[..n]),
            }
            if out.len() > limit {
                return None;
            }
        }
    }

    /// The two data-control protocols are the same interface under two names.
    macro_rules! data_control {
        ($name:ident, $($path:ident)::+, $manager_mod:ident, $manager:ident, $device_mod:ident, $device:ident,
         $source_mod:ident, $source:ident, $offer_mod:ident, $offer:ident) => {
            mod $name {
                use super::*;
                use $($path)::+::{
                    $device_mod::{self, $device as Device},
                    $manager_mod::$manager as Manager,
                    $offer_mod::{self, $offer as Offer},
                    $source_mod::{self, $source as Source},
                };

                #[derive(Default)]
                struct State {
                    /// The latest selection, not yet read.
                    selection: Option<Offer>,
                    finished: bool,
                }

                impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
                    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
                }
                impl Dispatch<wl_seat::WlSeat, ()> for State {
                    fn event(_: &mut Self, _: &wl_seat::WlSeat, _: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
                }
                impl Dispatch<Manager, ()> for State {
                    fn event(_: &mut Self, _: &Manager, _: <Manager as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
                }
                impl Dispatch<Device, ()> for State {
                    fn event(state: &mut Self, _: &Device, event: $device_mod::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                        match event {
                            $device_mod::Event::Selection { id } => {
                                if let Some(old) = std::mem::replace(&mut state.selection, id) {
                                    old.destroy();
                                }
                            }
                            // Select-to-copy is not the clipboard.
                            $device_mod::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
                            $device_mod::Event::Finished => state.finished = true,
                            _ => {}
                        }
                    }

                    event_created_child!(State, Device, [
                        $device_mod::EVT_DATA_OFFER_OPCODE => (Offer, Offered::default()),
                    ]);
                }
                impl Dispatch<Offer, Offered> for State {
                    fn event(_: &mut Self, _: &Offer, event: $offer_mod::Event, types: &Offered, _: &Connection, _: &QueueHandle<Self>) {
                        if let $offer_mod::Event::Offer { mime_type } = event {
                            crate::linux::lock(types).push(mime_type);
                        }
                    }
                }
                /// The user data is what the source hands out.
                impl Dispatch<Source, Arc<Vec<u8>>> for State {
                    fn event(_: &mut Self, source: &Source, event: $source_mod::Event, data: &Arc<Vec<u8>>, _: &Connection, _: &QueueHandle<Self>) {
                        match event {
                            $source_mod::Event::Send { mime_type, fd } => {
                                let data = if mime_type == OWN { Arc::default() } else { data.clone() };
                                // A slow reader must not stall the worker.
                                let _ = std::thread::Builder::new().stack_size(64 * 1024).spawn(move || {
                                    let _ = std::fs::File::from(fd).write_all(&data);
                                });
                            }
                            $source_mod::Event::Cancelled => source.destroy(),
                            _ => {}
                        }
                    }
                }

                fn receive(conn: &Connection, offer: &Offer, mime: &str, limit: usize) -> Option<Vec<u8>> {
                    let (read, write) = pipe()?;
                    offer.receive(mime.to_string(), write.as_fd());
                    conn.flush().ok()?;
                    drop(write);
                    read_all(read, limit)
                }

                fn item(conn: &Connection, offer: &Offer, flags: &ClipFlags) -> Option<ClipItem> {
                    let types = offer.data::<Offered>().map(|t| crate::linux::lock(t).clone()).unwrap_or_default();
                    let has = |m: &str| types.iter().any(|t| t == m);
                    if has(OWN) {
                        return None;
                    }
                    if flags.privacy.load(Ordering::Relaxed)
                        && has(SECRET)
                        && receive(conn, offer, SECRET, 64).is_none_or(|v| v.starts_with(b"secret"))
                    {
                        return None;
                    }
                    if has(URI_LIST) {
                        let list = receive(conn, offer, URI_LIST, MAX_TEXT)?;
                        let mut paths = crate::linux::backend::uri_list_paths(&String::from_utf8_lossy(&list));
                        paths.truncate(MAX_FILES);
                        if !paths.is_empty() {
                            return Some(ClipItem::Files(paths));
                        }
                    }
                    if let Some(mime) = TEXT.iter().find(|m| has(m)) {
                        let bytes = receive(conn, offer, mime, MAX_TEXT)?;
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        if !text.trim().is_empty() {
                            return Some(ClipItem::Text(text));
                        }
                    }
                    if flags.images.load(Ordering::Relaxed) {
                        if let Some(mime) = PICTURES.iter().find(|m| has(m)) {
                            return decode(&receive(conn, offer, mime, MAX_RAW_BYTES)?);
                        }
                    }
                    None
                }

                pub struct Clipboard {
                    conn: Connection,
                    queue: EventQueue<State>,
                    state: State,
                    manager: Manager,
                    device: Device,
                }

                impl Clipboard {
                    pub fn connect() -> Option<Clipboard> {
                        let conn = Connection::connect_to_env().ok()?;
                        let (globals, queue) = registry_queue_init::<State>(&conn).ok()?;
                        let qh = queue.handle();
                        let manager: Manager = globals.bind(&qh, 1..=1, ()).ok()?;
                        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ()).ok()?;
                        let device = manager.get_data_device(&seat, &qh, ());
                        Some(Clipboard { conn, queue, state: State::default(), manager, device })
                    }

                    fn own(&self, data: Vec<u8>, types: &[&str]) {
                        let source = self.manager.create_data_source(&self.queue.handle(), Arc::new(data));
                        for mime in types.iter().chain([&OWN]) {
                            source.offer(mime.to_string());
                        }
                        self.device.set_selection(Some(&source));
                        changed();
                    }

                    fn command(&self, cmd: ClipCmd) {
                        match cmd {
                            ClipCmd::Write(text) => self.own(text.into_bytes(), &TEXT),
                            ClipCmd::WriteImage(img) => {
                                if let Some(data) = png(&img) {
                                    self.own(data, &PICTURES[..1]);
                                }
                            }
                            ClipCmd::Clear => {
                                self.device.set_selection(None);
                                changed();
                            }
                            // Changes are reported as they happen.
                            ClipCmd::Read => {}
                        }
                    }

                    /// Serve until the app drops the command sender. `wake` becomes readable when a
                    /// command is waiting.
                    pub fn serve(mut self, commands: &Receiver<ClipCmd>, wake: OwnedFd, out: &Out) {
                        loop {
                            if self.queue.dispatch_pending(&mut self.state).is_err() || self.state.finished {
                                return;
                            }
                            if let Some(offer) = self.state.selection.take() {
                                let own = offer.data::<Offered>().is_some_and(|t| crate::linux::lock(t).iter().any(|m| m == OWN));
                                if !own {
                                    changed();
                                }
                                if let Some(item) = item(&self.conn, &offer, &out.flags) {
                                    out.send(item);
                                }
                                offer.destroy();
                                continue;
                            }
                            if self.conn.flush().is_err() {
                                return;
                            }
                            let Some(guard) = self.queue.prepare_read() else { continue };
                            let mut fds = [
                                libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 },
                                libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                            ];
                            readable(&mut fds, -1);
                            if fds[0].revents != 0 {
                                if guard.read().is_err() {
                                    return;
                                }
                            } else {
                                drop(guard);
                            }
                            if fds[1].revents != 0 {
                                let mut byte = [0u8; 64];
                                let n = unsafe { libc::read(wake.as_raw_fd(), byte.as_mut_ptr() as *mut libc::c_void, byte.len()) };
                                while let Ok(cmd) = commands.try_recv() {
                                    self.command(cmd);
                                }
                                if n <= 0 {
                                    return; // the app is gone
                                }
                            }
                        }
                    }
                }
            }
        };
    }

    data_control!(ext, wayland_protocols::ext::data_control::v1::client, ext_data_control_manager_v1,
        ExtDataControlManagerV1, ext_data_control_device_v1, ExtDataControlDeviceV1, ext_data_control_source_v1,
        ExtDataControlSourceV1, ext_data_control_offer_v1, ExtDataControlOfferV1);
    data_control!(wlr, wayland_protocols_wlr::data_control::v1::client, zwlr_data_control_manager_v1,
        ZwlrDataControlManagerV1, zwlr_data_control_device_v1, ZwlrDataControlDeviceV1, zwlr_data_control_source_v1,
        ZwlrDataControlSourceV1, zwlr_data_control_offer_v1, ZwlrDataControlOfferV1);

    /// The commands arrive on a channel but the worker sleeps in `poll`: pass them through with a
    /// pipe to wake it.
    fn forward(commands: Receiver<ClipCmd>) -> Option<(Receiver<ClipCmd>, OwnedFd)> {
        let (read, write) = pipe()?;
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("clip-commands".into())
            .stack_size(64 * 1024)
            .spawn(move || {
                let mut write = std::fs::File::from(write);
                while let Ok(cmd) = commands.recv() {
                    if tx.send(cmd).is_err() || write.write_all(&[1]).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some((rx, read))
    }

    /// `Some` hands the work back: this compositor has no data-control protocol.
    pub(super) fn run(commands: Receiver<ClipCmd>, out: Out) -> Option<(Receiver<ClipCmd>, Out)> {
        if let Some(clipboard) = ext::Clipboard::connect() {
            let (commands, wake) = forward(commands)?;
            clipboard.serve(&commands, wake, &out);
            return None;
        }
        if let Some(clipboard) = wlr::Clipboard::connect() {
            let (commands, wake) = forward(commands)?;
            clipboard.serve(&commands, wake, &out);
            return None;
        }
        Some((commands, out))
    }
}

// --------------------------------------------------------------------- X11

mod x11 {
    use super::*;
    use std::borrow::Cow;
    use std::os::fd::AsRawFd;
    use std::sync::mpsc::TryRecvError;
    use std::time::Duration;
    use x11rb::connection::Connection;
    use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, Window, WindowClass};
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;

    x11rb::atom_manager! {
        Atoms: AtomsCookie {
            CLIPBOARD,
            TARGETS,
            NOTCH_TARGETS,
            SECRET: b"x-kde-passwordManagerHint",
        }
    }

    struct Watch {
        conn: RustConnection,
        window: Window,
        atoms: Atoms,
    }

    fn watch() -> Option<Watch> {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn).ok()?.reply().ok()?;
        conn.xfixes_query_version(5, 0).ok()?.reply().ok()?;
        let window = conn.generate_id().ok()?;
        conn.create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new()).ok()?;
        conn.xfixes_select_selection_input(window, atoms.CLIPBOARD, SelectionEventMask::SET_SELECTION_OWNER).ok()?;
        conn.flush().ok()?;
        Some(Watch { conn, window, atoms })
    }

    impl Watch {
        /// Did a password manager mark the clipboard's content?
        fn secret(&self) -> bool {
            let a = &self.atoms;
            let asked = self.conn.convert_selection(self.window, a.CLIPBOARD, a.TARGETS, a.NOTCH_TARGETS, x11rb::CURRENT_TIME);
            if asked.is_err() || self.conn.flush().is_err() {
                return false;
            }
            for _ in 0..50 {
                match self.conn.poll_for_event() {
                    Ok(Some(Event::SelectionNotify(e))) => {
                        if e.property == x11rb::NONE {
                            return false;
                        }
                        let reply = self
                            .conn
                            .get_property(true, self.window, a.NOTCH_TARGETS, AtomEnum::ATOM, 0, 256)
                            .ok()
                            .and_then(|c| c.reply().ok());
                        return reply.and_then(|r| r.value32().map(|mut v| v.any(|t| t == a.SECRET))).unwrap_or(false);
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => return false,
                }
            }
            false
        }
    }

    fn fingerprint(item: &ClipItem) -> u64 {
        match item {
            ClipItem::Text(t) => fnv1a(t.as_bytes()),
            ClipItem::Files(f) => fnv1a(f.join("\n").as_bytes()),
            ClipItem::Image(i) => i.hash,
        }
    }

    fn read(cb: &mut arboard::Clipboard, images: bool) -> Option<ClipItem> {
        if let Ok(files) = cb.get().file_list() {
            let files: Vec<String> = files.iter().take(MAX_FILES).map(|p| p.to_string_lossy().into_owned()).collect();
            if !files.is_empty() {
                return Some(ClipItem::Files(files));
            }
        }
        if let Ok(text) = cb.get_text() {
            if !text.trim().is_empty() && text.len() <= MAX_TEXT {
                return Some(ClipItem::Text(text));
            }
        }
        if images {
            if let Ok(img) = cb.get_image() {
                return make_image(img.width, img.height, &img.bytes).map(ClipItem::Image);
            }
        }
        None
    }

    pub(super) fn run(commands: Receiver<ClipCmd>, out: Out) {
        let Some(watch) = watch() else { return };
        let Ok(mut cb) = arboard::Clipboard::new() else { return };
        // What we last put there ourselves.
        let mut own = 0u64;
        let mut read_now = false;
        loop {
            loop {
                match commands.try_recv() {
                    Ok(ClipCmd::Read) => read_now = true,
                    Ok(ClipCmd::Write(text)) => {
                        own = fnv1a(text.as_bytes());
                        if cb.set_text(text).is_ok() {
                            changed();
                        }
                    }
                    Ok(ClipCmd::WriteImage(img)) => {
                        own = img.hash;
                        if let Ok(raw) = miniz_oxide::inflate::decompress_to_vec(&img.packed) {
                            let data = arboard::ImageData { width: img.w as usize, height: img.h as usize, bytes: Cow::Owned(raw) };
                            if cb.set_image(data).is_ok() {
                                changed();
                            }
                        }
                    }
                    Ok(ClipCmd::Clear) => {
                        if cb.clear().is_ok() {
                            changed();
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            // Wake for clipboard changes at once, for commands within a tenth of a second.
            let mut fd = [libc::pollfd { fd: watch.conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            unsafe { libc::poll(fd.as_mut_ptr(), 1, 100) };
            loop {
                match watch.conn.poll_for_event() {
                    Ok(Some(Event::XfixesSelectionNotify(_))) => read_now = true,
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => return,
                }
            }
            if std::mem::take(&mut read_now) {
                if out.flags.privacy.load(Ordering::Relaxed) && watch.secret() {
                    changed();
                    continue;
                }
                if let Some(item) = read(&mut cb, out.flags.images.load(Ordering::Relaxed)) {
                    if fingerprint(&item) != own {
                        changed();
                        out.send(item);
                    }
                }
            }
        }
    }
}
