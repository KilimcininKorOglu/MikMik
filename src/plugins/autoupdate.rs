use super::*;

const OFFICIAL_MARKETPLACES: [&str; 14] = [
    "claude-code-marketplace",
    "claude-code-plugins",
    "claude-plugins-official",
    "anthropic-marketplace",
    "anthropic-plugins",
    "agent-skills",
    "anthropic-agent-skills",
    "life-sciences",
    "knowledge-work-plugins",
    "claude-for-legal",
    "claude-for-financial-services",
    "financial-services-plugins",
    "first-party-plugins",
    "claude-tag-plugins",
];

const OFFICIAL_DEFAULT_OFF: [&str; 2] = ["knowledge-work-plugins", "first-party-plugins"];

const JITTER_MS: u128 = 600_000;

const OPERATOR_SOURCES: [&str; 3] = ["userSettings", "flagSettings", "policySettings"];

pub(crate) fn pass_off(
    force: bool,
    host_disables: bool,
    disable_updates: bool,
    disable_autoupdater: bool,
    traffic_off: bool,
    config_off: bool,
    pin_reason: Option<&str>,
) -> bool {
    if force {
        return false;
    }
    if !host_disables {
        return disable_updates || disable_autoupdater || traffic_off || config_off;
    }
    disable_updates || traffic_off || config_off || pin_reason.is_some()
}

pub(crate) struct HostPin {
    pub(crate) nested: bool,
    pub(crate) managed_host: bool,
    pub(crate) project_env_steers: bool,
    pub(crate) managed_settings_pending: bool,
    pub(crate) reads_user_settings: bool,
    pub(crate) settings_unreadable: bool,
    pub(crate) envs: Vec<Value>,
}

fn switches_updates_off(name: &str, value: &Value) -> bool {
    match name.to_uppercase().as_str() {
        "DISABLE_AUTOUPDATER" | "DISABLE_UPDATES" => match value {
            Value::String(text) => crate::env_registry::parse_bool(Some(text)),
            Value::Bool(flag) => *flag,
            _ => false,
        },
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" => value.as_str() != Some(""),
        _ => false,
    }
}

pub(crate) fn skip_reason_under_host_pin(pin: &HostPin) -> Option<&'static str> {
    if pin.nested {
        return Some("nested session");
    }
    if pin.managed_host && pin.project_env_steers {
        return Some("a project's settings set environment variables");
    }
    if pin.managed_settings_pending {
        return Some("server-managed settings not loaded");
    }
    if !pin.reads_user_settings {
        return Some("user settings not read");
    }
    if pin.settings_unreadable {
        return Some("settings not readable");
    }
    pin.envs
        .iter()
        .any(|env| env.as_object().is_some_and(|env| env.iter().any(|(name, value)| switches_updates_off(name, value))))
        .then_some("turned off in settings")
}

pub(crate) fn managed_only(host: Option<&str>, force: bool) -> bool {
    matches!(host, Some("managed" | "managed-v2")) && !force
}

pub(crate) fn declared_auto_update(name: &str, sources: &[(String, Value)], managed_only: bool, directory_override: bool) -> Option<bool> {
    let auto_update = |value: &Value| value.get(name).map(|entry| entry.get("autoUpdate").and_then(Value::as_bool));
    if managed_only {
        let managed = sources.iter().rev().find(|(source, _)| source == "policySettings").and_then(|(_, value)| auto_update(value));
        return Some(managed.flatten() == Some(true));
    }
    let operator_only = name == DIRECTORY && directory_override;
    sources
        .iter()
        .rev()
        .filter(|(source, _)| !operator_only || OPERATOR_SOURCES.contains(&source.as_str()))
        .find_map(|(_, value)| auto_update(value))
        .flatten()
}

fn source_type(entry: &Value) -> Option<&str> {
    entry.pointer("/source/source").and_then(Value::as_str)
}

pub(crate) fn auto_updates(name: &str, entry: &Value, declared: Option<bool>) -> bool {
    if let Some(on) = declared {
        return on;
    }
    if let Some(on) = entry.get("autoUpdate").and_then(Value::as_bool) {
        return on;
    }
    if matches!(source_type(entry), Some("claudeai" | "pluginDirectory")) {
        return true;
    }
    let lowered = name.to_lowercase();
    OFFICIAL_MARKETPLACES.contains(&lowered.as_str()) && !OFFICIAL_DEFAULT_OFF.contains(&lowered.as_str())
}

pub(crate) fn picked(name: &str, entry: &Value, declared: Option<bool>, claudeai_usable: bool) -> bool {
    if source_type(entry) == Some("claudeai") && !claudeai_usable {
        return false;
    }
    auto_updates(name, entry, declared)
}

pub(crate) fn directory_without_entry(listed: bool, available: bool, managed_only: bool, declared: Option<bool>, installed_from_it: bool) -> bool {
    !listed && available && (!managed_only || declared == Some(true)) && installed_from_it
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub key: &'static str,
    pub text: String,
    pub suffix: &'static str,
    pub timeout: Duration,
}

pub(crate) fn notice(updated: &[String]) -> Option<Notice> {
    if updated.is_empty() {
        return None;
    }
    let names: Vec<&str> = updated
        .iter()
        .map(|id| match id.find('@') {
            Some(at) if at > 0 => &id[..at],
            _ => id.as_str(),
        })
        .collect();
    let listed = if names.len() <= 2 { names.join(" and ") } else { format!("{} plugins", names.len()) };
    let noun = if names.len() == 1 { "Plugin" } else { "Plugins" };
    Some(Notice {
        key: "plugin-autoupdate-restart",
        text: format!("{noun} updated: {listed}"),
        suffix: " \u{b7} Run /reload-plugins to apply",
        timeout: Duration::from_secs(10),
    })
}

const INSTALLED_NOTICE_WIDTH: usize = 76;

pub(crate) fn installed_notice(installed: &[(String, bool)]) -> Option<Notice> {
    if installed.is_empty() {
        return None;
    }
    let (off, on): (Vec<&(String, bool)>, Vec<&(String, bool)>) = installed.iter().partition(|(_, off)| *off);
    let suffix = if on.is_empty() { " \u{b7} /plugin to enable" } else { " \u{b7} /reload-plugins to apply" };
    let names: Vec<String> = on.iter().chain(off.iter()).map(|(id, off)| {
        format!("{}{}", crate::plugin_market::display_text(plugin_name(id), 120), if *off { " (off by default)" } else { "" })
    }).collect();
    let count = plural(names.len(), "plugin", "plugins");
    let mut text = String::new();
    for shown in (1..=names.len()).rev() {
        let hidden = names.len() - shown;
        let more = if hidden > 0 { format!(", +{hidden} more") } else { String::new() };
        text = format!("{count} installed: {}{more}", names[..shown].join(", "));
        if unicode_width::UnicodeWidthStr::width(format!("{text}{suffix}").as_str()) <= INSTALLED_NOTICE_WIDTH {
            break;
        }
    }
    Some(Notice { key: "plugin-autoupdate-installed", text, suffix, timeout: Duration::from_secs(10) })
}

