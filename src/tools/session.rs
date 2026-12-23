use serde_json::{json, Value};
use std::sync::Arc;

use super::{Runtime, ToolOutput};

pub fn session_identity(rt: &Runtime) -> (String, String) {
    static IDENTITY: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
    IDENTITY
        .get_or_init(|| {
            let bytes = *uuid::Uuid::new_v4().as_bytes();
            let name = match crate::runtime_env::var("CLAUDE_CODE_SESSION_NAME") {
                Ok(name) if !name.is_empty() => name,
                _ => {
                    let base = rt
                        .cwd()
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| "session".into());
                    let slug: String = base
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() {
                                c.to_ascii_lowercase()
                            } else {
                                '-'
                            }
                        })
                        .collect();
                    format!("{slug}-{:02x}", bytes[0])
                }
            };
            let ref_id = format!("{:02x}{:02x}{:02x}", bytes[1], bytes[2], bytes[3]);
            (name, ref_id)
        })
        .clone()
}

pub(crate) fn resume_mirror_note(agent_id: &str, messages: usize) -> String {
    format!("[resumeAgentBackground {agent_id}] disk transcript missing; using {messages} in-memory messages mirrored during the run")
}

#[cfg(test)]
mod resume_note_tests {
    use super::resume_mirror_note;

    #[test]
    fn the_fallback_names_the_agent_and_how_many_mirrored_messages_stood_in() {
        assert_eq!(
            resume_mirror_note("abc123", 3),
            "[resumeAgentBackground abc123] disk transcript missing; using 3 in-memory messages mirrored during the run"
        );
    }

    #[test]
    fn cross_session_messaging_is_on_without_feature_flags() {
        use super::kite_on;
        use serde_json::Value;
        assert!(kite_on(None, None, None));
        assert!(kite_on(None, None, Some(Value::Bool(true))));
        assert!(!kite_on(None, None, Some(Value::Bool(false))));
        assert!(!kite_on(Some("0"), None, None));
        assert!(kite_on(Some(" Yes "), None, Some(Value::Bool(false))));
        assert!(!kite_on(None, Some(Value::Bool(false)), None));
        assert!(kite_on(Some("1"), Some(Value::Bool(false)), None));
        assert!(kite_on(None, Some(Value::Bool(true)), None));
    }
}

pub async fn task_stop(rt: &Runtime, input: &Value) -> ToolOutput {
    let id = input
        .get("task_id")
        .or_else(|| input.get("shell_id"))
        .and_then(|v| v.as_str());
    let Some(id) = id else {
        return ToolOutput::err("Missing required parameter: task_id");
    };
    if let Some(stopping) = crate::workflow::stop(rt, id) {
        match stopping.ended_within(crate::workflow::STOP_WAIT).await {
            Some("stopped") => {}
            Some(status) => {
                return ToolOutput::err(format!(
                    "Task {id} ({}) finished as {status} before it could be stopped.",
                    stopping.description
                ));
            }
            None => {
                return ToolOutput::err(format!(
                    "Task {id} ({}) was asked to stop but has not finished stopping after {} seconds.",
                    stopping.description,
                    crate::workflow::STOP_WAIT.as_secs()
                ));
            }
        }
        return stopped(id, "local_workflow", &stopping.description);
    }
    if let Some(command) = super::task::stop_awaited(rt, id).await {
        return stopped(id, "local_agent", &command);
    }
    if let Some(stopping) = crate::workflow::stop_agent(rt, id) {
        return match stopping {
            Ok((task_id, label)) => stop_result(
                id, "workflow_agent", &label,
                format!("Task {id} is being stopped. Workflow {task_id} keeps running, and its script gets null for this agent."),
            ),
            Err(error) => ToolOutput::err(error.to_string()),
        };
    }
    if let Some(command) = super::bash::stop_background(rt, id) {
        return stopped(id, "local_bash", &command);
    }
    if let Some(description) = super::artifact_watch::stop_task(id) {
        return stopped(id, "monitor_ws", &description);
    }
    if let Some(monitor) = super::monitor_stop::stop(rt, id) {
        return stopped(id, monitor.task_type, &monitor.command);
    }
    if let Some(description) = crate::mcp::events::stop(rt, id) {
        return stopped(id, "mcp_event_subscription", &description);
    }
    if let Some(call) = crate::mcp::background::stop(rt, id) {
        return stopped_mcp(id, &call.label);
    }
    let mut message = format!("No task found with ID: {id}");
    crate::workflow::append_agent_stop_hint(rt, &mut message);
    ToolOutput::err(message)
}

