//! The Start menu entry.

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use windows_sys::Win32::System::Com::*;
use windows_sys::Win32::UI::Shell::FOLDERID_CommonPrograms;
use windows_sys::core::{GUID, HRESULT};

use crate::admin::known_folder;
use crate::com::{Object, check};

const SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
const ISHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
const IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);

// Positions of the methods used in each interface's table.
const LINK_SET_DESCRIPTION: usize = 7;
const LINK_SET_ARGUMENTS: usize = 11;
const LINK_SET_PATH: usize = 20;
const FILE_SAVE: usize = 6;

unsafe fn set(object: &Object, index: usize, text: &[u16]) -> io::Result<()> {
    type Set = unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT;
    unsafe {
        let f: Set = std::mem::transmute(object.method(index));
        check(f(object.0, text.as_ptr()))
    }
}

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain([0]).collect()
}

/// The entry for all users.
pub fn start_menu_path() -> io::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_CommonPrograms)?.join("issai.lnk"))
}

pub fn create(link: &Path, target: &Path, description: &str) -> io::Result<()> {
    create_with(link, target, "", description)
}

pub fn create_with(link: &Path, target: &Path, arguments: &str, description: &str) -> io::Result<()> {
    unsafe {
        // Already initialised differently is fine too.
        CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let shell_link = Object::from_call(|raw| {
            CoCreateInstance(&SHELL_LINK, null_mut(), CLSCTX_INPROC_SERVER, &ISHELL_LINK_W, raw)
        })?;
        set(&shell_link, LINK_SET_PATH, &wide(target))?;
        set(&shell_link, LINK_SET_DESCRIPTION, &wide(Path::new(description)))?;
        if !arguments.is_empty() {
            set(&shell_link, LINK_SET_ARGUMENTS, &wide(Path::new(arguments)))?;
        }
        let file = shell_link.query(&IPERSIST_FILE)?;
        type Save = unsafe extern "system" fn(*mut c_void, *const u16, i32) -> HRESULT;
        let save: Save = std::mem::transmute(file.method(FILE_SAVE));
        check(save(file.0, wide(link).as_ptr(), 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_shortcut() {
        let link = std::env::temp_dir().join(format!("issai-test-{}.lnk", std::process::id()));
        let target = Path::new(r"C:\Windows\notepad.exe");
        create_with(&link, target, "--background", "Описание").unwrap();
        let bytes = std::fs::read(&link).unwrap();
        std::fs::remove_file(&link).unwrap();
        let text: Vec<u8> = "Описание".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(bytes[..4], [0x4C, 0, 0, 0]);
        assert!(bytes.windows(text.len()).any(|w| w == text));
        assert!(bytes.windows(11).any(|w| w.eq_ignore_ascii_case(b"notepad.exe")));
        let arguments: Vec<u8> = "--background".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(bytes.windows(arguments.len()).any(|w| w == arguments));
    }

    #[test]
    fn finds_the_start_menu() {
        let path = start_menu_path().unwrap();
        assert!(path.parent().unwrap().is_dir(), "{}", path.display());
    }
}
