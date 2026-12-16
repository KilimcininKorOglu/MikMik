#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Yaml {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Yaml>),
    Map(Vec<(String, Yaml)>),
}

pub(super) type Parsed<T> = Result<T, ()>;

impl Yaml {
    pub(super) fn text(&self) -> Option<&str> {
        match self {
            Yaml::Text(text) => Some(text),
            _ => None,
        }
    }
}

pub(super) fn js_order(mut entries: Vec<(String, Yaml)>) -> Vec<(String, Yaml)> {
    let index = |key: &str| -> Option<u32> {
        let number: u32 = key.parse().ok()?;
        (number != u32::MAX && number.to_string() == key).then_some(number)
    };
    if entries.iter().any(|(key, _)| index(key).is_some()) {
        entries.sort_by_key(|(key, _)| index(key).map_or((1, 0), |number| (0, number)));
    }
    entries
}

pub(super) fn set(entries: &mut Vec<(String, Yaml)>, key: String, value: Yaml) {
    match entries.iter_mut().find(|(held, _)| *held == key) {
        Some(slot) => slot.1 = value,
        None => entries.push((key, value)),
    }
}

pub(super) fn same(a: &Yaml, b: &Yaml) -> bool {
    match (a, b) {
        (Yaml::List(a), Yaml::List(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b)),
        (Yaml::Map(a), Yaml::Map(b)) => a.len() == b.len() && a.iter().all(|(key, value)| b.iter().any(|(other, held)| other == key && same(value, held))),
        _ => a == b,
    }
}

pub(super) fn parse(text: &str) -> Parsed<Yaml> {
    let mut lines: Vec<String> = text.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line).to_string()).collect();
    // The newline that ends the text does not start another line.
    if lines.len() > 1 && lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let mut parser = Parser { lines, at: 0 };
    let root = parser.node(-1)?;
    parser.skip_trivia();
    if parser.at < parser.lines.len() {
        return Err(());
    }
    Ok(root)
}

struct Parser {
    lines: Vec<String>,
    at: usize,
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn is_trivia(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}

fn only_comment(rest: &str) -> bool {
    let trimmed = rest.trim_start();
    trimmed.is_empty() || (trimmed.starts_with('#') && (rest.len() == trimmed.len() || rest.starts_with([' ', '\t'])))
}

fn strip_comment(text: &str) -> &str {
    let bytes = text.as_bytes();
    for (at, byte) in bytes.iter().enumerate() {
        if *byte == b'#' && at > 0 && matches!(bytes[at - 1], b' ' | b'\t') {
            return text[..at].trim_end();
        }
    }
    text.trim_end()
}

impl Parser {
    fn skip_trivia(&mut self) {
        while self.lines.get(self.at).is_some_and(|line| is_trivia(line)) {
            self.at += 1;
        }
    }

    fn node(&mut self, parent: isize) -> Parsed<Yaml> {
        self.skip_trivia();
        let Some(line) = self.lines.get(self.at) else { return Ok(Yaml::Null) };
        let n = indent_of(line);
        if n as isize <= parent {
            return Ok(Yaml::Null);
        }
        let text = line[n..].to_string();
        if text.starts_with('\t') {
            return Err(());
        }
        if text == "-" || text.starts_with("- ") {
            return self.seq(n);
        }
        if key_split(&text)?.is_some() {
            return self.map(n);
        }
        self.at += 1;
        self.value(&text, parent)
    }

    fn map(&mut self, n: usize) -> Parsed<Yaml> {
        let mut entries: Vec<(String, Yaml)> = Vec::new();
        loop {
            self.skip_trivia();
            let Some(line) = self.lines.get(self.at) else { break };
            let ind = indent_of(line);
            if ind < n {
                break;
            }
            if ind > n {
                return Err(());
            }
            let text = line[ind..].to_string();
            if text.starts_with('\t') || text == "-" || text.starts_with("- ") {
                return Err(());
            }
            let (key, offset) = key_split(&text)?.ok_or(())?;
            self.at += 1;
            let rest = &text[offset..];
            let value = if only_comment(rest) {
                self.skip_trivia();
                match self.lines.get(self.at) {
                    Some(next) if indent_of(next) > n => self.node(n as isize)?,
                    Some(next) if indent_of(next) == n && (next[n..] == *"-" || next[n..].starts_with("- ")) => self.seq(n)?,
                    _ => Yaml::Null,
                }
            } else {
                self.value(rest.trim_start(), n as isize)?
            };
            set(&mut entries, key, value);
        }
        Ok(Yaml::Map(js_order(entries)))
    }

