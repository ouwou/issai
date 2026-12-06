//! Case folding. Only folds between characters of equal UTF-8 length, so a match always has the
//! same byte length as the query. That covers ASCII, Cyrillic, Greek and nearly all Latin.

use std::cmp::Ordering;

pub fn fold(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) if l.len_utf8() == c.len_utf8() => l,
        _ => c,
    }
}

/// All characters considered equal to `c`.
pub fn variants(c: char) -> Vec<char> {
    let f = fold(c);
    let mut out = vec![f];
    for x in f.to_uppercase().chain([c]) {
        if fold(x) == f && !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

/// Splits WTF-8 into folded characters; unpaired surrogates are reported as their code point.
fn folded(mut b: &[u8]) -> impl Iterator<Item = u32> {
    std::iter::from_fn(move || {
        let &first = b.first()?;
        let len = match first {
            0..0x80 => 1,
            0x80..0xE0 => 2,
            0xE0..0xF0 => 3,
            _ => 4,
        }
        .min(b.len());
        let (head, rest) = b.split_at(len);
        b = rest;
        if len == 1 {
            return Some(first.to_ascii_lowercase() as u32);
        }
        let lead = first as u32 & (0x7F >> len);
        let code = head[1..].iter().fold(lead, |v, &x| v << 6 | (x & 0x3F) as u32);
        Some(char::from_u32(code).map_or(code, |c| fold(c) as u32))
    })
}

/// Case-insensitive order alone: names that differ only in case are equal.
pub fn compare_folded(a: &[u8], b: &[u8]) -> Ordering {
    folded(a).cmp(folded(b))
}

/// Case-insensitive order, with exact bytes as the tie-break.
pub fn compare(a: &[u8], b: &[u8]) -> Ordering {
    folded(a).cmp(folded(b)).then_with(|| a.cmp(b))
}

/// Orders like `compare` whenever two prefixes differ.
pub fn sort_prefix(b: &[u8]) -> u64 {
    // Two folded 32-bit code points would waste most of the key, so use UTF-8 bytes of the
    // folded text, whose order equals code point order.
    let mut key = [0u8; 8];
    let mut used = 0;
    for code in folded(b) {
        let mut buf = [0u8; 4];
        let Some(c) = char::from_u32(code) else { break };
        for &x in c.encode_utf8(&mut buf).as_bytes() {
            if used == 8 {
                return u64::from_be_bytes(key);
            }
            key[used] = x;
            used += 1;
        }
    }
    u64::from_be_bytes(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_cyrillic_and_ascii() {
        assert_eq!(fold('Д'), 'д');
        assert_eq!(fold('Р'), 'р');
        assert_eq!(fold('Q'), 'q');
        assert_eq!(fold('İ'), 'İ');
        assert_eq!(variants('ж'), ['ж', 'Ж']);
        assert_eq!(variants('7'), ['7']);
    }

    #[test]
    fn prefix_order_agrees_with_compare() {
        let names = [
            "",
            "a",
            "A",
            "abc",
            "ABCDEFGHI",
            "abcdefgh",
            "zeta",
            "Отчет.docx",
            "отчёт",
            "ОТЧЕТ",
            "日本語",
            "_x",
            "~",
            "Ünïcode",
        ];
        for a in names {
            for b in names {
                let (a, b) = (a.as_bytes(), b.as_bytes());
                let prefix = sort_prefix(a).cmp(&sort_prefix(b));
                if prefix != Ordering::Equal {
                    assert_eq!(prefix, compare(a, b), "{a:?} {b:?}");
                }
            }
        }
    }
}
