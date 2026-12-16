use regex::Regex;
use std::sync::LazyLock;

pub(super) const BLOCK: &str = "[[keyboard.bindings]]\nkey = \"Return\"\nmods = \"Shift\"\nchars = \"\\u001B\\r\"";

const ELEMENT: &str = "{ key = \"Return\", mods = \"Shift\", chars = \"\\u001B\\r\" }";

const MAX_DEPTH: usize = 128;

#[derive(Default, Debug)]
struct Entry {
    keys: Vec<String>,
    strings: Vec<(String, String)>,
}

impl Entry {
    fn string(&self, key: &str) -> Option<&str> {
        self.strings.iter().rev().find(|(name, _)| name == key).map(|(_, value)| value.as_str())
    }

    fn is_shift_enter(&self) -> bool {
        let key = self.string("key").unwrap_or_default();
        if !key.eq_ignore_ascii_case("return") && !key.eq_ignore_ascii_case("enter") {
            return false;
        }
        let mut mods = self.string("mods").unwrap_or_default().split('|').map(str::trim).filter(|m| !m.is_empty());
        matches!((mods.next(), mods.next()), (Some(only), None) if only.eq_ignore_ascii_case("shift"))
    }

    fn sends_newline(&self) -> bool {
        self.string("chars") == Some("\u{1b}\r") && !self.keys.iter().any(|key| key == "action" || key == "command")
    }
}

#[derive(Clone, Debug)]
struct ArraySpan {
    open: usize,
    close: usize,
    items: Vec<(usize, usize)>,
    trailing_comma: Option<usize>,
}

#[derive(Clone, Debug)]
struct TableSpan {
    open: usize,
    close: usize,
    last_end: Option<usize>,
    trailing_comma: Option<usize>,
}

enum Val {
    Str(String),
    Scalar,
    Array { span: ArraySpan, items: Vec<Val> },
    Table { span: TableSpan, pairs: Vec<(Vec<String>, Val)> },
}

#[derive(Debug)]
enum Bindings {
    Absent,
    Tables(Vec<Entry>),
    Inline { array: ArraySpan, entries: Vec<Entry> },
    Unsupported,
}

#[derive(Debug)]
enum Keyboard {
    Absent,
    Table,
    Inline(TableSpan),
    Unsupported,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Existing {
    None,
    Ours,
    Other,
}

#[derive(Debug)]
pub(super) struct Doc {
    bindings: Bindings,
    keyboard: Keyboard,
}

impl Doc {
    pub(super) fn existing(&self) -> Existing {
        let entries: &[Entry] = match &self.bindings {
            Bindings::Tables(entries) | Bindings::Inline { entries, .. } => entries,
            Bindings::Absent | Bindings::Unsupported => &[],
        };
        if entries.iter().any(|entry| entry.is_shift_enter() && entry.sends_newline()) {
            Existing::Ours
        } else if entries.iter().any(Entry::is_shift_enter) {
            Existing::Other
        } else {
            Existing::None
        }
    }
}

pub(super) enum Plan {
    Append,
    Text(String),
    Unsupported,
}

pub(super) fn plan(text: &str, doc: &Doc) -> Plan {
    match (&doc.bindings, &doc.keyboard) {
        (Bindings::Unsupported, _) | (_, Keyboard::Unsupported) => Plan::Unsupported,
        (Bindings::Inline { array, .. }, _) => Plan::Text(insert_into_array(text, array)),
        (Bindings::Absent, Keyboard::Inline(table)) => Plan::Text(insert_into_table(text, table)),
        (Bindings::Tables(_), Keyboard::Inline(_)) => Plan::Unsupported,
        (Bindings::Absent | Bindings::Tables(_), Keyboard::Absent | Keyboard::Table) => Plan::Append,
    }
}

pub(super) fn append(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + BLOCK.len() + 3);
    out.push_str(text);
    if !text.is_empty() && !text.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    out.push_str(BLOCK);
    out.push('\n');
    out
}

fn splice(text: &str, edits: &[(usize, usize, String)]) -> String {
    let mut out = String::with_capacity(text.len() + 128);
    let mut at = 0;
    for (start, end, content) in edits {
        out.push_str(&text[at..*start]);
        out.push_str(content);
        at = *end;
    }
    out.push_str(&text[at..]);
    out
}

