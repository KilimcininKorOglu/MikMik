use super::mailbox::{self, Entry, Message};
use super::protocol::{self, Idle};
use super::text::{self, Rendered};
use crate::agent::AgentEvent;
use crate::tools::task::team as glue;
use crate::tools::Runtime;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc::UnboundedSender;

const TEAMMATE_POLL_MS: u64 = 500;
const LEAD_POLL_MS: u64 = 1000;

static WATCHERS: Mutex<Vec<crate::fs_wake::Notifier>> = Mutex::new(Vec::new());

pub(crate) fn mail_written() {
    for watcher in WATCHERS.lock().unwrap_or_else(|error| error.into_inner()).iter() {
        watcher.notify();
    }
}

pub(crate) fn watch_inboxes(
    paths: impl Fn() -> Vec<std::path::PathBuf> + Send + 'static,
    every: std::time::Duration,
    mut tick: impl FnMut() -> Option<std::time::Instant> + Send + 'static,
) {
    let _ = std::thread::Builder::new().name("claude-team-inbox".into()).stack_size(8 * 1024 * 1024).spawn(move || {
        let mut waiter = crate::fs_wake::Waiter::new();
        WATCHERS.lock().unwrap_or_else(|error| error.into_inner()).push(waiter.notifier());
        loop {
            // Armed before the look, so a write that lands during it still ends the wait.
            let watched = paths();
            let armed = !watched.is_empty() && waiter.arm(watched.iter().map(std::path::PathBuf::as_path));
            let again = tick();
            let backstop = std::time::Instant::now() + if armed { crate::fs_wake::BACKSTOP } else { every };
            waiter.wait_until(Some(again.map_or(backstop, |again| again.min(backstop))));
        }
    });
}

const GATHER: std::time::Duration = std::time::Duration::from_millis(15);

fn team_paths() -> Vec<std::path::PathBuf> {
    let Some(team) = super::current_team() else { return Vec::new() };
    let dir = super::store::team_dir(&team);
    let inboxes = dir.join("inboxes");
    vec![dir, inboxes]
}

struct Live {
    name: String,
    task_id: String,
    rt: Arc<Runtime>,
    tx: UnboundedSender<AgentEvent>,
    idle: bool,
    since: std::time::Instant,
    shutdown_ids: HashSet<String>,
}

static LIVE: Mutex<Vec<Live>> = Mutex::new(Vec::new());
static ENGINE: Mutex<()> = Mutex::new(());
static REQUESTED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
static TERMINATED: Mutex<Vec<String>> = Mutex::new(Vec::new());
static SPAWNED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn live<R>(f: impl FnOnce(&mut Vec<Live>) -> R) -> R {
    f(&mut LIVE.lock().unwrap_or_else(|error| error.into_inner()))
}

pub struct Ended {
    pub task_id: String,
    pub text: Option<String>,
    pub messages: Vec<crate::api::Message>,
    pub failure: Option<String>,
    pub interrupted: bool,
    pub shut_down: bool,
    pub carried: Vec<String>,
}

pub fn register(rt: &Arc<Runtime>, tx: &UnboundedSender<AgentEvent>, name: &str, task_id: &str) {
    live(|all| {
        all.retain(|entry| entry.task_id != task_id);
        all.push(Live { name: name.into(), task_id: task_id.into(), rt: rt.clone(), tx: tx.clone(), idle: false, since: std::time::Instant::now(), shutdown_ids: HashSet::new() });
    });
    SPAWNED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    start_pollers();
    mail_written();
}

pub fn spawned_count() -> usize {
    SPAWNED.load(std::sync::atomic::Ordering::SeqCst)
}

#[derive(Clone, Debug)]
pub struct View {
    pub name: String,
    pub color: Option<String>,
    pub description: String,
    pub idle: bool,
    pub since: std::time::Instant,
    pub task_id: String,
}

pub fn views() -> Vec<View> {
    let members = super::members();
    let panes = PANE_STATE.lock().unwrap_or_else(|error| error.into_inner()).clone();
    live(|all| {
        members
            .into_iter()
            .filter_map(|member| {
                let Some(task_id) = member.task_id.clone() else {
                    let (idle, since) = panes.get(&member.name).copied().unwrap_or((false, std::time::Instant::now()));
                    return super::panes::teammate_pane(&member.name).is_some().then(|| View {
                        task_id: member.agent_id.clone(), name: member.name, color: member.color, description: member.description, idle, since,
                    });
                };
                let entry = all.iter().find(|entry| entry.task_id == task_id)?;
                Some(View { name: member.name, color: member.color, description: member.description, idle: entry.idle, since: entry.since, task_id })
            })
            .collect()
    })
}

static PANE_STATE: std::sync::LazyLock<Mutex<std::collections::HashMap<String, (bool, std::time::Instant)>>> =
    std::sync::LazyLock::new(Mutex::default);

fn note_pane_idle(name: &str, idle: bool) {
    let mut panes = PANE_STATE.lock().unwrap_or_else(|error| error.into_inner());
    match panes.get(name) {
        Some((was, _)) if *was == idle => {}
        _ => {
            panes.insert(name.to_string(), (idle, std::time::Instant::now()));
        }
    }
}

