use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::cli::{Cfg, DirAction, Run};
use crate::exclude::file_excluded;
use crate::regex;
use crate::search::{SearchOut, finish_unread, search_reader};

pub(crate) fn report_io(
    name: &str,
    path: &OsStr,
    err: &io::Error,
    no_messages: bool,
    stderr: &mut dyn Write,
) {
    if no_messages {
        return;
    }
    let msg = match err.kind() {
        io::ErrorKind::NotFound => "No such file or directory",
        io::ErrorKind::IsADirectory => "Is a directory",
        io::ErrorKind::PermissionDenied => "Permission denied",
        _ => return report_io_owned(name, path, &os_message(err), stderr),
    };
    report_io_owned(name, path, msg, stderr);
}

fn report_io_owned(name: &str, path: &OsStr, msg: &str, stderr: &mut dyn Write) {
    let _ = write!(stderr, "{name}: ");
    let _ = stderr.write_all(path.as_bytes());
    let _ = writeln!(stderr, ": {msg}");
}

pub(crate) struct Job<'a> {
    pub(crate) cfg: &'a Cfg,
    pub(crate) compiled: &'a [regex::Regex],
    pub(crate) name: &'a str,
    pub(crate) stdin: &'a mut dyn Read,
    pub(crate) stdout: &'a mut dyn Write,
    pub(crate) stderr: &'a mut dyn Write,
    pub(crate) run: &'a mut Run,
}

pub(crate) fn visit(job: &mut Job<'_>, path: &Path, command_line: bool, show_name: bool) {
    let mut ancestors = Vec::new();
    visit_rec(job, path, command_line, show_name, &mut ancestors);
}

/// GNU reports this only when a search could keep appending matches to its
/// own input. `-q`, `-c`, `-l`, `-L`, and `-m` 0 or 1 stop soon enough that
/// GNU leaves the file alone.
fn also_output_check_applies(cfg: &Cfg) -> bool {
    if cfg.quiet || cfg.count || cfg.files_with_matches || cfg.files_without_match {
        return false;
    }
    !matches!(cfg.max_count, Some(0 | 1))
}

fn regular_file_id(meta: &fs::Metadata) -> Option<(u64, u64)> {
    if meta.file_type().is_file() {
        Some((meta.dev(), meta.ino()))
    } else {
        None
    }
}

fn stdout_file_id() -> Option<(u64, u64)> {
    let meta = fs::metadata("/proc/self/fd/1").ok()?;
    regular_file_id(&meta)
}

/// True when this input must be skipped. Sets the error status and prints
/// GNU's diagnostic unless `-s` is on.
fn refuse_if_input_is_output(job: &mut Job<'_>, label: &OsStr, input: &fs::Metadata) -> bool {
    if !also_output_check_applies(job.cfg) {
        return false;
    }
    let Some(in_id) = regular_file_id(input) else {
        return false;
    };
    if stdout_file_id() != Some(in_id) {
        return false;
    }
    if !job.cfg.no_messages {
        let _ = write!(job.stderr, "{}: ", job.name);
        let _ = job.stderr.write_all(label.as_bytes());
        let _ = writeln!(job.stderr, ": input file is also the output");
    }
    job.run.had_error = true;
    true
}

