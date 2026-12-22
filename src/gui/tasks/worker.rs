//! Watches the processes on threads of its own, so that the window never waits, however slow the
//! computer is.
//!
//! What is running and what it uses, Windows tells at once, whatever else is going on. Everything
//! else is left to other threads, as any of it may take long when a disk, a service or another
//! program is stuck, and is shown once it is there.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::Builder;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::model::{Detail, GENERATIONS, Task};
use super::programs::{Program, Programs};
use super::scripts;
use super::starter::{self, agent};
use crate::performance::gpu::{self, Counters};
use crate::performance::{self, Attached, Disk, Hardware, Machine, Network};
use crate::pipe::Client;
use crate::processes::{self, Devices, IDLE, Id, Process, Sampler};

const INTERVAL: Duration = Duration::from_secs(1);
/// Until there is something to compare with: first in a hurry, then well enough.
const FIRST: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(300)];
const SOON: Duration = Duration::from_millis(250);
/// Rates over less time than this say nothing, as Windows counts in steps of 16 ms.
const LEAST: Duration = Duration::from_millis(60);
/// How often to tell what was found out about the processes so far.
const OFTEN: Duration = Duration::from_millis(50);
/// The least time between two points of a graph.
const TICK: Duration = Duration::from_millis(700);
/// How often to look for services that started in a process already there.
const SERVICES: Duration = Duration::from_secs(5);
/// Before asking the service again for what it did not know.
const RETRY: Duration = Duration::from_secs(10);

pub struct Sample {
    pub tasks: Vec<Task>,
    pub now: performance::Now,
    /// Not known yet in the first second or two.
    pub graphics: Option<gpu::Now>,
    /// Whether `now` is new, rather than that of the sample before.
    pub tick: bool,
    /// Whether `disk` is only about drives, rather than everything read and written.
    pub disk_only: bool,
    pub ports: HashSet<(u16, u32)>,
}

pub enum Event {
    /// What the computer is made of. Comes once.
    Hardware(Box<Hardware>),
    Sample(Box<Sample>),
    /// More about the processes of the latest sample.
    Found(Arc<Found>),
    /// Programs by path, which were not known when they were first listed.
    Programs(Vec<(String, Program)>),
    /// Who uses the file or folder of the search with this number.
    Users {
        search: u64,
        users: Vec<(u32, String)>,
        looked: usize,
        done: Option<Result<(), String>>,
    },
    /// What came of ending something, if worth telling.
    Ended(Option<String>),
}

enum Order {
    Run(bool),
    Ports(bool),
    Now,
}

type Deliver = Arc<dyn Fn(Event) + Send + Sync>;

/// Starts one more thread. Without the memory for it, what it would do stays undone.
fn meanwhile(f: impl FnOnce() + Send + 'static) {
    let _ = Builder::new().spawn(f);
}

pub struct Worker {
    orders: Sender<Order>,
    /// What to end. There is a thread waiting for that, as it may be too late to start one.
    ends: Sender<(Vec<Id>, String)>,
    deliver: Deliver,
    /// The latest search for who uses something. Others stop.
    search: Arc<AtomicU64>,
}

impl Worker {
    /// `deliver` is called on other threads.
    pub fn start(pipe: String, deliver: impl Fn(Event) + Send + Sync + 'static) -> Self {
        let (orders, inbox) = channel();
        let (ends, to_end) = channel();
        let deliver: Deliver = Arc::new(deliver);
        let to = deliver.clone();
        meanwhile(move || watch(pipe, inbox, to));
        let (to, done) = (deliver.clone(), orders.clone());
        meanwhile(move || end_all(to_end, done, to));
        Self { orders, ends, deliver, search: Arc::default() }
    }

    /// Nothing is watched, and nothing remembered, while no one looks.
    pub fn run(&self, on: bool) {
        let _ = self.orders.send(Order::Run(on));
        if !on {
            self.search.fetch_add(1, Relaxed);
        }
    }

    pub fn want_ports(&self, on: bool) {
        let _ = self.orders.send(Order::Ports(on));
    }

