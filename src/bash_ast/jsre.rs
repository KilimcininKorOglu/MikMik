use fancy_regex::Regex;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

pub struct Re(Arc<Regex>);

macro_rules! lre {
    ($vis:vis $name:ident, $src:expr, $flags:expr $(,)?) => {
        $crate::util::lazy_fn!($vis $name: $crate::bash_ast::jsre::Re = $crate::bash_ast::jsre::re($src, $flags));
    };
    ($vis:vis $name:ident, $src:expr $(,)?) => {
        $crate::bash_ast::jsre::lre!($vis $name, $src, "");
    };
}
pub(crate) use lre;

static COMPILED: LazyLock<Mutex<HashMap<String, HashMap<String, Arc<Regex>>>>> = LazyLock::new(Mutex::default);

const COMPILED_KEPT: usize = 4096;

pub fn re(src: &str, flags: &str) -> Re {
    let mut compiled = COMPILED.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(regex) = compiled.get(flags).and_then(|by_source| by_source.get(src)) {
        return Re(Arc::clone(regex));
    }
    let translated = translate(src, flags.contains('s'));
    let mut prefix = String::new();
    if flags.contains('i') {
        prefix.push_str("(?i)");
    }
    if flags.contains('m') {
        prefix.push_str("(?m)");
    }
    let regex = match Regex::new(&format!("{prefix}{translated}")) {
        Ok(regex) => Arc::new(regex),
        Err(error) => panic!("bad regex /{src}/{flags} -> {translated}: {error}"),
    };
    if compiled.values().map(HashMap::len).sum::<usize>() >= COMPILED_KEPT {
        compiled.clear();
    }
    compiled.entry(flags.to_string()).or_default().insert(src.to_string(), Arc::clone(&regex));
    Re(regex)
}

impl Re {
    pub fn is_match(&self, text: &str) -> bool {
        self.0.is_match(text).unwrap_or(false)
    }

    pub fn find_from(&self, text: &str, pos: usize) -> Option<(usize, usize)> {
        self.0.find_from_pos(text, pos).ok().flatten().map(|m| (m.start(), m.end()))
    }

    pub fn sticky(&self, text: &str, pos: usize) -> Option<(usize, usize)> {
        self.find_from(text, pos).filter(|&(start, _)| start == pos)
    }

    pub fn captures<'t>(&self, text: &'t str) -> Option<fancy_regex::Captures<'t>> {
        self.0.captures(text).ok().flatten()
    }

    pub fn captures_from<'t>(&self, text: &'t str, pos: usize) -> Option<fancy_regex::Captures<'t>> {
        self.0.captures_from_pos(text, pos).ok().flatten()
    }

    pub fn find_all(&self, text: &str) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos <= text.len() {
            let Some((start, end)) = self.find_from(text, pos) else { break };
            out.push((start, end));
            pos = if end == start { next_boundary(text, end) } else { end };
        }
        out
    }

    pub fn replace_all(&self, text: &str, with: &str) -> String {
        self.0.replace_all(text, with).into_owned()
    }

    pub fn replace_with(&self, text: &str, mut with: impl FnMut(&fancy_regex::Captures) -> String) -> String {
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        for caps in self.0.captures_iter(text) {
            let Ok(caps) = caps else { break };
            let Some(whole) = caps.get(0) else { continue };
            out.push_str(&text[at..whole.start()]);
            out.push_str(&with(&caps));
            at = whole.end();
        }
        out.push_str(&text[at..]);
        out
    }
}

fn next_boundary(text: &str, at: usize) -> usize {
    let mut next = at + 1;
    while next < text.len() && !text.is_char_boundary(next) {
        next += 1;
    }
    next
}

fn translate(src: &str, dot_all: bool) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let mut in_class = false;
    let mut class_start = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            let n = chars[i + 1];
            i += 2;
            match n {
                'w' => out.push_str(if in_class { "A-Za-z0-9_" } else { "[A-Za-z0-9_]" }),
                'd' => out.push_str(if in_class { "0-9" } else { "[0-9]" }),
                's' => out.push_str(if in_class { "\\s\\x{FEFF}" } else { "[\\s\\x{FEFF}]" }),
                'W' => out.push_str("[^A-Za-z0-9_]"),
                'D' => out.push_str("[^0-9]"),
                'S' => out.push_str("[^\\s\\x{FEFF}]"),
                'b' if !in_class => out.push_str("(?:(?<=[A-Za-z0-9_])(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])(?=[A-Za-z0-9_]))"),
                'B' if !in_class => out.push_str("(?:(?<=[A-Za-z0-9_])(?=[A-Za-z0-9_])|(?<![A-Za-z0-9_])(?![A-Za-z0-9_]))"),
                'u' => {
                    let hex: String = chars[i..i + 4].iter().collect();
                    i += 4;
                    out.push_str(&format!("\\x{{{hex}}}"));
                }
                'x' => {
                    let hex: String = chars[i..i + 2].iter().collect();
                    i += 2;
                    out.push_str(&format!("\\x{{{hex}}}"));
                }
                '0' => out.push_str("\\x{0}"),
                '/' => out.push('/'),
                '-' => out.push_str("\\-"),
                'n' | 't' | 'r' | 'f' | 'v' => out.push_str(&format!("\\{n}")),
                d if d.is_ascii_digit() => out.push_str(&format!("\\{d}")),
                // Unicode property classes (`u` flag) read the same in Rust.
                'p' | 'P' if chars.get(i) == Some(&'{') => {
                    let close = chars[i..].iter().position(|&c| c == '}').map_or(chars.len(), |at| i + at + 1);
                    out.push('\\');
                    out.push(n);
                    out.extend(&chars[i..close]);
                    i = close;
                }
                other => {
                    if other.is_ascii_alphanumeric() {
                        panic!("unsupported JS escape \\{other} in /{src}/");
                    }
                    out.push('\\');
                    out.push(other);
                }
            }
            continue;
        }
        if in_class {
            if c == ']' {
                in_class = false;
                out.push(']');
            } else if c == '-' || (c == '^' && i == class_start) {
                out.push(c);
            } else if c.is_ascii_punctuation() {
                out.push('\\');
                out.push(c);
            } else {
                out.push(c);
            }
            i += 1;
            continue;
        }
        match c {
            '[' => {
                if chars[i..].starts_with(&['[', '^', ']']) {
                    out.push_str("(?s:.)");
                    i += 3;
                    continue;
                }
                if chars[i..].starts_with(&['[', '\\', 's', '\\', 'S', ']']) {
                    out.push_str("(?s:.)");
                    i += 6;
                    continue;
                }
                in_class = true;
                out.push('[');
                i += 1;
                if i < chars.len() && chars[i] == '^' {
                    out.push('^');
                    i += 1;
                }
                class_start = i;
                continue;
            }
            '.' => out.push_str(if dot_all { "(?s:.)" } else { "[^\\n\\r\\x{2028}\\x{2029}]" }),
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

impl Re {
    pub fn captures_all(&self, text: &str) -> Vec<Vec<Option<(usize, usize)>>> {
        let mut out = Vec::new();
        for caps in self.0.captures_iter(text) {
            let Ok(caps) = caps else { break };
            out.push((0..caps.len()).map(|k| caps.get(k).map(|m| (m.start(), m.end()))).collect());
        }
        out
    }
}
