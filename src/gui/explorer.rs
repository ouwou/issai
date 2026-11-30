//! Explorer's own menu and commands for files.

use std::cell::RefCell;
use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows_sys::Win32::System::Ole::OleSetClipboard;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{GUID, HRESULT};

use crate::com::{Object, check};

const ICONTEXT_MENU: GUID = GUID::from_u128(0x000214e4_0000_0000_c000_000000000046);
const ICONTEXT_MENU2: GUID = GUID::from_u128(0x000214f4_0000_0000_c000_000000000046);
const ICONTEXT_MENU3: GUID = GUID::from_u128(0xbcfce0a0_ec17_11d0_8d10_00a0c90f2719);

const IDATA_OBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);
const FILE_OPERATION: GUID = GUID::from_u128(0x3ad05575_8857_4850_9277_11b85bdb8e09);
const IFILE_OPERATION: GUID = GUID::from_u128(0x947aab5f_0a5c_4c13_b4d6_4bf7836fc9f8);
const USER_CANCELLED: HRESULT = 0x800704C7_u32 as i32;
const COPYENGINE_CANCELLED: HRESULT = 0x80270000_u32 as i32;

// Positions of the methods used in each interface's table.
const ARRAY_BIND_TO_HANDLER: usize = 3;
const OPERATION_SET_FLAGS: usize = 5;
const OPERATION_SET_OWNER: usize = 9;
const OPERATION_DELETE_ITEMS: usize = 19;
const OPERATION_PERFORM: usize = 21;
const MENU_QUERY: usize = 3;
const MENU_INVOKE: usize = 4;
const MENU2_HANDLE: usize = 6;
const MENU3_HANDLE: usize = 7;

/// Explorer's entries use ids from here on.
pub const FIRST: u32 = 1000;
const LAST: u32 = 0x7FFF;

/// Files that exist.
pub struct Files {
    array: Object,
}

/// Explorer's menu for files that are all in one folder.
pub struct Menu {
    object: Object,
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
            Ok(Self { array })
        }
    }

    unsafe fn bind(&self, handler: &GUID, interface: &GUID) -> io::Result<Object> {
        type Bind =
            unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
        unsafe {
            let f: Bind = std::mem::transmute(self.array.method(ARRAY_BIND_TO_HANDLER));
            Object::from_call(|out| f(self.array.0, null_mut(), handler, interface, out))
        }
    }

    /// Fails for files in different folders. (The desktop offers a menu for those, but its
    /// commands report success without doing anything.)
    pub unsafe fn menu(&self) -> io::Result<Menu> {
        unsafe { Ok(Menu { object: self.bind(&BHID_SFUIObject, &ICONTEXT_MENU)? }) }
    }

    unsafe fn data(&self) -> io::Result<Object> {
        unsafe { self.bind(&BHID_DataObject, &IDATA_OBJECT) }
    }

    /// Puts the files on the clipboard.
    pub unsafe fn copy(&self) -> io::Result<()> {
        unsafe { check(OleSetClipboard(self.data()?.0)) }
    }

    pub unsafe fn properties(&self) -> io::Result<()> {
        unsafe { check(SHMultiFileProperties(self.data()?.0, 0)) }
    }

    /// Moves the files to the recycle bin, asking as Explorer would.
    pub unsafe fn delete(&self, owner: HWND) -> io::Result<()> {
        unsafe { self.delete_with(owner, 0) }
    }

    unsafe fn delete_with(&self, owner: HWND, more_flags: u32) -> io::Result<()> {
        type SetFlags = unsafe extern "system" fn(*mut c_void, u32) -> HRESULT;
        type SetOwner = unsafe extern "system" fn(*mut c_void, HWND) -> HRESULT;
        type DeleteItems = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
        type Perform = unsafe extern "system" fn(*mut c_void) -> HRESULT;
        unsafe {
            let op = Object::from_call(|out| {
                CoCreateInstance(&FILE_OPERATION, null_mut(), CLSCTX_ALL, &IFILE_OPERATION, out)
            })?;
            let set_flags: SetFlags = std::mem::transmute(op.method(OPERATION_SET_FLAGS));
            // Warns before anything would be deleted for good.
            let flags = FOF_ALLOWUNDO | FOF_WANTNUKEWARNING | FOFX_RECYCLEONDELETE;
            check(set_flags(op.0, flags | more_flags))?;
            let set_owner: SetOwner = std::mem::transmute(op.method(OPERATION_SET_OWNER));
            check(set_owner(op.0, owner))?;
            let delete: DeleteItems = std::mem::transmute(op.method(OPERATION_DELETE_ITEMS));
            check(delete(op.0, self.array.0))?;
            let perform: Perform = std::mem::transmute(op.method(OPERATION_PERFORM));
            match perform(op.0) {
                USER_CANCELLED | COPYENGINE_CANCELLED => Ok(()),
                other => check(other),
            }
        }
    }
}

impl Menu {
    /// Adds Explorer's entries at `position`.
    pub unsafe fn fill(&self, menu: HMENU, position: u32) -> io::Result<()> {
        type Query = unsafe extern "system" fn(*mut c_void, HMENU, u32, u32, u32, u32) -> HRESULT;
        unsafe {
            let query: Query = std::mem::transmute(self.object.method(MENU_QUERY));
            // Holding Shift brings up the extra entries, as in Explorer.
            let flags = if GetKeyState(VK_SHIFT as i32) < 0 { CMF_EXTENDEDVERBS } else { CMF_NORMAL };
            check(query(self.object.0, menu, position, FIRST, LAST, flags))
        }
    }

    /// Shows the menu and returns the chosen id, 0 for none.
    pub unsafe fn track(&self, menu: HMENU, x: i32, y: i32, owner: HWND) -> u32 {
        unsafe {
            let handler = match self.object.query(&ICONTEXT_MENU3) {
                Ok(o) => Some((o, true)),
                Err(_) => self.object.query(&ICONTEXT_MENU2).ok().map(|o| (o, false)),
            };
            ACTIVE.with(|a| *a.borrow_mut() = handler.map(std::rc::Rc::new));
            let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, 0, owner, null());
            ACTIVE.with(|a| a.borrow_mut().take());
            chosen as u32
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
                    menu.fill(popup, 0).unwrap();
                    assert!(GetMenuItemCount(popup) > 3);
                    DestroyMenu(popup);
                }
                std::fs::remove_dir_all(&base).unwrap();
            }
        }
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

    /// Moves four tiny files to the recycle bin, so it only runs when asked for.
    #[test]
    #[ignore]
    fn deletes_exactly_the_chosen_files() {
        unsafe {
            OleInitialize(null());
            for second in ["a", "b"] {
                let (base, paths) = sample("delete", second);
                let silent = FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI;
                let outcome = Files::new(&paths).unwrap().delete_with(null_mut(), silent);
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
}
