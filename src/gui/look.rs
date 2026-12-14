//! What all windows of issai have in common: the bar on top, with a button that leads to the
//! other windows, flat boxes and buttons, what is behind the rows of lists, and what is said
//! where there is nothing to show. The colours are in `theme`.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ptr::{null, null_mut};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::theme::{self, Kept, SUBCLASS, brush, palette};
use super::{ID_BROWSE, ID_CHANGES, ID_OPTIONS, ID_SHOW, ID_TASKS, ID_USAGE};
use super::{draw, main_window, wide, window_text};

unsafe fn dpi_of(window: HWND) -> i32 {
    unsafe { GetDpiForWindow(window) as i32 }
}

unsafe fn font_of(window: HWND) -> HFONT {
    unsafe { SendMessageW(window, WM_GETFONT, 0, 0) as HFONT }
}

unsafe fn line_height(window: HWND, font: HFONT) -> i32 {
    unsafe {
        let dc = GetDC(window);
        let old = SelectObject(dc, font);
        let mut metrics: TEXTMETRICW = std::mem::zeroed();
        GetTextMetricsW(dc, &mut metrics);
        SelectObject(dc, old);
        ReleaseDC(window, dc);
        metrics.tmHeight
    }
}

/// Whether to show where the keyboard is, which Windows does only once keys are used.
unsafe fn shows_focus(window: HWND) -> bool {
    unsafe { GetFocus() == window && SendMessageW(window, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS == 0 }
}

// ---- the bar

/// Where things go in the bar on top of a window, in pixels.
#[derive(Clone, Copy)]
pub struct Bar {
    /// Between things, and before the first.
    pub gap: i32,
    /// The top and the height of boxes and buttons.
    pub top: i32,
    pub height: i32,
    /// Where the rest of the window starts, below the line under the bar.
    pub below: i32,
}

pub unsafe fn bar(window: HWND, font: HFONT) -> Bar {
    unsafe {
        let dpi = dpi_of(window);
        let gap = 5 * dpi / 96;
        // Text may be set to be larger than usual.
        let height = (24 * dpi / 96).max(line_height(window, font) + 6);
        Bar { gap, top: gap, height, below: height + 2 * gap + 1 }
    }
}

/// For WM_ERASEBKGND of a window with a bar: what is behind it, and the line under it.
pub unsafe fn erase(window: HWND, dc: WPARAM, below: i32) -> LRESULT {
    unsafe {
        let p = palette();
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(window, &mut r);
        draw::fill(dc as HDC, &r, p.window);
        draw::fill(dc as HDC, &RECT { top: below - 1, bottom: below, ..r }, p.line);
        1
    }
}

// ---- flat buttons

/// What a button is like, besides the code of a symbol in the lowest 16 bits.
pub const QUIET: usize = 1 << 16;
pub const MENU: usize = 1 << 17;
pub const STRONG: usize = 1 << 18;
const CAT: usize = 1 << 19;

/// A font of symbols that comes with Windows 10 and later, and those used in more than one place.
pub const SYMBOLS: &str = "Segoe MDL2 Assets";
pub const UP: usize = 0xE74A;
pub const FIND: usize = 0xE721;
pub const MORE: usize = 0xE712;
const CHEVRON: usize = 0xE70D;

thread_local! {
    /// What had the keyboard before a button was clicked.
    static BEFORE: Cell<HWND> = const { Cell::new(null_mut()) };
}

pub unsafe fn button(parent: HWND, id: u16, text: &str, kind: usize) -> HWND {
    unsafe {
        let button = CreateWindowExW(
            0,
            wide("BUTTON").as_ptr(),
            wide(text).as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            0,
            0,
            0,
            0,
            parent,
            id as usize as HMENU,
            GetModuleHandleW(null()),
            null(),
        );
        SetWindowLongPtrW(button, GWLP_USERDATA, kind as isize);
        flat(button);
        button
    }
}

/// Makes a button of Windows look like the others.
pub unsafe fn flat(button: HWND) {
    unsafe { SetWindowSubclass(button, Some(button_proc), SUBCLASS, 0) };
}

/// How wide a button has to be for what is on it.
pub unsafe fn button_width(button: HWND) -> i32 {
    unsafe { width_for(button, &window_text(button)) }
}

/// How wide it has to be for any of these texts.
pub unsafe fn widest_button<const N: usize>(button: HWND, texts: [&str; N]) -> i32 {
    unsafe { texts.iter().map(|text| width_for(button, text)).max().unwrap_or(0) }
}

unsafe fn width_for(button: HWND, text: &str) -> i32 {
    unsafe {
        let dpi = dpi_of(button);
        let kind = GetWindowLongPtrW(button, GWLP_USERDATA) as usize;
        let chevron = if kind & MENU != 0 { 13 * dpi / 96 } else { 0 };
        if kind & CAT != 0 || kind & 0xFFFF != 0 {
            return 28 * dpi / 96 + chevron;
        }
        let dc = GetDC(button);
        let text = text.replace('&', "");
        let wide = draw::text_size(dc, font_of(button), &text).cx;
        ReleaseDC(button, dc);
        wide + 20 * dpi / 96 + chevron
    }
}

unsafe extern "system" fn button_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match message {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                draw::paint(window, |dc, area| paint_button(window, dc, area));
                0
            }
            WM_PRINTCLIENT => {
                let mut area: RECT = std::mem::zeroed();
                GetClientRect(window, &mut area);
                paint_button(window, wparam as HDC, area);
                0
            }
            // Whoever clicks a button in a bar goes on typing where they were.
            WM_SETFOCUS if GetWindowLongPtrW(window, GWLP_USERDATA) != 0 => {
                let pressed = GetKeyState(VK_LBUTTON as i32) < 0;
                BEFORE.set(if pressed { wparam as HWND } else { null_mut() });
                DefSubclassProc(window, message, wparam, lparam)
            }
            WM_LBUTTONUP if !BEFORE.get().is_null() => {
                let before = BEFORE.replace(null_mut());
                // Does what the button is for, which may move it elsewhere.
                let result = DefSubclassProc(window, message, wparam, lparam);
                if GetFocus() == window {
                    SetFocus(before);
                }
                InvalidateRect(window, null(), 0);
                result
            }
            // Windows draws these at once, without WM_PAINT: drawn again.
            WM_ENABLE | BM_SETSTATE | BM_SETSTYLE | WM_SETTEXT | WM_UPDATEUISTATE | WM_SETFOCUS | WM_KILLFOCUS
            | WM_MOUSEMOVE | WM_MOUSELEAVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_KEYDOWN | WM_KEYUP => {
                let state = || (SendMessageW(window, BM_GETSTATE, 0, 0), IsWindowEnabled(window));
                let before = state();
                let result = DefSubclassProc(window, message, wparam, lparam);
                if message != WM_MOUSEMOVE || state() != before {
                    InvalidateRect(window, null(), 0);
                    UpdateWindow(window);
                }
                result
            }
            _ => DefSubclassProc(window, message, wparam, lparam),
        }
    }
}

