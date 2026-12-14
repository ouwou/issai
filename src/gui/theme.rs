//! Light or dark: as Windows is set by default, or as chosen in Options.
//!
//! Windows has dark versions of most standard controls, used once a program asks for them through
//! functions of uxtheme.dll that are exported only by number, as Explorer and Notepad++ use them.
//! What has none (the text of column headers and checkboxes, status bars, the menu bar) is drawn
//! here, and everything issai draws itself takes its colours from `palette`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyNameTextW, IsWindowEnabled, MAPVK_VK_TO_VSC, MapVirtualKeyW,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::BOOL;

use super::wide;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Choice {
    /// As Windows is set for apps.
    #[default]
    System,
    Light,
    Dark,
}

impl Choice {
    pub const ALL: [Choice; 3] = [Choice::System, Choice::Light, Choice::Dark];

    pub fn code(self) -> &'static str {
        match self {
            Choice::System => "system",
            Choice::Light => "light",
            Choice::Dark => "dark",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.code() == code.trim())
    }

    pub fn title(self) -> &'static str {
        match self {
            Choice::System => "Same as Windows",
            Choice::Light => "Light",
            Choice::Dark => "Dark",
        }
    }
}

static CHOICE: AtomicU8 = AtomicU8::new(0);
static DARK: AtomicBool = AtomicBool::new(false);

pub fn is_dark() -> bool {
    DARK.load(Ordering::Relaxed)
}

fn choice() -> Choice {
    Choice::ALL[CHOICE.load(Ordering::Relaxed) as usize % 3]
}

/// Whether Windows is set to show apps dark.
fn system_dark() -> bool {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let mut light: u32 = 1;
    let mut size = size_of::<u32>() as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            wide("AppsUseLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut light).cast(),
            &mut size,
        )
    };
    read == ERROR_SUCCESS && light == 0
}

fn high_contrast() -> bool {
    unsafe {
        let mut h: HIGHCONTRASTW = std::mem::zeroed();
        h.cbSize = size_of::<HIGHCONTRASTW>() as u32;
        SystemParametersInfoW(SPI_GETHIGHCONTRAST, h.cbSize, (&raw mut h).cast(), 0) != 0
            && h.dwFlags & HCF_HIGHCONTRASTON != 0
    }
}

/// Whether Windows' own windows are dark now.
pub fn is_windows_dark() -> bool {
    !high_contrast() && system_dark()
}

/// Dark, as chosen. High contrast always wins, with the colours the user picked for it.
fn wanted() -> bool {
    !high_contrast()
        && match choice() {
            Choice::System => system_dark(),
            Choice::Light => false,
            Choice::Dark => true,
        }
}

/// The version of Windows, as the number of its build, such as 19045.
fn build() -> u32 {
    let key = wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let mut text = [0u16; 16];
    let mut size = size_of_val(&text) as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            wide("CurrentBuildNumber").as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            text.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if read != ERROR_SUCCESS {
        return 0;
    }
    String::from_utf16_lossy(&text).trim_end_matches('\0').parse().unwrap_or(0)
}

/// A function of uxtheme.dll known only by its number. From Windows 10 1903 on, which is
/// where they mean what is assumed here.
unsafe fn ordinal(number: u16) -> Option<*const c_void> {
    unsafe {
        if build() < 18362 {
            return None;
        }
        let library = LoadLibraryW(wide("uxtheme.dll").as_ptr());
        if library.is_null() {
            return None;
        }
        GetProcAddress(library, number as usize as *const u8).map(|f| f as *const c_void)
    }
}

/// For the whole program: its menus, and whether windows may be dark.
fn set_app_mode(dark: bool) {
    unsafe {
        // SetPreferredAppMode: force dark or force light, so that it is as chosen here.
        if let Some(f) = ordinal(135) {
            let f: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            f(if dark { 2 } else { 3 });
        }
        // RefreshImmersiveColorPolicyState, FlushMenuThemes.
        for number in [104, 136] {
            if let Some(f) = ordinal(number) {
                let f: unsafe extern "system" fn() = std::mem::transmute(f);
                f();
            }
        }
    }
}

