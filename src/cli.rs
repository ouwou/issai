mod stream;

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, FILETIME};
use windows_sys::Win32::System::Console::GetConsoleProcessList;
use windows_sys::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

use crate::engine::Engine;
use crate::gui::text::{full_path, local_time};
use crate::index::ROOT_RECORD;
use crate::json::{Value, object};
use crate::pipe::{Client, Fixed, PIPE, Server};
use crate::policy::{Mode, Settings};
use crate::query::Query;
use crate::results::{Results, Row, Sort};
use crate::search::{View, search};
use crate::service::Program;
use crate::state::Shared;
use crate::state::State;
use crate::volume::{self, Kind};
use crate::{admin, appdata, guard, mcp, scan, selftest, service, verify, walk};

const VERSION: &str = concat!("issai ", env!("CARGO_PKG_VERSION"));
const USAGE: &str = "\
issai volumes                    list drives and how they would be indexed
issai scan   [C: H: ...]         scan NTFS volumes and report timings (needs admin)
       --verify C:\\some\\dir      also compare the index with a directory walk
issai bench  [C: H: ...]         scan, then time a fixed set of searches
issai search [C: H: ...]         scan, then search interactively
issai install                    install or update issai (asks for admin rights)
issai uninstall                  remove issai and its saved indexes (asks for admin rights)
issai find   [OPTIONS] TEXT      search through the service (see issai find --help)
issai syntax                     how to write searches
issai version
issai status                     what the service has indexed
issai space  [OPTIONS] [FOLDER]  what takes room: drives, or the biggest things in a folder
                                   (see issai space --help)
issai changes [OPTIONS] [FOLDER] what grew and what was freed lately
                                   (see issai changes --help)
issai mcp                        answer searches from Claude (Claude starts this by itself)
issai hook                       tell Claude Code which searches would take too long (Claude Code
                                   starts this by itself, if the options say so)
issai drive X: MODE              set how a drive is indexed (needs admin):
                                   auto, save, ram (never saved) or skip (not indexed)

issai run    [C: H: ...]         like the service, but in this terminal (needs admin)
issai selftest                   check live updates and saved indexes on the Windows drive (needs admin)

bench and search accept --walk DIR to index one folder without admin rights.
A drive's names are never saved on another drive. With auto, internal unencrypted drives keep
their index on themselves ($issai, or ProgramData on the Windows drive); all others stay in RAM.
selftest works in a temporary folder and cleans up. Other commands write nothing.";

const SHOWN: usize = 10;
/// Shown by `find` unless asked for more.
const FIND_ROWS: u64 = 50;
/// Most rows the service sends in one reply.
const PAGE: u64 = 2000;
const FIND_USAGE: &str = "\
issai find [OPTIONS] TEXT        search through the service

  -n, --limit N      show the first N results (50 unless given)
  -a, --all          show every result
  -s, --sort KEY     name, size, modified or path (name unless given)
  -d, --desc         largest, newest or last first
      --json         one JSON object: count, and each result's path, size and date modified
      --serve        answer one search after another, for other programs
  -h, --help         this help
      --             what follows is search text, even if it starts with -

Each line is the size in bytes (- for folders), the date modified in local time, and the path;
folders end in \\. Without TEXT, everything matches: issai find --sort size --desc lists the
biggest files on the computer. For how to write searches, see issai syntax.";
const BENCH_RUNS: usize = 25;
const BENCH_QUERIES: [&str; 19] = [
    "e",
    "js",
    "png",
    "index",
    "readme.md",
    "report 2024",
    "microsoft",
    "lib .dll",
    "отчет",
    "не",
    "zzqxjv",
    "*.dll",
    "ext:jpg;png",
    "video:",
    "foo|bar",
    "size:>100mb",
    "dm:last7days",
    r"src\main",
    r"path:windows !dll",
];

pub fn run() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else {
        let code = usage_error("");
        keep_open();
        return code;
    };
    let help = args[1..].iter().any(|a| matches!(a.as_str(), "-h" | "--help" | "/?"));
    if help && !["find", "space", "changes"].contains(&command.as_str()) {
        println!("{VERSION}\n\n{USAGE}");
        return ExitCode::SUCCESS;
    }
    match command.as_str() {
        "volumes" => return volumes(),
        "selftest" => return selftest::run(),
        "service" => return service::run(),
        "install" => return install_and_restart(&args),
        "uninstall" => return uninstall(&args),
        "mcp" => {
            let pipe = match &args[1..] {
                [flag, pipe] if flag == "--pipe" => Some(pipe.as_str()),
                _ => None,
            };
            return done(mcp::run(pipe));
        }
        "hook" => return done(guard::run()),
        "version" | "--version" | "-V" => {
            println!("{VERSION}");
            return ExitCode::SUCCESS;
        }
        "help" | "--help" | "-h" | "/?" => {
            println!("{VERSION}\n\n{USAGE}");
            return ExitCode::SUCCESS;
        }
        "syntax" => {
            println!("{}", crate::query::help());
            return ExitCode::SUCCESS;
        }
        "serve" => return done(serve(&args[1..])),
        "find" => return find(&args[1..]),
        "drive" => return done(set_drive(&args[1..])),
        "status" => return done(Client::connect(PIPE).and_then(|mut c| c.status()).map(|s| print!("{s}"))),
        "space" => return space(&args[1..]),
        "changes" => return changes(&args[1..]),
        _ => {}
    }
    if !["scan", "bench", "search", "run"].contains(&command.as_str()) {
        return usage_error(&format!("unknown command: {command}"));
    }
    let options = match Options::parse(&args[1..]) {
        Ok(o) => o,
        Err(e) => return usage_error(&e),
    };
    if command == "run" {
        return live(&options);
    }
    let (indexed, ok) = match &options.walk {
        Some(dir) => (vec![Indexed { prefix: dir.display().to_string(), state: State::new(walk::walk(dir)) }], true),
        None => scan_drives(&options),
    };
    match command.as_str() {
        "bench" => bench(&indexed),
        "search" => interactive(indexed),
        _ => {}
    }
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// Only installs, as asked for by an `install` without administrator rights.
const ELEVATED: &str = "--elevated";

