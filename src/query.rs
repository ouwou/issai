//! The search language, modelled on Everything's.
//!
//! A space means "and", `|` means "or" and binds tighter, `!` means "not", `<` and `>` group.
//! Conditions are evaluated first on the name alone, which many files share, and only then on
//! the individual file.

use std::ops::Range;

use crate::fold;
use crate::index::Meta;
use crate::regex::Regex;

const MAX_LEAVES: usize = 64;
const MAX_DEPTH: usize = 32;
const MAX_CHOICES: usize = 64;
/// More alternatives than this are faster to check one name at a time.
const MAX_ANCHORS: usize = 4;

// ---- matching text

/// The equal-length encodings of one query character.
#[derive(Clone)]
struct CharSet {
    len: usize,
    encodings: Vec<[u8; 4]>,
}

/// Literal text.
#[derive(Clone)]
pub struct Term {
    chars: Vec<CharSet>,
    pub len: usize,
    /// The bytes a match can start with, when there are at most two.
    first: Option<(u8, u8)>,
}

impl Term {
    pub fn new(text: &str, case: bool) -> Self {
        let chars: Vec<CharSet> = text
            .chars()
            .map(|c| CharSet {
                len: c.len_utf8(),
                encodings: if case { vec![c] } else { fold::variants(c) }
                    .into_iter()
                    .map(|v| {
                        let mut b = [0; 4];
                        v.encode_utf8(&mut b);
                        b
                    })
                    .collect(),
            })
            .collect();
        let len = chars.iter().map(|c| c.len).sum();
        let mut term = Self { chars, len, first: None };
        term.first = term.byte_choices().first().copied().flatten();
        term
    }

    #[inline]
    pub fn matches_at(&self, hay: &[u8], mut at: usize) -> bool {
        if at + self.len > hay.len() {
            return false;
        }
        self.chars.iter().all(|c| {
            let here = &hay[at..at + c.len];
            at += c.len;
            c.encodings.iter().any(|e| e[..c.len] == *here)
        })
    }

    pub fn is_in(&self, hay: &[u8]) -> bool {
        let Some(last) = hay.len().checked_sub(self.len) else { return false };
        match self.first {
            // Nearly every position fails here, without looking at the rest.
            Some((a, b)) => {
                let starts = hay[..=last].iter().enumerate().filter(|&(_, &x)| x == a || x == b);
                starts.into_iter().any(|(at, _)| self.matches_at(hay, at))
            }
            None => (0..=last).any(|at| self.matches_at(hay, at)),
        }
    }

    /// Adds every place this text is found, `base` bytes further on.
    fn find_all(&self, hay: &[u8], base: usize, out: &mut Vec<Range<usize>>) {
        let Some(last) = hay.len().checked_sub(self.len.max(1)) else { return };
        let found = (0..=last).filter(|&at| self.matches_at(hay, at));
        out.extend(found.map(|at| base + at..base + at + self.len));
    }

    pub fn ends(&self, hay: &[u8]) -> bool {
        hay.len() >= self.len && self.matches_at(hay, hay.len() - self.len)
    }

    /// The bytes that can occur at each position, when there are at most two.
    fn byte_choices(&self) -> Vec<Option<(u8, u8)>> {
        let mut out = Vec::with_capacity(self.len);
        for c in &self.chars {
            for i in 0..c.len {
                let mut seen: Vec<u8> = c.encodings.iter().map(|e| e[i]).collect();
                seen.sort_unstable();
                seen.dedup();
                out.push(match seen[..] {
                    [a] => Some((a, a)),
                    [a, b] => Some((a, b)),
                    _ => None,
                });
            }
        }
        out
    }

    /// The two most selective byte positions, given how common each byte is.
    pub fn anchors(&self, frequency: &[u32; 256]) -> Option<[Anchor; 2]> {
        let mut all: Vec<(u32, Anchor)> = self
            .byte_choices()
            .into_iter()
            .enumerate()
            .filter_map(|(offset, choice)| {
                let (a, b) = choice?;
                let other = if a == b { 0 } else { frequency[b as usize] };
                Some((frequency[a as usize] + other, Anchor { offset, a, b }))
            })
            .collect();
        all.sort_by_key(|x| x.0);
        let first = all.first()?.1;
        Some([first, all.get(1).map_or(first, |x| x.1)])
    }
}

#[derive(Clone, Copy)]
pub struct Anchor {
    pub offset: usize,
    pub a: u8,
    pub b: u8,
}

enum Piece {
    Any,
    One,
    Text(Term),
}

/// A pattern with `*` and `?` that must match all of the text.
pub struct Glob(Vec<Piece>);

impl Glob {
    fn new(text: &str, case: bool) -> Self {
        let mut pieces = Vec::new();
        for part in text.split_inclusive(['*', '?']) {
            let literal = part.trim_end_matches(['*', '?']);
            if !literal.is_empty() {
                pieces.push(Piece::Text(Term::new(literal, case)));
            }
            match part.as_bytes().last() {
                // Repeated stars would only slow matching down.
                Some(b'*') if !matches!(pieces.last(), Some(Piece::Any)) => pieces.push(Piece::Any),
                Some(b'?') => pieces.push(Piece::One),
                _ => {}
            }
        }
        Self(pieces)
    }

    fn longest(&self) -> Option<&Term> {
        let texts = self.0.iter().filter_map(|p| if let Piece::Text(t) = p { Some(t) } else { None });
        texts.max_by_key(|t| t.len)
    }

    pub fn matches(&self, hay: &[u8]) -> bool {
        self.run(hay, |_, _| {})
    }

    /// Adds where the literal parts of a match are, `base` bytes further on.
    fn find(&self, hay: &[u8], base: usize, out: &mut Vec<Range<usize>>) {
        // Where each piece was last tried: later attempts overwrite earlier ones.
        let mut starts = vec![0; self.0.len()];
        if self.run(hay, |piece, at| starts[piece] = at) {
            for (piece, at) in self.0.iter().zip(starts) {
                if let Piece::Text(t) = piece {
                    out.push(base + at..base + at + t.len);
                }
            }
        }
    }

    /// Reports each piece it tries and where.
    fn run(&self, hay: &[u8], mut tried: impl FnMut(usize, usize)) -> bool {
        let (mut piece, mut at) = (0, 0);
        // Where to resume if the attempt after the latest `*` fails. An earlier `*` never needs
        // another try, so this is not exponential.
        let mut retry: Option<(usize, usize)> = None;
        loop {
            if piece < self.0.len() {
                tried(piece, at);
            }
            let step = match self.0.get(piece) {
                None if at == hay.len() => return true,
                None => None,
                Some(Piece::Any) => {
                    retry = Some((piece, at));
                    Some(0)
                }
                Some(Piece::One) => (at < hay.len()).then(|| char_len(&hay[at..])),
                Some(Piece::Text(t)) => t.matches_at(hay, at).then_some(t.len),
            };
            match (step, retry) {
                (Some(n), _) => (piece, at) = (piece + 1, at + n),
                (None, Some((star, from))) if from < hay.len() => {
                    let from = from + char_len(&hay[from..]);
                    retry = Some((star, from));
                    (piece, at) = (star + 1, from);
                }
                _ => return false,
            }
        }
    }
}

fn char_len(b: &[u8]) -> usize {
    let len = match b[0] {
        0..0xC0 => 1,
        0xC0..0xE0 => 2,
        0xE0..0xF0 => 3,
        _ => 4,
    };
    len.min(b.len())
}

