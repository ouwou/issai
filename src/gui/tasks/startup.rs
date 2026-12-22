//! The Startup page: everything that starts by itself, each with a box to turn it off and on.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{Receiver, Sender, channel};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::PointF;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::BOOL;

use super::programs::{Program, Programs};
use super::with_tasks;
use crate::gui::look::{self, Bar};
use crate::gui::{bars, draw};
use crate::gui::{copy, popup, shell, theme, wide, window_text};
use crate::startup::{self, Entry, Files, Kind};

const CLASS: &str = "issai-tasks-startup";
const WM_STARTUP: u32 = WM_APP + 25;

const ID_SEARCH: u16 = 750;
const ID_HIDE: u16 = 751;
const ID_SWITCH: u16 = 752;
const ID_LIST: u16 = 753;

const CMD_SWITCH: u16 = 760;
const CMD_SHOW: u16 = 761;
const CMD_COPY_COMMAND: u16 = 762;
const CMD_COPY_PLACE: u16 = 763;
const CMD_PROPERTIES: u16 = 764;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Column {
    Name,
    Status,
    Kind,
    Maker,
    For,
    Command,
    Place,
}

impl Column {
    const ALL: [Column; 7] =
        [Column::Name, Column::Status, Column::Kind, Column::Maker, Column::For, Column::Command, Column::Place];
}

/// In the order of `Column::ALL`: title and width at 96 DPI.
const COLUMNS: [(&str, i32); 7] = [
    ("Name", 290),
    ("Status", 64),
    ("Type", 108),
    ("Publisher", 150),
    ("Starts For", 78),
    ("Runs", 400),
    ("Set In", 380),
];

enum Event {
    Listed(Vec<Entry>),
    Programs(Vec<(String, Program)>),
    /// What was to be turned on or off.
    Turned(String, bool, Result<(), String>),
}

enum Order {
    List,
    /// Whose files are, so that those are read again.
    Forget,
    Turn(Box<Entry>, bool),
}

struct Row {
    entry: Entry,
    program: Program,
    /// Everything about it in lowercase, to search in.
    search: String,
}

impl Row {
    fn new(entry: Entry, program: Program) -> Self {
        let mut row = Self { entry, program, search: String::new() };
        let texts: Vec<String> = Column::ALL.iter().map(|&c| row.text(c)).collect();
        row.search = format!("{}\n{}", texts.join("\n"), row.entry.program).to_lowercase();
        row
    }

    fn text(&self, column: Column) -> String {
        let (e, title) = (&self.entry, &self.program.title);
        match column {
            // Many have a name that says nothing, such as a number.
            Column::Name if !title.is_empty() && !e.part_of_windows && !same(title, &e.name) => {
                format!("{}  ({title})", e.name)
            }
            Column::Name => e.name.clone(),
            Column::Status if e.on => "On".into(),
            Column::Status => "Off".into(),
            Column::Kind => e.kind.title().into(),
            Column::Maker if e.missing => "File not found".into(),
            Column::Maker => self.program.company.clone(),
            Column::For if e.everyone => "Everyone".into(),
            Column::For => "You".into(),
            Column::Command => e.command.clone(),
            Column::Place => e.place.clone(),
        }
    }
}

/// Whether one name is in the other, however they are written.
fn same(a: &str, b: &str) -> bool {
    let plain = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    let (a, b) = (plain(a), plain(b));
    !a.is_empty() && !b.is_empty() && (a.contains(&b) || b.contains(&a))
}

struct Page {
    window: HWND,
    search: HWND,
    hide: HWND,
    switch: HWND,
    list: HWND,
    dpi: Cell<i32>,
    font: Cell<HFONT>,
    orders: Sender<Order>,
    programs: Programs,
    rows: RefCell<Vec<Row>>,
    /// Those that are shown, in order.
    shown: RefCell<Vec<usize>>,
    sort: Cell<(Column, bool)>,
    /// Those being turned on or off, by id.
    turning: RefCell<HashMap<String, bool>>,
    listed: Cell<bool>,
}

thread_local! {
    static PAGE: OnceCell<Page> = const { OnceCell::new() };
}

fn with_page<T>(f: impl FnOnce(&Page) -> T) -> Option<T> {
    PAGE.with(|p| p.get().map(f))
}

