use anyhow::{anyhow, bail, Context, Result};
use serde_json::{Map, Number, Value};
use std::{borrow::Cow, ops::Range};

pub const NOT_FIRST: &str = "`export const meta = { name, description, phases }` must be the FIRST statement in the script";

pub fn parse(source: &str) -> Result<Value> {
    parse_with_span(source).map(|(value, _, _)| value)
}

pub(crate) fn parse_script(source: &str) -> Result<(Value, &str)> {
    let (value, _, end) = parse_with_span(source)?;
    let rest = &source[end..];
    let skipped = rest.find(|ch: char| ch != ';' && !ch.is_whitespace()).unwrap_or(rest.len());
    let body = match rest[..skipped].rfind('\n') {
        Some(newline) => &rest[newline + 1..],
        None => rest,
    };
    Ok((value, body.trim_start()))
}

pub(crate) fn rename_for_save<'a>(source: &'a str, requested: &str, replacement: &str, rewrite: bool) -> Result<(Cow<'a, str>, String)> {
    let (mut value, span, _) = parse_with_span(source)?;
    let Value::String(current) = value["name"].take() else { unreachable!("validated workflow name") };
    if !rewrite || current == requested || current == replacement {
        return Ok((Cow::Borrowed(source), current));
    }
    let name = serde_json::to_string(replacement)?;
    let mut saved = String::with_capacity(source.len() - span.len() + name.len());
    saved.push_str(&source[..span.start]);
    saved.push_str(&name);
    saved.push_str(&source[span.end..]);
    Ok((Cow::Owned(saved), replacement.into()))
}

fn parse_with_span(source: &str) -> Result<(Value, Range<usize>, usize)> {
    let mut parser = Parser { source, pos: 0, name_span: None };
    if source.starts_with('\u{feff}') {
        parser.pos = '\u{feff}'.len_utf8();
    }
    let opened = (|| -> Result<()> {
        parser.trivia()?;
        parser.keyword("export")?;
        parser.trivia()?;
        parser.keyword("const")?;
        parser.trivia()?;
        parser.keyword("meta")?;
        parser.trivia()?;
        parser.expect('=')?;
        parser.trivia()?;
        if parser.peek() != Some('{') {
            bail!("not an object");
        }
        Ok(())
    })();
    if opened.is_err() {
        bail!(NOT_FIRST);
    }
    let value = parser.value(0).map_err(|error| anyhow!("meta must be a pure literal: {error}"))?;
    let mut end = parser.pos;
    let had_line_break = parser.trivia()?;
    match parser.peek() {
        Some(';') => {
            parser.bump();
            end = parser.pos;
        }
        None => {}
        Some(ch) if had_line_break
            && !matches!(ch, '(' | '[' | '.' | '+' | '-' | '*' | '/' | '%' | '?' | '<' | '>' | '=' | '!' | '&' | '|' | '^' | ',' | '`')
            && !parser.next_is_keyword("in") && !parser.next_is_keyword("instanceof") => {}
        _ => bail!("workflow metadata declaration must end after the object literal"),
    }
    let object = value.as_object().expect("metadata is parsed as an object");
    for field in ["name", "description"] {
        match object.get(field).and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => {}
            _ => bail!("meta.{field} must be a non-empty string"),
        }
    }
    if let Some(value) = object.get("whenToUse") {
        if !value.is_string() { bail!("workflow metadata whenToUse must be a string"); }
    }
    if let Some(phases) = object.get("phases") {
        let phases = phases.as_array().ok_or_else(|| anyhow!("workflow metadata phases must be an array"))?;
        for (index, phase) in phases.iter().enumerate() {
            let phase = phase.as_object().ok_or_else(|| anyhow!("workflow phase {index} must be an object"))?;
            match phase.get("title").and_then(Value::as_str) {
                Some(title) if !title.trim().is_empty() => {}
                _ => bail!("workflow phase {index} requires a nonempty string title"),
            }
            for field in ["detail", "model"] {
                if phase.get(field).is_some_and(|value| !value.is_string()) {
                    bail!("workflow phase {index} {field} must be a string");
                }
            }
        }
    }
    Ok((value, parser.name_span.expect("validated workflow name span"), end))
}

