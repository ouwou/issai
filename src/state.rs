//! A volume's current contents: an immutable base index plus the changes made since.
//!
//! The journal only says which records changed. Each changed record is re-read in full and
//! replaces whatever was known about it, so updates are idempotent and order-independent.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, RwLock};

use crate::bits::Bits;
use crate::index::{Batch, Builder, Index, Link, Meta, ROOT_RECORD};

const NONE: u32 = u32::MAX;
const MAX_DEPTH: usize = 1024;
const COMPACT_BATCH: usize = 4096;

/// Everything known about one in-use file record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileState {
    pub meta: Meta,
    /// (parent record, name)
    pub links: Vec<(u32, Vec<u8>)>,
}

impl FileState {
    /// From a batch holding one file and all its extension records.
    pub fn from_batch(batch: Batch) -> Option<Self> {
        let &(record, mut meta) = batch.files.first()?;
        for &(owner, size) in &batch.ext_sizes {
            if owner == record {
                meta.size = size;
            }
        }
        for &(owner, allocated) in &batch.ext_allocated {
            if owner == record {
                meta.allocated = meta.allocated.saturating_add(allocated);
            }
        }
        let mut links = Vec::new();
        for (list, names) in [(&batch.links, &batch.names), (&batch.ext_links, &batch.ext_names)] {
            let mut start = 0;
            for l in list {
                // See `State::hide_root`.
                let name = &names[start..l.name_end as usize];
                if l.record == record && (record, name) != (ROOT_RECORD, b".") {
                    links.push((l.parent, name.to_vec()));
                }
                start = l.name_end as usize;
            }
        }
        Some(Self { meta, links })
    }
}

#[derive(Clone, Copy)]
pub struct Added {
    /// `NONE` once superseded.
    pub record: u32,
    pub parent: u32,
    pub name: u32,
    pub meta: Meta,
    /// Next link of the same record.
    pub next: u32,
}

/// Changes relative to the base index.
#[derive(Default)]
pub struct Overlay {
    /// New metadata for base records whose names did not change.
    pub patches: HashMap<u32, Meta>,
    /// Base entries that may have a patch, to spare the others a lookup.
    pub patched: Bits,
    /// Base entries that no longer exist or were replaced.
    pub dead: Bits,
    pub dead_count: usize,
    pub added: Vec<Added>,
    /// NUL-terminated names, one per item in `added`.
    pub names: Vec<u8>,
    /// First `added` item of each record.
    pub by_record: HashMap<u32, u32>,
    pub superseded: usize,
}

impl Overlay {
    /// Rough measure of how much this slows things down.
    pub fn weight(&self) -> usize {
        self.patches.len() + self.dead_count + self.added.len() - self.superseded
    }

    pub fn name(&self, i: u32) -> &[u8] {
        let rest = &self.names[self.added[i as usize].name as usize..];
        &rest[..rest.iter().position(|&b| b == 0).unwrap_or(rest.len())]
    }

    fn links(&self, record: u32) -> impl Iterator<Item = u32> + '_ {
        let mut at = self.by_record.get(&record).copied().unwrap_or(NONE);
        std::iter::from_fn(move || {
            (at != NONE).then(|| {
                let this = at;
                at = self.added[at as usize].next;
                this
            })
        })
    }

    fn add(&mut self, record: u32, meta: Meta, parent: u32, name: &[u8]) {
        let name_at = self.names.len() as u32;
        self.names.extend_from_slice(name);
        self.names.push(0);
        let i = self.added.len() as u32;
        let next = self.by_record.insert(record, i).unwrap_or(NONE);
        self.added.push(Added { record, parent, name: name_at, meta, next });
    }

    /// Rebuilds lookup state that is not stored on disk.
    pub fn restore(&mut self, base: &Index) {
        for &record in self.patches.keys() {
            base.entries_of(record).for_each(|e| self.patched.set(e));
        }
        self.dead_count = self.dead.iter().count();
        self.by_record.clear();
        self.superseded = 0;
        for i in 0..self.added.len() {
            let record = self.added[i].record;
            if record == NONE {
                self.superseded += 1;
            } else {
                self.added[i].next = self.by_record.insert(record, i as u32).unwrap_or(NONE);
            }
        }
    }

    /// Drops superseded items once they outnumber live ones. Returns whether it did, which
    /// renumbers the others.
    fn tidy(&mut self) -> bool {
        if self.superseded < 4096 || self.superseded * 2 < self.added.len() {
            return false;
        }
        let mut fresh = Overlay::default();
        for i in 0..self.added.len() as u32 {
            let a = self.added[i as usize];
            if a.record != NONE {
                fresh.add(a.record, a.meta, a.parent, self.name(i));
            }
        }
        self.added = fresh.added;
        self.names = fresh.names;
        self.by_record = fresh.by_record;
        self.superseded = 0;
        true
    }
}