type Proc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM, usize, usize) -> LRESULT;

/// Makes the page, hidden. Returns it and its controls in the order of the Tab key.
pub unsafe fn create(parent: HWND) -> (HWND, [HWND; 4]) {
    unsafe {
        let instance = GetModuleHandleW(null());
        let name = wide(CLASS);
        let mut class: WNDCLASSEXW = std::mem::zeroed();
        class.cbSize = size_of::<WNDCLASSEXW>() as u32;
        class.lpfnWndProc = Some(page_proc);
        class.hInstance = instance;
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.lpszClassName = name.as_ptr();
        RegisterClassExW(&class);
        let make = |class: &str, text: &str, ex: u32, style: u32, parent: HWND, id: u16| {
            let (class, text, id) = (wide(class), wide(text), id as usize as HMENU);
            let style = WS_CHILD | style;
            CreateWindowExW(ex, class.as_ptr(), text.as_ptr(), style, 0, 0, 0, 0, parent, id, instance, null())
        };
        let window = make(CLASS, "", WS_EX_CONTROLPARENT, WS_CLIPCHILDREN, parent, 0);
        let child = |class: &str, text: &str, ex: u32, style: u32, id: u16, proc: Proc| {
            let control = make(class, text, ex, WS_VISIBLE | WS_TABSTOP | style, window, id);
            SetWindowSubclass(control, Some(proc), 1, 0);
            control
        };
        let search = child("EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32, ID_SEARCH, search_proc);
        let hint = wide("Search what starts by itself, by name, path, publisher or type");
        SendMessageW(search, EM_SETCUEBANNER, 1, hint.as_ptr() as LPARAM);
        let hide = child("BUTTON", "&Hide Parts of Windows", 0, BS_AUTOCHECKBOX as u32, ID_HIDE, button_proc);
        SendMessageW(hide, BM_SETCHECK, BST_CHECKED as usize, 0);
        let switch = child("BUTTON", "Turn &Off", 0, WS_DISABLED | BS_PUSHBUTTON as u32, ID_SWITCH, button_proc);
        look::mark_field(search, look::FIND);
        SetWindowLongPtrW(switch, GWLP_USERDATA, look::STRONG as isize);
        let style = LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS | LVS_SINGLESEL | LVS_SHAREIMAGELISTS;
        let list = child("SysListView32", "", 0, style, ID_LIST, list_proc);
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        SetWindowSubclass(header, Some(bars::header_proc), 1, bars::NAMES_ONLY);
        let extended = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP;
        SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, extended as LPARAM);
        for (i, (title, _)) in COLUMNS.iter().enumerate() {
            let mut title = wide(title);
            let mut column: LVCOLUMNW = std::mem::zeroed();
            column.mask = LVCF_TEXT | LVCF_FMT;
            column.fmt = LVCFMT_LEFT;
            column.pszText = title.as_mut_ptr();
            SendMessageW(list, LVM_INSERTCOLUMNW, i, &column as *const _ as LPARAM);
        }

        let (orders, inbox) = channel();
        let target = window as isize;
        let deliver = move |event| {
            let boxed = Box::into_raw(Box::new(event));
            if PostMessageW(target as HWND, WM_STARTUP, 0, boxed as LPARAM) == 0 {
                drop(Box::from_raw(boxed));
            }
        };
        // Of its own, as these are not what the other pages need to know.
        let programs = Programs::default();
        let known = programs.clone();
        let _ = std::thread::Builder::new().spawn(move || work(inbox, known, deliver));
        let page = Page {
            window,
            search,
            hide,
            switch,
            list,
            dpi: Cell::new(96),
            font: Cell::new(null_mut()),
            orders,
            programs,
            rows: RefCell::default(),
            shown: RefCell::default(),
            sort: Cell::new((Column::Name, false)),
            turning: RefCell::default(),
            listed: Cell::new(false),
        };
        PAGE.with(|p| p.set(page).ok().expect("made once"));
        (window, [search, hide, switch, list])
    }
}

