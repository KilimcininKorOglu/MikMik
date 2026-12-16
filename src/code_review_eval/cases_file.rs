use std::sync::LazyLock;

use serde_json::Value;

use super::format::{canonical, regex_escape};
use super::place::{inside_repo, FsError, Place};
use super::schema::{cases_yaml, read_cases, Case, CASES_FILE};
use super::yaml_out::stringify;

pub(crate) const REWRITTEN: &str = "cases.yaml was written anew, so its comments and layout are gone.";

pub(crate) struct Rewritten {
    pub(crate) text: String,
    pub(crate) kept_layout: bool,
}

fn chars(line: &str) -> Vec<char> {
    line.chars().collect()
}

fn first_solid(line: &str) -> Option<usize> {
    line.chars().position(|c| !c.is_whitespace())
}

fn prefix(line: &str, n: usize) -> String {
    line.chars().take(n).collect()
}

fn block_end(lines: &[String], from: usize, indent: isize) -> usize {
    let mut end = from + 1;
    for (index, line) in lines.iter().enumerate().skip(from + 1) {
        let solid = first_solid(line);
        let at = chars(line);
        match solid {
            Some(g) if g as isize > indent || g as isize == indent && at[g] == '-' => end = index + 1,
            Some(g) if at[g] != '#' => break,
            _ => {}
        }
    }
    end
}

fn key_line(lines: &mut Vec<String>, from: usize, indent: usize, key: &str) -> usize {
    let end = block_end(lines, from, indent as isize - 1);
    let found = lines.iter().enumerate().position(|(m, line)| {
        m >= from && m < end && prefix(line, indent).chars().all(|c| c.is_whitespace() || c == '-') && chars(line)[indent.min(chars(line).len())..].iter().collect::<String>().starts_with(&format!("{key}:"))
    });
    if let Some(at) = found {
        return at;
    }
    lines.insert(end, format!("{}{key}:", " ".repeat(indent)));
    end
}

fn append_items(lines: &mut Vec<String>, at: usize, indent: usize, items: &[Value]) {
    static EMPTY: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r":\s*\[\s*\]").expect("empty list"));
    lines[at] = EMPTY.replace(&lines[at], ":").into_owned();
    let end = block_end(lines, at, indent as isize);
    let dash = lines[at + 1..end].iter().find(|line| line.trim_start().starts_with('-')).and_then(|line| line.chars().position(|c| c == '-'));
    let pad = " ".repeat(dash.unwrap_or(indent + 2));
    let text = stringify(&Value::Array(items.to_vec()));
    let added: Vec<String> = text.trim_end().split('\n').map(|line| format!("{pad}{line}")).collect();
    lines.splice(end..end, added);
}

