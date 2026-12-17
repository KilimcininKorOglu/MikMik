use serde_json::Value;

const SERVER: &str = "github";
const PREFIX: &str = "mcp__github__";
const GUARD_EVENTS: [&str; 2] = ["PreToolUse", "PermissionRequest"];
const MATCHER_MAX: usize = 300;

fn names_github(rule: &Value) -> bool {
    let Some(rule) = rule.as_str() else { return false };
    let rule = rule.trim();
    let before_star = rule.split('*').next().unwrap_or_default();
    rule == "mcp__github" || rule.starts_with(PREFIX) || before_star != rule && PREFIX.starts_with(before_star)
}

fn matcher_names(matcher: &str) -> Option<Vec<String>> {
    if matcher.is_empty() || matcher == "*" {
        return None;
    }
    if !matcher.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '|' | ',' | ' ' | '-')) {
        return None;
    }
    Some(matcher.split(['|', ',']).map(str::trim).filter(|name| !name.is_empty()).map(str::to_string).collect())
}

fn hook_guards(entry: &Value) -> bool {
    let Some(entry) = entry.as_object() else { return false };
    let matcher = entry.get("matcher").and_then(Value::as_str).unwrap_or_default();
    let by_matcher = match matcher_names(matcher) {
        None => {
            let wide = regex::Regex::new(r"(?:^|[^A-Za-z])[a-z]{2}|_|\[|\(\?(?:<?!|i)").expect("pattern");
            let other_server = regex::Regex::new(r"^\^?mcp__[\w-]+?__[\w.*]*\$?$").expect("pattern");
            matcher.chars().count() > MATCHER_MAX || matcher.split('|').any(|part| wide.is_match(part) && !(other_server.is_match(part) && !part.trim_start_matches('^').starts_with("mcp__github__")))
        }
        Some(names) => names.iter().any(|name| name.starts_with(PREFIX)),
    };
    by_matcher || entry.get("hooks").and_then(Value::as_array).is_some_and(|hooks| hooks.iter().any(|hook| hook.get("if").is_some_and(names_github)))
}

fn url_matches(url: &str, pattern: &str) -> bool {
    if crate::mcp::policy::url_matches(url, pattern) {
        return true;
    }
    let Ok(mut parsed) = reqwest::Url::parse(url) else { return false };
    parsed.set_query(None);
    parsed.set_fragment(None);
    let href = parsed.to_string();
    let trimmed = href.trim_end_matches('/').to_string();
    let pattern_path = reqwest::Url::parse(&pattern.replace('*', "x"))
        .ok()
        .filter(|p| p.query().is_none() && p.fragment().is_none() && !pattern.split("://").nth(1).and_then(|rest| rest.find('/').map(|at| &rest[at..])).unwrap_or_default().contains('*'))
        .map(|p| p.path().to_string())
        .unwrap_or_default();
    let slashes = &pattern_path[pattern_path.trim_end_matches('/').len()..];
    [href.clone(), trimmed.clone(), format!("{trimmed}{slashes}")].iter().any(|candidate| crate::mcp::policy::url_matches(candidate, pattern))
}

fn is_github_server(entry: &Value, urls: &[String]) -> bool {
    let Some(entry) = entry.as_object() else { return false };
    entry.get("serverName").and_then(Value::as_str) == Some(SERVER)
        || entry.get("serverUrl").and_then(Value::as_str).is_some_and(|pattern| urls.iter().any(|url| url_matches(url, pattern)))
}

fn allow_list_leaves_out(allowed: Option<&Value>, urls: &[String]) -> bool {
    let Some(allowed) = allowed else { return false };
    let entries = allowed.as_array().cloned().unwrap_or_default();
    let patterns: Vec<&str> = entries.iter().filter_map(|entry| entry.get("serverUrl").and_then(Value::as_str)).collect();
    if !patterns.is_empty() {
        return !patterns.iter().any(|pattern| urls.iter().any(|url| crate::mcp::policy::url_matches(url, pattern)));
    }
    !entries.iter().any(|entry| is_github_server(entry, urls))
}

