//! Regular expressions for `regex:`. They run without backtracking, all possible matches in step,
//! so the time taken grows with the pattern's length times the text's and nothing worse,
//! whatever the pattern.

use std::cell::RefCell;

use crate::fold;

const MAX_PROGRAM: usize = 4000;
const MAX_REPEAT: u32 = 1000;
const MAX_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug)]
enum Class {
    Digit,
    Word,
    Space,
}

impl Class {
    fn has(self, c: char) -> bool {
        match self {
            Class::Digit => c.is_ascii_digit(),
            Class::Word => c.is_alphanumeric() || c == '_',
            Class::Space => c.is_whitespace(),
        }
    }
}

#[derive(Clone, Debug)]
enum Item {
    Range(char, char),
    Class(Class, bool),
}

#[derive(Clone, Debug)]
struct Set {
    items: Vec<Item>,
    negated: bool,
}

impl Set {
    fn one(c: char) -> Self {
        Set { items: vec![Item::Range(c, c)], negated: false }
    }

    fn class(class: Class, negated: bool) -> Self {
        Set { items: vec![Item::Class(class, negated)], negated: false }
    }

    fn has(&self, c: char) -> bool {
        self.items.iter().any(|i| match *i {
            Item::Range(a, b) => a <= c && c <= b,
            Item::Class(class, negated) => class.has(c) != negated,
        })
    }

    fn matches(&self, c: char, case: bool) -> bool {
        let found = self.has(c)
            || !case && {
                let f = fold::fold(c);
                (f != c && self.has(f)) || f.to_uppercase().any(|u| u != c && self.has(u))
            };
        found != self.negated
    }
}

#[derive(Debug)]
enum Node {
    Set(Set),
    Any,
    Start,
    End,
    Concat(Vec<Node>),
    Alt(Vec<Node>),
    Repeat(Box<Node>, u32, Option<u32>),
}

enum Inst {
    /// With a bit for each ASCII character that it matches, which nearly all are in names.
    Set(Set, u128),
    Any,
    Split(usize, usize),
    Jump(usize),
    Start,
    End,
    Match,
}

pub struct Regex {
    program: Vec<Inst>,
    case: bool,
}

impl Regex {
    /// `case`: whether upper and lower case differ.
    pub fn new(pattern: &str, case: bool) -> Result<Self, String> {
        let mut p = Parser { chars: pattern.chars().collect(), at: 0, depth: 0 };
        let node = p.alternation()?;
        if p.at < p.chars.len() {
            return Err("the regular expression has a ) too many".into());
        }
        let mut program = Vec::new();
        compile(&node, &mut program)?;
        program.push(Inst::Match);
        for inst in &mut program {
            if let Inst::Set(set, ascii) = inst {
                *ascii = (0..128u8).filter(|&c| set.matches(c as char, case)).fold(0, |bits, c| bits | 1 << c);
            }
        }
        Ok(Self { program, case })
    }

    /// Whether it matches anywhere in the text.
    pub fn is_match(&self, text: &[u8]) -> bool {
        let text = String::from_utf8_lossy(text);
        SCRATCH.with(|s| {
            let mut s = s.borrow_mut();
            let Scratch { now, next, stack } = &mut *s;
            for list in [&mut *now, &mut *next] {
                list.reset(self.program.len());
            }
            self.run(&text, now, next, stack)
        })
    }

    fn run(&self, text: &str, now: &mut Threads, next: &mut Threads, stack: &mut Vec<usize>) -> bool {
        let mut chars = text.chars();
        let mut c = chars.next();
        let mut start = true;
        let only_at_start = matches!(self.program[0], Inst::Start);
        loop {
            // A match may begin anywhere, unless the pattern says otherwise.
            if !start && only_at_start {
                if now.len == 0 {
                    return false;
                }
            } else if self.add(now, 0, start, c.is_none(), stack) {
                return true;
            }
            let Some(here) = c else { return false };
            let after = chars.next();
            next.clear();
            for i in 0..now.len {
                let pc = now.dense[i];
                let step = match &self.program[pc] {
                    Inst::Set(_, ascii) if here.is_ascii() => ascii >> here as u32 & 1 != 0,
                    Inst::Set(set, _) => set.matches(here, self.case),
                    Inst::Any => true,
                    _ => false,
                };
                if step && self.add(next, pc + 1, false, after.is_none(), stack) {
                    return true;
                }
            }
            std::mem::swap(now, next);
            (c, start) = (after, false);
        }
    }

