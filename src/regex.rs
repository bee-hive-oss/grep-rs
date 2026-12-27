//! GNU grep 3.12 basic and extended regular expressions.
//!
//! `re_compile_pattern` runs before the DFA. A regex error is reported alone.
//! If the regex compiler accepts the pattern, the DFA decides the tree,
//! the warnings, and the match. Confusing brackets and a too-big interval
//! that the regex compiler skipped are DFA failures and may follow a warning.

use std::collections::{BTreeMap, HashMap};

const DUP_MAX: i32 = 32767;
const PAREN_LIMIT: usize = 16384;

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

#[derive(Clone, Copy, Debug)]
struct Class {
    bits: [u64; 4],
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
    Lit(u8),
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
    Lit(u8),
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
    Byte(u8),
    Any,
    Class(u32),
    Anchor(Anc),
    Split(u32, u32),
    Jump(u32),
    Save(u8),
    BackRef(u8),
    Match,
    Run {
        kind: RunKind,
        min: u32,
        max: u32,
    },
    SetRep(u32),
    RepSplit { min: u32, max: u32, exit_pc: u32 },
    IncRep,
}

#[derive(Clone, Copy, Debug)]
enum RunKind {
    Byte(u8),
    Any,
    Class(u32),
}

pub struct Regex {
    literal: Option<Vec<u8>>,
    ops: Vec<Op>,
    classes: Vec<Class>,
    has_backref: bool,
    nullable: bool,
    warnings: Vec<Warning>,
}

impl Regex {
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }
}

pub fn compile(pattern: &[u8], extended: bool) -> Result<Regex, CompileError> {
    if let Err(message) = regex_check(pattern, extended) {
        return Err(CompileError {
            message,
            warnings: Vec::new(),
        });
    }
    match dfa_parse(pattern, extended) {
        Ok((node, warnings, has_backref)) => {
            Ok(finish(node, warnings, has_backref))
        }
        Err((warnings, message)) => Err(CompileError { message, warnings }),
    }
}

pub fn is_match(re: &Regex, text: &[u8], ignore_case: bool) -> bool {
    if re.nullable {
        return true;
    }
    if let Some(lit) = &re.literal {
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
    if min_start > text.len() {
        return None;
    }
    if let Some(lit) = &re.literal {
        return find_lit(text, lit, ignore_case, min_start);
    }
    if re.has_backref {
        return back_search(re, text, ignore_case, min_start);
    }
    thompson(re, text, ignore_case, min_start)
}

fn finish(node: Node, warnings: Vec<Warning>, has_backref: bool) -> Regex {
    let node = simplify(node);
    let nullable = is_nullable(&node);
    let literal = if has_backref { None } else { literal_of(&node) };
    let (ops, classes) = if literal.is_some() {
        (Vec::new(), Vec::new())
    } else {
        compile_prog(&node, has_backref)
    };
    Regex {
        literal,
        ops,
        classes,
        has_backref,
        nullable,
        warnings,
    }
}

// --- character classes -------------------------------------------------------

fn bit_set(bits: &mut [u64; 4], b: u8) {
    bits[(b >> 6) as usize] |= 1u64 << (b & 63);
}

fn bit_has(bits: &[u64; 4], b: u8) -> bool {
    bits[(b >> 6) as usize] & (1u64 << (b & 63)) != 0
}

fn bit_or(dst: &mut [u64; 4], src: &[u64; 4]) {
    for i in 0..4 {
        dst[i] |= src[i];
    }
}

fn class_named(name: &[u8]) -> Option<[u64; 4]> {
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

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn class_hit(class: &Class, b: u8, ignore_case: bool) -> bool {
    let mut hit = bit_has(&class.bits, b);
    if ignore_case && b.is_ascii_alphabetic() {
        hit = hit || bit_has(&class.bits, b ^ 0x20);
    }
    if class.neg { !hit } else { hit }
}

fn byte_eq(hay: u8, pat: u8, ignore_case: bool) -> bool {
    hay == pat || (ignore_case && hay.eq_ignore_ascii_case(&pat))
}

// --- brackets ----------------------------------------------------------------

enum Elem {
    Byte(u8),
    Class([u64; 4]),
}

fn parse_bracket(src: &[u8], i: &mut usize) -> Result<(Class, bool), &'static str> {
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
    let mut bits = [0u64; 4];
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
            return Ok((Class { bits, neg }, confusing));
        }
        let elem = bracket_elem(src, i, first)?;
        first = false;
        let ranged = *i < src.len() && src[*i] == b'-' && *i + 1 < src.len() && src[*i + 1] != b']';
        if ranged {
            if *i + 1 >= src.len() {
                return Err(EBRACK);
            }
            *i += 1;
            let end = bracket_elem(src, i, true)?;
            add_range(&mut bits, &elem, &end, &mut special)?;
        } else {
            add_elem(&mut bits, &elem, &mut special)?;
        }
    }
}

