use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

struct State {
    errors: Option<Vec<Value>>,
    needs_refresh: bool,
    needs_refresh_to_load: bool,
}

static STATE: Mutex<State> = Mutex::new(State { errors: None, needs_refresh: false, needs_refresh_to_load: false });

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(&mut STATE.lock().unwrap_or_else(|error| error.into_inner()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refresh {
    Changed,
    NotLoaded,
}

pub(crate) fn mark_needs_refresh(kind: Refresh) {
    with(|state| {
        state.needs_refresh = true;
        if kind == Refresh::NotLoaded {
            state.needs_refresh_to_load = true;
        }
    });
}

pub(crate) fn needs_refresh() -> bool {
    with(|state| state.needs_refresh)
}

pub(crate) fn needs_refresh_to_load() -> bool {
    with(|state| state.needs_refresh_to_load)
}

static MENU_REVISION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn menu_revision() -> u64 {
    MENU_REVISION.load(Ordering::Acquire)
}

pub(crate) fn apply_refresh(cwd: &Path) {
    let errors = load_errors(cwd);
    with(|state| {
        state.errors = Some(errors);
        state.needs_refresh = false;
        state.needs_refresh_to_load = false;
    });
    MENU_REVISION.fetch_add(1, Ordering::Release);
}

pub(crate) fn errors(cwd: &Path) -> Vec<Value> {
    if let Some(errors) = with(|state| state.errors.clone()) {
        return errors;
    }
    let errors = load_errors(cwd);
    with(|state| state.errors.get_or_insert(errors).clone())
}

pub(crate) fn remove_errors_of(ids: &[String]) {
    with(|state| {
        if let Some(errors) = state.errors.as_mut() {
            errors.retain(|error| !ids.iter().any(|id| text(error, "source") == Some(id.as_str())));
        }
    });
}

pub(crate) fn remove_marketplace_errors(name: &str) {
    with(|state| {
        if let Some(errors) = state.errors.as_mut() {
            errors.retain(|error| text(error, "marketplace") != Some(name));
        }
    });
}

fn text<'a>(error: &'a Value, key: &str) -> Option<&'a str> {
    error.get(key).and_then(Value::as_str)
}

fn marketplace(source: &str) -> Option<&str> {
    source.rsplit_once('@').map(|(_, market)| market).filter(|market| !market.is_empty())
}

pub(crate) fn belongs(error: &Value, source: &str, name: &str) -> bool {
    if error.get("orphan") == Some(&Value::Bool(true)) {
        return false;
    }
    let Some(from) = text(error, "source") else { return false };
    if from == source {
        return true;
    }
    text(error, "plugin") == Some(name) && marketplace(from).is_none_or(|market| Some(market) == marketplace(source))
}

fn version_gated(error: &Value) -> bool {
    match text(error, "type") {
        Some("engine-range-unsatisfied") => true,
        Some("dependency-unsatisfied") => error.get("needsOtherClaudeCodeVersion") == Some(&Value::Bool(true)),
        _ => false,
    }
}

pub(crate) fn counted(error: &Value) -> bool {
    !matches!(text(error, "type"), Some("autoupdate-deferred-entry-helper" | "autoupdate-disabled-by-policy" | "autoupdate-blocked-by-engine-range")) && !version_gated(error)
}

pub(crate) fn apply_healable(error: &Value) -> bool {
    let set = |key: &str| error.get(key) == Some(&Value::Bool(true));
    match text(error, "type") {
        Some("path-not-found") => error.get("plugin").is_none() && error.get("errno").is_some(),
        Some("plugin-not-installed") => set("seedHasOtherVersion") || set("registryReadFailed") || set("loadsOnFullLoad"),
        Some("generic-error") => !set("orphan") && !set("refused"),
        Some("marketplace-load-failed") => !set("untrustedReservedName") && !set("nameRefused") && !set("catalogLeavesClone") && error.get("directoryBlockedBy").is_none(),
        Some("marketplace-not-found") => error.get("registrationHidden").is_none_or(|hidden| hidden == "network-location"),
        Some("plugin-not-found") => !set("removedFromDirectory") || set("registryReadFailed"),
        _ if version_gated(error) => false,
        Some(kind) => matches!(
            kind,
            "plugin-cache-miss"
                | "manifest-parse-error"
                | "manifest-validation-error"
                | "git-auth-failed"
                | "plugin-repository-refused"
                | "git-timeout"
                | "network-error"
                | "dependency-unsatisfied"
                | "dependency-version-unsatisfied"
        ),
        None => false,
    }
}

pub(crate) fn apply_heals(error: &Value) -> bool {
    let set = |key: &str| error.get(key) == Some(&Value::Bool(true));
    apply_healable(error)
        && !(text(error, "type") == Some("plugin-not-installed") && !set("registryReadFailed") && !set("loadsOnFullLoad"))
        && !(text(error, "type") == Some("marketplace-not-found") && !set("registryReadFailed"))
        && text(error, "type") != Some("dependency-version-unsatisfied")
        && !(text(error, "type") == Some("dependency-unsatisfied") && text(error, "reason") != Some("not-found"))
}

