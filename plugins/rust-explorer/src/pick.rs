//! Pick mode: rust-explorer as the Open, Save and folder dialog of other programs (plugins/rx-dialog runs it).
//!
//! `rust-explorer --pick open|folders|save [--multi] [--must-exist] [--overwrite] [--hidden] [--dir D] [--default-dir D]
//!   [--name N] [--title T] [--ok LABEL] [--ext E] [--type "Label<TAB>*.a;*.b"]... [--type-index N] [--owner HWND] [--app NAME]`
//!
//! The usual window, owned by the program's, with a bar under the list: the name box, the file types (when there are
//! several), the button that picks and Cancel. Enter or a double click on a file picks it; folders open as always.
//! Only folders are listed when picking folders, only the chosen type's files otherwise. The answer goes to stdout:
//! "rx-pick ok", "rx-pick type N" (1-based), "rx-pick path P" for each item; or "rx-pick cancel". The folder a program
//! last picked from is where it starts next time, unless it names one (pick-dirs.txt).
#![allow(unsafe_op_in_unsafe_fn)]
use super::*;
use std::io::Write as _;
use windows_sys::Win32::{Graphics::Gdi::*, UI::Input::KeyboardAndMouse::{TRACKMOUSEEVENT, TME_LEAVE, TrackMouseEvent}};

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Mode { #[default] Open, Folders, Save }

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pick {
    pub mode: Mode,
    pub multi: bool,
    pub must_exist: bool,
    pub overwrite: bool,
    pub hidden: bool,
    pub dir: Option<PathBuf>,
    pub default_dir: Option<PathBuf>,
    pub name: String,
    pub title: Option<String>,
    pub ok: Option<String>,
    pub ext: Option<String>,
    pub types: Vec<(String, Vec<String>)>, // (label, lower-case patterns)
    pub ty: usize,                         // the chosen type, 0-based
    pub owner: isize,
    pub app: String,
}

static ON: AtomicBool = AtomicBool::new(false);
static EDIT_OLD: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
pub const CLASS: &str = "RxPick";
const BAR_H: i32 = 52;

thread_local! {
    static PICK: RefCell<Pick> = RefCell::new(Pick::default());
    static BAR: Cell<isize> = const { Cell::new(0) };
    static NAME: Cell<isize> = const { Cell::new(0) };
    static MAIN: Cell<isize> = const { Cell::new(0) };
    static HOT: Cell<i32> = const { Cell::new(-1) };
    static SYNC: Cell<bool> = const { Cell::new(false) }; // a name-box update from the selection is on its way
    static ANSWERED: Cell<bool> = const { Cell::new(false) };
}

/// Running as a program's dialog.
pub fn on() -> bool { ON.load(Relaxed) }
pub fn mode() -> Mode { PICK.with_borrow(|p| p.mode) }

/// The pick-mode arguments (after `--pick`); None when not given.
pub fn parse(a: &[String]) -> Option<Pick> {
    let i = a.iter().position(|x| x == "--pick")?;
    let mut p = Pick { mode: match a.get(i + 1).map(String::as_str) { Some("folders") => Mode::Folders, Some("save") => Mode::Save, _ => Mode::Open }, ..Default::default() };
    let mut k = i + 2;
    let mut ix = 0usize;
    while k < a.len() {
        let v = a.get(k + 1).cloned();
        let mut took = true;
        match a[k].as_str() {
            "--multi" => { p.multi = true; took = false; }
            "--must-exist" => { p.must_exist = true; took = false; }
            "--overwrite" => { p.overwrite = true; took = false; }
            "--hidden" => { p.hidden = true; took = false; }
            "--dir" => p.dir = v.map(PathBuf::from),
            "--default-dir" => p.default_dir = v.map(PathBuf::from),
            "--name" => p.name = v.unwrap_or_default(),
            "--title" => p.title = v,
            "--ok" => p.ok = v,
            "--ext" => p.ext = v.map(|e| e.trim_start_matches('.').to_string()).filter(|e| !e.is_empty()),
            "--type" => if let Some(t) = v {
                let (label, spec) = t.split_once('\t').unwrap_or((t.as_str(), "*.*"));
                p.types.push((label.to_string(), spec.split(';').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect()));
            },
            "--type-index" => ix = v.and_then(|n| n.parse().ok()).unwrap_or(0),
            "--owner" => p.owner = v.and_then(|n| n.parse().ok()).unwrap_or(0),
            "--app" => p.app = v.unwrap_or_default(),
            _ => took = false,
        }
        k += if took { 2 } else { 1 };
    }
    p.ty = ix.saturating_sub(1).min(p.types.len().saturating_sub(1));
    Some(p)
}

/// Reads the command line; true when it asks for pick mode.
pub fn init() -> bool {
    let a: Vec<String> = env::args().collect();
    let Some(p) = parse(&a) else { return false };
    ON.store(true, Relaxed);
    PICK.set(p);
    true
}

/// The window's title: what the program asked for, else what the dialog does.
pub fn title() -> String {
    PICK.with_borrow(|p| p.title.clone().unwrap_or_else(|| match p.mode { Mode::Open => "Open", Mode::Folders => "Select folder", Mode::Save => "Save as" }.into()))
}

fn ok_label() -> String {
    PICK.with_borrow(|p| p.ok.clone().map(|s| s.replace('&', "")).filter(|s| !s.is_empty()).unwrap_or_else(|| match p.mode { Mode::Open => "Open", Mode::Folders => "Select folder", Mode::Save => "Save" }.into()))
}

pub fn show_hidden() -> bool { PICK.with_borrow(|p| p.hidden) }

/// Where the window starts: the folder the program named, else where it last picked from, else its suggestion.
pub fn start_dir() -> Option<PathBuf> {
    let (dir, def, app) = PICK.with_borrow(|p| (p.dir.clone(), p.default_dir.clone(), p.app.to_lowercase()));
    let last = || prefs::read("pick-dirs.txt").lines().find_map(|l| l.split_once('\t').filter(|(a, _)| *a == app).map(|(_, d)| PathBuf::from(d)));
    dir.filter(|d| d.is_dir()).or_else(|| last().filter(|d| d.is_dir())).or_else(|| def.filter(|d| d.is_dir()))
}

fn remember_dir(dir: &Path) {
    let app = PICK.with_borrow(|p| p.app.to_lowercase());
    if app.is_empty() || auto::on() { return; }
    let mut v: Vec<String> = prefs::read("pick-dirs.txt").lines().filter(|l| l.split_once('\t').is_some_and(|(a, _)| a != app)).map(str::to_string).collect();
    v.insert(0, format!("{app}\t{}", dir.display()));
    v.truncate(50);
    prefs::write("pick-dirs.txt", &(v.join("\n") + "\n"));
}

/// `*` and `?` wildcards, case already folded; "*.*" is everything (Windows' meaning).
fn glob(p: &str, n: &str) -> bool {
    if p == "*.*" || p == "*" { return true; }
    fn go(p: &[char], n: &[char]) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).any(|i| go(&p[1..], &n[i..])),
            Some('?') => !n.is_empty() && go(&p[1..], &n[1..]),
            Some(c) => n.first() == Some(c) && go(&p[1..], &n[1..]),
        }
    }
    go(&p.chars().collect::<Vec<_>>(), &n.chars().collect::<Vec<_>>())
}

