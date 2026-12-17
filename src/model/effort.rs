use serde_json::Value;
use std::collections::BTreeMap;

const BEFORE_PER_MODEL: [&str; 19] = [
    "claude-3-5-haiku",
    "claude-3-5-sonnet",
    "claude-3-7-sonnet",
    "claude-haiku-4-5",
    "claude-sonnet-4-0",
    "claude-sonnet-4-5",
    "claude-sonnet-4-6",
    "claude-sonnet-5",
    "claude-opus-4-0",
    "claude-opus-4-1",
    "claude-opus-4-5",
    "claude-opus-4-6",
    "claude-opus-4-7",
    "claude-opus-4-8",
    "claude-opus-5",
    "claude-fable-5",
    "claude-fable-5-1",
    "claude-mythos-5",
    "claude-mythos-5-1",
];

#[derive(Debug, Default, PartialEq)]
pub struct Table {
    pub default: Option<String>,
    pub legacy_user: Option<String>,
    pub by_model: BTreeMap<String, Option<String>>,
}

fn savable(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).filter(|level| matches!(*level, "low" | "medium" | "high" | "xhigh")).map(str::to_string)
}

pub fn key(model: &str) -> String {
    super::canonical(&crate::agent::resolve_model_alias(model.trim()))
}

fn managed_or_flag(source: &str) -> bool {
    matches!(source, "policySettings" | "flagSettings")
}

pub fn held(global: &Value, fable_pin: Option<&str>) -> Vec<String> {
    if global.get("firstStartVersion").is_some() {
        return Vec::new();
    }
    let unpinned = |flag: &str| match global.get(flag) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(on)) => *on,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    };
    let mut held = Vec::new();
    if !unpinned("unpinOpus47LaunchEffort") {
        held.push("claude-opus-4-7".to_string());
    }
    if !unpinned("unpinOpus48LaunchEffort") {
        held.push("claude-opus-4-8".to_string());
    }
    if !unpinned("unpinFable5LaunchEffort") {
        held.push("claude-fable-5".to_string());
        if let Some(pin) = fable_pin.filter(|pin| !pin.is_empty()) {
            if !key(pin).starts_with("claude-fable-") {
                held.push(key(pin));
            }
        }
    }
    held
}

pub fn table(sources: &[(String, Value)], held: &[String], org_held: Option<&str>) -> Table {
    let mut legacy_user = None;
    let mut default = None;
    let mut walked: Vec<(&str, bool, &Value)> = Vec::new();
    for (source, settings) in sources {
        let sets = settings.get("effortLevel").is_some();
        if source == "userSettings" {
            legacy_user = savable(settings.get("effortLevel"));
            walked.push((source, false, settings));
            continue;
        }
        if sets {
            default = Some(savable(settings.get("effortLevel")));
        }
        walked.push((source, sets, settings));
    }
    walked.reverse();
    let levels: Vec<BTreeMap<String, &Value>> = walked
        .iter()
        .map(|(_, _, settings)| {
            let mut map = BTreeMap::new();
            let Some(models) = settings.get("modelSettings").and_then(Value::as_object) else { return map };
            for (name, entry) in models {
                let Some(level) = entry.get("effortLevel") else { continue };
                let id = key(name);
                if *name == id || !map.contains_key(&id) {
                    map.insert(id, level);
                }
            }
            map
        })
        .collect();
    let mut names: Vec<String> = org_held.map(str::to_string).into_iter().collect();
    for map in &levels {
        names.extend(map.keys().cloned());
    }
    let mut by_model = BTreeMap::new();
    for name in names {
        let org = org_held == Some(name.as_str());
        if org {
            by_model.insert(name.clone(), None);
        }
        for (at, (source, sets, settings)) in walked.iter().enumerate() {
            if org && !managed_or_flag(source) {
                continue;
            }
            if let Some(level) = levels[at].get(&name) {
                by_model.insert(name.clone(), savable(Some(level)));
                break;
            }
            if *sets {
                by_model.insert(name.clone(), savable(settings.get("effortLevel")));
                break;
            }
        }
    }
    if sources.iter().any(|(source, settings)| source != "userSettings" && settings.get("effortLevel").is_some()) {
        legacy_user = None;
    }
    if legacy_user.is_some() {
        for name in held {
            by_model.entry(name.clone()).or_insert(None);
        }
    }
    Table { default: default.flatten(), legacy_user, by_model }
}

fn takes_legacy(id: &str) -> bool {
    BEFORE_PER_MODEL.contains(&id) || !super::access::plain_claude_id(id)
}

pub fn level_for(table: &Table, model: &str) -> Option<String> {
    let id = key(model);
    if let Some(level) = table.by_model.get(&id) {
        return level.clone();
    }
    if table.default.is_some() || table.legacy_user.is_none() {
        return table.default.clone();
    }
    takes_legacy(&id).then(|| table.legacy_user.clone()).flatten()
}

fn org_held_model(model: &str) -> Option<String> {
    crate::effort_command::org_default(model).filter(|(_, overrides)| *overrides).map(|_| key(model))
}

pub fn settings_level(model: &str) -> Option<String> {
    let global = crate::config::read_global_root();
    let held = held(&global, crate::runtime_env::var("ANTHROPIC_DEFAULT_FABLE_MODEL").ok().as_deref());
    let table = table(&crate::config::settings_sources(), &held, org_held_model(model).as_deref());
    level_for(&table, model)
}