/// Stands for all entries: a folder was moved or renamed, and with it what is inside.
pub const EVERYTHING: u32 = u32::MAX;
const LOG_LIMIT: usize = 8192;

/// The latest entries to appear, change or disappear, so that searches can tell whether that
/// matters to them.
#[derive(Default)]
pub struct Log {
    forgotten: u64,
    entries: Vec<u32>,
}

impl Log {
    fn add(&mut self, entry: u32) {
        if self.entries.len() == LOG_LIMIT {
            self.entries.drain(..LOG_LIMIT / 2);
            self.forgotten += LOG_LIMIT as u64 / 2;
        }
        self.entries.push(entry);
    }

    pub fn end(&self) -> u64 {
        self.forgotten + self.entries.len() as u64
    }

    /// `None` if that is no longer known.
    pub fn since(&self, position: u64) -> Option<&[u32]> {
        self.entries.get(position.checked_sub(self.forgotten)? as usize..)
    }
}

/// A volume as seen by searches.
pub struct Shared {
    /// What entry paths are relative to, e.g. `C:`.
    pub prefix: String,
    pub state: RwLock<State>,
    /// Folder totals, while someone looks at them.
    pub space: Mutex<crate::space::Cache>,
    pub history: Mutex<crate::history::History>,
}

impl Shared {
    pub fn new(prefix: String, state: State) -> Arc<Self> {
        Arc::new(Self { prefix, state: RwLock::new(state), space: Mutex::default(), history: Mutex::default() })
    }
}

/// Unlike any before.
fn new_epoch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Relaxed)
}

/// Entries are numbered base first, then overlay.
pub struct State {
    pub base: Index,
    pub overlay: Overlay,
    /// Changes whenever entry numbers stop being valid, and is never that of another state.
    pub epoch: u64,
    pub log: Log,
}

impl State {
    pub fn new(base: Index) -> Self {
        let mut state = Self { base, overlay: Overlay::default(), epoch: new_epoch(), log: Log::default() };
        state.hide_root();
        state
    }

    /// A drive's root folder is listed in itself, as ".", which nobody searches for.
    pub fn hide_root(&mut self) {
        let root = self.base.entry_of(ROOT_RECORD).filter(|&e| self.base.name(e) == b"." && self.is_live(e));
        if let Some(e) = root {
            self.overlay.dead.set(e);
            self.overlay.dead_count += 1;
        }
    }

    pub fn empty() -> Self {
        Self::new(Builder::default().finish())
    }

    pub fn entry_bound(&self) -> u32 {
        (self.base.len() + self.overlay.added.len()) as u32
    }

    pub fn live_count(&self) -> usize {
        self.base.len() - self.overlay.dead_count + self.overlay.added.len() - self.overlay.superseded
    }

    fn added(&self, entry: u32) -> Option<u32> {
        (entry as usize).checked_sub(self.base.len()).map(|i| i as u32)
    }

    pub fn is_live(&self, entry: u32) -> bool {
        match self.added(entry) {
            Some(i) => self.overlay.added[i as usize].record != NONE,
            None => !self.overlay.dead.get(entry) && self.base.has_name(entry),
        }
    }

    pub fn name(&self, entry: u32) -> &[u8] {
        match self.added(entry) {
            Some(i) => self.overlay.name(i),
            None => self.base.name(entry),
        }
    }

    /// Position of an entry's name among the base index's sorted names, if it is one of them.
    pub fn base_ordinal(&self, entry: u32) -> Option<u32> {
        let ordinal = *self.base.name.get(entry as usize)?;
        ((ordinal as usize) < self.base.names.len()).then_some(ordinal)
    }

    pub fn parent(&self, entry: u32) -> u32 {
        match self.added(entry) {
            Some(i) => self.overlay.added[i as usize].parent,
            None => self.base.parent(entry),
        }
    }

    pub fn record_of(&self, entry: u32) -> u32 {
        match self.added(entry) {
            Some(i) => self.overlay.added[i as usize].record,
            None => self.base.record_of(entry),
        }
    }

