//! Values from inside files, such as how long a video is, read through Windows' property system
//! on threads of their own. Rows that are on screen are read first, then the rest of the folder,
//! so that sorting by them does not wait for one file after another as in Explorer.
//!
//! Opening files keeps a slow disk busy just when the next folder is to be read, so it starts only
//! once a folder stays open, with few files at a time unless the list is sorted by such a value.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::PROPERTYKEY;
use windows_sys::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END,
};
use windows_sys::Win32::UI::Shell::PropertiesSystem::{
    GPS_BESTEFFORT, PDFF_DEFAULT, PSFormatForDisplayAlloc, PSGetPropertyKeyFromName, SHGetPropertyStoreFromParsingName,
};
use windows_sys::core::{GUID, HRESULT, PWSTR};

use super::listing::{Column, Detail, Order, sort_key, wide, z};
use crate::com::Object;

const IPROPERTY_STORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);
/// Its method that reads one value.
const GET_VALUE: usize = 5;

/// How long a folder is open before files on screen are read.
const SETTLED: Duration = Duration::from_millis(150);
/// The same for the rest of the folder, read one by one when nothing else wants the disk.
const QUIET: Duration = Duration::from_millis(1500);
/// Most files on screen read at once.
const FEW: usize = 3;
/// A thread with nothing to do for this long ends.
const IDLE: Duration = Duration::from_secs(5);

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

struct Queue {
    /// On screen, the last first.
    now: Vec<Job>,
    /// The rest of the folder.
    later: Vec<Job>,
    generation: u64,
    /// When the folder was opened.
    since: Instant,
    /// The list is sorted by such a value, so all are wanted at once.
    hurry: bool,
    threads: usize,
    /// Being read at this moment.
    busy: usize,
    quit: bool,
}

impl Queue {
    /// What to read next, and whether that can wait for everything else on the computer.
    fn next(&mut self) -> Option<(Job, bool)> {
        if self.hurry {
            return self.now.pop().or_else(|| self.later.pop()).map(|j| (j, false));
        }
        let open = self.since.elapsed();
        if open >= SETTLED
            && let Some(j) = self.now.pop()
        {
            return Some((j, false));
        }
        (open >= QUIET && self.busy == 0).then(|| self.later.pop()).flatten().map(|j| (j, true))
    }

    /// How long until there may be something to read, unless more is asked for.
    fn rest(&self) -> Option<Duration> {
        let due = match () {
            _ if !self.now.is_empty() => SETTLED,
            _ if !self.later.is_empty() && self.busy == 0 => QUIET,
            _ => return None,
        };
        Some(due.saturating_sub(self.since.elapsed()).max(Duration::from_millis(1)))
    }

    fn wanted_threads(&self) -> usize {
        match self.hurry {
            // Mostly waiting for the disk and for each type's reader, so several at once.
            true => {
                let most = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
                (self.now.len() + self.later.len() + self.busy).min(most)
            }
            false => (self.now.len() + self.busy).min(FEW).max(!self.later.is_empty() as usize),
        }
    }
}

type Shared = (Mutex<Queue>, Condvar);

pub struct Details {
    shared: Arc<Shared>,
    deliver: Arc<dyn Fn(Done) + Send + Sync>,
}

impl Details {
    pub fn start(deliver: impl Fn(Done) + Send + Sync + 'static) -> Self {
        let queue = Queue {
            now: Vec::new(),
            later: Vec::new(),
            generation: 0,
            since: Instant::now(),
            hurry: false,
            threads: 0,
            busy: 0,
            quit: false,
        };
        Self { shared: Arc::new((Mutex::new(queue), Condvar::new())), deliver: Arc::new(deliver) }
    }

    /// Has enough threads for what is asked for, which end by themselves later.
    fn wake(&self, mut q: MutexGuard<Queue>) {
        while q.threads < q.wanted_threads() {
            q.threads += 1;
            let (shared, deliver) = (self.shared.clone(), self.deliver.clone());
            std::thread::spawn(move || work(&shared, &*deliver));
        }
        self.shared.1.notify_all();
    }

