//! Lets Claude search through issai: an MCP server on standard input and output, which Claude
//! starts by itself once issai is added to its settings.

mod programs;
mod room;

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::admin;
use crate::gui::config::Config;
use crate::gui::text::{full_path, local_time};
use crate::json::{Value, object};
use crate::pipe::{Client, Found, PIPE};
use crate::query::{SYNTAX, plain};
use crate::results::{Row, Sort};
use crate::service;
use crate::volume;

/// What Claude knows issai by.
const NAME: &str = "issai";
const DEFAULT_LIMIT: u64 = 50;
const MAX_LIMIT: u64 = 500;
const COMMAND: &str = "mcp";
/// What Claude Code starts before it searches.
const HOOK: &str = "hook";
/// The tools of Claude Code that can search.
const SEARCHING: &str = "Bash|PowerShell|Glob|Grep";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const NO_SUCH_METHOD: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// Answers until input ends. Writes nothing to standard output but messages. `pipe` is for
/// trying it out with a test server.
pub fn run(pipe: Option<&str>) -> io::Result<()> {
    let mut server = Server { pipe: pipe.unwrap_or(PIPE).into(), client: None };
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        // Some programs start what they write with a byte order mark.
        let line = line.trim_start_matches('\u{feff}');
        if line.trim().is_empty() {
            continue;
        }
        let reply = match Value::parse(line) {
            Ok(message) => server.answer(&message),
            Err(e) => Some(failure(Value::Null, PARSE_ERROR, &e)),
        };
        if let Some(reply) = reply {
            writeln!(out, "{}", reply.compact())?;
            out.flush()?;
        }
    }
    Ok(())
}

struct Server {
    pipe: String,
    /// Kept during a call, and made again if the service was restarted.
    client: Option<Client>,
}

fn success(id: Value, result: Value) -> Value {
    object([("jsonrpc", "2.0".into()), ("id", id), ("result", result)])
}

fn failure(id: Value, code: i64, message: &str) -> Value {
    let error = object([("code", Value::Number(code.to_string())), ("message", message.into())]);
    object([("jsonrpc", "2.0".into()), ("id", id), ("error", error)])
}

impl Server {
    /// `None` for notifications, and for replies to requests this never makes.
    fn answer(&mut self, message: &Value) -> Option<Value> {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            let is_reply = message.get("result").is_some() || message.get("error").is_some();
            return (!is_reply).then(|| failure(Value::Null, INVALID_REQUEST, "not a request"));
        };
        let id = message.get("id")?.clone();
        let params = message.get("params").cloned().unwrap_or(Value::Object(Vec::new()));
        Some(match method {
            "initialize" => success(id, initialized(&params)),
            "ping" => success(id, Value::Object(Vec::new())),
            "tools/list" => {
                let tools = [vec![search_tool()], room::tools(), programs::tools()].concat();
                success(id, object([("tools", Value::Array(tools))]))
            }
            "tools/call" => {
                let arguments = params.get("arguments").cloned().unwrap_or(Value::Object(Vec::new()));
                let answer = match params.get("name").and_then(Value::as_str) {
                    Some("search") => success(id, self.search(&arguments)),
                    Some(name) => match self.other(name, &arguments) {
                        Some(Ok(text)) => success(id, tool_text(text, false)),
                        Some(Err(problem)) => success(id, tool_text(problem, true)),
                        None => failure(id, INVALID_PARAMS, "there is no such tool"),
                    },
                    None => failure(id, INVALID_PARAMS, "there is no such tool"),
                };
                // The next call may be hours away, and the service keeps what was found until then.
                self.client = None;
                answer
            }
            _ => failure(id, NO_SUCH_METHOD, "unknown method"),
        })
    }

    /// Answers any tool but the search, or `None` if there is none with this name.
    fn other(&mut self, name: &str, arguments: &Value) -> Option<Result<String, String>> {
        let everywhere = Config::load().claude_everywhere;
        programs::call(name, arguments, everywhere).or_else(|| {
            let hidden = if everywhere { Vec::new() } else { hidden_drives() };
            room::call(self, name, arguments, &hidden)
        })
    }

    /// Runs `f` with a connection to the service, connecting again once if the service was
    /// restarted since. Answers from the service, such as a folder that does not exist, are not
    /// tried again.
    fn with_client<T>(&mut self, mut f: impl FnMut(&mut Client) -> io::Result<T>) -> io::Result<T> {
        let mut tries = 0;
        loop {
            tries += 1;
            let fresh = self.client.is_none();
            let client = match &mut self.client {
                Some(c) => c,
                None => self.client.insert(Client::connect(&self.pipe)?),
            };
            match f(client) {
                Ok(value) => return Ok(value),
                Err(e) if e.raw_os_error().is_none() && e.kind() == io::ErrorKind::Other => return Err(e),
                Err(e) => {
                    self.client = None;
                    if fresh || tries > 1 {
                        return Err(e);
                    }
                }
            }
        }
    }

    fn search(&mut self, arguments: &Value) -> Value {
        let text = tool_text;
        let request = match Request::parse(arguments) {
            Ok(r) => r,
            Err(e) => return text(e, true),
        };
        let hidden = if Config::load().claude_everywhere { Vec::new() } else { hidden_drives() };
        let query = request.query_without(&hidden);
        let mut result = self.ask(&query, &request);
        // The service may have been restarted since the last search.
        if result.is_err() && self.client.is_none() {
            result = self.ask(&query, &request);
        }
        match result {
            Ok((found, rows)) => text(describe(&request, &found, &rows, &hidden), found.problem.is_some()),
            Err(e) => text(format!("issai could not search: {e}"), true),
        }
    }

    fn ask(&mut self, query: &str, request: &Request) -> io::Result<(Found, Vec<Row>)> {
        let client = match &mut self.client {
            Some(c) => c,
            None => self.client.insert(Client::connect(&self.pipe)?),
        };
        let answer = client.search_sorted(query, request.sort, request.descending, &[]).and_then(|found| {
            let rows = if found.problem.is_some() { Vec::new() } else { client.rows(0, request.limit as u32)? };
            Ok((found, rows))
        });
        if answer.is_err() {
            self.client = None;
        }
        answer
    }
}

