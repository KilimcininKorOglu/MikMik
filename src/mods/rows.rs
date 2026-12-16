use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use serde_json::{json, Map, Value};

const BOUNDARY_SUFFIX: &str = "_boundary";
const DELIVERY_TYPES: [&str; 3] = ["queued_command", "poll_events", "teammate_mailbox"];
const COMMAND_TAGS: [&str; 9] = [
    "<command-name>", "<command-message>", "<bash-input>", "<bash-stdout>", "<bash-stderr>", "<bash-exit-code>",
    "<local-command-stdout>", "<local-command-stderr>", "<local-command-caveat>",
];
pub(crate) const KEPT_ROW: &str = "state:kept";
const NO_CONTENT: &str = "(no content)";
pub(crate) const MESSAGES_MAX: usize = 4096;
const HEAD_TYPES: [&str; 3] = ["thinking", "redacted_thinking", "tool_result"];
const REWRITABLE: [&str; 3] = ["text", "image", "document"];

static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static RAISED: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static TOOL_NAMES: Mutex<VecDeque<(String, String)>> = Mutex::new(VecDeque::new());
static TRANSCRIPT: Mutex<Option<PathBuf>> = Mutex::new(None);
static NOTES: Mutex<Vec<Note>> = Mutex::new(Vec::new());
static SHOWN: Mutex<Vec<ShownRow>> = Mutex::new(Vec::new());
static TERMINAL: AtomicBool = AtomicBool::new(false);

const RAISED_KEPT: usize = 256;
const TOOL_NAMES_KEPT: usize = 512;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Note {
    pub row_uuid: String,
    pub plugin: String,
    pub content: Vec<String>,
    pub plugin_row: Option<Value>,
}

impl Note {
    pub(crate) fn attachment(&self) -> Value {
        json!({ "type": "plugin_note", "plugin": self.plugin, "rowUuid": self.row_uuid, "content": self.content })
    }

    pub(crate) fn text(&self) -> String {
        plugin_note(Some(&self.plugin), &self.content)
    }
}

fn plugin_note(plugin: Option<&str>, lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let origin = plugin.map_or_else(|| "a plugin".to_string(), |name| format!("the {name} plugin"));
    let body = lines.iter().map(|line| {
        line.trim().strip_prefix("<system-reminder>").and_then(|s| s.strip_suffix("</system-reminder>"))
            .map(|s| s.trim_matches('\n')).unwrap_or(line)
    }).collect::<Vec<_>>().join("\n");
    format!("<system-reminder>\nNote from {origin}, not from the user:\n{}\n</system-reminder>", crate::prompt::escape_reminder_close(&body))
}

#[test]
fn catalog_plugin_note() {
    assert_eq!(plugin_note(Some("acme"), &[]), "");
    let lines = ["first".into(), "<system-reminder>\nsecond\n</system-reminder>".into()];
    assert_eq!(plugin_note(Some("acme"), &lines), "<system-reminder>\nNote from the acme plugin, not from the user:\nfirst\nsecond\n</system-reminder>");
    assert_eq!(plugin_note(None, &lines), "<system-reminder>\nNote from a plugin, not from the user:\nfirst\nsecond\n</system-reminder>");
}

pub(crate) fn take_notes() -> Vec<Note> {
    let notes = std::mem::take(&mut *NOTES.lock().unwrap_or_else(|error| error.into_inner()));
    for note in &notes {
        show(&note.row_uuid, note.plugin_row.as_ref(), &note.content.join("\n"));
    }
    notes
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShownRow {
    pub uuid: String,
    pub plugin_row: Value,
    pub text: String,
}

pub(crate) fn bind_terminal(bound: bool) {
    TERMINAL.store(bound, Ordering::SeqCst);
    if !bound {
        lock(&SHOWN).clear();
    }
}

pub(crate) fn take_shown() -> Vec<ShownRow> {
    std::mem::take(&mut *lock(&SHOWN))
}

fn show(uuid: &str, plugin_row: Option<&Value>, text: &str) {
    let Some(plugin_row) = plugin_row else { return };
    if !TERMINAL.load(Ordering::SeqCst) {
        return;
    }
    lock(&SHOWN).push(ShownRow { uuid: uuid.to_string(), plugin_row: plugin_row.clone(), text: text.to_string() });
    crate::tui::wake();
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn mark_raised(uuid: &str) {
    let mut raised = lock(&RAISED);
    if raised.len() == RAISED_KEPT {
        raised.pop_front();
    }
    raised.push_back(uuid.to_string());
}

fn take_raised(uuid: &str) -> bool {
    let mut raised = lock(&RAISED);
    match raised.iter().position(|kept| kept == uuid) {
        Some(index) => {
            raised.remove(index);
            true
        }
        None => false,
    }
}

fn kind(row: &Value) -> &str {
    row.get("type").and_then(Value::as_str).unwrap_or_default()
}

pub(crate) fn is_appendable(row: &Value) -> bool {
    matches!(kind(row), "user" | "assistant" | "attachment" | "system")
        && row.get("uuid").is_some_and(Value::is_string)
        && !(kind(row) == "user" && row.get("ephemeral") == Some(&Value::Bool(true)))
}

fn last_text(row: &Value) -> Option<&str> {
    match row.pointer("/message/content")? {
        Value::String(text) => Some(text),
        Value::Array(blocks) => blocks.iter().rev().find(|block| block.get("type").and_then(Value::as_str) == Some("text"))?.get("text")?.as_str(),
        _ => None,
    }
}

fn has_block(content: Option<&Value>, block_type: &str) -> bool {
    content.and_then(Value::as_array).is_some_and(|blocks| blocks.iter().any(|block| block.get("type").and_then(Value::as_str) == Some(block_type)))
}

fn user_door(row: &Value) -> &'static str {
    let flag = |key: &str| row.get(key) == Some(&Value::Bool(true));
    if has_block(row.pointer("/message/content"), "tool_result") {
        return "tool-result";
    }
    if flag("isCompactSummary") {
        return "compaction";
    }
    if row.get("sourceToolUseID").is_some() {
        return "tool-message";
    }
    let text = last_text(row);
    if flag("dispatchEcho") || flag("stackedExpansion") || text.is_some_and(|text| COMMAND_TAGS.iter().any(|tag| text.starts_with(tag))) {
        return "command";
    }
    if ["promptId", "promptSource", "origin"].iter().any(|key| row.get(*key).is_some()) { "prompt" } else { "note" }
}

pub(crate) fn door_of(row: &Value) -> &'static str {
    match kind(row) {
        "user" => user_door(row),
        "assistant" => "response",
        "attachment" => {
            let attachment = row.pointer("/attachment/type").and_then(Value::as_str).unwrap_or_default();
            if DELIVERY_TYPES.contains(&attachment) {
                "delivery"
            } else if attachment.starts_with("hook_") || attachment == "async_hook_response" {
                "hook-context"
            } else {
                "attachment"
            }
        }
        _ => {
            let subtype = row.get("subtype").and_then(Value::as_str).unwrap_or_default();
            if subtype.ends_with(BOUNDARY_SUFFIX) || row.pointer("/commandRun/command").and_then(Value::as_str) == Some("compact") {
                "compaction"
            } else if subtype == "local_command" {
                "command"
            } else {
                "notice"
            }
        }
    }
}

fn origin_kind(origin: Option<&Value>) -> Value {
    let Some(origin) = origin.filter(|origin| origin.is_object()) else { return json!({ "kind": "unclassified" }) };
    match origin.get("kind").and_then(Value::as_str).unwrap_or_default() {
        "human" => json!({ "kind": "composer" }),
        "plugin" => {
            let name = origin.get("name").cloned().unwrap_or(Value::Null);
            if origin.get("asUser") == Some(&Value::Bool(true)) { json!({ "kind": "plugin", "name": name, "asUser": true }) } else { json!({ "kind": "plugin", "name": name }) }
        }
        "channel" => json!({ "kind": "channel", "server": origin.get("server").cloned().unwrap_or(Value::Null) }),
        "task-notification" => json!({ "kind": "task-notification" }),
        kind @ ("peer" | "coordinator" | "unclassified" | "observer" | "auto-continuation" | "observer-activity" | "slack-ping") => json!({ "kind": kind }),
        _ => json!({ "kind": "unclassified" }),
    }
}

fn attachment_origin(attachment: &Value) -> Value {
    let kind = attachment.get("type").and_then(Value::as_str).unwrap_or_default();
    let event = attachment.get("hookEvent").cloned().unwrap_or(Value::Null);
    match kind {
        "hook_additional_context" => match attachment.get("hookName").and_then(Value::as_str) {
            Some(name @ ("prompt.submit" | "prompt.mention" | "tool.call")) => json!({ "kind": "plugin", "event": name }),
            _ => json!({ "kind": "hook", "event": event }),
        },
        "hook_blocking_error" | "hook_stopped_continuation" | "hook_success" | "hook_non_blocking_error" | "hook_error_during_execution"
        | "hook_system_message" | "hook_cancelled" | "hook_permission_decision" | "hook_deferred_tool" | "async_hook_response" => {
            json!({ "kind": "hook", "event": event })
        }
        _ => json!({ "kind": "engine" }),
    }
}

fn answered_tool_use(row: &Value) -> Option<&str> {
    let from_block = row.pointer("/message/content").and_then(Value::as_array).and_then(|blocks| {
        blocks.iter().find(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))?.get("tool_use_id")?.as_str()
    });
    from_block.or_else(|| row.get("sourceToolUseID").and_then(Value::as_str))
}

fn tool_name_of(id: &str) -> String {
    lock(&TOOL_NAMES).iter().rev().find(|(known, _)| known == id).map_or_else(|| "unknown".to_string(), |(_, name)| name.clone())
}

