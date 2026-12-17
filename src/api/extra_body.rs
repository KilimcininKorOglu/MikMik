use std::sync::LazyLock;

use serde_json::{Map, Value};

const EFFORT_BETA: &str = "effort-2025-11-24";
const DISPLAY_UPDATES_BETA: &str = "thinking-display-updates-2026-08-18";

pub(crate) fn parse() -> Option<Map<String, Value>> {
    let text = crate::runtime_env::var("CLAUDE_CODE_EXTRA_BODY").ok()?;
    if !text.is_empty() && crate::policy_limits::tainted("hipaa") {
        crate::skills::debug_log_line("CLAUDE_CODE_EXTRA_BODY ignored: experimental betas are disabled by your organization's policy");
        return None;
    }
    parse_text(&text)
}

fn env_set(name: &str) -> bool {
    crate::runtime_env::var_os(name).is_some_and(|value| !value.is_empty())
}

const RESERVED_USER_ID_KEYS: [&str; 4] = ["tk", "cd", "fallback_check", "cc_entrypoint"];

/// The `metadata.user_id` CLAUDE_CODE_EXTRA_BODY puts on requests, as merged.
static USER_ID: LazyLock<Option<String>> = LazyLock::new(|| {
    let text = crate::runtime_env::var("CLAUDE_CODE_EXTRA_BODY").ok()?;
    parse_text(&text)?.get("metadata")?.get("user_id")?.as_str().map(str::to_string)
});

/// Whether `body` carries the user's own `metadata.user_id` from
/// CLAUDE_CODE_EXTRA_BODY rather than Claude Code's. A gateway's
/// `cc_entrypoint` tag goes on Claude Code's own id only.
pub(crate) fn sets_user_id(body: &Value) -> bool {
    USER_ID.as_deref().is_some_and(|id| body.pointer("/metadata/user_id").and_then(Value::as_str) == Some(id))
}

fn parse_text(text: &str) -> Option<Map<String, Value>> {
    let Ok(Value::Object(mut extra)) = serde_json::from_str::<Value>(text) else {
        return None;
    };
    if extra.get("speed").and_then(Value::as_str).is_some_and(|speed| !["", "fast", "standard"].contains(&speed)) {
        extra.shift_remove("speed");
    }
    for key in ["betas", "anthropic_beta"] {
        let Some(value) = extra.get(key) else { continue };
        let listed: Vec<String> = match value {
            Value::String(text) => text.split(',').map(str::trim).filter(|beta| !beta.is_empty()).map(str::to_string).collect(),
            Value::Array(items) => items.iter().map(|item| match item {
                Value::String(text) => text.trim().to_string(),
                other => other.to_string(),
            }).filter(|beta| !beta.is_empty()).collect(),
            other => other.to_string().split(',').map(str::trim).filter(|beta| !beta.is_empty()).map(str::to_string).collect(),
        };
        let kept: Vec<&String> = listed.iter().filter(|beta| !beta.to_ascii_lowercase().contains("afk-mode")).collect();
        if kept.len() == listed.len() {
            continue;
        }
        if kept.is_empty() {
            extra.shift_remove(key);
        } else {
            extra.insert(key.into(), Value::Array(kept.into_iter().map(|beta| Value::String(beta.clone())).collect()));
        }
    }
    extra.shift_remove("thread");
    if env_set("CLAUDE_CODE_SUBAGENT_NO_SMALL_MODELS") && env_set("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") {
        extra.shift_remove("model");
    }
    if env_set("CLAUDE_CODE_PROGRAM_USE_CASE_STAMPED") {
        extra.shift_remove("program_use_case_id");
    }
    // `metadata.user_id` that holds a JSON object loses the keys only Claude
    // Code writes into it, and is written back as compact JSON.
    if let Some(Value::Object(metadata)) = extra.get_mut("metadata") {
        if let Some(Value::Object(fields)) = metadata.get("user_id").and_then(Value::as_str).and_then(|text| serde_json::from_str::<Value>(text).ok()) {
            let kept: Map<String, Value> = fields.iter().filter(|(key, _)| !RESERVED_USER_ID_KEYS.contains(&key.as_str())).map(|(key, value)| (key.clone(), value.clone())).collect();
            if kept.len() < fields.len() {
                metadata.insert("user_id".into(), Value::String(Value::Object(kept).to_string()));
            }
        }
    }
    Some(extra)
}

pub(crate) fn merge(body: &mut Value, betas: &mut Vec<String>, stream: bool) {
    if let Some(extra) = parse() {
        merge_with(extra, body, betas, stream);
    }
}

fn position(map: &Map<String, Value>, key: &str) -> usize {
    map.keys().position(|name| name == key).unwrap_or(map.len())
}

