//! Asks the service about space on its own thread, so that the window never waits.

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use crate::pipe::Client;
use crate::space::{Drive, Listing, Measure, Node, Sum, Type};

pub enum Job {
    Drives,
    /// A folder's contents, for the tree row with this key.
    List {
        key: u64,
        path: String,
        measure: Measure,
        limit: u32,
    },
    Map {
        view: u64,
        path: String,
        measure: Measure,
        min: u64,
        limit: u32,
    },
    Types {
        view: u64,
        path: String,
        measure: Measure,
        limit: u32,
    },
    /// Of the drive that this path is on, or of all.
    Stamp(String),
    /// Lets the service forget about us.
    Disconnect,
}

pub enum Event {
    Drives(Vec<Drive>, String),
    Listed {
        key: u64,
        listing: Result<Listing, String>,
        elapsed: Duration,
    },
    Mapped {
        view: u64,
        nodes: Result<(String, Vec<Node>), String>,
        elapsed: Duration,
    },
    Typed {
        view: u64,
        types: Result<(Vec<Type>, Sum), String>,
        elapsed: Duration,
    },
    Stamp(u64),
    /// The service could not be reached.
    Failed(String),
}

pub struct Fetcher {
    jobs: Sender<Job>,
}

impl Fetcher {
    /// `deliver` is called on the fetching thread.
    pub fn start(pipe: String, deliver: impl Fn(Event) + Send + 'static) -> Self {
        let (jobs, inbox) = channel();
        std::thread::spawn(move || {
            let mut client: Option<Client> = None;
            let mut queue = VecDeque::new();
            while let Some(job) = next(&mut queue, &inbox) {
                if let Job::Disconnect = job {
                    client = None;
                    continue;
                }
                match run(&pipe, &mut client, job) {
                    Ok(event) => deliver(event),
                    Err(e) => {
                        client = None;
                        // What was asked before failing is not worth asking again by itself.
                        queue.clear();
                        deliver(Event::Failed(e.to_string()));
                    }
                }
            }
        });
        Self { jobs }
    }

    pub fn send(&self, job: Job) {
        let _ = self.jobs.send(job);
    }
}

/// The next job worth doing: a map or types of the latest view make earlier ones pointless.
fn next(queue: &mut VecDeque<Job>, inbox: &Receiver<Job>) -> Option<Job> {
    if queue.is_empty() {
        queue.push_back(inbox.recv().ok()?);
    }
    queue.extend(inbox.try_iter());
    let last_map = queue.iter().rposition(|j| matches!(j, Job::Map { .. }));
    let last_types = queue.iter().rposition(|j| matches!(j, Job::Types { .. }));
    let last_stamp = queue.iter().rposition(|j| matches!(j, Job::Stamp(_)));
    let last_drives = queue.iter().rposition(|j| matches!(j, Job::Drives));
    let mut i = 0;
    queue.retain(|j| {
        let keep = match j {
            Job::Map { .. } => Some(i) == last_map,
            Job::Types { .. } => Some(i) == last_types,
            Job::Stamp(_) => Some(i) == last_stamp,
            Job::Drives => Some(i) == last_drives,
            _ => true,
        };
        i += 1;
        keep
    });
    queue.pop_front()
}

/// Messages from the service, such as a folder that no longer exists, as opposed to failing to
/// reach it.
fn answer<T>(result: io::Result<T>) -> io::Result<Result<T, String>> {
    match result {
        Ok(v) => Ok(Ok(v)),
        Err(e) if e.kind() == io::ErrorKind::Other && e.raw_os_error().is_none() => Ok(Err(e.to_string())),
        Err(e) => Err(e),
    }
}

fn run(pipe: &str, client: &mut Option<Client>, job: Job) -> io::Result<Event> {
    if client.is_none() {
        *client = Some(Client::connect(pipe)?);
    }
    let c = client.as_mut().expect("just connected");
    Ok(match job {
        Job::Drives => {
            let (drives, indexing) = c.drives_by_room()?;
            Event::Drives(drives, indexing)
        }
        Job::List { key, path, measure, limit } => {
            let start = Instant::now();
            let listing = answer(c.list(&path, measure, limit))?;
            Event::Listed { key, listing, elapsed: start.elapsed() }
        }
        Job::Map { view, path, measure, min, limit } => {
            let start = Instant::now();
            let nodes = answer(c.map(&path, measure, min, limit))?;
            Event::Mapped { view, nodes, elapsed: start.elapsed() }
        }
        Job::Types { view, path, measure, limit } => {
            let start = Instant::now();
            let types = answer(c.types(&path, measure, limit))?;
            Event::Typed { view, types, elapsed: start.elapsed() }
        }
        Job::Stamp(path) => Event::Stamp(c.stamp_of(&path)?),
        Job::Disconnect => unreachable!("handled before"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_latest_of_what_replaces_itself() {
        let (send, inbox) = channel();
        let map = |view| Job::Map { view, path: String::new(), measure: Measure::Size, min: 0, limit: 1 };
        let list = |key| Job::List { key, path: String::new(), measure: Measure::Size, limit: 1 };
        for job in [map(1), list(1), Job::Stamp(String::new()), map(2), list(2), Job::Stamp(String::new()), Job::Drives]
        {
            send.send(job).unwrap();
        }
        drop(send);
        let mut queue = VecDeque::new();
        let mut order = Vec::new();
        while let Some(job) = next(&mut queue, &inbox) {
            order.push(match job {
                Job::Map { view, .. } => format!("map{view}"),
                Job::List { key, .. } => format!("list{key}"),
                Job::Stamp(_) => "stamp".into(),
                Job::Drives => "drives".into(),
                _ => "other".into(),
            });
        }
        assert_eq!(order, ["list1", "map2", "list2", "stamp", "drives"]);
    }
}
