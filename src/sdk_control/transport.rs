use crate::util::ValueExt;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;

use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{ControlError, Reply};

pub const STREAM_CLOSED: &str = "AbortError: Tool permission stream closed before response received";

#[derive(Debug, Clone)]
pub enum HostError {
    Closed,
    Aborted,
    Failed(ControlError),
}

impl From<HostError> for ControlError {
    fn from(error: HostError) -> Self {
        match error {
            HostError::Closed => ControlError::coded(STREAM_CLOSED, "stream_closed"),
            HostError::Aborted => ControlError::coded("Control request aborted", "aborted"),
            HostError::Failed(error) => error,
        }
    }
}

struct Waiting {
    reply: oneshot::Sender<Result<Value, ControlError>>,
    frame: Value,
}

struct State {
    open: bool,
    pending: HashMap<String, Waiting>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State { open: false, pending: HashMap::new() }));

static SERVING: LazyLock<Mutex<HashMap<String, CancellationToken>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn opened() {
    STATE.lock().open = true;
}

pub fn closed() -> bool {
    let mut state = STATE.lock();
    state.open = false;
    let mut parked = false;
    if interrupts_parked_question() {
        let mut marked = STREAM_CLOSE_INTERRUPTS.lock();
        for waiting in state.pending.values() {
            let request = &waiting.frame["request"];
            if request["subtype"].as_str() == Some("can_use_tool") && request["tool_name"].as_str() == Some("AskUserQuestion") {
                if let Some(tool_use_id) = request["tool_use_id"].as_str() {
                    marked.insert(tool_use_id.to_string());
                    parked = true;
                }
            }
        }
    }
    state.pending.clear();
    parked
}

static STREAM_CLOSE_INTERRUPTS: LazyLock<Mutex<std::collections::HashSet<String>>> = LazyLock::new(Default::default);

fn interrupts_parked_question() -> bool {
    if crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") {
        return false;
    }
    let unfetched = !crate::mcp_login::first_party_provider() || !crate::config::growthbook_enabled();
    match crate::config::growthbook_feature("tengu_cinder_swift") {
        Some(value) => value.as_str() == Some("interrupt"),
        None => unfetched,
    }
}

pub fn interrupted_at_stream_close(tool_use_id: &str) -> bool {
    STREAM_CLOSE_INTERRUPTS.lock().contains(tool_use_id)
}

pub fn is_open() -> bool {
    STATE.lock().open
}

pub fn write_frame(frame: &Value) {
    crate::output::write_stdout_line(&frame.to_string());
}

pub fn success_frame(request_id: &str, reply: Reply) -> Value {
    let mut response = Map::new();
    response.insert("subtype".into(), json!("success"));
    response.insert("request_id".into(), json!(request_id));
    if let Some(body) = reply.response {
        response.insert("response".into(), body);
    }
    for (key, value) in reply.envelope {
        response.insert(key, value);
    }
    json!({ "type": "control_response", "response": response })
}

pub fn error_frame(request_id: &str, error: &ControlError) -> Value {
    let mut response = Map::new();
    response.insert("subtype".into(), json!("error"));
    response.insert("request_id".into(), json!(request_id));
    response.insert("error".into(), json!(error.message));
    if let Some(code) = &error.code {
        response.insert("error_code".into(), json!(code));
    }
    for (key, value) in &error.envelope {
        response.insert(key.clone(), value.clone());
    }
    json!({ "type": "control_response", "response": response })
}

pub fn respond(request_id: &str, result: Result<Reply, ControlError>) {
    match result {
        Ok(mut reply) => {
            let after = std::mem::take(&mut reply.after);
            write_frame(&success_frame(request_id, reply));
            for frame in after {
                let _ = crate::output::emit(&frame);
            }
        }
        Err(error) => write_frame(&error_frame(request_id, &error)),
    }
}

pub fn deliver_response(frame: &Value) -> bool {
    if frame.str_at("type") != Some("control_response") {
        return false;
    }
    if let Some((request_id, waiting, result)) = take_waiting(frame) {
        let asked = waiting.frame.pointer("/request/subtype").and_then(Value::as_str) == Some("can_use_tool");
        let _ = waiting.reply.send(result);
        if asked {
            crate::bridge::sdk_bridge::request_resolved(&request_id);
        }
    }
    true
}

pub fn inject_remote_response(frame: &Value) -> bool {
    let Some((request_id, waiting, result)) = take_waiting(frame) else { return false };
    write_frame(&json!({ "type": "control_cancel_request", "request_id": request_id }));
    let _ = waiting.reply.send(result);
    true
}

