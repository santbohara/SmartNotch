//! Small OS watchers that sleep until something happens and then post one message to the
//! window: master volume (COM endpoint callback), microphone / camera use (registry change
//! notifications on Windows' CapabilityAccessManager consent store) and Bluetooth connects
//! (WinRT `DeviceWatcher`). None of them polls.

#[cfg(windows)]
use crate::ffi::wide;
#[cfg(windows)]
use crate::ffi::{
    CreateEventW, PostMessageW, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegNotifyChangeKeyValue, RegOpenKeyExW,
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification, WaitForMultipleObjects,
    WaitForSingleObject, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_SIZE, HANDLE, INFINITE, HKEY_CURRENT_USER, KEY_READ, REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME,
    RRF_RT_REG_QWORD,
};
use crate::activity::{part_name, Part};
#[cfg(windows)]
use crate::activity::{consent_active, Link};
#[cfg(windows)]
use crate::win::{WM_APP_BT, WM_APP_DOWNLOAD, WM_APP_PRIVACY, WM_APP_SETUP, WM_APP_VOLUME, WM_APP_WIFI};
#[cfg(windows)]
use crate::setup;
#[cfg(windows)]
use std::collections::HashMap;
#[cfg(windows)]
use std::ffi::c_void;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::ptr::{null, null_mut};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::{Arc, Mutex};
#[cfg(windows)]
use std::time::Duration;
#[cfg(windows)]
use windows::core::{implement, IInspectable, HSTRING};
#[cfg(windows)]
use windows::Devices::Bluetooth::{BluetoothConnectionStatus, BluetoothDevice, BluetoothLEDevice};
#[cfg(windows)]
use windows::Devices::Geolocation::{GeolocationAccessStatus, Geolocator};
#[cfg(windows)]
use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationKind, DeviceInformationUpdate, DeviceWatcher};
#[cfg(windows)]
use windows::Foundation::Collections::IIterable;
#[cfg(windows)]
use windows::Foundation::TypedEventHandler;
#[cfg(windows)]
use windows::Networking::Connectivity::{NetworkInformation, NetworkStatusChangedEventHandler};
#[cfg(windows)]
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
#[cfg(windows)]
use windows::Win32::Media::Audio::{
    eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator, AUDIO_VOLUME_NOTIFICATION_DATA,
};
#[cfg(windows)]
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};

#[cfg(windows)]
fn co_init() {
    unsafe { crate::ffi::CoInitializeEx(null_mut(), 0) }; // multithreaded apartment
}

// ---------------------------------------------------------------- location
#[cfg(windows)]
/// Ask Windows for the PC's position once, on a short-lived thread, and report to the setup.
pub fn spawn_location(hwnd: HANDLE, inbox: Arc<Mutex<setup::Inbox>>) {
    let _ = std::thread::Builder::new().name("location".into()).stack_size(512 * 1024).spawn(move || {
        co_init();
        let result = read_location();
        inbox.lock().unwrap_or_else(|e| e.into_inner()).location = Some(result);
        unsafe { PostMessageW(hwnd, WM_APP_SETUP, 0, 0) };
    });
}

#[cfg(windows)]
fn read_location() -> Result<(f32, f32), setup::LocState> {
    let access = Geolocator::RequestAccessAsync().and_then(|op| op.get());
    if matches!(access, Ok(GeolocationAccessStatus::Denied)) {
        return Err(setup::LocState::Denied);
    }
    let locator = Geolocator::new().map_err(|_| setup::LocState::Failed)?;
    let ticks = |secs: i64| windows::Foundation::TimeSpan { Duration: secs * 10_000_000 };
    let position = locator
        .GetGeopositionAsyncWithAgeAndTimeout(ticks(600), ticks(15))
        .and_then(|op| op.get())
        .map_err(|e| if e.code().0 as u32 == 0x8007_0005 { setup::LocState::Denied } else { setup::LocState::Failed })?;
    let p = position
        .Coordinate()
        .and_then(|c| c.Point())
        .and_then(|p| p.Position())
        .map_err(|_| setup::LocState::Failed)?;
    Ok((p.Latitude as f32, p.Longitude as f32))
}

