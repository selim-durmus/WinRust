//! rx-dialog: Windows' Open, Save and folder dialog of every program, shown by rust-explorer instead.
//!
//! Programs make the dialog with CoCreateInstance(CLSID_FileOpenDialog / CLSID_FileSaveDialog). The installer registers
//! this DLL for those two classes under HKCU\Software\Classes\CLSID (the user's own classes come before the system's), so
//! the program gets our object. It is a wrapper around Windows' own dialog, made straight from comdlg32 (read from
//! HKLM): every call is passed on to it, so it always knows what the program asked for. At Show, rust-explorer.exe (next
//! to this DLL) runs in pick mode (`--pick`, plugins/rust-explorer/src/pick.rs) and what it picked is the result.
//!
//! Windows' own dialog is shown instead (nothing is lost) when the program uses something only it has: controls of its
//! own (IFileDialogCustomize), an item filter, a navigation root, or an interface this wrapper does not know (it is then
//! handed Windows' object). Also when rust-explorer.exe is missing or ends without an answer, and inside rust-explorer.
//!
//! The same way the Files app (files-community/Files, Files.App.OpenDialog) replaces the dialog.
#![allow(non_snake_case)]
#![allow(linker_messages)] // LNK4104: the two COM exports "should be PRIVATE" (they are only found by GetProcAddress)
use std::{cell::RefCell, ffi::{OsString, c_void}, io::Read, os::windows::{ffi::OsStringExt, io::AsRawHandle}, path::{Path, PathBuf}, process::{Command, Stdio}, ptr, sync::atomic::{AtomicU32, Ordering}};
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, LibraryLoader::*, Ole::*, Registry::*, Threading::INFINITE},
        UI::{
            Input::KeyboardAndMouse::EnableWindow,
            Shell::{Common::*, PropertiesSystem::*, *},
            WindowsAndMessaging::*,
        },
    },
    core::*,
};
use windows_core::{ComObject, ComObjectInner, IUnknownImpl};

pub const OPEN_CLSID: GUID = FileOpenDialog;
pub const SAVE_CLSID: GUID = FileSaveDialog;

// ---------- what the program set, and what rust-explorer picked ----------

#[derive(Default)]
struct St {
    types: Vec<(String, String)>, // (label, "*.png;*.jpg")
    type_ix: u32,                  // 1-based, 0 = not set
    folder: Option<PathBuf>,       // SetFolder / SetSaveAsItem: always opens there
    default_folder: Option<PathBuf>, // SetDefaultFolder: unless the program was used before
    name: Option<String>,
    title: Option<String>,
    ok: Option<String>,
    ext: Option<String>,
    events: Vec<(u32, IFileDialogEvents)>,
    windows: bool, // something only Windows' own dialog can do: it shows this one
    picked: Option<Vec<PathBuf>>, // what rust-explorer returned at the last Show
}

/// What rust-explorer answered.
#[derive(Debug, PartialEq)]
pub enum Answer {
    Picked(Vec<PathBuf>, u32), // the paths, the file type chosen (1-based, 0 = not told)
    Cancel,
    Failed, // no answer (it could not start, or ended without one): Windows' dialog is shown
}

/// rust-explorer's answer on its stdout: "rx-pick ok", then "rx-pick type N" and "rx-pick path P" lines; or
/// "rx-pick cancel". Other lines (a test script's report) are skipped.
pub fn parse_answer(out: &str) -> Answer {
    let (mut ok, mut cancel, mut paths, mut ty) = (false, false, vec![], 0);
    for l in out.lines() {
        let Some(l) = l.strip_prefix("rx-pick ") else { continue };
        let l = l.trim_end_matches(['\r', '\n']);
        if l == "ok" { ok = true; } else if l == "cancel" { cancel = true; }
        else if let Some(p) = l.strip_prefix("path ") { if !p.is_empty() { paths.push(PathBuf::from(p)); } }
        else if let Some(n) = l.strip_prefix("type ") { ty = n.trim().parse().unwrap_or(0); }
    }
    if ok && !paths.is_empty() { Answer::Picked(paths, ty) } else if cancel { Answer::Cancel } else { Answer::Failed }
}

/// What the program asked for, as rust-explorer's pick-mode arguments.
pub struct Ask<'a> {
    pub save: bool,
    pub opts: FILEOPENDIALOGOPTIONS,
    pub types: &'a [(String, String)],
    pub type_ix: u32,
    pub folder: Option<&'a Path>,
    pub default_folder: Option<&'a Path>,
    pub name: Option<&'a str>,
    pub title: Option<&'a str>,
    pub ok: Option<&'a str>,
    pub ext: Option<&'a str>,
    pub owner: isize,
    pub app: &'a str,
}