fn bracket_elem(src: &[u8], i: &mut usize, accept_hyphen: bool) -> Result<Elem, &'static str> {
    if *i >= src.len() {
        return Err(EBRACK);
    }
    if src[*i] == b'[' && *i + 1 < src.len() {
        let k = src[*i + 1];
        if k == b':' || k == b'.' || k == b'=' {
            return bracket_symbol(src, i, k);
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
    *i += 1;
    Ok(Elem::Byte(c))
}

fn bracket_symbol(src: &[u8], i: &mut usize, delim: u8) -> Result<Elem, &'static str> {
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
            Ok(Elem::Class(bits))
        }
        b'.' | b'=' => {
            if name.len() != 1 {
                return Err(ECOLLATE);
            }
            Ok(Elem::Byte(name[0]))
        }
        _ => Err(EBRACK),
    }
}

fn add_elem(bits: &mut [u64; 4], elem: &Elem, special: &mut bool) -> Result<(), &'static str> {
    match elem {
        Elem::Byte(c) => bit_set(bits, *c),
        Elem::Class(mask) => {
            *special = true;
            bit_or(bits, mask);
        }
    }
    Ok(())
}

fn add_range(
    bits: &mut [u64; 4],
    start: &Elem,
    end: &Elem,
    special: &mut bool,
) -> Result<(), &'static str> {
    *special = true;
    match (start, end) {
        (Elem::Byte(a), Elem::Byte(b)) => {
            if a > b {
                return Err(ERANGE);
            }
            for c in *a..=*b {
                bit_set(bits, c);
            }
            Ok(())
        }
        _ => Err(ERANGE),
    }
}

// --- regex acceptance check (heap stack, no AST) ----------------------------

struct RFrame {
    init: u16,
    completed: u16,
    pending: Option<u16>,
    group_id: Option<u32>,
}

fn regex_check(src: &[u8], ext: bool) -> Result<(), &'static str> {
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
        if ext {
            while i < src.len() && matches!(src[i], b'*' | b'+' | b'?' | b'{') {
                i += 1;
            }
        }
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
        if is_rpar_token(src, i, ext) && (!ext || frames.len() > 1) {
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
            while dup_follows(src, i, ext) {
                if !apply_regex_dup(src, &mut i, ext)? {
                    break;
                }
            }
            caret_here = false;
            continue;
        }
        let anchor = read_atom(src, &mut i, ext, frames.last_mut().unwrap(), caret_here)?;
        caret_here = false;
        if !anchor {
            while dup_follows(src, i, ext) {
                if !apply_regex_dup(src, &mut i, ext)? {
                    break;
                }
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

/// `Ok(true)` consumed a real duplication. `Ok(false)` rolled an ERE `{` back
/// to a literal and left `i` just after that brace.
fn apply_regex_dup(src: &[u8], i: &mut usize, ext: bool) -> Result<bool, &'static str> {
    if *i >= src.len() {
        return Ok(false);
    }
    if src[*i] == b'*' || (ext && (src[*i] == b'+' || src[*i] == b'?')) {
        *i += 1;
        return Ok(true);
    }
    if !ext && src[*i] == b'\\' {
        let c = src.get(*i + 1).copied();
        if c == Some(b'+') || c == Some(b'?') {
            *i += 2;
            return Ok(true);
        }
        if c == Some(b'{') {
            return regex_brace(src, i, false);
        }
    }
    if ext && src[*i] == b'{' {
        return regex_brace(src, i, true);
    }
    Ok(false)
}

fn regex_brace(src: &[u8], i: &mut usize, ext: bool) -> Result<bool, &'static str> {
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
            return Ok(false);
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
    Ok(true)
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
            let (_class, _confusing) = parse_bracket(src, i)?;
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
    laststart: bool,
    lasttok: Last,
    paren: i32,
    warnings: Vec<Warning>,
}

