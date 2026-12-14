//! Nearby devices over the LocalSend protocol (v2.2): UDP multicast discovery, sending with
//! `prepare-upload` / `upload`, and receiving on the same port.
//!
//! LocalSend encrypts with mutual TLS and self-signed certificates. This app makes its own
//! certificate once and keeps it in `%APPDATA%\NotchIsland\localsend.crt` / `.key`; its SHA-256 is
//! the fingerprint announced to other devices, and the receiver checks it against the certificate
//! presented in the handshake. When sending, the receiver's certificate is pinned to the
//! fingerprint from its announcement, so a device whose certificate changed is refused during the
//! handshake, before a single request byte (let alone a file) is sent. When receiving, the same
//! certificate identifies this app to the sender. Nothing leaves the local network and no account
//! is involved.

use crate::ffi::{PostMessageW, HANDLE};
use crate::json;
use crate::win::WM_APP_NEARBY;
use rcgen::{generate_simple_self_signed, CertifiedKey};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, ServerConfig, ServerConnection, SignatureScheme,
    StreamOwned,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const PORT: u16 = 53317;
/// LocalSend's default multicast group (`224.0.0.0/24` keeps Android happy).
const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 167);
/// A device that has not announced itself for this long is forgotten.
const STALE: Duration = Duration::from_secs(75);
const ANNOUNCE_EVERY: Duration = Duration::from_secs(5);
const MAX_REPLY: usize = 64 * 1024;
/// File name of this app's LocalSend identity, beside `config.ini`.
const CERT_FILE: &str = "localsend.crt";
const KEY_FILE: &str = "localsend.key";

// ------------------------------------------------------------------------------- model

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub alias: String,
    pub model: String,
    pub kind: String,
    pub fingerprint: String,
    pub ip: Ipv4Addr,
    pub port: u16,
    /// LocalSend is serving HTTPS on that port, so the transfer has to use mutual TLS.
    pub secure: bool,
    pub seen: u64,
}

impl Device {
    /// "iPhone · encrypted" or "Windows · Wi-Fi" for the second line of a device row.
    pub fn meta(&self) -> String {
        let kind = if self.model.is_empty() { self.kind.as_str() } else { self.model.as_str() };
        let net = if self.secure { "encrypted" } else { "Wi-Fi" };
        if kind.is_empty() {
            net.to_string()
        } else {
            format!("{kind} \u{b7} {net}")
        }
    }
}

/// A transfer arriving at this app (shown while it writes the file).
#[derive(Clone, Debug)]
pub struct Incoming {
    pub from: String,
    pub name: String,
    pub done: u64,
    pub total: u64,
}

impl Incoming {
    pub fn percent(&self) -> u8 {
        if self.total == 0 {
            0
        } else {
            (self.done.saturating_mul(100) / self.total).min(100) as u8
        }
    }
}

#[derive(Default)]
pub struct Shared {
    pub devices: Vec<Device>,
    /// Folders that finished arriving; the app takes them and puts them on the shelf.
    pub received: Vec<String>,
    /// The transfer being written right now, if any.
    pub incoming: Option<Incoming>,
    /// PIN a peer has to type to send here (empty = open).
    pub pin: String,
    /// Folder received transfers are written to; empty = `Downloads\Notch Island`.
    pub folder: String,
    /// A transfer waiting for the user's accept / decline answer.
    pub ask: Option<Ask>,
}

/// Set while the TCP listener is up, so announcements can say `download: true`.
static LISTENING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug)]
pub struct Transfer {
    pub name: String,
    pub to: String,
    pub sent: u64,
    pub total: u64,
    pub state: State,
    /// `Some` while the receiver asked for a PIN: the rail shows an entry field.
    pub pin: Option<Gate<String>>,
}

/// A transfer that asked to come in: the island shows its name and size with Accept / Decline.
#[derive(Clone, Debug)]
pub struct Ask {
    pub from: String,
    pub files: usize,
    pub bytes: u64,
    pub gate: Gate<bool>,
}

/// A one-shot answer a worker thread waits for. Accept / Decline and a PIN both use one: the
/// island replies, the waiting request picks the answer up once.
#[derive(Clone, Debug)]
pub struct Gate<T>(Arc<Mutex<GateState<T>>>);

#[derive(Debug)]
enum GateState<T> {
    Waiting,
    Answered(T),
    Cancelled,
}

impl<T> Default for Gate<T> {
    fn default() -> Self {
        Gate(Arc::new(Mutex::new(GateState::Waiting)))
    }
}

impl<T> Gate<T> {
    /// Hand the answer over; only the first one counts.
    pub fn reply(&self, value: T) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(&*g, GateState::Waiting) {
            *g = GateState::Answered(value);
        }
    }

    /// Give up (Decline, Esc, closing the island): the waiter stops at once and gets `None`.
    pub fn cancel(&self) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(&*g, GateState::Waiting) {
            *g = GateState::Cancelled;
        }
    }

    /// Whether both handles belong to the same waiting request.
    pub fn same(&self, other: &Gate<T>) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Block until the answer arrives, it is cancelled or `wait` passes.
    fn take(&self, wait: Duration) -> Option<T>
    where
        T: Clone,
    {
        let start = Instant::now();
        loop {
            {
                let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
                match &*g {
                    GateState::Answered(value) => return Some(value.clone()),
                    GateState::Cancelled => return None,
                    GateState::Waiting => {}
                }
            }
            if start.elapsed() >= wait {
                return None;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Sending,
    Sent,
    Declined,
    Failed(String),
}

impl Transfer {
    pub fn percent(&self) -> u8 {
        if self.total == 0 {
            0
        } else {
            (self.sent.saturating_mul(100) / self.total).min(100) as u8
        }
    }
}

// ------------------------------------------------------------------------- identity

/// The certificate this app presents to LocalSend receivers, plus the fingerprint derived from it.
/// Both are created once and then reused, so other devices keep recognising this machine.
#[derive(Clone)]
struct Identity {
    cert: Vec<u8>,
    /// PKCS#8 DER for `cert`.
    key: Vec<u8>,
    /// Uppercase hex SHA-256 of `cert`, LocalSend's device identity in HTTPS mode.
    fingerprint: String,
}

fn identity() -> Option<&'static Identity> {
    static ID: OnceLock<Option<Identity>> = OnceLock::new();
    ID.get_or_init(load_identity).as_ref()
}

fn data_dir() -> Option<PathBuf> {
    Some(crate::config::path()?.parent()?.to_path_buf())
}

fn load_identity() -> Option<Identity> {
    let dir = data_dir()?;
    let cert_path = dir.join(CERT_FILE);
    let key_path = dir.join(KEY_FILE);
    if let (Ok(cert), Ok(key)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
        if !cert.is_empty() && !key.is_empty() {
            let fingerprint = fingerprint_of(&cert);
            // Only keep the pair when rustls accepts it: a truncated file, or a key left over from
            // an earlier certificate, is replaced instead of failing every transfer.
            if client_config(&fingerprint, &cert, &key).is_ok() {
                return Some(Identity { cert, key, fingerprint });
            }
        }
    }
    let CertifiedKey { cert, key_pair } = generate_simple_self_signed(vec!["notch-island".to_string()]).ok()?;
    let cert = cert.der().as_ref().to_vec();
    let key = key_pair.serialize_der();
    let fingerprint = fingerprint_of(&cert);
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(&cert_path, &cert);
    let _ = std::fs::write(&key_path, &key);
    Some(Identity { cert, key, fingerprint })
}

/// LocalSend's fingerprint: uppercase hex SHA-256 of the certificate in DER form.
fn fingerprint_of(cert: &[u8]) -> String {
    let digest = Sha256::digest(cert);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(b"0123456789ABCDEF"[(byte >> 4) as usize] as char);
        out.push(b"0123456789ABCDEF"[(byte & 0x0f) as usize] as char);
    }
    out
}