fn merge_with(mut extra: Map<String, Value>, body: &mut Value, betas: &mut Vec<String>, stream: bool) {
    let Some(map) = body.as_object_mut() else { return };
    let header = extra.shift_remove("betas");
    // Whatever the user set for these decides how the request's own list reads.
    if extra.get("output_config").and_then(|config| config.get("effort")).is_some() {
        betas.retain(|beta| beta != EFFORT_BETA);
    }
    if let Some(thinking) = extra.get("thinking") {
        if thinking.get("display").and_then(Value::as_str) != Some("updates") {
            betas.retain(|beta| beta != DISPLAY_UPDATES_BETA);
        }
    }
    for (key, value) in extra {
        if key == "stream" {
            map.shift_remove("stream");
            let at = position(map, "output_config");
            map.shift_insert(at, key, Value::Bool(stream));
        } else if let Some(slot) = map.get_mut(&key) {
            *slot = value;
        } else {
            let at = position(map, "output_config");
            map.shift_insert(at, key, value);
        }
    }
    match header {
        Some(Value::String(text)) => {
            let kept: Vec<&str> = text.split(',').map(str::trim).filter(|beta| !beta.is_empty()).collect();
            *betas = if kept.iter().any(|beta| beta.to_ascii_lowercase().contains("afk-mode")) {
                kept.into_iter().filter(|beta| !beta.to_ascii_lowercase().contains("afk-mode")).map(str::to_string).collect()
            } else {
                vec![text]
            };
        }
        Some(Value::Array(items)) => {
            *betas = items
                .iter()
                .map(|item| item.as_str().map_or_else(|| item.to_string(), str::to_string))
                .filter(|beta| !beta.to_ascii_lowercase().contains("afk-mode"))
                .collect();
        }
        Some(_) | None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn merged(extra: &str, mut body: Value) -> (Value, Vec<String>) {
        let mut betas = vec!["claude-code-20250219".to_string(), EFFORT_BETA.to_string(), DISPLAY_UPDATES_BETA.to_string()];
        if let Some(extra) = parse_text(extra) {
            merge_with(extra, &mut body, &mut betas, true);
        }
        (body, betas)
    }

    fn base() -> Value {
        json!({"model": "m", "messages": [], "max_tokens": 10, "thinking": {"type": "adaptive", "display": "updates"},
               "output_config": {"effort": "medium"}, "stream": true})
    }

    #[test]
    fn new_keys_land_before_output_config_and_known_keys_keep_their_place() {
        let (body, _) = merged(r#"{"foo":1,"max_tokens":77,"bar":{"a":[1]}}"#, base());
        let keys: Vec<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["model", "messages", "max_tokens", "thinking", "foo", "bar", "output_config", "stream"]);
        assert_eq!(body["max_tokens"], 77);
    }

    #[test]
    fn stream_keeps_the_requests_value_at_the_users_place() {
        let (body, _) = merged(r#"{"stream":false}"#, base());
        let keys: Vec<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["model", "messages", "max_tokens", "thinking", "stream", "output_config"]);
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn betas_replace_the_list_and_stay_out_of_the_body() {
        let (body, betas) = merged(r#"{"betas":["context-1m-2025-08-07"]}"#, base());
        assert_eq!(betas, ["context-1m-2025-08-07"]);
        assert!(body.get("betas").is_none());
        let (_, betas) = merged(r#"{"betas":"a-1, b-2"}"#, base());
        assert_eq!(betas, ["a-1, b-2"]);
        let (_, betas) = merged(r#"{"betas":["a-1","afk-mode-2026-01-31"]}"#, base());
        assert_eq!(betas, ["a-1"]);
    }

    #[test]
    fn thread_and_odd_speed_are_dropped_and_non_objects_ignored() {
        let (body, _) = merged(r#"{"thread":{"x":1},"speed":"warp"}"#, base());
        assert!(body.get("thread").is_none() && body.get("speed").is_none());
        for text in ["[1]", "null", "\"x\"", "{nope", ""] {
            let (body, betas) = merged(text, base());
            assert_eq!(body, base());
            assert_eq!(betas.len(), 3);
        }
    }

    #[test]
    fn user_effort_and_thinking_decide_their_betas() {
        let (_, betas) = merged(r#"{"output_config":{"effort":"low"}}"#, base());
        assert!(!betas.iter().any(|beta| beta == EFFORT_BETA));
        let (_, betas) = merged(r#"{"thinking":{"type":"enabled","budget_tokens":2000}}"#, base());
        assert!(!betas.iter().any(|beta| beta == DISPLAY_UPDATES_BETA));
    }

    #[test]
    fn user_id_loses_the_keys_only_claude_code_writes() {
        let (body, _) = merged(r#"{"metadata":{"user_id":"{\"tk\":1,\"device_id\":\"d\",\"cd\":2}"}}"#, json!({"model": "m", "metadata": {"user_id": "x"}, "output_config": {}}));
        assert_eq!(body["metadata"]["user_id"], r#"{"device_id":"d"}"#);
        let (body, _) = merged(
            r#"{"metadata":{"user_id":"{\"tk\":1,\"x\":2,\"cd\":3,\"fallback_check\":1,\"cc_entrypoint\":\"z\"}"}}"#,
            json!({"model": "m", "metadata": {"user_id": "x"}}),
        );
        assert_eq!(body["metadata"]["user_id"], r#"{"x":2}"#);
        let (body, _) = merged(r#"{"metadata":{"user_id":"plain"}}"#, json!({"model": "m", "metadata": {"user_id": "x"}}));
        assert_eq!(body["metadata"]["user_id"], "plain");
    }
}
