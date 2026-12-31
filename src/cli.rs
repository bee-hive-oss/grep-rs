use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use crate::files::{Job, report_io, visit};
use crate::regex;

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

pub(crate) fn version_text() -> &'static str {
    include_str!("version.txt")
}

pub(crate) fn help_text() -> &'static str {
    include_str!("help.txt")
}

pub(crate) struct Pat {
    pub(crate) text: String,
    /// Set for `-f` / `--file`: the file name and a 1-based line number.
    pub(crate) from_file: Option<(String, u32)>,
}

/// What to do once a read buffer contains a NUL.
///
/// GNU grep 3.12 inspects each 96 KiB read, not the whole file at once.
/// A NUL in a later buffer leaves earlier lines already printed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinaryMode {
    /// Print `binary file matches` on stderr and stop after one selected line.
    Binary,
    /// `-a` / `--text` / `--binary-files=text`.
    Text,
    /// `-I` / `--binary-files=without-match`. This file adds no match.
    WithoutMatch,
}

/// What `-d` / `--directories` does with a directory operand.
/// `Read` is today's behavior. Nothing reads this until `-d` is implemented.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirAction {
    Read,
    Recurse,
    #[allow(dead_code)]
    Skip,
}

/// When `--color` / `--colour` would color matches.
/// Nothing reads this until `--color` is implemented.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColorWhen {
    #[allow(dead_code)]
    Always,
    Never,
    #[allow(dead_code)]
    Auto,
}

pub(crate) struct Cfg {
    /// Each pattern is matched on its own. Joining `-f` patterns into one
    /// alternation is quadratic in the pattern count (GNU grep bug 82134).
    pub(crate) patterns: Vec<Pat>,
    pub(crate) files: Vec<String>,
    /// Globs from `--exclude` and `--exclude-from`, kept as separate strings.
    pub(crate) excludes: Vec<String>,
    pub(crate) fixed: bool,
    pub(crate) extended: bool,
    pub(crate) ignore_case: bool,
    pub(crate) invert: bool,
    pub(crate) count: bool,
    pub(crate) line_number: bool,
    /// `-o` / `--only-matching`. Print each non-empty match, not the line.
    pub(crate) only_matching: bool,
    /// `-b` / `--byte-offset`. With `-o`, the offset of the match.
    pub(crate) byte_offset: bool,
    /// `-w` / `--word-regexp`. The match must sit on word edges.
    pub(crate) whole_word: bool,
    /// `-x` / `--line-regexp`. The match must cover the line. Wins over `-w`.
    pub(crate) whole_line: bool,
    pub(crate) recursive: bool,
    pub(crate) follow: bool,
    /// `Some(true)` is `-H`, `Some(false)` is `-h`, `None` is automatic.
    pub(crate) filename: Option<bool>,
    pub(crate) quiet: bool,
    pub(crate) no_messages: bool,
    /// `-l` / `--files-with-matches`. The later of `-l` and `-L` wins.
    pub(crate) files_with_matches: bool,
    /// `-L` / `--files-without-match`.
    pub(crate) files_without_match: bool,
    /// `-Z` / `--null`. A NUL follows each file name instead of the usual separator.
    pub(crate) null_names: bool,
    /// `-A` / `-B` / `-C` / `-NUM` was set, even when the count is zero.
    pub(crate) context: bool,
    /// Leading context lines. An explicit `-B` beats `-C`.
    pub(crate) before: u64,
    /// Trailing context lines. An explicit `-A` beats `-C`.
    pub(crate) after: u64,
    /// Separator between non-adjacent context groups. `None` suppresses it.
    pub(crate) group_sep: Option<Vec<u8>>,
    /// `-a`, `-I`, `--binary-files`. The default prints the binary-file message.
    pub(crate) binary: BinaryMode,
    /// `-m` / `--max-count`. `None` means no limit.
    #[allow(dead_code)]
    pub(crate) max_count: Option<u64>,
    /// `-T` / `--initial-tab`.
    #[allow(dead_code)]
    pub(crate) initial_tab: bool,
    /// `-d` / `--directories`.
    #[allow(dead_code)]
    pub(crate) directories: DirAction,
    /// `-D skip`. The default reads devices.
    #[allow(dead_code)]
    pub(crate) devices_skip: bool,
    /// `-z` / `--null-data`. Nothing reads this until `-z` is implemented.
    #[allow(dead_code)]
    pub(crate) null_data: bool,
    /// `--label`. Nothing reads this until `--label` is implemented.
    #[allow(dead_code)]
    pub(crate) label: Option<String>,
    /// `--line-buffered`. Nothing reads this until it is implemented.
    #[allow(dead_code)]
    pub(crate) line_buffered: bool,
    /// `--color` / `--colour`. Nothing reads this until `--color` is implemented.
    #[allow(dead_code)]
    pub(crate) color: ColorWhen,
    /// Globs from `--include`. Nothing reads this until `--include` is implemented.
    #[allow(dead_code)]
    pub(crate) includes: Vec<String>,
    /// Globs from `--exclude-dir`. Nothing reads this until it is implemented.
    #[allow(dead_code)]
    pub(crate) exclude_dirs: Vec<String>,
}

