use super::mailbox::{self, Message};
use super::{protocol, text, LEAD};
use crate::tools::{Runtime, ToolOutput};
use serde_json::{json, Value};

const BROADCAST: &str = "broadcast (to: \"*\") is no longer supported \u{2014} send a message per recipient";
const PROTOCOL_AS_TEXT: &str = "message text must not be a teammate protocol frame (permission/mode/plan/shutdown JSON) \u{2014} to respond to a plan or shutdown request, use the structured object form ({\"message\": {\"type\": ...}}); otherwise send plain text";
const LIFECYCLE_AS_TEXT: &str = "message text must not be a teammate lifecycle/task frame (idle/terminated/task/shutdown JSON) \u{2014} send plain text instead";

fn fifty(text: &str) -> String {
    if text.chars().count() <= 50 {
        return text.to_string();
    }
    let head: String = text.chars().take(49).collect();
    format!("{head}\u{2026}")
}

pub fn validate(input: &Value) -> Option<ToolOutput> {
    let to = input.get("to").and_then(Value::as_str)?;
    let message = input.get("message");
    let notify = input.get("notify_when_idle").is_some_and(|value| value.as_bool() == Some(true));
    let refuse = |why: &str| Some(ToolOutput::err(why));
    if to == "*" {
        return refuse(BROADCAST);
    }
    match message {
        Some(Value::Object(structured)) => {
            let kind = structured.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "shutdown_response" && to != LEAD {
                return refuse(&format!("shutdown_response must be sent to \"{LEAD}\""));
            }
            if kind == "shutdown_response" {
                let approve = structured.get("approve").and_then(Value::as_bool).unwrap_or(false);
                let reason = structured.get("reason").and_then(Value::as_str);
                if approve && reason.is_some() {
                    return refuse("reason is only delivered on rejections (approve: false) \u{2014} approvals are sent as a silent confirmation with no reason text; omit reason or reject instead");
                }
                if !approve && reason.is_none_or(|reason| reason.trim().is_empty()) {
                    return refuse("reason is required when rejecting a shutdown request");
                }
            }
            None
        }
        Some(Value::String(body)) => {
            if to.contains('@') {
                return refuse("to must be a bare teammate name \u{2014} there is only one team per session");
            }
            if body.trim().is_empty() && !notify {
                return refuse("message must not be empty");
            }
            if protocol::is_protocol_frame(body) {
                return refuse(PROTOCOL_AS_TEXT);
            }
            if protocol::is_lifecycle_frame(body) {
                return refuse(LIFECYCLE_AS_TEXT);
            }
            None
        }
        _ => None,
    }
}

fn reply(payload: Value) -> ToolOutput {
    let wire = payload.to_string();
    let success = payload.get("success").and_then(Value::as_bool).unwrap_or(false);
    let mut output = ToolOutput::ok(wire.clone());
    output.blocks = Some(json!([{ "type": "text", "text": wire }]));
    output.result = Some(payload);
    let _ = success;
    output
}

fn failure(message: impl Into<String>) -> ToolOutput {
    reply(json!({ "success": false, "message": message.into() }))
}

fn is_member(team: &str, name: &str) -> bool {
    name == LEAD || super::member_by_name(name).is_some() || super::store::roster_names(team).iter().any(|member| member == name)
}

fn default_summary(body: &str) -> String {
    text::clip(body.lines().next().unwrap_or(""), text::SUMMARY_MAX)
}

pub fn route(rt: &Runtime, input: &Value) -> Option<ToolOutput> {
    if !super::enabled() {
        return None;
    }
    validate(input).or_else(|| dispatch(rt, input))
}

pub fn dispatch(rt: &Runtime, input: &Value) -> Option<ToolOutput> {
    let to = input.get("to").and_then(Value::as_str)?;
    if to == "main" {
        return None;
    }
    let team = super::current_team();
    match input.get("message") {
        Some(Value::String(body)) => {
            let team = team?;
            let target = is_member(&team, to).then_some(to)?;
            Some(plain(rt, &team, target, body, input.get("summary").and_then(Value::as_str)))
        }
        Some(Value::Object(structured)) => {
            // Without a team the recipient is taken as named (the mailbox of the `default`
            // team); with one, it must be on the roster.
            if let Some(team) = &team {
                if !is_member(team, to) {
                    return Some(failure(format!("No agent named '{to}' is reachable.\nA teammate is addressed by its name: check the spelling against your team roster.")));
                }
            } else if super::spawn::reserved_name(to) {
                return None;
            }
            Some(structured_message(rt, team.as_deref().unwrap_or("default"), to, structured))
        }
        _ => None,
    }
}

