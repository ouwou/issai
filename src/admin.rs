//! Administrator rights, and where Windows keeps things.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows_sys::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree,
};
use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, SHGetKnownFolderPath, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{SHOW_WINDOW_CMD, SW_HIDE, SW_SHOWNORMAL};
use windows_sys::core::GUID;

use crate::com::check;

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

/// Not from environment variables, which programs without rights can influence.
pub fn known_folder(id: &GUID) -> io::Result<PathBuf> {
    let mut path = null_mut();
    unsafe {
        let result = check(SHGetKnownFolderPath(id, 0, null_mut(), &mut path));
        let folder = result.map(|()| {
            let len = (0..).take_while(|&i| *path.add(i) != 0).count();
            PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(path, len)))
        });
        CoTaskMemFree(path.cast());
        folder
    }
}

pub fn windows_dir() -> PathBuf {
    let mut buf = [0u16; 260];
    let len = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    match buf.get(..len) {
        Some(path) if len > 0 => OsString::from_wide(path).into(),
        _ => r"C:\Windows".into(),
    }
}

/// The drive Windows runs from.
pub fn system_letter() -> char {
    let first = windows_dir().as_os_str().as_encoded_bytes()[0].to_ascii_uppercase();
    if first.is_ascii_uppercase() { first as char } else { 'C' }
}

pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = size_of::<TOKEN_ELEVATION>() as u32;
        let ok = GetTokenInformation(token, TokenElevation, (&raw mut elevation).cast(), len, &mut len);
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// Runs a program with administrator rights, which Windows asks the user for, and returns its
/// exit code.
pub fn run_elevated(program: &Path, args: &str) -> io::Result<u32> {
    run_as_administrator(program, args, SW_SHOWNORMAL)
}

/// The same for a program of Windows that would show an empty console.
pub fn run_elevated_unseen(program: &Path, args: &str) -> io::Result<u32> {
    run_as_administrator(program, args, SW_HIDE)
}

fn run_as_administrator(program: &Path, args: &str, show: SHOW_WINDOW_CMD) -> io::Result<u32> {
    let (verb, file, args) = (wide("runas"), wide(program), wide(args));
    unsafe {
        // Already initialised differently is fine too.
        CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = args.as_ptr();
        info.nShow = show;
        if ShellExecuteExW(&mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut code = 1;
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramData, FOLDERID_ProgramFiles};

    #[test]
    fn finds_windows_folders() {
        for id in [&FOLDERID_ProgramData, &FOLDERID_ProgramFiles] {
            assert!(known_folder(id).unwrap().is_dir());
        }
        assert!(known_folder(&GUID::from_u128(1)).is_err());
        assert!(windows_dir().join("explorer.exe").is_file());
        assert!(Path::new(&format!(r"{}:\", system_letter())).is_dir());
    }
}
