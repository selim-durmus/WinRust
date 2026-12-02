//! Zip archives as folders, through Windows' own compressed-folder handler (zipfldr.dll, the one Explorer uses). A path
//! like `C:\x\a.zip\sub` is listed by the shell, a file inside opens through the shell (it unpacks it to a temporary
//! folder first), and copy, drag and the right-click menu take such paths as they are: the shell parses them.
use std::{fs::File, io::Read, os::windows::ffi::OsStrExt, path::{Path, PathBuf}};
use windows::{core::*, Win32::{Foundation::*, System::{Com::*, SystemServices::{SFGAO_FOLDER, SFGAO_STREAM}}, UI::{Shell::{Common::ITEMIDLIST, *}, WindowsAndMessaging::SW_SHOWNORMAL}}};

const EXTS: &[&str] = &["zip"];
// the shell's System.Size and System.DateModified
const SIZE: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xb725f130_47ef_101a_a5f1_02608c9eebac), pid: 12 };
const MODIFIED: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xb725f130_47ef_101a_a5f1_02608c9eebac), pid: 14 };

/// One entry of a folder inside an archive.
pub struct Item { pub name: String, pub dir: bool, pub size: u64, pub time: u64 }

fn named_like(p: &Path) -> bool { p.extension().is_some_and(|e| EXTS.iter().any(|x| e.eq_ignore_ascii_case(x))) }

/// The archive file on disk that `p` is, or is inside of. Only names ending in .zip are looked at on disk, so for any
/// other path this costs nothing.
pub fn archive(p: &Path) -> Option<&Path> { p.ancestors().filter(|a| named_like(a)).find(|a| a.is_file()) }

/// `p` is an archive on disk or something inside one: listed and opened through the shell.
pub fn inside(p: &Path) -> bool { archive(p).is_some() }

/// `p` may be shown as a folder: a zip on disk (it starts like one), or a path inside one (whether it is a folder there
/// shows when it is listed).
pub fn browsable(p: &Path) -> bool {
    match archive(p) {
        Some(a) if a == p => is_zip(p),
        Some(_) => !named_like(p), // a zip inside the zip: see nested
        None => false,
    }
}

/// `p` is a zip file on disk: named so and starting like one.
pub fn is_zip(p: &Path) -> bool {
    let mut head = [0u8; 4];
    named_like(p) && File::open(p).and_then(|mut f| f.read_exact(&mut head)).is_ok() && matches!(&head, b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x07\x08")
}

/// A zip inside a zip. The shell cannot show one where it is (its folder answers "not implemented").
pub fn nested(p: &Path) -> bool { named_like(p) && archive(p).is_some_and(|a| a != p) }

/// A zip inside a zip unpacked to a temporary folder, as Explorer does, to be shown from there: its path, None when it
/// could not be unpacked. The copy is reused while the outer zip stays as it is; copies over a week old are cleared.
pub fn unpack(h: isize, p: &Path) -> Option<PathBuf> {
    use std::{hash::{Hash, Hasher}, time::{Duration, SystemTime}};
    let root = std::env::temp_dir().join("rust-explorer-zips");
    let old = SystemTime::now() - Duration::from_secs(7 * 24 * 3600);
    for e in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        if e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < old) { let _ = std::fs::remove_dir_all(e.path()); }
    }
    let mut k = std::collections::hash_map::DefaultHasher::new();
    p.to_string_lossy().to_lowercase().hash(&mut k);
    archive(p).and_then(|a| a.metadata().ok()).and_then(|m| m.modified().ok()).hash(&mut k);
    let dir = root.join(format!("{:016x}", k.finish()));
    let out = dir.join(p.file_name()?);
    if out.is_file() { return Some(out); }
    std::fs::create_dir_all(&dir).ok()?;
    com(|| unsafe {
        let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
        fo.SetOwnerWindow(HWND(h as _))?;
        fo.SetOperationFlags(FOF_NO_UI)?;
        let item = |p: &Path| SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide(p).as_ptr()), None);
        fo.CopyItem(&item(p)?, &item(&dir)?, PCWSTR::null(), None)?;
        fo.PerformOperations()
    }).ok()?;
    out.is_file().then_some(out)
}

fn wide(p: &Path) -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() }

/// Runs `f` with COM ready on this thread (listings also run on worker threads).
fn com<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let r = f();
        if init.is_ok() { CoUninitialize(); }
        r
    }
}

/// What is in folder `dir` of an archive (`C:\x\a.zip` or `C:\x\a.zip\sub`). None = the shell cannot read it.
pub fn list(dir: &Path) -> Option<Vec<Item>> {
    com(|| unsafe {
        let folder: IShellItem = SHCreateItemFromParsingName(PCWSTR(wide(dir).as_ptr()), None)?;
        let all: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        let mut out = vec![];
        loop {
            let (mut got, mut n) = ([None], 0u32);
            all.Next(&mut got, Some(&mut n))?;
            let Some(it) = got[0].take().filter(|_| n == 1) else { break };
            let p = it.GetDisplayName(SIGDN_PARENTRELATIVEPARSING)?;
            let name = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as _));
            // an archive inside the archive is a folder to the shell, and a stream too: a file here
            let a = it.GetAttributes(SFGAO_FOLDER | SFGAO_STREAM)?;
            let dir = a.contains(SFGAO_FOLDER) && !a.contains(SFGAO_STREAM);
            let (size, time) = match it.cast::<IShellItem2>() {
                Ok(i2) => (if dir { 0 } else { i2.GetUInt64(&SIZE).unwrap_or(0) }, i2.GetFileTime(&MODIFIED).map_or(0, |t| (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64)),
                Err(_) => (0, 0),
            };
            out.push(Item { name, dir, size, time });
        }
        Ok(out)
    }).ok()
}

/// Opens a file inside an archive the way Explorer does: the shell unpacks it to a temporary folder and starts its
/// program.
pub fn open(p: &Path) {
    let _ = com(|| unsafe {
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        SHParseDisplayName(PCWSTR(wide(p).as_ptr()), None, &mut pidl, 0, None)?;
        use windows_sys::Win32::UI::Shell::{SEE_MASK_INVOKEIDLIST, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
        let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
        sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.fMask = SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC;
        sei.lpIDList = pidl as _;
        sei.nShow = SW_SHOWNORMAL.0;
        let ok = ShellExecuteExW(&mut sei) != 0;
        CoTaskMemFree(Some(pidl as _));
        if ok { Ok(()) } else { Err(Error::from_thread()) }
    });
}

/// The paths of shell items in a data object that carries no plain file list: files dragged or copied out of an
/// archive (`C:\x\a.zip\file.txt`), which the shell can copy from as they are.
pub fn item_paths(o: &windows::Win32::System::Com::IDataObject) -> Vec<PathBuf> {
    unsafe {
        let Ok(arr) = SHCreateShellItemArrayFromDataObject::<_, IShellItemArray>(o) else { return vec![] };
        let n = arr.GetCount().unwrap_or(0);
        (0..n).filter_map(|i| {
            let p = arr.GetItemAt(i).ok()?.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING).ok()?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as _));
            s.map(PathBuf::from)
        }).collect()
    }
}