type ParseOut = (Node, Vec<Warning>, bool);
type LexOut = (Vec<Tok>, Vec<Warning>);
type DfaFail = (Vec<Warning>, &'static str);

fn dfa_parse(src: &[u8], ext: bool) -> Result<ParseOut, DfaFail> {
    let (toks, warnings) = dfa_lex(src, ext)?;
    let (node, has_backref) = parse_toks(&toks).map_err(|m| (warnings.clone(), m))?;
    Ok((node, warnings, has_backref))
}

fn dfa_lex(src: &[u8], ext: bool) -> Result<LexOut, DfaFail> {
    let mut lx = Lx {
        s: src,
        i: 0,
        ext,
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
            return self.escaped(self.s[self.i + 1]);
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
            b'w' => Ok(Some(self.class_tok(word_bits(), false))),
            b'W' => Ok(Some(self.class_tok(word_bits(), true))),
            b's' => Ok(Some(self.class_tok(space_bits(), false))),
            b'S' => Ok(Some(self.class_tok(space_bits(), true))),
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
                let (class, confusing) = parse_bracket(self.s, &mut self.i)?;
                if confusing {
                    return Err(CONFUSING);
                }
                self.laststart = false;
                self.lasttok = Last::Other;
                Ok(Some(Tok::Class(class)))
            }
            _ => {
                self.i += 1;
                Ok(Some(self.lit(c)))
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

    fn class_tok(&mut self, bits: [u64; 4], neg: bool) -> Tok {
        self.laststart = false;
        self.lasttok = Last::Other;
        Tok::Class(Class { bits, neg })
    }

    fn lit(&mut self, c: u8) -> Tok {
        self.laststart = false;
        self.lasttok = Last::Other;
        Tok::Lit(c)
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
}

fn parse_toks(toks: &[Tok]) -> Result<(Node, bool), &'static str> {
    let mut i = 0usize;
    let mut frames = vec![PFrame {
        init: 0,
        completed: 0,
        pending: None,
        group_id: None,
        alts: Vec::new(),
        parts: Vec::new(),
    }];
    let mut groups: u32 = 0;
    let mut has_backref = false;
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
                let node = Node::Group {
                    id: fr.group_id.unwrap_or(0),
                    inner: Box::new(mk_alt(fr.alts)),
                };
                let parent = frames.last_mut().unwrap();
                parent.completed = map;
                parent.parts.push(node);
                i += 1;
                continue;
            }
            let branch = take_branch(frames.last_mut().unwrap());
            frames.last_mut().unwrap().alts.push(branch);
            if frames.len() != 1 {
                return Err(EPAREN);
            }
            let node = mk_alt(std::mem::take(&mut frames.last_mut().unwrap().alts));
            return Ok((node, has_backref));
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
                i += 1;
            }
            Tok::Back(n) => {
                let fr = frames.last_mut().unwrap();
                let bit = 1u16 << (n - 1);
                if fr.completed & bit == 0 {
                    return Err(ESUBREG);
                }
                has_backref = true;
                fr.parts.push(Node::BackRef(*n));
                i += 1;
            }
            Tok::Lit(b) => {
                frames.last_mut().unwrap().parts.push(Node::Lit(*b));
                i += 1;
            }
            Tok::Any => {
                frames.last_mut().unwrap().parts.push(Node::Any);
                i += 1;
            }
            Tok::Class(c) => {
                frames.last_mut().unwrap().parts.push(Node::Class(*c));
                i += 1;
            }
            Tok::Anchor(a) => {
                frames.last_mut().unwrap().parts.push(Node::Anchor(*a));
                i += 1;
            }
            Tok::Or | Tok::RPar => unreachable!(),
        }
    }
}

