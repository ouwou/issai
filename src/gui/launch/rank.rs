//! How well something typed fits a name: by its beginning, its words, their initials, anywhere
//! in it, and with a slip of the finger.

#![allow(clippy::single_range_in_vec_init, reason = "a list of one range is meant")]

use std::ops::Range;

use crate::fold::fold;

/// A name, taken apart once so that comparing it is quick.
#[derive(Clone, Default)]
pub struct Name {
    /// Without case.
    chars: Vec<char>,
    /// Where each of them is in the text, in bytes, and the end.
    at: Vec<usize>,
    /// Where words begin.
    starts: Vec<usize>,
}

impl Name {
    pub fn new(text: &str) -> Self {
        let original: Vec<char> = text.chars().collect();
        let mut at: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
        at.push(text.len());
        let begins = |&i: &usize| {
            let c = original[i];
            let Some(before) = i.checked_sub(1).map(|b| original[b]) else { return true };
            c.is_alphanumeric()
                && (!before.is_alphanumeric()
                    || c.is_uppercase() && before.is_lowercase()
                    || c.is_numeric() != before.is_numeric())
        };
        let starts = (0..original.len()).filter(begins).collect();
        Self { chars: original.into_iter().map(fold).collect(), at, starts }
    }

    fn bytes(&self, chars: Range<usize>) -> Range<usize> {
        self.at[chars.start]..self.at[chars.end]
    }
}

/// What was typed.
#[derive(Clone, Default)]
pub struct Typed {
    whole: Vec<char>,
    words: Vec<Vec<char>>,
}

impl Typed {
    pub fn new(text: &str) -> Self {
        let whole: Vec<char> = text.trim().chars().map(fold).collect();
        let words = whole.split(|c| c.is_whitespace()).filter(|w| !w.is_empty()).map(<[char]>::to_vec).collect();
        Self { whole, words }
    }