    /// Looks for who uses a file or folder, instead of whatever was looked for before. Returns
    /// the number of this search.
    pub fn find_users(&self, path: Option<String>) -> u64 {
        let number = self.search.fetch_add(1, Relaxed) + 1;
        let Some(path) = path else { return number };
        let (latest, deliver) = (self.search.clone(), self.deliver.clone());
        meanwhile(move || {
            // Reading folders is not worth slowing anything else down for.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
            // A path being typed changes with every key.
            std::thread::sleep(Duration::from_millis(250));
            if latest.load(Relaxed) != number {
                return;
            }
            let found = std::cell::RefCell::new(Vec::new());
            let told = std::cell::Cell::new(Instant::now());
            let result = processes::find_users(
                &path,
                |pid, path| found.borrow_mut().push((pid, path.to_string())),
                |looked| {
                    if told.get().elapsed() > Duration::from_millis(200) {
                        told.set(Instant::now());
                        let users = found.take();
                        deliver(Event::Users { search: number, users, looked, done: None });
                    }
                    latest.load(Relaxed) == number
                },
            );
            let done = Some(result.map_err(|e| e.to_string()));
            deliver(Event::Users { search: number, users: found.take(), looked: 0, done });
        });
        number
    }

    /// Ends processes. Windows asks the user about those that need administrator rights.
    pub fn end(&self, ids: Vec<Id>, name: String) {
        let _ = self.ends.send((ids, name));
    }
}

fn end_all(inbox: Receiver<(Vec<Id>, String)>, orders: Sender<Order>, deliver: Deliver) {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
    while let Ok((ids, name)) = inbox.recv() {
        let mut denied = Vec::new();
        let mut problem = None;
        for id in ids {
            match processes::end(id) {
                Ok(()) => {}
                Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => denied.push(id),
                Err(e) => problem = Some(format!("{name} was not ended: {e}")),
            }
        }
        let _ = orders.send(Order::Now);
        deliver(Event::Ended(problem));
        if !denied.is_empty() {
            // Something else can be ended while Windows asks.
            let (orders, deliver) = (orders.clone(), deliver.clone());
            meanwhile(move || {
                let problem = end_elevated(&denied, &name);
                let _ = orders.send(Order::Now);
                deliver(Event::Ended(problem));
            });
        }
    }
}

/// Returns what went wrong, if anything.
fn end_elevated(ids: &[Id], name: &str) -> Option<String> {
    let list: Vec<String> = ids.iter().map(|i| format!("{}:{}", i.pid, i.started)).collect();
    let asked =
        std::env::current_exe().and_then(|exe| crate::admin::run_elevated(&exe, &format!("{END} {}", list.join(","))));
    match asked {
        Ok(0) => None,
        Ok(_) => Some(format!("{name} is protected by Windows and cannot be ended")),
        Err(e) if e.raw_os_error() == Some(ERROR_CANCELLED as i32) => {
            Some(format!("{name} was not ended: that needs administrator rights"))
        }
        Err(e) => Some(format!("{name} was not ended: {e}")),
    }
}

/// Given to another copy of this program, which runs as administrator, with what to end.
pub const END: &str = "--end";

/// Ends what is listed as `pid:started,...` and returns how many could not be. Nothing Windows
/// needs: the window asks about that, but it is not who decides here.
pub fn end_listed(list: &str) -> i32 {
    let ids = list.split(',').filter_map(|i| {
        let (pid, started) = i.split_once(':')?;
        Some(Id { pid: pid.parse().ok()?, started: started.parse().ok()? })
    });
    ids.filter(|&id| processes::is_critical(id.pid) || processes::end(id).is_err()).count() as i32
}

/// The processes by number, with how much each read and wrote per second.
type Rates = HashMap<u32, u64>;

/// The services in each process, by the names people see.
type Services = HashMap<u32, Vec<String>>;

/// What others find out meanwhile.
#[derive(Clone, Default)]
struct Slow {
    disk: Arc<Mutex<Option<Rates>>>,
    graphics: Arc<Mutex<Option<gpu::Now>>>,
    attached: Arc<Mutex<(Vec<Disk>, Vec<Network>)>>,
    services: Arc<Mutex<Services>>,
    found: Arc<Mutex<Arc<Found>>>,
    programs: Programs,
}

/// What there is to know about processes besides what they use.
#[derive(Default)]
pub struct Found {
    details: HashMap<Id, Arc<Detail>>,
    /// The window people know each process by, and whether it stopped responding.
    windows: HashMap<u32, (isize, bool)>,
}