unsafe fn allow_dark(window: HWND, dark: bool) {
    unsafe {
        // AllowDarkModeForWindow.
        if let Some(f) = ordinal(133) {
            let f: unsafe extern "system" fn(HWND, i32) -> i32 = std::mem::transmute(f);
            f(window, dark as i32);
        }
    }
}

/// At start, before any window.
pub fn init(chosen: Choice) {
    CHOICE.store(chosen as u8, Ordering::Relaxed);
    let dark = wanted();
    DARK.store(dark, Ordering::Relaxed);
    set_app_mode(dark);
    begin_thread();
}

thread_local! {
    /// How the windows of this thread look.
    static SHOWN: Cell<bool> = const { Cell::new(false) };
}

/// For every other thread with windows, before it has any.
pub fn begin_thread() {
    SHOWN.set(is_dark());
}

/// After Options; whether it looks different now.
pub fn choose(chosen: Choice) -> bool {
    CHOICE.store(chosen as u8, Ordering::Relaxed);
    refresh()
}

/// After a change of Windows' settings: whether it looks different now. Then all windows of this
/// thread have been made to match.
pub fn refresh() -> bool {
    let dark = wanted();
    DARK.store(dark, Ordering::Relaxed);
    if SHOWN.replace(dark) == dark {
        return false;
    }
    set_app_mode(dark);
    unsafe extern "system" fn each(window: HWND, _: LPARAM) -> BOOL {
        unsafe {
            apply(window);
            // For what each window draws itself, such as the icons of its toolbars.
            SendMessageW(window, WM_THEMECHANGED, 0, 0);
        }
        1
    }
    unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(each), 0) };
    true
}

/// For a WM_SETTINGCHANGE: switches when Windows does.
pub fn setting_changed(lparam: LPARAM) {
    if lparam != 0 {
        let name = unsafe { wide_at(lparam as *const u16) };
        if name == "ImmersiveColorSet" || name == "WindowsThemeElement" {
            refresh();
        }
    }
}

unsafe fn wide_at(p: *const u16) -> String {
    unsafe {
        let mut n = 0;
        while *p.add(n) != 0 && n < 256 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    }
}

// ---- colours

/// Blue-green-red, as Windows takes them.
pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

#[derive(Clone, Copy)]
pub struct Palette {
    /// Behind lists, trees and boxes to type in.
    pub window: COLORREF,
    pub text: COLORREF,
    pub gray: COLORREF,
    /// Behind everything else, such as dialogs, bars and the menu bar.
    pub face: COLORREF,
    /// Frames of boxes.
    pub border: COLORREF,
    /// Lines between parts of a window.
    pub line: COLORREF,
    /// Under the mouse, and pressed.
    pub hot: COLORREF,
    pub pressed: COLORREF,
    pub icon: COLORREF,
    pub icon_disabled: COLORREF,
    /// Where there is nothing to show yet.
    pub empty: COLORREF,
    pub empty_text: COLORREF,
    /// Frames of the bars that show a share.
    pub bar_frame: COLORREF,
}

pub fn palette() -> Palette {
    let system = |i| unsafe { GetSysColor(i) };
    if is_dark() {
        Palette {
            window: rgb(25, 25, 25),
            text: rgb(255, 255, 255),
            gray: rgb(150, 150, 150),
            face: rgb(32, 32, 32),
            border: rgb(80, 80, 80),
            line: rgb(55, 55, 55),
            hot: rgb(55, 55, 55),
            pressed: rgb(75, 75, 75),
            icon: rgb(230, 230, 230),
            icon_disabled: rgb(95, 95, 95),
            empty: rgb(45, 45, 45),
            empty_text: rgb(170, 170, 170),
            bar_frame: rgb(85, 90, 100),
        }
    } else {
        Palette {
            window: system(COLOR_WINDOW),
            text: system(COLOR_WINDOWTEXT),
            gray: system(COLOR_GRAYTEXT),
            face: system(COLOR_BTNFACE),
            border: rgb(0xD9, 0xD9, 0xD9),
            line: rgb(0xE5, 0xE5, 0xE5),
            hot: rgb(0xE5, 0xF3, 0xFF),
            pressed: rgb(0xCC, 0xE8, 0xFF),
            icon: rgb(0x33, 0x33, 0x33),
            icon_disabled: rgb(0xBB, 0xBB, 0xBB),
            empty: system(COLOR_APPWORKSPACE),
            empty_text: system(COLOR_WINDOW),
            bar_frame: rgb(200, 205, 215),
        }
    }
}