    fn seq(&mut self, n: usize) -> Parsed<Yaml> {
        let mut items = Vec::new();
        loop {
            self.skip_trivia();
            let Some(line) = self.lines.get(self.at) else { break };
            let ind = indent_of(line);
            if ind < n {
                break;
            }
            if ind > n {
                return Err(());
            }
            let text = &line[ind..];
            if !(text == "-" || text.starts_with("- ")) {
                break;
            }
            let after = &text[1..];
            if only_comment(after) {
                self.at += 1;
                items.push(self.node(n as isize)?);
            } else {
                let content = after.trim_start();
                let column = ind + 1 + (after.len() - content.len());
                if after.starts_with('\t') {
                    return Err(());
                }
                self.lines[self.at] = format!("{}{content}", " ".repeat(column));
                items.push(self.node(n as isize)?);
            }
        }
        Ok(Yaml::List(items))
    }

    fn value(&mut self, text: &str, parent: isize) -> Parsed<Yaml> {
        let first = text.chars().next().ok_or(())?;
        match first {
            '|' | '>' => self.block_scalar(text, parent),
            '&' | '*' | '!' | '@' | '`' | '%' => Err(()),
            '[' | '{' => {
                let mut source = text.to_string();
                while !flow_balanced(&source) {
                    let next = self.lines.get(self.at).ok_or(())?;
                    source.push('\n');
                    source.push_str(next);
                    self.at += 1;
                }
                let chars: Vec<char> = source.chars().collect();
                let mut at = 0;
                let value = flow_value(&chars, &mut at)?;
                skip_flow_space(&chars, &mut at);
                if at < chars.len() {
                    return Err(());
                }
                Ok(value)
            }
            '"' | '\'' => {
                let mut source = text.to_string();
                loop {
                    let chars: Vec<char> = source.chars().collect();
                    match scan_quoted(&chars, 0) {
                        Ok((value, end)) => {
                            let rest: String = chars[end..].iter().collect();
                            if !only_comment(&rest) {
                                return Err(());
                            }
                            return Ok(Yaml::Text(value));
                        }
                        Err(Quoted::Open) => {
                            let next = self.lines.get(self.at).ok_or(())?;
                            source.push('\n');
                            source.push_str(next);
                            self.at += 1;
                        }
                        Err(Quoted::Bad) => return Err(()),
                    }
                }
            }
            '#' => Ok(Yaml::Null),
            _ => self.plain(text, parent),
        }
    }

    fn plain(&mut self, text: &str, parent: isize) -> Parsed<Yaml> {
        if text == "-" || text.starts_with("- ") || text == "?" || text.starts_with("? ") {
            return Err(());
        }
        let mut value = strip_comment(text).to_string();
        let mut open = value.len() == text.trim_end().len();
        if has_mapping_colon(&value) {
            return Err(());
        }
        while open {
            let mut look = self.at;
            let mut blanks = 0;
            while self.lines.get(look).is_some_and(|line| line.trim().is_empty()) {
                look += 1;
                blanks += 1;
            }
            let Some(line) = self.lines.get(look) else { break };
            if indent_of(line) as isize <= parent || line.trim_start().starts_with('#') {
                break;
            }
            let piece = strip_comment(line.trim_start());
            open = piece.len() == line.trim().len();
            if has_mapping_colon(piece) {
                return Err(());
            }
            if blanks == 0 {
                value.push(' ');
            } else {
                value.push_str(&"\n".repeat(blanks));
            }
            value.push_str(piece);
            self.at = look + 1;
        }
        Ok(resolve_plain(&value))
    }

