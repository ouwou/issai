//! Runs queries: finds matching names, then the entries that use them.

use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use crate::fold;
use crate::index::{FIRST_OF_NAME, Index, Meta};
use crate::names::BLOCK;
use crate::paths::Memo;
use crate::query::{Anchor, Candidate, PathTerm, Query, Term, Verdict};
use crate::state::State;

const THREADS: usize = 8;
/// Blocks of names per task.
const BLOCKS_PER_TASK: usize = (1 << 16) / BLOCK;

/// A volume to search.
#[derive(Clone, Copy)]
pub struct View<'a> {
    /// What paths start with, e.g. `C:`.
    pub prefix: &'a str,
    pub state: &'a State,
}

/// A volume during one search.
struct Scope<'a> {
    view: View<'a>,
    query: &'a Query,
    /// One per path term of the query.
    memos: Vec<Memo>,
}

struct FileAt<'a> {
    scope: &'a Scope<'a>,
    entry: u32,
    name: &'a [u8],
}

impl Candidate for FileAt<'_> {
    fn name(&self) -> &[u8] {
        self.name
    }
    fn meta(&self) -> Meta {
        self.scope.view.state.meta(self.entry)
    }
    fn folder(&self, term: &PathTerm) -> (bool, bool) {
        let View { prefix, state } = self.scope.view;
        self.scope.memos[term.id].folder(state, prefix, term, state.parent(self.entry))
    }
    fn full_path(&self) -> Vec<u8> {
        let mut path = self.scope.view.prefix.as_bytes().to_vec();
        path.extend(self.scope.view.state.path(self.entry));
        path
    }
}

impl Scope<'_> {
    fn accepts(&self, entry: u32, name: &[u8], verdict: Verdict) -> bool {
        match (verdict, &self.query.expr) {
            (Verdict::Depends, Some(e)) => e.on_file(&FileAt { scope: self, entry, name }),
            (v, _) => v == Verdict::Yes,
        }
    }
}

/// Calls `found(ordinal, position)` for every place the term occurs, possibly repeating names.
fn scan_scalar(hay: &[u8], from: usize, mut ordinal: u32, term: &Term, found: &mut impl FnMut(u32, usize)) {
    for at in from..hay.len() {
        if hay[at] == 0 {
            ordinal += 1;
        } else if term.matches_at(hay, at) {
            found(ordinal, at);
        }
    }
}

#[target_feature(enable = "avx2,popcnt,bmi1")]
fn scan_avx2(hay: &[u8], mut ordinal: u32, term: &Term, anchors: &[Anchor; 2], found: &mut impl FnMut(u32, usize)) {
    use std::arch::x86_64::*;
    let reach = anchors[0].offset.max(anchors[1].offset) + 32;
    let [a0, b0, a1, b1] = [anchors[0].a, anchors[0].b, anchors[1].a, anchors[1].b].map(|b| _mm256_set1_epi8(b as i8));
    let zero = _mm256_setzero_si256();
    let mut at = 0;
    while at + reach <= hay.len() {
        // SAFETY: `reach` covers the furthest of the three loads.
        let (here, x0, x1) = unsafe {
            let p = hay.as_ptr().add(at);
            (
                _mm256_loadu_si256(p as *const __m256i),
                _mm256_loadu_si256(p.add(anchors[0].offset) as *const __m256i),
                _mm256_loadu_si256(p.add(anchors[1].offset) as *const __m256i),
            )
        };
        let nuls = _mm256_movemask_epi8(_mm256_cmpeq_epi8(here, zero)) as u32;
        let m0 = _mm256_or_si256(_mm256_cmpeq_epi8(x0, a0), _mm256_cmpeq_epi8(x0, b0));
        let m1 = _mm256_or_si256(_mm256_cmpeq_epi8(x1, a1), _mm256_cmpeq_epi8(x1, b1));
        let mut hits = _mm256_movemask_epi8(_mm256_and_si256(m0, m1)) as u32;
        while hits != 0 {
            let bit = hits.trailing_zeros();
            hits &= hits - 1;
            let pos = at + bit as usize;
            if term.matches_at(hay, pos) {
                found(ordinal + (nuls & ((1 << bit) - 1)).count_ones(), pos);
            }
        }
        ordinal += nuls.count_ones();
        at += 32;
    }
    scan_scalar(hay, at, ordinal, term, found);
}