/// Installing closes the window program; whoever asked brings it back, as the user.
fn install_and_restart(args: &[String]) -> ExitCode {
    let inner = args.iter().any(|a| a == ELEVATED);
    let was_running = !inner && service::window_running();
    let mut asked = args.to_vec();
    if !inner {
        asked.push(ELEVATED.into());
    }
    let code = as_admin(&asked, install);
    if code == ExitCode::SUCCESS
        && was_running
        && !service::window_running()
        && let Err(e) = service::start_window(true)
    {
        eprintln!("issai's tray icon and hotkeys did not start again: {e}");
    }
    code
}

fn install() -> io::Result<()> {
    let program = std::env::current_exe()?;
    let beside = |name: &str| Some(program.with_file_name(name)).filter(|p| p.exists()).map(Program::File);
    let (window, library) = (beside("issai-gui.exe"), beside(crate::gui::integrate::arrive::LIBRARY));
    for problem in service::install(&Program::File(program), window.as_ref(), library.as_ref())? {
        println!("{problem}");
    }
    println!("installed and running from {}", service::program_dir()?.display());
    service::wait_until_indexed()
}

/// Takes issai out of Claude as the user, once it is gone: the part with administrator rights
/// must not start programs that the user alone can replace.
fn uninstall(args: &[String]) -> ExitCode {
    let elevated = admin::is_elevated();
    let code = as_admin(args, service::uninstall);
    if code == ExitCode::SUCCESS {
        if elevated {
            println!("if issai was added to Claude Code, remove it there with: claude mcp remove --scope user issai");
        } else {
            mcp::connect(false, false);
            // Again, as the one who gave the rights may be someone else.
            crate::gui::integrate::remove();
        }
    }
    code
}

/// Runs a command that needs administrator rights, asking for them if necessary.
fn as_admin(args: &[String], command: fn() -> io::Result<()>) -> ExitCode {
    if !admin::is_elevated() {
        let result = std::env::current_exe().and_then(|exe| admin::run_elevated(&exe, &args.join(" ")));
        return match result {
            Ok(0) => ExitCode::SUCCESS,
            Ok(_) => ExitCode::FAILURE,
            Err(e) => done(Err(e)),
        };
    }
    let code = done(command());
    // A window of its own closes when done; kept open only so that a problem can be read.
    if code != ExitCode::SUCCESS {
        keep_open();
    }
    code
}

/// Waits, if the console window would otherwise disappear along with this program.
fn keep_open() {
    let mut processes = [0; 2];
    if unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) } == 1 {
        print!("\npress Enter to close ");
        let _ = io::stdout().flush();
        let _ = io::stdin().read_line(&mut String::new());
    }
}

fn done(result: io::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn set_drive(args: &[String]) -> io::Result<()> {
    let parsed = match args {
        [letter, mode] => parse_letter(letter).zip(Mode::parse(mode)),
        _ => None,
    };
    let (letter, mode) = parsed.ok_or_else(|| io::Error::other("usage: issai drive X: auto|save|ram|skip"))?;
    let denied = |e: io::Error| match e.kind() {
        io::ErrorKind::PermissionDenied => io::Error::other("this needs an administrator terminal"),
        _ => e,
    };
    let serial = volume::Volume::open(letter).map_err(denied)?.info.serial;
    let dir = appdata::secure_dir("")?;
    let mut settings = Settings::load(&dir)?;
    settings.set(serial, mode);
    settings.save(&dir)?;
    println!("saved; the service applies this within 30 seconds");
    Ok(())
}

/// For developing the interface: serves one folder, without admin rights, until input ends.
fn serve(args: &[String]) -> io::Result<()> {
    let [pipe, dir] = args else { return Err(io::Error::other("usage: issai serve PIPE FOLDER")) };
    let state = State::new(walk::walk(Path::new(dir)));
    let _server = Server::start(pipe, Fixed(vec![Shared::new(dir.clone(), state)]))?;
    println!("ready");
    let _ = io::copy(&mut io::stdin(), &mut io::sink());
    Ok(())
}

#[derive(Debug, PartialEq)]
struct Find {
    text: String,
    /// `None` for all.
    limit: Option<u64>,
    sort: Sort,
    descending: bool,
    json: bool,
    /// Searches come one by one from standard input.
    serve: bool,
    help: bool,
    /// For a test server.
    pipe: String,
}

impl Default for Find {
    fn default() -> Self {
        Find {
            text: String::new(),
            limit: Some(FIND_ROWS),
            sort: Sort::Name,
            descending: false,
            json: false,
            serve: false,
            help: false,
            pipe: PIPE.into(),
        }
    }
}

fn sort_by_name(name: &str) -> Option<Sort> {
    Some(match name.to_lowercase().as_str() {
        "name" => Sort::Name,
        "size" => Sort::Size,
        "modified" | "date" | "dm" => Sort::Modified,
        "path" => Sort::Path,
        _ => return None,
    })
}

impl Find {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut f = Find::default();
        let mut words: Vec<&str> = Vec::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            // Both --limit 5 and --limit=5.
            let (name, inline) = match arg.split_once('=') {
                Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
                _ => (arg.as_str(), None),
            };
            let mut value = |what: &str| -> Result<String, String> {
                inline.clone().or_else(|| args.next().cloned()).ok_or(format!("{name} needs {what}"))
            };
            match name {
                "--" => {
                    words.extend(args.by_ref().map(String::as_str));
                    break;
                }
                "-h" | "--help" | "/?" => f.help = true,
                "-a" | "--all" => f.limit = None,
                "-d" | "--desc" | "--descending" => f.descending = true,
                "--asc" | "--ascending" => f.descending = false,
                "--json" => f.json = true,
                "--serve" => f.serve = true,
                "--pipe" => f.pipe = value("a name")?,
                "-n" | "--limit" => {
                    let v = value("a number")?;
                    let n = v.parse::<u64>().ok().filter(|&n| n > 0);
                    f.limit = Some(n.ok_or(format!("{name} must be a whole number above 0, not {v} (or use --all)"))?);
                }
                "-s" | "--sort" => {
                    let v = value("name, size, modified or path")?;
                    f.sort = sort_by_name(&v).ok_or(format!("{name} must be name, size, modified or path, not {v}"))?;
                }
                _ if arg.starts_with('-') && arg.len() > 1 => {
                    return Err(format!(
                        "unknown option {arg}; to search for text that starts with -, put -- before it"
                    ));
                }
                _ => words.push(arg),
            }
        }
        f.text = words.join(" ");
        Ok(f)
    }
}

