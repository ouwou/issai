//! The program people download. It holds the other two and installs them.

use std::io;
use std::process::{Command, ExitCode};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::ERROR_CANCELLED;
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_SETFOREGROUND, MessageBoxW};

use crate::gui::config::Config;
use crate::gui::{TITLE, wide};
use crate::service::{self, Program};
use crate::{admin, mcp};

/// For scripts: shows nothing and does not open issai afterwards.
const QUIET: &str = "/quiet";
/// Only installs, with the rights that this was started for.
const ELEVATED: &str = "--elevated";

pub fn run(console: &Program, window: &Program) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let given = |name: &str| args.iter().any(|a| a == name);
    let (quiet, elevated) = (given(QUIET), given(ELEVATED));
    if elevated || admin::is_elevated() {
        match service::install(console, Some(window)) {
            Ok(problems) if problems.is_empty() => {}
            Ok(problems) => say(&format!("issai was installed, but:\n\n{}", problems.join("\n")), quiet),
            Err(e) => {
                say(&format!("issai was not installed: {e}"), quiet);
                return ExitCode::FAILURE;
            }
        }
        // Whoever asked for the rights opens the window, without passing them on.
        if elevated {
            return ExitCode::SUCCESS;
        }
    } else {
        let again = if quiet { format!("{ELEVATED} {QUIET}") } else { ELEVATED.into() };
        match std::env::current_exe().and_then(|exe| admin::run_elevated(&exe, &again)) {
            Ok(0) => {}
            // It has said why.
            Ok(_) => return ExitCode::FAILURE,
            Err(e) => {
                if e.raw_os_error() != Some(ERROR_CANCELLED as i32) {
                    say(&format!("issai was not installed: {e}"), quiet);
                }
                return ExitCode::FAILURE;
            }
        }
    }
    // As the user, who may have turned it off before.
    if Config::load().claude {
        let outcome = mcp::connect(true);
        if !outcome.problems.is_empty() {
            say(
                &format!("issai was installed, but Claude cannot use it yet:\n\n{}", outcome.problems.join("\n")),
                quiet,
            );
        }
    }
    if !quiet && let Err(e) = open_window() {
        say(&format!("issai was installed, but did not open: {e}"), quiet);
    }
    ExitCode::SUCCESS
}

fn open_window() -> io::Result<()> {
    let window = service::program_dir()?.join("issai-gui.exe");
    let mut command = if admin::is_elevated() {
        // Explorer starts it with its own rights, normally not those of an administrator.
        let mut explorer = Command::new(admin::windows_dir().join("explorer.exe"));
        explorer.arg(window);
        explorer
    } else {
        Command::new(window)
    };
    command.spawn().map(|_| ())
}

fn say(text: &str, quiet: bool) {
    if quiet {
        eprintln!("{text}");
    } else {
        let style = MB_ICONWARNING | MB_SETFOREGROUND;
        unsafe { MessageBoxW(null_mut(), wide(text).as_ptr(), wide(TITLE).as_ptr(), style) };
    }
}
