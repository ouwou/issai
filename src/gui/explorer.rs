//! Explorer's own menu and commands for files.

use std::cell::RefCell;
use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};
use std::time::Duration;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Com::{
    CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL,
};
use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::{DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, OleSetClipboard};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, VK_CONTROL, VK_LBUTTON, VK_RBUTTON, VK_SHIFT,
};
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{GUID, HRESULT};

use super::text::folder_of;
use crate::com::{Object, check};

const ICONTEXT_MENU: GUID = GUID::from_u128(0x000214e4_0000_0000_c000_000000000046);
const ICONTEXT_MENU2: GUID = GUID::from_u128(0x000214f4_0000_0000_c000_000000000046);
const ICONTEXT_MENU3: GUID = GUID::from_u128(0xbcfce0a0_ec17_11d0_8d10_00a0c90f2719);

const ISHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
const IDATA_OBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);
const FILE_OPERATION: GUID = GUID::from_u128(0x3ad05575_8857_4850_9277_11b85bdb8e09);
const IFILE_OPERATION: GUID = GUID::from_u128(0x947aab5f_0a5c_4c13_b4d6_4bf7836fc9f8);
const USER_CANCELLED: HRESULT = 0x800704C7_u32 as i32;
const COPYENGINE_CANCELLED: HRESULT = 0x80270000_u32 as i32;

// Positions of the methods used in each interface's table.
const BIND_TO_HANDLER: usize = 3;
const DATA_SET: usize = 7;
const OPERATION_SET_FLAGS: usize = 5;
const OPERATION_SET_OWNER: usize = 9;
const OPERATION_RENAME_ITEM: usize = 12;
const OPERATION_DELETE_ITEMS: usize = 19;
const OPERATION_PERFORM: usize = 21;
const OPERATION_WAS_ABORTED: usize = 22;
const MENU_QUERY: usize = 3;
const MENU_INVOKE: usize = 4;
const MENU_GET_STRING: usize = 5;
const MENU2_HANDLE: usize = 6;
const MENU3_HANDLE: usize = 7;

/// Explorer's entries use ids from here on.
pub const FIRST: u32 = 1000;
const LAST: u32 = 0x7FFF;

/// Files that exist.
pub struct Files {
    array: Object,
    /// That of the first file, NUL-terminated.
    folder: Vec<u16>,
}

/// Explorer's menu for files that are all in one folder.
pub struct Menu {
    object: Object,
    folder: Vec<u16>,
}

struct IdLists(Vec<*mut ITEMIDLIST>);

impl Drop for IdLists {
    fn drop(&mut self) {
        self.0.iter().for_each(|&i| unsafe { CoTaskMemFree(i as *const c_void) });
    }
}

impl Files {
    /// For NUL-terminated paths. Files that no longer exist are left out; fails if none do.
    pub unsafe fn new(paths: &[Vec<u16>]) -> io::Result<Self> {
        let mut ids = IdLists(Vec::new());
        unsafe {
            for path in paths {
                let mut id = null_mut();
                if SHParseDisplayName(path.as_ptr(), null_mut(), &mut id, 0, null_mut()) >= 0 {
                    ids.0.push(id);
                }
            }
            if ids.0.is_empty() {
                return Err(io::Error::other(if paths.len() == 1 {
                    "the file no longer exists"
                } else {
                    "none of the files exist any more"
                }));
            }
            let pointers = ids.0.as_ptr() as *const *const ITEMIDLIST;
            let array = Object::from_call(|out| SHCreateShellItemArrayFromIDLists(ids.0.len() as u32, pointers, out))?;
            Ok(Self { array, folder: folder_of(&paths[0]) })
        }
    }

    pub unsafe fn bind(&self, handler: &GUID, interface: &GUID) -> io::Result<Object> {
        unsafe { bind(&self.array, handler, interface) }
    }

    /// Fails for files in different folders. (The desktop offers a menu for those, but its
    /// commands report success without doing anything.)
    pub unsafe fn menu(&self) -> io::Result<Menu> {
        unsafe { Ok(Menu { object: self.bind(&BHID_SFUIObject, &ICONTEXT_MENU)?, folder: self.folder.clone() }) }
    }