unsafe fn paint_button(window: HWND, dc: HDC, area: RECT) {
    unsafe {
        let (p, dpi) = (palette(), dpi_of(window));
        let kind = GetWindowLongPtrW(window, GWLP_USERDATA) as usize;
        let is = |what: usize| kind & what != 0;
        let state = SendMessageW(window, BM_GETSTATE, 0, 0) as u32;
        let enabled = IsWindowEnabled(window) != 0;
        let is_default = GetWindowLongW(window, GWL_STYLE) & BS_TYPEMASK == BS_DEFPUSHBUTTON;
        let ground = theme::ground(GetParent(window));
        let back = match () {
            _ if !enabled => ground,
            _ if state & BST_PUSHED != 0 => p.pressed,
            _ if state & BST_HOT != 0 => p.hot,
            _ if is(QUIET) => ground,
            _ if is(STRONG) && !theme::is_contrast() => p.selected,
            _ => p.window,
        };
        draw::fill(dc, &area, back);
        let focused = shows_focus(window);
        if !is(QUIET) || focused {
            let color = match () {
                _ if !enabled => p.line,
                _ if focused || is(STRONG) || is_default => p.accent,
                _ => p.border,
            };
            draw::frame(dc, &area, color);
        }
        if focused {
            let mut inner = area;
            InflateRect(&mut inner, -1, -1);
            draw::frame(dc, &inner, p.accent);
        }
        let color = if enabled { p.text } else { p.icon_disabled };
        let font = font_of(window);
        let text = window_text(window);
        let chevron = if is(MENU) { 13 * dpi / 96 } else { 0 };
        let inside = RECT { right: area.right - chevron, ..area };
        if is(CAT) {
            let size = 16 * dpi / 96;
            let x = (inside.left + inside.right + 4 * dpi / 96 - size) / 2;
            DrawIconEx(dc, x, (area.top + area.bottom - size) / 2, cat(size), size, size, 0, null_mut(), DI_NORMAL);
        } else if kind & 0xFFFF != 0 {
            symbol(dc, &inside, kind & 0xFFFF, 14 * dpi / 96, color);
        } else {
            let old = SelectObject(dc, font);
            SetTextColor(dc, color);
            let hidden = SendMessageW(window, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEACCEL != 0;
            let how = DT_CENTER | DT_VCENTER | DT_SINGLELINE | if hidden { DT_HIDEPREFIX } else { 0 };
            let mut inside = inside;
            DrawTextW(dc, wide(&text).as_ptr(), -1, &mut inside, how);
            SelectObject(dc, old);
        }
        if is(MENU) {
            let at = RECT { left: area.right - chevron - 5 * dpi / 96, right: area.right - 3 * dpi / 96, ..area };
            symbol(dc, &at, CHEVRON, 8 * dpi / 96, if enabled { p.gray } else { p.icon_disabled });
        }
    }
}

/// Draws one of the symbols that come with Windows in the middle of an area.
pub unsafe fn symbol(dc: HDC, area: &RECT, code: usize, size: i32, color: COLORREF) {
    static FONTS: Kept = Mutex::new(BTreeMap::new());
    unsafe {
        let make = || {
            let (none, normal, smooth) = (0, FW_NORMAL as i32, ANTIALIASED_QUALITY as u32);
            let face = wide(SYMBOLS);
            let set = DEFAULT_CHARSET as u32;
            CreateFontW(-size, none, none, none, normal, 0, 0, 0, set, 0, 0, smooth, 0, face.as_ptr()) as isize
        };
        let font = *FONTS.lock().unwrap().entry(size as u32).or_insert_with(make) as HFONT;
        let old = SelectObject(dc, font);
        let mode = SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, color);
        let mut area = *area;
        DrawTextW(dc, &(code as u16), 1, &mut area, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
        SetBkMode(dc, mode as i32);
        SelectObject(dc, old);
    }
}

fn cat(size: i32) -> HICON {
    static CATS: Kept = Mutex::new(BTreeMap::new());
    let load = || unsafe {
        // Icon group 1, as a resource number in place of a name.
        let name = std::ptr::without_provenance(1);
        LoadImageW(GetModuleHandleW(null()), name, IMAGE_ICON, size, size, LR_DEFAULTCOLOR) as isize
    };
    *CATS.lock().unwrap().entry(size as u32).or_insert_with(load) as HICON
}

// ---- the other windows

pub const ID_PLACES: u16 = 90;
/// What to ask the main window for, the title, and the class of the window. The first is
/// Ctrl+1, and so on.
const PLACES: [(u16, &str, &str); 5] = [
    (ID_SHOW, "&Search", super::TITLE),
    (ID_BROWSE, "File &Browser", "issai-browse"),
    (ID_CHANGES, "What &Changed", "issai-changes"),
    (ID_USAGE, "&Disk Usage", "issai-usage"),
    (ID_TASKS, "&Task Manager", "issai-tasks"),
];

/// The button that leads to the other windows.
pub unsafe fn places_button(parent: HWND) -> HWND {
    unsafe { button(parent, ID_PLACES, "All windows of issai", CAT | QUIET | MENU) }
}

pub const PLACES_TIP: &str = "Other windows (Ctrl+1 to Ctrl+5)";

/// Puts it first in a bar, and returns where the next thing goes. It is not needed where
/// Explorer has the same button around it.
pub unsafe fn place_first(button: HWND, bar: &Bar) -> i32 {
    unsafe {
        if super::integrate::side::host().is_some() {
            ShowWindow(button, SW_HIDE);
            return bar.gap;
        }
        let width = button_width(button);
        MoveWindow(button, bar.gap, bar.top, width, bar.height, 1);
        bar.gap + width + bar.gap
    }
}

/// Opens its menu, below it.
pub unsafe fn places_menu(window: HWND) {
    unsafe {
        let button = GetDlgItem(window, ID_PLACES as i32);
        let here = theme::class_of(GetAncestor(window, GA_ROOT));
        let menu = CreatePopupMenu();
        for (i, (id, title, class)) in PLACES.iter().enumerate() {
            let text = wide(&format!("{title}\tCtrl+{}", i + 1));
            AppendMenuW(menu, MF_STRING, *id as usize, text.as_ptr());
            if *class == here {
                CheckMenuRadioItem(menu, *id as u32, *id as u32, *id as u32, MF_BYCOMMAND);
            }
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, ID_OPTIONS as usize, wide("&Options...").as_ptr());
        let id = drop_menu(window, button, menu);
        DestroyMenu(menu);
        if id != 0 {
            PostMessageW(main_window(), WM_COMMAND, id, 0);
        }
    }
}

/// Opens a menu below a button, or to its left where there is no room, and waits for what is chosen.
pub unsafe fn drop_menu(window: HWND, button: HWND, menu: HMENU) -> usize {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        GetWindowRect(button, &mut r);
        let keep = TPMPARAMS { cbSize: size_of::<TPMPARAMS>() as u32, rcExclude: r };
        SendMessageW(button, BM_SETSTATE, 1, 0);
        let chosen = TrackPopupMenuEx(menu, TPM_RETURNCMD | TPM_VERTICAL, r.left, r.bottom, window, &keep);
        SendMessageW(button, BM_SETSTATE, 0, 0);
        chosen as usize
    }
}

