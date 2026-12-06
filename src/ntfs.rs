//! NTFS on-disk parsing. No I/O and no panics on malformed input: every read is bounds-checked,
//! because raw volume reads can race with the filesystem and return torn records.

/// Update sequence stride. Fixed by NTFS, independent of the sector size.
const FIXUP_STRIDE: usize = 512;

pub const ATTR_STANDARD_INFORMATION: u32 = 0x10;
pub const ATTR_LIST: u32 = 0x20;
pub const ATTR_FILE_NAME: u32 = 0x30;
pub const ATTR_DATA: u32 = 0x80;
const ATTR_END: u32 = 0xFFFF_FFFF;
const DATA_COMPRESSED: u16 = 0x00FF;
const DATA_SPARSE: u16 = 0x8000;

const RECORD_IN_USE: u16 = 0x1;
const RECORD_IS_DIR: u16 = 0x2;
const NAMESPACE_DOS: u8 = 2;
const FILE_REF_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// 100 ns intervals between 1601-01-01 and 1970-01-01.
const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000;

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o.checked_add(2)?)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o.checked_add(4)?)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o.checked_add(8)?)?.try_into().ok()?))
}

pub fn record_number(file_ref: u64) -> u64 {
    file_ref & FILE_REF_MASK
}

/// Seconds since 1970, clamped to the u32 range.
pub fn unix_seconds(filetime: u64) -> u32 {
    let secs = filetime.saturating_sub(UNIX_EPOCH_FILETIME) / 10_000_000;
    u32::try_from(secs).unwrap_or(u32::MAX)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Fixup {
    Ok,
    /// Not a FILE record (never initialised, or marked BAAD).
    NotARecord,
    /// The sector tails disagree with the update sequence number.
    Torn,
}

/// Validates a FILE record and restores the bytes replaced by the update sequence array.
pub fn apply_fixup(rec: &mut [u8]) -> Fixup {
    if rec.get(..4) != Some(b"FILE") {
        return Fixup::NotARecord;
    }
    let (Some(usa_off), Some(usa_count)) = (u16_at(rec, 4), u16_at(rec, 6)) else {
        return Fixup::NotARecord;
    };
    let (usa_off, strides) = (usa_off as usize, rec.len() / FIXUP_STRIDE);
    if usa_count as usize != strides + 1 || usa_off + 2 * (strides + 1) > FIXUP_STRIDE - 2 {
        return Fixup::NotARecord;
    }
    let usn = [rec[usa_off], rec[usa_off + 1]];
    for i in 0..strides {
        let tail = (i + 1) * FIXUP_STRIDE - 2;
        if rec[tail..tail + 2] != usn {
            return Fixup::Torn;
        }
        let saved = usa_off + 2 + 2 * i;
        rec[tail] = rec[saved];
        rec[tail + 1] = rec[saved + 1];
    }
    Fixup::Ok
}

#[derive(Clone, Copy)]
pub struct Record<'a> {
    bytes: &'a [u8],
    pub in_use: bool,
    pub is_dir: bool,
    /// Record number of the base record when this is an extension record.
    pub base: Option<u64>,
}

impl<'a> Record<'a> {
    /// `bytes` must already have had `apply_fixup` applied.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let flags = u16_at(bytes, 0x16)?;
        let used = u32_at(bytes, 0x18)? as usize;
        let base = u64_at(bytes, 0x20)?;
        Some(Self {
            bytes: bytes.get(..used.min(bytes.len()))?,
            in_use: flags & RECORD_IN_USE != 0,
            is_dir: flags & RECORD_IS_DIR != 0,
            base: (base != 0).then(|| record_number(base)),
        })
    }

    pub fn attributes(&self) -> Attributes<'a> {
        let first = u16_at(self.bytes, 0x14).unwrap_or(u16::MAX) as usize;
        Attributes { rec: self.bytes, off: first }
    }
}

pub struct Attributes<'a> {
    rec: &'a [u8],
    off: usize,
}

impl<'a> Iterator for Attributes<'a> {
    type Item = Attribute<'a>;

    fn next(&mut self) -> Option<Attribute<'a>> {
        let kind = u32_at(self.rec, self.off)?;
        if kind == ATTR_END {
            return None;
        }
        let len = u32_at(self.rec, self.off + 4)? as usize;
        if len < 0x18 {
            return None;
        }
        let bytes = self.rec.get(self.off..self.off.checked_add(len)?)?;
        self.off += len;
        Some(Attribute { kind, bytes })
    }
}

#[derive(Clone, Copy)]
pub struct Attribute<'a> {
    pub kind: u32,
    bytes: &'a [u8],
}

impl<'a> Attribute<'a> {
    pub fn is_unnamed(&self) -> bool {
        self.bytes[9] == 0
    }