    pub unsafe fn data(&self) -> io::Result<Object> {
        unsafe { self.bind(&BHID_DataObject, &IDATA_OBJECT) }
    }

    /// Puts the files on the clipboard, to be copied when pasted.
    pub unsafe fn copy(&self) -> io::Result<()> {
        unsafe { self.to_clipboard(DROPEFFECT_COPY | DROPEFFECT_LINK) }
    }

    /// Puts the files on the clipboard, to be moved when pasted.
    pub unsafe fn cut(&self) -> io::Result<()> {
        unsafe { self.to_clipboard(DROPEFFECT_MOVE) }
    }

    unsafe fn to_clipboard(&self, effect: DROPEFFECT) -> io::Result<()> {
        unsafe {
            let data = self.data()?;
            prefer(&data, effect)?;
            // Another program may have it open for a moment, such as one that keeps what is copied.
            let mut outcome = OleSetClipboard(data.0);
            for _ in 0..30 {
                if outcome != CLIPBRD_E_CANT_OPEN {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
                outcome = OleSetClipboard(data.0);
            }
            if outcome == CLIPBRD_E_CANT_OPEN {
                return Err(io::Error::other("another program is using the clipboard, try again"));
            }
            check(outcome)
        }
    }

    pub unsafe fn properties(&self) -> io::Result<()> {
        unsafe { check(SHMultiFileProperties(self.data()?.0, 0)) }
    }

    /// Moves the files to the recycle bin, asking as Explorer would.
    pub unsafe fn delete(&self, owner: HWND) -> io::Result<()> {
        unsafe { self.delete_with(owner, FOF_WANTNUKEWARNING | FOFX_RECYCLEONDELETE) }
    }

    /// Deletes the files without the recycle bin, after asking.
    pub unsafe fn delete_for_good(&self, owner: HWND) -> io::Result<()> {
        unsafe { self.delete_with(owner, 0) }
    }

    unsafe fn delete_with(&self, owner: HWND, flags: u32) -> io::Result<()> {
        type DeleteItems = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
        unsafe {
            let op = Operation::new(owner, flags)?;
            let delete: DeleteItems = std::mem::transmute(op.0.method(OPERATION_DELETE_ITEMS));
            check(delete(op.0.0, self.array.0))?;
            op.perform().map(|_| ())
        }
    }

    /// Lets the user drag the files somewhere.
    pub unsafe fn drag(&self, owner: HWND) -> io::Result<()> {
        let mut effect = 0;
        unsafe {
            let data = self.data()?;
            // Getting here can take a moment. Once let go, it would drop at once.
            if ![VK_LBUTTON, VK_RBUTTON].iter().any(|&b| GetAsyncKeyState(b as i32) < 0) {
                return Ok(());
            }
            // Without a source, Windows provides the one that Explorer uses.
            let effects = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
            check(SHDoDragDrop(owner, data.0, null_mut(), effects, &mut effect))
        }
    }
}

/// Says in the data what pasting it should do.
unsafe fn prefer(data: &Object, effect: DROPEFFECT) -> io::Result<()> {
    type SetData = unsafe extern "system" fn(*mut c_void, *const FORMATETC, *const STGMEDIUM, i32) -> HRESULT;
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, size_of::<DROPEFFECT>());
        if memory.is_null() {
            return Err(io::Error::last_os_error());
        }
        *(GlobalLock(memory) as *mut DROPEFFECT) = effect;
        GlobalUnlock(memory);
        let format = FORMATETC {
            cfFormat: RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) as u16,
            ptd: null_mut(),
            dwAspect: DVASPECT_CONTENT,
            lindex: -1,
            tymed: TYMED_HGLOBAL as u32,
        };
        let mut medium: STGMEDIUM = std::mem::zeroed();
        medium.tymed = TYMED_HGLOBAL as u32;
        medium.u.hGlobal = memory;
        let f: SetData = std::mem::transmute(data.method(DATA_SET));
        // On success the data owns the memory.
        let outcome = check(f(data.0, &format, &medium, 1));
        if outcome.is_err() {
            GlobalFree(memory);
        }
        outcome
    }
}