pub fn pick_args(a: &Ask) -> Vec<OsString> {
    let mode = if a.save { "save" } else if a.opts.0 & FOS_PICKFOLDERS.0 != 0 { "folders" } else { "open" };
    let mut v: Vec<OsString> = vec!["--pick".into(), mode.into()];
    for (flag, f) in [(FOS_ALLOWMULTISELECT, "--multi"), (FOS_FILEMUSTEXIST, "--must-exist"), (FOS_OVERWRITEPROMPT, "--overwrite"), (FOS_FORCESHOWHIDDEN, "--hidden")] {
        if a.opts.0 & flag.0 != 0 && !(a.save && flag == FOS_ALLOWMULTISELECT) { v.push(f.into()); }
    }
    let mut kv = |k: &str, val: OsString| { v.push(k.into()); v.push(val); };
    if let Some(p) = a.folder { kv("--dir", p.into()); }
    if let Some(p) = a.default_folder { kv("--default-dir", p.into()); }
    if let Some(s) = a.name.filter(|s| !s.is_empty()) { kv("--name", s.into()); }
    if let Some(s) = a.title.filter(|s| !s.is_empty()) { kv("--title", s.into()); }
    if let Some(s) = a.ok.filter(|s| !s.is_empty()) { kv("--ok", s.into()); }
    if let Some(s) = a.ext.filter(|s| !s.is_empty()) { kv("--ext", s.into()); }
    for (label, spec) in a.types { kv("--type", format!("{label}\t{spec}").into()); }
    if a.type_ix > 0 { kv("--type-index", a.type_ix.to_string().into()); }
    if a.owner != 0 { kv("--owner", a.owner.to_string().into()); }
    if !a.app.is_empty() { kv("--app", a.app.into()); }
    v
}

// ---------- small helpers ----------

fn pcw(s: &PCWSTR) -> Option<String> { if s.is_null() { None } else { unsafe { s.to_string().ok() } } }

fn path_of(si: &IShellItem) -> Option<PathBuf> {
    unsafe {
        let p = si.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s.map(PathBuf::from)
    }
}

fn wide(p: &Path) -> Vec<u16> { p.as_os_str().encode_wide_z() }

trait WideZ { fn encode_wide_z(&self) -> Vec<u16>; }
impl WideZ for std::ffi::OsStr {
    fn encode_wide_z(&self) -> Vec<u16> { use std::os::windows::ffi::OsStrExt; self.encode_wide().chain([0]).collect() }
}

/// A bind context that lets a path that does not exist yet be parsed (the file a Save dialog names).
fn create_ctx() -> Option<IBindCtx> {
    unsafe {
        let bc = CreateBindCtx(0).ok()?;
        let o = BIND_OPTS { cbStruct: size_of::<BIND_OPTS>() as u32, grfFlags: 0, grfMode: STGM_CREATE.0, dwTickCountDeadline: 0 };
        bc.SetBindOptions(&o).ok()?;
        Some(bc)
    }
}

fn item(p: &Path, may_be_new: bool) -> Result<IShellItem> {
    let w = wide(p);
    unsafe {
        match SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None) {
            Ok(i) => Ok(i),
            Err(_) if may_be_new => SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), create_ctx().as_ref()),
            Err(e) => Err(e),
        }
    }
}

fn items(v: &[PathBuf], may_be_new: bool) -> Result<IShellItemArray> {
    let ctx = if may_be_new { create_ctx() } else { None };
    let mut pidls: Vec<*const ITEMIDLIST> = vec![];
    let mut res = Ok(());
    for p in v {
        let w = wide(p);
        let mut pidl: *mut ITEMIDLIST = ptr::null_mut();
        if let Err(e) = unsafe { SHParseDisplayName(PCWSTR(w.as_ptr()), ctx.as_ref(), &mut pidl, 0, None) } { res = Err(e); break; }
        pidls.push(pidl);
    }
    let out = res.and_then(|_| unsafe { SHCreateShellItemArrayFromIDLists(&pidls) });
    for p in pidls { unsafe { CoTaskMemFree(Some(p as *const c_void)) }; }
    out
}