fn has_avx2() -> bool {
    is_x86_feature_detected!("avx2") && is_x86_feature_detected!("popcnt") && is_x86_feature_detected!("bmi1")
}

/// Calls `matched` once, in order, for every name in `hay` that may match.
fn match_names(
    hay: &[u8],
    first: u32,
    query: &Query,
    frequency: &[u32; 256],
    mut matched: impl FnMut(u32, &[u8], Verdict),
) {
    let Some(expr) = &query.expr else { return };
    let mut check = |ordinal: u32, name: &[u8], known: Option<usize>| {
        let verdict = expr.on_name(name, known);
        if verdict != Verdict::No {
            matched(ordinal, name, verdict);
        }
    };
    let name_at = |pos: usize| {
        let start = hay[..pos].iter().rposition(|&b| b == 0).map_or(0, |i| i + 1);
        let end = hay[pos..].iter().position(|&b| b == 0).map_or(hay.len(), |i| pos + i);
        &hay[start..end]
    };
    match &query.anchors[..] {
        [] => {
            let names = hay.strip_suffix(&[0]).unwrap_or(hay);
            if !hay.is_empty() {
                (first..).zip(names.split(|&b| b == 0)).for_each(|(n, name)| check(n, name, None));
            }
        }
        [(term, id)] => {
            let mut last = None;
            scan(hay, first, term, frequency, &mut |ordinal, pos| {
                if last.replace(ordinal) == Some(ordinal) {
                } else if query.is_plain {
                    matched(ordinal, b"", Verdict::Yes);
                } else {
                    let name = name_at(pos);
                    let verdict = expr.on_name(name, Some(*id));
                    if verdict != Verdict::No {
                        matched(ordinal, name, verdict);
                    }
                }
            });
        }
        several => {
            let mut places: Vec<(u32, usize)> = Vec::new();
            for (term, _) in several {
                scan(hay, first, term, frequency, &mut |ordinal, pos| {
                    if places.last().is_none_or(|p| p.0 != ordinal) {
                        places.push((ordinal, pos));
                    }
                });
            }
            places.sort_unstable();
            places.dedup_by_key(|p| p.0);
            places.into_iter().for_each(|(n, pos)| check(n, name_at(pos), None));
        }
    }
}

fn scan(hay: &[u8], first: u32, term: &Term, frequency: &[u32; 256], found: &mut impl FnMut(u32, usize)) {
    match term.anchors(frequency) {
        Some(anchors) if has_avx2() => {
            // SAFETY: the required CPU features were just checked.
            unsafe { scan_avx2(hay, first, term, &anchors, found) }
        }
        _ => scan_scalar(hay, 0, first, term, found),
    }
}

/// Matching entries of one volume, as two sequences in name order.
#[derive(Default)]
pub struct Hits {
    base: Base,
    /// Entries added since the base index was built.
    pub added: Vec<u32>,
}

/// Matching entries of a base index, which has to be the same whenever it is asked for.
enum Base {
    Listed(Vec<u32>),
    /// All that were live. The index has them in name order, so that only the positions there of
    /// those that were not have to be known, rather than those of a drive's millions of files.
    Live {
        count: usize,
        dead: Vec<u32>,
    },
}

impl Default for Base {
    fn default() -> Self {
        Base::Listed(Vec::new())
    }
}

impl Hits {
    pub fn len(&self) -> usize {
        self.base_len() + self.added.len()
    }

    pub fn base_len(&self) -> usize {
        match &self.base {
            Base::Listed(all) => all.len(),
            Base::Live { count, .. } => *count,
        }
    }

    pub fn base_entry(&self, index: &Index, i: usize) -> u32 {
        match &self.base {
            Base::Listed(all) => all[i],
            Base::Live { dead, .. } => {
                // How many of the dead come before the `i`th that is live.
                let (mut lo, mut hi) = (0, dead.len());
                while lo < hi {
                    let middle = (lo + hi) / 2;
                    match dead[middle] as usize - middle <= i {
                        true => lo = middle + 1,
                        false => hi = middle,
                    }
                }
                index.order[i + lo] & !FIRST_OF_NAME
            }
        }
    }

