//! Faithful Rust port of GNU grep 3.12.
//!
//! `--exclude-from` is read once into one list and applied to every file
//! operand. A second open of a FIFO or of stdin is what hangs GNU grep 3.12.

mod regex;

use std::collections::VecDeque;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process;

fn program_name(args: &[String]) -> String {
    args.first()
        .map(|p| {
            Path::new(p)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("grep")
                .to_string()
        })
        .unwrap_or_else(|| "grep".to_string())
}

fn version_text() -> &'static str {
    include_str!("version.txt")
}

fn help_text() -> &'static str {
    include_str!("help.txt")
}

struct Pat {
    text: String,
    /// Set for `-f` / `--file`: the file name and a 1-based line number.
    from_file: Option<(String, u32)>,
}

struct Cfg {
    /// Each pattern is matched on its own. Joining `-f` patterns into one
    /// alternation is quadratic in the pattern count (GNU grep bug 82134).
    patterns: Vec<Pat>,
    files: Vec<String>,
    /// Globs from `--exclude` and `--exclude-from`, kept as separate strings.
    excludes: Vec<String>,
    fixed: bool,
    extended: bool,
    ignore_case: bool,
    invert: bool,
    count: bool,
    line_number: bool,
    /// `-o` / `--only-matching`. Print each non-empty match, not the line.
    only_matching: bool,
    /// `-b` / `--byte-offset`. With `-o`, the offset of the match.
    byte_offset: bool,
    /// `-w` / `--word-regexp`. The match must sit on word edges.
    whole_word: bool,
    /// `-x` / `--line-regexp`. The match must cover the line. Wins over `-w`.
    whole_line: bool,
    recursive: bool,
    follow: bool,
    /// `Some(true)` is `-H`, `Some(false)` is `-h`, `None` is automatic.
    filename: Option<bool>,
    quiet: bool,
    no_messages: bool,
    /// `-l` / `--files-with-matches`. The later of `-l` and `-L` wins.
    files_with_matches: bool,
    /// `-L` / `--files-without-match`.
    files_without_match: bool,
    /// `-Z` / `--null`. A NUL follows each file name instead of the usual separator.
    null_names: bool,
    /// `-A` / `-B` / `-C` / `-NUM` was set, even when the count is zero.
    context: bool,
    /// Leading context lines. An explicit `-B` beats `-C`.
    before: u64,
    /// Trailing context lines. An explicit `-A` beats `-C`.
    after: u64,
    /// Separator between non-adjacent context groups. `None` suppresses it.
    group_sep: Option<Vec<u8>>,
}

struct Run {
    matched: bool,
    had_error: bool,
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let code = dispatch(&args);
    if code != 0 {
        process::exit(code);
    }
}

fn dispatch(args: &[String]) -> i32 {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let stderr = io::stderr();
    let mut err = stderr.lock();
    drive(args, &mut input, &mut output, &mut err)
}

fn drive(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    if args.iter().any(|a| a == "--help") {
        let _ = stdout.write_all(help_text().as_bytes());
        return 0;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        let _ = stdout.write_all(version_text().as_bytes());
        return 0;
    }
    let name = program_name(args);
    let cfg = match parse_args(args, &name, stdin, stderr) {
        Ok(cfg) => cfg,
        Err(code) => return code,
    };
    let compiled = if cfg.fixed {
        Vec::new()
    } else {
        match compile_patterns(&cfg, &name, stderr) {
            Ok(compiled) => compiled,
            Err(code) => return code,
        }
    };
    let show_operands = match cfg.filename {
        Some(v) => v,
        None => cfg.files.len() >= 2,
    };
    let mut run = Run {
        matched: false,
        had_error: false,
    };
    let files = cfg.files.clone();
    let mut job = Job {
        cfg: &cfg,
        compiled: &compiled,
        name: &name,
        stdin,
        stdout,
        stderr,
        run: &mut run,
    };
    for file in &files {
        if job.cfg.quiet && job.run.matched {
            break;
        }
        visit(&mut job, Path::new(file), true, show_operands);
    }
    if run.had_error {
        2
    } else if run.matched {
        0
    } else {
        1
    }
}

fn parse_args(
    args: &[String],
    name: &str,
    stdin: &mut dyn Read,
    stderr: &mut dyn Write,
) -> Result<Cfg, i32> {
    let cfg = Cfg {
        patterns: Vec::new(),
        files: Vec::new(),
        excludes: Vec::new(),
        fixed: false,
        extended: false,
        ignore_case: false,
        invert: false,
        count: false,
        line_number: false,
        only_matching: false,
        byte_offset: false,
        whole_word: false,
        whole_line: false,
        recursive: false,
        follow: false,
        filename: None,
        quiet: false,
        no_messages: false,
        files_with_matches: false,
        files_without_match: false,
        null_names: false,
        context: false,
        before: 0,
        after: 0,
        group_sep: Some(b"--".to_vec()),
    };
    let mut ps = Parse {
        args,
        i: 1,
        name,
        cfg,
        got_pattern: false,
        options_done: false,
        ctx_before: None,
        ctx_after: None,
        ctx_default: None,
        group_sep: None,
    };
    while ps.i < ps.args.len() {
        let a = ps.args[ps.i].clone();
        if !ps.options_done && a == "--" {
            ps.options_done = true;
            ps.i += 1;
            continue;
        }
        if !ps.options_done && a.starts_with("--") {
            parse_long(&a, &mut ps, stdin, stderr)?;
        } else if !ps.options_done && a.starts_with('-') && a != "-" {
            parse_short(&a, &mut ps, stdin, stderr)?;
        } else if !ps.got_pattern {
            push_pats(&mut ps.cfg.patterns, &a);
            ps.got_pattern = true;
        } else {
            ps.cfg.files.push(a);
        }
        ps.i += 1;
    }
    let Parse {
        mut cfg,
        got_pattern,
        ctx_before,
        ctx_after,
        ctx_default,
        group_sep,
        ..
    } = ps;
    cfg.context = ctx_before.is_some() || ctx_after.is_some() || ctx_default.is_some();
    if cfg.context {
        cfg.before = ctx_before.unwrap_or(ctx_default.unwrap_or(0));
        cfg.after = ctx_after.unwrap_or(ctx_default.unwrap_or(0));
    }
    if let Some(sep) = group_sep {
        cfg.group_sep = sep;
    }
    if !got_pattern {
        return Err(usage(name, stderr));
    }
    if cfg.files.is_empty() {
        if cfg.recursive {
            cfg.files.push(".".to_string());
        } else {
            cfg.files.push("-".to_string());
        }
    }
    Ok(cfg)
}

