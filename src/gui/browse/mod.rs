//! A folder window like Explorer's, that does not make anyone wait: folders are read on another
//! thread, pictures are made on others, and sizes of folders come from the index.
//!
//! As in the search window, state lives in cells and no borrow is held across a call that sends
//! messages. Each window keeps its state behind its handle, so there can be several.

mod address;
mod details;
mod list;
mod listing;
mod nav;
mod ops;
pub(super) mod pictures;
mod places;
mod service;
mod toolbar;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, GetClipboardSequenceNumber, RemoveClipboardFormatListener,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::text::Formats;
use super::{draw, look};
use crate::space::human;
use listing::{BACKSLASH, Column, Entry, Settings, join, last_name, normalize, parent, text, wide, z};
use pictures::{Done, Picture, Pictures};
use service::{Answer, Ask, Service};

const CLASS: &str = "issai-browse";
const WM_BROWSE: u32 = WM_APP + 30;
/// The selection changed; handled once for many changes.
const WM_SELECTION: u32 = WM_APP + 31;
/// A new name was typed.
const WM_RENAMED: u32 = WM_APP + 32;

// What the mouse's and keyboard's own back, forward and refresh buttons send.
const APPCOMMAND_BROWSER_BACKWARD: u32 = 1;
const APPCOMMAND_BROWSER_FORWARD: u32 = 2;
const APPCOMMAND_BROWSER_REFRESH: u32 = 3;

/// Of what comes with mouse messages.
const WITH_CTRL_OR_SHIFT: WPARAM = 0x8 | 0x4;
const LEFT_BUTTON: WPARAM = 0x1;

const TIMER_RELOAD: usize = 1;
const TIMER_SEARCH: usize = 2;
const TIMER_WORKING: usize = 3;
/// Shows values read from files, a few times a second rather than one by one.
const TIMER_DETAILS: usize = 4;
/// How long to wait after a change before reading the folder again, so that many changes at
/// once are read once.
const RELOAD_MS: u32 = 120;
/// How long to wait after typing before searching below the folder.
const SEARCH_MS: u32 = 200;
/// How long a folder may take before the list says it is being read.
const WORKING_MS: u32 = 300;
/// With each this many more items in a folder, that wait is a millisecond longer, so that a big
/// one in which something keeps changing does not keep the processor busy.
const ITEMS_PER_MS: usize = 20;
/// Pictures kept, in bytes.
const PICTURE_BUDGET: usize = 64 << 20;
/// Pictures kept, however small: Windows gives a program 10,000 of such things in all.
const MAX_PICTURES: usize = 2000;
/// How long to wait for a computer on the network before leaving it to a thread to find out.
const REMOTE_WAIT: Duration = Duration::from_secs(1);
/// How many pictures are made ahead of those on screen.
const PICTURES_AHEAD: usize = 150;
/// Most files whose own icons are remembered.
const MAX_OWN: usize = 4000;

const ID_TOOLS: u16 = 10;
const ID_NAV: u16 = 11;
const ID_REFRESH_BAR: u16 = 12;
const ID_ADDRESS: u16 = 13;
const ID_ADDRESS_EDIT: u16 = 14;
const ID_SEARCH: u16 = 15;
const ID_TREE: u16 = 16;
const ID_LIST: u16 = 17;

const C_BACK: u16 = 100;
const C_FORWARD: u16 = 101;
const C_UP: u16 = 102;
const C_REFRESH: u16 = 103;
const C_NEW_FOLDER: u16 = 104;
const C_CUT: u16 = 105;
const C_COPY: u16 = 106;
const C_PASTE: u16 = 107;
const C_RENAME: u16 = 108;
const C_DELETE: u16 = 109;
const C_PROPERTIES: u16 = 110;
const C_TERMINAL: u16 = 111;
const C_SORT: u16 = 112;
const C_VIEW: u16 = 113;
const C_USAGE: u16 = 114;
const C_SELECT_ALL: u16 = 115;
const C_COPY_PATH: u16 = 116;
const C_NEW_WINDOW: u16 = 117;
const C_HIDDEN: u16 = 118;
const C_EXTENSIONS: u16 = 119;
const C_ASCENDING: u16 = 120;
const C_DESCENDING: u16 = 121;
const C_OPEN: u16 = 122;
const C_OPEN_NEW_WINDOW: u16 = 123;
const C_DELETE_FOR_GOOD: u16 = 124;
const C_NAV_PANE: u16 = 125;
const C_SELECT_NONE: u16 = 126;
const C_INVERT: u16 = 127;
const C_FIT_COLUMNS: u16 = 128;
const C_USERS: u16 = 129;
const C_PIN: u16 = 130;
const C_MODE: u16 = 200;
const C_SORT_BY: u16 = 220;
/// Each of `Column::CHOICES`, shown or not.
const C_COLUMN: u16 = 300;
/// Entries of menus that list folders.
const C_PLACE: u16 = 2000;

const TOOLS: [toolbar::Button; 12] = [
    toolbar::button(C_NEW_FOLDER, 0xE8F4, "New Folder"),
    toolbar::button(C_CUT, 0xE8C6, "Cut"),
    toolbar::button(C_COPY, 0xE8C8, "Copy"),
    toolbar::button(C_PASTE, 0xE77F, "Paste"),
    toolbar::button(C_RENAME, 0xE8AC, "Rename"),
    toolbar::button(C_DELETE, 0xE74D, "Delete"),
    toolbar::button(C_PROPERTIES, 0xE946, "Properties"),
    toolbar::Button { id: C_SORT, glyph: 0xE8CB, text: "Sort", menu: true },
    toolbar::Button { id: C_VIEW, glyph: 0xE8A9, text: "View", menu: true },
    toolbar::button(C_TERMINAL, 0xE756, "Terminal"),
    toolbar::button(C_USAGE, 0xEB05, "Disk Usage"),
    toolbar::button(C_SELECT_ALL, 0xE8B3, "Select All"),
];
/// Where gaps go between the buttons above.
const TOOL_GROUPS: [usize; 4] = [1, 6, 7, 9];
const NAV: [toolbar::Button; 3] = [
    toolbar::button(C_BACK, 0xE72B, "Back (Alt+Left)"),
    toolbar::button(C_FORWARD, 0xE72A, "Forward (Alt+Right)"),
    toolbar::button(C_UP, 0xE74A, "Up (Alt+Up)"),
];
const REFRESH: [toolbar::Button; 1] = [toolbar::button(C_REFRESH, 0xE72C, "Refresh (F5)")];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    /// This PC.
    Computer,
    Folder(Vec<u16>),
}

impl Location {
    fn folder(&self) -> Option<&[u16]> {
        match self {
            Location::Folder(p) => Some(p),
            Location::Computer => None,
        }
    }

    fn name(&self) -> String {
        match self {
            Location::Computer => "This PC".into(),
            Location::Folder(p) => text(last_name(p)),
        }
    }

    fn up(&self) -> Option<Location> {
        match self {
            Location::Computer => None,
            Location::Folder(p) => Some(parent(p).map_or(Location::Computer, Location::Folder)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    ExtraLarge,
    Large,
    Medium,
    Small,
    List,
    Details,
}

impl Mode {
    const ALL: [Mode; 6] = [Mode::ExtraLarge, Mode::Large, Mode::Medium, Mode::Small, Mode::List, Mode::Details];

    fn title(self) -> &'static str {
        match self {
            Mode::ExtraLarge => "E&xtra Large Icons\tCtrl+Shift+1",
            Mode::Large => "&Large Icons\tCtrl+Shift+2",
            Mode::Medium => "&Medium Icons\tCtrl+Shift+3",
            Mode::Small => "&Small Icons\tCtrl+Shift+4",
            Mode::List => "L&ist\tCtrl+Shift+5",
            Mode::Details => "&Details\tCtrl+Shift+6",
        }
    }

    fn code(self) -> &'static str {
        match self {
            Mode::ExtraLarge => "xl",
            Mode::Large => "large",
            Mode::Medium => "medium",
            Mode::Small => "small",
            Mode::List => "list",
            Mode::Details => "details",
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.code() == code)
    }

    /// Of the pictures, at 96 dots per inch.
    fn size(self) -> i32 {
        match self {
            Mode::ExtraLarge => 256,
            Mode::Large => 96,
            Mode::Medium => 48,
            _ => 16,
        }
    }

    fn is_big(self) -> bool {
        self.size() > 16
    }

    fn style(self) -> u32 {
        match self {
            Mode::Small => LVS_SMALLICON,
            Mode::List => LVS_LIST,
            Mode::Details => LVS_REPORT,
            _ => LVS_ICON,
        }
    }
}

/// Things that happened elsewhere, for the window.
enum Event {
    Listed { load: u64, location: Location, result: Result<Vec<Entry>, String>, keep: bool },
    Changed { generation: u64 },
    Picture(Done),
    Details(details::Done),
    Service(Answer),
    Children { node: usize, folders: Vec<Entry> },
    HasFolders { node: usize, has: Vec<bool> },
    Drives(Vec<places::Drive>),
    QuickAccess(Vec<places::Pinned>),
}

/// What to bring back after the folder is read again, by path: several things found may have the
/// same name.
#[derive(Default)]
struct Restore {
    selected: Vec<Vec<u16>>,
    focused: Option<Vec<u16>>,
    top: Option<usize>,
}

/// Values read from inside a file.
#[derive(Default)]
struct Known {
    /// When the file was changed, as listed when they were read.
    modified: u64,
    /// The columns read, as bits, whether the file had a value or not.
    done: u64,
    values: Vec<(Column, listing::Detail)>,
}

impl Known {
    fn value(&self, c: Column) -> Option<&listing::Detail> {
        self.values.iter().find(|(x, _)| *x == c).map(|(_, v)| v)
    }
}

/// Most files whose values are kept, in memory only, never on disk.
const MAX_KNOWN: usize = 50_000;

/// Pictures made so far, with the oldest given up first.
#[derive(Default)]
struct Cache {
    map: HashMap<pictures::Key, Option<Picture>>,
    order: VecDeque<pictures::Key>,
    bytes: usize,
    /// Asked for while drawing, with the row to draw again.
    pending: HashMap<pictures::Key, usize>,
}

impl Cache {
    fn put(&mut self, key: pictures::Key, picture: Option<Picture>) {
        self.bytes += picture.as_ref().map_or(0, Picture::bytes);
        if let Some(old) = self.map.insert(key.clone(), picture) {
            self.bytes -= old.as_ref().map_or(0, Picture::bytes);
        } else {
            self.order.push_back(key);
        }
        while self.bytes > PICTURE_BUDGET || self.order.len() > MAX_PICTURES {
            let Some(oldest) = self.order.pop_front() else { break };
            if let Some(Some(p)) = self.map.remove(&oldest) {
                self.bytes -= p.bytes();
            }
        }
    }
}

/// Watches a folder for changes until dropped.
struct Watcher {
    stop: Arc<Handle>,
}

struct Handle(HANDLE);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        unsafe { SetEvent(self.stop.0) };
    }
}

// ---- what is kept between windows and runs

#[derive(Default)]
struct Store {
    place: Option<[i32; 4]>,
    maximized: bool,
    /// Width of the folder tree at 96 dots per inch; 0 when hidden.
    tree: i32,
    widths: HashMap<Column, i32>,
    /// Shown for folders, in order, Name first.
    columns: Vec<Column>,
    /// By folder, lowercase: how it is shown.
    folders: HashMap<Vec<u16>, (Mode, Column, bool)>,
    /// In the order they were last changed, for keeping only so many.
    order: VecDeque<Vec<u16>>,
}

const MAX_FOLDERS: usize = 2000;
const DEFAULT_COLUMNS: [Column; 4] = [Column::Name, Column::Modified, Column::Type, Column::Size];

impl Store {
    fn path() -> Option<PathBuf> {
        Some(super::config::folder()?.join("browse.ini"))
    }

    fn load() -> Self {
        Self::parse(&Self::path().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default())
    }

