//! What can be typed in the search box of the Task Manager, such as `chrome cpu:>5`.

use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Is {
    Above,
    AtLeast,
    Below,
    AtMost,
}

#[derive(Clone, Debug, PartialEq)]
enum Term {
    /// Lowercase, anywhere in the name, title, command line or services.
    Text(String),
    Cpu(Is, f64),
    Gpu(Is, f64),
    Memory(Is, f64),
    InRam(Is, f64),
    Disk(Is, f64),
    Pid(u32),
    Port(u16),
    Using,
    /// Lowercase, in what started it.
    By(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    /// Each with whether it must not match.
    terms: Vec<(bool, Term)>,
    /// The file or folder whose users are wanted.
    pub using: Option<String>,
    /// What was typed that means nothing.
    pub problem: Option<String>,
}

/// What a query is matched with: a process, or all of an app's together.
pub struct Facts<'a> {
    /// Lowercase.
    pub texts: &'a [&'a str],
    pub cpu: f64,
    pub gpu: f64,
    pub memory: u64,
    pub in_ram: u64,
    pub disk: u64,
    pub pids: &'a [u32],
    /// What started them.
    pub by: &'a [&'a str],
    pub ports: &'a HashSet<(u16, u32)>,
    pub uses: bool,
}

/// Splits at spaces outside quotes, and drops the quotes.
fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => out.push(std::mem::take(&mut word)),
            c => word.push(c),
        }
    }
    out.push(word);
    out.retain(|w| !w.is_empty());
    out
}

/// A comparison with a number, in bytes when it has a unit. `usual` is the unit when it has none.
fn amount(text: &str, usual: f64) -> Option<(Is, f64)> {
    let (is, rest) = [(">=", Is::AtLeast), ("<=", Is::AtMost), (">", Is::Above), ("<", Is::Below), ("", Is::AtLeast)]
        .into_iter()
        .find_map(|(sign, is)| Some((is, text.strip_prefix(sign)?)))?;
    let rest = rest.trim_end_matches("/s").trim_end_matches('%');
    let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(rest.len());
    let unit = match rest[digits..].to_ascii_lowercase().as_str() {
        "" => usual,
        "b" => 1.0,
        "k" | "kb" => 1024.0,
        "m" | "mb" => 1048576.0,
        "g" | "gb" => 1073741824.0,
        _ => return None,
    };
    Some((is, rest[..digits].parse::<f64>().ok()? * unit))
}

impl Is {
    fn so(self, value: f64, than: f64) -> bool {
        match self {
            Is::Above => value > than,
            Is::AtLeast => value >= than,
            Is::Below => value < than,
            Is::AtMost => value <= than,
        }
    }
}

