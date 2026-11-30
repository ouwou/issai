//! Builds an index from a directory walk. Slow, but needs no admin rights: for testing search.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::index::{Batch, Builder, Index, Link, Meta, ROOT_RECORD};

const BATCH: usize = 4096;

pub fn walk(root: &Path) -> Index {
    let mut builder = Builder::default();
    let mut batch = Batch::default();
    batch.files.push((ROOT_RECORD, Meta { is_dir: true, ..Default::default() }));
    let mut next_record = 16;
    let mut queue = VecDeque::from([(root.to_path_buf(), ROOT_RECORD)]);
    while let Some((dir, parent)) = queue.pop_front() {
        for item in fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(meta) = item.metadata() else { continue };
            let record = next_record;
            next_record += 1;
            let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
            let modified = modified.map_or(0, |d| d.as_secs() as u32);
            let is_dir = meta.is_dir();
            batch.files.push((record, Meta { modified, size: meta.len(), is_dir }));
            batch.names.extend_from_slice(item.file_name().as_encoded_bytes());
            batch.links.push(Link { record, parent, name_end: batch.names.len() as u32 });
            if is_dir && !meta.file_type().is_symlink() {
                queue.push_back((item.path(), record));
            }
            if batch.files.len() >= BATCH {
                builder.add(std::mem::take(&mut batch));
            }
        }
    }
    builder.add(batch);
    builder.finish()
}
