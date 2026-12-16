use std::collections::HashMap;

use indexmap::IndexMap;

use super::js::Js;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Fail {
    Token,
    Eof,
    Alias,
    Tab,
    MultilineKey,
    Character,
}

impl Fail {
    fn message(self) -> &'static str {
        match self {
            Fail::Token => "Unexpected token",
            Fail::Eof => "Unexpected EOF",
            Fail::Alias => "Unresolved alias",
            Fail::Tab => "Tab characters cannot be used as indentation",
            Fail::MultilineKey => "Multiline implicit key",
            Fail::Character => "Unexpected character",
        }
    }
}

type R<T> = Result<T, Fail>;

pub fn parse(text: &str) -> Result<Js, String> {
    let mut parser = Parser { chars: text.chars().collect(), pos: 0, anchors: HashMap::new() };
    if parser.peek(0) == Some('\u{feff}') {
        parser.pos += 1;
    }
    parser.stream().map_err(|fail| format!("YAML Parse error: {}", fail.message()))
}

#[derive(Clone, Copy, PartialEq)]
enum Inline {
    Fresh,
    Value,
    Item,
    Document,
}

#[derive(Default)]
struct Props {
    anchor: Option<String>,
    tag: Option<String>,
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    anchors: HashMap<String, Js>,
}

fn is_ws(c: Option<char>) -> bool {
    matches!(c, None | Some(' ' | '\t' | '\n' | '\r'))
}

fn is_flow_indicator(c: char) -> bool {
    matches!(c, ',' | '[' | ']' | '{' | '}')
}

