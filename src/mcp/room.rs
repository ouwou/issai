//! Tools that tell Claude what takes room on the drives, and what can usually be cleaned up.
//! Nothing here deletes anything: issai only reads names and sizes.

use std::io;

use super::{Server, expand, hidden_drives, string_property, tool_text, whole_number};
use crate::gui::config::Config;
use crate::history;
use crate::json::{Value, object};
use crate::results::Sort;
use crate::space::{Listing, Measure, Sum, human};

const DEFAULT_ITEMS: u64 = 25;
const MAX_ITEMS: u64 = 200;
/// Places smaller than this are not worth suggesting.
const WORTH_CLEANING: u64 = 50 << 20;
/// Most folders found by a marker file that are added up.
const MAX_MARKED: u32 = 500;
const BIG_FILES: u32 = 10;

pub(super) fn tools() -> Vec<Value> {
    let path = |what: &str| string_property(what);
    let items = |what: &str| {
        object([
            ("type", "integer".into()),
            ("minimum", 1u64.into()),
            ("maximum", MAX_ITEMS.into()),
            ("default", DEFAULT_ITEMS.into()),
            ("description", what.into()),
        ])
    };
    let measure = object([
        ("type", "string".into()),
        ("enum", Value::Array(vec!["on_disk".into(), "size".into()])),
        ("default", "on_disk".into()),
        (
            "description",
            "Rank by room taken on disk, which is what deleting frees, or by the size of the data. They differ \
             for files kept in the cloud, compressed files and tiny files."
                .into(),
        ),
    ]);
    let tool = |name: &str, title: &str, description: &str, properties: Value, required: &[&str]| {
        let schema = object([
            ("type", "object".into()),
            ("properties", properties),
            ("required", Value::Array(required.iter().map(|&r| r.into()).collect())),
            ("additionalProperties", false.into()),
        ]);
        let annotations =
            object([("title", title.into()), ("readOnlyHint", true.into()), ("openWorldHint", false.into())]);
        object([
            ("name", name.into()),
            ("title", title.into()),
            ("description", description.into()),
            ("inputSchema", schema),
            ("annotations", annotations),
        ])
    };
    vec![
        tool(
            "disk_usage",
            "What takes room on disk",
            "Shows what takes room, instantly, from issai's index: no folder is walked or opened. Without a path: every \
             drive with its size, free space and what its files take. With a path: that folder's total, then what \
             is directly in it, biggest first, each folder with everything inside it. Call it again on a big \
             subfolder to go deeper; each call takes milliseconds. To free space, start with cleanup_candidates.",
            object([
                ("path", path(r"A drive or folder, such as C:\ or C:\Users\me\AppData. %USERPROFILE% and ~ work.")),
                ("limit", items("How many items to list.")),
                ("measure", measure.clone()),
            ]),
            &[],
        ),
        tool(
            "disk_changes",
            "What filled or freed the drives lately",
            "Shows what grew and what was deleted over time, which no scan of the drive can tell: the folders and big \
             files that account for most of it, and when it happened, by hour for the last day and by day before \
             that. Answers in milliseconds from records that issai keeps all the time. Use it when a drive is \
             filling up, when room disappeared, to see what an installation, build or download wrote, or to \
             check afterwards what a cleanup freed. To look closer, ask again with the path of a folder it names, \
             or with since and until around the time that stands out. Files of 16 MB and more are known by name; \
             smaller ones count for their folder, and less than 1 MB an hour for a folder further up. A file counts \
             once the program writing it closes it. A file moved to another folder is freed in one and new in the \
             other, but moving a whole folder is not recorded, nor is which program did it.",
            object([
                ("path", path("A drive or folder; leave out for every drive.")),
                (
                    "since",
                    object([
                        ("type", "string".into()),
                        ("default", "24h".into()),
                        (
                            "description",
                            "How far back: 1h, 24h, 7d, 4w, today, yesterday, a date such as 2026-12-10, or all."
                                .into(),
                        ),
                    ]),
                ),
                (
                    "until",
                    object([
                        ("type", "string".into()),
                        (
                            "description",
                            "Only what happened before, such as 2h for two hours ago, or through a day, such as \
                             yesterday or 2026-12-10. Until now if left out."
                                .into(),
                        ),
                    ]),
                ),
                ("limit", items("More goes into more detail.")),
            ]),
            &[],
        ),
        tool(
            "space_by_type",
            "Room taken by each file type",
            "How much room each file extension takes under a folder, or on every drive without a path, biggest \
             first, with how many files of each.",
            object([
                ("path", path("A drive or folder; leave out for every drive.")),
                ("limit", items("How many types to list.")),
                ("measure", measure.clone()),
            ]),
            &[],
        ),
        tool(
            "space_of_matches",
            "Room taken by everything a search finds",
            "Adds up what everything matching an issai search takes, folders with all they hold, and lists the \
             biggest matches. Matches inside another match count once. Uses the same syntax as the search tool, \
             such as: folder: exact:node_modules, or: ext:mp4;mkv, or: C:\\Users\\ *.iso .",
            object([
                ("query", path("The search, in issai's syntax.")),
                ("limit", items("How many matches to list.")),
                ("measure", measure),
            ]),
            &["query"],
        ),
        tool(
            "cleanup_candidates",
            "Places that can usually be cleaned up",
            "Checks the places that commonly waste room and says how big each is and how to clean it safely: \
             Windows Update downloads, temporary files, the Recycle Bin, crash dumps, browser and app caches, \
             package manager caches, build folders, node_modules, virtual disks, the hibernation file and more, \
             with the biggest files too. Takes about a second. It deletes nothing; ask the user before deleting \
             anything, and prefer the cleaning method it gives.",
            object([("drive", path("Only this drive, such as C:. Leave out for every drive."))]),
            &[],
        ),
    ]
}

