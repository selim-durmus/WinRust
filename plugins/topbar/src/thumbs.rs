// Window previews over an app button, as on the Windows 11 taskbar: one card per window of the app with its icon, title,
// a close button and a live picture of the window. DWM draws the pictures itself (DwmRegisterThumbnail) straight into the
// popup on the GPU: the bar copies no pixels, and a playing video keeps playing in its card. The popup and its thumbnails
// exist only while the pointer rests on the button or on the popup; once hidden nothing of it runs.
use super::*;
use windows_sys::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE, DwmQueryThumbnailSourceSize, DwmRegisterThumbnail,
    DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};

// logical px (sc() applied where used)
const PAD: i32 = 6; // around the cards, inside the popup
const GAP: i32 = 4; // between cards
const IN: i32 = 8; // inside a card
const HEAD: i32 = 24; // title row: icon, title, close button
const TW: i32 = 208; // the largest a picture gets
const TH: i32 = 128;
const MIN_W: i32 = 136; // a card is at least this wide so its title stays readable (tall windows get narrow pictures)
const LEAVE_MS: u64 = 300; // the pointer may be away from the button and the popup this long (crossing the gap)

struct Item {
    w: HWND,
    thumb: isize, // DWM thumbnail id, 0 = none (the window gives no picture: its icon is drawn instead)
    icon: HICON,
    title: String,
    card: RECT,  // client coordinates
    pic: RECT,   // where the picture goes
    close: RECT, // the close button (shown while the card is hovered)
}

thread_local! {
    static WND: Cell<HWND> = const { Cell::new(null_mut()) };
    static ITEMS: RefCell<Vec<Item>> = const { RefCell::new(Vec::new()) };
    static BTN: Cell<i32> = const { Cell::new(-1) }; // the bar button the popup belongs to, -1 = hidden
    static ANCHOR: Cell<RECT> = const { Cell::new(RECT { left: 0, top: 0, right: 0, bottom: 0 }) }; // that button on screen
    static HOVER: Cell<(i32, bool)> = const { Cell::new((-1, false)) }; // hovered card, and whether on its close button
    static AWAY: Cell<u64> = const { Cell::new(0) }; // when the pointer left the button and the popup, 0 = it is on them
    static PRESS: Cell<(i32, bool)> = const { Cell::new((-1, false)) }; // where the left button went down
    // the order windows were first seen in: the cards keep it (the bar's own lists follow the z-order, which changes on
    // every switch, so the cards would jump around)
    static SEEN: RefCell<(HashMap<isize, u64>, u64)> = RefCell::new((HashMap::new(), 0));
}

pub unsafe fn init(hi: HINSTANCE) {
    let c = wide("topbar_thumbs");
    RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc_), hInstance: hi, hCursor: LoadCursorW(null_mut(), IDC_ARROW), lpszClassName: c.as_ptr(), ..zeroed() });
    WND.set(CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, c.as_ptr(), null(), WS_POPUP, 0, 0, 1, 1, null_mut(), null_mut(), hi, null()));
}

/// Notes the open windows (called on every refresh), so new ones go to the end of a popup and closed ones are forgotten.
pub fn seen(wins: &[HWND]) {
    SEEN.with_borrow_mut(|(m, next)| {
        m.retain(|k, _| wins.contains(&(*k as HWND)));
        for &w in wins {
            m.entry(w as isize).or_insert_with(|| {
                *next += 1;
                *next
            });
        }
    });
}

/// The bar button whose previews are up, or -1.
pub fn open_for() -> i32 {
    BTN.get()
}

