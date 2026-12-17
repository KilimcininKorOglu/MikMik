use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Map, Value};

pub(super) const MIGRATION_VERSION: u64 = 15;

const LEGACY_OPUS: [&str; 4] = ["claude-opus-4-20250514", "claude-opus-4-1-20250805", "claude-opus-4-0", "claude-opus-4-1"];
const SONNET_45: [&str; 4] = ["claude-sonnet-4-5-20250929", "claude-sonnet-4-5-20250929[1m]", "sonnet-4-5-20250929", "sonnet-4-5-20250929[1m]"];
const FABLE_51: [&str; 2] = ["claude-fable-5-1", "claude-fable-5-1[1m]"];
const PROVIDER_ENV: [&str; 9] = [
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_GATEWAY",
];
const MODEL_STAMPS: [&str; 4] =
    ["sonnet45To46MigrationTimestamp", "fable51ToFableAliasMigrationTimestamp", "legacyOpusMigrationTimestamp", "opusProMigrationTimestamp"];

#[derive(Clone, Debug, Default)]
pub(super) struct Facts {
    pub first_party: bool,
    pub first_party_base_url: bool,
    pub plan: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub legacy_remap: bool,
    pub oauth_scopes_env: bool,
    pub provider_env_in_settings: bool,
    pub signed_in: bool,
    pub fable_allowed: bool,
    pub auto_mode_enabled: bool,
    pub other_source_skips_dangerous_prompt: bool,
    pub other_source_model: bool,
}

#[derive(Debug, Default)]
pub(super) struct Plan {
    pub user_edits: Vec<(Vec<&'static str>, Option<Value>)>,
    pub set_env: Vec<(&'static str, &'static str)>,
}

fn model_of(user: &Map<String, Value>) -> Option<&str> {
    user.get("model").and_then(Value::as_str)
}

pub(super) fn plan(global: &mut Map<String, Value>, user: &mut Map<String, Value>, facts: &Facts, now_ms: i64) -> Plan {
    let mut plan = Plan::default();
    let edit = |user: &mut Map<String, Value>, plan: &mut Plan, path: &[&'static str], value: Option<Value>| {
        super::set_path_in(user, path, value.clone());
        plan.user_edits.push((path.to_vec(), value));
    };
    let later_start = global.get("numStartups").and_then(Value::as_u64).unwrap_or(0) > 1;

    if global.get("autoUpdates") == Some(&Value::Bool(false)) && global.get("autoUpdatesProtectedForNative") != Some(&Value::Bool(true)) {
        edit(user, &mut plan, &["env", "DISABLE_AUTOUPDATER"], Some(json!("1")));
        plan.set_env.push(("DISABLE_AUTOUPDATER", "1"));
        global.shift_remove("autoUpdates");
        global.shift_remove("autoUpdatesProtectedForNative");
    }
    if global.get("bypassPermissionsModeAccepted").is_some_and(|value| value.as_bool() == Some(true)) {
        let already = user.get("skipDangerousModePermissionPrompt").is_some_and(|value| value.as_bool() == Some(true))
            || facts.other_source_skips_dangerous_prompt;
        if !already {
            edit(user, &mut plan, &["skipDangerousModePermissionPrompt"], Some(json!(true)));
        }
        global.shift_remove("bypassPermissionsModeAccepted");
    }
    if global.get("opusProMigrationComplete").and_then(Value::as_bool) != Some(true) {
        global.insert("opusProMigrationComplete".into(), json!(true));
        if facts.first_party && facts.plan.as_deref() == Some("pro") && model_of(user).is_none() && !facts.other_source_model {
            global.insert("opusProMigrationTimestamp".into(), json!(now_ms));
        }
    }
    if facts.first_party && facts.legacy_remap && model_of(user).is_some_and(|model| LEGACY_OPUS.contains(&model)) {
        edit(user, &mut plan, &["model"], Some(json!("opus")));
        global.insert("legacyOpusMigrationTimestamp".into(), json!(now_ms));
    }
    let sonnet_plan = matches!(facts.plan.as_deref(), Some("pro" | "max"))
        || facts.plan.as_deref() == Some("team") && facts.rate_limit_tier.as_deref() == Some("default_claude_max_5x");
    if facts.first_party && sonnet_plan {
        if let Some(model) = model_of(user).filter(|model| SONNET_45.contains(model)) {
            let target = if model.ends_with("[1m]") { "sonnet[1m]" } else { "sonnet" };
            edit(user, &mut plan, &["model"], Some(json!(target)));
            if later_start {
                global.insert("sonnet45To46MigrationTimestamp".into(), json!(now_ms));
            }
        }
    }
    if facts.first_party && facts.first_party_base_url && !facts.oauth_scopes_env && !facts.provider_env_in_settings && facts.signed_in {
        if let Some(model) = model_of(user).filter(|model| FABLE_51.contains(model)) {
            let target = if model.ends_with("[1m]") { "fable[1m]" } else { "fable" };
            if facts.fable_allowed {
                edit(user, &mut plan, &["model"], Some(json!(target)));
                if later_start {
                    global.insert("fable51ToFableAliasMigrationTimestamp".into(), json!(now_ms));
                }
            }
        }
    }
    if let Some(enabled) = global.get("replBridgeEnabled").cloned() {
        if !global.contains_key("remoteControlAtStartup") {
            let on = match enabled {
                Value::Null => false,
                Value::Bool(on) => on,
                Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0 && !number.is_nan()),
                Value::String(text) => !text.is_empty(),
                _ => true,
            };
            global.shift_remove("replBridgeEnabled");
            global.insert("remoteControlAtStartup".into(), json!(on));
        }
    }
    if !global.contains_key("seenNotifications") {
        let mut seen = Map::new();
        match global.get("subscriptionNoticeCount") {
            Some(Value::Number(count)) if count.as_f64().is_some_and(|count| count > 0.0) => {
                seen.insert("subscription-switch".into(), Value::Number(count.clone()));
            }
            Some(Value::Bool(true)) => {
                seen.insert("subscription-switch".into(), json!(1));
            }
            _ => {}
        }
        global.insert("seenNotifications".into(), Value::Object(seen));
    }
    if global.get("hasResetAutoModeOptInForDefaultOffer").and_then(Value::as_bool) != Some(true) && facts.auto_mode_enabled {
        let opted_in = user.get("skipAutoPermissionPrompt").is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)));
        if opted_in && user.get("permissions").and_then(|permissions| permissions.get("defaultMode")).and_then(Value::as_str) != Some("auto") {
            edit(user, &mut plan, &["skipAutoPermissionPrompt"], None);
        }
        global.insert("hasResetAutoModeOptInForDefaultOffer".into(), json!(true));
    }
    plan
}