    fn parse(text: &str) -> Self {
        let mut s = Store { tree: 220, ..Default::default() };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            match key {
                "place" => {
                    let n: Vec<i32> = value.split(',').filter_map(|v| v.trim().parse().ok()).collect();
                    if let [l, t, r, b] = n[..] {
                        s.place = Some([l, t, r, b]);
                    }
                }
                "maximized" => s.maximized = value == "1",
                // 0.3.0 saved none when it was first used.
                "columns" if !value.is_empty() => {
                    s.columns = value
                        .split(',')
                        .filter_map(Column::from_code)
                        .filter(|c| Column::CHOICES.contains(c) && *c != Column::Name)
                        .collect();
                    s.columns.sort_by_key(|c| Column::CHOICES.iter().position(|x| x == c));
                    s.columns.dedup();
                    s.columns.insert(0, Column::Name);
                }
                "tree" => s.tree = value.parse().unwrap_or(220).clamp(0, 2000),
                "width" => {
                    if let Some((c, w)) = value.split_once(',')
                        && let (Some(c), Ok(w)) = (Column::from_code(c), w.parse::<i32>())
                    {
                        s.widths.insert(c, w.clamp(20, 3000));
                    }
                }
                "folder" => {
                    let mut parts = value.splitn(4, '|');
                    let (Some(m), Some(c), Some(d), Some(path)) =
                        (parts.next(), parts.next(), parts.next(), parts.next())
                    else {
                        continue;
                    };
                    if let (Some(m), Some(c)) = (Mode::from_code(m), Column::from_code(c)) {
                        let key = wide(&path.to_lowercase());
                        s.order.push_back(key.clone());
                        s.folders.insert(key, (m, c, d == "1"));
                    }
                }
                _ => {}
            }
        }
        if s.columns.is_empty() {
            s.columns = DEFAULT_COLUMNS.to_vec();
        }
        s
    }

    fn save(&self) {
        let mut out = String::new();
        if let Some([l, t, r, b]) = self.place {
            out += &format!("place={l},{t},{r},{b}\n");
        }
        out += &format!("maximized={}\ntree={}\n", self.maximized as u8, self.tree);
        let columns: Vec<&str> = self.columns.iter().map(|c| c.code()).collect();
        out += &format!("columns={}\n", columns.join(","));
        for c in Column::ALL {
            if let Some(w) = self.widths.get(&c) {
                out += &format!("width={},{w}\n", c.code());
            }
        }
        for key in &self.order {
            if let Some((m, c, d)) = self.folders.get(key) {
                out += &format!("folder={}|{}|{}|{}\n", m.code(), c.code(), *d as u8, text(key));
            }
        }
        if let Some(path) = Self::path() {
            // Closing a window saves twice, and mostly nothing new.
            if std::fs::read_to_string(&path).is_ok_and(|before| before == out) {
                return;
            }
            let _ = std::fs::create_dir_all(path.parent().expect("in a folder"));
            let _ = std::fs::write(path, out);
        }
    }

    fn remember(&mut self, folder: &[u16], how: (Mode, Column, bool)) {
        let key = text(folder).to_lowercase().encode_utf16().collect::<Vec<_>>();
        self.order.retain(|k| *k != key);
        self.order.push_back(key.clone());
        self.folders.insert(key, how);
        while self.order.len() > MAX_FOLDERS {
            if let Some(old) = self.order.pop_front() {
                self.folders.remove(&old);
            }
        }
    }

    fn recall(&self, folder: &[u16]) -> Option<(Mode, Column, bool)> {
        let key = text(folder).to_lowercase().encode_utf16().collect::<Vec<_>>();
        self.folders.get(&key).copied()
    }
}

thread_local! {
    static WINDOWS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
    static STORE: RefCell<Option<Store>> = const { RefCell::new(None) };
    /// By path, for every window: going back to a folder, or sorting it otherwise, reads nothing.
    static KNOWN: RefCell<HashMap<Box<[u16]>, Known>> = RefCell::new(HashMap::new());
    static MAIN: Cell<HWND> = const { Cell::new(null_mut()) };
}

fn with_store<T>(f: impl FnOnce(&mut Store) -> T) -> T {
    STORE.with(|s| f(s.borrow_mut().get_or_insert_with(Store::load)))
}

// ---- the window

pub struct Browser {
    window: HWND,
    places: HWND,
    tools: HWND,
    nav: HWND,
    refresh: HWND,
    address: HWND,
    address_edit: HWND,
    /// Whether the address is shown as text to type into, rather than as buttons.
    editing: Cell<bool>,
    /// What had the keyboard when the window was last left, to give it back on return.
    last_focus: Cell<HWND>,
    search: HWND,
    tree: HWND,
    list: HWND,
    status: HWND,
    font: Cell<HFONT>,
    dpi: Cell<u32>,
    images: Cell<[HIMAGELIST; 6]>,
    /// For pictures in the big views, which are drawn over the place the list leaves for them.
    blank: Cell<HIMAGELIST>,
    large_icons: HIMAGELIST,
    small_icons: HIMAGELIST,
    computer_icon: i32,
    formats: Formats,
    pipe: String,
    dev: bool,

    location: RefCell<Location>,
    /// What the entries are of, which is behind `location` while it is read.
    listed: RefCell<Location>,
    history: RefCell<Vec<(Location, Option<Box<[u16]>>)>>,
    at: Cell<usize>,
    generation: Cell<u64>,
    load: Cell<u64>,
    loading: Cell<bool>,
    problem: RefCell<Option<String>>,
    entries: RefCell<Vec<Entry>>,
    found: RefCell<Vec<Entry>>,
    searching: Cell<bool>,
    search_id: Cell<u64>,
    search_note: RefCell<String>,
    rows: RefCell<Vec<u32>>,
    columns: RefCell<Vec<Column>>,
    sort: Cell<(Column, bool)>,
    mode: Cell<Mode>,
    settings: Cell<Settings>,
    filter: RefCell<String>,
    /// Typing in the search box clears it, but not when that is done here.
    quiet: Cell<bool>,

    pictures: Pictures,
    details: details::Details,
    /// Asked for and not read yet, by path, as bits of columns.
    details_pending: RefCell<HashMap<Box<[u16]>, u64>>,
    /// Asked for ahead of the rest of the folder, being on screen.
    details_urgent: RefCell<HashSet<Box<[u16]>>>,
    /// Values arrived that are not shown yet.
    details_new: Cell<bool>,
    details_timer: Cell<bool>,
    cache: RefCell<Cache>,
    /// Up to which row pictures were asked for before they are on screen.
    ahead: Cell<usize>,
    own: RefCell<HashMap<Arc<[u16]>, (i32, u8)>>,
    /// Being looked up, with the row to draw again.
    own_pending: RefCell<HashMap<Arc<[u16]>, usize>>,
    service: Service,
    ops: ops::Ops,
    watcher: RefCell<Option<Watcher>>,
    /// Of what is pinned to Quick access.
    quick_watcher: RefCell<Option<Watcher>>,
    reload_due: Cell<bool>,
    minimized: Cell<bool>,
    /// Something changed meanwhile.
    missed: Cell<bool>,
    /// The folder last read before it was opened.
    read_ahead: RefCell<Vec<u16>>,
    restore: RefCell<Option<Restore>>,
    /// What is being deleted, and what is selected once that is gone.
    after_delete: RefCell<Option<(Vec<Vec<u16>>, Restore)>>,
    /// The place in the history that was shown before.
    left: Cell<usize>,
    /// When reading the folder began, and whether it changed since.
    load_start: Cell<Instant>,
    load_again: Cell<bool>,
    load_took: Cell<Duration>,
    /// A folder just made, to be named once it shows up.
    name_new: RefCell<Option<Box<[u16]>>>,
    /// Names before something new was made through a menu, to find what is new.
    before: RefCell<Option<(Instant, HashSet<Box<[u16]>>)>>,
    renaming: RefCell<Option<(Vec<u16>, Option<Vec<u16>>)>>,
    cut: RefCell<HashSet<Vec<u16>>>,
    cut_sequence: Cell<u32>,
    selection_posted: Cell<bool>,
    drop_row: Cell<Option<usize>>,

    crumbs: address::Crumbs,
    folders: nav::Tree,
    drives: RefCell<Vec<places::Drive>>,
    split_drag: Cell<bool>,
}

/// The window's state, if it is a folder window. Other windows keep their own things in the same
/// place, Windows' tooltips and drop-down lists among them, so only those made here are read.
fn get(window: HWND) -> Option<Rc<Browser>> {
    if window.is_null() || !WINDOWS.with(|w| w.borrow().contains(&window)) {
        return None;
    }
    unsafe {
        let raw = GetWindowLongPtrW(window, GWLP_USERDATA) as *const Browser;
        if raw.is_null() {
            return None;
        }
        Rc::increment_strong_count(raw);
        Some(Rc::from_raw(raw))
    }
}

fn with<T>(window: HWND, f: impl FnOnce(&Browser) -> T) -> Option<T> {
    get(window).map(|b| f(&b))
}

/// Sends what happens on other threads to the window.
fn poster(window: HWND) -> impl Fn(Event) + Send + Sync + Clone + 'static {
    let target = window as isize;
    move |event| unsafe {
        let boxed = Box::into_raw(Box::new(event));
        if PostMessageW(target as HWND, WM_BROWSE, 0, boxed as LPARAM) == 0 {
            drop(Box::from_raw(boxed));
        }
    }
}

/// Whether files are still being copied or deleted.
pub fn is_busy() -> bool {
    ops::is_busy()
}

pub fn is_open() -> bool {
    WINDOWS.with(|w| !w.borrow().is_empty())
}

/// Opens a window at a folder, or This PC for none, with a file in it selected if given.
pub fn open(pipe: &str, dev: bool, main: HWND, path: Option<&str>, offscreen: bool) {
    MAIN.with(|m| m.set(main));
    let (location, select) = match path.and_then(normalize) {
        None => (Location::Computer, None),
        Some(p) => unsafe {
            let path = listing::for_windows(&p);
            let attributes = in_time(&p, move || GetFileAttributesW(path.as_ptr())).unwrap_or(FILE_ATTRIBUTE_DIRECTORY);
            if attributes != INVALID_FILE_ATTRIBUTES && attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                let name: Box<[u16]> = last_name(&p).into();
                (parent(&p).map_or(Location::Computer, Location::Folder), Some(name))
            } else {
                (Location::Folder(p), None)
            }
        },
    };
    unsafe {
        let Some(window) = create(pipe, dev, offscreen) else { return };
        with(window, |b| {
            b.go(location, How::Push, select);
            b.show(offscreen);
        });
    }
}

/// Saves a picture of the window in front, for the README.
pub fn shoot(file: &str) {
    let window = WINDOWS.with(|w| w.borrow().last().copied());
    if let Some(window) = window {
        unsafe { super::shoot(window, file) };
    }
}

unsafe fn register() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let instance = GetModuleHandleW(null());
        let mut stock: SHSTOCKICONINFO = std::mem::zeroed();
        stock.cbSize = size_of::<SHSTOCKICONINFO>() as u32;
        let mut icons = [null_mut(); 2];
        for (i, flag) in [SHGSI_LARGEICON, SHGSI_SMALLICON].into_iter().enumerate() {
            if SHGetStockIconInfo(SIID_FOLDER, SHGSI_ICON | flag, &mut stock) >= 0 {
                icons[i] = stock.hIcon;
            }
        }
        let class_name = z(&wide(CLASS));
        let mut class: WNDCLASSEXW = std::mem::zeroed();
        class.cbSize = size_of::<WNDCLASSEXW>() as u32;
        class.lpfnWndProc = Some(window_proc);
        class.hInstance = instance;
        class.hIcon = icons[0];
        class.hIconSm = icons[1];
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.hbrBackground = (COLOR_WINDOW + 1) as HBRUSH;
        class.lpszClassName = class_name.as_ptr();
        RegisterClassExW(&class);
        address::register(instance);
    });
}

