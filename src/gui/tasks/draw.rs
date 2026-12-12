//! Drawing for the Task Manager: without flicker, and with smooth lines.

use std::ptr::null_mut;
use std::sync::Once;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::gui::theme::{self, rgb};
use crate::gui::wide;

/// The colours of graphs. Tell each other apart for all kinds of colour vision on both
/// backgrounds, in this order and in the pairs that share a graph: green with blue, and violet
/// with orange.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hue {
    Blue,
    Magenta,
    Green,
    Violet,
    Orange,
}

impl Hue {
    pub fn color(self) -> COLORREF {
        let (light, dark) = match self {
            Hue::Blue => (rgb(0x25, 0x7D, 0xE0), rgb(0x33, 0x8C, 0xED)),
            Hue::Magenta => (rgb(0xEE, 0x7F, 0xAC), rgb(0xE2, 0x4D, 0x8B)),
            Hue::Green => (rgb(0x00, 0x8A, 0x17), rgb(0x0A, 0xAC, 0x23)),
            Hue::Violet => (rgb(0x6A, 0x4C, 0xE2), rgb(0x98, 0x87, 0xEF)),
            Hue::Orange => (rgb(0xF4, 0x72, 0x30), rgb(0xE7, 0x66, 0x24)),
        };
        if theme::is_dark() { dark } else { light }
    }
}

/// Lines within graphs, hardly there.
pub fn grid_color() -> COLORREF {
    if theme::is_dark() { rgb(0x30, 0x30, 0x30) } else { rgb(0xE7, 0xE7, 0xE7) }
}

/// Draws into memory and shows it all at once.
pub unsafe fn buffered(dc: HDC, area: &RECT, draw: impl FnOnce(HDC)) {
    unsafe {
        let (w, h) = (area.right - area.left, area.bottom - area.top);
        if w <= 0 || h <= 0 {
            return;
        }
        let memory = CreateCompatibleDC(dc);
        let bitmap = CreateCompatibleBitmap(dc, w, h);
        if memory.is_null() || bitmap.is_null() {
            // Better with some flicker than not at all.
            DeleteObject(bitmap);
            DeleteDC(memory);
            SetBkMode(dc, TRANSPARENT as i32);
            return draw(dc);
        }
        let old = SelectObject(memory, bitmap);
        SetViewportOrgEx(memory, -area.left, -area.top, null_mut());
        SetBkMode(memory, TRANSPARENT as i32);
        draw(memory);
        SetViewportOrgEx(memory, 0, 0, null_mut());
        BitBlt(dc, area.left, area.top, w, h, memory, 0, 0, SRCCOPY);
        SelectObject(memory, old);
        DeleteObject(bitmap);
        DeleteDC(memory);
    }
}

/// Answers WM_PAINT.
pub unsafe fn paint(window: HWND, draw: impl FnOnce(HDC, RECT)) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let dc = BeginPaint(window, &mut ps);
        let mut area: RECT = std::mem::zeroed();
        GetClientRect(window, &mut area);
        buffered(dc, &area, |dc| draw(dc, area));
        EndPaint(window, &ps);
    }
}

pub unsafe fn text(dc: HDC, font: HFONT, color: COLORREF, text: &str, area: RECT, how: DRAW_TEXT_FORMAT) {
    unsafe {
        let old = SelectObject(dc, font);
        SetTextColor(dc, color);
        let mut area = area;
        let how = how | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS;
        DrawTextW(dc, wide(text).as_ptr(), -1, &mut area, how);
        SelectObject(dc, old);
    }
}

pub unsafe fn text_size(dc: HDC, font: HFONT, text: &str) -> SIZE {
    unsafe {
        let old = SelectObject(dc, font);
        let text: Vec<u16> = text.encode_utf16().collect();
        let mut size: SIZE = std::mem::zeroed();
        GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut size);
        SelectObject(dc, old);
        size
    }
}

pub unsafe fn fill(dc: HDC, area: &RECT, color: COLORREF) {
    unsafe { FillRect(dc, area, theme::brush(color)) };
}

pub unsafe fn frame(dc: HDC, area: &RECT, color: COLORREF) {
    unsafe { FrameRect(dc, area, theme::brush(color)) };
}

/// Draws lines without steps, within an area.
pub struct Smooth(*mut GpGraphics);

impl Smooth {
    /// None if Windows cannot, in which case there are no graphs.
    pub unsafe fn new(dc: HDC) -> Option<Self> {
        static START: Once = Once::new();
        unsafe {
            START.call_once(|| {
                let input = GdiplusStartupInput { GdiplusVersion: 1, ..std::mem::zeroed() };
                let mut token = 0;
                GdiplusStartup(&mut token, &input, null_mut());
            });
            let mut graphics = null_mut();
            if GdipCreateFromHDC(dc, &mut graphics) != 0 || graphics.is_null() {
                return None;
            }
            GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias);
            Some(Self(graphics))
        }
    }

    /// `opacity` from 0 to 255.
    fn argb(color: COLORREF, opacity: u32) -> u32 {
        opacity << 24 | (color & 0xFF) << 16 | color & 0xFF00 | color >> 16 & 0xFF
    }

    pub unsafe fn line(&self, points: &[PointF], color: COLORREF, width: f32) {
        unsafe {
            let mut pen = null_mut();
            if GdipCreatePen1(Self::argb(color, 255), width, UnitPixel, &mut pen) == 0 {
                GdipSetPenLineJoin(pen, LineJoinRound);
                GdipDrawLines(self.0, pen, points.as_ptr(), points.len() as i32);
                GdipDeletePen(pen);
            }
        }
    }

    pub unsafe fn shape(&self, points: &[PointF], color: COLORREF, opacity: u32) {
        unsafe {
            let mut brush = null_mut();
            if GdipCreateSolidFill(Self::argb(color, opacity), &mut brush) == 0 {
                GdipFillPolygon(self.0, brush.cast(), points.as_ptr(), points.len() as i32, FillModeAlternate);
                GdipDeleteBrush(brush.cast());
            }
        }
    }

    pub unsafe fn dot(&self, at: PointF, radius: f32, color: COLORREF) {
        unsafe {
            let mut brush = null_mut();
            if GdipCreateSolidFill(Self::argb(color, 255), &mut brush) == 0 {
                let (x, y, size) = (at.X - radius, at.Y - radius, 2.0 * radius);
                GdipFillEllipse(self.0, brush.cast(), x, y, size, size);
                GdipDeleteBrush(brush.cast());
            }
        }
    }
}

impl Drop for Smooth {
    fn drop(&mut self) {
        unsafe { GdipDeleteGraphics(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_colours_around() {
        assert_eq!(Smooth::argb(rgb(0x12, 0x34, 0x56), 255), 0xFF12_3456);
        assert_eq!(Smooth::argb(rgb(0xFF, 0, 1), 16), 0x10FF_0001);
    }
}
