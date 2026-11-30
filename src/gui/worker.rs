//! Talks to the service on its own thread, so that the window never waits.

use std::collections::VecDeque;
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

enum Job {
    /// Search, then fetch the page that will be on screen.
    Search {
        id: u64,
        request: Request,
        page: usize,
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
    Found { id: u64, count: usize, problem: Option<String>, elapsed: Duration, page: usize, rows: Vec<Row> },
    Rows { id: u64, page: usize, rows: Vec<Row> },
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
            let mut state = State { pipe, client: None, current: 0, mark: None };
            let mut queue = VecDeque::new();
            while let Some(job) = next(&mut queue, &inbox) {
                match state.run(job) {
                    Ok(Some(event)) => deliver(event),
                    Ok(None) => {}
                    Err(e) => {
                        state.client = None;
                        state.mark = None;
                        deliver(Event::Failed(e.to_string()));
                    }
                }
            }
        });
        Self { jobs }
    }

    pub fn search(&self, id: u64, request: Request, page: usize) {
        let _ = self.jobs.send(Job::Search { id, request, page });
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
    queue.pop_front()
}

struct State {
    pipe: String,
    client: Option<Client>,
    /// The search whose results the service is holding for us.
    current: u64,
    mark: Option<u64>,
}

impl State {
    fn run(&mut self, job: Job) -> io::Result<Option<Event>> {
        if let Job::Disconnect = job {
            self.client = None;
            self.mark = None;
            self.current = 0;
            return Ok(None);
        }
        if self.client.is_none() {
            self.client = Some(Client::connect(&self.pipe)?);
        }
        let client = self.client.as_mut().expect("just connected");
        Ok(match job {
            Job::Search { id, request, page } => {
                // Before searching, so that a change during the search is not missed.
                self.mark = Some(client.changes()?);
                let start = Instant::now();
                let found = client.search_sorted(&request.text, request.sort, request.descending)?;
                let count = found.count as usize;
                let page = page.min(count.saturating_sub(1) / PAGE);
                let rows = client.rows((page * PAGE) as u64, PAGE as u32)?;
                self.current = id;
                let (problem, elapsed) = (found.problem, start.elapsed());
                Some(Event::Found { id, count, problem, elapsed, page, rows })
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
            Job::CheckChanges => match self.mark {
                Some(mark) if client.changes()? == mark => None,
                _ => Some(Event::Changed),
            },
        })
    }
}
