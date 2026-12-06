//! What kind of thing each file is, with its icon; and the places that are not plain folders:
//! This PC with its drives, and the folders everyone has, such as Downloads.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex, OnceLock};

use windows_sys::Win32::Globalization::SetThreadUILanguage;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOVABLE;
use windows_sys::Win32::UI::Shell::*;

use super::listing::{Entry, Settings, extension, text, wide, z};

/// Types whose files each have an icon of their own.
const OWN_ICONS: [&str; 11] = ["exe", "ico", "lnk", "url", "cur", "ani", "scr", "msc", "cpl", "appref-ms", "website"];

/// Folders mostly of these are shown with big pictures.
const PICTURES: [&str; 22] = [
    "jpg", "jpeg", "png", "gif", "bmp", "tif", "tiff", "webp", "heic", "heif", "avif", "ico", "jfif", "raw", "cr2",
    "nef", "dng", "arw", "svg", "psd", "jxl", "dds",
];
const VIDEOS: [&str; 12] = ["mp4", "mkv", "avi", "mov", "wmv", "webm", "m4v", "mpg", "mpeg", "3gp", "flv", "ts"];

#[derive(Clone)]
struct Type {
    kind: Arc<[u16]>,
    icon: i32,
    /// Windows knows the type, so its extension is hidden when Explorer hides those.
    known: bool,
}

fn types() -> &'static Mutex<HashMap<Vec<u16>, Type>> {
    static TYPES: OnceLock<Mutex<HashMap<Vec<u16>, Type>>> = OnceLock::new();
    TYPES.get_or_init(Mutex::default)
}

/// In English, like the rest of the window, as far as Windows has it.
unsafe fn english<T>(f: impl FnOnce() -> T) -> T {
    unsafe {
        let before = SetThreadUILanguage(0x0409);
        let out = f();
        SetThreadUILanguage(before);
        out
    }
}

unsafe fn file_info(path: &[u16], attributes: u32, flags: SHGFI_FLAGS) -> Option<SHFILEINFOW> {
    unsafe {
        let mut info: SHFILEINFOW = std::mem::zeroed();
        let path = z(path);
        let ok = SHGetFileInfoW(path.as_ptr(), attributes, &mut info, size_of_val(&info) as u32, flags) != 0;
        ok.then_some(info)
    }
}

fn type_name(info: &SHFILEINFOW) -> Vec<u16> {
    let end = info.szTypeName.iter().position(|&c| c == 0).unwrap_or(info.szTypeName.len());
    info.szTypeName[..end].to_vec()
}

fn of_type(extension: &[u16]) -> Type {
    if let Some(t) = types().lock().unwrap().get(extension) {
        return t.clone();
    }
    let dir = extension == b"\\".map(|b| b as u16);
    let t = unsafe {
        let (sample, attributes) = if dir {
            (wide("folder"), FILE_ATTRIBUTE_DIRECTORY)
        } else {
            let mut s = wide("x.");
            s.extend_from_slice(extension);
            (s, FILE_ATTRIBUTE_NORMAL)
        };
        let known = dir || (!extension.is_empty() && is_registered(extension));
        let flags = SHGFI_USEFILEATTRIBUTES | SHGFI_SYSICONINDEX | SHGFI_SMALLICON;
        let icon = file_info(&sample, attributes, flags).map_or(0, |i| i.iIcon);
        // Asked apart: together with the icon, Windows leaves the name out.
        let named = english(|| file_info(&sample, attributes, SHGFI_USEFILEATTRIBUTES | SHGFI_TYPENAME));
        let mut kind = named.as_ref().map(type_name).unwrap_or_default();
        if dir {
            kind = wide("File folder");
        } else if !known || kind.is_empty() {
            // As Explorer names them, whatever language Windows would fall back to.
            kind = if extension.is_empty() {
                wide("File")
            } else {
                wide(&format!("{} File", text(extension).to_uppercase()))
            };
        }
        Type { kind: kind.into(), icon, known }
    };
    types().lock().unwrap().insert(extension.to_vec(), t.clone());
    t
}

unsafe fn is_registered(extension: &[u16]) -> bool {
    unsafe {
        let mut name = wide(".");
        name.extend_from_slice(extension);
        let mut key: HKEY = null_mut();
        let found = RegOpenKeyExW(HKEY_CLASSES_ROOT, z(&name).as_ptr(), 0, KEY_READ, &mut key) == 0;
        if found {
            RegCloseKey(key);
        }
        found
    }
}

