//! GNU grep 3.12 basic and extended regular expressions.
//!
//! `re_compile_pattern` runs before the DFA. A regex error is reported alone.
//! If the regex compiler accepts the pattern, the DFA decides the tree,
//! the warnings, and the match. Confusing brackets and a too-big interval
//! that the regex compiler skipped are DFA failures and may follow a warning.

use std::collections::HashSet;

use crate::chars::{self, Wide, unit_at};

const DUP_MAX: i32 = 32767;
const PAREN_LIMIT: usize = 16384;
/// Deepest node nesting. The passes over the tree recurse once per level.
const DEPTH_LIMIT: usize = 16384;
/// Most matcher states one pattern may expand to. `(((ab){1000,}){1000,}){1000,}` needs billions.
/// A pattern that is long without repeating anything may have more.
const STATE_LIMIT: u64 = 1 << 20;

const BADPAT: &str = "Invalid regular expression";
const EBRACK: &str = "Unmatched [, [^, [:, [., or [=";
const EPAREN: &str = "Unmatched ( or \\(";
const ERPAREN: &str = "Unmatched ) or \\)";
const EBRACE: &str = "Unmatched \\{";
const BADBR: &str = "Invalid content of \\{\\}";
const ECTYPE: &str = "Invalid character class name";
const ERANGE: &str = "Invalid range end";
const EESCAPE: &str = "Trailing backslash";
const ESUBREG: &str = "Invalid back reference";
const ECOLLATE: &str = "Invalid collation character";
const ESIZE: &str = "Regular expression too big";
const DFA_ESIZE: &str = "regular expression too big";
const CONFUSING: &str = "character class syntax is [[:space:]], not [:space:]";
const STACK: &str = "stack overflow";
const EXHAUSTED: &str = "Memory exhausted";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Warning {
    Star,
    Plus,
    Question,
    Brace,
    StrayWhite,
    StrayUnprintable,
    StrayChar(u8),
}

