use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

const MODES: [&str; 6] = ["acceptEdits", "auto", "bypassPermissions", "default", "dontAsk", "plan"];
const RUNNER_MODES: [&str; 4] = ["acceptEdits", "plan", "default", "auto"];
const PROVIDER_SWITCHES: [&str; 6] = [
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_VERTEX",
];

pub(super) fn source_dir(env: impl Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(dir) = env("SELF_HOSTED_RUNNER_HOST_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = crate::env_registry::env_str("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    crate::platform::home_dir().unwrap_or_default().join(".claude")
}

pub(super) fn managed_route(env: &mut std::collections::BTreeMap<String, String>, managed: &Map<String, Value>) {
    let settings = managed.get("env").and_then(Value::as_object);
    let mut routed = false;
    for key in PROVIDER_SWITCHES.into_iter().chain(["CLAUDE_CODE_USE_GATEWAY", "ANTHROPIC_BASE_URL"]) {
        let Some(value) = settings.and_then(|settings| settings.get(key)).and_then(Value::as_str) else { continue };
        if value.contains('\0') {
            continue;
        }
        routed |= if key == "ANTHROPIC_BASE_URL" { !value.is_empty() && !anthropic_url(value) } else { crate::env_registry::parse_bool(Some(value)) };
        env.insert(key.to_string(), value.to_owned());
    }
    // The child reads the managed helper from policy itself. Never put the
    // command in argv or let the inference token take precedence over it.
    if routed || managed.get("apiKeyHelper").and_then(Value::as_str).is_some_and(|command| !command.is_empty()) {
        env.remove("CLAUDE_CODE_OAUTH_TOKEN");
        env.remove("CLAUDE_CODE_OAUTH_SCOPES");
    }
}

fn mode(value: Option<&Value>) -> Option<&'static str> {
    let text = value?.as_str()?;
    let text = if text == "manual" { "default" } else { text };
    MODES.iter().copied().find(|mode| *mode == text)
}

pub(super) fn ignored_mode_warning(dir: &Path, settings: &Map<String, Value>) -> Option<String> {
    let wanted = settings.get("permissions").and_then(Value::as_object).and_then(|permissions| mode(permissions.get("defaultMode")))?;
    if RUNNER_MODES.contains(&wanted) {
        return None;
    }
    // `Intl.ListFormat("en", { type: "disjunction" })`.
    let quoted: Vec<String> = RUNNER_MODES.iter().map(|mode| format!("\"{mode}\"")).collect();
    let (last, rest) = quoted.split_last()?;
    let listed = format!("{}, or {last}", rest.join(", "));
    Some(format!(
        "permissions.defaultMode \"{wanted}\" in {} is ignored: sessions on a self-hosted runner accept only {listed} from that file. To allow or deny tools without a prompt, list them under permissions.allow or permissions.deny, then restart the runner. See \"Permissions and tool approval\" in the self-hosted environments documentation.",
        dir.join("settings.json").display()
    ))
}

fn disables_auto_mode(settings: &Map<String, Value>) -> bool {
    settings.get("disableAutoMode").and_then(Value::as_str) == Some("disable")
        || settings.get("permissions").and_then(|permissions| permissions.get("disableAutoMode")).and_then(Value::as_str) == Some("disable")
}

fn anthropic_url(url: &str) -> bool {
    url == "https://api.anthropic.com" || reqwest::Url::parse(url).is_ok_and(|url| url.host_str() == Some("api.anthropic.com") && url.port().is_none())
}

fn third_party(env: &Map<String, Value>) -> bool {
    use crate::env_registry::{env_bool, env_bool_in, env_str, env_tri_in};
    let get = |name: &str| -> Option<String> {
        match env.get(name)? {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            Value::Bool(flag) => Some(flag.to_string()),
            _ => None,
        }
    };
    if crate::tips::provider() != "firstParty" || env_bool("CLAUDE_CODE_USE_GATEWAY") || env_str("ANTHROPIC_UNIX_SOCKET").is_some() {
        return true;
    }
    let switched = PROVIDER_SWITCHES.iter().any(|name| env_bool_in(&get, name));
    let foreign_url = get("ANTHROPIC_BASE_URL").filter(|url| !url.is_empty()).is_some_and(|url| {
        // `clientDataUrl.assumesFirstPartyBaseUrl` is false until the server says otherwise.
        !env_tri_in(&get, "_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL").unwrap_or(false) && !anthropic_url(&url)
    });
    switched || foreign_url || env_bool_in(&get, "CLAUDE_CODE_USE_GATEWAY") || get("ANTHROPIC_UNIX_SOCKET").is_some_and(|socket| !socket.is_empty())
}