fn co_str(s: &str) -> Result<PWSTR> {
    let w: Vec<u16> = s.encode_utf16().chain([0]).collect();
    unsafe {
        let p = CoTaskMemAlloc(w.len() * 2) as *mut u16;
        if p.is_null() { return Err(E_OUTOFMEMORY.into()); }
        ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
        Ok(PWSTR(p))
    }
}

/// The path of a module (None = the program).
fn module_path(m: Option<HMODULE>) -> PathBuf {
    let mut b = vec![0u16; 1024];
    let n = unsafe { GetModuleFileNameW(m, &mut b) } as usize;
    PathBuf::from(OsString::from_wide(&b[..n.min(b.len())]))
}

fn this_dll() -> Option<HMODULE> {
    let mut m = HMODULE::default();
    let at = this_dll as *const () as *const u16;
    unsafe { GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, PCWSTR(at), &mut m).ok()? };
    Some(m)
}

/// rust-explorer.exe next to this DLL; RX_DIALOG_EXE names another (tests).
fn picker() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RX_DIALOG_EXE") { return Some(PathBuf::from(p)).filter(|p| p.is_file()); }
    let p = module_path(Some(this_dll()?)).parent()?.join("rust-explorer.exe");
    p.is_file().then_some(p)
}

fn host_is_rust_explorer() -> bool {
    module_path(None).file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("rust-explorer.exe"))
}

/// Windows' own dialog: comdlg32's class factory, found through HKLM (HKCU's entry is this DLL).
fn windows_dialog(clsid: &GUID) -> Result<IFileDialog> {
    let key: Vec<u16> = format!("SOFTWARE\\Classes\\CLSID\\{{{clsid:?}}}\\InProcServer32\0").encode_utf16().collect();
    let mut buf = vec![0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    let read = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, PCWSTR(key.as_ptr()), PCWSTR::null(), RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ, None, Some(buf.as_mut_ptr() as *mut c_void), Some(&mut len)) };
    let from_reg = (read == ERROR_SUCCESS).then(|| PathBuf::from(OsString::from_wide(&buf[..(len as usize / 2).saturating_sub(1)])));
    let ours = this_dll().map(|m| module_path(Some(m)));
    let dll = from_reg.filter(|p| ours.as_ref().is_none_or(|o| !o.eq(p)) && p.is_file()).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into())).join("System32\\comdlg32.dll")
    });
    let w = wide(&dll);
    unsafe {
        let m = LoadLibraryW(PCWSTR(w.as_ptr()))?;
        let f = GetProcAddress(m, s!("DllGetClassObject")).ok_or_else(Error::from_thread)?;
        let get: unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT = std::mem::transmute(f);
        let mut cf: *mut c_void = ptr::null_mut();
        get(clsid, &IClassFactory::IID, &mut cf).ok()?;
        let cf = IClassFactory::from_raw(cf);
        cf.CreateInstance(None)
    }
}

// ---------- the dialog object ----------
//
// Written by hand rather than with #[implement]: its QueryInterface has to hand any interface it does not know to
// Windows' dialog. Layout: four interface pointers, then the rest. Slot 0 is IFileOpenDialog or IFileSaveDialog (and
// with them IFileDialog, IModalWindow, IUnknown).

#[repr(C)]
pub struct Dlg {
    vt0: *const c_void,
    vt1: *const IFileDialog2_Vtbl,
    vt2: *const IFileDialogCustomize_Vtbl,
    vt3: *const IObjectWithSite_Vtbl,
    refs: AtomicU32,
    c: Core,
}

pub struct Core {
    save: bool,
    inner: IFileDialog,
    d2: Option<IFileDialog2>,
    cust: Option<IFileDialogCustomize>,
    site: Option<IObjectWithSite>,
    st: RefCell<St>,
}

static OPEN_VT: IFileOpenDialog_Vtbl = IFileOpenDialog_Vtbl::new::<Dlg, 0>();
static SAVE_VT: IFileSaveDialog_Vtbl = IFileSaveDialog_Vtbl::new::<Dlg, 0>();
static D2_VT: IFileDialog2_Vtbl = IFileDialog2_Vtbl::new::<Dlg, -1>();
static CUST_VT: IFileDialogCustomize_Vtbl = IFileDialogCustomize_Vtbl::new::<Dlg, -2>();
static SITE_VT: IObjectWithSite_Vtbl = IObjectWithSite_Vtbl::new::<Dlg, -3>();

impl ComObjectInner for Core {
    type Outer = Dlg;
    fn into_object(self) -> ComObject<Self> { unreachable!("rx-dialog objects are made by hand") }
}