fn visit_rec(
    job: &mut Job<'_>,
    path: &Path,
    command_line: bool,
    show_name: bool,
    ancestors: &mut Vec<(u64, u64)>,
) {
    if job.cfg.quiet && job.run.matched {
        return;
    }
    if path.as_os_str() == "-" {
        let label = "(standard input)";
        if let Ok(meta) = fs::metadata("/proc/self/fd/0")
            && refuse_if_input_is_output(job, label.as_ref(), &meta)
        {
            return;
        }
        let cfg = job.cfg;
        let compiled = job.compiled;
        let name = job.name;
        let result = search_reader(
            label.as_ref(),
            show_name,
            &mut *job.stdin,
            cfg,
            compiled,
            &mut SearchOut {
                prog: name,
                stdout: &mut *job.stdout,
                stderr: &mut *job.stderr,
            },
            job.run,
        );
        if let Err(err) = result {
            report_io(job.name, label.as_ref(), &err, job.cfg.no_messages, job.stderr);
            job.run.had_error = true;
        }
        return;
    }
    let sym_meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            let shown = display_path(path);
            report_io(job.name, shown, &err, job.cfg.no_messages, job.stderr);
            job.run.had_error = true;
            return;
        }
    };
    // `-r` does not follow a symlink found while descending. A command-line
    // symlink is handled below, and `-R` follows links.
    if sym_meta.file_type().is_symlink() && !job.cfg.follow && !command_line {
        return;
    }
    // `-r` follows a command-line symlink to a directory. `-R` follows every
    // symlink through the `follow` branch below.
    if sym_meta.file_type().is_symlink()
        && !job.cfg.follow
        && command_line
        && job.cfg.directories == DirAction::Recurse
    {
        match fs::metadata(path) {
            Ok(target) if target.is_dir() => {
                walk_directory(job, path, ancestors, target.dev(), target.ino());
                return;
            }
            Ok(_) => {}
            Err(err) => {
                let shown = display_path(path);
                report_io(job.name, shown, &err, job.cfg.no_messages, job.stderr);
                job.run.had_error = true;
                return;
            }
        }
    }
    let meta = if job.cfg.follow && sym_meta.file_type().is_symlink() {
        match fs::metadata(path) {
            Ok(target) => target,
            Err(err) => {
                let shown = display_path(path);
                report_io(job.name, shown, &err, job.cfg.no_messages, job.stderr);
                job.run.had_error = true;
                return;
            }
        }
    } else {
        sym_meta
    };
    if meta.is_dir() {
        match job.cfg.directories {
            DirAction::Skip => return,
            DirAction::Read => {
                if !job.cfg.no_messages {
                    let shown = display_path(path);
                    report_io_owned(job.name, shown, "Is a directory", job.stderr);
                }
                job.run.had_error = true;
                let mut out = SearchOut {
                    prog: job.name,
                    stdout: &mut *job.stdout,
                    stderr: &mut *job.stderr,
                };
                let _ = finish_unread(path.as_os_str(), show_name, job.cfg, &mut out);
                return;
            }
            DirAction::Recurse => {
                walk_directory(job, path, ancestors, meta.dev(), meta.ino());
                return;
            }
        }
    }
    // `-d skip` drops a symlink to a directory and still reads a symlink to a file.
    if job.cfg.directories == DirAction::Skip
        && meta.file_type().is_symlink()
        && fs::metadata(path).is_ok_and(|target| target.is_dir())
    {
        return;
    }
    // Fifos, sockets, and device nodes, also behind a symlink. Stdin never reaches here.
    let skip = job.cfg.devices_skip
        || !(command_line || job.cfg.follow || job.cfg.devices_read);
    if skip && fs::metadata(path).is_ok_and(|target| is_device(&target)) {
        return;
    }
    let raw = path.as_os_str().as_bytes();
    if file_excluded(raw, &job.cfg.excludes, command_line) {
        return;
    }
    let shown = display_path(path);
    match File::open(path) {
        Ok(file) => {
            if let Ok(meta) = file.metadata()
                && refuse_if_input_is_output(job, shown, &meta)
            {
                return;
            }
            let cfg = job.cfg;
            let compiled = job.compiled;
            let name = job.name;
            if let Err(err) = search_reader(
                shown,
                show_name,
                file,
                cfg,
                compiled,
                &mut SearchOut {
                    prog: name,
                    stdout: &mut *job.stdout,
                    stderr: &mut *job.stderr,
                },
                job.run,
            ) {
                report_io(job.name, shown, &err, job.cfg.no_messages, job.stderr);
                job.run.had_error = true;
            }
        }
        Err(err) => {
            report_io(job.name, shown, &err, job.cfg.no_messages, job.stderr);
            job.run.had_error = true;
        }
    }
}

/// The implicit recursive operand `.` is printed without a leading `./`.
/// An explicit `.` or `./` keeps it. `parse_args` inserts `.` only when the
/// user gave no file operand, which this process can see in its own argv.
/// In-process tests call `drive` with a synthetic argv, so they do not omit.
fn display_path(path: &Path) -> &OsStr {
    let shown = path.as_os_str();
    if omit_leading_dot_slash()
        && let Some(rest) = shown.as_bytes().strip_prefix(b"./")
        && !rest.is_empty()
    {
        return OsStr::from_bytes(rest);
    }
    shown
}

fn omit_leading_dot_slash() -> bool {
    // Not `env::args()`, which panics when some argument is not UTF-8.
    let args = std::env::args_os().map(|arg| arg.to_string_lossy().into_owned());
    let args: Vec<String> = args.collect();
    let Some(argv0) = args.first() else {
        return false;
    };
    if Path::new(argv0).file_name().and_then(|s| s.to_str()) != Some("grep") {
        return false;
    }
    implicit_recursive_dot(&args)
}