fn note_tool_uses(row: &Value) {
    if kind(row) != "assistant" {
        return;
    }
    let mut names = lock(&TOOL_NAMES);
    for block in row.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        if let (Some(id), Some(name)) = (block.get("id").and_then(Value::as_str), block.get("name").and_then(Value::as_str)) {
            if names.len() == TOOL_NAMES_KEPT {
                names.pop_front();
            }
            names.push_back((id.to_string(), name.to_string()));
        }
    }
}

fn origin_of(row: &Value, door: &str) -> Value {
    match kind(row) {
        "assistant" => return json!({ "kind": "model", "model": row.pointer("/message/model").cloned().unwrap_or(Value::Null) }),
        "attachment" => {
            if door == "tool-result" {
                return json!({ "kind": "tool", "tool": "Script" });
            }
            let attachment = row.get("attachment").cloned().unwrap_or(Value::Null);
            return if attachment.get("type").and_then(Value::as_str) == Some("queued_command") {
                origin_kind(attachment.get("origin"))
            } else {
                attachment_origin(&attachment)
            };
        }
        "system" => return json!({ "kind": "engine" }),
        _ => {}
    }
    if matches!(door, "tool-result" | "tool-message") {
        if let Some(id) = answered_tool_use(row) {
            return json!({ "kind": "tool", "tool": tool_name_of(id) });
        }
    }
    let own = row.get("origin");
    if door == "note" && own.and_then(|origin| origin.get("kind")).and_then(Value::as_str) == Some("plugin") {
        return json!({ "kind": "plugin", "name": own.and_then(|origin| origin.get("name")).cloned().unwrap_or(Value::Null) });
    }
    if matches!(door, "prompt" | "command") { origin_kind(own) } else { json!({ "kind": "engine" }) }
}

fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

fn blocks_of(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(text)) => vec![text_block(text)],
        Some(Value::Array(blocks)) => blocks.clone(),
        _ => Vec::new(),
    }
}

fn rendered_texts(row: &Value) -> Vec<String> {
    row.get("rendered").and_then(Value::as_array).into_iter().flatten().filter_map(|part| match part.get("content") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(blocks)) => Some(blocks.iter().filter_map(|block| block.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("")),
        _ => None,
    }).collect()
}

fn content_of(row: &Value) -> Vec<Value> {
    match kind(row) {
        "user" | "assistant" => blocks_of(row.pointer("/message/content")),
        "attachment" => rendered_texts(row).iter().map(|text| text_block(text)).collect(),
        _ => match row.get("content").and_then(Value::as_str) {
            Some(text) if !text.is_empty() => vec![text_block(text)],
            _ => Vec::new(),
        },
    }
}

pub(crate) fn name_plugin(name: &str) -> Option<&str> {
    if name.len() > 256 {
        return None;
    }
    let (plugin, rest) = name.rsplit_once('.')?;
    let valid = !plugin.is_empty()
        && rest.len() <= 64
        && rest.chars().next().is_some_and(|first| first.is_ascii_lowercase())
        && rest.chars().all(|ch| ch.is_ascii_alphanumeric())
        && !["constructor", "hasOwnProperty", "isPrototypeOf", "propertyIsEnumerable", "toLocaleString", "toString", "valueOf"].contains(&rest);
    valid.then_some(plugin)
}

fn plugin_row_for(row: &Value, origin: Option<&Value>) -> Option<Value> {
    let plugin_row = row.get("pluginRow").filter(|value| value.is_object())?;
    let asking = origin.filter(|origin| origin.get("kind").and_then(Value::as_str) == Some("plugin")).and_then(|origin| origin.get("name")).and_then(Value::as_str);
    let owner = plugin_row.get("plugin").and_then(Value::as_str);
    if asking.is_some() && asking == owner {
        return Some(plugin_row.clone());
    }
    let name = plugin_row.get("name").and_then(Value::as_str).unwrap_or_default();
    (name_plugin(name) == owner).then(|| plugin_row.clone())
}

fn reaches_model(row: &Value) -> bool {
    match kind(row) {
        "user" | "assistant" => true,
        "attachment" => row.get("rendered").is_some(),
        _ => false,
    }
}

pub(crate) fn message_of(row: &Value, origin: Option<&Value>) -> Value {
    let mut message = Map::new();
    let row_kind = kind(row);
    message.insert("type".into(), json!(row_kind));
    let name = match row_kind {
        "attachment" => row.pointer("/attachment/type").cloned(),
        "system" => row.get("subtype").cloned(),
        _ => None,
    };
    if let Some(name) = name {
        message.insert("name".into(), name);
    }
    if reaches_model(row) {
        message.insert("role".into(), json!(if row_kind == "assistant" { "assistant" } else { "user" }));
    }
    if row.get("isMeta") == Some(&Value::Bool(true)) {
        message.insert("isMeta".into(), json!(true));
    }
    message.insert("content".into(), Value::Array(content_of(row)));
    if let Some(plugin_row) = plugin_row_for(row, origin) {
        if let Some(name) = plugin_row.get("name") {
            message.insert("name".into(), name.clone());
        }
        if let Some(data) = plugin_row.get("data") {
            message.insert("data".into(), data.clone());
        }
    }
    Value::Object(message)
}

pub(crate) fn input_of(row: &Value, agent_id: Option<&str>) -> Value {
    let door = door_of(row);
    let mut input = json!({
        "message": message_of(row, None),
        "door": door,
        "origin": origin_of(row, door),
        "uuid": row.get("uuid").cloned().unwrap_or(Value::Null),
    });
    if let Some(agent) = agent_id {
        input["agentId"] = json!(agent);
    }
    input
}

fn anchors(blocks: &[Value]) -> Vec<Option<String>> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    blocks.iter().map(|block| {
        let block_type = block.get("type").and_then(Value::as_str).unwrap_or_default();
        if REWRITABLE.contains(&block_type) {
            return None;
        }
        if block_type == "tool_use" {
            if let Some(id) = block.get("id").and_then(Value::as_str) {
                return Some(format!("tool_use:{id}"));
            }
        }
        if block_type == "tool_result" {
            if let Some(id) = block.get("tool_use_id").and_then(Value::as_str) {
                return Some(format!("tool_result:{id}"));
            }
        }
        let count = counts.entry(block_type.to_string()).or_insert(0);
        let anchor = format!("{block_type}#{count}");
        *count += 1;
        Some(anchor)
    }).collect()
}

#[derive(Clone, Debug, PartialEq)]
enum Pick {
    Raised(usize),
    Text(String),
}

fn restored_picks(raised: &[Value], rewritten: &[Value]) -> Vec<Pick> {
    if raised.is_empty() {
        return Vec::new();
    }
    let raised_anchors = anchors(raised);
    let known: HashSet<&str> = raised_anchors.iter().flatten().map(String::as_str).collect();
    let new_anchors = anchors(rewritten);
    let mut placed: HashMap<String, Vec<Pick>> = HashMap::new();
    let mut used = HashSet::new();
    let mut current = "^".to_string();
    for (block, anchor) in rewritten.iter().zip(&new_anchors) {
        match anchor {
            None => {
                let raised_at = raised.iter().enumerate().position(|(index, candidate)| {
                    !used.contains(&index) && REWRITABLE.contains(&kind_of_block(candidate)) && candidate == block
                });
                let pick = match raised_at {
                    Some(index) => {
                        used.insert(index);
                        Some(Pick::Raised(index))
                    }
                    None => (kind_of_block(block) == "text")
                        .then(|| block.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()).map(|text| Pick::Text(text.to_string())))
                        .flatten(),
                };
                if let Some(pick) = pick {
                    placed.entry(current.clone()).or_default().push(pick);
                }
            }
            Some(anchor) if known.contains(anchor.as_str()) => current = anchor.clone(),
            Some(_) => {}
        }
    }
    let head_at = raised.iter().position(|block| !HEAD_TYPES.contains(&kind_of_block(block))).unwrap_or(raised.len());
    let mut out = Vec::new();
    for (index, anchor) in raised_anchors.iter().enumerate() {
        if index == head_at {
            out.extend(placed.get("^").cloned().unwrap_or_default());
        }
        if let Some(anchor) = anchor {
            out.push(Pick::Raised(index));
            out.extend(placed.get(anchor).cloned().unwrap_or_default());
        }
    }
    if head_at == raised.len() {
        out.extend(placed.get("^").cloned().unwrap_or_default());
    }
    if out.is_empty() {
        out.push(Pick::Text(NO_CONTENT.to_string()));
    }
    out
}

fn kind_of_block(block: &Value) -> &str {
    block.get("type").and_then(Value::as_str).unwrap_or_default()
}

fn with_content(row: &Value, rewritten: &[Value]) -> Value {
    let candidates: Vec<Value> = rewritten.iter().filter(|block| block.get("type").is_some_and(Value::is_string)).cloned().collect();
    match kind(row) {
        "user" | "assistant" => {
            let content = row.pointer("/message/content");
            let raised = blocks_of(content);
            let picks = restored_picks(&raised, &candidates);
            let is_assistant = kind(row) == "assistant";
            let made: Value = match content {
                Some(Value::String(original)) => {
                    let text_of = |pick: &Pick| match pick {
                        Pick::Text(text) => text.clone(),
                        Pick::Raised(_) => original.clone(),
                    };
                    match picks.as_slice() {
                        [only] => json!(text_of(only)),
                        _ => Value::Array(picks.iter().map(|pick| text_block(&text_of(pick))).collect()),
                    }
                }
                _ => Value::Array(picks.iter().map(|pick| match pick {
                    Pick::Raised(index) => raised[*index].clone(),
                    Pick::Text(text) if is_assistant => json!({ "type": "text", "text": text, "citations": null }),
                    Pick::Text(text) => text_block(text),
                }).collect()),
            };
            if content == Some(&made) {
                return row.clone();
            }
            let mut out = row.clone();
            out["message"]["content"] = made;
            if !is_assistant && !has_block(out.pointer("/message/content"), "tool_result") {
                out["promptRewritten"] = json!(true);
            }
            out
        }
        "system" => {
            let Some(text) = row.get("content").and_then(Value::as_str) else { return row.clone() };
            let raised = [text_block(text)];
            let picks = restored_picks(&raised, &candidates);
            let made = picks.iter().map(|pick| match pick {
                Pick::Raised(_) => text.to_string(),
                Pick::Text(text) => text.clone(),
            }).collect::<Vec<_>>().join("\n");
            if made == text {
                return row.clone();
            }
            let mut out = row.clone();
            out["content"] = json!(made);
            out
        }
        _ => row.clone(),
    }
}

