//! Remembers what was picked, and after typing what, so that it comes first the next time.
//!
//! Neither names nor what was typed are written down: only a number for each, made with a key of
//! this user in a way that cannot be turned back.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::ptr::null;

use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_SHA256_ALG_HANDLE, BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, BCryptHash,
};

const MAGIC: &[u8; 8] = b"issaiL01";
const MOST_ITEMS: usize = 2000;
const MOST_TYPED: usize = 1500;
/// In this many days, a pick counts half.
const HALF_LIFE: f32 = 30.0;
/// What is left of the others' share when something else is picked after typing the same.
const CHANGED_MIND: f32 = 0.6;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Weight {
    value: f32,
    /// In seconds since 1970.
    last: u32,
}

impl Weight {
    fn at(self, now: u32) -> f32 {
        let days = now.saturating_sub(self.last) as f32 / 86_400.0;
        self.value * 0.5f32.powf(days / HALF_LIFE)
    }

    fn add(&mut self, more: f32, now: u32) {
        *self = Weight { value: self.at(now) + more, last: now };
    }
}

pub struct Memory {
    key: [u8; 16],
    items: HashMap<u64, Weight>,
    /// What was picked after typing something.
    typed: HashMap<u64, Vec<(u64, Weight)>>,
    path: Option<PathBuf>,
}

