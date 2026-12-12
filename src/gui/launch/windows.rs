//! The windows that are open.

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::rank::Name;

pub struct Open {
    pub window: isize,
    pub title: String,
    pub program: String,
    pub name: Name,
    /// The program's, without its extension.
    pub others: Vec<Name>,
}

/// Those that Alt+Tab would show, the last used first.
pub fn list() -> Vec<Open> {
    unsafe extern "system" fn each(window: HWND, to: LPARAM) -> windows_sys::core::BOOL {
        unsafe {
            let wanted = IsWindowVisible(window) != 0
                && GetWindow(window, GW_OWNER).is_null()
                && GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW == 0
                && GetWindowTextLengthW(window) > 0;
            if !wanted {
                return 1;
            }
            // On another desktop, or an app that Windows put to sleep.
            let mut cloaked = 0u32;
            DwmGetWindowAttribute(window, DWMWA_CLOAKED as u32, (&raw mut cloaked).cast(), 4);
            // The desktop is a window, too.
            if cloaked != 0 || window == GetShellWindow() {
                return 1;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(window, &mut pid);
            let title = crate::gui::window_text(window);
            let program = program(pid).unwrap_or_default();
            let file = program.rsplit('\\').next().unwrap_or_default();
            let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
            let (name, others) = (Name::new(&title), vec![Name::new(stem)]);
            let out = &mut *(to as *mut Vec<Open>);
            out.push(Open { window: window as isize, title, program, name, others });
        }
        1
    }
    let mut out: Vec<Open> = Vec::new();
    unsafe { EnumWindows(Some(each), &raw mut out as LPARAM) };
    out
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