pub(crate) fn sources_guard(sources: &[Value], urls: &[String]) -> bool {
    sources.iter().any(|source| {
        let rules = |key: &str| source.pointer(&format!("/permissions/{key}")).and_then(Value::as_array).is_some_and(|list| list.iter().any(names_github));
        rules("deny")
            || rules("ask")
            || GUARD_EVENTS.iter().any(|event| source.pointer(&format!("/hooks/{event}")).and_then(Value::as_array).is_some_and(|entries| entries.iter().any(hook_guards)))
            || source.get("deniedMcpServers").and_then(Value::as_array).is_some_and(|denied| {
                denied.iter().any(|entry| is_github_server(entry, urls) || entry.get("serverUrl").and_then(Value::as_str).is_some_and(|url| url.contains("${")))
            })
            || allow_list_leaves_out(source.get("allowedMcpServers"), urls)
            || source.get("disableSideloadFlags") == Some(&Value::Bool(true))
    })
}

pub(crate) fn session_urls(base: Option<&str>, session: &str) -> Vec<String> {
    let mut out = Vec::new();
    for base in [base.unwrap_or_default(), "https://api.anthropic.com"] {
        let Ok(base) = reqwest::Url::parse(base) else { continue };
        for path in ["v2/ccr-sessions", "v1/code/sessions"] {
            if let Ok(url) = base.join(&format!("/{path}/{session}/github/mcp")) {
                out.push(url.to_string());
            }
        }
    }
    out
}

pub(crate) fn denied() -> bool {
    if crate::managed_settings::root().join("managed-mcp.json").exists() {
        return true;
    }
    let session = crate::runtime_env::var("CLAUDE_CODE_REMOTE_SESSION_ID").unwrap_or_default();
    let base = crate::runtime_env::var("ANTHROPIC_BASE_URL").ok();
    let sources: Vec<Value> = crate::config::settings_sources().into_iter().map(|(_, value)| value).collect();
    sources_guard(&sources, &session_urls(base.as_deref(), &session))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn urls() -> Vec<String> {
        session_urls(Some("https://api.anthropic.com"), "cse_1")
    }

    #[test]
    fn settings_that_guard_github_tools_by_name_are_found() {
        let guarded = [
            json!({"permissions": {"deny": ["mcp__github__create_pull_request"]}}),
            json!({"permissions": {"ask": ["mcp__github"]}}),
            json!({"permissions": {"deny": ["mcp__git*"]}}),
            json!({"hooks": {"PreToolUse": [{"matcher": "mcp__github__merge_pull_request", "hooks": []}]}}),
            json!({"hooks": {"PermissionRequest": [{"matcher": "Bash", "hooks": [{"type": "command", "if": "mcp__github__push_files"}]}]}}),
            json!({"hooks": {"PreToolUse": [{"matcher": "mcp__.*", "hooks": []}]}}),
            json!({"deniedMcpServers": [{"serverName": "github"}]}),
            json!({"deniedMcpServers": [{"serverUrl": "https://api.anthropic.com/v1/code/sessions/*/github/mcp"}]}),
            json!({"allowedMcpServers": [{"serverName": "linear"}]}),
            json!({"disableSideloadFlags": true}),
        ];
        for source in guarded {
            assert!(sources_guard(&[source.clone()], &urls()), "{source}");
        }
        let open = [
            json!({"permissions": {"deny": ["Bash(rm:*)"], "allow": ["mcp__github__get_me"]}}),
            json!({"hooks": {"PreToolUse": [{"matcher": "Bash|Edit", "hooks": []}]}}),
            json!({"hooks": {"PostToolUse": [{"matcher": "mcp__github__create_issue", "hooks": []}]}}),
            json!({"allowedMcpServers": [{"serverName": "github"}]}),
            json!({"deniedMcpServers": [{"serverName": "linear"}]}),
        ];
        for source in open {
            assert!(!sources_guard(&[source.clone()], &urls()), "{source}");
        }
    }
}