unsafe fn create(pipe: &str, dev: bool, offscreen: bool) -> Option<HWND> {
    unsafe {
        register();
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let instance = GetModuleHandleW(null());
        let dpi = GetDpiForSystem() as i32;
        let (ex, x) = if offscreen { (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, -20_000) } else { (0, CW_USEDEFAULT) };
        let window = CreateWindowExW(
            ex,
            z(&wide(CLASS)).as_ptr(),
            z(&wide("This PC")).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            x,
            if offscreen { 0 } else { CW_USEDEFAULT },
            1100 * dpi / 96,
            700 * dpi / 96,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            return None;
        }
        let child = |class: &str, text: &str, ex: u32, style: u32, id: u16| {
            CreateWindowExW(
                ex,
                z(&wide(class)).as_ptr(),
                z(&wide(text)).as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | style,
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
        let tools = toolbar::create(window, ID_TOOLS, true);
        let nav = toolbar::create(window, ID_NAV, false);
        let refresh = toolbar::create(window, ID_REFRESH_BAR, false);
        let mut buttons: Vec<Option<&toolbar::Button>> = Vec::new();
        for (i, b) in TOOLS.iter().enumerate() {
            if TOOL_GROUPS.contains(&i) {
                buttons.push(None);
            }
            buttons.push(Some(b));
        }
        toolbar::fill(tools, &buttons, true);
        toolbar::fill(nav, &NAV.iter().map(Some).collect::<Vec<_>>(), false);
        toolbar::fill(refresh, &REFRESH.iter().map(Some).collect::<Vec<_>>(), false);

        let address = child(address::CLASS, "", 0, 0, ID_ADDRESS);
        let address_edit = child("EDIT", "", 0, ES_AUTOHSCROLL as u32, ID_ADDRESS_EDIT);
        ShowWindow(address_edit, SW_HIDE);
        SHAutoComplete(address_edit, SHACF_FILESYS_DIRS);
        let search = child("EDIT", "", WS_EX_CLIENTEDGE, WS_TABSTOP | ES_AUTOHSCROLL as u32, ID_SEARCH);
        for edit in [address_edit, search] {
            SetWindowSubclass(edit, Some(edit_proc), 1, 0);
        }
        let tree = child(
            "SysTreeView32",
            "",
            0,
            WS_TABSTOP | TVS_HASBUTTONS | TVS_SHOWSELALWAYS | TVS_TRACKSELECT | TVS_FULLROWSELECT,
            ID_TREE,
        );
        let list_style = WS_TABSTOP
            | LVS_REPORT
            | LVS_OWNERDATA
            | LVS_SHOWSELALWAYS
            | LVS_EDITLABELS
            | LVS_SHAREIMAGELISTS
            | LVS_AUTOARRANGE;
        let list = child("SysListView32", "", 0, list_style, ID_LIST);
        let status = child("msctls_statusbar32", "", 0, SBARS_SIZEGRIP, 0);

        let mut info: SHFILEINFOW = std::mem::zeroed();
        let small_icons = SHGetFileInfoW(
            z(&wide("x.txt")).as_ptr(),
            FILE_ATTRIBUTE_NORMAL,
            &mut info,
            size_of_val(&info) as u32,
            SHGFI_USEFILEATTRIBUTES | SHGFI_SYSICONINDEX | SHGFI_SMALLICON,
        ) as HIMAGELIST;
        const IIMAGE_LIST: windows_sys::core::GUID =
            windows_sys::core::GUID::from_u128(0x46eb5926_582e_4017_9fdf_e8998daa0950);
        let mut large_icons = null_mut();
        SHGetImageList(SHIL_LARGE as i32, &IIMAGE_LIST, &mut large_icons);

        let extended = LVS_EX_FULLROWSELECT
            | LVS_EX_DOUBLEBUFFER
            | LVS_EX_HEADERDRAGDROP
            | LVS_EX_LABELTIP
            | LVS_EX_COLUMNSNAPPOINTS;
        SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, extended as LPARAM);
        SetWindowTheme(list, z(&wide("Explorer")).as_ptr(), null());
        SendMessageW(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, small_icons as LPARAM);
        SendMessageW(list, LVM_SETCALLBACKMASK, (LVIS_CUT | LVIS_OVERLAYMASK | LVIS_DROPHILITED) as usize, 0);
        SetWindowSubclass(list, Some(list_proc), 1, 0);
        SetWindowTheme(tree, z(&wide("Explorer")).as_ptr(), null());
        let tree_extended = TVS_EX_FADEINOUTEXPANDOS | TVS_EX_DOUBLEBUFFER | TVS_EX_AUTOHSCROLL;
        SendMessageW(tree, TVM_SETEXTENDEDSTYLE, tree_extended as usize, tree_extended as LPARAM);
        SendMessageW(tree, TVM_SETIMAGELIST, TVSIL_NORMAL as usize, small_icons as LPARAM);

        let post = poster(window);
        let picture_post = post.clone();
        let details_post = post.clone();
        let service_post = post.clone();
        look::mark_field(search, look::FIND);
        let browser = Browser {
            window,
            places,
            tools,
            nav,
            refresh,
            address,
            address_edit,
            editing: Cell::new(false),
            last_focus: Cell::new(null_mut()),
            search,
            tree,
            list,
            status,
            font: Cell::new(null_mut()),
            dpi: Cell::new(GetDpiForWindow(window)),
            images: Cell::new([0; 6]),
            blank: Cell::new(0),
            large_icons: large_icons as HIMAGELIST,
            small_icons,
            computer_icon: places::shell_icon(places::THIS_PC),
            formats: Formats::new(),
            pipe: pipe.to_string(),
            dev,
            location: RefCell::new(Location::Computer),
            listed: RefCell::new(Location::Computer),
            history: RefCell::default(),
            at: Cell::new(0),
            generation: Cell::new(0),
            load: Cell::new(0),
            loading: Cell::new(false),
            problem: RefCell::default(),
            entries: RefCell::default(),
            found: RefCell::default(),
            searching: Cell::new(false),
            search_id: Cell::new(0),
            search_note: RefCell::default(),
            rows: RefCell::default(),
            columns: RefCell::default(),
            sort: Cell::new((Column::Name, false)),
            mode: Cell::new(Mode::Details),
            settings: Cell::new(Settings::read()),
            filter: RefCell::default(),
            quiet: Cell::new(false),
            pictures: Pictures::start(move |done| picture_post(Event::Picture(done))),
            details: details::Details::start(move |done| details_post(Event::Details(done))),
            details_pending: RefCell::default(),
            details_urgent: RefCell::default(),
            details_new: Cell::new(false),
            details_timer: Cell::new(false),
            cache: RefCell::default(),
            ahead: Cell::new(0),
            own: RefCell::default(),
            own_pending: RefCell::default(),
            service: Service::start(pipe.to_string(), move |answer| service_post(Event::Service(answer))),
            ops: ops::Ops::start(window, MAIN.with(|m| m.get())),
            watcher: RefCell::new(None),
            quick_watcher: RefCell::new(None),
            reload_due: Cell::new(false),
            minimized: Cell::new(false),
            missed: Cell::new(false),
            read_ahead: RefCell::default(),
            restore: RefCell::new(None),
            after_delete: RefCell::new(None),
            left: Cell::new(0),
            load_start: Cell::new(Instant::now()),
            load_again: Cell::new(false),
            load_took: Cell::new(Duration::ZERO),
            name_new: RefCell::new(None),
            before: RefCell::new(None),
            renaming: RefCell::new(None),
            cut: RefCell::default(),
            cut_sequence: Cell::new(0),
            selection_posted: Cell::new(false),
            drop_row: Cell::new(None),
            crumbs: address::Crumbs::default(),
            folders: nav::Tree::default(),
            drives: RefCell::default(),
            split_drag: Cell::new(false),
        };
        let raw = Rc::into_raw(Rc::new(browser));
        SetWindowLongPtrW(window, GWLP_USERDATA, raw as isize);
        WINDOWS.with(|w| w.borrow_mut().push(window));
        super::theme::apply(window);
        AddClipboardFormatListener(window);
        ops::accept_drops(list, Box::new(list::DropPlace { window }));
        with(window, |b| {
            b.apply_dpi();
            b.folders.fill(b);
            b.read_drives();
            b.watch_quick_access();
            b.set_mode(Mode::Details, false);
        });
        Some(window)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum How {
    Push,
    Back,
    Forward,
    /// The place in the history that it is at.
    Again,
}

impl Browser {
    fn scaled(&self, n: i32) -> i32 {
        n * self.dpi.get() as i32 / 96
    }

    unsafe fn show(&self, offscreen: bool) {
        unsafe {
            if offscreen {
                ShowWindow(self.window, SW_SHOWNOACTIVATE);
                return;
            }
            let (place, maximized) = with_store(|s| (s.place, s.maximized));
            if let Some([left, top, right, bottom]) = place {
                let r = RECT { left, top, right, bottom };
                // Each new window a little lower, as Windows does, if one is open there.
                let others = WINDOWS.with(|w| w.borrow().len()) as i32 - 1;
                let step = self.scaled(26) * (others % 8);
                let r = RECT { left: r.left + step, top: r.top + step, right: r.right + step, bottom: r.bottom + step };
                if !MonitorFromRect(&r, MONITOR_DEFAULTTONULL).is_null() {
                    let mut p: WINDOWPLACEMENT = std::mem::zeroed();
                    p.length = size_of::<WINDOWPLACEMENT>() as u32;
                    p.showCmd = SW_HIDE as u32;
                    p.rcNormalPosition = r;
                    SetWindowPlacement(self.window, &p);
                }
            }
            ShowWindow(self.window, if maximized { SW_SHOWMAXIMIZED } else { SW_SHOW });
            SetForegroundWindow(self.window);
            SetFocus(self.list);
        }
    }

    unsafe fn remember_place(&self) {
        unsafe {
            if self.dev {
                return;
            }
            let mut p: WINDOWPLACEMENT = std::mem::zeroed();
            p.length = size_of::<WINDOWPLACEMENT>() as u32;
            GetWindowPlacement(self.window, &mut p);
            let r = p.rcNormalPosition;
            let dpi = self.dpi.get() as i32;
            let widths: Vec<(Column, i32)> = {
                let columns = self.columns.borrow().clone();
                columns
                    .iter()
                    .enumerate()
                    .map(|(i, &c)| {
                        let px = SendMessageW(self.list, LVM_GETCOLUMNWIDTH, i, 0) as i32;
                        (c, (px * 96 + dpi / 2) / dpi)
                    })
                    .collect()
            };
            with_store(|s| {
                s.place = Some([r.left, r.top, r.right, r.bottom]);
                s.maximized = p.showCmd == SW_SHOWMAXIMIZED as u32;
                if self.mode.get() == Mode::Details {
                    for (c, w) in widths {
                        if w > 0 {
                            s.widths.insert(c, w);
                        }
                    }
                }
                s.save();
            });
        }
    }

    unsafe fn apply_dpi(&self) {
        unsafe {
            let dpi = self.dpi.get();
            let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
            metrics.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
            SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, metrics.cbSize, (&raw mut metrics).cast(), 0, dpi);
            let font = CreateFontIndirectW(&metrics.lfMessageFont);
            let old = self.font.replace(font);
            let bar = [self.places, self.address, self.address_edit, self.search];
            for control in bar.into_iter().chain([self.tools, self.tree, self.list, self.status]) {
                SendMessageW(control, WM_SETFONT, font as usize, 1);
            }
            super::bars::lay_out_header(self.list);
            if !old.is_null() {
                DeleteObject(old);
            }
            let size = self.scaled(16);
            let mut tools: Vec<Option<&toolbar::Button>> = Vec::new();
            for (i, b) in TOOLS.iter().enumerate() {
                if TOOL_GROUPS.contains(&i) {
                    tools.push(None);
                }
                tools.push(Some(b));
            }
            let [a, b] = toolbar::set_glyphs(self.tools, &tools, size);
            let size = self.scaled(14);
            let [c, d] = toolbar::set_glyphs(self.nav, &NAV.iter().map(Some).collect::<Vec<_>>(), size);
            let [e, f] = toolbar::set_glyphs(self.refresh, &REFRESH.iter().map(Some).collect::<Vec<_>>(), size);
            for old in self.images.replace([a, b, c, d, e, f]) {
                if old != 0 {
                    ImageList_Destroy(old);
                }
            }
            let padding = self.scaled(8) as u32 | (self.scaled(5) as u32) << 16;
            SendMessageW(self.tools, TB_SETPADDING, 0, padding as LPARAM);
            SendMessageW(self.tools, TB_AUTOSIZE, 0, 0);
            let cue = z(&wide(&format!("Search {}", self.location.borrow().name())));
            SendMessageW(self.search, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
            self.set_columns();
            self.set_mode(self.mode.get(), false);
            self.layout();
        }
    }

    fn tree_width(&self) -> i32 {
        with_store(|s| s.tree)
    }

    unsafe fn layout(&self) {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(self.window, &mut r);
            let (w, h) = (r.right, r.bottom);
            SendMessageW(self.status, WM_SIZE, 0, 0);
            let mut sr: RECT = std::mem::zeroed();
            GetWindowRect(self.status, &mut sr);
            let status_h = sr.bottom - sr.top;
            let parts = [self.scaled(160), self.scaled(420), -1];
            SendMessageW(self.status, SB_SETPARTS, parts.len(), parts.as_ptr() as LPARAM);

            let bar = look::bar(self.window, self.font.get());
            let (pad, field_y, field_h) = (bar.gap, bar.top, bar.height);
            let nav_x = look::place_first(self.places, &bar);
            let nav = toolbar::size(self.nav);
            let nav_y = field_y + (field_h - nav.cy) / 2;
            MoveWindow(self.nav, nav_x, nav_y, nav.cx, nav.cy, 1);
            let refresh = toolbar::size(self.refresh);
            let search_w = self.scaled(240).min(w / 3);
            let search_x = w - pad - search_w;
            let refresh_x = search_x - pad - refresh.cx;
            MoveWindow(self.refresh, refresh_x, nav_y, refresh.cx, refresh.cy, 1);
            let address_x = nav_x + nav.cx + pad;
            let address_w = (refresh_x - address_x).max(self.scaled(60));
            MoveWindow(self.address, address_x, field_y, address_w, field_h, 1);
            let text_h = self.text_height();
            let inset = self.scaled(address::TEXT_LEFT);
            MoveWindow(
                self.address_edit,
                address_x + inset,
                field_y + (field_h - text_h) / 2,
                (address_w - inset - self.scaled(6)).max(0),
                text_h,
                1,
            );
            MoveWindow(self.search, search_x, field_y, search_w, field_h, 1);
            self.crumbs.layout(self);

            // The commands follow, with a line under them.
            let tools_y = field_y + field_h + self.scaled(2);
            let tools_h = toolbar::size(self.tools).cy;
            MoveWindow(self.tools, pad, tools_y, w - 2 * pad, tools_h, 1);
            let main_top = tools_y + tools_h + self.scaled(1) + 1;
            let main_h = (h - status_h - main_top).max(0);
            let tree_w = self.scaled(self.tree_width()).min(w / 2);
            let show_tree = tree_w > 0;
            ShowWindow(self.tree, if show_tree { SW_SHOW } else { SW_HIDE });
            let gap = if show_tree { self.scaled(5) } else { 0 };
            MoveWindow(self.tree, 0, main_top, tree_w, main_h, 1);
            MoveWindow(self.list, tree_w + gap, main_top, (w - tree_w - gap).max(0), main_h, 1);
            InvalidateRect(self.window, null(), 1);
        }
    }

    /// The splitter between the tree and the list.
    fn on_splitter(&self, x: i32, y: i32) -> bool {
        unsafe {
            if IsWindowVisible(self.tree) == 0 {
                return false;
            }
            let mut t: RECT = std::mem::zeroed();
            GetWindowRect(self.tree, &mut t);
            let mut p = POINT { x: t.right, y: t.top };
            ScreenToClient(self.window, &mut p);
            let bottom = p.y + (t.bottom - t.top);
            x >= p.x - 1 && x <= p.x + self.scaled(5) + 1 && y >= p.y && y < bottom
        }
    }

    // ---- going places

    fn current_folder(&self) -> Option<Vec<u16>> {
        self.listed.borrow().folder().map(<[u16]>::to_vec)
    }

    /// Opens a place in this window.
    fn go(&self, location: Location, how: How, select: Option<Box<[u16]>>) {
        unsafe {
            self.end_address_edit(true);
            let coming_from = self.location.borrow().clone();
            let focused = self.focused_name();
            {
                let mut history = self.history.borrow_mut();
                let at = self.at.get();
                if let Some(slot) = history.get_mut(at).filter(|_| how != How::Again) {
                    slot.1 = focused;
                }
                self.left.set(at);
                match how {
                    How::Push => {
                        history.truncate(at + 1);
                        if history.last().is_none_or(|h| h.0 != location) {
                            history.push((location.clone(), None));
                        }
                        self.at.set(history.len() - 1);
                    }
                    How::Back => self.at.set(at.saturating_sub(1)),
                    How::Forward => self.at.set((at + 1).min(history.len().saturating_sub(1))),
                    How::Again => {}
                }
            }
            // Coming back selects what was selected; going up, the folder that was left.
            let select = select.or_else(|| match how {
                How::Back | How::Forward | How::Again => {
                    self.history.borrow().get(self.at.get()).and_then(|h| h.1.clone())
                }
                _ => match (&coming_from, &location) {
                    (Location::Folder(from), Location::Folder(to)) if parent(from).as_deref() == Some(to) => {
                        Some(last_name(from).into())
                    }
                    (Location::Folder(from), Location::Computer) if parent(from).is_none() => Some(from.clone().into()),
                    _ => None,
                },
            });
            *self.location.borrow_mut() = location.clone();
            self.generation.set(self.generation.get() + 1);
            self.pictures.restart(self.generation.get());
            self.restart_details();
            self.watcher.borrow_mut().take();
            self.service.ask(Ask::Rest);
            self.cache.borrow_mut().pending.clear();
            self.own_pending.borrow_mut().clear();
            if self.own.borrow().len() > MAX_OWN {
                self.own.borrow_mut().clear();
            }
            self.read_ahead.borrow_mut().clear();
            let select = select.map(|name| join(location.folder().unwrap_or_default(), &name));
            *self.restore.borrow_mut() =
                Some(Restore { selected: select.iter().cloned().collect(), focused: select, top: None });
            self.after_delete.borrow_mut().take();
            self.before.borrow_mut().take();
            self.name_new.borrow_mut().take();
            self.load_again.set(false);
            self.clear_search();
            let remembered = location.folder().and_then(|p| with_store(|s| s.recall(p)));
            match remembered {
                Some((mode, column, descending)) => {
                    self.sort.set((column, descending));
                    self.set_mode(mode, false);
                }
                None => {
                    self.sort.set((Column::Name, false));
                    if location == Location::Computer {
                        self.set_mode(Mode::Details, false);
                    }
                }
            }
            self.details.hurry(self.sort.get().0.is_detail());
            let title = z(&wide(&format!("{} - File Browser - {}", location.name(), super::TITLE)));
            SetWindowTextW(self.window, title.as_ptr());
            let cue = z(&wide(&format!("Search {}", location.name())));
            SendMessageW(self.search, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
            self.crumbs.set(self, &location);
            self.update_nav();
            self.folders.select(self, &location);
            self.start_listing(false);
            SetTimer(self.window, TIMER_WORKING, WORKING_MS, None);
        }
    }

    fn go_back(&self) {
        let at = self.at.get();
        if at > 0 {
            let to = self.history.borrow()[at - 1].0.clone();
            self.go(to, How::Back, None);
        }
    }

    fn go_forward(&self) {
        let at = self.at.get();
        let to = self.history.borrow().get(at + 1).map(|h| h.0.clone());
        if let Some(to) = to {
            self.go(to, How::Forward, None);
        }
    }

    fn go_up(&self) {
        let up = self.location.borrow().up();
        if let Some(up) = up {
            self.go(up, How::Push, None);
        }
    }

    unsafe fn update_nav(&self) {
        unsafe {
            let at = self.at.get();
            let len = self.history.borrow().len();
            toolbar::enable(self.nav, C_BACK, at > 0);
            toolbar::enable(self.nav, C_FORWARD, at + 1 < len);
            toolbar::enable(self.nav, C_UP, *self.location.borrow() != Location::Computer);
        }
    }

    /// Reads what is in the place shown, on another thread.
    fn start_listing(&self, keep: bool) {
        let load = self.load.get() + 1;
        self.load.set(load);
        self.loading.set(true);
        self.load_start.set(Instant::now());
        let location = self.location.borrow().clone();
        let settings = self.settings.get();
        let (column, descending) = self.sort.get();
        let post = poster(self.window);
        let generation = self.generation.get();
        let service = self.service.clone();
        std::thread::spawn(move || {
            unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
            let result = match &location {
                Location::Computer => Ok(places::computer()),
                Location::Folder(p) => listing::read(p, settings, &mut |e| places::describe(e, settings))
                    .map(|mut all| {
                        listing::sort(&mut all, column, descending);
                        all
                    })
                    .map_err(|e| {
                        let message = e.to_string();
                        message.split(" (os error").next().unwrap_or(&message).to_string()
                    }),
            };
            // Asked for here, right after the rows are on their way, sizes are there by the time
            // those are drawn for the first time.
            let sizes = match (&location, &result) {
                (Location::Folder(folder), Ok(all)) => {
                    let names = all.iter().filter(|e| e.is_dir()).map(|e| e.name.clone()).collect();
                    Some(Ask::Sizes { generation, folder: folder.clone(), names })
                }
                _ => None,
            };
            post(Event::Listed { load, location, result, keep });
            if let Some(ask) = sizes {
                service.ask(ask);
            }
        });
    }

    fn reload(&self) {
        unsafe { KillTimer(self.window, TIMER_RELOAD) };
        self.reload_due.set(false);
        if self.searching.get() {
            // What was found may have changed as well.
            self.search_below();
        }
        self.start_listing(true);
    }

    /// Waits longer the more there is to read, and the longer that took.
    fn reload_later(&self) {
        if !self.reload_due.replace(true) {
            let items = (self.entries.borrow().len() / ITEMS_PER_MS) as u32;
            let ms = RELOAD_MS.max(items).max(self.load_took.get().as_millis() as u32 * 2);
            unsafe { SetTimer(self.window, TIMER_RELOAD, ms, None) };
        }
    }

    /// What is selected now, before what the rows stand for changes.
    fn selection(&self) -> Restore {
        Restore { selected: self.selected_paths(), focused: self.focused().and_then(|r| self.row_path(r)), top: None }
    }

    fn hold_selection(&self) {
        if self.restore.borrow().is_none() {
            let now = self.selection();
            *self.restore.borrow_mut() = Some(now);
        }
    }

    /// Selects what comes after what was deleted, once that is `gone`, unless something else was
    /// selected meanwhile.
    fn move_on_after_delete(&self, new: &[Entry], listed: &[u16]) {
        let Some((deleted, restore)) = self.after_delete.borrow_mut().take() else { return };
        let deleted: HashSet<Vec<u16>> = deleted.into_iter().collect();
        if new.iter().any(|e| deleted.contains(&e.path(listed))) {
            // Not yet, or not after all.
            *self.after_delete.borrow_mut() = Some((deleted.into_iter().collect(), restore));
        } else if self.selected_paths().iter().all(|p| deleted.contains(p)) && self.restore.borrow().is_none() {
            *self.restore.borrow_mut() = Some(restore);
        }
    }

    unsafe fn listed(&self, location: Location, result: Result<Vec<Entry>, String>, keep: bool) {
        unsafe {
            self.loading.set(false);
            self.load_took.set(self.load_start.get().elapsed());
            KillTimer(self.window, TIMER_WORKING);
            if self.load_again.replace(false) {
                self.reload_later();
            }
            let mut entries = match result {
                Ok(e) => e,
                Err(problem) => {
                    let first = self.history.borrow().len() <= 1;
                    if keep || first {
                        *self.problem.borrow_mut() = Some(problem);
                        self.entries.borrow_mut().clear();
                        *self.listed.borrow_mut() = location;
                        self.set_columns();
                        self.show_rows(false);
                        return;
                    }
                    let name = match &location {
                        Location::Folder(p) => text(p),
                        Location::Computer => "This PC".into(),
                    };
                    let message = z(&wide(&format!("{name}\n\n{problem}")));
                    let title = z(&wide("Location is not available"));
                    MessageBoxW(self.window, message.as_ptr(), title.as_ptr(), MB_ICONERROR);
                    // Back to where it was. Someone may have gone elsewhere while that was shown.
                    if *self.location.borrow() != location {
                        return;
                    }
                    let (at, left) = (self.at.get(), self.left.get());
                    self.history.borrow_mut().remove(at);
                    self.at.set(if left < at { left } else { left.saturating_sub(1) });
                    let previous = self.history.borrow().get(self.at.get()).map(|h| h.0.clone());
                    if let Some(previous) = previous {
                        self.go(previous, How::Again, None);
                    }
                    return;
                }
            };
            *self.problem.borrow_mut() = None;
            let changed_place = *self.listed.borrow() != location;
            // What was found stays until the index answers again.
            let found = self.searching.get() && !changed_place;
            let mut had_sizes = false;
            if keep && !changed_place {
                // Sizes stay until they are known again.
                let old: HashMap<Box<[u16]>, crate::space::Sum> =
                    self.entries.borrow().iter().filter_map(|e| e.sum.map(|s| (e.name.clone(), s))).collect();
                for e in &mut entries {
                    if e.sum.is_none() {
                        e.sum = old.get(&e.name).copied();
                    }
                }
                had_sizes = !old.is_empty();
                if !found {
                    self.move_on_after_delete(&entries, location.folder().unwrap_or_default());
                    if self.restore.borrow().is_none() {
                        let now = Restore { top: self.top_index(), ..self.selection() };
                        *self.restore.borrow_mut() = Some(now);
                    }
                }
            }
            // A folder made through a menu gets a name at once, as in Explorer.
            let waiting = self.before.borrow_mut().take();
            if let Some((when, before)) = waiting
                && when.elapsed().as_secs() < 5
            {
                let new: Vec<&Entry> = entries.iter().filter(|e| !before.contains(&e.name)).collect();
                if new.len() == 1 {
                    *self.name_new.borrow_mut() = Some(new[0].name.clone());
                } else if new.is_empty() {
                    *self.before.borrow_mut() = Some((when, before));
                }
            }
            if !keep && let Location::Folder(p) = &location {
                let remembered = with_store(|s| s.recall(p)).is_some();
                let pictures = entries.iter().filter(|e| e.visual).count();
                // Folders of pictures show them, as Explorer does.
                if !remembered && pictures >= 4 && pictures * 10 >= entries.len() * 6 {
                    self.set_mode(Mode::Large, false);
                } else if !remembered && self.mode.get() != Mode::Details {
                    self.set_mode(Mode::Details, false);
                }
            }
            // The thread that read them knows neither.
            let column = self.sort.get().0;
            if column.is_detail() || column == Column::Size && had_sizes {
                self.sort_entries(&mut entries, location.folder().unwrap_or_default());
            }
            *self.entries.borrow_mut() = entries;
            *self.listed.borrow_mut() = location.clone();
            if changed_place {
                self.found.borrow_mut().clear();
                self.searching.set(false);
                self.set_columns();
            }
            if !found {
                self.show_rows(keep && !changed_place);
            }
            if !keep || changed_place || self.watcher.borrow().is_none() {
                self.watch(&location);
            }
            self.ahead.set(0);
            self.prefetch(0);
            self.ask_all_details();
        }
    }

    /// Reads the folder again when it changes.
    fn watch(&self, location: &Location) {
        let Location::Folder(p) = location else { return };
        unsafe {
            let stop = Arc::new(Handle(CreateEventW(null(), 1, 0, null())));
            let path = listing::for_windows(p);
            let generation = self.generation.get();
            let post = poster(self.window);
            let thread_stop = stop.clone();
            std::thread::spawn(move || {
                let filter = FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_ATTRIBUTES
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE;
                let change = FindFirstChangeNotificationW(path.as_ptr(), 0, filter);
                if change == INVALID_HANDLE_VALUE {
                    return;
                }
                let handles = [change, thread_stop.0];
                while WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) == WAIT_OBJECT_0 {
                    post(Event::Changed { generation });
                    if FindNextChangeNotification(change) == 0 {
                        break;
                    }
                }
                FindCloseChangeNotification(change);
            });
            *self.watcher.borrow_mut() = Some(Watcher { stop });
        }
    }

    /// Reads Quick access now, and again whenever what is pinned there changes, also from
    /// Explorer. Windows writes it to a file among the jump lists of every program, so other
    /// changes there are told apart by that file's time.
    fn watch_quick_access(&self) {
        unsafe {
            let stop = Arc::new(Handle(CreateEventW(null(), 1, 0, null())));
            let post = poster(self.window);
            let thread_stop = stop.clone();
            std::thread::spawn(move || {
                CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
                let read = || {
                    if let Some(folders) = places::quick_access() {
                        post(Event::QuickAccess(folders));
                    }
                };
                read();
                let Some((folder, file)) = places::quick_access_store() else { return };
                let written = || std::fs::metadata(text(&file)).and_then(|m| m.modified()).ok();
                let change = FindFirstChangeNotificationW(
                    z(&folder).as_ptr(),
                    0,
                    FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_FILE_NAME,
                );
                if change == INVALID_HANDLE_VALUE {
                    return;
                }
                let mut last = written();
                let handles = [change, thread_stop.0];
                while WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) == WAIT_OBJECT_0 {
                    // Written in several steps: once they are done.
                    if WaitForSingleObject(thread_stop.0, 300) == WAIT_OBJECT_0 {
                        break;
                    }
                    let now = written();
                    if now != last {
                        last = now;
                        read();
                    }
                    if FindNextChangeNotification(change) == 0 {
                        break;
                    }
                }
                FindCloseChangeNotification(change);
            });
            *self.quick_watcher.borrow_mut() = Some(Watcher { stop });
        }
    }

    fn ask_sizes(&self) {
        let Some(folder) = self.current_folder() else { return };
        let names: Vec<Box<[u16]>> =
            self.entries.borrow().iter().filter(|e| e.is_dir()).map(|e| e.name.clone()).collect();
        self.service.ask(Ask::Sizes { generation: self.generation.get(), folder, names });
    }

    unsafe fn handle(&self, event: Event) {
        unsafe {
            match event {
                Event::Listed { load, location, result, keep } => {
                    if load == self.load.get() {
                        self.listed(location, result, keep);
                    }
                }
                Event::Changed { generation } => {
                    if generation != self.generation.get() {
                    } else if self.minimized.get() {
                        self.missed.set(true);
                    } else {
                        self.reload_later();
                    }
                }
                Event::Picture(done) => self.picture_done(done),
                Event::Details(done) => self.details_done(done),
                Event::Service(answer) => self.answered(answer),
                Event::Children { node, folders } => self.folders.children(self, node, folders),
                Event::HasFolders { node, has } => self.folders.has_folders(self, node, has),
                Event::QuickAccess(folders) => self.folders.quick_access(self, &folders),
                Event::Drives(drives) => {
                    self.folders.drives(self, &drives);
                    *self.drives.borrow_mut() = drives;
                    let location = self.location.borrow().clone();
                    self.crumbs.set(self, &location);
                }
            }
        }
    }

    fn read_drives(&self) {
        let post = poster(self.window);
        std::thread::spawn(move || {
            unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
            post(Event::Drives(places::drives()));
        });
    }

    /// What Explorer calls a drive, such as "Local Disk (C:)".
    fn drive_label(&self, root: &[u16]) -> Option<Vec<u16>> {
        self.drives.borrow().iter().find(|d| listing::same_path(&d.root, root)).map(|d| d.label.clone())
    }

    unsafe fn answered(&self, answer: Answer) {
        unsafe {
            match answer {
                Answer::Sizes { generation, names, sums } => {
                    if generation != self.generation.get() {
                        return;
                    }
                    let by_name: HashMap<Box<[u16]>, Option<crate::space::Sum>> = names.into_iter().zip(sums).collect();
                    // Something is written all the time, mostly too little to see.
                    let mut changed = false;
                    let first = self.entries.borrow().iter().all(|e| e.sum.is_none());
                    let shown = |sum: Option<crate::space::Sum>| sum.map(|s| human(s.size));
                    for e in self.entries.borrow_mut().iter_mut() {
                        if let Some(&sum) = by_name.get(&e.name)
                            && e.sum != sum
                        {
                            changed |= shown(e.sum) != shown(sum);
                            e.sum = sum;
                        }
                    }
                    if changed {
                        if self.sort.get().0 == Column::Size && !self.searching.get() {
                            // Only then to what is selected; later the list stays where it is.
                            if first { self.resort() } else { self.resort_in_place() }
                        } else {
                            self.redraw_columns(|c| c == Column::Size);
                        }
                        self.selection_changed();
                    }
                }
                Answer::Found { generation, rows, count, problem } => {
                    if generation != self.search_id.get() {
                        return;
                    }
                    let settings = self.settings.get();
                    let mut found: Vec<Entry> = rows
                        .into_iter()
                        .map(|r| {
                            let name = super::text::to_wide(&r.name);
                            let folder: Arc<[u16]> = super::text::to_wide(&r.folder).into();
                            let mut e = Entry {
                                key: listing::sort_key(&name),
                                shown: name.len().min(u16::MAX as usize) as u16,
                                name: name.into(),
                                folder: Some(folder),
                                attributes: if r.meta.is_dir {
                                    FILE_ATTRIBUTE_DIRECTORY
                                } else {
                                    FILE_ATTRIBUTE_NORMAL
                                },
                                size: if r.meta.is_dir { 0 } else { r.meta.size },
                                modified: unix_to_filetime(r.meta.modified),
                                icon: -1,
                                ..Default::default()
                            };
                            places::describe(&mut e, settings);
                            e
                        })
                        .collect();
                    self.sort_entries(&mut found, &[]);
                    *self.search_note.borrow_mut() = match problem {
                        Some(p) => p,
                        None if count as usize > found.len() => {
                            format!(
                                "Showing the first {} of {}",
                                self.formats.number(found.len() as u64),
                                self.formats.number(count)
                            )
                        }
                        None => String::new(),
                    };
                    // If it was already, this is the same search once more.
                    let was = self.searching.get();
                    if was {
                        self.move_on_after_delete(&found, &[]);
                    }
                    self.hold_selection();
                    *self.found.borrow_mut() = found;
                    self.searching.set(true);
                    if !was {
                        self.set_columns();
                    }
                    self.show_rows(was);
                }
                Answer::NoSearch => {}
            }
        }
    }

    unsafe fn picture_done(&self, done: Done) {
        unsafe {
            match done {
                Done::Picture(generation, key, picture) => {
                    if generation != self.generation.get() {
                        return;
                    }
                    let row = self.cache.borrow_mut().pending.remove(&key);
                    let shared = matches!(key, pictures::Key::Icon(..));
                    self.cache.borrow_mut().put(key, picture);
                    // Many files have the same icon. One made ahead is not on screen yet.
                    match row {
                        _ if shared => _ = InvalidateRect(self.list, null(), 0),
                        Some(row) => self.redraw(row),
                        None => {}
                    }
                }
                Done::Own(generation, path, icon, overlay) => {
                    if generation != self.generation.get() {
                        return;
                    }
                    let row = self.own_pending.borrow_mut().remove(&path);
                    self.own.borrow_mut().insert(path, (icon, overlay));
                    if let Some(row) = row {
                        self.redraw(row);
                    }
                }
            }
        }
    }

    // ---- searching

    unsafe fn clear_search(&self) {
        unsafe {
            self.quiet.set(true);
            SetWindowTextW(self.search, z(&[]).as_ptr());
            self.quiet.set(false);
            self.filter.borrow_mut().clear();
            self.search_id.set(self.search_id.get() + 1);
            KillTimer(self.window, TIMER_SEARCH);
            self.leave_found();
        }
    }

    /// Goes back to the folder's own files.
    unsafe fn leave_found(&self) {
        if self.searching.get() {
            self.hold_selection();
            self.searching.set(false);
            self.found.borrow_mut().clear();
            // They stood for what was found.
            self.rows.borrow_mut().clear();
            unsafe {
                SendMessageW(self.list, LVM_SETITEMCOUNT, 0, 0);
                self.set_columns();
            }
        }
    }

    unsafe fn search_changed(&self) {
        unsafe {
            if self.quiet.get() {
                return;
            }
            let typed = super::window_text(self.search);
            *self.filter.borrow_mut() = typed.trim().to_lowercase();
            self.search_id.set(self.search_id.get() + 1);
            self.leave_found();
            // What is in this folder at once; what is below it as soon as the index answers.
            self.show_rows(false);
            KillTimer(self.window, TIMER_SEARCH);
            if !typed.trim().is_empty() && self.current_folder().is_some() {
                SetTimer(self.window, TIMER_SEARCH, SEARCH_MS, None);
            }
        }
    }

    fn search_below(&self) {
        unsafe { KillTimer(self.window, TIMER_SEARCH) };
        let typed = unsafe { super::window_text(self.search) };
        let Some(folder) = self.current_folder() else { return };
        if typed.trim().is_empty() {
            return;
        }
        let query = service::query(&folder, &typed);
        self.service.ask(Ask::Search { generation: self.search_id.get(), query });
    }

    // ---- settings that Explorer shares

    /// Turns on or off one of Explorer's own settings, which applies to its windows too.
    fn toggle_setting(&self, hidden: bool) {
        let now = self.settings.get();
        let (name, value) = if hidden {
            ("Hidden", if now.hidden { 2u32 } else { 1 })
        } else {
            ("HideFileExt", if now.extensions { 1u32 } else { 0 })
        };
        unsafe {
            let key = z(&wide(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced"));
            let name = z(&wide(name));
            windows_sys::Win32::System::Registry::RegSetKeyValueW(
                windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                windows_sys::Win32::System::Registry::REG_DWORD,
                (&raw const value).cast(),
                4,
            );
        }
        // Explorer reads it again when told; telling every window may take a moment.
        std::thread::spawn(|| unsafe {
            let what = z(&wide("ShellState"));
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                what.as_ptr() as LPARAM,
                SMTO_ABORTIFHUNG,
                1000,
                null_mut(),
            );
        });
        settings_changed();
    }
}

/// Every window reads its settings again, and its folder if they changed.
fn settings_changed() {
    let now = Settings::read();
    let windows = WINDOWS.with(|w| w.borrow().clone());
    for window in windows {
        with(window, |b| {
            if b.settings.replace(now) != now {
                b.reload();
            }
        });
    }
}

fn unix_to_filetime(unix: u32) -> u64 {
    if unix == 0 { 0 } else { (unix as u64 + 11_644_473_600) * 10_000_000 }
}

fn filetime_to_unix(time: u64) -> u32 {
    (time / 10_000_000).saturating_sub(11_644_473_600).min(u32::MAX as u64) as u32
}

/// Something typed in the address bar: a place, a file to open, or a program to run.
/// What typing an address and pressing Enter does.
#[derive(Debug, PartialEq)]
enum Typed {
    Go(Location),
    /// A file, opened as if double-clicked.
    Open(Vec<u16>),
    /// A program, a web address or anything else Windows knows how to start, with arguments.
    Run(Vec<u16>, Option<Vec<u16>>),
    Missing,
}

/// As Explorer reads its address bar: places, paths from here, `..`, `%VARIABLES%`,
/// `shell:` folders, web addresses and programs with arguments.
unsafe fn resolve(typed: &str, here: Option<&[u16]>) -> Option<Typed> {
    let typed = typed.trim();
    if typed.is_empty() {
        return None;
    }
    let lower = typed.to_lowercase();
    if ["this pc", "computer", "my computer", "shell:mycomputerfolder"].contains(&lower.as_str()) {
        return Some(Typed::Go(Location::Computer));
    }
    let expanded = expand(typed);
    let unquoted = expanded.trim().trim_matches('"').trim();
    if lower.starts_with("shell:") {
        return Some(match unsafe { shell_folder(unquoted) } {
            Some(p) => Typed::Go(Location::Folder(p)),
            None => Typed::Run(wide(unquoted), None),
        });
    }
    if has_scheme(unquoted) {
        return Some(Typed::Run(wide(unquoted), None));
    }
    if let Some((p, folder)) = unsafe { existing(unquoted, here) } {
        return Some(if folder { Typed::Go(Location::Folder(p)) } else { Typed::Open(p) });
    }
    let (program, arguments) = split_command(&expanded);
    if unsafe { is_program(&program, here) } {
        return Some(Typed::Run(wide(&program), arguments.map(|a| wide(&a))));
    }
    Some(Typed::Missing)
}

/// Like `https:` or `ms-settings:`, which a drive letter is too short for.
fn has_scheme(s: &str) -> bool {
    match s.find(':') {
        Some(at) if at >= 2 => {
            s.as_bytes()[0].is_ascii_alphabetic()
                && s[..at].chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        }
        _ => false,
    }
}

/// The file or folder meant, from here if not a whole path, with its names written as they
/// are on disk. Whether it is a folder.
unsafe fn existing(typed: &str, here: Option<&[u16]>) -> Option<(Vec<u16>, bool)> {
    let mut s = typed.replace('/', "\\");
    let b = s.as_bytes();
    let drive = b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic();
    // `C:` alone, or `C:Windows`, would mean wherever this program happens to be on C:.
    if drive && (b.len() == 2 || b[2] != b'\\') {
        s.insert(2, '\\');
    }
    let whole = if drive || s.starts_with("\\\\") {
        s
    } else {
        let here = here?;
        if s.starts_with('\\') {
            // From the top of this drive.
            match here.get(..2) {
                Some(d) if d[1] == b':' as u16 => text(d) + &s,
                _ => return None,
            }
        } else {
            text(&join(here, &wide(&s)))
        }
    };
    let p = normalize(&unsafe { full_path(&whole) }?)?;
    let path = p.clone();
    let look = move || {
        let attributes = unsafe { GetFileAttributesW(listing::for_windows(&path).as_ptr()) };
        if attributes == INVALID_FILE_ATTRIBUTES {
            return None;
        }
        Some((unsafe { true_case(&path) }, attributes & FILE_ATTRIBUTE_DIRECTORY != 0))
    };
    // Reading the folder will tell what is the matter.
    in_time(&p, look).unwrap_or(Some((p, true)))
}

/// Asks about a path. `None` if it is on another computer that does not answer soon, so that no
/// window stands still for that.
fn in_time<T: Send + 'static>(path: &[u16], ask: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    if !listing::is_remote(path) {
        return Some(ask());
    }
    let (to, from) = std::sync::mpsc::channel();
    std::thread::spawn(move || to.send(ask()));
    from.recv_timeout(REMOTE_WAIT).ok()
}

