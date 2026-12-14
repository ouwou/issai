//! How the Quick Launcher looks.

use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

use super::{Action, FOOT, GAP, ICON, INPUT, Icon, Launcher, ROW, SHOWN};
use crate::gui::browse::pictures;
use crate::gui::highlight::{Fonts, Line};
use crate::gui::{theme, wide};

const SEARCH: &str = "\u{E721}";
/// For what has no icon of its own.
const PAGE: &str = "\u{E7C3}";

impl Launcher {
    pub(super) unsafe fn make_fonts(&self) {
        let font = |size: i32, weight: u32, face: &str| unsafe {
            CreateFontW(
                -self.scaled(size),
                0,
                0,
                0,
                weight as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                0,
                wide(face).as_ptr(),
            )
        };
        let look = &self.look;
        for (slot, new) in [
            (&look.input, font(21, FW_NORMAL, "Segoe UI")),
            (&look.title, font(15, FW_NORMAL, "Segoe UI")),
            (&look.bold, font(15, FW_BOLD, "Segoe UI")),
            (&look.small, font(12, FW_NORMAL, "Segoe UI")),
            (&look.symbol, font(19, FW_NORMAL, "Segoe MDL2 Assets")),
        ] {
            let old = slot.replace(new as isize);
            if old != 0 {
                unsafe { DeleteObject(old as HFONT) };
            }
        }
    }

    pub(super) unsafe fn paint(&self) {
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let target = BeginPaint(self.window, &mut ps);
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(self.window, &mut client);
            // All at once, so that nothing flickers.
            let dc = CreateCompatibleDC(target);
            let bitmap = CreateCompatibleBitmap(target, client.right.max(1), client.bottom.max(1));
            let old = SelectObject(dc, bitmap);
            self.draw(dc);
            BitBlt(target, 0, 0, client.right, client.bottom, dc, 0, 0, SRCCOPY);
            SelectObject(dc, old);
            DeleteObject(bitmap);
            DeleteDC(dc);
            EndPaint(self.window, &ps);
        }
    }

    pub(super) unsafe fn draw(&self, dc: HDC) {
        unsafe {
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(self.window, &mut client);
            let (p, look) = (theme::palette(), &self.look);
            let s = |n| self.scaled(n);
            let rect = |left, top, right, bottom| RECT { left, top, right, bottom };
            let (small, symbol) = (look.small.get() as HFONT, look.symbol.get() as HFONT);
            let text = |text: &str, font: HFONT, color, mut area: RECT, how| {
                SelectObject(dc, font);
                SetTextColor(dc, color);
                let units = wide(text);
                DrawTextW(dc, units.as_ptr(), -1, &mut area, how | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
            };
            let saved = SaveDC(dc);
            FillRect(dc, &client, theme::brush(p.window));
            SetBkMode(dc, TRANSPARENT as i32);
            text(SEARCH, symbol, p.gray, rect(s(20), 0, s(48), s(INPUT)), DT_LEFT);

            let items = self.items.borrow();
            if !items.is_empty() {
                FillRect(dc, &rect(0, s(INPUT) - 1, client.right, s(INPUT)), theme::brush(p.line));
            }
            let memory = CreateCompatibleDC(dc);
            let fonts = Fonts { plain: look.title.get() as HFONT, bold: look.bold.get() as HFONT };
            let (top, chosen) = (self.top.get(), self.chosen.get());
            for (i, item) in items.iter().enumerate().skip(top).take(SHOWN) {
                let y = s(INPUT + GAP) + (i - top) as i32 * s(ROW);
                let row = rect(s(GAP), y, client.right - s(GAP), y + s(ROW));
                if i == chosen {
                    SelectObject(dc, theme::brush(p.selected));
                    SelectObject(dc, GetStockObject(NULL_PEN));
                    RoundRect(dc, row.left, row.top, row.right + 1, row.bottom + 1, s(8), s(8));
                }
                let above = (s(ROW) - s(ICON)) / 2;
                let icon = rect(row.left + s(12), y + above, row.left + s(12) + s(ICON), y + above + s(ICON));
                match &item.icon {
                    Icon::Of(path) => match self.icons.borrow().get(path) {
                        Some(Some(picture)) => pictures::draw(dc, memory, picture, icon, false),
                        Some(None) => text(PAGE, symbol, p.gray, icon, DT_CENTER),
                        None => self.ask_icon(path),
                    },
                    Icon::Symbol(c) => text(&c.to_string(), symbol, p.icon, icon, DT_CENTER),
                }
                let (left, right) = (icon.right + s(14), row.right - s(14));
                text(item.kind, small, p.gray, rect(right - s(70), y, right, row.bottom), DT_RIGHT);
                let title = rect(left, y + s(5), right - s(80), y + s(27));
                SetTextColor(dc, p.text);
                match Line::new(item.title.as_bytes(), &item.marks) {
                    Some(line) => line.draw(dc, fonts, &title),
                    None => text(&item.title, fonts.plain, p.text, title, DT_LEFT | DT_END_ELLIPSIS),
                }
                let about = rect(left, y + s(26), right - s(80), y + s(44));
                text(&item.about, small, p.gray, about, DT_LEFT | DT_PATH_ELLIPSIS);
            }
            DeleteDC(memory);

            if let Some(item) = items.get(chosen) {
                let foot = rect(0, client.bottom - s(FOOT), client.right, client.bottom);
                FillRect(dc, &foot, theme::brush(p.face));
                let sure = item.id.is_some() && self.sure.get() == item.id;
                let inner = rect(s(20), foot.top, foot.right - s(20), foot.bottom);
                text(keys(&item.action, sure), small, p.gray, inner, DT_LEFT);
                if self.dev {
                    let ms = format!("{:.1} ms", self.worked.get().as_secs_f64() * 1e3);
                    let keys = self.keys.get();
                    let note = if self.text().is_empty() && !keys.is_empty() { keys } else { &ms };
                    text(note, small, p.gray, inner, DT_RIGHT);
                }
            }
            FrameRect(dc, &client, theme::brush(p.border));
            RestoreDC(dc, saved);
        }
    }
}

fn keys(action: &Action, sure: bool) -> &'static str {
    match action {
        Action::App(..) => "Enter  open        Ctrl+Enter  show in folder        Ctrl+Shift+Enter  as administrator",
        Action::File(_) => "Enter  open        Ctrl+Enter  show in folder",
        Action::Found(_, false) => "Enter  go to it        Ctrl+Enter  open",
        Action::Found(_, true) => "Enter  go to it        Ctrl+Enter  open in a new window",
        Action::Copy(_) => "Enter  copy",
        Action::Window(_) => "Enter  switch to it",
        Action::Command(c) if c.asks() && sure => "Enter  yes, do it        Esc  no",
        Action::Command(_) => "Enter  do it",
        _ => "Enter  open",
    }
}
