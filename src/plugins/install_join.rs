use super::*;
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(2000);
const LINE_PLUGIN: &str = "Plugins";

#[derive(Clone, Debug, Default)]
struct Loaded {
    plugins: Vec<(String, PathBuf)>,
    records: Map<String, Value>,
    enabled: Map<String, Value>,
}

#[derive(Default)]
struct State {
    on: bool,
    cwd: PathBuf,
    interactive: bool,
    loaded: Option<Loaded>,
    settled: HashSet<String>,
    joined: HashSet<String>,
    told_org_pending: HashSet<String>,
    past_start: bool,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut guard = STATE.lock().unwrap_or_else(|error| error.into_inner());
    f(guard.get_or_insert_with(State::default))
}

fn gate_on() -> bool {
    !(crate::api::desktop_entrypoint()
        || config::safe_mode()
        || config::bare_session()
        || crate::env_registry::env_bool("CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG")
        || config::serves_cloud_session())
}

fn open_to_sandbox() -> bool {
    cowork_plugins() || crate::env_registry::env_str("CLAUDE_CODE_PLUGIN_CACHE_DIR").is_some()
}

fn key_of(id: &str, record: &Value) -> String {
    json!([id, record.get("installPath").cloned().unwrap_or(Value::Null), record.get("installedAt").cloned().unwrap_or(Value::Null)]).to_string()
}

fn applies_here(record: &Value, cwd: &Path) -> bool {
    matches!(record["scope"].as_str(), Some("user" | "managed"))
        || record.get("projectPath").and_then(Value::as_str).is_none_or(|project| Path::new(project) == cwd)
}

fn installed_ms(record: &Value) -> Option<i64> {
    let text = record.get("installedAt")?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(text).ok().map(|at| at.timestamp_millis())
}

fn time_origin_ms() -> i64 {
    chrono::Utc::now().timestamp_millis() - i64::try_from(crate::tui::process_started().elapsed().as_millis()).unwrap_or(i64::MAX)
}

fn fresh(loaded: &Loaded, id: &str, record: &Value, cwd: &Path, origin_ms: i64) -> bool {
    record["scope"].as_str() != Some("managed")
        && applies_here(record, cwd)
        && !loaded.plugins.iter().any(|(loaded, _)| loaded == id)
        && (installed_ms(record).is_some_and(|at| at >= origin_ms)
            || !loaded.records.get(id).and_then(Value::as_array).is_some_and(|known| known.iter().any(|known| known.get("installedAt") == record.get("installedAt"))))
}

#[derive(Clone, Debug, PartialEq)]
struct Candidate {
    id: String,
    key: String,
    scope: String,
}

fn candidate(id: &str, record: &Value) -> Candidate {
    Candidate { id: id.to_string(), key: key_of(id, record), scope: record["scope"].as_str().unwrap_or_default().to_string() }
}

fn installed_since(list: &Map<String, Value>, loaded: &Loaded, cwd: &Path, origin_ms: i64) -> Vec<Candidate> {
    list.iter()
        .flat_map(|(id, records)| records.as_array().into_iter().flatten().map(move |record| (id, record)))
        .filter(|(id, record)| fresh(loaded, id, record, cwd, origin_ms))
        .map(|(id, record)| candidate(id, record))
        .collect()
}

fn unannounced_scopes(list: &Map<String, Value>, loaded: &Loaded, cwd: &Path, origin_ms: i64) -> Vec<String> {
    let mut scopes: Vec<String> = Vec::new();
    for found in installed_since(list, loaded, cwd, origin_ms) {
        if !loaded.enabled.get(&found.id).is_some_and(turned_on) && !scopes.contains(&found.scope) {
            scopes.push(found.scope);
        }
    }
    scopes
}