impl Found {
    pub fn add_to(&self, task: &mut Task) {
        if let Some(detail) = self.details.get(&task.id) {
            task.detail = Some(detail.clone());
        }
        (task.window, task.hung) = self.windows.get(&task.id.pid).copied().unwrap_or_default();
    }
}

/// Rates from totals so far, by whoever they belong to.
struct Meter<K> {
    before: HashMap<K, u64>,
    at: Instant,
    rates: HashMap<K, f64>,
}

impl<K: std::hash::Hash + Eq + Copy> Meter<K> {
    fn new() -> Self {
        Self { before: HashMap::new(), at: Instant::now(), rates: HashMap::new() }
    }

    /// Per second since the last time, 0 for those seen first.
    fn rates(&mut self, totals: impl Iterator<Item = (K, u64)>) -> &HashMap<K, f64> {
        let now = Instant::now();
        let passed = now.duration_since(self.at);
        // Too soon after the last time, so that is still what is known.
        if passed < LEAST && !self.before.is_empty() {
            return &self.rates;
        }
        let seconds = passed.as_secs_f64().max(0.001);
        let after: HashMap<K, u64> = totals.collect();
        self.rates = after
            .iter()
            .map(|(k, &n)| (*k, self.before.get(k).map_or(0.0, |&b| n.saturating_sub(b) as f64 / seconds)))
            .collect();
        (self.before, self.at) = (after, now);
        &self.rates
    }
}

/// Asks the service about drives on yet another thread, as it may be slow to answer.
fn watch_disk(pipe: &str, running: &AtomicBool, rates: &Mutex<Option<Rates>>) {
    let mut client = None;
    let mut meter = Meter::new();
    while running.load(Relaxed) {
        if client.is_none() {
            client = Client::connect(pipe).ok();
        }
        match client.as_mut().map(Client::disk_use) {
            Some(Ok(all)) => {
                let now = meter.rates(all.iter().map(|d| (d.pid, d.read.wrapping_add(d.written))));
                *rates.lock().unwrap() = Some(now.iter().map(|(&pid, &n)| (pid, n as u64)).collect());
                std::thread::sleep(INTERVAL);
            }
            // Not there, or older than this program.
            _ => {
                client = None;
                *rates.lock().unwrap() = None;
                let start = Instant::now();
                while running.load(Relaxed) && start.elapsed() < RETRY {
                    std::thread::sleep(SOON);
                }
            }
        }
    }
}

/// Without asking the window, which would wait for this program's own.
unsafe fn has_title(window: HWND) -> bool {
    let mut start = [0u16; 2];
    unsafe { InternalGetWindowText(window, start.as_mut_ptr(), start.len() as i32) > 0 }
}

/// The window people know each process by, and whether it stopped responding.
fn windows() -> HashMap<u32, (isize, bool)> {
    unsafe extern "system" fn each(window: HWND, to: LPARAM) -> windows_sys::core::BOOL {
        unsafe {
            let out = &mut *(to as *mut HashMap<u32, (isize, bool)>);
            let own = IsWindowVisible(window) != 0
                && GetWindow(window, GW_OWNER).is_null()
                && GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW == 0
                && has_title(window);
            if !own {
                return 1;
            }
            // On another desktop, or an app that Windows put to sleep.
            let mut cloaked = 0u32;
            DwmGetWindowAttribute(window, DWMWA_CLOAKED as u32, (&raw mut cloaked).cast(), 4);
            if cloaked == 0 {
                let mut pid = 0;
                GetWindowThreadProcessId(window, &mut pid);
                let hung = IsHungAppWindow(window) != 0;
                let known = out.entry(pid).or_insert((window as isize, false));
                known.1 |= hung;
            }
        }
        1
    }
    let mut out = HashMap::new();
    unsafe { EnumWindows(Some(each), &raw mut out as LPARAM) };
    out
}

/// Asks Windows about graphics cards.
fn watch_graphics(base_mhz: u32, running: &AtomicBool, to: &Mutex<Option<gpu::Now>>) {
    let Some(mut counters) = Counters::open(base_mhz) else { return };
    let mut wait = SOON;
    while running.load(Relaxed) {
        // Compares with the last time, so that comes first.
        std::thread::sleep(wait);
        wait = INTERVAL;
        *to.lock().unwrap() = Some(counters.now());
    }
}