// ---- conditions

/// A condition on the full path. Names never contain `\`, which splits the work between the
/// folder, whose answer is shared by everything in it, and the name.
pub struct PathTerm {
    pub whole: Term,
    /// For text with a `\`: what the folder must end with and the name start with.
    pub split: Option<(Term, Term)>,
    /// Index among the query's path terms.
    pub id: usize,
}

pub enum Leaf {
    Name {
        term: Term,
        id: usize,
    },
    Glob(Glob),
    /// Lowercase, without the dot. An empty one means no extension.
    Extension(Vec<Vec<u8>>),
    Path(PathTerm),
    PathGlob(Glob),
    Regex(Regex),
    PathRegex(Regex),
    /// Inclusive. Files only.
    Size(u64, u64),
    /// From, and up to but not including.
    Modified(u64, u64),
    Folder(bool),
}

pub enum Expr {
    Leaf(Leaf),
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    No,
    Yes,
    /// The name alone does not decide it.
    Depends,
}

use Verdict::{Depends, No, Yes};

impl From<bool> for Verdict {
    fn from(b: bool) -> Self {
        if b { Yes } else { No }
    }
}

/// What conditions need to know about one file.
pub trait Candidate {
    fn name(&self) -> &[u8];
    fn meta(&self) -> Meta;
    /// Whether the folder's path, with a trailing `\`, (contains the whole term, ends with the
    /// first part of a split one).
    fn folder(&self, term: &PathTerm) -> (bool, bool);
    fn full_path(&self) -> Vec<u8>;
}

impl Expr {
    /// `known` is the id of a name term already found in this name.
    pub fn on_name(&self, name: &[u8], known: Option<usize>) -> Verdict {
        match self {
            Expr::Leaf(l) => l.on_name(name, known),
            Expr::Not(e) => match e.on_name(name, known) {
                Yes => No,
                No => Yes,
                Depends => Depends,
            },
            Expr::And(all) => {
                let mut out = Yes;
                for e in all {
                    match e.on_name(name, known) {
                        No => return No,
                        Depends => out = Depends,
                        Yes => {}
                    }
                }
                out
            }
            Expr::Or(any) => {
                let mut out = No;
                for e in any {
                    match e.on_name(name, known) {
                        Yes => return Yes,
                        Depends => out = Depends,
                        No => {}
                    }
                }
                out
            }
        }
    }

    pub fn on_file(&self, c: &impl Candidate) -> bool {
        match self {
            Expr::Leaf(l) => l.on_file(c),
            Expr::Not(e) => !e.on_file(c),
            Expr::And(all) => all.iter().all(|e| e.on_file(c)),
            Expr::Or(any) => any.iter().any(|e| e.on_file(c)),
        }
    }

    /// Adds where the text searched for is in a path whose name begins at `name`.
    fn find_text(&self, path: &[u8], name: usize, out: &mut Vec<Range<usize>>) {
        match self {
            Expr::Leaf(Leaf::Name { term, .. }) => term.find_all(&path[name..], name, out),
            Expr::Leaf(Leaf::Glob(g)) => g.find(&path[name..], name, out),
            Expr::Leaf(Leaf::Path(p)) => p.whole.find_all(path, 0, out),
            Expr::Leaf(Leaf::PathGlob(g)) => g.find(path, 0, out),
            Expr::Leaf(_) | Expr::Not(_) => {}
            Expr::And(all) | Expr::Or(all) => all.iter().for_each(|e| e.find_text(path, name, out)),
        }
    }

    /// Texts of which every match must contain at least one, each with its leaf's id.
    fn required(&self) -> Option<Vec<(Term, usize)>> {
        match self {
            Expr::Leaf(Leaf::Name { term, id }) => Some(vec![(term.clone(), *id)]),
            Expr::Leaf(Leaf::Glob(g)) => Some(vec![(g.longest()?.clone(), usize::MAX)]),
            Expr::Leaf(Leaf::Extension(list)) if list.iter().all(|e| !e.is_empty()) => {
                let dotted = |e: &Vec<u8>| Term::new(&format!(".{}", String::from_utf8_lossy(e)), false);
                Some(list.iter().map(|e| (dotted(e), usize::MAX)).collect())
            }
            Expr::Leaf(_) | Expr::Not(_) => None,
            Expr::And(all) => all
                .iter()
                .filter_map(|e| e.required())
                .min_by_key(|r| (r.len(), std::cmp::Reverse(r.iter().map(|t| t.0.len).min()))),
            Expr::Or(any) => Some(any.iter().map(|e| e.required()).collect::<Option<Vec<_>>>()?.concat()),
        }
        .filter(|r| r.len() <= MAX_ANCHORS)
    }
}

impl Leaf {
    fn on_name(&self, name: &[u8], known: Option<usize>) -> Verdict {
        match self {
            Leaf::Name { id, .. } if known == Some(*id) => Yes,
            Leaf::Name { term, .. } => term.is_in(name).into(),
            Leaf::Glob(g) => g.matches(name).into(),
            Leaf::Regex(r) => r.is_match(name).into(),
            Leaf::Extension(list) => {
                let ext = match name.iter().rposition(|&b| b == b'.') {
                    Some(dot) => &name[dot + 1..],
                    None => b"",
                };
                match ext.is_ascii() {
                    true => list.iter().any(|e| e.eq_ignore_ascii_case(ext)).into(),
                    false => list.iter().any(|e| same_folded(e, ext)).into(),
                }
            }
            Leaf::Path(p) if p.split.is_none() && p.whole.is_in(name) => Yes,
            Leaf::Path(p) if p.split.is_none() && p.whole.len == 0 => Yes,
            _ => Depends,
        }
    }

    fn on_file(&self, c: &impl Candidate) -> bool {
        match self {
            Leaf::Path(p) => {
                let (contains, ends) = c.folder(p);
                contains
                    || match &p.split {
                        Some((_, rest)) => ends && rest.matches_at(c.name(), 0),
                        None => p.whole.is_in(c.name()),
                    }
            }
            Leaf::PathGlob(g) => g.matches(&c.full_path()),
            Leaf::PathRegex(r) => r.is_match(&c.full_path()),
            Leaf::Size(lo, hi) => {
                let m = c.meta();
                !m.is_dir && (*lo..=*hi).contains(&m.size)
            }
            Leaf::Modified(lo, hi) => (*lo..*hi).contains(&(c.meta().modified as u64)),
            Leaf::Folder(want) => c.meta().is_dir == *want,
            _ => self.on_name(c.name(), None) == Yes,
        }
    }
}

/// `lower` is already folded.
fn same_folded(lower: &[u8], other: &[u8]) -> bool {
    if lower.is_ascii() || other.is_ascii() {
        return lower.eq_ignore_ascii_case(other);
    }
    let other = String::from_utf8_lossy(other);
    String::from_utf8_lossy(lower).chars().eq(other.chars().map(fold::fold))
}

pub struct Query {
    /// `None` matches everything.
    pub expr: Option<Expr>,
    /// Texts of which every match contains at least one; empty if there are none.
    pub anchors: Vec<(Term, usize)>,
    /// The query is nothing but its one anchor.
    pub is_plain: bool,
    pub path_terms: usize,
    /// Why the query could not be understood. It then matches nothing.
    pub problem: Option<String>,
}

impl Query {
    pub fn new(text: &str) -> Self {
        Self::at(text, &Clock::now())
    }

