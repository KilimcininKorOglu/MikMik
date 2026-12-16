use serde_json::Value;

const KEY: &str = "remoteControlAtStartup";

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Explicit {
    pub value: Option<bool>,
    pub ignored: Option<String>,
}

/// The value one settings source holds. Server-managed settings cannot turn
/// Remote Control on, so a `true` in policy settings counts only when a
/// managed tier of this computer sets it (`machine_on`).
fn value_of(by_source: &[(String, Value)], name: &str, machine_on: bool) -> Option<bool> {
    by_source
        .iter()
        .rev()
        .find(|(source, _)| source == name)
        .and_then(|(_, value)| value.as_bool())
        .filter(|on| name != "policySettings" || !*on || machine_on)
}

pub(super) fn explicit(by_source: &[(String, Value)], project_aliases_user: bool, legacy: Option<bool>, machine_on: bool) -> Explicit {
    let of = |name: &str| value_of(by_source, name, machine_on);
    let project = if project_aliases_user { None } else { of("projectSettings") };
    let local = of("localSettings");
    if project == Some(false) || local == Some(false) {
        return Explicit { value: Some(false), ignored: None };
    }
    let value = ["policySettings", "flagSettings", "userSettings"].iter().find_map(|name| of(name)).or(legacy);
    let ignored = (value != Some(true) && (project == Some(true) || local == Some(true))).then(|| {
        let tiers = match (project == Some(true), local == Some(true)) {
            (true, true) => "project and local",
            (true, false) => "project",
            _ => "local",
        };
        format!("remoteControlAtStartup: true in {tiers} settings ignored \u{2014} repo-scoped settings cannot enable Remote Control; set it at user scope (/config)")
    });
    Explicit { value, ignored }
}

// The trusted setting itself is consent. Seeing a previous dialog is not.
pub(super) fn startup(cwd: &std::path::Path) -> bool {
    if crate::env_registry::js_truthy("CLAUDE_CODE_REMOTE") {
        return false;
    }
    let setting = explicit_now(cwd);
    if let Some(line) = &setting.ignored {
        crate::skills::debug_log_line(line);
    }
    setting.value == Some(true)
}

fn project_aliases_user(cwd: &std::path::Path) -> bool {
    cwd.join(".claude").join("settings.json") == crate::config::config_dir().join("settings.json")
}

fn machine_on(by_source: &[(String, Value)]) -> bool {
    let on = Value::Bool(true);
    by_source.iter().any(|(source, value)| source == "policySettings" && *value == on)
        && crate::managed_settings::machine_tiers_set(KEY, &on)
}

fn explicit_now(cwd: &std::path::Path) -> Explicit {
    let by_source = crate::config::setting_by_source(KEY);
    let legacy = crate::config::global_root_shared().get(KEY).and_then(Value::as_bool);
    explicit(&by_source, project_aliases_user(cwd), legacy, machine_on(&by_source))
}

pub(super) fn explicit_value(cwd: &std::path::Path) -> Option<bool> {
    explicit_now(cwd).value
}

#[cfg(test)]
fn apply_choice_to(
    user: &mut serde_json::Map<String, Value>,
    global: &mut serde_json::Map<String, Value>,
    option: &str,
) {
    if option == "default" {
        crate::config::set_path_in(user, &[KEY], None);
        if global.contains_key(KEY) {
            crate::config::set_path_in(global, &[KEY], None);
        }
    } else {
        crate::config::set_path_in(user, &[KEY], Some(Value::Bool(option == "true")));
    }
}

pub(super) fn save_choice(option: &str) -> anyhow::Result<()> {
    if option == "default" {
        crate::config::transact_user_settings(|object| {
            crate::config::set_path_in(object, &[KEY], None);
            Ok(())
        })?;
        crate::config::transact_global(|root| {
            if let Some(object) = root.as_object_mut() {
                if object.contains_key(KEY) {
                    crate::config::set_path_in(object, &[KEY], None);
                }
            }
            Ok(())
        })?;
        Ok(())
    } else {
        let on = option == "true";
        crate::config::transact_user_settings(|object| {
            crate::config::set_path_in(object, &[KEY], Some(Value::Bool(on)));
            Ok(())
        })
    }
}

fn forced(by_source: &[(String, Value)], project_aliases_user: bool, machine_on: bool) -> bool {
    let of = |name: &str| value_of(by_source, name, machine_on);
    let project = if project_aliases_user { None } else { of("projectSettings") };
    if project == Some(false) || of("localSettings") == Some(false) {
        return false;
    }
    ["policySettings", "flagSettings", "userSettings"].iter().find(|name| of(name).is_some()).is_some_and(|name| *name != "userSettings")
}

pub(super) fn live_enabled(option: &str, wanted: bool, forced: bool) -> bool {
    wanted && (forced || option == "true")
}

