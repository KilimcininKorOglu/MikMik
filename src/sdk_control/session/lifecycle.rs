use serde_json::{json, Value};

fn emit(command_uuid: &str, state: &str, idle: bool, session_id: &str) {
    let mut line = json!({
        "type": "command_lifecycle",
        "command_uuid": command_uuid,
        "state": state,
    });
    if idle {
        line["idle"] = Value::Bool(true);
    }
    line["uuid"] = json!(uuid::Uuid::new_v4().to_string());
    line["session_id"] = json!(session_id);
    let _ = crate::output::emit(&line);
}

#[derive(Clone)]
pub struct Wakeup {
    pub source: &'static str,
    pub scheduled_for: Option<i64>,
    pub text: &'static str,
    pub skills_before: usize,
}

static WAKEUPS: std::sync::Mutex<Vec<(String, Wakeup)>> = std::sync::Mutex::new(Vec::new());

pub fn register_wakeup(queue_uuid: &str, wakeup: Wakeup) {
    WAKEUPS.lock().unwrap_or_else(|error| error.into_inner()).push((queue_uuid.to_string(), wakeup));
}

pub fn take_wakeup(queue_uuid: &str) -> Option<Wakeup> {
    let mut wakeups = WAKEUPS.lock().unwrap_or_else(|error| error.into_inner());
    let at = wakeups.iter().position(|(uuid, _)| uuid == queue_uuid)?;
    Some(wakeups.remove(at).1)
}

pub fn started_wakeup(command_uuid: &str, source: &str, scheduled_for: Option<i64>, session_id: &str) {
    let mut line = json!({
        "type": "command_lifecycle",
        "command_uuid": command_uuid,
        "state": "started",
        "wakeup_source": source,
    });
    if let Some(at) = scheduled_for {
        line["scheduled_for"] = json!(at);
    }
    line["uuid"] = json!(uuid::Uuid::new_v4().to_string());
    line["session_id"] = json!(session_id);
    let _ = crate::output::emit(&line);
}

pub fn queued(command_uuid: &str, session_id: &str) {
    emit(command_uuid, "queued", false, session_id);
}

pub fn started(command_uuids: &[String], session_id: &str) {
    for command_uuid in command_uuids {
        emit(command_uuid, "started", false, session_id);
    }
}

pub fn client_ids(items: &[crate::transcript::Queued]) -> Vec<String> {
    items.iter().filter_map(|item| crate::stream_events::client_uuid_of(&item.uuid)).collect()
}

pub fn finished(rt: &crate::tools::Runtime, command_uuids: &[String], session_id: &str) {
    let stopped = super::interrupt::take_stopped_turn();
    let idle = rt.inbound.lock().unwrap_or_else(|error| error.into_inner()).is_empty();
    for command_uuid in command_uuids {
        if stopped {
            emit(command_uuid, "cancelled", idle, session_id);
        } else {
            emit(command_uuid, "completed", false, session_id);
        }
    }
}

pub fn cancelled(command_uuid: &str, idle: bool, session_id: &str) {
    emit(command_uuid, "cancelled", idle, session_id);
}

static ORIGINS: std::sync::Mutex<Vec<(String, serde_json::Value)>> = std::sync::Mutex::new(Vec::new());

pub fn note_origin(command_uuid: &str, origin: &crate::scheduled_firing::SdkOrigin) {
    let value = match origin {
        crate::scheduled_firing::SdkOrigin::Human => return,
        crate::scheduled_firing::SdkOrigin::ScheduledTrigger { fire_reason } => {
            let mut value = json!({"kind": "task-notification", "subkind": "scheduled-trigger"});
            if let Some(reason) = fire_reason {
                value["fireReason"] = json!(reason);
            }
            value
        }
    };
    let mut origins = ORIGINS.lock().unwrap_or_else(|error| error.into_inner());
    origins.retain(|(uuid, _)| uuid != command_uuid);
    origins.push((command_uuid.to_string(), value));
}

pub(crate) fn take_turn_origin(command_uuids: &[String]) -> serde_json::Value {
    let mut origins = ORIGINS.lock().unwrap_or_else(|error| error.into_inner());
    let last = command_uuids.last().and_then(|last| origins.iter().find(|(uuid, _)| uuid == last).map(|(_, origin)| origin.clone()));
    origins.retain(|(uuid, _)| !command_uuids.contains(uuid));
    last.unwrap_or_else(|| json!({ "kind": "human" }))
}

pub fn stamp_turn(rt: &crate::tools::Runtime, command_uuids: &[String]) {
    super::interrupt::begin_turn();
    let Some(last) = command_uuids.last() else { return };
    let origin = take_turn_origin(command_uuids);
    if let Ok(mut guard) = rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.record.next_prompt = Some((last.clone(), origin));
        }
    }
}

static REPLAY_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn configure_replay(enabled: bool) {
    REPLAY_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn replay_enabled() -> bool {
    REPLAY_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

static REPLAY: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());

pub fn stage_replay(items: &[crate::transcript::Queued]) {
    let mut frames = REPLAY.lock().unwrap_or_else(|error| error.into_inner());
    frames.clear();
    frames.extend(items.iter().map(prompt_replay));
}

fn replay(content: Value, uuid: &str, timestamp: &str) -> Value {
    json!({
        "type": "user", "message": {"role": "user", "content": content},
        "parent_tool_use_id": null, "uuid": uuid, "timestamp": timestamp, "isReplay": true,
    })
}

pub(crate) fn prompt_replay(item: &crate::transcript::Queued) -> Value {
    let uuid = crate::stream_events::client_uuid_of(&item.uuid);
    replay(item.content.as_value(), uuid.as_deref().unwrap_or(&item.uuid), &item.arrived)
}

pub(crate) fn notification_replay(note: &crate::tools::TaskNotification) -> Value {
    let mut frame = replay(json!(note.text), &note.uuid, &note.arrived);
    frame["origin"] = note.origin.clone();
    frame
}

pub fn take_replay() -> Vec<Value> {
    std::mem::take(&mut *REPLAY.lock().unwrap_or_else(|error| error.into_inner()))
}