thread_local! {
    static BRUSHES: RefCell<HashMap<COLORREF, isize>> = RefCell::new(HashMap::new());
}

/// Kept for as long as the program runs; there are only a few colours.
pub fn brush(color: COLORREF) -> HBRUSH {
    BRUSHES.with(|b| *b.borrow_mut().entry(color).or_insert_with(|| unsafe { CreateSolidBrush(color) } as isize))
        as HBRUSH
}

// ---- windows

/// The class of the folder windows, whose background is that of lists rather than of dialogs.
const WINDOW_COLOURED: [&str; 1] = ["issai-browse"];

fn class_of(window: HWND) -> String {
    let mut name = [0u16; 64];
    let n = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
    String::from_utf16_lossy(&name[..n.max(0) as usize])
}

unsafe fn set_theme(window: HWND, name: Option<&str>) {
    unsafe {
        match name {
            Some(n) => SetWindowTheme(window, wide(n).as_ptr(), null()),
            None => SetWindowTheme(window, null(), null()),
        };
    }
}

/// Makes a top-level window and everything in it light or dark, as is wanted now. For new
/// windows once their controls are made, and for all of them when it changes.
pub unsafe fn apply(window: HWND) {
    unsafe {
        let dark = is_dark();
        allow_dark(window, dark);
        // DWMWA_USE_IMMERSIVE_DARK_MODE, numbered 19 before Windows 10 20H1.
        let attribute = if build() >= 18985 { 20 } else { 19 };
        let on: BOOL = dark as BOOL;
        DwmSetWindowAttribute(window, attribute, (&raw const on).cast(), size_of::<BOOL>() as u32);
        let p = palette();
        let background = if WINDOW_COLOURED.contains(&class_of(window).as_str()) { p.window } else { p.face };
        let background = if dark {
            brush(background)
        } else {
            let i = if background == p.window { COLOR_WINDOW } else { COLOR_BTNFACE };
            GetSysColorBrush(i)
        };
        SetClassLongPtrW(window, GCLP_HBRBACKGROUND, background as isize);
        unsafe extern "system" fn each(child: HWND, _: LPARAM) -> BOOL {
            unsafe { apply_control(child) };
            1
        }
        EnumChildWindows(window, Some(each), 0);
        // The title bar changes only when it is drawn again.
        SetWindowPos(
            window,
            null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        RedrawWindow(window, null(), null_mut(), RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN);
    }
}

unsafe fn apply_control(control: HWND) {
    unsafe {
        let dark = is_dark();
        let p = palette();
        allow_dark(control, dark);
        let class = class_of(control).to_ascii_lowercase();
        match class.as_str() {
            "syslistview32" => {
                set_theme(control, Some("Explorer"));
                let header = SendMessageW(control, LVM_GETHEADER, 0, 0) as HWND;
                if !header.is_null() {
                    allow_dark(header, dark);
                    set_theme(header, Some("ItemsView"));
                    SendMessageW(header, WM_THEMECHANGED, 0, 0);
                }
                tooltips(SendMessageW(control, LVM_GETTOOLTIPS, 0, 0) as HWND);
                SendMessageW(control, LVM_SETBKCOLOR, 0, p.window as LPARAM);
                SendMessageW(control, LVM_SETTEXTBKCOLOR, 0, p.window as LPARAM);
                SendMessageW(control, LVM_SETTEXTCOLOR, 0, p.text as LPARAM);
                SetWindowSubclass(control, Some(list_proc), SUBCLASS, 0);
            }
            "systreeview32" => {
                set_theme(control, Some("Explorer"));
                let (back, text) = if dark { (p.window as isize, p.text as isize) } else { (-1, -1) };
                SendMessageW(control, TVM_SETBKCOLOR, 0, back);
                SendMessageW(control, TVM_SETTEXTCOLOR, 0, text);
                tooltips(SendMessageW(control, TVM_GETTOOLTIPS, 0, 0) as HWND);
            }
            "edit" | "combobox" => set_theme(control, if dark { Some("DarkMode_CFD") } else { None }),
            "button" => {
                let style = GetWindowLongW(control, GWL_STYLE) as u32 & BS_TYPEMASK as u32;
                let check = matches!(
                    style as i32,
                    BS_CHECKBOX | BS_AUTOCHECKBOX | BS_RADIOBUTTON | BS_AUTORADIOBUTTON | BS_3STATE | BS_AUTO3STATE
                );
                set_theme(control, if dark { Some("DarkMode_Explorer") } else { None });
                if check {
                    SetWindowSubclass(control, Some(check_proc), SUBCLASS, 0);
                }
            }
            "msctls_statusbar32" => {
                SetWindowSubclass(control, Some(status_proc), SUBCLASS, 0);
            }
            "toolbarwindow32" => tooltips(SendMessageW(control, TB_GETTOOLTIPS, 0, 0) as HWND),
            "scrollbar" | "listbox" => set_theme(control, Some("Explorer")),
            "msctls_hotkey32" => {
                SetWindowSubclass(control, Some(hotkey_proc), SUBCLASS, 0);
            }
            // Windows of issai's own with a sunken frame, such as the map of Disk Usage.
            _ if GetWindowLongW(control, GWL_EXSTYLE) as u32 & WS_EX_CLIENTEDGE != 0 => {
                SetWindowSubclass(control, Some(frame_proc), SUBCLASS, 0);
                SetWindowPos(
                    control,
                    null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            _ => {}
        }
        SendMessageW(control, WM_THEMECHANGED, 0, 0);
    }
}

unsafe fn tooltips(tips: HWND) {
    unsafe {
        if !tips.is_null() {
            allow_dark(tips, is_dark());
            set_theme(tips, Some(if is_dark() { "DarkMode_Explorer" } else { "Explorer" }));
        }
    }
}

const SUBCLASS: usize = 0x7EE3;

/// For WM_CTLCOLOR* messages to a window: its controls' colours, when dark.
pub unsafe fn control_color(message: u32, dc: WPARAM) -> Option<LRESULT> {
    if !is_dark() {
        return None;
    }
    let p = palette();
    let dc = dc as HDC;
    let back = match message {
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => p.window,
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLORDLG => p.face,
        _ => return None,
    };
    unsafe {
        SetTextColor(dc, p.text);
        SetBkColor(dc, back);
    }
    Some(brush(back) as LRESULT)
}

/// For WM_NOTIFY to a window: toolbars' text, when dark.
pub unsafe fn notify(lparam: LPARAM) -> Option<LRESULT> {
    unsafe {
        let header = &*(lparam as *const NMHDR);
        if !is_dark() || header.code != NM_CUSTOMDRAW || class_of(header.hwndFrom) != "ToolbarWindow32" {
            return None;
        }
        let draw = &mut *(lparam as *mut NMTBCUSTOMDRAW);
        let p = palette();
        Some(match draw.nmcd.dwDrawStage {
            CDDS_PREPAINT => (CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as LRESULT,
            CDDS_POSTPAINT => {
                separators(header.hwndFrom, draw.nmcd.hdc);
                CDRF_DODEFAULT as LRESULT
            }
            CDDS_ITEMPREPAINT => {
                let state = draw.nmcd.uItemState;
                draw.clrText = if state & CDIS_DISABLED != 0 { p.icon_disabled } else { p.text };
                draw.clrHighlightHotTrack = if state & (CDIS_SELECTED | CDIS_CHECKED) != 0 { p.pressed } else { p.hot };
                // Pressed and checked buttons get the same as those under the mouse.
                if state & (CDIS_SELECTED | CDIS_CHECKED) != 0 {
                    draw.nmcd.uItemState |= CDIS_HOT;
                }
                (CDRF_DODEFAULT | TBCDRF_USECDCOLORS | TBCDRF_HILITEHOTTRACK | TBCDRF_NOEDGES) as LRESULT
            }
            _ => CDRF_DODEFAULT as LRESULT,
        })
    }
}

/// The gaps between groups of buttons, which the dark style draws as wide grey bars: a thin
/// line instead.
unsafe fn separators(bar: HWND, dc: HDC) {
    unsafe {
        let p = palette();
        let parent = GetParent(bar);
        let back = GetClassLongPtrW(parent, GCLP_HBRBACKGROUND) as HBRUSH;
        let count = SendMessageW(bar, TB_BUTTONCOUNT, 0, 0).max(0) as usize;
        for i in 0..count {
            let mut button: TBBUTTON = std::mem::zeroed();
            SendMessageW(bar, TB_GETBUTTON, i, (&raw mut button) as LPARAM);
            if button.fsStyle as u32 & BTNS_SEP == 0 || button.fsState as u32 & TBSTATE_HIDDEN != 0 {
                continue;
            }
            let mut r: RECT = std::mem::zeroed();
            SendMessageW(bar, TB_GETITEMRECT, i, (&raw mut r) as LPARAM);
            FillRect(dc, &r, if back.is_null() { brush(p.window) } else { back });
            let x = (r.left + r.right) / 2;
            let inset = (r.bottom - r.top) / 5;
            let line = RECT { left: x, top: r.top + inset, right: x + 1, bottom: r.bottom - inset };
            FillRect(dc, &line, brush(p.line));
        }
    }
}

/// Column headers: their text, which their dark style leaves black.
unsafe extern "system" fn list_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if message == WM_NOTIFY && is_dark() {
            let header = &*(lparam as *const NMHDR);
            if header.code == NM_CUSTOMDRAW && header.hwndFrom == SendMessageW(window, LVM_GETHEADER, 0, 0) as HWND {
                let draw = &*(lparam as *const NMCUSTOMDRAW);
                match draw.dwDrawStage {
                    CDDS_PREPAINT => return CDRF_NOTIFYITEMDRAW as LRESULT,
                    CDDS_ITEMPREPAINT => {
                        SetTextColor(draw.hdc, palette().text);
                        return CDRF_DODEFAULT as LRESULT;
                    }
                    _ => {}
                }
            }
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

/// Checkboxes and option buttons: their text, which their dark style leaves black. The box is
/// drawn by their style, the text here.
unsafe extern "system" fn check_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if !is_dark() {
            return DefSubclassProc(window, message, wparam, lparam);
        }
        match message {
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(window, &mut ps);
                paint_check(window, dc);
                EndPaint(window, &ps);
                0
            }
            WM_PRINTCLIENT => {
                paint_check(window, wparam as HDC);
                0
            }
            // These draw at once, without WM_PAINT: drawn again, all of it.
            WM_ENABLE | BM_SETCHECK | BM_SETSTATE | WM_SETTEXT | WM_UPDATEUISTATE | WM_SETFOCUS | WM_KILLFOCUS
            | WM_MOUSEMOVE | WM_MOUSELEAVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_KEYDOWN | WM_KEYUP => {
                let result = DefSubclassProc(window, message, wparam, lparam);
                InvalidateRect(window, null(), 0);
                UpdateWindow(window);
                result
            }
            _ => DefSubclassProc(window, message, wparam, lparam),
        }
    }
}

unsafe fn paint_check(window: HWND, dc: HDC) {
    unsafe {
        let p = palette();
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(window, &mut r);
        FillRect(dc, &r, brush(p.face));
        let style = GetWindowLongW(window, GWL_STYLE) as u32;
        let kind = style & BS_TYPEMASK as u32;
        let radio = matches!(kind as i32, BS_RADIOBUTTON | BS_AUTORADIOBUTTON);
        let checked = SendMessageW(window, BM_GETCHECK, 0, 0) as u32;
        let state = SendMessageW(window, BM_GETSTATE, 0, 0) as u32;
        let enabled = IsWindowEnabled(window) != 0;
        let pressed = state & BST_PUSHED != 0;
        let hot = state & BST_HOT != 0;
        let part = if radio { BP_RADIOBUTTON } else { BP_CHECKBOX };
        // In both parts' numbering: unchecked, checked, mixed, each normal, hot, pressed, disabled.
        let base = match checked {
            BST_CHECKED => 4,
            BST_INDETERMINATE => 8,
            _ => 0,
        };
        let offset = if !enabled {
            4
        } else if pressed {
            3
        } else if hot {
            2
        } else {
            1
        };
        let theme = OpenThemeData(window, wide("Button").as_ptr());
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(window) as i32;
        let mut glyph = SIZE { cx: 13 * dpi / 96, cy: 13 * dpi / 96 };
        if theme != 0 {
            GetThemePartSize(theme, dc, part, base + offset, null(), TS_DRAW, &mut glyph);
        }
        let top = r.top + (r.bottom - r.top - glyph.cy) / 2;
        let box_ = RECT { left: r.left, top, right: r.left + glyph.cx, bottom: top + glyph.cy };
        if theme != 0 {
            DrawThemeBackground(theme, dc, part, base + offset, &box_, null());
            CloseThemeData(theme);
        }
        let font = SendMessageW(window, WM_GETFONT, 0, 0) as HFONT;
        let old = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, if enabled { p.text } else { p.gray });
        let length = GetWindowTextLengthW(window);
        let mut text = vec![0u16; length as usize + 1];
        GetWindowTextW(window, text.as_mut_ptr(), text.len() as i32);
        let mut area = RECT { left: box_.right + 4 * dpi / 96, ..r };
        let ui = SendMessageW(window, WM_QUERYUISTATE, 0, 0) as u32;
        let prefix = if ui & UISF_HIDEACCEL != 0 { DT_HIDEPREFIX } else { 0 };
        DrawTextW(dc, text.as_ptr(), length, &mut area, DT_LEFT | DT_VCENTER | DT_SINGLELINE | prefix);
        if GetFocus() == window && ui & UISF_HIDEFOCUS == 0 {
            let mut measured = area;
            DrawTextW(dc, text.as_ptr(), length, &mut measured, DT_LEFT | DT_SINGLELINE | DT_CALCRECT | prefix);
            let height = measured.bottom - measured.top;
            let focus = RECT {
                left: area.left - 1,
                top: r.top + (r.bottom - r.top - height) / 2 - 1,
                right: measured.right + 1,
                bottom: r.top + (r.bottom - r.top + height) / 2 + 1,
            };
            DrawFocusRect(dc, &focus);
        }
        SelectObject(dc, old);
    }
}

/// A sunken frame, drawn in the colours of the theme.
unsafe extern "system" fn frame_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if message != WM_NCPAINT || !is_dark() {
            return DefSubclassProc(window, message, wparam, lparam);
        }
        let p = palette();
        let mut r: RECT = std::mem::zeroed();
        GetWindowRect(window, &mut r);
        OffsetRect(&mut r, -r.left, -r.top);
        let dc = GetWindowDC(window);
        FrameRect(dc, &r, brush(p.border));
        InflateRect(&mut r, -1, -1);
        FrameRect(dc, &r, brush(p.window));
        ReleaseDC(window, dc);
        0
    }
}