pub fn alias() -> String {
    #[cfg(windows)]
    let host = std::env::var("COMPUTERNAME").ok();
    #[cfg(target_os = "linux")]
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").ok().map(|h| h.trim().to_string());
    host
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Notch Island".to_string())
}

/// Announced identity: without a certificate around, stay on plain HTTP instead of claiming
/// an HTTPS identity that cannot be backed by a handshake.
fn fingerprint() -> &'static str {
    identity().map(|i| i.fingerprint.as_str()).unwrap_or("notch-island")
}

fn protocol() -> &'static str {
    if identity().is_some() {
        "https"
    } else {
        "http"
    }
}

const DEVICE_MODEL: &str = if cfg!(windows) { "Windows" } else { "Linux" };

fn info_json(announce: bool) -> String {
    format!(
        "{{\"alias\":\"{}\",\"version\":\"2.1\",\"deviceModel\":\"{DEVICE_MODEL}\",\"deviceType\":\"desktop\",\
         \"fingerprint\":\"{}\",\"port\":{PORT},\"protocol\":\"{}\",\"download\":{},\"announce\":{announce}}}",
        esc(&alias()),
        esc(fingerprint()),
        protocol(),
        LISTENING.load(Ordering::Relaxed)
    )
}

fn announce_json() -> String {
    info_json(true)
}

fn parse_device(bytes: &[u8], from: IpAddr, now: u64) -> Option<Device> {
    let ip = match from {
        IpAddr::V4(ip) => ip,
        IpAddr::V6(_) => return None,
    };
    let j = json::parse(std::str::from_utf8(bytes).ok()?)?;
    let fp = j.get("fingerprint")?.str()?.to_string();
    if fp == fingerprint() {
        return None;
    }
    let string = |key: &str| j.get(key).and_then(|v| v.str()).unwrap_or("").to_string();
    let port = j
        .get("port")
        .and_then(|v| v.num())
        .map(|n| n as u16)
        .filter(|p| *p > 0)
        .unwrap_or(PORT);
    Some(Device {
        alias: {
            let a = string("alias");
            if a.trim().is_empty() {
                "Nearby device".to_string()
            } else {
                a
            }
        },
        model: string("deviceModel"),
        kind: string("deviceType"),
        fingerprint: fp,
        ip,
        port,
        secure: string("protocol").eq_ignore_ascii_case("https"),
        seen: now,
    })
}

// -------------------------------------------------------------------------- discovery

/// Starts the TCP listener that accepts incoming transfers; announcements pick up `download: true`
/// on their own (`LISTENING`, set inside `receive`). Split out of `spawn` so a build that starts
/// discovery with `receive: false` (nothing is accepted, no listening socket) can still turn
/// receiving on later, e.g. when the "Accept incoming files" setting is switched on mid-session.
pub fn start_receiving(hwnd: HANDLE, shared: Arc<Mutex<Shared>>) {
    let _ = std::thread::Builder::new().name("nearby-rx".into()).stack_size(256 * 1024).spawn(move || {
        receive(hwnd, shared);
    });
}

