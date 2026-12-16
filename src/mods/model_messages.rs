//! Model hooks see a single prompt, with tool definitions before the messages.

use serde_json::{json, Map, Value};

pub(super) const MESSAGES_TAKES: &str =
    "takes messages that are { role, content }, the first and the last a user's, 3.5 MiB at most, with media inline and not by URL or file id";
pub(super) const TOOLS_TAKES: &str = "takes tools that are { name, description, inputSchema }, plain data";
pub(super) const FROM_TAKES: &str = "takes from as { agentId?, upTo? }, and no tools, schema, or thinking with it";

/// 3.5 MiB: what the caller's messages and tools serialize to, together.
const MOST_BYTES: usize = 3_670_016;
const TOOL_NAME_MOST: usize = 64;
const MESSAGE_SEPARATOR: &str = "\n\n";
const TOOLS_END: &str = "[end of tools]\n\n";

fn is_media(block: &Map<String, Value>) -> bool {
    matches!(block.get("type").and_then(Value::as_str), Some("image" | "document"))
}

/// Media sent by reference rather than inline, in a block or a tool
/// result's content.
fn by_reference(block: &Map<String, Value>) -> bool {
    if is_media(block) && matches!(block.get("source").and_then(|source| source.get("type")).and_then(Value::as_str), Some("url" | "file")) {
        return true;
    }
    block.get("content").and_then(Value::as_array).is_some_and(|inner| inner.iter().filter_map(Value::as_object).any(by_reference))
}

fn blocks_of(message: &Value) -> Option<Vec<&Map<String, Value>>> {
    match message.get("content")? {
        Value::String(_) => Some(Vec::new()),
        Value::Array(blocks) => blocks.iter().map(|block| block.as_object().filter(|block| block.get("type").is_some_and(Value::is_string))).collect(),
        _ => None,
    }
}

/// What the caller's messages and tools come to on the wire, in bytes.
fn wire_bytes(messages: &Value, tools: Option<&Value>) -> usize {
    serde_json::to_string(messages).map_or(usize::MAX, |text| text.len()) + tools.and_then(|tools| serde_json::to_string(tools).ok()).map_or(0, |text| text.len())
}

/// Whether `messages` are what `prompt` takes as messages.
pub(super) fn messages_ok(messages: &Value, tools: Option<&Value>) -> bool {
    let Some(list) = messages.as_array().filter(|list| !list.is_empty()) else { return false };
    fn role(message: &Value) -> Option<&str> {
        message.get("role").and_then(Value::as_str)
    }
    let shaped = list.iter().all(|message| {
        message.is_object() && matches!(role(message), Some("user" | "assistant")) && blocks_of(message).is_some_and(|blocks| !blocks.into_iter().any(by_reference))
    });
    shaped && role(&list[0]) == Some("user") && list.last().and_then(role) == Some("user") && wire_bytes(messages, tools) <= MOST_BYTES
}

