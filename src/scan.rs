//! Reads a whole `$MFT` into an `Index`.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::index::{Batch, Builder, Index, Link, Meta, ROOT_RECORD, usual_allocation};
use crate::journal;
use crate::ntfs::{self, ATTR_DATA, ATTR_FILE_NAME, ATTR_STANDARD_INFORMATION, Fixup, Record, Run};
use crate::state::FileState;
use crate::store::Position;
use crate::volume::{AlignedBuf, Info, Volume};

const EXTEND_RECORD: u32 = 11;
/// Records below this are NTFS metadata files.
const FIRST_USER_RECORD: u32 = 16;

const CHUNK: usize = 1 << 20;
const BUFFERS: usize = 6;
const WORKERS: usize = 3;

/// In gentle mode the volume handle is released this often, for this long, so that an attempt
/// to dismount the volume can succeed in the middle of a scan.
const HOLD: Duration = Duration::from_millis(300);
const RELEASE: Duration = Duration::from_millis(100);

/// Whether a record is indexed at all, rather than an NTFS metadata file.
fn is_indexed(number: u32) -> bool {
    number >= FIRST_USER_RECORD || number == ROOT_RECORD || number == EXTEND_RECORD
}

fn parse_chunk(buf: &mut [u8], record_size: usize, first_record: u32) -> Batch {
    let mut out = Batch::default();
    for (i, raw) in buf.chunks_exact_mut(record_size).enumerate() {
        let number = first_record + i as u32;
        if !is_indexed(number) {
            continue;
        }
        match ntfs::apply_fixup(raw) {
            Fixup::Ok => {}
            Fixup::NotARecord => continue,
            Fixup::Torn => {
                out.torn.push(number);
                continue;
            }
        }
        if let Some(rec) = Record::parse(raw).filter(|r| r.in_use) {
            parse_record(&rec, number, &mut out);
        }
    }
    out
}

fn parse_record(rec: &Record, number: u32, out: &mut Batch) {
    let owner = match rec.base {
        None => number,
        Some(base) => match u32::try_from(base) {
            Ok(base) => base,
            Err(_) => return,
        },
    };
    let is_ext = rec.base.is_some();
    let mut meta = Meta { is_dir: rec.is_dir, ..Default::default() };

    for attr in rec.attributes() {
        match attr.kind {
            ATTR_STANDARD_INFORMATION => {
                meta.modified = attr.modified().map_or(0, ntfs::unix_seconds);
            }
            ATTR_FILE_NAME => {
                let Some(name) = attr.file_name().filter(|n| !n.is_dos_alias) else { continue };
                let Ok(parent) = u32::try_from(name.parent) else { continue };
                let (names, links) =
                    if is_ext { (&mut out.ext_names, &mut out.ext_links) } else { (&mut out.names, &mut out.links) };
                name.push_wtf8(names);
                links.push(Link { record: owner, parent, name_end: names.len() as u32 });
            }
            ATTR_DATA => {
                // Named streams count on disk too: Windows keeps compressed system files in one.
                if let Some(allocated) = attr.allocated_size() {
                    match is_ext {
                        true => out.ext_allocated.push((owner, allocated)),
                        false => meta.allocated = meta.allocated.saturating_add(allocated),
                    }
                }
                let Some(size) = attr.data_size().filter(|_| attr.is_unnamed()) else { continue };
                if is_ext {
                    out.ext_sizes.push((owner, size));
                } else {
                    meta.size = size;
                }
            }
            _ => {}
        }
    }
    if !is_ext {
        out.files.push((number, meta));
    }
}

