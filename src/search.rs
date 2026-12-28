use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};

use crate::cli::{BinaryMode, Cfg, Run};
use crate::output::{
    CtxOut, LineHead, write_count, write_filename, write_line, write_only_matches,
};
use crate::regex;

/// GNU `GOOD_READSIZE_MIN`. Each buffer is checked for a NUL on its own.
const GOOD_READ: usize = 96 * 1024;

pub(crate) struct SearchOut<'a> {
    pub(crate) prog: &'a str,
    pub(crate) stdout: &'a mut dyn Write,
    pub(crate) stderr: &'a mut dyn Write,
}

struct Scan<'a> {
    name: &'a str,
    show_name: bool,
    cfg: &'a Cfg,
    compiled: &'a [regex::Regex],
    lineno: u64,
    count: u64,
    file_matched: bool,
    line_off: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Continue,
    Done,
}

pub(crate) fn search_reader<R: Read>(
    name: &str,
    show_name: bool,
    reader: R,
    cfg: &Cfg,
    compiled: &[regex::Regex],
    out: &mut SearchOut<'_>,
    run: &mut Run,
) -> io::Result<()> {
    // `-a` never looks at NULs. Binary and `-I` share the 96 KiB reader so a
    // NUL in a later buffer can still see lines already printed.
    if cfg.binary == BinaryMode::Text {
        search_by_line(name, show_name, reader, cfg, compiled, out, run)
    } else {
        search_by_buffer(name, show_name, reader, cfg, compiled, out, run)
    }
}

fn search_by_line<R: Read>(
    name: &str,
    show_name: bool,
    reader: R,
    cfg: &Cfg,
    compiled: &[regex::Regex],
    out: &mut SearchOut<'_>,
    run: &mut Run,
) -> io::Result<()> {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    let mut scan = Scan {
        name,
        show_name,
        cfg,
        compiled,
        lineno: 0,
        count: 0,
        file_matched: false,
        line_off: 0,
    };
    let mut ctx = make_ctx(name, show_name, cfg);
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let raw_len = n as u64;
        if buf.last() == Some(&b'\n') {
            buf.pop();
        }
        if on_line(&mut scan, out, &mut ctx, run, &buf, raw_len)? == Step::Done {
            return Ok(());
        }
    }
    finish_scan(&scan, out)
}

fn search_by_buffer<R: Read>(
    name: &str,
    show_name: bool,
    mut reader: R,
    cfg: &Cfg,
    compiled: &[regex::Regex],
    out: &mut SearchOut<'_>,
    run: &mut Run,
) -> io::Result<()> {
    let matched_before = run.matched;
    let mut pending = Vec::new();
    let mut chunk = vec![0u8; GOOD_READ];
    let mut scan = Scan {
        name,
        show_name,
        cfg,
        compiled,
        lineno: 0,
        count: 0,
        file_matched: false,
        line_off: 0,
    };
    let mut ctx = make_ctx(name, show_name, cfg);
    // After the first NUL, GNU's `zap_nuls` turns each NUL into a newline
    // before matching, so `^a$` hits the byte before the NUL and `-c .`
    // counts the pieces. `-a` never reaches this reader.
    let mut zapping = false;
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        pending.extend_from_slice(&chunk[..n]);
        if !zapping && pending.contains(&0) {
            if cfg.binary == BinaryMode::WithoutMatch {
                return finish_without_match(cfg, name, show_name, out, run, matched_before);
            }
            zapping = true;
            if !reports_without_lines(cfg) {
                return scan_suppressed(&mut reader, &mut pending, cfg, compiled, out, run, name);
            }
        }
        if zapping {
            zap_nuls(&mut pending);
        }
        if emit_ready_lines(&mut pending, &mut scan, out, &mut ctx, run)? == Step::Done {
            return Ok(());
        }
    }
    if !pending.is_empty() {
        let raw_len = pending.len() as u64;
        if on_line(&mut scan, out, &mut ctx, run, &pending, raw_len)? == Step::Done {
            return Ok(());
        }
    }
    finish_scan(&scan, out)
}