impl Warning {
    pub fn message(&self) -> String {
        match self {
            Warning::Star => "* at start of expression".to_string(),
            Warning::Plus => "+ at start of expression".to_string(),
            Warning::Question => "? at start of expression".to_string(),
            Warning::Brace => "{...} at start of expression".to_string(),
            Warning::StrayWhite => "stray \\ before white space".to_string(),
            Warning::StrayUnprintable => "stray \\ before unprintable character".to_string(),
            Warning::StrayChar(c) => format!("stray \\ before {}", *c as char),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CompileError {
    pub message: &'static str,
    pub warnings: Vec<Warning>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Class {
    bits: [u64; 4],
    /// What else belongs to it in a UTF-8 locale.
    wide: Vec<Wide>,
    neg: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Anc {
    Bol,
    Eol,
    Bow,
    Eow,
    Word,
    NotWord,
    Buf,
    BufEnd,
}

#[derive(Clone, Debug)]
enum Node {
    Empty,
    Lit(u32),
    Any,
    Class(Class),
    Anchor(Anc),
    Concat(Vec<Node>),
    Alt(Vec<Node>),
    Repeat {
        inner: Box<Node>,
        min: u32,
        max: Option<u32>,
    },
    Group {
        id: u32,
        inner: Box<Node>,
    },
    BackRef(u8),
}

#[derive(Clone, Debug)]
enum Tok {
    Lit(u32),
    Any,
    Class(Class),
    Anchor(Anc),
    Back(u8),
    LPar,
    RPar,
    Or,
    Quant { min: u32, max: Option<u32> },
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Lit(u32),
    Any,
    Class(u32),
    Anchor(Anc),
    Split(u32, u32),
    Jump(u32),
    Save(u8),
    BackRef(u8),
    Match,
}

pub struct Regex {
    literal: Option<Vec<u8>>,
    /// Each back-reference stands for `.*` here, so this program matches
    /// whatever `exact` matches, and possibly more.
    loose: Prog,
    /// Set only when the pattern has a back-reference.
    exact: Option<Prog>,
    nullable: bool,
    utf8: bool,
    warnings: Vec<Warning>,
}

impl Regex {
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    /// A match is a word when neither neighbor is a word character. The line edges count.
    pub fn word_bounded(&self, line: &[u8], start: usize, end: usize) -> bool {
        !chars::word_before(line, start, self.utf8) && !chars::word_after(line, end, self.utf8)
    }
}

#[cfg(test)]
pub fn compile(pattern: &[u8], extended: bool) -> Result<Regex, CompileError> {
    compile_in(pattern, extended, false)
}

/// `utf8` says whether the locale uses UTF-8. Otherwise each byte is a character.
pub fn compile_in(pattern: &[u8], extended: bool, utf8: bool) -> Result<Regex, CompileError> {
    if let Err(message) = regex_check(pattern, extended, utf8) {
        return Err(CompileError {
            message,
            warnings: Vec::new(),
        });
    }
    match dfa_parse(pattern, extended, utf8) {
        Ok((node, warnings, refs)) => {
            if states(&node) > STATE_LIMIT.max(4 * pattern.len() as u64) {
                return Err(CompileError {
                    message: EXHAUSTED,
                    warnings,
                });
            }
            Ok(finish(node, warnings, refs, utf8))
        }
        Err((warnings, message)) => Err(CompileError { message, warnings }),
    }
}

pub fn is_match(re: &Regex, text: &[u8], ignore_case: bool) -> bool {
    if re.nullable {
        return true;
    }
    if let Some(lit) = usable_literal(re, ignore_case) {
        return lit_has(text, lit, ignore_case);
    }
    leftmost_longest(re, text, ignore_case).is_some()
}

pub fn leftmost_longest(re: &Regex, text: &[u8], ignore_case: bool) -> Option<(usize, usize)> {
    leftmost_longest_from(re, text, ignore_case, 0)
}

pub fn leftmost_longest_from(
    re: &Regex,
    text: &[u8],
    ignore_case: bool,
    min_start: usize,
) -> Option<(usize, usize)> {
    leftmost_longest_within(re, text, ignore_case, min_start, text.len())
}

/// Like `leftmost_longest_from`, for a match that ends at `max_end` or before.
/// Anchors still see the whole of `text`: `$` does not match at `max_end`.
pub fn leftmost_longest_within(
    re: &Regex,
    text: &[u8],
    ignore_case: bool,
    min_start: usize,
    max_end: usize,
) -> Option<(usize, usize)> {
    if min_start > max_end {
        return None;
    }
    if let Some(lit) = usable_literal(re, ignore_case) {
        return find_lit(&text[..max_end], lit, ignore_case, min_start);
    }
    let longest = re.exact.is_none();
    let span = thompson(&re.loose, text, ignore_case, min_start, max_end, longest)?;
    match &re.exact {
        None => Some(span),
        // No match can start before the loose one.
        Some(prog) => {
            let mut start = span.0;
            while start <= max_end {
                if let Some(end) = back_longest(prog, text, ignore_case, start, max_end) {
                    return Some((start, end));
                }
                start = chars::step(text, start, re.utf8);
            }
            None
        }
    }
}

/// The plain bytes to look for. With `-i`, UTF-8 has more pairs of cases than bytes
/// can show. Among the ASCII letters only `i` and `s` have one, `\u{131}` and `\u{17f}`.
fn usable_literal(re: &Regex, ignore_case: bool) -> Option<&Vec<u8>> {
    let plain = |b: &u8| b.is_ascii() && !b"iIsS".contains(b);
    re.literal.as_ref().filter(|lit| !(ignore_case && re.utf8) || lit.iter().all(plain))
}

/// `refs` has bit `n - 1` set when the pattern uses `\n`.
fn finish(node: Node, warnings: Vec<Warning>, refs: u16, utf8: bool) -> Regex {
    let node = simplify(node);
    let nullable = is_nullable(&node);
    let literal = if refs == 0 { literal_of(&node, utf8) } else { None };
    let loose = if literal.is_some() && !utf8 {
        Prog::default()
    } else {
        compile_prog(&node, 0, utf8)
    };
    Regex {
        literal,
        loose,
        exact: (refs != 0).then(|| compile_prog(&node, refs, utf8)),
        nullable,
        utf8,
        warnings,
    }
}

/// Matcher states `node` expands to, counting every copy of a repeated part.
fn states(node: &Node) -> u64 {
    match node {
        Node::Concat(xs) | Node::Alt(xs) => xs
            .iter()
            .fold(xs.len() as u64, |sum, x| sum.saturating_add(states(x))),
        Node::Group { inner, .. } => states(inner).saturating_add(2),
        Node::Repeat { inner, min, max } => states(inner)
            .saturating_add(2)
            .saturating_mul(u64::from(max.unwrap_or(*min).max(1))),
        _ => 1,
    }
}

// --- character classes -------------------------------------------------------

fn bit_set(bits: &mut [u64; 4], b: u8) {
    bits[(b >> 6) as usize] |= 1u64 << (b & 63);
}

pub(crate) fn bit_has(bits: &[u64; 4], b: u8) -> bool {
    bits[(b >> 6) as usize] & (1u64 << (b & 63)) != 0
}

fn bit_or(dst: &mut [u64; 4], src: &[u64; 4]) {
    for i in 0..4 {
        dst[i] |= src[i];
    }
}

pub(crate) fn class_named(name: &[u8]) -> Option<[u64; 4]> {
    let mut bits = [0u64; 4];
    let fill = |bits: &mut [u64; 4], range: std::ops::RangeInclusive<u8>| {
        for c in range {
            bit_set(bits, c);
        }
    };
    match name {
        b"alnum" => {
            fill(&mut bits, b'0'..=b'9');
            fill(&mut bits, b'A'..=b'Z');
            fill(&mut bits, b'a'..=b'z');
        }
        b"alpha" => {
            fill(&mut bits, b'A'..=b'Z');
            fill(&mut bits, b'a'..=b'z');
        }
        b"blank" => {
            bit_set(&mut bits, b' ');
            bit_set(&mut bits, b'\t');
        }
        b"cntrl" => {
            fill(&mut bits, 0x00..=0x1f);
            bit_set(&mut bits, 0x7f);
        }
        b"digit" => fill(&mut bits, b'0'..=b'9'),
        b"graph" => fill(&mut bits, 0x21..=0x7e),
        b"lower" => fill(&mut bits, b'a'..=b'z'),
        b"print" => fill(&mut bits, 0x20..=0x7e),
        b"punct" => {
            fill(&mut bits, 0x21..=0x7e);
            for c in b'0'..=b'9' {
                bits[(c >> 6) as usize] &= !(1u64 << (c & 63));
            }
            for c in b'A'..=b'Z' {
                bits[(c >> 6) as usize] &= !(1u64 << (c & 63));
            }
            for c in b'a'..=b'z' {
                bits[(c >> 6) as usize] &= !(1u64 << (c & 63));
            }
        }
        b"space" => {
            for c in [b' ', b'\t', b'\n', 0x0b, 0x0c, b'\r'] {
                bit_set(&mut bits, c);
            }
        }
        b"upper" => fill(&mut bits, b'A'..=b'Z'),
        b"xdigit" => {
            fill(&mut bits, b'0'..=b'9');
            fill(&mut bits, b'A'..=b'F');
            fill(&mut bits, b'a'..=b'f');
        }
        _ => return None,
    }
    Some(bits)
}

fn word_bits() -> [u64; 4] {
    let mut bits = class_named(b"alnum").unwrap();
    bit_set(&mut bits, b'_');
    bits
}

fn space_bits() -> [u64; 4] {
    class_named(b"space").unwrap()
}

impl Class {
    fn hit(&self, unit: u32, ignore_case: bool, utf8: bool) -> bool {
        // A byte that is no character matches neither a class nor its complement.
        if unit >= chars::BAD {
            return false;
        }
        let has = |unit: u32| match u8::try_from(unit) {
            Ok(b) if !utf8 || b < 0x80 => bit_has(&self.bits, b),
            // `-i` turns both into `[:alpha:]`, also for letters without case.
            _ => self.wide.iter().any(|wide| match wide {
                Wide::Lower | Wide::Upper if ignore_case => Wide::Alpha.has(unit),
                _ => wide.has(unit),
            }),
        };
        let mut hit = has(unit);
        if ignore_case && !hit {
            hit = if !utf8 || (unit < 0x80 && self.wide.is_empty()) {
                (unit as u8).is_ascii_alphabetic() && has(unit ^ 0x20)
            } else {
                // Few characters have another case, so asking for each is cheap enough.
                chars::cases(unit).into_iter().any(has)
            };
        }
        hit != self.neg
    }
}

fn unit_eq(unit: u32, pat: u32, ignore_case: bool, utf8: bool) -> bool {
    unit == pat || (ignore_case && chars::folds_to(pat, unit, utf8))
}

// --- brackets ----------------------------------------------------------------

enum Elem {
    Unit(u32),
    Class([u64; 4], Option<Wide>),
}

fn parse_bracket(
    src: &[u8],
    i: &mut usize,
    utf8: bool,
) -> Result<(Class, bool), &'static str> {
    *i += 1;
    if *i >= src.len() {
        return Err(BADPAT);
    }
    let mut neg = false;
    if src[*i] == b'^' {
        if *i + 1 >= src.len() {
            return Err(BADPAT);
        }
        neg = true;
        *i += 1;
    }
    let body_start = *i;
    let mut class = Class {
        bits: [0u64; 4],
        wide: Vec::new(),
        neg,
    };
    let mut first = true;
    let mut special = false;
    loop {
        if *i >= src.len() {
            return Err(EBRACK);
        }
        if src[*i] == b']' && !first {
            let body = &src[body_start..*i];
            *i += 1;
            let confusing = !special
                && body.len() >= 2
                && body[0] == b':'
                && body[body.len() - 1] == b':'
                && body.iter().any(|c| *c != b':');
            return Ok((class, confusing));
        }
        let elem = bracket_elem(src, i, first, utf8)?;
        first = false;
        let ranged = *i < src.len() && src[*i] == b'-' && *i + 1 < src.len() && src[*i + 1] != b']';
        if ranged {
            if *i + 1 >= src.len() {
                return Err(EBRACK);
            }
            *i += 1;
            let end = bracket_elem(src, i, true, utf8)?;
            add_range(&mut class, &elem, &end, &mut special, utf8)?;
        } else {
            add_elem(&mut class, &elem, &mut special, utf8);
        }
    }
}

fn bracket_elem(
    src: &[u8],
    i: &mut usize,
    accept_hyphen: bool,
    utf8: bool,
) -> Result<Elem, &'static str> {
    if *i >= src.len() {
        return Err(EBRACK);
    }
    if src[*i] == b'[' && *i + 1 < src.len() {
        let k = src[*i + 1];
        if k == b':' || k == b'.' || k == b'=' {
            return bracket_symbol(src, i, k, utf8);
        }
    }
    let c = src[*i];
    if c == b'-' && !accept_hyphen {
        if *i + 1 >= src.len() {
            return Err(EBRACK);
        }
        if src[*i + 1] != b']' {
            return Err(ERANGE);
        }
    }
    let (unit, len) = unit_at(src, *i, utf8).ok_or(EBRACK)?;
    *i += len;
    Ok(Elem::Unit(unit))
}

fn bracket_symbol(
    src: &[u8],
    i: &mut usize,
    delim: u8,
    utf8: bool,
) -> Result<Elem, &'static str> {
    *i += 2;
    let mut name = Vec::new();
    loop {
        if name.len() >= 32 {
            return Err(EBRACK);
        }
        if *i >= src.len() {
            return Err(EBRACK);
        }
        let ch = src[*i];
        *i += 1;
        if *i < src.len() && ch == delim && src[*i] == b']' {
            *i += 1;
            break;
        }
        if *i >= src.len() {
            return Err(EBRACK);
        }
        name.push(ch);
    }
    match delim {
        b':' => {
            let bits = class_named(&name).ok_or(ECTYPE)?;
            Ok(Elem::Class(bits, Wide::named(&name)))
        }
        b'.' | b'=' => {
            match unit_at(&name, 0, utf8) {
                Some((unit, len)) if len == name.len() => Ok(Elem::Unit(unit)),
                _ => Err(ECOLLATE),
            }
        }
        _ => Err(EBRACK),
    }
}

fn add_elem(class: &mut Class, elem: &Elem, special: &mut bool, utf8: bool) {
    match elem {
        Elem::Unit(unit) => add_units(class, *unit, *unit, utf8),
        Elem::Class(mask, wide) => {
            *special = true;
            bit_or(&mut class.bits, mask);
            class.wide.extend(wide);
        }
    }
}

fn add_range(
    class: &mut Class,
    start: &Elem,
    end: &Elem,
    special: &mut bool,
    utf8: bool,
) -> Result<(), &'static str> {
    *special = true;
    match (start, end) {
        (Elem::Unit(a), Elem::Unit(b)) if a <= b => {
            add_units(class, *a, *b, utf8);
            Ok(())
        }
        _ => Err(ERANGE),
    }
}

/// Adds the units from `low` to `high`, by code point.
fn add_units(class: &mut Class, low: u32, high: u32, utf8: bool) {
    let narrow = if utf8 { 0x80 } else { 0x100 };
    for b in low..=high.min(narrow - 1) {
        bit_set(&mut class.bits, b as u8);
    }
    if high >= narrow {
        class.wide.push(Wide::Range(low.max(narrow), high));
    }
}

// --- regex acceptance check (heap stack, no AST) ----------------------------

struct RFrame {
    init: u16,
    completed: u16,
    pending: Option<u16>,
    group_id: Option<u32>,
}

fn regex_check(src: &[u8], ext: bool, utf8: bool) -> Result<(), &'static str> {
    let mut i = 0usize;
    let mut frames = vec![RFrame {
        init: 0,
        completed: 0,
        pending: None,
        group_id: None,
    }];
    let mut groups: u32 = 0;
    let mut caret_here = true;
    loop {
        let from = i;
        if ext {
            while i < src.len() && matches!(src[i], b'*' | b'+' | b'?' | b'{') {
                i += 1;
            }
        }
        // `(*)`: a `)` straight after a skipped operator is an ordinary character.
        let skipped = i > from;
        if i >= src.len() {
            return if frames.len() == 1 {
                Ok(())
            } else {
                Err(EPAREN)
            };
        }
        if is_lpar(src, i, ext) {
            if frames.len() > PAREN_LIMIT {
                return Err(STACK);
            }
            let completed = frames.last().unwrap().completed;
            groups += 1;
            frames.push(RFrame {
                init: completed,
                completed,
                pending: None,
                group_id: Some(groups),
            });
            i += if ext { 1 } else { 2 };
            caret_here = true;
            continue;
        }
        if is_or_token(src, i, ext) {
            close_map(frames.last_mut().unwrap());
            i += or_len(src, i, ext);
            let next_empty = i >= src.len()
                || is_or_token(src, i, ext)
                || (frames.len() > 1 && is_rpar_token(src, i, ext));
            if !next_empty {
                let fr = frames.last_mut().unwrap();
                fr.pending = Some(fr.completed);
                fr.completed = fr.init;
            }
            caret_here = true;
            continue;
        }
        if is_rpar_token(src, i, ext) && (!ext || frames.len() > 1) && !skipped {
            if frames.len() == 1 {
                return Err(ERPAREN);
            }
            close_map(frames.last_mut().unwrap());
            let fr = frames.pop().unwrap();
            let mut map = fr.completed;
            if let Some(id) = fr.group_id
                && id <= 9
            {
                map |= 1u16 << (id - 1);
            }
            frames.last_mut().unwrap().completed = map;
            i += if ext { 1 } else { 2 };
            // A `{` that opens no interval is a character, which may be repeated too.
            while dup_follows(src, i, ext) {
                apply_regex_dup(src, &mut i, ext)?;
            }
            caret_here = false;
            continue;
        }
        let anchor = read_atom(src, &mut i, ext, frames.last_mut().unwrap(), caret_here, utf8)?;
        caret_here = false;
        if !anchor {
            while dup_follows(src, i, ext) {
                apply_regex_dup(src, &mut i, ext)?;
            }
        }
    }
}

