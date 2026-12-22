//! The Quick Launcher: a box that opens over everything else, to start apps, switch to windows,
//! and find files and settings by a few letters. What was picked before comes first.
//!
//! The window is made once and only hidden, so that it is there at once. While hidden, nothing
//! of it runs.
//!
//! Over a window of Windows Explorer, Ctrl+F opens the same box for what is in the folder shown
//! there.

mod apps;
mod draw;
mod files;
mod fixed;
mod learn;
mod math;
mod rank;
mod run;
mod windows;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant, UNIX_EPOCH};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::browse::pictures::{Done, Job, Key, Kind, Picture, Pictures};
use super::integrate::{search_in, window};
use super::{theme, wide};
use apps::App;
use files::{File, Files};
use fixed::{COMMANDS, Command, SETTINGS};
use learn::Memory;
use rank::{Name, Typed, fit};
use windows::Open;

const CLASS: &str = "issai-launch";
const HOTKEY: i32 = 2;
const WM_LAUNCH: u32 = WM_APP + 1;
/// For tests: how long the last key or the last opening took until it was on screen, in
/// microseconds.
const WM_TOOK: u32 = WM_APP + 2;
const ID_EDIT: usize = 1;

// At 96 DPI.
const WIDTH: i32 = 680;
const INPUT: i32 = 60;
const ROW: i32 = 50;
const FOOT: i32 = 32;
const GAP: i32 = 8;
const ICON: i32 = 32;
/// Rows on screen at once, and in all.
const SHOWN: usize = 8;
const MOST: usize = 30;
const SUGGESTED: usize = 6;

/// Apps come and go, but not while the box is open.
const APPS_AGE: Duration = Duration::from_secs(600);
/// How long Explorer may take to say what it shows. Without an answer, everything is searched.
const EXPLORER_ANSWERS: Duration = Duration::from_millis(500);
/// Icons kept, each of a few kilobytes.
const MOST_ICONS: usize = 300;

enum Event {
    /// On other virtual desktops, for when the box was shown for the given time.
    Windows(u64, Vec<Open>),
    Apps(Vec<App>),
    Files(u64, Vec<File>),
    Picture(Done),
}

#[derive(Clone)]
enum Action {
    /// By what Windows starts it by, and its program.
    App(String, String),
    File(Vec<u16>),
    /// A file or a folder to go to in the Explorer window the box is over.
    Found(Vec<u16>, bool),
    Window(isize),
    Setting(&'static str),
    Command(Command),
    Copy(String),
    Web(String),
    /// Shows everything with that in its name, in issai's window.
    Search(String),
}

#[derive(Clone)]
enum Icon {
    /// What Windows shows for this.
    Of(Arc<[u16]>),
    Symbol(char),
}

#[derive(Clone)]
struct Item {
    /// What it is remembered by. `None` for what is different each time.
    id: Option<u64>,
    title: String,
    /// What matched in the title.
    marks: Vec<Range<usize>>,
    about: String,
    kind: &'static str,
    icon: Icon,
    action: Action,
    score: f32,
}

impl Item {
    /// Whether it does the same. Windows of one program are remembered as one.
    fn is_same(&self, other: &Self) -> bool {
        match (&self.action, &other.action) {
            (Action::Window(a), Action::Window(b)) => a == b,
            (Action::File(a) | Action::Found(a, _), Action::File(b) | Action::Found(b, _)) => a == b,
            _ => self.id.is_some() && self.id == other.id,
        }
    }
}

/// What is searched instead of everything there is.
struct Scope {
    /// The window of Explorer that shows the folder.
    window: isize,
    /// Empty for This PC and the like, which hold everything.
    folder: String,
}

impl Scope {
    fn cue(&self) -> String {
        let name = self.folder.trim_end_matches('\\').rsplit('\\').next().unwrap_or_default();
        if name.is_empty() { "Search all files".into() } else { format!("Search in {name}") }
    }

    /// Where something is, seen from the folder.
    fn within<'a>(&self, folder: &'a str) -> &'a str {
        let start = self.folder.trim_end_matches('\\').len();
        if start == 0 {
            return folder;
        }
        match folder.get(start..).map(|f| f.trim_start_matches('\\')) {
            Some("") | None => "In this folder",
            Some(below) => below,
        }
    }
}

#[derive(Default)]
struct Look {
    dpi: Cell<i32>,
    input: Cell<isize>,
    title: Cell<isize>,
    bold: Cell<isize>,
    small: Cell<isize>,
    symbol: Cell<isize>,
}

