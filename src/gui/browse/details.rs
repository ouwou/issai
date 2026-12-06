//! Values from inside files, such as how long a video is, read through Windows' property system
//! on threads of their own. Rows that are on screen are read first, then the rest of the folder,
//! so that sorting by them does not wait for one file after another as in Explorer.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Condvar, Mutex};

use windows_sys::Win32::Foundation::PROPERTYKEY;
use windows_sys::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows_sys::Win32::UI::Shell::PropertiesSystem::{
    GPS_BESTEFFORT, PDFF_DEFAULT, PSFormatForDisplayAlloc, PSGetPropertyKeyFromName, SHGetPropertyStoreFromParsingName,
};
use windows_sys::core::{GUID, HRESULT, PWSTR};

use super::listing::{Column, Detail, Order, sort_key, wide, z};
use crate::com::Object;

const IPROPERTY_STORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);
/// Its method that reads one value.
const GET_VALUE: usize = 5;

pub struct Job {
    pub generation: u64,
    /// Ending in a NUL.
    pub path: Arc<[u16]>,
    /// When the file was changed, as listed; values of other versions do not count.
    pub modified: u64,
    pub columns: Vec<Column>,
}

pub struct Done {
    pub generation: u64,
    pub path: Arc<[u16]>,
    pub modified: u64,
    pub values: Vec<(Column, Option<Detail>)>,
    /// Whether nothing else is waiting, for a last sort.
    pub last: bool,
}

#[derive(Default)]
struct Queue {
    /// On screen, the last first.
    now: Vec<Job>,
    /// The rest of the folder.
    later: Vec<Job>,
    generation: u64,
    /// Being read at this moment.
    busy: usize,
    quit: bool,
}

pub struct Details {
    shared: Arc<(Mutex<Queue>, Condvar)>,
}

impl Details {
    pub fn start(deliver: impl Fn(Done) + Send + Sync + 'static) -> Self {
        let shared: Arc<(Mutex<Queue>, Condvar)> = Arc::default();
        let deliver = Arc::new(deliver);
        // Reading is mostly waiting for the disk and for each type's reader, so several at once.
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
        for _ in 0..threads {
            let (shared, deliver) = (shared.clone(), deliver.clone());
            std::thread::spawn(move || work(&shared, &*deliver));
        }
        Self { shared }
    }

    /// Forgets what was asked for before.
    pub fn restart(&self, generation: u64) {
        let mut q = self.shared.0.lock().unwrap();
        q.generation = generation;
        q.now.clear();
        q.later.clear();
    }

    pub fn ask(&self, job: Job) {
        let mut q = self.shared.0.lock().unwrap();
        if job.generation == q.generation {
            q.now.push(job);
            self.shared.1.notify_one();
        }
    }

    /// After what is on screen, in the order given.
    pub fn ask_later(&self, jobs: Vec<Job>) {
        let mut q = self.shared.0.lock().unwrap();
        let generation = q.generation;
        let mut jobs: Vec<Job> = jobs.into_iter().filter(|j| j.generation == generation).collect();
        jobs.reverse();
        jobs.append(&mut q.later);
        q.later = jobs;
        self.shared.1.notify_all();
    }

    /// How many are still to be read.
    pub fn waiting(&self) -> usize {
        let q = self.shared.0.lock().unwrap();
        q.now.len() + q.later.len() + q.busy
    }
}

impl Drop for Details {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().quit = true;
        self.shared.1.notify_all();
    }
}

fn work(shared: &(Mutex<Queue>, Condvar), deliver: &(dyn Fn(Done) + Send + Sync)) {
    unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
    let mut keys = Keys::default();
    loop {
        let job = {
            let mut q = shared.0.lock().unwrap();
            loop {
                if q.quit {
                    drop(q);
                    unsafe { CoUninitialize() };
                    return;
                }
                if let Some(j) = q.now.pop().or_else(|| q.later.pop()) {
                    q.busy += 1;
                    break j;
                }
                q = shared.1.wait(q).unwrap();
            }
        };
        let current = shared.0.lock().unwrap().generation == job.generation;
        let values = if current { unsafe { read(&job.path, &job.columns, &mut keys) } } else { Vec::new() };
        let last = {
            let mut q = shared.0.lock().unwrap();
            q.busy -= 1;
            q.now.is_empty() && q.later.is_empty() && q.busy == 0
        };
        if current {
            deliver(Done { generation: job.generation, path: job.path, modified: job.modified, values, last });
        }
    }
}

