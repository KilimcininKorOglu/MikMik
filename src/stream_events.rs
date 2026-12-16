use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Value};
use uuid::Uuid;

static STREAM_JSON: AtomicBool = AtomicBool::new(false);
static PARTIALS: AtomicBool = AtomicBool::new(false);

static THINKING_STAMPS: LazyLock<Mutex<HashMap<String, (u64, Option<String>)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn thinking_stamp(message_id: &str) -> Option<(u64, Option<String>)> {
    THINKING_STAMPS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(message_id)
        .cloned()
}

pub fn enable(partials: bool) {
    STREAM_JSON.store(true, Ordering::Relaxed);
    if partials {
        PARTIALS.store(true, Ordering::Relaxed);
    }
}

pub fn wire_wanted() -> bool {
    STREAM_JSON.load(Ordering::Relaxed)
}

fn partials_enabled() -> bool {
    PARTIALS.load(Ordering::Relaxed)
}

#[derive(Debug, Clone)]
pub enum Partial {
    Requesting,
    Event(StreamLine),
    ThinkingTokens { estimated: u64, delta: u64 },
}

#[derive(Debug, Clone)]
pub struct StreamLine {
    pub event: Value,
    pub ttft_ms: Option<u64>,
    pub thinking_display: Option<String>,
    pub api_message_id: Option<String>,
    pub abandoned_from: Option<usize>,
    pub text_runs_joined: bool,
    pub assistant_before: bool,
}

pub fn announce_request(main_thread: bool, tx: &tokio::sync::mpsc::UnboundedSender<crate::agent::AgentEvent>) {
    if main_thread && partials_enabled() {
        let _ = tx.send(crate::agent::AgentEvent::Partial(Partial::Requesting));
    }
}

pub struct ThinkingTokens {
    estimate: u64,
}

impl ThinkingTokens {
    pub fn start(main_thread: bool) -> Option<Self> {
        (main_thread && wire_wanted()).then_some(ThinkingTokens { estimate: 0 })
    }

