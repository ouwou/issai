//! Where a volume's index may live.
//!
//! Encryption cannot be detected reliably, so a volume's names are never saved on a different
//! volume: a saved index is exactly as protected as the files it lists. Anything that might be
//! dismounted, locked or ejected is kept in RAM, because a mapped file would get in the way.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

use crate::volume::{self, Drive, Volume};

const FILE: &str = "drives.txt";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Auto,
    Save,
    Ram,
    Skip,
}

const NAMES: [(&str, Mode); 4] = [("auto", Mode::Auto), ("save", Mode::Save), ("ram", Mode::Ram), ("skip", Mode::Skip)];

impl Mode {
    pub fn parse(s: &str) -> Option<Self> {
        NAMES.iter().find(|n| n.0.eq_ignore_ascii_case(s)).map(|n| n.1)
    }

    fn name(self) -> &'static str {
        NAMES.iter().find(|n| n.1 == self).expect("all modes are listed").0
    }
}

/// Choices made by the user, by volume serial number because drive letters change.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Settings(HashMap<u64, Mode>);

impl Settings {
    /// Unreadable settings must not silently turn "skip" into "auto", so errors are errors.
    pub fn load(dir: &Path) -> io::Result<Self> {
        match fs::read_to_string(dir.join(FILE)) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    fn parse(text: &str) -> io::Result<Self> {
        let line = |l: &str| {
            let (serial, mode) = l.split_once(' ')?;
            Some((u64::from_str_radix(serial, 16).ok()?, Mode::parse(mode.trim())?))
        };
        let lines = text.lines().filter(|l| !l.trim().is_empty());
        lines
            .map(|l| line(l).ok_or_else(|| io::Error::other(format!("bad line in {FILE}: {l}"))))
            .collect::<io::Result<_>>()
            .map(Self)
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let temp = dir.join("drives.tmp");
        fs::write(&temp, self.format())?;
        fs::rename(temp, dir.join(FILE))
    }

    fn format(&self) -> String {
        let mut lines: Vec<String> =
            self.0.iter().map(|(serial, mode)| format!("{serial:016x} {}\n", mode.name())).collect();
        lines.sort();
        lines.concat()
    }

    pub fn get(&self, serial: u64) -> Mode {
        self.0.get(&serial).copied().unwrap_or_default()
    }

    pub fn set(&mut self, serial: u64, mode: Mode) {
        if mode == Mode::Auto {
            self.0.remove(&serial);
        } else {
            self.0.insert(serial, mode);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub save: bool,
    /// Whether the saved index may stay open as a mapped file.
    pub map: bool,
    /// Why it is not saved, or not mapped.
    pub reason: String,
}

/// `mode` must not be `Skip`.
pub fn plan(drive: &Drive, vol: &Volume, mode: Mode) -> Plan {
    let obstacle = if drive.letter == crate::admin::system_letter() {
        // Cannot be dismounted while Windows runs.
        None
    } else {
        obstacle(drive, vol)
    };
    decide(mode, obstacle)
}

fn decide(mode: Mode, obstacle: Option<String>) -> Plan {
    let map = obstacle.is_none();
    match mode {
        Mode::Ram | Mode::Skip => Plan { save: false, map: false, reason: "your setting".into() },
        Mode::Save => Plan { save: true, map, reason: obstacle.unwrap_or_default() },
        Mode::Auto => Plan { save: map, map, reason: obstacle.unwrap_or_default() },
    }
}

/// What speaks against keeping a file open on this volume.
fn obstacle(drive: &Drive, vol: &Volume) -> Option<String> {
    if let Err(why) = volume::check_internal(drive) {
        return Some(why);
    }
    match vol.is_plain_on_disk() {
        Ok(true) => None,
        Ok(false) => Some("encrypted drive".into()),
        Err(e) => Some(format!("cannot check for encryption: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip() {
        let mut s = Settings::default();
        s.set(0xAB, Mode::Skip);
        s.set(u64::MAX, Mode::Save);
        s.set(5, Mode::Ram);
        s.set(5, Mode::Auto);
        assert_eq!(s.format(), "00000000000000ab skip\nffffffffffffffff save\n");
        assert_eq!(Settings::parse(&s.format()).unwrap(), s);
        assert_eq!((s.get(0xAB), s.get(5)), (Mode::Skip, Mode::Auto));
        assert!(Settings::parse("zz skip").is_err());
        assert!(Settings::parse("ab whatever").is_err());
    }

    #[test]
    fn only_saves_without_obstacles_unless_told_to() {
        let usb = || Some("USB drive".to_string());
        let outcome = |mode, obstacle| {
            let p = decide(mode, obstacle);
            (p.save, p.map)
        };
        assert_eq!(outcome(Mode::Auto, None), (true, true));
        assert_eq!(outcome(Mode::Auto, usb()), (false, false));
        assert_eq!(outcome(Mode::Save, usb()), (true, false));
        assert_eq!(outcome(Mode::Ram, None), (false, false));
        assert_eq!(decide(Mode::Auto, usb()).reason, "USB drive");
    }
}
