//! Offers to install the service when the program is started without it.

use std::process::Command;
use std::ptr::null_mut;

use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::{TITLE, wide};
use crate::{admin, service};

/// Returns whether the installed program was started instead of this one.
pub fn offer() -> bool {
    if service::is_installed().unwrap_or(true) {
        return false;
    }
    let question = "issai finds files through a background service, which is not installed yet.\n\n\
        Install it now? Windows will ask for permission. issai is copied to Program Files and \
        added to the Start menu; you can remove it in Settings, under Apps.";
    if ask(question, MB_YESNO | MB_ICONQUESTION) != IDYES {
        return false;
    }
    match install() {
        Ok(()) => true,
        Err(why) => {
            ask(&format!("issai was not installed: {why}"), MB_ICONWARNING);
            false
        }
    }
}

fn install() -> Result<(), String> {
    let program = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("issai.exe");
    if !program.exists() {
        return Err("issai.exe must be in the same folder as issai-gui.exe".into());
    }
    match admin::run_elevated(&program, "install --from-window") {
        Ok(0) => {}
        Ok(_) => return Err("the installer reported a problem".into()),
        Err(e) => return Err(e.to_string()),
    }
    // Started from here, so that it does not have administrator rights.
    let window = service::program_dir().map_err(|e| e.to_string())?.join("issai-gui.exe");
    Command::new(window).spawn().map(|_| ()).map_err(|e| e.to_string())
}

fn ask(text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe { MessageBoxW(null_mut(), wide(text).as_ptr(), wide(TITLE).as_ptr(), style | MB_SETFOREGROUND) }
}