fn insert_into_array(text: &str, array: &ArraySpan) -> String {
    let Some(&(last_start, last_end)) = array.items.last() else {
        return splice(text, &[(array.open + 1, array.open + 1, ELEMENT.to_string())]);
    };
    let inner = &text[array.open..array.close];
    if !inner.contains('\n') {
        return match array.trailing_comma {
            Some(comma) => splice(text, &[(comma + 1, comma + 1, format!(" {ELEMENT},"))]),
            None => splice(text, &[(last_end, last_end, format!(", {ELEMENT}"))]),
        };
    }
    let eol = if inner.contains("\r\n") { "\r\n" } else { "\n" };
    let line_start = text[..last_start].rfind('\n').map_or(0, |at| at + 1);
    let indent: String = text[line_start..].chars().take_while(|c| *c == ' ' || *c == '\t').collect();
    let after = array.trailing_comma.map_or(last_end, |comma| comma + 1);
    let line_end = match text[after..].find('\n').map(|at| after + at) {
        Some(at) if at > after && text.as_bytes()[at - 1] == b'\r' => at - 1,
        Some(at) => at,
        None => text.len(),
    };
    let rest = text[after..line_end].trim_start_matches([' ', '\t']);
    let rest_is_trivia = rest.is_empty() || rest.starts_with('#');
    let line = format!("{eol}{indent}{ELEMENT}");
    match (array.trailing_comma.is_some(), rest_is_trivia) {
        (true, true) => splice(text, &[(line_end, line_end, format!("{line},"))]),
        (true, false) => splice(text, &[(after, after, format!("{line},"))]),
        (false, true) => splice(text, &[(last_end, last_end, ",".to_string()), (line_end, line_end, line)]),
        (false, false) => splice(text, &[(last_end, last_end, format!(",{line}"))]),
    }
}

fn insert_into_table(text: &str, table: &TableSpan) -> String {
    let entry = format!("bindings = [{ELEMENT}]");
    match (table.last_end, table.trailing_comma) {
        (None, _) => {
            let inner = &text[table.open + 1..table.close];
            if inner.bytes().all(|c| c == b' ' || c == b'\t') {
                splice(text, &[(table.open + 1, table.close, format!(" {entry} "))])
            } else {
                splice(text, &[(table.open + 1, table.open + 1, format!(" {entry}"))])
            }
        }
        (Some(_), Some(comma)) => splice(text, &[(comma + 1, comma + 1, format!(" {entry},"))]),
        (Some(end), None) => splice(text, &[(end, end, format!(", {entry}"))]),
    }
}

fn is_bare(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

fn is_scalar_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'+' | b'-' | b'.' | b':')
}

static SCALAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:true|false",
        r"|[+-]?(?:inf|nan)",
        r"|0x[0-9A-Fa-f](?:_?[0-9A-Fa-f])*",
        r"|0o[0-7](?:_?[0-7])*",
        r"|0b[01](?:_?[01])*",
        r"|[+-]?(?:0|[1-9](?:_?[0-9])*)(?:\.[0-9](?:_?[0-9])*)?(?:[eE][+-]?[0-9](?:_?[0-9])*)?",
        r"|[0-9]{4}-[0-9]{2}-[0-9]{2}(?:[Tt ][0-9]{2}:[0-9]{2}(?::[0-9]{2}(?:\.[0-9]+)?)?(?:[Zz]|[+-][0-9]{2}:[0-9]{2})?)?",
        r"|[0-9]{2}:[0-9]{2}(?::[0-9]{2}(?:\.[0-9]+)?)?",
        r")$"
    ))
    .expect("scalar pattern")
});

static FULL_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$").expect("date pattern"));

type Read<T> = Result<T, String>;

