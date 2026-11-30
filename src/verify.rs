//! Cross-checks an index against a normal directory walk.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::index::ROOT_RECORD;
use crate::state::State;

const SAMPLES: usize = 10;

#[derive(Default)]
pub struct Report {
    pub checked: u64,
    pub missing: Vec<PathBuf>,
    pub extra: Vec<PathBuf>,
    pub wrong_kind: Vec<PathBuf>,
    pub wrong_size: Vec<PathBuf>,
    pub wrong_time: Vec<PathBuf>,
    /// NTFS saves directory timestamps lazily, so these may lag.
    pub wrong_dir_time: Vec<PathBuf>,
    /// Mismatches on items modified since the scan began, which are expected.
    pub changed_since: u64,
    /// Directories the walk could not list, so their contents were not compared.
    pub unreadable: u64,
}

impl Report {
    /// Ignoring folder times, which are best-effort.
    pub fn is_clean(&self) -> bool {
        [&self.missing, &self.extra, &self.wrong_kind, &self.wrong_size, &self.wrong_time].iter().all(|l| l.is_empty())
            && self.unreadable == 0
    }

    pub fn print(&self) {
        println!(
            "  verify: {} items compared, {} unreadable folders skipped, {} changed since the scan",
            self.checked, self.unreadable, self.changed_since,
        );
        for (what, list) in [
            ("missing from index", &self.missing),
            ("only in index", &self.extra),
            ("wrong kind", &self.wrong_kind),
            ("wrong size", &self.wrong_size),
            ("wrong time", &self.wrong_time),
            ("wrong folder time", &self.wrong_dir_time),
        ] {
            println!("    {what}: {}{}", list.len(), extensions(list));
            for p in list.iter().take(SAMPLES) {
                println!("      {}", p.display());
            }
        }
    }
}

/// Counts per extension, most common first.
fn extensions(list: &[PathBuf]) -> String {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for p in list {
        let ext = p.extension().map_or("(none)".into(), |e| e.to_string_lossy().into_owned());
        *counts.entry(ext).or_default() += 1;
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by_key(|c| std::cmp::Reverse(c.1));
    counts.iter().take(4).map(|(e, n)| format!("  {e}: {n}")).collect()
}

/// `root` must be an absolute path on the scanned volume.
pub fn verify(index: &State, root: &Path, scan_start: SystemTime) -> io::Result<Report> {
    // Children of each directory, as ranges into a parent-sorted permutation.
    let mut by_parent: Vec<u32> = (0..index.entry_bound()).filter(|&e| index.is_live(e)).collect();
    by_parent.sort_unstable_by_key(|&e| index.parent(e));
    let children = |dir: u32| -> HashMap<&[u8], u32> {
        let lo = by_parent.partition_point(|&e| index.parent(e) < dir);
        by_parent[lo..]
            .iter()
            .take_while(|&&e| index.parent(e) == dir)
            // The root directory is its own parent.
            .filter(|&&e| index.record_of(e) != ROOT_RECORD)
            .map(|&e| (index.name(e), e))
            .collect()
    };

    let mut dir = ROOT_RECORD;
    for part in root.components().skip(2) {
        let want = part.as_os_str().as_encoded_bytes();
        let kids = children(dir);
        let &e = kids
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(want))
            .map(|(_, e)| e)
            .ok_or_else(|| io::Error::other(format!("{} is not in the index", root.display())))?;
        dir = index.record_of(e);
    }

    let mut report = Report::default();
    let mut stack = vec![(root.to_path_buf(), dir)];
    while let Some((path, dir)) = stack.pop() {
        let Ok(listing) = fs::read_dir(&path) else {
            report.unreadable += 1;
            continue;
        };
        let mut kids = children(dir);
        for item in listing.flatten() {
            let name = item.file_name();
            let Some(e) = kids.remove(name.as_encoded_bytes()) else {
                report.missing.push(item.path());
                continue;
            };
            // Directory listings can carry stale sizes, so query the file itself.
            let Ok(meta) = fs::symlink_metadata(item.path()) else { continue };
            report.checked += 1;
            let reparse = meta.file_type().is_symlink();
            let modified = meta.modified().ok();
            let secs = modified
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| u32::try_from(d.as_secs()).unwrap_or(u32::MAX));
            let wrong_kind = !reparse && meta.is_dir() != index.meta(e).is_dir;
            let wrong_size = meta.is_file() && meta.len() != index.meta(e).size;
            let wrong_time = secs != index.meta(e).modified;
            if (wrong_kind || wrong_size || wrong_time) && modified.is_some_and(|t| t >= scan_start) {
                report.changed_since += 1;
            } else {
                for (wrong, list) in [
                    (wrong_kind, &mut report.wrong_kind),
                    (wrong_size, &mut report.wrong_size),
                    (wrong_time && !meta.is_dir(), &mut report.wrong_time),
                    (wrong_time && meta.is_dir(), &mut report.wrong_dir_time),
                ] {
                    if wrong {
                        list.push(item.path());
                    }
                }
            }
            if meta.is_dir() && !reparse {
                stack.push((item.path(), index.record_of(e)));
            }
        }
        report
            .extra
            .extend(kids.keys().filter(|_| dir != ROOT_RECORD).map(|n| path.join(String::from_utf8_lossy(n).as_ref())));
    }
    Ok(report)
}