    fn block_scalar(&mut self, header: &str, parent: isize) -> Parsed<Yaml> {
        let folded = header.starts_with('>');
        let mut explicit = None;
        let mut chomp = ' ';
        let mut used = 1;
        for ch in header[1..].chars().take(2) {
            match ch {
                '+' | '-' if chomp == ' ' => chomp = ch,
                '1'..='9' if explicit.is_none() => explicit = ch.to_digit(10),
                _ => break,
            }
            used += 1;
        }
        if !only_comment(&header[used..]) {
            return Err(());
        }
        let base = parent.max(0) as usize;
        let mut content = explicit.map(|digit| base + digit as usize);
        let mut body: Vec<String> = Vec::new();
        while let Some(line) = self.lines.get(self.at) {
            if line.trim().is_empty() {
                let width = content.unwrap_or(0);
                body.push(line.get(width..).unwrap_or("").to_string());
                self.at += 1;
                continue;
            }
            let ind = indent_of(line);
            let width = match content {
                Some(width) => width,
                None => {
                    if (ind as isize) <= parent {
                        break;
                    }
                    content = Some(ind);
                    // Blank lines before the first text line carry no indent.
                    for held in body.iter_mut() {
                        *held = held.get(ind..).unwrap_or("").to_string();
                    }
                    ind
                }
            };
            if ind < width {
                break;
            }
            body.push(line[width..].to_string());
            self.at += 1;
        }
        let trailing = body.iter().rev().take_while(|line| line.is_empty() || line.trim().is_empty()).count();
        // A blank line is only "blank" when it holds nothing beyond the indent.
        let trailing = trailing.min(body.len());
        let text_lines: Vec<&str> = body[..body.len() - trailing].iter().map(String::as_str).collect();
        let mut text = if folded { fold(&text_lines) } else { text_lines.join("\n") };
        if text_lines.is_empty() {
            return Ok(Yaml::Text(if chomp == '+' { "\n".repeat(trailing) } else { String::new() }));
        }
        match chomp {
            '-' => {}
            '+' => {
                text.push('\n');
                text.push_str(&"\n".repeat(trailing));
            }
            _ => text.push('\n'),
        }
        Ok(Yaml::Text(text))
    }
}

fn fold(lines: &[&str]) -> String {
    let more = |line: &str| line.starts_with([' ', '\t']);
    let mut out = String::new();
    let mut previous: Option<&str> = None;
    let mut blanks = 0;
    for line in lines {
        if line.trim().is_empty() {
            blanks += 1;
            continue;
        }
        match previous {
            Some(held) => {
                let literal = more(line) || more(held);
                let newlines = if blanks == 0 { usize::from(literal) } else { blanks + usize::from(literal) };
                if newlines == 0 {
                    out.push(' ');
                } else {
                    out.push_str(&"\n".repeat(newlines));
                }
            }
            None => out.push_str(&"\n".repeat(blanks)),
        }
        out.push_str(line);
        previous = Some(line);
        blanks = 0;
    }
    out
}

fn has_mapping_colon(text: &str) -> bool {
    text.ends_with(':') || text.contains(": ") || text.contains(":\t")
}

fn key_split(text: &str) -> Parsed<Option<(String, usize)>> {
    let first = text.chars().next().ok_or(())?;
    if first == '"' || first == '\'' {
        let chars: Vec<char> = text.chars().collect();
        let Ok((key, end)) = scan_quoted(&chars, 0) else { return Ok(None) };
        let mut at = end;
        while chars.get(at).is_some_and(|ch| matches!(ch, ' ' | '\t')) {
            at += 1;
        }
        if chars.get(at) != Some(&':') || chars.get(at + 1).is_some_and(|ch| !matches!(ch, ' ' | '\t')) {
            return Ok(None);
        }
        let offset: usize = chars[..=at].iter().map(|ch| ch.len_utf8()).sum();
        return Ok(Some((key, offset)));
    }
    if matches!(first, '[' | '{') {
        return Ok(None);
    }
    if matches!(first, '&' | '*' | '!' | '@' | '`' | '%') || text.starts_with("? ") || text == "?" {
        return Err(());
    }
    let bytes = text.as_bytes();
    for (at, byte) in bytes.iter().enumerate() {
        if *byte == b'#' && at > 0 && matches!(bytes[at - 1], b' ' | b'\t') {
            return Ok(None);
        }
        if *byte == b':' && bytes.get(at + 1).is_none_or(|next| matches!(next, b' ' | b'\t')) {
            let key = text[..at].trim_end();
            if key.is_empty() {
                return Err(());
            }
            return Ok(Some((key.to_string(), at + 1)));
        }
    }
    Ok(None)
}

fn resolve_plain(text: &str) -> Yaml {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Yaml::Null,
        "true" | "True" | "TRUE" => return Yaml::Bool(true),
        "false" | "False" | "FALSE" => return Yaml::Bool(false),
        ".nan" | ".NaN" | ".NAN" => return Yaml::Number(f64::NAN),
        ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF" => return Yaml::Number(f64::INFINITY),
        "-.inf" | "-.Inf" | "-.INF" => return Yaml::Number(f64::NEG_INFINITY),
        _ => {}
    }
    match number(text) {
        Some(value) => Yaml::Number(value),
        None => Yaml::Text(text.to_string()),
    }
}