fn settings_change_blocked(scope: &str, cwd: &Path) -> bool {
    let source = match scope {
        "user" => "user_settings",
        "project" => "project_settings",
        "local" => "local_settings",
        _ => return false,
    };
    let path = settings_path(scope, cwd);
    if !path.exists() {
        return false;
    }
    match crate::hooks::config_change_gate(source, &path) {
        Some(true) => true,
        Some(false) => {
            config::reload_settings();
            false
        }
        None => false,
    }
}

fn updates_of(list: &Map<String, Value>, loaded: &Loaded, cwd: &Path) -> Vec<Candidate> {
    loaded
        .plugins
        .iter()
        .flat_map(|(id, root)| {
            list.get(id).and_then(Value::as_array).into_iter().flatten().filter_map(move |record| {
                let path = record.get("installPath").and_then(Value::as_str)?;
                let known = loaded.records.get(id).and_then(Value::as_array).is_some_and(|known| known.iter().any(|known| known.get("installPath").and_then(Value::as_str) == Some(path)));
                (applies_here(record, cwd) && load_root(id, Path::new(path)) != *root && !known).then(|| candidate(id, record))
            })
        })
        .collect()
}

fn turned_on(value: &Value) -> bool {
    *value == Value::Bool(true) || value.is_array()
}

fn plan(list: &Map<String, Value>, loaded: &Loaded, enabled: &Map<String, Value>, cwd: &Path, origin_ms: i64, blocked: &[String]) -> (Vec<Candidate>, Vec<Candidate>) {
    let group: Vec<Candidate> = installed_since(list, loaded, cwd, origin_ms)
        .into_iter()
        .filter(|candidate| enabled.get(&candidate.id).is_some_and(turned_on) && !blocked.contains(&candidate.scope))
        .collect();
    (group, updates_of(list, loaded, cwd))
}

fn unique_ids(candidates: &[Candidate]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for candidate in candidates {
        if !ids.contains(&candidate.id) {
            ids.push(candidate.id.clone());
        }
    }
    ids
}

fn org_settings_pending() -> bool {
    crate::managed_settings::remote_eligible() && crate::managed_settings::remote_session_raw().is_none()
}

fn org_pending_line(ids: &[String]) -> String {
    format!("{} installed. It loads once your organization's settings are fetched.", ids.join(", "))
}

/// What a look does with the plugins installed since the session's plugins
/// loaded: an install another process made loads on its own, without asking.
#[derive(Debug, PartialEq)]
enum Decision {
    /// Nothing new, or an open sandbox / a pending update keeps the reload for `/reload-plugins`.
    Nothing,
    /// The organization's settings, which may block them, have not been fetched yet.
    AwaitOrg(Vec<String>),
    Load(Vec<String>),
}

fn decide(state: &mut State, group: &[Candidate], updates: &[Candidate], org_pending: bool) -> Decision {
    let early = !state.past_start;
    if group.iter().all(|candidate| state.settled.contains(&candidate.key)) {
        return Decision::Nothing;
    }
    if org_pending {
        let untold: Vec<&Candidate> = group.iter().filter(|candidate| !state.settled.contains(&candidate.key) && state.told_org_pending.insert(candidate.key.clone())).collect();
        return if untold.is_empty() { Decision::Nothing } else { Decision::AwaitOrg(unique_ids(&untold.into_iter().cloned().collect::<Vec<_>>())) };
    }
    let ids = unique_ids(group);
    state.settled.extend(group.iter().map(|candidate| candidate.key.clone()));
    if open_to_sandbox() || early && !updates.is_empty() {
        wait_for_reload(state);
        return Decision::Nothing;
    }
    Decision::Load(ids)
}

fn wait_for_reload(_: &mut State) {
    super::app_state::mark_needs_refresh(super::app_state::Refresh::NotLoaded);
}

pub(crate) fn start(cwd: &Path, interactive: bool) {
    if !gate_on() || with(|state| std::mem::replace(&mut state.on, true)) {
        return;
    }
    with(|state| {
        state.cwd = cwd.to_path_buf();
        state.interactive = interactive;
        state.loaded = None;
    });
    // The loader records what it loads (`note_loaded`).
    let _ = crate::skills::installed_plugins_with_ids(cwd);
    let spawned = std::thread::Builder::new().name("plugin-install-join".into()).spawn(|| loop {
        std::thread::sleep(POLL);
        look(false);
    });
    if let Err(error) = spawned {
        crate::skills::debug_log_at("ERROR", &format!("plugin install join: did not start: {error}"));
    }
}

