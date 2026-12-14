//! Windows Explorer's folder windows: where they are, and taking them somewhere else.
//!
//! Explorer is another program, so every question to it goes over to there and back, and may take
//! as long as that is busy. None of this belongs on a thread that has a window to draw.

use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Com::*;
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{GUID, HRESULT};

use crate::com::{Object, check};
use crate::gui::wide;

/// The class of folder windows, since Windows Vista.
const CLASS: &str = "CabinetWClass";
const TAB: &str = "ShellTabWindowClass";

const WINDOWS: GUID = GUID::from_u128(0x9ba05972_f6a8_11cf_a442_00a0c90a8f39);
const SHELL_WINDOWS: GUID = GUID::from_u128(0x85cb6900_4d95_11cf_960c_0080c7f4ee85);
const WEB_BROWSER: GUID = GUID::from_u128(0xd30c1661_cdaf_11d0_8a3e_00c04fc9e26e);
const SERVICE_PROVIDER: GUID = GUID::from_u128(0x6d5140c1_7436_11ce_8034_00aa006009fa);
const TOP_LEVEL_BROWSER: GUID = GUID::from_u128(0x4c96be40_915c_11cf_99d3_00aa004ae837);
const SHELL_BROWSER: GUID = GUID::from_u128(0x000214e2_0000_0000_c000_000000000046);
const FOLDER_VIEW: GUID = GUID::from_u128(0xcde725b0_ccc9_4519_917e_325d72fab4ce);
const PERSIST_FOLDER_2: GUID = GUID::from_u128(0x1ac3d9f0_175c_11d1_95be_00609797ea4f);

const A_NUMBER: u16 = 3;
/// How long Explorer may take to open a folder before nothing is selected in it.
const OPENING: Duration = Duration::from_secs(5);
const STACK: usize = 256 << 10;

/// A `VARIANT` with a number.
#[repr(C)]
struct Variant {
    kind: u16,
    reserved: [u16; 3],
    number: i64,
    rest: i64,
}

/// An item's place, as Explorer writes it.
struct Place(*mut ITEMIDLIST);

impl Place {
    unsafe fn of(path: &[u16]) -> io::Result<Self> {
        let path: Vec<u16> = path.iter().copied().take_while(|&c| c != 0).chain([0]).collect();
        let mut id = null_mut();
        check(unsafe { SHParseDisplayName(path.as_ptr(), null_mut(), &mut id, 0, null_mut()) })?;
        Ok(Self(id))
    }

    /// `None` for what is not on a disk, such as This PC.
    unsafe fn path(&self) -> Option<Vec<u16>> {
        let mut path = vec![0u16; 32 << 10];
        let ok = unsafe { SHGetPathFromIDListEx(self.0, path.as_mut_ptr(), path.len() as u32, GPFIDL_DEFAULT) };
        let length = path.iter().position(|&c| c == 0)?;
        path.truncate(length);
        (ok != 0 && length > 0).then_some(path)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(self.0.cast_const().cast()) };
    }
}

/// Whether this is a folder window of Explorer.
pub fn is_explorer(window: HWND) -> bool {
    class_of(window) == CLASS
}

fn class_of(window: HWND) -> String {
    let mut name = [0u16; 64];
    let length = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
    String::from_utf16_lossy(&name[..length.max(0) as usize])
}

/// One folder window, or the tab of it that is on top.
pub struct Window {
    web: Object,
    browser: Object,
}

impl Window {
    /// COM must be ready on this thread.
    pub unsafe fn of(window: HWND) -> io::Result<Self> {
        unsafe {
            let tab = FindWindowExW(window, null_mut(), wide(TAB).as_ptr(), null());
            let mut first = None;
            for found in all()? {
                if found.window()? != window {
                    continue;
                }
                // Every tab is listed, all with the same window.
                if tab.is_null() || found.tab()? == tab {
                    return Ok(found);
                }
                first.get_or_insert(found);
            }
            first.ok_or_else(|| io::Error::other("not a folder window"))
        }
    }

