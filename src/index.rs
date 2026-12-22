//! The in-memory index of one volume.
//!
//! Every file has one primary entry, stored in record order, so record numbers need no column:
//! a ranked bitmap maps them to positions. Additional hard links are appended after the primaries
//! and borrow the primary's metadata.

use std::collections::HashSet;
use std::time::Duration;

use crate::bits::{Bits, Ranked};
use crate::column::Column;
use crate::names::{NameBuilder, Names};

pub const ROOT_RECORD: u32 = 5;
const NO_NAME: u32 = u32::MAX;
pub const FIRST_OF_NAME: u32 = 1 << 31;
pub const ORDER_STEP: usize = 64;
/// Marks sizes stored in `big_sizes`.
const BIG: u32 = u32::MAX;
/// The usual NTFS cluster, assumed where nothing else is known.
pub const CLUSTER: u64 = 4096;

/// What a file of `size` bytes usually takes on disk.
pub fn usual_allocation(size: u64, cluster: u64) -> u64 {
    size.checked_next_multiple_of(cluster.max(1)).unwrap_or(u64::MAX)
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Meta {
    pub modified: u32,
    pub size: u64,
    /// Bytes taken on disk by all its data, which differs from `size` for files small enough to
    /// live in the MFT and for compressed, sparse and cloud files.
    pub allocated: u64,
    pub is_dir: bool,
}

#[derive(Clone, Copy)]
pub struct Link {
    pub record: u32,
    pub parent: u32,
    /// End of this name in the batch's name buffer; it starts where the previous one ended.
    pub name_end: u32,
}

/// Parsed contents of a range of records.
#[derive(Default)]
pub struct Batch {
    /// Sorted by record number.
    pub files: Vec<(u32, Meta)>,
    pub names: Vec<u8>,
    /// In the same order as `files`.
    pub links: Vec<Link>,
    /// Names and sizes that live in extension records, for files anywhere in the MFT.
    pub ext_names: Vec<u8>,
    pub ext_links: Vec<Link>,
    pub ext_sizes: Vec<(u32, u64)>,
    /// Allocation of data in extension records, to add to the owner's.
    pub ext_allocated: Vec<(u32, u64)>,
    /// Records that changed while being read.
    pub torn: Vec<u32>,
}

#[derive(Default)]
pub struct Stats {
    pub total: Duration,
    /// Time the reader thread spent inside disk reads.
    pub reading: Duration,
    /// Time spent sorting names and packing.
    pub finishing: Duration,
    pub mft_bytes: u64,
    pub mft_fragments: usize,
    /// Name bytes before deduplication.
    pub raw_name_bytes: u64,
}

pub struct Index {
    pub present: Ranked,
    /// Parent record and name ordinal: primaries in record order, then extra hard links.
    pub parent: Column<u32>,
    pub name: Column<u32>,
    /// Primaries only.
    pub modified: Column<u32>,
    pub size: Column<u32>,
    pub dirs: Bits,
    /// Entries with sizes that do not fit `size`, sorted, and those sizes.
    pub big_entries: Column<u32>,
    pub big_sizes: Column<u64>,
    /// Primaries that take nothing on disk although they have data: kept in the MFT, or in
    /// the cloud.
    pub unallocated: Bits,
    /// Primaries that take neither that nor their usual allocation; `odd_entries` lists them,
    /// sorted, and `odd_allocated` what they take.
    pub odd: Bits,
    pub odd_entries: Column<u32>,
    pub odd_allocated: Column<u64>,
    pub cluster: u64,
    /// Record of each extra hard link, sorted.
    pub extra_records: Column<u32>,
    /// Named entries in name order. The first entry of each name carries `FIRST_OF_NAME`.
    pub order: Column<u32>,
    /// Where every `ORDER_STEP`th name starts in `order`.
    pub order_starts: Column<u32>,
    pub names: Names,
    pub stats: Stats,
}

impl Index {
    pub fn len(&self) -> usize {
        self.name.len()
    }

    /// Where the entries of a name start in `order`.
    pub fn order_start(&self, ordinal: u32) -> usize {
        let mut at = self.order_starts[ordinal as usize / ORDER_STEP] as usize;
        for _ in 0..ordinal as usize % ORDER_STEP {
            at += 1;
            while self.order[at] & FIRST_OF_NAME == 0 {
                at += 1;
            }
        }
        at
    }

    /// Records of the primaries, in order.
    pub fn records(&self) -> impl Iterator<Item = u32> + '_ {
        self.present.bits.iter()
    }

    /// All entries of a record: its primary, then any extra hard links.
    pub fn entries_of(&self, record: u32) -> impl Iterator<Item = u32> + '_ {
        let primary = self.entry_of(record);
        let lo = self.extra_records.partition_point(|&r| r < record);
        let extras = self.extra_records[lo..].iter().take_while(move |&&r| r == record).count();
        let first = (self.primaries() + lo) as u32;
        primary.into_iter().chain(first..first + extras as u32)
    }

    pub fn has_name(&self, entry: u32) -> bool {
        (self.name[entry as usize] as usize) < self.names.len()
    }

    pub fn primaries(&self) -> usize {
        self.modified.len()
    }

    pub fn file_count(&self) -> usize {
        self.primaries()
    }

    pub fn dir_count(&self) -> usize {
        (0..self.primaries() as u32).filter(|&e| self.dirs.get(e)).count()
    }

    /// The primary entry of a record.
    pub fn entry_of(&self, record: u32) -> Option<u32> {
        self.present.rank(record)
    }

    pub fn record_of(&self, entry: u32) -> u32 {
        match (entry as usize).checked_sub(self.primaries()) {
            Some(extra) => self.extra_records[extra],
            None => self.present.select(entry),
        }
    }

    fn primary(&self, entry: u32) -> u32 {
        if (entry as usize) < self.primaries() {
            return entry;
        }
        self.entry_of(self.record_of(entry)).expect("extra links always have a primary")
    }

    pub fn name(&self, entry: u32) -> &[u8] {
        let ordinal = self.name[entry as usize];
        if (ordinal as usize) < self.names.len() { self.names.get(ordinal) } else { b"" }
    }

    pub fn parent(&self, entry: u32) -> u32 {
        self.parent[entry as usize]
    }

    pub fn meta(&self, entry: u32) -> Meta {
        let p = self.primary(entry);
        let size = match self.size[p as usize] {
            BIG => {
                let i = self.big_entries.binary_search(&p).expect("BIG sizes are listed");
                self.big_sizes[i]
            }
            small => small as u64,
        };
        let allocated = if self.unallocated.get(p) {
            0
        } else if self.odd.get(p) {
            let i = self.odd_entries.binary_search(&p).expect("odd entries are listed");
            self.odd_allocated[i]
        } else {
            usual_allocation(size, self.cluster)
        };
        Meta { modified: self.modified[p as usize], size, allocated, is_dir: self.dirs.get(p) }
    }

    /// Whether `entry` is the one entry of its file that counts its size, which every file has
    /// one of however many hard links it has.
    pub fn is_primary(&self, entry: u32) -> bool {
        (entry as usize) < self.primaries()
    }

    pub fn heap_bytes(&self) -> usize {
        self.present.bytes()
            + self.parent.bytes()
            + self.name.bytes()
            + self.modified.bytes()
            + self.size.bytes()
            + self.dirs.0.bytes()
            + self.big_entries.bytes()
            + self.big_sizes.bytes()
            + self.unallocated.0.bytes()
            + self.odd.0.bytes()
            + self.odd_entries.bytes()
            + self.odd_allocated.bytes()
            + self.extra_records.bytes()
            + self.order.bytes()
            + self.order_starts.bytes()
            + self.names.bytes()
    }
}