/// The box for choosing a hotkey, which takes no colours: drawn here when dark.
unsafe extern "system" fn hotkey_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if !is_dark() {
            return DefSubclassProc(window, message, wparam, lparam);
        }
        match message {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(window, &mut ps);
                let p = palette();
                let mut r: RECT = std::mem::zeroed();
                GetClientRect(window, &mut r);
                FillRect(dc, &r, brush(p.window));
                let font = SendMessageW(window, WM_GETFONT, 0, 0) as HFONT;
                let old = SelectObject(dc, font);
                SetBkMode(dc, TRANSPARENT as i32);
                let enabled = IsWindowEnabled(window) != 0;
                SetTextColor(dc, if enabled { p.text } else { p.gray });
                let text = wide(&hotkey_text(SendMessageW(window, HKM_GETHOTKEY, 0, 0) as u16));
                let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(window) as i32;
                let mut area = RECT { left: r.left + 2 * dpi / 96, ..r };
                DrawTextW(dc, text.as_ptr(), -1, &mut area, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                let mut measured = area;
                DrawTextW(dc, text.as_ptr(), -1, &mut measured, DT_LEFT | DT_SINGLELINE | DT_CALCRECT | DT_NOPREFIX);
                if GetFocus() == window {
                    SetCaretPos(measured.right, r.top + (r.bottom - r.top - (measured.bottom - measured.top)) / 2);
                }
                SelectObject(dc, old);
                EndPaint(window, &ps);
                0
            }
            WM_NCPAINT if GetWindowLongW(window, GWL_STYLE) as u32 & WS_BORDER != 0 => {
                let mut r: RECT = std::mem::zeroed();
                GetWindowRect(window, &mut r);
                OffsetRect(&mut r, -r.left, -r.top);
                let dc = GetWindowDC(window);
                FrameRect(dc, &r, brush(palette().border));
                ReleaseDC(window, dc);
                0
            }
            _ => {
                let result = DefSubclassProc(window, message, wparam, lparam);
                if matches!(message, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP | HKM_SETHOTKEY | WM_ENABLE) {
                    InvalidateRect(window, null(), 0);
                }
                result
            }
        }
    }
}

