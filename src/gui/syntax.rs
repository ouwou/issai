//! The search syntax, in a window of its own that can stay open beside the search while typing.

use std::cell::RefCell;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::SetScrollInfo;
use windows_sys::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi, SystemParametersInfoForDpi,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_NEXT, VK_PRIOR, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::{draw, theme, wide};
use crate::query::SYNTAX;

const CLASS: &str = "issai-syntax";
const TITLE: &str = "Search Syntax";
const EXAMPLE: &str = "All of these go together, as in `report ext:pdf dm:thisyear`";
const STYLE: WINDOW_STYLE = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
// Sizes at 96 DPI.
const MARGIN: i32 = 20;
const COLUMN_GAP: i32 = 24;
const WIDEST_CODE: i32 = 180;
const MEANING: i32 = 380;
const ROW_GAP: i32 = 3;
const BELOW_HEADING: i32 = 5;
const SECTION_GAP: i32 = 14;

#[derive(Clone, Copy, PartialEq)]
#[repr(usize)]
enum Ink {
    Heading,
    Code,
    Text,
    Quiet,
}

struct Piece {
    text: &'static str,
    at: RECT,
    ink: Ink,
}

struct Fonts {
    text: HFONT,
    strong: HFONT,
    code: HFONT,
}

impl Fonts {
    unsafe fn new(dpi: u32) -> Self {
        unsafe {
            let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
            metrics.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
            let (size, to) = (metrics.cbSize, (&raw mut metrics).cast());
            SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, size, to, 0, dpi);
            let mut face = metrics.lfMessageFont;
            let text = CreateFontIndirectW(&face);
            face.lfWeight = FW_BOLD as i32;
            let strong = CreateFontIndirectW(&face);
            face.lfWeight = FW_NORMAL as i32;
            let name: Vec<u16> = "Consolas".encode_utf16().collect();
            face.lfFaceName = [0; 32];
            face.lfFaceName[..name.len()].copy_from_slice(&name);
            let code = CreateFontIndirectW(&face);
            Self { text, strong, code }
        }
    }

    fn of(&self, ink: Ink) -> HFONT {
        match ink {
            Ink::Heading => self.strong,
            Ink::Code => self.code,
            Ink::Text | Ink::Quiet => self.text,
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for font in [self.text, self.strong, self.code] {
            unsafe { DeleteObject(font) };
        }
    }
}

struct Syntax {
    window: HWND,
    dpi: u32,
    fonts: Fonts,
    pieces: Vec<Piece>,
    content: SIZE,
    scroll: i32,
    /// How far one step of the wheel or an arrow key scrolls.
    line: i32,
}

thread_local! {
    static OPEN: RefCell<Option<Syntax>> = const { RefCell::new(None) };
}

/// Nothing while it is in use already, as when changing the scroll bar sends a message at once.
fn with<T>(f: impl FnOnce(&mut Syntax) -> T) -> Option<T> {
    OPEN.with(|o| o.try_borrow_mut().ok()?.as_mut().map(f))
}

/// For when Search is hidden, which does not hide this with it.
pub unsafe fn close() {
    let window = OPEN.with(|o| o.borrow().as_ref().map(|s| s.window));
    if let Some(window) = window {
        unsafe { DestroyWindow(window) };
    }
}