fn make_ctx<'a>(name: &'a str, show_name: bool, cfg: &'a Cfg) -> Option<CtxOut<'a>> {
    if !(cfg.context
        && !cfg.count
        && !cfg.quiet
        && !cfg.files_with_matches
        && !cfg.files_without_match)
    {
        return None;
    }
    Some(CtxOut {
        name,
        show_name,
        cfg,
        ring: VecDeque::new(),
        pending_after: 0,
        emitted: false,
        last_lineno: 0,
    })
}

/// `-c`, `-q`, `-l`, and `-L` report matches and do not print the binary message.
fn reports_without_lines(cfg: &Cfg) -> bool {
    cfg.quiet || cfg.count || cfg.files_with_matches || cfg.files_without_match
}

fn zap_nuls(buf: &mut [u8]) {
    for b in buf {
        if *b == 0 {
            *b = b'\n';
        }
    }
}

fn binary_message(out: &mut SearchOut<'_>, name: &str) {
    let _ = writeln!(out.stderr, "{}: {name}: binary file matches", out.prog);
}

fn on_line(
    scan: &mut Scan<'_>,
    out: &mut SearchOut<'_>,
    ctx: &mut Option<CtxOut<'_>>,
    run: &mut Run,
    buf: &[u8],
    raw_len: u64,
) -> io::Result<Step> {
    let start = scan.line_off;
    scan.line_off += raw_len;
    scan.lineno += 1;
    let lineno = scan.lineno;
    let selected = line_selected(buf, scan.cfg, scan.compiled);
    if let Some(ctx) = ctx.as_mut() {
        if selected {
            run.matched = true;
        }
        ctx.observe(out.stdout, buf, lineno, start, selected, scan.compiled)?;
        return Ok(Step::Continue);
    }
    if !selected {
        return Ok(Step::Continue);
    }
    run.matched = true;
    scan.file_matched = true;
    scan.count += 1;
    if scan.cfg.quiet {
        return Ok(Step::Done);
    }
    if scan.cfg.files_with_matches {
        write_filename(out.stdout, scan.name, scan.cfg.null_names)?;
        return Ok(Step::Done);
    }
    if scan.cfg.files_without_match {
        return Ok(Step::Done);
    }
    if scan.cfg.count {
        return Ok(Step::Continue);
    }
    if scan.cfg.only_matching {
        // `-o -v` selects lines but prints nothing. Exit status still follows.
        if !scan.cfg.invert {
            write_only_matches(
                out.stdout,
                scan.cfg,
                scan.compiled,
                &LineHead {
                    name: scan.name,
                    show_name: scan.show_name,
                    lineno: scan.cfg.line_number.then_some(lineno),
                    byte_off: None,
                    selected: true,
                    null_names: scan.cfg.null_names,
                },
                start,
                buf,
            )?;
        }
    } else {
        write_line(
            out.stdout,
            &LineHead {
                name: scan.name,
                show_name: scan.show_name,
                lineno: scan.cfg.line_number.then_some(lineno),
                byte_off: scan.cfg.byte_offset.then_some(start),
                selected: true,
                null_names: scan.cfg.null_names,
            },
            buf,
        )?;
    }
    Ok(Step::Continue)
}

fn emit_ready_lines(
    pending: &mut Vec<u8>,
    scan: &mut Scan<'_>,
    out: &mut SearchOut<'_>,
    ctx: &mut Option<CtxOut<'_>>,
    run: &mut Run,
) -> io::Result<Step> {
    let mut start = 0;
    while let Some(rel) = pending[start..].iter().position(|&b| b == b'\n') {
        let nl = start + rel;
        let raw_len = (nl - start + 1) as u64;
        let step = on_line(scan, out, ctx, run, &pending[start..nl], raw_len)?;
        start = nl + 1;
        if step == Step::Done {
            return Ok(Step::Done);
        }
    }
    if start > 0 {
        pending.drain(..start);
    }
    Ok(Step::Continue)
}