fn take_waiting(frame: &Value) -> Option<(String, Waiting, Result<Value, ControlError>)> {
    let request_id = frame.pointer("/response/request_id").and_then(Value::as_str)?;
    let errored = frame.pointer("/response/subtype").and_then(Value::as_str) == Some("error");
    let waiting = {
        let mut state = STATE.lock();
        if let Some(waiting) = state.pending.get(request_id) {
            let request = &waiting.frame["request"];
            match request["subtype"].as_str() {
                Some("request_user_dialog") if errored => return None,
                Some("can_use_tool") if request["tool_name"].as_str().is_some_and(|tool|
                    crate::prompt_tool::response_names_another_tool(&frame["response"], tool)) => return None,
                _ => {}
            }
        }
        state.pending.remove(request_id)?
    };
    let result = if errored {
        Err(ControlError {
            message: frame.pointer("/response/error").and_then(Value::as_str).unwrap_or_default().to_string(),
            code: frame.pointer("/response/error_code").and_then(Value::as_str).map(str::to_string),
            envelope: Map::new(),
        })
    } else {
        Ok(frame.pointer("/response/response").cloned().unwrap_or(Value::Null))
    };
    Some((request_id.to_string(), waiting, result))
}

pub async fn request_with(
    build: impl FnOnce(&str) -> Value,
    cancel: Option<&CancellationToken>,
) -> Result<Value, HostError> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let frame = build(&request_id);
    if !STATE.lock().open {
        if let Some(child) = crate::bridge::worker::active() {
            return child.ask_session(frame, cancel).await.ok_or(HostError::Closed);
        }
    }
    let (reply, answer) = oneshot::channel();
    {
        let mut state = STATE.lock();
        if !state.open {
            return Err(HostError::Closed);
        }
        state.pending.insert(request_id.clone(), Waiting { reply, frame: frame.clone() });
    }
    write_frame(&frame);
    crate::bridge::sdk_bridge::request_sent(&frame);
    let outcome = match cancel {
        Some(cancel) => tokio::select! {
            outcome = answer => outcome,
            _ = cancel.cancelled() => {
                STATE.lock().pending.remove(&request_id);
                write_frame(&json!({ "type": "control_cancel_request", "request_id": request_id }));
                crate::bridge::sdk_bridge::request_resolved(&request_id);
                return Err(HostError::Aborted);
            }
        },
        None => answer.await,
    };
    match outcome {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(HostError::Failed(error)),
        Err(_) => Err(HostError::Closed),
    }
}

pub async fn request_host(request: Map<String, Value>, cancel: Option<&CancellationToken>) -> Result<Value, HostError> {
    request_with(|id| json!({ "type": "control_request", "request_id": id, "request": request }), cancel).await
}

pub fn pending_redelivery() -> PendingRedelivery {
    let state = STATE.lock();
    let mut out = PendingRedelivery::default();
    for waiting in state.pending.values() {
        match waiting.frame.pointer("/request/subtype").and_then(Value::as_str) {
            Some("can_use_tool") => out.permissions.push(waiting.frame.clone()),
            Some("request_user_dialog") => out.user_dialogs.push(waiting.frame.clone()),
            Some("elicitation") => out.elicitations.push(waiting.frame.clone()),
            _ => {}
        }
    }
    out
}

#[derive(Default, Debug, Clone)]
pub struct PendingRedelivery {
    pub permissions: Vec<Value>,
    pub user_dialogs: Vec<Value>,
    pub elicitations: Vec<Value>,
}

impl PendingRedelivery {
    pub fn into_envelope(self, envelope: &mut Map<String, Value>) {
        envelope.insert("pending_permission_requests".into(), Value::Array(self.permissions));
        envelope.insert("pending_user_dialog_requests".into(), Value::Array(self.user_dialogs));
        if !self.elicitations.is_empty() {
            envelope.insert("pending_elicitation_requests".into(), Value::Array(self.elicitations));
        }
    }
}

pub fn begin_serving(request_id: &str) -> CancellationToken {
    let token = CancellationToken::new();
    SERVING.lock().insert(request_id.to_string(), token.clone());
    token
}

pub fn end_serving(request_id: &str) {
    SERVING.lock().remove(request_id);
}

pub fn cancel_serving(request_id: &str) -> bool {
    match SERVING.lock().get(request_id) {
        Some(token) => {
            token.cancel();
            true
        }
        None => false,
    }
}

static INPUT_ENDED: AtomicBool = AtomicBool::new(false);

pub fn mark_input_ended() {
    INPUT_ENDED.store(true, Ordering::SeqCst);
}