static RUNNING: AtomicBool = AtomicBool::new(false);

fn env_present(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty())
}

fn provider_env_in_settings(user: &Map<String, Value>) -> bool {
    let names = |doc: &Map<String, Value>| {
        doc.get("env").and_then(Value::as_object).is_some_and(|env| env.keys().any(|key| PROVIDER_ENV.contains(&key.as_str())))
    };
    if names(user) {
        return true;
    }
    if let Some(policy) = crate::managed_settings::resolve() {
        if names(&policy) || policy.contains_key("policyHelper") || policy.contains_key("policyHelpers") {
            return true;
        }
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let project = super::read_object(&cwd.join(".claude").join("settings.json"));
    let local = super::read_object(&super::local_settings_file(&cwd));
    let flag = super::settings_sources().into_iter().find(|(source, _)| source == "flagSettings").and_then(|(_, value)| match value {
        Value::Object(map) => Some(map),
        _ => None,
    });
    names(&project) || names(&local) || flag.as_ref().is_some_and(names)
}

fn other_source_sets(key: &str) -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    let on = |doc: &Map<String, Value>| doc.get(key).and_then(Value::as_bool) == Some(true);
    on(&super::read_object(&super::local_settings_file(&cwd)))
        || crate::managed_settings::resolve().is_some_and(|policy| on(&policy))
        || super::settings_sources().iter().any(|(source, value)| source == "flagSettings" && value.get(key).and_then(Value::as_bool) == Some(true))
}

