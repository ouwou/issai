//! Bit sets, including one with rank/select for mapping sparse ids to dense positions.

use crate::column::Column;

#[derive(Default)]
pub struct Bits(pub Column<u64>);

impl Bits {
    pub fn set(&mut self, i: u32) {
        let word = i as usize / 64;
        while self.0.len() <= word {
            self.0.push(0);
        }
        self.0[word] |= 1 << (i % 64);
    }

    pub fn clear(&mut self, i: u32) {
        if let Some(w) = self.0.get_mut(i as usize / 64) {
            *w &= !(1 << (i % 64));
        }
    }

    pub fn get(&self, i: u32) -> bool {
        self.0.get(i as usize / 64).is_some_and(|w| w >> (i % 64) & 1 != 0)
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().enumerate().flat_map(|(i, &w)| {
            let mut w = w;
            std::iter::from_fn(move || {
                (w != 0).then(|| {
                    let bit = w.trailing_zeros();
                    w &= w - 1;
                    i as u32 * 64 + bit
                })
            })
        })
    }
}

const WORDS_PER_BLOCK: usize = 8;

#[derive(Default)]
pub struct Ranked {
    pub bits: Bits,
    /// Number of set bits before each block.
    pub ranks: Column<u32>,
}

impl Ranked {
    pub fn new(bits: Bits) -> Self {
        let mut ranks = Column::default();
        let mut total = 0;
        for block in bits.0.chunks(WORDS_PER_BLOCK) {
            ranks.push(total);
            total += block.iter().map(|w| w.count_ones()).sum::<u32>();
        }
        Self { bits, ranks }
    }

    /// Position of `i` among the set bits, if it is set.
    pub fn rank(&self, i: u32) -> Option<u32> {
        if !self.bits.get(i) {
            return None;
        }
        let word = i as usize / 64;
        let block = word / WORDS_PER_BLOCK;
        let whole: u32 = self.bits.0[block * WORDS_PER_BLOCK..word].iter().map(|w| w.count_ones()).sum();
        let part = (self.bits.0[word] & ((1u64 << (i % 64)) - 1)).count_ones();
        Some(self.ranks[block] + whole + part)
    }

    /// The `n`th set bit. `n` must be smaller than the number of set bits.
    pub fn select(&self, n: u32) -> u32 {
        let block = self.ranks.partition_point(|&r| r <= n) - 1;
        let mut left = n - self.ranks[block];
        for (i, &w) in self.bits.0.iter().enumerate().skip(block * WORDS_PER_BLOCK) {
            let ones = w.count_ones();
            if left < ones {
                let mut w = w;
                for _ in 0..left {
                    w &= w - 1;
                }
                return i as u32 * 64 + w.trailing_zeros();
            }
            left -= ones;
        }
        unreachable!("select past the last set bit")
    }

    pub fn bytes(&self) -> usize {
        self.bits.0.bytes() + self.ranks.bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_and_select_are_inverse() {
        let set: Vec<u32> = (0..20_000u32).filter(|i| i % 7 == 3 || (5000..5600).contains(i)).collect();
        let mut bits = Bits::default();
        set.iter().for_each(|&i| bits.set(i));
        assert!(bits.iter().eq(set.iter().copied()));
        let r = Ranked::new(bits);
        for (n, &i) in set.iter().enumerate() {
            assert_eq!(r.rank(i), Some(n as u32));
            assert_eq!(r.select(n as u32), i);
        }
        assert_eq!(r.rank(4), None);
        assert_eq!(r.rank(1_000_000), None);
    }
}
