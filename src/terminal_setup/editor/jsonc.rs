use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;

const MAX_DEPTH: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tok {
    OpenBrace,
    CloseBrace,
    OpenBracket,
    CloseBracket,
    Comma,
    Colon,
    Null,
    True,
    False,
    Str,
    Num,
    LineComment,
    BlockComment,
    LineBreak,
    Trivia,
    Unknown,
    Eof,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanError {
    None,
    EndOfComment,
    EndOfString,
    EndOfNumber,
    InvalidUnicode,
    InvalidEscape,
    InvalidCharacter,
}

fn is_ws(c: u8) -> bool {
    c == b' ' || c == b'\t'
}

fn is_lb(c: u8) -> bool {
    c == b'\n' || c == b'\r'
}

fn is_unknown_content(c: u8) -> bool {
    !(is_ws(c) || is_lb(c) || matches!(c, b'}' | b']' | b'{' | b'[' | b'"' | b':' | b',' | b'/'))
}

struct Scanner<'a> {
    text: &'a [u8],
    pos: usize,
    token: Tok,
    token_offset: usize,
    error: ScanError,
    value: Vec<u8>,
    high: Option<u16>,
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str) -> Self {
        Scanner {
            text: text.as_bytes(),
            pos: 0,
            token: Tok::Eof,
            token_offset: 0,
            error: ScanError::None,
            value: Vec::new(),
            high: None,
        }
    }

    fn at(&self, index: usize) -> Option<u8> {
        self.text.get(index).copied()
    }

    fn token_len(&self) -> usize {
        self.pos - self.token_offset
    }

    fn value_string(&self) -> String {
        String::from_utf8_lossy(&self.value).into_owned()
    }

    fn scan(&mut self) -> Tok {
        let token = self.scan_token();
        self.token = token;
        token
    }

    fn scan_token(&mut self) -> Tok {
        self.value.clear();
        self.high = None;
        self.error = ScanError::None;
        self.token_offset = self.pos;
        let len = self.text.len();
        if self.pos >= len {
            self.token_offset = len;
            return Tok::Eof;
        }
        let c = self.text[self.pos];
        if is_ws(c) {
            while self.pos < len && is_ws(self.text[self.pos]) {
                self.pos += 1;
            }
            return Tok::Trivia;
        }
        if is_lb(c) {
            self.pos += 1;
            if c == b'\r' && self.at(self.pos) == Some(b'\n') {
                self.pos += 1;
            }
            return Tok::LineBreak;
        }
        match c {
            b'{' => {
                self.pos += 1;
                Tok::OpenBrace
            }
            b'}' => {
                self.pos += 1;
                Tok::CloseBrace
            }
            b'[' => {
                self.pos += 1;
                Tok::OpenBracket
            }
            b']' => {
                self.pos += 1;
                Tok::CloseBracket
            }
            b':' => {
                self.pos += 1;
                Tok::Colon
            }
            b',' => {
                self.pos += 1;
                Tok::Comma
            }
            b'"' => {
                self.pos += 1;
                self.scan_string();
                Tok::Str
            }
            b'/' => {
                if self.at(self.pos + 1) == Some(b'/') {
                    self.pos += 2;
                    while self.pos < len && !is_lb(self.text[self.pos]) {
                        self.pos += 1;
                    }
                    Tok::LineComment
                } else if self.at(self.pos + 1) == Some(b'*') {
                    self.pos += 2;
                    let safe = len - 1;
                    let mut closed = false;
                    while self.pos < safe {
                        let ch = self.text[self.pos];
                        if ch == b'*' && self.text[self.pos + 1] == b'/' {
                            self.pos += 2;
                            closed = true;
                            break;
                        }
                        self.pos += 1;
                        if ch == b'\r' && self.at(self.pos) == Some(b'\n') {
                            self.pos += 1;
                        }
                    }
                    if !closed {
                        self.pos = (self.pos + 1).min(len);
                        self.error = ScanError::EndOfComment;
                    }
                    Tok::BlockComment
                } else {
                    self.pos += 1;
                    Tok::Unknown
                }
            }
            b'-' => {
                self.pos += 1;
                if self.pos == len || !self.text[self.pos].is_ascii_digit() {
                    return Tok::Unknown;
                }
                self.scan_number();
                Tok::Num
            }
            b'0'..=b'9' => {
                self.scan_number();
                Tok::Num
            }
            _ => {
                while self.pos < len && is_unknown_content(self.text[self.pos]) {
                    self.pos += 1;
                }
                if self.token_offset != self.pos {
                    match &self.text[self.token_offset..self.pos] {
                        b"true" => Tok::True,
                        b"false" => Tok::False,
                        b"null" => Tok::Null,
                        _ => Tok::Unknown,
                    }
                } else {
                    self.pos += 1;
                    Tok::Unknown
                }
            }
        }
    }

    fn digits(&mut self) {
        while self.pos < self.text.len() && self.text[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
    }

    fn scan_number(&mut self) {
        let len = self.text.len();
        if self.text[self.pos] == b'0' {
            self.pos += 1;
        } else {
            self.pos += 1;
            self.digits();
        }
        if self.pos < len && self.text[self.pos] == b'.' {
            self.pos += 1;
            if self.pos < len && self.text[self.pos].is_ascii_digit() {
                self.pos += 1;
                self.digits();
            } else {
                self.error = ScanError::EndOfNumber;
                self.value = self.text[self.token_offset..self.pos].to_vec();
                return;
            }
        }
        let mut end = self.pos;
        if self.pos < len && matches!(self.text[self.pos], b'E' | b'e') {
            self.pos += 1;
            if matches!(self.at(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.pos < len && self.text[self.pos].is_ascii_digit() {
                self.pos += 1;
                self.digits();
                end = self.pos;
            } else {
                self.error = ScanError::EndOfNumber;
            }
        }
        self.value = self.text[self.token_offset..end].to_vec();
    }

    fn flush_high(&mut self) {
        if self.high.take().is_some() {
            self.push_char('\u{FFFD}');
        }
    }

    fn push_raw(&mut self, start: usize, end: usize) {
        if start < end {
            self.flush_high();
            let text = self.text;
            self.value.extend_from_slice(&text[start..end]);
        }
    }

    fn push_char(&mut self, ch: char) {
        let mut buffer = [0u8; 4];
        self.value.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
    }

    fn push_unit(&mut self, unit: u16) {
        match unit {
            0xD800..=0xDBFF => {
                self.flush_high();
                self.high = Some(unit);
            }
            0xDC00..=0xDFFF => match self.high.take() {
                Some(high) => {
                    let code = 0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(unit) - 0xDC00);
                    self.push_char(char::from_u32(code).unwrap_or('\u{FFFD}'));
                }
                None => self.push_char('\u{FFFD}'),
            },
            _ => {
                self.flush_high();
                self.push_char(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}'));
            }
        }
    }

    fn scan_hex4(&mut self) -> Option<u16> {
        let mut value: u16 = 0;
        for _ in 0..4 {
            let digit = match self.at(self.pos) {
                Some(c @ b'0'..=b'9') => c - b'0',
                Some(c @ b'A'..=b'F') => c - b'A' + 10,
                Some(c @ b'a'..=b'f') => c - b'a' + 10,
                _ => return None,
            };
            value = value * 16 + u16::from(digit);
            self.pos += 1;
        }
        Some(value)
    }

    fn scan_string(&mut self) {
        let len = self.text.len();
        let mut start = self.pos;
        loop {
            if self.pos >= len {
                self.push_raw(start, self.pos);
                self.error = ScanError::EndOfString;
                break;
            }
            let ch = self.text[self.pos];
            if ch == b'"' {
                self.push_raw(start, self.pos);
                self.pos += 1;
                break;
            }
            if ch == b'\\' {
                self.push_raw(start, self.pos);
                self.pos += 1;
                if self.pos >= len {
                    self.error = ScanError::EndOfString;
                    break;
                }
                let escape = self.text[self.pos];
                self.pos += 1;
                let simple = match escape {
                    b'"' => Some('"'),
                    b'\\' => Some('\\'),
                    b'/' => Some('/'),
                    b'b' => Some('\u{8}'),
                    b'f' => Some('\u{c}'),
                    b'n' => Some('\n'),
                    b'r' => Some('\r'),
                    b't' => Some('\t'),
                    _ => None,
                };
                match (simple, escape) {
                    (Some(ch), _) => {
                        self.flush_high();
                        self.push_char(ch);
                    }
                    (None, b'u') => match self.scan_hex4() {
                        Some(unit) => self.push_unit(unit),
                        None => self.error = ScanError::InvalidUnicode,
                    },
                    _ => self.error = ScanError::InvalidEscape,
                }
                start = self.pos;
                continue;
            }
            if ch <= 0x1f {
                if is_lb(ch) {
                    self.push_raw(start, self.pos);
                    self.error = ScanError::EndOfString;
                    break;
                }
                self.error = ScanError::InvalidCharacter;
            }
            self.pos += 1;
        }
        self.flush_high();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Object,
    Array,
    Property,
    Literal,
}

struct Node {
    kind: Kind,
    offset: usize,
    length: isize,
    parent: Option<usize>,
    children: Vec<usize>,
    key: Option<String>,
}

enum Slot {
    Literal(Value),
    Container(usize),
}

enum Container {
    Object(IndexMap<String, Slot>),
    Array(Vec<Slot>),
}

struct Builder {
    nodes: Vec<Node>,
    current_node: usize,
    containers: Vec<Container>,
    stack: Vec<usize>,
    current: usize,
    property: Option<String>,
    errors: usize,
}

impl Builder {
    fn new() -> Self {
        Builder {
            nodes: vec![Node {
                kind: Kind::Array,
                offset: 0,
                length: -1,
                parent: None,
                children: Vec::new(),
                key: None,
            }],
            current_node: 0,
            containers: vec![Container::Array(Vec::new())],
            stack: Vec::new(),
            current: 0,
            property: None,
            errors: 0,
        }
    }

    fn push_node(&mut self, kind: Kind, offset: usize, length: isize) -> usize {
        let id = self.nodes.len();
        self.nodes.push(Node {
            kind,
            offset,
            length,
            parent: Some(self.current_node),
            children: Vec::new(),
            key: None,
        });
        self.nodes[self.current_node].children.push(id);
        id
    }

    fn close_property(&mut self, end: usize) {
        let node = &mut self.nodes[self.current_node];
        if node.kind == Kind::Property {
            node.length = end as isize - node.offset as isize;
            self.current_node = node.parent.unwrap_or(0);
        }
    }

    fn assign(&mut self, slot: Slot) {
        match &mut self.containers[self.current] {
            Container::Array(items) => items.push(slot),
            Container::Object(map) => {
                if let Some(name) = &self.property {
                    map.insert(name.clone(), slot);
                }
            }
        }
    }

    fn open(&mut self, container: Container) {
        let id = self.containers.len();
        self.containers.push(container);
        self.assign(Slot::Container(id));
        self.stack.push(self.current);
        self.current = id;
        self.property = None;
    }

    fn object_begin(&mut self, offset: usize) {
        self.current_node = self.push_node(Kind::Object, offset, -1);
        self.open(Container::Object(IndexMap::new()));
    }

    fn object_property(&mut self, name: String, offset: usize, length: usize) {
        let property = self.push_node(Kind::Property, offset, -1);
        self.current_node = property;
        let key = self.push_node(Kind::Literal, offset, length as isize);
        self.nodes[key].key = Some(name.clone());
        self.property = Some(name);
    }

    fn container_end(&mut self, offset: usize, length: usize, object: bool) {
        let end = offset + length;
        if object {
            self.close_property(end);
        }
        let node = &mut self.nodes[self.current_node];
        node.length = end as isize - node.offset as isize;
        self.current_node = node.parent.unwrap_or(0);
        self.close_property(end);
        self.current = self.stack.pop().unwrap_or(0);
    }

    fn array_begin(&mut self, offset: usize) {
        self.current_node = self.push_node(Kind::Array, offset, -1);
        self.open(Container::Array(Vec::new()));
    }

    fn literal(&mut self, value: Value, offset: usize, length: usize) {
        self.push_node(Kind::Literal, offset, length as isize);
        self.close_property(offset + length);
        self.assign(Slot::Literal(value));
    }

    fn comma(&mut self, offset: usize) {
        self.close_property(offset);
    }

    fn materialize(&self, slot: &Slot) -> Value {
        match slot {
            Slot::Literal(value) => value.clone(),
            Slot::Container(id) => match &self.containers[*id] {
                Container::Object(map) => Value::Object(
                    map.iter()
                        .map(|(key, slot)| (key.clone(), self.materialize(slot)))
                        .collect(),
                ),
                Container::Array(items) => {
                    Value::Array(items.iter().map(|slot| self.materialize(slot)).collect())
                }
            },
        }
    }
}

struct Parser<'a> {
    scanner: Scanner<'a>,
    builder: Builder,
    trailing_comma: bool,
    only_trivia: bool,
}

impl Parser<'_> {
    fn next(&mut self) -> Tok {
        loop {
            let token = self.scanner.scan();
            if self.scanner.error != ScanError::None {
                self.builder.errors += 1;
            }
            match token {
                Tok::LineComment | Tok::BlockComment | Tok::Trivia | Tok::LineBreak => {}
                Tok::Unknown => {
                    self.only_trivia = false;
                    self.builder.errors += 1;
                }
                Tok::Eof => return token,
                _ => {
                    self.only_trivia = false;
                    return token;
                }
            }
        }
    }

    fn fail(&mut self, skip_after: &[Tok], skip_until: &[Tok]) {
        self.builder.errors += 1;
        if skip_after.is_empty() && skip_until.is_empty() {
            return;
        }
        let mut token = self.scanner.token;
        while token != Tok::Eof {
            if skip_after.contains(&token) {
                self.next();
                break;
            }
            if skip_until.contains(&token) {
                break;
            }
            token = self.next();
        }
    }

    fn property(&mut self) -> bool {
        if self.scanner.token != Tok::Str {
            self.fail(&[], &[Tok::CloseBrace, Tok::Comma]);
            return false;
        }
        let name = self.scanner.value_string();
        let (offset, length) = (self.scanner.token_offset, self.scanner.token_len());
        self.builder.object_property(name, offset, length);
        self.next();
        if self.scanner.token == Tok::Colon {
            self.next();
            if !self.value() {
                self.fail(&[], &[Tok::CloseBrace, Tok::Comma]);
            }
        } else {
            self.fail(&[], &[Tok::CloseBrace, Tok::Comma]);
        }
        true
    }

    fn object(&mut self) -> bool {
        self.builder.object_begin(self.scanner.token_offset);
        self.next();
        let mut need_comma = false;
        while self.scanner.token != Tok::CloseBrace && self.scanner.token != Tok::Eof {
            if self.scanner.token == Tok::Comma {
                if !need_comma {
                    self.fail(&[], &[]);
                }
                self.builder.comma(self.scanner.token_offset);
                self.next();
                if self.scanner.token == Tok::CloseBrace && self.trailing_comma {
                    break;
                }
            } else if need_comma {
                self.fail(&[], &[]);
            }
            if !self.property() {
                self.fail(&[], &[Tok::CloseBrace, Tok::Comma]);
            }
            need_comma = true;
        }
        let (offset, length) = (self.scanner.token_offset, self.scanner.token_len());
        self.builder.container_end(offset, length, true);
        if self.scanner.token != Tok::CloseBrace {
            self.fail(&[Tok::CloseBrace], &[]);
        } else {
            self.next();
        }
        true
    }

    fn array(&mut self) -> bool {
        self.builder.array_begin(self.scanner.token_offset);
        self.next();
        let mut need_comma = false;
        while self.scanner.token != Tok::CloseBracket && self.scanner.token != Tok::Eof {
            if self.scanner.token == Tok::Comma {
                if !need_comma {
                    self.fail(&[], &[]);
                }
                self.builder.comma(self.scanner.token_offset);
                self.next();
                if self.scanner.token == Tok::CloseBracket && self.trailing_comma {
                    break;
                }
            } else if need_comma {
                self.fail(&[], &[]);
            }
            if !self.value() {
                self.fail(&[], &[Tok::CloseBracket, Tok::Comma]);
            }
            need_comma = true;
        }
        let (offset, length) = (self.scanner.token_offset, self.scanner.token_len());
        self.builder.container_end(offset, length, false);
        if self.scanner.token != Tok::CloseBracket {
            self.fail(&[Tok::CloseBracket], &[]);
        } else {
            self.next();
        }
        true
    }

    fn literal(&mut self) -> bool {
        let value = match self.scanner.token {
            Tok::Num => {
                let parsed = std::str::from_utf8(&self.scanner.value)
                    .ok()
                    .and_then(|text| text.parse::<f64>().ok());
                match parsed {
                    Some(number) => serde_json::Number::from_f64(number).map_or(Value::Null, Value::Number),
                    None => {
                        self.builder.errors += 1;
                        Value::from(0)
                    }
                }
            }
            Tok::Null => Value::Null,
            Tok::True => Value::Bool(true),
            Tok::False => Value::Bool(false),
            _ => return false,
        };
        let (offset, length) = (self.scanner.token_offset, self.scanner.token_len());
        self.builder.literal(value, offset, length);
        self.next();
        true
    }

    fn value(&mut self) -> bool {
        match self.scanner.token {
            Tok::OpenBracket => self.array(),
            Tok::OpenBrace => self.object(),
            Tok::Str => {
                let value = Value::String(self.scanner.value_string());
                let (offset, length) = (self.scanner.token_offset, self.scanner.token_len());
                self.builder.literal(value, offset, length);
                self.next();
                true
            }
            _ => self.literal(),
        }
    }
}