    pub fn len(&self) -> usize {
        self.whole.len()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fit {
    /// Up to 100.
    pub score: f32,
    /// The parts of the name that matched, in bytes.
    pub marks: Vec<Range<usize>>,
}

/// `others` are further names of the same thing, such as that of its program.
pub fn fit(typed: &Typed, name: &Name, others: &[Name]) -> Option<Fit> {
    if typed.whole.is_empty() {
        return None;
    }
    if name.chars.starts_with(&typed.whole) {
        let rest = name.chars.len() - typed.whole.len();
        let score = if rest == 0 { 100.0 } else { 94.0 - rest.min(30) as f32 * 0.2 };
        return Some(Fit { score, marks: vec![name.bytes(0..typed.whole.len())] });
    }
    let (mut sum, mut marks) = (0.0, Vec::new());
    for word in &typed.words {
        let own = word_fit(word, name);
        // Nobody sees those, so they count a little less.
        let other = others.iter().filter_map(|o| word_fit(word, o)).map(|f| f.0 * 0.92).fold(0.0, f32::max);
        match own {
            Some((score, found)) if score >= other => {
                sum += score;
                marks.extend(found);
            }
            _ if other > 0.0 => sum += other,
            _ => return None,
        }
    }
    Some(Fit { score: sum / typed.words.len() as f32, marks: joined(marks, name) })
}

fn joined(mut marks: Vec<Range<usize>>, name: &Name) -> Vec<Range<usize>> {
    marks.sort_by_key(|m| m.start);
    let mut out: Vec<Range<usize>> = Vec::new();
    for m in marks {
        match out.last_mut() {
            Some(last) if m.start <= last.end => last.end = last.end.max(m.end),
            _ => out.push(m),
        }
    }
    out.into_iter().map(|m| name.bytes(m)).collect()
}

fn word_fit(word: &[char], name: &Name) -> Option<(f32, Vec<Range<usize>>)> {
    let n = word.len();
    // The beginning of a word, the earlier the better.
    for (order, &s) in name.starts.iter().enumerate() {
        if name.chars[s..].starts_with(word) {
            let whole = name.chars.get(s + n).is_none_or(|c| !c.is_alphanumeric());
            let score = if order == 0 { 82.0 } else { 76.0 - order.min(6) as f32 } + if whole { 5.0 } else { 0.0 };
            return Some((score, vec![s..s + n]));
        }
    }
    if n >= 2
        && let Some((skipped, parts)) = pieces(word, name)
    {
        // All the initials, as names are shortened: hardly a coincidence.
        if parts.len() == n && name.starts.len() == n {
            return Some((if n >= 3 { 92.0 } else { 88.0 }, parts));
        }
        return Some((71.0 - skipped as f32 * 4.0 - parts.len().min(5) as f32, parts));
    }
    if n >= 3
        && let Some(s) = name.chars.windows(n).position(|w| w == word)
    {
        return Some((50.0, vec![s..s + n]));
    }
    if n >= 4
        && let Some(found) = misspelt(word, name)
    {
        return Some(found);
    }
    if n >= 3 { scattered(word, name) } else { None }
}

/// As the beginnings of several words, in order: "vsc" or "visco" for Visual Studio Code. Also how
/// many words were left out between them.
fn pieces(word: &[char], name: &Name) -> Option<(usize, Vec<Range<usize>>)> {
    fn from(word: &[char], name: &Name, first: usize, tries: &mut u32) -> Option<(usize, Vec<Range<usize>>)> {
        if word.is_empty() {
            return Some((0, Vec::new()));
        }
        let mut best: Option<(usize, Vec<Range<usize>>)> = None;
        for (skipped, &s) in name.starts.get(first..)?.iter().enumerate().take(4) {
            *tries = tries.checked_sub(1)?;
            let same = name.chars[s..].iter().zip(word).take_while(|(a, b)| a == b).count();
            for take in (1..=same).rev() {
                let next = name.starts.partition_point(|&o| o < s + take);
                if let Some((more, mut rest)) = from(&word[take..], name, next.max(first + skipped + 1), tries) {
                    let total = skipped + more;
                    if best.as_ref().is_none_or(|b| total < b.0) {
                        rest.insert(0, s..s + take);
                        best = Some((total, rest));
                    }
                    break;
                }
            }
        }
        best
    }
    // Names of many equal words would take forever otherwise.
    let mut tries = 200;
    from(word, name, 0, &mut tries).filter(|(skipped, _)| *skipped <= 2)
}

/// The beginning of a word with a letter too many, missing, wrong, or swapped with the next.
fn misspelt(word: &[char], name: &Name) -> Option<(f32, Vec<Range<usize>>)> {
    let n = word.len();
    let allowed = if n >= 8 { 2 } else { 1 };
    let mut best: Option<(usize, usize, usize)> = None;
    for &s in &name.starts {
        for len in n.saturating_sub(allowed)..=n + allowed {
            let Some(part) = name.chars.get(s..s + len) else { break };
            let far = distance(word, part, allowed);
            if far <= allowed && best.is_none_or(|b| far < b.0) {
                best = Some((far, s, len));
            }
        }
    }
    let (far, s, len) = best?;
    // The first letter is rarely the wrong one.
    let first = if name.chars[s] == word[0] { 0.0 } else { 6.0 };
    Some((58.0 - far as f32 * 8.0 - first, vec![s..s + len]))
}

/// How many letters have to be added, removed, changed or swapped. Anything above `most` is the same.
fn distance(a: &[char], b: &[char], most: usize) -> usize {
    if a.len().abs_diff(b.len()) > most {
        return most + 1;
    }
    let mut before: Vec<usize> = Vec::new();
    let mut last: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut row = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let same = a[i - 1] == b[j - 1];
            row[j] = (last[j] + 1).min(row[j - 1] + 1).min(last[j - 1] + !same as usize);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                row[j] = row[j].min(before[j - 2] + 1);
            }
        }
        if row.iter().all(|&d| d > most) {
            return most + 1;
        }
        before = std::mem::replace(&mut last, row);
    }
    last[b.len()]
}

