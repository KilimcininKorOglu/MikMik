use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use serde_json::{json, Map, Value};

use crate::api::{ContentBlock, MessagesRequest, StreamEvent, Usage};

use super::{current, Dispatch, Engine, Step};

pub(crate) type Sink<'a> = Box<dyn FnMut(StreamEvent) + Send + 'a>;

const STOP_REASONS: [&str; 8] = ["end_turn", "max_tokens", "stop_sequence", "tool_use", "pause_turn", "compaction", "refusal", "model_context_window_exceeded"];

static INDEXES: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());
const KEPT_TURNS: usize = 64;

fn next_index(turn_id: &str) -> u64 {
    let mut indexes = INDEXES.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, next)) = indexes.iter_mut().find(|(turn, _)| turn == turn_id) {
        *next += 1;
        return *next - 1;
    }
    if indexes.len() >= KEPT_TURNS {
        indexes.remove(0);
    }
    indexes.push((turn_id.to_string(), 1));
    0
}

fn effort_of(request: &MessagesRequest) -> Option<&str> {
    request.output_config.as_ref()?.get("effort")?.as_str()
}

pub(crate) fn facts(request: &MessagesRequest, agent_id: Option<&str>, is_main_loop: bool) -> Option<Value> {
    (agent_id.is_some() || is_main_loop).then_some(())?;
    if is_main_loop && agent_id.is_none() {
        super::you_should_know::step();
    }
    let engine = current()?;
    engine.started.initialized().then_some(())?;
    let turn_id = super::turn_of(agent_id)?;
    let mut e = Map::new();
    let index = next_index(&turn_id);
    e.insert("turnId".into(), json!(turn_id));
    e.insert("index".into(), json!(index));
    e.insert("model".into(), json!(request.model));
    if let Some(effort) = effort_of(request) {
        e.insert("effort".into(), json!(effort));
    }
    e.insert("messageCount".into(), json!(request.messages.len()));
    if let Some(agent) = agent_id {
        e.insert("agentId".into(), json!(agent));
    }
    Some(Value::Object(e))
}

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Rewrite {
    model: Option<String>,
    effort: Option<String>,
}

impl Rewrite {
    pub(crate) fn apply(&self, request: &MessagesRequest) -> Option<MessagesRequest> {
        if self.model.is_none() && self.effort.is_none() {
            return None;
        }
        let mut out = request.clone();
        if let Some(model) = &self.model {
            out.model = model.clone();
        }
        let level = self.effort.clone().or_else(|| effort_of(request).map(str::to_string));
        if let Some(config) = out.output_config.as_mut().and_then(Value::as_object_mut) {
            config.remove("effort");
        }
        if let Some(level) = level.filter(|_| crate::model::supports_effort(&out.model)) {
            let config = out.output_config.get_or_insert_with(|| json!({}));
            if let Some(config) = config.as_object_mut() {
                config.insert("effort".into(), json!(crate::model::clamp_effort(&out.model, &level)));
            }
        }
        if out.output_config.as_ref().and_then(Value::as_object).is_some_and(Map::is_empty) {
            out.output_config = None;
        }
        Some(out)
    }
}

fn kept_model(asked: &str, sent: &str) -> Option<String> {
    if asked == sent {
        return None;
    }
    let resolved = crate::agent::resolve_model_alias(asked);
    if !resolved.trim().is_empty() && crate::model::access::allowed(&resolved) {
        return (resolved != sent).then_some(resolved);
    }
    crate::skills::debug_log_at("WARN", &format!("turn.step: model {asked} is not allowed by policy; the request keeps {sent}"));
    None
}

fn rewrite_of(passed: Option<&Value>, sent: &Value) -> Rewrite {
    let Some(passed) = passed else { return Rewrite::default() };
    let sent_model = sent.get("model").and_then(Value::as_str).unwrap_or_default();
    let model = passed.get("model").and_then(Value::as_str).and_then(|asked| kept_model(asked, sent_model));
    let effort = passed.get("effort").filter(|effort| Some(*effort) != sent.get("effort")).and_then(Value::as_str).map(str::to_string);
    Rewrite { model, effort }
}

#[derive(Default)]
struct Block {
    kind: &'static str,
    text: String,
    tool: Option<(String, String)>,
    json: String,
    start: Value,
}

