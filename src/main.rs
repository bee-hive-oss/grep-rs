//! Faithful Rust port of GNU grep 3.12.
//!
//! `--exclude-from` is read once into one list and applied to every file
//! operand. A second open of a FIFO or of stdin is what hangs GNU grep 3.12.

mod chars;
mod cli;
mod exclude;
mod files;
mod output;
mod regex;
mod search;

use std::env;
use std::ffi::OsString;
use std::process;

use cli::dispatch;

// The tests below call these through `use super::*`. A glob import does not
// count as a use of the import for `unused_imports`.
#[cfg(test)]
#[allow(unused_imports)]
use cli::{drive, help_text, lines_from, version_text};
#[cfg(test)]
#[allow(unused_imports)]
use exclude::{file_excluded, glob_match};
#[cfg(test)]
#[allow(unused_imports)]
use std::fs;
#[cfg(test)]
#[allow(unused_imports)]
use std::path::{Path, PathBuf};

fn main() {
    let args: Vec<OsString> = env::args_os().collect();
    let code = dispatch(&args);
    if code != 0 {
        process::exit(code);
    }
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

    fn run_grep_bytes(args: &[&str], stdin: &[u8]) -> (i32, Vec<u8>, Vec<u8>) {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let mut input = Cursor::new(stdin);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = drive(&owned, &mut input, &mut out, &mut err);
        (code, out, err)
    }

    fn assert_grep(args: &[&str], stdin: &[u8], code: i32, out: &[u8], err: &[u8]) {
        let (got_code, got_out, got_err) = run_grep_bytes(args, stdin);
        assert_eq!(
            (got_code, got_out.as_slice(), got_err.as_slice()),
            (code, out, err),
            "args {args:?}\nstdout {}\nstderr {}",
            String::from_utf8_lossy(&got_out),
            String::from_utf8_lossy(&got_err)
        );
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
        let stored = lines_from(body.as_bytes());
        assert_eq!(stored.len(), 20_000);
        let bytes: usize = stored.iter().map(|pat| pat.len()).sum();
        assert!(bytes < 400_000, "{bytes}");
        assert!(stored.iter().all(|pat| !pat.contains(&b'|')));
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

    #[test]
    fn binary_files_follow_gnu() {
        let sample = b"a\0b\nfoo\n";
        let msg = b"grep: (standard input): binary file matches\n";
        assert_grep(&["grep", "foo"], sample, 0, b"", msg);
        assert_grep(&["grep", "a"], sample, 0, b"", msg);
        assert_grep(&["grep", "-a", "a"], sample, 0, b"a\0b\n", b"");
        assert_grep(&["grep", "--text", "a"], sample, 0, b"a\0b\n", b"");
        assert_grep(&["grep", "-c", "a"], sample, 0, b"1\n", b"");
        assert_grep(&["grep", "-I", "a"], sample, 1, b"", b"");
        assert_grep(&["grep", "--binary-files=text", "foo"], sample, 0, b"foo\n", b"");
        assert_grep(
            &["grep", "--binary-files", "text", "foo"],
            sample,
            0,
            b"foo\n",
            b"",
        );
        assert_grep(&["grep", "--binary-files=without-match", "foo"], sample, 1, b"", b"");
        assert_grep(&["grep", "--binary-files=binary", "foo"], sample, 0, b"", msg);
        assert_grep(
            &["grep", "--binary-files=bogus", "foo"],
            sample,
            2,
            b"",
            b"grep: unknown binary-files type\n",
        );
        assert_grep(
            &["grep", "--binary-files=", "foo"],
            sample,
            2,
            b"",
            b"grep: unknown binary-files type\n",
        );
        assert_grep(
            &["grep", "--binary-files"],
            sample,
            2,
            b"",
            b"grep: option '--binary-files' requires an argument\n\
Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Try 'grep --help' for more information.\n",
        );
        assert_grep(&["grep", "-q", "a"], sample, 0, b"", b"");
        assert_grep(&["grep", "-l", "a"], sample, 0, b"(standard input)\n", b"");
        assert_grep(&["grep", "-L", "a"], sample, 0, b"", b"");
        assert_grep(&["grep", "-L", "zzz"], sample, 1, b"(standard input)\n", b"");
        assert_grep(&["grep", "zzz"], sample, 1, b"", b"");
        assert_grep(&["grep", "-s", "a"], sample, 0, b"", msg);
        assert_grep(&["grep", "a"], b"a\0", 0, b"", msg);
        assert_grep(&["grep", "-H", "foo"], sample, 0, b"", msg);
        assert_grep(&["grep", "-h", "foo"], sample, 0, b"", msg);
        assert_grep(&["grep", "-nH", "foo"], sample, 0, b"", msg);
        assert_grep(&["grep", "-aI", "a"], sample, 1, b"", b"");
        assert_grep(&["grep", "-Ia", "a"], sample, 0, b"a\0b\n", b"");
        assert_grep(
            &["grep", "--text", "--binary-files=without-match", "a"],
            sample,
            1,
            b"",
            b"",
        );
        assert_grep(
            &["grep", "--binary-files=without-match", "--text", "a"],
            sample,
            0,
            b"a\0b\n",
            b"",
        );
        assert_grep(&["grep", "-I", "-c", "a"], sample, 1, b"0\n", b"");
        assert_grep(&["grep", "-I", "-l", "a"], sample, 1, b"", b"");
        assert_grep(&["grep", "-I", "-q", "a"], sample, 1, b"", b"");
        assert_grep(&["grep", "-I", "-L", "a"], sample, 1, b"(standard input)\n", b"");
        assert_grep(
            &["grep", "--binary-files=without-match", "-c", "a"],
            sample,
            1,
            b"0\n",
            b"",
        );
        assert_grep(&["grep", "-c", "foo"], sample, 0, b"1\n", b"");
        assert_grep(&["grep", "-l", "foo"], sample, 0, b"(standard input)\n", b"");
        assert_grep(&["grep", "-v", "zzz"], sample, 0, b"", msg);
        assert_grep(&["grep", "-v", "a"], sample, 0, b"", msg);
        assert_grep(&["grep", "-e", ""], b"a\0b\n", 0, b"", msg);
        assert_grep(&["grep", "-x", ""], b"a\0\n\n", 0, b"", msg);
        assert_grep(&["grep", "a"], b"\0", 1, b"", b"");
        // A NUL splits the line before matching. `-a` keeps the raw bytes.
        assert_grep(&["grep", "-c", "."], sample, 0, b"3\n", b"");
        assert_grep(&["grep", "-a", "-c", "."], sample, 0, b"2\n", b"");
        assert_grep(&["grep", "-c", "^a$"], sample, 0, b"1\n", b"");
        assert_grep(&["grep", "-a", "-c", "^a$"], sample, 1, b"0\n", b"");
        assert_grep(&["grep", "^a$"], sample, 0, b"", msg);
        assert_grep(&["grep", "a.b"], sample, 1, b"", b"");
        assert_grep(&["grep", "-a", "a.b"], sample, 0, b"a\0b\n", b"");
        assert_grep(&["grep", "-c", "-v", "zzz"], b"a\0b\n", 0, b"2\n", b"");
        assert_grep(&["grep", "-c", "-o", "a"], b"a\0a\n", 0, b"2\n", b"");
        assert_grep(&["grep", "-o", "a"], sample, 0, b"", msg);
        assert_grep(&["grep", "-q", "a.b"], sample, 1, b"", b"");
        assert_grep(&["grep", "-l", "a.b"], sample, 1, b"", b"");
        assert_grep(&["grep", "-L", "a.b"], sample, 1, b"(standard input)\n", b"");
        assert_grep(&["grep", "-L", "b"], sample, 0, b"", b"");

        let dir = Scratch::new("binary");
        let bin = dir.path().join("a.bin");
        let text = dir.path().join("b.txt");
        fs::write(&bin, b"x\0\nfoo\n").unwrap();
        fs::write(&text, b"foo\n").unwrap();
        let bin_s = bin.display().to_string();
        let text_s = text.display().to_string();
        let file_msg = format!("grep: {bin_s}: binary file matches\n");
        assert_grep(&["grep", "foo", &bin_s], b"", 0, b"", file_msg.as_bytes());
        assert_grep(&["grep", "-H", "foo", &bin_s], b"", 0, b"", file_msg.as_bytes());
        assert_grep(&["grep", "-h", "foo", &bin_s], b"", 0, b"", file_msg.as_bytes());
        assert_grep(&["grep", "-a", "foo", &bin_s], b"", 0, b"foo\n", b"");
        assert_grep(&["grep", "-c", "foo", &bin_s], b"", 0, b"1\n", b"");
        assert_grep(&["grep", "-l", "foo", &bin_s], b"", 0, format!("{bin_s}\n").as_bytes(), b"");
        assert_grep(&["grep", "-lZ", "foo", &bin_s], b"", 0, format!("{bin_s}\0").as_bytes(), b"");
        let both_out = format!("{text_s}:foo\n");
        assert_grep(
            &["grep", "foo", &text_s, &bin_s],
            b"",
            0,
            both_out.as_bytes(),
            file_msg.as_bytes(),
        );
        let other = dir.path().join("c.bin");
        fs::write(&other, b"y\0\nfoo\n").unwrap();
        let other_s = other.display().to_string();
        let two_err = format!(
            "grep: {bin_s}: binary file matches\ngrep: {other_s}: binary file matches\n"
        );
        assert_grep(
            &["grep", "foo", &bin_s, &other_s],
            b"",
            0,
            b"",
            two_err.as_bytes(),
        );

        // Match in an earlier 96 KiB buffer, NUL only in a later one.
        let mut big = b"xxx\n".to_vec();
        for _ in 0..40_000 {
            big.extend_from_slice(b"yyy\n");
        }
        big.extend_from_slice(b"z\n\0");
        assert_grep(&["grep", "xxx"], &big, 0, b"xxx\n", b"");
        assert_grep(&["grep", "-E", "xxx|z"], &big, 0, b"xxx\n", msg);
        assert_grep(&["grep", "-I", "xxx"], &big, 1, b"xxx\n", b"");
        assert_grep(&["grep", "-I", "-c", "xxx"], &big, 1, b"0\n", b"");
        assert_grep(&["grep", "-a", "xxx"], &big, 0, b"xxx\n", b"");
        assert_grep(&["grep", "-l", "xxx"], &big, 0, b"(standard input)\n", b"");
        assert_grep(&["grep", "-I", "-l", "xxx"], &big, 0, b"(standard input)\n", b"");
        assert_grep(&["grep", "-c", "xxx"], &big, 0, b"1\n", b"");

        // A line that crosses the 96 KiB read still carries the real byte offset.
        let mut wide = vec![b'a'; 100_000];
        wide.extend_from_slice(b"\nfoo\n");
        assert_grep(&["grep", "-b", "foo"], &wide, 0, b"100001:foo\n", b"");
    }
}