    fn at(text: &str, clock: &Clock) -> Self {
        let mut p = Parser { rest: text, clock, leaves: 0, path_terms: 0 };
        let (expr, problem) = match p.parse() {
            Ok(e) => (e, None),
            Err(why) => (Some(Expr::Or(Vec::new())), Some(why)),
        };
        let anchors = expr.as_ref().and_then(|e| e.required()).unwrap_or_default();
        let is_plain = matches!(expr, Some(Expr::Leaf(Leaf::Name { .. })));
        Self { expr, anchors, is_plain, path_terms: p.path_terms, problem }
    }

    /// Whether a file of this name could match. If not, it neither does now nor ever did.
    pub fn may_match(&self, name: &[u8]) -> bool {
        self.expr.as_ref().is_none_or(|e| e.on_name(name, None) != Verdict::No)
    }

    /// The parts of a folder's path and of a name in it that the search text matches, in order
    /// and without overlaps.
    pub fn highlights(&self, folder: &[u8], name: &[u8]) -> Highlights {
        let mut path = folder.to_vec();
        if path.last() != Some(&b'\\') {
            path.push(b'\\');
        }
        let name_at = path.len();
        path.extend_from_slice(name);
        let mut found = Vec::new();
        if let Some(e) = &self.expr {
            e.find_text(&path, name_at, &mut found);
        }
        found.sort_unstable_by_key(|r| r.start);
        let part = |from: usize, to: usize| {
            let mut out: Vec<Range<usize>> = Vec::new();
            for r in &found {
                let r = r.start.max(from)..r.end.min(to);
                if r.is_empty() {
                    continue;
                }
                let r = r.start - from..r.end - from;
                match out.last_mut() {
                    Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                    _ => out.push(r),
                }
            }
            out
        };
        Highlights { folder: part(0, folder.len()), name: part(name_at, path.len()) }
    }
}

/// Byte ranges.
pub struct Highlights {
    pub folder: Vec<Range<usize>>,
    pub name: Vec<Range<usize>>,
}

// ---- parsing

struct Parser<'a> {
    rest: &'a str,
    clock: &'a Clock,
    leaves: usize,
    path_terms: usize,
}

const AUDIO: &str = "aac;ac3;aif;aifc;aiff;amr;ape;au;cda;dts;flac;m3u;m3u8;m4a;m4b;mid;midi;mka;mp2;mp3;mpa;oga;ogg;opus;ra;wav;weba;wma;wv";
const VIDEO: &str = "3g2;3gp;asf;avi;divx;f4v;flv;m2ts;m4v;mkv;mov;mp4;mpeg;mpg;mts;ogv;rm;rmvb;ts;vob;webm;wmv";
const PICTURE: &str = "ai;avif;bmp;cr2;dng;gif;heic;heif;ico;jfif;jpeg;jpg;jxl;nef;png;psd;raw;svg;tga;tif;tiff;webp";
const DOCUMENT: &str =
    "chm;csv;djvu;doc;docm;docx;epub;fb2;htm;html;md;mobi;odp;ods;odt;pdf;ppt;pptx;rtf;tex;txt;xls;xlsm;xlsx;xps";
const EXECUTABLE: &str = "appx;bat;cmd;com;exe;jar;msi;msix;ps1;scr;vbs";
const ARCHIVE: &str = "7z;ace;arj;bz2;cab;gz;iso;lz;lz4;rar;tar;tbz2;tgz;txz;xz;z;zip;zst";

#[derive(Clone, Copy, Default)]
struct Modifiers {
    case: bool,
    path: bool,
    whole: bool,
    start: bool,
    end: bool,
}

