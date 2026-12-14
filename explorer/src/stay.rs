//! Coming into Explorer, and leaving it again when issai's window program does or asks for it.

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicIsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

use issai::gui::integrate::arrive::signal;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::System::Threading::*;

use crate::{BUSY, sizes};

/// How long after the last call in here nothing can be about to return to it any more.
const SETTLE: Duration = Duration::from_millis(1500);
/// When something stays in here for longer than that, it may go on.
const LONG: Duration = Duration::from_secs(5);
const FORGET_MS: u32 = 30_000;

static WORK: AtomicIsize = AtomicIsize::new(0);
static LEAVE: AtomicIsize = AtomicIsize::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// The mutex that issai's window program holds while this is wanted. It is let go of when folder
/// sizes are turned off, and also when that program ends in any way.
fn wanted_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| unsafe {
        let mut path = [0u16; 1024];
        let len = GetModuleFileNameW(
            this_module(GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT),
            path.as_mut_ptr(),
            path.len() as u32,
        );
        signal(&PathBuf::from(String::from_utf16_lossy(&path[..len as usize])))
    })
}

unsafe fn this_module(flags: u32) -> HMODULE {
    unsafe {
        let mut module: HMODULE = null_mut();
        let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | flags;
        GetModuleHandleExW(flags, arrive as *const () as *const u16, &mut module);
        module
    }
}

/// Wakes the thread that asks for sizes.
pub fn wake() {
    unsafe { SetEvent(WORK.load(SeqCst) as HANDLE) };
}

/// For good, as after a failure.
pub fn leave() {
    unsafe { SetEvent(LEAVE.load(SeqCst) as HANDLE) };
}

/// Starts giving folders their sizes, unless that is the case already.
pub fn arrive(pipe: &'static str) {
    unsafe {
        // Named so that the window program can tell that this is here.
        let name = wide(&format!("{}-{}", wanted_name(), GetCurrentProcessId()));
        let work = CreateEventW(null(), 0, 0, name.as_ptr()) as isize;
        if WORK.compare_exchange(0, work, SeqCst, SeqCst).is_err() {
            CloseHandle(work as HANDLE);
            return;
        }
        LEAVE.store(CreateEventW(null(), 1, 0, null()) as isize, SeqCst);
        // Stays loaded until the thread below lets go of it.
        let module = this_module(0) as usize;
        let thread = std::thread::Builder::new().stack_size(256 << 10).name("issai".into());
        if thread.spawn(move || stay(pipe, module as HMODULE)).is_err() {
            WORK.store(0, SeqCst);
        }
    }
}

/// What says that this is wanted here, and whether it is right now.
unsafe fn wanted() -> (HANDLE, bool) {
    unsafe {
        let mutex = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE, 0, wide(wanted_name()).as_ptr());
        if mutex.is_null() {
            return (mutex, false);
        }
        let held = WaitForSingleObject(mutex, 0) == WAIT_TIMEOUT;
        if !held {
            ReleaseMutex(mutex);
        }
        (mutex, held)
    }
}

/// Shows sizes until that is not wanted any more, or failed.
unsafe fn serve(pipe: &str) {
    unsafe {
        let (wanted, _) = wanted();
        let mut all = vec![WORK.load(SeqCst) as HANDLE, LEAVE.load(SeqCst) as HANDLE];
        all.extend((!wanted.is_null()).then_some(wanted));
        if crate::careful(false, || sizes::show()) {
            let mut client = None;
            let mut wait = INFINITE;
            loop {
                let woken = WaitForMultipleObjects(all.len() as u32, all.as_ptr(), 0, wait);
                if woken != WAIT_OBJECT_0 && woken != WAIT_TIMEOUT {
                    break;
                }
                // No connection is held while nobody looks at folders.
                if woken == WAIT_TIMEOUT {
                    client = None;
                }
                let more = crate::careful(false, || {
                    sizes::forget();
                    sizes::KNOWN.work(pipe, &mut client)
                });
                wait = if more || client.is_some() { FORGET_MS } else { INFINITE };
            }
        }
        if !wanted.is_null() {
            // Does nothing unless the wait ended by getting it.
            ReleaseMutex(wanted);
            CloseHandle(wanted);
        }
    }
}

/// Waits until nothing is in here any more. False if that takes long, as while issai's entry is
/// on screen, and sizes are wanted again meanwhile.
unsafe fn settle() -> bool {
    let start = Instant::now();
    let mut quiet = start;
    while quiet.elapsed() < SETTLE {
        std::thread::sleep(Duration::from_millis(100));
        if BUSY.load(SeqCst) == 0 {
            continue;
        }
        quiet = Instant::now();
        if start.elapsed() > LONG {
            let (mutex, held) = unsafe { wanted() };
            unsafe { CloseHandle(mutex) };
            if held && unsafe { WaitForSingleObject(LEAVE.load(SeqCst) as HANDLE, 0) } == WAIT_TIMEOUT {
                return false;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    true
}

fn stay(pipe: &str, module: HMODULE) {
    unsafe {
        loop {
            serve(pipe);
            // If it cannot be taken out, because something else came to rely on it, it stays
            // here and only passes calls on.
            if !sizes::hide() {
                return;
            }
            if settle() {
                break;
            }
        }
        CloseHandle(LEAVE.swap(0, SeqCst) as HANDLE);
        CloseHandle(WORK.swap(0, SeqCst) as HANDLE);
        free(module);
    }
}

/// Apart, so that nothing is left to clean up when the thread ends in here.
unsafe fn free(module: *mut c_void) {
    unsafe { FreeLibraryAndExitThread(module, 0) };
}