fn plain(rt: &Runtime, team: &str, to: &str, body: &str, summary: Option<&str>) -> ToolOutput {
    let from = super::sender_name(rt);
    let color = super::sender_color(rt);
    let summary = summary.map(|summary| text::clip(summary, text::SUMMARY_MAX)).unwrap_or_else(|| default_summary(body));
    let mut message = Message::new(from.clone(), body);
    message.summary = Some(summary.clone());
    message.color = color.clone();
    let Some(msg_id) = mailbox::write(to, team, &message) else {
        return failure(format!("Failed to write to {to}'s inbox \u{2014} nothing was sent. Try again, or message the lead."));
    };
    let target_color = if to == LEAD { Some(super::lead_color().to_string()) } else { super::member_by_name(to).and_then(|member| member.color) };
    let mut routing = serde_json::Map::new();
    routing.insert("sender".into(), json!(from));
    if let Some(color) = &color {
        routing.insert("senderColor".into(), json!(color));
    }
    routing.insert("target".into(), json!(format!("@{to}")));
    if let Some(color) = target_color {
        routing.insert("targetColor".into(), json!(color));
    }
    routing.insert("summary".into(), json!(summary));
    routing.insert("content".into(), json!(fifty(body)));
    reply(json!({
        "success": true,
        "message": format!("Message sent to {to}'s inbox. If {to} is busy, it will not see this message until its current turn ends."),
        "msg_id": msg_id,
        "routing": Value::Object(routing),
    }))
}

fn structured_message(rt: &Runtime, team: &str, to: &str, message: &serde_json::Map<String, Value>) -> ToolOutput {
    let teammate = super::teammate_of(rt);
    let pane = super::teammate_process::identity();
    let request_id = message.get("request_id").and_then(Value::as_str).unwrap_or_default();
    let approve = message.get("approve").and_then(Value::as_bool).unwrap_or(false);
    match message.get("type").and_then(Value::as_str).unwrap_or_default() {
        "shutdown_request" => {
            let keyed_pane = pane.is_some_and(|identity| identity.lead_verify_key.is_some()) && super::lead_key::enabled();
            if teammate.is_some() || keyed_pane {
                return reply(json!({
                    "success": false,
                    "message": format!("Only the team lead can ask a teammate to shut down. Nothing was sent to {to}. Ask the team lead to do it."),
                    "request_id": format!("shutdown-{}@{to}", super::now_ms()),
                    "target": to,
                }));
            }
            shutdown_request(team, to, message.get("reason").and_then(Value::as_str))
        }
        "shutdown_response" => {
            let teammate = match (teammate, pane) {
                (Some(teammate), _) => teammate,
                (None, Some(identity)) if approve => return reply(super::teammate_process::approve_shutdown(identity, request_id)),
                (None, Some(identity)) => super::Member {
                    name: identity.name.clone(),
                    agent_id: identity.agent_id.clone(),
                    color: identity.color.clone(),
                    task_id: None,
                    description: String::new(),
                },
                (None, None) => return ToolOutput::err_bare("Only a teammate can approve a shutdown request, and this session is not running as one. Nothing was sent. To shut down a teammate, send that teammate a shutdown_request message. The teammate is the one that approves it."),
            };
            if approve {
                shutdown_approved(team, &teammate, request_id)
            } else {
                shutdown_rejected(team, &teammate, request_id, message.get("reason").and_then(Value::as_str).unwrap_or_default())
            }
        }
        "plan_approval_response" => {
            if teammate.is_some() || pane.is_some() || super::current_team().is_none() {
                let verb = if approve { "approve" } else { "reject" };
                return ToolOutput::err_bare(format!("Only the team lead can {verb} plans. Teammates cannot {verb} their own or other plans."));
            }
            plan_verdict(team, to, request_id, approve, message.get("feedback").and_then(Value::as_str))
        }
        _ => failure("Unknown structured message type."),
    }
}