/// Discover peers and announce this app for the rest of the process's life; `receive` additionally
/// starts the TCP listener that accepts incoming transfers (see `start_receiving`). Posts
/// `WM_APP_NEARBY` when the device list, an incoming transfer or the received queue changes.
pub fn spawn(hwnd: HANDLE, shared: Arc<Mutex<Shared>>, pin: String, folder: String, receive: bool) {
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.pin = pin.clone();
        g.folder = folder.clone();
    }
    if receive {
        start_receiving(hwnd, shared.clone());
    }
    let _ = std::thread::Builder::new().name("nearby".into()).stack_size(256 * 1024).spawn(move || {
        let tx = UdpSocket::bind(("0.0.0.0", 0)).ok();
        if let Some(s) = &tx {
            let _ = s.set_multicast_ttl_v4(1);
        }
        let mut rx: Option<UdpSocket> = None;
        let mut last = Instant::now() - ANNOUNCE_EVERY;
        let mut buf = [0u8; 8192];
        loop {
            if rx.is_none() {
                rx = listener();
                if rx.is_none() {
                    // Port 53317 is taken (LocalSend itself runs here, or another app): retry.
                    std::thread::sleep(Duration::from_secs(15));
                    continue;
                }
            }
            let now = unix();
            if last.elapsed() >= ANNOUNCE_EVERY {
                if let Some(s) = &tx {
                    let _ = s.send_to(announce_json().as_bytes(), SocketAddr::from((GROUP, PORT)));
                }
                last = Instant::now();
            }
            let got = {
                let s = rx.as_ref().unwrap();
                s.recv_from(&mut buf)
            };
            let mut changed = false;
            match got {
                Ok((n, src)) => {
                    if let Some(d) = parse_device(&buf[..n], src.ip(), now) {
                        changed = upsert(&shared, d);
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(_) => {
                    rx = None;
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            }
            let before = shared.lock().unwrap_or_else(|e| e.into_inner()).devices.len();
            shared.lock().unwrap_or_else(|e| e.into_inner()).devices.retain(|d| now.saturating_sub(d.seen) < STALE.as_secs());
            if shared.lock().unwrap_or_else(|e| e.into_inner()).devices.len() != before {
                changed = true;
            }
            if changed {
                unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
            }
        }
    });
}

fn listener() -> Option<UdpSocket> {
    let s = UdpSocket::bind(("0.0.0.0", PORT)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    s.join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED).ok()?;
    Some(s)
}

/// True when the visible fields changed (a new `seen` alone does not repaint the island).
fn upsert(shared: &Arc<Mutex<Shared>>, d: Device) -> bool {
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = g.devices.iter().position(|x| x.fingerprint == d.fingerprint) {
        let old = &mut g.devices[i];
        let changed = old.alias != d.alias || old.model != d.model || old.kind != d.kind || old.ip != d.ip || old.port != d.port || old.secure != d.secure;
        old.alias = d.alias;
        old.model = d.model;
        old.kind = d.kind;
        old.ip = d.ip;
        old.port = d.port;
        old.secure = d.secure;
        old.seen = d.seen;
        changed
    } else {
        g.devices.push(d);
        true
    }
}

// ------------------------------------------------------------------------------ send

/// Most files one send may carry (a dropped folder is expanded to its files).
const MAX_SEND_FILES: usize = 500;
/// How deep a dropped folder is followed.
const MAX_SEND_DEPTH: usize = 8;

/// Send `paths` (files and folders) to `device` on a short-lived thread, updating `xfer` as it
/// goes. A folder is sent as the files inside it, with their paths kept as far as the receiver
/// accepts them.
pub fn send(hwnd: HANDLE, xfer: Arc<Mutex<Option<Transfer>>>, device: Device, paths: Vec<String>) {
    let _ = std::thread::Builder::new().name("nearby-send".into()).stack_size(256 * 1024).spawn(move || {
        let mut outs: Vec<Out> = Vec::new();
        let mut names: std::collections::HashSet<String> = std::collections::HashSet::new();
        for p in &paths {
            let path = PathBuf::from(p);
            let base = path.parent().filter(|b| !b.as_os_str().is_empty()).map(|b| b.to_path_buf());
            collect(&mut outs, &path, base.as_deref(), 0, &mut names);
        }
        let name = match outs.as_slice() {
            [] => {
                fail(hwnd, &xfer, "Nothing to send", device.alias, "No files in that folder");
                return;
            }
            [one] => one.name.clone(),
            many => format!("{} files", many.len()),
        };
        let total: u64 = outs.iter().map(|o| o.size).sum();
        set(
            hwnd,
            &xfer,
            Transfer { name: name.clone(), to: device.alias.clone(), sent: 0, total, state: State::Sending, pin: None },
        );
        if let Err(msg) = send_files(hwnd, &xfer, &device, &outs, total) {
            fail(hwnd, &xfer, &name, device.alias, &msg);
        }
    });
}

/// Report a local failure (a missing file, a folder that could not be read) in the rail.
pub fn failed(hwnd: HANDLE, xfer: Arc<Mutex<Option<Transfer>>>, name: &str, to: &str, msg: &str) {
    fail(hwnd, &xfer, name, to.to_string(), msg);
}

struct Out {
    path: String,
    /// Name as the receiver sees it; nested files keep `folder/file` so folders survive the trip.
    name: String,
    size: u64,
    mime: &'static str,
}

/// Add `path` (a file, or every file under a folder) to `outs`, keeping names unique.
fn collect(
    outs: &mut Vec<Out>,
    path: &Path,
    base: Option<&Path>,
    depth: usize,
    names: &mut std::collections::HashSet<String>,
) {
    if outs.len() >= MAX_SEND_FILES {
        return;
    }
    let Ok(md) = std::fs::symlink_metadata(path) else { return };
    if md.file_type().is_symlink() {
        return;
    }
    if md.is_dir() {
        if depth >= MAX_SEND_DEPTH {
            return;
        }
        let Ok(rd) = std::fs::read_dir(path) else { return };
        let mut children: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        children.sort();
        for child in children {
            collect(outs, &child, base, depth + 1, names);
        }
        return;
    }
    if !md.is_file() {
        return;
    }
    let Some(p) = path.to_str() else { return };
    let rel = base.and_then(|b| path.strip_prefix(b).ok()).unwrap_or(path);
    let mut parts: Vec<String> = Vec::new();
    for c in rel.components() {
        if let std::path::Component::Normal(s) = c {
            parts.push(s.to_string_lossy().into_owned());
        }
    }
    let mut name = if parts.is_empty() { "file".to_string() } else { parts.join("/") };
    if !names.insert(name.to_ascii_lowercase()) {
        // Two files with the same name: the receiver keeps one name per file.
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
            _ => (name.clone(), String::new()),
        };
        for n in 2..10_000 {
            let candidate = format!("{stem} ({n}){ext}");
            if names.insert(candidate.to_ascii_lowercase()) {
                name = candidate;
                break;
            }
        }
    }
    outs.push(Out { path: p.to_string(), name, size: md.len(), mime: mime_of(p) });
}

fn send_files(
    hwnd: HANDLE,
    xfer: &Arc<Mutex<Option<Transfer>>>,
    device: &Device,
    outs: &[Out],
    total: u64,
) -> Result<(), String> {
    let body = prepare_body(outs);
    // A receiver may ask for a PIN: show the field in the rail and try again with what was typed.
    let mut typed: Option<String> = None;
    let (status, reply) = loop {
        let (status, reply) = post(
            device,
            "/api/localsend/v2/prepare-upload",
            "application/json",
            body.as_bytes(),
            typed.as_deref(),
        )?;
        if status != 401 {
            break (status, reply);
        }
        if typed.is_some() {
            return Err("Wrong PIN".to_string());
        }
        let gate: Gate<String> = Gate::default();
        if let Some(t) = xfer.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            t.pin = Some(gate.clone());
            t.state = State::Sending;
        }
        unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
        let Some(pin) = gate.take(Duration::from_secs(180)) else {
            clear_pin(hwnd, xfer);
            return Err("PIN cancelled".to_string());
        };
        clear_pin(hwnd, xfer);
        typed = Some(pin);
    };
    match status {
        200 => {}
        // No transfer needed: the receiver already has these files.
        204 => {
            set_state(hwnd, xfer, State::Sent);
            return Ok(());
        }
        403 => {
            set_state(hwnd, xfer, State::Declined);
            return Ok(());
        }
        409 => return Err("Busy with another transfer".to_string()),
        _ => return Err(format!("Device refused (HTTP {status})")),
    }
    let (session, tokens) = parse_session(&reply).ok_or("Unexpected reply from the device")?;
    let mut sent = 0u64;
    for (i, o) in outs.iter().enumerate() {
        let token = tokens.iter().find(|(k, _)| *k == i).map(|(_, t)| t.as_str()).ok_or("Device declined a file")?;
        let path = format!(
            "/api/localsend/v2/upload?sessionId={}&fileId={i}&token={}",
            enc(&session),
            enc(token)
        );
        let mut file = File::open(&o.path).map_err(|_| format!("Can't read {}", o.name))?;
        let base = sent;
        let mut last_post = Instant::now() - Duration::from_secs(1);
        let mut progress = |n: u64| {
            if last_post.elapsed() >= Duration::from_millis(120) {
                last_post = Instant::now();
                if let Some(t) = xfer.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    t.sent = base + n;
                }
                unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
            }
        };
        let status = post_file(device, &path, &mut file, o.size, &mut progress)?;
        if status != 200 {
            return Err(match status {
                403 => "Device rejected the file".to_string(),
                409 => "Busy with another transfer".to_string(),
                422 => "The file didn't arrive intact".to_string(),
                _ => format!("Upload failed (HTTP {status})"),
            });
        }
        sent += o.size;
        if let Some(t) = xfer.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            t.sent = sent.min(total);
        }
        unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
    }
    set_state(hwnd, xfer, State::Sent);
    Ok(())
}

