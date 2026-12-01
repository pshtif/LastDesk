// Created by Peter @sHTiF Stefcek
//! The hidden tray icons: a small panel the chevron beside the bar's tray icons opens. Its icons
//! work like the bar's (click, right-click, double-click, hover reach the app the same way).
//! Dragging an icon from here onto a bar pins it there; the bar does the opposite. Also the
//! "ghost" that follows the cursor while a tray icon is dragged, from either side.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::ui;

const CLASS: PCWSTR = w!("LastDeskTrayPanel");
const GHOST_CLASS: PCWSTR = w!("LastDeskTrayGhost");
const TIP_TIMER: usize = 1;
const WM_MOUSELEAVE: u32 = 0x02A3;
const COLS: usize = 5;

struct Panel {
    hwnd: HWND,
    /// The bar it was opened from (repainted when it closes: the chevron turns back).
    bar: HWND,
    anchor: RECT,
    above: bool,
    scale: f32,
    mon: RECT,
    /// The hidden icons: (owner hwnd, uid, key, rect in the panel).
    items: Vec<(u32, u32, String, RECT)>,
    hover: Option<usize>,
    /// Pressed on an icon: (index, where, dragging yet).
    drag: Option<(usize, POINT, bool)>,
    tracking: bool,
}

thread_local! {
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
    static CLOSED_AT: RefCell<Option<Instant>> = const { RefCell::new(None) };
    static GHOST: RefCell<(HWND, HICON, i32)> = const { RefCell::new((HWND(std::ptr::null_mut()), HICON(std::ptr::null_mut()), 0)) };
}

fn register() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(panel_proc), hInstance: hinst, lpszClassName: CLASS, hCursor: cursor, style: CS_DBLCLKS, ..Default::default() });
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(ghost_proc), hInstance: hinst, lpszClassName: GHOST_CLASS, ..Default::default() });
    });
}

fn cursor() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

pub fn is_open() -> bool {
    PANEL.with(|p| p.borrow().is_some())
}

/// The panel on screen, while it's open.
pub fn screen_rect() -> Option<RECT> {
    let hwnd = PANEL.with(|p| p.borrow().as_ref().map(|p| p.hwnd))?;
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some(r)
}

/// The chevron was clicked: open the panel for these hidden icons, or close it.
/// `anchor`: the chevron on screen; `above`: open above it (bar at the bottom).
pub fn toggle(bar: HWND, anchor: RECT, above: bool, scale: f32, mon: RECT, hidden: Vec<crate::tray::Item>) {
    if is_open() {
        close();
        return;
    }
    // The click that just closed it (by taking the focus away) isn't one to open it again.
    if CLOSED_AT.with(|c| c.borrow().is_some_and(|t| t.elapsed() < Duration::from_millis(250))) {
        return;
    }
    if hidden.is_empty() {
        return;
    }
    register();
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
    let Ok(hwnd) = (unsafe { CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST, CLASS, w!(""), WS_POPUP, 0, 0, 10, 10, None, None, hinst, None) }) else { return };
    unsafe {
        // Rounded corners (DWMWA_WINDOW_CORNER_PREFERENCE = 33, DWMWCP_ROUND = 2).
        let round: u32 = 2;
        let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(33), &round as *const u32 as *const _, 4);
    }
    PANEL.with(|p| *p.borrow_mut() = Some(Panel { hwnd, bar, anchor, above, scale, mon, items: Vec::new(), hover: None, drag: None, tracking: false }));
    layout(hidden);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = InvalidateRect(bar, None, false);
    }
}

/// The icons changed (or which are hidden): the panel follows, and closes when none are left.
pub fn refresh(hidden: &[String], order: &[String]) {
    if !is_open() || PANEL.with(|p| p.borrow().as_ref().is_some_and(|p| p.drag.is_some_and(|d| d.2))) {
        return;
    }
    let (_, hid) = crate::tray::split(hidden, order);
    if hid.is_empty() {
        close();
    } else {
        layout(hid);
    }
}

