//! Every app there is, as Windows lists them: those of the start menu and of the Store.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::io;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::PROPERTYKEY;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, SHGetKnownFolderItem, SIGDN, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING,
};
use windows_sys::core::{GUID, HRESULT};

use super::rank::Name;
use crate::com::{Object, check};
use crate::registry::{Key, Root};

const ISHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
const ISHELL_ITEM2: GUID = GUID::from_u128(0x7e9fb0d3_919f_4307_ab2e_9b1860310c93);
const IENUM_SHELL_ITEMS: GUID = GUID::from_u128(0x70629033_e363_4a28_a567_0db78006e6d7);
const BIND_TO_HANDLER: usize = 3;
const GET_DISPLAY_NAME: usize = 5;
const GET_STRING: usize = 17;
const NEXT: usize = 3;
const TARGET: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xb9b4b3fc_2b51_4a42_b5d8_324146afcf25), pid: 2 };

pub struct App {
    pub title: String,
    /// What Windows starts it by.
    pub id: String,
    /// The program's path, or empty for those of the Store.
    pub target: String,
    pub name: Name,
    /// Such as "WINWORD" for Word.
    pub others: Vec<Name>,
    /// Something to read or remove rather than to run.
    pub minor: bool,
    /// How much it was used before issai counted, from 0.
    pub before: f32,
}

/// Takes a few hundred milliseconds. COM has to be initialised.
pub fn list(now: u32) -> Vec<App> {
    let pinned = pinned();
    let counted = counted(now);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let _ = each(|title, id, target| {
        if title.is_empty() || !seen.insert(id.to_lowercase()) {
            return;
        }
        let stem = Path::new(&target).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let others = if stem.is_empty() || stem.eq_ignore_ascii_case(&title) { vec![] } else { vec![Name::new(&stem)] };
        let mut before = counted.get(&id.to_lowercase()).copied().unwrap_or(0.0);
        if pinned.contains(&title.to_lowercase()) {
            before = before.max(4.0);
        }
        let minor = is_minor(&title, &target) || is_gone(&id);
        out.push(App { name: Name::new(&title), others, minor, before, title, id, target });
    });
    out
}

fn is_minor(title: &str, target: &str) -> bool {
    let title = title.to_lowercase();
    let words = ["uninstall", "readme", "read me", "documentation", "website", "web site", "license", "release notes"];
    let more = ["manual", "what's new", "changelog", "faq", "homepage", "home page", " help", "support center"];
    let target = target.to_lowercase();
    words.iter().chain(&more).any(|w| title.contains(w))
        || target.starts_with("http")
        || [".html", ".htm", ".url", ".txt", ".chm", ".pdf", ".rtf", ".md"].iter().any(|e| target.ends_with(e))
}

/// A game of Steam that is not installed any more.
fn is_gone(id: &str) -> bool {
    let Some(game) = id.strip_prefix("steam://rungameid/") else { return false };
    let key = Key::open(Root::User, &format!(r"Software\Valve\Steam\Apps\{game}"));
    key.is_ok_and(|k| k.number("Installed") == Some(0))
}

fn each(mut take: impl FnMut(String, String, String)) -> io::Result<()> {
    type Bind =
        unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
    type Next = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void, *mut u32) -> HRESULT;
    unsafe {
        let folder =
            Object::from_call(|out| SHGetKnownFolderItem(&FOLDERID_AppsFolder, 0, null_mut(), &ISHELL_ITEM, out))?;
        let bind: Bind = std::mem::transmute(folder.method(BIND_TO_HANDLER));
        let all = Object::from_call(|out| bind(folder.0, null_mut(), &BHID_EnumItems, &IENUM_SHELL_ITEMS, out))?;
        let next: Next = std::mem::transmute(all.method(NEXT));
        loop {
            let (mut item, mut got) = (null_mut(), 0);
            if next(all.0, 1, &mut item, &mut got) != 0 || got == 0 || item.is_null() {
                return Ok(());
            }
            let item = Object(item);
            let (Ok(title), Ok(id)) = (name(&item, SIGDN_NORMALDISPLAY), name(&item, SIGDN_PARENTRELATIVEPARSING))
            else {
                continue;
            };
            take(title, id, target(&item).unwrap_or_default());
        }
    }
}

unsafe fn taken(text: *mut u16) -> String {
    unsafe {
        if text.is_null() {
            return String::new();
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        CoTaskMemFree(text.cast());
        out
    }
}

unsafe fn name(item: &Object, how: SIGDN) -> io::Result<String> {
    type Get = unsafe extern "system" fn(*mut c_void, SIGDN, *mut *mut u16) -> HRESULT;
    unsafe {
        let get: Get = std::mem::transmute(item.method(GET_DISPLAY_NAME));
        let mut text = null_mut();
        check(get(item.0, how, &mut text))?;
        Ok(taken(text))
    }
}

unsafe fn target(item: &Object) -> io::Result<String> {
    type Get = unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *mut *mut u16) -> HRESULT;
    unsafe {
        let item = item.query(&ISHELL_ITEM2)?;
        let get: Get = std::mem::transmute(item.method(GET_STRING));
        let mut text = null_mut();
        check(get(item.0, &TARGET, &mut text))?;
        Ok(taken(text))
    }
}

/// The names of what is pinned to the taskbar.
fn pinned() -> HashSet<String> {
    let Some(data) = std::env::var_os("APPDATA") else { return HashSet::new() };
    let folder = Path::new(&data).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar");
    let files = std::fs::read_dir(folder).into_iter().flatten().flatten();
    files.filter_map(|f| Some(f.path().file_stem()?.to_string_lossy().to_lowercase())).collect()
}

/// How often each app was started lately, where Windows is allowed to count that.
fn counted(now: u32) -> HashMap<String, f32> {
    const COUNTS: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\UserAssist\{CEBFF5CD-ACE2-4F4F-9178-9926F41749EA}\Count";
    let Ok(key) = Key::open(Root::User, COUNTS) else { return HashMap::new() };
    let read = |name: String| {
        let data = key.get(&name)?;
        let data = data.as_bytes();
        let times = u32::from_le_bytes(data.get(4..8)?.try_into().ok()?);
        let last = u64::from_le_bytes(data.get(60..68)?.try_into().ok()?) / 10_000_000;
        let days = (now as u64).saturating_sub(last.saturating_sub(11_644_473_600)) as f32 / 86_400.0;
        Some((rotated(&name).to_lowercase(), times as f32 * 0.5f32.powf(days / 45.0)))
    };
    key.names().into_iter().filter_map(read).collect()
}

/// Windows writes these names with each letter 13 further on.
fn rotated(name: &str) -> String {
    let turn = |c: char, first: u8| ((c as u8 - first + 13) % 26 + first) as char;
    let each = |c| match c {
        'a'..='z' => turn(c, b'a'),
        'A'..='Z' => turn(c, b'A'),
        c => c,
    };
    name.chars().map(each).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};

    #[test]
    fn lists_apps() {
        unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        let all = list(1_800_000_000);
        assert!(all.len() > 5, "{}", all.len());
        assert!(all.iter().any(|a| a.target.to_lowercase().ends_with(".exe")));
        assert!(all.iter().all(|a| !a.title.is_empty() && !a.id.is_empty()));
    }

    #[test]
    fn knows_what_is_minor() {
        assert!(is_minor("Uninstall Blender", "") && is_minor("Guide", r"C:\a\guide.HTML"));
        assert!(!is_minor("Blender", r"C:\blender.exe"));
        assert_eq!(rotated("Zvpebfbsg.Jvaqbjf"), "Microsoft.Windows");
    }
}