/// Answers one of these tools, or `None` if `name` is none of them.
pub(super) fn call(server: &mut Server, name: &str, arguments: &Value) -> Option<Value> {
    let hidden = if Config::load().claude_everywhere { Vec::new() } else { hidden_drives() };
    let answer = match name {
        "disk_usage" => disk_usage(server, arguments, &hidden),
        "disk_changes" => changes(server, arguments, &hidden),
        "space_by_type" => by_type(server, arguments, &hidden),
        "space_of_matches" => of_matches(server, arguments, &hidden),
        "cleanup_candidates" => cleanup(server, arguments, &hidden),
        _ => return None,
    };
    Some(match answer {
        Ok(text) => tool_text(text, false),
        Err(e) => tool_text(e, true),
    })
}

fn changes(server: &mut Server, arguments: &Value, hidden: &[char]) -> Result<String, String> {
    let limit = items_argument(arguments)?;
    let since = arguments.get("since").and_then(Value::as_str).unwrap_or("24h");
    let (now, offset) = (history::now(), history::offset());
    let from = history::start_of(since, now, offset)
        .ok_or("since must be like 1h, 24h, 7d, today, yesterday, 2026-12-10 or all")?;
    let until = arguments.get("until").and_then(Value::as_str).unwrap_or("now");
    let to = history::end_of(until, now, offset).ok_or("until must be like 2h, 3d, today, yesterday or 2026-12-10")?;
    if from >= to {
        return Err("until has to be later than since".into());
    }
    let path = path_argument(arguments, "path");
    if let Some(path) = &path {
        allowed(path, hidden)?;
    }
    // Every drive together, unless some are none of Claude's business.
    let places = match path {
        Some(path) => vec![path],
        None if hidden.is_empty() => vec![String::new()],
        None => {
            let drives = server.with_client(|c| c.history("", from, from, 1)).map_err(connection)?.drives;
            let seen = drives.into_iter().map(|(d, _)| d + r"\");
            seen.filter(|p| drive_of(p).is_none_or(|l| !hidden.contains(&l))).collect()
        }
    };
    let mut out = Vec::new();
    for place in places {
        let report = server.with_client(|c| c.history(&place, from, to, limit)).map_err(connection)?;
        out.push(report.describe(&place, from, to, now, offset));
    }
    Ok(out.join("\n"))
}

fn items_argument(arguments: &Value) -> Result<u32, String> {
    match arguments.get("limit") {
        None | Some(Value::Null) => Ok(DEFAULT_ITEMS as u32),
        Some(v) => whole_number(v, MAX_ITEMS)
            .map(|n| n as u32)
            .ok_or(format!("limit must be a whole number from 1 to {MAX_ITEMS}")),
    }
}

fn measure_argument(arguments: &Value) -> Result<Measure, String> {
    match arguments.get("measure").and_then(Value::as_str) {
        None | Some("on_disk") => Ok(Measure::Allocated),
        Some("size") => Ok(Measure::Size),
        Some(_) => Err("measure must be on_disk or size".into()),
    }
}

/// A path as Claude may write it, with variables and ~ filled in and quotes taken off.
fn path_argument(arguments: &Value, key: &str) -> Option<String> {
    let raw = arguments.get(key)?.as_str()?.trim().trim_matches('"').trim();
    (!raw.is_empty()).then(|| expand(raw))
}

fn drive_of(path: &str) -> Option<char> {
    let mut chars = path.chars();
    let letter = chars.next()?.to_ascii_uppercase();
    (letter.is_ascii_alphabetic() && chars.next() == Some(':')).then_some(letter)
}

/// Refuses paths on drives the user chose to keep from Claude.
fn allowed(path: &str, hidden: &[char]) -> Result<(), String> {
    match drive_of(path) {
        Some(d) if hidden.contains(&d) => Err(format!("{d}: is left out, as set in issai's options.")),
        _ => Ok(()),
    }
}

fn connection(e: io::Error) -> String {
    format!("issai could not answer: {e}")
}

fn share(part: u64, whole: u64) -> String {
    match whole {
        0 => "-".into(),
        _ if part > 0 && (part as u128) * 100 < whole as u128 => "<1%".into(),
        _ => format!("{}%", (part as u128 * 100 / whole as u128).min(100)),
    }
}

fn counts(sum: &Sum) -> String {
    let files = if sum.files == 1 { "1 file".to_string() } else { format!("{} files", sum.files) };
    match sum.folders {
        0 => files,
        1 => format!("{files}, 1 folder"),
        n => format!("{files}, {n} folders"),
    }
}

/// When the data is much bigger than what it takes on disk, deleting frees less than it seems.
fn mostly_elsewhere(sum: &Sum) -> Option<String> {
    let missing = sum.size.saturating_sub(sum.allocated);
    (missing >= 100 << 20 && missing > sum.size / 3)
        .then(|| format!("{} of data, much of it in the cloud or compressed, so deleting frees less", human(sum.size)))
}

fn primary(measure: Measure, sum: &Sum) -> String {
    human(measure.of(sum))
}

fn measure_name(measure: Measure) -> &'static str {
    match measure {
        Measure::Allocated => "on disk",
        Measure::Size => "data size",
    }
}

