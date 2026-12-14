//! Shows a folder in Explorer's own list, in a window that nobody sees, and saves pictures of it.
//! This tries out what runs inside Explorer without touching the one in use.
//!
//! `host PIPE FOLDER PICTURE [size|name|modified ...]`: one picture as it opens, and one more after
//! each sorting, biggest, last or newest first. With `none` as the pipe, all is as Windows has it.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use issai::com::{Object, check};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::*;
use windows_sys::Win32::System::Ole::OleInitialize;
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::SHParseDisplayName;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{GUID, HRESULT};

const BROWSER_CLASS: GUID = GUID::from_u128(0x71f96385_ddd6_48d3_a0c1_ae06e8b055fb);
const BROWSER: GUID = GUID::from_u128(0xdfd3b6b5_c10c_4be9_85f6_a66969f402f6);
const FOLDER_VIEW_2: GUID = GUID::from_u128(0x1af3a467_214f_4298_908e_06b03e0b39f9);
const STORAGE: GUID = GUID::from_u128(0xb725f130_47ef_101a_a5f1_02608c9eebac);
const CX: i32 = 1000;
const CY: i32 = 700;

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(window: HWND, attribute: u32, value: *const c_void, size: u32) -> HRESULT;
}
#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(window: HWND, dc: HDC, flags: u32) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn run_for(ms: u64) {
    let until = Instant::now() + Duration::from_millis(ms);
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        while Instant::now() < until {
            while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            std::thread::sleep(Duration::from_millis(3));
        }
    }
}

/// What this process has used so far, as the list works on several threads.
fn cpu_ms() -> f64 {
    issai::cli::usage().cpu * 1e3
}

unsafe fn picture(window: HWND, file: &str) {
    unsafe {
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        (info.bmiHeader.biWidth, info.bmiHeader.biHeight) = (CX, CY);
        (info.bmiHeader.biPlanes, info.bmiHeader.biBitCount) = (1, 32);
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(screen, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let old = SelectObject(dc, bitmap);
        PrintWindow(window, dc, 2);
        GdiFlush();
        let size = (CX * CY * 4) as usize;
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

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [pipe, folder, file, sorts @ ..] = args.as_slice() else { panic!("usage: host PIPE FOLDER PICTURE [SORT...]") };
    unsafe {
        OleInitialize(null());
        // To compare with.
        if pipe != "none" {
            issai_explorer::stay::arrive(pipe.clone().leak());
        }
        std::thread::sleep(Duration::from_millis(200));
        let class_name = wide("issai-host");
        let mut class: WNDCLASSW = std::mem::zeroed();
        class.lpfnWndProc = Some(DefWindowProcW);
        class.lpszClassName = class_name.as_ptr();
        RegisterClassW(&class);
        let style = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let (name, none) = (class_name.as_ptr(), null_mut());
        let window = CreateWindowExW(style, name, name, WS_POPUP, 0, 0, CX, CY, none, none, none, null());
        // Windows draws a cloaked window, but nobody sees it.
        let cloak = 1u32;
        check(DwmSetWindowAttribute(window, 13, (&raw const cloak).cast(), 4)).expect("a window nobody sees");
        SetWindowPos(window, HWND_BOTTOM, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        ShowWindow(window, SW_SHOWNOACTIVATE);

        let browser =
            Object::from_call(|out| CoCreateInstance(&BROWSER_CLASS, null_mut(), CLSCTX_INPROC_SERVER, &BROWSER, out));
        let browser = browser.expect("a browser");
        type Initialize = unsafe extern "system" fn(*mut c_void, HWND, *const RECT, *const [u32; 2]) -> HRESULT;
        let initialize: Initialize = std::mem::transmute(browser.method(3));
        let area = RECT { left: 0, top: 0, right: CX, bottom: CY };
        // Columns.
        check(initialize(browser.0, window, &area, &[4, 0])).expect("a list");

        let mut id: *mut ITEMIDLIST = null_mut();
        check(SHParseDisplayName(wide(folder).as_ptr(), null_mut(), &mut id, 0, null_mut())).expect("the folder");
        type Browse = unsafe extern "system" fn(*mut c_void, *const ITEMIDLIST, u32) -> HRESULT;
        let browse: Browse = std::mem::transmute(browser.method(13));
        let start = Instant::now();
        check(browse(browser.0, id, 0)).expect("the folder opens");
        println!("opened in {:.1} ms", start.elapsed().as_secs_f64() * 1e3);
        run_for(2500);
        println!("{:.0} ms of CPU until shown", cpu_ms());
        picture(window, &format!("{file}.bmp"));

        type View = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
        let get_view: View = std::mem::transmute(browser.method(17));
        let view = Object::from_call(|out| get_view(browser.0, &FOLDER_VIEW_2, out)).expect("the view");
        #[repr(C)]
        struct Column {
            set: GUID,
            id: u32,
            direction: i32,
        }
        type Sort = unsafe extern "system" fn(*mut c_void, *const Column, i32) -> HRESULT;
        let sort: Sort = std::mem::transmute(view.method(27));
        for (i, by) in sorts.iter().enumerate() {
            let id = match by.as_str() {
                "name" => 10,
                "modified" => 14,
                _ => 12,
            };
            check(sort(view.0, &Column { set: STORAGE, id, direction: -1 }, 1)).expect("sorting");
            let before = cpu_ms();
            run_for(2500);
            println!("sorted by {by} with {:.0} ms of CPU", cpu_ms() - before);
            picture(window, &format!("{file}-{}.bmp", i + 1));
        }
        drop(view);
        type Destroy = unsafe extern "system" fn(*mut c_void) -> HRESULT;
        let destroy: Destroy = std::mem::transmute(browser.method(4));
        destroy(browser.0);
        run_for(200);
        issai_explorer::sizes::hide();
    }
}
