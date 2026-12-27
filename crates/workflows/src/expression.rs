//! The `${{ ... }}` expressions a `runs-on` can hold, as far as the Runner reads them: whole expressions over
//! repository variables, string literals and functions. Port of the Go `poolExpression`, plus a small evaluator.

use std::collections::BTreeMap;

/// The inside of a label that is one whole expression, `${{ inside }}`. As GitHub reads it, the expression ends at
/// the first `}}` outside a string literal, which must end the label.
fn whole(label: &str) -> Option<&str> {
    let rest = label.trim().strip_prefix("${{")?;
    let bytes = rest.as_bytes();
    let mut in_literal = false;
    let mut end = None;
    for i in 0..bytes.len() {
        match bytes[i] {
            // A doubled quote inside a literal is two toggles: out and in again.
            b'\'' => in_literal = !in_literal,
            b'}' if !in_literal && bytes.get(i + 1) == Some(&b'}') => {
                end = Some(i);
                break;
            }
            _ => {}
        }
    }
    let end = end?;
    let inner = &rest[..end];
    // The Go pattern's `.` does not match a newline, and two expressions in one label are not one.
    (end + 2 == rest.len() && !inner.contains('\n') && !without_literals(inner)?.contains("${{"))
        .then_some(inner)
}

/// `body` with every string literal (`'...'`, a doubled quote inside is one quote) replaced by `0`, or `None` when
/// a quote is left unclosed.
fn without_literals(body: &str) -> Option<String> {
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\'' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'\'' {
                i += 1;
            }
            out.push_str(&body[start..i]);
            continue;
        }
        i += 1;
        loop {
            match bytes.get(i) {
                None => return None,
                Some(b'\'') if bytes.get(i + 1) == Some(&b'\'') => i += 2,
                Some(b'\'') => {
                    i += 1;
                    break;
                }
                Some(_) => i += 1,
            }
        }
        out.push('0');
    }
    Some(out)
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Whether a label is one whole expression whose value can only come from repository variables and literals:
/// `${{ vars.CI_RUNNER || 'ubuntu-latest' }}`, `${{ toJSON(vars.CI_RUNNER_SMALL) }}`. Function names are allowed;
/// contexts other than `vars` (matrix, inputs, github, env, ...) are not.
pub(crate) fn is_pool_expression(label: &str) -> bool {
    contexts(label).is_some_and(|(vars, run)| vars && !run)
}

/// Whether a label is one whole expression that also asks about the run it is for:
/// `${{ startsWith(github.ref, 'refs/heads/automerge/batch/') && vars.CI_RUNNER_MERGE || 'cf-4g' }}`.
/// Its contexts are `vars` and those of [`RUN_CONTEXTS`]; what it comes to is known only once a run asks
/// ([`evaluate_each`]).
pub(crate) fn is_conditional_expression(label: &str) -> bool {
    contexts(label).is_some_and(|(_, run)| run)
}

/// The contexts of a `runs-on` that only its run knows: with `vars`, all GitHub allows there.
const RUN_CONTEXTS: [&str; 5] = ["github", "needs", "strategy", "matrix", "inputs"];