pub(super) struct Parsed {
    builder: Builder,
    pub(super) errors: usize,
    pub(super) only_trivia: bool,
}

impl Parsed {
    pub(super) fn value(&self) -> Option<Value> {
        match &self.builder.containers[0] {
            Container::Array(items) => items.first().map(|slot| self.builder.materialize(slot)),
            Container::Object(_) => None,
        }
    }

    fn root(&self) -> Option<usize> {
        self.builder.nodes[0].children.first().copied()
    }

    fn node(&self, id: usize) -> &Node {
        &self.builder.nodes[id]
    }

    fn find(&self, start: Option<usize>, path: &[Seg]) -> Option<usize> {
        let mut id = start?;
        for segment in path {
            let node = self.node(id);
            match segment {
                Seg::Key(key) => {
                    if node.kind != Kind::Object {
                        return None;
                    }
                    id = node.children.iter().find_map(|&property| {
                        let property = self.node(property);
                        (property.kind == Kind::Property
                            && property.children.len() == 2
                            && self.node(property.children[0]).key.as_deref() == Some(key.as_str()))
                        .then(|| property.children[1])
                    })?;
                }
                Seg::Index(index) => {
                    if node.kind != Kind::Array || *index >= node.children.len() {
                        return None;
                    }
                    id = node.children[*index];
                }
            }
        }
        Some(id)
    }