fn find(args: &[String]) -> ExitCode {
    let f = match Find::parse(args) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}\n\n{FIND_USAGE}");
            return ExitCode::from(2);
        }
    };
    if f.help {
        println!("{FIND_USAGE}\n\n{}", stream::HELP);
        return ExitCode::SUCCESS;
    }
    if f.serve {
        let served = stream::serve(&f.pipe, BufReader::new(io::stdin()), io::stdout().lock());
        // Whoever asked may have ended.
        return done(served.or_else(|e| if e.kind() == io::ErrorKind::BrokenPipe { Ok(()) } else { Err(e) }));
    }
    let out = io::stdout().lock();
    let mut out = io::BufWriter::new(out);
    match search_and_print(&f, &mut out).and_then(|ok| out.flush().map(|_| ok)) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        // As when piped into something that stops reading, such as head.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            drop(out);
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// What a search finds, with all the rows that are wanted.
fn fetch(client: &mut Client, f: &Find) -> io::Result<(crate::pipe::Found, Vec<Row>)> {
    let found = client.search_sorted(&f.text, f.sort, f.descending, &[])?;
    let wanted = f.limit.map_or(found.count, |l| l.min(found.count));
    let mut rows = Vec::new();
    while (rows.len() as u64) < wanted {
        let page = client.rows(rows.len() as u64, (wanted - rows.len() as u64).min(PAGE) as u32)?;
        if page.is_empty() {
            break;
        }
        rows.extend(page);
    }
    Ok((found, rows))
}

/// Whether the search was understood.
fn search_and_print(f: &Find, out: &mut impl Write) -> io::Result<bool> {
    let mut client = Client::connect(&f.pipe)?;
    if f.json {
        let (found, rows) = fetch(&mut client, f)?;
        writeln!(out, "{}", json_report(f, &found, &rows).compact())?;
        return Ok(found.problem.is_none());
    }
    let found = client.search_sorted(&f.text, f.sort, f.descending, &[])?;
    let wanted = f.limit.map_or(found.count, |l| l.min(found.count));
    let mut shown = 0;
    while shown < wanted {
        let page = client.rows(shown, (wanted - shown).min(PAGE) as u32)?;
        if page.is_empty() {
            break;
        }
        shown += page.len() as u64;
        for row in &page {
            writeln!(out, "{}", row_line(row))?;
        }
    }
    if let Some(problem) = &found.problem {
        writeln!(out, "issai did not understand the search: {problem}")?;
    }
    if !found.indexing.is_empty() {
        writeln!(out, "Not searched yet, because they are still being indexed: {}", found.indexing.trim())?;
    }
    let more = (f.limit.is_some() && shown < found.count).then_some(" More with --limit N or --all.");
    writeln!(out, "{}{}", summary(found.count, shown, found.seconds), more.unwrap_or(""))?;
    Ok(found.problem.is_none())
}

/// Such as "Showing 50 of 88,259 results in 38.2 ms".
fn summary(count: u64, shown: u64, seconds: f64) -> String {
    let what = if count == 1 { "result" } else { "results" };
    let ms = seconds * 1e3;
    if shown < count {
        format!("Showing {} of {} {what} in {ms:.1} ms.", grouped(shown), grouped(count))
    } else {
        format!("{} {what} in {ms:.1} ms.", grouped(count))
    }
}

/// With commas between thousands.
pub(crate) fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn row_path(row: &Row) -> String {
    let mut path = String::from_utf16_lossy(&full_path(&row.folder, &row.name));
    if row.meta.is_dir && !path.ends_with('\\') {
        path.push('\\');
    }
    path
}

/// In local time, such as 2026-12-06 14:03:27; None if unknown.
fn modified(unix: u32) -> Option<String> {
    local_time(unix).map(|t| {
        format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
    })
}

fn row_line(row: &Row) -> String {
    let size = if row.meta.is_dir { "-".to_string() } else { row.meta.size.to_string() };
    let date = modified(row.meta.modified).map_or("-".to_string(), |d| d[..16].to_string());
    format!("{size:>15}  {date:<16}  {}", row_path(row))
}

/// Whether a folder is on a private drive. `known` are the drives asked about before.
fn is_private(folder: &[u8], known: &mut Vec<(u8, bool)>) -> bool {
    let &[letter, b':', ..] = folder else { return true };
    if let Some((_, private)) = known.iter().find(|(l, _)| *l == letter) {
        return *private;
    }
    let private = !letter.is_ascii_alphabetic() || volume::is_private(letter as char);
    known.push((letter, private));
    private
}