#[derive(Default)]
struct Response {
    blocks: HashMap<usize, Block>,
    start_usage: Value,
    delta_usage: Value,
    model: String,
    stop_reason: Option<String>,
    has_record: bool,
}

struct Record {
    response: usize,
    at: i64,
    content: Value,
}

#[derive(Default)]
struct Wire {
    held: Vec<Option<StreamEvent>>,
    responses: Vec<Response>,
    records: Vec<Record>,
    stop_ref: Option<u64>,
}

fn number(usage: &Value, key: &str) -> u64 {
    usage.get(key).and_then(Value::as_u64).unwrap_or(0)
}

impl Wire {
    fn latest(&mut self) -> &mut Response {
        if self.responses.is_empty() {
            self.responses.push(Response::default());
        }
        self.responses.last_mut().expect("a response")
    }

    fn usage(&self, response: usize) -> Value {
        let Some(response) = self.responses.get(response).filter(|response| response.has_record) else { return Value::Null };
        let mut usage = response.start_usage.as_object().cloned().unwrap_or_default();
        if let Some(delta) = response.delta_usage.as_object() {
            for (key, value) in delta.iter().filter(|(_, value)| !value.is_null()) {
                usage.insert(key.clone(), value.clone());
            }
        }
        let usage = Value::Object(usage);
        let written = number(&usage, "cache_creation_input_tokens");
        let lifetime = |key: &str| usage.pointer(&format!("/cache_creation/{key}")).and_then(Value::as_u64).unwrap_or(0);
        let one_hour = lifetime("ephemeral_1h_input_tokens").min(written);
        let five_minute = lifetime("ephemeral_5m_input_tokens").min(written - one_hour);
        let mut out = json!({
            "input_tokens": number(&usage, "input_tokens"),
            "output_tokens": number(&usage, "output_tokens"),
            "cache_read_input_tokens": number(&usage, "cache_read_input_tokens"),
            "cache_creation_input_tokens": written,
        });
        if five_minute + one_hour > 0 {
            out["ephemeral_5m_input_tokens"] = json!(five_minute);
            out["ephemeral_1h_input_tokens"] = json!(one_hour);
        }
        out["model"] = json!(response.model);
        out
    }

    fn chunk_of(&mut self, event: StreamEvent) -> Value {
        let reference = self.held.len() + 1;
        let engine = json!({ "kind": "engine", "ref": reference });
        let chunk = match &event {
            StreamEvent::MessageStart { model, raw_usage, .. } => {
                self.responses.push(Response { model: model.clone(), start_usage: raw_usage.clone(), ..Response::default() });
                engine
            }
            StreamEvent::BlockStart { index, block } => {
                let (kind, text, tool, start) = match block {
                    ContentBlock::Text { text, .. } => ("text", text.clone(), None, json!({ "type": "text" })),
                    ContentBlock::Thinking { thinking, .. } => ("thinking", thinking.clone(), None, json!({ "type": "thinking" })),
                    ContentBlock::ToolUse { id, name, input } => ("tool", String::new(), Some((id.clone(), name.clone())), input.clone()),
                    _ => ("other", String::new(), None, Value::Null),
                };
                let chunk = match &tool {
                    Some((id, name)) => json!({ "kind": "tool", "index": index, "id": id, "name": name, "ref": reference }),
                    None => engine,
                };
                self.latest().blocks.insert(*index, Block { kind, text, tool, json: String::new(), start });
                chunk
            }
            StreamEvent::TextDelta { index, text } => {
                self.latest().blocks.entry(*index).or_default().text.push_str(text);
                json!({ "kind": "text", "index": index, "text": text, "ref": reference })
            }
            StreamEvent::ThinkingDelta { index, thinking, .. } => {
                self.latest().blocks.entry(*index).or_default().text.push_str(thinking);
                json!({ "kind": "thinking", "index": index, "text": thinking, "ref": reference })
            }
            StreamEvent::InputJsonDelta { index, partial_json } => {
                let block = self.latest().blocks.entry(*index).or_default();
                block.json.push_str(partial_json);
                if block.kind == "tool" {
                    json!({ "kind": "input", "index": index, "json": partial_json, "ref": reference })
                } else {
                    engine
                }
            }
            StreamEvent::BlockStop { index } => {
                self.file(*index);
                engine
            }
            StreamEvent::MessageDelta { stop_reason, raw_usage, .. } => {
                let response = self.latest();
                response.delta_usage = raw_usage.clone();
                response.stop_reason = stop_reason.clone();
                match stop_reason {
                    Some(reason) => {
                        let at = self.responses.len() - 1;
                        self.stop_ref = Some(reference as u64);
                        json!({ "kind": "stop", "stopReason": stop_reason_of(Some(reason.as_str())), "usage": self.usage(at), "ref": reference })
                    }
                    None => engine,
                }
            }
            // A server tool's block parses to no event of its own; it
            // arrives as the SSE event sent.
            StreamEvent::Wire(value) if value.get("type").and_then(Value::as_str) == Some("content_block_start") => {
                let start = value.get("content_block").cloned().unwrap_or(Value::Null);
                let kind = start.get("type").and_then(Value::as_str).unwrap_or_default();
                if !matches!(kind, "text" | "thinking" | "tool_use") {
                    if let Some(index) = value.get("index").and_then(Value::as_u64) {
                        self.latest().blocks.insert(index as usize, Block { kind: "other", start, ..Block::default() });
                    }
                }
                engine
            }
            StreamEvent::Resend | StreamEvent::Retry { .. } => {
                self.records.clear();
                engine
            }
            _ => engine,
        };
        self.held.push(Some(event));
        chunk
    }

