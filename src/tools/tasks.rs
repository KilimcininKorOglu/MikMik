use crate::util::string_enum;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc::UnboundedSender;

use super::{Runtime, ToolOutput};
use crate::agent::AgentEvent;
use crate::hooks::HookEvent;

pub(crate) mod coerce;
mod restore;
pub(crate) use restore::restore_runner_list;

static GENERATION: AtomicU64 = AtomicU64::new(0);
static EXPAND_REQUESTS: AtomicU64 = AtomicU64::new(0);

pub fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

pub fn expand_requests() -> u64 {
    EXPAND_REQUESTS.load(Ordering::SeqCst)
}

fn updated() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
}

fn request_expand(rt: &Runtime) {
    if rt.depth == 0 {
        EXPAND_REQUESTS.fetch_add(1, Ordering::SeqCst);
    }
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Status {
        Pending = "pending",
        InProgress = "in_progress",
        Completed = "completed",
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    pub id: String,
    pub subject: String,
    pub description: String,
    pub active_form: Option<String>,
    pub owner: Option<String>,
    pub status: Status,
    pub blocks: Vec<String>,
    pub blocked_by: Vec<String>,
    pub internal: bool,
}

fn env_flag(name: &str) -> Option<bool> {
    let value = crate::runtime_env::var(name).ok()?;
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub fn tasks_enabled() -> bool {
    crate::env_registry::env_tri("CLAUDE_CODE_ENABLE_TASKS") != Some(false)
}

const TODO_TOOL_MODELS: [&str; 15] = [
    "claude-3-opus",
    "claude-3-sonnet",
    "claude-3-haiku",
    "claude-3-5-sonnet",
    "claude-3-5-haiku",
    "claude-3-7-sonnet",
    "claude-opus-4-0",
    "claude-opus-4-1",
    "claude-opus-4-5",
    "claude-opus-4-6",
    "claude-opus-4-7",
    "claude-sonnet-4-0",
    "claude-sonnet-4-5",
    "claude-sonnet-4-6",
    "claude-haiku-4-5",
];

static OPT_IN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_opt_in(tools: &[String], allowed: &[String]) {
    const NAMED: [&str; 5] = ["TodoWrite", "TaskCreate", "TaskGet", "TaskUpdate", "TaskList"];
    let names = |list: &[String]| -> Vec<String> {
        list.iter()
            .flat_map(|arg| arg.split([',', ' ']).map(str::to_string).collect::<Vec<_>>())
            .map(|rule| rule.split('(').next().unwrap_or_default().trim().to_string())
            .filter(|name| !name.is_empty())
            .collect()
    };
    let named = names(tools).into_iter().chain(names(allowed)).any(|name| NAMED.contains(&name.as_str()));
    OPT_IN.store(named, Ordering::Relaxed);
}

fn todo_tools_enabled(model: &str) -> bool {
    if crate::bg_rv::background_session() || OPT_IN.load(Ordering::Relaxed) {
        return true;
    }
    let canonical = crate::model::canonical(model);
    canonical.is_empty()
        || canonical.contains("application-inference-profile")
        || model.contains("application-inference-profile")
        || TODO_TOOL_MODELS.contains(&canonical.as_str())
        || crate::env_registry::env_bool("CLAUDE_CODE_ENABLE_TODO_TOOLS")
}

pub fn enabled(model: &str) -> bool {
    tasks_enabled() && todo_tools_enabled(model)
}

pub fn todo_write_enabled(model: &str) -> bool {
    !tasks_enabled() && todo_tools_enabled(model)
}

pub fn list_id(rt: &Runtime) -> String {
    if let Ok(id) = crate::runtime_env::var("CLAUDE_CODE_TASK_LIST_ID") {
        let id = id.trim();
        if !id.is_empty() {
            return id.to_string();
        }
    }
    if let Some(team) = crate::teams::task_list_id() {
        return team;
    }
    rt.api.session_id().unwrap_or_else(|| rt.owner_session_id.clone())
}

fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' })
        .collect()
}

fn list_dir(list: &str) -> PathBuf {
    crate::config::config_dir().join("tasks").join(sanitize(list))
}

fn task_path(list: &str, id: &str) -> PathBuf {
    list_dir(list).join(format!("{}.json", sanitize(id)))
}

fn mark_path(list: &str) -> PathBuf {
    list_dir(list).join(".highwatermark")
}

fn strings(value: Option<&Value>) -> Option<Vec<String>> {
    value?.as_array()?.iter().map(|item| item.as_str().map(str::to_string)).collect()
}

fn parse(text: &str) -> Option<Map<String, Value>> {
    let Value::Object(raw) = serde_json::from_str::<Value>(text).ok()? else {
        return None;
    };
    let mut out = Map::new();
    for key in ["id", "subject", "description"] {
        out.insert(key.into(), Value::String(raw.get(key)?.as_str()?.to_string()));
    }
    for key in ["activeForm", "owner"] {
        match raw.get(key) {
            None => {}
            Some(Value::String(text)) => {
                out.insert(key.into(), Value::String(text.clone()));
            }
            Some(_) => return None,
        }
    }
    let status = raw.get("status")?.as_str()?;
    Status::parse(status)?;
    out.insert("status".into(), Value::String(status.to_string()));
    for key in ["blocks", "blockedBy"] {
        out.insert(key.into(), json!(strings(raw.get(key))?));
    }
    match raw.get("metadata") {
        None => {}
        Some(Value::Object(metadata)) => {
            out.insert("metadata".into(), Value::Object(metadata.clone()));
        }
        Some(_) => return None,
    }
    Some(out)
}

fn view(map: &Map<String, Value>) -> Task {
    let text = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_string);
    Task {
        id: text("id").unwrap_or_default(),
        subject: text("subject").unwrap_or_default(),
        description: text("description").unwrap_or_default(),
        active_form: text("activeForm"),
        owner: text("owner"),
        status: text("status").as_deref().and_then(Status::parse).unwrap_or(Status::Pending),
        blocks: strings(map.get("blocks")).unwrap_or_default(),
        blocked_by: strings(map.get("blockedBy")).unwrap_or_default(),
        internal: map
            .get("metadata")
            .and_then(|metadata| metadata.get("_internal"))
            .is_some_and(js_truthy),
    }
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn pretty(map: &Map<String, Value>) -> String {
    serde_json::to_string_pretty(map).unwrap_or_default()
}

fn read(list: &str, id: &str) -> Option<Map<String, Value>> {
    parse(&std::fs::read_to_string(task_path(list, id)).ok()?)
}

fn leading_int(text: &str) -> Option<u64> {
    let digits: String = text.trim_start().chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn json_names(list: &str) -> Vec<String> {
    std::fs::read_dir(list_dir(list))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .filter(|name| name.ends_with(".json"))
                .collect()
        })
        .unwrap_or_default()
}

