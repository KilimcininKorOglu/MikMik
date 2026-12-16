use crate::util::ValueExt;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Value};

use super::super::{ControlError, Ctx, HandlerResult, Reply, Request};
use super::{fail, lifecycle};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static ENDED: AtomicBool = AtomicBool::new(false);
static STOPPED_TURN: AtomicBool = AtomicBool::new(false);
static LAST_STOPPED: AtomicBool = AtomicBool::new(false);

pub fn begin_turn() {
    LAST_STOPPED.store(false, Ordering::SeqCst);
}

pub fn ended() -> bool {
    ENDED.load(Ordering::SeqCst)
}

pub fn last_turn_stopped() -> bool {
    LAST_STOPPED.load(Ordering::SeqCst)
}

pub fn take_stopped_turn() -> bool {
    STOPPED_TURN.swap(false, Ordering::SeqCst)
}

pub fn take_interrupt(rt: &crate::tools::Runtime) -> bool {
    let interrupted = INTERRUPTED.swap(false, Ordering::SeqCst);
    if interrupted {
        STOPPED_TURN.store(true, Ordering::SeqCst);
        LAST_STOPPED.store(true, Ordering::SeqCst);
        rt.abort.store(false, Ordering::SeqCst);
    }
    interrupted
}

fn waiting(rt: &crate::tools::Runtime) -> Vec<String> {
    let queue = rt.inbound.lock().unwrap_or_else(|error| error.into_inner());
    queue.iter().filter_map(|item| crate::stream_events::client_uuid_of(&item.uuid)).collect()
}

fn record_dequeue(rt: &crate::tools::Runtime) {
    if let Ok(mut guard) = rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.record_dequeue();
        }
    }
}

fn drain_waiting(rt: &crate::tools::Runtime, session_id: &str) -> Vec<String> {
    let drained: Vec<_> = rt.inbound.lock().unwrap_or_else(|error| error.into_inner()).drain(..).collect();
    let mut cancelled = Vec::new();
    for item in &drained {
        record_dequeue(rt);
        rt.journal_retract_queued(item);
        crate::bridge::sdk_bridge::consumed(&item.uuid);
        crate::sdk_control::turn_deny::forget(&item.uuid);
        if let Some(client) = crate::stream_events::forget_client_uuid(&item.uuid) {
            cancelled.push(client);
        }
    }
    for client in &cancelled {
        lifecycle::cancelled(client, false, session_id);
    }
    cancelled
}

static DISPATCHING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static CANCELLED_DISPATCH: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn hold_dispatch(items: &[crate::transcript::Queued]) {
    *DISPATCHING.lock().unwrap_or_else(|error| error.into_inner()) = items.iter().map(|item| item.uuid.clone()).collect();
    CANCELLED_DISPATCH.lock().unwrap_or_else(|error| error.into_inner()).clear();
}

pub fn release_dispatch(rt: &crate::tools::Runtime, item: &crate::transcript::Queued) -> bool {
    if !take_cancelled_dispatch(&item.uuid) {
        return true;
    }
    record_dequeue(rt);
    rt.journal_retract_queued(item);
    crate::bridge::sdk_bridge::consumed(&item.uuid);
    crate::sdk_control::turn_deny::forget(&item.uuid);
    crate::stream_events::forget_client_uuid(&item.uuid);
    false
}

fn take_cancelled_dispatch(uuid: &str) -> bool {
    DISPATCHING.lock().unwrap_or_else(|error| error.into_inner()).retain(|held| held != uuid);
    let mut cancelled = CANCELLED_DISPATCH.lock().unwrap_or_else(|error| error.into_inner());
    let Some(at) = cancelled.iter().position(|held| held == uuid) else {
        return false;
    };
    cancelled.swap_remove(at);
    true
}

fn cancel_dispatching(session_id: &str) -> Vec<String> {
    let taken = std::mem::take(&mut *DISPATCHING.lock().unwrap_or_else(|error| error.into_inner()));
    let cancelled: Vec<String> = taken.iter().filter_map(|uuid| crate::stream_events::client_uuid_of(uuid)).collect();
    CANCELLED_DISPATCH.lock().unwrap_or_else(|error| error.into_inner()).extend(taken);
    for client in &cancelled {
        lifecycle::cancelled(client, false, session_id);
    }
    cancelled
}

pub(super) fn stop_turn(ctx: &Ctx, label: Option<crate::interrupt_hook::Label>) -> bool {
    stop_running_turn(&ctx.rt, &ctx.session, label)
}