/// Whether `tools` are `ModelTool`s, plain data within a schema's bounds.
pub(super) fn tools_ok(tools: &Value) -> bool {
    let Some(list) = tools.as_array() else { return false };
    let shaped = list.iter().all(|tool| {
        tool.as_object().is_some_and(|tool| {
            tool.get("name").and_then(Value::as_str).is_some_and(|name| (1..=TOOL_NAME_MOST).contains(&name.len()) && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'))
                && tool.get("description").is_some_and(Value::is_string)
                && tool.get("inputSchema").is_some_and(Value::is_object)
        })
    });
    shaped && super::skill_prompt::bound_problem(tools).is_none()
}

fn tools_of(tools: Option<&Value>) -> &[Value] {
    tools.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
}

fn spell_fields(value: &Value, out: &mut String) {
    match value {
        Value::Object(fields) => {
            for (index, (key, child)) in fields.iter().enumerate() {
                if index != 0 { out.push('\n'); }
                out.push_str(key);
                out.push_str(": ");
                spell_fields(child, out);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                if index != 0 { out.push('\n'); }
                out.push_str(&index.to_string());
                out.push_str(": ");
                spell_fields(child, out);
            }
        }
        Value::String(text) => out.push_str(text),
        _ => out.push_str(&value.to_string()),
    }
}

/// The tools as a hook reads them, ahead of the messages.
pub(super) fn spell_tools(tools: Option<&Value>) -> String {
    let tools = tools_of(tools);
    if tools.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for tool in tools {
        out.push_str("[tool]\n");
        spell_fields(tool, &mut out);
        out.push('\n');
    }
    out.push_str(TOOLS_END);
    out
}

fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks.iter().filter_map(|block| block.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn spell_block(block: &Map<String, Value>) -> String {
    let text = |key: &str| block.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    match block.get("type").and_then(Value::as_str).unwrap_or_default() {
        "text" => text("text"),
        "tool_use" => format!("[tool_use {}] {}", text("name"), block.get("input").map(Value::to_string).unwrap_or_else(|| "{}".into())),
        "tool_result" => format!("[tool_result {}] {}", text("tool_use_id"), result_text(block.get("content"))),
        "document" => {
            let source = block.get("source");
            let data = source.filter(|source| source.get("type").and_then(Value::as_str) == Some("text")).and_then(|source| source.get("data")).and_then(Value::as_str);
            format!("[document] {}", data.map_or_else(|| text("title"), str::to_string))
        }
        "thinking" => format!("[thinking]\n{}", text("thinking")),
        "image" | "redacted_thinking" => String::new(),
        _ => Value::Object(block.clone()).to_string(),
    }
}

fn spell_message(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks.iter().filter_map(Value::as_object).map(spell_block).filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// The call's text as a hook on `model.complete` reads it: the tools'
/// first, then the messages', or the prompt itself.
pub(super) fn spell(tools: Option<&Value>, messages: Option<&Value>, prompt: &str) -> String {
    let body = match messages.and_then(Value::as_array) {
        Some(list) => list.iter().map(spell_message).collect::<Vec<_>>().join(MESSAGE_SEPARATOR),
        None => prompt.to_string(),
    };
    format!("{}{body}", spell_tools(tools))
}

fn mark(control: Option<&Value>) -> Option<Value> {
    control.filter(|control| control.is_object()).map(|_| json!({ "type": "ephemeral" }))
}

/// A block with the fields the model reads; one of no known kind goes as
/// its JSON in a text block. `cache_control` stays as a mark unless
/// `marks` is false.
fn wire_block(block: &Map<String, Value>, marks: bool) -> Value {
    let kind = block.get("type").and_then(Value::as_str).unwrap_or_default();
    let fields: &[&str] = match kind {
        "text" => &["text", "citations"],
        "image" => &["source"],
        "document" => &["source", "title", "context", "citations"],
        "search_result" => &["source", "title", "content", "citations"],
        "tool_use" => &["id", "name", "input"],
        "tool_result" => &["tool_use_id", "content", "is_error"],
        "thinking" => &["thinking", "signature"],
        "redacted_thinking" => &["data"],
        _ => return json!({ "type": "text", "text": Value::Object(block.clone()).to_string() }),
    };
    let mut out = Map::new();
    out.insert("type".into(), json!(kind));
    for field in fields {
        if let Some(value) = block.get(*field) {
            out.insert((*field).into(), value.clone());
        }
    }
    if marks && !matches!(kind, "thinking" | "redacted_thinking") {
        if let Some(control) = mark(block.get("cache_control")) {
            out.insert("cache_control".into(), control);
        }
    }
    Value::Object(out)
}

/// Messages as the request sends them.
pub(super) fn wire_messages(messages: &[Value], marks: bool) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let role = message.get("role").cloned().unwrap_or_else(|| json!("user"));
            let content = match message.get("content") {
                Some(Value::String(text)) => json!([{ "type": "text", "text": text }]),
                Some(Value::Array(blocks)) => Value::Array(blocks.iter().filter_map(Value::as_object).map(|block| wire_block(block, marks)).collect()),
                _ => json!([]),
            };
            json!({ "role": role, "content": content })
        })
        .collect()
}

