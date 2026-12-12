//! Taking the place of Windows' Task Manager wherever that would open: from the taskbar, Win+X,
//! or after Ctrl+Alt+Del.
//!
//! In place of a program that has a `Debugger` set, Windows starts that one, and adds the command
//! line of the first to it. The setting is for the whole computer, so it takes administrator
//! rights, and it must not outlive issai: Windows would have no Task Manager at all.

use std::io;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Diagnostics::Debug::{DebugActiveProcessStop, DebugSetProcessKillOnExit};
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::DEBUG_ONLY_THIS_PROCESS;

use super::wide;
use crate::admin;

/// What Windows starts issai with in place of its Task Manager, whose command line follows.
pub const INSTEAD: &str = "--instead-of-taskmgr";
/// Given to another copy of this program, which runs as administrator, with 1 or 0.
pub const SET: &str = "--replace-taskmgr";

const TASKMGR: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe";
const DEBUGGER: &str = "Debugger";

fn check(status: WIN32_ERROR) -> io::Result<()> {
    if status == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(status as i32)) }
}

fn read(root: HKEY, key: &str) -> Option<String> {
    let mut text = [0u16; 1024];
    let mut size = size_of_val(&text) as u32;
    let (key, name) = (wide(key), wide(DEBUGGER));
    let (to, flags) = (text.as_mut_ptr().cast(), RRF_RT_REG_SZ);
    let status = unsafe { RegGetValueW(root, key.as_ptr(), name.as_ptr(), flags, null_mut(), to, &mut size) };
    let len = text.iter().position(|&c| c == 0)?;
    (status == ERROR_SUCCESS && len > 0).then(|| String::from_utf16_lossy(&text[..len]))
}

fn write(root: HKEY, key: &str, command: &str) -> io::Result<()> {
    let (key, name, command) = (wide(key), wide(DEBUGGER), wide(command));
    let (data, size) = (command.as_ptr().cast(), (command.len() * 2) as u32);
    check(unsafe { RegSetKeyValueW(root, key.as_ptr(), name.as_ptr(), REG_SZ, data, size) })
}

/// Takes out what `write` has set, but not what another program has, such as Process Explorer.
fn clear(root: HKEY, key: &str) -> io::Result<()> {
    if !read(root, key).is_some_and(|c| is_ours(&c)) {
        return Ok(());
    }
    let key = wide(key);
    unsafe {
        check(RegDeleteKeyValueW(root, key.as_ptr(), wide(DEBUGGER).as_ptr()))?;
        // Windows may keep something else about the program there.
        let mut opened = null_mut();
        if RegOpenKeyExW(root, key.as_ptr(), 0, KEY_READ, &mut opened) == ERROR_SUCCESS {
            let (mut keys, mut values) = (1, 1);
            let none = null_mut();
            let status = RegQueryInfoKeyW(
                opened,
                none,
                null_mut(),
                null(),
                &mut keys,
                null_mut(),
                null_mut(),
                &mut values,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            );
            RegCloseKey(opened);
            if status == ERROR_SUCCESS && (keys, values) == (0, 0) {
                RegDeleteKeyW(root, key.as_ptr());
            }
        }
    }
    Ok(())
}

fn is_ours(command: &str) -> bool {
    command.to_lowercase().contains(r"\issai-gui.exe") && command.contains(INSTEAD)
}

/// Whether Windows opens issai's Task Manager in place of its own.
pub fn is_on() -> bool {
    read(HKEY_LOCAL_MACHINE, TASKMGR).is_some_and(|c| is_ours(&c))
}

/// Needs administrator rights.
pub fn set(on: bool) -> io::Result<()> {
    if !on {
        return clear(HKEY_LOCAL_MACHINE, TASKMGR);
    }
    // Always the installed one, which only administrators can change: it may be started by one.
    let program = crate::service::program_dir()?.join("issai-gui.exe");
    if !program.is_file() {
        return Err(io::Error::from_raw_os_error(ERROR_FILE_NOT_FOUND as i32));
    }
    write(HKEY_LOCAL_MACHINE, TASKMGR, &format!("\"{}\" {INSTEAD}", program.display()))
}

