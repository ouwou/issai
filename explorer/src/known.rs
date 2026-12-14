//! The sizes that are known, and a thread that asks issai's service for the others.

use std::collections::{HashMap, HashSet};
use std::ptr::null;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use issai::pipe::Client;
use windows_sys::Win32::UI::Shell::{SHCNE_UPDATEDIR, SHCNE_UPDATEITEM, SHCNF_PATHW, SHChangeNotify};

/// Sizes older than this are shown, but asked for again.
const FRESH: Duration = Duration::from_secs(4);
/// What nobody looked at for this long is forgotten.
const KEEP: Duration = Duration::from_secs(60);
const MAX_FOLDERS: usize = 24;
/// Whoever waits longer than this does not draw anything.
const QUICK: Duration = Duration::from_millis(200);
/// With more changed sizes than this, Explorer looks at the whole folder again.
const MANY: usize = 500;

type Name = Box<[u16]>;

struct Folder {
    /// `None` until the first answer.
    sizes: Option<HashMap<Name, u64>>,
    asked: Instant,
    /// It is being asked for.
    waiting: bool,
    answered: Instant,
    used: Instant,
    /// What was shown without a size.
    missed: HashSet<Name>,
}

/// Of the time, at most one part in this many is spent waiting, however many folders are asked for,
/// as when what is shown comes from all over a drive.
const PARTS: u32 = 10;

/// How long was waited lately.
struct Waited {
    since: Instant,
    long: Duration,
}

pub struct Known {
    folders: Mutex<Option<HashMap<Name, Folder>>>,
    /// Both for what must be quick and for what may take its time.
    waited: [Mutex<Option<Waited>>; 2],
    answer: Condvar,
    wake: fn(),
}

impl Known {
    pub const fn new(wake: fn()) -> Self {
        Self { folders: Mutex::new(None), waited: [const { Mutex::new(None) }; 2], answer: Condvar::new(), wake }
    }