/// Whether a label that is one whole expression reads `vars`, and whether it reads one of [`RUN_CONTEXTS`]; `None` for a
/// label that is no expression or reads another context.
fn contexts(label: &str) -> Option<(bool, bool)> {
    let inner = whole(label)?;
    let body = without_literals(inner)?;
    let bytes = body.as_bytes();
    let mut uses_vars = false;
    let mut uses_run = false;
    let mut i = 0;
    while i < bytes.len() {
        if !is_ident_start(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_ident(bytes[i]) {
            i += 1;
        }
        let name = body[start..i].to_ascii_lowercase();
        let before = body[..start].trim_end_matches([' ', '\t']);
        let after = body[i..].trim_start_matches([' ', '\t']);
        if before.ends_with('.') || (start > 0 && bytes[start - 1].is_ascii_digit()) {
            // a property (vars.CI_RUNNER) or a number's exponent (1e3)
        } else if after.starts_with('(') {
            // a function: toJSON, fromJSON, format
        } else if name == "vars" {
            uses_vars = true;
        } else if RUN_CONTEXTS.contains(&name.as_str()) {
            uses_run = true;
        } else if !matches!(name.as_str(), "true" | "false" | "null") {
            return None;
        }
    }
    Some((uses_vars, uses_run))
}

/// The most questions about its run an expression is read with: each doubles what it may come to.
pub(crate) const MAX_CONDITIONS: usize = 6;

/// The deepest nesting of parentheses and calls that is read: GitHub's own expressions are shallow, and a hostile one
/// must not exhaust the stack.
pub(crate) const MAX_DEPTH: usize = 32;

/// The longest text a value may grow to (`format`, `toJSON`) before the expression is not read: a few nested calls
/// could otherwise double a text into gigabytes.
pub(crate) const MAX_VALUE_BYTES: usize = 64 * 1024;

/// A value of an expression, as GitHub has them: what `fromJSON` can make, and the strings, booleans, numbers and
/// null of literals and variables.
pub(crate) type Value = serde_json::Value;

/// What a pool expression evaluates to, as labels: [`value`] of its inside, a string as one label (a JSON string,
/// `"cf-8g"` as `toJSON` makes it, unquoted) and a list of strings, which only `fromJSON` makes, as its labels.
/// `None` when the expression cannot be read, or its value is empty or anything else: a list of anything but
/// strings names none of these Actions runners.
pub(crate) fn evaluate(label: &str, vars: &BTreeMap<String, String>) -> Option<Vec<String>> {
    labels_of(value(whole(label)?, vars)?)
}

/// What an expression that asks about its run ([`is_conditional_expression`]) may come to, each as [`evaluate`] says
/// it: with every answer to every question it asks. A question is a comparison, or a call of `startsWith`, `endsWith`
/// or `contains`, or one of [`RUN_CONTEXTS`] read by itself. None when it asks more than [`MAX_CONDITIONS`] or cannot
/// be read.
pub(crate) fn evaluate_each(label: &str, vars: &BTreeMap<String, String>) -> Vec<Vec<String>> {
    let Some(tokens) = whole(label).and_then(tokens) else {
        return Vec::new();
    };
    (0..1u32 << MAX_CONDITIONS)
        .filter_map(|answers| labels_of(value_of(&tokens, vars, Some(answers))?))
        // An answer itself is no label: it stands for a value only the run knows.
        .filter(|labels| !labels.iter().any(|label| label == "true" || label == "false"))
        .collect()
}

/// An expression's value as labels ([`evaluate`]).
fn labels_of(value: Value) -> Option<Vec<String>> {
    match value {
        Value::String(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| vec![unquote_json(text)])
        }
        Value::Array(items) => items
            .into_iter()
            .map(|item| match item {
                Value::String(label) => Some(label),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// The value of the inside of a `${{ ... }}` when it is made of what this reader knows, as GitHub evaluates it:
/// string literals (`''` is a quote), `true`, `false`, `null` and numbers, `vars.NAME` and `vars['NAME']` (a name
/// is matched without regard to case, an unset one is empty), `a || b` (the first operand that is truthy, else the
/// last), `a && b` (the first operand that is falsy, else the last), `!a`, `a == b` and `a != b` ([`equal`]),
/// parentheses, and the functions `format`, `toJSON` and `fromJSON`; `!` binds tightest, then `==` and `!=`, then
/// `&&`, then `||`. `None` for anything else: another context, operator or function, a comparison of a list or an
/// object, a `format` GitHub would refuse, nesting deeper than [`MAX_DEPTH`], a value longer than
/// [`MAX_VALUE_BYTES`].
///
/// One leniency: `fromJSON` of a text that is not JSON is that text, where GitHub fails the job. Read so, the job
/// asks for the scale set its author meant.
pub(crate) fn value(inner: &str, vars: &BTreeMap<String, String>) -> Option<Value> {
    value_of(&tokens(inner)?, vars, None)
}

/// [`value`] of an expression's tokens, with the answers to what it asks of its run when it may ask
/// ([`Parser::answers`]).
fn value_of(tokens: &[Token], vars: &BTreeMap<String, String>, answers: Option<u32>) -> Option<Value> {
    let mut parser = Parser {
        tokens,
        at: 0,
        vars,
        skipped: 0,
        answers,
        asked: 0,
    };
    let value = parser.or(0)?;
    (parser.at == tokens.len()).then_some(value)
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Literal(String),
    Number(f64),
    Word(String),
    Open,
    Close,
    OpenIndex,
    CloseIndex,
    Comma,
    Dot,
    Or,
    And,
    Not,
    Equal,
    NotEqual,
}

/// The tokens of an expression; `None` at a character this reader does not know, an operator other than `||`,
/// `&&`, `!`, `==` and `!=`, or a literal left open.
fn tokens(inner: &str) -> Option<Vec<Token>> {
    let bytes = inner.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let token = match b {
            b' ' | b'\t' | b'\r' | b'\n' => {
                i += 1;
                continue;
            }
            b'\'' => {
                let mut text = Vec::new();
                i += 1;
                loop {
                    match bytes.get(i)? {
                        b'\'' if bytes.get(i + 1) == Some(&b'\'') => {
                            text.push(b'\'');
                            i += 2;
                        }
                        b'\'' => break,
                        other => {
                            text.push(*other);
                            i += 1;
                        }
                    }
                }
                i += 1;
                // Cut only at quotes, so the bytes between are whole characters.
                Token::Literal(String::from_utf8(text).ok()?)
            }
            b'(' | b')' | b'[' | b']' | b',' | b'.' => {
                i += 1;
                match b {
                    b'(' => Token::Open,
                    b')' => Token::Close,
                    b'[' => Token::OpenIndex,
                    b']' => Token::CloseIndex,
                    b',' => Token::Comma,
                    _ => Token::Dot,
                }
            }
            b'|' if bytes.get(i + 1) == Some(&b'|') => {
                i += 2;
                Token::Or
            }
            b'&' if bytes.get(i + 1) == Some(&b'&') => {
                i += 2;
                Token::And
            }
            b'=' if bytes.get(i + 1) == Some(&b'=') => {
                i += 2;
                Token::Equal
            }
            b'!' if bytes.get(i + 1) == Some(&b'=') => {
                i += 2;
                Token::NotEqual
            }
            b'!' => {
                i += 1;
                Token::Not
            }
            b'0'..=b'9' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
                    // An exponent's sign: 1e-3, 1E+3.
                    if matches!(bytes[i], b'e' | b'E') && matches!(bytes.get(i + 1), Some(b'-' | b'+')) {
                        i += 1;
                    }
                    i += 1;
                }
                Token::Number(number(&inner[start..i])?)
            }
            b if is_ident_start(b) => {
                let start = i;
                while i < bytes.len() && is_ident(bytes[i]) {
                    i += 1;
                }
                Token::Word(inner[start..i].to_ascii_lowercase())
            }
            _ => return None,
        };
        out.push(token);
    }
    Some(out)
}

/// A number as GitHub writes them: decimal, with a fraction or an exponent, or hexadecimal (`0x10`).
fn number(text: &str) -> Option<f64> {
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16).ok().map(|n| n as f64);
    }
    text.parse::<f64>().ok().filter(|n| n.is_finite())
}

