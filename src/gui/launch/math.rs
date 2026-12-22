//! Works out what was typed, if it is a calculation or a conversion between units.

/// The result as shown and as copied.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub shown: String,
    pub plain: String,
}

pub fn answer(text: &str) -> Option<Answer> {
    let text = text.trim().trim_start_matches('=').trim().to_lowercase();
    if text.is_empty() || text.len() > 200 || is_date(&text) {
        return None;
    }
    if let Some((value, unit)) = convert(&text) {
        let (shown, plain) = format(value, 6)?;
        return Some(Answer { shown: format!("{shown} {unit}"), plain });
    }
    let mut p = Parser { text: text.chars().collect(), at: 0, did: false, depth: 0 };
    let value = p.sum()?.value;
    p.space();
    // A lone number is not a question.
    if p.at < p.text.len() || !p.did {
        return None;
    }
    let (shown, plain) = format(value, 12)?;
    Some(Answer { shown, plain })
}

/// Such as 2026-12 or 12-2026-11, which people type to find files.
fn is_date(text: &str) -> bool {
    let parts: Vec<&str> = text.split(['-', '.', '/']).collect();
    (2..=3).contains(&parts.len())
        && parts.iter().all(|p| !p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit()))
        && parts.iter().any(|p| p.len() == 4 && (p.starts_with("19") || p.starts_with("20")))
        // 1920-1080 is a calculation.
        && (parts.len() == 3 || parts.iter().any(|p| p.len() <= 2))
        && text.matches('/').count() != 1
}

fn format(value: f64, digits: usize) -> Option<(String, String)> {
    if !value.is_finite() {
        return None;
    }
    if value != 0.0 && !(1e-9..1e15).contains(&value.abs()) {
        let text = format!("{value:.*e}", digits - 1);
        let (number, power) = text.split_once('e')?;
        let number = if number.contains('.') { number.trim_end_matches('0').trim_end_matches('.') } else { number };
        let text = format!("{number}e{power}");
        return Some((text.clone(), text));
    }
    // Below 0.1, zeros after the point do not count as digits.
    let whole = if value == 0.0 { 0 } else { value.abs().log10().floor() as i32 + 1 };
    let mut plain = format!("{value:.*}", (digits as i32 - whole).max(0) as usize);
    if plain.contains('.') {
        plain = plain.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    if plain == "-0" {
        plain = "0".into();
    }
    let (sign, rest) = plain.strip_prefix('-').map_or(("", plain.as_str()), |r| ("-", r));
    let (whole, fraction) = rest.split_once('.').map_or((rest, None), |(w, f)| (w, Some(f)));
    let mut shown = sign.to_string();
    for (i, d) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            shown.push(',');
        }
        shown.push(d);
    }
    if let Some(f) = fraction {
        shown.push('.');
        shown += f;
    }
    Some((shown, plain))
}

// ---- calculations

#[derive(Clone, Copy)]
struct Value {
    value: f64,
    percent: bool,
}

struct Parser {
    text: Vec<char>,
    at: usize,
    /// Something was worked out, rather than only read.
    did: bool,
    depth: u32,
}

impl Parser {
    fn space(&mut self) {
        while self.text.get(self.at).is_some_and(|c| c.is_whitespace()) {
            self.at += 1;
        }
    }

    fn next(&mut self) -> Option<char> {
        self.space();
        self.text.get(self.at).copied()
    }

    fn eat(&mut self, what: &str) -> bool {
        self.space();
        let what: Vec<char> = what.chars().collect();
        let found = self.text[self.at..].starts_with(&what);
        // Words only whole.
        let goes_on = |c: &char| c.is_alphabetic() || c.is_ascii_digit() && what[what.len() - 1].is_ascii_digit();
        let ends = !what[0].is_alphabetic()
            || self.text.get(self.at + what.len()).is_none_or(|c| !goes_on(c))
            || what == ['x'];
        if found && ends {
            self.at += what.len();
        }
        found && ends
    }

    fn sum(&mut self) -> Option<Value> {
        self.depth += 1;
        if self.depth > 40 {
            return None;
        }
        let mut left = self.product()?;
        loop {
            let sign = match self.next() {
                Some('+') => 1.0,
                Some('-' | '−' | '–') => -1.0,
                _ => break,
            };
            self.at += 1;
            let right = self.product()?;
            // "200 + 15%" means 15% of those 200.
            let right = if right.percent && !left.percent { left.value * right.value } else { right.value };
            left = Value { value: left.value + sign * right, percent: false };
            self.did = true;
        }
        self.depth -= 1;
        Some(left)
    }

