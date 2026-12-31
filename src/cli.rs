use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::process;

use crate::files::{Job, os_message, report_io, visit};
use crate::regex;

fn program_name(args: &[OsString]) -> String {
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
    pub(crate) text: Vec<u8>,
    /// Set for `-f` / `--file`: the file name and a 1-based line number.
    pub(crate) from_file: Option<(OsString, u32)>,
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
    pub(crate) files: Vec<OsString>,
    /// `files` is the `.` that a recursive search without a file operand reads.
    pub(crate) implicit_dot: bool,
    /// Globs from `--exclude` and `--exclude-from`, kept as separate strings.
    pub(crate) excludes: Vec<Vec<u8>>,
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
    /// The locale uses UTF-8. Otherwise each byte is a character.
    pub(crate) utf8: bool,
    /// `-D read`. The default skips devices that `-r` finds below a directory.
    pub(crate) devices_read: bool,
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
    /// `-D skip`. See `devices_read` for the default.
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
    /// A line was selected, so context from here on is set apart from it,
    /// even when it comes from another file.
    pub(crate) group_open: bool,
}

pub(crate) fn dispatch(args: &[OsString]) -> i32 {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = Stdout {
        inner: stdout.lock(),
        prog: program_name(args),
    };
    let stderr = io::stderr();
    let mut err = stderr.lock();
    let code = drive_in(utf8_locale(), args, &mut input, &mut output, &mut err);
    // `--help` and `-lZ` leave an unfinished line behind, and its write can fail too.
    let _ = output.flush();
    code
}

/// Whether the locale uses UTF-8, going by the variables `setlocale` looks at.
/// shortcut: a locale that is not installed counts too, where GNU falls back
/// to the C locale. Asking the system needs `unsafe` or a dependency.
fn utf8_locale() -> bool {
    let name = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    is_utf8_name(&name.to_string_lossy())
}

/// `de_DE.UTF-8`, `C.utf8` and `en_US.UTF-8@euro`, but not `de_DE`.
fn is_utf8_name(locale: &str) -> bool {
    let codeset = locale.split_once('.').map_or("", |(_, rest)| rest);
    let codeset = codeset.split('@').next().unwrap_or_default();
    codeset.eq_ignore_ascii_case("utf-8") || codeset.eq_ignore_ascii_case("utf8")
}

/// The C locale, whatever the tests run in.
#[cfg(test)]
pub(crate) fn drive<S: AsRef<OsStr>>(
    args: &[S],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    drive_in(false, args, stdin, stdout, stderr)
}

pub(crate) fn drive_in<S: AsRef<OsStr>>(
    utf8: bool,
    args: &[S],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let args: Vec<OsString> = args.iter().map(|a| a.as_ref().to_owned()).collect();
    let name = program_name(&args);
    let mut cfg = match parse_args(&args, &name, stdin, stdout, stderr) {
        Ok(cfg) => cfg,
        Err(code) => return code,
    };
    cfg.utf8 = utf8;
    if utf8 && cfg.fixed && (cfg.ignore_case || cfg.whole_word) {
        quote_patterns(&mut cfg);
    }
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
        group_open: false,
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
    // `-m0`, an empty pattern list, and `-v ''` are decided without opening
    // operands. `-L` still names each operand. `-q` exits 0 when a line was
    // selected, even if another operand failed.
    if !skip_operands(&cfg) {
        for file in &files {
            if job.cfg.quiet && job.run.matched {
                break;
            }
            visit(&mut job, Path::new(file), true, show_operands);
        }
    }
    if cfg.quiet && run.matched {
        0
    } else if run.had_error {
        2
    } else if run.matched {
        0
    } else {
        1
    }
}

/// Standard output. As in GNU, the first failed write ends the program.
struct Stdout<'a> {
    inner: io::StdoutLock<'a>,
    prog: String,
}

impl Stdout<'_> {
    fn check<T>(&self, result: io::Result<T>) -> io::Result<T> {
        if let Err(err) = &result {
            // GNU dies of SIGPIPE, which a shell reports as 128 + 13. Rust ignores that signal.
            if err.kind() == io::ErrorKind::BrokenPipe {
                process::exit(141);
            }
            eprintln!("{}: write error: {}", self.prog, os_message(err));
            process::exit(2);
        }
        result
    }
}

impl Write for Stdout<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let result = self.inner.write(buf);
        self.check(result)
    }

    /// Not the default, which would need two system calls for each line.
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let result = self.inner.write_all(buf);
        self.check(result)
    }

    fn flush(&mut self) -> io::Result<()> {
        let result = self.inner.flush();
        self.check(result)
    }
}

fn skip_operands(cfg: &Cfg) -> bool {
    if cfg.files_without_match && !cfg.quiet {
        return false;
    }
    if cfg.max_count == Some(0) {
        return true;
    }
    if cfg.patterns.is_empty() {
        // Without any pattern `-v` selects every line.
        return !cfg.invert;
    }
    cfg.invert
        && !cfg.whole_line
        && !cfg.whole_word
        && cfg.patterns.iter().all(|pat| pat.text.is_empty())
}

fn parse_args(
    args: &[OsString],
    name: &str,
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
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
        utf8: false,
        devices_read: false,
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
        implicit_dot: false,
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
        matcher: None,
        info: None,
    };
    while ps.i < ps.args.len() {
        let a = ps.args[ps.i].clone();
        if !ps.options_done && a == "--" {
            ps.options_done = true;
            ps.i += 1;
            continue;
        }
        let raw = a.as_bytes();
        if !ps.options_done && raw.starts_with(b"--") {
            parse_long(&a, &mut ps, stdin, stderr)?;
        } else if !ps.options_done && raw.starts_with(b"-") && a != "-" {
            parse_short(&a, &mut ps, stdin, stderr)?;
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
        info,
        ..
    } = ps;
    // Only now, so that a bad option anywhere on the line is still an error.
    if let Some(text) = info {
        let _ = stdout.write_all(text.as_bytes());
        return Err(0);
    }
    cfg.context = ctx_before.is_some() || ctx_after.is_some() || ctx_default.is_some();
    if cfg.context {
        cfg.before = ctx_before.unwrap_or(ctx_default.unwrap_or(0));
        cfg.after = ctx_after.unwrap_or(ctx_default.unwrap_or(0));
    }
    if let Some(sep) = group_sep {
        cfg.group_sep = sep;
    }
    // Only now is it clear that no `-e` or `-f` follows the first operand.
    if !got_pattern {
        if cfg.files.is_empty() {
            return Err(usage(name, stderr));
        }
        push_pats(&mut cfg.patterns, cfg.files.remove(0).as_bytes());
    }
    if cfg.files.is_empty() {
        if cfg.recursive {
            cfg.files.push(".".into());
            cfg.implicit_dot = true;
        } else {
            cfg.files.push("-".into());
        }
    }
    Ok(cfg)
}

