use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;

use crate::cli::Cfg;
use crate::regex;
use crate::search::{is_garbled, match_spans};

/// Digits in `INTMAX_MAX`. GNU uses this when the file size is not a regular
/// file's `st_size` (standard input, a pipe, a device).
const UNKNOWN_OFFSET_WIDTH: usize = 19;

// `search` calls `write_line` with no `Cfg`, and this ticket cannot change
// that call. The parser stashes `-T` on the thread that is about to print.
// A later `drive` in the same test that also passes `-T` sets it again
// before printing. Paths that already hold `Cfg` refresh the stash from
// `cfg.initial_tab`.
thread_local! {
    static INITIAL_TAB: Cell<bool> = const { Cell::new(false) };
    /// `-z`: printed records end in NUL. `write_line` has no `Cfg`, same as `-T`.
    static NULL_DATA: Cell<bool> = const { Cell::new(false) };
    static WIDTH_CACHE: RefCell<Option<WidthHit>> = const { RefCell::new(None) };
}

struct WidthHit {
    name: OsString,
    line_numbers: bool,
    width: usize,
}

fn tab_enabled() -> bool {
    INITIAL_TAB.with(|flag| flag.get())
}

fn sync_tab(cfg: &Cfg) {
    INITIAL_TAB.with(|flag| flag.set(cfg.initial_tab));
    sync_null_data(cfg.null_data);
}

/// Record delimiter for `write_line`. Callers that hold `Cfg` refresh this
/// before printing, and the `-z` parser sets it when the flag is seen.
pub(crate) fn sync_null_data(on: bool) {
    NULL_DATA.with(|flag| flag.set(on));
}

fn record_delim() -> u8 {
    NULL_DATA.with(|flag| if flag.get() { 0 } else { b'\n' })
}

fn enable_initial_tab(ps: &mut crate::cli::Parse<'_>) {
    ps.cfg.initial_tab = true;
    INITIAL_TAB.with(|flag| flag.set(true));
    // The next command may stat a different size for the same path.
    WIDTH_CACHE.with(|slot| *slot.borrow_mut() = None);
}

fn decimal_digits(n: u64) -> usize {
    if n == 0 { 1 } else { n.ilog10() as usize + 1 }
}

/// Regular-file size, if this name is a path GNU would take `st_size` from.
/// `(standard input)` is the label `visit` uses, not a path.
fn usable_file_len(name: &OsStr) -> Option<u64> {
    if name == "(standard input)" {
        return None;
    }
    let meta = std::fs::metadata(name).ok()?;
    if meta.is_file() {
        Some(meta.len())
    } else {
        None
    }
}

/// GNU's `offset_width`: digits of the file size, plus one when `-n` is on
/// so a size of `10^k - 1` still pads the origin-1 line number. Unknown
/// sizes use the width of `intmax`.
fn offset_width(name: &OsStr, line_numbers: bool) -> usize {
    WIDTH_CACHE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(hit) = slot.as_ref()
            && hit.line_numbers == line_numbers
            && hit.name == name
        {
            return hit.width;
        }
        let width = match usable_file_len(name) {
            Some(size) => {
                let mut num = size;
                if line_numbers && num < i64::MAX as u64 {
                    num += 1;
                }
                decimal_digits(num)
            }
            None => UNKNOWN_OFFSET_WIDTH,
        };
        *slot = Some(WidthHit {
            name: name.to_owned(),
            line_numbers,
            width,
        });
        width
    })
}

pub(crate) fn write_count(
    stdout: &mut dyn Write,
    name: &OsStr,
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
    name: &OsStr,
    null_names: bool,
) -> io::Result<()> {
    stdout.write_all(name.as_bytes())?;
    if null_names {
        stdout.write_all(&[0])
    } else {
        stdout.write_all(b"\n")
    }
}