/// Fills in what depends on the type of a file that was just read.
pub fn describe(e: &mut Entry, settings: Settings) {
    if e.is_dir() {
        let t = of_type(&wide("\\"));
        e.kind = t.kind;
        e.icon = t.icon;
        // Folders that may have an icon of their own have one of these.
        e.own_icon = e.attributes & (FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_SYSTEM) != 0;
        return;
    }
    let ext = extension(&e.name);
    let t = of_type(&ext);
    e.kind = t.kind;
    e.icon = t.icon;
    let ext_text = text(&ext);
    e.own_icon = OWN_ICONS.contains(&ext_text.as_str());
    if !settings.extensions && t.known && !ext.is_empty() {
        e.shown = (e.name.len() - ext.len() - 1).min(u16::MAX as usize) as u16;
    }
}

pub fn folder_icon() -> i32 {
    of_type(&wide("\\")).icon
}

pub fn is_picture_or_video(e: &Entry) -> bool {
    let ext = text(&extension(&e.name));
    PICTURES.contains(&ext.as_str()) || VIDEOS.contains(&ext.as_str())
}

// ---- places

pub struct Known {
    pub name: &'static str,
    pub path: Vec<u16>,
}

/// The folders shown under Quick access and in This PC, those that exist.
pub fn known_folders() -> Vec<Known> {
    let ids = [
        ("Desktop", FOLDERID_Desktop),
        ("Downloads", FOLDERID_Downloads),
        ("Documents", FOLDERID_Documents),
        ("Pictures", FOLDERID_Pictures),
        ("Music", FOLDERID_Music),
        ("Videos", FOLDERID_Videos),
    ];
    let mut out = Vec::new();
    for (name, id) in ids {
        unsafe {
            let mut raw = null_mut();
            if SHGetKnownFolderPath(&id, 0, null_mut(), &mut raw) >= 0 && !raw.is_null() {
                let len = (0..).take_while(|&i| *raw.add(i) != 0).count();
                let path = std::slice::from_raw_parts(raw, len).to_vec();
                if GetFileAttributesW(z(&path).as_ptr()) != INVALID_FILE_ATTRIBUTES {
                    out.push(Known { name, path });
                }
            }
            CoTaskMemFree(raw as *const _);
        }
    }
    out
}

/// A folder in Quick access, as Explorer shows it there.
#[derive(Clone, Debug, PartialEq)]
pub struct Pinned {
    pub name: Vec<u16>,
    pub path: Vec<u16>,
    pub icon: i32,
}

/// Remembered for the next window, so that it does not wait.
static QUICK: Mutex<Option<Vec<Pinned>>> = Mutex::new(None);

pub fn quick_access_known() -> Option<Vec<Pinned>> {
    QUICK.lock().unwrap().clone()
}

