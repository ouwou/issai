//! A volume's current contents: an immutable base index plus the changes made since.
//!
//! The journal only says which records changed. Each changed record is re-read in full and
//! replaces whatever was known about it, so updates are idempotent and order-independent.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, RwLock};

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
        let mut links = Vec::new();
        for (list, names) in [(&batch.links, &batch.names), (&batch.ext_links, &batch.ext_names)] {
            let mut start = 0;
            for l in list {
                if l.record == record {
                    links.push((l.parent, names[start..l.name_end as usize].to_vec()));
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
        self.patches.len() + self.dead_count + self.added.len()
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

    /// Drops superseded items once they outnumber live ones.
    fn tidy(&mut self) {
        if self.superseded < 4096 || self.superseded * 2 < self.added.len() {
            return;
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
    }
}

/// A volume as seen by searches.
pub struct Shared {
    /// What entry paths are relative to, e.g. `C:`.
    pub prefix: String,
    pub state: RwLock<State>,
    /// Changes whenever entry numbers stop being valid.
    pub epoch: AtomicU64,
    /// Changes whenever anything does.
    pub changes: AtomicU64,
}

impl Shared {
    pub fn new(prefix: String, state: State) -> Arc<Self> {
        Arc::new(Self { prefix, state: RwLock::new(state), epoch: AtomicU64::new(0), changes: AtomicU64::new(0) })
    }
}

/// Entries are numbered base first, then overlay.
pub struct State {
    pub base: Index,
    pub overlay: Overlay,
}

impl State {
    pub fn new(base: Index) -> Self {
        Self { base, overlay: Overlay::default() }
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
                if in_overlay {
                    let links: Vec<u32> = self.overlay.links(record).collect();
                    for i in links {
                        self.overlay.added[i as usize].meta = file.meta;
                    }
                } else if self.base.meta(base_links[0]) == file.meta {
                    self.overlay.patches.remove(&record);
                } else {
                    self.overlay.patches.insert(record, file.meta);
                    base_links.iter().for_each(|&e| self.overlay.patched.set(e));
                }
                return;
            }
        }

        if in_base {
            self.overlay.patches.remove(&record);
            for &e in &base_links {
                self.overlay.dead.set(e);
            }
            self.overlay.dead_count += base_links.len();
        }
        let links: Vec<u32> = self.overlay.links(record).collect();
        for i in links {
            self.overlay.added[i as usize].record = NONE;
            self.overlay.superseded += 1;
        }
        self.overlay.by_record.remove(&record);
        if let Some(file) = now {
            for (parent, name) in &file.links {
                self.overlay.add(record, file.meta, *parent, name);
            }
        }
        self.overlay.tidy();
    }

    /// Merges the overlay into a fresh base index.
    pub fn compact(&self) -> Index {
        let mut builder = Builder::default();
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
        let meta = Meta { modified: rng.below(9), size, is_dir: rng.below(5) == 0 };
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
        mutate(&mut state, &mut model, &mut rng, 30_000);
        assert!(state.overlay.added.len() < 20_000);
        check(&state, &model);
    }
}
