//! How much room folders take: totals over each folder's whole contents, worked out from the
//! index when someone asks, and kept only while they keep asking.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bits::{Bits, Ranked};
use crate::fold;
use crate::index::{FIRST_OF_NAME, Meta, ROOT_RECORD};
use crate::query::Query;
use crate::search::{View, search};
use crate::state::{FileState, Shared, State};

const NONE: u32 = u32::MAX;
/// Totals nobody asked for in this long are let go.
const KEEP: Duration = Duration::from_secs(120);
/// So few names are looked up one by one.
const FEW: usize = if cfg!(test) { 3 } else { 8 };
const MAX_DEPTH: usize = 1024;
const MAX_EXTENSION: usize = 16;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Sum {
    pub size: u64,
    pub allocated: u64,
    pub files: u32,
    pub folders: u32,
}

impl Sum {
    fn file(meta: Meta) -> Self {
        Self { size: meta.size, allocated: meta.allocated, files: 1, folders: 0 }
    }

    pub fn add(&mut self, other: &Sum) {
        self.size = self.size.saturating_add(other.size);
        self.allocated = self.allocated.saturating_add(other.allocated);
        self.files = self.files.saturating_add(other.files);
        self.folders = self.folders.saturating_add(other.folders);
    }

    /// What is left of `self` without `other`, which must be part of it.
    pub fn without(&self, other: &Sum) -> Sum {
        Sum {
            size: self.size.saturating_sub(other.size),
            allocated: self.allocated.saturating_sub(other.allocated),
            files: self.files.saturating_sub(other.files),
            folders: self.folders.saturating_sub(other.folders),
        }
    }
}

/// Which size to rank by.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Measure {
    /// What things take on disk, which is what deleting them frees.
    #[default]
    Allocated = 0,
    Size = 1,
}

impl Measure {
    pub fn of(self, sum: &Sum) -> u64 {
        match self {
            Measure::Allocated => sum.allocated,
            Measure::Size => sum.size,
        }
    }
}

/// Totals of every folder of one volume. Adding them up takes a while, so changes to the index are
/// applied to them as well.
pub struct Totals {
    epoch: u64,
    seen: u64,
    /// Folder records, ranked to give each a slot.
    folders: Ranked,
    /// Slots of folders that came later, and of those that something is said to be in although
    /// they are not there.
    later: HashMap<u32, u32>,
    /// Slot of each folder's parent, `NONE` for the root and for folders cut off from it.
    parent: Vec<u32>,
    /// Everything inside each folder, at any depth.
    sums: Vec<Sum>,
    /// Some folders are inside each other, which only adding everything up again can cope with.
    tangled: bool,
}

/// What is kept with each volume.
#[derive(Default)]
pub struct Cache {
    totals: Option<Arc<Totals>>,
    used: Option<Instant>,
}

/// Lets go of totals nobody has asked for in a while.
pub fn expire(volume: &Shared) {
    let mut cache = volume.space.lock().unwrap();
    if cache.used.is_some_and(|u| u.elapsed() >= KEEP) {
        *cache = Cache::default();
    }
}

/// The volume's totals, worked out if they are missing or out of date.
fn totals(volume: &Shared, state: &State) -> Arc<Totals> {
    // Held while building, so that two people asking at once build them once.
    let mut cache = volume.space.lock().unwrap();
    cache.used = Some(Instant::now());
    if let Some(t) = cache.totals.as_ref().filter(|t| t.is_of(state)) {
        return t.clone();
    }
    // The old ones go first, so that both are never held at once.
    cache.totals = None;
    let fresh = Arc::new(Totals::build(state));
    cache.totals = Some(fresh.clone());
    fresh
}

/// Changes the index, and its totals along with it while someone uses those.
pub fn apply(volume: &Shared, state: &mut State, changes: Vec<(u32, Option<FileState>)>) {
    let mut cache = volume.space.lock().unwrap();
    let mut totals = cache.totals.take().and_then(Arc::into_inner).filter(|t| t.is_of(state) && !t.tangled);
    for (record, file) in changes {
        let before = totals.as_ref().and_then(|_| Place::of(state, record));
        state.apply(record, file);
        if let Some(t) = &mut totals
            && !t.change(record, before, Place::of(state, record))
        {
            totals = None;
        }
    }
    // Where entries were renumbered, totals are worked out again when next asked for.
    cache.totals = totals.filter(|t| t.epoch == state.epoch).map(|mut t| {
        t.seen = state.log.end();
        Arc::new(t)
    });
}

/// Where a file or folder counts, and what it adds there by itself.
#[derive(Clone, Copy, PartialEq)]
struct Place {
    parent: u32,
    is_dir: bool,
    sum: Sum,
}

impl Place {
    fn of(state: &State, record: u32) -> Option<Self> {
        let entry = state.entry_of(record).filter(|&e| record != ROOT_RECORD && state.is_live(e))?;
        let meta = state.meta(entry);
        let sum = if meta.is_dir { Sum { folders: 1, ..Sum::default() } } else { Sum::file(meta) };
        Some(Self { parent: state.parent(entry), is_dir: meta.is_dir, sum })
    }
}

/// Calls `f` with every live entry and its record, once per file: further hard links are left
/// out, so that nothing counts twice.
fn each_file(state: &State, mut f: impl FnMut(u32, u32)) {
    for (entry, record) in (0..).zip(state.base.records()) {
        if state.is_live(entry) {
            f(entry, record);
        }
    }
    let first = state.base.len() as u32;
    for (i, a) in (0..).zip(&state.overlay.added) {
        if a.record != NONE && state.overlay.by_record.get(&a.record) == Some(&i) {
            f(first + i, a.record);
        }
    }
}

/// What `each_file` gives, with each file's name, and those of the base index in name order: there,
/// reading the names one after another costs a fraction of looking each one up.
fn each_file_named(state: &State, mut f: impl FnMut(u32, &[u8])) {
    let index = &state.base;
    let mut names = index.names.block_bytes(0..index.names.block_count()).split(|&b| b == 0);
    let mut name: &[u8] = b"";
    for &at in index.order.iter() {
        if at & FIRST_OF_NAME != 0 {
            name = names.next().unwrap_or_default();
        }
        let entry = at & !FIRST_OF_NAME;
        if (entry as usize) < index.primaries() && state.is_live(entry) {
            f(entry, name);
        }
    }
    let first = index.len() as u32;
    for (i, a) in (0..).zip(&state.overlay.added) {
        if a.record != NONE && state.overlay.by_record.get(&a.record) == Some(&i) {
            f(first + i, state.overlay.name(i));
        }
    }
}