fn json_report(f: &Find, found: &crate::pipe::Found, rows: &[Row]) -> Value {
    let sort = match f.sort {
        Sort::Name => "name",
        Sort::Size => "size",
        Sort::Modified => "modified",
        Sort::Path => "path",
    };
    let text = |t: &str| if t.is_empty() { Value::Null } else { t.into() };
    let mut drives: Vec<(u8, bool)> = Vec::new();
    let results = rows
        .iter()
        .map(|row| {
            let size = if row.meta.is_dir { Value::Null } else { row.meta.size.into() };
            let date = modified(row.meta.modified).map_or(Value::Null, |d| d.replacen(' ', "T", 1).into());
            let unix = if row.meta.modified == 0 { Value::Null } else { (row.meta.modified as u64).into() };
            object([
                ("path", row_path(row).into()),
                ("folder", row.meta.is_dir.into()),
                ("size", size),
                ("modified", date),
                ("modified_unix", unix),
                ("private", is_private(&row.folder, &mut drives).into()),
            ])
        })
        .collect();
    object([
        ("query", f.text.as_str().into()),
        ("count", found.count.into()),
        ("shown", (rows.len() as u64).into()),
        ("ms", Value::Number(format!("{:.1}", found.seconds * 1e3))),
        ("sort", sort.into()),
        ("descending", f.descending.into()),
        ("problem", text(found.problem.as_deref().unwrap_or(""))),
        ("indexing", text(found.indexing.trim())),
        ("results", Value::Array(results)),
    ])
}

const SPACE_USAGE: &str = "\
issai space [OPTIONS] [FOLDER]   what takes room

Without FOLDER: each drive's size, free space, what its files take, and the rest (such as the
system's own files). With FOLDER: what it holds, biggest first, and which types of files take
the most.

  -n, --limit N      list the N biggest things in the folder (30 unless given)
  -a, --all          list everything in the folder
  -t, --types N      list the N biggest types of files (8 unless given; 0 for none, which is faster)
      --no-types     the same as --types 0
      --data         by the size of the data, rather than what it takes on disk
      --json         one JSON object, with every size in bytes
  -h, --help         this help
      --             what follows is the folder, even if it starts with -

What a file takes on disk is what deleting it frees; it differs from its size for very small,
compressed, sparse and cloud files. Folders end in \\.";

#[derive(Debug, PartialEq)]
struct Space {
    path: String,
    limit: u32,
    types: u32,
    measure: crate::space::Measure,
    json: bool,
    help: bool,
    /// For a test server.
    pipe: String,
}

impl Space {
    fn parse(args: &[String]) -> Result<Self, String> {
        use crate::space::Measure;
        let mut o = Space {
            path: String::new(),
            limit: 30,
            types: 8,
            measure: Measure::Allocated,
            json: false,
            help: false,
            pipe: PIPE.into(),
        };
        let mut words: Vec<&str> = Vec::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let (name, inline) = match arg.split_once('=') {
                Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
                _ => (arg.as_str(), None),
            };
            let mut value = || inline.clone().or_else(|| args.next().cloned()).ok_or(format!("{name} needs a value"));
            let number = |v: String| {
                v.parse::<u32>()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or(format!("{name} must be a whole number above 0, not {v}"))
            };
            match name {
                "--" => {
                    words.extend(args.by_ref().map(String::as_str));
                    break;
                }
                "-h" | "--help" | "/?" => o.help = true,
                "-a" | "--all" => o.limit = crate::pipe::MAX_ITEMS,
                "-n" | "--limit" => o.limit = number(value()?)?.min(crate::pipe::MAX_ITEMS),
                "-t" | "--types" => {
                    let v = value()?;
                    o.types = match v.parse::<u32>() {
                        Ok(n) => n.min(crate::pipe::MAX_ITEMS),
                        Err(_) => return Err(format!("{name} must be a whole number, not {v}")),
                    };
                }
                "--no-types" => o.types = 0,
                "--data" => o.measure = Measure::Size,
                "--json" => o.json = true,
                "--pipe" => o.pipe = value()?,
                _ if arg.starts_with('-') && arg.len() > 1 => {
                    return Err(format!("unknown option {arg}; for a folder that starts with -, put -- before it"));
                }
                _ => words.push(arg),
            }
        }
        o.path = path_of(&words);
        Ok(o)
    }
}

/// A path from the words of a command. Windows takes the end of "C:\\Some folder\\" for a quote that
/// is part of the path, which none ever is.
fn path_of(words: &[&str]) -> String {
    words.join(" ").trim_end_matches('"').to_string()
}

