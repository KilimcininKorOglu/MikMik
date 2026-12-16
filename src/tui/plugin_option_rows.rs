use std::path::Path;

use anyhow::Result;
use serde_json::{json, Value};

use super::panel::{Choice, DialogSpec, RowKind, SettingRow};

const MANAGED: &str = "Set by your organization's managed settings (pluginConfigs)";
const FLAG: &str = "Set by --settings for this session (pluginConfigs)";

enum Kind {
    Boolean,
    Choice(Vec<String>),
    Text,
    Number { min: Option<f64>, max: Option<f64> },
}

struct OptionRow {
    name: String,
    plugin: String,
    plugin_id: String,
    key: String,
    label: String,
    description: String,
    kind: Kind,
    value: Option<Value>,
    lock: Option<&'static str>,
}

fn clean(value: Option<&Value>) -> String {
    let Some(text) = value.and_then(Value::as_str) else { return String::new() };
    let mut out = String::new();
    let mut chars = text.chars().take(4096).peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // An escape sequence: its introducer through its final byte.
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        if !c.is_control() {
            out.push(c);
        }
    }
    out.chars().take(1024).collect()
}

fn config_ids(plugin_id: &str) -> Vec<String> {
    match plugin_id.strip_suffix("@inline").filter(|name| !name.is_empty() && !name.contains('@')) {
        Some(name) => vec![name.to_string(), plugin_id.to_string()],
        None => vec![plugin_id.to_string()],
    }
}

fn plugins(cwd: &Path) -> Vec<(String, String, Value)> {
    let manifest = |root: &Path| {
        std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or(Value::Null)
    };
    let mut out: Vec<(String, String, Value)> = crate::skills::installed_plugin_records(cwd)
        .into_iter()
        .map(|(key, root, _)| {
            let name = key.split('@').next().unwrap_or(&key).to_string();
            (name, key, manifest(&root))
        })
        .collect();
    for (name, root) in crate::skills::installed_plugins(cwd) {
        if !out.iter().any(|(known, _, _)| *known == name) {
            out.push((name.clone(), format!("{name}@inline"), manifest(&root)));
        }
    }
    out
}

fn option_rows(cwd: &Path) -> Vec<OptionRow> {
    let sources = crate::config::setting_by_source("pluginConfigs");
    let plugins = plugins(cwd);
    let mut rows = Vec::new();
    for (name, plugin_id, manifest) in &plugins {
        let Some(options) = manifest.get("userConfig").and_then(Value::as_object) else { continue };
        let plugin = clean(Some(&Value::String(name.clone())));
        let shared_name = plugins
            .iter()
            .any(|(other, other_id, _)| other_id != plugin_id && clean(Some(&Value::String(other.clone()))).to_lowercase() == plugin.to_lowercase());
        let prefix = if shared_name { plugin_id.clone() } else { name.clone() };
        let ids = config_ids(plugin_id);
        let set_in = |source: &str, key: &str| {
            sources.iter().any(|(name, configs)| {
                name == source && ids.iter().any(|id| configs.get(id).and_then(|entry| entry.get("options")).and_then(|options| options.get(key)).is_some())
            })
        };
        for (key, option) in options {
            if option.get("sensitive") == Some(&Value::Bool(true)) || option.get("multiple") == Some(&Value::Bool(true)) {
                continue;
            }
            let lock = if set_in("policySettings", key) {
                Some(MANAGED)
            } else if set_in("flagSettings", key) {
                Some(FLAG)
            } else {
                None
            };
            let value = sources
                .iter()
                .flat_map(|(_, configs)| ids.iter().filter_map(move |id| configs.get(id)?.get("options")?.get(key)))
                .last()
                .or_else(|| option.get("default"))
                .cloned();
            let number = |field: &str| option.get(field).and_then(Value::as_f64);
            let kind = match (option.get("type").and_then(Value::as_str), option.get("options").and_then(Value::as_array)) {
                (Some("boolean"), _) => Kind::Boolean,
                (Some("string"), Some(choices)) => {
                    let mut kept: Vec<String> = Vec::new();
                    for choice in choices.iter().map(|choice| clean(Some(choice))) {
                        if !choice.is_empty() && !kept.contains(&choice) {
                            kept.push(choice);
                        }
                    }
                    Kind::Choice(kept)
                }
                (Some("number"), _) => Kind::Number { min: number("min"), max: number("max") },
                _ => Kind::Text,
            };
            rows.push(OptionRow {
                name: format!("{prefix}.{key}"),
                plugin: plugin.clone(),
                plugin_id: plugin_id.clone(),
                key: key.clone(),
                label: clean(option.get("title")),
                description: clean(option.get("description")),
                kind,
                value,
                lock,
            });
        }
    }
    rows
}