/// With `.` and `..` worked out.
unsafe fn full_path(p: &str) -> Option<String> {
    let mut buffer = vec![0u16; 32_768];
    let n = unsafe { GetFullPathNameW(z(&wide(p)).as_ptr(), buffer.len() as u32, buffer.as_mut_ptr(), null_mut()) };
    let n = n as usize;
    (n > 0 && n < buffer.len()).then(|| text(&buffer[..n]))
}

/// Each name as it is written on disk, and short names like `PROGRA~1` in full.
unsafe fn true_case(p: &[u16]) -> Vec<u16> {
    unsafe {
        let mut buffer = vec![0u16; 32_768];
        let n = GetLongPathNameW(listing::for_windows(p).as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) as usize;
        let long = match normalize(&text(&buffer[..n.min(buffer.len())])) {
            Some(l) if n > 0 && n < buffer.len() => l,
            _ => p.to_vec(),
        };
        let Some(root) = listing::root_len(&long) else { return long };
        let mut out = long[..root].to_vec();
        for name in long[root..].split(|&c| c == BACKSLASH).filter(|n| !n.is_empty()) {
            if name.iter().any(|&c| c == b'*' as u16 || c == b'?' as u16) {
                return long;
            }
            let mut found: WIN32_FIND_DATAW = std::mem::zeroed();
            let handle = FindFirstFileW(listing::for_windows(&join(&out, name)).as_ptr(), &mut found);
            if handle == INVALID_HANDLE_VALUE {
                return long;
            }
            FindClose(handle);
            let length = found.cFileName.iter().position(|&c| c == 0).unwrap_or(found.cFileName.len());
            out = join(&out, &found.cFileName[..length]);
        }
        out
    }
}

