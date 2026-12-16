use regex::Regex;
use serde_json::Value;

use crate::bash_ast::rules::js_trim;

pub(crate) fn frontmatter_globs(raw: &str) -> Option<Vec<String>> {
    let parsed = crate::agent_import::frontmatter::parse(raw);
    if !parsed.matched {
        return None;
    }
    globs_of(parsed.frontmatter.get("paths")?)
}

pub(crate) fn globs_of(paths: &Value) -> Option<Vec<String>> {
    let mut globs = Vec::new();
    let mut budget = Budget { results: BRACE_RESULTS, bytes: BRACE_BYTES };
    collect(paths, &mut budget, &mut globs);
    let globs: Vec<String> = globs
        .into_iter()
        .map(|glob| glob.strip_suffix("/**").map(str::to_string).unwrap_or(glob))
        .filter(|glob| !glob.is_empty())
        .collect();
    if globs.iter().all(|glob| glob == "**") {
        return None;
    }
    Some(globs)
}

/// What one `paths` value may expand to, shared by all its patterns
/// (2.1.337 `owo`/`Y`/`H` at byte 331519241: `{results: 1000, bytes: 4194304}`;
/// the warning text is in 2.1.346 at byte 81588348).
struct Budget {
    results: i64,
    bytes: i64,
}

const BRACE_RESULTS: i64 = 1000;
const BRACE_BYTES: i64 = 4_194_304;

fn collect(value: &Value, budget: &mut Budget, out: &mut Vec<String>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| collect(item, budget, out)),
        Value::String(text) => {
            let mut depth = 0i32;
            let mut current = String::new();
            let mut parts = Vec::new();
            for ch in text.chars() {
                match ch {
                    '{' => {
                        depth += 1;
                        current.push(ch);
                    }
                    '}' => {
                        depth -= 1;
                        current.push(ch);
                    }
                    ',' if depth == 0 => {
                        parts.push(std::mem::take(&mut current));
                    }
                    _ => current.push(ch),
                }
            }
            parts.push(current);
            for part in parts {
                let part = js_trim(&part);
                if !part.is_empty() {
                    out.extend(expand_braces(part, budget));
                }
            }
        }
        _ => {}
    }
}

fn utf16_len(text: &str) -> i64 {
    text.encode_utf16().count() as i64
}

/// The first `units` UTF-16 units of `text`, without a split surrogate pair.
fn utf16_head(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, ch) in text.char_indices() {
        used += ch.len_utf16();
        if used > units {
            return &text[..at];
        }
    }
    text
}

/// 2.1.337 `q` (byte 331519241): expands the first brace group of each
/// pending pattern, depth first, until the shared budget runs out; then the
/// whole pattern is kept unexpanded.
fn expand_braces(pattern: &str, budget: &mut Budget) -> Vec<String> {
    if !pattern.contains('{') {
        return vec![pattern.to_string()];
    }
    let width = utf16_len(pattern);
    let mut done = Vec::new();
    let mut pending = vec![pattern.to_string()];
    while let Some(text) = pending.pop() {
        let Some(open) = text.find('{') else {
            done.push(text);
            continue;
        };
        let mut depth = 0;
        let mut close = None;
        let mut commas = Vec::new();
        for (at, byte) in text.bytes().enumerate().skip(open) {
            match byte {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(at);
                        break;
                    }
                }
                b',' if depth == 1 => commas.push(at),
                _ => {}
            }
        }
        let Some(close) = close.filter(|close| *close > open + 1) else {
            done.push(text);
            continue;
        };
        budget.bytes -= utf16_len(&text);
        let held = (done.len() + pending.len() + commas.len() + 1) as i64;
        if budget.bytes < 0 || held > budget.results || held * width > budget.bytes {
            crate::skills::debug_log_at(
                "WARN",
                &format!("Brace pattern expansion exceeds the budget; using it unexpanded: {}", utf16_head(pattern, 256)),
            );
            return vec![pattern.to_string()];
        }
        let (head, tail) = (&text[..open], &text[close + 1..]);
        let mut from = close;
        for at in commas.iter().rev().copied().chain([open]) {
            pending.push(format!("{head}{}{tail}", js_trim(&text[at + 1..from])));
            from = at;
        }
    }
    budget.results -= done.len() as i64;
    budget.bytes -= done.len() as i64 * width;
    done
}