fn number(text: &str) -> Option<f64> {
    let (negative, digits) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let sign = if negative { -1.0 } else { 1.0 };
    if let Some(hex) = digits.strip_prefix("0x") {
        return (!hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit())).then(|| sign * u64::from_str_radix(hex, 16).map_or(f64::INFINITY, |v| v as f64));
    }
    if let Some(octal) = digits.strip_prefix("0o") {
        return (!octal.is_empty() && octal.chars().all(|c| ('0'..='7').contains(&c))).then(|| sign * u64::from_str_radix(octal, 8).map_or(f64::INFINITY, |v| v as f64));
    }
    let (mantissa, exponent) = match digits.find(['e', 'E']) {
        Some(at) => (&digits[..at], Some(&digits[at + 1..])),
        None => (digits, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (mantissa, None),
    };
    let numeric = |part: &str| part.chars().all(|c| c.is_ascii_digit());
    let mantissa_ok = numeric(whole) && fraction.is_none_or(numeric) && !(whole.is_empty() && fraction.is_none_or(str::is_empty));
    let exponent_ok = exponent.is_none_or(|exp| {
        let exp = exp.strip_prefix(['-', '+']).unwrap_or(exp);
        !exp.is_empty() && numeric(exp)
    });
    if !(mantissa_ok && exponent_ok) {
        return None;
    }
    digits.parse::<f64>().ok().map(|value| sign * value)
}

enum Quoted {
    Open,
    Bad,
}

fn scan_quoted(chars: &[char], start: usize) -> Result<(String, usize), Quoted> {
    let quote = chars[start];
    let mut out = String::new();
    let mut at = start + 1;
    while at < chars.len() {
        let ch = chars[at];
        at += 1;
        match ch {
            '\'' if quote == '\'' => {
                if chars.get(at) == Some(&'\'') {
                    out.push('\'');
                    at += 1;
                } else {
                    return Ok((out, at));
                }
            }
            '"' if quote == '"' => return Ok((out, at)),
            '\\' if quote == '"' => {
                let Some(&next) = chars.get(at) else { return Err(Quoted::Open) };
                at += 1;
                match next {
                    'n' => out.push('\n'),
                    't' | '\t' => out.push('\t'),
                    'r' => out.push('\r'),
                    '0' => out.push('\0'),
                    'a' => out.push('\u{7}'),
                    'b' => out.push('\u{8}'),
                    'e' => out.push('\u{1b}'),
                    'f' => out.push('\u{c}'),
                    'v' => out.push('\u{b}'),
                    '"' => out.push('"'),
                    '/' => out.push('/'),
                    '\\' => out.push('\\'),
                    ' ' => out.push(' '),
                    'N' => out.push('\u{85}'),
                    '_' => out.push('\u{a0}'),
                    'L' => out.push('\u{2028}'),
                    'P' => out.push('\u{2029}'),
                    '\n' => {
                        while chars.get(at).is_some_and(|c| matches!(c, ' ' | '\t')) {
                            at += 1;
                        }
                    }
                    'x' | 'u' | 'U' => {
                        let width = match next {
                            'x' => 2,
                            'u' => 4,
                            _ => 8,
                        };
                        if at + width > chars.len() {
                            return Err(Quoted::Open);
                        }
                        let code: String = chars[at..at + width].iter().collect();
                        at += width;
                        let value = u32::from_str_radix(&code, 16).map_err(|_| Quoted::Bad)?;
                        out.push(char::from_u32(value).ok_or(Quoted::Bad)?);
                    }
                    _ => return Err(Quoted::Bad),
                }
            }
            '\n' => {
                while out.ends_with([' ', '\t']) {
                    out.pop();
                }
                let mut blanks = 0;
                loop {
                    while chars.get(at).is_some_and(|c| matches!(c, ' ' | '\t')) {
                        at += 1;
                    }
                    if chars.get(at) == Some(&'\n') {
                        blanks += 1;
                        at += 1;
                    } else {
                        break;
                    }
                }
                if blanks == 0 {
                    out.push(' ');
                } else {
                    out.push_str(&"\n".repeat(blanks));
                }
            }
            other => out.push(other),
        }
    }
    Err(Quoted::Open)
}

