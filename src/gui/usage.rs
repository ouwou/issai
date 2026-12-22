//! The Disk Usage window: what takes up space, as an expandable tree of folders, a list of file
//! types and a map of everything, straight from the index without scanning anything.

mod fetch;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::integrate::side;
use super::text::{Formats, date, to_wide};
use super::treemap::Layout;
use super::{TITLE, bars, copy, draw, explorer, look, popup, shell, show_in_folder, wide};
use crate::space::{Drive, Listing, Measure, Node, NodeKind, Sum, Type, extension, human};
use fetch::{Event, Fetcher, Job};

const CLASS: &str = "issai-usage";
const MAP_CLASS: &str = "issai-map";
const WM_USAGE: u32 = WM_APP + 20;
const TIMER: usize = 1;
const TICK_MS: u32 = 1000;
/// How long to wait for the service if it does not answer.
const RETRY: Duration = Duration::from_secs(2);
/// How long the problem of a command is shown at least.
const SHOW_PROBLEM: Duration = Duration::from_secs(10);
/// Keeps the service refreshing below this fraction of the time, if the window is in front or not.
const REFRESH_COST: [u32; 2] = [20, 60];
const MIN_REFRESH: Duration = Duration::from_secs(1);
/// Items listed per folder at first; more on request.
const LIMIT: u32 = 1000;
const TYPES: u32 = 1000;
/// Most rectangles in the map, and the smallest worth drawing, in pixels.
const MAX_NODES: u32 = 60_000;
const MIN_AREA: u64 = 4;

const ID_DRIVES: u16 = 500;
const ID_UP: u16 = 501;
const ID_PATH: u16 = 502;
const ID_TREE: u16 = 503;
const ID_TYPES: u16 = 504;
const ID_MAP: u16 = 505;
const ID_NOTICE: u16 = 506;

const CMD_OPEN: u16 = 600;
const CMD_SHOW: u16 = 601;
const CMD_COPY_PATH: u16 = 602;
const CMD_ZOOM: u16 = 603;
const CMD_UP: u16 = 604;
const CMD_SEARCH: u16 = 605;
const CMD_REFRESH: u16 = 606;
const CMD_CHANGES: u16 = 607;

const NAME: i32 = 0;
const SHARE: i32 = 1;
const SIZE: i32 = 2;
const ALLOCATED: i32 = 3;
const FILES: i32 = 4;
const FOLDERS: i32 = 5;
const MODIFIED: i32 = 6;
/// Title, alignment, width at 96 DPI.
const TREE_COLUMNS: [(&str, i32, i32); 7] = [
    ("Name", LVCFMT_LEFT, 230),
    ("% of Parent", LVCFMT_LEFT, 122),
    ("Size", LVCFMT_RIGHT, 72),
    ("Size on Disk", LVCFMT_RIGHT, 98),
    ("Files", LVCFMT_RIGHT, 66),
    ("Folders", LVCFMT_RIGHT, 60),
    ("Date Modified", LVCFMT_LEFT, 125),
];
const TYPE_COLUMNS: [(&str, i32, i32); 5] = [
    ("Type", LVCFMT_LEFT, 64),
    ("Description", LVCFMT_LEFT, 120),
    ("Size", LVCFMT_RIGHT, 86),
    ("%", LVCFMT_RIGHT, 48),
    ("Files", LVCFMT_RIGHT, 58),
];

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Folder,
    File,
    /// Stands for whatever a folder holds beyond what is listed.
    More,
}

struct Row {
    /// Tells which row a listing is for, whatever moved meanwhile.
    key: u64,
    depth: u16,
    kind: Kind,
    name: Vec<u8>,
    /// Full path, WTF-8. For `More`, that of the folder.
    path: Vec<u8>,
    sum: Sum,
    modified: u32,
    /// Of what is in its folder, 0 to 1.
    share: f64,
    expanded: bool,
    loading: bool,
    /// How many items to list when expanded.
    limit: u32,
    /// For `More`: how many items it stands for.
    more: u32,
}

impl Row {
    /// Whether it is a folder with anything in it.
    fn can_expand(&self) -> bool {
        self.kind == Kind::Folder && (self.depth == 0 || self.sum.files > 0 || self.sum.folders > 0)
    }
}

#[derive(Default)]
struct Map {
    nodes: Vec<Node>,
    layout: Layout,
    colors: Vec<[u8; 3]>,
    pixels: Vec<u32>,
    /// What it was painted for: a size, and light or dark.
    dark: bool,
    width: i32,
    height: i32,
    /// The area the nodes were asked for, to know when more detail is worth asking for.
    asked_area: i64,
    selected: Option<usize>,
    hover: Option<usize>,
}

struct Usage {
    window: HWND,
    places: HWND,
    notice: HWND,
    drives_box: HWND,
    up: HWND,
    path_box: HWND,
    tree: HWND,
    types_list: HWND,
    map_window: HWND,
    status: HWND,
    font: Cell<HFONT>,
    dpi: Cell<u32>,
    theme: Cell<HTHEME>,
    fetcher: Fetcher,
    formats: Formats,
    dev: bool,

    measure: Cell<Measure>,
    root: RefCell<Vec<u8>>,
    /// Changes with the root and the measure, so that late answers for another view are ignored.
    view: Cell<u64>,
    next_key: Cell<u64>,
    rows: RefCell<Vec<Row>>,
    drives: RefCell<Vec<Drive>>,
    indexing: RefCell<String>,
    types: RefCell<Vec<Type>>,
    other_types: Cell<Sum>,
    palette: RefCell<HashMap<Vec<u8>, [u8; 3]>>,
    highlight: RefCell<Option<Vec<u8>>>,
    descriptions: RefCell<HashMap<Vec<u8>, String>>,
    icons: RefCell<HashMap<Vec<u8>, i32>>,
    map: RefCell<Map>,
    /// Names from the root down to something to select once it is listed.
    reveal: RefCell<Option<Vec<Vec<u8>>>>,
    stamp: Cell<u64>,
    /// No check for changes before this, while the service cannot be reached.
    next_refresh: Cell<Instant>,
    /// What the service spent on the latest refresh, and when it last answered or was asked. Until
    /// a new refresh has its first answer, the cost of the one before stands for it.
    spent: Cell<Duration>,
    answered: Cell<Instant>,
    asked_anew: Cell<bool>,
    /// Look for changes at the next tick, whatever the cost.
    soon: Cell<bool>,
    failed: Cell<bool>,
    problem: RefCell<String>,
    /// Until when what went wrong with a command stays, which nothing that comes later corrects.
    problem_until: Cell<Instant>,
    /// Fractions of the window: the tree's width, and the height above the map.
    split: Cell<(f64, f64)>,
    dragging: Cell<u8>,
}

impl Drop for Usage {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.font.get());
            CloseThemeData(self.theme.get());
        }
    }
}

thread_local! {
    static USAGE: OnceCell<Usage> = const { OnceCell::new() };
}

fn with_usage<T>(f: impl FnOnce(&Usage) -> T) -> Option<T> {
    USAGE.with(|u| u.get().map(f))
}

/// Shows the window, at `path` if given, selecting `select` within it.
pub fn open(pipe: &str, path: Option<&str>, select: Option<&str>, dev: bool, offscreen: bool) {
    unsafe {
        if USAGE.with(|u| u.get().is_none()) && !create(pipe, dev, offscreen) {
            return;
        }
        with_usage(|u| u.open(path, select, offscreen));
    }
}

/// Lets go of everything, if there is a window.
pub fn close() {
    with_usage(|u| unsafe { u.close() });
}

pub fn window() -> Option<HWND> {
    with_usage(|u| u.window)
}

pub fn is_visible() -> bool {
    with_usage(|u| unsafe { IsWindowVisible(u.window) != 0 }).unwrap_or(false)
}

unsafe fn create(pipe: &str, dev: bool, offscreen: bool) -> bool {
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
        let map_name = wide(MAP_CLASS);
        class.lpfnWndProc = Some(map_proc);
        class.style = CS_DBLCLKS;
        class.lpszClassName = map_name.as_ptr();
        class.hIcon = null_mut();
        class.hIconSm = null_mut();
        RegisterClassExW(&class);

        let dpi = GetDpiForSystem() as i32;
        let (ex, x) = if offscreen { (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, -20_000) } else { (0, CW_USEDEFAULT) };
        let title = wide(&format!("Disk Usage - {TITLE}"));
        let inside = side::host();
        let style = if inside.is_some() { WS_CHILD } else { WS_OVERLAPPEDWINDOW };
        let window = CreateWindowExW(
            ex,
            class_name.as_ptr(),
            title.as_ptr(),
            style | WS_CLIPCHILDREN,
            x,
            if offscreen { 0 } else { CW_USEDEFAULT },
            1240 * dpi / 96,
            780 * dpi / 96,
            inside.unwrap_or(null_mut()),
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
        let up = look::button(window, ID_UP, "Up", look::UP | look::QUIET);
        look::explain(window, &[(places, look::PLACES_TIP), (up, "Up (Backspace)")]);
        let drives_box = child("COMBOBOX", "", 0, WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32, ID_DRIVES);
        let path_box = child("EDIT", "", WS_EX_CLIENTEDGE, WS_TABSTOP | ES_AUTOHSCROLL as u32, ID_PATH);
        SetWindowSubclass(path_box, Some(path_proc), 1, 0);
        let list_style =
            WS_TABSTOP | LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS | LVS_SINGLESEL | LVS_SHAREIMAGELISTS;
        let tree = child("SysListView32", "", 0, list_style, ID_TREE);
        let types_list = child("SysListView32", "", 0, list_style, ID_TYPES);
        SetWindowSubclass(tree, Some(tree_proc), 1, 0);
        let map_window = CreateWindowExW(
            0,
            map_name.as_ptr(),
            null(),
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            0,
            0,
            window,
            ID_MAP as usize as HMENU,
            instance,
            null(),
        );
        let status = child("msctls_statusbar32", "", 0, SBARS_SIZEGRIP, 0);

        let mut info: SHFILEINFOW = std::mem::zeroed();
        let images = SHGetFileInfoW(
            wide("x.txt").as_ptr(),
            0x80,
            &mut info,
            size_of_val(&info) as u32,
            SHGFI_USEFILEATTRIBUTES | SHGFI_SYSICONINDEX | SHGFI_SMALLICON,
        );
        for (list, columns) in [(tree, &TREE_COLUMNS[..]), (types_list, &TYPE_COLUMNS[..])] {
            let extended = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
            SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, extended as LPARAM);
            SetWindowTheme(list, wide("Explorer").as_ptr(), null());
            SendMessageW(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, images as LPARAM);
            for (i, (title, format, _)) in columns.iter().enumerate() {
                let mut title = wide(title);
                let mut column: LVCOLUMNW = std::mem::zeroed();
                column.mask = LVCF_TEXT | LVCF_FMT;
                column.fmt = *format;
                column.pszText = title.as_mut_ptr();
                SendMessageW(list, LVM_INSERTCOLUMNW, i, &column as *const _ as LPARAM);
            }
        }

        let target = window as isize;
        let fetcher = Fetcher::start(pipe.to_string(), move |event| {
            let boxed = Box::into_raw(Box::new(event));
            if PostMessageW(target as HWND, WM_USAGE, 0, boxed as LPARAM) == 0 {
                drop(Box::from_raw(boxed));
            }
        });
        let usage = Usage {
            window,
            places,
            notice: look::notice(window, ID_NOTICE),
            drives_box,
            up,
            path_box,
            tree,
            types_list,
            map_window,
            status,
            font: Cell::new(null_mut()),
            dpi: Cell::new(GetDpiForWindow(window)),
            theme: Cell::new(0),
            fetcher,
            formats: Formats::new(),
            dev,
            measure: Cell::new(Measure::Allocated),
            root: RefCell::default(),
            view: Cell::new(0),
            next_key: Cell::new(1),
            rows: RefCell::default(),
            drives: RefCell::default(),
            indexing: RefCell::default(),
            types: RefCell::default(),
            other_types: Cell::default(),
            palette: RefCell::default(),
            highlight: RefCell::default(),
            descriptions: RefCell::default(),
            icons: RefCell::default(),
            map: RefCell::default(),
            reveal: RefCell::default(),
            stamp: Cell::new(0),
            next_refresh: Cell::new(Instant::now()),
            spent: Cell::new(Duration::ZERO),
            answered: Cell::new(Instant::now()),
            asked_anew: Cell::new(false),
            soon: Cell::new(false),
            failed: Cell::new(false),
            problem: RefCell::default(),
            problem_until: Cell::new(Instant::now()),
            split: Cell::new((0.66, 0.5)),
            dragging: Cell::new(0),
        };
        USAGE.with(|u| u.set(usage).ok().expect("set once"));
        super::theme::apply(window);
        with_usage(|u| u.apply_dpi());
        true
    }
}