/// True when this argv would make `parse_args` insert `.` for a recursive search.
fn implicit_recursive_dot(args: &[String]) -> bool {
    let mut i = 1usize;
    let mut recursive = false;
    let mut got_pattern = false;
    let mut saw_file = false;
    let mut options_done = false;
    while i < args.len() {
        let a = args[i].clone();
        if !options_done && a == "--" {
            options_done = true;
            i += 1;
            continue;
        }
        if !options_done && a.starts_with("--") {
            scan_long(&a, args, &mut i, &mut recursive, &mut got_pattern);
        } else if !options_done && a.starts_with('-') && a != "-" {
            scan_short(&a, args, &mut i, &mut recursive, &mut got_pattern);
        } else if !got_pattern {
            got_pattern = true;
        } else {
            saw_file = true;
        }
        i += 1;
    }
    recursive && !saw_file
}

fn scan_long(
    a: &str,
    args: &[String],
    i: &mut usize,
    recursive: &mut bool,
    got_pattern: &mut bool,
) {
    let (opt, inline) = match a.split_once('=') {
        Some((opt, val)) => (opt, Some(val.to_string())),
        None => (a, None),
    };
    let takes_value = matches!(
        opt,
        "--exclude-from"
            | "--exclude"
            | "--regexp"
            | "--file"
            | "--after-context"
            | "--before-context"
            | "--context"
            | "--group-separator"
            | "--binary-files"
            | "--max-count"
            | "--directories"
            | "--devices"
    );
    let value = if takes_value {
        if let Some(v) = inline {
            Some(v)
        } else if *i + 1 < args.len() {
            *i += 1;
            Some(args[*i].clone())
        } else {
            None
        }
    } else {
        None
    };
    match opt {
        "--recursive" | "--dereference-recursive" => *recursive = true,
        "--regexp" | "--file" => *got_pattern = true,
        "--directories" => {
            if let Some(raw) = value {
                apply_recursive_from_directory_arg(recursive, &raw);
            }
        }
        _ => {}
    }
}

fn scan_short(
    cluster: &str,
    args: &[String],
    i: &mut usize,
    recursive: &mut bool,
    got_pattern: &mut bool,
) {
    let chars: Vec<char> = cluster[1..].chars().collect();
    let mut k = 0;
    while k < chars.len() {
        match chars[k] {
            'r' | 'R' => *recursive = true,
            'd' | 'A' | 'B' | 'C' | 'e' | 'f' | 'm' | 'D' => {
                let rest: String = chars[k + 1..].iter().collect();
                let raw = if rest.is_empty() {
                    if *i + 1 < args.len() {
                        *i += 1;
                        args[*i].clone()
                    } else {
                        String::new()
                    }
                } else {
                    rest
                };
                if chars[k] == 'd' {
                    apply_recursive_from_directory_arg(recursive, &raw);
                }
                if chars[k] == 'e' || chars[k] == 'f' {
                    *got_pattern = true;
                }
                return;
            }
            '0'..='9' => return,
            _ => {}
        }
        k += 1;
    }
}

fn apply_recursive_from_directory_arg(recursive: &mut bool, raw: &str) {
    match directory_action(raw) {
        Ok(DirAction::Recurse) => *recursive = true,
        Ok(DirAction::Read | DirAction::Skip) => *recursive = false,
        Err(_) => {}
    }
}

fn walk_directory(
    job: &mut Job<'_>,
    path: &Path,
    ancestors: &mut Vec<(u64, u64)>,
    dev: u64,
    ino: u64,
) {
    let id = (dev, ino);
    if ancestors.contains(&id) {
        // GNU prints the warning and still exits 0 when nothing else failed.
        if !job.cfg.no_messages {
            let shown = display_path(path);
            let message = "warning: recursive directory loop";
            report_io_owned(job.name, shown, message, job.stderr);
        }
        return;
    }
    ancestors.push(id);
    // `d//` lists `d/a`, not `d//a`.
    let bytes = path.as_os_str().as_bytes();
    let end = bytes.iter().rposition(|&b| b != b'/').map_or(1, |i| i + 1);
    let path = Path::new(OsStr::from_bytes(&bytes[..end]));
    // `--exclude` matches files, not directories, matching GNU grep.
    let entries = match fs::read_dir(path) {
        Ok(rd) => rd,
        Err(err) => {
            let shown = display_path(path);
            report_io(job.name, shown, &err, job.cfg.no_messages, job.stderr);
            job.run.had_error = true;
            ancestors.pop();
            return;
        }
    };
    let mut names: Vec<PathBuf> = Vec::new();
    for ent in entries {
        match ent {
            Ok(ent) => names.push(ent.path()),
            Err(err) => {
                let shown = display_path(path);
                report_io(job.name, shown, &err, job.cfg.no_messages, job.stderr);
                job.run.had_error = true;
            }
        }
    }
    names.sort();
    let child_show = job.cfg.filename.unwrap_or(true);
    for child in &names {
        if job.cfg.quiet && job.run.matched {
            break;
        }
        visit_rec(job, child, false, child_show, ancestors);
    }
    ancestors.pop();
}

