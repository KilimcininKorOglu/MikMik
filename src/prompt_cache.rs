use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;

use serde_json::{Map, Value};

fn ttl_ms(ttl: &str) -> u128 {
    if ttl == "1h" { 3_600_000 } else { 300_000 }
}

const MISS_FLOOR: i128 = 2000;
const BREAK_FLOOR: u64 = 2000;
const BILLING_PREFIX: &str = "x-anthropic-billing-header:";

static TRACKED: Mutex<Option<Tracked>> = Mutex::new(None);

struct Tracked {
    session: String,
    state: Option<PromptState>,
    tracker: Tracker,
    request_at: Option<u128>,
}

fn with_session<T>(session: &str, f: impl FnOnce(&mut Tracked) -> T) -> T {
    let mut slot = TRACKED.lock().unwrap_or_else(|poison| poison.into_inner());
    if slot.as_ref().is_none_or(|tracked| tracked.session != session) {
        *slot = Some(Tracked { session: session.to_string(), state: None, tracker: Tracker::default(), request_at: None });
    }
    f(slot.as_mut().expect("tracked session"))
}

fn read_session<T>(session: &str, f: impl FnOnce(&Tracked) -> T) -> Option<T> {
    let slot = TRACKED.lock().unwrap_or_else(|poison| poison.into_inner());
    slot.as_ref().filter(|tracked| tracked.session == session).map(f)
}

fn hash_text(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// SipHash reads its input as one stream, so a value's JSON is written to
/// `scratch` and hashed with one call instead of hundreds of small ones; the
/// hash is the same.
struct Stream {
    hasher: DefaultHasher,
    parts: usize,
    scratch: Vec<u8>,
}

impl Stream {
    fn new() -> Stream {
        Stream { hasher: DefaultHasher::new(), parts: 0, scratch: Vec::new() }
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.hasher.write(bytes);
    }

    fn part(&mut self) {
        if self.parts > 0 {
            self.hasher.write(b"|");
        }
        self.parts += 1;
    }

    fn str_part(&mut self, text: &str) {
        self.part();
        self.bytes(text.as_bytes());
    }

    fn num_part(&mut self, number: usize) {
        self.part();
        let _ = std::fmt::Write::write_fmt(self, format_args!("{number}"));
    }

    fn json(&mut self, value: &Value) {
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        crate::api::wire_json::write_value(&mut scratch, value);
        self.hasher.write(&scratch);
        self.scratch = scratch;
    }

    fn blocks_without_cache_control<'a>(&mut self, blocks: impl Iterator<Item = &'a Value>) {
        use crate::api::wire_json::{write_str, write_value};
        let mut out = std::mem::take(&mut self.scratch);
        out.clear();
        out.push(b'[');
        for (index, block) in blocks.enumerate() {
            if index > 0 {
                out.push(b',');
            }
            match block.as_object() {
                Some(map) => {
                    out.push(b'{');
                    let mut first = true;
                    for (key, value) in map.iter().filter(|(key, _)| key.as_str() != "cache_control") {
                        if !first {
                            out.push(b',');
                        }
                        first = false;
                        write_str(&mut out, key);
                        out.push(b':');
                        write_value(&mut out, value);
                    }
                    out.push(b'}');
                }
                None => write_value(&mut out, block),
            }
        }
        out.push(b']');
        self.hasher.write(&out);
        self.scratch = out;
    }

    fn finish(mut self) -> u64 {
        self.hasher.write_u8(0xff);
        self.hasher.finish()
    }
}

impl std::fmt::Write for Stream {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.hasher.write(text.as_bytes());
        Ok(())
    }
}

fn utf16_len(text: &str) -> usize {
    if text.is_ascii() { text.len() } else { text.chars().map(char::len_utf16).sum() }
}

fn ends_parts(stream: &mut Stream, text: &str) {
    const EDGE: usize = 32;
    const CUT: &str = "\u{FFFD}";
    let len = utf16_len(text);
    stream.num_part(len);
    if len <= EDGE {
        stream.str_part(text);
        stream.str_part(text);
        return;
    }
    if text.is_ascii() {
        stream.str_part(&text[..EDGE]);
        stream.str_part(&text[text.len() - EDGE..]);
        return;
    }
    let mut units = 0;
    let mut head = (text.len(), false);
    for (at, ch) in text.char_indices() {
        let width = ch.len_utf16();
        if units + width > EDGE {
            head = (at, units < EDGE);
            break;
        }
        units += width;
    }
    stream.str_part(&text[..head.0]);
    if head.1 {
        stream.bytes(CUT.as_bytes());
    }
    let mut units = 0;
    let mut tail = (0, false);
    for (at, ch) in text.char_indices().rev() {
        let width = ch.len_utf16();
        if units + width > EDGE {
            tail = (at + ch.len_utf8(), units < EDGE);
            break;
        }
        units += width;
    }
    stream.part();
    if tail.1 {
        stream.bytes(CUT.as_bytes());
    }
    stream.bytes(text[tail.0..].as_bytes());
}

const READ_KEYS: [&str; 10] = ["type", "text", "thinking", "id", "tool_use_id", "name", "input", "source", "content", "cache_control"];

fn block_parts(block: &Value, stream: &mut Stream) {
    let Some(map) = block.as_object() else {
        stream.str_part("s");
        ends_parts(stream, block.as_str().unwrap_or_default());
        return;
    };
    stream.str_part(map.get("type").and_then(Value::as_str).unwrap_or_default());
    if let Some(text) = map.get("text").and_then(Value::as_str) {
        text_parts(stream, text);
    }
    if let Some(thinking) = map.get("thinking").and_then(Value::as_str) {
        stream.str_part("k");
        stream.num_part(utf16_len(thinking));
    }
    for (key, mark) in [("id", "i"), ("tool_use_id", "u"), ("name", "n")] {
        if let Some(value) = map.get(key).and_then(Value::as_str) {
            stream.str_part(mark);
            stream.str_part(value);
        }
    }
    if let Some(input) = map.get("input") {
        stream.str_part("p");
        stream.part();
        stream.json(input);
    }
    if let Some(source) = map.get("source").and_then(Value::as_object) {
        let field = |key: &str| source.get(key).and_then(Value::as_str).unwrap_or_default();
        stream.str_part("m");
        stream.str_part(field("type"));
        stream.str_part(field("media_type"));
        if let Some(data) = source.get("data").and_then(Value::as_str) {
            stream.num_part(utf16_len(data));
        }
    }
    match map.get("content") {
        Some(Value::Array(content)) => {
            stream.str_part("[");
            stream.num_part(content.len());
            for nested in content {
                block_parts(nested, stream);
            }
            stream.str_part("]");
        }
        Some(Value::String(content)) => {
            stream.str_part("c");
            ends_parts(stream, content);
        }
        _ => {}
    }
    for (key, value) in map {
        if READ_KEYS.contains(&key.as_str()) {
            continue;
        }
        stream.str_part(key);
        let owned;
        let text = match value.as_str() {
            Some(text) => text,
            None => {
                owned = value.to_string();
                &owned
            }
        };
        let len = utf16_len(text);
        if len > 256 {
            stream.part();
            let _ = std::fmt::Write::write_fmt(stream, format_args!("len:{len}"));
        } else {
            stream.str_part(text);
        }
    }
}

