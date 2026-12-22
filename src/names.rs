//! Deduplicated, sorted name storage. Names are NUL-terminated (NTFS forbids NUL in names), so a
//! substring search can run over the whole arena without ever matching across two names.

use std::collections::HashSet;

use crate::column::Column;
use crate::fold;

const EMPTY: u32 = u32::MAX;
/// One offset is kept per this many names.
pub const BLOCK: usize = 16;
const SORT_THREADS: usize = 8;

fn hash(b: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h = b.len() as u64;
    let mut chunks = b.chunks_exact(8);
    for c in &mut chunks {
        h = (h.rotate_left(5) ^ u64::from_le_bytes(c.try_into().unwrap())).wrapping_mul(K);
    }
    for &x in chunks.remainder() {
        h = (h.rotate_left(5) ^ x as u64).wrapping_mul(K);
    }
    h ^ (h >> 32)
}

#[derive(Default)]
pub struct NameBuilder {
    arena: Column<u8>,
    /// Arena offset of each name, in arrival order.
    offsets: Column<u32>,
    /// Open-addressing table of arrival ids.
    table: Vec<u32>,
}

impl NameBuilder {
    fn get(&self, id: u32) -> &[u8] {
        let start = self.offsets[id as usize] as usize;
        let end = self.offsets.get(id as usize + 1).map_or(self.arena.len(), |&o| o as usize);
        &self.arena[start..end - 1]
    }

    /// Returns the arrival id of `name`.
    pub fn intern(&mut self, name: &[u8]) -> u32 {
        if (self.offsets.len() + 1) * 4 > self.table.len() * 3 {
            self.grow();
        }
        let mask = self.table.len() - 1;
        let mut slot = hash(name) as usize & mask;
        while self.table[slot] != EMPTY {
            let id = self.table[slot];
            if self.get(id) == name {
                return id;
            }
            slot = (slot + 1) & mask;
        }
        let id = self.offsets.len() as u32;
        let offset = u32::try_from(self.arena.len()).expect("names exceed 4 GiB");
        self.offsets.push(offset);
        self.arena.extend_from_slice(name);
        self.arena.push(0);
        self.table[slot] = id;
        id
    }

    fn grow(&mut self) {
        let size = (self.table.len() * 2).max(1024);
        self.table = Vec::new();
        self.table.resize(size, EMPTY);
        for id in 0..self.offsets.len() as u32 {
            let mut slot = hash(self.get(id)) as usize & (size - 1);
            while self.table[slot] != EMPTY {
                slot = (slot + 1) & (size - 1);
            }
            self.table[slot] = id;
        }
    }

    /// Sorts the names, without those that are `unused`. Also returns the map from arrival id to
    /// final ordinal.
    pub fn finish(mut self, unused: &HashSet<u32>) -> (Names, Vec<u32>) {
        self.table = Vec::new();
        let ids = (0..self.offsets.len() as u32).filter(|id| !unused.contains(id));
        let mut order: Vec<(u64, u32)> = ids.map(|id| (fold::sort_prefix(self.get(id)), id)).collect();
        let count = order.len();
        let by_name =
            |a: &(u64, u32), b: &(u64, u32)| a.0.cmp(&b.0).then_with(|| fold::compare(self.get(a.1), self.get(b.1)));
        std::thread::scope(|s| {
            for part in order.chunks_mut(count.div_ceil(SORT_THREADS).max(1)) {
                s.spawn(move || part.sort_unstable_by(by_name));
            }
        });
        // The stable sort detects the sorted runs and merges them.
        order.sort_by(by_name);

        let mut ordinals = vec![0; self.offsets.len()];
        let mut names = Names { count, ..Default::default() };
        for (ordinal, &(_, id)) in order.iter().enumerate() {
            if ordinal % BLOCK == 0 {
                names.blocks.push(names.arena.len() as u32);
            }
            names.arena.extend_from_slice(self.get(id));
            names.arena.push(0);
            ordinals[id as usize] = ordinal as u32;
        }
        for &b in names.arena.iter().step_by(13) {
            names.frequency[b as usize] += 1;
        }
        (names, ordinals)
    }
}

/// Names addressed by ordinal, in case-insensitive order.
pub struct Names {
    pub arena: Column<u8>,
    pub blocks: Column<u32>,
    pub count: usize,
    /// Sampled byte histogram, for choosing selective search anchors.
    pub frequency: Box<[u32; 256]>,
}

impl Default for Names {
    fn default() -> Self {
        Self { arena: Column::default(), blocks: Column::default(), count: 0, frequency: Box::new([0; 256]) }
    }
}

impl Names {
    pub fn get(&self, ordinal: u32) -> &[u8] {
        let mut rest = &self.arena[self.blocks[ordinal as usize / BLOCK] as usize..];
        for _ in 0..ordinal as usize % BLOCK {
            rest = &rest[name_len(rest) + 1..];
        }
        &rest[..name_len(rest)]
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// The raw bytes of a block range.
    pub fn block_bytes(&self, blocks: std::ops::Range<usize>) -> &[u8] {
        let at = |b: usize| self.blocks.get(b).map_or(self.arena.len(), |&o| o as usize);
        &self.arena[at(blocks.start)..at(blocks.end)]
    }

    pub fn bytes(&self) -> usize {
        self.arena.bytes() + self.blocks.bytes()
    }
}

fn name_len(b: &[u8]) -> usize {
    b.iter().position(|&x| x == 0).unwrap_or(b.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interns_sorts_and_round_trips() {
        let mut b = NameBuilder::default();
        let mut all: Vec<Vec<u8>> = (0..5000).map(|i| format!("File{}", i * 7919 % 5000).into_bytes()).collect();
        all.extend((0..=765).map(|n| vec![b'x'; n]));
        all.extend(["отчет", "ОТЧЕТ", "Ünïcode"].map(|s| s.as_bytes().to_vec()));
        let ids: Vec<u32> = all.iter().map(|s| b.intern(s)).collect();
        for (s, &id) in all.iter().zip(&ids) {
            assert_eq!(b.intern(s), id);
        }
        let (names, ordinals) = b.finish(&HashSet::new());
        assert_eq!(names.len(), all.len());
        for (s, &id) in all.iter().zip(&ids) {
            assert_eq!(names.get(ordinals[id as usize]), s);
        }
        for i in 1..names.len() as u32 {
            assert!(fold::compare(names.get(i - 1), names.get(i)).is_lt());
        }
    }
}
