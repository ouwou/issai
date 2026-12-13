//! The What Changed window: what filled the drives lately and what was freed, by hour or day, and
//! the folders and files that account for it.

use std::cell::{Cell, OnceCell, RefCell};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{Sender, channel};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::{TITLE, copy, popup, show_in_folder, theme, usage, wide};
use crate::history::{Change, Item, Report, clock, now, offset, signed};
use crate::pipe::Client;
use crate::space::human;

const CLASS: &str = "issai-changes";
const CHART_CLASS: &str = "issai-changes-chart";
const WM_CHANGES: u32 = WM_APP + 21;
const TIMER: usize = 1;
const REFRESH_MS: u32 = 3000;
const ITEMS: u32 = 40;

const ID_SPAN: u16 = 500;
const ID_DRIVES: u16 = 501;
const ID_UP: u16 = 502;
const ID_LIST: u16 = 503;
const ID_CHART: u16 = 504;

const CMD_ONLY: u16 = 600;
const CMD_USAGE: u16 = 601;
const CMD_SHOW: u16 = 602;
const CMD_COPY: u16 = 603;
const CMD_UP: u16 = 604;

const HOUR: u32 = 3600;
const DAY: u32 = 24 * HOUR;
/// Title, and how far back.
const SPANS: [(&str, u32); 5] = [
    ("Last 24 hours", DAY),
    ("Last 3 days", 3 * DAY),
    ("Last 7 days", 7 * DAY),
    ("Last 30 days", 30 * DAY),
    ("Everything recorded", u32::MAX),
];
/// Fewer would be too wide to look like a course of time.
const FEWEST_BARS: u32 = 12;

const WHERE: i32 = 0;
const CHANGE: i32 = 1;
const COLUMNS: [(&str, i32, i32); 6] = [
    ("Where", LVCFMT_LEFT, 470),
    ("Change", LVCFMT_LEFT, 160),
    ("More", LVCFMT_RIGHT, 80),
    ("Freed", LVCFMT_RIGHT, 80),
    ("New Files", LVCFMT_RIGHT, 80),
    ("Files Gone", LVCFMT_RIGHT, 80),
];

const GROWN: COLORREF = theme::rgb(70, 130, 220);
const FREED: COLORREF = theme::rgb(95, 165, 95);

struct Ask {
    path: String,
    from: u32,
    /// Only this time in the list.
    picked: Option<(u32, u32)>,
}

struct Answer {
    path: String,
    picked: Option<(u32, u32)>,
    whole: Report,
    part: Option<Report>,
}

/// A column of the chart.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Bar {
    start: u32,
    end: u32,
    change: Change,
}

struct Window {
    window: HWND,
    span_box: HWND,
    drives_box: HWND,
    up: HWND,
    chart: HWND,
    list: HWND,
    status: HWND,
    font: Cell<HFONT>,
    big: Cell<HFONT>,
    dpi: Cell<u32>,
    dev: bool,
    ask: Sender<Ask>,
    /// Empty for every drive.
    path: RefCell<String>,
    drives: RefCell<Vec<String>>,
    span: Cell<usize>,
    picked: Cell<Option<(u32, u32)>>,
    total: Cell<Change>,
    began: Cell<u32>,
    bars: RefCell<Vec<Bar>>,
    items: RefCell<Vec<Item>>,
    sort: Cell<(i32, bool)>,
    hover: Cell<Option<usize>>,
    problem: RefCell<String>,
}

thread_local! {
    static WINDOW: OnceCell<Window> = const { OnceCell::new() };
}

fn with<T>(f: impl FnOnce(&Window) -> T) -> Option<T> {
    WINDOW.with(|w| w.get().map(f))
}

pub fn open(pipe: &str, path: Option<&str>, dev: bool, offscreen: bool) {
    unsafe {
        if WINDOW.with(|w| w.get().is_none()) && !create(pipe, dev, offscreen) {
            return;
        }
        with(|w| {
            if let Some(path) = path {
                w.go_to(path.to_string());
            }
            w.refresh();
            SetTimer(w.window, TIMER, REFRESH_MS, None);
            if offscreen {
                ShowWindow(w.window, SW_SHOWNOACTIVATE);
                return;
            }
            ShowWindow(w.window, if IsIconic(w.window) != 0 { SW_RESTORE } else { SW_SHOW });
            SetForegroundWindow(w.window);
            SetFocus(w.list);
        });
    }
}

pub fn is_visible() -> bool {
    with(|w| unsafe { IsWindowVisible(w.window) != 0 }).unwrap_or(false)
}

