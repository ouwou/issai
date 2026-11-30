//! Draws text in which the matching parts are bold.

use std::ops::Range;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW};

use super::text::to_wide;

#[derive(Clone, Copy)]
pub struct Fonts {
    pub plain: HFONT,
    pub bold: HFONT,
}

#[derive(Debug, PartialEq)]
struct Run {
    text: Vec<u16>,
    bold: bool,
}

/// Text of which something is bold.
pub struct Line(Vec<Run>);

impl Line {
    /// `bold` is in order and does not overlap. `None` if the text should be drawn as usual.
    pub fn new(text: &[u8], bold: &[Range<usize>]) -> Option<Self> {
        if bold.is_empty() {
            return None;
        }
        let mut runs = Vec::new();
        let mut add = |range: Range<usize>, bold| {
            if !range.is_empty() {
                runs.push(Run { text: to_wide(&text[range]), bold });
            }
        };
        let mut at = 0;
        for r in bold {
            add(at..r.start, false);
            add(r.clone(), true);
            at = r.end;
        }
        add(at..text.len(), false);
        // Pieces of right-to-left text cannot be placed one after the other.
        let is_plain = !runs.iter().any(|r| r.text.iter().any(|&c| is_right_to_left(c)));
        is_plain.then_some(Self(runs))
    }

    pub unsafe fn width(&self, dc: HDC, fonts: Fonts) -> i32 {
        unsafe {
            let saved = SaveDC(dc);
            let width = self.0.iter().map(|r| r.width(dc, fonts)).sum();
            RestoreDC(dc, saved);
            width
        }
    }

    /// On one line, centred vertically, ending in dots if it does not fit.
    pub unsafe fn draw(&self, dc: HDC, fonts: Fonts, area: &RECT) {
        unsafe {
            let saved = SaveDC(dc);
            IntersectClipRect(dc, area.left, area.top, area.right, area.bottom);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextAlign(dc, TA_LEFT | TA_TOP | TA_NOUPDATECP);
            let room = area.right - area.left;
            let dots = Run { text: to_wide(b"..."), bold: false };
            let fits = self.width(dc, fonts) <= room;
            let room = if fits { room } else { room - dots.width(dc, fonts) };
            SelectObject(dc, fonts.plain);
            let mut metrics: TEXTMETRICW = std::mem::zeroed();
            GetTextMetricsW(dc, &mut metrics);
            let y = area.top + (area.bottom - area.top - metrics.tmHeight) / 2;
            let mut x = 0;
            for run in &self.0 {
                let count = if fits { run.text.len() } else { run.fitting(dc, fonts, room - x) };
                run.select(dc, fonts);
                TextOutW(dc, area.left + x, y, run.text.as_ptr(), count as i32);
                x += run.width_of(dc, count);
                if count < run.text.len() {
                    break;
                }
            }
            if !fits {
                dots.select(dc, fonts);
                TextOutW(dc, area.left + x, y, dots.text.as_ptr(), dots.text.len() as i32);
            }
            RestoreDC(dc, saved);
        }
    }
}

impl Run {
    unsafe fn select(&self, dc: HDC, fonts: Fonts) {
        unsafe { SelectObject(dc, if self.bold { fonts.bold } else { fonts.plain }) };
    }

    /// Leaves its font selected.
    unsafe fn width(&self, dc: HDC, fonts: Fonts) -> i32 {
        unsafe {
            self.select(dc, fonts);
            self.width_of(dc, self.text.len())
        }
    }

    unsafe fn width_of(&self, dc: HDC, count: usize) -> i32 {
        let mut size = SIZE { cx: 0, cy: 0 };
        unsafe { GetTextExtentPoint32W(dc, self.text.as_ptr(), count as i32, &mut size) };
        size.cx
    }

    /// How much of the text fits, without cutting a character in half.
    unsafe fn fitting(&self, dc: HDC, fonts: Fonts, room: i32) -> usize {
        let mut count = 0;
        let mut size = SIZE { cx: 0, cy: 0 };
        unsafe {
            self.select(dc, fonts);
            let (text, len) = (self.text.as_ptr(), self.text.len() as i32);
            GetTextExtentExPointW(dc, text, len, room.max(0), &mut count, null_mut(), &mut size);
        }
        let count = (count.max(0) as usize).min(self.text.len());
        let cuts = count > 0
            && count < self.text.len()
            && (0xD800..0xDC00).contains(&self.text[count - 1])
            && (0xDC00..0xE000).contains(&self.text[count]);
        count - cuts as usize
    }
}

fn is_right_to_left(c: u16) -> bool {
    matches!(c, 0x0590..0x0900 | 0x200F | 0x202A..0x202F | 0x2066..0x206A | 0xFB1D..0xFE00 | 0xFE70..0xFEFF)
        // First halves of those outside the basic plane.
        || matches!(c, 0xD802 | 0xD803 | 0xD83A | 0xD83B)
}

/// High contrast has its own colors for selected text, so drawing is best left to Windows.
pub fn is_high_contrast() -> bool {
    unsafe {
        let mut info: HIGHCONTRASTW = std::mem::zeroed();
        info.cbSize = size_of::<HIGHCONTRASTW>() as u32;
        SystemParametersInfoW(SPI_GETHIGHCONTRAST, info.cbSize, (&raw mut info).cast(), 0);
        info.dwFlags & HCF_HIGHCONTRASTON != 0
    }
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;

    #[test]
    fn splits_into_runs() {
        let runs = |text: &str, bold: &[Range<usize>]| {
            let line = Line::new(text.as_bytes(), bold)?;
            let show = |r: &Run| (String::from_utf16(&r.text).unwrap(), r.bold);
            Some(line.0.iter().map(show).collect::<Vec<_>>())
        };
        let s = |t: &str, b| (t.to_string(), b);
        assert_eq!(runs("Отчет.txt", &[4..10]), Some(vec![s("От", false), s("чет", true), s(".txt", false)]));
        assert_eq!(runs("abc", &[0..1, 2..3]), Some(vec![s("a", true), s("b", false), s("c", true)]));
        assert_eq!(runs("abc", &[]), None);
        assert_eq!(runs("שלום abc", &[9..12]), None);
        assert!(runs("日本😀", &[3..6]).is_some());
    }

    #[test]
    fn measures_and_cuts() {
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            let font = |weight| {
                let mut f: LOGFONTW = std::mem::zeroed();
                (f.lfHeight, f.lfWeight) = (-40, weight);
                for (to, c) in f.lfFaceName.iter_mut().zip("Segoe UI".encode_utf16()) {
                    *to = c;
                }
                CreateFontIndirectW(&f)
            };
            let fonts = Fonts { plain: font(400), bold: font(700) };
            let width = |bold: Range<usize>| Line::new(b"mmmmmmmm", &[bold]).unwrap().width(dc, fonts);
            assert!(width(0..8) > width(0..1));
            let smile = Run { text: "😀😀".encode_utf16().collect(), bold: false };
            for room in 0..100 {
                assert!(smile.fitting(dc, fonts, room).is_multiple_of(2));
            }
            assert_eq!(smile.fitting(dc, fonts, 1000), 4);
            DeleteDC(dc);
            DeleteObject(fonts.plain);
            DeleteObject(fonts.bold);
        }
    }
}