fn watch_attached(running: &AtomicBool, to: &Mutex<(Vec<Disk>, Vec<Network>)>) {
    let mut attached = Attached::default();
    let mut wait = SOON;
    while running.load(Relaxed) {
        let now = attached.now();
        *to.lock().unwrap() = now;
        std::thread::sleep(wait);
        wait = INTERVAL;
    }
}

fn watch_services(running: &AtomicBool, to: &Mutex<Services>) {
    while running.load(Relaxed) {
        let now = processes::services();
        *to.lock().unwrap() = now;
        let start = Instant::now();
        while running.load(Relaxed) && start.elapsed() < SERVICES {
            std::thread::sleep(INTERVAL);
        }
    }
}

fn is_of_windows(folder: &str) -> bool {
    let windows = crate::admin::windows_dir().to_string_lossy().to_lowercase();
    folder.to_lowercase().starts_with(&windows)
}

/// What is known about the processes.
struct Details {
    devices: Devices,
    known: HashMap<Id, Arc<Detail>>,
    /// Those whose programs are still being read.
    waiting: HashSet<Id>,
    programs: Programs,
    /// By process, as far as they were when its detail was made.
    services: Services,
    /// What to call those that are agents, or were.
    agents: HashMap<Id, String>,
}

impl Details {
    fn new(programs: Programs) -> Self {
        Self {
            devices: Devices::default(),
            known: HashMap::new(),
            waiting: HashSet::new(),
            programs,
            services: HashMap::new(),
            agents: HashMap::new(),
        }
    }

    /// With what the program calls itself, if that is known.
    fn complete(&self, detail: &Detail) -> Detail {
        detail.with(&self.programs.get(&detail.path).unwrap_or_default())
    }

    /// Finds the programs of new processes, which Windows tells at once, and whatever else has
    /// become known. Returns the new ones, the busiest first.
    fn look(&mut self, all: &[Process], services: &Services) -> Vec<Id> {
        let alive: HashSet<Id> = all.iter().map(|p| p.id).collect();
        self.known.retain(|id, _| alive.contains(id));
        self.waiting.retain(|id| alive.contains(id));
        if self.services != *services {
            self.services = services.clone();
            for (id, detail) in &mut self.known {
                let now = services.get(&id.pid).map_or(&[][..], |s| s);
                if now != detail.services {
                    let program = Program { title: detail.title.clone(), icon: detail.icon, ..Program::default() };
                    *detail = Arc::new(Detail { services: now.to_vec(), ..(**detail).clone() }.with(&program));
                }
            }
        }
        self.add_programs();
        let mut new = Vec::new();
        for p in all.iter().filter(|p| p.id.pid != IDLE) {
            if self.known.contains_key(&p.id) {
                continue;
            }
            let path = processes::image(p.id.pid, &mut self.devices).unwrap_or_default();
            let services = self.services.get(&p.id.pid).cloned().unwrap_or_default();
            if !path.is_empty() && self.programs.get(&path).is_none() {
                self.waiting.insert(p.id);
            }
            let detail = self.complete(&Detail { path, services, ..Detail::default() });
            self.known.insert(p.id, Arc::new(detail));
            new.push((p.cpu, p.id));
        }
        // Agents come before what they started.
        let is_agent = |id: &Id| agent(self.known[id].path.rsplit('\\').next().unwrap_or_default(), None).is_some();
        new.sort_by_key(|(cpu, id)| std::cmp::Reverse((is_agent(id), *cpu, *id)));
        new.into_iter().map(|(_, id)| id).collect()
    }

    /// Those read since.
    fn add_programs(&mut self) {
        for id in self.waiting.clone() {
            if let Some(program) = self.programs.get(&self.known[&id].path) {
                self.known.insert(id, Arc::new(self.known[&id].with(&program)));
                self.waiting.remove(&id);
            }
        }
    }

