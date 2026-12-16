use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::{json, Value};

use crate::api::{ContentBlock, Message};
use crate::tools::Runtime;

pub(crate) const DEVICE_REPORT: &str = "<remote-control-device-report/>";
pub(crate) const AUTHORED_BY_OTHERS: &str = "<artifact-content-authored-by-others/>";
const ALL: [&str; 2] = [AUTHORED_BY_OTHERS, DEVICE_REPORT];

pub(crate) fn holds(message: &Message, marker: &str) -> bool {
    serde_json::to_value(&message.content).is_ok_and(|content| within(&content, marker))
}

fn within(value: &Value, marker: &str) -> bool {
    match value {
        Value::String(text) => text.contains(marker),
        Value::Array(items) => items.iter().any(|item| within(item, marker)),
        Value::Object(fields) => fields.values().any(|field| within(field, marker)),
        _ => false,
    }
}

pub(crate) fn in_text(text: &str) -> Vec<&'static str> {
    ALL.into_iter().filter(|marker| text.contains(marker)).collect()
}

pub(crate) fn strip_leading(text: &str) -> &str {
    ALL.into_iter().fold(text, |text, marker| {
        text.strip_prefix(marker).and_then(|rest| rest.strip_prefix('\n')).unwrap_or(text)
    })
}

pub(crate) fn held_by(messages: &[Message]) -> Vec<&'static str> {
    ALL.into_iter().filter(|marker| messages.iter().any(|message| holds(message, marker))).collect()
}

fn add(into: &mut Vec<&'static str>, markers: impl IntoIterator<Item = &'static str>) {
    for marker in markers {
        if !into.contains(&marker) {
            into.push(marker);
        }
    }
}

#[derive(Default)]
pub(crate) struct Tracker {
    read: usize,
    held: Vec<&'static str>,
}

impl Tracker {
    pub(crate) fn update(&mut self, messages: &[Message]) -> &[&'static str] {
        if messages.len() < self.read {
            *self = Self::default();
        }
        for message in &messages[self.read..] {
            if self.held.len() == ALL.len() {
                break;
            }
            let Ok(content) = serde_json::to_value(&message.content) else { continue };
            for marker in ALL {
                if !self.held.contains(&marker) && within(&content, marker) {
                    self.held.push(marker);
                }
            }
        }
        self.held.sort_by_key(|marker| ALL.iter().position(|known| known == marker));
        self.read = messages.len();
        &self.held
    }
}

#[derive(Default)]
struct Recorded {
    inherited: HashMap<String, Vec<&'static str>>,
    from_scripts: HashMap<String, Vec<&'static str>>,
    prior: HashMap<String, Vec<&'static str>>,
    main_scripts: HashMap<usize, Vec<&'static str>>,
}

static RECORDED: LazyLock<parking_lot::Mutex<Recorded>> = LazyLock::new(Default::default);

static MODS_READ: LazyLock<parking_lot::Mutex<Vec<&'static str>>> = LazyLock::new(Default::default);

fn main_key(rt: &Runtime) -> usize {
    rt as *const Runtime as usize
}