    fn end(&self, id: usize) -> Result<usize, String> {
        let node = self.node(id);
        usize::try_from(node.offset as isize + node.length).map_err(|_| "Malformed AST".to_string())
    }
}

fn too_deep(text: &str) -> bool {
    let mut scanner = Scanner::new(text);
    let mut depth = 0usize;
    loop {
        match scanner.scan() {
            Tok::OpenBrace | Tok::OpenBracket => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return true;
                }
            }
            Tok::CloseBrace | Tok::CloseBracket => depth = depth.saturating_sub(1),
            Tok::Eof => return false,
            _ => {}
        }
    }
}

pub(super) fn parse(text: &str, trailing_comma: bool) -> Parsed {
    if too_deep(text) {
        return Parsed { builder: Builder::new(), errors: 1, only_trivia: false };
    }
    let mut parser = Parser {
        scanner: Scanner::new(text),
        builder: Builder::new(),
        trailing_comma,
        only_trivia: true,
    };
    parser.next();
    if parser.scanner.token == Tok::Eof {
        parser.fail(&[], &[]);
    } else if !parser.value() {
        parser.fail(&[], &[]);
    } else if parser.scanner.token != Tok::Eof {
        parser.fail(&[], &[]);
    }
    let errors = parser.builder.errors;
    Parsed { builder: parser.builder, errors, only_trivia: parser.only_trivia }
}