/// Shows the previews of `wins` (the windows of bar button `btn`, at `anchor` on screen) above the button. Already up for
/// the same windows: nothing changes.
pub unsafe fn show(btn: i32, wins: &[HWND], anchor: RECT) {
    let hw = WND.get();
    if hw.is_null() || wins.is_empty() {
        return hide();
    }
    let mut wins = wins.to_vec();
    SEEN.with_borrow(|(m, _)| wins.sort_by_key(|w| m.get(&(*w as isize)).copied().unwrap_or(u64::MAX)));
    ANCHOR.set(anchor);
    AWAY.set(0);
    if BTN.get() == btn && ITEMS.with_borrow(|it| it.iter().map(|i| i.w).eq(wins.iter().copied())) {
        return;
    }
    drop_thumbs();
    BTN.set(btn);
    HOVER.set((-1, false));
    PRESS.set((-1, false));
    let mut items: Vec<(Item, (i32, i32))> = wins
        .iter()
        .map(|&w| {
            let mut id = 0isize;
            if DwmRegisterThumbnail(hw, w, &mut id) != 0 {
                id = 0;
            }
            let item = Item { w, thumb: id, icon: win_icon(w), title: title(w), card: zeroed(), pic: zeroed(), close: zeroed() };
            (item, source_size(w, id))
        })
        .collect();
    // card size: the picture box shrinks when the row would not fit on the screen
    let room = screen().0 - sc(16) - sc(2 * PAD) - (items.len() as i32 - 1).max(0) * sc(GAP);
    let fit = |k: f32| -> Vec<(i32, i32)> {
        let (bw, bh) = ((sc(TW) as f32 * k) as i32, (sc(TH) as f32 * k) as i32);
        items.iter().map(|(_, (sw, sh))| pic_size(*sw, *sh, bw, bh)).collect()
    };
    let card_w = |p: &[(i32, i32)], k: f32| -> i32 { p.iter().map(|&(pw, _)| (pw.max((sc(MIN_W) as f32 * k) as i32)) + 2 * sc(IN)).sum() };
    let mut k = 1.0f32;
    let mut pics = fit(k);
    let w0 = card_w(&pics, k);
    if w0 > room && w0 > 0 {
        k = (room as f32 / w0 as f32).max(0.3);
        pics = fit(k);
    }
    let bh = (sc(TH) as f32 * k) as i32;
    let card_h = sc(IN) + sc(HEAD) + sc(6) + bh + sc(IN);
    let mut x = sc(PAD);
    for ((it, _), &(pw, ph)) in items.iter_mut().zip(&pics) {
        let cw = pw.max((sc(MIN_W) as f32 * k) as i32) + 2 * sc(IN);
        it.card = RECT { left: x, top: sc(PAD), right: x + cw, bottom: sc(PAD) + card_h };
        let box_top = it.card.top + sc(IN) + sc(HEAD) + sc(6);
        let (px, py) = (x + (cw - pw) / 2, box_top + (bh - ph) / 2);
        it.pic = RECT { left: px, top: py, right: px + pw, bottom: py + ph };
        let ct = it.card.top + sc(IN);
        it.close = RECT { left: it.card.right - sc(IN) - sc(HEAD), top: ct, right: it.card.right - sc(IN), bottom: ct + sc(HEAD) };
        x += cw + sc(GAP);
    }
    let (w, h) = (x - sc(GAP) + sc(PAD), card_h + 2 * sc(PAD));
    let cx = (anchor.left + anchor.right) / 2;
    let px = (cx - w / 2).clamp(sc(4), (screen().0 - w - sc(4)).max(sc(4)));
    ITEMS.set(items.into_iter().map(|(i, _)| i).collect());
    place_thumbs();
    SetWindowRgn(hw, CreateRoundRectRgn(0, 0, w + 1, h + 1, rr(10), rr(10)), 1);
    SetWindowPos(hw, HWND_TOPMOST, px, pop_y(h), w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    InvalidateRect(hw, null(), 0);
    SetTimer(hw, 1, 100, None);
}

pub unsafe fn hide() {
    let hw = WND.get();
    if BTN.replace(-1) < 0 || hw.is_null() {
        return;
    }
    KillTimer(hw, 1);
    ShowWindow(hw, SW_HIDE);
    drop_thumbs();
}

unsafe fn drop_thumbs() {
    for it in ITEMS.take() {
        if it.thumb != 0 {
            DwmUnregisterThumbnail(it.thumb);
        }
    }
}

unsafe fn title(w: HWND) -> String {
    let mut b = [0u16; 256];
    let n = GetWindowTextW(w, b.as_mut_ptr(), 256).max(0) as usize;
    String::from_utf16_lossy(&b[..n])
}

/// Size of the window's picture: what DWM reports, or for a minimized window its restored size (DWM reports the
/// minimized stub then).
unsafe fn source_size(w: HWND, id: isize) -> (i32, i32) {
    if IsIconic(w) != 0 {
        let mut p: WINDOWPLACEMENT = zeroed();
        p.length = size_of::<WINDOWPLACEMENT>() as u32;
        if GetWindowPlacement(w, &mut p) != 0 {
            let r = p.rcNormalPosition;
            return (r.right - r.left, r.bottom - r.top);
        }
    }
    let mut s = SIZE { cx: 0, cy: 0 };
    if id != 0 && DwmQueryThumbnailSourceSize(id, &mut s) == 0 && s.cx > 0 && s.cy > 0 {
        return (s.cx, s.cy);
    }
    let mut r: RECT = zeroed();
    GetWindowRect(w, &mut r);
    (r.right - r.left, r.bottom - r.top)
}

/// A `sw` x `sh` picture fitted into `bw` x `bh`, never enlarged.
fn pic_size(sw: i32, sh: i32, bw: i32, bh: i32) -> (i32, i32) {
    if sw <= 0 || sh <= 0 {
        return (bw, bh);
    }
    let k = (bw as f32 / sw as f32).min(bh as f32 / sh as f32).min(1.0);
    (((sw as f32 * k).round() as i32).max(1), ((sh as f32 * k).round() as i32).max(1))
}

unsafe fn place_thumbs() {
    ITEMS.with_borrow(|items| {
        for it in items.iter().filter(|i| i.thumb != 0) {
            let p = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: it.pic,
                rcSource: zeroed(),
                opacity: 255,
                fVisible: 1,
                fSourceClientAreaOnly: 0,
            };
            DwmUpdateThumbnailProperties(it.thumb, &p);
        }
    });
}

