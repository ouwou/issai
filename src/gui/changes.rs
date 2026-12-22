//! The What Changed window: what filled the drives lately and what was freed, by hour or day, and
//! the folders and files that account for it.

use std::cell::{Cell, OnceCell, RefCell};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::integrate::side;
use super::text::Formats;
use super::{TITLE, bars, copy, draw, look, popup, show_in_folder, theme, usage, wide};
use crate::history::{Change, Item, Report, clock, now, offset, signed};
use crate::pipe::Client;
use crate::space::human;

const CLASS: &str = "issai-changes";
const CHART_CLASS: &str = "issai-changes-chart";
const WM_CHANGES: u32 = WM_APP + 21;
const TIMER: usize = 1;
const REFRESH_MS: u32 = 3000;
/// Asking again waits for this many times as long as the last answer took, to keep the CPU idle.
const REFRESH_COST: u32 = 100;
const ITEMS: u32 = 40;

const ID_SPAN: u16 = 500;
const ID_DRIVES: u16 = 501;
const ID_UP: u16 = 502;
const ID_LIST: u16 = 503;
const ID_CHART: u16 = 504;
const ID_NOTICE: u16 = 505;

const CMD_ONLY: u16 = 600;
const CMD_USAGE: u16 = 601;
const CMD_SHOW: u16 = 602;
const CMD_COPY: u16 = 603;
const CMD_UP: u16 = 604;

const HOUR: u32 = 3600;
const DAY: u32 = 24 * HOUR;
const WEEK: u32 = 7 * DAY;
/// Title, the same on its tab, how much time each column of the chart stands for, and how many
/// there are: none for as many as it takes.
const SPANS: [(&str, &str, u32, u32); 5] = [
    ("Last 24 hours", "24 Hours", HOUR, 24),
    ("Last 3 days", "3 Days", HOUR, 72),
    ("Last 7 days", "7 Days", DAY, 7),
    ("Last 30 days", "30 Days", DAY, 30),
    ("Everything recorded", "All", 0, 0),
];
/// Fewer would be too wide to look like a course of time.
const FEWEST_BARS: u32 = 12;

const WHERE: i32 = 0;
const CHANGE: i32 = 1;
/// How big the change is, beside it.
const SIZE: i32 = 2;
const MORE: i32 = 3;
const FREED: i32 = 4;
const NEW: i32 = 5;
const COLUMNS: [(&str, i32, i32); 7] = [
    ("Where", LVCFMT_LEFT, 400),
    ("Change", LVCFMT_RIGHT, 84),
    ("", LVCFMT_LEFT, 160),
    ("More", LVCFMT_RIGHT, 80),
    ("Freed", LVCFMT_RIGHT, 80),
    ("New Files", LVCFMT_RIGHT, 80),
    ("Files Gone", LVCFMT_RIGHT, 80),
];

#[derive(Clone, PartialEq)]
struct Ask {
    path: String,
    /// Which of `SPANS`.
    span: usize,
    /// Only this time in the list.
    picked: Option<(u32, u32)>,
}

struct Answer {
    ask: Ask,
    bars: Vec<Bar>,
    whole: Report,
    part: Option<Report>,
    took: Duration,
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
    formats: Formats,
    places: HWND,
    up: HWND,
    drives_box: HWND,
    spans: HWND,
    chart: HWND,
    list: HWND,
    status: HWND,
    notice: HWND,
    font: Cell<HFONT>,
    big: Cell<HFONT>,
    dpi: Cell<u32>,
    dev: bool,
    /// Nothing lets the service forget about us.
    ask: Sender<Option<Ask>>,
    /// Empty for every drive.
    path: RefCell<String>,
    /// With when their history began.
    drives: RefCell<Vec<(String, u32)>>,
    span: Cell<usize>,
    picked: Cell<Option<(u32, u32)>>,
    total: Cell<Change>,
    began: Cell<u32>,
    bars: RefCell<Vec<Bar>>,
    items: RefCell<Vec<Item>>,
    sort: Cell<(i32, bool)>,
    hover: Cell<Option<usize>>,
    next_refresh: Cell<Instant>,
    problem: RefCell<String>,
}

