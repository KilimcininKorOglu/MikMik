use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::repl::{self, Step};

const MAX_KINDS: usize = 32;

pub(crate) enum Reply {
    Completed(Value),
    Cancelled,
}

pub(crate) struct Forwarded {
    pub request_id: String,
    pub reply: oneshot::Receiver<Reply>,
}

#[derive(Default)]
struct Channel {
    kinds: Vec<String>,
    pending: HashMap<String, oneshot::Sender<Reply>>,
    frames: Vec<(String, Value)>,
}

static CHANNEL: Mutex<Option<Channel>> = Mutex::new(None);

fn channel<T>(f: impl FnOnce(&mut Channel) -> T) -> T {
    f(CHANNEL.lock().unwrap_or_else(|error| error.into_inner()).get_or_insert_with(Channel::default))
}

pub(super) fn reset() {
    *CHANNEL.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

pub(super) fn declare(kinds: Option<&Value>) {
    let Some(Value::Array(list)) = kinds else { return };
    let declared: Vec<&str> = list
        .iter()
        .filter_map(Value::as_str)
        .filter(|kind| (1..=64).contains(&kind.encode_utf16().count()))
        .take(MAX_KINDS)
        .collect();
    channel(|channel| {
        for kind in declared {
            if channel.kinds.len() >= MAX_KINDS {
                break;
            }
            if !channel.kinds.iter().any(|known| known == kind) {
                channel.kinds.push(kind.to_string());
            }
        }
    });
}

pub(super) fn answer(payload: &Value) -> bool {
    let Some(request_id) = payload.pointer("/response/request_id").and_then(Value::as_str) else { return false };
    if !channel(|channel| channel.pending.contains_key(request_id)) {
        return false;
    }
    if payload.pointer("/response/subtype").and_then(Value::as_str) != Some("success") {
        return false;
    }
    let reply = match payload.pointer("/response/response/behavior").and_then(Value::as_str) {
        Some("completed") => Reply::Completed(payload.pointer("/response/response/result").cloned().unwrap_or(Value::Null)),
        Some("cancelled") => Reply::Cancelled,
        _ => return false,
    };
    let Some(sender) = channel(|channel| {
        channel.frames.retain(|(id, _)| id != request_id);
        channel.pending.remove(request_id)
    }) else { return false };
    let _ = sender.send(reply);
    let state = super::permission_forward::settled_state();
    repl::mirror_live(|_| state);
    true
}

pub(crate) fn forward(kind: &str, payload: Value) -> Option<Forwarded> {
    if !channel(|channel| channel.kinds.iter().any(|known| known == kind)) {
        return None;
    }
    let request_id = uuid::Uuid::new_v4().to_string();
    let (sender, reply) = oneshot::channel();
    let frame = json!({
        "type": "control_request",
        "request_id": request_id,
        "request": {"subtype": "request_user_dialog", "dialog_kind": kind, "payload": payload},
    });
    if super::permission_forward::kept_at_terminal(&request_id, &frame) {
        return None;
    }
    channel(|channel| {
        channel.pending.insert(request_id.clone(), sender);
        channel.frames.push((request_id.clone(), frame.clone()));
    });
    let mut steps = super::permission_forward::settled_state();
    let sent = repl::mirror_live(|cse| {
        let mut frame = frame;
        frame["session_id"] = json!(cse);
        steps.push(Step::Events(vec![frame]));
        steps
    });
    if !sent {
        channel(|channel| {
            channel.frames.retain(|(id, _)| *id != request_id);
            channel.pending.remove(&request_id)
        });
        return None;
    }
    Some(Forwarded { request_id, reply })
}

pub(crate) fn withdraw(request_id: &str) {
    if channel(|channel| {
        channel.frames.retain(|(id, _)| id != request_id);
        channel.pending.remove(request_id)
    })
    .is_none()
    {
        return;
    }
    let mut steps = super::permission_forward::settled_state();
    repl::mirror_live(|cse| {
        steps.push(Step::Events(vec![json!({
            "type": "control_cancel_request",
            "request_id": request_id,
            "session_id": cse,
        })]));
        steps
    });
}

pub(super) fn waiting() -> bool {
    channel(|channel| !channel.pending.is_empty())
}

pub(super) fn pending_requests() -> Vec<Value> {
    channel(|channel| channel.frames.iter().map(|(_, frame)| frame.clone()).collect())
}
