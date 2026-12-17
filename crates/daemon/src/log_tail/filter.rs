//! What `log-tail` removes from the log before anything of it leaves the host. Everything found becomes
//! [`REMOVED`]. The text is filtered as a whole, before it is split into lines, so a secret that spans lines is
//! found whole.
//!
//! Held values ([`Held`]) are looked for piece by piece: every run of [`HELD_MIN`] bytes or more of a held value goes,
//! wherever it is, so a value cut by a line's end, the window, a truncated message or a log prefix between its halves
//! leaves nothing of 8 characters or more. They are looked for in each form a log writes them in: as they are, JSON-
//! and debug-escaped, with `+` for a space, and base64-encoded at each of the three alignments (values up to
//! [`BASE64_UP_TO`] bytes; a longer one's base64 is a run of 40 or more and goes by its shape).
//!
//! Three readings of the text are searched, each mapped back to the bytes it came from:
//! - the text as written;
//! - the text without whitespace and without the escapes `\n`, `\r` and `\t`, for a secret wrapped or broken over
//!   lines (held values only: shapes would join words);
//! - the text with every `%XX` decoded, up to three times over, for a secret in a URL or in a URL inside a URL.
//!
//! Shapes ([`super::shapes`]) are looked for in the first and the third. In those two, at each line's edge, a piece
//! of 4 to 7 bytes of any of a held value's forms goes too when it is at least half the form or 6 bytes long: the
//! start of a form at a line's end, its end at a line's start. What the console shows there as a blank or as U+FFFD
//! (whitespace, a control character, U+FFFD itself: a character the window cut in two) is skipped over to find it,
//! and so is an escape cut in two (`%` or `%4` at a line's end, the digits of it that start the next line); a space
//! or tab at the piece's own edge is part of it, and so is the line break beside it when the value has one there. A
//! piece may cut a character, as a URL-encoded value can be cut. So a value cut in two over lines always loses its
//! longer piece, and a line still being written shows no such start of one. A shorter piece stays: a value with fewer
//! than 8 bytes that are not whitespace, cut over three lines or more, can leave all its pieces, and half a byte of an
//! escape cut in two can stay beside a piece that goes.
//!
//! Every copy of a held value made here is zeroed when it is dropped ([`cf_secret::Wiped`]), and so is every copy of
//! the text: it holds what the filter removes.

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use cf_secret::Wiped;

/// What every secret found becomes.
pub const REMOVED: &str = "[removed]";
/// The fewest characters a held value has to be looked for, and the shortest piece of one that is: a shorter one
/// would shred the log.
pub const HELD_MIN: usize = 8;
/// The longest value whose base64 forms are looked for; a longer value's base64 is a run that goes by its shape.
pub const BASE64_UP_TO: usize = 64;
/// The fewest characters of a run of base64, base64url or hex that is removed by its shape.
pub const RUN_MIN: usize = 40;
/// How many times over `%XX` is decoded.
const DECODE_ROUNDS: usize = 3;
/// The fewest bytes of a piece of a held value's form looked for at a line's edge.
const EDGE_MIN: usize = 4;
/// A piece of a held value, as the 8 bytes it is.
const PIECE: usize = 8;

/// The values the filter removes wherever they are: the secrets the Runner holds and those of its environment. Each
/// is zeroed when this is dropped; nothing here prints one.
#[derive(Default)]
pub struct Held {
    values: Vec<Wiped<String>>,
}

impl Held {
    /// The values of at least [`HELD_MIN`] characters among `values`; the rest are not looked for. Each is zeroed
    /// when it is dropped, here or with this.
    pub fn new<I: IntoIterator<Item = String>>(values: I) -> Held {
        let mut values: Vec<Wiped<String>> = values
            .into_iter()
            .map(Wiped::new)
            .filter(|value| value.chars().count() >= HELD_MIN)
            .collect();
        values.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        values.dedup_by(|a, b| a.as_str() == b.as_str());
        Held { values }
    }

    /// How many values are looked for.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether none is.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Each value in each of the forms it is looked for in, each made with the room it needs so that no copy is left
    /// behind by a buffer that grew.
    fn forms(&self) -> Vec<Wiped<Vec<u8>>> {
        let mut forms = Vec::new();
        for value in &self.values {
            let value = value.as_str();
            let mut these = vec![Wiped::new(value.as_bytes().to_vec())];
            // JSON escapes a character in at most 6 bytes, debug in at most 10 (`\u{10ffff}`).
            let mut json = Wiped::new(Vec::with_capacity(value.len() * 6 + 2));
            if serde_json::to_writer(&mut *json, value).is_ok() {
                these.push(Wiped::new(json[1..json.len() - 1].to_vec()));
            }
            let mut debug = Wiped::new(String::with_capacity(value.len() * 10 + 2));
            if std::fmt::Write::write_fmt(&mut *debug, format_args!("{value:?}")).is_ok() {
                these.push(Wiped::new(debug.as_bytes()[1..debug.len() - 1].to_vec()));
            }
            if value.contains(' ') {
                let mut plus = Vec::with_capacity(value.len());
                plus.extend(value.bytes().map(|b| if b == b' ' { b'+' } else { b }));
                these.push(Wiped::new(plus));
            }
            if value.len() <= BASE64_UP_TO {
                base64_forms(value.as_bytes(), &mut these);
            }
            for form in these {
                if !forms.iter().any(|known: &Wiped<Vec<u8>>| **known == *form) {
                    forms.push(form);
                }
            }
        }
        forms
    }
}