fn is_dir(state: &State, entry: u32) -> bool {
    match (entry as usize) < state.base.len() && !state.overlay.patched.get(entry) {
        true => state.base.dirs.get(entry),
        false => state.meta(entry).is_dir,
    }
}

impl Totals {
    fn build(state: &State) -> Self {
        let mut bits = Bits::default();
        bits.set(ROOT_RECORD);
        each_file(state, |entry, record| {
            if is_dir(state, entry) {
                bits.set(record);
            }
        });
        let count = bits.0.iter().map(|w| w.count_ones() as usize).sum();
        let mut t = Self {
            epoch: state.epoch,
            seen: state.log.end(),
            folders: Ranked::new(bits),
            later: HashMap::new(),
            parent: vec![NONE; count],
            sums: vec![Sum::default(); count],
            tangled: false,
        };
        each_file(state, |entry, record| {
            if record == ROOT_RECORD {
                return;
            }
            let meta = state.meta(entry);
            let up = t.slot_or_new(state.parent(entry));
            if meta.is_dir {
                let Some(slot) = t.slot(record) else { return };
                t.parent[slot as usize] = up;
                t.sums[up as usize].folders += 1;
            } else {
                t.sums[up as usize].add(&Sum::file(meta));
            }
        });
        // Each folder is added to its parent once all of its own subfolders have been. Folders
        // caught in a cycle, as seen mid-update, are left out.
        let mut pending = vec![0u32; t.sums.len()];
        for &p in t.parent.iter().filter(|&&p| p != NONE) {
            pending[p as usize] += 1;
        }
        let mut ready: Vec<u32> = (0..).zip(&pending).filter(|(_, p)| **p == 0).map(|(s, _)| s).collect();
        while let Some(slot) = ready.pop() {
            let up = t.parent[slot as usize];
            if up == NONE {
                continue;
            }
            let inside = t.sums[slot as usize];
            t.sums[up as usize].add(&inside);
            pending[up as usize] -= 1;
            if pending[up as usize] == 0 {
                ready.push(up);
            }
        }
        t.tangled = pending.iter().any(|&p| p != 0);
        t
    }

    fn is_of(&self, state: &State) -> bool {
        self.epoch == state.epoch && self.seen == state.log.end()
    }

    fn slot(&self, record: u32) -> Option<u32> {
        self.folders.rank(record).or_else(|| self.later.get(&record).copied())
    }

    fn slot_or_new(&mut self, record: u32) -> u32 {
        self.slot(record).unwrap_or_else(|| {
            let slot = self.sums.len() as u32;
            self.later.insert(record, slot);
            self.parent.push(NONE);
            self.sums.push(Sum::default());
            slot
        })
    }

    /// Moves what a record adds from where it was to where it is now. Returns whether the totals
    /// are still right.
    fn change(&mut self, record: u32, before: Option<Place>, after: Option<Place>) -> bool {
        before == after
            || (before.is_none_or(|p| self.count(record, p, false))
                && after.is_none_or(|p| self.count(record, p, true)))
    }

    /// Adds something to all the folders it is in, or takes it away.
    fn count(&mut self, record: u32, place: Place, add: bool) -> bool {
        let up = self.slot_or_new(place.parent);
        let mut sum = place.sum;
        let mut folder = NONE;
        if place.is_dir {
            folder = self.slot_or_new(record);
            sum.add(&self.sums[folder as usize]);
            self.parent[folder as usize] = if add { up } else { NONE };
        }
        let mut at = up;
        for _ in 0..MAX_DEPTH {
            if at == NONE {
                return true;
            }
            // Inside itself.
            if at == folder {
                return false;
            }
            let held = &mut self.sums[at as usize];
            match add {
                true => held.add(&sum),
                false => *held = held.without(&sum),
            }
            at = self.parent[at as usize];
        }
        false
    }

    /// Everything inside a folder; nothing for one that is too new to be known.
    fn of(&self, record: u32) -> Sum {
        self.slot(record).map_or_else(Sum::default, |s| self.sums[s as usize])
    }

    /// The entries of all folders directly in one, and everything inside each.
    fn folders_in<'a>(&'a self, state: &'a State, record: u32) -> impl Iterator<Item = (u32, Sum)> + 'a {
        let target = self.slot(record).unwrap_or(NONE);
        let known = self.parent.len() - self.later.len();
        let is_in = move |slot: u32| target != NONE && self.parent[slot as usize] == target;
        let first = (0..known as u32).filter(move |&s| is_in(s)).map(|s| (s, self.folders.select(s)));
        let later = self.later.iter().map(|(&r, &s)| (s, r)).filter(move |&(s, _)| is_in(s));
        first.chain(later).filter_map(|(s, r)| Some((state.entry_of(r)?, self.sums[s as usize])))
    }

    /// Which slots are `target` or inside it.
    fn inside(&self, target: u32) -> Vec<bool> {
        const UNKNOWN: u8 = 0;
        const IN: u8 = 1;
        const OUT: u8 = 2;
        let mut known = vec![UNKNOWN; self.sums.len()];
        if let Some(t) = known.get_mut(target as usize) {
            *t = IN;
        }
        let mut chain = Vec::new();
        for start in 0..self.sums.len() as u32 {
            let mut at = start;
            let verdict = loop {
                match known.get(at as usize) {
                    None => break OUT,
                    Some(&k) if k != UNKNOWN => break k,
                    _ => {}
                }
                chain.push(at);
                at = self.parent[at as usize];
                if chain.len() > MAX_DEPTH {
                    break OUT;
                }
            };
            for s in chain.drain(..) {
                known[s as usize] = verdict;
            }
        }
        known.into_iter().map(|k| k == IN).collect()
    }
}

/// Text that is unlike any other in the same way names are: ignoring case.
fn same_name(a: &[u8], b: &[u8]) -> Ordering {
    fold::compare_folded(a, b)
}