fn prepare_body(outs: &[Out]) -> String {
    let mut files = String::new();
    for (i, o) in outs.iter().enumerate() {
        if i > 0 {
            files.push(',');
        }
        files.push_str(&format!(
            "\"{i}\":{{\"id\":\"{i}\",\"fileName\":\"{}\",\"size\":{},\"fileType\":\"{}\"}}",
            esc(&o.name),
            o.size,
            o.mime
        ));
    }
    format!("{{\"info\":{},\"files\":{{{files}}}}}", info_json(false))
}

/// `sessionId` plus `(file index, token)` from a prepare-upload reply.
fn parse_session(body: &[u8]) -> Option<(String, Vec<(usize, String)>)> {
    let j = json::parse(std::str::from_utf8(body).ok()?)?;
    let session = j.get("sessionId")?.str()?.to_string();
    let json::Json::Obj(fields) = j.get("files")? else { return None };
    let tokens = fields
        .iter()
        .filter_map(|(k, v)| Some((k.parse::<usize>().ok()?, v.str()?.to_string())))
        .collect();
    Some((session, tokens))
}

// --------------------------------------------------------------------------- tls

fn provider() -> &'static rustls::crypto::CryptoProvider {
    static PROVIDER: OnceLock<rustls::crypto::CryptoProvider> = OnceLock::new();
    PROVIDER.get_or_init(|| {
        #[allow(deprecated)] // rustls 0.24 moves providers to their own crates; ring is what we want here.
        rustls::crypto::ring::default_provider()
    })
}

/// TLS client config that presents this app's certificate and accepts the receiver only when its
/// certificate has the fingerprint from the device's announcement.
fn client_config(expected: &str, cert: &[u8], key: &[u8]) -> Result<ClientConfig, rustls::Error> {
    let verifier = Arc::new(Pinned { expected: expected.to_ascii_uppercase(), provider: provider() });
    ClientConfig::builder_with_provider(Arc::new(provider().clone()))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(
            vec![CertificateDer::from(cert.to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.to_vec())),
        )
}

/// Checks the peer certificate against LocalSend's fingerprint before the handshake continues, so
/// nothing is ever written to a device that only pretends to be the one that was picked.
#[derive(Debug)]
struct Pinned {
    expected: String,
    provider: &'static rustls::crypto::CryptoProvider,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual = fingerprint_of(end_entity.as_ref());
        if actual != self.expected {
            return Err(rustls::Error::General(format!(
                "certificate fingerprint mismatch: expected {}, got {actual}",
                self.expected
            )));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

// ------------------------------------------------------------------------------ http

enum Conn {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            Conn::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            Conn::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
        }
    }
}

fn post(
    device: &Device,
    path: &str,
    content_type: &str,
    body: &[u8],
    pin: Option<&str>,
) -> Result<(u16, Vec<u8>), String> {
    let mut s = connect(device)?;
    write_head(&mut s, device, path, content_type, body.len() as u64, pin)?;
    s.write_all(body).map_err(|e| e.to_string())?;
    read_reply(&mut s)
}

fn post_file(
    device: &Device,
    path: &str,
    file: &mut File,
    len: u64,
    progress: &mut dyn FnMut(u64),
) -> Result<u16, String> {
    let mut s = connect(device)?;
    write_head(&mut s, device, path, "application/octet-stream", len, None)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut done = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        s.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        progress(done);
    }
    if done != len {
        return Err("File changed while sending".to_string());
    }
    read_reply(&mut s).map(|(status, _)| status)
}

fn connect(device: &Device) -> Result<Conn, String> {
    let addr = SocketAddr::from((device.ip, device.port));
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|_| "Device is not reachable".to_string())?;
    // A receiver can sit on `prepare-upload` while its user picks Accept (up to a minute), so a
    // reply gets more time than a quick request needs.
    tcp.set_read_timeout(Some(Duration::from_secs(90))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(60))).ok();
    tcp.set_nodelay(true).ok();
    if !device.secure {
        return Ok(Conn::Plain(tcp));
    }
    let id = identity().ok_or("Encryption is not set up")?;
    if device.fingerprint.trim().is_empty() {
        return Err("Device didn't share a certificate".to_string());
    }
    let config = client_config(&device.fingerprint, &id.cert, &id.key).map_err(|_| "Encryption is not set up")?;
    let name = ServerName::IpAddress(device.ip.into());
    let session = ClientConnection::new(Arc::new(config), name).map_err(|_| "Encryption is not set up")?;
    let mut tls = StreamOwned::new(session, tcp);
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock).map_err(handshake_error)?;
    }
    Ok(Conn::Tls(Box::new(tls)))
}

fn handshake_error(e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::InvalidData {
        "Device certificate changed".to_string()
    } else {
        "Secure connection failed".to_string()
    }
}