/// The parts of `value`'s base64 (both alphabets) that are the same wherever in a longer text it is encoded: at each
/// of the three alignments, the characters made of `value`'s bits alone.
fn base64_forms(value: &[u8], forms: &mut Vec<Wiped<Vec<u8>>>) {
    for skip in 0..3usize {
        let mut padded = Wiped::new(Vec::with_capacity(skip + value.len()));
        padded.resize(skip, 0);
        padded.extend_from_slice(value);
        let first = (8 * skip).div_ceil(6);
        let last = 8 * padded.len() / 6;
        if last <= first {
            continue;
        }
        for engine in [&STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
            let mut encoded = Wiped::new(vec![0u8; (padded.len() * 4).div_ceil(3)]);
            if let Ok(written) = engine.encode_slice(&*padded, &mut encoded) {
                forms.push(Wiped::new(encoded[first..last.min(written)].to_vec()));
            }
        }
    }
}

fn word(bytes: &[u8]) -> u64 {
    let mut word = [0u8; PIECE];
    word.copy_from_slice(&bytes[..PIECE]);
    u64::from_le_bytes(word)
}

/// Every piece of [`PIECE`] bytes of some forms, sorted: a run of text whose every 8 bytes are among them is a piece
/// of a held value.
struct Pieces(Wiped<Vec<u64>>);

impl Pieces {
    fn of<'a>(forms: impl Iterator<Item = &'a [u8]> + Clone) -> Pieces {
        let count = forms
            .clone()
            .map(|form| form.len().saturating_sub(PIECE - 1))
            .sum();
        let mut pieces = Wiped::new(Vec::with_capacity(count));
        for form in forms {
            pieces.extend(form.windows(PIECE).map(word));
        }
        pieces.sort_unstable();
        pieces.dedup();
        Pieces(pieces)
    }

    fn has(&self, at: &[u8]) -> bool {
        self.0.binary_search(&word(at)).is_ok()
    }

    /// The ranges of `text` made of pieces, each as long as the run of pieces it is.
    fn find(&self, text: &[u8], found: &mut Vec<(usize, usize)>) {
        if self.0.is_empty() || text.len() < PIECE {
            return;
        }
        let mut run: Option<(usize, usize)> = None;
        for at in 0..=text.len() - PIECE {
            if self.has(&text[at..]) {
                run = match run {
                    Some((start, end)) if at <= end => Some((start, at + PIECE)),
                    other => {
                        found.extend(other);
                        Some((at, at + PIECE))
                    }
                };
            }
        }
        found.extend(run);
    }
}

/// A reading of the text, each byte with the range of the text it came from. Its bytes are zeroed when it is
/// dropped: they are the text's, secrets and all.
struct View {
    bytes: Wiped<Vec<u8>>,
    starts: Vec<usize>,
    ends: Vec<usize>,
}

impl View {
    fn with_capacity(capacity: usize) -> View {
        View {
            bytes: Wiped::new(Vec::with_capacity(capacity)),
            starts: Vec::with_capacity(capacity),
            ends: Vec::with_capacity(capacity),
        }
    }

    fn push(&mut self, byte: u8, start: usize, end: usize) {
        self.bytes.push(byte);
        self.starts.push(start);
        self.ends.push(end);
    }

    /// `text` without ASCII whitespace and the escapes `\n`, `\r`, `\t`.
    fn joined(text: &[u8]) -> View {
        let mut view = View::with_capacity(text.len());
        let mut at = 0;
        while at < text.len() {
            let byte = text[at];
            if byte.is_ascii_whitespace() {
                at += 1;
            } else if byte == b'\\' && matches!(text.get(at + 1), Some(b'n' | b'r' | b't')) {
                at += 2;
            } else {
                view.push(byte, at, at + 1);
                at += 1;
            }
        }
        view
    }

