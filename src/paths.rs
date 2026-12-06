//! Answers path conditions per folder, so that everything in a folder shares one answer.

use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

use crate::index::ROOT_RECORD;
use crate::query::PathTerm;
use crate::state::State;

const KNOWN: u8 = 1;
const CONTAINS: u8 = 2;
const ENDS: u8 = 4;
const MAX_DEPTH: usize = 1024;

/// One path term's answers, by folder record. Shared between threads: computing an answer twice
/// is harmless.
pub struct Memo(Box<[AtomicU8]>);

impl Memo {
    pub fn new(state: &State) -> Self {
        let added = state.overlay.by_record.keys().max().map_or(0, |r| *r as usize + 1);
        let len = (state.base.present.bits.0.len() * 64).max(added);
        // Zeroed pages come straight from Windows and cost nothing until touched.
        let zeros = Box::into_raw(vec![0u8; len].into_boxed_slice());
        // SAFETY: AtomicU8 has the same layout as u8.
        Self(unsafe { Box::from_raw(zeros as *mut [AtomicU8]) })
    }

    /// Whether the folder's path with a trailing `\` (contains the term, ends with its first
    /// part).
    pub fn folder(&self, state: &State, prefix: &str, term: &PathTerm, record: u32) -> (bool, bool) {
        let flags = self.get(record).unwrap_or_else(|| self.compute(state, prefix, term, record));
        (flags & CONTAINS != 0, flags & ENDS != 0)
    }

    fn get(&self, record: u32) -> Option<u8> {
        let flags = self.0.get(record as usize)?.load(Relaxed);
        (flags & KNOWN != 0).then_some(flags)
    }

    fn compute(&self, state: &State, prefix: &str, term: &PathTerm, record: u32) -> u8 {
        let mut chain = Vec::new();
        let mut at = record;
        let mut flags = loop {
            if let Some(known) = self.get(at) {
                break known;
            }
            chain.push(at);
            // The depth cap guards against cycles seen mid-update.
            match parent(state, at) {
                Some(p) if chain.len() < MAX_DEPTH => at = p,
                _ => break 0,
            }
        };
        // Enough of each folder's path for either text.
        let needed = term.whole.len.max(term.split.as_ref().map_or(0, |s| s.0.len));
        for &folder in chain.iter().rev() {
            let text = tail(state, prefix, folder, needed);
            flags = KNOWN | (flags & CONTAINS);
            if term.whole.is_in(&text) {
                flags |= CONTAINS;
            }
            if term.split.as_ref().is_some_and(|s| s.0.ends(&text)) {
                flags |= ENDS;
            }
            if let Some(slot) = self.0.get(folder as usize) {
                slot.store(flags, Relaxed);
            }
        }
        flags
    }
}

fn parent(state: &State, record: u32) -> Option<u32> {
    if record == ROOT_RECORD {
        return None;
    }
    state.entry_of(record).map(|e| state.parent(e))
}

/// The end of the folder's path, with a trailing `\`: its own name and at least `before` bytes
/// in front of that, as far as there are any.
fn tail(state: &State, prefix: &str, record: u32, before: usize) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    let mut len = 0;
    let mut at = record;
    while parts.len() < MAX_DEPTH {
        let entry = state.entry_of(at);
        let (Some(entry), false) = (entry, at == ROOT_RECORD) else {
            parts.push(prefix.as_bytes());
            break;
        };
        let name = state.name(entry);
        parts.push(name);
        if parts.len() > 1 {
            len += name.len() + 1;
            if len >= before {
                break;
            }
        }
        at = state.parent(entry);
    }
    let mut out = Vec::new();
    for part in parts.iter().rev() {
        out.extend_from_slice(part);
        out.push(b'\\');
    }
    out
}
