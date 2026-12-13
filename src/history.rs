//! What grew and what was freed on a drive over time, by folder and hour.
//!
//! The index is brought up to date all the time anyway, so the difference each change makes is
//! known for free. What little happens in a folder counts for the folder around it, and older hours
//! are put together to days, so that a year fits in about as much room as a photo. It is saved
//! together with the index and only then: after a crash both continue from the same place in the
//! journal of Windows, so that nothing is counted twice.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use crate::space;
use crate::state::{FileState, Shared, State};

const MAGIC: &[u8; 8] = b"ISSAIHS1";
const HOUR: u32 = 3600;
const DAY: u32 = 24 * HOUR;
/// Files of at least this size are listed by name.
const BIG_FILE: u64 = 16 << 20;
/// Folders in which less happened count for the one around them.
const WORTH_LISTING: u64 = 1 << 20;
/// Most rows of an hour or day.
const MOST_ROWS: usize = 200;
/// Most rows of the current hour, before the small ones are put together.
const MOST_OPEN: usize = 4000;
/// For how long single hours are kept.
const HOURS: u32 = 3 * DAY;
const MOST_SAVED: usize = 2 << 20;
/// Of drives about which nothing may be written down.
const MOST_IN_MEMORY: usize = 256 << 10;

/// Bytes on disk, and files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub grown: u64,
    pub freed: u64,
    pub new: u32,
    pub gone: u32,
}

impl Change {
    pub fn net(&self) -> i64 {
        self.grown as i64 - self.freed as i64
    }

    fn gross(&self) -> u64 {
        self.grown + self.freed
    }

    pub fn add(&mut self, other: &Change) {
        self.grown += other.grown;
        self.freed += other.freed;
        self.new += other.new;
        self.gone += other.gone;
    }

