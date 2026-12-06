//! Checks rx-dialog the way programs meet it, after it is registered for the user:
//!   probe com     CoCreateInstance(CLSID_FileOpenDialog / CLSID_FileSaveDialog): whose object comes back
//!   probe legacy  the old GetOpenFileNameW, closed after 2 s by itself: does it still work, and through what
//! Set RX_DIALOG_SCRIPT to a script (e.g. "key esc") so no window waits for a person.
use std::{ffi::c_void, ptr};
use windows::{Win32::{Foundation::*, System::{Com::*, LibraryLoader::*}, UI::{Controls::Dialogs::*, Shell::*, WindowsAndMessaging::*}}, core::*};

fn module_of(p: *const c_void) -> String {
    let mut m = HMODULE::default();
    unsafe {
        if GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, PCWSTR(p as *const u16), &mut m).is_err() { return "?".into(); }
        let mut b = [0u16; 512];
        let n = GetModuleFileNameW(Some(m), &mut b) as usize;
        String::from_utf16_lossy(&b[..n])
    }
}

fn main() {
    unsafe { let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED); }
    match std::env::args().nth(1).as_deref() {
        Some("com") => {
            for (name, clsid) in [("open", FileOpenDialog), ("save", FileSaveDialog)] {
                let d: Result<IFileDialog> = unsafe { CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER) };
                match d {
                    Ok(d) => {
                        let vt = unsafe { *(d.as_raw() as *const *const c_void) };
                        println!("{name}: {}", module_of(vt));
                    }
                    Err(e) => println!("{name}: error {e}"),
                }
            }
        }
        Some("legacy") => {
            // a watcher closes Windows' dialog if one comes up (this thread is inside GetOpenFileNameW)
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(2));
                unsafe {
                    let _ = EnumWindows(Some(close_ours), LPARAM(0));
                }
            });
            let mut file = [0u16; 1024];
            let mut ofn = OPENFILENAMEW { lStructSize: size_of::<OPENFILENAMEW>() as u32, lpstrFile: PWSTR(file.as_mut_ptr()), nMaxFile: file.len() as u32, Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST, ..Default::default() };
            let ok = unsafe { GetOpenFileNameW(&mut ofn) }.as_bool();
            let ext = unsafe { CommDlgExtendedError() };
            let loaded = unsafe { GetModuleHandleW(w!("rx_dialog.dll")) }.is_ok();
            println!("legacy: returned {ok}, error {:?}, rx_dialog loaded {loaded}, file {:?}", ext, String::from_utf16_lossy(&file[..file.iter().position(|&c| c == 0).unwrap_or(0)]));
        }
        _ => println!("probe com | legacy"),
    }
    let _ = ptr::null::<u8>();
}

unsafe extern "system" fn close_ours(h: HWND, _: LPARAM) -> BOOL {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid == std::process::id() && IsWindowVisible(h).as_bool() {
            println!("legacy: Windows' dialog was on screen: closing it");
            let _ = PostMessageW(Some(h), WM_COMMAND, WPARAM(2), LPARAM(0)); // IDCANCEL
        }
    }
    TRUE
}
