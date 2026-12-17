#[derive(Debug, PartialEq)]
enum Token {
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    LParen,
    RParen,
    Comma,
    Colon,
    Equal,
    Semicolon,
    Dot,
    Value,
    Identifier(String),
    End,
}

struct Lexer<'a> {
    text: &'a [char],
    at: usize,
}

impl Lexer<'_> {
    fn next(&mut self) -> Result<Token, String> {
        while self.at < self.text.len() && matches!(self.text[self.at], ' ' | '\t' | '\n' | '\r') {
            self.at += 1;
        }
        let Some(&c) = self.text.get(self.at) else { return Ok(Token::End) };
        let single = match c {
            '[' => Some(Token::LBracket),
            ']' => Some(Token::RBracket),
            '{' => Some(Token::LBrace),
            '}' => Some(Token::RBrace),
            '(' => Some(Token::LParen),
            ')' => Some(Token::RParen),
            ',' => Some(Token::Comma),
            ':' => Some(Token::Colon),
            '=' => Some(Token::Equal),
            ';' => Some(Token::Semicolon),
            '.' => Some(Token::Dot),
            _ => None,
        };
        if let Some(token) = single {
            self.at += 1;
            return Ok(token);
        }
        match c {
            '"' => return self.string(),
            '\'' => return Err("Single quotes (') are not allowed in JSON".into()),
            '-' | '0'..='9' => return self.number(),
            _ => {}
        }
        for literal in ["true", "false", "null"] {
            let chars: Vec<char> = literal.chars().collect();
            if self.text[self.at..].starts_with(&chars) {
                self.at += chars.len();
                return Ok(Token::Value);
            }
        }
        if c.is_ascii_alphabetic() || c == '_' || c == '$' {
            let start = self.at;
            while self.at < self.text.len() && (self.text[self.at].is_ascii_alphanumeric() || matches!(self.text[self.at], '_' | '$')) {
                self.at += 1;
            }
            return Ok(Token::Identifier(self.text[start..self.at].iter().collect()));
        }
        // A character outside the BMP is reported by its lead surrogate,
        // which the terminal receives as U+FFFD.
        let shown = if (c as u32) > 0xFFFF { '\u{FFFD}' } else { c };
        Err(format!("Unrecognized token '{shown}'"))
    }

    fn string(&mut self) -> Result<Token, String> {
        self.at += 1;
        loop {
            let Some(&c) = self.text.get(self.at) else { return Err("Unterminated string".into()) };
            match c {
                '"' => {
                    self.at += 1;
                    return Ok(Token::Value);
                }
                '\\' => {
                    let Some(&escape) = self.text.get(self.at + 1) else { return Err("Unterminated string".into()) };
                    match escape {
                        '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' => self.at += 2,
                        'u' => {
                            let digits = &self.text[(self.at + 2).min(self.text.len())..(self.at + 6).min(self.text.len())];
                            if digits.len() < 4 {
                                return Err("\\u must be followed by 4 hex digits".into());
                            }
                            if !digits.iter().all(char::is_ascii_hexdigit) {
                                let shown: String = digits.iter().collect();
                                return Err(format!("\"\\u{shown}\" is not a valid unicode escape"));
                            }
                            self.at += 6;
                        }
                        other => return Err(format!("Invalid escape character {other}")),
                    }
                }
                c if (c as u32) < 0x20 => return Err("Unterminated string".into()),
                _ => self.at += 1,
            }
        }
    }

    fn number(&mut self) -> Result<Token, String> {
        let digit = |lexer: &Self| lexer.text.get(lexer.at).is_some_and(char::is_ascii_digit);
        if self.text[self.at] == '-' {
            self.at += 1;
            if !digit(self) {
                return Err("Invalid number".into());
            }
        }
        if self.text[self.at] == '0' {
            self.at += 1;
        } else {
            while digit(self) {
                self.at += 1;
            }
        }
        if self.text.get(self.at) == Some(&'.') {
            self.at += 1;
            if !digit(self) {
                return Err("Invalid digits after decimal point".into());
            }
            while digit(self) {
                self.at += 1;
            }
        }
        // An exponent with no digits is not part of the number: the number
        // ends before the `e` (`parseDouble` takes the longest prefix).
        if matches!(self.text.get(self.at), Some('e' | 'E')) {
            let mantissa_end = self.at;
            self.at += 1;
            if matches!(self.text.get(self.at), Some('+' | '-')) {
                self.at += 1;
            }
            if !digit(self) {
                self.at = mantissa_end;
                return Ok(Token::Value);
            }
            while digit(self) {
                self.at += 1;
            }
        }
        Ok(Token::Value)
    }
}