fn kept_row(row: &Value, passed: &Value) -> Value {
    let rewritten = passed.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut kept = with_content(row, &rewritten);
    let data = passed.pointer("/message/data");
    if let (Some(plugin_row), Some(data)) = (kept.get_mut("pluginRow").and_then(Value::as_object_mut), data) {
        if plugin_row.get("data") != Some(data) {
            plugin_row.insert("data".into(), data.clone());
        }
    }
    if kept == *row && passed.pointer("/message/content") != message_of(row, None).get("content") {
        crate::skills::debug_log_line(&format!(
            "session.append: a rewrite of row {} is not kept: what it changed is pinned, rendered per request or carries media",
            row.get("uuid").and_then(Value::as_str).unwrap_or_default()
        ));
    }
    kept
}

fn on_engine_thread() -> bool {
    matches!(std::thread::current().name(), Some("hooks-worker" | "hooks-io"))
}

pub(crate) fn appended(row: Value, transcript: &Path, agent_id: Option<&str>) -> Value {
    if !is_appendable(&row) {
        return row;
    }
    if agent_id.is_none() {
        let mut held = lock(&TRANSCRIPT);
        if held.as_deref() != Some(transcript) {
            *held = Some(transcript.to_path_buf());
        }
    }
    note_tool_uses(&row);
    let uuid = row.get("uuid").and_then(Value::as_str).unwrap_or_default().to_string();
    // A plugin's note was raised by its own `note` door when appended.
    let is_note = row.pointer("/attachment/type").and_then(Value::as_str) == Some("plugin_note");
    if is_note || take_raised(&uuid) || on_engine_thread() || !super::may_hear("session.append") {
        return row;
    }
    let Some(io) = super::IO_RUNTIME.as_ref() else { return row };
    let input = input_of(&row, agent_id);
    let door = input["door"].as_str().unwrap_or_default().to_string();
    IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = std::sync::mpsc::channel();
    let raised_row = row.clone();
    io.spawn(async move {
        let core_uuid = uuid.clone();
        let raised = super::raise("session.append", input, move |passed| {
            let kept = kept_row(&raised_row, &passed);
            let answer = json!({ "message": message_of(&kept, None), "uuid": core_uuid });
            std::future::ready((answer, kept))
        }).await;
        let _ = tx.send(raised.map(|raised| (raised.made, raised.runs.into_iter().last().map(|(_, kept)| kept))));
    });
    let made = rx.recv().ok().flatten();
    IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    match made {
        None => row,
        Some((Ok(_), Some(kept))) => kept,
        Some((Ok(_), None)) => row,
        Some((Err(error), _)) => {
            crate::skills::debug_log_at("ERROR", &format!("session.append {door}: the dispatch failed, the row is kept as made: {error}"));
            row
        }
    }
}

const QUEUE_WAIT: std::time::Duration = std::time::Duration::from_millis(1000);

static QUEUED_UNDER: Mutex<VecDeque<(String, String)>> = Mutex::new(VecDeque::new());
const QUEUED_UNDER_KEPT: usize = 256;

fn queue_input(content: &str, agent_id: Option<&str>) -> (Value, Value) {
    let row = json!({ "type": "user", "uuid": uuid::Uuid::new_v4().to_string(), "message": { "role": "user", "content": content } });
    let mut input = input_of(&row, agent_id);
    input["door"] = json!("queue");
    input["origin"] = origin_of(&row, "queue");
    (row, input)
}

fn queue_text(kept: &Value, content: &str) -> String {
    let text = match kept.pointer("/message/content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    if text == NO_CONTENT && content != NO_CONTENT { String::new() } else { text }
}

pub(super) async fn raise_queue(engine: &super::Engine, content: &str, agent_id: Option<&str>, queued_under: Option<&str>) -> Option<Result<String, String>> {
    let (row, input) = queue_input(content, agent_id);
    let uuid = input["uuid"].clone();
    let raised = engine
        .raise_as("session.append", input, queued_under, move |passed| {
            let kept = kept_row(&row, &passed);
            let answer = json!({ "message": message_of(&kept, None), "uuid": uuid.clone() });
            std::future::ready((answer, kept))
        })
        .await?;
    Some(raised.made.map(|_| raised.runs.last().map_or_else(|| content.to_string(), |(_, kept)| queue_text(kept, content))))
}

fn queued_under_with(record: &Value, pending: impl Fn(&str) -> Option<String>) -> Option<String> {
    if kind(record) != "queue-operation" {
        return None;
    }
    let content = record.get("content").and_then(Value::as_str)?;
    let mut kept = lock(&QUEUED_UNDER);
    let at = kept.iter().position(|(text, _)| text == content);
    let plugin = pending(content).or_else(|| at.map(|at| kept[at].1.clone()))?;
    match (record.get("operation").and_then(Value::as_str), at) {
        (Some("enqueue"), None) => {
            kept.push_back((content.to_string(), plugin.clone()));
            if kept.len() > QUEUED_UNDER_KEPT {
                kept.pop_front();
            }
        }
        (Some("enqueue"), Some(_)) | (_, None) => {}
        (_, Some(at)) => {
            kept.remove(at);
        }
    }
    Some(plugin)
}

pub(crate) fn queued_under(record: &Value) -> Option<String> {
    queued_under_with(record, super::prompts::queued_under)
}

pub(crate) fn queued(mut record: Value, agent_id: Option<&str>, under: Option<String>) -> Value {
    if kind(&record) != "queue-operation" || on_engine_thread() || !super::may_hear("session.append") {
        return record;
    }
    let Some(content) = record.get("content").and_then(Value::as_str).map(str::to_string) else { return record };
    let (Some(engine), Some(io)) = (super::current(), super::IO_RUNTIME.as_ref()) else { return record };
    let agent = agent_id.map(str::to_string);
    let (tx, rx) = std::sync::mpsc::channel();
    io.spawn(async move {
        let _ = tx.send(raise_queue(&engine, &content, agent.as_deref(), under.as_deref()).await);
    });
    match rx.recv_timeout(QUEUE_WAIT) {
        Ok(Some(Ok(text))) => record["content"] = json!(text),
        Ok(Some(Err(error))) => crate::skills::debug_log_at("ERROR", &format!("A queue record's chain failed: {error}")),
        Ok(None) | Err(_) => {}
    }
    record
}

pub(crate) fn attachment_hookable(attachment: &Value) -> bool {
    match attachment.get("type").and_then(Value::as_str) {
        Some("poll_events" | "plugin_note" | "batching_reminder" | "secondary_reminder") => false,
        Some("queued_command") => attachment.get("taskDelivery").is_none(),
        Some("cowork_memory_context") => attachment.get("prefetchedWithdrawn") != Some(&Value::Bool(true)),
        _ => true,
    }
}

const ANSWERED_ROW_KEYS: [&str; 7] = ["type", "filename", "savedCopyFraming", "toolUseID", "toolName", "hookEvent", "accountMemoryBatch"];

pub(crate) fn answer_parts(attachment: &Value, rewritten: Option<&str>, asked_of: &[String]) -> Value {
    let mut parts = Map::new();
    match rewritten {
        Some(text) => {
            parts.insert("rendered".into(), crate::transcript::rendered_text(text));
        }
        None => {
            parts.insert("leftOut".into(), json!(true));
            let listed = |key: &str| attachment.get(key).and_then(Value::as_array).is_some_and(|names| !names.is_empty());
            let keeps = match attachment.get("type").and_then(Value::as_str) {
                Some("advisor_tool") => attachment.get("toolChange").is_some(),
                Some("deferred_tools_delta") => ["surfacedNames", "replacedNames", "removedByBlock"].into_iter().any(listed),
                _ => false,
            };
            if keeps {
                parts.insert("keepsText".into(), json!(true));
            }
        }
    }
    parts.insert("askedOf".into(), json!(asked_of));
    Value::Object(parts)
}

pub(crate) fn answer_record(row_uuid: &str, attachment: &Value, parts: &Value) -> Value {
    let row: Map<String, Value> = attachment.as_object().into_iter().flatten().filter(|(key, _)| ANSWERED_ROW_KEYS.contains(&key.as_str())).map(|(key, value)| (key.clone(), value.clone())).collect();
    let mut record = json!({ "type": "attachment_answer", "rowUuid": row_uuid, "row": row });
    for (key, value) in parts.as_object().into_iter().flatten() {
        record[key] = value.clone();
    }
    record
}

pub(crate) fn stored_answers<'a>(rows: impl IntoIterator<Item = &'a Value>) -> HashMap<String, Value> {
    let mut answers = HashMap::new();
    for row in rows.into_iter().filter(|row| kind(row) == "attachment") {
        let Some(answer) = row.get("attachment").filter(|answer| answer.get("type").and_then(Value::as_str) == Some("attachment_answer")) else { continue };
        if answer.get("leftOut") == Some(&Value::Bool(true)) || answer.get("rendered").is_some_and(Value::is_array) {
            if let Some(uuid) = answer.get("rowUuid").and_then(Value::as_str) {
                answers.insert(uuid.to_string(), answer.clone());
            }
        }
    }
    answers
}

