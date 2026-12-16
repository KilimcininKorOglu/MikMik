use crate::util::ValueExt;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use super::{CallError, CallResult, ServerConfig};
use crate::agent::AgentEvent;
use crate::tools::{Runtime, TaskInfo};

const DEFAULT_WAIT_MS: u64 = 120_000;
const MAX_WAIT_MS: u64 = 2_147_483_647;
const STATUS_LIMIT: usize = 10_000;
const SAVED_PREVIEW_LIMIT: usize = 2_000;
const CUT_MARK: &str = "\u{2026} [truncated]";
const BUDGET_EXHAUSTED: &str = "[The portion truncated above was not saved: the per-result persist budget is exhausted.]";
pub const TASK_TYPE: &str = "mcp_task";

pub fn wait_ms(server: &str, config: Option<&ServerConfig>, non_interactive: bool) -> u64 {
    if server == super::IDE_SERVER || crate::chrome::runs_in_process(server) {
        return 0;
    }
    if config.is_some_and(|config| {
        config.transport_name() == "sdk" && config.extra.get("disableAutoBackground") == Some(&Value::Bool(true))
    }) {
        return 0;
    }
    if crate::tools::background_tasks_disabled() {
        return 0;
    }
    if non_interactive && !crate::env_registry::env_bool("CLAUDE_AUTO_BACKGROUND_TASKS") {
        return 0;
    }
    if let Some(configured) = crate::env_registry::env_int("CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS") {
        return configured.clamp(0, MAX_WAIT_MS as i64) as u64;
    }
    if crate::config::growthbook_feature("tengu_mcp_auto_background").and_then(|value| value.as_bool()).unwrap_or(true) {
        DEFAULT_WAIT_MS
    } else {
        0
    }
}

pub(super) struct Entry {
    pub(super) abort: tokio::task::AbortHandle,
    pub(super) description: String,
    pub(super) started_ms: u64,
    pub(super) run_id: String,
    pub(super) tool_use_id: String,
    pub(super) session_id: String,
    pub(super) output_file: String,
    pub(super) stopped: Arc<AtomicBool>,
    pub(super) events: UnboundedSender<AgentEvent>,
    pub(super) server_task: Option<(super::tasks::Pinned, String)>,
    pub(super) display: Arc<parking_lot::Mutex<DisplayState>>,
    pub(super) lease: Option<Arc<super::task_store::Lease>>,
    pub(super) questions: Option<Arc<super::tasks::Questions>>,
}

type ServerTask = (super::tasks::Pinned, String);

pub(crate) struct DisplayState {
    pub status: String,
    pub message: Option<String>,
    pub poll_ms: Option<u64>,
    pub ended_ms: Option<u64>,
}

impl DisplayState {
    pub(super) fn new(status: &str, poll_ms: Option<u64>) -> Self {
        Self { status: status.into(), message: None, poll_ms, ended_ms: None }
    }
}

pub(crate) struct TaskRow {
    pub id: String,
    pub title: String,
    pub started_ms: u64,
    pub server_id: Option<String>,
    pub display: Arc<parking_lot::Mutex<DisplayState>>,
    pub questions: Option<Arc<super::tasks::Questions>>,
}

pub(crate) fn task_rows(session_id: &str) -> Vec<TaskRow> {
    let mut rows: Vec<_> = REGISTRY.lock().running.iter()
        .filter(|(_, entry)| entry.session_id == session_id)
        .map(|(id, entry)| TaskRow {
            id: id.clone(),
            title: bound_status_message(&entry.description).unwrap_or_default(),
            started_ms: entry.started_ms,
            server_id: entry.server_task.as_ref().map(|(_, id)| super::tasks::shown_id(id)),
            display: entry.display.clone(),
            questions: entry.questions.clone(),
        }).collect();
    rows.sort_unstable_by(|a, b| b.started_ms.cmp(&a.started_ms).then_with(|| a.id.cmp(&b.id)));
    rows
}

pub(crate) fn task_count(session_id: &str) -> usize {
    REGISTRY.lock().running.values().filter(|entry| entry.session_id == session_id).count()
}

struct Ended {
    session_id: String,
    stopped_task: Option<ServerTask>,
}

#[derive(Default)]
struct Registry {
    running: HashMap<String, Entry>,
    ended: HashMap<String, Ended>,
}

impl Registry {
    fn stop_entry(&mut self, session_id: &str, task_id: &str) -> Option<Entry> {
        let entry = self.running.get(task_id).filter(|entry| entry.session_id == session_id)?;
        let stopped_task = entry.server_task.clone();
        let entry = self.running.remove(task_id)?;
        self.ended.insert(task_id.to_string(), Ended { session_id: entry.session_id.clone(), stopped_task });
        Some(entry)
    }
}

