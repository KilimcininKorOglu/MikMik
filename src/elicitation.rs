use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Map, Value};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};

use crate::hooks::{HookEvent, HookResult};
use crate::tools::Runtime;

static SESSION: parking_lot::Mutex<Option<Arc<Runtime>>> = parking_lot::const_mutex(None);
static TERMINAL: Mutex<Option<mpsc::Sender<TerminalRequest>>> = Mutex::new(None);

static PENDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn pending_count() -> usize {
    PENDING.load(std::sync::atomic::Ordering::SeqCst)
}

static OPEN_QUESTIONS: parking_lot::Mutex<std::collections::BTreeMap<String, usize>> = parking_lot::const_mutex(std::collections::BTreeMap::new());

pub fn open_questions(server: &str) -> usize {
    OPEN_QUESTIONS.lock().get(server).copied().unwrap_or(0)
}

struct Pending(Option<String>);

impl Pending {
    fn begin() -> Self {
        PENDING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Pending(None)
    }

    fn asking(server: &str) -> Self {
        PENDING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *OPEN_QUESTIONS.lock().entry(server.to_string()).or_insert(0) += 1;
        Pending(Some(server.to_string()))
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        PENDING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(server) = self.0.take() {
            let mut open = OPEN_QUESTIONS.lock();
            if let Some(count) = open.get_mut(&server) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    open.remove(&server);
                }
            }
        }
    }
}

pub fn install(rt: &Arc<Runtime>) {
    *SESSION.lock() = Some(rt.clone());
}

pub(crate) fn terminal_session() -> Option<String> {
    let rt = SESSION.lock().clone()?;
    rt.interactive.then(|| rt.current_conversation_id().ok()).flatten()
}

// A local app grant must come from the person in this conversation, never
// from elicitation hooks, result hooks or an SDK host.
pub(crate) async fn confirm_computer_use(session_id: &str, message: String, requested: [bool; 3]) -> Option<[bool; 3]> {
    if crate::prompt_tool::prompts_off() || terminal_session().as_deref() != Some(session_id) {
        return None;
    }
    let sender = TERMINAL.lock().clone()?;
    let mut fields = json!({"allow":{"type":"boolean","title":"Allow","default":false}});
    let labels = ["Read your clipboard", "Write to your clipboard", "Use system shortcuts (⌘Q, ⌘Tab, and similar)"];
    for (i, label) in labels.iter().enumerate() {
        if requested[i] {
            fields[*label] = json!({"type":"boolean","default":false});
        }
    }
    let (send, receive) = oneshot::channel();
    let request = TerminalRequest {
        session_id: session_id.to_owned(),
        server: "computer-use".into(),
        params: json!({"mode":"form", "message":message, "requestedSchema":{
            "type":"object", "properties":fields,
            "required":["allow"]
        }}),
        can_wait: false, reopened: false, legacy: false, kind: RequestKind::Ask(send),
    };
    let _pending = Pending::asking("computer-use");
    sender.try_send(request).ok()?;
    let Answer::Response(value) = receive.await.ok()? else { return None };
    (value["action"] == "accept" && value["content"]["allow"] == true && terminal_session().as_deref() == Some(session_id))
        .then(|| std::array::from_fn(|i| requested[i] && value["content"][labels[i]] == true))
}

/// 337 `uje`: the macOS permission panel, shown to the person in this
/// conversation until they choose "Try again" or press Esc. Returns once it
/// is closed (at once when it cannot be shown).
pub(crate) async fn computer_use_permissions(session_id: &str, accessibility: bool, screen_recording: bool, terminal: String) {
    if crate::prompt_tool::prompts_off() || terminal_session().as_deref() != Some(session_id) {
        return;
    }
    let Some(sender) = TERMINAL.lock().clone() else { return };
    let (send, receive) = oneshot::channel();
    let request = TerminalRequest {
        session_id: session_id.to_owned(),
        server: "computer-use".into(),
        params: json!({"mode":"computer-use-permissions","accessibility":accessibility,"screenRecording":screen_recording,"terminal":terminal}),
        can_wait: false, reopened: false, legacy: false, kind: RequestKind::Ask(send),
    };
    let _pending = Pending::asking("computer-use");
    if sender.try_send(request).is_ok() {
        let _ = receive.await;
    }
}

pub(crate) enum Answer {
    Response(Value),
    Later,
    Unavailable,
}