fn write_head<W: Write>(
    s: &mut W,
    device: &Device,
    path: &str,
    content_type: &str,
    len: u64,
    pin: Option<&str>,
) -> Result<(), String> {
    let pin = match pin {
        Some(p) => format!("X-PIN: {p}\r\n"),
        None => String::new(),
    };
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: NotchIsland/{}\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\n{pin}Connection: close\r\nAccept: application/json\r\nAccept-Encoding: identity\r\n\r\n",
        device.ip,
        device.port,
        env!("CARGO_PKG_VERSION")
    );
    s.write_all(head.as_bytes()).map_err(|e| e.to_string())
}

fn read_reply<R: Read>(s: &mut R) -> Result<(u16, Vec<u8>), String> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.len() > MAX_REPLY {
                    break;
                }
            }
            Err(e) if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::UnexpectedEof
            ) =>
            {
                break
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("No reply from the device")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or("Bad reply")?;
    Ok((status, raw[split + 4..].to_vec()))
}

// ---------------------------------------------------------------------------- misc

fn set(hwnd: HANDLE, xfer: &Arc<Mutex<Option<Transfer>>>, t: Transfer) {
    *xfer.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
    unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
}

fn set_state(hwnd: HANDLE, xfer: &Arc<Mutex<Option<Transfer>>>, state: State) {
    if let Some(t) = xfer.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        t.state = state;
    }
    unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
}

fn clear_pin(hwnd: HANDLE, xfer: &Arc<Mutex<Option<Transfer>>>) {
    if let Some(t) = xfer.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        t.pin = None;
    }
    unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
}

fn fail(hwnd: HANDLE, xfer: &Arc<Mutex<Option<Transfer>>>, name: &str, to: String, msg: &str) {
    set(
        hwnd,
        xfer,
        Transfer { name: name.to_string(), to, sent: 0, total: 0, state: State::Failed(msg.to_string()), pin: None },
    );
}

fn unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// JSON string body (quotes and control characters escaped).
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Percent-encode a session id / token for the query string.
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn mime_of(path: &str) -> &'static str {
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "heic" => "image/heic",
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "zip" => "application/zip",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "doc" | "docx" => "application/msword",
        "xls" | "xlsx" => "application/vnd.ms-excel",
        "ppt" | "pptx" => "application/vnd.ms-powerpoint",
        _ => "application/octet-stream",
    }
}

// ------------------------------------------------------------------------- receive
//
// LocalSend senders POST `prepare-upload` and then one `upload` per file. This side answers on
// the same TCP port as the discovery socket: a TLS ClientHello (0x16) is answered as HTTPS with
// this app's certificate, anything else as plain HTTP, so both LocalSend modes work. Files land
// in a new folder per transfer (config `nearby_folder`, else `Downloads\Notch Island`), and that
// folder is handed to the app, which puts it on the shelf.

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 512 * 1024;
const SESSION_TTL: Duration = Duration::from_secs(15 * 60);
/// Match LocalSend's own limit for one transfer.
const MAX_RECEIVE_FILES: usize = 500;
/// Largest upload accepted, so a broken sender cannot fill the disk through the island.
const MAX_RECEIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Clone)]
struct Slot {
    /// Relative name, already sanitised (`folder/file.txt`).
    name: String,
    size: u64,
    /// SHA-256 the sender announced in `prepare-upload` (lowercase hex), when it sent one.
    sha256: Option<String>,
    token: String,
    done: bool,
}

struct Session {
    from: String,
    dir: PathBuf,
    files: std::collections::BTreeMap<String, Slot>,
    created: Instant,
}

struct Request {
    method: String,
    path: String,
    len: usize,
    /// `Transfer-Encoding: chunked`: `len` says nothing, the body is chunk-framed.
    chunked: bool,
    /// `Expect: 100-continue`: the sender waits for a `100 Continue` before the body.
    expect_continue: bool,
    pin: String,
}

impl Request {
    fn parse(head: &[u8]) -> Option<Request> {
        let text = std::str::from_utf8(head).ok()?;
        let mut lines = text.split("\r\n");
        let mut first = lines.next()?.split_whitespace();
        let method = first.next()?.to_ascii_uppercase();
        let path = first.next()?.to_string();
        let mut len = 0usize;
        let mut chunked = false;
        let mut expect_continue = false;
        let mut pin = String::new();
        for line in lines {
            if line.is_empty() {
                break;
            }
            let Some((k, v)) = line.split_once(':') else { continue };
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => len = v.trim().parse().unwrap_or(0),
                "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                "expect" => expect_continue = v.trim().eq_ignore_ascii_case("100-continue"),
                "x-pin" => pin = v.trim().to_string(),
                _ => {}
            }
        }
        Some(Request { method, path, len, chunked, expect_continue, pin })
    }
}

/// Run the receive server for the rest of the process's life. Without an identity there is no TLS,
/// so nothing is announced as receivable.
fn receive(hwnd: HANDLE, shared: Arc<Mutex<Shared>>) {
    let Some(id) = identity().cloned() else { return };
    let Some(tls) = server_config(&id) else { return };
    let sessions: Arc<Mutex<HashMap<String, Session>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut seq = 0u64;
    loop {
        let listener = match TcpListener::bind(("0.0.0.0", PORT)) {
            Ok(l) => l,
            Err(_) => {
                // Port 53317 is taken (another LocalSend receiver): retry, like discovery does.
                std::thread::sleep(Duration::from_secs(15));
                continue;
            }
        };
        LISTENING.store(true, Ordering::Relaxed);
        for conn in listener.incoming() {
            let Ok(tcp) = conn else { continue };
            let _ = tcp.set_nodelay(true);
            seq = seq.wrapping_add(1);
            let tls = tls.clone();
            let sessions = sessions.clone();
            let shared = shared.clone();
            let seed = unix_millis() ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let _ = std::thread::Builder::new().name("nearby-http".into()).stack_size(256 * 1024).spawn(
                move || {
                    handle(tcp, &tls, &sessions, &shared, seed, hwnd);
                },
            );
        }
        LISTENING.store(false, Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn server_config(id: &Identity) -> Option<Arc<ServerConfig>> {
    let config = ServerConfig::builder_with_provider(Arc::new(provider().clone()))
        .with_safe_default_protocol_versions()
        .ok()?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(id.cert.clone())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(id.key.clone())),
        )
        .ok()?;
    Some(Arc::new(config))
}

fn handle(
    mut tcp: TcpStream,
    tls: &Arc<ServerConfig>,
    sessions: &Arc<Mutex<HashMap<String, Session>>>,
    shared: &Arc<Mutex<Shared>>,
    seed: u64,
    hwnd: HANDLE,
) {
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(60)));
    let mut first = [0u8; 1];
    let is_tls = matches!(tcp.peek(&mut first), Ok(1)) && first[0] == 0x16;
    if is_tls {
        let Ok(conn) = ServerConnection::new(tls.clone()) else { return };
        let mut s = StreamOwned::new(conn, tcp);
        let _ = serve(&mut s, sessions, shared, seed, hwnd);
    } else {
        let _ = serve(&mut tcp, sessions, shared, seed, hwnd);
    }
}