pub(crate) struct Parse<'a> {
    pub(crate) args: &'a [OsString],
    pub(crate) i: usize,
    pub(crate) name: &'a str,
    pub(crate) cfg: Cfg,
    /// `-e` or `-f` was given, so every operand is a file.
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
    matcher: Option<Matcher>,
    /// Text to print instead of searching. `--version` beats `--help`.
    info: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArgKind {
    None,
    Required,
    Optional,
}

/// GNU matcher index. Same name twice is fine. A different index conflicts,
/// even when both would compile with the same engine (`awk` versus `egrep`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Matcher {
    Grep,
    Egrep,
    Fgrep,
    Awk,
    Gawk,
    PosixAwk,
}

struct LongOpt {
    name: &'static str,
    kind: ArgKind,
    /// Same id means one option. A prefix is ambiguous only when two matches differ.
    id: u8,
    /// Wave-0 stub. Reject the text the user wrote, including an attached value.
    stub: bool,
}

// GNU's long option table order. Ambiguous prefixes are listed in this order.
const LONG_OPTS: &[LongOpt] = &[
    LongOpt { name: "basic-regexp", kind: ArgKind::None, id: 0, stub: false },
    LongOpt { name: "extended-regexp", kind: ArgKind::None, id: 1, stub: false },
    LongOpt { name: "fixed-regexp", kind: ArgKind::None, id: 2, stub: false },
    LongOpt { name: "fixed-strings", kind: ArgKind::None, id: 2, stub: false },
    LongOpt { name: "perl-regexp", kind: ArgKind::None, id: 3, stub: false },
    LongOpt { name: "after-context", kind: ArgKind::Required, id: 4, stub: false },
    LongOpt { name: "before-context", kind: ArgKind::Required, id: 5, stub: false },
    LongOpt { name: "binary-files", kind: ArgKind::Required, id: 6, stub: false },
    LongOpt { name: "byte-offset", kind: ArgKind::None, id: 7, stub: false },
    LongOpt { name: "context", kind: ArgKind::Required, id: 8, stub: false },
    LongOpt { name: "color", kind: ArgKind::Optional, id: 9, stub: true },
    LongOpt { name: "colour", kind: ArgKind::Optional, id: 9, stub: true },
    LongOpt { name: "count", kind: ArgKind::None, id: 10, stub: false },
    LongOpt { name: "devices", kind: ArgKind::Required, id: 11, stub: false },
    LongOpt { name: "directories", kind: ArgKind::Required, id: 12, stub: false },
    LongOpt { name: "exclude", kind: ArgKind::Required, id: 13, stub: false },
    LongOpt { name: "exclude-from", kind: ArgKind::Required, id: 14, stub: false },
    LongOpt { name: "exclude-dir", kind: ArgKind::Required, id: 15, stub: true },
    LongOpt { name: "file", kind: ArgKind::Required, id: 16, stub: false },
    LongOpt { name: "files-with-matches", kind: ArgKind::None, id: 17, stub: false },
    LongOpt { name: "files-without-match", kind: ArgKind::None, id: 18, stub: false },
    LongOpt { name: "group-separator", kind: ArgKind::Required, id: 19, stub: false },
    LongOpt { name: "help", kind: ArgKind::None, id: 20, stub: false },
    LongOpt { name: "include", kind: ArgKind::Required, id: 21, stub: true },
    LongOpt { name: "ignore-case", kind: ArgKind::None, id: 22, stub: false },
    LongOpt { name: "no-ignore-case", kind: ArgKind::None, id: 23, stub: false },
    LongOpt { name: "initial-tab", kind: ArgKind::None, id: 24, stub: false },
    LongOpt { name: "label", kind: ArgKind::Required, id: 25, stub: true },
    LongOpt { name: "line-buffered", kind: ArgKind::None, id: 26, stub: true },
    LongOpt { name: "line-number", kind: ArgKind::None, id: 27, stub: false },
    LongOpt { name: "line-regexp", kind: ArgKind::None, id: 28, stub: false },
    LongOpt { name: "max-count", kind: ArgKind::Required, id: 29, stub: false },
    LongOpt { name: "no-filename", kind: ArgKind::None, id: 30, stub: false },
    LongOpt { name: "no-group-separator", kind: ArgKind::None, id: 31, stub: false },
    LongOpt { name: "no-messages", kind: ArgKind::None, id: 32, stub: false },
    LongOpt { name: "null", kind: ArgKind::None, id: 33, stub: false },
    LongOpt { name: "null-data", kind: ArgKind::None, id: 34, stub: true },
    LongOpt { name: "only-matching", kind: ArgKind::None, id: 35, stub: false },
    LongOpt { name: "quiet", kind: ArgKind::None, id: 36, stub: false },
    LongOpt { name: "recursive", kind: ArgKind::None, id: 37, stub: false },
    LongOpt { name: "dereference-recursive", kind: ArgKind::None, id: 38, stub: false },
    LongOpt { name: "regexp", kind: ArgKind::Required, id: 39, stub: false },
    LongOpt { name: "invert-match", kind: ArgKind::None, id: 40, stub: false },
    LongOpt { name: "silent", kind: ArgKind::None, id: 36, stub: false },
    LongOpt { name: "text", kind: ArgKind::None, id: 41, stub: false },
    LongOpt { name: "binary", kind: ArgKind::None, id: 42, stub: false },
    LongOpt { name: "version", kind: ArgKind::None, id: 43, stub: false },
    LongOpt { name: "with-filename", kind: ArgKind::None, id: 44, stub: false },
    LongOpt { name: "word-regexp", kind: ArgKind::None, id: 45, stub: false },
];