struct Launcher {
    window: HWND,
    edit: Cell<HWND>,
    pipe: String,
    dev: bool,
    offscreen: bool,
    look: Look,
    apps: RefCell<Vec<App>>,
    apps_read: Cell<Option<Instant>>,
    settings: Vec<(Name, Vec<Name>)>,
    commands: Vec<(Name, Vec<Name>)>,
    open: RefCell<Vec<Open>>,
    memory: RefCell<Memory>,
    files: Files,
    found: RefCell<Vec<File>>,
    scope: RefCell<Option<Scope>>,
    /// The number of the latest question for files.
    asked: Cell<u64>,
    /// How often the box was shown or hidden.
    round: Cell<u64>,
    items: RefCell<Vec<Item>>,
    chosen: Cell<usize>,
    /// Moved by hand since the last key, so that nothing may take its place.
    moved: Cell<bool>,
    top: Cell<usize>,
    /// What has to be confirmed by pressing Enter again.
    sure: Cell<Option<u64>>,
    pictures: Pictures,
    icons: RefCell<HashMap<Arc<[u16]>, Option<Picture>>>,
    icons_asked: RefCell<HashSet<Arc<[u16]>>>,
    before: Cell<HWND>,
    /// Where the mouse was when the box opened: only moving it chooses something.
    mouse: Cell<(i32, i32)>,
    /// What opens it.
    keys: Cell<&'static str>,
    took: Cell<Duration>,
    worked: Cell<Duration>,
}

thread_local! {
    static LAUNCHER: RefCell<Option<Rc<Launcher>>> = const { RefCell::new(None) };
}

fn with<T>(f: impl FnOnce(&Launcher) -> T) -> Option<T> {
    let launcher = LAUNCHER.with(|l| l.borrow().clone())?;
    Some(f(&launcher))
}

fn now() -> u32 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_secs() as u32
}

/// Makes it ready, for Alt+Space to open it.
pub fn prepare(pipe: &str, dev: bool, offscreen: bool) {
    if is_ready() {
        return;
    }
    if LAUNCHER.with(|l| l.borrow().is_none()) {
        unsafe { create(pipe, dev, offscreen) };
    }
    with(|l| {
        l.read_apps();
        unsafe {
            // So that the first time is as quick as the others.
            l.place();
            l.update(false);
            if !offscreen {
                // Where another program has registered it, issai sees the keys before that one does.
                if RegisterHotKey(l.window, HOTKEY, MOD_ALT | MOD_NOREPEAT, VK_SPACE as u32) == 0 {
                    super::winkeys::set_launcher(l.window);
                }
                l.keys.set("Alt+Space");
            }
        }
    });
}

/// Nothing opens it any more.
pub fn rest() {
    with(|l| unsafe {
        l.hide(true);
        UnregisterHotKey(l.window, HOTKEY);
        super::winkeys::set_launcher(null_mut());
        l.keys.set("");
    });
}

/// Whether there are keys that open it.
pub fn is_ready() -> bool {
    with(|l| !l.keys.get().is_empty()) == Some(true)
}

pub fn toggle() {
    with(|l| unsafe { if IsWindowVisible(l.window) != 0 { l.hide(true) } else { l.show() } });
}

/// Opens it for what is in the folder that a window of Explorer shows, or closes it again.
pub fn find_in(explorer: HWND, pipe: &str, dev: bool, offscreen: bool) {
    if LAUNCHER.with(|l| l.borrow().is_none()) {
        unsafe { create(pipe, dev, offscreen) };
    }
    let open = with(|l| unsafe { IsWindowVisible(l.window) != 0 });
    if open != Some(false) {
        with(|l| unsafe { l.hide(true) });
        return;
    }
    let folder = window::ask(explorer, EXPLORER_ANSWERS, |w| unsafe { w.folder() }).flatten();
    let folder = folder.map(|f| String::from_utf16_lossy(&f)).unwrap_or_default();
    show_for(explorer, folder);
}

/// Opens it for what is in a folder, which need not be on screen when trying this out.
pub fn show_for(explorer: HWND, folder: String) {
    with(|l| unsafe {
        *l.scope.borrow_mut() = Some(Scope { window: explorer as isize, folder });
        l.show();
    });
}

fn poster(window: HWND) -> impl Fn(Event) + Clone + Send + Sync + 'static {
    let window = window as isize;
    move |event| unsafe {
        let boxed = Box::into_raw(Box::new(event));
        if PostMessageW(window as HWND, WM_LAUNCH, 0, boxed as LPARAM) == 0 {
            drop(Box::from_raw(boxed));
        }
    }
}