/// Ctrl+1 to Ctrl+5, which lead to the other windows from each of them. True if it was one.
pub fn translate(message: &MSG) -> bool {
    let down = |key: VIRTUAL_KEY| unsafe { GetKeyState(key as i32) } < 0;
    let first = b'1' as usize;
    if message.message != WM_KEYDOWN || !(first..first + PLACES.len()).contains(&message.wParam) {
        return false;
    }
    if !down(VK_CONTROL) || down(VK_SHIFT) || down(VK_MENU) {
        return false;
    }
    let class = theme::class_of(unsafe { GetAncestor(message.hwnd, GA_ROOT) });
    let ours = PLACES.iter().any(|p| p.2 == class) || super::integrate::side::host().is_some();
    if ours {
        let id = PLACES[message.wParam - first].0;
        unsafe { PostMessageW(main_window(), WM_COMMAND, id as usize, 0) };
    }
    ours
}

/// What buttons without text are for, shown after a while under the mouse.
pub unsafe fn explain(window: HWND, buttons: &[(HWND, &str)]) {
    unsafe {
        let style = WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX;
        let class = wide("tooltips_class32");
        let (x, module) = (CW_USEDEFAULT, GetModuleHandleW(null()));
        let tips = CreateWindowExW(
            WS_EX_TOPMOST,
            class.as_ptr(),
            null(),
            style,
            x,
            x,
            x,
            x,
            window,
            null_mut(),
            module,
            null(),
        );
        for (button, text) in buttons {
            let mut text = wide(text);
            let mut tool: TTTOOLINFOW = std::mem::zeroed();
            tool.cbSize = size_of::<TTTOOLINFOW>() as u32;
            tool.uFlags = TTF_IDISHWND | TTF_SUBCLASS;
            tool.hwnd = window;
            tool.uId = *button as usize;
            tool.lpszText = text.as_mut_ptr();
            SendMessageW(tips, TTM_ADDTOOLW, 0, &tool as *const _ as LPARAM);
        }
    }
}

