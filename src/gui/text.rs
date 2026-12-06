//! Turning index data into display text, in the user's own format.

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::Globalization::*;
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

/// WTF-8 to UTF-16 without losing unpaired surrogates, so that paths stay exact.
pub fn to_wide(mut b: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(b.len());
    while let Some(&first) = b.first() {
        let len = match first {
            0..0x80 => 1,
            0x80..0xE0 => 2,
            0xE0..0xF0 => 3,
            _ => 4,
        }
        .min(b.len());
        let (head, rest) = b.split_at(len);
        b = rest;
        let lead = if len == 1 { first as u32 } else { first as u32 & (0x7F >> len) };
        let code = head[1..].iter().fold(lead, |v, &x| v << 6 | (x & 0x3F) as u32);
        match u16::try_from(code) {
            Ok(unit) => out.push(unit),
            Err(_) => {
                let c = char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER);
                out.extend_from_slice(c.encode_utf16(&mut [0; 2]));
            }
        }
    }
    out
}

pub fn full_path(folder: &[u8], name: &[u8]) -> Vec<u16> {
    let mut path = to_wide(folder);
    if path.last() != Some(&(b'\\' as u16)) {
        path.push(b'\\' as u16);
    }
    path.extend(to_wide(name));
    path
}

/// The folder a path is in, NUL-terminated. The path may be too.
pub fn folder_of(path: &[u16]) -> Vec<u16> {
    let end = path.iter().rposition(|&c| c == b'\\' as u16).unwrap_or(0);
    // "C:" would mean the current folder of that drive.
    let keep = if end == 2 { 3 } else { end };
    path[..keep].iter().copied().chain([0]).collect()
}

/// A name that was typed, the way Windows would store it, or why it cannot be one.
pub fn file_name(typed: &str) -> Result<&str, &'static str> {
    let name = typed.trim().trim_end_matches(['.', ' ']);
    if name.contains(|c: char| c < ' ' || r#"\/:*?"<>|"#.contains(c)) {
        return Err(r#"a name cannot contain any of \ / : * ? " < > |"#);
    }
    if name.is_empty() { Err("the name is empty") } else { Ok(name) }
}

/// Where the word before a position begins. Anything that is not a letter or digit separates
/// words, and belongs to the one before it.
pub fn word_start(text: &[u16], at: usize) -> usize {
    let in_word = |&c: &u16| char::from_u32(c as u32).is_none_or(|c| c.is_alphanumeric() || c == '_');
    let end = text[..at].iter().rposition(in_word).map_or(0, |i| i + 1);
    text[..end].iter().rposition(|c| !in_word(c)).map_or(0, |i| i + 1)
}

/// Lowercase, without the dot. Empty if there is none.
pub fn extension(name: &[u8]) -> String {
    match name.iter().rposition(|&b| b == b'.') {
        Some(dot) if dot > 0 => String::from_utf8_lossy(&name[dot + 1..]).to_lowercase(),
        _ => String::new(),
    }
}

pub struct Formats {
    thousands: String,
}

impl Formats {
    pub fn new() -> Self {
        let mut buf = [0u16; 8];
        let n = unsafe { GetLocaleInfoEx(std::ptr::null(), LOCALE_STHOUSAND, buf.as_mut_ptr(), buf.len() as i32) };
        Self { thousands: String::from_utf16_lossy(&buf[..(n as usize).saturating_sub(1)]) }
    }

    pub fn number(&self, n: u64) -> String {
        let digits = n.to_string();
        let mut out = String::new();
        for (i, d) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                out += &self.thousands;
            }
            out.push(d);
        }
        out
    }

    /// In kilobytes, rounded up.
    pub fn size(&self, bytes: u64) -> String {
        format!("{} KB", self.number(bytes.div_ceil(1024)))
    }
}

