//! Ranks folders by path, for sorting results by path without building any paths.

use crate::fold;
use crate::index::ROOT_RECORD;
use crate::state::State;

const UNSEEN: u32 = 0;
const SEEN: u32 = u32::MAX;

/// Ranks of the folders that were asked for. Folders sort by their parent's path, then by name,
/// so a folder's contents come right after it.
pub struct Ranks {
    by_record: Vec<u32>,
    /// One more than the highest rank.
    pub count: u32,
}

struct Folder {
    parent: u32,
    /// Orders names within a parent, except that new names may tie with each other.
    key: u32,
    record: u32,
}

impl Ranks {
    pub fn new(state: &State, parents: impl Iterator<Item = u32>) -> Self {
        let added = state.overlay.by_record.keys().max().map_or(0, |r| *r as usize + 1);
        let len = (state.base.present.bits.0.len() * 64).max(added);
        let mut by_record = vec![UNSEEN; len];
        let mut folders: Vec<Folder> = Vec::new();
        let mut roots: Vec<u32> = Vec::new();
        for record in parents {
            let mut at = record;
            // Everything above a folder seen before has been seen too.
            while by_record.get(at as usize) == Some(&UNSEEN) {
                by_record[at as usize] = SEEN;
                match state.entry_of(at).filter(|_| at != ROOT_RECORD) {
                    Some(e) => {
                        let parent = state.parent(e);
                        folders.push(Folder { parent, key: name_key(state, e), record: at });
                        if by_record.get(parent as usize).is_none() {
                            roots.push(at);
                        }
                        at = parent;
                    }
                    None => {
                        roots.push(at);
                        break;
                    }
                }
            }
        }
        let name = |record| state.entry_of(record).map_or(&b""[..], |e| state.name(e));
        folders.sort_unstable_by(|a, b| {
            let keys = (a.parent, a.key).cmp(&(b.parent, b.key));
            keys.then_with(|| fold::compare(name(a.record), name(b.record)))
        });

        let mut count = 1;
        // The root of the drive first, then anything that has lost its parent.
        roots.sort_unstable_by_key(|&r| (r != ROOT_RECORD, r));
        let mut stack: Vec<u32> = roots.into_iter().rev().collect();
        while let Some(record) = stack.pop() {
            if by_record[record as usize] != SEEN {
                continue;
            }
            by_record[record as usize] = count;
            count += 1;
            let lo = folders.partition_point(|f| f.parent < record);
            let hi = lo + folders[lo..].partition_point(|f| f.parent == record);
            stack.extend(folders[lo..hi].iter().rev().map(|f| f.record));
        }
        // Whatever is left is part of a cycle seen mid-update.
        by_record.iter_mut().filter(|r| **r == SEEN).for_each(|r| *r = 0);
        Self { by_record, count }
    }

    pub fn get(&self, record: u32) -> u32 {
        self.by_record.get(record as usize).copied().unwrap_or(0)
    }
}

/// Known names have even keys in name order; a new name gets the odd key between its neighbours.
fn name_key(state: &State, entry: u32) -> u32 {
    let names = &state.base.names;
    if let Some(ordinal) = state.base_ordinal(entry) {
        return ordinal * 2 + 1;
    }
    let name = state.name(entry);
    let (mut lo, mut hi) = (0, names.len() as u32);
    while lo < hi {
        let middle = (lo + hi) / 2;
        if fold::compare(names.get(middle), name).is_lt() {
            lo = middle + 1;
        } else {
            hi = middle;
        }
    }
    if lo < names.len() as u32 && names.get(lo) == name { lo * 2 + 1 } else { lo * 2 }
}