fn stopped_mcp(id: &str, label: &str) -> ToolOutput {
    let message = format!(
        "Task {id} (\u{201c}{label}\u{201d}) is stopped. Cancellations are fire and forget, so there is no confirmation from the MCP server, and it may already have done some of the work. Only check on it if the user asks."
    );
    stop_result(id, crate::mcp::background::TASK_TYPE, label, message)
}

fn stopped(id: &str, task_type: &str, command: &str) -> ToolOutput {
    stop_result(id, task_type, command, format!("Successfully stopped task: {id} ({command})"))
}

fn stop_result(id: &str, task_type: &str, command: &str, summary: String) -> ToolOutput {
    let payload = json!({
        "message": summary,
        "task_id": id,
        "task_type": task_type,
        "command": command,
    });
    let clip = |text: &str| super::monitor::clipped_notice(text).into_owned();
    let wire = json!({
        "message": clip(&summary),
        "task_id": id,
        "task_type": task_type,
        "command": clip(command),
    });
    let mut output = ToolOutput::ok(wire.to_string());
    output.summary = Some(summary);
    output.result = Some(payload);
    output
}

const LOCAL_SESSION: &str = "another Claude session on this machine";

const IDLE_MAIN_ONLY: &str = "notify_when_idle is only available from the main conversation of this session (not from a subagent or teammate).";
const IDLE_NOT_MADE: &str = "The message was sent, but no idle subscription was made: ";
const IDLE_STRIPPED: &str = "a permission handler removed notify_when_idle from this call.";

fn asks_idle(input: &Value) -> bool {
    input.get("notify_when_idle").is_some_and(|value| value.as_bool() == Some(true) || value.as_str() == Some("true"))
}

fn as_written(rt: &Runtime, tool_use_id: &str) -> Option<Value> {
    let answer = rt.answer.lock().unwrap_or_else(|error| error.into_inner());
    answer.sends.iter().find(|(id, _)| id == tool_use_id).map(|(_, input)| input.clone())
}

fn has_text(input: &Value) -> bool {
    input.get("message").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty())
}

fn idle_stripped(input: &Value, written: Option<&Value>) -> bool {
    !asks_idle(input) && written.is_some_and(asks_idle)
}

fn handler_emptied(input: &Value, written: Option<&Value>) -> bool {
    !has_text(input) && (written.is_some_and(has_text) || idle_stripped(input, written))
}

fn emptied_refusal(input: &Value, written: Option<&Value>, refused_principal: bool) -> Option<&'static str> {
    if !handler_emptied(input, written) {
        return None;
    }
    Some(match (asks_idle(input), refused_principal) {
        (true, true) => "A permission handler emptied this message; nothing was sent, and no idle subscription was made.",
        (true, false) => "A permission handler emptied this message; nothing was sent, and no idle subscription was made (a blanked delivery is never reinterpreted as a pure subscription \u{2014} send notify_when_idle without a message if that is what you want).",
        (false, _) => "A permission handler rewrote this call so that nothing was left to send or subscribe; nothing was sent.",
    })
}

fn off_runtime<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(work),
        _ => work(),
    }
}

