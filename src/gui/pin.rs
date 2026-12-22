//! "Pin to ..." in the menus of files, for a program that shows pinned things, such as a taskbar.
//! Such a program names itself in the registry, and is run with `--pin` and the path.

use std::io;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::ptr::null_mut;

use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::wide;
use crate::registry::{Key, Root};
use crate::volume;

/// Its default value is the program, and `Name` is what to call it.
const KEY: &str = r"Software\issai\Pin";
const LONGEST_NAME: usize = 40;

#[derive(Debug, PartialEq)]
pub struct Pinner {
    program: String,
    name: String,
}

/// Whatever can pin this file or folder now, if anything can.
pub fn offered(path: &str) -> Option<Pinner> {
    read(KEY).filter(|_| may_be_written_down(path))
}

fn read(key: &str) -> Option<Pinner> {
    let key = Key::open(Root::User, key).ok()?;
    let program = key.text("")?;
    let name: String = key.text("Name")?.chars().filter(|c| !c.is_control()).take(LONGEST_NAME).collect();
    let name = name.trim().to_string();
    let file = Path::new(&program);
    let is_program = file.is_absolute() && file.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    (is_program && !name.is_empty() && file.is_file()).then_some(Pinner { program, name })
}

/// Pinning stores the path on another drive, where nothing of one that is encrypted or comes and
/// goes should end up. A link may lead to one, too.
fn may_be_written_down(path: &str) -> bool {
    let stays = |path: &str| {
        let path = path.strip_prefix(r"\\?\").unwrap_or(path);
        let &[letter, b':', ..] = path.as_bytes() else { return false };
        letter.is_ascii_alphabetic() && !volume::is_private(letter as char)
    };
    stays(path) && std::fs::canonicalize(path).is_ok_and(|real| stays(&real.to_string_lossy()))
}

impl Pinner {
    /// For a menu.
    pub fn title(&self) -> String {
        format!("Pin to {}", self.name.replace('&', "&&"))
    }

    /// In the background, and says so only if it fails.
    pub fn pin(self, path: String) {
        std::thread::spawn(move || {
            let Err(e) = self.run(&path) else { return };
            let text = wide(&format!("{} did not pin {path}: {e}", self.name));
            let style = MB_ICONWARNING | MB_SETFOREGROUND;
            unsafe { MessageBoxW(null_mut(), text.as_ptr(), wide(super::TITLE).as_ptr(), style) };
        });
    }

    fn run(&self, path: &str) -> io::Result<()> {
        let status = Command::new(&self.program).arg("--pin").arg(path).creation_flags(CREATE_NO_WINDOW).status()?;
        match status.code() {
            Some(0) => Ok(()),
            code => Err(io::Error::other(format!("it ended with code {}", code.unwrap_or(-1)))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{Scratch, Value};

    #[test]
    fn reads_what_can_pin() {
        let scratch = Scratch::new("pin");
        let path = &scratch.0;
        assert_eq!(read(path), None);
        let key = Key::create(Root::User, path).unwrap();
        let program = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        key.set("", &Value::text(&program)).unwrap();
        assert_eq!(read(path), None, "without a name");
        key.set("Name", &Value::text(" Pins &\tmore ")).unwrap();
        let pinner = read(path).unwrap();
        assert_eq!(pinner.title(), "Pin to Pins &&more");
        for wrong in [r"C:\does\not\exist.exe", r"C:\Windows\win.ini", "cmd.exe", ""] {
            key.set("", &Value::text(wrong)).unwrap();
            assert_eq!(read(path), None, "{wrong}");
        }
    }

    #[test]
    fn says_when_it_was_not_pinned() {
        let system = std::env::var("SystemRoot").unwrap() + r"\System32\";
        let run = |program: &str| Pinner { program: format!("{system}{program}"), name: "x".into() }.run("x");
        // It takes no options.
        assert!(run("hostname.exe").is_err());
        assert!(run("does-not-exist.exe").is_err());
    }

    #[test]
    fn keeps_quiet_about_drives_that_come_and_go() {
        assert!(may_be_written_down(&std::env::var("SystemRoot").unwrap()));
        for path in [r"\\server\share\a.txt", "a.txt", "", r"C:\does\not\exist"] {
            assert!(!may_be_written_down(path), "{path}");
        }
        for drive in volume::drives().iter().filter(|d| d.is_veracrypt()) {
            assert!(!may_be_written_down(&format!(r"{}:\", drive.letter)));
        }
    }
}