unsafe fn create(pipe: &str, dev: bool, offscreen: bool) {
    unsafe {
        let name = wide(CLASS);
        let instance = GetModuleHandleW(null());
        let mut class: WNDCLASSEXW = std::mem::zeroed();
        class.cbSize = size_of::<WNDCLASSEXW>() as u32;
        class.style = CS_DROPSHADOW;
        class.lpfnWndProc = Some(window_proc);
        class.hInstance = instance;
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.lpszClassName = name.as_ptr();
        RegisterClassExW(&class);
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            name.as_ptr(),
            wide("Quick Launcher - issai").as_ptr(),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            WIDTH,
            INPUT,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            return;
        }
        // There at once rather than faded in, and with round corners where Windows has them.
        let (on, round) = (1u32, 2u32);
        DwmSetWindowAttribute(window, DWMWA_TRANSITIONS_FORCEDISABLED as u32, (&raw const on).cast(), 4);
        DwmSetWindowAttribute(window, DWMWA_WINDOW_CORNER_PREFERENCE as u32, (&raw const round).cast(), 4);

        let post = poster(window);
        let files = Files::start(pipe.to_string(), {
            let post = post.clone();
            move |id, found| post(Event::Files(id, found))
        });
        let names = |title: &str, words: &str| (Name::new(title), vec![Name::new(words)]);
        // Tests learn nothing for the real one.
        let folder = if offscreen { Some(std::env::temp_dir()) } else { super::config::folder() };
        let memory = folder.map(|f| f.join("launch.dat"));
        let launcher = Launcher {
            window,
            edit: Cell::new(null_mut()),
            pipe: pipe.into(),
            dev,
            offscreen,
            look: Look::default(),
            apps: RefCell::default(),
            apps_read: Cell::new(None),
            settings: SETTINGS.iter().map(|s| names(s.0, s.1)).collect(),
            commands: COMMANDS.iter().map(|c| names(c.0, c.1)).collect(),
            open: RefCell::default(),
            memory: RefCell::new(Memory::load(memory)),
            files,
            found: RefCell::default(),
            scope: RefCell::default(),
            asked: Cell::new(0),
            round: Cell::new(0),
            items: RefCell::default(),
            chosen: Cell::new(0),
            moved: Cell::new(false),
            top: Cell::new(0),
            sure: Cell::new(None),
            pictures: Pictures::start(move |d| post(Event::Picture(d))),
            icons: RefCell::default(),
            icons_asked: RefCell::default(),
            before: Cell::new(null_mut()),
            mouse: Cell::new((0, 0)),
            keys: Cell::new(""),
            took: Cell::new(Duration::ZERO),
            worked: Cell::new(Duration::ZERO),
        };
        LAUNCHER.with(|l| *l.borrow_mut() = Some(Rc::new(launcher)));
        with(|l| l.create_edit());
        theme::apply(window);
    }
}

impl Launcher {
    fn scaled(&self, n: i32) -> i32 {
        n * self.look.dpi.get().max(96) / 96
    }

    unsafe fn create_edit(&self) {
        unsafe {
            let edit = CreateWindowExW(
                0,
                wide("EDIT").as_ptr(),
                null(),
                WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL as u32,
                0,
                0,
                10,
                10,
                self.window,
                ID_EDIT as HMENU,
                GetModuleHandleW(null()),
                null(),
            );
            self.edit.set(edit);
            SetWindowSubclass(edit, Some(edit_proc), 1, 0);
            SendMessageW(edit, EM_LIMITTEXT, 200, 0);
        }
    }

    unsafe fn set_dpi(&self, dpi: i32) {
        if self.look.dpi.replace(dpi) == dpi {
            return;
        }
        unsafe {
            self.make_fonts();
            let (edit, font) = (self.edit.get(), self.look.input.get() as HFONT);
            SendMessageW(edit, WM_SETFONT, font as usize, 0);
            let dc = GetDC(edit);
            let old = SelectObject(dc, font);
            let mut metrics: TEXTMETRICW = std::mem::zeroed();
            GetTextMetricsW(dc, &mut metrics);
            SelectObject(dc, old);
            ReleaseDC(edit, dc);
            let top = (self.scaled(INPUT) - metrics.tmHeight) / 2;
            MoveWindow(edit, self.scaled(54), top, self.scaled(WIDTH - 54 - 18), metrics.tmHeight, 1);
        }
        // Other sizes are needed now.
        self.icons.borrow_mut().clear();
        self.icons_asked.borrow_mut().clear();
    }