pub(crate) fn rewrite(text: &str, cases: &[Case]) -> Rewritten {
    static COMMENT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#":\s*(?:"(?:[^"\\]|\\.)*"|'[^']*(?:''[^']*)*'|.*?)(\s+#.*)?$"#).expect("comment")
    });
    static EMPTY_CASES: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?m)^cases:[ \t]*\[\][ \t]*(#.*)?$").expect("empty cases"));
    static BARE_CASES: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?m)^cases: $").expect("bare cases"));
    static FIRST_DASH: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?m)^([ \t]*)- ").expect("first dash"));
    let parsed = read_cases(text, CASES_FILE);
    if let Ok(old) = &parsed {
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let mut lines: Vec<String> = text.split(eol).map(str::to_string).collect();
        let mut from = 0;
        for (index, was) in old.iter().enumerate() {
            let pattern = format!(r#"^\s*(?:-\s+)?name:\s*(['"]?){}\1\s*(?:#.*)?$"#, regex_escape(&was.name));
            let Ok(name_line) = fancy_regex::Regex::new(&pattern) else { continue };
            let Some(at) = lines.iter().enumerate().position(|(i, line)| i >= from && name_line.is_match(line).unwrap_or(false)) else { continue };
            let now = cases.get(index).unwrap_or(was);
            let indent = lines[at].find("name:").map_or(0, |b| lines[at][..b].chars().count());
            let start = (0..=at).rev().find(|&i| prefix(&lines[i], indent).trim_start().starts_with('-')).unwrap_or(0);
            if was.split.is_none() && now.split.as_deref() == Some("test") {
                lines.insert(at + 1, format!("{}split: test", " ".repeat(indent)));
            }
            let added_findings: Vec<Value> = now.expected_findings.iter().skip(was.expected_findings.len()).map(|f| f.value()).collect();
            if !added_findings.is_empty() {
                let key = key_line(&mut lines, start, indent, "expected_findings");
                append_items(&mut lines, key, indent, &added_findings);
            }
            let held = was.labels.as_ref().map_or(0, Vec::len);
            let added_labels: Vec<Value> = now.labels.iter().flatten().skip(held).map(|l| l.value()).collect();
            if !added_labels.is_empty() {
                let key = key_line(&mut lines, start, indent, "labels");
                append_items(&mut lines, key, indent, &added_labels);
            }
            if let Some(source) = now.source.as_ref().filter(|s| was.source.as_ref() != Some(*s)) {
                let key = key_line(&mut lines, start, indent, "source");
                let line = lines[key].clone();
                let end = block_end(&lines, key, indent as isize);
                let comment = COMMENT.captures(&line).and_then(|c| c.get(1)).map_or("", |m| m.as_str()).to_string();
                let mut one = serde_json::Map::new();
                one.insert("source".into(), Value::from(source.clone()));
                let written = format!("{}{}{comment}", prefix(&line, indent), stringify(&Value::Object(one)).trim_end());
                lines.splice(key..end, [written]);
            }
            from = block_end(&lines, start, indent as isize - 1);
        }
        let joined = lines.join(eol);
        let joined = EMPTY_CASES.replace(&joined, "cases: $1").into_owned();
        let joined = BARE_CASES.replace(&joined, "cases:").into_owned();
        let added_text = cases_yaml(&cases[old.len().min(cases.len())..]);
        let mut added: Vec<&str> = added_text.trim_end().split('\n').collect();
        added.remove(0);
        let lead = added.first().map_or(0, |line| line.len() - line.trim_start_matches(char::is_whitespace).len());
        let dash = FIRST_DASH.captures(&joined).and_then(|c| c.get(1)).map_or_else(|| " ".repeat(lead), |m| m.as_str().to_string());
        let body = joined.strip_suffix(eol).unwrap_or(&joined).to_string();
        let mut parts = vec![body];
        if !old.is_empty() && !added.is_empty() {
            parts.push(String::new());
        }
        parts.extend(added.iter().map(|line| format!("{dash}{}", &line[lead.min(line.len())..])));
        parts.push(String::new());
        let candidate = parts.join(eol);
        if let Ok(back) = read_cases(&candidate, CASES_FILE) {
            let same = |list: &[Case]| canonical(&Value::Array(list.iter().map(Case::value).collect()));
            if same(&back) == same(cases) {
                return Rewritten { text: candidate, kept_layout: true };
            }
        }
    }
    let doc = if parsed.is_ok() { crate::agent_import::yaml::parse(text).ok() } else { None };
    let mut map = match doc {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    map.insert("cases".into(), Value::Array(cases.iter().map(Case::value).collect()));
    Rewritten { text: stringify(&Value::Object(map)), kept_layout: false }
}

pub(crate) fn write_cases(place: &Place, text: &str) -> Result<(), FsError> {
    let real = inside_repo(&place.repo_dir, &place.eval_dir.join(CASES_FILE))?;
    if real.file_name().and_then(|n| n.to_str()) != Some(CASES_FILE) {
        return Err(FsError::plain(
            "it is a link to a file that isn't named cases.yaml: point it at a file of that name, or replace the link with the file",
        ));
    }
    let mode = crate::platform::mode(&std::fs::metadata(&real).map_err(|error| FsError::io(&error, "stat", &real))?) & 0o777;
    super::store::write_atomic(&real, text.as_bytes(), Some(mode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_review_eval::schema::{Expected, Label};

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";
    const C: &str = "3333333333333333333333333333333333333333";

    #[test]
    fn a_label_and_a_new_case_keep_the_comments() {
        let text = format!(
            "# the set\ncases:\n  - name: one   # first\n    base: \"{A}\"\n    head: \"{B}\"\n    expected_findings: []\n"
        );
        let mut cases = read_cases(&text, CASES_FILE).unwrap();
        cases[0].labels = Some(vec![Label { answer: "real".into(), file: "a.rs".into(), line: Some(3), summary: "s".into(), extra: Default::default() }]);
        cases.push(Case {
            name: "two".into(),
            base: A.into(),
            head: C.into(),
            expected_findings: vec![Expected { file: "b.rs".into(), line: None, severity: "important".into(), summary: "x".into(), failure_scenario: String::new(), extra: Default::default() }],
            labels: None,
            source: None,
            split: None,
            extra: Default::default(),
        });
        let out = rewrite(&text, &cases);
        assert!(out.kept_layout, "{}", out.text);
        assert!(out.text.starts_with("# the set\ncases:\n  - name: one   # first\n"));
        assert_eq!(read_cases(&out.text, CASES_FILE).unwrap(), cases);
    }
}