/// The current state of one file; `None` if the record does not hold one.
pub fn read_file(vol: &Volume, number: u32) -> io::Result<Option<FileState>> {
    if !is_indexed(number) {
        return Ok(None);
    }
    let Some(base) = live_record(vol, number)? else { return Ok(None) };
    let Some(rec) = Record::parse(&base).filter(|r| r.in_use && r.base.is_none()) else {
        return Ok(None);
    };
    let mut batch = Batch::default();
    parse_record(&rec, number, &mut batch);
    let Some(list) = rec.attributes().find(|a| a.kind == ntfs::ATTR_LIST) else {
        return Ok(FileState::from_batch(batch));
    };
    let Some(list) = list.resident_value() else {
        let Some(mut file) = FileState::from_batch(batch) else { return Ok(None) };
        // On failure the file is usually just being deleted; its base record has to do.
        if let Ok((links, size)) = vol.links_by_id(number) {
            file.links = links
                .into_iter()
                .filter_map(|(parent, units)| {
                    let mut name = Vec::new();
                    ntfs::push_wtf8(units.into_iter(), &mut name);
                    Some((u32::try_from(ntfs::record_number(parent)).ok()?, name))
                })
                .collect();
            if !file.meta.is_dir {
                file.meta.size = size;
                file.meta.allocated = file.meta.allocated.max(usual_allocation(size, vol.info.cluster));
            }
        }
        return Ok(Some(file));
    };
    let pieces: BTreeSet<u32> = ntfs::attribute_list(list)
        .iter()
        .filter(|e| e.kind == ATTR_FILE_NAME || e.kind == ATTR_DATA)
        .filter_map(|e| u32::try_from(e.record).ok())
        .filter(|&r| r != number)
        .collect();
    for piece in pieces {
        let Some(ext) = live_record(vol, piece)? else { continue };
        if let Some(rec) = Record::parse(&ext).filter(|r| r.in_use && r.base == Some(number as u64)) {
            parse_record(&rec, piece, &mut batch);
        }
    }
    Ok(FileState::from_batch(batch))
}

fn live_record(vol: &Volume, number: u32) -> io::Result<Option<Vec<u8>>> {
    let Some(mut bytes) = vol.file_record(number)? else { return Ok(None) };
    // NTFS normally returns records with the fixup already undone, in which case the sector
    // tails no longer carry the sequence number.
    let mut protected = bytes.clone();
    if ntfs::apply_fixup(&mut protected) == Fixup::Ok {
        bytes = protected;
    }
    Ok((bytes.get(..4) == Some(b"FILE")).then_some(bytes))
}

/// Like `read_file`, but with a folder's real timestamp: NTFS saves those to the record late.
pub fn read_settled(vol: &Volume, number: u32) -> io::Result<Option<FileState>> {
    let mut file = read_file(vol, number)?;
    if let Some(f) = &mut file
        && f.meta.is_dir
        && let Ok(time) = vol.modified_by_id(number)
    {
        f.meta.modified = ntfs::unix_seconds(time);
    }
    Ok(file)
}

/// Locates the MFT's extents, following `$ATTRIBUTE_LIST` when the MFT is so
/// fragmented that its run list overflows record 0.
fn mft_runs(vol: &Volume) -> io::Result<Vec<Run>> {
    let Info { cluster, record, mft_lcn, .. } = vol.info;
    let bad = |what: &str| io::Error::other(format!("cannot parse $MFT: {what}"));

    let read = |offset: u64| -> io::Result<AlignedBuf> {
        let mut buf = AlignedBuf::new(record.max(cluster as usize).max(4096));
        vol.read_at(offset, &mut buf)?;
        Ok(buf)
    };
    let mut buf = read(mft_lcn * cluster)?;
    let rec0 = &mut buf[..record];
    if ntfs::apply_fixup(rec0) != Fixup::Ok {
        return Err(bad("record 0 is damaged"));
    }
    let rec0 = Record::parse(rec0).ok_or_else(|| bad("record 0 header"))?;

    let data_runs = |rec: &Record, vcn: u64| {
        rec.attributes()
            .find(|a| a.kind == ATTR_DATA && a.is_unnamed() && a.lowest_vcn() == Some(vcn))
            .and_then(|a| a.runs())
    };
    let mut runs = data_runs(&rec0, 0).ok_or_else(|| bad("no data runs"))?;

    let Some(list_attr) = rec0.attributes().find(|a| a.kind == ntfs::ATTR_LIST) else {
        return Ok(runs);
    };
    let list_bytes = match list_attr.resident_value() {
        Some(v) => v.to_vec(),
        None => {
            let mut bytes = Vec::new();
            for run in list_attr.runs().ok_or_else(|| bad("attribute list runs"))? {
                let lcn = run.lcn.ok_or_else(|| bad("sparse attribute list"))?;
                if run.clusters * cluster > 1 << 20 {
                    return Err(bad("oversized attribute list"));
                }
                let mut part = AlignedBuf::new((run.clusters * cluster) as usize);
                vol.read_at(lcn * cluster, &mut part)?;
                bytes.extend_from_slice(&part);
            }
            bytes.truncate(list_attr.data_size().unwrap_or(0) as usize);
            bytes
        }
    };
    let mut pieces: Vec<_> = ntfs::attribute_list(&list_bytes)
        .into_iter()
        .filter(|e| e.kind == ATTR_DATA && e.unnamed && e.lowest_vcn != 0)
        .collect();
    pieces.sort_by_key(|e| e.lowest_vcn);

    // Each extension record lives in a part of the MFT mapped by the runs found so far.
    for piece in pieces {
        let sector_mask = 4095;
        let mft_off = piece.record * record as u64;
        let disk = map_offset(&runs, cluster, mft_off).ok_or_else(|| bad("unmapped extension"))?.0;
        let mut buf = AlignedBuf::new(record.max(4096) * 2);
        vol.read_at(disk & !sector_mask, &mut buf)?;
        let at = (disk & sector_mask) as usize;
        let ext = &mut buf[at..at + record];
        if ntfs::apply_fixup(ext) != Fixup::Ok {
            return Err(bad("damaged extension record"));
        }
        let ext = Record::parse(ext).ok_or_else(|| bad("extension header"))?;
        runs.extend(data_runs(&ext, piece.lowest_vcn).ok_or_else(|| bad("extension runs"))?);
    }
    Ok(runs)
}