struct Parse<'a> {
    args: &'a [String],
    i: usize,
    name: &'a str,
    cfg: Cfg,
    got_pattern: bool,
    options_done: bool,
    /// Explicit `-B`. `Some(0)` is set and must beat a later `-C`.
    ctx_before: Option<u64>,
    /// Explicit `-A`.
    ctx_after: Option<u64>,
    /// `-C` / `-NUM`, used for whichever side was not set explicitly.
    ctx_default: Option<u64>,
    /// `Some(None)` is `--no-group-separator`. `Some(Some(bytes))` is a custom separator.
    group_sep: Option<Option<Vec<u8>>>,
}

fn parse_long(
    a: &str,
    ps: &mut Parse<'_>,
    stdin: &mut dyn Read,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let (opt, inline) = match a.split_once('=') {
        Some((opt, val)) => (opt, Some(val.to_string())),
        None => (a, None),
    };
    match opt {
        "--exclude-from" => {
            let path = need_val(inline, ps, "exclude-from", stderr)?;
            let lines = read_list_once(&path, ps.name, stdin, stderr, ps.cfg.no_messages)?;
            ps.cfg.excludes.extend(lines);
        }
        "--exclude" => {
            let pat = need_val(inline, ps, "exclude", stderr)?;
            push_patterns(&mut ps.cfg.excludes, &pat);
        }
        "--regexp" => {
            let pat = need_val(inline, ps, "regexp", stderr)?;
            push_pats(&mut ps.cfg.patterns, &pat);
            ps.got_pattern = true;
        }
        "--file" => {
            let path = need_val(inline, ps, "file", stderr)?;
            let lines = read_list_once(&path, ps.name, stdin, stderr, ps.cfg.no_messages)?;
            push_file_pats(&mut ps.cfg.patterns, &path, lines);
            ps.got_pattern = true;
        }
        "--fixed-strings" => {
            ps.cfg.fixed = true;
            ps.cfg.extended = false;
        }
        "--extended-regexp" => {
            ps.cfg.extended = true;
            ps.cfg.fixed = false;
        }
        "--basic-regexp" => {
            ps.cfg.extended = false;
            ps.cfg.fixed = false;
        }
        "--ignore-case" => ps.cfg.ignore_case = true,
        "--no-ignore-case" => ps.cfg.ignore_case = false,
        "--invert-match" => ps.cfg.invert = true,
        "--count" => ps.cfg.count = true,
        "--line-number" => ps.cfg.line_number = true,
        "--only-matching" => ps.cfg.only_matching = true,
        "--byte-offset" => ps.cfg.byte_offset = true,
        "--after-context" => {
            let v = need_val(inline, ps, "after-context", stderr)?;
            ps.ctx_after = Some(context_num(ps.name, &v, stderr)?);
        }
        "--before-context" => {
            let v = need_val(inline, ps, "before-context", stderr)?;
            ps.ctx_before = Some(context_num(ps.name, &v, stderr)?);
        }
        "--context" => {
            let v = need_val(inline, ps, "context", stderr)?;
            ps.ctx_default = Some(context_num(ps.name, &v, stderr)?);
        }
        "--group-separator" => {
            let v = need_val(inline, ps, "group-separator", stderr)?;
            ps.group_sep = Some(Some(v.into_bytes()));
        }
        "--no-group-separator" => ps.group_sep = Some(None),
        "--word-regexp" => ps.cfg.whole_word = true,
        "--line-regexp" => ps.cfg.whole_line = true,
        "--with-filename" => ps.cfg.filename = Some(true),
        "--no-filename" => ps.cfg.filename = Some(false),
        "--recursive" => ps.cfg.recursive = true,
        "--dereference-recursive" => {
            ps.cfg.recursive = true;
            ps.cfg.follow = true;
        }
        "--quiet" | "--silent" => ps.cfg.quiet = true,
        "--no-messages" => ps.cfg.no_messages = true,
        "--files-with-matches" => {
            ps.cfg.files_with_matches = true;
            ps.cfg.files_without_match = false;
        }
        "--files-without-match" => {
            ps.cfg.files_without_match = true;
            ps.cfg.files_with_matches = false;
        }
        "--null" => ps.cfg.null_names = true,
        _ => return Err(bad_opt(ps.name, a, stderr)),
    }
    Ok(())
}

fn parse_short(
    a: &str,
    ps: &mut Parse<'_>,
    stdin: &mut dyn Read,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let chars: Vec<char> = a[1..].chars().collect();
    let mut k = 0;
    while k < chars.len() {
        match chars[k] {
            'E' => {
                ps.cfg.extended = true;
                ps.cfg.fixed = false;
            }
            'F' => {
                ps.cfg.fixed = true;
                ps.cfg.extended = false;
            }
            'G' => {
                ps.cfg.extended = false;
                ps.cfg.fixed = false;
            }
            'i' => ps.cfg.ignore_case = true,
            'v' => ps.cfg.invert = true,
            'c' => ps.cfg.count = true,
            'n' => ps.cfg.line_number = true,
            'o' => ps.cfg.only_matching = true,
            'b' => ps.cfg.byte_offset = true,
            'w' => ps.cfg.whole_word = true,
            'x' => ps.cfg.whole_line = true,
            'r' => ps.cfg.recursive = true,
            'R' => {
                ps.cfg.recursive = true;
                ps.cfg.follow = true;
            }
            'H' => ps.cfg.filename = Some(true),
            'h' => ps.cfg.filename = Some(false),
            'q' => ps.cfg.quiet = true,
            's' => ps.cfg.no_messages = true,
            'l' => {
                ps.cfg.files_with_matches = true;
                ps.cfg.files_without_match = false;
            }
            'L' => {
                ps.cfg.files_without_match = true;
                ps.cfg.files_with_matches = false;
            }
            'Z' => ps.cfg.null_names = true,
            'A' => {
                let v = short_val(&chars, k, ps, "A", stderr)?;
                ps.ctx_after = Some(context_num(ps.name, &v, stderr)?);
                break;
            }
            'B' => {
                let v = short_val(&chars, k, ps, "B", stderr)?;
                ps.ctx_before = Some(context_num(ps.name, &v, stderr)?);
                break;
            }
            'C' => {
                let v = short_val(&chars, k, ps, "C", stderr)?;
                ps.ctx_default = Some(context_num(ps.name, &v, stderr)?);
                break;
            }
            '0'..='9' => {
                let mut num = u64::from(chars[k] as u8 - b'0');
                while k + 1 < chars.len() && chars[k + 1].is_ascii_digit() {
                    k += 1;
                    num = num
                        .saturating_mul(10)
                        .saturating_add(u64::from(chars[k] as u8 - b'0'));
                }
                ps.ctx_default = Some(num);
            }
            'e' => {
                let pat = short_val(&chars, k, ps, "e", stderr)?;
                push_pats(&mut ps.cfg.patterns, &pat);
                ps.got_pattern = true;
                break;
            }
            'f' => {
                let path = short_val(&chars, k, ps, "f", stderr)?;
                let lines = read_list_once(&path, ps.name, stdin, stderr, ps.cfg.no_messages)?;
                push_file_pats(&mut ps.cfg.patterns, &path, lines);
                ps.got_pattern = true;
                break;
            }
            other => {
                return Err(bad_opt(ps.name, &format!("-{other}"), stderr));
            }
        }
        k += 1;
    }
    Ok(())
}

