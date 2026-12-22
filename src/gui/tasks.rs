//! The Task Manager window: what is running and what it uses, searched as files are.
//!
//! It is needed most when nothing else works any more. So it has a thread of its own, which gets
//! its turn before other programs and does not care what the rest of issai is busy with, it is
//! made before it is needed, and it stays in memory. None of that does anything while it is closed.

mod model;
mod page;
mod programs;
mod query;
mod ready;
mod starter;
mod startup;
mod worker;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::text::date;
use super::{TITLE, bars, copy, look, popup, shell, wide};
use crate::processes::{self, Id, SYSTEM};
use crate::space::human;
use model::{Column, Item, Key, View};
use programs::Program;
use query::Query;
use worker::{Event, Sample, Worker};

pub use startup::{SET as SET_STARTUP, set_as_told as set_startup_as_told};
pub use worker::{END, end_listed};

pub const CLASS: &str = "issai-tasks";
const WM_TASKS: u32 = WM_APP + 21;
/// Opens the window, with a boxed `String` to search in `lparam`, or 0.
const WM_OPEN: u32 = WM_APP + 22;
/// Takes a picture into the file named by the `&str` that `lparam` points to.
const WM_SHOOT: u32 = WM_APP + 23;
/// Light or dark was chosen in the options.
const WM_THEME: u32 = WM_APP + 24;
/// For getting ready, some time after the program started or the window closed.
const READY_TIMER: usize = 1;
const READY_AFTER_MS: u32 = 15_000;
/// Nothing changes places for this long after the mouse moved over the list or a key was used.
const STILL: Duration = Duration::from_secs(5);
/// How long a message stays in the status bar.
const NOTE: Duration = Duration::from_secs(8);

const ID_SEARCH: u16 = 700;
const ID_END: u16 = 702;
const ID_LIST: u16 = 703;
const ID_TABS: u16 = 704;

/// The pages, as their tabs are numbered.
const PROCESSES: usize = 0;
const PERFORMANCE: usize = 1;
const DETAILS: usize = 2;
const STARTUP: usize = 3;

const CMD_END: u16 = 720;
const CMD_SWITCH: u16 = 721;
const CMD_SHOW: u16 = 722;
const CMD_COPY_PATH: u16 = 723;
const CMD_COPY_COMMAND: u16 = 724;
const CMD_PROPERTIES: u16 = 725;

/// In the order of `Column::ALL`: title, alignment, width at 96 DPI.
const COLUMNS: [(&str, i32, i32); 10] = [
    ("Name", LVCFMT_LEFT, 230),
    ("PID", LVCFMT_RIGHT, 60),
    ("CPU", LVCFMT_RIGHT, 64),
    ("Memory", LVCFMT_RIGHT, 80),
    ("In RAM", LVCFMT_RIGHT, 80),
    ("Disk", LVCFMT_RIGHT, 92),
    ("GPU", LVCFMT_RIGHT, 64),
    ("Started", LVCFMT_LEFT, 126),
    ("Started By", LVCFMT_LEFT, 150),
    ("Command Line", LVCFMT_LEFT, 420),
];

struct Tasks {
    window: HWND,
    places: HWND,
    tabs: HWND,
    search: HWND,
    end: HWND,
    list: HWND,
    status: HWND,
    /// The Performance page, and the list in it.
    page: HWND,
    page_list: HWND,
    /// The Startup page, and what is in it.
    startup: HWND,
    startup_controls: [HWND; 4],
    font: Cell<HFONT>,
    /// For the totals above the columns, and other numbers that matter.
    total_font: Cell<HFONT>,
    dpi: Cell<u32>,
    theme: Cell<HTHEME>,
    worker: Worker,
    offscreen: bool,
    /// How far it is with getting ready, if it is doing that, and whether it is done.
    rehearsing: Cell<Option<usize>>,
    ready: Cell<bool>,

    sample: RefCell<Option<Sample>>,
    query: RefCell<Query>,
    /// Who uses what was asked about: the number of that search, and what was found so far.
    search_number: Cell<u64>,
    used: RefCell<HashMap<u32, Vec<String>>>,
    looked: Cell<usize>,
    looking: Cell<bool>,
    look_problem: RefCell<Option<String>>,

    /// Which of the pages with the list that shows: by app, or every process by itself.
    listed: Cell<usize>,
    /// By what each of those is sorted, and whether descending.
    sort_by_app: Cell<(Column, bool)>,
    sort_details: Cell<(Column, bool)>,
    items: RefCell<Vec<Item>>,
    /// What each row shows: an item, and which of its children.
    rows: RefCell<Vec<(usize, Option<usize>)>>,
    /// Apps opened up by hand, or closed where they would be open.
    toggled: RefCell<HashSet<Key>>,
    touched: Cell<Option<Instant>>,
    last_mouse: Cell<LPARAM>,
    menu_open: Cell<bool>,
    note: RefCell<Option<(Instant, String)>>,
}

thread_local! {
    static TASKS: OnceCell<Tasks> = const { OnceCell::new() };
}

/// What the headers of the list say above the name of a column, and in which font.
pub(super) fn total(column: usize) -> Option<String> {
    with_tasks(|t| t.total(column)).flatten()
}

pub(super) fn total_font() -> Option<HFONT> {
    with_tasks(|t| t.total_font.get())
}

fn with_tasks<T>(f: impl FnOnce(&Tasks) -> T) -> Option<T> {
    TASKS.with(|t| t.get().map(f))
}

/// The window, once its thread has made it.
static WINDOW: AtomicIsize = AtomicIsize::new(0);
/// Whether that thread is done with making it, for better or worse.
static MADE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
/// It shows, but only to itself.
static REHEARSING: AtomicBool = AtomicBool::new(false);