fn close_map(fr: &mut RFrame) {
    if let Some(acc) = fr.pending.take() {
        fr.completed |= acc;
    }
}

fn is_lpar(src: &[u8], i: usize, ext: bool) -> bool {
    if i >= src.len() {
        return false;
    }
    if ext {
        src[i] == b'('
    } else {
        i + 1 < src.len() && src[i] == b'\\' && src[i + 1] == b'('
    }
}

fn is_rpar_token(src: &[u8], i: usize, ext: bool) -> bool {
    if i >= src.len() {
        return false;
    }
    if ext {
        src[i] == b')'
    } else {
        i + 1 < src.len() && src[i] == b'\\' && src[i + 1] == b')'
    }
}

fn is_or_token(src: &[u8], i: usize, ext: bool) -> bool {
    if i >= src.len() {
        return false;
    }
    if src[i] == b'\n' {
        return true;
    }
    if ext {
        src[i] == b'|'
    } else {
        i + 1 < src.len() && src[i] == b'\\' && src[i + 1] == b'|'
    }
}

fn or_len(src: &[u8], i: usize, ext: bool) -> usize {
    // Called only after `is_or_token`. A basic `\|` is two bytes; every other
    // alternation (newline, or an extended `|`) is one.
    if !ext && i < src.len() && src[i] == b'\\' {
        2
    } else {
        1
    }
}

fn dup_follows(src: &[u8], i: usize, ext: bool) -> bool {
    if i >= src.len() {
        return false;
    }
    if src[i] == b'*' {
        return true;
    }
    if ext {
        matches!(src[i], b'+' | b'?' | b'{')
    } else if src[i] == b'\\' && i + 1 < src.len() {
        matches!(src[i + 1], b'+' | b'?' | b'{')
    } else {
        false
    }
}

/// Consumes one duplication. An ERE `{` that opens no interval is a literal,
/// and `i` is then left just after that brace.
fn apply_regex_dup(src: &[u8], i: &mut usize, ext: bool) -> Result<(), &'static str> {
    if *i >= src.len() {
        return Ok(());
    }
    if src[*i] == b'*' || (ext && (src[*i] == b'+' || src[*i] == b'?')) {
        *i += 1;
        return Ok(());
    }
    if !ext && src[*i] == b'\\' {
        let c = src.get(*i + 1).copied();
        if c == Some(b'+') || c == Some(b'?') {
            *i += 2;
            return Ok(());
        }
        if c == Some(b'{') {
            return regex_brace(src, i, false);
        }
    }
    if ext && src[*i] == b'{' {
        return regex_brace(src, i, true);
    }
    Ok(())
}

fn regex_brace(src: &[u8], i: &mut usize, ext: bool) -> Result<(), &'static str> {
    let after_open = *i + if ext { 1 } else { 2 };
    *i = after_open;
    let (start, stop1) = fetch_num(src, i, ext);
    if start == -1 && stop1 != Stop::Comma {
        return Err(BADBR);
    }
    let start = if start == -1 { 0 } else { start };
    let (end, stop) = if start == -2 {
        (-2, stop1)
    } else if stop1 == Stop::Close {
        (start, Stop::Close)
    } else if stop1 == Stop::Comma {
        fetch_num(src, i, ext)
    } else {
        (-2, stop1)
    };
    if start == -2 || end == -2 {
        if ext {
            *i = after_open;
            return Ok(());
        }
        return Err(if stop == Stop::End { EBRACE } else { BADBR });
    }
    if (end != -1 && start > end) || stop != Stop::Close {
        return Err(BADBR);
    }
    let big = if end == -1 { start } else { end };
    if big > DUP_MAX {
        return Err(ESIZE);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Close,
    Comma,
    End,
    Bad,
}

fn fetch_num(src: &[u8], i: &mut usize, ext: bool) -> (i32, Stop) {
    let mut num: i32 = -1;
    loop {
        if *i >= src.len() {
            return (-2, Stop::End);
        }
        if ext && src[*i] == b'}' {
            *i += 1;
            return (num, Stop::Close);
        }
        if !ext && src[*i] == b'\\' && *i + 1 < src.len() && src[*i + 1] == b'}' {
            *i += 2;
            return (num, Stop::Close);
        }
        if src[*i] == b',' {
            *i += 1;
            return (num, Stop::Comma);
        }
        if src[*i].is_ascii_digit() {
            let d = (src[*i] - b'0') as i32;
            num = if num < 0 {
                d
            } else {
                let v = num as i64 * 10 + d as i64;
                if v > DUP_MAX as i64 + 1 {
                    DUP_MAX + 1
                } else {
                    v as i32
                }
            };
            *i += 1;
            continue;
        }
        *i += 1;
        return (-2, Stop::Bad);
    }
}

fn read_atom(
    src: &[u8],
    i: &mut usize,
    ext: bool,
    fr: &mut RFrame,
    caret_here: bool,
    utf8: bool,
) -> Result<bool, &'static str> {
    if src[*i] == b'\\' {
        if *i + 1 >= src.len() {
            return Err(EESCAPE);
        }
        let c = src[*i + 1];
        *i += 2;
        match c {
            b'1'..=b'9' => {
                let bit = 1u16 << (c - b'1');
                if fr.completed & bit == 0 {
                    return Err(ESUBREG);
                }
                Ok(false)
            }
            b'b' | b'B' | b'<' | b'>' | b'`' | b'\'' => Ok(true),
            _ => Ok(false),
        }
    } else {
        let c = src[*i];
        if c == b'[' {
            let (_class, _confusing) = parse_bracket(src, i, utf8)?;
            return Ok(false);
        }
        *i += 1;
        if c == b'^' {
            let anchor = ext || caret_here;
            return Ok(anchor);
        }
        if c == b'$' {
            let anchor = dollar_anchor(src, *i, ext);
            return Ok(anchor);
        }
        Ok(false)
    }
}

