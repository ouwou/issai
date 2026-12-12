//! Asks the service for files with what was typed in their names, on a thread of its own, and
//! only once there is a pause in typing.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, UNIX_EPOCH};

use super::rank::{Fit, Name, Typed, fit};
use crate::gui::text::{extension, full_path};
use crate::pipe::Client;
use crate::results::{Row, Sort};

/// Fewer letters are in millions of names.
const LEAST: usize = 3;
const PAUSE: Duration = Duration::from_millis(30);
const FIRST: u32 = 40;
const LATEST: u32 = 160;
/// More are never shown.
const MOST: usize = 8;
/// Of one name.
const SAME: usize = 2;
/// What scores less is left out.
const WEAK: f32 = 46.0;

/// Nobody looks for files in there by hand.
const NOISE: [&str; 9] = [
    r"!in:C:\Windows",
    r"!in:C:\ProgramData",
    r"!path:\AppData\",
    r"!path:\node_modules\",
    r"!path:\.git\",
    r"!path:\$Recycle.Bin\",
    r"!path:\target\",
    r"!path:\__pycache__\",
    r"!path:\site-packages\",
];

/// Folders full of what programs and developers' tools put there.
const MACHINE: [&str; 33] = [
    "program files",
    "program files (x86)",
    "steamapps",
    "msys64",
    "cygwin64",
    "mingw64",
    "libraries",
    "library",
    "lib",
    "libs",
    "include",
    "share",
    "vendor",
    "registry",
    "packages",
    "third_party",
    "thirdparty",
    "external",
    "deps",
    "dist",
    "build",
    "out",
    "obj",
    "bin",
    "debug",
    "release",
    "cache",
    "caches",
    "plugins",
    "examples",
    "locale",
    "node_modules",
    "windows.old",
];

pub struct File {
    pub path: Vec<u16>,
    pub folder: String,
    pub name: String,
    pub is_dir: bool,
    pub fit: Fit,
}

enum Ask {
    Find(u64, String),
    Rest,
}

pub struct Files {
    to: Sender<Ask>,
}

impl Files {
    /// `deliver` gets the number of the question and what was found, on another thread.
    pub fn start(pipe: String, deliver: impl Fn(u64, Vec<File>) + Send + 'static) -> Self {
        let (to, from) = channel();
        std::thread::spawn(move || answer(&pipe, &from, deliver));
        Self { to }
    }

    /// Whether there will be an answer.
    pub fn find(&self, id: u64, text: &str) -> bool {
        let enough = text.trim().chars().count() >= LEAST;
        let ask = if enough { Ask::Find(id, text.trim().to_string()) } else { Ask::Rest };
        self.to.send(ask).is_ok() && enough
    }

    /// Lets the service forget the results.
    pub fn rest(&self) {
        let _ = self.to.send(Ask::Rest);
    }
}