    /// Looks for windows on other virtual desktops, without waiting for Explorer.
    fn find_elsewhere(&self, hidden: Vec<isize>) {
        static ASKING: AtomicBool = AtomicBool::new(false);
        // One that got no answer yet is enough.
        if hidden.is_empty() || ASKING.swap(true, Relaxed) {
            return;
        }
        let (post, round) = (poster(self.window), self.round.get());
        std::thread::spawn(move || unsafe {
            CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
            let found = windows::elsewhere(&hidden);
            CoUninitialize();
            ASKING.store(false, Relaxed);
            if !found.is_empty() {
                post(Event::Windows(round, found));
            }
        });
    }

    fn read_apps(&self) {
        if self.apps_read.get().is_some_and(|t| t.elapsed() < APPS_AGE) {
            return;
        }
        self.apps_read.set(Some(Instant::now()));
        let post = poster(self.window);
        std::thread::spawn(move || unsafe {
            CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
            let all = apps::list(now());
            CoUninitialize();
            post(Event::Apps(all));
        });
    }

    /// On the screen with the mouse, a bit above the middle.
    unsafe fn place(&self) {
        unsafe {
            let mut at = POINT { x: 0, y: 0 };
            GetCursorPos(&mut at);
            let monitor = match &*self.scope.borrow() {
                Some(s) => MonitorFromWindow(s.window as HWND, MONITOR_DEFAULTTONEAREST),
                None => MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST),
            };
            let (mut x, mut y) = (96, 96);
            GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);
            self.set_dpi(x as i32);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            GetMonitorInfoW(monitor, &mut info);
            let mut area = info.rcWork;
            let mut above = 5;
            if let Some(s) = &*self.scope.borrow() {
                // In the middle of the window it belongs to, below its buttons and path.
                let (mut over, mut on_screen) = (area, area);
                GetWindowRect(s.window as HWND, &mut over);
                if IntersectRect(&mut on_screen, &over, &area) != 0 {
                    (area, above) = (on_screen, 4);
                }
            }
            let width = self.scaled(WIDTH);
            let left = if self.offscreen { -20_000 } else { area.left + (area.right - area.left - width) / 2 };
            let top = area.top + (area.bottom - area.top) / above;
            SetWindowPos(self.window, null_mut(), left, top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            self.mouse.set((at.x, at.y));
        }
    }

    unsafe fn show(&self) {
        let start = Instant::now();
        let mut hidden = Vec::new();
        self.round.set(self.round.get() + 1);
        unsafe {
            self.before.set(GetForegroundWindow());
            let cue = match &*self.scope.borrow() {
                Some(s) => s.cue(),
                None => {
                    let all = windows::list();
                    *self.open.borrow_mut() = all.open;
                    hidden = all.hidden;
                    "Search apps, windows, files and settings".into()
                }
            };
            SendMessageW(self.edit.get(), EM_SETCUEBANNER, 1, wide(&cue).as_ptr() as LPARAM);
            self.place();
            SetWindowTextW(self.edit.get(), wide("").as_ptr());
            self.update(false);
            if self.offscreen {
                ShowWindow(self.window, SW_SHOWNOACTIVATE);
            } else {
                ShowWindow(self.window, SW_SHOW);
                SetForegroundWindow(self.window);
                SetFocus(self.edit.get());
            }
            RedrawWindow(self.window, null(), null_mut(), RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN);
        }
        self.took.set(start.elapsed());
        self.find_elsewhere(hidden);
        if self.scope.borrow().is_none() {
            self.read_apps();
        }
    }

    /// `back` gives the keyboard to what had it before.
    unsafe fn hide(&self, back: bool) {
        unsafe {
            if IsWindowVisible(self.window) == 0 {
                return;
            }
            let before = self.before.replace(null_mut());
            let ours = GetForegroundWindow() == self.window;
            ShowWindow(self.window, SW_HIDE);
            if back && ours && !self.offscreen && IsWindow(before) != 0 {
                SetForegroundWindow(before);
            }
        }
        self.sure.set(None);
        *self.scope.borrow_mut() = None;
        self.asked.set(self.asked.get() + 1);
        self.round.set(self.round.get() + 1);
        self.files.rest();
        self.found.borrow_mut().clear();
        self.open.borrow_mut().clear();
        if self.icons.borrow().len() > MOST_ICONS {
            self.icons.borrow_mut().clear();
            self.icons_asked.borrow_mut().clear();
        }
    }

    fn text(&self) -> String {
        unsafe { super::window_text(self.edit.get()) }
    }

    // ---- what is shown

    unsafe fn typed(&self) {
        let start = Instant::now();
        let text = self.text();
        self.asked.set(self.asked.get() + 1);
        self.moved.set(false);
        self.sure.set(None);
        let is_asked =
            self.files.find(self.asked.get(), &text, self.scope.borrow().as_ref().map(|s| s.folder.as_str()));
        if is_asked {
            // Those that still fit stay until the new ones come, so that nothing flickers.
            let typed = Typed::new(&text);
            self.found.borrow_mut().retain_mut(|f| {
                let new = fit(&typed, &Name::new(&f.name), &[]);
                f.fit.marks = new.as_ref().map(|n| n.marks.clone()).unwrap_or_default();
                new.is_some()
            });
        } else {
            self.found.borrow_mut().clear();
        }
        unsafe {
            self.update(false);
            UpdateWindow(self.window);
        }
        self.took.set(start.elapsed());
    }

    /// Finds everything again. `keep` leaves what is chosen as it is.
    unsafe fn update(&self, keep: bool) {
        let start = Instant::now();
        let text = self.text();
        let kept = if keep { self.items.borrow().get(self.chosen.get()).cloned() } else { None };
        let items = match (&*self.scope.borrow(), text.trim().is_empty()) {
            (Some(_), true) => Vec::new(),
            (Some(scope), false) => self.found_in(scope, &text),
            (None, true) => self.suggestions(),
            (None, false) => self.matches(&text),
        };
        let at = kept.and_then(|k| items.iter().position(|i| i.is_same(&k)));
        let at = at.unwrap_or(if keep { self.chosen.get().min(items.len().saturating_sub(1)) } else { 0 });
        self.chosen.set(at);
        if !keep {
            self.top.set(0);
        }
        let rows = items.len().min(SHOWN) as i32;
        *self.items.borrow_mut() = items;
        self.follow();
        self.worked.set(start.elapsed());
        unsafe {
            let height = if rows == 0 { INPUT } else { INPUT + GAP + rows * ROW + GAP + FOOT };
            let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
            SetWindowPos(self.window, null_mut(), 0, 0, self.scaled(WIDTH), self.scaled(height), flags);
            InvalidateRect(self.window, null(), 0);
        }
    }

    /// What is used most, before anything is typed.
    fn suggestions(&self) -> Vec<Item> {
        let (memory, now) = (self.memory.borrow(), now());
        let (apps, open) = (self.apps.borrow(), self.open.borrow());
        let running: HashSet<String> = open.iter().map(|o| o.program.to_lowercase()).collect();
        let mut all: Vec<(&App, u64, f32)> = Vec::new();
        for a in apps.iter().filter(|a| !a.minor) {
            let id = memory.id(&format!("app|{}", a.id));
            let runs = running.contains(&a.target.to_lowercase()) as u8 as f32;
            let worth = memory.used(id, now) * 3.0 + a.before + runs;
            if worth > 0.2 {
                all.push((a, id, worth));
            }
        }
        all.sort_by(|a, b| b.2.total_cmp(&a.2));
        all.truncate(SUGGESTED);
        all.into_iter().map(|(a, id, score)| app_item(a, id, Vec::new(), score)).collect()
    }

    /// Only what is in the folder, in the order it was found, and all the rest in issai's window.
    fn found_in(&self, scope: &Scope, text: &str) -> Vec<Item> {
        let item = |f: &File| Item {
            id: None,
            title: f.name.clone(),
            marks: f.fit.marks.clone(),
            about: scope.within(&f.folder).into(),
            kind: if f.is_dir { "Folder" } else { "File" },
            icon: Icon::Of(f.path.iter().copied().chain([0]).collect()),
            action: Action::Found(f.path.clone(), f.is_dir),
            score: 0.0,
        };
        let mut out: Vec<Item> = self.found.borrow().iter().map(item).collect();
        let text = text.trim();
        out.push(Item {
            id: None,
            title: format!("Show everything with \u{201C}{text}\u{201D}"),
            marks: Vec::new(),
            about: "In issai's window".into(),
            kind: "issai",
            icon: Icon::Symbol('\u{E721}'),
            action: Action::Search(search_in(&scope.folder) + text),
            score: 0.0,
        });
        out
    }

    fn matches(&self, text: &str) -> Vec<Item> {
        let typed = Typed::new(text);
        let (memory, now) = (self.memory.borrow(), now());
        let meant = memory.meant(text, now);
        // What speaks for something, apart from its name.
        let habit = |id: u64, before: f32| {
            let used = (1.0 + memory.used(id, now)).ln() * 7.0 + (1.0 + before).ln() * 4.0;
            used.min(26.0) + meant.get(&id).copied().unwrap_or(0.0) * 46.0
        };
        let mut out = Vec::new();
        for a in self.apps.borrow().iter() {
            if let Some(f) = fit(&typed, &a.name, &a.others) {
                let id = memory.id(&format!("app|{}", a.id));
                let minor = if a.minor { -28.0 } else { 0.0 };
                out.push(app_item(a, id, f.marks, f.score + 8.0 + habit(id, a.before) + minor));
            }
        }
        for o in self.open.borrow().iter() {
            if let Some(f) = fit(&typed, &o.name, &o.others) {
                let id = memory.id(&format!("window|{}", o.program));
                out.push(Item {
                    id: Some(id),
                    title: o.title.clone(),
                    marks: f.marks,
                    about: match o.is_elsewhere {
                        true => "Switch to this window, on another desktop".into(),
                        false => "Switch to this window".into(),
                    },
                    kind: "Window",
                    icon: Icon::Of(wide(&o.program).into()),
                    action: Action::Window(o.window),
                    score: f.score + 2.0 + habit(id, 0.0),
                });
            }
        }
        for ((name, others), &(title, _, page)) in self.settings.iter().zip(SETTINGS) {
            if let Some(f) = fit(&typed, name, others) {
                let id = memory.id(&format!("setting|{page}"));
                out.push(Item {
                    id: Some(id),
                    title: title.into(),
                    marks: f.marks,
                    about: "Windows settings".into(),
                    kind: "Setting",
                    icon: Icon::Symbol('\u{E713}'),
                    action: Action::Setting(page),
                    score: f.score - 4.0 + habit(id, 0.0),
                });
            }
        }
        for ((name, others), &(title, _, command, symbol)) in self.commands.iter().zip(COMMANDS) {
            // Nothing that ends what someone is doing comes up by a letter or two.
            let enough = !command.asks() || typed.len() >= 3;
            if let Some(f) = fit(&typed, name, others).filter(|f| enough && f.score >= 64.0) {
                let id = memory.id(&format!("command|{title}"));
                let sure = self.sure.get() == Some(id);
                out.push(Item {
                    id: Some(id),
                    title: title.into(),
                    marks: f.marks,
                    about: if sure { "Press Enter again to do it" } else { "Command" }.into(),
                    kind: "Command",
                    icon: Icon::Symbol(symbol),
                    action: Action::Command(command),
                    score: f.score - 2.0 + habit(id, 0.0),
                });
            }
        }
        for f in self.found.borrow().iter() {
            let id = memory.id(&format!("file|{}", String::from_utf16_lossy(&f.path)));
            let mut picture = f.path.clone();
            picture.push(0);
            out.push(Item {
                id: Some(id),
                title: f.name.clone(),
                marks: f.fit.marks.clone(),
                about: f.folder.clone(),
                kind: if f.is_dir { "Folder" } else { "File" },
                icon: Icon::Of(picture.into()),
                action: Action::File(f.path.clone()),
                score: f.fit.score + habit(id, 0.0),
            });
        }
        out.sort_by(|a, b| b.score.total_cmp(&a.score));
        // With something that fits well, what hardly does is only in the way.
        if out.first().is_some_and(|b| b.score >= 80.0) {
            out.retain(|i| i.score >= 48.0);
        }
        out.truncate(MOST);
        let special = |title: String, about: &str, kind, symbol, action| Item {
            id: None,
            title,
            marks: Vec::new(),
            about: about.into(),
            kind,
            icon: Icon::Symbol(symbol),
            action,
            score: 0.0,
        };
        if let Some(a) = math::answer(text) {
            out.insert(0, special(a.shown, "Enter copies it", "Result", '\u{E8EF}', Action::Copy(a.plain)));
        }
        if let Some(address) = web_address(text) {
            let open = Action::Web(address.clone());
            out.insert(0, special(address, "Open in your browser", "Web", '\u{E774}', open));
        }
        let text = text.trim();
        let title = format!("Search all files for \u{201C}{text}\u{201D}");
        out.push(special(title, "In issai's window", "issai", '\u{E721}', Action::Search(text.into())));
        out
    }

    unsafe fn event(&self, event: Event) {
        unsafe {
            match event {
                Event::Apps(apps) => {
                    *self.apps.borrow_mut() = apps;
                    self.update(true);
                    if self.dev || self.offscreen {
                        InvalidateRect(self.window, null(), 0);
                    }
                }
                Event::Windows(round, found) if round == self.round.get() => {
                    self.open.borrow_mut().extend(found);
                    self.update(self.moved.get());
                }
                Event::Windows(..) => {}
                Event::Files(id, found) if id == self.asked.get() => {
                    *self.found.borrow_mut() = found;
                    self.update(self.moved.get());
                }
                Event::Files(..) => {}
                Event::Picture(Done::Picture(_, Key::Path(path, ..), picture)) => {
                    self.icons.borrow_mut().insert(path, picture);
                    InvalidateRect(self.window, null(), 0);
                }
                Event::Picture(_) => {}
            }
        }
    }

    fn ask_icon(&self, path: &Arc<[u16]>) {
        if self.icons_asked.borrow_mut().insert(path.clone()) {
            self.pictures.ask(Job {
                generation: 0,
                kind: Kind::Icon,
                path: path.clone(),
                size: self.scaled(ICON),
                key: Key::Path(path.clone(), 0, 0),
            });
        }
    }

    // ---- choosing

    fn choose(&self, at: usize) {
        self.chosen.set(at);
        self.moved.set(true);
        unsafe {
            if self.sure.take().is_some() {
                self.update(true);
            }
            self.follow();
            InvalidateRect(self.window, null(), 0);
        }
    }

    /// Scrolls to what is chosen.
    fn follow(&self) {
        let (at, top) = (self.chosen.get(), self.top.get());
        self.top.set(top.clamp((at + 1).saturating_sub(SHOWN), at));
    }

    fn step(&self, by: isize) {
        let count = self.items.borrow().len();
        if count > 0 {
            self.choose((self.chosen.get() as isize + by).rem_euclid(count as isize) as usize);
        }
    }

    /// Whether the key was for the list rather than for the text.
    unsafe fn key(&self, key: u16) -> bool {
        unsafe {
            let down = |k: u16| GetKeyState(k as i32) < 0;
            let (control, shift) = (down(VK_CONTROL), down(VK_SHIFT));
            let last = self.items.borrow().len().saturating_sub(1);
            match key {
                VK_DOWN => self.step(1),
                VK_UP => self.step(-1),
                VK_TAB => self.step(if shift { -1 } else { 1 }),
                VK_NEXT => self.choose((self.chosen.get() + SHOWN).min(last)),
                VK_PRIOR => self.choose(self.chosen.get().saturating_sub(SHOWN)),
                VK_RETURN => self.run(self.chosen.get(), control, shift),
                VK_ESCAPE if self.text().is_empty() => self.hide(true),
                VK_ESCAPE => {
                    SetWindowTextW(self.edit.get(), wide("").as_ptr());
                }
                // It should not come up because of what was picked before.
                VK_DELETE if shift => {
                    let id = self.items.borrow().get(self.chosen.get()).and_then(|i| i.id);
                    if let Some(id) = id {
                        self.memory.borrow_mut().forget(id);
                        let _ = self.memory.borrow().save();
                        self.update(false);
                    }
                }
                _ => return false,
            }
            true
        }
    }

    fn row_at(&self, y: i32) -> Option<usize> {
        let y = y - self.scaled(INPUT + GAP);
        let row = (y >= 0).then(|| (y / self.scaled(ROW)) as usize).filter(|r| *r < SHOWN)?;
        Some(row + self.top.get()).filter(|at| *at < self.items.borrow().len())
    }
}