    /// The base entries, then the added ones.
    pub fn iter<'a>(&'a self, index: &'a Index) -> impl Iterator<Item = u32> + 'a {
        let (listed, order, dead) = match &self.base {
            Base::Listed(all) => (&all[..], &[][..], &[][..]),
            Base::Live { dead, .. } => (&[][..], &index.order[..], &dead[..]),
        };
        let mut dead = dead.iter().copied().peekable();
        let live = (0..).zip(order).filter(move |(at, _)| dead.next_if_eq(at).is_none());
        listed.iter().copied().chain(live.map(|(_, e)| e & !FIRST_OF_NAME)).chain(self.added.iter().copied())
    }

    /// The same with every entry listed, which takes room but makes for quicker reading.
    pub fn listed(&self, index: &Index) -> Self {
        let mut base = Vec::with_capacity(self.base_len());
        base.extend(self.iter(index).take(self.base_len()));
        Self { base: Base::Listed(base), added: self.added.clone() }
    }
}

/// Adds the positions in the index's name order of base entries that are gone, for some `blocks`.
fn find_dead(state: &State, blocks: Range<usize>, out: &mut Vec<u32>) {
    let (index, dead) = (&state.base, &state.overlay.dead);
    let start_of = |block: usize| match block * BLOCK {
        name if name < index.names.len() => index.order_start(name as u32),
        _ => index.order.len(),
    };
    let range = start_of(blocks.start)..start_of(blocks.end);
    let places = (range.start as u32..).zip(&index.order[range]);
    out.extend(places.filter(|(_, e)| dead.get(*e & !FIRST_OF_NAME)).map(|(at, _)| at));
}

/// Adds the live base entries with names in `blocks` that match to `out`.
fn search_base(scope: &Scope, blocks: Range<usize>, out: &mut Vec<u32>) {
    let state = scope.view.state;
    let index = &state.base;
    let first = (blocks.start * BLOCK) as u32;
    let any_dead = state.overlay.dead_count > 0;
    let mut emit = |start: usize, end: usize, name: &[u8], verdict: Verdict| {
        let entries = index.order[start..end].iter().map(|e| e & !FIRST_OF_NAME);
        let live = entries.filter(|&e| !any_dead || !state.overlay.dead.get(e));
        match verdict {
            Verdict::Yes => out.extend(live),
            v => out.extend(live.filter(|&e| scope.accepts(e, name, v))),
        }
    };
    // Matches arrive in name order, so nearby names continue from the previous one.
    let (mut at, mut at_name) = (0, u32::MAX);
    let hay = index.names.block_bytes(blocks);
    match_names(hay, first, scope.query, &index.names.frequency, |n, name, verdict| {
        if at_name == u32::MAX || n - at_name > 32 {
            at = index.order_start(n);
            at_name = n;
        }
        let next = |from: usize| {
            let rest = &index.order[from + 1..];
            from + 1 + rest.iter().position(|e| e & FIRST_OF_NAME != 0).unwrap_or(rest.len())
        };
        while at_name < n {
            at = next(at);
            at_name += 1;
        }
        let end = next(at);
        emit(at, end, name, verdict);
        (at, at_name) = (end, n + 1);
    });
}

/// Entries added since the base index was built, in name order.
fn search_added(scope: &Scope) -> Vec<u32> {
    let state = scope.view.state;
    let first = state.base.len() as u32;
    let mut out = Vec::new();
    if scope.query.expr.is_none() {
        out.extend((first..state.entry_bound()).filter(|&e| state.is_live(e)));
    } else {
        match_names(&state.overlay.names, 0, scope.query, &state.base.names.frequency, |i, name, verdict| {
            if state.is_live(first + i) && scope.accepts(first + i, name, verdict) {
                out.push(first + i);
            }
        });
    }
    // Most names already differ in how they begin, which spares looking them up again and again.
    let mut sorted: Vec<(u64, u32)> = out.iter().map(|&e| (fold::sort_prefix(state.name(e)), e)).collect();
    sorted
        .sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| state.compare_names(a.1, b.1)).then_with(|| a.1.cmp(&b.1)));
    out.iter_mut().zip(sorted).for_each(|(slot, (_, e))| *slot = e);
    out
}