    pub fn meta(&self, entry: u32) -> Meta {
        match self.added(entry) {
            Some(i) => self.overlay.added[i as usize].meta,
            None if !self.overlay.patched.get(entry) => self.base.meta(entry),
            None => {
                let patch = self.overlay.patches.get(&self.base.record_of(entry));
                patch.copied().unwrap_or_else(|| self.base.meta(entry))
            }
        }
    }

    /// A live entry of `record`.
    pub fn entry_of(&self, record: u32) -> Option<u32> {
        if let Some(&i) = self.overlay.by_record.get(&record) {
            return Some(self.base.len() as u32 + i);
        }
        self.base.entry_of(record).filter(|&e| !self.overlay.dead.get(e))
    }

    /// Path without the drive, as WTF-8, e.g. `\dir\file`. Empty for the root.
    pub fn path(&self, entry: u32) -> Vec<u8> {
        let mut parts = Vec::new();
        let mut at = Some(entry);
        while let Some(e) = at {
            // The depth cap guards against cycles seen mid-update.
            if self.record_of(e) == ROOT_RECORD || parts.len() == MAX_DEPTH {
                break;
            }
            parts.push(self.name(e));
            at = self.entry_of(self.parent(e));
        }
        let mut path = Vec::new();
        for part in parts.iter().rev() {
            path.push(b'\\');
            path.extend_from_slice(part);
        }
        path
    }

    /// Path of the folder an entry is in.
    pub fn folder(&self, entry: u32) -> Vec<u8> {
        self.entry_of(self.parent(entry)).map_or(Vec::new(), |p| self.path(p))
    }

    /// Orders entries by name.
    pub fn compare_names(&self, a: u32, b: u32) -> std::cmp::Ordering {
        crate::fold::compare(self.name(a), self.name(b))
    }

    /// Replaces everything known about `record`; `None` means it no longer exists.
    pub fn apply(&mut self, record: u32, now: Option<FileState>) {
        let base_links: Vec<u32> = self.base.entries_of(record).collect();
        let in_base = base_links.first().is_some_and(|&e| !self.overlay.dead.get(e));
        let in_overlay = self.overlay.by_record.contains_key(&record);

        if let Some(file) = &now
            && (in_base || in_overlay)
        {
            let mut want: Vec<(u32, &[u8])> = file.links.iter().map(|(p, n)| (*p, n.as_slice())).collect();
            want.sort_unstable();
            let mut have: Vec<(u32, &[u8])> = if in_overlay {
                let o = &self.overlay;
                o.links(record).map(|i| (o.added[i as usize].parent, o.name(i))).collect()
            } else {
                let named = base_links.iter().filter(|&&e| self.base.has_name(e));
                named.map(|&e| (self.base.parent(e), self.base.name(e))).collect()
            };
            have.sort_unstable();
            if want == have {
                let first_added = self.base.len() as u32;
                let entries = match in_overlay {
                    true => self.overlay.links(record).map(|i| first_added + i).collect(),
                    false => base_links,
                };
                if self.meta(entries[0]) == file.meta {
                    return;
                }
                entries.iter().for_each(|&e| self.log.add(e));
                if in_overlay {
                    for e in entries {
                        self.overlay.added[(e - first_added) as usize].meta = file.meta;
                    }
                } else if self.base.meta(entries[0]) == file.meta {
                    self.overlay.patches.remove(&record);
                } else {
                    self.overlay.patches.insert(record, file.meta);
                    entries.iter().for_each(|&e| self.overlay.patched.set(e));
                }
                return;
            }
        }

        let first_added = self.base.len() as u32;
        if in_base {
            self.overlay.patches.remove(&record);
            for &e in &base_links {
                self.overlay.dead.set(e);
                self.log.add(e);
            }
            self.overlay.dead_count += base_links.len();
        }
        let links: Vec<u32> = self.overlay.links(record).collect();
        for i in links {
            self.overlay.added[i as usize].record = NONE;
            self.overlay.superseded += 1;
            self.log.add(first_added + i);
        }
        self.overlay.by_record.remove(&record);
        if let Some(file) = now {
            if file.meta.is_dir && (in_base || in_overlay) {
                self.log.add(EVERYTHING);
            }
            for (parent, name) in &file.links {
                self.log.add(first_added + self.overlay.added.len() as u32);
                self.overlay.add(record, file.meta, *parent, name);
            }
        }
        if self.overlay.tidy() {
            self.epoch = new_epoch();
        }
    }

