use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::hooks::HookEvent;
use crate::tools::Runtime;

#[derive(Debug, Clone)]
pub struct Origin {
    pub command_name: String,
    pub command_source: Option<&'static str>,
    pub invoked_by: &'static str,
}

static RUNTIME: Mutex<Option<Arc<Runtime>>> = Mutex::new(None);
static NOTICES: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn bind(rt: Arc<Runtime>) {
    *RUNTIME.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(rt);
}

fn runtime() -> Option<Arc<Runtime>> {
    RUNTIME.lock().unwrap_or_else(|poison| poison.into_inner()).clone()
}

pub fn take_frames(session_id: &str) -> Vec<Value> {
    let notices = std::mem::take(&mut *NOTICES.lock().unwrap_or_else(|poison| poison.into_inner()));
    let rt = runtime();
    notices
        .into_iter()
        .map(|text| {
            let row = rt.as_ref().and_then(|rt| {
                rt.session.lock().ok().and_then(|mut guard| {
                    guard.as_mut().map(|session| session.record_system(
                        vec![("subtype", json!("informational")), ("content", json!(text)), ("isMeta", json!(false))],
                        vec![("level", json!("warning")), ("tag", json!("skill_shell_hook"))],
                    ))
                })
            });
            json!({
                "type": "system",
                "subtype": "informational",
                "content": text,
                "level": "warning",
                "tag": "skill_shell_hook",
                "uuid": row.as_ref().and_then(|row| row.get("uuid").cloned()).unwrap_or_else(|| json!(uuid::Uuid::new_v4().to_string())),
                "session_id": session_id,
            })
        })
        .collect()
}

fn tell(text: String) {
    NOTICES.lock().unwrap_or_else(|poison| poison.into_inner()).push(text);
}

pub enum Verdict {
    Run,
    Blocked(String),
}

const ASKED: &str = "the hook asked for approval, which a skill can't wait for";
const CHANGED: &str = "the hook changed the command, which isn't supported here";
const PERMISSIONS: &str = "the hook asked to change permissions, which isn't supported here";
const NO_ANSWER: &str = "the hook didn't answer";
const COULDNT_RUN: &str = "the hook couldn't run";
const NOT_FOR_PROMPTS: &str = "prompt and agent hooks don't run on PreSkillShellCommand";
const SUFFIXES: [&str; 6] = [ASKED, CHANGED, PERMISSIONS, NO_ANSWER, COULDNT_RUN, NOT_FOR_PROMPTS];
const STOPPED: &str = "Operation stopped by hook";

pub(crate) fn is_stop(message: &str) -> bool {
    message.strip_prefix(STOPPED).is_some_and(|rest| rest.is_empty() || rest.starts_with(": "))
}

const NON_BLOCKING: &str = "Failed with non-blocking status code: ";

pub(crate) fn normalize(answer: Value) -> Value {
    let Value::Object(mut map) = answer else { return answer };
    let specific = map.remove("hookSpecificOutput");
    let named = |specific: &Value| specific.get("hookEventName").and_then(Value::as_str).map(str::to_string);
    let Some(specific) = specific else { return Value::Object(map) };
    let reason = |specific: &Value, map: &serde_json::Map<String, Value>| {
        specific.get("permissionDecisionReason").and_then(Value::as_str).filter(|text| !text.is_empty())
            .or_else(|| map.get("reason").and_then(Value::as_str))
            .map(str::to_string)
    };
    match named(&specific).as_deref() {
        Some("PreSkillShellCommand" | "PreToolUse") => {
            let why = reason(&specific, &map);
            match specific.get("permissionDecision").and_then(Value::as_str) {
                Some("deny") => {
                    map.insert("decision".into(), json!("block"));
                    if let Some(why) = why { map.insert("reason".into(), json!(why)); }
                }
                Some("ask" | "defer") => {
                    map.insert("decision".into(), json!("block"));
                    map.insert("reason".into(), json!(match why {
                        Some(why) if !why.is_empty() => format!("{why}; {ASKED}"),
                        _ => ASKED.to_string(),
                    }));
                }
                _ => {
                    if specific.get("updatedInput").is_some() && map.get("decision").and_then(Value::as_str) != Some("block") {
                        map.insert("decision".into(), json!("block"));
                        map.insert("reason".into(), json!(CHANGED));
                    }
                }
            }
        }
        Some("PermissionRequest") => {
            let decision = specific.get("decision").cloned().unwrap_or(Value::Null);
            if decision.get("behavior").and_then(Value::as_str) == Some("deny") {
                let why = decision.get("message").and_then(Value::as_str).filter(|text| !text.is_empty())
                    .map(str::to_string).or_else(|| map.get("reason").and_then(Value::as_str).map(str::to_string));
                if decision.get("interrupt") == Some(&Value::Bool(true)) {
                    if let Some(why) = &why { map.insert("stopReason".into(), json!(why)); }
                    map.insert("continue".into(), json!(false));
                }
                map.insert("decision".into(), json!("block"));
                if let Some(why) = why { map.insert("reason".into(), json!(why)); }
            } else if map.get("decision").and_then(Value::as_str) != Some("block") {
                if decision.get("updatedInput").is_some() {
                    map.insert("decision".into(), json!("block"));
                    map.insert("reason".into(), json!(CHANGED));
                } else if decision.get("updatedPermissions").and_then(Value::as_array).is_some_and(|list| !list.is_empty()) {
                    map.insert("decision".into(), json!("block"));
                    map.insert("reason".into(), json!(PERMISSIONS));
                }
            }
        }
        _ => {
            map.insert("hookSpecificOutput".into(), specific);
        }
    }
    Value::Object(map)
}