fn finish_scan(scan: &Scan<'_>, out: &mut SearchOut<'_>) -> io::Result<()> {
    if scan.cfg.quiet {
        return Ok(());
    }
    if scan.cfg.files_without_match && !scan.file_matched {
        write_filename(out.stdout, scan.name, scan.cfg.null_names)?;
        return Ok(());
    }
    if scan.cfg.files_with_matches {
        return Ok(());
    }
    if scan.cfg.count {
        write_count(
            out.stdout,
            scan.name,
            scan.show_name,
            scan.cfg.null_names,
            scan.count,
        )?;
    }
    Ok(())
}

/// `-I` saw a NUL. Lines already printed stay. This file adds no match.
fn finish_without_match(
    cfg: &Cfg,
    name: &str,
    show_name: bool,
    out: &mut SearchOut<'_>,
    run: &mut Run,
    matched_before: bool,
) -> io::Result<()> {
    run.matched = matched_before;
    if cfg.quiet || cfg.files_with_matches {
        return Ok(());
    }
    if cfg.files_without_match {
        write_filename(out.stdout, name, cfg.null_names)?;
        return Ok(());
    }
    if cfg.count {
        write_count(out.stdout, name, show_name, cfg.null_names, 0)?;
    }
    Ok(())
}

/// A selected line in this buffer or after it prints the binary message once.
/// Nothing from the buffer is written to stdout.
fn scan_suppressed<R: Read>(
    reader: &mut R,
    pending: &mut Vec<u8>,
    cfg: &Cfg,
    compiled: &[regex::Regex],
    out: &mut SearchOut<'_>,
    run: &mut Run,
    name: &str,
) -> io::Result<()> {
    let mut chunk = vec![0u8; GOOD_READ];
    loop {
        zap_nuls(pending);
        let mut i = 0;
        while let Some(rel) = pending[i..].iter().position(|&b| b == b'\n') {
            let nl = i + rel;
            if line_selected(&pending[i..nl], cfg, compiled) {
                binary_message(out, name);
                run.matched = true;
                return Ok(());
            }
            i = nl + 1;
        }
        if i > 0 {
            pending.drain(..i);
        }
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            if !pending.is_empty() && line_selected(pending, cfg, compiled) {
                binary_message(out, name);
                run.matched = true;
            }
            return Ok(());
        }
        pending.extend_from_slice(&chunk[..n]);
    }
}

/// Non-empty matches in order. An empty match is skipped and the search
/// resumes one byte later, so `o*` prints `oo` and not the empty hit at column 0.
/// The next match is the leftmost-longest one that starts at or after `from`,
/// across every pattern. Anchors stay tied to the real buffer.
/// `-x` prints the line once. `-w` prints only matches that sit on word edges.
pub(crate) fn match_spans(
    line: &[u8],
    cfg: &Cfg,
    compiled: &[regex::Regex],
) -> Vec<(usize, usize)> {
    if cfg.whole_line {
        if !line.is_empty() && covers_line(line, cfg, compiled) {
            return vec![(0, line.len())];
        }
        return Vec::new();
    }
    if cfg.whole_word {
        let mut from = 0;
        let mut out = Vec::new();
        while from <= line.len() {
            let Some((start, end)) = next_word(line, from, cfg, compiled) else {
                break;
            };
            if end > start {
                out.push((start, end));
                from = end;
            } else {
                from = start + 1;
            }
        }
        return out;
    }
    let mut from = 0;
    let mut out = Vec::new();
    while from <= line.len() {
        let Some((start, end)) = next_span(line, from, cfg, compiled) else {
            break;
        };
        if start < from {
            from += 1;
            continue;
        }
        if end > start {
            out.push((start, end));
            from = end;
        } else {
            from = start + 1;
        }
    }
    out
}