pub(crate) fn pane_spawned(name: &str) {
    PANE_STATE.lock().unwrap_or_else(|error| error.into_inner()).insert(name.to_string(), (false, std::time::Instant::now()));
}

const SHOWN_PLANS_MAX: usize = 1024;

static SHOWN_PLANS: std::sync::LazyLock<Mutex<std::collections::HashMap<String, Option<String>>>> =
    std::sync::LazyLock::new(Mutex::default);

pub(crate) fn plan_digest(plan: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(plan.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn note_shown_plan(request_id: &str, plan: &str) {
    let digest = plan_digest(plan);
    let mut shown = SHOWN_PLANS.lock().unwrap_or_else(|error| error.into_inner());
    match shown.get(request_id) {
        None if shown.len() < SHOWN_PLANS_MAX => {
            shown.insert(request_id.to_string(), Some(digest));
        }
        None => crate::skills::debug_log_at(
            "WARN",
            "[planDigest] The record of shown plans is full, so an approval of a new plan request will be refused until the conversation is cleared",
        ),
        Some(Some(recorded)) if *recorded != digest => {
            shown.insert(request_id.to_string(), None);
        }
        Some(_) => {}
    }
}

pub(crate) fn shown_plan(request_id: &str) -> Option<String> {
    SHOWN_PLANS.lock().unwrap_or_else(|error| error.into_inner()).get(request_id).cloned().flatten()
}

fn refresh_pane_idle(team: &str) {
    let Some(config) = super::store::read_config(team) else { return };
    for member in config.get("members").and_then(Value::as_array).into_iter().flatten() {
        let (Some(name), Some(active)) = (member.get("name").and_then(Value::as_str), member.get("isActive").and_then(Value::as_bool)) else { continue };
        if super::panes::teammate_pane(name).is_some() {
            note_pane_idle(name, !active);
        }
    }
}

fn ask_lead(team: &str, from: &str, request: &Value) {
    let Some(request_id) = request.get("request_id").and_then(Value::as_str).map(str::to_string) else { return };
    if request.get("agent_id").and_then(Value::as_str) != Some(from) {
        crate::skills::debug_log_line(&format!("[InboxPoller] Dropping permission request {request_id}: agent_id does not match sender {from}"));
        return;
    }
    let tool = request.get("tool_name").and_then(Value::as_str).unwrap_or("(unnamed tool)").to_string();
    let input = request.get("input").cloned().unwrap_or_else(|| json!({}));
    let tool_use_id = request.get("tool_use_id").and_then(Value::as_str).map(str::to_string);
    let (reply, answer) = tokio::sync::oneshot::channel();
    let lead = LEAD_CHANNEL.lock().unwrap_or_else(|error| error.into_inner()).clone().filter(|lead| !lead.is_closed());
    let asked = lead.is_some_and(|lead| {
        lead.send(AgentEvent::PermissionRequest {
            tool: tool.clone(), input: input.clone(), reason: None, auto_deny: None, no_always_allow: false, requested_by: Some(from.to_string()), streak: None, reply,
        })
        .is_ok()
    });
    let (team, from) = (team.to_string(), from.to_string());
    std::thread::spawn(move || {
        let response = if asked { answer.blocking_recv().ok() } else { None };
        let frame = permission_response_frame(&request_id, tool_use_id.as_deref(), &tool, response.as_ref(), &input);
        let delivered = mailbox::write(&from, &team, &Message::new(super::LEAD, frame.to_string())).is_some();
        crate::skills::debug_log_line(&if delivered {
            format!("[PermissionSync] Sent permission response for {request_id} to worker {from} via mailbox")
        } else {
            format!("[PermissionSync] FAILED to deliver permission response for {request_id} to worker {from} via mailbox")
        });
    });
}

pub(crate) fn permission_response_frame(request_id: &str, tool_use_id: Option<&str>, tool: &str, response: Option<&crate::agent::PermissionResponse>, shown: &Value) -> Value {
    use crate::agent::PermissionResponse;
    let mut approved = serde_json::Map::new();
    if let Some(id) = tool_use_id {
        approved.insert("tool_use_id".into(), json!(id));
    }
    approved.insert("tool_name".into(), json!(tool));
    approved.insert("input_digest".into(), json!(super::teammate_process::input_digest(tool, shown)));
    let mut frame = serde_json::Map::new();
    frame.insert("type".into(), json!("permission_response"));
    frame.insert("request_id".into(), json!(request_id));
    let allowed = matches!(response, Some(PermissionResponse::Allow { .. }));
    frame.insert("subtype".into(), json!(if allowed { "success" } else { "error" }));
    if let Some(id) = tool_use_id {
        frame.insert("tool_use_id".into(), json!(id));
    }
    frame.insert("approved_request".into(), Value::Object(approved));
    match response {
        Some(PermissionResponse::Allow { updates, input, .. }) => {
            let mut answer = serde_json::Map::new();
            answer.insert("updated_input".into(), input.clone().unwrap_or_else(|| shown.clone()));
            let updates: Vec<Value> = updates.iter().filter_map(crate::bridge::permission_forward::wire_update).collect();
            if !updates.is_empty() {
                answer.insert("permission_updates".into(), Value::Array(updates));
            }
            frame.insert("response".into(), Value::Object(answer));
        }
        other => {
            let feedback = match other {
                Some(PermissionResponse::Deny { feedback }) => feedback.clone().filter(|text| !text.is_empty()),
                _ => None,
            };
            frame.insert("error".into(), json!(feedback.unwrap_or_else(|| "Permission denied".to_string())));
        }
    }
    Value::Object(frame)
}

fn restarted(task_id: &str) {
    live(|all| {
        if let Some(entry) = all.iter_mut().find(|entry| entry.task_id == task_id) {
            entry.since = std::time::Instant::now();
        }
    });
}

pub fn alive() -> usize {
    let panes = super::members().iter().filter(|member| member.task_id.is_none() && super::panes::teammate_pane(&member.name).is_some()).count();
    live(|all| all.len()) + panes
}

static LEAD_CHANNEL: Mutex<Option<UnboundedSender<AgentEvent>>> = Mutex::new(None);

pub fn bind_lead(tx: &UnboundedSender<AgentEvent>) {
    *LEAD_CHANNEL.lock().unwrap_or_else(|error| error.into_inner()) = Some(tx.clone());
}

fn channel_for(registered: &UnboundedSender<AgentEvent>) -> UnboundedSender<AgentEvent> {
    match LEAD_CHANNEL.lock().unwrap_or_else(|error| error.into_inner()).as_ref() {
        Some(lead) if !lead.is_closed() => lead.clone(),
        _ => registered.clone(),
    }
}

pub fn stop(name: &str) -> bool {
    let Some(team) = super::current_team() else { return false };
    if super::member_by_name(name).is_none() {
        return false;
    }
    end_loop(name);
    super::panes::teardown_teammate(name);
    remove_teammate(&team, name);
    true
}

pub fn interrupt(name: &str) -> bool {
    live(|all| {
        let Some(entry) = all.iter().find(|entry| entry.name == name) else { return false };
        if !entry.idle {
            entry.rt.abort.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        true
    })
}

pub fn tell(name: &str, text: String) -> bool {
    let found = live(|all| all.iter().find(|entry| entry.name == name).map(|entry| (entry.rt.clone(), entry.tx.clone(), entry.task_id.clone())));
    let Some((rt, tx, task_id)) = found else { return false };
    let delivered = glue::tell(&rt, &channel_for(&tx), &task_id, text);
    if delivered {
        live(|all| {
            if let Some(entry) = all.iter_mut().find(|entry| entry.task_id == task_id) {
                if entry.idle {
                    entry.idle = false;
                    entry.since = std::time::Instant::now();
                }
            }
        });
    }
    delivered
}

pub fn conversation(task_id: &str) -> Option<(Vec<crate::api::Message>, String)> {
    let rt = live(|all| all.iter().find(|entry| entry.task_id == task_id).map(|entry| entry.rt.clone()))?;
    glue::conversation(&rt, task_id)
}

pub fn record_shutdown_request(request_id: &str, target: &str) {
    REQUESTED.lock().unwrap_or_else(|error| error.into_inner()).push((request_id.to_string(), target.to_string()));
}

pub fn forget_requests_to(name: &str) {
    REQUESTED.lock().unwrap_or_else(|error| error.into_inner()).retain(|(_, target)| target != name);
}

pub fn shutdown_pending(name: &str, request_id: &str) -> bool {
    live(|all| all.iter().any(|entry| entry.name == name && entry.shutdown_ids.contains(request_id)))
}

pub fn end_loop(name: &str) {
    let found = live(|all| all.iter().find(|entry| entry.name == name).map(|entry| (entry.rt.clone(), entry.task_id.clone())));
    if let Some((rt, task_id)) = found {
        glue::end(&rt, &task_id);
    }
}

fn start_pollers() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let mut seen = std::collections::HashMap::new();
        watch_inboxes(team_paths, std::time::Duration::from_millis(TEAMMATE_POLL_MS), move || teammate_watch(&mut seen));
    });
}

