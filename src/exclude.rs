pub(crate) fn file_excluded(
    path: impl AsRef<[u8]>,
    patterns: &[impl AsRef<[u8]>],
    command_line: bool,
) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let path = trim_slashes(path.as_ref());
    if command_line {
        suffixes(path).any(|suffix| {
            patterns
                .iter()
                .any(|pat| glob_match(pat.as_ref(), suffix))
        })
    } else {
        let base = basename(path);
        patterns
            .iter()
            .any(|pat| glob_match(pat.as_ref(), base))
    }
}

fn trim_slashes(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&b| b != b'/') {
        Some(last) => &path[..=last],
        None => b"/",
    }
}

fn basename(path: &[u8]) -> &[u8] {
    path.rsplit(|&b| b == b'/').next().unwrap_or(path)
}

fn suffixes(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut idx = Vec::new();
    idx.push(0);
    for (i, &b) in path.iter().enumerate() {
        if b == b'/' && i + 1 < path.len() {
            idx.push(i + 1);
        }
    }
    idx.into_iter().map(|i| &path[i..])
}

/// `fnmatch` for one name. Going back to the last `*` is enough, so a glob
/// with many stars stays quick.
pub(crate) fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0, 0);
    // The pattern after the last `*`, and where the text for it starts.
    let mut star: Option<(usize, usize)> = None;
    loop {
        if pat.get(pi) == Some(&b'*') {
            pi += 1;
            star = Some((pi, ti));
            continue;
        }
        let Some(&byte) = text.get(ti) else {
            return pi == pat.len();
        };
        if let Some(next) = match_one(pat, pi, byte) {
            pi = next;
            ti += 1;
            continue;
        }
        let Some((after, from)) = star.as_mut() else {
            return false;
        };
        *from += 1;
        (pi, ti) = (*after, *from);
    }
}

/// Index after the pattern element at `pi` when that element matches `byte`.
fn match_one(pat: &[u8], pi: usize, byte: u8) -> Option<usize> {
    let hit = match *pat.get(pi)? {
        b'?' => true,
        b'\\' if pi + 1 < pat.len() => return (pat[pi + 1] == byte).then_some(pi + 2),
        b'[' => {
            if let Some((hit, end)) = match_class(pat, pi + 1, byte) {
                return hit.then_some(end);
            }
            // No closing `]`: an ordinary character.
            byte == b'['
        }
        c => c == byte,
    };
    hit.then_some(pi + 1)
}

/// Matches `byte` against the class whose body starts at `i`, and finds the
/// index after its `]`. `None` when it has no end.
fn match_class(pat: &[u8], mut i: usize, byte: u8) -> Option<(bool, usize)> {
    let neg = matches!(pat.get(i)?, b'!' | b'^');
    i += usize::from(neg);
    let first = i;
    let mut hit = false;
    loop {
        if *pat.get(i)? == b']' && i > first {
            return Some((hit != neg, i + 1));
        }
        if let Some((bits, end)) = named_class(pat, i) {
            hit |= bits.is_some_and(|bits| crate::regex::bit_has(&bits, byte));
            i = end;
            continue;
        }
        let low = class_byte(pat, &mut i)?;
        let mut high = low;
        if pat.get(i) == Some(&b'-') && *pat.get(i + 1)? != b']' {
            i += 1;
            high = class_byte(pat, &mut i)?;
        }
        hit |= (low..=high).contains(&byte);
    }
}

/// `[:alpha:]` at `i`, and the index after it. An unknown name matches nothing.
fn named_class(pat: &[u8], i: usize) -> Option<(Option<[u64; 4]>, usize)> {
    let name = pat[i..].strip_prefix(b"[:")?;
    let len = name.windows(2).position(|w| w == b":]")?;
    Some((crate::regex::class_named(&name[..len]), i + len + 4))
}

fn class_byte(pat: &[u8], i: &mut usize) -> Option<u8> {
    *i += usize::from(pat[*i] == b'\\');
    let byte = *pat.get(*i)?;
    *i += 1;
    Some(byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_stars_stay_fast() {
        let text = vec![b'a'; 255];
        assert!(!glob_match("*a".repeat(60).as_bytes(), &[&text[..], b"b"].concat()));
        assert!(glob_match("*a".repeat(60).as_bytes(), &text));
        assert!(glob_match(b"a*b*c", b"aXbXbXc"));
        assert!(!glob_match(b"a*b*c", b"aXbXbXcX"));
    }

    #[test]
    fn classes_follow_fnmatch() {
        assert!(glob_match(b"[[:upper:]]*", b"Makefile"));
        assert!(!glob_match(b"[[:upper:]]*", b"makefile"));
        assert!(glob_match(b"[![:digit:]_]", b"a"));
        assert!(!glob_match(b"[![:digit:]_]", b"_"));
        assert!(glob_match(b"[]a]", b"]"));
        assert!(glob_match(b"[a\\]b]", b"]"));
        assert!(glob_match(b"[a-c-]", b"-"));
        assert!(!glob_match(b"[a-c]", b"d"));
        assert!(glob_match(b"[a", b"[a"));
        assert!(glob_match(b"\\*", b"*"));
        assert!(!glob_match(b"\\*", b"x"));
    }
}