/// Quick access as Explorer shows it on the left: folders pinned there, then those used often if
/// Explorer shows them. `None` if Windows would not say; COM must be ready on this thread.
pub fn quick_access() -> Option<Vec<Pinned>> {
    use crate::com::Object;
    use windows_sys::core::{GUID, HRESULT, PWSTR};
    const ISHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
    const IENUM_SHELL_ITEMS: GUID = GUID::from_u128(0x70629033_e363_4a28_a567_0db78006e6d7);
    const BHID_ENUM_ITEMS: GUID = GUID::from_u128(0x94f60519_2850_4924_aa5a_d15e84868039);
    // Positions in each interface's table.
    const ISHELL_ITEM2: GUID = GUID::from_u128(0x7e9fb0d3_919f_4307_ab2e_9b1860310c93);
    const GET_BOOL: usize = 20;
    type GetBool =
        unsafe extern "system" fn(*mut c_void, *const windows_sys::Win32::Foundation::PROPERTYKEY, *mut i32) -> HRESULT;
    const BIND_TO_HANDLER: usize = 3;
    const GET_DISPLAY_NAME: usize = 5;
    const NEXT: usize = 3;
    type Bind =
        unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
    type Name = unsafe extern "system" fn(*mut c_void, SIGDN, *mut PWSTR) -> HRESULT;
    type Next = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void, *mut u32) -> HRESULT;
    unsafe {
        let name = |item: &Object, kind: SIGDN| -> Option<Vec<u16>> {
            let f: Name = std::mem::transmute(item.method(GET_DISPLAY_NAME));
            let mut raw: PWSTR = null_mut();
            if f(item.0, kind, &mut raw) < 0 || raw.is_null() {
                return None;
            }
            let len = (0..).take_while(|&i| *raw.add(i) != 0).count();
            let text = std::slice::from_raw_parts(raw, len).to_vec();
            CoTaskMemFree(raw as *const _);
            Some(text)
        };
        let folder = Object::from_call(|out| {
            SHCreateItemFromParsingName(z(&wide(QUICK_ACCESS)).as_ptr(), null_mut(), &ISHELL_ITEM, out)
        })
        .ok()?;
        let bind: Bind = std::mem::transmute(folder.method(BIND_TO_HANDLER));
        let items =
            Object::from_call(|out| bind(folder.0, null_mut(), &BHID_ENUM_ITEMS, &IENUM_SHELL_ITEMS, out)).ok()?;
        let next: Next = std::mem::transmute(items.method(NEXT));
        let mut pinned_key: windows_sys::Win32::Foundation::PROPERTYKEY = std::mem::zeroed();
        let has_pinned_key = windows_sys::Win32::UI::Shell::PropertiesSystem::PSGetPropertyKeyFromName(
            z(&wide("System.Home.IsPinned")).as_ptr(),
            &mut pinned_key,
        ) >= 0;
        // The standard folders by the names issai gives them, as Explorer shows them.
        let known = known_folders();
        let (mut pinned, mut frequent) = (Vec::new(), Vec::new());
        // Recent files come after the folders; a few hundred at most.
        for _ in 0..400 {
            let mut raw = null_mut();
            let mut fetched = 0;
            if next(items.0, 1, &mut raw, &mut fetched) != 0 || fetched == 0 || raw.is_null() {
                break;
            }
            let item = Object(raw.cast());
            let Some(path) = name(&item, SIGDN_FILESYSPATH) else { continue };
            let attributes = GetFileAttributesW(z(&path).as_ptr());
            if attributes == INVALID_FILE_ATTRIBUTES || attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                continue;
            }
            // In English, as issai is and as Explorer shows them here.
            let shown = match known.iter().find(|k| super::listing::same_path(&k.path, &path)) {
                Some(k) => wide(k.name),
                None => english(|| name(&item, SIGDN_NORMALDISPLAY)).unwrap_or_else(|| path.clone()),
            };
            // Pinned first, as on the left in Explorer, where Windows lists them in another order.
            let is_pinned = has_pinned_key
                && item.query(&ISHELL_ITEM2).is_ok_and(|item2| {
                    let get: GetBool = std::mem::transmute(item2.method(GET_BOOL));
                    let mut on = 0;
                    get(item2.0, &pinned_key, &mut on) >= 0 && on != 0
                });
            let folder = Pinned { name: shown, icon: own_icon(&path), path };
            if is_pinned { pinned.push(folder) } else { frequent.push(folder) }
        }
        let mut out = pinned;
        out.append(&mut frequent);
        *QUICK.lock().unwrap() = Some(out.clone());
        Some(out)
    }
}

/// Where Windows keeps what is pinned to Quick access; written to when that changes.
pub fn quick_access_store() -> Option<(Vec<u16>, Vec<u16>)> {
    let appdata = std::env::var("APPDATA").ok()?;
    let folder = format!(r"{appdata}\Microsoft\Windows\Recent\AutomaticDestinations");
    let file = format!(r"{folder}\f01b4d95cf55d32a.automaticDestinations-ms");
    Some((wide(&folder), wide(&file)))
}

#[derive(Clone, Debug)]
pub struct Drive {
    /// Such as `C:\`.
    pub root: Vec<u16>,
    /// Such as "Local Disk (C:)".
    pub label: Vec<u16>,
    pub kind: Vec<u16>,
    pub icon: i32,
    pub space: Option<(u64, u64)>,
}

pub fn drive_letters() -> Vec<Vec<u16>> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8).filter(|i| mask & (1 << i) != 0).map(|i| wide(&format!("{}:\\", (b'A' + i) as char))).collect()
}

/// What Explorer shows for each drive. Can take a while for drives on the network.
pub fn drives() -> Vec<Drive> {
    drive_letters()
        .into_iter()
        .map(|root| unsafe {
            let flags = SHGFI_DISPLAYNAME | SHGFI_TYPENAME | SHGFI_SYSICONINDEX | SHGFI_SMALLICON;
            let info = english(|| file_info(&root, 0, flags));
            let label = info
                .as_ref()
                .map(|i| {
                    let end = i.szDisplayName.iter().position(|&c| c == 0).unwrap_or(0);
                    i.szDisplayName[..end].to_vec()
                })
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| root[..2].to_vec());
            let (mut free, mut total) = (0u64, 0u64);
            let removable = GetDriveTypeW(z(&root).as_ptr()) == DRIVE_REMOVABLE;
            let has_space = !removable
                || GetVolumeInformationW(
                    z(&root).as_ptr(),
                    null_mut(),
                    0,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    0,
                ) != 0;
            let space = (has_space && GetDiskFreeSpaceExW(z(&root).as_ptr(), &mut free, &mut total, null_mut()) != 0)
                .then_some((total, free));
            Drive {
                label,
                kind: info.as_ref().map(type_name).unwrap_or_default(),
                icon: info.map_or(0, |i| i.iIcon),
                space,
                root,
            }
        })
        .collect()
}