#[derive(Clone, Debug)]
pub(super) enum Seg {
    Key(String),
    Index(usize),
}

struct Edit {
    offset: usize,
    length: usize,
    content: String,
}

fn apply(text: &[u8], edit: &Edit) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + edit.content.len());
    out.extend_from_slice(&text[..edit.offset]);
    out.extend_from_slice(edit.content.as_bytes());
    out.extend_from_slice(&text[edit.offset + edit.length..]);
    out
}

fn compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

pub(super) fn pretty(value: &Value, indent: usize) -> String {
    let unit = " ".repeat(indent);
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(unit.as_bytes());
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    if value.serialize(&mut serializer).is_err() {
        return String::new();
    }
    String::from_utf8(out).unwrap_or_default()
}

pub(super) fn modify(
    text: &str,
    path: &[Seg],
    value: Value,
    tab_size: usize,
    array_insertion: bool,
) -> Result<String, String> {
    let parsed = parse(text, false);
    let root = parsed.root();
    let mut rest = path.to_vec();
    let mut value = value;
    let mut parent = None;
    let mut last = None;
    while let Some(segment) = rest.pop() {
        parent = parsed.find(root, &rest);
        let found = parent.is_some();
        last = Some(segment.clone());
        if found {
            break;
        }
        value = match segment {
            Seg::Key(key) => {
                let mut map = serde_json::Map::new();
                map.insert(key, value);
                Value::Object(map)
            }
            Seg::Index(_) => Value::Array(vec![value]),
        };
    }
    let content = compact(&value);
    let edit = match (parent, last) {
        (None, _) | (_, None) => match root {
            Some(root) => {
                let node = parsed.node(root);
                Edit { offset: node.offset, length: parsed.end(root)? - node.offset, content }
            }
            None => Edit { offset: 0, length: 0, content },
        },
        (Some(parent_id), Some(Seg::Key(key))) if parsed.node(parent_id).kind == Kind::Object => {
            let parent_node = parsed.node(parent_id);
            match parsed.find(Some(parent_id), &[Seg::Key(key.clone())]) {
                Some(existing) => {
                    let offset = parsed.node(existing).offset;
                    Edit { offset, length: parsed.end(existing)? - offset, content }
                }
                None => {
                    let property = format!("{}: {}", compact(&Value::String(key)), content);
                    match parent_node.children.last() {
                        Some(&previous) => Edit { offset: parsed.end(previous)?, length: 0, content: format!(",{property}") },
                        None => Edit { offset: parent_node.offset + 1, length: 0, content: property },
                    }
                }
            }
        }
        (Some(parent_id), Some(Seg::Index(index))) if parsed.node(parent_id).kind == Kind::Array => {
            let parent_node = parsed.node(parent_id);
            let children = &parent_node.children;
            if !array_insertion && children.len() > index {
                let child = children[index];
                let offset = parsed.node(child).offset;
                Edit { offset, length: parsed.end(child)? - offset, content }
            } else if children.is_empty() || index == 0 {
                let content = if children.is_empty() { content } else { format!("{content},") };
                Edit { offset: parent_node.offset + 1, length: 0, content }
            } else {
                let previous = children[index.min(children.len()) - 1];
                Edit { offset: parsed.end(previous)?, length: 0, content: format!(",{content}") }
            }
        }
        (Some(parent_id), Some(segment)) => {
            let kind = match parsed.node(parent_id).kind {
                Kind::Object => "object",
                Kind::Array => "array",
                Kind::Property => "property",
                Kind::Literal => "value",
            };
            let what = if matches!(segment, Seg::Index(_)) { "property" } else { "index" };
            return Err(format!("Can not add {what} to parent of type {kind}"));
        }
    };
    with_formatting(text, edit, tab_size)
}