    /// `text` with each `%XX` decoded, mapped back through `from`, the view `text` is, if it is one; none when
    /// nothing is decoded.
    fn decoded(text: &[u8], from: Option<&View>) -> Option<View> {
        if !text.contains(&b'%') {
            return None;
        }
        let start = |at: usize| from.map_or(at, |view| view.starts[at]);
        let end = |at: usize| from.map_or(at + 1, |view| view.ends[at]);
        let mut view = View::with_capacity(text.len());
        let mut at = 0;
        while at < text.len() {
            if text[at] == b'%'
                && let (Some(high), Some(low)) = (
                    text.get(at + 1).and_then(|b| (*b as char).to_digit(16)),
                    text.get(at + 2).and_then(|b| (*b as char).to_digit(16)),
                )
            {
                view.push((high * 16 + low) as u8, start(at), end(at + 2));
                at += 3;
            } else {
                view.push(text[at], start(at), end(at));
                at += 1;
            }
        }
        (view.bytes.len() < text.len()).then_some(view)
    }

    /// The ranges of the text that `found`, ranges of this view, came from.
    fn back(&self, found: Vec<(usize, usize)>, into: &mut Vec<(usize, usize)>) {
        into.extend(
            found
                .into_iter()
                .filter(|(start, end)| end > start)
                .map(|(start, end)| (self.starts[start], self.ends[end - 1])),
        );
    }
}

/// Pieces of 4 to 7 bytes of the forms of held values at the edges of lines: the start of a form at a line's end,
/// its end at a line's start. Longer ones are [`Pieces`] wherever they are. Each piece is kept as its length and its
/// bytes in one word.
struct Edges {
    starts: Wiped<Vec<u64>>,
    ends: Wiped<Vec<u64>>,
}

fn packed(piece: &[u8]) -> u64 {
    let mut word = [0u8; PIECE];
    word[..piece.len()].copy_from_slice(piece);
    word[PIECE - 1] = piece.len() as u8;
    u64::from_le_bytes(word)
}

/// Whether `c` shows on the console as a blank or as U+FFFD: whitespace, a control character (each but a tab is
/// shown as U+FFFD) or U+FFFD itself, what a character the window cut in two becomes.
fn blank(c: char) -> bool {
    c.is_whitespace() || c.is_control() || c == '\u{fffd}'
}

/// Whether `bytes` are one character, UTF-8, that is [`blank`].
fn one_blank(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|one| {
        let mut chars = one.chars();
        chars.next().is_some_and(blank) && chars.next().is_none()
    })
}

/// How many bytes the [`blank`] character that ends at `at` in `line` has, or how many of an escape cut in two (`%` or
/// `%` and a hex digit) end there; 0 when neither does.
fn edge_before(line: &[u8], at: usize) -> usize {
    if let Some(width) = (1..=at.min(4)).find(|&width| one_blank(&line[at - width..at])) {
        width
    } else if line[..at].ends_with(b"%") {
        1
    } else if at >= 2 && line[at - 2] == b'%' && line[at - 1].is_ascii_hexdigit() {
        2
    } else {
        0
    }
}

/// How many bytes the [`blank`] character that starts at `at` in `line` has; 0 when none does.
fn blank_after(line: &[u8], at: usize) -> usize {
    (1..=(line.len() - at).min(4))
        .find(|&width| one_blank(&line[at..at + width]))
        .unwrap_or(0)
}

/// How many bytes at the start of `line` are its edge: [`blank`] characters and, when the line before ended in an
/// escape cut in two (`cut`), the one or two hex digits of it that came first.
fn edge_start(line: &[u8], cut: bool) -> usize {
    let mut at = if cut {
        line.iter().take(2).take_while(|b| b.is_ascii_hexdigit()).count()
    } else {
        0
    };
    loop {
        match blank_after(line, at) {
            0 => return at,
            width => at += width,
        }
    }
}

/// How many bytes at the end of `line` are its edge: [`blank`] characters and an escape cut in two.
fn edge_end(line: &[u8]) -> usize {
    let mut at = line.len();
    loop {
        match edge_before(line, at) {
            0 => return line.len() - at,
            width => at -= width,
        }
    }
}

/// Whether `line` ends, but for whitespace, in an escape cut in two: `%`, or `%` and a hex digit.
fn ends_in_cut_escape(line: &[u8]) -> bool {
    let line = line.trim_ascii_end();
    line.ends_with(b"%") || matches!(line, [.., b'%', digit] if digit.is_ascii_hexdigit())
}

impl Edges {
    fn new(forms: &[Wiped<Vec<u8>>]) -> Edges {
        let mut starts = Wiped::new(Vec::with_capacity(forms.len() * (PIECE - EDGE_MIN)));
        let mut ends = Wiped::new(Vec::with_capacity(forms.len() * (PIECE - EDGE_MIN)));
        for form in forms {
            let n = form.len();
            // The longer half of any cut is at least half the form: never shorter than that, never shorter than 4, and
            // at most 6 for a form of 12 bytes or more, so a piece of a common word is not taken for one. A piece may
            // cut a character: URL-encoded, a value can be cut between the bytes of one, and the decoded text has them.
            let least = n.div_ceil(2).clamp(EDGE_MIN, 6);
            for k in least..n.min(PIECE) {
                starts.push(packed(&form[..k]));
                ends.push(packed(&form[n - k..]));
            }
        }
        starts.sort_unstable();
        starts.dedup();
        ends.sort_unstable();
        ends.dedup();
        Edges { starts, ends }
    }

