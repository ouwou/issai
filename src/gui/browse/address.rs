//! The address bar: each folder on the way is a button, and the arrows between them list what
//! else is there. Clicking beside them lets a path be typed instead.

use std::cell::{Cell, RefCell};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::listing::{self, Settings, chain, last_name, same_path, wide, z};
use super::{Browser, C_PLACE, How, Location, in_time, places, with};

pub const CLASS: &str = "issai-address";
/// Most entries in the menu of an arrow.
const MAX_MENU: usize = 2000;
/// Where the typed address starts, after the icon, at 96 DPI.
pub const TEXT_LEFT: i32 = 26;

#[derive(Clone)]
enum Part {
    Crumb(Location),
    /// Lists what is in the place, or the places at the top for `None`.
    Arrow(Option<Location>),
    /// The places that did not fit.
    Hidden(Vec<Location>),
}

#[derive(Default)]
pub struct Crumbs {
    location: RefCell<Option<Location>>,
    parts: RefCell<Vec<(RECT, Part, Vec<u16>)>>,
    hot: Cell<Option<usize>>,
    pressed: Cell<Option<usize>>,
    tracking: Cell<bool>,
}

pub unsafe fn register(instance: HINSTANCE) {
    unsafe {
        let name = z(&wide(CLASS));
        let mut class: WNDCLASSEXW = std::mem::zeroed();
        class.cbSize = size_of::<WNDCLASSEXW>() as u32;
        class.lpfnWndProc = Some(proc);
        class.hInstance = instance;
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.lpszClassName = name.as_ptr();
        RegisterClassExW(&class);
    }
}

impl Crumbs {
    pub fn set(&self, b: &Browser, location: &Location) {
        *self.location.borrow_mut() = Some(location.clone());
        self.layout(b);
    }

    fn label(b: &Browser, l: &Location) -> Vec<u16> {
        match l {
            Location::Computer => wide("This PC"),
            Location::Folder(p) if listing::parent(p).is_none() => {
                b.drive_label(p).unwrap_or_else(|| last_name(p).to_vec())
            }
            Location::Folder(p) => last_name(p).to_vec(),
        }
    }

    /// Works out where each part goes, leaving out those at the start that do not fit.
    pub fn layout(&self, b: &Browser) {
        unsafe {
            let Some(location) = self.location.borrow().clone() else { return };
            let mut places = vec![Location::Computer];
            if let Location::Folder(p) = &location {
                places.extend(chain(p).into_iter().map(Location::Folder));
            }
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(b.address, &mut r);
            let dc = GetDC(b.address);
            let old = SelectObject(dc, b.font.get());
            let width_of = |t: &[u16]| {
                let mut s = SIZE { cx: 0, cy: 0 };
                GetTextExtentPoint32W(dc, t.as_ptr(), t.len() as i32, &mut s);
                s.cx
            };
            let pad = b.scaled(6);
            let arrow = b.scaled(17);
            let icon = b.scaled(26);
            let labels: Vec<Vec<u16>> = places.iter().map(|l| Self::label(b, l)).collect();
            let widths: Vec<i32> = labels.iter().map(|t| width_of(t) + 2 * pad).collect();
            SelectObject(dc, old);
            ReleaseDC(b.address, dc);
            let room = r.right - icon - arrow - b.scaled(4);
            // From the end, as many as fit.
            let mut first = places.len();
            let mut used = 0;
            while first > 0 && used + widths[first - 1] + arrow <= room.max(0) {
                used += widths[first - 1] + arrow;
                first -= 1;
            }
            first = first.min(places.len() - 1);
            let mut parts = Vec::new();
            let mut x = icon;
            let (top, bottom) = (1, r.bottom - 1);
            if first > 0 {
                let w = b.scaled(20);
                parts.push((
                    RECT { left: x, top, right: x + w, bottom },
                    Part::Hidden(places[..first].to_vec()),
                    wide("«"),
                ));
                x += w;
            } else {
                parts.push((RECT { left: x, top, right: x + arrow, bottom }, Part::Arrow(None), Vec::new()));
                x += arrow;
            }
            for i in first..places.len() {
                let w = widths[i];
                parts.push((
                    RECT { left: x, top, right: x + w, bottom },
                    Part::Crumb(places[i].clone()),
                    labels[i].clone(),
                ));
                x += w;
                parts.push((
                    RECT { left: x, top, right: x + arrow, bottom },
                    Part::Arrow(Some(places[i].clone())),
                    Vec::new(),
                ));
                x += arrow;
            }
            *self.parts.borrow_mut() = parts;
            InvalidateRect(b.address, null(), 1);
        }
    }