fn text_parts(stream: &mut Stream, text: &str) {
    stream.str_part("t");
    ends_parts(stream, text);
}

fn message_hash(message: &Value) -> u64 {
    let mut stream = Stream::new();
    let role = message.get("role").and_then(Value::as_str).unwrap_or_default();
    stream.str_part(role);
    if let Some(config) = message.get("output_config").filter(|_| role == "system") {
        stream.part();
        stream.bytes(b"oc:");
        match config.get("effort") {
            Some(Value::String(effort)) => stream.bytes(effort.as_bytes()),
            Some(effort) => stream.json(effort),
            None => {}
        }
        if let Some(now) = config.pointer("/timing/now") {
            stream.bytes(b":");
            match now.as_str() {
                Some(now) => stream.bytes(now.as_bytes()),
                None => stream.json(now),
            }
        }
    }
    match message.get("content") {
        Some(Value::Array(blocks)) => {
            stream.num_part(blocks.len());
            for block in blocks {
                block_parts(block, &mut stream);
            }
        }
        Some(Value::String(text)) => {
            stream.str_part("1");
            stream.str_part("text");
            text_parts(&mut stream, text);
        }
        _ => block_parts(&Value::Null, &mut stream),
    }
    stream.finish()
}

struct Shape {
    system_hash: u64,
    tools_hash: u64,
    cache_control_hash: u64,
    tool_names: Vec<String>,
    system_chars: i64,
    model: String,
    fast_mode: bool,
    global_cache_strategy: &'static str,
    betas: Vec<String>,
    auto_mode: bool,
    overage: bool,
    cache_diagnosis: bool,
    effort: String,
    thinking_mode: &'static str,
    thinking_display: String,
    extra_body_hash: u64,
    any_defer_loading: bool,
    ttl_1h: bool,
    message_hashes: Vec<u64>,
}

impl Shape {
    fn read(model: &str, auto_mode: bool, ttl_1h: bool, body: &Value, betas: &[String]) -> Shape {
        let blocks: Vec<&Value> = body.get("system").and_then(Value::as_array).into_iter().flatten()
            .filter(|block| !block.get("text").and_then(Value::as_str).is_some_and(|text| text.starts_with(BILLING_PREFIX)))
            .collect();
        let hash_blocks = |blocks: &[&Value]| {
            let mut stream = Stream::new();
            stream.blocks_without_cache_control(blocks.iter().copied());
            stream.finish()
        };
        let cache_control_hash = {
            let mut stream = Stream::new();
            stream.bytes(b"[");
            for (index, block) in blocks.iter().enumerate() {
                if index > 0 {
                    stream.bytes(b",");
                }
                stream.json(block.get("cache_control").unwrap_or(&Value::Null));
            }
            stream.bytes(b"]");
            stream.finish()
        };
        let all_tools: Vec<&Value> = body.get("tools").and_then(Value::as_array).into_iter().flatten().collect();
        let deferred = |tool: &Value| tool.get("defer_loading").and_then(Value::as_bool) == Some(true);
        let tools: Vec<&Value> = all_tools.iter().copied().filter(|tool| !deferred(tool)).collect();
        let tool_based = tools.iter().any(|tool| tool.get("name").and_then(Value::as_str).is_some_and(|name| name.starts_with("mcp__")));
        let mut betas = betas.to_vec();
        betas.sort();
        let thinking = body.get("thinking");
        let thinking_type = thinking.and_then(|thinking| thinking.get("type")).and_then(Value::as_str);
        let thinking_mode = match thinking_type {
            None | Some("disabled") => "off",
            Some(_) => "on",
        };
        let thinking_display = match thinking_type {
            None | Some("disabled") => String::new(),
            Some(_) => thinking.and_then(|thinking| thinking.get("display")).and_then(Value::as_str).unwrap_or_default().to_string(),
        };
        let effort = body.pointer("/output_config/effort")
            .map(|effort| effort.as_str().map(str::to_string).unwrap_or_else(|| effort.to_string()))
            .unwrap_or_default();
        Shape {
            system_hash: hash_blocks(&blocks),
            tools_hash: hash_blocks(&tools),
            cache_control_hash,
            tool_names: tools.iter().map(|tool| tool.get("name").and_then(Value::as_str).unwrap_or("unknown").to_string()).collect(),
            system_chars: blocks.iter().map(|block| block.get("text").and_then(Value::as_str).map_or(0, |text| utf16_len(text) as i64)).sum(),
            model: model.to_string(),
            fast_mode: betas.iter().any(|beta| beta == "fast-mode-2026-02-01") || body.get("speed").and_then(Value::as_str) == Some("fast"),
            global_cache_strategy: if crate::api::global_cache_scope() && !tool_based { "system_prompt" } else { "none" },
            auto_mode,
            overage: crate::quota_state::current().is_using_overage,
            cache_diagnosis: betas.iter().any(|beta| beta == "cache-diagnosis-2026-04-07"),
            betas,
            effort,
            thinking_mode,
            thinking_display,
            extra_body_hash: crate::runtime_env::var("CLAUDE_CODE_EXTRA_BODY").map_or(0, |extra| hash_text(&extra)),
            any_defer_loading: tools.len() != all_tools.len(),
            ttl_1h,
            message_hashes: body.get("messages").and_then(Value::as_array).into_iter().flatten().map(message_hash).collect(),
        }
    }
}

