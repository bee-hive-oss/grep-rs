//! Characters of the C locale (one byte each) and of UTF-8 locales.
//!
//! The matcher works on units: a byte in the C locale, a code point in a UTF-8
//! locale. There, a byte that belongs to no character is `BAD` plus the byte.

/// Above every code point.
pub(crate) const BAD: u32 = 0x11_0000;

/// The unit that starts at `pos`, and its length in bytes.
pub(crate) fn unit_at(text: &[u8], pos: usize, utf8: bool) -> Option<(u32, usize)> {
    let &first = text.get(pos)?;
    if !utf8 || first < 0x80 {
        return Some((first.into(), 1));
    }
    let len = match first {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    let decoded = text.get(pos..pos + len).and_then(|b| str::from_utf8(b).ok());
    Some(match decoded.and_then(|s| s.chars().next()) {
        Some(c) => (c.into(), len),
        None => (BAD + u32::from(first), 1),
    })
}

/// Appends the bytes of `unit` to `out`.
pub(crate) fn push_unit(out: &mut Vec<u8>, unit: u32, utf8: bool) {
    match char::from_u32(unit) {
        Some(c) if utf8 => out.extend(c.encode_utf8(&mut [0; 4]).bytes()),
        // A lone byte: the low eight bits of `BAD` are zero.
        _ => out.push(unit as u8),
    }
}

/// Position of the unit after the one at `pos`.
pub(crate) fn step(text: &[u8], pos: usize, utf8: bool) -> usize {
    pos + unit_at(text, pos, utf8).map_or(1, |(_, len)| len)
}

fn is_word(unit: u32) -> bool {
    match u8::try_from(unit) {
        Ok(b) if b < 0x80 => b.is_ascii_alphanumeric() || b == b'_',
        _ => Wide::Alpha.has(unit),
    }
}

/// Whether the unit that ends at `pos` is a letter, a digit or `_`.
pub(crate) fn word_before(text: &[u8], pos: usize, utf8: bool) -> bool {
    let longest = if utf8 { pos.min(4) } else { pos.min(1) };
    (1..=longest)
        .find_map(|len| {
            let (unit, found) = unit_at(text, pos - len, utf8)?;
            (found == len && unit < BAD).then_some(unit)
        })
        .is_some_and(|unit| if utf8 { is_word(unit) } else { unit < 0x80 && is_word(unit) })
}

/// Whether the unit at `pos` is a letter, a digit or `_`.
pub(crate) fn word_after(text: &[u8], pos: usize, utf8: bool) -> bool {
    unit_at(text, pos, utf8).is_some_and(|(unit, _)| (utf8 || unit < 0x80) && is_word(unit))
}

/// The part of a bracket expression that lies outside ASCII.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wide {
    Range(u32, u32),
    Alpha,
    Lower,
    Upper,
    Space,
    Blank,
    Cntrl,
    Punct,
    Print,
    Graph,
}

impl Wide {
    /// `None` for the classes that are ASCII only, as in glibc.
    pub(crate) fn named(name: &[u8]) -> Option<Wide> {
        Some(match name {
            b"alpha" | b"alnum" => Wide::Alpha,
            b"lower" => Wide::Lower,
            b"upper" => Wide::Upper,
            b"space" => Wide::Space,
            b"blank" => Wide::Blank,
            b"cntrl" => Wide::Cntrl,
            b"punct" => Wide::Punct,
            b"print" => Wide::Print,
            b"graph" => Wide::Graph,
            _ => return None,
        })
    }

    /// shortcut: Rust's Unicode tables, which count unassigned characters as
    /// printable and digits of other scripts as punctuation. Take the tables
    /// of glibc when that matters.
    pub(crate) fn has(self, unit: u32) -> bool {
        let Some(c) = char::from_u32(unit) else {
            return false;
        };
        let no_break = matches!(c, '\u{a0}' | '\u{2007}' | '\u{202f}');
        let line_end = matches!(c, '\u{2028}' | '\u{2029}');
        let cntrl = c.is_control() || line_end;
        let space = c.is_whitespace() && !no_break && c != '\u{85}';
        match self {
            Wide::Range(low, high) => (low..=high).contains(&unit),
            Wide::Alpha => c.is_alphabetic(),
            Wide::Lower => c.is_lowercase(),
            Wide::Upper => c.is_uppercase(),
            Wide::Space => space,
            Wide::Blank => space && !line_end,
            Wide::Cntrl => cntrl,
            Wide::Punct => !c.is_alphabetic() && !space && !cntrl,
            Wide::Print => !cntrl,
            Wide::Graph => !space && !cntrl,
        }
    }
}

/// `towupper` and `towlower` map one character to one, so `ß` stays `ß`.
fn upper(c: char) -> char {
    let mut all = c.to_uppercase();
    all.next().filter(|_| all.next().is_none()).unwrap_or(c)
}

fn lower(c: char) -> char {
    let mut all = c.to_lowercase();
    all.next().filter(|_| all.next().is_none()).unwrap_or(c)
}

/// Characters whose uppercase has another lowercase, from gnulib.
const LONESOME_LOWER: [char; 19] = [
    '\u{b5}', '\u{131}', '\u{17f}', '\u{1c5}', '\u{1c8}', '\u{1cb}', '\u{1f2}', '\u{345}',
    '\u{3c2}', '\u{3d0}', '\u{3d1}', '\u{3d5}', '\u{3d6}', '\u{3f0}', '\u{3f1}', '\u{3f4}',
    '\u{3f5}', '\u{1e9b}', '\u{1fbe}',
];

/// Whether `-i` lets `unit` match `pat`, by the rule of gnulib's
/// `case_folded_counterparts`. Equal units are up to the caller.
pub(crate) fn folds_to(pat: u32, unit: u32, utf8: bool) -> bool {
    if pat < 0x80 && unit < 0x80 {
        return (pat as u8).eq_ignore_ascii_case(&(unit as u8));
    }
    let (Some(p), Some(c), true) = (char::from_u32(pat), char::from_u32(unit), utf8) else {
        return false;
    };
    let up = upper(p);
    c == up || (upper(c) == up && (c == lower(up) || LONESOME_LOWER.contains(&c)))
}

/// The other characters that `-i` treats like `unit`.
pub(crate) fn cases(unit: u32) -> Vec<u32> {
    let Some(c) = char::from_u32(unit) else {
        return Vec::new();
    };
    let up = upper(c);
    let mut all = vec![up, lower(up)];
    all.extend(LONESOME_LOWER.iter().filter(|&&other| upper(other) == up));
    all.into_iter().map(u32::from).collect()
}

/// Length of the text at the start of `here` that repeats `cap`.
pub(crate) fn repeats(cap: &[u8], here: &[u8], ignore_case: bool, utf8: bool) -> Option<usize> {
    if !ignore_case {
        return here.starts_with(cap).then_some(cap.len());
    }
    let (mut i, mut pos) = (0, 0);
    while let Some((want, want_len)) = unit_at(cap, i, utf8) {
        let (unit, len) = unit_at(here, pos, utf8)?;
        if unit != want && !folds_to(want, unit, utf8) {
            return None;
        }
        (i, pos) = (i + want_len, pos + len);
    }
    Some(pos)
}
