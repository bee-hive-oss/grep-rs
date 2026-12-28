use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::cli::{Cfg, Run};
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

/// Wave 1 hook. `-d` is still an unrecognized option.
pub(crate) fn parse_directories_short(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, "-d", stderr))
}

/// Wave 1 hook. `--directories` is still an unrecognized option.
pub(crate) fn parse_directories_long(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, arg, stderr))
}

/// Wave 1 hook. `-D` is still an unrecognized option.
pub(crate) fn parse_devices_short(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, "-D", stderr))
}

/// Wave 1 hook. `--devices` is still an unrecognized option.
pub(crate) fn parse_devices_long(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, arg, stderr))
}
