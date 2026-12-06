use std::io::{self, BufRead, Write};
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
use crate::gui::text::full_path;
use crate::index::ROOT_RECORD;
use crate::pipe::{Client, Fixed, PIPE, Server};
use crate::policy::{Mode, Settings};
use crate::query::{HELP, Query};
use crate::results::{Results, Row, Sort};
use crate::search::{View, search};
use crate::service::Program;
use crate::state::Shared;
use crate::state::State;
use crate::volume::{self, Kind};
use crate::{admin, appdata, mcp, scan, selftest, service, verify, walk};

const VERSION: &str = concat!("issai ", env!("CARGO_PKG_VERSION"));
const USAGE: &str = "\
issai volumes                    list drives and how they would be indexed
issai scan   [C: H: ...]         scan NTFS volumes and report timings (needs admin)
       --verify C:\\some\\dir      also compare the index with a directory walk
issai bench  [C: H: ...]         scan, then time a fixed set of searches
issai search [C: H: ...]         scan, then search interactively
issai install                    install or update issai (asks for admin rights)
issai uninstall                  remove issai and its saved indexes (asks for admin rights)
issai find TEXT                  search through the service
issai syntax                     how to write searches
issai version
issai status                     what the service has indexed
issai space  [FOLDER]            what takes room: drives, or the biggest things in a folder
issai mcp                        answer searches from Claude (Claude starts this by itself)
issai drive X: MODE              set how a drive is indexed (needs admin):
                                   auto, save, ram (never saved) or skip (not indexed)

issai run    [C: H: ...]         like the service, but in this terminal (needs admin)
issai selftest                   check live updates and saved indexes on the Windows drive (needs admin)

bench and search accept --walk DIR to index one folder without admin rights.
A drive's names are never saved on another drive. With auto, internal unencrypted drives keep
their index on themselves ($issai, or ProgramData on the Windows drive); all others stay in RAM.
selftest works in a temporary folder and cleans up. Other commands write nothing.";

const SHOWN: usize = 10;
const FIND_ROWS: u32 = 50;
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
    match command.as_str() {
        "volumes" => return volumes(),
        "selftest" => return selftest::run(),
        "service" => return service::run(),
        "install" => return as_admin(&args, install),
        "uninstall" => return uninstall(&args),
        "mcp" => {
            let pipe = match &args[1..] {
                [flag, pipe] if flag == "--pipe" => Some(pipe.as_str()),
                _ => None,
            };
            return done(mcp::run(pipe));
        }
        "version" | "--version" | "-V" => {
            println!("{VERSION}");
            return ExitCode::SUCCESS;
        }
        "help" | "--help" | "-h" | "/?" => {
            println!("{VERSION}\n\n{USAGE}");
            return ExitCode::SUCCESS;
        }
        "syntax" => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        "serve" => return done(serve(&args[1..])),
        "find" => return done(find(&args[1..].join(" "))),
        "drive" => return done(set_drive(&args[1..])),
        "status" => return done(Client::connect(PIPE).and_then(|mut c| c.status()).map(|s| print!("{s}"))),
        "space" => return done(space(&args[1..])),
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

fn install() -> io::Result<()> {
    let program = std::env::current_exe()?;
    let window = program.with_file_name("issai-gui.exe");
    let window = window.exists().then_some(Program::File(window));
    for problem in service::install(&Program::File(program), window.as_ref())? {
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
            mcp::connect(false);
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
    keep_open();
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

fn find(text: &str) -> io::Result<()> {
    let mut client = Client::connect(PIPE)?;
    let found = client.search(text)?;
    for row in client.rows(0, FIND_ROWS)? {
        print_row(&row);
    }
    if let Some(problem) = &found.problem {
        println!("{problem}");
    }
    println!("{} results in {:.1} ms", found.count, found.seconds * 1e3);
    Ok(())
}

/// Prints what takes room. `--pipe NAME` talks to a test server.
fn space(args: &[String]) -> io::Result<()> {
    use crate::space::{Measure, human};
    let (pipe, rest) = match args {
        [flag, pipe, rest @ ..] if flag == "--pipe" => (pipe.as_str(), rest),
        _ => (PIPE, args),
    };
    let path = rest.join(" ");
    let mut client = Client::connect(pipe)?;
    let start = Instant::now();
    if path.is_empty() {
        let (drives, indexing) = client.drives()?;
        println!("{:<8} {:>10} {:>10} {:>10} {:>10}", "", "size", "free", "in files", "other");
        for d in drives {
            let used = d.capacity.saturating_sub(d.free);
            let other = used.saturating_sub(d.sum.allocated);
            let row = [d.capacity, d.free, d.sum.allocated, other].map(human);
            println!("{:<8} {:>10} {:>10} {:>10} {:>10}", d.prefix, row[0], row[1], row[2], row[3]);
        }
        if !indexing.is_empty() {
            println!("still being indexed: {indexing}");
        }
        println!("in {:.0} ms", start.elapsed().as_secs_f64() * 1e3);
        return Ok(());
    }
    let listing = client.list(&path, Measure::Allocated, 30)?;
    let took = start.elapsed();
    let s = &listing.sum;
    println!(
        "{}: {} on disk, {} of data, {} files, {} folders",
        listing.path,
        human(s.allocated),
        human(s.size),
        s.files,
        s.folders
    );
    for item in &listing.items {
        let mark = if item.is_dir { "\\" } else { "" };
        println!("{:>10}  {}{mark}", human(item.sum.allocated), String::from_utf8_lossy(&item.name));
    }
    if listing.more > 0 {
        println!("{:>10}  ({} more)", human(listing.rest.allocated), listing.more);
    }
    let start_types = Instant::now();
    let (types, _) = client.types(&path, Measure::Allocated, 8)?;
    let types: Vec<String> = types
        .iter()
        .map(|t| {
            format!(
                "{} {}",
                if t.extension.is_empty() {
                    "(none)".into()
                } else {
                    String::from_utf8_lossy(&t.extension).into_owned()
                },
                human(t.sum.allocated)
            )
        })
        .collect();
    println!("by type: {}", types.join(", "));
    println!(
        "listed in {:.0} ms, types in {:.0} ms",
        took.as_secs_f64() * 1e3,
        start_types.elapsed().as_secs_f64() * 1e3
    );
    Ok(())
}

fn print_row(row: &Row) {
    let path = String::from_utf16_lossy(&full_path(&row.folder, &row.name));
    println!("{:>15}  {path}", row.meta.size);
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
    println!("{} results in {:.1} ms", results.len(), elapsed.as_secs_f64() * 1e3);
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