pub fn send_message(rt: &Runtime, input: &Value, tool_use_id: &str) -> ToolOutput {
    let Some(to) = input.get("to").and_then(|v| v.as_str()) else {
        return ToolOutput::err("The required parameter `to` is missing");
    };
    // SendMessage answers with a JSON string inside a text block; the wire text
    // omits `display`, which only the transcript's tool result carries.
    let reply_with = |success: bool, message: String, display: Option<String>| {
        let mut payload = json!({ "success": success, "message": message });
        let text = payload.to_string();
        if let (Some(display), Some(map)) = (display, payload.as_object_mut()) {
            map.insert("display".into(), json!(display));
        }
        let mut output = ToolOutput::ok(text.clone());
        output.blocks = Some(json!([{ "type": "text", "text": text }]));
        output.result = Some(payload);
        output
    };
    let reply = |message: String, display: Option<String>| {
        reply_with(false, message, display)
    };
    if to == "main" {
        return reply(
            "You are the main conversation — \"main\" addresses you. Send to a named agent instead."
                .into(),
            None,
        );
    }
    let (own_name, _own_ref) = session_identity(rt);
    // Another live session on this machine: dial its socket with the token its
    // key file carries.
    let sessions = crate::peer::sessions();
    let target = crate::peer::addressed_peer(&sessions, to);
    if let Some(target) = target {
        let notify_asked = asks_idle(input);
        let refused_principal = notify_asked && rt.agent_task_id().is_some();
        let notify = notify_asked && !refused_principal;
        let text = input.get("message").and_then(|v| v.as_str()).unwrap_or("");
        let written = as_written(rt, tool_use_id);
        let checked = written.as_ref().unwrap_or(input);
        if asks_idle(checked) {
            if checked.get("message").is_some_and(|message| !message.is_string()) {
                return ToolOutput::err("notify_when_idle cannot ride a structured message \u{2014} send plain text, or omit the message for a pure subscription");
            }
            if rt.agent_task_id().is_some() && !has_text(checked) {
                return ToolOutput::err(IDLE_MAIN_ONLY);
            }
        }
        if text.trim().is_empty() {
            if let Some(refusal) = emptied_refusal(input, written.as_ref(), refused_principal) {
                return reply(refusal.into(), None);
            }
            if !notify {
                return reply(if refused_principal { IDLE_MAIN_ONLY } else { "message must not be empty" }.into(), None);
            }
        }
        let idle_target = crate::peer::idle::Target { socket: &target.socket, pid: Some(target.pid), features: Some(&target.features) };
        let subscribe = || off_runtime(|| crate::peer::idle::subscribe(&idle_target, &target.name));
        let lines = |result: &crate::peer::idle::Subscription| crate::peer::idle::subscription_lines(&target.name, result, "ListAgents", rt.interactive);
        if notify && text.trim().is_empty() {
            let result = subscribe();
            let (model, display) = lines(&result);
            let gone = matches!(result, Err(crate::peer::idle::Refusal::PeerGone(_)));
            return reply_with(
                result.is_ok(),
                if gone { model } else { format!("{model} ({} is {LOCAL_SESSION})", target.name) },
                Some(if gone { display } else { format!("{display} ({LOCAL_SESSION})") }),
            );
        }
        let from = format!("uds:{}", crate::peer::socket_path());
        // Waiting for the session's answer can take seconds: the worker
        // thread is handed over to the runtime meanwhile.
        let delivered = off_runtime(|| crate::peer::deliver(target, text, &from));
        let inbox = crate::peer::active_socket_path().is_some();
        let (via, via_display) = match (rt.agent_task_id().is_some(), inbox) {
            (false, _) => ("", ""),
            (true, true) => (
                "; sent under this session's address: any reply will be delivered to this session's main conversation, not to this agent",
                " (sent by an agent in this session; replies go to the main conversation)",
            ),
            (true, false) => ("; sent under this session's address, not this agent's", " (sent by an agent in this session, under this session's name)"),
        };
        let unread = if inbox {
            "; in that session's inbox, not yet read by its Claude \u{2014} a [Cross-session delivery notice] follows if that session holds it (usually a different permission mode) or refuses it"
        } else {
            "; in that session's inbox, not yet read by its Claude \u{2014} that session may hold it (usually a different permission mode) or refuse it, and with no inbox bound here nothing reports back, so never treat silence as agreement"
        };
        let summary = input
            .get("summary")
            .and_then(Value::as_str)
            .filter(|summary| !summary.is_empty())
            .map_or_else(|| crate::scheduled_firing::truncate_width(text, 50), str::to_string);
        let idle_lines = || -> (String, String) {
            if refused_principal {
                return (format!("\n{IDLE_NOT_MADE}{IDLE_MAIN_ONLY}"), "\nNo idle subscription was made (only the main conversation can subscribe).".to_string());
            }
            if !notify {
                if idle_stripped(input, written.as_ref()) {
                    return (format!("\n{IDLE_NOT_MADE}{IDLE_STRIPPED}"), "\nNo idle subscription was made (a permission handler removed it from the call).".to_string());
                }
                return (String::new(), String::new());
            }
            let (model, display) = lines(&subscribe());
            (format!("\n{model}"), format!("\n{display}"))
        };
        return match delivered {
            Ok(crate::peer::Delivery::Accepted) => {
                let (model, display) = idle_lines();
                reply_with(
                    true,
                    format!("\u{201c}{summary}\u{201d} \u{2192} {} ({LOCAL_SESSION}{unread}{via}){model}", target.name),
                    Some(format!("\u{201c}{summary}\u{201d} \u{2192} sent to {} \u{2014} {LOCAL_SESSION}{via_display}{display}", target.name)),
                )
            }
            // The message may have reached the session and may still be
            // delivered; nothing confirms it, so this is neither a success
            // nor a failure, and resending risks a duplicate.
            Ok(crate::peer::Delivery::Unconfirmed(why)) => {
                let (model, display) = idle_lines();
                reply(
                    format!(
                        "Sent to {} ({}), but delivery is unconfirmed: {why}. It may still arrive; do not resend unless that session says it never did.{model}",
                        target.name, target.session_id
                    ),
                    Some(format!("Sent to {} — delivery unconfirmed.{display}", target.name)),
                )
            }
            Err(error) => {
                let nothing = if refused_principal {
                    format!("\nNothing was subscribed either: {IDLE_MAIN_ONLY}")
                } else if idle_stripped(input, written.as_ref()) {
                    format!("\nNothing was subscribed either: {IDLE_STRIPPED}")
                } else if notify {
                    "\nNothing was subscribed either (when a message rides along, the idle subscription is only made after that message is delivered).".to_string()
                } else {
                    String::new()
                };
                reply(
                    format!("Could not deliver to '{}': {error}{nothing}", target.name),
                    Some(format!("Not delivered — '{}': {error}", target.name)),
                )
            }
        };
    }
    // An agent id this session never launched (or can no longer continue)
    // has no transcript to resume from. One whose run mirrored messages in
    // memory was resumed from them by `resume_target`, so this is the id
    // that never ran here.
    if super::task::is_agent_id(to) {
        return reply(
            format!(
                "Agent \"{to}\" could not be resumed: No transcript found for agent ID: {to}. If you read this id in a message from another Claude Code process (e.g. the lead's subagent, seen from a teammate pane), it never ran in this session — reply through \"team-lead\" or the session that sent it instead of the raw id."
            ),
            None,
        );
    }
    let display = format!("Not sent — no agent named '{to}' is reachable.");
    // `remoteControlOffNote` closes a miss that matched no name at all.
    let note = remote_control_off_note().map(|note| format!("\n{note}")).unwrap_or_default();
    if to.split(" [").next().unwrap_or(to) == own_name {
        return reply(
            format!(
                "No agent named '{to}' is reachable.\n('{to}' also addresses this session (\"{own_name}\") itself — if you meant yourself, there is no one to send to.)\nUse ListAgents to see everyone you can message.{note}"
            ),
            Some(display),
        );
    }
    reply(
        format!(
            "No agent named '{to}' is reachable.\nUse ListAgents to see everyone you can message.{note}"
        ),
        Some(display),
    )
}

