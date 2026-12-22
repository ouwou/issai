//! Keeps every mounted NTFS volume indexed and up to date.
//!
//! Volume handles are only held briefly, because an open handle makes dismounting or ejecting a
//! drive fail. So one thread polls all journals instead of blocking on each.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

use crate::appdata;
use crate::history::{self, History};
use crate::journal;
use crate::policy::{self, Mode, Plan, Settings};
use crate::scan;
use crate::state::{FileState, Shared, State};
use crate::store::{Lock, Position, Store};
use crate::volume::{self, Drive, Kind, Volume};

const POLL: Duration = Duration::from_secs(1);
/// How often to re-list drives even when no drive letter came or went.
const RELIST: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(30);
const SAVE_RETRY: Duration = Duration::from_secs(600);
const MAX_FAILURES: u32 = 5;
/// Folder timestamps are re-read this long after a change in the folder.
const SETTLE: Duration = Duration::from_secs(5);
/// Save the delta after this fraction of the journal has gone by, well before it can wrap.
const SAVE_FRACTION: i64 = 2;
const COMPACT_MIN: usize = 200_000;
const COMPACT_FRACTION: usize = 10;

pub struct Live {
    pub letter: char,
    device: String,
    serial: u64,
    journal: u64,
    mode: Mode,
    plan: Plan,
    /// Where the index is saved, if it is.
    store: Option<Store>,
    pub shared: Arc<Shared>,
    generation: AtomicU64,
    usn: AtomicI64,
    saved_usn: AtomicI64,
    /// Largest size of the journal, as last read.
    journal_size: AtomicI64,
    /// Locked for the whole of any update, so that nothing changes between reading the state
    /// and replacing it.
    updating: Mutex<Updating>,
    /// How this index came to be, for status output.
    pub origin: String,
}

impl Live {
    fn set_position(&mut self, p: Position) {
        self.journal = p.journal;
        self.usn = AtomicI64::new(p.usn);
        self.saved_usn = AtomicI64::new(p.usn);
    }

    /// With what is known to have happened on the drive before.
    fn share(&mut self, state: State) {
        let file = self.store.as_ref().map(|s| s.history_path(self.serial));
        self.shared = Shared::new(format!("{}:", self.letter), state);
        *self.shared.history.lock().unwrap() = History::open(file, history::now());
    }

    /// The index and this have to be saved together, see there.
    fn save_history(&self) -> io::Result<()> {
        self.shared.history.lock().unwrap().save(history::now())
    }

    /// How the index is kept, for people.
    fn kept(&self) -> String {
        match (&self.store, self.plan.reason.as_str()) {
            (Some(_), "") => "saved on itself".into(),
            (Some(_), why) => format!("saved on itself, kept in RAM ({why})"),
            (None, "") => "RAM only".into(),
            (None, why) => format!("RAM only ({why})"),
        }
    }
}

#[derive(Default)]
struct Updating {
    consecutive_failures: u32,
    /// Folders whose timestamps have yet to settle, and since when.
    unsettled: BTreeSet<u32>,
    since: Option<Instant>,
    /// After a failure to save.
    no_saving_until: Option<Instant>,
}

enum Poll {
    Fine,
    Gone,
    Rescan,
}

/// The folder for settings and for the index of the volume it is on.
struct Home {
    dir: PathBuf,
    letter: char,
    _lock: Lock,
}

pub struct Engine {
    home: Option<Home>,
    volumes: RwLock<Vec<Arc<Live>>>,
    finishing: Mutex<()>,
    stop: AtomicBool,
    pub log: Box<dyn Fn(&str) + Send + Sync>,
    /// Letters being loaded or scanned right now.
    busy: Mutex<HashSet<char>>,
    retry_after: Mutex<HashMap<char, (String, Instant)>>,
    /// Why drives are not indexed.
    notes: Mutex<BTreeMap<char, String>>,
    only: Option<Vec<char>>,
    /// The thread that polls the journals.
    watcher: OnceLock<Thread>,
    rounds: Mutex<Rounds>,
    round_done: Condvar,
}

/// How often all journals were polled.
#[derive(Default)]
struct Rounds {
    started: u64,
    finished: u64,
}

pub struct Running {
    pub engine: Arc<Engine>,
    watcher: Option<JoinHandle<()>>,
}

