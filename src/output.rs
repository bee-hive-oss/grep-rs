use std::collections::VecDeque;
use std::io::{self, Write};

use crate::cli::Cfg;
use crate::regex;
use crate::search::match_spans;

pub(crate) fn write_count(
    stdout: &mut dyn Write,
    name: &str,
    show_name: bool,
    null_names: bool,
    count: u64,
) -> io::Result<()> {
    if show_name {
        write_name_prefix(stdout, name, null_names)?;
    }
    writeln!(stdout, "{count}")?;
    Ok(())
}

pub(crate) fn write_filename(
    stdout: &mut dyn Write,
    name: &str,
    null_names: bool,
) -> io::Result<()> {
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
pub(crate) struct LineHead<'a> {
    pub(crate) name: &'a str,
    pub(crate) show_name: bool,
    pub(crate) lineno: Option<u64>,
    pub(crate) byte_off: Option<u64>,
    /// Selected lines use `:`. Context lines use `-`.
    pub(crate) selected: bool,
    pub(crate) null_names: bool,
}

pub(crate) fn write_line(
    stdout: &mut dyn Write,
    head: &LineHead<'_>,
    buf: &[u8],
) -> io::Result<()> {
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

pub(crate) fn write_only_matches(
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

pub(crate) struct Held {
    buf: Vec<u8>,
    lineno: u64,
    start: u64,
}

/// One file's context window. The ring keeps at most `-B` unseen lines, so a
/// huge `-B` stays bounded by the lines actually read.
pub(crate) struct CtxOut<'a> {
    pub(crate) name: &'a str,
    pub(crate) show_name: bool,
    pub(crate) cfg: &'a Cfg,
    pub(crate) ring: VecDeque<Held>,
    pub(crate) pending_after: u64,
    pub(crate) emitted: bool,
    pub(crate) last_lineno: u64,
}

impl CtxOut<'_> {
    pub(crate) fn observe(
        &mut self,
        stdout: &mut dyn Write,
        buf: &[u8],
        lineno: u64,
        start: u64,
        selected: bool,
        compiled: &[regex::Regex],
    ) -> io::Result<()> {
        if selected {
            let first = self.ring.front().map(|held| held.lineno).unwrap_or(lineno);
            if self.emitted && first > self.last_lineno.saturating_add(1) {
                self.separator(stdout)?;
            }
            while let Some(held) = self.ring.pop_front() {
                self.emit(stdout, &held.buf, held.lineno, held.start, false, compiled)?;
            }
            self.emit(stdout, buf, lineno, start, true, compiled)?;
            self.pending_after = self.cfg.after;
            return Ok(());
        }
        if self.pending_after > 0 {
            self.emit(stdout, buf, lineno, start, false, compiled)?;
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

    fn separator(&mut self, stdout: &mut dyn Write) -> io::Result<()> {
        if let Some(sep) = &self.cfg.group_sep {
            stdout.write_all(sep)?;
            stdout.write_all(b"\n")?;
        }
        Ok(())
    }

    fn emit(
        &mut self,
        stdout: &mut dyn Write,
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
                    stdout,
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
            stdout,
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

/// Wave 1 hook. `-T` is still an unrecognized option.
pub(crate) fn parse_initial_tab_short(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, "-T", stderr))
}

/// Wave 1 hook. `--initial-tab` is still an unrecognized option.
pub(crate) fn parse_initial_tab_long(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, arg, stderr))
}