/// Maps an MFT byte offset to (disk offset, contiguous bytes available there).
fn map_offset(runs: &[Run], cluster: u64, mut offset: u64) -> Option<(u64, u64)> {
    for run in runs {
        let len = run.clusters.checked_mul(cluster)?;
        if offset < len {
            return Some((run.lcn?.checked_mul(cluster)? + offset, len - offset));
        }
        offset -= len;
    }
    None
}

fn read_mft(vol: &Volume, runs: &[Run], offset: u64, buf: &mut [u8]) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let (disk, available) = map_offset(runs, vol.info.cluster, offset + done as u64)
            .ok_or_else(|| io::Error::other("$MFT is shorter than its recorded length"))?;
        let n = (buf.len() - done).min(usize::try_from(available).unwrap_or(usize::MAX));
        vol.read_at(disk, &mut buf[done..done + n])?;
        done += n;
    }
    Ok(())
}

pub struct Scanned {
    pub index: Index,
    pub serial: u64,
    /// Where replaying the journal must start. `None` if the volume has no journal.
    pub position: Option<Position>,
    /// Records to re-read because they changed during the scan.
    pub torn: Vec<u32>,
}

/// A volume handle that can be let go of regularly.
struct Source {
    letter: char,
    gentle: bool,
    vol: Option<Volume>,
    opened: Instant,
    serial: u64,
}

impl Source {
    fn get(&mut self) -> io::Result<&Volume> {
        if self.gentle && self.opened.elapsed() > HOLD {
            self.vol = None;
            std::thread::sleep(RELEASE);
        }
        if self.vol.is_none() {
            let vol = Volume::open(self.letter)?;
            if vol.info.serial != self.serial {
                return Err(io::Error::other("a different volume was mounted during the scan"));
            }
            self.opened = Instant::now();
            self.vol = Some(vol);
        }
        Ok(self.vol.as_ref().expect("just opened"))
    }
}

