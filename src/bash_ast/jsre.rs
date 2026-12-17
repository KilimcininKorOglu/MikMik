use fancy_regex::{Regex, RegexBuilder};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

pub struct Re(Option<Arc<Regex>>);

thread_local! {
    static FAILURES: Cell<u64> = const { Cell::new(0) };
    #[cfg(test)]
    static FAIL_NEXT: Cell<bool> = const { Cell::new(false) };
}

/// Synchronous safety decisions combine positive and negative tests, often
/// several calls deep. A failed match invalidates the *whole* decision, not
/// just that predicate. Nested guards observe the same failure; a later
/// decision (even on the same worker) starts with a fresh snapshot.
pub(crate) fn checked<T>(decide: impl FnOnce() -> T) -> Result<T, ()> {
    let before = FAILURES.get();
    let value = decide();
    if FAILURES.get() == before { Ok(value) } else { Err(()) }
}

#[cfg(test)]
pub(crate) fn fail_next<T>(decide: impl FnOnce() -> T) -> T {
    FAIL_NEXT.set(true);
    let result = decide();
    assert!(!FAIL_NEXT.replace(false), "no regex operation ran");
    result
}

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

const COMPILED_KEPT: usize = 256;
const CACHE_KEY_BYTES: usize = 4096;
const MAX_PATTERN_BYTES: usize = 64 * 1024;

pub fn re(src: &str, flags: &str) -> Re {
    compile(src, flags, true)
}

/// One-off patterns containing input text must not retain it in the shared cache.
pub(crate) fn uncached(src: &str, flags: &str) -> Re {
    compile(src, flags, false)
}

fn compile(src: &str, flags: &str, cache: bool) -> Re {
    if src.len() > MAX_PATTERN_BYTES || flags.len() > 16 {
        return Re(None);
    }
    let cacheable = cache && src.len() + flags.len() <= CACHE_KEY_BYTES;
    if cacheable {
        let compiled = COMPILED.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(regex) = compiled.get(flags).and_then(|by_source| by_source.get(src)) {
            return Re(Some(Arc::clone(regex)));
        }
    }
    let Some(translated) = translate(src, flags.contains('s')) else { return Re(None) };
    let Ok(regex) = RegexBuilder::new(&translated)
        .case_insensitive(flags.contains('i'))
        .multi_line(flags.contains('m'))
        .backtrack_limit(1_000_000)
        .delegate_size_limit(10 * 1024 * 1024)
        .delegate_dfa_size_limit(2 * 1024 * 1024)
        .build()
    else { return Re(None) };
    let regex = Arc::new(regex);
    if !cacheable {
        return Re(Some(regex));
    }
    let mut compiled = COMPILED.lock().unwrap_or_else(|error| error.into_inner());
    if compiled.values().map(HashMap::len).sum::<usize>() >= COMPILED_KEPT {
        compiled.clear();
    }
    compiled.entry(flags.to_string()).or_default().insert(src.to_string(), Arc::clone(&regex));
    Re(Some(regex))
}

impl Re {
    // Empty intermediate values let the parser finish its normal cleanup.
    // Never publish or memoize a security decision without `checked`.
    fn run<T: Default>(&self, operation: impl FnOnce(&Regex) -> fancy_regex::Result<T>) -> T {
        #[cfg(test)]
        let failed = FAIL_NEXT.replace(false);
        #[cfg(not(test))]
        let failed = false;
        if !failed {
            if let Some(regex) = &self.0 {
                if let Ok(value) = operation(regex) {
                    return value;
                }
            }
        }
        FAILURES.set(FAILURES.get().wrapping_add(1));
        T::default()
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.run(|regex| regex.is_match(text))
    }

    pub fn find_from(&self, text: &str, pos: usize) -> Option<(usize, usize)> {
        self.run(|regex| regex.find_from_pos(text, pos)).map(|m| (m.start(), m.end()))
    }