/// For one item and for an array of them, which have this in the same place.
unsafe fn bind(items: &Object, handler: &GUID, interface: &GUID) -> io::Result<Object> {
    type Bind =
        unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
    unsafe {
        let f: Bind = std::mem::transmute(items.method(BIND_TO_HANDLER));
        Object::from_call(|out| f(items.0, null_mut(), handler, interface, out))
    }
}

/// The menu for the empty space in a folder, NUL-terminated: New, Paste and Properties.
pub unsafe fn background(folder: &[u16]) -> io::Result<Menu> {
    unsafe {
        let item =
            Object::from_call(|out| SHCreateItemFromParsingName(folder.as_ptr(), null_mut(), &ISHELL_ITEM, out))?;
        // Only a folder by itself has one, and no list of files, not even of one.
        let object = bind(&item, &BHID_SFViewObject, &ICONTEXT_MENU)?;
        Ok(Menu { object, folder: folder.to_vec() })
    }
}

/// Gives a file another name, both NUL-terminated. Returns false if the user changed their mind.
pub unsafe fn rename(owner: HWND, path: &[u16], name: &[u16]) -> io::Result<bool> {
    unsafe { rename_with(owner, path, name, 0) }
}

unsafe fn rename_with(owner: HWND, path: &[u16], name: &[u16], more_flags: u32) -> io::Result<bool> {
    type RenameItem = unsafe extern "system" fn(*mut c_void, *mut c_void, *const u16, *mut c_void) -> HRESULT;
    unsafe {
        let item = Object::from_call(|out| SHCreateItemFromParsingName(path.as_ptr(), null_mut(), &ISHELL_ITEM, out))?;
        let op = Operation::new(owner, more_flags)?;
        let rename: RenameItem = std::mem::transmute(op.0.method(OPERATION_RENAME_ITEM));
        check(rename(op.0.0, item.0, name.as_ptr(), null_mut()))?;
        op.perform()
    }
}

/// Something that Explorer does with files, and can undo.
struct Operation(Object);

impl Operation {
    unsafe fn new(owner: HWND, flags: u32) -> io::Result<Self> {
        type SetFlags = unsafe extern "system" fn(*mut c_void, u32) -> HRESULT;
        type SetOwner = unsafe extern "system" fn(*mut c_void, HWND) -> HRESULT;
        unsafe {
            let op = Object::from_call(|out| {
                CoCreateInstance(&FILE_OPERATION, null_mut(), CLSCTX_ALL, &IFILE_OPERATION, out)
            })?;
            let set_flags: SetFlags = std::mem::transmute(op.method(OPERATION_SET_FLAGS));
            check(set_flags(op.0, FOF_ALLOWUNDO | flags))?;
            let set_owner: SetOwner = std::mem::transmute(op.method(OPERATION_SET_OWNER));
            check(set_owner(op.0, owner))?;
            Ok(Self(op))
        }
    }

    /// Returns false if the user changed their mind.
    unsafe fn perform(&self) -> io::Result<bool> {
        type Perform = unsafe extern "system" fn(*mut c_void) -> HRESULT;
        type WasAborted = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
        unsafe {
            let perform: Perform = std::mem::transmute(self.0.method(OPERATION_PERFORM));
            match perform(self.0.0) {
                USER_CANCELLED | COPYENGINE_CANCELLED => return Ok(false),
                other => check(other)?,
            }
            let was_aborted: WasAborted = std::mem::transmute(self.0.method(OPERATION_WAS_ABORTED));
            let mut aborted = 0;
            check(was_aborted(self.0.0, &mut aborted))?;
            Ok(aborted == 0)
        }
    }
}

impl Menu {
    /// Adds Explorer's entries at `position`. The one for renaming is not among those that can
    /// be run, see `is_rename`.
    pub unsafe fn fill(&self, menu: HMENU, position: u32, with_rename: bool) -> io::Result<()> {
        type Query = unsafe extern "system" fn(*mut c_void, HMENU, u32, u32, u32, u32) -> HRESULT;
        unsafe {
            let query: Query = std::mem::transmute(self.object.method(MENU_QUERY));
            // Holding Shift brings up the extra entries, as in Explorer.
            let mut flags = if GetKeyState(VK_SHIFT as i32) < 0 { CMF_EXTENDEDVERBS } else { CMF_NORMAL };
            if with_rename {
                flags |= CMF_CANRENAME;
            }
            check(query(self.object.0, menu, position, FIRST, LAST, flags))
        }
    }

