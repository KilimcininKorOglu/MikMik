use std::time::Duration;

use serde_json::{json, Map, Value};

use super::{Runtime, ToolOutput};
use crate::permissions::Mode;

const ENTERED: &str = "Entered plan mode. You should now focus on exploring the codebase and designing an implementation approach.";
const ENTERED_GUIDE: &str = "\n\nRemember: DO NOT write or edit any files yet. This is a read-only exploration and planning phase.";
const NOT_IN_PLAN: &str = "You are not in plan mode. To enter plan mode, call the EnterPlanMode tool first. If your plan was already approved, continue with implementation.";

pub fn guard(rt: &Runtime, name: &str, input: &Value) -> Option<ToolOutput> {
    match name {
        "ExitPlanMode" if rt.depth == 0 && rt.policy.lock().ok()?.mode != Mode::Plan => {
            Some(ToolOutput::err(NOT_IN_PLAN))
        }
        "SendUserFile" => attachment_refusal(rt, input.get("files")?),
        "SendUserMessage" if super::brief::brief_mode() => attachment_refusal(rt, input.get("attachments")?),
        _ => None,
    }
}

fn attachment_refusal(rt: &Runtime, entries: &Value) -> Option<ToolOutput> {
    entries
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find_map(|raw| super::user_files::refusal(rt, raw))
        .map(ToolOutput::err)
}

fn report_mode(mode: Mode) {
    if let Some(child) = crate::bridge::worker::active() {
        child.permission_mode_changed(mode.as_str());
    }
}

pub fn enter_plan_mode(rt: &Runtime) -> ToolOutput {
    if rt.depth > 0 {
        return ToolOutput::err("EnterPlanMode tool cannot be used in agent contexts");
    }
    // Entering mid-conversation mints the session's plan file now, so the
    // write gate has a path to allow before the next prompt.
    let plan_file = rt.session.lock().ok().and_then(|mut guard| guard.as_mut().map(|session| session.ensure_plan_path(None)));
    let changed = {
        let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        let changed = policy.mode != Mode::Plan;
        if changed {
            crate::turn_reminders::note_mode(policy.mode, Mode::Plan);
            policy.plan_return = Some(policy.mode);
            policy.mode = Mode::Plan;
        }
        if policy.plan_file.is_none() {
            policy.plan_file = plan_file;
        }
        changed
    };
    if changed {
        report_mode(Mode::Plan);
    }
    let mut out = ToolOutput::ok(format!("{ENTERED}{ENTERED_GUIDE}"));
    out.result = Some(json!({ "message": ENTERED }));
    out
}