impl Parser<'_> {
    fn parse(&mut self) -> Result<Option<Expr>, String> {
        let mut all = Vec::new();
        // A stray closing bracket is usually just one typed too many.
        while !self.rest.is_empty() {
            all.extend(self.all_of(0)?);
            self.rest = self.rest.trim_start().strip_prefix('>').unwrap_or(self.rest.trim_start());
        }
        Ok(group(all, Expr::And))
    }

    fn all_of(&mut self, depth: usize) -> Result<Option<Expr>, String> {
        if depth > MAX_DEPTH {
            return Err("too many nested brackets".into());
        }
        let mut all = Vec::new();
        loop {
            self.rest = self.rest.trim_start();
            if self.rest.is_empty() || self.rest.starts_with('>') {
                return Ok(group(all, Expr::And));
            }
            all.extend(self.any_of(depth)?);
        }
    }

    fn any_of(&mut self, depth: usize) -> Result<Option<Expr>, String> {
        let mut any = Vec::new();
        loop {
            self.skip_word("AND");
            any.extend(self.item(depth)?);
            self.rest = self.rest.trim_start();
            let rest = self.rest.strip_prefix('|');
            let Some(rest) = rest.or_else(|| after_word(self.rest, "OR")) else { return Ok(group(any, Expr::Or)) };
            self.rest = rest.trim_start();
        }
    }

    fn skip_word(&mut self, word: &str) -> bool {
        self.rest = self.rest.trim_start();
        let Some(rest) = after_word(self.rest, word) else { return false };
        self.rest = rest.trim_start();
        true
    }

    /// `None` for things still being typed, which should not limit the results yet.
    fn item(&mut self, depth: usize) -> Result<Option<Expr>, String> {
        let mut negate = false;
        loop {
            if let Some(rest) = self.rest.strip_prefix('!') {
                self.rest = rest.trim_start();
            } else if !self.skip_word("NOT") {
                break;
            }
            negate = !negate;
        }
        let expr = if let Some(rest) = self.rest.strip_prefix('<') {
            self.rest = rest;
            let inner = self.all_of(depth + 1)?;
            self.rest = self.rest.strip_prefix('>').unwrap_or(self.rest);
            inner
        } else {
            let word = self.word(depth > 0);
            self.leaf(&word.0, word.1, Modifiers::default())?
        };
        Ok(match expr {
            Some(e) if negate => Some(Expr::Not(Box::new(e))),
            other => other,
        })
    }

    /// The next word without its quotes, and where its quoted part began.
    fn word(&mut self, in_brackets: bool) -> (String, Option<usize>) {
        let (mut out, mut quoted, mut first_quote) = (String::new(), false, None);
        let mut end = self.rest.len();
        for (i, c) in self.rest.char_indices() {
            match c {
                '"' => {
                    quoted = !quoted;
                    first_quote = first_quote.or(Some(out.len()));
                }
                _ if quoted => out.push(c),
                // Comparisons such as size:>1mb, as opposed to brackets.
                '<' | '>' if out.ends_with(':') => out.push(c),
                // One after a regular expression closes the bracket that this is in.
                '>' if in_brackets && is_regex(&out) && ends_word(&self.rest[i + 1..]) => {
                    end = i;
                    break;
                }
                // Regular expressions have their own use for these.
                '|' | '<' | '>' if is_regex(&out) => out.push(c),
                c if c.is_whitespace() || "|<>".contains(c) => {
                    end = i;
                    break;
                }
                c => out.push(c),
            }
        }
        self.rest = &self.rest[end..];
        (out, first_quote)
    }

    fn leaf(&mut self, word: &str, quote: Option<usize>, mut m: Modifiers) -> Result<Option<Expr>, String> {
        self.leaves += 1;
        if self.leaves > MAX_LEAVES {
            return Err("the search is too long".into());
        }
        let colon = word.find(':').filter(|&i| quote.is_none_or(|q| i < q));
        let Some(colon) = colon else { return self.text(word, m) };
        let (function, value) = (word[..colon].to_lowercase(), &word[colon + 1..]);
        let inner_quote = quote.map(|q| q.saturating_sub(colon + 1));
        let one = |l| Ok(Some(Expr::Leaf(l)));
        let drive = function.len() == 1 && function.as_bytes()[0].is_ascii_alphabetic();
        if drive && (value.is_empty() || value.starts_with(['\\', '/'])) {
            m.path = true;
            return self.text(word, m);
        }
        if value.starts_with('<') && !is_range(&function) && !is_regex(word) {
            return Err(format!("brackets cannot follow {function}:, only go around it: <{function}:a|{function}:b>"));
        }
        match function.as_str() {
            "ext" => {
                // Several may be written as in *.{jpg,png}.
                let several = value.trim().trim_start_matches("*.").trim_start_matches('{').trim_end_matches('}');
                let list = several
                    .split([';', ','])
                    .map(|e| e.trim().trim_start_matches("*.").trim_start_matches('.'))
                    .filter(|e| !e.is_empty());
                // Only what follows the last dot is an extension, so tar.gz is the end of a name.
                let (ends, list): (Vec<&str>, Vec<&str>) = list.partition(|e| e.contains('.'));
                let mut any: Vec<Expr> =
                    ends.iter().map(|e| Expr::Leaf(Leaf::Glob(Glob::new(&format!("*.{e}"), false)))).collect();
                if !list.is_empty() {
                    let folded = list.iter().map(|e| e.chars().map(fold::fold).collect::<String>().into_bytes());
                    any.push(Expr::Leaf(Leaf::Extension(folded.collect())));
                }
                Ok(group(any, Expr::Or))
            }
            "noext" => self.with(Leaf::Extension(vec![Vec::new()]), value, inner_quote, m),
            "audio" => self.with(extensions(AUDIO), value, inner_quote, m),
            "video" => self.with(extensions(VIDEO), value, inner_quote, m),
            "pic" | "picture" | "image" => self.with(extensions(PICTURE), value, inner_quote, m),
            "doc" | "document" => self.with(extensions(DOCUMENT), value, inner_quote, m),
            "exe" => self.with(extensions(EXECUTABLE), value, inner_quote, m),
            "zip" | "archive" => self.with(extensions(ARCHIVE), value, inner_quote, m),
            "file" | "files" => self.with(Leaf::Folder(false), value, inner_quote, m),
            "folder" | "folders" | "dir" | "dirs" | "directory" | "directories" => {
                self.with(Leaf::Folder(true), value, inner_quote, m)
            }
            "type" | "kind" => match value.to_lowercase().as_str() {
                "" => Ok(None),
                kind @ ("file" | "files" | "folder" | "folders" | "dir" | "dirs" | "directory" | "directories"
                | "audio" | "video" | "pic" | "picture" | "image" | "doc" | "document" | "exe" | "zip"
                | "archive") => self.leaf(&format!("{kind}:"), None, m),
                "executable" => self.leaf("exe:", None, m),
                _ => self.leaf(&format!("ext:{value}"), None, m),
            },
            "name" | "filename" | "nopath" => self.leaf(value, inner_quote, m),
            "regex" | "rx" => {
                let regex = Regex::new(value, m.case)?;
                one(if m.path { Leaf::PathRegex(regex) } else { Leaf::Regex(regex) })
            }
            "parent" | "infolder" => self.parent(value),
            "in" | "under" | "within" => match folder_text(value)? {
                Some(folder) => self.text(&folder, Modifiers { path: true, ..m }),
                None => Ok(None),
            },
            "dc" | "created" | "datecreated" | "da" | "accessed" | "dateaccessed" => {
                Err("only the date modified is known; use dm:".into())
            }
            "size" => match size_range(value)? {
                Some((lo, hi)) => one(Leaf::Size(lo, hi)),
                None => Ok(None),
            },
            "dm" | "datemodified" | "modified" | "date" | "mtime" => match date_range(value, self.clock)? {
                Some((lo, hi)) => one(Leaf::Modified(lo, hi)),
                None => Ok(None),
            },
            "path" => self.leaf(value, inner_quote, Modifiers { path: true, ..m }),
            "case" => self.leaf(value, inner_quote, Modifiers { case: true, ..m }),
            "wfn" | "exact" | "wholefilename" => self.leaf(value, inner_quote, Modifiers { whole: true, ..m }),
            "startwith" => self.leaf(value, inner_quote, Modifiers { start: true, ..m }),
            "endwith" => self.leaf(value, inner_quote, Modifiers { end: true, ..m }),
            _ => Err(format!("unknown function \"{function}:\"")),
        }
    }

    /// A condition that may also be put in front of another, as in `folder:music`.
    fn with(&mut self, l: Leaf, value: &str, quote: Option<usize>, m: Modifiers) -> Result<Option<Expr>, String> {
        let mut all = vec![Expr::Leaf(l)];
        if !value.is_empty() {
            all.extend(self.leaf(value, quote, m)?);
        }
        Ok(group(all, Expr::And))
    }

    /// Everything directly in a folder.
    fn parent(&mut self, value: &str) -> Result<Option<Expr>, String> {
        let Some(folder) = folder_text(value)? else { return Ok(None) };
        let id = self.path_terms;
        self.path_terms += 1;
        // The folder must end with the text, and the name may be anything. Nothing contains a
        // NUL, so the text is never found anywhere else.
        let split = Some((Term::new(&folder, false), Term::new("", false)));
        Ok(Some(Expr::Leaf(Leaf::Path(PathTerm { whole: Term::new("\0", false), split, id }))))
    }

    fn text(&mut self, text: &str, m: Modifiers) -> Result<Option<Expr>, String> {
        let any: Vec<Expr> = braces(text)?.iter().filter_map(|t| self.plain_text(t, m)).collect();
        Ok(group(any, Expr::Or))
    }

    /// Without choices in braces.
    fn plain_text(&mut self, text: &str, m: Modifiers) -> Option<Expr> {
        if text.is_empty() {
            return None;
        }
        let text = text.replace('/', "\\");
        let is_path = m.path || text.contains('\\');
        let plain = !(m.whole || m.start || m.end);
        if is_path && plain && text.contains(['*', '?']) {
            return Some(self.path_glob(&text, m.case));
        }
        let pattern = match m {
            Modifiers { whole: true, .. } => text.clone(),
            Modifiers { start: true, .. } => format!("{text}*"),
            Modifiers { end: true, .. } => format!("*{text}"),
            _ => text.clone(),
        };
        if pattern.contains(['*', '?']) || m.whole {
            let glob = Glob::new(&pattern, m.case);
            return Some(Expr::Leaf(if is_path { Leaf::PathGlob(glob) } else { Leaf::Glob(glob) }));
        }
        let whole = Term::new(&text, m.case);
        if !is_path {
            return Some(Expr::Leaf(Leaf::Name { term: whole, id: self.leaves }));
        }
        let split = text
            .rfind('\\')
            .map(|i| (Term::new(&text[..=i], m.case), Term::new(&text[i + 1..], m.case)))
            // Text that ends in a separator is found in the folder as a whole.
            .filter(|(_, rest)| rest.len > 0);
        let id = self.path_terms;
        self.path_terms += 1;
        // With a separator last, a match within the name is impossible anyway.
        Some(Expr::Leaf(Leaf::Path(PathTerm { whole, split, id })))
    }
}

