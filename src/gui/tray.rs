//! The notification area icon, and starting with Windows.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::wide;

pub const WM_TRAY: u32 = WM_APP + 2;
const ID: u32 = 1;

/// The program icon at a system metric's size.
pub unsafe fn icon(metric: SYSTEM_METRICS_INDEX) -> HICON {
    unsafe {
        let size = GetSystemMetrics(metric);
        // Icon group 1, as a resource number in place of a name.
        let name = std::ptr::without_provenance(1);
        LoadImageW(GetModuleHandleW(null()), name, IMAGE_ICON, size, size, LR_SHARED)
    }
}

fn data(window: HWND) -> NOTIFYICONDATAW {
    let mut d: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    d.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    d.hWnd = window;
    d.uID = ID;
    d
}

fn fill(to: &mut [u16], text: &str) {
    for (slot, unit) in to.iter_mut().zip(wide(text)) {
        *slot = unit;
    }
    if let Some(last) = to.last_mut() {
        *last = 0;
    }
}

pub unsafe fn add(window: HWND) {
    let mut d = data(window);
    d.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    d.uCallbackMessage = WM_TRAY;
    d.hIcon = unsafe { icon(SM_CXSMICON) };
    fill(&mut d.szTip, "issai");
    unsafe { Shell_NotifyIconW(NIM_ADD, &d) };
}

pub unsafe fn remove(window: HWND) {
    unsafe { Shell_NotifyIconW(NIM_DELETE, &data(window)) };
}

pub unsafe fn notify(window: HWND, text: &str) {
    let mut d = data(window);
    d.uFlags = NIF_INFO;
    d.dwInfoFlags = NIIF_INFO;
    fill(&mut d.szInfo, text);
    fill(&mut d.szInfoTitle, "issai");
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
}

// ---- starting with Windows

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "issai";

pub fn starts_with_windows() -> bool {
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(RUN).as_ptr(),
            wide(VALUE).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            null_mut(),
        )
    };
    // It can be turned off in the Task Manager too, also in that of Windows.
    status == ERROR_SUCCESS && crate::startup::is_approved(VALUE)
}

pub fn start_with_windows(on: bool) {
    unsafe {
        if !on {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(RUN).as_ptr(), wide(VALUE).as_ptr());
        } else if let Ok(exe) = std::env::current_exe() {
            let command = wide(&format!("\"{}\" --background", exe.display()));
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN).as_ptr(),
                wide(VALUE).as_ptr(),
                REG_SZ,
                command.as_ptr().cast(),
                (command.len() * 2) as u32,
            );
            if !crate::startup::is_approved(VALUE) {
                let _ = crate::startup::approve_for_user(VALUE);
            }
        }
    }
}
