//! What the Task Manager lists: processes, put together by app or each by itself, in an order
//! that holds still while someone is pointing at it.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use super::programs::Program;
use super::query::{Facts, Query};
use super::starter::{self, agent, starter};
use crate::processes::{IDLE, Id};
use crate::scripts::{self, Run};

/// What does not change while a process runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Detail {
    /// Empty if unknown, as for Windows itself.
    pub path: String,
    /// What its program calls itself, such as "Google Chrome".
    pub title: String,
    pub command: String,
    pub services: Vec<String>,
    /// In the system's image list, or -1.
    pub icon: i32,
    /// All of the above in lowercase, to search in.
    pub search: String,
    /// Where it works, of those where that matters.
    pub folder: String,
    /// The agent that started it, and what to call that. The number is 0 if it had ended already.
    pub agent: Option<(Id, String)>,
    /// The script it runs, found out when first asked for.
    pub run: OnceLock<Option<Run>>,
}

impl Detail {
    /// The same, once it is known what its program calls itself.
    pub fn with(&self, program: &Program) -> Self {
        let Self { path, command, services, .. } = self;
        let search = format!("{path}\n{}\n{command}\n{}", program.title, services.join("\n")).to_lowercase();
        Self { title: program.title.clone(), icon: program.icon, search, run: OnceLock::new(), ..self.clone() }
    }
}

#[derive(Clone, Debug)]
pub struct Task {
    pub id: Id,
    pub parent: u32,
    pub name: String,
    /// Percent of all processors together.
    pub cpu: f64,
    pub memory: u64,
    pub in_ram: u64,
    /// Bytes per second.
    pub disk: u64,
    /// Percent of the busiest part of a graphics card.
    pub gpu: f64,
    pub detail: Option<Arc<Detail>>,
    /// A window of its own, or 0.
    pub window: isize,
    pub hung: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    App(String),
    Process(Id),
    /// Memory that belongs to no process, so that the columns add up.
    Rest,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Column {
    Name,
    Pid,
    Cpu,
    /// What ending it gives back, in RAM or not.
    Memory,
    InRam,
    Disk,
    Gpu,
    Started,
    /// What started it.
    By,
    Command,
}

impl Column {
    pub const ALL: [Column; 10] = [
        Column::Name,
        Column::Pid,
        Column::Cpu,
        Column::Memory,
        Column::InRam,
        Column::Disk,
        Column::Gpu,
        Column::Started,
        Column::By,
        Column::Command,
    ];

    /// Whether the interesting end is the big one.
    pub fn starts_descending(self) -> bool {
        use Column::*;
        matches!(self, Cpu | Memory | InRam | Disk | Gpu | Started)
    }
}

/// An app, or one of its processes.
#[derive(Clone, Debug)]
pub struct Item {
    pub key: Key,
    pub name: String,
    pub path: String,
    pub icon: i32,
    pub cpu: f64,
    pub memory: u64,
    pub in_ram: u64,
    pub disk: u64,
    pub gpu: f64,
    pub started: i64,
    /// What started it.
    pub by: String,
    /// Its command line, or what it uses when that was asked.
    pub command: String,
    /// The processes it stands for.
    pub ids: Vec<Id>,
    pub window: isize,
    pub hung: bool,
    pub services: bool,
    /// Not all started by the first of them, so that ending one says nothing about the others.
    pub apart: bool,
    /// Gone, but still shown so that what is below it does not move.
    pub ended: bool,
    /// The processes of an app, also when it is only one.
    pub children: Vec<Item>,
}

impl Item {
    pub fn can_expand(&self) -> bool {
        self.children.len() > 1
    }

    /// The one that was started first, and the others by it.
    pub fn main_process(&self) -> Option<Id> {
        self.ids.iter().copied().min_by_key(|id| id.started)
    }
}

/// Everything besides the processes that decides what is listed.
pub struct View<'a> {
    pub query: &'a Query,
    pub ports: &'a HashSet<(u16, u32)>,
    /// What each process uses of the file or folder asked about.
    pub used: &'a HashMap<u32, Vec<String>>,
    /// By app, or else every process by itself, under the name of its file.
    pub grouped: bool,
    /// All memory that is taken, and all RAM.
    pub taken: (u64, u64),
    pub sort: Column,
    pub descending: bool,
}

