//! Thumbnails and icons, made on threads of their own so that the window never waits for them.
//!
//! What was asked for last comes first, which is what is on screen. Thumbnails Windows already
//! keeps come before those it has to make.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, HICON};
use windows_sys::core::{GUID, HRESULT};

use super::listing::z;
use crate::com::Object;

const IIMAGE_FACTORY: GUID = GUID::from_u128(0xbcc18b79_ba16_442f_80c4_8a59c30c463b);
const FACTORY_GET_IMAGE: usize = 3;
const THREADS: usize = 3;
/// A thread with nothing to do for this long ends.
const IDLE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// The file's own picture of what is in it, if it has one.
    Thumbnail,
    /// The icon at the size asked for.
    Icon,
    /// The file's own small icon, for types such as programs whose files each have their own.
    Own,
}

#[derive(Clone)]
pub struct Job {
    pub generation: u64,
    pub kind: Kind,
    /// NUL-terminated.
    pub path: Arc<[u16]>,
    pub size: i32,
    /// What the result is filed under: the path, or the icon for `Kind::Icon`.
    pub key: Key,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Path(Arc<[u16]>, u64, i32),
    Icon(i32, i32),
}

/// Premultiplied, top-down, 32 bits per pixel.
pub struct Picture {
    pub bitmap: HBITMAP,
    pub width: i32,
    pub height: i32,
}

// Only ever used by one thread at a time.
unsafe impl Send for Picture {}

impl Drop for Picture {
    fn drop(&mut self) {
        unsafe { DeleteObject(self.bitmap) };
    }
}

impl Picture {
    pub fn bytes(&self) -> usize {
        (self.width * self.height * 4) as usize
    }
}

pub enum Done {
    /// `None` if there is none, for thumbnails of files without.
    Picture(u64, Key, Option<Picture>),
    /// An index in the system image list, and the overlay such as a shortcut's arrow.
    Own(u64, Arc<[u16]>, i32, u8),
}

#[derive(Default)]
struct Queue {
    /// The last is next.
    jobs: Vec<Job>,
    /// Thumbnails Windows has to make, after everything else.
    slow: Vec<Job>,
    generation: u64,
    threads: usize,
    busy: usize,
    quit: bool,
}

type Shared = (Mutex<Queue>, Condvar);

pub struct Pictures {
    shared: Arc<Shared>,
    deliver: Arc<dyn Fn(Done) + Send + Sync>,
}

impl Pictures {
    pub fn start(deliver: impl Fn(Done) + Send + Sync + 'static) -> Self {
        Self { shared: Arc::default(), deliver: Arc::new(deliver) }
    }

    /// Has enough threads for what is asked for, which end by themselves later.
    fn wake(&self, mut q: MutexGuard<Queue>) {
        while q.threads < (q.jobs.len() + q.slow.len() + q.busy).min(THREADS) {
            q.threads += 1;
            let (shared, deliver) = (self.shared.clone(), self.deliver.clone());
            std::thread::spawn(move || work(&shared, &*deliver));
        }
        self.shared.1.notify_all();
    }

    /// Forgets what was asked for before.
    pub fn restart(&self, generation: u64) {
        let mut q = self.shared.0.lock().unwrap();
        q.generation = generation;
        q.jobs.clear();
        q.slow.clear();
    }

    pub fn ask(&self, job: Job) {
        let mut q = self.shared.0.lock().unwrap();
        if job.generation == q.generation {
            q.jobs.push(job);
            self.wake(q);
        }
    }

    /// For later, once what was asked for is done.
    pub fn ask_later(&self, jobs: impl IntoIterator<Item = Job>) {
        let mut q = self.shared.0.lock().unwrap();
        let generation = q.generation;
        // Behind whatever is there already, which is wanted sooner.
        let mut later: Vec<Job> = jobs.into_iter().filter(|j| j.generation == generation).collect();
        later.reverse();
        later.append(&mut q.slow);
        q.slow = later;
        self.wake(q);
    }
}