impl Recorded {
    fn ose(&self, agent: &str, mods_read: &[&'static str]) -> Vec<&'static str> {
        let mut out = Vec::new();
        add(&mut out, self.prior.get(agent).into_iter().flatten().copied());
        add(&mut out, self.inherited.get(agent).into_iter().flatten().copied());
        add(&mut out, mods_read.iter().copied());
        out
    }

    fn carry(&mut self, agent: &str, parent: Option<&str>, held: &[&'static str], scripts: &[&'static str], mods_read: &[&'static str]) {
        let mut from_scripts = self.from_scripts.get(agent).cloned().unwrap_or_default();
        add(&mut from_scripts, scripts.iter().copied());
        add(&mut from_scripts, parent.and_then(|parent| self.from_scripts.get(parent)).into_iter().flatten().copied());
        if !from_scripts.is_empty() {
            self.from_scripts.insert(agent.to_string(), from_scripts);
        }
        let mut carried = self.inherited.get(agent).cloned().unwrap_or_default();
        add(&mut carried, scripts.iter().copied());
        if let Some(parent) = parent {
            add(&mut carried, self.ose(parent, mods_read));
        }
        add(&mut carried, held.iter().copied());
        self.inherited.insert(agent.to_string(), carried);
    }
}

pub(crate) fn carry_into(agent: &str, parent_agent: Option<&str>, parent_held: &[&'static str], scripts: &[&'static str]) {
    let mods_read = mods_read();
    RECORDED.lock().carry(agent, parent_agent, parent_held, scripts, &mods_read);
}

pub(crate) fn note_prior(agent: &str, transcript: &[Message], prompt: &str) {
    let mut found = held_by(transcript);
    add(&mut found, in_text(prompt));
    let mut recorded = RECORDED.lock();
    add(&mut found, recorded.prior.get(agent).into_iter().flatten().copied());
    if !found.is_empty() {
        recorded.prior.insert(agent.to_string(), found);
    }
}

pub(crate) fn carried(agent: &str) -> Vec<&'static str> {
    let mods_read = mods_read();
    RECORDED.lock().ose(agent, &mods_read)
}

pub(crate) fn report_carried(agent: &str) -> Vec<&'static str> {
    let recorded = RECORDED.lock();
    let mut out = recorded.prior.get(agent).cloned().unwrap_or_default();
    add(&mut out, recorded.from_scripts.get(agent).into_iter().flatten().copied());
    out
}

pub(crate) fn script_markers(rt: &Runtime) -> Vec<&'static str> {
    let recorded = RECORDED.lock();
    match rt.agent_task_id() {
        Some(agent) => recorded.from_scripts.get(agent).cloned().unwrap_or_default(),
        None => {
            let mut out = recorded.main_scripts.get(&main_key(rt)).cloned().unwrap_or_default();
            drop(recorded);
            add(&mut out, mods_read());
            out
        }
    }
}

pub(crate) fn in_script_call(content: &str, blocks: Option<&Value>, result: Option<&Value>, error: Option<&str>) -> Vec<&'static str> {
    let mut texts = vec![content.to_string()];
    for block in blocks.and_then(Value::as_array).into_iter().flatten() {
        texts.extend(block.get("text").and_then(Value::as_str).map(str::to_string));
    }
    match result {
        Some(Value::String(text)) => texts.push(text.clone()),
        Some(Value::Object(fields)) => texts.extend(fields.values().filter_map(Value::as_str).map(str::to_string)),
        _ => {}
    }
    texts.extend(error.map(str::to_string));
    in_text(&texts.join("\n"))
}

pub(crate) fn note_script_call(rt: &Runtime, found: &[&'static str]) {
    if found.is_empty() {
        return;
    }
    let mods_read = mods_read();
    let mut recorded = RECORDED.lock();
    match rt.agent_task_id() {
        Some(agent) => recorded.carry(agent, None, &[], found, &mods_read),
        None => add(recorded.main_scripts.entry(main_key(rt)).or_default(), found.iter().copied()),
    }
}

static SCRIPT_CALLS: LazyLock<parking_lot::Mutex<HashMap<String, Vec<&'static str>>>> = LazyLock::new(Default::default);

pub(crate) struct ScriptCall {
    id: String,
    launches: bool,
}

impl Drop for ScriptCall {
    fn drop(&mut self) {
        if !self.launches {
            SCRIPT_CALLS.lock().remove(&self.id);
        }
    }
}

pub(crate) fn script_call(rt: &Runtime, id: &str, tool: &str) -> Option<ScriptCall> {
    let carried = script_markers(rt);
    if carried.is_empty() {
        return None;
    }
    SCRIPT_CALLS.lock().insert(id.to_string(), carried);
    Some(ScriptCall { id: id.to_string(), launches: matches!(tool, "Agent" | "Task") })
}

pub(crate) fn take_script_call(id: &str) -> Vec<&'static str> {
    SCRIPT_CALLS.lock().remove(id).unwrap_or_default()
}