// ---- boxes to type in

/// Gives a box for a line of text its frame. Windows' own are either sunken or black.
/// Only for those with WS_EX_CLIENTEDGE: with WS_BORDER they keep drawing that inside.
pub unsafe fn field(edit: HWND) {
    unsafe {
        let style = GetWindowLongW(edit, GWL_STYLE) as u32;
        let extended = GetWindowLongW(edit, GWL_EXSTYLE) as u32;
        if style & ES_MULTILINE as u32 != 0 || extended & WS_EX_CLIENTEDGE == 0 {
            return;
        }
        SetWindowLongW(edit, GWL_EXSTYLE, (extended & !WS_EX_CLIENTEDGE) as i32);
        SetWindowSubclass(edit, Some(field_proc), SUBCLASS, 0);
        measure_again(edit);
    }
}

/// A symbol at the start of a box, such as for a search.
pub unsafe fn mark_field(edit: HWND, symbol: usize) {
    unsafe {
        SetWindowLongPtrW(edit, GWLP_USERDATA, symbol as isize);
        measure_again(edit);
    }
}

unsafe fn measure_again(window: HWND) {
    let flags = SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
    unsafe { SetWindowPos(window, null_mut(), 0, 0, 0, 0, flags) };
}

unsafe extern "system" fn field_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match message {
            WM_NCCALCSIZE => {
                // Starts with the area to make smaller, whatever else comes with it.
                let r = &mut *(lparam as *mut RECT);
                let dpi = dpi_of(window);
                let mark = if GetWindowLongPtrW(window, GWLP_USERDATA) != 0 { 18 * dpi / 96 } else { 0 };
                r.left += 6 * dpi / 96 + mark;
                r.right = (r.right - 5 * dpi / 96).max(r.left);
                let height = line_height(window, font_of(window)).min(r.bottom - r.top);
                r.top += (r.bottom - r.top - height) / 2;
                r.bottom = r.top + height;
                0
            }
            WM_NCPAINT => {
                paint_field(window);
                0
            }
            // All of it is to type in.
            WM_NCHITTEST => HTCLIENT as LRESULT,
            WM_SETFOCUS | WM_KILLFOCUS | WM_ENABLE => {
                let result = DefSubclassProc(window, message, wparam, lparam);
                paint_field(window);
                result
            }
            WM_SETFONT => {
                let result = DefSubclassProc(window, message, wparam, lparam);
                measure_again(window);
                result
            }
            _ => DefSubclassProc(window, message, wparam, lparam),
        }
    }
}

