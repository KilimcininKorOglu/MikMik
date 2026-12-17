use super::*;
use indexmap::IndexSet;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

pub(crate) const EXIT_WAIT: Duration = Duration::from_secs(30);

enum Pass {
    Idle,
    WaitingForMarketplaces { record: bool },
    Running,
}

static PASS: Mutex<Pass> = Mutex::new(Pass::Idle);
static DONE: Condvar = Condvar::new();

fn policy_table<'a>(sources: &'a [(String, Value)], key: &str) -> Option<&'a Map<String, Value>> {
    sources.iter().rev().find(|(source, _)| source == "policySettings")?.1.get(key)?.as_object()
}

fn enabled_by_policy(sources: &[(String, Value)]) -> impl Iterator<Item = &String> {
    policy_table(sources, "enabledPlugins")
        .into_iter()
        .flatten()
        .filter(|(id, on)| **on == Value::Bool(true) && plugin_id_shaped(id))
        .map(|(id, _)| id)
}

fn managed_ids() -> Vec<String> {
    config::with_settings_sources(|sources| enabled_by_policy(sources).cloned().collect())
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Record,
    Fetch,
    Skip,
}

fn step(id: &str, source: &Value, cached: bool) -> Step {
    if source.is_string() || cached {
        return Step::Record;
    }
    let fetchable = matches!(source["source"].as_str(), Some("github" | "url" | "git-subdir")) && !id.ends_with(&format!("@{DIRECTORY}"));
    if fetchable { Step::Fetch } else { Step::Skip }
}

fn cached(market: &str, name: &str) -> bool {
    std::fs::read_dir(plugins_dir().join("cache").join(market).join(name))
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()) && !entry.file_name().to_string_lossy().starts_with('.'))
}