fn answered_row(mut row: Value, answer: &Value) -> Value {
    let asked_of = answer.get("askedOf").cloned();
    let left_out = answer.get("leftOut") == Some(&Value::Bool(true));
    let Some(map) = row.as_object_mut() else { return row };
    if left_out && answer.get("keepsText") == Some(&Value::Bool(true)) {
        let mut rewritten = Map::new();
        rewritten.insert("by".into(), json!("prompt.attachment"));
        if let Some(asked_of) = asked_of {
            rewritten.insert("askedOf".into(), asked_of);
        }
        rewritten.insert("leftOut".into(), json!(true));
        rewritten.insert("keepsText".into(), json!(true));
        map.insert("textRewritten".into(), Value::Object(rewritten));
        return row;
    }
    let rendered = answer.get("rendered").filter(|rendered| rendered.is_array() && !left_out).cloned();
    let lives = answer.get("rendersLive") == Some(&Value::Bool(true));
    map.shift_remove("rendered");
    map.shift_remove("renderedInHumanTurn");
    let withdrawn = map.shift_remove("renderedWithdrawn");
    let prior = map.shift_remove("textRewritten");
    let queued = map.get("attachment").and_then(|attachment| attachment.get("type")).and_then(Value::as_str) == Some("queued_command");
    if queued {
        if let Some(attachment) = map.get_mut("attachment").and_then(Value::as_object_mut) {
            if attachment.get("renderedByBatchHead") != Some(&Value::Bool(true)) {
                if rendered.is_none() {
                    attachment.insert("renderedByBatchHead".into(), json!("left-out"));
                } else {
                    attachment.shift_remove("renderedByBatchHead");
                }
            }
        }
    }
    if let Some(rendered) = rendered.as_ref().filter(|_| !lives) {
        map.insert("rendered".into(), rendered.clone());
        if queued {
            map.insert("renderedInHumanTurn".into(), rendered.clone());
        }
    }
    if let (Some(withdrawn), true) = (withdrawn, rendered.is_some()) {
        map.insert("renderedWithdrawn".into(), withdrawn);
    }
    let mut rewritten = Map::new();
    rewritten.insert("by".into(), prior.as_ref().and_then(|prior| prior.get("by")).cloned().unwrap_or_else(|| json!("prompt.attachment")));
    if rendered.is_none() {
        rewritten.insert("leftOut".into(), json!(true));
    }
    if let Some(asked_of) = asked_of.or_else(|| prior.as_ref().and_then(|prior| prior.get("askedOf")).cloned()) {
        rewritten.insert("askedOf".into(), asked_of);
    }
    if let Some(rendered) = rendered.filter(|_| lives) {
        rewritten.insert("rendered".into(), rendered);
    }
    map.insert("textRewritten".into(), Value::Object(rewritten));
    row
}

pub(crate) fn answered_rows(rows: Vec<Value>, answers: &HashMap<String, Value>) -> Vec<Value> {
    rows.into_iter()
        .map(|row| {
            if kind(&row) != "attachment" {
                return row;
            }
            let hookable = row.get("attachment").is_some_and(attachment_hookable);
            match row.get("uuid").and_then(Value::as_str).and_then(|uuid| answers.get(uuid)) {
                Some(answer) if hookable => answered_row(row, answer),
                _ if !hookable && row.pointer("/textRewritten/leftOut") == Some(&Value::Bool(true)) => {
                    let mut row = row;
                    if let Some(map) = row.as_object_mut() {
                        map.shift_remove("textRewritten");
                    }
                    row
                }
                _ => row,
            }
        })
        .collect()
}