/// Paths joined the way Windows writes them.
fn join(folder: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = folder.to_vec();
    if path.last() != Some(&b'\\') {
        path.push(b'\\');
    }
    path.extend_from_slice(name);
    path
}

/// The folder a path is in, if it is not a drive's root.
fn parent_of(path: &[u8]) -> Option<Vec<u8>> {
    let trimmed = path.strip_suffix(b"\\").unwrap_or(path);
    let cut = trimmed.iter().rposition(|&b| b == b'\\')?;
    let parent = &trimmed[..cut];
    Some(if parent.ends_with(b":") { join(parent, b"") } else { parent.to_vec() })
}

/// The names leading from `root` to `path`, if it is inside.
fn names_below(root: &[u8], path: &[u8]) -> Option<Vec<Vec<u8>>> {
    let root = root.strip_suffix(b"\\").unwrap_or(root);
    if path.len() < root.len() || !path[..root.len()].eq_ignore_ascii_case(root) {
        return None;
    }
    let rest = &path[root.len()..];
    if !rest.is_empty() && rest[0] != b'\\' {
        return None;
    }
    Some(rest.split(|&b| b == b'\\').filter(|n| !n.is_empty()).map(<[u8]>::to_vec).collect())
}

fn text(path: &[u8]) -> String {
    String::from_utf16_lossy(&to_wide(path))
}

fn terminated(path: &[u8]) -> Vec<u16> {
    let mut w = to_wide(path);
    w.push(0);
    w
}