/// In this computer's time zone. `None` for 0, which means unknown.
pub fn local_time(unix: u32) -> Option<SYSTEMTIME> {
    if unix == 0 {
        return None;
    }
    let ticks = (unix as u64 + 11_644_473_600) * 10_000_000;
    let utc = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    unsafe {
        let mut system: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        let ok = FileTimeToSystemTime(&utc, &mut system) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &system, &mut local) != 0;
        ok.then_some(local)
    }
}

/// Short local date and time.
pub fn date(unix: u32) -> String {
    let Some(local) = local_time(unix) else { return String::new() };
    unsafe {
        let null = std::ptr::null();
        let mut buf = [0u16; 64];
        let n = GetDateFormatEx(null, DATE_SHORTDATE, &local, null, buf.as_mut_ptr(), 64, null);
        let mut out = String::from_utf16_lossy(&buf[..(n as usize).saturating_sub(1)]);
        let n = GetTimeFormatEx(null, TIME_NOSECONDS, &local, null, buf.as_mut_ptr(), 64);
        out.push(' ');
        out += &String::from_utf16_lossy(&buf[..(n as usize).saturating_sub(1)]);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_names_exactly() {
        for s in ["plain.txt", "Отчет 2024.docx", "日本😀"] {
            assert_eq!(to_wide(s.as_bytes()), s.encode_utf16().collect::<Vec<_>>());
        }
        assert_eq!(to_wide(&[0x41, 0xED, 0xA0, 0x80, 0x42]), [0x41, 0xD800, 0x42]);
        assert_eq!(to_wide(&[0xFF]).len(), 1);
    }

    #[test]
    fn builds_paths() {
        let path = |f: &str, n: &str| String::from_utf16(&full_path(f.as_bytes(), n.as_bytes())).unwrap();
        assert_eq!(path("C:", "a"), r"C:\a");
        assert_eq!(path(r"C:\x", "a"), r"C:\x\a");
    }

    #[test]
    fn finds_folders() {
        for (path, want) in [(r"C:\a", r"C:\"), (r"C:\x y\a.txt", r"C:\x y"), ("a", "")] {
            let wide: Vec<u16> = path.encode_utf16().collect();
            assert_eq!(folder_of(&wide), want.encode_utf16().chain([0]).collect::<Vec<_>>());
        }
    }

    #[test]
    fn checks_names() {
        assert_eq!(file_name("  a b.txt . "), Ok("a b.txt"));
        assert_eq!(file_name(".gitignore"), Ok(".gitignore"));
        for bad in ["", " ", "..", "a/b", r"a\b", "a:b", "what?", "a\tb", "\"x\""] {
            assert!(file_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn finds_words() {
        for (text, want) in [
            ("one two", "one "),
            ("one two  ", "one "),
            (r"C:\folder\", r"C:\"),
            (r"C:\", ""),
            ("*.txt", "*."),
            ("отчёт 2024", "отчёт "),
            ("a😀b", ""),
            ("...", ""),
            ("", ""),
        ] {
            let wide: Vec<u16> = text.encode_utf16().collect();
            let start = word_start(&wide, wide.len());
            assert_eq!(String::from_utf16(&wide[..start]).unwrap(), want);
        }
    }

    #[test]
    fn finds_extensions() {
        for (name, want) in [("a.TXT", "txt"), ("a.tar.gz", "gz"), (".gitignore", ""), ("none", "")] {
            assert_eq!(extension(name.as_bytes()), want);
        }
    }

    #[test]
    fn formats_numbers() {
        let f = Formats { thousands: ",".into() };
        assert_eq!([0, 999, 1000, 1234567].map(|n| f.number(n)), ["0", "999", "1,000", "1,234,567"]);
        assert_eq!([0, 1, 1024, 1025].map(|n| f.size(n)), ["0 KB", "1 KB", "1 KB", "2 KB"]);
        assert!(date(1_700_000_000).contains("2023"));
        assert_eq!(date(0), "");
    }
}