pub(crate) fn stop_running_turn(
    rt: &std::sync::Arc<crate::tools::Runtime>,
    session: &crate::sdk_control::SessionHandle,
    label: Option<crate::interrupt_hook::Label>,
) -> bool {
    if !session.turn_running() {
        return false;
    }
    if let Some(label) = label {
        crate::interrupt_hook::note(label);
    }
    INTERRUPTED.store(true, Ordering::SeqCst);
    rt.abort.store(true, Ordering::SeqCst);
    // The abort flag is the turn's, not the session's: once the turn has
    // wound down it is lowered so the next turn runs.
    let (rt, session) = (rt.clone(), session.clone());
    tokio::spawn(async move {
        while session.turn_running() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        INTERRUPTED.store(false, Ordering::SeqCst);
        if !ENDED.load(Ordering::SeqCst) {
            rt.abort.store(false, Ordering::SeqCst);
        }
    });
    true
}

fn press_finds_dispatch(named: Option<&str>) -> bool {
    let dispatching = DISPATCHING.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let cancelled = CANCELLED_DISPATCH.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let mut pending = dispatching.iter().filter(|uuid| !cancelled.contains(uuid));
    match named {
        Some(client) => {
            pending.any(|uuid| crate::stream_events::client_uuid_of(uuid).as_deref() == Some(client))
                || crate::stream_events::is_held_uuid(client)
        }
        None => pending.next().is_some() || crate::stream_events::holds_held_uuids(),
    }
}

fn addressed_turn(request: &Request) -> Option<Vec<uuid::Uuid>> {
    if request.get("cancel_queued") == Some(&Value::Bool(true)) {
        return None;
    }
    let ids = request.get("for_user_message_uuids")?.as_array()?;
    if !(1..=8).contains(&ids.len()) {
        return None;
    }
    ids.iter().map(|id| {
        let id = id.as_str().filter(|id| id.len() == 36)?;
        uuid::Uuid::parse_str(id).ok()
    }).collect()
}

fn stop_reaches_pending(rt: &crate::tools::Runtime, aim: &[uuid::Uuid], include_unaddressed: bool) -> bool {
    rt.inbound.lock().unwrap_or_else(|error| error.into_inner()).iter().any(|item| {
        match crate::stream_events::client_uuid_of(&item.uuid) {
            Some(client) => uuid::Uuid::parse_str(&client).is_ok_and(|id| aim.contains(&id)),
            None => include_unaddressed,
        }
    })
}