/// Lists and changes, which may both take a while.
fn work(inbox: Receiver<Order>, programs: Programs, deliver: impl Fn(Event) + Clone + Send + Sync + 'static) {
    let mut files = Files::default();
    while let Ok(order) = inbox.recv() {
        match order {
            Order::List => {}
            Order::Forget => {
                files = Files::default();
                continue;
            }
            Order::Turn(entry, on) => {
                let result = turn(&entry, on).map_err(|e| e.to_string());
                deliver(Event::Turned(entry.name, on, result));
            }
        }
        let entries = startup::list(&mut files);
        let paths = entries.iter().filter(|e| !e.missing).map(|e| e.program.clone()).collect();
        deliver(Event::Listed(entries));
        let to = deliver.clone();
        programs.read(paths, move |found| to(Event::Programs(found)));
    }
}

/// Windows asks the user where that needs administrator rights.
fn turn(entry: &Entry, on: bool) -> io::Result<()> {
    match entry.turn(on) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && entry.can_be_for_administrators() => {}
        done => return done,
    }
    let id: String = entry.id.bytes().map(|b| format!("{b:02x}")).collect();
    let args = format!("{SET} {} {id}", on as u8);
    match crate::admin::run_elevated(&std::env::current_exe()?, &args) {
        Ok(0) => Ok(()),
        Ok(code) => Err(io::Error::from_raw_os_error(code as i32)),
        Err(e) if e.raw_os_error() == Some(ERROR_CANCELLED as i32) => {
            Err(io::Error::other("that needs administrator rights"))
        }
        Err(e) => Err(e),
    }
}

/// Given to another copy of this program, which runs as administrator, with `1` or `0` and what
/// to turn on or off.
pub const SET: &str = "--startup-set";

/// Returns an exit code. The id only says which one is meant: what is done about it comes from
/// what is found on this computer, and never from who asks.
pub fn set_as_told(on: &str, id: &str) -> i32 {
    let byte = |i: usize| u8::from_str_radix(id.get(2 * i..2 * i + 2)?, 16).ok();
    let bytes: Option<Vec<u8>> = (0..id.len().div_ceil(2)).map(byte).collect();
    let Some(id) = bytes.and_then(|b| String::from_utf8(b).ok()) else {
        return ERROR_INVALID_PARAMETER as i32;
    };
    match startup::set(&id, on == "1") {
        Ok(()) => 0,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => ERROR_ALREADY_EXISTS as i32,
        Err(e) if e.kind() == io::ErrorKind::NotFound => ERROR_NOT_FOUND as i32,
        Err(e) => e.raw_os_error().filter(|&c| c != 0).unwrap_or(ERROR_GEN_FAILURE as i32),
    }
}

/// For when the page is shown. `anew` also looks at each file again.
pub unsafe fn show(anew: bool) {
    with_page(|p| {
        if anew {
            let _ = p.orders.send(Order::Forget);
        }
        p.orders.send(Order::List)
    });
}

/// For when the window closes.
pub unsafe fn clear() {
    with_page(|p| unsafe {
        SetWindowTextW(p.search, wide("").as_ptr());
        *p.rows.borrow_mut() = Vec::new();
        *p.shown.borrow_mut() = Vec::new();
        p.listed.set(false);
        let _ = p.orders.send(Order::Forget);
        SendMessageW(p.list, LVM_SETITEMCOUNT, 0, 0);
    });
}

/// What is in the status bar for this page.
pub fn status() -> String {
    with_page(|p| {
        if !p.listed.get() {
            return "Looking for what starts by itself...".to_string();
        }
        let (rows, shown) = (p.rows.borrow(), p.shown.borrow());
        let on = shown.iter().filter(|&&i| rows[i].entry.on).count();
        let all = shown.len();
        format!("{all} start{} by themselves, {on} of them turned on. Changes count from the next start.", {
            if all == 1 { "s" } else { "" }
        })
    })
    .unwrap_or_default()
}

pub unsafe fn set_font(font: HFONT, dpi: u32, images: LPARAM) {
    with_page(|p| unsafe {
        p.dpi.set(dpi as i32);
        p.font.set(font);
        for control in [p.search, p.hide, p.switch, p.list] {
            SendMessageW(control, WM_SETFONT, font as usize, 1);
        }
        SendMessageW(p.list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, images);
        bars::lay_out_header(p.list);
        for (i, &(_, width)) in COLUMNS.iter().enumerate() {
            SendMessageW(p.list, LVM_SETCOLUMNWIDTH, i, p.scaled(width) as LPARAM);
        }
        p.show_sort();
        p.layout();
    });
}

