use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Diag {
    pub offset: usize,
    pub message: String,
    pub eof: bool,
}

impl Diag {
    fn at(offset: usize, message: impl Into<String>) -> Option<Diag> {
        Some(Diag { offset, message: message.into(), eof: false })
    }

    fn eof(message: impl Into<String>) -> Option<Diag> {
        Some(Diag { offset: usize::MAX, message: message.into(), eof: true })
    }

    pub fn key(&self, len: usize) -> usize {
        if self.eof { len } else { self.offset }
    }
}

pub(super) enum Recovery {
    Continue,
    Patch(usize, String),
    Append(String),
    Stop,
}

pub(super) fn recovery(src: &str, error: &Diag) -> Recovery {
    let message = error.message.as_str();
    if error.eof {
        // Nothing follows the end of the text; a missing closer is logged and
        // taken as there, so a redeclaration earlier on is still found.
        for expected in [")", "]", "}"] {
            if message == format!("Expected \"{expected}\" but found end of file") {
                return Recovery::Append(expected.to_owned());
            }
        }
        return Recovery::Continue;
    }
    let keyword_error = message == "Cannot use \"yield\" outside a generator function"
        || message == "The keyword \"await\" cannot be used here"
        || message == "The keyword \"yield\" cannot be used here";
    if keyword_error {
        // The keyword is read as a name and the statement goes on.
        let Some(token) = Lexer::new(src, error.offset).next() else { return Recovery::Stop };
        return Recovery::Patch(token.start, "_".repeat(token.end - token.start));
    }
    if message == "Invalid assignment target" {
        let Some(token) = Lexer::new(src, error.offset).next() else { return Recovery::Stop };
        if token.kind != Kind::Punct {
            return Recovery::Patch(token.start, "_".repeat(token.end - token.start));
        }
        return Recovery::Stop;
    }
    if message == "Cannot use a declaration in a single-statement context" {
        // Logged; a `let` or `const` there is then read as a declaration.
        return match src.get(error.offset..).map(|rest| rest.split(|c: char| !c.is_alphanumeric()).next().unwrap_or("")) {
            Some("let") => Recovery::Patch(error.offset, "var".to_owned()),
            Some("const") => Recovery::Patch(error.offset, "var  ".to_owned()),
            _ => Recovery::Stop,
        };
    }
    if message == "Expected \")\" but found \",\"" {
        let before = &src[..error.offset];
        if before.rfind("...").is_some_and(|at| !before[at..].contains([')', '(', ';'])) {
            return Recovery::Patch(error.offset, " ".to_owned());
        }
    }
    for expected in [")", "]", "}", ";", "{"] {
        if message.starts_with(&format!("Expected \"{expected}\" but found ")) {
            let Some(token) = Lexer::new(src, error.offset).next() else { return Recovery::Stop };
            let mut replacement = expected.to_owned();
            replacement.extend(std::iter::repeat(' ').take((token.end - token.start).saturating_sub(1)));
            return Recovery::Patch(token.start, replacement);
        }
    }
    if message.starts_with("Unexpected ") || message.starts_with("Expected ") || message.starts_with("Unterminated ") {
        return Recovery::Stop;
    }
    Recovery::Continue
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Ident,
    Number,
    String,
    Template,
    Regex,
    Punct,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Token {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
}

pub(super) struct Lexer<'a> {
    src: &'a str,
    pub pos: usize,
    regex_ok: bool,
}

const REGEX_KEYWORDS: &[&str] = &[
    "return", "typeof", "instanceof", "in", "of", "new", "delete", "void", "throw", "case", "do", "else", "yield", "await",
];

const PUNCT: &[&str] = &[
    ">>>=", "...", "===", "!==", "**=", "<<=", ">>=", ">>>", "&&=", "||=", "??=", "=>", "==", "!=", "<=", ">=", "&&", "||",
    "??", "?.", "++", "--", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<", ">>", "**",
];

fn ident_start(c: char) -> bool {
    c == '_' || c == '$' || c == '\\' || c == '#' || c.is_alphabetic()
}