fn shown(value: &Option<Value>) -> String {
    let text = match value {
        None => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    };
    clean(Some(&Value::String(text.replace(['\t', '\n', '\r'], " "))))
}

fn number_hint(min: Option<f64>, max: Option<f64>) -> String {
    let bound = |value: Option<f64>, infinite: &str| value.map_or_else(|| infinite.to_string(), |value| value.to_string());
    if min.is_none() && max.is_none() {
        return "It takes a number.".into();
    }
    format!("It takes a number between {} and {}.", bound(min, "-\u{221e}"), bound(max, "\u{221e}"))
}

pub(super) fn setting_rows(cwd: &Path) -> Vec<SettingRow> {
    option_rows(cwd)
        .into_iter()
        .map(|row| {
            let subtitle = format!("{} \u{b7} {}", row.description, row.plugin);
            let mut setting = SettingRow {
                id: row.name.clone().into(),
                label: format!("{} \u{b7} {}", row.label, row.plugin),
                search: None,
                extra: vec![format!("{} {} {}", row.label, row.plugin, row.description)],
                value: shown(&row.value),
                desc: row.lock.map(str::to_string),
                disabled: row.lock.is_some(),
                kind: RowKind::Link,
                dialog: None,
            };
            match row.kind {
                Kind::Boolean => {
                    let on = matches!(&row.value, Some(Value::Bool(true))) || matches!(&row.value, Some(Value::String(text)) if text == "true");
                    setting.value = on.to_string();
                    setting.kind = RowKind::Bool(on);
                }
                Kind::Choice(choices) => {
                    let current = choices.iter().position(|choice| *choice == setting.value).unwrap_or(0);
                    setting.extra.extend(choices.iter().cloned());
                    setting.dialog = Some(DialogSpec::Pick {
                        title: row.label.clone(),
                        desc: Some(subtitle),
                        body: Vec::new(),
                        choices: choices
                            .iter()
                            .map(|choice| Choice { id: choice.clone(), label: choice.clone(), desc: None, accent: None })
                            .collect(),
                        current,
                        footer: true,
                    });
                }
                Kind::Text | Kind::Number { .. } => {
                    let hint = match row.kind {
                        Kind::Number { min, max } => number_hint(min, max),
                        _ => subtitle,
                    };
                    setting.dialog = Some(DialogSpec::Language { title: row.label.clone(), placeholder: setting.value.clone(), hint });
                }
            }
            setting
        })
        .collect()
}

pub(super) fn owns(cwd: &Path, id: &str) -> bool {
    id.contains('.') && option_rows(cwd).iter().any(|row| row.name == id)
}

pub(super) fn save(cwd: &Path, id: &str, input: &str) -> Result<()> {
    let Some(row) = option_rows(cwd).into_iter().find(|row| row.name == id) else {
        anyhow::bail!("Unknown setting: {id}");
    };
    if let Some(reason) = row.lock {
        anyhow::bail!("{reason}");
    }
    let value = match &row.kind {
        Kind::Boolean => json!(input == "true"),
        Kind::Choice(_) | Kind::Text => json!(input),
        Kind::Number { min, max } => {
            let number = input.trim().parse::<f64>().ok().filter(|number| {
                !input.trim().is_empty() && number.is_finite() && min.is_none_or(|min| *number >= min) && max.is_none_or(|max| *number <= max)
            });
            match number {
                Some(number) => json!(number),
                None => anyhow::bail!("{}", number_hint(*min, *max)),
            }
        }
    };
    if row.value.as_ref() == Some(&value) {
        return Ok(());
    }
    crate::config::transact_user_settings(|object| {
        crate::config::set_path_in(object, &["pluginConfigs", row.plugin_id.as_str(), "options", row.key.as_str()], Some(value));
        Ok(())
    })
}
