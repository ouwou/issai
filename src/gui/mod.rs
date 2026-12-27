//! The search window.
//!
//! Win32 calls can re-enter the window procedure, so state lives in cells and no borrow is ever
//! held across a call that sends messages.

mod bars;
mod bookmarks;
mod browse;
mod changes;
pub mod config;
mod draw;
mod explorer;
mod highlight;
pub mod integrate;
mod launch;
mod look;
mod modal;
mod options;
mod pin;
pub mod replace;
mod syntax;
mod tasks;
pub(crate) mod text;
pub mod theme;
pub mod tray;
mod treemap;
mod updates;
mod usage;
mod winkeys;
mod worker;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Ole::{CF_UNICODETEXT, OleFlushClipboard, OleInitialize, OleUninitialize};
use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, HIGH_PRIORITY_CLASS, SetPriorityClass};
use windows_sys::Win32::UI::Accessibility::HWINEVENTHOOK;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::pipe::{MAX_FOLLOWED, PIPE};
use crate::query::Query;
use crate::results::{Row, Sort};
use crate::space::human;
use bookmarks::{Bookmark, FILTERS};
use config::Config;
use highlight::{Fonts, Line};
use options::Choices;
use text::{Formats, date, extension, file_name, folder_of, full_path, to_wide, word_start};
use worker::{Event, PAGE, Place, Request, Worker};

/// Also the window class.
pub const TITLE: &str = "issai";
const WM_EVENT: u32 = WM_APP + 1;
/// A column was fitted to its contents by the list, which does not know about bold text.
const WM_FITTED: u32 = WM_APP + 5;
/// A new name was typed.
const WM_RENAME: u32 = WM_APP + 6;
/// Sent by a second instance.
const WM_SHOW: u32 = WM_APP + 3;
/// Sent by the installer: really exit.
pub const WM_EXIT: u32 = WM_APP + 4;
/// The Disk Usage window was closed.
const WM_USAGE_CLOSED: u32 = WM_APP + 7;
/// Opens a folder window, with the boxed path of a file or folder in `lparam`.
const WM_BROWSE_TO: u32 = WM_APP + 9;
/// Explorer went down with issai's folder sizes in it.
const WM_EXPLORER_CRASHED: u32 = WM_APP + 10;
/// The same with issai's entry on screen.
const WM_ENTRY_CRASHED: u32 = WM_APP + 11;
/// Other rows are selected, which the status bar tells of once that has settled.
const WM_SELECTED: u32 = WM_APP + 12;
const HOTKEY: i32 = 1;
const EXPLORER_HOTKEY: i32 = 3;
const TIMER: usize = 1;
/// How often to look for changes while the window is visible.
const TICK_MS: u32 = 500;
/// How often to look for changes behind other windows.
const BEHIND: Duration = Duration::from_secs(2);
const SHOT_TIMER: usize = 2;
const SHOT_DELAY_MS: u32 = 1500;
/// Keeps repeating the search below this fraction of the time, if the window is in front or not.
const REFRESH_COST: [u32; 2] = [15, 50];
/// Longest search, so that it fits into a request.
const MAX_TEXT: usize = 4000;
/// How long to wait for the service if it does not answer.
const RETRY: Duration = Duration::from_secs(2);
/// Most selected rows that are followed when others appear. With more, the view stands still.
const FOLLOWED: usize = MAX_FOLLOWED - 2;
const MAX_PAGES: usize = 64;

const NAME: i32 = 0;
const PATH: i32 = 1;
const SIZE: i32 = 2;
const MODIFIED: i32 = 3;
/// Title, alignment.
const COLUMNS: [(&str, i32); 4] =
    [("Name", LVCFMT_LEFT), ("Path", LVCFMT_LEFT), ("Size", LVCFMT_RIGHT), ("Date Modified", LVCFMT_LEFT)];

const ID_OPEN: u16 = 100;
const ID_OPEN_FOLDER: u16 = 101;
const ID_COPY_NAME: u16 = 102;
const ID_COPY_PATH: u16 = 103;
const ID_PROPERTIES: u16 = 104;
const ID_EXIT: u16 = 105;
const ID_FOCUS: u16 = 106;
const ID_REFRESH: u16 = 107;
const ID_SYNTAX: u16 = 108;
const ID_OPTIONS: u16 = 109;
const ID_SORT_NAME: u16 = 110;
const ID_SORT_SIZE: u16 = 111;
const ID_SORT_MODIFIED: u16 = 112;
const ID_SHOW: u16 = 113;
const ID_SORT_PATH: u16 = 114;
const ID_ADD_BOOKMARK: u16 = 115;
const ID_ORGANIZE: u16 = 116;
const ID_SELECT_ALL: u16 = 117;
const ID_COPY_FILES: u16 = 118;
const ID_DELETE: u16 = 119;
const ID_RENAME: u16 = 120;
const ID_USAGE: u16 = 121;
const ID_SHOW_USAGE: u16 = 122;
const ID_BROWSE: u16 = 123;
const ID_SHOW_BROWSE: u16 = 124;
const ID_TASKS: u16 = 125;
const ID_USERS: u16 = 126;
const ID_UPDATE: u16 = 127;
const ID_WINDOWS_TASKS: u16 = 128;
const ID_CHANGES: u16 = 129;
const ID_MENU_BAR: u16 = 130;
const ID_MORE: u16 = 131;
const ID_FILTERS: u16 = 132;
const ID_NOTICE: u16 = 133;
const ID_PIN: u16 = 134;
const ID_CUT_FILES: u16 = 135;
/// Sent by a second instance in `COPYDATASTRUCT`: with a folder to open, or for the Task Manager.
const COPY_BROWSE: usize = 0x6272;
const COPY_TASKS: usize = 0x746D;
const COPY_SEARCH: usize = 0x7365;
const COPY_USAGE: usize = 0x7573;
const COPY_CHANGES: usize = 0x6368;
const COPY_USING: usize = 0x7569;
/// Something to search for, as it would be typed.
const COPY_FIND: usize = 0x6669;
const ID_FILTER: u16 = 300;
const ID_BOOKMARK: u16 = 400;
/// Most files that actions apply to at once.
const MAX_SELECTED: usize = 10_000;
const MAX_IN_MENU: usize = 1000;
/// Opening more than this many asks first.
const MANY: usize = 10;
const ID_EDIT: u16 = 200;
const ID_LIST: u16 = 201;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

struct App {
    window: Cell<HWND>,
    edit: Cell<HWND>,
    list: Cell<HWND>,
    status: Cell<HWND>,
    places: Cell<HWND>,
    /// What kinds of files to look for, and the menus.
    filters: Cell<HWND>,
    more: Cell<HWND>,
    notice: Cell<HWND>,
    /// What the status bar says of the results.
    found: RefCell<String>,
    selected_soon: Cell<bool>,
    /// Files to be moved when pasted, for as long as the clipboard has this number.
    cut: RefCell<HashSet<Vec<u16>>>,
    cut_sequence: Cell<u32>,
    /// The list had the focus when the user last left.
    left_list: Cell<bool>,
    font: Cell<HFONT>,
    bold: Cell<HFONT>,
    dpi: Cell<u32>,
    worker: Worker,
    formats: Formats,
    request: RefCell<Request>,
    /// Id of the latest search asked for, and of the one on screen.
    asked: Cell<u64>,
    shown: Cell<u64>,
    /// The latest search repeats the one before it, so the view should stay where it is.
    is_refresh: Cell<bool>,
    count: Cell<usize>,
    /// What the rows on screen were found with, to show what matched.
    query: RefCell<Query>,
    pages: RefCell<HashMap<usize, Vec<Row>>>,
    pending: RefCell<HashSet<usize>>,
    /// The file being renamed: folder, name, and the new name once it was typed.
    renaming: RefCell<Option<(Vec<u8>, Vec<u8>, Vec<u16>)>>,
    icons: RefCell<HashMap<String, i32>>,
    next_check: Cell<Instant>,
    minimized: Cell<bool>,
    failed: Cell<bool>,
    config: RefCell<Config>,
    /// Index into `FILTERS`.
    filter: Cell<usize>,
    bookmarks: RefCell<Vec<Bookmark>>,
    /// A newer version that the user was told of.
    update: RefCell<Option<crate::update::Release>>,
    /// It is being installed.
    updating: Cell<bool>,
    menu_bar: HMENU,
    search_menu: Cell<HMENU>,
    bookmarks_menu: Cell<HMENU>,
    /// Started for development: leaves no traces and does not take over keys.
    dev: bool,
    offscreen: bool,
    shot: Option<String>,
    pipe: String,
}

thread_local! {
    static APP: OnceCell<App> = const { OnceCell::new() };
}

/// The main window, for other threads, which cannot get at the rest.
static MAIN: AtomicIsize = AtomicIsize::new(0);

fn main_window() -> HWND {
    MAIN.load(Ordering::Relaxed) as HWND
}

/// Opens a folder window from any thread.
fn browse_to(path: &str) {
    let path = Box::into_raw(Box::new(path.to_string()));
    unsafe {
        if PostMessageW(main_window(), WM_BROWSE_TO, 0, path as LPARAM) == 0 {
            drop(Box::from_raw(path));
        }
    }
}

/// Asks the main window for something, from any thread.
fn tell_main(what: usize, text: &str) -> bool {
    unsafe { send_text(main_window(), what, text) }
}

/// Whether a window is there to be seen, and the one that it may be part of not minimised.
fn is_showing(window: HWND) -> bool {
    unsafe { IsWindowVisible(window) != 0 && IsIconic(GetAncestor(window, GA_ROOT)) == 0 }
}

/// Whether there are windows other than the main one, which keep the program running.
fn is_anything_open() -> bool {
    usage::is_visible()
        || changes::is_visible()
        || browse::is_open()
        || browse::is_busy()
        || tasks::is_visible()
        || integrate::side::is_shown()
}

fn with_app<T>(f: impl FnOnce(&App) -> T) -> Option<T> {
    APP.with(|a| a.get().map(f))
}

/// A window program has nowhere to say why it stopped, so it is written down instead, for
/// whoever looks into it. Only the place in issai's code and the reason, never a file name.
fn keep_crash_reports() {
    std::panic::set_hook(Box::new(|info| {
        let Some(dir) = config::folder() else { return };
        let place = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        let reason = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_default();
        let report = format!(
            "issai {} stopped at {place}: {reason}
{}
",
            env!("CARGO_PKG_VERSION"),
            std::backtrace::Backtrace::force_capture()
        );
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("crash.txt"), report);
    }));
}