    /// Shows the menu and returns the chosen id, 0 for none.
    pub unsafe fn track(&self, menu: HMENU, x: i32, y: i32, owner: HWND) -> u32 {
        unsafe {
            self.activate();
            let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, owner, null());
            ACTIVE.with(|a| a.borrow_mut().take());
            chosen as u32
        }
    }

    /// From now on it gets what `forward` is given.
    unsafe fn activate(&self) {
        let handler = match unsafe { self.object.query(&ICONTEXT_MENU3) } {
            Ok(o) => Some((o, true)),
            Err(_) => unsafe { self.object.query(&ICONTEXT_MENU2) }.ok().map(|o| (o, false)),
        };
        ACTIVE.with(|a| *a.borrow_mut() = handler.map(std::rc::Rc::new));
    }

    /// Whether the entry with this id is the one for renaming, which is up to whoever shows it.
    pub unsafe fn is_rename(&self, id: u32) -> bool {
        unsafe { self.verb(id) == "rename" }
    }

    /// The name of what the entry with this id does, such as "open", if it has one.
    pub unsafe fn verb(&self, id: u32) -> String {
        type GetString = unsafe extern "system" fn(*mut c_void, usize, u32, *mut u32, *mut u16, u32) -> HRESULT;
        let mut verb = [0u16; 64];
        unsafe {
            let f: GetString = std::mem::transmute(self.object.method(MENU_GET_STRING));
            let entry = (id - FIRST) as usize;
            if f(self.object.0, entry, GCS_VERBW, null_mut(), verb.as_mut_ptr(), verb.len() as u32) < 0 {
                return String::new();
            }
        }
        let end = verb.iter().position(|&c| c == 0).unwrap_or(verb.len());
        String::from_utf16_lossy(&verb[..end]).to_lowercase()
    }

    /// Runs what has this name, such as "copy", without showing the menu.
    pub unsafe fn run_verb(&self, owner: HWND, verb: &str) -> io::Result<()> {
        let narrow: Vec<u8> = verb.bytes().chain([0]).collect();
        let wide: Vec<u16> = verb.encode_utf16().chain([0]).collect();
        unsafe {
            // Some menus only know their entries once asked for them.
            let popup = CreatePopupMenu();
            let filled = self.fill(popup, 0, false);
            let outcome = filled.and_then(|_| self.invoke(owner, narrow.as_ptr(), wide.as_ptr()));
            DestroyMenu(popup);
            outcome
        }
    }

    /// Runs the entry with this id.
    pub unsafe fn run(&self, owner: HWND, id: u32) -> io::Result<()> {
        let verb = (id - FIRST) as usize;
        unsafe { self.invoke(owner, verb as *const u8, verb as *const u16) }
    }

    unsafe fn invoke(&self, owner: HWND, verb: *const u8, wide_verb: *const u16) -> io::Result<()> {
        type Invoke = unsafe extern "system" fn(*mut c_void, *const CMINVOKECOMMANDINFOEX) -> HRESULT;
        unsafe {
            let held = |key: u16, flag: u32| if GetKeyState(key as i32) < 0 { flag } else { 0 };
            let mut info: CMINVOKECOMMANDINFOEX = std::mem::zeroed();
            info.cbSize = size_of::<CMINVOKECOMMANDINFOEX>() as u32;
            info.fMask =
                SEE_MASK_UNICODE | held(VK_SHIFT, CMIC_MASK_SHIFT_DOWN) | held(VK_CONTROL, CMIC_MASK_CONTROL_DOWN);
            info.hwnd = owner;
            info.lpVerb = verb;
            info.lpVerbW = wide_verb;
            info.lpDirectoryW = self.folder.as_ptr();
            info.nShow = SW_SHOWNORMAL;
            let f: Invoke = std::mem::transmute(self.object.method(MENU_INVOKE));
            match f(self.object.0, &info) {
                USER_CANCELLED => Ok(()),
                other => check(other),
            }
        }
    }
}