    fn without(&self, other: &Change) -> Change {
        Change {
            grown: self.grown.saturating_sub(other.grown),
            freed: self.freed.saturating_sub(other.freed),
            new: self.new.saturating_sub(other.new),
            gone: self.gone.saturating_sub(other.gone),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Row {
    is_file: bool,
    change: Change,
}

/// By path without the drive, as WTF-8; empty for the drive itself.
type Rows = HashMap<Vec<u8>, Row>;

fn put(rows: &mut Rows, path: &[u8], is_file: bool, change: &Change) {
    match rows.get_mut(path) {
        Some(row) => row.change.add(change),
        None => drop(rows.insert(path.to_vec(), Row { is_file, change: *change })),
    }
}

fn folder_of(path: &[u8]) -> &[u8] {
    &path[..path.iter().rposition(|&b| b == b'\\').unwrap_or(0)]
}

/// Counts what is too small to be listed for the folder around it, until few enough are left.
fn fold(rows: &mut Rows, most: usize) {
    let mut factor = 1;
    loop {
        let depth = |path: &[u8]| path.iter().filter(|&&b| b == b'\\').count();
        let mut levels: Vec<Vec<Vec<u8>>> = Vec::new();
        for path in rows.keys() {
            let at = depth(path);
            levels.resize_with(levels.len().max(at + 1), Vec::new);
            levels[at].push(path.clone());
        }
        // The deepest first, as the folders around them may be worth listing then.
        for at in (1..levels.len()).rev() {
            for path in std::mem::take(&mut levels[at]) {
                let row = rows[&path];
                let least = if row.is_file { BIG_FILE } else { WORTH_LISTING };
                if row.change.gross() >= least * factor {
                    continue;
                }
                rows.remove(&path);
                let folder = folder_of(&path);
                if !rows.contains_key(folder) {
                    levels[at - 1].push(folder.to_vec());
                }
                put(rows, folder, false, &row.change);
            }
        }
        if rows.len() <= most {
            return;
        }
        factor *= 2;
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Period {
    /// In seconds since 1970.
    start: u32,
    length: u32,
    rows: Rows,
}

fn put_number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn number(from: &mut &[u8]) -> Option<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = from.split_first()?;
        *from = rest;
        n |= ((byte & 0x7F) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some(n);
        }
    }
    None
}

impl Period {
    /// Each path without what it has in common with the one before.
    fn write(&self, out: &mut Vec<u8>) {
        let mut rows: Vec<_> = self.rows.iter().collect();
        rows.sort_unstable_by_key(|r| r.0);
        for n in [self.start as u64, self.length as u64, rows.len() as u64] {
            put_number(out, n);
        }
        let mut last: &[u8] = &[];
        for (path, row) in rows {
            let same = path.iter().zip(last).take_while(|(a, b)| a == b).count();
            put_number(out, same as u64);
            put_number(out, ((path.len() - same) as u64) << 1 | row.is_file as u64);
            out.extend_from_slice(&path[same..]);
            let c = &row.change;
            for n in [c.grown, c.freed, c.new as u64, c.gone as u64] {
                put_number(out, n);
            }
            last = path;
        }
    }

    fn read(from: &mut &[u8]) -> Option<Self> {
        let (start, length, count) = (number(from)? as u32, number(from)? as u32, number(from)?);
        let mut rows = Rows::new();
        let mut path: Vec<u8> = Vec::new();
        for _ in 0..count {
            path.truncate(number(from)? as usize);
            let rest = number(from)?;
            let (name, after) = from.split_at_checked((rest >> 1) as usize)?;
            path.extend_from_slice(name);
            *from = after;
            let (grown, freed) = (number(from)?, number(from)?);
            let change = Change { grown, freed, new: number(from)? as u32, gone: number(from)? as u32 };
            rows.insert(path.clone(), Row { is_file: rest & 1 != 0, change });
        }
        Some(Self { start, length, rows })
    }
}

fn read_all(mut from: &[u8]) -> Vec<Period> {
    let mut out = Vec::new();
    while !from.is_empty() {
        let Some(period) = Period::read(&mut from) else { break };
        out.push(period);
    }
    out
}

/// Puts older hours together to days, as days are where `offset` seconds have to be added to the
/// time, and forgets the oldest when there is more than `most` bytes. Returns the oldest first.
fn age(periods: Vec<Period>, now: u32, offset: i64, most: usize) -> Vec<u8> {
    let mut groups: HashMap<(u32, u32), (usize, Rows)> = HashMap::new();
    for p in periods {
        let key = if p.length >= DAY || p.start >= now.saturating_sub(HOURS) {
            (p.start, p.length)
        } else {
            let day = DAY as i64;
            (((p.start as i64 + offset).div_euclid(day) * day - offset).max(0) as u32, DAY)
        };
        let (count, rows) = groups.entry(key).or_default();
        *count += 1;
        p.rows.iter().for_each(|(path, row)| put(rows, path, row.is_file, &row.change));
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_unstable_by_key(|g| std::cmp::Reverse(g.0));
    let mut kept = Vec::new();
    let mut size = 0;
    for ((start, length), (count, mut rows)) in groups {
        if count > 1 {
            fold(&mut rows, MOST_ROWS);
        }
        let mut bytes = Vec::new();
        Period { start, length, rows }.write(&mut bytes);
        size += bytes.len();
        if size > most {
            break;
        }
        kept.push(bytes);
    }
    kept.reverse();
    kept.concat()
}

/// What happened on one drive.
#[derive(Default)]
pub struct History {
    /// Where it is saved, unless nothing may be written down.
    file: Option<PathBuf>,
    /// When this began.
    began: u32,
    /// Earlier hours that are not saved yet, or cannot be.
    closed: Vec<u8>,
    /// The hour of the latest change.
    open: Period,
}

/// What a file was before a change.
pub struct Before {
    record: u32,
    time: u32,
    old: Option<(u64, u32, Vec<u8>)>,
    path: Vec<u8>,
}

impl History {
    pub fn open(file: Option<PathBuf>, now: u32) -> Self {
        let began = file.as_ref().and_then(load).map_or(now, |(began, _)| began);
        Self { file, began, ..Self::default() }
    }

    pub fn began(&self) -> u32 {
        self.began
    }

    fn add(&mut self, time: u32, path: &[u8], is_file: bool, change: &Change) {
        let hour = time - time % HOUR;
        // Those that come late count for the latest hour.
        if hour > self.open.start {
            self.close();
            self.open = Period { start: hour, length: HOUR, rows: Rows::new() };
        }
        put(&mut self.open.rows, path, is_file, change);
        if self.open.rows.len() > MOST_OPEN {
            fold(&mut self.open.rows, MOST_OPEN / 2);
        }
    }

    fn close(&mut self) {
        if self.open.rows.is_empty() {
            return;
        }
        fold(&mut self.open.rows, MOST_ROWS);
        self.open.write(&mut self.closed);
        self.open.rows = Rows::new();
        if self.file.is_none() {
            self.closed = age(read_all(&self.closed), self.open.start, offset(), MOST_IN_MEMORY);
        }
    }

    /// To be called whenever the index is saved.
    pub fn save(&mut self, now: u32) -> io::Result<()> {
        let Some(file) = self.file.clone() else { return Ok(()) };
        if self.closed.is_empty() && self.open.rows.is_empty() {
            return Ok(());
        }
        self.close();
        let mut all = load(&file).map_or(Vec::new(), |(_, periods)| periods);
        all.extend(read_all(&self.closed));
        let body = age(all, now, offset(), MOST_SAVED);
        let mut bytes = MAGIC.to_vec();
        bytes.extend(checksum(&body).to_le_bytes());
        bytes.extend(self.began.to_le_bytes());
        bytes.extend(body);
        let temp = file.with_extension("history.tmp");
        fs::write(&temp, bytes)?;
        fs::rename(temp, &file)?;
        self.closed = Vec::new();
        Ok(())
    }

    fn periods(&self) -> Vec<Period> {
        let mut all = self.file.as_ref().and_then(load).map_or(Vec::new(), |(_, periods)| periods);
        all.extend(read_all(&self.closed));
        all.push(self.open.clone());
        all
    }

    /// Takes in what became of files, once the index knows it.
    pub fn record(&mut self, state: &State, before: Vec<Before>) {
        let file = |now: u64, old: u64| now.max(old) >= BIG_FILE;
        for b in before {
            let now = state.entry_of(b.record).map(|e| (state.meta(e), e)).filter(|(m, _)| !m.is_dir);
            let same = match (&b.old, now) {
                (Some((_, parent, name)), Some((_, e))) => state.parent(e) == *parent && state.name(e) == &name[..],
                _ => false,
            };
            if let (true, Some((old, ..)), Some((meta, _))) = (same, &b.old, now) {
                let (grown, freed) = (meta.allocated.saturating_sub(*old), old.saturating_sub(meta.allocated));
                if grown + freed > 0 {
                    let is_file = file(meta.allocated, *old);
                    let path = if is_file { &b.path[..] } else { folder_of(&b.path) };
                    self.add(b.time, path, is_file, &Change { grown, freed, ..Change::default() });
                }
                continue;
            }
            // Only got another name.
            if let (Some((old, parent, _)), Some((meta, e))) = (&b.old, now)
                && state.parent(e) == *parent
                && meta.allocated == *old
            {
                continue;
            }
            if let Some((old, ..)) = b.old {
                let path = if file(old, 0) { &b.path[..] } else { folder_of(&b.path) };
                self.add(b.time, path, file(old, 0), &Change { freed: old, gone: 1, ..Change::default() });
            }
            if let Some((meta, e)) = now {
                let is_file = file(meta.allocated, 0);
                let path = if is_file { state.path(e) } else { state.folder(e) };
                self.add(b.time, &path, is_file, &Change { grown: meta.allocated, new: 1, ..Change::default() });
            }
        }
    }
}

/// What the index knows of files that are about to change, in the order in which they did.
pub fn before(state: &State, fresh: &[(u32, Option<FileState>)], time: impl Fn(u32) -> Option<u32>) -> Vec<Before> {
    let mut out: Vec<Before> = fresh
        .iter()
        .filter_map(|(record, now)| {
            let time = time(*record)?;
            let old = state.entry_of(*record).map(|e| (state.meta(e), e)).filter(|(m, _)| !m.is_dir);
            let now = now.as_ref().filter(|f| !f.meta.is_dir);
            if let (Some((meta, e)), Some(f)) = (old, now)
                && meta.allocated == f.meta.allocated
                && f.links.iter().any(|(p, n)| *p == state.parent(e) && n[..] == *state.name(e))
            {
                return None;
            }
            if old.is_none() && now.is_none() {
                return None;
            }
            let path = old.map_or(Vec::new(), |(_, e)| state.path(e));
            let old = old.map(|(m, e)| (m.allocated, state.parent(e), state.name(e).to_vec()));
            Some(Before { record: *record, time, old, path })
        })
        .collect();
    out.sort_by_key(|b| b.time);
    out
}

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xCBF2_9CE4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x0100_0000_01B3))
}

fn load(file: &PathBuf) -> Option<(u32, Vec<Period>)> {
    let bytes = fs::read(file).ok()?;
    let (head, body) = bytes.split_at_checked(20)?;
    let sum = u64::from_le_bytes(head[8..16].try_into().ok()?);
    let began = u32::from_le_bytes(head[16..].try_into().ok()?);
    (&head[..8] == MAGIC && sum == checksum(body)).then(|| (began, read_all(body)))
}

/// What to add to the time to get that of clocks here, in seconds.
pub fn offset() -> i64 {
    use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    const STANDARD: u32 = 1;
    const DAYLIGHT: u32 = 2;
    let mut zone: TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
    let kind = unsafe { GetTimeZoneInformation(&mut zone) };
    let more = match kind {
        STANDARD => zone.StandardBias,
        DAYLIGHT => zone.DaylightBias,
        _ => 0,
    };
    -60 * (zone.Bias + more) as i64
}

pub fn now() -> u32 {
    std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_secs() as u32
}

// ---- in words

/// When something like `24h`, `7d`, `2w`, `today`, `yesterday` or `2026-12-10` began.
pub fn since(text: &str, now: u32, offset: i64) -> Option<u32> {
    let text = text.trim().to_lowercase();
    let midnight = |days: i64| {
        let today = (now as i64 + offset).div_euclid(DAY as i64);
        u32::try_from((today - days) * DAY as i64 - offset).ok()
    };
    match text.as_str() {
        "today" => return midnight(0),
        "yesterday" => return midnight(1),
        "all" | "" => return Some(0),
        _ => {}
    }
    if let [year, month, day] = text.split('-').map(|p| p.parse::<i64>().ok()).collect::<Option<Vec<_>>>()?[..]
        && (1970..2100).contains(&year)
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
    {
        // Days since 1970, with years that begin in March.
        let (y, m) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
        let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
        return u32::try_from(days * DAY as i64 - offset).ok();
    }
    None
}

/// The same with lengths of time, which are more common.
pub fn start_of(text: &str, now: u32, offset: i64) -> Option<u32> {
    let text = text.trim().to_lowercase();
    let digits = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let unit = match text[digits..].trim() {
        "h" | "hour" | "hours" => HOUR,
        "d" | "day" | "days" => DAY,
        "w" | "week" | "weeks" => 7 * DAY,
        "mo" | "month" | "months" => 30 * DAY,
        _ => return since(&text, now, offset),
    };
    let count: u64 = text[..digits].parse().ok().filter(|&n| n > 0)?;
    Some(now.saturating_sub((count * unit as u64).min(now as u64) as u32))
}

/// A time here, such as `2026-12-12 17:00`.
pub fn clock(time: u32, offset: i64) -> String {
    let local = time as i64 + offset;
    let (days, seconds) = (local.div_euclid(DAY as i64) + 719_468, local.rem_euclid(DAY as i64));
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let m = (5 * of_year + 2) / 153;
    let (day, month) = (of_year - (153 * m + 2) / 5 + 1, if m < 10 { m + 3 } else { m - 9 });
    let year = year + era * 400 + (month <= 2) as i64;
    format!("{year}-{month:02}-{day:02} {:02}:{:02}", seconds / 3600, seconds % 3600 / 60)
}

/// `+1.5 GB` or `-300 MB`.
pub fn signed(bytes: i64) -> String {
    let sign = if bytes < 0 { "-" } else { "+" };
    sign.to_string() + &space::human(bytes.unsigned_abs())
}

impl Report {
    /// For the console and for Claude.
    pub fn describe(&self, place: &str, from: u32, now: u32, offset: i64) -> String {
        let begin = from.max(self.began);
        let place = if place.trim().is_empty() { "all drives" } else { place.trim() };
        let mut out = format!("What changed in {place} since {}\n", clock(begin, offset));
        if from > 0 && self.began > from {
            out += "issai has only recorded this since then; earlier changes are not known.\n";
        }
        let t = &self.total;
        if t.gross() == 0 {
            return out + "Nothing grew or shrank.\n";
        }
        out += &format!(
            "In total {}: {} more and {} freed, {} files new and {} gone\n\n",
            signed(t.net()),
            space::human(t.grown),
            space::human(t.freed),
            t.new,
            t.gone
        );
        for i in &self.items {
            let what = match (i.exists, i.rest, i.is_file) {
                (false, ..) => " (gone by now)",
                (_, true, _) => " (the rest of it)",
                (_, _, false) if !i.path.ends_with('\\') => "\\",
                _ => "",
            };
            let both = i.change.grown > 0 && i.change.freed > i.change.grown / 10;
            let more = if both {
                format!("  ({} more, {} freed)", space::human(i.change.grown), space::human(i.change.freed))
            } else {
                String::new()
            };
            out += &format!("{:>10}  {}{what}{more}\n", signed(i.change.net()), i.path);
        }
        out += "\nWhen:\n";
        // Hours of the last day, and whole days before that.
        let mut times: Vec<(String, Change)> = Vec::new();
        for s in &self.slots {
            let hourly = s.length < DAY && s.start + DAY > now;
            let name = clock(s.start, offset);
            let name = if hourly { name } else { name[..10].to_string() };
            match times.last_mut() {
                Some((last, change)) if *last == name => change.add(&s.change),
                _ => times.push((name, s.change)),
            }
        }
        for (name, c) in times.iter().rev().take(40) {
            out += &format!(
                "  {name:<16}  {:>10}  ({} more, {} freed)\n",
                signed(c.net()),
                space::human(c.grown),
                space::human(c.freed)
            );
        }
        out
    }
}

// ---- finding out what is to blame

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    /// With the drive.
    pub path: String,
    pub is_file: bool,
    /// Without what is in the items that are inside it.
    pub rest: bool,
    /// Whether it is still there.
    pub exists: bool,
    pub change: Change,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Slot {
    pub start: u32,
    pub length: u32,
    pub change: Change,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// When the records begin. The latest of all drives asked about.
    pub began: u32,
    pub total: Change,
    /// What accounts for most of it, the most grown first.
    pub items: Vec<Item>,
    /// Hours and days in which something happened, the oldest first.
    pub slots: Vec<Slot>,
    /// Every drive there is, such as `C:`, also when asked about one.
    pub drives: Vec<String>,
}

/// Things that did less than this part of it all are not worth a line.
const FINEST: u64 = 1000;

#[derive(Default)]
struct Node {
    is_file: bool,
    /// With everything inside.
    change: Change,
    /// What happened inside, whether it grew or was freed.
    weight: u64,
    children: Vec<Vec<u8>>,
}

/// What splitting a folder into more parts than this would tell nobody.
const MOST_PARTS: usize = 8;
const MOST_FILES: usize = 3;

struct Tree(HashMap<Vec<u8>, Node>);

impl Tree {
    /// `inside` is where to begin; nothing outside of it may be among the rows.
    fn new(rows: &Rows, inside: &[u8]) -> Self {
        let mut nodes: HashMap<Vec<u8>, Node> = HashMap::new();
        nodes.insert(inside.to_vec(), Node::default());
        for (path, row) in rows {
            let mut at = &path[..];
            let mut below: Option<&[u8]> = None;
            loop {
                let is_new = !nodes.contains_key(at);
                let node = nodes.entry(at.to_vec()).or_default();
                node.change.add(&row.change);
                node.weight += row.change.net().unsigned_abs();
                node.is_file |= row.is_file && below.is_none();
                if let Some(b) = below {
                    node.children.push(b.to_vec());
                }
                below = is_new.then_some(at);
                if at.len() <= inside.len() {
                    break;
                }
                at = folder_of(at);
            }
        }
        Self(nodes)
    }

