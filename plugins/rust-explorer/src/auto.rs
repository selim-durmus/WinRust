//! Test mode: `rust-explorer --script <file | ->` runs a script of steps in the real window, placed off the screen
//! (no taskbar button, never activated), and prints what each check found. The exit code is the number of failed
//! checks (100 at most). Nothing the user keeps is touched: settings, tabs, recents and bookmarks live in a fresh folder
//! under %TEMP%\rx-test, and the window is not offered to the shell as a folder window.
//!
//! A script has one step per line; `#` starts a comment:
//!   test <name>              a label for the checks that follow
//!   folder <entry> ...       a new folder under %TEMP%\rx-test with these entries (a trailing \ or / makes a folder),
//!                            shown in the window
//!   zip <name> <entry> ...   a zip archive in the shown folder with these entries (a trailing / makes a folder), the
//!                            folder listed again
//!   copyto <folder>          the picked items dropped into <folder> (under the newest test folder; made if missing; a zip too),
//!                            as a drag or Ctrl+C, Ctrl+V would
//!   mark                     the picked items bookmarked, or taken out when all already are (the file menu's Bookmark)
//!   open <path>              shows that folder (a zip, or a folder inside one, too); relative to the newest test folder
//!   view details|tree|list|icons
//!   key <keys> [times]       e.g. `key ctrl+shift+right 2`: ctrl, shift, alt and one key name (a..z, 0..9, f1..f12,
//!                            enter, esc, space, tab, backspace, delete, insert, home, end, pgup, pgdn, left, right, up,
//!                            down, apps)
//!   type <text>              characters to where the keys go (in the list they start the filter)
//!   close                    the window's X (Close from its system menu)
//!   check <field> == <value> also != and has (contains); a value with spaces goes in "quotes"
//!   dump                     prints every field
//!   screenshot [name]        the window as %TEMP%\rx-test\shots\<name>.png
//!   wait <ms>
//! Fields: dir, view, names (what the list shows, in order), count, focus (the focused item), picked (the selected
//! items), ring (yes when the focus ring shows), filter, status, tabs, tab (the active one, from 1), typing (where the
//! keys go: list, filter, address, other, none), marks (the side pane's bookmarks; a folder that opens in the tree ends
//! in "/").
//!
//! Before each step the window settles: every message handled, the folder listed and animations over (3 s at most).
//! The window keeps the keyboard focus as a window in front would (Windows takes it from a window that is not in front;
//! it is given back before each step). Keys are posted to the focused window as the keyboard would send them, with the thread's key state set to match
//! (GetKeyState sees Ctrl / Shift / Alt held).
#![allow(unsafe_op_in_unsafe_fn)]
use super::*;
use std::{io::Write as _, time::Instant};
use windows_sys::Win32::{
    Graphics::Gdi::{BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HDC, ReleaseDC, SelectObject},
    System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE},
    UI::Input::KeyboardAndMouse::{GetKeyboardState, MAPVK_VK_TO_VSC, MapVirtualKeyW, SetKeyboardState},
};

#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(h: HWND, dc: HDC, flags: u32) -> i32;
}

static ON: AtomicBool = AtomicBool::new(false);
const SETTLE_MAX: Duration = Duration::from_secs(3);
const SCRIPT_MAX: Duration = Duration::from_secs(120);
const CTRL: u8 = 1;
const SHIFT: u8 = 2;
const ALT: u8 = 4;

/// Running a script (`--script`).
pub fn on() -> bool { ON.load(Relaxed) }

fn root() -> PathBuf { env::temp_dir().join("rx-test") }
fn base() -> PathBuf { root().join(std::process::id().to_string()) }

/// Where settings and the rest are kept while a script runs (prefs::base), else None.
pub fn data_dir() -> Option<PathBuf> { on().then(|| base().join("appdata")) }

/// The folder the window starts in while a script runs: an empty one.
pub fn start_dir() -> PathBuf {
    let d = base().join("start");
    let _ = fs::create_dir_all(&d);
    d
}

struct Run {
    h: HWND,
    lines: Vec<String>,
    at: usize,
    checks: usize,
    failed: usize,
    folders: usize,
    t0: Instant,
    step_t: Instant,
    wait_until: Instant,
    held: u8, // modifiers the last `key` held down: let go before the next step
    quiet: u8, // settled ticks in a row
    focus: HWND, // where the keys went last
    packing: Option<(PathBuf, Option<std::time::SystemTime>)>, // a zip being written by a drop into it, and its time before
}