struct Parser<'a> {
    tokens: &'a [Token],
    at: usize,
    vars: &'a BTreeMap<String, String>,
    /// How many operands around the current one GitHub skips, because an earlier `||` or `&&` operand already decided
    /// the result. GitHub does not evaluate a skipped operand, so a comparison or call in it that cannot be evaluated
    /// does not make the whole unread; it still has to parse.
    skipped: usize,
    /// The answers to what the expression asks of its run, one bit a question in the order they are written; none when
    /// it may ask nothing, as an expression over variables alone.
    answers: Option<u32>,
    /// How many questions were asked so far.
    asked: usize,
}

impl Parser<'_> {
    /// The answer to one question about the run, which what was asked since `before` is part of: all of it is one. A
    /// skipped operand asks nothing.
    fn answer(&mut self, before: usize) -> Option<Value> {
        if self.skipped > 0 {
            return Some(Value::Null);
        }
        let answers = self.answers.filter(|_| before < MAX_CONDITIONS)?;
        self.asked = before + 1;
        Some(Value::Bool(answers >> before & 1 == 1))
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.at)?.clone();
        self.at += 1;
        Some(token)
    }

    fn expect(&mut self, token: &Token) -> Option<()> {
        (self.next()? == *token).then_some(())
    }

    /// `a || b || ...`: the first operand that is truthy, else the last. The operands after a truthy one are skipped.
    fn or(&mut self, depth: usize) -> Option<Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut chosen: Option<Value> = None;
        loop {
            let decided = chosen.as_ref().is_some_and(truthy);
            let operand = self.skipping(decided, |parser| parser.and(depth))?;
            if !decided {
                chosen = Some(operand);
            }
            if self.peek() != Some(&Token::Or) {
                return chosen;
            }
            self.at += 1;
        }
    }

    /// `a && b && ...`: the first operand that is falsy, else the last. The operands after a falsy one are skipped.
    fn and(&mut self, depth: usize) -> Option<Value> {
        let mut chosen: Option<Value> = None;
        loop {
            let decided = chosen.as_ref().is_some_and(|value| !truthy(value));
            let operand = self.skipping(decided, |parser| parser.equality(depth))?;
            if !decided {
                chosen = Some(operand);
            }
            if self.peek() != Some(&Token::And) {
                return chosen;
            }
            self.at += 1;
        }
    }

    /// Reads one operand, as skipped when `skip` holds.
    fn skipping(&mut self, skip: bool, read: impl FnOnce(&mut Self) -> Option<Value>) -> Option<Value> {
        self.skipped += usize::from(skip);
        let value = read(self);
        self.skipped -= usize::from(skip);
        value
    }

    /// `a == b` and `a != b`, left to right.
    fn equality(&mut self, depth: usize) -> Option<Value> {
        let before = self.asked;
        let mut left = self.not(depth)?;
        loop {
            let negated = match self.peek() {
                Some(Token::Equal) => false,
                Some(Token::NotEqual) => true,
                _ => return Some(left),
            };
            self.at += 1;
            let right = self.not(depth)?;
            if self.asked > before {
                left = self.answer(before)?;
                continue;
            }
            left = match equal(&left, &right) {
                Some(same) => Value::Bool(same != negated),
                None if self.skipped > 0 => Value::Null,
                None => return None,
            };
        }
    }

    /// `!a`, as many times as it is written.
    fn not(&mut self, depth: usize) -> Option<Value> {
        let mut nots = 0usize;
        while self.peek() == Some(&Token::Not) {
            self.at += 1;
            nots += 1;
        }
        let value = self.primary(depth)?;
        Some(if nots == 0 {
            value
        } else {
            Value::Bool(truthy(&value) == nots.is_multiple_of(2))
        })
    }

    fn primary(&mut self, depth: usize) -> Option<Value> {
        match self.next()? {
            Token::Literal(text) => Some(Value::String(text)),
            Token::Number(n) => number_value(n),
            Token::Open => {
                let value = self.or(depth + 1)?;
                self.expect(&Token::Close)?;
                Some(value)
            }
            Token::Word(word) => match word.as_str() {
                "true" => Some(Value::Bool(true)),
                "false" => Some(Value::Bool(false)),
                "null" => Some(Value::Null),
                "vars" => self.variable(),
                run if self.answers.is_some() && RUN_CONTEXTS.contains(&run) => {
                    self.properties()?;
                    self.answer(self.asked)
                }
                "startswith" | "endswith" | "contains"
                    if self.answers.is_some() && self.peek() == Some(&Token::Open) =>
                {
                    self.at += 1;
                    let before = self.asked;
                    self.arguments(depth + 1)?;
                    self.answer(before)
                }
                _ if self.peek() == Some(&Token::Open) => {
                    self.at += 1;
                    let args = self.arguments(depth + 1)?;
                    match call(&word, args) {
                        None if self.skipped > 0 && FUNCTIONS.contains(&word.as_str()) => Some(Value::Null),
                        value => value,
                    }
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Every `.NAME` and `['NAME']` after one of [`RUN_CONTEXTS`], one at least.
    fn properties(&mut self) -> Option<()> {
        let start = self.at;
        loop {
            match self.peek() {
                Some(Token::Dot) => {
                    self.at += 1;
                    matches!(self.next()?, Token::Word(_)).then_some(())?;
                }
                Some(Token::OpenIndex) => {
                    self.at += 1;
                    matches!(self.next()?, Token::Literal(_)).then_some(())?;
                    self.expect(&Token::CloseIndex)?;
                }
                _ => return (self.at > start).then_some(()),
            }
        }
    }

    /// `.NAME` or `['NAME']` after `vars`; nothing may follow it but an operator, a comma or a parenthesis.
    fn variable(&mut self) -> Option<Value> {
        let name = match self.next()? {
            Token::Dot => match self.next()? {
                Token::Word(name) => name,
                _ => return None,
            },
            Token::OpenIndex => {
                let Token::Literal(name) = self.next()? else {
                    return None;
                };
                self.expect(&Token::CloseIndex)?;
                name
            }
            _ => return None,
        };
        if matches!(self.peek(), Some(Token::Dot | Token::OpenIndex)) {
            return None;
        }
        if name.is_empty() || !name.bytes().all(is_ident) {
            return None;
        }
        // GitHub compares variable names without regard to case.
        let found = self
            .vars
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&name))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        bounded(found)
    }

    /// The arguments of a call up to its `)`, which [`Parser::primary`] opened.
    fn arguments(&mut self, depth: usize) -> Option<Vec<Value>> {
        let mut args = Vec::new();
        if self.peek() == Some(&Token::Close) {
            self.at += 1;
            return Some(args);
        }
        loop {
            args.push(self.or(depth)?);
            match self.next()? {
                Token::Comma => {}
                Token::Close => return Some(args),
                _ => return None,
            }
        }
    }
}

/// The functions [`call`] knows. GitHub refuses a call to any other while it parses, even in a skipped operand.
const FUNCTIONS: [&str; 3] = ["tojson", "fromjson", "format"];

fn call(function: &str, args: Vec<Value>) -> Option<Value> {
    let mut args = args.into_iter();
    match function {
        "tojson" => {
            let value = args.next()?;
            if args.next().is_some() {
                return None;
            }
            bounded(serde_json::to_string_pretty(&value).ok()?)
        }
        "fromjson" => {
            let value = args.next()?;
            if args.next().is_some() {
                return None;
            }
            // GitHub reads any value as its text first.
            let text = as_text(&value);
            Some(serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)))
        }
        "format" => {
            let template = as_text(&args.next()?);
            format(&template, &args.collect::<Vec<_>>())
        }
        _ => None,
    }
}