pub fn exit_plan_mode(rt: &Runtime, input: &Value, tx: &tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>) -> ToolOutput {
    let path = rt.session.lock().ok().and_then(|mut guard| guard.as_mut().map(|session| session.ensure_plan_path(None)));
    let edited = input.get("plan").and_then(Value::as_str).map(str::to_string);
    if let (Some(plan), Some(path)) = (&edited, &path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, plan);
    }
    let plan = edited.clone().or_else(|| path.as_deref().and_then(|path| std::fs::read_to_string(path).ok()));
    if let Some(out) = crate::teams::teammate_process::submit_plan(plan.as_deref(), path.as_deref()) {
        return out;
    }
    let model = rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let session_id = rt.current_conversation_id().unwrap_or_default();
    let notify = |key: &str, reason: &str| {
        let _ = tx.send(crate::agent::AgentEvent::RawSystem(plan_exit_fallback(key, reason, &session_id)));
    };
    let restored = {
        let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        if policy.mode == Mode::Plan {
            let mode = match policy.plan_return.take() {
                Some(Mode::Plan) | None => Mode::Default,
                Some(Mode::Auto) => match crate::tui::auto_gate::entry_refusal(&model) {
                    Some(reason) => {
                        crate::skills::debug_log_at(
                            "WARN",
                            &format!("[auto-mode gate @ ExitPlanModeV2Tool] prePlanMode=auto but plan may not return to it (reason={}) \u{2014} falling back to default on plan exit", auto_reason_code(reason)),
                        );
                        notify("auto-mode-gate-plan-exit-fallback", reason);
                        Mode::Default
                    }
                    None => Mode::Auto,
                },
                Some(Mode::BypassPermissions) => match crate::sdk_control::session::bypass_refusal(policy.bypass_available) {
                    Some((error, _)) => {
                        crate::skills::debug_log_at(
                            "WARN",
                            "[ExitPlanModeV2Tool] prePlanMode=bypassPermissions is no longer available \u{2014} falling back to default on plan exit",
                        );
                        notify("bypass-unavailable-plan-exit-fallback", error);
                        Mode::Default
                    }
                    None => Mode::BypassPermissions,
                },
                Some(mode) => mode,
            };
            crate::turn_reminders::note_mode(policy.mode, mode);
            policy.mode = mode;
            policy.settle_auto_strip();
            Some(mode)
        } else {
            None
        }
    };
    if let Some(mode) = restored {
        report_mode(mode);
    }
    let shown = path.as_deref().map(|path| path.display().to_string());
    let content = match plan.as_deref().filter(|plan| !plan.trim().is_empty()) {
        None => "User has approved exiting plan mode. You can now proceed.".to_string(),
        Some(plan) => {
            let saved = shown
                .as_deref()
                .map(|path| format!("\n\nYour plan has been saved to: {path}\nYou can refer back to it if needed during implementation."))
                .unwrap_or_default();
            let title = if edited.is_some() { "Approved Plan (edited by user)" } else { "Approved Plan" };
            format!("User has approved your plan. You can now start coding. Start with updating your todo list if applicable{saved}\n\n## {title}:\n{plan}")
        }
    };
    let mut result = Map::new();
    result.insert("plan".into(), plan.map_or(Value::Null, Value::String));
    result.insert("isAgent".into(), json!(rt.depth > 0));
    if let Some(path) = shown {
        result.insert("filePath".into(), json!(path));
    }
    if edited.is_some() {
        result.insert("planWasEdited".into(), json!(true));
    }
    let mut out = ToolOutput::ok(content);
    out.result = Some(Value::Object(result));
    out
}

fn plan_exit_fallback(key: &str, reason: &str, session_id: &str) -> Value {
    crate::tui::notifications::system_frame(key, &format!("plan exit \u{2192} default \u{b7} {reason}"), "immediate", Some("warning"), Some(10_000), session_id)
}

fn auto_reason_code(reason: &str) -> &'static str {
    match reason {
        "auto mode disabled by settings" => "settings",
        "auto mode is unavailable for your plan" => "circuit-breaker",
        _ => "model",
    }
}

pub async fn send_user_file(rt: &Runtime, input: &Value) -> ToolOutput {
    let files: Vec<Value> = input.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
    let display = input.get("display").and_then(Value::as_str).filter(|d| matches!(*d, "render" | "attach"));
    let lane = super::user_files::lane();
    let attachments = super::user_files::resolve(rt, &files, lane, display == Some("attach")).await;
    let content = send_user_file_text(&attachments);
    let mut result = Map::new();
    if let Some(caption) = input.get("caption").and_then(Value::as_str) {
        result.insert("caption".into(), json!(caption));
    }
    if let Some(display) = display {
        result.insert("display".into(), json!(display));
    }
    result.insert("attachments".into(), Value::Array(attachments.into_iter().map(Value::Object).collect()));
    let mut out = ToolOutput::ok(content);
    out.result = Some(Value::Object(result));
    out
}

fn send_user_file_text(attachments: &[super::user_files::Attachment]) -> String {
    use super::user_files::{entities, escaped, failure_reason, plural, scaled_note, temporary_note};
    let shown: Vec<super::user_files::Attachment> = attachments
        .iter()
        .map(|record| {
            let mut record = record.clone();
            for key in ["path", "file_uuid"] {
                if let Some(text) = record.get(key).and_then(Value::as_str).map(entities) {
                    record.insert(key.into(), json!(text));
                }
            }
            if let Some(text) = record.get("upload_error").and_then(Value::as_str).map(escaped) {
                record.insert("upload_error".into(), json!(text));
            }
            record
        })
        .collect();
    let (failed, sent): (Vec<_>, Vec<_>) = shown.into_iter().partition(|record| record.contains_key("upload_error"));
    let text = |record: &super::user_files::Attachment, key: &str| record.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let mut parts = Vec::new();
    if !sent.is_empty() {
        let mut lines = vec![format!("{} {} delivered to user.", sent.len(), plural(sent.len(), "file", "files"))];
        lines.extend(
            sent.iter()
                .filter(|record| record.contains_key("file_uuid"))
                .map(|record| format!("  {} \u{2192} file_uuid: {}", text(record, "path"), text(record, "file_uuid"))),
        );
        parts.push(lines.join("\n"));
    }
    if let Some(note) = scaled_note(&sent) {
        parts.push(note);
    }
    if !failed.is_empty() {
        let rows: Vec<String> = failed
            .iter()
            .map(|record| {
                let size = record.get("size").and_then(Value::as_u64).unwrap_or(0);
                format!("  {} ({:.1} MiB): {}", text(record, "path"), size as f64 / 1_048_576.0, failure_reason(record))
            })
            .collect();
        parts.push(format!(
            "{} {} could NOT be delivered to the user:\n{}\nTell the user the {} not delivered and why.{}",
            failed.len(),
            plural(failed.len(), "file", "files"),
            rows.join("\n"),
            plural(failed.len(), "file was", "files were"),
            temporary_note(&failed)
        ));
    }
    parts.join("\n")
}

