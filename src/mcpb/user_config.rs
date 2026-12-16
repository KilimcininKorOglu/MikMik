use serde_json::{Map, Value};

fn secret_key(plugin_id: &str, server: &str) -> String {
    format!("{plugin_id}/{server}")
}

const SOURCES: [&str; 3] = ["userSettings", "flagSettings", "policySettings"];

fn settings_values(plugin_id: &str, server: &str, only: Option<&str>) -> Option<Map<String, Value>> {
    let ids = crate::plugin_market::option_ids(plugin_id);
    let mut merged: Option<Map<String, Value>> = None;
    for (source, configs) in crate::config::setting_by_source("pluginConfigs") {
        if !SOURCES.contains(&source.as_str()) || only.is_some_and(|only| only != source) {
            continue;
        }
        for id in &ids {
            if let Some(values) = configs.get(id).and_then(|entry| entry.get("mcpServers")).and_then(|servers| servers.get(server)).and_then(Value::as_object) {
                merged.get_or_insert_with(Map::new).extend(values.clone());
            }
        }
    }
    merged
}

pub(crate) fn saved(plugin_id: &str, server: &str) -> Option<Map<String, Value>> {
    let settings = settings_values(plugin_id, server, None);
    let credentials = crate::oauth::read_credentials();
    let secrets = credentials
        .get("pluginSecrets")
        .and_then(|all| all.get(secret_key(plugin_id, server)))
        .and_then(Value::as_object)
        .cloned();
    if settings.is_none() && secrets.is_none() {
        return None;
    }
    let mut out = settings.unwrap_or_default();
    out.extend(secrets.unwrap_or_default());
    out.extend(settings_values(plugin_id, server, Some("policySettings")).unwrap_or_default());
    crate::skills::debug_log_line(&format!("Loaded user config for {plugin_id}/{server} (settings + secureStorage)"));
    Some(out)
}

fn finite(value: &Value) -> Option<f64> {
    value.as_f64().filter(|number| number.is_finite())
}

pub(crate) fn problems(values: &Map<String, Value>, schema: &Map<String, Value>) -> Vec<String> {
    let mut errors = Vec::new();
    for (key, option) in schema {
        let label = option.get("title").and_then(Value::as_str).filter(|title| !title.is_empty()).unwrap_or(key);
        let value = values.get(key).filter(|value| !value.is_null());
        let empty = value.is_none() || value.and_then(Value::as_str) == Some("");
        if option.get("required").and_then(Value::as_bool) == Some(true) && empty {
            errors.push(format!("{label} is required but not provided"));
            continue;
        }
        let Some(value) = value.filter(|_| !empty) else { continue };
        match option.get("type").and_then(Value::as_str) {
            Some("string") => match value {
                Value::Array(items) => {
                    if option.get("multiple").and_then(Value::as_bool) != Some(true) {
                        errors.push(format!("{label} must be a string, not an array"));
                    } else if !items.iter().all(Value::is_string) {
                        errors.push(format!("{label} must be an array of strings"));
                    }
                }
                Value::String(_) => {
                    if let Some(choices) = option.get("options").and_then(Value::as_array) {
                        if !choices.contains(value) {
                            let listed = choices.iter().map(js_text).collect::<Vec<_>>().join(", ");
                            errors.push(format!("{label} must be one of: {listed}"));
                        }
                    }
                }
                _ => errors.push(format!("{label} must be a string")),
            },
            Some("number") if finite(value).is_none() => errors.push(format!("{label} must be a number")),
            Some("boolean") if !value.is_boolean() => errors.push(format!("{label} must be a boolean")),
            Some("file" | "directory") if !value.is_string() => errors.push(format!("{label} must be a path string")),
            _ => {}
        }
        if option.get("type").and_then(Value::as_str) == Some("number") {
            if let Some(number) = finite(value) {
                if let Some(min) = option.get("min").and_then(Value::as_f64).filter(|min| number < *min) {
                    errors.push(format!("{label} must be at least {}", crate::plugin_eval::results::js_number(min)));
                }
                if let Some(max) = option.get("max").and_then(Value::as_f64).filter(|max| number > *max) {
                    errors.push(format!("{label} must be at most {}", crate::plugin_eval::results::js_number(max)));
                }
            }
        }
    }
    errors
}