/// GitHub's `format`: `{N}` is the Nth argument after the template as text, `{{` and `}}` are braces. A brace
/// otherwise, an index that is no argument, or a specifier (`{0:x}`) is a template GitHub refuses.
fn format(template: &str, args: &[Value]) -> Option<Value> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(at) = rest.find(['{', '}']) {
        out.push_str(&rest[..at]);
        let brace = rest.as_bytes()[at];
        let after = &rest[at + 1..];
        if after.as_bytes().first() == Some(&brace) {
            out.push(char::from(brace));
            rest = &after[1..];
            continue;
        }
        if brace == b'}' {
            return None;
        }
        let close = after.find('}')?;
        let index = &after[..close];
        if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        out.push_str(&as_text(args.get(index.parse::<usize>().ok()?)?));
        if out.len() > MAX_VALUE_BYTES {
            return None;
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    bounded(out)
}

/// A value as `format` writes it: text as it is, `true`, `false`, nothing for null, numbers without a fraction
/// when they have none; GitHub writes a list or an object by its kind.
fn as_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        Value::String(s) => s.clone(),
        Value::Array(_) => "Array".into(),
        Value::Object(_) => "Object".into(),
    }
}

fn number_value(n: f64) -> Option<Value> {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        return Some(Value::from(n as i64));
    }
    serde_json::Number::from_f64(n).map(Value::Number)
}

/// A text as a value, or `None` past [`MAX_VALUE_BYTES`].
fn bounded(text: String) -> Option<Value> {
    (text.len() <= MAX_VALUE_BYTES).then_some(Value::String(text))
}

/// One character as GitHub's ordinal ignore-case compares it: upper case when that is one character, else itself.
fn fold(c: char) -> char {
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(one), None) => one,
        _ => c,
    }
}

