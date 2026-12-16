use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use super::js_regex::{self, is_space, JsRegex, Overflow};

const MAX_FOLDERS: usize = 20000;
pub(super) const SKIPPED: &str = "skipped by the ignore library (blank, comment, or trailing backslash)";

fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn push(out: &mut Vec<u16>, text: &str) {
    out.extend(text.encode_utf16());
}

fn trim_end(text: &[u16]) -> &[u16] {
    let end = text.iter().rposition(|unit| !is_space(*unit)).map_or(0, |last| last + 1);
    &text[..end]
}

fn is_ascii_word(unit: u16) -> bool {
    unit < 0x80 && (unit as u8).is_ascii_alphanumeric() || unit == 0x5F
}

fn drop_backward_ranges(class: &[u16]) -> Vec<u16> {
    let in_span = |unit: u16| (0x30..=0x7A).contains(&unit);
    let mut out = Vec::with_capacity(class.len());
    let mut index = 0;
    while index < class.len() {
        if index + 2 < class.len() && in_span(class[index]) && class[index + 1] == 0x2D && in_span(class[index + 2]) {
            if class[index] <= class[index + 2] {
                out.extend_from_slice(&class[index..index + 3]);
            }
            index += 3;
        } else {
            out.push(class[index]);
            index += 1;
        }
    }
    out
}

pub(super) fn regex_source(pattern: &[u16]) -> Result<Vec<u16>, String> {
    let untrimmed = pattern.strip_prefix(&[0xFEFF]).unwrap_or(pattern);
    let trimmed = trim_end(untrimmed);
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut lead = usize::from(trimmed.first() == Some(&0x2F));
    let deep = trimmed[lead..].starts_with(&[0x2A, 0x2A, 0x2F]);
    if deep {
        lead += 3;
    }
    let inner_slash = untrimmed.windows(2).any(|pair| pair[0] == 0x2F);
    let mut o: Vec<u16> = units(if deep {
        "^(?:.*\\/)?"
    } else if lead > 0 || inner_slash {
        "^"
    } else {
        "(?:^|\\/)"
    });
    let mut r = trimmed[lead..].to_vec();
    if trimmed.len() != untrimmed.len() && trimmed.last() == Some(&0x5C) {
        r.push(0x20);
    }
    let (mut a, mut h): (Vec<u16>, Vec<u16>) = (Vec::new(), Vec::new());
    let mut previous: Option<Vec<u16>> = None;
    let len = r.len();
    let mut at = 0;
    loop {
        let stars = if r.get(at) == Some(&0x2A) {
            let run = r[at..].iter().take_while(|unit| **unit == 0x2A).count();
            let after = r.get(at + run).filter(|unit| !matches!(**unit, 0x0A | 0x0D | 0x2028 | 0x2029));
            if after.is_some() { run } else { run - 1 }
        } else {
            0
        };
        let (f, c): (&[u16], &[u16]) = if stars > 0 {
            (&[], &[])
        } else {
            let slashes = r[at..].iter().take_while(|unit| **unit == 0x5C).count();
            let rest = &r[at + slashes..];
            let word = rest.iter().take_while(|unit| is_ascii_word(**unit)).count();
            let c = if rest.starts_with(&[0x2F, 0x2A, 0x2A]) && rest.get(3).is_none_or(|unit| *unit == 0x2F) {
                &rest[..3]
            } else if word > 0 {
                &rest[..word]
            } else {
                &rest[..rest.len().min(1)]
            };
            (&r[at..at + slashes], c)
        };
        if stars > 1_000_000 {
            return Err(js_regex::invalid("regular expression too large"));
        }
        let width = if stars > 0 { stars } else { f.len() + c.len() };
        let at_end = at + width == len;
        let x = &f[f.len() % 2..];
        let is = |text: &str| c.iter().copied().eq(text.encode_utf16());
        if !a.is_empty() && (is("]") || (stars == 0 && c.is_empty())) {
            let mut closed = std::mem::take(&mut a);
            if !h.is_empty() {
                closed.push(0x5B);
                closed.extend_from_slice(&o);
                closed.extend_from_slice(x);
                closed.extend_from_slice(c);
            } else if !c.is_empty() && x == f {
                closed.push(0x5B);
                closed.extend(drop_backward_ranges(&o));
                closed.extend_from_slice(f);
                closed.push(0x5D);
            } else {
                push(&mut closed, "[]");
            }
            o = closed;
        } else if a.is_empty() && is("[") {
            a = std::mem::take(&mut o);
            a.extend_from_slice(f);
            h = f.to_vec();
        } else if stars > 0 || is("?") || c.first() == Some(&0x2F) {
            let mut next = Vec::new();
            if !a.is_empty() {
                next.extend_from_slice(&a);
                next.push(0x5B);
            }
            next.extend_from_slice(&o);
            if is("/**") && !at_end {
                next.extend_from_slice(if f.len() > 1 { &f[1..] } else { f });
                push(&mut next, "(?:\\/[^\\/]+)*");
            } else {
                next.extend_from_slice(f);
                push(&mut next, if stars > 0 {
                    "[^\\/]*"
                } else if is("?") {
                    "[^\\/]"
                } else if is("/") {
                    "\\/"
                } else {
                    "\\/.+"
                });
            }
            o = next;
            a.clear();
        } else if is("*") && at_end {
            o.extend_from_slice(f.get(1..).unwrap_or(&[]));
            let after_slash = previous.as_deref() == Some(&[0x2F][..]) && f.len() < 2;
            push(&mut o, if after_slash { "[^/]+" } else { "[^/]*" });
        } else if !f.is_empty() && c.iter().any(|unit| is_space(*unit)) {
            if at_end && x == f {
                o.extend_from_slice(f);
            } else {
                o.extend_from_slice(x);
                o.push(0x20);
            }
        } else {
            if !f.is_empty() {
                o.extend_from_slice(f);
            } else if c.len() == 1 && ".$()+^{|*".encode_utf16().any(|special| special == c[0]) {
                o.push(0x5C);
            }
            o.extend_from_slice(c);
        }
        previous = Some(c.to_vec());
        if width == 0 {
            break;
        }
        at += width;
    }
    push(&mut o, if r.last() == Some(&0x2F) { "$" } else { "(?=$|\\/$)" });
    Ok(o)
}