    /// Adds a thread and all that it leads to without reading. Whether that is a match.
    fn add(&self, list: &mut Threads, pc: usize, start: bool, end: bool, stack: &mut Vec<usize>) -> bool {
        stack.clear();
        stack.push(pc);
        while let Some(pc) = stack.pop() {
            if !list.insert(pc) {
                continue;
            }
            match self.program[pc] {
                Inst::Match => return true,
                Inst::Jump(to) => stack.push(to),
                Inst::Split(a, b) => stack.extend([b, a]),
                Inst::Start if start => stack.push(pc + 1),
                Inst::End if end => stack.push(pc + 1),
                _ => {}
            }
        }
        false
    }
}

/// A set of instruction numbers that can be cleared at once.
#[derive(Default)]
struct Threads {
    dense: Vec<usize>,
    sparse: Vec<usize>,
    len: usize,
}

impl Threads {
    fn reset(&mut self, size: usize) {
        if self.sparse.len() < size {
            self.sparse.resize(size, 0);
            self.dense.resize(size, 0);
        }
        self.len = 0;
    }

    fn clear(&mut self) {
        self.len = 0;
    }

    fn insert(&mut self, pc: usize) -> bool {
        let i = self.sparse[pc];
        if i < self.len && self.dense[i] == pc {
            return false;
        }
        self.sparse[pc] = self.len;
        self.dense[self.len] = pc;
        self.len += 1;
        true
    }
}

#[derive(Default)]
struct Scratch {
    now: Threads,
    next: Threads,
    stack: Vec<usize>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

fn compile(node: &Node, out: &mut Vec<Inst>) -> Result<(), String> {
    if out.len() > MAX_PROGRAM {
        return Err("the regular expression is too long".into());
    }
    match node {
        Node::Set(s) => out.push(Inst::Set(s.clone(), 0)),
        Node::Any => out.push(Inst::Any),
        Node::Start => out.push(Inst::Start),
        Node::End => out.push(Inst::End),
        Node::Concat(all) => {
            for n in all {
                compile(n, out)?;
            }
        }
        Node::Alt(any) => compile_any(any, out)?,
        Node::Repeat(inner, min, max) => {
            for _ in 0..*min {
                let before = out.len();
                compile(inner, out)?;
                // Nothing, however often it is repeated.
                if out.len() == before {
                    break;
                }
            }
            match max {
                None => {
                    let split = out.len();
                    out.push(Inst::Match);
                    compile(inner, out)?;
                    out.push(Inst::Jump(split));
                    out[split] = Inst::Split(split + 1, out.len());
                }
                Some(max) => {
                    for _ in *min..*max {
                        let split = out.len();
                        out.push(Inst::Match);
                        compile(inner, out)?;
                        out[split] = Inst::Split(split + 1, out.len());
                    }
                }
            }
        }
    }
    if out.len() > MAX_PROGRAM {
        return Err("the regular expression is too long".into());
    }
    Ok(())
}

/// One of the alternatives: the first, or else one of the rest.
fn compile_any(any: &[Node], out: &mut Vec<Inst>) -> Result<(), String> {
    let (first, rest) = any.split_first().expect("alternatives are never empty");
    if rest.is_empty() {
        return compile(first, out);
    }
    let split = out.len();
    out.push(Inst::Match);
    compile(first, out)?;
    let jump = out.len();
    out.push(Inst::Match);
    let other = out.len();
    compile_any(rest, out)?;
    out[split] = Inst::Split(split + 1, other);
    out[jump] = Inst::Jump(out.len());
    Ok(())
}

struct Parser {
    chars: Vec<char>,
    at: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        let found = self.peek() == Some(c);
        self.at += found as usize;
        found
    }