/// GitHub's `==`: texts without regard to case, values of one kind as they are, and values of two kinds as numbers
/// ([`as_number`]), where NaN equals nothing. GitHub calls a list or an object equal only to itself, which no
/// `runs-on` means: `None`, not read.
fn equal(a: &Value, b: &Value) -> Option<bool> {
    match (a, b) {
        (Value::Array(_) | Value::Object(_), _) | (_, Value::Array(_) | Value::Object(_)) => None,
        (Value::String(x), Value::String(y)) => Some(x.chars().map(fold).eq(y.chars().map(fold))),
        (Value::Bool(x), Value::Bool(y)) => Some(x == y),
        (Value::Null, Value::Null) => Some(true),
        _ => Some(as_number(a) == as_number(b)),
    }
}

/// A value as GitHub's comparisons read it as a number: null is 0, `true` 1, `false` 0, an empty text 0, a text a
/// number as a literal writes it, and any other text NaN.
fn as_number(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => match s.trim() {
            "" => 0.0,
            text => number(text).unwrap_or(f64::NAN),
        },
        Value::Array(_) | Value::Object(_) => f64::NAN,
    }
}

/// GitHub's truthiness: `false`, `0`, `''` and `null` are false, everything else true.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn unquote_json(value: &str) -> String {
    serde_saphyr::from_str::<String>(value)
        .ok()
        .filter(|_| value.starts_with('"'))
        .unwrap_or_else(|| value.to_string())
}