fn serve<S: Read + Write>(
    s: &mut S,
    sessions: &Arc<Mutex<HashMap<String, Session>>>,
    shared: &Arc<Mutex<Shared>>,
    seed: u64,
    hwnd: HANDLE,
) -> std::io::Result<()> {
    prune(sessions);
    let Some(head) = read_head(s)? else { return Ok(()) };
    let Some(req) = Request::parse(&head) else {
        return respond(s, 400, "{\"message\":\"Bad request\"}");
    };
    if req.expect_continue {
        // Streamed uploads may announce `Expect: 100-continue` and wait for this before the first
        // body byte; without it the sender can stall until it gives up.
        s.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        s.flush()?;
    }
    let path = req.path.split('?').next().unwrap_or("/").to_string();
    if path == "/api/localsend/v2/upload" {
        return upload(s, &req, sessions, shared, hwnd);
    }
    if req.len > MAX_BODY {
        return respond(s, 413, "{\"message\":\"Too large\"}");
    }
    let body = read_body(s, req.len)?;
    let (status, reply) = route(&req, &path, &body, sessions, shared, seed, hwnd);
    respond(s, status, &reply)
}

fn route(
    req: &Request,
    path: &str,
    body: &[u8],
    sessions: &Arc<Mutex<HashMap<String, Session>>>,
    shared: &Arc<Mutex<Shared>>,
    seed: u64,
    hwnd: HANDLE,
) -> (u16, String) {
    match (&req.method[..], path) {
        ("GET", "/api/localsend/v2/info") => (200, info_json(false)),
        ("POST", "/api/localsend/v2/register") => (200, info_json(false)),
        ("POST", "/api/localsend/v2/prepare-upload") => prepare(req, body, sessions, shared, seed, hwnd),
        ("POST", "/api/localsend/v2/cancel") => {
            if let Some(sid) = query_of(&req.path).and_then(|q| q.get("sessionId").cloned()) {
                sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(&sid);
            }
            (200, "{}".to_string())
        }
        _ => (404, "{\"message\":\"Not found\"}".to_string()),
    }
}

/// How long a sender waits for the Accept / Decline answer in the island.
const ASK_TIMEOUT: Duration = Duration::from_secs(60);

fn prepare(
    req: &Request,
    body: &[u8],
    sessions: &Arc<Mutex<HashMap<String, Session>>>,
    shared: &Arc<Mutex<Shared>>,
    seed: u64,
    hwnd: HANDLE,
) -> (u16, String) {
    let (pin, folder) = {
        let g = shared.lock().unwrap_or_else(|e| e.into_inner());
        (g.pin.clone(), g.folder.clone())
    };
    if !pin.is_empty() && req.pin != pin {
        return (401, "{\"message\":\"PIN required\"}".to_string());
    }
    let Some(base) = crate::config::nearby_dir(&folder) else {
        return (500, "{\"message\":\"Receiving is not available\"}".to_string());
    };
    let Some(j) = std::str::from_utf8(body).ok().and_then(json::parse) else {
        return (400, "{\"message\":\"Bad request\"}".to_string());
    };
    let from = j.path("info.alias").and_then(|v| v.str()).unwrap_or("").trim();
    let from = if from.is_empty() { "Nearby device" } else { from };
    let Some(json::Json::Obj(fields)) = j.get("files") else {
        return (400, "{\"message\":\"Bad request\"}".to_string());
    };
    if fields.is_empty() || fields.len() > MAX_RECEIVE_FILES {
        return (400, "{\"message\":\"Too many files\"}".to_string());
    }
    let mut files = std::collections::BTreeMap::new();
    for (id, f) in fields {
        let name = safe_rel(f.get("fileName").and_then(|v| v.str()).unwrap_or(""));
        if name.is_empty() {
            continue;
        }
        // The size is what the upload is checked against, so a sender that leaves it out is refused
        // up front instead of having every file rejected later.
        let Some(size) = f.get("size").and_then(|v| v.num()).map(|n| n.max(0.0) as u64) else {
            return (400, "{\"message\":\"Missing size\"}".to_string());
        };
        // v2.2 may announce the file's SHA-256; it lets the upload be verified instead of trusted.
        let sha256 = f
            .get("sha256")
            .and_then(|v| v.str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        let token = token(seed, files.len());
        files.insert(id.clone(), Slot { name, size, sha256, token, done: false });
    }
    if files.is_empty() {
        return (400, "{\"message\":\"Bad request\"}".to_string());
    }
    let total: u64 = files.values().map(|f| f.size).sum();
    if total > MAX_RECEIVE_BYTES {
        return (400, "{\"message\":\"Transfer too large\"}".to_string());
    }
    let mut files_json = String::new();
    for (i, (id, slot)) in files.iter().enumerate() {
        if i > 0 {
            files_json.push(',');
        }
        files_json.push_str(&format!("\"{}\":\"{}\"", esc(id), esc(&slot.token)));
    }
    // Nothing is written yet: show the transfer in the island and wait for Accept / Decline.
    let ask = Ask { from: from.to_string(), files: files.len(), bytes: total, gate: Gate::default() };
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        if g.ask.is_some() {
            return (409, "{\"message\":\"Busy\"}".to_string());
        }
        g.ask = Some(ask.clone());
    }
    unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
    let answer = ask.gate.take(ASK_TIMEOUT);
    {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        // Another sender may already have put its own question there: only clear our own card.
        if g.ask.as_ref().is_some_and(|current| current.gate.same(&ask.gate)) {
            g.ask = None;
        }
    }
    unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
    if answer != Some(true) {
        return (403, "{\"message\":\"Declined\"}".to_string());
    }
    // One folder per device: a later transfer from the same phone lands in the folder that device
    // already used, instead of piling up "iPhone (2)", "iPhone (3)"… every time.
    let device = safe_component(from);
    let mut dir = base.join(&device);
    if dir.exists() && !dir.is_dir() {
        // A plain file is squatting on the name: fall back to a free one instead of failing.
        dir = base.join(crate::shelf::unique_name(&|n| base.join(n).exists(), &device));
    }
    if std::fs::create_dir_all(&dir).is_err() {
        return (500, "{\"message\":\"Can't save here\"}".to_string());
    }
    let sid = format!("{:x}{:x}", seed, unix_millis());
    sessions.lock().unwrap_or_else(|e| e.into_inner()).insert(
        sid.clone(),
        Session { from: from.to_string(), dir, files, created: Instant::now() },
    );
    let mut reply = String::from("{\"sessionId\":\"");
    reply.push_str(&esc(&sid));
    reply.push_str("\",\"files\":{");
    reply.push_str(&files_json);
    reply.push_str("}}");
    (200, reply)
}

