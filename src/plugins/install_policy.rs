use super::*;

pub(super) fn blocked(id: &str) -> bool {
    crate::managed_settings::resolve().as_ref().and_then(|p| p.get("enabledPlugins")).and_then(Value::as_object)
        .is_some_and(|table| table.iter().any(|(k,v)| k.eq_ignore_ascii_case(id) && (v.as_bool()==Some(false) || (id.ends_with("@builtin") && v.as_array().is_some_and(Vec::is_empty)))))
}

pub(super) fn configure(id: &str) -> Option<String> {
    blocked(id).then(|| format!("Plugin \"{}\" is blocked by your organization's policy and cannot be configured", clean_text(id)))
}

fn matches(source: &Value, rule: &Value, block: bool) -> bool {
    let kind = source["source"].as_str();
    let url = source["url"].as_str().unwrap_or("");
    let github = || source["repo"].as_str().map(str::to_ascii_lowercase).or_else(|| github_repo(url));
    let same_ref = ["ref", "path"].iter().all(|k| (block && rule.get(*k).is_none()) || rule.get(*k) == source.get(*k));
    match rule["source"].as_str() {
        Some("hostPattern") => {
            let host = match kind {
                Some("github") => Some("github.com".to_owned()), Some("claudeai") => Some("claude.ai".to_owned()),
                Some("git"|"url") => reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).or_else(|| Some(url.split_once('@')?.1.split_once(':')?.0.to_lowercase())), _ => None,
            };
            host.is_some_and(|host| policy_regex("hostPattern", rule, "").is_some_and(|r| r.is_match(host.trim_end_matches('.')) || block && host=="ssh.github.com" && r.is_match("github.com")))
        }
        Some("pathPattern") => matches!(kind,Some("file"|"directory")) && policy_regex("pathPattern", rule, " strictKnownMarketplaces").is_some_and(|r| r.is_match(source["path"].as_str().unwrap_or(""))),
        Some("github") if kind == Some("github") || block && kind == Some("git") => same_ref && github().zip(rule["repo"].as_str()).is_some_and(|(repo,pattern)| repo.eq_ignore_ascii_case(pattern) || pattern.strip_suffix("/*").zip(repo.split_once('/')).is_some_and(|(a,(b,_))| a.eq_ignore_ascii_case(b))),
        Some("git"|"url") if block && matches!(kind,Some("github"|"git"|"url")) => same_ref && (rule["url"].as_str().and_then(github_repo).zip(github()).is_some_and(|(a,b)| a==b) || rule["url"].as_str().is_some_and(|s| normalize_url(s)==normalize_url(url))),
        _ if kind == rule["source"].as_str() => match kind {
            Some("git"|"url") => same_ref && rule["url"].as_str().is_some_and(|s| normalize_url(s)==normalize_url(url)),
            Some("file"|"directory") => source["path"] == rule["path"], Some("npm") => source["package"] == rule["package"], _ => source == rule,
        },
        _ => false,
    }
}

fn policy_regex(key: &str, rule: &Value, list: &str) -> Option<regex::Regex> {
    let pattern = rule[key].as_str()?;
    let compiled = regex::Regex::new(pattern).ok();
    if compiled.is_none() {
        crate::skills::debug_log_at("ERROR", &format!("Invalid {key} regex in policy settings{list}: {pattern}"));
    }
    compiled
}

fn normalize_url(url: &str) -> String {
    let normalized = reqwest::Url::parse(url).ok().map_or_else(|| url.to_owned(), |u| u.to_string());
    normalized.trim_end_matches('/').trim_end_matches(".git").to_owned()
}

pub(super) fn source_allowed(source: &Value) -> bool {
    let Some(p) = crate::managed_settings::resolve() else { return !crate::managed_settings::policy_unreadable() };
    if p.get("blockedMarketplaces").is_some_and(|list| list.as_array().is_none_or(|entries| entries.iter().any(|r| matches(source,r,true)))) { return false; }
    p.get("strictKnownMarketplaces").is_none_or(|list| list.as_array().is_some_and(|entries| entries.iter().any(|r| matches(source,r,false))))
}

pub(super) fn strict_entry_admits(source: &Value, entry: &Value) -> bool {
    matches(source, entry, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_pattern_matches_file_and_directory_sources_and_an_invalid_one_matches_none() {
        let rule = json!({"source": "pathPattern", "pathPattern": "^/opt/approved/"});
        for (source, block) in [("directory", false), ("file", true)] {
            assert!(matches(&json!({"source": source, "path": "/opt/approved/m"}), &rule, block));
            assert!(!matches(&json!({"source": source, "path": "/tmp/m"}), &rule, block));
        }
        assert!(!matches(&json!({"source": "github", "repo": "o/r", "path": "/opt/approved/m"}), &rule, false));
        let broken = json!({"source": "pathPattern", "pathPattern": "(unclosed"});
        let host = json!({"source": "hostPattern", "hostPattern": "[bad"});
        for block in [false, true] {
            assert!(!matches(&json!({"source": "directory", "path": "(unclosed"}), &broken, block));
            assert!(!matches(&json!({"source": "github", "repo": "o/r"}), &host, block));
        }
    }
}
