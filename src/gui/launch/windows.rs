//! The windows that are open.

use std::ptr::null_mut;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{GUID, HRESULT};

use super::rank::Name;
use crate::com::Object;

const VIRTUAL_DESKTOP_MANAGER: GUID = GUID::from_u128(0xaa509086_5ca9_4c25_8f95_589d3c07b48a);
const IVIRTUAL_DESKTOP_MANAGER: GUID = GUID::from_u128(0xa5cd92ff_29be_454c_8d04_d82879fb3f1b);
/// What Windows itself hides, rather than the program.
const CLOAKED_SHELL: u32 = 2;

pub struct Open {
    pub window: isize,
    pub title: String,
    pub program: String,
    pub name: Name,
    /// The program's, without its extension.
    pub others: Vec<Name>,
    /// On another of Windows' virtual desktops, to which it goes with the window.
    pub is_elsewhere: bool,
}

impl Open {
    fn new(window: HWND, is_elsewhere: bool) -> Self {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(window, &mut pid) };
        let title = unsafe { crate::gui::window_text(window) };
        let program = program(pid).unwrap_or_default();
        let file = program.rsplit('\\').next().unwrap_or_default();
        let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
        let (name, others) = (Name::new(&title), vec![Name::new(stem)]);
        Open { window: window as isize, title, program, name, others, is_elsewhere }
    }
}

#[derive(Default)]
pub struct Windows {
    /// Those that Alt+Tab would show, the last used first.
    pub open: Vec<Open>,
    /// Those that Windows hides, for `elsewhere`.
    pub hidden: Vec<isize>,
}

pub fn list() -> Windows {
    unsafe extern "system" fn each(window: HWND, to: LPARAM) -> windows_sys::core::BOOL {
        unsafe {
            // The desktop is a window, too.
            let wanted = IsWindowVisible(window) != 0
                && GetWindow(window, GW_OWNER).is_null()
                && GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW == 0
                && GetWindowTextLengthW(window) > 0
                && window != GetShellWindow();
            if !wanted {
                return 1;
            }
            let out = &mut *(to as *mut Windows);
            let mut cloaked = 0u32;
            DwmGetWindowAttribute(window, DWMWA_CLOAKED as u32, (&raw mut cloaked).cast(), 4);
            match cloaked {
                0 => out.open.push(Open::new(window, false)),
                CLOAKED_SHELL => out.hidden.push(window as isize),
                _ => {}
            }
        }
        1
    }
    let mut out = Windows::default();
    unsafe { EnumWindows(Some(each), &raw mut out as LPARAM) };
    out
}

/// Which of the hidden ones are on other virtual desktops. Explorer is what knows, so this takes as
/// long as it does to answer.
pub fn elsewhere(hidden: &[isize]) -> Vec<Open> {
    let desktops = Desktops::new();
    let windows = hidden.iter().map(|&w| w as HWND);
    windows.filter(|&w| desktops.is_elsewhere(w)).map(|w| Open::new(w, true)).collect()
}

/// What Windows tells of its virtual desktops, if it does.
struct Desktops(Option<Object>);

impl Desktops {
    fn new() -> Self {
        let manager = Object::from_call(|out| unsafe {
            CoCreateInstance(&VIRTUAL_DESKTOP_MANAGER, null_mut(), CLSCTX_INPROC_SERVER, &IVIRTUAL_DESKTOP_MANAGER, out)
        });
        Self(manager.ok())
    }

    /// Whether a window is on one that is not shown. Apps that Windows put to sleep are hidden in
    /// the same way, but on none.
    fn is_elsewhere(&self, window: HWND) -> bool {
        const IS_ON_CURRENT: usize = 3;
        const DESKTOP_OF: usize = 4;
        type IsOnCurrent =
            unsafe extern "system" fn(*mut std::ffi::c_void, HWND, *mut windows_sys::core::BOOL) -> HRESULT;
        type DesktopOf = unsafe extern "system" fn(*mut std::ffi::c_void, HWND, *mut GUID) -> HRESULT;
        let Some(manager) = &self.0 else { return false };
        unsafe {
            let is_on_current: IsOnCurrent = std::mem::transmute(manager.method(IS_ON_CURRENT));
            let desktop_of: DesktopOf = std::mem::transmute(manager.method(DESKTOP_OF));
            let (mut current, mut desktop) = (1, GUID::from_u128(0));
            is_on_current(manager.0, window, &mut current) >= 0
                && current == 0
                && desktop_of(manager.0, window, &mut desktop) >= 0
                && (desktop.data1, desktop.data2, desktop.data3) != (0, 0, 0)
        }
    }
}

fn program(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let (mut path, mut len) = ([0u16; 1024], 1024);
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len);
        CloseHandle(process);
        (ok != 0).then(|| String::from_utf16_lossy(&path[..len as usize]))
    }
}
