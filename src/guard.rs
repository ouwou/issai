//! Keeps Claude Code from walking huge folders: it asks here before it runs a command or a search.
//! What would take long is refused, with the answer from the index if there is one. Everything
//! else runs untouched, also when anything about it is unclear.

mod shell;
mod walks;

use std::io::{self, Read};

use crate::gui::config::Config;
use crate::json::{Value, object};
use crate::mcp;
use crate::pipe::{Client, PIPE};
use crate::results::Sort;
use crate::space::{Measure, Sum, human};
use crate::volume;
use shell::Dialect;
use walks::{Kind, Place, Skips, Walk};

/// Shown of what a search finds, or of what is in a folder.
const SHOWN: u32 = 15;

/// What a walk may take before it is refused.
struct Limits {
    /// Files and folders.
    entries: u64,
    /// Bytes to read through.
    bytes: u64,
}

/// A few seconds' worth.
const FAST: Limits = Limits { entries: 200_000, bytes: 10 << 30 };
/// On a hard disk, or a drive that does not say what it is.
const SLOW: Limits = Limits { entries: 30_000, bytes: 2 << 30 };

/// How many times more there may be where a walk leaves out some: how many cannot be told.
fn lenience(skips: Skips) -> f64 {
    match skips {
        Skips::Nothing => 1.0,
        Skips::Some => 10.0,
        Skips::Most => 100.0,
    }
}

/// Answers Claude Code, which describes on standard input what it is about to do.
pub fn run() -> io::Result<()> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let Ok(call) = Value::parse(input.trim_start_matches('\u{feff}')) else { return Ok(()) };
    let limits = |drive| if volume::seeks(drive) == Some(false) { FAST } else { SLOW };
    let hidden = || if Config::load().claude_everywhere { Vec::new() } else { mcp::hidden_drives() };
    if let Some(reason) = refusal(&call, PIPE, limits, hidden) {
        let decision = object([
            ("hookEventName", "PreToolUse".into()),
            ("permissionDecision", "deny".into()),
            ("permissionDecisionReason", reason.into()),
        ]);
        println!("{}", object([("hookSpecificOutput", decision)]).compact());
    }
    Ok(())
}

/// Why not to do it, or `None` to let it run.
fn refusal(
    call: &Value,
    pipe: &str,
    limits: impl Fn(char) -> Limits,
    hidden: impl Fn() -> Vec<char>,
) -> Option<String> {
    let input = call.get("tool_input")?;
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let cwd = call.get("cwd").and_then(Value::as_str)?;
    let found = match call.get("tool_name")?.as_str()? {
        "Bash" => walks::find(text("command")?, Dialect::Bash, cwd),
        "PowerShell" => walks::find(text("command")?, Dialect::PowerShell, cwd),
        "Glob" => walks::glob(text("pattern")?, text("path"), cwd),
        "Grep" => walks::grep(text("path"), text("glob").or(text("type")).is_some(), cwd),
        _ => return None,
    };
    if found.walks.iter().all(|w| w.places.is_empty()) {
        return None;
    }
    let mut client = Client::connect(pipe).ok()?;
    let (walk, sum) = found.walks.iter().find_map(|w| too_much(&mut client, w, &limits).map(|sum| (w, sum)))?;

    let hidden = hidden();
    let is_hidden = |p: &Place| match p {
        Place::Everything => !hidden.is_empty(),
        Place::Folder(f) | Place::Matching(f, _) => f.starts_with(&hidden[..]),
    };
    let place = describe(&walk.places);
    let mut out = if walk.places.iter().any(is_hidden) {
        format!("Not run: {} here would walk far too many files under {place}. Search a smaller folder.", walk.program)
    } else {
        let count = grouped(sum.files as u64 + sum.folders as u64);
        let size = if walk.kind == Kind::Contents { format!(" ({})", human(sum.size)) } else { String::new() };
        let what = format!("Not run: {} here would walk {count} files and folders{size} under {place}.", walk.program);
        format!("{what}\n{}", instead(&mut client, walk))
    };
    if found.commands > 1 {
        out += "\nNothing else in this command ran either: send the rest again without this search.";
    }
    Some(out)
}

/// What a walk goes through, if that is too much. `None` as well if that is not known, as for a
/// folder that does not exist or a drive without an index.
fn too_much(client: &mut Client, walk: &Walk, limits: &impl Fn(char) -> Limits) -> Option<Sum> {
    let mut total = Sum::default();
    let mut share = 0.0;
    for place in &walk.places {
        for (drive, sum) in sums(client, place).unwrap_or_default() {
            let limits = limits(drive);
            share += (sum.files as u64 + sum.folders as u64) as f64 / limits.entries as f64;
            if walk.kind == Kind::Contents && !walk.narrowed {
                share += sum.size as f64 / limits.bytes as f64;
            }
            total.add(&sum);
        }
    }
    (share > lenience(walk.skips)).then_some(total)
}