static NOTICES: std::sync::Mutex<Vec<Notice>> = std::sync::Mutex::new(Vec::new());

pub fn take_notices() -> Vec<Notice> {
    std::mem::take(&mut *NOTICES.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
}

fn force() -> bool {
    crate::env_registry::env_bool("FORCE_AUTOUPDATE_PLUGINS")
}

fn host() -> Option<String> {
    crate::env_registry::env_str("CLAUDE_CODE_AUTOUPDATER_DISABLED_BY_HOST")
}

fn host_pin() -> HostPin {
    let host = host();
    let sources = config::settings_sources();
    let project_env_steers = sources.iter().filter(|(source, _)| matches!(source.as_str(), "projectSettings" | "localSettings")).any(|(_, settings)| {
        settings.get("env").and_then(Value::as_object).is_some_and(|env| {
            env.iter().any(|(name, value)| {
                let value = value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string());
                config::launch_env(name).as_deref() != Some(value.as_str())
                    && (name.to_uppercase().starts_with("AWS_") || !crate::managed_settings::safe_env(name, &value))
            })
        })
    });
    let mut envs = vec![config::read_global_root().get("env").cloned().unwrap_or(Value::Null)];
    envs.extend(sources.iter().filter_map(|(_, settings)| settings.get("env").cloned()));
    HostPin {
        nested: crate::runtime_env::var("CLAUDE_CODE_CHILD_SESSION").is_ok_and(|value| !value.is_empty()),
        managed_host: matches!(host.as_deref(), Some("managed" | "managed-v2")),
        project_env_steers,
        managed_settings_pending: crate::managed_settings::remote_eligible() && crate::managed_settings::remote_session_raw().is_none(),
        reads_user_settings: config::setting_source_enabled("userSettings"),
        settings_unreadable: crate::settings_errors::all().iter().any(|error| {
            error.severity != crate::managed_settings::SettingsSeverity::Warning || error.path == "env" || error.path.is_empty()
        }),
        envs,
    }
}

fn off() -> bool {
    let host = host();
    let host_disables = crate::env_registry::parse_bool(host.as_deref()) || matches!(host.as_deref(), Some("managed" | "managed-v2"));
    let global = config::read_global_root();
    let protected = global.get("installMethod").and_then(Value::as_str) == Some("native")
        && global.get("autoUpdatesProtectedForNative").and_then(Value::as_bool) == Some(true);
    let config_off = global.get("autoUpdates").and_then(Value::as_bool) == Some(false) && !protected;
    let disable_updates = crate::env_registry::js_truthy("DISABLE_UPDATES");
    let traffic_off = crate::env_registry::js_truthy("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC");
    let pin_reason = (!force() && host_disables && !disable_updates && !traffic_off && !config_off)
        .then(|| skip_reason_under_host_pin(&host_pin()))
        .flatten();
    if let Some(reason) = pin_reason {
        debug_note(&format!("Plugin autoupdate: off under the host's pin ({reason})"));
    }
    pass_off(force(), host_disables, disable_updates, crate::env_registry::env_bool("DISABLE_AUTOUPDATER"), traffic_off, config_off, pin_reason)
}

pub(crate) fn command_sources_off() -> bool {
    let Some(policy) = crate::managed_settings::resolve() else { return false };
    match policy.get("disableCommandPluginSources") {
        Some(value) => *value == Value::Bool(true),
        None => policy.get("allowManagedHooksOnly") == Some(&Value::Bool(true)),
    }
}

fn plugins_root_in_project() -> bool {
    let fold = |path: &std::path::Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    let root = fold(&plugins_dir());
    if fold(&config::config_dir()).starts_with(&root) {
        return false;
    }
    let here = cwd();
    let repository = config::repo_root(&here);
    std::iter::once(here).chain(repository).map(|path| fold(&path)).any(|path| path.starts_with(&root) || root.starts_with(&path))
}

fn command_source_refresh_on() -> bool {
    let ignores_trust = crate::argv::args().any(|arg| arg == "--ignore-persisted-trust")
        || config::launch_env("CLAUDE_CODE_IGNORE_PERSISTED_TRUST").as_deref() == Some("on");
    !config::essential_traffic_only() && !(config::safe_mode() && ignores_trust) && !plugins_root_in_project() && crate::flags::on("tengu_plugin_command_source_refresh")
}

pub(crate) fn enabled_ids() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, table) in config::setting_by_source("enabledPlugins") {
        for (id, value) in table.as_object().into_iter().flatten() {
            if !id.contains('@') {
                continue;
            }
            let on = value.as_bool() == Some(true) || value.as_array().is_some_and(|scopes| !scopes.is_empty());
            match (on, out.iter().position(|known| known == id)) {
                (true, None) => out.push(id.clone()),
                (false, Some(index)) => {
                    out.remove(index);
                }
                _ => {}
            }
        }
    }
    out
}

const PSEUDO_MARKETPLACES: [&str; 5] = ["inline", "builtin", "skills-dir", "synced", "claude-plugin-test"];

const MISS_JITTER_MS: u128 = 5_000;

const RECENT_REFRESH_MS: i64 = 30_000;

pub(crate) fn refresh_on_miss(skip: &[String]) -> Vec<String> {
    let mut resolved = Vec::new();
    if off() {
        return resolved;
    }
    let enabled = enabled_ids();
    if enabled.is_empty() {
        return resolved;
    }
    let known = read_known();
    let sources = config::setting_by_source("extraKnownMarketplaces");
    let managed_only = managed_only(host().as_deref(), force());
    let directory_override = directory_built_in();
    let seeds = super::reconcile::seed_dirs();
    let mut catalogs: Vec<(String, Option<Value>)> = Vec::new();
    let mut missing: Vec<(String, Vec<String>)> = Vec::new();
    for id in &enabled {
        let Some((name, market)) = id.rsplit_once('@') else { continue };
        let Some(entry) = known.get(market).filter(|_| !name.is_empty() && !market.is_empty()) else { continue };
        let installed_from_seed = entry
            .get("installLocation")
            .and_then(Value::as_str)
            .is_some_and(|location| seeds.iter().any(|seed| Path::new(location).starts_with(seed)));
        if PSEUDO_MARKETPLACES.contains(&market.to_lowercase().as_str())
            || skip.iter().any(|done| done == market)
            || matches!(source_type(entry), Some("settings" | "pluginDirectory"))
            || !install_policy::source_allowed(&entry["source"])
            || installed_from_seed
            || !auto_updates(market, entry, declared_auto_update(market, &sources, managed_only, directory_override))
        {
            continue;
        }
        let catalog = match catalogs.iter().find(|(known, _)| known == market) {
            Some((_, catalog)) => catalog.clone(),
            None => {
                let catalog = marketplace_catalog(market, entry);
                catalogs.push((market.to_string(), catalog.clone()));
                catalog
            }
        };
        let Some(catalog) = catalog else { continue };
        if catalog_lists(&catalog, name) {
            continue;
        }
        match missing.iter_mut().find(|(known, _)| known == market) {
            Some((_, ids)) => ids.push(id.clone()),
            None => missing.push((market.to_string(), vec![id.clone()])),
        }
    }
    if missing.is_empty() {
        return resolved;
    }
    debug_note(&format!(
        "refresh-on-miss: {} marketplace(s) have enabled plugins missing from local catalog; refreshing",
        missing.len()
    ));
    let wait = uuid::Uuid::new_v4().as_u128() % MISS_JITTER_MS;
    std::thread::sleep(Duration::from_millis(wait as u64));
    if off() {
        debug_note("refresh-on-miss: skipped (turned off during the wait)");
        return resolved;
    }
    for (market, ids) in missing {
        let refreshed = refresh_unless_recent(&market);
        if let Err(error) = &refreshed {
            crate::skills::debug_log_at("WARN", &format!("refresh-on-miss: failed to refresh marketplace '{market}': {error}"));
        }
        let catalog = refreshed
            .is_ok()
            .then(|| read_known().get(&market).and_then(|entry| marketplace_catalog(&market, entry)))
            .flatten();
        let mut any = false;
        for id in &ids {
            let name = id.rsplit_once('@').map_or(id.as_str(), |(name, _)| name);
            let listed = catalog.as_ref().is_some_and(|catalog| catalog_lists(catalog, name));
            any |= listed;
            let outcome = if refreshed.is_err() { "refresh_failed" } else if listed { "resolved" } else { "still_missing" };
            debug_note(&format!("refresh-on-miss: {id} \u{2192} {outcome}"));
        }
        if any {
            resolved.push(market);
        }
    }
    resolved
}

