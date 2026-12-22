//! Copying, moving and deleting, done by Windows on a thread of its own so that the window stays
//! responsive; and taking what is dropped on the window.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{Sender, channel};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_sys::Win32::System::Ole::{DROPEFFECT_NONE, OleInitialize, OleUninitialize};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows_sys::core::{GUID, HRESULT};

use super::super::explorer::Files;
use crate::com::{Object, check};

type Work = Box<dyn FnOnce(HWND) + Send>;

/// What is still being done, by all windows, also those closed since.
static UNDONE: AtomicUsize = AtomicUsize::new(0);

pub fn is_busy() -> bool {
    UNDONE.load(SeqCst) > 0
}

/// One thread for everything that changes files, in the order asked for.
pub struct Ops {
    sender: Sender<Work>,
}

impl Ops {
    /// `main` is told when all is done, as issai may only be waiting for that to end.
    pub fn start(owner: HWND, main: HWND) -> Self {
        let (sender, receiver) = channel::<Work>();
        let (owner, main) = (owner as isize, main as isize);
        std::thread::spawn(move || unsafe {
            OleInitialize(null());
            for work in receiver {
                work(owner as HWND);
                if UNDONE.fetch_sub(1, SeqCst) == 1 && main != 0 {
                    PostMessageW(main as HWND, super::super::WM_USAGE_CLOSED, 0, 0);
                }
            }
            OleUninitialize();
        });
        Self { sender }
    }

    pub fn run(&self, work: impl FnOnce(HWND) + Send + 'static) {
        UNDONE.fetch_add(1, SeqCst);
        if self.sender.send(Box::new(work)).is_err() {
            UNDONE.fetch_sub(1, SeqCst);
        }
    }
}

// ---- dropping

const IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IDROP_TARGET: GUID = GUID::from_u128(0x00000122_0000_0000_c000_000000000046);
const DRAG_DROP_HELPER: GUID = GUID::from_u128(0x4657278a_411b_11d2_839a_00c04fd918d0);
const IDROP_TARGET_HELPER: GUID = GUID::from_u128(0x4657278b_411b_11d2_839a_00c04fd918d0);
const E_NOINTERFACE: HRESULT = 0x80004002_u32 as i32;
const ADD_REF: usize = 1;

// Positions in IDropTarget, and in IDropTargetHelper.
const TARGET_ENTER: usize = 3;
const TARGET_OVER: usize = 4;
const TARGET_LEAVE: usize = 5;
const TARGET_DROP: usize = 6;
const HELPER_ENTER: usize = 3;
const HELPER_LEAVE: usize = 4;
const HELPER_OVER: usize = 5;
const HELPER_DROP: usize = 6;

/// Where something dragged over the window would go: a folder in it, or the folder shown.
pub trait Place {
    /// NUL-terminated; `None` where nothing can be dropped. Also marks the folder under the
    /// cursor, given in screen coordinates; `None` for the point clears the mark.
    fn folder_at(&self, point: Option<POINT>) -> Option<Vec<u16>>;
}

#[repr(C)]
struct Target {
    table: *const Table,
    count: Cell<u32>,
    window: HWND,
    place: Box<dyn Place>,
    /// What is dragged, and the folder's own target with its path.
    data: RefCell<Option<Object>>,
    inner: RefCell<Option<(Vec<u16>, Object)>>,
    helper: Option<Object>,
}

#[repr(C)]
struct Table {
    query: unsafe extern "system" fn(*mut Target, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut Target) -> u32,
    release: unsafe extern "system" fn(*mut Target) -> u32,
    enter: unsafe extern "system" fn(*mut Target, *mut c_void, u32, POINT, *mut u32) -> HRESULT,
    over: unsafe extern "system" fn(*mut Target, u32, POINT, *mut u32) -> HRESULT,
    leave: unsafe extern "system" fn(*mut Target) -> HRESULT,
    drop: unsafe extern "system" fn(*mut Target, *mut c_void, u32, POINT, *mut u32) -> HRESULT,
}

static TABLE: Table = Table { query, add_ref, release, enter, over, leave, drop };

type Drag = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, POINT, *mut u32) -> HRESULT;
type Over = unsafe extern "system" fn(*mut c_void, u32, POINT, *mut u32) -> HRESULT;
type Leave = unsafe extern "system" fn(*mut c_void) -> HRESULT;
type HelperEnter = unsafe extern "system" fn(*mut c_void, HWND, *mut c_void, *const POINT, u32) -> HRESULT;
type HelperOver = unsafe extern "system" fn(*mut c_void, *const POINT, u32) -> HRESULT;
type HelperDrop = unsafe extern "system" fn(*mut c_void, *mut c_void, *const POINT, u32) -> HRESULT;

/// Lets things be dropped on `window`, as on Explorer's.
pub unsafe fn accept_drops(window: HWND, place: Box<dyn Place>) {
    unsafe {
        let helper = Object::from_call(|out| {
            CoCreateInstance(&DRAG_DROP_HELPER, null_mut(), CLSCTX_INPROC_SERVER, &IDROP_TARGET_HELPER, out)
        })
        .ok();
        let target = Box::into_raw(Box::new(Target {
            table: &TABLE,
            count: Cell::new(1),
            window,
            place,
            data: RefCell::new(None),
            inner: RefCell::new(None),
            helper,
        }));
        windows_sys::Win32::System::Ole::RegisterDragDrop(window, target.cast());
        // Windows keeps its own reference until the window is gone.
        release(target);
    }
}

pub unsafe fn stop_drops(window: HWND) {
    unsafe { windows_sys::Win32::System::Ole::RevokeDragDrop(window) };
}