/// Tools as the request sends them.
pub(super) fn wire_tools(tools: Option<&Value>) -> Vec<Value> {
    tools_of(tools)
        .iter()
        .map(|tool| json!({ "name": tool["name"], "description": tool["description"], "input_schema": tool["inputSchema"] }))
        .collect()
}

/// What goes down once the hooks had the call: the tools while `prompt`
/// still opens with their text, the messages that still open or close what
/// follows, and what lies between as user text (no media). A change inside
/// the one tool result between stays in it. Tools go only while no reply,
/// result or document became user text.
pub(super) struct Settled {
    pub messages: Vec<Value>,
    pub tools: Option<Value>,
}

pub(super) fn settle(prompt: &str, tools: Option<&Value>, messages: &[Value]) -> Settled {
    let tools_text = spell_tools(tools);
    let (mut kept_tools, rest) = match prompt.strip_prefix(tools_text.as_str()) {
        Some(rest) if !tools_text.is_empty() => (tools.cloned(), rest),
        _ => (None, prompt),
    };
    let pieces: Vec<String> = messages.iter().map(spell_message).collect();
    if rest == pieces.join(MESSAGE_SEPARATOR) {
        return Settled { messages: messages.to_vec(), tools: kept_tools };
    }
    let count = pieces.len();
    let opens = |many: usize| {
        let head = pieces[..many].join(MESSAGE_SEPARATOR);
        if many == 0 { String::new() } else { format!("{head}{MESSAGE_SEPARATOR}") }
    };
    let closes = |many: usize| {
        let tail = pieces[count - many..].join(MESSAGE_SEPARATOR);
        if many == 0 { String::new() } else { format!("{MESSAGE_SEPARATOR}{tail}") }
    };
    let mut lead = 0;
    while lead < count && rest.starts_with(&opens(lead + 1)) {
        lead += 1;
    }
    let mut trail = 0;
    while lead + trail < count && rest.ends_with(&closes(trail + 1)) && opens(lead).len() + closes(trail + 1).len() <= rest.len() {
        trail += 1;
    }
    let between = &rest[opens(lead).len()..rest.len() - closes(trail).len()];
    let skipped = &messages[lead..count - trail];
    let mut out: Vec<Value> = messages[..lead].to_vec();
    let lone_result = match skipped {
        [only] => only.get("content").and_then(Value::as_array).filter(|blocks| blocks.len() == 1).and_then(|blocks| blocks[0].as_object()).filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result")),
        _ => None,
    };
    let header = lone_result.map(|block| format!("[tool_result {}] ", block.get("tool_use_id").and_then(Value::as_str).unwrap_or_default()));
    match (lone_result, header.as_deref().and_then(|header| between.strip_prefix(header))) {
        (Some(block), Some(text)) => {
            let mut changed = block.clone();
            changed.insert("content".into(), json!(text));
            out.push(json!({ "role": skipped[0]["role"], "content": [changed] }));
        }
        _ => {
            let read_as_user = skipped.iter().any(|message| {
                message.get("role").and_then(Value::as_str) == Some("assistant")
                    || blocks_of(message).is_some_and(|blocks| blocks.iter().any(|block| matches!(block.get("type").and_then(Value::as_str), Some("tool_result" | "document"))))
            });
            if read_as_user {
                kept_tools = None;
            }
            if !between.is_empty() {
                out.push(json!({ "role": "user", "content": [{ "type": "text", "text": between }] }));
            }
        }
    }
    out.extend(messages[count - trail..].iter().cloned());
    Settled { messages: merged_users(out), tools: kept_tools }
}