fn highest_file_id(list: &str) -> u64 {
    json_names(list)
        .iter()
        .filter_map(|name| leading_int(&name.replacen(".json", "", 1)))
        .max()
        .unwrap_or(0)
}

fn mark(list: &str) -> u64 {
    std::fs::read_to_string(mark_path(list))
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn raise_mark(list: &str, id: u64) -> std::io::Result<()> {
    if id > mark(list) {
        std::fs::write(mark_path(list), id.to_string())?;
    }
    Ok(())
}

struct Lock(PathBuf);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn lock(file: &Path) -> std::io::Result<Lock> {
    const STALE: Duration = Duration::from_secs(10);
    const RETRIES: u32 = 30;
    let target = crate::platform::canonicalize(file)?;
    let mut dir = target.into_os_string();
    dir.push(".lock");
    let dir = PathBuf::from(dir);
    let mut delay = Duration::from_millis(5);
    for attempt in 0..=RETRIES {
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(Lock(dir)),
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
            Err(error) => {
                let stale = std::fs::metadata(&dir)
                    .and_then(|meta| meta.modified())
                    .is_ok_and(|at| SystemTime::now().duration_since(at).unwrap_or_default() > STALE);
                if stale {
                    let _ = std::fs::remove_dir(&dir);
                    continue;
                }
                if attempt == RETRIES {
                    return Err(std::io::Error::new(error.kind(), "Lock file is already being held"));
                }
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(100));
            }
        }
    }
    Err(std::io::Error::other("Lock file is already being held"))
}

