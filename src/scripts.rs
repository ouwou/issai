//! What programs that only run scripts are running. "python.exe" says nothing about what it does,
//! and two of them may have nothing to do with each other.

#[derive(Clone, Debug, PartialEq)]
pub enum Run {
    Script {
        /// Such as "Python".
        language: &'static str,
        /// What to call it: "rzip.py".
        title: String,
        /// As it was given, in lowercase with backslashes.
        path: String,
    },
    /// Does a part of what the process that started it does.
    Worker,
}

impl Run {
    /// Whether the path alone says which script it is. "main.py" may be any.
    pub fn is_certain(&self) -> bool {
        matches!(self, Run::Script { path, .. } if path.starts_with(r"\\") || path.as_bytes().get(1..3) == Some(br":\"))
    }
}

/// A program that runs scripts, and how it is told which.
struct Host {
    language: &'static str,
    /// Options that take the next word with them.
    with_value: &'static [&'static str],
    /// Options before the script.
    runs: &'static [&'static str],
    /// Options that come with code, or that start no script.
    no_script: &'static [&'static str],
    /// Words before the script that are not it.
    verbs: &'static [&'static str],
}

const PYTHON: Host = Host {
    language: "Python",
    with_value: &["-X", "-W", "--check-hash-based-pycs"],
    runs: &["-m"],
    no_script: &["-c"],
    verbs: &[],
};
const NODE: Host = Host {
    language: "Node.js",
    with_value: &["-r", "--require", "--import", "--loader", "--experimental-loader", "-C", "--conditions"],
    runs: &[],
    no_script: &["-e", "--eval", "-p", "--print", "-pe"],
    verbs: &[],
};
const DENO: Host = Host {
    language: "Deno",
    with_value: &["-c", "--config", "--import-map"],
    runs: &[],
    no_script: &["eval"],
    verbs: &["run", "serve", "task"],
};
const BUN: Host = Host {
    language: "Bun",
    with_value: &["-r", "--preload", "-c", "--config", "--cwd"],
    runs: &[],
    no_script: &["-e", "--eval", "-p", "--print"],
    verbs: &["run", "x"],
};
const JAVA: Host = Host {
    language: "Java",
    with_value: &[
        "-cp",
        "-classpath",
        "--class-path",
        "-p",
        "--module-path",
        "--add-modules",
        "--add-opens",
        "--add-exports",
        "--add-reads",
    ],
    runs: &["-jar", "-m", "--module"],
    no_script: &[],
    verbs: &[],
};
/// Its options have no case, and are in lowercase here.
const POWERSHELL: Host = Host {
    language: "PowerShell",
    with_value: &["-executionpolicy", "-ep", "-ex", "-windowstyle", "-w", "-version", "-inputformat", "-outputformat"],
    runs: &["-file", "-f"],
    no_script: &["-command", "-c", "-encodedcommand", "-enc", "-ec", "-e"],
    verbs: &[],
};
const WINDOWS_SCRIPT: Host =
    Host { language: "Windows Script", with_value: &[], runs: &[], no_script: &[], verbs: &[] };
const RUBY: Host =
    Host { language: "Ruby", with_value: &["-I", "-r", "-C"], runs: &[], no_script: &["-e"], verbs: &[] };
const PERL: Host =
    Host { language: "Perl", with_value: &["-I"], runs: &[], no_script: &["-e", "-E", "-ne", "-pe"], verbs: &[] };
const PHP: Host =
    Host { language: "PHP", with_value: &["-d", "-c"], runs: &["-f"], no_script: &["-r", "-S"], verbs: &[] };
const BASH: Host = Host {
    language: "Bash",
    with_value: &["-o", "-O", "--rcfile", "--init-file"],
    runs: &[],
    no_script: &["-c", "-lc", "-ic", "-lic", "-s"],
    verbs: &[],
};

fn host(file: &str) -> Option<&'static Host> {
    let file = file.to_lowercase();
    let stem = file.strip_suffix(".exe").unwrap_or(&file);
    Some(match stem {
        "py" | "pyw" => &PYTHON,
        // "python3.12", "pythonw".
        _ if stem
            .strip_prefix("python")
            .is_some_and(|v| v.chars().all(|c| matches!(c, '0'..='9' | '.' | 'w' | 't'))) =>
        {
            &PYTHON
        }
        "node" => &NODE,
        "deno" => &DENO,
        "bun" => &BUN,
        "java" | "javaw" => &JAVA,
        "powershell" | "pwsh" => &POWERSHELL,
        "wscript" | "cscript" => &WINDOWS_SCRIPT,
        "ruby" | "rubyw" => &RUBY,
        "perl" => &PERL,
        "php" => &PHP,
        "bash" | "sh" => &BASH,
        _ => return None,
    })
}