/// What a place holds, by drive.
fn sums(client: &mut Client, place: &Place) -> io::Result<Vec<(char, Sum)>> {
    let letter = |path: &str| path.chars().next().unwrap_or_default();
    let (parent, names) = match place {
        Place::Everything => {
            let drives = client.drives()?.0;
            return Ok(drives.iter().map(|d| (letter(&d.prefix), d.sum)).collect());
        }
        Place::Matching(folder, pattern) => {
            let inside = client.folders(folder)?.into_iter();
            let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
            let matches = |name: &[u8]| {
                let name: Vec<char> = String::from_utf8_lossy(name).to_lowercase().chars().collect();
                is_match(&pattern, &name)
            };
            return Ok(inside.filter(|(n, _)| matches(n)).map(|(_, sum)| (letter(folder), sum)).collect());
        }
        Place::Folder(folder) => match folder.rsplit_once('\\') {
            Some((parent, name)) if !name.is_empty() => (format!(r"{parent}\"), vec![name.as_bytes().to_vec()]),
            _ => return Ok(vec![(letter(folder), client.list(folder, Measure::Size, 1)?.sum)]),
        },
    };
    let known = client.sizes(&parent, &names)?;
    Ok(known.into_iter().flatten().map(|sum| (letter(&parent), sum)).collect())
}

/// Whether a name matches a pattern with `*` and `?`.
fn is_match(pattern: &[char], name: &[char]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => {
                // Back to the last star, which takes one more.
                let Some((at, taken)) = star else { return false };
                star = Some((at, taken + 1));
                p = at + 1;
                n = taken + 1;
            }
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

fn describe(places: &[Place]) -> String {
    let one = |p: &Place| match p {
        Place::Everything => "every drive".to_string(),
        Place::Folder(f) => f.clone(),
        Place::Matching(f, p) => format!(r"{}\{p}", f.trim_end_matches('\\')),
    };
    let mut all: Vec<String> = places.iter().take(3).map(one).collect();
    if places.len() > all.len() {
        all.push(format!("{} more", places.len() - all.len()));
    }
    all.join(", ")
}

/// The answer from the index, or how to get one.
fn instead(client: &mut Client, walk: &Walk) -> String {
    match walk.kind {
        Kind::Contents => "Search the folder that the text is likely in, or find the files by name first with \
             mcp__issai__search and search only those."
            .into(),
        Kind::Sizes => sizes(client, walk).unwrap_or_else(|| {
            "mcp__issai__disk_usage tells what is in a folder in milliseconds, and mcp__issai__space_of_matches \
             what everything that matches a search takes."
                .into()
        }),
        Kind::Names => {
            let folder = folder_term(&walk.places);
            let query = walk.query.as_ref().map(|q| format!("{folder} {q}").trim().to_string());
            query.as_ref().and_then(|q| names(client, q)).unwrap_or_else(|| {
                let query = query.unwrap_or(format!("{folder} NAME").trim().to_string());
                format!("mcp__issai__search answers this in milliseconds, with a query such as: {query}")
            })
        }
    }
}

/// Limits a search to some places.
fn folder_term(places: &[Place]) -> String {
    let term = |p: &Place| match p {
        Place::Everything => None,
        Place::Folder(f) | Place::Matching(f, _) if f.contains(' ') => Some(format!("in:\"{f}\"")),
        Place::Folder(f) | Place::Matching(f, _) => Some(format!("in:{f}")),
    };
    let terms: Option<Vec<String>> = places.iter().map(term).collect();
    match terms.as_deref() {
        None | Some([]) => String::new(),
        Some([one]) => one.clone(),
        Some(many) => format!("<{}>", many.join(" | ")),
    }
}

fn names(client: &mut Client, query: &str) -> Option<String> {
    let found = client.search_sorted(query, Sort::Name, false, &[]).ok()?;
    if found.problem.is_some() || !found.indexing.is_empty() {
        return None;
    }
    if found.count == 0 {
        return Some(format!("issai's index of every file name has nothing for: {query}"));
    }
    let rows = client.rows(0, SHOWN).ok()?;
    let more = match found.count as usize > rows.len() {
        true => format!(", of which these are the first {}; mcp__issai__search lists more", rows.len()),
        false => String::new(),
    };
    let count = grouped(found.count);
    Some(format!("issai found {count} in its index instead, for: {query}{more}\n{}", mcp::list_rows(&rows).trim_end()))
}

/// What the folders take, and the biggest things in them if it is only one.
fn sizes(client: &mut Client, walk: &Walk) -> Option<String> {
    let [Place::Folder(folder)] = &walk.places[..] else { return None };
    let listing = client.list(folder, Measure::Allocated, SHOWN).ok()?;
    let mut out = format!(
        "issai's index has the answer: {} on disk, {} of data. Biggest first, on disk:",
        human(listing.sum.allocated),
        human(listing.sum.size)
    );
    for item in &listing.items {
        let mark = if item.is_dir { r"\" } else { "" };
        out += &format!("\n{} | {}{mark}", human(item.sum.allocated), String::from_utf8_lossy(&item.name));
    }
    if listing.more > 0 {
        out += &format!("\n{} | {} more", human(listing.rest.allocated), listing.more);
    }
    Some(out + "\nmcp__issai__disk_usage goes on from there.")
}

/// With commas between thousands.
fn grouped(n: u64) -> String {
    crate::cli::grouped(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipe::{Fixed, Server};
    use crate::results::tests::volume;

    fn ask(pipe: &str, tool: &str, input: &[(&'static str, &str)], entries: u64, hidden: &[char]) -> Option<String> {
        let input = Value::Object(input.iter().map(|(k, v)| (k.to_string(), (*v).into())).collect());
        let call = object([("tool_name", tool.into()), ("cwd", r"C:\dir".into()), ("tool_input", input)]);
        refusal(&call, pipe, |_| Limits { entries, bytes: 1 << 40 }, || hidden.to_vec())
    }

    #[test]
    fn refuses_only_what_is_too_much() {
        let pipe = format!(r"\\.\pipe\issai-test-{}-guard", std::process::id());
        let names: Vec<String> = (0..300).map(|i| format!("file {i:03}.txt")).collect();
        let _server = Server::start(&pipe, Fixed(vec![volume("C:", &names), volume("K:", &names)])).unwrap();
        let bash =
            |command: &str, entries, hidden: &[char]| ask(&pipe, "Bash", &[("command", command)], entries, hidden);

        assert_eq!(bash("find . -name '*7.txt'", 300, &[]), None);
        let reason = bash("find . -name '*07.txt'", 299, &[]).unwrap();
        assert!(reason.starts_with("Not run: find here would walk 300 files and folders under C:\\dir.\n"), "{reason}");
        assert!(reason.contains("issai found 3 in its index instead, for: in:C:\\dir *07.txt\n"), "{reason}");
        assert!(reason.contains(r"C:\dir\file 207.txt") && !reason.contains("Nothing else"), "{reason}");

        let reason = bash("git pull; find / -name '*07.txt' | head", 400, &[]).unwrap();
        assert!(reason.contains("602 files and folders under every drive") && reason.contains("found 6"), "{reason}");
        assert!(reason.ends_with("send the rest again without this search."), "{reason}");
        // Leaving folders out may make it small.
        assert_eq!(bash("find / -name x -prune -o -name y", 400, &[]), None);
        let reason = bash("find /k/dir -exec rm {} +", 299, &[]).unwrap();
        assert!(reason.contains("with a query such as: in:K:\\dir NAME"), "{reason}");
        let reason = bash("du -sh /c/d*", 299, &[]).unwrap();
        assert!(reason.contains(r"under C:\d*.") && reason.contains("space_of_matches"), "{reason}");
        let reason = bash("du -sh /c/dir", 299, &[]).unwrap();
        assert!(reason.contains("has the answer: ") && reason.contains("| file 299.txt"), "{reason}");
        assert!(bash("grep -r x /c", 299, &[]).unwrap().contains("Search the folder that the text is likely in"));
        assert!(bash("find /c/dir/nowhere /x/y", 0, &[]).is_none());

        // Nothing about drives that are none of Claude's business.
        let reason = bash("find /k -name '*07.txt'", 299, &['K']).unwrap();
        assert!(!reason.contains("30") && !reason.contains("file 007"), "{reason}");
        let reason = bash("find / -name '*07.txt'", 299, &['K']).unwrap();
        assert!(!reason.contains("602") && !reason.contains("file 007"), "{reason}");

        let glob = |pattern: &str, entries| ask(&pipe, "Glob", &[("pattern", pattern)], entries, &[]);
        assert!(glob("**/*07.txt", 299).unwrap().contains("found 3"));
        assert_eq!((glob("**/*07.txt", 300), glob("*.txt", 0)), (None, None));
        let grep = |path: &str, entries| ask(&pipe, "Grep", &[("pattern", "x"), ("path", path)], entries, &[]);
        assert!(grep(r"C:\", 30).is_some_and(|r| r.contains("Grep here would walk 301")));
        assert_eq!(grep(r"C:\", 31), None);
        let ls = [("command", r"ls K:\ -Recurse -Filter *07.txt")];
        assert!(ask(&pipe, "PowerShell", &ls, 299, &[]).unwrap().contains("found 3"));
        assert_eq!(ask(&pipe, "Read", &[("file_path", "/")], 0, &[]), None);
    }

    #[test]
    fn stays_out_of_the_way_without_the_service() {
        let command = [("command", "find / -name x")];
        assert_eq!(ask(r"\\.\pipe\issai-test-nobody-guards", "Bash", &command, 0, &[]), None);
    }

    #[test]
    fn matches_names() {
        let is = |p: &str, n: &str| is_match(&p.chars().collect::<Vec<_>>(), &n.chars().collect::<Vec<_>>());
        assert!(is("a*c?", "abcccd") && is("*", "") && is("a**", "a") && is("a?c", "abc"));
        assert!(!is("a*c", "abd") && !is("?", "") && !is("", "a") && !is("ab", "a"));
    }
}