thread_local! {
    static RUN: RefCell<Option<Run>> = const { RefCell::new(None) };
    static BUSY: Cell<bool> = const { Cell::new(false) }; // a step is running (a modal loop inside it ticks too)
}

/// `--script <file | ->` on the command line: the script's lines, read before any window exists. None: a normal start.
pub fn script_arg() -> Option<Vec<String>> {
    let a: Vec<String> = env::args().collect();
    let i = a.iter().position(|x| x == "--script")?;
    unsafe {
        // a window program has no console: print to the one it was started from (when not piped)
        if GetStdHandle(STD_OUTPUT_HANDLE).is_null() { AttachConsole(ATTACH_PARENT_PROCESS); }
    }
    let text = match a.get(i + 1).map(String::as_str) {
        None | Some("-") => std::io::read_to_string(std::io::stdin()),
        Some(f) => fs::read_to_string(f),
    };
    let text = text.unwrap_or_else(|e| {
        println!("FAIL  cannot read the script: {e}");
        std::process::exit(100);
    });
    ON.store(true, Relaxed);
    // folders of earlier runs that were left behind (a run cleans up after itself; one stopped half way does not)
    if let Ok(rd) = fs::read_dir(root()) {
        for e in rd.flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d > Duration::from_secs(3600));
            if old && e.file_name() != "shots" { let _ = fs::remove_dir_all(e.path()); }
        }
    }
    let _ = fs::create_dir_all(base());
    Some(text.lines().map(str::to_string).collect())
}

/// The main window exists: run the script from the message loop (a thread timer: it ticks only when no other message
/// waits, so each step starts after what the last one set off has been handled).
pub fn start(h: HWND, lines: Vec<String>) {
    let now = Instant::now();
    RUN.set(Some(Run { h, lines, at: 0, checks: 0, failed: 0, folders: 0, t0: now, step_t: now, wait_until: now, held: 0, quiet: 0, focus: ptr::null_mut(), packing: None }));
    unsafe {
        let list = if glist::active() { glist::hwnd() } else { ST.with_borrow(|st| st.list) };
        SetFocus(list);
        SetTimer(ptr::null_mut(), 0, 16, Some(tick));
    }
}

unsafe extern "system" fn tick(_: HWND, _: u32, _: usize, _: u32) {
    if BUSY.get() { return; }
    let Some(mut r) = RUN.take() else { return };
    BUSY.set(true);
    let done = step(&mut r);
    BUSY.set(false);
    if done { finish(r) } else { RUN.set(Some(r)) }
}

/// One tick: settle, then the next step. True when the script is over.
unsafe fn step(r: &mut Run) -> bool {
    let now = Instant::now();
    if now.duration_since(r.t0) > SCRIPT_MAX {
        r.failed += 1;
        say(&format!("FAIL  the script took over {} s", SCRIPT_MAX.as_secs()));
        return true;
    }
    // a window that is not in front loses the keyboard a moment after it took it (Windows takes "active" away): give
    // it back, as if the window were in front, so keys and the look are a front window's
    let f = GetFocus();
    if !f.is_null() {
        r.focus = f;
    } else if IsWindow(r.focus) != 0 {
        SetFocus(r.focus);
        r.quiet = 0;
        return false;
    }
    if now < r.wait_until { return false; }
    if r.held != 0 {
        let held = std::mem::take(&mut r.held);
        release(held);
        r.quiet = 0;
        return false;
    }
    // a drop into a zip is packed in by the shell on its own thread: wait until the zip has been written (10 s at most)
    let modified = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    if let Some((z, before)) = &r.packing {
        if modified(z) == *before && now.duration_since(r.step_t) < Duration::from_secs(10) { return false; }
        r.packing = None;
    }
    let busy = PENDING.with_borrow(|p| p.is_some()) || glist::animating();
    if busy && now.duration_since(r.step_t) < SETTLE_MAX {
        r.quiet = 0;
        return false;
    }
    r.quiet += 1;
    if r.quiet < 2 { return false; }
    r.quiet = 0;
    // the next line with a step on it
    loop {
        let Some(line) = r.lines.get(r.at).cloned() else { return true };
        r.at += 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        r.step_t = Instant::now();
        if let Err(e) = run_line(r, line) {
            r.failed += 1;
            say(&format!("FAIL  line {}: {line}: {e}", r.at));
        }
        return false;
    }
}