/// Prints what takes room.
fn space(args: &[String]) -> ExitCode {
    let o = match Space::parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\n\n{SPACE_USAGE}");
            return ExitCode::from(2);
        }
    };
    if o.help {
        println!("{SPACE_USAGE}");
        return ExitCode::SUCCESS;
    }
    let mut out = io::BufWriter::new(io::stdout().lock());
    match print_space(&o, &mut out).and_then(|()| out.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            drop(out);
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

const CHANGES_USAGE: &str = "\
issai changes [OPTIONS] [FOLDER]   what grew and what was freed lately

On every drive without FOLDER. Lists the folders and big files that account for most of it, and
when it happened.

  -s, --since WHEN   24h (unless given), 7d, 2w, today, yesterday, 2026-12-10 or all
  -u, --until WHEN   the same, with the whole of a day that is named; until now unless given
  -n, --limit N      go into more detail for a bigger N (20 unless given)
  -h, --help         this help";

/// Prints what changed.
fn changes(args: &[String]) -> ExitCode {
    let (mut since, mut until, mut limit, mut pipe) = ("24h".to_string(), String::new(), 20, PIPE.to_string());
    let wrong = |message: &str| {
        eprintln!("{message}\n\n{CHANGES_USAGE}");
        ExitCode::from(2)
    };
    let mut words: Vec<&str> = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| rest.next().cloned()).unwrap_or_default();
        match name {
            "-h" | "--help" | "/?" => {
                println!("{CHANGES_USAGE}");
                return ExitCode::SUCCESS;
            }
            "-s" | "--since" => since = value(),
            "-u" | "--until" => until = value(),
            "-n" | "--limit" => match value().parse::<u32>() {
                Ok(n) if n > 0 => limit = n,
                _ => return wrong("--limit must be a whole number above 0"),
            },
            "--pipe" => pipe = value(),
            _ if arg.starts_with('-') => return wrong(&format!("unknown option {arg}")),
            _ => words.push(arg),
        }
    }
    let (now, offset) = (crate::history::now(), crate::history::offset());
    let Some(from) = crate::history::start_of(&since, now, offset) else {
        return wrong(&format!("--since must be like 24h, 7d, today or 2026-12-10, not {since}"));
    };
    let Some(to) = crate::history::end_of(&until, now, offset) else {
        return wrong(&format!("--until must be like 2h, 3d, yesterday or 2026-12-10, not {until}"));
    };
    if from >= to {
        return wrong("--until has to be later than --since");
    }
    let path = path_of(&words);
    let report = Client::connect(&pipe).and_then(|mut c| c.history(&path, from, to, limit));
    let written = report.and_then(|r| io::stdout().write_all(r.describe(&path, from, to, now, offset).as_bytes()));
    // Such as when only the first lines were wanted.
    done(written.or_else(|e| if e.kind() == io::ErrorKind::BrokenPipe { Ok(()) } else { Err(e) }))
}

fn sum_json(sum: &crate::space::Sum) -> [(&'static str, Value); 4] {
    [
        ("size", sum.size.into()),
        ("on_disk", sum.allocated.into()),
        ("files", (sum.files as u64).into()),
        ("folders", (sum.folders as u64).into()),
    ]
}

fn with(mut members: Vec<(String, Value)>, more: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    members.extend(more.into_iter().map(|(k, v)| (k.to_string(), v)));
    Value::Object(members)
}

fn print_space(o: &Space, out: &mut impl Write) -> io::Result<()> {
    use crate::space::{Measure, human};
    let mut client = Client::connect(&o.pipe)?;
    let start = Instant::now();
    let by = |sum: &crate::space::Sum| o.measure.of(sum);
    let measure = if o.measure == Measure::Size { "data" } else { "on disk" };
    if o.path.is_empty() {
        let (drives, indexing) = client.drives()?;
        if o.json {
            let drives = drives
                .iter()
                .map(|d| {
                    let used = d.capacity.saturating_sub(d.free);
                    with(
                        vec![("drive".into(), d.prefix.as_str().into())],
                        [
                            ("capacity", d.capacity.into()),
                            ("free", d.free.into()),
                            ("in_files", d.sum.allocated.into()),
                            ("other", used.saturating_sub(d.sum.allocated).into()),
                            ("files", (d.sum.files as u64).into()),
                            ("folders", (d.sum.folders as u64).into()),
                        ],
                    )
                })
                .collect();
            let indexing = if indexing.trim().is_empty() { Value::Null } else { indexing.trim().into() };
            let report = object([("drives", Value::Array(drives)), ("indexing", indexing)]);
            return writeln!(out, "{}", report.compact());
        }
        writeln!(out, "{:<8} {:>10} {:>10} {:>10} {:>10}", "", "size", "free", "in files", "other")?;
        for d in drives {
            let used = d.capacity.saturating_sub(d.free);
            let other = used.saturating_sub(d.sum.allocated);
            let row = [d.capacity, d.free, d.sum.allocated, other].map(human);
            writeln!(out, "{:<8} {:>10} {:>10} {:>10} {:>10}", d.prefix, row[0], row[1], row[2], row[3])?;
        }
        if !indexing.is_empty() {
            writeln!(out, "still being indexed: {indexing}")?;
        }
        return writeln!(out, "in {:.0} ms", start.elapsed().as_secs_f64() * 1e3);
    }
    let listing = client.list(&o.path, o.measure, o.limit)?;
    let took = start.elapsed();
    let start_types = Instant::now();
    // Most of the time taken, so not asked for unless wanted.
    let types = if o.types == 0 { Vec::new() } else { client.types(&o.path, o.measure, o.types)?.0 };
    let types_took = start_types.elapsed();
    let extension = |t: &crate::space::Type| String::from_utf8_lossy(&t.extension).into_owned();
    if o.json {
        let items = listing
            .items
            .iter()
            .map(|item| {
                let modified = modified(item.modified).map_or(Value::Null, |d| d.replacen(' ', "T", 1).into());
                with(
                    vec![
                        ("name".into(), String::from_utf8_lossy(&item.name).into_owned().into()),
                        ("folder".into(), item.is_dir.into()),
                    ],
                    sum_json(&item.sum).into_iter().chain([("modified", modified)]),
                )
            })
            .collect();
        let types = if o.types == 0 {
            Value::Null
        } else {
            Value::Array(
                types.iter().map(|t| with(vec![("extension".into(), extension(t).into())], sum_json(&t.sum))).collect(),
            )
        };
        let report = with(
            vec![("path".into(), listing.path.as_str().into()), ("by".into(), measure.into())],
            sum_json(&listing.sum).into_iter().chain([
                ("items", Value::Array(items)),
                ("more", (listing.more as u64).into()),
                ("more_size", listing.rest.size.into()),
                ("more_on_disk", listing.rest.allocated.into()),
                ("types", types),
            ]),
        );
        return writeln!(out, "{}", report.compact());
    }
    let s = &listing.sum;
    writeln!(
        out,
        "{}: {} on disk, {} of data, {} files, {} folders",
        listing.path,
        human(s.allocated),
        human(s.size),
        grouped(s.files as u64),
        grouped(s.folders as u64)
    )?;
    for item in &listing.items {
        let mark = if item.is_dir { "\\" } else { "" };
        writeln!(out, "{:>10}  {}{mark}", human(by(&item.sum)), String::from_utf8_lossy(&item.name))?;
    }
    if listing.more > 0 {
        let hint = if o.limit < crate::pipe::MAX_ITEMS { "; see them with --limit N or --all" } else { "" };
        writeln!(out, "{:>10}  ({} more{hint})", human(by(&listing.rest)), grouped(listing.more as u64))?;
    }
    let types: Vec<String> = types
        .iter()
        .map(|t| {
            let name = if t.extension.is_empty() { "(none)".into() } else { extension(t) };
            format!("{name} {}", human(by(&t.sum)))
        })
        .collect();
    if o.types == 0 {
        return writeln!(out, "listed in {:.0} ms", took.as_secs_f64() * 1e3);
    }
    writeln!(out, "by type ({measure}): {}", types.join(", "))?;
    writeln!(out, "listed in {:.0} ms, types in {:.0} ms", took.as_secs_f64() * 1e3, types_took.as_secs_f64() * 1e3)
}

fn print_row(row: &Row) {
    println!("{}", row_line(row));
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("{message}\n\n{USAGE}");
    ExitCode::FAILURE
}

#[derive(Default)]
struct Options {
    letters: Vec<char>,
    verify: Vec<PathBuf>,
    walk: Option<PathBuf>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut out = Self::default();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--verify" => {
                    let path = it.next().map(PathBuf::from).filter(|p| path_letter(p).is_some());
                    out.verify.push(path.ok_or(r"--verify needs an absolute path such as C:\Users")?);
                }
                "--walk" => {
                    out.walk = Some(it.next().map(PathBuf::from).ok_or("--walk needs a folder")?);
                }
                _ => out.letters.push(parse_letter(arg).ok_or(format!("not a drive: {arg}"))?),
            }
        }
        Ok(out)
    }
}

