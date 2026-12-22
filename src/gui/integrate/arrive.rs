//! Brings the part of issai that shows folder sizes into Explorer, and watches how that goes.
//!
//! Windows loads it there when asked to call a function of it in one of Explorer's threads. That
//! is a matter of a moment: it then stays by itself, for as long as the mutex held here exists,
//! so it leaves Explorer when it is turned off, and also when this program ends in any way.

use std::cell::Cell;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::window;
use crate::gui::wide;

pub const LIBRARY: &str = "issai-explorer.dll";

/// What the library is called where it is installed, which is different for each one. Windows gives
/// a program that still has an older one loaded that one again, if the new one has the same name,
/// and Explorer may keep it for long. Calling into the wrong one would crash Explorer.
pub fn installed_name(content: &[u8]) -> String {
    let mix = |h: u64, &b: &u8| (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    let hash = content.iter().fold(0xcbf2_9ce4_8422_2325, mix);
    format!("issai-explorer-{:08x}.dll", (hash ^ hash >> 32) as u32)
}

/// Whether a file is such a library, whichever one.
pub fn is_library(name: &str) -> bool {
    name.starts_with("issai-explorer") && name.ends_with(".dll")
}
/// What the mutex is called that says that a library is wanted; with the number of the process
/// after it, the event that says that it is there. Each library has its own, so that an older one
/// makes room for the one installed now, even if Explorer keeps it loaded.
pub fn signal(library: &Path) -> String {
    // Windows tells apart the case of such names, but not that of files.
    format!("Local\\{}", library.file_stem().unwrap_or_default().to_string_lossy().to_lowercase())
}
const TASKBAR: &str = "Shell_TrayWnd";
const ARRIVING: Duration = Duration::from_secs(5);
/// It leaves once Explorer has not called it for a while.
const LEAVING: Duration = Duration::from_secs(30);
const STACK: usize = 128 << 10;

thread_local! {
    /// What says that it is wanted, while it is.
    static HELD: Cell<isize> = const { Cell::new(0) };
}

/// Next to this program.
pub fn library() -> io::Result<PathBuf> {
    let program = std::env::current_exe()?;
    find_library(program.parent().unwrap_or(&program))
}

/// There is only one, unless an older one could not be taken away.
fn find_library(dir: &Path) -> io::Result<PathBuf> {
    let files = std::fs::read_dir(dir)?.flatten().filter(|f| is_library(&f.file_name().to_string_lossy()));
    let newest = files.max_by_key(|f| f.metadata().and_then(|m| m.created()).ok());
    newest.map(|f| f.path()).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{LIBRARY} is missing")))
}

/// Has Explorer show folder sizes from now on, or stop doing so. `told` gets a message if Explorer
/// does not survive it.
pub fn set(on: bool, told: HWND, message: u32) -> io::Result<()> {
    if on == is_on() {
        return Ok(());
    }
    unsafe {
        if !on {
            let held = HELD.replace(0) as HANDLE;
            ReleaseMutex(held);
            CloseHandle(held);
            return Ok(());
        }
        let mutex = CreateMutexW(null(), 0, wide(&signal(&library()?)).as_ptr());
        // Only what is leaving Explorer right now may have it for a moment.
        let got = WaitForSingleObject(mutex, 2000);
        if got != WAIT_OBJECT_0 && got != WAIT_ABANDONED {
            CloseHandle(mutex);
            return Err(io::Error::other("another issai does that already"));
        }
        HELD.set(mutex as isize);
        // Where folder windows normally are too, so that the sizes are there with the first one.
        visit_taskbar(told, message);
        unsafe extern "system" fn each(window: HWND, data: LPARAM) -> i32 {
            if window::is_explorer(window) {
                let &(told, message) = unsafe { &*(data as *const (HWND, u32)) };
                visit(window, told, message);
            }
            1
        }
        let data = (told, message);
        EnumWindows(Some(each), &raw const data as LPARAM);
    }
    Ok(())
}

pub fn is_on() -> bool {
    HELD.get() != 0
}

fn process_of(window: HWND) -> (u32, u32) {
    let mut process = 0;
    let thread = unsafe { GetWindowThreadProcessId(window, &mut process) };
    (thread, process)
}

/// Whether a process is Windows' own Explorer. Others have windows of the same classes, such as
/// what shows a taskbar in place of its own, and must not get what is made for Explorer.
fn is_windows_explorer(process: u32) -> bool {
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    let found = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process);
        if handle.is_null() {
            return false;
        }
        let found = QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut length) != 0;
        CloseHandle(handle);
        found
    };
    let own = crate::admin::windows_dir().join("explorer.exe");
    found && String::from_utf16_lossy(&path[..length as usize]).eq_ignore_ascii_case(&own.to_string_lossy())
}

