const DEPTH_LIMIT: usize = 2_000;

const OPEN_BRACE: u8 = 1;
const CLOSE_BRACE: u8 = 2;
const OPEN_BRACKET: u8 = 3;
const CLOSE_BRACKET: u8 = 4;
const COMMA: u8 = 5;
const COLON: u8 = 6;
const NULL: u8 = 7;
const NUMBER: u8 = 11;
const LINE_COMMENT: u8 = 12;
const BLOCK_COMMENT: u8 = 13;
const UNKNOWN: u8 = 14;
const EOF: u8 = 15;

pub(crate) fn first_error(text: &str) -> Option<(usize, usize)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut walker = Walker { scanner: Scanner::new(text.encode_utf16().collect()), depth: 0 };
    match walker.walk() {
        Err(Stop::Fault(line, column)) => Some((line + 1, column + 1)),
        Err(Stop::TooDeep) | Ok(()) => None,
    }
}

const PAST_END: u32 = u32::MAX;

fn is_digit(code: u32) -> bool {
    (48..=57).contains(&code)
}

fn hex_value(code: u32) -> i64 {
    if is_digit(code) {
        return i64::from(code) - 48;
    }
    let letter = i64::from(code | 32) - 97;
    if (0..6).contains(&letter) { letter + 10 } else { -1 }
}

fn known_escape(code: u32) -> bool {
    matches!(code, 34 | 92 | 47 | 98 | 102 | 110 | 114 | 116)
}

fn is_comment(token: u8) -> bool {
    token == LINE_COMMENT || token == BLOCK_COMMENT
}

struct Scanner {
    text: Vec<u16>,
    position: usize,
    token: u8,
    offset: usize,
    error: u8,
    line: usize,
    line_start: usize,
    token_line: usize,
    token_line_start: usize,
}

impl Scanner {
    fn new(text: Vec<u16>) -> Scanner {
        Scanner { text, position: 0, token: UNKNOWN, offset: 0, error: 0, line: 0, line_start: 0, token_line: 0, token_line_start: 0 }
    }

    fn at(&self, index: usize) -> u32 {
        self.text.get(index).map_or(PAST_END, |unit| u32::from(*unit))
    }

    fn starts_with(&self, word: &str, at: usize) -> bool {
        word.encode_utf16().enumerate().all(|(index, unit)| self.text.get(at + index) == Some(&unit))
    }

    fn skip_whitespace(&mut self) {
        let mut at = self.position;
        loop {
            match self.at(at) {
                32 | 9 => at += 1,
                10 | 13 => at = self.pass_line_break(at),
                _ => {
                    self.position = at;
                    return;
                }
            }
        }
    }

    fn pass_line_break(&mut self, at: usize) -> usize {
        let crlf = self.at(at) == 13 && self.at(at + 1) == 10;
        self.line += 1;
        self.line_start = at + if crlf { 2 } else { 1 };
        self.line_start
    }

    fn scan(&mut self) -> u8 {
        self.error = 0;
        self.token_line = self.line;
        self.token_line_start = self.line_start;
        let at = self.position;
        if at >= self.text.len() {
            self.offset = self.text.len();
            self.token = EOF;
            return EOF;
        }
        self.offset = at;
        self.position = at + 1;
        let code = self.at(at);
        self.token = match code {
            34 => {
                self.scan_string();
                10
            }
            44 => COMMA,
            58 => COLON,
            123 => OPEN_BRACE,
            125 => CLOSE_BRACE,
            91 => OPEN_BRACKET,
            93 => CLOSE_BRACKET,
            47 => self.scan_comment(),
            _ if is_digit(code) => {
                self.scan_number(at);
                NUMBER
            }
            45 if is_digit(self.at(at + 1)) => {
                self.scan_number(at + 1);
                NUMBER
            }
            45 => UNKNOWN,
            _ => self.scan_word(),
        };
        self.token
    }

    fn scan_string(&mut self) {
        let length = self.text.len();
        let mut at = self.position;
        while at < length {
            let code = self.at(at);
            if code == 34 {
                self.position = at + 1;
                return;
            }
            if code == 92 {
                at += 1;
                let escaped = self.at(at);
                if escaped == 117 {
                    let end = at + 4;
                    while at < end && hex_value(self.at(at + 1)) >= 0 {
                        at += 1;
                    }
                    if at < end {
                        self.error = 4;
                    }
                } else if !known_escape(escaped) {
                    self.error = 5;
                }
            } else if code < 32 {
                if code == 10 || code == 13 {
                    break;
                }
                self.error = 6;
            }
            at += 1;
        }
        self.error = 2;
        self.position = at.min(length);
    }

    fn pass_digits(&self, from: usize) -> usize {
        let mut at = from;
        while is_digit(self.at(at)) {
            at += 1;
        }
        at
    }

    fn scan_number(&mut self, from: usize) {
        let mut at = if self.at(from) == 48 { from + 1 } else { self.pass_digits(from) };
        if self.at(at) == 46 {
            let fraction = at + 1;
            at = self.pass_digits(fraction);
            if at == fraction {
                self.error = 3;
                self.position = at;
                return;
            }
        }
        self.position = at;
        if self.at(at) | 32 == 101 {
            let sign = self.at(at + 1);
            let digits = at + if sign == 43 || sign == 45 { 2 } else { 1 };
            self.position = self.pass_digits(digits);
            if self.position == digits {
                self.error = 3;
            }
        }
    }