struct Parser<'a> {
    source: &'a str,
    pos: usize,
    name_span: Option<Range<usize>>,
}

impl Parser<'_> {
    fn rest(&self) -> &str { &self.source[self.pos..] }
    fn peek(&self) -> Option<char> { self.rest().chars().next() }
    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }
    fn expect(&mut self, expected: char) -> Result<()> {
        if self.peek() != Some(expected) { bail!("expected '{expected}' in workflow metadata at byte {}", self.pos); }
        self.bump();
        Ok(())
    }
    fn trivia(&mut self) -> Result<bool> {
        let mut newline = false;
        loop {
            while let Some(ch) = self.peek() {
                if !matches!(ch, '\u{0009}' | '\u{000b}' | '\u{000c}' | '\u{0020}' | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}' | '\n' | '\r' | '\u{2028}' | '\u{2029}') { break; }
                newline |= matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}');
                self.bump();
            }
            if self.rest().starts_with("//") {
                self.pos += 2;
                while let Some(ch) = self.peek() {
                    if matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') { break; }
                    self.bump();
                }
            } else if self.rest().starts_with("/*") {
                self.pos += 2;
                let end = self.rest().find("*/").ok_or_else(|| anyhow!("unterminated workflow metadata comment"))?;
                newline |= self.rest()[..end].chars().any(|ch| matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}'));
                self.pos += end + 2;
            } else { return Ok(newline); }
        }
    }
    fn identifier(&mut self) -> Result<String> {
        let start = self.pos;
        match self.peek() {
            Some(ch) if ch == '_' || ch == '$' || ch.is_alphabetic() => { self.bump(); }
            _ => bail!("expected identifier in workflow metadata at byte {}", self.pos),
        }
        while self.peek().is_some_and(|ch| ch == '_' || ch == '$' || ch.is_alphanumeric() || ch == '\u{200c}' || ch == '\u{200d}') { self.bump(); }
        Ok(self.source[start..self.pos].to_owned())
    }
    fn keyword(&mut self, word: &str) -> Result<()> {
        if self.identifier()? != word { bail!("expected '{word}' in workflow metadata declaration"); }
        Ok(())
    }
    fn next_is_keyword(&self, word: &str) -> bool {
        self.rest().strip_prefix(word).is_some_and(|rest| {
            !rest.chars().next().is_some_and(|ch| ch == '_' || ch == '$' || ch.is_alphanumeric() || ch == '\u{200c}' || ch == '\u{200d}')
        })
    }
    fn value(&mut self, depth: usize) -> Result<Value> {
        if depth > 64 { bail!("workflow metadata nesting limit exceeded"); }
        self.trivia()?;
        match self.peek() {
            Some('{') => self.object(depth + 1),
            Some('[') => self.array(depth + 1),
            Some('\'' | '"') => Ok(Value::String(self.string()?)),
            Some('`') => Ok(Value::String(self.template()?)),
            Some('-' | '.' | '0'..='9') => self.number(),
            Some(ch) if ch == '$' || ch == '_' || ch.is_alphabetic() => match self.identifier()?.as_str() {
                "true" => Ok(Value::Bool(true)),
                "false" => Ok(Value::Bool(false)),
                "null" => Ok(Value::Null),
                _ => bail!("non-literal node type in meta: Identifier"),
            },
            _ => bail!("expected literal in workflow metadata at byte {}", self.pos),
        }
    }
    fn template(&mut self) -> Result<String> {
        self.expect('`')?;
        let mut result = String::new();
        loop {
            let ch = self.bump().ok_or_else(|| anyhow!("unterminated template literal"))?;
            match ch {
                '`' => return Ok(result),
                '$' if self.peek() == Some('{') => bail!("template interpolation not allowed in meta"),
                '\\' => {
                    let escaped = self.bump().ok_or_else(|| anyhow!("unterminated template literal"))?;
                    match escaped {
                        'n' => result.push('\n'),
                        't' => result.push('\t'),
                        'r' => result.push('\r'),
                        'b' => result.push('\u{8}'),
                        'f' => result.push('\u{c}'),
                        'v' => result.push('\u{b}'),
                        '0' if !self.peek().is_some_and(|c| c.is_ascii_digit()) => result.push('\0'),
                        '\n' | '\u{2028}' | '\u{2029}' => {}
                        '\r' => {
                            if self.peek() == Some('\n') {
                                self.bump();
                            }
                        }
                        '`' | '$' | '\\' | '\'' | '"' => result.push(escaped),
                        _ => bail!("unsupported escape in template literal"),
                    }
                }
                '\r' => {
                    if self.peek() == Some('\n') {
                        self.bump();
                    }
                    result.push('\n');
                }
                other => result.push(other),
            }
        }
    }
    fn object(&mut self, depth: usize) -> Result<Value> {
        self.expect('{')?;
        let mut object = Map::new();
        loop {
            self.trivia()?;
            if self.peek() == Some('}') { self.bump(); break; }
            let key = match self.peek() {
                Some('\'' | '"') => self.string()?,
                _ => self.identifier()?,
            };
            if key == "__proto__" { bail!("__proto__ is not allowed in workflow metadata"); }
            self.trivia()?;
            self.expect(':')?;
            let name_start = if depth == 1 && key == "name" {
                self.trivia()?;
                Some(self.pos)
            } else { None };
            let value = self.value(depth)?;
            if let Some(start) = name_start { self.name_span = Some(start..self.pos); }
            if object.insert(key.clone(), value).is_some() { bail!("duplicate workflow metadata property '{key}'"); }
            self.trivia()?;
            match self.peek() {
                Some(',') => { self.bump(); }
                Some('}') => { self.bump(); break; }
                _ => bail!("expected ',' or '}}' in workflow metadata at byte {}", self.pos),
            }
        }
        Ok(Value::Object(object))
    }
    fn array(&mut self, depth: usize) -> Result<Value> {
        self.expect('[')?;
        let mut values = Vec::new();
        loop {
            self.trivia()?;
            if self.peek() == Some(']') { self.bump(); break; }
            values.push(self.value(depth)?);
            self.trivia()?;
            match self.peek() {
                Some(',') => { self.bump(); }
                Some(']') => { self.bump(); break; }
                _ => bail!("expected ',' or ']' in workflow metadata at byte {}", self.pos),
            }
        }
        Ok(Value::Array(values))
    }
    fn hex_digits(&mut self, count: usize) -> Result<u32> {
        let mut value = 0;
        for _ in 0..count {
            let digit = self.bump().and_then(|ch| ch.to_digit(16)).ok_or_else(|| anyhow!("invalid hexadecimal escape in workflow metadata"))?;
            value = value * 16 + digit;
        }
        Ok(value)
    }
    fn unicode_escape(&mut self) -> Result<u32> {
        if self.peek() == Some('{') {
            self.bump();
            let start = self.pos;
            while self.peek().is_some_and(|ch| ch.is_ascii_hexdigit()) { self.bump(); }
            if start == self.pos || self.pos - start > 6 { bail!("invalid Unicode escape in workflow metadata"); }
            let value = u32::from_str_radix(&self.source[start..self.pos], 16)?;
            self.expect('}')?;
            Ok(value)
        } else { self.hex_digits(4) }
    }
    fn string(&mut self) -> Result<String> {
        let quote = self.bump().ok_or_else(|| anyhow!("expected string"))?;
        let mut result = String::new();
        loop {
            let ch = self.bump().ok_or_else(|| anyhow!("unterminated workflow metadata string"))?;
            if ch == quote { return Ok(result); }
            if matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') { bail!("newline in workflow metadata string"); }
            if ch != '\\' { result.push(ch); continue; }
            let escaped = self.bump().ok_or_else(|| anyhow!("unterminated workflow metadata escape"))?;
            match escaped {
                '\n' | '\u{2028}' | '\u{2029}' => {}
                '\r' => { if self.peek() == Some('\n') { self.bump(); } }
                'b' => result.push('\u{0008}'),
                'f' => result.push('\u{000c}'),
                'n' => result.push('\n'),
                'r' => result.push('\r'),
                't' => result.push('\t'),
                'v' => result.push('\u{000b}'),
                '0' if !self.peek().is_some_and(|ch| ch.is_ascii_digit()) => result.push('\0'),
                '0'..='9' => bail!("legacy numeric escapes are not allowed in workflow metadata"),
                'x' => {
                    let value = self.hex_digits(2)?;
                    result.push(char::from_u32(value).ok_or_else(|| anyhow!("invalid string escape"))?);
                }
                'u' => {
                    let mut value = self.unicode_escape()?;
                    if (0xd800..=0xdbff).contains(&value) {
                        if !self.rest().starts_with("\\u") { bail!("unpaired Unicode surrogate in workflow metadata"); }
                        self.pos += 2;
                        let low = self.unicode_escape()?;
                        if !(0xdc00..=0xdfff).contains(&low) { bail!("unpaired Unicode surrogate in workflow metadata"); }
                        value = 0x10000 + ((value - 0xd800) << 10) + low - 0xdc00;
                    }
                    result.push(char::from_u32(value).ok_or_else(|| anyhow!("invalid Unicode escape in workflow metadata"))?);
                }
                other => result.push(other),
            }
        }
    }
    fn number(&mut self) -> Result<Value> {
        let start = self.pos;
        if self.peek() == Some('-') { self.bump(); }
        let negative = self.source[start..self.pos].starts_with('-');
        if self.rest().starts_with("0x") || self.rest().starts_with("0X") || self.rest().starts_with("0b") || self.rest().starts_with("0B") || self.rest().starts_with("0o") || self.rest().starts_with("0O") {
            let radix = match self.rest().as_bytes()[1].to_ascii_lowercase() { b'x' => 16, b'b' => 2, _ => 8 };
            self.pos += 2;
            let digits = self.pos;
            while self.peek().is_some_and(|ch| ch.is_ascii() && ch.to_digit(radix).is_some()) { self.bump(); }
            if self.pos == digits { bail!("invalid number in workflow metadata"); }
            let magnitude = u64::from_str_radix(&self.source[digits..self.pos], radix).context("workflow metadata number out of range")?;
            let value = if negative { Number::from_f64(-(magnitude as f64)).ok_or_else(|| anyhow!("invalid number"))? } else { Number::from(magnitude) };
            return Ok(Value::Number(value));
        }
        let integer_start = self.pos;
        while self.peek().is_some_and(|ch| ch.is_ascii_digit()) { self.bump(); }
        if self.pos - integer_start > 1 && self.source.as_bytes()[integer_start] == b'0' { bail!("invalid number in workflow metadata"); }
        if self.peek() == Some('.') {
            self.bump();
            let fraction_start = self.pos;
            while self.peek().is_some_and(|ch| ch.is_ascii_digit()) { self.bump(); }
            if integer_start == fraction_start - 1 && fraction_start == self.pos { bail!("invalid number in workflow metadata"); }
        } else if integer_start == self.pos {
            bail!("invalid number in workflow metadata");
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.bump();
            if matches!(self.peek(), Some('+' | '-')) { self.bump(); }
            let exponent = self.pos;
            while self.peek().is_some_and(|ch| ch.is_ascii_digit()) { self.bump(); }
            if exponent == self.pos { bail!("invalid exponent in workflow metadata"); }
        }
        let literal = &self.source[start..self.pos];
        if let Ok(number) = literal.parse::<i64>() { return Ok(Value::Number(number.into())); }
        if let Ok(number) = literal.parse::<u64>() { return Ok(Value::Number(number.into())); }
        let number: f64 = literal.parse().context("invalid workflow metadata number")?;
        Ok(Value::Number(Number::from_f64(number).ok_or_else(|| anyhow!("workflow metadata number must be finite"))?))
    }
}

