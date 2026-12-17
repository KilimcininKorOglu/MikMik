use std::path::Path;

use serde_json::{Map, Value};

const INSTRUCTIONS: &str = include_str!("../assets/bundled-skills/update-config/SKILL.md");

const LISTED_WIDTH: usize = 80;

fn parse(text: &str) -> Result<Value, String> {
    crate::managed_settings::parse_settings_document(text)
        .map_err(|_| crate::chrome::jsc_json::parse_error(text).unwrap_or_else(|| "JSON Parse error: Unable to parse JSON string".to_string()))
}

pub(crate) fn is_settings_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let parent = path.parent();
    if matches!(name, "settings.json" | "settings.local.json") {
        let in_dot_claude = parent.and_then(Path::file_name).and_then(|dir| dir.to_str()) == Some(".claude");
        if in_dot_claude || parent == Some(crate::config::config_dir().as_path()) {
            return true;
        }
    }
    let managed = crate::managed_settings::root();
    path == managed.join("managed-settings.json") || (path.starts_with(managed.join("managed-settings.d")) && name.ends_with(".json"))
}

pub(crate) fn validate(text: &str) -> Result<(), String> {
    let value = parse(text).map_err(|message| format!("Invalid JSON: {message}"))?;
    let problems = crate::managed_settings::settings_edit_problems(&value);
    if problems.is_empty() {
        return Ok(());
    }
    Err(format!("Settings validation failed:\n{}", problems.join("\n")))
}

pub(crate) fn refused_edit(path: &Path, old: &str, new: &str) -> Option<String> {
    if !is_settings_file(path) || validate(old).is_err() {
        return None;
    }
    let error = validate(new).err()?;
    Some(format!(
        "Claude Code settings.json validation failed after edit:\n{error}\n{}\nIMPORTANT: Do not update the env unless explicitly instructed to do so.",
        changed_keys_note(old, new)
    ))
}

fn settings_schema() -> Value {
    let mut schema: Value = serde_json::from_str(crate::bundled_assets::SETTINGS_SCHEMA.text()).expect("settings schema asset is JSON");
    if let Some(Value::Array(modes)) = schema.pointer_mut("/properties/permissions/properties/defaultMode/enum") {
        if modes.last().and_then(Value::as_str) == Some("manual") {
            modes.pop();
        }
    }
    schema
}

fn changed_keys_note(old: &str, new: &str) -> String {
    let Ok(Value::Object(new)) = parse(new) else { return String::new() };
    let old = parse(old).ok();
    let schema = settings_schema();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else { return String::new() };
    let changed: Vec<&String> = new.keys().filter(|key| old.as_ref().and_then(|old| old.get(key.as_str())) != new.get(key.as_str())).collect();
    let known: Map<String, Value> = changed.iter().filter_map(|key| properties.get(key.as_str()).map(|schema| ((*key).clone(), schema.clone()))).collect();
    let mut note = String::new();
    let unknown = known.len() < changed.len();
    if !known.is_empty() {
        note.push_str(&format!("\nSchema of the keys this edit changed:\n{}\n", stringify(&Value::Object(known))));
    }
    if unknown {
        note.push_str(&format!("\nValid top-level keys: {}\n", properties.keys().cloned().collect::<Vec<_>>().join(", ")));
    }
    note
}

fn stringify(value: &Value) -> String {
    serde_json::to_string_pretty(value).expect("JSON value serializes")
}

fn prompt_schema() -> Value {
    let mut schema = settings_schema();
    if let Some(Value::Array(modes)) = schema.pointer_mut("/properties/permissions/properties/defaultMode/enum") {
        modes.retain(|mode| mode.as_str() != Some("manual"));
    }
    if let Some(attribution) = schema.pointer_mut("/properties/attribution") {
        let object = attribution.get("anyOf").and_then(Value::as_array).and_then(|options| options.iter().find(|option| option.get("type").and_then(Value::as_str) == Some("object"))).cloned();
        if let Some(Value::Object(object)) = object {
            let mut flat = Map::new();
            if let Some(description) = attribution.get("description") {
                flat.insert("description".into(), description.clone());
            }
            flat.extend(object);
            *attribution = Value::Object(flat);
        }
    }
    schema
}

