//! The part of issai that runs inside Windows Explorer: real sizes for folders in its Size column,
//! and issai's entry in the list on the left.
//!
//! As little as possible happens here. The sizes come from issai's service, asked for on a thread
//! of their own, and Explorer never waits for them longer than nobody would notice. What the entry
//! shows is a window of issai's own program. Nothing in here may take Explorer down, so whatever
//! goes wrong is caught and leaves things as they were.

#![allow(clippy::missing_safety_doc)]

pub mod known;
pub mod patch;
pub mod side;
pub mod sizes;
pub mod stay;

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::CallNextHookEx;

/// How many calls are in here right now, and how many of the objects made here are in use. The
/// code cannot go away before all of them.
static BUSY: AtomicUsize = AtomicUsize::new(0);

pub struct Inside;

impl Inside {
    pub fn enter() -> Self {
        BUSY.fetch_add(1, SeqCst);
        Self
    }
}

impl Drop for Inside {
    fn drop(&mut self) {
        BUSY.fetch_sub(1, SeqCst);
    }
}

/// Runs what Explorer calls. If it fails, that is the end of it, and not of Explorer.
pub fn careful<T>(otherwise: T, f: impl FnOnce() -> T) -> T {
    let _inside = Inside::enter();
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        stay::leave();
        otherwise
    })
}

const PIPE: &str = if cfg!(feature = "dev") { r"\\.\pipe\issai-dev-w" } else { issai::pipe::PIPE };

/// What issai's window program has Windows call in a thread of Explorer, which brings this here.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn issai_arrive(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    careful((), || stay::arrive(PIPE));
    unsafe { CallNextHookEx(null_mut::<c_void>(), code, w, l) }
}