    fn product(&mut self) -> Option<Value> {
        let mut left = self.power()?;
        loop {
            let of = |v| Value { value: v, percent: false };
            if self.eat("*") || self.eat("×") || self.eat("·") || self.eat("of") || self.eat("x") {
                left = of(left.value * self.power()?.value);
            } else if self.eat("/") || self.eat("÷") {
                left = of(left.value / self.power()?.value);
            } else if self.eat("mod") {
                left = of(left.value.rem_euclid(self.power()?.value));
            } else if self.next().is_some_and(|c| c == '(' || c == 'π' || c.is_alphabetic()) {
                // "2(3+4)", "2 pi"
                left = of(left.value * self.power()?.value);
            } else {
                return Some(left);
            }
            self.did = true;
        }
    }

    fn power(&mut self) -> Option<Value> {
        if self.eat("-") || self.eat("−") {
            let v = self.power()?;
            return Some(Value { value: -v.value, ..v });
        }
        if self.eat("+") {
            return self.power();
        }
        let mut left = self.single()?;
        loop {
            if self.eat("%") {
                left = Value { value: left.value / 100.0, percent: true };
            } else if self.eat("!") {
                if left.value < 0.0 || left.value > 170.0 || left.value.fract() != 0.0 {
                    return None;
                }
                left = Value { value: (1..=left.value as u32).map(f64::from).product(), percent: false };
            } else if self.eat("^") || self.eat("**") {
                left = Value { value: left.value.powf(self.power()?.value), percent: false };
            } else {
                return Some(left);
            }
            self.did = true;
        }
    }

    fn single(&mut self) -> Option<Value> {
        let of = |value| Some(Value { value, percent: false });
        let first = self.next()?;
        if first == '(' {
            self.at += 1;
            let inside = self.sum()?;
            // The last one is often left out.
            if !self.eat(")") && self.next().is_some() {
                return None;
            }
            return of(inside.value);
        }
        if first.is_ascii_digit() || first == '.' {
            return of(self.number()?);
        }
        for (name, value) in [("pi", std::f64::consts::PI), ("π", std::f64::consts::PI), ("e", std::f64::consts::E)] {
            if self.eat(name) {
                return of(value);
            }
        }
        type Function = fn(f64) -> f64;
        let functions: [(&str, Function); 15] = [
            ("sqrt", f64::sqrt),
            ("√", f64::sqrt),
            ("cbrt", f64::cbrt),
            ("sin", f64::sin),
            ("cos", f64::cos),
            ("tan", f64::tan),
            ("ln", f64::ln),
            ("log10", f64::log10),
            ("log2", f64::log2),
            ("log", f64::log10),
            ("exp", f64::exp),
            ("abs", f64::abs),
            ("round", f64::round),
            ("floor", f64::floor),
            ("ceil", f64::ceil),
        ];
        for (name, f) in functions {
            if self.eat(name) {
                let inside = self.single()?.value;
                self.did = true;
                return of(f(inside));
            }
        }
        None
    }

    fn number(&mut self) -> Option<f64> {
        let rest = &self.text[self.at..];
        if rest.len() > 2 && rest[0] == '0' && matches!(rest[1], 'x' | 'b') {
            let base = if rest[1] == 'x' { 16 } else { 2 };
            let digits: String = rest[2..].iter().take_while(|c| c.is_digit(base)).collect();
            if !digits.is_empty() {
                self.at += 2 + digits.len();
                self.did = true;
                return u64::from_str_radix(&digits, base).ok().map(|n| n as f64);
            }
        }
        let mut digits = String::new();
        let mut i = 0;
        while let Some(&c) = rest.get(i) {
            let three = || (1..=3).all(|k| rest.get(i + k).is_some_and(char::is_ascii_digit));
            let more = || rest.get(i + 4).is_some_and(char::is_ascii_digit);
            match c {
                '0'..='9' => digits.push(c),
                '.' if !digits.contains('.') => digits.push(c),
                // Between thousands.
                ',' if !digits.contains('.') && three() && !more() => {}
                _ => break,
            }
            i += 1;
        }
        self.at += i;
        digits.parse().ok()
    }
}