impl Answer {
    fn response(self) -> Option<Value> {
        match self {
            Self::Response(value) => Some(value),
            _ => None,
        }
    }
}

pub(crate) struct TaskContext {
    pub(crate) session_id: String,
    pub(crate) reopened: bool,
}

pub(crate) struct Terminal {
    requests: mpsc::Receiver<TerminalRequest>,
    held: Option<TerminalRequest>,
}

pub(crate) fn mount_terminal() -> Terminal {
    let (sender, requests) = mpsc::channel(32);
    *TERMINAL.lock() = Some(sender);
    Terminal { requests, held: None }
}

impl Terminal {
    #[cfg(test)]
    pub(crate) fn with_request(session_id: String, params: Value) -> (Self, oneshot::Receiver<Answer>) {
        let (_, requests) = mpsc::channel(1);
        let (send, receive) = oneshot::channel();
        let request = TerminalRequest {
            session_id, server: "test".into(), params, can_wait: false, reopened: false, legacy: false,
            kind: RequestKind::Ask(send),
        };
        (Self { requests, held: Some(request) }, receive)
    }

    pub(crate) fn next(&mut self) -> Option<TerminalRequest> {
        self.held.take().or_else(|| self.requests.try_recv().ok())
    }

    pub(crate) fn defer(&mut self, request: TerminalRequest) {
        self.held = Some(request);
    }

    pub(crate) fn holds_request(&self) -> bool {
        self.held.is_some()
    }

    pub(crate) fn held_server(&self) -> Option<&str> {
        self.held.as_ref().map(|request| request.server.as_str())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        TERMINAL.lock().take();
    }
}

pub(crate) struct TerminalRequest {
    pub(crate) session_id: String,
    pub(crate) server: String,
    pub(crate) params: Value,
    pub(crate) can_wait: bool,
    pub(crate) reopened: bool,
    pub(crate) legacy: bool,
    kind: RequestKind,
}

enum RequestKind {
    Ask(oneshot::Sender<Answer>),
    Wait(LegacyWait, Pending),
}

impl TerminalRequest {
    pub(crate) fn waiting(&self) -> bool {
        matches!(self.kind, RequestKind::Wait(..))
    }

    pub(crate) fn closed(&self) -> bool {
        match &self.kind {
            RequestKind::Ask(reply) => reply.is_closed(),
            RequestKind::Wait(flow, _) => flow.completed.load(Ordering::Acquire),
        }
    }

    pub(crate) fn respond(self, answer: Answer) {
        if let RequestKind::Ask(reply) = self.kind {
            let _ = reply.send(answer);
        }
    }
}

type UrlFlows = Mutex<HashMap<String, Vec<Weak<AtomicBool>>>>;

#[derive(Default)]
pub(crate) struct LegacyChannel(Arc<UrlFlows>);

impl LegacyChannel {
    fn begin(&self, id: &str) -> LegacyWait {
        let completed = Arc::new(AtomicBool::new(false));
        self.0.lock().entry(id.to_string()).or_default().push(Arc::downgrade(&completed));
        LegacyWait { id: id.to_string(), flows: Arc::downgrade(&self.0), completed }
    }

    pub(crate) fn complete(&self, id: &str) {
        if let Some(flows) = self.0.lock().remove(id) {
            for flow in flows.into_iter().filter_map(|flow| flow.upgrade()) {
                flow.store(true, Ordering::Release);
            }
        }
    }
}

impl Drop for LegacyChannel {
    fn drop(&mut self) {
        for flows in self.0.lock().drain().map(|(_, flows)| flows) {
            for flow in flows.into_iter().filter_map(|flow| flow.upgrade()) {
                flow.store(true, Ordering::Release);
            }
        }
    }
}

struct LegacyWait {
    id: String,
    flows: Weak<UrlFlows>,
    completed: Arc<AtomicBool>,
}