fn flow_balanced(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut depth = 0i32;
    let mut at = 0;
    while at < chars.len() {
        match chars[at] {
            '[' | '{' => depth += 1,
            ']' | '}' => depth -= 1,
            '"' | '\'' => match scan_quoted(&chars, at) {
                Ok((_, end)) => {
                    at = end;
                    continue;
                }
                Err(_) => return false,
            },
            '#' if at == 0 || matches!(chars[at - 1], ' ' | '\t' | '\n') => {
                while at < chars.len() && chars[at] != '\n' {
                    at += 1;
                }
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    depth <= 0
}

fn skip_flow_space(chars: &[char], at: &mut usize) {
    while *at < chars.len() {
        match chars[*at] {
            ' ' | '\t' | '\n' => *at += 1,
            '#' if *at == 0 || matches!(chars[*at - 1], ' ' | '\t' | '\n') => {
                while *at < chars.len() && chars[*at] != '\n' {
                    *at += 1;
                }
            }
            _ => break,
        }
    }
}

fn flow_value(chars: &[char], at: &mut usize) -> Parsed<Yaml> {
    skip_flow_space(chars, at);
    match chars.get(*at).ok_or(())? {
        '[' => {
            *at += 1;
            let mut items = Vec::new();
            loop {
                skip_flow_space(chars, at);
                if chars.get(*at) == Some(&']') {
                    *at += 1;
                    break;
                }
                let item = flow_value(chars, at)?;
                skip_flow_space(chars, at);
                if chars.get(*at) == Some(&':') && chars.get(*at + 1).is_none_or(|c| matches!(c, ' ' | '\t' | '\n' | ',' | ']' | '}')) {
                    *at += 1;
                    skip_flow_space(chars, at);
                    let value = if matches!(chars.get(*at), Some(',' | ']')) { Yaml::Null } else { flow_value(chars, at)? };
                    items.push(Yaml::Map(vec![(key_text(&item)?, value)]));
                    skip_flow_space(chars, at);
                } else {
                    items.push(item);
                }
                match chars.get(*at) {
                    Some(',') => *at += 1,
                    Some(']') => {}
                    _ => return Err(()),
                }
            }
            Ok(Yaml::List(items))
        }
        '{' => {
            *at += 1;
            let mut entries: Vec<(String, Yaml)> = Vec::new();
            loop {
                skip_flow_space(chars, at);
                if chars.get(*at) == Some(&'}') {
                    *at += 1;
                    break;
                }
                let key = key_text(&flow_value(chars, at)?)?;
                skip_flow_space(chars, at);
                let value = if chars.get(*at) == Some(&':') && chars.get(*at + 1).is_none_or(|c| matches!(c, ' ' | '\t' | '\n' | ',' | ']' | '}')) {
                    *at += 1;
                    skip_flow_space(chars, at);
                    if matches!(chars.get(*at), Some(',' | '}')) { Yaml::Null } else { flow_value(chars, at)? }
                } else {
                    Yaml::Null
                };
                set(&mut entries, key, value);
                skip_flow_space(chars, at);
                match chars.get(*at) {
                    Some(',') => *at += 1,
                    Some('}') => {}
                    _ => return Err(()),
                }
            }
            Ok(Yaml::Map(js_order(entries)))
        }
        '"' | '\'' => match scan_quoted(chars, *at) {
            Ok((value, end)) => {
                *at = end;
                Ok(Yaml::Text(value))
            }
            Err(_) => Err(()),
        },
        '&' | '*' | '!' | '@' | '`' | '%' | ',' | ']' | '}' => Err(()),
        _ => {
            let start = *at;
            while *at < chars.len() {
                let ch = chars[*at];
                if matches!(ch, ',' | ']' | '}' | '[' | '{' | '\n') {
                    break;
                }
                if ch == ':' && chars.get(*at + 1).is_none_or(|c| matches!(c, ' ' | '\t' | '\n' | ',' | ']' | '}')) {
                    break;
                }
                if ch == '#' && *at > start && matches!(chars[*at - 1], ' ' | '\t') {
                    break;
                }
                *at += 1;
            }
            let text: String = chars[start..*at].iter().collect();
            let text = text.trim();
            if text.is_empty() {
                return Err(());
            }
            Ok(resolve_plain(text))
        }
    }
}

fn key_text(key: &Yaml) -> Parsed<String> {
    match key {
        Yaml::Null => Ok("null".into()),
        Yaml::Bool(flag) => Ok(flag.to_string()),
        Yaml::Number(value) => Ok(js_number(*value)),
        Yaml::Text(text) => Ok(text.clone()),
        _ => Err(()),
    }
}

pub(super) fn js_number(value: f64) -> String {
    if value.is_nan() {
        return ".nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { ".inf" } else { "-.inf" }.into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.into();
    }
    let sci = format!("{:e}", value.abs());
    let (mantissa, exponent) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let k = digits.len() as i32;
    let n = exponent + 1;
    let sign = if value < 0.0 { "-" } else { "" };
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let tail = if e < 0 { format!("e-{}", -e) } else { format!("e+{e}") };
        if k == 1 { format!("{digits}{tail}") } else { format!("{}.{}{tail}", &digits[..1], &digits[1..]) }
    };
    format!("{sign}{body}")
}

pub(super) fn needs_quotes(text: &str) -> bool {
    let (Some(first), Some(last)) = (text.chars().next(), text.chars().next_back()) else { return true };
    let space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r');
    if space(first) || space(last) {
        return true;
    }
    let special = |c: char| {
        (c as u32) < 0x20 || matches!(c, '\u{7f}' | '\u{85}' | '\u{a0}' | '\u{2028}' | '\u{2029}' | '\'' | '"' | ',' | '[' | ']' | '{' | '}' | '`' | '#')
    };
    if text.chars().any(special) {
        return true;
    }
    if matches!(first, '?' | ':' | '-' | '&' | '*' | '!' | '|' | '>' | '%' | '@' | '<' | '\u{feff}') {
        return true;
    }
    if text.contains(": ") || text.contains(":\t") || text.ends_with(':') {
        return true;
    }
    if text.ends_with("---") || text.ends_with("...") || text.contains(" --- ") || text.contains(" ... ") {
        return true;
    }
    matches!(
        text,
        "y" | "Y" | "n" | "N" | "yes" | "Yes" | "YES" | "no" | "No" | "NO" | "on" | "On" | "ON" | "off" | "Off" | "OFF" | "true" | "True" | "TRUE" | "false" | "False" | "FALSE" | "null" | "Null" | "NULL" | "~"
    ) || number_like(text)
}

fn number_like(text: &str) -> bool {
    let body = text.strip_prefix(['+', '-']).unwrap_or(text);
    if matches!(body, ".inf" | ".Inf" | ".INF" | ".nan" | ".NaN" | ".NAN") {
        return true;
    }
    if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        return !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit());
    }
    if let Some(octal) = body.strip_prefix("0o").or_else(|| body.strip_prefix("0O")) {
        return !octal.is_empty() && octal.chars().all(|c| c.is_ascii_digit());
    }
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let mut rest = body;
    let whole = digits(rest);
    if whole > 0 {
        rest = &rest[whole..];
        if let Some(after) = rest.strip_prefix('.') {
            rest = &after[digits(after)..];
        }
    } else if let Some(after) = rest.strip_prefix('.') {
        rest = &after[digits(after)..];
    } else {
        return false;
    }
    if let Some(after) = rest.strip_prefix(['e', 'E']) {
        let after = after.strip_prefix(['+', '-']).unwrap_or(after);
        rest = &after[digits(after)..];
    }
    rest.is_empty()
}