/// Makes the window, without showing it yet.
pub fn prepare(pipe: &str, offscreen: bool) {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Relaxed) {
        return;
    }
    crate::reserve::prepare();
    let pipe = pipe.to_string();
    let run = move || unsafe {
        // Before all others but those that Windows needs to show anything. It sleeps most of the
        // time, and never works for long.
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        super::theme::begin_thread();
        let made = create(&pipe, offscreen);
        *MADE.0.lock().unwrap() = true;
        MADE.1.notify_all();
        if made {
            with_tasks(|t| SetTimer(t.window, READY_TIMER, READY_AFTER_MS, None));
            let mut message: MSG = std::mem::zeroed();
            while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                if !look::translate(&message) {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    };
    if std::thread::Builder::new().spawn(run).is_err() {
        STARTED.store(false, Relaxed);
    }
}

/// Shows the window, with something typed in its search box if given.
pub fn open(pipe: &str, search: Option<&str>, offscreen: bool) {
    prepare(pipe, offscreen);
    let made = MADE.0.lock().unwrap();
    drop(MADE.1.wait_timeout_while(made, Duration::from_secs(10), |made| !*made));
    let text = search.map_or(null_mut(), |s| Box::into_raw(Box::new(s.to_string())));
    unsafe {
        let sent = !window().is_null() && PostMessageW(window(), WM_OPEN, 0, text as LPARAM) != 0;
        if !sent && !text.is_null() {
            drop(Box::from_raw(text));
        }
    }
}

/// Shows the window if it is made already, without waiting for anything.
pub fn open_now() -> bool {
    let window = window();
    !window.is_null() && unsafe { PostMessageW(window, WM_OPEN, 0, 0) } != 0
}

/// Shows the window with whatever uses a file or folder.
pub fn show_users(pipe: &str, path: &str) {
    open(pipe, Some(&format!("using:\"{path}\"")), false);
}

fn window() -> HWND {
    WINDOW.load(Relaxed) as HWND
}

pub fn is_visible() -> bool {
    !REHEARSING.load(Relaxed) && unsafe { IsWindowVisible(window()) != 0 }
}

/// After light or dark was chosen.
pub fn theme_chosen() {
    if !window().is_null() {
        unsafe { PostMessageW(window(), WM_THEME, 0, 0) };
    }
}

/// Takes a picture of the window, for development.
pub fn shoot(file: &str) {
    unsafe { SendMessageW(window(), WM_SHOOT, 0, (&raw const file) as LPARAM) };
}

unsafe fn create(pipe: &str, offscreen: bool) -> bool {
    unsafe {
        let instance = GetModuleHandleW(null());
        let class_name = wide(CLASS);
        let mut class: WNDCLASSEXW = std::mem::zeroed();
        class.cbSize = size_of::<WNDCLASSEXW>() as u32;
        class.lpfnWndProc = Some(window_proc);
        class.hInstance = instance;
        class.hIcon = super::tray::icon(SM_CXICON);
        class.hIconSm = super::tray::icon(SM_CXSMICON);
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.lpszClassName = class_name.as_ptr();
        RegisterClassExW(&class);

        let dpi = GetDpiForSystem() as i32;
        let (ex, x) = if offscreen { (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, -20_000) } else { (0, CW_USEDEFAULT) };
        let window = CreateWindowExW(
            ex,
            class_name.as_ptr(),
            wide(&format!("Task Manager - {TITLE}")).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            x,
            if offscreen { 0 } else { CW_USEDEFAULT },
            // All columns of an app, where the screen has room for them.
            (1120 * dpi / 96).min((GetSystemMetrics(SM_CXSCREEN) * 4 / 5).max(1000 * dpi / 96)),
            680 * dpi / 96,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            return false;
        }
        let child = |class: &str, text: &str, ex: u32, style: u32, id: u16| {
            CreateWindowExW(
                ex,
                wide(class).as_ptr(),
                wide(text).as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                0,
                0,
                window,
                id as usize as HMENU,
                instance,
                null(),
            )
        };
        let places = look::places_button(window);
        look::explain(window, &[(places, look::PLACES_TIP)]);
        SetWindowSubclass(places, Some(button_proc), 1, 0);
        let style = WS_TABSTOP | TCS_FIXEDWIDTH;
        let tabs = child("SysTabControl32", "", 0, style, ID_TABS);
        bars::add_tabs(tabs, &["Processes", "Performance", "Details", "Startup"]);
        SetWindowSubclass(tabs, Some(bars::tabs_proc), 1, 0);
        SetWindowSubclass(tabs, Some(tabs_proc), 1, 0);
        let search = child("EDIT", "", WS_EX_CLIENTEDGE, WS_TABSTOP | ES_AUTOHSCROLL as u32, ID_SEARCH);
        let hint = wide("Search by name or path, or cpu:>5  mem:>1gb  disk:>1mb  port:3000  by:claude  using:C:\\file");
        SendMessageW(search, EM_SETCUEBANNER, 1, hint.as_ptr() as LPARAM);
        SetWindowSubclass(search, Some(search_proc), 1, 0);
        look::mark_field(search, look::FIND);
        let end = look::button(window, ID_END, "&End Task", look::STRONG);
        EnableWindow(end, 0);
        SetWindowSubclass(end, Some(button_proc), 1, 0);
        let style = WS_TABSTOP | LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS | LVS_SINGLESEL | LVS_SHAREIMAGELISTS;
        let list = child("SysListView32", "", 0, style, ID_LIST);
        SetWindowSubclass(list, Some(list_proc), 1, 0);
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        SetWindowSubclass(header, Some(bars::header_proc), 1, bars::TOTALS);
        let status = child("msctls_statusbar32", "", 0, SBARS_SIZEGRIP, 0);
        let (page, page_list) = page::create(window);
        let (startup, startup_controls) = startup::create(window);

        let mut info: SHFILEINFOW = std::mem::zeroed();
        let images = SHGetFileInfoW(
            wide("x.txt").as_ptr(),
            0x80,
            &mut info,
            size_of_val(&info) as u32,
            SHGFI_USEFILEATTRIBUTES | SHGFI_SYSICONINDEX | SHGFI_SMALLICON,
        );
        let extended = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
        SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, extended as LPARAM);
        SendMessageW(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, images as LPARAM);
        for (i, (title, format, _)) in COLUMNS.iter().enumerate() {
            let mut title = wide(title);
            let mut column: LVCOLUMNW = std::mem::zeroed();
            column.mask = LVCF_TEXT | LVCF_FMT;
            column.fmt = *format;
            column.pszText = title.as_mut_ptr();
            SendMessageW(list, LVM_INSERTCOLUMNW, i, &column as *const _ as LPARAM);
        }

        let target = window as isize;
        let worker = Worker::start(pipe.to_string(), move |event| {
            let boxed = Box::into_raw(Box::new(event));
            if PostMessageW(target as HWND, WM_TASKS, 0, boxed as LPARAM) == 0 {
                drop(Box::from_raw(boxed));
            }
        });
        let tasks = Tasks {
            window,
            places,
            tabs,
            search,
            end,
            list,
            status,
            page,
            page_list,
            startup,
            startup_controls,
            font: Cell::new(null_mut()),
            total_font: Cell::new(null_mut()),
            dpi: Cell::new(GetDpiForWindow(window)),
            theme: Cell::new(0),
            worker,
            offscreen,
            rehearsing: Cell::new(None),
            ready: Cell::new(false),
            sample: RefCell::default(),
            query: RefCell::default(),
            search_number: Cell::new(0),
            used: RefCell::default(),
            looked: Cell::new(0),
            looking: Cell::new(false),
            look_problem: RefCell::default(),
            listed: Cell::new(PROCESSES),
            sort_by_app: Cell::new((Column::Cpu, true)),
            sort_details: Cell::new((Column::Cpu, true)),
            items: RefCell::default(),
            rows: RefCell::default(),
            toggled: RefCell::default(),
            touched: Cell::new(None),
            last_mouse: Cell::new(0),
            menu_open: Cell::new(false),
            note: RefCell::default(),
        };
        TASKS.with(|t| t.set(tasks).ok().expect("set once"));
        super::theme::apply(window);
        with_tasks(|t| t.apply_dpi());
        WINDOW.store(window as isize, Relaxed);
        true
    }
}

fn percent(cpu: f64) -> String {
    if cpu < 0.05 { "0 %".into() } else { format!("{cpu:.1} %") }
}

/// Whether Windows cannot go on without one of these.
fn stops_windows(ids: &[Id]) -> bool {
    ids.iter().any(|id| id.pid <= SYSTEM || processes::is_critical(id.pid))
}

/// What ending it does for memory.
fn frees(item: &Item) -> Option<String> {
    if item.key == Key::Rest {
        return Some("What Windows uses itself, and what several programs share".into());
    }
    let (memory, in_ram) = (human(item.memory), human(item.in_ram.min(item.memory)));
    (!item.ended && !stops_windows(&item.ids))
        .then(|| format!("Ending {} frees {memory}, of which {in_ram} is in RAM now", item.name))
}

fn rate(bytes: u64) -> String {
    if bytes < 1024 { "0".into() } else { format!("{}/s", human(bytes)) }
}

/// FILETIME units to seconds since 1970, 0 if unknown.
fn unix(filetime: i64) -> u32 {
    u32::try_from(filetime / 10_000_000 - 11_644_473_600).unwrap_or(0)
}

/// `share` of the way from one colour to another.
fn blend(from: COLORREF, to: COLORREF, share: f64) -> COLORREF {
    let mix = |shift: u32| {
        let (a, b) = ((from >> shift & 0xFF) as f64, (to >> shift & 0xFF) as f64);
        ((a + (b - a) * share).round() as u32) << shift
    };
    mix(0) | mix(8) | mix(16)
}

fn plural(n: usize, what: &str) -> String {
    if n == 1 { format!("1 {what}") } else { format!("{n} {what}{}", if what.ends_with('s') { "es" } else { "s" }) }
}

impl Tasks {
    fn scaled(&self, n: i32) -> i32 {
        n * self.dpi.get() as i32 / 96
    }