    /// Reads what a process was started with. That is in its own memory, which Windows may have
    /// to get from a disk first.
    fn read_command(&mut self, id: Id, by_pid: &HashMap<u32, &Process>) {
        let Some(detail) = self.known.get(&id).cloned() else { return };
        let Some(command) = processes::command_line(id.pid) else { return };
        let file = detail.path.rsplit('\\').next().unwrap_or_default();
        let mut folder = String::new();
        if let Some(agent) = agent(file, scripts::run(file, &detail.path, &command).as_ref()) {
            // That of the program itself says nothing.
            let own = detail.path.strip_suffix(file).unwrap_or_default().trim_end_matches('\\');
            let says = |f: &String| !f.eq_ignore_ascii_case(own) && !is_of_windows(f);
            folder = processes::folder(id.pid).filter(says).unwrap_or_default();
            self.agents.insert(id, starter::label(agent, &folder));
        }
        let agent = self.agent_of(id, by_pid);
        let detail = self.complete(&Detail { command, folder, agent, ..(*detail).clone() });
        self.known.insert(id, Arc::new(detail));
    }

    /// The agent that started a process, now that it can still be told.
    fn agent_of(&self, id: Id, by_pid: &HashMap<u32, &Process>) -> Option<(Id, String)> {
        let called = |id: Id| self.agents.get(&id).map(|label| (id, label.clone()));
        let mut at = *by_pid.get(&id.pid)?;
        for _ in 0..GENERATIONS {
            match by_pid.get(&at.parent) {
                Some(p) if p.id.started <= at.id.started && p.id.pid != at.id.pid => at = p,
                _ if at.parent == IDLE => return None,
                // Someone in between has ended.
                _ => {
                    let runs = |id: &Id| by_pid.get(&id.pid).is_some_and(|p| p.id == *id);
                    if !self.agents.keys().any(runs) {
                        return None;
                    }
                    let pid = processes::variable(id.pid, "CLAUDE_PID")?.parse().ok()?;
                    let known = by_pid.get(&pid).filter(|p| p.id.started <= id.started).and_then(|p| called(p.id));
                    return Some(known.unwrap_or((Id { pid: 0, started: 0 }, "Claude".into())));
                }
            }
            if let Some(found) = called(at.id) {
                return Some(found);
            }
        }
        None
    }
}

/// Finds out about the processes that it is given.
fn look(inbox: Receiver<Vec<Process>>, slow: &Slow, programs: Programs, deliver: &Deliver) {
    let mut details = Details::new(programs.clone());
    while let Ok(all) = inbox.recv() {
        // Only the latest matter.
        let all = inbox.try_iter().last().unwrap_or(all);
        let services = slow.services.lock().unwrap().clone();
        let new = details.look(&all, &services);
        let mut found = Found { details: details.known.clone(), windows: windows() };
        let tell = |found: Found| {
            let found = Arc::new(found);
            *slow.found.lock().unwrap() = found.clone();
            found
        };
        if new.is_empty() {
            tell(found);
            continue;
        }
        let windows = found.windows.clone();
        deliver(Event::Found(tell(found)));
        let wanted = new.iter().map(|id| details.known[id].path.clone()).collect();
        let to = deliver.clone();
        programs.read(wanted, move |found| to(Event::Programs(found)));
        let by_pid: HashMap<u32, &Process> = all.iter().map(|p| (p.id.pid, p)).collect();
        let mut told = Instant::now();
        for (i, &id) in new.iter().enumerate() {
            details.read_command(id, &by_pid);
            if told.elapsed() > OFTEN || i + 1 == new.len() {
                told = Instant::now();
                details.add_programs();
                found = Found { details: details.known.clone(), windows: windows.clone() };
                deliver(Event::Found(tell(found)));
            }
        }
    }
}

fn watch(pipe: String, inbox: Receiver<Order>, deliver: Deliver) {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    let mut ports = false;
    // Keeps its memory, as there may be no more of that the next time.
    let mut sampler = Sampler::default();
    let programs = Programs::default();
    let hardware = Arc::new(OnceLock::new());
    let attached = Arc::default();
    while let Ok(order) = inbox.recv() {
        match order {
            Order::Ports(on) => ports = on,
            Order::Run(true) => {
                // The disks and networks of the last time, most likely still there.
                let slow = Slow { attached: Arc::clone(&attached), programs: programs.clone(), ..Slow::default() };
                let running = Arc::new(AtomicBool::new(true));
                let (ask, asked) = channel();
                let others = || {
                    // Left to end by themselves, so that opening the window again need not wait.
                    let shared = || (slow.clone(), running.clone());
                    let ((to, _), programs, tell) = (shared(), programs.clone(), deliver.clone());
                    meanwhile(move || look(asked, &to, programs, &tell));
                    let ((to, on), pipe) = (shared(), pipe.clone());
                    meanwhile(move || watch_disk(&pipe, &on, &to.disk));
                    let (to, on) = shared();
                    meanwhile(move || watch_attached(&on, &to.attached));
                    let (to, on) = shared();
                    meanwhile(move || watch_services(&on, &to.services));
                    let ((to, on), hardware, tell) = (shared(), hardware.clone(), deliver.clone());
                    meanwhile(move || {
                        let known = hardware.get().is_some();
                        let hardware = hardware.get_or_init(Hardware::read);
                        if !known {
                            tell(Event::Hardware(Box::new(hardware.clone())));
                        }
                        watch_graphics(hardware.base_mhz, &on, &to.graphics);
                    });
                };
                sample(&inbox, &mut ports, &mut sampler, &slow, &ask, others, &deliver);
                running.store(false, Relaxed);
            }
            _ => {}
        }
    }
}