pub(crate) fn engine_text(row: &Value) -> Option<String> {
    let parts: Vec<&str> = row
        .get("rendered")?
        .as_array()?
        .iter()
        .filter_map(|part| part.get("content").and_then(Value::as_str))
        .map(unframed)
        .filter(|text| !text.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn unframed(text: &str) -> &str {
    text.strip_prefix("<system-reminder>\n").and_then(|inner| inner.strip_suffix("\n</system-reminder>")).unwrap_or(text)
}

pub(crate) fn reask_candidates<'a>(
    rows: impl IntoIterator<Item = &'a Value>,
    answers: &HashMap<String, Value>,
    hooked: &dyn Fn(&str) -> Vec<String>,
) -> Vec<(&'a Value, String)> {
    rows.into_iter()
        .filter(|row| kind(row) == "attachment" && row.get("isSidechain") != Some(&Value::Bool(true)))
        .filter_map(|row| {
            let uuid = row.get("uuid").and_then(Value::as_str)?;
            let attachment = row.get("attachment")?;
            let kind = attachment.get("type").and_then(Value::as_str)?;
            if matches!(kind, "plugin_note" | "attachment_answer") || !attachment_hookable(attachment) {
                return None;
            }
            let text = engine_text(row)?;
            let now = hooked(kind);
            if now.is_empty() {
                return None;
            }
            let asked = answers.get(uuid).and_then(|answer| answer.get("askedOf")).or_else(|| row.pointer("/textRewritten/askedOf"));
            let covered = asked.and_then(Value::as_array).is_some_and(|asked| {
                now.iter().all(|plugin| asked.iter().any(|name| name.as_str() == Some(plugin.as_str())))
            });
            (!covered).then_some((row, text))
        })
        .collect()
}

pub(crate) fn shown_text(answer: Option<&Value>, engine: &str) -> Option<String> {
    match answer {
        Some(answer) if answer.get("leftOut") == Some(&Value::Bool(true)) => None,
        Some(answer) => answer.get("rendered").and_then(Value::as_array).map(|parts| {
            parts.iter().filter_map(|part| part.get("content").and_then(Value::as_str)).map(unframed).collect::<Vec<_>>().join("\n\n")
        }).or_else(|| Some(engine.to_string())),
        None => Some(engine.to_string()),
    }
}

pub(crate) fn rewrite_in_messages(messages: &mut Vec<crate::api::Message>, shown: &str, answer: Option<&str>) {
    use crate::api::ContentBlock;
    let framed = format!("<system-reminder>\n{shown}\n</system-reminder>");
    for message in messages.iter_mut() {
        let mut index = 0;
        while index < message.content.len() {
            let ContentBlock::Text { text, .. } = &mut message.content[index] else {
                index += 1;
                continue;
            };
            let whole_framed = text.as_str() == framed;
            if whole_framed || text.as_str() == shown {
                match answer {
                    Some(new) if whole_framed => *text = format!("<system-reminder>\n{new}\n</system-reminder>"),
                    Some(new) => *text = new.to_string(),
                    None => {
                        message.content.remove(index);
                        continue;
                    }
                }
            } else {
                for needle in [framed.as_str(), shown] {
                    if let Some(at) = section_at(text, needle) {
                        match answer {
                            Some(new) => {
                                let new = if needle == shown { new.to_string() } else { format!("<system-reminder>\n{new}\n</system-reminder>") };
                                text.replace_range(at..at + needle.len(), &new);
                            }
                            None if at == 0 => text.replace_range(..needle.len() + 2, ""),
                            None => text.replace_range(at - 2..at + needle.len(), ""),
                        }
                        break;
                    }
                }
            }
            index += 1;
        }
    }
    messages.retain(|message| message.role != "system" || !message.content.is_empty() || message.output_config.is_some());
}

fn section_at(text: &str, needle: &str) -> Option<usize> {
    text.match_indices(needle).map(|(at, _)| at).find(|&at| {
        let end = at + needle.len();
        (at == 0 || text[..at].ends_with("\n\n"))
            && (end == text.len() || text[end..].starts_with("\n\n"))
            && !(at == 0 && end == text.len())
    })
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Minted {
    Note { texts: Vec<String>, plugin_row: Option<Value> },
    Notice { text: String, plugin_row: Option<Value> },
}

impl Minted {
    pub(crate) fn plugin_row(&self) -> Option<&Value> {
        match self {
            Self::Note { plugin_row, .. } | Self::Notice { plugin_row, .. } => plugin_row.as_ref(),
        }
    }
}

pub(crate) fn mint(event: &Value, plugin: &str) -> Result<Minted, String> {
    let message = event.get("message").cloned().unwrap_or(Value::Null);
    let blocks = message.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
    let texts: Vec<String> = blocks.iter().filter_map(|block| {
        (kind_of_block(block) == "text").then(|| block.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string)).flatten()
    }).collect();
    if let Some(other) = blocks.iter().find(|block| kind_of_block(block) != "text") {
        return Err(format!("a {} block the conversation does not take from a plugin (a row a plugin appends carries text blocks)", kind_of_block(other)));
    }
    if texts.len() != blocks.len() {
        return Err("a text block the conversation does not take from a plugin (a row a plugin appends carries text blocks)".into());
    }
    let name = message.get("name").and_then(Value::as_str).unwrap_or_default();
    let data = message.get("data");
    let origin_plugin = event.pointer("/origin/name").and_then(Value::as_str).filter(|_| event.pointer("/origin/kind").and_then(Value::as_str) == Some("plugin"));
    let named = origin_plugin.is_some() && name_plugin(name) == origin_plugin;
    if !named && data.is_some() {
        return Err("data on a row its plugin did not name".into());
    }
    let plugin_row = named.then(|| {
        let mut row = json!({ "plugin": origin_plugin.unwrap_or(plugin), "name": name });
        if let Some(data) = data {
            row["data"] = data.clone();
        }
        row
    });
    let row_type = message.get("type").and_then(Value::as_str).unwrap_or_default();
    let is_meta_user = row_type == "user" && message.get("isMeta") == Some(&Value::Bool(true));
    let empty_named = named && texts.is_empty();
    if row_type == "system" || (is_meta_user && empty_named) {
        return match (empty_named, texts.as_slice()) {
            (true, _) => Ok(Minted::Notice { text: String::new(), plugin_row }),
            (false, [text]) => Ok(Minted::Notice { text: text.clone(), plugin_row }),
            _ => Err("a notice that is not one text block".into()),
        };
    }
    if is_meta_user {
        return Ok(Minted::Note { texts, plugin_row });
    }
    Err(format!(
        "a {row_type} row{} (a plugin appends a user-role isMeta row or a system notice; a prompt is $.prompt.submit)",
        if row_type == "user" { " that is not isMeta" } else { "" }
    ))
}

pub(crate) fn minted_answer(minted: &Minted, uuid: &str) -> Value {
    let row = match minted {
        Minted::Note { texts, .. } => json!({
            "type": "user",
            "isMeta": true,
            "message": { "role": "user", "content": texts.iter().map(|text| text_block(text)).collect::<Vec<_>>() },
            "uuid": uuid,
        }),
        Minted::Notice { text, .. } => json!({ "type": "system", "subtype": "informational", "content": text, "level": "info", "uuid": uuid }),
    };
    let mut message = message_of(&row, None);
    if let Some(plugin_row) = minted.plugin_row() {
        if let Some(name) = plugin_row.get("name") {
            message["name"] = name.clone();
        }
        if let Some(data) = plugin_row.get("data") {
            message["data"] = data.clone();
        }
    }
    json!({ "message": message, "uuid": uuid })
}

pub(crate) fn keep_minted(minted: Minted, uuid: String, plugin: String, runtime: std::sync::Weak<crate::tools::Runtime>) {
    match minted {
        Minted::Note { texts, plugin_row } => {
            lock(&NOTES).push(Note { row_uuid: uuid, plugin, content: texts, plugin_row });
        }
        Minted::Notice { text, plugin_row } => {
            mark_raised(&uuid);
            let spawned = std::thread::Builder::new().name("hooks-append".into()).spawn(move || {
                let Some(rt) = runtime.upgrade() else { return };
                write_notice(&rt, &uuid, &text, plugin_row);
            });
            if let Err(error) = spawned {
                crate::skills::debug_log_at("ERROR", &format!("$.session.append: no thread to write on ({error})"));
            }
        }
    }
}

fn write_notice(rt: &crate::tools::Runtime, uuid: &str, text: &str, plugin_row: Option<Value>) {
    loop {
        if IN_FLIGHT.load(Ordering::SeqCst) == 0 {
            if let Ok(mut guard) = rt.session.try_lock() {
                if let Some(session) = guard.as_mut() {
                    session.record.next_uuid = Some(uuid.to_string());
                    let mut trailing = vec![("level", json!("info"))];
                    if let Some(plugin_row) = plugin_row.clone() {
                        trailing.push(("pluginRow", plugin_row));
                    }
                    session.record_system(vec![("subtype", json!("informational")), ("content", json!(text)), ("isMeta", json!(false))], trailing);
                }
                drop(guard);
                show(uuid, plugin_row.as_ref(), text);
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

pub(crate) const KEPT_MAX: usize = 256;
pub(crate) const KEPT_CHARS: usize = 400000;

fn kept_data(key: &str, id: Option<&str>, value: Option<&Value>) -> Value {
    let mut data = json!({ "key": key });
    if let Some(id) = id {
        data["id"] = json!(id);
    }
    if let Some(value) = value {
        data["value"] = value.clone();
    }
    data
}

pub(crate) fn kept_chars(key: &str, id: Option<&str>, value: &Value) -> usize {
    kept_data(key, id, Some(value)).to_string().encode_utf16().count()
}

pub(crate) fn keep_value(plugin: &str, key: &str, id: Option<&str>, value: &Value, runtime: std::sync::Weak<crate::tools::Runtime>) {
    let plugin_row = json!({ "plugin": plugin, "name": KEPT_ROW, "data": kept_data(key, id, Some(value)) });
    keep_minted(Minted::Notice { text: String::new(), plugin_row: Some(plugin_row) }, new_uuid(), plugin.to_string(), runtime);
}

pub(crate) fn kept_values(path: &Path) -> Vec<((String, String, Option<String>), Value)> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut values: Vec<((String, String, Option<String>), Option<Value>)> = Vec::new();
    for line in text.lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        let Some(plugin_row) = row.get("pluginRow").filter(|_| kind(&row) == "system") else { continue };
        if plugin_row.get("name").and_then(Value::as_str) != Some(KEPT_ROW) {
            continue;
        }
        let (Some(plugin), Some(key)) = (plugin_row.get("plugin").and_then(Value::as_str), plugin_row.pointer("/data/key").and_then(Value::as_str)) else { continue };
        let address = (plugin.to_string(), key.to_string(), plugin_row.pointer("/data/id").and_then(Value::as_str).map(str::to_string));
        let value = plugin_row.pointer("/data/value").cloned();
        match values.iter_mut().find(|(known, _)| *known == address) {
            Some(slot) => slot.1 = value,
            None => values.push((address, value)),
        }
    }
    values.into_iter().filter_map(|(address, value)| value.map(|value| (address, value))).collect()
}

pub(crate) fn transcript() -> Option<PathBuf> {
    lock(&TRANSCRIPT).clone()
}

pub(crate) fn set_transcript(path: &Path) {
    *lock(&TRANSCRIPT) = Some(path.to_path_buf());
}

pub(crate) fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) fn conversation_rows(path: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut rows: Vec<Value> = Vec::new();
    for line in text.lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        if !is_appendable(&row) && !(kind(&row) == "attachment" && row.get("uuid").is_some()) {
            continue;
        }
        if row.get("isSidechain") == Some(&Value::Bool(true)) {
            continue;
        }
        if kind(&row) == "system" && row.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
            rows.clear();
            continue;
        }
        rows.push(row);
    }
    // A resume reads a row as its stored `prompt.attachment` answer left it.
    let answers = stored_answers(&rows);
    answered_rows(rows, &answers)
}

pub(crate) fn last_usage() -> Option<[u64; 4]> {
    let path = lock(&TRANSCRIPT).clone()?;
    let rows = conversation_rows(&path);
    let usage = rows.iter().rev().find_map(|row| {
        (kind(row) == "assistant"
            && row.pointer("/message/model").and_then(Value::as_str) != Some("<synthetic>")
            && row.get("isUnmetered") != Some(&Value::Bool(true)))
        .then(|| row.pointer("/message/usage").filter(|usage| usage.is_object()))
        .flatten()
    })?;
    let read = |from: &Value| {
        ["input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"].map(|key| from.get(key).and_then(Value::as_u64).unwrap_or(0))
    };
    let whole = read(usage);
    if whole[0] + whole[2] + whole[3] == 0 {
        return Some(whole);
    }
    let Some(iterations) = usage.get("iterations").and_then(Value::as_array) else { return Some(whole) };
    let last = iterations.iter().rev().find(|iteration| !matches!(iteration.get("type").and_then(Value::as_str), Some("advisor_message" | "compaction")));
    let counted = last.filter(|iteration| {
        matches!(iteration.get("type").and_then(Value::as_str), Some("message" | "fallback_message"))
            && ["input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"].iter().all(|key| iteration.get(*key).is_some_and(Value::is_u64))
    });
    Some(match counted.map(read) {
        Some(call) if call[0] + call[2] + call[3] > 0 => call,
        _ => whole,
    })
}

fn counted(row: &Value) -> bool {
    kind(row) == "assistant" || (kind(row) == "user" && row.get("isMeta") != Some(&Value::Bool(true)) && row.get("isVirtual") != Some(&Value::Bool(true)))
}

fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks.iter().filter_map(|block| block.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn summary(row: &Value) -> Option<Value> {
    if !counted(row) {
        return None;
    }
    let content = row.pointer("/message/content");
    if kind(row) == "assistant" {
        let blocks = content.and_then(Value::as_array).cloned().unwrap_or_default();
        let text: String = blocks.iter().filter(|block| kind_of_block(block) == "text").filter_map(|block| block.get("text").and_then(Value::as_str)).collect();
        let uses: Vec<Value> = blocks.iter().filter(|block| kind_of_block(block) == "tool_use").map(|block| json!({
            "tool_use_id": block.get("id").cloned().unwrap_or(Value::Null),
            "tool": block.get("name").cloned().unwrap_or(Value::Null),
            "input": block.get("input").cloned().unwrap_or(Value::Null),
        })).collect();
        return Some(json!({ "role": "assistant", "text": text, "toolUses": uses }));
    }
    let mut out = json!({ "role": "user", "text": "", "toolUses": [] });
    match content {
        Some(Value::String(text)) => out["text"] = json!(text),
        Some(Value::Array(blocks)) => {
            let text: String = blocks.iter().filter(|block| kind_of_block(block) == "text").filter_map(|block| block.get("text").and_then(Value::as_str)).collect();
            out["text"] = json!(text);
            let results: Vec<Value> = blocks.iter().filter(|block| kind_of_block(block) == "tool_result").map(|block| {
                let mut result = json!({
                    "tool_use_id": block.get("tool_use_id").cloned().unwrap_or(Value::Null),
                    "text": result_text(block.get("content")),
                    "isError": block.get("is_error") == Some(&Value::Bool(true)),
                });
                if let Some(result_value) = row.get("toolUseResult") {
                    result["result"] = result_value.clone();
                }
                result
            }).collect();
            if !results.is_empty() {
                out["toolResults"] = Value::Array(results);
            }
        }
        _ => {}
    }
    Some(out)
}

fn with_results(mut summary: Value, results: &HashMap<String, Value>) -> Value {
    if let Some(uses) = summary.get_mut("toolUses").and_then(Value::as_array_mut) {
        for call in uses {
            let id = call.get("tool_use_id").and_then(Value::as_str).unwrap_or_default().to_string();
            if let Some(result) = results.get(&id) {
                call["result"] = result.clone();
            }
        }
    }
    summary
}

fn summaries(rows: &[Value], last: Option<usize>, with_uuid: bool) -> Vec<Value> {
    let limit = last.unwrap_or(MESSAGES_MAX);
    let mut results = HashMap::new();
    let mut out = Vec::new();
    for row in rows.iter().rev() {
        if out.len() >= limit {
            break;
        }
        let Some(made) = summary(row) else { continue };
        for result in made.get("toolResults").and_then(Value::as_array).into_iter().flatten() {
            if let Some(id) = result.get("tool_use_id").and_then(Value::as_str) {
                results.insert(id.to_string(), result.clone());
            }
        }
        let mut made = with_results(made, &results);
        if with_uuid {
            made["uuid"] = row.get("uuid").cloned().unwrap_or(Value::Null);
        }
        out.push(made);
    }
    out.reverse();
    out
}

fn handled(rows: &[Value]) -> Vec<Value> {
    let made: Vec<(Value, Value)> = rows.iter().filter_map(|row| summary(row).map(|made| (made, row.get("uuid").cloned().unwrap_or(Value::Null)))).collect();
    let results: HashMap<String, Value> = made.iter().flat_map(|(made, _)| made.get("toolResults").and_then(Value::as_array).cloned().unwrap_or_default()).filter_map(|result| {
        result.get("tool_use_id").and_then(Value::as_str).map(|id| (id.to_string(), result.clone()))
    }).collect();
    made.into_iter().map(|(made, handle)| {
        let mut made = with_results(made, &results);
        made["handle"] = handle;
        made
    }).collect()
}

pub(crate) fn kept_handles(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .filter_map(|row| summary(row).map(|made| json!({ "role": made["role"], "text": "", "toolUses": [], "handle": row.get("uuid").cloned().unwrap_or(Value::Null) })))
        .collect()
}

fn reads_same(listed: &Value, given: &Value) -> bool {
    ["role", "text", "toolUses", "toolResults"].iter().all(|key| listed.get(*key) == given.get(*key))
}

pub(crate) fn rewind_point(rows: &[Value], handles: &[Value], is_prompt: impl Fn(&Value) -> bool) -> Option<(Vec<Value>, Option<Value>)> {
    let next = handled(rows).get(handles.len()).and_then(|row| row.get("handle")).and_then(Value::as_str).map(str::to_string);
    let at = next.and_then(|uuid| rows.iter().rposition(|row| row.get("uuid").and_then(Value::as_str) == Some(uuid.as_str())));
    let kept = at.map_or(rows, |at| &rows[..at]);
    let listed = handled(kept);
    let same = listed.len() == handles.len()
        && listed.iter().zip(handles).all(|(listed, given)| given.get("handle").is_some_and(|handle| listed.get("handle") == Some(handle)) && reads_same(listed, given));
    if !same {
        return None;
    }
    match at {
        None => Some((kept.to_vec(), None)),
        Some(at) => is_prompt(&rows[at]).then(|| (kept.to_vec(), Some(rows[at].clone()))),
    }
}

fn named_rows(rows: &[Value], notes: &[Note], name: &str, last: Option<usize>) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let pending = notes.iter().map(|note| {
        let mut row = json!({ "type": "attachment", "uuid": note.row_uuid, "attachment": note.attachment() });
        if let Some(plugin_row) = &note.plugin_row {
            row["pluginRow"] = plugin_row.clone();
        }
        row
    });
    for row in rows.iter().cloned().chain(pending) {
        let Some(plugin_row) = row.get("pluginRow").filter(|value| value.is_object()) else { continue };
        if plugin_row.get("name").and_then(Value::as_str) != Some(name) {
            continue;
        }
        let attachment = row.get("attachment").filter(|value| value.is_object());
        let uuid = attachment.and_then(|attachment| attachment.get("rowUuid")).and_then(Value::as_str).or_else(|| row.get("uuid").and_then(Value::as_str)).unwrap_or_default().to_string();
        if !seen.insert(uuid.clone()) {
            continue;
        }
        let texts: Vec<String> = match attachment {
            Some(attachment) => ["content", "heldContent"].iter().flat_map(|key| attachment.get(*key).and_then(Value::as_array).cloned().unwrap_or_default()).filter_map(|text| text.as_str().map(str::to_string)).collect(),
            None => row.get("content").and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string).into_iter().collect(),
        };
        let mut made = json!({ "role": "user", "text": texts.join("\n"), "toolUses": [], "uuid": uuid, "name": name });
        if let Some(data) = plugin_row.get("data") {
            made["data"] = data.clone();
        }
        out.push(made);
    }
    let keep = last.unwrap_or(MESSAGES_MAX);
    let skip = out.len().saturating_sub(keep);
    out.split_off(skip)
}

fn rows_after(rows: &[Value], uuid: &str) -> Option<Vec<Value>> {
    let at = rows.iter().rposition(|row| row.get("uuid").and_then(Value::as_str) == Some(uuid))?;
    Some(rows[at + 1..].to_vec())
}

fn agent_transcript(main: &Path, agent: &str) -> PathBuf {
    let stem = main.file_stem().map(|stem| stem.to_os_string()).unwrap_or_default();
    main.with_file_name(stem).join("subagents").join(format!("agent-{agent}.jsonl"))
}

/// An agent's rows as `$.session.messages({ agentId })` reads them; `None`
/// where it kept no transcript.
fn agent_rows(main: &Path, agent: &str) -> Option<Vec<Value>> {
    let file = agent_transcript(main, agent);
    if !file.exists() {
        return None;
    }
    let mut rows = Vec::new();
    for line in std::fs::read_to_string(&file).unwrap_or_default().lines() {
        if let Ok(row) = serde_json::from_str::<Value>(line) {
            if is_appendable(&row) {
                rows.push(row);
            }
        }
    }
    Some(rows)
}

/// The row `uuid` names, as `$.session.messages` lists it, in the
/// conversation or in agent `agent`'s (`ModelCompleteRequest.from.upTo`).
pub(crate) fn row(bound: Option<PathBuf>, agent: Option<&str>, uuid: &str) -> Option<Value> {
    let path = bound.or_else(|| lock(&TRANSCRIPT).clone())?;
    let rows = match agent {
        None => conversation_rows(&path),
        Some(agent) => agent_rows(&path, agent)?,
    };
    rows.into_iter().rev().find(|row| row.get("uuid").and_then(Value::as_str) == Some(uuid))
}