/// A colour for each of the biggest types, each clearly unlike the others, with no meaning in
/// their order.
fn palette() -> Vec<[u8; 3]> {
    // Hand-picked for the first ones, so that the biggest types stand apart best.
    let mut colors = vec![
        [66, 133, 244],
        [234, 67, 53],
        [251, 188, 5],
        [52, 168, 83],
        [171, 71, 188],
        [0, 172, 193],
        [255, 112, 67],
        [158, 157, 36],
        [92, 107, 192],
        [240, 98, 146],
        [0, 137, 123],
        [121, 85, 72],
    ];
    let distance = |a: &[u8; 3], b: &[u8; 3]| a.iter().zip(b).map(|(&x, &y)| (x as i32 - y as i32).abs()).sum::<i32>();
    let reserved = [OTHER_COLOR, REST_COLOR];
    // Then around the colour wheel by the golden angle, in several shades, skipping any too
    // close to one already taken.
    let mut step = 0;
    while colors.len() < COLORED && step < 10_000 {
        let hue = (step as f64 * 137.508) % 360.0;
        let s = [0.75, 0.5, 0.95][step % 3];
        let v = [0.85, 0.65, 0.98, 0.5][step % 4];
        step += 1;
        let c = v * s;
        let x = c * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
        let (r, g, b) = match (hue / 60.0) as u32 {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        let m = v - c;
        let color = [(r + m) * 255.0, (g + m) * 255.0, (b + m) * 255.0].map(|v| v.round().clamp(0.0, 255.0) as u8);
        if colors.iter().chain(&reserved).all(|o| distance(o, &color) >= 60) {
            colors.push(color);
        }
    }
    colors
}

const OTHER_COLOR: [u8; 3] = [150, 150, 150];
const REST_COLOR: [u8; 3] = [95, 95, 95];
/// Most types with a colour of their own; the rest share one.
const COLORED: usize = 64;

fn percent(share: f64) -> String {
    let p = share * 100.0;
    if p >= 99.95 || p == 0.0 { format!("{p:.0} %") } else { format!("{p:.1} %") }
}

impl Usage {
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
            let old = self.font.replace(font);
            let bar = [self.places, self.up, self.drives_box, self.path_box];
            let below = [self.tree, self.types_list, self.status, self.map_window, self.notice];
            for control in bar.into_iter().chain(below) {
                SendMessageW(control, WM_SETFONT, font as usize, 1);
            }
            look::set_closed_height(self.drives_box, look::bar(self.window, font).height);
            if !old.is_null() {
                DeleteObject(old);
            }
            let old_theme =
                self.theme.replace(OpenThemeDataForDpi(self.tree, wide("Explorer::TreeView").as_ptr(), self.dpi.get()));
            if old_theme != 0 {
                CloseThemeData(old_theme);
            }
            for (list, columns) in [(self.tree, &TREE_COLUMNS[..]), (self.types_list, &TYPE_COLUMNS[..])] {
                for (i, &(_, _, width)) in columns.iter().enumerate() {
                    SendMessageW(list, LVM_SETCOLUMNWIDTH, i, self.scaled(width) as LPARAM);
                }
                bars::lay_out_header(list);
            }
            self.show_sort();
            self.layout();
        }
    }

    /// Where everything goes: the bar on top, the tree and the types side by side, the map
    /// below, and the status at the bottom.
    unsafe fn layout(&self) {
        unsafe {
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(self.window, &mut client);
            SendMessageW(self.status, WM_SIZE, 0, 0);
            let mut status: RECT = std::mem::zeroed();
            GetWindowRect(self.status, &mut status);
            let status_height = status.bottom - status.top;
            let parts = [client.right - self.scaled(260), -1];
            SendMessageW(self.status, SB_SETPARTS, 2, parts.as_ptr() as LPARAM);

            let bar = look::bar(self.window, self.font.get());
            let mut x = look::place_first(self.places, &bar);
            let up = look::button_width(self.up);
            MoveWindow(self.up, x, bar.top, up, bar.height, 1);
            x += up + bar.gap;
            let drives = self.scaled(250).min((client.right - x) / 2).max(0);
            MoveWindow(self.drives_box, x, bar.top, drives, self.scaled(400), 1);
            x += drives + bar.gap;
            MoveWindow(self.path_box, x, bar.top, (client.right - bar.gap - x).max(0), bar.height, 1);

            let gap = self.scaled(4);
            let top = bar.below;
            let bottom = (client.bottom - status_height).max(top);
            let (fx, fy) = self.split.get();
            let height = bottom - top;
            let upper = ((height as f64 * fy) as i32).clamp(0, (height - gap).max(0));
            let left = ((client.right as f64 * fx) as i32).clamp(0, (client.right - gap).max(0));
            MoveWindow(self.tree, 0, top, left, upper, 1);
            MoveWindow(self.types_list, left + gap, top, (client.right - left - gap).max(0), upper, 1);
            MoveWindow(self.map_window, 0, top + upper + gap, client.right, (height - upper - gap).max(0), 1);
            MoveWindow(self.notice, 0, top, client.right, height, 1);
            bars::fill_list(self.tree, NAME as usize, self.scaled(170));
            bars::fill_list(self.types_list, 1, self.scaled(80));
        }
    }

    /// Which divider is at a point of the window, if any: 1 between tree and types, 2 above
    /// the map.
    unsafe fn divider_at(&self, x: i32, y: i32) -> u8 {
        unsafe {
            let rect = |w: HWND| {
                let mut r: RECT = std::mem::zeroed();
                GetWindowRect(w, &mut r);
                let mut corners = [POINT { x: r.left, y: r.top }, POINT { x: r.right, y: r.bottom }];
                MapWindowPoints(null_mut(), self.window, corners.as_mut_ptr(), 2);
                (corners[0], corners[1])
            };
            let (tree_tl, tree_br) = rect(self.tree);
            let (types_tl, _) = rect(self.types_list);
            let (map_tl, _) = rect(self.map_window);
            if y >= tree_tl.y && y < tree_br.y && x >= tree_br.x && x < types_tl.x {
                1
            } else if y >= tree_br.y && y < map_tl.y {
                2
            } else {
                0
            }
        }
    }

    unsafe fn drag_divider(&self, x: i32, y: i32) {
        unsafe {
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(self.window, &mut client);
            let top = look::bar(self.window, self.font.get()).below;
            let mut status: RECT = std::mem::zeroed();
            GetWindowRect(self.status, &mut status);
            let bottom = client.bottom - (status.bottom - status.top);
            let (mut fx, mut fy) = self.split.get();
            match self.dragging.get() {
                1 if client.right > 0 => fx = (x as f64 / client.right as f64).clamp(0.15, 0.9),
                2 if bottom > top => fy = ((y - top) as f64 / (bottom - top) as f64).clamp(0.1, 0.9),
                _ => return,
            }
            self.split.set((fx, fy));
            self.layout();
        }
    }

    // ---- opening, closing and changing what is shown

    unsafe fn open(&self, path: Option<&str>, select: Option<&str>, offscreen: bool) {
        unsafe {
            let was_hidden = IsWindowVisible(self.window) == 0;
            if offscreen || side::host().is_some() {
                ShowWindow(self.window, SW_SHOWNOACTIVATE);
            } else {
                if IsIconic(self.window) != 0 {
                    ShowWindow(self.window, SW_RESTORE);
                } else {
                    ShowWindow(self.window, SW_SHOW);
                }
                SetForegroundWindow(self.window);
                SetFocus(self.tree);
            }
            if was_hidden {
                SetTimer(self.window, TIMER, TICK_MS, None);
            }
            self.fetcher.send(Job::Drives);
            match path {
                Some(p) => {
                    let p = p.trim().trim_matches('"').replace('/', "\\");
                    let mut root = p.as_bytes().to_vec();
                    if root.ends_with(b":") {
                        root.push(b'\\');
                    }
                    let reveal = select.and_then(|s| names_below(&root, s.as_bytes()));
                    self.set_root(root, reveal);
                }
                None if was_hidden && !self.root.borrow().is_empty() => {
                    let root = self.root.borrow().clone();
                    self.set_root(root, None);
                }
                // The root is chosen once the drives are known.
                None => {}
            }
        }
    }

    /// Hides the window and lets go of everything it showed.
    unsafe fn close(&self) {
        unsafe {
            ShowWindow(self.window, SW_HIDE);
            KillTimer(self.window, TIMER);
            self.view.set(self.view.get() + 1);
            self.fetcher.send(Job::Disconnect);
            *self.rows.borrow_mut() = Vec::new();
            *self.types.borrow_mut() = Vec::new();
            *self.map.borrow_mut() = Map::default();
            *self.drives.borrow_mut() = Vec::new();
            *self.descriptions.borrow_mut() = HashMap::new();
            *self.palette.borrow_mut() = HashMap::new();
            *self.reveal.borrow_mut() = None;
            *self.highlight.borrow_mut() = None;
            self.stamp.set(0);
            SendMessageW(self.tree, LVM_SETITEMCOUNT, 0, 0);
            SendMessageW(self.types_list, LVM_SETITEMCOUNT, 0, 0);
            if let Some(main) = super::with_app(|a| a.window.get()) {
                PostMessageW(main, super::WM_USAGE_CLOSED, 0, 0);
            }
        }
    }

    fn new_key(&self) -> u64 {
        let key = self.next_key.get();
        self.next_key.set(key + 1);
        key
    }

    /// Shows a folder from scratch: the tree with it at the top, its types and its map.
    unsafe fn set_root(&self, root: Vec<u8>, reveal: Option<Vec<Vec<u8>>>) {
        unsafe {
            self.asking_anew();
            let view = self.view.get() + 1;
            self.view.set(view);
            let key = self.new_key();
            let name = root.clone();
            *self.rows.borrow_mut() = vec![Row {
                key,
                depth: 0,
                kind: Kind::Folder,
                name,
                path: root.clone(),
                sum: Sum::default(),
                modified: 0,
                share: 1.0,
                expanded: true,
                loading: true,
                limit: LIMIT,
                more: 0,
            }];
            *self.map.borrow_mut() = Map::default();
            *self.types.borrow_mut() = Vec::new();
            *self.highlight.borrow_mut() = None;
            *self.reveal.borrow_mut() = reveal;
            self.problem.borrow_mut().clear();
            if !self.failed.get() {
                look::say(self.notice, "", "");
            }
            *self.root.borrow_mut() = root.clone();
            let measure = self.measure.get();
            let path = text(&root);
            self.fetcher.send(Job::List { key, path: path.clone(), measure, limit: LIMIT });
            self.fetcher.send(Job::Types { view, path, measure, limit: TYPES });
            SendMessageW(self.types_list, LVM_SETITEMCOUNT, 0, 0);
            self.set_count();
            self.select_row(Some(0));
            SetWindowTextW(self.path_box, terminated(&root).as_ptr());
            SetWindowTextW(self.window, wide(&format!("{} - Disk Usage - {TITLE}", text(&root))).as_ptr());
            EnableWindow(self.up, parent_of(&root).is_some() as i32);
            self.show_drive();
            InvalidateRect(self.map_window, null(), 0);
            self.show_status();
        }
    }

    fn asking_anew(&self) {
        self.asked_anew.set(true);
        self.answered.set(Instant::now());
    }

    fn note_cost(&self, elapsed: Duration) {
        let before = if self.asked_anew.replace(false) { Duration::ZERO } else { self.spent.get() };
        self.spent.set(before + elapsed);
        self.answered.set(Instant::now());
    }

    /// Whether to look for changes: often enough to follow them, while keeping what the service
    /// spends on refreshing to a small part of its time.
    fn is_refresh_due(&self) -> bool {
        let in_front = unsafe { GetForegroundWindow() == GetAncestor(self.window, GA_ROOT) };
        let wait = (self.spent.get() * REFRESH_COST[!in_front as usize]).max(MIN_REFRESH);
        let now = Instant::now();
        now >= self.next_refresh.get() && (self.soon.get() || now >= self.answered.get() + wait)
    }

    /// For changes the user just made, which are worth showing without waiting.
    fn refresh_soon(&self) {
        self.soon.set(true);
        self.next_refresh.set(Instant::now());
    }

    /// Asks again for everything on screen, keeping what is open and selected.
    unsafe fn refresh(&self) {
        self.asking_anew();
        // Also tells of the first drive, if there was none before.
        self.fetcher.send(Job::Drives);
        if Instant::now() >= self.problem_until.get() {
            self.problem.borrow_mut().clear();
        }
        let view = self.view.get();
        let measure = self.measure.get();
        let root = text(&self.root.borrow());
        if root.is_empty() {
            return;
        }
        // The first is always listed, for its totals and the map.
        let folders = |r: &&mut Row| r.kind == Kind::Folder && (r.expanded || r.depth == 0);
        for row in self.rows.borrow_mut().iter_mut().filter(folders) {
            row.loading = true;
            let job = Job::List { key: row.key, path: text(&row.path), measure, limit: row.limit };
            self.fetcher.send(job);
        }
        self.fetcher.send(Job::Types { view, path: root, measure, limit: TYPES });
        // The map follows the root's listing, which says how big everything is.
        self.map.borrow_mut().asked_area = 0;
    }

    unsafe fn go_up(&self) {
        let parent = parent_of(&self.root.borrow());
        if let Some(parent) = parent {
            let root = self.root.borrow().clone();
            let reveal = names_below(&parent, &root);
            unsafe { self.set_root(parent, reveal) };
        }
    }

    unsafe fn set_measure(&self, measure: Measure) {
        if measure == self.measure.get() {
            return;
        }
        self.measure.set(measure);
        unsafe {
            self.show_sort();
            let root = self.root.borrow().clone();
            if !root.is_empty() {
                let reveal = self.selected_path().and_then(|p| names_below(&root, &p));
                self.set_root(root, reveal);
            }
        }
    }

    unsafe fn show_sort(&self) {
        unsafe {
            let header = SendMessageW(self.tree, LVM_GETHEADER, 0, 0) as HWND;
            for (column, measure) in [(SIZE, Measure::Size), (ALLOCATED, Measure::Allocated)] {
                let mut item: HDITEMW = std::mem::zeroed();
                item.mask = HDI_FORMAT;
                SendMessageW(header, HDM_GETITEMW, column as usize, &mut item as *mut _ as LPARAM);
                item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
                if measure == self.measure.get() {
                    item.fmt |= HDF_SORTDOWN;
                }
                SendMessageW(header, HDM_SETITEMW, column as usize, &item as *const _ as LPARAM);
            }
            let title = match self.measure.get() {
                Measure::Allocated => "Size on Disk",
                Measure::Size => "Size",
            };
            let mut title = wide(title);
            let mut column: LVCOLUMNW = std::mem::zeroed();
            column.mask = LVCF_TEXT;
            column.pszText = title.as_mut_ptr();
            SendMessageW(self.types_list, LVM_SETCOLUMNW, 2, &column as *const _ as LPARAM);
        }
    }

    // ---- answers

    unsafe fn handle(&self, event: Event) {
        unsafe {
            // It was closed meanwhile. Explorer shows what this may be in only once it is filled.
            if GetWindowLongPtrW(self.window, GWL_STYLE) as u32 & WS_VISIBLE == 0 {
                return;
            }
            match event {
                Event::Drives(drives, indexing) => {
                    self.failed.set(false);
                    look::say(self.notice, "", "");
                    *self.drives.borrow_mut() = drives;
                    *self.indexing.borrow_mut() = indexing;
                    self.fill_drives();
                    if self.root.borrow().is_empty() {
                        self.choose_first_drive();
                    }
                    self.show_status();
                }
                Event::Listed { key, listing, elapsed } => {
                    self.failed.set(false);
                    self.note_cost(elapsed);
                    self.listed(key, listing);
                }
                Event::Mapped { view, nodes, elapsed } => {
                    if view != self.view.get() {
                        return;
                    }
                    self.note_cost(elapsed);
                    match nodes {
                        Ok((_, nodes)) => self.mapped(nodes),
                        Err(why) => *self.problem.borrow_mut() = why,
                    }
                    self.show_status();
                }
                Event::Typed { view, types, elapsed } => {
                    if view != self.view.get() {
                        return;
                    }
                    self.note_cost(elapsed);
                    match types {
                        Ok((types, rest)) => {
                            *self.types.borrow_mut() = types;
                            self.other_types.set(rest);
                            self.make_palette();
                            let count = self.types.borrow().len() + (rest.files > 0) as usize;
                            SendMessageW(self.types_list, LVM_SETITEMCOUNT, count, LVSICF_NOSCROLL as LPARAM);
                            InvalidateRect(self.types_list, null(), 0);
                            self.color_map();
                        }
                        Err(why) => *self.problem.borrow_mut() = why,
                    }
                }
                Event::Stamp(stamp) => {
                    let before = self.stamp.replace(stamp);
                    if before != 0 && before != stamp {
                        self.refresh();
                    }
                }
                Event::Failed(why) => {
                    self.failed.set(true);
                    self.next_refresh.set(Instant::now() + RETRY);
                    // What was there before is still worth seeing.
                    if self.rows.borrow().first().is_none_or(|r| r.loading && r.sum == Sum::default()) {
                        look::say_away(self.notice, &why);
                    }
                    *self.problem.borrow_mut() = why;
                    self.show_status();
                }
            }
        }
    }

    unsafe fn choose_first_drive(&self) {
        let drives = self.drives.borrow();
        let system = std::env::var("SystemDrive").unwrap_or_default();
        let chosen = drives.iter().find(|d| d.prefix.eq_ignore_ascii_case(&system)).or(drives.first());
        let Some(prefix) = chosen.map(|d| d.prefix.clone()) else { return };
        drop(drives);
        unsafe { self.set_root(join(prefix.as_bytes(), b""), None) };
    }

    unsafe fn fill_drives(&self) {
        unsafe {
            SendMessageW(self.drives_box, CB_RESETCONTENT, 0, 0);
            for d in self.drives.borrow().iter() {
                let name = text(&join(d.prefix.as_bytes(), b""));
                let line = if d.capacity > 0 {
                    format!("{name}   {} free of {}", human(d.free), human(d.capacity))
                } else {
                    format!("{name}   {} in files", human(d.sum.allocated))
                };
                SendMessageW(self.drives_box, CB_ADDSTRING, 0, wide(&line).as_ptr() as LPARAM);
            }
            self.show_drive();
        }
    }

    /// Selects the drive that the root is on.
    unsafe fn show_drive(&self) {
        let root = text(&self.root.borrow());
        let drives = self.drives.borrow();
        let fits = |d: &&Drive| {
            let prefix = d.prefix.trim_end_matches('\\');
            root.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix))
                && root.get(prefix.len()..).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
        };
        let best = drives.iter().enumerate().filter(|(_, d)| fits(d)).max_by_key(|(_, d)| d.prefix.len());
        let index = best.map_or(usize::MAX, |(i, _)| i);
        unsafe { SendMessageW(self.drives_box, CB_SETCURSEL, index, 0) };
    }

    unsafe fn listed(&self, key: u64, listing: Result<Listing, String>) {
        unsafe {
            let Some(at) = self.rows.borrow().iter().position(|r| r.key == key) else { return };
            let listing = match listing {
                Ok(l) => l,
                Err(why) => {
                    let (selected, top) = (self.selected_path(), self.top_path());
                    {
                        let mut rows = self.rows.borrow_mut();
                        rows[at].loading = false;
                        if at > 0 {
                            // Gone: no longer worth showing.
                            let end = self.subtree_end(&rows, at);
                            rows.drain(at..end);
                        }
                    }
                    if at == 0 {
                        look::say(self.notice, "There is nothing to show here", &why);
                    }
                    *self.problem.borrow_mut() = why;
                    self.restructured_keeping(selected, top);
                    self.show_status();
                    return;
                }
            };
            let measure = self.measure.get();
            let selected = self.selected_path();
            let top = self.top_path();
            {
                let mut rows = self.rows.borrow_mut();
                let row = &mut rows[at];
                row.loading = false;
                row.sum = listing.sum;
                if at == 0 {
                    row.name = listing.path.as_bytes().to_vec();
                    row.path = listing.path.as_bytes().to_vec();
                }
                if row.expanded {
                    let (depth, folder) = (row.depth + 1, row.path.clone());
                    let total = measure.of(&listing.sum).max(1) as f64;
                    let end = self.subtree_end(&rows, at);
                    // What was open stays open, with what is in it.
                    let mut old: HashMap<Vec<u8>, Vec<Row>> = HashMap::new();
                    let mut current: Option<Vec<u8>> = None;
                    for r in rows.drain(at + 1..end) {
                        if r.depth == depth {
                            current = Some(r.name.clone());
                        }
                        if let Some(name) = current.as_ref().filter(|_| r.kind != Kind::More || r.depth > depth) {
                            old.entry(name.clone()).or_default().push(r);
                        }
                    }
                    let mut fresh = Vec::with_capacity(listing.items.len() + 1);
                    for item in &listing.items {
                        let kind = if item.is_dir { Kind::Folder } else { Kind::File };
                        let share = measure.of(&item.sum) as f64 / total;
                        match old.remove(&item.name).filter(|o| o[0].kind == kind) {
                            Some(mut segment) => {
                                let first = &mut segment[0];
                                (first.sum, first.modified, first.share) = (item.sum, item.modified, share);
                                fresh.extend(segment);
                            }
                            None => fresh.push(Row {
                                key: self.new_key(),
                                depth,
                                kind,
                                path: join(&folder, &item.name),
                                name: item.name.clone(),
                                sum: item.sum,
                                modified: item.modified,
                                share,
                                expanded: false,
                                loading: false,
                                limit: LIMIT,
                                more: 0,
                            }),
                        }
                    }
                    if listing.more > 0 {
                        fresh.push(Row {
                            key: self.new_key(),
                            depth,
                            kind: Kind::More,
                            name: Vec::new(),
                            path: folder,
                            sum: listing.rest,
                            modified: 0,
                            share: measure.of(&listing.rest) as f64 / total,
                            expanded: false,
                            loading: false,
                            limit: 0,
                            more: listing.more,
                        });
                    }
                    rows.splice(at + 1..at + 1, fresh);
                }
            }
            self.restructured_keeping(selected, top);
            if at == 0 {
                self.ask_for_map(false);
            }
            self.continue_reveal();
            self.show_status();
        }
    }

    /// One past the last row inside the one at `at`.
    fn subtree_end(&self, rows: &[Row], at: usize) -> usize {
        let depth = rows[at].depth;
        rows[at + 1..].iter().position(|r| r.depth <= depth).map_or(rows.len(), |p| at + 1 + p)
    }

    /// Asks for the map in as much detail as fits on screen. Unless `only_if_better`, also when
    /// it is not sharper than the one there is.
    unsafe fn ask_for_map(&self, only_if_better: bool) {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(self.map_window, &mut r);
            let area = (r.right as i64 * r.bottom as i64).max(1);
            // Until the root is listed, how much is enough detail is unknown; its listing asks.
            if self.rows.borrow().first().is_none_or(|r| r.loading) {
                return;
            }
            let mut map = self.map.borrow_mut();
            if only_if_better && area <= map.asked_area * 2 {
                return;
            }
            map.asked_area = area;
            let total = self.rows.borrow().first().map_or(0, |r| self.measure.get().of(&r.sum));
            let min = (total / (area as u64 / MIN_AREA).max(1)).max(1);
            let job = Job::Map {
                view: self.view.get(),
                path: text(&self.root.borrow()),
                measure: self.measure.get(),
                min,
                limit: MAX_NODES,
            };
            self.fetcher.send(job);
        }
    }

    unsafe fn mapped(&self, nodes: Vec<Node>) {
        {
            let mut map = self.map.borrow_mut();
            if map.nodes == nodes {
                return;
            }
            map.nodes = nodes;
            map.hover = None;
            map.width = 0;
        }
        unsafe {
            self.color_map();
            self.show_selected_in_map();
        }
    }

    /// Gives the biggest types colours, keeping those given before, so that a type looks the
    /// same in every folder.
    fn make_palette(&self) {
        let mut colors = self.palette.borrow_mut();
        let free: Vec<[u8; 3]> = self::palette().into_iter().filter(|c| !colors.values().any(|v| v == c)).collect();
        let mut free = free.into_iter();
        for t in self.types.borrow().iter().take(COLORED) {
            if colors.contains_key(&t.extension) {
                continue;
            }
            let Some(color) = free.next() else { break };
            colors.insert(t.extension.clone(), color);
        }
    }

    fn color_of(&self, extension: &[u8]) -> [u8; 3] {
        self.palette.borrow().get(extension).copied().unwrap_or(OTHER_COLOR)
    }

    /// Colours each rectangle by its type, dimming all but the highlighted type.
    unsafe fn color_map(&self) {
        {
            let mut map = self.map.borrow_mut();
            let highlight = self.highlight.borrow();
            let colors = map
                .nodes
                .iter()
                .map(|n| {
                    let (color, ext) = match n.kind {
                        NodeKind::File => {
                            let ext = extension(&n.name);
                            (self.color_of(&ext), Some(ext))
                        }
                        _ => (REST_COLOR, None),
                    };
                    match highlight.as_ref() {
                        Some(h) if ext.as_ref() != Some(h) => color.map(|c| c / 5 + 20),
                        _ => color,
                    }
                })
                .collect();
            if map.width != 0 && map.colors == colors {
                return;
            }
            map.colors = colors;
            map.width = 0;
        }
        unsafe { InvalidateRect(self.map_window, null(), 0) };
    }

    /// Lays out and paints the map for the window's size, if that changed.
    fn render_map(&self, width: i32, height: i32) {
        let mut map = self.map.borrow_mut();
        let dark = super::theme::is_dark();
        if (map.width, map.height, map.dark) == (width, height, dark) && !map.pixels.is_empty() {
            return;
        }
        let measure = self.measure.get();
        let m = &mut *map;
        m.layout = Layout::new(&m.nodes, measure, width as f64, height as f64);
        m.selected = self.selected_path().and_then(|p| self.node_of(m, &p)).filter(|&n| n > 0);
        let (w, h) = (width.max(0) as usize, height.max(0) as usize);
        m.pixels.clear();
        m.pixels.resize(w * h, 0);
        let colors: Vec<[u8; 3]> = m.colors.iter().map(|&c| shown(c, dark)).collect();
        m.layout.paint(&colors, if dark { 24 } else { 255 }, w, h, &mut m.pixels);
        unsafe { self.write_names(m, &colors, width, height) };
        (m.width, m.height, m.dark) = (width, height, dark);
    }

    /// Writes on everything with enough room what it is, and on folders whose contents have not.
    unsafe fn write_names(&self, map: &mut Map, colors: &[[u8; 3]], width: i32, height: i32) {
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = picture(width, height);
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                DeleteDC(dc);
                return;
            }
            let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), map.pixels.len());
            pixels.copy_from_slice(&map.pixels);
            let old = [SelectObject(dc, bitmap), SelectObject(dc, self.font.get())];
            SetBkMode(dc, TRANSPARENT as i32);
            let p = super::theme::palette();
            let line = draw::text_size(dc, self.font.get(), "X").cy;
            let pad = self.scaled(4);
            let (narrow, low) = (self.scaled(52), line + pad);
            // Those within come after what they are in.
            let mut told = vec![false; map.nodes.len()];
            for (i, node) in map.nodes.iter().enumerate().rev() {
                let (x0, y0, x1, y1) = map.layout.rects[i].pixels();
                let has_room = x1 - x0 >= narrow && y1 - y0 >= low;
                if !told[i] && has_room && i > 0 && node.kind != NodeKind::Rest {
                    told[i] = true;
                    let mut r =
                        RECT { left: x0 + pad, top: y0 + pad / 2, right: x1 - pad, bottom: y0 + pad / 2 + line };
                    let name = text(&node.name);
                    let how = DT_LEFT | DT_TOP;
                    if map.layout.leaves[i] {
                        let [red, green, blue] = colors[i].map(u32::from);
                        let bright = red * 3 + green * 6 + blue > 1400;
                        let ink = if bright { rgb(24, 22, 30) } else { rgb(255, 255, 255) };
                        draw::text(dc, self.font.get(), ink, &name, r, how);
                        if y1 - y0 >= 2 * line + pad {
                            OffsetRect(&mut r, 0, line);
                            draw::text(dc, self.font.get(), ink, &human(self.measure.get().of(&node.sum)), r, how);
                        }
                    } else {
                        // On many colours at once, only its own ground makes it readable.
                        let wide = draw::text_size(dc, self.font.get(), &name).cx.min(r.right - r.left);
                        let ground = RECT { left: x0 + pad / 2, right: r.left + wide + pad / 2, ..r };
                        draw::fill(dc, &ground, p.window);
                        draw::text(dc, self.font.get(), p.text, &name, r, how);
                    }
                }
                let parent = map.layout.parents[i] as usize;
                if told[i] && parent < told.len() {
                    told[parent] = true;
                }
            }
            GdiFlush();
            map.pixels.copy_from_slice(pixels);
            for o in old {
                SelectObject(dc, o);
            }
            DeleteObject(bitmap);
            DeleteDC(dc);
        }
    }

    /// The full path of a node of the map.
    fn node_path(&self, map: &Map, mut node: usize) -> Vec<u8> {
        let mut names = Vec::new();
        while node != 0 && node < map.nodes.len() {
            names.push(map.nodes[node].name.clone());
            node = map.layout.parents.get(node).map_or(0, |&p| p as usize);
        }
        let mut path = self.root.borrow().clone();
        for name in names.iter().rev() {
            path = join(&path, name);
        }
        path
    }

    /// The node for a path, or the deepest one on the way to it.
    fn node_of(&self, map: &Map, path: &[u8]) -> Option<usize> {
        let names = names_below(&self.root.borrow(), path)?;
        if map.nodes.is_empty() || map.layout.parents.len() != map.nodes.len() {
            return None;
        }
        let mut at = 0;
        'names: for name in names {
            for i in at + 1..map.nodes.len() {
                if map.layout.parents[i] as usize == at
                    && map.nodes[i].kind != NodeKind::Rest
                    && map.nodes[i].name.eq_ignore_ascii_case(&name)
                {
                    at = i;
                    continue 'names;
                }
            }
            break;
        }
        Some(at)
    }

    unsafe fn show_selected_in_map(&self) {
        let path = self.selected_path();
        {
            let mut map = self.map.borrow_mut();
            // None if it is not laid out yet: then this is done when painting.
            let selected = path.and_then(|p| self.node_of(&map, &p)).filter(|&n| n > 0);
            map.selected = selected;
        }
        unsafe { InvalidateRect(self.map_window, null(), 0) };
    }

    // ---- the tree

    unsafe fn set_count(&self) {
        let count = self.rows.borrow().len();
        unsafe {
            SendMessageW(self.tree, LVM_SETITEMCOUNT, count, (LVSICF_NOSCROLL | LVSICF_NOINVALIDATEALL) as LPARAM);
            InvalidateRect(self.tree, null(), 0);
        }
    }

    fn selected(&self) -> Option<usize> {
        let i = unsafe { SendMessageW(self.tree, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as LPARAM) };
        usize::try_from(i).ok().filter(|&i| i < self.rows.borrow().len())
    }

    fn selected_path(&self) -> Option<Vec<u8>> {
        let rows = self.rows.borrow();
        let row = &rows[self.selected()?];
        (row.kind != Kind::More).then(|| row.path.clone())
    }

    fn top_path(&self) -> Option<Vec<u8>> {
        let top = unsafe { SendMessageW(self.tree, LVM_GETTOPINDEX, 0, 0) }.max(0) as usize;
        let rows = self.rows.borrow();
        (top > 0).then(|| rows.get(top).map(|r| r.path.clone())).flatten()
    }

    unsafe fn select_row(&self, index: Option<usize>) {
        unsafe {
            let mut item: LVITEMW = std::mem::zeroed();
            item.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
            SendMessageW(self.tree, LVM_SETITEMSTATE, usize::MAX, &item as *const _ as LPARAM);
            if let Some(i) = index.filter(|&i| i < self.rows.borrow().len()) {
                item.state = LVIS_SELECTED | LVIS_FOCUSED;
                SendMessageW(self.tree, LVM_SETITEMSTATE, i, &item as *const _ as LPARAM);
                SendMessageW(self.tree, LVM_SETSELECTIONMARK, 0, i as LPARAM);
            }
        }
    }

    /// Rows came or went: shows them with the same row selected and at the top as before.
    unsafe fn restructured_keeping(&self, selected: Option<Vec<u8>>, top: Option<Vec<u8>>) {
        unsafe {
            let find = |path: &Option<Vec<u8>>| {
                let path = path.as_ref()?;
                self.rows.borrow().iter().position(|r| r.kind != Kind::More && &r.path == path)
            };
            let (now_selected, now_top) = (find(&selected), find(&top));
            SendMessageW(self.tree, WM_SETREDRAW, 0, 0);
            self.set_count();
            let fallback = self.selected().map(|i| i.min(self.rows.borrow().len().saturating_sub(1)));
            self.select_row(if selected.is_some() { now_selected.or(fallback) } else { fallback });
            if selected.is_some() && now_selected.is_none() {
                // The arrow keys go on from there, but it is not what was selected, and Delete
                // must not take it for that.
                let mut item: LVITEMW = std::mem::zeroed();
                item.stateMask = LVIS_SELECTED;
                SendMessageW(self.tree, LVM_SETITEMSTATE, usize::MAX, &item as *const _ as LPARAM);
            }
            if let Some(to) = now_top {
                let mut r: RECT = std::mem::zeroed();
                r.left = LVIR_BOUNDS as i32;
                SendMessageW(self.tree, LVM_GETITEMRECT, to, &mut r as *mut _ as LPARAM);
                let current = SendMessageW(self.tree, LVM_GETTOPINDEX, 0, 0) as isize;
                let rows = to as isize - current;
                SendMessageW(self.tree, LVM_SCROLL, 0, rows * (r.bottom - r.top) as isize);
            }
            SendMessageW(self.tree, WM_SETREDRAW, 1, 0);
            InvalidateRect(self.tree, null(), 0);
            self.show_selected_in_map();
        }
    }

    unsafe fn expand(&self, index: usize) {
        let job = {
            let mut rows = self.rows.borrow_mut();
            let Some(row) = rows.get_mut(index).filter(|r| r.can_expand() && !r.expanded) else { return };
            row.expanded = true;
            row.loading = true;
            Job::List { key: row.key, path: text(&row.path), measure: self.measure.get(), limit: row.limit }
        };
        self.fetcher.send(job);
        unsafe { InvalidateRect(self.tree, null(), 0) };
    }

    unsafe fn collapse(&self, index: usize) {
        {
            let mut rows = self.rows.borrow_mut();
            if rows.get(index).is_none_or(|r| !r.expanded) {
                return;
            }
            rows[index].expanded = false;
            rows[index].loading = false;
            let end = self.subtree_end(&rows, index);
            rows.drain(index + 1..end);
        }
        unsafe {
            let top = self.top_path();
            self.restructured_keeping(None, top);
            self.select_row(Some(index));
        }
    }

    unsafe fn toggle(&self, index: usize) {
        let expanded = self.rows.borrow().get(index).map(|r| r.expanded);
        unsafe {
            match expanded {
                Some(true) => self.collapse(index),
                Some(false) => self.expand(index),
                None => {}
            }
        }
    }

    /// Lists more of the folder whose `More` row this is.
    unsafe fn list_more(&self, index: usize) {
        let job = {
            let mut rows = self.rows.borrow_mut();
            let Some(more) = rows.get(index).filter(|r| r.kind == Kind::More) else { return };
            let depth = more.depth;
            let Some(parent) = rows[..index].iter().rposition(|r| r.depth < depth) else { return };
            let row = &mut rows[parent];
            row.limit = row.limit.saturating_mul(10).min(crate::pipe::MAX_ITEMS);
            row.loading = true;
            Job::List { key: row.key, path: text(&row.path), measure: self.measure.get(), limit: row.limit }
        };
        self.fetcher.send(job);
    }

    /// Opens the tree down to what is waiting to be revealed, as far as it is listed yet.
    unsafe fn continue_reveal(&self) {
        let Some(names) = self.reveal.borrow().clone() else { return };
        let mut at = 0;
        let mut done = 0;
        let mut waiting = false;
        for name in &names {
            let rows = self.rows.borrow();
            let Some(row) = rows.get(at) else { break };
            if row.kind != Kind::Folder {
                break;
            }
            if !row.expanded || row.loading {
                waiting = true;
                drop(rows);
                unsafe { self.expand(at) };
                break;
            }
            let end = self.subtree_end(&rows, at);
            let depth = row.depth + 1;
            let found = rows[at + 1..end]
                .iter()
                .position(|r| r.depth == depth && r.kind != Kind::More && r.name.eq_ignore_ascii_case(name));
            match found {
                Some(p) => {
                    at += 1 + p;
                    done += 1;
                }
                None => break,
            }
        }
        if waiting && done < names.len() {
            return;
        }
        *self.reveal.borrow_mut() = None;
        unsafe {
            self.select_row(Some(at));
            SendMessageW(self.tree, LVM_ENSUREVISIBLE, at, 0);
            self.show_selected_in_map();
        }
    }

    unsafe fn reveal_path(&self, path: &[u8]) {
        let names = names_below(&self.root.borrow(), path);
        *self.reveal.borrow_mut() = names;
        unsafe { self.continue_reveal() };
    }

    fn cell(&self, index: usize, column: i32) -> String {
        let rows = self.rows.borrow();
        let Some(row) = rows.get(index) else { return String::new() };
        let count = |n: u32| self.formats.number(n as u64);
        match (column, row.kind) {
            (NAME, Kind::More) => format!("({} more items)", count(row.more)),
            (NAME, _) => text(&row.name),
            (SHARE, _) => percent(row.share),
            (SIZE, _) => human(row.sum.size),
            (ALLOCATED, _) => human(row.sum.allocated),
            (FILES, Kind::File) | (FOLDERS, Kind::File) => String::new(),
            (FILES, _) => count(row.sum.files),
            (FOLDERS, _) => count(row.sum.folders),
            (MODIFIED, _) => date(row.modified),
            _ => String::new(),
        }
    }

    /// Icons go by type alone: looking inside files would mean waiting for the disk.
    fn icon(&self, kind: Kind, name: &[u8]) -> i32 {
        let key = match kind {
            Kind::Folder => b"\\".to_vec(),
            Kind::File => extension(name),
            Kind::More => return -1,
        };
        if let Some(&icon) = self.icons.borrow().get(&key) {
            return icon;
        }
        let (sample, attributes) = match kind {
            Kind::Folder => ("folder".to_string(), 0x10),
            _ => (format!("x.{}", String::from_utf8_lossy(&key)), 0x80),
        };
        let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
        unsafe {
            SHGetFileInfoW(
                wide(&sample).as_ptr(),
                attributes,
                &mut info,
                size_of_val(&info) as u32,
                SHGFI_USEFILEATTRIBUTES | SHGFI_SYSICONINDEX | SHGFI_SMALLICON,
            )
        };
        self.icons.borrow_mut().insert(key, info.iIcon);
        info.iIcon
    }

    fn indent(&self) -> i32 {
        self.scaled(16)
    }

    unsafe fn subitem_rect(&self, list: HWND, index: usize, column: i32) -> RECT {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            (r.left, r.top) = (LVIR_BOUNDS as i32, column);
            SendMessageW(list, LVM_GETSUBITEMRECT, index, &mut r as *mut _ as LPARAM);
            if column == 0 {
                // For the first column that is the whole row.
                r.right = r.left + SendMessageW(list, LVM_GETCOLUMNWIDTH, 0, 0) as i32;
            }
            r
        }
    }

    /// Draws the name with its place in the tree, and the share as a bar.
    unsafe fn draw_tree_cell(&self, dc: HDC, index: usize, column: i32) -> bool {
        unsafe {
            let rows = self.rows.borrow();
            let Some(row) = rows.get(index) else { return false };
            let mut r = self.subitem_rect(self.tree, index, column);
            let edge = self.scaled(3);
            let old_font = SelectObject(dc, self.font.get());
            SetBkMode(dc, TRANSPARENT as i32);
            let p = super::theme::palette();
            let ink = look::row_text(self.tree, index);
            SetTextColor(dc, ink);
            if column == NAME {
                let saved = SaveDC(dc);
                IntersectClipRect(dc, r.left, r.top, r.right, r.bottom);
                r.left += edge + self.indent() * row.depth as i32;
                if row.can_expand() {
                    let glyph = RECT { left: r.left, top: r.top, right: r.left + self.indent(), bottom: r.bottom };
                    let theme = self.theme.get();
                    let state = if row.expanded { GLPS_OPENED } else { GLPS_CLOSED };
                    if theme == 0 {
                        let mark = wide(if row.expanded { "\u{25BE}" } else { "\u{25B8}" });
                        let mut g = glyph;
                        DrawTextW(dc, mark.as_ptr(), -1, &mut g, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    } else {
                        DrawThemeBackground(theme, dc, TVP_GLYPH, state, &glyph, null());
                    }
                }
                r.left += self.indent();
                let images = SendMessageW(self.tree, LVM_GETIMAGELIST, LVSIL_SMALL as usize, 0) as HIMAGELIST;
                let icon = self.icon(row.kind, &row.name);
                if icon >= 0 {
                    let (mut w, mut h) = (0, 0);
                    ImageList_GetIconSize(images, &mut w, &mut h);
                    ImageList_Draw(images, icon, dc, r.left, r.top + (r.bottom - r.top - h) / 2, ILD_TRANSPARENT);
                    r.left += w + edge;
                }
                let mut name = wide(&self.cell(index, NAME));
                if row.loading {
                    name.pop();
                    name.extend("  \u{2026}".encode_utf16().chain([0]));
                }
                if row.kind == Kind::More {
                    SetTextColor(dc, p.gray);
                }
                DrawTextW(
                    dc,
                    name.as_ptr(),
                    -1,
                    &mut r,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                RestoreDC(dc, saved);
            } else {
                let number = RECT { right: (r.left + self.scaled(48)).min(r.right), ..r };
                draw::text(dc, self.font.get(), ink, &percent(row.share), number, DT_RIGHT | DT_VCENTER);
                let (around, above) = (self.scaled(6), (r.bottom - r.top - self.scaled(8)) / 2);
                let bar = RECT {
                    left: number.right + around,
                    top: r.top + above,
                    right: r.right - around,
                    bottom: r.bottom - above,
                };
                look::share(dc, &bar, row.share, p.accent, true);
            }
            SelectObject(dc, old_font);
            true
        }
    }

    unsafe fn draw_type_swatch(&self, dc: HDC, index: usize) -> bool {
        unsafe {
            let types = self.types.borrow();
            let r = self.subitem_rect(self.types_list, index, 0);
            let edge = self.scaled(3);
            let side = (r.bottom - r.top - 2 * edge).max(4);
            let color = types.get(index).map_or(OTHER_COLOR, |t| self.color_of(&t.extension));
            let color = shown(color, super::theme::is_dark());
            let swatch = RECT {
                left: r.left + edge,
                top: r.top + edge,
                right: r.left + edge + side,
                bottom: r.top + edge + side,
            };
            let brush = CreateSolidBrush(rgb(color[0], color[1], color[2]));
            FillRect(dc, &swatch, brush);
            DeleteObject(brush);
            let old_font = SelectObject(dc, self.font.get());
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, look::row_text(self.types_list, index));
            let mut t = RECT { left: swatch.right + edge * 2, ..r };
            let label = wide(&self.type_cell(index, 0));
            DrawTextW(
                dc,
                label.as_ptr(),
                -1,
                &mut t,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            SelectObject(dc, old_font);
            true
        }
    }

    fn type_cell(&self, index: usize, column: i32) -> String {
        let types = self.types.borrow();
        let (ext, sum) = match types.get(index) {
            Some(t) => (Some(&t.extension), t.sum),
            None => (None, self.other_types.get()),
        };
        let total: u64 = types.iter().map(|t| self.measure.get().of(&t.sum)).sum::<u64>()
            + self.measure.get().of(&self.other_types.get());
        match column {
            0 => match ext {
                Some(e) if e.is_empty() => "(none)".into(),
                Some(e) => format!(".{}", String::from_utf8_lossy(e)),
                None => "(other)".into(),
            },
            1 => ext.map_or_else(|| "Every other type".into(), |e| self.description(e)),
            2 => human(self.measure.get().of(&sum)),
            3 => percent(self.measure.get().of(&sum) as f64 / total.max(1) as f64),
            4 => self.formats.number(sum.files as u64),
            _ => String::new(),
        }
    }

    /// What Windows calls a type, such as "Text Document".
    fn description(&self, extension: &[u8]) -> String {
        if extension.is_empty() {
            return "Files without a type".into();
        }
        if let Some(d) = self.descriptions.borrow().get(extension) {
            return d.clone();
        }
        let text = String::from_utf8_lossy(extension);
        // Types that nothing is registered for get a name in the same words as the rest of the
        // window, whatever language Windows would fall back to.
        let registered = unsafe {
            use windows_sys::Win32::System::Registry::{HKEY, HKEY_CLASSES_ROOT, KEY_READ, RegCloseKey, RegOpenKeyExW};
            let mut key: HKEY = null_mut();
            let found =
                RegOpenKeyExW(HKEY_CLASSES_ROOT, wide(&format!(".{text}")).as_ptr(), 0, KEY_READ, &mut key) == 0;
            if found {
                RegCloseKey(key);
            }
            found
        };
        let mut d = String::new();
        if registered {
            let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
            let sample = wide(&format!("x.{text}"));
            unsafe {
                use windows_sys::Win32::Globalization::SetThreadUILanguage;
                // In English like the rest of the window, as far as Windows has it. Only for
                // this, so that Explorer's menus stay in the user's language.
                let before = SetThreadUILanguage(0x0409);
                SHGetFileInfoW(
                    sample.as_ptr(),
                    0x80,
                    &mut info,
                    size_of_val(&info) as u32,
                    SHGFI_USEFILEATTRIBUTES | SHGFI_TYPENAME,
                );
                SetThreadUILanguage(before);
            }
            let end = info.szTypeName.iter().position(|&c| c == 0).unwrap_or(info.szTypeName.len());
            d = String::from_utf16_lossy(&info.szTypeName[..end]);
        }
        if d.is_empty() {
            d = format!("{} File", text.to_uppercase());
        }
        self.descriptions.borrow_mut().insert(extension.to_vec(), d.clone());
        d
    }

    unsafe fn show_status(&self) {
        unsafe {
            let left = match self.map.borrow().hover {
                Some(_) => return,
                None => {
                    let rows = self.rows.borrow();
                    match rows.first() {
                        Some(root) if !root.loading || root.sum != Sum::default() => format!(
                            "{}: {} on disk, {} of data, {} files, {} folders",
                            text(&root.path),
                            human(root.sum.allocated),
                            human(root.sum.size),
                            self.formats.number(root.sum.files as u64),
                            self.formats.number(root.sum.folders as u64),
                        ),
                        Some(_) if self.problem.borrow().is_empty() => "Adding up...".into(),
                        Some(_) => String::new(),
                        None => String::new(),
                    }
                }
            };
            self.set_status(0, &left);
            let problem = self.problem.borrow();
            let indexing = self.indexing.borrow();
            let right = if !problem.is_empty() {
                problem.clone()
            } else if !indexing.is_empty() {
                format!("Still indexing {indexing}")
            } else {
                "Up to date".into()
            };
            self.set_status(1, &right);
        }
    }

    unsafe fn set_status(&self, part: usize, text: &str) {
        unsafe { SendMessageW(self.status, SB_SETTEXTW, part, wide(text).as_ptr() as LPARAM) };
    }

    unsafe fn tick(&self) {
        unsafe {
            if !super::is_showing(self.window) || !GetCapture().is_null() {
                return;
            }
            if !self.is_refresh_due() {
                return;
            }
            self.soon.set(false);
            if self.failed.get() {
                self.failed.set(false);
                self.next_refresh.set(Instant::now() + RETRY);
                // What is open stays so when only the service was started again.
                if self.rows.borrow().first().is_some_and(|r| r.sum != Sum::default()) {
                    return self.refresh();
                }
                self.problem.borrow_mut().clear();
                self.fetcher.send(Job::Drives);
                let root = self.root.borrow().clone();
                if !root.is_empty() {
                    let reveal = self.selected_path().and_then(|p| names_below(&root, &p));
                    self.set_root(root, reveal);
                }
                return;
            }
            self.fetcher.send(Job::Stamp(text(&self.root.borrow())));
        }
    }

    // ---- acting on files

    /// The path that a command applies to: what is selected in the tree.
    fn target(&self) -> Option<(Vec<u8>, Kind)> {
        let rows = self.rows.borrow();
        let row = rows.get(self.selected()?)?;
        (row.kind != Kind::More).then(|| (row.path.clone(), row.kind))
    }

    unsafe fn command(&self, id: u16, path: Vec<u8>, kind: Kind) {
        unsafe {
            let wide_path = terminated(&path);
            match id {
                CMD_OPEN if kind == Kind::Folder && side::open(&wide_path) => {}
                CMD_OPEN => shell(self.window, &wide_path, null()),
                CMD_SHOW => show_in_folder(&wide_path),
                CMD_COPY_PATH => copy(self.window, to_wide(&path)),
                CMD_ZOOM if kind == Kind::Folder => self.set_root(path, None),
                CMD_ZOOM => {
                    if let Some(parent) = parent_of(&path) {
                        let reveal = names_below(&parent, &path);
                        self.set_root(parent, reveal);
                    }
                }
                CMD_UP => self.go_up(),
                CMD_REFRESH => self.refresh(),
                CMD_SEARCH | CMD_CHANGES => {
                    let mut folder = text(&path);
                    if kind != Kind::Folder {
                        folder = parent_of(&path).map(|p| text(&p)).unwrap_or(folder);
                    }
                    if id == CMD_SEARCH {
                        super::tell_main(super::COPY_SEARCH, &folder);
                    } else if !side::show_changes(Some(&folder)) {
                        let pipe = super::with_app(|a| a.pipe.clone()).unwrap_or_default();
                        super::changes::open(&pipe, Some(&folder), self.dev, false);
                    }
                }
                _ => {}
            }
        }
    }

    /// Explorer's menu for a file or folder, with this window's own entries first.
    unsafe fn context_menu(&self, path: Vec<u8>, kind: Kind, x: i32, y: i32) {
        unsafe {
            let is_root = path == *self.root.borrow();
            let mut own =
                vec![(CMD_OPEN, "&Open"), (CMD_SHOW, "Show in &Explorer"), (CMD_COPY_PATH, "Copy &Full Path")];
            if !is_root {
                own.push((
                    CMD_ZOOM,
                    if kind == Kind::Folder { "Show &Only This Folder" } else { "Show &Only Its Folder" },
                ));
            }
            if parent_of(&self.root.borrow()).is_some() {
                own.push((CMD_UP, "Go &Up\tBackspace"));
            }
            own.push((CMD_SEARCH, "&Search in Here"));
            own.push((
                CMD_CHANGES,
                if kind == Kind::File { "What &Changed in Its Folder" } else { "What &Changed in Here" },
            ));
            own.push((CMD_REFRESH, "&Refresh\tF5"));
            own.push((0, ""));
            let menu = popup(&own);
            let files = explorer::Files::new(&[terminated(&path)]);
            let explorer_menu = files.as_ref().ok().and_then(|f| f.menu().ok());
            let id = match &explorer_menu {
                Some(m) => {
                    let _ = m.fill(menu, GetMenuItemCount(menu) as u32, false);
                    m.track(menu, x, y, self.window)
                }
                None => TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, self.window, null()) as u32,
            };
            DestroyMenu(menu);
            if id >= explorer::FIRST {
                if let Some(m) = &explorer_menu
                    && !m.is_rename(id)
                    && let Err(why) = m.run(self.window, id)
                {
                    *self.problem.borrow_mut() = why.to_string();
                    self.problem_until.set(Instant::now() + SHOW_PROBLEM);
                    self.show_status();
                }
                // Deleting and the like show up through the service shortly.
                self.refresh_soon();
            } else if id > 0 {
                self.command(id as u16, path, kind);
            }
        }
    }

    unsafe fn delete(&self) {
        let Some((path, _)) = self.target() else { return };
        if path == *self.root.borrow() {
            return;
        }
        unsafe {
            let outcome = explorer::Files::new(&[terminated(&path)]).and_then(|f| f.delete(self.window));
            if let Err(why) = outcome {
                *self.problem.borrow_mut() = why.to_string();
                self.problem_until.set(Instant::now() + SHOW_PROBLEM);
                self.show_status();
            }
            self.refresh_soon();
        }
    }

    // ---- input

    unsafe fn notify(&self, header: *const NMHDR) -> Option<LRESULT> {
        unsafe {
            let from = (*header).hwndFrom;
            let code = (*header).code;
            if from == self.tree || from == self.types_list {
                match code {
                    LVN_GETDISPINFOW => {
                        let item = &mut (*(header as *mut NMLVDISPINFOW)).item;
                        let index = item.iItem as usize;
                        if item.mask & LVIF_TEXT != 0 && item.cchTextMax > 0 {
                            let text = if from == self.tree {
                                self.cell(index, item.iSubItem)
                            } else {
                                self.type_cell(index, item.iSubItem)
                            };
                            let text: Vec<u16> = text.encode_utf16().collect();
                            let n = text.len().min(item.cchTextMax as usize - 1);
                            std::ptr::copy_nonoverlapping(text.as_ptr(), item.pszText, n);
                            *item.pszText.add(n) = 0;
                        }
                        if item.mask & LVIF_IMAGE != 0 {
                            item.iImage = -1;
                        }
                        return Some(0);
                    }
                    NM_CUSTOMDRAW => {
                        let draw = &mut *(header as *mut NMLVCUSTOMDRAW);
                        const BEFORE_SUBITEM: u32 = CDDS_SUBITEM | CDDS_ITEMPREPAINT;
                        let result = match draw.nmcd.dwDrawStage {
                            CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW,
                            CDDS_ITEMPREPAINT => CDRF_NOTIFYSUBITEMDRAW | look::behind_row(draw),
                            BEFORE_SUBITEM => {
                                let (index, column) = (draw.nmcd.dwItemSpec, draw.iSubItem);
                                let drawn = if from == self.tree {
                                    (column == NAME || column == SHARE)
                                        && self.draw_tree_cell(draw.nmcd.hdc, index, column)
                                } else {
                                    column == 0 && self.draw_type_swatch(draw.nmcd.hdc, index)
                                };
                                if drawn { CDRF_SKIPDEFAULT } else { CDRF_DODEFAULT }
                            }
                            _ => CDRF_DODEFAULT,
                        };
                        return Some(result as LRESULT);
                    }
                    _ => {}
                }
            }
            if from == self.tree {
                match code {
                    NM_CLICK => {
                        let a = &*(header as *const NMITEMACTIVATE);
                        if a.iItem >= 0 && a.iSubItem == NAME {
                            let index = a.iItem as usize;
                            let r = self.subitem_rect(self.tree, index, NAME);
                            let depth = self.rows.borrow().get(index).map_or(0, |r| r.depth as i32);
                            let glyph = r.left + self.scaled(3) + self.indent() * depth;
                            if a.ptAction.x >= glyph && a.ptAction.x < glyph + self.indent() {
                                self.toggle(index);
                            }
                        }
                    }
                    NM_DBLCLK | NM_RETURN => {
                        if let Some(index) = self.selected() {
                            let kind = self.rows.borrow()[index].kind;
                            match kind {
                                Kind::Folder => self.toggle(index),
                                Kind::More => self.list_more(index),
                                Kind::File => {
                                    if let Some((path, kind)) = self.target() {
                                        self.command(CMD_OPEN, path, kind);
                                    }
                                }
                            }
                        }
                    }
                    LVN_ITEMCHANGED => {
                        let changed = &*(header as *const NMLISTVIEW);
                        if changed.uChanged & LVIF_STATE != 0
                            && (changed.uNewState ^ changed.uOldState) & LVIS_SELECTED != 0
                        {
                            self.show_selected_in_map();
                        }
                    }
                    LVN_COLUMNCLICK => match (*(header as *const NMLISTVIEW)).iSubItem {
                        SIZE => self.set_measure(Measure::Size),
                        ALLOCATED | SHARE => self.set_measure(Measure::Allocated),
                        _ => {}
                    },
                    LVN_BEGINDRAG | LVN_BEGINRDRAG => {
                        if let Some((path, _)) = self.target() {
                            let _ = explorer::Files::new(&[terminated(&path)]).and_then(|f| f.drag(self.window));
                        }
                    }
                    _ => {}
                }
            }
            if from == self.types_list && code == LVN_ITEMCHANGED {
                let changed = &*(header as *const NMLISTVIEW);
                if changed.uChanged & LVIF_STATE != 0 && (changed.uNewState ^ changed.uOldState) & LVIS_SELECTED != 0 {
                    let i = SendMessageW(self.types_list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as LPARAM);
                    let ext =
                        usize::try_from(i).ok().and_then(|i| self.types.borrow().get(i).map(|t| t.extension.clone()));
                    if *self.highlight.borrow() != ext {
                        *self.highlight.borrow_mut() = ext;
                        self.color_map();
                    }
                }
            }
            None
        }
    }

    /// Keys in the tree that a list would not handle as a tree should. Returns whether used.
    unsafe fn tree_key(&self, key: u16) -> bool {
        unsafe {
            let control = GetKeyState(VK_CONTROL as i32) < 0;
            let shift = GetKeyState(VK_SHIFT as i32) < 0;
            let Some(index) = self.selected() else {
                return match key {
                    VK_BACK => {
                        self.go_up();
                        true
                    }
                    _ => false,
                };
            };
            let (kind, expanded, depth, loading) = {
                let rows = self.rows.borrow();
                let r = &rows[index];
                (r.kind, r.expanded, r.depth, r.loading)
            };
            match key {
                VK_RIGHT | VK_ADD if kind == Kind::Folder => {
                    if !expanded {
                        self.expand(index);
                    } else if !loading
                        && key == VK_RIGHT
                        && self.rows.borrow().get(index + 1).is_some_and(|r| r.depth > depth)
                    {
                        self.select_row(Some(index + 1));
                        SendMessageW(self.tree, LVM_ENSUREVISIBLE, index + 1, 0);
                    }
                    true
                }
                VK_LEFT | VK_SUBTRACT => {
                    if expanded && kind == Kind::Folder {
                        self.collapse(index);
                    } else if key == VK_LEFT
                        && let Some(parent) = self.rows.borrow()[..index].iter().rposition(|r| r.depth < depth)
                    {
                        self.select_row(Some(parent));
                        SendMessageW(self.tree, LVM_ENSUREVISIBLE, parent, 0);
                    }
                    true
                }
                VK_BACK => {
                    self.go_up();
                    true
                }
                VK_F5 => {
                    self.refresh();
                    true
                }
                VK_DELETE => {
                    self.delete();
                    true
                }
                VK_ESCAPE => {
                    self.close();
                    true
                }
                k if k == b'C' as u16 && control => {
                    if let Some((path, kind)) = self.target() {
                        if shift {
                            self.command(CMD_COPY_PATH, path, kind);
                        } else {
                            let _ = explorer::Files::new(&[terminated(&path)]).and_then(|f| f.copy());
                        }
                    }
                    true
                }
                _ => false,
            }
        }
    }

    unsafe fn path_typed(&self) {
        unsafe {
            let mut buf = vec![0u16; GetWindowTextLengthW(self.path_box) as usize + 1];
            let n = GetWindowTextW(self.path_box, buf.as_mut_ptr(), buf.len() as i32);
            let typed = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
            let typed = typed.trim().trim_matches('"').replace('/', "\\");
            if typed.is_empty() {
                return;
            }
            let expanded = crate::mcp::expand(&typed);
            let mut root = expanded.into_bytes();
            if root.ends_with(b":") {
                root.push(b'\\');
            }
            if root.len() > 3 && root.ends_with(b"\\") {
                root.pop();
            }
            self.set_root(root, None);
            SetFocus(self.tree);
        }
    }

    // ---- the map

    unsafe fn paint_map(&self, window: HWND) {
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(window, &mut ps);
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(window, &mut r);
            let (w, h) = (r.right, r.bottom);
            let empty = self.map.borrow().nodes.is_empty();
            if empty || w <= 0 || h <= 0 {
                let p = super::theme::palette();
                FillRect(dc, &r, super::theme::brush(p.window));
                let loading = self.rows.borrow().first().is_some_and(|r| r.loading) || self.map.borrow().asked_area > 0;
                let message = if self.root.borrow().is_empty() || loading { "" } else { "Nothing to show" };
                let old_font = SelectObject(dc, self.font.get());
                SetBkMode(dc, TRANSPARENT as i32);
                SetTextColor(dc, p.gray);
                let mut t = r;
                DrawTextW(dc, wide(message).as_ptr(), -1, &mut t, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                SelectObject(dc, old_font);
                EndPaint(window, &ps);
                return;
            }
            self.render_map(w, h);
            let map = self.map.borrow();
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = picture(w, h);
            SetDIBitsToDevice(
                dc,
                0,
                0,
                w as u32,
                h as u32,
                0,
                0,
                0,
                h as u32,
                map.pixels.as_ptr().cast(),
                &info,
                DIB_RGB_COLORS,
            );
            let frame = |node: usize, colors: &[COLORREF]| {
                let Some(rect) = map.layout.rects.get(node) else { return };
                let (x0, y0, x1, y1) = rect.pixels();
                let mut box_ = RECT { left: x0, top: y0, right: x1, bottom: y1 };
                for &color in colors {
                    if box_.right - box_.left < 1 || box_.bottom - box_.top < 1 {
                        break;
                    }
                    let brush = CreateSolidBrush(color);
                    FrameRect(dc, &box_, brush);
                    DeleteObject(brush);
                    InflateRect(&mut box_, -1, -1);
                }
            };
            if let Some(h) = map.hover.filter(|&h| Some(h) != map.selected) {
                frame(h, &[rgb(0, 0, 0), rgb(255, 255, 255)]);
            }
            if let Some(s) = map.selected {
                let accent = super::theme::palette().accent;
                frame(s, &[rgb(255, 255, 255), accent, accent, rgb(255, 255, 255)]);
            }
            EndPaint(window, &ps);
        }
    }

    fn map_hit(&self, x: i32, y: i32) -> Option<usize> {
        let map = self.map.borrow();
        if map.layout.rects.len() != map.nodes.len() {
            return None;
        }
        map.layout.hit(x as f64 + 0.5, y as f64 + 0.5)
    }

    unsafe fn map_hover(&self, x: i32, y: i32) {
        unsafe {
            let hit = self.map_hit(x, y);
            let changed = {
                let mut map = self.map.borrow_mut();
                std::mem::replace(&mut map.hover, hit) != hit
            };
            if !changed {
                return;
            }
            InvalidateRect(self.map_window, null(), 0);
            let Some(node) = hit else { return self.show_status() };
            let line = {
                let map = self.map.borrow();
                let n = &map.nodes[node];
                let measure = self.measure.get();
                match n.kind {
                    NodeKind::Rest => {
                        let parent = map.layout.parents.get(node).map_or(0, |&p| p as usize);
                        format!(
                            "{}: {} more small files and folders, {}",
                            text(&self.node_path(&map, parent)),
                            self.formats.number(n.sum.files as u64 + n.sum.folders as u64),
                            human(measure.of(&n.sum)),
                        )
                    }
                    NodeKind::File => format!("{}: {}", text(&self.node_path(&map, node)), human(measure.of(&n.sum))),
                    NodeKind::Folder => format!(
                        "{}: {}, {} files",
                        text(&self.node_path(&map, node)),
                        human(measure.of(&n.sum)),
                        self.formats.number(n.sum.files as u64)
                    ),
                }
            };
            self.set_status(0, &line);
            let mut track: TRACKMOUSEEVENT = std::mem::zeroed();
            track.cbSize = size_of::<TRACKMOUSEEVENT>() as u32;
            track.dwFlags = TME_LEAVE;
            track.hwndTrack = self.map_window;
            TrackMouseEvent(&mut track);
        }
    }

    unsafe fn map_leave(&self) {
        self.map.borrow_mut().hover = None;
        unsafe {
            InvalidateRect(self.map_window, null(), 0);
            self.show_status();
        }
    }

    /// The path and kind of what is at a point of the map: for the rest of a folder, the folder.
    fn map_target(&self, x: i32, y: i32) -> Option<(Vec<u8>, Kind)> {
        let node = self.map_hit(x, y)?;
        let map = self.map.borrow();
        let (node, kind) = match map.nodes[node].kind {
            NodeKind::File => (node, Kind::File),
            NodeKind::Folder => (node, Kind::Folder),
            NodeKind::Rest => (map.layout.parents.get(node).map_or(0, |&p| p as usize), Kind::Folder),
        };
        Some((self.node_path(&map, node), kind))
    }

    unsafe fn map_click(&self, x: i32, y: i32) {
        unsafe {
            SetFocus(self.tree);
            if let Some((path, _)) = self.map_target(x, y) {
                self.reveal_path(&path);
            }
        }
    }

    /// Shows only the folder that what was clicked is in.
    unsafe fn map_double_click(&self, x: i32, y: i32) {
        let Some((path, kind)) = self.map_target(x, y) else { return };
        let folder = if kind == Kind::Folder { Some(path.clone()) } else { parent_of(&path) };
        let Some(folder) = folder.filter(|f| *f != *self.root.borrow()) else { return };
        let reveal = names_below(&folder, &path).filter(|names| !names.is_empty());
        unsafe { self.set_root(folder, reveal) };
    }
}

