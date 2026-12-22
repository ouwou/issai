//! The results of one search across volumes, readable in name order from any position.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, RwLockReadGuard, Weak};

use crate::bits::Bits;
use crate::fold;
use crate::folders::Ranks;
use crate::index::Meta;
use crate::query::Query;
use crate::search::{Hits, View, search};
use crate::state::{EVERYTHING, Shared, State};

#[derive(PartialEq)]
pub struct Row {
    pub meta: Meta,
    /// Including the drive. WTF-8, like `name`.
    pub folder: Vec<u8>,
    pub name: Vec<u8>,
}

struct Part {
    /// Weak, so that an open search does not keep an unmounted volume's names in memory.
    volume: Weak<Shared>,
    epoch: u64,
    /// How far the volume's log has been taken into account.
    seen: u64,
    hits: Hits,
}

/// An entry, wherever it may be among some results.
pub struct Spot {
    volume: Weak<Shared>,
    epoch: u64,
    entry: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Name,
    Size,
    Modified,
    Path,
}

#[derive(Default)]
pub struct Results {
    parts: Vec<Part>,
    descending: bool,
    /// For sorts other than by name: key in the upper half, position in the lower.
    keyed: Option<Vec<u32>>,
    /// `None` before the first search.
    query: Option<Query>,
}

/// One name-ordered run of results.
struct Sequence<'a> {
    part: usize,
    hits: &'a Hits,
    state: &'a State,
    added: bool,
}

impl Sequence<'_> {
    fn len(&self) -> usize {
        if self.added { self.hits.added.len() } else { self.hits.base_len() }
    }

    fn entry(&self, i: usize) -> u32 {
        if self.added { self.hits.added[i] } else { self.hits.base_entry(&self.state.base, i) }
    }

    fn name(&self, i: usize) -> &[u8] {
        self.state.name(self.entry(i))
    }
}

impl Results {
    pub fn search(volumes: Vec<Arc<Shared>>, text: &str, sort: Sort, descending: bool) -> Self {
        // First, so that no drive has to wait for it.
        let query = Query::new(text);
        let guards: Vec<RwLockReadGuard<State>> = volumes.iter().map(|v| v.state.read().unwrap()).collect();
        let views: Vec<View> = volumes.iter().zip(&guards).map(|(v, g)| View { prefix: &v.prefix, state: g }).collect();
        let found = search(&views, &query);
        // Sorting looks at each of them again and again.
        let mut listed: Vec<Hits> = Vec::new();
        if sort != Sort::Name && query.expr.is_none() {
            listed = found.iter().zip(&guards).map(|(hits, s)| hits.listed(&s.base)).collect();
        }
        let parts: Vec<Part> = volumes
            .iter()
            .zip(found)
            .zip(&guards)
            .map(|((v, hits), s)| Part { volume: Arc::downgrade(v), epoch: s.epoch, seen: s.log.end(), hits })
            .collect();
        let keyed = match sort {
            Sort::Name => None,
            _ if listed.is_empty() => Some(sort_by_key(&sequences(hits_of(&parts), &guards), sort, descending)),
            _ => Some(sort_by_key(&sequences(listed.iter(), &guards), sort, descending)),
        };
        Self { parts, descending, keyed, query: Some(query) }
    }

    /// Why the search could not be understood.
    pub fn problem(&self) -> Option<&str> {
        self.query.as_ref()?.problem.as_deref()
    }

    /// Whether searching `volumes` again may give something else.
    pub fn are_outdated(&mut self, volumes: &[Arc<Shared>]) -> bool {
        let Some(query) = &self.query else { return true };
        if !volumes.iter().map(Arc::as_ptr).eq(self.parts.iter().map(|p| p.volume.as_ptr())) {
            return true;
        }
        for (volume, part) in volumes.iter().zip(&mut self.parts) {
            let state = volume.state.read().unwrap();
            let Some(changed) = state.log.since(part.seen).filter(|_| state.epoch == part.epoch) else { return true };
            if changed.iter().any(|&e| e == EVERYTHING || query.may_match(state.name(e))) {
                return true;
            }
            part.seen = state.log.end();
        }
        false
    }

    pub fn len(&self) -> usize {
        self.parts.iter().map(|p| p.hits.len()).sum()
    }