/// As the box shows it, such as Ctrl + Alt + F.
fn hotkey_text(value: u16) -> String {
    let (key, flags) = (value & 0xFF, (value >> 8) as u8);
    if key == 0 && flags == 0 {
        return "None".into();
    }
    let mut parts: Vec<String> = Vec::new();
    for (flag, name) in [(HOTKEYF_CONTROL, "Ctrl"), (HOTKEYF_SHIFT, "Shift"), (HOTKEYF_ALT, "Alt")] {
        if flags & flag as u8 != 0 {
            parts.push(name.into());
        }
    }
    if key != 0 {
        let scan = unsafe { MapVirtualKeyW(key as u32, MAPVK_VK_TO_VSC) };
        let extended = if flags & HOTKEYF_EXT as u8 != 0 { 1 << 24 } else { 0 };
        let mut name = [0u16; 64];
        let n = unsafe { GetKeyNameTextW((scan << 16 | extended) as i32, name.as_mut_ptr(), name.len() as i32) };
        parts.push(if n > 0 { String::from_utf16_lossy(&name[..n as usize]) } else { format!("{key:#x}") });
    }
    parts.join(" + ")
}

/// Status bars, which have no dark style.
unsafe extern "system" fn status_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if !is_dark() {
            return DefSubclassProc(window, message, wparam, lparam);
        }
        match message {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(window, &mut ps);
                paint_status(window, dc);
                EndPaint(window, &ps);
                0
            }
            WM_PRINTCLIENT => {
                paint_status(window, wparam as HDC);
                0
            }
            _ => DefSubclassProc(window, message, wparam, lparam),
        }
    }
}