pub fn run() {
    keep_crash_reports();
    let mut pipe = PIPE.to_string();
    let mut query = String::new();
    let mut shot = None;
    let mut usage: Option<String> = None;
    let mut browse: Option<String> = None;
    let mut tasks: Option<String> = None;
    let mut changed: Option<String> = None;
    let mut search_in: Option<String> = None;
    let mut using: Option<String> = None;
    let mut launcher = false;
    let mut find_in: Option<String> = None;
    let (mut dev, mut offscreen, mut background) = (false, false, false);
    let mut theme_arg = None;
    let mut instead = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            // For development: another server, and a picture of the window without showing it.
            "--pipe" => {
                pipe = args.next().unwrap_or(pipe);
                dev = true;
            }
            "--offscreen" => offscreen = true,
            "--background" => background = true,
            "--shot" => shot = args.next(),
            // Opens Disk Usage at a folder, or at the system drive for "".
            "--usage" => usage = Some(integrate::menu::path(&args.next().unwrap_or_default())),
            // Opens What Changed at a folder, or for every drive for "".
            "--changes" => changed = Some(integrate::menu::path(&args.next().unwrap_or_default())),
            // Shows the main window with a search in a folder.
            "--search" => search_in = Some(integrate::menu::path(&args.next().unwrap_or_default())),
            // Shows the main window with a search. The same as without the option, for texts that may
            // start like one.
            "--find" => query = args.next().unwrap_or_default(),
            // Opens the Task Manager with whatever has a file or folder open.
            "--using" => using = Some(integrate::menu::path(&args.next().unwrap_or_default())),
            // Opens a folder window, at This PC for "".
            "--browse" => browse = Some(args.next().unwrap_or_default()),
            // For development: only the Quick Launcher, next to an installed issai.
            "--launcher" => (launcher, dev) = (true, true),
            // The same, as Ctrl+F in Explorer opens it for a folder.
            "--find-in" => (launcher, dev, find_in) = (true, true, args.next()),
            // Opens the Task Manager, with a search unless it is "".
            "--tasks" => tasks = Some(args.next().unwrap_or_default()),
            // Run as administrator by the Task Manager, only to end something.
            tasks::END => std::process::exit(tasks::end_listed(&args.next().unwrap_or_default())),
            // The same, to turn one thing that starts by itself on or off.
            tasks::SET_STARTUP => {
                let (on, id) = (args.next().unwrap_or_default(), args.next().unwrap_or_default());
                std::process::exit(tasks::set_startup_as_told(&on, &id))
            }
            // Run as administrator by the options, only to change that one thing.
            replace::SET => std::process::exit(replace::set_as_told(&args.next().unwrap_or_default())),
            // Started by Windows in place of its Task Manager. The rest was meant for that.
            replace::INSTEAD => {
                (instead, background, tasks) = (true, true, Some(String::new()));
                // Whatever made someone look for it may leave little for anything else.
                unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) };
                break;
            }
            // For development: light or dark, whatever Windows is set to.
            "--theme" => theme_arg = args.next().and_then(|t| theme::Choice::from_code(&t)),
            text => query = text.to_string(),
        }
    }
    offscreen |= shot.is_some();
    dev |= offscreen;
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // Something other than the main window to show.
        let find = Some(query.clone()).filter(|q| !q.is_empty());
        let wanted = [
            (COPY_FIND, &find),
            (COPY_BROWSE, &browse),
            (COPY_USAGE, &usage),
            (COPY_CHANGES, &changed),
            (COPY_USING, &using),
            (COPY_TASKS, &tasks),
            (COPY_SEARCH, &search_in),
        ];
        let wanted = wanted.into_iter().find_map(|(what, path)| Some((what, path.as_deref()?)));
        if !dev && already_running(!background && wanted.is_none()) {
            if let Some((what, path)) = wanted {
                forward(what, path);
            }
            // Someone who needs a Task Manager gets one, even when issai is what is stuck.
            if instead && !forward(COPY_TASKS, "") {
                let _ = replace::open_windows_own();
            }
            return;
        }
        theme::init(theme_arg.unwrap_or_else(|| if dev { theme::Choice::System } else { Config::load().theme }));
        // Copying files to the clipboard needs more than plain COM.
        OleInitialize(null());
        let classes = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_BAR_CLASSES | ICC_HOTKEY_CLASS | ICC_TAB_CLASSES,
        };
        InitCommonControlsEx(&classes);

        let instance = GetModuleHandleW(null());
        let class_name = wide(TITLE);
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: tray::icon(SM_CXICON),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: tray::icon(SM_CXSMICON),
        };
        RegisterClassExW(&class);

        let (style, x) = if offscreen { (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, -20_000) } else { (0, CW_USEDEFAULT) };
        let dpi = GetDpiForSystem() as i32;
        let (menu_bar, search_menu, bookmarks_menu) = menu_bar();
        let window = CreateWindowExW(
            style,
            class_name.as_ptr(),
            class_name.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            x,
            if offscreen { 0 } else { CW_USEDEFAULT },
            1000 * dpi / 96,
            640 * dpi / 96,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            return;
        }

        MAIN.store(window as isize, Ordering::Relaxed);
        let target = window as isize;
        let worker = Worker::start(pipe.clone(), move |event| {
            let boxed = Box::into_raw(Box::new(event));
            if PostMessageW(target as HWND, WM_EVENT, 0, boxed as LPARAM) == 0 {
                drop(Box::from_raw(boxed));
            }
        });
        let config = if dev { Config { background, ..Config::default() } } else { Config::load() };
        let request = Request { sort: config.sort, descending: config.descending, ..Request::default() };
        let app = App {
            window: Cell::new(window),
            edit: Cell::new(null_mut()),
            list: Cell::new(null_mut()),
            status: Cell::new(null_mut()),
            places: Cell::new(null_mut()),
            filters: Cell::new(null_mut()),
            more: Cell::new(null_mut()),
            notice: Cell::new(null_mut()),
            found: RefCell::default(),
            selected_soon: Cell::new(false),
            cut: RefCell::default(),
            cut_sequence: Cell::new(0),
            left_list: Cell::new(false),
            font: Cell::new(null_mut()),
            bold: Cell::new(null_mut()),
            dpi: Cell::new(GetDpiForWindow(window)),
            worker,
            formats: Formats::new(),
            request: RefCell::new(request),
            asked: Cell::new(0),
            shown: Cell::new(0),
            is_refresh: Cell::new(false),
            count: Cell::new(0),
            query: RefCell::new(Query::new("")),
            pages: RefCell::default(),
            pending: RefCell::default(),
            renaming: RefCell::default(),
            icons: RefCell::default(),
            next_check: Cell::new(Instant::now()),
            minimized: Cell::new(false),
            failed: Cell::new(false),
            config: RefCell::new(config),
            filter: Cell::new(0),
            bookmarks: RefCell::new(if dev { Vec::new() } else { bookmarks::load() }),
            update: RefCell::default(),
            updating: Cell::new(false),
            menu_bar,
            search_menu: Cell::new(search_menu),
            bookmarks_menu: Cell::new(bookmarks_menu),
            dev,
            offscreen,
            shot,
            pipe,
        };
        APP.with(|a| a.set(app).ok().expect("set once"));
        if let Some(folder) = &search_in {
            query = integrate::search_in(folder);
        }
        with_app(|a| {
            a.create_controls(&query);
            theme::apply(window);
            a.show_menu_bar();
            a.show_bookmarks();
            if let Some(path) = &browse {
                let path = Some(path.as_str()).filter(|p| !p.is_empty());
                browse::open(&a.pipe, dev, window, path, offscreen);
                if offscreen {
                    if a.shot.is_some() {
                        SetTimer(window, SHOT_TIMER, SHOT_DELAY_MS * 2, None);
                    }
                    return;
                }
            }
            if let Some(path) = &usage {
                let path = Some(path.as_str()).filter(|p| !p.is_empty());
                usage::open(&a.pipe, path, None, dev, offscreen);
                if offscreen {
                    if a.shot.is_some() {
                        SetTimer(window, SHOT_TIMER, SHOT_DELAY_MS * 2, None);
                    }
                    return;
                }
            }
            if let Some(path) = &changed {
                let path = Some(path.as_str()).filter(|p| !p.is_empty());
                changes::open(&a.pipe, path, dev, offscreen);
                if offscreen {
                    if a.shot.is_some() {
                        SetTimer(window, SHOT_TIMER, SHOT_DELAY_MS * 2, None);
                    }
                    return;
                }
            }
            if let Some(path) = &using {
                tasks::show_users(&a.pipe, path);
            }
            if let Some(search) = &tasks {
                tasks::open(&a.pipe, Some(search), offscreen);
                if offscreen {
                    if a.shot.is_some() {
                        SetTimer(window, SHOT_TIMER, SHOT_DELAY_MS * 2, None);
                    }
                    return;
                }
            }
            if launcher {
                launch::prepare(&a.pipe, dev, offscreen);
                match &find_in {
                    Some(folder) => launch::show_for(null_mut(), folder.clone()),
                    None if !background => launch::toggle(),
                    None => {}
                }
                return;
            }
            if offscreen && background {
                return tasks::prepare(&a.pipe, offscreen);
            }
            if offscreen {
                ShowWindow(window, SW_SHOWNOACTIVATE);
                a.search(false);
                if a.shot.is_some() {
                    SetTimer(window, SHOT_TIMER, SHOT_DELAY_MS, None);
                }
                return;
            }
            if !dev {
                a.restore_place();
                tray::add(window);
                a.take_windows_keys();
                a.join_explorer(false);
                integrate::side::keep_registered();
                crate::update::clean();
                a.schedule_updates();
                if !a.register_hotkey() && !background {
                    tray::notify(window, "The hotkey is used by another program. Choose one in Tools, Options.");
                }
            }
            // What was asked for is there already, unless that is this window.
            let instead = [&usage, &changed, &using, &tasks].iter().any(|w| w.is_some());
            if !background && browse.is_none() && (dev || !instead) {
                a.show();
            }
        });

        let keys = accelerators();
        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            if look::translate(&message) || browse::translate(&message) {
                continue;
            }
            // The keys are for the main window only, not for Disk Usage.
            let for_main = GetAncestor(message.hwnd, GA_ROOT) == window;
            if !for_main || TranslateAcceleratorW(window, keys, &message) == 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        // Keeps copied files available after this program is gone.
        OleFlushClipboard();
        OleUninitialize();
    }
}

fn taskbar_created() -> u32 {
    use std::sync::OnceLock;
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) })
}

/// Whether another instance runs for this user, which is then shown if wanted.
unsafe fn already_running(show: bool) -> bool {
    unsafe {
        // Kept until the process ends.
        CreateMutexW(null(), 0, wide("Local\\issai-gui").as_ptr());
        if GetLastError() != ERROR_ALREADY_EXISTS {
            return false;
        }
        let other = FindWindowW(wide(TITLE).as_ptr(), null());
        if show && !other.is_null() {
            let mut process = 0;
            GetWindowThreadProcessId(other, &mut process);
            AllowSetForegroundWindow(process);
            PostMessageW(other, WM_SHOW, 0, 0);
        }
        true
    }
}

/// Hands something to open to the instance that runs already. Returns whether it did so.
unsafe fn forward(what: usize, text: &str) -> bool {
    unsafe {
        let find = || {
            // The Task Manager answers by itself, if it is there already.
            let tasks = FindWindowW(wide(tasks::CLASS).as_ptr(), null());
            if what == COPY_TASKS && !tasks.is_null() { tasks } else { FindWindowW(wide(TITLE).as_ptr(), null()) }
        };
        let mut other = find();
        // It may have only just started.
        for _ in 0..20 {
            if !other.is_null() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            other = find();
        }
        if other.is_null() {
            return false;
        }
        let mut process = 0;
        GetWindowThreadProcessId(other, &mut process);
        AllowSetForegroundWindow(process);
        send_text(other, what, text)
    }
}

/// What `send_text` sent.
unsafe fn copied_text(data: &COPYDATASTRUCT) -> String {
    let length = if data.lpData.is_null() { 0 } else { data.cbData as usize / 2 };
    let units: Vec<u16> = (0..length).map(|i| unsafe { (data.lpData as *const u16).add(i).read_unaligned() }).collect();
    String::from_utf16_lossy(&units)
}

/// Whether the window took it.
unsafe fn send_text(to: HWND, what: usize, text: &str) -> bool {
    unsafe {
        let text: Vec<u16> = text.encode_utf16().collect();
        let data = COPYDATASTRUCT { dwData: what, cbData: (text.len() * 2) as u32, lpData: text.as_ptr() as *mut _ };
        let mut result = 0;
        let data = &data as *const _ as LPARAM;
        SendMessageTimeoutW(to, WM_COPYDATA, 0, data, SMTO_ABORTIFHUNG, 3000, &mut result) != 0 && result != 0
    }
}

/// The menu bar, and its Search and Bookmarks menus.
unsafe fn menu_bar() -> (HMENU, HMENU, HMENU) {
    unsafe {
        let bar = CreateMenu();
        let add = |title: &str, items: &[(u16, &str)]| {
            let menu = popup(items);
            AppendMenuW(bar, MF_POPUP, menu as usize, wide(title).as_ptr());
            menu
        };
        add(
            "&File",
            &[
                (ID_OPEN, "&Open\tEnter"),
                (ID_OPEN_FOLDER, "Open &Folder\tCtrl+Enter"),
                (ID_PROPERTIES, "P&roperties\tAlt+Enter"),
                (0, ""),
                (ID_EXIT, "E&xit"),
            ],
        );
        add(
            "&Edit",
            &[
                (ID_COPY_NAME, "Copy &Name"),
                (ID_COPY_PATH, "Copy &Full Path\tCtrl+Shift+C"),
                (ID_CUT_FILES, "Cu&t Files\tCtrl+X"),
                (ID_COPY_FILES, "&Copy Files\tCtrl+C"),
                (ID_RENAME, "&Rename\tF2"),
                (ID_DELETE, "&Delete Files"),
                (0, ""),
                (ID_SELECT_ALL, "Select &All"),
            ],
        );
        add(
            "&View",
            &[
                (ID_SORT_NAME, "Sort by &Name"),
                (ID_SORT_PATH, "Sort by &Path"),
                (ID_SORT_SIZE, "Sort by &Size"),
                (ID_SORT_MODIFIED, "Sort by &Date Modified"),
                (0, ""),
                (ID_REFRESH, "&Refresh\tF5"),
                (ID_MENU_BAR, "&Menu Bar"),
                (0, ""),
                (ID_BROWSE, "File &Browser\tCtrl+E"),
                (ID_CHANGES, "What &Changed\tCtrl+H"),
                (ID_USAGE, "Disk &Usage\tCtrl+U"),
                (ID_TASKS, "&Task Manager\tCtrl+T"),
            ],
        );
        let search =
            add("&Search", &[(ID_FOCUS, "&Focus Search Box\tCtrl+F"), (ID_SYNTAX, "Search &Syntax\tF1"), (0, "")]);
        for (id, (name, _)) in (ID_FILTER..).zip(FILTERS) {
            AppendMenuW(search, MF_STRING, id as usize, wide(name).as_ptr());
        }
        check_filter(search, 0);
        let bookmarks = add(
            "&Bookmarks",
            &[(ID_ADD_BOOKMARK, "&Add to Bookmarks...\tCtrl+D"), (ID_ORGANIZE, "&Organize Bookmarks...")],
        );
        add(
            "&Tools",
            &[
                (ID_OPTIONS, "&Options..."),
                (ID_UPDATE, "Check for &Updates..."),
                (0, ""),
                (ID_WINDOWS_TASKS, "&Windows' Own Task Manager"),
            ],
        );
        (bar, search, bookmarks)
    }
}

unsafe fn check_filter(menu: HMENU, index: usize) {
    let (first, last) = (ID_FILTER as u32, ID_FILTER as u32 + FILTERS.len() as u32 - 1);
    unsafe { CheckMenuRadioItem(menu, first, last, first + index as u32, MF_BYCOMMAND) };
}

