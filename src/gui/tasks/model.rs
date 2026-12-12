//! What the Task Manager lists: processes, put together by app or each by itself, in an order
//! that holds still while someone is pointing at it.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::programs::Program;
use super::query::{Facts, Query};
use crate::processes::{IDLE, Id};

/// What does not change while a process runs.
#[derive(Debug, Default, PartialEq)]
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
}

impl Detail {
    /// The same, once it is known what its program calls itself.
    pub fn with(&self, program: &Program) -> Self {
        let Self { path, command, services, .. } = self;
        let search = format!("{path}\n{}\n{command}\n{}", program.title, services.join("\n")).to_lowercase();
        Self {
            path: path.clone(),
            title: program.title.clone(),
            command: command.clone(),
            services: services.clone(),
            icon: program.icon,
            search,
        }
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
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Column {
    Name,
    Pid,
    Cpu,
    Memory,
    Disk,
    Gpu,
    Started,
    Command,
}

impl Column {
    pub const ALL: [Column; 8] = [
        Column::Name,
        Column::Pid,
        Column::Cpu,
        Column::Memory,
        Column::Disk,
        Column::Gpu,
        Column::Started,
        Column::Command,
    ];

    /// Whether the interesting end is the big one.
    pub fn starts_descending(self) -> bool {
        matches!(self, Column::Cpu | Column::Memory | Column::Disk | Column::Gpu | Column::Started)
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
    pub disk: u64,
    pub gpu: f64,
    pub started: i64,
    /// Its command line, or what it uses when that was asked.
    pub command: String,
    /// The processes it stands for.
    pub ids: Vec<Id>,
    pub window: isize,
    pub hung: bool,
    pub services: bool,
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
    pub sort: Column,
    pub descending: bool,
}

/// Programs that show web pages inside others, and belong to those.
const EMBEDDED: &str = "msedgewebview2.exe";

/// What a process is listed under.
fn app_of(task: &Task, by_pid: &HashMap<u32, &Task>) -> String {
    let mut owner = task;
    for _ in 0..20 {
        if !owner.name.eq_ignore_ascii_case(EMBEDDED) {
            break;
        }
        // The parent's number may have gone to another process since.
        match by_pid.get(&owner.parent) {
            Some(p) if p.id.started <= owner.id.started && p.id.pid != owner.id.pid => owner = p,
            _ => break,
        }
    }
    match &owner.detail {
        Some(d) if !d.path.is_empty() => d.path.to_lowercase(),
        _ => owner.name.to_lowercase(),
    }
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

    fn process(&self, task: &Task, uses: Vec<String>) -> Item {
        let d = task.detail.as_deref();
        let services = d.map(|d| d.services.join(", ")).filter(|s| !s.is_empty());
        let name = match (services, d.and_then(|d| role(&d.command))) {
            // The app that it is below has the name already.
            (Some(services), _) if self.grouped => services,
            (Some(services), _) => format!("{} ({services})", task.name),
            (None, Some(role)) => format!("{} ({role})", task.name),
            (None, None) => task.name.clone(),
        };
        Item {
            key: Key::Process(task.id),
            name,
            path: d.map(|d| d.path.clone()).unwrap_or_default(),
            icon: d.map_or(-1, |d| d.icon),
            cpu: task.cpu,
            memory: task.memory,
            disk: task.disk,
            gpu: task.gpu,
            started: task.id.started,
            command: if self.query.using.is_some() {
                uses.join(", ")
            } else {
                d.map(|d| d.command.clone()).unwrap_or_default()
            },
            ids: vec![task.id],
            window: task.window,
            hung: task.hung,
            services: d.is_some_and(|d| !d.services.is_empty()),
            ended: false,
            children: Vec::new(),
        }
    }

    fn facts<'a>(&'a self, texts: &'a [&'a str], tasks: &[&Task], pids: &'a [u32], uses: bool) -> Facts<'a> {
        Facts {
            texts,
            cpu: tasks.iter().map(|t| t.cpu).sum(),
            memory: tasks.iter().map(|t| t.memory).sum(),
            disk: tasks.iter().map(|t| t.disk).sum(),
            gpu: together(tasks.iter().map(|t| t.gpu)),
            pids,
            ports: self.ports,
            uses,
        }
    }

    /// An app with those of its processes that match, or all if it matches as a whole.
    fn app(&self, key: Key, tasks: &[&Task]) -> Option<Item> {
        let uses: Vec<Vec<String>> = tasks.iter().map(|t| self.uses(t)).collect();
        let names: Vec<String> = tasks.iter().map(|t| t.name.to_lowercase()).collect();
        let texts = |i: usize| [names[i].as_str(), tasks[i].detail.as_deref().map_or("", |d| d.search.as_str())];
        let matching =
            |i: usize| self.query.matches(&self.facts(&texts(i), &[tasks[i]], &[tasks[i].id.pid], !uses[i].is_empty()));
        let mut which: Vec<usize> = (0..tasks.len()).filter(|&i| matching(i)).collect();
        // Big only all together. Who uses a file is about single processes.
        if which.is_empty() && tasks.len() > 1 && self.query.using.is_none() {
            let all: Vec<&str> = (0..tasks.len()).flat_map(texts).collect();
            let pids: Vec<u32> = tasks.iter().map(|t| t.id.pid).collect();
            if self.query.matches(&self.facts(&all, tasks, &pids, false)) {
                which = (0..tasks.len()).collect();
            }
        }
        // The oldest is the one that was started, and the others by it.
        let first = *which.iter().min_by_key(|&&i| tasks[i].id.started)?;
        let mut children: Vec<Item> = which.iter().map(|&i| self.process(tasks[i], uses[i].clone())).collect();
        self.sort(&mut children);
        let main = self.process(tasks[first], uses[first].clone());
        let title = tasks.iter().filter_map(|t| t.detail.as_deref()).map(|d| d.title.as_str()).find(|t| !t.is_empty());
        // An embedded program is not what the app is called after.
        let owner = tasks.iter().find(|t| !t.name.eq_ignore_ascii_case(EMBEDDED)).and_then(|t| t.detail.as_deref());
        let title = owner.map(|d| d.title.as_str()).filter(|t| !t.is_empty()).or(title);
        let window = tasks.iter().find(|t| t.window != 0).map_or(0, |t| t.window);
        let name = match title.filter(|_| self.grouped) {
            // Windows runs its services in many processes with the same title.
            Some(t) if children.len() == 1 && main.services => format!("{t}: {}", main.name),
            Some(t) => t.to_string(),
            None if self.grouped => tasks[first].name.clone(),
            None => main.name.clone(),
        };
        Some(Item {
            key,
            name,
            cpu: children.iter().map(|c| c.cpu).sum(),
            memory: children.iter().map(|c| c.memory).sum(),
            disk: children.iter().map(|c| c.disk).sum(),
            gpu: together(children.iter().map(|c| c.gpu)),
            ids: children.iter().flat_map(|c| c.ids.clone()).collect(),
            hung: children.iter().any(|c| c.hung),
            services: children.iter().any(|c| c.services),
            path: owner.map(|d| d.path.clone()).filter(|p| !p.is_empty()).unwrap_or(main.path),
            icon: owner.map(|d| d.icon).filter(|&i| i >= 0).unwrap_or(main.icon),
            window,
            children,
            started: main.started,
            command: main.command,
            ended: false,
        })
    }

    pub fn build(&self, tasks: &[Task]) -> Vec<Item> {
        let by_pid: HashMap<u32, &Task> = tasks.iter().map(|t| (t.id.pid, t)).collect();
        let mut apps: HashMap<Key, Vec<&Task>> = HashMap::new();
        for t in tasks.iter().filter(|t| t.id.pid != IDLE) {
            let key = if self.grouped { Key::App(app_of(t, &by_pid)) } else { Key::Process(t.id) };
            apps.entry(key).or_default().push(t);
        }
        let mut out: Vec<Item> = apps.into_iter().filter_map(|(key, tasks)| self.app(key, &tasks)).collect();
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
                Column::Disk => a.disk.cmp(&b.disk),
                Column::Gpu => tenths(a.gpu).cmp(&tenths(b.gpu)),
                Column::Pid => a.ids.iter().min().cmp(&b.ids.iter().min()),
                Column::Started => a.started.cmp(&b.started),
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
    (item.cpu, item.memory, item.disk, item.gpu) = (0.0, 0, 0, 0.0);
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
        Task { id, parent, name, cpu, memory: pid as u64 * 1000, disk: 0, gpu: 0.0, detail, window: 0, hung: false }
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
        View { query: &query, ports: &HashSet::new(), used: &used, grouped, sort, descending }.build(&tasks())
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
            let view =
                View { query: &query, ports: &ports, used: &used, grouped, sort: Column::Name, descending: false };
            view.build(std::slice::from_ref(&host))[0].name.clone()
        };
        assert_eq!([name(false), name(true)], ["svchost.exe (Dhcp, Wcmsvc)", "Host Process: Dhcp, Wcmsvc"]);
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
        let view =
            View { query: &query, ports: &ports, used: &used, grouped: true, sort: Column::Cpu, descending: true };
        let alive = now.iter().map(|t| t.id).collect();
        let held = hold(view.build(&now), &old, &alive);
        assert_eq!(names(&held), ["Chrome", "Editor", "late.exe", "WebView", "New"]);
        assert_eq!(held.iter().map(|i| i.ended).collect::<Vec<_>>(), [false, false, true, false, false]);
        assert_eq!(held[0].children.iter().map(|i| i.ended).collect::<Vec<_>>(), [true, false]);
        assert_eq!((held[0].ids.len(), held[1].cpu), (1, 51.5));
        assert_eq!(names(&view.build(&now))[..2], ["New", "Editor"]);
    }

    #[test]
    fn reads_roles() {
        assert_eq!(role("a.exe --type=renderer --x"), Some("renderer"));
        assert_eq!(role("a.exe --type="), None);
        assert_eq!(role("a.exe"), None);
    }
}