pub async fn interrupt(ctx: Ctx, request: Request) -> HandlerResult {
    let session_id = ctx.rt.current_conversation_id().unwrap_or_default();
    if request.get("send_now") == Some(&Value::Bool(true)) && request.get("cancel_queued") != Some(&Value::Bool(true)) {
        let named = request.non_empty_str("message_uuid");
        let queue = waiting(&ctx.rt);
        let pressed = match named {
            Some(uuid) => queue.iter().any(|queued| queued == uuid),
            None => !queue.is_empty(),
        };
        let running = ctx.session.turn_running();
        let outcome = if !pressed {
            if press_finds_dispatch(named) { "delivering" } else { "nothing_waiting" }
        } else if !running
            || ctx.rt.abort.load(Ordering::SeqCst)
            || ended()
            || crate::send_now::print::press_waiting()
            || !stop_turn(&ctx, None)
        {
            "delivering"
        } else {
            "stopped"
        };
        if outcome == "stopped" {
            crate::mods::session_stop(running, request.str_at("source").unwrap_or("user"), "client");
        }
        return Ok(Reply::body(json!({ "still_queued": queue, "send_now": outcome })));
    }
    let aim = addressed_turn(&request);
    if let Some(ids) = &aim {
        let (known_match, answers_client) = crate::stream_events::stop_turn_target(ids);
        if known_match == Some(false)
            && ((ctx.session.turn_running() && answers_client)
                || !stop_reaches_pending(&ctx.rt, ids, false))
        {
            return Ok(Reply::body(json!({ "still_queued": waiting(&ctx.rt), "turn": "spared" })));
        }
    }
    let wakeups = (request.get("cancel_loop_wakeups") == Some(&Value::Bool(true))
        && request.get("send_now") != Some(&Value::Bool(true))
        && !request.contains_key("worker_epoch")
        && !ctx.request_id.starts_with("late-bind-interrupt-")
        && !ctx.request_id.starts_with("relay-runner-interrupt-")
        && !matches!(request.str_at("interrupted_by"), Some("system" | "session"))
        && crate::bridge::worker::active().is_none()
        && !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE"))
        .then(crate::tools::extras::cancel_wakeups_on_user_abort);
    crate::tools::bash::stop_message_shells(&ctx.rt, &session_id);
    crate::mods::session_stop(ctx.session.turn_running(), request.str_at("source").unwrap_or("user"), "client");
    let cancel_queued = request.get("cancel_queued") == Some(&Value::Bool(true));
    let cancelled = if cancel_queued {
        let mut cancelled = cancel_dispatching(&session_id);
        cancelled.extend(drain_waiting(&ctx.rt, &session_id));
        Some(cancelled)
    } else {
        None
    };
    let still_queued = waiting(&ctx.rt);
    let label = stop_label(&ctx, &request);
    let mut stopped = stop_turn(&ctx, Some(label.clone()));
    if !stopped && match &aim {
        Some(ids) => stop_reaches_pending(&ctx.rt, ids, true),
        None => !still_queued.is_empty(),
    } {
        crate::interrupt_hook::note(label);
        keep_stop(&ctx);
        stopped = true;
    }
    let spared = request.get("spare_background_tasks") == Some(&Value::Bool(true)) || super::super::initialize::per_task_stop_affordance();
    let markers = if spared {
        Vec::new()
    } else {
        ctx.rt.hold_notification_turns(true);
        stop_agents(&ctx).await
    };
    crate::tools::artifact_watch::pause_auto_replies(false);
    let mut body = json!({ "still_queued": still_queued });
    if let Some(count) = wakeups {
        body["cancelled_loop_wakeups"] = json!(count);
    }
    if aim.is_some() {
        body["turn"] = json!(if stopped { "stopped" } else { "idle" });
    }
    if let Some(cancelled) = cancelled {
        body["cancelled"] = json!(cancelled);
    }
    let mut reply = Reply::body(body);
    for marker in markers {
        reply = reply.with_after(marker);
    }
    Ok(reply)
}

fn stop_label(ctx: &Ctx, request: &Request) -> crate::interrupt_hook::Label {
    let system = ctx.request_id.starts_with("late-bind-interrupt-") || request.contains_key("worker_epoch");
    let source = match request.str_at("interrupted_by") {
        _ if system => "system",
        Some(by @ ("session" | "system")) => by,
        _ => "user",
    };
    crate::interrupt_hook::Label::client(source)
}

fn keep_stop(ctx: &Ctx) {
    INTERRUPTED.store(true, Ordering::SeqCst);
    ctx.rt.abort.store(true, Ordering::SeqCst);
    let (rt, session) = (ctx.rt.clone(), ctx.session.clone());
    tokio::spawn(async move {
        let (mut started, mut idle) = (false, 0);
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if session.turn_running() {
                (started, idle) = (true, 0);
            } else if started {
                break;
            } else if rt.inbound.lock().unwrap_or_else(|error| error.into_inner()).is_empty() {
                // The prompts left the queue without a turn (cancelled).
                idle += 1;
                if idle >= 3 {
                    break;
                }
            }
        }
        INTERRUPTED.store(false, Ordering::SeqCst);
        if !ENDED.load(Ordering::SeqCst) {
            rt.abort.store(false, Ordering::SeqCst);
        }
    });
}