fn dollar_anchor(src: &[u8], i: usize, ext: bool) -> bool {
    if ext || i >= src.len() {
        return true;
    }
    if src[i] == b'\n' {
        return true;
    }
    if src[i] == b'\\' && i + 1 < src.len() {
        return src[i + 1] == b')' || src[i + 1] == b'|';
    }
    false
}

// --- DFA lexer and parser ----------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Last {
    End,
    LPar,
    Or,
    Other,
}

struct Lx<'a> {
    s: &'a [u8],
    i: usize,
    ext: bool,
    utf8: bool,
    laststart: bool,
    lasttok: Last,
    paren: i32,
    warnings: Vec<Warning>,
}

type ParseOut = (Node, Vec<Warning>, u16);
type LexOut = (Vec<Tok>, Vec<Warning>);
type DfaFail = (Vec<Warning>, &'static str);

fn dfa_parse(src: &[u8], ext: bool, utf8: bool) -> Result<ParseOut, DfaFail> {
    let (toks, warnings) = dfa_lex(src, ext, utf8)?;
    let (node, refs) = parse_toks(&toks).map_err(|m| (warnings.clone(), m))?;
    Ok((node, warnings, refs))
}

fn dfa_lex(src: &[u8], ext: bool, utf8: bool) -> Result<LexOut, DfaFail> {
    let mut lx = Lx {
        s: src,
        i: 0,
        ext,
        utf8,
        laststart: true,
        lasttok: Last::End,
        paren: 0,
        warnings: Vec::new(),
    };
    let mut out = Vec::new();
    loop {
        match lx.next() {
            Ok(None) => return Ok((out, lx.warnings)),
            Ok(Some(tok)) => out.push(tok),
            Err(msg) => return Err((lx.warnings, msg)),
        }
    }
}

impl<'a> Lx<'a> {
    fn next(&mut self) -> Result<Option<Tok>, &'static str> {
        if self.i >= self.s.len() {
            return Ok(None);
        }
        let c = self.s[self.i];
        if c == b'\\' {
            if self.i + 1 >= self.s.len() {
                return Err(EESCAPE);
            }
            let next = self.s[self.i + 1];
            if self.utf8 && next >= 0x80 {
                self.i += 1;
                return self.plain(next);
            }
            return self.escaped(next);
        }
        self.plain(c)
    }

    fn escaped(&mut self, c: u8) -> Result<Option<Tok>, &'static str> {
        self.i += 2;
        match c {
            b'1'..=b'9' => {
                self.laststart = false;
                self.lasttok = Last::Other;
                Ok(Some(Tok::Back(c - b'0')))
            }
            b'`' => Ok(Some(self.anchor(Anc::Buf))),
            b'\'' => Ok(Some(self.anchor(Anc::BufEnd))),
            b'<' => Ok(Some(self.anchor(Anc::Bow))),
            b'>' => Ok(Some(self.anchor(Anc::Eow))),
            b'b' => Ok(Some(self.anchor(Anc::Word))),
            b'B' => Ok(Some(self.anchor(Anc::NotWord))),
            b'w' => Ok(Some(self.class_tok(word_bits(), Wide::Alpha, false))),
            b'W' => Ok(Some(self.class_tok(word_bits(), Wide::Alpha, true))),
            b's' => Ok(Some(self.class_tok(space_bits(), Wide::Space, false))),
            b'S' => Ok(Some(self.class_tok(space_bits(), Wide::Space, true))),
            // A backslash before an operator is a literal when this syntax
            // spells that operator without a backslash. No stray warning:
            // the DFA lexer takes the normal_char path.
            b'+' | b'?' => {
                if self.ext {
                    Ok(Some(self.lit(c)))
                } else {
                    self.plus_body(c == b'+')
                }
            }
            b'{' => {
                if self.ext {
                    Ok(Some(self.lit(c)))
                } else {
                    self.brace(true)
                }
            }
            b'|' => {
                if self.ext {
                    Ok(Some(self.lit(c)))
                } else {
                    self.laststart = true;
                    self.lasttok = Last::Or;
                    Ok(Some(Tok::Or))
                }
            }
            b'(' => {
                if self.ext {
                    Ok(Some(self.lit(c)))
                } else {
                    self.paren += 1;
                    self.laststart = true;
                    self.lasttok = Last::LPar;
                    Ok(Some(Tok::LPar))
                }
            }
            b')' => {
                if self.ext {
                    Ok(Some(self.lit(c)))
                } else {
                    self.paren -= 1;
                    self.laststart = false;
                    self.lasttok = Last::Other;
                    Ok(Some(Tok::RPar))
                }
            }
            b'\\' | b'}' | b']' | b'*' | b'.' | b'[' | b'^' | b'$' | b'\n' => Ok(Some(self.lit(c))),
            _ => Ok(Some(self.stray_lit(c))),
        }
    }

    fn plain(&mut self, c: u8) -> Result<Option<Tok>, &'static str> {
        match c {
            b'^' => {
                self.i += 1;
                if self.ext
                    || self.lasttok == Last::End
                    || self.lasttok == Last::LPar
                    || self.lasttok == Last::Or
                {
                    Ok(Some(self.anchor(Anc::Bol)))
                } else {
                    Ok(Some(self.lit(c)))
                }
            }
            b'$' => {
                self.i += 1;
                if dollar_anchor(self.s, self.i, self.ext) {
                    Ok(Some(self.anchor(Anc::Eol)))
                } else {
                    Ok(Some(self.lit(c)))
                }
            }
            b'*' => {
                self.i += 1;
                if self.laststart && !self.ext {
                    return Ok(Some(self.lit(b'*')));
                }
                if self.laststart {
                    self.warnings.push(Warning::Star);
                }
                Ok(Some(Tok::Quant { min: 0, max: None }))
            }
            b'+' => {
                self.i += 1;
                if !self.ext {
                    return Ok(Some(self.lit(b'+')));
                }
                self.plus_body(true)
            }
            b'?' => {
                self.i += 1;
                if !self.ext {
                    return Ok(Some(self.lit(b'?')));
                }
                self.plus_body(false)
            }
            b'{' => {
                if !self.ext {
                    self.i += 1;
                    return Ok(Some(self.lit(b'{')));
                }
                self.brace(false)
            }
            b'|' => {
                self.i += 1;
                if self.ext {
                    self.laststart = true;
                    self.lasttok = Last::Or;
                    Ok(Some(Tok::Or))
                } else {
                    Ok(Some(self.lit(b'|')))
                }
            }
            b'\n' => {
                self.i += 1;
                self.laststart = true;
                self.lasttok = Last::Or;
                Ok(Some(Tok::Or))
            }
            b'(' => {
                self.i += 1;
                if self.ext {
                    self.paren += 1;
                    self.laststart = true;
                    self.lasttok = Last::LPar;
                    Ok(Some(Tok::LPar))
                } else {
                    Ok(Some(self.lit(b'(')))
                }
            }
            b')' => {
                self.i += 1;
                if self.ext && self.paren == 0 {
                    return Ok(Some(self.lit(b')')));
                }
                if self.ext {
                    self.paren -= 1;
                    self.laststart = false;
                    self.lasttok = Last::Other;
                    Ok(Some(Tok::RPar))
                } else {
                    Ok(Some(self.lit(b')')))
                }
            }
            b'.' => {
                self.i += 1;
                self.laststart = false;
                self.lasttok = Last::Other;
                Ok(Some(Tok::Any))
            }
            b'[' => {
                let (class, confusing) = parse_bracket(self.s, &mut self.i, self.utf8)?;
                if confusing {
                    return Err(CONFUSING);
                }
                self.laststart = false;
                self.lasttok = Last::Other;
                Ok(Some(Tok::Class(class)))
            }
            _ => {
                let (unit, len) = unit_at(self.s, self.i, self.utf8).unwrap_or((c.into(), 1));
                self.i += len;
                Ok(Some(self.lit(unit)))
            }
        }
    }

    fn plus_body(&mut self, plus: bool) -> Result<Option<Tok>, &'static str> {
        if self.laststart && !self.ext {
            let c = if plus { b'+' } else { b'?' };
            return Ok(Some(self.stray_lit(c)));
        }
        if self.laststart {
            self.warnings
                .push(if plus { Warning::Plus } else { Warning::Question });
        }
        let tok = if plus {
            Tok::Quant { min: 1, max: None }
        } else {
            Tok::Quant {
                min: 0,
                max: Some(1),
            }
        };
        Ok(Some(tok))
    }

    fn brace(&mut self, backslash: bool) -> Result<Option<Tok>, &'static str> {
        // `i` points at `{` for an unescaped call, or just after `\{` when
        // `escaped` already consumed the backslash and the brace.
        let brace_at = if backslash { self.i - 1 } else { self.i };
        if !backslash {
            self.i += 1;
        }
        if self.laststart && !self.ext {
            return Ok(Some(self.stray_lit(b'{')));
        }
        let scan = scan_brace(self.s, brace_at, backslash);
        if scan.invalid && self.ext {
            self.i = brace_at + 1;
            return Ok(Some(self.lit(b'{')));
        }
        if self.laststart && self.ext {
            self.warnings.push(Warning::Brace);
        }
        if scan.invalid {
            return Err(if scan.hit_end { EBRACE } else { BADBR });
        }
        if scan.max > DUP_MAX {
            return Err(if self.laststart && self.ext {
                DFA_ESIZE
            } else {
                ESIZE
            });
        }
        self.i = scan.end;
        self.laststart = false;
        self.lasttok = Last::Other;
        let max = if scan.max < 0 {
            None
        } else {
            Some(scan.max as u32)
        };
        Ok(Some(Tok::Quant {
            min: scan.min as u32,
            max,
        }))
    }

    fn anchor(&mut self, anc: Anc) -> Tok {
        self.lasttok = Last::Other;
        Tok::Anchor(anc)
    }

    fn class_tok(&mut self, bits: [u64; 4], wide: Wide, neg: bool) -> Tok {
        self.laststart = false;
        self.lasttok = Last::Other;
        let wide = vec![wide];
        Tok::Class(Class { bits, wide, neg })
    }

    fn lit(&mut self, c: impl Into<u32>) -> Tok {
        self.laststart = false;
        self.lasttok = Last::Other;
        Tok::Lit(c.into())
    }

    fn stray_lit(&mut self, c: u8) -> Tok {
        self.warnings.push(stray_warning(c));
        self.lit(c)
    }
}