pub(crate) fn schema_files() -> Vec<(String, String)> {
    let schema = prompt_schema();
    let Some(Value::Object(properties)) = schema.get("properties") else { return Vec::new() };
    properties.iter().map(|(key, value)| (format!("schema/{key}.json"), stringify(value))).collect()
}

fn all_settings(schema: &Value) -> String {
    let empty = Map::new();
    let properties = schema.get("properties").and_then(Value::as_object).unwrap_or(&empty);
    let rows: Vec<String> = properties
        .iter()
        .map(|(key, value)| {
            let text = match value {
                Value::Object(fields) => match fields.get("description") {
                    Some(Value::String(description)) => description.clone(),
                    Some(other) => other.to_string(),
                    None => fields.get("properties").and_then(Value::as_object).map(|nested| nested.keys().cloned().collect::<Vec<_>>().join(", ")).unwrap_or_default(),
                },
                _ => String::new(),
            };
            format!("- {key}: {}", crate::scheduled_firing::truncate_width(&text, LISTED_WIDTH))
        })
        .collect();
    format!(
        "\n\n## All Settings\n\nEvery top-level key of settings.json, with the start of its description. Before you write a key whose exact shape is not shown above, Read `schema/<key>.json` in this skill's base directory (for example `schema/sandbox.json`): it holds the key's full description and JSON schema, nested keys included. Read only the keys you need. The directory does not survive a resume: if a Read fails, load this skill again for a new one.\n\n{}",
        rows.join("\n")
    )
}

