use super::ident::{is_identifier_char, is_identifier_start};
use super::parser::{Fail, Parser, PResult};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Tt {
    Num, Regexp, String, Name, PrivateId, Eof,
    BracketL, BracketR, BraceL, BraceR, ParenL, ParenR, Comma, Semi, Colon, Dot, Question,
    QuestionDot, Arrow, Template, InvalidTemplate, Ellipsis, BackQuote, DollarBraceL,
    Eq, Assign, IncDec, Prefix, LogicalOr, LogicalAnd, BitwiseOr, BitwiseXor, BitwiseAnd,
    Equality, Relational, BitShift, PlusMin, Modulo, Star, Slash, Starstar, Coalesce,
    Break, Case, Catch, Continue, Debugger, Default, Do, Else, Finally, For, Function, If,
    Return, Switch, Throw, Try, Var, Const, While, With, New, This, Super, Class, Extends,
    Export, Import, Null, True, False, In, Instanceof, Typeof, Void, Delete,
}

impl Tt {
    pub(super) fn keyword(self) -> Option<&'static str> {
        use Tt::*;
        Some(match self {
            Break => "break", Case => "case", Catch => "catch", Continue => "continue",
            Debugger => "debugger", Default => "default", Do => "do", Else => "else",
            Finally => "finally", For => "for", Function => "function", If => "if",
            Return => "return", Switch => "switch", Throw => "throw", Try => "try", Var => "var",
            Const => "const", While => "while", With => "with", New => "new", This => "this",
            Super => "super", Class => "class", Extends => "extends", Export => "export",
            Import => "import", Null => "null", True => "true", False => "false", In => "in",
            Instanceof => "instanceof", Typeof => "typeof", Void => "void", Delete => "delete",
            _ => return None,
        })
    }

    pub(super) fn before_expr(self) -> bool {
        use Tt::*;
        matches!(self, BracketL | BraceL | ParenL | Comma | Semi | Colon | Question | Arrow | Ellipsis
            | DollarBraceL | Eq | Assign | Prefix | LogicalOr | LogicalAnd | BitwiseOr | BitwiseXor
            | BitwiseAnd | Equality | Relational | BitShift | PlusMin | Modulo | Star | Slash | Starstar
            | Coalesce | Case | Default | Do | Else | Return | Throw | New | Extends | In | Instanceof
            | Typeof | Void | Delete)
    }

    pub(super) fn starts_expr(self) -> bool {
        use Tt::*;
        matches!(self, Num | Regexp | String | Name | PrivateId | BracketL | BraceL | ParenL | BackQuote
            | DollarBraceL | IncDec | Prefix | PlusMin | Function | New | This | Super | Class | Import
            | Null | True | False | Typeof | Void | Delete)
    }

    pub(super) fn is_loop(self) -> bool { matches!(self, Tt::Do | Tt::For | Tt::While) }
    pub(super) fn is_assign(self) -> bool { matches!(self, Tt::Eq | Tt::Assign) }
    pub(super) fn prefix(self) -> bool { matches!(self, Tt::IncDec | Tt::Prefix | Tt::PlusMin | Tt::Typeof | Tt::Void | Tt::Delete) }
    pub(super) fn postfix(self) -> bool { self == Tt::IncDec }

    pub(super) fn binop(self) -> Option<u8> {
        use Tt::*;
        Some(match self {
            LogicalOr | Coalesce => 1, LogicalAnd => 2, BitwiseOr => 3, BitwiseXor => 4, BitwiseAnd => 5,
            Equality => 6, Relational | In | Instanceof => 7, BitShift => 8, PlusMin => 9,
            Modulo | Star | Slash => 10,
            _ => return None,
        })
    }
}