pub fn reads_clock(source: &str) -> bool {
    #[derive(PartialEq)]
    enum Token<'a> {
        Word(&'a str),
        Punct(&'a str),
    }
    let bytes = source.as_bytes();
    let mut tokens: Vec<Token> = Vec::new();
    // Brace depths at which a template substitution resumes template text.
    let mut templates: Vec<usize> = Vec::new();
    let mut braces = 0usize;
    let mut i = 0;
    // Skips template text from `i` up to the closing backtick or a `${`.
    let template_text = |mut i: usize| -> (usize, bool) {
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b'`' => return (i + 1, false),
                b'$' if bytes.get(i + 1) == Some(&b'{') => return (i + 2, true),
                _ => i += 1,
            }
        }
        (i, false)
    };
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = source[i + 2..].find("*/").map_or(bytes.len(), |end| i + 2 + end + 2);
            }
            b'/' => {
                let regex = match tokens.last() {
                    None => true,
                    Some(Token::Punct(p)) => !matches!(*p, ")" | "]" | "}"),
                    Some(Token::Word(w)) => matches!(*w, "return" | "typeof" | "case" | "do" | "else" | "in" | "of" | "new" | "delete" | "void" | "throw" | "instanceof" | "yield" | "await"),
                };
                if regex {
                    i += 1;
                    let mut class = false;
                    while i < bytes.len() && bytes[i] != b'\n' {
                        match bytes[i] {
                            b'\\' => i += 1,
                            b'[' => class = true,
                            b']' => class = false,
                            b'/' if !class => break,
                            _ => {}
                        }
                        i += 1;
                    }
                    i += 1;
                    tokens.push(Token::Word("/regex/"));
                } else {
                    tokens.push(Token::Punct("/"));
                    i += 1;
                }
            }
            b'\'' | b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != c && bytes[i] != b'\n' {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
                tokens.push(Token::Word("\"string\""));
            }
            b'`' => {
                let (next, substitution) = template_text(i + 1);
                i = next;
                if substitution {
                    templates.push(braces);
                    braces += 1;
                    tokens.push(Token::Punct("("));
                } else {
                    tokens.push(Token::Word("\"string\""));
                }
            }
            b'{' => {
                braces += 1;
                tokens.push(Token::Punct("{"));
                i += 1;
            }
            b'}' => {
                braces = braces.saturating_sub(1);
                if templates.last() == Some(&braces) {
                    templates.pop();
                    let (next, substitution) = template_text(i + 1);
                    i = next;
                    if substitution {
                        templates.push(braces);
                        braces += 1;
                    }
                    tokens.push(Token::Word("\"string\""));
                } else {
                    tokens.push(Token::Punct("}"));
                    i += 1;
                }
            }
            b'?' if bytes.get(i + 1) == Some(&b'.') && !bytes.get(i + 2).is_some_and(u8::is_ascii_digit) => {
                tokens.push(Token::Punct("."));
                i += 2;
            }
            _ if c == b'_' || c == b'$' || c.is_ascii_alphanumeric() || c >= 0x80 => {
                let start = i;
                while i < bytes.len() && (bytes[i] == b'_' || bytes[i] == b'$' || bytes[i].is_ascii_alphanumeric() || bytes[i] >= 0x80) {
                    i += 1;
                }
                tokens.push(Token::Word(&source[start..i]));
            }
            _ => {
                tokens.push(Token::Punct(&source[i..i + 1]));
                i += 1;
            }
        }
    }
    tokens.iter().enumerate().any(|(at, token)| {
        let after_dot = at > 0 && tokens[at - 1] == Token::Punct(".");
        match token {
            Token::Word(object @ ("Date" | "Math")) if !after_dot => {
                let property = if *object == "Date" { "now" } else { "random" };
                tokens.get(at + 1) == Some(&Token::Punct(".")) && tokens.get(at + 2) == Some(&Token::Word(property))
            }
            Token::Word("new") => {
                tokens.get(at + 1) == Some(&Token::Word("Date"))
                    && tokens.get(at + 2) != Some(&Token::Punct("."))
                    && (tokens.get(at + 2) != Some(&Token::Punct("("))
                        || tokens.get(at + 3) == Some(&Token::Punct(")")))
            }
            _ => false,
        }
    })
}

#[cfg(test)]
mod clock_tests {
    use super::reads_clock;

    #[test]
    fn finds_clock_reads_outside_strings_and_comments() {
        for source in ["const t = Date.now()", "Math.random()", "new Date()", "new Date", "x = Date?.now", "`${Date.now()}`"] {
            assert!(reads_clock(source), "{source}");
        }
        for source in ["'Date.now()'", "// Date.now()", "/* Math.random */", "new Date(1)", "a.Date.now()", "Date['now']()", "`Date.now()`", "/Date.now/.test(x)", "new Date.UTC(1)"] {
            assert!(!reads_clock(source), "{source}");
        }
    }
}