/// Goes to the search box, for Ctrl+F.
pub unsafe fn search() {
    with_page(|p| unsafe {
        SetFocus(p.search);
        SendMessageW(p.search, EM_SETSEL, 0, -1);
    });
}

impl Page {
    fn scaled(&self, n: i32) -> i32 {
        n * self.dpi.get() / 96
    }

    unsafe fn layout(&self) {
        unsafe {
            let mut client: RECT = std::mem::zeroed();
            GetClientRect(self.window, &mut client);
            let Bar { gap, top: y, height: bar, below } = self.bar();
            let button = look::widest_button(self.switch, ["Turn &Off", "Turn &On"]);
            let dc = GetDC(self.window);
            let check = draw::text_size(dc, self.font.get(), &window_text(self.hide)).cx + self.scaled(22);
            ReleaseDC(self.window, dc);
            let button_x = client.right - gap - button;
            let check_x = button_x - 2 * gap - check;
            MoveWindow(self.search, gap, y, (check_x - 3 * gap).max(0), bar, 1);
            MoveWindow(self.hide, check_x, y, check, bar, 1);
            MoveWindow(self.switch, button_x, y, button, bar, 1);
            MoveWindow(self.list, 0, below, client.right, (client.bottom - below).max(0), 1);
            self.fit_columns();
        }
    }

    fn bar(&self) -> Bar {
        unsafe { look::bar(self.window, self.font.get()) }
    }

    /// The last two, which are the longest, share what the others leave.
    unsafe fn fit_columns(&self) {
        if !bars::fits_columns(self.list) {
            return;
        }
        const RUNS: usize = COLUMNS.len() - 2;
        const PLACE: usize = COLUMNS.len() - 1;
        unsafe {
            let fixed: i32 = COLUMNS[..RUNS].iter().map(|c| self.scaled(c.1)).sum();
            let rest = (bars::room(self.list) - fixed).max(self.scaled(240));
            for (column, width) in [(RUNS, rest * 3 / 5), (PLACE, rest - rest * 3 / 5)] {
                if SendMessageW(self.list, LVM_GETCOLUMNWIDTH, column, 0) as i32 != width {
                    SendMessageW(self.list, LVM_SETCOLUMNWIDTH, column, width as LPARAM);
                }
            }
        }
    }

    // ---- what is listed

    unsafe fn handle(&self, event: Event) {
        unsafe {
            match event {
                // Nobody waits for them any more, and the page asks again when it is shown.
                Event::Listed(_) | Event::Programs(_) if IsWindowVisible(self.window) == 0 => {}
                Event::Listed(entries) => {
                    let chosen = self.chosen(|r| r.entry.id.clone());
                    let row = |e: Entry| {
                        let program = self.programs.get(&e.program).unwrap_or_default();
                        Row::new(e, program)
                    };
                    *self.rows.borrow_mut() = entries.into_iter().map(row).collect();
                    self.turning.borrow_mut().clear();
                    self.listed.set(true);
                    self.arrange(chosen);
                }
                Event::Programs(found) => {
                    let found: HashMap<String, Program> = found.into_iter().collect();
                    let chosen = self.chosen(|r| r.entry.id.clone());
                    for row in self.rows.borrow_mut().iter_mut() {
                        if let Some(program) = found.get(&row.entry.program) {
                            *row = Row::new(row.entry.clone(), program.clone());
                        }
                    }
                    self.arrange(chosen);
                }
                Event::Turned(name, on, Err(why)) => {
                    let what = if on { "on" } else { "off" };
                    with_tasks(|t| t.tell(format!("{name} was not turned {what}: {why}")));
                }
                Event::Turned(..) => {}
            }
        }
    }