/// Shows the syntax next to `owner`, or brings it forward if it is open already.
pub unsafe fn show(owner: HWND, offscreen: bool) {
    unsafe {
        if let Some(window) = OPEN.with(|o| o.borrow().as_ref().map(|s| s.window)) {
            SetForegroundWindow(window);
            return;
        }
        let instance = GetModuleHandleW(null());
        let class_name = wide(CLASS);
        let mut class: WNDCLASSEXW = std::mem::zeroed();
        class.cbSize = size_of::<WNDCLASSEXW>() as u32;
        class.lpfnWndProc = Some(proc);
        class.hInstance = instance;
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.lpszClassName = class_name.as_ptr();
        // Fails harmlessly the second time.
        RegisterClassExW(&class);
        let extended = if offscreen { WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE } else { 0 };
        let title = wide(TITLE);
        let mut o: RECT = std::mem::zeroed();
        GetWindowRect(owner, &mut o);
        // On the owner's screen from the start, so as to be laid out for its DPI.
        let (name, text) = (class_name.as_ptr(), title.as_ptr());
        let window =
            CreateWindowExW(extended, name, text, STYLE, o.left, o.top, 0, 0, owner, null_mut(), instance, null());
        if window.is_null() {
            return;
        }
        let dpi = GetDpiForWindow(window);
        let mut syntax = Syntax {
            window,
            dpi,
            fonts: Fonts::new(dpi),
            pieces: Vec::new(),
            content: SIZE { cx: 0, cy: 0 },
            scroll: 0,
            line: 0,
        };
        syntax.lay_out();
        let size = syntax.frame_size(&work_area(owner));
        OPEN.with(|o| *o.borrow_mut() = Some(syntax));
        theme::apply(window);
        let (x, y) = if offscreen { (o.left, o.top) } else { beside(&o, size, &work_area(owner)) };
        SetWindowPos(window, null_mut(), x, y, size.cx, size.cy, SWP_NOZORDER | SWP_NOACTIVATE);
        ShowWindow(window, if offscreen { SW_SHOWNOACTIVATE } else { SW_SHOW });
    }
}

/// Where a window of this size goes: to the right of the owner, to its left, or over it, whichever
/// fits on the screen first.
fn beside(owner: &RECT, size: SIZE, work: &RECT) -> (i32, i32) {
    let x = if owner.right + size.cx <= work.right {
        owner.right
    } else if owner.left - size.cx >= work.left {
        owner.left - size.cx
    } else {
        (owner.left + owner.right - size.cx) / 2
    };
    let x = x.clamp(work.left, (work.right - size.cx).max(work.left));
    (x, owner.top.clamp(work.top, (work.bottom - size.cy).max(work.top)))
}

pub unsafe fn work_area(window: HWND) -> RECT {
    unsafe {
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST), &mut info);
        info.rcWork
    }
}

/// Lays out text word by word, in lines of a width, with what is between backticks in the font
/// for what to type. Words of both fonts stand on the same line.
struct Flow<'a> {
    dc: HDC,
    fonts: &'a Fonts,
    /// Of each font, how far below the top of a line its text starts.
    down: [i32; 4],
    line: i32,
    pieces: Vec<Piece>,
}

impl<'a> Flow<'a> {
    unsafe fn new(dc: HDC, fonts: &'a Fonts) -> Self {
        let inks = [Ink::Heading, Ink::Code, Ink::Text, Ink::Quiet];
        let metrics = inks.map(|ink| unsafe {
            let old = SelectObject(dc, fonts.of(ink));
            let mut m: TEXTMETRICW = std::mem::zeroed();
            GetTextMetricsW(dc, &mut m);
            SelectObject(dc, old);
            m
        });
        let ascent = metrics.iter().map(|m| m.tmAscent).max().unwrap_or(0);
        let down = metrics.map(|m| ascent - m.tmAscent);
        let line = (0..4).map(|i| down[i] + metrics[i].tmHeight).max().unwrap_or(0);
        Self { dc, fonts, down, line, pieces: Vec::new() }
    }

    fn width(&self, ink: Ink, text: &str) -> i32 {
        unsafe { draw::text_size(self.dc, self.fonts.of(ink), text).cx }
    }

    /// Returns the height of the lines. Text between spaces stays together, also where the font
    /// changes within it.
    fn run(&mut self, text: &'static str, ink: Ink, left: i32, top: i32, width: i32) -> i32 {
        let (mut x, mut y) = (0, 0);
        let mut code = false;
        let mut word: Vec<(Ink, &'static str)> = Vec::new();
        let mut start = 0;
        for (i, b) in text.bytes().enumerate().chain([(text.len(), b' ')]) {
            if b != b'`' && b != b' ' {
                continue;
            }
            let now = if code { Ink::Code } else { ink };
            if start < i {
                word.push((now, &text[start..i]));
            }
            start = i + 1;
            if b == b'`' {
                code = !code;
                continue;
            }
            let w: i32 = word.iter().map(|&(ink, part)| self.width(ink, part)).sum();
            if x > 0 && x + w > width {
                (x, y) = (0, y + self.line);
            }
            for (ink, part) in std::mem::take(&mut word) {
                let (l, t, w) = (left + x, top + y + self.down[ink as usize], self.width(ink, part));
                self.pieces.push(Piece {
                    text: part,
                    at: RECT { left: l, top: t, right: l + w, bottom: t + self.line },
                    ink,
                });
                x += w;
            }
            x += self.width(now, " ");
        }
        y + self.line
    }
}

impl Syntax {
    fn px(&self, n: i32) -> i32 {
        n * self.dpi as i32 / 96
    }