/// Samples until told to stop. Calls `others` once there is something to see.
fn sample(
    inbox: &Receiver<Order>,
    ports: &mut bool,
    sampler: &mut Sampler,
    slow: &Slow,
    ask: &Sender<Vec<Process>>,
    others: impl FnOnce(),
    deliver: &Deliver,
) {
    let mut others = Some(others);
    let mut machine = Machine::default();
    let mut now = performance::Now::default();
    let mut ticked: Option<Instant> = None;
    let mut cpu = Meter::new();
    let mut transferred = Meter::new();
    let processors = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) }.max(1) as f64;
    // Percent of all processors, from units of 100 ns per second.
    let percent = |rate: f64| (rate / 1e7 / processors * 100.0).clamp(0.0, 100.0);
    let mut times = 0;
    loop {
        if let Ok(all) = sampler.processes() {
            let used = cpu.rates(all.iter().map(|p| (p.id, p.cpu)));
            let moved = transferred.rates(all.iter().map(|p| (p.id, p.transferred)));
            // Graphs go on at an even pace, also when something else cannot wait.
            let tick = ticked.is_none_or(|t| t.elapsed() > TICK);
            if tick {
                now = machine.now();
                (now.disks, now.networks) = slow.attached.lock().unwrap().clone();
                if times > 0 {
                    ticked = Some(Instant::now());
                }
            }
            let rates = slow.disk.lock().unwrap().clone();
            let graphics = slow.graphics.lock().unwrap().clone();
            let found = slow.found.lock().unwrap().clone();
            let task = |p: &Process| {
                let mut task = Task {
                    cpu: percent(used.get(&p.id).copied().unwrap_or(0.0)),
                    memory: p.memory,
                    in_ram: p.in_ram,
                    disk: match &rates {
                        Some(r) => r.get(&p.id.pid).copied().unwrap_or(0),
                        None => moved.get(&p.id).copied().unwrap_or(0.0) as u64,
                    },
                    gpu: graphics.as_ref().and_then(|g| g.processes.get(&p.id.pid)).copied().unwrap_or(0.0),
                    detail: None,
                    id: p.id,
                    parent: p.parent,
                    name: p.name.clone(),
                    window: 0,
                    hung: false,
                };
                found.add_to(&mut task);
                // What was read since then would be gone again for a moment.
                if let Some(detail) = task.detail.as_mut().filter(|d| d.icon < 0 && d.title.is_empty())
                    && let Some(program) = slow.programs.get(&detail.path)
                {
                    *detail = Arc::new(detail.with(&program));
                }
                task
            };
            let tasks = all.iter().filter(|p| p.id.pid != IDLE).map(task).collect();
            deliver(Event::Sample(Box::new(Sample {
                tasks,
                now: now.clone(),
                graphics,
                // The first has nothing to compare with.
                tick: tick && times > 0,
                disk_only: rates.is_some(),
                ports: if *ports { processes::ports() } else { HashSet::new() },
            })));
            if let Some(start) = others.take() {
                start();
            }
            let _ = ask.send(all);
            times += 1;
        }
        let until = Instant::now() + FIRST.get(times.max(1) - 1).copied().unwrap_or(INTERVAL);
        loop {
            match inbox.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(Order::Run(true)) => {}
                Ok(Order::Run(false)) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Order::Ports(on)) => {
                    *ports = on;
                    if on {
                        break;
                    }
                }
                Ok(Order::Now) | Err(RecvTimeoutError::Timeout) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_rates() {
        let mut m = Meter::new();
        assert_eq!(m.rates([(1, 500)].into_iter())[&1], 0.0);
        m.at = Instant::now() - Duration::from_secs(2);
        let rates = m.rates([(1, 2500), (2, 9)].into_iter()).clone();
        assert!((990.0..=1000.0).contains(&rates[&1]) && rates[&2] == 0.0);
        // Too soon to tell anything new.
        assert_eq!(m.rates([(1, 9999)].into_iter()).get(&1), Some(&rates[&1]));
        m.at = Instant::now() - Duration::from_secs(2);
        // A number that went to another process.
        assert_eq!(m.rates([(1, 5)].into_iter())[&1], 0.0);
    }

    #[test]
    fn delivers_samples() {
        let (to, from) = channel();
        let to = Mutex::new(to);
        let worker = Worker::start(r"\\.\pipe\issai-none".into(), move |e| {
            let _ = to.lock().unwrap().send(e);
        });
        let start = Instant::now();
        worker.run(true);
        let next = || from.recv_timeout(Duration::from_secs(20)).unwrap();
        let (mut samples, mut programs, mut hardware, mut commands) = (0, 0, 0, 0);
        let me = std::process::id();
        loop {
            match next() {
                Event::Sample(s) => {
                    samples += 1;
                    // The first waits for nothing.
                    let mine = s.tasks.iter().find(|t| t.id.pid == me).unwrap();
                    assert!(!mine.name.is_empty() && mine.memory > 0 && mine.in_ram > 0);
                    assert!(samples > 2 || s.tick == (samples == 2));
                    assert!(!s.disk_only && s.now.memory.used > 0 && (0.0..=100.0).contains(&s.now.cpu));
                    println!("{:?}: sample", start.elapsed());
                }
                Event::Found(found) => {
                    assert!(samples > 0);
                    let (_, mine) = found.details.iter().find(|(id, _)| id.pid == me).unwrap();
                    assert!(mine.search.contains("issai"));
                    commands += !mine.command.is_empty() as usize;
                    println!("{:?}: found out", start.elapsed());
                }
                Event::Programs(found) => {
                    programs += found.len();
                    println!("{:?}: {} programs", start.elapsed(), found.len());
                }
                Event::Hardware(h) => {
                    hardware += 1;
                    assert!(!h.processor.is_empty());
                }
                _ => unreachable!(),
            }
            if samples > 3 && programs > 0 && commands > 0 {
                break;
            }
        }
        assert_eq!(hardware, 1);
        worker.run(false);
        // Opened again, it knows the programs at once.
        while from.recv_timeout(Duration::from_millis(1500)).is_ok() {}
        worker.run(true);
        assert!(matches!(next(), Event::Sample(_)));
        // On a busy computer there may be another sample before what was found out.
        let found = loop {
            match next() {
                Event::Found(found) => break found,
                Event::Sample(_) => {}
                _ => unreachable!(),
            }
        };
        let (_, mine) = found.details.iter().find(|(id, _)| id.pid == me).unwrap();
        assert!(mine.icon >= 0);
        worker.run(false);
    }

    /// Ends nothing but what it starts.
    #[test]
    fn ends_processes() {
        let (to, from) = channel();
        let to = Mutex::new(to);
        let worker = Worker::start(r"\\.\pipe\issai-none".into(), move |e| {
            let _ = to.lock().unwrap().send(e);
        });
        let mut child = std::process::Command::new("ping.exe")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let all = Sampler::default().processes().unwrap();
        let id = all.iter().find(|p| p.id.pid == child.id()).unwrap().id;
        worker.end(vec![id], "ping".into());
        let Event::Ended(None) = from.recv_timeout(Duration::from_secs(10)).unwrap() else { panic!() };
        assert_eq!(child.wait().unwrap().code(), Some(1));
        // It is gone already, which is fine.
        worker.end(vec![id], "ping".into());
        assert!(matches!(from.recv_timeout(Duration::from_secs(10)).unwrap(), Event::Ended(None)));
    }

    #[test]
    fn never_ends_windows() {
        let all = Sampler::default().processes().unwrap();
        let critical = all.iter().find(|p| p.name == "csrss.exe").unwrap().id;
        assert_eq!(end_listed(&format!("{}:{},4:0,junk", critical.pid, critical.started)), 2);
    }
}