unsafe fn paint_status(window: HWND, dc: HDC) {
    unsafe {
        let p = palette();
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(window, &mut r);
        FillRect(dc, &r, brush(p.face));
        let top = RECT { bottom: r.top + 1, ..r };
        FillRect(dc, &top, brush(p.line));
        let font = SendMessageW(window, WM_GETFONT, 0, 0) as HFONT;
        let old = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, p.text);
        let count = SendMessageW(window, SB_GETPARTS, 0, 0).clamp(0, 32) as usize;
        let mut edges = vec![0i32; count];
        SendMessageW(window, SB_GETPARTS, count, edges.as_mut_ptr() as LPARAM);
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(window) as i32;
        let pad = 6 * dpi / 96;
        let mut left = r.left;
        for (i, &edge) in edges.iter().enumerate() {
            let right = if edge < 0 { r.right } else { edge };
            let length = SendMessageW(window, SB_GETTEXTLENGTHW, i, 0) as u32 & 0xFFFF;
            let mut text = vec![0u16; length as usize + 1];
            SendMessageW(window, SB_GETTEXTW, i, text.as_mut_ptr() as LPARAM);
            let mut area = RECT { left: left + pad, top: r.top + 1, right: right - pad, bottom: r.bottom };
            DrawTextW(
                dc,
                text.as_ptr(),
                length as i32,
                &mut area,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            if i + 1 < edges.len() && edge >= 0 {
                let line = RECT { left: right - 1, top: r.top + 4 * dpi / 96, right, bottom: r.bottom - 4 * dpi / 96 };
                FillRect(dc, &line, brush(p.line));
            }
            left = right;
        }
        // The grip for resizing, as dots.
        let style = GetWindowLongW(window, GWL_STYLE) as u32;
        let parent = GetParent(window);
        if style & SBARS_SIZEGRIP != 0 && IsZoomed(parent) == 0 {
            let dot = (2 * dpi / 96).max(1);
            let step = dot * 2;
            // A triangle of dots in the corner, as Windows draws it.
            for i in 0..3 {
                for j in 0..3 {
                    if i + j >= 2 {
                        let (x, y) = (r.right - step * (3 - i), r.bottom - step * (3 - j));
                        FillRect(dc, &RECT { left: x, top: y, right: x + dot, bottom: y + dot }, brush(p.gray));
                    }
                }
            }
        }
        SelectObject(dc, old);
    }
}