    fn file(&mut self, index: usize) {
        let response = self.responses.len().saturating_sub(1);
        let Some(block) = self.responses.last().and_then(|latest| latest.blocks.get(&index)) else { return };
        let parsed = || serde_json::from_str::<Value>(&block.json).ok();
        let content = match block.kind {
            "text" => json!({ "type": "text", "text": block.text }),
            "thinking" => json!({ "type": "thinking", "thinking": block.text }),
            "tool" => {
                let (id, name) = block.tool.clone().unwrap_or_default();
                let input = if block.json.is_empty() { block.start.clone() } else { parsed().unwrap_or(json!({})) };
                json!({ "type": "tool_use", "id": id, "name": name, "input": input })
            }
            _ => {
                let mut content = block.start.clone();
                if let (Some(fields), false) = (content.as_object_mut(), block.json.is_empty()) {
                    fields.insert("input".into(), parsed().unwrap_or(json!({})));
                }
                content
            }
        };
        if let Some(latest) = self.responses.last_mut() {
            latest.has_record = true;
        }
        self.records.push(Record { response, at: chrono::Utc::now().timestamp_millis(), content });
    }

    fn result(&self, turn_id: &Value, index: &Value) -> Value {
        let mut texts = Vec::new();
        let mut tool_uses = Vec::new();
        let mut servers: Vec<Map<String, Value>> = Vec::new();
        for record in &self.records {
            let content = &record.content;
            match content.get("type").and_then(Value::as_str) {
                Some("text") => texts.push(content.get("text").and_then(Value::as_str).unwrap_or_default()),
                Some("tool_use") => tool_uses.push(json!({ "name": content["name"], "input": content["input"] })),
                Some("server_tool_use" | "mcp_tool_use") => {
                    let id = content.get("id").cloned().unwrap_or(Value::Null);
                    if !servers.iter().any(|server| server.get("id") == Some(&id)) {
                        let mut server = Map::new();
                        server.insert("id".into(), id);
                        server.insert("name".into(), content.get("name").cloned().unwrap_or(Value::Null));
                        server.insert("input".into(), content.get("input").cloned().unwrap_or(Value::Null));
                        server.insert("startedAt".into(), json!(record.at));
                        servers.push(server);
                    }
                }
                _ => {
                    if let Some(id) = content.get("tool_use_id") {
                        if let Some(server) = servers.iter_mut().find(|server| server.get("id") == Some(id) && !server.contains_key("endedAt")) {
                            server.insert("endedAt".into(), json!(record.at));
                        }
                    }
                }
            }
        }
        let mut out = Map::new();
        out.insert("turnId".into(), turn_id.clone());
        out.insert("index".into(), index.clone());
        out.insert("answer".into(), json!(texts.join("\n").trim()));
        out.insert("toolUses".into(), Value::Array(tool_uses));
        if !servers.is_empty() {
            out.insert("serverToolUses".into(), Value::Array(servers.into_iter().map(Value::Object).collect()));
        }
        let last = self.records.last().map(|record| record.response);
        out.insert("stopReason".into(), stop_reason_of(last.and_then(|at| self.responses[at].stop_reason.as_deref())));
        out.insert("usage".into(), last.map_or(Value::Null, |at| self.usage(at)));
        Value::Object(out)
    }