fn app_item(a: &App, id: u64, marks: Vec<Range<usize>>, score: f32) -> Item {
    let from = if a.id.starts_with("steam:") { "Steam" } else { "App" };
    Item {
        id: Some(id),
        title: a.title.clone(),
        marks,
        about: a.target.rsplit_once('\\').map_or(from, |(folder, _)| folder).into(),
        kind: "App",
        icon: Icon::Of(wide(&format!(r"shell:AppsFolder\{}", a.id)).into()),
        action: Action::App(a.id.clone(), a.target.clone()),
        score,
    }
}

/// Such as "github.com/ouwou", but not "report.docx".
fn web_address(text: &str) -> Option<String> {
    const ENDS: [&str; 16] =
        ["com", "org", "net", "io", "dev", "gg", "tv", "app", "ai", "edu", "gov", "co", "me", "uk", "de", "eu"];
    let text = text.trim();
    if text.contains(char::is_whitespace) {
        return None;
    }
    if let Some(rest) = text.strip_prefix("https://").or_else(|| text.strip_prefix("http://")) {
        return (!rest.is_empty()).then(|| text.to_string());
    }
    let host = text.split('/').next()?;
    let (name, end) = host.rsplit_once('.')?;
    let fine = !name.is_empty() && host.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '.');
    (fine && ENDS.contains(&end.to_lowercase().as_str())).then(|| format!("https://{text}"))
}

