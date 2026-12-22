//! Tools that tell Claude what runs on the computer, who uses a file, and what starts by itself.
//! Nothing here changes anything. What programs were started with is never told, as that may hold
//! passwords: only the name of a script.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Com::CoUninitialize;

use super::room::{drive_of, items, items_argument, path_argument};
use super::{string_property, tool, whole_number};
use crate::admin;
use crate::gui::text::local_time;
use crate::json::{Value, object};
use crate::performance::Memory;
use crate::processes::{self, Devices, IDLE, Id, Process, Sampler};
use crate::scripts::{self, Run};
use crate::space::human;
use crate::startup::{self, Entry, Files};
use crate::volume;

/// What programs use is measured over this long.
const MEASURE: Duration = Duration::from_millis(500);
/// How long to look through a folder for what is in use.
const PATIENCE: Duration = Duration::from_secs(20);
/// Most files listed for each process that uses some, and most ports.
const MOST_NAMED: usize = 5;
/// What is said of a program instead of its name.
const LEFT_OUT: &str = "(a program on a drive that is left out)";

pub(super) fn tools() -> Vec<Value> {
    let sort = object([
        ("type", "string".into()),
        ("enum", Value::Array(vec!["cpu".into(), "memory".into(), "io".into()])),
        ("default", "cpu".into()),
        ("description", "What to sort by, most first.".into()),
    ]);
    let port = object([
        ("type", "integer".into()),
        ("minimum", 1u64.into()),
        ("maximum", (u16::MAX as u64).into()),
        ("description", "Only what uses this port of this computer, such as 3000.".into()),
    ]);
    let include_windows = object([
        ("type", "boolean".into()),
        ("default", false.into()),
        ("description", "Also list the parts of Windows itself, which are hundreds.".into()),
    ]);
    vec![
        tool(
            "processes",
            "What is running, or uses a file or port",
            "Shows what runs on this computer, and answers three questions that are hard to answer otherwise. What \
             keeps a file or folder from being deleted, replaced or built (access denied, file in use, EBUSY, \
             LNK1104): give its path. What is on a port: give the port. What makes the computer slow, or which \
             node.exe is which: leave everything out for the heaviest programs, then give a name to see each \
             process of one with its pid, the script it runs, the folder it works in, its ports, its services and \
             what started it. Takes about half a second, longer for a big folder. It ends nothing; ask the user \
             before ending a process that you did not start.",
            object([
                (
                    "path",
                    string_property(
                        "Only what has this file or folder open, or anything in it. Must be a full path; \
                         %USERPROFILE% and ~ work.",
                    ),
                ),
                ("port", port),
                (
                    "name",
                    string_property(
                        "Only processes with this in their name, program's path, script, working folder or \
                         services, such as node, or the name of a project's folder.",
                    ),
                ),
                ("sort", sort),
                ("limit", items("How many to list.")),
            ]),
            &[],
        ),
        tool(
            "startup_programs",
            "What starts by itself",
            "Lists what starts with Windows or when someone signs in, from every place there is: the registry, startup \
             folders, Store apps, scheduled tasks, services and drivers, with what is turned off and what is left \
             of programs that are gone. Takes about a second. It changes nothing: the user can turn each off in \
             issai's Task Manager, under Startup.",
            object([
                ("name", string_property("Only what has this in its name or program.")),
                ("include_windows", include_windows),
                ("limit", items("How many to list of each kind.")),
            ]),
            &[],
        ),
    ]
}

/// Answers one of these tools, or `None` if `name` is none of them.
pub(super) fn call(name: &str, arguments: &Value, everywhere: bool) -> Option<Result<String, String>> {
    let private = || if everywhere { Private::default() } else { Private::read() };
    match name {
        "processes" => Some(running(arguments, &private())),
        // Windows keeps a window for what this needs, for as long as the thread lives, and would
        // wait for it to answer.
        "startup_programs" => Some(std::thread::scope(|s| {
            let listing = s.spawn(|| starting(arguments, &private()));
            listing.join().unwrap_or_else(|_| Err("issai could not list them".into()))
        })),
        _ => None,
    }
}

