//! Turns a frame of the bridge protocol into a change that clients understand.
//! A frame that this module does not know is dropped, so a client never
//! depends on the bridge protocol.

use serde_json::{json, Map, Value};

use crate::http_service::session::sha256_hex;
use crate::util::ValueExt;

/// The longest text of one block, in bytes.
const TEXT_LIMIT: usize = 64 * 1024;
/// The longest string inside the input of a tool call that is only shown.
const FIELD_LIMIT: usize = 16 * 1024;
/// The largest input of one tool call, in serialized bytes.
const INPUT_LIMIT: usize = 256 * 1024;

#[derive(Debug, PartialEq)]
pub enum Change {
    Message(Message),
    Reset,
    Approval(Approval),
    ApprovalClosed(String),
    TurnEnd(Value),
    Title(String),
    Facts { model: Option<String>, permission_mode: Option<String> },
}

#[derive(Debug, PartialEq)]
pub struct Message {
    pub id: String,
    pub role: &'static str,
    pub parent: Option<String>,
    pub historical: bool,
    pub blocks: Vec<Block>,
}

/// One block with the key that identifies it. The live copy of a message and
/// its copy in the history have different ids but the same block keys.
#[derive(Debug, PartialEq)]
pub struct Block {
    pub key: String,
    /// The key names the text alone, and a person can write one text twice.
    pub repeats: bool,
    pub value: Value,
}

impl Block {
    fn once(key: String, value: Value) -> Block {
        Block { key, repeats: false, value }
    }

    /// A text without an id of its own that both copies of a message share.
    fn text(role: &str, text: &str) -> Block {
        Block { key: text_key(role, text), repeats: true, value: text_block(text) }
    }
}

/// The key covers the part that is shown, because a computer may send a long
/// text whole the first time and shortened in its history.
pub fn text_key(role: &str, text: &str) -> String {
    format!("{role}:{}", sha256_hex(cut(text.trim(), TEXT_LIMIT).0))
}

/// Shortens the texts of a frame that would be cut here anyway. A text stays
/// just over the limit, so that it is still marked as cut.
pub fn shorten(frame: &Value) -> Value {
    clip(frame, TEXT_LIMIT + 4).0
}

#[derive(Clone, Debug, PartialEq)]
pub struct Approval {
    pub request_id: String,
    pub kind: &'static str,
    pub tool: String,
    /// The input exactly as the session asked for it.
    pub input: Value,
    /// The rules that "allow for this session" adds, each for the session only.
    pub session_rules: Vec<Value>,
    pub shown: Value,
}

pub fn read(frame: &Value) -> Option<Change> {
    match frame.str_at("type")? {
        "user" => user(frame).map(Change::Message),
        "assistant" => assistant(frame).map(Change::Message),
        "system" => system(frame),
        "result" => Some(Change::TurnEnd(turn_end(frame))),
        "conversation_reset" => Some(Change::Reset),
        "control_request" => approval(frame).map(Change::Approval),
        "control_cancel_request" => frame.non_empty_str("request_id").map(|id| Change::ApprovalClosed(id.to_string())),
        _ => None,
    }
}

/// Cuts a text at a character boundary. The flag tells whether it was cut.
pub fn cut(text: &str, limit: usize) -> (&str, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    (&text[..text.floor_char_boundary(limit)], true)
}

fn text_block(text: &str) -> Value {
    let (text, truncated) = cut(text, TEXT_LIMIT);
    let mut block = json!({"type": "text", "text": text});
    if truncated {
        block["truncated"] = json!(true);
    }
    block
}

fn between<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let rest = &text[text.find(open)? + open.len()..];
    Some(&rest[..rest.find(close)?])
}

