# Notch Island

> A modified version of [DynamicWinNotch](https://github.com/Sala-Lander/DynamicWinNotch) by [Sala-Lander](https://github.com/Sala-Lander), used under the MIT License. See [Credits and license](#credits-and-license) for what changed.

A dynamic-island overlay for the top edge of the screen, on Windows and Linux. A matte-black pill sits at the top centre of the screen, showing the date and time. Hover over it, or click it, and it springs open into a small control surface with tabs.

Native overlay window (Win32 layered window; Wayland layer surface or X11 on Linux) with `tiny-skia` software rendering. No webview, no GPU framework. The sections below describe Windows; [Linux](#linux) lists what differs there.




https://github.com/user-attachments/assets/e703c9b2-f169-4288-8696-7e823f756f38




## Features

| Tab | What it does |
|---|---|
| **Media** | Whatever is playing in any app: cover art, title, artist, seek bar, previous / play-pause / next. |
| **Clipboard** | History of text, links, colours, files and images, with a search box. Click to copy back, right-click to pin, middle-click to delete. |
| **System** | CPU, GPU, memory and battery gauges, charge state and live network speed. |
| **Timer** | Countdown, stopwatch and reminders (up to 5 pending at once). |
| **Tasks** | Checklist with due times, for example `call Anna due 17:00`. Peeks before a task is due and when it is due. |
| **Agenda** | Upcoming events from Google Calendar, an `.ics` file or a webcal address, with today's weather. Includes a month planner. |
| **Shelf** | Files dropped on the notch, dragged out again into other apps. On the right: Nearby devices (LocalSend). |
| **Settings** | Every option, in six categories. Changes apply immediately and are saved to `config.ini`. |

## Build

### Windows

**Install:** download `notch-island-<version>-windows-x64-setup.exe` from the [latest release](https://github.com/santbohara/SmartNotch/releases/latest) and run it. It installs for your user only (no administrator prompt) to `%LOCALAPPDATA%\Programs\Notch Island`, adds a Start menu entry, and by default starts Notch Island every time you sign in. Untick that on the options page, or switch **Start with Windows** off later in Settings or the tray menu. Remove it under Settings > Apps; the uninstaller asks whether to keep your settings (`%APPDATA%\NotchIsland`). The setup program is not code-signed, so SmartScreen may show "Windows protected your PC": choose **More info**, then **Run anyway**.

The portable `notch-island.exe` needs no install, but "Start with Windows" then remembers the folder it was started from, so move it first and switch the option on afterwards. The installer's script is [packaging/windows/notch-island.iss](packaging/windows/notch-island.iss) (Inno Setup 6).

**Build:**

Requirements: Windows 10 1809+ or Windows 11, Rust 1.75+ (stable), MSVC build tools.

```
cargo build --release
```

- `BUILD.bat` builds `x86_64-pc-windows-msvc` and puts `notch-island.exe` next to itself (quit a running copy first). It also works from a `\\wsl.localhost` or network folder, building in `%LOCALAPPDATA%\notch-island-target`.
- `cargo build --release --target x86_64-pc-windows-gnu` also works and needs a mingw-w64 `gcc` on `PATH`.

The result is `target\release\notch-island.exe`, one self-contained file. Fonts are read from `C:\Windows\Fonts`.

GitHub Actions ([.github/workflows/release.yml](.github/workflows/release.yml)) builds both systems on every pull request. Pushing a `v*` tag attaches the Windows setup program and portable `.exe` and the Linux `.deb`, `.rpm`, AppImage and archive to that tag's release, creating a draft if there is none. On Windows the workflow also installs and uninstalls the setup program once to check it.

`cargo test` runs the unit tests of the pure modules.

**Bundled Google client:** set `NOTCH_GOOGLE_CLIENT_ID` and `NOTCH_GOOGLE_CLIENT_SECRET` before `cargo build`. Builds made with them offer one-click sign-in; builds without them need the manual steps below.

## Linux

### Install

Download a package from the [latest release](https://github.com/santbohara/SmartNotch/releases/latest) (x86_64, glibc 2.35 or newer):

```
sudo apt install ./notch-island_*_amd64.deb      # Debian, Ubuntu
sudo dnf install ./notch-island-*.x86_64.rpm     # Fedora
chmod +x notch-island-*.AppImage                 # anywhere else: then run the file
```

The AppImage adds no menu entry, so expect no global shortcuts with it.

Or build from source, which needs Rust 1.89+ and `gcc`:

```
./install.sh
```

This builds the app and installs it for your user: `~/.local/bin/notch-island`, a menu entry and an icon. `./install.sh --uninstall` removes it. Install it this way at least once even if you run your own builds: the desktop only grants global shortcuts to an application it has a menu entry for.

At run time it uses what desktop distributions already have:

| Needed for | Package / command |
|---|---|
| Keyboard input | `libxkbcommon` |
| Fonts | `fontconfig` (`fc-match`); Noto fonts look best |
| Volume and microphone | `pactl` (PipeWire or PulseAudio) |
| Sounds | `pw-play`, `paplay` or `aplay` |
| Spoken clock chime | Piper (most natural, `./install-voice.sh`), `flite` or `espeak-ng`; without them the chime is a tone |
| Shortcuts and paste on Wayland | `xdg-desktop-portal` with the KDE or GNOME backend |
| Paste on Sway and similar | `wtype` |

### Desktops

| Desktop | Window system used | Notes |
|---|---|---|
| KDE Plasma (Wayland) | layer-shell | Everything. The first time you use a shortcut or paste, Plasma asks for permission. |
| Sway, Hyprland, other wlroots | layer-shell | Bind the shortcuts yourself (below). |
| Any X11 session | X11 | Everything except what the desktop does not offer. |
| GNOME (Wayland) | XWayland | **Not tested.** The window list only shows XWayland programs, the tray icon needs the AppIndicator extension, and typing into the island depends on GNOME granting an XWayland keyboard grab. |

`NOTCH_BACKEND=x11` or `wayland` forces one window system.

### Command line

`notch-island --toggle`, `--launcher`, `--settings` and `--quit` talk to the running copy. Where the desktop has no global-shortcut service, bind them in its own settings, for example in Sway:

```
bindsym Ctrl+Alt+n exec notch-island --toggle
bindsym Ctrl+Alt+space exec notch-island --launcher
```

### Where things are

- Settings: `~/.config/NotchIsland/config.ini` (wherever this file says `%APPDATA%\NotchIsland`).
- Received files: `~/Downloads/Notch Island`.

### How features map

| Feature | Linux source |
|---|---|
| Media | MPRIS |
| Notifications | the session bus (off by default, as on Windows) |
| Bluetooth, Wi-Fi | BlueZ, NetworkManager |
| Camera in use | programs holding `/dev/video*`; apps going through PipeWire show as "An application" |
| Location | GeoClue |
| Launcher apps and files | `.desktop` files; Baloo or `locate` plus a folder scan |
| Window list | KWin, wlroots foreign-toplevel, or EWMH on X11 |

### Linux limitations

- No FPS or frame-time readouts in the game bar (shown as "n/a").
- Lock-key peeks need keyboard lights in `/sys/class/leds`.
- On Sway and Hyprland the window list has no window positions, so **Maximized** visibility only reacts to maximized windows.
- Brightness peeks work on laptop panels only.

## First run

Text size starts at 140 %; change it under Settings > **Look & feel** > **Text size** (60 to 150 %).

On first start the island opens a short setup: island and text size, weather location, Google Calendar and notice choices. Every step can be skipped. Run it again from the tray menu (**Run setup**).

- **Location:** "Use my location" reads this PC's position. Windows must allow desktop apps to use location.
- **Google Calendar:** see the next section.

## Google Calendar

Without a bundled client, create one once (free, no billing needed):

1. Open <https://console.cloud.google.com/> and create a project.
2. APIs & Services > Library: enable **Google Calendar API**.
3. APIs & Services > OAuth consent screen: choose External, fill in the app name and your e-mail, and add yourself as a test user. Publish the consent screen so Google does not ask for re-approval every 7 days.
4. APIs & Services > Credentials > Create credentials > OAuth client ID > **Desktop app**.
5. Paste the client ID and client secret in the setup (or in `config.ini`), then click **Sign in with Google**.

The refresh token is stored in `google.txt` next to `config.ini`. Delete that file to sign out.

Settings > **Data** > **Which calendars** lists every calendar of the account (own, shared or family). Switch on the ones to show. The last one cannot be switched off. Events are read from 35 days back to 100 days ahead.

## Using it

- **Hover** or **click** the pill to expand. Move away to collapse.
- **Visibility** (Settings > **Look & feel**): **On top** (default), **Auto-hide** (hidden until you rest the pointer on the screen edge), **Maximized** (hidden while a window on that display is maximized) or **Behind** (other windows cover it). Peeks still slide in with Auto-hide and Maximized; with Behind they stay under your windows. The hotkey and the tray icon open the island in every mode.
- **Date and time** show on the collapsed pill (Settings > **Look & feel** > **Date & time on island**; 12 or 24 hour follows **Clock**).
- **More than one monitor:** Settings > **Look & feel** > **Show on display**, or the tray menu: **Main**, a display number, or **All**. With **All** every display shows the pill and the one your pointer is on opens. A full-screen app only hides the island on its own display.
- **Pin** with the thumbtack, the tray icon (left-click) or **Ctrl+Alt+N**.
- **Tray menu** (right-click): pin, settings, setup, start with Windows, reload or open config, open sounds folder, quit.
- **Wheel** over the tab strip switches tabs.
- **Peeks** briefly widen the pill for track changes, new clipboard items, timers and reminders, battery events, notifications, volume and brightness, Caps Lock and Num Lock, Bluetooth, microphone or camera use, downloads, Wi-Fi and agenda events. A green or orange dot stays visible while the camera or microphone is in use.
- **Do not disturb** (`dnd` = `off`, `on` or `games`) mutes the non-urgent peeks. Volume, brightness, lock keys, timers and battery stay on.
- **Full-screen apps:** the island hides, or with `fullscreen_mode = gamebar` it becomes a small click-through bar showing the readouts you choose (FPS, 1 % and 0.1 % lows, frame time, CPU, GPU, RAM, ping, network).

## Launcher

**Ctrl+Alt+Space** (`launcher_hotkey`) opens a search panel. Up / Down / Tab move, **Enter** runs, **Esc** closes.

Sections, in order: **Calculator**, **Apps**, **Files**, **Web**, **Clipboard**. Empty sections are hidden. With an empty query it shows recent apps and files, open windows and the clipboard.

- **Calculator:** `2*(3+4)`, `sqrt(16)+1`. **Conversions:** `5 km in miles`, `72 f to c`, `20 usd in eur`. Currency rates are ECB daily rates, cached for 24 hours.
- **Web:** "Search Google for ...", open an address, or use a prefix: `yt`, `maps`, `wiki`, `gh`.
- **Files:** Windows Search index, with a folder scan as fallback. **Tab** on a file row shows Show in folder, Copy path and Open with.
- **Emoji:** `:fire`. **Windows:** `win chrome` lists and switches open windows.
- **Notes, tasks, reminders** (start with `>`): `> note buy milk`, `> task call Anna due 17:00`, `> remind 15m stretch`.
- **Commands** (start with `>`): `timer 5m`, `stopwatch`, `settings`, `lock`, `sleep`, `restart`, `shut down`, `task manager`, `reload config`, `quit`, and more. A bare `>` lists them all.
- **Send:** `send <device> <file>` sends a shelf file to a nearby device.
- **Your shortcuts:** `cmd.name = Label | target` lines in `config.ini` (Shortcuts section).

## Agenda

Set the source in Settings or `config.ini`:

- `agenda_source = google`, after signing in, or a path to an `.ics` file, or an https / webcal address.
- Weather needs `weather_lat` and `weather_lon` (Open-Meteo, no account).

Supported repetition: DAILY and WEEKLY (interval, count, until, exceptions, BYDAY). Other rules show their first event only. A peek appears `agenda_lead_min` minutes before an event. The weather peeks once a day.

Settings: **Agenda range** (7 to 60 days), **Clock** (12 or 24 hour), **Week starts on** (Monday or Sunday). **Month** in the header opens the planner. Click a day to see its events; click the panel to open the full day.

## Shelf

Drag files or folders towards the notch. The Shelf tab opens with a drop area; release to add. Drag a tile out into another app to use it. The shelf only ever **copies** out and never moves or deletes your originals.

- **Keeps** (`shelf_mode`): `links` (path only) or `copies` (private copy, files up to 512 MB).
- **Clears** (`shelf_expire`): `never`, `1h`, `1d` or `quit`.
- Up to 24 items. The list survives a restart (`shelf.txt`).
- **Click** a tile to open it, **x** or middle-click to remove it.

## Nearby (LocalSend)

The right side of the Shelf tab lists phones and computers running [LocalSend](https://localsend.org) on the same Wi-Fi. Drop shelf tiles or dragged files on a device row to send them. Nothing leaves the local network, and no account is needed.

**Receiving** is off by default. Turn on **Settings > Data > Accept incoming files** (`nearby_receive`). Each incoming transfer shows the sender, file count and size, with **Accept** or **Decline**. Nothing is written before Accept.

- Received files go to `Downloads\Notch Island` (`nearby_folder`), one folder per transfer.
- **PIN** (`nearby_pin`): senders must type this PIN first. Empty means open to the local network.
- Encryption: HTTPS (LocalSend default) and plain HTTP are both accepted. The app keeps its own certificate in `%APPDATA%\NotchIsland`.

## Sounds

Settings > **Sounds**: master switch, volume, sound pack (`soft`, `glass`, `retro`), UI sounds, event sounds, timer alarm tone and repeat. At volume 0 (**Muted**) everything is silent, the timer alarm included.

**Clock chime** (off by default): announces the time every 15 or 30 minutes, or every 1, 3, 6 or 12 hours, counted from midnight. It speaks the time, plays a tone, or both, counting hours to 12 or 24 (**Chime hours**) with a female or male voice (**Chime voice**), for example "It's four o'clock, twenty five minutes". The voice is the system's own and works offline: Windows' built-in voice, or Piper, `flite` or `espeak-ng` on Linux. For the most natural voice on Linux run `./install-voice.sh` (add `male`, or `female male` for both); it downloads about 90 MB into `~/.local/share/NotchIsland/piper`, and `./install-voice.sh --uninstall` removes it. It speaks English. It is silent during the quiet hours (22:00 to 07:00 unless changed), during Do not disturb and while an alarm rings. A chime missed while the computer was asleep is skipped. **Play chime now** plays it at once, also in the quiet hours. If a chime cannot be heard (muted, no voice, playback failed), the island says so once, and **Play** shows the reason in its row. Keys: `chime`, `chime_style`, `chime_24h`, `chime_voice`, `chime_quiet_from`, `chime_quiet_until`.

**Own sounds:** place a `.wav` file named `tick`, `open`, `close`, `notify`, `power`, `copy`, `bluetooth`, `alarm`, `reminder`, `shelf` or `chime` in `%APPDATA%\NotchIsland\sounds`. The file replaces the built-in sound. Format: 8 or 16-bit PCM, mono or stereo, up to 4 MB.

## Configuration

Use the Settings tab. Changes are written to `%APPDATA%\NotchIsland\config.ini` with comments. Hand edits work too: tray > **Reload config**. Missing keys use their defaults.

| Group | Main keys |
|---|---|
| Look | `style` (`notch`, `island`), `display` (`main`, `1`, `2`, ..., `all`), `visibility` (`top`, `autohide`, `maximized`, `behind`), `idle_clock`, `accent` (`auto` or `#RRGGBB`), `ui_scale`, `text_scale`, `album_art`, `equalizer` |
| Behaviour | `expand_on`, `hover_delay_ms`, `collapse_delay_ms`, `start_tab` (`media`, `clipboard`, `system`, `timer`, `tasks`, `agenda`, `shelf`, `settings`), `hotkey`, `launcher_hotkey`, `fps_cap` |
| Peeks | `auto_peek`, `power_alerts`, `notifications`, `volume_peek`, `brightness_peek`, `lock_peek`, `bt_peek`, `download_peek`, `wifi_peek`, `shelf_peek` |
| Focus | `dnd`, `hide_fullscreen`, `fullscreen_mode` (`hide`, `gamebar`), `gamebar_items`, `ping_host` |
| Data | `history_size`, `clip_images`, `image_budget_mb`, `privacy_filter`, `net_speed`, `downloads_dir` |
| Agenda | `agenda_source`, `agenda_days`, `agenda_lead_min`, `weather_lat`, `weather_lon`, `week_start`, `clock_24h`, `google_calendars` |
| Nearby | `nearby_receive`, `nearby_folder`, `nearby_pin` |

## Resources

- **Idle:** when collapsed with nothing playing, the app does nothing. Hover is detected with raw mouse input, and the only timer is a 4-second housekeeping tick.
- **Rendering:** frames are drawn only while something animates.
- **Clipboard:** kept in RAM only, never written to disk. Items flagged by password managers are skipped. Copied images are compressed and thumbnailed, and the oldest unpinned ones are dropped once `image_budget_mb` is exceeded.
- **Timer:** one wake-up per second, only while it runs.

## Layout

```
src/main.rs       message loop and vsync pacing
src/app.rs        state machine: hover, click, pin, springs, workers
src/ui.rs         all drawing
src/layout.rs     geometry and hit testing (pure)
src/display.rs    which monitor(s) the island is on (pure)
src/settings.rs   settings as data (pure)
src/launcher.rs   launcher parsing, scoring and commands (pure)
src/agenda.rs     .ics reader, repetition, alerts (pure)
src/google.rs     Google OAuth and Calendar parsing (pure)
src/shelf.rs      shelf items and persistence (pure)
src/nearby.rs     LocalSend v2 send and receive
src/config.rs     config.ini reader and writer (pure)
src/win.rs        window, tray, drag and drop, counters (Windows)
src/linux/        the Linux side: Wayland, X11, D-Bus services, tray
src/fetch.rs      weather, calendar, rates and nearby fetches (both systems)
src/devices.rs    volume, microphone, camera, Bluetooth, downloads, Wi-Fi
src/media.rs      media session and cover art
src/clip.rs       clipboard worker
src/sys.rs        CPU, GPU, RAM, network and battery sampling
src/sound.rs      generated tones and WAV overrides
src/chime.rs      when the clock chime is due and what it says (pure)
src/speech.rs     text to speech with the system's voice
```

## Limitations

For Linux see [Linux limitations](#linux-limitations).

- With **All** displays, one island is open at a time: the others show the collapsed pill.
- The launcher lists Start Menu shortcuts only, not Store apps.
- File search needs Windows Search running and the folder indexed.
- Not code-signed, so SmartScreen may warn on first run.
- Notification peeks need access in Settings > Privacy & security > Notifications.
- Brightness peeks work on laptop panels only.
- Game-bar FPS needs administrator rights or membership of *Performance Log Users*.
- Clicking a file row in the launcher copies its path, not the file.

## Credits and license

Notch Island was created by [Sala-Lander](https://github.com/Sala-Lander). The original project is [Sala-Lander/DynamicWinNotch](https://github.com/Sala-Lander/DynamicWinNotch), and its commit history is kept in this repository.

Added here:

- Date and time on the collapsed pill.
- More than one monitor: pick a display, or show the pill on all of them.
- A **Visibility** setting: on top, auto-hide, hide while a window is maximized, or behind other windows.
- `BUILD.bat` also works from a WSL or network folder and puts the exe next to itself.
- Linux support.

Released under the [MIT License](LICENSE), Copyright (c) 2026 Sala-Lander. The website in `docs/` belongs to the original project, and its download links point to the original releases.
