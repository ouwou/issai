//! Win+S and Win+E, taken over from Windows when the user chose so in the options.
//!
//! Windows keeps those keys for itself, so they cannot be registered as hotkeys. A keyboard hook
//! sees them first instead, on a thread of its own: Windows drops a hook that is slow to answer,
//! and the window's thread is sometimes busy. While issai is not running, Windows has them back.

use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::Relaxed};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Sent to the window with the key, `S` or `E`, in `wparam`.
pub const WM_WIN_KEY: u32 = WM_APP + 40;

static TARGET: AtomicIsize = AtomicIsize::new(0);
static SEARCH: AtomicBool = AtomicBool::new(false);
static FILES: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
/// The key taken, so that its repeats and its release are taken too.
static TAKEN: AtomicU32 = AtomicU32::new(0);
/// Marks the key presses made here, which the hook lets through.
const OWN: usize = 0x6973_7361;
/// A key that no keyboard has and nothing acts on.
const NOTHING: VIRTUAL_KEY = 0xFF;

/// Which keys `window` gets from now on.
pub fn set(window: HWND, search: bool, files: bool) {
    TARGET.store(window as isize, Relaxed);
    SEARCH.store(search, Relaxed);
    FILES.store(files, Relaxed);
    if (search || files) && !STARTED.swap(true, Relaxed) {
        std::thread::spawn(watch);
    }
}

fn watch() {
    unsafe {
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), GetModuleHandleW(std::ptr::null()), 0);
        if hook.is_null() {
            STARTED.store(false, Relaxed);
            return;
        }
        // The hook is called through this thread's messages.
        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&message);
        }
        UnhookWindowsHookEx(hook);
    }
}

/// Whether a Windows key is down, and no other modifier: Win+Shift+S takes a screenshot.
fn windows_key_alone() -> bool {
    let down = |k: VIRTUAL_KEY| unsafe { GetAsyncKeyState(k as i32) } < 0;
    (down(VK_LWIN) || down(VK_RWIN)) && !down(VK_SHIFT) && !down(VK_CONTROL) && !down(VK_MENU)
}

fn wanted(key: u32) -> bool {
    match key {
        k if k == b'S' as u32 => SEARCH.load(Relaxed),
        k if k == b'E' as u32 => FILES.load(Relaxed),
        _ => false,
    }
}

/// Windows opens the Start menu when the Windows key is let go with no other key pressed in
/// between. The key taken never reached it, so another one, which does nothing, takes its place.
/// Pressing it also lets issai bring its window to the front.
unsafe fn press_nothing() {
    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: NOTHING, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: OWN } },
    };
    let inputs = [key(0), key(KEYEVENTF_KEYUP)];
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 {
            let k = &*(lparam as *const KBDLLHOOKSTRUCT);
            let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            if k.dwExtraInfo != OWN && k.vkCode != 0 {
                if TAKEN.load(Relaxed) == k.vkCode {
                    if !down {
                        TAKEN.store(0, Relaxed);
                    }
                    return 1;
                }
                if down && wanted(k.vkCode) && windows_key_alone() {
                    TAKEN.store(k.vkCode, Relaxed);
                    press_nothing();
                    PostMessageW(TARGET.load(Relaxed) as HWND, WM_WIN_KEY, k.vkCode as WPARAM, 0);
                    return 1;
                }
            }
        }
        CallNextHookEx(null_mut(), code, wparam, lparam)
    }
}