impl Query {
    pub fn parse(text: &str) -> Self {
        const MB: f64 = 1048576.0;
        let mut q = Query::default();
        for word in words(text) {
            let (not, body) = match word.strip_prefix('!') {
                Some(rest) if !rest.is_empty() => (true, rest),
                _ => (false, word.as_str()),
            };
            let term = match body.split_once(':').map(|(k, v)| (k.to_ascii_lowercase(), v)) {
                Some((key, value)) => {
                    let term = match key.as_str() {
                        "cpu" => amount(value, 1.0).map(|(is, n)| Term::Cpu(is, n)),
                        "gpu" => amount(value, 1.0).map(|(is, n)| Term::Gpu(is, n)),
                        "mem" | "memory" => amount(value, MB).map(|(is, n)| Term::Memory(is, n)),
                        "ram" => amount(value, MB).map(|(is, n)| Term::InRam(is, n)),
                        "disk" | "io" => amount(value, MB).map(|(is, n)| Term::Disk(is, n)),
                        "pid" => value.parse().ok().map(Term::Pid),
                        "port" => value.parse().ok().map(Term::Port),
                        "using" => (!value.is_empty()).then(|| {
                            let path = value.replace('/', "\\");
                            // `C:\dir\` is `C:\dir`, but `C:\` is the drive.
                            let short = path.trim_end_matches('\\');
                            q.using = Some(if short.ends_with(':') { format!(r"{short}\") } else { short.to_string() });
                            Term::Using
                        }),
                        "by" => (!value.is_empty()).then(|| Term::By(value.to_lowercase())),
                        // Part of a path, for one.
                        _ => Some(Term::Text(body.to_lowercase())),
                    };
                    match term {
                        Some(t) => t,
                        None => {
                            // Still being typed.
                            if !value.trim_start_matches(['<', '>', '=']).is_empty() {
                                q.problem = Some(format!("\"{word}\" was not understood"));
                            }
                            continue;
                        }
                    }
                }
                None => Term::Text(body.to_lowercase()),
            };
            q.terms.push((not, term));
        }
        q
    }

    /// Whether it leaves nothing out.
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn wants_ports(&self) -> bool {
        self.terms.iter().any(|(_, t)| matches!(t, Term::Port(_)))
    }

    pub fn matches(&self, f: &Facts) -> bool {
        self.terms.iter().all(|(not, term)| {
            let yes = match term {
                Term::Text(t) => {
                    f.texts.iter().any(|text| text.contains(t)) || t.parse::<u32>().is_ok_and(|n| f.pids.contains(&n))
                }
                Term::Cpu(is, n) => is.so(f.cpu, *n),
                Term::Gpu(is, n) => is.so(f.gpu, *n),
                Term::Memory(is, n) => is.so(f.memory as f64, *n),
                Term::InRam(is, n) => is.so(f.in_ram as f64, *n),
                Term::Disk(is, n) => is.so(f.disk as f64, *n),
                Term::Pid(n) => f.pids.contains(n),
                Term::Port(n) => f.pids.iter().any(|&p| f.ports.contains(&(*n, p))),
                Term::Using => f.uses,
                Term::By(t) => f.by.iter().any(|by| by.to_lowercase().contains(t)),
            };
            yes != *not
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(query: &str) -> bool {
        Query::parse(query).matches(&Facts {
            texts: &["google chrome", r"c:\program files\google\chrome.exe --type=renderer"],
            cpu: 12.5,
            gpu: 30.0,
            memory: 600 << 20,
            in_ram: 100 << 20,
            disk: 2 << 20,
            pids: &[1234],
            by: &[r"Claude in H:\x"],
            ports: &HashSet::from([(3000, 1234), (80, 4)]),
            uses: true,
        })
    }

    #[test]
    fn finds_what_was_asked() {
        for q in [
            "",
            "Chrome",
            "chrome google",
            "\"google chrome\"",
            "1234",
            "pid:1234",
            "port:3000",
            "cpu:>5",
            "cpu:12.5",
            "cpu:<=12.5%",
            "mem:>500",
            "mem:>0.5gb",
            "ram:<0.5gb",
            "disk:>1mb/s",
            "!firefox",
            "!cpu:>50 chrome",
            "gpu:>20",
            r"using:C:\x",
            r"c:\program",
            "--type=renderer",
            "by:claude",
            "by:",
            "cpu:",
            "cpu:>",
        ] {
            assert!(matches(q), "{q}");
        }
        for q in [
            "firefox",
            "chrome firefox",
            "123",
            "pid:123",
            "port:80",
            "cpu:>12.5",
            "mem:>1gb",
            "ram:>500",
            "!chrome",
            "disk:<1",
            "by:chrome",
        ] {
            assert!(!matches(q), "{q}");
        }
    }

    #[test]
    fn reads_paths() {
        for (text, path) in [
            (r#"using:"C:\Program Files\x" chrome"#, r"C:\Program Files\x"),
            (r"using:D:\work\", r"D:\work"),
            ("using:d:/work", r"d:\work"),
            (r"using:D:\", r"D:\"),
            ("using:D:", r"D:\"),
        ] {
            assert_eq!(Query::parse(text).using.as_deref(), Some(path), "{text}");
        }
        assert_eq!(Query::parse("using:").using, None);
    }

    #[test]
    fn says_what_means_nothing() {
        assert_eq!(Query::parse("cpu:abc").problem.as_deref(), Some("\"cpu:abc\" was not understood"));
        assert!(Query::parse("port:99999").problem.is_some() && Query::parse("cpu:> port: mem:>1gb").problem.is_none());
        assert!(Query::parse("cpu:>") == Query::default() && Query::parse("port:80").wants_ports());
    }
}