/// A tool's answer.
fn tool_text(text: String, error: bool) -> Value {
    let content = object([("type", "text".into()), ("text", text.into())]);
    object([("content", Value::Array(vec![content])), ("isError", error.into())])
}

/// How a tool that only reads is listed.
fn tool(name: &str, title: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    let schema = object([
        ("type", "object".into()),
        ("properties", properties),
        ("required", Value::Array(required.iter().map(|&r| r.into()).collect())),
        ("additionalProperties", false.into()),
    ]);
    let annotations = object([("title", title.into()), ("readOnlyHint", true.into()), ("openWorldHint", false.into())]);
    object([
        ("name", name.into()),
        ("title", title.into()),
        ("description", description.into()),
        ("inputSchema", schema),
        ("annotations", annotations),
    ])
}

fn string_property(description: &str) -> Value {
    object([("type", "string".into()), ("description", description.into())])
}

/// A whole number from 1 to `max`, also when written as "50" or 50.0, which some clients send.
fn whole_number(value: &Value, max: u64) -> Option<u64> {
    let text = match value {
        Value::Number(n) => n.as_str(),
        other => other.as_str()?.trim(),
    };
    let n = text.parse::<f64>().ok()?;
    (n.fract() == 0.0 && (1.0..=max as f64).contains(&n)).then_some(n as u64)
}