enum LongHit<'a> {
    One(&'a LongOpt),
    Ambiguous(Vec<&'a LongOpt>),
    Unknown,
}

fn resolve_long(body: &str) -> LongHit<'static> {
    if body.is_empty() {
        return LongHit::Unknown;
    }
    for opt in LONG_OPTS {
        if opt.name == body {
            return LongHit::One(opt);
        }
    }
    let mut hits: Vec<&LongOpt> = Vec::new();
    for opt in LONG_OPTS {
        if opt.name.starts_with(body) {
            hits.push(opt);
        }
    }
    let Some(first) = hits.first().copied() else {
        return LongHit::Unknown;
    };
    let mut listed = vec![first];
    for opt in hits.into_iter().skip(1) {
        if opt.id != first.id {
            listed.push(opt);
        }
    }
    if listed.len() == 1 {
        LongHit::One(first)
    } else {
        LongHit::Ambiguous(listed)
    }
}

fn ambiguous_opt(name: &str, written: &str, opts: &[&LongOpt], stderr: &mut dyn Write) -> i32 {
    let mut list = String::new();
    for (i, opt) in opts.iter().enumerate() {
        if i > 0 {
            list.push(' ');
        }
        list.push_str("'--");
        list.push_str(opt.name);
        list.push('\'');
    }
    let _ = writeln!(
        stderr,
        "{name}: option '{written}' is ambiguous; possibilities: {list}"
    );
    usage(name, stderr)
}

fn unknown_long(name: &str, opt: &str, stderr: &mut dyn Write) -> i32 {
    let _ = writeln!(stderr, "{name}: unrecognized option '{opt}'");
    usage(name, stderr)
}

fn denies_argument(name: &str, canonical: &str, stderr: &mut dyn Write) -> i32 {
    let _ = writeln!(
        stderr,
        "{name}: option '--{canonical}' doesn't allow an argument"
    );
    usage(name, stderr)
}

fn perl_unsupported(name: &str, stderr: &mut dyn Write) -> i32 {
    let _ = writeln!(
        stderr,
        "{name}: Perl matching not supported in a --disable-perl-regexp build"
    );
    2
}

fn set_matcher(ps: &mut Parse<'_>, kind: Matcher, stderr: &mut dyn Write) -> Result<(), i32> {
    if let Some(prev) = ps.matcher
        && prev != kind
    {
        let name = ps.name;
        let _ = writeln!(stderr, "{name}: conflicting matchers specified");
        return Err(2);
    }
    ps.matcher = Some(kind);
    match kind {
        // `fgrep` is fixed strings. `awk`, `gawk`, and `posixawk` use `|` as
        // alternation; this engine's extended syntax is the closest match.
        Matcher::Grep => {
            ps.cfg.extended = false;
            ps.cfg.fixed = false;
        }
        Matcher::Egrep | Matcher::Awk | Matcher::Gawk | Matcher::PosixAwk => {
            ps.cfg.extended = true;
            ps.cfg.fixed = false;
        }
        Matcher::Fgrep => {
            ps.cfg.fixed = true;
            ps.cfg.extended = false;
        }
    }
    Ok(())
}

fn apply_matcher_name(ps: &mut Parse<'_>, raw: &str, stderr: &mut dyn Write) -> Result<(), i32> {
    let kind = match raw {
        "grep" => Matcher::Grep,
        "egrep" => Matcher::Egrep,
        "fgrep" => Matcher::Fgrep,
        "awk" => Matcher::Awk,
        "gawk" => Matcher::Gawk,
        "posixawk" => Matcher::PosixAwk,
        _ => {
            let name = ps.name;
            let _ = writeln!(stderr, "{name}: invalid matcher {raw}");
            return Err(2);
        }
    };
    set_matcher(ps, kind, stderr)
}

