//! Folders with sizes, in the Size column, when sorting by it, and in the status bar.
//!
//! Explorer has no way to add this, so a few methods of its own class for folders on disk are
//! replaced by ones that first ask here:
//!
//! - `BindToObject`, through which the list gets at what its columns show,
//! - `GetDetailsEx`, which the status bar and others use,
//! - `CompareIDs`, so that sorting by size puts the biggest first, be it a folder or a file,
//! - `PSFormatForDisplayAlloc`, which writes sizes, as folders easily have 16,708,526 KB.

use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use std::hash::{BuildHasherDefault, Hasher};
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::time::{Duration, Instant};

use issai::com::Object;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Shell::Common::{ITEMIDLIST, STRRET};
use windows_sys::Win32::UI::Shell::PropertiesSystem::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{EnumThreadWindows, IsWindowVisible};
use windows_sys::core::{GUID, HRESULT, w};

use crate::known::Known;
use crate::patch::Patch;
use crate::{Inside, careful, stay};

pub static KNOWN: Known = Known::new(stay::wake);

/// How long drawing waits for sizes it does not know. The service mostly answers within 1 ms. When
/// it has to add up a drive first, waiting for that would be felt with each folder that is opened,
/// while what comes later is drawn by itself, at next to no cost.
const DRAWING: Duration = Duration::from_millis(5);
/// Sorting is done in the background, and would have to be done again.
const SORTING: Duration = Duration::from_millis(1500);

const SHELL_FOLDER_2: GUID = GUID::from_u128(0x93F2F68C_1D1B_11D3_A30E_00C04F79ABD1);
const STORE_FACTORY: GUID = GUID::from_u128(0xbc110b6d_57e8_4148_a9c6_91015ab2f3a5);
const STORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);
const UNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
/// `PKEY_Size`.
const SIZE: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xb725f130_47ef_101a_a5f1_02608c9eebac), pid: 12 };

// Positions in the tables of the interfaces.
const BIND_TO_OBJECT: usize = 5;
const COMPARE_IDS: usize = 7;
const GET_DISPLAY_NAME_OF: usize = 11;
const GET_DETAILS_EX: usize = 17;
const SET_VALUE: usize = 6;
const GET_STORE: usize = 3;
const GET_STORE_FOR_KEYS: usize = 4;

type Raw = *mut c_void;
type Item = *const ITEMIDLIST;
type Bind = unsafe extern "system" fn(Raw, Item, Raw, *const GUID, *mut Raw) -> HRESULT;
type DetailsEx = unsafe extern "system" fn(Raw, Item, *const PROPERTYKEY, *mut Value) -> HRESULT;
type Compare = unsafe extern "system" fn(Raw, LPARAM, Item, Item) -> HRESULT;
type Format = unsafe extern "system" fn(*const PROPERTYKEY, *const Value, i32, *mut *mut u16) -> HRESULT;
type GetStore = unsafe extern "system" fn(Raw, i32, Raw, *const GUID, *mut Raw) -> HRESULT;
type GetStoreForKeys = unsafe extern "system" fn(Raw, *const PROPERTYKEY, u32, i32, *const GUID, *mut Raw) -> HRESULT;

static BIND: Patch = Patch::new();
static DETAILS: Patch = Patch::new();
static COMPARE: Patch = Patch::new();
static FORMAT: Patch = Patch::new();

const FORMAT_NAME: &CStr = c"PSFormatForDisplayAlloc";

/// Which of the folder's own columns is the size, in the low word of what `CompareIDs` is told.
const SIZE_COLUMN: LPARAM = 1;
const COLUMN_MASK: LPARAM = 0xFFFF;
/// From here on, sizes are easier to read in MB, GB or TB.
const BIG: u64 = 1 << 20;

/// A `VARIANT` or `PROPVARIANT` that holds a number.
#[repr(C)]
pub struct Value {
    kind: u16,
    reserved: [u16; 3],
    number: u64,
    rest: u64,
}

const A_NUMBER: u16 = 21;

impl Value {
    fn number(number: u64) -> Self {
        Self { kind: A_NUMBER, reserved: [0; 3], number, rest: 0 }
    }
}

