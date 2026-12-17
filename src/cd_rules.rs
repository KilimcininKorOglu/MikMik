use regex::Regex;
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq)]
pub(crate) enum Check {
    Allowed,
    Blocked { rule: String, source: String },
    Outside { patterns: Vec<String> },
}

pub(crate) fn source_label(name: &str) -> &'static str {
    match name {
        "userSettings" => "user settings",
        "projectSettings" => "shared project settings",
        "localSettings" => "project local settings",
        "flagSettings" => "command line arguments",
        "policySettings" => "managed settings",
        _ => "settings",
    }
}

struct Rule {
    content: Option<String>,
    source: String,
    root: PathBuf,
    cwd: PathBuf,
}

fn rules(behavior: &str, cwd: &Path) -> Vec<Rule> {
    let mut out = Vec::new();
    for (name, settings) in crate::config::settings_sources() {
        let root = match name.as_str() {
            "projectSettings" | "localSettings" => cwd.to_path_buf(),
            _ => crate::config::config_dir(),
        };
        let Some(list) = settings.pointer(&format!("/permissions/{behavior}")).and_then(Value::as_array) else {
            continue;
        };
        for entry in list.iter().filter_map(Value::as_str) {
            let entry = entry.trim();
            if entry == "Cd" {
                out.push(Rule { content: None, source: name.clone(), root: root.clone(), cwd: cwd.to_path_buf() });
            } else if let Some(content) = entry.strip_prefix("Cd(").and_then(|rest| rest.strip_suffix(')')) {
                out.push(Rule { content: Some(content.to_string()), source: name.clone(), root: root.clone(), cwd: cwd.to_path_buf() });
            }
        }
    }
    out
}

fn pattern_regex(pattern: &str) -> Option<Regex> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::from("^");
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if index == 0 && ch == '*' && chars.get(1) == Some(&'*') && chars.get(2) == Some(&'/') {
            out.push_str("(?:.*/)?");
            index += 3;
            continue;
        }
        if ch == '/' && chars.get(index + 1) == Some(&'*') && chars.get(index + 2) == Some(&'*') {
            out.push_str("(/.*)?");
            index += 3;
            continue;
        }
        if ch == '*' {
            if chars.get(index + 1) == Some(&'*') {
                out.push_str(".*");
                index += 2;
            } else {
                out.push_str("[^/]+");
                index += 1;
            }
            continue;
        }
        if "\\^$.|?+()[]{}".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
        index += 1;
    }
    out.push('$');
    Regex::new(&format!("(?i){out}")).ok()
}

fn matches(rule: &Rule, pattern: &str, candidate: &Path) -> bool {
    let (root, relative): (PathBuf, &str) = if let Some(rest) = pattern.strip_prefix("//") {
        (PathBuf::from("/"), rest)
    } else if let Some(rest) = pattern.strip_prefix("~/") {
        (crate::platform::home_dir().unwrap_or_default(), rest)
    } else if let Some(rest) = pattern.strip_prefix('/') {
        (rule.root.clone(), rest)
    } else {
        (rule.cwd.clone(), pattern.strip_prefix("./").unwrap_or(pattern))
    };
    let relative = relative.replace("//", "/");
    let relative = relative.trim_start_matches('/').trim_end_matches('/').to_string();
    let Some(regex) = pattern_regex(&relative) else { return false };
    let Ok(under) = candidate.strip_prefix(&root) else { return false };
    let under = under.to_string_lossy();
    regex.is_match(&under)
}

pub(crate) fn check(requested: &Path, canonical: &Path, cwd: &Path) -> Check {
    for rule in rules("deny", cwd) {
        let blocked = match &rule.content {
            None => true,
            Some(pattern) => matches(&rule, pattern, requested) || matches(&rule, pattern, canonical),
        };
        if blocked {
            let text = rule.content.as_ref().map_or_else(|| "Cd".to_string(), |content| format!("Cd({content})"));
            return Check::Blocked { rule: text, source: source_label(&rule.source).to_string() };
        }
    }
    let allows = rules("allow", cwd);
    if allows.is_empty() {
        return Check::Allowed;
    }
    for rule in &allows {
        match &rule.content {
            None => return Check::Allowed,
            Some(pattern) if matches(rule, pattern, canonical) => return Check::Allowed,
            _ => {}
        }
    }
    Check::Outside { patterns: allows.iter().filter_map(|rule| rule.content.clone()).collect() }
}

pub(crate) fn refusal(directory: &str, check: &Check, bold: impl Fn(&str) -> String) -> String {
    match check {
        Check::Blocked { rule, source } if rule == "Cd" => format!(
            "Can't move to {} \u{2014} /cd is turned off by the {} rule in {source}. Update the rule in /permissions to move between directories again.",
            bold(directory),
            bold(rule)
        ),
        Check::Blocked { rule, source } => format!(
            "Can't move to {} \u{2014} it's excluded by the {} rule in {source}. Pick a directory outside that rule, or update it in /permissions.",
            bold(directory),
            bold(rule)
        ),
        Check::Outside { patterns } => format!(
            "Can't move to {} \u{2014} /cd is limited to directories matching {}. Pick a matching directory, or add a Cd rule in /permissions.",
            bold(directory),
            patterns.iter().map(|pattern| bold(pattern)).collect::<Vec<_>>().join(", ")
        ),
        Check::Allowed => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(root: &str) -> Rule {
        Rule { content: None, source: "userSettings".into(), root: PathBuf::from(root), cwd: PathBuf::from("/work/app") }
    }

    #[test]
    fn patterns_match_relative_to_their_root() {
        let user = rule("/home/u/.claude");
        assert!(matches(&user, "**", Path::new("/work/app/a/b")));
        assert!(!matches(&user, "**", Path::new("/elsewhere")));
        assert!(matches(&user, "//work/**", Path::new("/work/app")));
        assert!(matches(&user, "//work/**", Path::new("/work")));
        assert!(!matches(&user, "//work/**", Path::new("/workshop")));
        assert!(matches(&user, "src/*", Path::new("/work/app/src/x")));
        assert!(!matches(&user, "src/*", Path::new("/work/app/src/x/y")));
        assert!(matches(&user, "/sub/**", Path::new("/home/u/.claude/sub/q")));
        assert!(!matches(&user, "/nowhere/**", Path::new("/home/u/.claude/else")));
    }

    #[test]
    fn refusal_sentences_name_the_rule_and_the_way_out() {
        let blocked = Check::Blocked { rule: "Cd".into(), source: "user settings".into() };
        assert!(refusal("/x", &blocked, |s| s.to_string()).contains("/cd is turned off by the Cd rule in user settings"));
        let blocked = Check::Blocked { rule: "Cd(**)".into(), source: "user settings".into() };
        assert!(refusal("/x", &blocked, |s| s.to_string()).contains("it's excluded by the Cd(**) rule in user settings"));
        let outside = Check::Outside { patterns: vec!["/a/**".into(), "/b/**".into()] };
        assert!(refusal("/x", &outside, |s| s.to_string()).contains("limited to directories matching /a/**, /b/**"));
    }
}
