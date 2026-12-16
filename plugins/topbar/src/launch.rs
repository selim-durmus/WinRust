//! Starting a program in its own folder. explorer.exe, which the bar hands launches to so they get the user's normal
//! token, starts a bare exe in System32, and a program that runs as administrator (an exe or shortcut marked "run as
//! administrator", as game installers often leave them, or one whose manifest asks for it) in System32 even from a
//! shortcut with a "Start in" folder. Many such programs find none of their files there and quit without a word. So:
//! - a program that will run elevated anyway is started here, with its folder (the bar's own rights are what it gets
//!   anyway, and without them Windows asks for them as usual);
//! - a bare exe still goes through explorer, by a shortcut of our own whose "Start in" is the exe's folder (explorer
//!   keeps that folder for a normal program); shortcuts with a folder go to explorer as they are.

use crate::{expand_env, wide};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use windows::{
    Win32::{
        System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile, STGM},
        UI::Shell::{IShellLinkDataList, IShellLinkW, ShellLink},
    },
    core::{Interface, PCWSTR},
};

/// What a shortcut or an exe starts.
#[derive(Debug, PartialEq)]
pub(crate) struct Target {
    pub exe: String,
    pub args: String,
    /// The shortcut's "Start in", else the exe's folder
    pub dir: String,
    /// The shortcut has a "Start in" of its own
    pub own_dir: bool,
    /// The shortcut is marked "run as administrator"
    pub runas: bool,
}

const SLDF_RUNAS_USER: u32 = 0x2000;

/// The program a .lnk or .exe starts; None for anything else (documents, URIs, Store apps, folders), which explorer
/// opens as before.
pub(crate) unsafe fn resolve(p: &str) -> Option<Target> {
    let lower = p.to_lowercase();
    if lower.ends_with(".exe") {
        let dir = Path::new(p).parent()?.to_string_lossy().into_owned();
        return (!dir.is_empty()).then(|| Target { exe: p.to_string(), args: String::new(), dir, own_dir: false, runas: false });
    }
    if !lower.ends_with(".lnk") {
        return None;
    }
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let sl: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.ok()?;
    unsafe { sl.cast::<IPersistFile>().ok()?.Load(PCWSTR(wide(p).as_ptr()), STGM(0)) }.ok()?;
    let text = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]);
    let mut b = vec![0u16; 1024];
    unsafe { sl.GetPath(&mut b, null_mut(), 0) }.ok()?;
    let exe = text(&b);
    if !exe.to_lowercase().ends_with(".exe") {
        return None;
    }
    let mut a = vec![0u16; 4096];
    let args = unsafe { sl.GetArguments(&mut a) }.ok().map(|_| text(&a)).unwrap_or_default();
    let mut d = vec![0u16; 1024];
    let set = unsafe { sl.GetWorkingDirectory(&mut d) }.ok().map(|_| expand_env(&text(&d))).unwrap_or_default();
    let flags = sl.cast::<IShellLinkDataList>().ok().and_then(|l| unsafe { l.GetFlags() }.ok()).unwrap_or(0);
    let own_dir = !set.trim().is_empty();
    let dir = if own_dir { set } else { Path::new(&exe).parent()?.to_string_lossy().into_owned() };
    Some(Target { exe, args, dir, own_dir, runas: flags & SLDF_RUNAS_USER != 0 })
}

/// A compatibility setting ("Layers" value) that runs the program as administrator: "~ RUNASADMIN HIGHDPIAWARE"...
pub(crate) fn layers_say_admin(v: &str) -> bool {
    v.split_whitespace().any(|w| w.eq_ignore_ascii_case("RUNASADMIN"))
}

/// The manifest of an exe asks to run as administrator ("requireAdministrator", or "highestAvailable", which is the
/// same for an administrator's account).
pub(crate) fn manifest_says_admin(m: &[u8]) -> bool {
    let has = |s: &str| m.windows(s.len()).any(|w| w == s.as_bytes());
    has("requireAdministrator") || has("highestAvailable")
}

