use super::mailbox::{self, Entry, Message};
use super::protocol::{self, Idle};
use super::{lead_key, store, text, LEAD};
use crate::agent::{PermissionResponse, PermissionUpdate};
use crate::tools::{Runtime, ToolOutput};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::oneshot;

pub const POLL_MS: u64 = 1000;
const REPLAY_WINDOW_MS: u64 = 120_000;
pub const UNVERIFIED_VERDICT: &str = "Your team lead's answer to this request could not be verified, so it was not used and the request did not go ahead. If the team lead restarted, asking again will not help, and the person must start a new teammate.";
pub const UNDELIVERED_REQUEST: &str = "The permission request could not be delivered to the team lead (mailbox write failed). Retry the tool call, or ask the lead directly.";
const UNBOUND_PLAN_VERDICT: &str = "No plan request is waiting for this verdict. Call ExitPlanMode to submit the plan for approval.";
const MISMATCHED_PLAN_VERDICT: &str = "The team lead's answer did not match this plan request, so it was not used. Call ExitPlanMode again to resubmit your plan for approval.";

#[derive(Clone, Debug, Default)]
pub struct Identity {
    pub agent_id: String,
    pub name: String,
    pub team: String,
    pub color: Option<String>,
    pub plan_mode_required: bool,
    pub parent_session_id: Option<String>,
    pub lead_verify_key: Option<String>,
    pub agent_type: Option<String>,
}

static IDENTITY: OnceLock<Identity> = OnceLock::new();
static ORIGIN_MS: OnceLock<u64> = OnceLock::new();

pub fn init(identity: Identity) {
    ORIGIN_MS.get_or_init(super::now_ms);
    let _ = IDENTITY.set(identity);
}

pub fn identity() -> Option<&'static Identity> {
    IDENTITY.get()
}