fn unexpected(token: &Token) -> String {
    match token {
        Token::End => "Unexpected EOF".into(),
        Token::Identifier(name) => format!("Unexpected identifier \"{name}\""),
        Token::RBracket => "Unexpected token ']'".into(),
        Token::RBrace => "Unexpected token '}'".into(),
        Token::LParen => "Unexpected token '('".into(),
        Token::RParen => "Unexpected token ')'".into(),
        Token::Comma => "Unexpected token ','".into(),
        Token::Colon => "Unexpected token ':'".into(),
        Token::Equal => "Unexpected token '='".into(),
        Token::Semicolon => "Unexpected token ';'".into(),
        Token::Dot => "Unexpected token '.'".into(),
        Token::LBracket => "Unexpected token '['".into(),
        Token::LBrace => "Unexpected token '{'".into(),
        Token::Value => "Could not parse value expression".into(),
    }
}

fn value(lexer: &mut Lexer<'_>, first: Token, depth: usize) -> Result<(), String> {
    if depth >= 128 {
        return Err("Nesting limit exceeded".into());
    }
    match first {
        Token::Value => Ok(()),
        Token::LBracket => {
            let mut token = lexer.next()?;
            if token == Token::RBracket {
                return Ok(());
            }
            loop {
                if token == Token::RBracket {
                    return Err("Unexpected comma at the end of array expression".into());
                }
                value(lexer, token, depth + 1)?;
                match lexer.next()? {
                    Token::Comma => token = lexer.next()?,
                    Token::RBracket => return Ok(()),
                    _ => return Err("Expected ']'".into()),
                }
            }
        }
        Token::LBrace => {
            let mut token = lexer.next()?;
            if token == Token::RBrace {
                return Ok(());
            }
            if token != Token::Value || !lexer.text[..lexer.at].ends_with(&['"']) {
                return Err("Expected '}'".into());
            }
            loop {
                if lexer.next()? != Token::Colon {
                    return Err("Expected ':' before value in object property definition".into());
                }
                let next = lexer.next()?;
                value(lexer, next, depth + 1)?;
                match lexer.next()? {
                    Token::Comma => {
                        token = lexer.next()?;
                        if token != Token::Value || !lexer.text[..lexer.at].ends_with(&['"']) {
                            return Err("Property name must be a string literal".into());
                        }
                    }
                    Token::RBrace => return Ok(()),
                    _ => return Err("Expected '}'".into()),
                }
            }
        }
        other => Err(unexpected(&other)),
    }
}

pub fn parse_error(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut lexer = Lexer { text: &chars, at: 0 };
    let outcome = lexer.next().and_then(|first| value(&mut lexer, first, 0)).and_then(|()| match lexer.next()? {
        Token::End => Ok(()),
        _ => Err(String::new()),
    });
    outcome.err().map(|message| match message.as_str() {
        "" => "JSON Parse error: Unable to parse JSON string".to_string(),
        _ => format!("JSON Parse error: {message}"),
    })
}

#[cfg(test)]
mod tests {
    use super::parse_error;