pub(super) fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn scalar(value: &Yaml) -> String {
    match value {
        Yaml::Null => "null".into(),
        Yaml::Bool(flag) => flag.to_string(),
        Yaml::Number(number) => js_number(*number),
        Yaml::Text(text) if needs_quotes(text) => quoted(text),
        Yaml::Text(text) => text.clone(),
        Yaml::List(_) => "[]".into(),
        Yaml::Map(_) => "{}".into(),
    }
}

pub(crate) fn stringify(entries: &[(String, Yaml)]) -> String {
    let mut out = String::new();
    write_map(&js_order(entries.to_vec()), 0, &mut out);
    out
}

pub(crate) fn stringify_any(value: &Yaml) -> String {
    match value {
        Yaml::Map(entries) if !entries.is_empty() => stringify(entries),
        Yaml::List(items) if !items.is_empty() => {
            let mut out = String::new();
            write_seq(items, 0, &mut out);
            out
        }
        other => format!("{}\n", scalar(other)),
    }
}

fn write_map(entries: &[(String, Yaml)], indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    for (key, value) in entries {
        let key = if needs_quotes(key) { quoted(key) } else { key.clone() };
        match value {
            Yaml::Map(inner) if !inner.is_empty() => {
                out.push_str(&format!("{pad}{key}:\n"));
                write_map(&js_order(inner.clone()), indent + 2, out);
            }
            Yaml::List(items) if !items.is_empty() => {
                out.push_str(&format!("{pad}{key}:\n"));
                write_seq(items, indent + 2, out);
            }
            other => out.push_str(&format!("{pad}{key}: {}\n", scalar(other))),
        }
    }
}