pub fn start_lead_poller() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let mut seen = None;
        watch_inboxes(team_paths, std::time::Duration::from_millis(LEAD_POLL_MS), move || lead_watch(&mut seen));
    });
}

fn teammate_watch(seen: &mut std::collections::HashMap<String, std::time::Instant>) -> Option<std::time::Instant> {
    let Some(team) = super::current_team() else {
        seen.clear();
        return None;
    };
    let now = std::time::Instant::now();
    let idle: Vec<String> = live(|all| all.iter().filter(|entry| entry.idle).map(|entry| entry.name.clone()).collect());
    seen.retain(|name, _| idle.contains(name));
    let mut again: Option<std::time::Instant> = None;
    let mut due = false;
    for name in idle {
        if mailbox::read_unread(&name, &team).is_empty() {
            seen.remove(&name);
            continue;
        }
        let ready = *seen.entry(name).or_insert(now) + GATHER;
        if ready <= now {
            due = true;
        } else {
            again = Some(again.map_or(ready, |again| again.min(ready)));
        }
    }
    if due {
        let delivered = teammate_tick(|name| seen.get(name).is_some_and(|first| *first + GATHER <= now));
        for name in delivered {
            seen.remove(&name);
        }
    }
    idle_claims(&team);
    again
}

fn lead_watch(seen: &mut Option<std::time::Instant>) -> Option<std::time::Instant> {
    let Some(team) = super::current_team() else {
        *seen = None;
        return None;
    };
    if super::members().is_empty() {
        *seen = None;
        return None;
    }
    if super::members().iter().any(|member| member.task_id.is_none()) {
        refresh_pane_idle(&team);
    }
    // Check busy BEFORE reading unread so a teammate that wrote its idle notice
    // and then flipped `idle = true` cannot leave us seeing `busy = false` with
    // a pre-idle inbox snapshot (which would split `shutdown_rejected` and its
    // `idle_notification` across two lead turns).
    let panes: Vec<String> = super::members().into_iter().filter(|member| member.task_id.is_none()).map(|member| member.name).collect();
    let busy = live(|all| all.iter().any(|entry| !entry.idle))
        || PANE_STATE.lock().unwrap_or_else(|error| error.into_inner()).iter().any(|(name, (idle, _))| !idle && panes.contains(name));
    let unread = mailbox::read_unread(super::LEAD, &team);
    if unread.is_empty() {
        *seen = None;
        return None;
    }
    let now = std::time::Instant::now();
    let first = *seen.get_or_insert(now);
    let urgent = unread.iter().any(|entry| entry.text.contains("\"permission_request\""));
    let ready = if urgent {
        now
    } else if busy {
        first + std::time::Duration::from_millis(LEAD_POLL_MS)
    } else {
        first + GATHER
    };
    if ready > now {
        return Some(ready);
    }
    *seen = None;
    lead_tick();
    None
}