fn without_reminders(text: &str) -> String {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        let Some(length) = rest[start..].find(CLOSE) else { break };
        out.push_str(&rest[..start]);
        rest = &rest[start + length + CLOSE.len()..];
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// What the program writes as a user row when a person stops a turn.
const INTERRUPTED: [&str; 2] = ["[Request interrupted by user]", "[Request interrupted by user for tool use]"];

/// The text of a user row as a person reads it, with its role. A row that the
/// program wrote for the model alone gives nothing.
fn user_text(text: &str) -> Option<(&'static str, String)> {
    let trimmed = text.trim_start();
    if trimmed.starts_with("<local-command-caveat>") || trimmed.starts_with("<task-notification>") {
        return None;
    }
    if INTERRUPTED.contains(&trimmed.trim_end()) {
        return Some(("system", "Interrupted by user".to_string()));
    }
    if let Some(name) = between(trimmed, "<command-name>", "</command-name>") {
        let args = between(trimmed, "<command-args>", "</command-args>").unwrap_or_default();
        return Some(("user", format!("{name} {args}").trim_end().to_string()));
    }
    if let Some(output) = between(trimmed, "<local-command-stdout>", "</local-command-stdout>") {
        return (!output.trim().is_empty()).then(|| ("system", output.to_string()));
    }
    let shown = without_reminders(text);
    (!shown.is_empty()).then_some(("user", shown))
}

fn frame_id(frame: &Value) -> String {
    frame.non_empty_str("uuid").map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

fn message(frame: &Value, id: String, role: &'static str, blocks: Vec<Block>) -> Option<Message> {
    (!blocks.is_empty()).then(|| Message {
        id,
        role,
        parent: frame.non_empty_str("parent_tool_use_id").map(str::to_string),
        historical: frame.bool_at("historical") == Some(true),
        blocks,
    })
}

fn user(frame: &Value) -> Option<Message> {
    if frame.bool_at("isSynthetic") == Some(true) || frame.bool_at("isMeta") == Some(true) {
        return None;
    }
    let content = frame.pointer("/message/content")?;
    let read: Vec<(&'static str, Block)> = match content {
        Value::String(text) => user_block(text).into_iter().collect(),
        Value::Array(parts) => parts.iter().filter_map(user_part).collect(),
        _ => Vec::new(),
    };
    let role = if read.iter().any(|(role, _)| *role == "system") { "system" } else { "user" };
    message(frame, frame_id(frame), role, read.into_iter().map(|(_, block)| block).collect())
}

fn user_block(text: &str) -> Option<(&'static str, Block)> {
    user_text(text).map(|(role, text)| (role, Block::text(role, &text)))
}

fn user_part(part: &Value) -> Option<(&'static str, Block)> {
    match part.str_at("type")? {
        "text" => user_block(part.str_at("text")?),
        "tool_result" => tool_result(part).map(|block| ("user", block)),
        "image" => Some(("user", Block::text("user", "[image]"))),
        _ => None,
    }
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| match part.str_at("type") {
                Some("text") => part.str_at("text").map(str::to_string),
                Some("image") => Some("[image]".to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn tool_result(part: &Value) -> Option<Block> {
    let id = part.non_empty_str("tool_use_id")?;
    let text = without_reminders(&result_text(part.get("content").unwrap_or(&Value::Null)));
    let (shown, truncated) = cut(&text, TEXT_LIMIT);
    let value = json!({
        "type": "tool_result",
        "tool_use_id": id,
        "text": shown,
        "is_error": part.bool_at("is_error") == Some(true),
        "truncated": truncated,
    });
    Some(Block::once(format!("result:{id}"), value))
}

/// Shortens the long strings of an input. The flag tells whether it changed.
fn clip(value: &Value, limit: usize) -> (Value, bool) {
    match value {
        Value::String(text) => {
            let (text, truncated) = cut(text, limit);
            (json!(text), truncated)
        }
        Value::Array(items) => {
            let clipped: Vec<(Value, bool)> = items.iter().map(|item| clip(item, limit)).collect();
            let truncated = clipped.iter().any(|(_, truncated)| *truncated);
            (clipped.into_iter().map(|(item, _)| item).collect(), truncated)
        }
        Value::Object(fields) => {
            let mut truncated = false;
            let fields: Map<String, Value> = fields
                .iter()
                .map(|(key, item)| {
                    let (item, cut) = clip(item, limit);
                    truncated |= cut;
                    (key.clone(), item)
                })
                .collect();
            (Value::Object(fields), truncated)
        }
        other => (other.clone(), false),
    }
}

fn shown_input(input: &Value, field_limit: usize) -> (Value, bool) {
    let (shown, truncated) = clip(input, field_limit);
    if shown.to_string().len() > INPUT_LIMIT {
        return (json!({}), true);
    }
    (shown, truncated)
}

fn assistant(frame: &Value) -> Option<Message> {
    let id = frame_id(frame);
    let parts = frame.pointer("/message/content")?.as_array()?;
    if let Some(run) = frame.obj_at("local_command_run") {
        return command_run(frame, id, run, parts);
    }
    let message_id = frame.pointer("/message/id").and_then(Value::as_str).unwrap_or(&id);
    let blocks = parts.iter().filter_map(|part| reply_part(part, message_id)).collect();
    message(frame, id.clone(), "assistant", blocks)
}

fn reply_part(part: &Value, message_id: &str) -> Option<Block> {
    match part.str_at("type")? {
        "text" => {
            let text = part.str_at("text").filter(|text| !text.trim().is_empty())?;
            Some(Block::once(format!("text:{message_id}:{}", sha256_hex(cut(text, TEXT_LIMIT).0)), text_block(text)))
        }
        "tool_use" => tool_call(part),
        _ => None,
    }
}

fn tool_call(part: &Value) -> Option<Block> {
    let id = part.non_empty_str("id")?;
    let (input, truncated) = shown_input(part.get("input").unwrap_or(&Value::Null), FIELD_LIMIT);
    let value = json!({
        "type": "tool_use",
        "id": id,
        "name": part.str_at("name").unwrap_or_default(),
        "input": input,
        "truncated": truncated,
    });
    Some(Block::once(format!("call:{id}"), value))
}

/// A command that the session answered itself, without the model. The history
/// holds the command and its output as two user rows.
fn command_run(frame: &Value, id: String, run: &Map<String, Value>, parts: &[Value]) -> Option<Message> {
    let field = |key: &str| run.get(key).and_then(Value::as_str).unwrap_or_default();
    let command = format!("/{} {}", field("command"), field("args"));
    let mut blocks = vec![Block::text("user", command.trim_end())];
    blocks.extend(parts.iter().filter_map(|part| part.non_empty_str("text")).map(|text| Block::text("system", text)));
    message(frame, id, "system", blocks)
}

fn system(frame: &Value) -> Option<Change> {
    let text = |key: &str| frame.non_empty_str(key).map(str::to_string);
    match frame.str_at("subtype")? {
        "init" => Some(Change::Facts { model: text("model"), permission_mode: text("permissionMode") }),
        "status" => Some(Change::Facts { model: None, permission_mode: text("permissionMode") }),
        "session_title_changed" => text("title").map(Change::Title),
        "informational" => {
            let id = frame_id(frame);
            let blocks = vec![Block::once(format!("notice:{id}"), text_block(&text("content")?))];
            message(frame, id, "system", blocks).map(Change::Message)
        }
        _ => None,
    }
}

fn turn_end(frame: &Value) -> Value {
    let is_error = frame.bool_at("is_error") == Some(true);
    let mut end = json!({"is_error": is_error});
    if let Some(text) = frame.non_empty_str("result").filter(|_| is_error) {
        end["text"] = json!(cut(text, TEXT_LIMIT).0);
    }
    end
}

fn approval_kind(tool: &str) -> &'static str {
    match tool {
        "AskUserQuestion" => "question",
        "ExitPlanMode" => "plan",
        _ => "tool",
    }
}

/// The rules that the session suggests, kept to this session: a client cannot
/// write a permanent rule into a settings file.
fn session_rules(request: &Map<String, Value>) -> Vec<Value> {
    if request.get("suppress_always_allow_rule") == Some(&Value::Bool(true)) {
        return Vec::new();
    }
    let suggested = request.get("permission_suggestions").and_then(Value::as_array);
    suggested
        .into_iter()
        .flatten()
        .filter(|rule| rule.is_object())
        .map(|rule| {
            let mut rule = rule.clone();
            rule["destination"] = json!("session");
            rule
        })
        .collect()
}

fn approval(frame: &Value) -> Option<Approval> {
    let request = frame.obj_at("request")?;
    let text = |key: &str| request.get(key).and_then(Value::as_str).filter(|text| !text.is_empty());
    if text("subtype") != Some("can_use_tool") {
        return None;
    }
    let request_id = frame.non_empty_str("request_id")?.to_string();
    let tool = text("tool_name")?.to_string();
    let kind = approval_kind(&tool);
    let input = request.get("input").cloned().unwrap_or(Value::Null);
    let session_rules = if kind == "tool" { session_rules(request) } else { Vec::new() };
    // The person decides on what is shown, so a cut input says that it is cut.
    let (shown, truncated) = shown_input(&input, TEXT_LIMIT);
    let shown = json!({
        "request_id": request_id,
        "kind": kind,
        "tool": tool,
        "title": text("display_name").unwrap_or(&tool),
        "description": text("description").unwrap_or_default(),
        "path": text("blocked_path"),
        "input": shown,
        "input_truncated": truncated,
        "can_allow_session": !session_rules.is_empty(),
    });
    Some(Approval { request_id, kind, tool, input, session_rules, shown })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message_of(frame: Value) -> Message {
        match read(&frame) {
            Some(Change::Message(message)) => message,
            other => panic!("{frame} gives {other:?}"),
        }
    }

    #[test]
    fn a_reply_keeps_its_text_and_tool_calls_and_drops_its_thinking() {
        let message = message_of(json!({
            "type": "assistant", "uuid": "u1", "parent_tool_use_id": "toolu_parent",
            "message": {"id": "msg_1", "content": [
                {"type": "thinking", "thinking": "secret"},
                {"type": "text", "text": "Hello"},
                {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}},
            ]},
        }));
        assert_eq!((message.id.as_str(), message.role, message.parent.as_deref()), ("u1", "assistant", Some("toolu_parent")));
        let values: Vec<&Value> = message.blocks.iter().map(|block| &block.value).collect();
        assert_eq!(values, [
            &json!({"type": "text", "text": "Hello"}),
            &json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}, "truncated": false}),
        ]);
    }

    // The same reply arrives live and again from the history of the session.
    #[test]
    fn the_live_and_the_stored_copy_of_a_reply_have_the_same_block_keys() {
        let keys = |uuid: &str, content: Value| -> Vec<String> {
            message_of(json!({"type": "assistant", "uuid": uuid, "message": {"id": "msg_1", "content": content}}))
                .blocks.into_iter().map(|block| block.key).collect()
        };
        let (text, call) = (json!({"type": "text", "text": "Hi"}), json!({"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {}}));
        let live = keys("live", json!([text, call]));
        let stored = [keys("row-1", json!([text])), keys("row-2", json!([call]))].concat();
        assert_eq!(live, stored);
        assert_ne!(live, keys("live", json!([{"type": "text", "text": "Other"}, call])));
    }

    #[test]
    fn a_local_command_and_its_history_rows_have_the_same_block_keys() {
        let keys = |frame: Value| -> Vec<String> { message_of(frame).blocks.into_iter().map(|block| block.key).collect() };
        let live = keys(json!({
            "type": "assistant", "uuid": "live", "local_command_run": {"command": "model", "args": "opus"},
            "message": {"id": "x", "content": [{"type": "text", "text": "Set model to Opus"}]},
        }));
        let row = |content: &str| keys(json!({"type": "user", "uuid": "row", "message": {"content": content}}));
        let stored = [
            row("<command-name>/model</command-name>\n            <command-message>model</command-message>\n            <command-args>opus</command-args>"),
            row("<local-command-stdout>Set model to Opus</local-command-stdout>"),
        ];
        assert_eq!(live, stored.concat());
    }

    #[test]
    fn text_written_for_the_model_alone_is_not_shown() {
        let user = |content: Value| read(&json!({"type": "user", "uuid": "u", "message": {"role": "user", "content": content}}));
        assert_eq!(user(json!("<local-command-caveat>x</local-command-caveat>")), None);
        assert_eq!(user(json!("<system-reminder>\nrules\n</system-reminder>")), None);
        assert_eq!(user(json!("<task-notification>done</task-notification>")), None);
        assert_eq!(read(&json!({"type": "user", "uuid": "u", "isSynthetic": true, "message": {"content": "x"}})), None);
        let shown = |content: &str| {
            let message = message_of(json!({"type": "user", "uuid": "u", "message": {"content": content}}));
            (message.role, message.blocks[0].value["text"].as_str().unwrap().to_string())
        };
        assert_eq!(shown("hello <system-reminder>a</system-reminder>"), ("user", "hello".into()));
        assert_eq!(shown("<command-name>/model</command-name>\n<command-message>model</command-message>\n<command-args>opus</command-args>"), ("user", "/model opus".into()));
        assert_eq!(shown("<local-command-stdout>Set</local-command-stdout>"), ("system", "Set".into()));
    }

    // The person did not write this row: the program did, when they pressed Stop.
    #[test]
    fn a_stopped_turn_in_the_history_is_not_a_message_of_the_person() {
        let result = json!({"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true, "content": "stopped"});
        for content in [
            json!("[Request interrupted by user]"),
            json!([{"type": "text", "text": "[Request interrupted by user for tool use]"}]),
            json!([result, {"type": "text", "text": "[Request interrupted by user]"}]),
        ] {
            let message = message_of(json!({"type": "user", "uuid": "u", "message": {"role": "user", "content": content}}));
            assert_eq!((message.role, message.blocks.last().unwrap().value["text"].as_str()), ("system", Some("Interrupted by user")), "{content}");
        }
        let quoted = message_of(json!({"type": "user", "uuid": "u", "message": {"content": "What does [Request interrupted by user] mean?"}}));
        assert_eq!(quoted.role, "user");
    }

    #[test]
    fn a_long_tool_result_is_cut_at_a_character_and_says_so() {
        let long = "ş".repeat(TEXT_LIMIT);
        let message = message_of(json!({"type": "user", "uuid": "u", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true, "content": [{"type": "text", "text": long}, {"type": "image", "source": {"data": "AAAA"}}]},
        ]}}));
        let block = &message.blocks[0].value;
        assert_eq!((block["is_error"].as_bool(), block["truncated"].as_bool()), (Some(true), Some(true)));
        let text = block["text"].as_str().unwrap();
        assert!(text.len() <= TEXT_LIMIT && text.chars().all(|ch| ch == 'ş'), "{}", text.len());
    }

    fn asked(tool: &str, extra: Value) -> Approval {
        let mut request = json!({"subtype": "can_use_tool", "tool_name": tool, "display_name": tool, "input": {"command": "rm x"}});
        for (key, value) in extra.as_object().unwrap() {
            request[key] = value.clone();
        }
        match read(&json!({"type": "control_request", "request_id": "r1", "request": request})) {
            Some(Change::Approval(approval)) => approval,
            other => panic!("{other:?}"),
        }
    }

    // Plan: "allow for this session" never writes a permanent rule.
    #[test]
    fn suggested_rules_are_kept_to_the_session() {
        let rules = json!([{"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "rm x"}], "behavior": "allow", "destination": "localSettings"}, "junk"]);
        let approval = asked("Bash", json!({"permission_suggestions": rules}));
        assert_eq!(approval.session_rules.len(), 1);
        assert_eq!(approval.session_rules[0]["destination"], "session");
        assert_eq!(approval.shown["can_allow_session"], true);
        let once = asked("Bash", json!({"permission_suggestions": rules, "suppress_always_allow_rule": true}));
        assert_eq!((once.session_rules.len(), once.shown["can_allow_session"].as_bool()), (0, Some(false)));
        assert_eq!(asked("AskUserQuestion", json!({"permission_suggestions": rules})).shown["can_allow_session"], false);
        assert_eq!(asked("ExitPlanMode", json!({})).kind, "plan");
    }

    #[test]
    fn a_cut_approval_input_is_marked_and_the_original_is_kept() {
        let command = "a".repeat(INPUT_LIMIT * 2);
        let approval = asked("Bash", json!({"input": {"command": command}}));
        assert_eq!(approval.shown["input_truncated"], true);
        assert_eq!(approval.shown["input"]["command"].as_str().unwrap().len(), TEXT_LIMIT);
        assert_eq!(approval.input["command"], command);
    }

    #[test]
    fn frames_that_clients_do_not_know_are_dropped() {
        for frame in [
            json!({"type": "rate_limit_event"}),
            json!({"type": "active_goal"}),
            json!({"type": "system", "subtype": "background_tasks_changed"}),
            json!({"type": "control_request", "request_id": "r", "request": {"subtype": "request_user_dialog"}}),
            json!({"type": "control_request", "request": {"subtype": "can_use_tool", "tool_name": "Bash"}}),
            json!({"type": "assistant", "message": {"content": "text"}}),
            json!({"type": 3}),
            json!([]),
            Value::Null,
        ] {
            assert_eq!(read(&frame), None, "{frame}");
        }
    }
}