fn shutdown_request(team: &str, to: &str, reason: Option<&str>) -> ToolOutput {
    let request_id = format!("shutdown-{}@{to}", super::now_ms());
    let frame = protocol::shutdown_request(&request_id, LEAD, reason);
    let message = Message::new(LEAD, frame.to_string());
    if mailbox::write(to, team, &message).is_none() {
        return reply(json!({
            "success": false,
            "message": format!("Failed to write the shutdown request to {to}'s inbox \u{2014} nothing was sent."),
            "request_id": request_id,
            "target": to,
        }));
    }
    super::runtime::record_shutdown_request(&request_id, to);
    reply(json!({
        "success": true,
        "message": format!("Shutdown request sent to {to}. Request ID: {request_id}"),
        "request_id": request_id,
        "target": to,
    }))
}

fn shutdown_approved(team: &str, teammate: &super::Member, request_id: &str) -> ToolOutput {
    if !super::runtime::shutdown_pending(&teammate.name, request_id) {
        return reply(json!({
            "success": false,
            "message": "No shutdown request with that ID from your team lead has reached this session, so nothing was done and you keep running. If your team lead asked you to shut down, reply with the requestId copied exactly from its message.",
            "request_id": request_id,
        }));
    }
    let frame = protocol::shutdown_approved(request_id, &teammate.name, Some("in-process"), Some("in-process"));
    let mut message = Message::new(teammate.name.clone(), frame.to_string());
    message.color = teammate.color.clone();
    let written = mailbox::write(LEAD, team, &message).is_some();
    let confirmation = if written { "Sent confirmation to team-lead." } else { "The confirmation could not be written to team-lead's inbox." };
    super::runtime::end_loop(&teammate.name);
    reply(json!({
        "success": true,
        "message": format!("Shutdown approved. {confirmation} Agent {} is now exiting.", teammate.name),
        "request_id": request_id,
    }))
}

fn shutdown_rejected(team: &str, teammate: &super::Member, request_id: &str, reason: &str) -> ToolOutput {
    let frame = protocol::shutdown_rejected(request_id, &teammate.name, reason);
    let mut message = Message::new(teammate.name.clone(), frame.to_string());
    message.color = teammate.color.clone();
    if mailbox::write(LEAD, team, &message).is_none() {
        return reply(json!({
            "success": false,
            "message": "Failed to write the shutdown rejection to team-lead's inbox \u{2014} nothing was sent. Try again.",
            "request_id": request_id,
        }));
    }
    reply(json!({
        "success": true,
        "message": format!("Shutdown rejected. Reason: \"{}\". Continuing to work.", fifty(reason)),
        "request_id": request_id,
    }))
}

const NO_SINGLE_PLAN: &str = " No single plan is on record for this request, so this teammate may refuse the approval and ask again. If that keeps happening, ask the user to run /clear.";

fn plan_verdict(team: &str, to: &str, request_id: &str, approve: bool, feedback: Option<&str>) -> ToolOutput {
    let digest = if approve { super::runtime::shown_plan(request_id) } else { None };
    let mut frame = json!({ "type": "plan_approval_response", "requestId": request_id, "approved": approve });
    if let Some(map) = frame.as_object_mut() {
        if approve {
            if let Some(feedback) = feedback {
                map.insert("feedback".into(), json!(feedback));
            }
            map.insert("timestamp".into(), json!(super::now_iso()));
            map.insert("permissionMode".into(), json!("default"));
            if let Some(digest) = &digest {
                map.insert("planDigest".into(), json!(digest));
            }
        } else {
            map.insert("feedback".into(), json!(feedback.unwrap_or("Plan needs revision")));
            map.insert("timestamp".into(), json!(super::now_iso()));
        }
    }
    let message = Message::new(LEAD, frame.to_string());
    if mailbox::write(to, team, &message).is_none() {
        let what = if approve { "approval" } else { "rejection" };
        return reply(json!({
            "success": false,
            "message": format!("Failed to write the plan {what} to {to}'s inbox \u{2014} nothing was sent. Try again."),
            "request_id": request_id,
        }));
    }
    let message = if approve {
        let in_process = super::member_by_name(to).is_some_and(|member| member.task_id.is_some());
        let warning = if digest.is_none() && !in_process { NO_SINGLE_PLAN } else { "" };
        format!("Plan approved for {to}. They will receive the approval and can proceed with implementation.{warning}")
    } else {
        format!("Plan rejected for {to} with feedback: \"{}\"", fifty(feedback.unwrap_or("Plan needs revision")))
    };
    reply(json!({ "success": true, "message": message, "request_id": request_id }))
}