fn short_val(
    chars: &[char],
    k: usize,
    ps: &mut Parse<'_>,
    opt: &str,
    stderr: &mut dyn Write,
) -> Result<String, i32> {
    let rest: String = chars[k + 1..].iter().collect();
    if rest.is_empty() {
        need_val(None, ps, opt, stderr)
    } else {
        Ok(rest)
    }
}

fn need_val(
    inline: Option<String>,
    ps: &mut Parse<'_>,
    opt: &str,
    stderr: &mut dyn Write,
) -> Result<String, i32> {
    if let Some(v) = inline {
        return Ok(v);
    }
    if ps.i + 1 >= ps.args.len() {
        let _ = writeln!(
            stderr,
            "{}: option requires an argument -- '{opt}'",
            ps.name
        );
        let _ = usage(ps.name, stderr);
        return Err(2);
    }
    ps.i += 1;
    Ok(ps.args[ps.i].clone())
}

fn context_num(name: &str, raw: &str, stderr: &mut dyn Write) -> Result<u64, i32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        let _ = writeln!(stderr, "{name}: {raw}: invalid context length argument");
        return Err(2);
    }
    Ok(raw.parse::<u64>().unwrap_or(u64::MAX))
}

fn usage(name: &str, stderr: &mut dyn Write) -> i32 {
    let _ = writeln!(stderr, "Usage: {name} [OPTION]... PATTERNS [FILE]...");
    let _ = writeln!(stderr, "Try '{name} --help' for more information.");
    2
}

fn bad_opt(name: &str, opt: &str, stderr: &mut dyn Write) -> i32 {
    let _ = writeln!(stderr, "{name}: unrecognized option '{opt}'");
    let _ = writeln!(stderr, "Try '{name} --help' for more information.");
    2
}

/// Split a pattern or exclude string on newlines. A trailing newline does not
/// add an extra empty field. An empty string is one empty field.
fn push_pats(dst: &mut Vec<Pat>, raw: &str) {
    let mut texts = Vec::new();
    push_patterns(&mut texts, raw);
    for text in texts {
        dst.push(Pat {
            text,
            from_file: None,
        });
    }
}

fn push_file_pats(dst: &mut Vec<Pat>, path: &str, lines: Vec<String>) {
    for (n, text) in lines.into_iter().enumerate() {
        dst.push(Pat {
            text,
            from_file: Some((path.to_string(), (n as u32) + 1)),
        });
    }
}

fn compile_patterns(cfg: &Cfg, name: &str, stderr: &mut dyn Write) -> Result<Vec<regex::Regex>, i32> {
    let mut compiled = Vec::new();
    let mut errors: Vec<(&Pat, regex::CompileError)> = Vec::new();
    let mut warnings = Vec::new();
    for pat in &cfg.patterns {
        match regex::compile(pat.text.as_bytes(), cfg.extended) {
            Ok(re) => {
                for w in re.warnings() {
                    warnings.push(w.message());
                }
                compiled.push(re);
            }
            Err(err) => errors.push((pat, err)),
        }
    }
    if !errors.is_empty() {
        for (pat, err) in &errors {
            for w in &err.warnings {
                let _ = writeln!(stderr, "{name}: warning: {}", w.message());
            }
            if err.message == "stack overflow" {
                let _ = writeln!(stderr, "{name}: stack overflow");
            } else if let Some((file, line)) = &pat.from_file {
                let _ = writeln!(stderr, "{name}: {file}:{line}: {}", err.message);
            } else {
                let _ = writeln!(stderr, "{name}: {}", err.message);
            }
        }
        return Err(2);
    }
    for w in warnings {
        let _ = writeln!(stderr, "{name}: warning: {w}");
    }
    Ok(compiled)
}

fn push_patterns(dst: &mut Vec<String>, raw: &str) {
    if raw.is_empty() {
        dst.push(String::new());
        return;
    }
    let mut s = raw;
    if let Some(stripped) = s.strip_suffix('\n') {
        s = stripped;
    }
    if s.is_empty() {
        dst.push(String::new());
        return;
    }
    for part in s.split('\n') {
        dst.push(part.to_string());
    }
}

/// Read every byte of `path` exactly once. `-` is stdin and is not reopened.
fn read_list_once(
    path: &str,
    name: &str,
    stdin: &mut dyn Read,
    stderr: &mut dyn Write,
    no_messages: bool,
) -> Result<Vec<String>, i32> {
    let mut buf = Vec::new();
    let read = if path == "-" {
        stdin.read_to_end(&mut buf)
    } else {
        match File::open(path) {
            Ok(mut file) => file.read_to_end(&mut buf),
            Err(err) => {
                report_io(name, path, &err, no_messages, stderr);
                return Err(2);
            }
        }
    };
    if let Err(err) = read {
        report_io(name, path, &err, no_messages, stderr);
        return Err(2);
    }
    let text = String::from_utf8_lossy(&buf);
    Ok(lines_from(&text))
}

fn lines_from(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split_inclusive('\n')
        .map(|line| line.strip_suffix('\n').unwrap_or(line).to_string())
        .collect()
}

fn report_io(name: &str, path: &str, err: &io::Error, no_messages: bool, stderr: &mut dyn Write) {
    if no_messages {
        return;
    }
    let msg = match err.kind() {
        io::ErrorKind::NotFound => "No such file or directory",
        io::ErrorKind::IsADirectory => "Is a directory",
        io::ErrorKind::PermissionDenied => "Permission denied",
        _ => return report_io_owned(name, path, &err.to_string(), stderr),
    };
    let _ = writeln!(stderr, "{name}: {path}: {msg}");
}

fn report_io_owned(name: &str, path: &str, msg: &str, stderr: &mut dyn Write) {
    let _ = writeln!(stderr, "{name}: {path}: {msg}");
}

struct Job<'a> {
    cfg: &'a Cfg,
    compiled: &'a [regex::Regex],
    name: &'a str,
    stdin: &'a mut dyn Read,
    stdout: &'a mut dyn Write,
    stderr: &'a mut dyn Write,
    run: &'a mut Run,
}

