//! What programs call themselves and their icons, which take Windows longest to find out. Read on
//! several threads at once, and remembered: there are only so many programs.

use std::collections::HashMap;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Globalization::SetThreadUILanguage;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::UI::Shell::*;

use crate::gui::wide;

/// More are no faster: Windows lets only so many look for icons at a time.
const THREADS: usize = 4;
/// How often to tell what there is so far.
const OFTEN: Duration = Duration::from_millis(40);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Program {
    /// Such as "Google Chrome", or empty.
    pub title: String,
    /// Such as "Google LLC", or empty. Only what it says: anyone can say so.
    pub company: String,
    /// In the system's image list, or -1.
    pub icon: i32,
}

impl Default for Program {
    fn default() -> Self {
        Self { title: String::new(), company: String::new(), icon: -1 }
    }
}

/// Programs by path. Those being read are there without anything yet.
#[derive(Clone, Default)]
pub struct Programs(Arc<Mutex<HashMap<String, Option<Program>>>>);

impl Programs {
    pub fn get(&self, path: &str) -> Option<Program> {
        self.0.lock().unwrap().get(path).cloned().flatten()
    }

    /// Reads those that are not known yet, in this order, and hands them over as they come, on
    /// other threads.
    pub fn read(&self, mut paths: Vec<String>, deliver: impl Fn(Vec<(String, Program)>) + Send + Sync + 'static) {
        {
            let mut known = self.0.lock().unwrap();
            paths.retain(|p| !p.is_empty() && !known.contains_key(p) && known.insert(p.clone(), None).is_none());
        }
        if paths.is_empty() {
            return;
        }
        let known = self.0.clone();
        let read = move || {
            let next = AtomicUsize::new(0);
            let found = Mutex::new((Vec::new(), Instant::now()));
            std::thread::scope(|s| {
                let read = || {
                    unsafe {
                        // For icons. Names in English, as the rest of issai is.
                        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
                        SetThreadUILanguage(0x0409);
                    }
                    while let Some(path) = paths.get(next.fetch_add(1, Relaxed)) {
                        let [title, company] = described(path).unwrap_or_default();
                        let mut icon = icon_of(path);
                        if icon < 0 && std::path::Path::new(path).exists() {
                            // Windows fails at times when a lot goes on, and this is remembered.
                            std::thread::sleep(OFTEN);
                            icon = icon_of(path);
                        }
                        let program = Program { title, company, icon };
                        known.lock().unwrap().insert(path.clone(), Some(program.clone()));
                        let mut found = found.lock().unwrap();
                        found.0.push((path.clone(), program));
                        if found.1.elapsed() > OFTEN {
                            found.1 = Instant::now();
                            deliver(std::mem::take(&mut found.0));
                        }
                    }
                    unsafe { CoUninitialize() };
                };
                // Fewer do as well, when there is no memory for more.
                for _ in 1..THREADS.min(paths.len()) {
                    let _ = std::thread::Builder::new().spawn_scoped(s, read);
                }
                read();
            });
            let rest = found.into_inner().unwrap().0;
            if !rest.is_empty() {
                deliver(rest);
            }
        };
        let _ = std::thread::Builder::new().spawn(read);
    }
}

/// What a program calls itself and its maker in its version information.
fn described(path: &str) -> Option<[String; 2]> {
    let name = wide(path);
    unsafe {
        let mut unused = 0;
        let size = GetFileVersionInfoSizeExW(FILE_VER_GET_LOCALISED, name.as_ptr(), &mut unused);
        if size == 0 {
            return None;
        }
        let mut info = vec![0u8; size as usize];
        if GetFileVersionInfoExW(FILE_VER_GET_LOCALISED, name.as_ptr(), 0, size, info.as_mut_ptr().cast()) == 0 {
            return None;
        }
        let value = |key: &str| {
            let (mut at, mut len) = (null_mut(), 0);
            let found = VerQueryValueW(info.as_ptr().cast(), wide(key).as_ptr(), &mut at, &mut len) != 0;
            (found && !at.is_null() && len > 0).then_some((at, len as usize))
        };
        let (at, bytes) = value(r"\VarFileInfo\Translation")?;
        let language = std::slice::from_raw_parts(at as *const u16, bytes / 2);
        let [language, codepage, ..] = language else { return None };
        Some(["FileDescription", "CompanyName"].map(|name| {
            let Some((at, len)) = value(&format!(r"\StringFileInfo\{language:04x}{codepage:04x}\{name}")) else {
                return String::new();
            };
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(at as *const u16, len));
            text.split('\0').next().unwrap_or_default().trim().to_string()
        }))
    }
}

fn icon_of(path: &str) -> i32 {
    unsafe {
        let mut info: SHFILEINFOW = std::mem::zeroed();
        let flags = SHGFI_SYSICONINDEX | SHGFI_SMALLICON;
        match SHGetFileInfoW(wide(path).as_ptr(), 0, &mut info, size_of_val(&info) as u32, flags) {
            0 => -1,
            _ => info.iIcon,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn reads_each_once() {
        let windows = crate::admin::windows_dir();
        let explorer = windows.join("explorer.exe").to_str().unwrap().to_string();
        let missing = r"C:\no such thing.exe".to_string();
        let programs = Programs::default();
        let (to, from) = channel();
        let to = Mutex::new(to);
        let deliver = move |found: Vec<_>| to.lock().unwrap().send(found).unwrap();
        programs.read(vec![explorer.clone(), missing.clone(), explorer.clone(), String::new()], deliver);
        // Ends once the last thread is done with it.
        let mut found: Vec<(String, Program)> = from.iter().flatten().collect();
        found.sort();
        assert_eq!(found.len(), 2);
        let known = programs.get(&explorer).unwrap();
        assert!(!known.title.is_empty() && known.company.contains("Microsoft") && known.icon >= 0);
        assert_eq!(programs.get(&missing).unwrap().title, "");
        // Known now, also by copies.
        programs.clone().read(vec![explorer], |_| panic!("read again"));
        std::thread::sleep(Duration::from_millis(50));
    }
}