fn is_device(meta: &fs::Metadata) -> bool {
    let kind = meta.file_type();
    kind.is_fifo() || kind.is_char_device() || kind.is_block_device() || kind.is_socket()
}

/// The system's text for an error, without Rust's ` (os error N)`.
pub(crate) fn os_message(err: &io::Error) -> String {
    let text = err.to_string();
    match text.rsplit_once(" (os error ") {
        Some((message, _)) => message.to_string(),
        None => text,
    }
}

fn attached_after(arg: &str, flag: char) -> &str {
    match arg.find(flag) {
        Some(i) => &arg[i + flag.len_utf8()..],
        None => "",
    }
}

const DIRECTORY_ACTIONS: [&str; 3] = ["read", "recurse", "skip"];

fn directory_action(raw: &str) -> Result<DirAction, bool> {
    let mut hits = DIRECTORY_ACTIONS
        .into_iter()
        .filter(|candidate| candidate.starts_with(raw));
    match (hits.next(), hits.next()) {
        (Some("read"), None) => Ok(DirAction::Read),
        (Some("recurse"), None) => Ok(DirAction::Recurse),
        (Some("skip"), None) => Ok(DirAction::Skip),
        (None, _) => Err(false),
        _ => Err(true),
    }
}

fn apply_directory(ps: &mut crate::cli::Parse<'_>, action: DirAction) {
    // Last of `-d`, `-r`, and `-R` wins. `-r`/`-R` write `directories` in
    // cli.rs; `-d` writes `recursive` and `follow` here so this flag can
    // see which one came last. `recurse` does not follow symlinks.
    match action {
        DirAction::Skip | DirAction::Read => {
            ps.cfg.directories = action;
            ps.cfg.recursive = false;
            ps.cfg.follow = false;
        }
        DirAction::Recurse => {
            ps.cfg.directories = DirAction::Recurse;
            ps.cfg.recursive = true;
            ps.cfg.follow = false;
        }
    }
}

fn reject_directory(
    name: &str,
    ambiguous: bool,
    raw: &str,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let kind = if ambiguous { "ambiguous" } else { "invalid" };
    let _ = writeln!(
        stderr,
        "{name}: {kind} argument ‘{raw}’ for ‘--directories’"
    );
    let _ = writeln!(stderr, "Valid arguments are:");
    for action in DIRECTORY_ACTIONS {
        let _ = writeln!(stderr, "  - ‘{action}’");
    }
    let _ = crate::cli::usage(name, stderr);
    Err(1)
}

fn set_directory(
    ps: &mut crate::cli::Parse<'_>,
    raw: &str,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    match directory_action(raw) {
        Ok(action) => {
            apply_directory(ps, action);
            Ok(())
        }
        Err(ambiguous) => reject_directory(ps.name, ambiguous, raw, stderr),
    }
}

pub(crate) fn parse_directories_short(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let rest = attached_after(arg, 'd');
    let raw = if rest.is_empty() {
        crate::cli::need_val(None, ps, "d", stderr)?
    } else {
        rest.into()
    };
    set_directory(ps, &raw.to_string_lossy(), stderr)
}

pub(crate) fn parse_directories_long(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    inline: Option<&str>,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let raw = if let Some(v) = inline {
        v.into()
    } else if ps.i + 1 >= ps.args.len() {
        let name = ps.name;
        let _ = writeln!(
            stderr,
            "{name}: option '--directories' requires an argument"
        );
        let _ = crate::cli::usage(ps.name, stderr);
        return Err(2);
    } else {
        ps.i += 1;
        ps.args[ps.i].clone()
    };
    set_directory(ps, &raw.to_string_lossy(), stderr)
}

fn set_devices(
    ps: &mut crate::cli::Parse<'_>,
    raw: &str,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    match raw {
        "read" | "skip" => {
            ps.cfg.devices_read = raw == "read";
            ps.cfg.devices_skip = raw == "skip";
        }
        _ => {
            let name = ps.name;
            let _ = writeln!(stderr, "{name}: unknown devices method");
            return Err(2);
        }
    }
    Ok(())
}

pub(crate) fn parse_devices_short(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let rest = attached_after(arg, 'D');
    let raw = if rest.is_empty() {
        crate::cli::need_val(None, ps, "D", stderr)?
    } else {
        rest.into()
    };
    set_devices(ps, &raw.to_string_lossy(), stderr)
}