struct Reader<'a> {
    text: &'a str,
    bytes: &'a [u8],
    at: usize,
    depth: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn peek_at(&self, ahead: usize) -> Option<u8> {
        self.bytes.get(self.at + ahead).copied()
    }

    fn starts(&self, pattern: &str) -> bool {
        self.bytes[self.at..].starts_with(pattern.as_bytes())
    }

    fn fail<T>(&self, what: &str) -> Read<T> {
        Err(format!("{what} at byte {}", self.at))
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.at += 1;
        }
    }

    fn is_control(c: u8) -> bool {
        (c < 0x20 && c != b'\t') || c == 0x7f
    }

    fn comment(&mut self) -> Read<()> {
        self.at += 1;
        while let Some(c) = self.peek() {
            if c == b'\n' || (c == b'\r' && self.peek_at(1) == Some(b'\n')) {
                break;
            }
            if Self::is_control(c) {
                return self.fail("control character in a comment");
            }
            self.at += 1;
        }
        Ok(())
    }

    fn newline(&mut self) -> bool {
        match self.peek() {
            Some(b'\n') => {
                self.at += 1;
                true
            }
            Some(b'\r') if self.peek_at(1) == Some(b'\n') => {
                self.at += 2;
                true
            }
            _ => false,
        }
    }

    fn line_end(&mut self) -> Read<()> {
        self.ws();
        if self.peek() == Some(b'#') {
            self.comment()?;
        }
        if self.peek().is_none() || self.newline() {
            Ok(())
        } else {
            self.fail("expected the end of the line")
        }
    }

    fn gap(&mut self) -> Read<()> {
        loop {
            self.ws();
            match self.peek() {
                Some(b'#') => self.comment()?,
                Some(b'\n' | b'\r') => {
                    if !self.newline() {
                        return self.fail("bare carriage return");
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn push_char(&mut self, out: &mut String) -> Read<()> {
        match self.text[self.at..].chars().next() {
            Some(ch) => {
                out.push(ch);
                self.at += ch.len_utf8();
                Ok(())
            }
            None => self.fail("unexpected end"),
        }
    }

    fn hex_char(&mut self, digits: usize, out: &mut String) -> Read<()> {
        let Some(hex) = self.text.get(self.at..self.at + digits) else {
            return self.fail("short escape");
        };
        if !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
            return self.fail("invalid escape");
        }
        let code = u32::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
        let Some(ch) = char::from_u32(code) else {
            return self.fail("escape is not a Unicode scalar value");
        };
        out.push(ch);
        self.at += digits;
        Ok(())
    }

    fn escape(&mut self, out: &mut String) -> Read<()> {
        self.at += 1;
        let Some(c) = self.peek() else {
            return self.fail("unterminated escape");
        };
        self.at += 1;
        match c {
            b'b' => out.push('\u{8}'),
            b't' => out.push('\t'),
            b'n' => out.push('\n'),
            b'f' => out.push('\u{c}'),
            b'r' => out.push('\r'),
            b'e' => out.push('\u{1b}'),
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'x' => self.hex_char(2, out)?,
            b'u' => self.hex_char(4, out)?,
            b'U' => self.hex_char(8, out)?,
            _ => {
                self.at -= 1;
                return self.fail("invalid escape");
            }
        }
        Ok(())
    }

    fn basic_string(&mut self) -> Read<String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return self.fail("unterminated string"),
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => self.escape(&mut out)?,
                Some(c) if c == b'\n' || c == b'\r' || Self::is_control(c) => {
                    return self.fail("control character in a string")
                }
                Some(_) => self.push_char(&mut out)?,
            }
        }
    }

    fn close_multiline(&mut self, quote: u8, out: &mut String) {
        let mut extra = 0;
        while extra < 2 && self.peek_at(3 + extra) == Some(quote) {
            extra += 1;
        }
        for _ in 0..extra {
            out.push(char::from(quote));
        }
        self.at += 3 + extra;
    }

    fn multiline_basic(&mut self) -> Read<String> {
        self.at += 3;
        self.newline();
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return self.fail("unterminated string"),
                Some(b'"') if self.starts("\"\"\"") => {
                    self.close_multiline(b'"', &mut out);
                    return Ok(out);
                }
                Some(b'\\') => {
                    let mut probe = self.at + 1;
                    while matches!(self.bytes.get(probe), Some(b' ' | b'\t')) {
                        probe += 1;
                    }
                    let line_ending = match self.bytes.get(probe) {
                        Some(b'\n') => true,
                        Some(b'\r') => self.bytes.get(probe + 1) == Some(&b'\n'),
                        _ => false,
                    };
                    if line_ending {
                        self.at = probe;
                        loop {
                            match self.peek() {
                                Some(b' ' | b'\t' | b'\n') => self.at += 1,
                                Some(b'\r') if self.peek_at(1) == Some(b'\n') => self.at += 2,
                                _ => break,
                            }
                        }
                    } else {
                        self.escape(&mut out)?;
                    }
                }
                Some(b'\n') => {
                    out.push('\n');
                    self.at += 1;
                }
                Some(b'\r') => {
                    if self.peek_at(1) != Some(b'\n') {
                        return self.fail("bare carriage return");
                    }
                    out.push_str("\r\n");
                    self.at += 2;
                }
                Some(c) if Self::is_control(c) => return self.fail("control character in a string"),
                Some(_) => self.push_char(&mut out)?,
            }
        }
    }

    fn literal_string(&mut self) -> Read<String> {
        self.at += 1;
        let start = self.at;
        loop {
            match self.peek() {
                None => return self.fail("unterminated string"),
                Some(b'\'') => {
                    let value = self.text[start..self.at].to_string();
                    self.at += 1;
                    return Ok(value);
                }
                Some(c) if c == b'\n' || c == b'\r' || Self::is_control(c) => {
                    return self.fail("control character in a string")
                }
                Some(_) => self.at += 1,
            }
        }
    }

    fn multiline_literal(&mut self) -> Read<String> {
        self.at += 3;
        self.newline();
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return self.fail("unterminated string"),
                Some(b'\'') if self.starts("'''") => {
                    self.close_multiline(b'\'', &mut out);
                    return Ok(out);
                }
                Some(b'\r') => {
                    if self.peek_at(1) != Some(b'\n') {
                        return self.fail("bare carriage return");
                    }
                    out.push_str("\r\n");
                    self.at += 2;
                }
                Some(c) if c != b'\n' && Self::is_control(c) => {
                    return self.fail("control character in a string")
                }
                Some(_) => self.push_char(&mut out)?,
            }
        }
    }

    fn simple_key(&mut self) -> Read<String> {
        match self.peek() {
            Some(b'"') => {
                if self.starts("\"\"\"") {
                    return self.fail("multi-line string as a key");
                }
                self.basic_string()
            }
            Some(b'\'') => {
                if self.starts("'''") {
                    return self.fail("multi-line string as a key");
                }
                self.literal_string()
            }
            Some(c) if is_bare(c) => {
                let start = self.at;
                while self.peek().is_some_and(is_bare) {
                    self.at += 1;
                }
                Ok(self.text[start..self.at].to_string())
            }
            _ => self.fail("expected a key"),
        }
    }

    fn key(&mut self) -> Read<Vec<String>> {
        let mut parts = vec![self.simple_key()?];
        loop {
            let before = self.at;
            self.ws();
            if self.peek() == Some(b'.') {
                self.at += 1;
                self.ws();
                parts.push(self.simple_key()?);
            } else {
                self.at = before;
                return Ok(parts);
            }
        }
    }

    fn enter(&mut self) -> Read<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.fail("nested too deeply");
        }
        Ok(())
    }

    fn value(&mut self) -> Read<Val> {
        match self.peek() {
            Some(b'"') if self.starts("\"\"\"") => Ok(Val::Str(self.multiline_basic()?)),
            Some(b'"') => Ok(Val::Str(self.basic_string()?)),
            Some(b'\'') if self.starts("'''") => Ok(Val::Str(self.multiline_literal()?)),
            Some(b'\'') => Ok(Val::Str(self.literal_string()?)),
            Some(b'[') => self.array(),
            Some(b'{') => self.inline_table(),
            Some(_) => self.scalar(),
            None => self.fail("expected a value"),
        }
    }

    fn scalar(&mut self) -> Read<Val> {
        let start = self.at;
        while self.peek().is_some_and(is_scalar_char) {
            self.at += 1;
        }
        let date_then_time = FULL_DATE.is_match(&self.text[start..self.at])
            && self.peek() == Some(b' ')
            && self.peek_at(1).is_some_and(|c| c.is_ascii_digit())
            && self.peek_at(2).is_some_and(|c| c.is_ascii_digit())
            && self.peek_at(3) == Some(b':');
        if date_then_time {
            self.at += 1;
            while self.peek().is_some_and(is_scalar_char) {
                self.at += 1;
            }
        }
        if start == self.at || !SCALAR.is_match(&self.text[start..self.at]) {
            self.at = start;
            return self.fail("invalid value");
        }
        Ok(Val::Scalar)
    }

    fn array(&mut self) -> Read<Val> {
        self.enter()?;
        let open = self.at;
        self.at += 1;
        let mut items = Vec::new();
        let mut spans = Vec::new();
        let mut trailing_comma = None;
        loop {
            self.gap()?;
            match self.peek() {
                Some(b']') => {
                    let close = self.at;
                    self.at += 1;
                    self.depth -= 1;
                    let span = ArraySpan { open, close, items: spans, trailing_comma };
                    return Ok(Val::Array { span, items });
                }
                None => return self.fail("unterminated array"),
                Some(b',') => return self.fail("unexpected comma"),
                Some(_) => {}
            }
            let start = self.at;
            items.push(self.value()?);
            spans.push((start, self.at));
            trailing_comma = None;
            self.gap()?;
            match self.peek() {
                Some(b',') => {
                    trailing_comma = Some(self.at);
                    self.at += 1;
                }
                Some(b']') => {}
                _ => return self.fail("expected , or ]"),
            }
        }
    }

    fn inline_table(&mut self) -> Read<Val> {
        self.enter()?;
        let open = self.at;
        self.at += 1;
        let mut pairs = Vec::new();
        let mut last_end = None;
        let mut trailing_comma = None;
        loop {
            self.gap()?;
            match self.peek() {
                Some(b'}') => {
                    let close = self.at;
                    self.at += 1;
                    self.depth -= 1;
                    let span = TableSpan { open, close, last_end, trailing_comma };
                    return Ok(Val::Table { span, pairs });
                }
                None => return self.fail("unterminated inline table"),
                Some(b',') => return self.fail("unexpected comma"),
                Some(_) => {}
            }
            let key = self.key()?;
            self.ws();
            if self.peek() != Some(b'=') {
                return self.fail("expected =");
            }
            self.at += 1;
            self.ws();
            let value = self.value()?;
            last_end = Some(self.at);
            trailing_comma = None;
            pairs.push((key, value));
            self.gap()?;
            match self.peek() {
                Some(b',') => {
                    trailing_comma = Some(self.at);
                    self.at += 1;
                }
                Some(b'}') => {}
                _ => return self.fail("expected , or }"),
            }
        }
    }
}