/// Places the icons in rows of up to five and sizes the panel around them, centred on the
/// chevron (kept on the monitor), just off the bar.
fn layout(hidden: Vec<crate::tray::Item>) {
    PANEL.with(|p| {
        let mut p = p.borrow_mut();
        let Some(p) = p.as_mut() else { return };
        let s = |v: f32| (v * p.scale).round() as i32;
        let (cell, pad, gap) = (s(32.0), s(6.0), s(2.0));
        let n = hidden.len();
        let cols = n.clamp(1, COLS);
        let rows = n.div_ceil(COLS).max(1);
        p.items = hidden
            .into_iter()
            .enumerate()
            .map(|(i, it)| {
                let (c, r) = ((i % COLS) as i32, (i / COLS) as i32);
                let left = pad + c * (cell + gap);
                let top = pad + r * (cell + gap);
                (it.hwnd, it.uid, it.key, RECT { left, top, right: left + cell, bottom: top + cell })
            })
            .collect();
        p.hover = None;
        let w = pad * 2 + cols as i32 * cell + (cols as i32 - 1) * gap;
        let h = pad * 2 + rows as i32 * cell + (rows as i32 - 1) * gap;
        let x = ((p.anchor.left + p.anchor.right) / 2 - w / 2).clamp(p.mon.left + s(4.0), (p.mon.right - w - s(4.0)).max(p.mon.left));
        let y = if p.above { p.anchor.top - h - s(8.0) } else { p.anchor.bottom + s(8.0) };
        unsafe {
            let _ = SetWindowPos(p.hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
            let _ = InvalidateRect(p.hwnd, None, false);
        }
    });
}

pub fn close() {
    let Some(p) = PANEL.with(|p| p.borrow_mut().take()) else { return };
    CLOSED_AT.with(|c| *c.borrow_mut() = Some(Instant::now()));
    crate::bar::hide_tip();
    ghost(None, 1.0);
    unsafe {
        let _ = DestroyWindow(p.hwnd);
        let _ = InvalidateRect(p.bar, None, false);
    }
}

fn item_at(p: &Panel, x: i32, y: i32) -> Option<usize> {
    p.items.iter().position(|(_, _, _, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
}

/// The icon under the cursor, for a click: (owner, uid).
fn target(x: i32, y: i32) -> Option<(u32, u32)> {
    PANEL.with(|p| {
        let p = p.borrow();
        let p = p.as_ref()?;
        item_at(p, x, y).map(|i| (p.items[i].0, p.items[i].1))
    })
}

unsafe extern "system" fn panel_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let xy = || ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint(hwnd, hdc);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        // Clicked away, or an app's window / menu came up: gone, like Windows' own panel.
        WM_ACTIVATE if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE => {
            if !PANEL.with(|p| p.borrow().as_ref().is_some_and(|p| p.drag.is_some())) {
                close();
            }
            LRESULT(0)
        }
        WM_KEYDOWN if wp.0 as u16 == VK_ESCAPE.0 => {
            close();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy();
            mouse_move(hwnd, x, y);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            PANEL.with(|p| {
                if let Some(p) = p.borrow_mut().as_mut() {
                    p.tracking = false;
                    p.hover = None;
                }
            });
            crate::bar::hide_tip();
            let _ = KillTimer(hwnd, TIP_TIMER);
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIP_TIMER => {
            let _ = KillTimer(hwnd, TIP_TIMER);
            let tip = PANEL.with(|p| {
                let p = p.borrow();
                let p = p.as_ref()?;
                let i = p.hover?;
                let (hw, uid, _, r) = &p.items[i];
                let mut wr = RECT::default();
                let _ = GetWindowRect(p.hwnd, &mut wr);
                let y = if p.above { wr.top } else { wr.bottom };
                Some((crate::tray::tip(*hw, *uid), POINT { x: wr.left + (r.left + r.right) / 2, y }, p.scale, p.above))
            });
            if let Some((text, at, scale, above)) = tip {
                crate::bar::show_tip(&text, at, scale, above);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = xy();
            PANEL.with(|p| {
                if let Some(p) = p.borrow_mut().as_mut() {
                    if let Some(i) = item_at(p, x, y) {
                        p.drag = Some((i, cursor(), false));
                        let _ = SetCapture(hwnd);
                    }
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = xy();
            let drag = PANEL.with(|p| p.borrow_mut().as_mut().and_then(|p| p.drag.take()));
            let _ = ReleaseCapture();
            match drag {
                Some((i, _, true)) => {
                    ghost(None, 1.0);
                    let key = PANEL.with(|p| p.borrow().as_ref().and_then(|p| p.items.get(i).map(|it| it.2.clone())));
                    let at = cursor();
                    let inside = screen_rect().is_some_and(|r| at.x >= r.left && at.x < r.right && at.y >= r.top && at.y < r.bottom);
                    if let (Some(key), false) = (key, inside) {
                        // Pinned (when dropped on a bar); the panel follows through refresh().
                        let _ = crate::with_app(|a| a.tray_pin_at(&key, at));
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                }
                Some((_, _, false)) => {
                    if let Some((hw, uid)) = target(x, y) {
                        crate::bar::hide_tip();
                        crate::tray::click(hw, uid, crate::tray::Click::Left, cursor());
                    }
                }
                None => {}
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            // Lost mid-drag: dropped nowhere.
            let was = PANEL.with(|p| p.borrow_mut().as_mut().and_then(|p| p.drag.take()));
            if was.is_some_and(|d| d.2) {
                ghost(None, 1.0);
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP | WM_MBUTTONUP | WM_LBUTTONDBLCLK => {
            let (x, y) = xy();
            if let Some((hw, uid)) = target(x, y) {
                crate::bar::hide_tip();
                let kind = match msg {
                    WM_RBUTTONUP => crate::tray::Click::Right,
                    WM_MBUTTONUP => crate::tray::Click::Middle,
                    _ => crate::tray::Click::Double,
                };
                crate::tray::click(hw, uid, kind, cursor());
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn mouse_move(hwnd: HWND, x: i32, y: i32) {
    let mut hover_click: Option<(u32, u32)> = None;
    let mut ghost_icon: Option<(u32, u32, f32)> = None;
    let dragging = PANEL.with(|p| {
        let mut p = p.borrow_mut();
        let Some(p) = p.as_mut() else { return false };
        if let Some((i, down, active)) = p.drag.as_mut() {
            let at = cursor();
            if !*active && ((at.x - down.x).abs() > (5.0 * p.scale) as i32 || (at.y - down.y).abs() > (5.0 * p.scale) as i32) {
                *active = true;
                if let Some(it) = p.items.get(*i) {
                    ghost_icon = Some((it.0, it.1, p.scale));
                }
            }
            if *active {
                return true;
            }
        }
        if !p.tracking {
            let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }
            p.tracking = true;
        }
        let h = item_at(p, x, y);
        if h != p.hover {
            p.hover = h;
            crate::bar::hide_tip();
            unsafe {
                let _ = KillTimer(hwnd, TIP_TIMER);
                if let Some(i) = h {
                    hover_click = Some((p.items[i].0, p.items[i].1));
                    SetTimer(hwnd, TIP_TIMER, 450, None);
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        false
    });
    if let Some((hw, uid, scale)) = ghost_icon {
        crate::bar::hide_tip();
        let icon = crate::tray::icons().into_iter().find(|i| i.hwnd == hw && i.uid == uid).map(|i| i.icon);
        ghost(icon, scale);
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
    if dragging {
        ghost_move();
    }
    if let Some((hw, uid)) = hover_click {
        crate::tray::click(hw, uid, crate::tray::Click::Hover, cursor());
    }
}

unsafe fn paint(hwnd: HWND, hdc: HDC) {
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right, rc.bottom);
    let mem = CreateCompatibleDC(hdc);
    let bmp = CreateCompatibleBitmap(hdc, w, h);
    let old = SelectObject(mem, bmp);
    let bg = CreateSolidBrush(ui::rgb(0x2A, 0x2B, 0x30));
    FillRect(mem, &rc, bg);
    let _ = DeleteObject(bg);
    PANEL.with(|p| {
        let p = p.borrow();
        let Some(p) = p.as_ref() else { return };
        let icons = crate::tray::icons();
        let sz = (16.0 * p.scale).round() as i32;
        let dragged = p.drag.filter(|d| d.2).map(|d| d.0);
        for (i, (hw, uid, _, r)) in p.items.iter().enumerate() {
            if dragged == Some(i) {
                continue;
            }
            if p.hover == Some(i) && dragged.is_none() {
                ui::fill_round(mem, *r, (6.0 * p.scale) as i32, ui::CELL);
            }
            if let Some(it) = icons.iter().find(|it| it.hwnd == *hw && it.uid == *uid) {
                let _ = DrawIconEx(mem, r.left + (r.right - r.left - sz) / 2, r.top + (r.bottom - r.top - sz) / 2, it.icon, sz, sz, 0, None, DI_NORMAL);
            }
        }
    });
    let _ = BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
    SelectObject(mem, old);
    let _ = DeleteObject(bmp);
    let _ = DeleteDC(mem);
}

// ---- the dragged icon following the cursor ----

/// Shows the ghost with this icon (None: hides it).
pub fn ghost(icon: Option<HICON>, scale: f32) {
    let Some(icon) = icon else {
        let h = GHOST.with(|g| g.borrow().0);
        if !h.is_invalid() {
            unsafe {
                let _ = ShowWindow(h, SW_HIDE);
            }
        }
        return;
    };
    register();
    let size = (30.0 * scale).round() as i32;
    let mut h = GHOST.with(|g| g.borrow().0);
    if h.is_invalid() {
        let hinst: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
        let Ok(nh) = (unsafe {
            CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED, GHOST_CLASS, w!(""), WS_POPUP, 0, 0, size, size, None, None, hinst, None)
        }) else { return };
        unsafe {
            let _ = SetLayeredWindowAttributes(nh, COLORREF(0), 225, LWA_ALPHA);
            let round: u32 = 2;
            let _ = DwmSetWindowAttribute(nh, DWMWINDOWATTRIBUTE(33), &round as *const u32 as *const _, 4);
        }
        h = nh;
    }
    GHOST.with(|g| *g.borrow_mut() = (h, icon, size));
    let at = cursor();
    unsafe {
        let _ = SetWindowPos(h, HWND_TOPMOST, at.x - size / 2, at.y - size / 2, size, size, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = InvalidateRect(h, None, false);
    }
}

pub fn ghost_move() {
    let (h, _, size) = GHOST.with(|g| *g.borrow());
    if h.is_invalid() {
        return;
    }
    let at = cursor();
    unsafe {
        let _ = SetWindowPos(h, HWND_TOPMOST, at.x - size / 2, at.y - size / 2, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE);
    }
}

unsafe extern "system" fn ghost_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let (_, icon, size) = GHOST.with(|g| *g.borrow());
            let rc = RECT { left: 0, top: 0, right: size, bottom: size };
            let bg = CreateSolidBrush(ui::CELL);
            FillRect(hdc, &rc, bg);
            let _ = DeleteObject(bg);
            let sz = size * 16 / 30;
            let _ = DrawIconEx(hdc, (size - sz) / 2, (size - sz) / 2, icon, sz, sz, 0, None, DI_NORMAL);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
