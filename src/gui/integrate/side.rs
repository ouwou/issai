//! issai's entry in the list on the left side of Explorer's windows: registering it, and what is
//! shown when it is chosen.
//!
//! To Explorer it is a folder of its own kind. The code for that kind is in `explorer/src/side.rs`,
//! which Explorer loads with the first window that shows the entry. Once chosen, it makes an empty window and
//! asks this program to fill it, which a thread does that lives as long as that window: Disk Usage
//! and What Changed, the same as in their own windows.

use std::cell::{Cell, OnceCell};
use std::io;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, SetWindowSubclass,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{GUID, PCWSTR, w};

use super::arrive;
use super::window::{self, is_explorer};
use crate::gui::{
    COPY_SEARCH, TITLE, WM_ENTRY_CRASHED, WM_USAGE_CLOSED, changes, main_window, tell_main, theme, usage, wide,
};
use crate::gui::{bars, look};
use crate::registry::{Key, Root, Value, delete_if_empty, delete_tree};

/// What Explorer knows the entry as.
pub const CLASS: GUID = GUID::from_u128(0x7c1c0a52_5a3d_4c0e_9d0b_697373616921);
const CLASS_TEXT: &str = "{7C1C0A52-5A3D-4C0E-9D0B-697373616921}";
/// The class of the window in Explorer that is to be filled.
pub const CONTAINER: PCWSTR = w!("issai-container");
/// What asks for that, from there. Without a window, it asks to take the keyboard.
pub const MESSAGE: PCWSTR = w!("issai-fill");
/// The class of the window that is asked.
pub const PROGRAM: PCWSTR = w!("issai");

// ---- the entry

pub const CLASSES: &str = r"Software\Classes\CLSID";
const EXPLORER: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer";
const NOT_ON_DESKTOP: [&str; 2] = ["NewStartPanel", "ClassicStartMenu"];
/// Below Quick Access and what syncs files, above This PC.
const PLACE: u32 = 0x42;
/// SFGAO_FOLDER and SFGAO_BROWSABLE: nothing in it, and nothing for dialogs that open files.
pub const ATTRIBUTES: u32 = 0x2800_0000;
/// Windows takes the attributes from the registry, without loading anything.
const FOLDER_VALUE_FLAGS: u32 = 0x28;

pub fn is_on() -> bool {
    Key::open(Root::User, &format!(r"{EXPLORER}\Desktop\NameSpace\{CLASS_TEXT}")).is_ok()
}

/// After an update, the library that was registered is gone.
pub fn keep_registered() {
    let library =
        Key::open(Root::User, &format!(r"{CLASSES}\{CLASS_TEXT}\InprocServer32")).ok().and_then(|k| k.text(""));
    if is_on() && arrive::library().is_ok_and(|l| library.is_none_or(|known| Path::new(&known) != l)) {
        let _ = set(true);
    }
}

pub fn set(on: bool) -> io::Result<()> {
    let result = if on {
        register(CLASSES, CLASS_TEXT, &std::env::current_exe()?, &arrive::library()?)
            .and_then(|()| list(EXPLORER))
            .inspect_err(|_| drop(remove(CLASSES, EXPLORER)))
    } else {
        remove(CLASSES, EXPLORER)
    };
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, null(), null()) };
    result
}

/// Makes the kind of folder known.
pub fn register(classes: &str, class: &str, program: &Path, library: &Path) -> io::Result<()> {
    let root = format!(r"{classes}\{class}");
    let k = Key::create(Root::User, &root)?;
    k.set("", &Value::text(TITLE))?;
    k.set("System.IsPinnedToNameSpaceTree", &Value::number(1))?;
    k.set("SortOrderIndex", &Value::number(PLACE))?;
    let icon = format!("{},0", program.display());
    Key::create(Root::User, &format!(r"{root}\DefaultIcon"))?.set("", &Value::text(&icon))?;
    let k = Key::create(Root::User, &format!(r"{root}\InprocServer32"))?;
    k.set("", &Value::text(&library.display().to_string()))?;
    k.set("ThreadingModel", &Value::text("Apartment"))?;
    let k = Key::create(Root::User, &format!(r"{root}\ShellFolder"))?;
    k.set("Attributes", &Value::number(ATTRIBUTES))?;
    k.set("FolderValueFlags", &Value::number(FOLDER_VALUE_FLAGS))
}

