//! Checking for a newer version, when asked or once a day if that was turned on, and installing
//! it if the user wants to.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::{App, TITLE, tray, wide};
use crate::update::{self, CURRENT, Installer, Release};

pub const WM_UPDATE: u32 = WM_APP + 8;
pub const TIMER: usize = 7;
/// How often to see whether a day has passed. The first time is also this long after starting,
/// when there is enough else to do.
const EVERY_MS: u32 = 10 * 60 * 1000;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Most lines of what is new to show.
const LINES: usize = 12;

pub enum Event {
    Checked {
        /// Whether someone is waiting to hear, also if there is nothing new.
        asked: bool,
        result: Result<Option<Release>, String>,
    },
    Progress(String),
    /// Only if it was not installed.
    Failed(String),
    Stopped,
}

fn send(window: isize, event: Event) {
    let boxed = Box::into_raw(Box::new(event));
    unsafe {
        if PostMessageW(window as HWND, WM_UPDATE, 0, boxed as LPARAM) == 0 {
            drop(Box::from_raw(boxed));
        }
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whether a day has passed. Also if the clock was set back since.
fn is_due(checked: u64, now: u64) -> bool {
    now < checked || now - checked >= DAY.as_secs()
}

fn install(window: isize, release: &Release) -> std::io::Result<()> {
    let mut told = 0;
    let installer: Installer = update::download(release, |bytes| {
        let megabytes = bytes >> 20;
        if megabytes > told {
            told = megabytes;
            send(window, Event::Progress(format!("Downloading issai {}: {megabytes} MB", release.version)));
        }
    })?;
    send(window, Event::Progress(format!("Installing issai {}...", release.version)));
    installer.run()
}

impl App {
    /// Starts looking for updates, or stops, as chosen.
    pub unsafe fn schedule_updates(&self) {
        unsafe {
            if !self.dev && self.config.borrow().updates {
                SetTimer(self.window.get(), TIMER, EVERY_MS, None);
            } else {
                KillTimer(self.window.get(), TIMER);
            }
        }
    }

    pub fn update_timer(&self) {
        if is_due(self.config.borrow().update_checked, now()) {
            self.check_for_updates(false);
        }
    }

    pub fn check_for_updates(&self, asked: bool) {
        if self.updating.get() {
            return;
        }
        if asked {
            self.set_status("Checking for updates...");
        }
        // Also if it fails, so as not to ask again and again.
        self.config.borrow_mut().update_checked = now();
        self.save();
        let window = self.window.get() as isize;
        std::thread::spawn(move || {
            let result = update::check().map_err(|e| e.to_string());
            send(window, Event::Checked { asked, result });
        });
    }

    pub unsafe fn update_event(&self, event: Event) {
        unsafe {
            match event {
                Event::Checked { asked: true, result } => {
                    self.set_status("");
                    match result {
                        Ok(Some(release)) => self.offer(release),
                        Ok(None) => {
                            let text = format!("You have the latest version, {CURRENT}.");
                            self.say(&text, MB_OK | MB_ICONINFORMATION);
                        }
                        Err(e) => {
                            self.say(&format!("Could not check for updates: {e}."), MB_OK | MB_ICONWARNING);
                        }
                    }
                }
                // Nobody asked, so each version is mentioned once, and problems not at all.
                Event::Checked { result: Ok(Some(release)), .. } => {
                    if self.config.borrow().update_told != release.version {
                        self.config.borrow_mut().update_told = release.version.clone();
                        self.save();
                        let text = format!("issai {} is available. Click here to see what is new.", release.version);
                        tray::notify(self.window.get(), &text);
                        *self.update.borrow_mut() = Some(release);
                    }
                }
                Event::Checked { .. } => {}
                Event::Progress(text) => self.set_status(&text),
                Event::Failed(e) => {
                    self.updating.set(false);
                    self.set_status("");
                    self.say(&format!("issai was not updated: {e}."), MB_OK | MB_ICONWARNING);
                }
                Event::Stopped => {
                    self.updating.set(false);
                    self.set_status("issai was not updated");
                }
            }
        }
    }

    /// The user clicked the notification, which may also have been about something else.
    pub unsafe fn update_clicked(&self) {
        let release = self.update.borrow_mut().take();
        if let Some(release) = release {
            unsafe {
                self.show();
                self.offer(release);
            }
        }
    }

    unsafe fn say(&self, text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
        unsafe { MessageBoxW(self.window.get(), wide(text).as_ptr(), wide(TITLE).as_ptr(), style) }
    }

    unsafe fn offer(&self, release: Release) {
        let new = release.summary(LINES);
        let text = format!(
            "issai {} is available. You have {CURRENT}.\n\n{new}\n\nInstall it now? issai closes and opens again.",
            release.version
        );
        unsafe {
            if self.say(&text, MB_YESNO | MB_ICONQUESTION) != IDYES || self.updating.replace(true) {
                return;
            }
        }
        self.set_status(&format!("Downloading issai {}...", release.version));
        let window = self.window.get() as isize;
        std::thread::spawn(move || {
            // Installing closes this program, so coming back means that it did not happen.
            match install(window, &release) {
                Ok(()) => send(window, Event::Stopped),
                Err(e) => send(window, Event::Failed(e.to_string())),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_once_a_day() {
        assert!(is_due(0, 1_800_000_000) && is_due(1000, 1000 + 86_400));
        assert!(!is_due(1000, 1000) && !is_due(1000, 1000 + 86_399));
        assert!(is_due(5000, 1000));
    }
}