#[derive(Clone, Default)]
struct Changes {
    system_prompt: bool,
    tools: bool,
    model: bool,
    fast_mode: bool,
    cache_control: bool,
    global_cache_strategy: bool,
    betas: bool,
    auto_mode: bool,
    overage: bool,
    cache_diagnosis: bool,
    effort: bool,
    thinking_mode: bool,
    thinking_display: bool,
    extra_body: bool,
    defer_loading: bool,
    messages: bool,
    first_changed_message: i64,
    prev_message_count: usize,
    added_tools: u64,
    removed_tools: u64,
    system_char_delta: i64,
    previous_model: String,
    new_model: String,
    prev_global_cache_strategy: &'static str,
    new_global_cache_strategy: &'static str,
    added_betas: Vec<String>,
    removed_betas: Vec<String>,
    prev_effort: String,
    new_effort: String,
    prev_thinking_mode: &'static str,
    new_thinking_mode: &'static str,
    prev_thinking_display: String,
    new_thinking_display: String,
}

impl Changes {
    fn describe(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.model {
            out.push(format!("model changed ({} \u{2192} {})", self.previous_model, self.new_model));
        }
        if self.system_prompt {
            let delta = self.system_char_delta;
            let note = match delta {
                0 => String::new(),
                delta if delta > 0 => format!(" (+{delta} chars)"),
                delta => format!(" ({delta} chars)"),
            };
            out.push(format!("system prompt changed{note}"));
        }
        if self.tools {
            let note = if self.added_tools > 0 || self.removed_tools > 0 {
                format!(" (+{}/-{} tools)", self.added_tools, self.removed_tools)
            } else {
                " (tool prompt/schema changed, same tool set)".into()
            };
            out.push(format!("tools changed{note}"));
        }
        if self.fast_mode {
            out.push("fast mode toggled".into());
        }
        if self.global_cache_strategy {
            out.push(format!(
                "global cache strategy changed ({} \u{2192} {})",
                self.prev_global_cache_strategy, self.new_global_cache_strategy
            ));
        }
        if self.cache_control && !self.global_cache_strategy && !self.system_prompt {
            out.push("cache_control changed (scope or TTL)".into());
        }
        if self.betas {
            let added = (!self.added_betas.is_empty()).then(|| format!("+{}", self.added_betas.join(",")));
            let removed = (!self.removed_betas.is_empty()).then(|| format!("-{}", self.removed_betas.join(",")));
            let note = [added, removed].into_iter().flatten().collect::<Vec<_>>().join(" ");
            out.push(if note.is_empty() { "betas changed".into() } else { format!("betas changed ({note})") });
        }
        if self.auto_mode {
            out.push("auto mode toggled".into());
        }
        if self.overage {
            out.push("overage state changed (TTL flip expected)".into());
        }
        if self.cache_diagnosis {
            out.push("cache diagnosis toggled".into());
        }
        if self.effort {
            let or_default = |value: &str| if value.is_empty() { "default".to_string() } else { value.to_string() };
            out.push(format!("effort changed ({} \u{2192} {})", or_default(&self.prev_effort), or_default(&self.new_effort)));
        }
        if self.thinking_mode {
            out.push(format!("thinking mode changed ({} \u{2192} {})", self.prev_thinking_mode, self.new_thinking_mode));
        }
        if self.thinking_display {
            let or_none = |value: &str| if value.is_empty() { "none".to_string() } else { value.to_string() };
            out.push(format!(
                "thinking display changed ({} \u{2192} {})",
                or_none(&self.prev_thinking_display),
                or_none(&self.new_thinking_display)
            ));
        }
        if self.extra_body {
            out.push("extra body params changed".into());
        }
        if self.defer_loading {
            out.push("defer_loading presence flipped (deferred-tool hint section, inc-5316)".into());
        }
        if self.messages {
            out.push(format!("message history mutated at index {}/{}", self.first_changed_message, self.prev_message_count));
        }
        out
    }

    fn causes(&self) -> Vec<&'static str> {
        let mut causes = Vec::new();
        for (changed, cause) in [
            (self.system_prompt, "system_prompt_changed"),
            (self.tools, "tools_changed"),
            (self.model, "model_changed"),
            (self.fast_mode, "fast_mode_changed"),
            (self.global_cache_strategy || (self.cache_control && !self.system_prompt), "cache_scope_or_ttl_changed"),
            (self.betas, "betas_changed"),
            (self.effort, "effort_changed"),
            (self.thinking_mode, "thinking_mode_changed"),
            (self.thinking_display, "thinking_display_changed"),
            (self.auto_mode, "auto_mode_changed"),
            (self.overage, "overage_changed"),
            (self.extra_body || self.cache_diagnosis, "extra_body_changed"),
            (self.defer_loading, "defer_loading_changed"),
            (self.messages, "messages_rewritten"),
        ] {
            if changed {
                causes.push(cause);
            }
        }
        causes
    }
}

struct PromptState {
    shape: Shape,
    call_count: u64,
    prev_cache_read: Option<u64>,
    pending: Option<Changes>,
    last_answer_at: Option<u128>,
}