/// Every 100 ms while up: hides once the pointer has been off the button and the popup for a moment, follows the
/// button's windows (one closed, one opened) and their titles.
unsafe fn tick(hw: HWND) {
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    let mut r: RECT = zeroed();
    GetWindowRect(hw, &mut r);
    let a = ANCHOR.get();
    // the button, the popup and the gap between them (the box around both)
    let zone = RECT { left: r.left.min(a.left), top: r.top.min(a.top), right: r.right.max(a.right), bottom: r.bottom.max(a.bottom) };
    let inside = |r: &RECT| pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom;
    if inside(&zone) && !fly::any_open() {
        AWAY.set(0);
    } else if AWAY.get() == 0 {
        AWAY.set(now_ms());
    } else if now_ms() - AWAY.get() > LEAVE_MS || fly::any_open() {
        return hide();
    }
    let btn = BTN.get();
    let wins = BTNS.with_borrow(|b| b.get(btn as usize).map(|b| b.wins.clone())).unwrap_or_default();
    if wins.is_empty() {
        return hide();
    }
    let same = ITEMS.with_borrow(|it| it.len() == wins.len() && it.iter().all(|i| wins.contains(&i.w)));
    if !same {
        BTN.set(-2); // makes show() build the cards again
        return show(btn, &wins, a);
    }
    let changed = ITEMS.with_borrow_mut(|it| {
        let mut c = false;
        for i in it.iter_mut() {
            let t = title(i.w);
            if t != i.title {
                i.title = t;
                c = true;
            }
        }
        c
    });
    if changed {
        InvalidateRect(hw, null(), 0);
    }
}

/// Whether screen point `pt` is on the popup.
pub unsafe fn contains(pt: POINT) -> bool {
    let mut r: RECT = zeroed();
    BTN.get() >= 0 && GetWindowRect(WND.get(), &mut r) != 0 && pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
}

/// A drag from another app over the popup (it gets no mouse messages then): lights the card under screen point `pt` and
/// returns its window (null when none). None = the drag left the popup.
pub unsafe fn drag_over(pt: Option<POINT>) -> HWND {
    let hw = WND.get();
    let (n, w) = match pt {
        Some(mut p) if BTN.get() >= 0 => {
            ScreenToClient(hw, &mut p);
            AWAY.set(0);
            let n = hit(p.x, p.y).0;
            (n, ITEMS.with_borrow(|it| it.get(n as usize).map_or(null_mut(), |i| i.w)))
        }
        _ => (-1, null_mut()),
    };
    if HOVER.replace((n, false)) != (n, false) {
        InvalidateRect(hw, null(), 0);
    }
    w
}

/// The card under client point (x, y), and whether the point is on its close button.
fn hit(x: i32, y: i32) -> (i32, bool) {
    let inside = |r: &RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
    ITEMS.with_borrow(|it| it.iter().position(|i| inside(&i.card)).map_or((-1, false), |n| (n as i32, inside(&it[n].close))))
}