// ---- units

#[derive(Clone, Copy, PartialEq)]
enum Of {
    Length,
    Weight,
    Heat,
    Data,
    Time,
    Speed,
    Volume,
    Area,
}

/// Names, the first being the one shown; how many of the basic unit; and what it is turned into if
/// nothing is said.
type Unit = (&'static [&'static str], Of, f64, &'static str);

const UNITS: &[Unit] = &[
    (&["km", "kilometer", "kilometers", "kilometre", "kilometres"], Of::Length, 1000.0, "mi"),
    (&["m", "meter", "meters", "metre", "metres"], Of::Length, 1.0, ""),
    (&["cm", "centimeter", "centimeters", "centimetre", "centimetres"], Of::Length, 0.01, "in"),
    (&["mm", "millimeter", "millimeters"], Of::Length, 0.001, "in"),
    (&["mi", "mile", "miles"], Of::Length, 1609.344, "km"),
    (&["yd", "yard", "yards"], Of::Length, 0.9144, "m"),
    (&["ft", "foot", "feet"], Of::Length, 0.3048, "m"),
    (&["in", "inch", "inches"], Of::Length, 0.0254, "cm"),
    (&["kg", "kilo", "kilos", "kilogram", "kilograms"], Of::Weight, 1000.0, "lb"),
    (&["g", "gram", "grams"], Of::Weight, 1.0, ""),
    (&["mg", "milligram", "milligrams"], Of::Weight, 0.001, ""),
    (&["t", "tonne", "tonnes"], Of::Weight, 1e6, ""),
    (&["lb", "lbs", "pound", "pounds"], Of::Weight, 453.592_37, "kg"),
    (&["oz", "ounce", "ounces"], Of::Weight, 28.349_523_125, "g"),
    (&["°C", "c", "°c", "celsius"], Of::Heat, 1.0, "°f"),
    (&["°F", "f", "°f", "fahrenheit"], Of::Heat, 0.0, "°c"),
    (&["K", "k", "kelvin"], Of::Heat, 2.0, ""),
    (&["B", "b", "byte", "bytes"], Of::Data, 1.0, ""),
    (&["KB", "kb", "kilobyte", "kilobytes", "kib"], Of::Data, 1024.0, ""),
    (&["MB", "mb", "megabyte", "megabytes", "mib"], Of::Data, 1_048_576.0, ""),
    (&["GB", "gb", "gigabyte", "gigabytes", "gib"], Of::Data, 1_073_741_824.0, ""),
    (&["TB", "tb", "terabyte", "terabytes", "tib"], Of::Data, 1_099_511_627_776.0, ""),
    (&["seconds", "s", "sec", "secs", "second"], Of::Time, 1.0, ""),
    (&["minutes", "min", "mins", "minute"], Of::Time, 60.0, ""),
    (&["hours", "h", "hr", "hrs", "hour"], Of::Time, 3600.0, ""),
    (&["days", "d", "day"], Of::Time, 86_400.0, ""),
    (&["weeks", "week", "wk"], Of::Time, 604_800.0, ""),
    (&["km/h", "kmh", "kph"], Of::Speed, 1.0 / 3.6, "mph"),
    (&["mph"], Of::Speed, 0.447_04, "km/h"),
    (&["m/s"], Of::Speed, 1.0, "km/h"),
    (&["knots", "kn", "knot"], Of::Speed, 0.514_444_444, "km/h"),
    (&["l", "liter", "liters", "litre", "litres"], Of::Volume, 1.0, "gal"),
    (&["ml", "milliliter", "milliliters"], Of::Volume, 0.001, "fl oz"),
    (&["gal", "gallon", "gallons"], Of::Volume, 3.785_411_784, "l"),
    (&["cups", "cup"], Of::Volume, 0.236_588_236_5, "ml"),
    (&["fl oz", "floz"], Of::Volume, 0.029_573_529_562_5, "ml"),
    (&["m²", "m2", "sqm"], Of::Area, 1.0, "ft²"),
    (&["ft²", "ft2", "sqft"], Of::Area, 0.092_903_04, "m²"),
    (&["acres", "acre", "ac"], Of::Area, 4_046.856_422_4, "ha"),
    (&["ha", "hectare", "hectares"], Of::Area, 10_000.0, "acres"),
];