fn keyword_type(word: &str) -> Option<Tt> {
    use Tt::*;
    Some(match word {
        "break" => Break, "case" => Case, "catch" => Catch, "continue" => Continue,
        "debugger" => Debugger, "default" => Default, "do" => Do, "else" => Else,
        "finally" => Finally, "for" => For, "function" => Function, "if" => If, "return" => Return,
        "switch" => Switch, "throw" => Throw, "try" => Try, "var" => Var, "const" => Const,
        "while" => While, "with" => With, "new" => New, "this" => This, "super" => Super,
        "class" => Class, "extends" => Extends, "export" => Export, "import" => Import,
        "null" => Null, "true" => True, "false" => False, "in" => In, "instanceof" => Instanceof,
        "typeof" => Typeof, "void" => Void, "delete" => Delete,
        _ => return None,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Ctx { BStat, BExpr, BTmpl, PStat, PExpr, QTmpl, FStat, FExpr, FExprGen, FGen }

impl Ctx {
    fn is_expr(self) -> bool { matches!(self, Ctx::BExpr | Ctx::PExpr | Ctx::QTmpl | Ctx::FExpr | Ctx::FExprGen) }
    pub(super) fn is_function(self) -> bool { matches!(self, Ctx::FStat | Ctx::FExpr | Ctx::FExprGen | Ctx::FGen) }
    fn generator(self) -> bool { matches!(self, Ctx::FExprGen | Ctx::FGen) }
}

pub(super) fn is_new_line(code: u32) -> bool { matches!(code, 10 | 13 | 0x2028 | 0x2029) }

fn is_js_space(code: u16) -> bool {
    matches!(code, 9..=13 | 32 | 0xa0 | 0x1680 | 0x2000..=0x200a | 0x2028 | 0x2029 | 0x202f | 0x205f | 0x3000 | 0xfeff)
}

pub(super) fn contains_line_break(text: &[u16]) -> bool {
    text.iter().any(|&c| is_new_line(c as u32))
}

pub(super) fn next_line_break(input: &[u16], from: usize, end: usize) -> Option<usize> {
    for i in from..end.min(input.len()) {
        let next = input[i] as u32;
        if is_new_line(next) {
            return Some(if i + 1 < end && next == 13 && input.get(i + 1) == Some(&10) { i + 2 } else { i + 1 });
        }
    }
    None
}

pub(super) fn line_info(input: &[u16], offset: usize) -> (usize, usize) {
    let mut line = 1;
    let mut cur = 0;
    loop {
        match next_line_break(input, cur, offset) {
            None => return (line, offset - cur),
            Some(next) => { line += 1; cur = next; }
        }
    }
}

pub(super) fn skip_white_space(input: &[u16], mut pos: usize) -> usize {
    loop {
        match input.get(pos) {
            Some(&c) if is_js_space(c) => pos += 1,
            Some(&47) if input.get(pos + 1) == Some(&47) => {
                pos += 2;
                while input.get(pos).is_some_and(|&c| !is_new_line(c as u32)) { pos += 1; }
            }
            Some(&47) if input.get(pos + 1) == Some(&42) => {
                match find(input, &[42, 47], pos + 2) {
                    Some(end) => pos = end + 2,
                    None => return pos,
                }
            }
            _ => return pos,
        }
    }
}

pub(super) fn find(input: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if from > input.len() { return None; }
    input[from..].windows(needle.len()).position(|w| w == needle).map(|i| i + from)
}

pub(super) fn code_point_to_string(code: u32) -> String {
    char::from_u32(code).map(String::from).unwrap_or_else(|| String::from_utf16_lossy(&[code as u16]))
}

fn push_code_point(out: &mut Vec<u16>, code: u32) {
    if code <= 0xffff {
        out.push(code as u16);
    } else {
        let code = code - 0x10000;
        out.push(((code >> 10) + 0xd800) as u16);
        out.push(((code & 1023) + 0xdc00) as u16);
    }
}

impl Parser {
    pub(super) fn code(&self, pos: usize) -> Option<u32> { self.input.get(pos).map(|&c| c as u32) }

    pub(super) fn full_char_code_at(&self, pos: usize) -> Option<u32> {
        let code = self.code(pos)?;
        if code <= 0xd7ff || code >= 0xdc00 { return Some(code); }
        match self.code(pos + 1) {
            Some(next) if !(next <= 0xdbff || next >= 0xe000) => Some((code << 10) + next - 0x35fdc00),
            _ => Some(code),
        }
    }

    pub(super) fn raise<T>(&self, pos: usize, message: impl Into<String>) -> PResult<T> {
        Err(Fail::Raise { pos, message: message.into() })
    }

    pub(super) fn unexpected<T>(&self, pos: Option<usize>) -> PResult<T> {
        self.raise(pos.unwrap_or(self.start), "Unexpected token")
    }

    pub(super) fn cur_context(&self) -> Option<Ctx> { self.context.last().copied() }

    pub(super) fn next(&mut self, ignore_escape_in_keyword: bool) -> PResult<()> {
        if !ignore_escape_in_keyword && self.contains_esc {
            if let Some(keyword) = self.ty.keyword() {
                return self.raise(self.start, format!("Escape sequence in keyword {keyword}"));
            }
        }
        self.last_tok_end = self.end;
        self.last_tok_start = self.start;
        self.next_token()
    }

    pub(super) fn next_token(&mut self) -> PResult<()> {
        let cur = self.cur_context();
        if cur != Some(Ctx::QTmpl) { self.skip_space()?; }
        self.start = self.pos;
        if self.pos >= self.input.len() { return self.finish_token(Tt::Eof); }
        if cur == Some(Ctx::QTmpl) { return self.try_read_template_token(); }
        let code = self.full_char_code_at(self.pos);
        self.read_token(code)
    }

    fn read_token(&mut self, code: Option<u32>) -> PResult<()> {
        if code.is_some_and(|c| is_identifier_start(c, true) || c == 92) { return self.read_word(); }
        self.get_token_from_code(code.unwrap_or(0))
    }

    fn skip_block_comment(&mut self) -> PResult<()> {
        self.pos += 2;
        match find(&self.input, &[42, 47], self.pos) {
            None => self.raise(self.pos - 2, "Unterminated comment"),
            Some(end) => { self.pos = end + 2; Ok(()) }
        }
    }

    pub(super) fn skip_line_comment(&mut self, start_skip: usize) {
        self.pos += start_skip;
        while self.pos < self.input.len() && !is_new_line(self.input[self.pos] as u32) { self.pos += 1; }
    }

    fn skip_space(&mut self) -> PResult<()> {
        while self.pos < self.input.len() {
            let ch = self.input[self.pos] as u32;
            match ch {
                32 | 160 => self.pos += 1,
                13 => {
                    if self.code(self.pos + 1) == Some(10) { self.pos += 1; }
                    self.pos += 1;
                }
                10 | 8232 | 8233 => self.pos += 1,
                47 => match self.code(self.pos + 1) {
                    Some(42) => self.skip_block_comment()?,
                    Some(47) => self.skip_line_comment(2),
                    _ => break,
                },
                _ => {
                    if ch > 8 && ch < 14 || ch >= 5760 && matches!(ch, 0x1680 | 0x2000..=0x200a | 0x202f | 0x205f | 0x3000 | 0xfeff) {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn finish_token(&mut self, ty: Tt) -> PResult<()> {
        self.finish_value(ty, String::new())
    }

    fn finish_value(&mut self, ty: Tt, value: String) -> PResult<()> {
        self.end = self.pos;
        let prev = self.ty;
        self.ty = ty;
        self.value = value;
        self.update_context(prev);
        Ok(())
    }

    fn update_context(&mut self, prev: Tt) {
        let ty = self.ty;
        if ty.keyword().is_some() && prev == Tt::Dot {
            self.expr_allowed = false;
            return;
        }
        match ty {
            Tt::ParenR | Tt::BraceR => {
                if self.context.len() == 1 {
                    self.expr_allowed = true;
                    return;
                }
                let mut out = self.context.pop().unwrap_or(Ctx::BStat);
                if out == Ctx::BStat && self.cur_context().is_some_and(Ctx::is_function) {
                    out = self.context.pop().unwrap_or(Ctx::BStat);
                }
                self.expr_allowed = !out.is_expr();
            }
            Tt::BraceL => {
                let ctx = if self.brace_is_block(prev) { Ctx::BStat } else { Ctx::BExpr };
                self.context.push(ctx);
                self.expr_allowed = true;
            }
            Tt::DollarBraceL => {
                self.context.push(Ctx::BTmpl);
                self.expr_allowed = true;
            }
            Tt::ParenL => {
                let statement = matches!(prev, Tt::If | Tt::For | Tt::With | Tt::While);
                self.context.push(if statement { Ctx::PStat } else { Ctx::PExpr });
                self.expr_allowed = true;
            }
            Tt::IncDec => {}
            Tt::Function | Tt::Class => {
                let cur = self.cur_context();
                if prev.before_expr() && prev != Tt::Else
                    && !(prev == Tt::Semi && cur != Some(Ctx::PStat))
                    && !(prev == Tt::Return && contains_line_break(&self.input[self.last_tok_end..self.start]))
                    && !(matches!(prev, Tt::Colon | Tt::BraceL) && cur == Some(Ctx::BStat)) {
                    self.context.push(Ctx::FExpr);
                } else {
                    self.context.push(Ctx::FStat);
                }
                self.expr_allowed = false;
            }
            Tt::Colon => {
                if self.cur_context().is_some_and(Ctx::is_function) { self.context.pop(); }
                self.expr_allowed = true;
            }
            Tt::BackQuote => {
                if self.cur_context() == Some(Ctx::QTmpl) { self.context.pop(); } else { self.context.push(Ctx::QTmpl); }
                self.expr_allowed = false;
            }
            Tt::Star => {
                if prev == Tt::Function {
                    if let Some(last) = self.context.last_mut() {
                        *last = if *last == Ctx::FExpr { Ctx::FExprGen } else { Ctx::FGen };
                    }
                }
                self.expr_allowed = true;
            }
            Tt::Name => {
                let mut allowed = false;
                if prev != Tt::Dot && (self.value == "of" && !self.expr_allowed || self.value == "yield" && self.in_generator_context()) {
                    allowed = true;
                }
                self.expr_allowed = allowed;
            }
            _ => self.expr_allowed = ty.before_expr(),
        }
    }

    fn brace_is_block(&self, prev: Tt) -> bool {
        let parent = self.cur_context();
        if matches!(parent, Some(Ctx::FExpr | Ctx::FStat)) { return true; }
        if prev == Tt::Colon && matches!(parent, Some(Ctx::BStat | Ctx::BExpr)) {
            return !parent.is_some_and(Ctx::is_expr);
        }
        if prev == Tt::Return || prev == Tt::Name && self.expr_allowed {
            return contains_line_break(&self.input[self.last_tok_end..self.start]);
        }
        if matches!(prev, Tt::Else | Tt::Semi | Tt::Eof | Tt::ParenR | Tt::Arrow) { return true; }
        if prev == Tt::BraceL { return parent == Some(Ctx::BStat); }
        if matches!(prev, Tt::Var | Tt::Const | Tt::Name) { return false; }
        !self.expr_allowed
    }

    fn in_generator_context(&self) -> bool {
        for ctx in self.context.iter().skip(1).rev() {
            if ctx.is_function() { return ctx.generator(); }
        }
        false
    }

    pub(super) fn override_context(&mut self, ctx: Ctx) {
        if let Some(last) = self.context.last_mut() { *last = ctx; }
    }

    fn finish_op(&mut self, ty: Tt, size: usize) -> PResult<()> {
        let end = (self.pos + size).min(self.input.len());
        let text = String::from_utf16_lossy(&self.input[self.pos..end]);
        self.pos += size;
        self.finish_value(ty, text)
    }

    fn get_token_from_code(&mut self, code: u32) -> PResult<()> {
        let next = self.code(self.pos + 1);
        match code {
            46 => {
                if next.is_some_and(|n| (48..=57).contains(&n)) { return self.read_number(true); }
                if next == Some(46) && self.code(self.pos + 2) == Some(46) {
                    self.pos += 3;
                    return self.finish_token(Tt::Ellipsis);
                }
                self.pos += 1;
                self.finish_token(Tt::Dot)
            }
            40 => { self.pos += 1; self.finish_token(Tt::ParenL) }
            41 => { self.pos += 1; self.finish_token(Tt::ParenR) }
            59 => { self.pos += 1; self.finish_token(Tt::Semi) }
            44 => { self.pos += 1; self.finish_token(Tt::Comma) }
            91 => { self.pos += 1; self.finish_token(Tt::BracketL) }
            93 => { self.pos += 1; self.finish_token(Tt::BracketR) }
            123 => { self.pos += 1; self.finish_token(Tt::BraceL) }
            125 => { self.pos += 1; self.finish_token(Tt::BraceR) }
            58 => { self.pos += 1; self.finish_token(Tt::Colon) }
            96 => { self.pos += 1; self.finish_token(Tt::BackQuote) }
            48 if matches!(next, Some(120 | 88)) => self.read_radix_number(16),
            48 if matches!(next, Some(111 | 79)) => self.read_radix_number(8),
            48 if matches!(next, Some(98 | 66)) => self.read_radix_number(2),
            48..=57 => self.read_number(false),
            34 | 39 => self.read_string(code),
            47 => {
                if self.expr_allowed {
                    self.pos += 1;
                    return self.read_regexp();
                }
                if next == Some(61) { return self.finish_op(Tt::Assign, 2); }
                self.finish_op(Tt::Slash, 1)
            }
            37 | 42 => {
                let mut size = 1;
                let mut ty = if code == 42 { Tt::Star } else { Tt::Modulo };
                let mut next = next;
                if code == 42 && next == Some(42) {
                    size += 1;
                    ty = Tt::Starstar;
                    next = self.code(self.pos + 2);
                }
                if next == Some(61) { return self.finish_op(Tt::Assign, size + 1); }
                self.finish_op(ty, size)
            }
            124 | 38 => {
                if next == Some(code) {
                    if self.code(self.pos + 2) == Some(61) { return self.finish_op(Tt::Assign, 3); }
                    return self.finish_op(if code == 124 { Tt::LogicalOr } else { Tt::LogicalAnd }, 2);
                }
                if next == Some(61) { return self.finish_op(Tt::Assign, 2); }
                self.finish_op(if code == 124 { Tt::BitwiseOr } else { Tt::BitwiseAnd }, 1)
            }
            94 => {
                if next == Some(61) { return self.finish_op(Tt::Assign, 2); }
                self.finish_op(Tt::BitwiseXor, 1)
            }
            43 | 45 => {
                if next == Some(code) { return self.finish_op(Tt::IncDec, 2); }
                if next == Some(61) { return self.finish_op(Tt::Assign, 2); }
                self.finish_op(Tt::PlusMin, 1)
            }
            60 | 62 => {
                let mut size = 1;
                if next == Some(code) {
                    size = if code == 62 && self.code(self.pos + 2) == Some(62) { 3 } else { 2 };
                    if self.code(self.pos + size) == Some(61) { return self.finish_op(Tt::Assign, size + 1); }
                    return self.finish_op(Tt::BitShift, size);
                }
                if next == Some(61) { size = 2; }
                self.finish_op(Tt::Relational, size)
            }
            61 | 33 => {
                if next == Some(61) {
                    let size = if self.code(self.pos + 2) == Some(61) { 3 } else { 2 };
                    return self.finish_op(Tt::Equality, size);
                }
                if code == 61 && next == Some(62) {
                    self.pos += 2;
                    return self.finish_token(Tt::Arrow);
                }
                self.finish_op(if code == 61 { Tt::Eq } else { Tt::Prefix }, 1)
            }
            63 => {
                if next == Some(46) {
                    // NaN (the end of input) is neither below '0' nor above '9'.
                    if self.code(self.pos + 2).is_some_and(|n| !(48..=57).contains(&n)) { return self.finish_op(Tt::QuestionDot, 2); }
                }
                if next == Some(63) {
                    if self.code(self.pos + 2) == Some(61) { return self.finish_op(Tt::Assign, 3); }
                    return self.finish_op(Tt::Coalesce, 2);
                }
                self.finish_op(Tt::Question, 1)
            }
            126 => self.finish_op(Tt::Prefix, 1),
            35 => {
                self.pos += 1;
                let code = self.full_char_code_at(self.pos);
                if code.is_some_and(|c| is_identifier_start(c, true) || c == 92) {
                    let word = self.read_word1()?;
                    return self.finish_value(Tt::PrivateId, word);
                }
                let shown = code.map(code_point_to_string).unwrap_or_else(|| "\u{10000}".to_owned());
                self.raise(self.pos, format!("Unexpected character '{shown}'"))
            }
            _ => self.raise(self.pos, format!("Unexpected character '{}'", code_point_to_string(code))),
        }
    }

    pub(super) fn read_regexp(&mut self) -> PResult<()> {
        let mut escaped = false;
        let mut in_class = false;
        let start = self.pos;
        loop {
            if self.pos >= self.input.len() { return self.raise(start, "Unterminated regular expression"); }
            let ch = self.input[self.pos];
            if is_new_line(ch as u32) { return self.raise(start, "Unterminated regular expression"); }
            if !escaped {
                if ch == 91 { in_class = true; }
                else if ch == 93 && in_class { in_class = false; }
                else if ch == 47 && !in_class { break; }
                escaped = ch == 92;
            } else {
                escaped = false;
            }
            self.pos += 1;
        }
        let pattern_end = self.pos;
        self.pos += 1;
        let flags_start = self.pos;
        self.read_word1()?;
        if self.contains_esc { return self.unexpected(Some(flags_start)); }
        let pattern = &self.input[start..pattern_end];
        let flags = &self.input[flags_start..self.pos];
        match super::regexp::validate(pattern, flags, self.regexp_room()) {
            Ok(()) => {}
            Err(super::regexp::Invalid::Syntax(message)) => return self.raise(start, message),
            Err(super::regexp::Invalid::TooDeep) => return Err(Fail::Overflow),
        }
        self.finish_token(Tt::Regexp)
    }

    fn read_int(&mut self, radix: u32, len: Option<i64>, maybe_legacy_octal: bool) -> PResult<Option<()>> {
        let allow_separators = len.is_none();
        let is_legacy_octal = maybe_legacy_octal && self.code(self.pos) == Some(48);
        let start = self.pos;
        let mut last_code = 0u32;
        let limit = len.unwrap_or(i64::MAX);
        let mut i = 0i64;
        while i < limit {
            let code = self.code(self.pos);
            if allow_separators && code == Some(95) {
                if is_legacy_octal { return self.raise(self.pos, "Numeric separator is not allowed in legacy octal numeric literals"); }
                if last_code == 95 { return self.raise(self.pos, "Numeric separator must be exactly one underscore"); }
                if i == 0 { return self.raise(self.pos, "Numeric separator is not allowed at the first of digits"); }
                last_code = 95;
                i += 1;
                self.pos += 1;
                continue;
            }
            let val = match code {
                Some(c) if c >= 97 => c - 97 + 10,
                Some(c) if c >= 65 => c - 65 + 10,
                Some(c) if (48..=57).contains(&c) => c - 48,
                _ => u32::MAX,
            };
            if val >= radix { break; }
            last_code = code.unwrap_or(0);
            i += 1;
            self.pos += 1;
        }
        if allow_separators && last_code == 95 { return self.raise(self.pos - 1, "Numeric separator is not allowed at the last of digits"); }
        if self.pos == start || len.is_some_and(|len| self.pos as i64 - start as i64 != len) { return Ok(None); }
        Ok(Some(()))
    }

    fn read_radix_number(&mut self, radix: u32) -> PResult<()> {
        self.pos += 2;
        if self.read_int(radix, None, false)?.is_none() {
            return self.raise(self.start + 2, format!("Expected number in radix {radix}"));
        }
        if self.code(self.pos) == Some(110) {
            self.pos += 1;
        } else if self.full_char_code_at(self.pos).is_some_and(|c| is_identifier_start(c, true)) {
            return self.raise(self.pos, "Identifier directly after number");
        }
        self.finish_token(Tt::Num)
    }

    fn read_number(&mut self, starts_with_dot: bool) -> PResult<()> {
        let start = self.pos;
        if !starts_with_dot && self.read_int(10, None, true)?.is_none() { return self.raise(start, "Invalid number"); }
        let mut octal = self.pos - start >= 2 && self.code(start) == Some(48);
        if octal { return self.raise(start, "Invalid number"); }
        let mut next = self.code(self.pos);
        if !octal && !starts_with_dot && next == Some(110) {
            self.pos += 1;
            if self.full_char_code_at(self.pos).is_some_and(|c| is_identifier_start(c, true)) {
                return self.raise(self.pos, "Identifier directly after number");
            }
            return self.finish_token(Tt::Num);
        }
        if octal && self.input[start..self.pos].iter().any(|&c| c == 56 || c == 57) { octal = false; }
        if next == Some(46) && !octal {
            self.pos += 1;
            self.read_int(10, None, false)?;
            next = self.code(self.pos);
        }
        if matches!(next, Some(69 | 101)) && !octal {
            self.pos += 1;
            next = self.code(self.pos);
            if matches!(next, Some(43 | 45)) { self.pos += 1; }
            if self.read_int(10, None, false)?.is_none() { return self.raise(start, "Invalid number"); }
        }
        if self.full_char_code_at(self.pos).is_some_and(|c| is_identifier_start(c, true)) {
            return self.raise(self.pos, "Identifier directly after number");
        }
        self.finish_token(Tt::Num)
    }

    fn read_code_point(&mut self) -> PResult<u32> {
        if self.code(self.pos) == Some(123) {
            self.pos += 1;
            let code_pos = self.pos;
            let len = match find(&self.input, &[125], self.pos) {
                Some(close) => close as i64 - self.pos as i64,
                None => -1 - self.pos as i64,
            };
            let code = self.read_hex_char(len)?;
            self.pos += 1;
            if code > 0x10ffff { return self.invalid_string_token(code_pos, "Code point out of bounds"); }
            Ok(code)
        } else {
            self.read_hex_char(4)
        }
    }

    fn read_string(&mut self, quote: u32) -> PResult<()> {
        let mut out: Vec<u16> = Vec::new();
        self.pos += 1;
        let mut chunk_start = self.pos;
        loop {
            if self.pos >= self.input.len() { return self.raise(self.start, "Unterminated string constant"); }
            let ch = self.input[self.pos] as u32;
            if ch == quote { break; }
            if ch == 92 {
                out.extend_from_slice(&self.input[chunk_start..self.pos]);
                self.read_escaped_char(false, &mut out)?;
                chunk_start = self.pos;
            } else if ch == 0x2028 || ch == 0x2029 {
                self.pos += 1;
            } else {
                if is_new_line(ch) { return self.raise(self.start, "Unterminated string constant"); }
                self.pos += 1;
            }
        }
        out.extend_from_slice(&self.input[chunk_start..self.pos]);
        self.pos += 1;
        self.str_value = out;
        self.finish_token(Tt::String)
    }

    fn try_read_template_token(&mut self) -> PResult<()> {
        self.in_template_element = true;
        let result = match self.read_tmpl_token() {
            Err(Fail::InvalidTemplateEscape) => self.read_invalid_template_token(),
            other => other,
        };
        self.in_template_element = false;
        result
    }

    pub(super) fn invalid_string_token<T>(&self, pos: usize, message: &str) -> PResult<T> {
        if self.in_template_element { Err(Fail::InvalidTemplateEscape) } else { self.raise(pos, message) }
    }

    fn read_tmpl_token(&mut self) -> PResult<()> {
        let mut scratch = Vec::new();
        loop {
            if self.pos >= self.input.len() { return self.raise(self.start, "Unterminated template"); }
            let ch = self.input[self.pos] as u32;
            if ch == 96 || ch == 36 && self.code(self.pos + 1) == Some(123) {
                if self.pos == self.start && matches!(self.ty, Tt::Template | Tt::InvalidTemplate) {
                    if ch == 36 {
                        self.pos += 2;
                        return self.finish_token(Tt::DollarBraceL);
                    }
                    self.pos += 1;
                    return self.finish_token(Tt::BackQuote);
                }
                return self.finish_token(Tt::Template);
            }
            if ch == 92 {
                scratch.clear();
                self.read_escaped_char(true, &mut scratch)?;
            } else if is_new_line(ch) {
                self.pos += 1;
                if ch == 13 && self.code(self.pos) == Some(10) { self.pos += 1; }
            } else {
                self.pos += 1;
            }
        }
    }

    fn read_invalid_template_token(&mut self) -> PResult<()> {
        while self.pos < self.input.len() {
            match self.input[self.pos] {
                92 => self.pos += 1,
                36 if self.code(self.pos + 1) == Some(123) => return self.finish_token(Tt::InvalidTemplate),
                96 => return self.finish_token(Tt::InvalidTemplate),
                13 if self.code(self.pos + 1) == Some(10) => self.pos += 1,
                _ => {}
            }
            self.pos += 1;
        }
        self.raise(self.start, "Unterminated template")
    }

    fn read_escaped_char(&mut self, in_template: bool, out: &mut Vec<u16>) -> PResult<()> {
        self.pos += 1;
        let ch = self.code(self.pos);
        self.pos += 1;
        match ch {
            Some(110) => out.push(10),
            Some(114) => out.push(13),
            Some(120) => { let code = self.read_hex_char(2)?; out.push(code as u16); }
            Some(117) => { let code = self.read_code_point()?; push_code_point(out, code); }
            Some(116) => out.push(9),
            Some(98) => out.push(8),
            Some(118) => out.push(11),
            Some(102) => out.push(12),
            Some(13) => { if self.code(self.pos) == Some(10) { self.pos += 1; } }
            Some(10) => {}
            Some(56 | 57) => {
                return self.invalid_string_token(self.pos - 1, "Invalid escape sequence");
            }
            Some(c) if (48..=55).contains(&c) => {
                let mut len = 0;
                while len < 3 && self.code(self.pos - 1 + len).is_some_and(|d| (48..=55).contains(&d)) { len += 1; }
                let digits = &self.input[self.pos - 1..self.pos - 1 + len];
                let mut octal = digits.iter().fold(0u32, |acc, &d| acc * 8 + (d as u32 - 48));
                if octal > 255 {
                    len -= 1;
                    octal /= 8;
                }
                let only_zero = len == 1 && self.input[self.pos - 1] == 48;
                self.pos += len - 1;
                let next = self.code(self.pos);
                if !only_zero || next == Some(56) || next == Some(57) {
                    let message = if in_template { "Octal literal in template string" } else { "Octal literal in strict mode" };
                    return self.invalid_string_token(self.pos - 1 - len, message);
                }
                out.push(octal as u16);
            }
            Some(c) if is_new_line(c) => {}
            Some(c) => out.push(c as u16),
            None => out.push(0),
        }
        Ok(())
    }

    fn read_hex_char(&mut self, len: i64) -> PResult<u32> {
        let code_pos = self.pos;
        let start = self.pos;
        if self.read_int(16, Some(len), false)?.is_none() {
            return self.invalid_string_token(code_pos, "Bad character escape sequence");
        }
        let digits = &self.input[start..self.pos];
        let mut value: u64 = 0;
        for &d in digits {
            let d = d as u32;
            let v = if d >= 97 { d - 87 } else if d >= 65 { d - 55 } else { d - 48 } as u64;
            value = value.saturating_mul(16).saturating_add(v);
        }
        Ok(value.min(u32::MAX as u64) as u32)
    }

    pub(super) fn read_word1(&mut self) -> PResult<String> {
        self.contains_esc = false;
        let mut word: Vec<u16> = Vec::new();
        let mut first = true;
        let mut chunk_start = self.pos;
        while self.pos < self.input.len() {
            let ch = self.full_char_code_at(self.pos).unwrap_or(0);
            if is_identifier_char(ch, true) {
                self.pos += if ch <= 0xffff { 1 } else { 2 };
            } else if ch == 92 {
                self.contains_esc = true;
                word.extend_from_slice(&self.input[chunk_start..self.pos]);
                let esc_start = self.pos;
                self.pos += 1;
                if self.code(self.pos) != Some(117) {
                    return self.invalid_string_token(self.pos, "Expecting Unicode escape sequence \\uXXXX");
                }
                self.pos += 1;
                let esc = self.read_code_point()?;
                let valid = if first { is_identifier_start(esc, true) } else { is_identifier_char(esc, true) };
                if !valid { return self.invalid_string_token(esc_start, "Invalid Unicode escape"); }
                push_code_point(&mut word, esc);
                chunk_start = self.pos;
            } else {
                break;
            }
            first = false;
        }
        word.extend_from_slice(&self.input[chunk_start..self.pos]);
        Ok(String::from_utf16_lossy(&word))
    }

    fn read_word(&mut self) -> PResult<()> {
        let word = self.read_word1()?;
        let ty = keyword_type(&word).unwrap_or(Tt::Name);
        self.finish_value(ty, word)
    }
}
