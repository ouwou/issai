//! What issai adds to Windows Explorer. Everything here is off unless the user turns it on.

pub mod arrive;
pub mod menu;
pub mod side;
pub mod window;

use std::cell::Cell;
use std::ptr::null_mut;

use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent, WINEVENTPROC};
use windows_sys::Win32::UI::WindowsAndMessaging::{EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT};

/// Calls `told` in this thread with each window that comes to the front, or no longer. Nothing of
/// this runs in other programs.
pub unsafe fn follow(
    on: bool,
    told: unsafe extern "system" fn(HWINEVENTHOOK, u32, *mut std::ffi::c_void, i32, i32, u32, u32),
) {
    thread_local! {
        static HOOK: Cell<isize> = const { Cell::new(0) };
    }
    let is_on = HOOK.get() != 0;
    if on == is_on {
        return;
    }
    let told: WINEVENTPROC = Some(told);
    let front = EVENT_SYSTEM_FOREGROUND;
    unsafe {
        match on {
            true => HOOK.set(SetWinEventHook(front, front, null_mut(), told, 0, 0, WINEVENT_OUTOFCONTEXT) as isize),
            false => {
                UnhookWinEvent(HOOK.replace(0) as HWINEVENTHOOK);
            }
        }
    }
}

/// Takes all of it out of Windows again. What is inside Explorer leaves with the window program.
pub fn remove() {
    for (is_on, set) in [(menu::is_on(), menu::set as fn(bool) -> _), (side::is_on(), side::set)] {
        if is_on && let Err(e) = set(false) {
            println!("could not take issai out of Windows Explorer: {e}");
        }
    }
}

/// The start of a search in everything below a folder, or everywhere for an empty one.
pub fn search_in(folder: &str) -> String {
    let folder = folder.trim_end_matches('\\');
    if folder.is_empty() { String::new() } else { format!("in:\"{folder}\\\" ") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_in_folders() {
        assert_eq!(search_in(r"C:\Program Files"), "in:\"C:\\Program Files\\\" ");
        assert_eq!(search_in("C:\\"), "in:\"C:\\\" ");
        assert_eq!(search_in(""), "");
    }
}