fn write_name_prefix(stdout: &mut dyn Write, name: &OsStr, null_names: bool) -> io::Result<()> {
    stdout.write_all(name.as_bytes())?;
    if null_names {
        stdout.write_all(&[0])
    } else {
        write!(stdout, ":")
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LineHead<'a> {
    pub(crate) name: &'a OsStr,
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
        stdout.write_all(head.name.as_bytes())?;
        if head.null_names {
            stdout.write_all(&[0])?;
        } else {
            stdout.write_all(&[sep])?;
        }
    }
    let tab = tab_enabled();
    let width = if tab && (head.lineno.is_some() || head.byte_off.is_some()) {
        offset_width(head.name, head.lineno.is_some())
    } else {
        0
    };
    if let Some(lineno) = head.lineno {
        if tab {
            write!(stdout, "{lineno:>width$}")?;
        } else {
            write!(stdout, "{lineno}")?;
        }
        stdout.write_all(&[sep])?;
    }
    if let Some(off) = head.byte_off {
        if tab {
            write!(stdout, "{off:>width$}")?;
        } else {
            write!(stdout, "{off}")?;
        }
        stdout.write_all(&[sep])?;
    }
    // GNU inserts the tab only when a prefix was printed and the content
    // itself is non-empty. An empty line keeps `1:` with no tab.
    if tab
        && !buf.is_empty()
        && (head.show_name || head.lineno.is_some() || head.byte_off.is_some())
    {
        stdout.write_all(b"\t")?;
    }
    stdout.write_all(buf)?;
    stdout.write_all(&[record_delim()])?;
    Ok(())
}

/// Returns whether some match was left out, see `is_garbled`.
pub(crate) fn write_only_matches(
    stdout: &mut dyn Write,
    cfg: &Cfg,
    compiled: &[regex::Regex],
    head: &LineHead<'_>,
    start: u64,
    buf: &[u8],
) -> io::Result<bool> {
    sync_tab(cfg);
    let mut garbled = false;
    for (s, e) in match_spans(buf, cfg, compiled) {
        if is_garbled(cfg, &buf[s..e]) {
            garbled = true;
            continue;
        }
        let off = start + s as u64;
        write_line(
            stdout,
            &LineHead {
                byte_off: cfg.byte_offset.then_some(off),
                ..*head
            },
            &buf[s..e],
        )?;
    }
    Ok(garbled)
}

pub(crate) struct Held {
    buf: Vec<u8>,
    lineno: u64,
    start: u64,
}