    fn alternation(&mut self) -> Result<Node, String> {
        let mut any = vec![self.concat()?];
        while self.eat('|') {
            any.push(self.concat()?);
        }
        Ok(if any.len() == 1 { any.pop().expect("one") } else { Node::Alt(any) })
    }

    fn concat(&mut self) -> Result<Node, String> {
        let mut all = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let atom = self.atom()?;
            all.push(self.quantified(atom)?);
        }
        Ok(Node::Concat(all))
    }

    fn quantified(&mut self, mut atom: Node) -> Result<Node, String> {
        for _ in 0..MAX_DEPTH {
            let (min, max) = match self.peek() {
                Some('*') => (0, None),
                Some('+') => (1, None),
                Some('?') => (0, Some(1)),
                // Consumes the braces itself.
                Some('{') => match self.counts() {
                    Some(counts) => {
                        self.at -= 1;
                        counts
                    }
                    None => return Ok(atom),
                },
                _ => return Ok(atom),
            };
            self.at += 1;
            if matches!(atom, Node::Start | Node::End) {
                return Err("nothing to repeat".into());
            }
            if min > MAX_REPEAT || max.is_some_and(|m| m > MAX_REPEAT || m < min) {
                return Err("a repeat count in the regular expression is too large or reversed".into());
            }
            // Lazy and possessive forms find the same names.
            let _ = self.eat('?') || self.eat('+');
            atom = Node::Repeat(Box::new(atom), min, max);
        }
        Err("too many repeats of repeats in the regular expression".into())
    }

    /// `{n}`, `{n,}` or `{n,m}`, consumed; anything else is left as literal text.
    fn counts(&mut self) -> Option<(u32, Option<u32>)> {
        let rest: String = self.chars[self.at + 1..].iter().collect();
        let close = rest.find('}')?;
        let inside = &rest[..close];
        let number = |s: &str| s.parse::<u32>().ok();
        let counts = match inside.split_once(',') {
            None => {
                let n = number(inside)?;
                (n, Some(n))
            }
            Some((a, "")) => (number(a)?, None),
            Some((a, b)) => (number(a)?, Some(number(b)?)),
        };
        self.at += 1 + inside.chars().count() + 1;
        Some(counts)
    }

    fn atom(&mut self) -> Result<Node, String> {
        let c = self.peek().expect("not at the end");
        self.at += 1;
        Ok(match c {
            '.' => Node::Any,
            '^' => Node::Start,
            '$' => Node::End,
            '[' => Node::Set(self.set()?),
            '\\' => self.escape()?.map_or_else(|c| Node::Set(Set::one(c)), Node::Set),
            '(' => {
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    return Err("too many nested brackets in the regular expression".into());
                }
                if self.eat('?') {
                    // Flags such as (?i) change nothing here; (?:...) is a plain group.
                    while self.peek().is_some_and(|c| c.is_ascii_alphabetic() || c == '-') {
                        self.at += 1;
                    }
                    if self.eat(')') {
                        self.depth -= 1;
                        return Ok(Node::Concat(Vec::new()));
                    }
                    if !self.eat(':') {
                        return Err("this kind of group is not supported in regular expressions".into());
                    }
                }
                let inner = self.alternation()?;
                if !self.eat(')') {
                    return Err("the regular expression is missing a )".into());
                }
                self.depth -= 1;
                inner
            }
            '*' | '+' | '?' => return Err("nothing to repeat".into()),
            c => Node::Set(Set::one(c)),
        })
    }

    /// After a `\`: a single character, or a class.
    fn escape(&mut self) -> Result<Result<Set, char>, String> {
        let c = self.peek().ok_or("the regular expression ends with \\")?;
        self.at += 1;
        Ok(match c {
            'd' => Ok(Set::class(Class::Digit, false)),
            'D' => Ok(Set::class(Class::Digit, true)),
            'w' => Ok(Set::class(Class::Word, false)),
            'W' => Ok(Set::class(Class::Word, true)),
            's' => Ok(Set::class(Class::Space, false)),
            'S' => Ok(Set::class(Class::Space, true)),
            't' => Err('\t'),
            'b' | 'B' | 'A' | 'z' | 'Z' | 'G' | 'p' | 'P' | 'k' | '1'..='9' => {
                return Err(format!("\\{c} is not supported in regular expressions"));
            }
            c => Err(c),
        })
    }

    /// After a `[`.
    fn set(&mut self) -> Result<Set, String> {
        let negated = self.eat('^');
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let c = self.peek().ok_or("the regular expression is missing a ]")?;
            self.at += 1;
            if c == ']' && !first {
                break;
            }
            first = false;
            let low = match c {
                '\\' => match self.escape()? {
                    Ok(class) => {
                        items.extend(class.items);
                        continue;
                    }
                    Err(c) => c,
                },
                c => c,
            };
            let ranged = self.peek() == Some('-') && self.chars.get(self.at + 1).is_some_and(|&c| c != ']');
            if !ranged {
                items.push(Item::Range(low, low));
                continue;
            }
            self.at += 1;
            let high = match self.chars[self.at] {
                '\\' => {
                    self.at += 1;
                    match self.escape()? {
                        Err(c) => c,
                        Ok(_) => return Err("a range in the regular expression ends in a class".into()),
                    }
                }
                c => {
                    self.at += 1;
                    c
                }
            };
            if high < low {
                return Err(format!("the range {low}-{high} in the regular expression is reversed"));
            }
            items.push(Item::Range(low, high));
        }
        Ok(Set { items, negated })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is(pattern: &str, text: &str) -> bool {
        Regex::new(pattern, false).unwrap().is_match(text.as_bytes())
    }

    #[test]
    fn matches_like_other_engines() {
        let yes = [
            (r"\.rs$", "main.rs"),
            (r"^main", "Main.rs"),
            ("a|b", "xbx"),
            ("^(foo|bar)baz$", "BARBAZ"),
            (r"^\d{4}-\d\d?\.log$", "2024-5.log"),
            ("[a-c]+x", "zzCBAx"),
            ("[^a-z]", "abc1"),
            (r"^\w+\s\w+$", "привет мир"),
            ("colou?r", "color"),
            ("(?i)x", "X"),
            ("(?:ab){2,}", "xababx"),
            ("a.c", "a\\c"),
            ("[.]txt", "a.txt"),
            ("[]a]", "]"),
            ("ПРИВЕТ", "привет"),
            ("", "anything"),
            ("x{2", "ax{2"),
            ("ab*?c", "ac"),
        ];
        for (p, t) in yes {
            assert!(is(p, t), "{p} should match {t}");
        }
        let no = [
            (r"\.rs$", "main.rs.bak"),
            ("^main", "domain"),
            ("^(foo|bar)baz$", "foobazz"),
            ("[^a-z]", "abc"),
            (r"\d", "abc"),
            ("a{3}", "aa"),
            ("[^a]", "A"),
            (r"\D", "123"),
        ];
        for (p, t) in no {
            assert!(!is(p, t), "{p} should not match {t}");
        }
        assert!(!Regex::new("ABC", true).unwrap().is_match(b"abc"));
        assert!(is("^a|b", "cb") && !is("^a|^b", "cb") && is("^$", "") && !is("^$", "a"));
    }

    #[test]
    fn refuses_what_it_cannot_do() {
        for bad in ["(", "a)", "[abc", "*a", "a{5,2}", r"\b", r"(\w)\1", "(?<name>x)", "a{9999}", "^*", r"x\"] {
            assert!(Regex::new(bad, false).is_err(), "{bad}");
        }
        assert!(Regex::new(&"(".repeat(40), false).is_err());
        assert!(Regex::new("(a{100}){100}", false).is_err());
    }

    #[test]
    fn is_never_slow() {
        let evil = Regex::new("(a*)*(a|aa)*b", false).unwrap();
        let text = "a".repeat(5000);
        let start = std::time::Instant::now();
        assert!(!evil.is_match(text.as_bytes()));
        assert!(start.elapsed().as_millis() < 500);
    }
}