/// The entry named `name` in the folder with record `parent`.
fn child(state: &State, parent: u32, name: &[u8]) -> Option<u32> {
    let mut found = Vec::new();
    let base = &state.base;
    let names = &base.names;
    // Names are sorted ignoring case, so all spellings of one name sit together.
    let (mut lo, mut hi) = (0u32, names.len() as u32);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match same_name(names.get(mid), name) {
            Ordering::Less => lo = mid + 1,
            _ => hi = mid,
        }
    }
    for ordinal in lo..names.len() as u32 {
        if same_name(names.get(ordinal), name) != Ordering::Equal {
            break;
        }
        let mut at = base.order_start(ordinal);
        loop {
            let entry = base.order[at] & !FIRST_OF_NAME;
            if state.is_live(entry) && state.parent(entry) == parent {
                // NTFS can hold names that differ only in case; the exact one wins.
                if names.get(ordinal) == name {
                    return Some(entry);
                }
                found.push(entry);
            }
            at += 1;
            if at >= base.order.len() || base.order[at] & FIRST_OF_NAME != 0 {
                break;
            }
        }
    }
    let first = base.len() as u32;
    for (i, a) in (0..).zip(&state.overlay.added) {
        if a.record != NONE && a.parent == parent && same_name(state.overlay.name(i), name) == Ordering::Equal {
            if state.overlay.name(i) == name {
                return Some(first + i);
            }
            found.push(first + i);
        }
    }
    found.first().copied()
}

/// Which of these paths within a volume there are. Looking things up takes a while on a drive with
/// many new files, so what the paths have in common is only looked up once.
pub fn exist(state: &State, paths: &[String]) -> Vec<bool> {
    let mut known: HashMap<&str, Option<u32>> = HashMap::new();
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let mut record = Some(ROOT_RECORD);
        let mut begin = 0;
        for end in path.match_indices('\\').map(|(at, _)| at).skip(1).chain([path.len()]).filter(|&e| e > 0) {
            let name = path[begin..end].trim_start_matches('\\');
            let look_up = || child(state, record?, name.as_bytes()).map(|e| state.record_of(e));
            record = *known.entry(&path[..end]).or_insert_with(look_up);
            begin = end;
        }
        out.push(record.is_some());
    }
    out
}

/// The record at a path within a volume, such as `\Users\me`; the root for an empty one.
pub fn find(state: &State, inner: &str) -> Option<u32> {
    let mut record = ROOT_RECORD;
    for part in inner.split(['\\', '/']).filter(|p| !p.is_empty() && *p != ".") {
        let entry = child(state, record, part.as_bytes())?;
        record = state.record_of(entry);
    }
    Some(record)
}

/// The volume a path is on, and the rest of the path. The longest matching prefix wins, so that
/// a folder indexed on its own is preferred to the drive it is on.
pub fn locate<'a>(volumes: &'a [Arc<Shared>], path: &str) -> Result<(&'a Arc<Shared>, String), String> {
    let path = path.trim().replace('/', "\\");
    let matching = volumes.iter().filter_map(|v| {
        let head = path.get(..v.prefix.len())?;
        let rest = &path[v.prefix.len()..];
        let fits =
            head.eq_ignore_ascii_case(&v.prefix.replace('/', "\\")) && (rest.is_empty() || rest.starts_with('\\'));
        fits.then(|| (v, rest.to_string()))
    });
    matching.max_by_key(|(v, _)| v.prefix.len()).ok_or_else(|| {
        let known: Vec<&str> = volumes.iter().map(|v| v.prefix.as_str()).collect();
        match known.is_empty() {
            true => "no drive is indexed yet".to_string(),
            false => format!("{path} is not on an indexed drive; those are {}", known.join(" ")),
        }
    })
}

/// Bytes for people, in the units Windows uses: `512 bytes`, `1.5 KB`, `12.3 GB`.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KB", "MB", "GB", "TB", "PB", "EB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let digits = if value < 10.0 {
        2
    } else if value < 100.0 {
        1
    } else {
        0
    };
    // 1023.9 KB would show as 1024 KB; such sizes read better in the next unit.
    let text = format!("{value:.digits$}");
    if text.starts_with("1024") && unit + 1 < UNITS.len() {
        return format!("1.00 {}", UNITS[unit + 1]);
    }
    format!("{text} {}", UNITS[unit])
}

