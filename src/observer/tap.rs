use std::sync::Arc;

use serde_json::Value;

use super::digest::Activity;
use super::hub::{Hub, Pairing, MAIN};
use crate::api::{ContentBlock, Message};

const TRIGGER_CAP: usize = 16000;

static LOADED_GUIDANCE: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

fn note_guidance(path: &str, content: &str) {
    let mut pending = LOADED_GUIDANCE.lock().unwrap_or_else(|error| error.into_inner());
    if pending.len() < 256 {
        pending.push((path.to_owned(), content.to_owned()));
    }
}

pub fn listen_for_guidance() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| crate::nested_memory::register_tap(note_guidance));
}

pub struct Tap {
    hub: Arc<Hub>,
    key: String,
    armed: Vec<Arc<Pairing>>,
    cursor: usize,
    items: Vec<Activity>,
    trigger: Option<String>,
    trigger_relay: bool,
    opens_turn: bool,
    first_request_seen: bool,
    finished: bool,
}

fn user_text(message: &Message) -> Option<String> {
    let parts: Vec<&str> = message.content.iter().filter_map(|block| match block {
        ContentBlock::Text { text, .. }
            if !text.is_empty() && (!text.trim_start().starts_with("<system-reminder>") || text.contains("[SYSTEM NOTIFICATION")) => Some(text.as_str()),
        _ => None,
    }).collect();
    let joined = parts.join("\n");
    if joined.trim().is_empty() { None } else { Some(joined) }
}

fn source_of(text: &str) -> Option<&'static str> {
    if text.starts_with("Your background observer (") {
        Some("observer")
    } else if text.starts_with("Another Claude session sent a message") {
        Some("peer")
    } else if text.starts_with("The coordinator sent a message") {
        Some("coordinator")
    } else if text.starts_with("<task-notification>") || text.contains("[SYSTEM NOTIFICATION - NOT USER INPUT]") || text.starts_with("<cross-session-message>") {
        Some("task-notification")
    } else {
        None
    }
}

fn has_tool_result(message: &Message) -> bool {
    message.content.iter().any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks.iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

pub fn turn_start(messages: &[Message]) -> usize {
    messages.iter().rposition(|message| message.role == "user" && !has_tool_result(message)).unwrap_or(0)
}

impl Tap {
    pub fn open(hub: &Arc<Hub>, key: &str, messages: &[Message], start: usize) -> Option<Tap> {
        let armed = hub.armed_for(key);
        if armed.is_empty() {
            return None;
        }
        let window = messages.get(start.min(messages.len())..).unwrap_or_default();
        let mut items = Vec::new();
        let mut human = Vec::new();
        for message in window.iter().filter(|message| message.role == "user") {
            let Some(text) = user_text(message) else { continue };
            if armed.iter().any(|pairing| pairing.is_report(&text)) {
                return None;
            }
            match source_of(&text) {
                Some(source) => items.push(Activity::NonUserMessage { source: source.into(), text }),
                None => human.push(text),
            }
        }
        let trigger = (!human.is_empty()).then(|| human.join("\n\n"));
        if let Some(trigger) = &trigger {
            let cut = super::digest::truncate_to(trigger, TRIGGER_CAP);
            for pairing in &armed {
                pairing.inner.lock().unwrap_or_else(|error| error.into_inner()).last_trigger = Some(cut.clone());
            }
        }
        Some(Tap {
            hub: hub.clone(),
            key: key.to_owned(),
            armed,
            cursor: messages.len(),
            items,
            trigger,
            trigger_relay: false,
            opens_turn: true,
            first_request_seen: false,
            finished: false,
        })
    }

    pub fn key_for(agent_task_id: Option<&str>) -> &str {
        agent_task_id.unwrap_or(MAIN)
    }

    pub fn capture(&mut self, messages: &[Message]) {
        if self.key == MAIN {
            let loaded = std::mem::take(&mut *LOADED_GUIDANCE.lock().unwrap_or_else(|error| error.into_inner()));
            for (path, contents) in loaded {
                self.items.push(Activity::GuidanceLoaded { path, contents });
            }
        }
        if self.cursor > messages.len() {
            self.cursor = messages.len();
        }
        for message in &messages[self.cursor..] {
            match message.role.as_str() {
                "assistant" => {
                    for block in &message.content {
                        match block {
                            ContentBlock::Text { text, .. } if !text.trim().is_empty() => self.items.push(Activity::AssistantText(text.clone())),
                            ContentBlock::ToolUse { name, input, .. } => self.items.push(Activity::ToolCall { name: name.clone(), input: input.clone() }),
                            _ => {}
                        }
                    }
                }
                "user" => {
                    if has_tool_result(message) {
                        for block in &message.content {
                            if let ContentBlock::ToolResult { content, .. } = block {
                                self.items.push(Activity::ToolResult { text: Some(result_text(content)) });
                            }
                        }
                    } else if let Some(text) = user_text(message) {
                        if self.armed.iter().any(|pairing| pairing.is_report(&text)) {
                            continue;
                        }
                        self.items.push(match source_of(&text) {
                            Some(source) => Activity::NonUserMessage { source: source.into(), text },
                            None => Activity::UserMessage { text, relay: false },
                        });
                    }
                }
                _ => {}
            }
        }
        self.cursor = messages.len();
    }

    fn flush(&mut self, closing: Option<Activity>) {
        let mut activity = std::mem::take(&mut self.items);
        activity.extend(closing);
        if activity.is_empty() {
            return;
        }
        self.hub.enqueue(&self.key, activity, self.trigger.take(), self.trigger_relay, self.opens_turn, &self.armed);
        self.opens_turn = false;
    }

    pub fn request_start(&mut self, messages: &[Message]) {
        if self.finished {
            return;
        }
        self.capture(messages);
        if !self.first_request_seen {
            self.first_request_seen = true;
            return;
        }
        self.flush(None);
    }

    pub fn finish(&mut self, messages: Option<&[Message]>, reason: &str) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(messages) = messages {
            self.capture(messages);
        }
        self.flush(Some(Activity::TurnEnded { reason: reason.to_owned() }));
    }
}

