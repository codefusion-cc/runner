//! Secrets known by their shape, held or not. Each finder gives the byte ranges to remove; what is around a secret (a
//! URL's host, a query's other parameters, a header's scheme) stays. Each reads the text a bounded number of times,
//! whatever it holds: a megabyte of one marker over and over takes as long as a megabyte of anything else.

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
    upper_tokens(text, &mut found);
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
    let mut at = 0;
    while at < text.len() {
        // The prefixes are lower case in every token GitHub issues.
        let Some(prefix) = GITHUB_PREFIXES
            .iter()
            .find(|prefix| text[at..].starts_with(prefix))
        else {
            at += 1;
            continue;
        };
        let end = run_end(text, at + prefix.len(), is_word);
        if end > at + prefix.len() {
            found.push((at, end));
            // A prefix inside this token is part of it.
            at = end;
        } else {
            at += 1;
        }
    }
}

/// `eyJ…` `.` `…` `.` `…`: a JSON Web Token, signed or not.
fn jwts(text: &[u8], found: &mut Vec<(usize, usize)>) {
    let mut at = 0;
    while at + 3 <= text.len() {
        if &text[at..at + 3] != b"eyJ" {
            at += 1;
            continue;
        }
        // Another `eyJ` before the end of this part ends where this one does: it is no token either.
        let first = run_end(text, at + 3, is_base64url);
        if text.get(first) != Some(&b'.') {
            at = first.max(at + 1);
            continue;
        }
        let second = run_end(text, first + 1, is_base64url);
        if second == first + 1 || text.get(second) != Some(&b'.') {
            at = first + 1;
            continue;
        }
        let third = run_end(text, second + 1, is_base64url);
        found.push((at, third));
        at = third.max(at + 1);
    }
}

/// Past an opening quote at `at` (`"`, `'` or an escaped `\"`), if there is one.
fn past_quote(text: &[u8], at: usize) -> usize {
    if text[at..].starts_with(b"\\\"") {
        at + 2
    } else if matches!(text.get(at), Some(b'"' | b'\'')) {
        at + 1
    } else {
        at
    }
}