unsafe fn popup(items: &[(u16, &str)]) -> HMENU {
    unsafe {
        let menu = CreatePopupMenu();
        for &(id, title) in items {
            let kind = if id == 0 { MF_SEPARATOR } else { MF_STRING };
            AppendMenuW(menu, kind, id as usize, wide(title).as_ptr());
        }
        menu
    }
}

unsafe fn accelerators() -> HACCEL {
    let key = |flags: u8, key: u16, cmd: u16| ACCEL { fVirt: FVIRTKEY | flags, key, cmd };
    let table = [
        key(FCONTROL, VK_RETURN, ID_OPEN_FOLDER),
        key(FALT, VK_RETURN, ID_PROPERTIES),
        key(FCONTROL | FSHIFT, b'C' as u16, ID_COPY_PATH),
        key(FCONTROL, b'F' as u16, ID_FOCUS),
        key(FCONTROL, b'D' as u16, ID_ADD_BOOKMARK),
        key(FCONTROL, b'U' as u16, ID_USAGE),
        key(FCONTROL, b'H' as u16, ID_CHANGES),
        key(FCONTROL, b'E' as u16, ID_BROWSE),
        key(FCONTROL, b'T' as u16, ID_TASKS),
        key(0, VK_F2, ID_RENAME),
        key(0, VK_F3, ID_FOCUS),
        key(0, VK_F5, ID_REFRESH),
        key(0, VK_F1, ID_SYNTAX),
    ];
    unsafe { CreateAcceleratorTableW(table.as_ptr(), table.len() as i32) }
}

impl App {
    unsafe fn create_controls(&self, query: &str) {
        unsafe {
            let window = self.window.get();
            let instance = GetModuleHandleW(null());
            let child = |class: *const u16, text: &str, ex: u32, style: u32, id: u16| {
                CreateWindowExW(
                    ex,
                    class,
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
            let edit_class = wide("EDIT");
            let edit = child(edit_class.as_ptr(), query, WS_EX_CLIENTEDGE, WS_TABSTOP | ES_AUTOHSCROLL as u32, ID_EDIT);
            SetWindowSubclass(edit, Some(word_proc), 1, 0);
            SetWindowSubclass(edit, Some(edit_proc), 1, 0);
            SendMessageW(edit, EM_LIMITTEXT, MAX_TEXT, 0);
            let hint = wide("Search every drive, such as  report ext:pdf size:>1mb dm:lastmonth");
            SendMessageW(edit, EM_SETCUEBANNER, 1, hint.as_ptr() as LPARAM);
            look::mark_field(edit, look::FIND);
            let places = look::places_button(window);
            let filters = look::button(window, ID_FILTERS, FILTERS[0].0, look::MENU);
            let more = look::button(window, ID_MORE, "Menu", look::MORE | look::QUIET);
            look::explain(
                window,
                &[(places, look::PLACES_TIP), (filters, "Kinds of files to look for"), (more, "Menu (Alt)")],
            );
            let list = child(
                WC_LISTVIEWW,
                "",
                0,
                WS_TABSTOP | LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS | LVS_SHAREIMAGELISTS,
                ID_LIST,
            );
            let extended = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_HEADERDRAGDROP;
            SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, extended as LPARAM);
            SendMessageW(list, LVM_SETCALLBACKMASK, LVIS_CUT as usize, 0);
            SetWindowTheme(list, wide("Explorer").as_ptr(), null());
            let status = child(STATUSCLASSNAMEW, "", 0, SBARS_SIZEGRIP, 0);
            self.edit.set(edit);
            self.list.set(list);
            self.status.set(status);
            self.places.set(places);
            self.filters.set(filters);
            self.more.set(more);
            self.notice.set(look::notice(window, ID_NOTICE));

            let mut info: SHFILEINFOW = std::mem::zeroed();
            let images = SHGetFileInfoW(
                wide("x.txt").as_ptr(),
                0x80,
                &mut info,
                size_of_val(&info) as u32,
                SHGFI_USEFILEATTRIBUTES | SHGFI_SYSICONINDEX | SHGFI_SMALLICON,
            );
            SendMessageW(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, images as LPARAM);

            for (i, (title, format)) in COLUMNS.iter().enumerate() {
                let mut title = wide(title);
                let mut column: LVCOLUMNW = std::mem::zeroed();
                column.mask = LVCF_TEXT | LVCF_FMT;
                column.fmt = *format;
                column.pszText = title.as_mut_ptr();
                SendMessageW(list, LVM_INSERTCOLUMNW, i, &column as *const _ as LPARAM);
            }
            let order = self.config.borrow().order;
            SendMessageW(list, LVM_SETCOLUMNORDERARRAY, order.len(), order.as_ptr() as LPARAM);
            self.apply_dpi();
            self.show_sort();
            // Puts the caret after an initial query.
            SendMessageW(edit, EM_SETSEL, query.len(), query.len() as LPARAM);
        }
    }

    fn scaled(&self, n: i32) -> i32 {
        n * self.dpi.get() as i32 / 96
    }

    unsafe fn apply_dpi(&self) {
        unsafe {
            let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
            metrics.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
            SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS,
                metrics.cbSize,
                (&raw mut metrics).cast(),
                0,
                self.dpi.get(),
            );
            let font = CreateFontIndirectW(&metrics.lfMessageFont);
            metrics.lfMessageFont.lfWeight = FW_BOLD as i32;
            let old_bold = self.bold.replace(CreateFontIndirectW(&metrics.lfMessageFont));
            let old = self.font.replace(font);
            let controls =
                [&self.edit, &self.list, &self.status, &self.places, &self.filters, &self.more, &self.notice];
            for control in controls {
                SendMessageW(control.get(), WM_SETFONT, font as usize, 1);
            }
            bars::lay_out_header(self.list.get());
            for old in [old, old_bold] {
                if !old.is_null() {
                    DeleteObject(old);
                }
            }
            let widths = self.config.borrow().widths;
            for (i, width) in widths.into_iter().enumerate() {
                SendMessageW(self.list.get(), LVM_SETCOLUMNWIDTH, i, self.scaled(width) as LPARAM);
            }
            self.layout();
        }
    }

    unsafe fn layout(&self) {
        unsafe {
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(self.window.get(), &mut client);
            SendMessageW(self.status.get(), WM_SIZE, 0, 0);
            let mut status: RECT = std::mem::zeroed();
            GetWindowRect(self.status.get(), &mut status);
            let bottom = client.bottom - (status.bottom - status.top);

            let bar = look::bar(self.window.get(), self.font.get());
            let mut x = look::place_first(self.places.get(), &bar);
            let filters = look::widest_button(self.filters.get(), FILTERS.map(|f| f.0));
            MoveWindow(self.filters.get(), x, bar.top, filters, bar.height, 1);
            x += filters + bar.gap;
            let mut right = client.right - bar.gap;
            let has_menu_bar = self.config.borrow().menu_bar;
            ShowWindow(self.more.get(), if has_menu_bar { SW_HIDE } else { SW_SHOWNA });
            if !has_menu_bar {
                let more = look::button_width(self.more.get());
                right -= more;
                MoveWindow(self.more.get(), right, bar.top, more, bar.height, 1);
                right -= bar.gap;
            }
            MoveWindow(self.edit.get(), x, bar.top, (right - x).max(0), bar.height, 1);
            let height = (bottom - bar.below).max(0);
            MoveWindow(self.list.get(), 0, bar.below, client.right, height, 1);
            MoveWindow(self.notice.get(), 0, bar.below, client.right, height, 1);
        }
    }

    // ---- menus

    unsafe fn show_menu_bar(&self) {
        unsafe {
            let shown = self.config.borrow().menu_bar;
            let check = if shown { MF_CHECKED } else { MF_UNCHECKED };
            CheckMenuItem(self.menu_bar, ID_MENU_BAR as u32, MF_BYCOMMAND | check);
            SetMenu(self.window.get(), if shown { self.menu_bar } else { null_mut() });
            self.layout();
        }
    }

    /// The menus of the menu bar, in one that a button opens.
    unsafe fn open_menus(&self) {
        unsafe {
            let menu = CreatePopupMenu();
            let count = GetMenuItemCount(self.menu_bar);
            for i in 0..count {
                let mut title = [0u16; 64];
                GetMenuStringW(self.menu_bar, i as u32, title.as_mut_ptr(), title.len() as i32, MF_BYPOSITION);
                AppendMenuW(menu, MF_POPUP, GetSubMenu(self.menu_bar, i) as usize, title.as_ptr());
            }
            let id = look::drop_menu(self.window.get(), self.more.get(), menu);
            // They are still those of the menu bar.
            for _ in 0..count {
                RemoveMenu(menu, 0, MF_BYPOSITION);
            }
            DestroyMenu(menu);
            if id != 0 {
                self.command(id as u16);
            }
        }
    }

    unsafe fn open_filters(&self) {
        unsafe {
            let menu = CreatePopupMenu();
            for (id, (name, _)) in (ID_FILTER..).zip(FILTERS) {
                AppendMenuW(menu, MF_STRING, id as usize, wide(name).as_ptr());
            }
            check_filter(menu, self.filter.get());
            let id = look::drop_menu(self.window.get(), self.filters.get(), menu);
            DestroyMenu(menu);
            if id != 0 {
                self.command(id as u16);
            }
        }
    }

    // ---- showing, hiding and remembering

    unsafe fn show(&self) {
        unsafe {
            let window = self.window.get();
            let was_hidden = IsWindowVisible(window) == 0;
            let maximized = self.config.borrow().maximized && was_hidden;
            if IsIconic(window) != 0 {
                ShowWindow(window, SW_RESTORE);
            } else if maximized {
                ShowWindow(window, SW_SHOWMAXIMIZED);
            } else {
                ShowWindow(window, SW_SHOW);
            }
            SetForegroundWindow(window);
            self.command(ID_FOCUS);
            if was_hidden {
                SetTimer(window, TIMER, TICK_MS, None);
                self.search(false);
            }
        }
    }

    /// Keeps as little as possible while out of sight.
    unsafe fn hide(&self) {
        unsafe {
            self.remember();
            syntax::close();
            ShowWindow(self.window.get(), SW_HIDE);
            KillTimer(self.window.get(), TIMER);
            // Results still on their way are no longer wanted.
            self.asked.set(self.asked.get() + 1);
            self.worker.disconnect();
            self.count.set(0);
            SendMessageW(self.list.get(), LVM_SETITEMCOUNT, 0, 0);
            *self.pages.borrow_mut() = HashMap::new();
            *self.pending.borrow_mut() = HashSet::new();
            K32EmptyWorkingSet(GetCurrentProcess());
        }
    }

    unsafe fn toggle(&self) {
        unsafe {
            let window = self.window.get();
            let in_front = IsWindowVisible(window) != 0 && GetForegroundWindow() == window;
            if in_front && IsIconic(window) == 0 { self.close() } else { self.show() }
        }
    }

    unsafe fn exit(&self) {
        unsafe {
            // It is no longer visible once it is being destroyed.
            self.remember();
            DestroyWindow(self.window.get());
        }
    }

    unsafe fn close(&self) {
        unsafe {
            if self.dev || !self.config.borrow().background {
                if is_anything_open() || (self.dev && launch::is_ready()) {
                    self.hide();
                } else {
                    self.exit();
                }
                return;
            }
            self.hide();
            let told = std::mem::replace(&mut self.config.borrow_mut().told, true);
            if !told {
                tray::notify(self.window.get(), "Still running here. Right-click this icon to exit.");
                self.save();
            }
        }
    }

    /// Win+S, Win+E, Ctrl+Shift+Esc and Alt+Space, as chosen. A test window leaves them alone.
    fn take_windows_keys(&self) {
        let c = self.config.borrow();
        if !self.dev {
            winkeys::set(self.window.get(), c.win_s, c.win_e, c.ctrl_shift_esc);
            // Those who open it like that need it to be there at once.
            if c.ctrl_shift_esc || replace::is_on() {
                tasks::prepare(&self.pipe, self.offscreen);
            }
            if c.launcher {
                launch::prepare(&self.pipe, false, self.offscreen);
            } else {
                launch::rest();
            }
        }
    }

    /// Ctrl+F and folder sizes in Windows Explorer, as chosen. A test window leaves it alone.
    unsafe fn join_explorer(&self, asked: bool) {
        if self.dev {
            return;
        }
        let window = self.window.get();
        let (ctrl_f, sizes) = {
            let c = self.config.borrow();
            (c.ctrl_f, c.folder_sizes)
        };
        let outcome = integrate::arrive::set(sizes, window, WM_EXPLORER_CRASHED);
        if asked {
            self.say_if_failed(outcome);
        }
        unsafe {
            integrate::follow(ctrl_f || sizes, explorer_in_front);
            self.in_front(GetForegroundWindow());
        }
    }

    /// Another window came to the front. Ctrl+F is taken only while that is one of Explorer.
    unsafe fn in_front(&self, front: HWND) {
        let window = self.window.get();
        let is_explorer = integrate::window::is_explorer(front);
        unsafe {
            if is_explorer && self.config.borrow().ctrl_f {
                RegisterHotKey(window, EXPLORER_HOTKEY, MOD_CONTROL | MOD_NOREPEAT, b'F' as u32);
            } else {
                UnregisterHotKey(window, EXPLORER_HOTKEY);
            }
        }
        if is_explorer {
            integrate::arrive::visit(front, window, WM_EXPLORER_CRASHED);
        }
    }