fn other_source_model() -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    let names = |doc: &Map<String, Value>| doc.get("model").is_some_and(Value::is_string);
    names(&super::read_object(&cwd.join(".claude").join("settings.json")))
        || names(&super::read_object(&super::local_settings_file(&cwd)))
        || crate::managed_settings::resolve().is_some_and(|policy| names(&policy))
}

fn gather(global: &Map<String, Value>, user: &Map<String, Value>) -> Facts {
    let first_party = crate::tips::provider() == "firstParty";
    let model = model_of(user);
    let pro_reset_pending = global.get("opusProMigrationComplete").and_then(Value::as_bool) != Some(true);
    let fable = first_party && model.is_some_and(|model| FABLE_51.contains(&model));
    let needs_plan = first_party && (pro_reset_pending || model.is_some_and(|model| SONNET_45.contains(&model)));
    let subscriber = (needs_plan || fable) && crate::tools::remote_trigger::claude_ai_subscriber();
    let stored = (needs_plan && subscriber).then(crate::oauth::load).flatten();
    let console_key = !env_present("ANTHROPIC_AUTH_TOKEN")
        && crate::runtime_env::var("ANTHROPIC_API_KEY").is_ok_and(|key| key.starts_with("sk-ant-") && key.get(7..10) == Some("api"));
    let auto_mode = global.get("hasResetAutoModeOptInForDefaultOffer").and_then(Value::as_bool) != Some(true)
        && match super::growthbook_feature("tengu_auto_mode_config").as_ref().and_then(|config| config.get("enabled")).and_then(Value::as_str) {
            Some(value @ ("enabled" | "disabled" | "opt-in")) => value == "enabled",
            _ => true,
        };
    let bypass_accepted = global.get("bypassPermissionsModeAccepted").and_then(Value::as_bool) == Some(true);
    Facts {
        first_party,
        first_party_base_url: crate::tips::first_party_base_url(),
        plan: stored.as_ref().and_then(|stored| stored.subscription_type.clone()),
        rate_limit_tier: stored.as_ref().and_then(|stored| stored.rate_limit_tier.clone()),
        legacy_remap: !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP"),
        oauth_scopes_env: crate::runtime_env::var("CLAUDE_CODE_OAUTH_SCOPES").is_ok_and(|scopes| scopes.split_whitespace().next().is_some()),
        provider_env_in_settings: fable && provider_env_in_settings(user),
        signed_in: subscriber || console_key,
        fable_allowed: fable && crate::model::access::allowed("fable"),
        auto_mode_enabled: auto_mode,
        other_source_skips_dangerous_prompt: bypass_accepted && other_source_sets("skipDangerousModePermissionPrompt"),
        other_source_model: needs_plan && pro_reset_pending && model.is_none() && other_source_model(),
    }
}

pub(super) struct Prefetched {
    user: Map<String, Value>,
    facts: Facts,
}

pub(super) fn prefetch() -> Option<Prefetched> {
    if cfg!(test) {
        return None;
    }
    let path = super::global_config_path();
    let cached = super::read_json_cached(&path);
    let empty = Map::new();
    let global = match cached.as_deref() {
        Some(Value::Object(global)) => global,
        Some(_) => return None,
        None if std::fs::symlink_metadata(&path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) => &empty,
        None => return None,
    };
    if global.get("migrationVersion").and_then(Value::as_u64) == Some(MIGRATION_VERSION) || RUNNING.swap(true, Ordering::SeqCst) {
        return None;
    }
    let user = super::read_object(&super::config_dir().join("settings.json"));
    let facts = gather(global, &user);
    RUNNING.store(false, Ordering::SeqCst);
    Some(Prefetched { user, facts })
}