pub(super) fn host_reports(host: &Map<String, Value>, managed: Option<&Map<String, Value>>) -> Vec<(&'static str, String)> {
    let mut env = host.get("env").and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(managed_env) = managed.and_then(|managed| managed.get("env")).and_then(Value::as_object) {
        env.extend(managed_env.clone());
    }
    let wanted = match managed.and_then(|managed| managed.get("permissions")).and_then(|permissions| permissions.get("defaultMode")).filter(|value| !value.is_null()) {
        Some(value) => mode(Some(value)),
        None => host.get("permissions").and_then(Value::as_object).and_then(|permissions| mode(permissions.get("defaultMode"))),
    };
    let mut reports = Vec::new();
    if third_party(&env) {
        reports.push(("third_party_provider", "true".to_string()));
    }
    if let Some(wanted @ ("plan" | "acceptEdits")) = wanted {
        reports.push(("host_default_mode", wanted.to_string()));
    }
    if managed.is_some_and(disables_auto_mode) {
        reports.push(("managed_disables_auto_mode", "true".to_string()));
    }
    reports
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn a_host_default_mode_sessions_ignore_is_warned_about() {
        let dir = Path::new("/srv/claude");
        let warned = ignored_mode_warning(dir, &object(json!({ "permissions": { "defaultMode": "bypassPermissions" } }))).unwrap();
        assert_eq!(
            warned,
            "permissions.defaultMode \"bypassPermissions\" in /srv/claude/settings.json is ignored: sessions on a self-hosted runner accept only \"acceptEdits\", \"plan\", \"default\", or \"auto\" from that file. To allow or deny tools without a prompt, list them under permissions.allow or permissions.deny, then restart the runner. See \"Permissions and tool approval\" in the self-hosted environments documentation."
        );
        assert!(ignored_mode_warning(dir, &object(json!({ "permissions": { "defaultMode": "dontAsk" } }))).is_some());
        for taken in ["plan", "manual", "auto", "acceptEdits", "nonsense"] {
            assert_eq!(ignored_mode_warning(dir, &object(json!({ "permissions": { "defaultMode": taken } }))), None, "{taken}");
        }
        assert_eq!(ignored_mode_warning(dir, &object(json!({ "defaultMode": "dontAsk" }))), None);
    }

    #[test]
    fn host_reports_name_the_default_mode_and_a_managed_auto_mode_switch() {
        let host = object(json!({ "permissions": { "defaultMode": "plan" } }));
        assert_eq!(host_reports(&host, None), vec![("host_default_mode", "plan".to_string())]);
        let managed = object(json!({ "permissions": { "defaultMode": "acceptEdits", "disableAutoMode": "disable" } }));
        assert_eq!(host_reports(&host, Some(&managed)), vec![("host_default_mode", "acceptEdits".to_string()), ("managed_disables_auto_mode", "true".to_string())]);
        let managed = object(json!({ "permissions": { "defaultMode": "default" }, "disableAutoMode": "disable" }));
        assert_eq!(host_reports(&host, Some(&managed)), vec![("managed_disables_auto_mode", "true".to_string())]);
        assert!(host_reports(&object(json!({ "permissions": { "defaultMode": "bypassPermissions" } })), None).is_empty());
    }

    #[test]
    fn managed_provider_and_sign_in_do_not_inherit_session_inference_credentials() {
        for policy in [json!({"env":{"CLAUDE_CODE_USE_BEDROCK":"1","PATH":"untrusted"}}), json!({"apiKeyHelper":"get-key"})] {
            let mut env = std::collections::BTreeMap::from([("CLAUDE_CODE_OAUTH_TOKEN".into(), "inference".into()), ("CLAUDE_CODE_SESSION_ACCESS_TOKEN".into(), "session".into())]);
            managed_route(&mut env, policy.as_object().unwrap());
            assert!(!env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
            assert_eq!(env["CLAUDE_CODE_SESSION_ACCESS_TOKEN"], "session");
            assert_eq!(env.get("CLAUDE_CODE_USE_BEDROCK").is_some(), policy.get("env").is_some());
            assert!(!env.contains_key("PATH"));
        }
    }

    #[test]
    fn a_host_env_naming_another_provider_is_reported() {
        let reports = |env: Value| host_reports(&object(json!({ "env": env })), None);
        assert_eq!(reports(json!({ "CLAUDE_CODE_USE_BEDROCK": "1" })), vec![("third_party_provider", "true".to_string())]);
        assert_eq!(reports(json!({ "CLAUDE_CODE_USE_VERTEX": true })), vec![("third_party_provider", "true".to_string())]);
        assert_eq!(reports(json!({ "ANTHROPIC_BASE_URL": "https://llm.example.com" })), vec![("third_party_provider", "true".to_string())]);
        assert!(reports(json!({ "ANTHROPIC_BASE_URL": "https://api.anthropic.com/" })).is_empty());
        assert!(reports(json!({ "ANTHROPIC_BASE_URL": "https://llm.example.com", "_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL": "1" })).is_empty());
        assert!(reports(json!({ "CLAUDE_CODE_USE_BEDROCK": "0" })).is_empty());
        let host = object(json!({ "env": { "CLAUDE_CODE_USE_BEDROCK": "1" } }));
        let managed = object(json!({ "env": { "CLAUDE_CODE_USE_BEDROCK": "0" } }));
        assert!(host_reports(&host, Some(&managed)).is_empty());
    }

    #[test]
    fn only_a_plain_settings_file_is_read() {
        let host_settings = |dir: &Path| super::super::host_snapshot::settings(super::super::host_snapshot::capture(dir, true, None, &super::super::start::Log::quiet()).as_ref());
        let dir = std::env::temp_dir().join(format!("runner-host-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::fs::write(dir.join("real/settings.json"), r#"{"permissions":{"defaultMode":"plan"}}"#).unwrap();
        assert_eq!(host_settings(&dir.join("real")).get("permissions"), Some(&json!({ "defaultMode": "plan" })));
        std::fs::create_dir_all(dir.join("linked")).unwrap();
        crate::platform::symlink(dir.join("real/settings.json"), dir.join("linked/settings.json")).unwrap();
        assert!(host_settings(&dir.join("linked")).is_empty());
        std::fs::create_dir_all(dir.join("broken")).unwrap();
        std::fs::write(dir.join("broken/settings.json"), "[1]").unwrap();
        assert!(host_settings(&dir.join("broken")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