fn visit(job: &mut Job<'_>, path: &Path, command_line: bool, show_name: bool) {
    if job.cfg.quiet && job.run.matched {
        return;
    }
    if path.as_os_str() == "-" {
        let label = "(standard input)";
        let stdin = &mut *job.stdin;
        let result = search_reader(
            label,
            show_name,
            stdin,
            job.cfg,
            job.compiled,
            job.stdout,
            job.run,
        );
        if let Err(err) = result {
            report_io(job.name, label, &err, job.cfg.no_messages, job.stderr);
            job.run.had_error = true;
        }
        return;
    }
    let meta = if job.cfg.follow {
        fs::metadata(path)
    } else {
        fs::symlink_metadata(path)
    };
    let meta = match meta {
        Ok(m) => m,
        Err(err) => {
            let shown = path.display().to_string();
            report_io(job.name, &shown, &err, job.cfg.no_messages, job.stderr);
            job.run.had_error = true;
            return;
        }
    };
    if meta.is_dir() {
        if !job.cfg.recursive {
            if !job.cfg.no_messages {
                let _ = writeln!(
                    job.stderr,
                    "{}: {}: Is a directory",
                    job.name,
                    path.display()
                );
            }
            job.run.had_error = true;
            return;
        }
        // `--exclude` matches files, not directories, matching GNU grep.
        let entries = match fs::read_dir(path) {
            Ok(rd) => rd,
            Err(err) => {
                let shown = path.display().to_string();
                report_io(job.name, &shown, &err, job.cfg.no_messages, job.stderr);
                job.run.had_error = true;
                return;
            }
        };
        let mut names: Vec<PathBuf> = Vec::new();
        for ent in entries {
            match ent {
                Ok(ent) => names.push(ent.path()),
                Err(err) => {
                    let shown = path.display().to_string();
                    report_io(job.name, &shown, &err, job.cfg.no_messages, job.stderr);
                    job.run.had_error = true;
                }
            }
        }
        names.sort();
        let child_show = job.cfg.filename.unwrap_or(true);
        for child in names {
            if job.cfg.quiet && job.run.matched {
                return;
            }
            visit(job, &child, false, child_show);
        }
        return;
    }
    let shown = path.display().to_string();
    if file_excluded(&shown, &job.cfg.excludes, command_line) {
        return;
    }
    match File::open(path) {
        Ok(file) => {
            if let Err(err) = search_reader(
                &shown,
                show_name,
                file,
                job.cfg,
                job.compiled,
                job.stdout,
                job.run,
            ) {
                report_io(job.name, &shown, &err, job.cfg.no_messages, job.stderr);
                job.run.had_error = true;
            }
        }
        Err(err) => {
            report_io(job.name, &shown, &err, job.cfg.no_messages, job.stderr);
            job.run.had_error = true;
        }
    }
}

fn search_reader<R: Read>(
    name: &str,
    show_name: bool,
    reader: R,
    cfg: &Cfg,
    compiled: &[regex::Regex],
    stdout: &mut dyn Write,
    run: &mut Run,
) -> io::Result<()> {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    let mut lineno = 0u64;
    let mut count = 0u64;
    let mut file_matched = false;
    let mut line_off = 0u64;
    let track_context = cfg.context
        && !cfg.count
        && !cfg.quiet
        && !cfg.files_with_matches
        && !cfg.files_without_match;
    if track_context {
        let mut ctx = CtxOut {
            stdout,
            name,
            show_name,
            cfg,
            ring: VecDeque::new(),
            pending_after: 0,
            emitted: false,
            last_lineno: 0,
        };
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            let start = line_off;
            line_off += n as u64;
            lineno += 1;
            if buf.last() == Some(&b'\n') {
                buf.pop();
            }
            let selected = line_selected(&buf, cfg, compiled);
            if selected {
                run.matched = true;
            }
            ctx.observe(&buf, lineno, start, selected, compiled)?;
        }
        return Ok(());
    }
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let start = line_off;
        line_off += n as u64;
        lineno += 1;
        if buf.last() == Some(&b'\n') {
            buf.pop();
        }
        if !line_selected(&buf, cfg, compiled) {
            continue;
        }
        run.matched = true;
        file_matched = true;
        count += 1;
        if cfg.quiet {
            return Ok(());
        }
        if cfg.files_with_matches {
            write_filename(stdout, name, cfg.null_names)?;
            return Ok(());
        }
        if cfg.files_without_match {
            return Ok(());
        }
        if cfg.count {
            continue;
        }
        if cfg.only_matching {
            // `-o -v` selects lines but prints nothing. Exit status still follows.
            if !cfg.invert {
                write_only_matches(
                    stdout,
                    cfg,
                    compiled,
                    &LineHead {
                        name,
                        show_name,
                        lineno: cfg.line_number.then_some(lineno),
                        byte_off: None,
                        selected: true,
                        null_names: cfg.null_names,
                    },
                    start,
                    &buf,
                )?;
            }
        } else {
            write_line(
                stdout,
                &LineHead {
                    name,
                    show_name,
                    lineno: cfg.line_number.then_some(lineno),
                    byte_off: cfg.byte_offset.then_some(start),
                    selected: true,
                    null_names: cfg.null_names,
                },
                &buf,
            )?;
        }
    }
    if cfg.quiet {
        return Ok(());
    }
    if cfg.files_without_match && !file_matched {
        write_filename(stdout, name, cfg.null_names)?;
        return Ok(());
    }
    if cfg.files_with_matches {
        return Ok(());
    }
    if cfg.count {
        if show_name {
            write_name_prefix(stdout, name, cfg.null_names)?;
            writeln!(stdout, "{count}")?;
        } else {
            writeln!(stdout, "{count}")?;
        }
    }
    Ok(())
}

fn write_filename(stdout: &mut dyn Write, name: &str, null_names: bool) -> io::Result<()> {
    write!(stdout, "{name}")?;
    if null_names {
        stdout.write_all(&[0])
    } else {
        stdout.write_all(b"\n")
    }
}

fn write_name_prefix(stdout: &mut dyn Write, name: &str, null_names: bool) -> io::Result<()> {
    write!(stdout, "{name}")?;
    if null_names {
        stdout.write_all(&[0])
    } else {
        write!(stdout, ":")
    }
}

#[derive(Clone, Copy)]
struct LineHead<'a> {
    name: &'a str,
    show_name: bool,
    lineno: Option<u64>,
    byte_off: Option<u64>,
    /// Selected lines use `:`. Context lines use `-`.
    selected: bool,
    null_names: bool,
}

fn write_line(stdout: &mut dyn Write, head: &LineHead<'_>, buf: &[u8]) -> io::Result<()> {
    let sep = if head.selected { b':' } else { b'-' };
    if head.show_name {
        write!(stdout, "{}", head.name)?;
        if head.null_names {
            stdout.write_all(&[0])?;
        } else {
            stdout.write_all(&[sep])?;
        }
    }
    if let Some(lineno) = head.lineno {
        write!(stdout, "{lineno}")?;
        stdout.write_all(&[sep])?;
    }
    if let Some(off) = head.byte_off {
        write!(stdout, "{off}")?;
        stdout.write_all(&[sep])?;
    }
    stdout.write_all(buf)?;
    stdout.write_all(b"\n")?;
    Ok(())
}