fn finish(r: Run) {
    say(&format!("{} checks, {} failed", r.checks, r.failed));
    unsafe { DestroyWindow(r.h) };
    let _ = fs::remove_dir_all(base());
    std::process::exit(r.failed.min(100) as i32);
}

fn say(s: &str) {
    let mut o = std::io::stdout();
    let _ = writeln!(o, "{s}");
    let _ = o.flush();
}

/// A line split into words; "quoted text" is one word.
fn words(s: &str) -> Vec<String> {
    let (mut v, mut cur, mut quoted, mut any) = (vec![], String::new(), false, false);
    for c in s.chars() {
        match c {
            '"' => { quoted = !quoted; any = true; }
            c if c.is_whitespace() && !quoted => { if any { v.push(std::mem::take(&mut cur)); any = false; } }
            c => { cur.push(c); any = true; }
        }
    }
    if any { v.push(cur); }
    v
}

unsafe fn run_line(r: &mut Run, line: &str) -> Result<(), String> {
    let w = words(line);
    let args = &w[1..];
    let rest = line.split_once(char::is_whitespace).map_or("", |x| x.1).trim();
    match w[0].as_str() {
        "test" => { say(&format!("test {}", args.join(" "))); Ok(()) }
        "folder" => {
            r.folders += 1;
            let d = base().join(format!("f{}", r.folders));
            fs::create_dir_all(&d).map_err(|e| e.to_string())?;
            for e in args {
                let p = d.join(e.trim_end_matches(['\\', '/']));
                if let Some(up) = p.parent() { fs::create_dir_all(up).map_err(|e| e.to_string())?; }
                if e.ends_with(['\\', '/']) { fs::create_dir_all(&p) } else { fs::write(&p, "x") }.map_err(|e| e.to_string())?;
            }
            load(r.h, d);
            Ok(())
        }
        "zip" => {
            let (name, entries) = args.split_first().ok_or("zip <name> <entry> ...")?;
            fs::write(cur_dir().join(name), zip_bytes(entries)).map_err(|e| e.to_string())?;
            reload(r.h);
            Ok(())
        }
        "mark" => {
            // the picked items bookmarked (or taken out again), as the file menu's Bookmark does
            let (dir, rows) = ST.with_borrow(|st| (st.dir.clone(), st.rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>()));
            let picked: Vec<PathBuf> = glist::probe().1.into_iter().filter_map(|i| rows.get(i)).map(|n| dir.join(n)).collect();
            if picked.is_empty() { return Err("nothing picked".into()); }
            mark_paths(r.h, &picked);
            Ok(())
        }
        "copyto" => {
            // the picked items dropped into a folder (relative to the newest test folder), as a drag or Ctrl+C, Ctrl+V does
            let to = base().join(format!("f{}", r.folders)).join(rest.trim_matches('"'));
            if !to.exists() { fs::create_dir_all(&to).map_err(|e| e.to_string())?; }
            let (dir, rows) = ST.with_borrow(|st| (st.dir.clone(), st.rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>()));
            let picked: Vec<PathBuf> = glist::probe().1.into_iter().filter_map(|i| rows.get(i)).map(|n| dir.join(n)).collect();
            if picked.is_empty() { return Err("nothing picked".into()); }
            let zip = zip::archive(&to).map(Path::to_path_buf);
            r.packing = zip.map(|z| { let t = fs::metadata(&z).and_then(|m| m.modified()).ok(); (z, t) });
            let seen = sh::drop_copy(r.h as _, &picked, &to).map_err(|e| e.to_string())?;
            say(&format!("  dropped {}", seen.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")));
            Ok(())
        }
        "open" => {
            let p = base().join(format!("f{}", r.folders)).join(rest.trim_matches('"')); // an absolute path stays as it is
            if !p.is_dir() && !zip::browsable(&p) { return Err("no such folder".into()); }
            load(r.h, p);
            Ok(())
        }
        "view" => {
            let i = match rest { "details" => ZOOM_DETAILS, "tree" => 1, "list" => 2, "icons" => ZOOM_ICONS, _ => return Err("details, tree, list or icons".into()) };
            set_zoom(r.h, i, true);
            Ok(())
        }
        "key" => {
            let combo = args.first().ok_or("which key?")?;
            let times = args.get(1).map_or(Ok(1), |n| n.parse::<u32>().map_err(|_| "times must be a number"))?;
            r.held = keys(combo, times)?;
            Ok(())
        }
        "close" => { PostMessageW(r.h, WM_SYSCOMMAND, SC_CLOSE as usize, 0); Ok(()) }
        "type" => {
            let to = target();
            for u in rest.trim_matches('"').encode_utf16() { PostMessageW(to, WM_CHAR, u as usize, 1); }
            Ok(())
        }
        "check" => {
            let [name, op, want] = args else { return Err("check <field> ==|!=|has <value>".into()) };
            let got = field(name).ok_or("no such field")?;
            let pass = match op.as_str() { "==" => &got == want, "!=" => &got != want, "has" => got.contains(want.as_str()), _ => return Err("==, != or has".into()) };
            r.checks += 1;
            if pass {
                say(&format!("  ok    {name} {op} \"{want}\""));
            } else {
                r.failed += 1;
                say(&format!("  FAIL  line {}: {name} {op} \"{want}\": it is \"{got}\"", r.at));
            }
            Ok(())
        }
        "dump" => {
            for f in FIELDS { say(&format!("  {f:7} {}", field(f).unwrap_or_default())); }
            Ok(())
        }
        "screenshot" => {
            let d = root().join("shots");
            let _ = fs::create_dir_all(&d);
            let p = d.join(format!("{}.png", if rest.is_empty() { "shot" } else { rest.trim_matches('"') }));
            shot(r.h, &p)?;
            say(&format!("  shot  {}", p.display()));
            Ok(())
        }
        "wait" => {
            let ms = rest.parse::<u64>().map_err(|_| "wait <ms>")?;
            r.wait_until = Instant::now() + Duration::from_millis(ms);
            Ok(())
        }
        _ => Err("unknown step".into()),
    }
}

const FIELDS: [&str; 13] = ["dir", "view", "names", "count", "focus", "picked", "ring", "filter", "status", "tabs", "tab", "typing", "marks"];

/// What the window shows now, by a field's name.
fn field(name: &str) -> Option<String> {
    let (list, edit, dir, names, tabs, active) = ST.with_borrow(|st| (st.list, st.edit, st.dir.clone(), st.rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>(), st.tabs.len(), st.active));
    let (focus, picked, ring) = glist::probe();
    let name_of = |i: usize| names.get(i).cloned().unwrap_or_default();
    Some(match name {
        "dir" => dir.display().to_string(),
        "view" => view_name().to_string(),
        "names" => names.join(", "),
        "count" => names.len().to_string(),
        "focus" => focus.map(name_of).unwrap_or_default(),
        "picked" => picked.into_iter().map(name_of).collect::<Vec<_>>().join(", "),
        "ring" => if ring { "yes" } else { "no" }.into(),
        "filter" => FILT.with_borrow(|f| f.text.clone()),
        "status" => status_text(),
        "tabs" => tabs.to_string(),
        "tab" => (active + 1).to_string(),
        "marks" => ui::nav_marks().join(", "),
        "typing" => {
            let f = unsafe { GetFocus() };
            if f.is_null() { "none" } else if f == list || f == glist::hwnd() { "list" } else if f == filter_edit() { "filter" } else if f == edit { "address" } else { "other" }.into()
        }
        _ => return None,
    })
}

/// Where keys go: the focused window, else the list.
fn target() -> HWND {
    let f = unsafe { GetFocus() };
    if !f.is_null() { f } else if glist::active() { glist::hwnd() } else { ST.with_borrow(|st| st.list) }
}

fn vk_of(k: &str) -> Option<(u32, bool)> {
    let b = k.as_bytes();
    if b.len() == 1 && (b[0].is_ascii_alphanumeric()) { return Some((b[0].to_ascii_uppercase() as u32, false)); }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()).filter(|n| (1..=12).contains(n)) { return Some((0x6F + n, false)); }
    Some(match k {
        "enter" => (0x0D, false),
        "esc" | "escape" => (0x1B, false),
        "space" => (0x20, false),
        "tab" => (0x09, false),
        "backspace" => (0x08, false),
        "delete" | "del" => (0x2E, true),
        "insert" | "ins" => (0x2D, true),
        "home" => (0x24, true),
        "end" => (0x23, true),
        "pgup" | "pageup" => (0x21, true),
        "pgdn" | "pagedown" => (0x22, true),
        "left" => (0x25, true),
        "up" => (0x26, true),
        "right" => (0x27, true),
        "down" => (0x28, true),
        "apps" | "menu" => (0x5D, true),
        "plus" => (0xBB, false),
        "minus" => (0xBD, false),
        "comma" => (0xBC, false),
        _ => return None,
    })
}

fn lparam(vk: u32, ext: bool, up: bool, alt: bool) -> isize {
    let scan = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) } as isize;
    1 | scan << 16 | (ext as isize) << 24 | (alt as isize) << 29 | if up { 3 << 30 } else { 0 }
}