impl Memory {
    /// `None` keeps it in memory only.
    pub fn load(path: Option<PathBuf>) -> Self {
        let saved = path.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|b| Self::parse(&b));
        let mut memory = saved.unwrap_or_else(|| {
            let mut key = [0; 16];
            unsafe { BCryptGenRandom(std::ptr::null_mut(), key.as_mut_ptr(), 16, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
            Self { key, items: HashMap::new(), typed: HashMap::new(), path: None }
        });
        memory.path = path;
        memory
    }

    /// The number something is remembered by.
    pub fn id(&self, what: &str) -> u64 {
        let mut out = [0u8; 32];
        let text = what.to_lowercase();
        let bytes = [&self.key[..], text.as_bytes()].concat();
        unsafe {
            BCryptHash(BCRYPT_SHA256_ALG_HANDLE, null(), 0, bytes.as_ptr(), bytes.len() as u32, out.as_mut_ptr(), 32)
        };
        u64::from_le_bytes(out[..8].try_into().expect("eight bytes"))
    }

    fn typed_id(&self, typed: &str) -> u64 {
        self.id(&format!("typed|{}", typed.split_whitespace().collect::<Vec<_>>().join(" ")))
    }

    /// How much something is used, from 0.
    pub fn used(&self, item: u64, now: u32) -> f32 {
        self.items.get(&item).map_or(0.0, |w| w.at(now))
    }

    /// What was picked after typing this before, each with how likely it is meant again.
    pub fn meant(&self, typed: &str, now: u32) -> HashMap<u64, f32> {
        let Some(all) = self.typed.get(&self.typed_id(typed)) else { return HashMap::new() };
        let total: f32 = all.iter().map(|(_, w)| w.at(now)).sum();
        all.iter().map(|(id, w)| (*id, w.at(now) / (total + 0.4))).collect()
    }

    pub fn picked(&mut self, typed: &str, item: u64, now: u32) {
        self.items.entry(item).or_insert(Weight { value: 0.0, last: now }).add(1.0, now);
        let typed: Vec<char> = typed.trim().chars().collect();
        for n in 1..=typed.len().min(40) {
            let part: String = typed[..n].iter().collect();
            if part.ends_with(char::is_whitespace) {
                continue;
            }
            // Next time it may take fewer letters.
            let more = if n == typed.len() { 1.0 } else { 0.25 + 0.5 * n as f32 / typed.len() as f32 };
            let all = self.typed.entry(self.typed_id(&part)).or_default();
            all.iter_mut()
                .filter(|(id, _)| *id != item)
                .for_each(|(_, w)| w.value *= 1.0 - (1.0 - CHANGED_MIND) * more);
            match all.iter_mut().find(|(id, _)| *id == item) {
                Some((_, w)) => w.add(more, now),
                None => all.push((item, Weight { value: more, last: now })),
            }
            all.retain(|(_, w)| w.at(now) > 0.02);
        }
        self.shrink(now);
    }

    /// It should not come up because of earlier picks anymore.
    pub fn forget(&mut self, item: u64) {
        self.items.remove(&item);
        self.typed.values_mut().for_each(|all| all.retain(|(id, _)| *id != item));
        self.typed.retain(|_, all| !all.is_empty());
    }

    fn shrink(&mut self, now: u32) {
        let least = |mut values: Vec<f32>, most: usize| {
            values.sort_by(|a, b| b.total_cmp(a));
            values.get(most).copied().unwrap_or(-1.0)
        };
        if self.items.len() > MOST_ITEMS {
            let least = least(self.items.values().map(|w| w.at(now)).collect(), MOST_ITEMS * 9 / 10);
            self.items.retain(|_, w| w.at(now) > least);
        }
        if self.typed.len() > MOST_TYPED {
            let sum = |all: &[(u64, Weight)]| all.iter().map(|(_, w)| w.at(now)).sum::<f32>();
            let least = least(self.typed.values().map(|all| sum(all)).collect(), MOST_TYPED * 9 / 10);
            self.typed.retain(|_, all| sum(all) > least);
        }
    }

    pub fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, self.bytes())?;
        std::fs::rename(temp, path)
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = [&MAGIC[..], &self.key].concat();
        let put = |out: &mut Vec<u8>, id: u64, w: &Weight| {
            out.extend(id.to_le_bytes());
            out.extend(w.value.to_le_bytes());
            out.extend(w.last.to_le_bytes());
        };
        out.extend((self.items.len() as u32).to_le_bytes());
        self.items.iter().for_each(|(id, w)| put(&mut out, *id, w));
        out.extend((self.typed.len() as u32).to_le_bytes());
        for (id, all) in &self.typed {
            out.extend(id.to_le_bytes());
            out.extend((all.len() as u32).to_le_bytes());
            all.iter().for_each(|(id, w)| put(&mut out, *id, w));
        }
        out
    }

    /// `None` if it is damaged, after which it starts anew.
    fn parse(bytes: &[u8]) -> Option<Self> {
        struct Reader<'a>(&'a [u8]);
        impl Reader<'_> {
            fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
                let (head, rest) = self.0.split_first_chunk::<N>()?;
                self.0 = rest;
                Some(*head)
            }
            fn count(&mut self) -> Option<u32> {
                self.take().map(u32::from_le_bytes)
            }
            fn weight(&mut self) -> Option<(u64, Weight)> {
                let id = u64::from_le_bytes(self.take()?);
                let value = f32::from_le_bytes(self.take()?);
                let last = u32::from_le_bytes(self.take()?);
                (value.is_finite() && value >= 0.0).then_some((id, Weight { value, last }))
            }
        }
        let mut r = Reader(bytes);
        if &r.take::<8>()? != MAGIC {
            return None;
        }
        let key = r.take()?;
        let items = (0..r.count()?).map(|_| r.weight()).collect::<Option<_>>()?;
        let typed = (0..r.count()?)
            .map(|_| {
                let id = u64::from_le_bytes(r.take()?);
                Some((id, (0..r.count()?).map(|_| r.weight()).collect::<Option<_>>()?))
            })
            .collect::<Option<_>>()?;
        Some(Self { key, items, typed, path: None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u32 = 86_400;
    const NOW: u32 = 1_800_000_000;

    #[test]
    fn learns_what_is_meant() {
        let mut m = Memory::load(None);
        let (blender, blend) = (m.id("app|blender"), m.id("app|blend"));
        assert!(m.meant("bl", NOW).is_empty());
        m.picked("ble", blender, NOW);
        // Also with less typed, but less surely.
        let sure = |m: &Memory, typed: &str, id| m.meant(typed, NOW).get(&id).copied().unwrap_or(0.0);
        assert!(sure(&m, "ble", blender) > sure(&m, "bl", blender) && sure(&m, "b", blender) > 0.3);
        assert_eq!(sure(&m, "BLE ", blender), sure(&m, "ble", blender));
        assert_eq!(sure(&m, "blen", blender), 0.0);
        // Minds change, and it follows.
        m.picked("ble", blend, NOW);
        assert!(sure(&m, "ble", blend) > sure(&m, "ble", blender));
        (0..3).for_each(|_| m.picked("ble", blender, NOW));
        assert!(sure(&m, "ble", blender) > sure(&m, "ble", blend));
        m.forget(blender);
        assert_eq!((sure(&m, "ble", blender), m.used(blender, NOW)), (0.0, 0.0));
        assert!(sure(&m, "ble", blend) > 0.0);
    }

    #[test]
    fn forgets_slowly() {
        let mut m = Memory::load(None);
        let id = m.id("x");
        m.picked("", id, NOW);
        assert!((m.used(id, NOW + 30 * DAY) - 0.5).abs() < 0.01);
        assert!(m.typed.is_empty());
        for i in 0..4000u32 {
            let id = m.id(&i.to_string());
            m.picked(&format!("{i}"), id, NOW + i);
        }
        assert!(m.items.len() <= MOST_ITEMS && m.typed.len() <= MOST_TYPED);
        let last = m.id("3999");
        assert!(m.used(last, NOW + 4000) > 0.9);
    }

    #[test]
    fn keeps_no_names() {
        let path = std::env::temp_dir().join(format!("issai-learn-{}.dat", std::process::id()));
        let mut m = Memory::load(Some(path.clone()));
        let id = m.id(r"file|C:\secret plans.txt");
        m.picked("secret", id, NOW);
        m.save().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.windows(6).any(|w| w.eq_ignore_ascii_case(b"secret")));
        let again = Memory::load(Some(path.clone()));
        assert_eq!((again.id(r"FILE|C:\Secret plans.txt"), again.used(id, NOW)), (id, 1.0));
        assert!(again.meant("sec", NOW)[&id] > 0.0);
        // Someone else's numbers are different.
        assert_ne!(Memory::load(None).id("x"), again.id("x"));
        // Damaged: starts anew.
        for cut in [0, 5, 20, bytes.len() - 1] {
            assert!(Memory::parse(&bytes[..cut]).is_none());
        }
        std::fs::remove_file(path).unwrap();
    }
}