/// Matching entries of each volume. An empty query matches everything.
pub fn search(volumes: &[View], query: &Query) -> Vec<Hits> {
    if query.problem.is_some() {
        return volumes.iter().map(|_| Hits::default()).collect();
    }
    let volumes: Vec<Scope> = volumes
        .iter()
        .map(|&view| {
            let memos = (0..query.path_terms).map(|_| Memo::new(view.state)).collect();
            Scope { view, query, memos }
        })
        .collect();
    let mut tasks: Vec<(usize, Range<usize>)> = Vec::new();
    for (v, scope) in volumes.iter().enumerate() {
        let state = scope.view.state;
        if query.expr.is_none() && state.overlay.dead_count == 0 {
            continue;
        }
        let n = state.base.names.block_count();
        tasks.extend((0..n).step_by(BLOCKS_PER_TASK).map(|b| (v, b..(b + BLOCKS_PER_TASK).min(n))));
    }
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(THREADS);
    let next = AtomicUsize::new(0);
    // Each thread collects into one list, of which the parts of each task are noted. Many small
    // lists would take half as much again for room to grow, and stay with the process once freed.
    let work = || {
        let (mut found, mut parts) = (Vec::new(), Vec::new());
        loop {
            let i = next.fetch_add(1, Relaxed);
            let Some((v, blocks)) = tasks.get(i) else { return (found, parts) };
            let start = found.len();
            match query.expr {
                Some(_) => search_base(&volumes[*v], blocks.clone(), &mut found),
                None => find_dead(volumes[*v].view.state, blocks.clone(), &mut found),
            }
            parts.push((i, start..found.len()));
        }
    };
    let lists: Vec<(Vec<u32>, Vec<(usize, Range<usize>)>)> = std::thread::scope(|s| {
        let helpers: Vec<_> = (1..threads.min(tasks.len())).map(|_| s.spawn(work)).collect();
        let mut all = vec![work()];
        all.extend(helpers.into_iter().map(|h| h.join().expect("search thread panicked")));
        all
    });
    let mut parts: Vec<(usize, &[u32])> =
        lists.iter().flat_map(|(found, parts)| parts.iter().map(|(task, at)| (*task, &found[at.clone()]))).collect();
    parts.sort_unstable_by_key(|p| p.0);

    let mut sizes = vec![0; volumes.len()];
    parts.iter().for_each(|(task, entries)| sizes[tasks[*task].0] += entries.len());
    let mut found: Vec<Vec<u32>> = sizes.into_iter().map(Vec::with_capacity).collect();
    for (task, entries) in parts {
        found[tasks[task].0].extend_from_slice(entries);
    }
    drop(lists);
    let hits = |(found, scope): (Vec<u32>, &Scope)| {
        let base = match query.expr {
            Some(_) => Base::Listed(found),
            None => Base::Live { count: scope.view.state.base.order.len() - found.len(), dead: found },
        };
        Hits { base, added: search_added(scope) }
    };
    found.into_iter().zip(&volumes).map(hits).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Batch, Builder, Link};
    use crate::state::FileState;

    fn index(names: &[String]) -> State {
        let mut batch = Batch::default();
        for (i, n) in names.iter().enumerate() {
            let record = 100 + 2 * i as u32;
            batch.files.push((record, Meta::default()));
            batch.names.extend_from_slice(n.as_bytes());
            batch.links.push(Link { record, parent: 5, name_end: batch.names.len() as u32 });
        }
        let mut b = Builder::default();
        b.add(batch);
        State::new(b.finish())
    }

    fn search(volumes: &[&State], query: &Query) -> Vec<Hits> {
        let views: Vec<View> = volumes.iter().map(|state| View { prefix: "C:", state }).collect();
        super::search(&views, query)
    }

    fn lower(s: &str) -> String {
        s.chars().map(fold::fold).collect()
    }

    /// Names over a small alphabet, so every query has many near misses and duplicates.
    fn corpus(count: usize) -> Vec<String> {
        let alphabet: Vec<char> = "abABcC.-_ 1дДрРжé日😀".chars().collect();
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as usize
        };
        (0..count).map(|_| (0..1 + next() % 24).map(|_| alphabet[next() % alphabet.len()]).collect()).collect()
    }

    #[test]
    fn agrees_with_naive_search() {
        let names = corpus(200_000);
        let (left, right) = names.split_at(70_001);
        let (a, b) = (index(left), index(right));
        let queries = [
            "a",
            "AB",
            "abc",
            "Др",
            "РЖ",
            "дрд",
            "é",
            "日",
            "😀a",
            "a-b",
            "ab др",
            "c.1 b a",
            "zzz",
            "q",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ];
        for q in queries {
            let got: Vec<Vec<u32>> = search(&[&a, &b], &Query::new(q))
                .iter()
                .zip([&a, &b])
                .map(|(hits, state)| {
                    let mut entries: Vec<u32> = hits.iter(&state.base).collect();
                    assert!(entries.is_sorted_by(|&x, &y| state.compare_names(x, y).is_le()));
                    assert_eq!(entries.len(), hits.len());
                    assert!((0..hits.base_len()).all(|i| hits.base_entry(&state.base, i) == entries[i]));
                    entries.sort_unstable();
                    entries
                })
                .collect();
            let q = lower(q);
            let want = |part: &[String]| -> Vec<u32> {
                (0u32..)
                    .zip(part)
                    .filter(|(_, n)| q.split_whitespace().all(|t| lower(n).contains(t)))
                    .map(|(i, _)| i)
                    .collect()
            };
            assert!(got == [want(left), want(right)], "query {q:?}");
        }
    }

    #[test]
    fn scalar_and_avx2_agree() {
        let ix = index(&corpus(20_000));
        let names = &ix.base.names;
        let hay = names.block_bytes(0..names.block_count());
        for q in ["a", "bA", "Р", "ж1", "c-", ".a."] {
            let term = Term::new(q, false);
            let (mut scalar, mut simd) = (Vec::new(), Vec::new());
            scan_scalar(hay, 0, 0, &term, &mut |o, p| scalar.push((o, p)));
            let anchors = term.anchors(&names.frequency).unwrap();
            if has_avx2() {
                unsafe { scan_avx2(hay, 0, &term, &anchors, &mut |o, p| simd.push((o, p))) };
                assert!(!scalar.is_empty() && scalar == simd, "{q:?}");
            }
        }
    }

    #[test]
    fn empty_query_matches_everything_and_empty_index_matches_nothing() {
        let ix = index(&["a".into(), "b".into(), "a".into()]);
        let all: Vec<u32> = search(&[&ix], &Query::new("  "))[0].iter(&ix.base).collect();
        assert_eq!(all, [0, 2, 1]);
        let none = State::new(Builder::default().finish());
        assert_eq!(search(&[&none], &Query::new("a"))[0].len(), 0);
        assert_eq!(search(&[&none], &Query::new(""))[0].len(), 0);
    }

    #[test]
    fn everything_leaves_out_what_is_gone() {
        let names = corpus(3000);
        let mut state = index(&names);
        let mut rng = crate::state::tests::Rng(5);
        for round in 0..30 {
            // At first nothing, at last nearly everything, with both ends.
            for _ in 0..round * 10 {
                state.apply(100 + 2 * rng.below(3000), None);
            }
            if round == 20 {
                for at in [0, state.base.order.len() - 1] {
                    let entry = state.base.order[at] & !FIRST_OF_NAME;
                    state.apply(state.base.record_of(entry), None);
                }
            }
            let hits = &search(&[&state], &Query::new(""))[0];
            let want: Vec<u32> = state.base.order.iter().map(|e| e & !FIRST_OF_NAME).collect();
            let want: Vec<u32> = want.into_iter().filter(|&e| state.is_live(e)).collect();
            assert!(hits.iter(&state.base).eq(want.iter().copied()) && hits.len() == want.len());
            assert!((0..hits.len()).all(|i| hits.base_entry(&state.base, i) == want[i]));
            assert!(hits.listed(&state.base).iter(&state.base).eq(want));
        }
    }

    /// Random folders and files, then every query against a check of each full path.
    #[test]
    fn paths_and_combinations_agree_with_naive_evaluation() {
        struct Plain<'a>(&'a State, u32, Vec<u8>);
        impl Candidate for Plain<'_> {
            fn name(&self) -> &[u8] {
                self.0.name(self.1)
            }
            fn meta(&self) -> Meta {
                self.0.meta(self.1)
            }
            fn folder(&self, t: &PathTerm) -> (bool, bool) {
                let folder = &self.2[..self.2.len() - self.name().len()];
                (t.whole.is_in(folder), t.split.as_ref().is_some_and(|s| s.0.ends(folder)))
            }
            fn full_path(&self) -> Vec<u8> {
                self.2.clone()
            }
        }
        let mut rng = crate::state::tests::Rng(99);
        let words = ["a", "ab", "Док", "x.txt", "b.TXT", "ba", "c.rs", "aба"];
        let mut batch = Batch::default();
        batch.files.push((5, Meta { is_dir: true, ..Default::default() }));
        let mut names = Vec::new();
        for record in 100..1500u32 {
            let is_dir = record < 500;
            let parent = if record < 105 { 5 } else { 100 + rng.below((record - 100).min(400)) };
            batch
                .files
                .push((record, Meta { is_dir, size: rng.below(3000) as u64, modified: record, ..Default::default() }));
            let name = format!("{}{}", words[rng.below(8) as usize], words[rng.below(8) as usize]);
            batch.names.extend_from_slice(name.as_bytes());
            batch.links.push(Link { record, parent, name_end: batch.names.len() as u32 });
            names.push(name);
        }
        let mut b = Builder::default();
        b.add(batch);
        let mut state = State::new(b.finish());
        // Renames, moves and deletions of folders as well as files.
        for _ in 0..200 {
            let record = 100 + rng.below(1600);
            let meta =
                Meta { is_dir: record < 500, size: rng.below(3000) as u64, modified: record, ..Default::default() };
            let parent = if record < 106 { 5 } else { 100 + rng.below((record - 100).min(400)) };
            let name = words[rng.below(8) as usize].as_bytes().to_vec();
            let now = (rng.below(5) > 0 || record < 500).then(|| FileState { meta, links: vec![(parent, name)] });
            state.apply(record, now);
        }
        let queries = [
            r"a\b",
            r"док\",
            r"ab\a",
            r"c:\a",
            "path:ba",
            "path:док !x",
            r"b\ba",
            "ab|док x",
            "*.txt",
            "a*b?.txt",
            "ext:txt",
            "ext:txt;rs",
            "!a",
            "size:>1kb a",
            "folder: path:aб",
            "<a b>|<c x>",
            r"c:\*док*.rs",
            r"a\ size:<500",
            "file: !ext:txt",
            r"!b\ ab",
            "audio:",
            "dm:<1980 x|c",
            "ab ba|rs|док",
            r"path:a\a|path:b",
            "x.txt|c.rs|док|ba|b.txt|aба",
        ];
        for text in queries {
            let query = Query::new(text);
            assert_eq!(query.problem, None, "{text}");
            let mut got: Vec<u32> = search(&[&state], &query)[0].iter(&state.base).collect();
            got.sort_unstable();
            let want: Vec<u32> = (0..state.entry_bound())
                .filter(|&e| state.is_live(e))
                .filter(|&e| {
                    let mut path = b"C:".to_vec();
                    path.extend(state.path(e));
                    query.expr.as_ref().unwrap().on_file(&Plain(&state, e, path))
                })
                .collect();
            assert_eq!(got, want, "{text}");
            assert!(!want.is_empty() || text == "audio:", "{text} is not a useful test");
        }
    }

    #[test]
    fn sees_overlay_changes() {
        let mut ix = index(&["keep.txt".into(), "gone.txt".into(), "old.txt".into()]);
        let file = |n: &str| Some(FileState { meta: Meta::default(), links: vec![(5, n.into())] });
        ix.apply(102, None);
        ix.apply(104, file("Новый.txt"));
        ix.apply(200, file("temp.txt"));
        ix.apply(200, file("added.txt"));
        let names = |q: &str| -> Vec<String> {
            let found = search(&[&ix], &Query::new(q));
            found[0].iter(&ix.base).map(|e| String::from_utf8(ix.name(e).to_vec()).unwrap()).collect()
        };
        assert_eq!(names("txt"), ["keep.txt", "added.txt", "Новый.txt"]);
        assert_eq!(names("НОВЫЙ"), ["Новый.txt"]);
        assert_eq!(names(""), ["keep.txt", "added.txt", "Новый.txt"]);
        assert!(names("gone").is_empty() && names("old").is_empty() && names("temp").is_empty());
    }
}
