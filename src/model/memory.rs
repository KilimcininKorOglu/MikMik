use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

const OK_FOR_MS: i64 = 900_000;
const REFUSED_FOR_MS: i64 = 86_400_000;
const MODELS_PER_CREDENTIAL: usize = 32;
const CREDENTIALS: usize = 16;
const MAX_BYTES: u64 = 65_536;
const FORMAT: &str = "1";
const VERSION: u64 = 1;

fn path() -> std::path::PathBuf {
    crate::config::config_dir().join("cache").join("model-access.json")
}

fn unseen_credential() -> bool {
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty());
    set("AWS_BEARER_TOKEN_BEDROCK")
        || set("CLOUDSDK_AUTH_ACCESS_TOKEN")
        || (set("CLAUDE_CODE_SKIP_VERTEX_AUTH") && set("ANTHROPIC_API_KEY"))
        || custom_header_names().split(',').any(|name| name == "x-api-key")
}

fn custom_header_names() -> String {
    let mut names: Vec<String> = crate::runtime_env::var("ANTHROPIC_CUSTOM_HEADERS")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once(':').map(|(name, _)| name.trim().to_ascii_lowercase()))
        .filter(|name| !name.is_empty())
        .collect();
    names.sort();
    names.join(",")
}

fn credential_text(provider: &str) -> Option<String> {
    let home = crate::platform::home_dir()?;
    let read = |path: std::path::PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    if provider == "vertex" {
        let gcloud = crate::runtime_env::var("CLOUDSDK_CONFIG").ok().filter(|dir| !dir.is_empty()).map(std::path::PathBuf::from).unwrap_or_else(|| home.join(".config").join("gcloud"));
        let active = crate::runtime_env::var("CLOUDSDK_ACTIVE_CONFIG_NAME").ok().filter(|name| !name.is_empty()).unwrap_or_else(|| {
            let text = read(gcloud.join("active_config"));
            let name = text.trim();
            if name.is_empty() { "default".to_string() } else { name.to_string() }
        });
        let adc = crate::runtime_env::var("GOOGLE_APPLICATION_CREDENTIALS").ok().filter(|path| !path.is_empty()).map(std::path::PathBuf::from).unwrap_or_else(|| gcloud.join("application_default_credentials.json"));
        return Some(format!("config={active}\n{}\n{}", read(gcloud.join("configurations").join(format!("config_{active}"))), read(adc)));
    }
    let config = crate::runtime_env::var("AWS_CONFIG_FILE").ok().filter(|path| !path.is_empty()).map(std::path::PathBuf::from).unwrap_or_else(|| home.join(".aws").join("config"));
    let credentials = crate::runtime_env::var("AWS_SHARED_CREDENTIALS_FILE").ok().filter(|path| !path.is_empty()).map(std::path::PathBuf::from).unwrap_or_else(|| home.join(".aws").join("credentials"));
    let profile = crate::runtime_env::var("AWS_PROFILE").ok().filter(|name| !name.is_empty()).unwrap_or_else(|| "default".into());
    Some(format!("profile={profile}\n{}\n{}", read(config), read(credentials)))
}

pub fn fingerprint(provider: &str, parts: &[Option<String>]) -> Option<String> {
    if crate::env_registry::env_bool("CLAUDE_CODE_SKIP_MODEL_ACCESS_MEMORY") || unseen_credential() {
        return None;
    }
    let credential = credential_text(provider)?;
    let mut fields = vec![provider.to_string(), FORMAT.to_string(), env!("CARGO_PKG_VERSION").to_string()];
    fields.extend(parts.iter().map(|part| part.clone().unwrap_or_default()));
    fields.push(custom_header_names());
    fields.push(credential);
    let digest = Sha256::digest(fields.join("\0").as_bytes());
    Some(digest.iter().take(12).map(|byte| format!("{byte:02x}")).collect())
}

