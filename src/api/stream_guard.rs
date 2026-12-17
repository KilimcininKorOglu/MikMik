use std::collections::HashMap;

use serde_json::Value;

pub(crate) const DAMAGED_MESSAGE: &str = "Reply damaged in transit. Try again. (--debug for details)";

const KNOWN_EVENTS: [&str; 6] = [
    "message_start",
    "message_delta",
    "message_stop",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
];

fn is_known(name: &str) -> bool {
    KNOWN_EVENTS.contains(&name)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Frame {
    pub event: Option<String>,
    pub data: String,
    pub raw: Vec<String>,
}

#[derive(Default)]
pub(crate) struct FrameSplitter {
    buffer: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
    raw: Vec<String>,
}

impl FrameSplitter {
    pub(crate) fn push(&mut self, chunk: &[u8], frames: &mut Vec<Frame>) {
        self.buffer.extend_from_slice(chunk);
        let mut start = 0;
        let mut at = 0;
        while at < self.buffer.len() {
            let byte = self.buffer[at];
            if byte != b'\n' && byte != b'\r' {
                at += 1;
                continue;
            }
            // A `\r` at the very end waits for the byte that says whether it
            // is half of a `\r\n`.
            if byte == b'\r' && at + 1 == self.buffer.len() {
                break;
            }
            let line = String::from_utf8_lossy(&self.buffer[start..at]).into_owned();
            at += if byte == b'\r' && self.buffer[at + 1] == b'\n' { 2 } else { 1 };
            start = at;
            if let Some(frame) = self.line(&line) {
                frames.push(frame);
            }
        }
        self.buffer.drain(..start);
    }

    pub(crate) fn finish(&mut self, frames: &mut Vec<Frame>) {
        if self.buffer.is_empty() {
            return;
        }
        let tail = std::mem::take(&mut self.buffer);
        let tail = tail.strip_suffix(b"\r").unwrap_or(&tail);
        let text = String::from_utf8_lossy(tail).into_owned();
        for line in text.split(['\n', '\r']) {
            if let Some(frame) = self.line(line) {
                frames.push(frame);
            }
        }
    }

    fn line(&mut self, line: &str) -> Option<Frame> {
        let line = line.strip_prefix('\u{feff}').unwrap_or(line);
        if line.is_empty() {
            if self.event.as_deref().is_none_or(str::is_empty) && self.data.is_empty() {
                return None;
            }
            return Some(Frame {
                event: self.event.take(),
                data: std::mem::take(&mut self.data).join("\n"),
                raw: std::mem::take(&mut self.raw),
            });
        }
        self.raw.push(line.to_string());
        let colon = line.find(':');
        if colon == Some(0) {
            return None;
        }
        let field = colon.map_or(line, |at| &line[..at]);
        if field != "event" && field != "data" {
            return None;
        }
        let value = colon.map_or("", |at| {
            let rest = &line[at + 1..];
            rest.strip_prefix(' ').unwrap_or(rest)
        });
        if field == "event" {
            self.event = Some(value.to_string());
        } else {
            self.data.push(value.to_string());
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Damage {
    DamagedLine,
    QuotedName,
    NamelessEvent,
    NameOneLetterOff,
    JoinedPing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockState {
    Unstarted,
    Closed,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Fault {
    Damaged(Damage),
    Unparsable(String),
    Block(BlockState),
    NoMessage,
    Decode(String),
    NoEvents,
    Truncated,
    Connection,
    Undecodable(&'static str),
    Api { error_type: Option<String>, message: String },
}

pub(crate) fn undecodable_text(code: &str) -> String {
    let hint = if crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") {
        ""
    } else {
        " If it keeps happening, check any proxy or gateway between Claude Code and the API."
    };
    format!("The response could not be read ({code}). Try again.{hint}")
}

impl Fault {
    pub(crate) fn message(&self) -> String {
        match self {
            Fault::Damaged(_) => DAMAGED_MESSAGE.to_string(),
            Fault::Unparsable(message) | Fault::Decode(message) => message.clone(),
            Fault::Block(BlockState::Unstarted) | Fault::NoMessage => "Content block not found".to_string(),
            Fault::Block(BlockState::Closed) => "Content block already closed".to_string(),
            Fault::Block(BlockState::Unreadable) => "Stream event unreadable".to_string(),
            Fault::NoEvents => "Stream ended without receiving any events".to_string(),
            Fault::Truncated => "Stream ended before the response was complete".to_string(),
            Fault::Connection => "Connection error.".to_string(),
            Fault::Undecodable(code) => format!("Decompression error ({code})"),
            Fault::Api { message, .. } => message.clone(),
        }
    }

    pub(crate) fn names(&self) -> (&'static str, Option<&'static str>) {
        match self {
            Fault::Damaged(_) => ("DamagedStreamError", None),
            Fault::Unparsable(_) => ("SyntaxError", None),
            Fault::Block(_) => ("StreamMalformedEventError", None),
            Fault::NoMessage | Fault::Decode(_) => ("Error", None),
            Fault::NoEvents => ("StreamNoEventsError", None),
            Fault::Truncated => ("StreamTruncatedError", Some("StreamTruncated")),
            Fault::Connection => ("Error", Some("ECONNRESET")),
            Fault::Undecodable(code) => ("Error", Some(code)),
            Fault::Api { .. } => ("Error", None),
        }
    }

    pub(crate) fn api_type(&self) -> Option<&str> {
        match self {
            Fault::Api { error_type, .. } => error_type.as_deref(),
            _ => None,
        }
    }
}

fn has_damage_char(text: &str) -> bool {
    text.contains(['\0', '\u{fffd}'])
}

fn one_letter_off(event: &str, kind: &str) -> bool {
    let event: Vec<char> = event.chars().collect();
    let kind: Vec<char> = kind.chars().collect();
    let mut common = 0;
    while common < event.len() && common < kind.len() && event[common] == kind[common] {
        common += 1;
    }
    let (rest_event, rest_kind) = (&event[common..], &kind[common..]);
    let tail = |chars: &[char]| chars.iter().skip(1).copied().collect::<Vec<char>>();
    tail(rest_event) == tail(rest_kind) || tail(rest_event) == rest_kind || rest_event == tail(rest_kind).as_slice()
}

fn damage_of(frame: &Frame, block_start: bool) -> Option<Damage> {
    let lines: &[String] = if block_start {
        let from = frame.raw.iter().rposition(|line| line.starts_with("event:")).unwrap_or(0);
        &frame.raw[from..]
    } else {
        &frame.raw
    };
    let damaged = lines.iter().any(|line| match line.find(':') {
        Some(0) => false,
        colon => {
            let field = colon.map_or(line.as_str(), |at| &line[..at]);
            field != "data" && has_damage_char(if field == "event" { line } else { field })
        }
    });
    if damaged {
        return Some(Damage::DamagedLine);
    }
    let name = frame.event.as_deref().unwrap_or("");
    if name.contains('"') {
        return Some(Damage::QuotedName);
    }
    if is_known(name) || name == "ping" {
        return None;
    }
    let kind = serde_json::from_str::<Value>(&frame.data).ok()?;
    let kind = kind.get("type").and_then(Value::as_str)?;
    if !is_known(kind) {
        return None;
    }
    if name.is_empty() {
        return Some(Damage::NamelessEvent);
    }
    one_letter_off(name, kind).then_some(Damage::NameOneLetterOff)
}

#[derive(Debug)]
pub(crate) enum Observed {
    Event(Value),
    ApiError(Fault),
    Skip,
}

pub(crate) struct Guard {
    enabled: bool,
    armed: bool,
    in_block: bool,
}

impl Guard {
    pub(crate) fn new() -> Self {
        Self::with(enabled_by_env())
    }

    fn with(enabled: bool) -> Self {
        Guard { enabled, armed: false, in_block: false }
    }

    pub(crate) fn observe(&mut self, frame: &Frame) -> Result<Observed, Fault> {
        let name = frame.event.as_deref().unwrap_or("");
        let block_start = !self.in_block && name == "content_block_start";
        self.in_block |= block_start;
        if self.armed && self.in_block {
            if let Some(damage) = damage_of(frame, block_start) {
                return Err(Fault::Damaged(damage));
            }
        }
        let mut observed = Observed::Skip;
        if is_known(name) {
            let value = parse_json(&frame.data).map_err(Fault::Unparsable)?;
            observed = Observed::Event(value);
        }
        if name == "message_stop" {
            self.enabled = false;
            self.armed = false;
        }
        self.armed |= self.enabled && is_known(name);
        if name == "content_block_stop" {
            self.in_block = false;
        }
        if name == "ping" {
            let parsed = serde_json::from_str::<Value>(&frame.data).ok();
            let joined = match &parsed {
                Some(value) => value.get("type").and_then(Value::as_str).is_some_and(is_known),
                None => frame.data.contains("\"type\"") || frame.data.contains('\0'),
            };
            if self.armed && self.in_block && joined {
                return Err(Fault::Damaged(Damage::JoinedPing));
            }
            return Ok(Observed::Skip);
        }
        if name == "error" {
            let body = serde_json::from_str::<Value>(&frame.data).ok();
            let (error_type, message) = match &body {
                Some(body) => (
                    body.pointer("/error/type").and_then(Value::as_str).map(str::to_string),
                    error_message_of(body),
                ),
                None => (None, frame.data.clone()),
            };
            return Ok(Observed::ApiError(Fault::Api { error_type, message }));
        }
        Ok(observed)
    }
}

fn error_message_of(body: &Value) -> String {
    body.pointer("/error/message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .or_else(|| body.get("message").and_then(Value::as_str).filter(|message| !message.is_empty()))
        .map(str::to_string)
        .unwrap_or_else(|| body.to_string())
}

fn enabled_by_env() -> bool {
    let off = crate::runtime_env::var("CLAUDE_CODE_DISABLE_STREAM_DAMAGE_CHECK").ok().is_some_and(|value| {
        matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
    });
    !off
}

pub(crate) fn parse_json(text: &str) -> Result<Value, String> {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => Ok(value),
        Err(error) => {
            let cleaned = replace_lone_surrogates(text);
            if let std::borrow::Cow::Owned(cleaned) = &cleaned {
                if let Ok(value) = serde_json::from_str::<Value>(cleaned) {
                    return Ok(value);
                }
            }
            Err(json_parse_message(text, &error))
        }
    }
}

pub(crate) fn replace_lone_surrogates(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("\\u") && !text.contains("\\U") {
        return std::borrow::Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut at = 0;
    let hex = |at: usize| -> Option<u32> {
        let digits = bytes.get(at + 2..at + 6)?;
        if bytes[at] == b'\\' && bytes[at + 1] == b'u' {
            u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
        } else {
            None
        }
    };
    while at < bytes.len() {
        if bytes[at] == b'\\' {
            // An escaped backslash is not the start of `\u`.
            if bytes.get(at + 1) == Some(&b'\\') {
                out.push_str("\\\\");
                at += 2;
                continue;
            }
            if let Some(unit) = hex(at) {
                if (0xd800..0xdc00).contains(&unit) {
                    let low = hex(at + 6).filter(|low| (0xdc00..0xe000).contains(low));
                    if low.is_some() {
                        out.push_str(&text[at..at + 12]);
                        at += 12;
                    } else {
                        out.push_str("\\ufffd");
                        changed = true;
                        at += 6;
                    }
                    continue;
                }
                if (0xdc00..0xe000).contains(&unit) {
                    out.push_str("\\ufffd");
                    changed = true;
                    at += 6;
                    continue;
                }
                out.push_str(&text[at..at + 6]);
                at += 6;
                continue;
            }
        }
        let ch = text[at..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        at += ch.len_utf8();
    }
    if changed { std::borrow::Cow::Owned(out) } else { std::borrow::Cow::Borrowed(text) }
}

fn json_parse_message(text: &str, error: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let detail = match error.classify() {
        Category::Eof => "Unexpected EOF".to_string(),
        _ => {
            let trimmed = text.trim_start();
            let message = error.to_string();
            if message.contains("key must be a string") {
                "Expected '}'".to_string()
            } else if message.contains("expected `,` or `}`") {
                "Expected '}' after property value in JSON object".to_string()
            } else if message.contains("expected `,` or `]`") {
                "Expected ']' after array element".to_string()
            } else if message.contains("expected value") {
                match trimmed.chars().next() {
                    Some(first) => {
                        let token: String = trimmed
                            .chars()
                            .take_while(|c| c.is_alphanumeric() || *c == '_')
                            .collect();
                        if token.is_empty() {
                            format!("Unrecognized token '{first}'")
                        } else {
                            format!("Unrecognized token '{token}'")
                        }
                    }
                    None => "Unexpected EOF".to_string(),
                }
            } else if message.contains("trailing characters") {
                "Unexpected data at the end of the JSON string".to_string()
            } else {
                "Unexpected token".to_string()
            }
        }
    };
    format!("JSON Parse error: {detail}")
}

struct Slot {
    kind: String,
    id: Option<String>,
    closed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reached {
    Nothing,
    Started,
    PartialOutput,
    ThinkingOnly,
    Output,
}

#[derive(Default)]
pub(crate) struct Progress {
    message: bool,
    open: bool,
    block: Option<usize>,
    stop_reason: Option<String>,
    terminal: bool,
    finished: usize,
    yielded: bool,
    block_finished: bool,
    output_shown: bool,
    open_text: bool,
    tool_use: bool,
    slots: HashMap<usize, Slot>,
}

impl Progress {
    pub(crate) fn observe(&mut self, event: &Value) -> Result<(), Fault> {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let index = event.get("index").and_then(Value::as_u64).map(|index| index as usize);
        match kind {
            "message_start" => {
                if !event.get("message").is_some_and(Value::is_object) {
                    return Err(Fault::Block(BlockState::Unreadable));
                }
                self.message = true;
                self.open = true;
            }
            "content_block_start" => {
                let Some(block) = event.get("content_block").filter(|block| block.is_object()) else {
                    self.terminal = false;
                    return Err(Fault::Block(BlockState::Unreadable));
                };
                let index = index.unwrap_or(0);
                let id = block.get("id").and_then(Value::as_str).map(str::to_string);
                if let Some(previous) = self.slots.get(&index) {
                    if previous.closed && previous.id.is_some() && previous.id == id {
                        return Err(Fault::Block(BlockState::Closed));
                    }
                }
                self.terminal = false;
                let block_kind = block.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                self.block = Some(index);
                self.open_text = block_kind == "text" && block.get("text").and_then(Value::as_str).is_some_and(|text| !text.is_empty());
                if block_kind != "thinking" && block_kind != "redacted_thinking" && block_kind != "fallback" {
                    self.output_shown = true;
                }
                if block_kind == "tool_use" {
                    self.tool_use = true;
                }
                self.slots.insert(index, Slot { kind: block_kind, id, closed: false });
            }
            "content_block_delta" => {
                let index = index.unwrap_or(0);
                let state = match self.slots.get(&index) {
                    None => Some(BlockState::Unstarted),
                    Some(slot) if slot.closed => Some(BlockState::Closed),
                    Some(_) => None,
                };
                if let Some(state) = state {
                    self.terminal = false;
                    return Err(Fault::Block(state));
                }
                let slot = &self.slots[&index];
                let delta = event.get("delta").filter(|delta| delta.is_object()).ok_or(Fault::Block(BlockState::Unreadable))?;
                let delta_kind = delta.get("type").and_then(Value::as_str).ok_or(Fault::Block(BlockState::Unreadable))?;
                let string_of = |key: &str| delta.get(key).and_then(Value::as_str).is_some();
                let mismatch = match delta_kind {
                    "input_json_delta" => !matches!(slot.kind.as_str(), "tool_use" | "server_tool_use") || !string_of("partial_json"),
                    "text_delta" => slot.kind != "text" || !string_of("text"),
                    "signature_delta" => slot.kind != "thinking" || !string_of("signature"),
                    "thinking_delta" => slot.kind != "redacted_thinking" && (slot.kind != "thinking" || !string_of("thinking")),
                    "citations_delta" => slot.kind == "text" && !delta.get("citation").is_some_and(Value::is_object),
                    _ => false,
                };
                if mismatch {
                    return Err(Fault::Block(BlockState::Unreadable));
                }
                if delta_kind == "text_delta" && delta["text"].as_str().is_some_and(|text| !text.is_empty()) {
                    self.open_text = true;
                }
            }
            "content_block_stop" => {
                let index = index.unwrap_or(0);
                let state = match self.slots.get(&index) {
                    None => Some(BlockState::Unstarted),
                    Some(slot) if slot.closed => Some(BlockState::Closed),
                    Some(_) => None,
                };
                if let Some(state) = state {
                    self.terminal = false;
                    return Err(Fault::Block(state));
                }
                self.block = None;
                if !self.message {
                    return Err(Fault::NoMessage);
                }
                let slot = self.slots.get_mut(&index).expect("checked above");
                slot.closed = true;
                self.finished += 1;
                if slot.kind != "fallback" {
                    self.block_finished = true;
                }
                if !matches!(slot.kind.as_str(), "thinking" | "redacted_thinking" | "fallback") {
                    self.output_shown = true;
                }
            }
            "message_delta" => {
                if !event.get("delta").is_some_and(Value::is_object) {
                    return Err(Fault::Block(BlockState::Unreadable));
                }
                if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(reason.to_string());
                    self.terminal = true;
                }
            }
            "message_stop" => self.open = false,
            _ => return Ok(()),
        }
        self.yielded = true;
        Ok(())
    }

    pub(crate) fn complete(&self) -> bool {
        self.stop_reason.is_some() && self.terminal && self.block.is_none()
    }

    pub(crate) fn reached(&self) -> Reached {
        if self.block_finished {
            if self.output_shown { Reached::Output } else { Reached::ThinkingOnly }
        } else if self.output_shown {
            Reached::PartialOutput
        } else if self.yielded {
            Reached::Started
        } else {
            Reached::Nothing
        }
    }

    pub(crate) fn output_shown(&self) -> bool {
        self.output_shown
    }

    pub(crate) fn open_block(&self) -> Option<usize> {
        self.block
    }

    pub(crate) fn tool_use(&self) -> bool {
        self.tool_use
    }

    pub(crate) fn stop_reason_received(&self) -> bool {
        self.stop_reason.is_some()
    }

    pub(crate) fn end_of_stream(&self) -> Result<(), Fault> {
        if self.open && self.block.is_some() {
            return Err(Fault::Truncated);
        }
        if !self.message || (self.finished == 0 && self.stop_reason.is_none()) {
            return Err(Fault::NoEvents);
        }
        if self.open && !(self.stop_reason.is_some() && self.terminal) {
            return Err(Fault::Truncated);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    OutputFiltered,
    Overloaded,
    ServerError,
    TimedOut,
    Truncated,
    ConnectionLost,
    Malformed,
    BadRequest,
    Unknown,
}

pub(crate) const CONTENT_FILTER_MESSAGE: &str = "Output blocked by content filtering policy";

pub(crate) fn cause_of(fault: &Fault) -> Cause {
    match fault {
        Fault::Api { message, .. } if message.contains(CONTENT_FILTER_MESSAGE) => Cause::OutputFiltered,
        Fault::Api { .. } if fault.api_type() == Some("overloaded_error") => Cause::Overloaded,
        Fault::Api { .. } if fault.api_type() == Some("timeout_error") => Cause::TimedOut,
        Fault::Api { .. } if fault.api_type() == Some("api_error") => Cause::ServerError,
        Fault::Truncated => Cause::Truncated,
        Fault::Connection => Cause::ConnectionLost,
        Fault::Damaged(_) | Fault::Unparsable(_) | Fault::Block(_) | Fault::Undecodable(_) => Cause::Malformed,
        Fault::Api { .. } => Cause::BadRequest,
        Fault::NoMessage | Fault::Decode(_) | Fault::NoEvents => Cause::Unknown,
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Counts {
    pub retries: u32,
    pub overloaded: u32,
    pub truncations: u32,
    pub after_thinking_only: u32,
    pub output_filtered: u32,
    pub tried_without_streaming: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub max_retries: u32,
    pub max_overloaded: u32,
    pub max_output_filtered: u32,
    pub has_fallback_model: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Retry,
    RetryWithoutStreaming,
    KeepPartial,
    UseFallbackModel,
    Fail,
}

fn spend_retry(counts: Counts, limits: Limits, otherwise: (Decision, Counts)) -> (Decision, Counts) {
    if counts.retries < limits.max_retries {
        (Decision::Retry, Counts { retries: counts.retries + 1, ..counts })
    } else {
        otherwise
    }
}

fn without_streaming(counts: Counts, limits: Limits, allowed: bool) -> (Decision, Counts) {
    if !allowed || (counts.tried_without_streaming && counts.retries >= limits.max_retries) {
        return (Decision::Fail, counts);
    }
    (
        Decision::RetryWithoutStreaming,
        Counts { retries: (counts.retries + 1).min(limits.max_retries), tried_without_streaming: true, ..counts },
    )
}

fn spend_counter(
    counter: fn(&mut Counts) -> &mut u32,
    cap: u32,
    counts: Counts,
    limits: Limits,
    otherwise: (Decision, Counts),
) -> (Decision, Counts) {
    let mut next = counts;
    if *counter(&mut next) < cap {
        *counter(&mut next) += 1;
        spend_retry(next, limits, otherwise)
    } else {
        otherwise
    }
}

fn overloaded(counts: Counts, limits: Limits, allowed: Option<bool>) -> (Decision, Counts) {
    let counts = Counts { overloaded: counts.overloaded + 1, ..counts };
    let plain = match allowed {
        Some(allowed) => without_streaming(counts, limits, allowed),
        None => (Decision::Fail, counts),
    };
    if counts.overloaded < limits.max_overloaded {
        return spend_retry(counts, limits, plain);
    }
    if limits.has_fallback_model {
        return (Decision::UseFallbackModel, counts);
    }
    if allowed.is_some() {
        return plain;
    }
    spend_retry(counts, limits, (Decision::Fail, counts))
}

pub(crate) fn decide(
    cause: Cause,
    reached: Reached,
    stop_reason_received: bool,
    counts: Counts,
    limits: Limits,
    allowed: bool,
) -> (Decision, Counts) {
    let fail = (Decision::Fail, counts);
    let keep = (Decision::KeepPartial, counts);
    let plain = without_streaming(counts, limits, allowed);
    let sealed = stop_reason_received;
    match cause {
        Cause::OutputFiltered => {
            return if matches!(reached, Reached::Nothing | Reached::Started) && !sealed {
                spend_counter(|c| &mut c.output_filtered, limits.max_output_filtered, counts, limits, fail)
            } else {
                fail
            };
        }
        _ => {}
    }
    if reached == Reached::Output {
        return if matches!(cause, Cause::BadRequest | Cause::Unknown) { fail } else { keep };
    }
    if reached == Reached::ThinkingOnly {
        return match cause {
            Cause::ConnectionLost | Cause::Truncated | Cause::Malformed => {
                if sealed { keep } else { spend_counter(|c| &mut c.after_thinking_only, 2, counts, limits, keep) }
            }
            Cause::ServerError | Cause::TimedOut => {
                if sealed {
                    fail
                } else if limits.has_fallback_model {
                    (Decision::UseFallbackModel, counts)
                } else {
                    let cap = if cause == Cause::TimedOut { 1 } else { 2 };
                    spend_counter(|c| &mut c.after_thinking_only, cap, counts, limits, fail)
                }
            }
            Cause::Overloaded => if sealed { fail } else { overloaded(counts, limits, Some(allowed)) },
            Cause::BadRequest | Cause::Unknown | Cause::OutputFiltered => fail,
        };
    }
    match cause {
        Cause::Overloaded => {
            if reached == Reached::PartialOutput {
                without_streaming(Counts { overloaded: counts.overloaded + 1, ..counts }, limits, allowed)
            } else {
                overloaded(counts, limits, Some(allowed))
            }
        }
        Cause::Truncated => {
            if sealed { plain } else { spend_counter(|c| &mut c.truncations, 1, counts, limits, plain) }
        }
        Cause::ConnectionLost => {
            if sealed { plain } else { spend_retry(counts, limits, plain) }
        }
        Cause::ServerError | Cause::TimedOut | Cause::Malformed | Cause::BadRequest | Cause::Unknown => plain,
        Cause::OutputFiltered => fail,
    }
}

pub(crate) fn fallback_cause(fault: &Fault) -> &'static str {
    match fault {
        Fault::Truncated => "stream_truncated",
        Fault::Connection => "stale_connection",
        Fault::NoEvents => "no_events",
        Fault::Block(_) => "malformed_stream",
        _ => "other",
    }
}

#[derive(Debug)]
pub(crate) enum Resolution {
    Complete,
    Retry { delay: std::time::Duration, visible: Option<(u32, u32)> },
    Plain,
    Keep { text: String, output: bool, open_block: Option<usize> },
    Fail,
}

pub(crate) fn resolve(
    fault: &Fault,
    progress: &Progress,
    counts: &mut Counts,
    limits: Limits,
    allowed: bool,
    backoff: &dyn Fn(u32) -> std::time::Duration,
) -> Resolution {
    let cause = cause_of(fault);
    // A connection cut leaves a usable text prefix, never a usable partial
    // tool call. A stream that ended cleanly inside a block is asked again.
    let reached = if progress.open_text && cause == Cause::ConnectionLost {
        Reached::Output
    } else {
        progress.reached()
    };
    let sealed = progress.stop_reason_received();
    if progress.complete()
        && (matches!(cause, Cause::ConnectionLost | Cause::Truncated)
            || (matches!(cause, Cause::Overloaded | Cause::ServerError | Cause::TimedOut) && reached == Reached::Output))
    {
        return Resolution::Complete;
    }
    let (decision, next) = decide(cause, reached, sealed, *counts, limits, allowed);
    *counts = next;
    let thinking_only_overload = reached == Reached::ThinkingOnly && cause == Cause::Overloaded && !sealed;
    if reached == Reached::Output || (reached == Reached::ThinkingOnly && !thinking_only_overload) {
        return match decision {
            Decision::Fail | Decision::UseFallbackModel => Resolution::Fail,
            Decision::Retry => {
                // A thinking-only reply is streamed again: a server failure
                // waits its backoff, anything else a hundred milliseconds
                // per retry spent on it.
                let delay = if matches!(cause, Cause::ServerError | Cause::TimedOut) {
                    backoff(counts.after_thinking_only)
                } else {
                    std::time::Duration::from_millis(100 * u64::from(counts.after_thinking_only))
                };
                Resolution::Retry { delay, visible: None }
            }
            _ if progress.complete() => Resolution::Complete,
            _ => Resolution::Keep {
                text: cut_text(progress.output_shown(), cause, fault),
                output: progress.output_shown(),
                open_block: progress.open_block(),
            },
        };
    }
    match (cause, decision) {
        (Cause::OutputFiltered, Decision::Retry) => Resolution::Retry { delay: std::time::Duration::ZERO, visible: None },
        (Cause::Truncated | Cause::ConnectionLost, Decision::Retry) => {
            let attempt = counts.retries.max(1);
            Resolution::Retry { delay: backoff(attempt), visible: Some((attempt, limits.max_retries)) }
        }
        (Cause::Overloaded, Decision::Retry) => {
            Resolution::Retry { delay: backoff(counts.overloaded), visible: None }
        }
        (_, Decision::Retry) => Resolution::Retry { delay: backoff(counts.retries.max(1)), visible: None },
        (_, Decision::RetryWithoutStreaming) => Resolution::Plain,
        _ => Resolution::Fail,
    }
}

pub(crate) fn fault_failure(fault: &Fault) -> (String, Option<u16>, &'static str) {
    let status = match fault {
        Fault::Api { error_type, .. } => match error_type.as_deref() {
            Some("overloaded_error") => Some(529),
            Some("rate_limit_error") => Some(429),
            _ => None,
        },
        _ => None,
    };
    let kind = match status {
        Some(429) => "rate_limit",
        _ => "unknown",
    };
    let text = match fault {
        Fault::Truncated => {
            "Connection to the API was lost (StreamTruncated). This is usually temporary \u{2014} try again.".to_string()
        }
        Fault::Connection => {
            "Connection to the API was lost (ECONNRESET). This is usually temporary \u{2014} try again.".to_string()
        }
        Fault::Undecodable(code) => undecodable_text(code),
        // A damaged or unparsable event that ends the query names the event, not the damage.
        Fault::Damaged(_) | Fault::Unparsable(_) => "Stream event unreadable".to_string(),
        other => other.message(),
    };
    (format!("API Error: {text}"), status, kind)
}

pub(crate) fn retry_line(fault: &Fault) -> String {
    match fault {
        Fault::Truncated => "Connection closed before the response finished".to_string(),
        Fault::Connection => "Connection dropped (ECONNRESET)".to_string(),
        other => other.message(),
    }
}

pub(crate) fn cut_text(output: bool, cause: Cause, fault: &Fault) -> String {
    let unreadable = matches!(fault, Fault::Block(BlockState::Unstarted | BlockState::Closed));
    let malformed = cause == Cause::Malformed;
    let server = matches!(cause, Cause::ServerError | Cause::TimedOut | Cause::Overloaded);
    let line = if output {
        if server {
            "Server error mid-response. The response above may be incomplete."
        } else if malformed {
            if unreadable {
                "Part of the response never arrived. The response above may be incomplete."
            } else {
                "The response stream was malformed. The response above may be incomplete."
            }
        } else {
            "Connection lost mid-response. The response above may be incomplete."
        }
    } else if malformed {
        if unreadable {
            "Part of the response never arrived and no response was produced. Try again."
        } else {
            "The response stream was malformed and no response was produced. Try again."
        }
    } else {
        "Connection lost before a response was produced. Try again."
    };
    format!("API Error: {line}")
}

pub(crate) const CUT_NUDGE: &str = "Your response above was cut off mid-stream. Resume directly from where it stops \u{2014} no apology, no recap. If none of it survived, answer the request from the start.";
pub(crate) const CUT_NUDGE_SUBAGENT: &str = "Your response above was cut off mid-stream and only your next message is delivered. Write the complete response again from the start \u{2014} no apology, no mention of the cut-off.";
pub(crate) const CUT_RECOVERIES: u32 = 3;
/// The most waited retries a server-error cut gets, whatever
/// `CLAUDE_CODE_MAX_RETRIES` or the retry watchdog allow.
const SERVER_CUT_RETRY_CEILING: u32 = 15;

/// `streamCutError`: a server error (not a timeout) that cut a reply after
/// some of it showed. Its recovery waits between tries, up to the retry limit.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerCut {
    pub overloaded: bool,
    pub message: String,
}

impl ServerCut {
    /// The `error` the retry event names: a stream's error has no status.
    pub(crate) fn kind(&self) -> &'static str {
        if self.overloaded { "overloaded" } else { "unknown" }
    }
}

pub(crate) fn server_cut(fault: &Fault, output: bool) -> Option<ServerCut> {
    let cause = cause_of(fault);
    (output && matches!(fault, Fault::Api { .. }) && matches!(cause, Cause::ServerError | Cause::Overloaded))
        .then(|| ServerCut { overloaded: cause == Cause::Overloaded, message: fault.message() })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CutWait {
    pub attempt: u32,
    pub max_retries: u32,
    pub delay: std::time::Duration,
}

/// The wait before the next try after `spent` server-error cuts, or `None`
/// once the tries are spent. An overloaded cut takes the overload backoff
/// from its second try on.
pub(crate) fn plan_server_cut(
    spent: u32,
    max_retries: u32,
    overloaded: bool,
    backoff: &dyn Fn(u32, bool) -> std::time::Duration,
) -> Option<CutWait> {
    let attempt = spent + 1;
    let max_retries = max_retries.min(SERVER_CUT_RETRY_CEILING);
    (attempt <= max_retries).then(|| CutWait { attempt, max_retries, delay: backoff(attempt, overloaded && attempt > 1) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frames(text: &str) -> Vec<Frame> {
        let mut splitter = FrameSplitter::default();
        let mut out = Vec::new();
        splitter.push(text.as_bytes(), &mut out);
        splitter.finish(&mut out);
        out
    }

    fn sse(event: &str, data: Value) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    fn start() -> String {
        sse("message_start", json!({"type": "message_start", "message": {"id": "m", "content": []}}))
    }

    fn block_start() -> String {
        sse("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}))
    }

    fn delta(text: &str) -> Value {
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}})
    }

    fn run(text: &str) -> Result<(), Fault> {
        let mut guard = Guard::with(true);
        for frame in frames(text) {
            guard.observe(&frame)?;
        }
        Ok(())
    }

    #[test]
    fn frames_keep_raw_lines_and_drop_an_unterminated_tail() {
        let found = frames("event: ping\ndata: {}\n\nevent: message_stop\ndata: {}\n");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].raw, vec!["event: ping".to_string(), "data: {}".to_string()]);
        assert_eq!(frames("data: a\ndata: b\n\n")[0].data, "a\nb");
        assert_eq!(frames(": comment\nevent: x\n\n")[0].raw, vec![": comment".to_string(), "event: x".to_string()]);
    }

    #[test]
    fn carriage_returns_end_lines_and_a_split_crlf_is_one_terminator() {
        let mut splitter = FrameSplitter::default();
        let mut out = Vec::new();
        splitter.push(b"event: ping\r", &mut out);
        splitter.push(b"\ndata: {}\r\n\r", &mut out);
        splitter.push(b"\n", &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].event.as_deref(), Some("ping"));
    }

    #[test]
    fn a_damaged_field_name_is_refused_once_the_stream_is_armed() {
        let mut text = start() + &block_start();
        text += &sse("content_block_delta", delta("a"));
        for broken in ["event: content_block_d\0elta", "event: content_block_d\u{fffd}elta"] {
            let damaged = format!("{text}{broken}\ndata: {}\n\n", delta("b"));
            assert_eq!(run(&damaged), Err(Fault::Damaged(Damage::DamagedLine)));
        }
        let data = format!("{text}event: content_block_delta\ndata: {}\n\n", delta("a\u{fffd}b"));
        assert_eq!(run(&data), Ok(()));
    }

    #[test]
    fn quoted_nameless_and_one_letter_off_names_are_refused() {
        let base = start() + &block_start() + &sse("content_block_delta", delta("a"));
        let quoted = format!("{base}event: \"content_block_delta\"\ndata: {}\n\n", delta("b"));
        assert_eq!(run(&quoted), Err(Fault::Damaged(Damage::QuotedName)));
        let nameless = format!("{base}data: {}\n\n", delta("b"));
        assert_eq!(run(&nameless), Err(Fault::Damaged(Damage::NamelessEvent)));
        for name in ["content_block_delt", "content_block_deltaa", "content_block_dalta"] {
            let off = format!("{base}event: {name}\ndata: {}\n\n", delta("b"));
            assert_eq!(run(&off), Err(Fault::Damaged(Damage::NameOneLetterOff)), "{name}");
        }
        let two = format!("{base}event: content_block_dxxta\ndata: {}\n\n", delta("b"));
        assert_eq!(run(&two), Ok(()));
    }

    #[test]
    fn a_ping_carrying_an_event_is_a_joined_frame() {
        let base = start() + &block_start() + &sse("content_block_delta", delta("a"));
        let joined = format!("{base}event: ping\ndata: {}\n\n", delta("b"));
        assert_eq!(run(&joined), Err(Fault::Damaged(Damage::JoinedPing)));
        let plain = format!("{base}event: ping\ndata: {{\"type\":\"ping\"}}\n\n");
        assert_eq!(run(&plain), Ok(()));
    }

    #[test]
    fn nothing_is_checked_before_the_first_block_or_after_the_message_ends() {
        let early = start() + "event: content_block_d\0elta\ndata: {}\n\n";
        assert_eq!(run(&early), Ok(()));
        let mut guard = Guard::with(false);
        let text = start() + &block_start() + "event: \"x\"\ndata: {}\n\n";
        for frame in frames(&text) {
            assert!(guard.observe(&frame).is_ok());
        }
    }

    #[test]
    fn unparsable_data_of_a_known_event_is_a_syntax_error() {
        let text = start() + &block_start() + "event: content_block_delta\ndata: {not json\n\n";
        assert_eq!(run(&text), Err(Fault::Unparsable("JSON Parse error: Expected '}'".to_string())));
    }

    #[test]
    fn a_lone_surrogate_escape_is_read_as_a_replacement_character() {
        let value = parse_json(r#"{"text":"a\ud800b\ud83d\ude00c\udc00"}"#).unwrap();
        assert_eq!(value["text"], "a\u{fffd}b\u{1f600}c\u{fffd}");
        assert_eq!(replace_lone_surrogates("plain \\\\ud800"), "plain \\\\ud800");
    }

    #[test]
    fn progress_follows_the_reply_and_judges_its_end() {
        let mut progress = Progress::default();
        let events = [
            json!({"type": "message_start", "message": {}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            delta("a"),
        ];
        for event in &events {
            progress.observe(event).unwrap();
        }
        assert_eq!(progress.reached(), Reached::PartialOutput);
        assert_eq!(progress.end_of_stream(), Err(Fault::Truncated));
        progress.observe(&json!({"type": "content_block_stop", "index": 0})).unwrap();
        assert_eq!(progress.reached(), Reached::Output);
        assert_eq!(progress.end_of_stream(), Err(Fault::Truncated));
        progress.observe(&json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}})).unwrap();
        assert!(progress.complete());
        assert_eq!(progress.end_of_stream(), Ok(()));
    }

    #[test]
    fn a_stream_with_nothing_in_it_has_no_events() {
        let mut progress = Progress::default();
        assert_eq!(progress.end_of_stream(), Err(Fault::NoEvents));
        progress.observe(&json!({"type": "message_start", "message": {}})).unwrap();
        assert_eq!(progress.end_of_stream(), Err(Fault::NoEvents));
    }

    #[test]
    fn block_events_must_fit_the_blocks_seen() {
        let mut progress = Progress::default();
        progress.observe(&json!({"type": "message_start", "message": {}})).unwrap();
        assert_eq!(progress.observe(&delta("x")), Err(Fault::Block(BlockState::Unstarted)));
        progress
            .observe(&json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t", "name": "n"}}))
            .unwrap();
        assert_eq!(progress.observe(&delta("x")), Err(Fault::Block(BlockState::Unreadable)));
        progress.observe(&json!({"type": "content_block_stop", "index": 0})).unwrap();
        assert_eq!(progress.observe(&delta("x")), Err(Fault::Block(BlockState::Closed)));
    }

    fn limits(max_retries: u32) -> Limits {
        Limits { max_retries, max_overloaded: 3, max_output_filtered: 1, has_fallback_model: false }
    }

    #[test]
    fn a_truncated_stream_is_streamed_once_more_then_asked_plainly() {
        let counts = Counts::default();
        let (first, counts) = decide(Cause::Truncated, Reached::PartialOutput, false, counts, limits(10), true);
        assert_eq!(first, Decision::Retry);
        let (second, _) = decide(Cause::Truncated, Reached::PartialOutput, false, counts, limits(10), true);
        assert_eq!(second, Decision::RetryWithoutStreaming);
    }

    #[test]
    fn disconnect_keeps_an_unfinished_text_block_but_retries_an_empty_one() {
        let mut progress = Progress::default();
        progress.observe(&json!({"type":"message_start","message":{}})).unwrap();
        progress.observe(&json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})).unwrap();
        let resolution = |progress: &Progress, fault| resolve(&fault, progress, &mut Counts::default(), limits(10), true, &|_| std::time::Duration::ZERO);
        assert!(matches!(resolution(&progress, Fault::Connection), Resolution::Retry { .. }));
        progress.observe(&delta("visible")).unwrap();
        assert!(matches!(resolution(&progress, Fault::Connection), Resolution::Keep { output: true, open_block: Some(0), .. }));
    }

    #[test]
    fn a_stream_that_ends_inside_a_text_block_is_retried_then_asked_plainly() {
        let mut progress = Progress::default();
        progress.observe(&json!({"type":"message_start","message":{}})).unwrap();
        progress.observe(&json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})).unwrap();
        progress.observe(&delta("par")).unwrap();
        assert_eq!(progress.end_of_stream(), Err(Fault::Truncated));
        let mut counts = Counts::default();
        let zero = |_: u32| std::time::Duration::ZERO;
        let first = resolve(&Fault::Truncated, &progress, &mut counts, limits(1), true, &zero);
        assert!(matches!(first, Resolution::Retry { visible: Some((1, 1)), .. }), "{first:?}");
        counts.retries = 1;
        assert!(matches!(resolve(&Fault::Truncated, &progress, &mut counts.clone(), limits(1), true, &zero), Resolution::Plain));
        assert!(matches!(resolve(&Fault::Truncated, &progress, &mut counts, limits(1), false, &zero), Resolution::Fail));
        assert_eq!(
            fault_failure(&Fault::Truncated).0,
            "API Error: Connection to the API was lost (StreamTruncated). This is usually temporary \u{2014} try again."
        );
    }

    #[test]
    fn a_damaged_or_unparsable_event_that_ends_the_query_is_unreadable() {
        for fault in [Fault::Damaged(Damage::DamagedLine), Fault::Unparsable("JSON Parse error: Expected '}'".into())] {
            assert_eq!(fault_failure(&fault).0, "API Error: Stream event unreadable");
        }
    }

    #[test]
    fn a_stream_that_delivered_a_block_keeps_it() {
        let (decision, _) = decide(Cause::Truncated, Reached::Output, false, Counts::default(), limits(10), true);
        assert_eq!(decision, Decision::KeepPartial);
        let (decision, _) = decide(Cause::BadRequest, Reached::Output, false, Counts::default(), limits(10), true);
        assert_eq!(decision, Decision::Fail);
    }

    #[test]
    fn malformed_and_empty_streams_go_straight_to_the_plain_request_unless_it_is_off() {
        for cause in [Cause::Malformed, Cause::Unknown] {
            let (decision, counts) = decide(cause, Reached::Started, false, Counts::default(), limits(10), true);
            assert_eq!(decision, Decision::RetryWithoutStreaming);
            assert!(counts.tried_without_streaming);
            let (decision, _) = decide(cause, Reached::Started, false, Counts::default(), limits(10), false);
            assert_eq!(decision, Decision::Fail);
        }
    }

    #[test]
    fn the_content_filter_is_retried_once() {
        let (first, counts) = decide(Cause::OutputFiltered, Reached::Started, false, Counts::default(), limits(10), true);
        assert_eq!(first, Decision::Retry);
        let (second, _) = decide(Cause::OutputFiltered, Reached::Started, false, counts, limits(10), true);
        assert_eq!(second, Decision::Fail);
    }

    #[test]
    fn overloaded_streams_retry_to_the_budget_then_ask_plainly() {
        let (first, counts) = decide(Cause::Overloaded, Reached::Started, false, Counts::default(), limits(1), true);
        assert_eq!(first, Decision::Retry);
        let (second, _) = decide(Cause::Overloaded, Reached::Started, false, counts, limits(1), true);
        assert_eq!(second, Decision::RetryWithoutStreaming);
        let (second, _) = decide(Cause::Overloaded, Reached::Started, false, counts, limits(1), false);
        assert_eq!(second, Decision::Fail);
    }

    #[test]
    fn thinking_only_replies_are_retried_twice_then_kept() {
        let mut counts = Counts::default();
        for _ in 0..2 {
            let (decision, next) = decide(Cause::Truncated, Reached::ThinkingOnly, false, counts, limits(10), true);
            assert_eq!(decision, Decision::Retry);
            counts = next;
        }
        let (decision, _) = decide(Cause::Truncated, Reached::ThinkingOnly, false, counts, limits(10), true);
        assert_eq!(decision, Decision::KeepPartial);
    }

    #[test]
    fn the_cut_line_names_what_was_lost() {
        let text = cut_text(true, Cause::Truncated, &Fault::Truncated);
        assert_eq!(text, "API Error: Connection lost mid-response. The response above may be incomplete.");
        let text = cut_text(false, Cause::Truncated, &Fault::Truncated);
        assert_eq!(text, "API Error: Connection lost before a response was produced. Try again.");
        let fault = Fault::Api { error_type: Some("api_error".into()), message: "x".into() };
        assert_eq!(
            cut_text(true, Cause::ServerError, &fault),
            "API Error: Server error mid-response. The response above may be incomplete."
        );
    }

    #[test]
    fn only_a_server_error_after_output_waits_before_the_next_try() {
        let api = |kind: &str| Fault::Api { error_type: Some(kind.into()), message: format!("{kind} cut") };
        let cut = server_cut(&api("api_error"), true).unwrap();
        assert_eq!((cut.overloaded, cut.kind(), cut.message.as_str()), (false, "unknown", "api_error cut"));
        let cut = server_cut(&api("overloaded_error"), true).unwrap();
        assert_eq!((cut.overloaded, cut.kind()), (true, "overloaded"));
        // A timeout, a lost connection, a malformed stream or a cut before
        // any output takes the plain recovery.
        assert_eq!(server_cut(&api("timeout_error"), true), None);
        assert_eq!(server_cut(&api("api_error"), false), None);
        assert_eq!(server_cut(&Fault::Truncated, true), None);
        assert_eq!(server_cut(&Fault::Connection, true), None);
        assert_eq!(server_cut(&Fault::Damaged(Damage::DamagedLine), true), None);
        let filtered = Fault::Api { error_type: Some("api_error".into()), message: CONTENT_FILTER_MESSAGE.into() };
        assert_eq!(server_cut(&filtered, true), None);
    }

    #[test]
    fn server_cut_tries_go_up_to_the_retry_limit_with_backoff() {
        let backoff = |attempt: u32, overloaded: bool| {
            std::time::Duration::from_millis(u64::from(attempt) * if overloaded { 1000 } else { 1 })
        };
        let wait = plan_server_cut(0, 10, false, &backoff).unwrap();
        assert_eq!((wait.attempt, wait.max_retries, wait.delay.as_millis()), (1, 10, 1));
        assert_eq!(plan_server_cut(9, 10, false, &backoff).map(|wait| wait.attempt), Some(10));
        assert_eq!(plan_server_cut(10, 10, false, &backoff), None);
        assert_eq!(plan_server_cut(0, 0, false, &backoff), None);
        // The retry watchdog's 300 tries still stop at fifteen.
        assert_eq!(plan_server_cut(14, 300, false, &backoff).map(|wait| (wait.attempt, wait.max_retries)), Some((15, 15)));
        assert_eq!(plan_server_cut(15, 300, false, &backoff), None);
        // An overloaded cut takes the overload backoff from its second try.
        assert_eq!(plan_server_cut(0, 10, true, &backoff).unwrap().delay.as_millis(), 1);
        assert_eq!(plan_server_cut(1, 10, true, &backoff).unwrap().delay.as_millis(), 2000);
    }
}