fn child_path(listing: &Listing, name: &[u8], is_dir: bool) -> String {
    let mut path = listing.path.clone();
    if !path.ends_with('\\') {
        path.push('\\');
    }
    path += &String::from_utf8_lossy(name);
    if is_dir {
        path.push('\\');
    }
    path
}

fn disk_usage(server: &mut Server, arguments: &Value, hidden: &[char]) -> Result<String, String> {
    let (limit, measure) = (items_argument(arguments)?, measure_argument(arguments)?);
    let Some(path) = path_argument(arguments, "path") else {
        let (drives, indexing) = server.with_client(|c| c.drives()).map_err(connection)?;
        let mut out = "drive | size | free | taken by files | taken otherwise (system, shadow copies, other users' \
                       hidden files)\n"
            .to_string();
        for d in drives.iter().filter(|d| drive_of(&d.prefix).is_none_or(|l| !hidden.contains(&l))) {
            let used = d.capacity.saturating_sub(d.free);
            out += &format!(
                "{} | {} | {} ({}) | {} | {}\n",
                d.prefix,
                human(d.capacity),
                human(d.free),
                share(d.free, d.capacity),
                human(d.sum.allocated),
                human(used.saturating_sub(d.sum.allocated)),
            );
        }
        if !indexing.is_empty() {
            out += &format!("Still being indexed, so not listed yet: {indexing}\n");
        }
        if !hidden.is_empty() {
            let drives: Vec<String> = hidden.iter().map(|l| format!("{l}:")).collect();
            out += &format!("Left out, as set in issai's options: {}\n", drives.join(" "));
        }
        out += r"Call disk_usage with a path, such as C:\, to see what takes room in it.";
        return Ok(out);
    };
    allowed(&path, hidden)?;
    let listing = server.with_client(|c| c.list(&path, measure, limit)).map_err(connection)?;
    let sum = &listing.sum;
    if listing.items.is_empty() && listing.more == 0 && sum.folders == 0 && sum.files <= 1 {
        let what = if sum.files == 1 { "a file" } else { "an empty folder" };
        return Ok(format!(
            "{} is {what}: {} on disk, {} of data.",
            listing.path,
            human(sum.allocated),
            human(sum.size)
        ));
    }
    let mut out =
        format!("{}: {} on disk, {} of data, {}.", listing.path, human(sum.allocated), human(sum.size), counts(sum));
    if let Some(note) = mostly_elsewhere(sum) {
        out += &format!(" Note: {note}.");
    }
    out += &format!(
        "\nWhat is directly in it, by {}, biggest first; folders end in \\ and include everything in them.\n{} | share | path | contents\n",
        measure_name(measure),
        measure_name(measure)
    );
    let whole = measure.of(sum);
    for item in &listing.items {
        let mut line = format!(
            "{} | {} | {}",
            primary(measure, &item.sum),
            share(measure.of(&item.sum), whole),
            child_path(&listing, &item.name, item.is_dir)
        );
        if item.is_dir {
            line += &format!(" | {}", counts(&item.sum));
        }
        if let Some(note) = mostly_elsewhere(&item.sum) {
            line += &format!(" | {note}");
        }
        out += &line;
        out.push('\n');
    }
    if listing.more > 0 {
        out += &format!(
            "{} | {} | ({} more items) |\n",
            primary(measure, &listing.rest),
            share(measure.of(&listing.rest), whole),
            listing.more
        );
    }
    Ok(out)
}