impl Home {
    fn open(dir: &Path) -> io::Result<Self> {
        let letter = dir.to_str().and_then(|s| s.chars().next()).filter(char::is_ascii_alphabetic);
        let letter = letter.ok_or_else(|| io::Error::other("the index folder must be on a drive"))?;
        Ok(Self { dir: dir.into(), letter: letter.to_ascii_uppercase(), _lock: Store::lock(dir)? })
    }
}

impl Engine {
    /// Without a `home`, nothing is written to disk. `only` limits which drives are indexed.
    pub fn start(
        home: Option<&Path>,
        only: Option<Vec<char>>,
        log: impl Fn(&str) + Send + Sync + 'static,
    ) -> io::Result<Running> {
        let home = home.map(Home::open).transpose()?;
        if let Some(h) = &home {
            // Earlier versions kept the indexes of all drives in one place.
            let serial = Volume::open(h.letter)?.info.serial;
            let removed = Store::new(h.dir.clone(), true).remove_foreign(serial)?;
            if removed > 0 {
                log(&format!("deleted {removed} index files of other drives from {}", h.dir.display()));
            }
        }
        let engine = Arc::new(Engine {
            home,
            volumes: RwLock::default(),
            finishing: Mutex::default(),
            stop: AtomicBool::new(false),
            log: Box::new(log),
            busy: Mutex::default(),
            retry_after: Mutex::default(),
            notes: Mutex::default(),
            only,
            watcher: OnceLock::new(),
            rounds: Mutex::default(),
            round_done: Condvar::new(),
        });
        let e = engine.clone();
        let watcher = std::thread::spawn(move || e.watch());
        let _ = engine.watcher.set(watcher.thread().clone());
        Ok(Running { engine, watcher: Some(watcher) })
    }

    fn wake(&self) {
        if let Some(watcher) = self.watcher.get() {
            watcher.unpark();
        }
    }

    /// Polls the journals now rather than when next due. Does not wait longer than `limit`,
    /// because a disk may have to spin up first.
    pub fn poll_now(&self, limit: Duration) {
        let rounds = self.rounds.lock().unwrap();
        // One that is under way may be past a drive that has changed since.
        let next = rounds.started + 1;
        self.wake();
        drop(self.round_done.wait_timeout_while(rounds, limit, |r| r.finished < next));
    }

    pub fn volumes(&self) -> Vec<Arc<Live>> {
        self.volumes.read().unwrap().clone()
    }

    pub fn is_busy(&self) -> bool {
        !self.busy.lock().unwrap().is_empty()
    }

    /// The drives being indexed for the first time, e.g. `C: D:`.
    pub fn indexing(&self) -> String {
        let busy = self.busy.lock().unwrap().clone();
        let known: Vec<char> = self.volumes().iter().map(|v| v.letter).collect();
        // Those that could not be indexed are tried again and again, which is not worth mentioning.
        let notes = self.notes.lock().unwrap();
        let mut letters: Vec<char> =
            busy.into_iter().filter(|l| !known.contains(l) && !notes.contains_key(l)).collect();
        letters.sort_unstable();
        letters.iter().map(|l| format!("{l}:")).collect::<Vec<_>>().join(" ")
    }

    /// One line per volume, for people.
    pub fn status(&self) -> String {
        let mut out = String::new();
        for v in self.volumes() {
            let s = v.shared.state.read().unwrap();
            let o = &s.overlay;
            out += &format!(
                "{}: {} entries, {}; {}; since then {} new, {} gone, {} updated\n",
                v.letter,
                s.live_count(),
                v.kept(),
                v.origin,
                o.added.len() - o.superseded,
                o.dead_count,
                o.patches.len(),
            );
        }
        for (letter, why) in self.notes.lock().unwrap().iter() {
            out += &format!("{letter}: not indexed: {why}\n");
        }
        for letter in self.busy.lock().unwrap().iter() {
            out += &format!("{letter}: being indexed\n");
        }
        out
    }