static REGISTRY: LazyLock<parking_lot::Mutex<Registry>> = LazyLock::new(Default::default);

pub fn start_time(task_id: &str) -> Option<u64> {
    REGISTRY.lock().running.get(task_id).map(|entry| entry.started_ms)
}

static CALL_PROGRESS: LazyLock<parking_lot::Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

pub(crate) fn call_progress(tool_use_id: &str) -> Option<String> {
    CALL_PROGRESS.lock().get(tool_use_id).cloned()
}

#[derive(Default)]
pub(super) struct CallProgress(Option<String>);

impl CallProgress {
    pub(super) fn input_round(&mut self, params: &Value, method: &str, round: u32) {
        let Some(id) = params.pointer("/_meta/claudecode~1toolUseId").and_then(Value::as_str) else { return };
        CALL_PROGRESS.lock().insert(id.to_string(), format!("Fulfilling input required by '{method}' (round {round})"));
        self.0 = Some(id.to_string());
    }
}

impl Drop for CallProgress {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            CALL_PROGRESS.lock().remove(&id);
        }
    }
}

static LET_GO: LazyLock<parking_lot::Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

pub(super) fn set_let_go(task_id: &str, notice: Option<String>) -> Option<String> {
    let mut map = LET_GO.lock();
    match notice {
        Some(text) => map.insert(task_id.to_string(), text),
        None => map.remove(task_id),
    }
}

pub(crate) fn parked(task_id: &str) -> bool {
    LET_GO.lock().contains_key(task_id)
}

fn label(server: &str, tool: &str) -> String {
    format!("{server}/{tool}")
}

pub(super) fn new_task_id() -> String {
    format!("k{}", &crate::tools::monitor::task_id()[1..])
}

struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl AbortOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

pub async fn call(
    rt: &Arc<Runtime>,
    tx: &UnboundedSender<AgentEvent>,
    full_name: &str,
    input: Value,
    tool_use_id: &str,
) -> Result<CallResult, CallError> {
    let first = call_once(rt, tx, full_name, input.clone(), tool_use_id).await;
    let Some((server, scope)) = super::step_up::take_challenged(tool_use_id) else {
        return first;
    };
    if !rt.interactive || rt.depth > 0 || rt.agent_task_id().is_some() {
        return first;
    }
    let Some(config) = super::server_config(&server).filter(|config| super::step_up::offered(&server, config, &scope)) else {
        return first;
    };
    if super::step_up::reauthenticate(tx, &server, &config, &scope).await != super::step_up::Flow::Reauthenticated {
        return first;
    }
    let tool = super::tool_origin(full_name).map_or_else(|| full_name.to_string(), |(_, tool)| tool);
    crate::skills::debug_log_line(&format!("MCP server \"{server}\": Retrying tool '{tool}' after the consented step-up re-auth"));
    let retried = call_once(rt, tx, full_name, input, tool_use_id).await;
    if let Some((_, again)) = super::step_up::take_challenged(tool_use_id) {
        super::step_up::note_rechallenge(&crate::mcp_oauth::server_key(&server, &config), &scope, &again);
    }
    retried.map(|mut result| {
        result.content = super::step_up::reauthenticated_content(std::mem::take(&mut result.content), &server, &scope);
        result
    })
}