const MODS: [(u8, u32, u32); 3] = [(CTRL, 0x11, 0xA2), (SHIFT, 0x10, 0xA0), (ALT, 0x12, 0xA4)]; // (bit, VK_CONTROL.., VK_LCONTROL..)

/// The thread's key state with these modifiers down (or up).
unsafe fn hold(mods: u8, down: bool) {
    let mut ks = [0u8; 256];
    GetKeyboardState(ks.as_mut_ptr());
    for (bit, vk, left) in MODS {
        if mods & bit != 0 {
            let v = if down { 0x80 } else { 0 };
            ks[vk as usize] = v;
            ks[left as usize] = v;
        }
    }
    SetKeyboardState(ks.as_ptr());
}

/// Presses `combo` (`ctrl+shift+right`) `times` times. Returns the modifiers still held: let go at the next tick.
unsafe fn keys(combo: &str, times: u32) -> Result<u8, String> {
    let parts: Vec<&str> = combo.split('+').collect();
    let (key, mods_s) = parts.split_last().ok_or("which key?")?;
    let mut mods = 0;
    for m in mods_s {
        mods |= match *m { "ctrl" => CTRL, "shift" => SHIFT, "alt" => ALT, _ => return Err(format!("unknown modifier {m}")) };
    }
    let (vk, ext) = vk_of(key).ok_or_else(|| format!("unknown key {key}"))?;
    let to = target();
    let alt = mods & ALT != 0;
    let (down, up) = if alt { (WM_SYSKEYDOWN, WM_SYSKEYUP) } else { (WM_KEYDOWN, WM_KEYUP) };
    hold(mods, true);
    for (bit, mvk, _) in MODS {
        if mods & bit != 0 { PostMessageW(to, if bit == ALT { WM_SYSKEYDOWN } else { WM_KEYDOWN }, mvk as usize, lparam(mvk, false, false, bit == ALT)); }
    }
    for _ in 0..times {
        PostMessageW(to, down, vk as usize, lparam(vk, ext, false, alt));
        PostMessageW(to, up, vk as usize, lparam(vk, ext, true, alt));
    }
    Ok(mods)
}