    /// A line's edge is its first or last byte, or any byte of the [`blank`] characters there (an indent, a trailing
    /// space, the `\r` of a CRLF, a character the window cut in two, a control character), of an escape cut in two at
    /// its end or of what came first of it at the next line's start: a piece may itself start or end with a space, so
    /// these are not trimmed away first. A piece may also take in the line break beside it, the value's own.
    fn find(&self, text: &[u8], found: &mut Vec<(usize, usize)>) {
        if self.starts.is_empty() && self.ends.is_empty() {
            return;
        }
        let mut cut = false;
        for (start, line) in lines(text) {
            let end = start + line.len();
            let after = usize::from(end < text.len());
            let before = usize::from(start > 0);
            // The start of a form at the end of the line, the longest first.
            for b in end - edge_end(line)..=end + after {
                if let Some(k) = (EDGE_MIN..=(b - start).min(PIECE - 1))
                    .rev()
                    .find(|&k| self.starts.binary_search(&packed(&text[b - k..b])).is_ok())
                {
                    found.push((b - k, b));
                }
            }
            // The end of a form at the start of the line.
            for a in start - before..=start + edge_start(line, cut) {
                if let Some(k) = (EDGE_MIN..=(end - a).min(PIECE - 1))
                    .rev()
                    .find(|&k| self.ends.binary_search(&packed(&text[a..a + k])).is_ok())
                {
                    found.push((a, a + k));
                }
            }
            cut = ends_in_cut_escape(line);
        }
    }
}

/// Each line of `text` with where it starts, without its `\n`.
fn lines(text: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    let mut start = 0;
    text.split(|b| *b == b'\n').map(move |line| {
        let at = start;
        start += line.len() + 1;
        (at, line)
    })
}

/// `text` with every held value and every secret shape in it replaced by [`REMOVED`]. Lines are kept: a removed span
/// that crosses lines leaves [`REMOVED`] on each.
pub fn filter(text: &str, held: &Held) -> String {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let forms = held.forms();

    let pieces = Pieces::of(forms.iter().map(|form| form.as_slice()));
    pieces.find(bytes, &mut found);
    let edges = Edges::new(&forms);
    edges.find(bytes, &mut found);
    found.extend(super::shapes::find(bytes));

    let joined = View::joined(bytes);
    let joined_forms: Vec<View> = forms.iter().map(|form| View::joined(form)).collect();
    let joined_pieces = Pieces::of(joined_forms.iter().map(|form| form.bytes.as_slice()));
    drop(joined_forms);
    let mut in_joined = Vec::new();
    joined_pieces.find(&joined.bytes, &mut in_joined);
    joined.back(in_joined, &mut found);
    drop((joined, joined_pieces));

    let mut decoded = View::decoded(bytes, None);
    for _ in 0..DECODE_ROUNDS {
        let Some(view) = decoded else {
            break;
        };
        let mut in_decoded = Vec::new();
        pieces.find(&view.bytes, &mut in_decoded);
        edges.find(&view.bytes, &mut in_decoded);
        in_decoded.extend(super::shapes::find(&view.bytes));
        let next = View::decoded(&view.bytes, Some(&view));
        view.back(in_decoded, &mut found);
        decoded = next;
    }

    replace(text, found)
}

/// `text` with each of `found` (merged where they touch, widened to whole characters) replaced by [`REMOVED`], once
/// on each line it covers.
fn replace(text: &str, mut found: Vec<(usize, usize)>) -> String {
    for (start, end) in &mut found {
        while !text.is_char_boundary(*start) {
            *start -= 1;
        }
        while !text.is_char_boundary(*end) {
            *end += 1;
        }
    }
    found.retain(|(start, end)| end > start);
    found.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(found.len());
    for (start, end) in found {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    // As long as the text at most, but where a few removed bytes become `[removed]`: room enough not to grow.
    let mut out = String::with_capacity(text.len() + merged.len() * REMOVED.len());
    let mut at = 0;
    for (start, end) in merged {
        out.push_str(&text[at..start]);
        let mut pieces = text[start..end].split('\n').peekable();
        while let Some(piece) = pieces.next() {
            if !piece.is_empty() {
                out.push_str(REMOVED);
            }
            if pieces.peek().is_some() {
                out.push('\n');
            }
        }
        at = end;
    }
    out.push_str(&text[at..]);
    out
}
