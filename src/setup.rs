//! The program people download. It holds the others and installs them.

use std::process::ExitCode;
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

pub fn run(console: &Program, window: &Program, library: &Program) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let given = |name: &str| args.iter().any(|a| a == name);
    let (quiet, elevated) = (given(QUIET), given(ELEVATED));
    // Updating closes it; it comes back even when nothing is shown.
    let was_running = !elevated && service::window_running();
    if elevated || admin::is_elevated() {
        match service::install(console, Some(window), Some(library)) {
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
    let config = Config::load();
    if config.claude {
        let outcome = mcp::connect(true, config.claude_guard);
        if !outcome.problems.is_empty() {
            say(
                &format!("issai was installed, but Claude cannot use it yet:\n\n{}", outcome.problems.join("\n")),
                quiet,
            );
        }
    }
    let started = if !quiet {
        service::start_window(false)
    } else if was_running && !service::window_running() {
        service::start_window(true)
    } else {
        Ok(())
    };
    if let Err(e) = started {
        say(&format!("issai was installed, but did not open: {e}"), quiet);
    }
    ExitCode::SUCCESS
}

fn say(text: &str, quiet: bool) {
    if quiet {
        eprintln!("{text}");
    } else {
        let style = MB_ICONWARNING | MB_SETFOREGROUND;
        unsafe { MessageBoxW(null_mut(), wide(text).as_ptr(), wide(TITLE).as_ptr(), style) };
    }
}