fn parse_letter(arg: &str) -> Option<char> {
    let mut chars = arg.chars();
    let letter = chars.next().filter(char::is_ascii_alphabetic)?.to_ascii_uppercase();
    matches!(chars.as_str(), "" | ":" | ":\\").then_some(letter)
}

fn path_letter(p: &Path) -> Option<char> {
    let s = p.to_str()?;
    (s.get(1..3)? == ":\\").then(|| parse_letter(&s[..1]))?
}

fn volumes() -> ExitCode {
    for d in volume::drives() {
        let what = match &d.kind {
            Kind::Ntfs if d.letter == admin::system_letter() => "NTFS, Windows drive".to_string(),
            Kind::Ntfs => match volume::check_internal(&d) {
                Ok(()) => "NTFS, internal".to_string(),
                Err(why) => format!("NTFS, RAM only unless set otherwise: {why}"),
            },
            Kind::Alias(t) => format!("skipped: alias of {t}"),
            Kind::Unsupported(why) => format!("skipped: {why}"),
        };
        println!("{}:  {what}  [{}]", d.letter, d.device);
    }
    ExitCode::SUCCESS
}

struct Indexed {
    /// Drive or folder that entry paths are relative to.
    prefix: String,
    state: State,
}

fn scan_drives(options: &Options) -> (Vec<Indexed>, bool) {
    let mut drives = volume::drives();
    if !options.letters.is_empty() {
        for l in &options.letters {
            if !drives.iter().any(|d| d.letter == *l) {
                eprintln!("{l}: is not mounted");
            }
        }
        drives.retain(|d| options.letters.contains(&d.letter));
    }
    drives.retain(|d| d.kind == Kind::Ntfs);

    let scan_start = SystemTime::now();
    let (start, cpu_before) = (Instant::now(), usage().cpu);
    let finishing = Mutex::new(());
    let results: Vec<_> = std::thread::scope(|s| {
        let threads: Vec<_> = drives
            .iter()
            .map(|d| s.spawn(|| scan::scan(d.letter, d.letter != admin::system_letter(), &finishing)))
            .collect();
        threads.into_iter().map(|t| t.join().expect("scan thread panicked")).collect()
    });
    let (elapsed, after) = (start.elapsed(), usage());

    let mut ok = true;
    let mut out = Vec::new();
    for (d, result) in drives.iter().zip(results) {
        match result {
            Ok(scanned) => {
                let state = State::new(scanned.index);
                report(d, &state, scanned.torn.len());
                for p in options.verify.iter().filter(|p| path_letter(p) == Some(d.letter)) {
                    match verify::verify(&state, p, scan_start) {
                        Ok(r) => r.print(),
                        Err(e) => {
                            ok = false;
                            eprintln!("  verify failed: {e}");
                        }
                    }
                }
                out.push(Indexed { prefix: format!("{}:", d.letter), state });
            }
            Err(e) => {
                ok = false;
                eprintln!("{}: scan failed: {e}", d.letter);
                if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                    eprintln!("   raw volume access needs an administrator terminal");
                }
            }
        }
    }
    let entries: usize = out.iter().map(|x| x.state.base.len()).sum();
    let bytes: usize = out.iter().map(|x| x.state.base.heap_bytes()).sum();
    println!(
        "all drives: {entries} entries in {:.2} s, {:.2} s of CPU; index {:.1} MB ({:.1} bytes per entry)",
        elapsed.as_secs_f64(),
        after.cpu - cpu_before,
        mb(bytes as u64),
        bytes as f64 / entries.max(1) as f64,
    );
    println!(
        "memory: private {:.1} MB after scan (peak {:.1} MB), peak working set {:.1} MB",
        mb(after.private),
        mb(after.peak_private),
        mb(after.peak_working_set),
    );
    (out, ok)
}