fn js_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => crate::plugin_eval::results::js_number(number.as_f64().unwrap_or(0.0)),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "null".into(),
        Value::Array(items) => items.iter().map(|item| if item.is_null() { String::new() } else { js_text(item) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

pub(crate) fn save(plugin_id: &str, server: &str, values: &Map<String, Value>, schema: &Map<String, Value>) -> Result<(), String> {
    let failed = |message: String| {
        crate::skills::debug_log_at("ERROR", &format!("Failed to save user config for {plugin_id}/{server}: {message}"));
        format!("Failed to save user configuration for {plugin_id}/{server}: {message}")
    };
    let mut plain = Map::new();
    let mut secrets = Map::new();
    for (key, value) in values {
        if schema.get(key).and_then(|option| option.get("sensitive")).and_then(Value::as_bool) == Some(true) {
            secrets.insert(key.clone(), Value::String(js_text(value)));
        } else {
            plain.insert(key.clone(), value.clone());
        }
    }
    let key = secret_key(plugin_id, server);
    let mut scrubbed = 0usize;
    crate::oauth::mutate_credentials(|root| {
        let stored = root.get("pluginSecrets").and_then(|all| all.get(&key)).and_then(Value::as_object).cloned();
        let kept: Option<Map<String, Value>> = stored.as_ref().map(|stored| stored.iter().filter(|(name, _)| !plain.contains_key(*name)).map(|(name, value)| (name.clone(), value.clone())).collect());
        scrubbed = match (&stored, &kept) {
            (Some(stored), Some(kept)) => stored.len() - kept.len(),
            _ => 0,
        };
        if secrets.is_empty() && scrubbed == 0 {
            return false;
        }
        let mut entry = kept.unwrap_or_default();
        entry.extend(secrets.clone());
        if !root.is_object() {
            *root = Value::Object(Map::new());
        }
        let all = root.as_object_mut().expect("object").entry("pluginSecrets").or_insert_with(|| Value::Object(Map::new()));
        if !all.is_object() {
            *all = Value::Object(Map::new());
        }
        all.as_object_mut().expect("object").insert(key.clone(), Value::Object(entry));
        true
    })
    .map_err(|_| failed(format!("Failed to save sensitive config to secure storage for {key}")))?;
    if scrubbed > 0 {
        crate::skills::debug_log_line(&format!("saveMcpServerUserConfig: scrubbed {scrubbed} stale non-sensitive key(s) from secureStorage for {key}"));
    }
    let sensitive: Vec<&String> = secrets.keys().collect();
    let user = crate::config::setting_by_source("pluginConfigs")
        .into_iter()
        .find(|(source, _)| source == "userSettings")
        .map(|(_, configs)| configs);
    let mut writes: Vec<(String, Map<String, Value>)> = Vec::new();
    let mut removed = 0usize;
    for id in crate::plugin_market::option_ids(plugin_id) {
        let held: Vec<String> = user
            .as_ref()
            .and_then(|configs| configs.get(&id))
            .and_then(|entry| entry.get("mcpServers"))
            .and_then(|servers| servers.get(server))
            .and_then(Value::as_object)
            .map(|stored| stored.keys().filter(|name| sensitive.contains(name)).cloned().collect())
            .unwrap_or_default();
        let own = if id == plugin_id { plain.clone() } else { Map::new() };
        if !own.is_empty() || !held.is_empty() {
            removed += held.len();
            let mut entry = own;
            for name in held {
                entry.insert(name, Value::Null);
            }
            writes.push((id, entry));
        }
    }
    if !writes.is_empty() {
        crate::config::transact_user_settings(|object| {
            for (id, entry) in &writes {
                for (name, value) in entry {
                    let path = ["pluginConfigs", id.as_str(), "mcpServers", server, name.as_str()];
                    crate::config::set_path_in(object, &path, (!value.is_null()).then(|| value.clone()));
                }
            }
            Ok(())
        })
        .map_err(|error| failed(error.to_string()))?;
        if removed > 0 {
            crate::skills::debug_log_line(&format!("saveMcpServerUserConfig: scrubbed {removed} plaintext sensitive key(s) from settings.json for {plugin_id}/{server}"));
        }
    }
    crate::skills::debug_log_line(&format!("Saved user config for {plugin_id}/{server} ({} non-sensitive, {} sensitive)", plain.len(), secrets.len()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn values_are_checked_against_the_bundle_schema_in_its_order() {
        let schema = json!({
            "token": {"type": "string", "title": "API token", "description": "", "required": true},
            "mode": {"type": "string", "title": "", "description": "", "options": ["a", "b"]},
            "port": {"type": "number", "title": "Port", "description": "", "min": 1, "max": 9},
            "on": {"type": "boolean", "title": "On", "description": ""},
            "dirs": {"type": "string", "title": "Dirs", "description": ""},
        });
        let schema = schema.as_object().unwrap();
        let values = json!({"token": "", "mode": "c", "port": 12, "on": "yes", "dirs": ["x"]});
        assert_eq!(
            problems(values.as_object().unwrap(), schema),
            ["API token is required but not provided", "mode must be one of: a, b", "Port must be at most 9", "On must be a boolean", "Dirs must be a string, not an array"]
        );
        assert!(problems(json!({"token": "t", "port": 3}).as_object().unwrap(), schema).is_empty());
    }
}
