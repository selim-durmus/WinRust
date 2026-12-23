//! Win+D without Explorer: minimize every app window, press again to bring the same windows back.
//! Used by reshell (keyboard hook), rs-shell (when it is the shell) and topbar (elevated: it does the work for all three).
use std::sync::Mutex;
use windows_sys::{
    core::BOOL,
    Win32::{Foundation::{HWND, LPARAM, RECT}, Graphics::Dwm::DwmGetWindowAttribute, UI::WindowsAndMessaging::*},
};

static HIDDEN: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// The message that asks the bar to do it ([`toggle_here`]). The bar lets it in from normal-rights programs.
pub fn toggle_msg() -> u32 {
    let n: Vec<u16> = "WinRustShowDesktop\0".encode_utf16().collect();
    unsafe { RegisterWindowMessageW(n.as_ptr()) }
}

/// Win+D pressed. The bar does it when it runs: Windows refuses to let a normal-rights program minimize the windows of an
/// elevated one (access denied; games marked "run as administrator"), and one list serves every caller. Else we do it here.
pub fn toggle() {
    let cls: Vec<u16> = "topbar\0".encode_utf16().collect();
    unsafe {
        let bar = FindWindowW(cls.as_ptr(), std::ptr::null());
        if bar.is_null() || PostMessageW(bar, toggle_msg(), 0, 0) == 0 {
            toggle_here();
        }
    }
}

/// Anything open on screen means "minimize": after a window was brought back by hand the old list must not turn the next
/// press into a silent "restore".
pub fn toggle_here() {
    let mut hid = HIDDEN.lock().unwrap();
    unsafe {
        let mut v: Vec<isize> = vec![];
        EnumWindows(Some(collect), &mut v as *mut _ as LPARAM);
        if !v.is_empty() {
            v.iter().for_each(|&h| { ShowWindow(h as HWND, SW_MINIMIZE); });
            *hid = v;
        } else {
            // the list is front to back: from the back, so the window that was in front ends up there again
            hid.iter().rev().for_each(|&h| { if IsWindow(h as HWND) != 0 { ShowWindow(h as HWND, SW_RESTORE); } });
            hid.clear();
        }
    }
}

unsafe extern "system" fn collect(h: HWND, lp: LPARAM) -> BOOL {
    unsafe {
        let mut cloaked = 0u32; // DWMWA_CLOAKED: UWP ghosts that are "visible" but not on screen
        DwmGetWindowAttribute(h, 14, &mut cloaked as *mut _ as _, 4);
        let tool = GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0; // topbar, desktop, tray hosts
        if IsWindowVisible(h) != 0 && IsIconic(h) == 0 && !tool && cloaked == 0 && GetWindow(h, GW_OWNER).is_null() && titled_or_app(h) && !is_desktop(h) {
            (*(lp as *mut Vec<isize>)).push(h as isize);
        }
        1
    }
}

/// Has a title, or is an app's window without one: some games (Wartales) never name theirs, and Windows' own taskbar and
/// Alt+Tab show those too.
pub fn titled_or_app(h: HWND) -> bool {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        GetWindowTextLengthW(h) > 0 || (GetWindowRect(h, &mut r) != 0 && untitled_app(GetWindowLongW(h, GWL_EXSTYLE) as u32, IsIconic(h) != 0, r.right - r.left, r.bottom - r.top))
    }
}

/// An untitled window counts when it asks for a taskbar button itself, or can be used like a window: not a helper of a
/// few pixels, a click-through overlay or one that never takes the focus.
fn untitled_app(ex: u32, minimized: bool, w: i32, h: i32) -> bool {
    ex & WS_EX_APPWINDOW != 0 || (ex & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT) == 0 && (minimized || (w >= 100 && h >= 100)))
}

/// The desktop itself (Explorer's, or the rust-explorer one, which also registers as "Progman") must never be minimized.
fn is_desktop(h: HWND) -> bool {
    let mut cls = [0u16; 32];
    let n = unsafe { GetClassNameW(h, cls.as_mut_ptr(), cls.len() as i32) } as usize;
    is_desktop_class(&String::from_utf16_lossy(&cls[..n]))
}

fn is_desktop_class(c: &str) -> bool {
    matches!(c, "Progman" | "WorkerW")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untitled_windows() {
        assert!(untitled_app(WS_EX_APPWINDOW, false, 2560, 1440)); // Wartales
        assert!(untitled_app(0, false, 1280, 720));
        assert!(untitled_app(0, true, 0, 0)); // minimized: its size says nothing
        assert!(!untitled_app(0, false, 4, 4)); // message helpers
        assert!(!untitled_app(WS_EX_TOOLWINDOW, false, 2560, 1440));
        assert!(!untitled_app(WS_EX_TRANSPARENT | WS_EX_LAYERED, false, 2560, 1440)); // overlays
        assert!(!untitled_app(WS_EX_NOACTIVATE, false, 2560, 1440));
    }

    #[test]
    fn desktop_classes() {
        assert!(super::is_desktop_class("Progman"));
        assert!(!super::is_desktop_class("Notepad"));
    }
}
