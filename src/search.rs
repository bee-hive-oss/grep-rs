use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;

use crate::chars::step;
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
    name: &'a OsStr,
    show_name: bool,
    cfg: &'a Cfg,
    compiled: &'a [regex::Regex],
    lineno: u64,
    count: u64,
    file_matched: bool,
    line_off: u64,
    /// Byte offset just after the last selected line, when `-m` is set.
    /// Trailing context is printed from the buffer and is not included.
    after_selected: Option<u64>,
    /// A line was left out because it is not text in this locale.
    garbled: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Continue,
    Done,
}

pub(crate) fn search_reader<R: Read>(
    name: &OsStr,
    show_name: bool,
    reader: R,
    cfg: &Cfg,
    compiled: &[regex::Regex],
    out: &mut SearchOut<'_>,
    run: &mut Run,
) -> io::Result<()> {
    // `-a` never looks at NULs. `-z` uses NUL as the record end, so those
    // bytes are not a binary marker. Binary and `-I` share the 96 KiB reader
    // so a NUL in a later buffer can still see lines already printed.
    // `-m0` selects nothing and does not read the file. `-L` still prints the name.
    crate::output::sync_null_data(cfg.null_data);
    if cfg.max_count == Some(0) {
        return finish_unread(name, show_name, cfg, out);
    }
    if cfg.null_data || cfg.binary == BinaryMode::Text {
        search_by_line(name, show_name, reader, cfg, compiled, out, run)
    } else {
        search_by_buffer(name, show_name, reader, cfg, compiled, out, run)
    }
}

/// Ends a file of which nothing was read: `-c` counts 0 and `-L` lists it.
pub(crate) fn finish_unread(
    name: &OsStr,
    show_name: bool,
    cfg: &Cfg,
    out: &mut SearchOut<'_>,
) -> io::Result<()> {
    let scan = Scan {
        name,
        show_name,
        cfg,
        compiled: &[],
        lineno: 0,
        count: 0,
        file_matched: false,
        line_off: 0,
        after_selected: None,
        garbled: false,
    };
    finish_scan(&scan, out)
}

/// A read error ends the file, but `-c` and `-L` still report what was seen.
fn finish_failed(scan: &Scan<'_>, out: &mut SearchOut<'_>, err: io::Error) -> io::Result<()> {
    finish_scan(scan, out)?;
    Err(err)
}

fn search_by_line<R: Read>(
    name: &OsStr,
    show_name: bool,
    reader: R,
    cfg: &Cfg,
    compiled: &[regex::Regex],
    out: &mut SearchOut<'_>,
    run: &mut Run,
) -> io::Result<()> {
    let delim = if cfg.null_data { b'\0' } else { b'\n' };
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
        after_selected: None,
        garbled: false,
    };
    let mut ctx = make_ctx(name, show_name, cfg, run.group_open);
    let mut pulled = 0u64;
    loop {
        buf.clear();
        let n = match reader.read_until(delim, &mut buf) {
            Ok(n) => n,
            Err(err) => return finish_failed(&scan, out, err),
        };
        if n == 0 {
            break;
        }
        pulled += n as u64;
        let raw_len = n as u64;
        if buf.last() == Some(&delim) {
            buf.pop();
        }
        if on_line(&mut scan, out, &mut ctx, run, &buf, raw_len)? == Step::Done {
            break;
        }
    }
    let read_total = pulled + reader.buffer().len() as u64;
    settle_stdin(name, cfg, &scan, read_total, &mut reader);
    finish_scan(&scan, out)
}

fn search_by_buffer<R: Read>(
    name: &OsStr,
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
        after_selected: None,
        garbled: false,
    };
    let mut ctx = make_ctx(name, show_name, cfg, run.group_open);
    let mut read_total = 0u64;
    // After the first NUL, GNU's `zap_nuls` turns each NUL into a newline
    // before matching, so `^a$` hits the byte before the NUL and `-c .`
    // counts the pieces. `-a` never reaches this reader.
    let mut zapping = false;
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(n) => n,
            Err(err) => return finish_failed(&scan, out, err),
        };
        if n == 0 {
            break;
        }
        read_total += n as u64;
        // What is still pending holds no newline and no NUL. Looking at it
        // again for every read would take minutes on one huge line.
        let old = pending.len();
        pending.extend_from_slice(&chunk[..n]);
        if !zapping && pending[old..].contains(&0) {
            if cfg.binary == BinaryMode::WithoutMatch {
                return finish_without_match(cfg, name, show_name, out, run, matched_before);
            }
            zapping = true;
            if !reports_without_lines(cfg) {
                return scan_suppressed(&mut reader, &mut pending, read_total, &mut scan, out, run);
            }
        }
        if zapping {
            zap_nuls(&mut pending[old..]);
        }
        if emit_ready_lines(&mut pending, old, &mut scan, out, &mut ctx, run)? == Step::Done {
            settle_stdin(name, cfg, &scan, read_total, &mut reader);
            return finish_scan(&scan, out);
        }
    }
    if !pending.is_empty() {
        let raw_len = pending.len() as u64;
        on_line(&mut scan, out, &mut ctx, run, &pending, raw_len)?;
    }
    settle_stdin(name, cfg, &scan, read_total, &mut reader);
    finish_scan(&scan, out)
}