async fn owner_check(base: &str, token: &str) -> Result<(), &'static str> {
    static VERIFIED: tokio::sync::OnceCell<Result<(), &'static str>> = tokio::sync::OnceCell::const_new();
    *VERIFIED
        .get_or_init(|| async {
            let Ok(owner) = crate::runtime_env::var("CLAUDE_CODE_BRIDGE_OWNER_ACCOUNT_UUID") else {
                return Err("owner_unverified");
            };
            let owner_org = crate::runtime_env::var("CLAUDE_CODE_BRIDGE_OWNER_ORG_UUID").ok().filter(|org| !org.is_empty());
            match crate::bridge::api::validate_owner(base, token).await {
                None => Err("owner_unverified"),
                Some((account, org)) => {
                    let org_differs = matches!((&org, &owner_org), (Some(a), Some(b)) if a != b);
                    if account != owner || org_differs { Err("owner_changed") } else { Ok(()) }
                }
            }
        })
        .await
}

async fn read_inbox(file_id: &str) -> Result<Value, String> {
    let Some(session) = crate::bridge::worker::active().map(|child| child.transport.session_id().to_string()) else {
        return Err("no_bridge".into());
    };
    if crate::config::essential_traffic_only() {
        return Err("traffic_disabled".into());
    }
    let api_key = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
        .iter()
        .any(|name| crate::runtime_env::var(name).is_ok_and(|value| !value.trim().is_empty()));
    if api_key || crate::oauth::load().is_none() {
        return Err("no_token".into());
    }
    let base = crate::runtime_env::var("CLAUDE_BRIDGE_BASE_URL")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "https://api.anthropic.com".to_string());
    let base = base.trim_end_matches('/');
    let Some(token) = crate::cloud::claude_ai_token() else {
        return Err("no_token".into());
    };
    owner_check(base, &token).await.map_err(str::to_string)?;
    let Some(token) = crate::bridge::api::access_token().await else {
        return Err("no_token".into());
    };
    let response = crate::bridge::api::client()
        .get(format!("{base}/v1/code/sessions/{session}/inbox/{file_id}"))
        .header("accept", "application/json, text/plain, */*")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "ccr-byoc-2025-07-29")
        .header("anthropic-client-platform", "claude_code_sdk")
        .header("user-agent", crate::bridge::api::user_agent())
        .header("accept-encoding", "gzip, compress, deflate, br")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| "request_failed".to_string())?;
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if status != 200 {
        let kind = body.pointer("/error/type").and_then(Value::as_str).unwrap_or_default();
        let code = body.pointer("/error/error_code").and_then(Value::as_str).unwrap_or_default();
        return Err(match status {
            404 => "not_found",
            403 if kind == "untrusted_device" || code == "untrusted_device" => "untrusted_device",
            403 if kind == "session_stale_relogin" || code == "session_stale_relogin" => "relogin",
            _ if code == "feature_disabled" || kind == "feature_disabled" => "feature_disabled",
            403 => "forbidden",
            _ => "http_error",
        }
        .into());
    }
    let message = body.get("message").filter(|m| m.is_object()).ok_or("malformed")?;
    let text = |key: &str| message.get(key).and_then(Value::as_str);
    let id_ok = text("message_id").is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
    if text("file_id") != Some(file_id) || !id_ok || text("body").is_none() {
        return Err("malformed".into());
    }
    match text("session_id") {
        Some(id) if !id.is_empty() => {
            if !crate::bridge::api::same_session(id, &session) {
                return Err("wrong_session".into());
            }
        }
        _ => return Err("malformed".into()),
    }
    Ok(message.clone())
}