    /// Goes into folders as long as a few things in them account for what happened there.
    fn pick(&self, at: &[u8], is_start: bool, least: u64, out: &mut Vec<(Vec<u8>, bool, Change)>) {
        let node = &self.0[at];
        let big: Vec<&Vec<u8>> = node.children.iter().filter(|c| self.0[*c].weight >= least).collect();
        let files = big.iter().filter(|c| self.0[**c].is_file).count();
        if big.is_empty() || (!is_start && (big.len() > MOST_PARTS || files > MOST_FILES)) {
            out.push((at.to_vec(), false, node.change));
            return;
        }
        let (mut rest, mut weight) = (node.change, node.weight);
        for child in big {
            self.pick(child, false, least, out);
            rest = rest.without(&self.0[child].change);
            weight = weight.saturating_sub(self.0[child].weight);
        }
        if weight >= least / 2 {
            out.push((at.to_vec(), true, rest));
        }
    }
}

/// What happened from `from` until `to` in a folder, or on every drive for an empty path.
pub fn report(volumes: &[Arc<Shared>], path: &str, from: u32, to: u32, limit: usize) -> Result<Report, String> {
    let (asked, inside) = if path.trim().is_empty() {
        (volumes.iter().collect(), String::new())
    } else {
        let (volume, inner) = space::locate(volumes, path)?;
        (vec![volume], inner)
    };
    let inside = inside.trim_end_matches('\\');
    // What is below the folder asked about, however that is written.
    let below = |path: &[u8]| -> Option<usize> {
        let depth = inside.matches('\\').count();
        let ends = path.iter().enumerate().skip(1).filter(|(_, b)| **b == b'\\').map(|(i, _)| i).chain([path.len()]);
        let end = if depth == 0 { 0 } else { ends.take(depth).nth(depth - 1)? };
        (String::from_utf8_lossy(&path[..end]).to_lowercase() == inside.to_lowercase()).then_some(end)
    };
    let drives = volumes.iter().map(|v| v.prefix.clone()).collect();
    let mut out = Report { drives, ..Report::default() };
    let mut slots: HashMap<(u32, u32), Change> = HashMap::new();
    let mut drives: Vec<(&Arc<Shared>, Rows)> = Vec::new();
    for volume in asked {
        let (began, periods) = {
            let history = volume.history.lock().unwrap();
            (history.began(), history.periods())
        };
        out.began = out.began.max(began);
        let mut rows = Rows::new();
        for p in periods.iter().filter(|p| p.start < to && p.start + p.length > from) {
            for (path, row) in &p.rows {
                let Some(end) = below(path) else { continue };
                put(&mut rows, &[inside.as_bytes(), &path[end..]].concat(), row.is_file, &row.change);
                slots.entry((p.start, p.length)).or_default().add(&row.change);
                out.total.add(&row.change);
            }
        }
        drives.push((volume, rows));
    }
    let weight: u64 = drives.iter().flat_map(|d| d.1.values()).map(|r| r.change.net().unsigned_abs()).sum();
    drives.retain(|d| !d.1.is_empty());
    let trees: Vec<Tree> = drives.iter().map(|d| Tree::new(&d.1, inside.as_bytes())).collect();
    // As much detail as fits.
    let mut least = (weight / limit.max(1) as u64).max(1);
    let pick = |least: u64| -> Vec<Vec<_>> {
        let each = trees.iter().map(|tree| {
            let mut picked = Vec::new();
            tree.pick(inside.as_bytes(), true, least, &mut picked);
            picked
        });
        each.collect()
    };
    let mut picks = pick(least);
    while least > 1 && least > weight / FINEST {
        least /= 2;
        let finer = pick(least);
        if finer.iter().map(Vec::len).sum::<usize>() > limit {
            break;
        }
        picks = finer;
    }
    for ((volume, rows), picked) in drives.iter().zip(picks) {
        let state = volume.state.read().unwrap();
        for (path, rest, change) in picked {
            let inner = String::from_utf8_lossy(&path).into_owned();
            let exists = path.is_empty() || space::find(&state, &inner).is_some();
            let is_file = rows.get(&path).is_some_and(|r| r.is_file);
            let path = if path.is_empty() { format!(r"{}\", volume.prefix) } else { volume.prefix.clone() + &inner };
            out.items.push(Item { path, is_file, rest, exists, change });
        }
    }
    out.items.sort_by_key(|i| std::cmp::Reverse(i.change.net()));
    out.slots = slots.into_iter().map(|((start, length), change)| Slot { start, length, change }).collect();
    out.slots.sort_by_key(|s| (s.start, s.length));
    Ok(out)
}

/// Two drives with a made-up month, for tests and to look at.
#[cfg(test)]
pub fn sample() -> Vec<Arc<Shared>> {
    const ROOT: u32 = crate::index::ROOT_RECORD;
    const MB: u64 = 1 << 20;
    let now = now();
    let make = |prefix: &str, files: &[(&str, bool, u32, i64)]| {
        let shared = Shared::new(prefix.into(), State::empty());
        let mut made: HashMap<String, u32> = HashMap::from([(String::new(), ROOT)]);
        let mut state = shared.state.write().unwrap();
        let mut apply = |record: u32, parent: u32, name: &str, is_dir: bool| {
            let meta = crate::index::Meta { modified: 0, size: 0, allocated: 0, is_dir };
            state.apply(record, Some(FileState { meta, links: vec![(parent, name.into())] }));
        };
        apply(ROOT, ROOT, ".", true);
        let mut history = shared.history.lock().unwrap();
        history.began = now - 20 * DAY;
        let mut events: Vec<_> = files.iter().collect();
        events.sort_by_key(|f| std::cmp::Reverse(f.2));
        for &&(path, exists, ago, mb) in &events {
            let bytes = mb.unsigned_abs() * MB;
            let is_file = path.rsplit('\\').next().is_some_and(|n| n.contains('.'));
            let change = match mb {
                0.. => Change { grown: bytes, new: 1 + mb as u32 / 90, ..Change::default() },
                _ => Change { freed: bytes, gone: 1 + bytes as u32 / (90 << 20), ..Change::default() },
            };
            history.add(now - ago * HOUR, path.as_bytes(), is_file, &change);
            let mut at = String::new();
            for name in path.split('\\').skip(1).take_while(|_| exists) {
                let parent = made[&at];
                at = format!(r"{at}\{name}");
                let next = 100 + made.len() as u32;
                if !made.contains_key(&at) {
                    apply(next, parent, name, at != path || !is_file);
                    made.insert(at.clone(), next);
                }
            }
        }
        drop((state, history));
        shared
    };
    let c = [
        (r"\Users\sam\AppData\Local\Temp", true, 0, 310),
        (r"\Users\sam\AppData\Local\Temp", true, 3, 940),
        (r"\Users\sam\AppData\Local\Temp", true, 4, -700),
        (r"\Users\sam\Downloads\ubuntu-26.04-desktop.iso", true, 5, 6100),
        (r"\Users\sam\Downloads\backup-old.zip", false, 9, -4300),
        (r"\Windows\SoftwareDistribution\Download", true, 11, 1850),
        (r"\Windows\SoftwareDistribution\Download", true, 13, -900),
        (r"\Program Files\Blender Foundation", true, 16, 1240),
        (r"\Users\sam\AppData\Local\Docker\wsl\data.vhdx", true, 18, 3600),
        (r"\ProgramData\Package Cache", true, 20, 420),
        (r"\Users\sam\AppData\Local\Docker\wsl\data.vhdx", true, 70, 5200),
        (r"\Windows\Installer", true, 190, 2300),
        (r"\Users\sam\AppData\Local\CrashDumps\game.exe.dmp", true, 300, 7400),
    ];
    let h = [
        (r"\code\app\target\debug", true, 1, 2900),
        (r"\code\app\target\debug", true, 2, 1700),
        (r"\code\app\target\release", true, 6, 640),
        (r"\code\site\node_modules", true, 8, 780),
        (r"\code\old\target", false, 14, -8200),
        (r"\Games\Some Game", true, 22, 4100),
        (r"\Games\Some Game", true, 120, 21000),
        (r"\Recordings\2026-12-03.mkv", true, 220, 14800),
    ];
    vec![make("C:", &c), make("H:", &h)]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1 << 20;

    fn grown(mb: u64) -> Change {
        Change { grown: mb * MB, new: 1, ..Change::default() }
    }

    fn freed(mb: u64) -> Change {
        Change { freed: mb * MB, gone: 1, ..Change::default() }
    }

    fn rows(all: &[(&str, bool, Change)]) -> Rows {
        let mut out = Rows::new();
        all.iter().for_each(|(p, f, c)| put(&mut out, p.as_bytes(), *f, c));
        out
    }

    #[test]
    fn puts_small_things_together() {
        let mut r = rows(&[
            (r"\a\big.iso", true, grown(700)),
            (r"\a\small.zip", true, grown(3)),
            (r"\b\c\d", false, Change { grown: 300 << 10, new: 2, ..Change::default() }),
            (r"\b\c\e", false, Change { grown: 900 << 10, new: 1, ..Change::default() }),
            (r"\f", false, Change { grown: 5, ..Change::default() }),
        ]);
        let total: u64 = r.values().map(|r| r.change.grown).sum();
        fold(&mut r, 100);
        assert_eq!(r.values().map(|r| r.change.grown).sum::<u64>(), total);
        let mut paths: Vec<_> = r.keys().map(|p| String::from_utf8_lossy(p).into_owned()).collect();
        paths.sort();
        assert_eq!(paths, ["", r"\a", r"\a\big.iso", r"\b\c"]);
        assert_eq!(r[&br"\b\c"[..]].change, Change { grown: 1200 << 10, new: 3, ..Change::default() });

        let many: Vec<String> = (0..1000).map(|i| format!(r"\x\{i}")).collect();
        let mut r = rows(&many.iter().map(|p| (&p[..], false, grown(2))).collect::<Vec<_>>());
        fold(&mut r, 50);
        assert_eq!((r.len(), r[&br"\x"[..]].change.grown), (1, 2000 * MB));
    }

    #[test]
    fn writes_and_reads() {
        let all = [
            Period {
                start: 3600,
                length: HOUR,
                rows: rows(&[(r"\a\b", false, grown(3)), (r"\a\bc.x", true, freed(9))]),
            },
            Period { start: 7200, length: DAY, rows: rows(&[("", false, grown(1)), (r"\файл", true, grown(99))]) },
        ];
        let mut bytes = Vec::new();
        all.iter().for_each(|p| p.write(&mut bytes));
        assert_eq!(read_all(&bytes), all);
        // Damage loses only what comes after it, and never stops anything.
        for cut in 0..bytes.len() {
            assert!(read_all(&bytes[..cut]).len() < 2);
        }
    }

    #[test]
    fn makes_days_of_older_hours() {
        let now = 100 * DAY + 5 * HOUR;
        let hour = |start, mb| Period { start, length: HOUR, rows: rows(&[(r"\a", false, grown(mb))]) };
        // Two hours west, so that the day before ends two hours into the next.
        let offset = -2 * HOUR as i64;
        let old = 90 * DAY;
        let all = vec![hour(old, 1), hour(old + 3 * HOUR, 2), hour(old + 4 * HOUR, 4), hour(now - 5 * HOUR, 8)];
        let read = read_all(&age(all.clone(), now, offset, 1 << 20));
        let short: Vec<_> = read.iter().map(|p| (p.start, p.length, p.rows[&br"\a"[..]].change.grown / MB)).collect();
        assert_eq!(short, [(old - 22 * HOUR, DAY, 1), (old + 2 * HOUR, DAY, 6), (now - 5 * HOUR, HOUR, 8)]);
        // Only the latest fits.
        let read = read_all(&age(all, now, offset, 20));
        assert_eq!(read.iter().map(|p| p.start).collect::<Vec<_>>(), [now - 5 * HOUR]);
    }

    #[test]
    fn survives_being_saved() {
        let dir = std::env::temp_dir().join(format!("issai-history-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("x.history");
        let now = 1_800_000_000 / HOUR * HOUR;
        let mut h = History::open(Some(file.clone()), now);
        h.add(now, br"\a", false, &grown(5));
        h.add(now + HOUR, br"\b", false, &grown(6));
        h.save(now + HOUR).unwrap();
        // The same hour goes on.
        h.add(now + HOUR + 60, br"\b", false, &grown(7));
        h.save(now + HOUR + 60).unwrap();
        let h = History::open(Some(file.clone()), now + 9 * HOUR);
        assert_eq!(h.began(), now);
        let all = h.periods();
        let of = |start, path: &str| {
            let rows = all.iter().filter(|p| p.start == start).filter_map(|p| p.rows.get(path.as_bytes()));
            rows.map(|r| r.change.grown / MB).sum::<u64>()
        };
        assert_eq!((of(now, r"\a"), of(now + HOUR, r"\b")), (5, 13));
        assert_eq!(all.iter().filter(|p| p.start == now + HOUR).count(), 1);

        fs::write(&file, b"nonsense").unwrap();
        assert_eq!(History::open(Some(file), now).periods().len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn understands_times() {
        let now = 1_800_000_000; // 2027-01-15 08:00 UTC
        let offset = -5 * HOUR as i64;
        assert_eq!(clock(now, 0), "2027-01-15 08:00");
        assert_eq!(clock(now, offset), "2027-01-15 03:00");
        assert_eq!(clock(951_782_400, 0), "2000-02-29 00:00");
        for (text, want) in [
            ("24h", "2027-01-14 03:00"),
            ("7 days", "2027-01-08 03:00"),
            ("2w", "2027-01-01 03:00"),
            ("today", "2027-01-15 00:00"),
            ("Yesterday", "2027-01-14 00:00"),
            ("2026-12-31", "2026-12-31 00:00"),
            ("2024-02-29", "2024-02-29 00:00"),
        ] {
            assert_eq!(clock(start_of(text, now, offset).unwrap(), offset), want, "{text}");
        }
        assert_eq!(start_of("all", now, offset), Some(0));
        for text in ["x", "0h", "5 parsecs", "2026-13-01", "2026-12", "-3d"] {
            assert_eq!(start_of(text, now, offset), None, "{text}");
        }
    }

    fn file(parent: u32, name: &str, allocated: u64) -> FileState {
        let meta = crate::index::Meta { modified: 0, size: allocated, allocated, is_dir: false };
        FileState { meta, links: vec![(parent, name.into())] }
    }

    fn folder(parent: u32, name: &str) -> FileState {
        let mut f = file(parent, name, 0);
        f.meta.is_dir = true;
        f
    }

    /// As the engine does.
    fn apply(volume: &Shared, time: u32, fresh: Vec<(u32, Option<FileState>)>) {
        let mut state = volume.state.write().unwrap();
        let before = before(&state, &fresh, |_| Some(time));
        fresh.into_iter().for_each(|(r, f)| state.apply(r, f));
        volume.history.lock().unwrap().record(&state, before);
    }

    #[test]
    fn follows_files() {
        const ROOT: u32 = crate::index::ROOT_RECORD;
        let c = Shared::new("C:".into(), State::empty());
        let hour = 1_800_000_000;
        apply(&c, hour, vec![(ROOT, Some(folder(ROOT, ".")))]);
        // The file comes before the folder that it is in, as the records are numbered.
        apply(&c, hour, vec![(50, Some(file(60, "a.bin", 100 * MB))), (60, Some(folder(ROOT, "Data")))]);
        apply(&c, hour, vec![(51, Some(file(60, "b.txt", 2 * MB)))]);
        apply(&c, hour + HOUR, vec![(50, Some(file(60, "a.bin", 150 * MB)))]);
        // Another name changes nothing, nor does reading it again.
        apply(&c, hour + HOUR, vec![(51, Some(file(60, "c.txt", 2 * MB)))]);
        apply(&c, hour + HOUR, vec![(51, Some(file(60, "c.txt", 2 * MB)))]);
        // Moved elsewhere, and then everything is deleted at once.
        apply(&c, hour + 2 * HOUR, vec![(61, Some(folder(ROOT, "Other")))]);
        apply(&c, hour + 2 * HOUR, vec![(50, Some(file(61, "a.bin", 150 * MB)))]);
        apply(&c, hour + 3 * HOUR, vec![(50, None), (51, None), (60, None), (61, None)]);

        let volumes = [c];
        let get = |path: &str, from: u32, to: u32| report(&volumes, path, from, to, 20).unwrap();
        let short = |r: &Report| -> Vec<(String, i64)> {
            r.items.iter().map(|i| (i.path.clone(), i.change.net() / MB as i64)).collect()
        };
        assert_eq!(short(&get("", 0, hour + HOUR)), [(r"C:\Data\a.bin".into(), 100), (r"C:\Data".into(), 2)]);
        assert_eq!(short(&get("", hour + HOUR, hour + 2 * HOUR)), [(r"C:\Data\a.bin".into(), 50)]);
        let moved = get("", hour + 2 * HOUR, hour + 3 * HOUR);
        assert_eq!(short(&moved), [(r"C:\Other\a.bin".into(), 150), (r"C:\Data\a.bin".into(), -150)]);
        assert_eq!((moved.total.net(), moved.items[0].exists, moved.items[0].is_file), (0, false, true));
        let all = get("", 0, u32::MAX);
        assert_eq!((all.total.net(), all.total.new, all.total.gone, all.slots.len()), (0, 3, 3, 4));
        // However it is written.
        let other = get(r"c:\OTHER\", 0, u32::MAX);
        assert_eq!((other.total.grown, other.total.freed), (150 * MB, 150 * MB));
        assert_eq!(get(r"C:\Oth", 0, u32::MAX).total, Change::default());
        assert!(report(&volumes, r"X:\", 0, 1, 20).is_err());
        let text = all.describe("", 0, hour + 4 * HOUR, 0);
        assert!(text.contains("302 MB more and 302 MB freed, 3 files new and 3 gone"), "{text}");
    }

    /// As busy as the busiest hour seen on a Windows drive, every hour for two months.
    /// `cargo test --release --lib costs_little -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn costs_little() {
        const ROOT: u32 = crate::index::ROOT_RECORD;
        let (folders, files, hours) = (4_000, 56_000, 60 * 24);
        let c = Shared::new("C:".into(), State::empty());
        let at = std::env::temp_dir().join(format!("issai-cost-{}.history", std::process::id()));
        let start = now() - hours * HOUR;
        *c.history.lock().unwrap() = History::open(Some(at.clone()), start);
        apply(&c, start, vec![(ROOT, Some(folder(ROOT, ".")))]);
        for n in 0..folders {
            let parent = if n < 50 { ROOT } else { 100 + n / 12 };
            apply(&c, start, vec![(100 + n, Some(folder(parent, &format!("Some Folder {n}"))))]);
        }
        let mut random = 1u32;
        let mut next = || {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            random >> 8
        };
        let (mut spent, mut saving) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
        let mut most = 0;
        for h in 0..hours {
            // The first day in full, and then only as much as ends up in the file.
            let count = if h < 24 { files } else { 2_000 };
            for _ in 0..count / 500 {
                let fresh: Vec<_> = (0..500)
                    .map(|_| {
                        let n = next();
                        let size = (next() as u64 % 400) << if n % 50 == 0 { 17 } else { 12 };
                        (10_000 + n % files, Some(file(100 + n % folders, &format!("file {n}.tmp"), size)))
                    })
                    .collect();
                let mut state = c.state.write().unwrap();
                let begun = std::time::Instant::now();
                let before = before(&state, &fresh, |_| Some(start + h * HOUR));
                let mut taken = begun.elapsed();
                fresh.into_iter().for_each(|(r, f)| state.apply(r, f));
                let begun = std::time::Instant::now();
                c.history.lock().unwrap().record(&state, before);
                taken += begun.elapsed();
                if h < 24 {
                    spent += taken;
                }
            }
            let begun = std::time::Instant::now();
            c.history.lock().unwrap().save(start + h * HOUR).unwrap();
            saving = begun.elapsed();
            most = most.max(fs::metadata(&at).unwrap().len());
        }
        let begun = std::time::Instant::now();
        let all = report(&[c], "", 0, u32::MAX, 40).unwrap();
        println!(
            "{:.0} ms of processor time per hour with {files} changes; {:.0} ms to save; {} KB at most; {:.0} ms for a \
             report on {} of time with {} items",
            spent.as_secs_f64() * 1e3 / 24.0,
            saving.as_secs_f64() * 1e3,
            most >> 10,
            begun.elapsed().as_secs_f64() * 1e3,
            all.slots.len(),
            all.items.len()
        );
        fs::remove_file(at).unwrap();
    }

    #[test]
    fn finds_what_is_to_blame() {
        let mut all = vec![
            (r"\Users\me\Downloads\film.mkv".to_string(), true, grown(4000)),
            (r"\Users\me\AppData\Local\Cache".to_string(), false, grown(900)),
            (r"\Users\me\AppData\Local\Other".to_string(), false, grown(10)),
            (r"\Windows\Temp".to_string(), false, freed(2500)),
        ];
        // A game is one thing, however many big files it has.
        all.extend((0..40).map(|i| (format!(r"\Games\Game\data\{i}.pak"), true, grown(200))));
        let rows = rows(&all.iter().map(|(p, f, c)| (&p[..], *f, *c)).collect::<Vec<_>>());
        let weight: u64 = rows.values().map(|r| r.change.net().unsigned_abs()).sum();
        let mut picked = Vec::new();
        Tree::new(&rows, b"").pick(b"", true, weight / 20, &mut picked);
        let mut short: Vec<_> =
            picked.iter().map(|(p, r, c)| (String::from_utf8_lossy(p).into_owned(), *r, c.net() / MB as i64)).collect();
        short.sort_by_key(|s| -s.2);
        assert_eq!(
            short,
            [
                (r"\Games\Game\data".into(), false, 8000),
                (r"\Users\me\Downloads\film.mkv".into(), false, 4000),
                (r"\Users\me\AppData\Local\Cache".into(), false, 900),
                (r"\Windows\Temp".into(), false, -2500),
            ]
        );
    }
}