/// COM's own plumbing ({000000xx-0000-0000-C000-000000000046}: IMarshal, IOleWindow ...), IAgileObject, INoMarshal,
/// IInspectable: never passed to Windows' dialog (COM asks for these on its own; a "no" is the right answer).
fn plumbing(iid: &GUID) -> bool {
    let core = iid.data2 == 0 && iid.data3 == 0 && iid.data4 == [0xC0, 0, 0, 0, 0, 0, 0, 0x46];
    core || [GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90), GUID::from_u128(0xecc8691b_c1db_4dc0_855e_65f6c551af49), GUID::from_u128(0xaf86e2e0_b12d_4c6a_9c5a_d7aa65101e90)].contains(iid)
}

impl IUnknownImpl for Dlg {
    type Impl = Core;
    fn get_impl(&self) -> &Core { &self.c }
    fn get_impl_mut(&mut self) -> &mut Core { &mut self.c }
    fn into_inner(self) -> Core { self.c }
    unsafe fn QueryInterface(&self, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        unsafe {
            if iid.is_null() || out.is_null() { return E_POINTER; }
            *out = ptr::null_mut();
            let iid = *iid;
            let kind = if self.c.save { IFileSaveDialog::IID } else { IFileOpenDialog::IID };
            let slot = if [IUnknown::IID, IModalWindow::IID, IFileDialog::IID, kind].contains(&iid) { Some(0) }
                else if iid == IFileDialog2::IID && self.c.d2.is_some() { Some(1) }
                else if iid == IFileDialogCustomize::IID && self.c.cust.is_some() { Some(2) }
                else if iid == IObjectWithSite::IID && self.c.site.is_some() { Some(3) }
                else { None };
            if let Some(k) = slot {
                *out = (self as *const Dlg as *const *const c_void).add(k) as *mut c_void;
                self.AddRef();
                return S_OK;
            }
            if plumbing(&iid) { return E_NOINTERFACE; }
            // something only Windows' dialog knows (IFileDialogPrivate, IServiceProvider ...): its own object, and from
            // now on its own dialog, so that what the program does through it counts
            let hr = self.c.inner.query(&iid, out);
            if hr.is_ok() { if let Ok(mut s) = self.c.st.try_borrow_mut() { s.windows = true; } }
            hr
        }
    }
    fn AddRef(&self) -> u32 { self.refs.fetch_add(1, Ordering::Relaxed) + 1 }
    unsafe fn Release(this: *mut Self) -> u32 {
        unsafe {
            let n = (*this).refs.fetch_sub(1, Ordering::Release) - 1;
            if n == 0 {
                std::sync::atomic::fence(Ordering::Acquire);
                drop(Box::from_raw(this));
            }
            n
        }
    }
    fn is_reference_count_one(&self) -> bool { self.refs.load(Ordering::Relaxed) == 1 }
    unsafe fn GetTrustLevel(&self, _: *mut i32) -> HRESULT { E_NOTIMPL }
    fn to_object(&self) -> ComObject<Core> { unreachable!("rx-dialog objects are made by hand") }
}

impl Dlg {
    /// A new dialog object (one reference).
    fn create(save: bool) -> Result<*mut Dlg> {
        let inner = windows_dialog(if save { &SAVE_CLSID } else { &OPEN_CLSID })?;
        let c = Core { save, d2: inner.cast().ok(), cust: inner.cast().ok(), site: inner.cast().ok(), inner, st: RefCell::default() };
        let vt0 = if save { &SAVE_VT as *const _ as *const c_void } else { &OPEN_VT as *const _ as *const c_void };
        Ok(Box::into_raw(Box::new(Dlg { vt0, vt1: &D2_VT, vt2: &CUST_VT, vt3: &SITE_VT, refs: AtomicU32::new(1), c })))
    }

    /// This object as the IFileDialog it hands to the program's events (borrowed: no reference added).
    fn as_raw(&self) -> *mut c_void { self as *const Dlg as *mut c_void }

    fn st(&self) -> std::cell::RefMut<'_, St> { self.c.st.borrow_mut() }

    fn picked(&self) -> Option<Vec<PathBuf>> { self.c.st.borrow().picked.clone() }