fn rendered(entry: &Entry) -> Rendered<'_> {
    Rendered { from: &entry.from, text: &entry.text, color: entry.color.as_deref(), summary: entry.summary.as_deref() }
}

struct Delivery {
    text: String,
    entries: Vec<Entry>,
    shutdown_ids: Vec<String>,
}

fn collect(name: &str, team: &str) -> Option<Delivery> {
    collect_batch(name, mailbox::read_unread(name, team), |dropped| {
        mailbox::mark_read(name, team, Some(dropped));
    })
}

fn collect_batch(name: &str, mut unread: Vec<Entry>, acknowledge_dropped: impl FnOnce(&[Entry])) -> Option<Delivery> {
    if unread.is_empty() {
        return None;
    }
    // A shutdown request goes alone and first; the rest stays unread for the
    // next delivery.
    if let Some((at, request_id)) = shutdown_first(&unread) {
        let entry = unread.swap_remove(at);
        crate::skills::debug_log_line(&format!(
            "[inProcessRunner] {name} received shutdown request from {} (prioritized over {at} unread messages)",
            entry.from
        ));
        let text = text::join(&[rendered(&entry)], false);
        return Some(Delivery { text, entries: vec![entry], shutdown_ids: vec![request_id] });
    }

    // Only the rendered view changes. Acknowledgement needs the original wire text,
    // including every discarded frame in a mixed batch.
    let mut items = Vec::with_capacity(unread.len());
    let mut verdicts = Vec::new();
    for entry in &unread {
        if !protocol::is_protocol_frame(&entry.text) {
            items.push(rendered(entry));
        } else if entry.from == super::LEAD {
            if let Some(response) = protocol::parse_plan_response(&entry.text) {
                verdicts.push((items.len(), protocol::plan_verdict_text(&response)));
                items.push(rendered(entry));
            }
        }
    }
    if items.is_empty() {
        acknowledge_dropped(&unread);
        return None;
    }
    for (at, verdict) in &verdicts {
        items[*at] = Rendered { from: items[*at].from, text: verdict, color: None, summary: None };
    }
    Some(Delivery { text: text::join(&items, false), entries: unread, shutdown_ids: Vec::new() })
}

/// The first unread shutdown request the lead itself sent, with its id.
fn shutdown_first(unread: &[Entry]) -> Option<(usize, String)> {
    unread.iter().enumerate().find_map(|(at, entry)| {
        let request = protocol::parse_shutdown_request(&entry.text)?;
        (entry.from == super::LEAD && request.from == entry.from).then_some((at, request.request_id))
    })
}

/// The first pending task nobody owns whose blockers are all completed.
fn first_open(tasks: &[crate::tools::tasks::Task]) -> Option<&crate::tools::tasks::Task> {
    use crate::tools::tasks::Status;
    let open: HashSet<&str> = tasks.iter().filter(|task| task.status != Status::Completed).map(|task| task.id.as_str()).collect();
    tasks.iter().find(|task| {
        task.status == Status::Pending
            && task.owner.as_deref().is_none_or(str::is_empty)
            && task.blocked_by.iter().all(|blocker| !open.contains(blocker.as_str()))
    })
}