/// Answers on a thread of its own, so that the window never waits.
fn start(pipe: String, window: HWND) -> Sender<Ask> {
    let (to, inbox) = channel::<Ask>();
    let window = window as isize;
    std::thread::spawn(move || {
        let mut client: Option<Client> = None;
        while let Ok(first) = inbox.recv() {
            // Only the latest matters.
            let ask = inbox.try_iter().last().unwrap_or(first);
            let mut run = || {
                let c = match &mut client {
                    Some(c) => c,
                    None => client.insert(Client::connect(&pipe)?),
                };
                let whole = c.history(&ask.path, ask.from, u32::MAX, ITEMS)?;
                let part = ask.picked.map(|(from, to)| c.history(&ask.path, from, to, ITEMS)).transpose()?;
                Ok(Answer { path: ask.path.clone(), picked: ask.picked, whole, part })
            };
            let answer = run().map_err(|e: std::io::Error| match e.to_string() {
                e if e.contains("malformed") => {
                    "The issai service is older than this and does not record it yet.".into()
                }
                e => e,
            });
            if answer.is_err() {
                client = None;
            }
            let boxed = Box::into_raw(Box::new(answer));
            if unsafe { PostMessageW(window as HWND, WM_CHANGES, 0, boxed as LPARAM) } == 0 {
                drop(unsafe { Box::from_raw(boxed) });
            }
        }
    });
    to
}

unsafe fn create(pipe: &str, dev: bool, offscreen: bool) -> bool {
    unsafe {
        let instance = GetModuleHandleW(null());
        let (class_name, chart_name) = (wide(CLASS), wide(CHART_CLASS));
        let mut class: WNDCLASSEXW = std::mem::zeroed();
        class.cbSize = size_of::<WNDCLASSEXW>() as u32;
        class.lpfnWndProc = Some(window_proc);
        class.hInstance = instance;
        class.hIcon = super::tray::icon(SM_CXICON);
        class.hIconSm = super::tray::icon(SM_CXSMICON);
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.hbrBackground = (COLOR_BTNFACE + 1) as HBRUSH;
        class.lpszClassName = class_name.as_ptr();
        RegisterClassExW(&class);
        class.lpfnWndProc = Some(chart_proc);
        class.hbrBackground = null_mut();
        class.lpszClassName = chart_name.as_ptr();
        class.hIcon = null_mut();
        class.hIconSm = null_mut();
        RegisterClassExW(&class);

        let dpi = GetDpiForSystem() as i32;
        let (ex, x) = if offscreen { (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, -20_000) } else { (0, CW_USEDEFAULT) };
        let window = CreateWindowExW(
            ex,
            class_name.as_ptr(),
            wide(&format!("What Changed - {TITLE}")).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            x,
            if offscreen { 0 } else { CW_USEDEFAULT },
            1010 * dpi / 96,
            680 * dpi / 96,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            return false;
        }
        let child = |class: &str, text: &str, style: u32, id: u16| {
            let (class, text) = (wide(class), wide(text));
            let style = WS_CHILD | WS_VISIBLE | style;
            let id = id as usize as HMENU;
            CreateWindowExW(0, class.as_ptr(), text.as_ptr(), style, 0, 0, 0, 0, window, id, instance, null())
        };
        let drop_down = WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32;
        let span_box = child("COMBOBOX", "", drop_down, ID_SPAN);
        for (title, _) in SPANS {
            SendMessageW(span_box, CB_ADDSTRING, 0, wide(title).as_ptr() as LPARAM);
        }
        SendMessageW(span_box, CB_SETCURSEL, 0, 0);
        let drives_box = child("COMBOBOX", "", drop_down, ID_DRIVES);
        let up = child("BUTTON", "Up", WS_TABSTOP | WS_DISABLED | BS_PUSHBUTTON as u32, ID_UP);
        let chart = child(CHART_CLASS, "", 0, ID_CHART);
        let style = WS_TABSTOP | LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS;
        let list = child("SysListView32", "", style, ID_LIST);
        SetWindowSubclass(list, Some(list_proc), 1, 0);
        let status = child("msctls_statusbar32", "", SBARS_SIZEGRIP, 0);
        let extended = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP;
        SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, extended as LPARAM);
        SetWindowTheme(list, wide("Explorer").as_ptr(), null());
        for (i, (title, format, _)) in COLUMNS.iter().enumerate() {
            let mut title = wide(title);
            let mut column: LVCOLUMNW = std::mem::zeroed();
            column.mask = LVCF_TEXT | LVCF_FMT;
            column.fmt = *format;
            column.pszText = title.as_mut_ptr();
            SendMessageW(list, LVM_INSERTCOLUMNW, i, &column as *const _ as LPARAM);
        }
        let made = Window {
            window,
            span_box,
            drives_box,
            up,
            chart,
            list,
            status,
            font: Cell::new(null_mut()),
            big: Cell::new(null_mut()),
            dpi: Cell::new(GetDpiForWindow(window)),
            dev,
            ask: start(pipe.to_string(), window),
            path: RefCell::default(),
            drives: RefCell::default(),
            span: Cell::new(0),
            picked: Cell::new(None),
            total: Cell::default(),
            began: Cell::new(0),
            bars: RefCell::default(),
            items: RefCell::default(),
            sort: Cell::new((CHANGE, true)),
            hover: Cell::new(None),
            problem: RefCell::default(),
        };
        WINDOW.with(|w| w.set(made).ok().expect("set once"));
        theme::apply(window);
        with(|w| {
            w.fill_drives(Vec::new());
            w.apply_dpi();
        });
        true
    }
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// `Dec 12`
fn day(time: u32, offset: i64) -> String {
    let text = clock(time, offset);
    let month = text[5..7].parse::<usize>().unwrap_or(1);
    format!("{} {}", MONTHS[(month - 1) % 12], text[8..10].trim_start_matches('0'))
}