/// A path as people write it, from a volume prefix and the path within it.
fn full_path(prefix: &str, inner: &[u8]) -> String {
    let inner = String::from_utf8_lossy(inner);
    match (inner.is_empty(), prefix.ends_with(':')) {
        (true, true) => format!("{prefix}\\"),
        _ => format!("{prefix}{inner}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub name: Vec<u8>,
    pub is_dir: bool,
    pub modified: u32,
    pub sum: Sum,
}

#[derive(Debug)]
pub struct Listing {
    /// The folder's full path, spelled as it is on disk.
    pub path: String,
    pub sum: Sum,
    pub items: Vec<Item>,
    /// How many items were left out, and what they hold.
    pub more: u32,
    pub rest: Sum,
}

fn sort_items(items: &mut [Item], measure: Measure) {
    items.sort_by(|a, b| {
        let key = |i: &Item| (measure.of(&i.sum), i.sum.allocated.max(i.sum.size));
        key(b).cmp(&key(a)).then_with(|| fold::compare(&a.name, &b.name))
    });
}

/// What is directly in a folder, biggest first, with totals for its subfolders.
pub fn list(volumes: &[Arc<Shared>], path: &str, measure: Measure, limit: usize) -> Result<Listing, String> {
    let (volume, inner) = locate(volumes, path)?;
    let state = volume.state.read().unwrap();
    let record = find(&state, &inner).ok_or_else(|| format!("{path} does not exist"))?;
    let totals = totals(volume, &state);
    let entry = state.entry_of(record);
    let path = full_path(&volume.prefix, &entry.map_or(Vec::new(), |e| state.path(e)));
    if let Some(e) = entry.filter(|&e| !state.meta(e).is_dir) {
        let sum = Sum::file(state.meta(e));
        return Ok(Listing { path, sum, items: Vec::new(), more: 0, rest: Sum::default() });
    }
    let mut items = Vec::new();
    each_file(&state, |e, r| {
        if r == ROOT_RECORD || state.parent(e) != record {
            return;
        }
        let meta = state.meta(e);
        let sum = match meta.is_dir {
            true => totals.of(r),
            false => Sum::file(meta),
        };
        items.push(Item { name: state.name(e).to_vec(), is_dir: meta.is_dir, modified: meta.modified, sum });
    });
    sort_items(&mut items, measure);
    let mut rest = Sum::default();
    let more = items.len().saturating_sub(limit);
    for item in items.drain(limit.min(items.len())..) {
        rest.add(&item.sum);
        rest.folders += item.is_dir as u32;
    }
    Ok(Listing { path, sum: totals.of(record), items, more: more as u32, rest })
}

/// Totals of some folders directly in `folder`, by name, as for a list of what is in it that
/// someone already has. `None` for names that are not folders, or that the index does not know
/// yet.
pub fn sizes(volumes: &[Arc<Shared>], folder: &str, names: &[Vec<u8>]) -> Result<Vec<Option<Sum>>, String> {
    let (volume, inner) = locate(volumes, folder)?;
    let state = volume.state.read().unwrap();
    let record = find(&state, &inner).ok_or_else(|| format!("{folder} does not exist"))?;
    let totals = totals(volume, &state);
    // Spelled as on disk, as they normally are, names need no looking up one by one, which takes
    // a while on a drive with many new files.
    let known: HashMap<&[u8], Sum> = match names.len() > FEW {
        true => totals.folders_in(&state, record).map(|(e, sum)| (state.name(e), sum)).collect(),
        false => HashMap::new(),
    };
    let look_up = |name: &Vec<u8>| {
        let entry = child(&state, record, name)?;
        state.meta(entry).is_dir.then(|| totals.of(state.record_of(entry)))
    };
    Ok(names.iter().map(|name| known.get(name.as_slice()).copied().or_else(|| look_up(name))).collect())
}

/// Totals of all the folders directly in `folder`, with their names.
pub fn folders(volumes: &[Arc<Shared>], folder: &str) -> Result<Vec<(Vec<u8>, Sum)>, String> {
    let (volume, inner) = locate(volumes, folder)?;
    let state = volume.state.read().unwrap();
    let record = find(&state, &inner).ok_or_else(|| format!("{folder} does not exist"))?;
    let totals = totals(volume, &state);
    Ok(totals.folders_in(&state, record).map(|(e, sum)| (state.name(e).to_vec(), sum)).collect())
}

pub struct Drive {
    pub prefix: String,
    /// Of the whole volume, as Windows reports it.
    pub capacity: u64,
    pub free: u64,
    /// What is in its files and folders.
    pub sum: Sum,
}

fn disk_space(prefix: &str) -> (u64, u64) {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let root: Vec<u16> = format!("{}\\", prefix.trim_end_matches('\\')).encode_utf16().chain([0]).collect();
    let (mut available, mut capacity, mut free) = (0u64, 0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut available, &mut capacity, &mut free) };
    if ok == 0 { (0, 0) } else { (capacity, free) }
}

/// Every indexed volume with its space, adding up all its files without keeping anything:
/// also those cut off from the root mid-update, which still take room. Unless `all_sums`, only
/// where Windows does not tell how much room there is.
pub fn drives(volumes: &[Arc<Shared>], all_sums: bool) -> Vec<Drive> {
    let mut out = Vec::new();
    for volume in volumes {
        let (capacity, free) = disk_space(&volume.prefix);
        let mut sum = Sum::default();
        if capacity > 0 && !all_sums {
            out.push(Drive { prefix: volume.prefix.clone(), capacity, free, sum });
            continue;
        }
        let state = volume.state.read().unwrap();
        each_file(&state, |e, r| {
            let meta = state.meta(e);
            match meta.is_dir {
                true => sum.folders += (r != ROOT_RECORD) as u32,
                false => sum.add(&Sum::file(meta)),
            }
        });
        drop(state);
        out.push(Drive { prefix: volume.prefix.clone(), capacity, free, sum });
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    File = 0,
    Folder = 1,
    /// Everything in a folder too small to show on its own.
    Rest,
}

/// One rectangle of a map, in an order where each folder is followed by its `children`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub kind: NodeKind,
    pub name: Vec<u8>,
    pub sum: Sum,
    pub children: u32,
}

/// A folder's contents as a tree, for drawing as a map: everything of at least `min` bytes, and
/// for each folder one more node for whatever smaller things it holds. At most about
/// `max_nodes`: with more, the smallest are left to the rest.
pub fn map(
    volumes: &[Arc<Shared>],
    path: &str,
    measure: Measure,
    min: u64,
    max_nodes: usize,
) -> Result<(String, Vec<Node>), String> {
    let (volume, inner) = locate(volumes, path)?;
    let state = volume.state.read().unwrap();
    let record = find(&state, &inner).ok_or_else(|| format!("{path} does not exist"))?;
    let totals = totals(volume, &state);
    let entry = state.entry_of(record);
    let full = full_path(&volume.prefix, &entry.map_or(Vec::new(), |e| state.path(e)));
    let name = |e: Option<u32>| e.map_or(Vec::new(), |e| state.name(e).to_vec());
    let Some(target) = totals.slot(record).filter(|_| entry.is_none_or(|e| state.meta(e).is_dir)) else {
        let sum = entry.map_or_else(Sum::default, |e| Sum::file(state.meta(e)));
        return Ok((full, vec![Node { kind: NodeKind::File, name: name(entry), sum, children: 0 }]));
    };
    let inside = totals.inside(target);
    let min = min.max(1);
    // (parent slot, what it is, sum)
    enum Of {
        Folder(u32),
        File(u32),
    }
    let mut found: Vec<(u32, Of, Sum)> = Vec::new();
    each_file(&state, |e, r| {
        let Some(up) = totals.slot(state.parent(e)).filter(|&s| inside[s as usize]) else { return };
        if r == ROOT_RECORD {
            return;
        }
        let meta = state.meta(e);
        let sum = match meta.is_dir {
            true => totals.of(r),
            false => Sum::file(meta),
        };
        if measure.of(&sum) >= min && (!meta.is_dir || totals.slot(r).is_some_and(|s| s != target)) {
            found.push((up, if meta.is_dir { Of::Folder(r) } else { Of::File(e) }, sum));
        }
    });
    if found.len() > max_nodes {
        // Keep the biggest. Folders are never smaller than what is in them, so whatever is kept
        // still has its folder.
        let mut values: Vec<u64> = found.iter().map(|f| measure.of(&f.2)).collect();
        let cut = values.len() - max_nodes.max(1);
        let (_, &mut least, _) = values.select_nth_unstable(cut);
        found.retain(|f| measure.of(&f.2) > least);
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| measure.of(&b.2).cmp(&measure.of(&a.2))));
    let mut runs: HashMap<u32, (usize, usize)> = HashMap::new();
    for (i, f) in found.iter().enumerate() {
        runs.entry(f.0).and_modify(|r| r.1 = i + 1).or_insert((i, i + 1));
    }
    enum Work {
        Folder(u32, Vec<u8>, Sum),
        Leaf(Node),
    }
    let mut nodes = Vec::new();
    let mut stack = vec![Work::Folder(target, name(entry), totals.sums[target as usize])];
    while let Some(work) = stack.pop() {
        let (slot, name, sum) = match work {
            Work::Leaf(node) => {
                nodes.push(node);
                continue;
            }
            Work::Folder(slot, name, sum) => (slot, name, sum),
        };
        let (from, to) = runs.get(&slot).copied().unwrap_or((0, 0));
        let mut shown = Sum::default();
        found[from..to].iter().for_each(|f| shown.add(&f.2));
        let rest = sum.without(&shown);
        let has_rest = measure.of(&rest) > 0;
        nodes.push(Node { kind: NodeKind::Folder, name, sum, children: (to - from + has_rest as usize) as u32 });
        let mut later: Vec<Work> = found[from..to]
            .iter()
            .map(|f| match f.1 {
                Of::Folder(r) => {
                    let name = state.entry_of(r).map_or(Vec::new(), |e| state.name(e).to_vec());
                    Work::Folder(totals.slot(r).unwrap_or(NONE), name, f.2)
                }
                Of::File(e) => {
                    Work::Leaf(Node { kind: NodeKind::File, name: state.name(e).to_vec(), sum: f.2, children: 0 })
                }
            })
            .collect();
        if has_rest {
            later.push(Work::Leaf(Node { kind: NodeKind::Rest, name: Vec::new(), sum: rest, children: 0 }));
        }
        // Reversed, so that they come out biggest first, and the rest last.
        stack.extend(later.into_iter().rev());
    }
    Ok((full, nodes))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Type {
    /// Lowercase, without the dot; empty for names without one.
    pub extension: Vec<u8>,
    pub sum: Sum,
}

/// The extension of a name, lowercase, if it has a reasonable one.
pub fn extension(name: &[u8]) -> Vec<u8> {
    let Some(dot) = name.iter().rposition(|&b| b == b'.').filter(|&d| d > 0 && d + 1 < name.len()) else {
        return Vec::new();
    };
    let ext = &name[dot + 1..];
    if ext.len() > MAX_EXTENSION || ext.contains(&b' ') {
        return Vec::new();
    }
    String::from_utf8_lossy(ext).to_lowercase().into_bytes()
}

/// The extension of a name as `extension` gives it, packed into a number so that the millions of
/// files of a drive need no memory each. `None` for extensions that are not ASCII.
fn extension_key(name: &[u8]) -> Option<u128> {
    const _: () = assert!(MAX_EXTENSION * 8 <= 128, "an extension must fit into the key");
    let dot = name.iter().rposition(|&b| b == b'.').filter(|&d| d > 0 && d + 1 < name.len());
    let Some(ext) = dot.map(|d| &name[d + 1..]) else { return Some(0) };
    if ext.len() > MAX_EXTENSION || ext.contains(&b' ') {
        return Some(0);
    }
    // Names hold no NUL, so a shorter extension never gives the same number as a longer one.
    ext.is_ascii().then(|| ext.iter().fold(0, |key, &b| key << 8 | b.to_ascii_lowercase() as u128))
}

fn extension_of_key(key: u128) -> Vec<u8> {
    key.to_be_bytes().into_iter().skip_while(|&b| b == 0).collect()
}

/// For keys that are already well spread: much cheaper than the default, which resists attacks.
#[derive(Default)]
struct Mix(u64);

impl Hasher for Mix {
    fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|&b| self.write_u64(b as u64));
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    fn write_u128(&mut self, n: u128) {
        self.write_u64(n as u64);
        self.write_u64((n >> 64) as u64);
    }
    fn finish(&self) -> u64 {
        self.0 ^ self.0 >> 29
    }
}