    /// Puts what is searched for in order, with the same one selected.
    unsafe fn arrange(&self, chosen: Option<String>) {
        unsafe {
            let text = window_text(self.search).to_lowercase();
            let words: Vec<&str> = text.split_whitespace().collect();
            let hide = SendMessageW(self.hide, BM_GETCHECK, 0, 0) == BST_CHECKED as LRESULT;
            let count = {
                let rows = self.rows.borrow();
                let wanted = |r: &Row| !(hide && r.entry.part_of_windows) && words.iter().all(|w| r.search.contains(w));
                let mut shown: Vec<usize> = (0..rows.len()).filter(|&i| wanted(&rows[i])).collect();
                let (column, descending) = self.sort.get();
                shown.sort_by(|&a, &b| {
                    let (a, b) = (&rows[a], &rows[b]);
                    let by = |c: Column| a.text(c).to_lowercase().cmp(&b.text(c).to_lowercase());
                    let first = match column {
                        Column::Status => b.entry.on.cmp(&a.entry.on),
                        Column::Kind => a.entry.kind.cmp(&b.entry.kind),
                        c => by(c),
                    };
                    let first = if descending { first.reverse() } else { first };
                    first.then_with(|| by(Column::Name)).then_with(|| a.entry.id.cmp(&b.entry.id))
                });
                let count = shown.len();
                *self.shown.borrow_mut() = shown;
                count
            };
            SendMessageW(self.list, LVM_SETITEMCOUNT, count, LVSICF_NOSCROLL as LPARAM);
            let holds = |&row: &usize| self.row(row, |r| Some(&r.entry.id) == chosen.as_ref()) == Some(true);
            self.select(chosen.as_ref().and_then(|_| (0..count).find(holds)));
            InvalidateRect(self.list, null(), 0);
            self.enable_switch();
            with_tasks(|t| t.show_status());
        }
    }

    fn row<T>(&self, row: usize, read: impl FnOnce(&Row) -> T) -> Option<T> {
        let index = *self.shown.borrow().get(row)?;
        self.rows.borrow().get(index).map(read)
    }

    fn selected(&self) -> Option<usize> {
        let row = unsafe { SendMessageW(self.list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as LPARAM) };
        usize::try_from(row).ok()
    }

    fn chosen<T>(&self, read: impl FnOnce(&Row) -> T) -> Option<T> {
        self.row(self.selected()?, read)
    }

    unsafe fn select(&self, row: Option<usize>) {
        unsafe {
            let mut item: LVITEMW = std::mem::zeroed();
            item.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
            item.state = if row.is_some() { item.stateMask } else { 0 };
            SendMessageW(self.list, LVM_SETITEMSTATE, row.unwrap_or(usize::MAX), &item as *const _ as LPARAM);
        }
    }

    /// As it is, or will be in a moment.
    fn is_on(&self, entry: &Entry) -> bool {
        self.turning.borrow().get(&entry.id).copied().unwrap_or(entry.on)
    }

    unsafe fn enable_switch(&self) {
        let now = self.chosen(|r| (self.is_on(&r.entry), r.entry.locked().is_some()));
        unsafe {
            let text = if now.is_some_and(|(on, _)| !on) { "Turn &On" } else { "Turn &Off" };
            if window_text(self.switch) != text {
                SetWindowTextW(self.switch, wide(text).as_ptr());
            }
            EnableWindow(self.switch, now.is_some_and(|(_, locked)| !locked) as BOOL);
        }
    }

    unsafe fn sort_by(&self, column: Column) {
        let (before, descending) = self.sort.get();
        self.sort.set((column, column == before && !descending));
        unsafe {
            self.show_sort();
            self.arrange(self.chosen(|r| r.entry.id.clone()));
        }
    }

    unsafe fn show_sort(&self) {
        unsafe {
            let header = SendMessageW(self.list, LVM_GETHEADER, 0, 0) as HWND;
            let (sorted, descending) = self.sort.get();
            for (i, &column) in Column::ALL.iter().enumerate() {
                let mut item: HDITEMW = std::mem::zeroed();
                item.mask = HDI_FORMAT;
                SendMessageW(header, HDM_GETITEMW, i, &mut item as *mut _ as LPARAM);
                item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
                if column == sorted {
                    item.fmt |= if descending { HDF_SORTDOWN } else { HDF_SORTUP };
                }
                SendMessageW(header, HDM_SETITEMW, i, &item as *const _ as LPARAM);
            }
        }
    }

    // ---- turning things off and on

