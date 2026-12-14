//! The few Win32 names the shared code uses, with the same values, over the Linux event loop.
//! Virtual-key codes stay the app's internal key identifiers on both platforms.
#![allow(non_snake_case, dead_code, clippy::upper_case_acronyms)]

/// A window (here: a backend surface id) or another opaque handle.
pub type HANDLE = isize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

pub const WM_APP: u32 = 0x8000;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_HOTKEY: u32 = 0x0312;

pub const VK_BACK: usize = 0x08;
pub const VK_TAB: usize = 0x09;
pub const VK_RETURN: usize = 0x0D;
pub const VK_ESCAPE: usize = 0x1B;
pub const VK_PRIOR: usize = 0x21;
pub const VK_NEXT: usize = 0x22;
pub const VK_END: usize = 0x23;
pub const VK_HOME: usize = 0x24;
pub const VK_LEFT: usize = 0x25;
pub const VK_UP: usize = 0x26;
pub const VK_RIGHT: usize = 0x27;
pub const VK_DOWN: usize = 0x28;
pub const VK_DELETE: usize = 0x2E;
pub const VK_CAPITAL: u16 = 0x14;
pub const VK_NUMLOCK: u16 = 0x90;

pub unsafe fn PostMessageW(_hwnd: HANDLE, msg: u32, wp: usize, lp: isize) -> i32 {
    crate::linux::post(msg, wp, lp);
    1
}

pub unsafe fn PostQuitMessage(_code: i32) {
    crate::linux::quit();
}

/// The pointer in the app's screen coordinates, when it is over one of the app's windows (Wayland
/// does not tell applications where it is otherwise); far off screen else.
pub fn cursor_pos() -> (i32, i32) {
    crate::linux::backend::pointer()
}