impl Drop for Pictures {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().quit = true;
        self.shared.1.notify_all();
    }
}

/// Waits for the next picture to make, and whether Windows may take long for it; `None` once the
/// thread is to end.
fn next(shared: &Shared) -> Option<(Job, bool)> {
    let mut q = shared.0.lock().unwrap();
    while !q.quit {
        let found = q.jobs.pop().map(|j| (j, false));
        if let Some(found) = found.or_else(|| q.slow.pop().map(|j| (j, true))) {
            q.busy += 1;
            return Some(found);
        }
        let (after, waited) = shared.1.wait_timeout(q, IDLE).unwrap();
        q = after;
        if waited.timed_out() && q.jobs.is_empty() && q.slow.is_empty() {
            break;
        }
    }
    q.threads -= 1;
    None
}

fn work(shared: &Shared, deliver: &(dyn Fn(Done) + Send + Sync)) {
    unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
    while let Some((job, slow)) = next(shared) {
        if shared.0.lock().unwrap().generation == job.generation {
            make(job, slow, shared, deliver);
        }
        shared.0.lock().unwrap().busy -= 1;
    }
    unsafe { CoUninitialize() };
}

fn make(job: Job, slow: bool, shared: &Shared, deliver: &(dyn Fn(Done) + Send + Sync)) {
    match job.kind {
        Kind::Own => {
            let (icon, overlay) = unsafe { own_icon(&job.path) };
            deliver(Done::Own(job.generation, job.path.clone(), icon, overlay));
        }
        Kind::Icon => {
            let picture = unsafe { image(&job.path, job.size, SIIGBF_ICONONLY) };
            deliver(Done::Picture(job.generation, job.key, picture));
        }
        Kind::Thumbnail => {
            let flags = SIIGBF_THUMBNAILONLY | if slow { 0 } else { SIIGBF_INCACHEONLY };
            match unsafe { image(&job.path, job.size, flags) } {
                Some(p) => deliver(Done::Picture(job.generation, job.key, Some(p))),
                None if !slow => {
                    shared.0.lock().unwrap().slow.push(job);
                    shared.1.notify_one();
                }
                None => deliver(Done::Picture(job.generation, job.key, None)),
            }
        }
    }
}

unsafe fn own_icon(path: &[u16]) -> (i32, u8) {
    unsafe {
        let mut info: SHFILEINFOW = std::mem::zeroed();
        let flags = SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_ICON | SHGFI_OVERLAYINDEX;
        if SHGetFileInfoW(path.as_ptr(), 0, &mut info, size_of_val(&info) as u32, flags) == 0 {
            return (-1, 0);
        }
        if !info.hIcon.is_null() {
            DestroyIcon(info.hIcon as HICON);
        }
        (info.iIcon & 0xFF_FFFF, (info.iIcon >> 24) as u8)
    }
}

/// What Windows shows for a file at this size, with its proportions.
unsafe fn image(path: &[u16], size: i32, flags: SIIGBF) -> Option<Picture> {
    type GetImage = unsafe extern "system" fn(*mut c_void, SIZE, SIIGBF, *mut HBITMAP) -> HRESULT;
    unsafe {
        let path = z(path);
        let factory =
            Object::from_call(|out| SHCreateItemFromParsingName(path.as_ptr(), null_mut(), &IIMAGE_FACTORY, out))
                .ok()?;
        let get: GetImage = std::mem::transmute(factory.method(FACTORY_GET_IMAGE));
        let mut bitmap = null_mut();
        if get(factory.0, SIZE { cx: size, cy: size }, flags, &mut bitmap) < 0 || bitmap.is_null() {
            return None;
        }
        let picture = premultiplied(bitmap);
        DeleteObject(bitmap);
        picture
    }
}