unsafe fn paint_field(window: HWND) {
    unsafe {
        let (p, dpi) = (palette(), dpi_of(window));
        let mut r: RECT = std::mem::zeroed();
        GetWindowRect(window, &mut r);
        let mut inside: RECT = std::mem::zeroed();
        GetClientRect(window, &mut inside);
        MapWindowPoints(window, null_mut(), (&raw mut inside).cast(), 2);
        OffsetRect(&mut inside, -r.left, -r.top);
        OffsetRect(&mut r, -r.left, -r.top);
        let dc = GetWindowDC(window);
        ExcludeClipRect(dc, inside.left, inside.top, inside.right, inside.bottom);
        draw::fill(dc, &r, p.window);
        draw::frame(dc, &r, if GetFocus() == window { p.accent } else { p.border });
        let mark = GetWindowLongPtrW(window, GWLP_USERDATA) as usize;
        if mark != 0 {
            symbol(
                dc,
                &RECT { left: 5 * dpi / 96, right: inside.left - 3 * dpi / 96, ..r },
                mark,
                12 * dpi / 96,
                p.gray,
            );
        }
        ReleaseDC(window, dc);
    }
}

/// The same frame around a list with WS_BORDER, which would be black.
pub unsafe fn outline(list: HWND) {
    unsafe {
        if GetWindowLongW(list, GWL_STYLE) as u32 & WS_BORDER != 0 {
            SetWindowSubclass(list, Some(outline_proc), SUBCLASS, 0);
        }
    }
}

unsafe extern "system" fn outline_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        let result = DefSubclassProc(window, message, wparam, lparam);
        if matches!(message, WM_NCPAINT | WM_SETFOCUS | WM_KILLFOCUS) {
            let mut r: RECT = std::mem::zeroed();
            GetWindowRect(window, &mut r);
            OffsetRect(&mut r, -r.left, -r.top);
            let dc = GetWindowDC(window);
            draw::frame(dc, &r, if GetFocus() == window { palette().accent } else { palette().border });
            ReleaseDC(window, dc);
        }
        result
    }
}

// ---- drop-down boxes

pub unsafe fn drop_down(combo: HWND) {
    unsafe {
        if GetWindowLongW(combo, GWL_STYLE) & 3 == CBS_DROPDOWNLIST {
            SetWindowSubclass(combo, Some(drop_down_proc), SUBCLASS, 0);
        }
    }
}

