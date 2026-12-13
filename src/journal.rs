//! NTFS change journal.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::io;

use windows_sys::Win32::Foundation::{
    ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE,
};
use windows_sys::Win32::System::Ioctl::*;

use crate::ntfs;
use crate::volume::Volume;

/// USN records never cross a page, so page-aligned positions are always valid starting points.
const USN_PAGE: i64 = 4096;
const READ_BUFFER: usize = 256 << 10;

/// Changes that also alter a parent directory's listing or timestamp.
const NAME_REASONS: u32 = USN_REASON_FILE_CREATE
    | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_OLD_NAME
    | USN_REASON_RENAME_NEW_NAME
    | USN_REASON_HARD_LINK_CHANGE;
const REASONS: u32 = NAME_REASONS
    | USN_REASON_DATA_OVERWRITE
    | USN_REASON_DATA_EXTEND
    | USN_REASON_DATA_TRUNCATION
    | USN_REASON_BASIC_INFO_CHANGE
    | USN_REASON_REPARSE_POINT_CHANGE;

/// How far before a scan to start replaying: raw reads do not see metadata that NTFS has
/// cached but not yet written.
const FLUSH_MARGIN_SECS: i64 = 120;
const FLUSH_MARGIN_BYTES: i64 = 16 << 20;

#[derive(Clone, Copy, Debug)]
pub struct Journal {
    pub id: u64,
    pub first: i64,
    pub next: i64,
    pub max_size: u64,
}

struct Change {
    record: u64,
    parent: u64,
    time: i64,
    reason: u32,
}

pub struct Changes {
    /// With when they last changed, in seconds since 1970.
    pub records: BTreeMap<u32, u32>,
    /// The subset of records whose listing changed.
    pub parents: BTreeSet<u32>,
    pub next: i64,
}

/// The journal position is no longer available, so only a rescan can catch up.
pub fn is_lost(e: &io::Error) -> bool {
    let codes = [ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE, ERROR_JOURNAL_DELETE_IN_PROGRESS];
    e.raw_os_error().is_some_and(|c| codes.contains(&(c as u32)))
}

pub fn query(vol: &Volume) -> io::Result<Journal> {
    let mut d: USN_JOURNAL_DATA_V0 = unsafe { std::mem::zeroed() };
    vol.ioctl(FSCTL_QUERY_USN_JOURNAL, &[], unsafe {
        std::slice::from_raw_parts_mut(&mut d as *mut _ as *mut u8, size_of_val(&d))
    })?;
    Ok(Journal { id: d.UsnJournalID, first: d.FirstUsn, next: d.NextUsn, max_size: d.MaximumSize })
}

fn read_raw(vol: &Volume, id: u64, start: i64, buf: &mut [u64]) -> io::Result<(Vec<Change>, i64)> {
    let input = READ_USN_JOURNAL_DATA_V0 {
        StartUsn: start,
        ReasonMask: REASONS,
        ReturnOnlyOnClose: 0,
        Timeout: 0,
        BytesToWaitFor: 0,
        UsnJournalID: id,
    };
    let input =
        unsafe { std::slice::from_raw_parts(&input as *const _ as *const c_void as *const u8, size_of_val(&input)) };
    let out = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * 8) };
    let got = vol.ioctl(FSCTL_READ_USN_JOURNAL, input, out)?;
    parse(&out[..got]).ok_or_else(|| io::Error::other("malformed journal data"))
}

fn parse(b: &[u8]) -> Option<(Vec<Change>, i64)> {
    let u32_at = |o: usize| Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?));
    let u64_at = |o: usize| Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?));
    let next = u64_at(0)? as i64;
    let mut out = Vec::new();
    let mut at = 8;
    while at < b.len() {
        let len = u32_at(at)? as usize;
        if len < 60 {
            return None;
        }
        // Version 2 is the only one NTFS returns for this request.
        if u32_at(at + 4)? & 0xFFFF == 2 {
            out.push(Change {
                record: ntfs::record_number(u64_at(at + 8)?),
                parent: ntfs::record_number(u64_at(at + 16)?),
                time: u64_at(at + 32)? as i64,
                reason: u32_at(at + 40)?,
            });
        }
        at += len;
    }
    Some((out, next))
}

