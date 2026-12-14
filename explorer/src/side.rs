//! issai's entry in the list on the left side of Explorer's windows.
//!
//! To Explorer it is a folder with nothing in it, and with a view of its own. That view is only an
//! empty window, in which issai's window program shows what it has to show. So all of it runs over
//! there, and Explorer neither waits for it nor suffers from what goes wrong with it.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

use issai::com::Object;
use issai::gui::integrate::side::{ATTRIBUTES, CLASS, CONTAINER, MESSAGE, PROGRAM};
use issai::gui::theme::is_windows_dark;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::UI::Shell::Common::{ITEMIDLIST, STRRET, STRRET_WSTR};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{GUID, HRESULT, w};

use crate::{BUSY, Inside, careful};

const UNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const CLASS_FACTORY: GUID = GUID::from_u128(0x00000001_0000_0000_c000_000000000046);
const PERSIST: GUID = GUID::from_u128(0x0000010c_0000_0000_c000_000000000046);
const PERSIST_FOLDER: GUID = GUID::from_u128(0x000214ea_0000_0000_c000_000000000046);
const PERSIST_FOLDER_2: GUID = GUID::from_u128(0x1ac3d9f0_175c_11d1_95be_00609797ea4f);
const SHELL_FOLDER: GUID = GUID::from_u128(0x000214e6_0000_0000_c000_000000000046);
const OLE_WINDOW: GUID = GUID::from_u128(0x00000114_0000_0000_c000_000000000046);
const SHELL_VIEW: GUID = GUID::from_u128(0x000214e3_0000_0000_c000_000000000046);

type Raw = *mut c_void;
type Id = *const ITEMIDLIST;

