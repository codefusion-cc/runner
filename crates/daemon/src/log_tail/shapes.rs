//! Secrets known by their shape, held or not. Each finder gives the byte ranges to remove; what is around a secret (a
//! URL's host, a query's other parameters, a header's scheme) stays.

use super::filter::RUN_MIN;

/// Every range of `text` that has the shape of a secret.
pub(crate) fn find(text: &[u8]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    github_tokens(text, &mut found);
    jwts(text, &mut found);
    bearer(text, &mut found);
    authorization(text, &mut found);
    named_values(text, &mut found);
    userinfo(text, &mut found);
    pem(text, &mut found);
    runs(text, &mut found);
    found
}

/// The prefixes of GitHub's tokens: installation, personal, OAuth, user-to-server, refresh, fine-grained.
const GITHUB_PREFIXES: [&[u8]; 6] = [b"ghs_", b"ghp_", b"gho_", b"ghu_", b"ghr_", b"github_pat_"];

/// The names whose value in a query, a form, a field or JSON is a secret: any name ending in one of these, in any case.
const SECRET_NAMES: [&[u8]; 7] = [
    b"token",
    b"sig",
    b"signature",
    b"key",
    b"secret",
    b"password",
    b"passwd",
];

fn is_run(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'_' | b'-')
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_base64url(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// A byte that ends a value: whitespace, a quote, a backslash (of an escaped quote) or what ends a parameter or a
/// field.
fn ends_value(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'"' | b'\'' | b'`' | b'\\' | b'&' | b',' | b';' | b'<' | b'>' | b'#' | b')' | b']' | b'}'
        )
}

fn run_end(text: &[u8], from: usize, class: impl Fn(u8) -> bool) -> usize {
    text[from..]
        .iter()
        .position(|b| !class(*b))
        .map_or(text.len(), |at| from + at)
}

/// Every place `needle` is in `text`, ASCII case ignored.
fn positions<'a>(text: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    (0..=text.len().saturating_sub(needle.len())).filter(move |at| {
        text.len() >= needle.len() && text[*at..*at + needle.len()].eq_ignore_ascii_case(needle)
    })
}

fn github_tokens(text: &[u8], found: &mut Vec<(usize, usize)>) {
    for prefix in GITHUB_PREFIXES {
        for at in positions(text, prefix) {
            // The prefixes are lower case in every token GitHub issues.
            if &text[at..at + prefix.len()] != prefix {
                continue;
            }
            let end = run_end(text, at + prefix.len(), is_word);
            if end > at + prefix.len() {
                found.push((at, end));
            }
        }
    }
}

/// `eyJ…` `.` `…` `.` `…`: a JSON Web Token, signed or not.
fn jwts(text: &[u8], found: &mut Vec<(usize, usize)>) {
    for at in positions(text, b"eyJ") {
        if &text[at..at + 3] != b"eyJ" {
            continue;
        }
        let first = run_end(text, at + 3, is_base64url);
        if text.get(first) != Some(&b'.') {
            continue;
        }
        let second = run_end(text, first + 1, is_base64url);
        if second == first + 1 || text.get(second) != Some(&b'.') {
            continue;
        }
        let third = run_end(text, second + 1, is_base64url);
        found.push((at, third));
    }
}

/// `Bearer <value>`, in any case: the value.
fn bearer(text: &[u8], found: &mut Vec<(usize, usize)>) {
    for at in positions(text, b"bearer") {
        let gap = run_end(text, at + 6, |b| b == b' ' || b == b'\t');
        if gap == at + 6 {
            continue;
        }
        let end = run_end(text, gap, |b| !ends_value(b));
        if end > gap {
            found.push((gap, end));
        }
    }
}

/// `Authorization: <scheme> <value>` (or `=`, quoted or not, in a header, JSON or a debug print): the value, the
/// scheme kept when it is a word of letters; a lone value goes whole.
fn authorization(text: &[u8], found: &mut Vec<(usize, usize)>) {
    let around = |b: u8| matches!(b, b' ' | b'\t' | b'"' | b'\'' | b'\\');
    for at in positions(text, b"authorization") {
        let mut next = run_end(text, at + 13, around);
        let comma = match text.get(next) {
            Some(b':' | b'=') => false,
            // A pair in a debug print: `("authorization", "…")`, the value quoted.
            Some(b',') => true,
            _ => continue,
        };
        let from = next + 1;
        next = run_end(text, from, around);
        if comma && !text[from..next].iter().any(|b| matches!(b, b'"' | b'\'')) {
            continue;
        }
        let first = run_end(text, next, |b| !ends_value(b));
        if first == next {
            continue;
        }
        let gap = run_end(text, first, |b| b == b' ' || b == b'\t');
        let second = run_end(text, gap, |b| !ends_value(b));
        let scheme = first - next <= 20 && text[next..first].iter().all(u8::is_ascii_alphabetic);
        if scheme && gap > first && second > gap {
            found.push((gap, second));
        } else {
            found.push((next, first));
        }
    }
}