fn collect(changes: &[Change]) -> (BTreeMap<u32, u32>, BTreeSet<u32>) {
    let time = |c: &Change| (c.time / 10_000_000 - 11_644_473_600).clamp(0, u32::MAX as i64) as u32;
    let mut records: BTreeMap<u32, u32> =
        changes.iter().filter_map(|c| Some((c.record.try_into().ok()?, time(c)))).collect();
    let parents: BTreeSet<u32> =
        changes.iter().filter(|c| c.reason & NAME_REASONS != 0).filter_map(|c| c.parent.try_into().ok()).collect();
    // Their contents matter, not when they changed.
    for &p in &parents {
        records.entry(p).or_default();
    }
    (records, parents)
}

/// One buffer's worth of changes. `next` equals `start` when there are none left.
pub fn read(vol: &Volume, id: u64, start: i64) -> io::Result<Changes> {
    let mut buf = vec![0u64; READ_BUFFER / 8];
    let (changes, next) = read_raw(vol, id, start, &mut buf)?;
    let (records, parents) = collect(&changes);
    Ok(Changes { records, parents, next })
}

/// Where replay must begin for a scan that starts now.
pub fn scan_start(vol: &Volume, j: &Journal) -> io::Result<i64> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let cutoff = (now + 11_644_473_600 - FLUSH_MARGIN_SECS) * 10_000_000;
    let mut start = ((j.next - FLUSH_MARGIN_BYTES) & !(USN_PAGE - 1)).max(j.first);
    let mut buf = vec![0u64; READ_BUFFER / 8];
    loop {
        let (changes, next) = match read_raw(vol, j.id, start, &mut buf) {
            Ok(r) => r,
            // Very little history, or the guess was trimmed meanwhile.
            Err(_) if start != j.first => {
                start = j.first;
                continue;
            }
            Err(e) => return Err(e),
        };
        match changes.last() {
            // The busiest case: the guess does not reach back far enough.
            _ if changes.first().is_some_and(|c| c.time > cutoff)
                && start > j.first
                && j.next - start >= FLUSH_MARGIN_BYTES - USN_PAGE =>
            {
                return Ok(j.first);
            }
            Some(last) if last.time < cutoff && next > start => start = next,
            _ => return Ok(start),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usn_record(record: u64, parent: u64, reason: u32, name: usize) -> Vec<u8> {
        let len = (60 + name).next_multiple_of(8);
        let mut r = vec![0u8; len];
        r[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        r[4..6].copy_from_slice(&2u16.to_le_bytes());
        r[8..16].copy_from_slice(&(record | 5 << 48).to_le_bytes());
        r[16..24].copy_from_slice(&(parent | 9 << 48).to_le_bytes());
        r[32..40].copy_from_slice(&77u64.to_le_bytes());
        r[40..44].copy_from_slice(&reason.to_le_bytes());
        r
    }

    #[test]
    fn collects_files_and_affected_parents() {
        let mut b = 4096u64.to_le_bytes().to_vec();
        b.extend(usn_record(100, 50, USN_REASON_DATA_EXTEND, 10));
        b.extend(usn_record(101, 51, USN_REASON_FILE_CREATE, 22));
        let (changes, next) = parse(&b).unwrap();
        assert_eq!((changes.len(), next, changes[0].time), (2, 4096, 77));
        let (records, parents) = collect(&changes);
        assert_eq!(records.into_keys().collect::<Vec<_>>(), [51, 100, 101]);
        assert_eq!(parents, BTreeSet::from([51]));
    }

    #[test]
    fn rejects_malformed_data() {
        assert!(parse(&[0; 4]).is_none());
        let mut b = 1u64.to_le_bytes().to_vec();
        b.extend([0; 16]);
        assert!(parse(&b).is_none());
    }
}