    fn watch(self: &Arc<Self>) {
        let mut mask = 0;
        let mut listed = Instant::now();
        while !self.stop.load(Relaxed) {
            self.rounds.lock().unwrap().started += 1;
            let now_mask = volume::letter_mask();
            if now_mask != mask || listed.elapsed() >= RELIST {
                mask = now_mask;
                listed = Instant::now();
                self.relist();
            }
            let mut relist = false;
            for live in self.volumes() {
                relist |= self.service(&live);
                crate::space::expire(&live.shared);
            }
            if relist {
                self.relist();
            }
            {
                let mut rounds = self.rounds.lock().unwrap();
                rounds.finished = rounds.started;
                self.round_done.notify_all();
            }
            std::thread::park_timeout(POLL);
        }
    }

    /// Matches the set of indexed volumes to the mounted drives.
    fn relist(self: &Arc<Self>) {
        let mut drives = volume::drives();
        drives.retain(|d| d.kind == Kind::Ntfs);
        if let Some(only) = &self.only {
            drives.retain(|d| only.contains(&d.letter));
        }
        let settings = match self.settings() {
            Ok(s) => s,
            Err(e) => {
                // Keep going as before rather than guess.
                (self.log)(&format!("cannot read settings: {e}"));
                return;
            }
        };
        let letters: Vec<char> = drives.iter().map(|d| d.letter).collect();
        self.notes.lock().unwrap().retain(|l, _| letters.contains(l));
        self.volumes.write().unwrap().retain(|v| {
            let changed = settings.get(v.serial) != v.mode;
            if changed {
                (self.log)(&format!("{}: settings changed", v.letter));
            }
            let mounted = drives.iter().any(|d| d.letter == v.letter && d.device == v.device);
            if !mounted {
                (self.log)(&format!("{}: unmounted, dropped from search", v.letter));
            }
            mounted && !changed
        });
        let known: Vec<char> = self.volumes().iter().map(|v| v.letter).collect();
        for d in drives {
            let mut busy = self.busy.lock().unwrap();
            if known.contains(&d.letter) || busy.contains(&d.letter) {
                continue;
            }
            if let Some((device, at)) = self.retry_after.lock().unwrap().get(&d.letter)
                && *device == d.device
                && Instant::now() < *at
            {
                continue;
            }
            busy.insert(d.letter);
            drop(busy);
            let engine = self.clone();
            std::thread::spawn(move || engine.bring_up(d));
        }
    }

    fn settings(&self) -> io::Result<Settings> {
        self.home.as_ref().map_or(Ok(Settings::default()), |h| Settings::load(&h.dir))
    }

    /// Records why a drive is not indexed, and when to look again.
    fn set_aside(&self, d: &Drive, why: String, wait: Duration) {
        let at = Instant::now() + wait;
        self.retry_after.lock().unwrap().insert(d.letter, (d.device.clone(), at));
        if self.notes.lock().unwrap().insert(d.letter, why.clone()).as_ref() != Some(&why) {
            (self.log)(&format!("{}: not indexed: {why}", d.letter));
        }
    }

    fn bring_up(&self, d: Drive) {
        match self.open_volume(&d) {
            Ok(Some(live)) => {
                let mut volumes = self.volumes.write().unwrap();
                if volumes.iter().any(|v| v.serial == live.serial) {
                    self.set_aside(&d, "same volume as another letter".into(), RETRY * 20);
                } else {
                    (self.log)(&format!("{}: ready, {}, {}", live.letter, live.kept(), live.origin));
                    self.notes.lock().unwrap().remove(&d.letter);
                    volumes.push(Arc::new(live));
                    volumes.sort_by_key(|v| v.letter);
                    drop(volumes);
                    // Not after every failure, as those are tried again and again.
                    trim_working_set();
                }
            }
            Ok(None) => self.set_aside(&d, "your setting".into(), RETRY),
            Err(e) => self.set_aside(&d, e.to_string(), RETRY),
        }
        self.busy.lock().unwrap().remove(&d.letter);
    }