fn text_argument(arguments: &Value, key: &str) -> Option<String> {
    let text = arguments.get(key)?.as_str()?.trim().to_lowercase();
    (!text.is_empty()).then_some(text)
}

/// The drives that are none of Claude's business. Any that may be encrypted or removed, whatever
/// is on them, as programs run from more than those that are indexed.
#[derive(Default)]
struct Private(Vec<char>);

impl Private {
    fn read() -> Self {
        let system = admin::system_letter();
        let drives = volume::drives().into_iter().filter(|d| d.letter != system);
        Self(drives.filter(|d| volume::check_internal(d).is_err()).map(|d| d.letter).collect())
    }

    /// Whether a path or command has anything to do with one of them.
    fn is_in(&self, text: &str) -> bool {
        let text = text.as_bytes();
        // Not the "s:" in "https://", but "K:" anywhere else, such as in "--root=K:\".
        text.windows(2).enumerate().any(|(i, w)| {
            let starts = i == 0 || !text[i - 1].is_ascii_alphanumeric();
            w[1] == b':' && starts && self.0.contains(&(w[0].to_ascii_uppercase() as char))
        })
    }

    /// The path itself, without links and other ways to write it that may lead elsewhere.
    fn real(&self, path: &str) -> Result<String, String> {
        let left_out = |path: &str| {
            let letter = drive_of(path).map_or("This path".to_string(), |l| format!("{l}:"));
            format!("{letter} is left out, as set in issai's options.")
        };
        if self.is_in(path) {
            return Err(left_out(path));
        }
        if !Path::new(path).is_absolute() {
            return Err(r"path must be a full path, such as C:\Users\me\project".into());
        }
        let real = match fs::canonicalize(path) {
            Ok(real) => real.to_string_lossy().into_owned(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(format!("{path} does not exist")),
            // Windows opens some of its own files for nobody.
            Err(_) if self.0.is_empty() => return Ok(path.to_string()),
            Err(e) => return Err(format!("{path}: {e}")),
        };
        let real = match real.strip_prefix(r"\\?\UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => real.strip_prefix(r"\\?\").unwrap_or(&real).to_string(),
        };
        let is_known = drive_of(&real).is_some() || real.starts_with(r"\\");
        match self.is_in(&real) || !is_known && !self.0.is_empty() {
            true => Err(left_out(&real)),
            false => Ok(real),
        }
    }
}

/// A process, with only what may be told.
struct Row {
    id: Id,
    parent: u32,
    name: String,
    /// The program it runs, or empty if unknown.
    program: String,
    script: String,
    folder: String,
    services: Vec<String>,
    /// Of the whole computer, in percent.
    cpu: f64,
    memory: u64,
    /// Bytes read and written a second.
    io: f64,
    is_private: bool,
}

impl Row {
    fn new(p: &Process, private: &Private, devices: &mut Devices) -> Self {
        let program = processes::image(p.id.pid, devices).unwrap_or_default();
        let is_private = private.is_in(&program);
        let (name, program) = if is_private { (LEFT_OUT.into(), String::new()) } else { (p.name.clone(), program) };
        Self {
            id: p.id,
            parent: p.parent,
            name,
            program,
            script: String::new(),
            folder: String::new(),
            services: Vec::new(),
            cpu: 0.0,
            memory: p.memory,
            io: 0.0,
            is_private,
        }
    }

    /// Adds which script it runs and where it works, which its own memory tells.
    fn look_inside(&mut self, private: &Private) {
        if self.is_private || self.id.pid <= processes::SYSTEM {
            return;
        }
        let folder = processes::folder(self.id.pid);
        let command = processes::command_line(self.id.pid).unwrap_or_default();
        self.script = script(&self.name, &self.program, &command, folder.as_deref(), private);
        // Its own, or one of Windows, says nothing.
        let own = Path::new(&self.program).parent().unwrap_or(Path::new("")).to_string_lossy();
        let windows = admin::windows_dir().to_string_lossy().to_lowercase();
        let says = |f: &String| !f.eq_ignore_ascii_case(&own) && !f.to_lowercase().starts_with(&windows);
        self.folder = folder.filter(|f| says(f) && !private.is_in(f)).unwrap_or_default();
    }