/// Programs that show web pages inside others, and belong to those.
const EMBEDDED: &str = "msedgewebview2.exe";

/// Parents are followed no further, in case they go in circles.
pub const GENERATIONS: usize = 20;

pub fn parent<'a>(task: &Task, by_pid: &HashMap<u32, &'a Task>) -> Option<&'a Task> {
    // Its number may have gone to another process since.
    by_pid.get(&task.parent).copied().filter(|p| p.id.started <= task.id.started && p.id.pid != task.id.pid)
}

pub fn run_of(task: &Task) -> Option<&Run> {
    let d = task.detail.as_deref()?;
    d.run.get_or_init(|| scripts::run(&task.name, &d.path, &d.command)).as_ref()
}

fn arguments_of(task: &Task) -> Option<&str> {
    task.detail.as_deref().map(|d| scripts::arguments(&d.command, &d.path))
}

/// What a process is listed under, and what to call that if not after its program.
fn place(task: &Task, by_pid: &HashMap<u32, &Task>) -> (String, Option<String>) {
    let mut at = task;
    for _ in 0..GENERATIONS {
        match run_of(at) {
            Some(Run::Worker) => match parent(at, by_pid) {
                Some(p) => at = p,
                None => return (format!("workers|{}", at.parent), Some("Python: left-over workers".into())),
            },
            Some(run) => return script_place(at, run, by_pid),
            None => break,
        }
    }
    (app_of(at, by_pid), None)
}

fn script_place(task: &Task, run: &Run, by_pid: &HashMap<u32, &Task>) -> (String, Option<String>) {
    let Run::Script { language, title, path } = run else { return (app_of(task, by_pid), None) };
    let mut key = format!("script|{language}|{path}");
    if !run.is_certain() {
        // Another "main.py" is another script, unless one only starts the other, as "py.exe" does.
        let mut first = task;
        for _ in 0..GENERATIONS {
            match parent(first, by_pid) {
                Some(p) if run_of(p) == Some(run) => first = p,
                _ => break,
            }
        }
        key += &format!("|{}|{}", first.id.pid, first.id.started);
    }
    (key, Some(format!("{language}: {title}")))
}

/// The program that a process belongs to.
fn app_of(task: &Task, by_pid: &HashMap<u32, &Task>) -> String {
    let mut owner = task;
    for _ in 0..GENERATIONS {
        if !owner.name.eq_ignore_ascii_case(EMBEDDED) {
            break;
        }
        let Some(p) = parent(owner, by_pid) else { break };
        owner = p;
    }
    match &owner.detail {
        Some(d) if !d.path.is_empty() => d.path.to_lowercase(),
        _ => owner.name.to_lowercase(),
    }
}

/// Whether the others were started by the first one, or by those that it started.
fn is_family(first: &Task, all: &[&Task], by_pid: &HashMap<u32, &Task>) -> bool {
    all.iter().all(|t| {
        let mut at = *t;
        for _ in 0..GENERATIONS {
            if at.id == first.id {
                return true;
            }
            let Some(p) = parent(at, by_pid) else { return false };
            at = p;
        }
        false
    })
}

/// Percent of a graphics card that several processes use. Each may use another part of it.
fn together(all: impl Iterator<Item = f64>) -> f64 {
    all.sum::<f64>().min(100.0)
}

/// What a process of an app is for, where its command line tells.
fn role(command: &str) -> Option<&str> {
    let rest = command.split_once("--type=")?.1;
    let end = rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '-').unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

