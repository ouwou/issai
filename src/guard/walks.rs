//! Which folders a command would walk, as far as that can be told without running it.

use std::collections::HashMap;

use super::shell::{Dialect, Part, Step, Word, parse};

/// Stand for `*` and `?` in a path that is still to be filled in, as opposed to those in quotes.
const ANY: char = '\u{e000}';
const ONE: char = '\u{e001}';
/// Most values of a loop's variable that are followed.
const MAX_VALUES: usize = 32;
/// Searches no deeper than this are quick anywhere.
const SHALLOW: u32 = 2;
/// And down to here they see little of what there is.
const NEAR: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Lists files by name, size or date.
    Names,
    /// Reads files.
    Contents,
    /// Adds up sizes.
    Sizes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// `/` in Git Bash holds every drive.
    Everything,
    Folder(String),
    /// Those in a folder whose names match, with `*` and `?`.
    Matching(String, String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skips {
    Nothing,
    /// Some folders, such as those that Git ignores.
    Some,
    /// All but the first few levels.
    Most,
}

impl Skips {
    fn some(yes: bool) -> Self {
        if yes { Self::Some } else { Self::Nothing }
    }

    /// With folders no deeper than this. `None` if that is quick anywhere.
    fn below(depth: u32) -> Option<Self> {
        if depth <= SHALLOW {
            return None;
        }
        Some(if depth <= NEAR { Self::Most } else { Self::Some })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Walk {
    pub kind: Kind,
    /// What the command calls it.
    pub program: String,
    /// Those that are known.
    pub places: Vec<Place>,
    /// How much of what there is it may leave out on the way.
    pub skips: Skips,
    /// Reads only files with certain names.
    pub narrowed: bool,
    /// The same as a search for issai, without the folder, if it can be put that way.
    pub query: Option<String>,
}

impl Walk {
    fn new(kind: Kind, program: &str) -> Self {
        Self { kind, program: program.into(), places: Vec::new(), skips: Skips::Nothing, narrowed: false, query: None }
    }
}

pub struct Found {
    pub walks: Vec<Walk>,
    /// How many commands there are, with those joined by pipes counted once.
    pub commands: usize,
}

/// The walks in a command that starts in the folder `cwd`. None if it cannot be read.
pub fn find(command: &str, dialect: Dialect, cwd: &str) -> Found {
    let steps = parse(command, dialect).unwrap_or_default();
    let commands = steps.iter().filter(|s| matches!(s, Step::Run { piped: false, .. })).count();
    let mut scope = Scope { cwd: Some(cwd.replace('/', r"\")), variables: HashMap::new(), dialect };
    let mut outer = Vec::new();
    let mut walks = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        match step {
            Step::Open => outer.push(scope.clone()),
            Step::Close => scope = outer.pop().unwrap_or(scope),
            Step::Run { words, piped } => {
                if let Some(mut walk) = scope.run(words, *piped) {
                    if walk.kind == Kind::Names && steps.get(i + 1).is_some_and(adds_up_sizes) {
                        walk.kind = Kind::Sizes;
                    }
                    walks.push(walk);
                }
            }
        }
    }
    Found { walks, commands }
}

/// The walk of Claude's own Glob.
pub fn glob(pattern: &str, path: Option<&str>, cwd: &str) -> Found {
    let scope = Scope { cwd: Some(cwd.replace('/', r"\")), variables: HashMap::new(), dialect: Dialect::Bash };
    let pattern = pattern.replace('\\', "/");
    // It starts in the last folder that is spelled out.
    let first =
        pattern.split('/').take_while(|p| !p.contains(['*', '?', '[', '{'])).map(|p| p.len() + 1).sum::<usize>();
    let (folder, rest) = pattern.split_at_checked(first).unwrap_or((&pattern, ""));
    let base = scope.place(path.unwrap_or("."));
    let start = match base {
        Some(Place::Folder(base)) => {
            Scope { cwd: Some(base), ..scope }.place(if folder.is_empty() { "." } else { folder })
        }
        _ => None,
    };
    let mut walk = Walk::new(Kind::Names, "Glob");
    if rest.split('/').any(|p| p.contains("**")) {
        walk.places.extend(start);
    }
    walk.query = rest.strip_prefix("**/").and_then(|name| query(&[name.into()], vec!["file:".into()]));
    Found { walks: vec![walk], commands: 1 }
}

/// The walk of Claude's own Grep, which leaves out what Git ignores.
pub fn grep(path: Option<&str>, narrowed: bool, cwd: &str) -> Found {
    let scope = Scope { cwd: Some(cwd.replace('/', r"\")), variables: HashMap::new(), dialect: Dialect::Bash };
    let mut walk = Walk::new(Kind::Contents, "Grep");
    walk.places.extend(scope.place(path.unwrap_or(".")));
    walk.skips = Skips::Some;
    walk.narrowed = narrowed;
    Found { walks: vec![walk], commands: 1 }
}

/// Whether this is PowerShell adding up the sizes it is given.
fn adds_up_sizes(step: &Step) -> bool {
    let Step::Run { words, piped: true } = step else { return false };
    let has = |names: &[&str]| words.iter().filter_map(Word::text).any(|t| is_one_of(&t, names));
    has(&["Measure-Object", "measure"]) && has(&["Length"])
}

fn is_one_of(text: &str, names: &[&str]) -> bool {
    names.iter().any(|n| n.eq_ignore_ascii_case(text))
}

/// What a command starts with.
#[derive(Clone)]
struct Scope {
    /// `None` once it went somewhere unknown.
    cwd: Option<String>,
    /// What each may be: several values in a loop, `None` if not known.
    variables: HashMap<String, Option<Vec<String>>>,
    dialect: Dialect,
}

impl Scope {
    fn is_bash(&self) -> bool {
        self.dialect == Dialect::Bash
    }

    /// Takes a command into account, and tells what it walks.
    fn run(&mut self, words: &[Word], piped: bool) -> Option<Walk> {
        let words = if self.is_bash() { self.after_prefixes(words)? } else { self.after_assignment(words)? };
        let (first, rest) = words.split_first()?;
        let program = first.text()?.to_lowercase();
        let program = program.rsplit(['/', '\\']).next()?.trim_end_matches(".exe").to_string();
        match program.as_str() {
            "cd" | "pushd" | "chdir" | "set-location" | "push-location" | "sl" => {
                let target = rest.iter().find(|w| w.text().is_none_or(|t| !t.starts_with('-')));
                let to = match target {
                    Some(w) => match self.places(w).as_deref() {
                        Some([Place::Folder(f)]) => Some(f.clone()),
                        _ => None,
                    },
                    None => self.is_bash().then(home).flatten(),
                };
                self.cwd = to;
                None
            }
            "popd" | "pop-location" => {
                self.cwd = None;
                None
            }
            "find" if self.is_bash() => self.find(rest),
            "du" if self.is_bash() => self.du(rest),
            "grep" | "egrep" | "fgrep" => self.grep(&program, rest),
            "rg" | "fd" => self.quick(&program, rest, piped),
            "ls" if self.is_bash() => self.ls(rest),
            "get-childitem" | "gci" | "ls" | "dir" if !self.is_bash() => self.get_child_item(first, rest),
            _ => None,
        }
    }

    // ---- what stands before a command

    fn after_prefixes<'a>(&mut self, mut words: &'a [Word]) -> Option<&'a [Word]> {
        const KEYWORDS: [&str; 16] = [
            "if", "then", "do", "else", "elif", "while", "until", "!", "{", "time", "sudo", "nohup", "command", "exec",
            "export", "local",
        ];
        loop {
            let first = words.first()?;
            if let Some((name, value)) = assignment(first) {
                let value = self.values(&value);
                self.variables.insert(name, value);
                words = &words[1..];
                continue;
            }
            let Some(text) = first.text() else { return Some(words) };
            match text.as_str() {
                "for" | "select" => {
                    let name = words.get(1)?.text()?;
                    self.set_loop(name, words.get(3..).unwrap_or_default());
                    return None;
                }
                "read" | "mapfile" | "readarray" => {
                    words.iter().filter_map(Word::text).for_each(|n| _ = self.variables.insert(n, None));
                    return None;
                }
                "nice" | "timeout" | "env" | "stdbuf" => {
                    words = &words[1..];
                    while let Some(option) = words.first().and_then(Word::text).filter(|t| t.starts_with('-')) {
                        let takes_value = ["-n", "-k", "-s", "-u"].contains(&option.as_str());
                        words = words.get(1 + takes_value as usize..)?;
                    }
                    if text == "timeout" {
                        words = words.get(1..)?;
                    }
                }
                t if KEYWORDS.contains(&t) => words = &words[1..],
                _ => return Some(words),
            }
        }
    }

    fn after_assignment<'a>(&mut self, words: &'a [Word]) -> Option<&'a [Word]> {
        let [Word { parts, .. }, sign, value @ ..] = words else { return Some(words) };
        let [Part::Var(name), more @ ..] = &parts[..] else { return Some(words) };
        let name = name.to_lowercase();
        match sign.text()?.as_str() {
            "=" if more.is_empty() => {
                let one = value.len() == 1 || value.iter().skip(1).all(|w| w.joined);
                let known = if one { self.all_values(value) } else { None };
                self.variables.insert(name, known);
                Some(value)
            }
            "=" => {
                self.variables.insert(name, None);
                Some(value)
            }
            "in" => {
                self.set_loop(name, value);
                None
            }
            _ => None,
        }
    }

    fn set_loop(&mut self, name: String, words: &[Word]) {
        // Names that match a pattern are not looked up.
        let values = self.all_values(words).filter(|v| !v.iter().any(|v| v.contains([ANY, ONE])));
        self.variables.insert(name, values);
    }

    // ---- what words stand for

    fn all_values(&self, words: &[Word]) -> Option<Vec<String>> {
        let all: Option<Vec<_>> = words.iter().map(|w| self.values(w)).collect();
        all.map(|v| v.concat()).filter(|v| v.len() <= MAX_VALUES)
    }

    /// `None` if it is not known.
    fn values(&self, word: &Word) -> Option<Vec<String>> {
        let mut all = vec![String::new()];
        for part in &word.parts {
            let next = match part {
                Part::Text(t) => vec![t.clone()],
                Part::Glob('*') => vec![ANY.into()],
                Part::Glob('?') => vec![ONE.into()],
                Part::Home => vec![home()?],
                Part::Env(name) => vec![std::env::var(name).ok()?],
                Part::Var(name) => self.variable(name)?,
                Part::Glob(_) | Part::Unknown => return None,
            };
            if all.len() * next.len() > MAX_VALUES {
                return None;
            }
            all = all.iter().flat_map(|a| next.iter().map(move |n| format!("{a}{n}"))).collect();
        }
        Some(all)
    }

    fn variable(&self, name: &str) -> Option<Vec<String>> {
        let bash = self.is_bash();
        let key = if bash { name.to_string() } else { name.to_lowercase() };
        match self.variables.get(&key) {
            Some(values) => values.clone(),
            None if key.eq_ignore_ascii_case("home") => Some(vec![home()?]),
            // Git Bash calls it that, whatever Windows does.
            None if bash && ["TEMP", "TMP", "TMPDIR"].contains(&name) => Some(vec!["/tmp".into()]),
            None if bash => Some(vec![std::env::var(name).ok()?]),
            None => None,
        }
    }

    fn places(&self, word: &Word) -> Option<Vec<Place>> {
        self.values(word)?.iter().map(|v| self.place(v)).collect()
    }

    fn known_places(&self, words: &[Word]) -> Vec<Place> {
        words.iter().filter_map(|w| self.places(w)).flatten().collect()
    }

    fn place(&self, path: &str) -> Option<Place> {
        let mut path = path.replace('/', r"\");
        if !self.is_bash() {
            // There, quotes make no difference to these.
            path = path.replace('*', &ANY.to_string()).replace('?', &ONE.to_string());
        } else if path == r"\" {
            return Some(Place::Everything);
        } else if path.starts_with(r"\\") {
            return None;
        } else if let Some(rest) = path.strip_prefix('\\') {
            let (first, rest) = rest.split_once('\\').unwrap_or((rest, ""));
            path = match first {
                "tmp" => format!(r"{}\{rest}", std::env::temp_dir().display()),
                d if d.len() == 1 && d.as_bytes()[0].is_ascii_alphabetic() => format!(r"{d}:\{rest}"),
                // Folders of Git itself.
                _ => return None,
            };
        }
        let drive = |p: &str| p.as_bytes().get(1) == Some(&b':') && p.as_bytes()[0].is_ascii_alphabetic();
        let full = match drive(&path) {
            true => path,
            false if path.starts_with(r"\\") => return None,
            false if path.starts_with('\\') => self.cwd.as_ref()?.get(..2)?.to_string() + &path,
            false => format!(r"{}\{path}", self.cwd.as_ref()?),
        };
        if !drive(&full) {
            return None;
        }
        let mut parts: Vec<&str> = Vec::new();
        for part in full[2..].split('\\') {
            match part {
                "" | "." => {}
                ".." => _ = parts.pop(),
                _ => parts.push(part),
            }
        }
        let root = full[..1].to_uppercase() + r":\";
        let is_pattern = |p: &&str| p.contains([ANY, ONE]);
        match parts.iter().position(is_pattern) {
            None => Some(Place::Folder(root + &parts.join(r"\"))),
            // Which folders those are would take a search of its own.
            Some(at) if at + 1 < parts.len() => None,
            Some(at) => {
                let folder = root + &parts[..at].join(r"\");
                let pattern = parts[at].replace(ANY, "*").replace(ONE, "?");
                Some(if pattern == "*" { Place::Folder(folder) } else { Place::Matching(folder, pattern) })
            }
        }
    }

    // ---- the programs

    fn find(&self, words: &[Word]) -> Option<Walk> {
        let starts = |w: &Word, with: &[char]| w.text().is_some_and(|t| t.starts_with(with));
        let words = &words
            [words.iter().take_while(|w| w.text().is_some_and(|t| t.len() == 2 && "-L-H-P".contains(&t))).count()..];
        let paths = words.iter().take_while(|w| !starts(w, &['-', '!', '('])).count();
        let (paths, tests) = words.split_at(paths);
        // Another program of that name, which comes with Windows.
        if paths.first().is_some_and(|w| {
            w.text().is_some_and(|t| ["/c", "/i", "/v", "/n"].contains(&t.as_str())) && paths.len() > 1
        }) {
            return None;
        }
        let mut walk = Walk::new(Kind::Names, "find");
        walk.places = if paths.is_empty() { self.place(".").into_iter().collect() } else { self.known_places(paths) };
        let has = |name: &str| tests.iter().any(|w| w.text().as_deref() == Some(name));
        if let Some(at) = tests.iter().position(|w| w.text().as_deref() == Some("-maxdepth")) {
            walk.skips = Skips::below(tests.get(at + 1)?.text()?.parse().ok()?)?;
        }
        if walk.skips == Skips::Nothing && has("-prune") {
            walk.skips = Skips::Some;
        }
        walk.query = find_query(tests);
        Some(walk)
    }

    fn du(&self, words: &[Word]) -> Option<Walk> {
        let mut walk = Walk::new(Kind::Sizes, "du");
        let paths = arguments(words, "dtBX", &["--max-depth", "--threshold", "--exclude", "--block-size"]);
        walk.places = if paths.is_empty() { self.place(".").into_iter().collect() } else { self.known_places(&paths) };
        Some(walk)
    }

    fn grep(&self, program: &str, words: &[Word]) -> Option<Walk> {
        const VALUES: &str = "efmABCdD";
        let options: Vec<String> = words.iter().filter_map(Word::text).filter(|t| t.starts_with('-')).collect();
        let short = |c: char| options.iter().any(|o| has_short(o, c, VALUES));
        if !short('r') && !short('R') && !options.iter().any(|o| o.ends_with("-recursive")) {
            return None;
        }
        let long = |name: &str| options.iter().any(|o| o.starts_with(name));
        let mut walk = Walk::new(Kind::Contents, &format!("{program} -r"));
        walk.skips = Skips::some(long("--exclude-dir"));
        walk.narrowed = long("--include");
        let paths = arguments(words, VALUES, &["--include", "--exclude", "--exclude-dir", "--regexp", "--file"]);
        let has_pattern = short('e') || short('f') || long("--regexp") || long("--file");
        let paths = if has_pattern { &paths[..] } else { paths.get(1..)? };
        walk.places = if paths.is_empty() { self.place(".").into_iter().collect() } else { self.known_places(paths) };
        Some(walk)
    }

    /// rg and fd, which leave out what Git ignores.
    fn quick(&self, program: &str, words: &[Word], piped: bool) -> Option<Walk> {
        let is_rg = program == "rg";
        let options: Vec<String> = words.iter().filter_map(Word::text).filter(|t| t.starts_with('-')).collect();
        let has = |name: &str| options.iter().any(|o| o == name);
        let values = if is_rg { "efgtTABCmjMdr" } else { "detESoxXjc" };
        let long: &[&str] = &[
            "--glob",
            "--iglob",
            "--type",
            "--type-not",
            "--regexp",
            "--file",
            "--max-count",
            "--max-depth",
            "--context",
            "--after-context",
            "--before-context",
            "--threads",
            "--sort",
            "--sortr",
            "--color",
            "--extension",
            "--exclude",
            "--exec",
            "--exec-batch",
            "--replace",
        ];
        let paths = arguments(words, values, long);
        let short = |c: char| options.iter().any(|o| has_short(o, c, values));
        let has_pattern = is_rg && (has("--files") || short('e') || short('f') || has("--regexp") || has("--file"));
        let paths = if has_pattern { &paths[..] } else { paths.get(1..).unwrap_or_default() };
        // Without a folder, rg reads what it is given.
        if paths.is_empty() && is_rg && piped {
            return None;
        }
        let mut walk = Walk::new(if is_rg && !has("--files") { Kind::Contents } else { Kind::Names }, program);
        let ignores =
            !options.iter().any(|o| o.starts_with("-u") || o.starts_with("--no-ignore")) || has("--max-depth");
        walk.skips = Skips::some(ignores);
        walk.narrowed = short('g') || short('t') || has("--glob") || has("--type");
        walk.places = if paths.is_empty() { self.place(".").into_iter().collect() } else { self.known_places(paths) };
        Some(walk)
    }

    fn ls(&self, words: &[Word]) -> Option<Walk> {
        let is_recursive = |t: &String| t == "--recursive" || has_short(t, 'R', "IwT");
        words.iter().filter_map(Word::text).find(is_recursive)?;
        let mut walk = Walk::new(Kind::Names, "ls -R");
        let paths = arguments(words, "IwT", &[]);
        walk.places = if paths.is_empty() { self.place(".").into_iter().collect() } else { self.known_places(&paths) };
        Some(walk)
    }

    fn get_child_item(&self, program: &Word, words: &[Word]) -> Option<Walk> {
        const SWITCHES: [&str; 10] = [
            "-force",
            "-name",
            "-file",
            "-directory",
            "-hidden",
            "-readonly",
            "-system",
            "-followsymlink",
            "-ad",
            "-af",
        ];
        let mut walk = Walk::new(Kind::Names, &format!("{} -Recurse", program.text()?));
        let mut recursive = false;
        let mut plain = true;
        let (mut paths, mut names, mut terms) = (Vec::new(), Vec::new(), Vec::new());
        let mut positional = 0;
        let mut at = 0;
        while at < words.len() {
            // With what a comma joins to it.
            let list =
                |from: usize| 1 + words.get(from + 1..).unwrap_or_default().iter().take_while(|w| w.joined).count();
            let option = words[at].text().map(|t| t.to_lowercase()).filter(|t| t.starts_with('-'));
            let Some(option) = option else {
                let length = list(at);
                match positional {
                    0 => paths.extend(&words[at..at + length]),
                    1 => names.extend(words[at].text()),
                    _ => plain = false,
                }
                positional += 1;
                at += length;
                continue;
            };
            at += 1;
            if option.len() >= 2 && "-recurse".starts_with(&option) {
                recursive = true;
                continue;
            }
            if SWITCHES.contains(&option.as_str()) {
                match option.as_str() {
                    "-file" | "-af" => terms.push("file:".to_string()),
                    "-directory" | "-ad" => terms.push("folder:".to_string()),
                    "-force" | "-name" => {}
                    _ => plain = false,
                }
                continue;
            }
            let length = if at < words.len() { list(at) } else { 0 };
            let value = &words[at..at + length];
            at += length;
            match option.as_str() {
                "-path" | "-literalpath" | "-lp" => {
                    paths.extend(value);
                    positional += 1;
                }
                "-filter" | "-include" => names.extend(value.iter().filter_map(Word::text)),
                "-depth" => {
                    walk.skips = Skips::below(value.first()?.text()?.parse().ok()?)?;
                    recursive = true;
                    plain = false;
                }
                "-erroraction" | "-ea" | "-errorvariable" | "-ev" => {}
                _ => plain = false,
            }
        }
        if !recursive {
            return None;
        }
        let places = if paths.is_empty() {
            self.place(".").into_iter().collect()
        } else {
            paths.into_iter().filter_map(|w| self.places(w)).flatten().collect::<Vec<_>>()
        };
        for place in places {
            // A pattern at the end says what to list, wherever it is.
            walk.places.push(match place {
                Place::Matching(folder, pattern) => {
                    names.push(pattern);
                    Place::Folder(folder)
                }
                place => place,
            });
        }
        walk.query = plain.then(|| query(&names, terms)).flatten();
        Some(walk)
    }
}

fn home() -> Option<String> {
    std::env::var("USERPROFILE").ok()
}

/// `NAME=value` before or instead of a command in Bash.
fn assignment(word: &Word) -> Option<(String, Word)> {
    let Some(Part::Text(first)) = word.parts.first() else { return None };
    let (name, rest) = first.split_once('=')?;
    let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid || name.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let mut value = word.clone();
    value.parts[0] = Part::Text(rest.into());
    Some((name.into(), value))
}

/// Whether an option such as `-rn` contains a letter, and not as part of the value of another.
fn has_short(option: &str, letter: char, with_value: &str) -> bool {
    let Some(letters) = option.strip_prefix('-').filter(|l| !l.starts_with('-')) else { return false };
    let own = letters.find(|c| with_value.contains(c)).map_or(letters, |at| &letters[..=at]);
    own.contains(letter)
}

/// What is no option, nor the value of one.
fn arguments(words: &[Word], short_with_value: &str, long_with_value: &[&str]) -> Vec<Word> {
    let mut out = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.text().filter(|t| t.starts_with('-') && t.len() > 1) {
            None => out.push(word.clone()),
            Some(t) if t == "--" => {
                out.extend(words.cloned());
                break;
            }
            Some(t) => {
                let last = t.chars().last().unwrap_or('-');
                let takes_next = match t.starts_with("--") {
                    true => long_with_value.contains(&t.as_str()),
                    false => {
                        short_with_value.contains(last)
                            && !t[1..t.len() - last.len_utf8()].contains(|c| short_with_value.contains(c))
                    }
                };
                if takes_next {
                    words.next();
                }
            }
        }
    }
    out
}

/// A search for any of the names that meets all the terms. `None` if that is not possible, or would
/// list everything.
fn query(names: &[String], terms: Vec<String>) -> Option<String> {
    let name = |n: &String| {
        let odd = n.is_empty() || n.contains(['"', '[', ']', '{', '}', '<', '>', '|', '\\', '/']);
        let term = if n.contains(['*', '?']) { n.clone() } else { format!("exact:{n}") };
        (!odd).then(|| if term.contains(' ') { format!("\"{term}\"") } else { term })
    };
    let names: Vec<String> = names.iter().map(name).collect::<Option<_>>()?;
    let names = match &names[..] {
        [] => None,
        [one] => Some(one.clone()),
        many => Some(format!("<{}>", many.join("|"))),
    };
    // Everything there is would be no answer.
    if names.as_deref().is_none_or(|n| n.trim_matches('*').is_empty())
        && terms.iter().all(|t| t == "file:" || t == "folder:")
    {
        return None;
    }
    Some(names.into_iter().chain(terms).collect::<Vec<_>>().join(" "))
}

/// The tests of `find` as a search, if all of them can be put that way.
fn find_query(tests: &[Word]) -> Option<String> {
    let words: Vec<String> = tests.iter().map(Word::text).collect::<Option<_>>()?;
    let (mut names, mut terms) = (Vec::new(), Vec::new());
    let (mut not, mut either) = (false, false);
    let mut words = words.iter().map(String::as_str);
    while let Some(word) = words.next() {
        match word {
            "!" | "-not" => {
                not = true;
                continue;
            }
            "-o" | "-or" => either = true,
            "(" | ")" | "-a" | "-and" | "-print" => {}
            "-name" | "-iname" if not => terms.push(format!("!{}", query(&[words.next()?.into()], Vec::new())?)),
            "-name" | "-iname" => names.push(words.next()?.to_string()),
            "-path" | "-ipath" | "-wholename" if not => {
                let inner = words.next()?.trim_start_matches('.').trim_matches('*').replace('/', r"\");
                if inner.is_empty() || inner.contains(['*', '?', '[', ' ', '"']) {
                    return None;
                }
                terms.push(format!("!path:{inner}"));
            }
            "-type" if !not => match words.next()? {
                "f" => terms.push("file:".into()),
                "d" => terms.push("folder:".into()),
                _ => return None,
            },
            "-size" if !not => {
                let value = words.next()?;
                let unit = match value.chars().last()? {
                    'c' => "",
                    'k' => "kb",
                    'M' => "mb",
                    'G' => "gb",
                    _ => return None,
                };
                let amount = value[..value.len() - 1].strip_prefix('+')?.parse::<u64>().ok()?;
                terms.push(format!("size:>{amount}{unit}"));
            }
            _ => return None,
        }
        not = false;
    }
    // One of two names is easily said; anything else would need more care.
    if either && (names.len() < 2 || terms.iter().any(|t| t.starts_with(['!', 's']))) {
        return None;
    }
    if !either && names.len() > 1 {
        return None;
    }
    query(&names, terms)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CWD: &str = r"H:\repo\x";

    fn bash(command: &str) -> Vec<Walk> {
        find(command, Dialect::Bash, CWD).walks
    }

    fn folders(walks: &[Walk]) -> String {
        let place = |p: &Place| match p {
            Place::Everything => "/".to_string(),
            Place::Folder(f) => f.clone(),
            Place::Matching(f, p) => format!("{f}|{p}"),
        };
        walks.iter().flat_map(|w| &w.places).map(place).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn knows_where_a_command_is() {
        for (command, expected) in [
            ("find . -name a", r"H:\repo\x"),
            ("find", r"H:\repo\x"),
            ("cd /c/a && find ../b c", r"C:\b C:\a\c"),
            ("(cd /c/a; ls); find b", r"H:\repo\x\b"),
            ("cd \"$(git rev-parse x)\" && find .", ""),
            ("cd $NOT_SET_ANYWHERE; du /c/q", r"C:\q"),
            ("S=C:/a/b; D=$S/c; du -sh $D \"$S\"", r"C:\a\b\c C:\a\b"),
            ("for d in a /c/b; do du -s $d; done", r"H:\repo\x\a C:\b"),
            ("for d in */; do du -s $d; done", ""),
            ("du -sh build-* /c/* a/*/b", r"H:\repo\x|build-* C:\"),
            ("X=$(find /c/a -name b); echo \"$(du -s /h)\"", r"C:\a H:\"),
            ("find / -name a", "/"),
            ("nice -n 15 timeout 5 find /c/a", r"C:\a"),
            ("if ! find /c/a; then ls -laR b; fi", r"C:\a H:\repo\x\b"),
            ("find /usr/share //server/x", ""),
        ] {
            assert_eq!(folders(&bash(command)), expected, "{command}");
        }
    }

    #[test]
    fn leaves_alone_what_does_not_walk() {
        for command in [
            "find / -maxdepth 1 -name a",
            "cargo test 2>&1 | grep find",
            "ls -la /c",
            "grep -n \"find /\" a.txt",
            "git log --grep find /",
            "cat > a.py <<'EOF'\nfind / -name x\ndu -sh /\nEOF",
            "python -c 'find /'",
            "cat a | rg foo",
            "find /c \"Building CXX\"",
            "echo find /",
            "grep -e r /c",
        ] {
            assert_eq!(bash(command), [], "{command}");
        }
    }

    #[test]
    fn reads_the_ways_to_search_text() {
        let one = |command: &str| {
            let w = bash(command).remove(0);
            (folders(std::slice::from_ref(&w)), w.kind, w.skips, w.narrowed)
        };
        let here = CWD.to_string();
        assert_eq!(one("grep -rn foo"), (here.clone(), Kind::Contents, Skips::Nothing, false));
        assert_eq!(one("grep -rnA 3 foo a"), (here.clone() + r"\a", Kind::Contents, Skips::Nothing, false));
        assert_eq!(
            one("grep -r --include=*.rs -e foo a"),
            (here.clone() + r"\a", Kind::Contents, Skips::Nothing, true)
        );
        assert_eq!(one("egrep -R --exclude-dir=.git foo /c/"), (r"C:\".into(), Kind::Contents, Skips::Some, false));
        assert_eq!(one("rg -t rust foo /c/a"), (r"C:\a".into(), Kind::Contents, Skips::Some, true));
        assert_eq!(one("rg -uu foo"), (here.clone(), Kind::Contents, Skips::Nothing, false));
        assert_eq!(one("rg --files /c"), (r"C:\".into(), Kind::Names, Skips::Some, false));
        assert_eq!(one("fd -e rs foo /c"), (r"C:\".into(), Kind::Names, Skips::Some, false));
        assert_eq!(one("find . -name .git -prune -o -print"), (here, Kind::Names, Skips::Some, false));
        assert_eq!(one("find /c -maxdepth 4 -name a").2, Skips::Most);
        assert_eq!(one("find /c -name a -maxdepth 5").2, Skips::Some);
    }

    #[test]
    fn puts_lookups_as_searches() {
        for (command, expected) in [
            ("find . -name a.txt", Some("exact:a.txt")),
            ("find . -type f -iname '*.rs' 2>/dev/null", Some("*.rs file:")),
            ("find . \\( -name '*.a' -o -name b \\) -type f", Some("<*.a|exact:b> file:")),
            ("find . -size +50M -not -path '*/.git/*'", Some(r"size:>50mb !path:\.git\")),
            ("find . -name 'a b*'", Some("\"a b*\"")),
            ("find . -type d", None),
            ("find . -type f -name '*'", None),
            ("find . -name a -mtime -2", None),
            ("find . -name a -exec rm {} +", None),
            ("find . -name \"$x\"", None),
            ("find . -name '[ab]*'", None),
            ("find . -name a -o -size +1M", None),
        ] {
            assert_eq!(bash(command)[0].query.as_deref(), expected, "{command}");
        }
    }

    #[test]
    fn reads_powershell() {
        let ask = |command: &str| {
            let walks = find(command, Dialect::PowerShell, CWD).walks;
            (folders(&walks), walks.first().map(|w| w.kind), walks.first().and_then(|w| w.query.clone()))
        };
        let names = Some(Kind::Names);
        assert_eq!(
            ask(r"Get-ChildItem C:\ -Recurse -Filter *.dll -EA 0"),
            (r"C:\".into(), names, Some("*.dll".into()))
        );
        assert_eq!(
            ask(r"$f = gci 'C:\a b\*.rs', H:\q -r -File"),
            (r"C:\a b H:\q".into(), names, Some("*.rs file:".into()))
        );
        assert_eq!(ask(r"cd C:\a; ls -Recurse b x.txt"), (r"C:\a\b".into(), names, Some("exact:x.txt".into())));
        assert_eq!(ask(r"$S='C:\a'; ls -Path $s\b -Recurse -Attributes ReparsePoint"), (r"C:\a\b".into(), names, None));
        assert_eq!(ask(r"foreach ($p in 'a','C:\b') { ls $p -Recurse }"), (r"H:\repo\x\a C:\b".into(), names, None));
        assert_eq!(ask(r"(ls C:\a -r -File | Measure-Object Length -Sum).Sum/1GB").1, Some(Kind::Sizes));
        for command in [r"ls C:\", r"ls C:\ -Recurse -Depth 1", "ls -Name", "find /", "$t = @'\nls C:\\ -Recurse\n'@"] {
            assert_eq!(ask(command).1, None, "{command}");
        }
    }

    #[test]
    fn counts_what_else_is_lost() {
        assert_eq!(find("find / | head", Dialect::Bash, CWD).commands, 1);
        assert_eq!(find("git pull && find / | head; ls", Dialect::Bash, CWD).commands, 3);
        assert_eq!(find("echo 'a", Dialect::Bash, CWD).commands, 0);
    }
}