fn take_branch(fr: &mut PFrame) -> Node {
    if let Some(acc) = fr.pending.take() {
        fr.completed |= acc;
    }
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

fn literal_of(node: &Node) -> Option<Vec<u8>> {
    match node {
        Node::Empty => Some(Vec::new()),
        Node::Lit(b) => Some(vec![*b]),
        Node::Concat(xs) => {
            let mut v = Vec::new();
            for x in xs {
                v.extend(literal_of(x)?);
            }
            Some(v)
        }
        Node::Group { inner, .. } => literal_of(inner),
        Node::Repeat {
            inner,
            min,
            max: Some(max),
        } if min == max && *min <= 8 => {
            let piece = literal_of(inner)?;
            if piece.len().saturating_mul(*min as usize) > 64 {
                return None;
            }
            Some(piece.repeat(*min as usize))
        }
        Node::Alt(xs) if xs.len() == 1 => literal_of(&xs[0]),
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

struct Comp {
    ops: Vec<Op>,
    classes: Vec<Class>,
    has_backref: bool,
    in_counter: bool,
}

fn compile_prog(node: &Node, has_backref: bool) -> (Vec<Op>, Vec<Class>) {
    let mut c = Comp {
        ops: Vec::new(),
        classes: Vec::new(),
        has_backref,
        in_counter: false,
    };
    c.compile(node);
    c.ops.push(Op::Match);
    (c.ops, c.classes)
}

impl Comp {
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
            Node::Lit(b) => {
                self.emit(Op::Byte(*b));
            }
            Node::Any => {
                self.emit(Op::Any);
            }
            Node::Class(class) => {
                let idx = self.classes.len() as u32;
                self.classes.push(*class);
                self.emit(Op::Class(idx));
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
                if self.has_backref && *id <= 9 {
                    self.emit(Op::Save((id - 1) as u8 * 2));
                    self.compile(inner);
                    self.emit(Op::Save((id - 1) as u8 * 2 + 1));
                } else {
                    self.compile(inner);
                }
            }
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
        if let Some(kind) = self.run_kind(inner) {
            let max_u = max.unwrap_or(u32::MAX);
            self.emit_run(kind, min, max_u);
            return;
        }
        match max {
            None => {
                for _ in 0..min {
                    self.compile(inner);
                }
                self.emit_star(inner);
            }
            Some(maxv) => {
                let unroll = self.in_counter || maxv <= 32;
                if unroll {
                    for _ in 0..min {
                        self.compile(inner);
                    }
                    for _ in min..maxv {
                        self.emit_opt(inner);
                    }
                } else {
                    self.emit_counted(inner, min, maxv);
                }
            }
        }
    }

    fn run_kind(&mut self, node: &Node) -> Option<RunKind> {
        if self.has_backref && contains_group(node) {
            return None;
        }
        match node {
            Node::Lit(b) => Some(RunKind::Byte(*b)),
            Node::Any => Some(RunKind::Any),
            Node::Class(class) => {
                let idx = self.classes.len() as u32;
                self.classes.push(*class);
                Some(RunKind::Class(idx))
            }
            _ => None,
        }
    }

    fn emit_run(&mut self, kind: RunKind, min: u32, max: u32) {
        self.emit(Op::Run { kind, min, max });
    }

    fn emit_star(&mut self, inner: &Node) {
        let start = self.emit(Op::Split(0, 0));
        self.compile(inner);
        self.emit(Op::Jump(start));
        let end = self.here();
        if let Op::Split(a, b) = &mut self.ops[start as usize] {
            *a = start + 1;
            *b = end;
        }
    }

    fn emit_opt(&mut self, inner: &Node) {
        let split = self.emit(Op::Split(0, 0));
        self.compile(inner);
        let end = self.here();
        if let Op::Split(a, b) = &mut self.ops[split as usize] {
            *a = split + 1;
            *b = end;
        }
    }

    fn emit_counted(&mut self, inner: &Node, min: u32, max: u32) {
        self.emit(Op::SetRep(0));
        let loop_pc = self.here();
        let split = self.emit(Op::RepSplit {
            min,
            max,
            exit_pc: 0,
        });
        let was = self.in_counter;
        self.in_counter = true;
        self.compile(inner);
        self.in_counter = was;
        self.emit(Op::IncRep);
        self.emit(Op::Jump(loop_pc));
        let end = self.here();
        if let Op::RepSplit { exit_pc, .. } = &mut self.ops[split as usize] {
            *exit_pc = end;
        }
    }
}

fn contains_group(node: &Node) -> bool {
    match node {
        Node::Group { .. } => true,
        Node::Concat(xs) | Node::Alt(xs) => xs.iter().any(contains_group),
        Node::Repeat { inner, .. } => contains_group(inner),
        _ => false,
    }
}

// --- Thompson matcher --------------------------------------------------------

#[derive(Clone, Copy)]
struct Th {
    pc: u32,
    start: usize,
    rep: u32,
}

fn thompson(re: &Regex, text: &[u8], ignore_case: bool, min_start: usize) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    let mut sched: BTreeMap<usize, Vec<Th>> = BTreeMap::new();
    let mut pos = min_start;
    while pos <= text.len() {
        let incoming = sched.remove(&pos).unwrap_or_default();
        let mut seeds = incoming;
        if best.is_none() {
            seeds.push(Th {
                pc: 0,
                start: pos,
                rep: 0,
            });
        }
        if seeds.is_empty() {
            if best.is_some() {
                if let Some((&n, _)) = sched.iter().next() {
                    pos = n;
                    continue;
                }
                break;
            }
            pos += 1;
            continue;
        }
        {
            let mut vm = Vm {
                ops: &re.ops,
                classes: &re.classes,
                text,
                ignore_case,
                best: &mut best,
                sched: &mut sched,
            };
            close(&mut vm, pos, &seeds);
        }
        if let Some((bs, _)) = best
            && sched.is_empty()
        {
            // A match exists and nothing can extend an earlier start.
            let done = seeds.iter().all(|t| bs < t.start);
            if done && bs < pos {
                break;
            }
        }
        pos += 1;
    }
    best
}

struct Vm<'a> {
    ops: &'a [Op],
    classes: &'a [Class],
    text: &'a [u8],
    ignore_case: bool,
    best: &'a mut Option<(usize, usize)>,
    sched: &'a mut BTreeMap<usize, Vec<Th>>,
}