pub(crate) fn mods_read() -> Vec<&'static str> {
    MODS_READ.lock().clone()
}

pub(crate) fn note_mods_read(found: &[&'static str]) {
    if found.is_empty() {
        return;
    }
    add(&mut MODS_READ.lock(), found.iter().copied());
}

pub(crate) fn note_mods_read_named(names: &[String]) {
    let found: Vec<&'static str> = ALL.into_iter().filter(|marker| names.iter().any(|name| name == marker)).collect();
    note_mods_read(&found);
}

fn strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
        Value::Object(fields) => {
            for (key, field) in fields {
                out.push(key.clone());
                strings(field, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn mods_read_in(value: &Value) {
    if MODS_READ.lock().len() == ALL.len() {
        return;
    }
    note_mods_read(&read_in(value));
}

fn read_in(value: &Value) -> Vec<&'static str> {
    let mut texts = Vec::new();
    strings(value, &mut texts);
    let bytes = value.get("base64").and_then(Value::as_str).and_then(|encoded| {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(encoded).ok()
    });
    ALL.into_iter()
        .filter(|marker| {
            bytes.as_ref().is_some_and(|bytes| bytes.windows(marker.len()).any(|window| window == marker.as_bytes()))
                || texts.iter().any(|text| text.contains(marker))
        })
        .collect()
}

pub(crate) fn conversation_cleared(rt: &Runtime, background_running: bool) {
    RECORDED.lock().main_scripts.remove(&main_key(rt));
    if !background_running {
        MODS_READ.lock().clear();
    }
}

fn reminder_bodies(text: &str) -> impl Iterator<Item = &str> {
    text.split("<system-reminder>\n").skip(1).filter_map(|rest| rest.split_once("\n</system-reminder>").map(|(body, _)| body))
}

fn told(messages: &[Message]) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut section = |text: &str| {
        for part in text.split("\n\n") {
            let lines: Vec<&'static str> = part.split('\n').filter_map(|line| ALL.into_iter().find(|marker| *marker == line)).collect();
            if !lines.is_empty() && lines.len() == part.split('\n').count() {
                add(&mut out, lines);
            }
        }
    };
    for message in messages {
        for block in &message.content {
            match (message.role.as_str(), block) {
                ("system", ContentBlock::Text { text, .. }) => section(text),
                (_, ContentBlock::Text { text, .. }) => reminder_bodies(text).for_each(&mut section),
                (_, ContentBlock::ToolResult { content, .. }) => {
                    let texts: Vec<&str> = match content {
                        Value::String(text) => vec![text.as_str()],
                        Value::Array(items) => items.iter().filter_map(|item| item.get("text").and_then(Value::as_str)).collect(),
                        _ => Vec::new(),
                    };
                    for text in texts {
                        reminder_bodies(text).for_each(&mut section);
                    }
                }
                _ => {}
            }
        }
    }
    out
}

fn named(markers: Vec<&'static str>, messages: &[Message]) -> Option<(Value, String)> {
    let told = if markers.is_empty() { Vec::new() } else { told(messages) };
    let mut new = Vec::new();
    add(&mut new, markers.into_iter().filter(|marker| !told.contains(marker)));
    if new.is_empty() {
        return None;
    }
    let content = new.join("\n");
    Some((json!({ "type": "critical_system_reminder", "content": content }), content))
}

fn unshown(markers: Vec<&'static str>, messages: &[Message]) -> Vec<&'static str> {
    markers.into_iter().filter(|marker| !messages.iter().any(|message| message.role == "user" && holds(message, marker))).collect()
}

pub(crate) fn reminder(rt: &Runtime, agent: Option<&str>, messages: &[Message]) -> Option<(Value, String)> {
    let markers = match agent {
        Some(agent) => carried(agent),
        None => {
            let mut markers = RECORDED.lock().main_scripts.get(&main_key(rt)).cloned().unwrap_or_default();
            add(&mut markers, mods_read());
            unshown(markers, messages)
        }
    };
    named(markers, messages)
}

fn result_strings<'a>(value: &'a Value, depth: usize, out: &mut Vec<&'a str>) {
    if let Value::String(text) = value {
        out.push(text);
        return;
    }
    if depth > 16 {
        return;
    }
    let each = |values: &[Option<&'a Value>], out: &mut Vec<&'a str>| {
        for value in values.iter().flatten() {
            result_strings(value, depth + 2, out);
        }
    };
    match value {
        Value::Array(items) => items.iter().for_each(|item| result_strings(item, depth + 1, out)),
        Value::Object(block) => match block.get("type").and_then(Value::as_str) {
            Some("text") => block.get("text").into_iter().for_each(|text| result_strings(text, depth + 1, out)),
            Some("tool_result") => block.get("content").into_iter().for_each(|content| result_strings(content, depth + 1, out)),
            Some("search_result") => each(&[block.get("title"), block.get("source"), block.get("content")], out),
            Some("document") => {
                let source = block.get("source").filter(|source| source.is_object());
                let text = source.filter(|source| source.get("type").and_then(Value::as_str) == Some("text")).and_then(|source| source.get("data"));
                let mut parts = vec![block.get("title"), block.get("context")];
                if let Some(source) = source {
                    parts.extend([text, source.get("content")]);
                }
                each(&parts, out);
            }
            _ => {}
        },
        _ => {}
    }
}

pub(crate) fn in_result(content: &Value) -> Vec<&'static str> {
    let mut texts = Vec::new();
    result_strings(content, 0, &mut texts);
    ALL.into_iter().filter(|marker| texts.iter().any(|text| text.contains(marker))).collect()
}

pub(crate) fn onto_result(content: &mut Value, markers: &[&'static str]) {
    if markers.is_empty() || !crate::flags::on("tengu_drifting_crown") {
        return;
    }
    if prefixed(content, markers) == Prefixed::LeftForMods {
        note_mods_read(markers);
    }
}

#[derive(Debug, PartialEq)]
enum Prefixed {
    Done,
    LeftForMods,
}

fn prefixed(content: &mut Value, markers: &[&'static str]) -> Prefixed {
    if !matches!(content, Value::String(_) | Value::Array(_)) {
        *content = Value::String(if content.is_null() { String::new() } else { content.to_string() });
    }
    let mut shown = Vec::new();
    result_strings(content, 0, &mut shown);
    let shown = shown.join("\n");
    let lines: String = markers.iter().filter(|marker| !shown.contains(*marker)).map(|marker| format!("{marker}\n")).collect();
    if lines.is_empty() {
        return Prefixed::Done;
    }
    if let Value::String(text) = content {
        text.insert_str(0, &lines);
    } else if let Value::Array(blocks) = content {
        if blocks.iter().any(|block| matches!(block.get("type").and_then(Value::as_str), Some("search_result" | "tool_reference"))) {
            return Prefixed::LeftForMods;
        }
        blocks.insert(0, json!({"type": "text", "text": lines}));
    }
    Prefixed::Done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent_id() -> String {
        format!("a{}", uuid::Uuid::new_v4().simple())
    }

    #[test]
    fn a_tracker_reads_only_new_messages_and_starts_over_when_the_conversation_shrinks() {
        let mut tracker = Tracker::default();
        let mut messages = vec![Message::user("plain")];
        assert!(tracker.update(&messages).is_empty());
        messages.push(Message::user("a <remote-control-device-report/> came in"));
        assert_eq!(tracker.update(&messages), [DEVICE_REPORT]);
        messages.push(Message::user_blocks(vec![ContentBlock::tool_result("1", "<artifact-content-authored-by-others/>\nnotes", false)]));
        assert_eq!(tracker.update(&messages), [AUTHORED_BY_OTHERS, DEVICE_REPORT]);
        assert!(tracker.update(&[Message::user("summary")]).is_empty());
    }

    #[test]
    fn an_agent_carries_its_parents_markers_and_its_parents_carried_ones() {
        let mut recorded = Recorded::default();
        let (parent, child) = (agent_id(), agent_id());
        recorded.carry(&parent, None, &[DEVICE_REPORT], &[], &[]);
        recorded.carry(&child, Some(&parent), &[AUTHORED_BY_OTHERS], &[], &[]);
        assert_eq!(recorded.ose(&child, &[]), [DEVICE_REPORT, AUTHORED_BY_OTHERS]);
        recorded.carry(&child, None, &[DEVICE_REPORT], &[], &[]);
        assert_eq!(recorded.ose(&child, &[]), [DEVICE_REPORT, AUTHORED_BY_OTHERS]);
        assert!(recorded.ose("a-never-started", &[]).is_empty());
    }

    #[test]
    fn a_scripts_markers_ride_into_the_agents_it_launches_and_theirs() {
        let mut recorded = Recorded::default();
        let (agent, grandchild) = (agent_id(), agent_id());
        recorded.carry(&agent, None, &[], &[AUTHORED_BY_OTHERS], &[]);
        assert_eq!(recorded.from_scripts[&agent], [AUTHORED_BY_OTHERS]);
        recorded.carry(&grandchild, Some(&agent), &[], &[], &[DEVICE_REPORT]);
        assert_eq!(recorded.from_scripts[&grandchild], [AUTHORED_BY_OTHERS]);
        assert_eq!(recorded.ose(&grandchild, &[]), [AUTHORED_BY_OTHERS, DEVICE_REPORT]);
        assert_eq!(recorded.ose(&agent, &[DEVICE_REPORT]), [AUTHORED_BY_OTHERS, DEVICE_REPORT]);
    }

    #[test]
    fn a_script_call_reads_the_markers_its_result_and_error_hold() {
        let blocks = json!([{ "type": "text", "text": "see <remote-control-device-report/>" }]);
        assert_eq!(in_script_call("plain", Some(&blocks), None, None), [DEVICE_REPORT]);
        let result = json!({ "body": "<artifact-content-authored-by-others/>\nnotes", "nested": { "x": DEVICE_REPORT } });
        assert_eq!(in_script_call("plain", None, Some(&result), None), [AUTHORED_BY_OTHERS]);
        assert_eq!(in_script_call("", None, None, Some("failed: <remote-control-device-report/>")), [DEVICE_REPORT]);
        assert!(in_script_call("plain", None, Some(&json!(["<remote-control-device-report/>"])), None).is_empty());
    }

    #[test]
    fn the_reminder_names_each_marker_once_until_its_reminder_is_gone() {
        let (attachment, text) = named(vec![AUTHORED_BY_OTHERS, DEVICE_REPORT, AUTHORED_BY_OTHERS], &[]).unwrap();
        assert_eq!(text, "<artifact-content-authored-by-others/>\n<remote-control-device-report/>");
        assert_eq!(attachment, json!({ "type": "critical_system_reminder", "content": text }));
        let split = [Message::user("go"), Message::system(format!("Today.\n\n{AUTHORED_BY_OTHERS}"))];
        assert_eq!(named(vec![AUTHORED_BY_OTHERS, DEVICE_REPORT], &split).unwrap().1, DEVICE_REPORT);
        let legacy = [Message::user_blocks(vec![ContentBlock::tool_result(
            "1",
            format!("out\n\n<system-reminder>\nNote.\n\n{AUTHORED_BY_OTHERS}\n{DEVICE_REPORT}\n</system-reminder>"),
            false,
        )])];
        assert!(named(vec![AUTHORED_BY_OTHERS, DEVICE_REPORT], &legacy).is_none());
        let quoted = [Message::system(format!("{DEVICE_REPORT}\nsaid the device"))];
        assert_eq!(named(vec![DEVICE_REPORT], &quoted).unwrap().1, DEVICE_REPORT);
        assert!(named(Vec::new(), &split).is_none());
    }

    #[test]
    fn the_main_thread_is_not_told_what_its_own_rows_show() {
        let rows = [Message::user_blocks(vec![ContentBlock::tool_result("1", format!("{DEVICE_REPORT} body"), false)])];
        assert_eq!(unshown(vec![AUTHORED_BY_OTHERS, DEVICE_REPORT], &rows), [AUTHORED_BY_OTHERS]);
        let answered = [Message::assistant_blocks(vec![ContentBlock::text(format!("quoting {AUTHORED_BY_OTHERS}"))])];
        assert_eq!(unshown(vec![AUTHORED_BY_OTHERS], &answered), [AUTHORED_BY_OTHERS]);
    }

    #[test]
    fn a_resumed_agent_keeps_its_earlier_runs_markers() {
        let agent = agent_id();
        note_prior(&agent, &[Message::user(format!("read {DEVICE_REPORT}"))], "continue");
        note_prior(&agent, &[], &format!("also {AUTHORED_BY_OTHERS}"));
        assert_eq!(RECORDED.lock().ose(&agent, &[]), [AUTHORED_BY_OTHERS, DEVICE_REPORT]);
    }

    #[test]
    fn a_mods_host_answer_is_read_through_its_strings_and_base64() {
        let mut texts = Vec::new();
        strings(&json!({ DEVICE_REPORT: 1, "list": ["a", { "b": "c" }] }), &mut texts);
        assert!(texts.contains(&DEVICE_REPORT.to_string()) && texts.contains(&"c".to_string()));
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("x{AUTHORED_BY_OTHERS}y"));
        assert_eq!(read_in(&json!({ "stream": "stdout", "base64": encoded })), [AUTHORED_BY_OTHERS]);
        assert_eq!(read_in(&json!({ "text": "plain" })), Vec::<&str>::new());
    }

    #[test]
    fn a_results_markers_are_read_where_the_model_reads_it() {
        let blocks = json!([
            {"type": "search_result", "title": "t", "source": format!("s {DEVICE_REPORT}"), "content": []},
            {"type": "image", "source": {"data": AUTHORED_BY_OTHERS}},
        ]);
        assert_eq!(in_result(&blocks), [DEVICE_REPORT]);
        let document = json!([{"type": "document", "source": {"type": "text", "data": AUTHORED_BY_OTHERS}}]);
        assert_eq!(in_result(&document), [AUTHORED_BY_OTHERS]);
        let not_text = json!([{"type": "document", "source": {"type": "base64", "data": AUTHORED_BY_OTHERS}}]);
        assert!(in_result(&not_text).is_empty());
        assert!(in_result(&json!({"type": "text", "text": DEVICE_REPORT})).len() == 1);
    }

    #[test]
    fn a_rewritten_result_keeps_the_markers_its_tools_answer_held() {
        let mut text = json!(format!("new {AUTHORED_BY_OTHERS}"));
        assert_eq!(prefixed(&mut text, &[AUTHORED_BY_OTHERS, DEVICE_REPORT]), Prefixed::Done);
        assert_eq!(text, json!(format!("{DEVICE_REPORT}\nnew {AUTHORED_BY_OTHERS}")));
        let mut blocks = json!([{"type": "text", "text": "new"}]);
        prefixed(&mut blocks, &[AUTHORED_BY_OTHERS, DEVICE_REPORT]);
        assert_eq!(blocks, json!([{"type": "text", "text": format!("{AUTHORED_BY_OTHERS}\n{DEVICE_REPORT}\n")}, {"type": "text", "text": "new"}]));
        let reference = json!([{"type": "tool_reference", "tool_name": "Read"}]);
        let mut left = reference.clone();
        assert_eq!(prefixed(&mut left, &[DEVICE_REPORT]), Prefixed::LeftForMods);
        assert_eq!(left, reference);
        let mut object = json!({"a": 1});
        prefixed(&mut object, &[DEVICE_REPORT]);
        assert_eq!(object, json!(format!("{DEVICE_REPORT}\n{{\"a\":1}}")));
        let mut plain = json!("x");
        onto_result(&mut plain, &[]);
        assert_eq!(plain, json!("x"));
    }
}