fn by_type(server: &mut Server, arguments: &Value, hidden: &[char]) -> Result<String, String> {
    let (limit, measure) = (items_argument(arguments)?, measure_argument(arguments)?);
    let path = path_argument(arguments, "path");
    let (types, rest, place) = match &path {
        Some(path) => {
            allowed(path, hidden)?;
            let (types, rest) = server.with_client(|c| c.types(path, measure, limit)).map_err(connection)?;
            (types, rest, path.clone())
        }
        None => {
            // Every drive Claude may see, added up here.
            let (drives, _) = server.with_client(|c| c.drives()).map_err(connection)?;
            let mut all: Vec<crate::space::Type> = Vec::new();
            for d in drives.iter().filter(|d| drive_of(&d.prefix).is_none_or(|l| !hidden.contains(&l))) {
                let (types, rest) =
                    server.with_client(|c| c.types(&d.prefix, measure, crate::pipe::MAX_ITEMS)).map_err(connection)?;
                for t in types.into_iter().chain([crate::space::Type { extension: b"?".to_vec(), sum: rest }]) {
                    match all.iter_mut().find(|a| a.extension == t.extension) {
                        Some(a) => a.sum.add(&t.sum),
                        None => all.push(t),
                    }
                }
            }
            all.retain(|t| t.sum.files > 0);
            all.sort_by(|a, b| measure.of(&b.sum).cmp(&measure.of(&a.sum)).then_with(|| a.extension.cmp(&b.extension)));
            let mut rest = Sum::default();
            for t in all.drain((limit as usize).min(all.len())..) {
                rest.add(&t.sum);
            }
            (all, rest, "every drive".to_string())
        }
    };
    let mut total = rest;
    types.iter().for_each(|t| total.add(&t.sum));
    let mut out = format!(
        "Files by type in {place}: {} on disk, {} of data, {} files. Biggest first, by {}.\ntype | {} | share | files\n",
        human(total.allocated),
        human(total.size),
        total.files,
        measure_name(measure),
        measure_name(measure)
    );
    for t in &types {
        let name = match t.extension.as_slice() {
            b"" => "(no extension)".to_string(),
            b"?" => "(other types)".to_string(),
            e => format!(".{}", String::from_utf8_lossy(e)),
        };
        let whole = measure.of(&total);
        out += &format!(
            "{name} | {} | {} | {}\n",
            primary(measure, &t.sum),
            share(measure.of(&t.sum), whole),
            t.sum.files
        );
    }
    if rest.files > 0 {
        out += &format!(
            "(other types) | {} | {} | {}\n",
            primary(measure, &rest),
            share(measure.of(&rest), measure.of(&total)),
            rest.files
        );
    }
    Ok(out)
}