fn close(vm: &mut Vm<'_>, pos: usize, seeds: &[Th]) {
    let ops = vm.ops;
    let classes = vm.classes;
    let text = vm.text;
    let ignore_case = vm.ignore_case;
    let best = &mut *vm.best;
    let sched = &mut *vm.sched;
    let mut seen: HashMap<(u32, u32), usize> = HashMap::new();
    let mut stack: Vec<Th> = seeds.to_vec();
    while let Some(th) = stack.pop() {
        if let Some((bs, _)) = *best
            && th.start > bs
        {
            continue;
        }
        if th.pc as usize >= ops.len() {
            continue;
        }
        if let Some(&prev) = seen.get(&(th.pc, th.rep))
            && prev <= th.start
        {
            continue;
        }
        seen.insert((th.pc, th.rep), th.start);
        match ops[th.pc as usize] {
            Op::Split(a, b) => {
                stack.push(Th { pc: a, ..th });
                stack.push(Th { pc: b, ..th });
            }
            Op::Jump(a) => stack.push(Th { pc: a, ..th }),
            Op::Anchor(a) => {
                if anchor_ok(a, text, pos) {
                    stack.push(Th { pc: th.pc + 1, ..th });
                }
            }
            Op::SetRep(v) => stack.push(Th {
                pc: th.pc + 1,
                rep: v,
                start: th.start,
            }),
            Op::IncRep => stack.push(Th {
                pc: th.pc + 1,
                rep: th.rep.saturating_add(1),
                start: th.start,
            }),
            Op::RepSplit { min, max, exit_pc } => {
                if th.rep >= max {
                    stack.push(Th { pc: exit_pc, ..th });
                } else if th.rep >= min {
                    stack.push(Th { pc: exit_pc, ..th });
                    stack.push(Th { pc: th.pc + 1, ..th });
                } else {
                    stack.push(Th { pc: th.pc + 1, ..th });
                }
            }
            Op::Save(_) => stack.push(Th { pc: th.pc + 1, ..th }),
            Op::Match => consider(best, th.start, pos),
            Op::Byte(b) => {
                if pos < text.len() && byte_eq(text[pos], b, ignore_case) {
                    schedule(sched, pos + 1, Th { pc: th.pc + 1, ..th });
                }
            }
            Op::Any => {
                if pos < text.len() {
                    schedule(sched, pos + 1, Th { pc: th.pc + 1, ..th });
                }
            }
            Op::Class(idx) => {
                if pos < text.len() && class_hit(&classes[idx as usize], text[pos], ignore_case) {
                    schedule(sched, pos + 1, Th { pc: th.pc + 1, ..th });
                }
            }
            Op::Run { kind, min, max } => {
                if min == 0 {
                    stack.push(Th { pc: th.pc + 1, ..th });
                }
                let mut k = 0u32;
                let mut p = pos;
                while k < max && p < text.len() && run_hit(kind, classes, text[p], ignore_case) {
                    p += 1;
                    k += 1;
                    if k >= min {
                        if p == pos {
                            stack.push(Th { pc: th.pc + 1, ..th });
                        } else {
                            schedule(sched, p, Th { pc: th.pc + 1, ..th });
                        }
                    }
                }
            }
            Op::BackRef(_) => {}
        }
    }
}