    #[test]
    fn wording_follows_the_literal_parser() {
        let cases: &[(&str, Option<&str>)] = &[
            ("{\"a\":1}", None),
            ("-0", None),
            ("\t[1]\r\n", None),
            ("\"\\uD800\"", None),
            ("", Some("Unexpected EOF")),
            (" \n\t", Some("Unexpected EOF")),
            ("<html>", Some("Unrecognized token '<'")),
            ("é", Some("Unrecognized token 'é'")),
            ("\u{a0}{}", Some("Unrecognized token '\u{a0}'")),
            ("\u{feff}{}", Some("Unrecognized token '\u{feff}'")),
            ("[1]\u{b}", Some("Unrecognized token '\u{b}'")),
            ("[😀]", Some("Unrecognized token '\u{fffd}'")),
            ("+1", Some("Unrecognized token '+'")),
            ("'a'", Some("Single quotes (') are not allowed in JSON")),
            ("{\"a\":1 'x'}", Some("Single quotes (') are not allowed in JSON")),
            ("Browser extension", Some("Unexpected identifier \"Browser\"")),
            ("tru", Some("Unexpected identifier \"tru\"")),
            ("aé", Some("Unexpected identifier \"a\"")),
            ("{\"a\":nul}", Some("Unexpected identifier \"nul\"")),
            ("-", Some("Invalid number")),
            ("-.5", Some("Invalid number")),
            ("{\"a\":-}", Some("Invalid number")),
            ("1.", Some("Invalid digits after decimal point")),
            ("1.e5", Some("Invalid digits after decimal point")),
            ("[1.]", Some("Invalid digits after decimal point")),
            (".5", Some("Unexpected token '.'")),
            ("\"abc", Some("Unterminated string")),
            ("\"a\nb\"", Some("Unterminated string")),
            ("\"a\u{1}\"", Some("Unterminated string")),
            ("\"a\\", Some("Unterminated string")),
            ("\"\\u1234", Some("Unterminated string")),
            ("\"a\" \"b", Some("Unterminated string")),
            ("\"a\\x\"", Some("Invalid escape character x")),
            ("\"\\'\"", Some("Invalid escape character '")),
            ("\"\\\n\"", Some("Invalid escape character \n")),
            ("\"\\U0041\"", Some("Invalid escape character U")),
            ("\"\\u\"", Some("\\u must be followed by 4 hex digits")),
            ("\"\\u12", Some("\\u must be followed by 4 hex digits")),
            ("\"\\u12zz\"", Some("\"\\u12zz\" is not a valid unicode escape")),
            ("\"\\u12\"xx", Some("\"\\u12\"x\" is not a valid unicode escape")),
            ("{\"a\\u12\":1}", Some("\"\\u12\":\" is not a valid unicode escape")),
            ("[", Some("Unexpected EOF")),
            ("[1,", Some("Unexpected EOF")),
            ("{\"a\":", Some("Unexpected EOF")),
            ("[1", Some("Expected ']'")),
            ("[1 2]", Some("Expected ']'")),
            ("[1a]", Some("Expected ']'")),
            ("[01]", Some("Expected ']'")),
            ("[1e]", Some("Expected ']'")),
            ("[1.5e]", Some("Expected ']'")),
            ("[1E+]", Some("Expected ']'")),
            ("[\"a\":1]", Some("Expected ']'")),
            ("[1 #]", Some("Unrecognized token '#'")),
            ("[1,]", Some("Unexpected comma at the end of array expression")),
            ("[1,\n]", Some("Unexpected comma at the end of array expression")),
            ("[,1]", Some("Unexpected token ','")),
            ("[1,,2]", Some("Unexpected token ','")),
            ("]", Some("Unexpected token ']'")),
            ("[(]", Some("Unexpected token '('")),
            ("{\"a\":[}", Some("Unexpected token '}'")),
            ("{", Some("Expected '}'")),
            ("{nope", Some("Expected '}'")),
            ("{1:2}", Some("Expected '}'")),
            ("{,}", Some("Expected '}'")),
            ("{\"a\":1", Some("Expected '}'")),
            ("{\"a\":1 \"b\":2}", Some("Expected '}'")),
            ("{\"a\":1e}", Some("Expected '}'")),
            ("{\"a\":{]}", Some("Expected '}'")),
            ("{\"a\"", Some("Expected ':' before value in object property definition")),
            ("{\"a\",1}", Some("Expected ':' before value in object property definition")),
            ("{\"a\"::1}", Some("Unexpected token ':'")),
            ("{\"a\":}", Some("Unexpected token '}'")),
            ("{\"a\":1,}", Some("Property name must be a string literal")),
            ("{\"a\":1,b:3}", Some("Property name must be a string literal")),
            ("{} #", Some("Unrecognized token '#'")),
            ("1 'a'", Some("Single quotes (') are not allowed in JSON")),
            ("trueX", Some("Unable to parse JSON string")),
            ("01", Some("Unable to parse JSON string")),
            ("-01", Some("Unable to parse JSON string")),
            ("1e", Some("Unable to parse JSON string")),
            ("1e-x", Some("Unable to parse JSON string")),
            ("1.5e", Some("Unable to parse JSON string")),
            ("1e5.3", Some("Unable to parse JSON string")),
            ("1.5.2", Some("Unable to parse JSON string")),
            ("{} x", Some("Unable to parse JSON string")),
            ("[]]", Some("Unable to parse JSON string")),
            ("null;", Some("Unable to parse JSON string")),
            ("{\"a\":true}x", Some("Unable to parse JSON string")),
        ];
        for (text, expected) in cases {
            let expected = expected.map(|message| format!("JSON Parse error: {message}"));
            assert_eq!(parse_error(text), expected, "{text:?}");
        }
    }
}