    /// `None` if a volume has gone or been rebuilt since, so the search must be repeated.
    pub fn rows(&self, offset: usize, count: usize) -> Option<Vec<Row>> {
        self.with_sequences(|volumes, sequences| {
            let row = |(s, i): (usize, usize)| {
                let (sequence, entry) = (&sequences[s], sequences[s].entry(i));
                let mut folder = volumes[sequence.part].prefix.clone().into_bytes();
                let inner = sequence.state.folder(entry);
                // A drive's root is written with a separator.
                let is_root = inner.is_empty() && folder.ends_with(b":");
                folder.extend(if is_root { b"\\".to_vec() } else { inner });
                Row { meta: sequence.state.meta(entry), folder, name: sequence.state.name(entry).to_vec() }
            };
            self.places(sequences, offset, count).into_iter().map(row).collect()
        })
    }

    /// The entries at some positions, which must be in ascending order.
    pub fn spots(&self, positions: &[usize]) -> Vec<Option<Spot>> {
        let spots = self.with_sequences(|_, sequences| {
            let spot = |(s, i): (usize, usize)| {
                let part = &self.parts[sequences[s].part];
                Spot { volume: part.volume.clone(), epoch: part.epoch, entry: sequences[s].entry(i) }
            };
            let mut out = Vec::with_capacity(positions.len());
            // Neighbors are cheaper to find together.
            for run in positions.chunk_by(|a, b| a.checked_add(1) == Some(*b)) {
                let mut places = self.places(sequences, run[0], run.len()).into_iter();
                out.extend(run.iter().map(|_| places.next().map(spot)));
            }
            out
        });
        spots.unwrap_or_else(|| positions.iter().map(|_| None).collect())
    }

    /// Where entries are now, as far as they are among these results.
    pub fn positions(&self, spots: &[Option<Spot>]) -> Vec<Option<usize>> {
        if spots.iter().all(Option::is_none) {
            return vec![None; spots.len()];
        }
        let positions = self.with_sequences(|_, sequences| {
            let mut places: Vec<Option<(usize, usize)>> = vec![None; spots.len()];
            for (p, part) in self.parts.iter().enumerate() {
                let is_here = |s: &Spot| s.epoch == part.epoch && s.volume.ptr_eq(&part.volume);
                let wanted: HashMap<u32, usize> = (0..)
                    .zip(spots)
                    .filter_map(|(n, s)| s.as_ref().filter(|s| is_here(s)).map(|s| (s.entry, n)))
                    .collect();
                // To rule out almost all entries faster than the map can.
                let mut marked = Bits::default();
                wanted.keys().for_each(|&e| marked.set(e));
                let mut missing = wanted.len();
                for (i, e) in part.hits.iter(&sequences[2 * p].state.base).enumerate() {
                    if missing == 0 {
                        break;
                    }
                    if marked.get(e) {
                        missing -= 1;
                        let base = part.hits.base_len();
                        places[wanted[&e]] = Some(if i < base { (2 * p, i) } else { (2 * p + 1, i - base) });
                    }
                }
            }
            let Some(keyed) = &self.keyed else {
                let rank = |(s, i)| {
                    let rank = before(sequences, s, i).iter().sum();
                    if self.descending { self.len() - 1 - rank } else { rank }
                };
                return places.into_iter().map(|p| p.map(rank)).collect();
            };
            let starts = starts(sequences);
            let keys: Vec<Option<u32>> = places.iter().map(|p| p.map(|(s, i)| (starts[s] + i) as u32)).collect();
            let mut marked = Bits::default();
            keys.iter().flatten().for_each(|&k| marked.set(k));
            let ordered = keyed.iter().copied().enumerate();
            let found: HashMap<u32, usize> = ordered.filter(|o| marked.get(o.1)).map(|(n, k)| (k, n)).collect();
            keys.into_iter().map(|k| found.get(&k?).copied()).collect()
        });
        positions.unwrap_or_else(|| vec![None; spots.len()])
    }

    /// `None` if a volume has gone or been rebuilt since.
    fn with_sequences<T>(&self, f: impl FnOnce(&[Arc<Shared>], &[Sequence]) -> T) -> Option<T> {
        let volumes: Vec<Arc<Shared>> = self.parts.iter().map(|p| p.volume.upgrade()).collect::<Option<_>>()?;
        let guards: Vec<RwLockReadGuard<State>> = volumes.iter().map(|v| v.state.read().unwrap()).collect();
        if guards.iter().zip(&self.parts).any(|(s, p)| s.epoch != p.epoch) {
            return None;
        }
        Some(f(&volumes, &sequences(hits_of(&self.parts), &guards)))
    }