fn schedule(sched: &mut BTreeMap<usize, Vec<Th>>, pos: usize, th: Th) {
    sched.entry(pos).or_default().push(th);
}

fn consider(best: &mut Option<(usize, usize)>, start: usize, end: usize) {
    match *best {
        None => *best = Some((start, end)),
        Some((s, e)) if start < s || (start == s && end > e) => *best = Some((start, end)),
        _ => {}
    }
}

fn run_hit(kind: RunKind, classes: &[Class], b: u8, ignore_case: bool) -> bool {
    match kind {
        RunKind::Byte(p) => byte_eq(b, p, ignore_case),
        RunKind::Any => true,
        RunKind::Class(idx) => class_hit(&classes[idx as usize], b, ignore_case),
    }
}

fn anchor_ok(anc: Anc, text: &[u8], pos: usize) -> bool {
    let left = pos > 0 && is_word_byte(text[pos - 1]);
    let right = pos < text.len() && is_word_byte(text[pos]);
    match anc {
        Anc::Bol | Anc::Buf => pos == 0,
        Anc::Eol | Anc::BufEnd => pos == text.len(),
        Anc::Bow => !left && right,
        Anc::Eow => left && !right,
        Anc::Word => left != right,
        Anc::NotWord => left == right,
    }
}

// --- back-reference matcher --------------------------------------------------

type BtKey = (u32, u32, u32, [u32; 18]);

struct Backtrack<'a> {
    re: &'a Regex,
    text: &'a [u8],
    ignore_case: bool,
    memo: HashMap<BtKey, Option<u32>>,
    busy: HashMap<BtKey, ()>,
}

fn back_search(
    re: &Regex,
    text: &[u8],
    ignore_case: bool,
    min_start: usize,
) -> Option<(usize, usize)> {
    for start in min_start..=text.len() {
        let mut caps = [u32::MAX; 18];
        let mut bt = Backtrack {
            re,
            text,
            ignore_case,
            memo: HashMap::new(),
            busy: HashMap::new(),
        };
        if let Some(end) = explore(&mut bt, 0, start, 0, &mut caps, 0) {
            return Some((start, end));
        }
    }
    None
}