fn is_eol(text: &[u8], index: usize) -> bool {
    matches!(text.get(index), None | Some(b'\r' | b'\n'))
}

fn with_formatting(text: &str, edit: Edit, tab_size: usize) -> Result<String, String> {
    let applied = apply(text.as_bytes(), &edit);
    let mut begin = edit.offset;
    let mut end = edit.offset + edit.content.len();
    if edit.length == 0 || edit.content.is_empty() {
        while begin > 0 && !is_eol(&applied, begin - 1) {
            begin -= 1;
        }
        while end < applied.len() && !is_eol(&applied, end) {
            end += 1;
        }
    }
    let document = String::from_utf8(applied).map_err(|_| "edit split a character".to_string())?;
    let edits = format(&document, begin, end - begin, tab_size);
    let mut out = document.into_bytes();
    for edit in edits.iter().rev() {
        out = apply(&out, edit);
    }
    String::from_utf8(out).map_err(|_| "format split a character".to_string())
}

fn indent_level(text: &[u8], tab_size: usize) -> usize {
    let mut columns = 0;
    for &c in text {
        match c {
            b' ' => columns += 1,
            b'\t' => columns += tab_size,
            _ => break,
        }
    }
    columns / tab_size
}

fn document_eol(text: &[u8]) -> &'static str {
    for (index, &c) in text.iter().enumerate() {
        if c == b'\r' {
            return if text.get(index + 1) == Some(&b'\n') { "\r\n" } else { "\r" };
        }
        if c == b'\n' {
            return "\n";
        }
    }
    "\n"
}