/// Whether Remote Control would list the other sessions of the account. A
/// relay lists none.
fn remote_control_lists_sessions() -> bool {
    crate::org_state::remote_control_hybrid_reason().is_none()
        && crate::cloud::remote_control_command_listed()
        && !crate::bridge::endpoint::relay_named()
}

fn remote_control_off_note() -> Option<String> {
    let entry = crate::config::startup_entrypoint(!crate::transcript::interactive());
    let off = || {
        !crate::skills::child_session()
            && !crate::bridge::repl::connected()
            && cross_session_messaging()
            && crate::config::growthbook_gate("tengu_ethereal_curry")
            && remote_control_lists_sessions()
            && crate::policy_limits::allowed("allow_remote_control")
    };
    let puppy = || matches!(crate::config::growthbook_feature("tengu_elegant_puppy"), Some(Value::Bool(true)));
    off_note(&entry, off, puppy)
}

fn off_note(entry: &str, off: impl FnOnce() -> bool, puppy: impl FnOnce() -> bool) -> Option<String> {
    let desktop = entry == "claude-desktop";
    if !desktop && entry != "cli" && entry != "claude-vscode" || !off() {
        return None;
    }
    let how = if desktop { "the Remote Control switch in the app" } else { "/remote-control" };
    let missing = if desktop && puppy() { "may be missing from the list" } else { "are not listed" };
    Some(format!(
        "[Cloud sessions and other computers {missing} because Remote Control is off in this session. The user can turn it on with {how}; then list again.]"
    ))
}