/// This PC: the usual folders, then the drives.
pub fn computer() -> Vec<Entry> {
    let mut out = Vec::new();
    for k in known_folders() {
        let mut e = Entry {
            name: k.path.clone().into(),
            label: Some(wide(k.name).into()),
            attributes: FILE_ATTRIBUTE_DIRECTORY,
            key: super::listing::sort_key(&wide(k.name)),
            own_icon: true,
            ..Default::default()
        };
        describe(&mut e, Settings::default());
        e.own_icon = true;
        out.push(e);
    }
    for d in drives() {
        out.push(Entry {
            key: super::listing::sort_key(&d.label),
            name: d.root.into(),
            label: Some(d.label.into()),
            attributes: FILE_ATTRIBUTE_DIRECTORY,
            kind: d.kind.into(),
            icon: d.icon,
            space: d.space,
            ..Default::default()
        });
    }
    out
}

/// An icon of the shell's own, such as This PC's, by its parsing name.
pub fn shell_icon(name: &str) -> i32 {
    unsafe {
        let mut id = null_mut();
        if SHParseDisplayName(z(&wide(name)).as_ptr(), null_mut(), &mut id, 0, null_mut()) < 0 {
            return 0;
        }
        let mut info: SHFILEINFOW = std::mem::zeroed();
        SHGetFileInfoW(
            id as *const u16,
            0,
            &mut info,
            size_of_val(&info) as u32,
            SHGFI_PIDL | SHGFI_SYSICONINDEX | SHGFI_SMALLICON,
        );
        CoTaskMemFree(id as *const _);
        info.iIcon
    }
}

pub const THIS_PC: &str = "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}";
pub const QUICK_ACCESS: &str = "shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}";

/// The icon a file or folder has of its own, as Explorer shows it.
pub fn own_icon(path: &[u16]) -> i32 {
    unsafe { file_info(path, 0, SHGFI_SYSICONINDEX | SHGFI_SMALLICON).map_or(-1, |i| i.iIcon) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_types_as_explorer_does() {
        unsafe { windows_sys::Win32::System::Com::CoInitializeEx(std::ptr::null(), 2) };
        let kind = |name: &str| {
            let mut e = Entry { name: wide(name).into(), shown: name.len() as u16, ..Default::default() };
            describe(&mut e, Settings { extensions: false, ..Settings::default() });
            (text(&e.kind), text(e.display()))
        };
        // Its name depends on what opens it on this computer.
        let (txt, shown) = kind("a.txt");
        assert!(!txt.is_empty() && shown == "a", "{txt} {shown}");
        assert_eq!(kind("a.zzqq"), ("ZZQQ File".into(), "a.zzqq".into()));
        assert_eq!(kind("noext"), ("File".into(), "noext".into()));
        let mut dir =
            Entry { name: wide("x.txt").into(), attributes: FILE_ATTRIBUTE_DIRECTORY, shown: 5, ..Default::default() };
        describe(&mut dir, Settings::default());
        assert_eq!((text(&dir.kind), text(dir.display())), ("File folder".into(), "x.txt".into()));
    }

    #[test]
    fn reads_quick_access() {
        unsafe { windows_sys::Win32::System::Com::CoInitializeEx(std::ptr::null(), 2) };
        let quick = quick_access().expect("Windows has Quick access");
        assert!(quick.iter().all(|p| !p.name.is_empty() && !p.path.is_empty()));
        assert_eq!(quick_access_known(), Some(quick));
        let (folder, file) = quick_access_store().unwrap();
        assert!(std::path::Path::new(&text(&folder)).is_dir() && std::path::Path::new(&text(&file)).is_file());
    }

    #[test]
    fn knows_this_computer() {
        let all = computer();
        assert!(all.iter().any(|e| text(&e.name) == "C:\\" && e.space.is_some_and(|(t, f)| t >= f && t > 0)));
        assert!(all.iter().any(|e| e.label.as_deref().is_some_and(|l| text(l) == "Downloads")));
    }
}