    unsafe fn apply_dpi(&self) {
        unsafe {
            let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
            metrics.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
            let dpi = self.dpi.get();
            SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, metrics.cbSize, (&raw mut metrics).cast(), 0, dpi);
            let font = CreateFontIndirectW(&metrics.lfMessageFont);
            let mut large = metrics.lfMessageFont;
            large.lfHeight = large.lfHeight * 5 / 4;
            let large = CreateFontIndirectW(&large);
            let old = [self.font.replace(font), self.total_font.replace(large)];
            for control in [self.places, self.tabs, self.search, self.end, self.list, self.status] {
                SendMessageW(control, WM_SETFONT, font as usize, 1);
            }
            page::set_fonts(font, large, dpi);
            startup::set_font(font, dpi, SendMessageW(self.list, LVM_GETIMAGELIST, LVSIL_SMALL as usize, 0));
            for font in old.into_iter().filter(|f| !f.is_null()) {
                DeleteObject(font);
            }
            bars::lay_out_header(self.list);
            let old = self.theme.replace(OpenThemeDataForDpi(self.list, wide("Explorer::TreeView").as_ptr(), dpi));
            if old != 0 {
                CloseThemeData(old);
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
            let mut status: RECT = std::mem::zeroed();
            GetWindowRect(self.status, &mut status);
            let parts = [(client.right - self.scaled(470)).max(self.scaled(120)), -1];
            SendMessageW(self.status, SB_SETPARTS, 2, parts.as_ptr() as LPARAM);
            let bar = look::bar(self.window, self.font.get());
            let x = look::place_first(self.places, &bar);
            let tabs = bars::fit_tabs(self.tabs, self.font.get(), bar.below - 1);
            MoveWindow(self.tabs, x, 0, tabs, bar.below - 1, 1);
            let x = x + tabs + 2 * bar.gap;
            let end = look::button_width(self.end);
            let end_x = client.right - bar.gap - end;
            MoveWindow(self.end, end_x, bar.top, end, bar.height, 1);
            MoveWindow(self.search, x, bar.top, (end_x - bar.gap - x).max(0), bar.height, 1);
            let height = client.bottom - (status.bottom - status.top) - bar.below;
            for part in [self.page, self.startup, self.list] {
                MoveWindow(part, 0, bar.below, client.right, height.max(0), 1);
            }
            self.fit_columns();
        }
    }

    /// Shares out the width of the window, until someone says how wide a column should be.
    unsafe fn fit_columns(&self) {
        if !bars::fits_columns(self.list) {
            return;
        }
        const NAME: usize = 0;
        const BY: usize = COLUMNS.len() - 2;
        const COMMAND: usize = COLUMNS.len() - 1;
        unsafe {
            let fixed: i32 = COLUMNS[NAME + 1..BY].iter().map(|c| self.scaled(c.2)).sum();
            let (name, by) = (self.scaled(COLUMNS[NAME].2), self.scaled(COLUMNS[BY].2));
            let least = self.scaled(130);
            let spare = bars::room(self.list) - fixed - name - by;
            // What belongs to an app is easier to see without scrolling. Every detail of its
            // processes has a page of its own, which may be wider than the window.
            let has_command = !self.is_by_app() || spare >= least;
            let spare = if has_command { spare - least } else { spare }.max(0);
            let more = if has_command { (spare / 4).min(self.scaled(70)) } else { spare };
            let command = if has_command { least + spare - 2 * more } else { 0 };
            let widths = [(NAME, name + more), (BY, if has_command { by + more } else { by }), (COMMAND, command)];
            for (column, width) in widths {
                if SendMessageW(self.list, LVM_GETCOLUMNWIDTH, column, 0) as i32 != width {
                    SendMessageW(self.list, LVM_SETCOLUMNWIDTH, column, width as LPARAM);
                }
            }
        }
    }

    fn current_page(&self) -> usize {
        unsafe { SendMessageW(self.tabs, TCM_GETCURSEL, 0, 0) }.max(0) as usize
    }

    fn is_by_app(&self) -> bool {
        self.listed.get() == PROCESSES
    }

    fn sort(&self) -> &Cell<(Column, bool)> {
        if self.is_by_app() { &self.sort_by_app } else { &self.sort_details }
    }

    /// Lists the same by app or by process, with what was selected still selected.
    unsafe fn list_as(&self, page: usize) {
        let chosen = self.selected_row().and_then(|r| self.row(r, |i| i.main_process())).flatten();
        self.listed.set(page);
        unsafe {
            self.fit_columns();
            self.show_sort();
            self.refresh(true);
            let count = self.rows.borrow().len();
            let holds = |&row: &usize| self.row(row, |i| i.ids.iter().any(|id| Some(*id) == chosen)) == Some(true);
            match (0..count).find(holds) {
                Some(row) => self.select_and_show(row),
                None => {
                    SendMessageW(self.list, LVM_ENSUREVISIBLE, 0, 0);
                }
            }
        }
    }

    /// Shows what belongs to the chosen tab, and hides the rest.
    unsafe fn show_page(&self, page: usize) {
        unsafe {
            if self.current_page() != page {
                SendMessageW(self.tabs, TCM_SETCURSEL, page, 0);
            }
            let show = |on: bool| if on { SW_SHOWNA } else { SW_HIDE };
            let lists = matches!(page, PROCESSES | DETAILS);
            if lists && page != self.listed.get() {
                self.list_as(page);
            }
            for control in [self.search, self.end, self.list] {
                ShowWindow(control, show(lists));
            }
            ShowWindow(self.page, show(page == PERFORMANCE));
            ShowWindow(self.startup, show(page == STARTUP));
            if page == STARTUP {
                startup::show(false);
                self.show_status();
            } else {
                // Not kept up to date behind that page.
                self.refresh(true);
            }
            // The keyboard would be left with something hidden.
            if GetFocus() != self.tabs && GetForegroundWindow() == self.window {
                SetFocus(self.first_control());
            }
        }
    }

    /// Where the keyboard goes when the window or a page is opened.
    fn first_control(&self) -> HWND {
        match self.current_page() {
            PERFORMANCE => self.page_list,
            STARTUP => self.startup_controls[0],
            _ => self.search,
        }
    }

    unsafe fn open(&self, search: Option<&str>) {
        unsafe {
            if self.rehearsing.get().is_some() {
                self.stop_rehearsing();
            }
            KillTimer(self.window, READY_TIMER);
            if search.is_some_and(|s| !s.is_empty()) {
                self.show_page(self.listed.get());
            }
            // Needed most when something else takes all there is.
            SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
            if IsWindowVisible(self.window) == 0 {
                self.worker.run(true);
                if self.current_page() == STARTUP {
                    startup::show(false);
                }
            }
            if self.offscreen {
                ShowWindow(self.window, SW_SHOWNOACTIVATE);
            } else {
                ShowWindow(self.window, if IsIconic(self.window) != 0 { SW_RESTORE } else { SW_SHOW });
                SetForegroundWindow(self.window);
                SetFocus(self.first_control());
            }
            if let Some(text) = search {
                // Asked for once more, the answer may be another.
                let again = self.query.borrow().using.clone().filter(|_| super::window_text(self.search) == text);
                // Brings about the search as if it was typed.
                SetWindowTextW(self.search, wide(text).as_ptr());
                let end = text.encode_utf16().count();
                SendMessageW(self.search, EM_SETSEL, end, end as LPARAM);
                if again.is_some() {
                    self.find_users(again);
                    self.refresh(true);
                }
            }
        }
    }

    unsafe fn close(&self) {
        unsafe {
            self.put_away();
            SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
            // But for what is kept to open it again.
            ready::let_go();
            if !self.ready.get() {
                SetTimer(self.window, READY_TIMER, READY_AFTER_MS, None);
            }
            PostMessageW(super::main_window(), super::WM_USAGE_CLOSED, 0, 0);
        }
    }