impl PromptState {
    fn advance(&mut self, next: Shape) {
        self.call_count += 1;
        let prev = &self.shape;
        let first_changed = prev.message_hashes.iter().enumerate()
            .position(|(index, hash)| next.message_hashes.get(index) != Some(hash))
            .map_or(-1, |index| index as i64);
        let mut changes = Changes {
            system_prompt: next.system_hash != prev.system_hash,
            tools: next.tools_hash != prev.tools_hash,
            model: next.model != prev.model,
            fast_mode: next.fast_mode != prev.fast_mode,
            cache_control: next.cache_control_hash != prev.cache_control_hash,
            global_cache_strategy: next.global_cache_strategy != prev.global_cache_strategy,
            betas: next.betas != prev.betas,
            auto_mode: next.auto_mode != prev.auto_mode,
            overage: next.overage != prev.overage,
            cache_diagnosis: next.cache_diagnosis != prev.cache_diagnosis,
            effort: next.effort != prev.effort,
            thinking_mode: !prev.thinking_mode.is_empty() && !next.thinking_mode.is_empty() && next.thinking_mode != prev.thinking_mode,
            thinking_display: !prev.thinking_mode.is_empty() && next.thinking_mode == prev.thinking_mode && next.thinking_display != prev.thinking_display,
            extra_body: next.extra_body_hash != prev.extra_body_hash,
            defer_loading: next.any_defer_loading != prev.any_defer_loading,
            messages: first_changed != -1,
            ..Changes::default()
        };
        let changed = changes.system_prompt || changes.tools || changes.model || changes.fast_mode || changes.cache_control
            || changes.global_cache_strategy || changes.betas || changes.auto_mode || changes.overage || changes.cache_diagnosis
            || changes.effort || changes.thinking_mode || changes.thinking_display || changes.extra_body
            || changes.defer_loading || changes.messages;
        self.pending = changed.then(|| {
            changes.first_changed_message = first_changed;
            changes.prev_message_count = prev.message_hashes.len();
            changes.added_tools = next.tool_names.iter().filter(|name| !prev.tool_names.contains(name)).count() as u64;
            changes.removed_tools = prev.tool_names.iter().filter(|name| !next.tool_names.contains(name)).count() as u64;
            changes.system_char_delta = next.system_chars - prev.system_chars;
            changes.previous_model = prev.model.clone();
            changes.new_model = next.model.clone();
            changes.prev_global_cache_strategy = prev.global_cache_strategy;
            changes.new_global_cache_strategy = next.global_cache_strategy;
            changes.added_betas = next.betas.iter().filter(|beta| !prev.betas.contains(beta)).cloned().collect();
            changes.removed_betas = prev.betas.iter().filter(|beta| !next.betas.contains(beta)).cloned().collect();
            changes.prev_effort = prev.effort.clone();
            changes.new_effort = next.effort.clone();
            changes.prev_thinking_mode = prev.thinking_mode;
            changes.new_thinking_mode = next.thinking_mode;
            changes.prev_thinking_display = prev.thinking_display.clone();
            changes.new_thinking_display = next.thinking_display.clone();
            changes
        });
        self.shape = next;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Attribution {
    pub causes: Vec<&'static str>,
    pub tools: Option<(u64, u64)>,
    pub system_char_delta: Option<i64>,
}

fn cause_label(cause: &str) -> &'static str {
    match cause {
        "system_prompt_changed" => "system prompt changed",
        "tools_changed" => "tool definitions changed",
        "model_changed" => "model changed",
        "fast_mode_changed" => "fast mode toggled",
        "cache_scope_or_ttl_changed" => "cache scope or TTL changed",
        "betas_changed" => "beta headers changed",
        "effort_changed" => "effort changed",
        "thinking_mode_changed" => "thinking toggled",
        "thinking_display_changed" => "thinking display changed",
        "auto_mode_changed" => "auto mode toggled",
        "overage_changed" => "usage-limit state changed",
        "extra_body_changed" => "extra request fields changed",
        "defer_loading_changed" => "deferred tool loading changed",
        "messages_rewritten" => "earlier messages changed",
        "ttl_expired_5m" => "idle past the 5m TTL",
        "ttl_expired_1h" => "idle past the 1h TTL",
        "likely_server_side" => "prompt unchanged \u{2014} likely server-side",
        _ => "unknown",
    }
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    at: u128,
    ttl: &'static str,
    input: u64,
    read: u64,
    creation: u64,
}

impl Entry {
    fn total(&self) -> u64 {
        self.input + self.read + self.creation
    }

    fn cached(&self) -> u64 {
        self.read + self.creation
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Cold,
    Uncached,
    Hit,
    Miss,
    Expected,
}

#[derive(Default)]
struct Tracker {
    last: Option<Entry>,
    requests: u64,
    misses: u64,
    expected_rebuilds: u64,
    read: u64,
    creation: u64,
    input: u64,
    miss_recache: u64,
    last_miss_at: Option<u128>,
    last_miss_attribution: Option<Attribution>,
    miss_causes: Vec<(&'static str, u64)>,
    pending_attribution: Option<Attribution>,
    drop_expected_at: Option<u128>,
    touched_at: Option<u128>,
}

impl Tracker {
    fn touch(&mut self, at: u128) {
        if self.last.is_some() {
            self.touched_at = Some(self.touched_at.unwrap_or(0).max(at));
        }
    }

    fn record(&mut self, entry: Entry) -> Outcome {
        let last = self.last;
        let drop_expected = self.drop_expected_at.take();
        let attribution = self.pending_attribution.take();
        let within_ttl = drop_expected.is_some() && last.is_some_and(|last| {
            (entry.at as i128) - (last.at.max(self.touched_at.unwrap_or(0)) as i128) < ttl_ms(last.ttl) as i128
        });
        let caching = self.read + self.creation > 0 || entry.cached() > 0;
        let outcome = match last {
            None => Outcome::Cold,
            Some(_) if !caching => Outcome::Uncached,
            Some(last) if last.cached() == 0 && entry.cached() > 0 => Outcome::Cold,
            Some(last) => {
                let shared = last.total().min(entry.total());
                let lost = shared as i128 - entry.read as i128;
                if (entry.read as f64) < shared as f64 * 0.95 && lost >= MISS_FLOOR {
                    if within_ttl { Outcome::Expected } else { Outcome::Miss }
                } else {
                    Outcome::Hit
                }
            }
        };
        let ttl = match last {
            Some(last) if entry.creation == 0 => last.ttl,
            _ => entry.ttl,
        };
        self.last = Some(Entry { ttl, ..entry });
        self.requests += 1;
        self.read += entry.read;
        self.creation += entry.creation;
        self.input += entry.input;
        match outcome {
            Outcome::Hit | Outcome::Cold | Outcome::Uncached => {}
            Outcome::Miss => {
                self.misses += 1;
                self.miss_recache += entry.creation;
                self.last_miss_at = Some(entry.at);
                for cause in attribution.iter().flat_map(|attribution| attribution.causes.iter()) {
                    match self.miss_causes.iter_mut().find(|(name, _)| name == cause) {
                        Some((_, count)) => *count += 1,
                        None => self.miss_causes.push((cause, 1)),
                    }
                }
                self.last_miss_attribution = attribution;
            }
            Outcome::Expected => self.expected_rebuilds += 1,
        }
        outcome
    }

    fn recache_tokens(&self) -> Option<u64> {
        match self.last {
            None => Some(0),
            Some(_) if self.drop_expected_at.is_some() => None,
            Some(last) => Some(last.total()),
        }
    }