pub fn with_addendum(append: Option<String>) -> Option<String> {
    if identity().is_none() {
        return append;
    }
    let addendum = format!("\n\n{}", text::TEAMMATE_SECTION);
    Some(match append {
        Some(own) if !own.is_empty() => format!("{own}\n\n{addendum}"),
        _ => addendum,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provenance {
    Verified,
    Forged,
    Unverifiable,
}

fn earliest(origin_ms: u64, key_ms: u64) -> u64 {
    if origin_ms <= key_ms + REPLAY_WINDOW_MS {
        origin_ms.saturating_sub(REPLAY_WINDOW_MS)
    } else {
        origin_ms
    }
}

fn stamp_ms(timestamp: &str) -> Option<u64> {
    let parsed = chrono::DateTime::parse_from_rfc3339(timestamp).ok()?;
    u64::try_from(parsed.timestamp_millis()).ok()
}

fn frame_type(text: &str) -> Option<String> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(frame)) => frame.get("type").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

pub(crate) fn classify(entries: &[Entry], key: Option<&str>, origin_ms: u64, spent: &mut HashSet<String>) -> Vec<Provenance> {
    let mut seen: HashSet<String> = HashSet::new();
    entries
        .iter()
        .map(|entry| {
            if let Some(id) = entry.msg_id.as_ref().filter(|id| !seen.contains(*id)) {
                let earlier = spent.contains(id);
                let now = !earlier
                    && key.is_some_and(|key| {
                        lead_key::key_time(key).is_some_and(|issued| {
                            matches!(entry.from.as_str(), "team-lead" | "user" | "system")
                                && stamp_ms(&entry.timestamp).is_some_and(|stamp| stamp >= earliest(origin_ms, issued))
                                && matches!(mailbox::value_of(entry), Value::Object(envelope) if lead_key::verify(key, &envelope))
                        })
                    });
                if earlier || now {
                    seen.insert(id.clone());
                    spent.insert(id.clone());
                    return Provenance::Verified;
                }
            }
            let claims_lead = key.is_some()
                && (lead_key::signed_sender(&entry.from)
                    || (lead_key::enabled() && frame_type(&entry.text).as_deref() == Some("shutdown_request")));
            if claims_lead { Provenance::Forged } else { Provenance::Unverifiable }
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ApprovedRequest {
    pub tool_use_id: String,
    pub tool_name: String,
    pub input_digest: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Binding {
    pub tool_use_id: Option<String>,
    pub approved_request: Option<ApprovedRequest>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Settle {
    Approved { updated_input: Option<Value>, updates: Vec<Value>, binding: Binding },
    Rejected { feedback: Option<String>, binding: Binding },
    Unverified,
    Undelivered,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PendingPlan {
    pub request_id: String,
    pub answered: bool,
    pub digest: String,
}

#[derive(Debug, Default)]
pub(crate) struct Routed {
    pub deliver: Vec<String>,
    pub settle: Vec<(String, Settle)>,
    pub mode: Option<String>,
    pub lead_shutdowns: Vec<String>,
}

fn render(entry: &Entry, text: &str, forged: bool) -> String {
    let body = if forged { text.to_string() } else { text::with_shutdown_instructions(text, &entry.from) };
    text::teammate_message(&entry.from, &body, entry.color.as_deref(), entry.summary.as_deref(), forged)
}

fn quoted(text: Option<&str>) -> String {
    text.map_or_else(|| "undefined".to_string(), |text| Value::from(text).to_string())
}

fn malformed(path: &str) -> Option<(String, Settle)> {
    crate::skills::debug_log_at("WARN", &format!("[TeammateMailbox] Dropping malformed permission_response frame: {path}: Invalid input"));
    None
}

fn permission_response(text: &str) -> Option<(String, Settle)> {
    let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(text) else { return None };
    if frame.get("type").and_then(Value::as_str) != Some("permission_response") {
        return None;
    }
    let Some(request_id) = frame.get("request_id").and_then(Value::as_str).filter(|id| !id.is_empty()) else { return malformed("request_id") };
    let tool_use_id = match frame.get("tool_use_id") {
        None => None,
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => return malformed("tool_use_id"),
    };
    let approved_request = match frame.get("approved_request") {
        None => None,
        Some(Value::Object(request)) => {
            let field = |key: &str| request.get(key).and_then(Value::as_str).map(str::to_string);
            match (field("tool_use_id"), field("tool_name"), field("input_digest")) {
                (Some(tool_use_id), Some(tool_name), Some(input_digest)) => Some(ApprovedRequest { tool_use_id, tool_name, input_digest }),
                _ => return malformed("approved_request"),
            }
        }
        Some(_) => return malformed("approved_request"),
    };
    let binding = Binding { tool_use_id, approved_request };
    let settle = match frame.get("subtype").and_then(Value::as_str) {
        Some("success") => {
            let response = frame.get("response");
            let updated_input = response.and_then(|response| response.get("updated_input")).filter(|value| value.is_object()).cloned();
            let updates = response.and_then(|response| response.get("permission_updates")).and_then(Value::as_array).cloned().unwrap_or_default();
            Settle::Approved { updated_input, updates, binding }
        }
        Some("error") => match frame.get("error").and_then(Value::as_str) {
            Some(error) => Settle::Rejected { feedback: Some(error.to_string()), binding },
            None => return malformed("error"),
        },
        _ => return malformed("subtype"),
    };
    Some((request_id.to_string(), settle))
}

#[derive(Debug, PartialEq, Eq)]
enum PlanBinding {
    Unbound,
    AlreadyAnswered,
    Mismatch,
    DigestMismatch,
    Bound,
}

fn bind_plan(pending: Option<&PendingPlan>, response: &protocol::PlanResponse, keyed: bool) -> PlanBinding {
    let Some(pending) = pending else { return PlanBinding::Unbound };
    if pending.answered {
        PlanBinding::AlreadyAnswered
    } else if pending.request_id != response.request_id {
        PlanBinding::Mismatch
    } else if keyed && response.approved && response.plan_digest.as_deref() != Some(pending.digest.as_str()) {
        PlanBinding::DigestMismatch
    } else {
        PlanBinding::Bound
    }
}

pub(crate) fn route(identity: &Identity, entries: &[Entry], provenance: &[Provenance], plan_mode: bool, pending_plan: &mut Option<PendingPlan>) -> Routed {
    let keyed = identity.lead_verify_key.is_some();
    let mut routed = Routed::default();
    for (entry, provenance) in entries.iter().zip(provenance) {
        let kind = frame_type(&entry.text);
        if *provenance == Provenance::Forged {
            if keyed {
                // A forged verdict refuses the call it claims to answer.
                if let Some((request_id, _)) = permission_response(&entry.text) {
                    routed.settle.push((request_id, Settle::Unverified));
                }
                // One that claims to rule on the waiting plan answers it as a refusal, in the
                // lead's name, in its place.
                if let Some(response) = protocol::parse_plan_response(&entry.text) {
                    if let Some(pending) = pending_plan.as_mut().filter(|pending| !pending.answered && pending.request_id == response.request_id) {
                        pending.answered = true;
                        let refused = protocol::PlanResponse { approved: false, feedback: Some(UNVERIFIED_VERDICT.to_string()), plan_digest: None, request_id: response.request_id };
                        routed.deliver.push(text::teammate_message(LEAD, &protocol::plan_verdict_text(&refused), None, None, false));
                        continue;
                    }
                }
            }
            // The entry itself still reaches the model, marked `verified="false"`.
            routed.deliver.push(render(entry, &entry.text, true));
            continue;
        }
        match kind.as_deref() {
            Some("permission_response") => {
                if entry.from != LEAD {
                    crate::skills::debug_log_line(&format!("[InboxPoller] Ignoring permission response from non-team-lead: {}", entry.from));
                    continue;
                }
                if let Some(answer) = permission_response(&entry.text) {
                    routed.settle.push(answer);
                }
            }
            Some("shutdown_request") if protocol::parse_shutdown_request(&entry.text).is_some() => {
                if keyed && *provenance == Provenance::Verified {
                    if let Some(request) = protocol::parse_shutdown_request(&entry.text) {
                        routed.lead_shutdowns.push(request.request_id);
                    }
                }
                routed.deliver.push(render(entry, &entry.text, false));
            }
            Some("plan_approval_response") if identity.plan_mode_required && protocol::parse_plan_response(&entry.text).is_some() => {
                if entry.from != LEAD {
                    crate::skills::debug_log_line(&format!("[InboxPoller] Ignoring plan approval response from non-team-lead: {}", entry.from));
                    continue;
                }
                if !plan_mode {
                    crate::skills::debug_log_line("[InboxPoller] Ignoring plan approval response while not in plan mode");
                    continue;
                }
                let Some(response) = protocol::parse_plan_response(&entry.text) else { continue };
                let binding = bind_plan(pending_plan.as_ref(), &response, keyed);
                if binding == PlanBinding::Unbound && keyed {
                    let refused = protocol::PlanResponse { approved: false, feedback: Some(UNBOUND_PLAN_VERDICT.to_string()), plan_digest: None, request_id: response.request_id };
                    routed.deliver.push(render(entry, &protocol::plan_verdict_text(&refused), false));
                    continue;
                }
                if binding == PlanBinding::AlreadyAnswered {
                    let waiting = pending_plan.as_ref().map(|pending| pending.request_id.as_str());
                    crate::skills::debug_log_line(&format!(
                        "[InboxPoller] Ignoring plan approval response {}: the pending request {} was already answered",
                        quoted(Some(&response.request_id)),
                        quoted(waiting),
                    ));
                    continue;
                }
                if let Some(pending) = pending_plan.as_mut() {
                    pending.answered = true;
                }
                if matches!(binding, PlanBinding::Mismatch | PlanBinding::DigestMismatch) {
                    let waiting = pending_plan.as_ref().map(|pending| pending.request_id.clone());
                    crate::skills::debug_log_at("WARN", &if binding == PlanBinding::Mismatch {
                        format!(
                            "[InboxPoller] Plan approval response {} does not name the pending plan request {}; resolving the wait as a rejection",
                            quoted(Some(&response.request_id)),
                            quoted(waiting.as_deref()),
                        )
                    } else {
                        format!(
                            "[InboxPoller] Plan approval {} does not carry the digest of the plan this worker mailed; resolving the wait as a rejection",
                            quoted(Some(&response.request_id)),
                        )
                    });
                    let refused = protocol::PlanResponse { approved: false, feedback: Some(MISMATCHED_PLAN_VERDICT.to_string()), plan_digest: None, request_id: response.request_id };
                    routed.deliver.push(render(entry, &protocol::plan_verdict_text(&refused), false));
                    continue;
                }
                crate::skills::debug_log_line(&format!("[InboxPoller] Received plan approval response from team-lead: approved={}", response.approved));
                if response.approved {
                    let granted = serde_json::from_str::<Value>(&entry.text).ok().and_then(|frame| frame.get("permissionMode").and_then(Value::as_str).map(str::to_string));
                    routed.mode = Some(granted.unwrap_or_else(|| "default".to_string()));
                } else {
                    crate::skills::debug_log_line(&format!("[InboxPoller] Plan rejected by team lead: {}", response.feedback.as_deref().filter(|text| !text.is_empty()).unwrap_or("No feedback provided")));
                }
                routed.deliver.push(render(entry, &protocol::plan_verdict_text(&response), false));
            }
            Some("team_permission_update") => crate::skills::debug_log_line("[InboxPoller] Dropping team_permission_update message: permission rules are never accepted from the inbox"),
            Some("mode_set_request") => crate::skills::debug_log_line("[InboxPoller] Dropping mode_set_request message: permission mode changes are never accepted from the inbox"),
            _ if protocol::is_protocol_frame(&entry.text) => {
                crate::skills::debug_log_line(&format!("[InboxPoller] Dropping unrouted protocol frame from {}", entry.from));
            }
            _ => routed.deliver.push(render(entry, &entry.text, false)),
        }
    }
    routed
}

struct Waiting {
    reply: oneshot::Sender<PermissionResponse>,
    tool_use_id: Option<String>,
    tool_name: String,
    input_digest: String,
}

#[derive(Default)]
struct State {
    spent: HashSet<String>,
    prompts: Vec<String>,
    waiting: HashMap<String, Waiting>,
    shown: Option<(String, String)>,
    lead_shutdowns: HashSet<String>,
    pending_plan: Option<PendingPlan>,
}

static STATE: std::sync::LazyLock<Mutex<State>> = std::sync::LazyLock::new(Mutex::default);

fn state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(&mut STATE.lock().unwrap_or_else(|error| error.into_inner()))
}

pub fn start(rt: Arc<Runtime>) {
    let Some(identity) = identity() else { return };
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let inbox = store::inbox_path(&identity.team, &identity.name);
        super::runtime::watch_inboxes(
            move || vec![inbox.clone()],
            std::time::Duration::from_millis(POLL_MS),
            move || {
                poll(&rt);
                None
            },
        );
    });
}

pub fn poll(rt: &Runtime) {
    let Some(identity) = identity() else { return };
    let unread = mailbox::read_unread(&identity.name, &identity.team);
    if unread.is_empty() {
        return;
    }
    crate::skills::debug_log_line(&format!("[InboxPoller] Found {} unread message(s)", unread.len()));
    let origin = ORIGIN_MS.get().copied().unwrap_or_else(super::now_ms);
    let provenance = state(|state| classify(&unread, identity.lead_verify_key.as_deref(), origin, &mut state.spent));
    let plan_mode = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode == crate::permissions::Mode::Plan;
    let mut pending_plan = state(|state| state.pending_plan.clone());
    let routed = route(identity, &unread, &provenance, plan_mode, &mut pending_plan);
    if !mailbox::mark_read(&identity.name, &identity.team, Some(&unread)) {
        crate::skills::debug_log_line(&format!("[InboxPoller] Could not mark {} inbox message(s) read; they stay unread and are retried next poll", unread.len()));
        return;
    }
    for (request_id, settle) in routed.settle {
        settle_request(&request_id, settle);
    }
    if let Some(mode) = routed.mode {
        enter_mode(rt, identity, &mode);
    }
    let woke = !routed.deliver.is_empty();
    state(|state| {
        state.pending_plan = pending_plan;
        state.lead_shutdowns.extend(routed.lead_shutdowns);
        state.prompts.extend(routed.deliver);
    });
    // The idle session takes the prompt on its next pass; that pass comes now.
    if woke {
        crate::tui::wake();
    }
}

fn enter_mode(rt: &Runtime, identity: &Identity, granted: &str) {
    let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
    let mode = crate::permissions::Mode::parse(granted)
        .filter(|mode| *mode != crate::permissions::Mode::BypassPermissions || policy.bypass_available)
        .unwrap_or(crate::permissions::Mode::Default);
    policy.mode = mode;
    drop(policy);
    store::set_member_field(&identity.team, &identity.name, "mode", json!(mode.as_str()));
}

pub fn take_prompt() -> Option<String> {
    let blocks = state(|state| std::mem::take(&mut state.prompts));
    (!blocks.is_empty()).then(|| blocks.join("\n\n"))
}

pub fn lead_requested_shutdown(request_id: &str) -> bool {
    state(|state| state.lead_shutdowns.contains(request_id))
}

static EXIT: AtomicBool = AtomicBool::new(false);

pub fn exit_requested() -> bool {
    EXIT.load(Ordering::SeqCst)
}

pub(crate) fn approve_shutdown(identity: &Identity, request_id: &str) -> Value {
    if identity.lead_verify_key.is_some() && lead_key::enabled() && !lead_requested_shutdown(request_id) {
        return json!({
            "success": false,
            "message": "No shutdown request with that ID from your team lead has reached this session, so nothing was done and you keep running. If your team lead asked you to shut down, reply with the requestId copied exactly from its message.",
            "request_id": request_id,
        });
    }
    crate::skills::debug_log_line(&format!("[SendMessageTool] handleShutdownApproval: teamName={}, agentId={}, agentName={}", identity.team, identity.agent_id, identity.name));
    let member = store::read_config(&identity.team).and_then(|config| {
        config.get("members").and_then(Value::as_array)?.iter().find(|member| member.get("agentId").and_then(Value::as_str) == Some(identity.agent_id.as_str())).cloned()
    });
    let field = |key: &str| member.as_ref().and_then(|member| member.get(key)).and_then(Value::as_str).map(str::to_string);
    let (pane_id, backend) = (field("tmuxPaneId"), field("backendType"));
    let frame = protocol::shutdown_approved(request_id, &identity.name, pane_id.as_deref(), backend.as_deref());
    let mut message = Message::new(identity.name.clone(), frame.to_string());
    message.color = identity.color.clone();
    let written = mailbox::write(LEAD, &identity.team, &message).is_some();
    let confirmation = if written { "Sent confirmation to team-lead." } else { "The confirmation could not be written to team-lead's inbox." };
    EXIT.store(true, Ordering::SeqCst);
    json!({
        "success": true,
        "message": format!("Shutdown approved. {confirmation} Agent {} is now exiting.", identity.name),
        "request_id": request_id,
    })
}

pub fn submit_plan(plan: Option<&str>, path: Option<&std::path::Path>) -> Option<ToolOutput> {
    let identity = identity().filter(|identity| identity.plan_mode_required)?;
    Some(mail_plan(identity, plan, path))
}

fn mail_plan(identity: &Identity, plan: Option<&str>, path: Option<&std::path::Path>) -> ToolOutput {
    let file = path.map_or_else(|| "undefined".to_string(), |path| path.display().to_string());
    let Some(plan) = plan.filter(|plan| !plan.is_empty()) else {
        return ToolOutput::err_thrown(format!("No plan file found at {file}. Please write your plan to this file before calling ExitPlanMode."));
    };
    let request_id = format!("plan_approval-{}@{}@{}", super::now_ms(), identity.name, identity.team);
    let frame = protocol::plan_approval_request(&identity.name, &file, plan, &request_id);
    if mailbox::write(LEAD, &identity.team, &Message::new(identity.name.clone(), frame.to_string())).is_none() {
        return ToolOutput::err_thrown("Failed to write the plan approval request to the lead's inbox \u{2014} plan not submitted; try again");
    }
    state(|state| {
        state.pending_plan = Some(PendingPlan { request_id: request_id.clone(), answered: false, digest: super::runtime::plan_digest(plan) });
    });
    let mut output = ToolOutput::ok(plan_submitted_text(&file, &request_id));
    let mut result = Map::new();
    result.insert("plan".into(), json!(plan));
    result.insert("isAgent".into(), json!(true));
    result.insert("filePath".into(), json!(file));
    result.insert("awaitingLeaderApproval".into(), json!(true));
    result.insert("requestId".into(), json!(request_id));
    output.result = Some(Value::Object(result));
    output
}

fn plan_submitted_text(file: &str, request_id: &str) -> String {
    format!(
        "Your plan has been submitted to the team lead for approval.\n\nPlan file: {file}\n\n**What happens next:**\n1. Wait for the team lead to review your plan\n2. You will receive a message in your inbox with approval/rejection\n3. If approved, you can proceed with implementation\n4. If rejected, refine your plan based on the feedback\n\n**Important:** Do NOT proceed until you receive approval. Check your inbox for response.\n\nRequest ID: {request_id}"
    )
}

fn set_active(identity: &Identity, active: bool) {
    match store::set_member_field(&identity.team, &identity.name, "isActive", json!(active)) {
        None => crate::skills::debug_log_line(&format!("[TeammateTool] Cannot set member active: member {} not found in team {}", identity.name, identity.team)),
        Some(true) => crate::skills::debug_log_line(&format!("[TeammateTool] Set member {} in team {} to {}", identity.name, identity.team, if active { "active" } else { "idle" })),
        Some(false) => {}
    }
}

pub fn turn_started() {
    if let Some(identity) = identity() {
        set_active(identity, true);
    }
}

pub(crate) fn idle_message(identity: &Identity, reason: &str, failure: Option<&str>, final_text: &str, messages: &[crate::api::Message]) -> Message {
    let summary = super::runtime::turn_summary(messages);
    let result = text::cut_result(final_text, reason != "failed");
    let frame = protocol::idle_notification(&identity.name, &Idle {
        reason: Some(reason),
        summary: summary.as_deref(),
        failure_reason: failure,
        result,
        ..Default::default()
    });
    let mut message = Message::new(identity.name.clone(), frame.to_string());
    message.color = identity.color.clone();
    message
}

fn notify_lead(identity: &Identity, message: &Message) {
    let sent = mailbox::write(LEAD, &identity.team, message).is_some();
    crate::skills::debug_log_line(&if sent {
        format!("[TeammateInit] Sent idle notification to leader {LEAD}")
    } else {
        format!("[TeammateInit] Idle notification to leader {LEAD} not delivered (mailbox write returned no id)")
    });
}

pub fn stopped(final_text: &str, messages: &[crate::api::Message]) {
    let Some(identity) = identity() else { return };
    set_active(identity, false);
    notify_lead(identity, &idle_message(identity, "available", None, final_text, messages));
}

pub fn failed(reason: &str, messages: &[crate::api::Message]) {
    let Some(identity) = identity() else { return };
    set_active(identity, false);
    notify_lead(identity, &idle_message(identity, "failed", Some(reason), "", messages));
}

fn request_id() -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let tail: String = uuid::Uuid::new_v4().as_bytes().iter().take(7).map(|byte| DIGITS[usize::from(*byte) % 36] as char).collect();
    format!("perm-{}-{tail}", super::now_ms())
}

pub(crate) fn permission_request(request_id: &str, worker: &str, tool: &str, tool_use_id: Option<&str>, description: &str, input: &Value) -> Value {
    let mut frame = Map::new();
    frame.insert("type".into(), json!("permission_request"));
    frame.insert("request_id".into(), json!(request_id));
    frame.insert("agent_id".into(), json!(worker));
    frame.insert("tool_name".into(), json!(tool));
    if let Some(id) = tool_use_id {
        frame.insert("tool_use_id".into(), json!(id));
    }
    frame.insert("description".into(), json!(description));
    frame.insert("input".into(), input.clone());
    frame.insert("permission_suggestions".into(), json!([]));
    Value::Object(frame)
}

const DIGEST_DEPTH: usize = 32;

fn sorted(value: &Value, depth: usize) -> Value {
    if depth > DIGEST_DEPTH {
        return value.clone();
    }
    match value {
        Value::Array(items) => Value::Array(items.iter().map(|item| sorted(item, depth + 1)).collect()),
        Value::Object(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            Value::Object(keys.into_iter().map(|key| (key.clone(), sorted(&fields[key], depth + 1))).collect())
        }
        other => other.clone(),
    }
}

pub(crate) fn input_digest(tool: &str, input: &Value) -> String {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash.update(tool.as_bytes());
    hash.update([0u8]);
    hash.update(sorted(input, 0).to_string().as_bytes());
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn description_of(tool: &str, input: &Value) -> String {
    input.get("description").and_then(Value::as_str).filter(|text| !text.trim().is_empty()).map_or_else(|| tool.to_string(), str::to_string)
}

#[allow(clippy::result_large_err)]
pub fn forward_permission(tool: String, input: Value, tool_use_id: Option<String>, reply: oneshot::Sender<PermissionResponse>) -> Result<(), (String, Value, oneshot::Sender<PermissionResponse>)> {
    let Some(identity) = identity() else { return Err((tool, input, reply)) };
    if tool == "ExitPlanMode" {
        let _ = reply.send(PermissionResponse::Allow { updates: Vec::new(), feedback: None, input: None });
        return Ok(());
    }
    let request_id = request_id();
    let description = description_of(&tool, &input);
    let frame = permission_request(&request_id, &identity.name, &tool, tool_use_id.as_deref(), &description, &input);
    let input_digest = input_digest(&tool, &input);
    state(|state| {
        state.waiting.insert(request_id.clone(), Waiting { reply, tool_use_id, tool_name: tool.clone(), input_digest });
        state.shown = Some((tool.clone(), description.clone()));
    });
    crate::skills::debug_log_line(&format!("[SwarmPermissionPoller] Registered callback for request {request_id}"));
    let mut message = Message::new(identity.name.clone(), frame.to_string());
    message.color = identity.color.clone();
    let sent = store::read_config(&identity.team).is_some() && mailbox::write(LEAD, &identity.team, &message).is_some();
    crate::skills::debug_log_line(&if sent {
        format!("[PermissionSync] Sent permission request {} to leader {} via mailbox", quoted(Some(&request_id)), quoted(Some(LEAD)))
    } else {
        format!("[PermissionSync] FAILED to deliver permission request {} to leader {} via mailbox", quoted(Some(&request_id)), quoted(Some(LEAD)))
    });
    if !sent {
        settle_request(&request_id, Settle::Undelivered);
    }
    Ok(())
}

fn denial(message: &str, reason: &str) -> PermissionResponse {
    PermissionResponse::Declined(crate::permissions::Denial {
        message: message.into(),
        code: "unknown",
        kind: "user-rejected",
        reason_type: Some("other"),
        reason: Some(reason.into()),
        transcript_reason_type: Some("other"),
        stream_reason_type: Some("other"),
        hook_source: None,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum CallBinding {
    Mismatch,
    InputDigestMismatch,
    Unbound,
    Bound,
}

fn bind_call(waiting: &Waiting, binding: &Binding) -> CallBinding {
    let same_call = binding.tool_use_id.is_none() || binding.tool_use_id == waiting.tool_use_id;
    let same_request = binding.approved_request.as_ref().is_none_or(|request| {
        waiting.tool_use_id.as_deref() == Some(request.tool_use_id.as_str()) && request.tool_name == waiting.tool_name
    });
    let same_input = binding.approved_request.as_ref().is_none_or(|request| request.input_digest == waiting.input_digest);
    if !same_call || !same_request {
        CallBinding::Mismatch
    } else if !same_input {
        CallBinding::InputDigestMismatch
    } else if binding.tool_use_id.is_none() || binding.approved_request.is_none() {
        CallBinding::Unbound
    } else {
        CallBinding::Bound
    }
}

fn settle_request(request_id: &str, settle: Settle) {
    let Some(waiting) = state(|state| {
        let waiting = state.waiting.remove(request_id);
        if waiting.is_some() {
            state.shown = None;
        }
        waiting
    }) else {
        crate::skills::debug_log_line(&format!("[SwarmPermissionPoller] No callback registered for mailbox response {}", quoted(Some(request_id))));
        return;
    };
    let (decision, binding) = match &settle {
        Settle::Approved { binding, .. } => ("approved", binding),
        Settle::Rejected { binding, .. } => ("rejected", binding),
        Settle::Undelivered => {
            let _ = waiting.reply.send(denial(UNDELIVERED_REQUEST, "the permission request could not be delivered to the team lead"));
            return;
        }
        Settle::Unverified => {
            crate::skills::debug_log_at("WARN", &format!("[SwarmPermissionPoller] Refusing unverified verdict for request {}", quoted(Some(request_id))));
            let _ = waiting.reply.send(denial(UNVERIFIED_VERDICT, "the team lead's answer could not be verified"));
            return;
        }
    };
    let bound = bind_call(&waiting, binding);
    if matches!(bound, CallBinding::Mismatch | CallBinding::InputDigestMismatch) {
        let what = if decision == "approved" { "approval" } else { "denial" };
        let call = format!("{} call ({})", quoted(Some(&waiting.tool_name)), quoted(waiting.tool_use_id.as_deref()));
        let answered = if bound == CallBinding::InputDigestMismatch {
            format!("this {call}, but its input digest differs")
        } else {
            let named = match &binding.approved_request {
                Some(request) => format!("{} ({})", quoted(Some(&request.tool_name)), quoted(Some(&request.tool_use_id))),
                None => quoted(binding.tool_use_id.as_deref()),
            };
            format!("{named}, not this {call}")
        };
        crate::skills::debug_log_at("WARN", &format!("[SwarmPermissionPoller] Refusing {what} for request {}: the leader answered {answered}", quoted(Some(request_id))));
        let _ = waiting.reply.send(denial(&format!("The {what} did not describe this tool call, so it was refused."), &format!("the team lead's {what} named another call")));
        return;
    }
    let state_name = if bound == CallBinding::Unbound { "unbound" } else { "bound" };
    crate::skills::debug_log_line(&format!("[SwarmPermissionPoller] Processing mailbox response for request {}: {decision} ({state_name})", quoted(Some(request_id))));
    let response = match settle {
        Settle::Approved { updated_input, updates, .. } => PermissionResponse::Allow {
            updates: updates.iter().filter_map(crate::permissions::updates::HostUpdate::parse).map(PermissionUpdate::Host).collect(),
            feedback: None,
            input: updated_input.filter(|input| input.as_object().is_some_and(|fields| !fields.is_empty())),
        },
        Settle::Rejected { feedback, .. } => PermissionResponse::Deny { feedback },
        Settle::Undelivered | Settle::Unverified => return,
    };
    let _ = waiting.reply.send(response);
}

pub fn waiting_for_lead() -> Option<(String, String)> {
    state(|state| state.shown.clone())
}

#[cfg(test)]
mod tests;