fn enum_word(value: Option<&str>, prefix: &str) -> String {
    let Some(value) = value else { return String::new() };
    let word = value.strip_prefix(prefix).unwrap_or(value);
    if word.is_empty() || word.len() > 32 || !word.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_') || word.ends_with("UNSPECIFIED") {
        return String::new();
    }
    word.to_ascii_lowercase()
}

fn envelope(message: &Value) -> (Value, String) {
    let text = |key: &str| message.get(key).and_then(Value::as_str);
    let sender_kind = match enum_word(text("sender_kind"), "SESSION_INBOX_SENDER_KIND_").as_str() {
        kind @ ("slack_user" | "account" | "rc_owner") => kind.to_string(),
        _ => "unknown".to_string(),
    };
    let source = enum_word(text("source"), "SESSION_INBOX_SOURCE_");
    let mut fields = Map::new();
    fields.insert("message_id".into(), json!(text("message_id").unwrap_or_default().to_ascii_lowercase()));
    fields.insert("source".into(), json!(source));
    fields.insert("sender_kind".into(), json!(sender_kind));
    fields.insert("body".into(), json!(text("body").unwrap_or_default()));
    if let Some(display) = text("sender_display").filter(|d| !d.is_empty()) {
        fields.insert("sender_display".into(), json!(display));
    }
    if let Some(link) = message.pointer("/slack/permalink").and_then(Value::as_str).filter(|l| l.starts_with("https://")) {
        fields.insert("slack_permalink".into(), json!(link));
    }
    if let Some(at) = text("created_at") {
        fields.insert("received_at".into(), json!(at));
    }
    let fields = Value::Object(fields);
    let wrapped = format!(
        "<event source=\"session-inbox\" kind=\"message.content\" from=\"{sender_kind}\" trust=\"relay\" untrusted-keys=\"body,sender_display,slack_permalink,attachments\">\n{fields}\n</event>"
    );
    (fields, wrapped)
}

fn inbox_failure(file_id: &str, reason: &str) -> String {
    match reason {
        "not_found" => format!("No inbox message at {file_id} for this session (unknown id, another session's message, or expired \u{2014} messages are kept about a week)."),
        "wrong_session" => format!("No inbox message at {file_id} for this session (it names a different session, so it was not read)."),
        "untrusted_device" => "The session service refused the read because this device is not trusted for this session. Tell the user; don't retry.".into(),
        "relogin" => "The session service refused the read because the login on this device is stale (run /login again). Tell the user; do not retry.".into(),
        "forbidden" => "The session service refused the read for this session (not a device-trust problem). Tell the user; do not retry.".into(),
        "owner_changed" => "Remote Control on this device switched to another account, so this session can no longer read its inbox from here. Tell the user; do not retry.".into(),
        "no_token" => "This machine is not signed in to claude.ai for Remote Control (or is not on the first-party API), so the session inbox cannot be read from here. Tell the user; do not retry.".into(),
        "owner_unverified" => "This device's Remote Control login could not be verified just now (a login or account change may still be in progress), so the inbox was not read. Try again in a moment; if it keeps failing, tell the user.".into(),
        "feature_disabled" => "The session inbox isn't enabled for this organization, so there is nothing to read.".into(),
        "no_bridge" => "Remote Control is not connected, so the session inbox is unreachable right now.".into(),
        "traffic_disabled" => "Nonessential network traffic is disabled on this device, so the session inbox cannot be read from here. Tell the user; do not retry.".into(),
        other => format!("Couldn't read inbox message {file_id} ({other}). Check the debug log for [bridge] inbox fetch."),
    }
}