pub fn cross_session_messaging() -> bool {
    kite_on(
        crate::runtime_env::var("CLAUDE_CODE_HARBOR_KITE").ok().as_deref(),
        if cfg!(windows) { crate::config::growthbook_feature("tengu_harbor_kite_win") } else { None },
        crate::config::growthbook_feature("tengu_harbor_kite"),
    )
}

fn kite_on(env: Option<&str>, windows_rollout: Option<Value>, rollout: Option<Value>) -> bool {
    if let Some(value) = env {
        return matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
    }
    if matches!(windows_rollout, Some(Value::Bool(false))) {
        return false;
    }
    !matches!(rollout, Some(Value::Bool(false)))
}

pub(crate) fn agent_push_enabled() -> bool {
    if let Some((_, value)) = crate::config::setting_by_source("agentPushNotifEnabled").last() {
        return value.as_bool() == Some(true);
    }
    crate::config::read_global_root().get("agentPushNotifEnabled") == Some(&Value::Bool(true))
}

/// Why a notification is not sent at all: the reason code and the text for the
/// model.
fn push_refusal(persistent: bool, transport: bool) -> Option<(&'static str, &'static str)> {
    if persistent {
        return None;
    }
    if transport && !agent_push_enabled() {
        return Some(("config_off", "Push not sent \u{2014} mobile push is disabled in /config."));
    }
    let presence_checked = !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_NOTIFICATION_PRESENCE_CHECK");
    (presence_checked && crate::notify::user_present()).then_some((
        "user_present",
        "Not sent \u{2014} this terminal is active, so your output here already reaches the user; a separate notification would be redundant.",
    ))
}

pub fn push_notification(rt: &Arc<Runtime>, input: &Value) -> ToolOutput {
    let message = input.get("message").cloned().unwrap_or(Value::Null);
    let sent_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let remote = crate::env_registry::env_bool("CLAUDE_CODE_REMOTE");
    let persistent = remote || (super::bridge_child() && super::sdk_host());
    let transport = persistent || crate::bridge::repl::claude_ai_connected();
    if let Some((reason, text)) = push_refusal(persistent, transport) {
        let mut output = ToolOutput::ok(text);
        output.result = Some(json!({
            "message": message,
            "pushSent": false,
            "localSent": false,
            "disabledReason": reason,
            "sentAt": sent_at,
        }));
        return output;
    }
    let local_sent = rt.interactive;
    if local_sent {
        let text = message.as_str().unwrap_or_default().to_string();
        crate::notify::send(rt, crate::notify::Notification::new(text, "push_notification"));
    }
    if !transport {
        let mut output = ToolOutput::ok(if local_sent {
            "Terminal notification sent. Mobile push not sent (Remote Control inactive)."
        } else {
            "Mobile push not sent (Remote Control inactive)."
        });
        output.result = Some(json!({
            "message": message,
            "pushSent": false,
            "localSent": local_sent,
            "disabledReason": "no_transport",
            "sentAt": sent_at,
        }));
        return output;
    }
    let mut output = ToolOutput::ok(if local_sent {
        "Terminal notification sent. Mobile push requested."
    } else {
        "Mobile push requested."
    });
    output.result = Some(json!({
        "message": message,
        "pushSent": true,
        "localSent": local_sent,
        "sentAt": sent_at,
    }));
    output
}