fn stray_warning(c: u8) -> Warning {
    if c == b' ' {
        Warning::StrayWhite
    } else if (0x20..0x7f).contains(&c) {
        Warning::StrayChar(c)
    } else {
        Warning::StrayUnprintable
    }
}

struct Scan {
    invalid: bool,
    hit_end: bool,
    min: i32,
    max: i32,
    end: usize,
}

fn scan_brace(src: &[u8], brace_at: usize, backslash: bool) -> Scan {
    let mut p = brace_at + 1;
    let lim = src.len();
    let mut min: i32 = -1;
    let mut max: i32 = -1;
    while p < lim && src[p].is_ascii_digit() {
        min = bump_dup(min, src[p]);
        p += 1;
    }
    if p < lim {
        if src[p] != b',' {
            max = min;
        } else {
            if min < 0 {
                min = 0;
            }
            p += 1;
            while p < lim && src[p].is_ascii_digit() {
                max = bump_dup(max, src[p]);
                p += 1;
            }
        }
    }
    let mut q = p;
    let mut closed = false;
    if backslash {
        if q < lim && src[q] == b'\\' {
            q += 1;
            if q < lim && src[q] == b'}' {
                q += 1;
                closed = true;
            }
        }
    } else if q < lim && src[q] == b'}' {
        q += 1;
        closed = true;
    }
    let nums_ok = min >= 0 && (max < 0 || min <= max);
    let invalid = !(closed && nums_ok);
    let hit_end = q >= lim && !closed;
    Scan {
        invalid,
        hit_end,
        min,
        max,
        end: q,
    }
}

fn bump_dup(n: i32, digit: u8) -> i32 {
    let d = (digit - b'0') as i32;
    if n < 0 {
        d
    } else {
        let v = n as i64 * 10 + d as i64;
        if v > DUP_MAX as i64 + 1 {
            DUP_MAX + 1
        } else {
            v as i32
        }
    }
}

struct PFrame {
    init: u16,
    completed: u16,
    pending: Option<u16>,
    group_id: Option<u32>,
    alts: Vec<Node>,
    parts: Vec<Node>,
    /// Nesting of the last part, and of the deepest one so far.
    last_depth: usize,
    depth: usize,
    /// Some branch has more than one part.
    joined: bool,
}

fn parse_toks(toks: &[Tok]) -> Result<(Node, u16), &'static str> {
    let mut i = 0usize;
    let mut frames = vec![PFrame {
        init: 0,
        completed: 0,
        pending: None,
        group_id: None,
        alts: Vec::new(),
        parts: Vec::new(),
        last_depth: 0,
        depth: 0,
        joined: false,
    }];
    let mut groups: u32 = 0;
    let mut refs = 0u16;
    loop {
        if i >= toks.len() || matches!(toks[i], Tok::Or | Tok::RPar) {
            if i < toks.len() && matches!(toks[i], Tok::Or) {
                let branch = take_branch(frames.last_mut().unwrap());
                let fr = frames.last_mut().unwrap();
                fr.alts.push(branch);
                i += 1;
                let in_group = frames.len() > 1;
                let next_empty = i >= toks.len()
                    || matches!(toks[i], Tok::Or)
                    || (in_group && matches!(toks[i], Tok::RPar));
                if !next_empty {
                    let fr = frames.last_mut().unwrap();
                    fr.pending = Some(fr.completed);
                    fr.completed = fr.init;
                }
                continue;
            }
            if i < toks.len() && matches!(toks[i], Tok::RPar) {
                if frames.len() == 1 {
                    return Err(ERPAREN);
                }
                let branch = take_branch(frames.last_mut().unwrap());
                let mut fr = frames.pop().unwrap();
                fr.alts.push(branch);
                let mut map = fr.completed;
                if let Some(id) = fr.group_id
                    && id <= 9
                {
                    map |= 1u16 << (id - 1);
                }
                // The alternation and the branch are nodes of their own, if present.
                let extra = usize::from(fr.alts.len() > 1) + usize::from(fr.joined);
                let node = Node::Group {
                    id: fr.group_id.unwrap_or(0),
                    inner: Box::new(mk_alt(fr.alts)),
                };
                let parent = frames.last_mut().unwrap();
                parent.completed = map;
                parent.parts.push(node);
                parent.nest(fr.depth + 1 + extra)?;
                i += 1;
                continue;
            }
            let branch = take_branch(frames.last_mut().unwrap());
            frames.last_mut().unwrap().alts.push(branch);
            if frames.len() != 1 {
                return Err(EPAREN);
            }
            let node = mk_alt(std::mem::take(&mut frames.last_mut().unwrap().alts));
            return Ok((node, refs));
        }
        match &toks[i] {
            Tok::LPar => {
                if frames.len() > PAREN_LIMIT {
                    return Err(STACK);
                }
                let completed = frames.last().unwrap().completed;
                groups += 1;
                frames.push(PFrame {
                    init: completed,
                    completed,
                    pending: None,
                    group_id: Some(groups),
                    alts: Vec::new(),
                    parts: Vec::new(),
                    last_depth: 0,
                    depth: 0,
                    joined: false,
                });
                i += 1;
            }
            Tok::Quant { min, max } => {
                let fr = frames.last_mut().unwrap();
                let base = if fr.parts.is_empty() {
                    Node::Empty
                } else {
                    fr.parts.pop().unwrap()
                };
                fr.parts.push(apply_quant(base, *min, *max));
                fr.nest(fr.last_depth + 1)?;
                i += 1;
            }
            Tok::Back(n) => {
                let fr = frames.last_mut().unwrap();
                let bit = 1u16 << (n - 1);
                if fr.completed & bit == 0 {
                    return Err(ESUBREG);
                }
                refs |= bit;
                fr.leaf(Node::BackRef(*n));
                i += 1;
            }
            Tok::Lit(b) => {
                frames.last_mut().unwrap().leaf(Node::Lit(*b));
                i += 1;
            }
            Tok::Any => {
                frames.last_mut().unwrap().leaf(Node::Any);
                i += 1;
            }
            Tok::Class(c) => {
                frames.last_mut().unwrap().leaf(Node::Class(c.clone()));
                i += 1;
            }
            Tok::Anchor(a) => {
                frames.last_mut().unwrap().leaf(Node::Anchor(*a));
                i += 1;
            }
            Tok::Or | Tok::RPar => unreachable!(),
        }
    }
}

impl PFrame {
    fn leaf(&mut self, node: Node) {
        self.parts.push(node);
        self.last_depth = 0;
    }

    fn nest(&mut self, depth: usize) -> Result<(), &'static str> {
        self.last_depth = depth;
        self.depth = self.depth.max(depth);
        if depth > DEPTH_LIMIT { Err(STACK) } else { Ok(()) }
    }
}

fn take_branch(fr: &mut PFrame) -> Node {
    if let Some(acc) = fr.pending.take() {
        fr.completed |= acc;
    }
    fr.joined |= fr.parts.len() > 1;
    concat(std::mem::take(&mut fr.parts))
}