fn explore(
    bt: &mut Backtrack<'_>,
    pc: u32,
    pos: usize,
    rep: u32,
    caps: &mut [u32; 18],
    depth: u32,
) -> Option<usize> {
    if depth > 8_000 || pc as usize >= bt.re.ops.len() {
        return None;
    }
    let key = (pc, pos as u32, rep, *caps);
    if let Some(hit) = bt.memo.get(&key) {
        return hit.map(|n| n as usize);
    }
    if bt.busy.contains_key(&key) {
        return None;
    }
    bt.busy.insert(key, ());
    let op = bt.re.ops[pc as usize];
    let result = match op {
        Op::Match => Some(pos),
        Op::Jump(a) => explore(bt, a, pos, rep, caps, depth + 1),
        Op::Split(a, b) => {
            let left = explore(bt, a, pos, rep, caps, depth + 1);
            let right = explore(bt, b, pos, rep, caps, depth + 1);
            max_end(left, right)
        }
        Op::Anchor(a) => {
            if anchor_ok(a, bt.text, pos) {
                explore(bt, pc + 1, pos, rep, caps, depth + 1)
            } else {
                None
            }
        }
        Op::Byte(b) => {
            if pos < bt.text.len() && byte_eq(bt.text[pos], b, bt.ignore_case) {
                explore(bt, pc + 1, pos + 1, rep, caps, depth + 1)
            } else {
                None
            }
        }
        Op::Any => {
            if pos < bt.text.len() {
                explore(bt, pc + 1, pos + 1, rep, caps, depth + 1)
            } else {
                None
            }
        }
        Op::Class(idx) => {
            if pos < bt.text.len() && class_hit(&bt.re.classes[idx as usize], bt.text[pos], bt.ignore_case)
            {
                explore(bt, pc + 1, pos + 1, rep, caps, depth + 1)
            } else {
                None
            }
        }
        Op::Save(slot) => {
            let old = caps[slot as usize];
            caps[slot as usize] = pos as u32;
            let hit = explore(bt, pc + 1, pos, rep, caps, depth + 1);
            caps[slot as usize] = old;
            hit
        }
        Op::BackRef(n) => {
            let s = caps[(n as usize - 1) * 2];
            let e = caps[(n as usize - 1) * 2 + 1];
            if s == u32::MAX || e == u32::MAX || e < s {
                None
            } else {
                let s = s as usize;
                let e = e as usize;
                let nlen = e - s;
                if pos + nlen <= bt.text.len()
                    && eq_cap(&bt.text[s..e], &bt.text[pos..pos + nlen], bt.ignore_case)
                {
                    explore(bt, pc + 1, pos + nlen, rep, caps, depth + 1)
                } else {
                    None
                }
            }
        }
        Op::Run { kind, min, max } => {
            let mut best = None;
            if min == 0 {
                best = explore(bt, pc + 1, pos, rep, caps, depth + 1);
            }
            let mut k = 0u32;
            let mut p = pos;
            while k < max
                && p < bt.text.len()
                && run_hit(kind, &bt.re.classes, bt.text[p], bt.ignore_case)
            {
                p += 1;
                k += 1;
                if k >= min {
                    best = max_end(best, explore(bt, pc + 1, p, rep, caps, depth + 1));
                }
            }
            best
        }
        Op::SetRep(v) => explore(bt, pc + 1, pos, v, caps, depth + 1),
        Op::IncRep => explore(bt, pc + 1, pos, rep.saturating_add(1), caps, depth + 1),
        Op::RepSplit { min, max, exit_pc } => {
            if rep >= max {
                explore(bt, exit_pc, pos, rep, caps, depth + 1)
            } else if rep >= min {
                let a = explore(bt, exit_pc, pos, rep, caps, depth + 1);
                let b = explore(bt, pc + 1, pos, rep, caps, depth + 1);
                max_end(a, b)
            } else {
                explore(bt, pc + 1, pos, rep, caps, depth + 1)
            }
        }
    };
    bt.busy.remove(&key);
    bt.memo.insert(key, result.map(|n| n as u32));
    result
}

fn max_end(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn eq_cap(cap: &[u8], text: &[u8], ignore_case: bool) -> bool {
    if ignore_case {
        cap.eq_ignore_ascii_case(text)
    } else {
        cap == text
    }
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
    fn star_of_star_stays_fast() {
        let re = compile(b"(a*)*b", true).unwrap();
        let mut text = vec![b'a'; 40];
        text.push(b'!');
        assert!(!is_match(&re, &text, false));
        text[40] = b'b';
        assert!(is_match(&re, &text, false));
    }
}