    unsafe fn switch(&self) {
        let Some((entry, title)) = self.chosen(|r| (r.entry.clone(), r.text(Column::Name))) else { return };
        unsafe {
            if let Some(why) = entry.locked() {
                with_tasks(|t| t.tell(why.to_string()));
                return;
            }
            // One thing at a time with each.
            if self.turning.borrow().contains_key(&entry.id) {
                return;
            }
            let on = !entry.on;
            let warning = match () {
                _ if on => None,
                _ if entry.part_of_windows => Some("It is a part of Windows, and others may not work without it."),
                _ if entry.kind == Kind::Driver => Some("It is a driver. What it belongs to will not work without it."),
                _ => None,
            };
            if let Some(warning) = warning {
                let question = format!("Turn off {title}?\n\n{warning} It can be turned on again here.");
                if with_tasks(|t| t.ask(&question, MB_ICONWARNING)) != Some(true) {
                    return;
                }
            }
            self.turning.borrow_mut().insert(entry.id.clone(), on);
            let _ = self.orders.send(Order::Turn(Box::new(entry), on));
            InvalidateRect(self.list, null(), 0);
            self.enable_switch();
        }
    }

    unsafe fn command(&self, id: u16) {
        unsafe {
            if id == CMD_SWITCH {
                return self.switch();
            }
            let Some((program, command, place)) =
                self.chosen(|r| (r.entry.program.clone(), r.entry.command.clone(), r.entry.place.clone()))
            else {
                return;
            };
            match id {
                CMD_SHOW => crate::gui::browse_to(&program),
                CMD_COPY_COMMAND => copy(self.window, command.encode_utf16().collect()),
                CMD_COPY_PLACE => copy(self.window, place.encode_utf16().collect()),
                CMD_PROPERTIES => shell(self.window, &wide(&program), wide("properties").as_ptr()),
                _ => {}
            }
        }
    }