/// Claims the first open task for an idle teammate and words the turn that
/// starts it.
fn claim_open_task(rt: &Runtime, name: &str) -> Option<String> {
    if !crate::agent::teammate_task_list_tools(rt) {
        return None;
    }
    let list = crate::tools::tasks::list_id(rt);
    let tasks = crate::tools::tasks::read_all(&list);
    let task = first_open(&tasks)?;
    if let Err(reason) = crate::tools::tasks::claim(&list, &task.id, name) {
        crate::skills::debug_log_line(&format!("[inProcessRunner] Failed to claim task #{}: {reason}", task.id));
        return None;
    }
    crate::tools::tasks::start(&list, &task.id);
    crate::skills::debug_log_line(&format!("[inProcessRunner] Claimed task #{}: {}", task.id, task.subject));
    Some(text::open_task_prompt(&task.id, &task.subject, &task.description))
}

/// Idle teammates with nothing unread pick up open work from the task list.
fn idle_claims(team: &str) {
    let _engine = ENGINE.lock().unwrap_or_else(|error| error.into_inner());
    let idle: Vec<(String, String, Arc<Runtime>, UnboundedSender<AgentEvent>)> = live(|all| {
        all.iter().filter(|entry| entry.idle).map(|entry| (entry.name.clone(), entry.task_id.clone(), entry.rt.clone(), entry.tx.clone())).collect()
    });
    for (name, task_id, rt, tx) in idle {
        if !mailbox::read_unread(&name, team).is_empty() {
            continue;
        }
        let Some(prompt) = claim_open_task(&rt, &name) else { continue };
        let delivery = Delivery { text: text::teammate_message("task-list", &prompt, None, None, false), entries: Vec::new(), shutdown_ids: Vec::new() };
        wake(&rt, &channel_for(&tx), &name, &task_id, team, delivery, None);
    }
}

fn teammate_tick(due: impl Fn(&str) -> bool) -> Vec<String> {
    let Some(team) = super::current_team() else { return Vec::new() };
    let _engine = ENGINE.lock().unwrap_or_else(|error| error.into_inner());
    let idle: Vec<(String, String, Arc<Runtime>, UnboundedSender<AgentEvent>)> = live(|all| {
        all.iter().filter(|entry| entry.idle && due(&entry.name)).map(|entry| (entry.name.clone(), entry.task_id.clone(), entry.rt.clone(), entry.tx.clone())).collect()
    });
    let mut delivered = Vec::new();
    for (name, task_id, rt, tx) in idle {
        let Some(delivery) = collect(&name, &team) else { continue };
        wake(&rt, &channel_for(&tx), &name, &task_id, &team, delivery, None);
        delivered.push(name);
    }
    delivered
}

fn wake(rt: &Arc<Runtime>, tx: &UnboundedSender<AgentEvent>, name: &str, task_id: &str, team: &str, delivery: Delivery, carried: Option<String>) {
    let text = match carried {
        Some(carried) => format!("{carried}\n\n{}", delivery.text),
        None => delivery.text,
    };
    // Mark busy (and record shutdown request ids) BEFORE spawning the resumed
    // teammate thread so `lead_watch` never observes `idle == true` while the
    // resumed teammate is already executing and writing replies to the lead.
    live(|all| {
        if let Some(entry) = all.iter_mut().find(|entry| entry.task_id == task_id) {
            entry.idle = false;
            entry.since = std::time::Instant::now();
            entry.shutdown_ids.extend(delivery.shutdown_ids.iter().cloned());
        }
    });
    if glue::resume(rt, tx, task_id, text) {
        if !delivery.entries.is_empty() {
            mailbox::mark_read(name, team, Some(&delivery.entries));
        }
    } else {
        live(|all| {
            if let Some(entry) = all.iter_mut().find(|entry| entry.task_id == task_id) {
                entry.idle = true;
            }
        });
    }
}

pub(crate) fn turn_summary(messages: &[crate::api::Message]) -> Option<String> {
    use crate::api::ContentBlock;
    for message in messages.iter().rev() {
        if message.role == "user" && !message.content.iter().any(|block| matches!(block, ContentBlock::ToolResult { .. })) {
            break;
        }
        if message.role != "assistant" {
            continue;
        }
        for block in message.content.iter().rev() {
            let ContentBlock::ToolUse { name, input, .. } = block else { continue };
            if name != "SendMessage" {
                continue;
            }
            let Some(to) = input.get("to").and_then(Value::as_str) else { continue };
            if to == "*" || to == super::LEAD || to == "main" {
                continue;
            }
            let body = match input.get("message") {
                Some(Value::String(text)) => text.clone(),
                _ => continue,
            };
            let label = match input.get("summary").and_then(Value::as_str) {
                Some(summary) => summary.to_string(),
                None => body.chars().take(80).collect(),
            };
            return Some(format!("[to {}] {}", text::clip(to, text::SUMMARY_MAX), text::clip(&label, text::SUMMARY_MAX)));
        }
    }
    None
}

fn write_to_lead(member: &super::Member, team: &str, idle: &Idle<'_>) -> bool {
    let frame = protocol::idle_notification(&member.name, idle);
    let mut message = Message::new(member.name.clone(), frame.to_string());
    message.color = member.color.clone();
    mailbox::write(super::LEAD, team, &message).is_some()
}