    /// `None` if the user does not want the volume indexed.
    fn open_volume(&self, d: &Drive) -> io::Result<Option<Live>> {
        let start = Instant::now();
        let vol = Volume::open(d.letter)?;
        let serial = vol.info.serial;
        let mode = self.settings()?.get(serial);
        if mode == Mode::Skip {
            self.forget(d.letter, serial);
            return Ok(None);
        }
        let mut plan = policy::plan(d, &vol, mode);
        drop(vol);
        if mode == Mode::Ram {
            self.forget(d.letter, serial);
        }
        let mut store = None;
        if plan.save {
            match self.store_for(d.letter, plan.map) {
                Ok(s) => store = s,
                Err(e) => plan.reason = format!("cannot save: {e}"),
            }
        }
        let mut live = Live {
            letter: d.letter,
            device: d.device.clone(),
            serial,
            journal: 0,
            mode,
            plan,
            store,
            shared: Shared::new(format!("{}:", d.letter), State::empty()),
            generation: AtomicU64::new(0),
            usn: AtomicI64::new(0),
            saved_usn: AtomicI64::new(0),
            journal_size: AtomicI64::new(0),
            updating: Mutex::default(),
            origin: String::new(),
        };
        let why = match self.resume(&mut live)? {
            Ok(replayed) => {
                let secs = start.elapsed().as_secs_f64();
                live.origin = format!("resumed in {secs:.2} s, {replayed} records replayed");
                return Ok(Some(live));
            }
            Err(why) => why,
        };

        // Release the handle regularly, unless the volume cannot be dismounted anyway.
        let gentle = d.letter != crate::admin::system_letter();
        let scanned = scan::scan(d.letter, gentle, &self.finishing)?;
        if scanned.serial != serial {
            return Err(io::Error::other("a different volume was mounted meanwhile"));
        }
        let position = scanned.position;
        // Without a journal a saved index could never be brought up to date.
        if position.is_none() && live.store.take().is_some() {
            live.plan.reason = "no change journal".into();
        }
        let mut state = None;
        if let (Some(store), Some(position)) = (&live.store, position) {
            match store.save_base(serial, &scanned.index, position) {
                Ok(saved) => {
                    store.remove_old(serial, saved.generation);
                    live.generation = AtomicU64::new(saved.generation);
                    state = Some(saved.state);
                }
                // Being unable to save is no reason not to search.
                Err(e) => {
                    live.plan.reason = format!("cannot save: {e}");
                    live.store = None;
                }
            }
        }
        let state = state.unwrap_or_else(|| State::new(scanned.index));
        live.share(state);
        live.set_position(position.unwrap_or(Position { journal: 0, usn: 0 }));
        let vol = Volume::open(d.letter)?;
        self.refresh(&live, &vol, &scanned.torn, scan::read_file, |_| None)?;
        drop(vol);
        let replayed = self.catch_up_new(&live)?;
        let secs = start.elapsed().as_secs_f64();
        live.origin = format!("scanned in {secs:.2} s, {replayed} records replayed{why}");
        Ok(Some(live))
    }

    /// Where a drive's index belongs: always on that drive.
    fn store_for(&self, letter: char, map: bool) -> io::Result<Option<Store>> {
        let Some(home) = &self.home else { return Ok(None) };
        let dir = if letter == home.letter { home.dir.clone() } else { appdata::drive_dir(letter)? };
        Ok(Some(Store::new(dir, map)))
    }

    /// Deletes what earlier settings may have left on the drive.
    fn forget(&self, letter: char, serial: u64) {
        let Some(home) = &self.home else { return };
        if letter == home.letter {
            Store::new(home.dir.clone(), false).remove(serial);
        } else if let Err(e) = appdata::remove_drive_dir(letter) {
            (self.log)(&format!("{letter}: cannot delete its saved index: {e}"));
        }
    }

    /// Continues from a saved index. Outer error: the volume cannot be used. Inner error: why
    /// there is nothing to continue from, for display.
    fn resume(&self, live: &mut Live) -> io::Result<Result<usize, String>> {
        let Some(store) = &live.store else { return Ok(Err(String::new())) };
        let lost = || Ok(Err(" (journal no longer reaches back far enough)".into()));
        let Some(loaded) = store.load(live.serial) else { return Ok(Err(" (no saved index)".into())) };
        let vol = Volume::open(live.letter)?;
        let Ok(j) = journal::query(&vol) else { return Ok(Err(" (no change journal)".into())) };
        drop(vol);
        if loaded.position.journal != j.id {
            return Ok(Err(" (journal was recreated)".into()));
        }
        if loaded.position.usn < j.first {
            return lost();
        }
        live.share(loaded.state);
        live.generation = AtomicU64::new(loaded.generation);
        live.set_position(loaded.position);
        match self.catch_up_new(live) {
            Ok(replayed) => Ok(Ok(replayed)),
            Err(e) if journal::is_lost(&e) => lost(),
            Err(e) => Err(e),
        }
    }