fn answer(pipe: &str, from: &Receiver<Ask>, deliver: impl Fn(u64, Vec<File>)) {
    let mut client: Option<Client> = None;
    let mut recent = HashMap::new();
    while let Ok(mut ask) = from.recv() {
        // Only the last of what comes while someone is typing.
        loop {
            match from.recv_timeout(if matches!(ask, Ask::Rest) { Duration::ZERO } else { PAUSE }) {
                Ok(next) => ask = next,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        let Ask::Find(id, text) = ask else {
            client = None;
            recent = HashMap::new();
            continue;
        };
        if client.is_none() {
            client = Client::connect(pipe).ok();
            recent = opened_lately();
        }
        let found = client.as_mut().and_then(|c| find(c, &text, &recent).ok());
        if found.is_none() {
            client = None;
        }
        deliver(id, found.unwrap_or_default());
    }
}

/// Uses the search language when someone else does.
fn is_written_as_search(text: &str) -> bool {
    text.contains([':', '|', '<', '>', '!', '*', '?', '"', '\\'])
}

fn find(client: &mut Client, text: &str, recent: &HashMap<String, u64>) -> io::Result<Vec<File>> {
    let mut rows = Vec::new();
    let searching = is_written_as_search(text);
    let mut ask = |text: &str, sort, descending, count| -> io::Result<()> {
        if client.search_sorted(text, sort, descending, &[])?.count > 0 {
            rows.extend(client.rows(0, count)?);
        }
        Ok(())
    };
    if searching {
        ask(text, Sort::Modified, true, LATEST)?;
    } else {
        let system = format!("{}:", crate::admin::system_letter());
        let noise = NOISE.join(" ").replace("C:", &system);
        // The shortest names come first: those that are just what was typed.
        let start = format!("startwith:{text} {noise}");
        ask(&start, Sort::Name, false, FIRST)?;
        let more = if text.chars().count() > LEAST { format!("{text} {noise}") } else { start };
        ask(&more, Sort::Modified, true, LATEST)?;
    }
    let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_secs();
    Ok(best(rows, text, searching, recent, now))
}

fn best(rows: Vec<Row>, text: &str, searching: bool, recent: &HashMap<String, u64>, now: u64) -> Vec<File> {
    let typed = Typed::new(text);
    let mut out: Vec<File> = Vec::new();
    for row in rows {
        let (folder, name) = (String::from_utf8_lossy(&row.folder), String::from_utf8_lossy(&row.name));
        let found = fit(&typed, &Name::new(&name), &[]);
        let Some(mut fit) = found.or(searching.then(|| Fit { score: 60.0, marks: Vec::new() })) else { continue };
        // The extension is not what makes a name longer.
        let stem = name.rsplit_once('.').map_or(&name[..], |(s, _)| s);
        if fit.score > 80.0 && stem.eq_ignore_ascii_case(text) {
            fit.score = 100.0;
        }
        fit.score += worth(&folder, &name, row.meta.is_dir, row.meta.modified as u64, now);
        if let Some(opened) = recent.get(&name.to_lowercase()) {
            fit.score += 20.0 * 0.5f32.powf(now.saturating_sub(*opened) as f32 / (14.0 * 86_400.0));
        }
        if fit.score < WEAK && !searching {
            continue;
        }
        let path = full_path(&row.folder, &row.name);
        let (folder, name) = (folder.into_owned(), name.into_owned());
        if !out.iter().any(|f| f.path == path) {
            out.push(File { path, folder, name, is_dir: row.meta.is_dir, fit });
        }
    }
    out.sort_by(|a, b| b.fit.score.total_cmp(&a.fit.score));
    // Copies of one file say nothing new.
    let mut seen: HashMap<String, usize> = HashMap::new();
    out.retain(|f| {
        let times = seen.entry(f.name.to_lowercase()).or_default();
        *times += 1;
        *times <= SAME
    });
    out.truncate(MOST);
    out
}

/// What speaks for or against a file, apart from its name.
fn worth(folder: &str, name: &str, is_dir: bool, modified: u64, now: u64) -> f32 {
    let mut out = -24.0;
    let days = now.saturating_sub(modified) as f32 / 86_400.0;
    if modified > 0 {
        out += 8.0 * 0.5f32.powf(days / 10.0);
    }
    // Deep down is rarely something someone made.
    out -= (folder.matches('\\').count().saturating_sub(3) as f32 * 2.0).min(14.0);
    let lower = folder.to_lowercase();
    let mut parts = lower.split('\\').skip(1);
    // Also that of another drive's Windows.
    if parts.clone().next() == Some("windows") {
        out -= 40.0;
    }
    if parts.any(|p| p.starts_with('.') || MACHINE.contains(&p)) {
        out -= 22.0;
    }
    if name.starts_with(['.', '~', '$']) {
        out -= 10.0;
    }
    if is_dir {
        return out + 4.0;
    }
    match extension(name.as_bytes()).as_str() {
        "docx" | "doc" | "pdf" | "xlsx" | "xls" | "pptx" | "ppt" | "odt" | "ods" | "txt" | "md" | "csv" => out + 4.0,
        "png" | "jpg" | "jpeg" | "mp4" | "mov" | "mkv" | "mp3" | "flac" | "wav" | "psd" | "blend" | "zip" => out + 3.0,
        "exe" | "msi" => out + 1.0,
        "lnk" | "dll" | "obj" | "pdb" | "lib" | "tmp" | "log" | "o" | "pyc" | "meta" | "uasset" | "map" => out - 18.0,
        _ => out,
    }
}

/// The names of what was opened lately, as Windows keeps for its own lists, and when.
fn opened_lately() -> HashMap<String, u64> {
    let Some(data) = std::env::var_os("APPDATA") else { return HashMap::new() };
    let files = std::fs::read_dir(Path::new(&data).join(r"Microsoft\Windows\Recent")).into_iter().flatten().flatten();
    let read = |f: std::fs::DirEntry| {
        let name = f.file_name().to_string_lossy().to_lowercase();
        let when = f.metadata().ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some((name.strip_suffix(".lnk")?.to_string(), when.as_secs()))
    };
    files.filter_map(read).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Meta;

    const NOW: u64 = 1_800_000_000;

    fn row(folder: &str, name: &str, days: u64, is_dir: bool) -> Row {
        let meta = Meta { modified: (NOW - days * 86_400) as u32, size: 1, allocated: 1, is_dir };
        Row { meta, folder: folder.into(), name: name.into() }
    }

    fn names(rows: Vec<Row>, text: &str, recent: &[(&str, u64)]) -> Vec<String> {
        let recent = recent.iter().map(|(n, d)| (n.to_string(), NOW - d * 86_400)).collect();
        best(rows, text, false, &recent, NOW).into_iter().map(|f| f.name).collect()
    }

    #[test]
    fn prefers_what_people_made() {
        let rows = || {
            vec![
                row(r"C:\Program Files\App\data\x", "report.dll", 1, false),
                row(r"D:\a\b\c\d\e\f\g", "report_old.txt", 900, false),
                row(r"C:\Users\alex\Documents", "Report.docx", 400, false),
                row(r"C:\Users\alex\Documents", "Report.docx", 400, false),
                row(r"C:\Users\alex\Desktop", "Quarterly report.pdf", 1, false),
                row(r"C:\Users\alex", "Reports", 30, true),
            ]
        };
        let all = names(rows(), "report", &[]);
        assert_eq!(all[0], "Report.docx", "{all:?}");
        assert!(all.len() == 4 && !all.iter().any(|n| n == "report.dll"), "{all:?}");
        let copies = (0..5).map(|i| row(&format!(r"C:\{i}"), "report.txt", 1, false)).collect();
        assert_eq!(names(copies, "report", &[]).len(), SAME);
        // What was opened today is probably meant.
        let all = names(rows(), "repo", &[("quarterly report.pdf", 0)]);
        assert_eq!(all[0], "Quarterly report.pdf", "{all:?}");
    }

    #[test]
    fn knows_searches() {
        assert!(is_written_as_search("*.pdf") && is_written_as_search("size:>1gb"));
        assert!(!is_written_as_search("my report 2026"));
    }
}