// ------------------------------------------------------------------ volume
#[cfg(windows)]
#[implement(IAudioEndpointVolumeCallback)]
struct VolumeCallback(HANDLE);

#[cfg(windows)]
impl IAudioEndpointVolumeCallback_Impl for VolumeCallback_Impl {
    fn OnNotify(&self, data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        if let Some(d) = unsafe { data.as_ref() } {
            let pct = (d.fMasterVolume.clamp(0.0, 1.0) * 100.0).round() as usize;
            unsafe { PostMessageW(self.0, WM_APP_VOLUME, pct, d.bMuted.as_bool() as isize) };
        }
        Ok(())
    }
}

#[cfg(windows)]
/// Posts `WM_APP_VOLUME` whenever the default output's master volume or mute changes. Follows
/// the default device (headset plugged in, ...) with a cheap check every 10 s.
pub fn spawn_volume(hwnd: HANDLE) {
    let _ = std::thread::Builder::new().name("volume".into()).stack_size(256 << 10).spawn(move || unsafe {
        co_init();
        let Ok(devices) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return;
        };
        let callback: IAudioEndpointVolumeCallback = VolumeCallback(hwnd).into();
        let mut current: Option<(String, IAudioEndpointVolume)> = None;
        loop {
            if let Ok(dev) = devices.GetDefaultAudioEndpoint(eRender, eConsole) {
                let id = match dev.GetId() {
                    Ok(p) => {
                        let s = p.to_string().unwrap_or_default();
                        CoTaskMemFree(Some(p.0 as *const c_void));
                        s
                    }
                    Err(_) => String::new(),
                };
                if current.as_ref().map(|c| c.0.as_str()) != Some(id.as_str()) {
                    if let Some((_, v)) = current.take() {
                        let _ = v.UnregisterControlChangeNotify(&callback);
                    }
                    if let Ok(v) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                        if v.RegisterControlChangeNotify(&callback).is_ok() {
                            current = Some((id, v));
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(10));
        }
    });
}

// ------------------------------------------------------- microphone / camera
#[cfg(windows)]
const CONSENT: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\";

/// Which app (display name) currently uses the microphone / camera, if any.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InUse {
    pub mic: Option<String>,
    pub cam: Option<String>,
}

/// Readable name from a consent-store key: `C:#Program Files#Zoom#bin#Zoom.exe` -> `Zoom`,
/// `Microsoft.WindowsCamera_8wekyb3d8bbwe` -> `WindowsCamera`.
pub fn consent_app_name(key: &str) -> String {
    if key.contains('#') {
        let file = key.rsplit('#').next().unwrap_or(key);
        let stem = if file.to_ascii_lowercase().ends_with(".exe") { &file[..file.len() - 4] } else { file };
        stem.to_string()
    } else {
        let family = key.split('_').next().unwrap_or(key);
        family.rsplit('.').next().unwrap_or(family).to_string()
    }
}

#[cfg(windows)]
fn open_key(parent: HANDLE, sub: &str) -> HANDLE {
    let mut k: HANDLE = 0;
    let w = wide(sub);
    if unsafe { RegOpenKeyExW(parent, w.as_ptr(), 0, KEY_READ, &mut k) } == 0 {
        k
    } else {
        0
    }
}

#[cfg(windows)]
fn subkeys(key: HANDLE) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = [0u16; 512];
    for i in 0.. {
        let mut n = buf.len() as u32;
        let r =
            unsafe { RegEnumKeyExW(key, i, buf.as_mut_ptr(), &mut n, null_mut(), null_mut(), null_mut(), null_mut()) };
        if r != 0 {
            break; // ERROR_NO_MORE_ITEMS (or anything else): done
        }
        out.push(String::from_utf16_lossy(&buf[..n as usize]));
    }
    out
}