    /// Hides the window, stops watching and lets go of everything.
    unsafe fn put_away(&self) {
        unsafe {
            ShowWindow(self.window, SW_HIDE);
            self.worker.run(false);
            SetWindowTextW(self.search, wide("").as_ptr());
            *self.sample.borrow_mut() = None;
            *self.items.borrow_mut() = Vec::new();
            *self.rows.borrow_mut() = Vec::new();
            self.toggled.borrow_mut().clear();
            *self.note.borrow_mut() = None;
            self.touched.set(None);
            page::clear();
            startup::clear();
            SendMessageW(self.list, LVM_SETITEMCOUNT, 0, 0);
        }
    }

    // ---- getting ready

    /// Opens the window once where nobody sees it, so that what it takes is there when it is
    /// needed: windows, fonts, icons, memory and code. Returns when to go on, if it is not done.
    unsafe fn rehearse(&self) -> Option<u32> {
        unsafe {
            let step = self.rehearsing.get();
            if step.is_none() {
                if self.ready.get() || IsWindowVisible(self.window) != 0 {
                    return None;
                }
                REHEARSING.store(true, Relaxed);
                self.rehearsing.set(Some(0));
                self.hide_from_view(true);
                ShowWindow(self.window, SW_SHOWNOACTIVATE);
                self.worker.run(true);
                return Some(800);
            }
            match step {
                Some(0) => self.show_page(PERFORMANCE),
                Some(1) => self.show_page(DETAILS),
                // Much of that was needed only the first time, so this starts over. What is in
                // memory after the second time is what every time needs.
                Some(2) => {
                    self.show_page(PROCESSES);
                    self.put_away();
                    ready::let_go();
                    ShowWindow(self.window, SW_SHOWNOACTIVATE);
                    self.worker.run(true);
                }
                _ => {
                    self.stop_rehearsing();
                    self.ready.set(true);
                    ready::keep();
                    return None;
                }
            }
            self.rehearsing.set(step.map(|s| s + 1));
            Some(400)
        }
    }

    unsafe fn stop_rehearsing(&self) {
        unsafe {
            self.put_away();
            self.show_page(PROCESSES);
            self.hide_from_view(false);
            self.rehearsing.set(None);
            REHEARSING.store(false, Relaxed);
        }
    }

    /// Whether the window draws itself without being on the screen or the taskbar.
    unsafe fn hide_from_view(&self, hide: bool) {
        unsafe {
            let cloak: i32 = hide as i32;
            DwmSetWindowAttribute(self.window, DWMWA_CLOAK as u32, (&raw const cloak).cast(), 4);
            if !self.offscreen {
                let out_of_the_way = (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) as isize;
                let style = GetWindowLongPtrW(self.window, GWL_EXSTYLE);
                let style = if hide { style | out_of_the_way } else { style & !out_of_the_way };
                SetWindowLongPtrW(self.window, GWL_EXSTYLE, style);
            }
        }
    }

    // ---- what is listed

    unsafe fn typed(&self) {
        unsafe {
            let query = Query::parse(&super::window_text(self.search));
            let before = self.query.replace(query);
            let (using, ports) = {
                let q = self.query.borrow();
                if *q == before {
                    return;
                }
                (q.using.clone(), q.wants_ports())
            };
            if ports != before.wants_ports() {
                self.worker.want_ports(ports);
            }
            if using != before.using {
                self.toggled.borrow_mut().clear();
                self.name_command_column(using.is_some());
                self.find_users(using);
            }
            self.refresh(true);
        }
    }

    fn find_users(&self, using: Option<String>) {
        self.used.borrow_mut().clear();
        self.looked.set(0);
        *self.look_problem.borrow_mut() = None;
        self.looking.set(using.is_some());
        self.search_number.set(self.worker.find_users(using));
    }

    unsafe fn name_command_column(&self, using: bool) {
        unsafe { self.set_title(Column::Command, if using { "Uses" } else { "Command Line" }) };
    }

    unsafe fn set_title(&self, column: Column, title: &str) {
        unsafe {
            let mut title = wide(title);
            let mut c: LVCOLUMNW = std::mem::zeroed();
            c.mask = LVCF_TEXT;
            c.pszText = title.as_mut_ptr();
            SendMessageW(self.list, LVM_SETCOLUMNW, column as usize, &c as *const _ as LPARAM);
        }
    }

    unsafe fn handle(&self, event: Event) {
        unsafe {
            // Comes only once.
            if let Event::Hardware(hardware) = event {
                return page::set_hardware(*hardware);
            }
            // It may come after the window was closed.
            if IsWindowVisible(self.window) == 0 {
                return;
            }
            match event {
                Event::Hardware(_) => {}
                Event::Sample(sample) => {
                    page::update(&sample.now, sample.graphics.as_ref(), sample.tick);
                    let before = self.sample.replace(Some(*sample)).map(|s| s.disk_only);
                    let now = self.sample.borrow().as_ref().map(|s| s.disk_only);
                    if before != now {
                        // Without the service, Windows only tells about files, network and all
                        // else together.
                        self.set_title(Column::Disk, if now == Some(true) { "Disk" } else { "I/O" });
                    }
                    self.refresh(false);
                    if IsIconic(self.window) == 0 {
                        InvalidateRect(SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND, null(), 0);
                    }
                }
                Event::Found(found) => {
                    if let Some(sample) = &mut *self.sample.borrow_mut() {
                        for task in &mut sample.tasks {
                            found.add_to(task);
                        }
                    }
                    self.refresh(false);
                }
                Event::Programs(found) => {
                    let found: HashMap<String, Program> = found.into_iter().collect();
                    if let Some(sample) = &mut *self.sample.borrow_mut() {
                        for detail in sample.tasks.iter_mut().filter_map(|t| t.detail.as_mut()) {
                            if let Some(program) = found.get(&detail.path) {
                                *detail = Arc::new(detail.with(program));
                            }
                        }
                    }
                    self.refresh(false);
                }
                Event::Users { search, users, looked, done } => {
                    if search != self.search_number.get() {
                        return;
                    }
                    {
                        let mut used = self.used.borrow_mut();
                        for (pid, path) in users {
                            let paths = used.entry(pid).or_default();
                            if !paths.contains(&path) {
                                paths.push(path);
                            }
                        }
                    }
                    self.looked.set(self.looked.get().max(looked));
                    if let Some(result) = done {
                        self.looking.set(false);
                        *self.look_problem.borrow_mut() = result.err();
                    }
                    self.refresh(false);
                }
                Event::Ended(problem) => {
                    if let Some(p) = problem {
                        self.tell(p);
                    }
                }
            }
        }
    }

    /// Whether someone is about to click, so that nothing should move.
    unsafe fn is_held(&self) -> bool {
        unsafe {
            if self.menu_open.get() {
                return true;
            }
            if self.touched.get().is_none_or(|t| t.elapsed() > STILL) {
                return false;
            }
            let mut p: POINT = std::mem::zeroed();
            GetCursorPos(&mut p);
            WindowFromPoint(p) == self.list || GetFocus() == self.list
        }
    }

    /// Lists what is running now, if that can be seen. `anew` puts everything in order even if
    /// that is held.
    unsafe fn refresh(&self, anew: bool) {
        unsafe {
            if !anew && IsIconic(self.window) != 0 {
                return;
            }
            if !anew && self.current_page() == STARTUP {
                return self.show_status();
            }
            {
                let sample = self.sample.borrow();
                let Some(sample) = &*sample else { return self.show_status() };
                let (query, used) = (self.query.borrow(), self.used.borrow());
                let (sort, descending) = self.sort().get();
                let view = View {
                    query: &query,
                    ports: &sample.ports,
                    used: &used,
                    grouped: self.is_by_app(),
                    taken: (sample.now.memory.committed, sample.now.memory.used),
                    sort,
                    descending,
                };
                let mut items = view.build(&sample.tasks);
                if !anew && self.is_held() {
                    let alive: HashSet<Id> = sample.tasks.iter().map(|t| t.id).collect();
                    items = model::hold(items, &self.items.borrow(), &alive);
                }
                let selected = self.selected_key();
                drop((query, used));
                *self.items.borrow_mut() = items;
                self.arrange(selected);
            }
            self.show_status();
        }
    }