fn of_matches(server: &mut Server, arguments: &Value, hidden: &[char]) -> Result<String, String> {
    let (limit, measure) = (items_argument(arguments)?, measure_argument(arguments)?);
    let query = arguments.get("query").and_then(Value::as_str).map(str::trim).filter(|q| !q.is_empty());
    let query = super::expand_search(query.ok_or("query is missing")?);
    let query = super::without_drives(&query, hidden);
    let m = server.with_client(|c| c.matches(&query, measure, limit)).map_err(connection)?;
    if let Some(problem) = m.problem {
        return Err(format!("issai did not understand the search: {problem}"));
    }
    if m.count == 0 {
        return Ok("Nothing matches.".into());
    }
    let t = &m.total;
    let mut out = format!(
        "{} matches take {} on disk ({} of data), {}. Folders count with everything in them; matches inside another \
         match count once.\n{} | path | contents\n",
        m.count,
        human(t.allocated),
        human(t.size),
        counts(t),
        measure_name(measure)
    );
    for (path, item) in &m.items {
        let mark = if item.is_dir { "\\" } else { "" };
        let contents = if item.is_dir { counts(&item.sum) } else { String::new() };
        out += &format!("{} | {path}{mark} | {contents}\n", primary(measure, &item.sum));
    }
    if m.count > m.items.len() {
        out += &format!("({} more not listed)\n", m.count - m.items.len());
    }
    Ok(out)
}

// ---- cleaning up