/// Starts doing so. Every folder on disk is of the same class, so any of them will do.
pub unsafe fn show() -> bool {
    unsafe {
        let Ok(folder) = some_folder() else { return false };
        // Not worth giving up for, if it is done otherwise in some version of Windows.
        let frame = LoadLibraryExW(w!("ExplorerFrame.dll"), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if !frame.is_null() {
            let real = GetProcAddress(GetModuleHandleW(w!("propsys.dll")), FORMAT_NAME.as_ptr().cast());
            let real = real.map_or(0, |f| f as usize);
            FORMAT.put_import(frame.cast(), FORMAT_NAME, real, format as *const c_void);
        }
        BIND.put(folder.0, BIND_TO_OBJECT, bind as *const c_void)
            && DETAILS.put(folder.0, GET_DETAILS_EX, details_ex as *const c_void)
            && COMPARE.put(folder.0, COMPARE_IDS, compare as *const c_void)
    }
}

/// Stops. Whether Explorer is as it was before.
pub unsafe fn hide() -> bool {
    unsafe {
        let all = [
            BIND.undo(bind as *const c_void),
            DETAILS.undo(details_ex as *const c_void),
            COMPARE.undo(compare as *const c_void),
            FORMAT.undo(format as *const c_void),
        ];
        all.iter().all(|&done| done)
    }
}

fn same(a: &GUID, b: &GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

unsafe fn is_size(key: *const PROPERTYKEY) -> bool {
    unsafe { !key.is_null() && (*key).pid == SIZE.pid && same(&(*key).fmtid, &SIZE.fmtid) }
}

/// Whether this stands for one folder directly in another, as both write them.
unsafe fn is_folder(item: Item) -> bool {
    unsafe {
        let bytes = item as *const u8;
        if item.is_null() {
            return false;
        }
        let length = (item as *const u16).read_unaligned() as usize;
        length > 4 && *bytes.add(2) & 0x71 == 0x31 && (bytes.add(length) as *const u16).read_unaligned() == 0
    }
}

/// Where a folder is, without any `\\?\`.
unsafe fn path_of(parent: Raw, item: Item) -> Option<Vec<u16>> {
    type GetName = unsafe extern "system" fn(Raw, Item, i32, *mut STRRET) -> HRESULT;
    unsafe {
        let method = *(*(parent as *const *const *const c_void)).add(GET_DISPLAY_NAME_OF);
        let get_name: GetName = std::mem::transmute(method);
        let mut name: STRRET = std::mem::zeroed();
        if get_name(parent, item, SHGDN_FORPARSING as i32, &mut name) < 0 {
            return None;
        }
        let mut text = null_mut();
        if StrRetToStrW(&mut name, item, &mut text) < 0 || text.is_null() {
            return None;
        }
        let length = (0..).take_while(|&i| *text.add(i) != 0).count();
        let path = std::slice::from_raw_parts(text, length).to_vec();
        CoTaskMemFree(text.cast());
        Some(path)
    }
}

/// Whether someone looks at a window of this thread, so that it must not be kept waiting.
fn has_windows() -> bool {
    unsafe extern "system" fn look(window: HWND, found: LPARAM) -> i32 {
        unsafe {
            if IsWindowVisible(window) != 0 {
                *(found as *mut bool) = true;
                return 0;
            }
            1
        }
    }
    static LAST: AtomicU32 = AtomicU32::new(0);
    unsafe {
        let thread = GetCurrentThreadId();
        if LAST.load(SeqCst) == thread {
            return true;
        }
        let mut found = false;
        EnumThreadWindows(thread, Some(look), &raw mut found as LPARAM);
        if found {
            LAST.store(thread, SeqCst);
        }
        found
    }
}

unsafe fn size_of_item(parent: Raw, item: Item) -> Option<u64> {
    let path = unsafe { path_of(parent, item)? };
    KNOWN.size(&path, if has_windows() { DRAWING } else { SORTING })
}

unsafe extern "system" fn details_ex(this: Raw, item: Item, key: *const PROPERTYKEY, value: *mut Value) -> HRESULT {
    let size = careful(None, || unsafe {
        if is_size(key) && !value.is_null() && is_folder(item) { size_of_item(this, item) } else { None }
    });
    let _inside = Inside::enter();
    unsafe {
        if let Some(size) = size {
            value.write(Value::number(size));
            return S_OK;
        }
        let original: DetailsEx = std::mem::transmute(DETAILS.original());
        original(this, item, key, value)
    }
}

unsafe extern "system" fn compare(this: Raw, how: LPARAM, a: Item, b: Item) -> HRESULT {
    let _inside = Inside::enter();
    unsafe {
        let original: Compare = std::mem::transmute(COMPARE.original());
        if how & COLUMN_MASK == SIZE_COLUMN && (is_folder(a) || is_folder(b)) {
            let order = careful(None, || Some(any_size(this, a)?.cmp(&any_size(this, b)?)));
            match order {
                Some(std::cmp::Ordering::Less) => return 0xFFFF,
                Some(std::cmp::Ordering::Greater) => return 1,
                _ => {}
            }
        }
        original(this, how, a, b)
    }
}

/// Sizes found while sorting, which asks for each again and again, by what stands for the item.
struct Sorting {
    folder: usize,
    used: Instant,
    sizes: HashMap<u64, u64, BuildHasherDefault<Plain>>,
}

static SORTED: Mutex<Option<Sorting>> = Mutex::new(None);
/// One sorting is over when nothing was compared for this long.
const PAUSE: Duration = Duration::from_millis(500);

/// For keys that are hashes already.
#[derive(Default)]
struct Plain(u64);

impl Hasher for Plain {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {}
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

unsafe fn hash(item: Item) -> u64 {
    unsafe {
        let length = (item as *const u16).read_unaligned() as usize;
        let bytes = std::slice::from_raw_parts(item as *const u8, length);
        let mix = |h: u64, n: u64| (h ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
        let parts = bytes.chunks(8).map(|c| c.iter().fold(0, |n, &b| n << 8 | b as u64));
        parts.fold(length as u64, mix).wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }
}

/// Lets go of them once nothing is sorted any more.
pub fn forget() {
    let mut sorted = SORTED.lock().unwrap_or_else(|e| e.into_inner());
    if sorted.as_ref().is_some_and(|s| s.used.elapsed() > PAUSE) {
        *sorted = None;
    }
}

/// Of a folder or a file. A folder whose size is not known goes with the empty ones.
unsafe fn any_size(parent: Raw, item: Item) -> Option<u64> {
    unsafe {
        if item.is_null() {
            return None;
        }
        let id = hash(item);
        {
            let mut sorted = SORTED.lock().unwrap_or_else(|e| e.into_inner());
            let same = |s: &Sorting| s.folder == parent as usize && s.used.elapsed() < PAUSE;
            if !sorted.as_ref().is_some_and(same) {
                *sorted = Some(Sorting { folder: parent as usize, used: Instant::now(), sizes: HashMap::default() });
            }
            let sorted = sorted.as_mut()?;
            let known = sorted.sizes.get(&id).copied();
            if known.is_some() {
                // Sorting many takes a while, and must not lose them halfway.
                sorted.used = Instant::now();
                return known;
            }
        }
        let size = find_size(parent, item)?;
        if let Some(s) = SORTED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            s.sizes.insert(id, size);
            s.used = Instant::now();
        }
        Some(size)
    }
}

unsafe fn find_size(parent: Raw, item: Item) -> Option<u64> {
    unsafe {
        if is_folder(item) {
            return Some(size_of_item(parent, item).unwrap_or(0));
        }
        let original: DetailsEx = std::mem::transmute(DETAILS.original());
        let mut value = Value { kind: 0, reserved: [0; 3], number: 0, rest: 0 };
        (original(parent, item, &SIZE, &mut value) >= 0 && value.kind == A_NUMBER).then_some(value.number)
    }
}

unsafe extern "system" fn format(
    key: *const PROPERTYKEY,
    value: *const Value,
    flags: i32,
    text: *mut *mut u16,
) -> HRESULT {
    let _inside = Inside::enter();
    unsafe {
        let original: Format = std::mem::transmute(FORMAT.original());
        let is_big = is_size(key) && !value.is_null() && (*value).kind == A_NUMBER && (*value).number >= BIG;
        original(key, value, if is_big { flags & !PDFF_ALWAYSKB } else { flags }, text)
    }
}

unsafe extern "system" fn bind(this: Raw, item: Item, context: Raw, wanted: *const GUID, out: *mut Raw) -> HRESULT {
    let _inside = Inside::enter();
    unsafe {
        let original: Bind = std::mem::transmute(BIND.original());
        let result = original(this, item, context, wanted, out);
        if result >= 0 && !wanted.is_null() && same(&*wanted, &STORE_FACTORY) && !out.is_null() && !(*out).is_null() {
            careful((), || {
                if is_folder(item)
                    && let Some(path) = path_of(this, item)
                {
                    *out = Factory::around(Object(*out), path);
                }
            });
        }
        result
    }
}

// ---- what the list gets a folder's columns from

/// Hands out what Windows knows about a folder, with its size added.
#[repr(C)]
struct Factory {
    table: &'static Table,
    uses: AtomicU32,
    inner: Object,
    path: Vec<u16>,
    _inside: Inside,
}

#[repr(C)]
struct Table {
    query: unsafe extern "system" fn(Raw, *const GUID, *mut Raw) -> HRESULT,
    add_ref: unsafe extern "system" fn(Raw) -> u32,
    release: unsafe extern "system" fn(Raw) -> u32,
    get_store: GetStore,
    get_store_for_keys: GetStoreForKeys,
}

static TABLE: Table =
    Table { query, add_ref, release, get_store: get_store as GetStore, get_store_for_keys: get_store_for_keys as _ };

impl Factory {
    fn around(inner: Object, path: Vec<u16>) -> Raw {
        let new = Self { table: &TABLE, uses: AtomicU32::new(1), inner, path, _inside: Inside::enter() };
        Box::into_raw(Box::new(new)).cast()
    }

    /// Adds the size to what Windows said, if it is known.
    unsafe fn add_size(&self, wanted: *const GUID, out: *mut Raw) {
        unsafe {
            let Some(size) = KNOWN.size(&self.path, if has_windows() { DRAWING } else { SORTING }) else { return };
            let Ok(both) = with_size(*out, size, &*wanted) else { return };
            drop(Object(std::mem::replace(&mut *out, both)));
        }
    }
}

unsafe fn with_size(store: Raw, size: u64, wanted: &GUID) -> std::io::Result<Raw> {
    type SetValue = unsafe extern "system" fn(Raw, *const PROPERTYKEY, *const Value) -> HRESULT;
    unsafe {
        let ours = Object::from_call(|out| PSCreateMemoryPropertyStore(&STORE, out))?;
        let set: SetValue = std::mem::transmute(ours.method(SET_VALUE));
        issai::com::check(set(ours.0, &SIZE, &Value::number(size)))?;
        // The first that knows something about a property is asked.
        let both = [ours.0, store];
        let both = Object::from_call(|out| PSCreateMultiplexPropertyStore(both.as_ptr(), 2, wanted, out))?;
        let raw = both.0;
        std::mem::forget(both);
        Ok(raw)
    }
}

unsafe extern "system" fn query(this: Raw, wanted: *const GUID, out: *mut Raw) -> HRESULT {
    let _inside = Inside::enter();
    unsafe {
        if same(&*wanted, &UNKNOWN) || same(&*wanted, &STORE_FACTORY) {
            add_ref(this);
            *out = this;
            return S_OK;
        }
        type Query = unsafe extern "system" fn(Raw, *const GUID, *mut Raw) -> HRESULT;
        let inner = &(*(this as *const Factory)).inner;
        let ask: Query = std::mem::transmute(inner.method(0));
        ask(inner.0, wanted, out)
    }
}

unsafe extern "system" fn add_ref(this: Raw) -> u32 {
    unsafe { (*(this as *const Factory)).uses.fetch_add(1, SeqCst) + 1 }
}

unsafe extern "system" fn release(this: Raw) -> u32 {
    let _inside = Inside::enter();
    unsafe {
        let left = (*(this as *const Factory)).uses.fetch_sub(1, SeqCst) - 1;
        if left == 0 {
            drop(Box::from_raw(this as *mut Factory));
        }
        left
    }
}

unsafe extern "system" fn get_store(
    this: Raw,
    flags: i32,
    context: Raw,
    wanted: *const GUID,
    out: *mut Raw,
) -> HRESULT {
    let _inside = Inside::enter();
    unsafe {
        let factory = &*(this as *const Factory);
        let original: GetStore = std::mem::transmute(factory.inner.method(GET_STORE));
        let result = original(factory.inner.0, flags, context, wanted, out);
        if result >= 0 {
            careful((), || factory.add_size(wanted, out));
        }
        result
    }
}

unsafe extern "system" fn get_store_for_keys(
    this: Raw,
    keys: *const PROPERTYKEY,
    count: u32,
    flags: i32,
    wanted: *const GUID,
    out: *mut Raw,
) -> HRESULT {
    let _inside = Inside::enter();
    unsafe {
        let factory = &*(this as *const Factory);
        let original: GetStoreForKeys = std::mem::transmute(factory.inner.method(GET_STORE_FOR_KEYS));
        let result = original(factory.inner.0, keys, count, flags, wanted, out);
        if result >= 0 && (0..count as usize).any(|i| is_size(keys.add(i))) {
            careful((), || factory.add_size(wanted, out));
        }
        result
    }
}

/// Some folder on disk, as Explorer sees it.
unsafe fn some_folder() -> std::io::Result<Object> {
    unsafe {
        let path: Vec<u16> = issai::admin::windows_dir().to_string_lossy().encode_utf16().chain([0]).collect();
        let mut id = null_mut();
        issai::com::check(SHParseDisplayName(path.as_ptr(), null_mut(), &mut id, 0, null_mut()))?;
        let folder = Object::from_call(|out| SHBindToObject(null_mut(), id, null_mut(), &SHELL_FOLDER_2, out));
        CoTaskMemFree(id.cast_const().cast());
        folder
    }
}