/// A search, but never on these drives.
fn without_drives(query: &str, hidden: &[char]) -> String {
    if hidden.is_empty() {
        return query.to_string();
    }
    let not: String = hidden.iter().map(|l| format!(r" !{l}:\")).collect();
    // These come first, so that nothing in the search, such as a quote that is never closed, can
    // take them in. The space ends a regular expression, which would take in the bracket.
    format!("{} <{query} >", not.trim_start())
}

fn initialized(params: &Value) -> Value {
    // Only tools are offered, and those have not changed since the first version: whichever the
    // client speaks will do.
    let version = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("2025-06-18");
    let info = object([("name", NAME.into()), ("version", env!("CARGO_PKG_VERSION").into())]);
    let instructions = "issai keeps an index of every file and folder name on this computer's NTFS drives, kept \
        up to date, and its search tool answers in milliseconds. Use it first, instead of Glob, dir /s, \
        Get-ChildItem -Recurse or find, whenever you need to locate files or folders by name, extension, size or \
        date modified: anywhere on the computer, under a large folder, outside the current project, or when you do \
        not know where something is. Examples: the largest files under a folder, files changed in the last week, \
        where a project or file lives. It only lists names and never opens files, so it needs no access to the \
        folders it searches. Its disk_usage, space_by_type, space_of_matches and cleanup_candidates tools answer \
        what takes room on disk just as fast, from the same index, without walking any folder: use them, rather \
        than scripts, PowerShell or WizTree, when the user wants to know what fills a drive or how to free space. \
        Its disk_changes tool tells what grew or was deleted over the last hours, days or weeks, which cannot be \
        found out afterwards in any other way: use it when a drive is suddenly full, or to see what something wrote. \
        Its processes tool tells what keeps a file or folder from being deleted or replaced (access denied, file in \
        use), what is on a port, and what runs or slows the computer down: use it before guessing or ending \
        processes. startup_programs lists what starts by itself.";
    object([
        ("protocolVersion", version.into()),
        ("capabilities", object([("tools", object([("listChanged", false.into())]))])),
        ("serverInfo", info),
        ("instructions", instructions.into()),
    ])
}

fn search_tool() -> Value {
    let syntax: Vec<String> = SYNTAX
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .map(|(code, meaning)| format!("{code} = {}", plain(meaning)))
        .collect();
    let syntax = syntax.join("\n");
    let description = format!(
        "Find files and folders anywhere on this computer by name, instantly, from an index of all NTFS drives \
         that is kept up to date as files change. Use this instead of dir /s, Get-ChildItem -Recurse, find or \
         globbing whenever you need to locate files outside the current folder or do not know where they are. \
         Returns full paths with size and date modified, and how many matched in all. It only lists names and \
         never opens files, so it is meant for looking anywhere, also outside the folders you work in.\n\n\
         How searches work:\n\
         - A plain word matches the file or folder's own NAME only, anywhere in it, ignoring case. Its folders do \
         not count. Spaces mean every word must match: report .pdf finds names containing both.\n\
         - To search inside a folder, add a separate term with a backslash: such terms match the full path. \
         \\issai\\ changelog finds names containing changelog inside a folder named exactly issai; \
         issai\\ changelog, inside any folder whose name ends in issai; C:\\Users\\ .pdf, anywhere under C:\\Users. \
         Keep a space between the folder and the name (not issai\\changelog, which is much slower).\n\
         - So never put a project or folder name in as a plain word: issai changelog finds nothing for \
         H:\\repo\\issai\\CHANGELOG.md, but \\issai\\ changelog finds it.\n\
         - parent:C:\\dir lists what is directly in a folder; in:C:\\dir, everything under it. \
         %USERPROFILE%, other environment variables and ~ work in paths.\n\
         - Wildcards: *.rs matches whole names; with a folder, src/**/*.rs or C:\\Users\\*\\Downloads\\*.pdf. \
         Choices: *.{{jpg,png}}. Regular expressions only after regex:, on the name: regex:^report.*\\d{{4}}\\.pdf$ \
         (path:regex: matches the full path, but is slow).\n\
         - Exclude with ! (or NOT), not with -: a leading - is part of the name. OR and | mean either.\n\
         - Only the date modified is known (dm:), not created or accessed. Sizes are in bytes in the results.\n\
         - One search with part of the name plus a folder term is usually enough. With too many matches, add \
         terms instead of asking for more results; with none, drop a word or turn it into a folder term.\n\n\
         Full syntax:\n{syntax}"
    );
    let limit = object([
        ("type", "integer".into()),
        ("minimum", 1u64.into()),
        ("maximum", MAX_LIMIT.into()),
        ("default", DEFAULT_LIMIT.into()),
        ("description", "How many results to list.".into()),
    ]);
    let sorts = ["name", "size", "modified", "path"].map(Value::from).to_vec();
    let sort = object([
        ("type", "string".into()),
        ("enum", Value::Array(sorts)),
        ("default", "name".into()),
        ("description", "What to sort by.".into()),
    ]);
    let descending = object([
        ("type", "boolean".into()),
        ("default", false.into()),
        ("description", "Largest or newest first, for example with sort size or modified.".into()),
    ]);
    let properties = object([
        (
            "query",
            string_property(
                r"What to search for, such as: report .pdf, or: ext:png dm:today, or: \issai\ changelog, or: C:\Users\ budget",
            ),
        ),
        ("limit", limit),
        ("sort", sort),
        ("descending", descending),
    ]);
    tool("search", "Search files by name", &description, properties, &["query"])
}

#[derive(Debug, PartialEq)]
struct Request {
    query: String,
    limit: u64,
    sort: Sort,
    descending: bool,
}

impl Request {
    fn parse(arguments: &Value) -> Result<Self, String> {
        let query = arguments.get("query").and_then(Value::as_str).ok_or("query is missing")?;
        let limit = match arguments.get("limit") {
            None | Some(Value::Null) => DEFAULT_LIMIT,
            Some(n) => whole_number(n, MAX_LIMIT).ok_or("limit must be a whole number from 1 to 500")?,
        };
        let sort = match arguments.get("sort").and_then(Value::as_str) {
            None | Some("name") => Sort::Name,
            Some("size") => Sort::Size,
            Some("modified") => Sort::Modified,
            Some("path") => Sort::Path,
            Some(_) => return Err("sort must be name, size, modified or path".into()),
        };
        let descending = arguments.get("descending").and_then(Value::as_bool).unwrap_or(false);
        Ok(Self { query: expand_search(query), limit, sort, descending })
    }

    /// The search, but never on these drives.
    fn query_without(&self, hidden: &[char]) -> String {
        without_drives(&self.query, hidden)
    }
}

/// Drives that might be encrypted or removed. Encryption itself can only be detected with
/// administrator rights, so this goes by the kind of drive, as the service does by default.
pub(crate) fn hidden_drives() -> Vec<char> {
    let system = admin::system_letter();
    let drives = volume::drives().into_iter().filter(|d| d.kind == volume::Kind::Ntfs && d.letter != system);
    drives.filter(|d| volume::check_internal(d).is_err()).map(|d| d.letter).collect()
}

/// Whether a search that found nothing may have named a folder as if it were part of the name.
fn looks_like_folders(query: &str) -> bool {
    let either = query.split_whitespace().any(|w| w == "OR");
    let words = query.split_whitespace().filter(|w| !["AND", "NOT"].contains(w));
    let plain = words.filter(|w| w.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c)));
    !either && plain.count() >= 2 && !query.contains(['\\', '/', ':', '|', '<', '!'])
}

/// Whether a search that found nothing looks like a regular expression written without regex:.
fn looks_like_regex(query: &str) -> bool {
    !query.contains("regex:")
        && (query.contains(".*")
            || query.contains("\\.")
            || query.ends_with('$')
            || query.contains("$ ")
            || query.starts_with('^'))
}

/// What Claude may write for the user's folders: the service runs as another account, so it
/// cannot know them. %NAME% for environment variables, and ~ at the start of a path.
pub fn expand(path: &str) -> String {
    fill_in(path, false)
}

/// The same within a search, where only quotes keep a folder with a space in one piece.
fn expand_search(query: &str) -> String {
    fill_in(query, true)
}