enum Probe {
    /// A folder or file, by path with %VARIABLES%.
    Path(&'static str),
    /// Everything a search finds.
    Search(&'static str),
    /// The folders holding a file found by a search, such as the CACHEDIR.TAG that marks a cache.
    Holding(&'static str),
}

struct Place {
    what: &'static str,
    probe: Probe,
    how: &'static str,
}

const SAFE: &str = "Safe to clean";
const TOOL: &str = "Clean with the program's own command";
const CHECK: &str = "Check with the user first";
const KEEP: &str = "Do not delete by hand";

fn places() -> Vec<(Place, &'static str)> {
    use Probe::*;
    let p = |what, probe, how| Place { what, probe, how };
    vec![
        (
            p(
                "Windows Update downloads",
                Path(r"%SystemRoot%\SoftwareDistribution\Download"),
                "Updates that were downloaded; once installed, they are not needed. Disk Cleanup > Clean up system files > Windows Update Cleanup, or Settings > System > Storage > Temporary files.",
            ),
            SAFE,
        ),
        (
            p(
                "Previous Windows installation",
                Path(r"%SystemDrive%\Windows.old"),
                "Only needed to go back to the previous version of Windows. Settings > System > Storage > Temporary files > Previous Windows installation(s).",
            ),
            SAFE,
        ),
        (
            p(
                "Recycle Bins",
                Search("folder: exact:$Recycle.Bin"),
                "Deleted files that still take room, of every user. Empty the Recycle Bin.",
            ),
            SAFE,
        ),
        (
            p(
                "Temporary files",
                Path("%TEMP%"),
                "Programs' temporary files. Delete what is not in use, or use Settings > System > Storage > Temporary files.",
            ),
            SAFE,
        ),
        (p("Windows temporary files", Path(r"%SystemRoot%\Temp"), "As above, for Windows and services."), SAFE),
        (
            p(
                "Crash dumps",
                Path(r"%SystemRoot%\MEMORY.DMP"),
                "A memory dump from a crash, only useful to diagnose it. Disk Cleanup: System error memory dump files.",
            ),
            SAFE,
        ),
        (p("Small crash dumps", Path(r"%SystemRoot%\Minidump"), "Only useful to diagnose crashes."), SAFE),
        (
            p(
                "Kernel reports",
                Path(r"%SystemRoot%\LiveKernelReports"),
                "Diagnostic dumps, only useful to diagnose problems.",
            ),
            SAFE,
        ),
        (p("Programs' crash dumps", Path(r"%LOCALAPPDATA%\CrashDumps"), "Only useful to diagnose crashes."), SAFE),
        (
            p(
                "Windows error reports",
                Path(r"%ProgramData%\Microsoft\Windows\WER"),
                "Reports already sent or never needed. Disk Cleanup: Windows error reports.",
            ),
            SAFE,
        ),
        (
            p(
                "Delivery Optimization cache",
                Path(
                    r"%SystemRoot%\ServiceProfiles\NetworkService\AppData\Local\Microsoft\Windows\DeliveryOptimization\Cache",
                ),
                "Update files shared with other PCs. Settings > System > Storage > Temporary files > Delivery Optimization Files.",
            ),
            SAFE,
        ),
        (p("Driver installer leftovers", Path(r"%SystemDrive%\NVIDIA"), "Unpacked NVIDIA driver installers."), SAFE),
        (p("Driver installer leftovers", Path(r"%SystemDrive%\AMD"), "Unpacked AMD driver installers."), SAFE),
        (
            p(
                "Driver downloads",
                Path(r"%ProgramData%\NVIDIA Corporation\Downloader"),
                "Downloaded NVIDIA driver installers.",
            ),
            SAFE,
        ),
        (
            p(
                "Browser and app caches",
                Search(
                    r#"in:"%LOCALAPPDATA%" folder: regex:^(Cache|Code.Cache|GPUCache|cache2|CacheStorage|ShaderCache|GrShaderCache)$"#,
                ),
                "Made again when needed. Clear from each program while it is closed, in a browser with Settings > Privacy > Clear browsing data > Cached images and files.",
            ),
            SAFE,
        ),
        (
            p(
                "App caches (roaming)",
                Search(r#"in:"%APPDATA%" folder: regex:^(Cache|Code.Cache|GPUCache|CachedData|CacheStorage)$"#),
                "Caches of apps such as Discord, Slack, Teams and VS Code. Delete while the app is closed; it makes them again.",
            ),
            SAFE,
        ),
        (
            p(
                "Build folders marked as caches",
                Holding("exact:CACHEDIR.TAG"),
                "Made by builds, such as Rust's target folders. The next build makes them again, which takes time; cargo clean does it per project.",
            ),
            SAFE,
        ),
        (
            p(
                "node_modules folders",
                Search("folder: exact:node_modules"),
                "Installed JavaScript packages. Fine to delete in projects not being worked on; npm install brings them back.",
            ),
            SAFE,
        ),
        (p("npm cache", Path(r"%LOCALAPPDATA%\npm-cache"), "npm cache clean --force"), TOOL),
        (p("Yarn cache", Path(r"%LOCALAPPDATA%\Yarn\Cache"), "yarn cache clean"), TOOL),
        (p("pnpm store", Path(r"%LOCALAPPDATA%\pnpm\store"), "pnpm store prune"), TOOL),
        (p("pip cache", Path(r"%LOCALAPPDATA%\pip\Cache"), "pip cache purge"), TOOL),
        (p("uv cache", Path(r"%LOCALAPPDATA%\uv\cache"), "uv cache clean"), TOOL),
        (p("Go build cache", Path(r"%LOCALAPPDATA%\go-build"), "go clean -cache"), TOOL),
        (
            p(
                "Cargo registry",
                Path(r"%USERPROFILE%\.cargo\registry"),
                "Downloaded Rust crates, fetched again when needed: cargo cache --autoclean (cargo install cargo-cache), or delete the cache and src folders inside.",
            ),
            TOOL,
        ),
        (p("NuGet packages", Path(r"%USERPROFILE%\.nuget\packages"), "dotnet nuget locals all --clear"), TOOL),
        (
            p(
                "Gradle caches",
                Path(r"%USERPROFILE%\.gradle\caches"),
                "Delete it while no build runs; Gradle downloads again what it needs.",
            ),
            TOOL,
        ),
        (p("Maven repository", Path(r"%USERPROFILE%\.m2\repository"), "Downloaded again when needed."), TOOL),
        (
            p(
                "Hugging Face models",
                Path(r"%USERPROFILE%\.cache\huggingface"),
                "Downloaded models: huggingface-cli delete-cache lets the user pick which to remove.",
            ),
            CHECK,
        ),
        (
            p(
                "Ollama models",
                Path(r"%USERPROFILE%\.ollama\models"),
                "Language models: ollama list, then ollama rm for those not used.",
            ),
            CHECK,
        ),
        (
            p(
                "Virtual disks (WSL, Docker, virtual machines)",
                Search("file: ext:vhdx;vhd;vmdk;vdi"),
                "They grow but never shrink by themselves. Compact one that is not in use (wsl --shutdown, then Optimize-VHD or diskpart compact vdisk), or remove those no longer used. Never delete one in use.",
            ),
            CHECK,
        ),
        (
            p(
                "Downloads folder",
                Path(r"%USERPROFILE%\Downloads"),
                "Often installers and archives no longer needed; list it with disk_usage and ask the user.",
            ),
            CHECK,
        ),
        (
            p(
                "Hibernation file",
                Path(r"%SystemDrive%\hiberfil.sys"),
                "Holds memory for hibernation and fast startup. powercfg /hibernate off, in an administrator terminal, removes it and turns those off.",
            ),
            CHECK,
        ),
        (
            p(
                "Restore points and shadow copies",
                Path(r"%SystemDrive%\System Volume Information"),
                "Restore points. Limit them in System Protection settings, or with vssadmin resize shadowstorage; removing them means no rolling back.",
            ),
            CHECK,
        ),
        (
            p(
                "Windows component store",
                Path(r"%SystemRoot%\WinSxS"),
                "Never delete anything here. Dism /Online /Cleanup-Image /StartComponentCleanup, in an administrator terminal, removes superseded parts. Many of its files are also in System32, so it frees less than its size.",
            ),
            KEEP,
        ),
        (
            p(
                "Installer cache",
                Path(r"%ProgramData%\Package Cache"),
                "Installers kept so that programs can be repaired or removed; uninstall programs instead.",
            ),
            KEEP,
        ),
        (
            p(
                "Page file",
                Path(r"%SystemDrive%\pagefile.sys"),
                "Virtual memory, in use by Windows. Only its size can be changed, under System > Advanced system settings > Performance.",
            ),
            KEEP,
        ),
    ]
}

/// What a place takes, and its biggest parts when it is many folders.
struct Found {
    sum: Sum,
    paths: Vec<(String, Sum)>,
    count: usize,
}

fn probe(server: &mut Server, probe: &Probe, drive: Option<char>, hidden: &[char]) -> Option<Found> {
    let on_drive = |path: &str| drive.is_none_or(|d| drive_of(path) == Some(d)) && allowed(path, hidden).is_ok();
    let narrowed = |query: &str| {
        let query = expand(query);
        let query = match drive {
            Some(d) => format!("<{query} > {d}:\\"),
            None => query,
        };
        super::without_drives(&query, hidden)
    };
    match probe {
        Probe::Path(path) => {
            let path = expand(path);
            if path.contains('%') || !on_drive(&path) {
                return None;
            }
            let listing = server.with_client(|c| c.list(&path, Measure::Allocated, 1)).ok()?;
            Some(Found { sum: listing.sum, paths: vec![(listing.path, listing.sum)], count: 1 })
        }
        Probe::Search(query) => {
            let query = narrowed(query);
            if query.contains('%') {
                return None;
            }
            let m = server.with_client(|c| c.matches(&query, Measure::Allocated, 3)).ok()?;
            let paths = m.items.into_iter().map(|(p, i)| (p, i.sum)).collect();
            Some(Found { sum: m.total, paths, count: m.count })
        }
        Probe::Holding(query) => {
            let query = narrowed(query);
            let rows = server
                .with_client(|c| {
                    c.search_sorted(&query, Sort::Path, false, &[])?;
                    c.rows(0, MAX_MARKED)
                })
                .ok()?;
            let mut found = Found { sum: Sum::default(), paths: Vec::new(), count: 0 };
            let mut folders: Vec<String> =
                rows.iter().map(|r| String::from_utf8_lossy(&r.folder).into_owned()).collect();
            folders.sort();
            folders.dedup();
            // A marked folder inside another counts once.
            let mut kept: Vec<String> = Vec::new();
            for folder in folders {
                let inside = kept.iter().any(|k| {
                    let head = folder.get(..k.len()).filter(|head| head.eq_ignore_ascii_case(k));
                    head.is_some() && folder[k.len()..].starts_with('\\')
                });
                if !inside {
                    kept.push(folder);
                }
            }
            for folder in kept {
                let Ok(listing) = server.with_client(|c| c.list(&folder, Measure::Allocated, 1)) else { continue };
                found.sum.add(&listing.sum);
                found.count += 1;
                found.paths.push((listing.path, listing.sum));
            }
            found.paths.sort_by_key(|p| std::cmp::Reverse(p.1.allocated));
            found.paths.truncate(3);
            Some(found)
        }
    }
}

fn cleanup(server: &mut Server, arguments: &Value, hidden: &[char]) -> Result<String, String> {
    let drive = match path_argument(arguments, "drive") {
        Some(d) => Some(
            drive_of(&d)
                .or_else(|| d.chars().next().filter(|c| c.is_ascii_alphabetic()).map(|c| c.to_ascii_uppercase()))
                .ok_or("drive must be a letter, such as C:")?,
        ),
        None => None,
    };
    if let Some(d) = drive {
        allowed(&format!("{d}:"), hidden)?;
    }
    // Also tells early whether the service is there at all.
    let (drives, indexing) = server.with_client(|c| c.drives()).map_err(connection)?;
    let mut out = String::new();
    for d in &drives {
        let letter = drive_of(&d.prefix);
        if letter.is_some_and(|l| hidden.contains(&l)) || drive.is_some_and(|want| letter != Some(want)) {
            continue;
        }
        out += &format!(
            "{}: {} free of {} ({}).\n",
            d.prefix.trim_end_matches(':'),
            human(d.free),
            human(d.capacity),
            share(d.free, d.capacity)
        );
    }
    if !indexing.is_empty() {
        out += &format!("Still being indexed, so not checked yet: {indexing}\n");
    }
    let mut found: Vec<(Place, &str, Found)> = Vec::new();
    for (place, grade) in places() {
        if let Some(f) = probe(server, &place.probe, drive, hidden).filter(|f| f.sum.allocated >= WORTH_CLEANING) {
            found.push((place, grade, f));
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.2.sum.allocated));
    if found.is_empty() {
        out += "None of the usual places takes much room.\n";
    } else {
        out += "\nPlaces that commonly waste room, biggest first (sizes are what they take on disk):\n";
    }
    for (place, grade, f) in &found {
        let what = match f.count {
            1 => format!("{}: {}", place.what, f.paths.first().map_or("", |p| p.0.as_str())),
            n => format!("{} ({n} of them)", place.what),
        };
        out += &format!("- {} | {what}\n  {grade}. {}\n", human(f.sum.allocated), place.how);
        if f.count > 1 {
            for (path, sum) in &f.paths {
                out += &format!("    {} {path}\n", human(sum.allocated));
            }
        }
    }
    let biggest = match drive {
        Some(d) => format!("file: size:>100mb {d}:\\"),
        None => "file: size:>100mb".to_string(),
    };
    let biggest = super::without_drives(&biggest, hidden);
    let rows = server
        .with_client(|c| {
            c.search_sorted(&biggest, Sort::Size, true, &[])?;
            c.rows(0, BIG_FILES)
        })
        .map_err(connection)?;
    if !rows.is_empty() {
        out += "\nBiggest files, which may be worth a look:\n";
        for row in rows {
            let path = String::from_utf16_lossy(&crate::gui::text::full_path(&row.folder, &row.name));
            out += &format!("- {} | {path}\n", human(row.meta.allocated));
        }
    }
    out += "\nNothing was deleted. Ask the user before deleting anything, and prefer the cleaning method given. \
            disk_usage shows what is inside any of these.";
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_shares_and_counts() {
        assert_eq!(share(0, 0), "-");
        assert_eq!(share(1, 1000), "<1%");
        assert_eq!(share(500, 1000), "50%");
        assert_eq!(share(u64::MAX, u64::MAX), "100%");
        assert_eq!(counts(&Sum { files: 1, ..Default::default() }), "1 file");
        assert_eq!(counts(&Sum { files: 3, folders: 2, ..Default::default() }), "3 files, 2 folders");
        let cloud = Sum { size: 10 << 30, allocated: 1 << 20, files: 9, folders: 0 };
        assert!(mostly_elsewhere(&cloud).is_some());
        assert!(mostly_elsewhere(&Sum { size: 10 << 30, allocated: 10 << 30, ..cloud }).is_none());
        assert_eq!(drive_of("c:\\x"), Some('C'));
        assert_eq!(drive_of("\\\\server\\share"), None);
    }

    #[test]
    fn every_place_is_well_formed() {
        for (place, grade) in places() {
            assert!(!place.what.is_empty() && !place.how.is_empty());
            assert!([SAFE, TOOL, CHECK, KEEP].contains(&grade));
            if let Probe::Search(q) | Probe::Holding(q) = place.probe {
                let q = q.replace("%LOCALAPPDATA%", "C:\\x").replace("%APPDATA%", "C:\\y");
                assert!(crate::query::Query::new(&q).problem.is_none(), "{q}");
            }
        }
    }
}