    /// Sequence, and position in it, of some consecutive results.
    fn places(&self, sequences: &[Sequence], offset: usize, count: usize) -> Vec<(usize, usize)> {
        let offset = offset.min(self.len());
        let count = count.min(self.len() - offset);
        if let Some(keyed) = &self.keyed {
            let starts = starts(sequences);
            return keyed[offset..offset + count].iter().map(|&k| locate(&starts, k as usize)).collect();
        }
        let first = if self.descending { self.len() - offset - count } else { offset };
        let mut at = split(sequences, first);
        let mut places = Vec::with_capacity(count);
        while places.len() < count {
            let next = (0..sequences.len())
                .filter(|&s| at[s] < sequences[s].len())
                .min_by(|&a, &b| fold::compare(sequences[a].name(at[a]), sequences[b].name(at[b])));
            let Some(s) = next else { break };
            places.push((s, at[s]));
            at[s] += 1;
        }
        if self.descending {
            places.reverse();
        }
        places
    }
}

fn hits_of(parts: &[Part]) -> impl Iterator<Item = &Hits> {
    parts.iter().map(|p| &p.hits)
}

fn sequences<'a>(hits: impl Iterator<Item = &'a Hits>, states: &'a [RwLockReadGuard<State>]) -> Vec<Sequence<'a>> {
    let mut out = Vec::new();
    for (i, hits) in hits.enumerate() {
        for added in [false, true] {
            out.push(Sequence { part: i, hits, state: &states[i], added });
        }
    }
    out
}

/// Position of each sequence's first item when they are laid end to end.
fn starts(sequences: &[Sequence]) -> Vec<usize> {
    let mut total = 0;
    let start_of = |s: &Sequence| {
        let start = total;
        total += s.len();
        start
    };
    sequences.iter().map(start_of).collect()
}

fn locate(starts: &[usize], position: usize) -> (usize, usize) {
    // Empty sequences share a start with their successor, so take the last match.
    let s = starts.partition_point(|&s| s <= position) - 1;
    (s, position - starts[s])
}

const THREADS: usize = 8;
/// Sizes from here on lose precision in their key.
const EXACT_SIZE: u32 = 1 << 27;

/// Maps sizes to 32 bits without ever reversing their order.
fn size_key(size: u64) -> u32 {
    let shift = (64 - size.leading_zeros()).saturating_sub(27);
    (shift << 26) + (size >> shift) as u32
}

fn sort_by_key(sequences: &[Sequence], sort: Sort, descending: bool) -> Vec<u32> {
    let starts = starts(sequences);
    let total: usize = sequences.iter().map(|s| s.len()).sum();
    assert!(total <= u32::MAX as usize);
    // Folders of earlier volumes come first.
    let mut ranks: Vec<(u32, Ranks)> = Vec::new();
    if sort == Sort::Path {
        let mut base = 0;
        for pair in sequences.chunks(2) {
            let state = pair[0].state;
            let parents = pair.iter().flat_map(|s| (0..s.len()).map(|i| state.parent(s.entry(i))));
            let r = Ranks::new(state, parents);
            let next = base + r.count;
            ranks.push((base, r));
            base = next;
        }
    }
    let path_key = |position: usize| {
        let (s, i) = locate(&starts, position);
        let (base, ranks) = &ranks[sequences[s].part];
        base + ranks.get(sequences[s].state.parent(sequences[s].entry(i)))
    };
    let meta = |position: usize| {
        let (s, i) = locate(&starts, position);
        sequences[s].state.meta(sequences[s].entry(i))
    };
    let mut out = vec![0u64; total];
    let step = total.div_ceil(THREADS).max(1);
    std::thread::scope(|scope| {
        for (n, part) in out.chunks_mut(step).enumerate() {
            let (meta, path_key) = (&meta, &path_key);
            scope.spawn(move || {
                for (i, slot) in part.iter_mut().enumerate() {
                    let position = n * step + i;
                    let key = match sort {
                        Sort::Path => path_key(position),
                        Sort::Size => size_key(meta(position).size),
                        _ => meta(position).modified,
                    };
                    let key = if descending { !key } else { key };
                    *slot = (key as u64) << 32 | position as u64;
                }
                part.sort_unstable();
            });
        }
    });
    // The stable sort detects the sorted runs and merges them.
    out.sort();
    if sort == Sort::Path {
        // New files follow the others of their folder; put them in their place.
        let is_added = |&k: &u64| sequences[locate(&starts, k as u32 as usize).0].added;
        let name = |k: u64| {
            let (s, i) = locate(&starts, k as u32 as usize);
            sequences[s].name(i)
        };
        for run in out.chunk_by_mut(|a, b| a >> 32 == b >> 32) {
            // Both the new ones and the others are in order already.
            let mut others = run.partition_point(|k| !is_added(k));
            let new = run[others..].to_vec();
            for (before, &k) in new.iter().enumerate().rev() {
                let at = partition(others, |i| fold::compare(name(run[i]), name(k)).is_le());
                run.copy_within(at..others, at + before + 1);
                run[at + before] = k;
                others = at;
            }
        }
    }
    if sort == Sort::Size {
        let key = |k: u64| if descending { !((k >> 32) as u32) } else { (k >> 32) as u32 };
        for run in out.chunk_by_mut(|a, b| a >> 32 == b >> 32) {
            if run.len() > 1 && key(run[0]) >= EXACT_SIZE {
                run.sort_by_cached_key(|&k| {
                    let size = meta(k as u32 as usize).size;
                    if descending { !size } else { size }
                });
            }
        }
    }
    // Only the positions are needed from here on, in half the room.
    out.iter().map(|&k| k as u32).collect()
}