    /// Forgets what was asked for before, as another folder is opened.
    pub fn restart(&self, generation: u64) {
        let mut q = self.shared.0.lock().unwrap();
        q.generation = generation;
        q.since = Instant::now();
        q.now.clear();
        q.later.clear();
    }

    /// Whether the list is sorted by such a value.
    pub fn hurry(&self, on: bool) {
        let mut q = self.shared.0.lock().unwrap();
        if q.hurry != on {
            q.hurry = on;
            self.wake(q);
        }
    }

    pub fn ask(&self, job: Job) {
        let mut q = self.shared.0.lock().unwrap();
        if job.generation == q.generation {
            q.now.push(job);
            self.wake(q);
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
        self.wake(q);
    }

    /// How many are still to be read before the list is in order.
    pub fn waiting(&self) -> usize {
        let q = self.shared.0.lock().unwrap();
        if q.hurry { q.now.len() + q.later.len() + q.busy } else { 0 }
    }
}

impl Drop for Details {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().quit = true;
        self.shared.1.notify_all();
    }
}

/// Waits for the next file to read; `None` once the thread is to end.
fn next(shared: &Shared) -> Option<(Job, bool)> {
    let mut q = shared.0.lock().unwrap();
    loop {
        if q.quit {
            q.threads -= 1;
            return None;
        }
        if let Some(found) = q.next() {
            q.busy += 1;
            return Some(found);
        }
        let rest = q.rest();
        let (after, waited) = shared.1.wait_timeout(q, rest.unwrap_or(IDLE)).unwrap();
        q = after;
        if rest.is_none() && waited.timed_out() && q.rest().is_none() {
            q.threads -= 1;
            return None;
        }
    }
}

fn work(shared: &Shared, deliver: &(dyn Fn(Done) + Send + Sync)) {
    unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
    let mut keys = Keys::default();
    while let Some((job, can_wait)) = next(shared) {
        let current = shared.0.lock().unwrap().generation == job.generation;
        let mut values = Vec::new();
        if current {
            unsafe {
                if can_wait {
                    SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
                }
                values = read(&job.path, &job.columns, &mut keys);
                if can_wait {
                    SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
                }
            }
        }
        let last = {
            let mut q = shared.0.lock().unwrap();
            q.busy -= 1;
            q.now.is_empty() && q.later.is_empty() && q.busy == 0
        };
        if current {
            deliver(Done { generation: job.generation, path: job.path, modified: job.modified, values, last });
        }
    }
    unsafe { CoUninitialize() };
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
    fn reads_once_a_folder_stays_open() {
        let (sender, done) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        let details = Details::start(move |d: Done| sender.lock().unwrap().send((d.generation, d.modified)).unwrap());
        let threads = || details.shared.0.lock().unwrap().threads;
        let job = |generation, modified| Job {
            generation,
            path: z(&wide(r"C:\surely\not\here.mp4")).into(),
            modified,
            columns: vec![Column::Length],
        };
        assert_eq!(threads(), 0);
        let started = Instant::now();
        details.restart(1);
        details.ask(job(1, 0));
        details.restart(2);
        details.ask_later((1..=9).map(|n| job(2, n)).collect());
        assert_eq!(threads(), 1);
        details.ask(job(2, 10));
        // On screen first, and nothing of the folder before.
        assert_eq!(done.recv_timeout(Duration::from_secs(10)).unwrap(), (2, 10));
        assert!(started.elapsed() >= SETTLED);
        assert_eq!(done.try_recv().ok(), None);
        // Sorted by one of them, without waiting for the rest.
        details.hurry(true);
        let rest: std::collections::HashSet<_> =
            (0..9).map(|_| done.recv_timeout(Duration::from_secs(10)).unwrap().1).collect();
        assert_eq!(rest.len(), 9);
        details.hurry(false);
        assert_eq!(done.try_recv().ok(), None);
    }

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