#[cfg(windows)]
fn qword(key: HANDLE, sub: &str, value: &str) -> Option<u64> {
    let (s, v) = (wide(sub), wide(value));
    let mut data = 0u64;
    let mut cb = 8u32;
    let r = unsafe {
        RegGetValueW(
            key,
            s.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_QWORD,
            null_mut(),
            &mut data as *mut u64 as *mut c_void,
            &mut cb,
        )
    };
    (r == 0).then_some(data)
}

#[cfg(windows)]
fn active_app(root: HANDLE) -> Option<String> {
    let active =
        |k: HANDLE, sub: &str| consent_active(qword(k, sub, "LastUsedTimeStart"), qword(k, sub, "LastUsedTimeStop"));
    for name in subkeys(root) {
        if name == "NonPackaged" {
            let np = open_key(root, &name);
            if np == 0 {
                continue;
            }
            let hit = subkeys(np).into_iter().find(|n| active(np, n));
            unsafe { RegCloseKey(np) };
            if let Some(n) = hit {
                return Some(consent_app_name(&n));
            }
        } else if active(root, &name) {
            return Some(consent_app_name(&name));
        }
    }
    None
}

#[cfg(windows)]
/// Watches the consent store and posts `WM_APP_PRIVACY` when microphone / camera use changes.
pub fn spawn_privacy(hwnd: HANDLE, poll_secs: u32) -> Arc<Mutex<InUse>> {
    let shared = Arc::new(Mutex::new(InUse::default()));
    let out = shared.clone();
    let _ = std::thread::Builder::new().name("privacy".into()).stack_size(256 << 10).spawn(move || unsafe {
        let names = ["microphone", "webcam"];
        let mut keys: [HANDLE; 2] = [0; 2];
        // A watch is one-shot; re-arm a key only after its own event fired (re-arming a pending
        // watch would stack another wait operation).
        let mut armed = [false; 2];
        let events = [CreateEventW(null(), 0, 0, null()), CreateEventW(null(), 0, 0, null())];
        loop {
            for i in 0..2 {
                if keys[i] == 0 {
                    keys[i] = open_key(HKEY_CURRENT_USER, &format!("{CONSENT}{}", names[i]));
                }
                if keys[i] != 0 && !armed[i] {
                    // Armed before reading, so no change slips through.
                    let filter = REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET;
                    armed[i] = RegNotifyChangeKeyValue(keys[i], 1, filter, events[i], 1) == 0;
                }
            }
            let now = InUse { mic: active_app(keys[0]), cam: active_app(keys[1]) };
            {
                let mut g = out.lock().unwrap_or_else(|e| e.into_inner());
                if *g != now {
                    *g = now;
                    PostMessageW(hwnd, WM_APP_PRIVACY, 0, 0);
                }
            }
            // Missing keys (no app ever asked) or failed watches are retried once a minute.
            let wait = match poll_secs {
                0 if armed.contains(&false) => 60_000,
                0 => u32::MAX,
                n => n * 1000,
            };
            let r = WaitForMultipleObjects(2, events.as_ptr(), 0, wait);
            if (r as usize) < armed.len() {
                armed[r as usize] = false; // WAIT_OBJECT_0 + i: that watch completed
            }
        }
    });
    shared
}

// --------------------------------------------------------------- Bluetooth
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BtEvent {
    pub name: String,
    pub connected: bool,
}