    /// Explorer did not survive folder sizes, so they are turned off.
    unsafe fn explorer_crashed(&self) {
        self.config.borrow_mut().folder_sizes = false;
        self.save();
        unsafe {
            self.join_explorer(false);
            let text = "Windows Explorer crashed while issai showed folder sizes in it. They are off now, in case \
                        that was why. You can turn them on again in Tools, Options.";
            tray::notify(self.window.get(), text);
        }
    }

    unsafe fn entry_crashed(&self) {
        if self.dev || integrate::side::set(false).is_err() {
            return;
        }
        let text = "Windows Explorer crashed while it showed issai. issai is no longer in the list on the left, in \
                    case that was why. You can turn it on again in Tools, Options.";
        unsafe { tray::notify(self.window.get(), text) };
    }

    fn say_if_failed(&self, outcome: std::io::Result<()>) {
        if let Err(e) = outcome {
            let text = wide(&format!("Windows Explorer could not be changed: {e}"));
            unsafe { MessageBoxW(self.window.get(), text.as_ptr(), wide(TITLE).as_ptr(), MB_ICONWARNING) };
        }
    }

    unsafe fn register_hotkey(&self) -> bool {
        let hotkey = self.config.borrow().hotkey;
        unsafe {
            UnregisterHotKey(self.window.get(), HOTKEY);
            if hotkey == 0 {
                return true;
            }
            let flag = |from: u32, to: u32| if (hotkey >> 8) as u32 & from != 0 { to } else { 0 };
            let modifiers = flag(HOTKEYF_SHIFT, MOD_SHIFT)
                | flag(HOTKEYF_CONTROL, MOD_CONTROL)
                | flag(HOTKEYF_ALT, MOD_ALT)
                | MOD_NOREPEAT;
            RegisterHotKey(self.window.get(), HOTKEY, modifiers, (hotkey & 0xFF) as u32) != 0
        }
    }

    unsafe fn options(&self) {
        unsafe {
            let now = {
                let c = self.config.borrow();
                Choices {
                    hotkey: c.hotkey,
                    background: c.background,
                    startup: tray::starts_with_windows(),
                    claude: c.claude,
                    claude_everywhere: c.claude_everywhere,
                    claude_guard: c.claude_guard,
                    win_s: c.win_s,
                    win_e: c.win_e,
                    updates: c.updates,
                    ctrl_shift_esc: c.ctrl_shift_esc,
                    launcher: c.launcher,
                    replace: replace::is_on(),
                    menu: integrate::menu::is_on(),
                    ctrl_f: c.ctrl_f,
                    folder_sizes: c.folder_sizes,
                    side: integrate::side::is_on(),
                    theme: c.theme,
                }
            };
            // Otherwise pressing the current hotkey would hide the window instead.
            UnregisterHotKey(self.window.get(), HOTKEY);
            let dpi = self.dpi.get() as i32;
            let chosen = options::ask(self.window.get(), self.font.get(), dpi, now);
            if self.dev || IsWindow(self.window.get()) == 0 {
                return;
            }
            if let Some(c) = chosen {
                {
                    let mut config = self.config.borrow_mut();
                    config.hotkey = c.hotkey;
                    config.background = c.background;
                    config.claude = c.claude;
                    config.claude_everywhere = c.claude_everywhere;
                    config.claude_guard = c.claude_guard;
                    config.win_s = c.win_s;
                    config.win_e = c.win_e;
                    config.updates = c.updates;
                    config.ctrl_shift_esc = c.ctrl_shift_esc;
                    config.launcher = c.launcher;
                    config.ctrl_f = c.ctrl_f;
                    config.folder_sizes = c.folder_sizes;
                    config.theme = c.theme;
                }
                theme::choose(c.theme);
                tasks::theme_chosen();
                integrate::side::look_again();
                self.schedule_updates();
                self.take_windows_keys();
                self.join_explorer(true);
                if c.menu != now.menu {
                    self.say_if_failed(integrate::menu::set(c.menu));
                }
                if c.side != now.side {
                    self.say_if_failed(integrate::side::set(c.side));
                }
                if c.claude != now.claude || c.claude && c.claude_guard != now.claude_guard {
                    connect_claude(c.claude, c.claude_guard, c.claude != now.claude);
                }
                if c.replace != now.replace {
                    replace_task_manager(c.replace);
                }
                if c.startup != now.startup {
                    tray::start_with_windows(c.startup);
                }
                self.save();
            }
            if !self.register_hotkey() {
                let text = wide("That hotkey is already used by another program. Choose a different one.");
                MessageBoxW(self.window.get(), text.as_ptr(), wide(TITLE).as_ptr(), MB_ICONWARNING);
            }
        }
    }

    unsafe fn restore_place(&self) {
        let Some([left, top, right, bottom]) = self.config.borrow().place else { return };
        unsafe {
            let place = RECT { left, top, right, bottom };
            // The monitor may be gone.
            if MonitorFromRect(&place, MONITOR_DEFAULTTONULL).is_null() {
                return;
            }
            let mut p: WINDOWPLACEMENT = std::mem::zeroed();
            p.length = size_of::<WINDOWPLACEMENT>() as u32;
            p.showCmd = SW_HIDE as u32;
            p.rcNormalPosition = place;
            SetWindowPlacement(self.window.get(), &p);
        }
    }

    /// Takes note of the layout, while the window is still in a state worth keeping.
    unsafe fn remember(&self) {
        unsafe {
            if self.dev || IsWindowVisible(self.window.get()) == 0 {
                return;
            }
            let mut p: WINDOWPLACEMENT = std::mem::zeroed();
            p.length = size_of::<WINDOWPLACEMENT>() as u32;
            GetWindowPlacement(self.window.get(), &mut p);
            let r = p.rcNormalPosition;
            self.remember_columns();
            {
                let request = self.request.borrow();
                let mut c = self.config.borrow_mut();
                c.place = Some([r.left, r.top, r.right, r.bottom]);
                c.maximized = p.showCmd == SW_SHOWMAXIMIZED as u32
                    || (p.showCmd == SW_SHOWMINIMIZED as u32 && p.flags & WPF_RESTORETOMAXIMIZED != 0);
                c.sort = request.sort;
                c.descending = request.descending;
            }
            self.save();
        }
    }

    unsafe fn remember_columns(&self) {
        unsafe {
            let list = self.list.get();
            let dpi = self.dpi.get() as i32;
            let widths = [0, 1, 2, 3].map(|i| {
                let px = SendMessageW(list, LVM_GETCOLUMNWIDTH, i, 0) as i32;
                (px * 96 + dpi / 2) / dpi
            });
            let mut order = [0i32; 4];
            let ok = SendMessageW(list, LVM_GETCOLUMNORDERARRAY, 4, order.as_mut_ptr() as LPARAM);
            let mut c = self.config.borrow_mut();
            c.widths = widths;
            if ok != 0 {
                c.order = order;
            }
        }
    }

    fn save(&self) {
        if !self.dev {
            // Losing the layout is not worth bothering anyone about.
            let _ = self.config.borrow().save();
        }
    }

    unsafe fn tray_menu(&self) {
        unsafe {
            let window = self.window.get();
            let mut p: POINT = std::mem::zeroed();
            GetCursorPos(&mut p);
            let menu = popup(&[
                (ID_SHOW, "&Show issai"),
                (ID_BROWSE, "File &Browser"),
                (ID_TASKS, "&Task Manager"),
                (ID_USAGE, "Disk &Usage"),
                (ID_CHANGES, "What &Changed"),
                (ID_OPTIONS, "&Options..."),
                (0, ""),
                (ID_EXIT, "E&xit"),
            ]);
            SetMenuDefaultItem(menu, ID_SHOW as u32, 0);
            // Required for the menu to close when clicking elsewhere.
            SetForegroundWindow(window);
            TrackPopupMenu(menu, TPM_RIGHTBUTTON, p.x, p.y, 0, window, null());
            PostMessageW(window, WM_NULL, 0, 0);
            DestroyMenu(menu);
        }
    }

    // ---- searching