    fn has(&self, text: &str) -> bool {
        let all = [&self.name, &self.program, &self.script, &self.folder];
        all.into_iter().chain(&self.services).any(|t| t.to_lowercase().contains(text))
    }
}

/// What a program that runs scripts was told to run, or empty.
fn script(name: &str, program: &str, command: &str, folder: Option<&str>, private: &Private) -> String {
    let Some(Run::Script { title, path, .. }) = scripts::run(name, program, command) else { return String::new() };
    let is_whole = drive_of(&path).is_some() || path.starts_with('\\');
    // One that is written without its folder may be anywhere, if that is not known.
    let is_somewhere = !is_whole && folder.is_none_or(|f| private.is_in(f));
    if private.is_in(command) || is_somewhere && !private.0.is_empty() { String::new() } else { title }
}

/// Who uses a file or folder, and which files in it.
struct Users {
    path: String,
    of: HashMap<u32, Vec<String>>,
    /// How many files were looked at, if that took too long.
    stopped: Option<usize>,
}

impl Users {
    fn find(path: String) -> Result<Self, String> {
        let start = Instant::now();
        let (mut of, mut stopped) = (HashMap::<u32, Vec<String>>::new(), None);
        processes::find_users(
            &path,
            |pid, file| of.entry(pid).or_default().push(file.to_string()),
            |looked| {
                let go_on = start.elapsed() < PATIENCE;
                if !go_on {
                    stopped = Some(looked);
                }
                go_on
            },
        )
        .map_err(|e| format!("Windows does not tell who uses {path}: {e}"))?;
        Ok(Self { path, of, stopped })
    }

    fn describe(&self, found: usize) -> String {
        let path = &self.path;
        let mut out = match found {
            0 => format!("Nothing that runs has {path} open."),
            1 => format!("1 process has {path} open, or something in it."),
            n => format!("{n} processes have {path} open, or something in it."),
        };
        if let Some(looked) = self.stopped {
            out += &format!(
                " Stopped after {} seconds and {looked} files, so there may be more: give a folder further down.",
                PATIENCE.as_secs()
            );
        } else if found == 0 {
            let is_read_only = fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().readonly());
            out += match is_read_only {
                true => " The file is marked read-only, which keeps it from being deleted or changed.",
                false => {
                    " If it still cannot be changed, that is for another reason, such as missing rights, or \
                          something that used it only for a moment."
                }
            };
        }
        out + "\n"
    }
}