    /// Places every piece of text, at the top of the content.
    unsafe fn lay_out(&mut self) {
        unsafe {
            let dc = GetDC(self.window);
            let mut flow = Flow::new(dc, &self.fonts);
            let rows = || SYNTAX.iter().flat_map(|(_, rows)| rows.iter());
            let widest = rows().map(|(code, _)| flow.width(Ink::Code, code)).max().unwrap_or(0);
            let code_width = widest.min(self.px(WIDEST_CODE));
            let left = self.px(MARGIN);
            let meaning_left = left + code_width + self.px(COLUMN_GAP);
            let right = meaning_left + self.px(MEANING);

            let mut y = self.px(MARGIN);
            y += flow.run(EXAMPLE, Ink::Quiet, left, y, right - left) + self.px(SECTION_GAP);
            for (i, (title, rows)) in SYNTAX.iter().enumerate() {
                if i > 0 {
                    y += self.px(SECTION_GAP);
                }
                y += flow.run(title, Ink::Heading, left, y, right - left) + self.px(BELOW_HEADING);
                for (code, meaning) in rows.iter() {
                    let code_height = flow.run(code, Ink::Code, left, y, code_width);
                    let meaning_height = flow.run(meaning, Ink::Text, meaning_left, y, right - meaning_left);
                    y += code_height.max(meaning_height) + self.px(ROW_GAP);
                }
            }
            ReleaseDC(self.window, dc);
            self.content = SIZE { cx: right + self.px(MARGIN), cy: y - self.px(ROW_GAP) + self.px(MARGIN) };
            self.line = flow.line;
            self.pieces = flow.pieces;
        }
    }

    /// The size of the window for all of the content, or as much as fits on the screen.
    unsafe fn frame_size(&self, work: &RECT) -> SIZE {
        unsafe {
            let extended = GetWindowLongW(self.window, GWL_EXSTYLE) as u32;
            let mut r = RECT { left: 0, top: 0, right: self.content.cx, bottom: self.content.cy };
            AdjustWindowRectExForDpi(&mut r, STYLE, 0, extended, self.dpi);
            let (mut w, mut h) = (r.right - r.left, r.bottom - r.top);
            let most = (work.bottom - work.top) * 9 / 10;
            if h > most {
                h = most;
                w += GetSystemMetricsForDpi(SM_CXVSCROLL, self.dpi);
            }
            SIZE { cx: w, cy: h }
        }
    }

    /// The scroll position, kept within the content, and the scroll bar to match.
    unsafe fn scroll_to(&mut self, to: i32) {
        unsafe {
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(self.window, &mut client);
            let page = client.bottom - client.top;
            let to = to.clamp(0, (self.content.cy - page).max(0));
            let by = self.scroll - to;
            self.scroll = to;
            let info = SCROLLINFO {
                cbSize: size_of::<SCROLLINFO>() as u32,
                fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                nMin: 0,
                nMax: self.content.cy - 1,
                nPage: page.max(0) as u32,
                nPos: to,
                nTrackPos: 0,
            };
            SetScrollInfo(self.window, SB_VERT, &info, 1);
            if by != 0 {
                ScrollWindowEx(self.window, 0, by, null(), null(), null_mut(), null_mut(), SW_INVALIDATE);
            }
        }
    }