// ---- the menu bar, for windows that have one

/// Undocumented messages Windows sends to draw a menu bar, as used by dark-mode programs.
const WM_UAHDRAWMENU: u32 = 0x0091;
const WM_UAHDRAWMENUITEM: u32 = 0x0092;

#[repr(C)]
struct UahMenu {
    menu: HMENU,
    dc: HDC,
    flags: u32,
}

#[repr(C)]
struct UahDrawMenuItem {
    draw: DRAWITEMSTRUCT,
    menu: UahMenu,
    position: i32,
    // Metrics follow, not needed here.
}

/// For a window with a menu bar, before anything else: draws the bar dark when it should be.
pub unsafe fn menu_bar(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    unsafe {
        if !is_dark() {
            return None;
        }
        let p = palette();
        match message {
            WM_UAHDRAWMENU => {
                let menu = &*(lparam as *const UahMenu);
                let mut info: MENUBARINFO = std::mem::zeroed();
                info.cbSize = size_of::<MENUBARINFO>() as u32;
                GetMenuBarInfo(window, OBJID_MENU, 0, &mut info);
                let mut w: RECT = std::mem::zeroed();
                GetWindowRect(window, &mut w);
                let mut bar = info.rcBar;
                OffsetRect(&mut bar, -w.left, -w.top);
                FillRect(menu.dc, &bar, brush(p.face));
                Some(1)
            }
            WM_UAHDRAWMENUITEM => {
                let item = &*(lparam as *const UahDrawMenuItem);
                let mut text = [0u16; 128];
                let mut info: MENUITEMINFOW = std::mem::zeroed();
                info.cbSize = size_of::<MENUITEMINFOW>() as u32;
                info.fMask = MIIM_STRING;
                info.dwTypeData = text.as_mut_ptr();
                info.cch = text.len() as u32 - 1;
                GetMenuItemInfoW(item.menu.menu, item.position as u32, 1, &mut info);
                let state = item.draw.itemState;
                let back = if state & (ODS_HOTLIGHT | ODS_SELECTED) != 0 { p.hot } else { p.face };
                FillRect(item.draw.hDC, &item.draw.rcItem, brush(back));
                let disabled = state & (ODS_INACTIVE | ODS_GRAYED | ODS_DISABLED) != 0;
                SetBkMode(item.draw.hDC, TRANSPARENT as i32);
                SetTextColor(item.draw.hDC, if disabled { p.gray } else { p.text });
                let prefix = if state & ODS_NOACCEL != 0 { DT_HIDEPREFIX } else { 0 };
                let mut r = item.draw.rcItem;
                DrawTextW(item.draw.hDC, text.as_ptr(), -1, &mut r, DT_CENTER | DT_VCENTER | DT_SINGLELINE | prefix);
                Some(1)
            }
            WM_NCPAINT | WM_NCACTIVATE => {
                let result = DefWindowProcW(window, message, wparam, lparam);
                // A light line Windows draws under the menu bar.
                let mut client: RECT = std::mem::zeroed();
                GetClientRect(window, &mut client);
                MapWindowPoints(window, null_mut(), (&raw mut client).cast(), 2);
                let mut w: RECT = std::mem::zeroed();
                GetWindowRect(window, &mut w);
                OffsetRect(&mut client, -w.left, -w.top);
                let line = RECT { top: client.top - 1, bottom: client.top, ..client };
                let dc = GetWindowDC(window);
                FillRect(dc, &line, brush(p.face));
                ReleaseDC(window, dc);
                Some(result)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_choices() {
        for c in Choice::ALL {
            assert_eq!(Choice::from_code(c.code()), Some(c));
        }
        assert_eq!(Choice::from_code("purple"), None);
        assert_eq!(rgb(1, 2, 3), 0x03_02_01);
        assert!(build() >= 10_000, "{}", build());
        assert_eq!(hotkey_text(0), "None");
        assert_eq!(hotkey_text((6 << 8) | b'F' as u16), "Ctrl + Alt + F");
    }
}