    fn summary(&self, now: u128) -> Option<Summary> {
        let last = self.last.filter(|_| self.requests > 0)?;
        let total = self.read + self.creation + self.input;
        let window = ttl_ms(last.ttl);
        let live = last.cached() > 0;
        let activity = last.at.max(self.touched_at.unwrap_or(0));
        Some(Summary {
            warm: live && (now as i128) - (activity as i128) < window as i128,
            caching_observed: self.read + self.creation > 0,
            ttl: last.ttl,
            expires_at: live.then_some(activity + window),
            last_activity_at: activity,
            requests: self.requests,
            misses: self.misses,
            expected_rebuilds: self.expected_rebuilds,
            hit_ratio: (total > 0).then(|| self.read as f64 / total as f64),
            cache_write_tokens: self.creation,
            miss_recache_tokens: self.miss_recache,
            last_miss_at: self.last_miss_at,
            last_miss_cause: self.last_miss_attribution.clone(),
            miss_causes: self.miss_causes.clone(),
            recache_tokens_if_cold: self.recache_tokens(),
        })
    }
}

#[derive(Debug)]
pub(crate) struct Summary {
    pub warm: bool,
    pub caching_observed: bool,
    pub ttl: &'static str,
    pub expires_at: Option<u128>,
    pub last_activity_at: u128,
    pub requests: u64,
    pub misses: u64,
    pub expected_rebuilds: u64,
    pub hit_ratio: Option<f64>,
    pub cache_write_tokens: u64,
    pub miss_recache_tokens: u64,
    pub last_miss_at: Option<u128>,
    pub last_miss_cause: Option<Attribution>,
    pub miss_causes: Vec<(&'static str, u64)>,
    pub recache_tokens_if_cold: Option<u64>,
}

pub(crate) fn summary(session: &str, now: u128) -> Option<Summary> {
    read_session(session, |tracked| tracked.tracker.summary(now)).flatten()
}

pub(crate) fn last_request_at(session: &str) -> Option<u128> {
    read_session(session, |tracked| tracked.request_at).flatten()
}

pub(crate) fn compacted(session: &str, now: u128) {
    with_session(session, |tracked| {
        tracked.tracker.drop_expected_at = Some(now);
        if let Some(state) = tracked.state.as_mut() {
            state.prev_cache_read = None;
        }
    });
}

fn logs_breaks() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_IS_COWORK")
        || crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref() == Ok("claude-desktop")
        || crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Main,
    Fork,
    Other,
}

pub(crate) struct Probe {
    role: Role,
    session: String,
    ttl_1h: bool,
    input: u64,
    read: u64,
    creation: u64,
    written_ttl: Option<&'static str>,
    started: bool,
    settled: bool,
}

impl Probe {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        session: Option<&str>,
        main_client: bool,
        fork: bool,
        model: &str,
        auto_mode: bool,
        ttl_1h: bool,
        body: &Value,
        betas: &[String],
    ) -> Probe {
        let role = match (main_client, fork) {
            (true, false) => Role::Main,
            (true, true) => Role::Fork,
            (false, _) => Role::Other,
        };
        let session = session.unwrap_or_default().to_string();
        if role == Role::Main {
            let shape = Shape::read(model, auto_mode, ttl_1h, body, betas);
            with_session(&session, |tracked| {
                tracked.request_at = Some(crate::transcript::now_millis());
                match tracked.state.as_mut() {
                    Some(state) => state.advance(shape),
                    None => {
                        tracked.state = Some(PromptState { shape, call_count: 1, prev_cache_read: None, pending: None, last_answer_at: None });
                    }
                }
            });
        }
        Probe { role, session, ttl_1h, input: 0, read: 0, creation: 0, written_ttl: None, started: false, settled: false }
    }

    pub(crate) fn observe(&mut self, event: &crate::api::StreamEvent, streamed: bool) {
        use crate::api::StreamEvent;
        if self.role == Role::Other || self.settled {
            return;
        }
        let (usage, raw) = match event {
            StreamEvent::MessageStart { usage, raw_usage, .. } => {
                self.started = true;
                (usage, raw_usage)
            }
            StreamEvent::MessageDelta { usage, raw_usage, .. } => (usage, raw_usage),
            StreamEvent::MessageStop => {
                self.settle(true, streamed);
                return;
            }
            _ => return,
        };
        for (slot, value) in [
            (&mut self.input, usage.input_tokens),
            (&mut self.read, usage.cache_read_input_tokens),
            (&mut self.creation, usage.cache_creation_input_tokens),
        ] {
            if value > 0 {
                *slot = value;
            }
        }
        let written = |key: &str| raw.pointer(&format!("/cache_creation/{key}")).and_then(Value::as_u64).unwrap_or(0);
        if written("ephemeral_5m_input_tokens") > 0 {
            self.written_ttl = Some("5m");
        } else if written("ephemeral_1h_input_tokens") > 0 {
            self.written_ttl = Some("1h");
        }
    }

    pub(crate) fn unfinished(&mut self) {
        if self.role != Role::Other && self.started && !self.settled {
            self.settle(false, false);
        }
    }