/// Puts it in the list, but not on the desktop, which everything in that list is on as well.
fn list(explorer: &str) -> io::Result<()> {
    for place in NOT_ON_DESKTOP {
        Key::create(Root::User, &format!(r"{explorer}\HideDesktopIcons\{place}"))?
            .set(CLASS_TEXT, &Value::number(1))?;
    }
    Key::create(Root::User, &format!(r"{explorer}\Desktop\NameSpace\{CLASS_TEXT}"))?.set("", &Value::text(TITLE))
}

fn remove(classes: &str, explorer: &str) -> io::Result<()> {
    let result = delete_tree(Root::User, &format!(r"{explorer}\Desktop\NameSpace\{CLASS_TEXT}"));
    for place in NOT_ON_DESKTOP {
        let place = format!(r"{explorer}\HideDesktopIcons\{place}");
        if Key::open(Root::User, &place).is_ok_and(|k| k.number(CLASS_TEXT).is_some()) {
            Key::create(Root::User, &place)?.delete(CLASS_TEXT)?;
            delete_if_empty(Root::User, &place);
        }
    }
    result.and(delete_tree(Root::User, &format!(r"{classes}\{CLASS_TEXT}")))
}

// ---- what it shows

const HOST: &str = "issai-side";
const ID_TABS: u16 = 1;
const ID_SEARCH: u16 = 2;
/// How long Explorer takes to end after its windows are gone, at most.
const ENDING: Duration = Duration::from_secs(2);
/// The theme may have changed.
const WM_LOOK: u32 = WM_APP + 1;

const USAGE: usize = 0;
const CHANGES: usize = 1;

/// The windows in Explorer that are filled, each with what fills it, once that is there.
static FILLED: Mutex<Vec<(isize, isize)>> = Mutex::new(Vec::new());
/// The page that was looked at last.
static LAST: AtomicUsize = AtomicUsize::new(USAGE);

struct Side {
    host: HWND,
    container: HWND,
    pipe: String,
    places: HWND,
    tabs: HWND,
    search: HWND,
    pages: [Cell<HWND>; 2],
    font: Cell<HFONT>,
    dpi: Cell<u32>,
}

thread_local! {
    static SIDE: OnceCell<Side> = const { OnceCell::new() };
}

fn with<T>(f: impl FnOnce(&Side) -> T) -> Option<T> {
    SIDE.with(|s| s.get().map(f))
}

/// Where this thread's pages belong, if it is one that fills a window of Explorer.
pub fn host() -> Option<HWND> {
    with(|s| s.host)
}

/// What a window of Explorer sends when it wants to be filled.
pub fn message() -> u32 {
    static NUMBER: OnceLock<u32> = OnceLock::new();
    *NUMBER.get_or_init(|| unsafe { RegisterWindowMessageW(MESSAGE) })
}

/// Fills a window of Explorer.
pub unsafe fn fill(container: HWND, pipe: &str) {
    let mut filled = FILLED.lock().unwrap();
    if unsafe { IsWindow(container) } == 0 || filled.iter().any(|f| f.0 == container as isize) {
        return;
    }
    filled.push((container as isize, 0));
    let (id, pipe) = (container as isize, pipe.to_string());
    let run = move || {
        let explorer = arrive::Ending::of(id as HWND);
        unsafe { live(id as HWND, pipe) };
        FILLED.lock().unwrap().retain(|f| f.0 != id);
        unsafe { PostMessageW(main_window(), WM_USAGE_CLOSED, 0, 0) };
        // Its windows go with it, so this may be because it failed.
        if explorer.is_some_and(|e| e.is_crash(ENDING)) {
            unsafe { PostMessageW(main_window(), WM_ENTRY_CRASHED, 0, 0) };
        }
    };
    if std::thread::Builder::new().spawn(run).is_err() {
        filled.pop();
    }
}

