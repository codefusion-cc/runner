//! What `log-tail` removes from the log before anything of it leaves the host. Everything found becomes
//! [`REMOVED`]. The text is filtered as a whole, before it is split into lines, so a secret that spans lines is
//! found whole.
//!
//! Three readings of the text are searched, each mapped back to the bytes it came from:
//! - the text as written;
//! - the text without whitespace and without the escapes `\n`, `\r` and `\t`, for a secret wrapped or broken over
//!   lines (held values only: shapes would join words);
//! - the text with every `%XX` decoded, for a secret in a URL.
//!
//! Held values ([`Held`]) are looked for in the first two as they are, JSON- and debug-escaped, with `+` for a space,
//! and base64-encoded at each of the three alignments (values up to [`BASE64_UP_TO`] bytes; a longer one's base64 is a
//! run of 40 or more and goes by its shape). Shapes ([`shapes`]) are looked for in the first and the third. At the
//! start and end of each line, a piece of a held value of at least 4 characters (6 for one of 12 or more) is removed
//! too, so a secret cut at a line's edge does not leave in halves.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};

/// What every secret found becomes.
pub const REMOVED: &str = "[removed]";
/// The fewest characters a held value has to be looked for: a shorter one would shred the log.
pub const HELD_MIN: usize = 8;
/// The longest value whose base64 forms are looked for; a longer value's base64 is a run that goes by its shape.
pub const BASE64_UP_TO: usize = 64;
/// The fewest characters of a run of base64, base64url or hex that is removed by its shape.
pub const RUN_MIN: usize = 40;
/// The longest piece of a held value looked for at a line's edge.
const EDGE_MAX: usize = 128;
/// The fewest bytes of a piece of a held value looked for at a line's edge.
const EDGE_MIN: usize = 4;

/// The values the filter removes wherever they are: the secrets the Runner holds and those of its environment.
#[derive(Default)]
pub struct Held {
    values: Vec<String>,
}

impl Held {
    /// The values of at least [`HELD_MIN`] characters among `values`; the rest are not looked for.
    pub fn new<I: IntoIterator<Item = String>>(values: I) -> Held {
        let mut values: Vec<String> = values
            .into_iter()
            .filter(|value| value.chars().count() >= HELD_MIN)
            .collect();
        values.sort();
        values.dedup();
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

    /// Each value in each of the forms it is looked for in the text as written and decoded.
    fn forms(&self) -> Vec<Vec<u8>> {
        let mut forms = Vec::new();
        for value in &self.values {
            forms.push(value.as_bytes().to_vec());
            if let Ok(json) = serde_json::to_string(value) {
                forms.push(json.as_bytes()[1..json.len() - 1].to_vec());
            }
            let debug = format!("{value:?}");
            forms.push(debug.as_bytes()[1..debug.len() - 1].to_vec());
            if value.contains(' ') {
                forms.push(value.replace(' ', "+").into_bytes());
            }
            if value.len() <= BASE64_UP_TO {
                forms.extend(base64_forms(value.as_bytes()));
            }
        }
        forms
    }
}

/// The parts of `value`'s base64 (both alphabets) that are the same wherever in a longer text it is encoded: at each
/// of the three alignments, the characters made of `value`'s bits alone.
fn base64_forms(value: &[u8]) -> Vec<Vec<u8>> {
    let mut forms = Vec::new();
    for skip in 0..3usize {
        let mut padded = vec![0u8; skip];
        padded.extend_from_slice(value);
        let first = (8 * skip).div_ceil(6);
        let last = 8 * padded.len() / 6;
        for engine in [&STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
            let encoded = engine.encode(&padded);
            if last > first {
                forms.push(encoded.as_bytes()[first..last].to_vec());
            }
        }
    }
    forms
}

/// Many patterns of at least 8 bytes, found anywhere they are, overlapping ones too.
struct Patterns {
    list: Vec<Vec<u8>>,
    by_head: HashMap<u64, Vec<usize>>,
}

const HEAD: usize = 8;

fn head(bytes: &[u8]) -> u64 {
    let mut word = [0u8; HEAD];
    word.copy_from_slice(&bytes[..HEAD]);
    u64::from_le_bytes(word)
}

impl Patterns {
    fn new(forms: impl IntoIterator<Item = Vec<u8>>) -> Patterns {
        let mut list: Vec<Vec<u8>> = forms.into_iter().filter(|form| form.len() >= HEAD).collect();
        list.sort();
        list.dedup();
        let mut by_head: HashMap<u64, Vec<usize>> = HashMap::new();
        for (index, pattern) in list.iter().enumerate() {
            by_head.entry(head(pattern)).or_default().push(index);
        }
        Patterns { list, by_head }
    }