const CANNOT_SEND: &str = "None of the agents below can be messaged with SendMessage from here: it is not among the tools available to you.";

pub fn list_agents(rt: &Arc<Runtime>) -> ToolOutput {
    let session_id = match rt.current_conversation_id() {
        Ok(id) => id,
        Err(error) => return ToolOutput::err(format!("Could not obtain conversation ID: {error}")),
    };
    let (slug, ref_id) = session_identity(rt);
    let own = if rt.depth > 0 {
        format!(
            "This process's main session is {slug} [{ref_id}] \u{2014} the name OTHER sessions use to message it (it is not listed below; from inside this process, address the main conversation as \"main\")."
        )
    } else {
        format!(
            "This session is {slug} [{ref_id}] \u{2014} the name other sessions use to message it (it is not listed below; a message to it would be a message to yourself)."
        )
    };
    let can_send = crate::tool_pool::enabled(rt).iter().any(|name| name == "SendMessage");
    let mut texts: Vec<String> = Vec::new();
    let mut sections: Vec<Value> = Vec::new();
    let subagents = super::task::listed_subagents(rt);
    if !subagents.is_empty() {
        let now = std::time::Instant::now();
        let rows: Vec<String> = subagents
            .iter()
            .map(|agent| {
                let age = now.saturating_duration_since(agent.started).as_millis() as u64;
                format!(
                    "  {}  \u{b7}  {}  \u{b7}  {}  \u{b7}  started {} ago",
                    agent.id,
                    agent.agent_type,
                    agent.status,
                    crate::goal::most_significant(age)
                )
            })
            .collect();
        texts.push(format!("Subagents ({}):\n{}", rows.len(), rows.join("\n")));
        sections.push(json!({
            "kind": "subagents",
            "total": subagents.len(),
            "rows": subagents.iter().take(100).map(|agent| json!({
                "id": agent.id,
                "type": agent.agent_type,
                "status": agent.status,
            })).collect::<Vec<_>>(),
        }));
    }
    let sessions: Vec<crate::peer::PeerSession> = crate::peer::sessions()
        .into_iter()
        .filter(|session| session.pid != std::process::id() && session.session_id != session_id)
        .collect();
    if !sessions.is_empty() {
        let mut lines = vec!["Other sessions on this machine:".to_string()];
        for session in &sessions {
            lines.push(format!(
                "- {} [{}] · {} · {}",
                session.name, session.session_id, session.status, session.cwd
            ));
        }
        texts.push(lines.join("\n"));
        sections.push(json!({
            "title": "Other sessions",
            "entries": sessions.iter().map(|session| json!({
                "name": session.name,
                "sessionId": session.session_id,
                "status": session.status,
                "cwd": session.cwd,
            })).collect::<Vec<_>>(),
        }));
    }
    let listing = if texts.is_empty() {
        if can_send {
            format!("{own}\n\nNo reachable agents \u{2014} no other Claude session is running on this machine right now (peer messaging itself is available; a session appears here once it is started).")
        } else {
            format!("{own}\n\nNo reachable agents \u{2014} no other Claude session is running on this machine right now.")
        }
    } else {
        let note = if can_send { String::new() } else { format!("{CANNOT_SEND}\n\n") };
        format!("{note}{own}\n\n{}", texts.join("\n\n"))
    };
    let listing = match remote_control_off_note() {
        Some(note) if listing.encode_utf16().count() + 2 + note.encode_utf16().count() <= LISTING_CAP => format!("{listing}\n\n{note}"),
        _ => listing,
    };
    let mut output = ToolOutput::ok(listing.clone());
    output.result = Some(json!({ "listing": listing, "sections": sections, "notes": [] }));
    output
}