fn report(d: &volume::Drive, state: &State, torn: usize) {
    let ix = &state.base;
    let s = &ix.stats;
    let n = ix.len().max(1) as f64;
    let orphans = (0..ix.len() as u32)
        .filter(|&e| !ix.name(e).is_empty() && ix.record_of(e) != ROOT_RECORD)
        .filter(|&e| !ix.entry_of(ix.parent(e)).is_some_and(|p| ix.meta(p).is_dir))
        .count();
    println!("{}: {}", d.letter, if d.is_veracrypt() { "NTFS (VeraCrypt)" } else { "NTFS" });
    println!(
        "  scan:    {:.2} s total, {:.2} s in disk reads ({:.0} MB/s), {:.2} s finishing",
        s.total.as_secs_f64(),
        s.reading.as_secs_f64(),
        mb(s.mft_bytes) / s.reading.as_secs_f64().max(1e-9),
        s.finishing.as_secs_f64(),
    );
    println!("  MFT:     {:.1} MB in {} fragments, {torn} torn records", mb(s.mft_bytes), s.mft_fragments);
    println!(
        "  entries: {} ({} files/dirs, {} dirs, {orphans} without a parent)",
        ix.len(),
        ix.file_count(),
        ix.dir_count(),
    );
    println!(
        "  names:   {} unique, {:.1} MB stored vs {:.1} MB before dedup",
        ix.names.len(),
        mb(ix.names.bytes() as u64),
        mb(s.raw_name_bytes),
    );
    println!("  index:   {:.1} MB, {:.1} bytes per entry", mb(ix.heap_bytes() as u64), ix.heap_bytes() as f64 / n);
}

fn bench(indexed: &[Indexed]) {
    let volumes: Vec<View> = indexed.iter().map(|x| View { prefix: &x.prefix, state: &x.state }).collect();
    let entries: usize = indexed.iter().map(|x| x.state.live_count()).sum();
    let names: usize = indexed.iter().map(|x| x.state.base.names.len()).sum();
    println!("\nsearching {entries} entries, {names} unique names ({BENCH_RUNS} runs each)");
    println!("{:<18}{:>10}{:>10}{:>10}{:>10}", "query", "hits", "first ms", "median", "worst");
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let cpu_before = usage().cpu;
    for text in BENCH_QUERIES {
        let mut times = Vec::new();
        let mut hits = 0;
        for _ in 0..BENCH_RUNS {
            let start = Instant::now();
            let found = search(&volumes, &Query::new(text));
            times.push(start.elapsed());
            hits = found.iter().map(|h| h.len()).sum();
        }
        let first = times[0];
        times.sort_unstable();
        println!(
            "{text:<18}{hits:>10}{:>10.1}{:>10.1}{:>10.1}",
            ms(first),
            ms(times[BENCH_RUNS / 2]),
            ms(times[BENCH_RUNS - 1]),
        );
    }
    let u = usage();
    println!(
        "average CPU per search {:.1} ms; private memory {:.1} MB, working set {:.1} MB",
        (u.cpu - cpu_before) * 1e3 / (BENCH_QUERIES.len() * BENCH_RUNS) as f64,
        mb(u.private),
        mb(u.working_set),
    );
}

fn interactive(indexed: Vec<Indexed>) {
    let volumes: Vec<_> = indexed.into_iter().map(|x| Shared::new(x.prefix, x.state)).collect();
    prompt(|line| show(&volumes, line));
}

/// Runs `each` for every line until it returns false or input ends.
fn prompt(mut each: impl FnMut(&str) -> bool) {
    let mut lines = std::io::stdin().lock().lines();
    loop {
        print!("\nsearch> ");
        let _ = std::io::stdout().flush();
        match lines.next() {
            Some(Ok(line)) if each(&line) => {}
            _ => return,
        }
    }
}

fn show(volumes: &[Arc<Shared>], text: &str) -> bool {
    let start = Instant::now();
    let results = Results::search(volumes.to_vec(), text, Sort::Name, false);
    let elapsed = start.elapsed();
    for row in results.rows(0, SHOWN).unwrap_or_default() {
        print_row(&row);
    }
    if let Some(problem) = results.problem() {
        println!("{problem}");
    }
    let shown = (results.len() as u64).min(SHOWN as u64);
    println!("{}", summary(results.len() as u64, shown, elapsed.as_secs_f64()));
    true
}

fn live(options: &Options) -> ExitCode {
    let only = (!options.letters.is_empty()).then(|| options.letters.clone());
    let started = appdata::secure_dir("").and_then(|dir| Engine::start(Some(&dir), only, |line| println!("{line}")));
    let running = match started {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot start: {e}");
            return ExitCode::FAILURE;
        }
    };
    running.wait_ready();
    println!("type a search, \"status\", or \"quit\"");
    let mut last = (Instant::now(), usage().cpu);
    prompt(|line| {
        match line.trim() {
            "quit" => return false,
            "status" => {
                print!("{}", running.engine.status());
                let u = usage();
                println!(
                    "CPU since last status: {:.2} s over {:.0} s; private memory {:.1} MB, working set {:.1} MB",
                    u.cpu - last.1,
                    last.0.elapsed().as_secs_f64(),
                    mb(u.private),
                    mb(u.working_set),
                );
                last = (Instant::now(), u.cpu);
            }
            text => {
                let volumes: Vec<_> = running.engine.volumes().iter().map(|v| v.shared.clone()).collect();
                show(&volumes, text);
            }
        }
        true
    });
    running.stop(true);
    ExitCode::SUCCESS
}

pub fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1e6
}