    unsafe fn paint(&self, dc: HDC, area: RECT) {
        unsafe {
            let palette = theme::palette();
            draw::fill(dc, &area, palette.window);
            for piece in &self.pieces {
                let mut at = piece.at;
                (at.top, at.bottom) = (at.top - self.scroll, at.bottom - self.scroll);
                if at.bottom < area.top || at.top > area.bottom {
                    continue;
                }
                let color = match piece.ink {
                    Ink::Heading | Ink::Text => palette.text,
                    Ink::Code => palette.accent,
                    Ink::Quiet => palette.gray,
                };
                let old = SelectObject(dc, self.fonts.of(piece.ink));
                SetTextColor(dc, color);
                DrawTextW(dc, wide(piece.text).as_ptr(), -1, &mut at, DT_SINGLELINE | DT_NOPREFIX | DT_NOCLIP);
                SelectObject(dc, old);
            }
        }
    }
}

unsafe extern "system" fn proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match message {
            WM_PAINT => {
                draw::paint(window, |dc, area| {
                    with(|s| s.paint(dc, area));
                });
                0
            }
            WM_PRINTCLIENT => {
                let dc = wparam as HDC;
                let mut area: RECT = std::mem::zeroed();
                GetClientRect(window, &mut area);
                SetBkMode(dc, TRANSPARENT as i32);
                with(|s| s.paint(dc, area));
                0
            }
            WM_ERASEBKGND => 1,
            WM_THEMECHANGED => {
                InvalidateRect(window, null(), 1);
                0
            }
            WM_SIZE => {
                with(|s| s.scroll_to(s.scroll));
                0
            }
            WM_MOUSEWHEEL => {
                // Touchpads send much less than a whole step at a time.
                let by = (wparam >> 16) as u16 as i16 as i32;
                with(|s| s.scroll_to(s.scroll - by * 3 * s.line / WHEEL_DELTA as i32));
                0
            }
            WM_VSCROLL => {
                with(|s| {
                    let mut client: RECT = std::mem::zeroed();
                    GetClientRect(window, &mut client);
                    let page = client.bottom - client.top;
                    let to = match (wparam & 0xFFFF) as i32 {
                        SB_LINEUP => s.scroll - s.line,
                        SB_LINEDOWN => s.scroll + s.line,
                        SB_PAGEUP => s.scroll - page,
                        SB_PAGEDOWN => s.scroll + page,
                        SB_TOP => 0,
                        SB_BOTTOM => s.content.cy,
                        SB_THUMBTRACK | SB_THUMBPOSITION => {
                            let mut info: SCROLLINFO = std::mem::zeroed();
                            info.cbSize = size_of::<SCROLLINFO>() as u32;
                            info.fMask = SIF_TRACKPOS;
                            GetScrollInfo(window, SB_VERT, &mut info);
                            info.nTrackPos
                        }
                        _ => s.scroll,
                    };
                    s.scroll_to(to);
                });
                0
            }
            WM_KEYDOWN => {
                let key = wparam as u16;
                if key == VK_ESCAPE || key == VK_F1 {
                    DestroyWindow(window);
                    return 0;
                }
                let bar = match key {
                    VK_UP => SB_LINEUP,
                    VK_DOWN => SB_LINEDOWN,
                    VK_PRIOR => SB_PAGEUP,
                    VK_NEXT => SB_PAGEDOWN,
                    VK_HOME => SB_TOP,
                    VK_END => SB_BOTTOM,
                    _ => return DefWindowProcW(window, message, wparam, lparam),
                };
                SendMessageW(window, WM_VSCROLL, bar as usize, 0);
                0
            }
            WM_DPICHANGED => {
                let size = with(|s| {
                    s.dpi = (wparam & 0xFFFF) as u32;
                    s.fonts = Fonts::new(s.dpi);
                    s.lay_out();
                    s.frame_size(&work_area(window))
                });
                if let Some(size) = size {
                    let r = &*(lparam as *const RECT);
                    SetWindowPos(window, null_mut(), r.left, r.top, size.cx, size.cy, SWP_NOZORDER | SWP_NOACTIVATE);
                    InvalidateRect(window, null(), 1);
                }
                0
            }
            WM_DESTROY => {
                // Dropping it frees the fonts.
                OPEN.with(|o| o.borrow_mut().take());
                0
            }
            _ => DefWindowProcW(window, message, wparam, lparam),
        }
    }
}
