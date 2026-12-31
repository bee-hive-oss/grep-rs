use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

use crate::cli::{Cfg, DirAction, Run};
use crate::exclude::file_excluded;
use crate::regex;
use crate::search::{SearchOut, search_reader};

pub(crate) fn report_io(
    name: &str,
    path: &str,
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
        _ => return report_io_owned(name, path, &err.to_string(), stderr),
    };
    let _ = writeln!(stderr, "{name}: {path}: {msg}");
}

fn report_io_owned(name: &str, path: &str, msg: &str, stderr: &mut dyn Write) {
    let _ = writeln!(stderr, "{name}: {path}: {msg}");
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
    if job.cfg.quiet && job.run.matched {
        return;
    }
    if path.as_os_str() == "-" {
        let label = "(standard input)";
        let cfg = job.cfg;
        let compiled = job.compiled;
        let name = job.name;
        let result = search_reader(
            label,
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
        match job.cfg.directories {
            DirAction::Skip => return,
            DirAction::Read => {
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
            DirAction::Recurse => {}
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
    // `-d skip` drops a symlink to a directory and still reads a symlink to a file.
    if job.cfg.directories == DirAction::Skip
        && meta.file_type().is_symlink()
        && fs::metadata(path).is_ok_and(|target| target.is_dir())
    {
        return;
    }
    // `-D skip` ignores fifos, sockets, and device nodes. Stdin never reaches here.
    if job.cfg.devices_skip && is_device(&meta) {
        return;
    }
    let shown = path.display().to_string();
    if file_excluded(&shown, &job.cfg.excludes, command_line) {
        return;
    }
    match File::open(path) {
        Ok(file) => {
            let cfg = job.cfg;
            let compiled = job.compiled;
            let name = job.name;
            if let Err(err) = search_reader(
                &shown,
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

fn is_device(meta: &fs::Metadata) -> bool {
    let kind = meta.file_type();
    kind.is_fifo() || kind.is_char_device() || kind.is_block_device() || kind.is_socket()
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
        rest.to_string()
    };
    set_directory(ps, &raw, stderr)
}

pub(crate) fn parse_directories_long(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    inline: Option<&str>,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let raw = if let Some(v) = inline {
        v.to_string()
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
    set_directory(ps, &raw, stderr)
}

fn set_devices(
    ps: &mut crate::cli::Parse<'_>,
    raw: &str,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    match raw {
        "read" => ps.cfg.devices_skip = false,
        "skip" => ps.cfg.devices_skip = true,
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
        rest.to_string()
    };
    set_devices(ps, &raw, stderr)
}

pub(crate) fn parse_devices_long(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    inline: Option<&str>,
    stderr: &mut dyn Write,
) -> Result<(), i32> {
    let raw = if let Some(v) = inline {
        v.to_string()
    } else if ps.i + 1 >= ps.args.len() {
        let name = ps.name;
        let _ = writeln!(stderr, "{name}: option '--devices' requires an argument");
        let _ = crate::cli::usage(ps.name, stderr);
        return Err(2);
    } else {
        ps.i += 1;
        ps.args[ps.i].clone()
    };
    set_devices(ps, &raw, stderr)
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
    use std::path::PathBuf;
    use std::process::Command;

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
}