struct Formatter<'a> {
    document: &'a [u8],
    scanner: Scanner<'a>,
    format_start: usize,
    range_start: usize,
    range_end: usize,
    unit: usize,
    initial: isize,
    level: isize,
    eol: &'static str,
    breaks: usize,
    has_error: bool,
    edits: Vec<Edit>,
}

impl Formatter<'_> {
    fn scan_next(&mut self) -> Tok {
        let mut token = self.scanner.scan();
        self.breaks = 0;
        while token == Tok::Trivia || token == Tok::LineBreak {
            if token == Tok::LineBreak {
                self.breaks = 1;
            }
            token = self.scanner.scan();
        }
        self.has_error = token == Tok::Unknown || self.scanner.error != ScanError::None;
        token
    }

    fn newline_and_indent(&self) -> String {
        let amount = self.unit as isize * (self.initial + self.level);
        if amount <= 0 {
            return self.eol.to_string();
        }
        format!("{}{}", self.eol, " ".repeat(amount as usize))
    }

    fn add(&mut self, text: String, start: usize, end: usize) {
        if !self.has_error
            && start < self.range_end
            && end > self.range_start
            && &self.document[start..end] != text.as_bytes()
        {
            self.edits.push(Edit { offset: start, length: end - start, content: text });
        }
    }

    fn token_start(&self) -> usize {
        self.scanner.token_offset + self.format_start
    }

    fn token_end(&self) -> usize {
        self.scanner.pos + self.format_start
    }
}