unsafe fn paint(hw: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let dc = BeginPaint(hw, &mut ps);
    let mut r: RECT = zeroed();
    GetClientRect(hw, &mut r);
    let mem = CreateCompatibleDC(dc);
    let bmp = CreateCompatibleBitmap(dc, r.right, r.bottom);
    let ob = SelectObject(mem, bmp);
    fill(mem, r, pal().line, rr(10));
    fill(mem, RECT { left: 1, top: 1, right: r.right - 1, bottom: r.bottom - 1 }, pal().bg, rr(10));
    let font = CreateFontW(-sc(12), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(ui_face()).as_ptr());
    let glyphs = CreateFontW(-sc(10), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(winrust_common::style::icon_face()).as_ptr());
    let of = SelectObject(mem, font);
    SetBkMode(mem, TRANSPARENT as i32);
    let (hov, on_x) = HOVER.get();
    let fg = GetForegroundWindow();
    ITEMS.with_borrow(|items| {
        for (n, it) in items.iter().enumerate() {
            let hot = n as i32 == hov;
            if hot || it.w == fg {
                fill(mem, it.card, if hot { pal().hover } else { mix(pal().bg, pal().hover, 0.5) }, rr(8));
            }
            let (l, t) = (it.card.left + sc(IN), it.card.top + sc(IN));
            let isz = sc(16);
            if !it.icon.is_null() {
                DrawIconEx(mem, l, t + (sc(HEAD) - isz) / 2, it.icon, isz, isz, 0, null_mut(), DI_NORMAL);
            }
            let right = if hot { it.close.left - sc(4) } else { it.card.right - sc(IN) };
            text(mem, &it.title, RECT { left: l + isz + sc(8), top: t, right, bottom: t + sc(HEAD) }, pal().text, DT_LEFT);
            if hot {
                if on_x {
                    fill(mem, it.close, BAD, rr(6));
                }
                SelectObject(mem, glyphs);
                text(mem, "\u{E8BB}", it.close, if on_x { rgb(255, 255, 255) } else { pal().text }, DT_CENTER);
                SelectObject(mem, font);
            }
            if it.thumb == 0 {
                // no picture from DWM: the app's icon in the middle of where it would be
                let p = it.pic;
                let s = sc(32);
                fill(mem, p, mix(pal().bg, pal().hover, 0.7), rr(6));
                if !it.icon.is_null() {
                    DrawIconEx(mem, (p.left + p.right - s) / 2, (p.top + p.bottom - s) / 2, it.icon, s, s, 0, null_mut(), DI_NORMAL);
                }
            }
        }
    });
    SelectObject(mem, of);
    DeleteObject(font);
    DeleteObject(glyphs);
    BitBlt(dc, 0, 0, r.right, r.bottom, mem, 0, 0, SRCCOPY);
    SelectObject(mem, ob);
    DeleteObject(bmp);
    DeleteDC(mem);
    EndPaint(hw, &ps);
}

/// Brings the card's window to the front (restored if minimized) and closes the popup.
unsafe fn activate(w: HWND) {
    hide();
    if IsIconic(w) != 0 {
        ShowWindow(w, SW_RESTORE);
    }
    force_fg(w);
}

unsafe extern "system" fn proc_(hw: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = ((lp & 0xffff) as i16 as i32, (lp >> 16 & 0xffff) as i16 as i32);
    match msg {
        WM_PAINT => paint(hw),
        WM_ERASEBKGND => return 1,
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
        WM_TIMER if wp == 1 => tick(hw),
        WM_MOUSEMOVE => {
            let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hw, dwHoverTime: 0 };
            TrackMouseEvent(&mut tme);
            AWAY.set(0);
            let h = hit(x, y);
            if HOVER.replace(h) != h {
                InvalidateRect(hw, null(), 0);
            }
        }
        WM_MOUSELEAVE => {
            HOVER.set((-1, false));
            InvalidateRect(hw, null(), 0);
        }
        WM_LBUTTONDOWN | WM_MBUTTONDOWN => PRESS.set(hit(x, y)),
        WM_LBUTTONUP | WM_MBUTTONUP => {
            let (n, on_x) = hit(x, y);
            if n >= 0 && n == PRESS.replace((-1, false)).0 {
                let w = ITEMS.with_borrow(|it| it[n as usize].w);
                if on_x || msg == WM_MBUTTONUP {
                    close_window(w); // the next tick drops its card (or the popup, if it was the last)
                } else {
                    activate(w);
                }
            }
        }
        _ => return DefWindowProcW(hw, msg, wp, lp),
    }
    0
}

#[cfg(test)]
mod tests {
    use super::pic_size;

    #[test]
    fn pictures_fit_the_box_and_keep_their_shape() {
        assert_eq!(pic_size(1920, 1080, 208, 128), (208, 117)); // wide: limited by the width
        assert_eq!(pic_size(800, 1200, 208, 128), (85, 128)); // tall: limited by the height
        assert_eq!(pic_size(100, 50, 208, 128), (100, 50)); // small windows are not blown up
        assert_eq!(pic_size(0, 0, 208, 128), (208, 128));
    }
}