fn write_only_matches(
    stdout: &mut dyn Write,
    cfg: &Cfg,
    compiled: &[regex::Regex],
    head: &LineHead<'_>,
    start: u64,
    buf: &[u8],
) -> io::Result<()> {
    for (s, e) in match_spans(buf, cfg, compiled) {
        let off = start + s as u64;
        write_line(
            stdout,
            &LineHead {
                byte_off: cfg.byte_offset.then_some(off),
                selected: true,
                ..*head
            },
            &buf[s..e],
        )?;
    }
    Ok(())
}

struct Held {
    buf: Vec<u8>,
    lineno: u64,
    start: u64,
}

/// One file's context window. The ring keeps at most `-B` unseen lines, so a
/// huge `-B` stays bounded by the lines actually read.
struct CtxOut<'a> {
    stdout: &'a mut dyn Write,
    name: &'a str,
    show_name: bool,
    cfg: &'a Cfg,
    ring: VecDeque<Held>,
    pending_after: u64,
    emitted: bool,
    last_lineno: u64,
}

impl CtxOut<'_> {
    fn observe(
        &mut self,
        buf: &[u8],
        lineno: u64,
        start: u64,
        selected: bool,
        compiled: &[regex::Regex],
    ) -> io::Result<()> {
        if selected {
            let first = self.ring.front().map(|held| held.lineno).unwrap_or(lineno);
            if self.emitted && first > self.last_lineno.saturating_add(1) {
                self.separator()?;
            }
            while let Some(held) = self.ring.pop_front() {
                self.emit(&held.buf, held.lineno, held.start, false, compiled)?;
            }
            self.emit(buf, lineno, start, true, compiled)?;
            self.pending_after = self.cfg.after;
            return Ok(());
        }
        if self.pending_after > 0 {
            self.emit(buf, lineno, start, false, compiled)?;
            self.pending_after -= 1;
            return Ok(());
        }
        if self.cfg.before > 0 {
            self.ring.push_back(Held {
                buf: buf.to_vec(),
                lineno,
                start,
            });
            while self.ring.len() as u64 > self.cfg.before {
                self.ring.pop_front();
            }
        }
        Ok(())
    }

    fn separator(&mut self) -> io::Result<()> {
        if let Some(sep) = &self.cfg.group_sep {
            self.stdout.write_all(sep)?;
            self.stdout.write_all(b"\n")?;
        }
        Ok(())
    }

    fn emit(
        &mut self,
        buf: &[u8],
        lineno: u64,
        start: u64,
        selected: bool,
        compiled: &[regex::Regex],
    ) -> io::Result<()> {
        self.emitted = true;
        self.last_lineno = lineno;
        if self.cfg.only_matching {
            if selected && !self.cfg.invert {
                write_only_matches(
                    self.stdout,
                    self.cfg,
                    compiled,
                    &LineHead {
                        name: self.name,
                        show_name: self.show_name,
                        lineno: self.cfg.line_number.then_some(lineno),
                        byte_off: None,
                        selected: true,
                        null_names: self.cfg.null_names,
                    },
                    start,
                    buf,
                )?;
            }
            return Ok(());
        }
        write_line(
            self.stdout,
            &LineHead {
                name: self.name,
                show_name: self.show_name,
                lineno: self.cfg.line_number.then_some(lineno),
                byte_off: self.cfg.byte_offset.then_some(start),
                selected,
                null_names: self.cfg.null_names,
            },
            buf,
        )
    }
}

/// Non-empty matches in order. An empty match is skipped and the search
/// resumes one byte later, so `o*` prints `oo` and not the empty hit at column 0.
/// The next match is the leftmost-longest one that starts at or after `from`,
/// across every pattern. Anchors stay tied to the real buffer.
/// `-x` prints the line once. `-w` prints only matches that sit on word edges.
fn match_spans(line: &[u8], cfg: &Cfg, compiled: &[regex::Regex]) -> Vec<(usize, usize)> {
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
    compiled.iter().any(|re| {
        regex::leftmost_longest(re, line, cfg.ignore_case) == Some((0, line.len()))
    })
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
            let Some((start, end)) =
                literal_at(line, pat.text.as_bytes(), cfg.ignore_case, pos)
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
            if let Some((start, _)) =
                literal_from(line, pat.text.as_bytes(), cfg.ignore_case, pos)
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
            let Some((start, end)) =
                regex::leftmost_longest_from(re, line, ignore_case, pos)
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

fn file_excluded(path: &str, patterns: &[String], command_line: bool) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let path = trim_slashes(path);
    if command_line {
        suffixes(path).any(|suffix| {
            patterns
                .iter()
                .any(|pat| glob_match(pat.as_bytes(), suffix.as_bytes()))
        })
    } else {
        let base = basename(path);
        patterns
            .iter()
            .any(|pat| glob_match(pat.as_bytes(), base.as_bytes()))
    }
}

fn trim_slashes(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() { "/" } else { trimmed }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn suffixes(path: &str) -> impl Iterator<Item = &str> {
    let mut idx = Vec::new();
    idx.push(0);
    for (i, b) in path.bytes().enumerate() {
        if b == b'/' && i + 1 < path.len() {
            idx.push(i + 1);
        }
    }
    idx.into_iter().map(|i| &path[i..])
}

fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    glob_rec(pat, text)
}

fn glob_rec(pat: &[u8], text: &[u8]) -> bool {
    let mut pi = 0;
    let mut ti = 0;
    loop {
        if pi >= pat.len() {
            return ti == text.len();
        }
        if pat[pi] == b'*' {
            while pi < pat.len() && pat[pi] == b'*' {
                pi += 1;
            }
            if pi == pat.len() {
                return true;
            }
            for k in ti..=text.len() {
                if glob_rec(&pat[pi..], &text[k..]) {
                    return true;
                }
            }
            return false;
        }
        if ti >= text.len() {
            return false;
        }
        if pat[pi] == b'\\' && pi + 1 < pat.len() {
            if text[ti] != pat[pi + 1] {
                return false;
            }
            pi += 2;
            ti += 1;
            continue;
        }
        if pat[pi] == b'?' {
            pi += 1;
            ti += 1;
            continue;
        }
        if pat[pi] == b'['
            && let Some(end) = class_end(pat, pi)
        {
            if !class_matches(&pat[pi + 1..end], text[ti]) {
                return false;
            }
            pi = end + 1;
            ti += 1;
            continue;
        }
        if pat[pi] != text[ti] {
            return false;
        }
        pi += 1;
        ti += 1;
    }
}