    fn find(&self, text: &[u8], found: &mut Vec<(usize, usize)>) {
        if self.list.is_empty() || text.len() < HEAD {
            return;
        }
        for at in 0..=text.len() - HEAD {
            let Some(candidates) = self.by_head.get(&head(&text[at..])) else {
                continue;
            };
            for &index in candidates {
                let pattern = &self.list[index];
                if text[at..].starts_with(pattern) {
                    found.push((at, at + pattern.len()));
                }
            }
        }
    }
}

/// A reading of the text, each byte with the range of the text it came from.
struct View {
    bytes: Vec<u8>,
    starts: Vec<usize>,
    ends: Vec<usize>,
}

impl View {
    fn with_capacity(capacity: usize) -> View {
        View {
            bytes: Vec::with_capacity(capacity),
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

    /// `text` with each `%XX` decoded.
    fn decoded(text: &[u8]) -> View {
        let mut view = View::with_capacity(text.len());
        let mut at = 0;
        while at < text.len() {
            if text[at] == b'%'
                && let (Some(high), Some(low)) = (
                    text.get(at + 1).and_then(|b| (*b as char).to_digit(16)),
                    text.get(at + 2).and_then(|b| (*b as char).to_digit(16)),
                )
            {
                view.push((high * 16 + low) as u8, at, at + 3);
                at += 3;
            } else {
                view.push(text[at], at, at + 1);
                at += 1;
            }
        }
        view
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

/// Pieces of held values at the edges of lines: the start of each value at a line's end, its end at a line's start.
struct Edges<'a> {
    starts: HashSet<&'a [u8]>,
    ends: HashSet<&'a [u8]>,
    first4: HashSet<[u8; 4]>,
    last4: HashSet<[u8; 4]>,
}

impl<'a> Edges<'a> {
    fn new(held: &'a Held) -> Edges<'a> {
        let mut edges = Edges {
            starts: HashSet::new(),
            ends: HashSet::new(),
            first4: HashSet::new(),
            last4: HashSet::new(),
        };
        for value in &held.values {
            let bytes = value.as_bytes();
            let n = bytes.len();
            // The longer half of any cut is at least half the value: never shorter than that, never shorter than 4, and
            // at most 6 for a value of 12 or more, so a piece of a common word is not taken for one.
            let least = n.div_ceil(2).clamp(EDGE_MIN, 6);
            for k in least..n.min(EDGE_MAX + 1) {
                if value.is_char_boundary(k) {
                    edges.starts.insert(&bytes[..k]);
                    edges.first4.insert(bytes[..4].try_into().expect("4 bytes"));
                }
                if value.is_char_boundary(n - k) {
                    edges.ends.insert(&bytes[n - k..]);
                    edges.last4.insert(bytes[n - 4..].try_into().expect("4 bytes"));
                }
            }
        }
        edges
    }

    fn find(&self, text: &[u8], found: &mut Vec<(usize, usize)>) {
        if self.starts.is_empty() && self.ends.is_empty() {
            return;
        }
        let mut line_start = 0;
        while line_start <= text.len() {
            let line_end = text[line_start..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(text.len(), |at| line_start + at);
            let mut a = line_start;
            let mut b = line_end;
            while a < b && text[a].is_ascii_whitespace() {
                a += 1;
            }
            while b > a && text[b - 1].is_ascii_whitespace() {
                b -= 1;
            }
            let line = &text[a..b];
            let longest = line.len().min(EDGE_MAX);
            // The start of a value at the end of the line, the longest first.
            for k in (EDGE_MIN..=longest).rev() {
                let piece = &line[line.len() - k..];
                if self.first4.contains(&piece[..4]) && self.starts.contains(piece) {
                    found.push((b - k, b));
                    break;
                }
            }
            // The end of a value at the start of the line.
            for k in (EDGE_MIN..=longest).rev() {
                let piece = &line[..k];
                if self.last4.contains(&piece[k - 4..]) && self.ends.contains(piece) {
                    found.push((a, a + k));
                    break;
                }
            }
            line_start = line_end + 1;
        }
    }
}

/// `text` with every held value and every secret shape in it replaced by [`REMOVED`]. Lines are kept: a removed span
/// that crosses lines leaves [`REMOVED`] on each.
pub fn filter(text: &str, held: &Held) -> String {
    let bytes = text.as_bytes();
    let mut found = Vec::new();

    let forms = Patterns::new(held.forms());
    forms.find(bytes, &mut found);
    found.extend(super::shapes::find(bytes));

    let joined = View::joined(bytes);
    let joined_forms = Patterns::new(held.forms().into_iter().map(|form| View::joined(&form).bytes));
    let mut in_joined = Vec::new();
    joined_forms.find(&joined.bytes, &mut in_joined);
    joined.back(in_joined, &mut found);

    let decoded = View::decoded(bytes);
    if decoded.bytes.len() != bytes.len() {
        let mut in_decoded = Vec::new();
        forms.find(&decoded.bytes, &mut in_decoded);
        in_decoded.extend(super::shapes::find(&decoded.bytes));
        decoded.back(in_decoded, &mut found);
    }

    Edges::new(held).find(bytes, &mut found);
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
    let mut out = String::with_capacity(text.len());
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