    fn scan_comment(&mut self) -> u8 {
        let length = self.text.len();
        let kind = self.at(self.position);
        let mut at = self.position + 1;
        if kind == 47 {
            while at < length && !matches!(self.at(at), 10 | 13) {
                at += 1;
            }
            self.position = at;
            return LINE_COMMENT;
        }
        if kind != 42 {
            return UNKNOWN;
        }
        let close = self.text.get(at..).and_then(|rest| rest.windows(2).position(|pair| pair == [42, 47])).map(|found| at + found);
        let end = close.map_or(length - 1, |found| found + 2);
        while at < end {
            at = if matches!(self.at(at), 10 | 13) { self.pass_line_break(at) } else { at + 1 };
        }
        if close.is_none() {
            self.error = 1;
            at += 1;
        }
        self.position = at;
        BLOCK_COMMENT
    }

    fn scan_word(&mut self) -> u8 {
        let start = self.offset;
        let mut at = self.position;
        while at < self.text.len() && !matches!(self.at(at), 32 | 9 | 10 | 13 | 34 | 44 | 58 | 47 | 123 | 125 | 91 | 93) {
            at += 1;
        }
        self.position = at;
        match at - start {
            4 if self.starts_with("true", start) => 8,
            4 if self.starts_with("null", start) => NULL,
            5 if self.starts_with("false", start) => 9,
            _ => UNKNOWN,
        }
    }
}

enum Stop {
    Fault(usize, usize),
    TooDeep,
}

struct Walker {
    scanner: Scanner,
    depth: usize,
}

impl Walker {
    fn fault(&self) -> Stop {
        Stop::Fault(self.scanner.token_line, self.scanner.offset - self.scanner.token_line_start)
    }

    fn walk(&mut self) -> Result<(), Stop> {
        self.next()?;
        if !self.walk_value()? || self.scanner.token != EOF {
            return Err(self.fault());
        }
        Ok(())
    }

    fn next(&mut self) -> Result<u8, Stop> {
        self.scanner.skip_whitespace();
        let token = self.scanner.scan();
        if is_comment(token) || self.scanner.error != 0 || token == UNKNOWN {
            return Err(self.fault());
        }
        Ok(token)
    }

    fn walk_value(&mut self) -> Result<bool, Stop> {
        let token = self.scanner.token;
        if (NULL..=NUMBER).contains(&token) {
            self.next()?;
            return Ok(true);
        }
        let object = token == OPEN_BRACE;
        if !object && token != OPEN_BRACKET {
            return Ok(false);
        }
        self.depth += 1;
        if self.depth > DEPTH_LIMIT {
            return Err(Stop::TooDeep);
        }
        let close = if object { CLOSE_BRACE } else { CLOSE_BRACKET };
        self.next()?;
        let mut first = true;
        while self.scanner.token != close && self.scanner.token != EOF {
            if self.scanner.token == COMMA {
                if first {
                    return Err(self.fault());
                }
                // Trailing commas are not allowed, so the walk goes on to
                // the member after the comma whatever comes next.
                self.next()?;
            } else if !first {
                return Err(self.fault());
            }
            let walked = if object { self.walk_property()? } else { self.walk_value()? };
            if !walked {
                return Err(self.fault());
            }
            first = false;
        }
        self.depth -= 1;
        if self.scanner.token == close {
            self.next()?;
        } else {
            return Err(self.fault());
        }
        Ok(true)
    }

    fn walk_property(&mut self) -> Result<bool, Stop> {
        if self.scanner.token != 10 {
            return Err(self.fault());
        }
        if self.next()? != COLON {
            return Err(self.fault());
        }
        self.next()?;
        if !self.walk_value()? {
            return Err(self.fault());
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::first_error;

    #[test]
    fn valid_json_has_no_position() {
        assert_eq!(first_error(r#"{"mcpServers": {"a": {"command": "x", "args": [1, -2.5e3, true, null]}}}"#), None);
        assert_eq!(first_error("\u{feff}{}"), None);
    }

    #[test]
    fn the_first_faulty_token_is_named_by_line_and_column() {
        assert_eq!(first_error(r#"{"a": 1,}"#), Some((1, 9)));
        assert_eq!(first_error("{\n  // note\n  \"a\": 1\n}"), Some((2, 3)));
        assert_eq!(first_error("{\r\n\"a\": 1\r\n\"b\": 2}"), Some((3, 1)));
        assert_eq!(first_error(""), Some((1, 1)));
        assert_eq!(first_error("{\"a\": \"open\n}"), Some((1, 7)));
        assert_eq!(first_error("{} x"), Some((1, 4)));
    }

    #[test]
    fn the_column_counts_utf16_units_after_a_dropped_byte_order_mark() {
        assert_eq!(first_error("\u{feff}{\"\u{e9}\u{1f600}\": x}"), Some((1, 9)));
    }

    #[test]
    fn a_block_comment_reports_the_line_it_opens_on() {
        assert_eq!(first_error("{\n\"a\": 1, /* multi\nline */ \"b\": 2}"), Some((2, 9)));
    }
}