impl Parser {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.pos + ahead).copied()
    }

    fn eof(&self) -> bool {
        self.pos >= self.chars.len()
    }

    fn column(&self) -> i64 {
        let mut start = self.pos;
        while start > 0 && self.chars[start - 1] != '\n' {
            start -= 1;
        }
        (self.pos - start) as i64
    }

    fn at_eol(&self) -> bool {
        matches!(self.peek(0), None | Some('\n') | Some('\r'))
    }

    fn skip_spaces(&mut self) {
        while matches!(self.peek(0), Some(' ' | '\t')) {
            self.pos += 1;
        }
    }

    fn skip_to_eol(&mut self) -> R<()> {
        let before = self.pos;
        self.skip_spaces();
        if self.peek(0) == Some('#') && (self.pos > before || self.column() == 0) {
            while !self.at_eol() {
                self.pos += 1;
            }
        }
        if self.at_eol() { Ok(()) } else { Err(Fail::Token) }
    }

    fn skip_line_break(&mut self) {
        if self.peek(0) == Some('\r') {
            self.pos += 1;
        }
        if self.peek(0) == Some('\n') {
            self.pos += 1;
        }
    }

    fn at_marker(&self) -> bool {
        self.column() == 0
            && ((self.peek(0) == Some('-') && self.peek(1) == Some('-') && self.peek(2) == Some('-'))
                || (self.peek(0) == Some('.') && self.peek(1) == Some('.') && self.peek(2) == Some('.')))
            && is_ws(self.peek(3))
    }

    fn next_content(&mut self) -> R<Option<i64>> {
        loop {
            if !self.at_eol() && self.column() != 0 {
                let at = self.pos;
                self.skip_spaces();
                if self.peek(0) == Some('#') || self.at_eol() {
                    while !self.at_eol() {
                        self.pos += 1;
                    }
                } else {
                    self.pos = at;
                    return Ok(Some(self.column()));
                }
            }
            if self.eof() {
                return Ok(None);
            }
            if self.at_eol() {
                self.skip_line_break();
                continue;
            }
            let start = self.pos;
            while self.peek(0) == Some(' ') {
                self.pos += 1;
            }
            let indent = (self.pos - start) as i64;
            if self.peek(0) == Some('\t') {
                let at = self.pos;
                self.skip_spaces();
                if self.at_eol() || self.peek(0) == Some('#') {
                    while !self.at_eol() {
                        self.pos += 1;
                    }
                    continue;
                }
                self.pos = at;
                return Err(Fail::Tab);
            }
            if self.at_eol() {
                continue;
            }
            if self.peek(0) == Some('#') {
                while !self.at_eol() {
                    self.pos += 1;
                }
                continue;
            }
            if indent == 0 && self.at_marker() {
                return Ok(None);
            }
            return Ok(Some(indent));
        }
    }

    fn stream(&mut self) -> R<Js> {
        let mut documents = Vec::new();
        loop {
            match self.next_content()? {
                Some(0) if self.peek(0) == Some('%') => {
                    while !self.at_eol() {
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
        loop {
            let inline = if self.at_marker() && self.peek(0) == Some('-') {
                self.pos += 3;
                Inline::Document
            } else {
                Inline::Fresh
            };
            let node = self.block_node(-1, inline)?;
            documents.push(node);
            if self.next_content()?.is_some() {
                return Err(Fail::Token);
            }
            if self.eof() {
                break;
            }
            if self.peek(0) == Some('.') {
                self.pos += 3;
                self.skip_to_eol()?;
                loop {
                    match self.next_content()? {
                        Some(0) if self.peek(0) == Some('%') => {
                            while !self.at_eol() {
                                self.pos += 1;
                            }
                        }
                        Some(_) => return Err(Fail::Token),
                        None => break,
                    }
                }
                if self.eof() {
                    break;
                }
            }
        }
        Ok(if documents.len() == 1 { documents.pop().unwrap_or(Js::Null) } else { Js::Arr(documents) })
    }

    fn props(&mut self) -> R<Props> {
        let mut props = Props::default();
        loop {
            match self.peek(0) {
                Some('&') if props.anchor.is_none() => {
                    self.pos += 1;
                    props.anchor = Some(self.name()?);
                }
                Some('!') if props.tag.is_none() => {
                    let start = self.pos;
                    while !is_ws(self.peek(0)) && !self.peek(0).is_some_and(is_flow_indicator) {
                        self.pos += 1;
                    }
                    props.tag = Some(self.chars[start..self.pos].iter().collect());
                }
                _ => return Ok(props),
            }
            self.skip_spaces();
        }
    }

    fn name(&mut self) -> R<String> {
        let start = self.pos;
        while !is_ws(self.peek(0)) && !self.peek(0).is_some_and(is_flow_indicator) {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(Fail::Token);
        }
        Ok(self.chars[start..self.pos].iter().collect())
    }

    fn remember(&mut self, props: &Props, value: Js) -> Js {
        if let Some(anchor) = &props.anchor {
            self.anchors.insert(anchor.clone(), value.clone());
        }
        value
    }

    fn block_node(&mut self, parent: i64, inline: Inline) -> R<Js> {
        // A mapping value may hold a sequence at the key's own indentation.
        let compact = inline == Inline::Value;
        if inline == Inline::Fresh {
            return self.fresh_node(parent, compact);
        }
        self.skip_spaces();
        if self.at_eol() || self.peek(0) == Some('#') {
            return self.fresh_node(parent, compact);
        }
        // A mapping whose first key carries properties starts at them.
        let column = self.column();
        let props = self.props()?;
        if self.at_eol() || self.peek(0) == Some('#') {
            // Properties alone on their line describe the node below.
            let below = self.fresh_node(parent, compact)?;
            return Ok(self.remember(&props, apply_tag(&props, below)));
        }
        self.content(parent, inline, props, column)
    }

    fn fresh_node(&mut self, parent: i64, compact: bool) -> R<Js> {
        let Some(indent) = self.next_content()? else {
            return Ok(Js::Null);
        };
        let sequence_here = self.peek(0) == Some('-') && is_ws(self.peek(1));
        if indent < parent || (indent == parent && !(compact && sequence_here)) {
            return Ok(Js::Null);
        }
        let column = self.column();
        let props = self.props()?;
        if self.at_eol() || self.peek(0) == Some('#') {
            let below = self.fresh_node(parent, compact)?;
            return Ok(self.remember(&props, apply_tag(&props, below)));
        }
        self.content(parent, Inline::Fresh, props, column)
    }

    fn content(&mut self, parent: i64, inline: Inline, props: Props, column: i64) -> R<Js> {
        let keys_allowed = matches!(inline, Inline::Fresh | Inline::Item);
        let c = self.peek(0);
        if c == Some('-') && is_ws(self.peek(1)) {
            if !keys_allowed {
                return Err(Fail::Token);
            }
            let value = self.block_sequence(column)?;
            return Ok(self.remember(&props, value));
        }
        if c == Some('?') && is_ws(self.peek(1)) {
            if !keys_allowed {
                return Err(Fail::Token);
            }
            let value = self.block_mapping(column, None)?;
            return Ok(self.remember(&props, value));
        }
        if matches!(c, Some('|' | '>')) {
            let value = Js::Str(self.block_scalar(parent)?);
            return Ok(self.remember(&props, value));
        }
        let start_line = self.line_of(self.pos);
        let (node, plain_text) = match c {
            Some(':') if is_ws(self.peek(1)) => (Js::Null, None),
            Some('*') => {
                self.pos += 1;
                let name = self.name()?;
                (self.anchors.get(&name).cloned().ok_or(Fail::Alias)?, None)
            }
            Some('[' | '{') => (self.flow_node(parent)?, None),
            Some('"') => (Js::Str(self.double_quoted(parent)?), None),
            Some('\'') => (Js::Str(self.single_quoted(parent)?), None),
            Some(']' | '}' | '@' | '`' | '%') => {
                return Err(Fail::Token);
            }
            _ => {
                let (text, _) = self.plain_line(false);
                (Js::Null, Some(text))
            }
        };
        let after = self.pos;
        self.skip_spaces();
        let is_key = self.peek(0) == Some(':') && is_ws(self.peek(1));
        if is_key {
            if !keys_allowed {
                return Err(Fail::Token);
            }
            if self.line_of(self.pos) != start_line {
                return Err(Fail::MultilineKey);
            }
            let key = match plain_text {
                Some(text) => resolve(&text, props.tag.as_deref()),
                None => apply_tag(&props, node),
            };
            let key = self.remember(&props, key);
            let map = self.block_mapping(column, Some(key))?;
            return Ok(map);
        }
        self.pos = after;
        let value = match plain_text {
            Some(first) => {
                let text = self.plain_continuation(first, parent, keys_allowed)?;
                resolve(&text, props.tag.as_deref())
            }
            None => {
                self.skip_to_eol()?;
                apply_tag(&props, node)
            }
        };
        Ok(self.remember(&props, value))
    }

    fn line_of(&self, pos: usize) -> usize {
        self.chars[..pos.min(self.chars.len())].iter().filter(|c| **c == '\n').count()
    }

    fn block_sequence(&mut self, column: i64) -> R<Js> {
        let mut items = Vec::new();
        loop {
            self.pos += 1;
            let item = self.block_node(column, Inline::Item)?;
            items.push(item);
            match self.next_content()? {
                Some(indent) if indent == column && self.peek(0) == Some('-') && is_ws(self.peek(1)) => continue,
                Some(indent) if indent > column => return Err(Fail::Token),
                _ => return Ok(Js::Arr(items)),
            }
        }
    }

    fn block_mapping(&mut self, column: i64, first_key: Option<Js>) -> R<Js> {
        let mut map: IndexMap<String, Js> = IndexMap::new();
        let mut pending = first_key;
        loop {
            let key = match pending.take() {
                Some(key) => {
                    self.pos += 1;
                    key
                }
                None => {
                    if self.peek(0) == Some('?') && is_ws(self.peek(1)) {
                        self.pos += 1;
                        let key = self.block_node(column, Inline::Item)?;
                        match self.next_content()? {
                            Some(indent) if indent == column && self.peek(0) == Some(':') && is_ws(self.peek(1)) => {
                                self.pos += 1;
                            }
                            _ => {
                                insert(&mut map, key, Js::Null);
                                if self.mapping_continues(column)? {
                                    continue;
                                }
                                return Ok(Js::Obj(map));
                            }
                        }
                        key
                    } else {
                        let props = self.props()?;
                        let start_line = self.line_of(self.pos);
                        let key = match self.peek(0) {
                            Some(':') if is_ws(self.peek(1)) => Js::Null,
                            Some('*') => {
                                self.pos += 1;
                                let name = self.name()?;
                                self.anchors.get(&name).cloned().ok_or(Fail::Alias)?
                            }
                            Some('[' | '{') => self.flow_node(column)?,
                            Some('"') => Js::Str(self.double_quoted(column)?),
                            Some('\'') => Js::Str(self.single_quoted(column)?),
                            Some('-') if is_ws(self.peek(1)) => return Err(Fail::Token),
                            Some(']' | '}' | '@' | '`' | '%' | '|' | '>') => return Err(Fail::Token),
                            _ => {
                                let (text, _) = self.plain_line(false);
                                resolve(&text, props.tag.as_deref())
                            }
                        };
                        self.skip_spaces();
                        if !(self.peek(0) == Some(':') && is_ws(self.peek(1))) {
                            return Err(if self.at_eol() || self.peek(0) == Some('#') {
                                // A plain line with no `:` (a scalar where a key belongs).
                                if self.line_of(self.pos) == start_line { Fail::Token } else { Fail::MultilineKey }
                            } else {
                                Fail::Token
                            });
                        }
                        if self.line_of(self.pos) != start_line {
                            return Err(Fail::MultilineKey);
                        }
                        self.pos += 1;
                        self.remember(&props, key)
                    }
                }
            };
            let value = self.block_node(column, Inline::Value)?;
            insert(&mut map, key, value);
            if !self.mapping_continues(column)? {
                return Ok(Js::Obj(map));
            }
        }
    }

    fn mapping_continues(&mut self, column: i64) -> R<bool> {
        match self.next_content()? {
            Some(indent) if indent == column => {
                if self.peek(0) == Some('-') && is_ws(self.peek(1)) {
                    return Err(Fail::Token);
                }
                Ok(true)
            }
            Some(indent) if indent > column => Err(Fail::Token),
            _ => Ok(false),
        }
    }

    fn plain_line(&mut self, flow: bool) -> (String, bool) {
        let mut text = String::new();
        let mut comment = false;
        loop {
            let Some(c) = self.peek(0) else { break };
            if c == '\n' || c == '\r' {
                break;
            }
            if c == ':' {
                let next = self.peek(1);
                if is_ws(next) || (flow && next.is_some_and(is_flow_indicator)) {
                    break;
                }
            }
            if flow && is_flow_indicator(c) {
                break;
            }
            if (c == ' ' || c == '\t') && self.peek(1) == Some('#') {
                comment = true;
                break;
            }
            text.push(c);
            self.pos += 1;
        }
        let trimmed = text.trim_end_matches([' ', '\t']).len();
        text.truncate(trimmed);
        (text, comment)
    }

    fn plain_continuation(&mut self, first: String, parent: i64, keys_allowed: bool) -> R<String> {
        let mut text = first;
        self.skip_spaces();
        if self.peek(0) == Some('#') {
            while !self.at_eol() {
                self.pos += 1;
            }
            return Ok(text);
        }
        loop {
            if !self.at_eol() {
                return Err(Fail::Token);
            }
            let save = self.pos;
            let mut blank = 0usize;
            self.skip_line_break();
            let indent = loop {
                if self.eof() {
                    break None;
                }
                let start = self.pos;
                while matches!(self.peek(0), Some(' ' | '\t')) {
                    self.pos += 1;
                }
                if self.at_eol() {
                    if self.eof() {
                        break None;
                    }
                    blank += 1;
                    self.skip_line_break();
                    continue;
                }
                let spaces = self.chars[start..self.pos].iter().take_while(|c| **c == ' ').count() as i64;
                break Some(spaces);
            };
            let ends = match indent {
                None => true,
                Some(indent) => {
                    indent <= parent || self.peek(0) == Some('#') || (indent == 0 && {
                        let here = self.pos;
                        self.pos = here - indent as usize;
                        let marker = self.at_marker();
                        self.pos = here;
                        marker
                    })
                }
            };
            if ends {
                self.pos = save;
                return Ok(text);
            }
            let (line, comment) = self.plain_line(false);
            if self.peek(0) == Some(':') && is_ws(self.peek(1)) {
                return Err(if keys_allowed { Fail::MultilineKey } else { Fail::Token });
            }
            if blank == 0 {
                text.push(' ');
            } else {
                for _ in 0..blank {
                    text.push('\n');
                }
            }
            text.push_str(&line);
            if comment {
                self.skip_to_eol()?;
                return Ok(text);
            }
            self.skip_spaces();
        }
    }

    fn fold_break(&mut self, out: &mut String, parent: i64) -> R<()> {
        while out.ends_with([' ', '\t']) {
            out.pop();
        }
        let mut blank = 0usize;
        loop {
            self.skip_line_break();
            let start = self.pos;
            while matches!(self.peek(0), Some(' ' | '\t')) {
                self.pos += 1;
            }
            if self.eof() {
                return Err(Fail::Eof);
            }
            if self.at_eol() {
                blank += 1;
                continue;
            }
            let spaces = self.chars[start..self.pos].iter().take_while(|c| **c == ' ').count() as i64;
            if parent >= 0 && spaces <= parent {
                return Err(Fail::Character);
            }
            if spaces == 0 && {
                self.pos = start;
                let marker = self.at_marker();
                marker
            } {
                return Err(Fail::Eof);
            }
            break;
        }
        if blank == 0 {
            out.push(' ');
        } else {
            for _ in 0..blank {
                out.push('\n');
            }
        }
        Ok(())
    }

    fn single_quoted(&mut self, parent: i64) -> R<String> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            match self.peek(0) {
                None => return Err(Fail::Eof),
                Some('\'') if self.peek(1) == Some('\'') => {
                    out.push('\'');
                    self.pos += 2;
                }
                Some('\'') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some('\n' | '\r') => self.fold_break(&mut out, parent)?,
                Some(c) => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    fn double_quoted(&mut self, parent: i64) -> R<String> {
        self.pos += 1;
        let mut out = String::new();
        let mut high: Option<u32> = None;
        loop {
            match self.peek(0) {
                None => return Err(Fail::Eof),
                Some('"') => {
                    self.pos += 1;
                    if high.is_some() {
                        out.push('\u{fffd}');
                    }
                    return Ok(out);
                }
                Some('\n' | '\r') => self.fold_break(&mut out, parent)?,
                Some('\\') => {
                    let Some(e) = self.peek(1) else { return Err(Fail::Eof) };
                    self.pos += 2;
                    let simple = match e {
                        '0' => Some('\0'),
                        'a' => Some('\u{7}'),
                        'b' => Some('\u{8}'),
                        't' | '\t' => Some('\t'),
                        'n' => Some('\n'),
                        'v' => Some('\u{b}'),
                        'f' => Some('\u{c}'),
                        'r' => Some('\r'),
                        'e' => Some('\u{1b}'),
                        ' ' => Some(' '),
                        '"' => Some('"'),
                        '/' => Some('/'),
                        '\\' => Some('\\'),
                        'N' => Some('\u{85}'),
                        '_' => Some('\u{a0}'),
                        'L' => Some('\u{2028}'),
                        'P' => Some('\u{2029}'),
                        _ => None,
                    };
                    if let Some(c) = simple {
                        if high.take().is_some() {
                            out.push('\u{fffd}');
                        }
                        out.push(c);
                        continue;
                    }
                    let digits = match e {
                        'x' => 2,
                        'u' => 4,
                        'U' => 8,
                        '\n' | '\r' => {
                            self.pos -= 1;
                            self.skip_line_break();
                            while matches!(self.peek(0), Some(' ' | '\t')) {
                                self.pos += 1;
                            }
                            continue;
                        }
                        _ => return Err(Fail::Character),
                    };
                    let hex: String = self.chars.get(self.pos..self.pos + digits).map(|cs| cs.iter().collect()).unwrap_or_default();
                    let code = u32::from_str_radix(&hex, 16).map_err(|_| Fail::Character)?;
                    if hex.len() != digits {
                        return Err(Fail::Character);
                    }
                    self.pos += digits;
                    match (high.take(), code) {
                        (Some(h), 0xdc00..=0xdfff) => {
                            out.push(char::from_u32(0x10000 + ((h - 0xd800) << 10) + (code - 0xdc00)).unwrap_or('\u{fffd}'));
                        }
                        (previous, 0xd800..=0xdbff) => {
                            if previous.is_some() {
                                out.push('\u{fffd}');
                            }
                            high = Some(code);
                        }
                        (previous, _) => {
                            if previous.is_some() {
                                out.push('\u{fffd}');
                            }
                            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        }
                    }
                }
                Some(c) => {
                    if high.take().is_some() {
                        out.push('\u{fffd}');
                    }
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    fn block_scalar(&mut self, parent: i64) -> R<String> {
        let folded = self.peek(0) == Some('>');
        self.pos += 1;
        let mut chomp = 'c';
        let mut explicit: Option<i64> = None;
        for _ in 0..2 {
            match self.peek(0) {
                Some(c @ ('+' | '-')) if chomp == 'c' => {
                    chomp = c;
                    self.pos += 1;
                }
                Some(c @ '1'..='9') if explicit.is_none() => {
                    explicit = Some(c as i64 - '0' as i64);
                    self.pos += 1;
                }
                _ => {}
            }
        }
        if !is_ws(self.peek(0)) && self.peek(0) != Some('#') {
            return Err(Fail::Token);
        }
        self.skip_to_eol()?;
        let base = parent.max(0);
        let mut indent = explicit.map(|digit| if parent < 0 { digit } else { base + digit });
        let mut lines: Vec<Option<String>> = Vec::new();
        loop {
            if self.eof() {
                break;
            }
            let line_start = self.pos;
            self.skip_line_break();
            if self.eof() {
                break;
            }
            let start = self.pos;
            while self.peek(0) == Some(' ') {
                self.pos += 1;
            }
            let spaces = (self.pos - start) as i64;
            if spaces == 0 && self.at_marker() {
                self.pos = line_start;
                break;
            }
            let rest_blank = {
                let at = self.pos;
                let mut probe = at;
                while matches!(self.chars.get(probe), Some(' ' | '\t')) {
                    probe += 1;
                }
                matches!(self.chars.get(probe), None | Some('\n' | '\r'))
            };
            match indent {
                None if rest_blank => {
                    while !self.at_eol() {
                        self.pos += 1;
                    }
                    lines.push(None);
                    continue;
                }
                None => {
                    if self.peek(0) == Some('\t') {
                        return Err(Fail::Tab);
                    }
                    if spaces <= parent {
                        self.pos = line_start;
                        break;
                    }
                    indent = Some(spaces);
                }
                Some(want) if spaces < want => {
                    if rest_blank {
                        while !self.at_eol() {
                            self.pos += 1;
                        }
                        lines.push(None);
                        continue;
                    }
                    if self.peek(0) == Some('\t') {
                        return Err(Fail::Tab);
                    }
                    self.pos = line_start;
                    break;
                }
                Some(_) => {}
            }
            let want = indent.unwrap_or(0);
            // Content starts `want` columns in; anything past it is kept.
            self.pos = start + want as usize;
            let content_start = self.pos;
            while !self.at_eol() {
                self.pos += 1;
            }
            let text: String = self.chars[content_start..self.pos].iter().collect();
            if text.is_empty() {
                lines.push(None);
            } else {
                lines.push(Some(text));
            }
        }
        let mut trailing = 0usize;
        while matches!(lines.last(), Some(None)) {
            lines.pop();
            trailing += 1;
        }
        let mut body = String::new();
        if folded {
            let mut previous_normal: Option<bool> = None;
            let mut pending = 0usize;
            for line in &lines {
                match line {
                    None => pending += 1,
                    Some(text) => {
                        let normal = !text.starts_with([' ', '\t']);
                        match previous_normal {
                            None => {
                                for _ in 0..pending {
                                    body.push('\n');
                                }
                            }
                            Some(previous) => {
                                if previous && normal {
                                    if pending == 0 {
                                        body.push(' ');
                                    } else {
                                        for _ in 0..pending {
                                            body.push('\n');
                                        }
                                    }
                                } else {
                                    for _ in 0..=pending {
                                        body.push('\n');
                                    }
                                }
                            }
                        }
                        body.push_str(text);
                        pending = 0;
                        previous_normal = Some(normal);
                    }
                }
            }
        } else {
            for (index, line) in lines.iter().enumerate() {
                if index > 0 {
                    body.push('\n');
                }
                if let Some(text) = line {
                    body.push_str(text);
                }
            }
        }
        let has_content = !lines.is_empty();
        match chomp {
            '-' => {}
            '+' => {
                if has_content {
                    body.push('\n');
                }
                for _ in 0..trailing {
                    body.push('\n');
                }
            }
            _ => {
                if has_content {
                    body.push('\n');
                }
            }
        }
        Ok(body)
    }

    fn flow_node(&mut self, parent: i64) -> R<Js> {
        let props = self.props()?;
        let value = match self.peek(0) {
            Some('[') => {
                self.pos += 1;
                let mut items = Vec::new();
                loop {
                    self.flow_space(parent)?;
                    match self.peek(0) {
                        None => return Err(Fail::Token),
                        Some(']') => {
                            self.pos += 1;
                            break;
                        }
                        _ => {}
                    }
                    let start_line = self.line_of(self.pos);
                    let (item, plain) = self.flow_scalar_or_node(parent)?;
                    self.flow_space(parent)?;
                    if self.peek(0) == Some(':') && (plain.is_none() || is_ws(self.peek(1)) || self.peek(1).is_some_and(is_flow_indicator)) {
                        if self.line_of(self.pos) != start_line {
                            return Err(Fail::MultilineKey);
                        }
                        self.pos += 1;
                        self.flow_space(parent)?;
                        let value = if matches!(self.peek(0), Some(',' | ']')) { Js::Null } else { self.flow_value(parent)? };
                        let mut pair = IndexMap::new();
                        insert(&mut pair, item, value);
                        items.push(Js::Obj(pair));
                    } else {
                        items.push(item);
                    }
                    self.flow_space(parent)?;
                    match self.peek(0) {
                        Some(',') => self.pos += 1,
                        Some(']') => {}
                        _ => return Err(Fail::Token),
                    }
                }
                Js::Arr(items)
            }
            Some('{') => {
                self.pos += 1;
                let mut map = IndexMap::new();
                loop {
                    self.flow_space(parent)?;
                    match self.peek(0) {
                        None => return Err(Fail::Token),
                        Some('}') => {
                            self.pos += 1;
                            break;
                        }
                        Some('?') if is_ws(self.peek(1)) => {
                            self.pos += 1;
                            self.flow_space(parent)?;
                        }
                        _ => {}
                    }
                    let key = if self.peek(0) == Some(':') && (is_ws(self.peek(1)) || self.peek(1).is_some_and(is_flow_indicator)) {
                        Js::Null
                    } else {
                        self.flow_scalar_or_node(parent)?.0
                    };
                    self.flow_space(parent)?;
                    let value = if self.peek(0) == Some(':') {
                        self.pos += 1;
                        self.flow_space(parent)?;
                        if matches!(self.peek(0), Some(',' | '}')) { Js::Null } else { self.flow_value(parent)? }
                    } else {
                        Js::Null
                    };
                    insert(&mut map, key, value);
                    self.flow_space(parent)?;
                    match self.peek(0) {
                        Some(',') => self.pos += 1,
                        Some('}') => {}
                        _ => return Err(Fail::Token),
                    }
                }
                Js::Obj(map)
            }
            _ => self.flow_value(parent)?,
        };
        Ok(self.remember(&props, value))
    }

    fn flow_value(&mut self, parent: i64) -> R<Js> {
        Ok(self.flow_scalar_or_node(parent)?.0)
    }

    fn flow_scalar_or_node(&mut self, parent: i64) -> R<(Js, Option<String>)> {
        let props = self.props()?;
        let value = match self.peek(0) {
            None => return Err(Fail::Token),
            Some('[' | '{') => {
                let node = self.flow_node(parent)?;
                (apply_tag(&props, node), None)
            }
            Some('"') => (Js::Str(self.double_quoted(parent)?), None),
            Some('\'') => (Js::Str(self.single_quoted(parent)?), None),
            Some('*') => {
                self.pos += 1;
                let name = self.name()?;
                (self.anchors.get(&name).cloned().ok_or(Fail::Alias)?, None)
            }
            Some(c) if matches!(c, ',' | ']' | '}' | '@' | '`' | '|' | '>' | '%' | '#') => return Err(Fail::Token),
            _ => {
                let mut text = self.plain_line(true).0;
                // A plain scalar may go on over lines inside a flow collection.
                loop {
                    let save = self.pos;
                    self.skip_spaces();
                    if !self.at_eol() {
                        self.pos = save;
                        break;
                    }
                    let mut blank = 0usize;
                    self.skip_line_break();
                    let spaces = loop {
                        let start = self.pos;
                        while matches!(self.peek(0), Some(' ' | '\t')) {
                            self.pos += 1;
                        }
                        if self.at_eol() && !self.eof() {
                            blank += 1;
                            self.skip_line_break();
                            continue;
                        }
                        break self.chars[start..self.pos].iter().take_while(|c| **c == ' ').count() as i64;
                    };
                    if spaces <= parent && !matches!(self.peek(0), Some(']' | '}')) {
                        return Err(Fail::Token);
                    }
                    match self.peek(0) {
                        Some(c) if !is_flow_indicator(c) && c != '#' && c != ':' => {
                            let (more, _) = self.plain_line(true);
                            if more.is_empty() {
                                self.pos = save;
                                break;
                            }
                            if blank == 0 {
                                text.push(' ');
                            } else {
                                for _ in 0..blank {
                                    text.push('\n');
                                }
                            }
                            text.push_str(&more);
                        }
                        _ => {
                            self.pos = save;
                            break;
                        }
                    }
                }
                let resolved = resolve(&text, props.tag.as_deref());
                (resolved, Some(text))
            }
        };
        let node = self.remember(&props, value.0);
        Ok((node, value.1))
    }

    fn flow_space(&mut self, parent: i64) -> R<()> {
        loop {
            match self.peek(0) {
                Some(' ' | '\t') => self.pos += 1,
                Some('#') => {
                    while !self.at_eol() {
                        self.pos += 1;
                    }
                }
                Some('\n' | '\r') => {
                    self.skip_line_break();
                    let start = self.pos;
                    while matches!(self.peek(0), Some(' ' | '\t')) {
                        self.pos += 1;
                    }
                    if self.at_eol() || self.peek(0) == Some('#') {
                        continue;
                    }
                    let spaces = self.chars[start..self.pos].iter().take_while(|c| **c == ' ').count() as i64;
                    if spaces <= parent && !matches!(self.peek(0), Some(']' | '}')) {
                        return Err(Fail::Token);
                    }
                    if spaces == 0 && {
                        let here = self.pos;
                        let marker = self.at_marker();
                        self.pos = here;
                        marker
                    } {
                        return Err(Fail::Token);
                    }
                }
                _ => return Ok(()),
            }
        }
    }
}

fn insert(map: &mut IndexMap<String, Js>, key: Js, value: Js) {
    if key == Js::Str("<<".into()) {
        let sources: Vec<&Js> = match &value {
            Js::Obj(_) => vec![&value],
            Js::Arr(items) if items.iter().all(|item| matches!(item, Js::Obj(_))) => items.iter().collect(),
            _ => {
                map.insert("<<".into(), value);
                return;
            }
        };
        for source in sources {
            if let Js::Obj(entries) = source {
                for (k, v) in entries {
                    if !map.contains_key(k) {
                        map.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        return;
    }
    map.insert(key.key_string(), value);
}

fn apply_tag(_props: &Props, node: Js) -> Js {
    node
}

fn resolve(text: &str, tag: Option<&str>) -> Js {
    let core = match tag {
        None => true,
        Some(tag) => matches!(
            tag,
            "!!int" | "!!float" | "!!bool" | "!!null" | "!<tag:yaml.org,2002:int>" | "!<tag:yaml.org,2002:float>" | "!<tag:yaml.org,2002:bool>" | "!<tag:yaml.org,2002:null>"
        ),
    };
    if !core {
        return Js::Str(text.to_string());
    }
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Js::Null,
        "true" | "True" | "TRUE" => return Js::Bool(true),
        "false" | "False" | "FALSE" => return Js::Bool(false),
        ".nan" | ".NaN" | ".NAN" => return Js::Num(f64::NAN),
        _ => {}
    }
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let negative = text.starts_with('-');
    if matches!(unsigned, ".inf" | ".Inf" | ".INF") {
        return Js::Num(if negative { f64::NEG_INFINITY } else { f64::INFINITY });
    }
    if let Some(octal) = text.strip_prefix("0o") {
        if !octal.is_empty() && octal.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            return Js::Num(octal.bytes().fold(0.0, |acc, b| acc * 8.0 + f64::from(b - b'0')));
        }
    }
    if let Some(hex) = text.strip_prefix("0x") {
        if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Js::Num(hex.chars().fold(0.0, |acc, c| acc * 16.0 + f64::from(c.to_digit(16).unwrap_or(0))));
        }
    }
    if is_float(unsigned) {
        if let Ok(value) = text.parse::<f64>() {
            return Js::Num(value);
        }
    }
    Js::Str(text.to_string())
}

fn is_float(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - start
    };
    if bytes.first() == Some(&b'.') {
        i += 1;
        if digits(&mut i) == 0 {
            return false;
        }
    } else {
        if digits(&mut i) == 0 {
            return false;
        }
        if bytes.get(i) == Some(&b'.') {
            i += 1;
            digits(&mut i);
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'-' | b'+')) {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return false;
        }
    }
    i == bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str) -> String {
        match parse(text) {
            Ok(value) => value.to_json(),
            Err(message) => format!("ERR {message}"),
        }
    }

    #[test]
    fn reads_what_bun_reads() {
        let cases: &[(&str, &str)] = &[
            ("listen: yes", r#"{"listen":"yes"}"#),
            ("a: 017", r#"{"a":17}"#),
            ("a: 0o17", r#"{"a":15}"#),
            ("a: 0x1F", r#"{"a":31}"#),
            ("a: 1_000", r#"{"a":"1_000"}"#),
            ("a: !!int x", r#"{"a":"x"}"#),
            ("a: !custom 5", r#"{"a":"5"}"#),
            ("a: !!int 5", r#"{"a":5}"#),
            ("a: !!str 5", r#"{"a":"5"}"#),
            ("a: 1\na: 2", r#"{"a":2}"#),
            ("...", "null"),
            ("", "null"),
            ("key with no colon", r#""key with no colon""#),
            ("a: 'it''s'", r#"{"a":"it's"}"#),
            ("a: \"\\x41\\u00e9\\t\"", r#"{"a":"Aé\t"}"#),
            ("a: |-\n  x\n  y\n", r#"{"a":"x\ny"}"#),
            ("a: >+\n  x\n\n  y\n\n", r#"{"a":"x\ny\n\n"}"#),
            ("a: 1\t", r#"{"a":1}"#),
            ("a: 0.", r#"{"a":0}"#),
            ("a: +12", r#"{"a":12}"#),
            ("a: 12e", r#"{"a":"12e"}"#),
            ("a: .5", r#"{"a":0.5}"#),
            ("a: 0b11", r#"{"a":"0b11"}"#),
            ("a: [a: 1]", r#"{"a":[{"a":1}]}"#),
            ("a: - 1", "ERR YAML Parse error: Unexpected token"),
            (": x", r#"{"null":"x"}"#),
            ("a: &x {b: 1}\nc:\n  <<: *x\n  d: 2", r#"{"a":{"b":1},"c":{"b":1,"d":2}}"#),
            ("a:\n- 1\n- 2\nb: 3", r#"{"a":[1,2],"b":3}"#),
            ("a:\n  - 1\n  -\n  - x: 1\n    y: 2", r#"{"a":[1,null,{"x":1,"y":2}]}"#),
            ("- - 1\n  - 2\n- 3", "[[1,2],3]"),
            ("a: b\n  c", r#"{"a":"b c"}"#),
            ("a: b\n  c: d", "ERR YAML Parse error: Unexpected token"),
            ("a: b\n\n  c\n", r#"{"a":"b\nc"}"#),
            ("a: 'x\n  y'", r#"{"a":"x y"}"#),
            ("a: [1, 2,]", r#"{"a":[1,2]}"#),
            ("a: {b, c: }", r#"{"a":{"b":null,"c":null}}"#),
            ("a: [\n  1,\n  2\n]", r#"{"a":[1,2]}"#),
            ("1: x\ntrue: y\n~: z\n1.50: w", r#"{"1":"x","true":"y","null":"z","1.5":"w"}"#),
            ("a: #c\n  b: 1", r#"{"a":{"b":1}}"#),
            ("a: |\n  x\n\n  y\n# not\nb: 1", r#"{"a":"x\n\ny\n","b":1}"#),
            ("a: >\n  one\n  two\n\n  three\n    more\n  four\n", r#"{"a":"one two\nthree\n  more\nfour\n"}"#),
            ("a: |2\n   x\n", r#"{"a":" x\n"}"#),
            ("a: b # c # d", r#"{"a":"b"}"#),
            ("a: b#c", r#"{"a":"b#c"}"#),
            ("a: ? b", "ERR YAML Parse error: Unexpected token"),
            ("- a\n-b", "ERR YAML Parse error: Unexpected token"),
            ("a: http://x:80/y", r#"{"a":"http://x:80/y"}"#),
            ("a: [http://x:80/y]", r#"{"a":["http://x:80/y"]}"#),
            ("a:\n  b:\n  c: 1", r#"{"a":{"b":null,"c":1}}"#),
            ("&a a: 1\nb: *a", r#"{"a":1,"b":"a"}"#),
            ("b: 1\n---\n", r#"[{"b":1},null]"#),
            ("---\n", "null"),
            ("--- 5", "5"),
            ("%YAML 1.2\n---\nlisten: 1", r#"{"listen":1}"#),
            ("? [a]\n: 1", r#"{"a":1}"#),
            ("a: 6.02E23", r#"{"a":6.02e+23}"#),
            ("a: *nope", "ERR YAML Parse error: Unresolved alias"),
            ("a: 'unterminated", "ERR YAML Parse error: Unexpected EOF"),
            ("a: [1, 2", "ERR YAML Parse error: Unexpected token"),
            ("a: b: c", "ERR YAML Parse error: Unexpected token"),
            ("a: 1\n  b: 2", "ERR YAML Parse error: Unexpected token"),
            ("[1, 2]]", "ERR YAML Parse error: Unexpected token"),
            ("a: \"\\q\"", "ERR YAML Parse error: Unexpected character"),
            ("\tlisten: 1", "ERR YAML Parse error: Tab characters cannot be used as indentation"),
            ("\"a\nb\": 1", "ERR YAML Parse error: Multiline implicit key"),
            ("x\n  y\nz: 1", "ERR YAML Parse error: Multiline implicit key"),
            ("a: [1,\n2]", "ERR YAML Parse error: Unexpected token"),
            ("a: {b: 1,\n c: [x,\n y]}", r#"{"a":{"b":1,"c":["x","y"]}}"#),
            ("-\n- x", "[null,\"x\"]"),
            ("a: 'x'y'", "ERR YAML Parse error: Unexpected token"),
            ("x\ny", r#""x y""#),
            ("a: {a b: c d}", r#"{"a":{"a b":"c d"}}"#),
            ("a: @", "ERR YAML Parse error: Unexpected token"),
            ("listen: .NaN", r#"{"listen":null}"#),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter_map(|(text, want)| {
                let got = json(text);
                (got != *want).then(|| format!("{text:?}: got {got}, want {want}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}