fn read_entries() -> Map<String, Value> {
    let path = path();
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file() || meta.len() > MAX_BYTES) {
        return Map::new();
    }
    let Ok(text) = std::fs::read_to_string(&path) else { return Map::new() };
    let Ok(value) = serde_json::from_str::<Value>(&text) else { return Map::new() };
    if value.get("version").and_then(Value::as_u64) != Some(VERSION) {
        return Map::new();
    }
    value.get("entries").and_then(Value::as_object).cloned().unwrap_or_default()
}

fn live(entry: &Value, now: i64) -> Option<bool> {
    let at = entry.get("at").and_then(Value::as_i64)?;
    if at > now {
        return None;
    }
    match entry.get("s").and_then(Value::as_str)? {
        "ok" => (now - at <= OK_FOR_MS).then_some(true),
        "refused" => (now - at <= REFUSED_FOR_MS).then_some(false),
        _ => None,
    }
}

pub fn remembered(fingerprint: &str, model: &str, now: i64) -> Option<bool> {
    live(read_entries().get(fingerprint)?.get(model)?, now)
}

fn updated(mut entries: Map<String, Value>, fingerprint: &str, model: &str, ok: bool, now: i64) -> Map<String, Value> {
    for models in entries.values_mut() {
        if let Some(models) = models.as_object_mut() {
            models.retain(|_, entry| live(entry, now).is_some());
        }
    }
    let models = entries.entry(fingerprint.to_string()).or_insert_with(|| json!({}));
    if !models.is_object() {
        *models = json!({});
    }
    let models = models.as_object_mut().expect("object just set");
    models.insert(model.to_string(), json!({"s": if ok { "ok" } else { "refused" }, "at": now}));
    let newest = |entry: &Value| entry.get("at").and_then(Value::as_i64).unwrap_or(0);
    let mut sorted: Vec<(String, Value)> = std::mem::take(models).into_iter().collect();
    sorted.sort_by_key(|(_, entry)| std::cmp::Reverse(newest(entry)));
    sorted.truncate(MODELS_PER_CREDENTIAL);
    models.extend(sorted);
    let latest = |models: &Value| models.as_object().map_or(0, |map| map.values().map(newest).max().unwrap_or(0));
    let mut credentials: Vec<(String, Value)> = entries.into_iter().filter(|(_, models)| models.as_object().is_some_and(|map| !map.is_empty())).collect();
    credentials.sort_by_key(|(_, models)| std::cmp::Reverse(latest(models)));
    credentials.truncate(CREDENTIALS);
    credentials.into_iter().collect()
}

pub fn remember(fingerprint: &str, model: &str, ok: bool, now: i64) {
    let entries = updated(read_entries(), fingerprint, model, ok, now);
    let path = path();
    let written = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| {
        let text = serde_json::to_string(&json!({"version": VERSION, "entries": entries})).unwrap_or_default();
        let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&temp, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&temp, &path)
    });
    if let Err(error) = written {
        crate::skills::debug_log_line(&format!("[3p-model-memory] write failed: {}", error.kind()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_kept_for_their_window_and_pruned() {
        let now = 1_796_000_000_000;
        assert_eq!(live(&json!({"s": "ok", "at": now - OK_FOR_MS}), now), Some(true));
        assert_eq!(live(&json!({"s": "ok", "at": now - OK_FOR_MS - 1}), now), None);
        assert_eq!(live(&json!({"s": "refused", "at": now - REFUSED_FOR_MS}), now), Some(false));
        assert_eq!(live(&json!({"s": "refused", "at": now + 1}), now), None);
        let mut entries = Map::new();
        for index in 0..40 {
            entries = updated(entries, "fp", &format!("m{index}"), true, now + index);
        }
        let models = entries["fp"].as_object().unwrap();
        assert_eq!(models.len(), MODELS_PER_CREDENTIAL);
        assert!(models.contains_key("m39") && !models.contains_key("m0"));
        let entries = updated(entries, "other", "x", false, now + 100);
        assert_eq!(entries.keys().next().map(String::as_str), Some("other"), "the newest credential first");
    }
}