async fn call_once(
    rt: &Arc<Runtime>,
    tx: &UnboundedSender<AgentEvent>,
    full_name: &str,
    input: Value,
    tool_use_id: &str,
) -> Result<CallResult, CallError> {
    let (server, tool) = match super::tool_origin(full_name) {
        Some(origin) => origin,
        None => return super::call_tool(full_name, input, Some(tool_use_id)).await,
    };
    let config = super::server_config(&server);
    let wait = wait_ms(&server, config.as_ref(), !rt.interactive);
    // Whether the call declares the tasks extension: a server that answers with a task
    // handle then has the call moved to a background task (or polled where it stands).
    let tasks = rt.agent_task_id().is_none() && super::tasks::declares_tasks(rt, wait);
    if wait == 0 || rt.agent_task_id().is_some() {
        if tasks {
            return super::tasks::call(rt, tx, &server, &tool, full_name, input, tool_use_id, wait).await;
        }
        return super::call_tool(full_name, input, Some(tool_use_id)).await;
    }
    let started = std::time::Instant::now();
    let (name, id) = (full_name.to_string(), tool_use_id.to_string());
    let mut running = {
        let (rt, tx, server, tool) = (rt.clone(), tx.clone(), server.clone(), tool.clone());
        tokio::spawn(async move {
            if tasks {
                super::tasks::call(&rt, &tx, &server, &tool, &name, input, &id, wait).await
            } else {
                super::call_tool(&name, input, Some(&id)).await
            }
        })
    };
    let mut guard = AbortOnDrop(Some(running.abort_handle()));
    loop {
        tokio::select! {
            joined = &mut running => {
                guard.disarm();
                return joined.unwrap_or_else(|error| Err(CallError::Failed(error.to_string())));
            }
            _ = tokio::time::sleep(Duration::from_millis(wait)) => {
                // A question waiting on the person keeps the call in the foreground.
                if crate::elicitation::pending_count() > 0 {
                    continue;
                }
                break;
            }
        }
    }
    guard.disarm();
    let task_id = new_task_id();
    let description = label(&server, &tool);
    let started_ms = crate::transcript::now_millis() as u64;
    let run_id = crate::tools::monitor::run_id();
    let output_file = resolved(&rt.tasks_dir()).join(format!("{task_id}.output")).display().to_string();
    let stopped = Arc::new(AtomicBool::new(false));
    announce(rt, tx, &task_id, Entry {
        abort: running.abort_handle(),
        description: description.clone(),
        started_ms,
        run_id: run_id.clone(),
        tool_use_id: tool_use_id.to_string(),
        session_id: rt.current_conversation_id().unwrap_or_else(|_| rt.owner_session_id.clone()),
        output_file: output_file.clone(),
        stopped: stopped.clone(),
        events: tx.clone(),
        server_task: None,
        display: Arc::new(parking_lot::Mutex::new(DisplayState::new("working", None))),
        lease: None,
        questions: None,
    }, tool_use_id, &description, &run_id);
    let watcher_rt = rt.clone();
    let watcher_id = task_id.clone();
    let watcher_tool = full_name.to_string();
    tokio::spawn(async move {
        let outcome = running.await;
        if stopped.load(Ordering::SeqCst) {
            return;
        }
        let Some(entry) = take_running(&watcher_id) else {
            return;
        };
        let (status, text) = match outcome {
            Ok(Ok(result)) if !result.is_error => ("completed", notification_result(&watcher_rt, &watcher_tool, &result.content)),
            Ok(Ok(result)) => ("failed", failure_text(&result_text(&result.content))),
            Ok(Err(CallError::Failed(message))) => ("failed", failure_text(&message)),
            Ok(Err(CallError::UnknownTool)) => ("failed", failure_text("No such tool available")),
            Err(error) => ("failed", failure_text(&error.to_string())),
        };
        let summary = format!("MCP task {watcher_id} ({}) {status}.", entry.description);
        let notification = notification_text(&watcher_id, status, &summary, &text);
        watcher_rt.push_mcp_notification(&entry.session_id, notification, &entry.run_id, None);
        close_task(&watcher_rt, &watcher_id, &entry, status, status, None, true, None);
    });
    let seconds = started.elapsed().as_secs_f64().round() as u64;
    let text = format!(
        "MCP tool \"{}\" is still running after {seconds}s. It was moved to the background as task {task_id} and keeps running; you'll receive a notification with the result when it completes. You can keep working in the meantime. To stop it, use TaskStop with task_id \"{task_id}\". Note: it does not survive exiting this session.",
        label(&server, &tool),
    );
    Ok(CallResult { content: json!([{ "type": "text", "text": text }]), is_error: false, meta: None })
}