#[cfg(windows)]
fn watch_bt(w: &DeviceWatcher, hwnd: HANDLE, out: &Arc<Mutex<Vec<BtEvent>>>) -> windows::core::Result<()> {
    // Devices already connected at start are reported as "Added" first: only announce changes
    // after the initial enumeration completed.
    let ready = Arc::new(AtomicBool::new(false));
    let names: Arc<Mutex<HashMap<String, String>>> = Arc::default();
    let publish = move |out: &Arc<Mutex<Vec<BtEvent>>>, name: String, connected: bool| {
        if name.trim().is_empty() {
            return;
        }
        out.lock().unwrap_or_else(|e| e.into_inner()).push(BtEvent { name, connected });
        unsafe { PostMessageW(hwnd, WM_APP_BT, 0, 0) };
    };
    {
        let (ready, names, out) = (ready.clone(), names.clone(), out.clone());
        w.Added(&TypedEventHandler::new(move |_, info: &Option<DeviceInformation>| {
            if let Some(i) = info {
                let (id, name) = (i.Id()?.to_string(), i.Name()?.to_string());
                names.lock().unwrap_or_else(|e| e.into_inner()).insert(id, name.clone());
                if ready.load(Ordering::Relaxed) {
                    publish(&out, name, true);
                }
            }
            Ok(())
        }))?;
    }
    {
        let (ready, names, out) = (ready.clone(), names.clone(), out.clone());
        w.Removed(&TypedEventHandler::new(move |_, upd: &Option<DeviceInformationUpdate>| {
            if let Some(u) = upd {
                let name = names.lock().unwrap_or_else(|e| e.into_inner()).remove(&u.Id()?.to_string());
                if let Some(name) = name.filter(|_| ready.load(Ordering::Relaxed)) {
                    publish(&out, name, false);
                }
            }
            Ok(())
        }))?;
    }
    // A watcher only raises Added / Removed when Updated is handled too.
    w.Updated(&TypedEventHandler::new(|_, _: &Option<DeviceInformationUpdate>| Ok(())))?;
    w.EnumerationCompleted(&TypedEventHandler::new(move |_, _: &Option<IInspectable>| {
        ready.store(true, Ordering::Relaxed);
        Ok(())
    }))?;
    w.Start()
}

#[cfg(windows)]
/// Posts `WM_APP_BT` and queues a `BtEvent` when a Bluetooth (classic or LE) device connects
/// or disconnects.
pub fn spawn_bluetooth(hwnd: HANDLE) -> Arc<Mutex<Vec<BtEvent>>> {
    let shared: Arc<Mutex<Vec<BtEvent>>> = Arc::default();
    let out = shared.clone();
    let _ = std::thread::Builder::new().name("bluetooth".into()).stack_size(256 << 10).spawn(move || {
        co_init();
        let selectors = [
            BluetoothDevice::GetDeviceSelectorFromConnectionStatus(BluetoothConnectionStatus::Connected),
            BluetoothLEDevice::GetDeviceSelectorFromConnectionStatus(BluetoothConnectionStatus::Connected),
        ];
        let mut watchers = Vec::new();
        for sel in selectors.into_iter().flatten() {
            // The selectors describe association endpoints; ask for that kind explicitly.
            let none = IIterable::<HSTRING>::try_from(Vec::<HSTRING>::new());
            let w = none.and_then(|props| {
                DeviceInformation::CreateWatcherWithKindAqsFilterAndAdditionalProperties(
                    &sel,
                    &props,
                    DeviceInformationKind::AssociationEndpoint,
                )
            });
            if let Ok(w) = w {
                if watch_bt(&w, hwnd, &out).is_ok() {
                    watchers.push(w);
                }
            }
        }
        if watchers.is_empty() {
            return; // no Bluetooth stack
        }
        loop {
            std::thread::park(); // keeps the watchers alive; their events run on the thread pool
        }
    });
    shared
}

// --------------------------------------------------------------- downloads
/// The folder watched for partial downloads: `downloads_dir` from the config, else the user's
/// Downloads folder.
pub fn downloads_dir(configured: &str) -> Option<PathBuf> {
    if !configured.is_empty() {
        return Some(PathBuf::from(configured));
    }
    crate::config::user_dir("Downloads")
}

/// Partial downloads in `dir` with their current size. The size comes from opening each file:
/// directory listings report it lazily while a browser is still writing.
pub fn scan_downloads(dir: &Path) -> Vec<Part> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let file = e.file_name();
        let Some(name) = file.to_str().and_then(part_name) else { continue };
        if let Ok(m) = std::fs::metadata(e.path()) {
            out.push(Part { name: name.to_string(), size: m.len() });
        }
    }
    out
}