/// `17:00`
fn hour(time: u32, offset: i64) -> String {
    clock(time, offset)[11..].to_string()
}

/// The columns of the chart: hours for a few days, days for longer, weeks for very long.
fn bars(report: &Report, from: u32, now: u32, offset: i64) -> Vec<Bar> {
    let begin = from.max(report.began).min(now);
    let size = match now - begin {
        0..=259_200 => HOUR,
        259_201..=7_776_000 => DAY,
        _ => 7 * DAY,
    };
    // In time here, as days begin at midnight here.
    let local = |t: u32| (t as i64 + offset).div_euclid(size as i64);
    let last = local(now);
    let first = local(begin).min(last + 1 - FEWEST_BARS as i64);
    let time = |n: i64| (n * size as i64 - offset).clamp(0, u32::MAX as i64) as u32;
    let mut out: Vec<Bar> =
        (first..=last).map(|n| Bar { start: time(n), end: time(n + 1), change: Change::default() }).collect();
    for s in &report.slots {
        let at = (local(s.start) - first).clamp(0, out.len() as i64 - 1);
        out[at as usize].change.add(&s.change);
    }
    out
}

/// A round number of bytes that is at least this.
fn round_up(bytes: u64) -> u64 {
    let mut unit = 1 << 20;
    loop {
        for n in [1, 2, 5, 10, 20, 50, 100, 200, 500] {
            if bytes <= n * unit {
                return n * unit;
            }
        }
        unit <<= 10;
    }
}

fn parent_of(path: &str) -> String {
    let path = path.trim_end_matches('\\');
    match path.rfind('\\') {
        Some(at) if path[..at].ends_with(':') => path[..at + 1].to_string(),
        Some(at) => path[..at].to_string(),
        None => String::new(),
    }
}

impl Window {
    fn scaled(&self, n: i32) -> i32 {
        n * self.dpi.get() as i32 / 96
    }