    fn is_resident(&self) -> bool {
        self.bytes[8] == 0
    }

    pub fn resident_value(&self) -> Option<&'a [u8]> {
        if !self.is_resident() {
            return None;
        }
        let len = u32_at(self.bytes, 0x10)? as usize;
        let off = u16_at(self.bytes, 0x14)? as usize;
        self.bytes.get(off..off.checked_add(len)?)
    }

    /// Logical size. `None` for the continuation pieces of a split non-resident attribute.
    pub fn data_size(&self) -> Option<u64> {
        if self.is_resident() {
            return Some(u32_at(self.bytes, 0x10)? as u64);
        }
        (self.lowest_vcn()? == 0).then(|| u64_at(self.bytes, 0x30))?
    }

    /// Bytes the data takes in clusters: none while it lives in the record itself, and for
    /// compressed or sparse data only what is really allocated. `None` for the continuation
    /// pieces of a split attribute.
    pub fn allocated_size(&self) -> Option<u64> {
        if self.is_resident() {
            return Some(0);
        }
        if self.lowest_vcn()? != 0 {
            return None;
        }
        let flags = u16_at(self.bytes, 0x0C)?;
        // The total is only there when the header is long enough for it, before any name or runs.
        let named = self.bytes[9] != 0;
        let after_header = if named { u16_at(self.bytes, 0x0A)? } else { u16_at(self.bytes, 0x20)? };
        if flags & (DATA_COMPRESSED | DATA_SPARSE) != 0 && after_header >= 0x48 {
            return u64_at(self.bytes, 0x40);
        }
        u64_at(self.bytes, 0x28)
    }

    pub fn lowest_vcn(&self) -> Option<u64> {
        if self.is_resident() { None } else { u64_at(self.bytes, 0x10) }
    }

    pub fn runs(&self) -> Option<Vec<Run>> {
        if self.is_resident() {
            return None;
        }
        let off = u16_at(self.bytes, 0x20)? as usize;
        decode_runs(self.bytes.get(off..)?)
    }

    pub fn modified(&self) -> Option<u64> {
        u64_at(self.resident_value()?, 0x08)
    }

    pub fn file_name(&self) -> Option<FileName<'a>> {
        let v = self.resident_value()?;
        let units = *v.get(0x40)? as usize;
        let namespace = *v.get(0x41)?;
        Some(FileName {
            parent: record_number(u64_at(v, 0)?),
            utf16: v.get(0x42..0x42 + units * 2)?,
            is_dos_alias: namespace == NAMESPACE_DOS,
        })
    }
}

pub struct FileName<'a> {
    pub parent: u64,
    utf16: &'a [u8],
    /// An 8.3 alias whose long name is stored in a separate attribute.
    pub is_dos_alias: bool,
}

impl FileName<'_> {
    /// Appends the name as WTF-8, so NTFS names holding unpaired surrogates stay lossless.
    pub fn push_wtf8(&self, out: &mut Vec<u8>) {
        let units = self.utf16.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]]));
        push_wtf8(units, out);
    }
}