pub struct Builder {
    cluster: u64,
    present: Bits,
    last_record: Option<u32>,
    parent: Column<u32>,
    name: Column<u32>,
    modified: Column<u32>,
    size: Column<u32>,
    dirs: Bits,
    big_sizes: Vec<(u32, u64)>,
    unallocated: Bits,
    /// Later items replace earlier ones; `USUAL` takes an entry off the list.
    odd: Vec<(u32, u64)>,
    ext_allocated: Vec<(u32, u64)>,
    extras: Vec<Extra>,
    ext_links: Vec<Extra>,
    ext_sizes: Vec<(u32, u64)>,
    names: NameBuilder,
    pub torn: Vec<u32>,
    pub stats: Stats,
}

struct Extra {
    record: u32,
    parent: u32,
    name: u32,
}

/// Stands for the usual allocation in `Builder::odd`.
const USUAL: u64 = u64::MAX;

impl Default for Builder {
    fn default() -> Self {
        Self::new(CLUSTER)
    }
}

impl Builder {
    pub fn new(cluster: u64) -> Self {
        Self {
            cluster: cluster.max(1),
            present: Bits::default(),
            last_record: None,
            parent: Column::default(),
            name: Column::default(),
            modified: Column::default(),
            size: Column::default(),
            dirs: Bits::default(),
            big_sizes: Vec::new(),
            unallocated: Bits::default(),
            odd: Vec::new(),
            ext_allocated: Vec::new(),
            extras: Vec::new(),
            ext_links: Vec::new(),
            ext_sizes: Vec::new(),
            names: NameBuilder::default(),
            torn: Vec::new(),
            stats: Stats::default(),
        }
    }