struct Rule {
    negated: bool,
    regex: Regex,
}

pub(crate) struct Matcher {
    rules: Vec<Rule>,
}

impl Matcher {
    pub(crate) fn new(globs: &[String]) -> Matcher {
        Matcher { rules: globs.iter().filter_map(|glob| rule(glob)).collect() }
    }

    pub(crate) fn ignores(&self, path: &str) -> bool {
        let parts: Vec<&str> = path.split('/').collect();
        // A directory that is ignored hides everything under it.
        for end in 1..parts.len() {
            let dir = format!("{}/", parts[..end].join("/"));
            if self.test(&dir) == Some(true) {
                return true;
            }
        }
        self.test(path) == Some(true)
    }

    fn test(&self, path: &str) -> Option<bool> {
        let mut result = None;
        for rule in &self.rules {
            if rule.regex.is_match(path) {
                result = Some(!rule.negated);
            }
        }
        result
    }
}

fn rule(line: &str) -> Option<Rule> {
    let mut line = line.trim_end_matches(' ');
    if line.is_empty() || (line.starts_with('#') && !line.starts_with("\\#")) {
        return None;
    }
    let mut negated = false;
    if let Some(rest) = line.strip_prefix('!') {
        negated = true;
        line = rest;
    } else if let Some(rest) = line.strip_prefix("\\!") {
        line = rest;
        let mut literal = String::from("!");
        literal.push_str(line);
        return build(&literal, false);
    }
    if let Some(rest) = line.strip_prefix("\\#") {
        let mut literal = String::from("#");
        literal.push_str(rest);
        return build(&literal, negated);
    }
    build(line, negated)
}