    fn settle(&mut self, answered: bool, streamed: bool) {
        self.settled = true;
        let now = crate::transcript::now_millis();
        match self.role {
            Role::Fork if self.read > 0 => {
                let mut slot = TRACKED.lock().unwrap_or_else(|poison| poison.into_inner());
                if let Some(tracked) = slot.as_mut().filter(|tracked| tracked.session == self.session) {
                    tracked.tracker.touch(now);
                }
            }
            Role::Main => with_session(&self.session, |tracked| {
                if answered {
                    if let Some(state) = tracked.state.as_mut() {
                        if streamed {
                            if let Some(attribution) = compare(state, self.read, self.creation, now) {
                                tracked.tracker.pending_attribution = Some(attribution);
                            }
                        }
                        state.last_answer_at = Some(now);
                    }
                }
                let ttl = self.written_ttl.unwrap_or(if self.ttl_1h { "1h" } else { "5m" });
                tracked.tracker.record(Entry { at: now, ttl, input: self.input, read: self.read, creation: self.creation });
            }),
            Role::Fork | Role::Other => {}
        }
    }
}

const BUILT_IN_STYLES: [&str; 4] = ["Proactive", "Concise", "Explanatory", "Learning"];

fn main_source() -> String {
    if !crate::transcript::interactive() {
        return "sdk".into();
    }
    let style = crate::config::settings_sources().into_iter().rev()
        .find_map(|(_, source)| source.get("outputStyle").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "default".into());
    match style.as_str() {
        "default" => "repl_main_thread".into(),
        style if BUILT_IN_STYLES.contains(&style) => format!("repl_main_thread:outputStyle:{style}"),
        _ => "repl_main_thread:outputStyle:custom".into(),
    }
}

fn compare(state: &mut PromptState, read: u64, creation: u64, now: u128) -> Option<Attribution> {
    if state.shape.model.contains("haiku") {
        return None;
    }
    let previous = state.prev_cache_read.replace(read);
    let since_answer = state.last_answer_at.map(|at| now.saturating_sub(at));
    let past_5m = since_answer.is_some_and(|gap| gap > 300_000);
    let past_1h = since_answer.is_some_and(|gap| gap > 3_600_000);
    let pending = state.pending.take();
    let previous = previous?;
    let broke = (read as f64) < previous as f64 * 0.95 && previous.saturating_sub(read) >= BREAK_FLOOR;
    if !broke {
        return None;
    }
    let mut causes = pending.as_ref().map(Changes::causes).unwrap_or_default();
    if causes.is_empty() {
        let expired = if state.shape.ttl_1h { past_1h } else { past_5m };
        causes.push(match (expired, since_answer) {
            (true, _) if state.shape.ttl_1h => "ttl_expired_1h",
            (true, _) => "ttl_expired_5m",
            (false, Some(_)) => "likely_server_side",
            (false, None) => "unknown",
        });
    }
    if logs_breaks() {
        let described = pending.as_ref().map(Changes::describe).unwrap_or_default();
        let reason = if !described.is_empty() {
            described.join(", ")
        } else if past_1h {
            "possible 1h TTL expiry (prompt unchanged)".into()
        } else if past_5m {
            "possible 5min TTL expiry (prompt unchanged)".into()
        } else if since_answer.is_some() {
            "likely server-side (prompt unchanged, <5min gap)".into()
        } else {
            "unknown cause".into()
        };
        crate::skills::debug_log_at(
            "WARN",
            &format!(
                "[PROMPT CACHE BREAK] {reason} [source={}, call #{}, cache read: {previous} \u{2192} {read}, creation: {creation}]",
                main_source(),
                state.call_count
            ),
        );
    }
    Some(Attribution {
        causes,
        tools: pending.as_ref()
            .filter(|changes| changes.tools && (changes.added_tools > 0 || changes.removed_tools > 0))
            .map(|changes| (changes.added_tools, changes.removed_tools)),
        system_char_delta: pending.as_ref().filter(|changes| changes.system_prompt).map(|changes| changes.system_char_delta),
    })
}

fn duration(ms: i128) -> String {
    if ms < 60_000 {
        if ms == 0 {
            return "0s".into();
        }
        if ms < 1 {
            return format!("{:.1}s", ms as f64 / 1000.0);
        }
        return format!("{}s", ms / 1000);
    }
    let mut days = ms / 86_400_000;
    let mut hours = ms % 86_400_000 / 3_600_000;
    let mut minutes = ms % 3_600_000 / 60_000;
    let mut seconds = (ms % 60_000 + 500) / 1000;
    if seconds == 60 {
        seconds = 0;
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    if hours == 24 {
        hours = 0;
        days += 1;
    }
    if days > 0 {
        format!("{days}d {hours}h {minutes}m")
    } else if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else {
        format!("{minutes}m {seconds}s")
    }
}

fn compact(n: i64) -> String {
    let magnitude = n.unsigned_abs() as u128;
    if magnitude < 1000 {
        return n.to_string();
    }
    let sign = if n < 0 { "-" } else { "" };
    let mut scale = 1_000u128;
    let mut tenths = (magnitude * 10 + scale / 2) / scale;
    let mut units = ['k', 'm', 'b', 't'].into_iter();
    let mut unit = units.next().unwrap_or('k');
    while tenths >= 10_000 {
        let Some(next) = units.next() else { break };
        scale *= 1000;
        tenths = (magnitude * 10 + scale / 2) / scale;
        unit = next;
    }
    if n >= 1000 || tenths % 10 != 0 {
        format!("{sign}{}.{}{unit}", tenths / 10, tenths % 10)
    } else {
        format!("{sign}{}{unit}", tenths / 10)
    }
}

fn cause_text(attribution: Option<&Attribution>) -> String {
    let Some(attribution) = attribution.filter(|attribution| !attribution.causes.is_empty()) else {
        return String::new();
    };
    let named: Vec<String> = attribution.causes.iter().map(|&cause| {
        let label = cause_label(cause);
        match (cause, attribution.tools, attribution.system_char_delta) {
            ("tools_changed", Some((added, removed)), _) => format!("{label} (+{added}/-{removed})"),
            ("system_prompt_changed", _, Some(delta)) if delta != 0 => {
                format!("{label} ({}{} chars)", if delta > 0 { "+" } else { "" }, compact(delta))
            }
            _ => label.to_string(),
        }
    }).collect();
    format!(" \u{2014} likely cause: {}", named.join(", "))
}

pub(crate) fn cost_value(session: &str, now: u128) -> Option<String> {
    let summary = summary(session, now)?;
    let plural = |count: u64, one: &str, many: &str| format!("{count} {}", if count == 1 { one } else { many });
    let mut parts = vec![plural(summary.requests, "request", "requests")];
    if let Some(ratio) = summary.hit_ratio {
        parts.push(format!("{}% of input tokens from cache", (ratio * 100.0 + 0.5).floor() as i64));
    }
    parts.push(if summary.misses == 0 {
        "no misses".into()
    } else {
        let since = now as i128 - summary.last_miss_at.unwrap_or(now) as i128;
        format!(
            "{} (last {} ago{}, {} tokens re-cached)",
            plural(summary.misses, "miss", "misses"),
            duration(since),
            cause_text(summary.last_miss_cause.as_ref()),
            compact(summary.miss_recache_tokens as i64)
        )
    });
    if summary.expected_rebuilds > 0 {
        parts.push(format!(
            "{} (compaction or tool-result clearing)",
            plural(summary.expected_rebuilds, "expected rebuild", "expected rebuilds")
        ));
    }
    let idle = duration(now as i128 - summary.last_activity_at as i128);
    parts.push(if !summary.caching_observed {
        "no prompt caching reported by the API".into()
    } else if summary.warm {
        format!("warm ({} TTL, last activity {idle} ago)", summary.ttl)
    } else {
        match summary.recache_tokens_if_cold {
            None => format!("cold \u{2014} idle {idle}, next turn re-caches the compacted prompt"),
            Some(tokens) => format!("cold \u{2014} idle {idle}, next turn re-caches ~{} tokens", compact(tokens as i64)),
        }
    });
    Some(parts.join(" \u{b7} "))
}

pub(crate) fn cost_line(session: &str, now: u128) -> Option<String> {
    cost_value(session, now).map(|value| format!("Prompt cache (main):   {value}"))
}

pub(crate) fn cause_json(summary: &Summary) -> (Value, Value) {
    let last = summary.last_miss_cause.as_ref().map_or(Value::Null, |attribution| {
        let mut map = Map::new();
        map.insert("causes".into(), serde_json::json!(attribution.causes));
        if let Some((added, removed)) = attribution.tools {
            map.insert("tools_added".into(), serde_json::json!(added));
            map.insert("tools_removed".into(), serde_json::json!(removed));
        }
        if let Some(delta) = attribution.system_char_delta {
            map.insert("system_char_delta".into(), serde_json::json!(delta));
        }
        Value::Object(map)
    });
    let causes = summary.miss_causes.iter().map(|(cause, count)| (cause.to_string(), serde_json::json!(count))).collect();
    (last, Value::Object(causes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(at: u128, read: u64, creation: u64) -> Entry {
        Entry { at, ttl: "5m", input: 10, read, creation }
    }

    #[test]
    fn a_value_hashes_the_same_written_whole_or_piece_by_piece() {
        struct Pieces(DefaultHasher);
        impl std::io::Write for Pieces {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.write(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let blocks = [
            json!({"type": "text", "text": "a\n\t\"b\" \u{1F600}", "cache_control": {"type": "ephemeral"}}),
            json!({"name": "Write", "input_schema": {"type": "object", "properties": {"content": {"type": "string"}}}, "n": 1.5}),
            json!("bare"),
        ];
        let mut old = Pieces(DefaultHasher::new());
        old.0.write(b"[");
        for (index, block) in blocks.iter().enumerate() {
            if index > 0 {
                old.0.write(b",");
            }
            match block.as_object() {
                Some(map) => {
                    old.0.write(b"{");
                    for (at, (key, value)) in map.iter().filter(|(key, _)| key.as_str() != "cache_control").enumerate() {
                        if at > 0 {
                            old.0.write(b",");
                        }
                        serde_json::to_writer(&mut old, key).unwrap();
                        old.0.write(b":");
                        serde_json::to_writer(&mut old, value).unwrap();
                    }
                    old.0.write(b"}");
                }
                None => serde_json::to_writer(&mut old, block).unwrap(),
            }
        }
        old.0.write(b"]");
        for block in &blocks {
            serde_json::to_writer(&mut old, block).unwrap();
        }
        old.0.write_u8(0xff);
        let mut new = Stream::new();
        new.blocks_without_cache_control(blocks.iter());
        for block in &blocks {
            new.json(block);
        }
        assert_eq!(new.finish(), old.0.finish());
    }

    #[test]
    fn misses_need_a_lost_prefix() {
        let mut tracker = Tracker::default();
        assert_eq!(tracker.record(entry(0, 0, 5000)), Outcome::Cold);
        assert_eq!(tracker.record(entry(0, 5000, 100)), Outcome::Hit);
        assert_eq!(tracker.record(entry(0, 0, 5100)), Outcome::Miss);
        assert_eq!((tracker.requests, tracker.misses, tracker.miss_recache), (3, 1, 5100));
        let summary = tracker.summary(1).unwrap();
        assert!(summary.warm);
        assert_eq!(summary.expires_at, Some(300_000));
        assert_eq!(summary.last_miss_cause, None);
    }

    #[test]
    fn an_announced_drop_inside_the_ttl_is_expected() {
        let mut tracker = Tracker::default();
        tracker.record(entry(0, 0, 5000));
        tracker.drop_expected_at = Some(10);
        assert_eq!(tracker.recache_tokens(), None);
        assert_eq!(tracker.record(entry(1000, 0, 5000)), Outcome::Expected);
        assert_eq!(tracker.recache_tokens(), Some(5010));
        tracker.drop_expected_at = Some(2000);
        assert_eq!(tracker.record(entry(400_000, 0, 5000)), Outcome::Miss);
    }

    #[test]
    fn a_miss_carries_the_pending_attribution() {
        let mut tracker = Tracker::default();
        tracker.record(entry(0, 0, 5000));
        tracker.pending_attribution = Some(Attribution { causes: vec!["tools_changed"], tools: Some((1, 0)), system_char_delta: None });
        tracker.record(entry(1, 0, 5000));
        let summary = tracker.summary(2).unwrap();
        let (last, causes) = cause_json(&summary);
        assert_eq!(last, json!({"causes": ["tools_changed"], "tools_added": 1, "tools_removed": 0}));
        assert_eq!(causes, json!({"tools_changed": 1}));
        assert_eq!(cause_text(summary.last_miss_cause.as_ref()), " \u{2014} likely cause: tool definitions changed (+1/-0)");
    }

    fn body(system: &str, tools: &[&str], messages: Value) -> Value {
        json!({
            "system": [{"type": "text", "text": "x-anthropic-billing-header: cc_version=1"}, {"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}],
            "tools": tools.iter().map(|name| json!({"name": name, "description": "d", "input_schema": {}})).collect::<Vec<_>>(),
            "messages": messages,
        })
    }

    #[test]
    fn the_diff_names_what_changed() {
        let messages = json!([{"role": "user", "content": "hi"}]);
        let mut state = PromptState {
            shape: Shape::read("claude-opus-5-5", false, false, &body("abc", &["Read"], messages.clone()), &[]),
            call_count: 1,
            prev_cache_read: Some(10_000),
            pending: None,
            last_answer_at: Some(0),
        };
        let marked = json!([{"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]}]);
        state.advance(Shape::read("claude-opus-5-5", false, false, &body("abcd", &["Read", "Edit"], marked), &[]));
        let changes = state.pending.clone().unwrap();
        assert_eq!(changes.causes(), vec!["system_prompt_changed", "tools_changed"]);
        assert_eq!((changes.system_char_delta, changes.added_tools, changes.messages), (1, 1, false));
        let attribution = compare(&mut state, 0, 9000, 1000).unwrap();
        assert_eq!(attribution.causes, vec!["system_prompt_changed", "tools_changed"]);
        assert_eq!((attribution.tools, attribution.system_char_delta), (Some((1, 0)), Some(1)));
    }

    #[test]
    fn an_unchanged_prompt_blames_the_idle_gap() {
        let messages = json!([{"role": "user", "content": "hi"}]);
        let shape = || Shape::read("claude-opus-5-5", false, false, &body("abc", &[], messages.clone()), &[]);
        let mut state = PromptState { shape: shape(), call_count: 1, prev_cache_read: Some(10_000), pending: None, last_answer_at: Some(0) };
        state.advance(shape());
        assert!(state.pending.is_none());
        assert_eq!(compare(&mut state, 0, 9000, 400_000).unwrap().causes, vec!["ttl_expired_5m"]);
        state.advance(shape());
        state.prev_cache_read = Some(10_000);
        state.last_answer_at = Some(400_000);
        assert_eq!(compare(&mut state, 0, 9000, 401_000).unwrap().causes, vec!["likely_server_side"]);
        state.prev_cache_read = Some(10_000);
        assert_eq!(compare(&mut state, 9_800, 0, 402_000), None);
    }

    #[test]
    fn formats_follow_the_reference() {
        assert_eq!(compact(999), "999");
        assert_eq!(compact(1234), "1.2k");
        assert_eq!(compact(2000), "2.0k");
        assert_eq!(compact(-2000), "-2k");
        assert_eq!(compact(-1234), "-1.2k");
        assert_eq!(compact(999_950), "1.0m");
        assert_eq!(duration(0), "0s");
        assert_eq!(duration(59_999), "59s");
        assert_eq!(duration(61_500), "1m 2s");
        assert_eq!(duration(3_600_000), "1h 0m 0s");
    }

    mod joined {
        use serde_json::Value;

        fn ends(text: &str) -> (usize, String, String) {
            let units: Vec<u16> = text.encode_utf16().collect();
            let head = String::from_utf16_lossy(&units[..units.len().min(32)]);
            let tail = String::from_utf16_lossy(&units[units.len().saturating_sub(32)..]);
            (units.len(), head, tail)
        }

        fn block_parts(block: &Value, parts: &mut Vec<String>) {
            let Some(map) = block.as_object() else {
                let (len, head, tail) = ends(block.as_str().unwrap_or_default());
                parts.extend(["s".into(), len.to_string(), head, tail]);
                return;
            };
            parts.push(map.get("type").and_then(Value::as_str).unwrap_or_default().to_string());
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                let (len, head, tail) = ends(text);
                parts.extend(["t".into(), len.to_string(), head, tail]);
            }
            if let Some(thinking) = map.get("thinking").and_then(Value::as_str) {
                parts.extend(["k".into(), thinking.encode_utf16().count().to_string()]);
            }
            for (key, mark) in [("id", "i"), ("tool_use_id", "u"), ("name", "n")] {
                if let Some(value) = map.get(key).and_then(Value::as_str) {
                    parts.extend([mark.into(), value.to_string()]);
                }
            }
            if let Some(input) = map.get("input") {
                parts.extend(["p".into(), input.to_string()]);
            }
            if let Some(source) = map.get("source").and_then(Value::as_object) {
                let field = |key: &str| source.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
                parts.extend(["m".into(), field("type"), field("media_type")]);
                if let Some(data) = source.get("data").and_then(Value::as_str) {
                    parts.push(data.encode_utf16().count().to_string());
                }
            }
            match map.get("content") {
                Some(Value::Array(content)) => {
                    parts.extend(["[".into(), content.len().to_string()]);
                    for nested in content {
                        block_parts(nested, parts);
                    }
                    parts.push("]".into());
                }
                Some(Value::String(content)) => {
                    let (len, head, tail) = ends(content);
                    parts.extend(["c".into(), len.to_string(), head, tail]);
                }
                _ => {}
            }
            for (key, value) in map {
                if super::super::READ_KEYS.contains(&key.as_str()) {
                    continue;
                }
                let text = value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string());
                let text = if text.encode_utf16().count() > 256 { format!("len:{}", text.encode_utf16().count()) } else { text };
                parts.extend([key.clone(), text]);
            }
        }

        pub fn message_hash(message: &Value) -> u64 {
            let mut parts = vec![message.get("role").and_then(Value::as_str).unwrap_or_default().to_string()];
            if let Some(config) = message.get("output_config").filter(|_| message.get("role").and_then(Value::as_str) == Some("system")) {
                let effort = config.get("effort").map(|effort| effort.as_str().map(str::to_string).unwrap_or_else(|| effort.to_string())).unwrap_or_default();
                let now = config.pointer("/timing/now").map(|now| format!(":{}", now.as_str().map(str::to_string).unwrap_or_else(|| now.to_string()))).unwrap_or_default();
                parts.push(format!("oc:{effort}{now}"));
            }
            match message.get("content") {
                Some(Value::Array(blocks)) => {
                    parts.push(blocks.len().to_string());
                    for block in blocks {
                        block_parts(block, &mut parts);
                    }
                }
                Some(Value::String(text)) => {
                    parts.push("1".into());
                    block_parts(&serde_json::json!({"type": "text", "text": text}), &mut parts);
                }
                _ => block_parts(&Value::Null, &mut parts),
            }
            super::super::hash_text(&parts.join("|"))
        }
    }

    #[test]
    fn streamed_fingerprints_equal_the_joined_ones() {
        let pair = "\u{1F600}";
        let long_ascii = "a".repeat(40);
        let cut_head = format!("{}{pair}{}", "a".repeat(31), "b".repeat(40));
        let cut_tail = format!("{}{pair}{}", "c".repeat(40), "d".repeat(31));
        let wide = format!("{}é{}", pair.repeat(20), "ü".repeat(30));
        let messages = [
            json!({"role": "user", "content": "hi"}),
            json!({"role": "user", "content": long_ascii}),
            json!({"role": "user", "content": cut_head}),
            json!({"role": "assistant", "content": [{"type": "text", "text": cut_tail}, {"type": "thinking", "thinking": wide, "signature": "s".repeat(300)}]}),
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls | wc", "n": [1, 2.5, null]}}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": [{"type": "text", "text": wide}, "bare|string"], "cache_control": {"type": "ephemeral"}}]}),
            json!({"role": "user", "content": [{"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}}, {"type": "document", "content": "x|y"}]}),
            json!({"role": "system", "output_config": {"effort": "high", "timing": {"now": 12}}, "content": []}),
            json!({"role": "system", "output_config": {"effort": 3}}),
            json!({"role": "user"}),
            json!("not a message"),
        ];
        for message in &messages {
            assert_eq!(message_hash(message), joined::message_hash(message), "{message}");
        }
        let system = json!([{"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}}, {"text": "b|c", "type": "text"}, "loose"]);
        let blocks: Vec<&Value> = system.as_array().unwrap().iter().collect();
        let mut stream = Stream::new();
        stream.blocks_without_cache_control(blocks.iter().copied());
        let copies: Vec<Value> = blocks.iter().map(|block| {
            let mut block = (*block).clone();
            if let Some(map) = block.as_object_mut() {
                map.shift_remove("cache_control");
            }
            block
        }).collect();
        assert_eq!(stream.finish(), hash_text(&Value::Array(copies).to_string()));
    }
}