pub struct Usage {
    pub cpu: f64,
    pub private: u64,
    peak_private: u64,
    pub working_set: u64,
    peak_working_set: u64,
}

pub fn usage() -> Usage {
    unsafe {
        let process = GetCurrentProcess();
        let mut m: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        K32GetProcessMemoryInfo(process, &mut m as *mut _ as *mut PROCESS_MEMORY_COUNTERS, size_of_val(&m) as u32);
        let mut t: [FILETIME; 4] = std::mem::zeroed();
        let [creation, exit, kernel, user] = &mut t;
        GetProcessTimes(process, creation, exit, kernel, user);
        let secs = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
        Usage {
            cpu: secs(t[2]) + secs(t[3]),
            private: m.PrivateUsage as u64,
            peak_private: m.PeakPagefileUsage as u64,
            working_set: m.WorkingSetSize as u64,
            peak_working_set: m.PeakWorkingSetSize as u64,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Meta;

    fn parse(line: &str) -> Result<Find, String> {
        Find::parse(&line.split_whitespace().map(String::from).collect::<Vec<_>>())
    }

    #[test]
    fn reads_find_options() {
        let f = parse("report 2024 --limit 5 --sort size --desc --json").unwrap();
        assert_eq!(
            (f.text.as_str(), f.limit, f.sort, f.descending, f.json),
            ("report 2024", Some(5), Sort::Size, true, true)
        );
        let f = parse("-n 3 -s modified -d foo").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((f.limit, f.sort, f.text.as_str()), (Some(3), Sort::Modified, "foo"));
        let f = parse("--limit=7 --sort=date x").unwrap();
        assert_eq!((f.limit, f.sort), (Some(7), Sort::Modified));
        assert_eq!(parse("x --all").unwrap().limit, None);
        assert_eq!(parse("x").unwrap().limit, Some(FIND_ROWS));
        assert!(parse("--help").unwrap().help);
        assert!(parse("-h").unwrap().help);
        assert_eq!(parse("-- --help -x").unwrap().text, "--help -x");
        assert!(!parse("-- --help").unwrap().help);
        assert!(parse("x --limit 0").is_err());
        assert!(parse("x --limit").is_err());
        assert!(parse("x --sort colour").is_err());
        assert!(parse("--helper").unwrap_err().contains("--"));
        assert_eq!(parse("").unwrap().text, "");
        assert_eq!(parse("!dll -").unwrap().text, "!dll -");
    }

    #[test]
    fn reads_space_options() {
        let parse = |line: &str| Space::parse(&line.split_whitespace().map(String::from).collect::<Vec<_>>());
        assert!(parse("--help").unwrap().help);
        assert!(parse("C:\\x -h").unwrap().help);
        let o = parse("C:\\Program Files --limit 5 -t 3 --data --json").unwrap();
        assert_eq!((o.path.as_str(), o.limit, o.types, o.json), ("C:\\Program Files", 5, 3, true));
        assert_eq!(o.measure, crate::space::Measure::Size);
        assert_eq!(parse("x --all").unwrap().limit, crate::pipe::MAX_ITEMS);
        assert_eq!(parse("").unwrap(), parse("").unwrap());
        assert_eq!(parse("-- --help").unwrap().path, "--help");
        assert!(parse("--helper").is_err());
        assert!(parse("x --limit 0").is_err());
        assert_eq!(parse("--pipe p").unwrap().pipe, "p");
        assert_eq!(parse("x -t 0").unwrap().types, 0);
        assert_eq!(parse("x --no-types").unwrap().types, 0);
        assert!(parse("x -t many").is_err());
    }

    #[test]
    fn counts_in_plain_english() {
        assert_eq!(summary(1, 1, 0.0062), "1 result in 6.2 ms.");
        assert_eq!(summary(0, 0, 0.001), "0 results in 1.0 ms.");
        assert_eq!(summary(88_259, 50, 0.0382), "Showing 50 of 88,259 results in 38.2 ms.");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1000), "1,000");
        assert_eq!(grouped(1_234_567), "1,234,567");
    }

    #[test]
    fn shows_each_result_with_its_date() {
        let file = Row {
            meta: Meta { modified: 1_700_000_000, size: 1234, allocated: 0, is_dir: false },
            folder: b"C:\\dir".to_vec(),
            name: b"a.txt".to_vec(),
        };
        let folder = Row {
            meta: Meta { modified: 0, size: 0, allocated: 0, is_dir: true },
            folder: b"C:\\".to_vec(),
            name: b"dir".to_vec(),
        };
        let line = row_line(&file);
        assert!(line.trim_start().starts_with("1234  20"), "{line}");
        assert!(line.ends_with("  C:\\dir\\a.txt"), "{line}");
        assert_eq!(row_line(&folder).trim_start(), "-  -                 C:\\dir\\");
        let f = Find::parse(&["x".to_string()]).unwrap();
        let found =
            crate::pipe::Found { count: 2, seconds: 0.001, problem: None, indexing: String::new(), moved: Vec::new() };
        let json = json_report(&f, &found, &[file, folder]).compact();
        let parsed = Value::parse(&json).unwrap();
        assert_eq!(parsed.get("count").and_then(Value::as_u64), Some(2));
        let Some(Value::Array(results)) = parsed.get("results") else { panic!("{json}") };
        assert_eq!(results[0].get("path").and_then(Value::as_str), Some("C:\\dir\\a.txt"));
        assert_eq!(results[0].get("size").and_then(Value::as_u64), Some(1234));
        assert!(results[0].get("modified").and_then(Value::as_str).is_some_and(|d| d.contains('T')));
        assert_eq!(results[1].get("size"), Some(&Value::Null));
        assert_eq!(results[1].get("folder").and_then(Value::as_bool), Some(true));
    }
}