impl Parser<'_> {
    /// A pattern for the full path. The name is checked first, which is quick, and a pattern
    /// that does not start at a drive may match any folders before it, as in `src\**\*.rs`.
    fn path_glob(&mut self, text: &str, case: bool) -> Expr {
        let mut pattern = text.to_string();
        if pattern.ends_with('\\') {
            pattern.push('*');
        }
        let anchored = pattern.starts_with(['*', '\\']) || pattern.as_bytes().get(1) == Some(&b':');
        if !anchored {
            pattern.insert_str(0, "*\\");
        }
        // `\**\` stands for any number of folders, none included. Past a few, it means one or more.
        let mut patterns = vec![pattern.clone()];
        for _ in 0..3 {
            patterns = patterns
                .into_iter()
                .flat_map(|p| match p.find(r"\**\") {
                    Some(i) => vec![format!(r"{}\{}", &p[..i], &p[i + 4..]), format!(r"{}\*\{}", &p[..i], &p[i + 4..])],
                    None => vec![p],
                })
                .collect();
        }
        let globs: Vec<Expr> = patterns.iter().map(|p| Expr::Leaf(Leaf::PathGlob(Glob::new(p, case)))).collect();
        let whole = group(globs, Expr::Or).expect("at least one pattern");
        let name = &pattern[pattern.rfind('\\').map_or(0, |i| i + 1)..];
        if name.is_empty() || name.chars().all(|c| c == '*') {
            return whole;
        }
        Expr::And(vec![Expr::Leaf(Leaf::Glob(Glob::new(name, case))), whole])
    }
}

/// The text after one of the words AND, OR and NOT, which people used to other search languages
/// type. Only in capitals, which names seldom are.
fn after_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(word)?;
    rest.starts_with(char::is_whitespace).then_some(rest)
}

/// Whether a word ends before this text.
fn ends_word(rest: &str) -> bool {
    rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || "|>".contains(c))
}

/// Whether what follows the function may be compared, as in `size:<1mb`.
fn is_range(function: &str) -> bool {
    ["size", "dm", "datemodified", "modified", "date", "mtime"].contains(&function)
}

/// Whether a word being read is a regular expression.
fn is_regex(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    lower.starts_with("regex:") || lower.starts_with("rx:") || lower.contains(":regex:") || lower.contains(":rx:")
}

/// A folder as it ends a folder's path: with a `\` after it, and one before unless it starts
/// at a drive. Wildcards in front of it change nothing, as in `*\src`.
fn folder_text(value: &str) -> Result<Option<String>, String> {
    let mut folder = value.trim().replace('/', "\\").trim_start_matches(['*', '\\']).to_string();
    if value.trim().starts_with(['\\', '/']) {
        folder.insert(0, '\\');
    }
    if folder.contains(['*', '?']) {
        return Err("a folder for parent: or in: cannot have wildcards; use a pattern such as src\\**\\*.rs".into());
    }
    if folder.trim_matches('\\').is_empty() {
        return Ok(None);
    }
    if !folder.ends_with('\\') {
        folder.push('\\');
    }
    if !folder.starts_with('\\') && folder.as_bytes().get(1) != Some(&b':') {
        folder.insert(0, '\\');
    }
    Ok(Some(folder))
}

/// The texts that `a{b,c}d` stands for, as in shells: only the one without such braces.
fn braces(text: &str) -> Result<Vec<String>, String> {
    let mut texts = vec![text.to_string()];
    while let Some(at) = texts.iter().position(|t| choices(t).is_some()) {
        let more = choices(&texts[at]).expect("it has some");
        texts.splice(at..=at, more);
        if texts.len() > MAX_CHOICES {
            return Err(format!("more than {MAX_CHOICES} combinations of what is in {{ }}"));
        }
    }
    Ok(texts)
}

/// With each choice of the first braces.
fn choices(text: &str) -> Option<Vec<String>> {
    let open = text.find('{')?;
    let close = open + text[open..].find('}')?;
    let inside = &text[open + 1..close];
    let with = |choice| format!("{}{choice}{}", &text[..open], &text[close + 1..]);
    inside.contains(',').then(|| inside.split(',').take(MAX_CHOICES + 1).map(with).collect())
}

fn group(mut all: Vec<Expr>, wrap: fn(Vec<Expr>) -> Expr) -> Option<Expr> {
    match all.len() {
        0 => None,
        1 => all.pop(),
        _ => Some(wrap(all)),
    }
}

fn extensions(list: &str) -> Leaf {
    Leaf::Extension(list.split(';').map(|e| e.as_bytes().to_vec()).collect())
}

/// Splits `>=x`, `a..b` and plain `x` into inclusive-exclusive bounds, given what `x` spans.
/// Spans run from a start up to but not including an end.
fn range(value: &str, span: impl Fn(&str) -> Result<(u64, u64), String>) -> Result<Option<(u64, u64)>, String> {
    let value = value.trim();
    if let Some((a, b)) = value.split_once("..") {
        let lo = if a.is_empty() { 0 } else { span(a)?.0 };
        let hi = if b.is_empty() { u64::MAX } else { span(b)?.1 };
        return Ok(Some((lo, hi)));
    }
    let operators = [">=", "<=", ">", "<", "="];
    let op = operators.into_iter().find(|op| value.starts_with(op)).unwrap_or("");
    let operand = value[op.len()..].trim();
    if operand.is_empty() {
        return Ok(None);
    }
    let (start, end) = span(operand)?;
    Ok(Some(match op {
        ">=" => (start, u64::MAX),
        "<=" => (0, end),
        ">" => (end, u64::MAX),
        "<" => (0, start),
        _ => (start, end),
    }))
}

/// Inclusive bounds.
fn size_range(value: &str) -> Result<Option<(u64, u64)>, String> {
    const KB: u64 = 1 << 10;
    const MB: u64 = 1 << 20;
    let span = |s: &str| {
        let named = match s.to_lowercase().as_str() {
            "empty" => Some((0, 1)),
            "tiny" => Some((1, 10 * KB + 1)),
            "small" => Some((10 * KB + 1, 100 * KB + 1)),
            "medium" => Some((100 * KB + 1, MB + 1)),
            "large" => Some((MB + 1, 16 * MB + 1)),
            "huge" => Some((16 * MB + 1, 128 * MB + 1)),
            "gigantic" => Some((128 * MB + 1, u64::MAX)),
            _ => None,
        };
        if let Some(n) = named {
            return Ok(n);
        }
        let bytes = parse_size(s).ok_or(format!("\"{s}\" is not a size"))?;
        Ok((bytes, bytes.saturating_add(1)))
    };
    Ok(range(value, span)?.map(|(lo, hi)| if hi > lo { (lo, hi - 1) } else { (1, 0) }))
}

fn parse_size(s: &str) -> Option<u64> {
    let lower = s.to_lowercase();
    let digits = lower.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(lower.len());
    let shift = match lower[digits..].trim() {
        "" | "b" => 0,
        "k" | "kb" => 10,
        "m" | "mb" => 20,
        "g" | "gb" => 30,
        "t" | "tb" => 40,
        _ => return None,
    };
    let number: f64 = lower[..digits].parse().ok()?;
    let bytes = number * (1u64 << shift) as f64;
    (bytes <= u64::MAX as f64 / 2.0).then_some(bytes.round() as u64)
}

// ---- dates

/// Days since 1970-01-01 in the proleptic Gregorian calendar.
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m, doy - (153 * mp + 2) / 5 + 1)
}