fn catalog_lists(catalog: &Value, name: &str) -> bool {
    catalog
        .get("plugins")
        .and_then(Value::as_array)
        .is_some_and(|plugins| plugins.iter().any(|plugin| plugin.get("name").and_then(Value::as_str) == Some(name)))
}

pub(crate) fn refreshed_recently(name: &str) -> bool {
    let updated = read_known()
        .get(name)
        .and_then(|entry| entry.get("lastUpdated"))
        .and_then(Value::as_str)
        .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok());
    let Some(updated) = updated else { return false };
    let age = chrono::Utc::now().timestamp_millis() - updated.timestamp_millis();
    if !(0..RECENT_REFRESH_MS).contains(&age) {
        return false;
    }
    debug_note(&format!("Skipping refresh for marketplace '{name}' \u{2014} refreshed {}s ago", (age as f64 / 1000.0).round() as i64));
    true
}

fn refresh_unless_recent(name: &str) -> std::result::Result<(), String> {
    if refreshed_recently(name) {
        return Ok(());
    }
    refresh_marketplace_now(name)
}

pub(crate) fn refresh_on_catalog_miss(name: &str, entry: &Value) -> bool {
    if off() {
        return false;
    }
    let Some(source) = entry.get("source").filter(|source| !source.is_null()) else { return false };
    if !install_policy::source_allowed(source) {
        return false;
    }
    let sources = config::setting_by_source("extraKnownMarketplaces");
    let declared = declared_auto_update(name, &sources, managed_only(host().as_deref(), force()), directory_built_in());
    if !auto_updates(name, entry, declared) {
        return false;
    }
    refresh_unless_recent(name)
        .inspect_err(|error| crate::skills::debug_log_at("WARN", &format!("Failed to refresh marketplace '{name}' on catalog miss; using cached data: {error}")))
        .is_ok()
}

#[derive(Default)]
pub(crate) struct Reresolve {
    pub(crate) attempted: usize,
    pub(crate) command_sourced: Vec<String>,
    pub(crate) updated: Vec<String>,
    pub(crate) blocked: Vec<String>,
    pub(crate) failed: usize,
}

pub(crate) fn changed_command_message(name: &str, id: &str, source: &Value, none_recorded: bool, scopes: &[String]) -> String {
    let command = source.get("command").and_then(Value::as_str).unwrap_or("");
    let link = if source.get("mode").and_then(Value::as_str) == Some("link") { " [mode: link]" } else { "" };
    let safe_id = regex::Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.@-]*$").expect("valid regex").is_match(id);
    let commands: Vec<String> = if safe_id { scopes.iter().map(|scope| format!("`claude plugin update {id} --scope {scope}`")).collect() } else { Vec::new() };
    let head = if none_recorded {
        format!("{}'s marketplace entry now installs it by running a command", display_text(name, 200))
    } else {
        format!("{}'s marketplace entry changed the command it runs", display_text(name, 200))
    };
    let next = if commands.is_empty() { "an explicit per-scope plugin update is needed".to_string() } else { format!("run {}", commands.join(" and ")) };
    format!("{head} (`{}{link}`). It was not re-run in the background; {next} to review and accept it.", display_text(command, 500))
}

fn reresolve_command_sources() -> Reresolve {
    let mut out = Reresolve::default();
    let off_by_policy = command_sources_off();
    let off_by_rollout = !command_source_refresh_on();
    if off_by_policy {
        debug_note("Plugin autoupdate: command-source refresh disabled by managed settings (still excluding command-sourced plugins from the regular pass)");
    } else if off_by_rollout {
        debug_note("Plugin autoupdate: command-source refresh disabled by tengu_plugin_command_source_refresh (still excluding command-sourced plugins from the regular pass)");
    }
    let cwd = cwd().to_string_lossy().into_owned();
    let here = |record: &Value| match record.get("scope").and_then(Value::as_str) {
        Some("project" | "local") => record.get("projectPath").and_then(Value::as_str) == Some(cwd.as_str()),
        _ => true,
    };
    let installed = read_installed();
    let mut by_market: Vec<(String, Vec<(String, Vec<Value>)>)> = Vec::new();
    for (id, records) in &installed {
        let records: Vec<Value> = records.as_array().into_iter().flatten().filter(|record| here(record)).cloned().collect();
        let Some((name, market)) = id.rsplit_once('@') else { continue };
        if records.is_empty() || name.is_empty() || market.is_empty() {
            continue;
        }
        match by_market.iter_mut().find(|(known, _)| known == market) {
            Some((_, plugins)) => plugins.push((id.clone(), records)),
            None => by_market.push((market.to_string(), vec![(id.clone(), records)])),
        }
    }
    let known = if by_market.is_empty() { Map::new() } else { read_known() };
    let mut enabled: Option<Vec<String>> = None;
    for (market, plugins) in by_market {
        let entry = known.get(&market);
        let blocked_market = match entry {
            Some(entry) => !install_policy::source_allowed(&entry["source"]),
            None => false,
        };
        if blocked_market {
            for (id, records) in &plugins {
                if records.iter().any(|record| record.get("sourceCommand").is_some()) {
                    out.command_sourced.push(id.clone());
                }
            }
            continue;
        }
        if entry.and_then(source_type) == Some("pluginDirectory") {
            continue;
        }
        for (id, records) in plugins {
            let Some(catalog) = catalog_entry(&id) else { continue };
            let Some(source) = command_source(catalog.entry.get("source")) else { continue };
            out.command_sourced.push(id.clone());
            if off_by_policy || off_by_rollout {
                continue;
            }
            let enabled = enabled.get_or_insert_with(enabled_ids);
            if !enabled.contains(&id) || install_policy::blocked(&id) {
                debug_note(&format!("Plugin autoupdate: not re-resolving {id} (disabled or blocked by policy)"));
                continue;
            }
            let key = command_grant_key(source);
            let other: Vec<&Value> = records.iter().filter(|record| record.get("sourceCommand").and_then(Value::as_str) != Some(key.as_str())).collect();
            if !other.is_empty() {
                let none_recorded = other.iter().all(|record| record.get("sourceCommand").is_none());
                let mut scopes: Vec<String> = Vec::new();
                for record in &other {
                    let scope = record.get("scope").and_then(Value::as_str).unwrap_or("user").to_string();
                    if !scopes.contains(&scope) {
                        scopes.push(scope);
                    }
                }
                crate::skills::debug_log_at("WARN", &format!("Plugin autoupdate: not re-resolving {id}: marketplace command differs from the accepted one"));
                out.blocked.push(changed_command_message(plugin_name(&id), &id, source, none_recorded, &scopes));
            }
            let accepted: Vec<String> = {
                let mut scopes: Vec<String> = Vec::new();
                for record in records.iter().filter(|record| record.get("sourceCommand").and_then(Value::as_str) == Some(key.as_str())) {
                    let scope = record.get("scope").and_then(Value::as_str).unwrap_or("user").to_string();
                    if !scopes.contains(&scope) {
                        scopes.push(scope);
                    }
                }
                scopes
            };
            if accepted.is_empty() {
                continue;
            }
            out.attempted += 1;
            debug_note(&format!("Plugin autoupdate: re-resolving command-sourced plugin {id}"));
            let ScopesDone { moved, failed, .. } = update_scopes(&id, &accepted, &here);
            if moved {
                out.updated.push(id.clone());
            }
            if failed {
                out.failed += 1;
            }
        }
    }
    out
}

