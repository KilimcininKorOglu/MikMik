use std::sync::Mutex;

use serde_json::{json, Value};

use crate::tools::Runtime;

const MAX_BYTES: usize = 4096;
const BEL: char = '\u{7}';
const ESC: char = '\u{1b}';

#[derive(Default)]
struct Pending {
    initial_user_message: Option<String>,
    session_title: Option<String>,
}

static PENDING: Mutex<Pending> = Mutex::new(Pending { initial_user_message: None, session_title: None });

fn pending() -> std::sync::MutexGuard<'static, Pending> {
    PENDING.lock().unwrap_or_else(|poison| poison.into_inner())
}

pub fn hold_start(initial_user_message: Option<String>, session_title: Option<String>) {
    let mut held = pending();
    held.initial_user_message = initial_user_message;
    held.session_title = session_title;
}

pub fn hold_compact(initial_user_message: Option<String>) {
    let mut held = pending();
    if initial_user_message.is_some() {
        held.initial_user_message = initial_user_message;
    }
    held.session_title = None;
}

pub fn take_initial_user_message() -> Option<String> {
    pending().initial_user_message.take()
}

pub fn take_session_title() -> Option<String> {
    pending().session_title.take()
}

fn printable(text: &str) -> String {
    text.chars().filter(|c| !(*c < ' ' || *c == '\u{7f}' || ('\u{80}'..='\u{9f}').contains(c))).collect()
}

fn osc9_allowed(payload: &str) -> bool {
    static PROGRESS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^4;[0-4](;(100|\d{1,2})?)?$").unwrap());
    static NUMBER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[\s\u{180e}\u{200b}]*[+-]?\p{Nd}").unwrap());
    PROGRESS.is_match(payload) || !NUMBER.is_match(payload)
}