impl Drop for Window {
    fn drop(&mut self) {
        for font in [&self.font, &self.big] {
            unsafe { DeleteObject(font.get()) };
        }
    }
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
            match path {
                Some(path) => w.go_to(path.to_string()),
                None => w.refresh(),
            }
            SetTimer(w.window, TIMER, REFRESH_MS, None);
            if offscreen || side::host().is_some() {
                ShowWindow(w.window, SW_SHOWNOACTIVATE);
                return;
            }
            ShowWindow(w.window, if IsIconic(w.window) != 0 { SW_RESTORE } else { SW_SHOW });
            SetForegroundWindow(w.window);
            SetFocus(w.list);
        });
    }
}

/// Lets go of everything, if there is a window.
pub fn close() {
    with(|w| unsafe {
        KillTimer(w.window, TIMER);
        w.picked.set(None);
        let _ = w.ask.send(None);
        ShowWindow(w.window, SW_HIDE);
    });
}

pub fn window() -> Option<HWND> {
    with(|w| w.window)
}

pub fn is_visible() -> bool {
    with(|w| unsafe { IsWindowVisible(w.window) != 0 }).unwrap_or(false)
}

/// Answers on a thread of its own, so that the window never waits.
fn start(pipe: String, window: HWND) -> Sender<Option<Ask>> {
    let (to, inbox) = channel::<Option<Ask>>();
    let window = window as isize;
    std::thread::spawn(move || {
        let mut client: Option<Client> = None;
        while let Ok(first) = inbox.recv() {
            // Only the latest matters.
            let Some(ask) = inbox.try_iter().last().unwrap_or(first) else {
                client = None;
                continue;
            };
            let answer = answer(&pipe, &mut client, ask).map_err(|e| e.to_string());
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

fn answer(pipe: &str, client: &mut Option<Client>, ask: Ask) -> std::io::Result<Answer> {
    let client = match client {
        Some(c) => c,
        None => client.insert(Client::connect(pipe)?),
    };
    let begun = Instant::now();
    let (now, offset) = (now(), offset());
    let from = first_bar(ask.span, now, offset);
    let whole = client.history(&ask.path, from.unwrap_or(0), u32::MAX, ITEMS)?;
    let bars = bars(&whole, ask.span, now, offset);
    // A time that is no longer shown cannot be picked.
    let picked = ask.picked.filter(|p| bars.iter().any(|b| (b.start, b.end) == *p));
    let part = picked.map(|(from, to)| client.history(&ask.path, from, to, ITEMS)).transpose()?;
    Ok(Answer { ask, bars, whole, part, took: begun.elapsed() })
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
        class.lpszClassName = class_name.as_ptr();
        RegisterClassExW(&class);
        class.lpfnWndProc = Some(chart_proc);
        class.lpszClassName = chart_name.as_ptr();
        class.hIcon = null_mut();
        class.hIconSm = null_mut();
        RegisterClassExW(&class);

        let dpi = GetDpiForSystem() as i32;
        let (ex, x) = if offscreen { (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, -20_000) } else { (0, CW_USEDEFAULT) };
        let inside = side::host();
        let style = if inside.is_some() { WS_CHILD } else { WS_OVERLAPPEDWINDOW };
        let window = CreateWindowExW(
            ex,
            class_name.as_ptr(),
            wide(&format!("What Changed - {TITLE}")).as_ptr(),
            style | WS_CLIPCHILDREN,
            x,
            if offscreen { 0 } else { CW_USEDEFAULT },
            1010 * dpi / 96,
            680 * dpi / 96,
            inside.unwrap_or(null_mut()),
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
        let places = look::places_button(window);
        let up = look::button(window, ID_UP, "Up", look::UP | look::QUIET);
        EnableWindow(up, 0);
        let drives_box = child("COMBOBOX", "", WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32, ID_DRIVES);
        let spans = child("SysTabControl32", "", WS_TABSTOP | TCS_FIXEDWIDTH, ID_SPAN);
        bars::add_tabs(spans, &SPANS.map(|s| s.1));
        SetWindowSubclass(spans, Some(bars::tabs_proc), 1, 0);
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
        let notice = look::notice(window, ID_NOTICE);
        look::explain(window, &[(places, look::PLACES_TIP), (up, "Up (Backspace)")]);
        let made = Window {
            window,
            formats: Formats::new(),
            places,
            up,
            drives_box,
            spans,
            chart,
            list,
            status,
            notice,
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
            next_refresh: Cell::new(Instant::now()),
            problem: RefCell::default(),
        };
        WINDOW.with(|w| w.set(made).ok().expect("set once"));
        theme::apply(window);
        with(|w| {
            w.fill_drives();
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

/// Divides time into hours, days from midnight to midnight, or weeks from Monday to Monday.
struct Scale {
    size: i64,
    shift: i64,
}

impl Scale {
    fn new(size: u32, offset: i64) -> Self {
        let shift = match size {
            HOUR => 0,
            DAY => offset,
            // 1970 began on a Thursday.
            _ => offset + 3 * DAY as i64,
        };
        Self { size: size as i64, shift }
    }

    fn number(&self, time: u32) -> i64 {
        (time as i64 + self.shift).div_euclid(self.size)
    }

    fn start(&self, number: i64) -> u32 {
        (number * self.size - self.shift).clamp(0, u32::MAX as i64) as u32
    }
}

/// When the chart begins, unless that depends on what is recorded.
fn first_bar(span: usize, now: u32, offset: i64) -> Option<u32> {
    let (.., size, count) = SPANS[span];
    let scale = (count > 0).then(|| Scale::new(size, offset))?;
    Some(scale.start(scale.number(now) + 1 - count as i64))
}

fn bars(report: &Report, span: usize, now: u32, offset: i64) -> Vec<Bar> {
    let (.., size, count) = SPANS[span];
    // Nothing at all is known before the first drive is.
    let began = if report.began == 0 { now } else { report.began };
    let size = match now.saturating_sub(began) {
        _ if size > 0 => size,
        ..=172_800 => HOUR,
        172_801..=7_776_000 => DAY,
        _ => WEEK,
    };
    let scale = Scale::new(size, offset);
    let last = scale.number(now);
    let count = if count > 0 { count as i64 } else { (last + 1 - scale.number(began)).max(FEWEST_BARS as i64) };
    let first = last + 1 - count;
    let mut out: Vec<Bar> = (first..=last)
        .map(|n| Bar { start: scale.start(n), end: scale.start(n + 1), change: Change::default() })
        .collect();
    for s in &report.slots {
        let at = (scale.number(s.middle()) - first).clamp(0, count - 1);
        out[at as usize].change.add(&s.change);
    }
    out
}

/// A round number of bytes that is at least this.
fn round_up(bytes: u64) -> u64 {
    let mut unit = 1 << 20;
    loop {
        for n in [1, 2, 3, 4, 5, 6, 8, 10, 15, 20, 30, 40, 50, 60, 80, 100, 150, 200, 300, 400, 500, 600, 800] {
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
            let controls = [self.places, self.up, self.drives_box, self.spans, self.list, self.status, self.notice];
            for control in controls {
                SendMessageW(control, WM_SETFONT, font as usize, 1);
            }
            bars::lay_out_header(self.list);
            look::set_closed_height(self.drives_box, look::bar(self.window, font).height);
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
            let bar = look::bar(self.window, self.font.get());
            let mut x = look::place_first(self.places, &bar);
            let up = look::button_width(self.up);
            MoveWindow(self.up, x, bar.top, up, bar.height, 1);
            x += up + bar.gap;
            let spans = bars::fit_tabs(self.spans, self.font.get(), bar.below - 1);
            let spans_x = (client.right - spans - bar.gap).max(x);
            MoveWindow(self.spans, spans_x, 0, spans, bar.below - 1, 1);
            let drives = self.scaled(380).min(spans_x - bar.gap * 2 - x).max(0);
            MoveWindow(self.drives_box, x, bar.top, drives, self.scaled(400), 1);
            let top = bar.below;
            let chart = self.scaled(224).min((bottom - top) / 2).max(0);
            MoveWindow(self.chart, 0, top, client.right, chart, 1);
            MoveWindow(self.list, 0, top + chart, client.right, (bottom - top - chart).max(0), 1);
            MoveWindow(self.notice, 0, top, client.right, (bottom - top).max(0), 1);
            bars::fill_list(self.list, WHERE as usize, self.scaled(240));
        }
    }

    fn wanted(&self) -> Ask {
        Ask { path: self.path.borrow().clone(), span: self.span.get(), picked: self.picked.get() }
    }

    fn refresh(&self) {
        let _ = self.ask.send(Some(self.wanted()));
    }

    fn go_to(&self, path: String) {
        *self.path.borrow_mut() = path;
        let path = self.path.borrow().clone();
        let title = if path.is_empty() { String::new() } else { format!("{path} - ") };
        unsafe {
            self.fill_drives();
            EnableWindow(self.up, !path.is_empty() as i32);
            SetWindowTextW(self.window, wide(&format!("{title}What Changed - {TITLE}")).as_ptr());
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
    unsafe fn fill_drives(&self) {
        unsafe {
            let path = self.path.borrow().clone();
            SendMessageW(self.drives_box, CB_RESETCONTENT, 0, 0);
            let mut all = vec!["All drives".to_string()];
            all.extend(self.drives.borrow().iter().map(|(d, _)| format!(r"{d}\")));
            let at = match all.iter().position(|d| d.eq_ignore_ascii_case(&path)) {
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
        }
    }

    unsafe fn answered(&self, answer: Result<Answer, String>) {
        unsafe {
            let answer = match answer {
                Ok(a) => a,
                Err(why) => {
                    // What was there before is still worth seeing.
                    if self.bars.borrow().is_empty() {
                        look::say_away(self.notice, &why);
                    }
                    *self.problem.borrow_mut() = why;
                    return self.show_status();
                }
            };
            look::say_away(self.notice, "");
            if answer.ask != self.wanted() {
                return;
            }
            let Answer { ask, bars, whole, part, took } = answer;
            self.next_refresh.set(Instant::now() + took * REFRESH_COST);
            *self.problem.borrow_mut() = match whole.exists {
                true => String::new(),
                false => format!("{} is not there any more.", ask.path),
            };
            if part.is_none() {
                self.picked.set(None);
            }
            self.began.set(whole.began);
            let same_drives = whole.drives.iter().map(|d| &d.0).eq(self.drives.borrow().iter().map(|d| &d.0));
            *self.drives.borrow_mut() = whole.drives.clone();
            if !same_drives {
                self.fill_drives();
            }
            let shown = part.unwrap_or(whole);
            if bars != *self.bars.borrow() || shown.total != self.total.get() {
                *self.bars.borrow_mut() = bars;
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
                    MORE => x.grown.cmp(&y.grown),
                    FREED => x.freed.cmp(&y.freed),
                    NEW => x.new.cmp(&y.new),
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
            let is_selected =
                |item: &Item| selected.iter().any(|(path, rest)| *path == item.path && *rest == item.rest);
            let found: Vec<usize> = (0..items.len()).filter(|&i| is_selected(&items[i])).collect();
            found.iter().for_each(|&i| self.set_state(i, true));
            if let Some(&first) = found.first() {
                SendMessageW(self.list, LVM_SETSELECTIONMARK, 0, first as LPARAM);
                self.focus_row(first);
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

    unsafe fn focus_row(&self, index: usize) {
        unsafe {
            let mut item: LVITEMW = std::mem::zeroed();
            item.stateMask = LVIS_FOCUSED;
            item.state = LVIS_FOCUSED;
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
            let when = |time: u32| format!("{}, {}", day(time, offset()), hour(time, offset()));
            let began = self.began.get();
            let mut text = format!("Recorded since {}", when(began));
            // Such as those that were mounted just now.
            if self.path.borrow().is_empty() {
                let drives = self.drives.borrow();
                let later = drives.iter().filter(|d| d.1 > began.saturating_add(HOUR));
                later.for_each(|(drive, time)| text += &format!("; {drive} since {}", when(*time)));
            }
            if self.picked.get().is_some() { text + ". Click the bar again to see everything." } else { text }
        };
        unsafe { SendMessageW(self.status, SB_SETTEXTW, 0, wide(&text).as_ptr() as LPARAM) };
    }

    fn cell(&self, index: usize, column: i32) -> String {
        let items = self.items.borrow();
        let Some(i) = items.get(index) else { return String::new() };
        let some = |n: u64, text: String| if n == 0 { String::new() } else { text };
        let count = |n: u32| some(n as u64, self.formats.number(n as u64));
        match column {
            WHERE if !i.exists => format!("{}  (gone by now)", i.path),
            WHERE if i.rest => format!("{}  (the rest of it)", i.path),
            WHERE => i.path.clone(),
            CHANGE => signed(i.change.net()),
            SIZE => String::new(),
            MORE => some(i.change.grown, human(i.change.grown)),
            FREED => some(i.change.freed, human(i.change.freed)),
            NEW => count(i.change.new),
            _ => count(i.change.gone),
        }
    }

    /// A bar as long as the change is big.
    unsafe fn draw_size(&self, dc: HDC, index: usize) -> bool {
        unsafe {
            let items = self.items.borrow();
            let Some(item) = items.get(index) else { return false };
            let most = items.iter().map(|i| i.change.net().unsigned_abs()).max().unwrap_or(1).max(1);
            let mut r = RECT { left: LVIR_BOUNDS as i32, top: SIZE, right: 0, bottom: 0 };
            SendMessageW(self.list, LVM_GETSUBITEMRECT, index, &mut r as *mut _ as LPARAM);
            InflateRect(&mut r, -self.scaled(4), -self.scaled(5));
            let (p, net) = (theme::palette(), item.change.net());
            let color = if net < 0 { p.good } else { p.accent };
            look::share(dc, &r, net.unsigned_abs() as f64 / most as f64, color, false);
            true
        }
    }

    // ---- the chart

    /// Where the columns are: left, right, top, bottom, within a size.
    fn plot(&self, width: i32, height: i32) -> RECT {
        RECT {
            left: self.scaled(62),
            top: self.scaled(44),
            right: width - self.scaled(8),
            bottom: height - self.scaled(21),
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
            draw::paint(window, |dc, r| self.draw_chart(dc, r.right, r.bottom));
        }
    }

    unsafe fn draw_chart(&self, dc: HDC, width: i32, height: i32) {
        unsafe {
            let colors = theme::palette();
            FillRect(dc, &RECT { left: 0, top: 0, right: width, bottom: height }, theme::brush(colors.window));
            SetBkMode(dc, TRANSPARENT as i32);
            let bars = self.bars.borrow();
            // Nothing is known yet.
            if bars.is_empty() {
                return;
            }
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
            let head = RECT { left: pad, top: self.scaled(4), right: width - pad, bottom: self.scaled(34) };
            let mut x = head.left;
            let mut add = |text: &str, color: COLORREF, font: HFONT| {
                SelectObject(dc, font);
                write(text, color, RECT { left: x, ..head }, DT_LEFT);
                let units: Vec<u16> = text.encode_utf16().collect();
                let mut size: SIZE = std::mem::zeroed();
                GetTextExtentPoint32W(dc, units.as_ptr(), units.len() as i32, &mut size);
                x += size.cx;
            };
            let font = self.font.get();
            add(&signed(change.net()), colors.text, self.big.get());
            add(&format!("    {when}:    "), colors.gray, font);
            // These tell what the colors mean.
            add("\u{25A0} ", colors.accent, font);
            add(&format!("{} more    ", human(change.grown)), colors.gray, font);
            add("\u{25A0} ", colors.good, font);
            add(&format!("{} freed", human(change.freed)), colors.gray, font);

            if p.right <= p.left || p.bottom <= p.top {
                SelectObject(dc, old);
                return;
            }
            // One scale for both directions, so that lengths can be compared.
            let up = bars.iter().map(|b| b.change.grown).max().unwrap_or(0);
            let down = bars.iter().map(|b| b.change.freed).max().unwrap_or(0);
            let (up, down) = (round_up(up), if down == 0 { 0 } else { round_up(down) });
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
            let apart = self.scaled(18);
            if y(0.0) - y(up as f64) >= apart {
                line(y(up as f64), colors.line);
                label(y(up as f64), &human(up));
            }
            if down > 0 && y(-(down as f64)) - y(0.0) >= apart {
                line(y(-(down as f64)), colors.line);
                label(y(-(down as f64)), &human(down));
            }
            label(y(0.0), "0");

            let x = |i: usize| p.left + (i as i64 * (p.right - p.left) as i64 / bars.len() as i64) as i32;
            let hourly = bars[0].end - bars[0].start <= HOUR;
            // Nothing having happened is not the same as not knowing.
            let known = bars.iter().position(|b| b.end > self.began.get()).unwrap_or(0);
            if known > 0 {
                let r = RECT { left: p.left, top: p.top + 1, right: x(known), bottom: p.bottom };
                FillRect(dc, &r, theme::brush(colors.face));
                if r.right - r.left >= self.scaled(130) {
                    let above = RECT { bottom: y(0.0).max(r.top + apart), ..r };
                    write("Not recorded", colors.gray, above, DT_CENTER);
                }
            }
            let room = self.scaled(52);
            // Hours between labels, so that they fit and midnight is always among them.
            let every = [3, 6, 12].into_iter().find(|&h| x(h as usize) - p.left >= room).unwrap_or(24);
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
                    column(y(b.change.grown as f64).min(y(0.0) - 1), y(0.0), colors.accent);
                }
                if b.change.freed > 0 {
                    column(y(0.0) + 1, y(-(b.change.freed as f64)).max(y(0.0) + 2), colors.good);
                }
                // As many labels as fit.
                let text = if hourly {
                    let time = hour(b.start, offset);
                    // Not all clocks here are at a full hour when an hour begins.
                    match time[..2].parse::<i32>().unwrap_or(0) {
                        0 => day(b.start, offset),
                        h if h % every == 0 => time,
                        _ => continue,
                    }
                } else {
                    day(b.start, offset)
                };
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
                // As for a file that is double-clicked.
                CMD_ONLY if first.exists => show_in_folder(&wide(&first.path)),
                CMD_USAGE => {
                    let pipe = super::with_app(|a| a.pipe.clone()).unwrap_or_default();
                    let folder = parent_of(&first.path);
                    let (path, select) =
                        if is_folder { (&first.path, None) } else { (&folder, Some(first.path.as_str())) };
                    if !side::show_usage(Some(path), select) {
                        usage::open(&pipe, Some(path), select, self.dev, false);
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
            if let [one] = &all[..] {
                if !one.is_file {
                    own.push((CMD_ONLY, "Show &Only This Folder\tEnter"));
                }
                if one.exists {
                    own.push((CMD_USAGE, "Show in &Disk Usage"));
                    own.push((CMD_SHOW, "Show in &Explorer"));
                }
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
                        CDDS_ITEMPREPAINT => CDRF_NOTIFYSUBITEMDRAW | look::behind_row(draw),
                        BEFORE_SUBITEM if draw.iSubItem == SIZE && self.draw_size(draw.nmcd.hdc, index) => {
                            CDRF_SKIPDEFAULT
                        }
                        BEFORE_SUBITEM => {
                            let exists = self.items.borrow().get(index).is_some_and(|i| i.exists);
                            draw.clrText =
                                if exists { look::row_text(self.list, index) } else { theme::palette().gray };
                            CDRF_DODEFAULT
                        }
                        _ => CDRF_DODEFAULT,
                    } as LRESULT)
                }
                LVN_COLUMNCLICK => {
                    let column = match (*(header as *const NMLISTVIEW)).iSubItem {
                        SIZE => CHANGE,
                        column => column,
                    };
                    let (now, descending) = self.sort.get();
                    self.sort.set((column, if now == column { !descending } else { column != WHERE }));
                    self.show_sort();
                    let items = self.items.borrow().clone();
                    self.list_items(items);
                    Some(0)
                }
                NM_DBLCLK => {
                    self.command(CMD_ONLY);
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
        if let Some(r) = theme::control_color(window, message, wparam) {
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
            WM_ERASEBKGND => {
                if let Some(below) = with(|w| look::bar(window, w.font.get()).below) {
                    return look::erase(window, wparam, below);
                }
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
            WM_DPICHANGED_AFTERPARENT => {
                with(|w| {
                    w.dpi.set(GetDpiForWindow(window));
                    w.apply_dpi();
                });
                return 0;
            }
            WM_TIMER if wparam == TIMER => {
                with(|w| {
                    if super::is_showing(window) && Instant::now() >= w.next_refresh.get() {
                        w.refresh();
                    }
                });
                return 0;
            }
            WM_COMMAND => {
                let (id, code) = (wparam as u16, (wparam >> 16) as u32);
                with(|w| match (id, code) {
                    (ID_DRIVES, CBN_SELCHANGE) => {
                        let at = SendMessageW(w.drives_box, CB_GETCURSEL, 0, 0).max(0) as usize;
                        let drive = at.checked_sub(1).and_then(|i| w.drives.borrow().get(i).map(|d| d.0.clone()));
                        match drive {
                            Some(d) => w.go_to(d + r"\"),
                            None if at == 0 => w.go_to(String::new()),
                            None => {}
                        }
                    }
                    (ID_UP, BN_CLICKED) => w.go_up(),
                    (look::ID_PLACES, BN_CLICKED) => look::places_menu(window),
                    _ => {}
                });
                return 0;
            }
            WM_NOTIFY if (*(lparam as *const NMHDR)).code == TCN_SELCHANGE => {
                with(|w| {
                    let at = SendMessageW(w.spans, TCM_GETCURSEL, 0, 0).max(0) as usize;
                    w.span.set(at.min(SPANS.len() - 1));
                    w.picked.set(None);
                    w.refresh();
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
            // It is not a window by itself there.
            WM_CLOSE if side::host().is_some() => return 0,
            WM_CLOSE => {
                close();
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
            WM_SETCURSOR => {
                let mut p: POINT = std::mem::zeroed();
                GetCursorPos(&mut p);
                ScreenToClient(window, &mut p);
                let is_bar = with(|w| w.bar_at(p.x, p.y).is_some()) == Some(true);
                SetCursor(LoadCursorW(null_mut(), if is_bar { IDC_HAND } else { IDC_ARROW }));
                return 1;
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

    /// The positions of columns in which anything grew.
    fn grown(bars: &[Bar]) -> Vec<(usize, u64)> {
        bars.iter().enumerate().filter(|(_, b)| b.change.grown > 0).map(|(i, b)| (i, b.change.grown)).collect()
    }

    fn report(began: u32, slots: &[(u32, u32)]) -> Report {
        let change = Change { grown: 1, ..Change::default() };
        let slots = slots.iter().map(|&(start, length)| Slot { start, length, change }).collect();
        Report { began, slots, ..Report::default() }
    }

    const NOW: u32 = 1_800_000_000; // Friday, 2027-01-15 08:00 UTC
    const EAST: i64 = -5 * HOUR as i64;

    #[test]
    fn divides_time() {
        let known = NOW - 60 * DAY;
        let hours = bars(&report(known, &[(NOW - 23 * HOUR, HOUR), (NOW, HOUR)]), 0, NOW + 1800, EAST);
        assert_eq!((hours.len(), grown(&hours)), (24, vec![(0, 1), (23, 1)]));
        assert_eq!(Some(hours[0].start), first_bar(0, NOW + 1800, EAST));
        assert_eq!(hour(hours[23].start, EAST), "03:00");

        // Days from midnight to midnight here, also those that were saved as such.
        let midnight = NOW - 3 * HOUR;
        let slots = [(midnight - DAY, DAY), (midnight - HOUR, HOUR), (midnight, HOUR), (NOW, HOUR)];
        let week = bars(&report(known, &slots), 2, NOW, EAST);
        assert_eq!((week.len(), grown(&week)), (7, vec![(5, 2), (6, 2)]));
        assert_eq!((week[6].start, week[6].end), (midnight, midnight + DAY));

        // A day saved in summer began an hour earlier than days do in winter, or later.
        for start in [midnight - DAY - HOUR, midnight - DAY + HOUR] {
            assert_eq!(grown(&bars(&report(known, &[(start, DAY)]), 2, NOW, EAST)), [(5, 1)]);
        }
        // Where clocks are half an hour off.
        let india = 5 * HOUR as i64 + 1800;
        let hours = bars(&report(known, &[(NOW, HOUR)]), 0, NOW + 60, india);
        assert_eq!((grown(&hours), hour(hours[23].start, india).as_str()), (vec![(23, 1)], "13:30"));
    }

    #[test]
    fn shows_everything() {
        // It has only just begun, has for a while, and has for long.
        assert_eq!(bars(&report(NOW - 60, &[]), 4, NOW, EAST).len(), FEWEST_BARS as usize);
        let month = bars(&report(NOW - 40 * DAY, &[(NOW - 40 * DAY, HOUR)]), 4, NOW, EAST);
        assert_eq!((month.len(), grown(&month)), (41, vec![(0, 1)]));
        let year = bars(&report(NOW - 364 * DAY, &[]), 4, NOW, EAST);
        assert_eq!((year.len(), clock(year[52].start, EAST).as_str()), (53, "2027-01-11 00:00"));
        // Nothing is known, or the clock was wrong.
        assert!(!bars(&report(0, &[]), 4, NOW, EAST).is_empty());
        let wrong = bars(&report(NOW + DAY, &[(NOW + 9 * DAY, HOUR)]), 4, NOW, EAST);
        assert_eq!((wrong.len(), grown(&wrong)), (12, vec![(11, 1)]));
    }

    #[test]
    fn goes_up() {
        for (path, up) in [(r"C:\a\b", r"C:\a"), (r"C:\a", r"C:\"), (r"C:\", ""), ("", "")] {
            assert_eq!(parent_of(path), up);
        }
        assert_eq!([round_up(0), round_up(3 << 20), round_up(501 << 20)], [1 << 20, 3 << 20, 600 << 20]);
    }

    /// Keeps a made-up history on the pipe in `ISSAI_SAMPLE` for a while, to look at the window.
    #[test]
    #[ignore]
    fn serves_a_sample() {
        let Ok(pipe) = std::env::var("ISSAI_SAMPLE") else { return };
        let _server = crate::pipe::Server::start(&pipe, crate::pipe::Fixed(crate::history::sample())).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}