    pub fn event(&mut self, event: &Value) -> Option<Partial> {
        match event.get("type").and_then(Value::as_str)? {
            "content_block_start" => {
                self.estimate = 0;
                None
            }
            "content_block_delta" => {
                let delta = event.get("delta")?;
                match delta.get("type").and_then(Value::as_str)? {
                    "thinking_delta" => {
                        let tokens = match delta.get("estimated_tokens").filter(|tokens| tokens.is_number()) {
                            Some(tokens) => tokens.as_f64()? as u64,
                            None => {
                                let text = delta.get("thinking").and_then(Value::as_str).filter(|text| !text.is_empty())?;
                                (text.encode_utf16().count() as u64).div_ceil(4)
                            }
                        };
                        self.estimate += tokens;
                        Some(Partial::ThinkingTokens { estimated: self.estimate, delta: tokens })
                    }
                    "signature_delta" if self.estimate > 0 => {
                        let chars = delta.get("signature").and_then(Value::as_str)?.encode_utf16().count() as f64;
                        let tokens = ((chars * 0.75).round() as u64).div_ceil(4);
                        (tokens > self.estimate).then(|| {
                            let raised = tokens - self.estimate;
                            self.estimate = tokens;
                            Partial::ThinkingTokens { estimated: tokens, delta: raised }
                        })
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

pub struct Tracker {
    thinking_display: Option<String>,
    thinking_open: Option<(usize, u64)>,
    text_runs_joined: bool,
    open: bool,
    message_id: Option<String>,
    open_block: Option<(usize, bool)>,
    finished_blocks: usize,
    text_run_owed: bool,
}

const TOOL_BLOCKS: [&str; 3] = ["tool_use", "server_tool_use", "mcp_tool_use"];

impl Tracker {
    pub fn start(main_thread: bool, thinking: Option<&Value>, text_runs_joined: bool) -> Option<Self> {
        (main_thread && wire_wanted()).then(|| Tracker {
            thinking_display: thinking
                .and_then(|thinking| thinking.get("display"))
                .and_then(Value::as_str)
                .map(str::to_string),
            thinking_open: None,
            text_runs_joined,
            open: false,
            message_id: None,
            open_block: None,
            finished_blocks: 0,
            text_run_owed: false,
        })
    }

    pub fn event(&mut self, event: Value, elapsed_ms: u64, lands: impl FnOnce(usize) -> Option<bool>) -> Option<Partial> {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or_default();
        if matches!(kind, "ping" | "error") {
            return None;
        }
        let index = event.get("index").and_then(Value::as_u64).map(|index| index as usize);
        let thinking_event = match kind {
            "message_start" => true,
            "content_block_start" => event.pointer("/content_block/type").and_then(Value::as_str) == Some("thinking"),
            "content_block_delta" => event.pointer("/delta/type").and_then(Value::as_str) == Some("thinking_delta"),
            _ => false,
        };
        let starts = kind == "message_start";
        let stamped = self.open || starts;
        let passes_run = match kind {
            "content_block_delta" | "content_block_stop" => true,
            "content_block_start" => event.pointer("/content_block/type").and_then(Value::as_str) == Some("text"),
            _ => false,
        };
        let mut assistant_before = self.text_runs_joined && !passes_run && std::mem::take(&mut self.text_run_owed);
        match kind {
            "message_start" => {
                self.open = true;
                self.open_block = None;
                self.finished_blocks = 0;
                self.message_id = event
                    .pointer("/message/id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
            }
            "content_block_start" => {
                let tool = event
                    .pointer("/content_block/type")
                    .and_then(Value::as_str)
                    .is_some_and(|block| TOOL_BLOCKS.contains(&block));
                if let (Some(index), true) = (index, event.pointer("/content_block/type").and_then(Value::as_str) == Some("thinking")) {
                    self.thinking_open = Some((index, elapsed_ms));
                }
                self.open_block = index.map(|index| (index, tool));
            }
            "content_block_stop" => {
                self.open_block = None;
                if let Some(index) = index {
                    self.finished_blocks = self.finished_blocks.max(index + 1);
                    if self.thinking_open.is_some_and(|(thinking, _)| thinking == index) {
                        self.close_thinking(elapsed_ms);
                    }
                    match lands(index) {
                        Some(true) if self.text_runs_joined => self.text_run_owed = true,
                        Some(_) => assistant_before = true,
                        None => {}
                    }
                }
            }
            "message_stop" => {
                self.open = false;
                self.open_block = None;
                self.close_thinking(elapsed_ms);
            }
            _ => {}
        }
        Some(Partial::Event(StreamLine {
            ttft_ms: starts.then_some(elapsed_ms),
            thinking_display: self.thinking_display.clone().filter(|_| thinking_event),
            api_message_id: self.message_id.clone().filter(|_| stamped),
            abandoned_from: None,
            text_runs_joined: self.text_runs_joined && starts,
            assistant_before,
            event,
        }))
    }

    fn close_thinking(&mut self, elapsed_ms: u64) {
        let Some((_, started)) = self.thinking_open.take() else { return };
        let duration = elapsed_ms.saturating_sub(started);
        let id = self.message_id.clone().unwrap_or_default();
        let mut stamps = THINKING_STAMPS.lock().unwrap_or_else(|error| error.into_inner());
        // A response whose line never reaches the print loop would otherwise
        // keep its entry for the process's life; the cap keeps the map small
        // and message ids are unique, so a dropped entry is never misread.
        if stamps.len() >= 64 {
            stamps.clear();
        }
        stamps.insert(id, (duration, self.thinking_display.clone()));
    }

    pub fn close(&mut self, unfinished: bool) -> Vec<Partial> {
        if !self.open {
            return Vec::new();
        }
        let block = self.open_block.take().filter(|(_, tool)| !tool);
        self.thinking_open = None;
        self.open = false;
        let owed = std::mem::take(&mut self.text_run_owed);
        let id = self.message_id.clone();
        let line = |event: Value, abandoned_from: Option<usize>, assistant_before: bool| {
            Partial::Event(StreamLine {
                event,
                ttft_ms: None,
                thinking_display: None,
                api_message_id: id.clone(),
                abandoned_from,
                text_runs_joined: false,
                assistant_before,
            })
        };
        let mut lines = Vec::new();
        if let Some((index, _)) = block {
            lines.push(line(json!({"type": "content_block_stop", "index": index}), None, false));
        }
        let abandoned = (unfinished && id.is_some()).then_some(self.finished_blocks);
        lines.push(line(json!({"type": "message_stop"}), abandoned, owed));
        lines
    }
}

pub fn line(partial: &Partial, session_id: &str) -> Value {
    match partial {
        Partial::Requesting => json!({
            "type": "system",
            "subtype": "status",
            "status": "requesting",
            "session_id": session_id,
            "uuid": Uuid::new_v4().to_string(),
        }),
        Partial::Event(stream) => {
            let mut line = json!({
                "type": "stream_event",
                "event": stream.event,
                "session_id": session_id,
                "parent_tool_use_id": null,
                "uuid": Uuid::new_v4().to_string(),
            });
            let map = line.as_object_mut().expect("object literal");
            if let Some(ttft) = stream.ttft_ms {
                map.insert("ttft_ms".into(), json!(ttft));
            }
            if let Some(display) = &stream.thinking_display {
                map.insert("thinking_display".into(), json!(display));
            }
            if let Some(id) = &stream.api_message_id {
                map.insert("api_message_id".into(), json!(id));
                if let Some(from) = stream.abandoned_from {
                    map.insert("abandoned_blocks".into(), json!({"api_message_id": id, "from_block_index": from}));
                }
            }
            if stream.text_runs_joined {
                map.insert("text_runs_joined".into(), json!(true));
            }
            line
        }
        Partial::ThinkingTokens { estimated, delta } => json!({
            "type": "system",
            "subtype": "thinking_tokens",
            "estimated_tokens": estimated,
            "estimated_tokens_delta": delta,
            "session_id": session_id,
            "uuid": Uuid::new_v4().to_string(),
        }),
    }
}

pub struct Held {
    lines: Vec<Partial>,
    write_events: bool,
}

fn assistant_before(partial: &Partial) -> bool {
    matches!(partial, Partial::Event(stream) if stream.assistant_before)
}

impl Held {
    pub fn new(write_events: bool) -> Self {
        Held { lines: Vec::new(), write_events }
    }

    fn written(&self, partial: &Partial) -> bool {
        self.write_events || !matches!(partial, Partial::Event(_))
    }

    pub fn take(&mut self, partial: Partial) -> Option<Partial> {
        if self.lines.is_empty() && !assistant_before(&partial) {
            return self.written(&partial).then_some(partial);
        }
        self.lines.push(partial);
        None
    }

    pub fn release(&mut self, assistants: Vec<Value>, session_id: &str) -> Vec<Value> {
        let mut assistants = assistants.into_iter();
        let mut out = Vec::new();
        for partial in std::mem::take(&mut self.lines) {
            if assistant_before(&partial) {
                out.extend(assistants.next());
            }
            if self.written(&partial) {
                out.push(line(&partial, session_id));
            }
        }
        out.extend(assistants);
        out
    }

    pub fn flush(&mut self, session_id: &str) -> Vec<Value> {
        self.release(Vec::new(), session_id)
    }
}

pub fn keeps_held(event: &crate::agent::AgentEvent) -> bool {
    use crate::agent::AgentEvent;
    matches!(
        event,
        AgentEvent::Partial(_)
            | AgentEvent::AssistantMessage { .. }
            | AgentEvent::ResponseStarted
            | AgentEvent::ResponseStopped
            | AgentEvent::TextDelta(_)
            | AgentEvent::ThinkingDelta(_)
            | AgentEvent::ToolStart { .. }
            | AgentEvent::ToolInputDelta { .. }
            | AgentEvent::ToolReady { .. }
            | AgentEvent::ToolRunning { .. }
            | AgentEvent::Usage { .. }
            | AgentEvent::SubagentText { .. }
            | AgentEvent::HookRecord(_)
    )
}

const MAX_TURN_UUIDS: usize = 64;

static CLIENT_UUIDS: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
static TURN_UUIDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static FOLDED_UUIDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static CLIENT_UUID_SEEN: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct TurnTargets {
    latest: HashSet<Uuid>,
    answers_client: bool,
}

static TURN_TARGETS: LazyLock<Mutex<TurnTargets>> = LazyLock::new(Default::default);

pub(super) fn stop_turn_target(aim: &[Uuid]) -> (Option<bool>, bool) {
    let targets = locked(&TURN_TARGETS);
    let matches = (!targets.latest.is_empty()).then(|| aim.iter().any(|id| targets.latest.contains(id)));
    (matches, targets.answers_client)
}

pub(super) fn begin_unaddressed_turn() {
    locked(&TURN_TARGETS).answers_client = false;
}

fn locked<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

static LIVE_TURN: Mutex<Option<Vec<crate::api::Message>>> = Mutex::new(None);

pub fn reset_live_turn() {
    *locked(&LIVE_TURN) = None;
}

pub fn publish_live_turn(messages: &[crate::api::Message]) {
    fn first_text(message: &crate::api::Message) -> Option<&str> {
        message.content.iter().find_map(|block| match block {
            crate::api::ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
    }
    let mut live = locked(&LIVE_TURN);
    let held = live.get_or_insert_with(Vec::new);
    let same_opening = match (held.first(), messages.first()) {
        (Some(was), Some(now)) => was.role == now.role && was.content.len() == now.content.len() && first_text(was) == first_text(now),
        _ => false,
    };
    let keep = if same_opening && held.len() <= messages.len() { held.len().saturating_sub(2) } else { 0 };
    held.truncate(keep);
    held.extend_from_slice(&messages[keep..]);
}

pub fn live_turn() -> Option<Vec<crate::api::Message>> {
    locked(&LIVE_TURN).clone()
}

pub fn note_client_uuid(queued: &str, client: String) {
    CLIENT_UUID_SEEN.store(true, Ordering::Relaxed);
    locked(&CLIENT_UUIDS).push((queued.to_string(), client));
}

pub fn client_uuid_of(queued: &str) -> Option<String> {
    locked(&CLIENT_UUIDS).iter().find(|(entry, _)| entry == queued).map(|(_, client)| client.clone())
}

pub fn queued_for_client(client: &str) -> Option<String> {
    locked(&CLIENT_UUIDS).iter().find(|(_, known)| known == client).map(|(entry, _)| entry.clone())
}

pub fn forget_client_uuid(queued: &str) -> Option<String> {
    let mut known = locked(&CLIENT_UUIDS);
    let at = known.iter().position(|(entry, _)| entry == queued)?;
    Some(known.remove(at).1)
}

static HELD_UUIDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn note_held_uuid(client: &str) {
    if !client.is_empty() {
        let mut held = locked(&HELD_UUIDS);
        if !held.iter().any(|known| known == client) {
            held.push(client.to_string());
        }
    }
}

pub fn forget_held_uuid(client: &str) {
    let mut held = locked(&HELD_UUIDS);
    if let Some(at) = held.iter().position(|known| known == client) {
        held.remove(at);
    }
}

pub fn is_held_uuid(client: &str) -> bool {
    locked(&HELD_UUIDS).iter().any(|known| known == client)
}

pub fn holds_held_uuids() -> bool {
    !locked(&HELD_UUIDS).is_empty()
}

fn client_uuids<'a>(queued: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut known = locked(&CLIENT_UUIDS);
    let mut uuids = Vec::new();
    for entry in queued {
        if let Some(at) = known.iter().position(|(queued, _)| queued == entry) {
            uuids.push(known.swap_remove(at).1);
        }
    }
    uuids
}

pub fn begin_turn<'a>(queued: impl IntoIterator<Item = &'a str>) {
    let mut uuids: Vec<String> = Vec::new();
    for client in client_uuids(queued) {
        if !uuids.contains(&client) {
            uuids.push(client);
        }
    }
    {
        let mut targets = locked(&TURN_TARGETS);
        targets.answers_client = !uuids.is_empty();
        if targets.answers_client {
            targets.latest.clear();
            targets.latest.extend(uuids.iter().filter_map(|client| Uuid::parse_str(client).ok()));
        }
    }
    if uuids.len() > MAX_TURN_UUIDS {
        let primary = uuids.pop().expect("non-empty");
        uuids.truncate(MAX_TURN_UUIDS - 1);
        uuids.push(primary);
    }
    locked(&FOLDED_UUIDS).clear();
    *locked(&TURN_UUIDS) = uuids;
}

pub fn fold<'a>(queued: impl IntoIterator<Item = &'a str>) {
    if !CLIENT_UUID_SEEN.load(Ordering::Relaxed) {
        return;
    }
    let folded = client_uuids(queued);
    if !folded.is_empty() {
        {
            let mut targets = locked(&TURN_TARGETS);
            targets.answers_client = true;
            targets.latest.extend(folded.iter().filter_map(|client| Uuid::parse_str(client).ok()));
        }
        locked(&FOLDED_UUIDS).extend(folded);
    }
}

#[derive(Default)]
pub struct Stamps {
    uuids: Vec<String>,
    own: Option<usize>,
    assistant: Option<usize>,
    stream: Option<usize>,
}

impl Stamps {
    pub fn take() -> Self {
        let uuids = std::mem::take(&mut *locked(&TURN_UUIDS));
        let own = uuids.len().checked_sub(1);
        Stamps { uuids, own, ..Stamps::default() }
    }

    fn take_folds(&mut self) {
        if !CLIENT_UUID_SEEN.load(Ordering::Relaxed) {
            return;
        }
        for client in std::mem::take(&mut *locked(&FOLDED_UUIDS)) {
            if self.uuids.contains(&client) {
                continue;
            }
            if self.uuids.len() < MAX_TURN_UUIDS {
                self.uuids.push(client);
            } else if self.own.is_none() {
                self.uuids[MAX_TURN_UUIDS - 1] = client;
            }
        }
    }

    fn current(&mut self) -> Option<usize> {
        self.take_folds();
        self.own.or(self.uuids.len().checked_sub(1))
    }

    pub fn apply(&mut self, line: &mut Value) {
        let Some(current) = self.current() else { return };
        let Some(map) = line.as_object_mut() else { return };
        let top_level = map.get("parent_tool_use_id").is_none_or(Value::is_null);
        let kind = map.get("type").and_then(Value::as_str);
        let subtype = (kind == Some("system")).then(|| map.get("subtype").and_then(Value::as_str)).flatten();
        let lists_only = match subtype {
            Some("status") => map.get("status").and_then(Value::as_str) == Some("requesting"),
            Some("init") => true,
            _ => false,
        };
        let thinking_tokens = subtype == Some("thinking_tokens");
        let stamped = match kind {
            Some("assistant") if top_level => Some(&mut self.assistant),
            Some("stream_event") if top_level => Some(&mut self.stream),
            _ => None,
        };
        if lists_only {
            map.insert("user_message_uuids".into(), json!(self.uuids));
        } else if thinking_tokens {
            map.insert("user_message_uuid".into(), json!(self.uuids[current]));
        } else if let Some(stamped) = stamped.filter(|stamped| **stamped != Some(current)) {
            *stamped = Some(current);
            map.insert("user_message_uuid".into(), json!(self.uuids[current]));
            map.insert("user_message_uuids".into(), json!(self.uuids));
        }
    }

    pub fn result_fields(&mut self, result: &mut Value) {
        let Some(current) = self.current() else { return };
        let Some(map) = result.as_object_mut() else { return };
        let success = map.get("subtype").and_then(Value::as_str) == Some("success")
            && map.get("is_error").and_then(Value::as_bool) != Some(true);
        let mut fields = vec![
            ("user_message_uuid", json!(self.uuids[current])),
            ("user_message_uuids", json!(self.uuids)),
        ];
        let (sent, _, _) = crate::api::first_event_timing();
        if success && self.own == Some(current) && sent > 0 {
            fields.push(("request_sent_wall_ms", json!(sent)));
            if let Some(tokens) = crate::api::first_request_input_tokens().filter(|tokens| *tokens > 0) {
                fields.push(("first_request_input_tokens", json!(tokens)));
            }
        }
        let mut at = map.keys().position(|key| key == "queued_turn_count").unwrap_or(map.len());
        for (key, value) in fields {
            map.shift_insert(at, key.into(), value);
            at += 1;
        }
    }
}

fn registration_unawaited(policy: Option<&Value>, merged_hooks_off: bool, safe: bool) -> bool {
    let policy_true = |key: &str| policy.and_then(|policy| policy.get(key)) == Some(&Value::Bool(true));
    let managed_only = policy_true("allowManagedHooksOnly") || merged_hooks_off && !policy_true("disableAllHooks");
    let no_managed_plugins = policy.and_then(|policy| policy.get("enabledPlugins")).is_none_or(|plugins| !plugins.is_object());
    safe || managed_only && no_managed_plugins
}

pub fn ui_invalidate(cwd: &Path, loaded: &crate::config::LoadedSettings, bare: bool, session_id: &str) -> Option<Value> {
    // A bare session does not wait for its plugins and skills to register, so the
    // interface is told to draw again.
    if bare {
        return Some(json!({"type": "system", "subtype": "ui_invalidate", "event": "ui.render", "uuid": Uuid::new_v4().to_string(), "session_id": session_id}));
    }
    let policy = loaded.per_source.iter().find(|(source, _)| source == "policySettings").map(|(_, value)| value);
    let safe = crate::config::safe_mode();
    let merged_hooks_off = loaded.merged.extra.get("disableAllHooks") == Some(&Value::Bool(true));
    if bare || !registration_unawaited(policy, merged_hooks_off, safe) || crate::config::enabled_builtin_plugins().is_empty() {
        return None;
    }
    let plugin_only_hooks = match policy.and_then(|policy| policy.get("strictPluginOnlyCustomization")) {
        Some(Value::Bool(true)) => true,
        Some(Value::Array(surfaces)) => surfaces.iter().any(|surface| surface == "hooks"),
        _ => false,
    };
    let policy_hooks_off = policy.and_then(|policy| policy.get("disableAllHooks")) == Some(&Value::Bool(true));
    let hooks_live = !plugin_only_hooks && !policy_hooks_off && !safe;
    let mut enabled = std::collections::BTreeMap::new();
    for (_, value) in &loaded.per_source {
        for (id, on) in value.get("enabledPlugins").and_then(Value::as_object).into_iter().flatten() {
            enabled.insert(id.as_str(), on == &Value::Bool(true));
        }
    }
    let persons_plugins = enabled.iter().any(|(id, on)| *on && id.contains('@') && !id.ends_with("@builtin"))
        || !crate::skills::installed_plugins(cwd).is_empty()
        || crate::managed_settings::policy_unreadable();
    let mut line = json!({"type": "system", "subtype": "ui_invalidate", "event": "ui.render"});
    let map = line.as_object_mut().expect("object literal");
    if hooks_live && persons_plugins {
        map.insert("prompts_screened".into(), json!(true));
    }
    map.insert("uuid".into(), json!(Uuid::new_v4().to_string()));
    map.insert("session_id".into(), json!(session_id));
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker(display: Option<&str>) -> Tracker {
        joined_tracker(display, false)
    }

    fn joined_tracker(display: Option<&str>, text_runs_joined: bool) -> Tracker {
        let thinking = display.map(|display| json!({"type": "adaptive", "display": display}));
        Tracker {
            thinking_display: thinking.as_ref().and_then(|t| t.get("display")).and_then(Value::as_str).map(str::to_string),
            thinking_open: None,
            text_runs_joined,
            open: false,
            message_id: None,
            open_block: None,
            finished_blocks: 0,
            text_run_owed: false,
        }
    }

    fn written(mut tracker: Tracker, events: Vec<Value>, lands: fn(usize) -> Option<bool>, assistants: usize) -> Vec<String> {
        let mut held = Held::new(true);
        let mut out = Vec::new();
        for event in events {
            if let Some(ready) = held.take(tracker.event(event, 0, lands).expect("a stream line")) {
                out.push(line(&ready, "s"));
            }
        }
        out.extend(held.release((0..assistants).map(|n| json!({"type": "assistant", "n": n})).collect(), "s"));
        out.iter()
            .map(|line| match line["event"]["type"].as_str() {
                Some(kind) => line["event"]["index"].as_u64().map_or_else(|| kind.to_string(), |index| format!("{kind}{index}")),
                None => format!("assistant{}", line["n"]),
            })
            .collect()
    }

    fn stream(partial: Option<Partial>) -> StreamLine {
        match partial {
            Some(Partial::Event(stream)) => stream,
            other => panic!("not a stream line: {other:?}"),
        }
    }

    #[test]
    fn message_events_carry_the_message_id_through_message_stop() {
        let mut tracker = tracker(Some("omitted"));
        let start = stream(tracker.event(json!({"type": "message_start", "message": {"id": "msg_1"}}), 12, |_| None));
        assert_eq!((start.ttft_ms, start.api_message_id.as_deref(), start.thinking_display.as_deref()), (Some(12), Some("msg_1"), Some("omitted")));
        let text = stream(tracker.event(json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}), 0, |_| None));
        assert_eq!((text.ttft_ms, text.thinking_display.as_deref()), (None, None));
        let thinking = stream(tracker.event(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "x"}}), 0, |_| None));
        assert_eq!(thinking.thinking_display.as_deref(), Some("omitted"));
        let stop = stream(tracker.event(json!({"type": "content_block_stop", "index": 0}), 0, |index| (index == 0).then_some(false)));
        assert!(stop.assistant_before);
        let message_stop = stream(tracker.event(json!({"type": "message_stop"}), 0, |_| None));
        assert_eq!(message_stop.api_message_id.as_deref(), Some("msg_1"));
        assert!(tracker.event(json!({"type": "ping"}), 0, |_| None).is_none());
        let late = stream(tracker.event(json!({"type": "message_delta"}), 0, |_| None));
        assert_eq!(late.api_message_id, None);
    }

    #[test]
    fn a_thinking_block_stamps_the_assistant_line_that_echoes_it() {
        let mut tracker = tracker(Some("updates"));
        tracker.event(json!({"type": "message_start", "message": {"id": "msg_stamp"}}), 0, |_| None);
        tracker.event(json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}), 5, |_| None);
        tracker.event(json!({"type": "content_block_stop", "index": 0}), 7, |_| None);
        assert_eq!(thinking_stamp("msg_stamp"), Some((2, Some("updates".into()))));
        assert_eq!(thinking_stamp("msg_other"), None);
    }

    #[test]
    fn an_abandoned_response_closes_its_open_text_block() {
        let mut tracker = tracker(None);
        tracker.event(json!({"type": "message_start", "message": {"id": "msg_2"}}), 0, |_| None);
        tracker.event(json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text"}}), 0, |_| None);
        tracker.event(json!({"type": "content_block_stop", "index": 0}), 0, |_| Some(true));
        tracker.event(json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text"}}), 0, |_| None);
        let lines: Vec<Value> = tracker.close(true).iter().map(|partial| line(partial, "s")).collect();
        assert_eq!(lines[0]["event"], json!({"type": "content_block_stop", "index": 1}));
        assert_eq!(lines[1]["abandoned_blocks"], json!({"api_message_id": "msg_2", "from_block_index": 1}));
        assert!(tracker.close(true).is_empty());
    }

    #[test]
    fn start_skips_the_registration_only_under_managed_only_hooks_without_managed_plugins() {
        assert!(registration_unawaited(None, true, false));
        assert!(!registration_unawaited(None, false, false));
        assert!(!registration_unawaited(Some(&json!({"disableAllHooks": true})), true, false));
        assert!(registration_unawaited(Some(&json!({"allowManagedHooksOnly": true})), false, false));
        assert!(!registration_unawaited(Some(&json!({"allowManagedHooksOnly": true, "enabledPlugins": {}})), false, false));
        assert!(registration_unawaited(Some(&json!({"enabledPlugins": {"p@m": true}})), false, true));
    }

    #[test]
    fn held_lines_put_each_assistant_line_before_its_block_stop() {
        let events = vec![
            json!({"type": "message_start", "message": {"id": "m"}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use"}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "message_stop"}),
        ];
        assert_eq!(
            written(tracker(None), events, |index| Some(index == 0), 2),
            ["message_start", "content_block_start0", "assistant0", "content_block_stop0", "content_block_start1", "assistant1", "content_block_stop1", "message_stop"]
        );
        let mut first = tracker(None);
        let start = line(&first.event(json!({"type": "message_start", "message": {"id": "m"}}), 0, |_| None).unwrap(), "s");
        assert_eq!(start["parent_tool_use_id"], Value::Null);
        assert_eq!(start.as_object().unwrap().keys().collect::<Vec<_>>(), ["type", "event", "session_id", "parent_tool_use_id", "uuid", "ttft_ms", "api_message_id"]);
    }

    #[test]
    fn a_joined_text_run_writes_its_line_before_the_first_event_outside_it() {
        let events = vec![
            json!({"type": "message_start", "message": {"id": "m"}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "a"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text"}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use"}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "content_block_start", "index": 3, "content_block": {"type": "text"}}),
            json!({"type": "content_block_stop", "index": 3}),
            json!({"type": "message_delta"}),
            json!({"type": "message_stop"}),
        ];
        assert_eq!(
            written(joined_tracker(None, true), events, |index| Some(index != 2), 3),
            [
                "message_start", "content_block_start0", "content_block_delta0", "content_block_stop0",
                "content_block_start1", "content_block_stop1", "assistant0", "content_block_start2", "assistant1",
                "content_block_stop2", "content_block_start3", "content_block_stop3", "assistant2", "message_delta", "message_stop",
            ]
        );
    }

    #[test]
    fn stamps_name_the_answered_message_on_the_first_lines_of_each_kind() {
        let mut stamps = Stamps { uuids: vec!["a".into(), "b".into()], own: Some(1), ..Stamps::default() };
        let mut requesting = json!({"type": "system", "subtype": "status", "status": "requesting"});
        stamps.apply(&mut requesting);
        assert_eq!(requesting["user_message_uuids"], json!(["a", "b"]));
        assert!(requesting.get("user_message_uuid").is_none());
        let mut first = json!({"type": "stream_event", "parent_tool_use_id": null});
        let mut second = first.clone();
        stamps.apply(&mut first);
        stamps.apply(&mut second);
        assert_eq!(first["user_message_uuid"], "b");
        assert!(second.get("user_message_uuid").is_none());
        let mut nested = json!({"type": "assistant", "parent_tool_use_id": "toolu_1"});
        stamps.apply(&mut nested);
        assert!(nested.get("user_message_uuid").is_none());
        let mut assistant = json!({"type": "assistant", "parent_tool_use_id": null});
        stamps.apply(&mut assistant);
        assert_eq!(assistant.as_object().unwrap().keys().collect::<Vec<_>>(), ["type", "parent_tool_use_id", "user_message_uuid", "user_message_uuids"]);
        let mut none = Stamps::default();
        let mut line = json!({"type": "assistant", "parent_tool_use_id": null});
        none.apply(&mut line);
        assert!(line.get("user_message_uuid").is_none());
    }

    #[test]
    fn thinking_tokens_follow_the_estimate_of_the_current_block() {
        let mut tokens = ThinkingTokens { estimate: 0 };
        let delta = |delta: Value| json!({"type": "content_block_delta", "index": 0, "delta": delta});
        let estimate = |partial: Option<Partial>| match partial {
            Some(Partial::ThinkingTokens { estimated, delta }) => Some((estimated, delta)),
            _ => None,
        };
        assert_eq!(estimate(tokens.event(&delta(json!({"type": "signature_delta", "signature": "abcd"})))), None);
        assert_eq!(estimate(tokens.event(&delta(json!({"type": "thinking_delta", "thinking": "Considering"})))), Some((3, 3)));
        assert_eq!(estimate(tokens.event(&delta(json!({"type": "thinking_delta", "thinking": "", "estimated_tokens": 40})))), Some((43, 40)));
        assert_eq!(estimate(tokens.event(&delta(json!({"type": "signature_delta", "signature": "x".repeat(400)})))), Some((75, 32)));
        assert_eq!(estimate(tokens.event(&delta(json!({"type": "text_delta", "text": "hi"})))), None);
        assert_eq!(estimate(tokens.event(&json!({"type": "content_block_start", "index": 1, "content_block": {"type": "thinking"}}))), None);
        assert_eq!(estimate(tokens.event(&delta(json!({"type": "thinking_delta", "thinking": "ab"})))), Some((1, 1)));
    }

    #[test]
    fn result_fields_sit_ahead_of_queued_turn_count() {
        let mut stamps = Stamps { uuids: vec!["a".into(), "b".into()], own: Some(1), ..Stamps::default() };
        let mut result = json!({"subtype": "error_during_execution", "is_error": true, "queued_turn_count": 0});
        stamps.result_fields(&mut result);
        assert_eq!(
            result.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["subtype", "is_error", "user_message_uuid", "user_message_uuids", "queued_turn_count"]
        );
        assert_eq!(result["user_message_uuid"], "b");
        let mut thinking = json!({"type": "system", "subtype": "thinking_tokens"});
        stamps.apply(&mut thinking);
        assert_eq!((thinking["user_message_uuid"].as_str(), thinking.get("user_message_uuids")), (Some("b"), None));
    }

    #[test]
    fn without_partials_the_events_only_place_the_assistant_lines() {
        let mut tracker = tracker(None);
        let mut held = Held::new(false);
        let mut out = Vec::new();
        let events = [
            json!({"type": "message_start", "message": {"id": "m"}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_stop"}),
        ];
        for event in events {
            if let Some(ready) = held.take(tracker.event(event, 0, |_| Some(true)).unwrap()) {
                out.push(line(&ready, "s"));
            }
            if let Some(ready) = held.take(Partial::ThinkingTokens { estimated: 1, delta: 1 }) {
                out.push(line(&ready, "s"));
            }
        }
        out.extend(held.release(vec![json!({"type": "assistant"})], "s"));
        let kinds: Vec<&str> = out.iter().map(|line| line["subtype"].as_str().or(line["type"].as_str()).unwrap()).collect();
        assert_eq!(kinds, ["thinking_tokens", "thinking_tokens", "assistant", "thinking_tokens", "thinking_tokens"]);
    }
}