pub fn sanitize(text: &str) -> Option<String> {
    if text.is_empty() || text.len() > MAX_BYTES {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut at = 0;
    while at < chars.len() {
        if chars[at] == BEL {
            out.push(BEL);
            at += 1;
            continue;
        }
        if chars[at] != ESC || chars.get(at + 1) != Some(&']') {
            return None;
        }
        let mut scan = at + 2;
        let (end, closer) = loop {
            match (chars.get(scan), chars.get(scan + 1)) {
                (Some(&BEL), _) => break (scan, 1),
                (Some(&ESC), Some(&'\\')) => break (scan, 2),
                (Some(&ESC), _) | (None, _) => return None,
                _ => scan += 1,
            }
        };
        let body: String = chars[at + 2..end].iter().collect();
        let (code, payload) = body.split_once(';').unwrap_or((body.as_str(), ""));
        if code.is_empty() || !code.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let code: u64 = code.parse().ok()?;
        if ![0, 1, 2, 9, 99, 777].contains(&code) {
            return None;
        }
        let payload = printable(payload);
        if code == 9 && !osc9_allowed(&payload) {
            return None;
        }
        out.push_str(&format!("{ESC}]{code};{payload}{BEL}"));
        at = end + closer;
    }
    Some(out)
}

pub fn terminal_sequence(answer: &Value, event: &str, hook_name: &str) {
    let Some(text) = answer.get("terminalSequence").and_then(Value::as_str).filter(|text| !text.is_empty()) else { return };
    match sanitize(text) {
        Some(sequence) => write_terminal(&sequence),
        None => crate::skills::debug_log_line(&format!(
            "Hook {event} ({hook_name}) returned a terminalSequence that was rejected by the allowlist (only OSC 0/1/2/9/99/777 and BEL are permitted, and OSC 9 bodies may not begin with a digit unless in the 9;4 progress form)"
        )),
    }
}

fn write_terminal(sequence: &str) {
    if !crate::transcript::interactive() {
        return;
    }
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(sequence.as_bytes());
    let _ = out.flush();
}

pub fn apply_title(rt: &Runtime, title: &str) -> bool {
    let cleaned = crate::session_title::clean(title);
    if cleaned.is_empty() {
        return false;
    }
    let Ok(mut guard) = rt.session.lock() else { return false };
    let Some(session) = guard.as_mut() else { return false };
    if session.titles().custom.as_deref() == Some(cleaned.as_str()) {
        return false;
    }
    crate::skills::debug_log_line(&format!("Hook sessionTitle cached ({} chars)", cleaned.chars().count()));
    session.set_custom_title(&cleaned);
    true
}

/// The model a hook's turn runs on, named as the turn names it (`[1m]`
/// included): a subagent's own model, or the main thread's after plan mode
/// has picked its model for the turn.
fn turn_model(rt: &Runtime) -> String {
    let model = rt.model.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
    if rt.depth > 0 { model } else { crate::plan_model::for_main(rt, &model) }
}

/// The `model` and `context_window` of a hook input that fires inside a turn
/// (PreToolUse, PostToolUse, PermissionRequest, Stop, SubagentStop and the
/// like). Both stay out while the turn's model is unknown.
pub fn insert_turn_model(input: &mut serde_json::Map<String, Value>, rt: &Runtime) {
    let model = turn_model(rt);
    if model.is_empty() {
        return;
    }
    let size = crate::config::context_window(&model);
    input.insert("model".into(), json!(model));
    input.insert("context_window".into(), json!({"context_window_size": size}));
}

pub fn title_frame(session_id: &str, title: &str) -> Value {
    json!({
        "type": "system",
        "subtype": "session_title_changed",
        "title": crate::session_title::clean(title),
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": session_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_title_and_notification_sequences_pass() {
        assert_eq!(sanitize("\u{1b}]0;hi\u{7}").as_deref(), Some("\u{1b}]0;hi\u{7}"));
        assert_eq!(sanitize("\u{1b}]2;a\u{1b}\\").as_deref(), Some("\u{1b}]2;a\u{7}"));
        assert_eq!(sanitize("\u{7}").as_deref(), Some("\u{7}"));
        assert_eq!(sanitize("\u{1b}]52;c;AAAA\u{7}"), None);
        assert_eq!(sanitize("\u{1b}[31m"), None);
        assert_eq!(sanitize("plain"), None);
        assert_eq!(sanitize(""), None);
    }

    #[test]
    fn an_osc9_body_that_starts_like_a_number_needs_the_progress_form() {
        assert!(sanitize("\u{1b}]9;4;1;50\u{7}").is_some());
        assert!(sanitize("\u{1b}]9;5 done\u{7}").is_none());
        assert!(sanitize("\u{1b}]9;done\u{7}").is_some());
    }

    #[test]
    fn control_characters_leave_the_payload() {
        assert_eq!(sanitize("\u{1b}]0;a\u{1}b\u{7}").as_deref(), Some("\u{1b}]0;ab\u{7}"));
    }

    fn keys(payload: &Value) -> Vec<&str> {
        payload.as_object().unwrap().keys().map(String::as_str).collect()
    }

    #[test]
    fn a_turn_hook_names_its_model_and_window_after_its_effort() {
        let rt = Runtime::for_test(&std::env::temp_dir());
        *rt.model.lock().unwrap() = "claude-opus-4-6[1m]".into();
        let payload = crate::agent::hook_payload(&rt, "PreToolUse", None, Some("high"), vec![("tool_name", json!("Bash"))]);
        assert_eq!(payload["model"], "claude-opus-4-6[1m]");
        assert_eq!(payload["context_window"], json!({"context_window_size": 1_000_000}));
        let order = keys(&payload);
        let at = |key: &str| order.iter().position(|name| *name == key).unwrap();
        assert!(at("effort") < at("model") && at("model") < at("context_window") && at("context_window") < at("hook_event_name"), "{order:?}");

        let outside = crate::agent::hook_payload(&rt, "UserPromptSubmit", Some("p"), None, vec![("prompt", json!("hi"))]);
        assert!(outside.get("model").is_none() && outside.get("context_window").is_none(), "{outside}");
    }

    #[test]
    fn a_subagent_hook_names_the_subagents_own_model() {
        let rt = Runtime::for_test_session(&std::env::temp_dir());
        *rt.model.lock().unwrap() = "claude-opus-4-6[1m]".into();
        let scope = rt.api.request_scope().unwrap();
        let sub = Runtime::clone_for_subagent(&rt, "claude-haiku-4-5".into(), "agent-hook-model".into(), &scope, false).unwrap();
        let payload = crate::agent::hook_payload(&sub, "SubagentStop", None, Some("high"), vec![("stop_hook_active", json!(false))]);
        assert_eq!(payload["agent_id"], "agent-hook-model");
        assert_eq!(payload["model"], "claude-haiku-4-5");
        assert_eq!(payload["context_window"], json!({"context_window_size": 200_000}));
        let main = crate::agent::hook_payload(&rt, "Stop", None, Some("high"), vec![("stop_hook_active", json!(false))]);
        assert_eq!((main["model"].as_str(), main.get("agent_id")), (Some("claude-opus-4-6[1m]"), None));
    }
}