fn fill_in(query: &str, quote: bool) -> String {
    let add = |out: &mut String, value: &str| {
        let value = value.trim_end_matches('\\');
        let is_quoted = out.matches('"').count() % 2 == 1;
        match quote && !is_quoted && value.contains(char::is_whitespace) {
            true => *out += &format!("\"{value}\""),
            false => *out += value,
        }
    };
    let mut out = String::with_capacity(query.len());
    let mut rest = query;
    while let Some(start) = rest.find('%') {
        out += &rest[..start];
        let after = &rest[start + 1..];
        let value = after.find('%').and_then(|end| Some((end, std::env::var(&after[..end]).ok()?)));
        match value {
            Some((end, value)) if end > 0 => {
                add(&mut out, &value);
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out += rest;
    let Some(home) = std::env::var("USERPROFILE").ok() else { return out };
    let mut expanded = String::with_capacity(out.len());
    let mut previous = ' ';
    let mut chars = out.chars().peekable();
    while let Some(c) = chars.next() {
        let at_start = previous.is_whitespace() || "!<|\":".contains(previous);
        if c == '~' && at_start && chars.peek().is_none_or(|n| *n == '\\' || *n == '/' || n.is_whitespace()) {
            add(&mut expanded, &home);
        } else {
            expanded.push(c);
        }
        previous = c;
    }
    expanded
}

fn describe(request: &Request, found: &Found, rows: &[Row], hidden: &[char]) -> String {
    if let Some(problem) = &found.problem {
        return format!("issai did not understand the search: {problem}");
    }
    let mut out = match found.count {
        0 if looks_like_folders(&request.query) => "Nothing matches. Every plain word must be part of the file's \
            own name; if one is the name of a folder, write it as a folder term, like \\name\\ ."
            .to_string(),
        0 if looks_like_regex(&request.query) => {
            "Nothing matches. Regular expressions only work after regex:, as in regex:^report.*\\.pdf$ .".to_string()
        }
        0 => "Nothing matches.".to_string(),
        1 => "1 match.".to_string(),
        n if n as usize > rows.len() => format!("{n} matches; the first {} are listed.", rows.len()),
        n => format!("{n} matches."),
    };
    if !found.indexing.is_empty() {
        out += &format!(" Not searched yet, because they are still being indexed: {}.", found.indexing.trim());
    }
    if !hidden.is_empty() {
        let drives: Vec<String> = hidden.iter().map(|l| format!("{l}:")).collect();
        out += &format!(" Left out, as set in issai's options: {}.", drives.join(" "));
    }
    if rows.is_empty() {
        return out;
    }
    let order = match request.sort {
        Sort::Name => "name",
        Sort::Size => "size",
        Sort::Modified => "date modified",
        Sort::Path => "path",
    };
    let direction = if request.descending { ", descending" } else { "" };
    out += &format!(" By {order}{direction}. Folders end in \\.\nsize in bytes | modified (local time) | path\n");
    out + &list_rows(rows)
}

/// A line for each: size in bytes, date modified, and path.
pub(crate) fn list_rows(rows: &[Row]) -> String {
    let mut out = String::new();
    for row in rows {
        let mut path = String::from_utf16_lossy(&full_path(&row.folder, &row.name));
        let size = if row.meta.is_dir {
            path.push('\\');
            "-".to_string()
        } else {
            row.meta.size.to_string()
        };
        let modified = local_time(row.meta.modified).map_or("-".to_string(), |t| {
            format!("{:04}-{:02}-{:02} {:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute)
        });
        out += &format!("{size} | {modified} | {path}\n");
    }
    out
}

// ---- adding issai to Claude, and taking it out again

/// Where issai is now added or taken out, and what did not work.
#[derive(Default)]
pub struct Outcome {
    pub changed: Vec<&'static str>,
    pub problems: Vec<String>,
}

/// Adds the installed issai to Claude Code and Claude Desktop, or removes it, wherever they are
/// installed for this user. With `guard`, Claude Code also asks issai before it searches.
pub fn connect(on: bool, guard: bool) -> Outcome {
    let mut outcome = Outcome::default();
    let program = match service::program_dir() {
        Ok(dir) => dir.join("issai.exe"),
        Err(e) => {
            outcome.problems.push(e.to_string());
            return outcome;
        }
    };
    let mut note = |app: &'static str, result: io::Result<bool>| match result {
        Ok(true) if !outcome.changed.contains(&app) => outcome.changed.push(app),
        Ok(_) => {}
        Err(e) => outcome.problems.push(format!("{app}: {e}")),
    };
    // With administrator rights, nothing that the user alone can replace should be started.
    if !admin::is_elevated() {
        note("Claude Code", claude_code(on, &program));
    }
    if let Some(settings) = code_settings() {
        note("Claude Code", claude_hook(on && guard, &program, &settings).map(|there| there && on));
    }
    for settings in desktop_settings() {
        note("Claude Desktop", claude_desktop(on, &program, &settings));
    }
    outcome
}

/// Whether Claude Code was found.
fn claude_code(on: bool, program: &Path) -> io::Result<bool> {
    let Some(claude) = find_claude() else { return Ok(false) };
    // Fails harmlessly when it is not there; adding would fail if it were.
    let _ = run_hidden(&claude, &["mcp", "remove", "--scope", "user", NAME].map(OsStr::new));
    if on {
        let add = ["mcp", "add", "--scope", "user", NAME, "--"].map(OsStr::new);
        run_hidden(&claude, &[&add[..], &[program.as_os_str(), OsStr::new(COMMAND)]].concat())?;
    }
    Ok(true)
}

fn find_claude() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
    // Where its own installer puts it, in case PATH has not caught up.
    if let Some(home) = std::env::var_os("USERPROFILE") {
        dirs.push(PathBuf::from(home).join(r".local\bin"));
    }
    ["claude.exe", "claude.cmd"]
        .iter()
        .find_map(|name| dirs.iter().map(|d| d.join(name)).find(|p| p.is_file() && p.is_absolute()))
}

fn run_hidden(program: &Path, args: &[&OsStr]) -> io::Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            return Err(io::Error::other("claude did not answer"));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if status.success() {
        return Ok(());
    }
    let mut said = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut said);
    }
    Err(io::Error::other(Some(said.trim()).filter(|s| !s.is_empty()).unwrap_or("claude failed").to_string()))
}

/// Claude Desktop's settings files that exist, or would if it is installed but was never set up.
fn desktop_settings() -> Vec<PathBuf> {
    const FILE: &str = "claude_desktop_config.json";
    let mut found = Vec::new();
    if let Some(roaming) = std::env::var_os("APPDATA") {
        let dir = PathBuf::from(roaming).join("Claude");
        if dir.is_dir() {
            found.push(dir.join(FILE));
        }
    }
    // The Microsoft Store version keeps its own copy of that folder.
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let packages = fs::read_dir(PathBuf::from(local).join("Packages")).into_iter().flatten().flatten();
        for package in packages.filter(|p| p.file_name().to_string_lossy().starts_with("Claude_")) {
            let dir = package.path().join(r"LocalCache\Roaming\Claude");
            if dir.is_dir() {
                found.push(dir.join(FILE));
            }
        }
    }
    found
}