    fn lock(&self) -> MutexGuard<'_, Option<HashMap<Name, Folder>>> {
        self.folders.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The size of the folder at `path`. Waits for it as long as `patience` after it was first
    /// asked for. If that is not enough, Explorer is told to look again once it is known.
    pub fn size(&self, path: &[u16], patience: Duration) -> Option<u64> {
        let split = path.iter().rposition(|&c| c == b'\\' as u16)?;
        let (parent, name) = (&path[..split], &path[split + 1..]);
        // Only what is on a drive.
        if parent.get(1) != Some(&(b':' as u16)) || name.is_empty() {
            return None;
        }
        let now = Instant::now();
        let mut guard = self.lock();
        let folders = guard.get_or_insert_default();
        if !folders.contains_key(parent) {
            if folders.len() >= MAX_FOLDERS {
                let oldest = folders.iter().min_by_key(|(_, f)| f.used).map(|(p, _)| p.clone());
                oldest.and_then(|p| folders.remove(&p));
            }
            let folder =
                Folder { sizes: None, asked: now, waiting: true, answered: now, used: now, missed: HashSet::new() };
            folders.insert(parent.into(), folder);
            (self.wake)();
        }
        let folder = folders.get_mut(parent)?;
        folder.used = now;
        if let Some(sizes) = &folder.sizes {
            let size = sizes.get(name).copied();
            if !folder.waiting && folder.answered.elapsed() > FRESH {
                (folder.waiting, folder.asked) = (true, now);
                (self.wake)();
            }
            if folder.waiting && size.is_none() {
                folder.missed.insert(name.into());
            }
            return size;
        }
        let until = folder.asked + patience;
        let begun = Instant::now();
        let may = patience.saturating_sub(self.waited(patience, Duration::ZERO));
        loop {
            let left = until.saturating_duration_since(Instant::now()).min(may.saturating_sub(begun.elapsed()));
            let folder = guard.as_mut()?.get_mut(parent)?;
            if let Some(sizes) = &folder.sizes {
                let size = sizes.get(name).copied();
                self.waited(patience, begun.elapsed());
                return size;
            }
            if left.is_zero() {
                folder.missed.insert(name.into());
                self.waited(patience, begun.elapsed());
                return None;
            }
            guard = self.answer.wait_timeout(guard, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Adds to how long was waited lately by those with as much patience, and returns all of it.
    fn waited(&self, patience: Duration, more: Duration) -> Duration {
        let of = &self.waited[(patience > QUICK) as usize];
        let mut waited = of.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let w = waited.get_or_insert(Waited { since: now, long: Duration::ZERO });
        if w.since.elapsed() > patience * PARTS {
            *w = Waited { since: now, long: Duration::ZERO };
        }
        w.long += more;
        w.long
    }

    /// Asks for what is wanted. Run on a thread of its own, whenever `wake` was called. Returns
    /// whether there is anything left to forget later.
    pub fn work(&self, pipe: &str, client: &mut Option<Client>) -> bool {
        loop {
            let next = {
                let mut guard = self.lock();
                let Some(folders) = guard.as_mut() else { return false };
                // What is looked at now comes first.
                let wanted = folders.iter().filter(|(_, f)| f.waiting).max_by_key(|(_, f)| f.used);
                wanted.map(|(p, _)| p.clone())
            };
            let Some(parent) = next else { break };
            let sizes = ask(pipe, client, &parent);
            let changed = self.take(&parent, sizes);
            self.answer.notify_all();
            tell(&parent, &changed);
        }
        let mut guard = self.lock();
        let Some(folders) = guard.as_mut() else { return false };
        folders.retain(|_, f| f.waiting || f.used.elapsed() < KEEP);
        if folders.is_empty() {
            *guard = None;
        }
        guard.is_some()
    }

    /// Which of the sizes on screen are not right any more.
    fn take(&self, parent: &[u16], sizes: HashMap<Name, u64>) -> Vec<Name> {
        let mut guard = self.lock();
        let Some(folder) = guard.as_mut().and_then(|f| f.get_mut(parent)) else { return Vec::new() };
        let mut changed: Vec<Name> = folder.missed.drain().filter(|n| sizes.contains_key(n)).collect();
        if let Some(before) = &folder.sizes {
            changed
                .extend(before.iter().filter(|(n, s)| sizes.get(*n).is_some_and(|now| now != *s)).map(|b| b.0.clone()));
        }
        folder.sizes = Some(sizes);
        (folder.waiting, folder.answered) = (false, Instant::now());
        changed
    }
}

fn ask(pipe: &str, client: &mut Option<Client>, parent: &[u16]) -> HashMap<Name, u64> {
    let path = String::from_utf16_lossy(parent) + "\\";
    // Once more after connecting again, in case the service was restarted.
    for _ in 0..2 {
        if client.is_none() {
            *client = Client::connect(pipe).ok();
        }
        let Some(c) = client else { break };
        match c.folders(&path) {
            Ok(all) => {
                let name = |n: &[u8]| String::from_utf8_lossy(n).encode_utf16().collect();
                return all.iter().map(|(n, sum)| (name(n), sum.size)).collect();
            }
            Err(_) => *client = None,
        }
    }
    HashMap::new()
}

/// Has Explorer look at these again.
fn tell(parent: &[u16], names: &[Name]) {
    let notify = |event: u32, path: &[&[u16]]| {
        let path: Vec<u16> = path.concat().into_iter().chain([0]).collect();
        unsafe { SHChangeNotify(event as i32, SHCNF_PATHW, path.as_ptr().cast(), null()) };
    };
    if names.len() > MANY {
        return notify(SHCNE_UPDATEDIR, &[parent, &[b'\\' as u16]]);
    }
    for name in names {
        notify(SHCNE_UPDATEITEM, &[parent, &[b'\\' as u16], name]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    /// As if the service had said so.
    fn answer(known: &Known, parent: &str, sizes: &[(&str, u64)]) -> Vec<String> {
        let sizes = sizes.iter().map(|(n, s)| (path(n).into(), *s)).collect();
        let changed = known.take(&path(parent), sizes);
        known.answer.notify_all();
        let mut changed: Vec<String> = changed.iter().map(|n| String::from_utf16_lossy(n)).collect();
        changed.sort();
        changed
    }

    #[test]
    fn remembers_what_was_shown_without_a_size() {
        let known = Known::new(|| ());
        let now = Duration::ZERO;
        assert_eq!(known.size(&path(r"C:\a\one"), now), None);
        assert_eq!(known.size(&path(r"C:\a\gone"), now), None);
        assert_eq!(answer(&known, r"C:\a", &[("one", 1), ("two", 2)]), ["one"]);
        assert_eq!(known.size(&path(r"C:\a\one"), now), Some(1));
        assert_eq!(known.size(&path(r"C:\a\two"), now), Some(2));
        // Only what is different has to be drawn again.
        assert_eq!(answer(&known, r"C:\a", &[("one", 1), ("two", 3)]), ["two"]);
        assert_eq!(known.size(&path(r"C:\a\two"), now), Some(3));
        // Not on a drive.
        for other in [r"\\server\share\x", "x", r"C:\"] {
            assert_eq!(known.size(&path(other), now), None, "{other}");
        }
    }

    #[test]
    fn waits_for_an_answer() {
        static KNOWN: Known = Known::new(|| ());
        let asked = std::thread::spawn(|| KNOWN.size(&path(r"C:\a\one"), Duration::from_secs(20)));
        while KNOWN.lock().is_none() {
            std::thread::yield_now();
        }
        answer(&KNOWN, r"C:\a", &[("one", 1)]);
        assert_eq!(asked.join().unwrap(), Some(1));
    }

    #[test]
    fn never_waits_long_for_many_folders() {
        let known = Known::new(|| ());
        let patience = Duration::from_millis(50);
        let start = Instant::now();
        for i in 0..100 {
            assert_eq!(known.size(&path(&format!(r"C:\{i}\x")), patience), None);
        }
        // Each by itself would be five seconds.
        assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
        assert_eq!(known.lock().as_ref().unwrap().len(), MAX_FOLDERS);
    }
}