    fn part_at(&self, x: i32, y: i32) -> Option<usize> {
        let p = POINT { x, y };
        self.parts.borrow().iter().position(|(r, _, _)| unsafe { PtInRect(r, p) != 0 })
    }

    unsafe fn paint(&self, b: &Browser, dc: HDC) {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(b.address, &mut r);
            let p = super::super::theme::palette();
            let brush = super::super::theme::brush;
            FillRect(dc, &r, brush(p.window));
            FrameRect(dc, &r, brush(if b.editing.get() { p.accent } else { p.border }));
            // The icon of the place.
            let icon = match self.location.borrow().as_ref() {
                Some(Location::Computer) | None => b.computer_icon,
                Some(Location::Folder(p)) if listing::parent(p).is_none() => {
                    b.drives.borrow().iter().find(|d| same_path(&d.root, p)).map_or(places::folder_icon(), |d| d.icon)
                }
                Some(Location::Folder(_)) => places::folder_icon(),
            };
            let size = windows_sys::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CXSMICON, b.dpi.get()) as i32;
            ImageList_Draw(b.small_icons, icon, dc, b.scaled(5), (r.bottom - size) / 2, ILD_TRANSPARENT);
            // The text being typed is drawn by its own box, in front.
            if b.editing.get() {
                return;
            }
            let old_font = SelectObject(dc, b.font.get());
            SetBkMode(dc, TRANSPARENT as i32);
            let arrow_font = CreateFontW(
                -b.scaled(8),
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
                z(&wide(super::super::look::SYMBOLS)).as_ptr(),
            );
            let parts = self.parts.borrow().clone();
            for (i, (area, part, label)) in parts.iter().enumerate() {
                let mut area = *area;
                if self.hot.get() == Some(i) || self.pressed.get() == Some(i) {
                    let fill = if self.pressed.get() == Some(i) { p.pressed } else { p.hot };
                    FillRect(dc, &area, brush(fill));
                }
                SetTextColor(dc, p.text);
                match part {
                    Part::Crumb(_) | Part::Hidden(_) => {
                        DrawTextW(
                            dc,
                            label.as_ptr(),
                            label.len() as i32,
                            &mut area,
                            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                        );
                    }
                    Part::Arrow(_) => {
                        SelectObject(dc, arrow_font);
                        SetTextColor(dc, p.gray);
                        let glyph = [0xE76C_u16];
                        DrawTextW(
                            dc,
                            glyph.as_ptr(),
                            1,
                            &mut area,
                            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                        );
                        SelectObject(dc, b.font.get());
                    }
                }
            }
            SelectObject(dc, old_font);
            DeleteObject(arrow_font);
        }
    }

    unsafe fn click(&self, b: &Browser, x: i32, y: i32) {
        unsafe {
            let Some(i) = self.part_at(x, y).filter(|_| !b.editing.get()) else {
                b.edit_address();
                return;
            };
            let (area, part) = {
                let parts = self.parts.borrow();
                (parts[i].0, parts[i].1.clone())
            };
            match part {
                Part::Crumb(l) => b.go(l, How::Push, None),
                Part::Arrow(of) => {
                    self.pressed.set(Some(i));
                    InvalidateRect(b.address, null(), 0);
                    let next = self.next_after(of.as_ref());
                    let choices = choices(b, of.as_ref());
                    self.menu(b, area, choices, next);
                    self.pressed.set(None);
                    InvalidateRect(b.address, null(), 0);
                }
                Part::Hidden(all) => {
                    let choices = all.into_iter().rev().map(|l| (Self::label(b, &l), l)).collect();
                    self.menu(b, area, choices, None);
                }
            }
        }
    }

    /// What Explorer offers on a right click in its address bar.
    unsafe fn context_menu(&self, b: &Browser, x: i32, y: i32) {
        const COPY: usize = 1;
        const EDIT: usize = 2;
        unsafe {
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, COPY, z(&wide("&Copy Address as Text")).as_ptr());
            AppendMenuW(menu, MF_STRING, EDIT, z(&wide("&Edit Address")).as_ptr());
            let mut p = POINT { x, y };
            ClientToScreen(b.address, &mut p);
            let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON;
            let chosen = TrackPopupMenu(menu, flags, p.x, p.y, 0, b.window, null()) as usize;
            DestroyMenu(menu);
            match chosen {
                COPY => super::super::copy(b.window, b.address_text()),
                EDIT => b.edit_address(),
                _ => {}
            }
        }
    }

    /// The place after `of` on the way to where the window is, to mark it in the menu.
    fn next_after(&self, of: Option<&Location>) -> Option<Location> {
        let location = self.location.borrow().clone()?;
        let mut all = vec![Location::Computer];
        if let Location::Folder(p) = &location {
            all.extend(chain(p).into_iter().map(Location::Folder));
        }
        match of {
            None => Some(Location::Computer),
            Some(of) => all.iter().position(|l| l == of).and_then(|i| all.get(i + 1).cloned()),
        }
    }

    unsafe fn menu(&self, b: &Browser, area: RECT, choices: Vec<(Vec<u16>, Location)>, mark: Option<Location>) {
        unsafe {
            if choices.is_empty() {
                return;
            }
            let menu = CreatePopupMenu();
            for (i, (label, l)) in choices.iter().enumerate().take(MAX_MENU) {
                let mut label = label.clone();
                // An ampersand would underline the letter after it.
                label = label.iter().flat_map(|&c| if c == b'&' as u16 { vec![c, c] } else { vec![c] }).collect();
                AppendMenuW(menu, MF_STRING, C_PLACE as usize + i, z(&label).as_ptr());
                if mark.as_ref() == Some(l) {
                    SetMenuDefaultItem(menu, C_PLACE as u32 + i as u32, 0);
                }
            }
            let mut p = POINT { x: area.left, y: area.bottom };
            ClientToScreen(b.address, &mut p);
            let id = TrackPopupMenu(menu, TPM_RETURNCMD, p.x, p.y, 0, b.window, null()) as usize;
            DestroyMenu(menu);
            if id >= C_PLACE as usize
                && let Some((_, l)) = choices.get(id - C_PLACE as usize)
            {
                b.go(l.clone(), How::Push, None);
            }
        }
    }
}