fn next_span(
    line: &[u8],
    from: usize,
    cfg: &Cfg,
    compiled: &[regex::Regex],
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    if cfg.fixed {
        for pat in &cfg.patterns {
            if let Some(span) = literal_from(line, pat.text.as_bytes(), cfg.ignore_case, from) {
                best = prefer_span(best, span);
            }
        }
    } else {
        for re in compiled {
            if let Some(span) = regex::leftmost_longest_from(re, line, cfg.ignore_case, from) {
                best = prefer_span(best, span);
            }
        }
    }
    best
}

fn prefer_span(best: Option<(usize, usize)>, span: (usize, usize)) -> Option<(usize, usize)> {
    match best {
        Some((start, end)) if start < span.0 || (start == span.0 && end >= span.1) => best,
        _ => Some(span),
    }
}

fn literal_from(
    hay: &[u8],
    pat: &[u8],
    ignore_case: bool,
    min_start: usize,
) -> Option<(usize, usize)> {
    if min_start > hay.len() {
        return None;
    }
    if pat.is_empty() {
        return Some((min_start, min_start));
    }
    let rest = &hay[min_start..];
    if pat.len() > rest.len() {
        return None;
    }
    for i in 0..=rest.len() - pat.len() {
        let window = &rest[i..i + pat.len()];
        let ok = if ignore_case {
            window.eq_ignore_ascii_case(pat)
        } else {
            window == pat
        };
        if ok {
            let start = min_start + i;
            return Some((start, start + pat.len()));
        }
    }
    None
}

fn line_selected(line: &[u8], cfg: &Cfg, compiled: &[regex::Regex]) -> bool {
    let hit = if cfg.whole_line {
        covers_line(line, cfg, compiled)
    } else if cfg.whole_word {
        next_word(line, 0, cfg, compiled).is_some()
    } else if cfg.fixed {
        cfg.patterns
            .iter()
            .any(|pat| literal_contains(line, pat.text.as_bytes(), cfg.ignore_case))
    } else {
        compiled
            .iter()
            .any(|re| regex::is_match(re, line, cfg.ignore_case))
    };
    if cfg.invert { !hit } else { hit }
}

/// `-x`: some pattern's leftmost-longest match is the entire line.
fn covers_line(line: &[u8], cfg: &Cfg, compiled: &[regex::Regex]) -> bool {
    if cfg.fixed {
        return cfg
            .patterns
            .iter()
            .any(|pat| literal_eq(line, pat.text.as_bytes(), cfg.ignore_case));
    }
    compiled
        .iter()
        .any(|re| regex::leftmost_longest(re, line, cfg.ignore_case) == Some((0, line.len())))
}