pub(crate) fn held(id: &str, record: &Value) -> bool {
    let origin = time_origin_ms();
    with(|state| {
        state.on
            && state.loaded.as_ref().is_some_and(|loaded| fresh(loaded, id, record, &state.cwd, origin))
            && !state.joined.contains(&key_of(id, record))
    })
}

pub(crate) fn note_loaded<'a>(plugins: impl Iterator<Item = (&'a str, &'a Path)>, records: Option<&Value>) {
    with(|state| {
        if !state.on || state.loaded.is_some() {
            return;
        }
        let records = records.and_then(|registry| registry.get("plugins")).and_then(Value::as_object).cloned().unwrap_or_default();
        let enabled = crate::skills::enabled_plugins(&state.cwd);
        state.loaded = Some(Loaded { plugins: plugins.map(|(id, root)| (id.to_string(), root.to_path_buf())).collect(), records, enabled });
    });
}

pub(crate) fn reloaded() {
    with(|state| state.loaded = None);
}

pub(crate) fn installed_here(id: &str, record: &Value) {
    let key = key_of(id, record);
    with(|state| {
        state.settled.insert(key.clone());
        state.joined.insert(key);
    });
}

pub(crate) fn ahead_of_turn() {
    let pending = with(|state| {
        state.past_start |= open_to_sandbox();
        if !state.on || state.past_start {
            return false;
        }
        let Some(loaded) = state.loaded.as_ref() else { return false };
        !installed_since(&read_installed(), loaded, &state.cwd, time_origin_ms()).is_empty()
    });
    if pending {
        look(true);
    }
    with(|state| state.past_start = true);
}

