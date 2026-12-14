//! Tries out all that issai does with Explorer in one of its own, on a desktop of its own that is
//! never shown, so the one in use is left alone.
//!
//! `explorer FOLDER PICTURES`, and with `menu` after them only the right-click menu. Needs a
//! service with the pipe named there, and the library next to it, built with the feature `dev` and
//! named as when installed, such as `issai-explorer-1.dll`, so that an installed issai does not
//! take it for its own.

use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use issai::gui::integrate::{arrive, menu, side};
use issai::registry::{Root, delete_tree};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Ole::OleInitialize;
use windows_sys::Win32::System::ProcessStatus::*;
use windows_sys::Win32::System::StationsAndDesktops::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const DESKTOP: &str = "issai-test";
const CRASHED: u32 = WM_APP + 1;
const PIPE: &str = r"\\.\pipe\issai-dev-w";
/// What this program was started with from the menu.
const SAID: &str = "said.txt";
/// What the windows of menus understand, which has no names outside of Windows.
const MN_GETHMENU: u32 = 0x1E1;
const MN_OPENHIERARCHY: u32 = 0x1E3;
const MN_SELECTITEM: u32 = 0x1E5;
/// The command of Explorer's list for F5.
const READ_AGAIN: usize = 28931;
/// Like the real one, except for the end. It is registered for this test only.
const KIND: &str = "{7C1C0A52-5A3D-4C0E-9D0B-000000000001}";

#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(window: HWND, dc: HDC, flags: u32) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Runs this program again, on the other desktop.
fn outside() {
    unsafe {
        let desktop = CreateDesktopW(wide(DESKTOP).as_ptr(), null(), null(), 0, GENERIC_ALL, null());
        assert!(!desktop.is_null(), "no desktop: {}", std::io::Error::last_os_error());
        let mut command = wide(&format!("{} inside", std::env::args().collect::<Vec<_>>().join(" ")));
        let mut name = wide(DESKTOP);
        let mut start: STARTUPINFOW = std::mem::zeroed();
        start.cb = size_of::<STARTUPINFOW>() as u32;
        start.lpDesktop = name.as_mut_ptr();
        let mut made: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessW(null(), command.as_mut_ptr(), null(), null(), 1, 0, null(), null(), &start, &mut made);
        assert!(ok != 0, "{}", std::io::Error::last_os_error());
        if WaitForSingleObject(made.hProcess, 120_000) == WAIT_TIMEOUT {
            println!("took too long");
            TerminateProcess(made.hProcess, 1);
        }
        CloseDesktop(desktop);
    }
}

fn run_for(ms: u64) {
    run_until(ms, || false);
}