    unsafe fn context_menu(&self, mut x: i32, mut y: i32) {
        unsafe {
            let Some(row) = self.selected() else { return };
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
            let Some((on, locked, has_program)) = self.row(row, |r| {
                let e = &r.entry;
                (self.is_on(e), e.locked().is_some(), !e.missing && e.program.contains('\\'))
            }) else {
                return;
            };
            let menu = popup(&[
                (CMD_SWITCH, if on { "Turn &Off\tSpace" } else { "Turn &On\tSpace" }),
                (0, ""),
                (CMD_SHOW, "Show in File &Browser"),
                (CMD_COPY_COMMAND, "&Copy Command Line"),
                (CMD_COPY_PLACE, "Copy &Where It Is Set"),
                (0, ""),
                (CMD_PROPERTIES, "P&roperties"),
            ]);
            for (id, enabled) in [(CMD_SWITCH, !locked), (CMD_SHOW, has_program), (CMD_PROPERTIES, has_program)] {
                if !enabled {
                    EnableMenuItem(menu, id as u32, MF_BYCOMMAND | MF_GRAYED);
                }
            }
            let id = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, self.window, null());
            DestroyMenu(menu);
            if id != 0 {
                self.command(id as u16);
            }
        }
    }

    // ---- drawing

    unsafe fn cell_rect(&self, row: usize, column: usize) -> RECT {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            (r.top, r.left) = (column as i32, LVIR_BOUNDS as i32);
            SendMessageW(self.list, LVM_GETSUBITEMRECT, row, &mut r as *mut _ as LPARAM);
            if column == 0 {
                // That of the first is the whole row.
                r.right = r.left + SendMessageW(self.list, LVM_GETCOLUMNWIDTH, 0, 0) as i32;
            }
            r
        }
    }

    /// The box in front of a row.
    fn box_rect(&self, cell: &RECT) -> RECT {
        let size = self.scaled(13) | 1;
        let (left, top) = (cell.left + self.scaled(8), (cell.top + cell.bottom - size) / 2);
        RECT { left, top, right: left + size, bottom: top + size }
    }

    /// The first column, which has a box and an icon. The others are as Windows draws them.
    unsafe fn draw_name(&self, dc: HDC, row: usize) {
        let Some((on, locked, icon, text)) =
            self.row(row, |r| (self.is_on(&r.entry), r.entry.locked().is_some(), r.program.icon, r.text(Column::Name)))
        else {
            return;
        };
        unsafe {
            let p = theme::palette();
            let cell = self.cell_rect(row, 0);
            let edge = self.box_rect(&cell);
            if on {
                draw::fill(dc, &edge, if locked { p.gray } else { p.accent });
                let (w, h) = ((edge.right - edge.left) as f32, (edge.bottom - edge.top) as f32);
                let at = |x: f32, y: f32| PointF { X: edge.left as f32 + x * w, Y: edge.top as f32 + y * h };
                if let Some(smooth) = draw::Smooth::new(dc) {
                    let tick = [at(0.18, 0.46), at(0.39, 0.67), at(0.77, 0.25)];
                    smooth.line(&tick, theme::rgb(255, 255, 255), 1.7 * self.dpi.get() as f32 / 96.0);
                }
            } else {
                draw::fill(dc, &edge, p.window);
                draw::frame(dc, &edge, if locked { p.line } else { p.gray });
            }
            let (size, mut x) = (self.scaled(16), edge.right + self.scaled(8));
            let images = SendMessageW(self.list, LVM_GETIMAGELIST, LVSIL_SMALL as usize, 0) as HIMAGELIST;
            if icon >= 0 {
                ImageList_Draw(images, icon, dc, x, (cell.top + cell.bottom - size) / 2, ILD_TRANSPARENT);
            }
            x += size + self.scaled(6);
            let area = RECT { left: x, right: cell.right - self.scaled(6), ..cell };
            draw::text(
                dc,
                self.font.get(),
                if on { look::row_text(self.list, row) } else { p.gray },
                &text,
                area,
                DT_LEFT | DT_VCENTER,
            );
        }
    }

    unsafe fn notify(&self, header: *const NMHDR) -> LRESULT {
        unsafe {
            if (*header).hwndFrom != self.list {
                return 0;
            }
            match (*header).code {
                LVN_GETDISPINFOW => {
                    let item = &mut (*(header as *mut NMLVDISPINFOW)).item;
                    if item.mask & LVIF_TEXT != 0 && item.cchTextMax > 0 {
                        let column = Column::ALL.get(item.iSubItem as usize).copied().unwrap_or(Column::Name);
                        let text = self.row(item.iItem as usize, |r| r.text(column)).unwrap_or_default();
                        let text: Vec<u16> = text.encode_utf16().collect();
                        let n = text.len().min(item.cchTextMax as usize - 1);
                        std::ptr::copy_nonoverlapping(text.as_ptr(), item.pszText, n);
                        *item.pszText.add(n) = 0;
                    }
                    if item.mask & LVIF_IMAGE != 0 {
                        item.iImage = -1;
                    }
                }
                NM_CUSTOMDRAW => {
                    let draw = &mut *(header as *mut NMLVCUSTOMDRAW);
                    const BEFORE_SUBITEM: u32 = CDDS_SUBITEM | CDDS_ITEMPREPAINT;
                    let row = draw.nmcd.dwItemSpec;
                    let result = match draw.nmcd.dwDrawStage {
                        CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW,
                        CDDS_ITEMPREPAINT => CDRF_NOTIFYSUBITEMDRAW | look::behind_row(draw),
                        BEFORE_SUBITEM if draw.iSubItem == 0 => {
                            self.draw_name(draw.nmcd.hdc, row);
                            CDRF_SKIPDEFAULT
                        }
                        BEFORE_SUBITEM => {
                            let p = theme::palette();
                            let on = self.row(row, |r| self.is_on(&r.entry)) == Some(true);
                            draw.clrText = if on { look::row_text(self.list, row) } else { p.gray };
                            CDRF_NEWFONT
                        }
                        _ => CDRF_DODEFAULT,
                    };
                    return result as LRESULT;
                }
                NM_CLICK | NM_DBLCLK => {
                    let a = &*(header as *const NMITEMACTIVATE);
                    if a.iItem >= 0 && a.iSubItem == 0 {
                        let r = self.box_rect(&self.cell_rect(a.iItem as usize, 0));
                        let room = self.scaled(5);
                        if (r.left - room..r.right + room).contains(&a.ptAction.x) {
                            self.select(Some(a.iItem as usize));
                            self.switch();
                        }
                    }
                }
                LVN_ITEMCHANGED => self.enable_switch(),
                LVN_COLUMNCLICK => {
                    let column = (*(header as *const NMLISTVIEW)).iSubItem as usize;
                    if let Some(&c) = Column::ALL.get(column) {
                        self.sort_by(c);
                    }
                }
                _ => {}
            }
            0
        }
    }
}