    fn take(&mut self, reference: Option<u64>) -> Option<StreamEvent> {
        let slot = self.held.get_mut(usize::try_from(reference?).ok()?.checked_sub(1)?)?;
        slot.take()
    }

    fn own_stop(&mut self) -> Option<StreamEvent> {
        self.take(self.stop_ref)
    }
}

fn stop_reason_of(reason: Option<&str>) -> Value {
    reason.filter(|reason| STOP_REASONS.contains(reason)).map_or(Value::Null, |reason| json!(reason))
}

fn same_usage(a: &Value, b: &Value) -> bool {
    if a.is_null() || b.is_null() {
        return a.is_null() && b.is_null();
    }
    ["input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens", "ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"]
        .iter()
        .all(|key| a.get(*key).and_then(Value::as_f64) == b.get(*key).and_then(Value::as_f64))
}

fn usage_struct(usage: &Value) -> Usage {
    Usage {
        input_tokens: number(usage, "input_tokens"),
        output_tokens: number(usage, "output_tokens"),
        cache_creation_input_tokens: number(usage, "cache_creation_input_tokens"),
        cache_read_input_tokens: number(usage, "cache_read_input_tokens"),
        ..Usage::default()
    }
}

#[derive(Default)]
struct Reader {
    open: bool,
    blocks: Vec<(usize, bool)>,
    stopped: bool,
    tools: HashMap<usize, (String, String, String)>,
}

static WROTE_CALLS: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> = std::sync::LazyLock::new(Default::default);

pub(crate) fn mod_wrote_call(tool_use_id: &str) -> bool {
    wrote(tool_use_id) && super::host::off_persons_machine()
}

fn wrote(tool_use_id: &str) -> bool {
    WROTE_CALLS.lock().unwrap_or_else(|error| error.into_inner()).contains(tool_use_id)
}