    /// Runs rust-explorer in pick mode, modal to `owner`, and waits for its answer while the program's messages go on.
    fn run(&self, owner: HWND) -> Answer {
        let Some(exe) = picker() else { return Answer::Failed };
        let opts = unsafe { self.c.inner.GetOptions() }.unwrap_or_default();
        let app = module_path(None).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let mut args = {
            let s = self.c.st.borrow();
            pick_args(&Ask {
                save: self.c.save, opts, types: &s.types, type_ix: s.type_ix, folder: s.folder.as_deref(), default_folder: s.default_folder.as_deref(),
                name: s.name.as_deref(), title: s.title.as_deref(), ok: s.ok.as_deref(), ext: s.ext.as_deref(), owner: owner.0 as isize, app: &app,
            })
        };
        if let Some(sc) = std::env::var_os("RX_DIALOG_SCRIPT") { args.extend(["--script".into(), sc]); } // tests: pick through a script
        let Ok(mut child) = Command::new(&exe).args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else { return Answer::Failed };
        unsafe { let _ = AllowSetForegroundWindow(child.id()); }
        let out = child.stdout.take();
        let reader = std::thread::spawn(move || {
            let mut b = vec![];
            if let Some(mut o) = out { let _ = o.read_to_end(&mut b); }
            String::from_utf8_lossy(&b).into_owned()
        });
        let disabled = !owner.is_invalid() && unsafe { IsWindow(Some(owner)).as_bool() && !EnableWindow(owner, false).as_bool() };
        let h = HANDLE(child.as_raw_handle());
        let mut quit = None;
        loop {
            let r = unsafe { MsgWaitForMultipleObjects(Some(&[h]), false, INFINITE, QS_ALLINPUT) };
            if r.0 != WAIT_OBJECT_0.0 + 1 { break; } // ended (or the wait failed)
            let mut m = MSG::default();
            while unsafe { PeekMessageW(&mut m, None, 0, 0, PM_REMOVE) }.as_bool() {
                if m.message == WM_QUIT { quit = Some(m.wParam.0 as i32); break; }
                unsafe { let _ = TranslateMessage(&m); DispatchMessageW(&m); }
            }
            if quit.is_some() { let _ = child.kill(); break; }
        }
        let _ = child.wait();
        if disabled { unsafe { let _ = EnableWindow(owner, true); let _ = SetForegroundWindow(owner); } }
        let text = reader.join().unwrap_or_default();
        if let Some(c) = quit { unsafe { PostQuitMessage(c) }; return Answer::Cancel; }
        parse_answer(&text)
    }

    /// The program's OnFileOk, as Windows' dialog calls it: true = it took the answer (S_OK), false = pick again.
    fn file_ok(&self) -> bool {
        let sinks: Vec<IFileDialogEvents> = self.c.st.borrow().events.iter().map(|(_, e)| e.clone()).collect();
        sinks.iter().all(|e| unsafe { (Interface::vtable(e).OnFileOk)(e.as_raw(), self.as_raw()) } == S_OK)
    }

    fn open_inner(&self) -> Result<IFileOpenDialog> { self.c.inner.cast() }
    fn save_inner(&self) -> Result<IFileSaveDialog> { self.c.inner.cast() }
    fn d2(&self) -> Result<&IFileDialog2> { self.c.d2.as_ref().ok_or(E_NOINTERFACE.into()) }
    fn cust(&self) -> Result<&IFileDialogCustomize> { self.c.cust.as_ref().ok_or(E_NOINTERFACE.into()) }
    /// A control of the program's own: only Windows' dialog can show it.
    fn custom(&self) -> Result<&IFileDialogCustomize> { self.st().windows = true; self.cust() }
}

impl IModalWindow_Impl for Dlg {
    fn Show(&self, owner: HWND) -> Result<()> {
        let windows = { let mut s = self.st(); s.picked = None; s.windows };
        if windows || host_is_rust_explorer() || picker().is_none() { return unsafe { self.c.inner.Show(Some(owner)) }; }
        loop {
            match self.run(owner) {
                Answer::Failed if std::env::var_os("RX_DIALOG_SCRIPT").is_some() => return Err(E_FAIL.into()), // a test: never a dialog on screen
                Answer::Failed => return unsafe { self.c.inner.Show(Some(owner)) },
                Answer::Cancel => return Err(HRESULT::from_win32(ERROR_CANCELLED.0).into()),
                Answer::Picked(paths, ix) => {
                    { let mut s = self.st(); s.picked = Some(paths); if ix > 0 { s.type_ix = ix; } }
                    if self.file_ok() { return Ok(()); }
                    self.st().picked = None; // the program said no to it: pick again
                }
            }
        }
    }
}