fn is(path: &[String], want: &[&str]) -> bool {
    path.len() == want.len() && path.iter().zip(want).all(|(have, want)| have == want)
}

fn under(path: &[String], prefix: &[&str]) -> bool {
    path.len() > prefix.len() && path.iter().zip(prefix).all(|(have, want)| have == want)
}

fn entry_of(value: Val) -> Entry {
    let mut entry = Entry::default();
    if let Val::Table { pairs, .. } = value {
        for (key, value) in pairs {
            if key.len() == 1 {
                if let Val::Str(text) = &value {
                    entry.strings.push((key[0].clone(), text.clone()));
                }
            }
            entry.keys.push(key.into_iter().next().unwrap_or_default());
        }
    }
    entry
}

struct State {
    bindings: Bindings,
    keyboard: Keyboard,
    table: Vec<String>,
    in_entry: bool,
}

impl State {
    fn keyboard_used(&mut self, inner: bool) {
        match self.keyboard {
            Keyboard::Absent => self.keyboard = Keyboard::Table,
            Keyboard::Inline(_) if !inner => self.keyboard = Keyboard::Unsupported,
            _ => {}
        }
    }

    fn header(&mut self, path: Vec<String>, array: bool) {
        self.in_entry = false;
        if is(&path, &["keyboard", "bindings"]) {
            if array {
                match &mut self.bindings {
                    Bindings::Absent => self.bindings = Bindings::Tables(vec![Entry::default()]),
                    Bindings::Tables(entries) => entries.push(Entry::default()),
                    _ => self.bindings = Bindings::Unsupported,
                }
                self.in_entry = true;
            } else {
                self.bindings = Bindings::Unsupported;
            }
            self.keyboard_used(false);
        } else if under(&path, &["keyboard", "bindings"]) {
            match &mut self.bindings {
                Bindings::Tables(entries) => {
                    if let Some(entry) = entries.last_mut() {
                        entry.keys.push(path[2].clone());
                    }
                }
                _ => self.bindings = Bindings::Unsupported,
            }
            self.keyboard_used(false);
        } else if is(&path, &["keyboard"]) {
            self.keyboard = match self.keyboard {
                Keyboard::Absent | Keyboard::Table if !array => Keyboard::Table,
                _ => Keyboard::Unsupported,
            };
        } else if under(&path, &["keyboard"]) {
            self.keyboard_used(false);
        }
        self.table = path;
    }