/// `Bearer <value>`, in any case: the value.
fn bearer(text: &[u8], found: &mut Vec<(usize, usize)>) {
    for at in positions(text, b"bearer") {
        let gap = run_end(text, at + 6, |b| b == b' ' || b == b'\t');
        if gap == at + 6 {
            continue;
        }
        let value = past_quote(text, gap);
        let end = run_end(text, value, |b| !ends_value(b));
        if end > value {
            found.push((value, end));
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
        let value = past_quote(text, gap);
        let second = run_end(text, value, |b| !ends_value(b));
        let scheme = first - next <= 20 && text[next..first].iter().all(u8::is_ascii_alphabetic);
        if scheme && gap > first && second > value {
            found.push((value, second));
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
        let after = next + 1;
        next = run_end(text, after, |b| b == b' ' || b == b'\t');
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
        // After a colon a bare value is one only as in a header: after a name that is no word of a sentence and a
        // space (`X-Api-Key: …`, `private_token: …`). `the key: missing` is a sentence, and in
        // `https://x-access-token:…@host` the colon is the URL's.
        if colon && open == 0 && (next == after || !name.iter().any(|b| matches!(b, b'-' | b'_'))) {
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

/// Where the line that `before` is on starts, looking back no further than `floor`.
fn line_start(text: &[u8], floor: usize, before: usize) -> usize {
    text[floor..before]
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(floor, |at| floor + at + 1)
}

/// The end of a `-----BEGIN`/`-----END` marker that starts at `at`: past its closing `-----`, or the end of its line.
fn marker_end(text: &[u8], at: usize, skip: usize) -> usize {
    let mut look = at + skip;
    while look < text.len() && text[look] != b'\n' {
        if text[look..].starts_with(b"-----") {
            return look + 5;
        }
        look += 1;
    }
    look
}

/// PEM blocks, from `-----BEGIN` to the end of `-----END …-----`. A block cut by the window or the log keeps nothing
/// of its body: a `BEGIN` with no `END` takes the rest of its line and the lines of base64 after it, an `END` with no
/// `BEGIN` the lines of base64 before it.
fn pem(text: &[u8], found: &mut Vec<(usize, usize)>) {
    let begins: Vec<usize> = positions(text, b"-----BEGIN").collect();
    let ends: Vec<usize> = positions(text, b"-----END").collect();
    let mut covered_to = 0;
    let mut next_end = 0;
    for &begin in &begins {
        if begin < covered_to {
            continue;
        }
        // Both are in order: the first END after this BEGIN is never before the one after the BEGIN before.
        while next_end < ends.len() && ends[next_end] <= begin {
            next_end += 1;
        }
        if let Some(&end) = ends.get(next_end) {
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
    // The ENDs before the first BEGIN. Each looks back no further than the one before it took.
    let mut floor = 0;
    for &end in ends
        .iter()
        .take_while(|&&end| begins.first().is_none_or(|&begin| end < begin))
    {
        if end < floor {
            continue;
        }
        let stop = marker_end(text, end, 8);
        let mut start = end;
        let mut line = line_start(text, floor, end);
        // The body before the END on its own line.
        if base64_line(&text[line..end]) || text[line..end].trim_ascii().is_empty() {
            start = line;
            while line > floor {
                let previous = line_start(text, floor, line - 1);
                if !base64_line(&text[previous..line - 1]) {
                    break;
                }
                start = previous;
                line = previous;
            }
        }
        found.push((start, stop));
        floor = stop;
    }
}

/// Whether a run reads as words (a path, a hyphenated name, a version) rather than as a key: it has `/`, `-` or `_`
/// in it, and split there, each part is at most 24 characters that change between lower case, upper case and digits
/// no more than a word does: a capital that starts a word, a number at its end. Random characters change at almost
/// every one, so a token with dashes in it is not taken for words.
fn wordlike(run: &[u8]) -> bool {
    let separator = |b: &u8| matches!(b, b'/' | b'-' | b'_');
    if !run.iter().any(separator) {
        return false;
    }
    run.split(separator).all(|part| {
        // A change into a capital (`aB`), and one between a letter and a digit either way.
        let changes = part
            .windows(2)
            .filter(|w| {
                (w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
                    || (w[0].is_ascii_alphabetic() && w[1].is_ascii_digit())
                    || (w[0].is_ascii_digit() && w[1].is_ascii_alphabetic())
            })
            .count();
        let capitals = part
            .split(|b| !b.is_ascii_uppercase())
            .map(<[u8]>::len)
            .max()
            .unwrap_or(0);
        part.len() <= 24 && changes <= part.len() / 5 + 1 && capitals <= 8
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
            // Only blanks between the run and the line's end: the next line may be its last.
            let blank = run_end(text, padded, |b| b != b'\n' && b.is_ascii_whitespace());
            if text.get(blank) == Some(&b'\n') {
                let next = line_end(text, blank + 1);
                if base64_line(&text[blank + 1..next]) {
                    found.push((blank + 1, next));
                }
            }
        }
        at = end;
    }
}

/// The fewest characters of a word of capitals and digits that is removed by its shape: GitHub's registration and
/// removal tokens have 29. Shorter ones are ids (a ULID has 26).
pub(crate) const UPPER_MIN: usize = 28;

/// Words of [`UPPER_MIN`] or more capitals and digits, both, between characters that are neither letters nor digits.
fn upper_tokens(text: &[u8], found: &mut Vec<(usize, usize)>) {
    let mut at = 0;
    while at < text.len() {
        if !text[at].is_ascii_alphanumeric() {
            at += 1;
            continue;
        }
        let end = run_end(text, at, |b| b.is_ascii_alphanumeric());
        let word = &text[at..end];
        if word.len() >= UPPER_MIN
            && word.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && word.iter().any(u8::is_ascii_digit)
            && word.iter().any(u8::is_ascii_uppercase)
        {
            found.push((at, end));
        }
        at = end;
    }
}