/// Lets go of the modifiers `key` held.
unsafe fn release(mods: u8) {
    let to = target();
    let alt = mods & ALT != 0;
    for (bit, vk, _) in MODS {
        if mods & bit != 0 { PostMessageW(to, if alt && bit != ALT { WM_SYSKEYUP } else { WM_KEYUP }, vk as usize, lparam(vk, false, true, alt && bit != ALT)); }
    }
    hold(mods, false);
}

/// The window as a PNG (drawn by PrintWindow with everything the compositor shows, so the GPU list too).
unsafe fn shot(h: HWND, path: &Path) -> Result<(), String> {
    let mut rc: RECT = std::mem::zeroed();
    GetWindowRect(h, &mut rc);
    let (w, ht) = (rc.right - rc.left, rc.bottom - rc.top);
    if w <= 0 || ht <= 0 { return Err("the window has no size".into()); }
    let sdc = GetDC(ptr::null_mut());
    let mdc = CreateCompatibleDC(sdc);
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -ht, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB, ..std::mem::zeroed() };
    let mut bits: *mut std::ffi::c_void = ptr::null_mut();
    let bmp = CreateDIBSection(sdc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
    let mut px = vec![];
    if !bmp.is_null() && !bits.is_null() {
        let old = SelectObject(mdc, bmp);
        let ok = PrintWindow(h, mdc, 2); // PW_RENDERFULLCONTENT
        if ok != 0 {
            px = std::slice::from_raw_parts(bits as *const u8, (w * ht * 4) as usize).to_vec();
            for a in px.iter_mut().skip(3).step_by(4) { *a = 255; }
        }
        SelectObject(mdc, old);
        DeleteObject(bmp);
    }
    DeleteDC(mdc);
    ReleaseDC(ptr::null_mut(), sdc);
    if px.is_empty() { return Err("the window could not be drawn".into()); }
    png(path, w as u32, ht as u32, &px).map_err(|e| e.to_string())
}