/// The property system's keys by name, looked up once.
#[derive(Default)]
struct Keys(HashMap<&'static str, Option<PROPERTYKEY>>);

impl Keys {
    fn get(&mut self, name: &'static str) -> Option<PROPERTYKEY> {
        *self.0.entry(name).or_insert_with(|| unsafe {
            let mut key: PROPERTYKEY = std::mem::zeroed();
            (PSGetPropertyKeyFromName(z(&wide(name)).as_ptr(), &mut key) >= 0).then_some(key)
        })
    }
}

/// Everything asked for, `None` where the file has nothing.
unsafe fn read(path: &[u16], columns: &[Column], keys: &mut Keys) -> Vec<(Column, Option<Detail>)> {
    unsafe {
        // Without opening files that would have to be fetched first, such as some in the cloud.
        let store = Object::from_call(|out| {
            SHGetPropertyStoreFromParsingName(path.as_ptr(), null_mut(), GPS_BESTEFFORT, &IPROPERTY_STORE, out)
        });
        let Ok(store) = store else { return columns.iter().map(|&c| (c, None)).collect() };
        columns
            .iter()
            .map(|&c| {
                let mut found = c.properties().iter().find_map(|&name| value(&store, keys.get(name)?));
                if c == Column::Dimensions {
                    found = match found {
                        Some(d) => Some(Detail { order: Order::Number(area(&d.text)), ..d }),
                        // Videos have their frame size instead.
                        None => frame_size(&store, keys),
                    };
                }
                (c, found)
            })
            .collect()
    }
}

/// Of "1920 x 1080", for sorting by size.
fn area(text: &[u16]) -> f64 {
    let numbers: Vec<f64> =
        String::from_utf16_lossy(text).split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect();
    numbers.iter().take(2).product()
}

unsafe fn frame_size(store: &Object, keys: &mut Keys) -> Option<Detail> {
    unsafe {
        let number = |d: Option<Detail>| match d?.order {
            Order::Number(n) if n > 0.0 => Some(n),
            _ => None,
        };
        let width = number(value(store, keys.get("System.Video.FrameWidth")?))?;
        let height = number(value(store, keys.get("System.Video.FrameHeight")?))?;
        Some(Detail { text: wide(&format!("{width} x {height}")).into(), order: Order::Number(width * height) })
    }
}

/// As Explorer shows it, such as "00:03:45" or "320kbps".
unsafe fn value(store: &Object, key: PROPERTYKEY) -> Option<Detail> {
    type GetValue = unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *mut PROPVARIANT) -> HRESULT;
    unsafe {
        let get: GetValue = std::mem::transmute(store.method(GET_VALUE));
        let mut v: PROPVARIANT = std::mem::zeroed();
        if get(store.0, &key, &mut v) < 0 {
            return None;
        }
        let inner = &v.Anonymous.Anonymous;
        let u = &inner.Anonymous;
        let number = match inner.vt {
            // VT_EMPTY, VT_NULL
            0 | 1 => {
                PropVariantClear(&mut v);
                return None;
            }
            2 => Some(u.iVal as f64),
            3 | 22 => Some(u.lVal as f64),
            4 => Some(u.fltVal as f64),
            5 => Some(u.dblVal),
            11 => Some(if u.boolVal != 0 { 1.0 } else { 0.0 }),
            16 => Some(u.cVal as f64),
            17 => Some(u.bVal as f64),
            18 => Some(u.uiVal as f64),
            19 | 23 => Some(u.ulVal as f64),
            20 => Some(u.hVal as f64),
            21 => Some(u.uhVal as f64),
            // VT_FILETIME
            64 => Some(((u.filetime.dwHighDateTime as u64) << 32 | u.filetime.dwLowDateTime as u64) as f64),
            _ => None,
        };
        let mut shown: PWSTR = null_mut();
        let formatted = PSFormatForDisplayAlloc(&key, &v, PDFF_DEFAULT, &mut shown) >= 0 && !shown.is_null();
        let mut text = Vec::new();
        if formatted {
            let mut n = 0;
            while *shown.add(n) != 0 {
                n += 1;
            }
            text = plain(std::slice::from_raw_parts(shown, n));
            CoTaskMemFree(shown as *const c_void);
        }
        PropVariantClear(&mut v);
        if text.is_empty() {
            return None;
        }
        let order = match number {
            Some(n) => Order::Number(n),
            None => Order::Text(sort_key(&text)),
        };
        Some(Detail { text: text.into(), order })
    }
}

/// Without the invisible marks Windows puts around dates and sizes for right-to-left languages.
fn plain(text: &[u16]) -> Vec<u16> {
    text.iter().copied().filter(|c| !matches!(c, 0x200E | 0x200F | 0x202A..=0x202E)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_values_from_inside_files() {
        unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
        let mut keys = Keys::default();
        // A picture that comes with Windows, and a program.
        let windows = std::env::var("SystemRoot").unwrap();
        let picture = format!(r"{windows}\Web\Screen\img100.jpg");
        let program = format!(r"{windows}\notepad.exe");
        if std::path::Path::new(&picture).exists() {
            let values = unsafe { read(&z(&wide(&picture)), &[Column::Dimensions, Column::Length], &mut keys) };
            let dimensions = values[0].1.as_ref().expect("a picture has dimensions");
            let shown = String::from_utf16_lossy(&dimensions.text);
            assert!(shown.contains(" x "), "{shown}");
            assert!(matches!(dimensions.order, Order::Number(n) if n > 10_000.0));
            assert!(values[1].1.is_none(), "a picture has no length");
        }
        let values = unsafe { read(&z(&wide(&program)), &[Column::FileVersion], &mut keys) };
        assert!(values[0].1.is_some(), "a program has a version");
        let missing = unsafe { read(&z(&wide(r"C:\surely\not\here.mp4")), &[Column::Length], &mut keys) };
        assert!(missing[0].1.is_none());
        assert_eq!(area(&wide("1920 x 1080")), 1920.0 * 1080.0);
        assert_eq!(plain(&[0x200E, b'5' as u16, 0x202C]), vec![b'5' as u16]);
    }
}
