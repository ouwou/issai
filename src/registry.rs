//! Reading and changing the registry. Values are kept as they are, whatever is in them, so that
//! one that is moved arrives unchanged.

use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::Registry::*;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn check(status: WIN32_ERROR) -> io::Result<()> {
    if status == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(status as i32)) }
}

/// Whose settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Root {
    User,
    /// Of everyone, which takes administrator rights to change.
    Machine,
    Classes,
}

impl Root {
    fn key(self) -> HKEY {
        match self {
            Root::User => HKEY_CURRENT_USER,
            Root::Machine => HKEY_LOCAL_MACHINE,
            Root::Classes => HKEY_CLASSES_ROOT,
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            Root::User => "HKCU",
            Root::Machine => "HKLM",
            Root::Classes => "HKCR",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Value {
    kind: REG_VALUE_TYPE,
    data: Vec<u8>,
}

impl Value {
    pub fn text(text: &str) -> Self {
        Self { kind: REG_SZ, data: wide(text).into_iter().flat_map(u16::to_le_bytes).collect() }
    }

    pub fn number(n: u32) -> Self {
        Self { kind: REG_DWORD, data: n.to_le_bytes().to_vec() }
    }

    pub fn bytes(data: Vec<u8>) -> Self {
        Self { kind: REG_BINARY, data }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn as_number(&self) -> Option<u32> {
        let data = self.data.as_slice().try_into().ok()?;
        (self.kind == REG_DWORD).then(|| u32::from_le_bytes(data))
    }

    /// All texts in it: one, or several for the kind that holds a list.
    pub fn as_texts(&self) -> Vec<String> {
        if ![REG_SZ, REG_EXPAND_SZ, REG_MULTI_SZ].contains(&self.kind) {
            return Vec::new();
        }
        let units: Vec<u16> = self.data.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let texts = units.split(|&c| c == 0).take_while(|t| !t.is_empty()).map(String::from_utf16_lossy);
        if self.kind == REG_MULTI_SZ { texts.collect() } else { texts.take(1).collect() }
    }

    /// The same text without its first character.
    pub fn without_first(&self) -> Self {
        Self { kind: self.kind, data: self.data.get(2..).unwrap_or_default().to_vec() }
    }

    pub fn as_text(&self) -> Option<String> {
        self.as_texts().into_iter().next()
    }
}

/// Fills in the likes of `%ProgramFiles%`.
pub fn expand(text: &str) -> String {
    if !text.contains('%') {
        return text.to_string();
    }
    let from = wide(text);
    let mut out = vec![0u16; 4096];
    let len = unsafe { ExpandEnvironmentStringsW(from.as_ptr(), out.as_mut_ptr(), out.len() as u32) } as usize;
    if len == 0 || len > out.len() { text.to_string() } else { String::from_utf16_lossy(&out[..len - 1]) }
}

pub struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

impl Key {
    /// To read only.
    pub fn open(root: Root, path: &str) -> io::Result<Self> {
        let mut key = null_mut();
        check(unsafe { RegOpenKeyExW(root.key(), wide(path).as_ptr(), 0, KEY_READ, &mut key) })?;
        Ok(Self(key))
    }

    /// To read and change, made if it is not there.
    pub fn create(root: Root, path: &str) -> io::Result<Self> {
        let (mut key, none, access) = (null_mut(), null_mut(), KEY_READ | KEY_WRITE);
        let (path, security) = (wide(path), null());
        check(unsafe {
            RegCreateKeyExW(root.key(), path.as_ptr(), 0, none, 0, access, security, &mut key, null_mut())
        })?;
        Ok(Self(key))
    }

    /// How many keys and values it has.
    pub fn counts(&self) -> io::Result<(u32, u32)> {
        let (mut keys, mut values, none) = (0, 0, null_mut());
        check(unsafe {
            RegQueryInfoKeyW(
                self.0,
                null_mut(),
                none,
                null(),
                &mut keys,
                none,
                none,
                &mut values,
                none,
                none,
                none,
                null_mut(),
            )
        })?;
        Ok((keys, values))
    }

    pub fn keys(&self) -> Vec<String> {
        let mut out = Vec::new();
        // No key has a longer name.
        let mut name = [0u16; 256];
        for i in 0.. {
            let (mut len, none) = (name.len() as u32, null_mut());
            let status =
                unsafe { RegEnumKeyExW(self.0, i, name.as_mut_ptr(), &mut len, null(), null_mut(), none, null_mut()) };
            if status != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&name[..len as usize]));
        }
        out
    }

    /// The names of its values. The default one has none.
    pub fn names(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut name = vec![0u16; 16_384];
        for i in 0.. {
            let (mut len, none) = (name.len() as u32, null_mut());
            let status =
                unsafe { RegEnumValueW(self.0, i, name.as_mut_ptr(), &mut len, null(), none, null_mut(), null_mut()) };
            if status != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&name[..len as usize]));
        }
        out
    }