/// Handles messages until something is so. Whether it was.
fn run_until(ms: u64, is_so: impl Fn() -> bool) -> bool {
    let until = Instant::now() + Duration::from_millis(ms);
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        while Instant::now() < until {
            while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if is_so() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    is_so()
}

static CODE: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

unsafe extern "system" fn program(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message == side::message() {
        unsafe { side::fill(w as HWND, PIPE) };
        return 0;
    }
    if message == CRASHED {
        CODE.store(l, std::sync::atomic::Ordering::SeqCst);
        return 0;
    }
    unsafe { DefWindowProcW(window, message, w, l) }
}

/// The first window of a class anywhere in another one.
unsafe fn child(window: HWND, class: &str) -> HWND {
    unsafe {
        let direct = FindWindowExW(window, null_mut(), wide(class).as_ptr(), null());
        if !direct.is_null() {
            return direct;
        }
        let mut at = GetWindow(window, GW_CHILD);
        while !at.is_null() {
            let found = child(at, class);
            if !found.is_null() {
                return found;
            }
            at = GetWindow(at, GW_HWNDNEXT);
        }
        null_mut()
    }
}

unsafe fn find(class: &str) -> HWND {
    unsafe { FindWindowW(wide(class).as_ptr(), null()) }
}

fn picture(window: HWND, file: &str) {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        GetWindowRect(window, &mut r);
        let (cx, cy) = (r.right - r.left, r.bottom - r.top);
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        (info.bmiHeader.biWidth, info.bmiHeader.biHeight) = (cx, cy);
        (info.bmiHeader.biPlanes, info.bmiHeader.biBitCount) = (1, 32);
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(screen, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let old = SelectObject(dc, bitmap);
        PrintWindow(window, dc, 0);
        GdiFlush();
        let size = (cx * cy * 4) as usize;
        let mut out = b"BM".to_vec();
        out.extend((54 + size as u32).to_le_bytes());
        out.extend([0; 4]);
        out.extend(54u32.to_le_bytes());
        out.extend(std::slice::from_raw_parts((&raw const info.bmiHeader).cast::<u8>(), 40));
        out.extend(std::slice::from_raw_parts(bits as *const u8, size));
        std::fs::write(file, out).expect("the picture can be saved");
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
        ReleaseDC(null_mut(), screen);
    }
}

/// The libraries of this test in a program. Those of an installed issai may be there too, for its
/// own entry on the left.
unsafe fn libraries(process: HANDLE) -> Vec<String> {
    unsafe {
        let mut modules = [null_mut(); 1024];
        let mut needed = 0;
        K32EnumProcessModules(process, modules.as_mut_ptr(), size_of_val(&modules) as u32, &mut needed);
        let names = modules[..(needed as usize / 8).min(1024)].iter().map(|&m| {
            let mut name = [0u16; 260];
            let n = K32GetModuleFileNameExW(process, m, name.as_mut_ptr(), 260) as usize;
            PathBuf::from(String::from_utf16_lossy(&name[..n]))
        });
        let here = arrive::library().expect("the library is next to this");
        let of_this =
            names.filter(|n| n.parent() == here.parent()).filter_map(|n| n.file_name()?.to_str().map(str::to_string));
        of_this.filter(|n| arrive::is_library(n)).collect()
    }
}

/// CPU time in ms, private memory in KB, and whether issai is in there.
unsafe fn state(process: HANDLE) -> String {
    unsafe {
        let mut times: [FILETIME; 4] = std::mem::zeroed();
        let [a, b, c, d] = &mut times;
        GetProcessTimes(process, a, b, c, d);
        let ms = |t: &FILETIME| ((t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64) / 10_000;
        let mut memory: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        let size = size_of_val(&memory) as u32;
        K32GetProcessMemoryInfo(process, (&raw mut memory).cast(), size);
        let (cpu, private) = (ms(&times[2]) + ms(&times[3]), memory.PrivateUsage >> 10);
        let there = if !libraries(process).is_empty() { "issai is in there" } else { "without issai" };
        format!("{cpu} ms of CPU, {private} KB private, {there}")
    }
}

/// The windows of menus, the latest first.
unsafe fn popups() -> Vec<HWND> {
    let (mut all, mut at) = (Vec::new(), null_mut());
    unsafe {
        loop {
            at = FindWindowExW(null_mut(), at, wide("#32768").as_ptr(), null());
            if at.is_null() {
                return all;
            }
            if IsWindowVisible(at) != 0 {
                all.push(at);
            }
        }
    }
}

unsafe fn entries(menu: HMENU) -> Vec<String> {
    unsafe {
        let title = |i: i32| {
            let mut text = [0u16; 128];
            let length = GetMenuStringW(menu, i as u32, text.as_mut_ptr(), 128, MF_BYPOSITION);
            String::from_utf16_lossy(&text[..length as usize]).replace('&', "")
        };
        (0..GetMenuItemCount(menu)).map(title).collect()
    }
}

/// Puts issai in the menu for a moment, and uses it as if someone had clicked.
unsafe fn right_click(cabinet: HWND, pictures: &str) {
    struct Gone;
    impl Drop for Gone {
        fn drop(&mut self) {
            menu::set(false).expect("removed again");
        }
    }
    if menu::is_on() {
        println!("the menu is left out, as issai's is in use here");
        return;
    }
    let _gone = Gone;
    menu::set(true).expect("added");
    let said = std::env::current_exe().unwrap().with_file_name(SAID);
    let _ = std::fs::remove_file(&said);
    unsafe {
        let view = child(cabinet, "SHELLDLL_DefView");
        // As with the key for it. Nothing is selected, so it is about the folder.
        PostMessageW(view, WM_CONTEXTMENU, view as usize, -1);
        if !run_until(10_000, || !popups().is_empty()) {
            println!("no menu");
            return;
        }
        run_for(500);
        let first = popups()[0];
        let all = SendMessageW(first, MN_GETHMENU, 0, 0) as HMENU;
        println!("right-click: {:?}", entries(all));
        picture(first, &format!("{pictures}-menu.bmp"));
        let Some(at) = entries(all).iter().position(|e| e == "issai") else { return };
        PostMessageW(first, MN_SELECTITEM, at, 0);
        PostMessageW(first, MN_OPENHIERARCHY, 0, 0);
        println!("opened: {}", run_until(3000, || popups().len() > 1));
        run_for(500);
        let below = GetSubMenu(all, at as i32);
        println!("issai: {:?}", entries(below));
        if let Some(&second) = popups().iter().find(|&&p| p != first) {
            picture(second, &format!("{pictures}-submenu.bmp"));
            PostMessageW(second, MN_SELECTITEM, 2, 0);
            PostMessageW(second, WM_KEYDOWN, 0x0D, 0);
        }
        run_until(5000, || said.exists());
        println!("the third one ran: {:?}", std::fs::read_to_string(&said));
        println!("closed: {}", run_until(1000, || popups().is_empty()));
    }
}

fn inside(folder: &str, pictures: &str, only_menu: bool) {
    unsafe {
        OleInitialize(null());
        issai::gui::theme::init(issai::gui::theme::Choice::System);
        let class_name = wide("issai");
        let mut class: WNDCLASSW = std::mem::zeroed();
        class.lpfnWndProc = Some(program);
        class.lpszClassName = class_name.as_ptr();
        class.hInstance = GetModuleHandleW(null());
        RegisterClassW(&class);
        let (name, none) = (class_name.as_ptr(), null_mut());
        let own = CreateWindowExW(0, name, name, 0, 0, 0, 0, 0, none, none, class.hInstance, null());

        assert!(find("CabinetWClass").is_null(), "there is an Explorer already");
        let argument = wide(&format!("/separate,\"{folder}\""));
        ShellExecuteW(null_mut(), null(), wide("explorer.exe").as_ptr(), argument.as_ptr(), null(), SW_SHOWNORMAL);
        assert!(run_until(15_000, || !find("CabinetWClass").is_null()), "no window of Explorer");
        let cabinet = find("CabinetWClass");
        let mut id = 0;
        GetWindowThreadProcessId(cabinet, &mut id);
        let access = PROCESS_QUERY_INFORMATION | PROCESS_VM_READ | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
        let process = OpenProcess(access, 0, id);
        println!("Explorer is process {id}");
        run_for(2500);
        right_click(cabinet, pictures);
        if only_menu {
            TerminateProcess(process, 0);
            return;
        }
        println!("before: {}", state(process));
        picture(cabinet, &format!("{pictures}-before.bmp"));
        // What Windows lists are only the windows of the desktop in use, so this one has to be told
        // in another way that it should read everything again.
        let refresh = || PostMessageW(child(cabinet, "SHELLDLL_DefView"), WM_COMMAND, READ_AGAIN, 0);
        for _ in 0..20 {
            refresh();
            run_for(150);
        }
        println!("after reading all 20 times: {}", state(process));

        let start = Instant::now();
        println!("turned on: {:?}", arrive::set(true, own, CRASHED));
        let is_there = || state(process).contains("is in there");
        println!("arrived: {} after {:?}", run_until(6000, is_there), start.elapsed());
        refresh();
        run_for(2500);
        println!("with sizes: {}", state(process));
        picture(cabinet, &format!("{pictures}-sizes.bmp"));
        for _ in 0..20 {
            refresh();
            run_for(150);
        }
        println!("after 20 more times: {}", state(process));

        // The entry on the left. Nothing lists this one, so it is only here if asked for.
        let library = arrive::library().expect("the library is next to this");
        side::register(side::CLASSES, KIND, Path::new(r"C:\Windows\explorer.exe"), &library).expect("registered");
        let argument = wide(&format!("/separate,shell:::{KIND}"));
        ShellExecuteW(null_mut(), null(), wide("explorer.exe").as_ptr(), argument.as_ptr(), null(), SW_SHOWNORMAL);
        let opened = run_until(15_000, || !side::all_shown().is_empty());
        println!("the entry is filled: {opened}");
        run_for(3000);
        if let Some(&host) = side::all_shown().first() {
            let entry = GetAncestor(host as HWND, GA_ROOT);
            let mut id = 0;
            GetWindowThreadProcessId(entry, &mut id);
            let other = OpenProcess(access, 0, id);
            println!("it is in process {id}: {}", state(other));
            println!("shown: {:?}", issai_text(host as HWND));
            picture(entry, &format!("{pictures}-entry.bmp"));
            picture(host as HWND, &format!("{pictures}-page.bmp"));
            SetWindowPos(entry, null_mut(), 0, 0, 900, 600, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            run_for(800);
            println!("made smaller: {:?}", issai_text(host as HWND));
            let tabs = child(host as HWND, "SysTabControl32");
            // As if clicked.
            let at = 25 << 16 | 170;
            PostMessageW(tabs, WM_LBUTTONDOWN, 1, at);
            PostMessageW(tabs, WM_LBUTTONUP, 0, at);
            run_for(2500);
            picture(host as HWND, &format!("{pictures}-changed.bmp"));
            println!("after the other tab: {:?}", issai_text(host as HWND));
            PostMessageW(entry, WM_CLOSE, 0, 0);
            println!("closed: {}", run_until(5000, || side::all_shown().is_empty()));
            run_for(1500);
            if id != windows_sys::Win32::System::Threading::GetProcessId(process) {
                TerminateProcess(other, 0);
            }
        }
        delete_tree(Root::User, &format!(r"{}\{KIND}", side::CLASSES)).expect("removed again");

        println!("turned off: {:?}", arrive::set(false, own, CRASHED));
        let start = Instant::now();
        println!("left: {} after {:?}", run_until(20_000, || !is_there()), start.elapsed());
        println!("after: {}", state(process));
        println!("turned on again: {:?}", arrive::set(true, own, CRASHED));
        println!("arrived: {}", run_until(8000, is_there));
        run_for(1500);

        // An update, with the one before still there.
        let newer = library.with_file_name("issai-explorer-newer.dll");
        std::fs::copy(&library, &newer).expect("copied");
        println!("updated: {:?}", arrive::set(false, own, CRASHED).and_then(|_| arrive::set(true, own, CRASHED)));
        let is_newer = || libraries(process).contains(&"issai-explorer-newer.dll".to_string());
        println!("arrived: {}, with {:?}", run_until(8000, is_newer), libraries(process));
        println!("only that one: {}", run_until(10_000, || libraries(process).len() == 1 && is_newer()));
        refresh();
        run_for(1500);
        picture(cabinet, &format!("{pictures}-updated.bmp"));

        // As if it had failed.
        TerminateProcess(process, 0xC000_0005);
        run_for(1000);
        println!("told of the crash: {:#x}", CODE.load(std::sync::atomic::Ordering::SeqCst));
    }
}

unsafe fn issai_text(window: HWND) -> (Vec<String>, i32, i32) {
    unsafe extern "system" fn each(window: HWND, data: LPARAM) -> i32 {
        unsafe {
            let all = &mut *(data as *mut Vec<String>);
            let mut name = [0u16; 64];
            let n = GetClassNameW(window, name.as_mut_ptr(), 64) as usize;
            if IsWindowVisible(window) != 0 {
                all.push(String::from_utf16_lossy(&name[..n]));
            }
        }
        1
    }
    unsafe {
        let mut all: Vec<String> = Vec::new();
        EnumChildWindows(window, Some(each), &raw mut all as LPARAM);
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(window, &mut r);
        (all, r.right, r.bottom)
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        // Started from the menu.
        [option, what] if option.starts_with("--") => {
            std::fs::write(std::env::current_exe().unwrap().with_file_name(SAID), format!("{option} {what}")).unwrap()
        }
        [folder, pictures, "inside"] => inside(folder, pictures, false),
        [folder, pictures, "menu", "inside"] => inside(folder, pictures, true),
        [_, _] | [_, _, "menu"] => outside(),
        _ => panic!("usage: explorer FOLDER PICTURES"),
    }
}
