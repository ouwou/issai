//! The tabs, and the column headers with the totals above the names of the columns. Both are the
//! usual controls, drawn here: theirs know nothing of two lines, or of the dark.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, GetWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::tasks::{total, total_font};
use super::{draw, theme, wide};

/// A part of one of the windows of a thread, or none.
type Part = (HWND, i32);
const NONE: Part = (null_mut(), -1);

thread_local! {
    /// The tab and the header under the mouse, the header held down, and the headers of which one
    /// is being dragged elsewhere.
    static HOT_TAB: Cell<Part> = const { Cell::new(NONE) };
    static HOT_HEADER: Cell<Part> = const { Cell::new(NONE) };
    static PRESSED: Cell<Part> = const { Cell::new(NONE) };
    static DRAGGED: Cell<HWND> = const { Cell::new(null_mut()) };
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
                    NONE
                } else {
                    tell_when_left(window);
                    (window, SendMessageW(window, TCM_HITTEST, 0, &mut hit as *mut _ as LPARAM) as i32)
                };
                if HOT_TAB.replace(hot) != hot {
                    InvalidateRect(window, null(), 0);
                }
            }
            WM_SETFOCUS | WM_KILLFOCUS | WM_UPDATEUISTATE => {
                InvalidateRect(window, null(), 0);
            }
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
        draw::fill(dc, &area, p.window);
        let chosen = SendMessageW(window, TCM_GETCURSEL, 0, 0) as i32;
        for i in 0..SendMessageW(window, TCM_GETITEMCOUNT, 0, 0) as i32 {
            let mut r: RECT = std::mem::zeroed();
            SendMessageW(window, TCM_GETITEMRECT, i as usize, &mut r as *mut _ as LPARAM);
            (r.top, r.bottom) = (area.top, area.bottom);
            let title = title(window, i);
            if (window, i) == HOT_TAB.get() && i != chosen {
                draw::fill(dc, &r, p.hot);
            }
            draw::text(dc, font, if i == chosen { p.text } else { p.gray }, &title, r, DT_CENTER | DT_VCENTER);
            if i == chosen {
                let pad = 8 * dpi / 96;
                let mark = RECT {
                    left: r.left + pad,
                    right: r.right - pad,
                    top: r.bottom - (3 * dpi / 96).max(2),
                    bottom: r.bottom,
                };
                draw::fill(dc, &mark, p.accent);
                if shows_focus(window) {
                    let gap = 3 * dpi / 96;
                    let focus =
                        RECT { left: r.left + gap, top: r.top + gap, right: r.right - gap, bottom: mark.top - 1 };
                    SetTextColor(dc, p.text);
                    SetBkColor(dc, p.window);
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
        let total = total_font().map_or(name, |font| draw::text_size(dc, font, "X").cy);
        ReleaseDC(window, dc);
        name + if totals { total } else { 0 } + 8 * dpi / 96
    }
}

/// Draws the headers of a list here, unless that was arranged with more to say.
pub unsafe fn take_header(list: HWND, header: HWND) {
    unsafe {
        let mut kind = 0;
        if GetWindowSubclass(header, Some(header_proc), 1, &mut kind) == 0 {
            SetWindowSubclass(header, Some(header_proc), 1, NAMES_ONLY);
            lay_out_header(list);
        }
    }
}

/// While a header is dragged to another place, Windows draws all of them, with where it goes.
pub unsafe fn dragging(header: HWND, on: bool) {
    unsafe {
        DRAGGED.set(if on { header } else { null_mut() });
        InvalidateRect(header, null(), 0);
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
            WM_PAINT if DRAGGED.get() != window => {
                draw::paint(window, |dc, area| paint_header(window, dc, area, totals));
                return 0;
            }
            WM_MOUSEMOVE | WM_MOUSELEAVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_CAPTURECHANGED => {
                let hot = if message == WM_MOUSELEAVE {
                    NONE
                } else {
                    tell_when_left(window);
                    let mut hit: HDHITTESTINFO = std::mem::zeroed();
                    hit.pt = point(lparam);
                    SendMessageW(window, HDM_HITTEST, 0, &mut hit as *mut _ as LPARAM);
                    if hit.flags & HHT_ONHEADER != 0 { (window, hit.iItem) } else { NONE }
                };
                let pressed = match message {
                    WM_LBUTTONDOWN => hot,
                    WM_LBUTTONUP | WM_CAPTURECHANGED => NONE,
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

            let this = (window, i as i32);
            if this == PRESSED.get() && this == HOT_HEADER.get() {
                draw::fill(dc, &r, p.pressed);
            } else if this == HOT_HEADER.get() {
                draw::fill(dc, &r, p.hot);
            }
            draw::fill(dc, &RECT { left: r.right - 1, ..r }, p.line);
            let edge = 6 * dpi / 96;
            let gap = 4 * dpi / 96;
            let inside = RECT { left: r.left + edge, top: r.top + gap, right: r.right - edge, bottom: r.bottom - gap };
            let align = if item.fmt & HDF_JUSTIFYMASK == HDF_RIGHT { DT_RIGHT } else { DT_LEFT };
            let total = if totals { total(i as usize) } else { None }.unwrap_or_default();
            let sorted = item.fmt & (HDF_SORTUP | HDF_SORTDOWN) != 0;
            let mut name = inside;
            if sorted {
                // Which way it is sorted, beside the name.
                let (size, room) = (3 * dpi / 96, 12 * dpi / 96);
                let line = draw::text_size(dc, font, &title);
                let wide = line.cx.min((inside.right - inside.left - room).max(0));
                let x = if align == DT_RIGHT {
                    name.left += room;
                    inside.right - wide - room / 2
                } else {
                    name.right -= room;
                    inside.left + wide + room / 2
                };
                let y = inside.bottom - line.cy / 2 - size / 2;
                let (tip, ends) = if item.fmt & HDF_SORTUP != 0 { (y, y + size) } else { (y + size, y) };
                let pen = CreatePen(PS_SOLID, (dpi / 96).max(1), p.accent);
                let old = SelectObject(dc, pen);
                let points = [POINT { x: x - size, y: ends }, POINT { x, y: tip }, POINT { x: x + size + 1, y: ends }];
                Polyline(dc, points.as_ptr(), points.len() as i32);
                SelectObject(dc, old);
                DeleteObject(pen);
            }
            draw::text(dc, font, if sorted { p.text } else { p.gray }, &title, name, align | DT_BOTTOM);
            if !total.is_empty() {
                let big = total_font().unwrap_or(font);
                draw::text(dc, big, p.text, &total, inside, align | DT_TOP);
            }
        }
        draw::fill(dc, &RECT { top: area.bottom - 1, ..area }, p.line);
    }
}

thread_local! {
    /// Lists of which the user chose how wide a column is.
    static CHOSEN: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
}

/// Leaves the columns of a list as they are from now on.
pub fn columns_chosen(list: HWND) {
    CHOSEN.with(|c| c.borrow_mut().insert(list as isize));
}

/// For a list that is no more.
pub fn forget(list: HWND) {
    CHOSEN.with(|c| c.borrow_mut().remove(&(list as isize)));
}

/// Whether the columns of a list may still be made to fit.
pub fn fits_columns(list: HWND) -> bool {
    CHOSEN.with(|c| !c.borrow().contains(&(list as isize)))
}

/// How much room there is for columns, also once there are more rows than fit.
pub unsafe fn room(list: HWND) -> i32 {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        GetWindowRect(list, &mut r);
        r.right - r.left - GetSystemMetricsForDpi(SM_CXVSCROLL, GetDpiForWindow(list))
    }
}

/// Makes a column as wide as the others leave room for, but not less wide than `least`.
pub unsafe fn fill_list(list: HWND, column: usize, least: i32) {
    if !fits_columns(list) {
        return;
    }
    unsafe {
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        let count = SendMessageW(header, HDM_GETITEMCOUNT, 0, 0).max(0) as usize;
        let width = |i: usize| SendMessageW(list, LVM_GETCOLUMNWIDTH, i, 0) as i32;
        let others: i32 = (0..count).filter(|&i| i != column).map(width).sum();
        let wanted = (room(list) - others).max(least);
        if width(column) != wanted {
            SendMessageW(list, LVM_SETCOLUMNWIDTH, column, wanted as LPARAM);
        }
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

/// Makes all tabs as wide as the longest title needs, and returns how wide they are together.
pub unsafe fn fit_tabs(tabs: HWND, font: HFONT, height: i32) -> i32 {
    unsafe {
        let dpi = GetDpiForWindow(tabs) as i32;
        let dc = GetDC(tabs);
        let count = SendMessageW(tabs, TCM_GETITEMCOUNT, 0, 0) as i32;
        let widest = (0..count).map(|i| draw::text_size(dc, font, &title(tabs, i)).cx).max().unwrap_or(0);
        ReleaseDC(tabs, dc);
        let each = widest + 20 * dpi / 96;
        SendMessageW(tabs, TCM_SETITEMSIZE, 0, (height << 16 | each) as LPARAM);
        // Windows starts them a little to the right.
        each * count + 4
    }
}

unsafe fn title(tabs: HWND, tab: i32) -> String {
    unsafe {
        let mut title = [0u16; 64];
        let mut item: TCITEMW = std::mem::zeroed();
        item.mask = TCIF_TEXT;
        (item.pszText, item.cchTextMax) = (title.as_mut_ptr(), title.len() as i32);
        SendMessageW(tabs, TCM_GETITEMW, tab as usize, &mut item as *mut _ as LPARAM);
        String::from_utf16_lossy(&title[..title.iter().position(|&c| c == 0).unwrap_or(0)])
    }
}