/// "10 km in miles", or only "10 km".
fn convert(text: &str) -> Option<(f64, &'static str)> {
    let end = text.find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | ',' | '-' | ' ')))?;
    let mut p = Parser { text: text[..end].chars().collect(), at: 0, did: false, depth: 0 };
    let amount = p.power()?.value;
    p.space();
    if p.at < p.text.len() {
        return None;
    }
    let find = |name: &str| UNITS.iter().find(|u| u.0.contains(&name.trim()));
    let rest = text[end..].trim();
    let split = [" in ", " to ", " as ", " = ", " -> "].iter().find_map(|s| rest.split_once(s));
    let (from, to) = match split {
        Some((from, to)) => (find(from)?, find(to)?),
        None => {
            let from = find(rest)?;
            (from, find(&from.3.to_lowercase())?)
        }
    };
    if from.1 != to.1 {
        return None;
    }
    if from.1 == Of::Heat {
        let celsius = match from.2 {
            0.0 => (amount - 32.0) / 1.8,
            2.0 => amount - 273.15,
            _ => amount,
        };
        let value = match to.2 {
            0.0 => celsius * 1.8 + 32.0,
            2.0 => celsius + 273.15,
            _ => celsius,
        };
        return Some((value, to.0[0]));
    }
    Some((amount * from.2 / to.2, to.0[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(text: &str) -> String {
        answer(text).map(|a| a.shown).unwrap_or_default()
    }

    #[test]
    fn calculates() {
        for (text, want) in [
            ("2+2", "4"),
            ("2 + 3 * 4", "14"),
            ("(2+3)*4", "20"),
            ("(2+3", "5"),
            ("2^10", "1,024"),
            ("2^3^2", "512"),
            ("-3^2", "-9"),
            ("10/4", "2.5"),
            ("1/3", "0.333333333333"),
            ("0.1+0.2", "0.3"),
            ("1,234.5*2", "2,469"),
            ("15% of 80", "12"),
            ("200 + 15%", "230"),
            ("80 - 25%", "60"),
            ("12x4", "48"),
            ("sqrt(144)", "12"),
            ("sqrt 2", "1.41421356237"),
            ("2pi", "6.28318530718"),
            ("5!", "120"),
            ("0xff", "255"),
            ("17 mod 5", "2"),
            ("=1+1", "2"),
            ("1920*1080", "2,073,600"),
            ("2^100", "1.26765060023e30"),
            ("log10(100)", "2"),
            ("log2(8)", "3"),
            ("log 1000", "3"),
            ("log100", "2"),
            ("1920-1080", "840"),
            ("2000-500", "1,500"),
            ("2026-12", ""),
            ("2026-12-21", ""),
            ("100 bytes in gb", "0.0000000931323 GB"),
            ("1 mb in tb", "0.000000953674 TB"),
            ("0*5", "0"),
        ] {
            assert_eq!(shown(text), want, "{text}");
        }
        assert_eq!(answer("1000*1000").unwrap().plain, "1000000");
    }

    #[test]
    fn leaves_the_rest_alone() {
        for text in
            ["", "5", "blender", "2026-12-11", "12-2025", "report 2+", "1/0", "c++", "7zip", "e", "pi", "x", "3d"]
        {
            assert_eq!(answer(text), None, "{text}");
        }
        let deep = "(".repeat(150) + "1+1";
        assert_eq!(answer(&deep), None);
    }

    #[test]
    fn converts() {
        for (text, want) in [
            ("10 km in miles", "6.21371 mi"),
            ("10km", "6.21371 mi"),
            ("72f", "22.2222 °C"),
            ("-40 c to f", "-40 °F"),
            ("0 c in k", "273.15 K"),
            ("5 gb in mb", "5,120 MB"),
            ("6 ft", "1.8288 m"),
            ("5 in in cm", "12.7 cm"),
            ("3 hours in min", "180 minutes"),
            ("100 km/h in mph", "62.1371 mph"),
            ("1,500 g in kg", "1.5 kg"),
        ] {
            assert_eq!(shown(text), want, "{text}");
        }
        assert_eq!(answer("10 km in kg"), None);
        assert_eq!(answer("10 m"), None);
    }
}