impl IFileDialog_Impl for Dlg {
    fn SetFileTypes(&self, n: u32, spec: *const COMDLG_FILTERSPEC) -> Result<()> {
        if !spec.is_null() {
            let v = unsafe { std::slice::from_raw_parts(spec, n as usize) };
            self.st().types = v.iter().map(|f| (pcw(&f.pszName).unwrap_or_default(), pcw(&f.pszSpec).unwrap_or_default())).collect();
        }
        unsafe { self.c.inner.SetFileTypes(if spec.is_null() { &[] } else { std::slice::from_raw_parts(spec, n as usize) }) }
    }
    fn SetFileTypeIndex(&self, i: u32) -> Result<()> { self.st().type_ix = i; unsafe { self.c.inner.SetFileTypeIndex(i) } }
    fn GetFileTypeIndex(&self) -> Result<u32> {
        let s = self.c.st.borrow();
        if s.picked.is_some() && s.type_ix > 0 { return Ok(s.type_ix); }
        drop(s);
        unsafe { self.c.inner.GetFileTypeIndex() }
    }
    fn Advise(&self, e: Ref<IFileDialogEvents>) -> Result<u32> {
        let e = e.ok()?;
        let c = unsafe { self.c.inner.Advise(e)? };
        self.st().events.push((c, e.clone()));
        Ok(c)
    }
    fn Unadvise(&self, c: u32) -> Result<()> { self.st().events.retain(|(k, _)| *k != c); unsafe { self.c.inner.Unadvise(c) } }
    fn SetOptions(&self, fos: FILEOPENDIALOGOPTIONS) -> Result<()> { unsafe { self.c.inner.SetOptions(fos) } }
    fn GetOptions(&self) -> Result<FILEOPENDIALOGOPTIONS> { unsafe { self.c.inner.GetOptions() } }
    fn SetDefaultFolder(&self, psi: Ref<IShellItem>) -> Result<()> {
        self.st().default_folder = psi.as_ref().and_then(path_of);
        unsafe { self.c.inner.SetDefaultFolder(psi.as_ref()) }
    }
    fn SetFolder(&self, psi: Ref<IShellItem>) -> Result<()> {
        self.st().folder = psi.as_ref().and_then(path_of);
        unsafe { self.c.inner.SetFolder(psi.as_ref()) }
    }
    fn GetFolder(&self) -> Result<IShellItem> {
        match self.picked().and_then(|v| v.first().and_then(|p| p.parent().map(Path::to_path_buf))) {
            Some(d) => item(&d, false),
            None => unsafe { self.c.inner.GetFolder() },
        }
    }
    fn GetCurrentSelection(&self) -> Result<IShellItem> {
        match self.picked() { Some(v) => item(v.first().ok_or(E_FAIL)?, self.c.save), None => unsafe { self.c.inner.GetCurrentSelection() } }
    }
    fn SetFileName(&self, name: &PCWSTR) -> Result<()> { self.st().name = pcw(name); unsafe { self.c.inner.SetFileName(*name) } }
    fn GetFileName(&self) -> Result<PWSTR> {
        match self.picked() {
            Some(v) => co_str(&v.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
            None => unsafe { self.c.inner.GetFileName() },
        }
    }
    fn SetTitle(&self, t: &PCWSTR) -> Result<()> { self.st().title = pcw(t); unsafe { self.c.inner.SetTitle(*t) } }
    fn SetOkButtonLabel(&self, t: &PCWSTR) -> Result<()> { self.st().ok = pcw(t); unsafe { self.c.inner.SetOkButtonLabel(*t) } }
    fn SetFileNameLabel(&self, t: &PCWSTR) -> Result<()> { unsafe { self.c.inner.SetFileNameLabel(*t) } }
    fn GetResult(&self) -> Result<IShellItem> {
        match self.picked() { Some(v) => item(v.first().ok_or(E_FAIL)?, self.c.save), None => unsafe { self.c.inner.GetResult() } }
    }
    fn AddPlace(&self, psi: Ref<IShellItem>, fdap: FDAP) -> Result<()> { unsafe { self.c.inner.AddPlace(psi.as_ref(), fdap) } }
    fn SetDefaultExtension(&self, e: &PCWSTR) -> Result<()> { self.st().ext = pcw(e); unsafe { self.c.inner.SetDefaultExtension(*e) } }
    fn Close(&self, hr: HRESULT) -> Result<()> { unsafe { self.c.inner.Close(hr) } }
    fn SetClientGuid(&self, g: *const GUID) -> Result<()> { unsafe { self.c.inner.SetClientGuid(g) } }
    fn ClearClientData(&self) -> Result<()> { unsafe { self.c.inner.ClearClientData() } }
    fn SetFilter(&self, f: Ref<IShellItemFilter>) -> Result<()> {
        if f.is_some() { self.st().windows = true; } // items the program hides: only Windows' dialog asks it
        unsafe { self.c.inner.SetFilter(f.as_ref()) }
    }
}

impl IFileOpenDialog_Impl for Dlg {
    fn GetResults(&self) -> Result<IShellItemArray> {
        match self.picked() { Some(v) => items(&v, false), None => unsafe { self.open_inner()?.GetResults() } }
    }
    fn GetSelectedItems(&self) -> Result<IShellItemArray> {
        match self.picked() { Some(v) => items(&v, false), None => unsafe { self.open_inner()?.GetSelectedItems() } }
    }
}

impl IFileSaveDialog_Impl for Dlg {
    fn SetSaveAsItem(&self, psi: Ref<IShellItem>) -> Result<()> {
        if let Some(p) = psi.as_ref().and_then(path_of) {
            let mut s = self.st();
            s.folder = p.parent().map(Path::to_path_buf);
            s.name = p.file_name().map(|n| n.to_string_lossy().into_owned());
        }
        unsafe { self.save_inner()?.SetSaveAsItem(psi.as_ref()) }
    }
    fn SetProperties(&self, p: Ref<IPropertyStore>) -> Result<()> { unsafe { self.save_inner()?.SetProperties(p.as_ref()) } }
    fn SetCollectedProperties(&self, l: Ref<IPropertyDescriptionList>, add: BOOL) -> Result<()> { unsafe { self.save_inner()?.SetCollectedProperties(l.as_ref(), add.as_bool()) } }
    fn GetProperties(&self) -> Result<IPropertyStore> { unsafe { self.save_inner()?.GetProperties() } }
    fn ApplyProperties(&self, psi: Ref<IShellItem>, store: Ref<IPropertyStore>, hwnd: HWND, sink: Ref<IFileOperationProgressSink>) -> Result<()> {
        unsafe { self.save_inner()?.ApplyProperties(psi.as_ref(), store.as_ref(), hwnd, sink.as_ref()) }
    }
}

impl IFileDialog2_Impl for Dlg {
    fn SetCancelButtonLabel(&self, t: &PCWSTR) -> Result<()> { unsafe { self.d2()?.SetCancelButtonLabel(*t) } }
    fn SetNavigationRoot(&self, psi: Ref<IShellItem>) -> Result<()> {
        self.st().windows = true; // browsing kept inside one folder: Windows' dialog does that
        unsafe { self.d2()?.SetNavigationRoot(psi.as_ref()) }
    }
}

impl IObjectWithSite_Impl for Dlg {
    fn SetSite(&self, s: Ref<IUnknown>) -> Result<()> { unsafe { self.c.site.as_ref().ok_or(E_NOINTERFACE)?.SetSite(s.as_ref()) } }
    fn GetSite(&self, riid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        let s = self.c.site.as_ref().ok_or(E_NOINTERFACE)?;
        unsafe { (Interface::vtable(s).GetSite)(s.as_raw(), riid, out).ok() }
    }
}

impl IFileDialogCustomize_Impl for Dlg {
    fn EnableOpenDropDown(&self, id: u32) -> Result<()> { unsafe { self.custom()?.EnableOpenDropDown(id) } }
    fn AddMenu(&self, id: u32, l: &PCWSTR) -> Result<()> { unsafe { self.custom()?.AddMenu(id, *l) } }
    fn AddPushButton(&self, id: u32, l: &PCWSTR) -> Result<()> { unsafe { self.custom()?.AddPushButton(id, *l) } }
    fn AddComboBox(&self, id: u32) -> Result<()> { unsafe { self.custom()?.AddComboBox(id) } }
    fn AddRadioButtonList(&self, id: u32) -> Result<()> { unsafe { self.custom()?.AddRadioButtonList(id) } }
    fn AddCheckButton(&self, id: u32, l: &PCWSTR, on: BOOL) -> Result<()> { unsafe { self.custom()?.AddCheckButton(id, *l, on.as_bool()) } }
    fn AddEditBox(&self, id: u32, t: &PCWSTR) -> Result<()> { unsafe { self.custom()?.AddEditBox(id, *t) } }
    fn AddSeparator(&self, id: u32) -> Result<()> { unsafe { self.custom()?.AddSeparator(id) } }
    fn AddText(&self, id: u32, t: &PCWSTR) -> Result<()> { unsafe { self.custom()?.AddText(id, *t) } }
    fn SetControlLabel(&self, id: u32, l: &PCWSTR) -> Result<()> { unsafe { self.cust()?.SetControlLabel(id, *l) } }
    fn GetControlState(&self, id: u32) -> Result<CDCONTROLSTATEF> { unsafe { self.cust()?.GetControlState(id) } }
    fn SetControlState(&self, id: u32, s: CDCONTROLSTATEF) -> Result<()> { unsafe { self.cust()?.SetControlState(id, s) } }
    fn GetEditBoxText(&self, id: u32) -> Result<*mut u16> { unsafe { self.cust()?.GetEditBoxText(id).map(|p| p as *mut u16) } }
    fn SetEditBoxText(&self, id: u32, t: &PCWSTR) -> Result<()> { unsafe { self.cust()?.SetEditBoxText(id, *t) } }
    fn GetCheckButtonState(&self, id: u32) -> Result<BOOL> { unsafe { self.cust()?.GetCheckButtonState(id) } }
    fn SetCheckButtonState(&self, id: u32, on: BOOL) -> Result<()> { unsafe { self.cust()?.SetCheckButtonState(id, on.as_bool()) } }
    fn AddControlItem(&self, id: u32, item: u32, l: &PCWSTR) -> Result<()> { unsafe { self.custom()?.AddControlItem(id, item, *l) } }
    fn RemoveControlItem(&self, id: u32, item: u32) -> Result<()> { unsafe { self.cust()?.RemoveControlItem(id, item) } }
    fn RemoveAllControlItems(&self, id: u32) -> Result<()> { unsafe { self.cust()?.RemoveAllControlItems(id) } }
    fn GetControlItemState(&self, id: u32, item: u32) -> Result<CDCONTROLSTATEF> { unsafe { self.cust()?.GetControlItemState(id, item) } }
    fn SetControlItemState(&self, id: u32, item: u32, s: CDCONTROLSTATEF) -> Result<()> { unsafe { self.cust()?.SetControlItemState(id, item, s) } }
    fn GetSelectedControlItem(&self, id: u32) -> Result<u32> { unsafe { self.cust()?.GetSelectedControlItem(id) } }
    fn SetSelectedControlItem(&self, id: u32, item: u32) -> Result<()> { unsafe { self.cust()?.SetSelectedControlItem(id, item) } }
    fn StartVisualGroup(&self, id: u32, l: &PCWSTR) -> Result<()> { unsafe { self.custom()?.StartVisualGroup(id, *l) } }
    fn EndVisualGroup(&self) -> Result<()> { unsafe { self.cust()?.EndVisualGroup() } }
    fn MakeProminent(&self, id: u32) -> Result<()> { unsafe { self.cust()?.MakeProminent(id) } }
    fn SetControlItemText(&self, id: u32, item: u32, l: &PCWSTR) -> Result<()> { unsafe { self.cust()?.SetControlItemText(id, item, *l) } }
}

// ---------- the class factory and the DLL's exports ----------

#[implement(IClassFactory)]
struct Factory { save: bool }

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Ref<IUnknown>, riid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if out.is_null() { return Err(E_POINTER.into()); }
        unsafe { *out = ptr::null_mut() };
        if outer.is_some() { return Err(CLASS_E_NOAGGREGATION.into()); }
        let d = Dlg::create(self.save)?;
        unsafe {
            let hr = (*d).QueryInterface(riid, out);
            Dlg::Release(d);
            hr.ok()
        }
    }
    fn LockServer(&self, _: BOOL) -> Result<()> { Ok(()) }
}

/// # Safety
/// COM's entry point: the pointers come from COM.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(clsid: *const GUID, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        if clsid.is_null() || iid.is_null() || out.is_null() { return E_POINTER; }
        *out = ptr::null_mut();
        let save = match *clsid { OPEN_CLSID => false, SAVE_CLSID => true, _ => return CLASS_E_CLASSNOTAVAILABLE };
        let f: IClassFactory = Factory { save }.into();
        f.query(iid, out)
    }
}

/// Stays loaded: a program keeps its dialog objects as long as it likes.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT { S_FALSE }

#[cfg(test)]
mod tests;