fn class_end(pat: &[u8], open: usize) -> Option<usize> {
    let mut i = open + 1;
    if i < pat.len() && (pat[i] == b'!' || pat[i] == b'^') {
        i += 1;
    }
    if i < pat.len() && pat[i] == b']' {
        i += 1;
    }
    while i < pat.len() {
        if pat[i] == b']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn class_matches(body: &[u8], byte: u8) -> bool {
    let neg = body.first() == Some(&b'!') || body.first() == Some(&b'^');
    let body = if neg { &body[1..] } else { body };
    let mut matched = false;
    let mut i = 0;
    while i < body.len() {
        if i + 2 < body.len() && body[i + 1] == b'-' {
            if byte >= body[i] && byte <= body[i + 2] {
                matched = true;
                break;
            }
            i += 3;
        } else {
            if body[i] == byte {
                matched = true;
                break;
            }
            i += 1;
        }
    }
    if neg { !matched } else { matched }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::process::Command;
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn version_matches_grep_3_12() {
        let text = version_text();
        assert!(text.contains("grep (GNU grep) 3.12"));
        assert!(text.contains("Mike Haertel"));
    }

    #[test]
    fn help_lists_expected_flags_and_bug_address() {
        let body = help_text();
        assert!(body.contains("--extended-regexp"));
        assert!(body.contains("bug-grep@gnu.org"));
    }

    fn run_grep(args: &[&str], stdin: &[u8]) -> (i32, String, String) {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let mut input = Cursor::new(stdin);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = drive(&owned, &mut input, &mut out, &mut err);
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = env::temp_dir().join(format!("grep-rs-{label}-{}-{nanos}", process::id()));
            fs::create_dir_all(&path).unwrap();
            Scratch(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unknown_option_mentions_help() {
        let (code, _out, err) = run_grep(&["grep", "--definitely-not-a-real-flag"], b"");
        assert_eq!(code, 2);
        assert!(err.contains("--help"), "{err}");
    }

    #[test]
    fn basic_search_matches_starter_cases() {
        let (code, out, _) = run_grep(&["grep", "foo"], b"foo\nbar\n");
        assert_eq!((code, out.as_str()), (0, "foo\n"));
        let (code, out, _) = run_grep(&["grep", "zzz"], b"foo\n");
        assert_eq!((code, out.as_str()), (1, ""));
        let (code, out, _) = run_grep(&["grep", "-i", "FOO"], b"foo\n");
        assert_eq!((code, out.as_str()), (0, "foo\n"));
        let (code, out, _) = run_grep(&["grep", "-c", "a"], b"a\nb\na\n");
        assert_eq!((code, out.as_str()), (0, "2\n"));
        let (code, out, _) = run_grep(&["grep", "-v", "b"], b"a\nb\nc\n");
        assert_eq!((code, out.as_str()), (0, "a\nc\n"));
        let (code, out, _) = run_grep(&["grep", "-n", "b"], b"a\nb\n");
        assert_eq!((code, out.as_str()), (0, "2:b\n"));
        let (code, out, _) = run_grep(&["grep", "-F", "a.c"], b"a.c\nabc\n");
        assert_eq!((code, out.as_str()), (0, "a.c\n"));
        let (code, out, _) = run_grep(&["grep", "-E", "foo|bar"], b"bar\n");
        assert_eq!((code, out.as_str()), (0, "bar\n"));
    }

    #[test]
    fn exclude_from_stdin_skips_command_line_file() {
        let dir = Scratch::new("stdin-excl");
        let skip = dir.path().join("skip-me");
        let other = dir.path().join("other");
        fs::write(&skip, "skip-me\n").unwrap();
        fs::write(&other, "skip-me\n").unwrap();
        let skip_s = skip.display().to_string();
        let other_s = other.display().to_string();
        let (code, out, err) = run_grep(
            &[
                "grep",
                "--exclude-from=-",
                "-r",
                "skip-me",
                &skip_s,
                &other_s,
            ],
            b"skip-me\n",
        );
        assert!(err.is_empty(), "{err}");
        assert_eq!(code, 0, "{out}");
        assert!(!out.contains(&skip_s), "{out}");
        assert!(out.contains(&other_s), "{out}");
        assert!(out.contains("skip-me"), "{out}");
    }

    #[test]
    fn exclude_from_stdin_glob_skips_txt_operand() {
        let dir = Scratch::new("glob-excl");
        let txt = dir.path().join("a.txt");
        let log = dir.path().join("b.log");
        fs::write(&txt, "needle\n").unwrap();
        fs::write(&log, "needle\n").unwrap();
        let txt_s = txt.display().to_string();
        let log_s = log.display().to_string();
        let (code, out, err) = run_grep(
            &["grep", "-e", "needle", "--exclude-from=-", &txt_s, &log_s],
            b"*.txt\n",
        );
        assert!(err.is_empty(), "{err}");
        assert_eq!(code, 0, "{out}");
        assert!(!out.contains(&txt_s), "{out}");
        assert!(out.contains(&log_s), "{out}");
    }

    #[test]
    fn exclude_from_fifo_is_read_once_and_returns() {
        let dir = Scratch::new("fifo");
        let fifo = dir.path().join("patterns.fifo");
        let skip = dir.path().join("skip-me");
        let other = dir.path().join("other");
        fs::write(&skip, "skip-me\n").unwrap();
        fs::write(&other, "skip-me\n").unwrap();
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let fifo_w = fifo.clone();
        let writer = thread::spawn(move || {
            fs::write(&fifo_w, b"skip-me\n").unwrap();
        });
        let fifo_s = fifo.display().to_string();
        let skip_s = skip.display().to_string();
        let other_s = other.display().to_string();
        let (code, out, err) = run_grep(
            &[
                "grep",
                &format!("--exclude-from={fifo_s}"),
                "-r",
                "skip-me",
                &skip_s,
                &other_s,
            ],
            b"",
        );
        writer.join().expect("fifo writer");
        assert!(err.is_empty(), "{err}");
        assert_eq!(code, 0, "{out}");
        assert!(!out.contains(&skip_s), "{out}");
        assert!(out.contains(&other_s), "{out}");
    }

    #[test]
    fn exclude_globs_match_suffix_and_base() {
        assert!(glob_match(b"skip-me", b"skip-me"));
        assert!(!glob_match(b"skip-me", b"skip-me-more"));
        assert!(glob_match(b"*.txt", b"a.txt"));
        assert!(!glob_match(b"*.txt", b"a.log"));
        assert!(glob_match(b"a.tx?", b"a.txt"));
        assert!(glob_match(b"*", b"anything"));
        assert!(file_excluded("dir/a.txt", &["*.txt".to_string()], true));
        assert!(file_excluded("dir/skip-me", &["skip-me".to_string()], true));
        assert!(!file_excluded("dir/other", &["skip-me".to_string()], true));
        assert!(file_excluded("tree/a.txt", &["*.txt".to_string()], false));
        assert!(!file_excluded(
            "tree/skip-me/inside.txt",
            &["skip-me".to_string()],
            false
        ));
    }

    fn vm_rss_kib() -> u64 {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                return rest.split_whitespace().next().unwrap().parse().unwrap();
            }
        }
        panic!("VmRSS missing from /proc/self/status");
    }

    #[test]
    fn file_patterns_stay_separate_and_under_200_mib() {
        let dir = Scratch::new("many-f");
        let pats = dir.path().join("pats");
        let hay = dir.path().join("hay");
        let mut body = String::new();
        for i in 0..20_000 {
            body.push_str(&format!("tok{i:05}\n"));
        }
        let stored = lines_from(&body);
        assert_eq!(stored.len(), 20_000);
        let bytes: usize = stored.iter().map(|pat| pat.len()).sum();
        assert!(bytes < 400_000, "{bytes}");
        assert!(stored.iter().all(|pat| !pat.contains('|')));
        fs::write(&pats, &body).unwrap();
        fs::write(&hay, "tok00042\nnope\n").unwrap();
        let pat_s = pats.display().to_string();
        let hay_s = hay.display().to_string();
        let (code, out, err) = run_grep(&["grep", "-f", &pat_s, &hay_s], b"");
        assert!(err.is_empty(), "{err}");
        assert_eq!(code, 0, "{out}");
        assert_eq!(out, "tok00042\n");
        let (code, out, err) = run_grep(&["grep", "--file", &pat_s, &hay_s], b"");
        assert!(err.is_empty(), "{err}");
        assert_eq!((code, out.as_str()), (0, "tok00042\n"));
        let rss = vm_rss_kib();
        assert!(rss < 200 * 1024, "rss {rss} KiB");
    }

    #[test]
    fn files_with_and_without_match_follow_gnu() {
        let (code, out, err) = run_grep(&["grep", "-l", "foo"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "(standard input)\n", ""));

        let (code, out, err) = run_grep(&["grep", "-L", "foo"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""));

        let (code, out, err) = run_grep(&["grep", "-L", "zzz"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (1, "(standard input)\n", ""));

        let (code, out, err) = run_grep(&["grep", "-l", "zzz"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (1, "", ""));

        let (code, out, err) = run_grep(&["grep", "-lc", "foo"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "(standard input)\n", ""));

        let (code, out, err) = run_grep(&["grep", "-lq", "foo"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""));

        let (code, out, err) = run_grep(&["grep", "-lZ", "foo"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "(standard input)\0", ""));

        let (code, out, err) = run_grep(&["grep", "--files-with-matches", "foo"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "(standard input)\n", ""));

        let (code, out, err) = run_grep(&["grep", "--files-without-match", "foo"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""));

        let (code, out, err) = run_grep(&["grep", "--null", "-l", "foo"], b"foo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "(standard input)\0", ""));

        let (code, out, err) = run_grep(&["grep", "-Ll", "foo"], b"foo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "(standard input)\n", ""));

        let (code, out, err) = run_grep(&["grep", "-lL", "foo"], b"foo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""));

        let (code, out, err) = run_grep(&["grep", "-L", "foo"], b"");
        assert_eq!((code, out.as_str(), err.as_str()), (1, "(standard input)\n", ""));

        let (code, out, err) = run_grep(&["grep", "-l", "foo"], b"");
        assert_eq!((code, out.as_str(), err.as_str()), (1, "", ""));

        let dir = Scratch::new("files-lL");
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        fs::write(&a, "foo\n").unwrap();
        fs::write(&b, "bar\n").unwrap();
        let a_s = a.display().to_string();
        let b_s = b.display().to_string();

        let (code, out, err) = run_grep(&["grep", "-l", "foo", &a_s, &b_s], b"");
        assert_eq!(code, 0);
        assert_eq!(out, format!("{a_s}\n"));
        assert_eq!(err, "");

        let (code, out, err) = run_grep(&["grep", "-L", "foo", &a_s, &b_s], b"");
        assert_eq!(code, 0);
        assert_eq!(out, format!("{b_s}\n"));
        assert_eq!(err, "");

        let (code, out, err) = run_grep(&["grep", "-lh", "foo", &a_s], b"");
        assert_eq!(code, 0);
        assert_eq!(out, format!("{a_s}\n"));
        assert_eq!(err, "");

        let (code, out, err) = run_grep(&["grep", "-lZ", "foo", &a_s, &b_s], b"");
        assert_eq!(code, 0);
        assert_eq!(out, format!("{a_s}\0"));
        assert_eq!(err, "");

        let (code, out, err) = run_grep(&["grep", "-LZ", "foo", &a_s, &b_s], b"");
        assert_eq!(code, 0);
        assert_eq!(out, format!("{b_s}\0"));
        assert_eq!(err, "");

        let missing = dir.path().join("missing.txt").display().to_string();
        let (code, out, err) = run_grep(&["grep", "-L", "foo", &missing], b"");
        assert_eq!(code, 2);
        assert_eq!(out, "");
        assert_eq!(err, format!("grep: {missing}: No such file or directory\n"));
    }

    #[test]
    fn only_matching_and_byte_offset_follow_gnu() {
        let (code, out, err) = run_grep(&["grep", "-o", "foo"], b"foo bar foo\nbaz\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "foo\nfoo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-o", "o*"], b"foo bar\nbaz\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "oo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-o", "ab[cd]"], b"abc abd\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "abc\nabd\n", ""));

        let (code, out, err) = run_grep(&["grep", "-ob", "foo"], b"foo bar foo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "0:foo\n8:foo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-onb", "bar"], b"x\nfoo bar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "2:6:bar\n", ""));

        let (code, out, err) = run_grep(&["grep", "-b", "bar"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "4:bar\n", ""));

        let (code, out, err) = run_grep(&["grep", "-nb", "foo"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "1:0:foo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-ov", "zzz"], b"foo bar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""));

        let (code, out, err) = run_grep(&["grep", "-oc", "o"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "1\n", ""));

        let (code, out, err) = run_grep(&["grep", "-oi", "foo"], b"Foo foo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "Foo\nfoo\n", ""));

        let (code, out, err) = run_grep(&["grep", "--only-matching", "--byte-offset", "bar"], b"foo\nbar");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "4:bar\n", ""));

        let (code, out, err) = run_grep(&["grep", "-o", "-e", "a", "-e", "ab"], b"abc\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "ab\n", ""));

        let (code, out, err) = run_grep(&["grep", "-o", "-F", "aa"], b"aaaa\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "aa\naa\n", ""));

        let (code, out, err) = run_grep(&["grep", "-o", "o*"], b"baz\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""));

        let (code, out, err) = run_grep(&["grep", "-o", "o*"], b"");
        assert_eq!((code, out.as_str(), err.as_str()), (1, "", ""));

        let (code, out, err) = run_grep(&["grep", "-ov", "o"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""));

        let (code, out, err) = run_grep(&["grep", "-on", "foo"], b"foo bar foo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "1:foo\n1:foo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-ob", "oo"], b"no\nfoo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "4:oo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-H", "-nb", "foo"], b"foo\n");
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (0, "(standard input):1:0:foo\n", "")
        );

        let (code, out, err) = run_grep(&["grep", "-b", "-Z", "foo"], b"foo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "0:foo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-oc", "foo"], b"foo\nfoo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "2\n", ""));

        let dir = Scratch::new("only-matching");
        let file = dir.path().join("a.txt");
        fs::write(&file, "foo foo\n").unwrap();
        let path = file.display().to_string();
        let (code, out, err) = run_grep(&["grep", "-oH", "foo", &path], b"");
        assert_eq!(code, 0);
        assert_eq!(err, "");
        assert_eq!(out, format!("{path}:foo\n{path}:foo\n"));
    }

    #[test]
    fn word_and_line_regexp_follow_gnu() {
        let (code, out, err) = run_grep(&["grep", "-w", "foo"], b"foo bar\nfoobar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "foo bar\n", ""));

        let (code, out, err) = run_grep(&["grep", "-x", "foo"], b"foo\nfoobar\nxfoo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "foo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-w", "foo"], b"foo-bar\nfoo_bar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "foo-bar\n", ""));

        let (code, out, err) = run_grep(&["grep", "-w", "foo"], b"a foobar foo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "a foobar foo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-w", "ab*"], b"ab abc\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "ab abc\n", ""));

        let (code, out, err) = run_grep(&["grep", "-wx", "foo"], b"foo\nfoo bar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "foo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-wF", "foo"], b"foo bar\nfoobar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "foo bar\n", ""));

        let (code, out, err) = run_grep(&["grep", "-xF", "foo"], b"foo\nfoobar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "foo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-x", ""], b"foo\n\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "\n", ""));

        let (code, out, err) = run_grep(&["grep", "-w", ""], b"foo\n\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "\n", ""));

        let (code, out, err) = run_grep(&["grep", "-wic", "foo"], b"FOO foo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "1\n", ""));

        let (code, out, err) = run_grep(&["grep", "-wv", "foo"], b"foo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "bar\n", ""));

        let (code, out, err) = run_grep(&["grep", "--word-regexp", "foo"], b"foo bar\nfoobar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "foo bar\n", ""));

        let (code, out, err) = run_grep(&["grep", "--line-regexp", "foo"], b"foo\nfoobar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "foo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-w", "ab*"], b"abc\n");
        assert_eq!((code, out.as_str(), err.as_str()), (1, "", ""));

        let (code, out, err) = run_grep(&["grep", "-ow", "a*."], b"a-b\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "a\nb\n", ""));

        let (code, out, err) = run_grep(&["grep", "-o", "-w", "foo"], b"foo foobar foo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "foo\nfoo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-w", "-e", "foo", "-e", "fo"], b"fo-x\nfoox\nfoo\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "fo-x\nfoo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-ix", "foo"], b"FOO\nfoo\nbar\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "FOO\nfoo\n", ""));

        let (code, out, err) = run_grep(&["grep", "-x", "a*"], b"aaa\nba\n\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "aaa\n\n", ""));
    }

    #[test]
    fn context_lines_follow_gnu() {
        let lines = b"a\nb\nc\nd\ne\n";
        let (code, out, err) = run_grep(&["grep", "-A1", "c"], lines);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "c\nd\n", ""));

        let (code, out, err) = run_grep(&["grep", "-B1", "c"], lines);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\nc\n", ""));

        let (code, out, err) = run_grep(&["grep", "-C1", "c"], lines);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\nc\nd\n", ""));

        let (code, out, err) = run_grep(&["grep", "-1", "c"], lines);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\nc\nd\n", ""));

        let seven = b"a\nb\nc\nd\ne\nf\ng\n";
        let (code, out, err) = run_grep(&["grep", "-A1", "[bf]"], seven);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\nc\n--\nf\ng\n", ""));

        let (code, out, err) = run_grep(&["grep", "-nC1", "[bf]"], seven);
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (0, "1-a\n2:b\n3-c\n--\n5-e\n6:f\n7-g\n", "")
        );

        let (code, out, err) = run_grep(&["grep", "-A1", "--group-separator=##", "[bf]"], seven);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\nc\n##\nf\ng\n", ""));

        let (code, out, err) = run_grep(&["grep", "-A1", "--no-group-separator", "[bf]"], seven);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\nc\nf\ng\n", ""));

        let (code, out, err) = run_grep(&["grep", "-A9", "b"], b"a\nb\nc\nd\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\nc\nd\n", ""));

        let (code, out, err) = run_grep(&["grep", "-vA1", "[bc]"], b"a\nb\nc\nd\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "a\nb\n--\nd\n", ""));

        let (code, out, err) = run_grep(&["grep", "-cA1", "b"], b"a\nb\nc\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "1\n", ""));

        let (code, out, err) = run_grep(&["grep", "-A", "x", "a"], b"a\nb\n");
        assert_eq!(code, 2);
        assert_eq!(out, "");
        assert_eq!(err, "grep: x: invalid context length argument\n");

        let (code, out, err) = run_grep(&["grep", "-nH", "-B1", "c"], b"a\nb\nc\n");
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (0, "(standard input)-2-b\n(standard input):3:c\n", "")
        );

        let (code, out, err) = run_grep(&["grep", "-nb", "-A1", "b"], b"a\nb\nc\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "2:2:b\n3-4-c\n", ""));

        let (code, out, err) = run_grep(&["grep", "-C0", "[bf]"], seven);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\n--\nf\n", ""));

        let (code, out, err) = run_grep(&["grep", "-o", "-C0", "b"], b"b\nx\nb\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\n--\nb\n", ""));

        let (code, out, err) = run_grep(&["grep", "-o", "-A1", "b"], b"b\nx\nb\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\nb\n", ""));

        let (code, out, err) = run_grep(&["grep", "-n1", "c"], b"a\nb\nc\nd\n");
        assert_eq!((code, out.as_str(), err.as_str()), (0, "2-b\n3:c\n4-d\n", ""));

        let (code, out, err) = run_grep(&["grep", "-A2", "-C1", "c"], lines);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\nc\nd\ne\n", ""));

        let (code, out, err) = run_grep(&["grep", "--context", "1", "c"], lines);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\nc\nd\n", ""));

        let (code, out, err) = run_grep(&["grep", "--group-separator=", "-A1", "[bf]"], seven);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "b\nc\n\nf\ng\n", ""));

        let dir = Scratch::new("context");
        let file = dir.path().join("a.txt");
        fs::write(&file, "a\nb\nc\n").unwrap();
        let path = file.display().to_string();
        let (code, out, err) = run_grep(&["grep", "-nH", "-B1", "c", &path], b"");
        assert_eq!(code, 0);
        assert_eq!(err, "");
        assert_eq!(out, format!("{path}-2-b\n{path}:3:c\n"));
    }
}