/// What follows the program itself.
pub fn arguments<'a>(command: &'a str, path: &str) -> &'a str {
    let command = command.trim_start();
    if let Some(rest) = command.strip_prefix('"') {
        return rest.split_once('"').map_or("", |(_, rest)| rest).trim();
    }
    // Without quotes, its path may have spaces all the same.
    match command.get(..path.len()) {
        Some(start) if !path.is_empty() && start.eq_ignore_ascii_case(path) => command[path.len()..].trim(),
        _ => command.split_once(char::is_whitespace).map_or("", |(_, rest)| rest).trim(),
    }
}

/// The first few, which is enough to find the script.
fn words(text: &str) -> Vec<String> {
    let (mut out, mut word) = (Vec::new(), String::new());
    let (mut quoted, mut any) = (false, false);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'"') => word.extend(chars.next()),
            '"' => (quoted, any) = (!quoted, true),
            c if c.is_whitespace() && !quoted => {
                if any || !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                    any = false;
                }
                if out.len() > 60 {
                    return out;
                }
            }
            c => word.push(c),
        }
    }
    if any || !word.is_empty() {
        out.push(word);
    }
    out
}

/// What a process with this file, path and command line runs, if that can be told.
pub fn run(file: &str, path: &str, command: &str) -> Option<Run> {
    let host = host(file)?;
    let mut words = words(arguments(command, path)).into_iter();
    let mut first = true;
    let script = loop {
        let word = words.next()?;
        let option = if host.language == POWERSHELL.language { word.to_lowercase() } else { word.clone() };
        let is = |all: &[&str]| all.contains(&option.as_str());
        if is(host.runs) {
            break words.next()?;
        }
        if is(host.no_script) {
            let code = words.next().unwrap_or_default();
            return (host.language == PYTHON.language && code.contains("from multiprocessing.")).then_some(Run::Worker);
        }
        if is(host.with_value) {
            words.next();
        } else if let Some(letters) = word.strip_prefix('-') {
            // Several in one, such as "-um".
            if host.language == PYTHON.language && letters.chars().all(|c| c.is_ascii_alphabetic()) {
                match letters.chars().last() {
                    Some('m') => break words.next()?,
                    Some('c') => return None,
                    _ => {}
                }
            }
        } else if !(first && is(host.verbs))
            && !(word.starts_with('@') && host.language == JAVA.language)
            && !(word.starts_with("//") && host.language == WINDOWS_SCRIPT.language)
        {
            break word;
        }
        first = false;
    };
    let path = script.replace('/', r"\");
    let title = title(&path);
    (!title.is_empty()).then(|| Run::Script { language: host.language, title, path: path.to_lowercase() })
}

/// The name of the file, with its folder where the name alone says little.
fn title(path: &str) -> String {
    const FILES: [&str; 8] = ["__main__", "main", "index", "app", "server", "cli", "run", "start"];
    const FOLDERS: [&str; 6] = ["dist", "build", "src", "bin", "lib", "out"];
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('\\').filter(|p| !p.is_empty() && *p != ".") {
        // Into a folder and out of it again.
        if part == ".." && parts.last().is_some_and(|p| *p != "..") {
            parts.pop();
        } else {
            parts.push(part);
        }
    }
    // A package is known by its own name, not by that of its first file.
    if let Some(at) = parts.iter().rposition(|p| p.eq_ignore_ascii_case("node_modules")) {
        match parts[at + 1..] {
            [scope, name, ..] if scope.starts_with('@') => return format!("{scope}/{name}"),
            [name, _, ..] => return name.to_string(),
            _ => {}
        }
    }
    let Some((file, folders)) = parts.split_last() else { return String::new() };
    let stem = file.rsplit_once('.').map_or(*file, |(s, _)| s).to_lowercase();
    let mut from = folders.len();
    if FILES.contains(&stem.as_str()) {
        let telling = folders.iter().rposition(|f| !FOLDERS.contains(&f.to_lowercase().as_str()));
        // A drive is no name.
        from = telling.filter(|&t| !folders[t].ends_with(':')).unwrap_or(from);
    }
    let shown = parts[from..].join(r"\");
    // Programs that are a script inside.
    let end = shown.len().saturating_sub(4);
    match shown.get(end..) {
        Some(e) if e.eq_ignore_ascii_case(".exe") => shown[..end].to_string(),
        _ => shown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(command: &str) -> String {
        let path = command.trim_start_matches('"').split(".exe").next().unwrap().to_string() + ".exe";
        let file = path.rsplit('\\').next().unwrap();
        match run(file, &path, command) {
            Some(Run::Script { language, title, .. }) => format!("{language}: {title}"),
            Some(Run::Worker) => "worker".into(),
            None => "-".into(),
        }
    }

    #[test]
    fn finds_the_script() {
        for (command, expected) in [
            (r"C:\Python313\python.exe rzip.py index", "Python: rzip.py"),
            (r"C:\Windows\py.exe -3.12 daemon.py", "Python: daemon.py"),
            (r#""C:\a b\python.exe" -X utf8 -u "D:\my tools\sort it.py" --x"#, "Python: sort it.py"),
            (r"C:\Program Files\Python\python.exe a.py", "Python: a.py"),
            (r"C:\python3.12.exe -um http.server 80", "Python: http.server"),
            (r#""C:\v\python.exe" "C:\v\Scripts\idalib-mcp.exe" --stdio"#, "Python: idalib-mcp"),
            (r"C:\python.exe H:\shop\main.py", r"Python: shop\main.py"),
            (r"C:\python.exe main.py", "Python: main.py"),
            (r"C:\python.exe C:\main.py", "Python: main.py"),
            (r#"C:\python.exe -c "print(1)""#, "-"),
            (r"C:\python.exe", "-"),
            (
                r#""C:\python.exe" "-c" "from multiprocessing.spawn import spawn_main; spawn_main(parent_pid=5)" "--x""#,
                "worker",
            ),
            (r#""C:\n\node.exe" --require a.js C:/x/server/dist/index.js"#, r"Node.js: server\dist\index.js"),
            (r"C:\node.exe C:\a\node_modules\@scope\tool\dist\index.js", "Node.js: @scope/tool"),
            (r"C:\node.exe C:\a\node_modules\vite\bin\vite.js --port 1", "Node.js: vite"),
            (r"C:\node.exe C:\a\node_modules\.bin\..\vite\bin\vite.js", "Node.js: vite"),
            (r"C:\node.exe ..\..\a.js", "Node.js: a.js"),
            (r#"C:\node.exe -e "1""#, "-"),
            (r"C:\bun.exe run dev", "Bun: dev"),
            (r"C:\javaw.exe -Xmx2G -cp a;b net.game.Main", "Java: net.game.Main"),
            (r"C:\java.exe -jar C:\s\paper.jar nogui", "Java: paper.jar"),
            (r"C:\powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\x\go.ps1", "PowerShell: go.ps1"),
            (r"C:\powershell.exe -NoProfile -EncodedCommand AAAA", "-"),
            (r"C:\wscript.exe //B C:\x\a.vbs", "Windows Script: a.vbs"),
            (r#"C:\bash.exe -c "ls""#, "-"),
            (r"C:\chrome.exe --type=renderer x.py", "-"),
        ] {
            assert_eq!(shown(command), expected, "{command}");
        }
    }

    #[test]
    fn knows_which_are_certain() {
        let certain = |c: &str| run("python.exe", "python.exe", c).unwrap().is_certain();
        assert!(
            certain(r"python.exe C:\a\b.py") && certain(r"python.exe \\nas\b.py") && certain("python.exe C:/a/b.py")
        );
        assert!(!certain("python.exe b.py") && !certain(r"python.exe tools\b.py") && !certain("python.exe -m pip"));
    }

    #[test]
    fn survives_odd_command_lines() {
        for c in [
            "",
            "\"",
            "\"\"",
            "python.exe \"",
            "python.exe \\",
            "python.exe .",
            "python.exe \"\"",
            "python.exe é\u{1F600}",
        ] {
            run("python.exe", "python.exe", c);
            run("python.exe", "", c);
        }
        assert_eq!(arguments("é.exe  a b", "x.exe"), "a b");
        assert_eq!(arguments("", "x.exe"), "");
    }
}