/// All the letters in order, close to each other, from the beginning of a word on.
fn scattered(word: &[char], name: &Name) -> Option<(f32, Vec<Range<usize>>)> {
    let mut best: Option<(usize, Vec<Range<usize>>)> = None;
    for &s in &name.starts {
        let (mut at, mut marks) = (s, Vec::new());
        for (i, c) in word.iter().enumerate() {
            let Some(found) = name.chars[at..].iter().position(|x| x == c) else { break };
            if i == 0 && found != 0 {
                break;
            }
            marks.push(at + found..at + found + 1);
            at += found + 1;
        }
        let span = at - s;
        if marks.len() == word.len() && span <= word.len() * 2 + 1 && best.as_ref().is_none_or(|b| span < b.0) {
            best = Some((span, marks));
        }
    }
    let (span, marks) = best?;
    Some((42.0 - (span - word.len()) as f32 * 1.5, marks))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(typed: &str, name: &str) -> f32 {
        fit(&Typed::new(typed), &Name::new(name), &[]).map_or(0.0, |f| f.score)
    }

    fn marked(typed: &str, name: &str) -> String {
        let found = fit(&Typed::new(typed), &Name::new(name), &[]).unwrap();
        found.marks.iter().map(|m| &name[m.clone()]).collect::<Vec<_>>().join("|")
    }

    #[test]
    fn finds_what_was_meant() {
        for (typed, name) in [
            ("ble", "Blender"),
            ("blender", "blender 4.5"),
            ("code", "Visual Studio Code"),
            ("vsc", "Visual Studio Code"),
            ("visco", "Visual Studio Code"),
            ("studio visual", "Visual Studio Code"),
            ("pp", "PowerPoint"),
            ("wt", "Windows Terminal"),
            ("blnder", "Blender"),
            ("belnder", "Blender"),
            ("blemder", "Blender"),
            ("discrod", "Discord"),
            ("photohsop", "Adobe Photoshop 2026"),
            ("spfy", "Spotify"),
            ("ÜBER", "über uns"),
            ("ps5", "PS5 Remote"),
        ] {
            assert!(score(typed, name) > 30.0, "{typed} should find {name}: {}", score(typed, name));
        }
        for (typed, name) in
            [("xyz", "Blender"), ("bl", "Visual"), ("code x", "Code"), ("", "a"), ("abcd", "abxxxxxxcd")]
        {
            assert_eq!(score(typed, name), 0.0, "{typed} should not find {name}");
        }
    }

    #[test]
    fn prefers_the_better_fit() {
        let order = [
            score("note", "Note"),
            score("note", "Notepad"),
            score("note", "Nice Old Tiny Editor"),
            score("note", "Sticky Notes"),
            score("note", "New Old Text Editor for All"),
            score("note", "Keynote"),
        ];
        assert!(order.is_sorted_by(|a, b| a > b), "{order:?}");
        assert!(score("vs", "Visual Studio") > score("vs", "Developer PowerShell for VS"));
        assert!(score("blender", "Blender 4.5") > score("blender", "Uninstall Blender"));
        assert!(score("notepda", "Notepad") > 0.0 && score("notepda", "Notepad") < score("notepad", "Notepad"));
    }

    #[test]
    fn marks_what_matched() {
        assert_eq!(marked("vsc", "Visual Studio Code"), "V|S|C");
        assert_eq!(marked("code vis", "Visual Studio Code"), "Vis|Code");
        assert_eq!(marked("ble", "Blender"), "Ble");
        assert_eq!(marked("отч", "Мой отчёт"), "отч");
        // By another of its names: nothing to mark.
        let found = fit(&Typed::new("winword"), &Name::new("Word"), &[Name::new("WINWORD")]).unwrap();
        assert!(found.marks.is_empty() && found.score > 60.0);
    }

    #[test]
    fn counts_differences() {
        let d = |a: &str, b: &str| distance(&a.chars().collect::<Vec<_>>(), &b.chars().collect::<Vec<_>>(), 2);
        assert_eq!(
            [d("abc", "abc"), d("abc", "acb"), d("abc", "ab"), d("abc", "xyz"), d("a", "abcde")],
            [0, 1, 1, 3, 3]
        );
    }

    #[test]
    fn stays_quick_with_odd_names() {
        let long = "a ".repeat(200);
        let start = std::time::Instant::now();
        for _ in 0..100 {
            fit(&Typed::new("aaaaaaaaaaaaaaaaaaaab"), &Name::new(&long), &[]);
        }
        assert!(start.elapsed().as_millis() < 2000, "{:?}", start.elapsed());
    }
}