type Handler = std::rc::Rc<(Object, bool)>;

thread_local! {
    /// The menu on screen, if it draws its own entries. The flag says which interface it is.
    static ACTIVE: RefCell<Option<Handler>> = const { RefCell::new(None) };
}

/// Gives the open menu a chance to handle a message, which it needs for submenus and icons.
pub unsafe fn forward(message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    let handler = ACTIVE.with(|a| a.borrow().clone())?;
    let (object, is_third) = &*handler;
    let mut result = 0;
    unsafe {
        let outcome = if *is_third {
            type Handle = unsafe extern "system" fn(*mut c_void, u32, WPARAM, LPARAM, *mut LRESULT) -> HRESULT;
            let f: Handle = std::mem::transmute(object.method(MENU3_HANDLE));
            f(object.0, message, wparam, lparam, &mut result)
        } else {
            type Handle = unsafe extern "system" fn(*mut c_void, u32, WPARAM, LPARAM) -> HRESULT;
            let f: Handle = std::mem::transmute(object.method(MENU2_HANDLE));
            f(object.0, message, wparam, lparam)
        };
        (outcome >= 0).then_some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use windows_sys::Win32::System::Ole::OleInitialize;

    /// Two files to act on, in the same folder or not, each next to one to leave alone.
    fn sample(label: &str, second: &str) -> (PathBuf, Vec<Vec<u16>>) {
        let base = std::env::temp_dir().join(format!("issai-test-{}-{label}{second}", std::process::id()));
        let mut paths = Vec::new();
        for (dir, name) in [("a", "один.txt"), (second, "two.txt")] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
            std::fs::write(base.join(dir).join(name), "x").unwrap();
            std::fs::write(base.join(dir).join("keep.txt"), "x").unwrap();
            paths.push(super::super::wide(base.join(dir).join(name).to_str().unwrap()));
        }
        (base, paths)
    }

    #[test]
    fn explorer_menu_is_for_one_folder() {
        unsafe {
            OleInitialize(null());
            for (second, works) in [("a", true), ("b", false)] {
                let (base, mut paths) = sample("menu", second);
                paths.push(super::super::wide(base.join("missing").to_str().unwrap()));
                assert!(Files::new(&paths[2..]).is_err());
                let menu = Files::new(&paths).unwrap().menu();
                assert_eq!(menu.is_ok(), works);
                if let Ok(menu) = menu {
                    let popup = CreatePopupMenu();
                    menu.fill(popup, 0, true).unwrap();
                    let ids: Vec<u32> = (0..GetMenuItemCount(popup)).map(|i| GetMenuItemID(popup, i)).collect();
                    assert!(ids.len() > 3);
                    let own = ids.into_iter().filter(|id| (FIRST..LAST).contains(id));
                    assert_eq!(own.filter(|&id| menu.is_rename(id)).count(), 1);
                    DestroyMenu(popup);
                }
                std::fs::remove_dir_all(&base).unwrap();
            }
        }
    }

    /// Runs a script, so only when asked for.
    #[test]
    #[ignore]
    fn starts_programs_in_their_own_folder() {
        let base = std::env::temp_dir().join(format!("issai-test-{}-папка", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let script = base.join("where.vbs");
        // Relative, so it only ends up here if started here.
        let source = "CreateObject(\"Scripting.FileSystemObject\").CreateTextFile(WScript.Arguments.Count & \".txt\")";
        std::fs::write(&script, source).unwrap();
        let path = super::super::wide(script.to_str().unwrap());
        let (by_menu, by_default) = (base.join("0.txt"), base.join("0.txt"));
        unsafe {
            OleInitialize(null());
            super::super::shell(null_mut(), &path, null());
            assert!(appears(&by_default), "opened");
            std::fs::remove_file(&by_default).unwrap();

            let menu = Files::new(&[path]).unwrap().menu().unwrap();
            let popup = CreatePopupMenu();
            menu.fill(popup, 0, false).unwrap();
            let verb = super::super::wide("open");
            menu.invoke(null_mut(), c"open".as_ptr().cast(), verb.as_ptr()).unwrap();
            DestroyMenu(popup);
            assert!(appears(&by_menu), "opened through the menu");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    fn appears(file: &std::path::Path) -> bool {
        let found = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            file.exists()
        });
        // Until the script has let go of it.
        std::thread::sleep(std::time::Duration::from_millis(500));
        found
    }

    /// What would go on the clipboard, without touching the clipboard.
    #[test]
    fn data_holds_exactly_the_chosen_files() {
        const ISHELL_ITEM_ARRAY: GUID = GUID::from_u128(0xb63ea76d_1f85_456f_a19c_48159efa858b);
        const ARRAY_GET_COUNT: usize = 7;
        unsafe {
            OleInitialize(null());
            for second in ["a", "b"] {
                let (base, paths) = sample("data", second);
                let data = Files::new(&paths).unwrap().data().unwrap();
                let array =
                    Object::from_call(|out| SHCreateShellItemArrayFromDataObject(data.0, &ISHELL_ITEM_ARRAY, out))
                        .unwrap();
                type GetCount = unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT;
                let f: GetCount = std::mem::transmute(array.method(ARRAY_GET_COUNT));
                let mut count = 0;
                assert_eq!((f(array.0, &mut count), count), (0, 2));
                drop((array, data));
                std::fs::remove_dir_all(&base).unwrap();
            }
        }
    }

    #[test]
    fn renames_files_and_folders() {
        let base = std::env::temp_dir().join(format!("issai-test-{}-rename", std::process::id()));
        std::fs::create_dir_all(base.join("папка.old")).unwrap();
        std::fs::write(base.join("one.txt"), "x").unwrap();
        let rename = |from: &str, to: &str| unsafe {
            let path = super::super::wide(base.join(from).to_str().unwrap());
            let silent = FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI;
            rename_with(null_mut(), &path, &super::super::wide(to), silent)
        };
        let names = || {
            let mut all: Vec<_> =
                std::fs::read_dir(&base).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            all.sort();
            all
        };
        unsafe { OleInitialize(null()) };
        // With and without the extension, whatever Explorer is set to show.
        for (from, to) in [
            ("one.txt", "два.txt"),
            ("два.txt", "Два.TXT"),
            ("Два.TXT", "no extension"),
            ("no extension", "a.b.c"),
            ("папка.old", "folder"),
        ] {
            assert!(rename(from, to).unwrap(), "{from}");
            assert!(names().contains(&to.to_string()) && names().len() == 2, "{from}: {:?}", names());
        }
        assert!(rename("missing", "x").is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// What is dragged, dropped on a folder. Explorer may show a window, so only when asked for.
    #[test]
    #[ignore]
    fn folders_accept_what_is_dragged() {
        const IDROP_TARGET: GUID = GUID::from_u128(0x00000122_0000_0000_c000_000000000046);
        const TARGET_ENTER: usize = 3;
        const TARGET_DROP: usize = 6;
        const LEFT_BUTTON: u32 = 1;
        type Drag = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, POINT, *mut u32) -> HRESULT;
        let base = std::env::temp_dir().join(format!("issai-test-{}-drag", std::process::id()));
        for dir in ["from", "to"] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
        }
        let path = |dir: &str, name: &str| super::super::wide(base.join(dir).join(name).to_str().unwrap());
        for name in ["один.txt", "two.txt", "keep.txt"] {
            std::fs::write(base.join("from").join(name), "x").unwrap();
        }
        let names = |dir: &str| {
            let entries = std::fs::read_dir(base.join(dir)).unwrap();
            let mut all: Vec<_> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            all.sort();
            all
        };
        unsafe {
            OleInitialize(null());
            let folder = Files::new(&[super::super::wide(base.join("to").to_str().unwrap())]).unwrap();
            let target = folder.bind(&BHID_SFUIObject, &IDROP_TARGET).unwrap();
            let data = Files::new(&[path("from", "один.txt"), path("from", "two.txt")]).unwrap().data().unwrap();
            let all = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
            let mut effect = all;
            let enter: Drag = std::mem::transmute(target.method(TARGET_ENTER));
            check(enter(target.0, data.0, LEFT_BUTTON, POINT { x: 0, y: 0 }, &mut effect)).unwrap();
            assert_eq!(effect, DROPEFFECT_MOVE, "as between folders of one drive");
            effect = all;
            let drop: Drag = std::mem::transmute(target.method(TARGET_DROP));
            check(drop(target.0, data.0, LEFT_BUTTON, POINT { x: 0, y: 0 }, &mut effect)).unwrap();
            // Explorer finishes on its own time.
            for _ in 0..100 {
                let mut message: MSG = std::mem::zeroed();
                while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&message);
                }
                if names("to").len() == 2 && names("from").len() == 1 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        let (from, to) = (names("from"), names("to"));
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!((from, to), (vec!["keep.txt".to_string()], vec!["two.txt".into(), "один.txt".into()]));
    }

    /// Moves four tiny files to the recycle bin, so it only runs when asked for.
    #[test]
    #[ignore]
    fn deletes_exactly_the_chosen_files() {
        unsafe {
            OleInitialize(null());
            for second in ["a", "b"] {
                let (base, paths) = sample("delete", second);
                let silent = FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI;
                let flags = silent | FOF_WANTNUKEWARNING | FOFX_RECYCLEONDELETE;
                let outcome = Files::new(&paths).unwrap().delete_with(null_mut(), flags);
                let names = [
                    "a/один.txt".to_string(),
                    format!("{second}/two.txt"),
                    "a/keep.txt".into(),
                    format!("{second}/keep.txt"),
                ];
                let left = names.map(|p| base.join(p).exists());
                std::fs::remove_dir_all(&base).unwrap();
                outcome.unwrap();
                assert_eq!(left, [false, false, true, true]);
            }
        }
    }

    #[test]
    fn offers_the_menu_for_empty_space() {
        let (base, _) = sample("empty", "a");
        unsafe {
            OleInitialize(null());
            let folder: Vec<u16> = base.to_string_lossy().encode_utf16().chain([0]).collect();
            let menu = background(&folder).unwrap();
            let popup = CreatePopupMenu();
            menu.fill(popup, 0, false).unwrap();
            let ids =
                (0..GetMenuItemCount(popup)).map(|i| GetMenuItemID(popup, i)).filter(|i| (FIRST..=LAST).contains(i));
            let verbs: Vec<String> = ids.map(|i| menu.verb(i)).collect();
            DestroyMenu(popup);
            assert!(verbs.iter().any(|v| v == "properties"), "{verbs:?}");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateWindowStationW(name: *const u16, flags: u32, access: u32, security: *const c_void) -> *mut c_void;
        fn SetProcessWindowStation(station: *mut c_void) -> i32;
        fn CreateDesktopW(
            name: *const u16,
            device: *const c_void,
            mode: *const c_void,
            flags: u32,
            access: u32,
            security: *const c_void,
        ) -> *mut c_void;
        fn SetThreadDesktop(desktop: *mut c_void) -> i32;
    }

    /// Run by hand and alone, as it gives the whole program a clipboard of its own.
    #[test]
    #[ignore]
    fn pastes_into_a_folder() {
        const ALL: u32 = 0x1000_0000;
        unsafe {
            let station = CreateWindowStationW(null(), 0, ALL, null());
            assert!(SetProcessWindowStation(station) != 0, "{}", io::Error::last_os_error());
            let name: Vec<u16> = "test\0".encode_utf16().collect();
            let desktop = CreateDesktopW(name.as_ptr(), null(), null(), 0, ALL, null());
            assert!(SetThreadDesktop(desktop) != 0, "{}", io::Error::last_os_error());
            OleInitialize(null());
            for (cut, second) in [(false, "a"), (false, "b"), (true, "a"), (true, "b")] {
                let (base, paths) = sample(if cut { "cut" } else { "paste" }, second);
                let target = base.join("to");
                std::fs::create_dir(&target).unwrap();
                let files = Files::new(&paths).unwrap();
                if cut { files.cut() } else { files.copy() }.unwrap();
                let folder: Vec<u16> = target.to_string_lossy().encode_utf16().chain([0]).collect();
                background(&folder).unwrap().run_verb(null_mut(), "paste").unwrap();
                let mut there: Vec<_> = std::fs::read_dir(&target).unwrap().map(|e| e.unwrap().file_name()).collect();
                there.sort();
                let left = [base.join("a").join("один.txt"), base.join(second).join("two.txt")].map(|p| p.exists());
                std::fs::remove_dir_all(&base).unwrap();
                assert_eq!(there, ["two.txt", "один.txt"], "cut: {cut}, {second}");
                assert_eq!(left, [!cut; 2], "cut: {cut}, {second}");
            }
        }
    }

    /// Puts issai in the real menu for a moment, with something else in its place, and uses it. Run
    /// by hand.
    #[test]
    #[ignore]
    fn issai_is_in_the_menu() {
        use super::super::integrate::menu::{CLASSES, add, is_on, remove};
        struct Gone;
        impl Drop for Gone {
            fn drop(&mut self) {
                remove(CLASSES).unwrap();
            }
        }
        assert!(!is_on(), "someone uses it");
        let dir = std::env::temp_dir().join(format!("issai-test-menu-{}", std::process::id()));
        let folder = dir.join("a b");
        std::fs::create_dir_all(&folder).unwrap();
        let (program, said) = (dir.join("say it.cmd"), dir.join("said.txt"));
        std::fs::write(&program, format!("@echo %*>>\"{}\"", said.display())).unwrap();
        let gone = Gone;
        add(CLASSES, &program).unwrap();
        let entries = |menu: HMENU| -> Vec<(String, i32)> {
            let title = |i: i32| unsafe {
                let mut text = [0u16; 128];
                let length = GetMenuStringW(menu, i as u32, text.as_mut_ptr(), 128, MF_BYPOSITION);
                String::from_utf16_lossy(&text[..length as usize]).replace('&', "")
            };
            unsafe { (0..GetMenuItemCount(menu)).map(|i| (title(i), i)).collect() }
        };
        let wide = |p: &std::path::Path| -> Vec<u16> { p.to_string_lossy().encode_utf16().chain([0]).collect() };
        let choose = |menu: Menu, name: &str, wanted: &str| unsafe {
            let popup = CreatePopupMenu();
            menu.fill(popup, 0, false).unwrap();
            let at = entries(popup)
                .into_iter()
                .find(|e| e.0 == name)
                .unwrap_or_else(|| panic!("no {name} for {wanted} in {:?}", entries(popup)))
                .1;
            let sub = GetSubMenu(popup, at);
            let id = if sub.is_null() {
                GetMenuItemID(popup, at)
            } else {
                menu.activate();
                forward(WM_INITMENUPOPUP, sub as WPARAM, at as LPARAM);
                ACTIVE.with(|a| a.borrow_mut().take());
                let all = entries(sub);
                let names: Vec<&str> = all.iter().map(|e| e.0.as_str()).collect();
                assert_eq!(names, ["Search Here", "Disk Usage", "What Changed", "What's Using This?"]);
                GetMenuItemID(sub, all.iter().find(|e| e.0 == wanted).unwrap().1)
            };
            let _ = std::fs::remove_file(&said);
            menu.run(null_mut(), id).unwrap();
            DestroyMenu(popup);
            for _ in 0..100 {
                if let Ok(text) = std::fs::read_to_string(&said)
                    && text.ends_with('\n')
                {
                    return text.trim().to_string();
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            panic!("{wanted} did nothing");
        };
        unsafe {
            OleInitialize(null());
            let menu = |p: &std::path::Path| Files::new(&[wide(p)]).unwrap().menu().unwrap();
            let drive = std::path::Path::new(r"C:\");
            let shown = folder.display();
            assert_eq!(choose(menu(&folder), "issai", "Disk Usage"), format!("--usage \"{shown}\""));
            assert_eq!(choose(menu(drive), "issai", "Search Here"), r#"--search "C:\""#);
            // Windows fills in what is below it only once the menu is open, which the example
            // `explorer` of issai-explorer tries out.
            let popup = CreatePopupMenu();
            background(&wide(&folder)).unwrap().fill(popup, 0, false).unwrap();
            assert!(entries(popup).iter().any(|e| e.0 == "issai"));
            DestroyMenu(popup);
            let file = choose(menu(&program), "What's Using This?", "What's Using This?");
            assert_eq!(file, format!("--using \"{}\"", program.display()));
        }
        drop(gone);
        assert!(!is_on());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
