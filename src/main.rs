//! Notch Island: a dynamic-island style overlay for the top edge of a monitor (or all of them).
//!
//! A native overlay window (Win32 layered window; Wayland layer surface or X11 window on Linux)
//! + tiny-skia software rendering: no webview, no GPU framework. See README.md for the design notes.

#![cfg_attr(not(test), windows_subsystem = "windows")]

// Some shared helpers only have a caller on Windows.
#![cfg_attr(not(windows), allow(dead_code))]

mod activity;
mod agenda;
mod google;
mod json;
mod app;
mod caret;
mod chime;
mod clip;
mod config;
mod convert;
mod emoji;
mod fetch;
#[cfg(devconsole)]
mod demo; // demo
mod detect;
mod devices;
mod display;
#[cfg_attr(target_os = "linux", path = "linux/ffi.rs")]
mod ffi;
mod fps;
mod gfx;
mod history;
mod launcher;
mod layout;
mod media;
mod nearby;
mod notify;
mod ping;
mod power;
mod settings;
mod setup;
mod shelf;
mod sound;
mod speech;
mod spring;
mod sys;
mod tasks;
mod timer;
mod ui;
mod usage;
mod util;
mod walk;
mod weather;
#[cfg_attr(target_os = "linux", path = "linux/win.rs")]
mod win;
#[cfg(target_os = "linux")]
mod linux;

use app::{App, Next};
#[cfg(windows)]
use ffi::{DispatchMessageW, DwmFlush, GetMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WM_QUIT};
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
/// Block until the next vsync (DWM composition tick). If DWM cannot pace us (remote session,
/// composition off) the call returns immediately, so fall back to a short sleep.
fn wait_vsync() {
    let t = Instant::now();
    unsafe { DwmFlush() };
    if t.elapsed() < Duration::from_millis(2) {
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[cfg(windows)]
fn main() {
    if win::already_running() {
        return;
    }
    win::set_dpi_aware();
    config::ensure_template();
    let Some(mut app) = App::new(config::load()) else {
        return;
    };

    let mut msg = MSG::default();
    'main: loop {
        // 1. Drain every pending OS message (they only fill the event queue).
        unsafe {
            while PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    break 'main;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // 2. Advance the application and see what it wants next.
        match app.update() {
            Next::Frame => wait_vsync(),
            Next::At(d) => {
                app.arm_timer(d);
                if !block_for_message(&mut msg) {
                    break 'main;
                }
            }
            Next::Idle => {
                app.disarm_timer();
                if !block_for_message(&mut msg) {
                    break 'main;
                }
            }
        }
    }
    app.shutdown();
}

#[cfg(windows)]
/// Sleep until the next message (input, worker wake-up or the armed timer) and dispatch it.
/// Returns false on WM_QUIT / error.
fn block_for_message(msg: &mut MSG) -> bool {
    unsafe {
        let r = GetMessageW(msg, 0, 0, 0);
        if r <= 0 {
            return false;
        }
        TranslateMessage(msg);
        DispatchMessageW(msg);
    }
    true
}

/// `notch-island [--toggle | --launcher | --settings | --quit]`: with a command, ask the running
/// copy to do it (for compositor key bindings); without one, start the app.
#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(listener) = linux::single_instance(&args) else { return };
    linux::init();
    config::ensure_template();
    let Some(mut app) = App::new(config::load()) else {
        eprintln!("notch-island: no usable Wayland or X11 display");
        return;
    };
    linux::serve_commands(listener);
    for arg in &args {
        linux::run_command(arg);
    }
    loop {
        // 1. Drain every pending window-system event and posted message into the event queue.
        win::pump();
        if linux::quit_requested() {
            break;
        }
        // 2. Advance the application and see what it wants next.
        match app.update() {
            Next::Frame => linux::wait_frame(),
            Next::At(d) => linux::wait(Some(d)),
            Next::Idle => linux::wait(None),
        }
    }
    app.shutdown();
}