    fn keyval(&mut self, key: Vec<String>, value: Val) {
        if self.in_entry {
            if let Bindings::Tables(entries) = &mut self.bindings {
                if let Some(entry) = entries.last_mut() {
                    if key.len() == 1 {
                        if let Val::Str(text) = &value {
                            entry.strings.push((key[0].clone(), text.clone()));
                        }
                    }
                    entry.keys.push(key[0].clone());
                }
            }
            return;
        }
        let mut full = self.table.clone();
        full.extend(key);
        self.define(full, value, false);
    }

    fn define(&mut self, full: Vec<String>, value: Val, inner: bool) {
        if is(&full, &["keyboard"]) {
            match value {
                Val::Table { span, pairs } if matches!(self.keyboard, Keyboard::Absent) => {
                    self.keyboard = Keyboard::Inline(span);
                    for (key, value) in pairs {
                        let mut path = vec!["keyboard".to_string()];
                        path.extend(key);
                        self.define(path, value, true);
                    }
                }
                _ => self.keyboard = Keyboard::Unsupported,
            }
        } else if is(&full, &["keyboard", "bindings"]) {
            self.keyboard_used(inner);
            match value {
                Val::Array { span, items } if matches!(self.bindings, Bindings::Absent) => {
                    let entries = items.into_iter().map(entry_of).collect();
                    self.bindings = Bindings::Inline { array: span, entries };
                }
                _ => self.bindings = Bindings::Unsupported,
            }
        } else if under(&full, &["keyboard", "bindings"]) {
            self.keyboard_used(inner);
            self.bindings = Bindings::Unsupported;
        } else if under(&full, &["keyboard"]) {
            self.keyboard_used(inner);
        }
    }
}