fn ident_part(c: char) -> bool {
    c == '_' || c == '$' || c == '\\' || c == '\u{200c}' || c == '\u{200d}' || c.is_alphanumeric()
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a str, pos: usize) -> Self {
        Lexer { src, pos, regex_ok: true }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    pub fn skip_trivia(&mut self) {
        loop {
            let rest = self.rest();
            let Some(c) = rest.chars().next() else { return };
            if c.is_whitespace() || c == '\u{feff}' {
                self.pos += c.len_utf8();
            } else if rest.starts_with("//") {
                self.pos += rest.find(['\n', '\r', '\u{2028}', '\u{2029}']).unwrap_or(rest.len());
            } else if rest.starts_with("/*") {
                self.pos += rest[2..].find("*/").map_or(rest.len(), |at| at + 4);
            } else {
                return;
            }
        }
    }

    fn string(&mut self, quote: char) {
        self.pos += 1;
        let mut escaped = false;
        while let Some(c) = self.peek() {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == quote {
                self.pos += 1;
                return;
            } else if c == '\n' {
                return;
            }
            self.pos += c.len_utf8();
        }
    }

    fn template(&mut self) {
        self.pos += 1;
        let mut escaped = false;
        while let Some(c) = self.peek() {
            if escaped {
                escaped = false;
                self.pos += c.len_utf8();
            } else if c == '\\' {
                escaped = true;
                self.pos += 1;
            } else if c == '`' {
                self.pos += 1;
                return;
            } else if self.rest().starts_with("${") {
                self.pos += 2;
                let mut depth = 1usize;
                while depth > 0 {
                    let Some(token) = self.next() else { return };
                    if token.kind == Kind::Punct {
                        match &self.src[token.start..token.end] {
                            "{" => depth += 1,
                            "}" => depth -= 1,
                            _ => {}
                        }
                    }
                }
            } else {
                self.pos += c.len_utf8();
            }
        }
    }

    fn regex(&mut self) {
        self.pos += 1;
        let mut in_class = false;
        let mut escaped = false;
        while let Some(c) = self.peek() {
            if c == '\n' {
                return;
            }
            self.pos += c.len_utf8();
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '[' {
                in_class = true;
            } else if c == ']' {
                in_class = false;
            } else if c == '/' && !in_class {
                break;
            }
        }
        while self.peek().is_some_and(ident_part) {
            self.pos += self.peek().map_or(0, char::len_utf8);
        }
    }

    pub fn next(&mut self) -> Option<Token> {
        self.skip_trivia();
        let start = self.pos;
        let c = self.peek()?;
        let kind = if c == '"' || c == '\'' {
            self.string(c);
            Kind::String
        } else if c == '`' {
            self.template();
            Kind::Template
        } else if c.is_ascii_digit() || (c == '.' && self.rest().chars().nth(1).is_some_and(|d| d.is_ascii_digit())) {
            let bytes = self.src.as_bytes();
            self.pos += 1;
            while let Some(d) = self.peek() {
                let sign = matches!(d, '+' | '-')
                    && matches!(bytes[self.pos - 1], b'e' | b'E')
                    && !self.src[start..self.pos].starts_with("0x")
                    && !self.src[start..self.pos].starts_with("0X");
                if d.is_ascii_alphanumeric() || d == '_' || d == '.' || sign {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            Kind::Number
        } else if ident_start(c) {
            self.pos += c.len_utf8();
            while self.peek().is_some_and(ident_part) {
                self.pos += self.peek().map_or(0, char::len_utf8);
            }
            Kind::Ident
        } else if c == '/' && self.regex_ok && !self.rest().starts_with("//") && !self.rest().starts_with("/*") {
            self.regex();
            Kind::Regex
        } else {
            let rest = self.rest();
            let len = PUNCT.iter().find(|p| rest.starts_with(**p)).map_or(c.len_utf8(), |p| p.len());
            self.pos += len;
            Kind::Punct
        };
        let text = &self.src[start..self.pos];
        self.regex_ok = match kind {
            Kind::Punct => !matches!(text, ")" | "]" | "}" | "++" | "--"),
            Kind::Ident => REGEX_KEYWORDS.contains(&text),
            _ => false,
        };
        Some(Token { kind, start, end: self.pos })
    }
}

fn token_text(src: &str, offset: usize) -> Option<&str> {
    if offset >= src.len() {
        return None;
    }
    let mut lexer = Lexer::new(src, offset);
    let token = lexer.next()?;
    Some(&src[token.start..token.end])
}

fn found(src: &str, offset: usize) -> String {
    token_text(src, offset).map_or_else(|| "end of file".to_owned(), str::to_owned)
}

fn skip_trivia_from(src: &str, from: usize) -> usize {
    let mut lexer = Lexer::new(src, from);
    lexer.skip_trivia();
    lexer.pos
}

pub(super) fn object_literal_rule(code: &str) -> bool {
    const WS: [char; 4] = [' ', '\t', '\r', '\n'];
    let trimmed = code.trim_matches(&WS[..]);
    trimmed.starts_with('{') && !trimmed.ends_with(';')
}

fn innermost_open(src: &str) -> Option<(char, bool)> {
    let mut lexer = Lexer::new(src, 0);
    let mut stack: Vec<(char, bool)> = Vec::new();
    let mut previous: Option<&str> = None;
    while let Some(token) = lexer.next() {
        let text = &src[token.start..token.end];
        if token.kind == Kind::Punct {
            match text {
                "(" | "[" => stack.push((text.chars().next()?, false)),
                "{" => {
                    let object = previous.is_some_and(|p| {
                        matches!(p, "(" | "[" | "," | "=" | ":" | "?" | "||" | "&&" | "??" | "+" | "-" | "!" | "..." | "||=" | "&&=" | "??=" | "return")
                    });
                    stack.push(('{', object));
                }
                ")" | "]" | "}" => {
                    stack.pop();
                }
                _ => {}
            }
        }
        previous = Some(text);
    }
    stack.pop()
}

fn parameters_end(text: &str, at: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut open = None;
    for (index, c) in text[..at].char_indices().rev() {
        match c {
            ')' | ']' | '}' => depth += 1,
            '(' | '[' | '{' if depth > 0 => depth -= 1,
            '(' => {
                open = Some(index);
                break;
            }
            '[' | '{' => return None,
            _ => {}
        }
    }
    let mut lexer = Lexer::new(text, open? + 1);
    skip_balanced(&mut lexer, text, 1);
    Some(lexer.pos)
}

fn rest_error(text: &str, at: usize, comma: usize) -> Diag {
    let function = parameters_end(text, at).is_some_and(|end| {
        Lexer::new(text, end).next().map_or(true, |token| &text[token.start..token.end] != "=>")
    });
    if function {
        Diag { offset: comma, message: "Expected \")\" but found \",\"".to_owned(), eof: false }
    } else {
        Diag { offset: comma, message: "Unexpected \",\" after rest pattern".to_owned(), eof: false }
    }
}

fn extra_closer(src: &str) -> Option<usize> {
    let mut lexer = Lexer::new(src, 0);
    let mut depth = 0usize;
    while let Some(token) = lexer.next() {
        if token.kind != Kind::Punct {
            continue;
        }
        match &src[token.start..token.end] {
            "{" => depth += 1,
            "}" if depth == 0 => return Some(token.start),
            "}" => depth -= 1,
            _ => {}
        }
    }
    None
}

pub(super) fn legacy_html_comment(src: &str) -> Option<Diag> {
    let mut lexer = Lexer::new(src, 0);
    let mut previous_end: Option<usize> = None;
    while let Some(token) = lexer.next() {
        if token.kind == Kind::Punct {
            let text = &src[token.start..];
            if text.starts_with("<!--") {
                return Diag::at(token.start + 1, "Unsupported syntax: Legacy HTML comments not implemented yet!");
            }
            let first_on_line = previous_end.map_or(true, |end| src[end..token.start].contains('\n'));
            if text.starts_with("-->") && first_on_line {
                return Diag::at(token.start, "Treating \"-->\" as the start of a legacy HTML single-line comment");
            }
        }
        previous_end = Some(token.end);
    }
    None
}

const RESERVED: &[&str] = &[
    "break", "case", "catch", "class", "const", "continue", "debugger", "default", "delete", "do", "else", "enum", "export",
    "extends", "false", "finally", "for", "function", "if", "import", "in", "instanceof", "new", "null", "return", "super",
    "switch", "this", "throw", "true", "try", "typeof", "var", "void", "while", "with",
];

pub(super) fn object_literal_error(text: &str) -> Option<Diag> {
    let mut lexer = Lexer::new(text, 0);
    let open = lexer.next()?;
    if &text[open.start..open.end] != "(" {
        return None;
    }
    let brace = lexer.next()?;
    if &text[brace.start..brace.end] != "{" {
        return None;
    }
    let expected = |at: usize, what: &str| -> Option<Diag> {
        let token = found(text, at);
        if token == "end of file" {
            Diag::eof(format!("Expected {what} but found end of file"))
        } else {
            Diag::at(at, format!("Expected {what} but found \"{token}\""))
        }
    };
    loop {
        let key = lexer.next()?;
        let key_text = &text[key.start..key.end];
        if key.kind == Kind::Punct {
            match key_text {
                "}" => return None,
                "..." => {
                    skip_value(&mut lexer, text)?;
                    match lexer.next() {
                        Some(t) if &text[t.start..t.end] == "," => continue,
                        _ => return None,
                    }
                }
                "[" => {
                    skip_balanced(&mut lexer, text, 1);
                }
                "*" => {
                    let method = lexer.next()?;
                    if method.kind == Kind::Punct && &text[method.start..method.end] == "[" {
                        skip_balanced(&mut lexer, text, 1);
                    }
                }
                _ => return expected(key.start, "identifier"),
            }
        } else if key.kind == Kind::Ident && key_text == "await" {
            return Diag::at(key.start, "Cannot use \"await\" here");
        } else if key.kind == Kind::Ident && matches!(key_text, "get" | "set" | "async") {
            // A modifier when another property name follows.
            let mut probe = Lexer::new(text, lexer.pos);
            let next = probe.next()?;
            let next_text = &text[next.start..next.end];
            let modifier = !(next.kind == Kind::Punct && matches!(next_text, "(" | ":" | "," | "}"));
            if modifier {
                lexer.pos = probe.pos;
                if next_text == "*" || next_text == "[" {
                    if next_text == "*" {
                        let after = lexer.next()?;
                        if &text[after.start..after.end] == "[" {
                            skip_balanced(&mut lexer, text, 1);
                        }
                    } else {
                        skip_balanced(&mut lexer, text, 1);
                    }
                }
                let at = skip_trivia_from(text, lexer.pos);
                if !text[at..].starts_with('(') {
                    return expected(at, "\"(\"");
                }
                if let Some(error) = method_tail(&mut lexer, text) {
                    return Some(error);
                }
                match lexer.next() {
                    Some(t) if &text[t.start..t.end] == "," => continue,
                    Some(t) if &text[t.start..t.end] == "}" => return None,
                    Some(t) => return expected(t.start, "\"}\""),
                    None => return expected(text.len(), "\"}\""),
                }
            }
        }
        let shorthand_ok = key.kind == Kind::Ident && !RESERVED.contains(&key_text);
        let next_at = skip_trivia_from(text, lexer.pos);
        let next = token_text(text, next_at);
        match next {
            Some(":") => {
                lexer.next();
                skip_value(&mut lexer, text)?;
            }
            Some("(") => {
                if let Some(error) = method_tail(&mut lexer, text) {
                    return Some(error);
                }
            }
            Some(",") | Some("}") if shorthand_ok => {}
            Some(_) | None if !shorthand_ok => return expected(next_at, "\":\""),
            _ => {}
        }
        match lexer.next() {
            Some(t) if &text[t.start..t.end] == "," => continue,
            Some(t) if &text[t.start..t.end] == "}" => return None,
            Some(t) => return expected(t.start, "\"}\""),
            None => return expected(text.len(), "\"}\""),
        }
    }
}

fn method_tail(lexer: &mut Lexer<'_>, text: &str) -> Option<Diag> {
    lexer.next();
    let at = skip_trivia_from(text, lexer.pos);
    let first = token_text(text, at);
    let binding = first.is_some_and(|t| {
        let c = t.chars().next().unwrap_or(' ');
        ident_start(c) || matches!(t, ")" | "[" | "{" | "...")
    });
    if !binding {
        let token = found(text, at);
        return if token == "end of file" {
            Diag::eof("Expected identifier but found end of file")
        } else {
            Diag::at(at, format!("Expected identifier but found \"{token}\""))
        };
    }
    skip_balanced(lexer, text, 1);
    let at = skip_trivia_from(text, lexer.pos);
    if token_text(text, at) != Some("{") {
        let token = found(text, at);
        return if token == "end of file" {
            Diag::eof("Expected \"{\" but found end of file")
        } else {
            Diag::at(at, format!("Expected \"{{\" but found \"{token}\""))
        };
    }
    lexer.next();
    skip_balanced(lexer, text, 1);
    None
}

fn skip_balanced(lexer: &mut Lexer<'_>, text: &str, mut depth: usize) {
    while depth > 0 {
        let Some(token) = lexer.next() else { return };
        if token.kind == Kind::Punct {
            match &text[token.start..token.end] {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth -= 1,
                _ => {}
            }
        }
    }
}

fn skip_value(lexer: &mut Lexer<'_>, text: &str) -> Option<()> {
    let mut depth = 0usize;
    loop {
        let mut probe = Lexer::new(text, lexer.pos);
        probe.regex_ok = lexer.regex_ok;
        let token = probe.next()?;
        if token.kind == Kind::Punct {
            match &text[token.start..token.end] {
                "," | "}" if depth == 0 => return Some(()),
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        lexer.pos = probe.pos;
        lexer.regex_ok = probe.regex_ok;
    }
}

fn quoted(message: &str) -> Vec<&str> {
    message.split('`').skip(1).step_by(2).collect()
}

fn single_quoted(message: &str) -> Option<&str> {
    message.split('\'').nth(1)
}

fn previous_word(src: &str, offset: usize) -> Option<(usize, &str)> {
    let before = src[..offset].trim_end();
    let end = before.len();
    let start = before.rfind(|c: char| !ident_part(c)).map_or(0, |at| at + before[at..].chars().next().map_or(1, char::len_utf8));
    (start < end).then(|| (start, &before[start..end]))
}

fn number_start(src: &str, offset: usize) -> usize {
    let mut start = offset.min(src.len());
    while start > 0 {
        let c = src[..start].chars().next_back().unwrap_or(' ');
        if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
            start -= c.len_utf8();
        } else {
            break;
        }
    }
    start
}

pub(super) struct Context<'a> {
    pub text: &'a str,
    pub params: &'a HashSet<usize>,
    pub block_functions: &'a [(usize, usize, usize)],
}

fn label(labels: &[(isize, usize)], index: usize) -> Option<(usize, usize)> {
    labels.get(index).map(|&(offset, len)| (offset.max(0) as usize, len))
}

pub(super) fn parser_diagnostic(cx: &Context<'_>, message: &str, labels: &[(isize, usize)]) -> Option<Diag> {
    let text = cx.text;
    let (at, len) = label(labels, 0)?;
    let past_end = labels.first().is_some_and(|&(offset, _)| offset.max(0) as usize >= text.len());
    match message {
        "Unexpected token" if past_end && extra_closer(text).is_some() => {
            // A `}` that closes nothing ended the wrapper early.
            Diag::at(extra_closer(text)?, "Unexpected }")
        }
        "Unexpected token" if past_end => {
            if text.trim_end().ends_with('@') {
                Diag::eof("Expected identifier but found end of file")
            } else {
                Diag::eof("Unexpected end of file")
            }
        }
        "Unexpected token" => Diag::at(at, format!("Unexpected {}", found(text, at))),
        "`await` is only allowed within async functions and at the top levels of modules" => None,
        "Cannot use `await` as an identifier in an async context" => Diag::at(at, "Cannot use \"yield\" or \"await\" here."),
        "Unterminated string" if past_end => Diag::eof("Expected \"}\" but found end of file"),
        "Unterminated string" => Diag::at(at, "Unterminated string literal"),
        "Unterminated multiline comment" => Diag::eof("Expected \"*/\" to terminate multi-line comment"),
        "Unterminated regular expression" => Diag::at(at, "Syntax Error"),
        "Missing initializer in const declaration" => {
            let name = text.get(at..at + len).unwrap_or("");
            Diag::at(at, format!("The constant \"{name}\" must be initialized"))
        }
        "Missing initializer in destructuring declaration"
        | "Invalid optional chain from new expression."
        | "Unexpected new.target expression"
        | "Unexpected import.meta expression"
        | "'export statement' declaration can only be used at the top level of a module" => None,
        m if m.starts_with("Invalid regular expression: ") => None,
        "Cannot assign to this expression" => Diag::at(at, "Invalid assignment target"),
        "Invalid escape sequence" => {
            let escape = text.get(at..at + len).unwrap_or("");
            if escape.starts_with("\\u{") {
                Diag::at(at, "Unicode escape sequence is out of range")
            } else {
                Diag::at(at, "Syntax Error")
            }
        }
        "Numeric separators must appear between digits" | "Invalid characters after number" => {
            Diag::at(number_start(text, at), "Syntax Error")
        }
        m if m.starts_with("Invalid Character") => {
            let start = number_start(text, at);
            Diag::at(if start < at { start } else { at }, "Syntax Error")
        }
        m if m.starts_with("Flag ") && m.ends_with("is mentioned twice in regular expression literal") => {
            let flag = text.get(at..at + len).unwrap_or("");
            Diag::at(at, format!("Duplicate flag \"{flag}\" in regular expression"))
        }
        "A 'yield' expression is only allowed in a generator body." => {
            Diag::at(at, "Cannot use \"yield\" outside a generator function")
        }
        "A 'get' accessor must not have any formal parameters." => {
            let name = previous_word(text, at).map_or("", |(_, w)| w);
            Diag::at(skip_trivia_from(text, at + 1), format!("Getter {name} must have zero arguments"))
        }
        "A 'set' accessor must have exactly one parameter." => {
            let name = previous_word(text, at).map_or("", |(_, w)| w);
            let params = text.get(at..at + len).unwrap_or("()");
            let inner = params.trim_start_matches('(').trim_end_matches(')').trim();
            let count = if inner.is_empty() { 0 } else { inner.split(',').count() };
            Diag::at(at, format!("Setter {name} must have exactly 1 argument (there are {count})"))
        }
        "A rest parameter must be last in a parameter list" => Some(rest_error(text, at, skip_trivia_from(text, at + len))),
        "A rest parameter cannot have an initializer." => {
            let inner = text.get(at..at + len).unwrap_or("");
            let eq = inner.find('=').map_or(at, |i| at + i);
            Diag::at(eq, "Expected \")\" but found \"=\"")
        }
        "A rest parameter or binding pattern may not have a trailing comma." => Some(rest_error(text, at, at)),
        "A rest element must be last in a destructuring pattern" => {
            Diag::at(skip_trivia_from(text, at + len), "Unexpected \",\" after rest pattern")
        }
        "Line terminator not permitted before arrow" => Diag::at(at, "Unexpected newline before \"=>\""),
        "Tagged template expressions are not permitted in an optional chain" => {
            let token = text.get(at..at + len).unwrap_or("");
            Diag::at(at, format!("Expected identifier but found \"{token}\""))
        }
        m if m.starts_with("A unary expression with the") => Diag::at(skip_trivia_from(text, at + len), "Unexpected **"),
        "Logical expressions and coalesce expressions cannot be mixed" => {
            let span = text.get(at..at + len).unwrap_or("");
            let mut lexer = Lexer::new(span, 0);
            let mut first: Option<bool> = None;
            let mut result = None;
            while let Some(token) = lexer.next() {
                let operator = &span[token.start..token.end];
                let coalesce = match operator {
                    "??" => true,
                    "||" | "&&" => false,
                    _ => continue,
                };
                match first {
                    None => first = Some(coalesce),
                    Some(kind) if kind != coalesce => {
                        result = Diag::at(at + token.start, format!("Unexpected {operator}"));
                        break;
                    }
                    Some(_) => {}
                }
            }
            result
        }
        "Expected function body" if text.trim_end().ends_with('{') => {
            Diag::eof("Expected identifier but found end of file")
        }
        "Expected function body" => {
            // The label spans the function up to its parameter list.
            let next = skip_trivia_from(text, at + len);
            let token = found(text, next);
            if token == "end of file" {
                Diag::eof("Expected \"{\" but found end of file")
            } else {
                Diag::at(next, format!("Expected \"{{\" but found \"{token}\""))
            }
        }
        "Expected a semicolon or an implicit semicolon after a statement, but found none" => {
            let word = previous_word(text, at);
            if let Some((start, "let")) = word {
                if text[..start].trim_end().ends_with(':') {
                    return Diag::at(start, "Cannot use a declaration in a single-statement context");
                }
            }
            if past_end { Diag::eof("Expected \";\" but found end of file") } else {
                Diag::at(skip_trivia_from(text, at), format!("Expected \";\" but found \"{}\"", found(text, at)))
            }
        }
        "Invalid class declaration"
        | "Invalid function declaration"
        | "Lexical declaration cannot appear in a single-statement context"
        | "Async functions can only be declared at the top level or inside a block"
        | "Generators can only be declared at the top level or inside a block" => {
            Diag::at(at, "Cannot use a declaration in a single-statement context")
        }
        m if m.starts_with("Identifier expected. '") => {
            let word = single_quoted(m).unwrap_or("");
            Diag::at(at, format!("Expected identifier but found \"{word}\""))
        }
        m if m.starts_with("Expected ") && m.contains(" but found ") => expected_but_found(cx, m, labels),
        m => Diag::at(at, m),
    }
}

fn expected_but_found(cx: &Context<'_>, message: &str, labels: &[(isize, usize)]) -> Option<Diag> {
    let text = cx.text;
    let (at, _) = label(labels, 0)?;
    let past_end = labels.first().is_some_and(|&(offset, _)| offset.max(0) as usize >= text.len());
    let (head, _) = message.split_once(" but found ")?;
    let words = quoted(head);
    let want = words.last().copied().unwrap_or("");
    let want = if want == "Identifier" { "identifier".to_owned() } else { format!("\"{want}\"") };
    if past_end {
        // A `}` found past the end is our own wrapper closing. If the wrapper's
        // opening parenthesis is what stayed open, the submission closed it
        // early with a stray `}`.
        let wrapper_open = labels.get(1).is_some_and(|&(offset, _)| offset < 0);
        if wrapper_open {
            if let Some(stray) = extra_closer(text) {
                return Diag::at(stray, "Unexpected }");
            }
        }
        return match innermost_open(text) {
            Some(('{', false)) => Diag::eof("Unexpected end of file"),
            Some(('{', true)) if want != "\"}\"" => Diag::eof("Expected \"}\" but found end of file"),
            Some(('[', _)) if want != "\"]\"" => Diag::eof("Expected \"]\" but found end of file"),
            _ => Diag::eof(format!("Expected {want} but found end of file")),
        };
    }
    let token = found(text, at);
    if token == "end of file" {
        Diag::eof(format!("Expected {want} but found end of file"))
    } else if want == "identifier" {
        Diag::at(at, format!("Expected identifier but found \"{token}\""))
    } else {
        Diag::at(at, format!("Expected {want} but found \"{token}\""))
    }
}

pub(super) fn semantic_diagnostic(cx: &Context<'_>, message: &str, labels: &[(isize, usize)]) -> Option<Diag> {
    let text = cx.text;
    let (at, len) = label(labels, 0)?;
    let second = label(labels, 1).map_or(at, |(offset, _)| offset);
    let name_at = |offset: usize| -> String {
        text.get(offset..).and_then(|rest| token_text(rest, 0)).unwrap_or("").to_owned()
    };
    match message {
        m if m.starts_with("Identifier `") && m.ends_with("has already been declared") => {
            let name = quoted(m).first().copied().unwrap_or("");
            // A function declared in a block does not collide with a binding
            // outside the block: Annex B only hoists it when it can.
            let hoisted_clear = |function: usize, other: usize| {
                cx.block_functions.iter().any(|&(id, start, end)| id == function && !(other >= start && other < end))
            };
            if hoisted_clear(at, second) || hoisted_clear(second, at) {
                return None;
            }
            if cx.params.contains(&second) && cx.params.contains(&at) {
                Diag::at(second, format!("\"{name}\" cannot be bound multiple times in the same parameter list"))
            } else {
                Diag::at(second, format!("\"{name}\" has already been declared"))
            }
        }
        m if m.starts_with("`let` cannot be declared") => Diag::at(at, "Cannot use \"let\" as an identifier here"),
        m if m.starts_with("The keyword '") && m.ends_with("is reserved") => {
            let word = single_quoted(m).unwrap_or("");
            Diag::at(at, format!("\"{word}\" is a reserved word and cannot be used in strict mode"))
        }
        "'with' statements are not allowed"
        | "Invalid optional chain from new expression."
        | "Unexpected new.target expression"
        | "Unexpected import.meta expression"
        | "Delete of an unqualified identifier in strict mode."
        | "Multiple constructor implementations are not allowed."
        | "Illegal 'use strict' directive in function with non-simple parameter list" => None,
        m if m.starts_with("Label `") && m.ends_with("has already been declared") => None,
        "Invalid function declaration" => Diag::at(at, "Cannot use a declaration in a single-statement context"),
        "'0'-prefixed octal literals and octal escape sequences are deprecated" => {
            if text[at..].starts_with(['\'', '"', '`']) { Diag::at(at, "Syntax Error") } else { None }
        }
        m if m.starts_with("Cannot assign to '") && m.ends_with("in strict mode") => Diag::at(at, "Invalid assignment target"),
        m if m.starts_with("Private field '") => {
            let name = single_quoted(m).unwrap_or("");
            Diag::at(at, format!("Private name \"{name}\" must be declared in an enclosing class"))
        }
        m if m.starts_with("Private identifier '") => {
            let name = single_quoted(m).unwrap_or("");
            Diag::at(at, format!("Expected identifier but found \"{name}\""))
        }
        m if m.starts_with("'super' can only be referenced") || m.starts_with("Super calls are not permitted") => {
            Diag::at(at, "Unexpected \"super\"")
        }
        "yield expression not allowed in formal parameter" => Diag::at(at, "The keyword \"yield\" cannot be used here"),
        "await expression not allowed in formal parameter" | "Cannot use await in class static initialization block" => {
            Diag::at(at, "The keyword \"await\" cannot be used here")
        }
        "Illegal break statement" => Diag::at(at, "Cannot use \"break\" here"),
        "Illegal continue statement: no surrounding iteration statement" => Diag::at(at, "Cannot use \"continue\" here"),
        "Jump target cannot cross function boundary." => {
            let name = text.get(at..at + len).unwrap_or("");
            Diag::at(at, format!("There is no containing label named \"{name}\""))
        }
        m if m.starts_with("A `continue` statement can only jump to a label") => {
            let name = name_at(second);
            let start = previous_word(text, second).map_or(second, |(start, _)| start);
            Diag::at(start, format!("Cannot \"continue\" to label {name}"))
        }
        m => Diag::at(at, m),
    }
}

pub(super) fn await_outside_async(text: &str, await_start: usize) -> Diag {
    Diag {
        offset: skip_trivia_from(text, await_start + "await".len()),
        message: "\"await\" can only be used inside an \"async\" function".to_owned(),
        eof: false,
    }
}

pub(super) fn static_block_return(return_start: usize) -> Diag {
    Diag { offset: return_start, message: "A return statement cannot be used here".to_owned(), eof: false }
}

pub(super) fn const_assignment(name: &str, offset: usize, folded: bool) -> Diag {
    let message = if folded {
        format!("Cannot assign to \"{name}\" because it is a constant")
    } else {
        format!("This assignment will throw because \"{name}\" is a constant")
    };
    Diag { offset, message, eof: false }
}

pub(super) fn invalid_regex(text: &str, label: usize, oxc_message: &str) -> Option<(usize, String)> {
    let mut lexer = Lexer::new(text, 0);
    while let Some(token) = lexer.next() {
        if token.kind == Kind::Regex && label >= token.start && label < token.end {
            let literal = &text[token.start..token.end];
            let pattern = &literal[1..literal.rfind('/').unwrap_or(literal.len()).max(1)];
            let reason = oxc_message.trim_start_matches("Invalid regular expression: ");
            let reason = match reason {
                "Unterminated capturing group" | "Unterminated group" => "Unterminated group",
                other => other,
            };
            return Some((token.start + 1, format!("Invalid regular expression: /{pattern}/: {reason}")));
        }
    }
    None
}