    fn is_open(&self, item: &Item) -> bool {
        // Each process uses something else, so those are shown at once.
        let usual = self.query.borrow().using.is_some();
        item.can_expand() && (self.toggled.borrow().contains(&item.key) != usual)
    }

    /// Puts the items in rows, keeping what is selected and how far the list is scrolled.
    unsafe fn arrange(&self, selected: Option<Key>) {
        unsafe {
            let mut rows = Vec::new();
            let mut at = None;
            for (i, item) in self.items.borrow().iter().enumerate() {
                if Some(&item.key) == selected.as_ref() {
                    at = Some(rows.len());
                }
                rows.push((i, None));
                if self.is_open(item) {
                    for (c, child) in item.children.iter().enumerate() {
                        if Some(&child.key) == selected.as_ref() {
                            at = Some(rows.len());
                        }
                        rows.push((i, Some(c)));
                    }
                }
            }
            let count = rows.len();
            let before = self.rows.replace(rows).len();
            if count != before {
                let flags = LVSICF_NOSCROLL | LVSICF_NOINVALIDATEALL;
                SendMessageW(self.list, LVM_SETITEMCOUNT, count, flags as LPARAM);
            }
            if self.selected_row() != at {
                self.select(at);
            }
            InvalidateRect(self.list, null(), 0);
            self.enable_end();
        }
    }

    fn row<T>(&self, row: usize, read: impl FnOnce(&Item) -> T) -> Option<T> {
        let &(item, child) = self.rows.borrow().get(row)?;
        let items = self.items.borrow();
        let item = items.get(item)?;
        Some(read(match child {
            Some(c) => item.children.get(c)?,
            None => item,
        }))
    }

    fn selected_row(&self) -> Option<usize> {
        let i = unsafe { SendMessageW(self.list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as LPARAM) };
        usize::try_from(i).ok()
    }

    fn selected_key(&self) -> Option<Key> {
        self.row(self.selected_row()?, |i| i.key.clone())
    }

    unsafe fn select(&self, row: Option<usize>) {
        unsafe {
            let mut item: LVITEMW = std::mem::zeroed();
            item.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
            SendMessageW(self.list, LVM_SETITEMSTATE, usize::MAX, &item as *const _ as LPARAM);
            if let Some(row) = row {
                item.state = LVIS_SELECTED | LVIS_FOCUSED;
                SendMessageW(self.list, LVM_SETITEMSTATE, row, &item as *const _ as LPARAM);
            }
        }
    }

    unsafe fn select_and_show(&self, row: usize) {
        unsafe {
            self.select(Some(row));
            SendMessageW(self.list, LVM_ENSUREVISIBLE, row, 0);
        }
    }

    unsafe fn enable_end(&self) {
        let can = self.selected_row().and_then(|r| self.row(r, |i| !i.ended && !i.ids.is_empty())).unwrap_or(false);
        unsafe {
            if (IsWindowEnabled(self.end) != 0) != can {
                // The keyboard would be left with a button that takes no keys.
                if !can && GetFocus() == self.end {
                    SetFocus(self.list);
                }
                EnableWindow(self.end, can as i32);
            }
        }
    }

    unsafe fn toggle(&self, row: usize) {
        let Some(&(index, None)) = self.rows.borrow().get(row) else { return };
        let Some(key) = self.items.borrow().get(index).filter(|i| i.can_expand()).map(|i| i.key.clone()) else {
            return;
        };
        {
            let mut toggled = self.toggled.borrow_mut();
            if !toggled.remove(&key) {
                toggled.insert(key.clone());
            }
        }
        unsafe { self.arrange(Some(key)) };
    }

    unsafe fn sort_by(&self, column: Column) {
        let (now, descending) = self.sort().get();
        self.sort().set((column, if column == now { !descending } else { column.starts_descending() }));
        unsafe {
            self.show_sort();
            self.refresh(true);
            SendMessageW(self.list, LVM_ENSUREVISIBLE, 0, 0);
        }
    }

    unsafe fn show_sort(&self) {
        unsafe {
            let header = SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND;
            let (sort, descending) = self.sort().get();
            for (i, column) in Column::ALL.iter().enumerate() {
                let mut item: HDITEMW = std::mem::zeroed();
                item.mask = HDI_FORMAT;
                SendMessageW(header, HDM_GETITEMW, i, &mut item as *mut _ as LPARAM);
                item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
                if *column == sort {
                    item.fmt |= if descending { HDF_SORTDOWN } else { HDF_SORTUP };
                }
                SendMessageW(header, HDM_SETITEMW, i, &item as *const _ as LPARAM);
            }
        }
    }

    // ---- showing it

    fn cell(&self, row: usize, column: Column) -> String {
        self.row(row, |i| match column {
            Column::Name => {
                let mut name = i.name.clone();
                if i.can_expand() {
                    name += &format!(" ({})", i.children.iter().filter(|c| !c.ended).count());
                }
                if i.ended {
                    name += " (ended)";
                } else if i.hung {
                    name += " (not responding)";
                }
                name
            }
            // An app has as many as it has processes.
            Column::Pid if i.can_expand() => String::new(),
            Column::Pid => i.ids.first().map_or(String::new(), |id| id.pid.to_string()),
            _ if i.ended => String::new(),
            Column::Memory => human(i.memory),
            Column::InRam => human(i.in_ram),
            _ if i.key == Key::Rest => String::new(),
            Column::Cpu => percent(i.cpu),
            Column::Disk => rate(i.disk),
            Column::Gpu => percent(i.gpu),
            Column::Started => date(unix(i.started)),
            Column::By => i.by.clone(),
            Column::Command if i.can_expand() && self.query.borrow().using.is_some() => String::new(),
            Column::Command => i.command.clone(),
        })
        .unwrap_or_default()
    }

    /// Everything a column adds up to, for above its name.
    fn total(&self, column: usize) -> Option<String> {
        let sample = self.sample.borrow();
        let sample = sample.as_ref()?;
        let (now, whole) = (&sample.now, |n: f64| format!("{n:.0} %"));
        match Column::ALL.get(column)? {
            Column::Cpu => Some(whole(now.cpu)),
            Column::Memory => Some(human(now.memory.committed)),
            Column::InRam => Some(human(now.memory.used)),
            Column::Disk => Some(rate(sample.tasks.iter().map(|t| t.disk).sum())),
            // Of the busiest card.
            Column::Gpu => {
                let gpus = &sample.graphics.as_ref()?.gpus;
                gpus.iter().map(|g| g.usage()).reduce(f64::max).map(whole)
            }
            _ => None,
        }
    }

    /// How much of what matters a number is, 0 to 1.
    fn heat(&self, row: usize, column: Column) -> f64 {
        let (memory, ram) = self.sample.borrow().as_ref().map_or((1, 1), |s| {
            let m = &s.now.memory;
            (m.commit_limit.max(1), m.total.max(1))
        });
        self.row(row, |i| match column {
            Column::Cpu => i.cpu / 25.0,
            Column::Memory => i.memory as f64 / memory as f64 * 8.0,
            Column::InRam => i.in_ram as f64 / ram as f64 * 8.0,
            Column::Disk => i.disk as f64 / 50e6,
            Column::Gpu => i.gpu / 50.0,
            _ => 0.0,
        })
        .unwrap_or(0.0)
        .clamp(0.0, 1.0)
    }