/// For the copy that runs as administrator: an exit code.
pub fn set_as_told(on: &str) -> i32 {
    match set(on == "1") {
        Ok(()) => 0,
        Err(e) => e.raw_os_error().filter(|&c| c != 0).unwrap_or(ERROR_GEN_FAILURE as i32),
    }
}

/// Windows asks the user for the rights.
pub fn set_asking(on: bool) -> io::Result<()> {
    let code = admin::run_elevated(&std::env::current_exe()?, &format!("{SET} {}", on as u8))?;
    check(code)
}

/// Opens Windows' own Task Manager, also while something is in its place.
pub fn open_windows_own() -> io::Result<()> {
    if read(HKEY_LOCAL_MACHINE, TASKMGR).is_some() {
        return start_itself().map(|_| ());
    }
    let program = admin::windows_dir().join(r"System32\taskmgr.exe");
    unsafe { super::shell(null_mut(), &wide(&program.display().to_string()), null()) };
    Ok(())
}

/// What is started to be debugged starts as itself, and is then let go.
fn start_itself() -> io::Result<Child> {
    let child = Command::new(admin::windows_dir().join(r"System32\taskmgr.exe"))
        // The usual way to more rights would end up at issai again.
        .env("__COMPAT_LAYER", "RunAsInvoker")
        .env("_NO_DEBUG_HEAP", "1")
        .creation_flags(DEBUG_ONLY_THIS_PROCESS)
        .spawn()?;
    unsafe {
        DebugSetProcessKillOnExit(0);
        if DebugActiveProcessStop(child.id()) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_and_clears() {
        let root = HKEY_CURRENT_USER;
        let key = format!(r"Software\issai-test-{}", std::process::id());
        let exists = || {
            let mut opened = null_mut();
            let found = unsafe { RegOpenKeyExW(root, wide(&key).as_ptr(), 0, KEY_READ, &mut opened) } == ERROR_SUCCESS;
            if found {
                unsafe { RegCloseKey(opened) };
            }
            found
        };
        assert_eq!(read(root, &key), None);
        clear(root, &key).unwrap();

        let ours = format!(r#""C:\Program Files\issai\issai-gui.exe" {INSTEAD}"#);
        write(root, &key, &ours).unwrap();
        assert_eq!(read(root, &key).as_deref(), Some(ours.as_str()));
        clear(root, &key).unwrap();
        assert!(!exists());

        // What is not from here stays.
        let other = r#""C:\tools\procexp64.exe""#;
        write(root, &key, other).unwrap();
        clear(root, &key).unwrap();
        assert_eq!(read(root, &key).as_deref(), Some(other));

        write(root, &key, &ours).unwrap();
        let (name, value) = (wide("Other"), 1u32);
        let data = (&raw const value).cast();
        check(unsafe { RegSetKeyValueW(root, wide(&key).as_ptr(), name.as_ptr(), REG_DWORD, data, 4) }).unwrap();
        clear(root, &key).unwrap();
        assert!(exists() && read(root, &key).is_none());
        unsafe { RegDeleteKeyW(root, wide(&key).as_ptr()) };
        assert!(!exists());
    }

    #[test]
    fn changes_nothing_without_rights() {
        if !admin::is_elevated() {
            let before = read(HKEY_LOCAL_MACHINE, TASKMGR);
            assert!(write(HKEY_LOCAL_MACHINE, TASKMGR, "x").is_err());
            assert_eq!(read(HKEY_LOCAL_MACHINE, TASKMGR), before);
        }
    }

    /// Shows Windows' Task Manager for a moment.
    #[test]
    #[ignore]
    fn starts_windows_own() {
        let mut child = start_itself().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let ended = child.try_wait().unwrap();
        let _ = child.kill();
        assert_eq!(ended, None);
    }
}