pub(crate) struct Run {
    pub(crate) matched: bool,
    pub(crate) had_error: bool,
}

pub(crate) fn dispatch(args: &[String]) -> i32 {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let stderr = io::stderr();
    let mut err = stderr.lock();
    drive(args, &mut input, &mut output, &mut err)
}

pub(crate) fn drive(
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
        binary: BinaryMode::Binary,
        max_count: None,
        initial_tab: false,
        directories: DirAction::Read,
        devices_skip: false,
        null_data: false,
        label: None,
        line_buffered: false,
        color: ColorWhen::Never,
        includes: Vec::new(),
        exclude_dirs: Vec::new(),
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

pub(crate) struct Parse<'a> {
    pub(crate) args: &'a [String],
    pub(crate) i: usize,
    pub(crate) name: &'a str,
    pub(crate) cfg: Cfg,
    pub(crate) got_pattern: bool,
    pub(crate) options_done: bool,
    /// Explicit `-B`. `Some(0)` is set and must beat a later `-C`.
    pub(crate) ctx_before: Option<u64>,
    /// Explicit `-A`.
    pub(crate) ctx_after: Option<u64>,
    /// `-C` / `-NUM`, used for whichever side was not set explicitly.
    pub(crate) ctx_default: Option<u64>,
    /// `Some(None)` is `--no-group-separator`. `Some(Some(bytes))` is a custom separator.
    pub(crate) group_sep: Option<Option<Vec<u8>>>,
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
        "--recursive" => {
            ps.cfg.recursive = true;
            // Unread until `-d` lands. Recording Recurse lets the later flag win.
            ps.cfg.directories = DirAction::Recurse;
        }
        "--dereference-recursive" => {
            ps.cfg.recursive = true;
            ps.cfg.follow = true;
            ps.cfg.directories = DirAction::Recurse;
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
        "--text" => ps.cfg.binary = BinaryMode::Text,
        // Exact match only, so `--binary-files` and `--binar` stay on their own paths.
        "--binary" => {
            if inline.is_some() {
                let name = ps.name;
                let _ = writeln!(
                    stderr,
                    "{name}: option '--binary' doesn't allow an argument"
                );
                let _ = usage(ps.name, stderr);
                return Err(2);
            }
        }
        "--binary-files" => {
            let v = need_binary_files(inline, ps, stderr)?;
            ps.cfg.binary = match v.as_str() {
                "binary" => BinaryMode::Binary,
                "text" => BinaryMode::Text,
                "without-match" => BinaryMode::WithoutMatch,
                _ => {
                    let name = ps.name;
                    let _ = writeln!(stderr, "{name}: unknown binary-files type");
                    return Err(2);
                }
            };
        }
        "--max-count" => {
            crate::search::parse_max_count_long(ps, a, inline.as_deref(), stderr)?;
        }
        "--initial-tab" => {
            crate::output::parse_initial_tab_long(ps, a, inline.as_deref(), stderr)?;
        }
        "--directories" => {
            crate::files::parse_directories_long(ps, a, inline.as_deref(), stderr)?;
        }
        "--devices" => {
            crate::files::parse_devices_long(ps, a, inline.as_deref(), stderr)?;
        }
        // Exact names only. A prefix such as `--null-d` or `--lab=L` stays unrecognized.
        "--null-data" => {
            crate::search::parse_null_data_long(ps, a, inline.as_deref(), stderr)?;
        }
        "--label" => {
            crate::output::parse_label_long(ps, a, inline.as_deref(), stderr)?;
        }
        "--line-buffered" => {
            crate::output::parse_line_buffered_long(ps, a, inline.as_deref(), stderr)?;
        }
        "--color" | "--colour" => {
            crate::output::parse_color_long(ps, a, inline.as_deref(), stderr)?;
        }
        "--include" => {
            crate::files::parse_include_long(ps, a, inline.as_deref(), stderr)?;
        }
        "--exclude-dir" => {
            crate::files::parse_exclude_dir_long(ps, a, inline.as_deref(), stderr)?;
        }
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
            'r' => {
                ps.cfg.recursive = true;
                ps.cfg.directories = DirAction::Recurse;
            }
            'R' => {
                ps.cfg.recursive = true;
                ps.cfg.follow = true;
                ps.cfg.directories = DirAction::Recurse;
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
            'z' => {
                return crate::search::parse_null_data_short(ps, a, None, stderr);
            }
            'a' => ps.cfg.binary = BinaryMode::Text,
            // `-U` is a no-op on Unix. It does not strip CR, and the cluster continues.
            'U' => {}

            'I' => ps.cfg.binary = BinaryMode::WithoutMatch,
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
            'm' => {
                crate::search::parse_max_count_short(ps, a, None, stderr)?;
                break;
            }
            'T' => {
                crate::output::parse_initial_tab_short(ps, a, None, stderr)?;
            }
            'd' => {
                crate::files::parse_directories_short(ps, a, None, stderr)?;
                break;
            }
            'D' => {
                crate::files::parse_devices_short(ps, a, None, stderr)?;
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

pub(crate) fn short_val(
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

pub(crate) fn need_val(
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

/// GNU's missing-argument text for this option is not the short-option form.
fn need_binary_files(
    inline: Option<String>,
    ps: &mut Parse<'_>,
    stderr: &mut dyn Write,
) -> Result<String, i32> {
    if let Some(v) = inline {
        return Ok(v);
    }
    if ps.i + 1 >= ps.args.len() {
        let name = ps.name;
        let _ = writeln!(
            stderr,
            "{name}: option '--binary-files' requires an argument"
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

pub(crate) fn usage(name: &str, stderr: &mut dyn Write) -> i32 {
    let _ = writeln!(stderr, "Usage: {name} [OPTION]... PATTERNS [FILE]...");
    let _ = writeln!(stderr, "Try '{name} --help' for more information.");
    2
}

pub(crate) fn bad_opt(name: &str, opt: &str, stderr: &mut dyn Write) -> i32 {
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

fn compile_patterns(
    cfg: &Cfg,
    name: &str,
    stderr: &mut dyn Write,
) -> Result<Vec<regex::Regex>, i32> {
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

pub(crate) fn lines_from(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split_inclusive('\n')
        .map(|line| line.strip_suffix('\n').unwrap_or(line).to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn run_grep_bytes(args: &[&str], stdin: &[u8]) -> (i32, Vec<u8>, Vec<u8>) {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let mut input = Cursor::new(stdin);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = drive(&owned, &mut input, &mut out, &mut err);
        (code, out, err)
    }

    #[test]
    fn dash_u_is_accepted_and_keeps_cr() {
        let (code, out, err) = run_grep_bytes(&["grep", "-U", "a"], b"a\r\nb\r\n");
        assert_eq!(
            (code, out.as_slice(), err.as_slice()),
            (0, b"a\r\n".as_slice(), b"" as &[u8])
        );
    }

    #[test]
    fn long_binary_is_accepted_and_keeps_cr() {
        let (code, out, err) = run_grep_bytes(&["grep", "--binary", "a"], b"a\r\nb\r\n");
        assert_eq!(
            (code, out.as_slice(), err.as_slice()),
            (0, b"a\r\n".as_slice(), b"" as &[u8])
        );
    }

    #[test]
    fn dash_u_inside_cluster() {
        let (code, out, err) = run_grep_bytes(&["grep", "-Ux", "a."], b"a\r\n");
        assert_eq!(
            (code, out.as_slice(), err.as_slice()),
            (0, b"a\r\n".as_slice(), b"" as &[u8])
        );
    }

    #[test]
    fn long_binary_rejects_argument() {
        let (code, out, err) = run_grep_bytes(&["grep", "--binary=x", "a"], b"a\r\n");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"grep: option '--binary' doesn't allow an argument\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
        );
    }

    #[test]
    fn binary_files_still_parsed() {
        let (code, out, err) = run_grep_bytes(&["grep", "--binary-files=text", "foo"], b"foo\n");
        assert_eq!(
            (code, out.as_slice(), err.as_slice()),
            (0, b"foo\n".as_slice(), b"" as &[u8])
        );
    }

    #[test]
    fn dash_u_without_pattern_prints_usage() {
        let (code, out, err) = run_grep_bytes(&["grep", "-U"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
        );
    }
}