pub fn input_ended() -> bool {
    INPUT_ENDED.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn answer(request_id: &str, body: Value) {
        assert!(deliver_response(&json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": body}
        })));
    }

    fn sent_id(slot: &std::sync::Mutex<Option<String>>) -> String {
        loop {
            let id = slot.lock().unwrap().clone();
            if let Some(id) = id {
                if STATE.lock().pending.contains_key(&id) {
                    return id;
                }
            }
            std::thread::yield_now();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn host_requests_resolve_by_id_and_fail_when_input_ends() {
        let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        STATE.lock().pending.clear();
        opened();
        let first = std::sync::Arc::new(std::sync::Mutex::new(None));
        let second = std::sync::Arc::new(std::sync::Mutex::new(None));
        let ask = |slot: std::sync::Arc<std::sync::Mutex<Option<String>>>, tag: &'static str| {
            tokio::spawn(async move {
                request_with(
                    |id| {
                        *slot.lock().unwrap() = Some(id.to_string());
                        json!({"type": "control_request", "request_id": id, "request": {"subtype": tag}})
                    },
                    None,
                )
                .await
            })
        };
        let one = ask(first.clone(), "can_use_tool");
        let two = ask(second.clone(), "elicitation");
        let (id_one, id_two) = (sent_id(&first), sent_id(&second));
        assert_eq!(pending_redelivery().permissions.len(), 1);
        assert_eq!(pending_redelivery().elicitations.len(), 1);
        answer("never-sent", json!({"x": 1}));
        answer(&id_two, json!({"action": "accept"}));
        assert_eq!(two.await.unwrap().unwrap(), json!({"action": "accept"}));
        answer(&id_two, json!({"action": "decline"}));
        assert!(deliver_response(&json!({
            "type": "control_response",
            "response": {"subtype": "error", "request_id": id_one, "error": "nope", "error_code": "c"}
        })));
        match one.await.unwrap() {
            Err(HostError::Failed(error)) => assert_eq!(error, ControlError::coded("nope", "c")),
            other => panic!("{other:?}"),
        }
        let third = std::sync::Arc::new(std::sync::Mutex::new(None));
        let waiting = ask(third.clone(), "can_use_tool");
        sent_id(&third);
        closed();
        assert!(matches!(waiting.await.unwrap(), Err(HostError::Closed)));
        assert!(matches!(request_host(Map::new(), None).await, Err(HostError::Closed)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_error_shaped_answer_leaves_a_parked_dialog_parked() {
        let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        STATE.lock().pending.clear();
        opened();
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let parked = {
            let slot = slot.clone();
            tokio::spawn(async move {
                request_with(
                    |id| {
                        *slot.lock().unwrap() = Some(id.to_string());
                        json!({"type": "control_request", "request_id": id, "request": {"subtype": "request_user_dialog", "dialog_kind": "k", "payload": {}}})
                    },
                    None,
                )
                .await
            })
        };
        let id = sent_id(&slot);
        assert!(deliver_response(&json!({
            "type": "control_response",
            "response": {"subtype": "error", "request_id": id, "error": "not mine"}
        })));
        assert_eq!(pending_len(), 1);
        answer(&id, json!({"behavior": "completed", "result": "yes"}));
        assert_eq!(parked.await.unwrap().unwrap(), json!({"behavior": "completed", "result": "yes"}));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn permission_answer_for_another_tool_does_not_consume_the_prompt() {
        let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        STATE.lock().pending.clear();
        opened();
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let parked = {
            let slot = slot.clone();
            tokio::spawn(async move {
                request_with(
                    |id| {
                        *slot.lock().unwrap() = Some(id.to_string());
                        json!({"type": "control_request", "request_id": id, "request": {"subtype": "can_use_tool", "tool_name": "Bash"}})
                    },
                    None,
                ).await
            })
        };
        let id = sent_id(&slot);
        answer(&id, json!({"behavior": "allow", "toolName": "Write"}));
        let denial = json!({"behavior": "deny", "toolName": "Bash", "message": "not approved"});
        answer(&id, denial.clone());
        assert_eq!(parked.await.unwrap().unwrap(), denial);
    }

    #[tokio::test]
    async fn cancelling_withdraws_the_request() {
        let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        STATE.lock().pending.clear();
        opened();
        let cancel = CancellationToken::new();
        let waiting = {
            let cancel = cancel.clone();
            tokio::spawn(async move { request_host(Map::new(), Some(&cancel)).await })
        };
        while pending_len() == 0 {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
        assert!(matches!(waiting.await.unwrap(), Err(HostError::Aborted)));
        assert_eq!(pending_len(), 0);
    }

    fn pending_len() -> usize {
        STATE.lock().pending.len()
    }
}