/// Space by file type under a folder, or on every drive for an empty path; biggest first.
pub fn types(volumes: &[Arc<Shared>], path: &str, measure: Measure, limit: usize) -> Result<(Vec<Type>, Sum), String> {
    let mut by_key: HashMap<u128, Sum, BuildHasherDefault<Mix>> = HashMap::default();
    let mut by_type: HashMap<Vec<u8>, Sum> = HashMap::new();
    // Files of the same name follow each other, so that their extension is worked out once.
    let mut last: (*const [u8], Option<u128>) = (&[], None);
    let mut add = |name: &[u8], meta: Meta| {
        if !std::ptr::eq(last.0, name) {
            last = (name, extension_key(name));
        }
        match last.1 {
            Some(key) => by_key.entry(key).or_default().add(&Sum::file(meta)),
            None => by_type.entry(extension(name)).or_default().add(&Sum::file(meta)),
        }
    };
    let targets: Vec<(&Arc<Shared>, String)> = match path.trim().is_empty() {
        true => volumes.iter().map(|v| (v, String::new())).collect(),
        false => vec![locate(volumes, path)?],
    };
    for (volume, inner) in targets {
        let state = volume.state.read().unwrap();
        let record = find(&state, &inner).ok_or_else(|| format!("{path} does not exist"))?;
        if let Some(e) = state.entry_of(record).filter(|&e| !state.meta(e).is_dir) {
            add(state.name(e), state.meta(e));
            continue;
        }
        // The whole drive needs no folder totals, which saves building them.
        let inside = match record == ROOT_RECORD {
            true => None,
            false => {
                let totals = totals(volume, &state);
                let slot = totals.slot(record).ok_or_else(|| format!("{path} does not exist"))?;
                Some((totals.inside(slot), totals))
            }
        };
        each_file_named(&state, |e, name| {
            if is_dir(&state, e) {
                return;
            }
            if let Some((inside, totals)) = &inside
                && !totals.slot(state.parent(e)).is_some_and(|s| inside[s as usize])
            {
                return;
            }
            add(name, state.meta(e));
        });
    }
    for (key, sum) in by_key {
        by_type.entry(extension_of_key(key)).or_default().add(&sum);
    }
    let mut types: Vec<Type> = by_type.into_iter().map(|(extension, sum)| Type { extension, sum }).collect();
    types.sort_by(|a, b| measure.of(&b.sum).cmp(&measure.of(&a.sum)).then_with(|| a.extension.cmp(&b.extension)));
    let mut rest = Sum::default();
    for t in types.drain(limit.min(types.len())..) {
        rest.add(&t.sum);
    }
    Ok((types, rest))
}