pub(super) fn resolved(path: &std::path::Path) -> std::path::PathBuf {
    let mut rest = Vec::new();
    let mut base = path;
    loop {
        if let Ok(real) = crate::platform::canonicalize(base) {
            return rest.iter().rev().fold(real, |path, part| path.join(part));
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                base = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

pub(super) fn notification_text(task_id: &str, status: &str, summary: &str, result: &str) -> String {
    let escape = crate::agent::escape_agent_message;
    format!(
        "<task-notification>\n<task-id>{}</task-id>\n<status>{status}</status>\n<summary>{}</summary>\n<result>\n{}\n</result>\n</task-notification>",
        escape(task_id),
        escape(summary),
        escape(result),
    )
}

fn failure_text(message: &str) -> String {
    format!("Task failed: {}", bound_status_message(message).unwrap_or_else(|| "no detail".to_string()))
}

pub fn bound_status_message(message: &str) -> Option<String> {
    let spaced: String = message.chars().map(|c| if c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}') { ' ' } else { c }).collect();
    let mut collapsed = String::with_capacity(spaced.len());
    let mut last_space = false;
    for c in spaced.chars() {
        if c == ' ' {
            if !last_space {
                collapsed.push(' ');
            }
            last_space = true;
        } else {
            collapsed.push(c);
            last_space = false;
        }
    }
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() > STATUS_LIMIT {
        let cut: String = trimmed.chars().take(STATUS_LIMIT).collect();
        return Some(format!("{cut}\u{2026} [truncated]"));
    }
    Some(trimmed.to_string())
}

pub(super) fn result_text(content: &Value) -> String {
    let Some(blocks) = content.as_array() else {
        return content.as_str().map(str::to_string).unwrap_or_else(|| content.to_string());
    };
    blocks
        .iter()
        .map(|block| match block.str_at("type") {
            Some("text") => block.str_at("text").unwrap_or_default().to_string(),
            Some("resource_link") => {
                let name = block.str_at("name").unwrap_or_default();
                let uri = block.str_at("uri").unwrap_or_default();
                match block.str_at("description") {
                    Some(description) if !description.is_empty() => format!("[Resource link: {name}] {uri} ({description})"),
                    _ => format!("[Resource link: {name}] {uri}"),
                }
            }
            Some(kind) => match block.pointer("/resource/text").and_then(Value::as_str) {
                Some(text) => match block.pointer("/resource/uri").and_then(Value::as_str) {
                    Some(uri) => format!("[Resource at {uri}] {text}"),
                    None => text.to_string(),
                },
                None => format!("[{kind}]"),
            },
            None => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The result text a background MCP tool's task notification carries. Text
/// past the tool's result size limit is cut, and the whole text is saved to a
/// file that a note after the cut names.
pub(super) fn notification_result(rt: &Runtime, full_name: &str, content: &Value) -> String {
    let text = result_text(content);
    let limit = notification_limit(full_name);
    let chars = crate::tools::persist::len16(&text);
    if chars <= limit && escaped_len(&text) <= limit {
        return text;
    }
    if chars > crate::tools::mcp_resources::PERSIST_LIMIT {
        let preview = cut_escaped(&text, limit.saturating_sub(2 + escaped_len(BUDGET_EXHAUSTED)));
        return format!("{preview}\n\n{BUDGET_EXHAUSTED}");
    }
    let Ok(path) = super::result::save_file(rt, "mcp-task-result", "txt", text.as_bytes()) else {
        return cut_escaped(&text, limit);
    };
    // The saved-file notice follows the preview and does not consume its budget.
    let preview = cut_escaped(&text, limit.min(SAVED_PREVIEW_LIMIT));
    format!("{preview}\n\n[The complete {chars}-character output was saved to {path}; read or search it for the portion truncated above.]")
}

/// 50,000 characters unless the tool's `anthropic/maxResultSizeChars` names
/// another limit, and never more than the MCP output token limit allows.
fn notification_limit(full_name: &str) -> usize {
    let token_cap = super::result::max_tokens().saturating_mul(4);
    crate::tools::persist::threshold(full_name).map_or(token_cap, |limit| limit.min(token_cap))
}

/// The length in UTF-16 units of `text` once `&`, `<` and `>` are escaped.
fn escaped_len(text: &str) -> usize {
    text.chars().map(escaped_units).sum()
}

fn escaped_units(c: char) -> usize {
    match c {
        '&' => 5,
        '<' | '>' => 4,
        _ => c.len_utf16(),
    }
}

/// The longest start of `text` that, escaped and followed by the cut mark,
/// fits in `limit` units, with the cut mark; a marker the cut dropped leads it.
fn cut_escaped(text: &str, limit: usize) -> String {
    let markers: Vec<&str> = super::result::MARKERS.into_iter().filter(|marker| text.contains(marker)).collect();
    let first = escaped_prefix(text, limit);
    if markers.iter().all(|marker| first.contains(marker)) {
        return first;
    }
    let lead: usize = markers.iter().map(|marker| escaped_len(marker) + 1).sum();
    let cut = escaped_prefix(text, limit.saturating_sub(lead));
    let mut out: String = markers.iter().filter(|marker| !cut.contains(*marker)).map(|marker| format!("{marker} ")).collect();
    out.push_str(&cut);
    out
}

fn escaped_prefix(text: &str, limit: usize) -> String {
    let room = limit.saturating_sub(CUT_MARK.encode_utf16().count());
    let mut used = 0;
    let end = text
        .char_indices()
        .find(|(_, c)| {
            used += escaped_units(*c);
            used > room
        })
        .map_or(text.len(), |(at, _)| at);
    format!("{}{CUT_MARK}", &text[..end])
}

/// `mcp_task_end` on the task notification of an MCP server's own task that
/// ended without being stopped here: the task's label and, when the ending
/// gave one, the reason that the notification's summary carries.
pub(super) fn task_end(description: &str, reason: Option<&str>) -> Value {
    let mut end = json!({ "description": description });
    if let Some(reason) = reason {
        end["reason"] = json!(reason);
    }
    end
}

#[allow(clippy::too_many_arguments)]
pub(super) fn close_task(
    rt: &Runtime,
    task_id: &str,
    entry: &Entry,
    patch_status: &str,
    status: &str,
    summary: Option<&str>,
    timed: bool,
    server_end: Option<Value>,
) {
    let ended = crate::transcript::now_millis() as u64;
    if let Some(questions) = &entry.questions {
        questions.clear();
    }
    {
        let mut display = entry.display.lock();
        display.status = status.into();
        display.message = summary.and_then(bound_status_message);
        display.ended_ms = Some(ended);
    }
    let send = |frame: Value| {
        let _ = entry.events.send(AgentEvent::RawSystem(frame));
    };
    send(json!({
        "type": "system",
        "subtype": "task_updated",
        "task_id": task_id,
        "patch": { "status": if patch_status == "stopped" { "killed" } else { patch_status }, "end_time": ended },
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": entry.session_id,
    }));
    let mut notification = json!({
        "type": "system",
        "subtype": "task_notification",
        "task_id": task_id,
        "tool_use_id": entry.tool_use_id,
        "status": status,
        "output_file": entry.output_file,
        "summary": summary.unwrap_or(&entry.description),
    });
    if let Some(end) = server_end {
        notification["mcp_task_end"] = end;
    }
    if timed {
        notification["mcp_task"] = json!({ "start_time": entry.started_ms, "end_time": ended });
    }
    notification["uuid"] = json!(uuid::Uuid::new_v4().to_string());
    notification["session_id"] = json!(entry.session_id);
    send(notification);
    let running = rt.task_finished(task_id);
    let _ = entry.events.send(AgentEvent::BackgroundTasksChanged { tasks: running.iter().map(TaskInfo::json).collect() });
}

pub struct Stopped {
    pub label: String,
}

pub fn stop(rt: &Runtime, task_id: &str) -> Option<Stopped> {
    let session_id = rt.current_conversation_id().ok()?;
    let entry = REGISTRY.lock().stop_entry(&session_id, task_id)?;
    entry.stopped.store(true, Ordering::SeqCst);
    if let Some(text) = set_let_go(task_id, None) {
        rt.withdraw_notification(&text);
    }
    entry.abort.abort();
    persist_end(task_id, &entry, None);
    super::tasks::stop_cancel(&entry);
    close_task(rt, task_id, &entry, "stopped", "stopped", None, true, None);
    Some(Stopped { label: entry.description })
}

pub(super) fn announce(rt: &Runtime, tx: &UnboundedSender<AgentEvent>, task_id: &str, entry: Entry, tool_use_id: &str, description: &str, run_id: &str) {
    let session_id = entry.session_id.clone();
    REGISTRY.lock().running.insert(task_id.to_string(), entry);
    let tasks = rt.task_started(TaskInfo {
        task_id: task_id.to_string(),
        run_id: run_id.to_string(),
        description: description.to_string(),
        task_type: TASK_TYPE.into(),
        subagent_type: None,
    });
    let _ = tx.send(AgentEvent::BackgroundTasksChanged { tasks: tasks.iter().map(TaskInfo::json).collect() });
    let _ = tx.send(AgentEvent::RawSystem(json!({
        "type": "system",
        "subtype": "task_started",
        "task_id": task_id,
        "tool_use_id": tool_use_id,
        "description": description,
        "task_type": TASK_TYPE,
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": session_id,
    })));
}

pub(super) enum CheckTarget {
    Server(ServerTask),
    PlainCall,
    Ended,
    Unknown,
}

pub(super) fn check_target(session_id: &str, task_id: &str) -> CheckTarget {
    let registry = REGISTRY.lock();
    if let Some(entry) = registry.running.get(task_id).filter(|entry| entry.session_id == session_id) {
        return entry.server_task.clone().map_or(CheckTarget::PlainCall, CheckTarget::Server);
    }
    registry.ended.get(task_id).filter(|entry| entry.session_id == session_id)
        .map_or(CheckTarget::Unknown, |entry| entry.stopped_task.clone().map_or(CheckTarget::Ended, CheckTarget::Server))
}

pub(super) fn follows(session_id: &str, task_id: &str) -> bool {
    REGISTRY.lock().running.get(task_id).is_some_and(|entry| entry.session_id == session_id && entry.server_task.is_some())
}

pub(super) fn settled(session_id: &str, task_id: &str) -> bool {
    REGISTRY.lock().ended.get(task_id).is_some_and(|entry| entry.session_id == session_id && entry.stopped_task.is_none())
}

pub(super) fn take_running(task_id: &str) -> Option<Entry> {
    let mut registry = REGISTRY.lock();
    let entry = registry.running.remove(task_id)?;
    registry.ended.insert(task_id.to_string(), Ended { session_id: entry.session_id.clone(), stopped_task: None });
    Some(entry)
}

pub(super) fn registered(task_id: &str) -> bool {
    let registry = REGISTRY.lock();
    registry.running.contains_key(task_id) || registry.ended.contains_key(task_id)
}

pub(super) fn remember_ending(task_id: &str, session_id: &str, stopped_task: Option<ServerTask>) {
    REGISTRY.lock().ended.insert(task_id.to_string(), Ended { session_id: session_id.to_string(), stopped_task });
}

pub(super) fn restore_stopped(ending: super::task_store::Outcome) {
    let stopped_task = ending.stopped
        .filter(|record| record.matches(&ending.registry_id, &ending.session_id) && record.run_id == ending.run_id)
        .map(|record| (super::tasks::Pinned { server: record.server_name, identity: record.transport_fingerprint }, record.mcp_task_id));
    remember_ending(&ending.registry_id, &ending.session_id, stopped_task);
}

pub(super) fn persist_end(task_id: &str, entry: &Entry, notification: Option<&str>) {
    let Some(lease) = &entry.lease else { return };
    let stopped = if notification.is_none() {
        match lease.metadata() {
            Ok(record) => record,
            Err(error) => {
                crate::skills::debug_log_at("WARN", &format!("Could not retain stopped MCP task handle: {error}"));
                None
            }
        }
    } else {
        None
    };
    let outcome = super::task_store::Outcome {
        registry_id: task_id.to_string(),
        session_id: entry.session_id.clone(),
        run_id: entry.run_id.clone(),
        ended_at: crate::transcript::now_millis() as u64,
        notification: notification.map(str::to_owned),
        stopped,
    };
    if let Err(error) = lease.finish(&outcome) {
        crate::skills::debug_log_at("WARN", &format!("Could not save MCP task outcome: {error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_message_is_one_trimmed_line_cut_at_ten_thousand_characters() {
        assert_eq!(bound_status_message("a \n\n b\t c"), Some("a b c".to_string()));
        assert_eq!(bound_status_message("  \n "), None);
        let long = "x".repeat(STATUS_LIMIT + 5);
        let bounded = bound_status_message(&long).unwrap();
        assert!(bounded.ends_with("\u{2026} [truncated]"));
        assert_eq!(bounded.chars().count(), STATUS_LIMIT + "\u{2026} [truncated]".chars().count());
    }

    #[test]
    fn a_server_task_end_names_the_task_and_any_reason() {
        assert_eq!(task_end("claude.ai Fixture/job", None), json!({ "description": "claude.ai Fixture/job" }));
        assert_eq!(
            task_end("claude.ai Fixture/job", Some("the backend is down")),
            json!({ "description": "claude.ai Fixture/job", "reason": "the backend is down" })
        );
    }

    #[test]
    fn a_failure_names_its_detail() {
        assert_eq!(failure_text("the job blew up"), "Task failed: the job blew up");
        assert_eq!(failure_text(""), "Task failed: no detail");
    }

    struct PrivateDir(std::path::PathBuf);

    impl PrivateDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("mcp-bg-result-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for PrivateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tool_name() -> String {
        format!("mcp__bg_{}__report", uuid::Uuid::new_v4().simple())
    }

    fn text_content(text: &str) -> Value {
        json!([{ "type": "text", "text": text }])
    }

    #[test]
    fn a_background_result_within_fifty_thousand_characters_is_carried_whole() {
        let dir = PrivateDir::new();
        let rt = Runtime::for_test(&dir.0);
        let text = "r".repeat(50_000);
        assert_eq!(notification_result(&rt, &tool_name(), &text_content(&text)), text);
        assert!(!crate::tools::persist::results_dir(&rt, &rt.owner_session_id).exists());
    }

    fn assert_saved<'a>(notification: &'a str, text: &str) -> &'a str {
        let (_, rest) = notification.rsplit_once("saved to ").unwrap();
        let (path, _) = rest.split_once("; read or search").unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
        path
    }

    #[test]
    fn a_longer_background_result_is_cut_and_saved_whole_to_a_file() {
        let dir = PrivateDir::new();
        let rt = Runtime::for_test(&dir.0);
        let text: String = (0..60_000).map(|index| if index % 100 == 0 { '\n' } else { 'a' }).collect();
        let carried = notification_result(&rt, &tool_name(), &text_content(&text));
        let path = assert_saved(&carried, &text);
        let file = std::path::Path::new(path).file_name().unwrap().to_str().unwrap();
        assert!(file.starts_with("mcp-task-result-") && file.ends_with(".txt"), "{file}");
        let note = format!("\n\n[The complete 60000-character output was saved to {path}; read or search it for the portion truncated above.]");
        assert_eq!(carried, format!("{}{CUT_MARK}{note}", &text[..1_987]));
    }

    #[test]
    fn the_cut_counts_the_escaping_the_notification_applies() {
        let dir = PrivateDir::new();
        let rt = Runtime::for_test(&dir.0);
        let text = "<&>".repeat(5_000);
        let carried = notification_result(&rt, &tool_name(), &text_content(&text));
        assert_saved(&carried, &text);
        assert!(carried.contains("[The complete 15000-character output was saved to "));
        let body = notification_text("k1", "completed", "s", &carried);
        let shown = body.split("<result>\n").nth(1).and_then(|rest| rest.split("\n</result>").next()).unwrap();
        let (preview, _) = shown.split_once("\n\n").unwrap();
        assert_eq!(preview, format!("{}&lt;&amp;{CUT_MARK}", "&lt;&amp;&gt;".repeat(152)));
    }

    #[test]
    fn a_saved_preview_does_not_split_a_utf16_pair() {
        let dir = PrivateDir::new();
        let rt = Runtime::for_test(&dir.0);
        let text = "𐐀".repeat(25_001);
        let carried = notification_result(&rt, &tool_name(), &text_content(&text));
        let (preview, note) = carried.split_once("\n\n").unwrap();
        assert_eq!(preview, format!("{}{CUT_MARK}", "𐐀".repeat(993)));
        assert!(note.starts_with("[The complete 50002-character output was saved to "));
        assert_saved(note, &text);
    }

    #[test]
    fn a_tool_s_max_result_size_chars_raises_the_limit() {
        let dir = PrivateDir::new();
        let rt = Runtime::for_test(&dir.0);
        let name = tool_name();
        super::super::RESULT_CAPS.lock().insert(name.clone(), 80_000);
        let text = "w".repeat(80_001);
        let carried = notification_result(&rt, &name, &text_content(&text[..80_000]));
        let saved = notification_result(&rt, &name, &text_content(&text));
        super::super::RESULT_CAPS.lock().remove(&name);
        assert_eq!(carried, &text[..80_000]);
        let (preview, note) = saved.split_once("\n\n").unwrap();
        assert_eq!(preview, format!("{}{CUT_MARK}", &text[..1_987]));
        assert!(note.starts_with("[The complete 80001-character output was saved to "));
        assert_saved(note, &text);
    }

    #[test]
    fn a_notification_carries_the_task_status_and_result() {
        assert_eq!(
            notification_text("k12345678", "completed", "MCP task k12345678 (fx/nap) completed.", "woke"),
            "<task-notification>\n<task-id>k12345678</task-id>\n<status>completed</status>\n<summary>MCP task k12345678 (fx/nap) completed.</summary>\n<result>\nwoke\n</result>\n</task-notification>"
        );
    }

    #[tokio::test]
    async fn checking_a_stopped_task_after_restart_queries_only_its_original_server_and_does_not_follow() {
        use super::super::task_store::{Metadata, Store};
        use crate::platform::DirBuilderExt;

        struct Private(std::path::PathBuf);
        impl Drop for Private {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }
        let owner = uuid::Uuid::new_v4().to_string();
        let root = Private(std::env::temp_dir().join(format!("mcp-task-check-{owner}")));
        std::fs::DirBuilder::new().mode(0o700).create(&root.0).unwrap();
        let transcript = root.0.join(format!("{owner}.jsonl"));
        let server = format!("stop_check_{}", uuid::Uuid::new_v4().simple());
        let config = ServerConfig { kind: Some("http".into()), url: Some("http://127.0.0.1:1".into()), ..ServerConfig::default() };
        let pinned = super::super::tasks::Pinned { server: server.clone(), identity: super::super::connector_identity(&config) };
        super::super::CONFIGURED_SERVERS.lock().insert(server.clone(), config.clone());
        let (mut requests, replies) = super::super::connect_task_peer(&server, &config, true).await;
        let id = new_task_id();
        let store = Store::open(&transcript, true).unwrap().unwrap();
        let lease = store.claim(&id).unwrap().unwrap();
        lease.pending(&Metadata {
            task_id: id.clone(), session_id: owner.clone(), run_id: "run".into(),
            server_name: server.clone(), tool_name: "job".into(), mcp_task_id: "remote-task".into(),
            tool_use_id: "call".into(), transport_fingerprint: pinned.identity.clone(),
            spawned_at: 0, poll_interval_ms: None, ttl_expires_at: None, protocol: "sep2663".into(),
        }).unwrap();
        let abort = tokio::spawn(async {}).abort_handle();
        REGISTRY.lock().running.insert(id.clone(), Entry {
            abort, description: format!("{server}/job"), started_ms: 0, run_id: "run".into(),
            tool_use_id: "call".into(), session_id: owner.clone(), output_file: String::new(),
            stopped: Arc::new(AtomicBool::new(false)), events: tokio::sync::mpsc::unbounded_channel().0,
            server_task: Some((pinned, "remote-task".into())),
            display: Arc::new(parking_lot::Mutex::new(DisplayState::new("working", None))),
            lease: Some(Arc::new(lease)),
            questions: None,
        });
        assert!(REGISTRY.lock().stop_entry("other", &id).is_none());
        let stopped = REGISTRY.lock().stop_entry(&owner, &id).unwrap();
        stopped.abort.abort();
        persist_end(&id, &stopped, None);
        drop(stopped);
        REGISTRY.lock().ended.remove(&id);
        let lease = Store::open(&transcript, false).unwrap().unwrap().claim_settled(&id);
        let ending = lease.outcome().unwrap().unwrap();
        assert!(ending.notification.is_none());
        assert!(lease.metadata().unwrap().is_none());
        restore_stopped(ending);
        assert_eq!(task_count(&owner), 0);
        assert!(requests.try_recv().is_err());
        let (other, follows) = super::super::tasks::ask("other", &id).await;
        assert!(matches!(other, super::super::tasks::Asked::UnknownId) && !follows);
        let query = async {
            let first = super::super::tasks::ask(&owner, &id).await;
            let second = super::super::tasks::ask(&owner, &id).await;
            [first, second]
        };
        let peer = async {
            for status in ["working", "completed"] {
                let request = requests.recv().await.unwrap();
                assert_eq!(request["method"], "tasks/get");
                assert_eq!(request["params"]["taskId"], "remote-task");
                replies.send(json!({"jsonrpc":"2.0","id":request["id"],"result":{"taskId":"remote-task","status":status}})).unwrap();
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(query, peer) }).await;
        let mut replacement = config;
        replacement.extra.insert("id".into(), json!("other-backend"));
        super::super::CONFIGURED_SERVERS.lock().insert(server.clone(), replacement);
        let refusal = super::super::tasks::ask(&owner, &id).await;
        super::super::clients().lock().await.remove(&server);
        super::super::CONFIGURED_SERVERS.lock().remove(&server);
        REGISTRY.lock().ended.remove(&id);
        let (answers, ()) = result.unwrap();
        for ((answer, follows), expected) in answers.into_iter().zip(["working", "completed"]) {
            assert!(matches!(answer, super::super::tasks::Asked::Answered { status, .. } if status == expected));
            assert!(!follows);
        }
        assert!(matches!(refusal, (super::super::tasks::Asked::Refused, false)));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn a_parked_task_and_an_input_round_are_seen_until_they_end() {
        assert!(!parked("k-parked-test"));
        assert_eq!(set_let_go("k-parked-test", Some("notice".into())), None);
        assert!(parked("k-parked-test"));
        assert_eq!(set_let_go("k-parked-test", None).as_deref(), Some("notice"));
        assert!(!parked("k-parked-test"));
        let params = json!({"name":"asks","_meta":{"claudecode/toolUseId":"toolu_round","progressToken":3}});
        {
            let mut progress = CallProgress::default();
            progress.input_round(&params, "tools/call", 1);
            assert_eq!(call_progress("toolu_round").as_deref(), Some("Fulfilling input required by 'tools/call' (round 1)"));
        }
        assert_eq!(call_progress("toolu_round"), None);
    }
}