fn upload<S: Read + Write>(
    s: &mut S,
    req: &Request,
    sessions: &Arc<Mutex<HashMap<String, Session>>>,
    shared: &Arc<Mutex<Shared>>,
    hwnd: HANDLE,
) -> std::io::Result<()> {
    let Some(q) = query_of(&req.path) else {
        return respond(s, 403, "{\"message\":\"Unknown session\"}");
    };
    let (Some(sid), Some(fid), Some(token)) = (q.get("sessionId"), q.get("fileId"), q.get("token")) else {
        return respond(s, 403, "{\"message\":\"Unknown session\"}");
    };
    let (from, dir, slot, total, before) = {
        let g = sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sess) = g.get(sid) else {
            return respond(s, 403, "{\"message\":\"Unknown session\"}");
        };
        let Some(slot) = sess.files.get(fid) else {
            return respond(s, 403, "{\"message\":\"Unknown file\"}");
        };
        if &slot.token != token {
            return respond(s, 403, "{\"message\":\"Bad token\"}");
        }
        let total: u64 = sess.files.values().map(|f| f.size).sum();
        let before: u64 = sess.files.values().filter(|f| f.done).map(|f| f.size).sum();
        (sess.from.clone(), sess.dir.clone(), slot.clone(), total, before)
    };
    // The size announced in `prepare-upload` is the truth; `Content-Length` is only this request's
    // framing. LocalSend 2.x streams uploads with `Transfer-Encoding: chunked`, so that header can
    // be missing (0) or differ — trusting it saved zero-byte or truncated files and still answered
    // 200 OK, which is exactly why received photos opened as "corrupted".
    let expected = slot.size;
    let mut parts: Vec<&str> = slot.name.split('/').collect();
    let mut file_name = parts.pop().unwrap_or("file").to_string();
    let mut dest = dir.clone();
    for p in parts {
        dest.push(p);
    }
    dest.push(&file_name);
    if !dest.starts_with(&dir) {
        return respond(s, 403, "{\"message\":\"Bad name\"}");
    }
    if let Some(parent) = dest.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return respond(s, 500, "{\"message\":\"Can't save here\"}");
        }
    }
    // Transfers from one device now share a folder, so a name that is already there gets a free
    // variant instead of being overwritten — and a failed retry can't delete the earlier copy.
    if dest.exists() {
        let parent = dest.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| dir.clone());
        let free = crate::shelf::unique_name(&|n| parent.join(n).exists(), &file_name);
        dest.set_file_name(&free);
        file_name = free;
    }
    let Ok(mut f) = File::create(&dest) else {
        return respond(s, 500, "{\"message\":\"Can't save here\"}");
    };
    let mut written = 0u64;
    let mut hasher = Sha256::new();
    let mut last = Instant::now() - Duration::from_secs(1);
    let mut buf = vec![0u8; 64 * 1024];
    let copied = {
        let mut sink = |bytes: &[u8]| -> std::io::Result<()> {
            hasher.update(bytes);
            written += bytes.len() as u64;
            if written > MAX_RECEIVE_BYTES {
                return Err(invalid_data("upload too large"));
            }
            if last.elapsed() >= Duration::from_millis(120) || written == expected {
                last = Instant::now();
                {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    g.incoming = Some(Incoming {
                        from: from.clone(),
                        name: file_name.clone(),
                        done: before + written,
                        total,
                    });
                }
                unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
            }
            Ok(())
        };
        if req.chunked {
            copy_chunked(s, &mut f, &mut buf, &mut sink)
        } else {
            copy_exact(s, &mut f, req.len as u64, &mut buf, &mut sink)
        }
    };
    let _ = f.flush();
    // Closed before the app is told about the file, so whatever reads it next sees the whole thing.
    drop(f);
    if copied.is_err() || written != expected {
        let _ = std::fs::remove_file(&dest);
        {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.incoming = None;
        }
        unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
        return respond(s, 422, "{\"message\":\"Incomplete\"}");
    }
    if let Some(want) = slot.sha256.as_deref() {
        let got: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if !got.eq_ignore_ascii_case(want) {
            let _ = std::fs::remove_file(&dest);
            {
                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                g.incoming = None;
            }
            unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
            return respond(s, 422, "{\"message\":\"Checksum mismatch\"}");
        }
    }
    let all = {
        let mut g = sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sess) = g.get_mut(sid) else {
            return respond(s, 403, "{\"message\":\"Unknown session\"}");
        };
        if let Some(slot) = sess.files.get_mut(fid) {
            slot.done = true;
        }
        let all = sess.files.values().all(|f| f.done);
        if all {
            g.remove(sid);
        }
        all
    };
    if all {
        {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.incoming = None;
            if let Some(p) = dir.to_str() {
                g.received.push(p.to_string());
            }
        }
        unsafe { PostMessageW(hwnd, WM_APP_NEARBY, 0, 0) };
    }
    respond(s, 200, "{\"message\":\"ok\"}")
}

fn prune(sessions: &Arc<Mutex<HashMap<String, Session>>>) {
    let mut g = sessions.lock().unwrap_or_else(|e| e.into_inner());
    g.retain(|_, s| s.created.elapsed() < SESSION_TTL);
}