fn format(document: &str, offset: usize, length: usize, tab_size: usize) -> Vec<Edit> {
    let bytes = document.as_bytes();
    let range_start = offset;
    let range_end = offset + length;
    let mut format_start = range_start;
    while format_start > 0 && !is_eol(bytes, format_start - 1) {
        format_start -= 1;
    }
    let mut format_end = range_end;
    while format_end < bytes.len() && !is_eol(bytes, format_end) {
        format_end += 1;
    }
    let text = &document[format_start..format_end];
    let mut f = Formatter {
        document: bytes,
        scanner: Scanner::new(text),
        format_start,
        range_start,
        range_end,
        unit: tab_size,
        initial: indent_level(text.as_bytes(), tab_size) as isize,
        level: 0,
        eol: document_eol(bytes),
        breaks: 0,
        has_error: false,
        edits: Vec::new(),
    };

    let mut first = f.scan_next();
    if first != Tok::Eof {
        let indent = " ".repeat(f.unit * f.initial as usize);
        let start = f.token_start();
        f.add(indent, format_start, start);
    }
    while first != Tok::Eof {
        let mut first_end = f.token_end();
        let mut second = f.scan_next();
        let mut replace = String::new();
        let mut needs_break = false;
        while f.breaks == 0 && matches!(second, Tok::LineComment | Tok::BlockComment) {
            let comment_start = f.token_start();
            f.add(" ".to_string(), first_end, comment_start);
            first_end = f.token_end();
            needs_break = second == Tok::LineComment;
            replace = if needs_break { f.newline_and_indent() } else { String::new() };
            second = f.scan_next();
        }
        if second == Tok::CloseBrace {
            if first != Tok::OpenBrace {
                f.level -= 1;
                replace = f.newline_and_indent();
            }
        } else if second == Tok::CloseBracket {
            if first != Tok::OpenBracket {
                f.level -= 1;
                replace = f.newline_and_indent();
            }
        } else {
            match first {
                Tok::OpenBracket | Tok::OpenBrace => {
                    f.level += 1;
                    replace = f.newline_and_indent();
                }
                Tok::Comma | Tok::LineComment => replace = f.newline_and_indent(),
                Tok::BlockComment => {
                    if f.breaks > 0 {
                        replace = f.newline_and_indent();
                    } else if !needs_break {
                        replace = " ".to_string();
                    }
                }
                Tok::Colon => {
                    if !needs_break {
                        replace = " ".to_string();
                    }
                }
                Tok::Str => {
                    if second == Tok::Colon && !needs_break {
                        replace = String::new();
                    }
                }
                Tok::Null | Tok::True | Tok::False | Tok::Num | Tok::CloseBrace | Tok::CloseBracket => {
                    if matches!(second, Tok::LineComment | Tok::BlockComment) && !needs_break {
                        replace = " ".to_string();
                    } else if second != Tok::Comma && second != Tok::Eof {
                        f.has_error = true;
                    }
                }
                Tok::Unknown => f.has_error = true,
                _ => {}
            }
            if f.breaks > 0 && matches!(second, Tok::LineComment | Tok::BlockComment) {
                replace = f.newline_and_indent();
            }
        }
        if second == Tok::Eof {
            replace = String::new();
        }
        let second_start = f.token_start();
        f.add(replace, first_end, second_start);
        first = second;
    }
    f.edits
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn binding() -> Value {
        json!({
            "key": "shift+enter",
            "command": "workbench.action.terminal.sendSequence",
            "args": { "text": "\u{1b}\r" },
            "when": "terminalFocus"
        })
    }

    #[test]
    fn fresh_keybindings_match_the_reference_file() {
        let text = modify("[]", &[Seg::Index(0)], binding(), 4, true).unwrap();
        assert_eq!(
            text,
            "[\n    {\n        \"key\": \"shift+enter\",\n        \"command\": \"workbench.action.terminal.sendSequence\",\n        \"args\": {\n            \"text\": \"\\u001b\\r\"\n        },\n        \"when\": \"terminalFocus\"\n    }\n]"
        );
        assert_eq!(pretty(&Value::Array(vec![binding()]), 4), text);
    }

    #[test]
    fn settings_insertions_match_the_reference_file() {
        let first = modify(
            "{}",
            &[Seg::Key("terminal.integrated.mouseWheelScrollSensitivity".into())],
            json!(3),
            4,
            false,
        )
        .unwrap();
        let second = modify(
            &first,
            &[Seg::Key("terminal.integrated.gpuAcceleration".into())],
            json!("off"),
            4,
            false,
        )
        .unwrap();
        assert_eq!(
            second,
            "{\n    \"terminal.integrated.mouseWheelScrollSensitivity\": 3,\n    \"terminal.integrated.gpuAcceleration\": \"off\"\n}"
        );
    }

    #[test]
    fn insertion_keeps_comments_and_other_lines() {
        let original = "// Place your key bindings in this file to override the defaults\n[\n    // mine\n    { \"key\": \"ctrl+k\", \"command\": \"x\" }, // trailing\n]\n";
        let parsed = parse(original, true);
        assert_eq!(parsed.errors, 0);
        let text = modify(original, &[Seg::Index(1)], binding(), 4, true).unwrap();
        assert!(text.starts_with("// Place your key bindings in this file to override the defaults\n[\n    // mine\n"));
        assert!(text.ends_with("\n]\n"));
        let reparsed = parse(&text, true);
        assert_eq!(reparsed.errors, 0);
        let items = reparsed.value().unwrap();
        assert_eq!(items.as_array().unwrap().len(), 2);
        assert_eq!(items[1], binding());
        assert_eq!(items[0]["key"], json!("ctrl+k"));
    }

    #[test]
    fn replacing_a_value_touches_only_that_value() {
        let original = "{\n  // keep\n  \"terminal.integrated.gpuAcceleration\": \"auto\",   \"other\": [1,2]\n}";
        let text = modify(original, &[Seg::Key("terminal.integrated.gpuAcceleration".into())], json!("off"), 4, false).unwrap();
        assert_eq!(text, original.replace("\"auto\"", "\"off\""));
    }

    #[test]
    fn property_insertion_into_a_nested_object() {
        let original = "[\n  {\n    \"context\": \"Terminal\",\n    \"bindings\": {\n      \"ctrl-k\": \"terminal::Clear\"\n    }\n  }\n]\n";
        let text = modify(
            original,
            &[Seg::Index(0), Seg::Key("bindings".into()), Seg::Key("shift-enter".into())],
            json!(["terminal::SendText", "\u{1b}\r"]),
            2,
            false,
        )
        .unwrap();
        assert_eq!(
            text,
            "[\n  {\n    \"context\": \"Terminal\",\n    \"bindings\": {\n      \"ctrl-k\": \"terminal::Clear\",\n      \"shift-enter\": [\n        \"terminal::SendText\",\n        \"\\u001b\\r\"\n      ]\n    }\n  }\n]\n"
        );
    }

    #[test]
    fn errors_and_trailing_commas_are_counted() {
        assert_eq!(parse("[1,]", true).errors, 0);
        assert!(parse("[1,]", false).errors > 0);
        assert!(parse("[1 2]", true).errors > 0);
        let comments = parse("// nothing\n/* here */\n", true);
        assert!(comments.errors > 0 && comments.only_trivia);
        assert!(!parse("x", true).only_trivia);
    }

    #[test]
    fn duplicate_keys_take_the_last_value() {
        let value = parse("{\"a\": 1, \"a\": \"two\"}", false).value().unwrap();
        assert_eq!(value["a"], json!("two"));
    }
}