    /// Batches must arrive in record order.
    pub fn add(&mut self, batch: Batch) {
        let mut links = batch.links.iter().peekable();
        let mut name_start = 0;
        for &(record, meta) in &batch.files {
            assert!(self.last_record.is_none_or(|last| last < record), "records out of order");
            self.last_record = Some(record);
            let entry = self.modified.len() as u32;
            self.present.set(record);
            self.modified.push(meta.modified);
            self.size.push(0);
            self.set_size(entry, meta.size);
            self.set_allocated(entry, meta.size, meta.allocated, false);
            if meta.is_dir {
                self.dirs.set(entry);
            }
            let mut has_primary = false;
            while let Some(link) = links.next_if(|l| l.record == record) {
                let name = self.intern(&batch.names[name_start..link.name_end as usize]);
                name_start = link.name_end as usize;
                if has_primary {
                    self.extras.push(Extra { record, parent: link.parent, name });
                } else {
                    self.parent.push(link.parent);
                    self.name.push(name);
                    has_primary = true;
                }
            }
            if !has_primary {
                self.parent.push(0);
                self.name.push(NO_NAME);
            }
        }
        let mut start = 0;
        for link in &batch.ext_links {
            let name = self.intern(&batch.ext_names[start..link.name_end as usize]);
            start = link.name_end as usize;
            self.ext_links.push(Extra { record: link.record, parent: link.parent, name });
        }
        self.ext_sizes.extend(batch.ext_sizes);
        self.ext_allocated.extend(batch.ext_allocated);
        self.torn.extend(batch.torn);
    }

    fn intern(&mut self, name: &[u8]) -> u32 {
        self.stats.raw_name_bytes += name.len() as u64;
        self.names.intern(name)
    }

    fn set_size(&mut self, entry: u32, size: u64) {
        self.size[entry as usize] = match u32::try_from(size) {
            Ok(small) if small != BIG => small,
            _ => {
                self.big_sizes.push((entry, size));
                BIG
            }
        };
    }

    /// `again` when the entry may already be on the odd list.
    fn set_allocated(&mut self, entry: u32, size: u64, allocated: u64, again: bool) {
        self.unallocated.clear(entry);
        let usual = allocated == usual_allocation(size, self.cluster);
        if allocated == 0 && size > 0 {
            self.unallocated.set(entry);
        } else if !usual || again {
            self.odd.push((entry, if usual { USUAL } else { allocated }));
        }
    }

    /// Sizes of entries so far, before any from extension records.
    fn size_of(&self, entry: u32) -> u64 {
        match self.size[entry as usize] {
            BIG => self.big_sizes.iter().rev().find(|b| b.0 == entry).map_or(0, |b| b.1),
            small => small as u64,
        }
    }