fn read_head<S: Read>(s: &mut S) -> std::io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match s.read(&mut b) {
            Ok(0) => return Ok(None),
            Ok(_) => {
                head.push(b[0]);
                if head.ends_with(b"\r\n\r\n") {
                    return Ok(Some(head));
                }
                if head.len() > MAX_HEAD {
                    return Ok(None);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn read_body<S: Read>(s: &mut S, len: usize) -> std::io::Result<Vec<u8>> {
    let mut body = vec![0u8; len];
    let mut got = 0;
    while got < body.len() {
        match s.read(&mut body[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    body.truncate(got);
    Ok(body)
}

fn invalid_data(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_string())
}

/// One CRLF-terminated HTTP line, without the terminator. `None` means the peer closed.
fn read_line<S: Read>(s: &mut S, max: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match s.read(&mut b) {
            Ok(0) => return Ok(None),
            Ok(_) => {
                if b[0] == b'\n' {
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    return Ok(Some(line));
                }
                line.push(b[0]);
                if line.len() > max {
                    return Err(invalid_data("line too long"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Decode an HTTP/1.1 `Transfer-Encoding: chunked` body into `w`, handing every written slice to
/// `sink`. LocalSend 2.x streams uploads without `Content-Length`, so this is the normal path.
fn copy_chunked<S: Read, W: Write>(
    s: &mut S,
    w: &mut W,
    buf: &mut [u8],
    sink: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<u64> {
    let mut total = 0u64;
    loop {
        let Some(line) = read_line(s, 1024)? else {
            return Err(invalid_data("upload ended mid-chunk"));
        };
        // A chunk line may carry extensions after `;` (`1a;name=value`).
        let size = line.split(|b| *b == b';').next().unwrap_or(&line);
        let size = std::str::from_utf8(size).map_err(|_| invalid_data("bad chunk size"))?;
        let size = usize::from_str_radix(size.trim(), 16).map_err(|_| invalid_data("bad chunk size"))?;
        if size == 0 {
            // Trailer section; an empty line ends the body.
            while let Some(line) = read_line(s, 8 * 1024)? {
                if line.is_empty() {
                    break;
                }
            }
            return Ok(total);
        }
        let mut left = size;
        while left > 0 {
            let want = left.min(buf.len());
            let n = s.read(&mut buf[..want])?;
            if n == 0 {
                return Err(invalid_data("upload ended mid-chunk"));
            }
            w.write_all(&buf[..n])?;
            sink(&buf[..n])?;
            total += n as u64;
            left -= n;
        }
        // Every chunk's data is followed by CRLF.
        match read_line(s, 2)? {
            Some(line) if line.is_empty() => {}
            _ => return Err(invalid_data("bad chunk terminator")),
        }
    }
}

/// Copy exactly `len` body bytes (an ordinary `Content-Length` request) into `w`.
fn copy_exact<S: Read, W: Write>(
    s: &mut S,
    w: &mut W,
    mut len: u64,
    buf: &mut [u8],
    sink: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<u64> {
    let mut total = 0u64;
    while len > 0 {
        let want = len.min(buf.len() as u64) as usize;
        let n = s.read(&mut buf[..want])?;
        if n == 0 {
            return Err(invalid_data("upload ended early"));
        }
        w.write_all(&buf[..n])?;
        sink(&buf[..n])?;
        total += n as u64;
        len -= n as u64;
    }
    Ok(total)
}

fn respond<S: Write>(s: &mut S, status: u16, body: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes())?;
    if !body.is_empty() {
        s.write_all(body.as_bytes())?;
    }
    s.flush()
}

/// `sessionId`, `fileId` and `token` from a request path's query string.
fn query_of(path: &str) -> Option<HashMap<String, String>> {
    let query = path.split_once('?')?.1;
    let mut out = HashMap::new();
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(k.to_string(), percent_decode(v));
    }
    Some(out)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// A token the sender has to echo on the upload; unique per file and per session.
fn token(seed: u64, i: usize) -> String {
    let n = seed ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(17);
    format!("{n:016x}{i:04x}")
}

/// A single, safe folder name for the sender's alias.
fn safe_component(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') { ' ' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_end_matches([' ', '.']);
    let short: String = cleaned.chars().take(60).collect();
    if short.trim().is_empty() {
        "Nearby device".to_string()
    } else {
        short.trim().to_string()
    }
}

/// `folder/file.txt` with no absolute parts or `..`, and no characters Windows rejects.
fn safe_rel(name: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for part in name.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            continue;
        }
        let cleaned: String = part
            .chars()
            .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') { '_' } else { c })
            .collect();
        let cleaned = cleaned.trim_end_matches([' ', '.']);
        if cleaned.is_empty() {
            continue;
        }
        // Windows reserves these names at every level, even with an extension.
        let stem = cleaned.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit());
        let cleaned = if reserved { format!("_{cleaned}") } else { cleaned.to_string() };
        parts.push(cleaned.chars().take(120).collect());
        if parts.len() >= 12 {
            break;
        }
    }
    parts.join("/")
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn decode_chunked(raw: &[u8]) -> std::io::Result<(Vec<u8>, u64)> {
        let mut s = Cursor::new(raw.to_vec());
        let mut out = Vec::new();
        let mut buf = [0u8; 7];
        let mut reported = 0u64;
        let total = copy_chunked(&mut s, &mut out, &mut buf, &mut |b: &[u8]| -> std::io::Result<()> {
            reported += b.len() as u64;
            Ok(())
        })?;
        assert_eq!(total, reported);
        Ok((out, total))
    }

    #[test]
    fn chunked_upload_is_decoded() {
        let (body, n) = decode_chunked(b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n").unwrap();
        assert_eq!(body, b"Wikipedia");
        assert_eq!(n, 9);
    }

    #[test]
    fn chunk_extensions_and_trailers_are_ignored() {
        let (body, n) = decode_chunked(b"4;name=value\r\nWiki\r\n0\r\nX-Sum: 1\r\n\r\n").unwrap();
        assert_eq!(body, b"Wiki");
        assert_eq!(n, 4);
    }

    #[test]
    fn truncated_or_malformed_chunks_are_errors() {
        assert!(decode_chunked(b"5\r\nWiki\r\n").is_err());
        assert!(decode_chunked(b"5\r\nWiki").is_err());
        assert!(decode_chunked(b"zz\r\n").is_err());
    }

    #[test]
    fn content_length_body_is_read_exactly() {
        let mut s = Cursor::new(b"abcdef".to_vec());
        let mut out = Vec::new();
        let mut buf = [0u8; 4];
        let n = copy_exact(&mut s, &mut out, 6, &mut buf, &mut |_: &[u8]| -> std::io::Result<()> { Ok(()) })
            .unwrap();
        assert_eq!((n, out.as_slice()), (6, &b"abcdef"[..]));
    }
}
