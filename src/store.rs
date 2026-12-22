//! Saved indexes. Each volume has one immutable base file, mapped into memory, and one small
//! delta file holding the overlay. Both record the journal position they are valid for.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::bits::{Bits, Ranked};
use crate::column::{Column, Plain};
use crate::index::{FIRST_OF_NAME, Index, Meta};
use crate::mapped::MappedFile;
use crate::names::Names;
use crate::state::{Added, Overlay, State};

const BASE_MAGIC: u64 = u64::from_le_bytes(*b"ISSAIBS3");
const DELTA_MAGIC: u64 = u64::from_le_bytes(*b"ISSAIDL2");
const ALIGN: usize = 4096;
const SECTIONS: usize = 19;
/// Words before the sections in a base file's header.
const HEAD: usize = 7;

/// Where in a volume's history an index belongs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub journal: u64,
    pub usn: i64,
}

pub struct Store {
    dir: PathBuf,
    /// Keep loaded indexes as mapped files, rather than copying them to memory.
    map: bool,
}

/// Held to keep a second instance from using the same folder.
pub struct Lock(#[allow(dead_code)] File);

pub struct Loaded {
    pub state: State,
    pub position: Position,
    pub generation: u64,
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn checksum(bytes: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut lanes = [1u64, 2, 3, 4];
    let mut chunks = bytes.chunks_exact(32);
    for c in &mut chunks {
        for (lane, w) in lanes.iter_mut().zip(c.chunks_exact(8)) {
            let w = u64::from_le_bytes(w.try_into().unwrap());
            *lane = (lane.rotate_left(23) ^ w).wrapping_mul(K);
        }
    }
    let tail = chunks.remainder().iter().fold(bytes.len() as u64, |h, &b| (h ^ b as u64).wrapping_mul(K));
    lanes.iter().fold(tail, |h, &l| (h.rotate_left(17) ^ l).wrapping_mul(K))
}

impl Store {
    /// `dir` must already exist.
    pub fn new(dir: PathBuf, map: bool) -> Self {
        Self { dir, map }
    }

    pub fn lock(dir: &Path) -> io::Result<Lock> {
        let file = OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).open(dir.join("lock"));
        file.map(Lock).map_err(|e| io::Error::new(e.kind(), format!("another issai is using {}: {e}", dir.display())))
    }

    fn base_path(&self, serial: u64, generation: u64) -> PathBuf {
        self.dir.join(format!("{serial:016x}.{generation:x}.base"))
    }

    fn delta_path(&self, serial: u64) -> PathBuf {
        self.dir.join(format!("{serial:016x}.delta"))
    }

    /// Where to keep what happened on the volume over time.
    pub fn history_path(&self, serial: u64) -> PathBuf {
        self.dir.join(format!("{serial:016x}.history"))
    }

    /// Writes a new base generation and returns it loaded.
    pub fn save_base(&self, serial: u64, index: &Index, position: Position) -> io::Result<Loaded> {
        let generation = self.generations(serial)?.last().map_or(1, |g| g + 1);
        let path = self.base_path(serial, generation);
        write_atomically(&path, |f| write_base(f, serial, generation, index, position))?;
        let (index, ..) = read_base(&path, self.map)?;
        Ok(Loaded { state: State::new(index), position, generation })
    }

    /// Deletes superseded base files. Files that are still mapped are left for next time.
    pub fn remove_old(&self, serial: u64, keep: u64) {
        for g in self.generations(serial).unwrap_or_default() {
            if g != keep {
                let _ = fs::remove_file(self.base_path(serial, g));
            }
        }
    }

    /// Deletes indexes of any other volume.
    pub fn remove_foreign(&self, serial: u64) -> io::Result<usize> {
        let own = format!("{serial:016x}.");
        let mut removed = 0;
        for item in fs::read_dir(&self.dir)? {
            let item = item?;
            let name = item.file_name().to_string_lossy().into_owned();
            let is_index = [".base", ".delta", ".history", ".tmp"].iter().any(|e| name.ends_with(e))
                && name.get(..16).is_some_and(|s| s.bytes().all(|b| b.is_ascii_hexdigit()));
            if is_index && !name.starts_with(&own) {
                fs::remove_file(item.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Deletes a volume's index.
    pub fn remove(&self, serial: u64) {
        self.remove_old(serial, 0);
        let _ = fs::remove_file(self.delta_path(serial));
        let _ = fs::remove_file(self.history_path(serial));
    }

    pub fn save_delta(&self, serial: u64, generation: u64, overlay: &Overlay, position: Position) -> io::Result<()> {
        let body = encode_overlay(overlay);
        write_atomically(&self.delta_path(serial), |f| {
            let head = [DELTA_MAGIC, generation, position.journal, position.usn as u64, checksum(&body)];
            for v in head {
                f.write_all(&v.to_le_bytes())?;
            }
            f.write_all(&body)
        })
    }

    /// The newest usable index of a volume. Damaged files are ignored.
    pub fn load(&self, serial: u64) -> Option<Loaded> {
        let generation = *self.generations(serial).ok()?.last()?;
        let (index, base_serial, base_generation, position) =
            read_base(&self.base_path(serial, generation), self.map).ok()?;
        if (base_serial, base_generation) != (serial, generation) {
            return None;
        }
        let mut loaded = Loaded { state: State::new(index), position, generation };
        if let Some((overlay, position)) = self.load_delta(serial, generation, &loaded.state.base) {
            loaded.state.overlay = overlay;
            // It may have been saved by a version that did not.
            loaded.state.hide_root();
            loaded.position = position;
        }
        Some(loaded)
    }

    fn load_delta(&self, serial: u64, generation: u64, base: &Index) -> Option<(Overlay, Position)> {
        let bytes = fs::read(self.delta_path(serial)).ok()?;
        let (head, body) = bytes.split_at_checked(40)?;
        let v: Vec<u64> = head.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        if v[0] != DELTA_MAGIC || v[1] != generation || v[4] != checksum(body) {
            return None;
        }
        let overlay = decode_overlay(body, base)?;
        Some((overlay, Position { journal: v[2], usn: v[3] as i64 }))
    }

    /// Existing base generations, oldest first.
    fn generations(&self, serial: u64) -> io::Result<Vec<u64>> {
        let prefix = format!("{serial:016x}.");
        let mut out = Vec::new();
        for item in fs::read_dir(&self.dir)? {
            let name = item?.file_name();
            let generation = name
                .to_str()
                .and_then(|n| n.strip_prefix(&prefix)?.strip_suffix(".base"))
                .and_then(|g| u64::from_str_radix(g, 16).ok());
            out.extend(generation);
        }
        out.sort_unstable();
        Ok(out)
    }
}

pub fn write_atomically(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    let written = File::create(&temp).and_then(|mut f| {
        write(&mut f)?;
        f.sync_all()
    });
    // What was written so far would fill up a disk that is full already.
    written.and_then(|_| fs::rename(&temp, path)).inspect_err(|_| drop(fs::remove_file(&temp)))
}

fn write_base(f: &mut File, serial: u64, generation: u64, ix: &Index, position: Position) -> io::Result<()> {
    let frequency: Vec<u8> = ix.names.frequency.iter().flat_map(|v| v.to_le_bytes()).collect();
    let sections: [&[u8]; SECTIONS] = [
        ix.present.bits.0.as_bytes(),
        ix.present.ranks.as_bytes(),
        ix.parent.as_bytes(),
        ix.name.as_bytes(),
        ix.modified.as_bytes(),
        ix.size.as_bytes(),
        ix.dirs.0.as_bytes(),
        ix.big_entries.as_bytes(),
        ix.big_sizes.as_bytes(),
        ix.unallocated.0.as_bytes(),
        ix.odd.0.as_bytes(),
        ix.odd_entries.as_bytes(),
        ix.odd_allocated.as_bytes(),
        ix.extra_records.as_bytes(),
        ix.order.as_bytes(),
        ix.order_starts.as_bytes(),
        ix.names.arena.as_bytes(),
        ix.names.blocks.as_bytes(),
        &frequency,
    ];
    let mut head =
        vec![BASE_MAGIC, serial, generation, position.journal, position.usn as u64, ix.names.count as u64, ix.cluster];
    assert_eq!(head.len(), HEAD);
    let mut offset = ALIGN;
    for s in sections {
        f.seek(SeekFrom::Start(offset as u64))?;
        // Large single writes would pin the whole section in the system cache at once.
        for part in s.chunks(4 << 20) {
            f.write_all(part)?;
        }
        head.extend([offset as u64, s.len() as u64, checksum(s)]);
        offset = (offset + s.len()).next_multiple_of(ALIGN);
    }
    f.set_len(offset as u64)?;
    let mut head: Vec<u8> = head.iter().flat_map(|v| v.to_le_bytes()).collect();
    head.extend(checksum(&head).to_le_bytes());
    assert!(head.len() <= ALIGN);
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&head)
}

fn read_base(path: &Path, map: bool) -> io::Result<(Index, u64, u64, Position)> {
    // Sharing delete lets a superseded file be removed while it is still mapped elsewhere.
    let file = Arc::new(MappedFile::open(&File::open(path)?)?);
    const WORDS: usize = HEAD + 3 * SECTIONS;
    let head = file.bytes().get(..WORDS * 8 + 8).ok_or_else(|| bad("truncated"))?;
    let w: Vec<u64> = head.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
    if w[0] != BASE_MAGIC || w[WORDS] != checksum(&head[..WORDS * 8]) {
        return Err(bad("bad header"));
    }
    for s in w[HEAD..WORDS].chunks_exact(3) {
        let bytes = file.bytes().get(s[0] as usize..).and_then(|b| b.get(..s[1] as usize));
        if bytes.is_none_or(|b| checksum(b) != s[2]) {
            return Err(bad("bad section"));
        }
    }
    let mut next = w[HEAD..WORDS].chunks_exact(3);
    fn column<'a, T: Plain>(
        (file, map): (&Arc<MappedFile>, bool),
        sections: &mut impl Iterator<Item = &'a [u64]>,
    ) -> io::Result<Column<T>> {
        let s = sections.next().ok_or_else(|| bad("missing section"))?;
        let mapped = Column::mapped(file, s[0] as usize, s[1] as usize).ok_or_else(|| bad("bad section"))?;
        Ok(if map { mapped } else { Column::copied(&mapped) })
    }
    let source = (&file, map);
    let index = Index {
        present: Ranked { bits: Bits(column(source, &mut next)?), ranks: column(source, &mut next)? },
        parent: column(source, &mut next)?,
        name: column(source, &mut next)?,
        modified: column(source, &mut next)?,
        size: column(source, &mut next)?,
        dirs: Bits(column(source, &mut next)?),
        big_entries: column(source, &mut next)?,
        big_sizes: column(source, &mut next)?,
        unallocated: Bits(column(source, &mut next)?),
        odd: Bits(column(source, &mut next)?),
        odd_entries: column(source, &mut next)?,
        odd_allocated: column(source, &mut next)?,
        cluster: w[6].max(1),
        extra_records: column(source, &mut next)?,
        order: column(source, &mut next)?,
        order_starts: column(source, &mut next)?,
        names: Names {
            arena: column(source, &mut next)?,
            blocks: column(source, &mut next)?,
            count: w[5] as usize,
            frequency: {
                let f: Column<u32> = column(source, &mut next)?;
                Box::new(f[..].try_into().map_err(|_| bad("bad histogram"))?)
            },
        },
        stats: Default::default(),
    };
    // Versions before 0.8.3 could count a name that no file has, which shifts all that follow it.
    if index.order.iter().filter(|&e| e & FIRST_OF_NAME != 0).count() != index.names.count {
        return Err(bad("names without files"));
    }
    Ok((index, w[1], w[2], Position { journal: w[3], usn: w[4] as i64 }))
}

fn put_meta(out: &mut Vec<u8>, m: Meta) {
    out.extend(m.modified.to_le_bytes());
    out.extend((m.size << 1 | m.is_dir as u64).to_le_bytes());
    out.extend(m.allocated.to_le_bytes());
}

fn encode_overlay(o: &Overlay) -> Vec<u8> {
    let mut out = Vec::new();
    let dead: Vec<u32> = o.dead.iter().collect();
    for n in [o.patches.len(), dead.len(), o.added.len() - o.superseded] {
        out.extend((n as u32).to_le_bytes());
    }
    for (record, meta) in &o.patches {
        out.extend(record.to_le_bytes());
        put_meta(&mut out, *meta);
    }
    for d in dead {
        out.extend(d.to_le_bytes());
    }
    for (i, a) in (0..).zip(&o.added) {
        if a.record != u32::MAX {
            let name = o.name(i);
            for v in [a.record, a.parent, name.len() as u32] {
                out.extend(v.to_le_bytes());
            }
            put_meta(&mut out, a.meta);
            out.extend_from_slice(name);
        }
    }
    out
}

fn decode_overlay(body: &[u8], base: &Index) -> Option<Overlay> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn u32(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        fn meta(&mut self) -> Option<Meta> {
            let modified = self.u32()?;
            let packed = u64::from_le_bytes(self.take(8)?.try_into().ok()?);
            let allocated = u64::from_le_bytes(self.take(8)?.try_into().ok()?);
            Some(Meta { modified, size: packed >> 1, allocated, is_dir: packed & 1 != 0 })
        }
    }
    let mut r = Reader(body);
    let (patches, dead, added) = (r.u32()?, r.u32()?, r.u32()?);
    let mut o = Overlay::default();
    for _ in 0..patches {
        let record = r.u32()?;
        o.patches.insert(record, r.meta()?);
    }
    for _ in 0..dead {
        o.dead.set(r.u32().filter(|&e| (e as usize) < base.len())?);
    }
    for _ in 0..added {
        let (record, parent, len) = (r.u32()?, r.u32()?, r.u32()?);
        let meta = r.meta()?;
        let name = o.names.len() as u32;
        o.names.extend_from_slice(r.take(len as usize)?);
        o.names.push(0);
        o.added.push(Added { record, parent, name, meta, next: u32::MAX });
    }
    o.restore(base);
    Some(o)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::tests::{Model, Rng, build, check, mutate, random_file};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("issai-test-{}-{name}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const AT: Position = Position { journal: 9, usn: 1234 };

    #[test]
    fn base_and_delta_round_trip() {
        let dir = TempDir::new("roundtrip");
        let store = Store::new(dir.0.clone(), true);
        let mut rng = Rng(42);
        let mut model: Model = (0..200).map(|_| (rng.below(300), random_file(&mut rng))).collect();
        let mut live = store.save_base(7, &build(&model), AT).unwrap();
        check(&live.state, &model);

        mutate(&mut live.state, &mut model, &mut rng, 500);
        let later = Position { usn: 5678, ..AT };
        store.save_delta(7, live.generation, &live.state.overlay, later).unwrap();
        let again = store.load(7).unwrap();
        assert_eq!(again.position, later);
        check(&again.state, &model);

        // Compacting makes a new generation, which the old delta must not apply to.
        let next = store.save_base(7, &again.state.compact(), Position { usn: 9999, ..AT }).unwrap();
        check(&next.state, &model);
        drop((live, again));
        store.remove_old(7, next.generation);
        let last = store.load(7).unwrap();
        assert_eq!(last.position.usn, 9999);
        check(&last.state, &model);
        assert!(store.load(8).is_none());
        drop((next, last));
    }

    #[test]
    fn unmapped_indexes_leave_no_file_open() {
        let dir = TempDir::new("copied");
        let store = Store::new(dir.0.clone(), false);
        let mut rng = Rng(6);
        let model: Model = (0..100).map(|_| (rng.below(300), random_file(&mut rng))).collect();
        let saved = store.save_base(7, &build(&model), AT).unwrap();
        let loaded = store.load(7).unwrap();
        // Windows refuses to delete a file that is still mapped.
        fs::remove_file(store.base_path(7, 1)).unwrap();
        check(&saved.state, &model);
        check(&loaded.state, &model);
    }

    #[test]
    fn removes_only_other_volumes() {
        let dir = TempDir::new("foreign");
        let store = Store::new(dir.0.clone(), false);
        for serial in [7, 8] {
            let saved = store.save_base(serial, &build(&Model::new()), AT).unwrap();
            store.save_delta(serial, 1, &saved.state.overlay, AT).unwrap();
        }
        fs::write(dir.0.join("log.txt"), "x").unwrap();
        fs::write(dir.0.join("drives.txt"), "x").unwrap();
        assert_eq!(store.remove_foreign(7).unwrap(), 2);
        assert!(store.load(7).is_some() && store.load(8).is_none());
        store.remove(7);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
    }

    #[test]
    fn rejects_damage() {
        let dir = TempDir::new("damage");
        let store = Store::new(dir.0.clone(), true);
        let mut rng = Rng(5);
        let model: Model = (0..100).map(|_| (rng.below(300), random_file(&mut rng))).collect();
        drop(store.save_base(7, &build(&model), AT).unwrap());
        let path = store.base_path(7, 1);
        let good = fs::read(&path).unwrap();
        for at in [0, 20, 100, ALIGN, ALIGN * 3 + 1, ALIGN * 11 + 5] {
            let mut damaged = good.clone();
            damaged[at] ^= 0x40;
            fs::write(&path, &damaged).unwrap();
            assert!(store.load(7).is_none(), "byte {at}");
        }
        fs::write(&path, &good[..good.len() / 2]).unwrap();
        assert!(store.load(7).is_none());
    }

    /// 0.1.3 marked its files differently. They are valid otherwise, but not used.
    #[test]
    fn replaces_those_of_older_versions() {
        let dir = TempDir::new("older");
        let store = Store::new(dir.0.clone(), true);
        let mut rng = Rng(3);
        let model: Model = (0..100).map(|_| (rng.below(300), random_file(&mut rng))).collect();
        let old = store.save_base(7, &build(&model), AT).unwrap();
        store.save_delta(7, old.generation, &old.state.overlay, AT).unwrap();
        drop(old);
        let path = store.base_path(7, 1);
        let mut bytes = fs::read(&path).unwrap();
        bytes[..8].copy_from_slice(b"ISSAIBS2");
        let end = (HEAD + 3 * SECTIONS) * 8;
        let sum = checksum(&bytes[..end]).to_le_bytes();
        bytes[end..end + 8].copy_from_slice(&sum);
        fs::write(&path, bytes).unwrap();
        let mut delta = fs::read(store.delta_path(7)).unwrap();
        delta[..8].copy_from_slice(b"ISSAIDL1");
        fs::write(store.delta_path(7), delta).unwrap();
        assert!(store.load(7).is_none());

        // After the drive is scanned again.
        let new = store.save_base(7, &build(&model), Position { usn: 5678, ..AT }).unwrap();
        store.remove_old(7, new.generation);
        assert!(!path.exists());
        drop(new);
        let loaded = store.load(7).unwrap();
        assert_eq!((loaded.generation, loaded.position.usn), (2, 5678));
        check(&loaded.state, &model);
    }

    #[test]
    fn only_one_instance() {
        let dir = TempDir::new("lock");
        let first = Store::lock(&dir.0).unwrap();
        assert!(Store::lock(&dir.0).is_err());
        drop(first);
        assert!(Store::lock(&dir.0).is_ok());
    }
}