/// One file's context window. The ring keeps at most `-B` unseen lines, so a
/// huge `-B` stays bounded by the lines actually read.
pub(crate) struct CtxOut<'a> {
    pub(crate) name: &'a OsStr,
    pub(crate) show_name: bool,
    pub(crate) cfg: &'a Cfg,
    pub(crate) ring: VecDeque<Held>,
    pub(crate) pending_after: u64,
    /// See `Run::group_open`.
    pub(crate) group_open: bool,
    /// The last line printed from this file.
    pub(crate) last_lineno: Option<u64>,
    /// The last selected line of this file, printed or left out.
    pub(crate) last_selected: Option<u64>,
    /// See `is_garbled`.
    pub(crate) garbled: bool,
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
            // Lines that were left out count too, although the ring may lack them.
            let first = lineno.saturating_sub(self.cfg.before);
            // With `-v`, GNU prints neighbors in one go, so nothing sets them apart.
            let neighbor = self.cfg.invert && self.last_selected == Some(lineno - 1);
            let follows = neighbor || self.last_lineno.is_some_and(|last| first <= last + 1);
            if self.group_open && !follows {
                self.separator(stdout)?;
            }
            while let Some(held) = self.ring.pop_front() {
                self.emit(stdout, &held.buf, held.lineno, held.start, false, compiled)?;
            }
            self.emit(stdout, buf, lineno, start, true, compiled)?;
            self.group_open = true;
            self.last_selected = Some(lineno);
            if self.cfg.only_matching || !is_garbled(self.cfg, buf) {
                self.pending_after = self.cfg.after;
                return Ok(());
            }
            // The line was left out. It is still context for the next group.
            self.pending_after = 0;
            if self.cfg.after > 0 {
                // GNU now goes on as if it had printed everything before line 1.
                self.last_lineno.get_or_insert(0);
            }
        }
        if self.pending_after > 0 {
            self.emit(stdout, buf, lineno, start, false, compiled)?;
            self.pending_after -= 1;
            if self.last_lineno == Some(lineno) {
                return Ok(());
            }
            // Left out: that ends the group, as in GNU grep.
            self.pending_after = 0;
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
            // GNU's prtext always ends the group separator with '\n', even
            // when -z sets the record delimiter to NUL.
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
        sync_tab(self.cfg);
        if !self.cfg.only_matching && is_garbled(self.cfg, buf) {
            self.garbled = true;
            return Ok(());
        }
        self.last_lineno = Some(lineno);
        if self.cfg.only_matching {
            // With `-v` the context lines are the ones that hold matches.
            if selected != self.cfg.invert {
                self.garbled |= write_only_matches(
                    stdout,
                    self.cfg,
                    compiled,
                    &LineHead {
                        name: self.name,
                        show_name: self.show_name,
                        lineno: self.cfg.line_number.then_some(lineno),
                        byte_off: None,
                        selected,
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

/// `-T` inside a cluster. The cluster continues; this flag takes no value.
pub(crate) fn parse_initial_tab_short(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    _inline: Option<&str>,
    _stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    enable_initial_tab(ps);
    Ok(())
}

/// `--initial-tab`. An attached value is an error, same as other flags.
pub(crate) fn parse_initial_tab_long(
    ps: &mut crate::cli::Parse<'_>,
    _arg: &str,
    inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    if inline.is_some() {
        let name = ps.name;
        let _ = writeln!(
            stderr,
            "{name}: option '--initial-tab' doesn't allow an argument"
        );
        let _ = crate::cli::usage(ps.name, stderr);
        return Err(2);
    }
    enable_initial_tab(ps);
    Ok(())
}

/// `--label` is not implemented. Reject the argument exactly as written.
pub(crate) fn parse_label_long(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, arg, stderr))
}

/// `--line-buffered` is not implemented. Reject the argument exactly as written.
pub(crate) fn parse_line_buffered_long(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, arg, stderr))
}

/// `--color` and `--colour` are not implemented. Reject the argument as written.
pub(crate) fn parse_color_long(
    ps: &mut crate::cli::Parse<'_>,
    arg: &str,
    _inline: Option<&str>,
    stderr: &mut dyn std::io::Write,
) -> Result<(), i32> {
    Err(crate::cli::bad_opt(ps.name, arg, stderr))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::path::PathBuf;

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

    /// Thirteen 2-byte lines. `a` is on lines 1, 3, 5, and 13. Size is 26.
    fn lines_26() -> Vec<u8> {
        let mut buf = Vec::with_capacity(26);
        for i in 1..=13 {
            if matches!(i, 1 | 3 | 5 | 13) {
                buf.extend_from_slice(b"a\n");
            } else {
                buf.extend_from_slice(b"x\n");
            }
        }
        assert_eq!(buf.len(), 26);
        buf
    }

    struct Scratch {
        path: PathBuf,
    }

    impl Scratch {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "grep-rs-tab-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn write(&self, name: &str, bytes: &[u8]) -> String {
            let path = self.path.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, bytes).unwrap();
            path.display().to_string()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn groups_of_two_files_are_set_apart() {
        let dir = Scratch::new("groups");
        let f = dir.write("f", b"a\nb\n");
        let g = dir.write("g", b"a\n");
        let bin = dir.write("bin", b"a\0\n");
        let both = |sep: &str| format!("{f}:a\n{f}-b\n{sep}{g}:a\n").into_bytes();
        assert_eq!(run(&["grep", "-A1", "a", &f, &g], b"").1, both("--\n"));
        assert_eq!(run(&["grep", "-C1", "--group-separator=", "a", &f, &g], b"").1, both("\n"));
        let args = ["grep", "-A1", "--no-group-separator", "a", &f, &g];
        assert_eq!(run(&args, b"").1, both(""));
        // A match in a binary file counts, although it is only a message.
        let (_, out, _) = run(&["grep", "-hA0", "a", &bin, &g], b"");
        assert_eq!(out, b"--\na\n");
        let (_, out, _) = run(&["grep", "-hA1", "a", "/dev/null", &g], b"");
        assert_eq!(out, b"a\n");
    }

    #[test]
    fn unreadable_input_still_counts_as_a_file() {
        let dir = Scratch::new("unread");
        let f = dir.write("d/f", b"a\n");
        let d = dir.path.join("d").display().to_string();
        let message = format!("grep: {d}: Is a directory\n").into_bytes();
        for (options, out) in [
            ("-c", format!("{d}:0\n{f}:1\n")),
            ("-L", format!("{d}\n")),
            ("-l", format!("{f}\n")),
        ] {
            let got = run(&["grep", options, "a", &d, &f], b"");
            assert_eq!(got, (2, out.into_bytes(), message.clone()), "{options}");
        }
    }

    #[test]
    fn initial_tab_without_prefix_changes_nothing() {
        let dir = Scratch::new("plain");
        let f = dir.write("f", &lines_26());
        let (code, out, err) = run(&["grep", "-T", "a", &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"a\na\na\na\n");
    }

    #[test]
    fn initial_tab_aligns_line_numbers() {
        let dir = Scratch::new("n");
        let f = dir.write("f", &lines_26());
        let (code, out, err) = run(&["grep", "-T", "-n", "a", &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b" 1:\ta\n 3:\ta\n 5:\ta\n13:\ta\n");

        // `-T` inside a cluster does not swallow the following flag.
        let (code, out, err) = run(&["grep", "-Tn", "a", &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b" 1:\ta\n 3:\ta\n 5:\ta\n13:\ta\n");

        // Size 9 with `-n` is digits of 9 + 1 = 10, so the field is 2 wide.
        // An empty line has a prefix but no tab.
        let nine = dir.write("nine", b"aaaaaaaa\n");
        let (code, out, err) = run(&["grep", "-T", "-n", "a", &nine], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b" 1:\taaaaaaaa\n");
        let empty = dir.write("empty", b"\n");
        let (code, out, err) = run(&["grep", "-T", "-n", "^$", &empty], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"1:\n");
    }

    #[test]
    fn initial_tab_aligns_byte_offsets() {
        let dir = Scratch::new("b");
        let f = dir.write("f", &lines_26());
        let (code, out, err) = run(&["grep", "-T", "-b", "a", &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b" 0:\ta\n 4:\ta\n 8:\ta\n24:\ta\n");

        // Without `-n`, width is the digits of the size itself. 9 is one digit.
        let nine = dir.write("nine", b"aaaaaaaa\n");
        let (code, out, err) = run(&["grep", "-T", "-b", "a", &nine], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"0:\taaaaaaaa\n");
    }

    #[test]
    fn initial_tab_aligns_line_number_and_byte_offset() {
        let dir = Scratch::new("nb");
        let f = dir.write("f", &lines_26());
        let (code, out, err) = run(&["grep", "-T", "-n", "-b", "a", &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b" 1: 0:\ta\n 3: 4:\ta\n 5: 8:\ta\n13:24:\ta\n");
    }

    #[test]
    fn initial_tab_after_file_name() {
        let dir = Scratch::new("name");
        let f = dir.write("f", &lines_26());
        let sub = dir.write("d/f1", b"x\na\n");
        let (code, out, err) = run(&["grep", "-T", "a", &f, &sub], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        let mut expect = Vec::new();
        for _ in 0..4 {
            expect.extend(format!("{f}:\ta\n").into_bytes());
        }
        expect.extend(format!("{sub}:\ta\n").into_bytes());
        assert_eq!(out, expect);

        let (code, out, err) = run(&["grep", "-T", "-H", "-n", "a", &f, &sub], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        let expect = format!("{f}: 1:\ta\n{f}: 3:\ta\n{f}: 5:\ta\n{f}:13:\ta\n{sub}:2:\ta\n");
        assert_eq!(out, expect.into_bytes());

        let (code, out, err) = run(&["grep", "-T", "-H", "-Z", "a", &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        let mut expect = Vec::new();
        for _ in 0..4 {
            expect.extend(f.as_bytes());
            expect.extend_from_slice(b"\0\ta\n");
        }
        assert_eq!(out, expect);
    }

    #[test]
    fn initial_tab_stdin_uses_19_wide_field() {
        let (code, out, err) = run(&["grep", "-T", "-n", "a"], b"a\n");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        let mut expect = vec![b' '; 18];
        expect.extend_from_slice(b"1:\ta\n");
        assert_eq!(out, expect);
    }

    #[test]
    fn initial_tab_on_context_lines_but_not_group_separator() {
        let dir = Scratch::new("ctx");
        let f = dir.write("f", &lines_26());
        let (code, out, err) = run(&["grep", "-T", "-n", "-A1", "a", &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(
            out,
            b" 1:\ta\n 2-\tx\n 3:\ta\n 4-\tx\n 5:\ta\n 6-\tx\n--\n13:\ta\n"
        );
    }

    #[test]
    fn initial_tab_leaves_count_and_file_lists_alone() {
        let dir = Scratch::new("list");
        let f = dir.write("f", &lines_26());
        let (code, out, err) = run(&["grep", "-T", "-c", "a", &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"4\n");

        let (code, out, err) = run(&["grep", "-T", "-H", "-c", "a", &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{f}:4\n").into_bytes());

        let (code, out, err) = run(&["grep", "-T", "-l", "a", &f], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{f}\n").into_bytes());

        let (code, out, err) = run(&["grep", "-T", "-L", "b", &f], b"");
        assert_eq!(code, 1);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{f}\n").into_bytes());
    }

    #[test]
    fn initial_tab_long_option_rejects_argument() {
        let (code, out, err) = run(&["grep", "--initial-tab=x", "a"], b"a\n");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        assert_eq!(
            err,
            b"grep: option '--initial-tab' doesn't allow an argument\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n"
        );
    }

    fn unrecognized(opt: &str) -> Vec<u8> {
        format!("grep: unrecognized option '{opt}'\nTry 'grep --help' for more information.\n")
            .into_bytes()
    }

    #[test]
    fn null_data_ends_records_with_nul() {
        assert_out(&["grep", "-z", "a"], b"a\0b\nc\0d", 0, b"a\0");
        assert_out(&["grep", "-z", "."], b"a\0b\nc\0d", 0, b"a\0b\nc\0d\0");
        assert_out(&["grep", "-z", "-o", "c"], b"a\0b\nc\0d", 0, b"c\0");
        assert_out(
            &["grep", "-z", "-n", "-o", "."],
            b"a\0b\nc\0",
            0,
            b"1:a\x002:b\x002:\n\x002:c\0",
        );

        // `-T` still inserts its tab. The record end is NUL, not a newline.
        let dir = Scratch::new("z-tab");
        let f = dir.write("f", b"a\0b\nc\0d");
        assert_out(&["grep", "-z", "-T", "-n", "c", &f], b"", 0, b"2:\tb\nc\0");

        // No `-z`: the same writer still ends lines with a newline.
        assert_out(&["grep", "a"], b"a\nb\n", 0, b"a\n");
    }

    #[test]
    fn null_data_count_and_file_lists_keep_newline() {
        let (code, out, err) = run(&["grep", "-z", "-c", "."], b"a\0b\nc\0d");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"3\n");

        let dir = Scratch::new("z-list");
        let z = dir.write("z", b"a");
        let f1 = dir.write("f1", b"a\nb\n");
        let (code, out, err) = run(&["grep", "-z", "-H", "a", &z, &f1], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, format!("{z}:a\0{f1}:a\nb\n\0").into_bytes());

        let (code, out, err) = run(&["grep", "-z", "--null", "-H", "a", &z, &z], b"");
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        let mut expect = Vec::new();
        expect.extend(z.as_bytes());
        expect.push(0);
        expect.extend_from_slice(b"a\0");
        expect.extend(z.as_bytes());
        expect.push(0);
        expect.extend_from_slice(b"a\0");
        assert_eq!(out, expect);

        assert_out(
            &["grep", "-z", "-l", "a", &z],
            b"",
            0,
            format!("{z}\n").as_bytes(),
        );
        assert_out(
            &["grep", "-z", "-L", "nope", &z],
            b"",
            1,
            format!("{z}\n").as_bytes(),
        );

        let mut nul_name = z.as_bytes().to_vec();
        nul_name.push(0);
        assert_out(&["grep", "-z", "-Z", "-l", "a", &z], b"", 0, &nul_name);

        assert_out(
            &["grep", "-z", "-H", "-c", ".", &f1],
            b"",
            0,
            format!("{f1}:1\n").as_bytes(),
        );
    }

    #[test]
    fn null_data_context_uses_nul() {
        let data = b"a\0b\nc\0d";
        let (code, out, err) = run(&["grep", "-z", "-A1", "b"], data);
        assert_eq!(code, 0);
        assert!(err.is_empty(), "{err:?}");
        assert_eq!(out, b"b\nc\0d\0");

        assert_out(&["grep", "-z", "-B1", "c"], data, 0, b"a\0b\nc\0");
        assert_out(
            &["grep", "-z", "-n", "-C1", "b"],
            b"a\0b\nc\0d\0e",
            0,
            b"1-a\x002:b\nc\x003-d\0",
        );

        // A gap prints the group separator. GNU ends that separator with a newline.
        assert_out(
            &["grep", "-z", "-n", "-A1", "a"],
            b"a\0x\0y\0a\0",
            0,
            b"1:a\x002-x\0--\n4:a\0",
        );
        assert_out(
            &["grep", "-z", "--group-separator=ZZ", "-n", "-A1", "a"],
            b"a\0x\0y\0a\0",
            0,
            b"1:a\x002-x\0ZZ\n4:a\0",
        );
    }

    #[test]
    fn label_line_buffered_and_color_hooks_still_reject() {
        let args = [
            "--label",
            "--label=L",
            "--line-buffered",
            "--line-buffered=x",
            "--color",
            "--color=always",
            "--colour=never",
            "--lab=L",
        ];
        for arg in args {
            let (code, out, err) = run(&["grep", arg, "a"], b"a\n");
            assert_eq!(code, 2, "{arg}");
            assert!(out.is_empty(), "{arg} {out:?}");
            assert_eq!(err, unrecognized(arg), "{arg}");
        }
    }
}