pub(super) fn run() {
    let global = match super::batch_root() {
        Some(Value::Object(global)) => global,
        Some(_) => return,
        None => {
            let path = super::global_config_path();
            match std::fs::read_to_string(&path) {
                Ok(text) => match serde_json::from_str::<Value>(&text) {
                    Ok(Value::Object(global)) => global,
                    _ => return,
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Map::new(),
                Err(_) => return,
            }
        }
    };
    if global.get("migrationVersion").and_then(Value::as_u64) == Some(MIGRATION_VERSION) {
        return;
    }
    // Unit tests drive `plan` directly: a run looks up the sign-in, which
    // reads the login keychain.
    if cfg!(test) || RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let (user, facts) = match super::take_prefetched_migrations() {
        Some(Prefetched { user, facts }) => (user, facts),
        None => {
            let user = super::read_object(&super::config_dir().join("settings.json"));
            let facts = gather(&global, &user);
            (user, facts)
        }
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut after = global.clone();
    let plan = plan(&mut after, &mut user.clone(), &facts, now_ms);
    let persisted = plan.user_edits.is_empty()
        || super::transact_user_settings(|object| {
            for (path, value) in &plan.user_edits {
                if object.get(path[0]) != user.get(path[0]) {
                    anyhow::bail!("{} changed since migration planning", path[0]);
                }
                super::set_path_in(object, path, value.clone());
            }
            Ok(())
        })
        .map_err(|error| crate::skills::debug_log_at("ERROR", &format!("Failed to migrate user settings: {error}")))
        .is_ok();
    if persisted {
        for (name, value) in &plan.set_env {
            crate::runtime_env::set_var(name, value);
        }
        // What the migrations changed in the global config, laid over what
        // is on disk now.
        let changes: Vec<(String, Option<Value>)> = global
            .keys()
            .chain(after.keys().filter(|key| !global.contains_key(*key)))
            .filter(|key| global.get(*key) != after.get(*key))
            .map(|key| (key.clone(), after.get(key).cloned()))
            .collect();
        let _ = super::transact_global(|root| {
            let object = root.as_object_mut().expect("global config is an object");
            for (key, value) in changes {
                match value {
                    Some(value) => object.insert(key, value),
                    None => object.shift_remove(&key),
                };
            }
            object.insert("migrationVersion".into(), json!(MIGRATION_VERSION));
            Ok(())
        });
    } else {
        crate::skills::debug_log_at("ERROR", "Skipping migrationVersion bump: a settings-writing migration failed to persist; the set re-runs next startup.");
    }
    RUNNING.store(false, Ordering::SeqCst);
}

pub(crate) fn model_migrated_since(global: &Value, process_start_ms: i64) -> bool {
    MODEL_STAMPS.iter().any(|key| global.get(*key).and_then(Value::as_f64).is_some_and(|stamp| stamp >= (process_start_ms - 3000) as f64))
}

const ORG_PICK_WAIT_MS: i64 = 1_209_600_000;
const ORG_PICK_END_MS: i64 = 1_797_292_800_000;

enum OrgPick {
    Left,
    Wait,
    Stopped,
    Moved,
}

fn signed_in_plan() -> Option<String> {
    crate::usage_limits::subscriber().then(crate::usage_limits::plan).flatten()
}

fn org_plan(plan: Option<&str>) -> bool {
    matches!(plan, Some("team" | "enterprise"))
}

fn org_move_enabled() -> bool {
    super::growthbook_feature("tengu_amber_thistle").and_then(|value| value.as_bool()).unwrap_or(true)
}

fn saved_fable_pick() -> Option<String> {
    model_of(&super::read_object(&super::config_dir().join("settings.json")))
        .filter(|model| FABLE_51.contains(model))
        .map(str::to_string)
}

fn org_pick_step(fetched: bool) -> OrgPick {
    if saved_fable_pick().is_none() {
        return OrgPick::Left;
    }
    let profile_scope = crate::oauth::load().is_some_and(|stored| stored.scopes.iter().any(|scope| scope == "user:profile"));
    if !crate::managed_settings::remote_load_ok()
        || !crate::managed_settings::remote_verified()
        || !fetched
        || !profile_scope
        || !super::has_growthbook_payload()
    {
        return OrgPick::Wait;
    }
    let Some(saved) = saved_fable_pick() else {
        return OrgPick::Left;
    };
    let plan = signed_in_plan();
    if !org_plan(plan.as_deref()) || !org_move_enabled() {
        return OrgPick::Stopped;
    }
    let target = if saved.ends_with("[1m]") { "fable[1m]" } else { "fable" };
    let resolved = crate::model::access::resolved_id(target);
    let user = super::read_object(&super::config_dir().join("settings.json"));
    let console_key = !env_present("ANTHROPIC_AUTH_TOKEN")
        && crate::runtime_env::var("ANTHROPIC_API_KEY").is_ok_and(|key| key.starts_with("sk-ant-") && key.get(7..10) == Some("api"));
    let signed_in = crate::usage_limits::subscriber() || console_key;
    let policy_model = crate::managed_settings::resolve().is_some_and(|policy| policy.contains_key("model"));
    let saved_id = saved.trim_end_matches("[1m]");
    if crate::tips::provider() != "firstParty"
        || !crate::tips::first_party_base_url()
        || crate::env_registry::process_env("ANTHROPIC_DEFAULT_FABLE_MODEL").is_some()
        || provider_env_in_settings(&user)
        || !signed_in
        || policy_model
        || !crate::model::access::allowed_skipping_entitlements(target)
        || (crate::fable_consent::billed_to_credits(&resolved) && !crate::fable_consent::billed_to_credits(saved_id))
    {
        return OrgPick::Left;
    }
    if !crate::model::access::access_row_entitles(&resolved, plan.as_deref() == Some("team"))
        || crate::model::access::entitlement_refused(target)
        || crate::model::access::served_refused(target)
    {
        return OrgPick::Wait;
    }
    match super::transact_user_settings(|object| {
        object.insert("model".into(), json!(target));
        Ok(())
    }) {
        Ok(()) => OrgPick::Moved,
        Err(_) => OrgPick::Wait,
    }
}

pub(crate) fn move_org_fable_pick(fetched: bool) {
    let global = super::read_global_root();
    let now = chrono::Utc::now().timestamp_millis();
    if global.get("fable51OrgPickMoveDone") == Some(&Value::Bool(true))
        || now >= ORG_PICK_END_MS
        || !org_plan(signed_in_plan().as_deref())
        || !super::growthbook_enabled()
        || super::analytics_disabled()
        || !org_move_enabled()
    {
        return;
    }
    let waiting_since = global.get("fable51OrgPickMoveWaitingSince").and_then(Value::as_f64).map(|since| since as i64);
    let outcome = if waiting_since.is_some_and(|since| now - since > ORG_PICK_WAIT_MS) { OrgPick::Left } else { org_pick_step(fetched) };
    let _ = match outcome {
        OrgPick::Stopped => return,
        OrgPick::Wait if waiting_since.is_some() => return,
        OrgPick::Wait => super::transact_global(|root| {
            if let Some(object) = root.as_object_mut() {
                object.insert("fable51OrgPickMoveWaitingSince".into(), json!(now));
            }
            Ok(())
        }),
        OrgPick::Left | OrgPick::Moved => super::transact_global(|root| {
            if let Some(object) = root.as_object_mut() {
                object.insert("fable51OrgPickMoveDone".into(), json!(true));
                object.shift_remove("fable51OrgPickMoveWaitingSince");
            }
            Ok(())
        }),
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts {
            first_party: true,
            first_party_base_url: true,
            plan: Some("max".into()),
            legacy_remap: true,
            signed_in: true,
            fable_allowed: true,
            auto_mode_enabled: true,
            ..Facts::default()
        }
    }

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn sonnet_45_moves_to_the_alias_and_stamps_a_later_start() {
        let mut global = object(json!({"numStartups": 4, "opusProMigrationComplete": true, "seenNotifications": {}, "hasResetAutoModeOptInForDefaultOffer": true}));
        let mut user = object(json!({"model": "claude-sonnet-4-5-20250929[1m]"}));
        let planned = plan(&mut global, &mut user, &facts(), 1_000);
        assert_eq!(planned.user_edits, vec![(vec!["model"], Some(json!("sonnet[1m]")))]);
        assert_eq!(global.get("sonnet45To46MigrationTimestamp"), Some(&json!(1_000)));
        let mut global = object(json!({"numStartups": 1}));
        let mut user = object(json!({"model": "sonnet-4-5-20250929"}));
        let planned = plan(&mut global, &mut user, &facts(), 1_000);
        assert_eq!(user.get("model"), Some(&json!("sonnet")));
        assert!(planned.user_edits.contains(&(vec!["model"], Some(json!("sonnet")))));
        assert!(!global.contains_key("sonnet45To46MigrationTimestamp"));
        for facts in [Facts { plan: None, ..facts() }, Facts { first_party: false, ..facts() }] {
            let mut global = object(json!({"numStartups": 4}));
            let mut user = object(json!({"model": "claude-sonnet-4-5-20250929"}));
            plan(&mut global, &mut user, &facts, 1_000);
            assert_eq!(user.get("model"), Some(&json!("claude-sonnet-4-5-20250929")));
        }
        let team = Facts { plan: Some("team".into()), rate_limit_tier: Some("default_claude_max_5x".into()), ..facts() };
        let mut user = object(json!({"model": "claude-sonnet-4-5-20250929"}));
        plan(&mut object(json!({})), &mut user, &team, 1);
        assert_eq!(user.get("model"), Some(&json!("sonnet")));
    }

    #[test]
    fn fable_51_moves_to_the_alias_only_on_the_accounts_own_lane() {
        let mut global = object(json!({"numStartups": 2}));
        let mut user = object(json!({"model": "claude-fable-5-1"}));
        plan(&mut global, &mut user, &facts(), 7);
        assert_eq!(user.get("model"), Some(&json!("fable")));
        assert_eq!(global.get("fable51ToFableAliasMigrationTimestamp"), Some(&json!(7)));
        for facts in [
            Facts { provider_env_in_settings: true, ..facts() },
            Facts { oauth_scopes_env: true, ..facts() },
            Facts { first_party_base_url: false, ..facts() },
            Facts { signed_in: false, ..facts() },
            Facts { fable_allowed: false, ..facts() },
        ] {
            let mut global = object(json!({"numStartups": 2}));
            let mut user = object(json!({"model": "claude-fable-5-1[1m]"}));
            plan(&mut global, &mut user, &facts, 7);
            assert_eq!(user.get("model"), Some(&json!("claude-fable-5-1[1m]")), "{facts:?}");
            assert!(!global.contains_key("fable51ToFableAliasMigrationTimestamp"));
        }
        let mut user = object(json!({"model": "claude-fable-5-1[1m]"}));
        plan(&mut object(json!({})), &mut user, &facts(), 7);
        assert_eq!(user.get("model"), Some(&json!("fable[1m]")));
    }

    #[test]
    fn a_fresh_config_records_the_one_time_keys() {
        let mut global = object(json!({"numStartups": 0}));
        let mut user = Map::new();
        let planned = plan(&mut global, &mut user, &Facts { plan: Some("pro".into()), ..facts() }, 42);
        assert!(planned.user_edits.is_empty());
        assert_eq!(
            Value::Object(global),
            json!({"numStartups": 0, "opusProMigrationComplete": true, "opusProMigrationTimestamp": 42, "seenNotifications": {}, "hasResetAutoModeOptInForDefaultOffer": true})
        );
    }

    #[test]
    fn retired_preferences_move_to_their_settings() {
        let mut global = object(json!({
            "autoUpdates": false,
            "bypassPermissionsModeAccepted": true,
            "replBridgeEnabled": true,
            "subscriptionNoticeCount": 3,
            "opusProMigrationComplete": true,
            "hasResetAutoModeOptInForDefaultOffer": true
        }));
        let mut user = object(json!({"model": "claude-opus-4-1"}));
        let planned = plan(&mut global, &mut user, &facts(), 5);
        assert_eq!(Value::Object(user), json!({"model": "opus", "env": {"DISABLE_AUTOUPDATER": "1"}, "skipDangerousModePermissionPrompt": true}));
        assert_eq!(planned.set_env, vec![("DISABLE_AUTOUPDATER", "1")]);
        assert_eq!(
            Value::Object(global),
            json!({"opusProMigrationComplete": true, "hasResetAutoModeOptInForDefaultOffer": true, "legacyOpusMigrationTimestamp": 5, "remoteControlAtStartup": true, "subscriptionNoticeCount": 3, "seenNotifications": {"subscription-switch": 3}})
        );
    }

    #[test]
    fn the_model_notice_counts_only_this_process_stamps() {
        let global = json!({"sonnet45To46MigrationTimestamp": 10_000});
        assert!(model_migrated_since(&global, 12_000));
        assert!(!model_migrated_since(&global, 13_001));
        assert!(!model_migrated_since(&json!({}), 0));
    }
}