/// A folder such as `shell:downloads`, if it is one on disk.
unsafe fn shell_folder(name: &str) -> Option<Vec<u16>> {
    unsafe {
        let mut list = null_mut();
        if SHParseDisplayName(z(&wide(name)).as_ptr(), null_mut(), &mut list, 0, null_mut()) < 0 || list.is_null() {
            return None;
        }
        let mut buffer = vec![0u16; 32_768];
        let found = SHGetPathFromIDListEx(list, buffer.as_mut_ptr(), buffer.len() as u32, 0) != 0;
        windows_sys::Win32::System::Com::CoTaskMemFree(list as *const _);
        if !found {
            return None;
        }
        let n = buffer.iter().position(|&c| c == 0).unwrap_or(0);
        normalize(&text(&buffer[..n]))
    }
}

/// The program and what follows it, which may be in quotes.
fn split_command(s: &str) -> (String, Option<String>) {
    let s = s.trim();
    let (program, rest) = match s.strip_prefix('"') {
        Some(quoted) => match quoted.find('"') {
            Some(end) => (&quoted[..end], &quoted[end + 1..]),
            None => (quoted, ""),
        },
        None => s.split_once(' ').unwrap_or((s, "")),
    };
    let rest = rest.trim();
    (program.to_string(), (!rest.is_empty()).then(|| rest.to_string()))
}