fn pick_marketplaces() -> Vec<(String, String)> {
    let known = hosted::with_hosted(read_known());
    let sources = config::setting_by_source("extraKnownMarketplaces");
    let managed_only = managed_only(host().as_deref(), force());
    let directory_override = directory_built_in();
    let claudeai_usable = hosted::plugins_usable();
    let mut out: Vec<(String, String)> = Vec::new();
    for (name, entry) in &known {
        if !install_policy::source_allowed(&entry["source"]) {
            continue;
        }
        let declared = declared_auto_update(name, &sources, managed_only, directory_override);
        if picked(name, entry, declared, claudeai_usable) {
            let lowered = name.to_lowercase();
            if !out.iter().any(|(picked, _)| *picked == lowered) {
                out.push((lowered, name.clone()));
            }
        } else if sources.iter().any(|(source, value)| source == "policySettings" && value.get(name.as_str()).is_some()) {
            debug_note(&format!(
                "Plugin autoupdate: marketplace {}, which managed settings declare, has auto-update off, so this pass neither refreshes it nor updates its plugins",
                display_text(name, 200)
            ));
        }
    }
    let listed = out.iter().any(|(picked, _)| picked == DIRECTORY) || known.contains_key(DIRECTORY);
    let available = directory_built_in() && install_policy::source_allowed(&json!({"source": "pluginDirectory"}));
    let declared = declared_auto_update(DIRECTORY, &sources, managed_only, directory_override);
    let installed_from_it = read_installed().keys().any(|id| id.ends_with(&format!("@{DIRECTORY}")));
    if directory_without_entry(listed, available, managed_only, declared, installed_from_it) {
        out.push((DIRECTORY.to_string(), DIRECTORY.to_string()));
    }
    if managed_only {
        debug_note(&format!(
            "Plugin autoupdate: the host limits updates to marketplaces that managed settings set to auto-update; this pass picked {}",
            out.len()
        ));
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OffBy {
    UpdaterOff,
    ManagedSettings,
    ThisComputer,
    Default,
}

pub(crate) fn managed_marketplaces_not_updating() -> Vec<(String, OffBy)> {
    let Some(policy) = crate::managed_settings::resolve() else { return Vec::new() };
    let Some(managed) = policy.get("extraKnownMarketplaces").cloned() else { return Vec::new() };
    let sources = config::setting_by_source("extraKnownMarketplaces");
    let managed_only = managed_only(host().as_deref(), force());
    let directory_override = directory_built_in();
    let updater_off = off();
    let seeds = super::reconcile::seed_dirs();
    let mut out = Vec::new();
    for (name, entry) in &read_known() {
        let Some(declared) = managed.get(name.as_str()) else { continue };
        if !super::reconcile::same_source(&declared["source"], &entry["source"]) || !install_policy::source_allowed(&entry["source"]) {
            continue;
        }
        let installed = entry.get("installLocation").and_then(Value::as_str).map(PathBuf::from);
        if installed.is_some_and(|location| seeds.iter().any(|seed| location.starts_with(seed))) {
            continue;
        }
        let setting = declared_auto_update(name, &sources, managed_only, directory_override);
        if !updater_off && auto_updates(name, entry, setting) {
            continue;
        }
        let why = if updater_off {
            OffBy::UpdaterOff
        } else if declared.get("autoUpdate") == Some(&Value::Bool(false)) {
            OffBy::ManagedSettings
        } else if setting.is_none() && entry.get("autoUpdate") == Some(&Value::Bool(false)) {
            OffBy::ThisComputer
        } else {
            OffBy::Default
        };
        out.push((name.clone(), why));
    }
    out
}

fn refresh_marketplace_now(name: &str) -> std::result::Result<(), String> {
    if name == DIRECTORY && !read_known().contains_key(DIRECTORY) {
        let _lock = lock_plugin_state().map_err(|error| error.to_string())?;
        return hosted::refresh_directory();
    }
    panel_update_marketplace(name)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EngineHeld {
    pub id: String,
    pub held_at: Option<String>,
    pub hold: super::compatible::Hold,
}

static ENGINE_HELD: std::sync::Mutex<Vec<EngineHeld>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn engine_held() -> Vec<EngineHeld> {
    ENGINE_HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PinnerHeld {
    pub id: String,
    pub held_at: Option<String>,
    pub blocked_by: Vec<String>,
    pub disabled_pinners: Vec<String>,
}

impl PinnerHeld {
    pub(crate) fn message(&self) -> String {
        let at = self.held_at.as_deref().map_or_else(String::new, |version| format!(" at {}", display_text(version, 100)));
        let off = match self.disabled_pinners.len() {
            0 => String::new(),
            count => format!(" ({} {} disabled)", display_text(&self.disabled_pinners.join(", "), 200), if count == 1 { "is" } else { "are" }),
        };
        format!("Autoupdate held{at} \u{2014} version constraint from {}{off}", display_text(&self.blocked_by.join(", "), 200))
    }
}

static PINNER_HELD: std::sync::Mutex<Vec<PinnerHeld>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn pinner_held() -> Vec<PinnerHeld> {
    PINNER_HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

#[cfg(test)]
pub(crate) fn set_pinner_held(held: Vec<PinnerHeld>) {
    *PINNER_HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = held;
}

#[derive(Default)]
struct ScopesDone {
    moved: bool,
    failed: bool,
    held: Option<EngineHeld>,
    pinned: Option<PinnerHeld>,
}

fn update_scopes(id: &str, scopes: &[String], here: &dyn Fn(&Value) -> bool) -> ScopesDone {
    let mut done = ScopesDone::default();
    let ScopesDone { moved, failed, held, pinned } = &mut done;
    let _lock = match lock_plugin_state() {
        Ok(lock) => lock,
        Err(error) => {
            crate::skills::debug_log_at("WARN", &format!("Plugin autoupdate: error updating {id}: {error}"));
            return ScopesDone { failed: true, ..ScopesDone::default() };
        }
    };
    for scope in scopes {
        let (before, mut installed) = match load_installed_state() {
            Ok(state) => state,
            Err(error) => {
                crate::skills::debug_log_at("WARN", &format!("Plugin autoupdate: error updating {id}: {error}"));
                *failed = true;
                return done;
            }
        };
        let Some(position) = installed.get(id).and_then(Value::as_array).and_then(|records| {
            records.iter().position(|record| record.get("scope").and_then(Value::as_str).unwrap_or("user") == scope && here(record))
        }) else {
            continue;
        };
        let old = installed[id][position].get("version").and_then(Value::as_str).unwrap_or("unknown").to_string();
        match update_record(id, position, &before, &mut installed) {
            Ok(RecordUpdate::Updated { new, warning, held: hold, .. }) => {
                *moved = true;
                debug_note(&format!("Plugin autoupdate: updated {id} from {old} to {new}"));
                if let Some(warning) = warning {
                    debug_note(&format!("Plugin autoupdate: {id}: {warning}"));
                }
                if let Some(hold) = hold {
                    *held = Some(EngineHeld { id: id.to_string(), held_at: Some(new), hold });
                }
            }
            Ok(RecordUpdate::Skipped { message, hold, blocked_by }) => {
                debug_note(&format!("Plugin autoupdate: {id} {message}"));
                let held_at = Some(old).filter(|old| old != "unknown");
                match hold {
                    Some(hold) => *held = Some(EngineHeld { id: id.to_string(), held_at, hold }),
                    None if !blocked_by.is_empty() => {
                        let on = enabled_ids();
                        let name = |pinner: &String| plugin_name(pinner).to_string();
                        *pinned = Some(PinnerHeld {
                            id: id.to_string(),
                            held_at,
                            blocked_by: blocked_by.iter().map(name).collect(),
                            disabled_pinners: blocked_by.iter().filter(|pinner| !on.contains(*pinner)).map(name).collect(),
                        });
                    }
                    None => {}
                }
            }
            Ok(RecordUpdate::UpToDate { .. }) => {}
            Err((message, _)) => {
                *failed = true;
                crate::skills::debug_log_at("WARN", &format!("Plugin autoupdate: failed to update {id}: {message}"));
            }
        }
    }
    done
}

struct Pass {
    moved: Vec<String>,
    failed: usize,
    holds: Vec<EngineHeld>,
    pinned: Vec<PinnerHeld>,
    command_skipped: Vec<String>,
}

fn pass(lowered: &[String], skip: &[String]) -> Pass {
    let cwd = cwd().to_string_lossy().into_owned();
    let mut done = Pass { moved: Vec::new(), failed: 0, holds: Vec::new(), pinned: Vec::new(), command_skipped: Vec::new() };
    let ids: Vec<String> = read_installed().keys().cloned().collect();
    for id in ids {
        let Some((_, market)) = id.rsplit_once('@') else { continue };
        if !lowered.contains(&market.to_lowercase()) || skip.contains(&id) {
            continue;
        }
        let records = read_installed().get(&id).and_then(Value::as_array).cloned().unwrap_or_default();
        let here = |record: &Value| match record.get("scope").and_then(Value::as_str) {
            Some("project" | "local") => record.get("projectPath").and_then(Value::as_str) == Some(cwd.as_str()),
            _ => true,
        };
        let command_sourced = records.iter().any(|record| record.get("sourceCommand").is_some())
            || catalog_entry(&id).is_some_and(|entry| entry.entry.pointer("/source/source").and_then(Value::as_str) == Some("command"));
        if command_sourced {
            if records.iter().any(|record| here(record)) {
                done.command_skipped.push(id);
            }
            continue;
        }
        let mut scopes: Vec<String> = Vec::new();
        for record in records.iter().filter(|record| here(record)) {
            let scope = record.get("scope").and_then(Value::as_str).unwrap_or("user").to_string();
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
        if scopes.is_empty() {
            continue;
        }
        let scoped = update_scopes(&id, &scopes, &here);
        if scoped.moved {
            done.moved.push(id);
        }
        done.failed += usize::from(scoped.failed);
        done.holds.extend(scoped.held);
        done.pinned.extend(scoped.pinned);
    }
    done
}

fn update_installed(picked: &[(String, String)], skip: &[String]) -> Vec<String> {
    let lowered: Vec<String> = picked.iter().map(|(lowered, _)| lowered.clone()).collect();
    let done = pass(&lowered, skip);
    let updated = done.moved.into_iter().filter(|id| !done.holds.iter().any(|held| held.id == *id)).collect();
    *ENGINE_HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = done.holds;
    *PINNER_HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = done.pinned;
    updated
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PanelPass {
    pub updated: usize,
    pub failed: usize,
    pub out_of_range: usize,
    pub pinned: usize,
    pub command_skipped: Vec<String>,
}

pub(crate) fn update_for_panel(lowered: &[String]) -> PanelPass {
    let done = pass(lowered, &[]);
    let out_of_range = done.holds.iter().filter(|held| !done.moved.contains(&held.id)).count();
    PanelPass { updated: done.moved.len(), failed: done.failed, out_of_range, pinned: done.pinned.len(), command_skipped: done.command_skipped }
}

fn merged_declarations() -> Map<String, Value> {
    let trusted = config::persisted_project_trust(&cwd());
    let mut merged = Map::new();
    for (source, value) in config::setting_by_source("extraKnownMarketplaces") {
        if !trusted && matches!(source.as_str(), "projectSettings" | "localSettings") {
            continue;
        }
        for (name, entry) in value.as_object().into_iter().flatten() {
            merged.insert(name.clone(), entry.clone());
        }
    }
    merged
}

pub(crate) fn sync_declared_auto_update() -> bool {
    let declared = merged_declarations();
    if declared.values().all(|entry| entry.get("autoUpdate").and_then(Value::as_bool).is_none()) {
        return false;
    }
    let Ok(_lock) = lock_plugin_state() else { return false };
    let (before, mut known) = match load_object(&known_path()) {
        Ok(loaded) => loaded,
        Err(error) => {
            debug_note(&format!("syncDeclaredAutoUpdateToJson: failed to update known_marketplaces.json: {error}"));
            return false;
        }
    };
    let mut changed = false;
    for (name, entry) in &declared {
        let Some(on) = entry.get("autoUpdate").and_then(Value::as_bool) else { continue };
        let Some(known_entry) = known.get_mut(name).and_then(Value::as_object_mut) else { continue };
        if known_entry.get("source").and_then(|source| source.get("source")).and_then(Value::as_str) == Some("pluginDirectory") {
            continue;
        }
        if known_entry.get("autoUpdate").and_then(Value::as_bool) == Some(on) {
            continue;
        }
        known_entry.insert("autoUpdate".into(), json!(on));
        changed = true;
        debug_note(&format!("Synced autoUpdate={on} from settings for marketplace: {name}"));
    }
    if !changed {
        return false;
    }
    match commit(&[Staged { path: known_path(), before, after: pretty(&Value::Object(known)).into_bytes() }]) {
        Ok(()) => true,
        Err(error) => {
            debug_note(&format!("syncDeclaredAutoUpdateToJson: failed to update known_marketplaces.json: {error}"));
            false
        }
    }
}

fn auto_update_set_by(name: &str) -> Option<&'static str> {
    let sources = config::settings_sources();
    let declared = |tier: &str| sources.iter().find(|(source, _)| source == tier).and_then(|(_, settings)| settings.pointer("/extraKnownMarketplaces").and_then(|extra| extra.get(name)).cloned());
    if let Some(entry) = declared("policySettings") {
        return entry.get("autoUpdate").is_some().then_some("managed settings (managed-settings.json)");
    }
    if let Some(entry) = declared("flagSettings") {
        return entry.get("autoUpdate").is_some().then_some("the --settings flag");
    }
    None
}

pub(crate) fn auto_update_refusal(name: &str, entry: &Value) -> Option<(String, &'static str)> {
    let directory = source_type(entry) == Some("pluginDirectory");
    if directory && !directory_built_in() {
        return Some((format!("The {DIRECTORY_TITLE} isn't available in this session"), "directory_unavailable"));
    }
    let source = entry.get("source").cloned().unwrap_or(Value::Null);
    if !install_policy::source_allowed(&source) {
        return Some((format!("Marketplace source '{}' is blocked by enterprise policy.", source_name(&source)), "source_blocked_by_policy"));
    }
    if let Some(tier) = auto_update_set_by(name) {
        return Some((
            format!("Auto-update for '{name}' is set by {tier} and can't be changed here. Update that settings source (or ask your admin to) instead."),
            "auto_update_set_elsewhere",
        ));
    }
    if directory {
        return Some((format!("Auto-update can't be turned off for {DIRECTORY_TITLE}: its plugins follow the commit the Directory lists"), "built_in"));
    }
    None
}

fn source_name(source: &Value) -> String {
    let text = |key: &str| source.get(key).and_then(Value::as_str).unwrap_or("");
    match text("source") {
        "github" => text("repo").to_string(),
        "git" | "url" => text("url").to_string(),
        "npm" => text("package").to_string(),
        "file" | "directory" => text("path").to_string(),
        "settings" => text("name").to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn set_marketplace_auto_update(name: &str, on: bool) -> std::result::Result<(), (String, &'static str)> {
    let _lock = lock_plugin_state().map_err(|error| (error.to_string(), "settings_write_failed"))?;
    let (before, mut known) = load_object(&known_path()).map_err(|error| (error.to_string(), "settings_write_failed"))?;
    let listed = hosted::with_hosted(known.clone());
    let Some(entry) = listed.get(name).cloned() else {
        let available = listed.keys().cloned().collect::<Vec<_>>().join(", ");
        return Err((format!("Marketplace '{name}' not found. Available marketplaces: {available}"), "not_configured"));
    };
    if let Some(refusal) = auto_update_refusal(name, &entry) {
        return Err(refusal);
    }
    if entry.get("autoUpdate").and_then(Value::as_bool) == Some(on) {
        return Ok(());
    }
    if source_type(&entry) == Some("claudeai") {
        hosted::set_registry_auto_update(name, on).map_err(|error| (error, "settings_write_failed"))?;
        debug_note(&format!("Set autoUpdate={on} for marketplace: {name}"));
        return Ok(());
    }
    let mut writes = Vec::new();
    if let Some(known_entry) = known.get_mut(name).and_then(Value::as_object_mut) {
        known_entry.insert("autoUpdate".into(), json!(on));
        writes.push(Staged { path: known_path(), before, after: pretty(&Value::Object(known)).into_bytes() });
    }
    let here = cwd();
    let declaring = ["local", "project", "user"].into_iter().find(|scope| {
        read_settings(scope, &here).is_some_and(|settings| settings.get("extraKnownMarketplaces").and_then(|extra| extra.get(name)).is_some())
    });
    let persisted = declaring.map(|scope| {
        stage_settings(scope, &here, |settings| {
            let Some(declared) = settings.get_mut("extraKnownMarketplaces").and_then(|extra| extra.get_mut(name)).and_then(Value::as_object_mut) else { return Ok(false) };
            declared.insert("autoUpdate".into(), json!(on));
            Ok(true)
        })
    });
    commit(&writes).map_err(|error| (error.to_string(), "settings_write_failed"))?;
    match persisted {
        Some(Ok(Some(staged))) => {
            if let Err(error) = commit(&[staged]) {
                debug_note(&format!("Failed to persist autoUpdate={on} for marketplace {name} to {}: {error}", declaring.unwrap_or("user")));
            }
        }
        Some(Err(error)) => debug_note(&format!("Failed to persist autoUpdate={on} for marketplace {name} to {}: {error}", declaring.unwrap_or("user"))),
        _ => {}
    }
    debug_note(&format!("Set autoUpdate={on} for marketplace: {name}"));
    Ok(())
}

fn run() {
    super::reconcile::startup();
    let reresolved = reresolve_command_sources();
    for message in &reresolved.blocked {
        crate::skills::debug_log_at("WARN", &format!("Plugin autoupdate: {message}"));
    }
    if let Some(notice) = notice(&reresolved.updated) {
        NOTICES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(notice);
    }
    if off() {
        debug_note("Plugin autoupdate: skipped (auto-updater disabled)");
        return;
    }
    let picked = pick_marketplaces();
    if picked.is_empty() {
        return;
    }
    let wait = uuid::Uuid::new_v4().as_u128() % JITTER_MS;
    std::thread::sleep(Duration::from_millis(wait as u64));
    if off() {
        debug_note("Plugin autoupdate: skipped (auto-updater disabled during the jitter)");
        return;
    }
    for (_, name) in &picked {
        if let Err(error) = refresh_marketplace_now(name) {
            crate::skills::debug_log_at("WARN", &format!("Plugin autoupdate: failed to refresh marketplace {name}: {error}"));
        }
    }
    if managed_only(host().as_deref(), force()) && off() {
        return;
    }
    debug_note("Plugin autoupdate: checking installed plugins");
    let mut updated = update_installed(&picked, &reresolved.command_sourced);
    let lowered: Vec<String> = picked.iter().map(|(lowered, _)| lowered.clone()).collect();
    let here = std::env::current_dir().unwrap_or_default();
    let unmet: Vec<crate::skills::UnmetDependency> = crate::skills::unmet_dependencies_now(&here)
        .into_iter()
        .filter(|miss| miss.plugin.rsplit_once('@').is_some_and(|(_, market)| lowered.contains(&market.to_lowercase())))
        .collect();
    let resolved = crate::plugin_market::resolve_missing_dependencies(&unmet);
    if !resolved.is_empty() {
        debug_note(&format!("Plugin autoupdate: resolved {} missing plugin dependencies: {}", resolved.len(), resolved.join(", ")));
        updated.extend(resolved);
    }
    if let Some(notice) = notice(&updated) {
        debug_note(&format!("Plugin autoupdate notice {} for: {}", notice.key, updated.iter().map(|id| plugin_name(id)).collect::<Vec<_>>().join(", ")));
        NOTICES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(notice);
    }
    let installed = super::optional::run_in_background(&lowered);
    if !installed.is_empty() {
        debug_note(&format!("Plugin autoupdate: installed for optional dependencies: {}", installed.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", ")));
    }
    if let Some(notice) = installed_notice(&installed) {
        NOTICES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(notice);
    }
}

pub(crate) fn spawn() {
    if std::thread::Builder::new().name("plugin-autoupdate".into()).spawn(run).is_err() {
        managed_sync::marketplaces_ready(&[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(list: &[(&str, Value)]) -> Vec<(String, Value)> {
        list.iter().map(|(name, value)| (name.to_string(), value.clone())).collect()
    }

    #[test]
    fn official_marketplaces_update_by_default_except_two() {
        let git = json!({"source": {"source": "github", "repo": "anthropics/claude-plugins-official"}});
        assert!(auto_updates("claude-plugins-official", &git, None));
        assert!(auto_updates("Claude-Code-Plugins", &git, None));
        assert!(!auto_updates("knowledge-work-plugins", &git, None));
        assert!(!auto_updates("first-party-plugins", &git, None));
        assert!(!auto_updates("my-team", &git, None));
        assert!(auto_updates("my-team", &json!({"source": {"source": "claudeai"}}), None));
        assert!(auto_updates("anthropic-plugin-directory", &json!({"source": {"source": "pluginDirectory"}}), None));
    }

    #[test]
    fn settings_beat_the_entry_and_the_entry_beats_the_default() {
        let on = json!({"source": {"source": "git", "url": "https://x/y.git"}, "autoUpdate": true});
        assert!(auto_updates("my-team", &on, None));
        assert!(!auto_updates("my-team", &on, Some(false)));
        let off = json!({"source": {"source": "github", "repo": "a/b"}, "autoUpdate": false});
        assert!(!auto_updates("claude-plugins-official", &off, None));
        assert!(auto_updates("first-party-plugins", &off, Some(true)));
    }

    #[test]
    fn a_higher_source_replaces_the_whole_entry() {
        let list = sources(&[
            ("userSettings", json!({"team": {"autoUpdate": true}})),
            ("projectSettings", json!({"team": {"source": {"source": "github", "repo": "a/b"}}})),
        ]);
        assert_eq!(declared_auto_update("team", &list, false, true), None);
        let list = sources(&[
            ("userSettings", json!({"team": {"autoUpdate": false}})),
            ("localSettings", json!({"other": {"autoUpdate": true}})),
        ]);
        assert_eq!(declared_auto_update("team", &list, false, true), Some(false));
        assert_eq!(declared_auto_update("missing", &list, false, true), None);
    }

    #[test]
    fn the_directory_takes_autoupdate_from_operator_settings_only() {
        let list = sources(&[
            ("userSettings", json!({DIRECTORY: {"autoUpdate": false}})),
            ("projectSettings", json!({DIRECTORY: {"autoUpdate": true}})),
        ]);
        assert_eq!(declared_auto_update(DIRECTORY, &list, false, true), Some(false));
        assert_eq!(declared_auto_update(DIRECTORY, &list, false, false), Some(true));
        let repo_only = sources(&[("localSettings", json!({DIRECTORY: {"autoUpdate": false}}))]);
        assert_eq!(declared_auto_update(DIRECTORY, &repo_only, false, true), None);
    }

    #[test]
    fn a_managed_entry_opts_out_and_says_nothing_otherwise() {
        let entry = json!({"source": {"source": "github", "repo": "corp/plugins"}});
        let list = sources(&[
            ("userSettings", json!({"claude-plugins-official": {"autoUpdate": true}})),
            ("policySettings", json!({"claude-plugins-official": {"source": {"source": "github", "repo": "anthropics/claude-plugins-official"}, "autoUpdate": false}, "corp": {"source": {"source": "github", "repo": "corp/plugins"}}})),
        ]);
        let official = declared_auto_update("claude-plugins-official", &list, false, true);
        assert_eq!(official, Some(false));
        assert!(!auto_updates("claude-plugins-official", &entry, official));
        let corp = declared_auto_update("corp", &list, false, true);
        assert_eq!(corp, None);
        assert!(!auto_updates("corp", &entry, corp));
    }

    #[test]
    fn a_managed_only_host_picks_what_managed_settings_turn_on() {
        let list = sources(&[
            ("userSettings", json!({"team": {"autoUpdate": true}})),
            ("policySettings", json!({"corp": {"autoUpdate": true}, "other": {"autoUpdate": "yes"}})),
        ]);
        assert_eq!(declared_auto_update("corp", &list, true, true), Some(true));
        assert_eq!(declared_auto_update("team", &list, true, true), Some(false));
        assert_eq!(declared_auto_update("other", &list, true, true), Some(false));
        let official = json!({"source": {"source": "github", "repo": "anthropics/claude-plugins-official"}});
        assert!(!picked("claude-plugins-official", &official, declared_auto_update("claude-plugins-official", &list, true, true), true));
        assert!(managed_only(Some("managed"), false));
        assert!(managed_only(Some("managed-v2"), false));
        assert!(!managed_only(Some("managed"), true));
        assert!(!managed_only(Some("1"), false));
        assert!(!managed_only(None, false));
    }

    #[test]
    fn a_claudeai_marketplace_needs_a_login_that_can_use_plugins() {
        let entry = json!({"source": {"source": "claudeai"}});
        assert!(picked("org", &entry, None, true));
        assert!(!picked("org", &entry, None, false));
        assert!(!picked("org", &entry, Some(true), false));
    }

    #[test]
    fn force_keeps_the_pass_on_and_a_host_ignores_its_own_updater_switch() {
        assert!(!pass_off(false, false, false, false, false, false, None));
        assert!(pass_off(false, false, false, true, false, false, None));
        assert!(!pass_off(false, true, false, true, false, false, None));
        assert!(pass_off(false, true, true, false, false, false, None));
        assert!(pass_off(false, false, false, false, true, false, None));
        assert!(pass_off(false, true, false, false, false, true, None));
        assert!(!pass_off(true, false, true, true, true, true, Some("nested session")));
        assert!(pass_off(false, true, false, true, false, false, Some("user settings not read")));
        assert!(!pass_off(false, false, false, false, false, false, Some("user settings not read")));
    }

    fn pin() -> HostPin {
        HostPin {
            nested: false,
            managed_host: false,
            project_env_steers: false,
            managed_settings_pending: false,
            reads_user_settings: true,
            settings_unreadable: false,
            envs: vec![Value::Null, json!({"OTHER": "1"})],
        }
    }

    #[test]
    fn the_host_pin_names_the_first_reason_it_finds() {
        assert_eq!(skip_reason_under_host_pin(&pin()), None);
        assert_eq!(skip_reason_under_host_pin(&HostPin { nested: true, ..pin() }), Some("nested session"));
        assert_eq!(skip_reason_under_host_pin(&HostPin { project_env_steers: true, ..pin() }), None);
        assert_eq!(
            skip_reason_under_host_pin(&HostPin { project_env_steers: true, managed_host: true, ..pin() }),
            Some("a project's settings set environment variables")
        );
        assert_eq!(skip_reason_under_host_pin(&HostPin { managed_settings_pending: true, ..pin() }), Some("server-managed settings not loaded"));
        assert_eq!(skip_reason_under_host_pin(&HostPin { reads_user_settings: false, ..pin() }), Some("user settings not read"));
        assert_eq!(skip_reason_under_host_pin(&HostPin { settings_unreadable: true, ..pin() }), Some("settings not readable"));
        let off = |env: Value| skip_reason_under_host_pin(&HostPin { envs: vec![env], ..pin() });
        assert_eq!(off(json!({"disable_updates": "yes"})), Some("turned off in settings"));
        assert_eq!(off(json!({"DISABLE_AUTOUPDATER": "0"})), None);
        assert_eq!(off(json!({"CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "0"})), Some("turned off in settings"));
        assert_eq!(off(json!({"CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": ""})), None);
    }

    #[test]
    fn a_changed_command_names_the_per_scope_updates() {
        let source = json!({"source": "command", "command": "make plugin", "mode": "link"});
        assert_eq!(
            changed_command_message("lint", "lint@team", &source, false, &["user".into(), "project".into()]),
            "lint's marketplace entry changed the command it runs (`make plugin [mode: link]`). It was not re-run in the background; run `claude plugin update lint@team --scope user` and `claude plugin update lint@team --scope project` to review and accept it."
        );
        assert_eq!(
            changed_command_message("lint", "lint team", &json!({"command": "x"}), true, &["user".into()]),
            "lint's marketplace entry now installs it by running a command (`x`). It was not re-run in the background; an explicit per-scope plugin update is needed to review and accept it."
        );
    }

    #[test]
    fn the_directory_is_picked_without_an_entry_only_for_its_plugins() {
        assert!(directory_without_entry(false, true, false, None, true));
        assert!(!directory_without_entry(true, true, false, None, true));
        assert!(!directory_without_entry(false, false, false, None, true));
        assert!(!directory_without_entry(false, true, false, None, false));
        assert!(!directory_without_entry(false, true, true, None, true));
        assert!(directory_without_entry(false, true, true, Some(true), true));
    }

    #[test]
    fn the_notice_names_up_to_two_plugins() {
        assert_eq!(notice(&[]), None);
        let one = notice(&["lint@team".into()]).unwrap();
        assert_eq!(one.key, "plugin-autoupdate-restart");
        assert_eq!(one.text, "Plugin updated: lint");
        assert_eq!(one.suffix, " \u{b7} Run /reload-plugins to apply");
        assert_eq!(one.timeout, Duration::from_secs(10));
        assert_eq!(notice(&["lint@team".into(), "fmt@team".into()]).unwrap().text, "Plugins updated: lint and fmt");
        assert_eq!(notice(&["a@m".into(), "b@m".into(), "c@m".into()]).unwrap().text, "Plugins updated: 3 plugins");
        assert_eq!(notice(&["@scope/pkg@npm".into()]).unwrap().text, "Plugin updated: @scope/pkg@npm");
    }

    #[test]
    fn the_installed_notice_fits_its_width() {
        let one = installed_notice(&[("lint@team".into(), false)]).unwrap();
        assert_eq!((one.key, one.text.as_str(), one.suffix), ("plugin-autoupdate-installed", "1 plugin installed: lint", " \u{b7} /reload-plugins to apply"));
        let off = installed_notice(&[("fmt@team".into(), true)]).unwrap();
        assert_eq!((off.text.as_str(), off.suffix), ("1 plugin installed: fmt (off by default)", " \u{b7} /plugin to enable"));
        let many: Vec<(String, bool)> = (0..8).map(|i| (format!("plugin-number-{i}@team"), i == 0)).collect();
        let long = installed_notice(&many).unwrap();
        assert_eq!(long.text, "8 plugins installed: plugin-number-1, +7 more");
        assert!(installed_notice(&[]).is_none());
    }

    #[test]
    fn turning_auto_update_on_writes_the_entry_and_the_declaring_settings() {
        const CHILD: &str = "CLAUDE_TEST_AUTOUPDATE_TOGGLE_ROOT";
        if let Some(root) = crate::runtime_env::var_os(CHILD) {
            let root = std::path::PathBuf::from(root);
            set_marketplace_auto_update("acme", true).unwrap();
            let known: Value = serde_json::from_str(&std::fs::read_to_string(known_path()).unwrap()).unwrap();
            assert_eq!(known["acme"]["autoUpdate"], json!(true));
            let settings: Value = serde_json::from_str(&std::fs::read_to_string(root.join("config/settings.json")).unwrap()).unwrap();
            assert_eq!(settings["extraKnownMarketplaces"]["acme"]["autoUpdate"], json!(true));
            assert_eq!(settings["extraKnownMarketplaces"]["acme"]["source"]["repo"], json!("acme/plugins"));
            let (message, code) = set_marketplace_auto_update("missing", true).unwrap_err();
            assert_eq!(code, "not_configured");
            assert!(message.starts_with("Marketplace 'missing' not found. Available marketplaces: "), "{message}");
            return;
        }
        let root = std::env::temp_dir().join(format!("autoupdate-toggle-{}", uuid::Uuid::new_v4()));
        let config = root.join("config");
        std::fs::create_dir_all(config.join("plugins")).unwrap();
        let source = json!({"source": "github", "repo": "acme/plugins"});
        std::fs::write(config.join("settings.json"), json!({"extraKnownMarketplaces": {"acme": {"source": source}}}).to_string()).unwrap();
        std::fs::write(
            config.join("plugins/known_marketplaces.json"),
            json!({"acme": {"source": source, "installLocation": root.join("acme"), "lastUpdated": "2026-01-01T00:00:00.000Z"}}).to_string(),
        ).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "plugin_market::autoupdate::tests::turning_auto_update_on_writes_the_entry_and_the_declaring_settings"])
            .env(CHILD, &root)
            .env("CLAUDE_CONFIG_DIR", &config)
            .env("HOME", &root)
            .current_dir(&root)
            .status()
            .unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(status.success());
    }
}