fn parse_long(
    raw: &OsStr,
    ps: &mut Parse<'_>,
    stdin: &mut dyn Read,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let a = &*raw.to_string_lossy();
    let mut parts = raw.as_bytes()[2..].splitn(2, |&b| b == b'=');
    let body = &*parts.next().map(String::from_utf8_lossy).unwrap_or_default();
    // The bytes as given, and as text for the options that take a word.
    let value = parts.next().map(|v| OsStr::from_bytes(v).to_owned());
    let inline = value.as_ref().map(|v| v.to_string_lossy());
    let opt = match resolve_long(body) {
        LongHit::Unknown => return Err(unknown_long(ps.name, a, stderr)),
        LongHit::Ambiguous(opts) => {
            return Err(ambiguous_opt(ps.name, &format!("--{body}"), &opts, stderr));
        }
        LongHit::One(opt) => opt,
    };
    if inline.is_some() && opt.kind == ArgKind::None && !opt.stub {
        return Err(denies_argument(ps.name, opt.name, stderr));
    }
    match opt.name {
        "help" => {
            ps.info.get_or_insert(help_text());
        }
        "version" => ps.info = Some(version_text()),
        "exclude-from" => {
            let path = need_val(value, ps, "exclude-from", stderr)?;
            let lines = read_list_once(&path, ps.name, stdin, stderr)?;
            ps.cfg.excludes.extend(lines);
        }
        "exclude" => {
            let pat = need_val(value, ps, "exclude", stderr)?;
            push_patterns(&mut ps.cfg.excludes, pat.as_bytes());
        }
        "regexp" => {
            let pat = need_val(value, ps, "regexp", stderr)?;
            push_pats(&mut ps.cfg.patterns, pat.as_bytes());
            ps.got_pattern = true;
        }
        "file" => {
            let path = need_val(value, ps, "file", stderr)?;
            let lines = read_list_once(&path, ps.name, stdin, stderr)?;
            push_file_pats(&mut ps.cfg.patterns, &path, lines);
            ps.got_pattern = true;
        }
        "fixed-strings" | "fixed-regexp" => set_matcher(ps, Matcher::Fgrep, stderr)?,
        "extended-regexp" => set_matcher(ps, Matcher::Egrep, stderr)?,
        "basic-regexp" => set_matcher(ps, Matcher::Grep, stderr)?,
        "perl-regexp" => return Err(perl_unsupported(ps.name, stderr)),
        "ignore-case" => ps.cfg.ignore_case = true,
        "no-ignore-case" => ps.cfg.ignore_case = false,
        "invert-match" => ps.cfg.invert = true,
        "count" => ps.cfg.count = true,
        "line-number" => ps.cfg.line_number = true,
        "only-matching" => ps.cfg.only_matching = true,
        "byte-offset" => ps.cfg.byte_offset = true,
        "after-context" => {
            let v = need_val(value, ps, "after-context", stderr)?;
            ps.ctx_after = Some(context_num(ps.name, &v, stderr)?);
        }
        "before-context" => {
            let v = need_val(value, ps, "before-context", stderr)?;
            ps.ctx_before = Some(context_num(ps.name, &v, stderr)?);
        }
        "context" => {
            let v = need_val(value, ps, "context", stderr)?;
            ps.ctx_default = Some(context_num(ps.name, &v, stderr)?);
        }
        "group-separator" => {
            let v = need_val(value, ps, "group-separator", stderr)?;
            ps.group_sep = Some(Some(v.into_vec()));
        }
        "no-group-separator" => ps.group_sep = Some(None),
        "word-regexp" => ps.cfg.whole_word = true,
        "line-regexp" => ps.cfg.whole_line = true,
        "with-filename" => ps.cfg.filename = Some(true),
        "no-filename" => ps.cfg.filename = Some(false),
        "recursive" => {
            ps.cfg.recursive = true;
            // Unread until `-d` lands. Recording Recurse lets the later flag win.
            ps.cfg.directories = DirAction::Recurse;
        }
        "dereference-recursive" => {
            ps.cfg.recursive = true;
            ps.cfg.follow = true;
            ps.cfg.directories = DirAction::Recurse;
        }
        "quiet" | "silent" => ps.cfg.quiet = true,
        "no-messages" => ps.cfg.no_messages = true,
        "files-with-matches" => {
            ps.cfg.files_with_matches = true;
            ps.cfg.files_without_match = false;
        }
        "files-without-match" => {
            ps.cfg.files_without_match = true;
            ps.cfg.files_with_matches = false;
        }
        "null" => ps.cfg.null_names = true,
        "text" => ps.cfg.binary = BinaryMode::Text,
        // An attached value is rejected before this arm. `--binar` is ambiguous.
        "binary" => {}
        "binary-files" => {
            let v = need_binary_files(value, ps, stderr)?;
            ps.cfg.binary = match &*v.to_string_lossy() {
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
        "max-count" => {
            crate::search::parse_max_count_long(ps, a, inline.as_deref(), stderr)?;
        }
        "initial-tab" => {
            crate::output::parse_initial_tab_long(ps, a, inline.as_deref(), stderr)?;
        }
        "directories" => {
            crate::files::parse_directories_long(ps, a, inline.as_deref(), stderr)?;
        }
        "devices" => {
            crate::files::parse_devices_long(ps, a, inline.as_deref(), stderr)?;
        }
        // Stubs still reject the text the user wrote, including a unique prefix.
        "null-data" => {
            crate::search::parse_null_data_long(ps, a, inline.as_deref(), stderr)?;
        }
        "label" => {
            crate::output::parse_label_long(ps, a, inline.as_deref(), stderr)?;
        }
        "line-buffered" => {
            crate::output::parse_line_buffered_long(ps, a, inline.as_deref(), stderr)?;
        }
        "color" | "colour" => {
            crate::output::parse_color_long(ps, a, inline.as_deref(), stderr)?;
        }
        "include" => {
            crate::files::parse_include_long(ps, a, inline.as_deref(), stderr)?;
        }
        "exclude-dir" => {
            crate::files::parse_exclude_dir_long(ps, a, inline.as_deref(), stderr)?;
        }
        _ => return Err(unknown_long(ps.name, a, stderr)),
    }
    Ok(())
}

fn parse_short(
    raw: &OsStr,
    ps: &mut Parse<'_>,
    stdin: &mut dyn Read,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let a = &*raw.to_string_lossy();
    // One `char` per byte. `short_val` turns them back into the same bytes.
    let chars: Vec<char> = raw.as_bytes()[1..].iter().map(|&b| b.into()).collect();
    let mut k = 0;
    while k < chars.len() {
        match chars[k] {
            'E' => set_matcher(ps, Matcher::Egrep, stderr)?,
            'F' => set_matcher(ps, Matcher::Fgrep, stderr)?,
            'G' => set_matcher(ps, Matcher::Grep, stderr)?,
            'P' => return Err(perl_unsupported(ps.name, stderr)),
            'X' => {
                let raw = short_val(&chars, k, ps, "X", stderr)?;
                apply_matcher_name(ps, &raw.to_string_lossy(), stderr)?;
                break;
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
            // Success must keep scanning the cluster (`-za` is `-z -a`).
            // The stub still returns an error until `-z` is implemented.
            'z' => {
                crate::search::parse_null_data_short(ps, a, None, stderr)?;
            }
            'a' => ps.cfg.binary = BinaryMode::Text,
            'V' => ps.info = Some(version_text()),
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
                push_pats(&mut ps.cfg.patterns, pat.as_bytes());
                ps.got_pattern = true;
                break;
            }
            'f' => {
                let path = short_val(&chars, k, ps, "f", stderr)?;
                let lines = read_list_once(&path, ps.name, stdin, stderr)?;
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
            // This build's unknown short option is the usage lines only.
            _ => return Err(usage(ps.name, stderr)),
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
) -> Result<OsString, i32> {
    let rest: Vec<u8> = chars[k + 1..].iter().map(|&c| c as u8).collect();
    if rest.is_empty() {
        need_val(None, ps, opt, stderr)
    } else {
        Ok(OsString::from_vec(rest))
    }
}

pub(crate) fn need_val(
    inline: Option<OsString>,
    ps: &mut Parse<'_>,
    opt: &str,
    stderr: &mut dyn Write,
) -> Result<OsString, i32> {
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
    inline: Option<OsString>,
    ps: &mut Parse<'_>,
    stderr: &mut dyn Write,
) -> Result<OsString, i32> {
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

fn context_num(name: &str, raw: &OsStr, stderr: &mut dyn Write) -> Result<u64, i32> {
    let raw = raw.to_string_lossy();
    match decimal(&raw) {
        Some((false, n) | (true, n @ 0)) => Ok(n),
        _ => {
            let _ = writeln!(stderr, "{name}: {raw}: invalid context length argument");
            Err(2)
        }
    }
}

/// A number the way `strtoimax` reads it: white space, a sign, then digits.
/// Returns whether it is negative, and its size, at most `u64::MAX`.
pub(crate) fn decimal(raw: &str) -> Option<(bool, u64)> {
    let text = raw.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((negative, digits.parse().unwrap_or(u64::MAX)))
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

fn push_pats(dst: &mut Vec<Pat>, raw: &[u8]) {
    dst.extend(raw.split(|&b| b == b'\n').map(|text| Pat {
        text: text.to_vec(),
        from_file: None,
    }));
}

fn push_file_pats(dst: &mut Vec<Pat>, path: &OsStr, lines: Vec<Vec<u8>>) {
    for (n, text) in lines.into_iter().enumerate() {
        dst.push(Pat {
            text,
            from_file: Some((path.to_owned(), (n as u32) + 1)),
        });
    }
}

/// Turns `-F` strings into basic regular expressions. The `-F` search compares
/// bytes, which is too simple for `-i` and `-w` in a UTF-8 locale.
fn quote_patterns(cfg: &mut Cfg) {
    cfg.fixed = false;
    for pat in &mut cfg.patterns {
        let mut quoted = Vec::new();
        for &b in &pat.text {
            if br"\[.*^$".contains(&b) {
                quoted.push(b'\\');
            }
            quoted.push(b);
        }
        pat.text = quoted;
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
        match regex::compile_in(&pat.text, cfg.extended, cfg.utf8) {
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
        // A second `-f` file that repeats a bad pattern is not reported again.
        let mut reported: Vec<&[u8]> = Vec::new();
        for (pat, err) in &errors {
            if reported.contains(&pat.text.as_slice()) {
                continue;
            }
            reported.push(pat.text.as_slice());
            for w in &err.warnings {
                let _ = writeln!(stderr, "{name}: warning: {}", w.message());
            }
            if err.message == "stack overflow" {
                let _ = writeln!(stderr, "{name}: stack overflow");
            } else if let Some((file, line)) = &pat.from_file {
                let _ = write!(stderr, "{name}: ");
                let _ = stderr.write_all(file.as_bytes());
                let _ = writeln!(stderr, ":{line}: {}", err.message);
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

/// A newline separates patterns. Text that ends in a newline gains one empty
/// pattern, which matches every line.
fn push_patterns(dst: &mut Vec<Vec<u8>>, raw: &[u8]) {
    dst.extend(raw.split(|&b| b == b'\n').map(<[u8]>::to_vec));
}

/// Read every byte of `path` exactly once. `-` is stdin and is not reopened.
fn read_list_once(
    path: &OsStr,
    name: &str,
    stdin: &mut dyn Read,
    stderr: &mut dyn Write,
) -> Result<Vec<Vec<u8>>, i32> {
    let mut buf = Vec::new();
    let read = if path == "-" {
        stdin.read_to_end(&mut buf)
    } else {
        match File::open(path) {
            Ok(mut file) => file.read_to_end(&mut buf),
            Err(err) => {
                report_io(name, path, &err, false, stderr);
                return Err(2);
            }
        }
    };
    if let Err(err) = read {
        report_io(name, path, &err, false, stderr);
        return Err(2);
    }
    Ok(lines_from(&buf))
}

pub(crate) fn lines_from(text: &[u8]) -> Vec<Vec<u8>> {
    text.split_inclusive(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\n").unwrap_or(line).to_vec())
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

    fn run_raw(args: &[&[u8]], stdin: &[u8]) -> (i32, Vec<u8>, Vec<u8>) {
        let args: Vec<&OsStr> = args.iter().map(|a| OsStr::from_bytes(a)).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = drive(&args, &mut Cursor::new(stdin), &mut out, &mut err);
        (code, out, err)
    }

    #[test]
    fn bytes_that_are_not_utf8_survive() {
        let dir = std::env::temp_dir().join(format!("grep-rs-raw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(OsStr::from_bytes(b"n\x81"));
        let pats = dir.join("pats");
        std::fs::write(&file, b"a\x81b\nc\n").unwrap();
        std::fs::write(&pats, b"\x81\n").unwrap();
        let (file, pats) = (file.as_os_str().as_bytes(), pats.as_os_str().as_bytes());
        let stdin = b"a\x81b\nc\n";

        let hits: [&[&[u8]]; 7] = [
            &[b"grep", b"\x81"],
            &[b"grep", b"[\x80-\x82]"],
            &[b"grep", b"-F", b"-e\x81"],
            &[b"grep", b"--regexp=\x81b"],
            &[b"grep", b"-f", pats],
            &[b"grep", b"-Ff", pats],
            &[b"grep", b"-h", b"a.b", file],
        ];
        for args in hits {
            let (code, out, err) = run_raw(args, stdin);
            assert_eq!((code, out.as_slice()), (0, b"a\x81b\n".as_slice()), "{args:?} {err:?}");
        }
        let (code, out, _) = run_raw(&[b"grep", b"-l", b"c", file], b"");
        assert_eq!((code, out), (0, [file, b"\n"].concat()));
        let (code, out, _) = run_raw(&[b"grep", b"-Hc", b"c", file], b"");
        assert_eq!((code, out), (0, [file, b":1\n"].concat()));
        let (code, _, err) = run_raw(&[b"grep", b"x", b"no\xff"], b"");
        let want = b"grep: no\xff: No such file or directory\n";
        assert_eq!((code, err.as_slice()), (2, want.as_slice()));
        let glob = [b"--exclude=*".as_slice(), b"\x81"].concat();
        let (code, out, _) = run_raw(&[b"grep", &glob, b"c", file], b"");
        assert_eq!((code, out.as_slice()), (1, b"".as_slice()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn help_and_version_are_options_only_where_options_are() {
        for word in ["--help", "--version", "-V"] {
            let line = format!("{word}\n");
            for args in [vec!["grep", "-e", word], vec!["grep", "--", word]] {
                let (code, out, _) = run_grep_bytes(&args, line.as_bytes());
                assert_eq!((code, out.as_slice()), (0, line.as_bytes()), "{args:?}");
            }
        }
        assert_eq!(run_grep_bytes(&["grep", "x", "--help"], b"").1, help_text().as_bytes());
        let (code, out, _) = run_grep_bytes(&["grep", "--help", "-V"], b"");
        assert_eq!((code, out.as_slice()), (0, version_text().as_bytes()));
        let (code, out, _) = run_grep_bytes(&["grep", "-V", "--no-such-option"], b"");
        assert_eq!((code, out.as_slice()), (2, b"".as_slice()));
    }

    #[test]
    fn a_file_may_come_before_the_pattern_option() {
        let path = std::env::temp_dir().join(format!("grep-rs-operand-{}", std::process::id()));
        std::fs::write(&path, "foo\nbar\n").unwrap();
        let file = path.to_str().unwrap();
        for args in [["grep", file, "-e", "foo"], ["grep", "foo", file, "-s"]] {
            assert_eq!(run_grep_bytes(&args, b"").1, b"foo\n", "{args:?}");
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(run_grep_bytes(&["grep", "-c"], b"").0, 2);
    }

    #[test]
    fn numbers_may_have_white_space_and_a_sign() {
        let abc = b"a\nb\nc\n";
        for number in [" 1", "+1", "\t+01"] {
            assert_eq!(run_grep_bytes(&["grep", "-A", number, "a"], abc).1, b"a\nb\n");
            assert_eq!(run_grep_bytes(&["grep", "-m", number, "."], abc).1, b"a\n");
        }
        assert_eq!(run_grep_bytes(&["grep", "-C", "-0", "b"], abc).1, b"b\n");
        assert_eq!(run_grep_bytes(&["grep", "-m", " -1", "."], abc).1, abc);
        for number in ["", "+", "1 ", "- 1", "-1", "1k", "++1"] {
            assert_eq!(run_grep_bytes(&["grep", "-A", number, "a"], abc).0, 2, "{number:?}");
        }
    }

    #[test]
    fn utf8_locales_are_recognized_by_name() {
        for name in ["de_DE.UTF-8", "C.utf8", "en_US.UTF-8@euro"] {
            assert!(is_utf8_name(name), "{name}");
        }
        for name in ["", "C", "POSIX", "de_DE", "de_DE.ISO-8859-15@euro", "UTF-8"] {
            assert!(!is_utf8_name(name), "{name}");
        }
    }

    fn run_utf8(args: &[&str], stdin: &[u8]) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = drive_in(true, args, &mut Cursor::new(stdin), &mut out, &mut err);
        let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
        (code, text(&out), text(&err))
    }

    #[test]
    fn characters_are_whole_in_a_utf8_locale() {
        for (args, text, want) in [
            (&["grep", "Gr.\u{df}e"][..], "Gr\u{fc}\u{df}e\n", "Gr\u{fc}\u{df}e\n"),
            (&["grep", "-o", "."], "\u{fc}\u{20ac}\n", "\u{fc}\n\u{20ac}\n"),
            (&["grep", "-oE", "\u{fc}+"], "a\u{fc}\u{fc}b\n", "\u{fc}\u{fc}\n"),
            (&["grep", "-ob", "[^a]"], "a\u{fc}\n", "1:\u{fc}\n"),
            (&["grep", "-o", "[\u{e4}-\u{f6}]"], "\u{fc}\u{e9}\n", "\u{e9}\n"),
            (&["grep", "-o", "[[:alpha:]]*"], "\u{e9}t\u{e9} 1\n", "\u{e9}t\u{e9}\n"),
            (&["grep", "-oE", r"(.)\1"], "a\u{fc}\u{fc}\n", "\u{fc}\u{fc}\n"),
            // A letter next to the match keeps it from being a word.
            (&["grep", "-w", "a"], "\u{fc}a\na \u{fc}\n", "a \u{fc}\n"),
            (&["grep", "-ow", "a"], "\u{b2}a\n", "a\n"),
        ] {
            assert_eq!(run_utf8(args, text.as_bytes()).1, want, "{args:?}");
        }
        // The C locale still counts bytes.
        assert_eq!(run_grep_bytes(&["grep", "-c", "^..$"], "\u{fc}\n".as_bytes()).1, b"1\n");
    }

    #[test]
    fn ignore_case_knows_other_letters() {
        for (pattern, text) in [
            ("\u{fc}ber", "\u{dc}BER\n"),
            ("\u{3c3}", "\u{3c2}\n"),
            ("s", "\u{17f}\n"),
            ("fix", "f\u{131}x\n"),
            // Without `i` and `s` the search may compare bytes.
            ("gro\u{df}", "GRO\u{df}\n"),
            ("foo", "a\u{fc}FOO\n"),
            ("[\u{dc}]", "\u{fc}\n"),
            ("\\(\u{fc}\\)\\1", "\u{fc}\u{dc}\n"),
        ] {
            assert_eq!(run_utf8(&["grep", "-i", pattern], text.as_bytes()).1, text);
        }
        assert_eq!(run_utf8(&["grep", "-iF", "*\u{dc}"], "*\u{fc}\n".as_bytes()).0, 0);
        // With `-i`, `[:upper:]` and `[:lower:]` take every letter.
        for pattern in ["[[:upper:]]", "[[:lower:]]", "[x[:upper:]]"] {
            let args = ["grep", "-oi", pattern];
            let text = "\u{df}1a\u{65e5}\u{b2}\n".as_bytes();
            let out = run_utf8(&args, text).1;
            assert_eq!(out, "\u{df}\na\n\u{65e5}\n", "{pattern}");
        }
        // `\u{df}` has no single uppercase letter, and the Kelvin sign is not a `k`.
        assert_eq!(run_utf8(&["grep", "-i", "ss"], "\u{df}\n".as_bytes()).0, 1);
        assert_eq!(run_utf8(&["grep", "-i", "k"], "\u{212a}\n".as_bytes()).0, 1);
    }

    #[test]
    fn lines_that_are_not_utf8_are_left_out() {
        let message = "grep: (standard input): binary file matches\n";
        let text = b"a\n\xffa\nb\na\n";
        let got = run_utf8(&["grep", "a"], text);
        assert_eq!(got, (0, "a\na\n".into(), message.into()));
        let got = run_utf8(&["grep", "-n", "-A1", "a"], text);
        assert_eq!(got, (0, "1:a\n--\n4:a\n".into(), message.into()));
        // A line that is left out ends its group, and `--` stands where GNU puts it.
        for (options, text, want) in [
            ("-nA2", &b"a\n\xffc\nc\nc\na\n"[..], "1:a\n--\n5:a\n"),
            ("-nC1", b"\xffa\na\n", "2:a\n"),
            ("-nC2", b"a\n\xffa\n\xffa\na\n", "1:a\n4:a\n"),
            ("-nvB1", b"c\n\xffb\n\xffa\nc\n", "1:c\n--\n4:c\n"),
        ] {
            assert_eq!(run_utf8(&["grep", options, "a"], text).1, want, "{options}");
        }
        assert_eq!(run_utf8(&["grep", "-I", "a"], text), (0, "a\na\n".into(), String::new()));
        assert_eq!(run_utf8(&["grep", "-c", "a"], text).1, "3\n");
        assert_eq!(run_grep_bytes(&["grep", "a"], text).1, b"a\n\xffa\na\n");
        // No character, so nothing that stands for one matches it.
        for pattern in [".", "[^x]", r"\W"] {
            assert_eq!(run_utf8(&["grep", "-a", pattern], b"\xff\n").0, 1, "{pattern}");
        }
    }

    #[test]
    fn dash_s_still_names_an_unreadable_pattern_file() {
        for option in ["-f", "--exclude-from"] {
            let (code, _, err) = run_grep_bytes(&["grep", "-s", option, "no-such", "a"], b"");
            assert_eq!(code, 2);
            assert_eq!(err, b"grep: no-such: No such file or directory\n");
        }
    }

    #[test]
    fn dash_u_without_pattern_prints_usage() {
        let (code, out, err) = run_grep_bytes(&["grep", "-U"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(err, usage_bytes());
    }

    fn usage_bytes() -> &'static [u8] {
        b"Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
    }

    fn err_text(err: &[u8]) -> String {
        String::from_utf8_lossy(err).into_owned()
    }

    #[test]
    fn long_option_unique_prefix_is_accepted() {
        let (code, out, err) = run_grep_bytes(&["grep", "--coun", "a"], b"a\nb\na\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert!(err.is_empty(), "{}", err_text(&err));
        assert_eq!(out, b"2\n");

        let (code, out, err) = run_grep_bytes(&["grep", "-i", "--no-i", "foo"], b"FOO\nfoo\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"foo\n");

        let (code, out, err) =
            run_grep_bytes(&["grep", "--group=XYZ", "-A1", "a"], b"a\nb\nc\na\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"a\nb\nXYZ\na\n");

        let (code, out, err) = run_grep_bytes(&["grep", "--no-gr", "-A1", "a"], b"a\nb\nc\na\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"a\nb\na\n");

        let (code, out, err) = run_grep_bytes(&["grep", "--ver"], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert_eq!(out, version_text().as_bytes());

        let (code, out, err) = run_grep_bytes(&["grep", "a", "--ver"], b"a\n");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{}", err_text(&err));
        assert_eq!(out, version_text().as_bytes());

        let (code, out, err) = run_grep_bytes(&["grep", "--fixed", "a.b"], b"a.b\naxb\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"a.b\n");
    }

    #[test]
    fn long_option_ambiguous_prefix_lists_possibilities() {
        let cases = [
            (
                "--co",
                "grep: option '--co' is ambiguous; possibilities: '--context' '--color' '--colour' '--count'\n",
            ),
            (
                "--f",
                "grep: option '--f' is ambiguous; possibilities: '--fixed-regexp' '--file' '--files-with-matches' '--files-without-match'\n",
            ),
            (
                "--e",
                "grep: option '--e' is ambiguous; possibilities: '--extended-regexp' '--exclude' '--exclude-from' '--exclude-dir'\n",
            ),
        ];
        for (opt, line) in cases {
            let (code, out, err) = run_grep_bytes(&["grep", opt, "a"], b"a\n");
            assert_eq!(code, 2, "{opt}");
            assert!(out.is_empty(), "{opt}");
            let mut expect = line.as_bytes().to_vec();
            expect.extend_from_slice(usage_bytes());
            assert_eq!(err, expect, "{opt} {}", err_text(&err));
        }
    }

    #[test]
    fn perl_regexp_reports_not_supported() {
        let msg = b"grep: Perl matching not supported in a --disable-perl-regexp build\n";
        for args in [
            ["grep", "-P", "a"],
            ["grep", "--perl-regexp", "a"],
            ["grep", "--perl", "a"],
            ["grep", "--p", "a"],
        ] {
            let (code, out, err) = run_grep_bytes(&args, b"a\n");
            assert_eq!(code, 2, "{args:?}");
            assert!(out.is_empty(), "{args:?}");
            assert_eq!(err, msg, "{args:?} {}", err_text(&err));
        }
        let (code, out, err) = run_grep_bytes(&["grep", "--perl-regexp=x", "a"], b"a\n");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"grep: option '--perl-regexp' doesn't allow an argument\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
        );
    }

    #[test]
    fn matcher_option_selects_syntax_and_rejects_unknown() {
        let (code, out, err) = run_grep_bytes(&["grep", "-Xgrep", "a|b"], b"a\n");
        assert_eq!(code, 1, "{}", err_text(&err));
        assert!(out.is_empty());
        assert!(err.is_empty());

        let (code, out, err) = run_grep_bytes(&["grep", "-X", "egrep", "a|b"], b"a\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"a\n");

        // `fgrep` is fixed strings. The awk names use alternation.
        let (code, out, err) = run_grep_bytes(&["grep", "-X", "fgrep", "a.b"], b"axb\n");
        assert_eq!(code, 1, "{}", err_text(&err));
        assert!(out.is_empty());
        let (code, out, err) = run_grep_bytes(&["grep", "-X", "awk", "a|b"], b"a\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"a\n");
        let (code, out, err) = run_grep_bytes(&["grep", "-Xgawk", "a|b"], b"a\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"a\n");
        let (code, out, err) = run_grep_bytes(&["grep", "-Xposixawk", "a|b"], b"a\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"a\n");

        let (code, out, err) = run_grep_bytes(&["grep", "-Xfoo", "a"], b"a\n");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(err, b"grep: invalid matcher foo\n");

        let (code, out, err) = run_grep_bytes(&["grep", "-X"], b"a\n");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"grep: option requires an argument -- 'X'\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
        );

        let (code, out, err) = run_grep_bytes(&["grep", "-E", "-Xgrep", "a"], b"a\n");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(err, b"grep: conflicting matchers specified\n");

        let (code, out, err) = run_grep_bytes(&["grep", "-E", "-E", "a|b"], b"a\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"a\n");
        let (code, out, err) = run_grep_bytes(&["grep", "-F", "-X", "fgrep", "a.b"], b"a.b\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"a.b\n");
        let (code, out, err) = run_grep_bytes(&["grep", "-X", "awk", "-E", "a|b"], b"a\n");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(err, b"grep: conflicting matchers specified\n");
    }

    #[test]
    fn unknown_option_prints_usage_line() {
        let (code, out, err) = run_grep_bytes(&["grep", "--bogus"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        let mut expect = b"grep: unrecognized option '--bogus'\n".to_vec();
        expect.extend_from_slice(usage_bytes());
        assert_eq!(err, expect);

        let (code, out, err) = run_grep_bytes(&["grep", "-u"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(err, usage_bytes());

        let (code, out, err) = run_grep_bytes(&["grep", "--help=x"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"grep: option '--help' doesn't allow an argument\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
        );
        let (code, out, err) = run_grep_bytes(&["grep", "--version=x"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert!(err.starts_with(b"grep: option '--version' doesn't allow an argument\n"));
        let (code, out, err) = run_grep_bytes(&["grep", "--he"], b"");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, help_text().as_bytes());
        assert!(err.is_empty());
    }

    #[test]
    fn trailing_newline_adds_empty_pattern() {
        let (code, out, err) = run_grep_bytes(&["grep", "-e", "---\n"], b"abc\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert!(err.is_empty());
        assert_eq!(out, b"abc\n");

        let (code, out, err) = run_grep_bytes(&["grep", "-e", "\n"], b"abc\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"abc\n");

        let (code, out, err) = run_grep_bytes(&["grep", "-e", "---\n\n"], b"abc\n");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert_eq!(out, b"abc\n");
    }

    #[test]
    fn duplicate_file_pattern_errors_reported_once() {
        let dir = std::env::temp_dir().join(format!(
            "grep-rs-46-pats-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let g = dir.join("g");
        let h = dir.join("h");
        let i = dir.join("i");
        std::fs::write(&g, "1[[\n").unwrap();
        std::fs::write(&h, "1[[\n").unwrap();
        std::fs::write(&i, "2[[\n").unwrap();
        let gs = g.display().to_string();
        let hs = h.display().to_string();
        let is_ = i.display().to_string();
        let unmatched = "Unmatched [, [^, [:, [., or [=";

        let (code, out, err) = run_grep_bytes(&["grep", "-f", &gs, "-f", &hs, "in"], b"abc\n");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        let text = err_text(&err);
        assert_eq!(text, format!("grep: {gs}:1: {unmatched}\n"), "{text}");

        let (code, out, err) = run_grep_bytes(&["grep", "-f", &gs, "-f", &is_, "in"], b"abc\n");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err_text(&err),
            format!("grep: {gs}:1: {unmatched}\ngrep: {is_}:1: {unmatched}\n")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quiet_match_exits_0_despite_earlier_error() {
        let dir = std::env::temp_dir().join(format!(
            "grep-rs-46-quiet-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let inn = dir.join("in");
        std::fs::write(&inn, "abc\n").unwrap();
        let nosuch = dir.join("nosuch");
        let inn_s = inn.display().to_string();
        let no_s = nosuch.display().to_string();

        let (code, out, err) = run_grep_bytes(&["grep", "-q", "abc", &no_s, &inn_s], b"");
        assert_eq!(code, 0, "{}", err_text(&err));
        assert!(out.is_empty());
        assert_eq!(
            err_text(&err),
            format!("grep: {no_s}: No such file or directory\n")
        );

        let (code, out, err) = run_grep_bytes(&["grep", "-q", "-s", "abc", &no_s, &inn_s], b"");
        assert_eq!(code, 0);
        assert!(out.is_empty());
        assert!(err.is_empty(), "{}", err_text(&err));

        let (code, _, err) = run_grep_bytes(&["grep", "-q", "abc", &no_s], b"");
        assert_eq!(code, 2);
        assert!(err_text(&err).contains("No such file"));

        let (code, _, err) = run_grep_bytes(&["grep", "-q", "nope", &no_s, &inn_s], b"");
        assert_eq!(code, 2);
        assert!(err_text(&err).contains("No such file"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_result_does_not_open_operands() {
        let (code, out, err) = run_grep_bytes(&["grep", "-m0", "y", "no-such-file"], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.is_empty(), "{}", err_text(&err));

        let (code, out, err) = run_grep_bytes(&["grep", "-f", "/dev/null", "no-such-file"], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.is_empty(), "{}", err_text(&err));

        let (code, out, err) = run_grep_bytes(&["grep", "-v", "", "no-such-file"], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.is_empty(), "{}", err_text(&err));

        let (code, out, err) = run_grep_bytes(&["grep", "-v", "-c", ""], b"abc\n");
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{}", err_text(&out));
        assert!(err.is_empty(), "{}", err_text(&err));

        let (code, out, err) = run_grep_bytes(&["grep", "-L", "-m0", "y", "/dev/null"], b"");
        assert_eq!(code, 1);
        assert_eq!(out, b"/dev/null\n");
        assert!(err.is_empty(), "{}", err_text(&err));

        let (code, out, err) = run_grep_bytes(&["grep", "-l", "-m0", "y", "no-such-file"], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(err.is_empty(), "{}", err_text(&err));

        let (code, out, err) = run_grep_bytes(&["grep", "-v", "-x", "", "no-such-file"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"grep: no-such-file: No such file or directory\n"
        );
    }
}
