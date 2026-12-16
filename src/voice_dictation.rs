use serde_json::{json, Value};

use crate::env_registry::Getter;
use crate::sdk_control::ControlError;

const MAX_LANGUAGE: usize = 64;
const MAX_CHUNK_BYTES: usize = 64_000;

pub fn answer(request: &serde_json::Map<String, Value>, local_stdio: bool, get: Getter<'_>) -> Result<Value, ControlError> {
    if !vscode_owned(get) {
        return Err(ControlError::unsupported("dictate"));
    }
    if !local_stdio {
        return Err(ControlError::coded("dictate is not available on this connection", "unavailable_on_connection"));
    }
    match request.get("op").and_then(Value::as_str) {
        Some("cancel") => Ok(json!({ "status": "ok", "text": "", "interim": "", "done": true })),
        Some("start") => start(request, get),
        Some("audio") => {
            let pcm = request.get("pcm").and_then(Value::as_str).unwrap_or("");
            if !valid_pcm(pcm) {
                return Err(ControlError::new(format!("dictate: pcm must be base64 that decodes to 1 to {MAX_CHUNK_BYTES} bytes")));
            }
            Ok(not_started())
        }
        Some("stop") => Ok(not_started()),
        _ => Err(ControlError::new("dictate: op must be start, audio, stop or cancel")),
    }
}

fn start(request: &serde_json::Map<String, Value>, get: Getter<'_>) -> Result<Value, ControlError> {
    if let Some(language) = request.get("language") {
        if !language.as_str().is_some_and(|text| text.encode_utf16().count() <= MAX_LANGUAGE) {
            return Err(ControlError::new(format!("dictate: language must be a string of at most {MAX_LANGUAGE} characters")));
        }
    }
    if let Some(seconds) = request.get("max_seconds") {
        if !seconds.as_f64().is_some_and(|seconds| seconds > 0.0) {
            return Err(ControlError::new("dictate: max_seconds must be a number above 0"));
        }
    }
    let reason = if started_by_session(get) { Some("started_by_session") } else { unavailable_reason(get) };
    match reason {
        Some(reason) => Ok(json!({ "status": "unavailable", "reason": reason, "text": "" })),
        None => Err(ControlError::unsupported("dictate")),
    }
}

fn unavailable_reason(get: Getter<'_>) -> Option<&'static str> {
    if !crate::mcp_login::first_party_provider() {
        return Some("provider");
    }
    if crate::env_registry::js_truthy_in(get, "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC") {
        return Some("nonessential_traffic");
    }
    if !crate::policy_limits::allowed("allow_voice_mode") || managed_voice_off() {
        return Some("policy");
    }
    if crate::env_registry::env_bool_in(get, "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")
        && crate::env_registry::env_str_in(get, "CLAUDE_CODE_HOST_AUTH_ENV_VAR").is_some()
    {
        return Some("launcher_started");
    }
    if crate::oauth::load().is_none() {
        return Some("not_signed_in");
    }
    None
}

fn managed_voice_off() -> bool {
    let Some(policy) = crate::managed_settings::resolve() else { return false };
    policy
        .get("voice")
        .and_then(|voice| voice.get("enabled"))
        .and_then(Value::as_bool)
        .or_else(|| policy.get("voiceEnabled").and_then(Value::as_bool))
        == Some(false)
}

fn started_by_session(get: Getter<'_>) -> bool {
    if crate::env_registry::env_bool_in(get, "CLAUDE_CODE_CHILD_SESSION") {
        return true;
    }
    crate::env_registry::env_str_in(get, "CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS").unwrap_or_default().split(',').map(str::trim).any(|id| {
        !id.is_empty() && id != "saved" && !id.strip_prefix("clear:").is_some_and(|rest| uuid::Uuid::parse_str(rest).is_ok())
    })
}

fn vscode_owned(get: Getter<'_>) -> bool {
    crate::env_registry::env_str_in(get, "CLAUDE_CODE_ENTRYPOINT").as_deref() == Some("claude-vscode")
        && !crate::env_registry::env_bool_in(get, "CLAUDE_CODE_CHILD_SESSION")
        && !crate::env_registry::js_truthy_in(get, "CLAUDECODE")
}

fn valid_pcm(pcm: &str) -> bool {
    let body = pcm.trim_end_matches('=');
    !pcm.is_empty()
        && pcm.len() <= 4 * MAX_CHUNK_BYTES.div_ceil(3)
        && pcm.len() - body.len() <= 2
        && body.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
}

fn not_started() -> Value {
    json!({ "status": "unavailable", "reason": "not_started", "text": "" })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(body: Value) -> serde_json::Map<String, Value> {
        body.as_object().unwrap().clone()
    }

    fn run(body: Value, env: &[(&str, &str)]) -> Result<Value, String> {
        let get = |name: &str| env.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string());
        answer(&request(body), true, &get).map_err(|error| error.to_string())
    }

    const VSCODE: (&str, &str) = ("CLAUDE_CODE_ENTRYPOINT", "claude-vscode");

    #[test]
    fn a_start_under_essential_traffic_is_unavailable() {
        let start = json!({ "subtype": "dictate", "op": "start", "language": "en" });
        let nonessential = ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "0");
        assert_eq!(
            run(start.clone(), &[VSCODE, nonessential]),
            Ok(json!({ "status": "unavailable", "reason": "nonessential_traffic", "text": "" }))
        );
        assert_eq!(
            run(start.clone(), &[VSCODE, nonessential, ("CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS", "saved, 4f1c2a9e-0000-4000-8000-000000000000")]),
            Ok(json!({ "status": "unavailable", "reason": "started_by_session", "text": "" }))
        );
        assert_eq!(
            run(start.clone(), &[VSCODE, nonessential, ("CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS", "saved,clear:4f1c2a9e-0000-4000-8000-000000000000")]),
            Ok(json!({ "status": "unavailable", "reason": "nonessential_traffic", "text": "" }))
        );
        assert_eq!(
            run(json!({ "op": "start", "language": "x".repeat(65) }), &[VSCODE]),
            Err("dictate: language must be a string of at most 64 characters".into())
        );
        assert_eq!(run(json!({ "op": "start", "max_seconds": 0 }), &[VSCODE]), Err("dictate: max_seconds must be a number above 0".into()));
    }

    #[test]
    fn dictate_ops_without_an_open_dictation() {
        assert_eq!(run(json!({ "op": "cancel" }), &[VSCODE]), Ok(json!({ "status": "ok", "text": "", "interim": "", "done": true })));
        assert_eq!(run(json!({ "op": "audio", "pcm": "AAEC" }), &[VSCODE]), Ok(not_started()));
        assert_eq!(run(json!({ "op": "stop" }), &[VSCODE]), Ok(not_started()));
        assert_eq!(
            run(json!({ "op": "audio", "pcm": "not base64!" }), &[VSCODE]),
            Err("dictate: pcm must be base64 that decodes to 1 to 64000 bytes".into())
        );
        assert_eq!(run(json!({ "op": "pause" }), &[VSCODE]), Err("dictate: op must be start, audio, stop or cancel".into()));
        assert_eq!(run(json!({ "op": "cancel" }), &[]), Err("Unsupported control request subtype: dictate".into()));
        assert_eq!(run(json!({ "op": "cancel" }), &[VSCODE, ("CLAUDECODE", "1")]), Err("Unsupported control request subtype: dictate".into()));
    }
}