    unsafe fn cell_rect(&self, row: usize, column: usize) -> RECT {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            (r.left, r.top) = (LVIR_BOUNDS as i32, column as i32);
            SendMessageW(self.list, LVM_GETSUBITEMRECT, row, &mut r as *mut _ as LPARAM);
            if column == 0 {
                // For the first column that is the whole row.
                r.right = r.left + SendMessageW(self.list, LVM_GETCOLUMNWIDTH, 0, 0) as i32;
            }
            r
        }
    }

    unsafe fn draw(&self, dc: HDC, row: usize, column: usize) -> bool {
        unsafe {
            let Some(&(_, child)) = self.rows.borrow().get(row) else { return false };
            let Some(&kind) = Column::ALL.get(column) else { return false };
            let Some((ended, hung, icon, expands, open)) =
                self.row(row, |i| (i.ended, i.hung, i.icon, i.can_expand(), self.is_open(i)))
            else {
                return false;
            };
            let p = super::theme::palette();
            let mut r = self.cell_rect(row, column);
            if r.right <= r.left {
                return true;
            }
            let saved = SaveDC(dc);
            IntersectClipRect(dc, r.left, r.top, r.right, r.bottom);
            SelectObject(dc, self.font.get());
            SetBkMode(dc, TRANSPARENT as i32);
            let text = self.cell(row, kind);
            let heat = self.heat(row, kind);
            let selected = self.selected_row() == Some(row);
            if heat > 0.02 && !ended && !selected {
                // Orange shows on both light and dark, with the text as it is.
                let hot = if super::theme::is_dark() { 0x0012_5AAA } else { 0x0040_A5FF };
                let brush = CreateSolidBrush(blend(p.window, hot, 0.05 + 0.8 * heat));
                FillRect(dc, &RECT { bottom: r.bottom - 1, ..r }, brush);
                DeleteObject(brush);
            }
            let quiet = ended || matches!(text.as_str(), "0" | "0 %" | starter::ENDED);
            let red = if super::theme::is_dark() { 0x006E_6EFF } else { 0x0020_20C0 };
            SetTextColor(
                dc,
                if quiet {
                    p.gray
                } else if hung && kind == Column::Name {
                    red
                } else {
                    look::row_text(self.list, row)
                },
            );
            let edge = self.scaled(6);
            let indent = self.scaled(16);
            let mut align = DT_LEFT;
            if kind == Column::Name {
                r.left += self.scaled(3) + if child.is_some() { indent } else { 0 };
                if expands {
                    let glyph = RECT { right: r.left + indent, ..r };
                    let theme = self.theme.get();
                    if theme == 0 {
                        let mark = wide(if open { "\u{25BE}" } else { "\u{25B8}" });
                        let mut g = glyph;
                        DrawTextW(dc, mark.as_ptr(), -1, &mut g, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    } else {
                        let state = if open { GLPS_OPENED } else { GLPS_CLOSED };
                        DrawThemeBackground(theme, dc, TVP_GLYPH, state, &glyph, null());
                    }
                }
                // Nothing opens up where every process is by itself.
                if self.is_by_app() {
                    r.left += indent;
                }
                let images = SendMessageW(self.list, LVM_GETIMAGELIST, LVSIL_SMALL as usize, 0) as HIMAGELIST;
                let (mut w, mut h) = (0, 0);
                ImageList_GetIconSize(images, &mut w, &mut h);
                if icon >= 0 {
                    ImageList_Draw(images, icon, dc, r.left, r.top + (r.bottom - r.top - h) / 2, ILD_TRANSPARENT);
                }
                r.left += w + self.scaled(4);
            } else {
                r.left += edge;
                if COLUMNS[column].1 == LVCFMT_RIGHT {
                    align = DT_RIGHT;
                }
            }
            r.right -= edge;
            let flags = align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
            DrawTextW(dc, wide(&text).as_ptr(), -1, &mut r, flags);
            RestoreDC(dc, saved);
            true
        }
    }

    unsafe fn show_status(&self) {
        unsafe {
            let set = |part: usize, text: &str| {
                SendMessageW(self.status, SB_SETTEXTW, part, wide(text).as_ptr() as LPARAM);
            };
            if self.note.borrow().as_ref().is_some_and(|(at, _)| at.elapsed() > NOTE) {
                *self.note.borrow_mut() = None;
            }
            let count: usize = self.items.borrow().iter().map(|i| i.children.iter().filter(|c| !c.ended).count()).sum();
            let query = self.query.borrow();
            let left = if let Some((_, note)) = &*self.note.borrow() {
                note.clone()
            } else if self.current_page() == STARTUP {
                startup::status()
            } else if let Some(problem) = &query.problem {
                problem.clone()
            } else if let Some(path) = &query.using {
                if let Some(problem) = &*self.look_problem.borrow() {
                    problem.clone()
                } else if self.looking.get() {
                    let looked = match self.looked.get() {
                        0 => String::new(),
                        n => format!(", {} looked at", plural(n, "file")),
                    };
                    format!("{} so far{looked}...", plural(count, "process"))
                } else if count == 0 {
                    format!("Nothing uses {path}")
                } else {
                    format!("{} use{} {path}", plural(count, "process"), if count == 1 { "s" } else { "" })
                }
            } else if let Some(frees) = self.selected_row().and_then(|r| self.row(r, frees)).flatten() {
                frees
            } else {
                let apps = self.items.borrow().iter().filter(|i| !i.ended && i.key != Key::Rest).count();
                let processes = plural(count, "process");
                if self.is_by_app() { format!("{}, {processes}", plural(apps, "app")) } else { processes }
            };
            set(0, &left);
            if let Some(s) = &*self.sample.borrow() {
                let disk: u64 = s.tasks.iter().map(|t| t.disk).sum();
                let m = &s.now.memory;
                let share = |part: u64, all: u64| part as f64 / all.max(1) as f64 * 100.0;
                set(
                    1,
                    &format!(
                        "CPU {:.0} %    RAM {:.0} % of {}    With page file {:.0} % of {}    {} {}",
                        s.now.cpu,
                        share(m.used, m.total),
                        human(m.total),
                        share(m.committed, m.commit_limit),
                        human(m.commit_limit),
                        if s.disk_only { "Disk" } else { "I/O" },
                        rate(disk),
                    ),
                );
            }
        }
    }

    /// Says something in the status bar for a while.
    unsafe fn tell(&self, note: String) {
        *self.note.borrow_mut() = Some((Instant::now(), note));
        unsafe { self.show_status() };
    }

    unsafe fn ask(&self, text: &str, icon: u32) -> bool {
        self.menu_open.set(true);
        let flags = MB_YESNO | MB_DEFBUTTON2 | icon;
        let title = wide("Task Manager - issai");
        let yes = unsafe { MessageBoxW(self.window, wide(text).as_ptr(), title.as_ptr(), flags) } == IDYES;
        self.menu_open.set(false);
        yes
    }

    // ---- doing something about it

    unsafe fn end_selected(&self) {
        let Some(Some((ids, name, services, apart))) = self.selected_row().map(|r| {
            self.row(r, |i| (!i.ended).then(|| (i.ids.clone(), i.name.clone(), i.services, i.apart))).flatten()
        }) else {
            return;
        };
        unsafe {
            if ids.is_empty() {
                return;
            }
            if stops_windows(&ids) {
                return self.tell(format!("{name} is part of Windows, which stops without it"));
            }
            let count = plural(ids.len(), "process");
            if services
                && !self.ask(
                    &format!(
                        "End {name} ({count})?\n\nIt runs services in the background, which other programs may need \
                         until they are started again."
                    ),
                    MB_ICONWARNING,
                )
            {
                return;
            }
            if apart
                && !services
                && !self.ask(
                    &format!(
                        "End all of {name} ({count})?\n\nThey were started separately, so they may belong to \
                         different things. To end only one, open the group with the arrow in front of it."
                    ),
                    MB_ICONWARNING,
                )
            {
                return;
            }
            self.worker.end(ids, name);
        }
    }

    unsafe fn switch_to(&self) -> bool {
        let window = self.selected_row().and_then(|r| self.row(r, |i| i.window)).unwrap_or(0) as HWND;
        unsafe {
            if window.is_null() || IsWindow(window) == 0 {
                return false;
            }
            if IsIconic(window) != 0 {
                ShowWindowAsync(window, SW_RESTORE);
            }
            SetForegroundWindow(window);
            true
        }
    }

    unsafe fn command(&self, id: u16) {
        unsafe {
            if id == CMD_END {
                return self.end_selected();
            }
            if id == CMD_SWITCH {
                self.switch_to();
                return;
            }
            let Some((path, command)) =
                self.selected_row().and_then(|r| self.row(r, |i| (i.path.clone(), i.command.clone())))
            else {
                return;
            };
            match id {
                CMD_SHOW => super::browse_to(&path),
                CMD_COPY_PATH => copy(self.window, path.encode_utf16().collect()),
                CMD_COPY_COMMAND => copy(self.window, command.encode_utf16().collect()),
                CMD_PROPERTIES => shell(self.window, &wide(&path), wide("properties").as_ptr()),
                _ => {}
            }
        }
    }

    unsafe fn context_menu(&self, mut x: i32, mut y: i32) {
        unsafe {
            let Some(row) = self.selected_row() else { return };
            let mut p = POINT { x, y };
            if (x, y) == (-1, -1) {
                let r = self.cell_rect(row, 0);
                p = POINT { x: r.left + self.scaled(20), y: r.bottom };
                ClientToScreen(self.list, &mut p);
                (x, y) = (p.x, p.y);
            } else {
                // Not for a click on the header or below the last row.
                let mut hit: LVHITTESTINFO = std::mem::zeroed();
                ScreenToClient(self.list, &mut p);
                hit.pt = p;
                let mut header: RECT = std::mem::zeroed();
                GetClientRect(SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND, &mut header);
                if p.y < header.bottom || SendMessageW(self.list, LVM_HITTEST, 0, &mut hit as *mut _ as LPARAM) < 0 {
                    return;
                }
            }
            let Some((can_end, window, has_path, has_command)) = self.row(row, |i| {
                (!i.ended && !i.ids.is_empty(), i.window != 0, !i.path.is_empty(), !i.command.is_empty())
            }) else {
                return;
            };
            let using = self.query.borrow().using.is_some();
            let menu = popup(&[
                (CMD_END, "&End Task\tDel"),
                (CMD_SWITCH, "&Switch To"),
                (0, ""),
                (CMD_SHOW, "Show in File &Browser"),
                (CMD_COPY_PATH, "Copy Full &Path"),
                (CMD_COPY_COMMAND, if using { "&Copy What It Uses" } else { "&Copy Command Line" }),
                (0, ""),
                (CMD_PROPERTIES, "P&roperties"),
            ]);
            for (id, on) in [
                (CMD_END, can_end),
                (CMD_SWITCH, window),
                (CMD_SHOW, has_path),
                (CMD_COPY_PATH, has_path),
                (CMD_COPY_COMMAND, has_command),
                (CMD_PROPERTIES, has_path),
            ] {
                if !on {
                    EnableMenuItem(menu, id as u32, MF_BYCOMMAND | MF_GRAYED);
                }
            }
            self.menu_open.set(true);
            let id = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, self.window, null());
            self.menu_open.set(false);
            DestroyMenu(menu);
            if id != 0 {
                self.command(id as u16);
            }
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
                        let column = Column::ALL.get(item.iSubItem as usize).copied().unwrap_or(Column::Name);
                        let text: Vec<u16> = self.cell(item.iItem as usize, column).encode_utf16().collect();
                        let n = text.len().min(item.cchTextMax as usize - 1);
                        std::ptr::copy_nonoverlapping(text.as_ptr(), item.pszText, n);
                        *item.pszText.add(n) = 0;
                    }
                    if item.mask & LVIF_IMAGE != 0 {
                        item.iImage = -1;
                    }
                    Some(0)
                }
                NM_CUSTOMDRAW => {
                    let draw = &mut *(header as *mut NMLVCUSTOMDRAW);
                    const BEFORE_SUBITEM: u32 = CDDS_SUBITEM | CDDS_ITEMPREPAINT;
                    let result = match draw.nmcd.dwDrawStage {
                        CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW,
                        CDDS_ITEMPREPAINT => CDRF_NOTIFYSUBITEMDRAW | look::behind_row(draw),
                        BEFORE_SUBITEM if self.draw(draw.nmcd.hdc, draw.nmcd.dwItemSpec, draw.iSubItem as usize) => {
                            CDRF_SKIPDEFAULT
                        }
                        _ => CDRF_DODEFAULT,
                    };
                    Some(result as LRESULT)
                }
                NM_CLICK => {
                    let a = &*(header as *const NMITEMACTIVATE);
                    if a.iItem >= 0 && a.iSubItem == 0 {
                        let row = a.iItem as usize;
                        let left = self.cell_rect(row, 0).left + self.scaled(3);
                        if (left..left + self.scaled(16)).contains(&a.ptAction.x) {
                            self.toggle(row);
                        }
                    }
                    None
                }
                NM_DBLCLK => {
                    self.activate();
                    None
                }
                LVN_ITEMCHANGED => {
                    self.enable_end();
                    self.show_status();
                    None
                }
                LVN_COLUMNCLICK => {
                    let column = (*(header as *const NMLISTVIEW)).iSubItem as usize;
                    if let Some(&c) = Column::ALL.get(column) {
                        self.sort_by(c);
                    }
                    None
                }
                _ => None,
            }
        }
    }

    /// Opens an app up, or goes to the window of one that is a single process.
    unsafe fn activate(&self) {
        unsafe {
            let Some(row) = self.selected_row() else { return };
            if self.row(row, |i| i.can_expand()) == Some(true) {
                self.toggle(row);
            } else {
                self.switch_to();
            }
        }
    }

    /// Keys in the list. Returns whether used.
    unsafe fn list_key(&self, key: u16) -> bool {
        unsafe {
            self.touched.set(Some(Instant::now()));
            let row = self.selected_row();
            let state = row.and_then(|r| self.row(r, |i| (i.can_expand(), self.is_open(i))));
            match key {
                VK_DELETE => self.end_selected(),
                VK_RETURN => self.activate(),
                VK_ESCAPE => {
                    SetFocus(self.search);
                }
                VK_RIGHT if matches!(state, Some((true, false))) => self.toggle(row.unwrap_or(0)),
                VK_LEFT if matches!(state, Some((_, true))) => self.toggle(row.unwrap_or(0)),
                VK_LEFT => {
                    // From a process to its app.
                    let Some(row) = row else { return false };
                    let at = self.rows.borrow()[..=row].iter().rposition(|r| r.1.is_none());
                    match at.filter(|&a| a != row) {
                        Some(a) => self.select_and_show(a),
                        None => return false,
                    }
                }
                VK_UP if row == Some(0) => {
                    SetFocus(self.search);
                }
                _ => return false,
            }
            true
        }
    }

    unsafe fn next_control(&self, from: HWND) {
        unsafe {
            let mut order = vec![self.places, self.tabs, self.search, self.end, self.list, self.page_list];
            order.extend(self.startup_controls);
            let at = order.iter().position(|&c| c == from).unwrap_or(0);
            let step = if GetKeyState(VK_SHIFT as i32) < 0 { order.len() - 1 } else { 1 };
            let mut next = (at + step) % order.len();
            while IsWindowEnabled(order[next]) == 0 || IsWindowVisible(order[next]) == 0 {
                next = (next + step) % order.len();
            }
            SetFocus(order[next]);
        }
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if let Some(r) = super::theme::control_color(window, message, wparam) {
            return r;
        }
        if message == WM_SETTINGCHANGE {
            super::theme::setting_changed(lparam);
        }
        match message {
            WM_TASKS => {
                let event = Box::from_raw(lparam as *mut Event);
                with_tasks(|t| t.handle(*event));
                return 0;
            }
            WM_OPEN => {
                let search = (lparam != 0).then(|| Box::from_raw(lparam as *mut String));
                with_tasks(|t| t.open(search.as_deref().map(String::as_str)));
                return 0;
            }
            // Another copy of this program was started to open this.
            WM_COPYDATA if (*(lparam as *const COPYDATASTRUCT)).dwData == super::COPY_TASKS => {
                let text = super::copied_text(&*(lparam as *const COPYDATASTRUCT));
                with_tasks(|t| t.open(Some(text.as_str()).filter(|t| !t.is_empty())));
                return 1;
            }
            WM_TIMER if wparam == READY_TIMER => {
                KillTimer(window, READY_TIMER);
                if let Some(Some(ms)) = with_tasks(|t| t.rehearse()) {
                    SetTimer(window, READY_TIMER, ms, None);
                }
                return 0;
            }
            WM_THEME => {
                super::theme::refresh();
                return 0;
            }
            WM_SHOOT => {
                super::shoot(window, *(lparam as *const &str));
                return 0;
            }
            WM_ERASEBKGND => {
                if let Some(below) = with_tasks(|t| look::bar(window, t.font.get()).below) {
                    return look::erase(window, wparam, below);
                }
            }
            WM_SIZE => {
                with_tasks(|t| t.layout());
                return 0;
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(lparam as *mut MINMAXINFO);
                let dpi = GetDpiForWindow(window).max(96) as i32;
                info.ptMinTrackSize = POINT { x: 640 * dpi / 96, y: 420 * dpi / 96 };
                return 0;
            }
            WM_DPICHANGED => {
                with_tasks(|t| {
                    t.dpi.set((wparam & 0xFFFF) as u32);
                    let r = &*(lparam as *const RECT);
                    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
                    SetWindowPos(window, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
                    t.apply_dpi();
                });
                return 0;
            }
            WM_COMMAND => {
                let (id, code) = (wparam as u16, (wparam >> 16) as u32);
                with_tasks(|t| match (id, code) {
                    (ID_SEARCH, EN_CHANGE) => t.typed(),
                    (ID_END, BN_CLICKED) => t.end_selected(),
                    (look::ID_PLACES, BN_CLICKED) => {
                        t.menu_open.set(true);
                        look::places_menu(window);
                        t.menu_open.set(false);
                    }
                    _ => {}
                });
                return 0;
            }
            WM_NOTIFY => {
                let header = &*(lparam as *const NMHDR);
                if header.idFrom == ID_TABS as usize && header.code == TCN_SELCHANGE {
                    with_tasks(|t| t.show_page(t.current_page()));
                    return 0;
                }
                if let Some(Some(result)) = with_tasks(|t| t.notify(lparam as *const NMHDR)) {
                    return result;
                }
            }
            WM_CONTEXTMENU => {
                with_tasks(|t| {
                    if wparam as HWND == t.list {
                        t.context_menu(lparam as i16 as i32, (lparam >> 16) as i16 as i32);
                    }
                });
                return 0;
            }
            WM_SETFOCUS => {
                with_tasks(|t| SetFocus(t.first_control()));
                return 0;
            }
            WM_CLOSE => {
                with_tasks(|t| t.close());
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

/// For keys that work wherever the keyboard is. Returns whether used.
unsafe fn common_key(control: HWND, key: u16) -> bool {
    unsafe {
        let control_down = GetKeyState(VK_CONTROL as i32) < 0;
        match key {
            VK_TAB if control_down => with_tasks(|t| {
                const COUNT: usize = STARTUP + 1;
                let step = if GetKeyState(VK_SHIFT as i32) < 0 { COUNT - 1 } else { 1 };
                t.show_page((t.current_page() + step) % COUNT);
            }),
            VK_TAB => with_tasks(|t| t.next_control(control)),
            k if (k == b'F' as u16 && control_down) || k == VK_F3 => with_tasks(|t| {
                if t.current_page() == STARTUP {
                    return startup::search();
                }
                t.show_page(t.listed.get());
                SetFocus(t.search);
                SendMessageW(t.search, EM_SETSEL, 0, -1);
            }),
            k if k == b'W' as u16 && control_down => with_tasks(|t| t.close()),
            _ => return false,
        };
        true
    }
}

/// The same for the tabs and the Performance page, where Escape is for nothing else. Returns
/// whether used.
unsafe fn page_key(control: HWND, key: u16) -> bool {
    unsafe {
        if common_key(control, key) {
            return true;
        }
        if key == VK_ESCAPE {
            with_tasks(|t| {
                if t.current_page() == PERFORMANCE {
                    t.close()
                } else {
                    SetFocus(t.first_control());
                }
            });
            return true;
        }
        false
    }
}

/// The characters of keys handled as they were pressed, which would beep.
fn is_handled_char(c: WPARAM) -> bool {
    // Tab, Ctrl+F, Ctrl+W, Enter and Escape.
    [0x09, 0x06, 0x17, 0x0D, 0x1B].contains(&c)
}

/// For the keys. How the tabs look is the same as everywhere.
unsafe extern "system" fn tabs_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match message {
            WM_KEYDOWN if page_key(window, wparam as u16) => 0,
            WM_CHAR if is_handled_char(wparam) => 0,
            _ => DefSubclassProc(window, message, wparam, lparam),
        }
    }
}

unsafe extern "system" fn search_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match message {
            WM_KEYDOWN => {
                let key = wparam as u16;
                if common_key(window, key) {
                    return 0;
                }
                match key {
                    VK_DOWN | VK_RETURN => {
                        with_tasks(|t| {
                            if !t.rows.borrow().is_empty() {
                                if t.selected_row().is_none() || key == VK_RETURN {
                                    t.select_and_show(0);
                                }
                                t.touched.set(Some(Instant::now()));
                                SetFocus(t.list);
                            }
                        });
                        return 0;
                    }
                    VK_ESCAPE => {
                        with_tasks(|t| {
                            if GetWindowTextLengthW(window) > 0 {
                                SetWindowTextW(window, wide("").as_ptr());
                            } else {
                                t.close();
                            }
                        });
                        return 0;
                    }
                    VK_BACK if GetKeyState(VK_CONTROL as i32) < 0 => {
                        super::delete_word(window);
                        return 0;
                    }
                    _ => {}
                }
            }
            // 0x7F comes with Ctrl+Backspace.
            WM_CHAR if is_handled_char(wparam) || wparam == 0x7F => return 0,
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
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
        if message == WM_KEYDOWN {
            if common_key(window, wparam as u16) {
                return 0;
            }
            if wparam as u16 == VK_RETURN {
                SendMessageW(window, BM_CLICK, 0, 0);
                return 0;
            }
            if wparam as u16 == VK_ESCAPE {
                with_tasks(|t| SetFocus(t.search));
                return 0;
            }
        }
        DefSubclassProc(window, message, wparam, lparam)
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
        match message {
            // Also sent when nothing moved but what is under the mouse.
            WM_MOUSEMOVE => {
                with_tasks(|t| {
                    if t.last_mouse.replace(lparam) != lparam {
                        t.touched.set(Some(Instant::now()));
                    }
                });
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MOUSEWHEEL | WM_VSCROLL => {
                with_tasks(|t| t.touched.set(Some(Instant::now())));
            }
            WM_KEYDOWN => {
                let key = wparam as u16;
                if common_key(window, key) || with_tasks(|t| t.list_key(key)) == Some(true) {
                    return 0;
                }
            }
            WM_CHAR => {
                // Typing goes to the search box, from wherever.
                if wparam > 0x20 && wparam != 0x7F {
                    with_tasks(|t| {
                        SetFocus(t.search);
                        SendMessageW(t.search, WM_CHAR, wparam, lparam);
                    });
                }
                return 0;
            }
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_numbers() {
        assert_eq!([0.0, 0.04, 0.06, 12.34, 100.0].map(percent), ["0 %", "0 %", "0.1 %", "12.3 %", "100.0 %"]);
        assert_eq!(unix(133_444_736_000_000_000), 1_700_000_000);
        assert_eq!(unix(0), 0);
        assert_eq!(
            [plural(1, "process"), plural(2, "process"), plural(0, "app")],
            ["1 process", "2 processes", "0 apps"]
        );
        assert_eq!(blend(0x0000_0000, 0x0064_C8FF, 0.5), 0x0032_6480);
        assert_eq!(blend(0x00FF_FFFF, 0, 0.0), 0x00FF_FFFF);
    }
}