/// Windows will start this exe as administrator: by its compatibility settings (user's or machine's) or its manifest.
pub(crate) unsafe fn needs_admin(exe: &str) -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let key = wide(r"Software\Microsoft\Windows NT\CurrentVersion\AppCompatFlags\Layers");
    let name = wide(exe);
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let mut b = [0u16; 512];
        let mut len = size_of_val(&b) as u32;
        if unsafe { RegGetValueW(root, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, null_mut(), b.as_mut_ptr().cast(), &mut len) } == 0 {
            let v = String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(0)]);
            if layers_say_admin(&v) {
                return true;
            }
        }
    }
    unsafe { manifest(exe) }.is_some_and(|m| manifest_says_admin(&m))
}

/// The exe's own manifest (resource 1 of type RT_MANIFEST), read without running anything from it.
unsafe fn manifest(exe: &str) -> Option<Vec<u8>> {
    use windows_sys::Win32::{
        Foundation::FreeLibrary,
        System::LibraryLoader::{FindResourceW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW, LoadResource, LockResource, SizeofResource},
    };
    let h = unsafe { LoadLibraryExW(wide(exe).as_ptr(), null_mut(), LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE) };
    if h.is_null() {
        return None;
    }
    let out = (|| unsafe {
        let r = FindResourceW(h, 1 as _, 24 as _);
        if r.is_null() {
            return None;
        }
        let (n, g) = (SizeofResource(h, r), LoadResource(h, r));
        let p = LockResource(g) as *const u8;
        (!p.is_null()).then(|| std::slice::from_raw_parts(p, n as usize).to_vec())
    })();
    unsafe { FreeLibrary(h) };
    out
}

/// Starts a shortcut or exe in its folder (as administrator with `elevate`: the "Run as administrator" menu item).
/// false = not ours to start (not a program, or a shortcut explorer starts right): the caller goes on as before.
pub(crate) unsafe fn start(p: &str, elevate: bool) -> bool {
    let Some(t) = (unsafe { resolve(p) }) else { return false };
    if elevate || t.runas || unsafe { needs_admin(&t.exe) } {
        return unsafe { shell_execute(&t, elevate || t.runas) }; // the shortcut's mark is not the exe's: asked for here
    }
    if t.own_dir {
        return false; // explorer keeps a normal program's "Start in"
    }
    let Some(lnk) = (unsafe { with_folder(p, &t) }) else { return false };
    std::process::Command::new("explorer.exe").arg(&lnk).spawn().is_ok()
}