/// Is a listed item shown? Folders always; files only when not picking folders and of the chosen type.
pub fn keep(name: &str, dir: bool) -> bool {
    if !on() || dir { return true; }
    PICK.with_borrow(|p| {
        if p.mode == Mode::Folders { return false; }
        let Some((_, pats)) = p.types.get(p.ty) else { return true };
        let n = name.rsplit('\\').next().unwrap_or(name).to_lowercase();
        pats.is_empty() || pats.iter().any(|pat| glob(pat, &n))
    })
}

/// "a.txt" alone, several as "a.txt" "b.txt" (as Windows' dialog writes them).
fn names_text(v: &[String]) -> String {
    if v.len() == 1 { v[0].clone() } else { v.iter().map(|n| format!("\"{n}\"")).collect::<Vec<_>>().join(" ") }
}

/// The names in the box: the quoted ones, else the whole text.
fn split_names(s: &str) -> Vec<String> {
    let s = s.trim();
    if s.is_empty() { return vec![]; }
    if !s.contains('"') { return vec![s.to_string()]; }
    s.split('"').enumerate().filter(|(i, _)| i % 2 == 1).map(|(_, x)| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
}

/// `n` typed in folder `dir`: a full path stays, a name joins the folder; %VARS% expand.
fn resolve(dir: &Path, n: &str) -> PathBuf {
    let mut s = n.to_string();
    while let Some(a) = s.find('%') {
        let Some(b) = s[a + 1..].find('%').map(|b| a + 1 + b) else { break };
        let Some(v) = env::var_os(&s[a + 1..b]) else { break };
        s.replace_range(a..=b, &v.to_string_lossy());
    }
    let p = PathBuf::from(&s);
    if p.is_absolute() || s.starts_with('\\') { p } else { dir.join(p) }
}

/// The extension a saved name gets when it has none: the chosen type's (when it names one), else the program's default.
fn with_ext(p: PathBuf) -> PathBuf {
    if p.extension().is_some() { return p; }
    let ext = PICK.with_borrow(|pk| {
        let typed = pk.types.get(pk.ty).and_then(|(_, pats)| pats.first()).and_then(|x| x.strip_prefix("*.")).filter(|e| !e.contains(['*', '?'])).map(str::to_string);
        typed.or_else(|| pk.ext.clone())
    });
    match ext { Some(e) => { let mut s = p.into_os_string(); s.push(format!(".{e}")); PathBuf::from(s) } None => p }
}

// ---------- the bar ----------

unsafe fn name_box() -> HWND { NAME.get() as HWND }
unsafe fn main_wnd() -> HWND { MAIN.get() as HWND }

unsafe fn box_text() -> String {
    let e = name_box();
    let n = GetWindowTextLengthW(e).max(0) as usize;
    let mut b = vec![0u16; n + 1];
    let got = GetWindowTextW(e, b.as_mut_ptr(), b.len() as i32).max(0) as usize;
    String::from_utf16_lossy(&b[..got])
}

unsafe fn set_box(s: &str) { SetWindowTextW(name_box(), w(s).as_ptr()); }

pub fn bar_h() -> i32 { if on() { ui::sc(BAR_H) } else { 0 } }

/// Makes the bar under the list (WM_CREATE of the main window).
pub unsafe fn create(h: HWND) {
    let inst = GetModuleHandleW(ptr::null());
    MAIN.set(h as isize);
    let bar = CreateWindowExW(0, w(CLASS).as_ptr(), ptr::null(), WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN, 0, 0, 0, 0, h, ptr::null_mut(), inst, ptr::null());
    let e = CreateWindowExW(0, w("EDIT").as_ptr(), ptr::null(), WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL as u32, 0, 0, 0, 0, bar, ptr::null_mut(), inst, ptr::null());
    put(e, WM_SETFONT, ui::font(14, 400, ui::ui_face()) as usize, 1);
    EDIT_OLD.store(SetWindowLongPtrW(e, GWLP_WNDPROC, edit_proc as *const () as isize), Relaxed);
    BAR.set(bar as isize);
    NAME.set(e as isize);
    let name = PICK.with_borrow(|p| p.name.clone());
    set_box(&name);
    SetWindowTextW(h, w(&title()).as_ptr());
}

/// Saving: the box has the keyboard, the name without its extension selected (as in Windows' dialog).
pub unsafe fn first_focus() -> bool {
    if mode() != Mode::Save { return false; }
    let t = box_text();
    let stem = t.rfind('.').filter(|&i| i > 0).unwrap_or(t.len());
    SetFocus(name_box());
    put(name_box(), EM_SETSEL, 0, t[..stem].encode_utf16().count() as isize);
    true
}

/// Alt+N: into the name box, its text selected.
pub unsafe fn focus_name() {
    SetFocus(name_box());
    put(name_box(), EM_SETSEL, 0, -1);
}

/// Sets where the bar goes (ui::layout_children).
pub unsafe fn place(x: i32, y: i32, cw: i32, ch: i32) {
    let bar = BAR.get() as HWND;
    if bar.is_null() { return; }
    MoveWindow(bar, x, y, cw, ch, 1);
    let l = layout(cw, ch);
    let r = l.name;
    MoveWindow(name_box(), r.left + ui::sc(12), r.top + (r.bottom - r.top - ui::sc(20)) / 2, (r.right - r.left - ui::sc(24)).max(0), ui::sc(20), 1);
}

struct Layout { name: RECT, types: Option<RECT>, ok: RECT, cancel: RECT }

const HIT_TYPES: i32 = 1;
const HIT_OK: i32 = 2;
const HIT_CANCEL: i32 = 3;

unsafe fn text_w(s: &str) -> i32 {
    let dc = GetDC(ptr::null_mut());
    let f = ui::font(13, 600, ui::ui_face()) as HFONT;
    let of = SelectObject(dc, f);
    let mut r = ui::rc(0, 0, 0, 0);
    DrawTextW(dc, w(s).as_ptr(), -1, &mut r, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
    SelectObject(dc, of);
    DeleteObject(f);
    ReleaseDC(ptr::null_mut(), dc);
    r.right
}

unsafe fn layout(cw: i32, ch: i32) -> Layout {
    let sc = ui::sc;
    let (pad, bh) = (sc(12), sc(32));
    let (t, b) = ((ch - bh) / 2, (ch - bh) / 2 + bh);
    let cancel = ui::rc(cw - pad - sc(96), t, cw - pad, b);
    let ow = (text_w(&ok_label()) + sc(40)).max(sc(112));
    let ok = ui::rc(cancel.left - sc(8) - ow, t, cancel.left - sc(8), b);
    let several = PICK.with_borrow(|p| p.types.len() > 1 && p.mode != Mode::Folders);
    let types = several.then(|| ui::rc(ok.left - sc(8) - sc(230), t, ok.left - sc(8), b));
    let right = types.map_or(ok.left, |r| r.left) - sc(8);
    Layout { name: ui::rc(pad, t, right.max(pad), b), types, ok, cancel }
}

fn hit(l: &Layout, x: i32, y: i32) -> i32 {
    let inn = |r: &RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
    if inn(&l.ok) { HIT_OK } else if inn(&l.cancel) { HIT_CANCEL } else if l.types.as_ref().is_some_and(inn) { HIT_TYPES } else { -1 }
}

unsafe fn paint(h: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let wdc = BeginPaint(h, &mut ps);
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(h, &mut cr);
    let (dc, bmp) = (CreateCompatibleDC(wdc), CreateCompatibleBitmap(wdc, cr.right.max(1), cr.bottom.max(1)));
    let old = SelectObject(dc, bmp);
    SetBkMode(dc, TRANSPARENT as i32);
    let p = ui::pal();
    let bg = CreateSolidBrush(p.bg);
    FillRect(dc, &cr, bg);
    DeleteObject(bg);
    ui::fill(dc, ui::rc(0, 0, cr.right, 1), p.line, 0);
    let l = layout(cr.right, cr.bottom);
    let hot = HOT.get();
    let rad = ui::sc(10);
    let focused = GetFocus() == name_box();
    ui::fill(dc, l.name, if focused { p.accent } else { p.line }, rad);
    ui::fill(dc, ui::rc(l.name.left + 1, l.name.top + 1, l.name.right - 1, l.name.bottom - 1), ui::pill(), rad - 1);
    let (f, fb, g) = (ui::font(13, 400, ui::ui_face()) as HFONT, ui::font(13, 600, ui::ui_face()) as HFONT, ui::font(10, 400, winrust_common::style::icon_face()) as HFONT);
    let of = SelectObject(dc, f);
    if let Some(r) = l.types {
        ui::fill(dc, r, if hot == HIT_TYPES { ui::mix(ui::pill(), p.text, 0.08) } else { ui::pill() }, rad);
        let label = PICK.with_borrow(|pk| pk.types.get(pk.ty).map(|t| t.0.clone()).unwrap_or_default());
        ui::text(dc, &label, ui::rc(r.left + ui::sc(12), r.top, r.right - ui::sc(30), r.bottom), p.text, DT_LEFT | DT_END_ELLIPSIS);
        SelectObject(dc, g);
        ui::text(dc, "\u{E70D}", ui::rc(r.right - ui::sc(28), r.top, r.right - ui::sc(8), r.bottom), p.dim, DT_CENTER);
        SelectObject(dc, f);
    }
    // the button that picks: the accent; Cancel: quiet
    let okc = if hot == HIT_OK { ui::mix(p.accent, 0x00FF_FFFF, 0.12) } else { p.accent };
    ui::fill(dc, l.ok, okc, rad);
    SelectObject(dc, fb);
    ui::text(dc, &ok_label(), l.ok, 0x00FF_FFFF, DT_CENTER);
    SelectObject(dc, f);
    ui::fill(dc, l.cancel, if hot == HIT_CANCEL { ui::mix(ui::pill(), p.text, 0.08) } else { ui::pill() }, rad);
    ui::text(dc, "Cancel", l.cancel, p.text, DT_CENTER);
    SelectObject(dc, of);
    for x in [f, fb, g] { DeleteObject(x); }
    BitBlt(wdc, 0, 0, cr.right, cr.bottom, dc, 0, 0, SRCCOPY);
    SelectObject(dc, old);
    DeleteObject(bmp);
    DeleteDC(dc);
    EndPaint(h, &ps);
}

pub unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
    let at = |x, y| { let mut cr: RECT = std::mem::zeroed(); GetClientRect(h, &mut cr); hit(&layout(cr.right, cr.bottom), x, y) };
    match m {
        WM_PAINT => { paint(h); 0 }
        WM_ERASEBKGND => 1,
        WM_CTLCOLOREDIT => {
            let dc = wp as HDC;
            SetTextColor(dc, ui::pal().text);
            SetBkColor(dc, ui::pill());
            ui::pill_brush()
        }
        WM_COMMAND => { if (wp >> 16) as u32 == 0x0100 || (wp >> 16) as u32 == 0x0200 { InvalidateRect(h, ptr::null(), 0); } 0 } // the box's outline
        WM_MOUSEMOVE => {
            let k = at(x, y);
            let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            TrackMouseEvent(&mut tme);
            if HOT.replace(k) != k { InvalidateRect(h, ptr::null(), 0); }
            0
        }
        0x02A3 => { HOT.set(-1); InvalidateRect(h, ptr::null(), 0); 0 } // WM_MOUSELEAVE
        WM_LBUTTONDOWN => {
            match at(x, y) {
                HIT_OK => go(main_wnd()),
                HIT_CANCEL => cancel(),
                HIT_TYPES => types_menu(h),
                _ => { SetFocus(name_box()); }
            }
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

unsafe extern "system" fn edit_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_KEYDOWN if wp == 0x0D => { go(main_wnd()); return 0; }
        WM_KEYDOWN if wp == 0x1B => { cancel(); return 0; }
        WM_CHAR if wp == 0x0D || wp == 0x1B => return 0, // no beep
        WM_CHAR if wp == 1 => { put(h, EM_SETSEL, 0, -1); return 0; } // Ctrl+A
        _ => {}
    }
    CallWindowProcW(std::mem::transmute::<isize, WNDPROC>(EDIT_OLD.load(Relaxed)), h, m, wp, lp)
}

/// The file types, below their pill: picking one lists that type and, when saving, changes the name's extension.
unsafe fn types_menu(bar: HWND) {
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(bar, &mut cr);
    let Some(r) = layout(cr.right, cr.bottom).types else { return };
    let mut pt = POINT { x: r.left, y: r.top };
    windows_sys::Win32::Graphics::Gdi::ClientToScreen(bar, &mut pt);
    let (labels, cur) = PICK.with_borrow(|p| (p.types.iter().map(|t| t.0.clone()).collect::<Vec<_>>(), p.ty));
    let items = labels.iter().enumerate().map(|(i, l)| menu::Item::new(i as u32 + 1, if i == cur { "\u{E73E}" } else { "" }, l, "")).collect();
    let id = menu::track(main_wnd(), items, (pt.x, pt.y));
    if id == 0 || id as usize - 1 == cur { return; }
    set_type(id as usize - 1);
}

pub unsafe fn set_type(i: usize) {
    PICK.with_borrow_mut(|p| p.ty = i.min(p.types.len().saturating_sub(1)));
    if mode() == Mode::Save {
        let t = box_text();
        let new_ext = PICK.with_borrow(|p| p.types.get(p.ty).and_then(|(_, pats)| pats.first()).and_then(|x| x.strip_prefix("*.")).filter(|e| !e.contains(['*', '?'])).map(str::to_string));
        if let (Some(e), Some(dot)) = (new_ext, t.rfind('.').filter(|&i| i > 0)) { set_box(&format!("{}.{e}", &t[..dot])); }
    }
    InvalidateRect(BAR.get() as HWND, ptr::null(), 0);
    reload(main_wnd());
}

// ---------- the selection, picking, the answer ----------

/// The list's selection changed: the box follows it (one update per burst of changes).
pub fn selection_changed(h: HWND) {
    if !on() || SYNC.replace(true) { return; }
    unsafe { PostMessageW(h, WM_PICKSEL, 0, 0) };
}

pub const WM_PICKSEL: u32 = WM_APP + 30;

/// The names of the picked items that this dialog takes go into the box: files (folders when picking folders).
pub unsafe fn sync_box() {
    SYNC.set(false);
    let (_, _, paths) = selected();
    let folders = mode() == Mode::Folders;
    let names: Vec<String> = paths.iter().filter(|p| p.is_dir() == folders).filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
    let multi = PICK.with_borrow(|p| p.multi);
    let names = if multi { names } else { names.into_iter().take(1).collect() };
    if names.is_empty() && mode() == Mode::Save { return; } // a folder picked while saving: the name typed stays
    set_box(&names_text(&names));
}

/// A file was opened (Enter, a double click, a recent file in the side pane): picked, with whatever else is picked in the
/// list when it is one of them.
pub unsafe fn file_chosen(p: &Path) {
    let (_, _, sel) = selected();
    if sel.iter().any(|s| s == p) { sync_box(); } else { set_box(&p.to_string_lossy()); }
    go(main_wnd());
}

/// The pick button, or Enter in the box.
pub unsafe fn go(h: HWND) {
    let dir = cur_dir();
    let names = split_names(&box_text());
    let (m, multi, must, overwrite) = PICK.with_borrow(|p| (p.mode, p.multi, p.must_exist, p.overwrite));
    let paths: Vec<PathBuf> = names.iter().map(|n| resolve(&dir, n)).collect();
    match m {
        Mode::Folders => {
            if paths.is_empty() { return answer(vec![dir]); } // nothing named: the folder shown
            if paths.len() == 1 && !paths[0].is_dir() { return beep(); }
            if paths.iter().all(|p| p.is_dir()) && (multi || paths.len() == 1) { answer(paths) } else { beep() }
        }
        Mode::Open => {
            if paths.is_empty() {
                // a folder picked in the list: into it
                let (_, _, sel) = selected();
                if let [d] = sel.as_slice() && d.is_dir() { load(h, d.clone()); } else { beep(); }
                return;
            }
            if paths.len() == 1 && paths[0].is_dir() { set_box(""); return load(h, paths[0].clone()); }
            if names.iter().any(|n| n.contains(['*', '?'])) { return beep(); }
            if (!multi && paths.len() > 1) || (must && paths.iter().any(|p| !p.is_file())) { return beep(); }
            answer(paths)
        }
        Mode::Save => {
            let Some(first) = paths.first() else { return beep() };
            if first.is_dir() { set_box(""); return load(h, first.clone()); }
            let p = with_ext(first.clone());
            if !p.parent().is_some_and(Path::is_dir) || p.file_name().is_none() { return beep(); }
            if overwrite && p.exists() && !auto::on() {
                let q = format!("{} already exists.\nDo you want to replace it?", p.file_name().unwrap_or_default().to_string_lossy());
                if MessageBoxW(h, w(&q).as_ptr(), w(&title()).as_ptr(), MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2) != IDYES { return; }
            }
            answer(vec![p])
        }
    }
}

#[link(name = "user32")]
unsafe extern "system" { fn MessageBeep(kind: u32) -> i32; }

unsafe fn beep() { MessageBeep(MB_OK); }

fn out(lines: &[String]) {
    let mut o = std::io::stdout().lock();
    for l in lines { let _ = writeln!(o, "rx-pick {l}"); }
    let _ = o.flush();
}

/// The answer: printed, the folder remembered for the program, the program's window back in front, and the end.
unsafe fn answer(paths: Vec<PathBuf>) {
    let ty = PICK.with_borrow(|p| (!p.types.is_empty()).then_some(p.ty + 1));
    let mut lines = vec!["ok".to_string()];
    if let Some(t) = ty { lines.push(format!("type {t}")); }
    lines.extend(paths.iter().map(|p| format!("path {}", p.display())));
    out(&lines);
    ANSWERED.set(true);
    remember_dir(&cur_dir());
    leave();
}

pub unsafe fn cancel() {
    out(&["cancel".into()]);
    ANSWERED.set(true);
    leave();
}

/// The window closed without an answer.
pub fn closed() { if on() && !ANSWERED.get() { out(&["cancel".into()]); ANSWERED.set(true); } }

unsafe fn leave() {
    let owner = PICK.with_borrow(|p| p.owner) as HWND;
    if !owner.is_null() && IsWindow(owner) != 0 { SetForegroundWindow(owner); }
    ShowWindow(main_wnd(), SW_HIDE);
    // the answer is out (flushed): ended at once, with no DLL's shutdown code run. process::exit from inside a key
    // handler, with the GPU list still alive, ended with a failure code on CI's machine without a GPU
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    TerminateProcess(GetCurrentProcess(), 0);
}

/// The window's place: over the program's window (centered, kept on its screen), else the default.
pub unsafe fn window_rect(ww: i32, wh: i32) -> Option<(i32, i32, HWND)> {
    let owner = PICK.with_borrow(|p| p.owner) as HWND;
    if owner.is_null() || IsWindow(owner) == 0 { return None; }
    let mut r: RECT = std::mem::zeroed();
    GetWindowRect(owner, &mut r);
    let mon = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(mon, &mut mi);
    let wa = mi.rcWork;
    let x = (r.left + (r.right - r.left - ww) / 2).clamp(wa.left, (wa.right - ww).max(wa.left));
    let y = (r.top + (r.bottom - r.top - wh) / 2).clamp(wa.top, (wa.bottom - wh).max(wa.top));
    Some((x, y, owner))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &[&str]) -> Vec<String> { s.iter().map(|x| x.to_string()).collect() }

    #[test]
    fn arguments_are_read() {
        let p = parse(&a(&["rx", "--pick", "save", "--overwrite", "--dir", r"C:\x", "--name", "a b.txt", "--type", "Text\t*.txt;*.TEXT", "--type", "All\t*.*", "--type-index", "2", "--owner", "77", "--app", "notepad", "--ext", ".md"])).unwrap();
        assert_eq!(p.mode, Mode::Save);
        assert!(p.overwrite && !p.multi);
        assert_eq!(p.dir.as_deref(), Some(Path::new(r"C:\x")));
        assert_eq!(p.name, "a b.txt");
        assert_eq!(p.types, [("Text".to_string(), vec!["*.txt".to_string(), "*.text".to_string()]), ("All".to_string(), vec!["*.*".to_string()])]);
        assert_eq!((p.ty, p.owner, p.app.as_str(), p.ext.as_deref()), (1, 77, "notepad", Some("md")));
        assert_eq!(parse(&a(&["rx", "C:\\"])), None);
        assert_eq!(parse(&a(&["rx", "--pick", "folders", "--multi"])).unwrap().mode, Mode::Folders);
    }

    #[test]
    fn wildcards_match_like_windows() {
        assert!(glob("*.txt", "a.txt") && !glob("*.txt", "a.txt.bak"));
        assert!(glob("*.*", "makefile") && glob("*", "x"));
        assert!(glob("img_??.png", "img_01.png") && !glob("img_??.png", "img_1.png"));
        assert!(glob("*report*", "q3 report final.pdf"));
    }

    #[test]
    fn several_names_go_in_quotes_and_come_back_out() {
        let v = vec!["a.txt".to_string(), "b c.txt".to_string()];
        assert_eq!(names_text(&v), "\"a.txt\" \"b c.txt\"");
        assert_eq!(split_names(&names_text(&v)), v);
        assert_eq!(split_names("  plain name.txt "), ["plain name.txt"]);
        assert!(split_names("   ").is_empty());
    }

    #[test]
    fn typed_names_resolve_against_the_folder() {
        assert_eq!(resolve(Path::new(r"C:\d"), "a.txt"), PathBuf::from(r"C:\d\a.txt"));
        assert_eq!(resolve(Path::new(r"C:\d"), r"D:\e\f"), PathBuf::from(r"D:\e\f"));
        unsafe { env::set_var("RX_PICK_TEST_VAR", r"C:\v") };
        assert_eq!(resolve(Path::new(r"C:\d"), r"%RX_PICK_TEST_VAR%\x"), PathBuf::from(r"C:\v\x"));
    }

    #[test]
    fn a_saved_name_gets_the_types_extension() {
        PICK.set(Pick { types: vec![("PNG".into(), vec!["*.png".into()]), ("All".into(), vec!["*.*".into()])], ext: Some("txt".into()), ..Default::default() });
        assert_eq!(with_ext(PathBuf::from(r"C:\a")), PathBuf::from(r"C:\a.png"));
        assert_eq!(with_ext(PathBuf::from(r"C:\a.jpg")), PathBuf::from(r"C:\a.jpg"));
        PICK.with_borrow_mut(|p| p.ty = 1);
        assert_eq!(with_ext(PathBuf::from(r"C:\a")), PathBuf::from(r"C:\a.txt")); // "*.*" names none: the default
    }
}