pub async fn fetch_inbox_message(input: &Value) -> ToolOutput {
    let file_id = input.get("file_id").and_then(Value::as_str).unwrap_or_default().to_string();
    match read_inbox(&file_id).await {
        Err(reason) => {
            let mut out = ToolOutput::ok(inbox_failure(&file_id, &reason));
            out.result = Some(json!({ "ok": false, "file_id": file_id, "reason": reason }));
            out
        }
        Ok(message) => {
            let (fields, wrapped) = envelope(&message);
            let mut result = Map::new();
            result.insert("ok".into(), json!(true));
            result.insert("file_id".into(), json!(file_id));
            result.insert("message_id".into(), fields["message_id"].clone());
            result.insert("enveloped_text".into(), json!(wrapped));
            for (key, field) in [("body", "body"), ("sender_display", "sender_display"), ("sender_kind", "sender_kind"), ("source", "source"), ("slack_permalink", "slack_permalink"), ("received_at", "received_at")] {
                if let Some(value) = fields.get(field) {
                    result.insert(key.into(), value.clone());
                }
            }
            let mut out = ToolOutput::ok(wrapped);
            out.result = Some(Value::Object(result));
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_user_file_formats_delivered_and_failed() {
        let mut ok_rec = Map::new();
        ok_rec.insert("path".into(), json!("a.png"));
        ok_rec.insert("file_uuid".into(), json!("uuid-1"));
        let mut fail_rec = Map::new();
        fail_rec.insert("path".into(), json!("b.bin"));
        fail_rec.insert("size".into(), json!(1_048_576));
        fail_rec.insert("upload_error".into(), json!("too_large"));
        let text = send_user_file_text(&[ok_rec, fail_rec]);
        assert!(text.contains("1 file delivered to user."));
        assert!(text.contains("a.png → file_uuid: uuid-1"));
        assert!(text.contains("1 file could NOT be delivered to the user:"));
        assert!(text.contains("b.bin (1.0 MiB):"));
    }

    #[test]
    fn inbox_failure_messages_cover_all_reasons() {
        assert!(inbox_failure("f1", "no_bridge").contains("Remote Control is not connected"));
        assert!(inbox_failure("f1", "not_found").contains("No inbox message at f1"));
        assert!(inbox_failure("f1", "owner_changed").contains("switched to another account"));
        assert!(inbox_failure("f1", "traffic_disabled").contains("Nonessential network traffic is disabled"));
    }

    #[test]
    fn envelope_wraps_untrusted_session_inbox_payload() {
        let (fields, wrapped) = envelope(&json!({
            "message_id": "m-1",
            "body": "hello",
            "sender_kind": "SESSION_INBOX_SENDER_KIND_SLACK_USER",
            "sender_display": "Alice"
        }));
        assert_eq!(fields["message_id"], "m-1");
        assert!(wrapped.starts_with("<event source=\"session-inbox\" kind=\"message.content\" from=\"slack_user\""));
        assert!(wrapped.contains("Alice"));
    }

    #[test]
    fn accepting_a_plan_returns_manual_always_allow_grants() {
        use crate::permissions::{Decision, Verdict};
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&root).unwrap();
        let rt = Runtime::for_test(&root);
        {
            let mut policy = rt.policy.lock().unwrap();
            policy.mode = Mode::Plan;
            policy.plan_return = Some(Mode::Manual);
            policy.add_rule(&Decision::Allow, "Agent".into(), "userSettings");
            policy.strip_dangerous_for_auto();
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(!exit_plan_mode(&rt, &json!({}), &tx).is_error);
        let policy = rt.policy.lock().unwrap();
        assert_eq!(policy.mode, Mode::Manual);
        assert!(matches!(policy.judge("Agent", &json!({"prompt":"go","description":"d"})), Verdict::Allow(_)));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_plan_exit_fallback_is_a_ten_second_warning_the_footer_takes() {
        let frame = plan_exit_fallback("auto-mode-gate-plan-exit-fallback", "auto mode unavailable for this model", "s-1");
        assert_eq!(frame["subtype"], "notification");
        assert_eq!(frame["text"], "plan exit \u{2192} default \u{b7} auto mode unavailable for this model");
        assert_eq!(frame["priority"], "immediate");
        assert_eq!(frame["color"], "warning");
        assert_eq!(frame["timeout_ms"], 10_000);
        let note = crate::tui::notifications::Notification::from_system(&frame).unwrap();
        assert_eq!(note.key, "auto-mode-gate-plan-exit-fallback");
        assert_eq!(note.timeout, Duration::from_secs(10));
        assert_eq!(auto_reason_code("auto mode is unavailable for your plan"), "circuit-breaker");
        assert_eq!(auto_reason_code("auto mode disabled by settings"), "settings");
        assert_eq!(auto_reason_code("auto mode unavailable for this model"), "model");
    }
}