    pub fn get(&self, name: &str) -> Option<Value> {
        let name = wide(name);
        let mut data = vec![0u8; 1024];
        loop {
            let (mut kind, mut len) = (0, data.len() as u32);
            let status =
                unsafe { RegQueryValueExW(self.0, name.as_ptr(), null(), &mut kind, data.as_mut_ptr(), &mut len) };
            match status {
                ERROR_SUCCESS => {
                    data.truncate(len as usize);
                    return Some(Value { kind, data });
                }
                ERROR_MORE_DATA => data.resize((len as usize).max(data.len() * 2), 0),
                _ => return None,
            }
        }
    }

    pub fn text(&self, name: &str) -> Option<String> {
        self.get(name)?.as_text()
    }

    pub fn number(&self, name: &str) -> Option<u32> {
        self.get(name)?.as_number()
    }

    pub fn set(&self, name: &str, value: &Value) -> io::Result<()> {
        // To a text without an end, Windows adds what follows in memory if that is a zero.
        let (name, data) = (wide(name), [&value.data[..], &[0xFF; 2]].concat());
        let len = value.data.len() as u32;
        check(unsafe { RegSetValueExW(self.0, name.as_ptr(), 0, value.kind, data.as_ptr(), len) })
    }

    pub fn delete(&self, name: &str) -> io::Result<()> {
        check(unsafe { RegDeleteValueW(self.0, wide(name).as_ptr()) })
    }
}

/// Deletes a key if there is nothing in it.
pub fn delete_if_empty(root: Root, path: &str) {
    if Key::open(root, path).and_then(|k| k.counts()).is_ok_and(|c| c == (0, 0)) {
        unsafe { RegDeleteKeyW(root.key(), wide(path).as_ptr()) };
    }
}

/// Deletes a key with all that is in it. It does not have to be there.
pub fn delete_tree(root: Root, path: &str) -> io::Result<()> {
    match unsafe { RegDeleteTreeW(root.key(), wide(path).as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        status => check(status),
    }
}

/// A key to test with, which is gone afterwards.
#[cfg(test)]
pub struct Scratch(pub String);

#[cfg(test)]
impl Scratch {
    pub fn new(name: &str) -> Self {
        Self(format!(r"Software\issai-test-{}-{name}", std::process::id()))
    }
}

#[cfg(test)]
impl Drop for Scratch {
    fn drop(&mut self) {
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&self.0).as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_values_as_they_are() {
        let scratch = Scratch::new("registry");
        assert!(Key::open(Root::User, &scratch.0).is_err());
        let key = Key::create(Root::User, &scratch.0).unwrap();
        let list: Vec<u8> = "one\0two\0\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let values = [
            ("text", Value::text(r#""C:\a b.exe" -x"#)),
            ("number", Value::number(7)),
            ("bytes", Value::bytes(vec![3; 3000])),
            ("list", Value { kind: REG_MULTI_SZ, data: list }),
            // Without an end, as some programs leave them.
            ("cut", Value { kind: REG_EXPAND_SZ, data: vec![b'%', 0, b'x', 0] }),
            ("", Value::text("")),
        ];
        for (name, value) in &values {
            key.set(name, value).unwrap();
            assert_eq!(key.get(name).as_ref(), Some(value), "{name}");
        }
        let mut names = key.names();
        names.sort();
        assert_eq!(names, ["", "bytes", "cut", "list", "number", "text"]);
        assert_eq!((key.number("number"), key.number("text")), (Some(7), None));
        assert_eq!(key.get("list").unwrap().as_texts(), ["one", "two"]);
        assert_eq!((key.text("cut").as_deref(), key.text(""), key.text("bytes")), (Some("%x"), None, None));
        Key::create(Root::User, &format!(r"{}\below", scratch.0)).unwrap();
        assert_eq!((key.keys(), key.counts().unwrap()), (vec!["below".to_string()], (1, 6)));

        delete_if_empty(Root::User, &scratch.0);
        assert!(Key::open(Root::User, &scratch.0).is_ok());
        delete_if_empty(Root::User, &format!(r"{}\below", scratch.0));
        assert!(key.keys().is_empty());
        key.delete("text").unwrap();
        assert!(key.get("text").is_none() && key.delete("text").is_err());
    }

    #[test]
    fn expands() {
        let windows = std::env::var("SystemRoot").unwrap();
        assert_eq!(expand(r"%SystemRoot%\x.exe %1"), format!(r"{windows}\x.exe %1"));
        assert_eq!(expand("plain"), "plain");
    }
}