pub(crate) fn load_errors(cwd: &Path) -> Vec<Value> {
    let mut errors = Vec::new();
    if let Ok(listing) = crate::plugin_list::listing(None, None, crate::config::bare_session()) {
        for row in &listing.rows {
            let Some(id) = row.get("id").and_then(Value::as_str) else { continue };
            let messages = row.get("errors").and_then(Value::as_array).into_iter().flatten();
            let details = row.get("errorDetails").and_then(Value::as_array).into_iter().flatten();
            for (message, detail) in messages.zip(details) {
                let mut error = detail.clone();
                if let Some(object) = error.as_object_mut() {
                    object.insert("source".into(), json!(id));
                    object.entry("plugin").or_insert_with(|| json!(id.rsplit_once('@').map_or(id, |(name, _)| name)));
                    object.insert("message".into(), message.clone());
                }
                errors.push(error);
            }
        }
    }
    for failure in crate::skills::inline_entries().filter_map(Result::err) {
        let mut error = failure;
        if let Some(object) = error.as_object_mut() {
            let source = object.get("plugin").cloned().unwrap_or(Value::Null);
            object.entry("source").or_insert(source);
        }
        errors.push(error);
    }
    for issue in crate::skills::skills_dir_lane(cwd).errors {
        let mut error = issue.detail;
        if let Some(object) = error.as_object_mut() {
            object.insert("source".into(), json!(issue.source));
            object.insert("message".into(), json!(issue.message));
        }
        errors.push(error);
    }
    errors
}

pub(crate) fn messages_of(cwd: &Path, source: &str, name: &str) -> Vec<String> {
    errors(cwd)
        .iter()
        .filter(|error| belongs(error, source, name) && counted(error))
        .map(|error| text(error, "message").unwrap_or_default().to_string())
        .collect()
}

pub(crate) fn counted_errors(cwd: &Path) -> usize {
    errors(cwd).iter().filter(|error| counted(error)).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugins_errors_are_its_own_and_counted_ones_leave_out_version_gates() {
        let mine = json!({"type": "generic-error", "source": "lint@acme", "message": "Plugin cache not found"});
        let named = json!({"type": "manifest-parse-error", "source": "lint@acme", "plugin": "lint"});
        let other_market = json!({"type": "generic-error", "source": "lint@other", "plugin": "lint"});
        let orphan = json!({"type": "generic-error", "source": "lint@acme", "orphan": true});
        assert!(belongs(&mine, "lint@acme", "lint"));
        assert!(belongs(&named, "lint@acme", "lint"));
        assert!(!belongs(&other_market, "lint@acme", "lint"));
        assert!(!belongs(&orphan, "lint@acme", "lint"));
        assert!(counted(&mine));
        assert!(!counted(&json!({"type": "engine-range-unsatisfied", "source": "lint@acme"})));
        assert!(!counted(&json!({"type": "autoupdate-disabled-by-policy", "source": "lint@acme"})));
        assert!(counted(&json!({"type": "dependency-unsatisfied", "source": "lint@acme"})));
        assert!(!counted(&json!({"type": "dependency-unsatisfied", "source": "lint@acme", "needsOtherClaudeCodeVersion": true})));
    }

    #[test]
    fn what_a_reload_may_heal() {
        assert!(apply_healable(&json!({"type": "generic-error"})));
        assert!(!apply_healable(&json!({"type": "generic-error", "orphan": true})));
        assert!(!apply_healable(&json!({"type": "hook-load-failed"})));
        assert!(apply_healable(&json!({"type": "marketplace-not-found"})));
        assert!(!apply_heals(&json!({"type": "marketplace-not-found"})));
        assert!(apply_heals(&json!({"type": "marketplace-not-found", "registryReadFailed": true})));
        assert!(apply_healable(&json!({"type": "dependency-version-unsatisfied"})));
        assert!(!apply_heals(&json!({"type": "dependency-version-unsatisfied"})));
        assert!(!apply_heals(&json!({"type": "dependency-unsatisfied", "reason": "disabled"})));
        assert!(apply_heals(&json!({"type": "dependency-unsatisfied", "reason": "not-found"})));
        assert!(!apply_healable(&json!({"type": "engine-range-unsatisfied"})));
    }

    #[test]
    fn marking_and_applying_a_refresh() {
        with(|state| {
            state.needs_refresh = false;
            state.needs_refresh_to_load = false;
        });
        mark_needs_refresh(Refresh::Changed);
        assert!(needs_refresh() && !needs_refresh_to_load());
        mark_needs_refresh(Refresh::NotLoaded);
        assert!(needs_refresh() && needs_refresh_to_load());
        remove_errors_of(&["lint@acme".to_string()]);
    }
}