#[cfg(windows)]
/// Posts `WM_APP_DOWNLOAD` when files are created, renamed or resized in `dir`. The thread sleeps
/// in the kernel between changes; a burst is collapsed to one message per second.
pub fn spawn_downloads(hwnd: HANDLE, dir: PathBuf) {
    let _ = std::thread::Builder::new().name("downloads".into()).stack_size(256 << 10).spawn(move || unsafe {
        let Some(path) = dir.to_str() else { return };
        let w = wide(path);
        let h = FindFirstChangeNotificationW(w.as_ptr(), 0, FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_SIZE);
        if h == 0 || h == -1 {
            return; // folder missing
        }
        // WAIT_OBJECT_0 is 0; anything else (failure) ends the watch.
        while WaitForSingleObject(h, INFINITE) == 0 {
            PostMessageW(hwnd, WM_APP_DOWNLOAD, 0, 0);
            // Re-arm first, then sleep: changes during the pause keep the handle signalled.
            FindNextChangeNotification(h);
            std::thread::sleep(Duration::from_secs(1));
        }
        FindCloseChangeNotification(h);
    });
}

// -------------------------------------------------------------------- Wi-Fi
#[cfg(windows)]
fn read_link() -> Link {
    let Ok(profile) = NetworkInformation::GetInternetConnectionProfile() else { return Link::Down };
    if !profile.IsWlanConnectionProfile().unwrap_or(false) {
        return Link::Other;
    }
    let ssid = profile
        .WlanConnectionProfileDetails()
        .and_then(|d| d.GetConnectedSsid())
        .map(|s| s.to_string())
        .unwrap_or_default();
    if ssid.is_empty() {
        return Link::Other;
    }
    let bps = profile.NetworkAdapter().and_then(|a| a.OutboundMaxBitsPerSecond()).unwrap_or(0);
    Link::Wifi { ssid, mbps: (bps / 1_000_000).min(u32::MAX as u64) as u32 }
}

#[cfg(windows)]
/// Keeps the default connection's state current and posts `WM_APP_WIFI` when Windows reports a
/// network status change. The event runs on the thread pool; this thread only keeps the
/// registration alive.
pub fn spawn_wifi(hwnd: HANDLE) -> Arc<Mutex<Link>> {
    let shared = Arc::new(Mutex::new(Link::Down));
    let out = shared.clone();
    let _ = std::thread::Builder::new().name("wifi".into()).stack_size(256 << 10).spawn(move || {
        co_init();
        let publish = move || {
            *out.lock().unwrap_or_else(|e| e.into_inner()) = read_link();
            unsafe { PostMessageW(hwnd, WM_APP_WIFI, 0, 0) };
        };
        let handler = NetworkStatusChangedEventHandler::new({
            let publish = publish.clone();
            move |_| {
                publish();
                Ok(())
            }
        });
        if NetworkInformation::NetworkStatusChanged(&handler).is_err() {
            return;
        }
        publish(); // initial state, announced to nobody
        loop {
            std::thread::park();
        }
    });
    shared
}

#[cfg(target_os = "linux")]
#[path = "linux/devices.rs"]
mod os;
#[cfg(target_os = "linux")]
pub use os::{spawn_bluetooth, spawn_downloads, spawn_location, spawn_power, spawn_privacy, spawn_volume, spawn_wifi};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_names() {
        assert_eq!(consent_app_name("C:#Program Files#Zoom#bin#Zoom.exe"), "Zoom");
        assert_eq!(consent_app_name("C:#Users#me#AppData#Local#Discord#app-1.0#Discord.EXE"), "Discord");
        assert_eq!(consent_app_name("Microsoft.WindowsCamera_8wekyb3d8bbwe"), "WindowsCamera");
    }

    #[test]
    fn consent_in_use_rules() {
        use crate::activity::consent_active;
        assert!(consent_active(Some(133_000_000_000_000_000), Some(0)));
    }
}