fn shown(text: &str, limit: usize) -> String {
    let plain = crate::policy_helpers::strip_ansi(text);
    let plain: String = plain.chars().filter(|c| !c.is_control() || matches!(c, '\t' | '\n')).collect();
    let mut folded = String::with_capacity(plain.len());
    let mut spaces = 0;
    for c in plain.chars() {
        if c == ' ' {
            spaces += 1;
            if spaces < 2 { folded.push(c); }
        } else {
            spaces = 0;
            folded.push(c);
        }
    }
    let folded = folded.trim().to_string();
    if folded.chars().count() <= limit {
        return folded;
    }
    let mut cut: String = folded.chars().take(limit.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

fn defang(text: &str) -> String {
    let text = text.replace("`!", "` !").replace("!`", "! `");
    static LINE_START: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?m)(^|\s)!").unwrap());
    LINE_START.replace_all(&text, "$1\\!").into_owned()
}

struct Answer {
    refusal: Option<String>,
    failure: Option<String>,
}

fn answer_of(run: &crate::hooks::HookRun, name: &str) -> (Answer, Option<String>) {
    let mut failure = None;
    for item in &run.attachments {
        let attachment = &item.attachment;
        match attachment.get("type").and_then(Value::as_str) {
            Some("hook_cancelled") if failure.is_none() => {
                if attachment.get("timedOut") == Some(&Value::Bool(true)) {
                    failure = Some("hook timed out".to_string());
                }
            }
            Some("hook_non_blocking_error") if failure.is_none() => {
                let stderr = attachment.get("stderr").and_then(Value::as_str).unwrap_or_default();
                let stderr = stderr.trim();
                let text = shown(stderr.strip_prefix(NON_BLOCKING).unwrap_or(stderr).trim(), 500);
                failure = Some(if text.is_empty() { "hook failed".to_string() } else { format!("hook failed: {text}") });
            }
            Some("hook_system_message") => {
                let hook = attachment.get("hookName").and_then(Value::as_str).unwrap_or_default();
                let text = shown(attachment.get("content").and_then(Value::as_str).unwrap_or_default(), 500);
                if !text.is_empty() {
                    tell(format!("{hook} says: {text}"));
                }
            }
            _ => {}
        }
    }
    let _ = name;
    let stop = run.prevent_continuation.then(|| {
        let reason = shown(run.stop_reason.as_deref().unwrap_or_default(), 500);
        if reason.is_empty() { STOPPED.to_string() } else { format!("{STOPPED}: {reason}") }
    });
    let refusal = run.blockings.first().map(|(text, command)| {
        let prefix = format!("[{command}]:");
        let reason = text.strip_prefix(&prefix).map_or(text.as_str(), str::trim).to_string();
        if ["Blocked by hook", "No stderr output"].contains(&reason.as_str()) { String::new() } else { reason }
    });
    (Answer { refusal, failure }, stop)
}

pub fn check(commands: &[&str], origin: &Origin) -> Result<Vec<Verdict>, String> {
    let Some(rt) = runtime().filter(|rt| rt.hooks.has(HookEvent::PreSkillShellCommand)) else {
        return Ok(commands.iter().map(|_| Verdict::Run).collect());
    };
    let session_prefix = uuid::Uuid::new_v4().to_string();
    let handle = tokio::runtime::Handle::current();
    let runs = tokio::task::block_in_place(|| {
        handle.block_on(async {
            use futures_util::StreamExt;
            let mut pending = futures_util::stream::FuturesUnordered::new();
            for (index, command) in commands.iter().enumerate() {
                let id = format!("{session_prefix}:inner:preamble-{index}");
                let effort = rt.effort.lock().ok().map(|level| level.clone()).filter(|level| !level.is_empty());
                let mut fields = vec![
                    ("tool_name", json!("Bash")),
                    ("tool_input", json!({"command": command})),
                    ("tool_use_id", json!(id)),
                    ("command_name", json!(origin.command_name)),
                ];
                if let Some(source) = origin.command_source {
                    fields.push(("command_source", json!(source)));
                }
                fields.push(("invoked_by", json!(origin.invoked_by)));
                let payload = crate::agent::hook_payload(&rt, "PreSkillShellCommand", None, effort.as_deref(), fields);
                let rt = &rt;
                pending.push(async move {
                    let run = rt.hooks.run_event(HookEvent::PreSkillShellCommand, Some("Bash"), &id, &payload).await;
                    (index, run)
                });
            }
            let mut runs = Vec::new();
            while let Some(run) = pending.next().await {
                runs.push(run);
            }
            runs
        })
    });
    let name = format!("/{}", shown(&origin.command_name, 500));
    let mut verdicts: Vec<Option<Verdict>> = (0..commands.len()).map(|_| None).collect();
    let mut stopped: Option<String> = None;
    let mut pending: Vec<(usize, String, String)> = Vec::new();
    for (index, run) in &runs {
        let (answer, stop) = answer_of(run, &origin.command_name);
        if stopped.is_none() {
            stopped = stop;
        }
        let command = shown(commands[*index], 80);
        match (answer.refusal, answer.failure) {
            (Some(reason), _) => {
                let suffix = SUFFIXES.iter().find(|suffix| reason == **suffix || reason.ends_with(&format!("; {suffix}")));
                let lead = match suffix {
                    Some(suffix) => reason[..reason.len() - suffix.len()].trim_end_matches("; ").to_string(),
                    None => reason.clone(),
                };
                let said = shown(&lead, 500);
                let blocked = if said.is_empty() { "blocked by hook".to_string() } else { format!("blocked by hook: {said}") };
                let told = match suffix {
                    None => blocked,
                    Some(suffix) if lead.is_empty() => suffix.to_string(),
                    Some(suffix) => format!("{blocked}; {suffix}"),
                };
                tell(format!("Not run in {name}: {command} ({told})"));
                let model_said = shown(if lead.is_empty() { &reason } else { &lead }, 500);
                let text = if model_said.is_empty() { "blocked by hook".to_string() } else { format!("blocked by hook: {model_said}") };
                verdicts[*index] = Some(Verdict::Blocked(format!("[not run: {}]", defang(&crate::agent::escape_reminder_tags(&text)))));
            }
            (None, Some(why)) => {
                pending.push((*index, command, why));
                verdicts[*index] = Some(Verdict::Run);
            }
            (None, None) => verdicts[*index] = Some(Verdict::Run),
        }
    }
    for (_, command, why) in pending {
        tell(if stopped.is_some() {
            format!("Not run in {name}, and not checked: {command}")
        } else {
            format!("Ran anyway in {name}: {command} ({why})")
        });
    }
    match stopped {
        Some(text) => Err(text),
        None => Ok(verdicts.into_iter().map(|verdict| verdict.expect("every command was checked")).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deny_in_either_event_name_becomes_a_block() {
        for name in ["PreToolUse", "PreSkillShellCommand"] {
            let out = normalize(json!({"hookSpecificOutput": {"hookEventName": name, "permissionDecision": "deny", "permissionDecisionReason": "no"}}));
            assert_eq!(out, json!({"decision": "block", "reason": "no"}));
        }
    }

    #[test]
    fn ask_and_defer_say_the_skill_cannot_wait_for_approval() {
        let out = normalize(json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "ask", "permissionDecisionReason": "check"}}));
        assert_eq!(out["reason"], format!("check; {ASKED}"));
        let out = normalize(json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "defer"}}));
        assert_eq!(out["reason"], ASKED);
    }

    #[test]
    fn a_changed_command_is_refused_unless_the_hook_already_blocked() {
        let out = normalize(json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "allow", "updatedInput": {"command": "x"}}}));
        assert_eq!(out, json!({"decision": "block", "reason": CHANGED}));
        let out = normalize(json!({"decision": "block", "reason": "r", "hookSpecificOutput": {"hookEventName": "PreToolUse", "updatedInput": {}}}));
        assert_eq!(out, json!({"decision": "block", "reason": "r"}));
        let out = normalize(json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "allow"}}));
        assert_eq!(out, json!({}));
    }

    #[test]
    fn shown_text_is_folded_and_cut() {
        assert_eq!(shown("a   b \u{1b}[31mc\u{1b}[0m", 80), "a b c");
        assert_eq!(shown(&"x".repeat(600), 500).chars().count(), 500);
        assert!(shown(&"x".repeat(600), 500).ends_with('…'));
    }

    #[test]
    fn a_replaced_command_cannot_open_another() {
        assert_eq!(defang("blocked by hook: !`x`"), "blocked by hook: \\! `x`");
        assert_eq!(defang("!bang"), "\\!bang");
    }
}