pub struct Matches {
    /// Full paths, biggest first.
    pub items: Vec<(String, Item)>,
    /// Of every match, not only those listed.
    pub total: Sum,
    pub count: usize,
    pub problem: Option<String>,
}

/// What everything a search finds takes, folders with all they hold. Matches inside a folder
/// that also matches are left out, so that nothing counts twice.
pub fn matches(volumes: &[Arc<Shared>], text: &str, measure: Measure, limit: usize) -> Matches {
    let query = Query::new(text);
    if let Some(problem) = &query.problem {
        return Matches { items: Vec::new(), total: Sum::default(), count: 0, problem: Some(problem.clone()) };
    }
    let mut items = Vec::new();
    let mut total = Sum::default();
    let mut count = 0;
    let biggest_first = |a: &(String, Item), b: &(String, Item)| {
        measure.of(&b.1.sum).cmp(&measure.of(&a.1.sum)).then_with(|| a.0.cmp(&b.0))
    };
    for volume in volumes {
        let state = volume.state.read().unwrap();
        let view = [View { prefix: &volume.prefix, state: &state }];
        let hits = search(&view, &query).pop().expect("one volume");
        if hits.len() == 0 {
            continue;
        }
        let totals = totals(volume, &state);
        let base = &state.base;
        let folders: HashSet<u32> =
            hits.iter(base).filter(|&e| is_dir(&state, e)).map(|e| state.record_of(e)).collect();
        let mut seen = HashSet::new();
        let mut found: Vec<(u64, u32)> = Vec::new();
        for e in hits.iter(base) {
            let record = state.record_of(e);
            if record == ROOT_RECORD || !seen.insert(record) {
                continue;
            }
            // Inside another match?
            let mut up = state.parent(e);
            let mut nested = false;
            for _ in 0..MAX_DEPTH {
                if up == ROOT_RECORD {
                    break;
                }
                if folders.contains(&up) {
                    nested = true;
                    break;
                }
                let Some(p) = state.entry_of(up) else { break };
                up = state.parent(p);
            }
            if nested {
                continue;
            }
            let meta = state.meta(e);
            let sum = if meta.is_dir { totals.of(record) } else { Sum::file(meta) };
            total.add(&sum);
            total.folders += meta.is_dir as u32;
            found.push((measure.of(&sum), e));
        }
        count += found.len();
        // Only those that can end up in the list are worth their paths, which take far more room.
        if limit < found.len() {
            found.select_nth_unstable_by_key(limit, |&(size, e)| (std::cmp::Reverse(size), e));
            found.truncate(limit);
        }
        items.extend(found.into_iter().map(|(_, e)| {
            let meta = state.meta(e);
            let sum = if meta.is_dir { totals.of(state.record_of(e)) } else { Sum::file(meta) };
            let path = full_path(&volume.prefix, &state.path(e));
            (path, Item { name: state.name(e).to_vec(), is_dir: meta.is_dir, modified: meta.modified, sum })
        }));
        items.sort_by(biggest_first);
        items.truncate(limit);
    }
    Matches { items, total, count, problem: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Batch, Builder, CLUSTER, Link, usual_allocation};
    use crate::state::tests::Rng;

    const MB: u64 = 1 << 20;

    /// (record, parent, name, size, is folder); a record listed twice is a hard link, and its
    /// first name is the one that counts.
    fn volume(files: &[(u32, u32, &str, u64, bool)]) -> Arc<Shared> {
        let mut batch = Batch::default();
        let mut all = vec![(ROOT_RECORD, ROOT_RECORD, ".", 0, true)];
        all.extend_from_slice(files);
        all.sort_by_key(|f| f.0);
        for &(record, parent, name, size, is_dir) in &all {
            if batch.files.last().is_none_or(|f| f.0 != record) {
                let allocated = usual_allocation(size, CLUSTER);
                batch.files.push((record, Meta { size, allocated, is_dir, modified: 7 }));
            }
            batch.names.extend_from_slice(name.as_bytes());
            batch.links.push(Link { record, parent, name_end: batch.names.len() as u32 });
        }
        let mut b = Builder::default();
        b.add(batch);
        Shared::new("C:".into(), State::new(b.finish()))
    }

    fn sample() -> Arc<Shared> {
        volume(&[
            (20, 5, "Music", 0, true),
            (21, 20, "live", 0, true),
            (22, 5, "Docs", 0, true),
            (30, 20, "a.mp3", 1000, false),
            (31, 21, "b.flac", 5000, false),
            (32, 22, "Report.PDF", 3 * MB, false),
            (33, 5, "big.iso", 8 * MB, false),
            (34, 20, "x.txt", 100, false),
            (34, 22, "y.txt", 100, false),
        ])
    }

    fn names(listing: &Listing) -> Vec<String> {
        listing.items.iter().map(|i| String::from_utf8_lossy(&i.name).into_owned()).collect()
    }

    #[test]
    fn adds_up_folders_counting_hard_links_once() {
        let v = [sample()];
        let all = list(&v, "C:", Measure::Allocated, 100).unwrap();
        assert_eq!(all.path, "C:\\");
        assert_eq!(names(&all), ["big.iso", "Docs", "Music"]);
        assert_eq!((all.sum.files, all.sum.folders), (5, 3));
        assert_eq!(all.sum.size, 8 * MB + 3 * MB + 1000 + 5000 + 100);
        assert_eq!(all.sum.allocated, 8 * MB + 3 * MB + 4096 + 8192 + 4096);
        let music = list(&v, "c:/MUSIC/", Measure::Allocated, 100).unwrap();
        assert_eq!(music.path, "C:\\Music");
        assert_eq!(names(&music), ["live", "a.mp3", "x.txt"]);
        assert_eq!(music.sum, Sum { size: 6100, allocated: 16384, files: 3, folders: 1 });
        assert_eq!(music.items[0].sum, Sum { size: 5000, allocated: 8192, files: 1, folders: 0 });
        assert!(list(&v, "C:\\Music\\nope", Measure::Allocated, 9).unwrap_err().contains("does not exist"));
        assert!(list(&v, "D:\\", Measure::Allocated, 9).unwrap_err().contains("not on an indexed drive"));
        let file = list(&v, "C:\\big.iso", Measure::Size, 9).unwrap();
        assert_eq!((file.sum.size, file.items.len()), (8 * MB, 0));
    }

    #[test]
    fn looks_up_sizes_of_named_folders() {
        let v = [sample()];
        let ask = |folder: &str, names: &[&str]| {
            let names: Vec<Vec<u8>> = names.iter().map(|n| n.as_bytes().to_vec()).collect();
            sizes(&v, folder, &names)
        };
        let found = ask("C:\\", &["music", "Docs", "big.iso", "missing", ""]).unwrap();
        assert_eq!(found[0], Some(Sum { size: 6100, allocated: 16384, files: 3, folders: 1 }));
        // The hard link in it counts in Music, where its first name is.
        assert_eq!(found[1].map(|s| (s.files, s.size)), Some((1, 3 * MB)));
        assert_eq!(&found[2..], [None, None, None]);
        assert_eq!(ask("C:\\Music", &["live"]).unwrap()[0].map(|s| s.size), Some(5000));
        assert!(ask("C:\\nope", &["x"]).unwrap_err().contains("does not exist"));
        assert_eq!(ask("C:\\", &[]).unwrap(), []);
        let all = |folder: &str| {
            let mut all = folders(&v, folder).unwrap();
            all.sort_by(|a, b| a.0.cmp(&b.0));
            all.into_iter().map(|(name, sum)| (String::from_utf8(name).unwrap(), sum.size)).collect::<Vec<_>>()
        };
        assert_eq!(all("C:\\"), [("Docs".into(), 3 * MB), ("Music".into(), 6100)]);
        assert_eq!(all("C:\\Music\\live"), []);
        // One that is new, and one that is gone.
        let meta = Meta { size: 0, allocated: 0, is_dir: true, modified: 1 };
        let new = FileState { meta, links: vec![(21, b"new".to_vec())] };
        let mut state = v[0].state.write().unwrap();
        apply(&v[0], &mut state, vec![(50, Some(new)), (22, None)]);
        drop(state);
        assert_eq!((all("C:\\"), all("C:\\Music\\live")), (vec![("Music".into(), 6100)], vec![("new".into(), 0)]));
    }

    #[test]
    fn leaves_out_what_does_not_fit() {
        let v = [sample()];
        let top = list(&v, "C:", Measure::Size, 1).unwrap();
        assert_eq!(names(&top), ["big.iso"]);
        assert_eq!(top.more, 2);
        assert_eq!(top.rest.size, top.sum.size - 8 * MB);
        assert_eq!(top.rest.folders, 3);
    }

    #[test]
    fn follows_changes() {
        let v = [sample()];
        assert_eq!(list(&v, "C:", Measure::Size, 9).unwrap().sum.files, 5);
        let mut state = v[0].state.write().unwrap();
        let meta = Meta { size: MB, allocated: MB, is_dir: false, modified: 1 };
        state.apply(40, Some(FileState { meta, links: vec![(21, b"new.flac".to_vec())] }));
        state.apply(33, None);
        assert_eq!(files_in_name_order(&state), files_with_names(&state));
        drop(state);
        let all = list(&v, "C:", Measure::Size, 9).unwrap();
        assert_eq!(names(&all), ["Docs", "Music"]);
        assert_eq!(all.sum.size, 3 * MB + 1000 + 5000 + 100 + MB);
        assert_eq!(list(&v, "C:\\Music\\live", Measure::Size, 9).unwrap().sum.files, 2);
    }

    fn files_with_names(state: &State) -> Vec<(u32, Vec<u8>)> {
        let mut out = Vec::new();
        each_file(state, |e, _| out.push((e, state.name(e).to_vec())));
        out.sort();
        out
    }

    fn files_in_name_order(state: &State) -> Vec<(u32, Vec<u8>)> {
        let mut out = Vec::new();
        each_file_named(state, |e, name| out.push((e, name.to_vec())));
        out.sort();
        out
    }

    /// Everything there is to know about each folder that can be reached.
    fn all_sums(state: &State, totals: &Totals) -> Vec<(Vec<u8>, Sum)> {
        let mut out = vec![(Vec::new(), totals.of(ROOT_RECORD))];
        each_file(state, |e, r| {
            let path = state.path(e);
            if is_dir(state, e) && find(state, &String::from_utf8_lossy(&path)) == Some(r) {
                out.push((path, totals.of(r)));
            }
        });
        out
    }

    #[test]
    fn totals_that_follow_changes_are_those_worked_out_anew() {
        let mut kept = 0;
        for seed in 1..60u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let v = [sample()];
            list(&v, "C:", Measure::Size, 9).unwrap();
            for step in 0..60 {
                let mut changes = Vec::new();
                for _ in 0..1 + rng.below(4) {
                    let record = 20 + rng.below(40);
                    let parent = |rng: &mut Rng| match rng.below(4) {
                        0 => ROOT_RECORD,
                        _ => 20 + rng.below(40),
                    };
                    let is_dir = rng.below(2) == 0;
                    let size = if is_dir { 0 } else { rng.below(100_000) as u64 };
                    let links = 1 + (!is_dir && rng.below(5) == 0) as u32;
                    let links = (0..links).map(|i| (parent(&mut rng), format!("n{record}-{i}").into_bytes())).collect();
                    let meta = Meta { size, allocated: usual_allocation(size, CLUSTER), is_dir, modified: step };
                    changes.push((record, (rng.below(3) > 0).then_some(FileState { meta, links })));
                }
                let mut state = v[0].state.write().unwrap();
                apply(&v[0], &mut state, changes);
                kept += v[0].space.lock().unwrap().totals.is_some() as u32;
                assert_eq!(files_in_name_order(&state), files_with_names(&state), "seed {seed}, step {step}");
                let fresh = Totals::build(&state);
                let followed = totals(&v[0], &state);
                assert_eq!(all_sums(&state, &followed), all_sums(&state, &fresh), "seed {seed}, step {step}");
            }
        }
        assert!(kept > 300, "only kept {kept} times");
    }

    #[test]
    fn survives_cycles() {
        // Seen mid-update: two folders inside each other, cut off from the root.
        let v = [volume(&[
            (20, 21, "a", 0, true),
            (21, 20, "b", 0, true),
            (30, 20, "f", 10, false),
            (31, 5, "g", 1, false),
        ])];
        let all = list(&v, "C:", Measure::Size, 9).unwrap();
        assert_eq!((all.sum.size, names(&all)), (1, vec!["g".to_string()]));
        assert_eq!(drives(&v, true)[0].sum.files, 2);
        let (_, nodes) = map(&v, "C:", Measure::Size, 1, 100).unwrap();
        assert_eq!(check_map(&nodes, Measure::Size), nodes.len());
    }

    /// Checks that a map is a tree whose folders hold exactly their children, and returns how
    /// many nodes the first one spans.
    fn check_map(nodes: &[Node], measure: Measure) -> usize {
        let node = &nodes[0];
        let mut at = 1;
        let mut held = 0;
        for _ in 0..node.children {
            held += measure.of(&nodes[at].sum);
            at += check_map(&nodes[at..], measure);
        }
        match node.kind {
            NodeKind::Folder => assert_eq!(held, measure.of(&node.sum), "{}", String::from_utf8_lossy(&node.name)),
            _ => assert_eq!(node.children, 0),
        }
        at
    }

    #[test]
    fn maps_down_to_a_size() {
        let v = [sample()];
        for measure in [Measure::Allocated, Measure::Size] {
            for min in [1, 4096, 5000, MB, 100 * MB] {
                let (path, nodes) = map(&v, "C:", measure, min, 1000).unwrap();
                assert_eq!(path, "C:\\");
                assert_eq!(check_map(&nodes, measure), nodes.len());
                assert!(nodes[1..].iter().all(|n| n.kind == NodeKind::Rest || measure.of(&n.sum) >= min));
            }
        }
        let (_, nodes) = map(&v, "C:", Measure::Size, 1, 1000).unwrap();
        let shown: Vec<String> = nodes.iter().map(|n| String::from_utf8_lossy(&n.name).into_owned()).collect();
        assert_eq!(shown, ["", "big.iso", "Docs", "Report.PDF", "Music", "live", "b.flac", "a.mp3", "x.txt"]);
        // Too many: the smallest go to the rest, and it is still a tree.
        let (_, few) = map(&v, "C:", Measure::Size, 1, 2).unwrap();
        assert_eq!(check_map(&few, Measure::Size), few.len());
        assert!(few.len() <= 6);
        let (_, music) = map(&v, "C:\\Music", Measure::Size, 1, 100).unwrap();
        assert_eq!((music[0].sum.size, check_map(&music, Measure::Size)), (6100, music.len()));
        let (_, file) = map(&v, "C:\\big.iso", Measure::Size, 1, 100).unwrap();
        assert_eq!((file.len(), file[0].kind), (1, NodeKind::File));
    }

    #[test]
    fn groups_by_type() {
        let v = [sample()];
        let (all, rest) = types(&v, "", Measure::Size, 10).unwrap();
        let got: Vec<(String, u64, u32)> =
            all.iter().map(|t| (String::from_utf8_lossy(&t.extension).into_owned(), t.sum.size, t.sum.files)).collect();
        assert_eq!(got[..2], [("iso".into(), 8 * MB, 1), ("pdf".into(), 3 * MB, 1)]);
        assert_eq!((got.len(), rest), (5, Sum::default()));
        let (music, _) = types(&v, "C:\\music", Measure::Size, 10).unwrap();
        assert_eq!(music.iter().map(|t| t.sum.files).sum::<u32>(), 3);
        let (top, rest) = types(&v, "", Measure::Size, 1).unwrap();
        assert_eq!((top.len(), rest.files), (1, 4));
        assert_eq!(extension(b".gitignore"), b"");
        assert_eq!(extension(b"archive.tar.GZ"), b"gz");
        assert_eq!(extension(b"name."), b"");
        assert_eq!(extension(b"a.not an extension"), b"");
        let names: [&[u8]; 9] = [
            b"a.TXT",
            b"archive.tar.GZ",
            b".gitignore",
            b"name.",
            b"plain",
            b"a.b c",
            b"x.abcdefghijklmnop",
            b"x.abcdefghijklmnopq",
            b"y.7z",
        ];
        for name in names {
            assert_eq!(extension_key(name).map(extension_of_key).as_deref(), Some(&extension(name)[..]));
        }
        assert_eq!(extension_key("photo.ДОК".as_bytes()), None, "not ASCII, so it goes the slow way");
    }

    #[test]
    fn totals_matches_without_counting_twice() {
        let v = [sample()];
        let m = matches(&v, "folder:", Measure::Size, 10);
        let paths: Vec<&str> = m.items.iter().map(|i| i.0.as_str()).collect();
        assert_eq!(paths, ["C:\\Docs", "C:\\Music"]);
        assert_eq!((m.total.size, m.count), (3 * MB + 6100, 2));
        assert_eq!(matches(&v, "*.flac | live", Measure::Size, 10).items.len(), 1);
        assert!(matches(&v, "regex:(", Measure::Size, 10).problem.is_some());
    }

    #[test]
    fn writes_sizes_for_people() {
        let cases = [(0, "0 bytes"), (1023, "1023 bytes"), (1024, "1.00 KB"), (1536, "1.50 KB"), (10 * MB, "10.0 MB")];
        for (bytes, text) in cases {
            assert_eq!(human(bytes), text);
        }
        assert_eq!(human(1024 * 1024 - 1), "1.00 MB");
        assert_eq!(human(300 << 30), "300 GB");
        assert_eq!(human(u64::MAX), "16.0 EB");
    }

    #[test]
    fn finds_names_ignoring_case() {
        let v = sample();
        let state = v.state.read().unwrap();
        assert_eq!(find(&state, "\\music\\LIVE\\B.FLAC"), Some(31));
        assert_eq!(find(&state, "/Docs/y.txt"), Some(34));
        assert_eq!(find(&state, ""), Some(ROOT_RECORD));
        assert_eq!(find(&state, "\\Music\\b.flac"), None);
        let paths = ["", "\\Music\\Live\\b.flac", "\\Music\\b.flac", "\\Nowhere\\x\\y", "\\Music\\Live", "\\docs"];
        assert_eq!(exist(&state, &paths.map(String::from)), [true, true, false, false, true, true]);
    }
}