pub struct Clock {
    /// Today in local time, in days since 1970.
    today: i64,
    now: u64,
    /// Unix time of local midnight.
    midnight: fn(i64) -> u64,
}

impl Clock {
    fn now() -> Self {
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        let mut t = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut t) };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        Self {
            today: days(t.wYear as i64, t.wMonth as i64, t.wDay as i64),
            now: now.map_or(0, |d| d.as_secs()),
            midnight: local_midnight,
        }
    }
}

fn local_midnight(day: i64) -> u64 {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::TzSpecificLocalTimeToSystemTime;
    let plain = day.max(0) as u64 * 86_400;
    let (y, m, d) = civil(day);
    unsafe {
        let mut local: SYSTEMTIME = std::mem::zeroed();
        (local.wYear, local.wMonth, local.wDay) = (y as u16, m as u16, d as u16);
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        if day < 0 || TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) == 0 {
            return plain;
        }
        let secs = days(utc.wYear as i64, utc.wMonth as i64, utc.wDay as i64) * 86_400
            + utc.wHour as i64 * 3600
            + utc.wMinute as i64 * 60;
        secs.max(0) as u64
    }
}

fn date_range(value: &str, clock: &Clock) -> Result<Option<(u64, u64)>, String> {
    range(value, |s| date_span(s, clock).ok_or(format!("\"{s}\" is not a date")))
}

fn date_span(s: &str, clock: &Clock) -> Option<(u64, u64)> {
    let s = s.to_lowercase();
    let today = clock.today;
    let (year, month, _) = civil(today);
    // 1970-01-01 was a Thursday; weeks start on Monday.
    let monday = today - (today + 3).rem_euclid(7);
    let month_start = |offset: i64| {
        let months = year * 12 + month - 1 + offset;
        days(months.div_euclid(12), months.rem_euclid(12) + 1, 1)
    };
    let span = |from: i64, to: i64| Some(((clock.midnight)(from), (clock.midnight)(to)));
    match s.as_str() {
        "today" => return span(today, today + 1),
        "yesterday" => return span(today - 1, today),
        "thisweek" => return span(monday, monday + 7),
        "lastweek" => return span(monday - 7, monday),
        "thismonth" => return span(month_start(0), month_start(1)),
        "lastmonth" => return span(month_start(-1), month_start(0)),
        "thisyear" => return span(days(year, 1, 1), days(year + 1, 1, 1)),
        "lastyear" => return span(days(year - 1, 1, 1), days(year, 1, 1)),
        _ => {}
    }
    if let Some(rest) = s.strip_prefix("last").or_else(|| s.strip_prefix("past")) {
        let digits = rest.find(|c: char| !c.is_ascii_digit())?;
        let n: u64 = rest[..digits].parse().ok().filter(|&n| n < 100_000)?;
        let seconds = match rest[digits..].trim_end_matches('s') {
            "minute" | "min" => 60,
            "hour" => 3600,
            "day" => 86_400,
            "week" => 7 * 86_400,
            "month" => 30 * 86_400,
            "year" => 365 * 86_400,
            _ => return None,
        };
        return Some((clock.now.saturating_sub(n * seconds), clock.now + 86_400));
    }
    let parts: Vec<i64> = s.split('-').map(|p| p.parse().ok().filter(|n| *n >= 0)).collect::<Option<_>>()?;
    let valid_year = |y: i64| (1970..=2200).contains(&y);
    match parts[..] {
        [y] if valid_year(y) => span(days(y, 1, 1), days(y + 1, 1, 1)),
        [y, m] if valid_year(y) && (1..=12).contains(&m) => {
            let next = if m == 12 { days(y + 1, 1, 1) } else { days(y, m + 1, 1) };
            span(days(y, m, 1), next)
        }
        [y, m, d] if valid_year(y) && (1..=12).contains(&m) && civil(days(y, m, d)) == (y, m, d) => {
            span(days(y, m, d), days(y, m, d) + 1)
        }
        _ => None,
    }
}

/// What can be typed in a search, in groups: what to type, and what it finds, with more to type
/// between backticks.
pub const SYNTAX: &[(&str, &[(&str, &str)])] = &[
    (
        "Words",
        &[
            ("abc def", "both, anywhere in the name"),
            ("abc|def", "either; also `OR`"),
            ("!abc", "not; also `NOT`"),
            ("\"a b\"", "exact phrase, spaces and all"),
            ("<a|b> c", "grouping"),
        ],
    ),
    (
        "Patterns",
        &[
            ("* ?", "any text, any one character; the whole name must match"),
            ("{a,b}", "choices, e.g. `*.{jpg,png}`"),
            ("regex:^a.*z$", "regular expression on the name"),
        ],
    ),
    (
        "Folders",
        &[
            ("C:\\Users\\", "a term with `\\` matches the full path, e.g. `src\\**\\*.rs`"),
            ("path:abc", "anywhere in the full path; `path:regex:` for a regular expression"),
            ("parent:C:\\dir", "directly in a folder"),
            ("in:C:\\dir", "anywhere under a folder"),
        ],
    ),
    (
        "Kind, size and date",
        &[
            ("ext:jpg;png", "extensions"),
            ("noext:", "names without an extension"),
            ("file: folder:", "only files, only folders"),
            ("pic: doc: exe:", "kinds of files; also `audio:`, `video:`, `zip:`"),
            ("size:>1mb", "also `10kb..2mb`, `empty`, `tiny`, `small`, `medium`, `large`, `huge`, `gigantic`"),
            (
                "dm:today",
                "date modified; also `yesterday`, `thisweek`, `lastmonth`, `last7days`, `2024`, `2024-05`, \
                 `>=2024-05-31`, `2023..2024`",
            ),
        ],
    ),
    (
        "Name",
        &[
            ("case:Abc", "match case"),
            ("exact:a.txt", "the whole name"),
            ("startwith:a", "names that start with this"),
            ("endwith:z", "names that end with this"),
        ],
    ),
];

/// Text from `SYNTAX` without the marks around what to type.
pub fn plain(text: &str) -> String {
    text.replace('`', "")
}