unsafe extern "system" fn query(this: *mut Target, id: *const GUID, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        let id = &*id;
        let same = |g: &GUID| g.data1 == id.data1 && g.data2 == id.data2 && g.data3 == id.data3 && g.data4 == id.data4;
        if same(&IUNKNOWN) || same(&IDROP_TARGET) {
            add_ref(this);
            *out = this.cast();
            0
        } else {
            *out = null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn add_ref(this: *mut Target) -> u32 {
    unsafe {
        let t = &*this;
        t.count.set(t.count.get() + 1);
        t.count.get()
    }
}

unsafe extern "system" fn release(this: *mut Target) -> u32 {
    unsafe {
        let left = {
            let t = &*this;
            t.count.set(t.count.get() - 1);
            t.count.get()
        };
        if left == 0 {
            std::mem::drop(Box::from_raw(this));
        }
        left
    }
}

/// Takes a reference of its own to an object passed in.
unsafe fn keep(raw: *mut c_void) -> Object {
    unsafe {
        let f: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(Object(raw).method(ADD_REF));
        f(raw);
        Object(raw)
    }
}

impl Target {
    /// Moves on to the folder under the point, telling the one before that it was left.
    unsafe fn retarget(&self, keys: u32, point: POINT, effect: *mut u32) {
        unsafe {
            let wanted = self.place.folder_at(Some(point));
            let same = self.inner.borrow().as_ref().map(|(p, _)| p.clone()) == wanted;
            if !same {
                // Let go of the borrow before the shell runs, in case it comes back here.
                let old = self.inner.borrow_mut().take();
                if let Some((_, old)) = old {
                    let f: Leave = std::mem::transmute(old.method(TARGET_LEAVE));
                    f(old.0);
                }
                let data = self.data.borrow().as_ref().map(|d| d.0);
                if let (Some(path), Some(data)) = (wanted, data) {
                    let target =
                        Files::new(std::slice::from_ref(&path)).and_then(|f| f.bind(&BHID_SFUIOBJECT, &IDROP_TARGET));
                    if let Ok(target) = target {
                        let mut allowed = *effect;
                        let f: Drag = std::mem::transmute(target.method(TARGET_ENTER));
                        if f(target.0, data, keys, point, &mut allowed) >= 0 {
                            *self.inner.borrow_mut() = Some((path, target));
                            *effect = allowed;
                            return;
                        }
                    }
                }
                *effect = DROPEFFECT_NONE;
                return;
            }
            match self.inner.borrow().as_ref() {
                Some((_, inner)) => {
                    let f: Over = std::mem::transmute(inner.method(TARGET_OVER));
                    if f(inner.0, keys, point, effect) < 0 {
                        *effect = DROPEFFECT_NONE;
                    }
                }
                None => *effect = DROPEFFECT_NONE,
            }
        }
    }
}

use windows_sys::Win32::UI::Shell::BHID_SFUIObject as BHID_SFUIOBJECT;

unsafe extern "system" fn enter(
    this: *mut Target,
    data: *mut c_void,
    keys: u32,
    point: POINT,
    effect: *mut u32,
) -> HRESULT {
    unsafe {
        let t = &*this;
        *t.data.borrow_mut() = Some(keep(data));
        t.retarget(keys, point, effect);
        if let Some(h) = &t.helper {
            let f: HelperEnter = std::mem::transmute(h.method(HELPER_ENTER));
            f(h.0, t.window, data, &point, *effect);
        }
        0
    }
}

unsafe extern "system" fn over(this: *mut Target, keys: u32, point: POINT, effect: *mut u32) -> HRESULT {
    unsafe {
        let t = &*this;
        t.retarget(keys, point, effect);
        if let Some(h) = &t.helper {
            let f: HelperOver = std::mem::transmute(h.method(HELPER_OVER));
            f(h.0, &point, *effect);
        }
        0
    }
}

unsafe extern "system" fn leave(this: *mut Target) -> HRESULT {
    unsafe {
        let t = &*this;
        let inner = t.inner.borrow_mut().take();
        if let Some((_, inner)) = inner {
            let f: Leave = std::mem::transmute(inner.method(TARGET_LEAVE));
            f(inner.0);
        }
        t.data.borrow_mut().take();
        t.place.folder_at(None);
        if let Some(h) = &t.helper {
            let f: Leave = std::mem::transmute(h.method(HELPER_LEAVE));
            f(h.0);
        }
        0
    }
}

unsafe extern "system" fn drop(
    this: *mut Target,
    data: *mut c_void,
    keys: u32,
    point: POINT,
    effect: *mut u32,
) -> HRESULT {
    unsafe {
        let t = &*this;
        let offered = *effect;
        t.retarget(keys, point, effect);
        if let Some(h) = &t.helper {
            let f: HelperDrop = std::mem::transmute(h.method(HELPER_DROP));
            f(h.0, data, &point, *effect);
        }
        let inner = t.inner.borrow_mut().take();
        t.data.borrow_mut().take();
        t.place.folder_at(None);
        match inner {
            Some((_, target)) if *effect != DROPEFFECT_NONE => {
                *effect = offered;
                let f: Drag = std::mem::transmute(target.method(TARGET_DROP));
                let outcome = f(target.0, data, keys, point, effect);
                // Windows may finish later; keep no error for the one dragging.
                let _ = check(outcome);
            }
            Some((_, target)) => {
                let f: Leave = std::mem::transmute(target.method(TARGET_LEAVE));
                f(target.0);
            }
            None => {}
        }
        0
    }
}