/// `finishing` serialises the memory-hungry final step across volumes scanned in parallel.
pub fn scan(letter: char, gentle: bool, finishing: &Mutex<()>) -> io::Result<Scanned> {
    let start = Instant::now();
    let vol = Volume::open(letter)?;
    let position = match journal::query(&vol) {
        Ok(j) => Some(Position { journal: j.id, usn: journal::scan_start(&vol, &j)? }),
        Err(e) if journal::is_lost(&e) => None,
        Err(e) => return Err(e),
    };
    let Info { cluster, record, mft_len, .. } = vol.info;
    let runs = mft_runs(&vol)?;
    let chunk = CHUNK.max(cluster as usize);
    if mft_len / record as u64 > u32::MAX as u64 {
        return Err(io::Error::other("more than 4 billion MFT records"));
    }

    let serial = vol.info.serial;
    let mut source = Source { letter, gentle, vol: Some(vol), opened: start, serial };

    let mut builder = Builder::new(cluster);
    let mut reading = Duration::ZERO;

    std::thread::scope(|s| -> io::Result<()> {
        let (free_tx, free_rx) = sync_channel::<AlignedBuf>(BUFFERS);
        let (full_tx, full_rx) = sync_channel::<(u64, usize, AlignedBuf)>(BUFFERS);
        let (done_tx, done_rx) = sync_channel::<(u64, Batch)>(BUFFERS);
        for _ in 0..BUFFERS {
            free_tx.send(AlignedBuf::new(chunk)).expect("receiver is alive");
        }
        let full_rx = Arc::new(Mutex::new(full_rx));

        for _ in 0..WORKERS {
            let (free_tx, done_tx, full_rx) = (free_tx.clone(), done_tx.clone(), full_rx.clone());
            s.spawn(move || {
                loop {
                    let next = full_rx.lock().unwrap().recv();
                    let Ok((seq, valid, mut buf)) = next else { break };
                    let first = (seq * chunk as u64 / record as u64) as u32;
                    let parsed = parse_chunk(&mut buf[..valid], record, first);
                    let _ = free_tx.send(buf);
                    if done_tx.send((seq, parsed)).is_err() {
                        break;
                    }
                }
            });
        }
        drop((free_tx, done_tx, full_rx));

        let reading = &mut reading;
        let (source, runs) = (&mut source, &runs);
        let reader = s.spawn(move || -> io::Result<()> {
            for seq in 0..mft_len.div_ceil(chunk as u64) {
                let Ok(mut buf) = free_rx.recv() else { break };
                let offset = seq * chunk as u64;
                let valid = (mft_len - offset).min(chunk as u64) as usize;
                let aligned = valid.next_multiple_of(cluster as usize).min(chunk);
                let t = Instant::now();
                read_mft(source.get()?, runs, offset, &mut buf[..aligned])?;
                *reading += t.elapsed();
                if full_tx.send((seq, valid, buf)).is_err() {
                    break;
                }
            }
            Ok(())
        });

        // Workers finish out of order; hand chunks to the builder in MFT order.
        let mut pending = BTreeMap::new();
        let mut next = 0;
        for (seq, parsed) in done_rx {
            pending.insert(seq, parsed);
            while let Some(p) = pending.remove(&next) {
                builder.add(p);
                next += 1;
            }
        }
        reader.join().expect("reader thread panicked")
    })?;
    drop(source);

    let _one_at_a_time = finishing.lock().unwrap();
    let finish_start = Instant::now();
    let torn = std::mem::take(&mut builder.torn);
    let mut index = builder.finish();
    index.stats.finishing = finish_start.elapsed();
    index.stats.total = start.elapsed();
    index.stats.reading = reading;
    index.stats.mft_bytes = mft_len;
    index.stats.mft_fragments = runs.len();
    Ok(Scanned { index, serial, position, torn })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ntfs::testutil::*;
    use crate::state::State;

    const FILETIME_1: u64 = 116_444_736_000_000_000 + 10_000_000;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn build(first: u32, records: Vec<Vec<u8>>) -> Index {
        let mut buf = records.concat();
        let mut b = Builder::default();
        b.add(parse_chunk(&mut buf, 1024, first));
        b.finish()
    }

    fn rows(ix: &Index) -> Vec<(u32, u32, String, u64, bool)> {
        (0..ix.len() as u32)
            .map(|e| {
                let name = String::from_utf8(ix.name(e).to_vec()).unwrap();
                (ix.record_of(e), ix.parent(e), name, ix.meta(e).size, ix.meta(e).is_dir)
            })
            .collect()
    }

    #[test]
    fn indexes_files_dirs_and_hard_links_without_dos_aliases() {
        let ix = build(
            100,
            vec![
                record(3, 0, &[std_info(FILETIME_1), file_name(5, &utf16("dir"), 3)]),
                record(
                    1,
                    0,
                    &[
                        std_info(FILETIME_1),
                        file_name(100, &utf16("LONGFI~1.TXT"), 2),
                        file_name(100, &utf16("long file.txt"), 1),
                        file_name(5, &utf16("link.txt"), 0),
                        resident(ATTR_DATA, b"hello"),
                    ],
                ),
                record(0, 0, &[file_name(5, &utf16("deleted"), 3)]),
            ],
        );
        assert_eq!(
            rows(&ix),
            [
                (100, 5, "dir".into(), 0, true),
                (101, 100, "long file.txt".into(), 5, false),
                (101, 5, "link.txt".into(), 5, false),
            ]
        );
        assert_eq!(ix.meta(0).modified, 1);
        assert_eq!(ix.file_count(), 2);
        assert_eq!(State::new(ix).path(1), br"\dir\long file.txt");
    }

    #[test]
    fn merges_names_and_sizes_from_extension_records() {
        // The extension record comes before its base, and the base has no name of its own.
        let ix = build(
            100,
            vec![
                record(
                    1,
                    101 | 3 << 48,
                    &[file_name(5, &utf16("big.bin"), 3), non_resident(ATTR_DATA, 0, 9 << 32, &[0])],
                ),
                record(1, 0, &[std_info(FILETIME_1)]),
            ],
        );
        assert_eq!(rows(&ix), [(101, 5, "big.bin".into(), 9 << 32, false)]);
        assert_eq!(ix.meta(0).modified, 1);
    }

    #[test]
    fn ignores_names_of_files_that_are_not_there() {
        let ghost = |name: &str| record(1, 999 | 3 << 48, &[file_name(5, &utf16(name), 3)]);
        let ix = build(
            100,
            vec![
                record(1, 0, &[file_name(5, &utf16("b"), 3)]),
                ghost("a"),
                ghost("b"),
                record(1, 0, &[file_name(5, &utf16("c"), 3)]),
                ghost("d"),
            ],
        );
        assert_eq!(rows(&ix), [(100, 5, "b".into(), 0, false), (103, 5, "c".into(), 0, false)]);
        let groups: Vec<(usize, u32)> = (0..ix.names.len() as u32).map(|n| (ix.order_start(n), n)).collect();
        assert_eq!((groups, ix.order.len()), (vec![(0, 0), (1, 1)], 2));
    }

    #[test]
    fn counts_what_files_take_on_disk() {
        let data = |size: u64, allocated: u64, named: bool| {
            let mut a = non_resident(ATTR_DATA, 0, size, &[0x11, 1, 2, 0]);
            a[0x28..0x30].copy_from_slice(&allocated.to_le_bytes());
            if named {
                a[9] = 1;
                a[0x0A..0x0C].copy_from_slice(&0x40u16.to_le_bytes());
            }
            a
        };
        let name = |s: &str| file_name(5, &utf16(s), 1);
        let ix = build(
            100,
            vec![
                record(1, 0, &[name("small"), resident(ATTR_DATA, b"hello")]),
                // Compressed by Windows: the data is in a named stream, partly in an extension record.
                record(1, 0, &[name("system.dll"), data(5000, 0, false), data(0, 4096, true)]),
                record(1, 101 | 3 << 48, &[data(0, 8192, true)]),
                record(1, 0, &[name("plain"), data(5000, 8192, false)]),
                record(1, 0, &[name("empty")]),
            ],
        );
        let on_disk: Vec<(String, u64, u64)> = (0..ix.len() as u32)
            .map(|e| (String::from_utf8(ix.name(e).to_vec()).unwrap(), ix.meta(e).size, ix.meta(e).allocated))
            .collect();
        assert_eq!(
            on_disk,
            [
                ("small".into(), 5, 0),
                ("system.dll".into(), 5000, 12288),
                ("plain".into(), 5000, 8192),
                ("empty".into(), 0, 0)
            ]
        );
        assert_eq!((ix.unallocated.iter().count(), ix.odd_entries.len()), (1, 1));
    }

    #[test]
    fn maps_offsets_across_fragments() {
        let runs = [Run { lcn: Some(10), clusters: 2 }, Run { lcn: Some(3), clusters: 1 }];
        assert_eq!(map_offset(&runs, 4096, 4096), Some((11 * 4096, 4096)));
        assert_eq!(map_offset(&runs, 4096, 8192 + 100), Some((3 * 4096 + 100, 3996)));
        assert_eq!(map_offset(&runs, 4096, 3 * 4096), None);
    }
}