/// A picture of 0x00RRGGBB pixels, from the top down.
fn picture(width: i32, height: i32) -> BITMAPINFOHEADER {
    let mut header: BITMAPINFOHEADER = unsafe { std::mem::zeroed() };
    header.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    header.biWidth = width;
    header.biHeight = -height;
    header.biPlanes = 1;
    header.biBitCount = 32;
    header
}

/// A colour of a type as it is on screen: softer, so that the map does not shout down the rest.
fn shown(color: [u8; 3], dark: bool) -> [u8; 3] {
    let (to, share) = if dark { (30, 18) } else { (255, 34) };
    color.map(|c| ((c as u32 * (100 - share) + to * share) / 100) as u8)
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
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
            WM_USAGE => {
                let event = Box::from_raw(lparam as *mut Event);
                with_usage(|u| u.handle(*event));
                return 0;
            }
            WM_ERASEBKGND => {
                if let Some(below) = with_usage(|u| look::bar(window, u.font.get()).below) {
                    look::erase(window, wparam, below);
                    // Between the parts, which can be moved there.
                    let mut r: RECT = std::mem::zeroed();
                    GetClientRect(window, &mut r);
                    draw::fill(wparam as HDC, &RECT { top: below, ..r }, super::theme::palette().face);
                    return 1;
                }
            }
            WM_SIZE => {
                with_usage(|u| {
                    u.layout();
                    u.ask_for_map(true);
                });
                return 0;
            }
            WM_DPICHANGED => {
                with_usage(|u| {
                    u.dpi.set((wparam & 0xFFFF) as u32);
                    let r = &*(lparam as *const RECT);
                    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
                    SetWindowPos(window, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
                    u.apply_dpi();
                });
                return 0;
            }
            WM_DPICHANGED_AFTERPARENT => {
                with_usage(|u| {
                    u.dpi.set(GetDpiForWindow(window));
                    u.apply_dpi();
                });
                return 0;
            }
            WM_TIMER if wparam == TIMER => {
                with_usage(|u| u.tick());
                return 0;
            }
            WM_COMMAND => {
                let (id, code) = (wparam as u16, (wparam >> 16) as u32);
                with_usage(|u| match (id, code) {
                    (ID_DRIVES, CBN_SELCHANGE) => {
                        let i = SendMessageW(u.drives_box, CB_GETCURSEL, 0, 0);
                        let prefix =
                            usize::try_from(i).ok().and_then(|i| u.drives.borrow().get(i).map(|d| d.prefix.clone()));
                        if let Some(prefix) = prefix {
                            u.set_root(join(prefix.as_bytes(), b""), None);
                            SetFocus(u.tree);
                        }
                    }
                    (ID_UP, BN_CLICKED) => u.go_up(),
                    (look::ID_PLACES, BN_CLICKED) => look::places_menu(window),
                    _ => {}
                });
                return 0;
            }
            WM_NOTIFY => {
                if let Some(Some(result)) = with_usage(|u| u.notify(lparam as *const NMHDR)) {
                    return result;
                }
            }
            WM_CONTEXTMENU => {
                let (mut x, mut y) = (lparam as i16 as i32, (lparam >> 16) as i16 as i32);
                with_usage(|u| {
                    if wparam as HWND != u.tree {
                        return;
                    }
                    let Some(index) = u.selected() else { return };
                    if (x, y) == (-1, -1) {
                        let mut r = RECT { left: LVIR_LABEL as i32, top: 0, right: 0, bottom: 0 };
                        SendMessageW(u.tree, LVM_GETITEMRECT, index, &mut r as *mut _ as LPARAM);
                        let mut p = POINT { x: r.left, y: r.bottom };
                        ClientToScreen(u.tree, &mut p);
                        (x, y) = (p.x, p.y);
                    }
                    if let Some((path, kind)) = u.target() {
                        u.context_menu(path, kind, x, y);
                    }
                });
                return 0;
            }
            WM_SETCURSOR if wparam as HWND == window => {
                let mut p: POINT = std::mem::zeroed();
                GetCursorPos(&mut p);
                ScreenToClient(window, &mut p);
                let divider = with_usage(|u| u.divider_at(p.x, p.y)).unwrap_or(0);
                if divider > 0 {
                    SetCursor(LoadCursorW(null_mut(), if divider == 1 { IDC_SIZEWE } else { IDC_SIZENS }));
                    return 1;
                }
            }
            WM_LBUTTONDOWN => {
                let (x, y) = (lparam as i16 as i32, (lparam >> 16) as i16 as i32);
                with_usage(|u| {
                    let divider = u.divider_at(x, y);
                    if divider > 0 {
                        u.dragging.set(divider);
                        SetCapture(window);
                    }
                });
                return 0;
            }
            WM_MOUSEMOVE => {
                let (x, y) = (lparam as i16 as i32, (lparam >> 16) as i16 as i32);
                with_usage(|u| u.drag_divider(x, y));
                return 0;
            }
            WM_LBUTTONUP | WM_CAPTURECHANGED => {
                with_usage(|u| {
                    if u.dragging.replace(0) > 0 {
                        if message == WM_LBUTTONUP {
                            ReleaseCapture();
                        }
                        u.ask_for_map(true);
                    }
                });
                return 0;
            }
            WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR => {
                if let Some(result) = explorer::forward(message, wparam, lparam) {
                    return result;
                }
            }
            WM_SETFOCUS => {
                with_usage(|u| SetFocus(u.tree));
                return 0;
            }
            // It is not a window by itself there.
            WM_CLOSE if side::host().is_some() => return 0,
            WM_CLOSE => {
                with_usage(|u| {
                    if u.dev && super::with_app(|a| a.shot.is_some()) == Some(true) {
                        DestroyWindow(window);
                    } else {
                        u.close();
                    }
                });
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

unsafe extern "system" fn map_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let (x, y) = (lparam as i16 as i32, (lparam >> 16) as i16 as i32);
        match message {
            WM_PAINT => {
                if with_usage(|u| u.paint_map(window)).is_none() {
                    let mut ps: PAINTSTRUCT = std::mem::zeroed();
                    BeginPaint(window, &mut ps);
                    EndPaint(window, &ps);
                }
                return 0;
            }
            WM_ERASEBKGND => return 1,
            WM_SIZE => {
                InvalidateRect(window, null(), 0);
                return 0;
            }
            WM_MOUSEMOVE => {
                with_usage(|u| u.map_hover(x, y));
                return 0;
            }
            WM_MOUSELEAVE => {
                with_usage(|u| u.map_leave());
                return 0;
            }
            WM_LBUTTONDOWN => {
                with_usage(|u| u.map_click(x, y));
                return 0;
            }
            WM_LBUTTONDBLCLK => {
                with_usage(|u| u.map_double_click(x, y));
                return 0;
            }
            WM_XBUTTONUP => {
                // The mouse's back button.
                if (wparam >> 16) as u16 == XBUTTON1 {
                    with_usage(|u| u.go_up());
                }
                return 1;
            }
            WM_RBUTTONUP => {
                with_usage(|u| {
                    let Some((path, kind)) = u.map_target(x, y) else { return };
                    u.reveal_path(&path);
                    let mut p = POINT { x, y };
                    ClientToScreen(window, &mut p);
                    u.context_menu(path, kind, p.x, p.y);
                });
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

/// For the tree: keys that make a list act as a tree.
unsafe extern "system" fn tree_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if message == WM_KEYDOWN && with_usage(|u| u.tree_key(wparam as u16)) == Some(true) {
            return 0;
        }
        // Backspace and Escape would otherwise beep, or search by name.
        if message == WM_CHAR && [VK_BACK, VK_ESCAPE].contains(&(wparam as u16)) {
            return 0;
        }
        if message == WM_XBUTTONUP && (wparam >> 16) as u16 == XBUTTON1 {
            with_usage(|u| u.go_up());
            return 1;
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

/// For the path box: Enter goes there.
unsafe extern "system" fn path_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match message {
            WM_KEYDOWN if wparam as u16 == VK_RETURN => {
                with_usage(|u| u.path_typed());
                return 0;
            }
            WM_KEYDOWN if wparam as u16 == VK_ESCAPE => {
                with_usage(|u| {
                    SetWindowTextW(window, terminated(&u.root.borrow()).as_ptr());
                    SetFocus(u.tree);
                });
                return 0;
            }
            WM_CHAR if [VK_RETURN, VK_ESCAPE].contains(&(wparam as u16)) => return 0,
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

/// Takes a picture of the window, for development.
pub fn shoot(file: &str) {
    if let Some(window) = with_usage(|u| u.window) {
        unsafe { super::shoot(window, file) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_paths() {
        assert_eq!(join(b"C:\\", b"x"), b"C:\\x");
        assert_eq!(join(b"C:\\a", b"x"), b"C:\\a\\x");
        assert_eq!(parent_of(b"C:\\a\\b"), Some(b"C:\\a".to_vec()));
        assert_eq!(parent_of(b"C:\\a"), Some(b"C:\\".to_vec()));
        assert_eq!(parent_of(b"C:\\"), None);
        assert_eq!(parent_of(b"C:"), None);
        assert_eq!(parent_of(b"\\\\?\\Volume{x}\\a"), Some(b"\\\\?\\Volume{x}".to_vec()));
        assert_eq!(names_below(b"C:\\", b"c:\\A\\b"), Some(vec![b"A".to_vec(), b"b".to_vec()]));
        assert_eq!(names_below(b"C:\\a", b"C:\\a"), Some(vec![]));
        assert_eq!(names_below(b"C:\\a", b"C:\\ab"), None);
        assert_eq!(names_below(b"C:\\a", b"D:\\a"), None);
        assert_eq!(names_below(b"C:\\a\\b", b"C:\\a"), None);
    }

    #[test]
    fn gives_types_colors_that_differ() {
        let colors = palette();
        assert_eq!(colors.len(), COLORED);
        for (i, a) in colors.iter().enumerate() {
            for b in &colors[i + 1..] {
                let distance: i32 = a.iter().zip(b).map(|(&x, &y)| (x as i32 - y as i32).abs()).sum();
                assert!(distance > 12, "{a:?} {b:?}");
            }
            assert!(*a != OTHER_COLOR && *a != REST_COLOR);
        }
        assert_eq!(percent(1.0), "100 %");
        assert_eq!(percent(0.4567), "45.7 %");
        assert_eq!(percent(0.0), "0 %");
    }
}
