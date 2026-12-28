pub(crate) fn file_excluded(path: &str, patterns: &[String], command_line: bool) -> bool {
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

pub(crate) fn glob_match(pat: &[u8], text: &[u8]) -> bool {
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