    unsafe fn apply_dpi(&self) {
        unsafe {
            let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
            metrics.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
            let (size, to) = (metrics.cbSize, (&raw mut metrics).cast());
            SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, size, to, 0, self.dpi.get());
            let font = CreateFontIndirectW(&metrics.lfMessageFont);
            metrics.lfMessageFont.lfHeight = metrics.lfMessageFont.lfHeight * 8 / 5;
            let big = CreateFontIndirectW(&metrics.lfMessageFont);
            for old in [self.font.replace(font), self.big.replace(big)] {
                if !old.is_null() {
                    DeleteObject(old);
                }
            }
            for control in [self.span_box, self.drives_box, self.up, self.list, self.status] {
                SendMessageW(control, WM_SETFONT, font as usize, 1);
            }
            for (i, &(_, _, width)) in COLUMNS.iter().enumerate() {
                SendMessageW(self.list, LVM_SETCOLUMNWIDTH, i, self.scaled(width) as LPARAM);
            }
            self.show_sort();
            self.layout();
        }
    }

    unsafe fn layout(&self) {
        unsafe {
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(self.window, &mut client);
            SendMessageW(self.status, WM_SIZE, 0, 0);
            let mut r: RECT = std::mem::zeroed();
            GetWindowRect(self.status, &mut r);
            let bottom = client.bottom - (r.bottom - r.top);
            GetWindowRect(self.span_box, &mut r);
            let bar = (r.bottom - r.top).max(self.scaled(24));
            let gap = self.scaled(4);
            let (span, drives, up) = (self.scaled(170), self.scaled(330).min(client.right / 2), self.scaled(48));
            MoveWindow(self.span_box, gap, gap, span, self.scaled(300), 1);
            MoveWindow(self.drives_box, 2 * gap + span, gap, drives, self.scaled(400), 1);
            MoveWindow(self.up, 3 * gap + span + drives, gap, up, bar, 1);
            let top = bar + 2 * gap;
            let chart = self.scaled(230).min((bottom - top) / 2).max(0);
            MoveWindow(self.chart, 0, top, client.right, chart, 1);
            MoveWindow(self.list, 0, top + chart, client.right, (bottom - top - chart).max(0), 1);
        }
    }

    fn from(&self) -> u32 {
        now().saturating_sub(SPANS[self.span.get()].1)
    }

    fn refresh(&self) {
        let _ = self.ask.send(Ask { path: self.path.borrow().clone(), from: self.from(), picked: self.picked.get() });
    }

    fn go_to(&self, path: String) {
        *self.path.borrow_mut() = path;
        unsafe {
            self.fill_drives(self.drives.borrow().clone());
            EnableWindow(self.up, !self.path.borrow().is_empty() as i32);
        }
        self.refresh();
    }

    fn go_up(&self) {
        let path = self.path.borrow().clone();
        if !path.is_empty() {
            self.go_to(parent_of(&path));
        }
    }

    /// All drives, each of them, and the folder being looked at.
    unsafe fn fill_drives(&self, drives: Vec<String>) {
        unsafe {
            let path = self.path.borrow().clone();
            SendMessageW(self.drives_box, CB_RESETCONTENT, 0, 0);
            let mut all = vec!["All drives".to_string()];
            all.extend(drives.iter().map(|d| format!(r"{d}\")));
            let at = match all.iter().position(|d| *d == path) {
                _ if path.is_empty() => 0,
                Some(at) => at,
                None => {
                    all.push(path);
                    all.len() - 1
                }
            };
            for d in &all {
                SendMessageW(self.drives_box, CB_ADDSTRING, 0, wide(d).as_ptr() as LPARAM);
            }
            SendMessageW(self.drives_box, CB_SETCURSEL, at, 0);
            *self.drives.borrow_mut() = drives;
        }
    }

    unsafe fn answered(&self, answer: Result<Answer, String>) {
        unsafe {
            let answer = match answer {
                Ok(a) => a,
                Err(why) => {
                    *self.problem.borrow_mut() = why;
                    return self.show_status();
                }
            };
            self.problem.borrow_mut().clear();
            if answer.path != *self.path.borrow() || answer.picked != self.picked.get() {
                return;
            }
            if answer.whole.drives != *self.drives.borrow() {
                self.fill_drives(answer.whole.drives.clone());
            }
            self.began.set(answer.whole.began);
            let new = bars(&answer.whole, self.from(), now(), offset());
            let shown = answer.part.unwrap_or(answer.whole);
            if new != *self.bars.borrow() || shown.total != self.total.get() {
                *self.bars.borrow_mut() = new;
                self.total.set(shown.total);
                InvalidateRect(self.chart, null(), 0);
            }
            self.list_items(shown.items);
            self.show_status();
        }
    }

    unsafe fn list_items(&self, mut new: Vec<Item>) {
        unsafe {
            let (column, descending) = self.sort.get();
            new.sort_by(|a, b| {
                let (x, y) = (&a.change, &b.change);
                let order = match column {
                    WHERE => a.path.to_lowercase().cmp(&b.path.to_lowercase()),
                    CHANGE => x.net().cmp(&y.net()),
                    2 => x.grown.cmp(&y.grown),
                    3 => x.freed.cmp(&y.freed),
                    4 => x.new.cmp(&y.new),
                    _ => x.gone.cmp(&y.gone),
                };
                if descending { order.reverse() } else { order }
            });
            if new == *self.items.borrow() {
                return;
            }
            // What was selected stays so, wherever it is now.
            let selected: Vec<(String, bool)> = self.selected().into_iter().map(|i| (i.path, i.rest)).collect();
            let count = new.len();
            *self.items.borrow_mut() = new;
            SendMessageW(self.list, LVM_SETITEMCOUNT, count, LVSICF_NOSCROLL as LPARAM);
            self.set_state(usize::MAX, false);
            let items = self.items.borrow().clone();
            for (i, item) in items.iter().enumerate() {
                if selected.iter().any(|(path, rest)| *path == item.path && *rest == item.rest) {
                    self.set_state(i, true);
                }
            }
            InvalidateRect(self.list, null(), 0);
        }
    }

    unsafe fn set_state(&self, index: usize, selected: bool) {
        unsafe {
            let mut item: LVITEMW = std::mem::zeroed();
            item.stateMask = LVIS_SELECTED;
            item.state = if selected { LVIS_SELECTED } else { 0 };
            SendMessageW(self.list, LVM_SETITEMSTATE, index, &item as *const _ as LPARAM);
        }
    }

    fn selected(&self) -> Vec<Item> {
        let items = self.items.borrow();
        let mut out = Vec::new();
        let mut at = usize::MAX;
        loop {
            at = unsafe { SendMessageW(self.list, LVM_GETNEXTITEM, at, LVNI_SELECTED as LPARAM) } as usize;
            match items.get(at) {
                Some(item) => out.push(item.clone()),
                None => return out,
            }
        }
    }

    unsafe fn show_sort(&self) {
        unsafe {
            let header = SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND;
            let (sorted, descending) = self.sort.get();
            for (i, column) in COLUMNS.iter().enumerate() {
                let mut item: HDITEMW = std::mem::zeroed();
                item.mask = HDI_FORMAT;
                let arrow = if descending { HDF_SORTDOWN } else { HDF_SORTUP };
                let align = if column.1 == LVCFMT_RIGHT { HDF_RIGHT } else { HDF_LEFT };
                item.fmt = HDF_STRING | align | if i as i32 == sorted { arrow } else { 0 };
                SendMessageW(header, HDM_SETITEMW, i, &item as *const _ as LPARAM);
            }
        }
    }

    unsafe fn show_status(&self) {
        let problem = self.problem.borrow().clone();
        let text = if !problem.is_empty() {
            problem
        } else if self.began.get() == 0 {
            String::new()
        } else {
            let began = self.began.get();
            let since = format!("Recorded since {}, {}", day(began, offset()), hour(began, offset()));
            if self.picked.get().is_some() { since + ". Click the bar again to see everything." } else { since }
        };
        unsafe { SendMessageW(self.status, SB_SETTEXTW, 0, wide(&text).as_ptr() as LPARAM) };
    }

    fn cell(&self, index: usize, column: i32) -> String {
        let items = self.items.borrow();
        let Some(i) = items.get(index) else { return String::new() };
        let some = |n: u64, text: String| if n == 0 { String::new() } else { text };
        match column {
            WHERE if !i.exists => format!("{}  (gone by now)", i.path),
            WHERE if i.rest => format!("{}  (the rest of it)", i.path),
            WHERE => i.path.clone(),
            CHANGE => signed(i.change.net()),
            2 => some(i.change.grown, human(i.change.grown)),
            3 => some(i.change.freed, human(i.change.freed)),
            4 => some(i.change.new as u64, i.change.new.to_string()),
            _ => some(i.change.gone as u64, i.change.gone.to_string()),
        }
    }

    /// A bar as long as the change is big, with the change on it.
    unsafe fn draw_change(&self, dc: HDC, index: usize) -> bool {
        unsafe {
            let items = self.items.borrow();
            let Some(item) = items.get(index) else { return false };
            let most = items.iter().map(|i| i.change.net().unsigned_abs()).max().unwrap_or(1).max(1);
            let mut r = RECT { left: LVIR_BOUNDS as i32, top: CHANGE, right: 0, bottom: 0 };
            SendMessageW(self.list, LVM_GETSUBITEMRECT, index, &mut r as *mut _ as LPARAM);
            let edge = self.scaled(3);
            let net = item.change.net();
            let width = (r.right - r.left - 2 * edge) as f64 * net.unsigned_abs() as f64 / most as f64;
            let fill = RECT {
                left: r.left + edge,
                top: r.top + edge,
                right: r.left + edge + (width.round() as i32).max(1),
                bottom: r.bottom - edge,
            };
            FillRect(dc, &fill, theme::brush(if net < 0 { FREED } else { GROWN }));
            let old = SelectObject(dc, self.font.get());
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, theme::palette().text);
            r.left += 2 * edge;
            let text = wide(&self.cell(index, CHANGE));
            DrawTextW(dc, text.as_ptr(), -1, &mut r, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            SelectObject(dc, old);
            true
        }
    }

    // ---- the chart

    /// Where the columns are: left, right, top, bottom, within a size.
    fn plot(&self, width: i32, height: i32) -> RECT {
        RECT {
            left: self.scaled(64),
            top: self.scaled(48),
            right: width - self.scaled(12),
            bottom: height - self.scaled(24),
        }
    }

    unsafe fn bar_at(&self, x: i32, y: i32) -> Option<usize> {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(self.chart, &mut r);
            let p = self.plot(r.right, r.bottom);
            let count = self.bars.borrow().len() as i32;
            let inside = x >= p.left && x < p.right && y >= p.top && y < r.bottom && count > 0;
            inside.then(|| ((x - p.left) as i64 * count as i64 / (p.right - p.left).max(1) as i64) as usize)
        }
    }

    unsafe fn paint_chart(&self, window: HWND) {
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let screen = BeginPaint(window, &mut ps);
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(window, &mut r);
            let dc = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, r.right.max(1), r.bottom.max(1));
            let old = SelectObject(dc, bitmap);
            self.draw_chart(dc, r.right, r.bottom);
            BitBlt(screen, 0, 0, r.right, r.bottom, dc, 0, 0, SRCCOPY);
            SelectObject(dc, old);
            DeleteObject(bitmap);
            DeleteDC(dc);
            EndPaint(window, &ps);
        }
    }

    unsafe fn draw_chart(&self, dc: HDC, width: i32, height: i32) {
        unsafe {
            let colors = theme::palette();
            FillRect(dc, &RECT { left: 0, top: 0, right: width, bottom: height }, theme::brush(colors.window));
            SetBkMode(dc, TRANSPARENT as i32);
            let bars = self.bars.borrow();
            let p = self.plot(width, height);
            let pad = self.scaled(12);
            let old = SelectObject(dc, self.big.get());
            let write = |text: &str, color: COLORREF, mut r: RECT, how: u32| {
                SetTextColor(dc, color);
                let text = wide(text);
                DrawTextW(dc, text.as_ptr(), -1, &mut r, how | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            };

            // What is pointed at, or else what the list is about.
            let offset = offset();
            let shown = self.hover.get().and_then(|i| bars.get(i).copied());
            let picked = self.picked.get().and_then(|(from, _)| bars.iter().find(|b| b.start == from).copied());
            let (change, when) = match shown.or(picked) {
                Some(b) if b.end - b.start <= HOUR => (
                    b.change,
                    format!("{}, {} to {}", day(b.start, offset), hour(b.start, offset), hour(b.end, offset)),
                ),
                Some(b) if b.end - b.start <= DAY => (b.change, day(b.start, offset)),
                Some(b) => (b.change, format!("{} to {}", day(b.start, offset), day(b.end - 1, offset))),
                None => (self.total.get(), SPANS[self.span.get()].0.to_string()),
            };
            let head = RECT { left: pad, top: self.scaled(6), right: width - pad, bottom: self.scaled(38) };
            let net = signed(change.net());
            write(&net, colors.text, head, DT_LEFT);
            let mut size: SIZE = std::mem::zeroed();
            let units: Vec<u16> = net.encode_utf16().collect();
            GetTextExtentPoint32W(dc, units.as_ptr(), units.len() as i32, &mut size);
            SelectObject(dc, self.font.get());
            let detail = format!("{when}:  {} more, {} freed", human(change.grown), human(change.freed));
            write(&detail, colors.gray, RECT { left: head.left + size.cx + pad, ..head }, DT_LEFT);

            if bars.is_empty() || p.right <= p.left || p.bottom <= p.top {
                SelectObject(dc, old);
                return;
            }
            // One scale for both directions, so that lengths can be compared.
            let up = bars.iter().map(|b| b.change.grown).max().unwrap_or(0);
            let down = bars.iter().map(|b| b.change.freed).max().unwrap_or(0);
            let (up, down) = (round_up(up), if down == 0 { 0 } else { round_up(down).min(round_up(up).max(down)) });
            let whole = (up + down).max(1) as f64;
            let high = (p.bottom - p.top) as f64;
            let y = |bytes: f64| p.top + ((up as f64 - bytes) / whole * high).round() as i32;
            let line = |at: i32, color: COLORREF| {
                FillRect(dc, &RECT { left: p.left, top: at, right: p.right, bottom: at + 1 }, theme::brush(color));
            };
            let label = |at: i32, text: &str| {
                let half = self.scaled(9);
                let r = RECT { left: 0, top: at - half, right: p.left - self.scaled(6), bottom: at + half };
                write(text, colors.gray, r, DT_RIGHT);
            };
            line(y(up as f64), colors.line);
            label(y(up as f64), &human(up));
            let apart = self.scaled(18);
            if down > 0 && y(-(down as f64)) - y(0.0) >= apart {
                line(y(-(down as f64)), colors.line);
                label(y(-(down as f64)), &human(down));
            }
            label(y(0.0), "0");

            let x = |i: usize| p.left + (i as i64 * (p.right - p.left) as i64 / bars.len() as i64) as i32;
            let hourly = bars[0].end - bars[0].start <= HOUR;
            let mut free_from = p.left;
            for (i, b) in bars.iter().enumerate() {
                let (left, right) = (x(i), x(i + 1));
                let is_picked = picked.is_some_and(|p| p.start == b.start);
                if self.hover.get() == Some(i) || is_picked {
                    let r = RECT { left, top: p.top, right, bottom: p.bottom };
                    FillRect(dc, &r, theme::brush(colors.hot));
                }
                let gap = ((right - left) / 8).clamp(0, self.scaled(6)).max((right - left > 3) as i32);
                let column = |from: i32, to: i32, color: COLORREF| {
                    if to > from {
                        let r = RECT { left: left + gap, top: from, right: right - gap, bottom: to };
                        FillRect(dc, &r, theme::brush(color));
                    }
                };
                // Whatever happened can be seen, however little.
                if b.change.grown > 0 {
                    column(y(b.change.grown as f64).min(y(0.0) - 1), y(0.0), GROWN);
                }
                if b.change.freed > 0 {
                    column(y(0.0) + 1, y(-(b.change.freed as f64)).max(y(0.0) + 2), FREED);
                }
                // As many labels as fit, at round hours.
                let text = if hourly {
                    let time = hour(b.start, offset);
                    match time.as_str() {
                        "00:00" => day(b.start, offset),
                        _ if time[..2].parse::<u32>().unwrap_or(0) % 3 == 0 => time,
                        _ => continue,
                    }
                } else {
                    day(b.start, offset)
                };
                let room = self.scaled(52);
                let middle = (left + right) / 2;
                if middle - room / 2 >= free_from && middle + room / 2 <= width {
                    let r = RECT {
                        left: middle - room / 2,
                        top: p.bottom + self.scaled(3),
                        right: middle + room / 2,
                        bottom: height,
                    };
                    write(&text, colors.gray, r, DT_CENTER);
                    free_from = middle + room / 2;
                }
            }
            line(y(0.0), colors.gray);
            SelectObject(dc, old);
        }
    }

    unsafe fn hover(&self, at: Option<usize>) {
        if self.hover.replace(at) != at {
            unsafe { InvalidateRect(self.chart, null(), 0) };
        }
    }

    unsafe fn pick(&self, at: Option<usize>) {
        let bar = at.and_then(|i| self.bars.borrow().get(i).copied());
        let new = bar.map(|b| (b.start, b.end)).filter(|b| self.picked.get() != Some(*b));
        self.picked.set(new);
        unsafe { InvalidateRect(self.chart, null(), 0) };
        self.refresh();
    }

    // ---- input

    unsafe fn command(&self, id: u16) {
        let all = self.selected();
        let Some(first) = all.first() else {
            if id == CMD_UP {
                self.go_up();
            }
            return;
        };
        let is_folder = !first.is_file;
        unsafe {
            match id {
                CMD_ONLY if is_folder => self.go_to(first.path.clone()),
                CMD_USAGE => {
                    let pipe = super::with_app(|a| a.pipe.clone()).unwrap_or_default();
                    let folder = parent_of(&first.path);
                    match is_folder {
                        true => usage::open(&pipe, Some(&first.path), None, self.dev, false),
                        false => usage::open(&pipe, Some(&folder), Some(&first.path), self.dev, false),
                    }
                }
                CMD_SHOW => show_in_folder(&wide(&first.path)),
                CMD_COPY => {
                    let paths: Vec<&str> = all.iter().map(|i| i.path.as_str()).collect();
                    copy(self.window, paths.join("\r\n").encode_utf16().collect());
                }
                CMD_UP => self.go_up(),
                _ => {}
            }
        }
    }

    unsafe fn context_menu(&self, x: i32, y: i32) {
        unsafe {
            let all = self.selected();
            let mut own = Vec::new();
            if let [one] = &all[..]
                && one.exists
            {
                if !one.is_file {
                    own.push((CMD_ONLY, "Show &Only This Folder\tEnter"));
                }
                own.push((CMD_USAGE, "Show in &Disk Usage"));
                own.push((CMD_SHOW, "Show in &Explorer"));
            }
            if !all.is_empty() {
                own.push((CMD_COPY, "&Copy Full Path\tCtrl+C"));
            }
            if !self.path.borrow().is_empty() {
                own.push((CMD_UP, "Go &Up\tBackspace"));
            }
            if own.is_empty() {
                return;
            }
            let menu = popup(&own);
            let id = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, self.window, null());
            DestroyMenu(menu);
            self.command(id as u16);
        }
    }

    unsafe fn notify(&self, header: *const NMHDR) -> Option<LRESULT> {
        unsafe {
            if (*header).hwndFrom != self.list {
                return None;
            }
            match (*header).code {
                LVN_GETDISPINFOW => {
                    let item = &mut (*(header as *mut NMLVDISPINFOW)).item;
                    if item.mask & LVIF_TEXT != 0 && item.cchTextMax > 0 {
                        let text: Vec<u16> = self.cell(item.iItem as usize, item.iSubItem).encode_utf16().collect();
                        let n = text.len().min(item.cchTextMax as usize - 1);
                        std::ptr::copy_nonoverlapping(text.as_ptr(), item.pszText, n);
                        *item.pszText.add(n) = 0;
                    }
                    Some(0)
                }
                NM_CUSTOMDRAW => {
                    let draw = &mut *(header as *mut NMLVCUSTOMDRAW);
                    const BEFORE_SUBITEM: u32 = CDDS_SUBITEM | CDDS_ITEMPREPAINT;
                    let index = draw.nmcd.dwItemSpec;
                    Some(match draw.nmcd.dwDrawStage {
                        CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW,
                        CDDS_ITEMPREPAINT => CDRF_NOTIFYSUBITEMDRAW,
                        BEFORE_SUBITEM if draw.iSubItem == CHANGE && self.draw_change(draw.nmcd.hdc, index) => {
                            CDRF_SKIPDEFAULT
                        }
                        BEFORE_SUBITEM => {
                            let colors = theme::palette();
                            let exists = self.items.borrow().get(index).is_some_and(|i| i.exists);
                            draw.clrText = if exists { colors.text } else { colors.gray };
                            CDRF_DODEFAULT
                        }
                        _ => CDRF_DODEFAULT,
                    } as LRESULT)
                }
                LVN_COLUMNCLICK => {
                    let column = (*(header as *const NMLISTVIEW)).iSubItem;
                    let (now, descending) = self.sort.get();
                    self.sort.set((column, if now == column { !descending } else { column != WHERE }));
                    self.show_sort();
                    self.list_items(self.items.borrow().clone());
                    Some(0)
                }
                NM_DBLCLK => {
                    self.command(if self.selected().first().is_some_and(|i| i.is_file) { CMD_SHOW } else { CMD_ONLY });
                    Some(0)
                }
                _ => None,
            }
        }
    }

    unsafe fn key(&self, key: u16) -> bool {
        unsafe {
            let control = GetKeyState(VK_CONTROL as i32) < 0;
            match key {
                VK_RETURN => self.command(CMD_ONLY),
                VK_BACK => self.go_up(),
                VK_F5 => self.refresh(),
                VK_ESCAPE if self.picked.get().is_some() => self.pick(None),
                VK_ESCAPE => drop(PostMessageW(self.window, WM_CLOSE, 0, 0)),
                k if control && k == b'C' as u16 => self.command(CMD_COPY),
                k if control && k == b'A' as u16 => self.set_state(usize::MAX, true),
                _ => return false,
            }
            true
        }
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if let Some(r) = theme::control_color(message, wparam) {
            return r;
        }
        if message == WM_SETTINGCHANGE {
            theme::setting_changed(lparam);
        }
        match message {
            WM_CHANGES => {
                let answer = Box::from_raw(lparam as *mut Result<Answer, String>);
                with(|w| w.answered(*answer));
                return 0;
            }
            WM_SIZE => {
                with(|w| w.layout());
                return 0;
            }
            WM_DPICHANGED => {
                with(|w| {
                    w.dpi.set((wparam & 0xFFFF) as u32);
                    let r = &*(lparam as *const RECT);
                    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
                    SetWindowPos(window, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
                    w.apply_dpi();
                });
                return 0;
            }
            WM_TIMER if wparam == TIMER => {
                if IsIconic(window) == 0 {
                    with(|w| w.refresh());
                }
                return 0;
            }
            WM_COMMAND => {
                let (id, code) = (wparam as u16, (wparam >> 16) as u32);
                with(|w| match (id, code) {
                    (ID_SPAN, CBN_SELCHANGE) => {
                        let at = SendMessageW(w.span_box, CB_GETCURSEL, 0, 0).max(0) as usize;
                        w.span.set(at.min(SPANS.len() - 1));
                        w.picked.set(None);
                        w.refresh();
                    }
                    (ID_DRIVES, CBN_SELCHANGE) => {
                        let at = SendMessageW(w.drives_box, CB_GETCURSEL, 0, 0).max(0) as usize;
                        let drive = at.checked_sub(1).and_then(|i| w.drives.borrow().get(i).cloned());
                        match drive {
                            Some(d) => w.go_to(d + r"\"),
                            None if at == 0 => w.go_to(String::new()),
                            None => {}
                        }
                    }
                    (ID_UP, BN_CLICKED) => w.go_up(),
                    _ => {}
                });
                return 0;
            }
            WM_NOTIFY => {
                if let Some(Some(result)) = with(|w| w.notify(lparam as *const NMHDR)) {
                    return result;
                }
            }
            WM_CONTEXTMENU => {
                let (x, y) = (lparam as i16 as i32, (lparam >> 16) as i16 as i32);
                with(|w| {
                    if wparam as HWND == w.list {
                        let mut p = POINT { x, y };
                        if (x, y) == (-1, -1) {
                            p = POINT { x: w.scaled(20), y: w.scaled(40) };
                            ClientToScreen(w.list, &mut p);
                        }
                        w.context_menu(p.x, p.y);
                    }
                });
                return 0;
            }
            WM_SETFOCUS => {
                with(|w| SetFocus(w.list));
                return 0;
            }
            WM_CLOSE => {
                KillTimer(window, TIMER);
                ShowWindow(window, SW_HIDE);
                PostMessageW(super::main_window(), super::WM_USAGE_CLOSED, 0, 0);
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

unsafe extern "system" fn chart_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let (x, y) = (lparam as i16 as i32, (lparam >> 16) as i16 as i32);
        match message {
            WM_PAINT => {
                if with(|w| w.paint_chart(window)).is_none() {
                    ValidateRect(window, null());
                }
                return 0;
            }
            WM_PRINTCLIENT => {
                let mut r: RECT = std::mem::zeroed();
                GetClientRect(window, &mut r);
                with(|w| w.draw_chart(wparam as HDC, r.right, r.bottom));
                return 0;
            }
            WM_ERASEBKGND => return 1,
            WM_SIZE => {
                InvalidateRect(window, null(), 0);
                return 0;
            }
            WM_MOUSEMOVE => {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut track);
                with(|w| w.hover(w.bar_at(x, y)));
                return 0;
            }
            WM_MOUSELEAVE => {
                with(|w| w.hover(None));
                return 0;
            }
            WM_LBUTTONDOWN => {
                with(|w| w.pick(w.bar_at(x, y)));
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

unsafe extern "system" fn list_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if message == WM_KEYDOWN && with(|w| w.key(wparam as u16)) == Some(true) {
            return 0;
        }
        // These would only beep.
        if message == WM_CHAR && wparam < 32 {
            return 0;
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

/// Takes a picture of the window, for development.
pub fn shoot(file: &str) {
    if let Some(window) = with(|w| w.window) {
        unsafe { super::shoot(window, file) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Slot;

    #[test]
    fn divides_time() {
        let now = 1_800_000_000; // 08:00 UTC
        let offset = -5 * HOUR as i64;
        let grown = |start, length| Slot { start, length, change: Change { grown: 1, ..Change::default() } };
        let report = Report { began: 0, slots: vec![grown(now - DAY, HOUR), grown(now, HOUR)], ..Report::default() };
        let day_long = bars(&report, now - DAY, now, offset);
        assert_eq!((day_long.len(), day_long[0].change.grown, day_long[24].change.grown), (25, 1, 1));
        assert_eq!(hour(day_long[0].start, offset), "03:00");

        // Days from midnight to midnight here, also those that were saved as such.
        let midnight = now - 3 * HOUR;
        let report =
            Report { began: 0, slots: vec![grown(midnight - DAY, DAY), grown(now, HOUR)], ..Report::default() };
        let week = bars(&report, now - 7 * DAY, now, offset);
        assert_eq!(week.iter().map(|b| b.change.grown).sum::<u64>(), 2);
        assert_eq!((week[week.len() - 2].start, week[week.len() - 2].change.grown), (midnight - DAY, 1));
        assert_eq!((week[week.len() - 1].end, week.len()), (midnight + DAY, FEWEST_BARS as usize));

        // It has only just begun.
        let report = Report { began: now - 60, ..Report::default() };
        assert_eq!(bars(&report, 0, now, offset).len(), FEWEST_BARS as usize);
    }

    #[test]
    fn goes_up() {
        for (path, up) in [(r"C:\a\b", r"C:\a"), (r"C:\a", r"C:\"), (r"C:\", ""), ("", "")] {
            assert_eq!(parent_of(path), up);
        }
        assert_eq!([round_up(0), round_up(3 << 20), round_up(501 << 20)], [1 << 20, 5 << 20, 1 << 30]);
    }

    /// Keeps a made-up history on the pipe in `ISSAI_SAMPLE` for a while, to look at the window.
    #[test]
    #[ignore]
    fn serves_a_sample() {
        let Ok(pipe) = std::env::var("ISSAI_SAMPLE") else { return };
        let _server = crate::pipe::Server::start(&pipe, crate::pipe::Fixed(crate::history::sample())).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(40));
    }
}