async fn stop_agents(ctx: &Ctx) -> Vec<Value> {
    let tasks: Vec<_> = ctx.rt.running_tasks().into_iter().filter(|task| matches!(task.task_type.as_str(), "local_agent" | "local_workflow")).collect();
    if tasks.is_empty() {
        return Vec::new();
    }
    // Each stopped agent's own conversation ends with the interruption marker,
    // which follows the receipt.
    let session_id = ctx.rt.current_conversation_id().unwrap_or_default();
    let markers: Vec<Value> = tasks
        .iter()
        .filter(|task| task.task_type == "local_agent")
        .map(|task| {
            json!({
                "type": "user",
                "message": { "role": "user", "content": [{ "type": "text", "text": "[Request interrupted by user]" }] },
                "parent_tool_use_id": crate::tools::task::launch_tool_use_id(&ctx.rt, &task.task_id),
                "agent_id": task.task_id,
                "session_id": session_id,
                "uuid": uuid::Uuid::new_v4().to_string(),
                "timestamp": crate::transcript::now_iso(),
            })
        })
        .collect();
    let mut stops = Vec::new();
    for task in &tasks {
        let (rt, id) = (ctx.rt.clone(), task.task_id.clone());
        if task.task_type == "local_workflow" {
            let _ = crate::workflow::stop(&rt, &id);
        } else {
            stops.push(tokio::task::spawn_blocking(move || crate::tools::task::sweep_stop(&rt, &id)));
        }
    }
    for stop in stops {
        let _ = stop.await;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && ctx.rt.running_tasks().iter().any(|running| tasks.iter().any(|task| task.task_id == running.task_id)) {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let tags: Vec<String> = tasks.iter().map(|task| format!("<task-id>{}</task-id>", task.task_id)).collect();
    if let Ok(mut state) = ctx.rt.tasks.lock() {
        state.notifications.retain(|note| !tags.iter().any(|tag| note.text.contains(tag)));
    }
    for event in ctx.rt.take_task_events() {
        let _ = crate::output::emit(&event);
    }
    markers
}

pub async fn end_session(ctx: Ctx, request: Request) -> HandlerResult {
    // A stale `archived` end from an earlier lifecycle of a resumed worker is
    // acknowledged and ignored; a stdio session has no epoch.
    let reason = request.str_at("reason").unwrap_or("unspecified");
    crate::skills::debug_log_at("DEBUG", &format!("[print.ts] end_session received, reason={reason}"));
    let session_id = ctx.rt.current_conversation_id().unwrap_or_default();
    ENDED.store(true, Ordering::SeqCst);
    stop_turn(&ctx, None);
    let dropped = drain_waiting(&ctx.rt, &session_id);
    drop(dropped);
    for task in ctx.rt.running_tasks() {
        let _ = crate::tools::session::task_stop(&ctx.rt, &json!({ "task_id": task.task_id })).await;
    }
    // The session is ending: what the stopped tasks report goes unwritten and
    // wakes no turn.
    if let Ok(mut state) = ctx.rt.tasks.lock() {
        state.notifications.clear();
    }
    drop(ctx.rt.take_task_events());
    ctx.rt.inbound_eof.store(true, Ordering::SeqCst);
    ctx.rt.inbound_notify.notify_waiters();
    Ok(Reply::ack())
}

pub async fn cancel_async_message(ctx: Ctx, request: Request) -> HandlerResult {
    let Some(client) = request.str_at("message_uuid") else {
        return fail("cancel_async_message: message_uuid must be a string");
    };
    let session_id = ctx.rt.current_conversation_id().unwrap_or_default();
    let removed = {
        let mut queue = ctx.rt.inbound.lock().unwrap_or_else(|error| error.into_inner());
        let at = queue
            .iter()
            .position(|item| crate::stream_events::client_uuid_of(&item.uuid).as_deref() == Some(client));
        at.and_then(|at| queue.remove(at)).map(|item| (item, queue.is_empty()))
    };
    let Some((item, idle)) = removed else {
        return Ok(Reply::body(json!({ "cancelled": false })));
    };
    record_dequeue(&ctx.rt);
    ctx.rt.journal_retract_queued(&item);
    crate::bridge::sdk_bridge::consumed(&item.uuid);
    crate::sdk_control::turn_deny::forget(&item.uuid);
    crate::stream_events::forget_client_uuid(&item.uuid);
    lifecycle::cancelled(client, idle && !ctx.session.turn_running(), &session_id);
    Ok(Reply::body(json!({ "cancelled": true, "message_uuid": client })))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpdateOutcome {
    Applied,
    Already,
    TooLate,
    Unsupported,
}

impl UpdateOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Already => "already",
            Self::TooLate => "too_late",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BeforeTarget {
    Absent,
    End,
    Named(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueuedUpdate {
    pub uuid: String,
    pub priority: Option<crate::transcript::QueuePriority>,
    pub before: BeforeTarget,
}

pub(crate) fn parse_update(request: &Request) -> Option<QueuedUpdate> {
    let uuid = request.get("message_uuid")?.as_str().filter(|uuid| !uuid.is_empty())?;
    let priority = match request.get("priority") {
        None => None,
        Some(value) => Some(crate::transcript::QueuePriority::parse(value.as_str()?)?),
    };
    let before = match request.get("before_message_uuid") {
        None => BeforeTarget::Absent,
        Some(Value::Null) => BeforeTarget::End,
        Some(Value::String(name)) => BeforeTarget::Named(name.clone()),
        Some(_) => return None,
    };
    if before == BeforeTarget::Absent && priority.is_none() {
        return None;
    }
    if priority == Some(crate::transcript::QueuePriority::Now) && before != BeforeTarget::Absent {
        return None;
    }
    if request.contains_key("content") {
        return None;
    }
    Some(QueuedUpdate { uuid: uuid.to_string(), priority, before })
}

pub fn patient_drawbridge() -> bool {
    crate::config::growthbook_feature("tengu_patient_drawbridge") == Some(Value::Bool(true))
}

fn queue_update(
    queue: &mut std::collections::VecDeque<crate::transcript::Queued>,
    target: Option<&str>,
    held: bool,
    turn_running: bool,
    update: &QueuedUpdate,
    before_id: Option<&str>,
) -> UpdateOutcome {
    use crate::transcript::{QueuePriority, QueuedOrigin};

    let Some(internal) = target else {
        // Not queued: a prompt still parked before the queue is the intake's
        // to place (`heldUuids`/`isIngesting`) and answers `unsupported`;
        // everything else already left, or never existed.
        return if held { UpdateOutcome::Unsupported } else { UpdateOutcome::TooLate };
    };
    let Some(run_at) = queue.iter().position(|item| item.uuid == internal) else {
        // Known but not waiting: a turn took it in, or it was cancelled.
        return UpdateOutcome::TooLate;
    };
    // An already send-now prompt cannot be rescheduled: repeating the press
    // (or raising its class again) is `applied`/`already`; moving or demoting
    // it is `too_late`. This CLI's own edits never store `now` (a press
    // stores `next`), so the branch answers for entries a delivery layer
    // raised with `promoteToNow`.
    if queue[run_at].priority == QueuePriority::Now {
        return match (&update.before, update.priority) {
            (BeforeTarget::Absent, Some(priority)) if priority != QueuePriority::Later => {
                if priority == QueuePriority::Now { UpdateOutcome::Applied } else { UpdateOutcome::Already }
            }
            _ => UpdateOutcome::TooLate,
        };
    }
    // A send-now press needs the turn's hands free: while a turn is up, the
    // press is refused (`canSendNow`). Only a user prompt can be pressed
    // through (`z` keeps the target among the deliverable prompts).
    if update.priority == Some(QueuePriority::Now)
        && (turn_running || queue[run_at].origin != QueuedOrigin::User)
    {
        return UpdateOutcome::Unsupported;
    }
    let requested = match update.priority {
        Some(QueuePriority::Now) => QueuePriority::Next,
        Some(priority) => priority,
        None => queue[run_at].priority,
    };

    let mut candidates = queue.iter().enumerate().filter(|(index, item)| {
        *index != run_at && item.priority != QueuePriority::Now && item.origin == QueuedOrigin::User
    });
    let destination = match update.before {
        BeforeTarget::Absent => run_at,
        BeforeTarget::End => candidates.rfind(|(at, _)| *at > run_at).map_or(run_at, |(at, _)| at),
        BeforeTarget::Named(_) => {
            let Some(id) = before_id else { return UpdateOutcome::Unsupported };
            let mut first_after = None;
            let Some((at, _)) = candidates.find(|(at, item)| {
                if *at > run_at {
                    first_after.get_or_insert(*at);
                }
                item.uuid == id
            }) else { return UpdateOutcome::Unsupported };
            if first_after == Some(at) { run_at } else { at - usize::from(at > run_at) }
        }
    };

    let old = queue[run_at].priority;
    if old == requested && destination == run_at {
        return if update.priority == Some(QueuePriority::Now) { UpdateOutcome::Applied } else { UpdateOutcome::Already };
    }
    for (at, item) in queue.iter().enumerate() {
        if at == run_at {
            continue;
        }
        let rank = item.priority.rank();
        let at_without_target = at - usize::from(at > run_at);
        if (rank, at) < (old.rank(), run_at) && (rank, at_without_target) >= (requested.rank(), destination) {
            return UpdateOutcome::Unsupported;
        }
    }
    if destination == run_at {
        queue[run_at].priority = requested;
    } else {
        let mut moved = queue.remove(run_at).expect("located prompt");
        moved.priority = requested;
        queue.insert(destination, moved);
    }
    UpdateOutcome::Applied
}

pub async fn update_queued_message(ctx: Ctx, request: Request) -> HandlerResult {
    if !patient_drawbridge() {
        return Err(ControlError::unsupported("update_queued_message"));
    }
    let Some(update) = parse_update(&request) else {
        return Err(ControlError::new("update_queued_message: malformed"));
    };
    // The queue's identity is the client uuid mapping: resolve it before the
    // queue is locked, so no other lock is taken while it is held.
    let target = crate::stream_events::queued_for_client(&update.uuid);
    let held = target.is_none() && crate::stream_events::is_held_uuid(&update.uuid);
    let before = match &update.before {
        BeforeTarget::Named(name) => crate::stream_events::queued_for_client(name),
        _ => None,
    };
    let turn_running = ctx.session.turn_running();
    let outcome = {
        let mut queue = ctx.rt.inbound.lock().unwrap_or_else(|error| error.into_inner());
        queue_update(&mut queue, target.as_deref(), held, turn_running, &update, before.as_deref())
    };
    Ok(Reply::body(json!({ "outcome": outcome.as_str() })))
}

pub async fn poll_event(_ctx: Ctx, _request: Request) -> HandlerResult {
    fail("poll-event delivery is not enabled for this session")
}

#[cfg(test)]
mod queued_update_tests {
    use super::*;
    use crate::transcript::{InputContent, QueuePriority, QueuedOrigin};
    use std::collections::VecDeque;

    const A: &str = "aaaaaaa1-0000-4000-8000-000000000001";
    const B: &str = "aaaaaaa1-0000-4000-8000-000000000002";
    const C: &str = "aaaaaaa1-0000-4000-8000-000000000003";
    const D: &str = "aaaaaaa1-0000-4000-8000-000000000004";

    fn queued(client: &str, priority: QueuePriority) -> crate::transcript::Queued {
        let internal = format!("queue-{client}");
        crate::transcript::Queued {
            content: InputContent::Text(format!("prompt {client}")),
            uuid: internal,
            delivery: String::new(),
            arrived: String::new(),
            origin: QueuedOrigin::User,
            priority,
        }
    }

    fn queue_of(items: &[crate::transcript::Queued]) -> VecDeque<crate::transcript::Queued> {
        items.iter().cloned().collect()
    }

    fn ride_order(queue: &VecDeque<crate::transcript::Queued>) -> Vec<&str> {
        queue.iter().filter(|item| item.priority != QueuePriority::Later)
            .map(|item| item.uuid.strip_prefix("queue-").unwrap()).collect()
    }

    fn full_order(queue: &VecDeque<crate::transcript::Queued>) -> Vec<&str> {
        queue.iter().map(|item| item.uuid.strip_prefix("queue-").unwrap()).collect()
    }

    fn update(uuid: &str, priority: Option<QueuePriority>, before: BeforeTarget) -> QueuedUpdate {
        QueuedUpdate { uuid: uuid.to_string(), priority, before }
    }

    fn queue_update(
        queue: &mut VecDeque<crate::transcript::Queued>, target: Option<&str>, held: bool, running: bool, update: &QueuedUpdate,
    ) -> UpdateOutcome {
        let before = match &update.before {
            BeforeTarget::Named(client) => Some(format!("queue-{client}")),
            _ => None,
        };
        super::queue_update(queue, target, held, running, update, before.as_deref())
    }

    #[test]
    fn demotion_applies_and_the_next_ride_skips_the_later_prompt() {
        let queue = queue_of(&[queued(A, QueuePriority::Next), queued(B, QueuePriority::Next), queued(C, QueuePriority::Next)]);
        let mut queue = queue;
        let outcome = queue_update(&mut queue, Some(format!("queue-{B}").as_str()), false, true, &update(B, Some(QueuePriority::Later), BeforeTarget::Absent));
        assert_eq!(outcome, UpdateOutcome::Applied);
        assert_eq!(ride_order(&queue), [A, C]);
        assert_eq!(full_order(&queue), [A, B, C]);
        assert_eq!(queue[1].priority, QueuePriority::Later);
    }

    #[test]
    fn moving_to_the_end_repositions_only_when_something_is_behind() {
        let queue = queue_of(&[queued(A, QueuePriority::Next), queued(B, QueuePriority::Next), queued(C, QueuePriority::Later)]);
        let mut queue = queue;
        let outcome = queue_update(&mut queue, Some(format!("queue-{A}").as_str()), false, true, &update(A, None, BeforeTarget::End));
        assert_eq!(outcome, UpdateOutcome::Applied);
        assert_eq!(full_order(&queue), [B, C, A]);
    }

    #[test]
    fn a_class_may_not_overtake_an_equal_class_prompt() {
        let queue = queue_of(&[queued(A, QueuePriority::Next), queued(B, QueuePriority::Later), queued(C, QueuePriority::Next)]);
        let mut queue = queue;
        let outcome = queue_update(&mut queue, Some(format!("queue-{B}").as_str()), false, false, &update(B, Some(QueuePriority::Next), BeforeTarget::Absent));
        assert_eq!(outcome, UpdateOutcome::Unsupported);
        assert_eq!(full_order(&queue), [A, B, C]);
        assert_eq!(queue[1].priority, QueuePriority::Later);
    }

    #[test]
    fn repositioning_ahead_of_an_equal_class_prompt_is_refused() {
        let queue = queue_of(&[queued(A, QueuePriority::Next), queued(B, QueuePriority::Next), queued(C, QueuePriority::Later)]);
        let mut queue = queue;
        let outcome = queue_update(&mut queue, Some(format!("queue-{C}").as_str()), false, false, &update(C, Some(QueuePriority::Next), BeforeTarget::Named(B.to_string())));
        assert_eq!(outcome, UpdateOutcome::Unsupported);
        assert_eq!(full_order(&queue), [A, B, C]);
    }

    #[test]
    fn a_consumed_or_unknown_or_parked_uuid_answers_by_state() {
        let consumed = {
            let item = queued(A, QueuePriority::Next);
            item.uuid
        };
        let mut queue = queue_of(&[queued(B, QueuePriority::Next)]);
        let outcome = queue_update(&mut queue, Some(consumed.as_str()), false, true, &update(A, Some(QueuePriority::Later), BeforeTarget::Absent));
        assert_eq!(outcome, UpdateOutcome::TooLate);

        let outcome = queue_update(&mut queue, None, true, true, &update(C, Some(QueuePriority::Later), BeforeTarget::Absent));
        assert_eq!(outcome, UpdateOutcome::Unsupported);

        let outcome = queue_update(&mut queue, None, false, true, &update(D, Some(QueuePriority::Later), BeforeTarget::Absent));
        assert_eq!(outcome, UpdateOutcome::TooLate);
        assert_eq!(full_order(&queue), [B]);
    }

    #[test]
    fn a_send_now_press_answers_by_the_target_and_the_turn() {
        let queue = queue_of(&[queued(A, QueuePriority::Next), queued(B, QueuePriority::Next)]);
        let mut queue = queue;
        let outcome = queue_update(&mut queue, Some(format!("queue-{A}").as_str()), false, false, &update(A, Some(QueuePriority::Now), BeforeTarget::Absent));
        assert_eq!(outcome, UpdateOutcome::Applied);
        assert_eq!(queue[0].priority, QueuePriority::Next);

        let outcome = queue_update(&mut queue, Some(format!("queue-{B}").as_str()), false, true, &update(B, Some(QueuePriority::Now), BeforeTarget::Absent));
        assert_eq!(outcome, UpdateOutcome::Unsupported);

        queue[0].priority = QueuePriority::Now;
        let outcome = queue_update(&mut queue, Some(format!("queue-{A}").as_str()), false, false, &update(A, Some(QueuePriority::Now), BeforeTarget::Absent));
        assert_eq!(outcome, UpdateOutcome::Applied);
        let outcome = queue_update(&mut queue, Some(format!("queue-{A}").as_str()), false, false, &update(A, Some(QueuePriority::Next), BeforeTarget::Absent));
        assert_eq!(outcome, UpdateOutcome::Already);
        let outcome = queue_update(&mut queue, Some(format!("queue-{A}").as_str()), false, false, &update(A, Some(QueuePriority::Later), BeforeTarget::Absent));
        assert_eq!(outcome, UpdateOutcome::TooLate);
        let outcome = queue_update(&mut queue, Some(format!("queue-{A}").as_str()), false, false, &update(A, Some(QueuePriority::Next), BeforeTarget::End));
        assert_eq!(outcome, UpdateOutcome::TooLate);
    }

    #[test]
    fn a_no_change_update_answers_already() {
        let queue = queue_of(&[queued(A, QueuePriority::Next), queued(B, QueuePriority::Next)]);
        let mut queue = queue;
        let outcome = queue_update(&mut queue, Some(format!("queue-{A}").as_str()), false, true, &update(A, Some(QueuePriority::Next), BeforeTarget::Absent));
        assert_eq!(outcome, UpdateOutcome::Already);
        assert_eq!(full_order(&queue), [A, B]);
    }

    #[test]
    fn malformed_bodies_are_refused_before_the_queue() {
        let build = |fields: serde_json::Value| -> Request {
            fields.as_object().cloned().unwrap()
        };
        assert!(parse_update(&build(serde_json::json!({"message_uuid": A}))).is_none());
        assert!(parse_update(&build(serde_json::json!({"message_uuid": A, "priority": "now", "before_message_uuid": B}))).is_none());
        assert!(parse_update(&build(serde_json::json!({"message_uuid": A, "priority": "now", "before_message_uuid": null}))).is_none());
        assert!(parse_update(&build(serde_json::json!({"message_uuid": A, "priority": "later", "content": "x"}))).is_none());
        assert!(parse_update(&build(serde_json::json!({"message_uuid": "", "priority": "later"}))).is_none());
        assert!(parse_update(&build(serde_json::json!({"message_uuid": A, "priority": "someday"}))).is_none());
        assert!(parse_update(&build(serde_json::json!({"message_uuid": A, "priority": 2}))).is_none());
        assert!(parse_update(&build(serde_json::json!({"message_uuid": 5, "priority": "later"}))).is_none());
        assert!(parse_update(&build(serde_json::json!({"message_uuid": A, "before_message_uuid": 7}))).is_none());
        let parsed = parse_update(&build(serde_json::json!({"message_uuid": A, "before_message_uuid": null}))).unwrap();
        assert_eq!(parsed.priority, None);
        assert_eq!(parsed.before, BeforeTarget::End);
        let parsed = parse_update(&build(serde_json::json!({"message_uuid": A, "priority": "next", "before_message_uuid": B}))).unwrap();
        assert_eq!(parsed.priority, Some(QueuePriority::Next));
        assert_eq!(parsed.before, BeforeTarget::Named(B.to_string()));
    }

    #[tokio::test]
    async fn explicit_stop_reports_only_pending_self_paced_wakeups() {
        let rt = std::sync::Arc::new(crate::tools::Runtime::for_test(&std::env::temp_dir()));
        crate::tools::extras::schedule_wakeup(&rt, &json!({
            "delaySeconds": 600, "prompt": "test-loop", "reason": "test", "noop": false
        }));
        let stop = |mut request: Value| {
            request["spare_background_tasks"] = json!(true);
            interrupt(Ctx {
                rt: rt.clone(), session: Default::default(), request_id: "stop-loop".into(),
                cancel: tokio_util::sync::CancellationToken::new(),
            }, request.as_object().unwrap().clone())
        };
        for ignored in [
            json!({}), json!({"cancel_loop_wakeups":"true"}),
            json!({"cancel_loop_wakeups":true,"send_now":true}),
            json!({"cancel_loop_wakeups":true,"worker_epoch":1}),
        ] {
            let body = stop(ignored).await.unwrap().response.unwrap();
            assert!(body.get("cancelled_loop_wakeups").is_none());
            assert!(crate::tools::extras::wakeup_armed());
        }
        for count in [1, 0] {
            let body = stop(json!({"cancel_loop_wakeups":true})).await.unwrap().response.unwrap();
            assert_eq!(body["cancelled_loop_wakeups"], count);
            assert!(crate::tools::extras::pending_wakeup().is_none());
        }
    }

    #[test]
    fn cancel_queued_cancels_prompts_taken_but_not_started() {
        let taken = [queued(A, QueuePriority::Next), queued(B, QueuePriority::Next)];
        hold_dispatch(&taken);
        assert!(cancel_dispatching("session").is_empty());
        assert!(take_cancelled_dispatch(&taken[0].uuid));
        assert!(!take_cancelled_dispatch(&taken[0].uuid));
        assert!(take_cancelled_dispatch(&taken[1].uuid));
        hold_dispatch(&taken[..1]);
        assert!(!take_cancelled_dispatch(&taken[0].uuid));
    }

    #[tokio::test]
    async fn remote_stop_all_holds_late_completions_until_prompt() {
        let dir = std::env::temp_dir().join(format!("stop-all-{}", uuid::Uuid::new_v4()));
        let rt = std::sync::Arc::new(crate::tools::Runtime::for_test(&dir));
        let ctx = crate::sdk_control::Ctx {
            rt: rt.clone(), session: Default::default(), request_id: "stop".into(), cancel: Default::default(),
        };
        assert!(interrupt(ctx, Request::new()).await.is_ok());
        rt.push_notification("late".into(), serde_json::json!({"kind":"task-notification"}));
        assert!(!rt.notification_turn_ready());
        assert_eq!(rt.waiting_notification_texts(), ["late"]);
        rt.hold_notification_turns(false);
        assert!(rt.notification_turn_ready());
    }

    #[tokio::test]
    async fn remote_escape_spares_late_completions() {
        let dir = std::env::temp_dir().join(format!("spare-{}", uuid::Uuid::new_v4()));
        let rt = std::sync::Arc::new(crate::tools::Runtime::for_test(&dir));
        let ctx = crate::sdk_control::Ctx {
            rt: rt.clone(), session: Default::default(), request_id: "escape".into(), cancel: Default::default(),
        };
        let mut request = Request::new();
        request.insert("spare_background_tasks".into(), Value::Bool(true));
        assert!(interrupt(ctx, request).await.is_ok());
        rt.push_notification("late".into(), serde_json::json!({"kind":"task-notification"}));
        assert!(rt.notification_turn_ready());
    }

    #[test]
    fn cancel_queued_drains_every_waiting_prompt() {
        let dir = std::env::temp_dir().join(format!("drain-waiting-{}", uuid::Uuid::new_v4()));
        let rt = crate::tools::Runtime::for_test(&dir);
        let mut named = queued(A, QueuePriority::Next);
        named.uuid = "drain-queue-a".into();
        let mut unnamed = queued(B, QueuePriority::Later);
        unnamed.uuid = "drain-queue-b".into();
        let mut last = queued(C, QueuePriority::Next);
        last.uuid = "drain-queue-c".into();
        crate::stream_events::note_client_uuid(&named.uuid, A.to_string());
        crate::stream_events::note_client_uuid(&last.uuid, C.to_string());
        for item in [&named, &unnamed, &last] {
            rt.journal_push_queued(item);
            rt.inbound.lock().unwrap().push_back(item.clone());
        }
        assert_eq!(rt.journal_snapshot().iter().filter(|entry| entry.contains("prompt aaaaaaa1")).count(), 3);
        assert_eq!(waiting(&rt), [A, C]);

        assert_eq!(drain_waiting(&rt, "session"), [A, C]);
        assert!(rt.inbound.lock().unwrap().is_empty());
        assert!(crate::stream_events::client_uuid_of(&named.uuid).is_none());
        assert!(crate::stream_events::client_uuid_of(&last.uuid).is_none());
        let journal = rt.journal_snapshot();
        assert!(journal.iter().all(|entry| !entry.contains("prompt aaaaaaa1")), "{journal:?}");
        assert!(drain_waiting(&rt, "session").is_empty());
    }
}