    pub fn finish(mut self) -> Index {
        let present = Ranked::new(std::mem::take(&mut self.present));
        // Data in extension records adds to what the base record holds, which was judged against
        // the size the base record gave.
        let mut extra: Vec<(u32, u64)> = std::mem::take(&mut self.ext_allocated)
            .into_iter()
            .filter_map(|(record, allocated)| Some((present.rank(record)?, allocated)))
            .collect();
        extra.sort_unstable_by_key(|e| e.0);
        extra.dedup_by(|later, first| {
            let same = later.0 == first.0;
            if same {
                first.1 = first.1.saturating_add(later.1);
            }
            same
        });
        let odd: std::collections::HashMap<u32, u64> = match extra.is_empty() {
            true => Default::default(),
            false => self.odd.iter().copied().collect(),
        };
        let mut totals = Vec::with_capacity(extra.len());
        for (entry, more) in extra {
            let size = self.size_of(entry);
            let base = match odd.get(&entry) {
                _ if self.unallocated.get(entry) => 0,
                Some(&a) if a != USUAL => a,
                _ => usual_allocation(size, self.cluster),
            };
            totals.push((entry, base.saturating_add(more)));
        }
        for (record, size) in std::mem::take(&mut self.ext_sizes) {
            if let Some(entry) = present.rank(record) {
                self.set_size(entry, size);
            }
        }
        for (entry, allocated) in totals {
            let size = self.size_of(entry);
            self.set_allocated(entry, size, allocated, true);
        }
        // Names of files that are not there after all: such a file was only half read, or came or
        // went meanwhile.
        let mut unused = HashSet::new();
        for link in std::mem::take(&mut self.ext_links) {
            let Some(entry) = present.rank(link.record) else {
                unused.insert(link.name);
                continue;
            };
            if self.name[entry as usize] == NO_NAME {
                self.parent[entry as usize] = link.parent;
                self.name[entry as usize] = link.name;
            } else {
                self.extras.push(link);
            }
        }
        self.extras.sort_by_key(|x| x.record);
        for x in &self.extras {
            self.parent.push(x.parent);
            self.name.push(x.name);
        }
        if !unused.is_empty() {
            self.name.iter().for_each(|n| {
                unused.remove(n);
            });
        }
        let (names, ordinals) = self.names.finish(&unused);
        for n in self.name.iter_mut().filter(|n| **n != NO_NAME) {
            *n = ordinals[*n as usize];
        }
        // A later extension record may have replaced a size; the last one wins.
        self.big_sizes.sort_by_key(|b| b.0);
        self.big_sizes.reverse();
        self.big_sizes.dedup_by_key(|b| b.0);
        let (mut big_entries, mut big_sizes) = (Column::default(), Column::default());
        for &(entry, size) in self.big_sizes.iter().rev() {
            big_entries.push(entry);
            big_sizes.push(size);
        }
        let mut odd = std::mem::take(&mut self.odd);
        odd.reverse();
        odd.sort_by_key(|o| o.0);
        odd.dedup_by_key(|o| o.0);
        let (mut odd_bits, mut odd_entries, mut odd_allocated) =
            (Bits::default(), Column::default(), Column::default());
        for &(entry, allocated) in odd.iter().filter(|o| o.1 != USUAL && !self.unallocated.get(o.0)) {
            odd_bits.set(entry);
            odd_entries.push(entry);
            odd_allocated.push(allocated);
        }
        let mut extra_records = Column::default();
        self.extras.iter().for_each(|x| extra_records.push(x.record));
        let (order, order_starts) = name_order(&self.name, names.len());
        Index {
            present,
            parent: self.parent,
            name: self.name,
            modified: self.modified,
            size: self.size,
            dirs: self.dirs,
            big_entries,
            big_sizes,
            unallocated: self.unallocated,
            odd: odd_bits,
            odd_entries,
            odd_allocated,
            cluster: self.cluster,
            extra_records,
            order,
            order_starts,
            names,
            stats: self.stats,
        }
    }
}

/// Groups entries by name ordinal. Every ordinal has at least one entry.
fn name_order(ordinals: &[u32], names: usize) -> (Column<u32>, Column<u32>) {
    assert!(ordinals.len() < FIRST_OF_NAME as usize, "too many entries");
    let mut next = vec![0u32; names];
    for &n in ordinals.iter().filter(|&&n| (n as usize) < names) {
        next[n as usize] += 1;
    }
    let (mut order, mut starts) = (Column::default(), Column::default());
    let mut total = 0;
    for (n, count) in next.iter_mut().enumerate() {
        if n % ORDER_STEP == 0 {
            starts.push(total);
        }
        total += std::mem::replace(count, total);
    }
    for _ in 0..total {
        order.push(0);
    }
    for (entry, &n) in (0u32..).zip(ordinals) {
        if let Some(at) = next.get_mut(n as usize) {
            order[*at as usize] = entry;
            *at += 1;
        }
    }
    // `next` now holds each group's end, which is where the following group starts.
    let mut start = 0;
    for &end in &next {
        order[start as usize] |= FIRST_OF_NAME;
        start = end;
    }
    (order, starts)
}