/// Neighbouring user messages as one.
fn merged_users(messages: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        let is_user = message.get("role").and_then(Value::as_str) == Some("user");
        if let Some(last) = out.last_mut().filter(|last| is_user && last.get("role").and_then(Value::as_str) == Some("user")) {
            let mut content = wire_messages(std::slice::from_ref(last), true).remove(0)["content"].take();
            let extra = wire_messages(std::slice::from_ref(&message), true).remove(0)["content"].take();
            if let (Some(content), Some(extra)) = (content.as_array_mut(), extra.as_array()) {
                content.extend(extra.iter().cloned());
            }
            last["content"] = content;
            continue;
        }
        out.push(message);
    }
    out
}

/// A reply read from the stream: its blocks in order, the stop reason, the
/// model and the usage the API counted.
#[derive(Default)]
pub(super) struct Reply {
    blocks: Vec<Value>,
    inputs: Vec<String>,
    pub stop_reason: Option<String>,
    pub model: String,
    pub usage: crate::api::Usage,
}

fn usage_of(value: Option<&Value>) -> crate::api::Usage {
    let count = |key: &str| value.and_then(|usage| usage.get(key)).and_then(Value::as_u64).unwrap_or(0);
    crate::api::Usage {
        input_tokens: count("input_tokens"),
        output_tokens: count("output_tokens"),
        cache_creation_input_tokens: count("cache_creation_input_tokens"),
        cache_read_input_tokens: count("cache_read_input_tokens"),
        ..Default::default()
    }
}

impl Reply {
    fn slot(&mut self, index: usize) -> &mut Value {
        while self.blocks.len() <= index {
            self.blocks.push(Value::Null);
            self.inputs.push(String::new());
        }
        &mut self.blocks[index]
    }

    fn opened(&mut self, index: usize, block: Value) {
        *self.slot(index) = block;
    }

    fn text(&mut self, index: usize, key: &str, piece: &str) {
        let slot = self.slot(index);
        let held = slot.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        if let Some(block) = slot.as_object_mut() {
            block.insert(key.into(), json!(held + piece));
        }
    }

    fn input(&mut self, index: usize, piece: &str) {
        self.slot(index);
        self.inputs[index].push_str(piece);
    }