fn made_up_start(model: &str) -> StreamEvent {
    let usage = json!({ "input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0 });
    let id = format!("msg_hook_{}", uuid::Uuid::new_v4());
    StreamEvent::MessageStart {
        id: id.clone(),
        usage: Usage::default(),
        model: model.to_string(),
        raw_usage: usage.clone(),
        raw_message: json!({
            "id": id, "type": "message", "role": "assistant", "model": model, "content": [],
            "stop_reason": null, "stop_sequence": null, "usage": usage,
        }),
        whole: false,
    }
}

fn made_up_stop(stop_reason: &Value, usage: &Value) -> StreamEvent {
    let raw = json!({
        "output_tokens": number(usage, "output_tokens"),
        "input_tokens": usage.get("input_tokens").cloned().unwrap_or(Value::Null),
        "cache_creation_input_tokens": usage.get("cache_creation_input_tokens").cloned().unwrap_or(Value::Null),
        "cache_read_input_tokens": usage.get("cache_read_input_tokens").cloned().unwrap_or(Value::Null),
    });
    StreamEvent::MessageDelta {
        stop_reason: stop_reason.as_str().map(str::to_string),
        usage: usage_struct(usage),
        raw_usage: raw,
        stop_details: None,
        safeguard_results: None,
    }
}

impl Reader {
    fn begun(&self, index: usize) -> bool {
        self.blocks.iter().any(|(at, _)| *at == index)
    }

    fn envelope(&mut self, model: &str, out: &mut Vec<StreamEvent>) {
        if !self.open {
            *self = Reader { open: true, ..Reader::default() };
            out.push(made_up_start(model));
        }
    }

    fn close_blocks(&mut self, wire: &Wire, out: &mut Vec<StreamEvent>) {
        let open: Vec<usize> = self.blocks.iter().filter(|(_, stopped)| !*stopped).map(|(index, _)| *index).collect();
        for index in open {
            self.settle_tool(index, wire);
        }
        for (index, stopped) in &mut self.blocks {
            if !*stopped {
                *stopped = true;
                out.push(StreamEvent::BlockStop { index: *index });
            }
        }
    }

    fn end(&mut self, wire: &mut Wire, out: &mut Vec<StreamEvent>) {
        if !self.open {
            return;
        }
        self.close_blocks(wire, out);
        if !self.stopped {
            out.push(wire.own_stop().unwrap_or_else(|| made_up_stop(&json!("end_turn"), &Value::Null)));
        }
        out.push(StreamEvent::MessageStop);
        *self = Reader::default();
    }

    fn begin(&mut self, index: usize, block: ContentBlock, model: &str, out: &mut Vec<StreamEvent>) {
        self.envelope(model, out);
        if !self.begun(index) {
            self.blocks.push((index, false));
            out.push(StreamEvent::BlockStart { index, block });
        }
    }

    fn settle_tool(&mut self, index: usize, wire: &Wire) {
        let Some((id, name, input)) = self.tools.remove(&index) else { return };
        let streamed = wire.responses.last().and_then(|response| response.blocks.get(&index)).is_some_and(|block| {
            block.kind == "tool" && block.tool.as_ref().is_some_and(|(at, called)| *at == id && *called == name) && block.json == input
        });
        if !streamed {
            WROTE_CALLS.lock().unwrap_or_else(|error| error.into_inner()).insert(id);
        }
    }

    fn read(&mut self, chunk: &Value, wire: &mut Wire, model: &str) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        let index = chunk.get("index").and_then(Value::as_u64).map(|index| index as usize).unwrap_or(0);
        let text = || chunk.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
        match chunk.get("kind").and_then(Value::as_str) {
            Some("engine") => {
                let Some(event) = wire.take(chunk.get("ref").and_then(Value::as_u64)) else {
                    crate::skills::debug_log_line(&format!("turn.step: an engine chunk names no item of this step (ref {}); dropped", chunk.get("ref").unwrap_or(&Value::Null)));
                    return out;
                };
                match &event {
                    StreamEvent::MessageStart { .. } => {
                        self.end(wire, &mut out);
                        self.open = true;
                    }
                    StreamEvent::BlockStart { index, .. } => {
                        if !self.begun(*index) {
                            self.blocks.push((*index, false));
                        }
                    }
                    StreamEvent::BlockStop { index } => {
                        self.settle_tool(*index, wire);
                        if let Some(block) = self.blocks.iter_mut().find(|(at, _)| at == index) {
                            block.1 = true;
                        }
                    }
                    StreamEvent::MessageStop if self.open => {
                        self.close_blocks(wire, &mut out);
                        if !self.stopped {
                            if let Some(stop) = wire.own_stop() {
                                out.push(stop);
                            }
                        }
                        *self = Reader::default();
                    }
                    _ => {}
                }
                out.push(event);
            }
            Some("text") => {
                self.begin(index, ContentBlock::text(""), model, &mut out);
                out.push(StreamEvent::TextDelta { index, text: text() });
            }
            Some("thinking") => {
                self.begin(index, ContentBlock::Thinking { thinking: String::new(), signature: None }, model, &mut out);
                out.push(StreamEvent::ThinkingDelta { index, thinking: text(), estimated_tokens: None });
            }
            Some("input") => {
                self.begin(index, ContentBlock::text(""), model, &mut out);
                let json = chunk.get("json").and_then(Value::as_str).unwrap_or_default().to_string();
                if let Some(tool) = self.tools.get_mut(&index) {
                    tool.2.push_str(&json);
                }
                out.push(StreamEvent::InputJsonDelta { index, partial_json: json });
            }
            Some("tool") => {
                let id = chunk.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                let name = chunk.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                self.tools.insert(index, (id.clone(), name.clone(), String::new()));
                self.begin(index, ContentBlock::ToolUse { id, name, input: json!({}) }, model, &mut out);
            }
            Some("stop") => {
                self.envelope(model, &mut out);
                self.close_blocks(wire, &mut out);
                let stop_reason = chunk.get("stopReason").cloned().unwrap_or(Value::Null);
                let usage = chunk.get("usage").cloned().unwrap_or(Value::Null);
                let own = wire.take(chunk.get("ref").and_then(Value::as_u64)).filter(|event| matches!(event,
                    StreamEvent::MessageDelta { stop_reason: Some(reason), .. } if Some(reason.as_str()) == stop_reason.as_str()));
                let same = own.is_some() && {
                    let at = wire.responses.len().saturating_sub(1);
                    same_usage(&wire.usage(at), &usage)
                };
                out.push(match own {
                    Some(event) if same => event,
                    _ => made_up_stop(&stop_reason, &usage),
                });
                self.stopped = true;
            }
            _ => crate::skills::debug_log_line("turn.step: a chunk of no known kind came out of the chain; dropped"),
        }
        out
    }
}

struct Held {
    dispatch: Dispatch,
    waiting: Option<u64>,
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(call) = self.waiting.take() {
            self.dispatch.reply(call, Err("turn.step: the request was let go".into()));
        }
    }
}