/// The windows that fill one of Explorer right now.
pub fn all_shown() -> Vec<isize> {
    FILLED.lock().unwrap().iter().map(|f| f.1).filter(|&h| h != 0).collect()
}

/// Whether it fills any window of Explorer, or is about to.
pub fn is_shown() -> bool {
    !FILLED.lock().unwrap().is_empty()
}

/// Explorer's windows are told about a change of Windows' settings, but not what is in them.
pub fn look_again() {
    for host in all_shown() {
        unsafe { PostMessageW(host as HWND, WM_LOOK, 0, 0) };
    }
}

unsafe fn live(container: HWND, pipe: String) {
    unsafe {
        // A window in another has to agree with it on what a pixel is.
        SetThreadDpiAwarenessContext(GetWindowDpiAwarenessContext(container));
        OleInitialize(null());
        theme::begin_thread();
        if create(container, pipe) {
            let mut message: MSG = std::mem::zeroed();
            while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                if is_for_explorer(&message) {
                    PostMessageW(container, message.message, message.wParam, message.lParam);
                    continue;
                }
                if look::translate(&message) {
                    continue;
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            with(|s| {
                DeleteObject(s.font.get());
            });
        }
        OleUninitialize();
    }
}

unsafe fn create(container: HWND, pipe: String) -> bool {
    unsafe {
        let instance = GetModuleHandleW(null());
        let name = wide(HOST);
        let mut class: WNDCLASSW = std::mem::zeroed();
        class.lpfnWndProc = Some(host_proc);
        class.hInstance = instance;
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        class.lpszClassName = name.as_ptr();
        RegisterClassW(&class);
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(container, &mut r);
        let style = WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS;
        let (none, title) = (null_mut(), wide(TITLE));
        let host = CreateWindowExW(
            0,
            name.as_ptr(),
            title.as_ptr(),
            style,
            0,
            0,
            r.right,
            r.bottom,
            container,
            none,
            instance,
            null(),
        );
        if host.is_null() {
            return false;
        }
        let child = |class: &str, text: &str, style: u32, id: u16| {
            let (class, text) = (wide(class), wide(text));
            let (style, id) = (WS_CHILD | WS_VISIBLE | WS_TABSTOP | style, id as usize as HMENU);
            CreateWindowExW(0, class.as_ptr(), text.as_ptr(), style, 0, 0, 0, 0, host, id, instance, null())
        };
        let places = look::places_button(host);
        look::explain(host, &[(places, look::PLACES_TIP)]);
        let tabs = child("SysTabControl32", "", TCS_FIXEDWIDTH, ID_TABS);
        bars::add_tabs(tabs, &["Disk Usage", "What Changed"]);
        SetWindowSubclass(tabs, Some(bars::tabs_proc), 1, 0);
        SetWindowSubclass(tabs, Some(tabs_keys), 2, 0);
        let search = child("BUTTON", "&Search Everything", BS_PUSHBUTTON as u32, ID_SEARCH);
        let pages = [const { Cell::new(null_mut()) }; 2];
        let side =
            Side { host, container, pipe, places, tabs, search, pages, font: Cell::new(null_mut()), dpi: Cell::new(0) };
        SIDE.with(|s| s.set(side).ok().expect("one for each thread"));
        theme::apply(host);
        with(|s| s.apply_dpi());
        // First, as drop-down boxes only take their size while they can be seen.
        ShowWindow(host, SW_SHOWNA);
        with(|s| s.show(LAST.load(Relaxed), None, None));
        let mut filled = FILLED.lock().unwrap();
        if let Some(f) = filled.iter_mut().find(|f| f.0 == container as isize) {
            f.1 = host as isize;
        }
        true
    }
}

/// Keys that mean something to Explorer, such as for going back, which it has no chance to see
/// while the keyboard belongs to a window of this program.
unsafe fn is_for_explorer(message: &MSG) -> bool {
    let key = message.wParam as u16;
    let held = |k: u16| unsafe { GetKeyState(k as i32) } < 0;
    match message.message {
        WM_SYSKEYDOWN => [VK_LEFT, VK_RIGHT, VK_UP, b'D' as u16].contains(&key),
        WM_KEYDOWN if held(VK_CONTROL) => b"ELNTW".contains(&(key as u8)) && key < 256,
        WM_KEYDOWN => key == VK_F4 || key == VK_F11,
        _ => false,
    }
}

/// Shows Disk Usage or What Changed in here, at a folder. False if this is not such a thread.
pub fn show_usage(path: Option<&str>, select: Option<&str>) -> bool {
    with(|s| unsafe { s.show(USAGE, path, select) }).is_some()
}

pub fn show_changes(path: Option<&str>) -> bool {
    with(|s| unsafe { s.show(CHANGES, path, None) }).is_some()
}

/// Goes to a file or folder in the window of Explorer that this is in. False if it is in none.
pub fn reveal(path: &[u16]) -> bool {
    go(path, |w, path| unsafe { w.reveal(path) })
}

pub fn open(folder: &[u16]) -> bool {
    go(folder, |w, path| unsafe { w.open(path) })
}

fn go(path: &[u16], how: fn(&window::Window, &[u16]) -> io::Result<()>) -> bool {
    let Some(root) = with(|s| unsafe { GetAncestor(s.container, GA_ROOT) }) else { return false };
    if !is_explorer(root) {
        return false;
    }
    let path: Vec<u16> = path.iter().copied().take_while(|&c| c != 0).collect();
    // Explorer closes this very page meanwhile, so nothing here may wait for it.
    window::tell(root, move |w| how(w, &path));
    true
}

impl Side {
    /// Only windows of their own are told when the size of a pixel changes.
    unsafe fn resized(&self) {
        unsafe {
            if self.dpi.get() == GetDpiForWindow(self.host) {
                return self.layout();
            }
            self.apply_dpi();
            for page in &self.pages {
                SendMessageW(page.get(), WM_DPICHANGED_AFTERPARENT, 0, 0);
            }
        }
    }

    unsafe fn apply_dpi(&self) {
        unsafe {
            let dpi = GetDpiForWindow(self.host);
            self.dpi.set(dpi);
            let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
            metrics.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
            let (size, to) = (metrics.cbSize, (&raw mut metrics).cast());
            SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, size, to, 0, dpi);
            let font = CreateFontIndirectW(&metrics.lfMessageFont);
            for control in [self.places, self.tabs, self.search] {
                SendMessageW(control, WM_SETFONT, font as WPARAM, 1);
            }
            DeleteObject(self.font.replace(font));
            self.layout();
        }
    }

    unsafe fn layout(&self) {
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(self.host, &mut r);
            let bar = look::bar(self.host, self.font.get());
            let cat = look::button_width(self.places);
            MoveWindow(self.places, bar.gap, bar.top, cat, bar.height, 1);
            let x = bar.gap + cat + bar.gap;
            let button = look::button_width(self.search);
            let tabs = bars::fit_tabs(self.tabs, self.font.get(), bar.below - 1);
            let button_x = (r.right - button - bar.gap).max(x);
            MoveWindow(self.tabs, x, 0, tabs.min(button_x - x), bar.below - 1, 1);
            MoveWindow(self.search, button_x, bar.top, button, bar.height, 1);
            for page in &self.pages {
                MoveWindow(page.get(), 0, bar.below, r.right, (r.bottom - bar.below).max(0), 1);
            }
        }
    }

    unsafe fn show(&self, page: usize, path: Option<&str>, select: Option<&str>) {
        unsafe {
            // The other one is done for now, and lets go of what it had.
            let window = if page == USAGE {
                changes::close();
                usage::open(&self.pipe, path, select, false, false);
                usage::window()
            } else {
                usage::close();
                changes::open(&self.pipe, path, false, false);
                changes::window()
            };
            self.pages[page].set(window.unwrap_or(null_mut()));
            LAST.store(page, Relaxed);
            SendMessageW(self.tabs, TCM_SETCURSEL, page, 0);
            self.layout();
        }
    }

    fn shown(&self) -> usize {
        (unsafe { SendMessageW(self.tabs, TCM_GETCURSEL, 0, 0) } == CHANGES as isize) as usize
    }
}