#[cfg(test)]
mod tests {
    //! The reader against GitHub's own rules for expressions: `||` gives the first operand that is truthy, `( )`
    //! groups, `format` fills `{0}`..`{n}` and reads `{{` and `}}` as braces, `''` is a quote inside a literal.

    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    fn vars() -> BTreeMap<String, String> {
        [
            ("A", "cf-2g"),
            ("EMPTY", ""),
            ("LIST", r#"["cf-8g","cf-macos"]"#),
            ("B", "x y"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    fn of(inner: &str) -> Option<Value> {
        value(inner, &vars())
    }

    fn text(inner: &str) -> Option<String> {
        match of(inner) {
            Some(Value::String(s)) => Some(s),
            other => panic!("{inner}: not a string but {other:?}"),
        }
    }

    fn quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "''"))
    }

    /// GitHub's truthiness as its documentation lists it, not as the code reads it: false, 0, -0, '' and null are
    /// false (NaN is no JSON value); everything else is true.
    fn truthy(value: &Value) -> bool {
        ![
            json!(false),
            json!(0),
            json!(0.0),
            json!(-0.0),
            json!(""),
            Value::Null,
        ]
        .contains(value)
    }

    #[test]
    fn format_fills_its_arguments_and_reads_doubled_braces_as_braces() {
        assert_eq!(text("format('{0}', 'x')").unwrap(), "x");
        assert_eq!(text("format('{0}{1}{0}', 'a', 'b')").unwrap(), "aba");
        assert_eq!(text("format('{1}-{0}', vars.A, 'z')").unwrap(), "z-cf-2g");
        assert_eq!(text("format('{{0}}', 'x')").unwrap(), "{0}");
        assert_eq!(text("format('{{{0}}}', 'x')").unwrap(), "{x}");
        assert_eq!(text("format('}}{{')").unwrap(), "}{");
        assert_eq!(text("format('no braces')").unwrap(), "no braces");
        assert_eq!(text("format('it''s {0}', 'x''y')").unwrap(), "it's x'y");
        assert_eq!(text("format('\"{0}\"', vars.A)").unwrap(), "\"cf-2g\"");
        assert_eq!(
            text("format('[{0}]', vars.MISSING)").unwrap(),
            "[]",
            "a variable nobody set is empty"
        );
        assert_eq!(text("format('{0}|{1}|{2}', true, null, 3)").unwrap(), "true||3");
        assert_eq!(text("format('{0}', 2.5)").unwrap(), "2.5");
        assert_eq!(
            text("FORMAT('{0}', 'x')").unwrap(),
            "x",
            "function names ignore case"
        );
        assert_eq!(
            text("format(vars.A)").unwrap(),
            "cf-2g",
            "the format string may be any string"
        );
        assert_eq!(text("format('{0}', format('<{0}>', 'x'))").unwrap(), "<x>");
        assert_eq!(text("format('{10}', 0,1,2,3,4,5,6,7,8,9,'ten')").unwrap(), "ten");
    }

    #[test]
    fn a_format_github_refuses_is_not_read() {
        for inner in [
            "format('{1}', 'a')",
            "format('{0}')",
            "format('{')",
            "format('}')",
            "format('{0')",
            "format('a}b')",
            "format('{a}', 'x')",
            "format('{ 0}', 'x')",
            "format('{-1}', 'x')",
            "format('{0:x}', 'x')",
            "format()",
            "format('{0}', 'x'",
            "format('{0}' 'x')",
            "format('{0}',, 'x')",
        ] {
            assert_eq!(of(inner), None, "{inner}");
        }
    }

    #[test]
    fn parentheses_group_and_change_nothing_else() {
        assert_eq!(text("(vars.A)").unwrap(), "cf-2g");
        assert_eq!(text("((vars.EMPTY)) || ('z')").unwrap(), "z");
        assert_eq!(text("(vars.EMPTY || vars.A) || 'z'").unwrap(), "cf-2g");
        assert_eq!(of("fromJSON((vars.LIST))"), Some(json!(["cf-8g", "cf-macos"])));
        assert_eq!(
            of(&format!("{}vars.A{}", "(".repeat(10), ")".repeat(10))),
            Some(json!("cf-2g"))
        );
        for broken in [
            "(vars.A",
            "vars.A)",
            "()",
            "(vars.A))",
            ")(",
            "(vars.A || )",
            "|| vars.A",
        ] {
            assert_eq!(of(broken), None, "{broken}");
        }
    }

    #[test]
    fn what_the_reader_does_not_do_is_still_not_read() {
        for inner in [
            "vars.A < 'x'",
            "vars.A <= 'x'",
            "vars.A = 'x'",
            "vars.A === 'x'",
            "vars.A &&",
            "&& vars.A",
            "!",
            "vars.A !",
            "fromJSON(vars.LIST) == fromJSON(vars.LIST)",
            "fromJSON('{}') != 'x'",
            "contains(vars.A, 'x')",
            "github.ref",
            "vars.A.b",
            "vars",
            "vars[0]",
            "vars['A'",
            "'unclosed",
            "vars.A vars.B",
            "join(fromJSON(vars.LIST), ',')",
        ] {
            assert_eq!(of(inner), None, "{inner}");
        }
    }

    #[test]
    fn and_not_and_equality_read_as_github_reads_them() {
        // `a && b`: the first operand that is falsy, else the last.
        assert_eq!(text("vars.A && 'x'").unwrap(), "x");
        assert_eq!(text("vars.EMPTY && 'x'").unwrap(), "");
        assert_eq!(of("false && vars.A"), Some(json!(false)));
        assert_eq!(of("!vars.A"), Some(json!(false)));
        assert_eq!(of("!vars.EMPTY"), Some(json!(true)));
        assert_eq!(of("!!vars.A"), Some(json!(true)));
        assert_eq!(of("! (vars.EMPTY || null)"), Some(json!(true)));
        // Strings are equal without regard to case; values of two kinds are compared as numbers.
        assert_eq!(of("vars.A == 'CF-2G'"), Some(json!(true)));
        assert_eq!(of("vars.A != 'cf-2g'"), Some(json!(false)));
        assert_eq!(of("vars.A != 'cf-4g'"), Some(json!(true)));
        assert_eq!(of("vars.MISSING == ''"), Some(json!(true)));
        assert_eq!(of("1 == '1'"), Some(json!(true)));
        assert_eq!(of("null == 0"), Some(json!(true)));
        assert_eq!(of("'' == 0"), Some(json!(true)));
        assert_eq!(of("true == 1"), Some(json!(true)));
        assert_eq!(
            of("'abc' == 0"),
            Some(json!(false)),
            "a text that is no number is NaN"
        );
        assert_eq!(of("'abc' != 0"), Some(json!(true)));
        assert_eq!(of("null == null"), Some(json!(true)));
        assert_eq!(of("2.5 == 2.50"), Some(json!(true)));
        // `!` before `==` before `&&` before `||`.
        assert_eq!(of("!vars.A == false"), Some(json!(true)));
        assert_eq!(text("vars.A == 'cf-2g' && 'x' || 'y'").unwrap(), "x");
        assert_eq!(text("vars.A == 'cf-4g' && 'x' || 'y'").unwrap(), "y");
        assert_eq!(text("'y' || vars.EMPTY && 'x'").unwrap(), "y");
        assert_eq!(text("vars.EMPTY || 'a' && 'b'").unwrap(), "b");
        assert_eq!(
            of("vars.A == 'cf-2g' == true"),
            Some(json!(true)),
            "left to right"
        );
    }

    #[test]
    fn an_operand_github_skips_needs_only_to_parse() {
        // GitHub stops at the operand that decides `||` or `&&`, so what follows is never compared or called.
        let lists = "fromJSON('[1]') == fromJSON('[1]')";
        assert_eq!(
            text(&format!("vars.EMPTY && {lists} || 'cf-2g'")).unwrap(),
            "cf-2g"
        );
        assert_eq!(text(&format!("'cf-4g' || {lists}")).unwrap(), "cf-4g");
        assert_eq!(text("'cf-4g' || format('{0:x}', 1)").unwrap(), "cf-4g");
        assert_eq!(
            text(&format!("false && ({lists} || 'x') || 'cf-2g'")).unwrap(),
            "cf-2g"
        );
        // An operand that is reached is still read, and one that does not parse is never read.
        assert_eq!(of(&format!("vars.A && {lists} || 'cf-2g'")), None);
        assert_eq!(of(&format!("vars.EMPTY || {lists}")), None);
        assert_eq!(
            of("'cf-4g' || hashFiles('x')"),
            None,
            "GitHub refuses a function it does not know"
        );
        assert_eq!(of("'cf-4g' || =="), None);
        assert_eq!(of("'cf-4g' || ("), None);
    }

    #[test]
    fn texts_are_equal_by_each_character_in_any_case() {
        assert_eq!(of("'Straße' == 'STRASSE'"), Some(json!(false)));
        assert_eq!(of("'straße' == 'STRAßE'"), Some(json!(true)));
        assert_eq!(of("'Żółć' == 'żÓŁĆ'"), Some(json!(true)));
        assert_eq!(of("'ab' == 'abc'"), Some(json!(false)));
    }

    #[test]
    fn a_runs_on_that_falls_back_unless_a_variable_names_another_runner_is_read() {
        // heimforge's check-build (2026-11-21), with its variable set to the pool's label.
        let heavy =
            "${{ vars.HEAVY != 'self-hosted' && vars.HEAVY || fromJSON('[\"cf-4g\",\"cf-macos\"]') }}";
        let labels = |vars: &[(&str, &str)]| {
            let vars = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            evaluate(heavy, &vars)
        };
        let mac = Some(vec!["cf-4g".to_string(), "cf-macos".to_string()]);
        assert!(is_pool_expression(heavy));
        assert_eq!(labels(&[("HEAVY", "self-hosted")]), mac);
        assert_eq!(
            labels(&[("HEAVY", "SELF-HOSTED")]),
            mac,
            "GitHub compares without regard to case"
        );
        assert_eq!(labels(&[]), mac, "unset, the variable is empty");
        assert_eq!(labels(&[("HEAVY", "cf-8g")]), Some(vec!["cf-8g".to_string()]));
    }

    #[test]
    fn variables_literals_and_json() {
        assert_eq!(text("vars.A").unwrap(), "cf-2g");
        assert_eq!(text("VARS.a").unwrap(), "cf-2g", "names ignore case");
        assert_eq!(text("vars['A']").unwrap(), "cf-2g");
        assert_eq!(text("vars.MISSING").unwrap(), "");
        assert_eq!(of("true"), Some(json!(true)));
        assert_eq!(of("FALSE"), Some(json!(false)));
        assert_eq!(of("null"), Some(Value::Null));
        assert_eq!(of("0x10"), Some(json!(16)));
        assert_eq!(of("1e3"), Some(json!(1000)));
        assert_eq!(of("toJSON(vars.A)"), Some(json!("\"cf-2g\"")));
        assert_eq!(
            of("fromJSON(toJSON(vars.LIST))"),
            Some(json!(r#"["cf-8g","cf-macos"]"#))
        );
        assert_eq!(of("fromJSON(vars.LIST)"), Some(json!(["cf-8g", "cf-macos"])));
    }

    #[test]
    fn the_runs_on_of_a_job_that_names_its_size_in_a_variable_or_a_format_is_read() {
        let labels = |label: &str, vars: &[(&str, &str)]| {
            let vars = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            evaluate(label, &vars)
        };
        let heavy = "${{ fromJSON(vars.HEAVY || format('\"{0}\"', vars.RUNNER || 'ubuntu-latest')) }}";
        assert_eq!(
            labels(heavy, &[("RUNNER", "cf-2g")]),
            Some(vec!["cf-2g".to_string()])
        );
        assert_eq!(labels(heavy, &[]), Some(vec!["ubuntu-latest".to_string()]));
        assert_eq!(
            labels(
                heavy,
                &[("HEAVY", r#"["cf-8g","cf-macos"]"#), ("RUNNER", "cf-2g")]
            ),
            Some(vec!["cf-8g".to_string(), "cf-macos".to_string()])
        );
        // A `}}` inside a literal does not end the expression, as GitHub reads it.
        assert_eq!(
            labels("${{ format('{{{0}}}', vars.R) }}", &[("R", "x")]),
            Some(vec!["{x}".to_string()])
        );
        assert_eq!(labels("${{ vars.R }}-${{ vars.R }}", &[("R", "x")]), None);
        assert!(is_pool_expression("${{ format('{{{0}}}', vars.R) }}"));
        assert!(!is_pool_expression("${{ vars.R }}-${{ vars.R }}"));
    }

    #[test]
    fn nesting_deeper_than_the_reader_goes_is_not_read_and_does_not_overflow() {
        let deep = |n: usize| format!("{}vars.A{}", "(".repeat(n), ")".repeat(n));
        assert_eq!(of(&deep(MAX_DEPTH - 1)), Some(json!("cf-2g")));
        assert_eq!(of(&deep(MAX_DEPTH + 1)), None);
        assert_eq!(of(&deep(100_000)), None);
        let calls = format!("{}vars.A{}", "toJSON(".repeat(100_000), ")".repeat(100_000));
        assert_eq!(of(&calls), None);
    }

    #[test]
    fn a_value_that_would_grow_past_the_bound_is_not_read() {
        // Each level doubles the text: 2^24 times 8 bytes, were it built.
        let mut expression = "'xxxxxxxx'".to_string();
        for _ in 0..24 {
            expression = format!("format('{{0}}{{0}}', {expression})");
        }
        let began = std::time::Instant::now();
        assert_eq!(of(&expression), None);
        assert!(
            began.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
        // Just under the bound it is read.
        let mut expression = "'x'".to_string();
        let mut len = 1;
        while len * 2 <= MAX_VALUE_BYTES {
            expression = format!("format('{{0}}{{0}}', {expression})");
            len *= 2;
        }
        assert_eq!(text(&expression).map(|s| s.len()), Some(len));
    }

    fn leaf() -> impl Strategy<Value = String> {
        prop_oneof![
            "\\PC{0,12}".prop_map(|s| quote(&s)),
            prop::sample::select(vec![
                "vars.A",
                "vars.EMPTY",
                "vars.LIST",
                "vars['B']",
                "VARS.a",
                "vars.MISSING",
                "true",
                "false",
                "null",
                "0",
                "1",
                "2.5",
            ])
            .prop_map(String::from),
        ]
    }

    /// Expressions the reader reads: every operator and function it knows, nested.
    fn expression() -> impl Strategy<Value = String> {
        leaf().prop_recursive(4, 24, 3, |inner| {
            prop_oneof![
                (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("{a} || {b}")),
                (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("({a}) && ({b})")),
                inner.clone().prop_map(|a| format!("!({a})")),
                (leaf(), leaf()).prop_map(|(a, b)| format!("({a} != {b})")),
                inner.clone().prop_map(|a| format!("({a})")),
                inner.clone().prop_map(|a| format!("toJSON({a})")),
                inner.clone().prop_map(|a| format!("fromJSON({a})")),
                (inner.clone(), inner.clone())
                    .prop_map(|(a, b)| format!("format('{{1}}-{{{{{{0}}}}}}', {a}, {b})")),
            ]
        })
    }

    proptest! {
        #[test]
        fn nothing_makes_the_reader_panic(inner in "[ -~\u{00e9}\u{1F600}]{0,80}") {
            let _ = value(&inner, &vars());
            let _ = evaluate(&format!("${{{{ {inner} }}}}"), &vars());
        }

        #[test]
        fn nothing_built_of_its_own_pieces_makes_it_panic(
            pieces in prop::collection::vec(prop::sample::select(vec![
                "(", ")", "||", ",", "'", "''", "{", "}", "{{", "}}", "{0}", "{1}", "vars.A", "vars[", "]", "format(",
                "toJSON(", "fromJSON(", "&&", "!", " ", "1", ".", "\u{1F600}",
            ]), 0..40)
        ) {
            let _ = value(&pieces.concat(), &vars());
        }

        #[test]
        fn format_of_a_literal_alone_is_the_literal(x in "\\PC{0,40}") {
            prop_assert_eq!(of(&format!("format('{{0}}', {})", quote(&x))), Some(Value::String(x.clone())));
            prop_assert_eq!(of(&quote(&x)), Some(Value::String(x)));
        }

        #[test]
        fn doubled_braces_are_one_brace_whatever_surrounds_them(x in "[a-z ]{0,10}", y in "[a-z ]{0,10}") {
            let template = format!("{x}{{{{{y}}}}}{{0}}");
            prop_assert_eq!(
                of(&format!("format({}, 'v')", quote(&template))),
                Some(Value::String(format!("{x}{{{y}}}v")))
            );
        }

        #[test]
        fn parentheses_around_an_expression_change_nothing(a in expression(), depth in 1usize..6) {
            let plain = of(&a);
            prop_assert!(plain.is_some(), "{} is read", a);
            let wrapped = format!("{}{a}{}", "(".repeat(depth), ")".repeat(depth));
            prop_assert_eq!(of(&wrapped), plain.clone());
            // And once more around what is wrapped already: the same again.
            prop_assert_eq!(of(&format!("({wrapped})")), plain);
        }

        #[test]
        fn and_gives_the_first_operand_that_is_empty_else_the_last(a in expression(), b in expression()) {
            let (x, y) = (of(&a).expect("a is read"), of(&b).expect("b is read"));
            let expected = if truthy(&x) { y } else { x };
            prop_assert_eq!(of(&format!("({a}) && ({b})")), Some(expected));
        }

        #[test]
        fn not_is_the_opposite_of_truthy(a in expression()) {
            let x = of(&a).expect("a is read");
            prop_assert_eq!(of(&format!("!({a})")), Some(json!(!truthy(&x))));
        }

        #[test]
        fn equality_is_symmetric_and_the_opposite_of_inequality(a in leaf(), b in leaf()) {
            let equal = of(&format!("{a} == {b}"));
            prop_assume!(equal.is_some(), "a list is no value to compare");
            prop_assert_eq!(of(&format!("{b} == {a}")), equal.clone());
            prop_assert_eq!(of(&format!("{a} != {b}")), equal.map(|e| json!(e != json!(true))));
        }

        #[test]
        fn a_text_equals_itself_in_any_case(x in "[a-zA-Z0-9 -]{0,20}") {
            prop_assert_eq!(of(&format!("{} == {}", quote(&x), quote(&x.to_uppercase()))), Some(json!(true)));
            prop_assert_eq!(of(&format!("{} != {}", quote(&x), quote(&x.to_lowercase()))), Some(json!(false)));
        }

        #[test]
        fn or_gives_the_first_operand_that_is_not_empty(a in expression(), b in expression()) {
            let (x, y) = (of(&a).expect("a is read"), of(&b).expect("b is read"));
            let expected = if truthy(&x) { x } else { y };
            prop_assert_eq!(of(&format!("({a}) || ({b})")), Some(expected));
        }
    }
}