fn look(auto: bool) {
    let ready = with(|state| {
        let busy = !auto && (crate::plugin_watch::turn_running() || !state.past_start && !state.interactive);
        state.on && gate_on() && !busy
    });
    if !ready {
        return;
    }
    let list = read_installed();
    let cwd = with(|state| state.cwd.clone());
    // The settings' `enabledPlugins` only matter to a record installed since
    // the plugins loaded: a look with none (every idle look) reads no
    // settings.
    let origin = time_origin_ms();
    let any_fresh = with(|state| state.loaded.as_ref().is_some_and(|loaded| !installed_since(&list, loaded, &state.cwd, origin).is_empty()));
    let enabled = if any_fresh { crate::skills::enabled_plugins(&cwd) } else { Map::new() };
    let scopes = with(|state| {
        state.past_start |= open_to_sandbox();
        match state.loaded.as_ref() {
            Some(loaded) if !state.past_start => unannounced_scopes(&list, loaded, &state.cwd, origin),
            _ => Vec::new(),
        }
    });
    let blocked: Vec<String> = scopes.into_iter().filter(|scope| settings_change_blocked(scope, &cwd)).collect();
    let org_pending = org_settings_pending();
    let decided = with(|state| {
        state.past_start |= open_to_sandbox();
        let Some(loaded) = state.loaded.as_ref() else { return Decision::Nothing };
        let (group, updates) = plan(&list, loaded, &enabled, &state.cwd, origin, &blocked);
        let decision = decide(state, &group, &updates, org_pending);
        state.past_start |= !auto;
        decision
    });
    let ids = match decided {
        Decision::Nothing => return,
        Decision::AwaitOrg(ids) => {
            crate::plugin_watch::tell(LINE_PLUGIN, &org_pending_line(&ids), crate::plugin_watch::Repeat::Once);
            return;
        }
        Decision::Load(ids) => ids,
    };
    // The plugins load again, as /reload-plugins loads them.
    crate::localcmd::refresh_plugins(&cwd);
    let active: Vec<String> = {
        let loaded: HashSet<String> = crate::skills::installed_plugins_with_ids(&cwd).into_iter().map(|(_, _, id)| id).collect();
        ids.into_iter().filter(|id| loaded.contains(id)).collect()
    };
    if !active.is_empty() {
        crate::plugin_watch::tell(LINE_PLUGIN, &format!("{} installed and active.", active.join(", ")), crate::plugin_watch::Repeat::Again);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN: i64 = 1_800_000_000_000;

    fn record(scope: &str, path: &str, at: &str) -> Value {
        json!({ "scope": scope, "installPath": path, "version": "1", "installedAt": at })
    }

    fn at(ms: i64) -> String {
        chrono::DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn loaded() -> Loaded {
        let mut records = Map::new();
        records.insert("lint@mkt".into(), json!([record("user", "/c/lint/1", &at(ORIGIN - 5_000))]));
        records.insert("off@mkt".into(), json!([record("user", "/c/off/1", &at(ORIGIN - 9_000))]));
        let enabled: Map<String, Value> = serde_json::from_value(json!({ "lint@mkt": true })).unwrap();
        Loaded { plugins: vec![("lint@mkt".into(), PathBuf::from("/c/lint/1"))], records, enabled }
    }

    #[test]
    fn a_plugin_installed_after_the_plugins_loaded_is_held_but_not_one_that_was_there() {
        let cwd = Path::new("/work");
        let loaded = loaded();
        assert!(fresh(&loaded, "fmt@mkt", &record("user", "/c/fmt/1", &at(ORIGIN + 10)), cwd, ORIGIN));
        assert!(!fresh(&loaded, "off@mkt", &record("user", "/c/off/1", &at(ORIGIN - 9_000)), cwd, ORIGIN));
        assert!(!fresh(&loaded, "lint@mkt", &record("user", "/c/lint/2", &at(ORIGIN + 10)), cwd, ORIGIN));
        assert!(!fresh(&loaded, "fmt@mkt", &record("managed", "/c/fmt/1", &at(ORIGIN + 10)), cwd, ORIGIN));
        let elsewhere = json!({ "scope": "project", "projectPath": "/other", "installPath": "/c/fmt/1", "installedAt": at(ORIGIN + 10) });
        assert!(!fresh(&loaded, "fmt@mkt", &elsewhere, cwd, ORIGIN));
        let here = json!({ "scope": "project", "projectPath": "/work", "installPath": "/c/fmt/1", "installedAt": at(ORIGIN + 10) });
        assert!(fresh(&loaded, "fmt@mkt", &here, cwd, ORIGIN));
        assert!(fresh(&loaded, "late@mkt", &record("user", "/c/late/1", &at(ORIGIN - 1)), cwd, ORIGIN));
    }

    #[test]
    fn only_plugins_settings_turn_on_are_offered_and_updates_ride_along() {
        let cwd = Path::new("/work");
        let loaded = loaded();
        let mut list = loaded.records.clone();
        list.insert("fmt@mkt".into(), json!([record("user", "/c/fmt/1", &at(ORIGIN + 10))]));
        list.insert("quiet@mkt".into(), json!([record("user", "/c/quiet/1", &at(ORIGIN + 20))]));
        list.insert("lint@mkt".into(), json!([record("user", "/c/lint/1", &at(ORIGIN - 5_000)), record("project", "/c/lint/2", &at(ORIGIN + 30))]));
        let enabled: Map<String, Value> = serde_json::from_value(json!({ "fmt@mkt": true, "quiet@mkt": false, "lint@mkt": true })).unwrap();
        let (group, updates) = plan(&list, &loaded, &enabled, cwd, ORIGIN, &[]);
        assert_eq!(unique_ids(&group), vec!["fmt@mkt".to_string()]);
        assert_eq!(group[0].key, key_of("fmt@mkt", &record("user", "/c/fmt/1", &at(ORIGIN + 10))));
        assert_eq!(unique_ids(&updates), vec!["lint@mkt".to_string()]);
    }

    #[test]
    fn installs_settings_did_not_turn_on_are_gated_and_a_blocked_scope_does_not_join() {
        let cwd = Path::new("/work");
        let loaded = loaded();
        let mut list = loaded.records.clone();
        list.insert("fmt@mkt".into(), json!([record("user", "/c/fmt/1", &at(ORIGIN + 10))]));
        list.insert("tidy@mkt".into(), json!([record("user", "/c/tidy/1", &at(ORIGIN + 15))]));
        let here = json!({ "scope": "local", "projectPath": "/work", "installPath": "/c/doc/1", "installedAt": at(ORIGIN + 20) });
        list.insert("doc@mkt".into(), json!([here]));
        assert_eq!(unannounced_scopes(&list, &loaded, cwd, ORIGIN), ["user", "local"]);
        let mut on = loaded.clone();
        on.enabled.insert("fmt@mkt".into(), json!(true));
        on.enabled.insert("tidy@mkt".into(), json!(true));
        assert_eq!(unannounced_scopes(&list, &on, cwd, ORIGIN), ["local"]);
        let enabled: Map<String, Value> = serde_json::from_value(json!({ "fmt@mkt": true, "tidy@mkt": true, "doc@mkt": true })).unwrap();
        let (group, _) = plan(&list, &loaded, &enabled, cwd, ORIGIN, &["user".to_string()]);
        assert_eq!(unique_ids(&group), vec!["doc@mkt".to_string()]);
    }

    fn candidate_of(id: &str, path: &str) -> Candidate {
        candidate(id, &record("user", path, &at(ORIGIN + 10)))
    }

    #[test]
    fn a_plugin_installed_by_another_process_loads_without_asking_and_only_once() {
        let mut state = State { past_start: true, ..State::default() };
        let group = vec![candidate_of("fmt@mkt", "/c/fmt/1"), candidate_of("fmt@mkt", "/c/fmt/2"), candidate_of("doc@mkt", "/c/doc/1")];
        assert_eq!(decide(&mut state, &group, &[], false), Decision::Load(vec!["fmt@mkt".into(), "doc@mkt".into()]));
        assert_eq!(decide(&mut state, &group, &[], false), Decision::Nothing, "a settled install is not loaded again");
        let more = vec![candidate_of("fmt@mkt", "/c/fmt/1"), candidate_of("tidy@mkt", "/c/tidy/1")];
        assert_eq!(decide(&mut state, &more, &[], false), Decision::Load(vec!["fmt@mkt".into(), "tidy@mkt".into()]));
    }

    #[test]
    fn an_install_waits_for_the_organizations_settings_and_says_so_once() {
        let mut state = State { past_start: true, ..State::default() };
        let group = vec![candidate_of("fmt@mkt", "/c/fmt/1")];
        assert_eq!(decide(&mut state, &group, &[], true), Decision::AwaitOrg(vec!["fmt@mkt".into()]));
        assert_eq!(decide(&mut state, &group, &[], true), Decision::Nothing, "the line is told once");
        assert_eq!(decide(&mut state, &group, &[], false), Decision::Load(vec!["fmt@mkt".into()]), "it loads once the settings are fetched");
        assert_eq!(org_pending_line(&["fmt@mkt".into(), "doc@mkt".into()]), "fmt@mkt, doc@mkt installed. It loads once your organization's settings are fetched.");
    }

    #[test]
    fn before_the_first_turn_an_update_alongside_an_install_waits_for_reload_plugins() {
        let mut state = State::default();
        let group = vec![candidate_of("fmt@mkt", "/c/fmt/1")];
        let updates = vec![candidate_of("lint@mkt", "/c/lint/2")];
        assert_eq!(decide(&mut state, &group, &updates, false), Decision::Nothing);
        assert!(state.settled.contains(&group[0].key), "the install is settled, so the next look does not repeat it");
    }
}