/// Whether issai is in Claude Desktop now, or was taken out. Only writes when something changes.
fn claude_desktop(on: bool, program: &Path, settings: &Path) -> io::Result<bool> {
    let changed = edit(settings, on, |all| {
        let mut servers = all.get("mcpServers").cloned().unwrap_or(Value::Object(Vec::new()));
        if !matches!(servers, Value::Object(_)) {
            return Err(io::Error::other("its mcpServers is not a JSON object; it was left alone"));
        }
        if on {
            let entry = object([
                ("command", program.display().to_string().into()),
                ("args", Value::Array(vec![COMMAND.into()])),
            ]);
            servers.set(NAME, entry);
        } else if servers.remove(NAME).is_none() {
            return Ok(());
        }
        all.set("mcpServers", servers);
        Ok(())
    })?;
    // Taking out what was never there is no news.
    Ok(on || changed)
}

/// Claude Code's settings for this user, if it was ever started.
fn code_settings() -> Option<PathBuf> {
    let own = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    let dir = own.or_else(|| Some(PathBuf::from(std::env::var_os("USERPROFILE")?).join(".claude")))?;
    dir.is_dir().then(|| dir.join("settings.json"))
}

/// Has Claude Code ask issai before it searches, or no longer. Whether it does, or did until now.
fn claude_hook(on: bool, program: &Path, settings: &Path) -> io::Result<bool> {
    const EVENT: &str = "PreToolUse";
    let odd = |what: &str| {
        io::Error::other(format!("{what} in {} is not as expected; it was left alone", settings.display()))
    };
    let hook = object([
        ("type", "command".into()),
        ("command", program.display().to_string().into()),
        ("args", Value::Array(vec![HOOK.into()])),
        ("timeout", 10u64.into()),
    ]);
    let ours = object([("matcher", SEARCHING.into()), ("hooks", Value::Array(vec![hook]))]);
    // Also one that was moved to another group, or is of a copy elsewhere.
    let is_ours = |hook: &Value| {
        let command = hook.get("command").and_then(Value::as_str).map(Path::new);
        let args = hook.get("args").map(Value::compact);
        command.and_then(Path::file_name) == program.file_name() && args == Some(format!("[\"{HOOK}\"]"))
    };
    // Whatever is wrong with a file that has nothing of issai's is not for issai to say.
    if !on && !fs::read_to_string(settings).is_ok_and(|text| text.contains("issai.exe")) {
        return Ok(false);
    }
    let changed = edit(settings, on, |all| {
        let mut hooks = all.get("hooks").cloned().unwrap_or(Value::Object(Vec::new()));
        if !matches!(hooks, Value::Object(_)) {
            return Err(odd("hooks"));
        }
        let mut groups = match hooks.get(EVENT) {
            None => Vec::new(),
            Some(Value::Array(groups)) => groups.clone(),
            Some(_) => return Err(odd(EVENT)),
        };
        if on && groups.contains(&ours) {
            return Ok(());
        }
        let mut removed = false;
        groups.retain_mut(|group| {
            let Some(Value::Array(inner)) = group.get("hooks") else { return true };
            let left: Vec<Value> = inner.iter().filter(|h| !is_ours(h)).cloned().collect();
            if left.len() == inner.len() {
                return true;
            }
            removed = true;
            let keep = !left.is_empty();
            group.set("hooks", Value::Array(left));
            keep
        });
        if on {
            groups.push(ours);
        } else if !removed {
            return Ok(());
        }
        if groups.is_empty() {
            hooks.remove(EVENT);
        } else {
            hooks.set(EVENT, Value::Array(groups));
        }
        if hooks == Value::Object(Vec::new()) {
            all.remove("hooks");
        } else {
            all.set("hooks", hooks);
        }
        Ok(())
    })?;
    Ok(on || changed)
}