/// Makes a drop-down box as high as the rest of a bar while it is closed.
pub unsafe fn set_closed_height(combo: HWND, height: i32) {
    unsafe {
        let mut info: COMBOBOXINFO = std::mem::zeroed();
        info.cbSize = size_of::<COMBOBOXINFO>() as u32;
        GetComboBoxInfo(combo, &mut info);
        let around = 2 * info.rcItem.top;
        let inside = (height - around).max(1) as LPARAM;
        SetWindowLongPtrW(combo, GWLP_USERDATA, inside);
        SendMessageW(combo, CB_SETITEMHEIGHT, usize::MAX, inside);
    }
}

unsafe extern "system" fn drop_down_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match message {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                draw::paint(window, |dc, area| paint_drop_down(window, dc, area));
                0
            }
            WM_PRINTCLIENT => {
                let mut area: RECT = std::mem::zeroed();
                GetClientRect(window, &mut area);
                paint_drop_down(window, wparam as HDC, area);
                0
            }
            // Windows draws these at once, without WM_PAINT: drawn again.
            WM_ENABLE | WM_SETFOCUS | WM_KILLFOCUS | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSELEAVE | WM_KEYDOWN
            | WM_CHAR | WM_MOUSEWHEEL | WM_COMMAND | CB_SETCURSEL | CB_SHOWDROPDOWN | CB_RESETCONTENT => {
                let result = DefSubclassProc(window, message, wparam, lparam);
                InvalidateRect(window, null(), 0);
                result
            }
            // It goes back to the height of its font.
            WM_SIZE => {
                let result = DefSubclassProc(window, message, wparam, lparam);
                let wanted = GetWindowLongPtrW(window, GWLP_USERDATA);
                if wanted != 0 && SendMessageW(window, CB_GETITEMHEIGHT, usize::MAX, 0) != wanted {
                    SendMessageW(window, CB_SETITEMHEIGHT, usize::MAX, wanted);
                }
                result
            }
            _ => DefSubclassProc(window, message, wparam, lparam),
        }
    }
}

unsafe fn paint_drop_down(window: HWND, dc: HDC, area: RECT) {
    unsafe {
        let (p, dpi) = (palette(), dpi_of(window));
        let enabled = IsWindowEnabled(window) != 0;
        let used = GetFocus() == window || SendMessageW(window, CB_GETDROPPEDSTATE, 0, 0) != 0;
        draw::fill(dc, &area, p.window);
        draw::frame(dc, &area, if used { p.accent } else { p.border });
        let chosen = SendMessageW(window, CB_GETCURSEL, 0, 0);
        let length = if chosen < 0 { -1 } else { SendMessageW(window, CB_GETLBTEXTLEN, chosen as usize, 0) };
        let arrow = 20 * dpi / 96;
        if length > 0 {
            let mut text = vec![0u16; length as usize + 1];
            SendMessageW(window, CB_GETLBTEXT, chosen as usize, text.as_mut_ptr() as LPARAM);
            let text = String::from_utf16_lossy(&text[..length as usize]);
            let inside = RECT { left: area.left + 7 * dpi / 96, right: area.right - arrow, ..area };
            let color = if enabled { p.text } else { p.icon_disabled };
            draw::text(dc, font_of(window), color, &text, inside, DT_LEFT | DT_VCENTER);
        }
        let at = RECT { left: area.right - arrow, ..area };
        symbol(dc, &at, CHEVRON, 8 * dpi / 96, if enabled { p.gray } else { p.icon_disabled });
    }
}

// ---- rows of lists

/// What is behind a row of a list, for CDDS_ITEMPREPAINT, in place of what Windows draws there.
/// What is drawn afterwards goes on top. Returns what to add to the answer.
pub unsafe fn behind_row(draw: &mut NMLVCUSTOMDRAW) -> u32 {
    unsafe {
        if theme::is_contrast() {
            return 0;
        }
        let (list, row, p) = (draw.nmcd.hdr.hwndFrom, draw.nmcd.dwItemSpec, palette());
        let state =
            SendMessageW(list, LVM_GETITEMSTATE, row, (LVIS_SELECTED | LVIS_FOCUSED | LVIS_DROPHILITED) as LPARAM)
                as u32;
        let has_keyboard = GetFocus() == list;
        let color = if state & LVIS_DROPHILITED != 0 {
            Some(p.pressed)
        } else if state & LVIS_SELECTED != 0 {
            Some(if has_keyboard { p.selected } else { p.selected_away })
        } else if draw.nmcd.uItemState & CDIS_HOT != 0 {
            Some(p.hot)
        } else {
            None
        };
        let shows_keyboard = state & LVIS_FOCUSED != 0 && state & LVIS_SELECTED == 0 && shows_focus(list);
        draw.nmcd.uItemState &= !(CDIS_SELECTED | CDIS_HOT | CDIS_FOCUS | CDIS_DROPHILITED);
        if color.is_some() || shows_keyboard {
            let mut r = RECT { left: LVIR_BOUNDS as i32, top: 0, right: 0, bottom: 0 };
            SendMessageW(list, LVM_GETITEMRECT, row, &mut r as *mut _ as LPARAM);
            draw::fill(draw.nmcd.hdc, &r, color.unwrap_or(p.window));
            if shows_keyboard {
                draw::frame(draw.nmcd.hdc, &r, p.accent);
            }
        }
        draw.clrText = p.text;
        draw.clrTextBk = color.unwrap_or(p.window);
        CDRF_NEWFONT
    }
}

