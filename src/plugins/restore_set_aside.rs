use serde_json::{Map, Value};

use crate::keychain::{Inaccessible, StrictRead};

const SET_ASIDE: &str = ".set-aside/";
const INLINE: &str = "inline";

const SETTINGS_FAILED: &str =
    "Your user settings file could not be changed, so nothing was restored or discarded. Try again once it can be.";
const SECRETS_FAILED: &str = "Secure storage could not be fully read or changed, so some stored secrets may not have been restored or discarded. Try again where it can be, such as on the machine itself if your keychain is locked over SSH.";

pub(crate) fn set_aside_target(key: &str) -> Option<&str> {
    let rest = key.strip_prefix(SET_ASIDE)?;
    rest.find('/').map(|slash| &rest[slash + 1..])
}

fn stored_ids(id: &str) -> Vec<String> {
    let suffix = format!("@{INLINE}");
    match id.strip_suffix(suffix.as_str()).filter(|name| !name.is_empty() && !name.contains('@')) {
        Some(name) => vec![name.to_string(), id.to_string()],
        None => vec![id.to_string()],
    }
}

fn set_aside_for(key: &str, ids: &[String]) -> bool {
    set_aside_target(key).is_some_and(|target| {
        ids.iter().any(|id| target == id || target.strip_prefix(id.as_str()).is_some_and(|rest| rest.starts_with('/')))
    })
}

fn object_entry(value: Option<&Value>) -> Map<String, Value> {
    value.and_then(Value::as_object).cloned().unwrap_or_default()
}

fn merge_config(base: Option<&Value>, over: Option<&Value>) -> Value {
    let base_map = object_entry(base);
    let over_map = object_entry(over);
    let mut servers = object_entry(base_map.get("mcpServers"));
    for (name, entry) in object_entry(over_map.get("mcpServers")) {
        let mut merged = object_entry(servers.get(&name));
        merged.extend(object_entry(Some(&entry)));
        servers.insert(name, Value::Object(merged));
    }
    let has_options = base_map.get("options").is_some() || over_map.get("options").is_some();
    let mut out = base_map.clone();
    out.extend(over_map.clone());
    if has_options {
        let mut options = object_entry(base_map.get("options"));
        options.extend(object_entry(over_map.get("options")));
        out.insert("options".to_string(), Value::Object(options));
    }
    if !servers.is_empty() {
        out.insert("mcpServers".to_string(), Value::Object(servers));
    }
    Value::Object(out)
}

struct Outcome {
    options: usize,
    secrets: usize,
    failed: Option<&'static str>,
}

fn restore(id: &str, discard: bool) -> Outcome {
    let ids = stored_ids(id);
    let mut options = 0;
    let settings_path = crate::config::config_dir().join("settings.json");
    let written = crate::config::update_settings_file(&settings_path, |settings| {
        let configs = object_entry(settings.get("pluginConfigs"));
        let mut keys: Vec<String> = configs.keys().filter(|key| set_aside_for(key, &ids)).cloned().collect();
        keys.sort();
        options = keys.len();
        if keys.is_empty() {
            return Ok(false);
        }
        let mut next = configs.clone();
        for key in &keys {
            next.shift_remove(key);
        }
        if !discard {
            let mut gathered: Map<String, Value> = Map::new();
            for key in &keys {
                if let (Some(target), Some(entry)) = (set_aside_target(key), configs.get(key)) {
                    let merged = merge_config(gathered.get(target), Some(entry));
                    gathered.insert(target.to_string(), merged);
                }
            }
            for (target, entry) in gathered {
                let merged = merge_config(Some(&entry), configs.get(&target));
                next.insert(target, merged);
            }
        }
        settings.insert("pluginConfigs".to_string(), Value::Object(next));
        Ok(true)
    });
    if written.is_err() {
        return Outcome { options: 0, secrets: 0, failed: Some("settings") };
    }

    let mut secrets = 0;
    let mutated = crate::oauth::mutate_credentials(|root| {
        let stored = object_entry(root.get("pluginSecrets"));
        let mut keys: Vec<String> = stored.keys().filter(|key| set_aside_for(key, &ids)).cloned().collect();
        keys.sort();
        secrets = keys.len();
        if keys.is_empty() {
            return false;
        }
        let mut next = stored.clone();
        let mut gathered: Map<String, Value> = Map::new();
        for key in &keys {
            next.shift_remove(key);
            if let (Some(target), Some(entry)) = (set_aside_target(key), stored.get(key)) {
                let mut merged = object_entry(gathered.get(target));
                merged.extend(object_entry(Some(entry)));
                gathered.insert(target.to_string(), Value::Object(merged));
            }
        }
        if !discard {
            for (target, entry) in gathered {
                let mut merged = object_entry(Some(&entry));
                merged.extend(object_entry(stored.get(&target)));
                next.insert(target, Value::Object(merged));
            }
        }
        if let Some(object) = root.as_object_mut() {
            if next.is_empty() {
                object.shift_remove("pluginSecrets");
            } else {
                object.insert("pluginSecrets".to_string(), Value::Object(next));
            }
        }
        true
    });
    let readable = !matches!(crate::oauth::read_credentials_strict(Inaccessible::Failure), StrictRead::Failed);
    let failed = (mutated.is_err() || !readable).then_some("secrets");
    Outcome { options, secrets, failed }
}

pub fn run(args: &[String]) -> anyhow::Result<i32> {
    let Some(id) = args.iter().find(|arg| !arg.starts_with('-')) else {
        eprintln!("error: missing required argument 'plugin'");
        return Ok(1);
    };
    let discard = args.iter().any(|arg| arg == "--discard");
    let outcome = restore(id, discard);
    if let Some(failed) = outcome.failed {
        crate::console::cli_error!("{}", if failed == "settings" { SETTINGS_FAILED } else { SECRETS_FAILED });
        return Ok(1);
    }
    let text = if outcome.options + outcome.secrets == 0 {
        format!("No options or secrets are set aside for {id}.")
    } else if discard {
        format!("Discarded the options and secrets set aside for {id}.")
    } else {
        format!(
            "Restored the options and secrets set aside for {id}. Any plugin installed under that id can read them. What it saved in its data folder is not moved: `mikmik plugin list` says where that is."
        )
    };
    println!("{text}");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn set_aside_keys_name_their_plugin_id() {
        assert_eq!(set_aside_target(".set-aside/2026-01-01T00-00-00Z.abcdef/alpha@mkt"), Some("alpha@mkt"));
        assert_eq!(set_aside_target(".set-aside/stamp"), None);
        assert_eq!(set_aside_target("alpha@mkt"), None);
        let ids = stored_ids("alpha@mkt");
        assert!(set_aside_for(".set-aside/s/alpha@mkt", &ids));
        assert!(!set_aside_for(".set-aside/s/alpha@mkt2", &ids));
        assert!(set_aside_for(".set-aside/s/alpha/x", &stored_ids("alpha@inline")));
    }

    #[test]
    fn current_options_win_over_restored_ones() {
        let merged = merge_config(
            Some(&json!({"options": {"a": 1, "b": 1}, "mcpServers": {"s": {"x": 1}}})),
            Some(&json!({"options": {"b": 2}, "mcpServers": {"s": {"y": 2}}})),
        );
        assert_eq!(merged, json!({"options": {"a": 1, "b": 2}, "mcpServers": {"s": {"x": 1, "y": 2}}}));
    }
}