/// Whether Windows would find a program by this name, as Run does.
unsafe fn is_program(name: &str, here: Option<&[u16]>) -> bool {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        if name.is_empty() {
            return false;
        }
        if name.contains('\\') || name.contains('/') {
            return existing(name, here).is_some_and(|(_, folder)| !folder);
        }
        let exe = z(&wide(".exe"));
        if SearchPathW(null(), z(&wide(name)).as_ptr(), exe.as_ptr(), 0, null_mut(), null_mut()) > 0 {
            return true;
        }
        let file = if name.to_lowercase().ends_with(".exe") { name.to_string() } else { format!("{name}.exe") };
        let key = z(&wide(&format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{file}")));
        [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE].into_iter().any(|root| {
            RegGetValueW(root, key.as_ptr(), null(), RRF_RT_ANY, null_mut(), null_mut(), null_mut()) == ERROR_SUCCESS
        })
    }
}

/// With `%NAME%` replaced by what it stands for, as Explorer does.
fn expand(typed: &str) -> String {
    let mut out = String::new();
    let mut rest = typed;
    while let Some(start) = rest.find('%') {
        out += &rest[..start];
        let after = &rest[start + 1..];
        match after.find('%').map(|end| (&after[..end], end)) {
            Some((name, end)) if !name.is_empty() => {
                match std::env::var(name) {
                    Ok(value) => out += &value,
                    Err(_) => out += &rest[start..start + end + 2],
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out + rest
}

/// Opens a file or runs a program as if double-clicked, without waiting for it.
fn shell_open(path: Vec<u16>, folder: Option<Vec<u16>>, parameters: Option<Vec<u16>>) {
    std::thread::spawn(move || unsafe {
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let file = z(&path);
        let folder = folder.map(|f| z(&f));
        let parameters = parameters.map(|p| z(&p));
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC | SEE_MASK_FLAG_LOG_USAGE;
        info.lpFile = file.as_ptr();
        info.lpParameters = parameters.as_ref().map_or(null(), |p| p.as_ptr());
        info.lpDirectory = folder.as_ref().map_or(null(), |f| f.as_ptr());
        info.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut info);
    });
}

/// Keys for the folder windows, before the controls see them. True if handled.
pub fn translate(message: &MSG) -> bool {
    unsafe {
        if !matches!(message.message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_XBUTTONUP | WM_MOUSEWHEEL) {
            return false;
        }
        let root = GetAncestor(message.hwnd, GA_ROOT);
        let Some(b) = get(root) else { return false };
        match message.message {
            WM_KEYDOWN | WM_SYSKEYDOWN => b.key(message.hwnd, message.wParam as u16),
            WM_XBUTTONUP => {
                if (message.wParam >> 16) as u16 == XBUTTON1 {
                    b.go_back()
                } else {
                    b.go_forward()
                }
                true
            }
            WM_MOUSEWHEEL if message.hwnd == b.list && GetKeyState(VK_CONTROL as i32) < 0 => {
                b.zoom(((message.wParam >> 16) as i16) > 0);
                true
            }
            _ => false,
        }
    }
}

impl Browser {
    unsafe fn key(&self, focus: HWND, key: u16) -> bool {
        unsafe {
            let down = |k: VIRTUAL_KEY| GetKeyState(k as i32) < 0;
            let (shift, alt) = (down(VK_SHIFT), down(VK_MENU));
            // Ctrl and Alt together are AltGr, which types letters.
            let ctrl = down(VK_CONTROL) && !alt;
            let label = SendMessageW(self.list, LVM_GETEDITCONTROL, 0, 0) as HWND;
            if !label.is_null() && focus == label {
                return false;
            }
            let in_text = focus == self.search || focus == self.address_edit;
            let in_list = focus == self.list;
            match key {
                VK_LEFT if alt => self.go_back(),
                VK_RIGHT if alt => self.go_forward(),
                VK_UP if alt => self.go_up(),
                VK_BACK if !in_text => self.go_back(),
                VK_F5 => self.reload(),
                k if ctrl && !shift && k == b'R' as u16 => self.reload(),
                k if (alt && k == b'D' as u16) || (ctrl && k == b'L' as u16) || (k == VK_F4 && !alt) => {
                    self.edit_address()
                }
                k if (ctrl && (k == b'E' as u16 || k == b'F' as u16)) || k == VK_F3 => {
                    SetFocus(self.search);
                    SendMessageW(self.search, EM_SETSEL, 0, -1);
                }
                k if ctrl && !shift && k == b'N' as u16 => self.command(C_NEW_WINDOW),
                k if ctrl && k == b'W' as u16 => {
                    PostMessageW(self.window, WM_CLOSE, 0, 0);
                }
                k if ctrl && shift && k == b'N' as u16 => self.command(C_NEW_FOLDER),
                k if ctrl && shift && (b'1' as u16..=b'6' as u16).contains(&k) => {
                    self.set_mode(Mode::ALL[(k - b'1' as u16) as usize], true)
                }
                VK_TAB | VK_F6 => {
                    let order = [self.tree, self.list, self.search];
                    let visible: Vec<HWND> = order.into_iter().filter(|&w| IsWindowVisible(w) != 0).collect();
                    let at = visible.iter().position(|&w| w == focus).unwrap_or(0);
                    let next = if shift { (at + visible.len() - 1) % visible.len() } else { (at + 1) % visible.len() };
                    SetFocus(visible[next]);
                }
                VK_ESCAPE if focus == self.search => {
                    if super::window_text(self.search).is_empty() {
                        SetFocus(self.list);
                    } else {
                        self.clear_search();
                        self.show_rows(false);
                    }
                }
                VK_ESCAPE if focus == self.address_edit => self.end_address_edit(true),
                VK_RETURN if focus == self.search => {
                    self.search_below();
                    SetFocus(self.list);
                    if self.selected_count() == 0 && !self.rows.borrow().is_empty() {
                        self.select_only(0);
                    }
                }
                VK_RETURN if focus == self.address_edit => self.address_typed(),
                VK_RETURN if alt && (in_list || focus == self.tree) => self.command(C_PROPERTIES),
                VK_RETURN if in_list => self.command(if ctrl { C_OPEN_NEW_WINDOW } else { C_OPEN }),
                VK_F2 if in_list => self.command(C_RENAME),
                VK_DELETE if in_list => self.command(if shift { C_DELETE_FOR_GOOD } else { C_DELETE }),
                k if in_list && ctrl && shift && k == b'C' as u16 => self.command(C_COPY_PATH),
                k if in_list && ctrl && k == b'C' as u16 => self.command(C_COPY),
                k if in_list && ctrl && k == b'X' as u16 => self.command(C_CUT),
                k if focus == self.tree && ctrl && !shift && (k == b'C' as u16 || k == b'X' as u16) => {
                    self.folders.to_clipboard(self, k == b'X' as u16)
                }
                k if (in_list || focus == self.tree) && ctrl && k == b'V' as u16 => self.command(C_PASTE),
                k if in_list && ctrl && k == b'A' as u16 => self.command(C_SELECT_ALL),
                _ => return false,
            }
            true
        }
    }

    fn zoom(&self, bigger: bool) {
        let order = [Mode::Details, Mode::List, Mode::Small, Mode::Medium, Mode::Large, Mode::ExtraLarge];
        let at = order.iter().position(|&m| m == self.mode.get()).unwrap_or(0);
        let next = if bigger { (at + 1).min(order.len() - 1) } else { at.saturating_sub(1) };
        unsafe { self.set_mode(order[next], true) };
    }

    /// Where the window is, as it would be typed.
    fn address_text(&self) -> Vec<u16> {
        match &*self.location.borrow() {
            Location::Computer => wide("This PC"),
            Location::Folder(p) => p.clone(),
        }
    }

    fn text_height(&self) -> i32 {
        unsafe {
            let dc = GetDC(self.window);
            let old = SelectObject(dc, self.font.get());
            let mut metrics: TEXTMETRICW = std::mem::zeroed();
            GetTextMetricsW(dc, &mut metrics);
            SelectObject(dc, old);
            ReleaseDC(self.window, dc);
            metrics.tmHeight
        }
    }

    /// The address as text, all of it selected, as Ctrl+L or a click beside the folders does in
    /// Explorer. Again while typing, only selects it all.
    unsafe fn edit_address(&self) {
        unsafe {
            if !self.editing.replace(true) {
                SetWindowTextW(self.address_edit, z(&self.address_text()).as_ptr());
                SetWindowPos(self.address_edit, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
                InvalidateRect(self.address, null(), 0);
            }
            SetFocus(self.address_edit);
            SendMessageW(self.address_edit, EM_SETSEL, 0, -1);
        }
    }

    /// Back to the folders as buttons, and to the list if the keyboard was in the address.
    unsafe fn end_address_edit(&self, to_list: bool) {
        unsafe {
            if !self.editing.replace(false) {
                return;
            }
            if to_list && GetFocus() == self.address_edit {
                SetFocus(self.list);
            }
            ShowWindow(self.address_edit, SW_HIDE);
            InvalidateRect(self.address, null(), 0);
        }
    }

    unsafe fn address_typed(&self) {
        unsafe {
            let typed = super::window_text(self.address_edit);
            let here = self.current_folder();
            let Some(found) = resolve(&typed, here.as_deref()) else {
                self.end_address_edit(true);
                return;
            };
            if let Typed::Missing = found {
                let message = format!("issai can't find '{}'. Check the spelling and try again.", typed.trim());
                MessageBoxW(self.window, z(&wide(&message)).as_ptr(), z(&wide("File Browser")).as_ptr(), MB_ICONERROR);
                // Still there to correct.
                SetFocus(self.address_edit);
                SendMessageW(self.address_edit, EM_SETSEL, 0, -1);
                return;
            }
            self.end_address_edit(true);
            match found {
                Typed::Go(location) => self.go(location, How::Push, None),
                Typed::Open(file) => shell_open(file, here, None),
                // As from Run, in this folder.
                Typed::Run(program, arguments) => shell_open(program, here, arguments),
                Typed::Missing => {}
            }
        }
    }

    fn command(&self, id: u16) {
        unsafe {
            match id {
                C_BACK => self.go_back(),
                C_FORWARD => self.go_forward(),
                C_UP => self.go_up(),
                C_REFRESH => {
                    self.read_drives();
                    self.reload();
                }
                C_NEW_WINDOW => {
                    let path = self.current_folder().map(|p| text(&p));
                    let main = MAIN.with(|m| m.get());
                    open(&self.pipe, self.dev, main, path.as_deref(), false);
                }
                C_SORT => self.sort_menu(),
                C_VIEW => self.view_menu(),
                C_HIDDEN => self.toggle_setting(true),
                C_EXTENSIONS => self.toggle_setting(false),
                C_NAV_PANE => {
                    with_store(|s| s.tree = if s.tree > 0 { 0 } else { 220 });
                    self.layout();
                }
                C_ASCENDING | C_DESCENDING => {
                    let (column, _) = self.sort.get();
                    self.sort_by(column, Some(id == C_DESCENDING));
                }
                C_TERMINAL => {
                    let Some(folder) = self.current_folder() else { return };
                    let mut quoted = wide("-d \"");
                    quoted.extend_from_slice(&folder);
                    if folder.last() == Some(&BACKSLASH) {
                        quoted.push(b'.' as u16);
                    }
                    quoted.push(b'"' as u16);
                    let found = SearchPathW(null(), z(&wide("wt.exe")).as_ptr(), null(), 0, null_mut(), null_mut()) > 0
                        || std::env::var_os("LOCALAPPDATA")
                            .is_some_and(|d| PathBuf::from(d).join(r"Microsoft\WindowsApps\wt.exe").exists());
                    if found {
                        shell_open(wide("wt.exe"), Some(folder), Some(quoted));
                    } else {
                        shell_open(wide("cmd.exe"), Some(folder), None);
                    }
                }
                C_USERS => {
                    if let [path] = &self.selected_paths()[..] {
                        super::tasks::show_users(&self.pipe, &text(path));
                    }
                }
                C_USAGE => {
                    let path = self.current_folder().map(|p| text(&p));
                    super::usage::open(&self.pipe, path.as_deref(), None, self.dev, false);
                }
                id if (C_MODE..C_MODE + Mode::ALL.len() as u16).contains(&id) => {
                    self.set_mode(Mode::ALL[(id - C_MODE) as usize], true)
                }
                id if (C_SORT_BY..C_SORT_BY + Column::ALL.len() as u16).contains(&id) => {
                    self.sort_by(Column::ALL[(id - C_SORT_BY) as usize], None)
                }
                _ => self.item_command(id),
            }
        }
    }

    unsafe fn sort_menu(&self) {
        unsafe {
            let menu = CreatePopupMenu();
            let (now, descending) = self.sort.get();
            let columns = self.columns.borrow().clone();
            for c in &columns {
                let id = C_SORT_BY + Column::ALL.iter().position(|x| x == c).unwrap_or(0) as u16;
                AppendMenuW(menu, MF_STRING, id as usize, z(&wide(&self.column_title(*c))).as_ptr());
                if *c == now {
                    CheckMenuRadioItem(menu, id as u32, id as u32, id as u32, MF_BYCOMMAND);
                }
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, C_ASCENDING as usize, z(&wide("&Ascending")).as_ptr());
            AppendMenuW(menu, MF_STRING, C_DESCENDING as usize, z(&wide("D&escending")).as_ptr());
            let chosen = if descending { C_DESCENDING } else { C_ASCENDING } as u32;
            CheckMenuRadioItem(menu, chosen, chosen, chosen, MF_BYCOMMAND);
            let p = toolbar::below(self.tools, C_SORT);
            let id = TrackPopupMenu(menu, TPM_RETURNCMD, p.x, p.y, 0, self.window, null());
            DestroyMenu(menu);
            if id != 0 {
                self.command(id as u16);
            }
        }
    }

    unsafe fn view_menu(&self) {
        unsafe {
            let menu = self.view_items();
            let p = toolbar::below(self.tools, C_VIEW);
            let id = TrackPopupMenu(menu, TPM_RETURNCMD, p.x, p.y, 0, self.window, null());
            DestroyMenu(menu);
            if id != 0 {
                self.command(id as u16);
            }
        }
    }

    unsafe fn view_items(&self) -> HMENU {
        unsafe {
            let menu = CreatePopupMenu();
            for (i, m) in Mode::ALL.iter().enumerate() {
                AppendMenuW(menu, MF_STRING, C_MODE as usize + i, z(&wide(m.title())).as_ptr());
            }
            let now = C_MODE as u32 + Mode::ALL.iter().position(|&m| m == self.mode.get()).unwrap_or(0) as u32;
            CheckMenuRadioItem(menu, now, now, now, MF_BYCOMMAND);
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            let s = self.settings.get();
            let check = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };
            AppendMenuW(menu, MF_STRING | check(s.hidden), C_HIDDEN as usize, z(&wide("&Hidden Items")).as_ptr());
            AppendMenuW(
                menu,
                MF_STRING | check(s.extensions),
                C_EXTENSIONS as usize,
                z(&wide("File Name E&xtensions")).as_ptr(),
            );
            let tree = with_store(|s| s.tree > 0);
            AppendMenuW(menu, MF_STRING | check(tree), C_NAV_PANE as usize, z(&wide("&Navigation Pane")).as_ptr());
            menu
        }
    }

    /// Remembers how this folder is shown.
    /// Windows keeps them too, and gives them back quickly.
    fn forget_pictures(&self) {
        *self.cache.borrow_mut() = Cache::default();
        self.ahead.set(0);
    }

    fn remember_view(&self) {
        if let Some(folder) = self.location.borrow().folder() {
            let (column, descending) = self.sort.get();
            with_store(|s| {
                s.remember(folder, (self.mode.get(), column, descending));
                s.save();
            });
        }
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
            // These would only beep.
            WM_CHAR if [VK_RETURN, VK_ESCAPE, VK_TAB].contains(&(wparam as u16)) => return 0,
            WM_CHAR if wparam == 0x7F => {
                super::delete_word(window);
                return 0;
            }
            // Ctrl+A, which an edit box of Windows does not know everywhere.
            WM_CHAR if wparam == 1 => {
                SendMessageW(window, EM_SETSEL, 0, -1);
                return 0;
            }
            WM_KILLFOCUS => {
                // Typing stops when the keyboard goes elsewhere in the window, but not when the
                // window itself is left: on return the text is still there, as in Explorer.
                let root = GetAncestor(window, GA_ROOT);
                let to = wparam as HWND;
                if !to.is_null() && GetAncestor(to, GA_ROOT) == root {
                    with(root, |b| {
                        if window == b.address_edit {
                            b.end_address_edit(false);
                        }
                    });
                }
            }
            _ => {}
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
            WM_DESTROY => ops::stop_drops(window),
            WM_LBUTTONDOWN if wparam & WITH_CTRL_OR_SHIFT == 0 => {
                with(GetParent(window), |b| b.pressed(lparam as i16 as i32, (lparam >> 16) as i16 as i32));
            }
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if let Some(r) = super::theme::control_color(window, message, wparam) {
            return r;
        }
        if message == WM_NOTIFY
            && let Some(r) = super::theme::notify(lparam)
        {
            return r;
        }
        match message {
            WM_THEMECHANGED => {
                // The toolbars' icons are drawn in the colours of the theme.
                with(window, |b| b.apply_dpi());
                InvalidateRect(window, null(), 1);
            }
            WM_BROWSE => {
                let event = Box::from_raw(lparam as *mut Event);
                with(window, |b| b.handle(*event));
                return 0;
            }
            WM_SELECTION => {
                with(window, |b| {
                    b.selection_posted.set(false);
                    b.selection_changed();
                });
                return 0;
            }
            WM_RENAMED => {
                let renamed = Box::from_raw(lparam as *mut (Vec<u16>, String));
                with(window, |b| b.finish_rename(renamed.0, &renamed.1));
                return 0;
            }
            WM_SIZE => {
                with(window, |b| match wparam as u32 {
                    SIZE_MINIMIZED => {
                        b.minimized.set(true);
                        b.service.ask(Ask::Rest);
                        b.forget_pictures();
                    }
                    _ => {
                        b.layout();
                        let back = b.minimized.replace(false);
                        if b.missed.replace(false) {
                            b.reload();
                        } else if back {
                            b.ask_sizes();
                        }
                    }
                });
                return 0;
            }
            WM_DPICHANGED => {
                with(window, |b| {
                    let before = b.dpi.replace((wparam & 0xFFFF) as u32) as i32;
                    let r = &*(lparam as *const RECT);
                    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
                    SetWindowPos(window, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
                    b.apply_dpi();
                    for i in 0..b.columns.borrow().len() {
                        let width = SendMessageW(b.list, LVM_GETCOLUMNWIDTH, i, 0) as i32;
                        let width = width * b.dpi.get() as i32 / before.max(1);
                        SendMessageW(b.list, LVM_SETCOLUMNWIDTH, i, width as LPARAM);
                    }
                });
                return 0;
            }
            WM_TIMER => {
                with(window, |b| match wparam {
                    // Rather than begin once more, and never get done where that takes long.
                    TIMER_RELOAD if b.loading.get() => {
                        KillTimer(window, TIMER_RELOAD);
                        b.reload_due.set(false);
                        b.load_again.set(true);
                    }
                    TIMER_RELOAD => b.reload(),
                    TIMER_SEARCH => b.search_below(),
                    TIMER_DETAILS => b.show_details(),
                    TIMER_WORKING => {
                        KillTimer(window, TIMER_WORKING);
                        if b.loading.get() {
                            // Taking a while: show that, rather than what was there before.
                            b.entries.borrow_mut().clear();
                            *b.listed.borrow_mut() = b.location.borrow().clone();
                            b.set_columns();
                            // What to select is for when it is there.
                            let restore = b.restore.borrow_mut().take();
                            b.show_rows(false);
                            *b.restore.borrow_mut() = restore;
                        }
                    }
                    _ => {}
                });
                return 0;
            }
            WM_COMMAND => {
                let (id, code) = (wparam as u16, (wparam >> 16) as u32);
                with(window, |b| {
                    if id == ID_SEARCH {
                        if code == EN_CHANGE {
                            b.search_changed();
                        }
                    } else if id == ID_ADDRESS_EDIT {
                    } else if id == look::ID_PLACES {
                        look::places_menu(window);
                    } else if lparam == 0 || code == BN_CLICKED {
                        b.command(id);
                    }
                });
                return 0;
            }
            WM_NOTIFY => {
                if let Some(Some(result)) = with(window, |b| b.notify(lparam as *const NMHDR)) {
                    return result;
                }
            }
            WM_CONTEXTMENU => {
                let (x, y) = (lparam as i16 as i32, (lparam >> 16) as i16 as i32);
                let handled = with(window, |b| {
                    let header = SendMessageW(b.list, LVM_GETHEADER, 0, 0) as HWND;
                    if wparam as HWND == b.list || wparam as HWND == header {
                        b.context_menu(x, y);
                        true
                    } else if wparam as HWND == b.tree {
                        b.folders.context_menu(b, x, y);
                        true
                    } else {
                        false
                    }
                });
                if handled == Some(true) {
                    return 0;
                }
            }
            WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR => {
                if let Some(result) = super::explorer::forward(message, wparam, lparam) {
                    return result;
                }
            }
            WM_SETCURSOR if wparam as HWND == window => {
                let mut p: POINT = std::mem::zeroed();
                GetCursorPos(&mut p);
                ScreenToClient(window, &mut p);
                if with(window, |b| b.on_splitter(p.x, p.y)) == Some(true) {
                    SetCursor(LoadCursorW(null_mut(), IDC_SIZEWE));
                    return 1;
                }
            }
            WM_LBUTTONDOWN => {
                let (x, y) = (lparam as i16 as i32, (lparam >> 16) as i16 as i32);
                with(window, |b| {
                    if b.on_splitter(x, y) {
                        b.split_drag.set(true);
                        SetCapture(window);
                    }
                });
                return 0;
            }
            WM_MOUSEMOVE => {
                let x = lparam as i16 as i32;
                with(window, |b| {
                    // Something else may have taken the mouse meanwhile.
                    if wparam & LEFT_BUTTON == 0 {
                        b.split_drag.set(false);
                    }
                    if b.split_drag.get() {
                        let dpi = b.dpi.get() as i32;
                        let w = (x * 96 / dpi).clamp(80, 900);
                        with_store(|s| s.tree = w);
                        b.layout();
                    }
                });
                return 0;
            }
            WM_LBUTTONUP => {
                with(window, |b| {
                    if b.split_drag.replace(false) {
                        ReleaseCapture();
                        with_store(|s| s.save());
                    }
                });
                return 0;
            }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(window, &mut ps);
                with(window, |b| {
                    // A line under the commands, and one beside the folders.
                    let mut r: RECT = std::mem::zeroed();
                    GetWindowRect(b.tree, &mut r);
                    MapWindowPoints(null_mut(), window, (&raw mut r).cast(), 2);
                    let mut client: RECT = std::mem::zeroed();
                    GetClientRect(window, &mut client);
                    let color = super::theme::palette().line;
                    draw::fill(dc, &RECT { top: r.top - 1, bottom: r.top, ..client }, color);
                    if IsWindowVisible(b.tree) != 0 {
                        let x = r.right + b.scaled(2);
                        draw::fill(dc, &RECT { left: x, right: x + 1, top: r.top, bottom: r.bottom }, color);
                    }
                });
                EndPaint(window, &ps);
                return 0;
            }
            WM_CLIPBOARDUPDATE => {
                with(window, |b| {
                    if GetClipboardSequenceNumber() != b.cut_sequence.get() && !b.cut.borrow().is_empty() {
                        b.cut.borrow_mut().clear();
                        InvalidateRect(b.list, null(), 0);
                    }
                    b.selection_changed();
                });
            }
            WM_SETTINGCHANGE => {
                super::theme::setting_changed(lparam);
                settings_changed();
            }
            WM_DEVICECHANGE => {
                // A drive came or went.
                if wparam == 0x8000 || wparam == 0x8004 {
                    with(window, |b| {
                        b.read_drives();
                        if *b.location.borrow() == Location::Computer {
                            b.reload();
                        }
                    });
                }
            }
            WM_APPCOMMAND => {
                let command = ((lparam >> 16) & 0x0FFF) as u32;
                let handled = with(window, |b| match command {
                    APPCOMMAND_BROWSER_BACKWARD => {
                        b.go_back();
                        true
                    }
                    APPCOMMAND_BROWSER_FORWARD => {
                        b.go_forward();
                        true
                    }
                    APPCOMMAND_BROWSER_REFRESH => {
                        b.reload();
                        true
                    }
                    _ => false,
                });
                if handled == Some(true) {
                    return 1;
                }
            }
            WM_ACTIVATE => {
                // Clipboard contents may have changed elsewhere.
                with(window, |b| b.selection_changed());
                let minimized = (wparam >> 16) & 0xFFFF != 0;
                let behind = (wparam & 0xFFFF) as u32 == WA_INACTIVE;
                with(window, |b| b.service.ask(Ask::Behind(behind)));
                if (wparam & 0xFFFF) as u32 == WA_INACTIVE {
                    let focus = GetFocus();
                    if !focus.is_null() && IsChild(window, focus) != 0 {
                        with(window, |b| b.last_focus.set(focus));
                    }
                } else if !minimized {
                    with(window, |b| {
                        let last = b.last_focus.get();
                        let usable = !last.is_null() && IsWindow(last) != 0 && IsWindowVisible(last) != 0;
                        SetFocus(if usable { last } else { b.list });
                    });
                    return 0;
                }
            }
            WM_CLOSE => {
                with(window, |b| {
                    b.remember_place();
                    b.remember_view();
                });
                DestroyWindow(window);
                return 0;
            }
            WM_DESTROY => {
                RemoveClipboardFormatListener(window);
                WINDOWS.with(|w| w.borrow_mut().retain(|&x| x != window));
                if !is_open() {
                    KNOWN.with(|k| *k.borrow_mut() = HashMap::new());
                    let main = MAIN.with(|m| m.get());
                    if !main.is_null() {
                        PostMessageW(main, super::WM_USAGE_CLOSED, 0, 0);
                    }
                }
            }
            WM_NCDESTROY => {
                let raw = SetWindowLongPtrW(window, GWLP_USERDATA, 0) as *const Browser;
                if !raw.is_null() {
                    with_browser_dropped(Rc::from_raw(raw));
                }
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

/// Frees what the window had, once nothing uses it any more.
fn with_browser_dropped(b: Rc<Browser>) {
    unsafe {
        for list in b.images.get() {
            if list != 0 {
                ImageList_Destroy(list);
            }
        }
        let blank = b.blank.get();
        if blank != 0 {
            ImageList_Destroy(blank);
        }
        DeleteObject(b.font.get());
    }
    drop(b);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn always_has_columns() {
        for saved in ["", "maximized=1\ncolumns=\n"] {
            assert_eq!(Store::parse(saved).columns, DEFAULT_COLUMNS);
        }
        assert_eq!(Store::parse(&format!("columns={}", Column::Size.code())).columns, [Column::Name, Column::Size]);
    }

    #[test]
    fn reads_typed_addresses_as_explorer_does() {
        let base = std::env::temp_dir().join(format!("issai-typed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("Sub Folder")).unwrap();
        std::fs::write(base.join("Sub Folder").join("Note.txt"), "x").unwrap();
        // The temporary folder may be given in short names.
        let root = unsafe { true_case(&normalize(base.to_str().unwrap()).unwrap()) };
        let sub = join(&root, &wide("Sub Folder"));
        let note = join(&sub, &wide("Note.txt"));
        let folder = |p: &[u16]| Some(Typed::Go(Location::Folder(p.to_vec())));
        let read = |typed: &str, here: Option<&[u16]>| unsafe { resolve(typed, here) };
        unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };

        assert_eq!(read("  ", Some(&root)), None);
        assert_eq!(read("This PC", None), Some(Typed::Go(Location::Computer)));
        // From here, in any case, with the names as they are on disk.
        assert_eq!(read("sub folder", Some(&root)), folder(&sub));
        assert_eq!(read("..", Some(&sub)), folder(&root));
        assert_eq!(read(r".\SUB FOLDER\.\note.TXT", Some(&root)), Some(Typed::Open(note.clone())));
        // Whole paths, in quotes, with slashes, with dots in the middle.
        let quoted = format!("\"{}/sub folder/\"", text(&root));
        assert_eq!(read(&quoted, None), folder(&sub));
        let dotted = format!(r"{}\Sub Folder\..\Sub Folder", text(&root));
        assert_eq!(read(&dotted, None), folder(&sub));
        assert_eq!(read("c:", None), folder(&wide(r"C:\")));
        assert_eq!(
            read("c:/windows/system32/../web", None),
            folder(&wide(&format!(r"{}\Web", std::env::var("SystemRoot").unwrap())))
        );
        let windows = std::env::var("SystemRoot").unwrap();
        assert_eq!(read("%systemroot%", None), folder(&wide(&windows)));
        assert_eq!(read("shell:windows", None), folder(&wide(&windows)));
        // What is not a place starts as from Run.
        assert_eq!(read("https://example.com", None), Some(Typed::Run(wide("https://example.com"), None)));
        assert_eq!(read("cmd /k dir", Some(&root)), Some(Typed::Run(wide("cmd"), Some(wide("/k dir")))));
        assert_eq!(read("no such thing here", Some(&root)), Some(Typed::Missing));
        assert_eq!(read(r"Z:\surely\not\there", None), Some(Typed::Missing));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
