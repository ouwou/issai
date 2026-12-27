//! Reads Bash and PowerShell commands just well enough to tell what they run from what is only
//! text: quotes, comments and here-documents. Runs nothing, and gives up on what it cannot follow.

/// Commands inside commands inside commands; nobody writes this many.
const MAX_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    Bash,
    PowerShell,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Text(String),
    /// `*`, `?` or `[` outside of quotes.
    Glob(char),
    /// `~` where it means the home folder.
    Home,
    Var(String),
    /// PowerShell's `$env:NAME`.
    Env(String),
    /// Only known once it runs.
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Word {
    pub parts: Vec<Part>,
    /// Follows a comma, as in PowerShell's lists.
    pub joined: bool,
}

impl Word {
    /// As written, if nothing in it depends on what runs before.
    pub fn text(&self) -> Option<String> {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                Part::Text(t) => out += t,
                Part::Glob(c) => out.push(*c),
                Part::Home => out.push('~'),
                _ => return None,
            }
        }
        Some(out)
    }

    fn add(&mut self, c: char) {
        match self.parts.last_mut() {
            Some(Part::Text(t)) => t.push(c),
            _ => self.parts.push(Part::Text(c.into())),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Run {
        words: Vec<Word>,
        /// Reads what the command before it prints.
        piped: bool,
    },
    /// What is changed until `Close`, such as the current folder, is as before afterwards.
    Open,
    Close,
}

/// The commands in the order they are written, those inside others first. `None` if it does not
/// make sense.
pub fn parse(text: &str, dialect: Dialect) -> Option<Vec<Step>> {
    let mut lexer = Lexer {
        text: text.replace("\r\n", "\n").chars().collect(),
        at: 0,
        dialect,
        steps: Vec::new(),
        documents: Vec::new(),
        depth: 0,
    };
    lexer.block(None)?;
    Some(lexer.steps)
}

struct Lexer {
    text: Vec<char>,
    at: usize,
    dialect: Dialect,
    steps: Vec<Step>,
    /// How the here-documents end that start on the next line, and whether tabs before that count.
    documents: Vec<(String, bool)>,
    depth: usize,
}

/// The command being read.
#[derive(Default)]
struct Line {
    words: Vec<Word>,
    word: Option<Word>,
    joined: bool,
    piped: bool,
    /// The next word is a file that something is written to or read from.
    redirected: bool,
}

impl Line {
    fn word(&mut self) -> &mut Word {
        self.word.get_or_insert_default()
    }

    fn end_word(&mut self) {
        let Some(mut word) = self.word.take() else { return };
        if !std::mem::take(&mut self.redirected) {
            word.joined = std::mem::take(&mut self.joined);
            self.words.push(word);
        }
    }
}

impl Lexer {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.text.get(self.at + ahead).copied()
    }

    fn follows(&self, text: &str) -> bool {
        text.chars().enumerate().all(|(i, c)| self.peek(i) == Some(c))
    }

    fn is_bash(&self) -> bool {
        self.dialect == Dialect::Bash
    }

    /// Everything up to `end`, which is taken as well.
    fn until(&mut self, end: &str) -> Option<String> {
        let start = self.at;
        while self.at < self.text.len() {
            if self.follows(end) {
                let inner = self.text[start..self.at].iter().collect();
                self.at += end.chars().count();
                return Some(inner);
            }
            self.at += 1;
        }
        None
    }

    fn end_command(&mut self, line: &mut Line, pipes: bool) {
        line.end_word();
        let words = std::mem::take(&mut line.words);
        if !words.is_empty() {
            self.steps.push(Step::Run { words, piped: line.piped });
        }
        *line = Line { piped: pipes, ..Line::default() };
    }

    /// Commands up to `end`, or to the end of the text.
    fn block(&mut self, end: Option<char>) -> Option<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return None;
        }
        let mut line = Line::default();
        loop {
            let Some(c) = self.peek(0) else {
                self.end_command(&mut line, false);
                self.depth -= 1;
                return end.is_none().then_some(());
            };
            if Some(c) == end {
                self.end_command(&mut line, false);
                self.at += 1;
                self.depth -= 1;
                return Some(());
            }
            self.next(c, &mut line)?;
        }
    }

    /// Commands whose output becomes part of a word, or that run on their own.
    fn inner(&mut self, end: char) -> Option<()> {
        if self.is_bash() {
            self.steps.push(Step::Open);
        }
        self.block(Some(end))?;
        if self.is_bash() {
            self.steps.push(Step::Close);
        }
        Some(())
    }

    fn next(&mut self, c: char, line: &mut Line) -> Option<()> {
        let bash = self.is_bash();
        match c {
            '\n' => {
                self.at += 1;
                self.end_command(line, false);
                self.skip_documents();
            }
            _ if c.is_whitespace() => {
                self.at += 1;
                line.end_word();
            }
            '#' if line.word.is_none() => {
                while self.peek(0).is_some_and(|c| c != '\n') {
                    self.at += 1;
                }
            }
            '<' if !bash && self.peek(1) == Some('#') => {
                self.until("#>")?;
            }
            '&' if bash && self.peek(1) == Some('>') => {
                self.at += 1;
                self.redirect(line)?;
            }
            ';' | '&' | '|' => {
                let doubled = self.peek(1) == Some(c);
                self.at += 1 + doubled as usize;
                self.end_command(line, c == '|' && !doubled);
            }
            '<' if !bash => self.plain(c, line),
            '<' | '>' => self.redirect(line)?,
            '\'' => {
                self.at += 1;
                let mut text = self.until("'")?;
                while !bash && self.peek(0) == Some('\'') {
                    self.at += 1;
                    text = text + "'" + &self.until("'")?;
                }
                line.word().parts.push(Part::Text(text));
            }
            '"' => {
                self.at += 1;
                self.quoted(line)?;
            }
            '$' => {
                self.at += 1;
                self.dollar(line, false)?;
            }
            '\\' if bash => self.escaped(line),
            '`' if !bash => self.escaped(line),
            '`' => {
                self.at += 1;
                self.inner('`')?;
                line.word().parts.push(Part::Unknown);
            }
            '@' if !bash && line.word.is_none() && matches!(self.peek(1), Some('\'' | '"')) => {
                let quote = self.peek(1)?;
                self.at += 2;
                let text = self.until(&format!("\n{quote}@"))?;
                let text = text.strip_prefix('\n').unwrap_or(&text).to_string();
                let known = quote == '\'' || !text.contains('$');
                line.word().parts.push(if known { Part::Text(text) } else { Part::Unknown });
            }
            '@' if !bash && line.word.is_none() && matches!(self.peek(1), Some('(' | '{')) => self.at += 1,
            '(' => self.parenthesis(line)?,
            '{' if !bash => {
                self.at += 1;
                self.inner('}')?;
                line.word().parts.push(Part::Unknown);
            }
            // The end of a pattern in Bash's case, or something this does not follow.
            ')' => {
                self.at += 1;
                self.end_command(line, false);
            }
            // The body of a function, after its name and ().
            '{' if line.words.last().is_some_and(|w| w.parts.last() == Some(&Part::Unknown))
                && self.peek(1).is_some_and(char::is_whitespace) =>
            {
                self.at += 1;
                self.end_command(line, false);
            }
            '{' if self.peek(1).is_some_and(|n| !n.is_whitespace() && n != '}') => {
                self.at += 1;
                line.word().parts.push(Part::Unknown);
            }
            ',' if !bash => {
                self.at += 1;
                line.end_word();
                line.joined = true;
            }
            '=' if !bash
                && line.words.is_empty()
                && line.word.as_ref().is_some_and(|w| matches!(w.parts[..], [Part::Var(_), ..])) =>
            {
                line.end_word();
                self.plain(c, line);
                line.end_word();
            }
            '*' | '?' | '[' => {
                self.at += 1;
                line.word().parts.push(Part::Glob(c));
            }
            '~' if line.word.is_none() && self.peek(1).is_none_or(|n| n.is_whitespace() || r"/\;&|)".contains(n)) => {
                self.at += 1;
                line.word().parts.push(Part::Home);
            }
            _ => self.plain(c, line),
        }
        Some(())
    }

    fn plain(&mut self, c: char, line: &mut Line) {
        self.at += 1;
        line.word().add(c);
    }

    /// After a backslash, or PowerShell's backtick. At the end of a line it joins the next one.
    fn escaped(&mut self, line: &mut Line) {
        match self.peek(1) {
            Some('\n') => {}
            Some(c) => line.word().parts.push(Part::Text(c.into())),
            None => {}
        }
        self.at = (self.at + 2).min(self.text.len());
    }

    fn parenthesis(&mut self, line: &mut Line) -> Option<()> {
        self.at += 1;
        if !self.is_bash() {
            self.inner(')')?;
            line.word().parts.push(Part::Unknown);
            return Some(());
        }
        if line.word.is_some() {
            // A list or a pattern, or the () of a function: nothing in it runs.
            let before = self.steps.len();
            self.block(Some(')'))?;
            self.steps.truncate(before);
            line.word().parts.push(Part::Unknown);
            return Some(());
        }
        if self.peek(0) == Some('(') {
            return self.arithmetic();
        }
        self.end_command(line, false);
        self.inner(')')
    }

    /// The rest of `(( ))`, after its first parenthesis.
    fn arithmetic(&mut self) -> Option<()> {
        let mut open = 1;
        while open > 0 {
            match self.peek(0)? {
                '(' => open += 1,
                ')' => open -= 1,
                _ => {}
            }
            self.at += 1;
        }
        Some(())
    }

    /// The rest of a word in double quotes.
    fn quoted(&mut self, line: &mut Line) -> Option<()> {
        let bash = self.is_bash();
        // Even an empty one is a word.
        line.word().parts.push(Part::Text(String::new()));
        loop {
            let c = self.peek(0)?;
            self.at += 1;
            match c {
                '"' if !bash && self.peek(0) == Some('"') => {
                    self.at += 1;
                    line.word().add('"');
                }
                '"' => return Some(()),
                '\\' if bash && self.peek(0).is_some_and(|n| "\"\\$`\n".contains(n)) => {
                    let next = self.peek(0)?;
                    self.at += 1;
                    if next != '\n' {
                        line.word().add(next);
                    }
                }
                '`' if bash => {
                    self.inner('`')?;
                    line.word().parts.push(Part::Unknown);
                }
                '`' => {
                    line.word().add(self.peek(0)?);
                    self.at += 1;
                }
                '$' => self.dollar(line, true)?,
                _ => line.word().add(c),
            }
        }
    }

    /// What follows a dollar sign.
    fn dollar(&mut self, line: &mut Line, quoted: bool) -> Option<()> {
        let bash = self.is_bash();
        let is_name = |c: char| c.is_alphanumeric() || c == '_';
        let part = match self.peek(0) {
            Some('(') => {
                self.at += 1;
                match bash && self.peek(0) == Some('(') {
                    true => self.arithmetic()?,
                    false => self.inner(')')?,
                }
                Part::Unknown
            }
            Some('{') => {
                self.at += 1;
                let name = self.until("}")?;
                if name.chars().all(is_name) { Part::Var(name) } else { Part::Unknown }
            }
            Some('\'') if bash && !quoted => {
                self.at += 1;
                loop {
                    match self.peek(0)? {
                        '\\' => self.at += 2,
                        '\'' => break,
                        _ => self.at += 1,
                    }
                }
                self.at += 1;
                Part::Unknown
            }
            Some('"') if bash && !quoted => return Some(()),
            Some(c) if is_name(c) => {
                let mut name = String::new();
                while let Some(c) = self.peek(0).filter(|&c| is_name(c)) {
                    name.push(c);
                    self.at += 1;
                }
                let is_env = !bash && name.eq_ignore_ascii_case("env") && self.peek(0) == Some(':');
                if is_env {
                    self.at += 1;
                    let mut name = String::new();
                    while let Some(c) = self.peek(0).filter(|&c| is_name(c)) {
                        name.push(c);
                        self.at += 1;
                    }
                    Part::Env(name)
                } else if !bash && !quoted && matches!(self.peek(0), Some('.' | '[' | ':')) {
                    // A property, an item, or a variable of another scope.
                    self.at += 1;
                    Part::Unknown
                } else {
                    Part::Var(name)
                }
            }
            Some(c) if "@*#?$!-".contains(c) && bash || c == '_' => {
                self.at += 1;
                Part::Unknown
            }
            _ => Part::Text("$".into()),
        };
        line.word().parts.push(part);
        Some(())
    }

    /// `>`, `<` and the like, up to the name of the file.
    fn redirect(&mut self, line: &mut Line) -> Option<()> {
        // In 2>, the number is no word.
        let is_number = |w: &Word| w.text().is_some_and(|t| t == "*" || t.chars().all(|c| c.is_ascii_digit()));
        if line.word.as_ref().is_some_and(is_number) {
            line.word = None;
        }
        line.end_word();
        if self.is_bash() && matches!((self.peek(0), self.peek(1)), (Some('<' | '>'), Some('('))) {
            self.at += 2;
            self.inner(')')?;
            line.word().parts.push(Part::Unknown);
            return Some(());
        }
        if self.is_bash() && self.follows("<<") && !self.follows("<<<") {
            self.at += 2;
            return self.document();
        }
        while self.peek(0).is_some_and(|c| "<>&|".contains(c)) {
            self.at += 1;
        }
        line.redirected = true;
        Some(())
    }

    /// Notes what a here-document ends with.
    fn document(&mut self) -> Option<()> {
        let tabs = self.peek(0) == Some('-');
        self.at += tabs as usize;
        while self.peek(0).is_some_and(|c| c == ' ' || c == '\t') {
            self.at += 1;
        }
        let mut end = String::new();
        while let Some(c) = self.peek(0).filter(|&c| !c.is_whitespace() && !";&|<>()".contains(c)) {
            self.at += 1;
            match c {
                '\'' | '"' => end += &self.until(&c.to_string())?,
                '\\' => {}
                _ => end.push(c),
            }
        }
        self.documents.push((end, tabs));
        Some(())
    }

    fn skip_documents(&mut self) {
        for (end, tabs) in std::mem::take(&mut self.documents) {
            while self.at < self.text.len() {
                let rest = &self.text[self.at..];
                let length = rest.iter().position(|&c| c == '\n').unwrap_or(rest.len());
                let line: String = rest[..length].iter().collect();
                self.at = (self.at + length + 1).min(self.text.len());
                if end == if tabs { line.trim_start_matches('\t') } else { &line } {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each command's words, with what is not known as `?`.
    fn read(text: &str, dialect: Dialect) -> Vec<String> {
        let steps = parse(text, dialect).unwrap();
        let word = |w: &Word| w.text().unwrap_or("?".into());
        let runs = steps.iter().filter_map(|s| match s {
            Step::Run { words, .. } => Some(words.iter().map(word).collect::<Vec<_>>().join("_")),
            _ => None,
        });
        runs.collect()
    }

    fn bash(text: &str) -> Vec<String> {
        read(text, Dialect::Bash)
    }

    fn powershell(text: &str) -> Vec<String> {
        read(text, Dialect::PowerShell)
    }

    #[test]
    fn tells_commands_from_text() {
        assert_eq!(
            bash("cd /c/x && find . -name '*.rs' | head -3; ls"),
            ["cd_/c/x", "find_._-name_*.rs", "head_-3", "ls"]
        );
        assert_eq!(bash("echo \"a; find / \\\" b\" # find /\nls"), ["echo_a; find / \" b", "ls"]);
        assert_eq!(bash("cat > a <<'EOF' && ls\nfind /\nit's\nEOF\npwd"), ["cat", "ls", "pwd"]);
        assert_eq!(bash("cat <<-A <<B\n\tfind /\n\tA\nfind /\nB\npwd"), ["cat", "pwd"]);
        assert_eq!(bash("cat <<EOF\r\nfind /\r\nEOF\r\npwd"), ["cat", "pwd"]);
        assert_eq!(bash("grep x <<< 'find /' 2>/dev/null >&2 &>all"), ["grep_x"]);
        assert_eq!(bash("a \\\n  b\\ c\\;"), ["a_b c;"]);
        assert_eq!(bash("a=(find /) f() { ls; }"), ["?_?", "ls", "}"]);
    }

    #[test]
    fn finds_commands_inside_others() {
        assert_eq!(
            bash("x=$(find a | wc -l); echo \"$(du b)\" `ls`"),
            ["find_a", "wc_-l", "?", "du_b", "ls", "echo_?_?"]
        );
        assert_eq!(
            bash("git commit -m \"$(cat <<'EOF'\nIt's find /\nEOF\n)\" && ls"),
            ["cat", "git_commit_-m_?", "ls"]
        );
        assert_eq!(bash("diff <(find a) b; echo $((1<<3)); ((x<<2)); ls"), ["find_a", "diff_?_b", "echo_?", "ls"]);
        let steps = parse("(cd a; ls); pwd", Dialect::Bash).unwrap();
        assert_eq!((&steps[0], &steps[3]), (&Step::Open, &Step::Close));
    }

    #[test]
    fn reads_powershell() {
        assert_eq!(powershell("ls C:\\a\\ -r; 'it''s' # x\n\"a`\"b\""), [r"ls_C:\a\_-r", "it's", "a\"b"]);
        assert_eq!(powershell("$t = @'\nls C:\\ -r\n'@\npwd <# ls #>"), [r"?_=_ls C:\ -r", "pwd"]);
        assert_eq!(powershell("(ls a -r | measure Length).Sum"), ["ls_a_-r", "measure_Length", "?"]);
        assert_eq!(powershell("$f=ls a -r | % { $_.Name }"), ["?_=_ls_a_-r", "?", "%_?"]);
        let steps = parse("ls a, 'b' -r", Dialect::PowerShell).unwrap();
        let Step::Run { words, .. } = &steps[0] else { panic!() };
        assert_eq!(words.iter().map(|w| w.joined).collect::<Vec<_>>(), [false, false, true, false]);
        assert_eq!(
            parse("ls $env:TEMP\\x", Dialect::PowerShell).unwrap(),
            [Step::Run {
                words: vec![
                    Word { parts: vec![Part::Text("ls".into())], joined: false },
                    Word { parts: vec![Part::Env("TEMP".into()), Part::Text(r"\x".into())], joined: false },
                ],
                piped: false,
            }]
        );
    }

    #[test]
    fn gives_up_on_nonsense() {
        for text in ["echo 'a", "echo \"a", "echo $(a", "(a", "echo `a", "echo ${a", "echo $'a\\"] {
            assert_eq!(parse(text, Dialect::Bash), None, "{text}");
        }
        assert_eq!(parse(&"$(".repeat(100_000), Dialect::Bash), None);
        assert_eq!(parse("@'\nx", Dialect::PowerShell), None);
        assert_eq!(parse("", Dialect::Bash), Some(vec![]));
        assert_eq!(bash("a )b"), ["a", "b"]);
    }
}
