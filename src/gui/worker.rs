//! Talks to the service on its own thread, so that the window never waits.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use crate::pipe::Client;
use crate::results::{Row, Sort};

/// Rows are fetched in blocks of this many.
pub const PAGE: usize = 128;
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Default, PartialEq)]
pub struct Request {
    pub text: String,
    pub sort: Sort,
    pub descending: bool,
}

/// The part of the results on screen.
#[derive(Default)]
pub struct Place {
    /// The search that the positions refer to.
    pub of: u64,
    pub top: usize,
    pub height: usize,
    /// Positions to find again in the new results, in ascending order. If `top` is one of them,
    /// the view will move along with it.
    pub follow: Vec<usize>,
}

enum Job {
    /// Search, then fetch what will be on screen.
    Search {
        id: u64,
        request: Request,
        place: Place,
    },
    Page {
        id: u64,
        page: usize,
    },
    /// Reports whether anything changed since the last search.
    CheckChanges,
    /// Lets the service free the results.
    Disconnect,
    /// Pages of the current results, all or none.
    Fetch {
        id: u64,
        pages: Vec<usize>,
        reply: Sender<Vec<(usize, Vec<Row>)>>,
    },
}

pub enum Event {
    Found {
        id: u64,
        count: usize,
        problem: Option<String>,
        /// Drives whose files are not among the results yet.
        indexing: String,
        elapsed: Duration,
        pages: HashMap<usize, Vec<Row>>,
        /// Where the followed results are now, as far as they are still there.
        moved: HashMap<usize, usize>,
    },
    Rows {
        id: u64,
        page: usize,
        rows: Vec<Row>,
    },
    Changed,
    Failed(String),
}

pub struct Worker {
    jobs: Sender<Job>,
}

impl Worker {
    /// `deliver` is called on the worker thread.
    pub fn start(pipe: String, deliver: impl Fn(Event) + Send + 'static) -> Self {
        let (jobs, inbox) = channel();
        std::thread::spawn(move || {
            let mut state = State { pipe, client: None, current: 0 };
            let mut queue = VecDeque::new();
            while let Some(job) = next(&mut queue, &inbox) {
                match state.run(job) {
                    Ok(Some(event)) => deliver(event),
                    Ok(None) => {}
                    Err(e) => {
                        state.disconnect();
                        deliver(Event::Failed(e.to_string()));
                    }
                }
            }
        });
        Self { jobs }
    }

    pub fn search(&self, id: u64, request: Request, place: Place) {
        let _ = self.jobs.send(Job::Search { id, request, place });
    }

    pub fn page(&self, id: u64, page: usize) {
        let _ = self.jobs.send(Job::Page { id, page });
    }

    /// Waits for pages of the results of search `id`. `None` if those are no longer current.
    pub fn fetch(&self, id: u64, pages: Vec<usize>) -> Option<Vec<(usize, Vec<Row>)>> {
        let (reply, answer) = channel();
        self.jobs.send(Job::Fetch { id, pages, reply }).ok()?;
        answer.recv_timeout(FETCH_TIMEOUT).ok()
    }

    pub fn disconnect(&self) {
        let _ = self.jobs.send(Job::Disconnect);
    }

    pub fn check_changes(&self) {
        let _ = self.jobs.send(Job::CheckChanges);
    }
}

/// The next job worth doing: a search makes everything queued before it pointless.
fn next(queue: &mut VecDeque<Job>, inbox: &Receiver<Job>) -> Option<Job> {
    if queue.is_empty() {
        queue.push_back(inbox.recv().ok()?);
    }
    queue.extend(inbox.try_iter());
    if let Some(latest) = queue.iter().rposition(|j| matches!(j, Job::Search { .. })) {
        queue.drain(..latest);
    }
    let job = queue.pop_front();
    if let Some(Job::CheckChanges) = job {
        // Once is enough.
        queue.retain(|j| !matches!(j, Job::CheckChanges));
    }
    job
}

struct State {
    pipe: String,
    client: Option<Client>,
    /// The search whose results the service is holding for us, or 0.
    current: u64,
}

impl State {
    fn disconnect(&mut self) {
        self.client = None;
        self.current = 0;
    }

    fn run(&mut self, job: Job) -> io::Result<Option<Event>> {
        if let Job::Disconnect = job {
            self.disconnect();
            return Ok(None);
        }
        if self.client.is_none() {
            self.client = Some(Client::connect(&self.pipe)?);
        }
        let client = self.client.as_mut().expect("just connected");
        Ok(match job {
            Job::Search { id, request, place } => {
                let start = Instant::now();
                // Positions in any other results would mean something else.
                let follow = if place.of == self.current { &place.follow[..] } else { &[] };
                self.current = 0;
                let found = client.search_sorted(&request.text, request.sort, request.descending, follow)?;
                let count = found.count as usize;
                let pairs = follow.iter().zip(found.moved);
                let moved: HashMap<usize, usize> = pairs.filter_map(|(&from, to)| Some((from, to?))).collect();

                let top = moved.get(&place.top).copied().unwrap_or(place.top);
                let first = top.min(count.saturating_sub(place.height)) / PAGE;
                let last = (top + place.height).min(count.saturating_sub(1)) / PAGE;
                let fetch = (last + 1 - first) * PAGE;
                let (rows, changed) = client.rows_checked((first * PAGE) as u64, fetch as u32)?;
                if changed {
                    return Ok(Some(Event::Changed));
                }
                let mut rows = rows.into_iter();
                let pages = (first..=last).map(|p| (p, rows.by_ref().take(PAGE).collect())).collect();
                self.current = id;
                let (problem, indexing, elapsed) = (found.problem, found.indexing, start.elapsed());
                Some(Event::Found { id, count, problem, indexing, elapsed, pages, moved })
            }
            Job::Page { id, page } if id == self.current => {
                let (rows, changed) = client.rows_checked((page * PAGE) as u64, PAGE as u32)?;
                // Rows of rebuilt results must not be mixed with those on screen.
                if changed {
                    self.current = 0;
                }
                Some(if changed { Event::Changed } else { Event::Rows { id, page, rows } })
            }
            Job::Fetch { id, pages, reply } if id == self.current => {
                let mut all = Vec::with_capacity(pages.len());
                for page in pages {
                    let (rows, changed) = client.rows_checked((page * PAGE) as u64, PAGE as u32)?;
                    if changed {
                        self.current = 0;
                        return Ok(Some(Event::Changed));
                    }
                    all.push((page, rows));
                }
                let _ = reply.send(all);
                None
            }
            // Dropping a reply channel answers "no longer current".
            Job::Page { .. } | Job::Disconnect | Job::Fetch { .. } => None,
            Job::CheckChanges => (self.current == 0 || client.is_outdated()?).then_some(Event::Changed),
        })
    }
}