fn running(arguments: &Value, private: &Private) -> Result<String, String> {
    let limit = items_argument(arguments)? as usize;
    let name = text_argument(arguments, "name");
    let port = match arguments.get("port") {
        None | Some(Value::Null) => None,
        Some(v) => Some(whole_number(v, u16::MAX as u64).ok_or("port must be a whole number from 1 to 65535")? as u16),
    };
    let sort: fn(&Row) -> f64 = match arguments.get("sort").and_then(Value::as_str) {
        None | Some("cpu") => |r| r.cpu,
        Some("memory") => |r| r.memory as f64,
        Some("io") => |r| r.io,
        Some(_) => return Err("sort must be cpu, memory or io".into()),
    };
    let path = path_argument(arguments, "path").map(|p| private.real(&p)).transpose()?;

    let failed = |e: io::Error| format!("Windows does not tell what runs: {e}");
    let mut sampler = Sampler::default();
    let before: HashMap<Id, (u64, u64)> =
        sampler.processes().map_err(failed)?.iter().map(|p| (p.id, (p.cpu, p.transferred))).collect();
    let start = Instant::now();
    let users = path.map(Users::find).transpose()?;
    std::thread::sleep(MEASURE.saturating_sub(start.elapsed()));
    let now = sampler.processes().map_err(failed)?;
    let seconds = start.elapsed().as_secs_f64();
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;

    let listening = processes::listening();
    let on_port: Option<HashSet<u32>> = port.map(|port| {
        let of = |ports: &HashSet<(u16, u32)>| ports.iter().filter(|p| p.0 == port).map(|p| p.1).collect();
        // Who waits there, rather than who is connected to it.
        let waiting: HashSet<u32> = of(&listening);
        if waiting.is_empty() { of(&processes::ports()) } else { waiting }
    });
    let mut services = processes::services();
    let mut devices = Devices::read();
    let mut idle = 0.0;
    let mut rows = Vec::new();
    for p in &now {
        let (cpu, transferred) = before.get(&p.id).copied().unwrap_or_default();
        let cpu = p.cpu.saturating_sub(cpu) as f64 / 1e5 / seconds / cores;
        if p.id.pid == IDLE {
            idle = cpu;
            continue;
        }
        let mut row = Row::new(p, private, &mut devices);
        (row.cpu, row.io) = (cpu.min(100.0), p.transferred.saturating_sub(transferred) as f64 / seconds);
        if !row.is_private {
            row.services = services.remove(&p.id.pid).unwrap_or_default();
        }
        rows.push(row);
    }
    // What started each, as long as it still runs: its number may be another's by now.
    let all: HashMap<u32, (i64, String)> = rows.iter().map(|r| (r.id.pid, (r.id.started, r.name.clone()))).collect();
    let is_every = users.is_none() && port.is_none() && name.is_none();
    if let Some(users) = &users {
        rows.retain(|r| users.of.contains_key(&r.id.pid));
    }
    if let Some(on_port) = &on_port {
        rows.retain(|r| on_port.contains(&r.id.pid));
    }
    if let Some(name) = &name {
        rows.iter_mut().for_each(|r| r.look_inside(private));
        rows.retain(|r| r.has(name));
    }
    rows.sort_by(|a, b| sort(b).total_cmp(&sort(a)).then_with(|| a.id.cmp(&b.id)));

    let mut out = format!("CPU {:.0}% busy", (100.0 - idle).clamp(0.0, 100.0));
    if let Some(memory) = Memory::now() {
        out += &format!(", {} of {} RAM in use", human(memory.used), human(memory.total));
    }
    out += ".\n";
    if is_every {
        return Ok(out + &by_program(rows, sort, limit, &listening));
    }
    match (&users, port) {
        (Some(users), _) => out += &users.describe(rows.len()),
        (None, Some(port)) if rows.is_empty() => out += &format!("Nothing uses port {port}.\n"),
        (None, None) if rows.is_empty() => out += "No process matches.\n",
        _ => {}
    }
    if rows.is_empty() {
        return Ok(out);
    }
    if rows.len() > limit {
        out += &format!("{} processes; the first {limit} are listed.\n", rows.len());
        rows.truncate(limit);
    }
    out += "pid | name | CPU, of the whole computer | memory that ending it frees | read and written, by any means | \
            running since\n";
    for mut row in rows {
        if name.is_none() {
            row.look_inside(private);
        }
        out += &describe(&row, &all, &listening, users.as_ref());
    }
    Ok(out)
}