    unsafe fn from_listed(listed: Object) -> io::Result<Self> {
        type Service = unsafe extern "system" fn(*mut c_void, *const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
        unsafe {
            let web = listed.query(&WEB_BROWSER)?;
            let provider = listed.query(&SERVICE_PROVIDER)?;
            let service: Service = std::mem::transmute(provider.method(3));
            let browser = Object::from_call(|out| service(provider.0, &TOP_LEVEL_BROWSER, &SHELL_BROWSER, out))?;
            Ok(Self { web, browser })
        }
    }

    pub unsafe fn window(&self) -> io::Result<HWND> {
        type GetWindow = unsafe extern "system" fn(*mut c_void, *mut isize) -> HRESULT;
        unsafe {
            let get: GetWindow = std::mem::transmute(self.web.method(37));
            let mut window = 0;
            check(get(self.web.0, &mut window))?;
            Ok(window as HWND)
        }
    }

    unsafe fn tab(&self) -> io::Result<HWND> {
        type GetWindow = unsafe extern "system" fn(*mut c_void, *mut HWND) -> HRESULT;
        unsafe {
            let get: GetWindow = std::mem::transmute(self.browser.method(3));
            let mut window = null_mut();
            check(get(self.browser.0, &mut window))?;
            Ok(window)
        }
    }

    unsafe fn view(&self) -> io::Result<Object> {
        type GetView = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
        unsafe {
            let get: GetView = std::mem::transmute(self.browser.method(15));
            Object::from_call(|out| get(self.browser.0, out))
        }
    }

    /// Where it is. `None` for what is not on a disk, such as This PC.
    pub unsafe fn folder(&self) -> io::Result<Option<Vec<u16>>> {
        type GetFolder = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
        type GetPlace = unsafe extern "system" fn(*mut c_void, *mut *mut ITEMIDLIST) -> HRESULT;
        unsafe {
            let view = self.view()?.query(&FOLDER_VIEW)?;
            let get: GetFolder = std::mem::transmute(view.method(5));
            let folder = Object::from_call(|out| get(view.0, &PERSIST_FOLDER_2, out))?;
            let get: GetPlace = std::mem::transmute(folder.method(5));
            let mut id = null_mut();
            check(get(folder.0, &mut id))?;
            Ok(Place(id).path())
        }
    }

    /// Opens a folder in this window.
    pub unsafe fn open(&self, folder: &[u16]) -> io::Result<()> {
        type Browse = unsafe extern "system" fn(*mut c_void, *const ITEMIDLIST, u32) -> HRESULT;
        unsafe {
            let place = Place::of(folder)?;
            let browse: Browse = std::mem::transmute(self.browser.method(11));
            check(browse(self.browser.0, place.0, SBSP_SAMEBROWSER | SBSP_ABSOLUTE))
        }
    }

    /// Opens the folder that something is in, and selects it there.
    pub unsafe fn reveal(&self, path: &[u16]) -> io::Result<()> {
        type Select = unsafe extern "system" fn(*mut c_void, *const ITEMIDLIST, u32) -> HRESULT;
        let same = |a: &[u16], b: &[u16]| {
            let plain = |p: &[u16]| String::from_utf16_lossy(p).trim_end_matches('\\').to_lowercase();
            plain(a) == plain(b)
        };
        unsafe {
            let split = path.iter().rposition(|&c| c == b'\\' as u16).ok_or_else(|| io::Error::other("no folder"))?;
            // The root of a drive has its backslash.
            let folder = &path[..if split == 2 { 3 } else { split }];
            let is_there = |w: &Self| w.folder().ok().flatten().is_some_and(|f| same(&f, folder));
            if !is_there(self) {
                self.open(folder)?;
                let start = Instant::now();
                while !is_there(self) {
                    if start.elapsed() > OPENING {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
            let place = Place::of(path)?;
            let view = self.view()?;
            let select: Select = std::mem::transmute(view.method(14));
            let how = SVSI_SELECT | SVSI_DESELECTOTHERS | SVSI_ENSUREVISIBLE | SVSI_FOCUSED;
            check(select(view.0, ILFindLastID(place.0), how as u32))
        }
    }

    /// Reads everything in it again.
    pub unsafe fn refresh(&self) -> io::Result<()> {
        type Refresh = unsafe extern "system" fn(*mut c_void) -> HRESULT;
        unsafe {
            let view = self.view()?;
            let refresh: Refresh = std::mem::transmute(view.method(8));
            check(refresh(view.0))
        }
    }
}

/// All open folder windows, and all their tabs.
pub unsafe fn all() -> io::Result<Vec<Window>> {
    type Count = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
    type Item = unsafe extern "system" fn(*mut c_void, Variant, *mut *mut c_void) -> HRESULT;
    unsafe {
        let windows =
            Object::from_call(|out| CoCreateInstance(&WINDOWS, null_mut(), CLSCTX_LOCAL_SERVER, &SHELL_WINDOWS, out))?;
        let get_count: Count = std::mem::transmute(windows.method(7));
        let item: Item = std::mem::transmute(windows.method(8));
        let mut count = 0;
        check(get_count(windows.0, &mut count))?;
        let listed = (0..count).filter_map(|i| {
            let at = Variant { kind: A_NUMBER, reserved: [0; 3], number: i as i64, rest: 0 };
            // Some may have been closed since.
            Object::from_call(|out| item(windows.0, at, out)).ok()
        });
        // Also those of Internet Explorer, which have no such browser.
        Ok(listed.filter_map(|l| Window::from_listed(l).ok()).collect())
    }
}

/// Does something with a folder window on a thread of its own, and waits for at most `patience`.
pub fn ask<T: Send + 'static>(
    window: HWND,
    patience: Duration,
    what: impl FnOnce(&Window) -> io::Result<T> + Send + 'static,
) -> Option<T> {
    let (to, from) = std::sync::mpsc::channel();
    apart(window, what, move |answer| drop(to.send(answer)));
    from.recv_timeout(patience).ok()?.ok()
}

/// The same without waiting at all.
pub fn tell(window: HWND, what: impl FnOnce(&Window) -> io::Result<()> + Send + 'static) {
    apart(window, what, drop);
}

fn apart<T: 'static>(
    window: HWND,
    what: impl FnOnce(&Window) -> io::Result<T> + Send + 'static,
    done: impl FnOnce(io::Result<T>) + Send + 'static,
) {
    let window = window as isize;
    let work = move || unsafe {
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        // Everything of COM is gone again before it ends.
        let answer = Window::of(window as HWND).and_then(|w| what(&w));
        CoUninitialize();
        done(answer);
    };
    let _ = std::thread::Builder::new().stack_size(STACK).spawn(work);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder window that is never shown, which Windows makes for programs that ask for one.
    const HIDDEN: GUID = GUID::from_u128(0xc08afd90_f2a1_11d1_8455_00a0c91f3880);

    /// Run by hand, as it needs someone signed in with Explorer running.
    #[test]
    #[ignore]
    fn finds_and_steers_a_folder_window() {
        type Navigate = unsafe extern "system" fn(
            *mut c_void,
            *const u16,
            *const c_void,
            *const c_void,
            *const c_void,
            *const c_void,
        ) -> HRESULT;
        type Number = unsafe extern "system" fn(*mut c_void, *mut isize) -> HRESULT;
        type Quit = unsafe extern "system" fn(*mut c_void) -> HRESULT;
        let wait = || std::thread::sleep(Duration::from_millis(1500));
        let text = |p: Option<Vec<u16>>| p.map(|p| String::from_utf16_lossy(&p).to_lowercase());
        let here = env!("CARGO_MANIFEST_DIR").to_lowercase();
        unsafe {
            CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
            let made =
                Object::from_call(|out| CoCreateInstance(&HIDDEN, null_mut(), CLSCTX_LOCAL_SERVER, &WEB_BROWSER, out));
            let made = made.unwrap();
            let navigate: Navigate = std::mem::transmute(made.method(11));
            // A text as COM has it begins with its length.
            let target: Vec<u16> = here.encode_utf16().collect();
            let mut with_length = vec![(target.len() * 2) as u16, 0];
            with_length.extend(target.iter().chain([&0]));
            let empty = Variant { kind: 0, reserved: [0; 3], number: 0, rest: 0 };
            let e = (&raw const empty).cast();
            let result = navigate(made.0, with_length.as_ptr().add(2), e, e, e, e);
            let get: Number = std::mem::transmute(made.method(37));
            let mut window = 0;
            let found = check(result).and_then(|()| check(get(made.0, &mut window)));
            let steered = found.and_then(|()| {
                wait();
                let w = Window::of(window as HWND)?;
                let first = text(w.folder()?);
                w.reveal(wide(&format!(r"{here}\src\gui\mod.rs")).split_last().unwrap().1)?;
                let second = text(w.folder()?);
                w.refresh()?;
                w.open(&wide("shell:MyComputerFolder"))?;
                wait();
                Ok((first, second, text(w.folder()?), is_explorer(window as HWND)))
            });
            let quit: Quit = std::mem::transmute(made.method(32));
            quit(made.0);
            let expected = (Some(here.clone()), Some(format!(r"{here}\src\gui")), None, true);
            assert_eq!(steered.unwrap(), expected);
            let start = Instant::now();
            assert_eq!(ask(window as HWND, Duration::from_secs(2), |w| w.folder()), None);
            println!("a window that is gone took {:?}", start.elapsed());
        }
    }
}