/// How many of the first `rank` results come from each sequence.
fn split(sequences: &[Sequence], rank: usize) -> Vec<usize> {
    let mut lo = vec![0; sequences.len()];
    let mut hi: Vec<usize> = sequences.iter().map(|s| s.len()).collect();
    loop {
        // Halve the widest remaining range.
        let Some(s) = (0..sequences.len()).filter(|&s| lo[s] < hi[s]).max_by_key(|&s| hi[s] - lo[s]) else {
            return lo;
        };
        let middle = (lo[s] + hi[s]) / 2;
        let before = before(sequences, s, middle);
        if before.iter().sum::<usize>() >= rank {
            for t in 0..sequences.len() {
                hi[t] = hi[t].min(before[t]);
            }
        } else {
            for t in 0..sequences.len() {
                lo[t] = lo[t].max(before[t]);
            }
            lo[s] = middle + 1;
        }
    }
}

/// How many results of each sequence sort before one of them. Equal names are ordered by
/// sequence.
fn before(sequences: &[Sequence], s: usize, i: usize) -> Vec<usize> {
    let pivot = sequences[s].name(i);
    let count = |t: usize| {
        if t == s {
            return i;
        }
        partition(sequences[t].len(), |i| match fold::compare(sequences[t].name(i), pivot) {
            Ordering::Equal => t < s,
            other => other.is_lt(),
        })
    };
    (0..sequences.len()).map(count).collect()
}