fn concat(parts: Vec<Node>) -> Node {
    match parts.len() {
        0 => Node::Empty,
        1 => parts.into_iter().next().unwrap(),
        _ => Node::Concat(parts),
    }
}

fn mk_alt(alts: Vec<Node>) -> Node {
    match alts.len() {
        0 => Node::Empty,
        1 => alts.into_iter().next().unwrap(),
        _ => Node::Alt(alts),
    }
}

fn apply_quant(node: Node, min: u32, max: Option<u32>) -> Node {
    if matches!(node, Node::Anchor(_)) {
        if min == 0 {
            return Node::Empty;
        }
        return node;
    }
    if matches!(node, Node::Empty) || (min == 0 && max == Some(0)) {
        return Node::Empty;
    }
    if min == 1 && max == Some(1) {
        return node;
    }
    Node::Repeat {
        inner: Box::new(node),
        min,
        max,
    }
}

fn simplify(node: Node) -> Node {
    match node {
        Node::Concat(xs) => {
            let mut out = Vec::new();
            for x in xs {
                match simplify(x) {
                    Node::Empty => {}
                    Node::Concat(ys) => out.extend(ys),
                    z => out.push(z),
                }
            }
            concat(out)
        }
        Node::Alt(xs) => {
            let xs: Vec<Node> = xs.into_iter().map(simplify).collect();
            mk_alt(xs)
        }
        Node::Repeat { inner, min, max } => apply_quant(simplify(*inner), min, max),
        Node::Group { id, inner } => Node::Group {
            id,
            inner: Box::new(simplify(*inner)),
        },
        other => other,
    }
}

fn is_nullable(node: &Node) -> bool {
    match node {
        Node::Empty => true,
        Node::Lit(_) | Node::Any | Node::Class(_) | Node::Anchor(_) | Node::BackRef(_) => false,
        Node::Concat(xs) => xs.iter().all(is_nullable),
        Node::Alt(xs) => xs.iter().any(is_nullable),
        Node::Repeat { min, .. } => *min == 0,
        Node::Group { inner, .. } => is_nullable(inner),
    }
}

fn literal_of(node: &Node, utf8: bool) -> Option<Vec<u8>> {
    match node {
        Node::Empty => Some(Vec::new()),
        Node::Lit(unit) => {
            let mut v = Vec::new();
            chars::push_unit(&mut v, *unit, utf8);
            Some(v)
        }
        Node::Concat(xs) => {
            let mut v = Vec::new();
            for x in xs {
                v.extend(literal_of(x, utf8)?);
            }
            Some(v)
        }
        Node::Group { inner, .. } => literal_of(inner, utf8),
        Node::Repeat {
            inner,
            min,
            max: Some(max),
        } if min == max && *min <= 8 => {
            let piece = literal_of(inner, utf8)?;
            if piece.len().saturating_mul(*min as usize) > 64 {
                return None;
            }
            Some(piece.repeat(*min as usize))
        }
        Node::Alt(xs) if xs.len() == 1 => literal_of(&xs[0], utf8),
        _ => None,
    }
}

fn lit_has(hay: &[u8], pat: &[u8], ignore_case: bool) -> bool {
    if pat.is_empty() {
        return true;
    }
    if pat.len() > hay.len() {
        return false;
    }
    hay.windows(pat.len()).any(|w| {
        if ignore_case {
            w.eq_ignore_ascii_case(pat)
        } else {
            w == pat
        }
    })
}

fn find_lit(hay: &[u8], pat: &[u8], ignore_case: bool, min_start: usize) -> Option<(usize, usize)> {
    if min_start > hay.len() {
        return None;
    }
    if pat.is_empty() {
        return Some((min_start, min_start));
    }
    let h = &hay[min_start..];
    if pat.len() > h.len() {
        return None;
    }
    for i in 0..=h.len() - pat.len() {
        let w = &h[i..i + pat.len()];
        let ok = if ignore_case {
            w.eq_ignore_ascii_case(pat)
        } else {
            w == pat
        };
        if ok {
            return Some((min_start + i, min_start + i + pat.len()));
        }
    }
    None
}

// --- compiler ----------------------------------------------------------------

#[derive(Default)]
struct Prog {
    ops: Vec<Op>,
    classes: Vec<Class>,
    /// Groups to capture, one bit each. Zero compiles `\n` as `.*`.
    refs: u16,
    utf8: bool,
}

fn compile_prog(node: &Node, refs: u16, utf8: bool) -> Prog {
    let mut c = Prog {
        refs,
        utf8,
        ..Prog::default()
    };
    c.compile(node);
    c.ops.push(Op::Match);
    c
}

impl Prog {
    /// Whether the state at `pc`, which reads one unit, takes this one.
    fn accepts(&self, pc: u32, unit: u32, ignore_case: bool) -> bool {
        match self.ops[pc as usize] {
            Op::Lit(pat) => unit_eq(unit, pat, ignore_case, self.utf8),
            Op::Any => unit < chars::BAD,
            Op::Class(idx) => self.classes[idx as usize].hit(unit, ignore_case, self.utf8),
            _ => false,
        }
    }

    fn here(&self) -> u32 {
        self.ops.len() as u32
    }

    fn emit(&mut self, op: Op) -> u32 {
        let pc = self.here();
        self.ops.push(op);
        pc
    }

    fn compile(&mut self, node: &Node) {
        match node {
            Node::Empty => {}
            Node::Lit(unit) => {
                self.emit(Op::Lit(*unit));
            }
            Node::Any => {
                self.emit(Op::Any);
            }
            Node::Class(class) => {
                // Copies of a repeated class share one entry.
                if self.classes.last() != Some(class) {
                    self.classes.push(class.clone());
                }
                self.emit(Op::Class(self.classes.len() as u32 - 1));
            }
            Node::Anchor(a) => {
                self.emit(Op::Anchor(*a));
            }
            Node::Concat(xs) => {
                for x in xs {
                    self.compile(x);
                }
            }
            Node::Alt(xs) => self.compile_alt(xs),
            Node::Repeat { inner, min, max } => self.compile_rep(inner, *min, *max),
            Node::Group { id, inner } => {
                if *id <= 9 && self.refs & (1 << (id - 1)) != 0 {
                    self.emit(Op::Save((id - 1) as u8 * 2));
                    self.compile(inner);
                    self.emit(Op::Save((id - 1) as u8 * 2 + 1));
                } else {
                    self.compile(inner);
                }
            }
            Node::BackRef(_) if self.refs == 0 => self.emit_star(&Node::Any),
            Node::BackRef(n) => {
                self.emit(Op::BackRef(*n));
            }
        }
    }

    fn compile_alt(&mut self, arms: &[Node]) {
        if arms.is_empty() {
            return;
        }
        if arms.len() == 1 {
            self.compile(&arms[0]);
            return;
        }
        let mut splits = Vec::new();
        let mut jumps = Vec::new();
        for (i, arm) in arms.iter().enumerate() {
            if i + 1 != arms.len() {
                let s = self.emit(Op::Split(0, 0));
                splits.push(s);
            }
            self.compile(arm);
            if i + 1 != arms.len() {
                let j = self.emit(Op::Jump(0));
                jumps.push(j);
                let next = self.here();
                if let Op::Split(a, _) = &mut self.ops[splits[i] as usize] {
                    *a = splits[i] + 1;
                }
                if let Op::Split(_, b) = &mut self.ops[splits[i] as usize] {
                    *b = next;
                }
            }
        }
        let end = self.here();
        for j in jumps {
            if let Op::Jump(t) = &mut self.ops[j as usize] {
                *t = end;
            }
        }
    }

    fn compile_rep(&mut self, inner: &Node, min: u32, max: Option<u32>) {
        let mut last = self.here();
        for _ in 0..min {
            last = self.here();
            self.compile(inner);
        }
        let Some(max) = max else {
            if min == 0 {
                self.emit_star(inner);
            } else {
                // Loop over the last copy. One more would double nested `+` each time.
                let split = self.here();
                self.emit(Op::Split(last, split + 1));
            }
            return;
        };
        let mut splits = Vec::new();
        for _ in min..max {
            splits.push(self.emit(Op::Split(0, 0)));
            self.compile(inner);
        }
        let end = self.here();
        for s in splits {
            self.ops[s as usize] = Op::Split(s + 1, end);
        }
    }

    fn emit_star(&mut self, inner: &Node) {
        let start = self.emit(Op::Split(0, 0));
        self.compile(inner);
        self.emit(Op::Jump(start));
        self.ops[start as usize] = Op::Split(start + 1, self.here());
    }
}

// --- Thompson matcher --------------------------------------------------------

#[derive(Clone, Copy)]
struct Th {
    pc: u32,
    start: usize,
}