/// The same for a branch of a tree.
pub unsafe fn behind_branch(draw: &mut NMTVCUSTOMDRAW) -> u32 {
    unsafe {
        if theme::is_contrast() {
            return CDRF_DODEFAULT;
        }
        match draw.nmcd.dwDrawStage {
            CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW,
            CDDS_ITEMPREPAINT => {
                let (p, state) = (palette(), draw.nmcd.uItemState);
                let color = if state & CDIS_SELECTED != 0 {
                    if GetFocus() == draw.nmcd.hdr.hwndFrom { p.selected } else { p.selected_away }
                } else if state & CDIS_HOT != 0 {
                    p.hot
                } else {
                    p.window
                };
                draw.nmcd.uItemState &= !(CDIS_SELECTED | CDIS_HOT | CDIS_FOCUS);
                draw::fill(draw.nmcd.hdc, &draw.nmcd.rc, color);
                (draw.clrText, draw.clrTextBk) = (p.text, color);
                CDRF_NEWFONT
            }
            _ => CDRF_DODEFAULT,
        }
    }
}

/// The colour of text in a row of a list that issai draws itself.
pub unsafe fn row_text(list: HWND, row: usize) -> COLORREF {
    let p = palette();
    let chosen = || unsafe { SendMessageW(list, LVM_GETITEMSTATE, row, LVIS_SELECTED as LPARAM) } != 0;
    if theme::is_contrast() && chosen() { p.selected_text } else { p.text }
}

/// A bar that shows a share, 0 to 1, as wide as that much of an area, from the left.
pub unsafe fn share(dc: HDC, area: &RECT, share: f64, color: COLORREF, track: bool) {
    unsafe {
        if area.right <= area.left || area.bottom <= area.top {
            return;
        }
        if track {
            draw::fill(dc, area, palette().track);
        }
        let width = ((area.right - area.left) as f64 * share.clamp(0.0, 1.0)).round() as i32;
        // Something is never nothing.
        let width = if share > 0.0 { width.max(1) } else { 0 };
        draw::fill(dc, &RECT { right: area.left + width, ..*area }, color);
    }
}

// ---- where there is nothing to show

const NOTICE: &str = "issai-notice";
const ID_START: u16 = 1;

/// Covers what has nothing to show, and says why. Hidden at first.
pub unsafe fn notice(parent: HWND, id: u16) -> HWND {
    unsafe {
        let (instance, name) = (GetModuleHandleW(null()), wide(NOTICE));
        let mut class: WNDCLASSW = std::mem::zeroed();
        class.lpfnWndProc = Some(notice_proc);
        class.hInstance = instance;
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.lpszClassName = name.as_ptr();
        RegisterClassW(&class);
        let (style, id) = (WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS, id as usize as HMENU);
        let ex = WS_EX_CONTROLPARENT;
        let window = CreateWindowExW(ex, name.as_ptr(), null(), style, 0, 0, 0, 0, parent, id, instance, null());
        button(window, ID_START, "&Start It", STRONG);
        window
    }
}

/// Why nothing comes from the service, as `problem` says, or nothing if that is empty.
pub unsafe fn say_away(notice: HWND, problem: &str) {
    unsafe {
        match problem {
            "" => say(notice, "", ""),
            crate::pipe::NOT_RUNNING => {
                let more = "It knows what is on every drive, and normally starts with Windows.";
                say(notice, "issai's service is not running", more);
            }
            _ => say(notice, "issai's service does not answer", problem),
        }
    }
}