fn partition(len: usize, before: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, len);
    while lo < hi {
        let middle = (lo + hi) / 2;
        if before(middle) {
            lo = middle + 1;
        } else {
            hi = middle;
        }
    }
    lo
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::index::{Batch, Builder, Link, ROOT_RECORD};
    use crate::state::FileState;

    pub fn volume(prefix: &str, names: &[String]) -> Arc<Shared> {
        let mut batch = Batch::default();
        batch.files.push((ROOT_RECORD, Meta { is_dir: true, ..Default::default() }));
        batch.files.push((20, Meta { is_dir: true, ..Default::default() }));
        batch.names.extend_from_slice(b"dir");
        batch.links.push(Link { record: 20, parent: ROOT_RECORD, name_end: 3 });
        for (record, n) in (100..).zip(names) {
            batch.files.push((record, Meta { size: record as u64, ..Default::default() }));
            batch.names.extend_from_slice(n.as_bytes());
            batch.links.push(Link { record, parent: 20, name_end: batch.names.len() as u32 });
        }
        let mut b = Builder::default();
        b.add(batch);
        Shared::new(prefix.into(), State::new(b.finish()))
    }

    #[test]
    fn rows_are_in_order_from_any_offset() {
        let names =
            |n: u32, step: u32| -> Vec<String> { (0..n).map(|i| format!("File {:03}.txt", i * step % 97)).collect() };
        let volumes = vec![volume("C:", &names(400, 7)), volume("D:", &names(90, 13)), volume("E:", &[])];
        for (record, i) in (100..140).zip(0..) {
            let now = (i % 3 != 0).then(|| FileState {
                meta: Meta::default(),
                links: vec![(20, format!("file {:03}.TXT", i * 5 % 97).into_bytes())],
            });
            volumes[0].state.write().unwrap().apply(record, now);
        }
        let results = Results::search(volumes.clone(), "FILE txt", Sort::Name, false);
        let all = results.rows(0, usize::MAX).unwrap();
        assert_eq!(all.len(), results.len());
        assert_eq!(all.len(), 490 - 14);
        assert!(all.is_sorted_by(|a, b| fold::compare(&a.name, &b.name).is_le()));
        assert!(all.iter().any(|r| r.folder == b"D:\\dir"));
        for offset in 0..=all.len() + 3 {
            let some = results.rows(offset, 5).unwrap();
            let want = &all[offset.min(all.len())..(offset + 5).min(all.len())];
            // Equal names may come in any order, but each position must hold the same name.
            assert_eq!(some.len(), want.len());
            assert!(some.iter().zip(want).all(|(a, b)| a.name.eq_ignore_ascii_case(&b.name)), "{offset}");
        }
    }

    #[test]
    fn descending_names_mirror_ascending() {
        let names: Vec<String> = (0..50).map(|i| format!("f{:02}", i * 7 % 50)).collect();
        let volumes = vec![volume("C:", &names), volume("D:", &names[..20])];
        let up = Results::search(volumes.clone(), "f", Sort::Name, false).rows(0, 999).unwrap();
        let down = Results::search(volumes.clone(), "f", Sort::Name, true);
        let name = |r: &Row| r.name.clone();
        let mirrored: Vec<_> = up.iter().rev().map(name).collect();
        assert_eq!(down.rows(0, 999).unwrap().iter().map(name).collect::<Vec<_>>(), mirrored);
        assert_eq!(down.rows(10, 5).unwrap().iter().map(name).collect::<Vec<_>>(), mirrored[10..15]);
        assert_eq!(down.rows(68, 9).unwrap().len(), 2);
    }

    #[test]
    fn size_keys_keep_order() {
        let mut sizes: Vec<u64> = (0..64).flat_map(|b| [(1u64 << b) - 1, 1 << b, (1 << b) + 1]).collect();
        sizes.sort();
        assert!(sizes.windows(2).all(|w| size_key(w[0]) <= size_key(w[1])));
        assert_eq!(size_key(EXACT_SIZE as u64 - 1), EXACT_SIZE - 1);
        assert_eq!(size_key(EXACT_SIZE as u64), EXACT_SIZE);
    }

    #[test]
    fn sorts_by_size_and_date() {
        let names: Vec<String> = (0..3000).map(|i| format!("f{i}")).collect();
        let volumes = vec![volume("C:", &names), volume("D:", &names)];
        for (i, record) in (100..2900u32).enumerate() {
            let size = match i % 4 {
                0 => i as u64,
                // Distinct sizes whose keys collide.
                1 => (40 << 30) + (i * 7919 % 1000) as u64,
                2 => u32::MAX as u64 + i as u64,
                _ => 5,
            };
            let meta = Meta { size, modified: (i * 31 % 700) as u32, ..Default::default() };
            let name = if i % 5 == 0 { format!("f{i}new") } else { format!("f{i}") };
            let now = Some(FileState { meta, links: vec![(20, name.into_bytes())] });
            volumes[i % 2].state.write().unwrap().apply(record, now);
        }
        for descending in [false, true] {
            let get = |sort| {
                let r = Results::search(volumes.clone(), "f", sort, descending);
                let rows = r.rows(0, usize::MAX).unwrap();
                assert_eq!(rows.len(), 6000);
                assert_eq!(r.rows(5990, 100).unwrap().len(), 10);
                rows
            };
            let ordered = |keys: Vec<u64>| {
                if descending { keys.is_sorted_by(|a, b| a >= b) } else { keys.is_sorted() }
            };
            assert!(ordered(get(Sort::Size).iter().map(|r| r.meta.size).collect()));
            assert!(ordered(get(Sort::Modified).iter().map(|r| r.meta.modified as u64).collect()));
        }
    }

    #[test]
    fn sorts_by_path() {
        let mut rng = crate::state::tests::Rng(4);
        let words = ["a", "B", "a b", "a-b", "Док", "c.txt", "ab", "я"];
        let mut volumes = Vec::new();
        for prefix in ["C:", "D:"] {
            let mut batch = Batch::default();
            batch.files.push((ROOT_RECORD, Meta { is_dir: true, ..Default::default() }));
            for record in 100..900u32 {
                let parent = if record < 110 { ROOT_RECORD } else { 100 + rng.below((record - 100).min(200)) };
                batch.files.push((record, Meta { is_dir: record < 300, ..Default::default() }));
                let name = format!("{}{record}", words[rng.below(8) as usize]);
                batch.names.extend_from_slice(name.as_bytes());
                batch.links.push(Link { record, parent, name_end: batch.names.len() as u32 });
            }
            let mut b = Builder::default();
            b.add(batch);
            let mut state = State::new(b.finish());
            for _ in 0..150 {
                let record = 100 + rng.below(900);
                let parent = if record < 110 { ROOT_RECORD } else { 100 + rng.below((record - 100).min(200)) };
                let meta = Meta { is_dir: record < 300, ..Default::default() };
                let name = format!("{}{record}", words[rng.below(8) as usize]).into_bytes();
                state.apply(record, Some(FileState { meta, links: vec![(parent, name)] }));
            }
            volumes.push(Shared::new(prefix.into(), state));
        }
        let parts = |r: &Row| -> Vec<Vec<u8>> { r.folder.split(|&b| b == b'\\').map(|p| p.to_vec()).collect() };
        let compare = |a: &Row, b: &Row| {
            let (x, y) = (parts(a), parts(b));
            let shorter = x.len().min(y.len());
            let differ = (0..shorter).map(|i| fold::compare(&x[i], &y[i])).find(|o| o.is_ne());
            differ.unwrap_or(x.len().cmp(&y.len()))
        };
        let up = Results::search(volumes.clone(), "", Sort::Path, false).rows(0, usize::MAX).unwrap();
        assert!(up.len() > 1600);
        for w in up.windows(2) {
            let folders = compare(&w[0], &w[1]);
            let order = folders.then_with(|| fold::compare(&w[0].name, &w[1].name));
            // The root folder's own entry has no meaningful name.
            assert!(order.is_le() || w.iter().any(|r| r.name.is_empty()), "{:?} {:?}", w[0].folder, w[1].folder);
        }
        let down = Results::search(volumes, "", Sort::Path, true);
        assert!(down.rows(0, 1).is_none(), "volumes are gone");
    }

    #[test]
    fn notices_unmounted_and_rebuilt_volumes() {
        let mut volumes = vec![volume("C:", &["a".into()]), volume("D:", &["a".into()])];
        let results = Results::search(volumes.clone(), "a", Sort::Name, false);
        assert_eq!(results.rows(0, 9).unwrap().len(), 2);
        {
            let mut state = volumes[0].state.write().unwrap();
            *state = State::new(state.compact());
        }
        assert!(results.rows(0, 9).is_none());
        let results = Results::search(volumes.clone(), "a", Sort::Name, false);
        volumes.pop();
        assert!(results.rows(0, 9).is_none());
    }

    fn file(name: &str, size: u64) -> Option<FileState> {
        let meta = Meta { size, modified: size as u32 % 50, ..Default::default() };
        Some(FileState { meta, links: vec![(20, name.as_bytes().to_vec())] })
    }

    #[test]
    fn survives_renumbered_entries() {
        let volumes = vec![volume("C:", &["a".into()])];
        let apply = |record, now| volumes[0].state.write().unwrap().apply(record, now);
        (0..10_000).for_each(|n| apply(1000 + n, file(&format!("a{n}"), 1)));
        let mut results = Results::search(volumes.clone(), "a", Sort::Name, false);
        let spots = results.spots(&[0, 9999]);
        assert!(results.len() == 10_001 && spots.iter().all(Option::is_some));
        // Enough to make the overlay drop what is gone.
        (0..10_000).for_each(|n| apply(1000 + n, None));
        assert!(volumes[0].state.read().unwrap().overlay.added.len() < 5000);
        assert!(results.rows(0, usize::MAX).is_none());
        assert!(results.spots(&[0, 9999]).iter().all(Option::is_none));
        assert!(results.are_outdated(&volumes));
        let again = Results::search(volumes.clone(), "a", Sort::Name, false);
        assert_eq!(again.positions(&spots), [None, None]);
    }

    #[test]
    fn knows_when_it_is_outdated() {
        let mut volumes = vec![volume("C:", &["one.png".into(), "two.txt".into()]), volume("D:", &[])];
        let apply = |v: &Arc<Shared>, record, now| v.state.write().unwrap().apply(record, now);
        let search = |volumes: &[Arc<Shared>], text| Results::search(volumes.to_vec(), text, Sort::Name, false);
        assert!(Results::default().are_outdated(&volumes));

        let mut png = search(&volumes, ".png");
        let mut all = search(&volumes, "");
        let mut sized = search(&volumes, "size:>5");
        assert!(![&mut png, &mut all, &mut sized].into_iter().any(|r| r.are_outdated(&volumes)));
        // Another kind of file.
        apply(&volumes[1], 300, file("new.txt", 9));
        apply(&volumes[0], 101, file("two.txt", 9));
        assert!(!png.are_outdated(&volumes));
        assert!(all.are_outdated(&volumes) && sized.are_outdated(&volumes));
        // Renamed to one that counts.
        apply(&volumes[1], 300, file("new.PNG", 9));
        assert!(png.are_outdated(&volumes));
        assert!(png.are_outdated(&volumes), "until it is searched again");
        // Renamed back, resized, deleted.
        for now in [file("new.txt", 9), file("new.png", 9), file("new.png", 10), None] {
            let mut png = search(&volumes, ".png");
            assert!(!png.are_outdated(&volumes));
            apply(&volumes[1], 300, now);
            assert!(png.are_outdated(&volumes));
        }
        // One that was there from the start.
        let mut png = search(&volumes, ".png");
        apply(&volumes[0], 100, None);
        assert!(png.are_outdated(&volumes));

        let mut png = search(&volumes, ".png");
        volumes.pop();
        assert!(png.are_outdated(&volumes));
    }

    #[test]
    fn follows_entries_to_their_new_positions() {
        let names: Vec<String> = (0..400).map(|i| format!("File {:02}.txt", i * 7 % 60)).collect();
        for sort in [Sort::Name, Sort::Size, Sort::Modified, Sort::Path] {
            for descending in [false, true] {
                let volumes = vec![volume("C:", &names), volume("D:", &names[..90]), volume("E:", &[])];
                let apply = |v: usize, record, now| volumes[v].state.write().unwrap().apply(record, now);
                (0..40).for_each(|i| apply(0, 600 + i, file(&format!("file {:02}.txt", i % 9), 7000 + i as u64)));
                let old = Results::search(volumes.clone(), "file", sort, descending);
                let all: Vec<usize> = (0..old.len() + 3).collect();
                let spots = old.spots(&all);
                assert!(spots[old.len()..].iter().all(Option::is_none));
                let key = |r: &Row| (r.folder.clone(), r.name.clone(), r.meta);
                let was: Vec<_> = old.rows(0, usize::MAX).unwrap().iter().map(key).collect();

                // Nothing has changed, so nothing has moved.
                let same: Vec<_> = (0..all.len()).map(|i| (i < old.len()).then_some(i)).collect();
                assert_eq!(old.positions(&spots), same);

                (0..60).for_each(|i| apply(i as usize % 2, 800 + i, file(&format!("file {:02}.a", i % 31), i as u64)));
                (0..30).for_each(|i| apply(0, 120 + i, None));
                (0..10).for_each(|i| apply(0, 610 + i, None));
                let new = Results::search(volumes.clone(), "file", sort, descending);
                let now: Vec<_> = new.rows(0, usize::MAX).unwrap().iter().map(key).collect();
                let moved = new.positions(&spots);
                assert_eq!(moved.iter().flatten().count(), old.len() - 40);
                for (i, p) in moved.iter().enumerate() {
                    assert!(p.is_none_or(|p| now[p] == was[i]), "{sort:?} {i}");
                }
                let mut distinct: Vec<_> = moved.iter().flatten().collect();
                distinct.sort();
                distinct.dedup();
                assert_eq!(distinct.len(), old.len() - 40);

                // Only some of them, and far apart.
                let few = [3, 4, 5, 200, 419];
                assert_eq!(new.positions(&old.spots(&few)), few.map(|i| moved[i]));
                let other = Results::search(vec![volume("C:", &names)], "file", sort, descending);
                assert!(other.positions(&spots).iter().all(Option::is_none), "another volume");
            }
        }
    }
}