pub(super) fn live_enabled_now(option: &str, cwd: &std::path::Path) -> bool {
    if crate::env_registry::js_truthy("CLAUDE_CODE_REMOTE") {
        return false;
    }
    let by_source = crate::config::setting_by_source(KEY);
    let alias = project_aliases_user(cwd);
    let machine = machine_on(&by_source);
    let legacy = crate::config::global_root_shared().get(KEY).and_then(Value::as_bool);
    let setting = explicit(&by_source, alias, legacy, machine);
    live_enabled(option, setting.value == Some(true), forced(&by_source, alias, machine))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tiers(rows: &[(&str, bool)]) -> Vec<(String, Value)> {
        rows.iter().map(|(source, value)| (source.to_string(), json!(value))).collect()
    }

    #[test]
    fn startup_requires_an_explicit_trusted_opt_in_and_honors_local_vetoes() {
        let decide = |rows: &[(&str, bool)], machine: bool| {
            explicit(&tiers(rows), false, None, machine).value == Some(true)
        };
        assert!(!decide(&[], false));
        assert!(decide(&[("userSettings", true)], false));
        assert!(decide(&[("policySettings", true)], true));
        assert!(!decide(&[("policySettings", true)], false));
        assert!(!decide(&[("projectSettings", true)], false));
        assert!(!decide(&[("policySettings", true), ("localSettings", false)], true));
    }

    #[test]
    fn repo_settings_only_turn_it_off_and_user_scope_turns_it_on() {
        assert_eq!(explicit(&tiers(&[("userSettings", true)]), false, None, false).value, Some(true));
        assert_eq!(explicit(&tiers(&[("userSettings", true), ("localSettings", false)]), false, None, false).value, Some(false));
        let repo_on = explicit(&tiers(&[("projectSettings", true), ("localSettings", true)]), false, None, false);
        assert_eq!(repo_on.value, None);
        assert_eq!(
            repo_on.ignored.as_deref(),
            Some("remoteControlAtStartup: true in project and local settings ignored \u{2014} repo-scoped settings cannot enable Remote Control; set it at user scope (/config)")
        );
        assert_eq!(explicit(&tiers(&[("projectSettings", true)]), false, Some(true), false), Explicit { value: Some(true), ignored: None }, "the legacy global copy still counts");
        assert_eq!(explicit(&tiers(&[("projectSettings", false)]), true, Some(true), false).value, Some(true), "a project file that is the user file is not a repo tier");
        assert_eq!(explicit(&tiers(&[("userSettings", false), ("policySettings", true)]), false, None, true).value, Some(true), "MDM or managed-settings.json outranks user");
    }

    #[test]
    fn server_managed_settings_cannot_turn_it_on_but_can_turn_it_off() {
        assert_eq!(explicit(&tiers(&[("policySettings", true)]), false, None, false).value, None);
        assert_eq!(explicit(&tiers(&[("userSettings", false), ("policySettings", true)]), false, None, false).value, Some(false), "each person chooses");
        assert_eq!(explicit(&tiers(&[("userSettings", true), ("policySettings", false)]), false, None, false).value, Some(false));
        assert!(!forced(&tiers(&[("userSettings", false), ("policySettings", true)]), false, false));
        assert!(forced(&tiers(&[("userSettings", true), ("policySettings", false)]), false, false));
    }

    #[test]
    fn a_config_pick_sets_the_live_session_unless_managed_or_flag_settings_decide() {
        assert!(!live_enabled("false", false, false));
        assert!(live_enabled("true", true, false));
        assert!(!live_enabled("default", true, false), "a default no longer turns Remote Control on");
        assert!(live_enabled("default", true, true));
        assert!(live_enabled("false", true, true));
        assert!(forced(&tiers(&[("userSettings", false), ("policySettings", true)]), false, true));
        assert!(forced(&tiers(&[("flagSettings", true)]), false, false));
        assert!(!forced(&tiers(&[("userSettings", true)]), false, false));
        assert!(!forced(&tiers(&[("policySettings", true), ("localSettings", false)]), false, true));
    }

    #[test]
    fn config_pick_writes_user_settings_and_default_clears_both_user_and_legacy() {
        let mut user = serde_json::Map::new();
        let mut global = serde_json::Map::new();
        global.insert(KEY.into(), Value::Bool(true));

        apply_choice_to(&mut user, &mut global, "false");
        assert_eq!(user.get(KEY), Some(&Value::Bool(false)));
        assert_eq!(global.get(KEY), Some(&Value::Bool(true)));
        let by_source = vec![("userSettings".to_string(), Value::Bool(false))];
        assert_eq!(explicit(&by_source, false, global.get(KEY).and_then(Value::as_bool), false).value, Some(false));

        apply_choice_to(&mut user, &mut global, "true");
        assert_eq!(user.get(KEY), Some(&Value::Bool(true)));
        let by_source = vec![("userSettings".to_string(), Value::Bool(true))];
        assert_eq!(explicit(&by_source, false, global.get(KEY).and_then(Value::as_bool), false).value, Some(true));

        apply_choice_to(&mut user, &mut global, "default");
        assert!(!user.contains_key(KEY));
        assert!(!global.contains_key(KEY));
        assert_eq!(explicit(&[], false, global.get(KEY).and_then(Value::as_bool), false).value, None);
    }
}