/// `name=value` in a query, a form or a log field, and `"name": "value"` or `name: "value"` in JSON or a debug
/// print, for a name that ends in one of [`SECRET_NAMES`]: the value.
fn named_values(text: &[u8], found: &mut Vec<(usize, usize)>) {
    let is_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
    let mut at = 0;
    while at < text.len() {
        if !is_name(text[at]) {
            at += 1;
            continue;
        }
        let end = run_end(text, at, is_name);
        let name = &text[at..end];
        at = end;
        let secret = SECRET_NAMES.iter().any(|word| {
            name.len() >= word.len() && name[name.len() - word.len()..].eq_ignore_ascii_case(word)
        });
        if !secret {
            continue;
        }
        // An optional closing quote of a quoted name, plain or escaped.
        let mut next = end;
        if text[next..].starts_with(b"\\\"") {
            next += 2;
        } else if matches!(text.get(next), Some(b'"' | b'\'')) {
            next += 1;
        }
        let colon = match text.get(next) {
            Some(b'=') => false,
            Some(b':') => true,
            _ => continue,
        };
        next = run_end(text, next + 1, |b| b == b' ' || b == b'\t');
        // A quoted value, plain or escaped, runs to its closing quote; a bare one to what ends a value.
        let (open, quote): (usize, &[u8]) = if text[next..].starts_with(b"\\\"") {
            (2, b"\\\"")
        } else if text.get(next) == Some(&b'"') {
            (1, b"\"")
        } else if text.get(next) == Some(&b'\'') {
            (1, b"'")
        } else {
            (0, b"")
        };
        // After a colon only a quoted value is one: `the key: missing` is a sentence.
        if colon && open == 0 {
            continue;
        }
        let start = next + open;
        let stop = if open == 0 {
            run_end(text, start, |b| !ends_value(b))
        } else {
            closing(text, start, quote)
        };
        if stop > start {
            found.push((start, stop));
        }
        at = stop.max(at);
    }
}

/// Where a quoted value that starts at `from` ends: at its closing `quote` not escaped, or at the end of its line.
fn closing(text: &[u8], from: usize, quote: &[u8]) -> usize {
    let mut at = from;
    while at < text.len() {
        if text[at] == b'\n' {
            return at;
        }
        if quote == b"\\\"" {
            if text[at..].starts_with(b"\\\\\\\"") {
                // An escaped quote inside an escaped string: `\\\"`.
                at += 4;
                continue;
            }
            if text[at..].starts_with(quote) {
                return at;
            }
        } else if text[at] == b'\\' {
            at += 2;
            continue;
        } else if text[at..].starts_with(quote) {
            return at;
        }
        at += 1;
    }
    text.len()
}

/// `scheme://userinfo@host`: the userinfo, the host kept.
fn userinfo(text: &[u8], found: &mut Vec<(usize, usize)>) {
    for at in positions(text, b"://") {
        // A scheme of a letter and then letters, digits, `+`, `.` or `-` comes right before.
        if at == 0 || !text[at - 1].is_ascii_alphanumeric() {
            continue;
        }
        let start = at + 3;
        let end = run_end(text, start, |b| {
            !(b.is_ascii_whitespace() || matches!(b, b'/' | b'?' | b'#' | b'"' | b'\'' | b'<' | b'>' | b'\\'))
        });
        if let Some(sign) = text[start..end].iter().rposition(|b| *b == b'@')
            && sign > 0
        {
            found.push((start, start + sign));
        }
    }
}

/// Whether a line holds nothing but base64 (and its padding), as a PEM block's body does.
fn base64_line(line: &[u8]) -> bool {
    let line = line.trim_ascii();
    !line.is_empty() && line.iter().all(|b| is_run(*b) || *b == b'=')
}

