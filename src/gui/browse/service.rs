//! What the index knows: the size of every folder, and searches through all that is below one.
//! Asked on a thread of its own, since the service may be busy or not running at all.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use crate::pipe::Client;
use crate::results::Row;
use crate::space::Sum;

/// How often to look whether the drives changed, so that sizes stay current.
const CHECK: Duration = Duration::from_secs(2);
/// The same while the window is behind others. It looks at once when it comes to the front.
const CHECK_BEHIND: Duration = Duration::from_secs(10);
/// Most results of a search that are shown.
pub const MAX_FOUND: u32 = 20_000;

pub enum Ask {
    Sizes {
        generation: u64,
        folder: Vec<u16>,
        names: Vec<Box<[u16]>>,
    },
    Search {
        generation: u64,
        query: String,
    },
    /// Stops looking for changes, while nothing is shown.
    Rest,
    /// Whether the window is behind others.
    Behind(bool),
}

pub enum Answer {
    Sizes {
        generation: u64,
        names: Vec<Box<[u16]>>,
        sums: Vec<Option<Sum>>,
    },
    Found {
        generation: u64,
        rows: Vec<Row>,
        count: u64,
        problem: Option<String>,
    },
    /// The search could not be made, so it stays one of this folder only.
    NoSearch,
}

#[derive(Clone)]
pub struct Service {
    sender: Sender<Ask>,
}

impl Service {
    pub fn start(pipe: String, deliver: impl Fn(Answer) + Send + 'static) -> Self {
        let (sender, receiver) = channel();
        std::thread::spawn(move || serve(&pipe, &receiver, &deliver));
        Self { sender }
    }

    pub fn ask(&self, ask: Ask) {
        let _ = self.sender.send(ask);
    }
}

fn wtf8(units: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len());
    crate::ntfs::push_wtf8(units.iter().copied(), &mut out);
    out
}

struct Connection {
    pipe: String,
    client: Option<Client>,
}

impl Connection {
    fn with<T>(&mut self, f: impl Fn(&mut Client) -> std::io::Result<T>) -> Option<T> {
        // Once more after connecting again, in case the service was restarted.
        for _ in 0..2 {
            if self.client.is_none() {
                self.client = Some(Client::connect(&self.pipe).ok()?);
            }
            match f(self.client.as_mut().expect("connected")) {
                Ok(t) => return Some(t),
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return None,
                Err(_) => self.client = None,
            }
        }
        None
    }
}

fn serve(pipe: &str, receiver: &Receiver<Ask>, deliver: &dyn Fn(Answer)) {
    let mut connection = Connection { pipe: pipe.to_string(), client: None };
    // The sizes last asked for, to ask again when something changes.
    let mut watched: Option<(u64, Vec<u16>, Vec<Box<[u16]>>)> = None;
    let mut stamp = None;
    let mut told = Vec::new();
    let mut behind = false;
    loop {
        let next = match watched {
            Some(_) => receiver.recv_timeout(if behind { CHECK_BEHIND } else { CHECK }),
            None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let ask = match next {
            Ok(a) => Some(a),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // Only the latest of several waiting matters, for each kind.
        let mut sizes = None;
        let mut search = None;
        for ask in ask.into_iter().chain(receiver.try_iter()) {
            match ask {
                Ask::Sizes { generation, folder, names } => sizes = Some((generation, folder, names)),
                Ask::Search { generation, query } => search = Some((generation, query)),
                Ask::Behind(now) => behind = now,
                Ask::Rest => {
                    watched = None;
                    sizes = None;
                }
            }
        }
        if let Some((generation, query)) = search {
            let found = connection.with(|c| {
                // Makes the service take note of what changed just now, such as a new name.
                c.stamp()?;
                let found = c.search(&query)?;
                let wanted = found.count.min(MAX_FOUND as u64);
                let mut rows = Vec::new();
                // The service hands out rows in parts.
                while (rows.len() as u64) < wanted {
                    let part = c.rows(rows.len() as u64, (wanted - rows.len() as u64) as u32)?;
                    if part.is_empty() {
                        break;
                    }
                    rows.extend(part);
                }
                Ok((found, rows))
            });
            deliver(match found {
                Some((found, rows)) => Answer::Found { generation, rows, count: found.count, problem: found.problem },
                None => Answer::NoSearch,
            });
        }
        if sizes.is_none() && watched.is_none() {
            continue;
        }
        let folder = sizes.as_ref().or(watched.as_ref()).map(|(_, f, _)| String::from_utf16_lossy(f));
        let now = connection.with(|c| c.stamp_of(folder.as_deref().unwrap_or_default()));
        let changed = now.is_some() && now != stamp;
        stamp = now;
        let again = sizes.is_none();
        if again && changed {
            sizes = watched.clone();
        }
        if let Some((generation, folder, names)) = sizes {
            if names.is_empty() {
                watched = None;
                continue;
            }
            watched = Some((generation, folder.clone(), names.clone()));
            let text = String::from_utf16_lossy(&folder);
            let encoded: Vec<Vec<u8>> = names.iter().map(|n| wtf8(n)).collect();
            if let Some(sums) = connection.with(|c| c.sizes(&text, &encoded)) {
                // Mostly something changed elsewhere on the drive.
                if !again || told != sums {
                    told.clone_from(&sums);
                    deliver(Answer::Sizes { generation, names, sums });
                }
            }
        }
    }
}

/// Which folders in a folder hold folders themselves, where the index knows, so that the disk need
/// not be read for each one.
pub fn have_folders(pipe: &str, folder: &[u16], names: &[Box<[u16]>]) -> Vec<Option<bool>> {
    let encoded: Vec<Vec<u8>> = names.iter().map(|n| wtf8(n)).collect();
    let mut connection = Connection { pipe: pipe.to_string(), client: None };
    let sums = connection.with(|c| c.sizes(&String::from_utf16_lossy(folder), &encoded)).unwrap_or_default();
    let mut known: Vec<_> = sums.into_iter().map(|s| s.map(|s| s.folders > 0)).collect();
    known.resize(names.len(), None);
    known
}

/// A search for `text` in everything below `folder`, in the words of the index.
pub fn query(folder: &[u16], text: &str) -> String {
    let folder = String::from_utf16_lossy(folder);
    format!("in:\"{}\" {}", folder.trim_end_matches('\\').to_string() + "\\", text.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_below_a_folder() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        assert_eq!(query(&w(r"C:\"), " a b "), r#"in:"C:\" a b"#);
        assert_eq!(query(&w(r"C:\Program Files"), "x"), r#"in:"C:\Program Files\" x"#);
    }
}