fn describe(
    row: &Row,
    all: &HashMap<u32, (i64, String)>,
    listening: &HashSet<(u16, u32)>,
    users: Option<&Users>,
) -> String {
    let unix = row.id.started / 10_000_000 - 11_644_473_600;
    let since = u32::try_from(unix).ok().and_then(local_time).map_or("-".to_string(), |t| {
        format!("{:04}-{:02}-{:02} {:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute)
    });
    let pid = row.id.pid;
    let (memory, io) = (human(row.memory), human(row.io as u64));
    let mut out = format!("{pid} | {} | {:.1}% | {memory} | {io}/s | {since}\n", row.name, row.cpu);
    let mut line = |what: &str, text: &str| {
        if !text.is_empty() {
            out += &format!("  {what}: {text}\n");
        }
    };
    line("program", &row.program);
    line("script", &row.script);
    line("works in", &row.folder);
    line("services", &row.services.join(", "));
    line("listens on", &ports_of(&[pid], listening));
    if let Some((_, name)) = all.get(&row.parent).filter(|p| p.0 <= row.id.started && row.parent != pid) {
        line("started by", &format!("{name} (pid {})", row.parent));
    }
    if let Some(files) = users.and_then(|u| u.of.get(&pid)) {
        let mut files: Vec<&str> = files.iter().map(String::as_str).collect();
        files.sort();
        files.dedup();
        line("has open", &some_of(&files));
    }
    out
}

/// The first few.
fn some_of<T: ToString>(all: &[T]) -> String {
    let mut out = all.iter().take(MOST_NAMED).map(T::to_string).collect::<Vec<_>>().join(", ");
    if all.len() > MOST_NAMED {
        out += &format!(" and {} more", all.len() - MOST_NAMED);
    }
    out
}

fn ports_of(pids: &[u32], listening: &HashSet<(u16, u32)>) -> String {
    let mut ports: Vec<u16> = listening.iter().filter(|p| pids.contains(&p.1)).map(|p| p.0).collect();
    ports.sort();
    ports.dedup();
    some_of(&ports)
}

/// The processes of each program together.
fn by_program(rows: Vec<Row>, sort: fn(&Row) -> f64, limit: usize, listening: &HashSet<(u16, u32)>) -> String {
    let mut groups: HashMap<String, (Row, Vec<u32>)> = HashMap::new();
    let count = rows.len();
    for row in rows {
        let key = if row.program.is_empty() { &row.name } else { &row.program }.to_lowercase();
        let pid = row.id.pid;
        match groups.get_mut(&key) {
            Some((sum, pids)) => {
                (sum.cpu, sum.memory, sum.io) = (sum.cpu + row.cpu, sum.memory + row.memory, sum.io + row.io);
                pids.push(pid);
            }
            None => _ = groups.insert(key, (row, vec![pid])),
        }
    }
    let programs = groups.len();
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_by(|a, b| sort(&b.0).total_cmp(&sort(&a.0)).then_with(|| a.0.name.cmp(&b.0.name)));
    let mut out = format!("{count} processes of {programs} programs");
    if programs > limit {
        out += &format!("; the first {limit} programs are listed");
    }
    out += ". Give a name to see each process of a program, with its script, folder and ports.\nname | processes | CPU, \
            of the whole computer | memory that ending it frees | read and written, by any means | listens on ports\n";
    groups.truncate(limit);
    for (row, pids) in &groups {
        let which = if let [pid] = pids[..] { format!("pid {pid}") } else { pids.len().to_string() };
        let (memory, io, ports) = (human(row.memory), human(row.io as u64), ports_of(pids, listening));
        let ports = if ports.is_empty() { "-" } else { &ports };
        // Two of one name are told apart by where they are.
        let is_only = groups.iter().filter(|g| g.0.name.eq_ignore_ascii_case(&row.name)).count() == 1;
        let name = if is_only || row.program.is_empty() { &row.name } else { &row.program };
        out += &format!("{name} | {which} | {:.1}% | {memory} | {io}/s | {ports}\n", row.cpu);
    }
    out
}

// ---- what starts by itself

fn starting(arguments: &Value, private: &Private) -> Result<String, String> {
    let limit = items_argument(arguments)? as usize;
    let name = text_argument(arguments, "name");
    let with_windows = arguments.get("include_windows").and_then(Value::as_bool).unwrap_or(false);
    let entries = startup::list(&mut Files::default());
    // The next call may be hours away.
    unsafe { CoUninitialize() };
    Ok(list_starting(entries, name.as_deref(), with_windows, limit, private))
}

fn list_starting(
    mut entries: Vec<Entry>,
    name: Option<&str>,
    with_windows: bool,
    limit: usize,
    private: &Private,
) -> String {
    let all = entries.len();
    entries.retain(|e| ![&e.command, &e.program, &e.place].iter().any(|t| private.is_in(t)));
    let left_out = all - entries.len();
    let before = entries.len();
    entries.retain(|e| with_windows || !e.part_of_windows);
    let of_windows = before - entries.len();
    if let Some(name) = name {
        entries.retain(|e| [&e.name, &e.program].iter().any(|t| t.to_lowercase().contains(name)));
    }
    entries.sort_by_cached_key(|e| (e.kind, !e.on, e.name.to_lowercase()));
    let mut out = match entries.len() {
        0 => "Nothing that starts by itself matches.".to_string(),
        n => {
            format!("{n} start by themselves, {} of them turned off.", entries.iter().filter(|e| !e.on).count())
        }
    };
    if of_windows > 0 {
        out += &format!(" {of_windows} parts of Windows are not listed.");
    }
    if left_out > 0 {
        out += &format!(" {left_out} on drives that are left out, as set in issai's options.");
    }
    if !admin::is_elevated() {
        out += " Scheduled tasks that only administrators may see are missing.";
    }
    out += "\n";
    for group in entries.chunk_by(|a, b| a.kind == b.kind) {
        out += &format!("\n{} ({}):\n", group[0].kind.title(), group.len());
        for e in group.iter().take(limit) {
            let file = e.program.rsplit('\\').next().unwrap_or_default();
            let script = script(file, &e.program, &e.command, None, private);
            let mut notes = Vec::new();
            if !e.on {
                notes.push("turned off".to_string());
            }
            if !e.everyone {
                notes.push("only for this user".into());
            }
            if e.missing {
                notes.push("its file is gone".into());
            }
            if !script.is_empty() {
                notes.push(format!("runs {script}"));
            }
            let notes = if notes.is_empty() { String::new() } else { format!(" ({})", notes.join(", ")) };
            let program = if e.program.is_empty() { "-" } else { &e.program };
            out += &format!("- {}{notes} | {program}\n", e.name);
        }
        if group.len() > limit {
            out += &format!("- {} more\n", group.len() - limit);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn private(letters: &str) -> Private {
        Private(letters.chars().collect())
    }

    fn ask(arguments: &str) -> Result<String, String> {
        running(&Value::parse(arguments).unwrap(), &Private::default())
    }

    fn quoted(path: &Path) -> String {
        path.to_str().unwrap().replace('\\', r"\\")
    }

    #[test]
    fn knows_what_is_private() {
        let k = private("K");
        for text in [r"K:\x", r"k:/x", r#""K:\a b.exe" /x"#, r"--root=K:\", r"\\?\K:\x", "K:"] {
            assert!(k.is_in(text), "{text}");
        }
        for text in [r"C:\k\x", "https://x", "disk:1", ""] {
            assert!(!k.is_in(text), "{text}");
        }
        assert!(k.real(r"k:\x").unwrap_err().contains("K: is left out"));
        assert!(k.real(r"\\?\K:\x").is_err() && k.real("Cargo.toml").is_err());
        let dir = std::env::temp_dir();
        let odd = dir.join("..").join(dir.file_name().unwrap());
        assert_eq!(k.real(odd.to_str().unwrap()), k.real(dir.to_str().unwrap()));
        assert!(!k.real(dir.to_str().unwrap()).unwrap().starts_with(r"\\?\"));
    }

    #[test]
    fn links_are_followed() {
        let dir = std::env::temp_dir().join(format!("issai-private-{}", std::process::id()));
        let there = dir.join("there");
        fs::create_dir_all(&there).unwrap();
        let real = fs::canonicalize(&there).unwrap().to_string_lossy()[4..].to_string();
        let link = dir.join("link");
        let made = Command::new("cmd.exe").args(["/c", "mklink", "/J"]).args([&link, &there]).output().unwrap();
        assert!(made.status.success(), "{made:?}");
        assert_eq!(private("?").real(link.to_str().unwrap()), Ok(real));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tells_only_the_name_of_a_script() {
        let tell = |command: &str, folder: Option<&str>, letters: &str| {
            script("node.exe", r"C:\n\node.exe", command, folder, &private(letters))
        };
        let command = r"node.exe C:\work\send.js --password hunter2";
        assert_eq!(tell(command, None, "K"), "send.js");
        assert_eq!(tell(r"node.exe send.js --to K:\x", Some(r"C:\work"), "K"), "");
        assert_eq!(tell("node.exe send.js", Some(r"K:\work"), "K"), "");
        assert_eq!(tell("node.exe send.js", None, "K"), "");
        assert_eq!(tell("node.exe send.js", None, ""), "send.js");
        assert_eq!(tell("node.exe -e hunter2", None, ""), "");
    }

    #[test]
    fn a_program_on_a_private_drive_has_no_name() {
        let mut sampler = Sampler::default();
        let me = std::process::id();
        let own = sampler.processes().unwrap().into_iter().find(|p| p.id.pid == me).unwrap();
        let mut devices = Devices::read();
        let letter = processes::image(me, &mut devices).unwrap().chars().next().unwrap();
        let mut row = Row::new(&own, &private(&letter.to_string()), &mut devices);
        row.look_inside(&private(&letter.to_string()));
        assert_eq!((row.name.as_str(), row.program.as_str()), (LEFT_OUT, ""));
        assert!(row.folder.is_empty() && row.script.is_empty() && !row.has("issai"));
        let mut row = Row::new(&own, &Private::default(), &mut devices);
        row.look_inside(&Private::default());
        assert!(row.has("issai"));
    }

    #[test]
    fn tells_who_uses_files_and_ports() {
        let dir = std::env::temp_dir().join(format!("issai-running-{}", std::process::id()));
        let inner = dir.join("some folder");
        fs::create_dir_all(&inner).unwrap();
        let me = std::process::id();
        let file = dir.join("held.txt");
        let held = fs::File::create(&file).unwrap();
        use std::os::windows::fs::OpenOptionsExt;
        let locked = fs::OpenOptions::new().read(true).share_mode(1 | 2).open(&file).unwrap();
        let text = ask(&format!(r#"{{"path":"{}"}}"#, quoted(&dir))).unwrap();
        assert!(text.contains(&format!("\n{me} | ")) && text.contains(r"\held.txt"), "{text}");
        drop((held, locked));
        let text = ask(&format!(r#"{{"path":"{}"}}"#, quoted(&file))).unwrap();
        assert!(text.contains("Nothing that runs has"), "{text}");
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions.clone()).unwrap();
        let text = ask(&format!(r#"{{"path":"{}"}}"#, quoted(&file))).unwrap();
        assert!(text.contains("read-only"), "{text}");
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&file, permissions).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let text = ask(&format!(r#"{{"port":{port}}}"#)).unwrap();
        assert!(text.contains(&format!("\n{me} | ")) && text.contains("  listens on: "), "{text}");

        // Found by the folder it works in, with what started it.
        let mut child = Command::new("cmd.exe")
            .args(["/k", "rem hunter2"])
            .current_dir(&inner)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let line = format!("\n{} | cmd.exe | ", child.id());
        let mut text = String::new();
        for _ in 0..5 {
            text = ask(r#"{"name":"Some Folder","limit":200}"#).unwrap();
            if text.contains(&line) {
                break;
            }
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(text.contains(&line) && text.contains(&format!("(pid {me})")), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn puts_programs_together() {
        let text = ask(r#"{"sort":"memory","limit":3}"#).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("CPU ") && lines[0].contains(" RAM in use."), "{text}");
        assert_eq!(lines.len(), 6, "{text}");
        for wrong in [r#"{"sort":"size"}"#, r#"{"port":0}"#, r#"{"port":70000}"#, r#"{"limit":0}"#, r#"{"path":"x"}"#] {
            assert!(ask(wrong).is_err(), "{wrong}");
        }
        assert!(ask(r#"{"path":"C:\\no such thing"}"#).unwrap_err().contains("does not exist"));
        assert!(ask(r#"{"name":"no such thing at all"}"#).unwrap().contains("No process matches."));
    }

    #[test]
    fn lists_what_starts_by_itself() {
        let all = std::thread::spawn(|| startup::list(&mut Files::default())).join().unwrap();
        let system = admin::system_letter().to_string();
        let text = list_starting(all.clone(), None, true, 200, &Private::default());
        assert!(text.contains("\nService (") && text.contains(":\\"), "{text}");
        let text = list_starting(all.clone(), None, true, 200, &private(&system));
        assert!(!text.contains(&format!("{system}:\\")) && text.contains("left out"), "{text}");
        let text = list_starting(all, Some("no such thing at all"), false, 5, &Private::default());
        assert!(text.starts_with("Nothing that starts by itself matches.") && !text.contains("- "), "{text}");
    }
}