fn same(a: &GUID, b: &GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

// ---- what every object here has

/// The start of each object, so that the first three methods can be the same for all.
#[repr(C)]
struct Head {
    table: *const c_void,
    /// Of a folder, which is two things in one.
    second: *const c_void,
    uses: AtomicU32,
    free: unsafe fn(Raw),
    _inside: Inside,
}

impl Head {
    fn new(table: *const c_void, second: *const c_void, free: unsafe fn(Raw)) -> Self {
        Self { table, second, uses: AtomicU32::new(1), free, _inside: Inside::enter() }
    }
}

unsafe fn free<T>(object: Raw) {
    drop(unsafe { Box::from_raw(object as *mut T) });
}

unsafe extern "system" fn add_ref(this: Raw) -> u32 {
    unsafe { (*(this as *const Head)).uses.fetch_add(1, SeqCst) + 1 }
}

unsafe extern "system" fn release(this: Raw) -> u32 {
    let _inside = Inside::enter();
    unsafe {
        let head = this as *const Head;
        let left = (*head).uses.fetch_sub(1, SeqCst) - 1;
        if left == 0 {
            let free = (*head).free;
            careful((), || free(this));
        }
        left
    }
}

/// Answers for an object that is all of `known`.
unsafe fn offer(this: Raw, known: &[GUID], wanted: *const GUID, out: *mut Raw) -> HRESULT {
    unsafe {
        if out.is_null() || wanted.is_null() {
            return E_POINTER;
        }
        *out = null_mut();
        if same(&*wanted, &UNKNOWN) || known.iter().any(|k| same(k, &*wanted)) {
            add_ref(this);
            *out = this;
            return S_OK;
        }
        E_NOINTERFACE
    }
}

/// Methods that Explorer can do without, for each number of things they are given.
macro_rules! refuse {
    ($($name:ident($($argument:ty),*);)*) => {
        $(unsafe extern "system" fn $name(_: Raw $(, _: $argument)*) -> HRESULT { E_NOTIMPL })*
    };
}

refuse! {
    refuse_1(usize);
    refuse_2(usize, usize);
    refuse_3(usize, usize, usize);
    refuse_5(usize, usize, usize, usize, usize);
    refuse_6(usize, usize, usize, usize, usize, usize);
}

// ---- making the folder

#[repr(C)]
struct FactoryTable {
    query: unsafe extern "system" fn(Raw, *const GUID, *mut Raw) -> HRESULT,
    add_ref: unsafe extern "system" fn(Raw) -> u32,
    release: unsafe extern "system" fn(Raw) -> u32,
    create: unsafe extern "system" fn(Raw, Raw, *const GUID, *mut Raw) -> HRESULT,
    lock: unsafe extern "system" fn(Raw, i32) -> HRESULT,
}

static FACTORY: FactoryTable = FactoryTable { query: factory_query, add_ref, release, create, lock };

unsafe extern "system" fn factory_query(this: Raw, wanted: *const GUID, out: *mut Raw) -> HRESULT {
    unsafe { offer(this, &[CLASS_FACTORY], wanted, out) }
}

unsafe extern "system" fn create(_: Raw, outer: Raw, wanted: *const GUID, out: *mut Raw) -> HRESULT {
    if !outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    careful(E_FAIL, || unsafe {
        let head = Head::new((&raw const FOLDER).cast(), (&raw const PERSISTED).cast(), free::<Folder>);
        let folder = Box::into_raw(Box::new(Folder { head, place: null_mut() })) as Raw;
        let result = folder_query(folder, wanted, out);
        release(folder);
        result
    })
}

unsafe extern "system" fn lock(_: Raw, on: i32) -> HRESULT {
    if on != 0 {
        BUSY.fetch_add(1, SeqCst)
    } else {
        BUSY.fetch_sub(1, SeqCst)
    };
    S_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(class: *const GUID, wanted: *const GUID, out: *mut Raw) -> HRESULT {
    careful(E_FAIL, || unsafe {
        if class.is_null() || out.is_null() {
            return E_POINTER;
        }
        // Tests have their own number for it.
        if (*class).data1 != CLASS.data1 {
            *out = null_mut();
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let head = Head::new((&raw const FACTORY).cast(), null(), free::<Head>);
        let factory = Box::into_raw(Box::new(head)) as Raw;
        let result = factory_query(factory, wanted, out);
        release(factory);
        result
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if BUSY.load(SeqCst) == 0 { S_OK } else { S_FALSE }
}

// ---- the folder

#[repr(C)]
struct Folder {
    head: Head,
    /// Where Explorer keeps it.
    place: *mut ITEMIDLIST,
}

impl Drop for Folder {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(self.place.cast_const().cast()) };
    }
}

#[repr(C)]
struct FolderTable {
    query: unsafe extern "system" fn(Raw, *const GUID, *mut Raw) -> HRESULT,
    add_ref: unsafe extern "system" fn(Raw) -> u32,
    release: unsafe extern "system" fn(Raw) -> u32,
    parse: unsafe extern "system" fn(Raw, usize, usize, usize, usize, usize, usize) -> HRESULT,
    enumerate: unsafe extern "system" fn(Raw, HWND, u32, *mut Raw) -> HRESULT,
    bind: unsafe extern "system" fn(Raw, Id, Raw, *const GUID, *mut Raw) -> HRESULT,
    bind_storage: unsafe extern "system" fn(Raw, Id, Raw, *const GUID, *mut Raw) -> HRESULT,
    compare: unsafe extern "system" fn(Raw, LPARAM, Id, Id) -> HRESULT,
    create_view: unsafe extern "system" fn(Raw, HWND, *const GUID, *mut Raw) -> HRESULT,
    attributes: unsafe extern "system" fn(Raw, u32, *const Id, *mut u32) -> HRESULT,
    ui_object: unsafe extern "system" fn(Raw, usize, usize, usize, usize, usize, *mut Raw) -> HRESULT,
    name: unsafe extern "system" fn(Raw, Id, u32, *mut STRRET) -> HRESULT,
    rename: unsafe extern "system" fn(Raw, usize, usize, usize, usize, usize) -> HRESULT,
}

static FOLDER: FolderTable = FolderTable {
    query: folder_query,
    add_ref,
    release,
    parse: refuse_6,
    enumerate,
    bind,
    bind_storage: bind,
    compare,
    create_view,
    attributes,
    ui_object,
    name,
    rename: refuse_5,
};

#[repr(C)]
struct PersistTable {
    query: unsafe extern "system" fn(Raw, *const GUID, *mut Raw) -> HRESULT,
    add_ref: unsafe extern "system" fn(Raw) -> u32,
    release: unsafe extern "system" fn(Raw) -> u32,
    class: unsafe extern "system" fn(Raw, *mut GUID) -> HRESULT,
    initialize: unsafe extern "system" fn(Raw, Id) -> HRESULT,
    place: unsafe extern "system" fn(Raw, *mut *mut ITEMIDLIST) -> HRESULT,
}

static PERSISTED: PersistTable = PersistTable {
    query: persist_query,
    add_ref: persist_add_ref,
    release: persist_release,
    class: persist_class,
    initialize,
    place,
};

unsafe extern "system" fn folder_query(this: Raw, wanted: *const GUID, out: *mut Raw) -> HRESULT {
    unsafe {
        let result = offer(this, &[SHELL_FOLDER], wanted, out);
        if result != E_NOINTERFACE || ![PERSIST, PERSIST_FOLDER, PERSIST_FOLDER_2].iter().any(|k| same(k, &*wanted)) {
            return result;
        }
        add_ref(this);
        *out = (this as *mut *const c_void).add(1).cast();
        S_OK
    }
}

/// The folder, from what Explorer has of it as something that knows its place.
unsafe fn folder_of(second: Raw) -> Raw {
    unsafe { (second as *mut *const c_void).sub(1).cast() }
}

unsafe extern "system" fn persist_query(this: Raw, wanted: *const GUID, out: *mut Raw) -> HRESULT {
    unsafe { folder_query(folder_of(this), wanted, out) }
}

unsafe extern "system" fn persist_add_ref(this: Raw) -> u32 {
    unsafe { add_ref(folder_of(this)) }
}

unsafe extern "system" fn persist_release(this: Raw) -> u32 {
    unsafe { release(folder_of(this)) }
}

unsafe extern "system" fn persist_class(_: Raw, out: *mut GUID) -> HRESULT {
    unsafe { *out = CLASS };
    S_OK
}

unsafe extern "system" fn initialize(this: Raw, at: Id) -> HRESULT {
    careful(E_FAIL, || unsafe {
        let folder = &mut *(folder_of(this) as *mut Folder);
        CoTaskMemFree(std::mem::replace(&mut folder.place, ILClone(at)).cast_const().cast());
        S_OK
    })
}

unsafe extern "system" fn place(this: Raw, out: *mut *mut ITEMIDLIST) -> HRESULT {
    careful(E_FAIL, || unsafe {
        let folder = &*(folder_of(this) as *const Folder);
        *out = if folder.place.is_null() { null_mut() } else { ILClone(folder.place) };
        if (*out).is_null() { S_FALSE } else { S_OK }
    })
}

unsafe extern "system" fn enumerate(_: Raw, _: HWND, _: u32, out: *mut Raw) -> HRESULT {
    // There is nothing in it.
    unsafe { *out = null_mut() };
    S_FALSE
}

unsafe extern "system" fn bind(_: Raw, _: Id, _: Raw, _: *const GUID, out: *mut Raw) -> HRESULT {
    unsafe { *out = null_mut() };
    E_NOINTERFACE
}

unsafe extern "system" fn compare(_: Raw, _: LPARAM, _: Id, _: Id) -> HRESULT {
    S_OK
}

unsafe extern "system" fn attributes(_: Raw, count: u32, _: *const Id, out: *mut u32) -> HRESULT {
    if count == 0 {
        unsafe { *out &= ATTRIBUTES };
    }
    S_OK
}

unsafe extern "system" fn ui_object(
    _: Raw,
    _: usize,
    _: usize,
    _: usize,
    _: usize,
    _: usize,
    out: *mut Raw,
) -> HRESULT {
    unsafe { *out = null_mut() };
    E_NOINTERFACE
}

unsafe extern "system" fn name(_: Raw, _: Id, _: u32, out: *mut STRRET) -> HRESULT {
    careful(E_FAIL, || unsafe {
        (*out).uType = STRRET_WSTR as u32;
        SHStrDupW(w!("issai"), &mut (*out).Anonymous.pOleStr)
    })
}

unsafe extern "system" fn create_view(_: Raw, _: HWND, wanted: *const GUID, out: *mut Raw) -> HRESULT {
    careful(E_FAIL, || unsafe {
        *out = null_mut();
        if !same(&*wanted, &SHELL_VIEW) {
            return E_NOINTERFACE;
        }
        let head = Head::new((&raw const VIEW).cast(), null(), free::<View>);
        let view = View { head, window: null_mut(), browser: None, settings: std::mem::zeroed() };
        *out = Box::into_raw(Box::new(view)).cast();
        S_OK
    })
}

// ---- its view

#[repr(C)]
struct View {
    head: Head,
    window: HWND,
    /// Of Explorer.
    browser: Option<Object>,
    settings: FOLDERSETTINGS,
}

#[repr(C)]
struct ViewTable {
    query: unsafe extern "system" fn(Raw, *const GUID, *mut Raw) -> HRESULT,
    add_ref: unsafe extern "system" fn(Raw) -> u32,
    release: unsafe extern "system" fn(Raw) -> u32,
    window: unsafe extern "system" fn(Raw, *mut HWND) -> HRESULT,
    help: unsafe extern "system" fn(Raw, usize) -> HRESULT,
    translate: unsafe extern "system" fn(Raw, *const MSG) -> HRESULT,
    enable: unsafe extern "system" fn(Raw, usize) -> HRESULT,
    activate: unsafe extern "system" fn(Raw, u32) -> HRESULT,
    refresh: unsafe extern "system" fn(Raw) -> HRESULT,
    create: unsafe extern "system" fn(Raw, Raw, *const FOLDERSETTINGS, Raw, *const RECT, *mut HWND) -> HRESULT,
    destroy: unsafe extern "system" fn(Raw) -> HRESULT,
    info: unsafe extern "system" fn(Raw, *mut FOLDERSETTINGS) -> HRESULT,
    pages: unsafe extern "system" fn(Raw, usize, usize, usize) -> HRESULT,
    save: unsafe extern "system" fn(Raw) -> HRESULT,
    select: unsafe extern "system" fn(Raw, usize, usize) -> HRESULT,
    object: unsafe extern "system" fn(Raw, u32, *const GUID, *mut Raw) -> HRESULT,
}

static VIEW: ViewTable = ViewTable {
    query: view_query,
    add_ref,
    release,
    window: view_window,
    help: refuse_1,
    translate,
    enable: refuse_1,
    activate,
    refresh: view_nothing,
    create: create_window,
    destroy,
    info,
    pages: refuse_3,
    save: view_nothing,
    select: refuse_2,
    object,
};

unsafe extern "system" fn view_query(this: Raw, wanted: *const GUID, out: *mut Raw) -> HRESULT {
    unsafe { offer(this, &[SHELL_VIEW, OLE_WINDOW], wanted, out) }
}

unsafe extern "system" fn view_window(this: Raw, out: *mut HWND) -> HRESULT {
    unsafe { *out = (*(this as *const View)).window };
    S_OK
}

unsafe extern "system" fn translate(_: Raw, _: *const MSG) -> HRESULT {
    // Not a key for here.
    S_FALSE
}

unsafe extern "system" fn view_nothing(_: Raw) -> HRESULT {
    S_OK
}

unsafe extern "system" fn activate(this: Raw, _: u32) -> HRESULT {
    type Active = unsafe extern "system" fn(Raw, Raw) -> HRESULT;
    careful(S_OK, || unsafe {
        if let Some(browser) = &(*(this as *const View)).browser {
            let active: Active = std::mem::transmute(browser.method(16));
            active(browser.0, this);
        }
        S_OK
    })
}

unsafe extern "system" fn info(this: Raw, out: *mut FOLDERSETTINGS) -> HRESULT {
    unsafe { *out = (*(this as *const View)).settings };
    S_OK
}

unsafe extern "system" fn object(_: Raw, _: u32, _: *const GUID, out: *mut Raw) -> HRESULT {
    unsafe { *out = null_mut() };
    E_NOINTERFACE
}

unsafe extern "system" fn create_window(
    this: Raw,
    _: Raw,
    settings: *const FOLDERSETTINGS,
    browser: Raw,
    area: *const RECT,
    out: *mut HWND,
) -> HRESULT {
    type GetWindow = unsafe extern "system" fn(Raw, *mut HWND) -> HRESULT;
    type AddRef = unsafe extern "system" fn(Raw) -> u32;
    careful(E_FAIL, || unsafe {
        let view = &mut *(this as *mut View);
        *out = null_mut();
        if browser.is_null() || !view.window.is_null() {
            return E_UNEXPECTED;
        }
        // Released when it goes.
        let browser = std::mem::ManuallyDrop::new(Object(browser));
        let add_ref: AddRef = std::mem::transmute(browser.method(1));
        add_ref(browser.0);
        let browser = std::mem::ManuallyDrop::into_inner(browser);
        let get: GetWindow = std::mem::transmute(browser.method(3));
        let mut parent = null_mut();
        if get(browser.0, &mut parent) < 0 {
            return E_FAIL;
        }
        view.browser = Some(browser);
        view.settings = *settings;
        let r = *area;
        let mut class: WNDCLASSW = std::mem::zeroed();
        class.lpfnWndProc = Some(container);
        class.lpszClassName = CONTAINER;
        class.hInstance = here();
        class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        RegisterClassW(&class);
        let style = WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN | WS_CLIPSIBLINGS;
        let (width, height) = (r.right - r.left, r.bottom - r.top);
        let (none, class) = (null_mut(), class.hInstance);
        view.window =
            CreateWindowExW(0, CONTAINER, null(), style, r.left, r.top, width, height, parent, none, class, null());
        if view.window.is_null() {
            return E_FAIL;
        }
        *out = view.window;
        S_OK
    })
}

unsafe extern "system" fn destroy(this: Raw) -> HRESULT {
    careful(E_FAIL, || unsafe {
        let view = &mut *(this as *mut View);
        let window = std::mem::replace(&mut view.window, null_mut());
        view.browser = None;
        if !window.is_null() {
            DestroyWindow(window);
            // Otherwise the next one could end up with the code of a library that is gone.
            UnregisterClassW(CONTAINER, here());
        }
        S_OK
    })
}

// ---- the empty window

const ASKING: usize = 1;
const AGAIN_MS: u32 = 700;
/// Like the rest of Explorer when that is dark.
const DARK: COLORREF = 0x0019_1919;
const PALE: COLORREF = 0x00A0_A0A0;

fn here() -> HMODULE {
    let mut module = null_mut();
    let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    unsafe { GetModuleHandleExW(flags, here as *const () as *const u16, &mut module) };
    module
}

/// Asks issai's window program to show itself in here, which starts that if needed.
unsafe fn ask(window: HWND, may_start: bool) {
    unsafe {
        let program = FindWindowW(PROGRAM, null());
        if !program.is_null() {
            PostMessageW(program, RegisterWindowMessageW(MESSAGE), window as usize, 0);
            return;
        }
        if may_start {
            let mut path = [0u16; 1024];
            let length = GetModuleFileNameW(here(), path.as_mut_ptr(), path.len() as u32) as usize;
            let own = String::from_utf16_lossy(&path[..length.min(path.len())]);
            let Some((folder, _)) = own.rsplit_once('\\') else { return };
            let program: Vec<u16> = format!("{folder}\\issai-gui.exe").encode_utf16().chain([0]).collect();
            ShellExecuteW(null_mut(), null(), program.as_ptr(), w!("--background"), null(), SW_SHOWNORMAL);
        }
    }
}

unsafe extern "system" fn container(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let handled = careful(None, || unsafe {
        let inner = || GetWindow(window, GW_CHILD);
        match message {
            WM_CREATE => {
                ask(window, true);
                // It may only just start.
                SetTimer(window, ASKING, AGAIN_MS, None);
            }
            WM_TIMER if wparam == ASKING => {
                match inner().is_null() {
                    true => ask(window, false),
                    false => drop(KillTimer(window, ASKING)),
                }
                return Some(0);
            }
            WM_SIZE => {
                let (width, height) = (lparam as i32 & 0xFFFF, (lparam >> 16) as i32 & 0xFFFF);
                // Never waits for the other program.
                let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
                SetWindowPos(inner(), null_mut(), 0, 0, width, height, flags);
                InvalidateRect(window, null(), 1);
                return Some(0);
            }
            WM_SETFOCUS => {
                PostMessageW(inner(), RegisterWindowMessageW(MESSAGE), 0, 0);
                return Some(0);
            }
            WM_PAINT => {
                let mut paint: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(window, &mut paint);
                if inner().is_null() {
                    let mut area: RECT = std::mem::zeroed();
                    GetClientRect(window, &mut area);
                    let dark = is_windows_dark();
                    let color = if dark { DARK } else { GetSysColor(COLOR_WINDOW) };
                    let brush = CreateSolidBrush(color);
                    FillRect(dc, &area, brush);
                    DeleteObject(brush);
                    SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
                    SetTextColor(dc, if dark { PALE } else { GetSysColor(COLOR_GRAYTEXT) });
                    SetBkMode(dc, TRANSPARENT as i32);
                    let how = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
                    DrawTextW(dc, w!("Opening issai..."), -1, &mut area, how);
                    // It may have been filled before, until issai was updated.
                    SetTimer(window, ASKING, AGAIN_MS, None);
                }
                EndPaint(window, &paint);
                return Some(0);
            }
            WM_ERASEBKGND => return Some(1),
            _ => {}
        }
        None
    });
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(window, message, wparam, lparam) })
}