unsafe extern "system" fn page_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if let Some(r) = theme::control_color(window, message, wparam) {
            return r;
        }
        match message {
            WM_STARTUP => {
                let event = Box::from_raw(lparam as *mut Event);
                with_page(|p| p.handle(*event));
                return 0;
            }
            WM_ERASEBKGND => {
                return look::erase(window, wparam, with_page(|p| p.bar().below).unwrap_or(0));
            }
            WM_SIZE => {
                with_page(|p| p.layout());
                return 0;
            }
            WM_COMMAND => {
                let (id, code) = (wparam as u16, (wparam >> 16) as u32);
                with_page(|p| match (id, code) {
                    (ID_SEARCH, EN_CHANGE) | (ID_HIDE, BN_CLICKED) => p.arrange(p.chosen(|r| r.entry.id.clone())),
                    (ID_SWITCH, BN_CLICKED) => p.switch(),
                    _ => {}
                });
                return 0;
            }
            WM_NOTIFY => {
                if let Some(result) = with_page(|p| p.notify(lparam as *const NMHDR)) {
                    return result;
                }
            }
            WM_CONTEXTMENU => {
                with_page(|p| {
                    if wparam as HWND == p.list {
                        p.context_menu(lparam as i16 as i32, (lparam >> 16) as i16 as i32);
                    }
                });
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}

/// Keys that do the same in every control here. Returns whether used.
unsafe fn common_key(control: HWND, key: u16) -> bool {
    unsafe {
        if key == VK_F5 {
            show(true);
            return true;
        }
        super::common_key(control, key)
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
                        with_page(|p| {
                            if p.selected().is_none() && !p.shown.borrow().is_empty() {
                                p.select(Some(0));
                            }
                            SetFocus(p.list);
                        });
                        return 0;
                    }
                    VK_ESCAPE => {
                        if GetWindowTextLengthW(window) > 0 {
                            SetWindowTextW(window, wide("").as_ptr());
                        } else {
                            with_tasks(|t| t.close());
                        }
                        return 0;
                    }
                    VK_BACK if GetKeyState(VK_CONTROL as i32) < 0 => {
                        crate::gui::delete_word(window);
                        return 0;
                    }
                    _ => {}
                }
            }
            // 0x7F comes with Ctrl+Backspace.
            WM_CHAR if super::is_handled_char(wparam) || wparam == 0x7F => return 0,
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
            match wparam as u16 {
                key if common_key(window, key) => return 0,
                VK_RETURN => {
                    SendMessageW(window, BM_CLICK, 0, 0);
                    return 0;
                }
                VK_ESCAPE => {
                    with_page(|p| SetFocus(p.search));
                    return 0;
                }
                _ => {}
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
            WM_KEYDOWN => match wparam as u16 {
                key if common_key(window, key) => return 0,
                VK_SPACE => {
                    with_page(|p| p.switch());
                    return 0;
                }
                VK_ESCAPE => {
                    with_page(|p| SetFocus(p.search));
                    return 0;
                }
                VK_UP if with_page(|p| p.selected()) == Some(Some(0)) => {
                    with_page(|p| SetFocus(p.search));
                    return 0;
                }
                _ => {}
            },
            WM_CHAR if super::is_handled_char(wparam) || wparam == b' ' as usize => return 0,
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_names() {
        assert!(same("Docker Desktop", "docker-desktop") && same("Steam Client", "Steam") && !same("Steam", "f.lux"));
        assert!(!same("", "x") && !same("-", "x"));
    }

    #[test]
    fn changes_only_what_it_finds() {
        let hex = |s: &str| s.bytes().map(|b| format!("{b:02x}")).collect::<String>();
        for junk in ["zz", "a", "a\u{e9}", "ff"] {
            assert_eq!(set_as_told("1", junk), ERROR_INVALID_PARAMETER as i32, "{junk}");
        }
        assert_eq!(set_as_told("0", &hex("service|no such service")), ERROR_NOT_FOUND as i32);
        // It is found, but nothing is done about it.
        assert_eq!(set_as_told("0", &hex("service|RpcSs")), ERROR_GEN_FAILURE as i32);
    }
}