    /// Applies all journal entries so far. Returns how many records were re-read.
    fn catch_up(&self, live: &Live, unsettled: &mut BTreeSet<u32>) -> io::Result<usize> {
        let mut total = 0;
        if live.journal == 0 {
            return Ok(0);
        }
        loop {
            let vol = Volume::open(live.letter)?;
            let j = journal::query(&vol)?;
            live.journal_size.store(j.max_size as i64, Relaxed);
            let usn = live.usn.load(Relaxed);
            if vol.info.serial != live.serial || j.id != live.journal || usn < j.first {
                return Err(io::Error::from_raw_os_error(
                    windows_sys::Win32::Foundation::ERROR_JOURNAL_ENTRY_DELETED as i32,
                ));
            }
            if usn >= j.next {
                return Ok(total);
            }
            let changes = journal::read(&vol, j.id, usn)?;
            let records: Vec<u32> = changes.records.keys().copied().collect();
            let time = |record| changes.records.get(&record).copied().filter(|&t| t > 0);
            self.refresh(live, &vol, &records, scan::read_file, time)?;
            unsettled.extend(changes.parents);
            total += records.len();
            live.usn.store(changes.next, Relaxed);
            if changes.next <= usn || self.stop.load(Relaxed) {
                return Ok(total);
            }
        }
    }

    /// The first `catch_up` of a volume.
    fn catch_up_new(&self, live: &Live) -> io::Result<usize> {
        let mut updating = live.updating.lock().unwrap();
        updating.since = Some(Instant::now());
        self.catch_up(live, &mut updating.unsettled)
    }