pub(crate) fn update_config_body(args: &str, listed: bool) -> String {
    if let Some(task) = args.strip_prefix("[hooks-only]") {
        let task = task.trim_matches(crate::session_title::js_space);
        let hooks = INSTRUCTIONS.find("## Hooks Configuration").unwrap_or(0);
        let building = INSTRUCTIONS.find("## Constructing a Hook").unwrap_or(INSTRUCTIONS.len());
        let examples = INSTRUCTIONS.find("\n\n## Example Workflows").unwrap_or(INSTRUCTIONS.len());
        let mut text = format!("{}\n\n{}", &INSTRUCTIONS[hooks..building.saturating_sub(2).max(hooks)], &INSTRUCTIONS[building..examples]);
        if !task.is_empty() {
            text.push_str(&format!("\n\n## Task\n\n{task}"));
        }
        return text;
    }
    let schema = prompt_schema();
    let mut text = INSTRUCTIONS.to_string();
    if listed {
        text.push_str(&all_settings(&schema));
    } else {
        text.push_str(&format!("\n\n## Full Settings JSON Schema\n\n```json\n{}\n```", stringify(&schema)));
    }
    if !args.is_empty() {
        text.push_str(&format!("\n\n## User Request\n\n{args}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_settings_edits_refuse_both_excess_nesting_and_malformed_json() {
        let text = format!(r#"{{"hooks":{}0{}}}"#, "[".repeat(20_000), "]".repeat(20_000));
        assert!(validate(&text).unwrap_err().contains("nested more than 64 levels"));
        assert!(validate(&text[..text.len() - 1]).unwrap_err().starts_with("Invalid JSON:"));
    }

    #[test]
    fn a_settings_edit_that_breaks_the_file_quotes_only_the_changed_keys() {
        let path = Path::new("/work/project/.claude/settings.json");
        let old = r#"{"model": "sonnet", "includeCoAuthoredBy": true}"#;
        let new = r#"{"model": "sonnet", "includeCoAuthoredBy": "yes"}"#;
        let refusal = refused_edit(path, old, new).expect("the edit is refused");
        assert!(refusal.starts_with("Claude Code settings.json validation failed after edit:\nSettings validation failed:\n- includeCoAuthoredBy: Expected boolean, but received string. Use true or false without quotes."), "{refusal}");
        assert!(refusal.contains("\nSchema of the keys this edit changed:\n{\n  \"includeCoAuthoredBy\": {"), "{refusal}");
        assert!(!refusal.contains("\"model\": {"), "an unchanged key is not quoted: {refusal}");
        assert!(!refusal.contains("Valid top-level keys"), "{refusal}");
        assert!(refusal.ends_with("\nIMPORTANT: Do not update the env unless explicitly instructed to do so."), "{refusal}");
        let typo = refused_edit(path, old, r#"{"model": "sonnet", "includeCoAuthoredBy": true, "modle": "opus"}"#).expect("refused");
        assert!(typo.contains("- : Unrecognized field: modle"), "{typo}");
        assert!(typo.contains("\nValid top-level keys: $schema, apiKeyHelper, "), "{typo}");
        assert_eq!(refused_edit(path, "{\"model\": 1}", new), None);
        assert_eq!(refused_edit(Path::new("/work/project/config.json"), old, new), None);
        assert!(validate("{\"model\": \"sonnet\",}").unwrap_err().starts_with("Invalid JSON: JSON Parse error:"));
    }

    #[test]
    fn the_terminal_prompt_lists_the_keys_and_leaves_their_schema_in_files() {
        let listed = update_config_body("allow npm", true);
        assert!(listed.starts_with("# Update Config Skill\n"));
        assert!(listed.contains("\n\n## All Settings\n\nEvery top-level key of settings.json,"));
        assert!(!listed.contains("## Full Settings JSON Schema"));
        assert!(listed.ends_with("\n\n## User Request\n\nallow npm"));
        let row = listed.lines().find(|line| line.starts_with("- cleanupPeriodDays: ")).expect("a row per key");
        assert!(row.ends_with('\u{2026}'));
        assert!(listed.len() < 40_000, "the list is far smaller than the schema: {}", listed.len());
        let files = schema_files();
        let (name, body) = files.iter().find(|(name, _)| name == "schema/attribution.json").expect("a file per key");
        assert_eq!(name, "schema/attribution.json");
        assert!(body.starts_with("{\n  \"description\": \"Customize attribution text"), "{body}");
        assert!(!body.contains("anyOf"), "attribution is its object form: {body}");
        let full = update_config_body("", false);
        let schema = &full[full.find("\n\n## Full Settings JSON Schema\n\n```json\n{\n  \"$schema\"").expect("the whole schema")..];
        assert!(schema.contains("\"dontAsk\""), "the defaultMode modes stay: {schema}");
        assert!(!schema.contains("\"manual\""), "the skill's schema has no `manual` alias (`Fn` skips `V8d`)");
        let hooks = update_config_body("[hooks-only] format on save", true);
        assert!(hooks.starts_with("## Hooks Configuration\n"));
        assert!(hooks.contains("\n\n## Constructing a Hook (with verification)\n"));
        assert!(hooks.ends_with("\n\n## Task\n\nformat on save"));
    }

    #[test]
    fn a_settings_edit_names_dead_patterns_refused_payloads_and_bad_entries() {
        let lines = |text: &str| validate(text).unwrap_err();
        let pattern = lines(r#"{"blockedMarketplaces": [{"source": "hostPattern", "hostPattern": "("}]}"#);
        assert!(pattern.contains("- blockedMarketplaces[0]: hostPattern: regex does not compile; the entry cannot be enforced \u{2014} on policy tiers (managed settings) clients keep it with a warning, but it can never match, so it blocks nothing; in user/project/local files the key is inert; fix or remove the entry"), "{pattern}");
        let payload = lines(r#"{"policyHelpers": {"default": {"allowedProviders": "x"}}}"#);
        assert!(payload.contains("- policyHelpers.default: not a valid static settings payload \u{2014} Claude Code refuses to start on it when delivered from an OS-admin policy source (payload rejected: allowedProviders: must be an array of provider names; received string)"), "{payload}");
        let hook = lines(r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "x", "shell": "zsh"}]}]}}"#);
        assert!(hook.contains("- hooks.Stop.0.hooks.0.shell: Invalid value. Expected one of: \"bash\", \"powershell\""), "{hook}");
        let server = lines(r#"{"allowedMcpServers": [{"serverName": "bad name"}]}"#);
        assert!(server.contains("- allowedMcpServers.0.serverName: "), "{server}");
    }

    #[test]
    fn the_terminal_preload_of_update_config_lists_the_keys() {
        const CHILD: &str = "UPDATE_CONFIG_PRELOAD_CHILD";
        if crate::runtime_env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "settings_edit_validation::tests::the_terminal_preload_of_update_config_lists_the_keys"])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        assert!(crate::skills::bundled_body("update-config").unwrap().contains("## Full Settings JSON Schema"));
        crate::transcript::set_interactive();
        let body = crate::skills::bundled_body("update-config").unwrap();
        assert!(body.contains("\n\n## All Settings\n\n"), "{body}");
        assert!(!body.contains("## Full Settings JSON Schema"));
    }
}