/// The level a model runs at for an asked level: a managed lock wins;
/// otherwise a number runs as `high`, then the cap and the model hold it.
pub fn fit(model: &str, level: &str) -> String {
    if let Some(locked) = crate::effort_command::locked_level(model) {
        return locked;
    }
    super::clamp_effort(model, capped(level, crate::effort_command::cap(model)))
}

fn capped<'a>(level: &'a str, cap: Option<&'a str>) -> &'a str {
    let level = if super::EFFORT_LEVELS.contains(&level) { level } else { "high" };
    let rank = |level: &str| super::EFFORT_LEVELS.iter().position(|known| *known == level);
    cap.filter(|cap| rank(level) > rank(cap)).unwrap_or(level)
}

/// The session's level with no explicit choice: the settings level, else
/// the model's default, held to the cap like any other.
pub fn session_level(model: &str) -> String {
    let level = settings_level(model).unwrap_or_else(|| super::default_effort(model));
    fit(model, &level)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sources(list: &[(&str, Value)]) -> Vec<(String, Value)> {
        list.iter().map(|(name, value)| (name.to_string(), value.clone())).collect()
    }

    fn held_launch() -> Vec<String> {
        held(&json!({}), None)
    }

    #[test]
    fn a_number_runs_as_high_and_the_cap_holds_every_level() {
        assert_eq!(capped("32000", Some("medium")), "medium");
        assert_eq!(capped("32000", None), "high");
        assert_eq!(capped("max", Some("low")), "low");
        assert_eq!(capped("low", Some("medium")), "low");
        assert_eq!(capped("xhigh", None), "xhigh");
    }

    #[test]
    fn a_legacy_user_level_skips_models_released_after_per_model_effort() {
        let table = table(&sources(&[("userSettings", json!({"effortLevel": "low"}))]), &held_launch(), None);
        assert_eq!(level_for(&table, "claude-sonnet-4-5"), Some("low".into()));
        assert_eq!(level_for(&table, "claude-opus-5-5"), None, "a newer model starts at its default");
        assert_eq!(level_for(&table, "my-proxy-model"), Some("low".into()), "an id that is not a Claude id still takes it");
        assert_eq!(level_for(&table, "claude-opus-4-8"), None);
        assert_eq!(level_for(&table, "claude-fable-5"), None);
        assert_eq!(level_for(&table, "claude-opus-4-6"), Some("low".into()));
    }

    #[test]
    fn a_fresh_install_or_unpin_lifts_the_launch_hold() {
        let user = sources(&[("userSettings", json!({"effortLevel": "medium"}))]);
        let fresh = table(&user, &held(&json!({"firstStartVersion": "2.1.337"}), None), None);
        assert_eq!(level_for(&fresh, "claude-opus-4-8"), Some("medium".into()));
        let unpinned = table(&user, &held(&json!({"unpinOpus48LaunchEffort": true}), None), None);
        assert_eq!(level_for(&unpinned, "claude-opus-4-8"), Some("medium".into()));
        assert_eq!(level_for(&unpinned, "claude-opus-4-7"), None);
    }

    #[test]
    fn a_project_or_managed_level_lifts_the_hold_and_reaches_every_model() {
        let table = table(
            &sources(&[("userSettings", json!({"effortLevel": "low"})), ("projectSettings", json!({"effortLevel": "xhigh"}))]),
            &held_launch(),
            None,
        );
        assert_eq!(table.legacy_user, None);
        assert_eq!(level_for(&table, "claude-opus-4-8"), Some("xhigh".into()));
        assert_eq!(level_for(&table, "claude-opus-5-5"), Some("xhigh".into()));
    }

    #[test]
    fn a_per_model_level_wins_until_a_higher_source_sets_a_top_level_one() {
        let user = json!({"effortLevel": "low", "modelSettings": {"claude-opus-4-8": {"effortLevel": "high"}}});
        let table_user = table(&sources(&[("userSettings", user.clone())]), &held_launch(), None);
        assert_eq!(level_for(&table_user, "claude-opus-4-8"), Some("high".into()), "a per-model level lifts the hold");
        let local = table(&sources(&[("userSettings", user), ("localSettings", json!({"effortLevel": "medium"}))]), &held_launch(), None);
        assert_eq!(level_for(&local, "claude-opus-4-8"), Some("medium".into()));
        let max = table(&sources(&[("userSettings", json!({"modelSettings": {"claude-opus-4-8": {"effortLevel": "max"}}}))]), &[], None);
        assert_eq!(level_for(&max, "claude-opus-4-8"), None);
    }

    #[test]
    fn an_overriding_org_default_yields_only_to_managed_and_flag_levels() {
        let user = ("userSettings", json!({"modelSettings": {"claude-opus-4-8": {"effortLevel": "high"}}}));
        let only_user = table(&sources(&[user.clone()]), &[], Some("claude-opus-4-8"));
        assert_eq!(level_for(&only_user, "claude-opus-4-8"), None);
        let managed = table(&sources(&[user, ("policySettings", json!({"effortLevel": "low"}))]), &[], Some("claude-opus-4-8"));
        assert_eq!(level_for(&managed, "claude-opus-4-8"), Some("low".into()));
    }
}