/// Enter, or Alt and a digit.
fn opens_a_row(message: u32, key: WPARAM) -> bool {
    match message {
        WM_KEYDOWN => key == VK_RETURN as usize,
        _ => (b'1' as usize..=b'8' as usize).contains(&key),
    }
}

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
            // Held down, it would also confirm what it first only asked about.
            WM_KEYDOWN | WM_SYSKEYDOWN if lparam & 1 << 30 != 0 && opens_a_row(message, wparam) => return 0,
            WM_KEYDOWN => {
                if with(|l| l.key(wparam as u16)) == Some(true) {
                    return 0;
                }
            }
            // Alt and a digit opens that row.
            WM_SYSKEYDOWN if opens_a_row(message, wparam) => {
                with(|l| l.run(l.top.get() + wparam - b'1' as usize, false, false));
                return 0;
            }
            // These would only beep.
            WM_SYSCHAR => return 0,
            WM_CHAR if matches!(wparam, 9 | 10 | 13 | 27) => return 0,
            // Ctrl+Backspace.
            WM_CHAR if wparam == 0x7F => {
                super::delete_word(window);
                return 0;
            }
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match message {
            WM_LAUNCH => {
                let event = Box::from_raw(lparam as *mut Event);
                with(|l| l.event(*event));
                return 0;
            }
            WM_HOTKEY | super::winkeys::WM_WIN_KEY => {
                toggle();
                return 0;
            }
            WM_TOOK => return with(|l| l.took.get().as_micros() as LRESULT).unwrap_or(0),
            WM_ACTIVATE if wparam & 0xFFFF == WA_INACTIVE as usize => {
                with(|l| l.hide(false));
                return 0;
            }
            WM_SETFOCUS => {
                with(|l| SetFocus(l.edit.get()));
                return 0;
            }
            WM_COMMAND if wparam & 0xFFFF == ID_EDIT && (wparam >> 16) as u32 == EN_CHANGE => {
                if IsWindowVisible(window) != 0 {
                    with(|l| l.typed());
                }
                return 0;
            }
            WM_CTLCOLOREDIT => {
                let p = theme::palette();
                SetTextColor(wparam as HDC, p.text);
                SetBkColor(wparam as HDC, p.window);
                return theme::brush(p.window) as LRESULT;
            }
            WM_PAINT => {
                with(|l| l.paint());
                return 0;
            }
            WM_PRINTCLIENT => {
                with(|l| l.draw(wparam as HDC));
                return 0;
            }
            WM_ERASEBKGND => return 1,
            WM_MOUSEMOVE | WM_LBUTTONUP => {
                let y = (lparam >> 16) as i16 as i32;
                with(|l| {
                    let Some(row) = l.row_at(y) else { return };
                    if message == WM_LBUTTONUP {
                        let down = |k: u16| GetKeyState(k as i32) < 0;
                        return l.run(row, down(VK_CONTROL), down(VK_SHIFT));
                    }
                    let mut at = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut at);
                    if l.mouse.replace((at.x, at.y)) != (at.x, at.y) && row != l.chosen.get() {
                        l.choose(row);
                    }
                });
                return 0;
            }
            WM_MOUSEWHEEL => {
                with(|l| {
                    let last = l.items.borrow().len().saturating_sub(1);
                    let at = l.chosen.get();
                    let up = ((wparam >> 16) as i16) > 0;
                    l.choose(if up { at.saturating_sub(1) } else { (at + 1).min(last) });
                });
                return 0;
            }
            WM_SETTINGCHANGE => theme::setting_changed(lparam),
            WM_CLOSE => {
                with(|l| l.hide(true));
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_web_addresses() {
        assert_eq!(web_address("github.com/ouwou").as_deref(), Some("https://github.com/ouwou"));
        assert_eq!(web_address("https://a.b/c").as_deref(), Some("https://a.b/c"));
        for text in ["report.docx", "blender", "3.14", ".com", "a b.com", "https://"] {
            assert_eq!(web_address(text), None, "{text}");
        }
    }
}