fn lock_dir(dir: &Path) -> std::io::Result<Lock> {
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(".lock");
    let _ = std::fs::OpenOptions::new().write(true).create_new(true).open(&file);
    lock(&file)
}

fn lock_list(list: &str) -> std::io::Result<Lock> {
    lock_dir(&list_dir(list))
}

pub fn read_all(list: &str) -> Vec<Task> {
    let mut tasks: Vec<Task> = json_names(list)
        .iter()
        .filter_map(|name| read(list, &name.replacen(".json", "", 1)))
        .map(|map| view(&map))
        .collect();
    sort_by_id(&mut tasks);
    tasks
}

/// `M$` (2.1.337 @334787748; 2.1.346 is AOT, `[Tasks] deleteTask` @83070404):
/// `.sort((l,m)=>Number(l.id)-Number(m.id))`,
/// in the engine's order when an id is not a number.
fn sort_by_id(tasks: &mut Vec<Task>) {
    let ids: Vec<f64> = tasks.iter().map(|task| crate::util::js_string_to_number(&task.id)).collect();
    crate::util::js_sort::sort(tasks, |left, right| ids[left] - ids[right] < 0.0);
}

fn create(list: &str, fields: Map<String, Value>) -> std::io::Result<String> {
    let _guard = lock_list(list)?;
    let id = (highest_file_id(list).max(mark(list)) + 1).to_string();
    let mut task = Map::new();
    task.insert("id".into(), Value::String(id.clone()));
    task.extend(fields);
    std::fs::write(task_path(list, &id), pretty(&task))?;
    updated();
    Ok(id)
}

fn update(list: &str, id: &str, fields: Map<String, Value>) -> std::io::Result<Option<Map<String, Value>>> {
    if read(list, id).is_none() {
        return Ok(None);
    }
    let path = task_path(list, id);
    let _guard = lock(&path)?;
    let Some(mut task) = read(list, id) else {
        return Ok(None);
    };
    task.extend(fields);
    task.insert("id".into(), Value::String(id.to_string()));
    std::fs::write(&path, pretty(&task))?;
    updated();
    Ok(Some(task))
}