/// Whether it is in a process already.
fn is_in(process: u32, signal: &str) -> bool {
    unsafe {
        let event = OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide(&format!("{signal}-{process}")).as_ptr());
        let found = !event.is_null();
        if found {
            CloseHandle(event);
        }
        found
    }
}

/// The programs seen to already. Also those where it did not work, which it would not later.
static SEEN: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn is_new(process: u32) -> bool {
    let mut seen = SEEN.lock().unwrap();
    let new = !seen.contains(&process);
    if new {
        seen.push(process);
    }
    new
}

/// Sees to it that the program this window belongs to shows folder sizes.
pub fn visit(window: HWND, told: HWND, message: u32) {
    let (thread, process) = process_of(window);
    if !is_on() || thread == 0 || !is_windows_explorer(process) || !is_new(process) {
        return;
    }
    let Ok(library) = library() else { return };
    let (window, told) = (window as isize, told as isize);
    let signal = signal(&library);
    let work = move || unsafe {
        // What an issai before this one brought there is on its way out.
        let start = Instant::now();
        while is_in(process, &signal) && start.elapsed() < LEAVING {
            std::thread::sleep(Duration::from_millis(250));
        }
        // For the exit code, before anything can happen.
        let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        let explorer = OpenProcess(access, 0, process);
        if explorer.is_null() {
            return;
        }
        // One that cannot leave, as while issai's entry is on screen, goes on instead.
        if is_in(process, &signal) || bring(&library, &signal, window as HWND, thread, process).is_ok() {
            refresh(process);
            watch(explorer, process, &signal, told as HWND, message);
        }
        CloseHandle(explorer);
    };
    let _ = std::thread::Builder::new().stack_size(STACK).spawn(work);
}

/// The same for the Explorer that shows the taskbar, which may not be the only one with one, nor the
/// first.
pub fn visit_taskbar(told: HWND, message: u32) {
    let class = wide(TASKBAR);
    let next = |after| unsafe { FindWindowExW(null_mut(), after, class.as_ptr(), null()) };
    let mut window = next(null_mut());
    while !window.is_null() {
        visit(window, told, message);
        window = next(window);
    }
}

unsafe fn bring(library: &Path, signal: &str, window: HWND, thread: u32, process: u32) -> io::Result<()> {
    unsafe {
        let failed = || Err(io::Error::last_os_error());
        // Only to know where its function is. Nothing of it runs here.
        let path: Vec<u16> = wide(&library.to_string_lossy());
        let module = LoadLibraryExW(path.as_ptr(), null_mut(), DONT_RESOLVE_DLL_REFERENCES);
        if module.is_null() {
            return failed();
        }
        let Some(arrive) = GetProcAddress(module, c"issai_arrive".as_ptr().cast()) else {
            FreeLibrary(module);
            return failed();
        };
        let arrive = std::mem::transmute::<unsafe extern "system" fn() -> isize, HOOKPROC>(arrive);
        let hook = SetWindowsHookExW(WH_GETMESSAGE, arrive, module, thread);
        let mut result = if hook.is_null() { failed() } else { Ok(()) };
        if result.is_ok() {
            let start = Instant::now();
            while !is_in(process, signal) {
                if start.elapsed() > ARRIVING {
                    result = Err(io::Error::from_raw_os_error(ERROR_TIMEOUT as i32));
                    break;
                }
                // It is called when the thread gets a message, so here is one that means nothing.
                PostMessageW(window, WM_NULL, 0, 0);
                std::thread::sleep(Duration::from_millis(20));
            }
            UnhookWindowsHookEx(hook);
        }
        FreeLibrary(module);
        result
    }
}