fn idle_hook_feedback(rt: &Arc<Runtime>, tx: &UnboundedSender<AgentEvent>, member: &super::Member, team: &str) -> Option<String> {
    use crate::hooks::HookEvent;
    if !rt.hooks.has(HookEvent::TeammateIdle) {
        return None;
    }
    let base = crate::agent::hook_payload(rt, "TeammateIdle", None, None, vec![
        ("teammate_name", json!(member.name)),
        ("team_name", json!(team)),
    ]);
    let mut payload = serde_json::Map::new();
    for (key, value) in base.as_object().into_iter().flatten() {
        if key == "permission_mode" {
            continue;
        }
        payload.insert(key.clone(), value.clone());
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
    let turn = crate::hook_kinds::HookTurn { rt, agent_id: rt.agent_task_id(), messages: &[] };
    let tool_use_id = uuid::Uuid::new_v4().to_string();
    let run = runtime.block_on(rt.hooks.run_event_in(HookEvent::TeammateIdle, None, &tool_use_id, &Value::Object(payload), Some(&turn)));
    let session_id = rt.current_conversation_id().unwrap_or_default();
    for record in &run.records {
        let _ = tx.send(AgentEvent::HookLifecycle(record.stream_event(&session_id)));
    }
    let feedback: Vec<String> = run
        .blockings
        .iter()
        .map(|(text, _)| format!("TeammateIdle hook feedback:\n{}", crate::agent::escape_reminder_tags(text)))
        .collect();
    (!feedback.is_empty()).then(|| feedback.join("\n"))
}

pub fn turn_ended(rt: &Arc<Runtime>, tx: &UnboundedSender<AgentEvent>, ended: Ended) {
    // A teammate resumed from here runs on the lead's live channel, not the one its last turn
    // was started on (the lead may have left that turn long ago).
    let live_tx = channel_for(tx);
    let tx = &live_tx;
    let Some(member) = super::member_by_task(&ended.task_id) else { return };
    let Some(team) = super::current_team() else { return };
    if ended.shut_down {
        live(|all| all.retain(|entry| entry.task_id != ended.task_id));
        mail_written();
        return;
    }
    let _engine = ENGINE.lock().unwrap_or_else(|error| error.into_inner());
    let failed = ended.failure.is_some();
    let result = ended.text.as_deref().and_then(|text| text::cut_result(text, !failed)).filter(|_| !ended.interrupted);
    let summary = turn_summary(&ended.messages);
    // A blocking TeammateIdle hook keeps the teammate working.
    if !failed && !ended.interrupted {
        if let Some(feedback) = idle_hook_feedback(rt, tx, &member, &team) {
            let carried = (!ended.carried.is_empty()).then(|| ended.carried.join("\n\n"));
            let text = match carried {
                Some(carried) => format!("{carried}\n\n{feedback}"),
                None => feedback,
            };
            if glue::resume(rt, tx, &ended.task_id, text) {
                restarted(&ended.task_id);
                return;
            }
        }
    }
    let pending = (!ended.interrupted && !failed).then(|| collect(&member.name, &team)).flatten();
    let carried = (!ended.carried.is_empty()).then(|| ended.carried.join("\n\n"));
    if pending.is_some() || carried.is_some() {
        if result.is_some() || failed {
            write_to_lead(&member, &team, &Idle {
                reason: failed.then_some("failed"),
                summary: summary.as_deref(),
                failure_reason: ended.failure.as_deref(),
                result: result.clone(),
                ..Default::default()
            });
        }
        let delivery = pending.unwrap_or(Delivery { text: String::new(), entries: Vec::new(), shutdown_ids: Vec::new() });
        let (text, delivery) = if delivery.text.is_empty() {
            (carried.clone().unwrap_or_default(), Delivery { text: String::new(), ..delivery })
        } else {
            (delivery.text.clone(), delivery)
        };
        let joined = match (&carried, delivery.text.is_empty()) {
            (Some(carried), false) => format!("{carried}\n\n{text}"),
            (Some(carried), true) => carried.clone(),
            (None, _) => text,
        };
        if glue::resume(rt, tx, &ended.task_id, joined) {
            mailbox::mark_read(&member.name, &team, Some(&delivery.entries));
            live(|all| {
                if let Some(entry) = all.iter_mut().find(|entry| entry.task_id == ended.task_id) {
                    entry.shutdown_ids.extend(delivery.shutdown_ids.iter().cloned());
                }
            });
            restarted(&ended.task_id);
            return;
        }
    }
    let reason = if ended.interrupted { "interrupted" } else if failed { "failed" } else { "available" };
    write_to_lead(&member, &team, &Idle {
        reason: Some(reason),
        summary: summary.as_deref(),
        failure_reason: ended.failure.as_deref(),
        result,
        ..Default::default()
    });
    live(|all| {
        if let Some(entry) = all.iter_mut().find(|entry| entry.task_id == ended.task_id) {
            entry.idle = true;
        }
    });
    // The lead's watcher holds what the teammate wrote this turn until the turn is over.
    mail_written();
}

fn remove_teammate(team: &str, name: &str) -> String {
    let member = super::remove_member(name);
    super::panes::forget_teammate_pane(name);
    if let Some(member) = &member {
        super::store::remove_member(team, &member.agent_id);
    }
    live(|all| all.retain(|entry| entry.name != name));
    let agent_id = member.map(|member| member.agent_id).unwrap_or_else(|| format!("{name}@{team}"));
    let freed = crate::tools::tasks::unassign_owned(team, &agent_id, name);
    let mut message = format!("{name} has shut down.");
    if !freed.is_empty() {
        let list = freed.iter().map(|(id, subject)| format!("#{id} \"{subject}\"")).collect::<Vec<_>>().join(", ");
        message.push_str(&format!(
            " {} task(s) were unassigned: {list}. Use TaskList to check availability and TaskUpdate with owner to reassign them to idle teammates.",
            freed.len()
        ));
    }
    message
}

pub fn lead_poll_now() {
    if super::members().is_empty() {
        return;
    }
    let terminated = std::mem::take(&mut *TERMINATED.lock().unwrap_or_else(|error| error.into_inner()));
    if !terminated.is_empty() {
        let frames: Vec<String> =
            terminated.into_iter().map(|message| json!({ "type": "teammate_terminated", "message": message }).to_string()).collect();
        let rendered: Vec<Rendered<'_>> =
            frames.iter().map(|text| Rendered { from: "system", text, color: None, summary: None }).collect();
        crate::peer::inject_inbound(text::join(&rendered, true), Some("teammate".to_string()));
    }
    lead_tick();
}

fn lead_tick() {
    // The poller and a turn's end may both come here; one reads and marks at a time.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|error| error.into_inner());
    let Some(team) = super::current_team() else { return };
    if super::members().is_empty() {
        return;
    }
    if super::members().iter().any(|member| member.task_id.is_none()) {
        refresh_pane_idle(&team);
    }
    let unread = mailbox::read_unread(super::LEAD, &team);
    if unread.is_empty() {
        return;
    }
    let mut deliver: Vec<Entry> = Vec::new();
    let mut terminated: Vec<String> = Vec::new();
    for entry in &unread {
        if protocol::is_protocol_frame(&entry.text) {
            if let Some(approval) = protocol::parse_shutdown_approved(&entry.text) {
                if approval.from != entry.from {
                    continue;
                }
                let issued = {
                    let mut requested = REQUESTED.lock().unwrap_or_else(|error| error.into_inner());
                    match requested.iter().position(|(id, target)| *id == approval.request_id && *target == entry.from) {
                        Some(at) => {
                            requested.remove(at);
                            true
                        }
                        None => false,
                    }
                };
                if issued {
                    // The approving teammate's own pane, as the lead recorded it, closes.
                    if let (Some(pane_id), Some(kind)) = (approval.pane_id.as_deref(), approval.backend.as_deref().and_then(super::panes::Kind::parse)) {
                        if super::panes::teammate_pane(&approval.from).is_some_and(|pane| pane.pane_id == pane_id && pane.kind == kind) {
                            super::panes::teardown_teammate(&approval.from);
                        }
                    }
                    terminated.push(remove_teammate(&team, &approval.from));
                    let mut visible = entry.clone();
                    if let Some(display) = approval.display {
                        visible.text = display;
                    }
                    deliver.push(visible);
                }
                continue;
            }
            if protocol::parse_shutdown_request(&entry.text).is_some() {
                deliver.push(entry.clone());
                continue;
            }
            if entry.text.contains("\"permission_request\"") {
                if let Ok(request) = serde_json::from_str::<Value>(&entry.text) {
                    if request.get("type").and_then(Value::as_str) == Some("permission_request") {
                        ask_lead(&team, &entry.from, &request);
                    }
                }
                continue;
            }
            if let Some((request_id, plan)) = protocol::parse_plan_request(&entry.text) {
                note_shown_plan(&request_id, &plan);
                if super::member_by_name(&entry.from).is_some_and(|member| member.task_id.is_none()) {
                    deliver.push(entry.clone());
                }
                continue;
            }
            // Sandbox and mode frames are not this build's lead traffic.
            continue;
        }
        deliver.push(entry.clone());
    }
    mailbox::mark_read(super::LEAD, &team, Some(&unread));
    let items: Vec<(String, String, Option<String>, Option<String>)> =
        deliver.iter().map(|entry| (entry.from.clone(), entry.text.clone(), entry.color.clone(), entry.summary.clone())).collect();
    TERMINATED.lock().unwrap_or_else(|error| error.into_inner()).extend(terminated);
    if items.is_empty() {
        return;
    }
    let rendered: Vec<Rendered<'_>> =
        items.iter().map(|(from, text, color, summary)| Rendered { from, text, color: color.as_deref(), summary: summary.as_deref() }).collect();
    crate::peer::inject_inbound(text::join(&rendered, true), Some("teammate".to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::tasks::{Status, Task};

    fn entry(from: &str, text: &str) -> Entry {
        mailbox::parse_entry(&json!({ "from": from, "text": text, "timestamp": "2026-01-01T00:00:00.000Z", "read": false })).unwrap()
    }

    #[test]
    fn a_shutdown_request_from_the_lead_is_delivered_alone_ahead_of_other_mail() {
        let request = protocol::shutdown_request("shutdown-1@w", super::super::LEAD, None).to_string();
        let unread = [entry("analyzer", "first"), entry(super::super::LEAD, "hello"), entry(super::super::LEAD, &request), entry("analyzer", "later")];
        assert_eq!(shutdown_first(&unread), Some((2, "shutdown-1@w".to_string())));
        let spoofed = protocol::shutdown_request("shutdown-2@w", "analyzer", None).to_string();
        assert_eq!(shutdown_first(&[entry("analyzer", &spoofed), entry(super::super::LEAD, &spoofed)]), None, "only the lead's own request counts");
        assert_eq!(shutdown_first(&[entry(super::super::LEAD, "plain")]), None);
    }

    #[test]
    fn mixed_mail_renders_only_lead_verdicts_in_order_and_keeps_wire_keys() {
        let lead = super::super::LEAD;
        let yes = r#"{"type":"plan_approval_response","requestId":"p1","approved":true,"feedback":"go"}"#;
        let no = r#"{"type":"plan_approval_response","requestId":"p2","approved":false,"feedback":"revise"}"#;
        let mut note = entry("peer", "first");
        note.summary = Some("context".into());
        note.color = Some("teal".into());
        let mut verdict = entry(lead, yes);
        verdict.summary = Some("hidden".into());
        verdict.color = Some("olive".into());
        let unread = vec![note, entry("peer", yes), verdict, entry("peer", "next"), entry(lead, no)];
        let keys: Vec<_> = unread.iter().map(Entry::key).collect();
        let delivery = collect_batch("worker", unread, |_| panic!("acknowledged before wake")).unwrap();
        let rejection = protocol::plan_verdict_text(&protocol::parse_plan_response(no).unwrap());
        let expected = [
            text::teammate_message("peer", "first", Some("teal"), Some("context"), false),
            text::teammate_message(lead, "[Plan Approved] go", None, None, false),
            text::teammate_message("peer", "next", None, None, false),
            text::teammate_message(lead, &rejection, None, None, false),
        ];
        assert_eq!(delivery.text, expected.join("\n\n"));
        assert_eq!(delivery.entries.iter().map(Entry::key).collect::<Vec<_>>(), keys);
        assert!(delivery.shutdown_ids.is_empty());
    }

    #[test]
    fn shutdown_delivery_defers_even_dropped_frames_and_later_shutdowns() {
        let lead = super::super::LEAD;
        let first = protocol::shutdown_request("shutdown-1@w", lead, None).to_string();
        let second = protocol::shutdown_request("shutdown-2@w", lead, None).to_string();
        let unread = vec![entry("peer", &first), entry("peer", "wait"), entry(lead, &first), entry(lead, &second)];
        let delivery = collect_batch("worker", unread, |_| panic!("premature acknowledgement")).unwrap();
        assert_eq!(delivery.shutdown_ids, ["shutdown-1@w"]);
        assert_eq!(delivery.entries.len(), 1);
        assert_eq!(delivery.entries[0].from, lead);
        assert_eq!(delivery.entries[0].text, first);
        assert_eq!(delivery.text, text::teammate_message(lead, &text::with_shutdown_instructions(&first, lead), None, None, false));
    }

    #[test]
    fn dropped_only_mail_is_acknowledged_without_waking() {
        let unread = vec![entry("peer", r#"{"type":"permission_request"}"#), entry(super::super::LEAD, r#"{"type":"plan_approval_response"}"#)];
        let keys: Vec<_> = unread.iter().map(Entry::key).collect();
        let mut acknowledged = Vec::new();
        assert!(collect_batch("worker", unread, |batch| acknowledged.extend(batch.iter().map(Entry::key))).is_none());
        assert_eq!(acknowledged, keys);
    }

    fn task(id: &str, status: Status, owner: Option<&str>, blocked_by: &[&str]) -> Task {
        Task {
            id: id.into(),
            subject: format!("task {id}"),
            description: String::new(),
            active_form: None,
            owner: owner.map(str::to_string),
            status,
            blocks: Vec::new(),
            blocked_by: blocked_by.iter().map(|id| id.to_string()).collect(),
            internal: false,
        }
    }

    #[test]
    fn an_idle_teammate_claims_the_first_pending_unowned_unblocked_task() {
        let tasks = [
            task("1", Status::Completed, None, &[]),
            task("2", Status::InProgress, None, &[]),
            task("3", Status::Pending, Some("researcher"), &[]),
            task("4", Status::Pending, None, &["2"]),
            task("5", Status::Pending, Some(""), &["1", "99"]),
            task("6", Status::Pending, None, &[]),
        ];
        assert_eq!(first_open(&tasks).map(|task| task.id.as_str()), Some("5"));
        assert_eq!(first_open(&tasks[..4]), None, "owned, started, and blocked tasks wait");
    }
}