/// The syntax as text for a terminal, in two columns.
pub fn help() -> String {
    let width = SYNTAX.iter().flat_map(|(_, rows)| rows.iter()).map(|(code, _)| code.len()).max().unwrap_or(0);
    let groups: Vec<String> = SYNTAX
        .iter()
        .map(|(title, rows)| {
            let rows: String =
                rows.iter().map(|(code, meaning)| format!("\n  {code:width$}  {}", plain(meaning))).collect();
            format!("{title}{rows}")
        })
        .collect();
    groups.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-30, a Monday, at noon, in a place without time zones.
    fn clock() -> Clock {
        let today = days(2026, 11, 30);
        Clock { today, now: today as u64 * 86_400 + 43_200, midnight: |d| d as u64 * 86_400 }
    }

    fn query(text: &str) -> Query {
        Query::at(text, &clock())
    }

    struct File(&'static str, Meta);
    impl Candidate for File {
        fn name(&self) -> &[u8] {
            self.0.rsplit('\\').next().unwrap().as_bytes()
        }
        fn meta(&self) -> Meta {
            self.1
        }
        fn folder(&self, t: &PathTerm) -> (bool, bool) {
            let folder = &self.0.as_bytes()[..self.0.len() - self.name().len()];
            (t.whole.is_in(folder), t.split.as_ref().is_some_and(|s| s.0.ends(folder)))
        }
        fn full_path(&self) -> Vec<u8> {
            self.0.into()
        }
    }

    fn files() -> Vec<File> {
        let day = |y, m, d| days(y, m, d) as u32 * 86_400 + 3600;
        let f = |p, size, modified| File(p, Meta { modified, size, is_dir: false, ..Default::default() });
        let d = |p| File(p, Meta { modified: day(2020, 1, 1), is_dir: true, ..Default::default() });
        vec![
            f(r"C:\Music\Song One.mp3", 5 << 20, day(2026, 11, 30)),
            f(r"C:\Music\live\song two.FLAC", 40 << 20, day(2026, 11, 29)),
            f(r"C:\Docs\Отчёт 2024.docx", 20 << 10, day(2026, 10, 15)),
            f(r"D:\src\main.rs", 900, day(2025, 6, 1)),
            f(r"D:\src\Makefile", 0, day(2024, 2, 29)),
            d(r"C:\Music"),
            d(r"D:\src\music.bak"),
        ]
    }

    /// Numbers of the files a query matches. Also checks that the name-only verdict agrees and
    /// that every match contains an anchor.
    fn hits(text: &str) -> Vec<usize> {
        let q = query(text);
        assert_eq!(q.problem, None, "{text}");
        let Some(e) = &q.expr else { return (0..files().len()).collect() };
        let mut out = Vec::new();
        for (i, f) in files().iter().enumerate() {
            let hit = e.on_file(f);
            match e.on_name(f.name(), None) {
                Yes => assert!(hit, "{text} on {}", f.0),
                No => assert!(!hit, "{text} on {}", f.0),
                Depends => {}
            }
            if hit {
                out.push(i);
                let anchored = q.anchors.iter().any(|(t, _)| t.is_in(f.name()));
                assert!(q.anchors.is_empty() || anchored, "{text} on {}", f.0);
            }
        }
        out
    }

    #[test]
    fn words_and_operators() {
        assert_eq!(hits("song"), [0, 1]);
        assert_eq!(hits("song one"), [0]);
        assert_eq!(hits("\"song t\""), [1]);
        assert_eq!(hits("\"song one\"|main"), [0, 3]);
        assert_eq!(hits("one | two | main"), [0, 1, 3]);
        // "Or" binds tighter than "and".
        assert_eq!(hits("song one|two"), [0, 1]);
        assert_eq!(hits("<song one>|main"), [0, 3]);
        assert_eq!(hits("song !one"), [1]);
        assert_eq!(hits("!<song|m>"), [2]);
        assert_eq!(hits("! song music"), [5, 6]);
        assert_eq!(hits("ОТЧЁТ"), [2]);
        assert_eq!(hits("case:Song"), [0]);
        assert_eq!(hits("case:m"), [0, 3, 6]);
    }

    #[test]
    fn wildcards_and_extensions() {
        assert_eq!(hits("*.mp3"), [0]);
        assert_eq!(hits("song*"), [0, 1]);
        assert_eq!(hits("*song"), [] as [usize; 0]);
        assert_eq!(hits("m?in.rs"), [3]);
        assert_eq!(hits("*ё?*"), [2]);
        assert_eq!(hits("ext:mp3;flac"), [0, 1]);
        assert_eq!(hits("ext:.rs"), [3]);
        assert_eq!(hits("!ext:mp3;flac;docx;rs;bak"), [4, 5]);
        assert_eq!(hits("noext:"), [4, 5]);
        assert_eq!(hits("audio:"), [0, 1]);
        assert_eq!(hits("audio:two"), [1]);
        assert_eq!(hits("exact:main.rs"), [3]);
        assert_eq!(hits("exact:main"), [] as [usize; 0]);
        assert_eq!(hits("startwith:ma"), [3, 4]);
        assert_eq!(hits("endwith:file"), [4]);
    }

    #[test]
    fn paths() {
        assert_eq!(hits("path:music"), [0, 1, 5, 6]);
        assert_eq!(hits(r"music\"), [0, 1]);
        assert_eq!(hits(r"music\song"), [0]);
        assert_eq!(hits(r"c:\music"), [0, 1, 5]);
        assert_eq!(hits("c:/music/live"), [1]);
        assert_eq!(hits("d:"), [3, 4, 6]);
        assert_eq!(hits(r"d:\ !src\m"), [] as [usize; 0]);
        assert_eq!(hits(r"c:\*.mp3"), [0]);
        assert_eq!(hits(r"c:\*song*"), [0, 1]);
        assert_eq!(hits(r"song d:|live\"), [1]);
        assert_eq!(hits(r#""c:\music\song o""#), [0]);
    }

    #[test]
    fn what_other_tools_taught_people() {
        assert_eq!(hits("dir:"), [5, 6]);
        assert_eq!(hits("directory:music"), [5, 6]);
        assert_eq!(hits("type:folder"), [5, 6]);
        assert_eq!(hits("type:file song"), [0, 1]);
        assert_eq!(hits("kind:audio"), [0, 1]);
        assert_eq!(hits("type:rs"), [3]);
        assert_eq!(hits("name:main"), [3]);
        assert_eq!(hits("modified:2026"), [0, 1, 2]);
        assert_eq!(hits("song OR main"), [0, 1, 3]);
        assert_eq!(hits("song AND one"), [0]);
        assert_eq!(hits("song NOT one"), [1]);
        assert_eq!(hits("NOT song music"), [5, 6]);
        assert_eq!(hits("ORANGE"), [] as [usize; 0]);
        assert_eq!(hits("*.{mp3,flac}"), [0, 1]);
        assert_eq!(hits("{main,make}*"), [3, 4]);
        assert_eq!(hits("{GUID}"), [] as [usize; 0]);
        assert_eq!(hits("src/**/*.rs"), [3]);
        assert_eq!(hits("**/*.rs"), [3]);
        assert_eq!(hits(r"music\**"), [0, 1]);
        assert_eq!(hits(r"c:\music\*.mp3"), [0]);
        assert_eq!(hits(r"parent:c:\music"), [0]);
        assert_eq!(hits("parent:music"), [0]);
        assert_eq!(hits("parent:c:/"), [5]);
        assert_eq!(hits(r"in:c:\music"), [0, 1]);
        assert_eq!(hits("infolder:live"), [1]);
        assert_eq!(hits(r"parent:*\music\live"), [1]);
        assert_eq!(hits(r"parent:**/live/"), [1]);
        assert!(query(r"parent:c:\*\live").problem.is_some());
        assert_eq!(hits(r"regex:^song.*\.(mp3|flac)$"), [0, 1]);
        assert_eq!(hits(r"regex:\d{4}"), [2]);
        assert_eq!(hits("regex:^m|^s"), [0, 1, 3, 4, 5, 6]);
        assert_eq!(hits(r"path:regex:^d:.*\.rs$"), [3]);
        assert_eq!(hits("case:regex:^S"), [0]);
        assert!(query("created:today").problem.unwrap().contains("dm:"));
        assert!(query("regex:[").problem.is_some());
    }

    #[test]
    fn sizes_and_kinds() {
        assert_eq!(hits("size:>1mb"), [0, 1]);
        assert_eq!(hits("size:>=5mb size:<=5mb"), [0]);
        assert_eq!(hits("size:1kb..10mb"), [0, 2]);
        assert_eq!(hits("size:..900"), [3, 4]);
        assert_eq!(hits("size:900"), [3]);
        assert_eq!(hits("size:0.5mb..6mb"), [0]);
        assert_eq!(hits("size:empty"), [4]);
        assert_eq!(hits("size:huge"), [1]);
        assert_eq!(hits("size:<0"), [] as [usize; 0]);
        assert_eq!(hits("folder:"), [5, 6]);
        assert_eq!(hits("folder:music"), [5, 6]);
        assert_eq!(hits("file:m"), [0, 3, 4]);
        assert_eq!(hits("!folder: m"), [0, 3, 4]);
        assert_eq!(hits("size:>1mb|folder:"), [0, 1, 5, 6]);
    }

    #[test]
    fn dates() {
        assert_eq!(hits("dm:today"), [0]);
        assert_eq!(hits("dm:yesterday"), [1]);
        assert_eq!(hits("dm:thisweek"), [0]);
        assert_eq!(hits("dm:lastweek"), [1]);
        assert_eq!(hits("dm:lastmonth"), [2]);
        assert_eq!(hits("dm:lastyear"), [3]);
        assert_eq!(hits("dm:last2days"), [0, 1]);
        assert_eq!(hits("dm:2024"), [4]);
        assert_eq!(hits("dm:2024-02"), [4]);
        assert_eq!(hits("dm:2024-02-29"), [4]);
        assert_eq!(hits("dm:>2025-06-01"), [0, 1, 2]);
        assert_eq!(hits("dm:>=2025-06-01"), [0, 1, 2, 3]);
        assert_eq!(hits("dm:<2024"), [5, 6]);
        assert_eq!(hits("dm:2024..2025"), [3, 4]);
    }

    #[test]
    fn unfinished_input_does_not_hide_everything() {
        let all: Vec<usize> = (0..7).collect();
        for text in
            ["", " ", "|", "!", "<", ">", "\"", "ext:", "size:", "size:>", "dm:", "<>", "path:", "case:", "!!", "><"]
        {
            assert_eq!(hits(text), all, "{text:?}");
        }
        assert_eq!(hits("song |"), [0, 1]);
        assert_eq!(hits("<song"), [0, 1]);
        assert_eq!(hits("\"song"), [0, 1]);
    }

    #[test]
    fn explains_problems() {
        for text in ["size:abc", "dm:2024-13", "dm:2023-02-29", "foo:bar", "dm:last7", "size:-1"] {
            assert!(query(text).problem.is_some(), "{text}");
        }
        assert!(query(&"<".repeat(5000)).problem.is_some());
        assert!(query(&"a ".repeat(500)).problem.is_some());
        assert!(query(&"!".repeat(5001)).problem.is_none());
    }

    #[test]
    fn short_searches_are_quick_to_read() {
        let started = std::time::Instant::now();
        assert!(query(&"{a,b}".repeat(40)).problem.is_some());
        assert!(query(&format!("{{{}}}", "a,".repeat(500))).problem.is_some());
        assert!(query(&format!("regex:{}{}{}", "(".repeat(20), "x{0}", "){1000}".repeat(20))).problem.is_none());
        assert!(query(&format!("regex:a{}", "?".repeat(20_000))).problem.is_some());
        assert!(started.elapsed().as_secs() < 2);
    }

    #[test]
    fn brackets_around_functions() {
        let songs = hits("song");
        assert_eq!(hits("<regex:^song>"), songs);
        assert_eq!(hits("<regex:^song|nothing>"), songs);
        assert_eq!(hits("ext:{mp3,nothing}"), hits("ext:mp3"));
        assert_eq!(hits("ext:*.{mp3,nothing}"), hits("ext:mp3"));
        assert_eq!(hits("size:<1mb"), hits("<size:<1mb>"));
        assert!(query("ext:<mp3|txt>").problem.is_some());
    }

    #[test]
    fn arbitrary_input_never_panics() {
        let parts = [
            "a", "ё", "<", ">", "|", "!", "\"", ":", "size:", "dm:", "ext:", "path:", "\\", "/", "*", "?", " ", "..",
            "=", "1", "mb", "c:", "-", "last",
        ];
        let mut seed = 0x1234_5678_9ABC_DEF1u64;
        for _ in 0..200_000 {
            let mut text = String::new();
            for _ in 0..seed % 9 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                text += parts[(seed >> 9) as usize % parts.len()];
            }
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            if query(&text).problem.is_none() {
                hits(&text);
            }
        }
    }

    #[test]
    fn globs_are_not_exponential() {
        let g = Glob::new(&"*a".repeat(60), false);
        assert!(!g.matches(&[b'a'; 59]));
        assert!(g.matches(&[b'a'; 255]));
        assert!(!g.matches(&[[b'a'; 254].as_slice(), b"b"].concat()));
    }

    #[test]
    fn calendar() {
        assert_eq!(days(1970, 1, 1), 0);
        for d in (0..80_000).step_by(17) {
            let (y, m, day) = civil(d);
            assert_eq!(days(y, m, day), d);
        }
        assert_eq!(civil(days(2024, 2, 29) + 1), (2024, 3, 1));
        // Real time zones differ from UTC by less than a day.
        assert!((local_midnight(20_000) as i64 - 20_000 * 86_400).abs() <= 14 * 3600);
    }

    #[test]
    fn finds_what_matched() {
        // Marks matches in the folder and the name with brackets.
        let show = |text: &str, folder: &str, name: &str| {
            let h = query(text).highlights(folder.as_bytes(), name.as_bytes());
            let mark = |s: &str, ranges: &[Range<usize>]| {
                let mut s = s.to_string();
                for r in ranges.iter().rev() {
                    s.insert(r.end, ']');
                    s.insert(r.start, '[');
                }
                s
            };
            format!("{} {}", mark(folder, &h.folder), mark(name, &h.name))
        };
        for (text, want) in [
            ("", r"C:\Ab\ab cAbab.txt"),
            ("ab", r"C:\Ab\ab c[Abab].txt"),
            ("b t", r"C:\Ab\ab cA[b]a[b].[t]x[t]"),
            ("ba | cab", r"C:\Ab\ab [cAba]b.txt"),
            ("case:ab", r"C:\Ab\ab cAb[ab].txt"),
            ("!ab txt", r"C:\Ab\ab cAbab.[txt]"),
            ("path:ab", r"C:\[Ab]\[ab] c[Abab].txt"),
            (r"ab\c", r"C:\Ab\[ab] [c]Abab.txt"),
            (r"c:\ab\", r"[C:\Ab\]ab cAbab.txt"),
            (r"\ab\", r"C:[\Ab\ab] cAbab.txt"),
            ("*.txt", r"C:\Ab\ab cAbab[.txt]"),
            ("c*b.t?t", r"C:\Ab\ab [c]Aba[b.t]x[t]"),
            ("*.jpg", r"C:\Ab\ab cAbab.txt"),
            ("exact:cabab.txt", r"C:\Ab\ab [cAbab.txt]"),
            ("startwith:ca", r"C:\Ab\ab [cA]bab.txt"),
            (r"c:\*\c*", r"[C:\]Ab\ab [c]Abab.txt"),
            ("ext:txt size:<1mb", r"C:\Ab\ab cAbab.txt"),
            ("audio:abab", r"C:\Ab\ab c[Abab].txt"),
            ("foo:", r"C:\Ab\ab cAbab.txt"),
        ] {
            assert_eq!(show(text, r"C:\Ab\ab", "cAbab.txt"), want, "{text}");
        }
        assert_eq!(show("aa", "C:", "aaa"), "C: [aaa]");
        assert_eq!(show("ОТЧ", "C:", "мой Отчет"), "C: мой [Отч]ет");
    }
}