/// One pass over `text`. Both lists stay sorted by `start`, so the first
/// thread to reach a state at some position has the leftmost start.
/// Without `longest`, only the start counts and the pass ends once it is known.
fn thompson(
    prog: &Prog,
    text: &[u8],
    ignore_case: bool,
    min_start: usize,
    max_end: usize,
    longest: bool,
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    let mut seen = vec![usize::MAX; prog.ops.len()];
    let mut now: Vec<Th> = Vec::new();
    let mut next: Vec<Th> = Vec::new();
    let mut stack: Vec<u32> = Vec::new();
    let mut pos = min_start;
    while pos <= max_end {
        if best.is_none() {
            now.push(Th { pc: 0, start: pos });
        }
        if now.is_empty() {
            break;
        }
        let unit = unit_at(&text[..max_end], pos, prog.utf8);
        for th in now.drain(..) {
            if best.is_some_and(|(start, _)| th.start > start || (!longest && th.start == start)) {
                break;
            }
            stack.push(th.pc);
            while let Some(pc) = stack.pop() {
                if std::mem::replace(&mut seen[pc as usize], pos) == pos {
                    continue;
                }
                let hit = match prog.ops[pc as usize] {
                    Op::Split(a, b) => {
                        stack.extend([b, a]);
                        false
                    }
                    Op::Jump(a) => {
                        stack.push(a);
                        false
                    }
                    Op::Anchor(a) => {
                        if anchor_ok(a, text, pos, prog.utf8) {
                            stack.push(pc + 1);
                        }
                        false
                    }
                    Op::Match => {
                        consider(&mut best, th.start, pos);
                        false
                    }
                    Op::Lit(_) | Op::Any | Op::Class(_) => {
                        unit.is_some_and(|(unit, _)| prog.accepts(pc, unit, ignore_case))
                    }
                    Op::Save(_) | Op::BackRef(_) => unreachable!("only in `exact`"),
                };
                if hit {
                    next.push(Th {
                        pc: pc + 1,
                        start: th.start,
                    });
                }
            }
        }
        std::mem::swap(&mut now, &mut next);
        pos += unit.map_or(1, |(_, len)| len);
    }
    best
}

fn consider(best: &mut Option<(usize, usize)>, start: usize, end: usize) {
    match *best {
        None => *best = Some((start, end)),
        Some((s, e)) if start < s || (start == s && end > e) => *best = Some((start, end)),
        _ => {}
    }
}

fn anchor_ok(anc: Anc, text: &[u8], pos: usize, utf8: bool) -> bool {
    let left = || chars::word_before(text, pos, utf8);
    let right = || chars::word_after(text, pos, utf8);
    match anc {
        Anc::Bol | Anc::Buf => pos == 0,
        Anc::Eol | Anc::BufEnd => pos == text.len(),
        Anc::Bow => !left() && right(),
        Anc::Eow => left() && !right(),
        Anc::Word => left() != right(),
        Anc::NotWord => left() == right(),
    }
}

// --- back-reference matcher --------------------------------------------------

type Caps = [u32; 18];