/// What the arrow after a place lists: the folders in it, or the places at the top.
fn choices(b: &Browser, of: Option<&Location>) -> Vec<(Vec<u16>, Location)> {
    match of {
        None => {
            let mut out = vec![(wide("This PC"), Location::Computer)];
            out.extend(places::known_folders().into_iter().map(|k| (wide(k.name), Location::Folder(k.path))));
            out
        }
        Some(Location::Computer) => {
            let mut out: Vec<(Vec<u16>, Location)> =
                places::known_folders().into_iter().map(|k| (wide(k.name), Location::Folder(k.path))).collect();
            let drives = b.drives.borrow().clone();
            if drives.is_empty() {
                out.extend(places::drive_letters().into_iter().map(|d| (d[..2].to_vec(), Location::Folder(d))));
            } else {
                out.extend(drives.into_iter().map(|d| (d.label, Location::Folder(d.root))));
            }
            out
        }
        Some(Location::Folder(p)) => {
            let settings: Settings = b.settings.get();
            let path = p.clone();
            let mut folders: Vec<listing::Entry> = in_time(p, move || listing::read(&path, settings, &mut |_| {}))
                .and_then(Result::ok)
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.is_dir())
                .collect();
            listing::sort(&mut folders, listing::Column::Name, false);
            folders.into_iter().map(|e| (e.name.to_vec(), Location::Folder(listing::join(p, &e.name)))).collect()
        }
    }
}

unsafe extern "system" fn proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let parent = GetParent(window);
        let (x, y) = (lparam as i16 as i32, (lparam >> 16) as i16 as i32);
        match message {
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(window, &mut ps);
                with(parent, |b| b.crumbs.paint(b, dc));
                EndPaint(window, &ps);
                return 0;
            }
            WM_ERASEBKGND => return 1,
            WM_SIZE => {
                with(parent, |b| b.crumbs.layout(b));
                return 0;
            }
            WM_MOUSEMOVE => {
                with(parent, |b| {
                    let c = &b.crumbs;
                    if !c.tracking.replace(true) {
                        let mut t = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: window,
                            dwHoverTime: 0,
                        };
                        TrackMouseEvent(&mut t);
                    }
                    let hot = c.part_at(x, y).or(Some(usize::MAX));
                    if c.hot.replace(hot) != hot {
                        InvalidateRect(window, null(), 0);
                    }
                });
                return 0;
            }
            WM_MOUSELEAVE => {
                with(parent, |b| {
                    b.crumbs.tracking.set(false);
                    b.crumbs.hot.set(None);
                    InvalidateRect(window, null(), 0);
                });
                return 0;
            }
            WM_LBUTTONDOWN => {
                with(parent, |b| b.crumbs.click(b, x, y));
                return 0;
            }
            WM_RBUTTONUP => {
                with(parent, |b| b.crumbs.context_menu(b, x, y));
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}
