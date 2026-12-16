use crate::util::ValueExt;
use std::collections::HashSet;

use serde_json::{json, Map, Value};

const GATE: &str = "tengu_hushed_almanac";

pub const ERROR_WITHHELD: &str = "A settings source has an error. Its details are not sent over this connection.";

const WITHHELD: &str = "(withheld)";

const SETTING_SOURCES: [&str; 5] = ["userSettings", "projectSettings", "localSettings", "flagSettings", "policySettings"];

pub fn transport_persists() -> bool {
    crate::tools::sdk_host()
}

pub fn stores_answers() -> bool {
    transport_persists() && crate::flags::on(GATE)
}

pub fn bridge_worker() -> bool {
    transport_persists() && crate::env_registry::env_str("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Some("bridge")
}

pub fn refuses_views() -> bool {
    bridge_worker() || stores_answers()
}

fn folders_withheld() -> bool {
    crate::policy_limits::verdict_absent() || crate::policy_limits::tainted("hipaa")
}

pub fn known_names() -> HashSet<String> {
    let mut known: HashSet<String> = crate::tool_pool::BUILT_IN_NAMES.iter().chain(crate::tool_pool::LEGACY_NAMES.iter()).map(|name| name.to_string()).collect();
    known.extend(crate::mcp::tool_names());
    for row in crate::mcp::status_rows() {
        let Some(name) = row.non_empty_str("name") else { continue };
        let prefix = format!("mcp__{}__", crate::mcp::sanitize(name));
        known.insert(prefix[..prefix.len() - 2].to_string());
        known.insert(format!("{prefix}*"));
    }
    known
}

fn withhold_rule(rule: &str, known: &HashSet<String>) -> String {
    if known.contains(rule) {
        return rule.to_string();
    }
    let tool = rule.split('(').next().unwrap_or(rule);
    format!("{}{WITHHELD}", if known.contains(tool) { tool } else { "" })
}

fn cut_document(document: &Value, folders_withheld: bool, known: &HashSet<String>) -> Map<String, Value> {
    let permissions = document.get("permissions");
    let mut kept = Map::new();
    let keys: &[&str] = if folders_withheld { &["allow", "ask", "deny"] } else { &["allow", "ask", "deny", "additionalDirectories"] };
    for key in keys {
        let Some(list) = permissions.and_then(|permissions| permissions.get(*key)) else { continue };
        let list = match list {
            Value::Array(entries) if folders_withheld => {
                Value::Array(entries.iter().map(|entry| entry.as_str().map_or_else(|| entry.clone(), |rule| json!(withhold_rule(rule, known)))).collect())
            }
            other => other.clone(),
        };
        kept.insert(key.to_string(), list);
    }
    let mut out = Map::new();
    out.insert("permissions".into(), Value::Object(kept));
    out
}

fn cut_error() -> Value {
    json!({ "path": "", "message": ERROR_WITHHELD })
}

pub fn cut_settings(effective: &Value, sources: &[(String, Value)], errors: Option<&[Value]>, known: &HashSet<String>) -> Map<String, Value> {
    cut_settings_as(effective, sources, errors, known, folders_withheld())
}

fn cut_settings_as(effective: &Value, sources: &[(String, Value)], errors: Option<&[Value]>, known: &HashSet<String>, withheld: bool) -> Map<String, Value> {
    let listed: Vec<Value> = sources
        .iter()
        .map(|(source, settings)| {
            let mut cut = cut_document(settings, withheld, known);
            if source == "policySettings" && settings.get("disableSideloadFlags") == Some(&Value::Bool(true)) {
                cut.insert("disableSideloadFlags".into(), json!(true));
            }
            json!({ "source": source, "settings": cut })
        })
        .collect();
    let mut out = Map::new();
    out.insert("effective".into(), Value::Object(cut_document(effective, withheld, known)));
    out.insert("sources".into(), Value::Array(listed));
    if let Some(errors) = errors {
        out.insert("errors".into(), Value::Array(errors.iter().map(|_| cut_error()).collect()));
    }
    out.insert("withheld".into(), json!(true));
    out
}

pub fn cut_rules(state: &Value, known: &HashSet<String>) -> Value {
    cut_rules_as(state, known, folders_withheld())
}

fn cut_rules_as(state: &Value, known: &HashSet<String>, withheld: bool) -> Value {
    let kept_source = |row: &&Value| row.str_at("source").is_some_and(|source| SETTING_SOURCES.contains(&source) || source == "mcpServerPolicy");
    let rules: Vec<Value> = state.array_at("rules")
        .into_iter()
        .flatten()
        .filter(kept_source)
        .map(|row| {
            let Some(rule) = row.str_at("rule").filter(|_| withheld) else { return row.clone() };
            let cut = withhold_rule(rule, known);
            if cut == rule {
                return row.clone();
            }
            let mut row = row.as_object().cloned().unwrap_or_default();
            let shown = if cut == WITHHELD && row.str_at("behavior") != Some("allow") { format!("*{WITHHELD}") } else { cut };
            row.insert("rule".into(), json!(shown));
            row.remove("description");
            Value::Object(row)
        })
        .collect();
    let directories: Vec<Value> = if withheld {
        Vec::new()
    } else {
        state.array_at("workspaceDirectories").into_iter().flatten().filter(|row| kept_source(row) && row["source"] != "mcpServerPolicy").cloned().collect()
    };
    let mut out = Map::new();
    out.insert("rules".into(), Value::Array(rules));
    out.insert("workspaceDirectories".into(), Value::Array(directories));
    out.insert("originalCwd".into(), if withheld { json!("") } else { state.get("originalCwd").cloned().unwrap_or(json!("")) });
    out.insert("managedOnly".into(), state.get("managedOnly").cloned().unwrap_or(json!(false)));
    if let Some(errors) = state.array_at("errors") {
        out.insert("errors".into(), Value::Array(errors.iter().map(|_| cut_error()).collect()));
    }
    out.insert("withheld".into(), json!(true));
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> HashSet<String> {
        ["Bash", "Read", "mcp__srv", "mcp__srv__*"].into_iter().map(String::from).collect()
    }

    #[test]
    fn a_stored_connection_gets_settings_cut_to_permission_lists() {
        let effective = json!({
            "model": "opus",
            "env": { "SECRET": "x" },
            "hooks": { "Stop": [] },
            "permissions": { "allow": ["Bash(ls:*)"], "deny": ["Read(~/.ssh/**)"], "additionalDirectories": ["/work"], "defaultMode": "plan" },
        });
        let sources = vec![
            ("userSettings".to_string(), json!({ "apiKeyHelper": "/bin/key", "permissions": { "ask": ["Bash"] } })),
            ("policySettings".to_string(), json!({ "disableSideloadFlags": true, "env": { "A": "1" } })),
        ];
        let errors = vec![json!({ "file": "/home/me/.claude/settings.json", "path": "hooks", "message": "bad /home/me" })];
        let cut = cut_settings_as(&effective, &sources, Some(&errors), &known(), false);
        assert_eq!(
            Value::Object(cut),
            json!({
                "effective": { "permissions": { "allow": ["Bash(ls:*)"], "deny": ["Read(~/.ssh/**)"], "additionalDirectories": ["/work"] } },
                "sources": [
                    { "source": "userSettings", "settings": { "permissions": { "ask": ["Bash"] } } },
                    { "source": "policySettings", "settings": { "permissions": {}, "disableSideloadFlags": true } },
                ],
                "errors": [{ "path": "", "message": ERROR_WITHHELD }],
                "withheld": true,
            })
        );
    }

    #[test]
    fn with_folders_withheld_rules_go_by_their_tool_name() {
        let effective = json!({ "permissions": { "allow": ["Bash(git push:*)", "Read", "Secret(x)", "mcp__srv__tool"], "additionalDirectories": ["/work"] } });
        let cut = cut_settings_as(&effective, &[], None, &known(), true);
        assert_eq!(cut["effective"], json!({ "permissions": { "allow": ["Bash(withheld)", "Read", "(withheld)", "(withheld)"] } }));
    }

    #[test]
    fn a_stored_connection_lists_only_settings_file_rules() {
        let state = json!({
            "rules": [
                { "behavior": "allow", "source": "userSettings", "rule": "Bash(ls:*)", "description": { "prefix": "p" }, "editability": "persistent" },
                { "behavior": "deny", "source": "cliArg", "rule": "Write", "editability": "session" },
                { "behavior": "deny", "source": "projectSettings", "rule": "Nope(x)", "editability": "persistent" },
                { "behavior": "ask", "source": "mcpServerPolicy", "rule": "mcp__srv", "editability": "readonly" },
            ],
            "workspaceDirectories": [{ "path": "/a", "source": "cliArg" }, { "path": "/b", "source": "localSettings" }],
            "originalCwd": "/home/me/project",
            "managedOnly": false,
            "fileReach": { "userSettings": ["every_project"] },
        });
        assert_eq!(
            cut_rules_as(&state, &known(), false),
            json!({
                "rules": [
                    { "behavior": "allow", "source": "userSettings", "rule": "Bash(ls:*)", "description": { "prefix": "p" }, "editability": "persistent" },
                    { "behavior": "deny", "source": "projectSettings", "rule": "Nope(x)", "editability": "persistent" },
                    { "behavior": "ask", "source": "mcpServerPolicy", "rule": "mcp__srv", "editability": "readonly" },
                ],
                "workspaceDirectories": [{ "path": "/b", "source": "localSettings" }],
                "originalCwd": "/home/me/project",
                "managedOnly": false,
                "withheld": true,
            })
        );
        let withheld = cut_rules_as(&state, &known(), true);
        assert_eq!(withheld["rules"][0]["rule"], "Bash(withheld)");
        assert!(withheld["rules"][0].get("description").is_none());
        assert_eq!(withheld["rules"][1]["rule"], "*(withheld)");
        assert_eq!(withheld["workspaceDirectories"], json!([]));
        assert_eq!(withheld["originalCwd"], "");
    }
}