fn make_ctx<'a>(
    name: &'a OsStr,
    show_name: bool,
    cfg: &'a Cfg,
    group_open: bool,
) -> Option<CtxOut<'a>> {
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
        group_open,
        last_lineno: None,
        last_selected: None,
        garbled: false,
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

fn binary_message(out: &mut SearchOut<'_>, name: &OsStr) {
    let _ = write!(out.stderr, "{}: ", out.prog);
    let _ = out.stderr.write_all(name.as_bytes());
    let _ = writeln!(out.stderr, ": binary file matches");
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
    let limit = scan.cfg.max_count;
    let budget_left = limit.is_none_or(|n| scan.count < n);
    let trailing = ctx.as_ref().is_some_and(|c| c.pending_after > 0);
    // Past `-m NUM`, only a still-open `-A` window may print, and those lines
    // are context rather than more selected lines.
    if limit.is_some() && !budget_left && !trailing {
        return Ok(Step::Done);
    }
    if let Some(ctx) = ctx.as_mut() {
        let show_selected = selected && budget_left;
        if show_selected {
            run.matched = true;
            run.group_open = true;
            if limit.is_some() {
                scan.count += 1;
                scan.after_selected = Some(scan.line_off);
            }
        }
        ctx.observe(out.stdout, buf, lineno, start, show_selected, scan.compiled)?;
        scan.garbled |= ctx.garbled;
        if limit.is_some_and(|n| scan.count >= n) && ctx.pending_after == 0 {
            return Ok(Step::Done);
        }
        return Ok(Step::Continue);
    }
    if !selected {
        return Ok(Step::Continue);
    }
    run.matched = true;
    scan.file_matched = true;
    scan.count += 1;
    if limit.is_some() {
        scan.after_selected = Some(scan.line_off);
    }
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
        if limit.is_some_and(|n| scan.count >= n) {
            return Ok(Step::Done);
        }
        return Ok(Step::Continue);
    }
    if scan.cfg.only_matching {
        // `-o -v` selects lines but prints nothing. Exit status still follows.
        if !scan.cfg.invert {
            scan.garbled |= write_only_matches(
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
    } else if is_garbled(scan.cfg, buf) {
        scan.garbled = true;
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
    if limit.is_some_and(|n| scan.count >= n) {
        return Ok(Step::Done);
    }
    Ok(Step::Continue)
}

/// Handles every complete line. The first `old` bytes hold no newline.
fn emit_ready_lines(
    pending: &mut Vec<u8>,
    old: usize,
    scan: &mut Scan<'_>,
    out: &mut SearchOut<'_>,
    ctx: &mut Option<CtxOut<'_>>,
    run: &mut Run,
) -> io::Result<Step> {
    let mut start = 0;
    let mut from = old;
    while let Some(rel) = pending[from..].iter().position(|&b| b == b'\n') {
        let nl = from + rel;
        let raw_len = (nl - start + 1) as u64;
        let step = on_line(scan, out, ctx, run, &pending[start..nl], raw_len)?;
        start = nl + 1;
        from = start;
        if step == Step::Done {
            return Ok(Step::Done);
        }
    }
    if start > 0 {
        pending.drain(..start);
    }
    Ok(Step::Continue)
}

/// Whether `text` must not be printed: in a UTF-8 locale a file with other
/// bytes counts as binary, but only the lines that hold them are left out.
pub(crate) fn is_garbled(cfg: &Cfg, text: &[u8]) -> bool {
    cfg.utf8 && cfg.binary != BinaryMode::Text && str::from_utf8(text).is_err()
}

fn finish_scan(scan: &Scan<'_>, out: &mut SearchOut<'_>) -> io::Result<()> {
    if scan.garbled && scan.cfg.binary == BinaryMode::Binary {
        binary_message(out, scan.name);
    }
    if scan.cfg.quiet {
        return Ok(());
    }
    // `-L` overrides `-c`, whether or not this file is listed.
    if scan.cfg.files_without_match {
        if !scan.file_matched {
            write_filename(out.stdout, scan.name, scan.cfg.null_names)?;
        }
        return Ok(());
    }
    if scan.cfg.files_with_matches {
        return Ok(());
    }
    if scan.cfg.count {
        // `-m0 -c` prints nothing, not `0`.
        if scan.cfg.max_count == Some(0) {
            return Ok(());
        }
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

/// Put stdin back where GNU leaves it after `-m` stops early.
///
/// Only stdin is rewound: the next process in `{ grep; cat; } < file` shares
/// that file offset. A named file has no later reader. A pipe cannot seek, so
/// the failed seek is ignored and the bytes already read stay consumed.
/// Trailing context is printed, then the offset returns to the end of the last
/// selected line, also when the file ends within that context. `-q` keeps the
/// read-ahead. `-l` and `-L` with `-m` read on to EOF. In-process tests do not
/// run as `grep`, so they do not touch fd 0.
fn settle_stdin<R: Read>(
    name: &OsStr,
    cfg: &Cfg,
    scan: &Scan<'_>,
    read_total: u64,
    reader: &mut R,
) {
    if name != "(standard input)" {
        return;
    }
    let Some(limit) = cfg.max_count else {
        return;
    };
    if cfg.quiet {
        return;
    }
    if cfg.files_with_matches || cfg.files_without_match {
        drain_reader(reader);
        return;
    }
    if scan.count < limit {
        return;
    }
    let Some(end) = scan.after_selected else {
        return;
    };
    if read_total > end {
        rewind_stdin(read_total - end);
    }
}

fn drain_reader<R: Read>(reader: &mut R) {
    let mut buf = [0u8; 8 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn rewind_stdin(overread: u64) {
    let Ok(back) = i64::try_from(overread) else {
        return;
    };
    let Some(argv0) = std::env::args_os().next() else {
        return;
    };
    if std::path::Path::new(&argv0)
        .file_name()
        .and_then(|s| s.to_str())
        != Some("grep")
    {
        return;
    }
    use std::io::{Seek, SeekFrom};
    use std::os::fd::AsFd;
    let stdin = io::stdin();
    let Ok(owned) = stdin.as_fd().try_clone_to_owned() else {
        return;
    };
    let mut file = std::fs::File::from(owned);
    let _ = file.seek(SeekFrom::Current(-back));
}

/// `-I` saw a NUL. Lines already printed stay. This file adds no match.
fn finish_without_match(
    cfg: &Cfg,
    name: &OsStr,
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
/// Nothing from the buffer is written to stdout. `read_total` counts the bytes so far.
fn scan_suppressed<R: Read>(
    reader: &mut R,
    pending: &mut Vec<u8>,
    mut read_total: u64,
    scan: &mut Scan<'_>,
    out: &mut SearchOut<'_>,
    run: &mut Run,
) -> io::Result<()> {
    let mut chunk = vec![0u8; GOOD_READ];
    let mut reported = false;
    // As in `search_by_buffer`, only the bytes of the last read are new.
    let mut old = 0;
    loop {
        zap_nuls(&mut pending[old..]);
        let mut i = 0;
        let mut from = old;
        while let Some(rel) = pending[from..].iter().position(|&b| b == b'\n') {
            let nl = from + rel;
            scan.line_off += (nl - i + 1) as u64;
            if line_selected(&pending[i..nl], scan.cfg, scan.compiled) {
                if !reported {
                    binary_message(out, scan.name);
                }
                reported = true;
                run.matched = true;
                run.group_open = true;
                // Only `-m` needs to go on: it stops after a line that counts.
                let Some(limit) = scan.cfg.max_count else {
                    return Ok(());
                };
                scan.count += 1;
                scan.after_selected = Some(scan.line_off);
                if scan.count >= limit {
                    settle_stdin(scan.name, scan.cfg, scan, read_total, reader);
                    return Ok(());
                }
            }
            i = nl + 1;
            from = i;
        }
        if i > 0 {
            pending.drain(..i);
        }
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            if !pending.is_empty()
                && line_selected(pending, scan.cfg, scan.compiled)
                && !reported
            {
                binary_message(out, scan.name);
                run.matched = true;
                run.group_open = true;
            } else if scan.garbled && !reported {
                binary_message(out, scan.name);
            }
            return Ok(());
        }
        read_total += n as u64;
        old = pending.len();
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
    let mut hits = Hits::new(line, cfg, compiled);
    if cfg.whole_word {
        let mut from = 0;
        let mut out = Vec::new();
        while from <= line.len() {
            let Some((start, end)) = hits.next_word(from) else {
                break;
            };
            if end > start {
                out.push((start, end));
                from = end;
            } else {
                from = step(line, start, cfg.utf8);
            }
        }
        return out;
    }
    let mut from = 0;
    let mut out = Vec::new();
    while from <= line.len() {
        let Some((start, end)) = hits.next_span(from) else {
            break;
        };
        if start < from {
            from = step(line, from, cfg.utf8);
            continue;
        }
        if end > start {
            out.push((start, end));
            from = end;
        } else {
            from = step(line, start, cfg.utf8);
        }
    }
    out
}

/// The next match of each pattern, for a search that only moves forward.
/// A pattern is searched for again once the search has passed its match, not
/// after every match of the others: that would read a long line over and over.
struct Hits<'a> {
    line: &'a [u8],
    cfg: &'a Cfg,
    compiled: &'a [regex::Regex],
    next: Vec<Option<(usize, usize)>>,
}

impl<'a> Hits<'a> {
    fn new(line: &'a [u8], cfg: &'a Cfg, compiled: &'a [regex::Regex]) -> Self {
        let patterns = if cfg.fixed {
            cfg.patterns.len()
        } else {
            compiled.len()
        };
        let mut hits = Hits {
            line,
            cfg,
            compiled,
            next: Vec::new(),
        };
        hits.next = (0..patterns).map(|idx| hits.find(idx, 0)).collect();
        hits
    }

    fn find(&self, idx: usize, from: usize) -> Option<(usize, usize)> {
        let ignore_case = self.cfg.ignore_case;
        if self.cfg.fixed {
            literal_from(self.line, &self.cfg.patterns[idx].text, ignore_case, from)
        } else {
            regex::leftmost_longest_from(&self.compiled[idx], self.line, ignore_case, from)
        }
    }

    fn move_to(&mut self, from: usize) {
        for idx in 0..self.next.len() {
            if self.next[idx].is_some_and(|(start, _)| start < from) {
                self.next[idx] = self.find(idx, from);
            }
        }
    }

    fn next_span(&mut self, from: usize) -> Option<(usize, usize)> {
        self.move_to(from);
        self.next.iter().flatten().copied().fold(None, prefer_span)
    }

    /// Next `-w` match at or after `from`, including an empty one.
    /// Across patterns, the leftmost start wins and then the longest end.
    fn next_word(&mut self, from: usize) -> Option<(usize, usize)> {
        let mut pos = from;
        while pos <= self.line.len() {
            self.move_to(pos);
            let start = self.next.iter().flatten().map(|&(start, _)| start).min()?;
            let mut best = None;
            for idx in 0..self.next.len() {
                let Some((_, end)) = self.next[idx].filter(|hit| hit.0 == start) else {
                    continue;
                };
                let word = if self.cfg.fixed {
                    word_bounded(self.line, start, end).then_some((start, end))
                } else {
                    let re = &self.compiled[idx];
                    tighten_word(self.line, re, self.cfg.ignore_case, start, end)
                };
                if let Some(span) = word {
                    best = prefer_span(best, span);
                }
            }
            if best.is_some() {
                return best;
            }
            pos = step(self.line, start, self.cfg.utf8);
        }
        None
    }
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
        Hits::new(line, cfg, compiled).next_word(0).is_some()
    } else if cfg.fixed {
        cfg.patterns
            .iter()
            .any(|pat| literal_contains(line, &pat.text, cfg.ignore_case))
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
            .any(|pat| literal_eq(line, &pat.text, cfg.ignore_case));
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
/// It may be empty: `-w ' *'` selects ` a` through the empty match at column 0.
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
    let (s, end) = regex::leftmost_longest_within(re, line, ignore_case, start, prev_end - 1)?;
    (s == start).then_some(end)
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
        if re.word_bounded(line, start, end) {
            return Some((start, end));
        }
        let new_end = shorter_exact(line, re, ignore_case, start, end)?;
        if new_end >= end {
            return None;
        }
        end = new_end;
    }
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

fn attached_after(arg: &str, flag: char) -> &str {
    match arg.find(flag) {
        Some(i) => &arg[i + flag.len_utf8()..],
        None => "",
    }
}

/// `Ok(None)` means no limit: a negative value.
fn parse_max_count(raw: &str) -> Result<Option<u64>, ()> {
    let (negative, n) = crate::cli::decimal(raw).ok_or(())?;
    Ok((!negative || n == 0).then_some(n))
}

fn set_max_count(
    ps: &mut crate::cli::Parse<'_>,
    raw: &str,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    match parse_max_count(raw) {
        Ok(limit) => {
            ps.cfg.max_count = limit;
            Ok(())
        }
        Err(()) => {
            let name = ps.name;
            let _ = writeln!(stderr, "{name}: invalid max count");
            Err(2)
        }
    }
}

pub(crate) fn parse_max_count_short(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let rest = attached_after(arg, 'm');
    let raw = if rest.is_empty() {
        crate::cli::need_val(None, ps, "m", stderr)?
    } else {
        rest.into()
    };
    set_max_count(ps, &raw.to_string_lossy(), stderr)
}

pub(crate) fn parse_max_count_long(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    inline: Option<&str>,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let raw = if let Some(v) = inline {
        v.into()
    } else if ps.i + 1 >= ps.args.len() {
        let name = ps.name;
        let _ = writeln!(stderr, "{name}: option '--max-count' requires an argument");
        let _ = crate::cli::usage(ps.name, stderr);
        return Err(2);
    } else {
        ps.i += 1;
        ps.args[ps.i].clone()
    };
    set_max_count(ps, &raw.to_string_lossy(), stderr)
}

fn enable_null_data(ps: &mut crate::cli::Parse<'_>) {
    ps.cfg.null_data = true;
    crate::output::sync_null_data(true);
}

/// `-z` inside a cluster. The cluster continues (`-za` is `-z -a`).
pub(crate) fn parse_null_data_short(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    _inline: Option<&str>,
    _stderr: &mut dyn Write,
) -> Result<(), i32> {
    enable_null_data(ps);
    Ok(())
}

/// `--null-data`. An attached value is an error, same as other flags.
pub(crate) fn parse_null_data_long(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    inline: Option<&str>,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    if inline.is_some() {
        let name = ps.name;
        let _ = writeln!(
            stderr,
            "{name}: option '--null-data' doesn't allow an argument"
        );
        let _ = crate::cli::usage(ps.name, stderr);
        return Err(2);
    }
    enable_null_data(ps);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    fn run(args: &[&str], stdin: &[u8]) -> (i32, Vec<u8>, Vec<u8>) {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let mut input = Cursor::new(stdin);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = crate::cli::drive(&owned, &mut input, &mut out, &mut err);
        (code, out, err)
    }

    fn assert_out(args: &[&str], stdin: &[u8], code: i32, expect: &[u8]) {
        let (got, out, err) = run(args, stdin);
        assert_eq!(got, code, "{args:?} out={out:?} err={err:?}");
        assert!(err.is_empty(), "{args:?} {err:?}");
        assert_eq!(out, expect, "{args:?}");
    }

    const LINES: &[u8] = b"a\nb\na\nc\na\n";

    #[test]
    fn max_count_stops_after_n_selected_lines() {
        let (code, out, err) = run(&["grep", "-m2", "a"], LINES);
        assert_eq!(code, 0);
        assert_eq!(out, b"a\na\n");
        assert!(err.is_empty());
    }

    #[test]
    fn max_count_zero_prints_nothing_and_exits_1() {
        let (code, out, err) = run(&["grep", "-m0", "a"], LINES);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.is_empty());

        let (code, out, err) = run(&["grep", "-m0", "-c", "a"], LINES);
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{out:?}");
        assert!(err.is_empty());

        let (code, out, err) = run(&["grep", "-m0", "-l", "a"], LINES);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.is_empty());

        let (code, out, err) = run(&["grep", "-m0", "-L", "a"], LINES);
        assert_eq!(code, 1);
        assert_eq!(out, b"(standard input)\n");
        assert!(err.is_empty());
    }

    #[test]
    fn max_count_limits_count_output() {
        let (code, out, err) = run(&["grep", "-m1", "-c", "a"], LINES);
        assert_eq!(code, 0);
        assert_eq!(out, b"1\n");
        assert!(err.is_empty());
        let (code, out, err) = run(&["grep", "-m2", "-c", "a"], LINES);
        assert_eq!(code, 0);
        assert_eq!(out, b"2\n");
        assert!(err.is_empty());
    }

    #[test]
    fn max_count_is_per_file() {
        let dir = std::env::temp_dir().join(format!(
            "grep-rs-max-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("f");
        let sub = dir.join("d");
        std::fs::create_dir_all(&sub).unwrap();
        let f1 = sub.join("f1");
        std::fs::write(&f, b"a\nb\na\n").unwrap();
        std::fs::write(&f1, b"a\nx\n").unwrap();
        let fs_ = f.display().to_string();
        let f1s = f1.display().to_string();
        let (code, out, err) = run(&["grep", "-m1", "a", &fs_, &f1s], b"");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{fs_}:a\n{f1s}:a\n").into_bytes());
    }

    #[test]
    fn max_count_keeps_trailing_context() {
        let (code, out, err) = run(&["grep", "-m1", "-A1", "a"], LINES);
        assert_eq!(code, 0);
        assert_eq!(out, b"a\nb\n");
        assert!(err.is_empty());
    }

    #[test]
    fn max_count_negative_means_no_limit() {
        let (code, out, err) = run(&["grep", "-m", "-1", "a"], LINES);
        assert_eq!(code, 0);
        assert_eq!(out, b"a\na\na\n");
        assert!(err.is_empty());
    }

    #[test]
    fn max_count_invalid_value_errors() {
        for args in [vec!["grep", "-m", "x"], vec!["grep", "-m", "1x"]] {
            let (code, out, err) = run(&args, LINES);
            assert_eq!(code, 2, "{args:?}");
            assert!(out.is_empty(), "{args:?}");
            assert_eq!(err, b"grep: invalid max count\n", "{args:?}");
        }
    }

    #[test]
    fn max_count_missing_argument_errors() {
        let (code, out, err) = run(&["grep", "-m"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"grep: option requires an argument -- 'm'\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
        );
        let (code, out, err) = run(&["grep", "--max-count"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"grep: option '--max-count' requires an argument\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
        );
    }

    /// Hands out one byte per read, like a slow pipe.
    struct Drip<'a>(&'a [u8]);

    impl std::io::Read for Drip<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.len().min(1);
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    #[test]
    fn lines_and_nuls_spread_over_many_reads() {
        let drip = |args: &[&str], stdin: &[u8]| {
            let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = crate::cli::drive(&args, &mut Drip(stdin), &mut out, &mut err);
            (code, out, !err.is_empty())
        };
        let hit = |code, out: &[u8], message| (code, out.to_vec(), message);
        assert_eq!(drip(&["grep", "-n", "b"], b"ab\ncd\n\nxb"), hit(0, b"1:ab\n4:xb\n", false));
        assert_eq!(drip(&["grep", "b"], b"ab\nc\0b\n"), hit(0, b"ab\n", true));
        assert_eq!(drip(&["grep", "-c", "b"], b"ab\nb\0b\0\n"), hit(0, b"3\n", false));
        assert_eq!(drip(&["grep", "^b$"], b"a\0xx\0b\0"), hit(0, b"", true));
        assert_eq!(drip(&["grep", "axx"], b"a\0xx\n"), hit(1, b"", false));
    }

    #[test]
    fn word_match_may_shorten_to_empty() {
        let (code, out, _) = run(&["grep", "-w", " *"], b" a\nb\n");
        assert_eq!((code, out.as_slice()), (0, b" a\n".as_slice()));
        let (code, out, _) = run(&["grep", "-w", "[^b]*"], b".b\nab\n");
        assert_eq!((code, out.as_slice()), (0, b".b\n".as_slice()));
        // The end of the shorter match is not the end of the line.
        for (pattern, line) in [("aa-|aa$|aa-b", "aa-bc\n"), (",|$", "a ,b\n"), ("( |$)+", " x\n")] {
            assert_eq!(run(&["grep", "-wE", pattern], line.as_bytes()).0, 1, "{pattern}");
        }
        let (code, out, _) = run(&["grep", "-ow", " *"], b" a\n");
        assert_eq!((code, out.as_slice()), (0, b"".as_slice()));
    }

    #[test]
    fn files_without_match_overrides_count() {
        for args in [["grep", "-L", "-c", "a"], ["grep", "-c", "-L", "a"]] {
            let (code, out, _) = run(&args, LINES);
            assert_eq!((code, out.as_slice()), (0, b"".as_slice()));
        }
        let (code, out, _) = run(&["grep", "-cL", "z"], LINES);
        assert_eq!((code, out.as_slice()), (1, b"(standard input)\n".as_slice()));
    }

    #[test]
    fn inverted_only_matching_prints_matches_of_context_lines() {
        // The selected lines have no match, their neighbours do.
        let (code, out, _) = run(&["grep", "-nb", "-v", "-o", "-C1", "a"], LINES);
        assert_eq!(code, 0);
        assert_eq!(out, b"1-0-a\n3-4-a\n5-8-a\n");
        let (code, out, _) = run(&["grep", "-v", "-o", "a"], LINES);
        assert_eq!((code, out.as_slice()), (0, b"".as_slice()));
    }

    #[test]
    fn max_count_last_option_wins() {
        let (code, out, err) = run(&["grep", "-m1", "--max-count=2", "a"], LINES);
        assert_eq!(code, 0);
        assert_eq!(out, b"a\na\n");
        assert!(err.is_empty());
    }

    #[test]
    fn a_rare_pattern_does_not_slow_down_the_others() {
        let line = b"ab ".repeat(30_000);
        for option in ["-oE", "-oF", "-owE", "-owF"] {
            let begin = std::time::Instant::now();
            let (code, out, _) = run(&["grep", option, "-ez", "-eab"], &line);
            assert_eq!((code, out.len()), (0, 90_000), "{option}");
            assert!(begin.elapsed().as_secs() < 10, "{option}");
        }
        // Several patterns: the leftmost match first, then the longest one.
        let args = ["grep", "-on", "-ebc", "-ea", "-eabc", "-ec"];
        let (_, out, _) = run(&args, b"abcabxbcc\n");
        assert_eq!(out, b"1:abc\n1:a\n1:bc\n1:c\n");
        let args = ["grep", "-ow", "-eab", "-eabc", "-eb", "-e "];
        let (_, out, _) = run(&args, b"abc ab b\n");
        assert_eq!(out, b"abc\nab\nb\n");
    }

    const RECORDS: &[u8] = b"a\0b\nc\0d";

    #[test]
    fn null_data_splits_records_on_nul() {
        assert_out(&["grep", "-z", "a"], RECORDS, 0, b"a\0");
        assert_out(&["grep", "-z", "b"], RECORDS, 0, b"b\nc\0");

        // A newline inside the record stays. The number and offset name the record.
        assert_out(&["grep", "-z", "-n", "c"], RECORDS, 0, b"2:b\nc\0");
        assert_out(&["grep", "-z", "-b", "c"], RECORDS, 0, b"2:b\nc\0");
        assert_out(&["grep", "-z", "-n", "-b", "c"], RECORDS, 0, b"2:2:b\nc\0");
        assert_out(&["grep", "-z", "-o", "c"], RECORDS, 0, b"c\0");
        assert_out(&["grep", "-z", "-b", "-o", "c"], RECORDS, 0, b"4:c\0");

        // The count itself still ends in a newline. Every record matches `.`.
        assert_out(&["grep", "-z", "-c", "."], RECORDS, 0, b"3\n");
        assert_out(&["grep", "-z", "."], RECORDS, 0, b"a\0b\nc\0d\0");

        // No trailing NUL on the last record: still printed, and ended by NUL.
        assert_out(&["grep", "-z", "d"], RECORDS, 0, b"d\0");
        assert_out(&["grep", "-z", "-v", "a"], RECORDS, 0, b"b\nc\0d\0");

        // `-x` is the whole record. `b\nc` is not `b`.
        assert_out(&["grep", "-z", "-x", "b"], RECORDS, 1, b"");
        assert_out(&["grep", "-z", "-x", "b"], b"b\0b\n\0", 0, b"b\0");
        assert_out(&["grep", "-z", "-F", "b\nc"], RECORDS, 0, b"b\nc\0");
        assert_out(
            &["grep", "-z", "-w", "b"],
            b"ab\0b c\0(b)\0",
            0,
            b"b c\0(b)\0",
        );
        assert_out(&["grep", "-z", "-i", "b"], b"a\0B\0", 0, b"B\0");

        // An empty record is a line. `.` does not select it.
        assert_out(&["grep", "-z", "-n", "^$"], b"a\0\0b", 0, b"2:\0");
        assert_out(&["grep", "-z", "-n", "."], b"a\0\0b", 0, b"1:a\x003:b\0");

        // `-z` does not swallow the next flag in the cluster.
        assert_out(&["grep", "-zn", "c"], RECORDS, 0, b"2:b\nc\0");
        assert_out(&["grep", "-za", "a"], b"a\0b", 0, b"a\0");
        assert_out(&["grep", "--null-data", "b"], RECORDS, 0, b"b\nc\0");
        assert_out(&["grep", "--null-d", "a"], RECORDS, 0, b"a\0");

        // `-m` stops after NUM selected records and still prints that record's NUL.
        assert_out(&["grep", "-z", "-m1", "."], b"a\0b\0", 0, b"a\0");

        // Without `-z`, a newline is still the line end.
        assert_out(&["grep", "a"], b"a\nb\n", 0, b"a\n");
    }

    #[test]
    fn null_data_anchors_use_record_edges() {
        let input = b"a\nb\0";
        for pat in ["^c", "c$", "^b", "a$"] {
            let (code, out, err) = run(&["grep", "-z", pat], input);
            assert_eq!(code, 1, "{pat}");
            assert!(out.is_empty(), "{pat} {out:?}");
            assert!(err.is_empty(), "{pat} {err:?}");
        }
        for pat in ["^a", "b$"] {
            let (code, out, err) = run(&["grep", "-z", pat], input);
            assert_eq!(code, 0, "{pat}");
            assert_eq!(out, b"a\nb\0", "{pat}");
            assert!(err.is_empty(), "{pat} {err:?}");
        }
        // `.` may cross the embedded newline. `^` and `$` stay at the NUL.
        let (code, out, err) = run(&["grep", "-z", "a.b"], input);
        assert_eq!(code, 0);
        assert_eq!(out, b"a\nb\0");
        assert!(err.is_empty(), "{err:?}");
        assert_out(&["grep", "-z", "^[ab]*$"], input, 1, b"");
    }

    #[test]
    fn null_data_is_not_binary() {
        let data = b"a\0b\nfoo\n";
        let (code, out, err) = run(&["grep", "a"], data);
        assert_eq!(code, 0);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(err, b"grep: (standard input): binary file matches\n");

        let (code, out, err) = run(&["grep", "-z", "a"], data);
        assert_eq!(code, 0);
        assert_eq!(out, b"a\0");
        assert!(err.is_empty(), "{err:?}");

        // `-I` drops a file that contains a NUL, unless `-z` made those NULs records.
        let (code, out, err) = run(&["grep", "-I", "a"], b"a\0b\n");
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{out:?}");
        assert!(err.is_empty(), "{err:?}");
        let (code, out, err) = run(&["grep", "-z", "-I", "b"], b"a\0b");
        assert_eq!(code, 0);
        assert_eq!(out, b"b\0");
        assert!(err.is_empty(), "{err:?}");
    }

    #[test]
    fn null_data_long_option_rejects_argument() {
        for arg in ["--null-data=x", "--null-d=x"] {
            let (code, out, err) = run(&["grep", arg, "a"], b"a\n");
            assert_eq!(code, 2, "{arg}");
            assert!(out.is_empty(), "{arg} {out:?}");
            assert_eq!(
                err,
                b"grep: option '--null-data' doesn't allow an argument\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n",
                "{arg}"
            );
        }
    }

    fn built_grep() -> &'static PathBuf {
        static BIN: OnceLock<PathBuf> = OnceLock::new();
        BIN.get_or_init(|| {
            let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let target = std::env::temp_dir().join("grep-rs-side-target");
            let status = Command::new("cargo")
                .args(["build", "--quiet", "--manifest-path"])
                .arg(manifest.join("Cargo.toml"))
                .env("CARGO_TARGET_DIR", &target)
                .status()
                .expect("cargo build");
            assert!(status.success(), "side cargo build failed");
            let bin = target.join("debug/grep");
            assert!(bin.is_file(), "missing {}", bin.display());
            bin
        })
    }

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "grep-rs-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_sh(dir: &Path, script: &str) -> (i32, Vec<u8>, Vec<u8>) {
        let out = Command::new("sh")
            .arg("-c")
            .arg(script)
            .current_dir(dir)
            .env("GREP", built_grep())
            .output()
            .expect("run shell");
        (out.status.code().unwrap_or(1), out.stdout, out.stderr)
    }

    #[test]
    fn max_count_leaves_rest_of_seekable_stdin() {
        let dir = scratch("seek");
        std::fs::write(dir.join("m"), b"a\nb\nc\n").unwrap();
        let (code, out, err) = run_sh(&dir, r#"{ "$GREP" -m1 a; cat; } < m"#);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"a\nb\nc\n");
    }

    #[test]
    fn max_count_counts_lines_of_a_binary_stdin() {
        let dir = scratch("binary");
        std::fs::write(dir.join("m"), b"\0a\nb\na\nc\n").unwrap();
        for (limit, rest) in [("1", &b"b\na\nc\n"[..]), ("2", b"c\n"), ("3", b"")] {
            let script = format!(r#"{{ "$GREP" -m{limit} a >/dev/null; cat; }} < m"#);
            let (code, out, err) = run_sh(&dir, &script);
            assert_eq!((code, &out[..]), (0, rest), "-m{limit}");
            assert_eq!(err, b"grep: (standard input): binary file matches\n");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_count_leaves_rest_when_output_is_discarded() {
        let dir = scratch("discard");
        std::fs::write(dir.join("m"), b"a\nb\nc\n").unwrap();
        let (code, out, err) = run_sh(&dir, r#"{ "$GREP" -m1 a >/dev/null; cat; } < m"#);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"b\nc\n");
    }

    #[test]
    fn max_count_with_after_context_consumes_trailing_context() {
        // GNU prints the `-A` line, then seeks back to the end of the selected
        // line. The next reader sees that context line again.
        let dir = scratch("after");
        std::fs::write(dir.join("m"), b"a\nb\nc\nd\n").unwrap();
        let (code, out, err) = run_sh(&dir, r#"{ "$GREP" -m1 -A1 a; cat; } < m"#);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"a\nb\nb\nc\nd\n");
    }

    #[test]
    fn null_data_max_count_seeks_back_to_record_end() {
        let dir = scratch("zseek");
        std::fs::write(dir.join("m"), b"a\0b\0c\0").unwrap();
        let (code, out, err) = run_sh(&dir, r#"{ "$GREP" -z -m1 a; cat; } < m"#);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"a\0b\0c\0");
    }

    #[test]
    fn null_data_max_count_with_after_seeks_to_selected_record() {
        let dir = scratch("zseeka");
        std::fs::write(dir.join("m"), b"a\0b\0c\0d\0").unwrap();
        let (code, out, err) = run_sh(&dir, r#"{ "$GREP" -z -m1 -A1 a; cat; } < m"#);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"a\0b\0b\0c\0d\0");
    }

    #[test]
    fn max_count_seeks_back_when_the_file_ends_in_the_context() {
        let dir = scratch("seekeof");
        std::fs::write(dir.join("m"), b"a\nb\nc\n").unwrap();
        std::fs::write(dir.join("z"), b"a\0b\0c").unwrap();
        let lines: &[u8] = b"a\nb\nc\nb\nc\n";
        for (script, want) in [
            (r#"{ "$GREP" -m1 -A5 a; cat; } < m"#, lines),
            (r#"{ "$GREP" -am1 -A5 a; cat; } < m"#, lines),
            (r#"{ "$GREP" -zm1 -A5 a; cat; } < z"#, b"a\0b\0c\0b\0c"),
        ] {
            let (code, out, err) = run_sh(&dir, script);
            assert_eq!((code, err.as_slice()), (0, &b""[..]), "{script}");
            assert_eq!(out, want, "{script}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_count_on_pipe_keeps_current_behavior() {
        let dir = scratch("pipe");
        let (code, out, err) = run_sh(&dir, r#"printf 'a\nb\nc\n' | { "$GREP" -m1 a; cat; }"#);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"a\n");
    }
}