/// Changes a JSON file, and whether that made a difference; only then is it written. A missing one
/// is made with `create`.
fn edit(settings: &Path, create: bool, change: impl FnOnce(&mut Value) -> io::Result<()>) -> io::Result<bool> {
    let text = match fs::read_to_string(settings) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound && create => "{}".into(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    // Some editors start the file with a byte order mark.
    let mut all = Value::parse(text.trim_start_matches('\u{feff}'))
        .map_err(|e| io::Error::other(format!("{} is not valid JSON ({e}); it was left alone", settings.display())))?;
    if !matches!(all, Value::Object(_)) {
        return Err(io::Error::other(format!("{} is not a JSON object; it was left alone", settings.display())));
    }
    let before = all.clone();
    change(&mut all)?;
    if all == before {
        return Ok(false);
    }
    // It may be a link to where someone keeps all their settings.
    let file = fs::canonicalize(settings).unwrap_or(settings.into());
    let temp = file.with_extension("json.issai");
    fs::write(&temp, all.pretty() + "\n")?;
    fs::rename(&temp, file)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipe::{Fixed, Server as PipeServer};
    use crate::results::tests::volume;
    use crate::state::Shared;

    fn call(server: &mut Server, line: &str) -> Value {
        server.answer(&Value::parse(line).unwrap()).unwrap()
    }

    fn text_of(reply: &Value) -> (String, bool) {
        let result = reply.get("result").unwrap();
        let content = &result.get("content").unwrap();
        let Value::Array(items) = content else { panic!() };
        (items[0].get("text").unwrap().as_str().unwrap().into(), result.get("isError").unwrap().as_bool().unwrap())
    }

    #[test]
    fn answers_claude() {
        let pipe = format!(r"\\.\pipe\issai-test-{}-mcp", std::process::id());
        let names: Vec<String> = (0..300).map(|i| format!("Файл {i:03}.txt")).collect();
        let volumes: Vec<std::sync::Arc<Shared>> = vec![volume("C:", &names), volume("K:", &names)];
        let _pipe = PipeServer::start(&pipe, Fixed(volumes)).unwrap();
        let mut server = Server { pipe: pipe.clone(), client: None };

        let hello = call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        );
        let result = hello.get("result").unwrap();
        assert_eq!(result.get("protocolVersion").unwrap().as_str(), Some("2025-11-25"));
        assert!(result.get("capabilities").unwrap().get("tools").is_some());
        assert_eq!(hello.get("id"), Some(&Value::Number("1".into())));
        assert!(
            server
                .answer(&Value::parse(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).unwrap())
                .is_none()
        );

        let tools = call(&mut server, r#"{"jsonrpc":"2.0","id":"a","method":"tools/list"}"#);
        let listed = tools.get("result").unwrap().get("tools").unwrap().compact();
        assert!(listed.contains(r#""name":"search""#) && listed.contains("ext:jpg;png"));

        let (text, error) = text_of(&call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"search","arguments":{"query":"файл 00","limit":3,"sort":"size","descending":true}}}"#,
        ));
        assert!(!error);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[0].ends_with(" matches; the first 3 are listed. By size, descending. Folders end in \\."),
            "{text}"
        );
        assert_eq!((lines.len(), lines[1]), (5, "size in bytes | modified (local time) | path"));
        let sizes: Vec<u64> = lines[2..].iter().map(|l| l.split(" | ").next().unwrap().parse().unwrap()).collect();
        assert!(sizes.is_sorted_by(|a, b| a >= b), "{text}");
        assert!(lines[2].contains(r" | C:\dir\Файл ") && lines[3].contains(r" | K:\dir\Файл "), "{text}");

        let (text, error) = text_of(&call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search","arguments":{"query":"size:big"}}}"#,
        ));
        assert!(error && text.contains("did not understand"), "{text}");
        let (text, error) = text_of(&call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"search","arguments":{"limit":0,"query":"x"}}}"#,
        ));
        assert!(error && text.contains("limit"), "{text}");
        let (text, _) = text_of(&call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"search","arguments":{"query":"zzz"}}}"#,
        ));
        assert_eq!(text, "Nothing matches.");
        let (text, _) = text_of(&call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"search","arguments":{"query":"dir файл"}}}"#,
        ));
        assert!(text.starts_with("Nothing matches. Every plain word") && text.ends_with(r"\name\ ."), "{text}");
        assert!(!looks_like_folders(r"\dir\ файл") && !looks_like_folders("ext:png x") && !looks_like_folders("x"));
        let (text, _) = text_of(&call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"search","arguments":{"query":"\\dir\\ файл 001"}}}"#,
        ));
        assert!(text.starts_with("2 matches."), "{text}");

        // Leaving drives out.
        let request = Request::parse(&Value::parse(r#"{"query":"007|008"}"#).unwrap()).unwrap();
        let query = request.query_without(&['K']);
        assert_eq!(query, r"!K:\ <007|008 >");
        let mut client = Client::connect(&pipe).unwrap();
        assert_eq!(client.search(&request.query).unwrap().count, 4);
        assert_eq!(client.search(&query).unwrap().count, 2);
        assert!(client.rows(0, 9).unwrap().iter().all(|r| r.folder.starts_with(b"C:")));

        let unknown = call(&mut server, r#"{"jsonrpc":"2.0","id":6,"method":"resources/list"}"#);
        assert_eq!(unknown.get("error").unwrap().get("code"), Some(&Value::Number("-32601".into())));
        let wrong = call(&mut server, r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"rm"}}"#);
        assert!(wrong.get("error").is_some());
        assert!(server.answer(&Value::parse(r#"{"jsonrpc":"2.0","id":8,"result":{}}"#).unwrap()).is_none());
    }

    #[test]
    fn answers_about_changes() {
        let pipe = format!(r"\\.\pipe\issai-test-{}-changes", std::process::id());
        let _pipe = PipeServer::start(&pipe, Fixed(crate::history::sample())).unwrap();
        let mut server = Server { pipe: pipe.clone(), client: None };
        let ask = |server: &mut Server, arguments: &str| {
            let line = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"disk_changes","arguments":{arguments}}}}}"#
            );
            text_of(&call(server, &line))
        };
        let (text, error) = ask(&mut server, r#"{"path":"C:\\"}"#);
        assert!(!error && text.starts_with(r"What changed in C:\ since "), "{text}");
        assert!(text.contains(r"C:\Users\sam\Downloads\ubuntu-26.04-desktop.iso"), "{text}");
        assert!(text.contains(r"C:\Users\sam\Downloads\backup-old.zip (gone by now)"), "{text}");
        assert!(!text.contains("CrashDumps") && !text.contains("only recorded"), "{text}");
        let (text, error) = ask(&mut server, r#"{"path":"c:/users/sam","since":"4w"}"#);
        assert!(!error && text.contains("CrashDumps") && text.contains("only recorded"), "{text}");
        assert!(!text.contains(r"C:\Windows"), "{text}");
        let (text, error) = ask(&mut server, r#"{"path":"H:","since":"8d","until":"2d"}"#);
        assert!(
            !error && text.starts_with("What changed in H: from ") && text.contains("Games") && !text.contains("code"),
            "{text}"
        );
        let (text, error) = ask(&mut server, r#"{"since":"today","until":"yesterday"}"#);
        assert!(error && text.contains("later"), "{text}");
        let (text, error) = ask(&mut server, r#"{"since":"a while"}"#);
        assert!(error && text.contains("24h"), "{text}");
        let (text, error) = ask(&mut server, r#"{"path":"X:\\"}"#);
        assert!(error, "{text}");
    }

    #[test]
    fn answers_about_space() {
        let pipe = format!(r"\\.\pipe\issai-test-{}-room", std::process::id());
        let names: Vec<String> = (0..300).map(|i| format!("Файл {i:03}.txt")).collect();
        let volumes: Vec<std::sync::Arc<Shared>> = vec![volume("C:", &names), volume("K:", &names)];
        let _pipe = PipeServer::start(&pipe, Fixed(volumes)).unwrap();
        let mut server = Server { pipe: pipe.clone(), client: None };
        let ask = |server: &mut Server, tool: &str, arguments: &str| {
            let line = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
            );
            text_of(&call(server, &line))
        };

        let tools = call(&mut server, r#"{"jsonrpc":"2.0","id":"a","method":"tools/list"}"#).compact();
        for name in [
            "search",
            "disk_usage",
            "disk_changes",
            "space_by_type",
            "space_of_matches",
            "cleanup_candidates",
            "processes",
            "startup_programs",
        ] {
            assert!(tools.contains(&format!(r#""name":"{name}""#)), "{name}");
        }

        let (text, error) = ask(&mut server, "disk_usage", "{}");
        assert!(!error && text.starts_with("drive | size | free"), "{text}");
        assert!(text.contains("\nC: | ") && text.contains("\nK: | "), "{text}");

        let (text, error) = ask(&mut server, "disk_usage", r#"{"path":"c:/","measure":"size","limit":"5"}"#);
        let total: u64 = (100..400).sum();
        assert!(!error, "{text}");
        assert!(
            text.starts_with(&format!(
                r"C:\: 0 bytes on disk, {} of data, 300 files, 1 folder.",
                crate::space::human(total)
            )),
            "{text}"
        );
        assert!(text.contains(r"| 100% | C:\dir\ | 300 files"), "{text}");
        let (text, _) = ask(&mut server, "disk_usage", r#"{"path":"C:\\dir","measure":"size","limit":2}"#);
        assert!(text.contains(r"C:\dir\Файл 299.txt") && text.contains("(298 more items)"), "{text}");
        let (text, error) = ask(&mut server, "disk_usage", r#"{"path":"C:\\nope"}"#);
        assert!(error && text.contains("does not exist"), "{text}");
        let (text, error) = ask(&mut server, "disk_usage", r#"{"path":"C:\\","measure":"bytes"}"#);
        assert!(error && text.contains("measure"), "{text}");

        let (text, error) = ask(&mut server, "space_by_type", r#"{"measure":"size"}"#);
        assert!(!error && text.contains("\n.txt | ") && text.contains("| 600\n"), "{text}");
        let (text, _) = ask(&mut server, "space_by_type", r#"{"path":"K:\\"}"#);
        assert!(text.contains("Files by type in K:\\: "), "{text}");

        let (text, error) = ask(&mut server, "space_of_matches", r#"{"query":"007|008","measure":"size"}"#);
        assert!(!error && text.starts_with("4 matches take 0 bytes on disk (430 bytes of data)"), "{text}");
        let (text, error) = ask(&mut server, "space_of_matches", r#"{"query":"size:big"}"#);
        assert!(error && text.contains("did not understand"), "{text}");
        let (text, _) = ask(&mut server, "space_of_matches", r#"{"query":"zzz"}"#);
        assert_eq!(text, "Nothing matches.");

        let (text, error) = ask(&mut server, "cleanup_candidates", r#"{"drive":"c"}"#);
        assert!(!error && text.starts_with("C: ") && text.contains("Nothing was deleted."), "{text}");
        assert!(!text.contains("\nK: "), "{text}");
        let (text, error) = ask(&mut server, "cleanup_candidates", r#"{"drive":"%%"}"#);
        assert!(error && text.contains("drive must be"), "{text}");
    }

    #[test]
    fn takes_what_claude_may_write() {
        let home = std::env::var("USERPROFILE").unwrap();
        let windows = std::env::var("WINDIR").unwrap();
        assert_eq!(expand(r"~\Downloads\ .pdf"), format!(r"{home}\Downloads\ .pdf"));
        // In a search, a folder with a space stays in one piece.
        assert_eq!(fill_in(r"%ProgramFiles%\ .exe", true), "\"C:\\Program Files\"\\ .exe");
        assert_eq!(fill_in("\"%ProgramFiles%\\\" .exe", true), "\"C:\\Program Files\\\" .exe");
        assert_eq!(expand(r"%ProgramFiles%\x"), r"C:\Program Files\x");
        assert_eq!(expand("in:~/x !~ a~b ~"), format!("in:{home}/x !{home} a~b {home}"));
        assert_eq!(
            expand(r"%WINDIR%\ %windir% 100% %NOPE_NOT_SET% %"),
            format!(r"{windows}\ {windows} 100% %NOPE_NOT_SET% %")
        );
        let parse = |json: &str| Request::parse(&Value::parse(json).unwrap());
        assert_eq!(parse(r#"{"query":"x","limit":"7"}"#).unwrap().limit, 7);
        assert_eq!(parse(r#"{"query":"x","limit":7.0}"#).unwrap().limit, 7);
        assert!(parse(r#"{"query":"x","limit":7.5}"#).is_err());
        assert!(parse(r#"{"query":"x","limit":"lots"}"#).is_err());
        assert!(parse(r#"{"limit":3}"#).is_err());
        assert!(looks_like_regex(r".*\.rs$") && looks_like_regex("^main") && !looks_like_regex(r"regex:^a\.b"));
        assert!(!looks_like_folders("a OR b") && looks_like_folders("issai changelog"));
        let request = parse(r#"{"query":"regex:a|b"}"#).unwrap();
        assert_eq!(request.query_without(&['K']), r"!K:\ <regex:a|b >");
        assert!(crate::query::Query::new(&request.query_without(&['K'])).problem.is_none());
    }

    #[test]
    fn says_when_the_service_is_missing() {
        let mut server = Server { pipe: r"\\.\pipe\issai-test-nobody-here".into(), client: None };
        let (text, error) = text_of(&call(
            &mut server,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search","arguments":{"query":"x"}}}"#,
        ));
        assert!(error && text.contains("not running"), "{text}");
    }

    /// Needs Claude Code; uses a settings folder of its own.
    #[test]
    #[ignore]
    fn adds_itself_to_claude_code() {
        let dir = std::env::temp_dir().join(format!("issai-test-{}-claude", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", &dir) };
        let program = Path::new(r"C:\Program Files\issai\issai.exe");
        let settings = || Value::parse(&fs::read_to_string(dir.join(".claude.json")).unwrap()).unwrap();
        assert!(claude_code(true, program).unwrap());
        assert!(claude_code(true, program).unwrap(), "again");
        let entry = settings().get("mcpServers").unwrap().get(NAME).unwrap().clone();
        assert_eq!(entry.get("command").unwrap().as_str(), Some(r"C:\Program Files\issai\issai.exe"));
        assert_eq!(entry.get("args").unwrap().compact(), r#"["mcp"]"#);
        assert!(claude_code(false, program).unwrap());
        assert!(settings().get("mcpServers").unwrap().get(NAME).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn edits_the_hooks_of_claude_code() {
        let dir = std::env::temp_dir().join(format!("issai-test-{}-hooks", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        let program = Path::new(r"C:\Program Files\issai\issai.exe");
        let read = || Value::parse(&fs::read_to_string(&file).unwrap()).unwrap().compact();
        assert!(!claude_hook(false, program, &file).unwrap() && !file.exists());
        assert!(claude_hook(true, program, &file).unwrap());
        let ours = r#"{"matcher":"Bash|PowerShell|Glob|Grep","hooks":[{"type":"command","command":"C:\\Program Files\\issai\\issai.exe","args":["hook"],"timeout":10}]}"#;
        assert_eq!(read(), format!(r#"{{"hooks":{{"PreToolUse":[{ours}]}}}}"#));
        assert!(claude_hook(false, program, &file).unwrap());
        assert_eq!(read(), "{}");

        // Among those of others, which stay as they are.
        let other = r#"{"matcher":"Bash","hooks":[{"type":"command","command":"issai.exe"}]}"#;
        let before = format!(r#"{{"model":"x","hooks":{{"Stop":[],"PreToolUse":[{other}]}},"n":1.50}}"#);
        fs::write(&file, &before).unwrap();
        assert!(claude_hook(true, program, &file).unwrap() && claude_hook(true, program, &file).unwrap());
        assert_eq!(read(), before.replace(other, &format!("{other},{ours}")));
        // One of an older copy is replaced.
        fs::write(&file, read().replace("Program Files", "old")).unwrap();
        assert!(claude_hook(true, program, &file).unwrap());
        assert_eq!(read(), before.replace(other, &format!("{other},{ours}")));
        assert!(claude_hook(false, program, &file).unwrap() && !claude_hook(false, program, &file).unwrap());
        assert_eq!(read(), before);

        for odd in [r#"{"hooks":[]}"#, r#"{"hooks":{"PreToolUse":{}}}"#, "{ not json"] {
            fs::write(&file, odd).unwrap();
            assert!(claude_hook(true, program, &file).is_err());
            assert_eq!(fs::read_to_string(&file).unwrap(), odd);
            assert!(!claude_hook(false, program, &file).unwrap());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn edits_desktop_settings() {
        let dir = std::env::temp_dir().join(format!("issai-test-{}-desktop", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("claude_desktop_config.json");
        let program = Path::new(r"C:\Program Files\issai\issai.exe");
        fs::write(
            &file,
            "\u{feff}{\n  \"mcpServers\": {\"other\": {\"command\": \"x\"}},\n  \"preferences\": {\"n\": 1.50}\n}",
        )
        .unwrap();
        assert!(claude_desktop(true, program, &file).unwrap());
        let written = fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert!(claude_desktop(true, program, &file).unwrap(), "already there");
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), written, "left alone");
        let v = Value::parse(&fs::read_to_string(&file).unwrap()).unwrap();
        let entry = v.get("mcpServers").unwrap().get("issai").unwrap();
        assert_eq!(entry.get("command").unwrap().as_str(), Some(r"C:\Program Files\issai\issai.exe"));
        assert_eq!(v.get("preferences").unwrap().compact(), r#"{"n":1.50}"#);
        assert!(claude_desktop(false, program, &file).unwrap());
        let v = Value::parse(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v.get("mcpServers").unwrap().compact(), r#"{"other":{"command":"x"}}"#);

        fs::write(&file, "{ not json").unwrap();
        assert!(claude_desktop(true, program, &file).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{ not json");
        fs::remove_file(&file).unwrap();
        assert!(!claude_desktop(false, program, &file).unwrap());
        assert!(!file.exists());
        assert!(claude_desktop(true, program, &file).unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }
}