impl Drop for LegacyWait {
    fn drop(&mut self) {
        if let Some(flows) = self.flows.upgrade() {
            let mut flows = flows.lock();
            if let std::collections::hash_map::Entry::Occupied(mut entry) = flows.entry(std::mem::take(&mut self.id)) {
                entry.get_mut().retain(|flow| flow.as_ptr() != Arc::as_ptr(&self.completed));
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }
    }
}

pub async fn answer(server: &str, params: &Value) -> Option<Value> {
    dispatch(server, params, None, None, false).await.0.response()
}

pub async fn answer_with_source(server: &str, params: &Value, parks: bool) -> (Option<Value>, bool) {
    let (answer, by_hook) = dispatch(server, params, None, None, parks).await;
    (answer.response(), by_hook)
}

pub(crate) async fn answer_legacy(server: &str, params: &Value, completions: &LegacyChannel) -> Option<Value> {
    dispatch(server, params, None, Some(completions), false).await.0.response()
}

pub(crate) async fn answer_for_task(server: &str, params: &Value, task: Option<&TaskContext>) -> Answer {
    dispatch(server, params, task, None, false).await.0
}

async fn dispatch(server: &str, params: &Value, task: Option<&TaskContext>, legacy: Option<&LegacyChannel>, parks: bool) -> (Answer, bool) {
    let Some(rt) = SESSION.lock().clone() else { return (Answer::Unavailable, false) };
    let Ok(session_id) = rt.current_conversation_id() else { return (Answer::Unavailable, false) };
    if task.is_some_and(|task| task.session_id != session_id) {
        return (Answer::Later, false);
    }
    let mode = if params.get("mode").and_then(Value::as_str) == Some("url") { "url" } else { "form" };
    log(server, &if rt.interactive { format!("Received elicitation request: {}", request_line(params)) } else { format!("Elicitation request received in print mode: {}", request_line(params)) });
    if let Some(answer) = elicitation_hooks(&rt, server, params, mode).await {
        log(server, &format!("Elicitation resolved by hook: {}", answer_line(mode, &answer)));
        return (Answer::Response(answer), true);
    }
    (ask(&rt, &session_id, server, params, mode, task, legacy, parks).await, false)
}

#[allow(clippy::too_many_arguments)]
async fn ask(rt: &Arc<Runtime>, session_id: &str, server: &str, params: &Value, mode: &str, task: Option<&TaskContext>, legacy: Option<&LegacyChannel>, parks: bool) -> Answer {
    let session_id = session_id.to_string();
    let elicitation_id = params.get("elicitationId").filter(|_| mode == "url");
    let completions = legacy.zip(elicitation_id.and_then(Value::as_str));
    let mut flow = None;
    let mut terminal = None;
    let parked = parks.then(crate::skills_sync::activity::park);
    let asked = if rt.interactive {
        if crate::prompt_tool::prompts_off() {
            reply("cancel", None)
        } else {
            let Some(sender) = TERMINAL.lock().clone() else { return Answer::Unavailable };
            let (send, receive) = oneshot::channel();
            flow = completions.map(|(channel, id)| channel.begin(id));
            let request = TerminalRequest {
                session_id: session_id.clone(), server: server.to_string(), params: params.clone(),
                can_wait: task.is_some(), reopened: task.is_some_and(|task| task.reopened),
                legacy: flow.is_some(), kind: RequestKind::Ask(send),
            };
            let _pending = Pending::asking(server);
            if sender.try_send(request).is_err() {
                return if task.is_some() { Answer::Later } else { Answer::Response(reply("cancel", None)) };
            }
            terminal = Some(sender);
            match receive.await {
                Ok(Answer::Response(value)) => value,
                Ok(other) => return other,
                Err(_) if task.is_some() => return Answer::Later,
                Err(_) => return Answer::Response(reply("cancel", None)),
            }
        }
    } else {
        let _pending = Pending::asking(server);
        ask_host(server, params, mode).await
    };
    drop(parked);
    if rt.interactive {
        log(server, &format!("Elicitation response: {}", answer_line(mode, &asked)));
    }
    if rt.current_conversation_id().ok().as_deref() != Some(session_id.as_str()) {
        return Answer::Response(reply("cancel", None));
    }
    let accepted = flow.is_some() && asked.get("action").and_then(Value::as_str) == Some("accept");
    let answer = result_hooks(&rt, server, asked, mode, elicitation_id.filter(|_| legacy.is_some() || !rt.interactive).cloned()).await;
    if accepted && answer.get("action").and_then(Value::as_str) == Some("accept") {
        if let Some((sender, flow)) = terminal.zip(flow).filter(|(_, flow)| !flow.completed.load(Ordering::Acquire)) {
            let _ = sender.try_send(TerminalRequest {
                session_id, server: server.to_string(), params: params.clone(),
                can_wait: false, reopened: false, legacy: true, kind: RequestKind::Wait(flow, Pending::begin()),
            });
        }
    }
    Answer::Response(answer)
}

fn log(server: &str, text: &str) {
    crate::skills::debug_log_line(&format!("MCP server \"{server}\": {text}"));
}

/// A server confirmed that a URL elicitation finished. A print or SDK session
/// tells its host with a `system/elicitation_complete` frame and runs the
/// `Notification` hooks matched on `elicitation_complete`; the terminal UI
/// closes its own waiting flow instead.
pub(crate) fn forward_completion(server: &str, elicitation_id: &str) {
    let Some(rt) = SESSION.lock().clone() else { return };
    if rt.interactive {
        return;
    }
    log(server, &format!("Elicitation completion notification: {elicitation_id}"));
    crate::notify::hooks_only(&rt, crate::notify::Notification::new(completion_message(server, elicitation_id), "elicitation_complete"));
    let session_id = rt.current_conversation_id().unwrap_or_default();
    rt.push_task_event(completion_frame(server, elicitation_id, &session_id));
}

fn completion_message(server: &str, elicitation_id: &str) -> String {
    format!("MCP server \"{server}\" confirmed elicitation {elicitation_id} complete")
}

fn completion_frame(server: &str, elicitation_id: &str, session_id: &str) -> Value {
    json!({
        "type": "system",
        "subtype": "elicitation_complete",
        "mcp_server_name": server,
        "elicitation_id": elicitation_id,
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": session_id,
    })
}

fn field_names(fields: Option<&Value>) -> String {
    const SHOWN: usize = 100;
    const LONGEST: usize = 100;
    let Some(fields) = fields.and_then(Value::as_object) else { return "[]".to_string() };
    let names: Vec<Value> = fields
        .keys()
        .take(SHOWN)
        .map(|name| {
            let units = name.encode_utf16().count();
            Value::String(if units > LONGEST { format!("[name too long to show: {units} characters]") } else { name.clone() })
        })
        .collect();
    let shown = Value::Array(names).to_string();
    match fields.len().saturating_sub(SHOWN) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

fn request_line(params: &Value) -> String {
    let mode = if params.get("mode").and_then(Value::as_str) == Some("url") { "url" } else { "form" };
    format!("mode={mode} fields={}", field_names(params.get("requestedSchema").and_then(|schema| schema.get("properties"))))
}

fn answer_line(mode: &str, answer: &Value) -> String {
    let action = match answer.get("action").and_then(Value::as_str) {
        Some(action @ ("accept" | "decline" | "cancel")) => action,
        _ => "other",
    };
    format!("action={action} mode={mode} fields={}", field_names(answer.get("content")))
}

fn hook_input(rt: &Runtime, event: HookEvent, server: &str) -> Map<String, Value> {
    let mut payload = crate::notify::session_fields(rt);
    payload.insert("hook_event_name".into(), json!(event.as_str()));
    payload.insert("mcp_server_name".into(), json!(server));
    payload
}

async fn run(rt: &Runtime, event: HookEvent, server: &str, payload: Map<String, Value>) -> (Option<(String, Option<Value>)>, bool) {
    let session_id = payload.get("session_id").and_then(Value::as_str).unwrap_or_default().to_string();
    let run = rt.hooks.run_event(event, Some(server), "", &Value::Object(payload)).await;
    rt.hooks.stream_progress(&run.records, &session_id);
    read_results(&run.results, event)
}

fn read_results(results: &[HookResult], event: HookEvent) -> (Option<(String, Option<Value>)>, bool) {
    let mut response = None;
    let mut blocked = false;
    for result in results {
        if result.blocked {
            blocked = true;
            continue;
        }
        let text = result.output.trim();
        if !text.starts_with('{') {
            continue;
        }
        let Ok(Value::Object(json)) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        if json.get("async").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if json.get("decision").and_then(Value::as_str) == Some("block") {
            blocked = true;
            continue;
        }
        let Some(specific) = json.get("hookSpecificOutput").filter(|specific| specific.get("hookEventName").and_then(Value::as_str) == Some(event.as_str())) else {
            continue;
        };
        let content = specific.get("content").cloned();
        if content.as_ref().is_some_and(|content| !content.is_object()) {
            continue;
        }
        let Some(action) = specific.get("action").and_then(Value::as_str).filter(|action| matches!(*action, "accept" | "decline" | "cancel")) else {
            continue;
        };
        blocked |= action == "decline";
        response = Some((action.to_string(), content));
    }
    (response, blocked)
}

fn reply(action: &str, content: Option<Value>) -> Value {
    let mut reply = Map::new();
    reply.insert("action".into(), json!(action));
    if let Some(content) = content {
        reply.insert("content".into(), content);
    }
    Value::Object(reply)
}

async fn elicitation_hooks(rt: &Runtime, server: &str, params: &Value, mode: &str) -> Option<Value> {
    if !rt.hooks.has(HookEvent::Elicitation) {
        return None;
    }
    let mut payload = hook_input(rt, HookEvent::Elicitation, server);
    if let Some(message) = params.get("message") {
        payload.insert("message".into(), message.clone());
    }
    payload.insert("mode".into(), json!(mode));
    for (field, key) in [("url", "url"), ("elicitationId", "elicitation_id"), ("requestedSchema", "requested_schema")] {
        if let Some(value) = params.get(field) {
            payload.insert(key.into(), value.clone());
        }
    }
    match run(rt, HookEvent::Elicitation, server, payload).await {
        (_, true) => Some(reply("decline", None)),
        (Some((action, content)), false) => Some(reply(&action, content)),
        (None, false) => None,
    }
}

pub fn answer_summary(mode: &str, answer: &Value) -> String {
    let action = answer.get("action").and_then(Value::as_str).filter(|action| matches!(*action, "accept" | "decline" | "cancel")).unwrap_or("other");
    let fields = match answer.get("content").and_then(Value::as_object) {
        None => "[]".to_string(),
        Some(content) => {
            let names: Vec<String> = content.keys().take(100).map(|name| {
                let length = name.encode_utf16().count();
                if length > 100 { format!("[name too long to show: {length} characters]") } else { name.clone() }
            }).collect();
            let shown = Value::from(names).to_string();
            match content.len().saturating_sub(100) {
                0 => shown,
                more => format!("{shown} and {more} more"),
            }
        }
    };
    format!("action={action} mode={mode} fields={fields}")
}

async fn ask_host(server: &str, params: &Value, mode: &str) -> Value {
    if crate::prompt_tool::prompts_off() {
        return reply("cancel", None);
    }
    let meta = params.pointer("/_meta/anthropic~1permissionDisplay").filter(|meta| meta.is_object());
    let display = |key: &str| meta.and_then(|meta| meta.get(key)).and_then(Value::as_str).map(|text| json!(text));
    let schema = params.get("requestedSchema");
    let mut request = Map::new();
    request.insert("subtype".into(), json!("elicitation"));
    request.insert("mcp_server_name".into(), json!(server));
    let fields = [
        ("message", params.get("message").cloned()),
        ("mode", Some(json!(mode))),
        ("url", params.get("url").filter(|_| mode == "url").cloned()),
        ("elicitation_id", params.get("elicitationId").filter(|_| mode == "url").cloned()),
        ("requested_schema", schema.cloned()),
        (
            "property_order",
            schema
                .and_then(|schema| schema.get("properties"))
                .and_then(Value::as_object)
                .filter(|_| mode != "url")
                .map(|properties| json!(properties.keys().collect::<Vec<_>>())),
        ),
        ("title", display("title")),
        ("display_name", display("displayName")),
        ("description", display("description")),
    ];
    for (key, value) in fields {
        if let Some(value) = value {
            request.insert(key.into(), value);
        }
    }
    let Some(answer) = crate::prompt_tool::ask_host(request).await else {
        return reply("cancel", None);
    };
    let action = answer.get("action").and_then(Value::as_str).filter(|action| matches!(*action, "accept" | "decline" | "cancel"));
    let content = answer.get("content").cloned();
    match action {
        Some(action) if content.as_ref().is_none_or(Value::is_object) => reply(action, content),
        _ => reply("cancel", None),
    }
}

async fn result_hooks(rt: &Runtime, server: &str, asked: Value, mode: &str, elicitation_id: Option<Value>) -> Value {
    let action = asked.get("action").and_then(Value::as_str).unwrap_or("cancel").to_string();
    let content = asked.get("content").cloned();
    let answer = if rt.hooks.has(HookEvent::ElicitationResult) {
        let mut payload = hook_input(rt, HookEvent::ElicitationResult, server);
        if let Some(id) = elicitation_id {
            payload.insert("elicitation_id".into(), id);
        }
        payload.insert("mode".into(), json!(mode));
        payload.insert("action".into(), json!(action));
        if let Some(content) = &content {
            payload.insert("content".into(), content.clone());
        }
        match run(rt, HookEvent::ElicitationResult, server, payload).await {
            (_, true) => reply("decline", None),
            (Some((action, hook_content)), false) => reply(&action, hook_content.or(content)),
            (None, false) => asked,
        }
    } else {
        asked
    };
    let shown = answer.get("action").and_then(Value::as_str).unwrap_or_default();
    crate::notify::hooks_only(rt, crate::notify::Notification::new(format!("Elicitation response for server \"{server}\": {shown}"), "elicitation_response"));
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_confirmed_completion_names_the_server_and_the_elicitation() {
        assert_eq!(completion_message("linear", "el-7"), "MCP server \"linear\" confirmed elicitation el-7 complete");
        let mut frame = completion_frame("linear", "el-7", "session-1");
        assert!(frame["uuid"].as_str().is_some_and(|uuid| uuid::Uuid::parse_str(uuid).is_ok()));
        frame.as_object_mut().unwrap().shift_remove("uuid");
        assert_eq!(
            frame,
            json!({
                "type": "system",
                "subtype": "elicitation_complete",
                "mcp_server_name": "linear",
                "elicitation_id": "el-7",
                "session_id": "session-1",
            })
        );
    }

    #[test]
    fn the_log_names_an_elicitations_mode_action_and_fields_but_not_their_values() {
        let request = json!({ "mode": "form", "message": "secret question", "requestedSchema": { "properties": { "token": { "type": "string" }, "pin": {} } } });
        assert_eq!(request_line(&request), r#"mode=form fields=["token","pin"]"#);
        assert_eq!(request_line(&json!({ "mode": "url", "url": "https://x" })), "mode=url fields=[]");
        let answer = json!({ "action": "accept", "content": { "token": "hunter2" } });
        assert_eq!(answer_line("form", &answer), r#"action=accept mode=form fields=["token"]"#);
        assert_eq!(answer_line("url", &json!({ "action": "later" })), "action=other mode=url fields=[]");
        let mut many = serde_json::Map::new();
        many.insert("n".repeat(101), json!(1));
        for index in 0..101 {
            many.insert(format!("f{index}"), json!(1));
        }
        let shown = field_names(Some(&Value::Object(many)));
        assert!(shown.starts_with(r#"["[name too long to show: 101 characters]","f0""#), "{shown}");
        assert!(shown.ends_with(r#""f98"] and 2 more"#), "{shown}");
    }

    #[test]
    fn a_legacy_completion_releases_only_matching_flows_on_its_connection() {
        let original = LegacyChannel::default();
        let replacement = LegacyChannel::default();
        let first = original.begin("shared-id");
        let second = original.begin("shared-id");
        let other_id = original.begin("another-id");
        let other_link = replacement.begin("shared-id");
        original.complete("shared-id");
        assert!(first.completed.load(Ordering::Acquire));
        assert!(second.completed.load(Ordering::Acquire));
        assert!(!other_id.completed.load(Ordering::Acquire));
        assert!(!other_link.completed.load(Ordering::Acquire));
        drop(original);
        assert!(other_id.completed.load(Ordering::Acquire));
        assert!(!other_link.completed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn a_url_ask_for_a_tool_call_parks_the_session_until_the_person_answers() {
        use crate::skills_sync::activity;
        let mut rt = Runtime::for_test(&std::env::temp_dir());
        rt.interactive = true;
        let rt = Arc::new(rt);
        rt.api.replace_session_id("00000000-0000-4000-8000-0000000e1547").unwrap();
        install(&rt);
        let mut terminal = mount_terminal();
        let _call = activity::tool_exec(true);
        let before = activity::parked_count();
        let params = json!({ "mode": "url", "message": "Sign in", "elicitationId": "e-1547", "url": "https://example.com/login" });
        for parks in [true, false] {
            let asking = tokio::spawn({
                let params = params.clone();
                async move { answer_with_source("srv-1547", &params, parks).await }
            });
            let request = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    if let Some(request) = terminal.next() {
                        break request;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }).await.expect("the URL ask reaches the terminal");
            assert_eq!(request.server, "srv-1547");
            assert_eq!(activity::parked_count(), before + usize::from(parks), "parks={parks}");
            request.respond(Answer::Response(json!({ "action": "accept" })));
            let (answer, by_hook) = asking.await.unwrap();
            assert_eq!(answer.and_then(|answer| answer.get("action").cloned()), Some(json!("accept")));
            assert!(!by_hook);
            assert_eq!(activity::parked_count(), before, "the park ends with the ask");
        }
        drop(terminal);
        SESSION.lock().take();
    }
}