    /// Re-reads records without holding the lock, then applies them all at once. Those with a time
    /// go into the history.
    fn refresh(
        &self,
        live: &Live,
        vol: &Volume,
        records: &[u32],
        read: fn(&Volume, u32) -> io::Result<Option<FileState>>,
        time: impl Fn(u32) -> Option<u32>,
    ) -> io::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let fresh = records.iter().map(|&r| Ok((r, read(vol, r)?))).collect::<io::Result<Vec<_>>>()?;
        let mut state = live.shared.state.write().unwrap();
        let before = history::before(&state, &fresh, time);
        crate::space::apply(&live.shared, &mut state, fresh);
        if !before.is_empty() {
            live.shared.history.lock().unwrap().record(&state, before);
        }
        Ok(())
    }

    fn settle(&self, live: &Live, updating: &mut Updating) -> io::Result<()> {
        if updating.unsettled.is_empty() {
            updating.since = None;
        } else if updating.since.get_or_insert_with(Instant::now).elapsed() >= SETTLE {
            let folders: Vec<u32> = std::mem::take(&mut updating.unsettled).into_iter().collect();
            updating.since = None;
            let vol = Volume::open(live.letter)?;
            if vol.info.serial == live.serial {
                self.refresh(live, &vol, &folders, scan::read_settled, |_| None)?;
            }
        }
        Ok(())
    }

    /// Returns true when the drive list needs another look.
    fn service(&self, live: &Arc<Live>) -> bool {
        let updating = &mut *live.updating.lock().unwrap();
        let caught_up = self.catch_up(live, &mut updating.unsettled);
        let outcome = match caught_up.and_then(|_| self.settle(live, updating)) {
            Ok(()) => {
                updating.consecutive_failures = 0;
                Poll::Fine
            }
            Err(e) if journal::is_lost(&e) => {
                // Nothing can be replayed from the journal any more, so this counts nothing twice.
                let _ = live.save_history();
                Poll::Rescan
            }
            Err(e) => {
                updating.consecutive_failures += 1;
                let still_there = volume::drive(live.letter).is_some_and(|d| d.device == live.device);
                if !still_there {
                    Poll::Gone
                } else if updating.consecutive_failures >= MAX_FAILURES {
                    (self.log)(&format!("{}: {e}", live.letter));
                    Poll::Rescan
                } else {
                    Poll::Fine
                }
            }
        };
        match outcome {
            Poll::Fine => {
                if updating.no_saving_until.is_none_or(|t| Instant::now() >= t) {
                    let outcome = self.maintain(live, false);
                    updating.no_saving_until = outcome.as_ref().err().map(|_| Instant::now() + SAVE_RETRY);
                    if let Err(e) = outcome {
                        (self.log)(&format!("{}: cannot save: {e}", live.letter));
                    }
                }
                false
            }
            Poll::Gone | Poll::Rescan => {
                let gone = matches!(outcome, Poll::Gone);
                let what = if gone { "unmounted, dropped from search" } else { "journal lost, rescanning" };
                (self.log)(&format!("{}: {what}", live.letter));
                self.volumes.write().unwrap().retain(|v| !Arc::ptr_eq(v, live));
                true
            }
        }
    }

    /// Saves or compacts when due. `force` saves regardless.
    fn maintain(&self, live: &Live, force: bool) -> io::Result<()> {
        let (weight, size) = {
            let s = live.shared.state.read().unwrap();
            (s.overlay.weight(), s.base.len())
        };
        if weight > COMPACT_MIN.max(size / COMPACT_FRACTION) {
            return self.compact_locked(live);
        }
        let Some(store) = &live.store else { return Ok(()) };
        let (usn, saved) = (live.usn.load(Relaxed), live.saved_usn.load(Relaxed));
        let journal_size = live.journal_size.load(Relaxed).max(1 << 20);
        let due = if force { usn != saved } else { usn - saved > journal_size / SAVE_FRACTION };
        if due {
            let position = Position { journal: live.journal, usn };
            let generation = live.generation.load(Relaxed);
            store.save_delta(live.serial, generation, &live.shared.state.read().unwrap().overlay, position)?;
            live.saved_usn.store(usn, Relaxed);
            live.save_history()?;
        }
        Ok(())
    }

    pub fn compact(&self, live: &Live) -> io::Result<()> {
        let _updating = live.updating.lock().unwrap();
        self.compact_locked(live)
    }

    fn compact_locked(&self, live: &Live) -> io::Result<()> {
        let _one_at_a_time = self.finishing.lock().unwrap();
        let usn = live.usn.load(Relaxed);
        let index = live.shared.state.read().unwrap().compact();
        let position = Position { journal: live.journal, usn };
        match &live.store {
            Some(store) => {
                let saved = store.save_base(live.serial, &index, position)?;
                drop(index);
                live.generation.store(saved.generation, Relaxed);
                live.saved_usn.store(usn, Relaxed);
                *live.shared.state.write().unwrap() = saved.state;
                store.remove_old(live.serial, saved.generation);
                live.save_history()?;
            }
            None => *live.shared.state.write().unwrap() = State::new(index),
        }
        trim_working_set();
        Ok(())
    }
}

/// Hands memory back after a burst of work. Pages in active use come straight back.
pub fn trim_working_set() {
    use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe { K32EmptyWorkingSet(GetCurrentProcess()) };
}

impl Running {
    /// Waits for every volume to be indexed.
    pub fn wait_ready(&self) {
        // The watcher needs a moment to list the drives first.
        std::thread::sleep(Duration::from_millis(300));
        while self.engine.is_busy() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until changes made before this call are searchable.
    pub fn sync(&self, letter: char) -> io::Result<()> {
        let target = journal::query(&Volume::open(letter)?)?.next;
        let deadline = Instant::now() + Duration::from_secs(30);
        self.engine.wake();
        loop {
            let live = self.engine.volumes().into_iter().find(|v| v.letter == letter);
            if live.is_some_and(|v| v.usn.load(Relaxed) >= target) {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(io::Error::other("timed out waiting for journal updates"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `save` false abandons unsaved changes, as a crash would.
    pub fn stop(mut self, save: bool) {
        self.shut_down(save);
    }

    fn shut_down(&mut self, save: bool) {
        let Some(watcher) = self.watcher.take() else { return };
        self.engine.stop.store(true, Relaxed);
        self.engine.wake();
        let _ = watcher.join();
        // Background threads hold the engine, and with it the lock on the index folder.
        while Arc::strong_count(&self.engine) > 1 {
            std::thread::sleep(Duration::from_millis(20));
        }
        if save {
            for live in self.engine.volumes() {
                if let Err(e) = self.engine.maintain(&live, true) {
                    (self.engine.log)(&format!("{}: cannot save: {e}", live.letter));
                }
            }
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.shut_down(true);
    }
}