/// Says why there is nothing to show, or takes that away if there is no title.
pub unsafe fn say(notice: HWND, title: &str, more: &str) {
    unsafe {
        let show = !title.is_empty();
        if show {
            let text = format!("{title}\n{more}");
            if window_text(notice) != text {
                SetWindowTextW(notice, wide(&text).as_ptr());
                InvalidateRect(notice, null(), 0);
            }
            let stopped = title.ends_with("is not running");
            ShowWindow(GetDlgItem(notice, ID_START as i32), if stopped { SW_SHOWNA } else { SW_HIDE });
        }
        if show != (GetWindowLongW(notice, GWL_STYLE) as u32 & WS_VISIBLE != 0) {
            ShowWindow(notice, if show { SW_SHOWNA } else { SW_HIDE });
            if show {
                BringWindowToTop(notice);
                // What it is in front of would draw over it.
                let mut behind = GetWindow(notice, GW_HWNDNEXT);
                while !behind.is_null() {
                    let style = GetWindowLongW(behind, GWL_STYLE);
                    SetWindowLongW(behind, GWL_STYLE, style | WS_CLIPSIBLINGS as i32);
                    behind = GetWindow(behind, GW_HWNDNEXT);
                }
            }
        }
    }
}

unsafe extern "system" fn notice_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match message {
            WM_SETFONT => {
                SetWindowLongPtrW(window, GWLP_USERDATA, wparam as isize);
                SendMessageW(GetDlgItem(window, ID_START as i32), WM_SETFONT, wparam, lparam);
                place_start(window);
                return 0;
            }
            WM_GETFONT => return GetWindowLongPtrW(window, GWLP_USERDATA),
            WM_ERASEBKGND => return 1,
            WM_SIZE => {
                place_start(window);
                InvalidateRect(window, null(), 0);
                return 0;
            }
            WM_PAINT => {
                draw::paint(window, |dc, area| paint_notice(window, dc, area));
                return 0;
            }
            WM_COMMAND if wparam as u16 == ID_START => {
                // Windows asks whether that is all right, which takes as long as it takes.
                std::thread::spawn(start_service);
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

fn start_service() {
    let Err(why) = crate::service::start_as_administrator() else { return };
    // Not for someone who changed their mind.
    if why.raw_os_error() != Some(ERROR_CANCELLED as i32) {
        let text = wide(&format!("issai's service did not start: {why}"));
        unsafe { MessageBoxW(null_mut(), text.as_ptr(), wide(super::TITLE).as_ptr(), MB_ICONWARNING) };
    }
}

/// The middle of what a notice says, a little above that of the window.
unsafe fn middle(window: HWND) -> i32 {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(window, &mut r);
        (r.bottom * 2 / 5).max(line_height(window, font_of(window)) * 3).min(r.bottom / 2)
    }
}

unsafe fn place_start(window: HWND) {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(window, &mut r);
        let start = GetDlgItem(window, ID_START as i32);
        let (dpi, line) = (dpi_of(window), line_height(window, font_of(window)));
        let width = button_width(start).max(96 * dpi / 96);
        let top = middle(window) + line + 12 * dpi / 96;
        MoveWindow(start, (r.right - width) / 2, top, width, line + 10 * dpi / 96, 1);
    }
}

unsafe fn paint_notice(window: HWND, dc: HDC, area: RECT) {
    unsafe {
        let p = palette();
        FillRect(dc, &area, brush(p.window));
        let font = font_of(window);
        let text = window_text(window);
        let (title, more) = text.split_once('\n').unwrap_or((&text, ""));
        let mut face: LOGFONTW = std::mem::zeroed();
        GetObjectW(font, size_of::<LOGFONTW>() as i32, (&raw mut face).cast());
        face.lfHeight = face.lfHeight * 5 / 4;
        let large = CreateFontIndirectW(&face);
        let (line, high) = (line_height(window, font), line_height(window, large));
        let middle = middle(window);
        let row = |top: i32, height: i32| RECT { top, bottom: top + height, ..area };
        draw::text(dc, large, p.text, title, row(middle - high - line / 4, high), DT_CENTER | DT_TOP);
        draw::text(dc, font, p.gray, more, row(middle, line), DT_CENTER | DT_TOP);
        DeleteObject(large);
    }
}