    pub fn sticky(&self, text: &str, pos: usize) -> Option<(usize, usize)> {
        self.find_from(text, pos).filter(|&(start, _)| start == pos)
    }

    pub fn captures<'t>(&self, text: &'t str) -> Option<fancy_regex::Captures<'t>> {
        self.run(|regex| regex.captures(text))
    }

    pub fn captures_from<'t>(&self, text: &'t str, pos: usize) -> Option<fancy_regex::Captures<'t>> {
        self.run(|regex| regex.captures_from_pos(text, pos))
    }

    pub fn find_all(&self, text: &str) -> Vec<(usize, usize)> {
        self.run(|regex| {
            let mut out = Vec::new();
            let mut pos = 0;
            while pos <= text.len() {
                let Some(m) = regex.find_from_pos(text, pos)? else { break };
                out.push((m.start(), m.end()));
                pos = if m.end() == m.start() { next_boundary(text, m.end()) } else { m.end() };
            }
            Ok(out)
        })
    }

    pub fn replace_all(&self, text: &str, with: &str) -> String {
        self.run(|regex| regex.try_replacen(text, 0, with)).into_owned()
    }

    pub fn replace_with(&self, text: &str, with: impl FnMut(&fancy_regex::Captures) -> String) -> String {
        self.run(|regex| regex.try_replacen(text, 0, with)).into_owned()
    }
}

fn next_boundary(text: &str, at: usize) -> usize {
    let mut next = at + 1;
    while next < text.len() && !text.is_char_boundary(next) {
        next += 1;
    }
    next
}

fn translate(src: &str, dot_all: bool) -> Option<String> {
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
                    let hex: String = chars.get(i..i + 4)?.iter().collect();
                    i += 4;
                    out.push_str(&format!("\\x{{{hex}}}"));
                }
                'x' => {
                    let hex: String = chars.get(i..i + 2)?.iter().collect();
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
                        return None;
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
    Some(out)
}

impl Re {
    pub fn captures_all(&self, text: &str) -> Vec<Vec<Option<(usize, usize)>>> {
        self.run(|regex| {
            let mut out = Vec::new();
            for caps in regex.captures_iter(text) {
                let caps = caps?;
                out.push((0..caps.len()).map(|k| caps.get(k).map(|m| (m.start(), m.end()))).collect());
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_failure_invalidates_nested_decisions_not_later_requests() {
        for pattern in ["(", r"\u1", r"\x", r"\q", &"x".repeat(MAX_PATTERN_BYTES + 1)] {
            let invalid = re(pattern, "");
            assert_eq!(checked(|| checked(|| !invalid.is_match("text"))), Err(()));
            assert_eq!(checked(|| invalid.is_match("text")), Err(()));
        }
        assert_eq!(checked(|| !re("deny", "").is_match("safe")), Ok(true));
    }

    #[test]
    fn regex_failure_discards_partial_scans_and_replacements_on_backtrack_limit() {
        let regex = RegexBuilder::new(r"ok|(?:(?=a)a)+b").backtrack_limit(1).build().unwrap();
        let tail = "aaaaaaaaaaaaaaaa";
        let text = "okaaaaaaaaaaaaaaaa";
        assert_eq!(regex.find(text).unwrap().unwrap().as_str(), "ok");
        assert!(regex.is_match(tail).is_err());
        let r = Re(Some(Arc::new(regex)));
        assert_eq!(checked(|| r.is_match(tail)), Err(()));
        assert!(checked(|| r.captures(tail)).is_err());
        assert!(checked(|| r.captures_from(text, 2)).is_err());
        assert!(checked(|| r.sticky(text, 2)).is_err());
        assert!(checked(|| r.find_all(text)).is_err());
        assert!(checked(|| r.captures_all(text)).is_err());
        assert!(checked(|| r.replace_all(text, "x")).is_err());
        assert!(checked(|| r.replace_with(text, |_| "x".into())).is_err());
    }
}
