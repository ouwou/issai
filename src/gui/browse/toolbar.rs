//! The command bar and the arrows next to the address, drawn with the icons Windows itself uses.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::listing::{wide, z};

/// Icons of a font that comes with Windows 10 and later.
pub const FONT: &str = "Segoe MDL2 Assets";

pub struct Button {
    pub id: u16,
    pub glyph: u16,
    pub text: &'static str,
    /// Opens a menu.
    pub menu: bool,
}

pub const fn button(id: u16, glyph: u16, text: &'static str) -> Button {
    Button { id, glyph, text, menu: false }
}

/// Glyphs of `FONT` as an image list, in one colour.
pub unsafe fn glyphs(chars: &[u16], size: i32, color: COLORREF) -> HIMAGELIST {
    unsafe {
        let list = ImageList_Create(size, size, ILC_COLOR32, chars.len() as i32, 0);
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        ReleaseDC(null_mut(), screen);
        let font = CreateFontW(
            -size,
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            ANTIALIASED_QUALITY as u32,
            0,
            z(&wide(FONT)).as_ptr(),
        );
        let old_font = SelectObject(dc, font);
        let (r, g, b) = (color & 0xFF, color >> 8 & 0xFF, color >> 16 & 0xFF);
        for &c in chars {
            let mut header: BITMAPINFO = std::mem::zeroed();
            header.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            header.bmiHeader.biWidth = size;
            header.bmiHeader.biHeight = -size;
            header.bmiHeader.biPlanes = 1;
            header.bmiHeader.biBitCount = 32;
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(dc, &header, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            let old = SelectObject(dc, bitmap);
            let mut area = RECT { left: 0, top: 0, right: size, bottom: size };
            FillRect(dc, &area, GetStockObject(BLACK_BRUSH) as HBRUSH);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, 0xFF_FFFF);
            DrawTextW(dc, &c, 1, &mut area, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            GdiFlush();
            let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, (size * size * 4) as usize);
            for p in pixels.chunks_exact_mut(4) {
                // White on black: how much of each pixel the glyph covers.
                let a = p[0].max(p[1]).max(p[2]) as u32;
                p[0] = (b * a / 255) as u8;
                p[1] = (g * a / 255) as u8;
                p[2] = (r * a / 255) as u8;
                p[3] = a as u8;
            }
            SelectObject(dc, old);
            ImageList_Add(list, bitmap, null_mut());
            DeleteObject(bitmap);
        }
        SelectObject(dc, old_font);
        DeleteObject(font);
        DeleteDC(dc);
        list
    }
}

pub unsafe fn create(parent: HWND, id: u16, with_text: bool) -> HWND {
    unsafe {
        let style = WS_CHILD
            | WS_VISIBLE
            | TBSTYLE_FLAT
            | TBSTYLE_TOOLTIPS
            | TBSTYLE_TRANSPARENT
            | CCS_NODIVIDER as u32
            | CCS_NORESIZE as u32
            | CCS_NOPARENTALIGN as u32
            | if with_text { TBSTYLE_LIST } else { 0 };
        let bar = CreateWindowExW(
            0,
            z(&wide("ToolbarWindow32")).as_ptr(),
            null(),
            style,
            0,
            0,
            0,
            0,
            parent,
            id as usize as HMENU,
            null_mut(),
            null(),
        );
        SendMessageW(bar, TB_BUTTONSTRUCTSIZE, size_of::<TBBUTTON>(), 0);
        let extended = TBSTYLE_EX_DRAWDDARROWS | TBSTYLE_EX_HIDECLIPPEDBUTTONS;
        SendMessageW(bar, TB_SETEXTENDEDSTYLE, 0, extended as LPARAM);
        bar
    }
}

/// Puts the buttons on, `None` for a gap.
pub unsafe fn fill(bar: HWND, buttons: &[Option<&Button>], with_text: bool) {
    unsafe {
        let mut texts: Vec<Vec<u16>> = Vec::new();
        let mut all = Vec::new();
        let mut image = 0;
        for b in buttons {
            let mut t: TBBUTTON = std::mem::zeroed();
            match b {
                Some(b) => {
                    texts.push(z(&wide(b.text)));
                    t.iBitmap = image;
                    image += 1;
                    t.idCommand = b.id as i32;
                    t.fsState = TBSTATE_ENABLED as u8;
                    t.fsStyle = (BTNS_BUTTON
                        | BTNS_AUTOSIZE
                        | if with_text { BTNS_SHOWTEXT } else { 0 }
                        | if b.menu { BTNS_WHOLEDROPDOWN } else { 0 }) as u8;
                    t.iString = if with_text { texts.last().unwrap().as_ptr() as isize } else { -1 };
                }
                None => t.fsStyle = BTNS_SEP as u8,
            }
            all.push(t);
        }
        SendMessageW(bar, TB_ADDBUTTONSW, all.len(), all.as_ptr() as LPARAM);
    }
}

/// The icons, normal and greyed out, for the size of the window.
pub unsafe fn set_glyphs(bar: HWND, buttons: &[Option<&Button>], size: i32) -> [HIMAGELIST; 2] {
    unsafe {
        let chars: Vec<u16> = buttons.iter().flatten().map(|b| b.glyph).collect();
        let p = super::super::theme::palette();
        let normal = glyphs(&chars, size, p.icon);
        let disabled = glyphs(&chars, size, p.icon_disabled);
        let old = [
            SendMessageW(bar, TB_SETIMAGELIST, 0, normal as LPARAM) as HIMAGELIST,
            SendMessageW(bar, TB_SETDISABLEDIMAGELIST, 0, disabled as LPARAM) as HIMAGELIST,
        ];
        for o in old {
            if o != 0 {
                ImageList_Destroy(o);
            }
        }
        SendMessageW(bar, TB_AUTOSIZE, 0, 0);
        [normal, disabled]
    }
}

pub unsafe fn enable(bar: HWND, id: u16, on: bool) {
    unsafe { SendMessageW(bar, TB_ENABLEBUTTON, id as usize, on as LPARAM) };
}

/// How much room the buttons take.
pub unsafe fn size(bar: HWND) -> SIZE {
    unsafe {
        let mut s = SIZE { cx: 0, cy: 0 };
        SendMessageW(bar, TB_GETMAXSIZE, 0, &mut s as *mut _ as LPARAM);
        s
    }
}

/// Where a button is, in screen coordinates, to open its menu below it.
pub unsafe fn below(bar: HWND, id: u16) -> POINT {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        SendMessageW(bar, TB_GETRECT, id as usize, &mut r as *mut _ as LPARAM);
        let mut p = POINT { x: r.left, y: r.bottom };
        ClientToScreen(bar, &mut p);
        p
    }
}