fn literal_eq(hay: &[u8], pat: &[u8], ignore_case: bool) -> bool {
    if ignore_case {
        hay.eq_ignore_ascii_case(pat)
    } else {
        hay == pat
    }
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// A match is a word when neither neighbor is a word byte. The line edges count.
fn word_bounded(line: &[u8], start: usize, end: usize) -> bool {
    let prev_ok = start == 0 || !is_word_byte(line[start - 1]);
    let next_ok = end >= line.len() || !is_word_byte(line[end]);
    prev_ok && next_ok
}

/// Longest match that starts at `start` and ends strictly before `prev_end`.
/// Empty hits do not count: GNU only shortens to a non-empty match.
fn shorter_exact(
    line: &[u8],
    re: &regex::Regex,
    ignore_case: bool,
    start: usize,
    prev_end: usize,
) -> Option<usize> {
    if prev_end == 0 || start >= prev_end {
        return None;
    }
    let limit = prev_end - 1;
    let (s, end) = regex::leftmost_longest_from(re, &line[..limit], ignore_case, start)?;
    if s != start || end <= start {
        return None;
    }
    Some(end)
}

/// Longest word-bounded match that starts at `start`, beginning from the
/// leftmost-longest hit and trying a shorter end before giving up.
fn tighten_word(
    line: &[u8],
    re: &regex::Regex,
    ignore_case: bool,
    start: usize,
    mut end: usize,
) -> Option<(usize, usize)> {
    loop {
        if word_bounded(line, start, end) {
            return Some((start, end));
        }
        let new_end = shorter_exact(line, re, ignore_case, start, end)?;
        if new_end >= end {
            return None;
        }
        end = new_end;
    }
}

fn literal_at(hay: &[u8], pat: &[u8], ignore_case: bool, start: usize) -> Option<(usize, usize)> {
    if start > hay.len() {
        return None;
    }
    if pat.is_empty() {
        return Some((start, start));
    }
    let end = start + pat.len();
    if end > hay.len() {
        return None;
    }
    if literal_eq(&hay[start..end], pat, ignore_case) {
        Some((start, end))
    } else {
        None
    }
}

/// Next `-w` match at or after `from`, including an empty one.
/// Across patterns, the leftmost start wins and then the longest end.
fn next_word(
    line: &[u8],
    from: usize,
    cfg: &Cfg,
    compiled: &[regex::Regex],
) -> Option<(usize, usize)> {
    if cfg.fixed {
        next_fixed_word(line, from, cfg)
    } else {
        next_regex_word(line, from, cfg.ignore_case, compiled)
    }
}

fn next_fixed_word(line: &[u8], from: usize, cfg: &Cfg) -> Option<(usize, usize)> {
    let mut pos = from;
    while pos <= line.len() {
        let mut best: Option<(usize, usize)> = None;
        let mut matched_here = false;
        for pat in &cfg.patterns {
            let Some((start, end)) = literal_at(line, pat.text.as_bytes(), cfg.ignore_case, pos)
            else {
                continue;
            };
            matched_here = true;
            if word_bounded(line, start, end) {
                best = prefer_span(best, (start, end));
            }
        }
        if best.is_some() {
            return best;
        }
        if matched_here {
            pos += 1;
            continue;
        }
        let mut later: Option<usize> = None;
        for pat in &cfg.patterns {
            if let Some((start, _)) = literal_from(line, pat.text.as_bytes(), cfg.ignore_case, pos)
                && (later.is_none() || start < later.unwrap())
            {
                later = Some(start);
            }
        }
        match later {
            Some(start) if start > pos => pos = start,
            _ => break,
        }
    }
    None
}

fn next_regex_word(
    line: &[u8],
    from: usize,
    ignore_case: bool,
    compiled: &[regex::Regex],
) -> Option<(usize, usize)> {
    let mut pos = from;
    while pos <= line.len() {
        let mut best: Option<(usize, usize)> = None;
        let mut matched_here = false;
        let mut later: Option<usize> = None;
        for re in compiled {
            let Some((start, end)) = regex::leftmost_longest_from(re, line, ignore_case, pos)
            else {
                continue;
            };
            if start == pos {
                matched_here = true;
                if let Some(span) = tighten_word(line, re, ignore_case, start, end) {
                    best = prefer_span(best, span);
                }
            } else if later.is_none() || start < later.unwrap() {
                later = Some(start);
            }
        }
        if best.is_some() {
            return best;
        }
        if matched_here {
            pos += 1;
        } else if let Some(start) = later {
            pos = start;
        } else {
            break;
        }
    }
    None
}

fn literal_contains(hay: &[u8], pat: &[u8], ignore_case: bool) -> bool {
    if pat.is_empty() {
        return true;
    }
    if pat.len() > hay.len() {
        return false;
    }
    hay.windows(pat.len()).any(|window| {
        if ignore_case {
            window.eq_ignore_ascii_case(pat)
        } else {
            window == pat
        }
    })
}

/// Wave 1 hook. `-m` is still an unrecognized option and does not take a value.
pub(crate) fn parse_max_count_short(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, "-m", stderr))
}

/// Wave 1 hook. `--max-count` is still an unrecognized option.
pub(crate) fn parse_max_count_long(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, arg, stderr))
}