fn install_managed(id: &str) -> std::result::Result<(), String> {
    let _lock = lock_plugin_state().map_err(|error| error.to_string())?;
    install_one(id, "managed", true, false, &mut HashMap::new()).map_err(|(message, _)| message)?;
    let (before, mut installed) = load_installed_state().map_err(|error| error.to_string())?;
    let Some(records) = installed.get_mut(id).and_then(Value::as_array_mut) else { return Ok(()) };
    let mut changed = false;
    for record in records.iter_mut().filter_map(Value::as_object_mut).filter(|record| record.get("scope").and_then(Value::as_str) == Some("managed")) {
        changed |= record.shift_remove("auto").is_some();
    }
    if changed {
        commit(&[stage_installed_from(&installed, None, &before).map_err(|error| error.to_string())?]).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn settings_ids() -> HashSet<String> {
    config::setting_by_source("enabledPlugins")
        .into_iter()
        .filter(|(source, _)| matches!(source.as_str(), "userSettings" | "projectSettings" | "localSettings" | "flagSettings"))
        .filter_map(|(_, table)| table.as_object().cloned())
        .flat_map(|table| table.into_iter())
        .filter(|(_, on)| *on == Value::Bool(true))
        .map(|(id, _)| id)
        .collect()
}

fn plugin_id_shaped(id: &str) -> bool {
    id.rsplit_once('@').is_some_and(|(name, market)| !name.is_empty() && !market.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Enabler {
    scope: &'static str,
    project: Option<String>,
    own: bool,
}

fn enablers(by_source: &[(String, Value)], local_tracked: bool, project: &str, managed: &[String], blocked: &dyn Fn(&str) -> bool) -> (Vec<(String, Enabler)>, HashSet<String>) {
    let mut out: Vec<(String, Enabler)> = Vec::new();
    let on = |table: &Value| -> Vec<String> {
        table.as_object().into_iter().flatten().filter(|(id, on)| **on == Value::Bool(true) && plugin_id_shaped(id)).map(|(id, _)| id.clone()).collect()
    };
    for (source, table) in by_source {
        let scope = match source.as_str() {
            "userSettings" => "user",
            "projectSettings" => "project",
            "localSettings" => "local",
            _ => continue,
        };
        let own = scope == "user" || (scope == "local" && !local_tracked);
        for id in on(table) {
            let enabler = Enabler { scope, project: (scope != "user").then(|| project.to_string()), own };
            match out.iter_mut().find(|(known, _)| *known == id) {
                Some((_, known)) => *known = Enabler { own: own || known.own, ..enabler },
                None => out.push((id, enabler)),
            }
        }
    }
    let mut consented = HashSet::new();
    for (_, table) in by_source.iter().filter(|(source, _)| source == "flagSettings") {
        for id in on(table).into_iter().filter(|id| !blocked(id)) {
            match out.iter_mut().find(|(known, _)| *known == id) {
                Some((_, known)) => {
                    if !known.own {
                        consented.insert(id.clone());
                    }
                    known.own = true;
                }
                None => {
                    consented.insert(id.clone());
                    out.push((id, Enabler { scope: "user", project: None, own: true }));
                }
            }
        }
    }
    out.retain(|(id, _)| !managed.contains(id));
    consented.retain(|id| !managed.contains(id));
    (out, consented)
}

fn record_scopes(installed: &mut Map<String, Value>, enablers: &[(String, Enabler)], consented: &HashSet<String>, blocked: &dyn Fn(&str) -> bool, cwd: &str, now: &str) -> (Vec<(&'static str, String)>, usize) {
    let mut lines = Vec::new();
    let mut changed = 0;
    for (id, enabler) in enablers {
        let Some(records) = installed.get_mut(id).and_then(Value::as_array_mut).filter(|records| !records.is_empty()) else {
            if !enabler.own {
                lines.push(("DEBUG", format!("Skipped auto-recording {id} \u{2014} enabled only by repo-authored settings")));
            }
            continue;
        };
        let project_of = |record: &Value| record.get("projectPath").and_then(Value::as_str).map(str::to_string);
        if records.iter().any(|record| record.get("scope").and_then(Value::as_str) == Some(enabler.scope) && project_of(record) == enabler.project) {
            continue;
        }
        let path = enabler.project.as_deref().unwrap_or("");
        if !enabler.own {
            lines.push(("DEBUG", format!("Skipped auto-recording {id} for {} ({path}) \u{2014} enabled only by repo-authored settings", enabler.scope)));
            continue;
        }
        if consented.contains(id) && blocked(id) {
            lines.push(("DEBUG", format!("Skipping --settings-enabled {id}: blocked by policy, not writing a record")));
            continue;
        }
        let nearest = records.iter().find(|record| project_of(record).as_deref() == Some(cwd))
            .or_else(|| records.iter().find(|record| record.get("scope").and_then(Value::as_str) == Some("user")))
            .or_else(|| records.iter().find(|record| project_of(record).is_some_and(|project| Path::new(cwd).starts_with(project))))
            .or_else(|| records.iter().max_by(|a, b| {
                let updated = |record: &Value| record.get("lastUpdated").and_then(Value::as_str).unwrap_or("").to_string();
                updated(a).cmp(&updated(b))
            }))
            .cloned()
            .unwrap_or(Value::Null);
        let mut record = Map::new();
        record.insert("scope".into(), json!(enabler.scope));
        record.insert("installPath".into(), nearest.get("installPath").cloned().unwrap_or(Value::Null));
        for key in ["version", "resolvedVersion"] {
            if let Some(value) = nearest.get(key) {
                record.insert(key.into(), value.clone());
            }
        }
        record.insert("installedAt".into(), json!(now));
        record.insert("lastUpdated".into(), json!(now));
        for key in ["gitCommitSha", "claudeaiPluginId", "archiveSha256", "sourceCommand", "sourceProducerPath", "previousProducerPaths"] {
            if let Some(value) = nearest.get(key) {
                record.insert(key.into(), value.clone());
            }
        }
        if let Some(project) = &enabler.project {
            record.insert("projectPath".into(), json!(project));
        }
        records.push(Value::Object(record));
        changed += 1;
        let at = enabler.project.as_ref().map(|project| format!(" ({project})")).unwrap_or_default();
        lines.push(("DEBUG", format!("Added {id} installation for scope {}{at}", enabler.scope)));
    }
    (lines, changed)
}

fn directory_plugin(id: &str) -> bool {
    let mut parts = id.split('@');
    parts.next().is_some() && parts.next() == Some(DIRECTORY) && parts.next().is_none()
}

fn same_plugin(a: &str, b: &str) -> bool {
    let dashed = |id: &str| id.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch.to_ascii_lowercase() } else { '-' }).collect::<String>();
    dashed(a) == dashed(b)
}

fn repository_key(records: &[Value]) -> Option<String> {
    records.iter().find_map(|record| record.get("directoryRepositoryKey").and_then(Value::as_str).filter(|key| !key.is_empty()).map(str::to_string))
}

fn directory_bindings() -> Option<Map<String, Value>> {
    let path = plugins_dir().join("plugin-directory-bindings.json");
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Map::new()),
        Err(_) => return None,
        Ok(metadata) if !metadata.is_file() || metadata.len() > 1_048_576 => return None,
        Ok(_) => {}
    }
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    if saved.get("schemaVersion") != Some(&json!(1)) {
        return None;
    }
    saved.get("bindings").and_then(Value::as_object).cloned()
}

fn bindings_allow(id: &str, before: &[Value], after: &[Value]) -> bool {
    if !directory_plugin(id) {
        return true;
    }
    let Some(key) = repository_key(before) else { return true };
    crate::claudeai_plugins::bind_directory_install(id, &key);
    if repository_key(after).is_some() {
        return true;
    }
    match directory_bindings() {
        Some(bindings) => {
            bindings.contains_key(id)
                || bindings.iter().any(|(other, binding)| directory_plugin(other) && same_plugin(other, id) && binding.get("repositoryKey").and_then(Value::as_str) == Some(key.as_str()))
                || id.len() > 1024
        }
        None => false,
    }
}

const BINDINGS_NEEDED: &str = "needs plugin-directory-bindings.json in the plugins folder to record which repository the plugin was installed from, and that file could not be used or written.";

fn rewrite(installed: &mut Map<String, Value>, managed: &[String], others: &HashSet<String>, now: &str, keep: &dyn Fn(&str, &[Value], &[Value]) -> bool) -> (Vec<(&'static str, String)>, usize) {
    let mut lines = Vec::new();
    let mut changed = 0;
    let scope = |record: &Value| record.get("scope").and_then(Value::as_str).map(str::to_string);
    let is_managed = |record: &Value| scope(record).as_deref() == Some("managed");
    let put = |installed: &mut Map<String, Value>, id: &str, kept: Vec<Value>| {
        if kept.is_empty() {
            installed.shift_remove(id);
        } else {
            installed.insert(id.to_string(), Value::Array(kept));
        }
    };
    let records_of = |installed: &Map<String, Value>, id: &str| installed.get(id).and_then(Value::as_array).cloned().unwrap_or_default();
    let ids: Vec<String> = installed.keys().cloned().collect();
    for id in ids.iter().filter(|id| !managed.contains(id) && !others.contains(*id)) {
        let records = records_of(installed, id);
        if records.iter().any(is_managed) {
            let kept: Vec<Value> = records.iter().filter(|record| !is_managed(record)).cloned().collect();
            if !keep(id, &records, &kept) {
                lines.push(("WARN", format!("Kept the managed entries of {id} though policy no longer requires them: removing them {BINDINGS_NEEDED} Will try again at next start.")));
                continue;
            }
            put(installed, id, kept);
            lines.push(("DEBUG", format!("Dropped orphaned managed entry for {id} (no longer policy-required)")));
            changed += 1;
        }
    }
    for id in ids.iter().filter(|id| !managed.contains(id) && others.contains(*id)) {
        let records = records_of(installed, id);
        let mut seen = HashSet::new();
        let kept: Vec<Value> = records
            .iter()
            .filter(|record| !is_managed(record))
            .filter(|record| seen.insert(format!("{}|{}", scope(record).unwrap_or_default(), record.get("projectPath").and_then(Value::as_str).unwrap_or(""))))
            .cloned()
            .collect();
        if kept.len() < records.len() {
            if !keep(id, &records, &kept) {
                lines.push(("WARN", format!("Kept {} stale managed or duplicate entries of {id}: removing them {BINDINGS_NEEDED}", records.len() - kept.len())));
                continue;
            }
            lines.push(("DEBUG", format!("Cleaned {id} ({}\u{2192}{}: stale managed and/or duplicates)", records.len(), kept.len())));
            put(installed, id, kept);
            changed += 1;
        }
    }
    for id in managed {
        let mut kept = records_of(installed, id);
        let Some(first) = kept.first_mut() else { continue };
        let before = lines.len();
        if !is_managed(first) || first.get("projectPath").is_some() {
            if let Some(record) = first.as_object_mut() {
                record.insert("scope".into(), json!("managed"));
                record.shift_remove("projectPath");
                record.insert("lastUpdated".into(), json!(now));
            }
            lines.push(("DEBUG", format!("Updated {id} scope to managed (settings.json is source of truth)")));
        }
        if kept.len() > 1 {
            if keep(id, &kept, &kept[..1]) {
                lines.push(("DEBUG", format!("Collapsed {id} to single managed entry (was {})", kept.len())));
                kept.truncate(1);
            } else {
                lines.push(("WARN", format!("Did not collapse {id} to one managed entry (has {}): removing the others {BINDINGS_NEEDED} Will try again at next start.", kept.len())));
            }
        }
        if lines[before..].iter().any(|(level, _)| *level == "DEBUG") {
            changed += 1;
        }
        put(installed, id, kept);
    }
    (lines, changed)
}

fn rewrite_records(managed: &[String]) -> usize {
    let Ok(_lock) = lock_plugin_state() else { return 0 };
    let Ok((before, mut installed)) = load_installed_state() else { return 0 };
    let cwd = cwd();
    let project = cwd.to_string_lossy().into_owned();
    let blocked = |id: &str| install_policy::blocked(id) || catalog_entry(id).is_some_and(|found| !install_policy::source_allowed(&found.known_entry["source"]));
    let (enabled, consented) = enablers(&config::setting_by_source("enabledPlugins"), config::local_settings_tracked(&cwd), &project, managed, &|id| install_policy::blocked(id));
    let now = now_iso();
    let (mut lines, added) = record_scopes(&mut installed, &enabled, &consented, &blocked, &project, &now);
    let (rewritten, changed) = rewrite(&mut installed, managed, &settings_ids(), &now, &bindings_allow);
    lines.extend(rewritten);
    let log = |lines: &[(&str, String)]| {
        for (level, line) in lines {
            if *level == "WARN" { crate::skills::debug_log_at("WARN", line) } else { debug_note(line) }
        }
    };
    if added + changed == 0 {
        log(&lines);
        return 0;
    }
    let staged = match stage_installed_from(&installed, None, &before) {
        Ok(staged) => staged,
        Err(error) => {
            debug_note(&format!("Could not rewrite managed records: {error}"));
            return 0;
        }
    };
    if let Err(error) = commit(&[staged]) {
        debug_note(&format!("Could not rewrite managed records: {error}"));
        return 0;
    }
    log(&lines);
    added + changed
}

fn sync(ids: Vec<String>, failures: &mut InstallFailures) -> (usize, Vec<String>) {
    let has_managed_records = read_installed().values().any(|records| records.as_array().is_some_and(|records| records.iter().any(|record| record["scope"] == "managed")));
    if ids.is_empty() && !has_managed_records && settings_ids().is_empty() {
        return (0, Vec::new());
    }
    debug_note(if installed_path().is_file() {
        "Syncing installed_plugins.json with enabledPlugins from all settings.json files"
    } else {
        "Creating installed_plugins.json from settings.json files"
    });
    let updated = rewrite_records(&ids);
    let installed = read_installed();
    let mut added = 0;
    let mut fetch = Vec::new();
    for id in ids {
        if installed.get(&id).and_then(Value::as_array).is_some_and(|records| !records.is_empty()) {
            continue;
        }
        let Some((name, market)) = id.rsplit_once('@') else { continue };
        debug_note(&format!("Looking up plugin {id} in marketplace {market}"));
        let Some(found) = catalog_entry(&id) else {
            debug_note(&format!("Plugin {id} not found in any marketplace, skipping"));
            if !is_session_marketplace(market) && !failures.marketplaces.contains(market) {
                failures.plugins.insert(id);
            }
            continue;
        };
        if install_policy::blocked(&id) || !install_policy::source_allowed(&found.known_entry["source"]) {
            debug_note(&format!("Skipping {id}: blocked by policy, not writing a record"));
            continue;
        }
        match step(&id, &found.entry["source"], cached(market, name)) {
            Step::Record => match install_managed(&id) {
                Ok(()) => {
                    added += 1;
                    debug_note(&format!("Added {id} with scope managed"));
                }
                Err(error) => {
                    debug_note(&format!("Failed to add plugin {id}: {error}"));
                    failures.plugins.insert(id);
                }
            },
            Step::Fetch => {
                debug_note(&format!("External plugin {id} not in cache, skipping"));
                fetch.push(id);
            }
            Step::Skip => debug_note(&format!("External plugin {id} not in cache, skipping")),
        }
    }
    if added > 0 || updated > 0 {
        debug_note(&format!("Sync completed: {added} added, {updated} updated in installed_plugins.json"));
    }
    (added + updated, fetch)
}

fn may_fetch(id: &str) -> bool {
    if crate::env_registry::js_truthy("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC") {
        crate::skills::debug_log_at(
            "WARN",
            &format!("Not fetching external plugin {id}: CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC is set; a plugin reload (/reload-plugins) fetches it"),
        );
        return false;
    }
    if !config::with_settings_sources(|sources| enabled_by_policy(sources).any(|managed| managed == id)) {
        debug_note(&format!("Not fetching external plugin {id}: managed settings no longer enable it"));
        return false;
    }
    if install_policy::blocked(id) {
        debug_note(&format!("Not fetching external plugin {id}: blocked by policy"));
        return false;
    }
    true
}

static INSTALL_WARNING: Mutex<Option<String>> = Mutex::new(None);

pub(crate) fn take_install_warning() -> Option<String> {
    INSTALL_WARNING.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
}

#[derive(Default)]
struct InstallFailures {
    plugins: IndexSet<String>,
    marketplaces: IndexSet<String>,
}

impl InstallFailures {
    fn from_marketplaces(failed: &[(String, String)], sources: &[(String, Value)]) -> Self {
        let mut failures = Self::default();
        if let Some(policy) = policy_table(sources, "extraKnownMarketplaces") {
            for (name, _) in failed {
                if policy.contains_key(name) {
                    failures.marketplaces.insert(name.clone());
                }
            }
        }
        failures
    }

    fn notice(&self) -> Option<String> {
        Some(match self.plugins.len() + self.marketplaces.len() {
            0 => return None,
            1 => {
                let (kind, name) = match self.plugins.first() {
                    Some(id) => ("plugin", plugin_name(id)),
                    None => ("plugin marketplace", self.marketplaces.first()?.as_str()),
                };
                format!("Couldn't install your organization's {kind} {}", display_text(&clean_text(name), 120))
            }
            count => format!("Couldn't install {count} of your organization's plugins or marketplaces"),
        })
    }

    fn print_warnings(&self) {
        let ids = managed_ids();
        let mut reported = HashSet::new();
        if !ids.is_empty() {
            let loaded: HashSet<_> = crate::skills::installed_plugins_with_ids(&cwd())
                .into_iter()
                .filter_map(|(_, root, id)| root.is_dir().then_some(id))
                .collect();
            let installed = read_installed();
            for id in &ids {
                let Some((_, market)) = id.rsplit_once('@') else { continue };
                if is_session_marketplace(market) || loaded.contains(id) {
                    continue;
                }
                // Headless startup can load a local source without writing an install record.
                if !installed.contains_key(id) && local_source_available(id) {
                    continue;
                }
                reported.insert(market);
                eprintln!("Warning: A plugin your organization turned on ({}) isn't fully loaded, so any checks it makes may be off. The session continues. To see why, run again with --debug-file <path>.", clean_text(id));
            }
        }
        for market in &self.marketplaces {
            if !reported.contains(market.as_str()) {
                eprintln!("Warning: A plugin marketplace your organization added ({}) couldn't be installed, so its plugins aren't available. The session continues. To see why, run again with --debug-file <path>.", clean_text(market));
            }
        }
    }
}

fn local_source_available(id: &str) -> bool {
    let Some(found) = catalog_entry(id) else { return false };
    let Some(source) = found.entry["source"].as_str() else { return false };
    if !in_place(&found.known_entry) || local_location_failure(&found.known_entry).is_some()
        || install_policy::blocked(id) || !install_policy::source_allowed(&found.known_entry["source"])
    {
        return false;
    }
    let Ok(root) = crate::plugin_list::plugin_folder(&found.known_entry, &found.manifest, source) else { return false };
    root.is_dir() && compatible::cached_error(id, &root).is_none() && crate::plugin_hooks::load(&root).is_ok()
}

fn fetch(ids: &[String], failures: &mut InstallFailures) -> bool {
    if crate::env_registry::env_bool("CLAUDE_CODE_SYNC_PLUGIN_INSTALL") {
        return false;
    }
    let mut landed = false;
    for id in ids.iter().filter(|id| may_fetch(id)) {
        debug_note(&format!("Fetching external plugin {id} into the cache"));
        match install_managed(id) {
            Ok(()) => landed = true,
            Err(error) => {
                crate::skills::debug_log_at("WARN", &format!("Could not fetch or load plugin {id}: {error}"));
                failures.plugins.insert(id.clone());
            }
        }
    }
    landed
}

fn headless_record_refusal(nonessential_off: bool, sync_install: bool) -> Option<(&'static str, &'static str)> {
    if nonessential_off {
        Some(("WARN", "installPluginsForHeadless: not recording enabled plugins: CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC is set; left to endSyncInstallWait or to the next start"))
    } else if sync_install {
        Some(("DEBUG", "installPluginsForHeadless: not recording enabled plugins: CLAUDE_CODE_SYNC_PLUGIN_INSTALL is set, so a full load follows"))
    } else {
        None
    }
}

fn reload_after(headless: bool, added: usize, landed: bool) -> bool {
    added > 0 || (landed && !headless)
}

pub(crate) fn start() {
    let mut record = true;
    if crate::builtin_agents::print_mode() {
        let refusal = headless_record_refusal(
            crate::env_registry::js_truthy("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"),
            crate::env_registry::env_bool("CLAUDE_CODE_SYNC_PLUGIN_INSTALL"),
        );
        match refusal {
            Some(("WARN", line)) => {
                crate::skills::debug_log_at("WARN", line);
                record = false;
            }
            Some((_, line)) => debug_note(line),
            None => debug_note("installPluginsForHeadless: recording enabled plugins"),
        }
    }
    // A first-run catalog miss isn't final until startup has registered the
    // seed directories and reconciled the declared marketplaces.
    let wait = config::with_settings_sources(|sources| {
        enabled_by_policy(sources).next().is_some()
            || policy_table(sources, "extraKnownMarketplaces").is_some_and(|table| !table.is_empty())
    });
    if wait {
        *PASS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Pass::WaitingForMarketplaces { record };
    } else if record {
        spawn(record, InstallFailures::default());
    }
}

pub(super) fn marketplaces_ready(failed: &[(String, String)]) {
    let record = {
        let mut pass = PASS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Pass::WaitingForMarketplaces { record } = *pass else { return };
        *pass = Pass::Running;
        record
    };
    let failures = if failed.is_empty() {
        InstallFailures::default()
    } else {
        config::with_settings_sources(|sources| InstallFailures::from_marketplaces(failed, sources))
    };
    spawn(record, failures);
}

fn finish() {
    *PASS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Pass::Idle;
    DONE.notify_all();
}

fn spawn(record: bool, mut failures: InstallFailures) {
    *PASS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Pass::Running;
    let spawned = std::thread::Builder::new().name("managed-plugin-sync".into()).spawn(move || {
        let headless = crate::builtin_agents::print_mode();
        if record {
            let (added, pending) = sync(managed_ids(), &mut failures);
            let landed = fetch(&pending, &mut failures);
            if reload_after(headless, added, landed) {
                if let Ok(cwd) = std::env::current_dir() {
                    crate::localcmd::refresh_plugins(&cwd);
                }
            }
        }
        if headless {
            failures.print_warnings();
        } else if let Some(text) = failures.notice() {
            *INSTALL_WARNING.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text);
            crate::tui::wake();
        }
        finish();
    });
    if spawned.is_err() {
        finish();
    }
}

pub(crate) fn wait_for_exit(limit: Duration) {
    let pass = PASS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = DONE.wait_timeout_while(pass, limit, |pass| !matches!(pass, Pass::Idle));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_managed_sources_and_failed_local_installs_are_reported() {
        const CHILD: &str = "PLUGIN_SYNC_FAILURE_CHILD";
        if crate::runtime_env::var_os(CHILD).is_none() {
            let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            std::fs::create_dir(&dir).unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "plugin_market::managed_sync::tests::unavailable_managed_sources_and_failed_local_installs_are_reported"])
                .env(CHILD, "1").env("HOME", &dir).env("CLAUDE_CONFIG_DIR", dir.join("config"))
                .current_dir(&dir).status().unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            assert!(status.success());
            return;
        }
        let market = cwd().join("market");
        std::fs::create_dir_all(market.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(plugins_dir()).unwrap();
        std::fs::write(known_path(), json!({"acme":{"source":{"source":"directory","path":market},"installLocation":market}}).to_string()).unwrap();
        std::fs::write(market.join(".claude-plugin/marketplace.json"), json!({
            "name":"acme","owner":{"name":"owner"},"plugins":[
                {"name":"broken","source":"./missing"},{"name":"cached","source":{"source":"github"}}
            ]
        }).to_string()).unwrap();
        let mut failures = InstallFailures::default();
        failures.marketplaces.insert("offline".into());
        std::fs::create_dir_all(plugins_dir().join("cache/acme/cached/1")).unwrap();
        let (added, pending) = sync(vec!["missing@unknown".into(), "missing@offline".into(), "broken@acme".into(), "cached@acme".into()], &mut failures);
        assert_eq!(added, 0);
        assert!(pending.is_empty());
        assert_eq!(failures.plugins.iter().map(String::as_str).collect::<Vec<_>>(), ["missing@unknown", "broken@acme", "cached@acme"]);
        assert!(read_installed().is_empty());
    }

    #[test]
    fn repeated_fetch_failures_count_once_in_the_install_warning() {
        let mut failures = InstallFailures::default();
        assert_eq!(failures.notice(), None);
        failures.plugins.insert("lint@acme".into());
        failures.plugins.insert("lint@acme".into());
        assert_eq!(failures.notice().unwrap(), "Couldn't install your organization's plugin lint");
        failures.plugins.insert("fmt@acme".into());
        assert_eq!(failures.notice().unwrap(), "Couldn't install 2 of your organization's plugins or marketplaces");
    }

    #[test]
    fn only_failed_managed_marketplaces_count_toward_the_install_warning() {
        let sources = [
            ("userSettings".into(), json!({"extraKnownMarketplaces": {"mine": {}}})),
            ("policySettings".into(), json!({"extraKnownMarketplaces": {"org": {}, "working": {}}})),
        ];
        let mut failures = InstallFailures::from_marketplaces(&[("mine".into(), "private".into()), ("org".into(), "offline".into())], &sources);
        assert_eq!(failures.notice().unwrap(), "Couldn't install your organization's plugin marketplace org");
        failures.plugins.insert("other@working".into());
        assert_eq!(failures.notice().unwrap(), "Couldn't install 2 of your organization's plugins or marketplaces");
    }

    #[test]
    fn managed_install_warning_reaches_only_the_active_startup_surface() {
        const CHILD: &str = "CLAUDE_TEST_MANAGED_INSTALL_WARNING";
        if crate::runtime_env::var_os(CHILD).is_some() {
            for headless in [false, true] {
                crate::builtin_agents::set_print_mode(headless);
                let mut failures = InstallFailures::default();
                failures.marketplaces.insert("org".into());
                spawn(false, failures);
                wait_for_exit(Duration::from_secs(5));
                assert_eq!(take_install_warning().as_deref(), (!headless).then_some("Couldn't install your organization's plugin marketplace org"));
            }
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "plugin_market::managed_sync::tests::managed_install_warning_reaches_only_the_active_startup_surface", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8(output.stderr).unwrap(), "Warning: A plugin marketplace your organization added (org) couldn't be installed, so its plugins aren't available. The session continues. To see why, run again with --debug-file <path>.\n");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("your organization"));
    }

    #[test]
    fn a_managed_plugin_with_its_own_repository_is_fetched_when_not_cached() {
        let github = json!({"source": "github", "repo": "acme/tools"});
        assert_eq!(step("tools@acme", &github, false), Step::Fetch);
        assert_eq!(step("tools@acme", &github, true), Step::Record);
        assert_eq!(step("tools@acme", &json!("./plugins/tools"), false), Step::Record);
        assert_eq!(step("tools@acme", &json!({"source": "npm", "package": "tools"}), false), Step::Skip);
        assert_eq!(step(&format!("tools@{DIRECTORY}"), &github, false), Step::Skip);
        assert_eq!(step("tools@acme", &json!({"source": "git-subdir", "url": "https://x/y.git", "path": "p"}), false), Step::Fetch);
    }

    #[test]
    fn managed_records_follow_the_managed_settings() {
        let mut installed: Map<String, Value> = serde_json::from_value(json!({
            "kept@m": [{"scope": "project", "projectPath": "/w", "installPath": "/c/kept/1", "installedAt": "a"}, {"scope": "user", "installPath": "/c/kept/2", "installedAt": "b"}],
            "gone@m": [{"scope": "managed", "installPath": "/c/gone/1", "installedAt": "a"}],
            "mine@m": [{"scope": "managed", "installPath": "/c/mine/1"}, {"scope": "user", "installPath": "/c/mine/1"}, {"scope": "user", "installPath": "/c/mine/2"}],
            "plain@m": [{"scope": "user", "installPath": "/c/plain/1"}]
        }))
        .unwrap();
        let others: HashSet<String> = ["mine@m".to_string()].into();
        let (lines, changed) = rewrite(&mut installed, &["kept@m".to_string()], &others, "now", &|_, _, _| true);
        assert_eq!(lines, vec![
            ("DEBUG", "Dropped orphaned managed entry for gone@m (no longer policy-required)".to_string()),
            ("DEBUG", "Cleaned mine@m (3\u{2192}1: stale managed and/or duplicates)".to_string()),
            ("DEBUG", "Updated kept@m scope to managed (settings.json is source of truth)".to_string()),
            ("DEBUG", "Collapsed kept@m to single managed entry (was 2)".to_string()),
        ]);
        assert_eq!(changed, 3);
        assert_eq!(installed["kept@m"], json!([{"scope": "managed", "installPath": "/c/kept/1", "installedAt": "a", "lastUpdated": "now"}]));
        assert!(!installed.contains_key("gone@m"));
        assert_eq!(installed["mine@m"], json!([{"scope": "user", "installPath": "/c/mine/1"}]));
        assert_eq!(installed["plain@m"], json!([{"scope": "user", "installPath": "/c/plain/1"}]));
    }

    #[test]
    fn records_the_bindings_cannot_stand_for_stay() {
        let mut installed: Map<String, Value> = serde_json::from_value(json!({
            "gone@m": [{"scope": "managed", "installPath": "/c/gone/1"}],
            "mine@m": [{"scope": "user", "installPath": "/c/mine/1"}, {"scope": "user", "installPath": "/c/mine/2"}],
            "kept@m": [{"scope": "managed", "installPath": "/c/kept/1"}, {"scope": "user", "installPath": "/c/kept/2"}],
        }))
        .unwrap();
        let before = installed.clone();
        let others: HashSet<String> = ["mine@m".to_string()].into();
        let (lines, changed) = rewrite(&mut installed, &["kept@m".to_string()], &others, "now", &|_, _, _| false);
        let tail = "needs plugin-directory-bindings.json in the plugins folder to record which repository the plugin was installed from, and that file could not be used or written.";
        assert_eq!(lines, vec![
            ("WARN", format!("Kept the managed entries of gone@m though policy no longer requires them: removing them {tail} Will try again at next start.")),
            ("WARN", format!("Kept 1 stale managed or duplicate entries of mine@m: removing them {tail}")),
            ("WARN", format!("Did not collapse kept@m to one managed entry (has 2): removing the others {tail} Will try again at next start.")),
        ]);
        assert_eq!(changed, 0);
        assert_eq!(installed, before);
        assert!(bindings_allow("tools@acme", &[json!({"directoryRepositoryKey": "r"})], &[]));
        assert!(bindings_allow(&format!("tools@{DIRECTORY}"), &[json!({"scope": "user"})], &[]));
        assert!(directory_plugin(&format!("tools@{DIRECTORY}")) && !directory_plugin(&format!("a@b@{DIRECTORY}")));
        assert!(same_plugin("My Tool@x", "my-tool@X"));
    }

    #[test]
    fn own_settings_record_a_plugin_at_their_scope() {
        let by_source = vec![
            ("userSettings".to_string(), json!({"user@m": true, "off@m": false, "bad": true})),
            ("projectSettings".to_string(), json!({"repo@m": true, "flag@m": true, "blocked@m": true})),
            ("localSettings".to_string(), json!({"local@m": true})),
            ("flagSettings".to_string(), json!({"flag@m": true, "new@m": true, "blocked@m": true, "managed@m": true})),
        ];
        let never = |_: &str| false;
        let (enabled, consented) = enablers(&by_source, false, "/w", &["managed@m".to_string()], &never);
        let scopes: Vec<(&str, &str, bool)> = enabled.iter().map(|(id, enabler)| (id.as_str(), enabler.scope, enabler.own)).collect();
        assert_eq!(scopes, [("user@m", "user", true), ("repo@m", "project", false), ("flag@m", "project", true), ("blocked@m", "project", true), ("local@m", "local", true), ("new@m", "user", true)]);
        assert_eq!(consented, ["flag@m", "new@m", "blocked@m"].into_iter().map(String::from).collect::<HashSet<_>>());
        let (tracked, _) = enablers(&by_source, true, "/w", &[], &never);
        assert!(!tracked.iter().find(|(id, _)| id == "local@m").unwrap().1.own, "a local file git tracks is repo-authored");

        let mut installed: Map<String, Value> = serde_json::from_value(json!({
            "repo@m": [{"scope": "user", "installPath": "/c/repo/1"}],
            "flag@m": [{"scope": "user", "installPath": "/c/flag/1", "version": "1.0.0", "lastUpdated": "x"}],
            "blocked@m": [{"scope": "user", "installPath": "/c/blocked/1"}],
            "user@m": [{"scope": "user", "installPath": "/c/user/1"}],
        }))
        .unwrap();
        let blocked = |id: &str| id == "blocked@m";
        let (lines, added) = record_scopes(&mut installed, &enabled, &consented, &blocked, "/w", "now");
        assert_eq!(lines, vec![
            ("DEBUG", "Skipped auto-recording repo@m for project (/w) \u{2014} enabled only by repo-authored settings".to_string()),
            ("DEBUG", "Added flag@m installation for scope project (/w)".to_string()),
            ("DEBUG", "Skipping --settings-enabled blocked@m: blocked by policy, not writing a record".to_string()),
        ]);
        assert_eq!(added, 1);
        assert_eq!(installed["flag@m"][1], json!({"scope": "project", "installPath": "/c/flag/1", "version": "1.0.0", "installedAt": "now", "lastUpdated": "now", "projectPath": "/w"}));
        assert_eq!(installed["user@m"].as_array().map(Vec::len), Some(1), "already recorded at its scope");
    }

    #[test]
    fn the_exit_wait_returns_once_the_pass_is_done() {
        *PASS.lock().unwrap() = Pass::Idle;
        let started = std::time::Instant::now();
        wait_for_exit(Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_headless_start_loads_only_what_was_cached() {
        assert_eq!(headless_record_refusal(true, true).map(|(level, _)| level), Some("WARN"));
        assert_eq!(
            headless_record_refusal(false, true),
            Some(("DEBUG", "installPluginsForHeadless: not recording enabled plugins: CLAUDE_CODE_SYNC_PLUGIN_INSTALL is set, so a full load follows"))
        );
        assert_eq!(headless_record_refusal(false, false), None);
        assert!(!reload_after(true, 0, true), "a fetched plugin waits for a later start or an SDK reload");
        assert!(reload_after(true, 1, true), "a plugin recorded from the cache loads now");
        assert!(reload_after(false, 0, true));
        assert!(!reload_after(false, 0, false));
    }
}