impl View<'_> {
    /// What a process uses of what was asked about: what was found open, or its own program.
    fn uses(&self, task: &Task) -> Vec<String> {
        let Some(target) = &self.query.using else { return Vec::new() };
        let mut out = self.used.get(&task.id.pid).cloned().unwrap_or_default();
        if let Some(d) = &task.detail {
            let inside = d.path.len() >= target.len()
                && d.path.is_char_boundary(target.len())
                && d.path[..target.len()].to_lowercase() == target.to_lowercase()
                && (target.ends_with('\\') || matches!(d.path.as_bytes().get(target.len()), None | Some(b'\\')));
            if inside && !out.iter().any(|p| p.eq_ignore_ascii_case(&d.path)) {
                out.push(d.path.clone());
            }
        }
        out
    }

    fn process(&self, task: &Task, uses: Vec<String>, by: &str) -> Item {
        let d = task.detail.as_deref();
        let folder = d.map(|d| d.folder.as_str()).filter(|f| !f.is_empty());
        let services = d.map(|d| d.services.join(", ")).filter(|s| !s.is_empty());
        let name = match (services, d.and_then(|d| role(&d.command))) {
            // The app that it is below has the name already.
            (Some(services), _) if self.grouped => services,
            (Some(services), _) => format!("{} ({services})", task.name),
            (None, Some(role)) => format!("{} ({role})", task.name),
            (None, None) => match run_of(task) {
                // Several may be open, each for something else.
                run if folder.is_some() && agent(&task.name, run).is_some() => {
                    format!("{} ({})", task.name, folder.unwrap_or_default())
                }
                Some(Run::Worker) => format!("{} (worker)", task.name),
                // What it is below is called after the script already.
                Some(Run::Script { title, .. }) if !self.grouped => format!("{} ({title})", task.name),
                _ => task.name.clone(),
            },
        };
        Item {
            key: Key::Process(task.id),
            name,
            path: d.map(|d| d.path.clone()).unwrap_or_default(),
            icon: d.map_or(-1, |d| d.icon),
            cpu: task.cpu,
            memory: task.memory,
            in_ram: task.in_ram,
            disk: task.disk,
            gpu: task.gpu,
            started: task.id.started,
            by: by.to_string(),
            command: if self.query.using.is_some() {
                uses.join(", ")
            } else {
                d.map(|d| d.command.clone()).unwrap_or_default()
            },
            ids: vec![task.id],
            window: task.window,
            hung: task.hung,
            services: d.is_some_and(|d| !d.services.is_empty()),
            apart: false,
            ended: false,
            children: Vec::new(),
        }
    }

    fn facts<'a>(
        &'a self,
        texts: &'a [&'a str],
        tasks: &[&Task],
        pids: &'a [u32],
        by: &'a [&'a str],
        uses: bool,
    ) -> Facts<'a> {
        Facts {
            texts,
            by,
            cpu: tasks.iter().map(|t| t.cpu).sum(),
            memory: tasks.iter().map(|t| t.memory).sum(),
            in_ram: tasks.iter().map(|t| t.in_ram).sum(),
            disk: tasks.iter().map(|t| t.disk).sum(),
            gpu: together(tasks.iter().map(|t| t.gpu)),
            pids,
            ports: self.ports,
            uses,
        }
    }

    /// An app with those of its processes that match, or all if it matches as a whole. `called` is
    /// its name if that is not the one of its program.
    fn app(
        &self,
        key: Key,
        called: Option<String>,
        tasks: &[&Task],
        by_pid: &HashMap<u32, &Task>,
        starters: &HashMap<u32, String>,
    ) -> Option<Item> {
        let by: Vec<&str> = tasks.iter().map(|t| starters.get(&t.id.pid).map_or("", |s| s)).collect();
        let uses: Vec<Vec<String>> = tasks.iter().map(|t| self.uses(t)).collect();
        let names: Vec<String> = tasks.iter().map(|t| t.name.to_lowercase()).collect();
        let texts = |i: usize| [names[i].as_str(), tasks[i].detail.as_deref().map_or("", |d| d.search.as_str())];
        let matching = |i: usize| {
            let pid = [tasks[i].id.pid];
            self.query.matches(&self.facts(&texts(i), &[tasks[i]], &pid, &by[i..=i], !uses[i].is_empty()))
        };
        let mut which: Vec<usize> = (0..tasks.len()).filter(|&i| matching(i)).collect();
        // Big only all together. Who uses a file is about single processes.
        if which.is_empty() && tasks.len() > 1 && self.query.using.is_none() {
            let all: Vec<&str> = (0..tasks.len()).flat_map(texts).collect();
            let pids: Vec<u32> = tasks.iter().map(|t| t.id.pid).collect();
            if self.query.matches(&self.facts(&all, tasks, &pids, &by, false)) {
                which = (0..tasks.len()).collect();
            }
        }
        // The oldest is the one that was started, and the others by it.
        let first = *which.iter().min_by_key(|&&i| tasks[i].id.started)?;
        let mut children: Vec<Item> = which.iter().map(|&i| self.process(tasks[i], uses[i].clone(), by[i])).collect();
        self.sort(&mut children);
        let main = self.process(tasks[first], uses[first].clone(), by[first]);
        let title = tasks.iter().filter_map(|t| t.detail.as_deref()).map(|d| d.title.as_str()).find(|t| !t.is_empty());
        // An embedded program is not what the app is called after.
        let owner = tasks.iter().find(|t| !t.name.eq_ignore_ascii_case(EMBEDDED)).and_then(|t| t.detail.as_deref());
        let title = owner.map(|d| d.title.as_str()).filter(|t| !t.is_empty()).or(title);
        let window = tasks.iter().find(|t| t.window != 0).map_or(0, |t| t.window);
        let name = match called.as_deref().or(title).filter(|_| self.grouped) {
            // Windows runs its services in many processes with the same title.
            Some(t) if children.len() == 1 && main.services => format!("{t}: {}", main.name),
            Some(t) => t.to_string(),
            None if self.grouped => tasks[first].name.clone(),
            None => main.name.clone(),
        };
        let shown: Vec<&Task> = which.iter().map(|&i| tasks[i]).collect();
        let apart = !is_family(tasks[first], &shown, by_pid);
        // That of one of them is only that of all if it says the same.
        let same = !apart || shown.iter().all(|t| arguments_of(t) == arguments_of(tasks[first]));
        Some(Item {
            key,
            name,
            cpu: children.iter().map(|c| c.cpu).sum(),
            memory: children.iter().map(|c| c.memory).sum(),
            in_ram: children.iter().map(|c| c.in_ram).sum(),
            disk: children.iter().map(|c| c.disk).sum(),
            gpu: together(children.iter().map(|c| c.gpu)),
            ids: children.iter().flat_map(|c| c.ids.clone()).collect(),
            hung: children.iter().any(|c| c.hung),
            services: children.iter().any(|c| c.services),
            path: owner.map(|d| d.path.clone()).filter(|p| !p.is_empty()).unwrap_or(main.path),
            icon: owner.map(|d| d.icon).filter(|&i| i >= 0).unwrap_or(main.icon),
            window,
            by: starter::together(which.iter().map(|&i| by[i])),
            children,
            started: main.started,
            command: if same { main.command } else { String::new() },
            apart,
            ended: false,
        })
    }

    /// What the processes do not account for: what Windows uses itself, what several programs share,
    /// and, of RAM, what was taken from programs and is yet to be written to the page file.
    fn rest(&self, tasks: &[Task]) -> Option<Item> {
        let memory = self.taken.0.saturating_sub(tasks.iter().map(|t| t.memory).sum());
        let in_ram = self.taken.1.saturating_sub(tasks.iter().map(|t| t.in_ram).sum());
        (self.query.is_empty() && memory + in_ram > 0).then(|| Item {
            key: Key::Rest,
            name: "Windows and shared memory".into(),
            path: String::new(),
            icon: -1,
            cpu: 0.0,
            memory,
            in_ram,
            disk: 0,
            gpu: 0.0,
            started: 0,
            by: String::new(),
            command: String::new(),
            ids: Vec::new(),
            window: 0,
            hung: false,
            services: false,
            apart: false,
            ended: false,
            children: Vec::new(),
        })
    }

    pub fn build(&self, tasks: &[Task]) -> Vec<Item> {
        let by_pid: HashMap<u32, &Task> = tasks.iter().map(|t| (t.id.pid, t)).collect();
        let mut apps: HashMap<Key, (Option<String>, Vec<&Task>)> = HashMap::new();
        let listed: Vec<&Task> = tasks.iter().filter(|t| t.id.pid != IDLE).collect();
        let places: Vec<(String, Option<String>)> = listed.iter().map(|t| place(t, &by_pid)).collect();
        let place_of: HashMap<u32, &str> = listed.iter().zip(&places).map(|(t, p)| (t.id.pid, p.0.as_str())).collect();
        let starters: HashMap<u32, String> =
            listed.iter().map(|t| (t.id.pid, starter(t, &by_pid, &place_of))).collect();
        for (t, (place, called)) in listed.into_iter().zip(&places) {
            let (key, called) =
                if self.grouped { (Key::App(place.clone()), called.clone()) } else { (Key::Process(t.id), None) };
            apps.entry(key).or_insert((called, Vec::new())).1.push(t);
        }
        let mut out: Vec<Item> = apps
            .into_iter()
            .filter_map(|(key, (called, tasks))| self.app(key, called, &tasks, &by_pid, &starters))
            .chain(self.rest(tasks))
            .collect();
        self.sort(&mut out);
        out
    }

    pub fn sort(&self, items: &mut [Item]) {
        let tenths = |cpu: f64| (cpu * 10.0).round() as i64;
        items.sort_by_cached_key(|i| (i.name.to_lowercase(), i.ids.first().copied()));
        if self.sort == Column::Name {
            if self.descending {
                items.reverse();
            }
            return;
        }
        // What looks equal stays in the order of names.
        items.sort_by(|a, b| {
            let order = match self.sort {
                Column::Cpu => tenths(a.cpu).cmp(&tenths(b.cpu)),
                Column::Memory => a.memory.cmp(&b.memory),
                Column::InRam => a.in_ram.cmp(&b.in_ram),
                Column::Disk => a.disk.cmp(&b.disk),
                Column::Gpu => tenths(a.gpu).cmp(&tenths(b.gpu)),
                Column::Pid => a.ids.iter().min().cmp(&b.ids.iter().min()),
                Column::Started => a.started.cmp(&b.started),
                Column::By => a.by.to_lowercase().cmp(&b.by.to_lowercase()),
                Column::Command => a.command.to_lowercase().cmp(&b.command.to_lowercase()),
                Column::Name => Ordering::Equal,
            };
            if self.descending { order.reverse() } else { order }
        });
    }
}