pub struct TapGuard {
    pub tap: Option<Tap>,
    pub abort: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for TapGuard {
    fn drop(&mut self) {
        let reason = if self.abort.load(std::sync::atomic::Ordering::SeqCst) { "aborted_streaming" } else { "ended" };
        if let Some(tap) = self.tap.as_mut() {
            tap.finish(None, reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assistant_call() -> Message {
        Message::assistant_blocks(vec![ContentBlock::ToolUse { id: "t1".into(), name: "Read".into(), input: json!({"file_path": "/x"}) }])
    }
    fn tool_result(text: &str) -> Message {
        Message::user_blocks(vec![ContentBlock::ToolResult { tool_use_id: "t1".into(), content: json!(text), is_error: None }])
    }

    #[test]
    fn trigger_ignores_meta_reminders_and_tool_rounds_find_the_turn() {
        let mut prompt = Message::user("Read fixture.txt");
        prompt.content.insert(0, ContentBlock::text("<system-reminder>\nAttribution\n</system-reminder>\n"));
        assert_eq!(user_text(&prompt).as_deref(), Some("Read fixture.txt"));
        let messages = vec![Message::user("old"), Message::assistant_blocks(vec![]), prompt, assistant_call(), tool_result("ok")];
        assert_eq!(turn_start(&messages), 2);
    }

    #[test]
    fn harness_text_is_not_a_human_trigger() {
        assert_eq!(source_of("Your background observer (observer:r) sent a report:\n"), Some("observer"));
        assert_eq!(source_of("<task-notification>\n"), Some("task-notification"));
        assert_eq!(source_of("<system-reminder>\n[SYSTEM NOTIFICATION - NOT USER INPUT]\nbody"), Some("task-notification"));
        assert_eq!(source_of("fix the bug"), None);
    }

    #[test]
    fn non_text_results_are_captured_as_empty() {
        assert_eq!(result_text(&json!([{"type": "image", "source": {}}])), "");
        assert_eq!(result_text(&json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}])), "a\nb");
    }

}
