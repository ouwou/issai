//! Win+S, Win+E and Ctrl+Shift+Esc, taken over from Windows when the user chose so in the options.
//!
//! Windows keeps those keys for itself, so they cannot be registered as hotkeys. A keyboard hook
//! sees them first instead, on a thread of its own: Windows drops a hook that is slow to answer,
//! and the window's thread is sometimes busy. While issai is not running, Windows has them back.

use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::Relaxed, Ordering::SeqCst};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Sent to the window with the key, `S`, `E`, Escape or the space bar, in `wparam`.
pub const WM_WIN_KEY: u32 = WM_APP + 40;

/// Sent to the hook's thread when a key came late. Windows stops calling a hook after some of
/// those without a word, so it is set anew.
const WM_LATE: u32 = WM_APP + 41;
/// Milliseconds. Windows waits for 300, or a second at most.
const LATE: u32 = 250;

static TARGET: AtomicIsize = AtomicIsize::new(0);
static SEARCH: AtomicBool = AtomicBool::new(false);
static FILES: AtomicBool = AtomicBool::new(false);
static TASKS: AtomicBool = AtomicBool::new(false);
/// The window that gets Alt+Space, or 0.
static LAUNCHER: AtomicIsize = AtomicIsize::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
/// The hook's thread while it takes messages, or 0.
static THREAD: AtomicU32 = AtomicU32::new(0);
/// The key taken, so that its repeats and its release are taken too.
static TAKEN: AtomicU32 = AtomicU32::new(0);
/// Marks the key presses made here, which the hook lets through.
const OWN: usize = 0x6973_7361;
/// A key that no keyboard has and nothing acts on.
const NOTHING: VIRTUAL_KEY = 0xFF;

/// Which keys `window` gets from now on.
pub fn set(window: HWND, search: bool, files: bool, tasks: bool) {
    TARGET.store(window as isize, Relaxed);
    SEARCH.store(search, SeqCst);
    FILES.store(files, SeqCst);
    TASKS.store(tasks, SeqCst);
    start_or_stop();
}

/// `window` gets Alt+Space from now on, even where another program has registered it. Null leaves
/// it alone again.
pub fn set_launcher(window: HWND) {
    LAUNCHER.store(window as isize, SeqCst);
    start_or_stop();
}

fn is_any_wanted() -> bool {
    [&SEARCH, &FILES, &TASKS].iter().any(|k| k.load(SeqCst)) || LAUNCHER.load(SeqCst) != 0
}

/// Without any key to take, no key pressed anywhere has to go through here.
fn start_or_stop() {
    if !is_any_wanted() {
        let thread = THREAD.load(SeqCst);
        if thread != 0 {
            unsafe { PostThreadMessageW(thread, WM_QUIT, 0, 0) };
        }
    } else if !STARTED.swap(true, SeqCst) {
        std::thread::spawn(|| {
            // Again if a key was wanted once more just as it ended.
            while watch() && is_any_wanted() && !STARTED.swap(true, SeqCst) {}
        });
    }
}

/// Watches the keyboard until no key is wanted any more. Whether it could.
fn watch() -> bool {
    unsafe {
        // Every key waits for this, so it must not wait for other programs. It takes no time.
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        let set = || SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), GetModuleHandleW(std::ptr::null()), 0);
        let mut hook = set();
        if hook.is_null() {
            STARTED.store(false, SeqCst);
            return false;
        }
        // The hook is called through this thread's messages.
        let mut message: MSG = std::mem::zeroed();
        PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE);
        THREAD.store(GetCurrentThreadId(), SeqCst);
        while is_any_wanted() {
            if GetMessageW(&mut message, null_mut(), 0, 0) <= 0 {
                continue;
            }
            if message.message == WM_LATE {
                UnhookWindowsHookEx(hook);
                hook = set();
            }
            DispatchMessageW(&message);
        }
        UnhookWindowsHookEx(hook);
        THREAD.store(0, SeqCst);
        TAKEN.store(0, SeqCst);
        STARTED.store(false, SeqCst);
        true
    }
}

fn is_down(key: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(key as i32) < 0 }
}

/// Whether a Windows key is down, and no other modifier: Win+Shift+S takes a screenshot.
fn windows_key_alone() -> bool {
    (is_down(VK_LWIN) || is_down(VK_RWIN)) && !is_down(VK_SHIFT) && !is_down(VK_CONTROL) && !is_down(VK_MENU)
}

fn control_shift_alone() -> bool {
    is_down(VK_CONTROL) && is_down(VK_SHIFT) && !is_down(VK_MENU) && !is_down(VK_LWIN) && !is_down(VK_RWIN)
}

/// AltGr is Ctrl and Alt.
fn alt_alone() -> bool {
    is_down(VK_MENU) && !is_down(VK_SHIFT) && !is_down(VK_CONTROL) && !is_down(VK_LWIN) && !is_down(VK_RWIN)
}

fn wanted(key: u32) -> bool {
    match key {
        k if k == b'S' as u32 => SEARCH.load(Relaxed) && windows_key_alone(),
        k if k == b'E' as u32 => FILES.load(Relaxed) && windows_key_alone(),
        k if k == VK_ESCAPE as u32 => TASKS.load(Relaxed) && control_shift_alone(),
        k if k == VK_SPACE as u32 => LAUNCHER.load(Relaxed) != 0 && alt_alone(),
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
            // Keys that programs press can have any time.
            let late = GetTickCount().wrapping_sub(k.time);
            if k.flags & LLKHF_INJECTED == 0 && (LATE..60_000).contains(&late) {
                PostThreadMessageW(GetCurrentThreadId(), WM_LATE, 0, 0);
            }
            if k.dwExtraInfo != OWN && k.vkCode != 0 {
                if TAKEN.load(Relaxed) == k.vkCode {
                    if !down {
                        TAKEN.store(0, Relaxed);
                    }
                    return 1;
                }
                if down && wanted(k.vkCode) {
                    TAKEN.store(k.vkCode, Relaxed);
                    press_nothing();
                    // The Task Manager opens by itself, even when the rest of issai is stuck.
                    if k.vkCode != VK_ESCAPE as u32 || !super::tasks::open_now() {
                        let target = if k.vkCode == VK_SPACE as u32 { &LAUNCHER } else { &TARGET };
                        PostMessageW(target.load(Relaxed) as HWND, WM_WIN_KEY, k.vkCode as WPARAM, 0);
                    }
                    return 1;
                }
            }
        }
        CallNextHookEx(null_mut(), code, wparam, lparam)
    }
}