pub(super) fn scan(text: &str) -> Result<Doc, String> {
    let mut reader = Reader { text, bytes: text.as_bytes(), at: 0, depth: 0 };
    if text.starts_with('\u{feff}') {
        reader.at = 3;
    }
    let mut state = State {
        bindings: Bindings::Absent,
        keyboard: Keyboard::Absent,
        table: Vec::new(),
        in_entry: false,
    };
    loop {
        reader.ws();
        match reader.peek() {
            None => break,
            Some(b'#' | b'\n' | b'\r') => reader.line_end()?,
            Some(b'[') => {
                let array = reader.peek_at(1) == Some(b'[');
                reader.at += if array { 2 } else { 1 };
                reader.ws();
                let path = reader.key()?;
                reader.ws();
                if array {
                    if !reader.starts("]]") {
                        return reader.fail("expected ]]");
                    }
                    reader.at += 2;
                } else {
                    if reader.peek() != Some(b']') {
                        return reader.fail("expected ]");
                    }
                    reader.at += 1;
                }
                state.header(path, array);
                reader.line_end()?;
            }
            Some(_) => {
                let key = reader.key()?;
                reader.ws();
                if reader.peek() != Some(b'=') {
                    return reader.fail("expected =");
                }
                reader.at += 1;
                reader.ws();
                let value = reader.value()?;
                state.keyval(key, value);
                reader.line_end()?;
            }
        }
    }
    Ok(Doc { bindings: state.bindings, keyboard: state.keyboard })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(text: &str) -> String {
        let doc = scan(text).unwrap();
        assert_eq!(doc.existing(), Existing::None);
        let new = match plan(text, &doc) {
            Plan::Append => append(text),
            Plan::Text(new) => new,
            Plan::Unsupported => panic!("unsupported: {text}"),
        };
        assert_eq!(scan(&new).unwrap().existing(), Existing::Ours, "{new}");
        new
    }

    #[test]
    fn fresh_file_matches_the_reference_bytes() {
        assert_eq!(append(""), "\n[[keyboard.bindings]]\nkey = \"Return\"\nmods = \"Shift\"\nchars = \"\\u001B\\r\"\n");
        assert_eq!(append("").len(), 72);
    }

    #[test]
    fn appends_after_existing_tables_and_comments() {
        let text = "# theme\n[colors.primary]\nbackground = '#1d1f21' # dark\n\n[[keyboard.bindings]]\nkey = \"N\"\nmods = \"Control|Shift\"\naction = \"SpawnNewInstance\"";
        let new = edited(text);
        assert_eq!(new, format!("{text}\n\n{BLOCK}\n"));
    }

    #[test]
    fn inserts_into_inline_arrays() {
        let single = "[keyboard]\nbindings = [{ key = \"N\", mods = \"Control\", action = \"SpawnNewInstance\" }]\n";
        assert_eq!(
            edited(single),
            format!("[keyboard]\nbindings = [{{ key = \"N\", mods = \"Control\", action = \"SpawnNewInstance\" }}, {ELEMENT}]\n")
        );
        let multi = "keyboard.bindings = [\n  { key = \"N\", mods = \"Control\", action = \"SpawnNewInstance\" } # spawn\n]\n";
        assert_eq!(
            edited(multi),
            format!("keyboard.bindings = [\n  {{ key = \"N\", mods = \"Control\", action = \"SpawnNewInstance\" }}, # spawn\n  {ELEMENT}\n]\n")
        );
        let trailing = "[keyboard]\nbindings = [\n  { key = \"N\", mods = \"Control\", chars = \"x\" },\n]\n";
        assert_eq!(
            edited(trailing),
            format!("[keyboard]\nbindings = [\n  {{ key = \"N\", mods = \"Control\", chars = \"x\" }},\n  {ELEMENT},\n]\n")
        );
        assert_eq!(edited("[keyboard]\nbindings = []\n"), format!("[keyboard]\nbindings = [{ELEMENT}]\n"));
    }

    #[test]
    fn inserts_into_an_inline_keyboard_table() {
        assert_eq!(edited("keyboard = {}\n"), format!("keyboard = {{ bindings = [{ELEMENT}] }}\n"));
    }

    #[test]
    fn recognises_existing_bindings() {
        let ours = "[[keyboard.bindings]]\nkey = \"Return\"\nmods = \"Shift\"\nchars = \"\\u001B\\r\"\n";
        assert_eq!(scan(ours).unwrap().existing(), Existing::Ours);
        let other = "[[keyboard.bindings]]\nkey = \"Enter\"\nmods = \"Shift\"\naction = \"ToggleViMode\"\n";
        assert_eq!(scan(other).unwrap().existing(), Existing::Other);
        let scattered = "[[keyboard.bindings]]\nkey = \"Return\"\nmods = \"Control\"\nchars = \"x\"\n[[keyboard.bindings]]\nkey = \"A\"\nmods = \"Shift\"\nchars = \"y\"\n";
        assert_eq!(scan(scattered).unwrap().existing(), Existing::None);
    }

    #[test]
    fn refuses_what_it_cannot_extend_or_read() {
        let table = "[keyboard.bindings]\nfoo = 1\n";
        assert!(matches!(plan(table, &scan(table).unwrap()), Plan::Unsupported));
        let scalar = "keyboard = 3\n";
        assert!(matches!(plan(scalar, &scan(scalar).unwrap()), Plan::Unsupported));
        assert!(scan("a = \n").is_err());
        assert!(scan("a = \"unterminated\n").is_err());
        assert!(scan("[a\n").is_err());
    }

    #[test]
    fn reads_the_rest_of_the_grammar() {
        let text = concat!(
            "\u{feff}title = '''\nmulti\n'''\n",
            "s = \"\"\"\\\n  folded \"\"\"\"\n",
            "n = [1_000, 0x_1, -inf, 1e3, 1979-05-27 07:32:00Z, 07:32, true]\n",
            "\"quoted key\".'lit' = { a = 1, b = [ { c = \"d\" } ] }\n",
            "[[hints.enabled]]\nregex = \"x\"\n",
        );
        assert!(scan(text).is_err(), "0x_1 is not a valid integer");
        let valid = text.replace("0x_1", "0x1");
        assert_eq!(scan(&valid).unwrap().existing(), Existing::None);
    }
}