pub fn push_wtf8(units: impl Iterator<Item = u16>, out: &mut Vec<u8>) {
    for decoded in char::decode_utf16(units) {
        match decoded {
            Ok(c) => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            Err(e) => {
                let s = e.unpaired_surrogate();
                out.extend_from_slice(&[
                    0xE0 | (s >> 12) as u8,
                    0x80 | ((s >> 6) & 0x3F) as u8,
                    0x80 | (s & 0x3F) as u8,
                ]);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    /// `None` is a sparse run.
    pub lcn: Option<u64>,
    pub clusters: u64,
}

pub fn decode_runs(mut b: &[u8]) -> Option<Vec<Run>> {
    let mut runs = Vec::new();
    let mut lcn: i64 = 0;
    loop {
        let (&header, rest) = b.split_first()?;
        if header == 0 {
            return Some(runs);
        }
        let (len_size, off_size) = ((header & 0xF) as usize, (header >> 4) as usize);
        if len_size == 0 || len_size > 8 || off_size > 8 {
            return None;
        }
        let len_bytes = rest.get(..len_size)?;
        let off_bytes = rest.get(len_size..len_size + off_size)?;
        b = &rest[len_size + off_size..];

        let clusters = len_bytes.iter().rev().fold(0u64, |v, &x| (v << 8) | x as u64);
        let run_lcn = if off_size == 0 {
            None
        } else {
            let sign = if off_bytes[off_size - 1] & 0x80 != 0 { -1i64 } else { 0 };
            let delta = off_bytes.iter().rev().fold(sign, |v, &x| (v << 8) | x as i64);
            lcn = lcn.checked_add(delta)?;
            Some(u64::try_from(lcn).ok()?)
        };
        runs.push(Run { lcn: run_lcn, clusters });
    }
}

/// One `$ATTRIBUTE_LIST` entry.
pub struct ListEntry {
    pub kind: u32,
    pub unnamed: bool,
    pub lowest_vcn: u64,
    pub record: u64,
}

pub fn attribute_list(b: &[u8]) -> Vec<ListEntry> {
    let mut out = Vec::new();
    let mut off = 0;
    let entry = |off: usize| {
        let len = u16_at(b, off + 4)? as usize;
        (len >= 0x1A).then_some(())?;
        Some((
            len,
            ListEntry {
                kind: u32_at(b, off)?,
                unnamed: *b.get(off + 6)? == 0,
                lowest_vcn: u64_at(b, off + 8)?,
                record: record_number(u64_at(b, off + 0x10)?),
            },
        ))
    };
    while let Some((len, e)) = entry(off) {
        out.push(e);
        off += len;
    }
    out
}

#[cfg(test)]
pub mod testutil {
    pub fn resident(kind: u32, value: &[u8]) -> Vec<u8> {
        let len = (0x18 + value.len()).next_multiple_of(8);
        let mut a = vec![0u8; len];
        a[0..4].copy_from_slice(&kind.to_le_bytes());
        a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[0x14..0x16].copy_from_slice(&0x18u16.to_le_bytes());
        a[0x18..0x18 + value.len()].copy_from_slice(value);
        a
    }

    pub fn file_name(parent: u64, name: &[u16], namespace: u8) -> Vec<u8> {
        let mut v = vec![0u8; 0x42];
        v[0..8].copy_from_slice(&(parent | 7 << 48).to_le_bytes());
        v[0x40] = name.len() as u8;
        v[0x41] = namespace;
        v.extend(name.iter().flat_map(|u| u.to_le_bytes()));
        resident(super::ATTR_FILE_NAME, &v)
    }

    pub fn std_info(modified: u64) -> Vec<u8> {
        let mut v = vec![0u8; 0x48];
        v[8..16].copy_from_slice(&modified.to_le_bytes());
        resident(super::ATTR_STANDARD_INFORMATION, &v)
    }

    pub fn non_resident(kind: u32, lowest_vcn: u64, size: u64, runs: &[u8]) -> Vec<u8> {
        let len = (0x40 + runs.len()).next_multiple_of(8);
        let mut a = vec![0u8; len];
        a[0..4].copy_from_slice(&kind.to_le_bytes());
        a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        a[8] = 1;
        a[0x10..0x18].copy_from_slice(&lowest_vcn.to_le_bytes());
        a[0x20..0x22].copy_from_slice(&0x40u16.to_le_bytes());
        a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
        a[0x40..0x40 + runs.len()].copy_from_slice(runs);
        a
    }

    /// Builds a 1 KiB on-disk record, with the fixup applied as NTFS would write it.
    pub fn record(flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; 1024];
        r[0..4].copy_from_slice(b"FILE");
        r[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        r[6..8].copy_from_slice(&3u16.to_le_bytes());
        r[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        r[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        r[0x20..0x28].copy_from_slice(&base.to_le_bytes());
        let mut off = 0x38;
        for a in attrs {
            r[off..off + a.len()].copy_from_slice(a);
            off += a.len();
        }
        r[off..off + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        r[0x18..0x1C].copy_from_slice(&(off as u32 + 8).to_le_bytes());
        let usn = [0xAB, 0xCD];
        r[0x30..0x32].copy_from_slice(&usn);
        for i in 0..2 {
            let tail = (i + 1) * 512 - 2;
            let saved = [r[tail], r[tail + 1]];
            r[0x32 + 2 * i..0x34 + 2 * i].copy_from_slice(&saved);
            r[tail..tail + 2].copy_from_slice(&usn);
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;

    #[test]
    fn decodes_positive_negative_and_sparse_runs() {
        // 0x18 clusters at 0x5634; 0x10 clusters 0x20 earlier; 0x05 sparse.
        let b = [0x21, 0x18, 0x34, 0x56, 0x11, 0x10, 0xE0, 0x01, 0x05, 0x00];
        assert_eq!(
            decode_runs(&b).unwrap(),
            [
                Run { lcn: Some(0x5634), clusters: 0x18 },
                Run { lcn: Some(0x5614), clusters: 0x10 },
                Run { lcn: None, clusters: 5 },
            ]
        );
    }

    #[test]
    fn rejects_truncated_or_invalid_runs() {
        assert!(decode_runs(&[0x21, 0x18]).is_none());
        assert!(decode_runs(&[0x11, 0x18, 0x05]).is_none());
        assert!(decode_runs(&[0x11, 0x18, 0x80, 0x00]).is_none(), "negative LCN");
    }

    #[test]
    fn fixup_restores_sector_tails() {
        let long: Vec<u16> = (0..250).map(|i| 0x4E00 + i).collect();
        let mut r = record(1, 0, &[file_name(5, &long, 1)]);
        assert_eq!(apply_fixup(&mut r), Fixup::Ok);
        let rec = Record::parse(&r).unwrap();
        let mut out = Vec::new();
        rec.attributes().next().unwrap().file_name().unwrap().push_wtf8(&mut out);
        assert_eq!(out, String::from_utf16(&long).unwrap().as_bytes());
    }

    #[test]
    fn fixup_detects_torn_and_foreign_records() {
        let mut r = record(1, 0, &[]);
        r[1023] ^= 1;
        assert_eq!(apply_fixup(&mut r), Fixup::Torn);
        assert_eq!(apply_fixup(&mut vec![0u8; 1024]), Fixup::NotARecord);
    }

    #[test]
    fn unpaired_surrogates_survive() {
        let mut r = record(1, 0, &[file_name(5, &[0x41, 0xD800, 0x42], 1)]);
        apply_fixup(&mut r);
        let rec = Record::parse(&r).unwrap();
        let mut out = Vec::new();
        rec.attributes().next().unwrap().file_name().unwrap().push_wtf8(&mut out);
        assert_eq!(out, [0x41, 0xED, 0xA0, 0x80, 0x42]);
    }

    #[test]
    fn continuation_data_attribute_has_no_size() {
        let mut r = record(1, 0, &[non_resident(ATTR_DATA, 9, 123, &[0])]);
        apply_fixup(&mut r);
        assert_eq!(Record::parse(&r).unwrap().attributes().next().unwrap().data_size(), None);
    }

    #[test]
    fn allocation_counts_what_is_on_disk() {
        let parse = |a: &[u8]| {
            let mut r = record(1, 0, &[a.to_vec()]);
            apply_fixup(&mut r);
            let rec = Record::parse(&r).unwrap();
            rec.attributes().next().unwrap().allocated_size()
        };
        let mut plain = non_resident(ATTR_DATA, 0, 5000, &[0x11, 2, 9, 0]);
        plain[0x28..0x30].copy_from_slice(&8192u64.to_le_bytes());
        assert_eq!(parse(&plain), Some(8192));
        // Sparse, as cloud files that are not downloaded are: only the total counts.
        let mut sparse = non_resident(ATTR_DATA, 0, 0, &[]);
        sparse.truncate(0x40);
        sparse.extend([0; 8]);
        sparse.extend([0x11, 2, 9, 0, 0, 0, 0, 0]);
        let len = sparse.len() as u32;
        sparse[4..8].copy_from_slice(&len.to_le_bytes());
        sparse[0x0C..0x0E].copy_from_slice(&DATA_SPARSE.to_le_bytes());
        sparse[0x20..0x22].copy_from_slice(&0x48u16.to_le_bytes());
        sparse[0x28..0x30].copy_from_slice(&(1u64 << 30).to_le_bytes());
        sparse[0x40..0x48].copy_from_slice(&4096u64.to_le_bytes());
        assert_eq!(parse(&sparse), Some(4096));
        // A short header has no total, whatever the flags say.
        let mut short = plain.clone();
        short[0x0C..0x0E].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(parse(&short), Some(8192));
        assert_eq!(parse(&non_resident(ATTR_DATA, 3, 0, &[0])), None);
        assert_eq!(parse(&std_info(1)), Some(0));
    }

    #[test]
    fn corrupt_records_never_panic() {
        let good =
            record(3, 0, &[std_info(1), file_name(5, &[65; 40], 3), non_resident(ATTR_DATA, 0, 9, &[0x11, 1, 2, 0])]);
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..200_000 {
            let mut r = good.clone();
            for _ in 0..4 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                r[(seed >> 8) as usize % 400] = seed as u8;
            }
            apply_fixup(&mut r);
            let Some(rec) = Record::parse(&r) else { continue };
            for a in rec.attributes() {
                let _ = (a.is_unnamed(), a.data_size(), a.allocated_size(), a.runs().is_some(), a.modified());
                if let Some(v) = a.resident_value() {
                    attribute_list(v);
                }
                if let Some(n) = a.file_name() {
                    n.push_wtf8(&mut Vec::new());
                }
            }
        }
    }

    #[test]
    fn converts_filetime() {
        assert_eq!(unix_seconds(UNIX_EPOCH_FILETIME + 10_000_000), 1);
        assert_eq!(unix_seconds(0), 0);
        assert_eq!(unix_seconds(u64::MAX), u32::MAX);
    }
}