    /// Merges the overlay into a fresh base index.
    pub fn compact(&self) -> Index {
        let mut builder = Builder::new(self.base.cluster);
        let mut batch = Batch::default();
        let mut changed: Vec<u32> = self.overlay.by_record.keys().copied().collect();
        changed.sort_unstable();
        let mut changed = changed.into_iter().peekable();

        let mut emit = |record: u32, entries: &mut dyn Iterator<Item = u32>, meta: Meta| {
            batch.files.push((record, meta));
            for e in entries {
                batch.names.extend_from_slice(self.name(e));
                let name_end = batch.names.len() as u32;
                batch.links.push(Link { record, parent: self.parent(e), name_end });
            }
            if batch.files.len() >= COMPACT_BATCH {
                builder.add(std::mem::take(&mut batch));
            }
        };
        let first_added = self.base.len() as u32;
        let emit_added = |record: u32, emit: &mut dyn FnMut(u32, &mut dyn Iterator<Item = u32>, Meta)| {
            let mut links = self.overlay.links(record).peekable();
            let Some(&first) = links.peek() else { return };
            let meta = self.overlay.added[first as usize].meta;
            emit(record, &mut links.map(|i| first_added + i), meta);
        };
        for (entry, record) in (0..).zip(self.base.records()) {
            while let Some(r) = changed.next_if(|&r| r < record) {
                emit_added(r, &mut emit);
            }
            if changed.next_if_eq(&record).is_some() {
                emit_added(record, &mut emit);
            } else if !self.overlay.dead.get(entry) {
                let mut named = self.base.entries_of(record).filter(|&e| self.base.has_name(e));
                emit(record, &mut named, self.meta(entry));
            }
        }
        for r in changed {
            emit_added(r, &mut emit);
        }
        builder.add(batch);
        builder.finish()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::collections::BTreeMap;

    pub type Model = BTreeMap<u32, FileState>;

    pub struct Rng(pub u64);
    impl Rng {
        pub fn below(&mut self, n: u32) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 20) % n as u64) as u32
        }
    }

    pub fn random_file(rng: &mut Rng) -> FileState {
        let size = if rng.below(10) == 0 { (rng.below(9) as u64 + 1) << 32 } else { rng.below(9999) as u64 };
        let allocated = match rng.below(4) {
            0 => 0,
            1 => rng.below(99) as u64 * 512,
            _ => crate::index::usual_allocation(size, crate::index::CLUSTER),
        };
        let meta = Meta { modified: rng.below(9), size, allocated, is_dir: rng.below(5) == 0 };
        let mut links: Vec<(u32, Vec<u8>)> = (0..1 + rng.below(5) / 3)
            .map(|_| (rng.below(50), format!("Файл{}.txt", rng.below(40)).into_bytes()))
            .collect();
        links.sort();
        links.dedup();
        FileState { meta, links }
    }

    pub fn build(model: &Model) -> Index {
        let mut b = Builder::default();
        let mut batch = Batch::default();
        for (&record, f) in model {
            batch.files.push((record, f.meta));
            for (parent, name) in &f.links {
                batch.names.extend_from_slice(name);
                batch.links.push(Link { record, parent: *parent, name_end: batch.names.len() as u32 });
            }
        }
        b.add(batch);
        b.finish()
    }

    pub fn check(state: &State, model: &Model) {
        let mut got = Model::new();
        let mut live = 0;
        for e in (0..state.entry_bound()).filter(|&e| state.is_live(e)) {
            live += 1;
            let f =
                got.entry(state.record_of(e)).or_insert_with(|| FileState { meta: state.meta(e), links: Vec::new() });
            assert_eq!(f.meta, state.meta(e));
            f.links.push((state.parent(e), state.name(e).to_vec()));
        }
        got.values_mut().for_each(|f| f.links.sort());
        assert_eq!(&got, model);
        assert_eq!(live, state.live_count());
        for r in 0..400 {
            assert_eq!(state.entry_of(r).is_some(), model.contains_key(&r), "record {r}");
        }
    }

    pub fn mutate(state: &mut State, model: &mut Model, rng: &mut Rng, steps: usize) {
        for _ in 0..steps {
            let record = rng.below(300);
            let now = match rng.below(4) {
                0 => None,
                // Metadata-only change.
                1 => model.get(&record).cloned().map(|mut f| {
                    f.meta.size = rng.below(99) as u64;
                    f
                }),
                // Nothing changed.
                2 if model.contains_key(&record) => model.get(&record).cloned(),
                _ => Some(random_file(rng)),
            };
            match &now {
                Some(f) => model.insert(record, f.clone()),
                None => model.remove(&record),
            };
            state.apply(record, now);
        }
    }

    #[test]
    fn matches_a_simple_model_through_updates_and_compaction() {
        for seed in 1..40u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut model: Model = (0..200).map(|_| (rng.below(300), random_file(&mut rng))).collect();
            let mut state = State::new(build(&model));
            check(&state, &model);
            for _ in 0..4 {
                mutate(&mut state, &mut model, &mut rng, 300);
                check(&state, &model);
                if rng.below(2) == 0 {
                    state = State::new(state.compact());
                    check(&state, &model);
                }
            }
        }
    }

    #[test]
    fn tidying_preserves_contents() {
        let mut rng = Rng(77);
        let mut model = Model::new();
        let mut state = State::new(build(&model));
        let epoch = state.epoch;
        mutate(&mut state, &mut model, &mut rng, 30_000);
        assert!(state.overlay.added.len() < 20_000);
        assert_ne!(state.epoch, epoch, "entries were renumbered");
        check(&state, &model);
    }

    #[test]
    fn hides_the_root_folder_itself() {
        let root =
            FileState { meta: Meta { is_dir: true, ..Default::default() }, links: vec![(ROOT_RECORD, b".".to_vec())] };
        let file = FileState { meta: Meta::default(), links: vec![(ROOT_RECORD, b"file".to_vec())] };
        let model = Model::from([(ROOT_RECORD, root.clone()), (100, file.clone())]);
        let mut state = State::new(build(&model));
        let nameless = FileState { links: Vec::new(), ..root };
        for _ in 0..2 {
            assert_eq!(state.live_count(), 1);
            let live: Vec<u32> = (0..state.entry_bound()).filter(|&e| state.is_live(e)).collect();
            assert_eq!((live.len(), state.path(live[0]), state.folder(live[0])), (1, br"\file".to_vec(), Vec::new()));
            // Read again because something in it changed.
            state.apply(ROOT_RECORD, Some(nameless.clone()));
            assert_eq!(state.live_count(), 1);
            state = State::new(state.compact());
        }
        let mut batch = Batch::default();
        batch.files.push((ROOT_RECORD, nameless.meta));
        batch.names.extend_from_slice(b".");
        batch.links.push(Link { record: ROOT_RECORD, parent: ROOT_RECORD, name_end: 1 });
        assert_eq!(FileState::from_batch(batch), Some(nameless));
    }

    #[test]
    fn logs_every_entry_that_differs() {
        for seed in 1..30u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut model: Model = (0..200).map(|_| (rng.below(300), random_file(&mut rng))).collect();
            let mut state = State::new(build(&model));
            let mut seen = 0;
            for _ in 0..40 {
                let bound = state.entry_bound();
                let before: Vec<_> = (0..bound).map(|e| state.is_live(e).then(|| state.meta(e))).collect();
                mutate(&mut state, &mut model, &mut rng, 3);
                let logged = state.log.since(seen).unwrap();
                for e in 0..state.entry_bound() {
                    let now = state.is_live(e).then(|| state.meta(e));
                    let differs = now != before.get(e as usize).copied().flatten();
                    assert!(!differs || logged.contains(&e), "entry {e}");
                }
                seen = state.log.end();
            }
            let (record, file) = model.iter().find(|(_, f)| !f.links.is_empty()).unwrap();
            state.apply(*record, Some(file.clone()));
            assert_eq!(state.log.end(), seen, "nothing changed");
        }
    }

    #[test]
    fn forgets_old_changes() {
        let mut log = Log::default();
        for e in 0..LOG_LIMIT as u32 * 3 + 5 {
            log.add(e);
            assert_eq!(log.since(log.end() - 1), Some(&[e][..]));
            assert_eq!(log.since(log.end()), Some(&[][..]));
        }
        assert!(log.entries.len() <= LOG_LIMIT);
        assert_eq!(log.since(0), None);
    }

    #[test]
    fn moving_a_folder_concerns_everything_in_it() {
        let folder = |parent| FileState {
            meta: Meta { is_dir: true, ..Default::default() },
            links: vec![(parent, b"folder".to_vec())],
        };
        let mut state = State::new(build(&Model::from([(20, folder(5))])));
        state.apply(21, Some(folder(5)));
        assert!(!state.log.since(0).unwrap().contains(&EVERYTHING), "nothing was in it yet");
        for record in [20, 21] {
            let end = state.log.end();
            state.apply(record, Some(folder(6)));
            assert!(state.log.since(end).unwrap().contains(&EVERYTHING));
        }
    }
}