fn write_seq(items: &[Yaml], indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    for item in items {
        let mut inner = String::new();
        match item {
            Yaml::Map(entries) if !entries.is_empty() => write_map(&js_order(entries.clone()), indent + 2, &mut inner),
            Yaml::List(nested) if !nested.is_empty() => write_seq(nested, indent + 2, &mut inner),
            other => {
                out.push_str(&format!("{pad}- {}\n", scalar(other)));
                continue;
            }
        }
        out.push_str(&pad);
        out.push_str("- ");
        out.push_str(&inner[indent + 2..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(value: &Yaml) -> serde_json::Value {
        match value {
            Yaml::Null => serde_json::Value::Null,
            Yaml::Bool(flag) => (*flag).into(),
            Yaml::Number(number) if number.is_finite() => serde_json::json!(*number),
            Yaml::Number(_) => serde_json::Value::Null,
            Yaml::Text(text) => text.clone().into(),
            Yaml::List(items) => items.iter().map(json).collect::<Vec<_>>().into(),
            Yaml::Map(entries) => serde_json::Value::Object(entries.iter().map(|(key, value)| (key.clone(), json(value))).collect()),
        }
    }

    fn numbers_as_floats(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Number(number) => serde_json::json!(number.as_f64().unwrap()),
            serde_json::Value::Array(items) => items.iter().map(numbers_as_floats).collect::<Vec<_>>().into(),
            serde_json::Value::Object(entries) => serde_json::Value::Object(entries.iter().map(|(key, value)| (key.clone(), numbers_as_floats(value))).collect()),
            other => other.clone(),
        }
    }

    #[test]
    fn documents_read_as_bun_reads_them() {
        let vectors: Vec<serde_json::Value> = serde_json::from_str(include_str!("yaml_vectors.json")).unwrap();
        let mut wrong = Vec::new();
        for vector in &vectors {
            let doc = vector["d"].as_str().unwrap();
            match (vector["ok"].as_bool().unwrap(), parse(doc)) {
                (true, Ok(read)) if numbers_as_floats(&json(&read)) == numbers_as_floats(&vector["v"]) => {}
                (false, Err(())) => {}
                (true, Ok(read)) => wrong.push(format!("{doc:?}: bun {} ours {}", vector["v"], json(&read))),
                (true, Err(())) => wrong.push(format!("{doc:?}: bun {} ours error", vector["v"])),
                (false, Ok(read)) => wrong.push(format!("{doc:?}: bun error ours {}", json(&read))),
            }
        }
        assert!(wrong.is_empty(), "{} of {} differ:\n{}", wrong.len(), vectors.len(), wrong.join("\n"));
    }

    #[test]
    fn strings_are_quoted_as_the_oracle_quotes_them() {
        let vectors: Vec<serde_json::Value> = serde_json::from_str(include_str!("quote_vectors.json")).unwrap();
        let wrong: Vec<String> = vectors.iter().filter(|v| needs_quotes(v["s"].as_str().unwrap()) != v["q"].as_bool().unwrap()).map(|v| format!("{:?}", v["s"])).collect();
        assert!(wrong.is_empty(), "{} of {} differ: {}", wrong.len(), vectors.len(), wrong.join(" "));
    }
}