unsafe fn png(path: &Path, w: u32, h: u32, bgra: &[u8]) -> windows::core::Result<()> {
    use windows::Win32::{Graphics::Imaging::*, System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance}};
    let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let stream = f.CreateStream()?;
    let wpath: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    stream.InitializeFromFilename(windows::core::PCWSTR(wpath.as_ptr()), 0x4000_0000)?; // GENERIC_WRITE
    let enc = f.CreateEncoder(&GUID_ContainerFormatPng, ptr::null())?;
    enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
    let mut frame = None;
    enc.CreateNewFrame(&mut frame, ptr::null_mut())?;
    let frame = frame.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))?;
    frame.Initialize(None)?;
    frame.SetSize(w, h)?;
    let mut fmt = GUID_WICPixelFormat32bppBGRA;
    frame.SetPixelFormat(&mut fmt)?;
    frame.WritePixels(h, w * 4, bgra)?;
    frame.Commit()?;
    enc.Commit()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_keep_quoted_text_together() {
        assert_eq!(words(r#"check picked == "a.txt, c.txt""#), ["check", "picked", "==", "a.txt, c.txt"]);
        assert_eq!(words(r#"check filter == """#), ["check", "filter", "==", ""]);
        assert_eq!(words("key  ctrl+right   2"), ["key", "ctrl+right", "2"]);
    }

    #[test]
    fn key_names() {
        assert_eq!(vk_of("a"), Some((0x41, false)));
        assert_eq!(vk_of("7"), Some((0x37, false)));
        assert_eq!(vk_of("f5"), Some((0x74, false)));
        assert_eq!(vk_of("right"), Some((0x27, true)));
        assert_eq!(vk_of("f13"), None);
        assert_eq!(vk_of("nope"), None);
    }
}

/// A zip archive (stored, nothing compressed) holding `entries`: files with "x" in them, folders for a trailing `/`.
fn zip_bytes(entries: &[String]) -> Vec<u8> {
    fn crc32(d: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in d {
            c ^= b as u32;
            for _ in 0..8 { c = if c & 1 != 0 { c >> 1 ^ 0xEDB8_8320 } else { c >> 1 }; }
        }
        !c
    }
    let (mut out, mut cd) = (vec![], vec![]);
    let le16 = |v: &mut Vec<u8>, x: u16| v.extend(x.to_le_bytes());
    let le32 = |v: &mut Vec<u8>, x: u32| v.extend(x.to_le_bytes());
    for e in entries {
        let name = e.replace('\\', "/");
        let data: &[u8] = if name.ends_with('/') { b"" } else { b"x" };
        let (crc, at) = (crc32(data), out.len() as u32);
        // local header, then the central directory entry for it; time 2026-01-01 00:00
        for (v, central) in [(&mut out, false), (&mut cd, true)] {
            le32(v, if central { 0x0201_4b50 } else { 0x0403_4b50 });
            if central { le16(v, 20); }
            for x in [20, 0x0800, 0, 0, 0x5C21] { le16(v, x); } // version, UTF-8 names, stored, time, date
            for x in [crc, data.len() as u32, data.len() as u32] { le32(v, x); }
            le16(v, name.len() as u16);
            le16(v, 0);
            if central {
                for x in [0, 0, 0] { le16(v, x); }
                le32(v, if name.ends_with('/') { 0x10 } else { 0 });
                le32(v, at);
            }
            v.extend(name.as_bytes());
            if !central { v.extend(data); }
        }
    }
    let (n, at, len) = (entries.len() as u16, out.len() as u32, cd.len() as u32);
    out.extend(cd);
    le32(&mut out, 0x0605_4b50);
    for x in [0, 0, n, n] { le16(&mut out, x); }
    le32(&mut out, len);
    le32(&mut out, at);
    le16(&mut out, 0);
    out
}