    /// One raw stream event (`$.model.complete` without `from`).
    pub fn take(&mut self, event: &Value) {
        let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                self.usage = usage_of(event.pointer("/message/usage"));
                self.model = event.pointer("/message/model").and_then(Value::as_str).unwrap_or_default().to_string();
            }
            Some("content_block_start") => self.opened(index, event.get("content_block").cloned().unwrap_or_default()),
            Some("content_block_delta") => {
                let delta = event.get("delta").cloned().unwrap_or_default();
                let piece = |key: &str| delta.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => self.text(index, "text", &piece("text")),
                    Some("thinking_delta") => self.text(index, "thinking", &piece("thinking")),
                    Some("signature_delta") => self.text(index, "signature", &piece("signature")),
                    Some("input_json_delta") => self.input(index, &piece("partial_json")),
                    _ => {}
                }
            }
            Some("message_delta") => {
                if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(reason.to_string());
                }
                let usage = usage_of(event.get("usage"));
                self.usage.input_tokens = self.usage.input_tokens.max(usage.input_tokens);
                self.usage.output_tokens = self.usage.output_tokens.max(usage.output_tokens);
                self.usage.cache_creation_input_tokens = self.usage.cache_creation_input_tokens.max(usage.cache_creation_input_tokens);
                self.usage.cache_read_input_tokens = self.usage.cache_read_input_tokens.max(usage.cache_read_input_tokens);
            }
            _ => {}
        }
    }

    /// One typed stream event (`$.model.complete` with `from`).
    pub fn take_typed(&mut self, event: crate::api::StreamEvent) {
        use crate::api::StreamEvent;
        match event {
            StreamEvent::MessageStart { usage, model, .. } => {
                self.usage.input_tokens += usage.input_tokens;
                self.usage.cache_creation_input_tokens += usage.cache_creation_input_tokens;
                self.usage.cache_read_input_tokens += usage.cache_read_input_tokens;
                self.model = model;
            }
            StreamEvent::BlockStart { index, block } => self.opened(index, serde_json::to_value(block).unwrap_or_default()),
            StreamEvent::TextDelta { index, text } => self.text(index, "text", &text),
            StreamEvent::ThinkingDelta { index, thinking, .. } => self.text(index, "thinking", &thinking),
            StreamEvent::SignatureDelta { index, signature } => self.text(index, "signature", &signature),
            StreamEvent::InputJsonDelta { index, partial_json } => self.input(index, &partial_json),
            StreamEvent::MessageDelta { stop_reason, usage, .. } => {
                self.stop_reason = stop_reason.or(self.stop_reason.take());
                self.usage.output_tokens += usage.output_tokens;
            }
            _ => {}
        }
    }

    /// The reply's blocks, less a `tool_use` that `maxTokens` cut short.
    pub fn content(&self) -> Vec<Value> {
        let cut_short = self.stop_reason.as_deref() == Some("max_tokens");
        let mut out = Vec::new();
        for (index, block) in self.blocks.iter().enumerate() {
            let Some(mut block) = block.as_object().cloned() else { continue };
            if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                let typed = &self.inputs[index];
                let input = if typed.is_empty() { Some(block.get("input").cloned().unwrap_or_else(|| json!({}))) } else { serde_json::from_str::<Value>(typed).ok() };
                match input {
                    Some(input) if !(cut_short && index + 1 == self.blocks.len()) => {
                        block.insert("input".into(), input);
                    }
                    _ => continue,
                }
            }
            out.push(Value::Object(block));
        }
        out
    }

    /// The reply's text blocks joined.
    pub fn text_of(content: &[Value]) -> String {
        content.iter().filter(|block| block.get("type").and_then(Value::as_str) == Some("text")).filter_map(|block| block.get("text").and_then(Value::as_str)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Value {
        json!({ "role": "user", "content": [{ "type": "text", "text": text }] })
    }

    #[test]
    fn messages_open_and_close_on_the_user_and_send_media_inline() {
        let ok = json!([user("hi"), { "role": "assistant", "content": [{ "type": "text", "text": "yes" }] }, user("go on")]);
        assert!(messages_ok(&ok, None));
        assert!(!messages_ok(&json!([user("hi"), { "role": "assistant", "content": [] }]), None));
        assert!(!messages_ok(&json!([]), None));
        let by_url = json!([{ "role": "user", "content": [{ "type": "image", "source": { "type": "url", "url": "https://x/y.png" } }] }]);
        assert!(!messages_ok(&by_url, None));
        let nested = json!([{ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t", "content": [{ "type": "document", "source": { "type": "file", "file_id": "f" } }] }] }]);
        assert!(!messages_ok(&nested, None));
        let inline = json!([{ "role": "user", "content": [{ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AA==" } }] }]);
        assert!(messages_ok(&inline, None));
    }

    #[test]
    fn the_size_limit_counts_messages_and_tools_together() {
        let half = "x".repeat(MOST_BYTES / 2);
        let messages = json!([user(&half)]);
        assert!(messages_ok(&messages, None));
        let tools = json!([{ "name": "big", "description": half, "inputSchema": {} }]);
        assert!(!messages_ok(&messages, Some(&tools)));
    }

    #[test]
    fn tools_take_a_name_a_description_and_an_object_schema() {
        assert!(tools_ok(&json!([{ "name": "look_up-2", "description": "d", "inputSchema": { "type": "object" } }])));
        assert!(!tools_ok(&json!([{ "name": "has space", "description": "d", "inputSchema": {} }])));
        assert!(!tools_ok(&json!([{ "name": "x", "description": "d", "inputSchema": [] }])));
        assert!(!tools_ok(&json!({ "name": "x" })));
    }

    #[test]
    fn unknown_blocks_go_as_their_json_and_marks_are_kept_or_dropped() {
        let messages = vec![json!({ "role": "user", "content": [
            { "type": "text", "text": "a", "cache_control": { "type": "ephemeral", "ttl": "1h" }, "extra": 1 },
            { "type": "widget", "id": 3 },
        ] })];
        assert_eq!(
            wire_messages(&messages, true)[0]["content"],
            json!([{ "type": "text", "text": "a", "cache_control": { "type": "ephemeral" } }, { "type": "text", "text": "{\"type\":\"widget\",\"id\":3}" }])
        );
        assert_eq!(wire_messages(&messages, false)[0]["content"][0], json!({ "type": "text", "text": "a" }));
    }

    #[test]
    fn an_untouched_spelling_sends_the_messages_and_tools_as_given() {
        let tools = json!([{ "name": "t", "description": "d", "inputSchema": { "type": "object" } }]);
        let messages = vec![user("one"), json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "u1", "name": "t", "input": {} }] }), user("two")];
        let spelled = spell(Some(&tools), Some(&Value::Array(messages.clone())), "");
        assert!(spelled.starts_with("[tool]\nname: t\ndescription: d\ninputSchema: type: object\n[end of tools]\n\n"));
        let settled = settle(&spelled, Some(&tools), &messages);
        assert_eq!(settled.messages, messages);
        assert_eq!(settled.tools, Some(tools.clone()));
    }

    #[test]
    fn a_rewritten_middle_goes_as_user_text_and_takes_the_tools_with_a_reply() {
        let tools = json!([{ "name": "t", "description": "d", "inputSchema": {} }]);
        let messages = vec![user("one"), json!({ "role": "assistant", "content": [{ "type": "text", "text": "reply" }] }), user("two")];
        let rewritten = format!("{}one\n\nREDACTED\n\ntwo", spell_tools(Some(&tools)));
        let settled = settle(&rewritten, Some(&tools), &messages);
        assert_eq!(settled.tools, None);
        assert_eq!(settled.messages.len(), 1);
        assert_eq!(settled.messages[0]["content"].as_array().unwrap().iter().map(|block| block["text"].as_str().unwrap()).collect::<Vec<_>>(), ["one", "REDACTED", "two"]);
        let without_tools = settle("one\n\nreply\n\ntwo", Some(&tools), &messages);
        assert_eq!(without_tools.tools, None);
        assert_eq!(without_tools.messages, messages);
    }

    #[test]
    fn a_change_inside_the_one_tool_result_stays_in_it() {
        let messages = vec![
            user("one"),
            json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "u1", "name": "t", "input": {} }] }),
            json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "u1", "content": "secret" }] }),
        ];
        let settled = settle("one\n\n[tool_use t] {}\n\n[tool_result u1] [masked]", None, &messages);
        assert_eq!(settled.messages[2]["content"][0], json!({ "type": "tool_result", "tool_use_id": "u1", "content": "[masked]" }));
    }

    #[test]
    fn a_tool_call_cut_short_by_max_tokens_is_left_out() {
        let mut reply = Reply::default();
        for event in [
            json!({ "type": "message_start", "message": { "model": "m", "usage": { "input_tokens": 3 } } }),
            json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "Hi" } }),
            json!({ "type": "content_block_start", "index": 1, "content_block": { "type": "tool_use", "id": "u", "name": "t", "input": {} } }),
            json!({ "type": "content_block_delta", "index": 1, "delta": { "type": "input_json_delta", "partial_json": "{\"q\":" } }),
            json!({ "type": "message_delta", "delta": { "stop_reason": "max_tokens" }, "usage": { "output_tokens": 9 } }),
        ] {
            reply.take(&event);
        }
        assert_eq!(reply.content(), vec![json!({ "type": "text", "text": "Hi" })]);
        let mut whole = Reply::default();
        whole.take(&json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "tool_use", "id": "u", "name": "t", "input": {} } }));
        whole.take(&json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "input_json_delta", "partial_json": "{\"q\":1}" } }));
        whole.take(&json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" } }));
        assert_eq!(whole.content(), vec![json!({ "type": "tool_use", "id": "u", "name": "t", "input": { "q": 1 } })]);
        assert_eq!(Reply::text_of(&whole.content()), "");
    }
}