fn without_negation(pattern: &str) -> &str {
    let rest = pattern.strip_prefix('!').unwrap_or(pattern);
    match rest.strip_prefix('\\') {
        Some(after) if after.starts_with(['!', '#']) => after,
        _ => rest,
    }
}

fn readable(pattern: &str) -> bool {
    !pattern.starts_with('#') && pattern.encode_utf16().any(|unit| !is_space(unit)) && {
        let mut tail = pattern.chars().rev();
        match (tail.next(), tail.next()) {
            (Some('\\'), Some('\\')) => true,
            (Some('\\'), _) | (None, _) => false,
            _ => true,
        }
    }
}

type Compiled = Arc<Result<JsRegex, String>>;

const MEMO_LIMIT: usize = 4096;

fn compile(pattern: &str) -> Compiled {
    static COMPILED: LazyLock<Mutex<HashMap<String, Compiled>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
    if let Some(hit) = COMPILED.lock().unwrap_or_else(|error| error.into_inner()).get(pattern) {
        return hit.clone();
    }
    let compiled = Arc::new(compile_uncached(pattern));
    let mut memo = COMPILED.lock().unwrap_or_else(|error| error.into_inner());
    if memo.len() >= MEMO_LIMIT {
        memo.clear();
    }
    memo.entry(pattern.to_owned()).or_insert(compiled).clone()
}

fn compile_uncached(pattern: &str) -> Result<JsRegex, String> {
    let source = regex_source(&units(without_negation(pattern)))?;
    JsRegex::new(&source, true)
}

pub(super) fn unusable(pattern: &str) -> Option<String> {
    let units = units(pattern);
    let trailing_backslash = units.last() == Some(&0x5C) && units.len().checked_sub(2).is_none_or(|before| units[before] != 0x5C);
    if units.iter().all(|unit| is_space(*unit)) || pattern.starts_with('#') || trailing_backslash {
        return Some(SKIPPED.to_owned());
    }
    compile_error(pattern)
}

pub(super) fn compile_error(pattern: &str) -> Option<String> {
    if !readable(pattern) {
        return None;
    }
    (*compile(pattern)).as_ref().err().cloned()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum GaveUp {
    TooManyFolders,
    NotRelative,
    Regex,
    TooDeep,
}

struct Line {
    negative: bool,
    sticky: bool,
    regex: Compiled,
}

fn one_folder(pattern: &str) -> bool {
    let rest = pattern.strip_prefix('!').unwrap_or(pattern);
    let body = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() || rest.starts_with('/') {
        return false;
    }
    let plain = |part: &str| part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '?' | '.' | '-'));
    match body.split_once('*') {
        Some((head, tail)) => plain(head) && plain(tail),
        None => plain(body),
    }
}

pub(super) struct Ignore {
    lines: Vec<(usize, Line)>,
}