/// `new` in the order of `old`, so that nothing moves: what is gone keeps its place, and what
/// is new goes last.
pub fn hold(new: Vec<Item>, old: &[Item], alive: &HashSet<Id>) -> Vec<Item> {
    let order: Vec<Key> = new.iter().map(|i| i.key.clone()).collect();
    let mut by_key: HashMap<Key, Item> = new.into_iter().map(|i| (i.key.clone(), i)).collect();
    let mut out = Vec::with_capacity(old.len());
    for o in old {
        out.push(match by_key.remove(&o.key) {
            Some(mut item) => {
                item.children = hold(std::mem::take(&mut item.children), &o.children, alive);
                item
            }
            None => {
                let mut kept = o.clone();
                // It may also only have stopped matching what was searched for.
                if !o.ids.iter().any(|id| alive.contains(id)) {
                    end(&mut kept);
                }
                kept
            }
        });
    }
    out.extend(order.iter().filter_map(|k| by_key.remove(k)));
    out
}

fn end(item: &mut Item) {
    item.ended = true;
    (item.cpu, item.memory, item.in_ram, item.disk, item.gpu) = (0.0, 0, 0, 0, 0.0);
    (item.window, item.hung) = (0, false);
    item.children.iter_mut().for_each(end);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(pid: u32, parent: u32, path: &str, title: &str, cpu: f64) -> Task {
        let name = path.rsplit('\\').next().unwrap().to_string();
        let detail = Detail {
            path: path.into(),
            title: title.into(),
            command: format!("{path} --type=gpu-process --x"),
            search: format!("{path}\n{title}").to_lowercase(),
            icon: -1,
            ..Detail::default()
        };
        let detail = Some(Arc::new(detail));
        let id = Id { pid, started: pid as i64 };
        let memory = pid as u64 * 1000;
        let in_ram = memory / 10;
        Task { id, parent, name, cpu, memory, in_ram, disk: 0, gpu: 0.0, detail, window: 0, hung: false }
    }

    fn tasks() -> Vec<Task> {
        vec![
            task(1, 0, r"C:\chrome.exe", "Chrome", 3.0),
            task(2, 1, r"C:\chrome.exe", "Chrome", 4.0),
            task(3, 0, r"C:\edit.exe", "Editor", 5.0),
            task(4, 3, r"C:\x\msedgewebview2.exe", "WebView", 1.0),
            task(5, 4, r"C:\x\msedgewebview2.exe", "WebView", 0.5),
            // Its parent is gone, and the number was taken by a later process.
            task(6, 9, r"C:\x\msedgewebview2.exe", "WebView", 0.0),
            task(9, 0, r"C:\late.exe", "", 0.0),
        ]
    }

    fn built(query: &str, used: &[(u32, &str)], sort: Column, descending: bool, grouped: bool) -> Vec<Item> {
        let used = used.iter().map(|&(pid, p)| (pid, vec![p.to_string()])).collect();
        let query = Query::parse(query);
        View { query: &query, ports: &HashSet::new(), used: &used, taken: (0, 0), grouped, sort, descending }
            .build(&tasks())
    }

    fn names(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| i.name.as_str()).collect()
    }

    #[test]
    fn groups_by_app() {
        let items = built("", &[], Column::Cpu, true, true);
        assert_eq!(names(&items), ["Chrome", "Editor", "late.exe", "WebView"]);
        assert_eq!((items[0].cpu, items[0].memory, items[0].children.len()), (7.0, 3000, 2));
        assert_eq!(names(&items[0].children), ["chrome.exe (gpu-process)"; 2]);
        assert_eq!(items[0].children[0].ids[0].pid, 2);
        assert_eq!((items[1].ids.len(), items[1].path.as_str()), (3, r"C:\edit.exe"));
        assert!(items[1].can_expand() && !items[2].can_expand());
        assert_eq!(items[0].main_process().map(|id| id.pid), Some(1));
    }

    #[test]
    fn lists_every_process() {
        let items = built("", &[], Column::Pid, false, false);
        let files = ["chrome", "chrome", "edit", "msedgewebview2", "msedgewebview2", "msedgewebview2", "late"];
        assert_eq!(names(&items), files.map(|f| format!("{f}.exe (gpu-process)")));
        assert!(items.iter().all(|i| i.ids.len() == 1 && !i.can_expand()));
        // The name of the app still finds them.
        assert_eq!(built("editor", &[], Column::Name, false, false).len(), 1);

        let mut host = task(7, 0, r"C:\svchost.exe", "Host Process", 0.0);
        let services = vec!["Dhcp".to_string(), "Wcmsvc".to_string()];
        host.detail = host.detail.map(|d| Arc::new(Detail { services, ..Arc::into_inner(d).unwrap() }));
        let (query, ports, used) = (Query::default(), HashSet::new(), HashMap::new());
        let name = |grouped| {
            let view = View {
                query: &query,
                ports: &ports,
                used: &used,
                taken: (0, 0),
                grouped,
                sort: Column::Name,
                descending: false,
            };
            view.build(std::slice::from_ref(&host))[0].name.clone()
        };
        assert_eq!([name(false), name(true)], ["svchost.exe (Dhcp, Wcmsvc)", "Host Process: Dhcp, Wcmsvc"]);
    }

    #[test]
    fn adds_up() {
        let (empty, some) = (Query::default(), Query::parse("chrome"));
        let (ports, used) = (HashSet::new(), HashMap::new());
        for grouped in [true, false] {
            let list = |query, taken| {
                let sort = Column::Memory;
                View { query, ports: &ports, used: &used, taken, grouped, sort, descending: true }.build(&tasks())
            };
            let items = list(&empty, (50_000, 4000));
            assert_eq!(items.iter().map(|i| i.memory).sum::<u64>(), 50_000);
            assert_eq!(items.iter().map(|i| i.in_ram).sum::<u64>(), 4000);
            assert!(items[0].key == Key::Rest && items[0].ids.is_empty() && !items[0].can_expand());
            // Not when only some are listed, nor when there is none because Windows was asked later.
            assert!(list(&some, (50_000, 4000)).iter().all(|i| i.key != Key::Rest));
            assert!(list(&empty, (10, 10)).iter().all(|i| i.key != Key::Rest));
        }
    }

    #[test]
    fn searches() {
        // Only one of the processes is busy enough.
        let items = built("cpu:>3.5 chrome", &[], Column::Name, false, true);
        assert_eq!((items.len(), items[0].ids.len()), (1, 1));
        // None is, but the app is.
        let items = built("cpu:>6.5", &[], Column::Name, false, true);
        assert_eq!((names(&items), items[0].ids.len()), (vec!["Chrome"], 2));
        let items = built(r"using:C:\docs", &[(3, r"C:\docs\a.txt")], Column::Name, false, true);
        assert_eq!((names(&items), items[0].command.as_str()), (vec!["Editor"], r"C:\docs\a.txt"));
        // Running from there is using it too.
        assert_eq!(names(&built(r"using:c:\X", &[], Column::Name, false, true)), ["Editor", "WebView"]);
        assert_eq!(names(&built(r"using:C:\late.exe", &[], Column::Name, false, true)), ["late.exe"]);
        assert!(built(r"using:C:\lat", &[], Column::Name, false, true).is_empty());
    }

    #[test]
    fn holds_still() {
        let old = built("", &[], Column::Cpu, true, true);
        let mut now = tasks();
        now.retain(|t| t.id.pid != 9 && t.id.pid != 2);
        now[1].cpu = 50.0;
        now.push(task(20, 0, r"C:\new.exe", "New", 99.0));
        let (query, used) = (Query::default(), HashMap::new());
        let ports = HashSet::new();
        let view = View {
            query: &query,
            ports: &ports,
            used: &used,
            taken: (0, 0),
            grouped: true,
            sort: Column::Cpu,
            descending: true,
        };
        let alive = now.iter().map(|t| t.id).collect();
        let held = hold(view.build(&now), &old, &alive);
        assert_eq!(names(&held), ["Chrome", "Editor", "late.exe", "WebView", "New"]);
        assert_eq!(held.iter().map(|i| i.ended).collect::<Vec<_>>(), [false, false, true, false, false]);
        assert_eq!(held[0].children.iter().map(|i| i.ended).collect::<Vec<_>>(), [true, false]);
        assert_eq!((held[0].ids.len(), held[1].cpu), (1, 51.5));
        assert_eq!(names(&view.build(&now))[..2], ["New", "Editor"]);
    }

    fn script(pid: u32, parent: u32, path: &str, arguments: &str) -> Task {
        let mut out = task(pid, parent, path, "Python", 1.0);
        let detail =
            Detail { command: format!("\"{path}\" {arguments}"), ..Arc::into_inner(out.detail.unwrap()).unwrap() };
        out.detail = Some(Arc::new(detail));
        out
    }

    #[test]
    fn groups_by_script() {
        let (python, launcher) = (r"C:\Python\python.exe", r"C:\Windows\py.exe");
        let worker = r#"-c "from multiprocessing.spawn import spawn_main; spawn_main(parent_pid=1)""#;
        let all = [
            script(10, 1, python, "rzip.py index"),
            script(11, 10, python, worker),
            script(12, 11, python, worker),
            // One tool that several others started, through the Python of its own.
            script(20, 2, r"C:\t\python.exe", r"C:\t\mcp.py"),
            script(21, 20, python, r"C:\t\mcp.py"),
            script(22, 3, r"C:\t\python.exe", r"C:\t\mcp.py"),
            script(23, 22, python, r"C:\t\mcp.py"),
            // Two that only have the same name.
            script(30, 4, launcher, "main.py"),
            script(31, 30, python, "main.py"),
            script(32, 5, python, "main.py"),
            // What started it is gone.
            script(40, 999, python, worker),
            script(41, 999, python, worker),
            // Nothing to tell them apart by.
            script(50, 6, python, "-c 1"),
            script(51, 7, python, "-c 2"),
        ];
        let (query, ports, used) = (Query::default(), HashSet::new(), HashMap::new());
        let view = |grouped| {
            View {
                query: &query,
                ports: &ports,
                used: &used,
                taken: (0, 0),
                grouped,
                sort: Column::Pid,
                descending: false,
            }
            .build(&all)
        };
        let items = view(true);
        let listed: Vec<_> = items.iter().map(|i| (i.name.as_str(), i.ids.len(), i.apart)).collect();
        assert_eq!(
            listed,
            [
                ("Python: rzip.py", 3, false),
                ("Python: mcp.py", 4, true),
                ("Python: main.py", 2, false),
                ("Python: main.py", 1, false),
                ("Python: left-over workers", 2, true),
                ("Python", 2, true),
            ]
        );
        // The command line of one is only shown for all if it is true of all.
        let commands: Vec<_> = items.iter().map(|i| scripts::arguments(&i.command, "")).collect();
        assert_eq!(commands[..4], ["rzip.py index", r"C:\t\mcp.py", "main.py", "main.py"]);
        assert_eq!(items[5].command, "");
        assert_eq!(names(&items[0].children), ["python.exe", "python.exe (worker)", "python.exe (worker)"]);
        assert_eq!(view(false)[0].name, "python.exe (rzip.py)");
    }

    #[test]
    fn tells_what_started_it() {
        let agent = |pid, parent, folder: &str| {
            let mut out = task(pid, parent, r"C:\bin\claude.exe", "Claude", 0.0);
            let detail = Detail {
                folder: folder.into(),
                command: String::new(),
                ..Arc::into_inner(out.detail.unwrap()).unwrap()
            };
            out.detail = Some(Arc::new(detail));
            out
        };
        let plain = |pid, parent, path: &str, title: &str| {
            let mut out = task(pid, parent, path, title, 0.0);
            let detail = Detail { command: path.into(), ..Arc::into_inner(out.detail.unwrap()).unwrap() };
            out.detail = Some(Arc::new(detail));
            out
        };
        let remembered = |mut task: Task, pid, label: &str| {
            let agent = Some((Id { pid, started: pid as i64 }, label.to_string()));
            let detail = Detail { agent, ..Arc::into_inner(task.detail.unwrap()).unwrap() };
            task.detail = Some(Arc::new(detail));
            task
        };
        let python = r"C:\Python\python.exe";
        let all = [
            plain(2, 999, r"C:\Windows\explorer.exe", "Windows Explorer"),
            plain(3, 2, r"C:\t\WindowsTerminal.exe", "Terminal"),
            plain(4, 3, r"C:\Windows\cmd.exe", "Command Processor"),
            agent(10, 4, r"H:\game"),
            agent(11, 4, r"H:\site"),
            plain(12, 10, r"C:\git\bash.exe", "Git"),
            script(13, 12, python, "rzip.py index"),
            plain(14, 13, r"C:\x\ffmpeg.exe", ""),
            script(15, 10, python, r"C:\t\mcp.py"),
            script(16, 11, python, r"C:\t\mcp.py"),
            // Without an agent, it is the script.
            script(20, 4, python, "all.py"),
            plain(21, 20, r"C:\x\7z.exe", "7-Zip"),
            // Its own processes do not count.
            plain(30, 2, r"C:\chrome.exe", "Chrome"),
            plain(31, 30, r"C:\chrome.exe", "Chrome"),
            plain(40, 999, r"C:\left.exe", ""),
            // What was in between has ended, but not been forgotten.
            remembered(plain(41, 999, r"C:\late.exe", ""), 11, r"Claude in H:\site"),
            remembered(plain(42, 999, r"C:\later.exe", ""), 998, r"Claude in H:\old"),
        ];
        let (ports, used) = (HashSet::new(), HashMap::new());
        let list = |query: &str, grouped| -> Vec<(String, String)> {
            let query = Query::parse(query);
            let view = View {
                query: &query,
                ports: &ports,
                used: &used,
                taken: (0, 0),
                grouped,
                sort: Column::Pid,
                descending: false,
            };
            view.build(&all).into_iter().map(|i| (i.name, i.by)).collect()
        };
        let items = list("", true);
        let by = |name: &str| items.iter().find(|i| i.0 == name).unwrap().1.as_str();
        assert_eq!(by("Claude"), "Terminal");
        assert_eq!(by("Python: rzip.py"), r"Claude in H:\game");
        assert_eq!(by("ffmpeg.exe"), r"Claude in H:\game");
        assert_eq!(by("Python: mcp.py"), "Claude (2)");
        assert_eq!(by("Python: all.py"), "Terminal");
        assert_eq!(by("7-Zip"), "Python: all.py");
        assert_eq!(by("Chrome"), "Windows Explorer");
        assert_eq!(by("left.exe"), starter::ENDED);
        assert_eq!(by("late.exe"), r"Claude in H:\site");
        assert_eq!(by("later.exe"), r"Claude in H:\old (ended)");

        let names: Vec<_> = list(r"by:h:\GAME", true).into_iter().map(|i| i.0).collect();
        assert_eq!(names, ["Git", "Python: rzip.py", "ffmpeg.exe", "Python: mcp.py"]);
        let names: Vec<_> = list("by:claude !by:game", true).into_iter().map(|i| i.0).collect();
        assert_eq!(names, ["Python: mcp.py", "late.exe", "later.exe"]);
        let names: Vec<_> = list("by:\"in H:\\site\"", false).into_iter().map(|i| i.0).collect();
        assert_eq!(names, ["python.exe (mcp.py)", "late.exe"]);
        assert!(list("claude", false).iter().any(|i| i.0 == r"claude.exe (H:\game)"));
    }

    #[test]
    fn reads_roles() {
        assert_eq!(role("a.exe --type=renderer --x"), Some("renderer"));
        assert_eq!(role("a.exe --type="), None);
        assert_eq!(role("a.exe"), None);
    }
}