/// A copy that can be drawn with its transparency, whatever form Windows gave it in.
unsafe fn premultiplied(source: HBITMAP) -> Option<Picture> {
    unsafe {
        let mut info: BITMAP = std::mem::zeroed();
        if GetObjectW(source, size_of::<BITMAP>() as i32, (&raw mut info).cast()) == 0 {
            return None;
        }
        let (width, height) = (info.bmWidth, info.bmHeight.abs());
        if width <= 0 || height <= 0 {
            return None;
        }
        let mut header: BITMAPINFO = std::mem::zeroed();
        header.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        header.bmiHeader.biWidth = width;
        header.bmiHeader.biHeight = -height;
        header.bmiHeader.biPlanes = 1;
        header.bmiHeader.biBitCount = 32;
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        let screen = GetDC(null_mut());
        let read = GetDIBits(screen, source, 0, height as u32, pixels.as_mut_ptr().cast(), &mut header, DIB_RGB_COLORS);
        ReleaseDC(null_mut(), screen);
        if read == 0 {
            return None;
        }
        let has_alpha = info.bmBitsPixel == 32 && pixels.chunks_exact(4).any(|p| p[3] != 0);
        if !has_alpha {
            pixels.chunks_exact_mut(4).for_each(|p| p[3] = 255);
        } else if pixels.chunks_exact(4).any(|p| p[0] > p[3] || p[1] > p[3] || p[2] > p[3]) {
            // Not premultiplied yet.
            for p in pixels.chunks_exact_mut(4) {
                let a = p[3] as u32;
                for c in &mut p[..3] {
                    *c = ((*c as u32 * a + 127) / 255) as u8;
                }
            }
        }
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(null_mut(), &header, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() || bits.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast(), pixels.len());
        Some(Picture { bitmap, width, height })
    }
}

/// Draws a picture to fit within `area`, centred, as Explorer does.
pub unsafe fn draw(dc: HDC, memory: HDC, picture: &Picture, area: RECT, faded: bool) {
    unsafe {
        let (w, h) = (area.right - area.left, area.bottom - area.top);
        let scale = f64::min(w as f64 / picture.width as f64, h as f64 / picture.height as f64).min(1.0);
        let (dw, dh) = (
            ((picture.width as f64 * scale).round() as i32).max(1),
            ((picture.height as f64 * scale).round() as i32).max(1),
        );
        let (x, y) = (area.left + (w - dw) / 2, area.top + (h - dh) / 2);
        let old = SelectObject(memory, picture.bitmap);
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: if faded { 128 } else { 255 },
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        SetStretchBltMode(dc, HALFTONE);
        AlphaBlend(dc, x, y, dw, dh, memory, 0, 0, picture.width, picture.height, blend);
        SelectObject(memory, old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_pictures_of_files() {
        let base = std::env::temp_dir().join(format!("issai-test-{}-pictures", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let file = base.join("note.txt");
        std::fs::write(&file, "hello").unwrap();
        let path: Vec<u16> = file.to_str().unwrap().encode_utf16().collect();
        unsafe {
            CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
            let icon = image(&path, 96, SIIGBF_ICONONLY).expect("an icon");
            assert!(icon.width <= 96 && icon.height <= 96 && icon.width >= 32, "{}x{}", icon.width, icon.height);
            let (index, _) = own_icon(&z(&path));
            assert!(index >= 0);
            assert!(
                image(&z(&base.join("missing.txt").to_str().unwrap().encode_utf16().collect::<Vec<_>>()), 96, 0)
                    .is_none()
            );
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn hands_out_the_latest_first() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let sender = Mutex::new(sender);
        let pictures = Pictures::start(move |d| {
            let _ = sender.lock().unwrap().send(matches!(d, Done::Own(..)));
        });
        pictures.restart(1);
        let path: Arc<[u16]> = z(&"C:\\".encode_utf16().collect::<Vec<_>>()).into();
        let job = |generation| Job { generation, kind: Kind::Own, path: path.clone(), size: 16, key: Key::Icon(0, 0) };
        pictures.ask(job(0));
        pictures.ask(job(1));
        assert!(receiver.recv_timeout(std::time::Duration::from_secs(10)).unwrap());
        assert!(receiver.recv_timeout(std::time::Duration::from_millis(300)).is_err(), "the old one is dropped");
    }
}
