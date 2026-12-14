//! Does what was chosen. Whatever may take a while does so on a thread of its own, after the box
//! is gone.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows_sys::Win32::System::Power::SetSuspendState;
use windows_sys::Win32::System::Shutdown::LockWorkStation;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::fixed::Command;
use super::{Action, Launcher, now};
use crate::gui::integrate::window::Window;
use crate::gui::{browse_to, changes, copy, quit, search_for, shell, show_in_folder, tasks, usage, wide};

fn apart(what: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || unsafe {
        OleInitialize(null());
        what();
        OleUninitialize();
    });
}

/// Something Windows knows how to open: an app, an address, a page of its settings.
fn start(what: String, arguments: &'static str, verb: &'static str) {
    apart(move || unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC;
        let (what, arguments, verb) = (wide(&what), wide(arguments), wide(verb));
        info.lpVerb = if verb.len() > 1 { verb.as_ptr() } else { null() };
        info.lpFile = what.as_ptr();
        info.lpParameters = arguments.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        ShellExecuteExW(&mut info);
    });
}

/// A program of Windows.
fn system(file: &str, arguments: &'static str) {
    let path = crate::admin::windows_dir().join("System32").join(file);
    start(path.to_string_lossy().into_owned(), arguments, "open");
}

impl Launcher {
    pub(super) unsafe fn run(&self, at: usize, control: bool, shift: bool) {
        let Some(item) = self.items.borrow().get(at).cloned() else { return };
        unsafe {
            if let Action::Command(c) = item.action
                && c.asks()
                && self.sure.get() != item.id
            {
                self.chosen.set(at);
                self.sure.set(item.id);
                return self.update(true);
            }
            if let Some(id) = item.id {
                self.memory.borrow_mut().picked(&self.text(), id, now());
                let _ = self.memory.borrow().save();
            }
            // A test only wants to know what is learned.
            if self.offscreen {
                return self.hide(false);
            }
            // Whatever is started may come to the front, once this is out of the way.
            AllowSetForegroundWindow(ASFW_ANY);
            if let Action::Window(w) = item.action {
                let w = w as HWND;
                if IsIconic(w) != 0 {
                    ShowWindowAsync(w, SW_RESTORE);
                }
                SetForegroundWindow(w);
                return self.hide(false);
            }
            let explorer = self.scope.borrow().as_ref().map_or(0, |s| s.window);
            self.hide(true);
            let reveal = control && !shift;
            let verb = if control && shift { "runas" } else { "" };
            match item.action {
                Action::App(_, target) if reveal && !target.is_empty() => {
                    apart(move || show_in_folder(&wide(&target)));
                }
                Action::App(id, _) => start(format!(r"shell:AppsFolder\{id}"), "", verb),
                Action::File(mut path) => {
                    path.push(0);
                    apart(move || {
                        if reveal {
                            return show_in_folder(&path);
                        }
                        let verb = wide(verb);
                        shell(null_mut(), &path, if verb.len() > 1 { verb.as_ptr() } else { null() });
                    });
                }
                Action::Found(path, is_folder) => {
                    let end: Vec<u16> = path.iter().copied().chain([0]).collect();
                    if control {
                        return apart(move || shell(null_mut(), &end, null()));
                    }
                    apart(move || {
                        let there = Window::of(explorer as HWND);
                        let went = there.and_then(|w| if is_folder { w.open(&path) } else { w.reveal(&path) });
                        // It was closed in the meantime, or does not let itself be told.
                        if went.is_err() {
                            show_in_folder(&end);
                        }
                    });
                }
                Action::Setting(page) => start(format!("ms-settings:{page}"), "", ""),
                Action::Web(address) => start(address, "", ""),
                Action::Copy(text) => copy(self.window, text.encode_utf16().collect()),
                Action::Search(text) => search_for(&text),
                Action::Command(c) => self.command(c),
                Action::Window(_) => {}
            }
        }
    }

    unsafe fn command(&self, command: Command) {
        unsafe {
            match command {
                Command::Lock => {
                    LockWorkStation();
                }
                // Through rundll32 it would hibernate, where that is turned on.
                Command::Sleep => apart(|| {
                    SetSuspendState(false, false, false);
                }),
                Command::Restart => system("shutdown.exe", "/r /t 0"),
                Command::ShutDown => system("shutdown.exe", "/s /t 0"),
                Command::SignOut => system("shutdown.exe", "/l"),
                // Windows asks whether to.
                Command::EmptyBin => apart(|| {
                    SHEmptyRecycleBinW(null_mut(), null(), 0);
                }),
                Command::Files => browse_to(""),
                Command::Usage => usage::open(&self.pipe, None, None, self.dev, false),
                Command::Changes => changes::open(&self.pipe, None, self.dev, false),
                Command::Tasks => tasks::open(&self.pipe, None, false),
                Command::Quit => quit(),
            }
        }
    }
}