    fn search(&self, refresh: bool) {
        // Not if what the user asked for last is still on its way: that begins at the top.
        let refresh = refresh && (self.is_refresh.get() || self.asked.get() == self.shown.get());
        let text = unsafe { window_text(self.edit.get()) };
        let filter = FILTERS[self.filter.get()].1;
        if !refresh {
            let what = if text.is_empty() { String::new() } else { format!("{text} - ") };
            let title = format!("{what}Search - {TITLE}");
            unsafe { SetWindowTextW(self.window.get(), wide(&title).as_ptr()) };
        }
        self.request.borrow_mut().text = format!("{filter} {text}").trim_start().to_string();
        let id = self.asked.get() + 1;
        self.asked.set(id);
        self.is_refresh.set(refresh);
        let request = self.request.borrow().clone();
        let height = unsafe { SendMessageW(self.list.get(), LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize };
        let mut place = Place { height, ..Place::default() };
        if refresh {
            place.of = self.shown.get();
            place.top = self.top_index();
            place.follow = self.selection(FOLLOWED).unwrap_or_default();
            place.follow.extend(self.focused());
            // At the very top, new rows should come into view instead.
            place.follow.extend(Some(place.top).filter(|&t| t > 0));
            place.follow.sort_unstable();
            place.follow.dedup();
        }
        self.worker.search(id, request, place);
    }

    fn top_index(&self) -> usize {
        unsafe { SendMessageW(self.list.get(), LVM_GETTOPINDEX, 0, 0).max(0) as usize }
    }

    fn handle(&self, event: Event) {
        match event {
            Event::Found { id, count, problem, indexing, elapsed, pages, moved } if id == self.asked.get() => {
                self.shown.set(id);
                let count_before = self.count.replace(count);
                *self.query.borrow_mut() = Query::new(&self.request.borrow().text);
                self.failed.set(false);
                self.pending.borrow_mut().clear();
                let before = self.pages.replace(pages);
                let in_front = unsafe { GetForegroundWindow() } == self.window.get();
                self.next_check.set(Instant::now() + elapsed * REFRESH_COST[!in_front as usize]);
                let is_same = self.is_refresh.get() && count == count_before && self.is_on_screen(&before, &moved);
                unsafe {
                    if is_same {
                        // Such as when something changed that is far down the list.
                    } else if self.is_refresh.get() {
                        self.show_again(|i| moved.get(&i).copied().or_else(|| self.same_row(&before, i)));
                    } else {
                        self.deselect();
                        self.set_item_count(0);
                        if count > 0 {
                            SendMessageW(self.list.get(), LVM_ENSUREVISIBLE, 0, 0);
                        }
                    }
                    if !is_same {
                        InvalidateRect(self.list.get(), null(), 0);
                    }
                }
                let noun = if count == 1 { "object" } else { "objects" };
                let filter = match self.filter.get() {
                    0 => String::new(),
                    i => format!("{}: ", FILTERS[i].0),
                };
                let mut status = format!("{filter}{} {noun}", self.formats.number(count as u64));
                if !indexing.is_empty() {
                    status += &format!(", still indexing {indexing}");
                }
                *self.found.borrow_mut() = problem.unwrap_or(status);
                unsafe {
                    look::say_away(self.notice.get(), "");
                    self.show_status();
                }
            }
            Event::Rows { id, page, rows } if id == self.shown.get() => {
                let (first, last) = (page * PAGE, page * PAGE + rows.len());
                {
                    let mut pages = self.pages.borrow_mut();
                    if pages.len() >= MAX_PAGES {
                        pages.clear();
                    }
                    pages.insert(page, rows);
                }
                self.pending.borrow_mut().remove(&page);
                unsafe { SendMessageW(self.list.get(), LVM_REDRAWITEMS, first, last as LPARAM) };
            }
            Event::Changed => {
                if unsafe { IsWindowVisible(self.window.get()) } != 0 {
                    self.search(true);
                }
            }
            Event::Failed(why) => {
                self.failed.set(true);
                self.next_check.set(Instant::now() + RETRY);
                // What was found before is still worth seeing.
                if self.count.get() == 0 {
                    unsafe { look::say_away(self.notice.get(), &why) };
                }
                self.set_status(&why);
            }
            // Overtaken by a newer search.
            Event::Found { .. } | Event::Rows { .. } => {}
        }
    }

    unsafe fn set_item_count(&self, flags: u32) {
        let shown = self.count.get().min(i32::MAX as usize);
        unsafe { SendMessageW(self.list.get(), LVM_SETITEMCOUNT, shown, flags as LPARAM) };
    }

    /// Shows new results without disturbing what the user is looking at. `now` tells where a row
    /// is, given where it was.
    unsafe fn show_again(&self, now: impl Fn(usize) -> Option<usize>) {
        let list = self.list.get();
        let top = self.top_index();
        let selected = self.selection(FOLLOWED).unwrap_or_default();
        let focused = self.focused();
        unsafe {
            SendMessageW(list, WM_SETREDRAW, 0, 0);
            self.deselect();
            self.set_item_count(LVSICF_NOSCROLL);
            for i in selected.into_iter().filter_map(&now) {
                self.set_state(i, LVIS_SELECTED, true);
            }
            // If it is gone, arrow keys continue from where it was.
            let last = self.count.get().checked_sub(1);
            if let Some(i) = focused.zip(last).map(|(f, last)| now(f).unwrap_or(f.min(last))) {
                self.set_state(i, LVIS_FOCUSED, true);
                SendMessageW(list, LVM_SETSELECTIONMARK, 0, i as LPARAM);
            }
            if let Some(to) = now(top).filter(|_| top > 0) {
                let mut r: RECT = std::mem::zeroed();
                r.left = LVIR_BOUNDS as i32;
                SendMessageW(list, LVM_GETITEMRECT, to, &mut r as *mut _ as LPARAM);
                let rows = to as isize - self.top_index() as isize;
                SendMessageW(list, LVM_SCROLL, 0, rows * (r.bottom - r.top) as isize);
            }
            SendMessageW(list, WM_SETREDRAW, 1, 0);
        }
    }

    /// Whether new results look just like the ones `before`, with what is selected where it was.
    fn is_on_screen(&self, before: &HashMap<usize, Vec<Row>>, moved: &HashMap<usize, usize>) -> bool {
        let height = unsafe { SendMessageW(self.list.get(), LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize };
        let top = self.top_index();
        // The last one may be cut off.
        let last = (top + height).min(self.count.get().saturating_sub(1));
        let pages = self.pages.borrow();
        let same = |p: usize| pages.get(&p).is_some_and(|rows| before.get(&p) == Some(rows));
        let followed = self.selection(FOLLOWED).unwrap_or_default().into_iter().chain(self.focused());
        (top / PAGE..=last / PAGE).all(same) && followed.into_iter().all(|i| moved.get(&i) == Some(&i))
    }

    /// Where the file that was in some row is now, if it has been loaded.
    fn same_row(&self, before: &HashMap<usize, Vec<Row>>, index: usize) -> Option<usize> {
        let was = before.get(&(index / PAGE))?.get(index % PAGE)?;
        let is_same = |r: &Row| r.name == was.name && r.folder == was.folder;
        let pages = self.pages.borrow();
        pages.iter().find_map(|(page, rows)| Some(page * PAGE + rows.iter().position(is_same)?))
    }

    fn tick(&self) {
        if Instant::now() < self.next_check.get() {
            return;
        }
        let hidden = unsafe { IsIconic(self.window.get()) != 0 || IsWindowVisible(self.window.get()) == 0 };
        if self.failed.get() && !hidden {
            self.next_check.set(Instant::now() + RETRY);
            return self.search(true);
        }
        // Nothing should move while a menu is open, or something is being dragged or renamed.
        let in_use = unsafe { !GetCapture().is_null() || !self.name_edit().is_null() };
        if !hidden && !in_use && self.selected_count() <= FOLLOWED {
            // The service looks at every drive for this, more often than it does by itself.
            if unsafe { GetForegroundWindow() } != self.window.get() {
                self.next_check.set(Instant::now() + BEHIND);
            }
            self.worker.check_changes();
        }
    }

    /// What was found, and how much of it is selected.
    fn show_status(&self) {
        let found = self.found.borrow().clone();
        let one = self.selected().filter(|_| self.selected_count() == 1);
        let size = one.and_then(|i| self.row(i, |r| (!r.meta.is_dir).then_some(r.meta.size))).flatten();
        let more = match (size, self.selected_count()) {
            (Some(1), _) => "    1 byte".to_string(),
            (Some(n), _) => format!("    {} bytes", self.formats.number(n)),
            (None, 0 | 1) => String::new(),
            (None, n) => format!("    {} selected", self.formats.number(n as u64)),
        };
        self.set_status(&(found + &more));
    }

    fn set_status(&self, text: &str) {
        unsafe { SendMessageW(self.status.get(), SB_SETTEXTW, 0, wide(text).as_ptr() as LPARAM) };
    }

    // ---- rows

    /// Reads a row if it is loaded, and asks for it otherwise.
    fn row<T>(&self, index: usize, read: impl FnOnce(&Row) -> T) -> Option<T> {
        if index >= self.count.get() {
            return None;
        }
        let page = index / PAGE;
        if let Some(rows) = self.pages.borrow().get(&page) {
            return rows.get(index % PAGE).map(read);
        }
        if self.pending.borrow_mut().insert(page) {
            self.worker.page(self.shown.get(), page);
        }
        None
    }

    fn is_cut(&self, index: usize) -> bool {
        let cut = self.cut.borrow();
        !cut.is_empty() && self.row(index, |r| cut.contains(&full_path(&r.folder, &r.name))).unwrap_or(false)
    }

    /// Shows which files are to be moved when pasted, and follows the clipboard while there are any.
    unsafe fn show_cut(&self, files: HashSet<Vec<u16>>) {
        unsafe {
            let window = self.window.get();
            RemoveClipboardFormatListener(window);
            if !files.is_empty() {
                self.cut_sequence.set(GetClipboardSequenceNumber());
                AddClipboardFormatListener(window);
            }
            *self.cut.borrow_mut() = files;
            InvalidateRect(self.list.get(), null(), 0);
        }
    }

    unsafe fn clipboard_changed(&self) {
        unsafe {
            if GetClipboardSequenceNumber() != self.cut_sequence.get() {
                self.show_cut(HashSet::new());
            }
        }
    }

    fn cell(&self, index: usize, column: i32) -> Vec<u16> {
        let text = self.row(index, |r| match column {
            NAME => to_wide(&r.name),
            PATH => to_wide(&r.folder),
            SIZE if r.meta.is_dir => Vec::new(),
            SIZE => human(r.meta.size).encode_utf16().collect(),
            MODIFIED => date(r.meta.modified).encode_utf16().collect(),
            _ => Vec::new(),
        });
        text.unwrap_or_default()
    }

    /// Icons go by type alone: looking inside files would mean waiting for the disk.
    fn icon(&self, index: usize) -> i32 {
        let Some(kind) = self.row(index, |r| if r.meta.is_dir { "\\".to_string() } else { extension(&r.name) }) else {
            return 0;
        };
        if let Some(&icon) = self.icons.borrow().get(&kind) {
            return icon;
        }
        let is_dir = kind == "\\";
        let sample = if is_dir { "folder".to_string() } else { format!("x.{kind}") };
        let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
        unsafe {
            SHGetFileInfoW(
                wide(&sample).as_ptr(),
                if is_dir { 0x10 } else { 0x80 },
                &mut info,
                size_of_val(&info) as u32,
                SHGFI_USEFILEATTRIBUTES | SHGFI_SYSICONINDEX | SHGFI_SMALLICON,
            )
        };
        self.icons.borrow_mut().insert(kind, info.iIcon);
        info.iIcon
    }

    /// The text of a cell in which something matched.
    fn line(&self, index: usize, column: i32) -> Option<Line> {
        if column != NAME && column != PATH {
            return None;
        }
        self.row(index, |r| {
            let found = self.query.borrow().highlights(&r.folder, &r.name);
            match column {
                NAME => Line::new(&r.name, &found.name),
                PATH => Line::new(&r.folder, &found.folder),
                _ => None,
            }
        })?
    }

    fn fonts(&self) -> Fonts {
        Fonts { plain: self.font.get(), bold: self.bold.get() }
    }

    /// The list draws everything but the cells in which something matched.
    unsafe fn custom_draw(&self, draw: &mut NMLVCUSTOMDRAW) -> u32 {
        const BEFORE_SUBITEM: u32 = CDDS_SUBITEM | CDDS_ITEMPREPAINT;
        match draw.nmcd.dwDrawStage {
            CDDS_PREPAINT if theme::is_contrast() => CDRF_DODEFAULT,
            CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW,
            CDDS_ITEMPREPAINT => CDRF_NOTIFYSUBITEMDRAW | unsafe { look::behind_row(draw) },
            BEFORE_SUBITEM => {
                let (index, column) = (draw.nmcd.dwItemSpec, draw.iSubItem);
                if unsafe { self.draw_cell(draw.nmcd.hdc, index, column) } { CDRF_SKIPDEFAULT } else { CDRF_DODEFAULT }
            }
            _ => CDRF_DODEFAULT,
        }
    }

    /// Returns whether there was anything to draw. The row's background is already there.
    unsafe fn draw_cell(&self, dc: HDC, index: usize, column: i32) -> bool {
        let Some(line) = self.line(index, column) else { return false };
        unsafe {
            if column == NAME {
                let list = self.list.get();
                let images = SendMessageW(list, LVM_GETIMAGELIST, LVSIL_SMALL as usize, 0) as HIMAGELIST;
                let (mut width, mut height) = (0, 0);
                ImageList_GetIconSize(images, &mut width, &mut height);
                let r = self.cell_part(index, column, LVIR_ICON);
                let y = r.top + (r.bottom - r.top - height) / 2;
                // Without a colour to blend with, it is the background that shows through.
                let none = CLR_NONE as COLORREF;
                let style = ILD_TRANSPARENT | if self.is_cut(index) { ILD_BLEND50 } else { 0 };
                ImageList_DrawEx(images, self.icon(index), dc, r.left, y, 0, 0, none, none, style);
            }
            let area = self.text_area(index, column);
            let old = SetTextColor(dc, theme::palette().text);
            line.draw(dc, self.fonts(), &area);
            SetTextColor(dc, old);
        }
        true
    }

    unsafe fn cell_part(&self, index: usize, column: i32, part: u32) -> RECT {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            (r.left, r.top) = (part as i32, column);
            SendMessageW(self.list.get(), LVM_GETSUBITEMRECT, index, &mut r as *mut _ as LPARAM);
            r
        }
    }

    /// Where the list puts a cell's text.
    unsafe fn text_area(&self, index: usize, column: i32) -> RECT {
        unsafe {
            let part = if column == NAME { LVIR_LABEL } else { LVIR_BOUNDS };
            let mut r = self.cell_part(index, column, part);
            let edge = GetSystemMetricsForDpi(SM_CXEDGE, self.dpi.get());
            let margin = if column == NAME { edge } else { edge * 3 };
            r.left += margin;
            r.right -= margin;
            r
        }
    }

    /// Widens a column as far as the rows on screen need.
    unsafe fn fit_bold(&self, column: i32) {
        unsafe {
            let list = self.list.get();
            let top = self.top_index();
            let rows = SendMessageW(list, LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize + 1;
            let width = SendMessageW(list, LVM_GETCOLUMNWIDTH, column as usize, 0) as i32;
            let dc = GetDC(list);
            let mut missing = 0;
            for index in top..top + rows {
                if let Some(line) = self.line(index, column) {
                    let area = self.text_area(index, column);
                    missing = missing.max(line.width(dc, self.fonts()) - (area.right - area.left));
                }
            }
            ReleaseDC(list, dc);
            if missing > 0 {
                let width = (width + missing) as LPARAM;
                SendMessageW(list, LVM_SETCOLUMNWIDTH, column as usize, width);
            }
        }
    }

    fn next_item(&self, after: usize, flags: u32) -> Option<usize> {
        let i = unsafe { SendMessageW(self.list.get(), LVM_GETNEXTITEM, after, flags as LPARAM) };
        usize::try_from(i).ok()
    }

    fn selected(&self) -> Option<usize> {
        self.next_item(usize::MAX, LVNI_SELECTED)
    }

    fn focused(&self) -> Option<usize> {
        self.next_item(usize::MAX, LVNI_FOCUSED)
    }

    fn selected_count(&self) -> usize {
        unsafe { SendMessageW(self.list.get(), LVM_GETSELECTEDCOUNT, 0, 0).max(0) as usize }
    }

    /// All selected rows, in order, unless there are too many.
    fn selection(&self, limit: usize) -> Option<Vec<usize>> {
        let rows = || std::iter::successors(self.selected(), |&i| self.next_item(i, LVNI_SELECTED));
        (self.selected_count() <= limit).then(|| rows().collect())
    }

    unsafe fn select(&self, index: usize) {
        unsafe {
            self.set_state(index, LVIS_SELECTED | LVIS_FOCUSED, true);
            SendMessageW(self.list.get(), LVM_ENSUREVISIBLE, index, 0);
        }
    }

    /// Changes a row, or all with `usize::MAX`.
    unsafe fn set_state(&self, index: usize, state: LIST_VIEW_ITEM_STATE_FLAGS, on: bool) {
        unsafe {
            let mut item: LVITEMW = std::mem::zeroed();
            item.stateMask = state;
            item.state = if on { state } else { 0 };
            SendMessageW(self.list.get(), LVM_SETITEMSTATE, index, &item as *const _ as LPARAM);
        }
    }

    unsafe fn deselect(&self) {
        unsafe { self.set_state(usize::MAX, LVIS_SELECTED | LVIS_FOCUSED, false) };
    }

    // ---- sorting

    fn sort_by(&self, sort: Sort) {
        {
            let mut r = self.request.borrow_mut();
            // Largest and newest are what people usually look for.
            r.descending = match sort {
                _ if r.sort == sort => !r.descending,
                Sort::Name | Sort::Path => false,
                Sort::Size | Sort::Modified => true,
            };
            r.sort = sort;
        }
        unsafe { self.show_sort() };
        self.search(false);
    }

    unsafe fn show_sort(&self) {
        let (sort, descending) = {
            let r = self.request.borrow();
            (r.sort, r.descending)
        };
        let sorted = match sort {
            Sort::Name => NAME,
            Sort::Size => SIZE,
            Sort::Modified => MODIFIED,
            Sort::Path => PATH,
        };
        unsafe {
            let header = SendMessageW(self.list.get(), LVM_GETHEADER, 0, 0) as HWND;
            for i in 0..COLUMNS.len() {
                let mut item: HDITEMW = std::mem::zeroed();
                item.mask = HDI_FORMAT;
                SendMessageW(header, HDM_GETITEMW, i, &mut item as *mut _ as LPARAM);
                item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
                if i as i32 == sorted {
                    item.fmt |= if descending { HDF_SORTDOWN } else { HDF_SORTUP };
                }
                SendMessageW(header, HDM_SETITEMW, i, &item as *const _ as LPARAM);
            }
        }
    }

    // ---- actions on the selected row, always by the path that is on screen

    /// Full path and name of every selected row, or `None` with the reason in the status bar.
    fn selected_rows(&self, limit: usize) -> Option<Vec<(Vec<u16>, Vec<u16>)>> {
        let Some(indices) = self.selection(limit) else {
            self.set_status(&format!("select at most {} files for this", self.formats.number(limit as u64)));
            return None;
        };
        let mut rows: HashMap<usize, (Vec<u16>, Vec<u16>)> = HashMap::new();
        let mut take = |page: usize, list: &[Row]| {
            for (index, r) in (page * PAGE..).zip(list) {
                if indices.binary_search(&index).is_ok() {
                    rows.insert(index, (full_path(&r.folder, &r.name), to_wide(&r.name)));
                }
            }
        };
        let mut missing = Vec::new();
        {
            let pages = self.pages.borrow();
            let mut wanted: Vec<usize> = indices.iter().map(|i| i / PAGE).collect();
            wanted.dedup();
            for page in wanted {
                match pages.get(&page) {
                    Some(list) => take(page, list),
                    None => missing.push(page),
                }
            }
        }
        if !missing.is_empty() {
            match self.worker.fetch(self.shown.get(), missing) {
                Some(fetched) => fetched.iter().for_each(|(page, list)| take(*page, list)),
                None => {
                    self.set_status("the results have changed; select again");
                    return None;
                }
            }
        }
        // All or nothing: acting on only part of a selection would be a surprise.
        let all: Option<Vec<_>> = indices.iter().map(|i| rows.remove(i)).collect();
        all.filter(|a| !a.is_empty())
    }

    // ---- filters and bookmarks

    fn set_filter(&self, index: usize) {
        self.filter.set(index);
        unsafe {
            check_filter(self.search_menu.get(), index);
            SetWindowTextW(self.filters.get(), wide(FILTERS[index].0).as_ptr());
        }
    }

    unsafe fn show_bookmarks(&self) {
        unsafe {
            let menu = self.bookmarks_menu.get();
            const FIXED: i32 = 2;
            while GetMenuItemCount(menu) > FIXED {
                DeleteMenu(menu, FIXED as u32, MF_BYPOSITION);
            }
            let bookmarks = self.bookmarks.borrow();
            if !bookmarks.is_empty() {
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
            }
            for (id, b) in (ID_BOOKMARK..).zip(bookmarks.iter()) {
                AppendMenuW(menu, MF_STRING, id as usize, wide(&b.name.replace('&', "&&")).as_ptr());
            }
        }
    }

    unsafe fn keep_bookmarks(&self, all: Vec<Bookmark>) {
        unsafe {
            *self.bookmarks.borrow_mut() = all;
            self.show_bookmarks();
            let saved = if self.dev { Ok(()) } else { bookmarks::save(&self.bookmarks.borrow()) };
            if let Err(e) = saved {
                self.set_status(&format!("could not save the bookmarks: {e}"));
            }
        }
    }

    unsafe fn add_bookmark(&self) {
        unsafe {
            if self.bookmarks.borrow().len() >= bookmarks::MAX {
                self.set_status("there are too many bookmarks; delete some first");
                return;
            }
            let text = window_text(self.edit.get());
            let (filter, filter_name) = (self.filter.get(), FILTERS[self.filter.get()].0);
            let suggestion = match (filter, text.is_empty()) {
                (0, false) => text.clone(),
                (_, true) => filter_name.to_string(),
                (_, false) => format!("{filter_name}: {text}"),
            };
            let dpi = self.dpi.get() as i32;
            let Some(name) = bookmarks::ask_name(self.window.get(), self.font.get(), dpi, &suggestion) else {
                return;
            };
            let (sort, descending) = {
                let r = self.request.borrow();
                (r.sort, r.descending)
            };
            let mut all = self.bookmarks.borrow().clone();
            all.push(Bookmark { name, text, filter, sort, descending });
            self.keep_bookmarks(all);
        }
    }

    unsafe fn organize(&self) {
        unsafe {
            let now = self.bookmarks.borrow().clone();
            let dpi = self.dpi.get() as i32;
            if let Some(all) = bookmarks::organize(self.window.get(), self.font.get(), dpi, now) {
                self.keep_bookmarks(all);
            }
        }
    }

    unsafe fn open_bookmark(&self, index: usize) {
        let Some(b) = self.bookmarks.borrow().get(index).cloned() else { return };
        self.set_filter(b.filter);
        {
            let mut r = self.request.borrow_mut();
            r.sort = b.sort;
            r.descending = b.descending;
        }
        unsafe {
            self.show_sort();
            // Setting the text starts a search.
            SetWindowTextW(self.edit.get(), wide(&b.text).as_ptr());
            self.command(ID_FOCUS);
        }
    }

    fn command(&self, id: u16) {
        match id {
            ID_EXIT => unsafe { self.exit() },
            ID_FOCUS => unsafe {
                SetFocus(self.edit.get());
                SendMessageW(self.edit.get(), EM_SETSEL, 0, -1);
            },
            ID_REFRESH => self.search(true),
            ID_MENU_BAR => {
                let shown = !self.config.borrow().menu_bar;
                self.config.borrow_mut().menu_bar = shown;
                unsafe { self.show_menu_bar() };
                self.save();
            }
            ID_USAGE => usage::open(&self.pipe, None, None, self.dev, false),
            ID_CHANGES => changes::open(&self.pipe, None, self.dev, false),
            ID_SHOW_USAGE => unsafe { self.show_usage() },
            ID_BROWSE => browse::open(&self.pipe, self.dev, self.window.get(), None, false),
            ID_SHOW_BROWSE => unsafe { self.show_browse() },
            ID_TASKS => tasks::open(&self.pipe, None, false),
            ID_WINDOWS_TASKS => {
                if let Err(e) = replace::open_windows_own() {
                    let text = wide(&format!("Windows' Task Manager did not open: {e}"));
                    unsafe { MessageBoxW(self.window.get(), text.as_ptr(), wide(TITLE).as_ptr(), MB_ICONWARNING) };
                }
            }
            ID_USERS => self.show_users(),
            ID_UPDATE => self.check_for_updates(true),
            ID_SHOW => unsafe { self.show() },
            ID_OPTIONS => unsafe { self.options() },
            ID_SYNTAX => unsafe { syntax::show(self.window.get(), self.offscreen) },
            ID_SORT_NAME => self.sort_by(Sort::Name),
            ID_SORT_PATH => self.sort_by(Sort::Path),
            ID_SORT_SIZE => self.sort_by(Sort::Size),
            ID_SORT_MODIFIED => self.sort_by(Sort::Modified),
            ID_ADD_BOOKMARK => unsafe { self.add_bookmark() },
            ID_ORGANIZE => unsafe { self.organize() },
            ID_RENAME => unsafe { self.rename() },
            ID_SELECT_ALL => unsafe { self.set_state(usize::MAX, LVIS_SELECTED, true) },
            id if (ID_FILTER..ID_FILTER + FILTERS.len() as u16).contains(&id) => {
                self.set_filter((id - ID_FILTER) as usize);
                self.search(false);
            }
            id if (ID_BOOKMARK..ID_BOOKMARK + bookmarks::MAX as u16).contains(&id) => unsafe {
                self.open_bookmark((id - ID_BOOKMARK) as usize)
            },
            _ => unsafe { self.file_command(id) },
        }
    }

    unsafe fn file_command(&self, id: u16) {
        let limit = if id == ID_COPY_NAME || id == ID_COPY_PATH { MAX_SELECTED } else { MAX_IN_MENU };
        let Some(rows) = self.selected_rows(limit) else { return };
        let window = self.window.get();
        let lines = |list: Vec<Vec<u16>>| list.join(&[b'\r' as u16, b'\n' as u16][..]);
        unsafe {
            match id {
                ID_COPY_NAME => copy(window, lines(rows.into_iter().map(|r| r.1).collect())),
                ID_COPY_PATH => copy(window, lines(rows.into_iter().map(|r| r.0).collect())),
                ID_OPEN | ID_OPEN_FOLDER => {
                    if rows.len() > MANY {
                        let question = wide(&format!("Open {} items?", rows.len()));
                        let style = MB_YESNO | MB_ICONQUESTION;
                        if MessageBoxW(window, question.as_ptr(), wide(TITLE).as_ptr(), style) != IDYES {
                            return;
                        }
                    }
                    for (mut path, _) in rows {
                        path.push(0);
                        if id == ID_OPEN {
                            shell(window, &path, null());
                        } else {
                            show_in_folder(&path);
                        }
                    }
                }
                ID_CUT_FILES => {
                    let files: HashSet<Vec<u16>> = rows.iter().map(|r| r.0.clone()).collect();
                    match explorer::Files::new(&terminated(rows)).and_then(|f| f.cut()) {
                        Ok(()) => {
                            let what = if files.len() == 1 { "1 item" } else { &format!("{} items", files.len()) };
                            self.show_cut(files);
                            self.set_status(&format!("{what} cut, to be moved to the folder you paste into"));
                        }
                        Err(e) => self.set_status(&e.to_string()),
                    }
                }
                ID_PROPERTIES | ID_COPY_FILES | ID_DELETE => {
                    let outcome = explorer::Files::new(&terminated(rows)).and_then(|f| match id {
                        ID_PROPERTIES => f.properties(),
                        ID_COPY_FILES => f.copy(),
                        _ => f.delete(window),
                    });
                    if let Err(e) = outcome {
                        self.set_status(&e.to_string());
                    }
                }
                _ => {}
            }
        }
    }

    /// The box for a new name, if it is open.
    unsafe fn name_edit(&self) -> HWND {
        unsafe { SendMessageW(self.list.get(), LVM_GETEDITCONTROL, 0, 0) as HWND }
    }

    /// Lets the user type a new name for the selected file.
    unsafe fn rename(&self) {
        unsafe {
            let Some(index) = self.selected().filter(|_| self.name_edit().is_null()) else { return };
            if self.selected_count() > 1 {
                return self.set_status("select a single file to rename it");
            }
            let list = self.list.get();
            SendMessageW(list, LVM_ENSUREVISIBLE, index, 0);
            let file = self.row(index, |r| (r.folder.clone(), r.name.clone(), r.meta.is_dir));
            let Some((folder, name, is_dir)) = file else { return };
            // The extension is there to change, but seldom meant to be.
            let dot = name.iter().rposition(|&b| b == b'.').filter(|&dot| dot > 0 && !is_dir);
            let stem = to_wide(&name[..dot.unwrap_or(name.len())]).len();
            *self.renaming.borrow_mut() = Some((folder, name, Vec::new()));
            SetFocus(list);
            // Not always on, because a second click on a file would then start this too.
            let style = GetWindowLongPtrW(list, GWL_STYLE);
            SetWindowLongPtrW(list, GWL_STYLE, style | LVS_EDITLABELS as isize);
            let edit = SendMessageW(list, LVM_EDITLABELW, index, 0) as HWND;
            if edit.is_null() {
                SetWindowLongPtrW(list, GWL_STYLE, style);
                return;
            }
            SetWindowSubclass(edit, Some(word_proc), 1, 0);
            SendMessageW(edit, EM_SETSEL, 0, stem as LPARAM);
        }
    }

    /// Takes note of the name that was typed, if any.
    unsafe fn name_typed(&self, typed: *const u16) {
        unsafe {
            let list = self.list.get();
            let style = GetWindowLongPtrW(list, GWL_STYLE);
            SetWindowLongPtrW(list, GWL_STYLE, style & !(LVS_EDITLABELS as isize));
            let mut renaming = self.renaming.borrow_mut();
            if typed.is_null() {
                *renaming = None;
            } else if let Some((.., new)) = &mut *renaming {
                let len = (0..).take_while(|&i| *typed.add(i) != 0).count();
                *new = std::slice::from_raw_parts(typed, len).to_vec();
                // Not from within the list, which is not done yet.
                PostMessageW(self.window.get(), WM_RENAME, 0, 0);
            }
        }
    }

    unsafe fn finish_renaming(&self) {
        let Some((folder, old, typed)) = self.renaming.borrow_mut().take() else { return };
        if typed == to_wide(&old) {
            return;
        }
        let typed = String::from_utf16_lossy(&typed);
        let name = match file_name(&typed) {
            Ok(name) => name.as_bytes(),
            Err(why) => return self.set_status(why),
        };
        let [from, to] = [&old[..], name].map(|n| full_path(&folder, n));
        let lower = |n: &[u8]| String::from_utf8_lossy(n).to_lowercase();
        // Other than a change between upper and lower case.
        let is_taken = lower(&old) != lower(name) && std::fs::symlink_metadata(OsString::from_wide(&to)).is_ok();
        if is_taken {
            return self.set_status("there already is a file of that name");
        }
        let end = |path: Vec<u16>| path.into_iter().chain([0]).collect::<Vec<u16>>();
        match unsafe { explorer::rename(self.window.get(), &end(from), &end(to_wide(name))) } {
            Ok(true) => {
                // Until the service has noticed, which should keep it selected.
                let mut pages = self.pages.borrow_mut();
                let rows = pages.values_mut().flatten();
                rows.filter(|r| r.folder == folder && r.name == old).for_each(|r| r.name = name.to_vec());
                drop(pages);
                self.next_check.set(Instant::now());
                unsafe { InvalidateRect(self.list.get(), null(), 0) };
            }
            Ok(false) => {}
            Err(e) => self.set_status(&e.to_string()),
        }
    }

    unsafe fn drag(&self) {
        let Some(rows) = self.selected_rows(MAX_IN_MENU) else { return };
        let dragged = unsafe { explorer::Files::new(&terminated(rows)).and_then(|f| f.drag(self.window.get())) };
        if let Err(e) = dragged {
            self.set_status(&e.to_string());
        }
    }

    unsafe fn context_menu(&self, mut x: i32, mut y: i32) {
        let Some(index) = self.selected() else { return };
        unsafe {
            // The menu key gives no position, so use the row's.
            if (x, y) == (-1, -1) {
                let mut r = RECT { left: LVIR_LABEL as i32, top: 0, right: 0, bottom: 0 };
                SendMessageW(self.list.get(), LVM_GETITEMRECT, index, &mut r as *mut _ as LPARAM);
                let mut p = POINT { x: r.left, y: r.bottom };
                ClientToScreen(self.list.get(), &mut p);
                (x, y) = (p.x, p.y);
            }
            let Some(rows) = self.selected_rows(MAX_IN_MENU) else { return };
            let pinner = match &rows[..] {
                [(path, _)] => {
                    let path = String::from_utf16_lossy(path);
                    pin::offered(&path).map(|p| (p, path))
                }
                _ => None,
            };
            let window = self.window.get();
            let files = match explorer::Files::new(&terminated(rows)) {
                Ok(f) => f,
                Err(e) => return self.set_status(&e.to_string()),
            };
            let pin_title = pinner.as_ref().map(|(p, _)| p.title());
            let mut common = vec![
                (ID_OPEN_FOLDER, "Open Folder\tCtrl+Enter"),
                (ID_COPY_NAME, "Copy Name"),
                (ID_COPY_PATH, "Copy Full Path\tCtrl+Shift+C"),
                (ID_SHOW_BROWSE, "Show in File &Browser"),
                (ID_SHOW_USAGE, "Show in Disk &Usage"),
                (ID_USERS, "What's Using This?"),
            ];
            common.extend(pin_title.as_deref().map(|t| (ID_PIN, t)));
            common.push((0, ""));
            let menu;
            let id;
            match files.menu() {
                Ok(e) => {
                    menu = popup(&common);
                    if let Err(why) = e.fill(menu, GetMenuItemCount(menu) as u32, self.selected_count() == 1) {
                        self.set_status(&why.to_string());
                    }
                    id = e.track(menu, x, y, window);
                    if id >= explorer::FIRST {
                        if e.is_rename(id) {
                            self.rename();
                        } else if e.verb(id) == "cut" {
                            self.command(ID_CUT_FILES);
                        } else if let Err(why) = e.run(window, id) {
                            self.set_status(&why.to_string());
                        }
                    }
                }
                Err(_) => {
                    let own = [
                        (ID_OPEN, "&Open\tEnter"),
                        (ID_CUT_FILES, "Cu&t\tCtrl+X"),
                        (ID_COPY_FILES, "&Copy\tCtrl+C"),
                        (ID_DELETE, "&Delete\tDel"),
                        (0, ""),
                        (ID_PROPERTIES, "P&roperties\tAlt+Enter"),
                    ];
                    menu = popup(&[&common[..], &own].concat());
                    let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON;
                    id = TrackPopupMenu(menu, flags, x, y, 0, window, null()) as u32;
                }
            }
            match pinner {
                Some((pinner, path)) if id == ID_PIN as u32 => pinner.pin(path),
                _ if (1..explorer::FIRST).contains(&id) => self.command(id as u16),
                _ => {}
            }
            DestroyMenu(menu);
        }
    }

    unsafe fn notify(&self, header: *const NMHDR) -> LRESULT {
        unsafe {
            let code = (*header).code;
            let from_list = (*header).hwndFrom == self.list.get();
            match code {
                LVN_GETDISPINFOW if from_list => {
                    let item = &mut (*(header as *mut NMLVDISPINFOW)).item;
                    let index = item.iItem as usize;
                    if item.mask & LVIF_TEXT != 0 && item.cchTextMax > 0 {
                        let text = self.cell(index, item.iSubItem);
                        let n = text.len().min(item.cchTextMax as usize - 1);
                        std::ptr::copy_nonoverlapping(text.as_ptr(), item.pszText, n);
                        *item.pszText.add(n) = 0;
                    }
                    if item.mask & LVIF_IMAGE != 0 {
                        item.iImage = self.icon(index);
                    }
                    if item.mask & LVIF_STATE != 0 && self.is_cut(index) {
                        item.state |= LVIS_CUT;
                    }
                }
                NM_CUSTOMDRAW if from_list => {
                    return self.custom_draw(&mut *(header as *mut NMLVCUSTOMDRAW)) as LRESULT;
                }
                HDN_DIVIDERDBLCLICKW | HDN_DIVIDERDBLCLICKA => {
                    // The list acts on this only afterwards.
                    let column = (*(header as *const NMHEADERW)).iItem;
                    PostMessageW(self.window.get(), WM_FITTED, column as usize, 0);
                }
                LVN_ITEMCHANGED | LVN_ODSTATECHANGED if from_list && !self.selected_soon.replace(true) => {
                    PostMessageW(self.window.get(), WM_SELECTED, 0, 0);
                }
                LVN_COLUMNCLICK if from_list => match (*(header as *const NMLISTVIEW)).iSubItem {
                    NAME => self.sort_by(Sort::Name),
                    PATH => self.sort_by(Sort::Path),
                    SIZE => self.sort_by(Sort::Size),
                    MODIFIED => self.sort_by(Sort::Modified),
                    _ => {}
                },
                LVN_BEGINDRAG | LVN_BEGINRDRAG if from_list => self.drag(),
                LVN_ENDLABELEDITW if from_list => self.name_typed((*(header as *const NMLVDISPINFOW)).item.pszText),
                // Ctrl+Enter and Alt+Enter are handled as menu shortcuts.
                NM_DBLCLK | NM_RETURN if from_list => self.command(ID_OPEN),
                LVN_KEYDOWN if from_list => {
                    let control = GetKeyState(VK_CONTROL as i32) < 0;
                    let shift = GetKeyState(VK_SHIFT as i32) < 0;
                    // The structure is packed, so its field must be copied out.
                    let key = (*(header as *const NMLVKEYDOWN)).wVKey;
                    match key {
                        VK_TAB => self.command(ID_FOCUS),
                        VK_DELETE if !shift && !control => self.command(ID_DELETE),
                        k if k == b'C' as u16 && control && !shift => self.command(ID_COPY_FILES),
                        k if k == b'X' as u16 && control && !shift => self.command(ID_CUT_FILES),
                        k if k == b'A' as u16 && control => self.command(ID_SELECT_ALL),
                        VK_ESCAPE => {
                            self.deselect();
                            self.command(ID_FOCUS);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            0
        }
    }

    /// Keys typed in the search box that act on the list. Returns whether the key was used.
    unsafe fn edit_key(&self, key: u16) -> bool {
        unsafe {
            match key {
                VK_DOWN | VK_UP | VK_NEXT | VK_PRIOR => {
                    if self.count.get() > 0 {
                        SetFocus(self.list.get());
                        if self.selected().is_none() {
                            self.select(0);
                        } else {
                            SendMessageW(self.list.get(), WM_KEYDOWN, key as usize, 0);
                        }
                    }
                    true
                }
                VK_TAB => {
                    SetFocus(self.list.get());
                    true
                }
                // With no text selected, these can only mean the files.
                k if k == b'C' as u16 || k == b'X' as u16 => {
                    let down = |k: u16| GetKeyState(k as i32) < 0;
                    let (mut from, mut to) = (0u32, 0u32);
                    SendMessageW(self.edit.get(), EM_GETSEL, &raw mut from as usize, &raw mut to as LPARAM);
                    let only_control = down(VK_CONTROL) && !down(VK_SHIFT) && !down(VK_MENU);
                    if !only_control || from != to || self.selected().is_none() {
                        return false;
                    }
                    self.command(if k == b'C' as u16 { ID_COPY_FILES } else { ID_CUT_FILES });
                    true
                }
                VK_RETURN => {
                    if self.selected().is_none() && self.count.get() > 0 {
                        SetFocus(self.list.get());
                        self.select(0);
                    } else {
                        self.command(ID_OPEN);
                    }
                    true
                }
                VK_ESCAPE => {
                    if GetWindowTextLengthW(self.edit.get()) > 0 {
                        SetWindowTextW(self.edit.get(), wide("").as_ptr());
                    } else {
                        self.close();
                    }
                    true
                }
                _ => false,
            }
        }
    }

    /// Whether a place on the screen is on the column headers.
    unsafe fn is_on_header(&self, x: i32, y: i32) -> bool {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            GetWindowRect(SendMessageW(self.list.get(), LVM_GETHEADER, 0, 0) as HWND, &mut r);
            PtInRect(&r, POINT { x, y }) != 0
        }
    }

    /// Opens Disk Usage at the selected folder, or at the folder of the selected file.
    unsafe fn show_usage(&self) {
        let Some(index) = self.selected() else { return };
        let Some((folder, name, is_dir)) = self.row(index, |r| (r.folder.clone(), r.name.clone(), r.meta.is_dir))
        else {
            return;
        };
        let path = String::from_utf16_lossy(&full_path(&folder, &name));
        let folder = String::from_utf8_lossy(&folder).into_owned();
        match is_dir {
            true => usage::open(&self.pipe, Some(&path), None, self.dev, false),
            false => usage::open(&self.pipe, Some(&folder), Some(&path), self.dev, false),
        }
    }

    /// Opens the Task Manager with whatever has the selected file or folder open.
    fn show_users(&self) {
        let Some(index) = self.selected() else { return };
        let Some((folder, name)) = self.row(index, |r| (r.folder.clone(), r.name.clone())) else { return };
        tasks::show_users(&self.pipe, &String::from_utf16_lossy(&full_path(&folder, &name)));
    }

    /// Opens a folder window with the selected file in it.
    unsafe fn show_browse(&self) {
        let Some(index) = self.selected() else { return };
        let Some((folder, name)) = self.row(index, |r| (r.folder.clone(), r.name.clone())) else { return };
        let path = String::from_utf16_lossy(&full_path(&folder, &name));
        browse::open(&self.pipe, self.dev, self.window.get(), Some(&path), false);
    }

    /// Shows the search box with this text and its results.
    unsafe fn search_for(&self, text: &str) {
        unsafe {
            self.show();
            SetWindowTextW(self.edit.get(), wide(text).as_ptr());
            SendMessageW(self.edit.get(), EM_SETSEL, text.len(), text.len() as LPARAM);
        }
    }
}

/// Saves a picture of a window as a bitmap file.
unsafe fn shoot(window: HWND, file: &str) {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        GetWindowRect(window, &mut r);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(dc, bitmap);
        RedrawWindow(window, null(), null_mut(), RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN);
        PrintWindow(window, dc, 0);
        SelectObject(dc, old);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = h;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        GetDIBits(dc, bitmap, 0, h as u32, pixels.as_mut_ptr().cast(), &mut info, DIB_RGB_COLORS);
        let mut out = b"BM".to_vec();
        out.extend((54 + pixels.len() as u32).to_le_bytes());
        out.extend([0; 4]);
        out.extend(54u32.to_le_bytes());
        let header = &info.bmiHeader as *const _ as *const u8;
        out.extend_from_slice(std::slice::from_raw_parts(header, 40));
        out.extend(pixels);
        let _ = std::fs::write(file, out);
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(null_mut(), screen);
    }
}

/// Adds issai to Claude or takes it out, in the background because Claude Code takes a moment.
/// Says how it went, or with `!tell` only what went wrong.
fn connect_claude(on: bool, guard: bool, tell: bool) {
    std::thread::spawn(move || {
        let outcome = crate::mcp::connect(on, guard);
        let text = if !outcome.problems.is_empty() {
            outcome.problems.join("\n")
        } else if !on || !tell {
            return;
        } else if outcome.changed.is_empty() {
            "Neither Claude Code nor Claude Desktop was found for this account. Once one of them is installed, \
             turn this off and on again."
                .into()
        } else {
            let when: Vec<&str> = [
                ("Claude Code", "Claude Code in new conversations"),
                ("Claude Desktop", "Claude Desktop once it is restarted"),
            ]
            .iter()
            .filter(|(app, _)| outcome.changed.contains(app))
            .map(|(_, when)| *when)
            .collect();
            format!("Claude can now use issai: {}.", when.join(", and "))
        };
        let icon = if outcome.problems.is_empty() { MB_ICONINFORMATION } else { MB_ICONWARNING };
        unsafe { MessageBoxW(null_mut(), wide(&text).as_ptr(), wide(TITLE).as_ptr(), icon | MB_SETFOREGROUND) };
    });
}

/// In the background, as Windows asks the user about it first.
fn replace_task_manager(on: bool) {
    std::thread::spawn(move || {
        let Err(e) = replace::set_asking(on) else { return };
        if e.raw_os_error() != Some(ERROR_CANCELLED as i32) {
            let what = if on { "was not replaced" } else { "was not brought back" };
            let text = wide(&format!("Windows' Task Manager {what}: {e}"));
            let style = MB_ICONWARNING | MB_SETFOREGROUND;
            unsafe { MessageBoxW(null_mut(), text.as_ptr(), wide(TITLE).as_ptr(), style) };
        }
    });
}

fn terminated(rows: Vec<(Vec<u16>, Vec<u16>)>) -> Vec<Vec<u16>> {
    let end = |(mut path, _): (Vec<u16>, Vec<u16>)| {
        path.push(0);
        path
    };
    rows.into_iter().map(end).collect()
}

unsafe fn window_text(window: HWND) -> String {
    unsafe {
        let mut buf = vec![0u16; GetWindowTextLengthW(window) as usize + 1];
        let n = GetWindowTextW(window, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

unsafe fn copy(owner: HWND, mut text: Vec<u16>) {
    text.push(0);
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, text.len() * 2);
        if memory.is_null() {
            return;
        }
        let to = GlobalLock(memory) as *mut u16;
        std::ptr::copy_nonoverlapping(text.as_ptr(), to, text.len());
        GlobalUnlock(memory);
        let mut given = false;
        // Another program may have it open for a moment, such as one that keeps what is copied.
        let opened = (0..10).any(|i| {
            if i > 0 {
                std::thread::sleep(Duration::from_millis(10));
            }
            OpenClipboard(owner) != 0
        });
        if opened {
            EmptyClipboard();
            // On success the clipboard owns the memory.
            given = !SetClipboardData(CF_UNICODETEXT as u32, memory).is_null();
            CloseClipboard();
        }
        if !given {
            GlobalFree(memory);
        }
    }
}

/// `path` must be NUL-terminated. A null verb means the default action.
unsafe fn shell(owner: HWND, path: &[u16], verb: *const u16) {
    let folder = folder_of(path);
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_INVOKEIDLIST;
        info.hwnd = owner;
        info.lpVerb = verb;
        info.lpFile = path.as_ptr();
        info.lpDirectory = folder.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut info);
    }
}

/// Ends issai, as its Exit does.
fn quit() {
    with_app(|a| unsafe { PostMessageW(a.window.get(), WM_EXIT, 0, 0) });
}

/// Shows the main window with a search.
fn search_for(text: &str) {
    with_app(|a| unsafe { a.search_for(text) });
}

unsafe fn show_in_folder(path: &[u16]) {
    if integrate::side::reveal(path) {
        return;
    }
    unsafe {
        let mut item = null_mut();
        if SHParseDisplayName(path.as_ptr(), null_mut(), &mut item, 0, null_mut()) >= 0 {
            SHOpenFolderAndSelectItems(item, 0, null(), 0);
            CoTaskMemFree(item as *const _);
        }
    }
}

/// What Ctrl+Backspace should do.
unsafe fn delete_word(edit: HWND) {
    unsafe {
        let (mut start, mut end) = (0u32, 0u32);
        SendMessageW(edit, EM_GETSEL, &raw mut start as usize, &raw mut end as LPARAM);
        if start == end {
            let text: Vec<u16> = window_text(edit).encode_utf16().collect();
            let start = word_start(&text, text.len().min(end as usize));
            SendMessageW(edit, EM_SETSEL, start, end as LPARAM);
        }
        SendMessageW(edit, EM_REPLACESEL, 1, wide("").as_ptr() as LPARAM);
    }
}

/// For text boxes in general.
unsafe extern "system" fn word_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        // Ctrl+Backspace, which would insert just that.
        if message == WM_CHAR && wparam == 0x7F {
            delete_word(window);
            return 0;
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

/// For the search box.
unsafe extern "system" fn edit_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match message {
            WM_KEYDOWN if with_app(|a| a.edit_key(wparam as u16)) == Some(true) => return 0,
            // These would only beep.
            WM_CHAR if [VK_RETURN, VK_ESCAPE, VK_TAB].contains(&(wparam as u16)) => return 0,
            // There is nothing to scroll in here.
            WM_MOUSEWHEEL => {
                let list = with_app(|a| a.list.get()).unwrap_or(null_mut());
                return SendMessageW(list, message, wparam, lparam);
            }
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

unsafe extern "system" fn explorer_in_front(_: HWINEVENTHOOK, _: u32, window: HWND, _: i32, _: i32, _: u32, _: u32) {
    with_app(|a| unsafe { a.in_front(window) });
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if let Some(r) =
            theme::menu_bar(window, message, wparam, lparam).or_else(|| theme::control_color(window, message, wparam))
        {
            return r;
        }
        if message == WM_SETTINGCHANGE {
            theme::setting_changed(lparam);
            integrate::side::look_again();
        }
        match message {
            WM_EVENT => {
                let event = Box::from_raw(lparam as *mut Event);
                with_app(|a| a.handle(*event));
                return 0;
            }
            WM_RENAME => {
                with_app(|a| a.finish_renaming());
                return 0;
            }
            WM_FITTED => {
                with_app(|a| a.fit_bold(wparam as i32));
                return 0;
            }
            WM_SELECTED => {
                with_app(|a| {
                    a.selected_soon.set(false);
                    if !a.failed.get() {
                        a.show_status();
                    }
                });
                return 0;
            }
            WM_ERASEBKGND => {
                if let Some(below) = with_app(|a| look::bar(window, a.font.get()).below) {
                    return look::erase(window, wparam, below);
                }
            }
            // Alt shows the menus for as long as they are used. With the space bar it is another menu.
            WM_SYSCOMMAND if wparam & 0xFFF0 == SC_KEYMENU as usize && lparam != ' ' as LPARAM => {
                let hidden = with_app(|a| a.menu_bar).filter(|_| GetMenu(window).is_null());
                if let Some(bar) = hidden {
                    SetMenu(window, bar);
                    let result = DefWindowProcW(window, message, wparam, lparam);
                    // Unless that was what was chosen.
                    if with_app(|a| a.config.borrow().menu_bar) == Some(false) {
                        SetMenu(window, null_mut());
                    }
                    return result;
                }
            }
            WM_SIZE => {
                with_app(|a| {
                    let minimized = wparam == SIZE_MINIMIZED as usize;
                    if a.minimized.replace(minimized) != minimized {
                        // Nothing to keep up to date.
                        match minimized {
                            true => KillTimer(window, TIMER),
                            false => SetTimer(window, TIMER, TICK_MS, None) as i32,
                        };
                    }
                    a.layout();
                });
                return 0;
            }
            WM_DPICHANGED => {
                with_app(|a| {
                    a.remember_columns();
                    a.dpi.set((wparam & 0xFFFF) as u32);
                    let r = &*(lparam as *const RECT);
                    let (w, h) = (r.right - r.left, r.bottom - r.top);
                    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
                    SetWindowPos(window, null_mut(), r.left, r.top, w, h, flags);
                    a.apply_dpi();
                });
                return 0;
            }
            WM_TIMER if wparam == TIMER => {
                with_app(|a| a.tick());
                return 0;
            }
            WM_TIMER if wparam == updates::TIMER => {
                with_app(|a| a.update_timer());
                return 0;
            }
            updates::WM_UPDATE => {
                let event = Box::from_raw(lparam as *mut updates::Event);
                with_app(|a| a.update_event(*event));
                return 0;
            }
            WM_TIMER if wparam == SHOT_TIMER => {
                with_app(|a| {
                    if let Some(file) = &a.shot {
                        if browse::is_open() {
                            browse::shoot(file)
                        } else if usage::is_visible() {
                            usage::shoot(file)
                        } else if changes::is_visible() {
                            changes::shoot(file)
                        } else if tasks::is_visible() {
                            tasks::shoot(file)
                        } else {
                            shoot(window, file)
                        }
                    }
                });
                DestroyWindow(window);
                return 0;
            }
            WM_COMMAND => {
                let (id, code) = (wparam as u16, (wparam >> 16) as u32);
                if id == ID_EDIT {
                    if code == EN_CHANGE {
                        with_app(|a| a.search(false));
                    }
                } else if lparam == 0 {
                    with_app(|a| a.command(id));
                } else if code == BN_CLICKED {
                    with_app(|a| match id {
                        look::ID_PLACES => look::places_menu(window),
                        ID_MORE => a.open_menus(),
                        ID_FILTERS => a.open_filters(),
                        _ => {}
                    });
                }
                return 0;
            }
            WM_CLIPBOARDUPDATE => {
                with_app(|a| a.clipboard_changed());
                return 0;
            }
            WM_NOTIFY => {
                if let Some(result) = with_app(|a| a.notify(lparam as *const NMHDR)) {
                    return result;
                }
            }
            WM_CONTEXTMENU => {
                let list = with_app(|a| a.list.get()).unwrap_or(null_mut());
                if wparam as HWND == list {
                    let (x, y) = (lparam as i16 as i32, (lparam >> 16) as i16 as i32);
                    with_app(|a| {
                        if !a.is_on_header(x, y) {
                            a.context_menu(x, y);
                        }
                    });
                    return 0;
                }
            }
            WM_ACTIVATE => {
                with_app(|a| {
                    if wparam & 0xFFFF == WA_INACTIVE as usize {
                        let focus = GetFocus();
                        a.left_list.set(focus == a.list.get() || IsChild(a.list.get(), focus) != 0);
                    } else {
                        a.next_check.set(Instant::now());
                    }
                });
            }
            WM_SETFOCUS => {
                with_app(|a| SetFocus(if a.left_list.get() { a.list.get() } else { a.edit.get() }));
                return 0;
            }
            WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR => {
                if let Some(result) = explorer::forward(message, wparam, lparam) {
                    return result;
                }
            }
            WM_SHOW => {
                with_app(|a| a.show());
                return 0;
            }
            WM_BROWSE_TO => {
                let path = Box::from_raw(lparam as *mut String);
                with_app(|a| browse::open(&a.pipe, a.dev, window, Some(&path), false));
                return 0;
            }
            WM_HOTKEY if wparam == EXPLORER_HOTKEY as usize => {
                with_app(|a| launch::find_in(GetForegroundWindow(), &a.pipe, a.dev, a.offscreen));
                return 0;
            }
            n if n == integrate::side::message() => {
                with_app(|a| integrate::side::fill(wparam as HWND, &a.pipe));
                return 0;
            }
            WM_EXPLORER_CRASHED => {
                with_app(|a| a.explorer_crashed());
                return 0;
            }
            WM_ENTRY_CRASHED => {
                with_app(|a| a.entry_crashed());
                return 0;
            }
            WM_HOTKEY => {
                with_app(|a| a.toggle());
                return 0;
            }
            winkeys::WM_WIN_KEY => {
                with_app(|a| {
                    if wparam == b'S' as usize {
                        a.toggle();
                    } else if wparam == VK_ESCAPE as usize {
                        tasks::open(&a.pipe, None, a.offscreen);
                    } else {
                        browse::open(&a.pipe, a.dev, window, None, false);
                    }
                });
                return 0;
            }
            tray::WM_TRAY => {
                match lparam as u32 {
                    WM_LBUTTONUP => with_app(|a| a.show()),
                    WM_RBUTTONUP => with_app(|a| a.tray_menu()),
                    NIN_BALLOONUSERCLICK => with_app(|a| a.update_clicked()),
                    _ => None,
                };
                return 0;
            }
            WM_CLOSE => {
                with_app(|a| a.close());
                return 0;
            }
            WM_COPYDATA => {
                let data = &*(lparam as *const COPYDATASTRUCT);
                let known = [COPY_TASKS, COPY_BROWSE, COPY_USAGE, COPY_CHANGES, COPY_USING, COPY_SEARCH, COPY_FIND];
                if known.contains(&data.dwData) {
                    let text = copied_text(data);
                    let path = Some(text.as_str()).filter(|p| !p.is_empty());
                    with_app(|a| match data.dwData {
                        COPY_TASKS => tasks::open(&a.pipe, path, false),
                        COPY_FIND => a.search_for(&text),
                        COPY_BROWSE => browse::open(&a.pipe, a.dev, window, path, false),
                        COPY_USAGE => usage::open(&a.pipe, path, None, a.dev, false),
                        COPY_CHANGES => changes::open(&a.pipe, path, a.dev, false),
                        COPY_USING => tasks::show_users(&a.pipe, &text),
                        _ => a.search_for(&integrate::search_in(&text)),
                    });
                    return 1;
                }
            }
            WM_USAGE_CLOSED => {
                with_app(|a| {
                    let gone = IsWindowVisible(window) == 0 && !is_anything_open();
                    if gone && !a.config.borrow().background {
                        DestroyWindow(window);
                    }
                });
                return 0;
            }
            WM_EXIT => {
                with_app(|a| a.exit());
                return 0;
            }
            WM_ENDSESSION if wparam != 0 => {
                with_app(|a| a.remember());
                return 0;
            }
            WM_DESTROY => {
                with_app(|a| {
                    if !a.dev {
                        tray::remove(window);
                    }
                });
                PostQuitMessage(0);
                return 0;
            }
            // Explorer restarted, and the icon went with it.
            m if m == taskbar_created() => {
                with_app(|a| {
                    if !a.dev {
                        tray::add(window);
                        integrate::arrive::visit_taskbar(window, WM_EXPLORER_CRASHED);
                    }
                });
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}