pub(crate) fn parse_devices_long(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    inline: Option<&str>,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let raw = if let Some(v) = inline {
        v.into()
    } else if ps.i + 1 >= ps.args.len() {
        let name = ps.name;
        let _ = writeln!(stderr, "{name}: option '--devices' requires an argument");
        let _ = crate::cli::usage(ps.name, stderr);
        return Err(2);
    } else {
        ps.i += 1;
        ps.args[ps.i].clone()
    };
    set_devices(ps, &raw.to_string_lossy(), stderr)
}

/// `--include` is not implemented. Reject the argument exactly as written.
pub(crate) fn parse_include_long(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, arg, stderr))
}

/// `--exclude-dir` is not implemented. Reject the argument exactly as written.
pub(crate) fn parse_exclude_dir_long(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, arg, stderr))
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

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "grep-rs-dir-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Scratch(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dir_with_file(label: &str) -> (Scratch, String, String) {
        let dir = Scratch::new(label);
        let d = dir.0.join("d");
        std::fs::create_dir_all(&d).unwrap();
        let inner = d.join("f1");
        std::fs::write(&inner, "a\n").unwrap();
        let f = dir.0.join("f");
        std::fs::write(&f, "a\n").unwrap();
        (dir, d.display().to_string(), f.display().to_string())
    }

    fn directory_diag(kind: &str, raw: &str) -> Vec<u8> {
        format!(
            "grep: {kind} argument ‘{raw}’ for ‘--directories’\n\
             Valid arguments are:\n  \
             - ‘read’\n  \
             - ‘recurse’\n  \
             - ‘skip’\n\
             Usage: grep [OPTION]... PATTERNS [FILE]...\n\
             Try 'grep --help' for more information.\n"
        )
        .into_bytes()
    }

    #[test]
    fn directories_skip_ignores_directory_operand_silently() {
        let (_dir, d, _f) = dir_with_file("skip");
        let (code, out, err) = run(&["grep", "-d", "skip", "a", &d], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{out:?}");
        assert!(err.is_empty(), "{err:?}");
    }

    #[test]
    fn directories_skip_still_searches_file_operands() {
        let (dir, d, f) = dir_with_file("skip-file");
        let (code, out, err) = run(&["grep", "-d", "skip", "a", &d, &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{f}:a\n").into_bytes());

        let link = dir.0.join("d").join("l1");
        std::os::unix::fs::symlink(&f, &link).unwrap();
        let link_s = link.display().to_string();
        let (code, out, err) = run(&["grep", "-d", "skip", "a", &link_s], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"a\n");
    }

    #[test]
    fn directories_read_reports_is_a_directory() {
        let (_dir, d, _f) = dir_with_file("read");
        let (code, out, err) = run(&["grep", "-d", "read", "a", &d], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(err, format!("grep: {d}: Is a directory\n").into_bytes());
    }

    #[test]
    fn directories_recurse_searches_directory() {
        let (_dir, d, _f) = dir_with_file("recurse");
        let (code, out, err) = run(&["grep", "-d", "recurse", "a", &d], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{d}/f1:a\n").into_bytes());
    }

    #[test]
    #[allow(non_snake_case)]
    fn directories_last_of_d_r_R_wins() {
        let (_dir, d, _f) = dir_with_file("last");
        let inner = format!("{d}/f1:a\n").into_bytes();

        let (code, out, err) = run(&["grep", "-d", "skip", "-r", "a", &d], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, inner);

        let (code, out, err) = run(&["grep", "-dskip", "-r", "a", &d], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{d}/f1:a\n").into_bytes());

        let (code, out, err) = run(&["grep", "-r", "-d", "skip", "a", &d], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{out:?}");
        assert!(err.is_empty(), "{err:?}");

        let (code, out, err) = run(&["grep", "-R", "-d", "skip", "a", &d], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{out:?}");
        assert!(err.is_empty(), "{err:?}");
    }

    #[test]
    fn directories_accepts_unique_prefix() {
        let (_dir, d, f) = dir_with_file("prefix");
        let (code, out, err) = run(&["grep", "-d", "s", "a", &d, &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{f}:a\n").into_bytes());

        let (code, out, err) = run(&["grep", "-d", "rec", "a", &d], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{d}/f1:a\n").into_bytes());

        let (code, out, err) = run(&["grep", "--directories=sk", "a", &d, &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{f}:a\n").into_bytes());
    }

    #[test]
    fn directories_invalid_and_ambiguous_argument_errors() {
        let (code, out, err) = run(&["grep", "-d", "foo", "a"], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(err, directory_diag("invalid", "foo"));

        let (code, out, err) = run(&["grep", "--directories=r", "a"], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(err, directory_diag("ambiguous", "r"));

        let (code, out, err) = run(&["grep", "--directories", "a", "d"], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(err, directory_diag("invalid", "a"));

        let (code, out, err) = run(&["grep", "-d"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"grep: option requires an argument -- 'd'\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
        );

        let (code, out, err) = run(&["grep", "--directories"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"grep: option '--directories' requires an argument\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
        );
    }

    #[test]
    fn devices_skip_skips_fifo_operand() {
        let dir = Scratch::new("fifo");
        let fifo = dir.0.join("fifo");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let fifo_s = fifo.display().to_string();
        let (code, out, err) = run(&["grep", "-D", "skip", "a", &fifo_s], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{out:?}");
        assert!(err.is_empty(), "{err:?}");

        let (code, out, err) = run(&["grep", "-D", "skip", "a", "/dev/null"], b"");
        assert_eq!(code, 1);
        assert!(out.is_empty(), "{out:?}");
        assert!(err.is_empty(), "{err:?}");
    }

    #[test]
    fn devices_skip_does_not_affect_stdin() {
        let (code, out, err) = run(&["grep", "-D", "skip", "a"], b"a\n");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"a\n");

        let (code, out, err) = run(&["grep", "-D", "skip", "a", "-"], b"a\n");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"a\n");

        let dir = Scratch::new("dev-file");
        let f = dir.0.join("f");
        std::fs::write(&f, "a\n").unwrap();
        let fs_ = f.display().to_string();
        let (code, out, err) = run(&["grep", "-D", "skip", "a", &fs_], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"a\n");
    }

    #[test]
    fn recursion_skips_devices_it_finds() {
        let (dir, d, _f) = dir_with_file("rec-fifo");
        let fifo = dir.0.join("d/fifo");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let (code, out, err) = run(&["grep", "-r", "a", &format!("{d}//")], b"");
        assert_eq!((code, err.as_slice()), (0, b"".as_slice()));
        assert_eq!(out, format!("{d}/f1:a\n").into_bytes());
        // A link to a device on the command line obeys `-D skip`, too.
        let link = dir.0.join("link").display().to_string();
        std::os::unix::fs::symlink(&fifo, &link).unwrap();
        assert_eq!(run(&["grep", "-D", "skip", "a", &link], b"").0, 1);
    }

    #[test]
    fn devices_unknown_method_errors() {
        let (code, out, err) = run(&["grep", "-D", "foo", "a"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(err, b"grep: unknown devices method\n");

        let (code, out, err) = run(&["grep", "-D"], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"grep: option requires an argument -- 'D'\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
        );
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

    fn run_at(dir: &Path, args: &[&str]) -> (i32, Vec<u8>, Vec<u8>) {
        let out = Command::new(built_grep())
            .current_dir(dir)
            .args(args)
            .output()
            .expect("run grep");
        (out.status.code().unwrap_or(1), out.stdout, out.stderr)
    }

    fn link_tree(label: &str) -> (Scratch, PathBuf) {
        let dir = Scratch::new(label);
        let root = dir.0.join("tree");
        std::fs::create_dir_all(root.join("dir/deep")).unwrap();
        std::fs::write(root.join("a"), "a\n").unwrap();
        std::fs::write(root.join("b"), "b\n").unwrap();
        std::fs::write(root.join("dir/deep/f"), "a\n").unwrap();
        std::os::unix::fs::symlink("a", root.join("c")).unwrap();
        std::os::unix::fs::symlink(".", root.join("d")).unwrap();
        std::os::unix::fs::symlink("dir", root.join("dl")).unwrap();
        std::os::unix::fs::symlink("dangling", root.join("e")).unwrap();
        std::os::unix::fs::symlink("nowhere/x", root.join("broken")).unwrap();
        (dir, root)
    }

    #[test]
    fn recursive_default_dot_has_no_dot_slash_prefix() {
        let dir = Scratch::new("rdot");
        std::fs::write(dir.0.join("a"), "aaa\n").unwrap();
        std::fs::create_dir(dir.0.join("sub")).unwrap();
        std::fs::write(dir.0.join("sub").join("b"), "aaa\n").unwrap();
        let (code, out, err) = run_at(&dir.0, &["-r", "aaa"]);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"a:aaa\nsub/b:aaa\n");
    }

    #[test]
    fn recursive_explicit_dot_keeps_dot_slash_prefix() {
        let dir = Scratch::new("rdot-explicit");
        std::fs::write(dir.0.join("a"), "aaa\n").unwrap();
        std::fs::create_dir(dir.0.join("sub")).unwrap();
        std::fs::write(dir.0.join("sub").join("b"), "aaa\n").unwrap();
        let (code, out, err) = run_at(&dir.0, &["-r", "aaa", "."]);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"./a:aaa\n./sub/b:aaa\n");

        let (code, out, err) = run_at(&dir.0, &["-r", "aaa", "./"]);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"./a:aaa\n./sub/b:aaa\n");
    }

    #[test]
    fn recursive_r_skips_symlinks_found_during_descent() {
        let (_dir, root) = link_tree("r-skip");
        let root_s = root.display().to_string();
        let (code, out, err) = run(&["grep", "-r", "^", &root_s], b"");
        assert_eq!(code, 0, "{out:?} {err:?}");
        assert!(err.is_empty(), "{err:?}");
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            format!("{root_s}/a:a\n{root_s}/b:b\n{root_s}/dir/deep/f:a\n")
        );
    }

    #[test]
    fn recursive_r_follows_command_line_symlink_to_directory() {
        let (_dir, root) = link_tree("r-follow");
        let dl = root.join("dl");
        let dl_s = dl.display().to_string();
        let (code, out, err) = run(&["grep", "-r", "^", &dl_s], b"");
        assert_eq!(code, 0, "{out:?} {err:?}");
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{dl_s}/deep/f:a\n").into_bytes());

        let (code, out, err) = run(&["grep", "-r", "--exclude=f", "^", &dl_s], b"");
        assert_eq!(code, 1, "{out:?} {err:?}");
        assert!(out.is_empty(), "{out:?}");
        assert!(err.is_empty(), "{err:?}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn recursive_R_follows_symlinks_and_reports_loop() {
        let (_dir, root) = link_tree("r-loop");
        let root_s = root.display().to_string();
        let (code, out, err) = run(&["grep", "-R", "^", &root_s], b"");
        assert_eq!(code, 2, "{out:?} {err:?}");
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            format!(
                "{root_s}/a:a\n{root_s}/b:b\n{root_s}/c:a\n{root_s}/dir/deep/f:a\n{root_s}/dl/deep/f:a\n"
            )
        );
        let err_s = String::from_utf8(err).unwrap();
        assert!(
            err_s.contains(&format!("{root_s}/d: warning: recursive directory loop")),
            "{err_s}"
        );
        assert!(
            err_s.contains(&format!("{root_s}/e: No such file or directory")),
            "{err_s}"
        );
        assert!(
            err_s.contains(&format!(
                "{root_s}/broken: No such file or directory"
            )),
            "{err_s}"
        );
    }

    #[test]
    fn recursive_command_line_dangling_symlink_errors() {
        let (_dir, root) = link_tree("r-dangling");
        let e = root.join("e");
        let e_s = e.display().to_string();
        let (code, out, err) = run(&["grep", "-r", "^", &e_s], b"");
        assert_eq!(code, 2);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(
            err,
            format!("grep: {e_s}: No such file or directory\n").into_bytes()
        );
    }

    fn unrecognized(opt: &str) -> Vec<u8> {
        format!("grep: unrecognized option '{opt}'\nTry 'grep --help' for more information.\n")
            .into_bytes()
    }

    #[test]
    fn include_and_exclude_dir_hooks_still_reject() {
        let with_pattern = ["--include=*.txt", "--exclude-dir=sub", "--exclude-dir"];
        for arg in with_pattern {
            let (code, out, err) = run(&["grep", arg, "a"], b"a\n");
            assert_eq!(code, 2, "{arg}");
            assert!(out.is_empty(), "{arg} {out:?}");
            assert_eq!(err, unrecognized(arg), "{arg}");
        }
        // A missing value must not be read as the next argument.
        let (code, out, err) = run(&["grep", "--include"], b"a\n");
        assert_eq!(code, 2);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(err, unrecognized("--include"));
    }

    /// Spawn grep with stdout pointed at `stdout_name`. `append` is `>>`;
    /// otherwise the file is truncated the way `>` does. A timeout kills a
    /// regression that fills the file instead of stopping.
    fn run_same_file(
        dir: &Path,
        args: &[&str],
        stdin_name: Option<&str>,
        stdout_name: &str,
        append: bool,
    ) -> (i32, Vec<u8>) {
        let stdout_path = dir.join(stdout_name);
        let mut cmd = Command::new("timeout");
        cmd.arg("--signal=KILL")
            .arg("5")
            .arg(built_grep())
            .current_dir(dir)
            .args(args);
        if let Some(name) = stdin_name {
            cmd.stdin(std::fs::File::open(dir.join(name)).unwrap());
        } else {
            cmd.stdin(std::process::Stdio::null());
        }
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .append(append)
            .truncate(!append)
            .open(&stdout_path)
            .unwrap();
        cmd.stdout(file);
        let out = cmd.output().expect("spawn grep");
        (out.status.code().unwrap_or(1), out.stderr)
    }

    #[test]
    fn failed_write_is_one_error() {
        let dir = Scratch::new("full");
        std::fs::write(dir.0.join("f"), "a\n").unwrap();
        for option in ["-n", "-c", "-lZ", "--help"] {
            let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
            let out = Command::new(built_grep())
                .current_dir(&dir.0)
                .args([option, "a", "f", "f"])
                .stdout(full)
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(2), "{option}");
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(err, "grep: write error: No space left on device\n", "{option}");
        }
    }

    #[test]
    fn invert_without_any_pattern_selects_every_line() {
        let (_dir, _d, f) = dir_with_file("none");
        let (code, out, _) = run(&["grep", "-v", "-f", "/dev/null", &f], b"");
        assert_eq!((code, out), (0, std::fs::read(&f).unwrap()));
        assert_eq!(run(&["grep", "-f", "/dev/null", "/missing"], b"").0, 1);
    }

    #[test]
    fn input_equals_output_reports_and_stops() {
        let dir = Scratch::new("eq-out");
        let out = dir.0.join("out");
        std::fs::write(&out, "0\n1\n").unwrap();
        let before = std::fs::read(&out).unwrap();
        let (code, err) = run_same_file(&dir.0, &["0", "out"], Some("out"), "out", true);
        assert_ne!(code, 137, "grep filled the output until timeout");
        assert_eq!(code, 2, "{}", String::from_utf8_lossy(&err));
        assert_eq!(err, b"grep: out: input file is also the output\n");
        assert_eq!(std::fs::read(&out).unwrap(), before);
    }

    #[test]
    fn stdin_equals_output_reports_standard_input() {
        let dir = Scratch::new("eq-stdin");
        let out = dir.0.join("out");
        std::fs::write(&out, "0\n1\n").unwrap();
        let before = std::fs::read(&out).unwrap();
        let (code, err) = run_same_file(&dir.0, &["0", "-"], Some("out"), "out", true);
        assert_ne!(code, 137, "grep filled the output until timeout");
        assert_eq!(code, 2, "{}", String::from_utf8_lossy(&err));
        assert_eq!(
            err,
            b"grep: (standard input): input file is also the output\n"
        );
        assert_eq!(std::fs::read(&out).unwrap(), before);

        let (code, err) = run_same_file(&dir.0, &["0"], Some("out"), "out", true);
        assert_eq!(code, 2, "{}", String::from_utf8_lossy(&err));
        assert_eq!(
            err,
            b"grep: (standard input): input file is also the output\n"
        );
        assert_eq!(std::fs::read(&out).unwrap(), before);
    }

    #[test]
    fn input_equals_output_skipped_for_quiet_and_file_lists() {
        let dir = Scratch::new("eq-skip");
        let out = dir.0.join("out");
        let original = b"0\n1\n";
        std::fs::write(&out, original).unwrap();

        let (code, err) = run_same_file(&dir.0, &["-q", "0", "out"], Some("out"), "out", true);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(std::fs::read(&out).unwrap(), original);

        let (code, err) = run_same_file(&dir.0, &["-m1", "0", "out"], Some("out"), "out", true);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(std::fs::read(&out).unwrap(), b"0\n1\n0\n");

        std::fs::write(&out, original).unwrap();
        let (code, err) = run_same_file(&dir.0, &["-l", "0", "out"], Some("out"), "out", true);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(std::fs::read(&out).unwrap(), b"0\n1\nout\n");

        std::fs::write(&out, original).unwrap();
        let (code, err) = run_same_file(&dir.0, &["-L", "0", "out"], Some("out"), "out", true);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(std::fs::read(&out).unwrap(), original);
    }

    #[test]
    fn input_equals_output_truncate_reports() {
        let dir = Scratch::new("eq-trunc");
        let out = dir.0.join("out");
        std::fs::write(&out, "0\n1\n").unwrap();
        let (code, err) = run_same_file(&dir.0, &["0", "out"], None, "out", false);
        assert_ne!(code, 137, "grep filled the output until timeout");
        assert_eq!(code, 2, "{}", String::from_utf8_lossy(&err));
        assert_eq!(err, b"grep: out: input file is also the output\n");
        assert_eq!(std::fs::read(&out).unwrap(), b"");
    }

    #[test]
    fn different_output_file_is_unaffected() {
        let dir = Scratch::new("eq-other");
        std::fs::write(dir.0.join("other"), "0\n").unwrap();
        let out = dir.0.join("out");
        std::fs::write(&out, "1\n").unwrap();
        let (code, err) = run_same_file(&dir.0, &["0", "other"], Some("out"), "out", true);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(std::fs::read(&out).unwrap(), b"1\n0\n");
    }
}