const LISTING_CAP: usize = 10_000;

#[cfg(test)]
mod remote_control_note_tests {
    use super::off_note;

    #[test]
    fn the_off_note_names_where_to_turn_remote_control_on() {
        let cli = "[Cloud sessions and other computers are not listed because Remote Control is off in this session. The user can turn it on with /remote-control; then list again.]";
        assert_eq!(off_note("cli", || true, || true).as_deref(), Some(cli));
        assert_eq!(off_note("claude-vscode", || true, || false).as_deref(), Some(cli));
        assert_eq!(
            off_note("claude-desktop", || true, || true).as_deref(),
            Some("[Cloud sessions and other computers may be missing from the list because Remote Control is off in this session. The user can turn it on with the Remote Control switch in the app; then list again.]")
        );
        assert_eq!(off_note("sdk-cli", || true, || false), None);
        assert_eq!(off_note("cli", || false, || false), None);
    }
}

#[cfg(test)]
mod stop_result_tests {
    #[test]
    fn task_stop_shows_the_model_a_long_command_by_its_start_and_end_and_records_it_whole() {
        let command = format!("{}{}", "a".repeat(700), "z".repeat(700));
        let output = super::stopped("b1", "local_bash", &command);
        let wire: serde_json::Value = serde_json::from_str(&output.content).expect("json content");
        let clipped = format!("{}\n\n... [600 characters truncated] ...\n\n{}", "a".repeat(500), "z".repeat(300));
        assert_eq!(wire["command"], clipped.as_str());
        let message = wire["message"].as_str().expect("message");
        assert!(message.starts_with("Successfully stopped task: b1 (aaaa") && message.contains("characters truncated] ...") && message.len() < 900, "{message}");
        let recorded = output.result.expect("recorded result");
        assert_eq!(recorded["command"], command.as_str());
        assert_eq!(recorded["message"], format!("Successfully stopped task: b1 ({command})").as_str());
        let short = super::stopped("b2", "local_bash", "sleep 5");
        assert_eq!(short.content, r#"{"message":"Successfully stopped task: b2 (sleep 5)","task_id":"b2","task_type":"local_bash","command":"sleep 5"}"#);
    }
}

#[cfg(test)]
mod rewrite_tests {
    use super::*;

    #[test]
    fn a_send_a_permission_handler_emptied_is_refused_not_subscribed() {
        let written = json!({"to": "peer", "message": "ship it", "notify_when_idle": true});
        let blanked = json!({"to": "peer", "message": "  ", "notify_when_idle": true});
        assert_eq!(
            emptied_refusal(&blanked, Some(&written), false),
            Some("A permission handler emptied this message; nothing was sent, and no idle subscription was made (a blanked delivery is never reinterpreted as a pure subscription \u{2014} send notify_when_idle without a message if that is what you want).")
        );
        assert_eq!(
            emptied_refusal(&blanked, Some(&written), true),
            Some("A permission handler emptied this message; nothing was sent, and no idle subscription was made.")
        );
        let pure = json!({"to": "peer", "message": "", "notify_when_idle": "true"});
        let stripped = json!({"to": "peer", "message": ""});
        assert_eq!(
            emptied_refusal(&stripped, Some(&pure), false),
            Some("A permission handler rewrote this call so that nothing was left to send or subscribe; nothing was sent.")
        );
        assert_eq!(emptied_refusal(&pure, Some(&pure), false), None);
        assert_eq!(emptied_refusal(&blanked, None, false), None);
        let delivered = json!({"to": "peer", "message": "ship it"});
        assert_eq!(emptied_refusal(&delivered, Some(&written), false), None);
        assert!(idle_stripped(&delivered, Some(&written)));
        assert!(!idle_stripped(&written, Some(&written)));
        assert!(!idle_stripped(&delivered, None));
    }
}