/// Longest match that starts at `start`: a search over every reachable
/// `(state, position, captures)`, with its own stack instead of recursion.
fn back_longest(
    prog: &Prog,
    text: &[u8],
    ignore_case: bool,
    start: usize,
    max_end: usize,
) -> Option<usize> {
    // `text` with its end is only for the anchors.
    let readable = &text[..max_end];
    let mut best = None;
    let mut seen: HashSet<(u32, usize, Caps)> = HashSet::new();
    let mut stack = vec![(0u32, start, [u32::MAX; 18])];
    while let Some((pc, pos, mut caps)) = stack.pop() {
        let step = match prog.ops[pc as usize] {
            Op::Match => {
                best = best.max(Some(pos));
                if pos == max_end {
                    break;
                }
                None
            }
            Op::Jump(a) => {
                stack.push((a, pos, caps));
                None
            }
            // Every loop and every join of two paths leads to a `Split`,
            // so remembering those alone is enough.
            Op::Split(a, b) => {
                if seen.insert((pc, pos, caps)) {
                    stack.push((b, pos, caps));
                    stack.push((a, pos, caps));
                }
                None
            }
            Op::Anchor(a) => anchor_ok(a, text, pos, prog.utf8).then_some(0),
            Op::Save(slot) => {
                caps[slot as usize] = pos as u32;
                Some(0)
            }
            Op::BackRef(n) => {
                let slot = (n as usize - 1) * 2;
                // An unset or reopened group has no text to compare with.
                readable
                    .get(caps[slot] as usize..caps[slot + 1] as usize)
                    .and_then(|cap| chars::repeats(cap, &readable[pos..], ignore_case, prog.utf8))
            }
            Op::Lit(_) | Op::Any | Op::Class(_) => unit_at(readable, pos, prog.utf8)
                .filter(|&(unit, _)| prog.accepts(pc, unit, ignore_case))
                .map(|(_, len)| len),
        };
        if let Some(len) = step {
            stack.push((pc + 1, pos + len, caps));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(pat: &str, ext: bool) -> String {
        match compile(pat.as_bytes(), ext) {
            Err(e) => e.message.to_string(),
            Ok(_) => panic!("expected error for {pat}"),
        }
    }

    fn warns(pat: &str, ext: bool) -> Vec<String> {
        let re = compile(pat.as_bytes(), ext).unwrap_or_else(|e| panic!("{} {pat}", e.message));
        re.warnings().iter().map(Warning::message).collect()
    }

    fn hit(pat: &str, ext: bool, text: &str) -> bool {
        let re = compile(pat.as_bytes(), ext).unwrap();
        is_match(&re, text.as_bytes(), false)
    }

    #[test]
    fn proof_errors() {
        assert_eq!(err("[", false), BADPAT);
        assert_eq!(err("[a", false), EBRACK);
        assert_eq!(err("\\(", false), EPAREN);
        assert_eq!(err("\\)", false), ERPAREN);
        assert_eq!(err("a\\{1", false), EBRACE);
        assert_eq!(err("a\\{2,1\\}", false), BADBR);
        assert_eq!(err("[[:foo:]]", false), ECTYPE);
        assert_eq!(err("[z-a]", false), ERANGE);
        assert_eq!(err("\\", false), EESCAPE);
        assert_eq!(err("\\(a\\)\\2", false), ESUBREG);
        assert_eq!(err("(", true), EPAREN);
        assert_eq!(err("(+)", true), EPAREN);
        assert_eq!(err("(a|*)", true), EPAREN);
        // Here the `+` repeats a literal `{`.
        assert!(hit("(b {+)", true, "b {{"));
        assert!(hit("((b){+)", true, "b{"));
        assert_eq!(err("a{2,1}", true), BADBR);
        assert_eq!(err("\\", true), EESCAPE);
    }

    #[test]
    fn proof_warnings_still_match() {
        assert_eq!(warns("*a", true), vec!["* at start of expression"]);
        assert!(hit("*a", true, "a"));
        assert_eq!(warns("+a", true), vec!["+ at start of expression"]);
        assert!(hit("+a", true, "a"));
        assert_eq!(warns("{1}", true), vec!["{...} at start of expression"]);
        assert!(hit("{1}", true, "a"));
        assert!(hit("{1}", true, ""));
    }

    #[test]
    fn valid_patterns_of_both_syntaxes() {
        let bre = compile(b"\\(ab\\)\\|c", false).unwrap();
        assert!(bre.warnings().is_empty());
        assert!(is_match(&bre, b"ab", false));
        assert!(is_match(&bre, b"c", false));
        assert!(!is_match(&bre, b"a", false));
        let ere = compile(b"(ab)|c+", true).unwrap();
        assert!(ere.warnings().is_empty());
        assert!(is_match(&ere, b"ccc", false));
        assert!(!is_match(&ere, b"b", false));
        assert!(hit("[[:digit:]]", false, "5"));
        assert!(hit("a\\{2\\}", false, "aa"));
        assert!(!hit("a\\{2\\}", false, "a"));
    }

    #[test]
    fn ere_escaped_operators_are_literals() {
        assert!(warns(r"\(ab\)\|c", true).is_empty());
        assert!(!hit(r"\(ab\)\|c", true, "ab"));
        assert!(hit(r"\(ab\)\|c", true, "(ab)|c"));
        assert!(!hit(r"a\{2\}", true, "aa"));
        assert!(hit(r"a\{2\}", true, "a{2}"));
        assert!(warns(r"\\", true).is_empty());
        assert!(hit(r"\\", true, "\\"));
        assert!(warns(r"\+", true).is_empty());
        assert!(hit(r"\+", true, "+"));
        assert!(hit(r"a\{2\}", false, "aa"));
    }

    fn row(pat: &str, ext: bool, ignore: bool, text: &str, hits: &[bool]) {
        let re = compile(pat.as_bytes(), ext).expect(pat);
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(lines.len(), hits.len(), "{pat}");
        for (line, want) in lines.iter().zip(hits) {
            assert_eq!(
                is_match(&re, line.as_bytes(), ignore),
                *want,
                "{pat} on {line:?}"
            );
        }
    }

    fn span(pat: &str, ext: bool, ignore: bool, text: &str) -> Option<(usize, usize)> {
        let re = compile(pat.as_bytes(), ext).expect(pat);
        leftmost_longest(&re, text.as_bytes(), ignore)
    }

    #[test]
    fn proof_match_rows() {
        row("[a-c]b", false, false, "abc\nabd\nxyz", &[true, true, false]);
        row("ab[cd]", false, false, "abc\nabd\nxyz", &[true, true, false]);
        row("[[:digit:]]", false, false, "foo1\nbar", &[true, false]);
        row("[^[:alpha:]]", false, false, "foo1\nbar", &[true, false]);
        row("\\(ab\\)*$", false, false, "ab\nabab\nx", &[true, true, true]);
        row("ab\\|xx", false, false, "ab\nxx", &[true, true]);
        row("a+b", true, false, "aab\nb", &[true, false]);
        row("a\\+b", false, false, "aab\nb", &[true, false]);
        row("a{3}b", true, false, "aaab\nab", &[true, false]);
        row("a\\{2,\\}b", false, false, "aaab\nab", &[true, false]);
        row("(ab)\\1", true, false, "abab\nab", &[true, false]);
        row("\\bb", false, false, "a b\nab", &[true, false]);
        row("\\<b", false, false, "a b\nab", &[true, false]);
        row("a**", true, false, "a", &[true]);
        row("a$\\|^b", false, false, "ab\nba", &[false, true]);
        row("a+b", false, false, "a+b", &[true]);
        row("a|b", false, false, "a|b", &[true]);
        row("a\\.b", false, false, "a.b\naxb", &[true, false]);
        row("B", false, true, "abc", &[true]);
        row("\\w\\+", false, false, "word", &[true]);

        assert_eq!(span("[a-c]b", false, false, "abc"), Some((0, 2)));
        assert_eq!(span("[a-c]b", false, false, "xyz"), None);
        assert_eq!(span("ab[cd]", false, false, "abd"), Some((0, 3)));
        assert_eq!(span("[[:digit:]]", false, false, "foo1"), Some((3, 4)));
        assert_eq!(span("[^[:alpha:]]", false, false, "foo1"), Some((3, 4)));
        assert_eq!(span("\\(ab\\)*$", false, false, "abab"), Some((0, 4)));
        assert_eq!(span("\\(ab\\)*$", false, false, "x"), Some((1, 1)));
        assert_eq!(span("ab\\|xx", false, false, "xx"), Some((0, 2)));
        assert_eq!(span("a+b", true, false, "aab"), Some((0, 3)));
        assert_eq!(span("a\\+b", false, false, "aab"), Some((0, 3)));
        assert_eq!(span("a{3}b", true, false, "aaab"), Some((0, 4)));
        assert_eq!(span("a\\{2,\\}b", false, false, "aaab"), Some((0, 4)));
        assert_eq!(span("(ab)\\1", true, false, "abab"), Some((0, 4)));
        assert_eq!(span("\\bb", false, false, "a b"), Some((2, 3)));
        assert_eq!(span("\\<b", false, false, "a b"), Some((2, 3)));
        assert_eq!(span("a**", true, false, "a"), Some((0, 1)));
        assert_eq!(span("a$\\|^b", false, false, "ba"), Some((0, 1)));
        assert_eq!(span("a+b", false, false, "a+b"), Some((0, 3)));
        assert_eq!(span("a|b", false, false, "a|b"), Some((0, 3)));
        assert_eq!(span("a\\.b", false, false, "a.b"), Some((0, 3)));
        assert_eq!(span("a\\.b", false, false, "axb"), None);
        assert_eq!(span("B", false, true, "abc"), Some((1, 2)));
        assert_eq!(span("\\w\\+", false, false, "word"), Some((0, 4)));
    }

    #[test]
    fn long_lines_and_loops_stay_linear() {
        // Each of these used to queue every end of every run: gigabytes for one line.
        let text = vec![b'a'; 20_000];
        for pat in [".*x", ".*.*x", "a*a*a*x", "(a*)*x", "a{2,}x", "a{1,200}x"] {
            let re = compile(pat.as_bytes(), true).unwrap();
            assert!(!is_match(&re, &text, false), "{pat}");
        }
        // Nested `+` must not double the program at each level.
        let pat = format!("{}a{}", "(".repeat(60), "b?)+".repeat(60));
        let re = compile(pat.as_bytes(), true).unwrap();
        assert_eq!(leftmost_longest(&re, b"xaab", false), Some((1, 4)));
    }

    #[test]
    fn a_back_reference_match_does_not_read_the_rest_of_the_line() {
        let re = compile(br"(.)\1", true).unwrap();
        let text = b"aab".repeat(100_000);
        let begin = std::time::Instant::now();
        let mut hits = 0;
        let mut from = 0;
        while let Some((_, end)) = leftmost_longest_from(&re, &text, false, from) {
            (hits, from) = (hits + 1, end);
            assert!(begin.elapsed().as_secs() < 20, "{hits} hits");
        }
        assert_eq!(hits, 100_000);
    }

    #[test]
    fn repeat_counts_keep_their_bounds() {
        assert_eq!(span("(ab){2,3}", true, false, "abababab"), Some((0, 6)));
        assert_eq!(span("(ab){2,}", true, false, "xabababab"), Some((1, 9)));
        assert_eq!(span("(ab){2,}", true, false, "ab"), None);
        assert_eq!(span("(ab){40,50}c", true, false, &("ab".repeat(39) + "c")), None);
        assert_eq!(span("([ab]c){0,2}d", true, false, "acbcacd"), Some((2, 7)));
        assert_eq!(span("x(a?){3}y", true, false, "xaaay"), Some((0, 5)));
        assert_eq!(span("x(a?){3}y", true, false, "xaaaay"), None);
    }

    #[test]
    fn back_reference_search_has_no_depth_limit() {
        // 8,000 steps used to end the search and report no match.
        let text = "ab".repeat(20_000) + "c";
        assert!(hit(r"^(ab)*\1c$", true, &text));
        assert!(!hit(r"^(ab)*\1d$", true, &text));
        assert_eq!(span(r"(a)(b)?\1", true, false, "abab"), Some((0, 3)));
        assert_eq!(span(r"(a*)*\1b", true, false, "aaab"), Some((0, 4)));
        assert_eq!(span(r"(.).*\1", true, true, "xAba"), Some((1, 4)));
    }

    #[test]
    fn a_limited_match_keeps_the_real_anchors() {
        let within = |pat: &str, text: &str, max_end| {
            let re = compile(pat.as_bytes(), true).unwrap();
            leftmost_longest_within(&re, text.as_bytes(), false, 0, max_end)
        };
        assert_eq!(within("aa$|aab", "aabc", 3), Some((0, 3)));
        assert_eq!(within("aa$|aab", "aabc", 2), None);
        assert_eq!(within(r"a+\>|a", "aab", 2), Some((0, 1)));
        assert_eq!(within("ab", "ab", 1), None);
        assert_eq!(within(r"(a)\1*", "aaaa", 3), Some((0, 3)));
        assert_eq!(within(r"(a)\1$", "aaa", 2), None);
    }

    #[test]
    fn oversized_patterns_are_errors() {
        assert_eq!(err("(((ab){1000,}){1000,}){1000,}", true), EXHAUSTED);
        assert_eq!(err(r"((a)\2{1000}){1000}{1000}", true), EXHAUSTED);
        let deep = || {
            assert_eq!(err(&format!("a{}", "*".repeat(100_000)), true), STACK);
            let stars = format!("{}a{}", "(x|b".repeat(9000), ")*".repeat(9000));
            assert_eq!(err(&stars, true), STACK);
            // A long pattern is fine as long as nothing in it multiplies.
            assert!(!hit(&"a".repeat(600_000), true, "a"));
            assert!(hit(&"(a*|[bc])".repeat(150_000), true, "b"));
            // Many parts side by side are not deep.
            assert!(hit(&"a*b|".repeat(20_000), true, "b"));
        };
        let big = std::thread::Builder::new().stack_size(64 << 20);
        big.spawn(deep).unwrap().join().unwrap();
    }

    #[test]
    fn star_of_star_stays_fast() {
        let re = compile(b"(a*)*b", true).unwrap();
        let mut text = vec![b'a'; 40];
        text.push(b'!');
        assert!(!is_match(&re, &text, false));
        text[40] = b'b';
        assert!(is_match(&re, &text, false));
    }
}