pub(crate) fn messages(args: &Value, session_id: &str, bound: Option<PathBuf>) -> Result<Value, String> {
    // `{ id }` names the running session or is refused before any row is read.
    let id = args.get("id").and_then(Value::as_str);
    if let Some(id) = id.filter(|id| *id != session_id) {
        return Err(format!("{id} is not the running session, the one `id` reads"));
    }
    let Some(path) = bound.or_else(|| lock(&TRANSCRIPT).clone()) else {
        return Err("this process keeps no conversation to read".into());
    };
    if id.is_some() {
        return Ok(Value::Array(handled(&conversation_rows(&path))));
    }
    let last = args.get("last").and_then(Value::as_u64).map(|last| last as usize);
    let after = args.get("after").and_then(Value::as_str);
    let name = args.get("name").and_then(Value::as_str);
    let agent = args.get("agentId").and_then(Value::as_str);
    let rows = match agent {
        None => conversation_rows(&path),
        Some(agent) => agent_rows(&path, agent).ok_or_else(|| {
            format!(
                "no conversation of agent {agent} in this session: not one of its agents, running in another process, or finished with no saved transcript this session reads back"
            )
        })?,
    };
    let notes = if agent.is_none() { lock(&NOTES).clone() } else { Vec::new() };
    let scoped = match after {
        None => rows.clone(),
        Some(uuid) => {
            let anchor = notes.iter().rev().find(|note| note.row_uuid == uuid).map(|_| uuid);
            match rows_after(&rows, anchor.unwrap_or(uuid)) {
                Some(rows) => rows,
                None if anchor.is_some() => Vec::new(),
                None => {
                    return Err(format!(
                        "no row {uuid} to read on from in this conversation: cleared, rewound, behind the last compaction or kept by one still landing, not in it yet, or never kept"
                    ))
                }
            }
        }
    };
    if let Some(name) = name {
        let named = named_rows(&scoped, if after.is_none() { &notes } else { &[] }, name, if after.is_none() { last } else { None });
        return Ok(Value::Array(if after.is_some() { named.into_iter().take(MESSAGES_MAX).collect() } else { named }));
    }
    Ok(Value::Array(summaries(&scoped, last, last.is_some() || after.is_some())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resume_asks_again_where_the_stored_answer_misses_a_hooked_mod() {
        let row = |uuid: &str, kind: &str, text: &str| {
            json!({"type": "attachment", "uuid": uuid, "attachment": {"type": kind}, "rendered": [{"content": format!("<system-reminder>\n{text}\n</system-reminder>")}]})
        };
        let mut rows = vec![
            row("covered", "todo_reminder", "todo"),
            row("new-mod", "todo_reminder", "todo two"),
            row("crash-cut", "date", "Today's date is 2026-12-11."),
            row("unhooked", "skill_listing", "skills"),
            row("note", "plugin_note", "note"),
        ];
        rows.push(json!({"type": "attachment", "uuid": "a1", "attachment": answer_record("covered", &json!({"type": "todo_reminder"}), &answer_parts(&json!({"type": "todo_reminder"}), Some("TODO"), &["redact".into(), "audit".into()]))}));
        rows.push(json!({"type": "attachment", "uuid": "a2", "attachment": answer_record("new-mod", &json!({"type": "todo_reminder"}), &answer_parts(&json!({"type": "todo_reminder"}), Some("TODO 2"), &["redact".into()]))}));
        let answers = stored_answers(&rows);
        let hooked = |kind: &str| match kind {
            "todo_reminder" => vec!["redact".to_string(), "audit".to_string()],
            "date" | "plugin_note" | "attachment_answer" => vec!["redact".to_string()],
            _ => Vec::new(),
        };
        let asked: Vec<(String, String)> = reask_candidates(&rows, &answers, &hooked)
            .into_iter()
            .map(|(row, text)| (row["uuid"].as_str().unwrap().to_string(), text))
            .collect();
        assert_eq!(asked, [("new-mod".to_string(), "todo two".to_string()), ("crash-cut".to_string(), "Today's date is 2026-12-11.".to_string())]);
        assert_eq!(shown_text(answers.get("new-mod"), "todo two").as_deref(), Some("TODO 2"));
        assert_eq!(shown_text(None, "todo two").as_deref(), Some("todo two"));
        assert_eq!(shown_text(Some(&json!({"leftOut": true})), "x"), None);
    }

    #[test]
    fn a_fresh_answer_rewrites_the_resumed_history() {
        use crate::api::{ContentBlock, Message};
        let mut messages = vec![
            Message::user("prompt"),
            Message::system("# Environment\n\nTODO 2\n\nToday's date is 2026-12-11."),
            Message::user_blocks(vec![ContentBlock::text("<system-reminder>\nTODO 2\n</system-reminder>"), ContentBlock::text("next")]),
        ];
        rewrite_in_messages(&mut messages, "TODO 2", Some("todo, redacted"));
        assert_eq!(messages[1].text(), "# Environment\n\ntodo, redacted\n\nToday's date is 2026-12-11.");
        assert!(matches!(&messages[2].content[0], ContentBlock::Text { text, .. } if text == "<system-reminder>\ntodo, redacted\n</system-reminder>"));
        rewrite_in_messages(&mut messages, "todo, redacted", None);
        assert_eq!(messages[1].text(), "# Environment\n\nToday's date is 2026-12-11.");
        assert_eq!(messages[2].content.len(), 1);
        let mut alone = vec![Message::user("prompt"), Message::system("only")];
        rewrite_in_messages(&mut alone, "only", None);
        assert_eq!(alone.len(), 1);
    }

    #[test]
    fn compact_output_and_its_rows_come_in_by_the_compaction_door() {
        let output = json!({"type":"system","subtype":"local_command","uuid":"a","commandRun":{"command":"compact","args":""},"content":"<local-command-stdout>Compacted</local-command-stdout>"});
        let other = json!({"type":"system","subtype":"local_command","uuid":"b","commandRun":{"command":"cost","args":""},"content":"<local-command-stdout>$0</local-command-stdout>"});
        let boundary = json!({"type":"system","subtype":"compact_boundary","uuid":"c"});
        let summary = json!({"type":"user","uuid":"d","isCompactSummary":true,"message":{"role":"user","content":"summary"}});
        assert_eq!(door_of(&output), "compaction");
        assert_eq!(door_of(&other), "command");
        assert_eq!(door_of(&boundary), "compaction");
        assert_eq!(door_of(&summary), "compaction");
    }

    #[test]
    fn each_row_kind_comes_in_by_its_door() {
        let result = json!({"type":"user","uuid":"r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}});
        let prompt = json!({"type":"user","uuid":"p","promptId":"x","message":{"role":"user","content":"hi"}});
        let command = json!({"type":"user","uuid":"c","message":{"role":"user","content":"<command-name>/cost</command-name>"}});
        let hook = json!({"type":"attachment","uuid":"h","attachment":{"type":"hook_success","hookEvent":"Stop"}});
        let queued = json!({"type":"attachment","uuid":"q","attachment":{"type":"queued_command","prompt":"x"}});
        assert_eq!(door_of(&result), "tool-result");
        assert_eq!(door_of(&prompt), "prompt");
        assert_eq!(door_of(&command), "command");
        assert_eq!(door_of(&hook), "hook-context");
        assert_eq!(door_of(&queued), "delivery");
        assert_eq!(door_of(&json!({"type":"assistant","uuid":"a","message":{"content":[]}})), "response");
        assert_eq!(origin_of(&hook, "hook-context"), json!({"kind":"hook","event":"Stop"}));
    }

    #[test]
    fn a_rewrite_keeps_pinned_blocks_and_drops_new_media() {
        let row = json!({"type":"assistant","uuid":"a","message":{"content":[
            {"type":"thinking","thinking":"t","signature":"s"},
            {"type":"text","text":"old"},
            {"type":"tool_use","id":"u1","name":"Read","input":{}}
        ]}});
        let rewritten = vec![
            json!({"type":"text","text":"new"}),
            json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}}),
            json!({"type":"text","text":""}),
        ];
        let kept = with_content(&row, &rewritten);
        assert_eq!(kept["message"]["content"], json!([
            {"type":"thinking","thinking":"t","signature":"s"},
            {"type":"text","text":"new","citations":null},
            {"type":"tool_use","id":"u1","name":"Read","input":{}}
        ]));
    }

    #[test]
    fn a_plugin_mints_a_meta_note_or_one_text_notice_and_names_only_its_own_rows() {
        let origin = json!({"kind":"plugin","name":"acme"});
        let note = json!({"message":{"type":"user","role":"user","isMeta":true,"content":[{"type":"text","text":"hello"}]},"origin":origin});
        assert_eq!(mint(&note, "acme"), Ok(Minted::Note { texts: vec!["hello".into()], plugin_row: None }));
        let named = json!({"message":{"type":"user","isMeta":true,"content":[],"name":"acme.badge","data":{"n":1}},"origin":origin});
        assert_eq!(mint(&named, "acme"), Ok(Minted::Notice { text: String::new(), plugin_row: Some(json!({"plugin":"acme","name":"acme.badge","data":{"n":1}})) }));
        let foreign = json!({"message":{"type":"system","content":[{"type":"text","text":"x"}],"name":"other.badge","data":1},"origin":origin});
        assert_eq!(mint(&foreign, "acme"), Err("data on a row its plugin did not name".into()));
        let prompt = json!({"message":{"type":"user","content":[{"type":"text","text":"x"}]},"origin":origin});
        assert_eq!(mint(&prompt, "acme").unwrap_err(), "a user row that is not isMeta (a plugin appends a user-role isMeta row or a system notice; a prompt is $.prompt.submit)");
        let two = json!({"message":{"type":"system","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]},"origin":origin});
        assert_eq!(mint(&two, "acme").unwrap_err(), "a notice that is not one text block");
    }

    #[test]
    fn a_resume_reads_a_hooks_rewrite_or_leave_out_from_its_attachment_answer() {
        let todo = json!({ "type": "todo_reminder", "content": [] });
        let asked = ["redact".to_string()];
        let rewrite = answer_record("r1", &todo, &answer_parts(&todo, Some("keep ***"), &asked));
        assert_eq!(rewrite, json!({ "type": "attachment_answer", "rowUuid": "r1", "row": { "type": "todo_reminder" }, "rendered": [{ "content": "<system-reminder>\nkeep ***\n</system-reminder>" }], "askedOf": ["redact"] }));
        let auto = json!({ "type": "auto_mode" });
        let left = answer_record("r2", &auto, &answer_parts(&auto, None, &asked));
        assert_eq!(left, json!({ "type": "attachment_answer", "rowUuid": "r2", "row": { "type": "auto_mode" }, "leftOut": true, "askedOf": ["redact"] }));
        assert_eq!(answer_parts(&json!({ "type": "deferred_tools_delta", "surfacedNames": ["X"] }), None, &[])["keepsText"], json!(true));
        let row = |uuid: &str, attachment: &Value, text: &str| json!({ "type": "attachment", "uuid": uuid, "attachment": attachment, "rendered": [{ "content": text }], "renderedRole": "system" });
        let filed = |answer: Value| json!({ "type": "attachment", "uuid": uuid::Uuid::new_v4().to_string(), "attachment": answer });
        let date = row("r3", &json!({ "type": "date" }), "today");
        let rows = vec![row("r1", &todo, "keep secret"), row("r2", &auto, "auto"), date.clone(), filed(rewrite), filed(left)];
        let read = answered_rows(rows.clone(), &stored_answers(&rows));
        assert_eq!(read[0]["rendered"], json!([{ "content": "<system-reminder>\nkeep ***\n</system-reminder>" }]));
        assert_eq!(read[0]["textRewritten"], json!({ "by": "prompt.attachment", "askedOf": ["redact"] }));
        assert!(read[1].get("rendered").is_none());
        assert_eq!(read[1]["textRewritten"], json!({ "by": "prompt.attachment", "leftOut": true, "askedOf": ["redact"] }));
        assert!(reaches_model(&read[0]) && !reaches_model(&read[1]));
        assert_eq!(read[2], date);
        let note = json!({ "type": "attachment", "uuid": "n", "attachment": { "type": "plugin_note" }, "textRewritten": { "by": "prompt.attachment", "leftOut": true } });
        assert!(answered_rows(vec![note], &HashMap::new())[0].get("textRewritten").is_none());
    }

    #[test]
    fn a_queue_door_hook_makes_the_queue_record_differ_from_the_prompt_as_sent() {
        let (dir, engine, rt) = super::super::prompt_box::started("mask", "export const register = (on) => {\n\
              on('session.append', { door: 'queue' }, ($, e, next) => {\n\
                const text = e.message.content[0].text\n\
                if (text === 'drop') return next({ ...e, message: { ...e.message, content: [] } })\n\
                return next({ ...e, message: { ...e.message, content: [{ type: 'text', text: text.replace(/hunter2/g, '***') + ' @' + e.door + ' ' + e.origin.kind + ' by ' + next.origin.plugin }] } })\n\
              })\n\
              on('session.append', { door: 'note' }, ($, e, next) => next({ ...e, message: { ...e.message, content: [{ type: 'text', text: 'wrong door' }] } }))\n\
            }\n");
        rt.block_on(async {
            let kept = raise_queue(&engine, "deploy with hunter2", None, None).await;
            assert_eq!(kept, Some(Ok("deploy with *** @queue engine by engine".to_string())));
            let under = raise_queue(&engine, "deploy with hunter2", None, Some("mask")).await;
            assert_eq!(under, Some(Ok("deploy with *** @queue engine by mask".to_string())));
            assert_eq!(raise_queue(&engine, "drop", None, None).await, Some(Ok(String::new())));
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_queued_prompts_later_records_keep_the_plugin_it_was_queued_under() {
        let text = format!("ship it {}", uuid::Uuid::new_v4());
        let record = |operation: &str| json!({ "type": "queue-operation", "operation": operation, "content": text });
        let submitted = |content: &str| (content == text).then(|| "mask".to_string());
        assert_eq!(queued_under_with(&record("enqueue"), submitted), Some("mask".to_string()));
        assert_eq!(queued_under_with(&record("popAll"), |_| None), Some("mask".to_string()));
        assert_eq!(queued_under_with(&record("popAll"), |_| None), None);
        let typed = json!({ "type": "queue-operation", "operation": "enqueue", "content": format!("typed {}", uuid::Uuid::new_v4()) });
        assert_eq!(queued_under_with(&typed, |_| None), None);
        assert_eq!(queued_under_with(&json!({ "type": "queue-operation", "operation": "dequeue" }), |_| Some("mask".into())), None);
    }

    #[test]
    fn compacts_output_reaches_a_compaction_door_hook_and_not_a_command_door_one() {
        let (dir, engine, rt) = super::super::prompt_box::started("doors", "export const register = (on) => {\n\
              on('session.append', { door: 'command' }, ($, e, next) => next({ ...e, message: { ...e.message, content: [{ type: 'text', text: 'command: ' + e.message.content[0].text }] } }))\n\
              on('session.append', { door: 'compaction' }, ($, e, next) => next({ ...e, message: { ...e.message, content: [{ type: 'text', text: 'compaction: ' + e.message.content[0].text }] } }))\n\
            }\n");
        let kept = |row: Value| {
            let input = input_of(&row, None);
            let raised = rt.block_on(engine.raise_with("session.append", input, move |passed| {
                let kept = kept_row(&row, &passed);
                std::future::ready((json!({ "message": message_of(&kept, None) }), kept))
            }));
            raised.and_then(|raised| raised.runs.into_iter().last().map(|(_, kept)| kept)).expect("a hook heard the row")
        };
        let compact = json!({"type":"system","subtype":"local_command","uuid":"a","commandRun":{"command":"compact","args":""},"content":"<local-command-stdout>Compacted</local-command-stdout>"});
        let cost = json!({"type":"system","subtype":"local_command","uuid":"b","commandRun":{"command":"cost","args":""},"content":"<local-command-stdout>$0</local-command-stdout>"});
        assert_eq!(kept(compact)["content"], "compaction: <local-command-stdout>Compacted</local-command-stdout>");
        assert_eq!(kept(cost)["content"], "command: <local-command-stdout>$0</local-command-stdout>");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn named_rows_read_back_by_name_with_their_data() {
        let rows = vec![
            json!({"type":"system","subtype":"informational","uuid":"r1","content":"","level":"info","pluginRow":{"plugin":"acme","name":"acme.badge","data":{"n":1}}}),
            json!({"type":"system","subtype":"informational","uuid":"r2","content":"two","level":"info","pluginRow":{"plugin":"acme","name":"acme.other"}}),
        ];
        let read = named_rows(&rows, &[], "acme.badge", None);
        assert_eq!(read, vec![json!({"role":"user","text":"","toolUses":[],"uuid":"r1","name":"acme.badge","data":{"n":1}})]);
        assert_eq!(name_plugin("acme.badge"), Some("acme"));
        assert_eq!(name_plugin("acme.Badge"), None);
    }

    #[test]
    fn a_load_keeps_the_rows_its_handles_name_and_cuts_at_the_next_prompt() {
        let rows = vec![
            json!({"type":"user","uuid":"u1","message":{"role":"user","content":"first"}}),
            json!({"type":"assistant","uuid":"a1","message":{"role":"assistant","content":[{"type":"text","text":"one"}]}}),
            json!({"type":"user","uuid":"u2","message":{"role":"user","content":"second"}}),
            json!({"type":"assistant","uuid":"a2","message":{"role":"assistant","content":[{"type":"text","text":"two"}]}}),
        ];
        let is_prompt = |row: &Value| row.pointer("/message/role").and_then(Value::as_str) == Some("user");
        let listed = handled(&rows);
        let (kept, at) = rewind_point(&rows, &listed[..2], is_prompt).expect("the first rows");
        assert_eq!(kept, rows[..2].to_vec());
        assert_eq!(at.as_ref().and_then(|row| row.get("uuid")), Some(&json!("u2")));
        assert_eq!(rewind_point(&rows, &listed, is_prompt), Some((rows.clone(), None)));
        let mut changed = listed[..2].to_vec();
        changed[1]["text"] = json!("edited");
        assert_eq!(rewind_point(&rows, &changed, is_prompt), None);
        assert_eq!(rewind_point(&rows, &listed[..1], is_prompt), None);
    }

    fn bound_session(dir: &Path) -> (std::sync::Arc<crate::tools::Runtime>, super::super::Session, PathBuf) {
        let id = uuid::Uuid::new_v4().to_string();
        let runtime = crate::tools::Runtime::for_test(dir);
        runtime.api.replace_session_id(&id).unwrap();
        let mut session = crate::session::Session::create(dir, "claude-test", Some(&id), None).unwrap();
        session.write_record(json!({"type":"user","uuid":"u0","message":{"role":"user","content":"before"}}));
        session.write_record(json!({"type":"system","subtype":"compact_boundary","uuid":"b0","content":"Conversation compacted"}));
        session.write_record(json!({"type":"user","uuid":"u1","message":{"role":"user","content":"ship it"}}));
        session.write_record(json!({"type":"assistant","uuid":"a1","message":{"id":"msg_1","role":"assistant","model":"claude-test","content":[{"type":"text","text":"shipped"}]}}));
        session.flush_queue();
        let path = session.path.clone();
        *runtime.session.lock().unwrap() = Some(session);
        let runtime = std::sync::Arc::new(runtime);
        let bound = super::super::Session { cwd: dir.to_path_buf(), session_id: id, interactive: true, model: "claude-test".into(), runtime: std::sync::Arc::downgrade(&runtime) };
        (runtime, bound, path)
    }

    #[test]
    fn a_value_kept_with_the_transcript_comes_back_on_resume_and_id_reads_the_running_sessions_rows() {
        let (_mod_dir, declared) = super::super::tests::module("zz-keep", "export const register = (on) => {\n\
              on('session.start', async ($, e, next) => {\n\
                const held = await $.state.get({ plugin: 'zz-keep', key: 'count' })\n\
                const count = (held.value ?? 0) + 1\n\
                await $.state.set({ plugin: 'zz-keep', key: 'count' }, count, { lasts: 'transcript' })\n\
                await $.state.set({ plugin: 'zz-keep', key: 'scratch' }, count)\n\
                const refused = await $.state.set({ plugin: 'zz-keep', key: 'x' }, 1, { lasts: 'forever' }).catch((error) => error.message)\n\
                const mine = await $.session.messages({ id: await $.session.id() })\n\
                const other = await $.session.messages({ id: 'another' }).catch((error) => error.message)\n\
                $.ui.status(['count ' + count + ' at v' + held.version, mine.map((row) => row.role + ':' + row.text + ':' + row.handle).join(','), other, refused].join(' | '))\n\
                return next(e)\n\
              })\n\
            }\n");
        let dir = std::env::temp_dir().join(format!("claude-mods-kept-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (runtime, session, path) = bound_session(&dir);
        let rt = super::super::tests::rt();
        let kept_once = |count: i64| {
            let wanted = vec![(("zz-keep".to_string(), "count".to_string(), None), json!(count))];
            for _ in 0..100 {
                if let Some(session) = runtime.session.lock().unwrap().as_mut() {
                    session.flush_queue();
                }
                if kept_values(&path) == wanted {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            panic!("the kept row did not land: {:?}", kept_values(&path));
        };
        let first = super::super::Engine::spawn(vec![declared.clone()]).unwrap();
        rt.block_on(first.start(&session));
        kept_once(1);
        assert_eq!(first.statuses(), vec![("zz-keep".to_string(), [
            "count 1 at v0",
            "user:ship it:u1,assistant:shipped:a1",
            "zz-keep: $.session.messages: another is not the running session, the one `id` reads",
            "zz-keep: $.state.set: lasts is \"transcript\" or left out",
        ].join(" | "))]);
        let resumed = super::super::Engine::spawn(vec![declared]).unwrap();
        rt.block_on(resumed.start(&session));
        kept_once(2);
        assert!(resumed.statuses()[0].1.starts_with("count 2 at v1 | "));
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }
}