fn build(pattern: &str, negated: bool) -> Option<Rule> {
    // A slash anywhere but the end anchors the pattern to the project.
    let trimmed = pattern.strip_suffix('/').unwrap_or(pattern);
    let anchored = trimmed.contains('/');
    let body = pattern.strip_prefix('/').unwrap_or(pattern);
    let chars: Vec<char> = body.chars().collect();
    let mut out = String::from("^");
    if !anchored {
        out.push_str("(?:.*/)?");
    }
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        let rest = &chars[index..];
        let starts = |text: &str| rest.iter().take(text.len()).collect::<String>() == text;
        if index == 0 && starts("**/") {
            out.push_str("(?:.*/)?");
            index += 3;
        } else if starts("/**/") {
            out.push_str("/(?:.*/)?");
            index += 4;
        } else if starts("/**") && index + 3 == chars.len() {
            out.push_str("/.*");
            index += 3;
        } else if ch == '*' {
            out.push_str("[^/]*");
            while chars.get(index + 1) == Some(&'*') {
                index += 1;
            }
            index += 1;
        } else if ch == '?' {
            out.push_str("[^/]");
            index += 1;
        } else if ch == '[' {
            match chars[index + 1..].iter().position(|c| *c == ']').filter(|end| *end > 0) {
                Some(end) => {
                    let class: String = chars[index + 1..index + 1 + end].iter().collect();
                    let class = class.strip_prefix('!').map(|rest| format!("^{rest}")).unwrap_or(class);
                    out.push('[');
                    out.push_str(&class.replace('\\', "\\\\"));
                    out.push(']');
                    index += end + 2;
                }
                None => {
                    out.push_str("\\[");
                    index += 1;
                }
            }
        } else if ch == '\\' && index + 1 < chars.len() {
            out.push_str(&regex::escape(&chars[index + 1].to_string()));
            index += 2;
        } else {
            out.push_str(&regex::escape(&ch.to_string()));
            index += 1;
        }
    }
    out.push_str("(?:$|/$)");
    // A rule that names directories only (`docs/`) matches the path with its
    // trailing slash, which the pattern's own slash already spells.
    Regex::new(&out).ok().map(|regex| Rule { negated, regex })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn matches(globs: Value, path: &str) -> bool {
        Matcher::new(&globs_of(&globs).expect("conditional")).ignores(path)
    }

    #[test]
    fn globs_follow_gitignore_rules() {
        assert!(matches(json!(["**/*.ts"]), "src/a/b.ts"));
        assert!(matches(json!("*.ts"), "deep/dir/b.ts"));
        assert!(!matches(json!("*.ts"), "b.tsx"));
        assert!(matches(json!(["src/**"]), "lib/src/a.rs"));
        assert!(matches(json!("{a,b}/*.md, docs/"), "b/x.md"));
        assert!(matches(json!("{a,b}/*.md, docs/"), "docs/guide/x.txt"));
        assert!(!matches(json!("/src/*.rs"), "lib/src/a.rs"));
        assert!(matches(json!("/src/*.rs"), "src/a.rs"));
        assert!(!matches(json!(["*.md", "!README.md"]), "README.md"));
    }

    #[test]
    fn a_rule_of_double_stars_always_applies() {
        assert_eq!(globs_of(&json!(["**", "**/**"])), None);
        assert_eq!(globs_of(&json!("src/**")), Some(vec!["src".to_string()]));
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn braces_expand_like_the_reference() {
        let globs = |value: Value| globs_of(&value).unwrap();
        assert_eq!(globs(json!("{a,b}/*.md")), strings(&["a/*.md", "b/*.md"]));
        assert_eq!(globs(json!("src/{ a , b }.ts")), strings(&["src/a.ts", "src/b.ts"]));
        assert_eq!(globs(json!("{a}{b,c}")), strings(&["ab", "ac"]));
        assert_eq!(globs(json!("{}x")), strings(&["{}x"]));
        assert_eq!(globs(json!("x{a,{b,c}}y")), strings(&["xay", "xby", "xcy"]));
        assert_eq!(globs(json!("{a,b")), strings(&["{a,b"]));
        assert_eq!(globs(json!("{,}z")), strings(&["z", "z"]));
        assert_eq!(globs(json!(["{a,b}", "\u{FEFF}c\u{FEFF}"])), strings(&["a", "b", "c"]));
    }

    #[test]
    fn brace_expansion_stops_at_the_reference_budget() {
        // 2^30 alternatives: the reference keeps the pattern unexpanded.
        let wide = "{a,b}".repeat(30);
        let started = std::time::Instant::now();
        assert_eq!(globs_of(&json!(wide.clone())), Some(vec![wide.clone()]));
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
        // 2^9 = 512 fit; a second such pattern in the same value overruns the
        // shared 1000 results.
        let nine = "{a,b}".repeat(9);
        assert_eq!(globs_of(&json!(nine.clone())).unwrap().len(), 512);
        let both = globs_of(&json!([nine.clone(), format!("x{nine}")])).unwrap();
        assert_eq!(both.len(), 513);
        assert_eq!(both.last().unwrap(), &format!("x{nine}"));
    }

    #[test]
    fn brace_expansion_budget_boundaries() {
        // 1000 results fit; 1001 keep the pattern unexpanded.
        let group = |count: usize| format!("{{{}}}", vec!["a"; count].join(","));
        assert_eq!(globs_of(&json!(group(1000))).unwrap(), vec!["a".to_string(); 1000]);
        assert_eq!(globs_of(&json!(group(1001))).unwrap(), vec![group(1001)]);
        // Bytes: two results of a pattern W units wide fit while 3·W ≤ 4 MiB,
        // after the W the expanded text itself costs.
        let padded = |pad: usize| format!("{}{{a,b}}", "x".repeat(pad));
        let fits = padded(4_194_304 / 3 - 5);
        let expanded = globs_of(&json!(fits.clone())).unwrap();
        assert_eq!(expanded.len(), 2);
        assert!(expanded[0].ends_with("xa") && expanded[1].ends_with("xb"));
        let over = padded(4_194_304 / 3 - 4);
        assert_eq!(globs_of(&json!(over.clone())).unwrap(), vec![over]);
    }
}
