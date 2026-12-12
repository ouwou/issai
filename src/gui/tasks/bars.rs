//! The tabs, and the column headers with the totals above the names of the columns. Both are the
//! usual controls, drawn here: theirs know nothing of two lines, or of the dark.

use std::cell::Cell;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::DefSubclassProc;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::draw::{self, Hue};
use super::with_tasks;
use crate::gui::{theme, wide};

thread_local! {
    /// The tab and the header under the mouse, or -1, and the header held down.
    static HOT_TAB: Cell<i32> = const { Cell::new(-1) };
    static HOT_HEADER: Cell<i32> = const { Cell::new(-1) };
    static PRESSED: Cell<i32> = const { Cell::new(-1) };
}

unsafe fn tell_when_left(window: HWND) {
    unsafe {
        let mut track = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: window,
            dwHoverTime: 0,
        };
        TrackMouseEvent(&mut track);
    }
}

fn point(lparam: LPARAM) -> POINT {
    POINT { x: lparam as i16 as i32, y: (lparam >> 16) as i16 as i32 }
}

/// Whether to show where the keyboard is.
unsafe fn shows_focus(window: HWND) -> bool {
    unsafe { GetFocus() == window && SendMessageW(window, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS == 0 }
}

// ---- tabs

pub unsafe extern "system" fn tabs_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match message {
            WM_ERASEBKGND => return 1,
            WM_PAINT => {
                draw::paint(window, |dc, area| paint_tabs(window, dc, area));
                return 0;
            }
            WM_MOUSEMOVE | WM_MOUSELEAVE => {
                let mut hit = TCHITTESTINFO { pt: point(lparam), flags: 0 };
                let hot = if message == WM_MOUSELEAVE {
                    -1
                } else {
                    tell_when_left(window);
                    SendMessageW(window, TCM_HITTEST, 0, &mut hit as *mut _ as LPARAM) as i32
                };
                if HOT_TAB.replace(hot) != hot {
                    InvalidateRect(window, null(), 0);
                }
            }
            WM_SETFOCUS | WM_KILLFOCUS | WM_UPDATEUISTATE => {
                InvalidateRect(window, null(), 0);
            }
            WM_KEYDOWN if super::page_key(window, wparam as u16) => return 0,
            WM_CHAR if super::is_handled_char(wparam) => return 0,
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

unsafe fn paint_tabs(window: HWND, dc: HDC, area: RECT) {
    unsafe {
        let p = theme::palette();
        let dpi = GetDpiForWindow(window) as i32;
        let font = SendMessageW(window, WM_GETFONT, 0, 0) as HFONT;
        draw::fill(dc, &area, p.face);
        let line = RECT { top: area.bottom - 1, ..area };
        draw::fill(dc, &line, p.line);
        let chosen = SendMessageW(window, TCM_GETCURSEL, 0, 0) as i32;
        for i in 0..SendMessageW(window, TCM_GETITEMCOUNT, 0, 0) as i32 {
            let mut r: RECT = std::mem::zeroed();
            SendMessageW(window, TCM_GETITEMRECT, i as usize, &mut r as *mut _ as LPARAM);
            (r.top, r.bottom) = (area.top, area.bottom);
            let mut title = [0u16; 64];
            let mut item: TCITEMW = std::mem::zeroed();
            item.mask = TCIF_TEXT;
            (item.pszText, item.cchTextMax) = (title.as_mut_ptr(), title.len() as i32);
            SendMessageW(window, TCM_GETITEMW, i as usize, &mut item as *mut _ as LPARAM);
            let len = title.iter().position(|&c| c == 0).unwrap_or(0);
            let title = String::from_utf16_lossy(&title[..len]);
            if i == HOT_TAB.get() && i != chosen {
                draw::fill(dc, &RECT { bottom: r.bottom - 1, ..r }, p.hot);
            }
            draw::text(dc, font, p.text, &title, r, DT_CENTER | DT_VCENTER);
            if i == chosen {
                let pad = 10 * dpi / 96;
                let mark = RECT {
                    left: r.left + pad,
                    right: r.right - pad,
                    top: r.bottom - (3 * dpi / 96).max(2),
                    bottom: r.bottom,
                };
                draw::fill(dc, &mark, Hue::Blue.color());
                if shows_focus(window) {
                    let gap = 3 * dpi / 96;
                    let focus =
                        RECT { left: r.left + gap, top: r.top + gap, right: r.right - gap, bottom: mark.top - 1 };
                    SetTextColor(dc, p.text);
                    SetBkColor(dc, p.face);
                    DrawFocusRect(dc, &focus);
                }
            }
        }
    }
}

// ---- column headers

/// What `header_proc` is told about a list: whether it has totals above the names.
pub const TOTALS: usize = 1;
pub const NAMES_ONLY: usize = 0;

/// How high they are, for a name and perhaps a total.
unsafe fn header_height(window: HWND, totals: bool) -> i32 {
    unsafe {
        let dpi = GetDpiForWindow(window) as i32;
        let dc = GetDC(window);
        let name = draw::text_size(dc, SendMessageW(window, WM_GETFONT, 0, 0) as HFONT, "X").cy;
        let total = with_tasks(|t| draw::text_size(dc, t.total_font.get(), "X").cy).unwrap_or(name);
        ReleaseDC(window, dc);
        // The arrow for the order is above the name, where there is no total.
        name + if totals { total + 8 * dpi / 96 } else { 14 * dpi / 96 }
    }
}

pub unsafe extern "system" fn header_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    kind: usize,
) -> LRESULT {
    let totals = kind == TOTALS;
    unsafe {
        match message {
            HDM_LAYOUT => {
                let result = DefSubclassProc(window, message, wparam, lparam);
                let layout = &*(lparam as *const HDLAYOUT);
                let height = header_height(window, totals);
                (*layout.pwpos).cy = height;
                (*layout.prc).top = height;
                return result;
            }
            WM_ERASEBKGND => return 1,
            WM_PAINT => {
                draw::paint(window, |dc, area| paint_header(window, dc, area, totals));
                return 0;
            }
            WM_MOUSEMOVE | WM_MOUSELEAVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_CAPTURECHANGED => {
                let hot = if message == WM_MOUSELEAVE {
                    -1
                } else {
                    tell_when_left(window);
                    let mut hit: HDHITTESTINFO = std::mem::zeroed();
                    hit.pt = point(lparam);
                    SendMessageW(window, HDM_HITTEST, 0, &mut hit as *mut _ as LPARAM);
                    if hit.flags & HHT_ONHEADER != 0 { hit.iItem } else { -1 }
                };
                let pressed = match message {
                    WM_LBUTTONDOWN => hot,
                    WM_LBUTTONUP | WM_CAPTURECHANGED => -1,
                    _ => PRESSED.get(),
                };
                let result = DefSubclassProc(window, message, wparam, lparam);
                let before = (HOT_HEADER.replace(hot), PRESSED.replace(pressed));
                if before != (hot, pressed) {
                    InvalidateRect(window, null(), 0);
                }
                return result;
            }
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

unsafe fn paint_header(window: HWND, dc: HDC, area: RECT, totals: bool) {
    unsafe {
        let p = theme::palette();
        let dpi = GetDpiForWindow(window) as i32;
        let font = SendMessageW(window, WM_GETFONT, 0, 0) as HFONT;
        draw::fill(dc, &area, p.window);
        for i in 0..SendMessageW(window, HDM_GETITEMCOUNT, 0, 0).max(0) {
            let mut r: RECT = std::mem::zeroed();
            SendMessageW(window, HDM_GETITEMRECT, i as usize, &mut r as *mut _ as LPARAM);
            if r.right <= r.left {
                continue;
            }
            let mut title = [0u16; 64];
            let mut item: HDITEMW = std::mem::zeroed();
            item.mask = HDI_TEXT | HDI_FORMAT;
            (item.pszText, item.cchTextMax) = (title.as_mut_ptr(), title.len() as i32);
            SendMessageW(window, HDM_GETITEMW, i as usize, &mut item as *mut _ as LPARAM);
            let len = title.iter().position(|&c| c == 0).unwrap_or(0);
            let title = String::from_utf16_lossy(&title[..len]);

            if i as i32 == PRESSED.get() && PRESSED.get() == HOT_HEADER.get() {
                draw::fill(dc, &r, p.pressed);
            } else if i as i32 == HOT_HEADER.get() {
                draw::fill(dc, &r, p.hot);
            }
            draw::fill(dc, &RECT { left: r.right - 1, ..r }, p.line);
            let edge = 6 * dpi / 96;
            let gap = 4 * dpi / 96;
            let inside = RECT { left: r.left + edge, top: r.top + gap, right: r.right - edge, bottom: r.bottom - gap };
            let align = if item.fmt & HDF_JUSTIFYMASK == HDF_RIGHT { DT_RIGHT } else { DT_LEFT };
            let total = if totals { with_tasks(|t| t.total(i as usize)).flatten() } else { None }.unwrap_or_default();
            let quiet = if total.is_empty() { p.text } else { p.gray };
            draw::text(dc, font, quiet, &title, inside, align | DT_BOTTOM);
            if !total.is_empty() {
                let big = with_tasks(|t| t.total_font.get()).unwrap_or(font);
                draw::text(dc, big, p.text, &total, inside, align | DT_TOP);
            }
            // Which way it is sorted, at the top where no text gets.
            if item.fmt & (HDF_SORTUP | HDF_SORTDOWN) != 0 {
                let (x, y, size) = ((r.left + r.right) / 2, r.top + 2 * dpi / 96, 4 * dpi / 96);
                let (tip, ends) = if item.fmt & HDF_SORTUP != 0 { (y, y + size) } else { (y + size, y) };
                let pen = CreatePen(PS_SOLID, (dpi / 96).max(1), p.gray);
                let old = SelectObject(dc, pen);
                let points = [POINT { x: x - size, y: ends }, POINT { x, y: tip }, POINT { x: x + size + 1, y: ends }];
                Polyline(dc, points.as_ptr(), points.len() as i32);
                SelectObject(dc, old);
                DeleteObject(pen);
            }
        }
        draw::fill(dc, &RECT { top: area.bottom - 1, ..area }, p.line);
    }
}

/// Makes a list ask again how high its headers are.
pub unsafe fn lay_out_header(list: HWND) {
    unsafe {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED;
        SetWindowPos(list, null_mut(), 0, 0, 0, 0, flags);
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(list, &mut r);
        SendMessageW(list, WM_SIZE, 0, (r.bottom << 16 | r.right & 0xFFFF) as LPARAM);
    }
}

pub unsafe fn add_tabs(tabs: HWND, titles: &[&str]) {
    unsafe {
        for (i, title) in titles.iter().enumerate() {
            let mut title = wide(title);
            let mut item: TCITEMW = std::mem::zeroed();
            item.mask = TCIF_TEXT;
            item.pszText = title.as_mut_ptr();
            SendMessageW(tabs, TCM_INSERTITEMW, i, &item as *const _ as LPARAM);
        }
    }
}