fn delete(list: &str, id: &str) -> bool {
    let attempt = || -> std::io::Result<bool> {
        let guard = lock_list(list)?;
        if let Some(number) = leading_int(id) {
            raise_mark(list, number)?;
        }
        match std::fs::remove_file(task_path(list, id)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
        drop(guard);
        for task in read_all(list) {
            let blocks: Vec<&String> = task.blocks.iter().filter(|other| *other != id).collect();
            let blocked_by: Vec<&String> = task.blocked_by.iter().filter(|other| *other != id).collect();
            if blocks.len() != task.blocks.len() || blocked_by.len() != task.blocked_by.len() {
                let mut fields = Map::new();
                fields.insert("blocks".into(), json!(blocks));
                fields.insert("blockedBy".into(), json!(blocked_by));
                update(list, &task.id, fields)?;
            }
        }
        updated();
        Ok(true)
    };
    attempt().unwrap_or(false)
}

/// Records that `from` blocks `to`; `false` when either task is missing.
fn block(list: &str, from: &str, to: &str) -> std::io::Result<bool> {
    let (Some(blocker), Some(blocked)) = (read(list, from), read(list, to)) else {
        return Ok(false);
    };
    let (blocker, blocked) = (view(&blocker), view(&blocked));
    if !blocker.blocks.iter().any(|id| id == to) {
        let mut fields = Map::new();
        fields.insert("blocks".into(), json!([blocker.blocks, vec![to.to_string()]].concat()));
        update(list, from, fields)?;
    }
    if !blocked.blocked_by.iter().any(|id| id == from) {
        let mut fields = Map::new();
        fields.insert("blockedBy".into(), json!([blocked.blocked_by, vec![from.to_string()]].concat()));
        update(list, to, fields)?;
    }
    Ok(true)
}

const UPDATE_INTERRUPTED: &str = "Interrupted: the task was not changed.";

#[cfg(test)]
mod update_wording_tests {
    use super::*;

    #[test]
    fn a_dependency_on_a_missing_task_is_reported_not_claimed() {
        assert_eq!(
            missing_dependency_error("1", &["99".to_string(), "7".to_string()]),
            "No dependency added between #1 and #99, #7: one of the tasks is missing or could not be read"
        );
        assert_eq!(UPDATE_INTERRUPTED, "Interrupted: the task was not changed.");
    }
}

fn missing_dependency_error(id: &str, missing: &[String]) -> String {
    let ids: Vec<String> = missing.iter().map(|other| format!("#{other}")).collect();
    format!("No dependency added between #{id} and {}: one of the tasks is missing or could not be read", ids.join(", "))
}

pub fn reset_if_all_completed(list: &str) -> bool {
    let Ok(_guard) = lock_list(list) else {
        return false;
    };
    if read_all(list).iter().any(|task| task.status != Status::Completed) {
        return false;
    }
    let highest = highest_file_id(list);
    if highest > 0 && raise_mark(list, highest).is_err() {
        return false;
    }
    for name in json_names(list) {
        if !name.starts_with('.') {
            let _ = std::fs::remove_file(list_dir(list).join(name));
        }
    }
    updated();
    true
}

fn text_field(input: &Value, key: &str) -> Option<String> {
    input.get(key).and_then(Value::as_str).map(str::to_string)
}

fn thrown(error: std::io::Error) -> ToolOutput {
    ToolOutput::err_thrown(error.to_string())
}

async fn task_hooks(rt: &Arc<Runtime>, tx: &UnboundedSender<AgentEvent>, event: HookEvent, id: &str, subject: &str, description: &str) -> Vec<String> {
    if !rt.hooks.has(event) {
        return Vec::new();
    }
    let mut fields = vec![
        ("task_id", json!(id)),
        ("task_subject", json!(subject)),
        ("task_description", json!(description)),
    ];
    if crate::teams::enabled() {
        if let Some(member) = crate::teams::teammate_of(rt) {
            fields.push(("teammate_name", json!(member.name)));
        }
        if let Some(team) = crate::teams::current_team() {
            fields.push(("team_name", json!(team)));
        }
    }
    let base = crate::agent::hook_payload(rt, event.as_str(), None, None, fields);
    let mut payload = Map::new();
    for (key, value) in base.as_object().into_iter().flatten() {
        match key.as_str() {
            "permission_mode" => continue,
            "hook_event_name" => {
                if let Some(agent) = rt.agent_task_id() {
                    payload.insert("agent_id".into(), json!(agent));
                }
            }
            _ => {}
        }
        payload.insert(key.clone(), value.clone());
    }
    let turn = crate::hook_kinds::HookTurn { rt, agent_id: rt.agent_task_id(), messages: &[] };
    let tool_use_id = uuid::Uuid::new_v4().to_string();
    let run = rt.hooks.run_event_in(event, None, &tool_use_id, &Value::Object(payload), Some(&turn)).await;
    let session_id = rt.current_conversation_id().unwrap_or_default();
    for record in &run.records {
        let _ = tx.send(AgentEvent::HookLifecycle(record.stream_event(&session_id)));
    }
    run.blockings
        .iter()
        .map(|(text, _)| format!("{} hook feedback:\n{}", event.as_str(), crate::agent::escape_reminder_tags(text)))
        .collect()
}

pub async fn create_tool(rt: &Arc<Runtime>, input: &Value, tx: &UnboundedSender<AgentEvent>) -> ToolOutput {
    let list = list_id(rt);
    let subject = text_field(input, "subject").unwrap_or_default();
    let description = text_field(input, "description").unwrap_or_default();
    let mut fields = Map::new();
    fields.insert("subject".into(), Value::String(subject.clone()));
    fields.insert("description".into(), Value::String(description.clone()));
    if let Some(active) = text_field(input, "activeForm") {
        fields.insert("activeForm".into(), Value::String(active));
    }
    fields.insert("status".into(), json!("pending"));
    fields.insert("blocks".into(), json!([]));
    fields.insert("blockedBy".into(), json!([]));
    if let Some(metadata) = input.get("metadata").filter(|value| value.is_object()) {
        fields.insert("metadata".into(), metadata.clone());
    }
    let id = match create(&list, fields) {
        Ok(id) => id,
        Err(error) => return thrown(error),
    };
    let feedback = task_hooks(rt, tx, HookEvent::TaskCreated, &id, &subject, &description).await;
    if !feedback.is_empty() {
        delete(&list, &id);
        return ToolOutput::err_thrown(feedback.join("\n"));
    }
    request_expand(rt);
    let mut output = ToolOutput::ok(format!("Task #{id} created successfully: {subject}"));
    output.result = Some(json!({"task": {"id": id, "subject": subject}}));
    output
}

pub async fn get_tool(rt: &Runtime, input: &Value) -> ToolOutput {
    let id = text_field(input, "taskId").unwrap_or_default();
    let Some(task) = read(&list_id(rt), &id).map(|map| view(&map)) else {
        let mut output = ToolOutput::ok("Task not found");
        output.result = Some(json!({"task": null}));
        return output;
    };
    let mut lines = vec![
        format!("Task #{}: {}", task.id, task.subject),
        format!("Status: {}", task.status.as_str()),
        format!("Description: {}", task.description),
    ];
    let refs = |ids: &[String]| ids.iter().map(|id| format!("#{id}")).collect::<Vec<_>>().join(", ");
    if !task.blocked_by.is_empty() {
        lines.push(format!("Blocked by: {}", refs(&task.blocked_by)));
    }
    if !task.blocks.is_empty() {
        lines.push(format!("Blocks: {}", refs(&task.blocks)));
    }
    let mut output = ToolOutput::ok(lines.join("\n"));
    output.result = Some(json!({"task": {
        "id": task.id, "subject": task.subject, "description": task.description,
        "status": task.status.as_str(), "blocks": task.blocks, "blockedBy": task.blocked_by,
    }}));
    output
}

pub async fn update_tool(rt: &Arc<Runtime>, input: &Value, tx: &UnboundedSender<AgentEvent>) -> ToolOutput {
    let valid_status = |status: &Value| {
        status.as_str().is_some_and(|text| text == "deleted" || Status::parse(text).is_some())
    };
    if input.get("status").is_some_and(|status| !valid_status(status)) {
        return ToolOutput::err("InputValidationError: TaskUpdate failed due to the following issue:\nThe parameter `status` is invalid");
    }
    let list = list_id(rt);
    request_expand(rt);
    let id = text_field(input, "taskId").unwrap_or_default();
    let Some(current) = read(&list, &id).map(|map| view(&map)) else {
        let mut output = ToolOutput::ok("Task not found");
        output.result = Some(json!({"success": false, "taskId": id, "updatedFields": [], "error": "Task not found"}));
        return output;
    };
    let mut fields = Map::new();
    let mut names: Vec<&str> = Vec::new();
    let changed = |key: &str, now: Option<&str>| text_field(input, key).filter(|value| Some(value.as_str()) != now);
    if let Some(subject) = changed("subject", Some(current.subject.as_str())) {
        fields.insert("subject".into(), Value::String(subject));
        names.push("subject");
    }
    if let Some(description) = changed("description", Some(current.description.as_str())) {
        fields.insert("description".into(), Value::String(description));
        names.push("description");
    }
    if let Some(active) = changed("activeForm", current.active_form.as_deref()) {
        fields.insert("activeForm".into(), Value::String(active));
        names.push("activeForm");
    }
    if let Some(owner) = changed("owner", current.owner.as_deref()) {
        fields.insert("owner".into(), Value::String(owner));
        names.push("owner");
    }
    // With teams on, a teammate that starts an unowned task takes it.
    let teammate = crate::teams::enabled().then(|| crate::teams::teammate_of(rt)).flatten();
    if let Some(member) = &teammate {
        if text_field(input, "status").as_deref() == Some("in_progress") && input.get("owner").is_none() && current.owner.is_none() {
            fields.insert("owner".into(), Value::String(member.name.clone()));
            names.push("owner");
        }
    }
    if let Some(Value::Object(patch)) = input.get("metadata") {
        let mut merged = read(&list, &id)
            .and_then(|map| map.get("metadata").and_then(Value::as_object).cloned())
            .unwrap_or_default();
        for (key, value) in patch {
            if value.is_null() {
                merged.shift_remove(key);
            } else {
                merged.insert(key.clone(), value.clone());
            }
        }
        fields.insert("metadata".into(), Value::Object(merged));
        names.push("metadata");
    }
    let mut status_change = None;
    if let Some(status) = text_field(input, "status") {
        if status == "deleted" {
            let deleted = delete(&list, &id);
            let mut output = ToolOutput::ok(if deleted {
                format!("Updated task #{id} deleted")
            } else {
                "Failed to delete task".to_string()
            });
            output.result = Some(if deleted {
                json!({"success": true, "taskId": id, "updatedFields": ["deleted"],
                    "statusChange": {"from": current.status.as_str(), "to": "deleted"}})
            } else {
                json!({"success": false, "taskId": id, "updatedFields": [], "error": "Failed to delete task"})
            });
            return output;
        }
        if status != current.status.as_str() {
            if status == "completed" {
                let feedback = task_hooks(rt, tx, HookEvent::TaskCompleted, &id, &current.subject, &current.description).await;
                if !feedback.is_empty() {
                    let error = feedback.join("\n");
                    let mut output = ToolOutput::ok(error.clone());
                    output.result = Some(json!({"success": false, "taskId": id, "updatedFields": [], "error": error}));
                    return output;
                }
                if rt.abort.load(std::sync::atomic::Ordering::SeqCst) {
                    let mut output = ToolOutput::ok(UPDATE_INTERRUPTED);
                    output.result = Some(json!({"success": false, "taskId": id, "updatedFields": [], "error": UPDATE_INTERRUPTED}));
                    return output;
                }
            }
            status_change = Some(json!({"from": current.status.as_str(), "to": status}));
            fields.insert("status".into(), Value::String(status));
            names.push("status");
        }
    }
    let assigned = fields.get("owner").and_then(Value::as_str).map(str::to_string);
    let (subject_now, description_now) = (
        fields.get("subject").and_then(Value::as_str).map_or_else(|| current.subject.clone(), str::to_string),
        fields.get("description").and_then(Value::as_str).map_or_else(|| current.description.clone(), str::to_string),
    );
    if !fields.is_empty() {
        if let Err(error) = update(&list, &id, fields) {
            return thrown(error);
        }
    }
    // `task_assignment`: the new owner's inbox hears who gave it the task.
    if let (true, Some(owner)) = (crate::teams::enabled(), assigned) {
        let by = crate::teams::sender_name(rt);
        let frame = crate::teams::protocol::task_assignment(&id, &subject_now, &description_now, &by);
        let mut message = crate::teams::mailbox::Message::new(by, frame.to_string());
        message.color = crate::teams::sender_color(rt);
        let team = crate::teams::current_team().unwrap_or_else(|| list.clone());
        crate::teams::mailbox::write(&owner, &team, &message);
    }
    let links = |key: &str| strings(input.get(key)).unwrap_or_default();
    let fresh = |ids: Vec<String>, existing: &[String]| -> Vec<String> {
        ids.into_iter().filter(|other| !existing.contains(other)).collect()
    };
    let mut missing: Vec<String> = Vec::new();
    for (key, ids, blocker) in [("blocks", fresh(links("addBlocks"), &current.blocks), true), ("blockedBy", fresh(links("addBlockedBy"), &current.blocked_by), false)] {
        for other in &ids {
            let linked = if blocker { block(&list, &id, other) } else { block(&list, other, &id) };
            match linked {
                Ok(true) if !names.contains(&key) => names.push(key),
                Ok(true) => {}
                Ok(false) if !missing.contains(other) => missing.push(other.clone()),
                Ok(false) => {}
                Err(error) => return thrown(error),
            }
        }
    }
    let error = (!missing.is_empty()).then(|| missing_dependency_error(&id, &missing));
    let mut text = format!("Updated task #{id} {}", names.join(", "));
    if let Some(error) = &error {
        text.push_str("\n\n");
        text.push_str(error);
    }
    if status_change.as_ref().is_some_and(|change| change["to"] == "completed") && teammate.is_some() {
        text.push_str("\n\nTask completed. Call TaskList now to find your next available task or see if your work unblocked others.");
    }
    let mut output = ToolOutput::ok(text);
    let mut result = json!({"success": true, "taskId": id, "updatedFields": names});
    if let Some(error) = error {
        result["error"] = json!(error);
    }
    if let Some(change) = status_change {
        result["statusChange"] = change;
    }
    output.result = Some(result);
    output
}

pub async fn list_tool(rt: &Runtime) -> ToolOutput {
    let (content, result) = render_list(read_all(&list_id(rt)));
    let mut output = ToolOutput::ok(content);
    output.result = Some(result);
    output
}

fn render_list(mut tasks: Vec<Task>) -> (String, Value) {
    use std::collections::HashSet;
    use std::fmt::Write;

    tasks.retain(|task| !task.internal);
    let done: HashSet<&str> = tasks.iter().filter(|task| task.status == Status::Completed).map(|task| task.id.as_str()).collect();
    let mut content = String::new();
    let mut rows = Vec::with_capacity(tasks.len());
    for task in &tasks {
        if !rows.is_empty() {
            content.push('\n');
        }
        write!(content, "#{} [{}] {}", task.id, task.status.as_str(), task.subject).unwrap();
        let mut row = json!({"id": task.id, "subject": task.subject, "status": task.status.as_str()});
        if let Some(owner) = &task.owner {
            write!(content, " ({owner})").unwrap();
            row["owner"] = json!(owner);
        }
        let mut blockers = Vec::new();
        for id in &task.blocked_by {
            if done.contains(id.as_str()) {
                continue;
            }
            content.push_str(if blockers.is_empty() { " [blocked by #" } else { ", #" });
            content.push_str(id);
            blockers.push(Value::String(id.clone()));
        }
        if !blockers.is_empty() {
            content.push(']');
        }
        row["blockedBy"] = Value::Array(blockers);
        rows.push(row);
    }
    if rows.is_empty() {
        content.push_str("No tasks found");
    }
    let mut result = Map::new();
    result.insert("tasks".into(), Value::Array(rows));
    (content, Value::Object(result))
}

#[cfg(test)]
mod list_tests {
    use super::*;

    #[test]
    fn ids_sort_in_the_reference_engines_order_through_ties_and_non_numbers() {
        // 120 tasks whose ids repeat and include `NaN`, `±Infinity`, hex and
        // binary; the order is what Bun 1.4.4 printed for
        // `tasks.sort((l,m)=>Number(l.id)-Number(m.id))` over the same ids.
        const POOL: [&str; 16] = ["3", "03", " 3 ", "abc", "", "0x3", "Infinity", "-1", "1e1", "2.5", "7", "12", "-Infinity", "0b11", "nan", "1_0"];
        let mut seed = 1u64;
        let mut tasks: Vec<Task> = (0..120).map(|index| {
            seed = seed * 48271 % 2147483647;
            view(json!({"id": POOL[(seed % 16) as usize], "subject": index.to_string(), "description": "", "status": "pending"}).as_object().unwrap())
        }).collect();
        sort_by_id(&mut tasks);
        let order: Vec<usize> = tasks.iter().map(|task| task.subject.parse().unwrap()).collect();
        assert_eq!(order, [
            0, 69, 70, 81, 85, 108, 67, 71, 7, 14, 16, 1, 3, 4, 2, 5, 6, 8, 9, 10, 11, 49, 51, 23, 35, 45, 55, 62, 20, 22, 25, 27, 56, 24, 50, 13,
            17, 48, 61, 68, 12, 15, 18, 19, 31, 36, 21, 30, 37, 39, 44, 47, 26, 28, 59, 34, 29, 32, 33, 38, 43, 52, 54, 42, 57, 40, 41, 46, 53, 58,
            60, 63, 64, 65, 66, 72, 73, 82, 111, 74, 75, 76, 77, 78, 79, 96, 105, 106, 86, 95, 80, 83, 88, 89, 91, 92, 93, 98, 103, 104, 109, 112,
            115, 94, 84, 87, 90, 97, 99, 100, 101, 102, 107, 110, 113, 114, 116, 117, 118, 119,
        ]);
    }

    #[test]
    fn preserves_open_edges_and_row_order() {
        let tasks = [
            json!({"id":"2","subject":"ship","status":"in_progress","owner":"Ada","blockedBy":["10","9","3","9","02","2","10"]}),
            json!({"id":"3","status":"completed","metadata":{"_internal":true}}),
            json!({"id":"10","subject":"build","status":"completed","blockedBy":["10"]}),
            json!({"id":"10","subject":"retry","status":"pending","owner":""}),
        ];
        let (content, result) = render_list(tasks.iter().map(|task| view(task.as_object().unwrap())).collect());
        assert_eq!(content, "#2 [in_progress] ship (Ada) [blocked by #9, #3, #9, #02, #2]\n#10 [completed] build\n#10 [pending] retry ()");
        assert_eq!(result.to_string(), concat!(
            r#"{"tasks":[{"id":"2","subject":"ship","status":"in_progress","owner":"Ada","blockedBy":["9","3","9","02","2"]},"#,
            r#"{"id":"10","subject":"build","status":"completed","blockedBy":[]},"#,
            r#"{"id":"10","subject":"retry","status":"pending","owner":"","blockedBy":[]}]}"#,
        ));
    }

    #[test]
    fn hidden_only_list_is_empty() {
        let hidden = json!({"id":"1","metadata":{"_internal":true}});
        let (content, result) = render_list(vec![view(hidden.as_object().unwrap())]);
        assert_eq!(content, "No tasks found");
        assert_eq!(result, json!({"tasks":[]}));
    }
}

/// Claims a task for `owner` under its lock. Refused when another owner
/// holds it, when it is completed, or while one of its blockers is open.
pub fn claim(list: &str, id: &str, owner: &str) -> Result<Task, &'static str> {
    if read(list, id).is_none() {
        return Err("task_not_found");
    }
    let path = task_path(list, id);
    let _guard = lock(&path).map_err(|_| "task_not_found")?;
    let Some(mut map) = read(list, id) else { return Err("task_not_found") };
    let task = view(&map);
    if task.owner.as_deref().is_some_and(|held| !held.is_empty() && held != owner) {
        return Err("already_claimed");
    }
    if task.status == Status::Completed {
        return Err("already_resolved");
    }
    if !task.blocked_by.is_empty() {
        let open: std::collections::HashSet<String> =
            read_all(list).into_iter().filter(|other| other.status != Status::Completed).map(|other| other.id).collect();
        if task.blocked_by.iter().any(|blocker| open.contains(blocker)) {
            return Err("blocked");
        }
    }
    map.insert("owner".into(), Value::String(owner.to_string()));
    std::fs::write(&path, pretty(&map)).map_err(|_| "task_not_found")?;
    updated();
    Ok(view(&map))
}

/// Marks a task in progress; `false` when it is missing or cannot be written.
pub fn start(list: &str, id: &str) -> bool {
    let mut fields = Map::new();
    fields.insert("status".into(), Value::String(Status::InProgress.as_str().to_string()));
    update(list, id, fields).ok().flatten().is_some()
}

pub fn unassign_owned(list: &str, agent_id: &str, name: &str) -> Vec<(String, String)> {
    let mut freed = Vec::new();
    for task in read_all(list) {
        if task.status == Status::Completed || !task.owner.as_deref().is_some_and(|owner| owner == agent_id || owner == name) {
            continue;
        }
        let path = task_path(list, &task.id);
        let Ok(_guard) = lock(&path) else { continue };
        let Some(mut map) = read(list, &task.id) else { continue };
        map.shift_remove("owner");
        map.insert("status".into(), Value::String("pending".into()));
        if std::fs::write(&path, pretty(&map)).is_ok() {
            freed.push((task.id.clone(), task.subject.clone()));
        }
    }
    if !freed.is_empty() {
        updated();
    }
    freed
}