/// Folder windows that were open before show the sizes too.
unsafe fn refresh(process: u32) {
    unsafe {
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        for w in window::all().unwrap_or_default() {
            if w.window().is_ok_and(|w| process_of(w).1 == process) {
                let _ = w.refresh();
            }
        }
        CoUninitialize();
    }
}

/// The program a window belongs to, to learn later how that ended.
pub struct Ending(HANDLE);

impl Ending {
    pub fn of(window: HWND) -> Option<Self> {
        Self::of_process(process_of(window).1)
    }

    fn of_process(id: u32) -> Option<Self> {
        let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        let process = unsafe { OpenProcess(access, 0, id) };
        (!process.is_null()).then_some(Self(process))
    }

    /// Whether it failed, if it ends before long.
    pub fn is_crash(&self, patience: Duration) -> bool {
        let mut code = 0;
        unsafe {
            WaitForSingleObject(self.0, patience.as_millis() as u32) == WAIT_OBJECT_0
                && GetExitCodeProcess(self.0, &mut code) != 0
                && is_crash(code)
        }
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Until Explorer ends, or it is gone from there. Tells when Explorer did not end by itself, or
/// because someone wanted it to.
unsafe fn watch(explorer: HANDLE, process: u32, signal: &str, told: HWND, message: u32) {
    unsafe {
        let wanted = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE, 0, wide(signal).as_ptr());
        let both = [explorer, wanted];
        let woken = WaitForMultipleObjects(if wanted.is_null() { 1 } else { 2 }, both.as_ptr(), 0, INFINITE);
        // Before it can be wanted again.
        SEEN.lock().unwrap().retain(|&p| p != process);
        if !wanted.is_null() {
            ReleaseMutex(wanted);
            CloseHandle(wanted);
        }
        let mut code = 0;
        if woken == WAIT_OBJECT_0 && GetExitCodeProcess(explorer, &mut code) != 0 && is_crash(code) {
            PostMessageW(told, message, process as usize, code as isize);
        }
    }
}

/// Windows uses such codes when a program fails, and when it ends one that no longer answers. At
/// sign-out it ends all of them with one of its own.
fn is_crash(code: u32) -> bool {
    code >= 0xC000_0000 || code == 0x8000_0003
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_library_has_its_own_name() {
        let (old, new) = (installed_name(b"old"), installed_name(b"new"));
        assert!(old != new && old == installed_name(b"old"), "{old} {new}");
        assert!([&old, &new, LIBRARY].iter().all(|n| is_library(n)));
        assert!(!is_library("issai-explorer.dll.old1") && !is_library("issai-gui.exe"));
        let dir = std::env::temp_dir().join(format!("issai-library-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(find_library(&dir).is_err());
        std::fs::write(dir.join(LIBRARY), "old").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(dir.join(&new), "new").unwrap();
        assert_eq!(find_library(&dir).unwrap(), dir.join(&new));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn knows_windows_explorer() {
        assert!(!is_windows_explorer(std::process::id()) && !is_windows_explorer(0));
        let desktop = unsafe { GetShellWindow() };
        if !desktop.is_null() {
            assert!(is_windows_explorer(process_of(desktop).1));
        }
    }

    #[test]
    fn tells_crashes_from_endings() {
        for code in [0xC000_0005, 0xC000_0409, 0xCFFF_FFFF, 0x8000_0003] {
            assert!(is_crash(code), "{code:#x}");
        }
        // By itself, by Task Manager, and at sign-out.
        for code in [0, 1, 2, 0x4001_0004] {
            assert!(!is_crash(code), "{code:#x}");
        }
        // Ends once it is told something.
        let ended_with = |code: i32| {
            let mut made = std::process::Command::new("cmd")
                .args(["/c", &format!("set /p x= & exit {code}")])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let ending = Ending::of_process(made.id()).unwrap();
            assert!(!ending.is_crash(Duration::ZERO), "it has not ended yet");
            drop(made.stdin.take());
            let is_crash = ending.is_crash(Duration::from_secs(10));
            made.wait().unwrap();
            is_crash
        };
        assert!(ended_with(0xC000_0005_u32 as i32));
        assert!(!ended_with(1));
    }
}