unsafe extern "system" fn host_proc(window: HWND, number: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if let Some(r) = theme::control_color(window, number, wparam) {
            return r;
        }
        match number {
            WM_ERASEBKGND => {
                if let Some(below) = with(|s| look::bar(window, s.font.get()).below) {
                    return look::erase(window, wparam, below);
                }
            }
            WM_SIZE => {
                with(|s| s.resized());
                return 0;
            }
            WM_LOOK => {
                if theme::refresh() {
                    theme::apply(window);
                    with(|s| {
                        for page in &s.pages {
                            SendMessageW(page.get(), WM_THEMECHANGED, 0, 0);
                        }
                    });
                }
                return 0;
            }
            WM_DPICHANGED_AFTERPARENT => {
                with(|s| s.resized());
                return 0;
            }
            WM_SETFOCUS => {
                with(|s| SetFocus(s.pages[s.shown()].get()));
                return 0;
            }
            WM_NOTIFY if (*(lparam as *const NMHDR)).code == TCN_SELCHANGE => {
                with(|s| s.show(s.shown(), None, None));
                return 0;
            }
            WM_NOTIFY => {
                if let Some(r) = theme::notify(lparam) {
                    return r;
                }
            }
            WM_COMMAND if wparam as u16 == ID_SEARCH => {
                tell_main(COPY_SEARCH, "");
                return 0;
            }
            WM_COMMAND if wparam as u16 == look::ID_PLACES => {
                look::places_menu(window);
                return 0;
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return 0;
            }
            n if n == message() => {
                SetFocus(window);
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(window, number, wparam, lparam)
    }
}

/// From the tabs, Tab leads to what they show.
unsafe extern "system" fn tabs_keys(
    window: HWND,
    number: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if number == WM_KEYDOWN && wparam as u16 == VK_TAB {
        with(|s| unsafe { SetFocus(s.pages[s.shown()].get()) });
        return 0;
    }
    unsafe { DefSubclassProc(window, number, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Scratch;

    #[test]
    fn registers_and_leaves_nothing() {
        let scratch = Scratch::new("side");
        let (classes, explorer) = (format!(r"{}\c", scratch.0), format!(r"{}\e", scratch.0));
        let (program, library) = (Path::new(r"C:\a b\issai-gui.exe"), Path::new(r"C:\a b\issai-explorer.dll"));
        register(&classes, CLASS_TEXT, program, library).unwrap();
        list(&explorer).unwrap();
        let text = |path: &str, name: &str| Key::open(Root::User, path).ok().and_then(|k| k.text(name));
        let class = format!(r"{classes}\{CLASS_TEXT}");
        assert_eq!(text(&class, ""), Some("issai".into()));
        assert_eq!(text(&format!(r"{class}\InprocServer32"), ""), Some(r"C:\a b\issai-explorer.dll".into()));
        assert_eq!(text(&format!(r"{explorer}\Desktop\NameSpace\{CLASS_TEXT}"), ""), Some("issai".into()));
        // Others have their own settings here.
        let hidden = format!(r"{explorer}\HideDesktopIcons\NewStartPanel");
        Key::create(Root::User, &hidden).unwrap().set("{other}", &Value::number(1)).unwrap();
        remove(&classes, &explorer).unwrap();
        assert!(Key::open(Root::User, &class).is_err());
        assert!(Key::open(Root::User, &format!(r"{explorer}\Desktop\NameSpace\{CLASS_TEXT}")).is_err());
        let left = Key::open(Root::User, &hidden).unwrap();
        assert_eq!((left.number(CLASS_TEXT), left.number("{other}")), (None, Some(1)));
        // Once more does no harm.
        remove(&classes, &explorer).unwrap();
    }

    #[test]
    fn names_its_kind_the_same_everywhere() {
        let c = CLASS;
        let d = c.data4;
        let tail: String = d[2..].iter().map(|b| format!("{b:02X}")).collect();
        let text = format!("{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{tail}}}", c.data1, c.data2, c.data3, d[0], d[1]);
        assert_eq!(text, CLASS_TEXT);
    }
}