/// Starts the program here with its folder. A launch the user cancelled at the UAC prompt counts as done.
unsafe fn shell_execute(t: &Target, runas: bool) -> bool {
    use windows_sys::Win32::{
        Foundation::{ERROR_CANCELLED, GetLastError},
        UI::{
            Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    };
    let (verb, file, args, dir) = (wide("runas"), wide(&t.exe), wide(&t.args), wide(&t.dir));
    let mut si: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    si.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    si.fMask = SEE_MASK_NOASYNC;
    si.lpVerb = if runas { verb.as_ptr() } else { null() };
    si.lpFile = file.as_ptr();
    si.lpParameters = if t.args.is_empty() { null() } else { args.as_ptr() };
    si.lpDirectory = dir.as_ptr();
    si.nShow = SW_SHOWNORMAL;
    unsafe { ShellExecuteExW(&mut si) != 0 || GetLastError() == ERROR_CANCELLED }
}

/// A shortcut of our own for a program without a "Start in": the original shortcut (icon, arguments, app id kept) or a
/// new one to the exe, with its folder set. In %TEMP%\topbar-start, one per program name, replaced on the next launch.
unsafe fn with_folder(p: &str, t: &Target) -> Option<PathBuf> {
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let sl: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.ok()?;
    let pf = sl.cast::<IPersistFile>().ok()?;
    if p.to_lowercase().ends_with(".lnk") {
        unsafe { pf.Load(PCWSTR(wide(p).as_ptr()), STGM(0)) }.ok()?;
    } else {
        unsafe { sl.SetPath(PCWSTR(wide(&t.exe).as_ptr())) }.ok()?;
    }
    unsafe { sl.SetWorkingDirectory(PCWSTR(wide(&t.dir).as_ptr())) }.ok()?;
    let dir = std::env::temp_dir().join("topbar-start");
    std::fs::create_dir_all(&dir).ok()?;
    let lnk = dir.join(format!("{}.lnk", Path::new(p).file_stem()?.to_string_lossy()));
    unsafe { pf.Save(PCWSTR(wide(&lnk.to_string_lossy()).as_ptr()), false) }.ok()?;
    Some(lnk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_as_admin_is_read_from_compat_layers_and_manifests() {
        assert!(layers_say_admin("~ RUNASADMIN"));
        assert!(layers_say_admin("HIGHDPIAWARE RunAsAdmin"));
        assert!(!layers_say_admin("~ RUNASINVOKER"));
        assert!(!layers_say_admin(""));
        assert!(manifest_says_admin(br#"<requestedExecutionLevel level="requireAdministrator" uiAccess="false"/>"#));
        assert!(manifest_says_admin(br#"<requestedExecutionLevel level='highestAvailable'/>"#));
        assert!(!manifest_says_admin(br#"<requestedExecutionLevel level="asInvoker" uiAccess="false"/>"#));
        // real exes: regedit asks for the highest rights, the command prompt for none
        let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        assert!(unsafe { manifest(&format!(r"{sys}\regedit.exe")) }.is_some_and(|m| manifest_says_admin(&m)));
        assert!(!unsafe { needs_admin(&format!(r"{sys}\System32\cmd.exe")) });
    }

    #[test]
    fn a_program_is_started_in_its_own_folder() {
        let t = unsafe { resolve(r"C:\Games\Wartales\Wartales.exe") }.unwrap();
        assert_eq!((t.dir.as_str(), t.own_dir, t.runas), (r"C:\Games\Wartales", false, false));
        assert_eq!(unsafe { resolve(r"C:\notes.txt") }, None);
        assert_eq!(unsafe { resolve(r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App") }, None);

        // shortcuts: "Start in" if set, else the exe's folder; the "run as administrator" mark
        let tmp = std::env::temp_dir().join(format!("topbar-launch-test-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        let save = |name: &str, dir: Option<&str>, runas: bool| unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            sl.SetPath(PCWSTR(wide(&exe).as_ptr())).unwrap();
            sl.SetArguments(PCWSTR(wide("--x 1").as_ptr())).unwrap();
            if let Some(d) = dir {
                sl.SetWorkingDirectory(PCWSTR(wide(d).as_ptr())).unwrap();
            }
            if runas {
                let l = sl.cast::<IShellLinkDataList>().unwrap();
                l.SetFlags(l.GetFlags().unwrap() | SLDF_RUNAS_USER).unwrap();
            }
            let f = tmp.join(name).to_string_lossy().into_owned();
            sl.cast::<IPersistFile>().unwrap().Save(PCWSTR(wide(&f).as_ptr()), true).unwrap();
            f
        };
        let folder = Path::new(&exe).parent().unwrap().to_string_lossy().into_owned();
        let plain = unsafe { resolve(&save("plain.lnk", None, false)) }.unwrap();
        assert_eq!((plain.dir.as_str(), plain.own_dir, plain.runas, plain.args.as_str()), (folder.as_str(), false, false, "--x 1"));
        let set = unsafe { resolve(&save("set.lnk", Some(r"C:\Windows"), true)) }.unwrap();
        assert_eq!((set.dir.as_str(), set.own_dir, set.runas), (r"C:\Windows", true, true));

        // our own shortcut for a program without a folder keeps the arguments and gets the folder
        let p = save("plain2.lnk", None, false);
        let lnk = unsafe { with_folder(&p, &resolve(&p).unwrap()) }.unwrap();
        let ours = unsafe { resolve(&lnk.to_string_lossy()) }.unwrap();
        assert_eq!((ours.dir.as_str(), ours.own_dir, ours.args.as_str()), (folder.as_str(), true, "--x 1"));
        let _ = std::fs::remove_file(lnk);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