impl Ignore {
    pub(super) fn new<'p>(patterns: impl IntoIterator<Item = &'p str>) -> Ignore {
        let lines = patterns
            .into_iter()
            .enumerate()
            .filter(|(_, pattern)| readable(pattern))
            .map(|(index, pattern)| {
                (index, Line { negative: pattern.starts_with('!'), sticky: one_folder(pattern), regex: compile(pattern) })
            })
            .collect();
        Ignore { lines }
    }

    fn own(&self, path: &[u16]) -> Result<Option<usize>, GaveUp> {
        let (mut rule, mut unignored) = (None, false);
        let folder = path[..path.len().saturating_sub(1)].iter().rposition(|unit| *unit == 0x2F).map_or(0, |slash| slash + 1);
        let sticky_start = folder.saturating_sub(1);
        for (index, line) in &self.lines {
            let consider = if line.negative { rule.is_some() || !unignored } else { rule.is_none() };
            if !consider {
                continue;
            }
            let regex = (*line.regex).as_ref().map_err(|_| GaveUp::Regex)?;
            let matched = if line.sticky { regex.is_match_at(path, sticky_start) } else { regex.is_match(path) };
            if matched.map_err(|Overflow| GaveUp::TooDeep)? {
                unignored = line.negative;
                rule = if unignored { None } else { Some(*index) };
            }
        }
        Ok(rule)
    }

    pub(super) fn test(&self, path: &str) -> Result<Option<usize>, GaveUp> {
        let path = units(path);
        let not_relative = match path.first() {
            None | Some(0x2F) => true,
            Some(0x2E) => matches!(path.get(1), None | Some(0x2F)) || (path.get(1) == Some(&0x2E) && matches!(path.get(2), None | Some(0x2F))),
            _ => false,
        };
        if not_relative {
            return Err(GaveUp::NotRelative);
        }
        let mut collapsed = Vec::with_capacity(path.len());
        for unit in &path {
            if !(*unit == 0x2F && collapsed.last() == Some(&0x2F)) {
                collapsed.push(*unit);
            }
        }
        let mut folders: Vec<usize> = Vec::new();
        let mut end = collapsed.len().saturating_sub(1);
        while let Some(slash) = collapsed[..end].iter().rposition(|unit| *unit == 0x2F).filter(|slash| *slash > 0) {
            folders.push(slash + 1);
            if folders.len() + 1 > MAX_FOLDERS {
                return Err(GaveUp::TooManyFolders);
            }
            end = slash;
        }
        for folder in folders.iter().rev() {
            if let Some(rule) = self.own(&collapsed[..*folder])? {
                return Ok(Some(rule));
            }
        }
        self.own(&path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(pattern: &str) -> String {
        String::from_utf16(&regex_source(&units(pattern)).unwrap()).unwrap()
    }

    #[test]
    fn patterns_compile_to_the_reference_sources() {
        assert_eq!(source("secrets"), "(?:^|\\/)secrets(?=$|\\/$)");
        assert_eq!(source("build/"), "(?:^|\\/)build\\/$");
        assert_eq!(source("a/**/b"), "^a(?:\\/[^\\/]+)*\\/b(?=$|\\/$)");
        assert_eq!(source("**/x.pem"), "^(?:.*\\/)?x\\.pem(?=$|\\/$)");
        assert_eq!(source("*.env"), "(?:^|\\/)[^\\/]*\\.env(?=$|\\/$)");
        assert_eq!(source("src/*"), "^src\\/[^/]+(?=$|\\/$)");
        assert_eq!(source("[z-a0-9]x"), "(?:^|\\/)[0-9]x(?=$|\\/$)");
    }

    #[test]
    fn a_later_negation_takes_back_an_earlier_match_but_not_a_folders() {
        let ignore = Ignore::new(["*.env", "!example.env", "secrets", "!secrets/public"]);
        assert_eq!(ignore.test("a/prod.env"), Ok(Some(0)));
        assert_eq!(ignore.test("a/example.env"), Ok(None));
        assert_eq!(ignore.test("secrets/public"), Ok(Some(2)));
        let reordered = Ignore::new(["!example.env", "*.env"]);
        assert_eq!(reordered.test("example.env"), Ok(Some(1)));
    }

    #[test]
    fn a_path_below_too_many_folders_gives_up() {
        let ignore = Ignore::new(["x"]);
        let deep = "a/".repeat(MAX_FOLDERS) + "x";
        assert_eq!(ignore.test(&deep), Err(GaveUp::TooManyFolders));
        let shallow = "a/".repeat(MAX_FOLDERS - 1) + "x";
        assert!(matches!(ignore.test(&shallow), Ok(Some(0))));
    }

    #[test]
    fn unusable_patterns_name_their_reason() {
        assert_eq!(unusable("# note").as_deref(), Some(SKIPPED));
        assert_eq!(unusable("dir\\").as_deref(), Some(SKIPPED));
        assert_eq!(unusable("[é-a]").as_deref(), Some("Invalid regular expression: range out of order in character class"));
        assert_eq!(unusable("\\\\(x").as_deref(), Some("Invalid regular expression: missing )"));
        assert_eq!(unusable("ok/*.txt"), None);
    }
}