fn line_end(text: &[u8], from: usize) -> usize {
    text[from..]
        .iter()
        .position(|b| *b == b'\n')
        .map_or(text.len(), |at| from + at)
}

fn line_start(text: &[u8], before: usize) -> usize {
    text[..before]
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |at| at + 1)
}

/// The end of a `-----BEGIN`/`-----END` marker that starts at `at`: past its closing `-----`, or the end of its line.
fn marker_end(text: &[u8], at: usize, skip: usize) -> usize {
    let line = line_end(text, at);
    text[at + skip..line]
        .windows(5)
        .position(|w| w == b"-----")
        .map_or(line, |close| at + skip + close + 5)
}

/// PEM blocks, from `-----BEGIN` to the end of `-----END …-----`. A block cut by the window or the log keeps nothing
/// of its body: a `BEGIN` with no `END` takes the rest of its line and the lines of base64 after it, an `END` with no
/// `BEGIN` the lines of base64 before it.
fn pem(text: &[u8], found: &mut Vec<(usize, usize)>) {
    let begins: Vec<usize> = positions(text, b"-----BEGIN").collect();
    let ends: Vec<usize> = positions(text, b"-----END").collect();
    let mut covered_to = 0;
    for &begin in &begins {
        if begin < covered_to {
            continue;
        }
        if let Some(&end) = ends.iter().find(|&&end| end > begin) {
            let stop = marker_end(text, end, 8);
            found.push((begin, stop));
            covered_to = stop;
        } else {
            let mut stop = line_end(text, begin);
            while stop < text.len() {
                let next = line_end(text, stop + 1);
                if !base64_line(&text[stop + 1..next]) {
                    break;
                }
                stop = next;
            }
            found.push((begin, stop));
            covered_to = stop;
        }
    }
    for &end in &ends {
        if begins.iter().any(|&begin| begin < end) {
            continue;
        }
        let stop = marker_end(text, end, 8);
        let mut start = end;
        let mut line = line_start(text, end);
        // The body before the END on its own line.
        if base64_line(&text[line..end]) || text[line..end].trim_ascii().is_empty() {
            start = line;
            while line > 0 {
                let previous = line_start(text, line - 1);
                if !base64_line(&text[previous..line - 1]) {
                    break;
                }
                start = previous;
                line = previous;
            }
        }
        found.push((start, stop));
    }
}

/// Whether a run reads as words (a path, a hyphenated name, a version) rather than as a key: split at `/`, `-` and `_`,
/// each part is at most 24 characters of lower case letters and digits, a capitalised or CamelCase word (no two
/// capitals together), or an upper-case word of at most 8. A run with none of those separators is never words.
fn wordlike(run: &[u8]) -> bool {
    let separator = |b: &u8| matches!(b, b'/' | b'-' | b'_');
    if !run.iter().any(separator) {
        return false;
    }
    let lower = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    run.split(separator).all(|part| {
        part.is_empty()
            || part.len() <= 24
                && (part.iter().all(lower)
                    || (part[0].is_ascii_uppercase()
                        && part.iter().all(u8::is_ascii_alphanumeric)
                        && part
                            .windows(2)
                            .all(|w| !(w[0].is_ascii_uppercase() && w[1].is_ascii_uppercase()))
                        && !part[part.len() - 1].is_ascii_uppercase()
                        || part.len() == 1)
                    || (part.len() <= 8 && part.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())))
    })
}

/// Runs of [`RUN_MIN`] or more base64, base64url or hex characters, with their padding, unless they read as words. A
/// run that ends its line takes the next line too when that is base64 alone: the last, short line of wrapped base64.
fn runs(text: &[u8], found: &mut Vec<(usize, usize)>) {
    let mut at = 0;
    while at < text.len() {
        if !is_run(text[at]) {
            at += 1;
            continue;
        }
        let end = run_end(text, at, is_run);
        if end - at >= RUN_MIN && !wordlike(&text[at..end]) {
            let padded = run_end(text, end, |b| b == b'=').min(end + 2);
            found.push((at, padded));
            let line = line_end(text, padded);
            if text[padded..line].trim_ascii().is_empty() && line < text.len() {
                let next = line_end(text, line + 1);
                if base64_line(&text[line + 1..next]) {
                    found.push((line + 1, next));
                }
            }
        }
        at = end;
    }
}