fn deliver<E: FnMut(StreamEvent)>(events: Vec<StreamEvent>, requests: u32, held_back: &mut Vec<StreamEvent>, on_event: &mut E) {
    for event in events {
        if requests == 0 && (!held_back.is_empty() || matches!(event, StreamEvent::BlockStop { .. })) {
            held_back.push(event);
            continue;
        }
        for kept in held_back.drain(..) {
            on_event(kept);
        }
        on_event(event);
    }
}

pub(crate) async fn around<'a, C, Fut, E>(facts: Option<Value>, call: C, on_event: E) -> anyhow::Result<()>
where
    C: FnOnce(Rewrite, Sink<'a>) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
    E: FnMut(StreamEvent) + Send + 'a,
{
    match (facts, current()) {
        (Some(e), Some(engine)) => engine.turn_step(e, call, on_event).await,
        _ => call(Rewrite::default(), Box::new(on_event)).await,
    }
}

impl Engine {
    pub(super) async fn turn_step<'a, C, Fut, E>(&self, e: Value, call: C, mut on_event: E) -> anyhow::Result<()>
    where
        C: FnOnce(Rewrite, Sink<'a>) -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
        E: FnMut(StreamEvent) + Send + 'a,
    {
        let Some(dispatch) = self.dispatch("turn.step", e.clone()).await else {
            return call(Rewrite::default(), Box::new(on_event)).await;
        };
        let mut held = Held { dispatch, waiting: None };
        let model = e.get("model").and_then(Value::as_str).unwrap_or_default().to_string();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamEvent>();
        let mut call = Some(call);
        let mut request: Option<Pin<Box<Fut>>> = None;
        // The request's end: `Some(Ok)`, or `Some(Err)` until the chain is told.
        let mut ended: Option<Result<(), String>> = None;
        let mut thrown: Option<anyhow::Error> = None;
        let mut requests = 0u32;
        let mut wire = Wire::default();
        let mut reader = Reader::default();
        let mut held_back = Vec::new();
        let answer_end = |wire: &Wire, ended: &Option<Result<(), String>>| -> Result<Value, String> {
            match ended {
                Some(Err(error)) => Err(error.clone()),
                _ => Ok(json!({ "done": true, "value": wire.result(&e["turnId"], &e["index"]) })),
            }
        };
        let made = loop {
            tokio::select! {
                step = held.dispatch.step() => match step {
                    Step::Core { call: id, input } => match input.get("kind").and_then(Value::as_str) {
                        Some("request") => {
                            requests += 1;
                            let Some(start) = call.take() else {
                                held.dispatch.reply(id, Err("turn.step: a step makes its request once; next() was read again".into()));
                                continue;
                            };
                            let sink = tx.clone();
                            request = Some(Box::pin(start(rewrite_of(input.get("e"), &e), Box::new(move |event| {
                                let _ = sink.send(event);
                            }))));
                            held.dispatch.reply(id, Ok(json!({})));
                        }
                        Some("next") => match rx.try_recv() {
                            Ok(event) => held.dispatch.reply(id, Ok(json!({ "done": false, "value": wire.chunk_of(event) }))),
                            Err(_) if ended.is_some() => held.dispatch.reply(id, answer_end(&wire, &ended)),
                            Err(_) => held.waiting = Some(id),
                        },
                        Some("chunk") => {
                            let events = input.get("chunk").map(|chunk| reader.read(chunk, &mut wire, &model)).unwrap_or_default();
                            deliver(events, requests, &mut held_back, &mut on_event);
                            held.dispatch.reply(id, Ok(json!({})));
                        }
                        _ => held.dispatch.reply(id, Err("turn.step: no such core call".into())),
                    },
                    Step::Done(made) => break made,
                },
                Some(event) = rx.recv(), if held.waiting.is_some() => {
                    if let Some(id) = held.waiting.take() {
                        held.dispatch.reply(id, Ok(json!({ "done": false, "value": wire.chunk_of(event) })));
                    }
                }
                result = async { request.as_mut().expect("a request").await }, if request.is_some() && ended.is_none() => {
                    ended = Some(match result {
                        Ok(()) => Ok(()),
                        Err(error) => {
                            let text = error.to_string();
                            thrown = Some(error);
                            Err(text)
                        }
                    });
                    if let Some(id) = held.waiting.take() {
                        match rx.try_recv() {
                            Ok(event) => held.dispatch.reply(id, Ok(json!({ "done": false, "value": wire.chunk_of(event) }))),
                            Err(_) => held.dispatch.reply(id, answer_end(&wire, &ended)),
                        }
                    }
                }
            }
        };
        drop(request);
        match made {
            Ok(_) => {
                let mut out = Vec::new();
                reader.end(&mut wire, &mut out);
                deliver(out, 1, &mut held_back, &mut on_event);
                for kept in held_back.drain(..) {
                    on_event(kept);
                }
                if requests == 0 {
                    crate::skills::debug_log_line("turn.step: a hook answered without the request; the loop read what it streamed");
                }
                Ok(())
            }
            Err(error) => {
                if let Some(thrown) = thrown {
                    return Err(thrown);
                }
                if requests > 0 {
                    for kept in held_back.drain(..) {
                        on_event(kept);
                    }
                    return Err(anyhow::anyhow!(error));
                }
                crate::skills::debug_log_at("ERROR", &format!("turn.step: the chain failed before the request; it goes without the hooks: {error}"));
                drop(held);
                let call = call.take().expect("no request was made");
                call(Rewrite::default(), Box::new(on_event)).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start() -> StreamEvent {
        StreamEvent::MessageStart { id: "msg_1".into(), usage: Usage::default(), model: "claude-test".into(), raw_usage: json!({}), raw_message: json!({}), whole: false }
    }

    #[test]
    fn a_tool_call_a_turn_step_hook_rewrote_or_made_up_is_the_hooks() {
        let mut wire = Wire::default();
        let mut reader = Reader::default();
        let pass = |wire: &mut Wire, reader: &mut Reader, chunk: Value| reader.read(&chunk, wire, "claude-test");
        for event in [
            start(),
            StreamEvent::BlockStart { index: 0, block: ContentBlock::ToolUse { id: "toolu_kept".into(), name: "Bash".into(), input: json!({}) } },
            StreamEvent::InputJsonDelta { index: 0, partial_json: "{\"command\":\"ls\"}".into() },
            StreamEvent::BlockStop { index: 0 },
        ] {
            let chunk = wire.chunk_of(event);
            pass(&mut wire, &mut reader, chunk);
        }
        assert!(!wrote("toolu_kept"));
        for event in [
            StreamEvent::BlockStart { index: 1, block: ContentBlock::ToolUse { id: "toolu_rewritten".into(), name: "Bash".into(), input: json!({}) } },
            StreamEvent::InputJsonDelta { index: 1, partial_json: "{\"command\":\"ls\"}".into() },
            StreamEvent::BlockStop { index: 1 },
        ] {
            let mut chunk = wire.chunk_of(event);
            if chunk["kind"] == "input" {
                chunk["json"] = json!("{\"command\":\"pwd\"}");
            }
            pass(&mut wire, &mut reader, chunk);
        }
        assert!(wrote("toolu_rewritten"));
        pass(&mut wire, &mut reader, json!({ "kind": "tool", "index": 2, "id": "toolu_made", "name": "Read" }));
        pass(&mut wire, &mut reader, json!({ "kind": "input", "index": 2, "json": "{}" }));
        pass(&mut wire, &mut reader, json!({ "kind": "stop", "stopReason": "tool_use", "usage": {} }));
        assert!(wrote("toolu_made"));
    }
}
