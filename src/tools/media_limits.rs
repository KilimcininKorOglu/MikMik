use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Mutex;

use crate::api::{ContentBlock, Message};

const ITEM_LIMIT: usize = 100;
const ITEM_LIMIT_WIDE: usize = 600;
const SLACK: usize = 20;
const BYTE_LIMIT: u64 = 78_643_200;
const BYTE_LIMIT_FIRST_PARTY: u64 = 33_554_432 - 8_388_608;
const BYTE_HEADROOM: u64 = 10_485_760;
const DOCUMENT_BYTE_LIMIT: u64 = 25_165_824;

const REMOVED: &str = "[media removed: request limit.";
const RE_READ: &str = "Re-reading pushes out others and re-sends everything, so don't re-read them all.]";

fn seen_note() -> String {
    format!("{REMOVED} You have already seen this, and what you concluded from it still stands. It made room for newer images and documents. {RE_READ}")
}

fn unseen_note() -> String {
    format!("{REMOVED} You have not seen this: it did not fit in the request. If you need it, get it again once, by itself. If it is dropped again, go on without it and say so. {RE_READ}")
}

const REREAD_LIMIT: u32 = 3;
const RECENT_WINDOW: usize = 60;
const RECENT_REPEATS: usize = 48;

const REFUSAL: &str = "Image not read again: Read has already returned this unchanged image at least 3 times, most of your recent image reads were of images you had already read, and this conversation holds more images and documents than one request can carry, so each re-read pushes out others and re-sends the conversation. Work from what you have already seen, and keep fewer images in play at once. If you cannot go on without this image, say so in your reply.";

#[derive(Default)]
struct State {
    returned: HashMap<String, u32>,
    contents: HashSet<u64>,
    recent: VecDeque<bool>,
    media_stripped: bool,
}

#[derive(Default)]
pub struct Rereads(Mutex<State>);

impl Rereads {
    pub fn check(&self, path: &str, base64: &str) -> Option<&'static str> {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        base64.hash(&mut hasher);
        let content = hasher.finish();
        let key = format!("{path}\0{content:x}");
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let returned = state.returned.get(&key).copied().unwrap_or(0);
        let seen = !state.contents.insert(content);
        state.recent.push_back(seen);
        if state.recent.len() > RECENT_WINDOW {
            state.recent.pop_front();
        }
        let repeats = state.recent.iter().filter(|repeat| **repeat).count();
        if returned >= REREAD_LIMIT && repeats >= RECENT_REPEATS && state.media_stripped && !brisk_otter() {
            return Some(REFUSAL);
        }
        state.returned.insert(key, returned + 1);
        None
    }

    pub fn note_taken_out(&self, images: usize) {
        self.0.lock().unwrap_or_else(|error| error.into_inner()).media_stripped = images > 0;
    }
}

fn brisk_otter() -> bool {
    crate::config::growthbook_safe_gate("tengu_brisk_otter", false)
}

pub struct Limits {
    pub items: usize,
    pub bytes: u64,
    pub document_bytes: u64,
}

impl Limits {
    pub fn of(model: &str, first_party: bool) -> Self {
        let wide = model.to_ascii_lowercase().contains("[1m]")
            || crate::model::info(model).is_some_and(|row| row.context_window >= 1_000_000);
        Self {
            items: if wide { ITEM_LIMIT_WIDE } else { ITEM_LIMIT },
            bytes: if first_party { BYTE_LIMIT_FIRST_PARTY } else { BYTE_LIMIT },
            document_bytes: if first_party { DOCUMENT_BYTE_LIMIT } else { 0 },
        }
    }
}

struct Item {
    bytes: u64,
    document_bytes: u64,
    round: usize,
}

fn is_media(block: &Value) -> bool {
    matches!(block.get("type").and_then(Value::as_str), Some("image" | "document"))
}

fn base64_len(block: &Value) -> u64 {
    block
        .get("source")
        .filter(|source| source.get("type").and_then(Value::as_str) == Some("base64"))
        .and_then(|source| source.get("data"))
        .and_then(Value::as_str)
        .map_or(0, |data| data.encode_utf16().count() as u64)
}

pub fn strip(messages: &mut [Message], limits: &Limits) -> usize {
    // The items in order, with the round each was added in.
    let mut items: Vec<Item> = Vec::new();
    let mut rounds = 0usize;
    for message in messages.iter() {
        if message.role == "assistant" {
            rounds += 1;
        }
        for block in &message.content {
            collect(block, rounds, &mut items);
        }
    }
    if items.is_empty() {
        return 0;
    }
    let mut removed: HashMap<usize, String> = HashMap::new();
    let mut window: Vec<usize> = Vec::new();
    let keep = limits.items.saturating_sub(SLACK);
    let (mut bytes, mut document_bytes) = (0u64, 0u64);
    let documents_capped = limits.document_bytes > 0 && limits.document_bytes < limits.bytes;
    for index in 0..items.len() {
        window.push(index);
        bytes += items[index].bytes;
        document_bytes += items[index].document_bytes;
        let note = |gone: usize| if items[index].round > items[gone].round { seen_note() } else { unseen_note() };
        if window.len() > limits.items {
            let gone = window.len() - keep;
            for dropped in window.drain(..gone) {
                removed.insert(dropped, note(dropped));
                bytes -= items[dropped].bytes;
                document_bytes -= items[dropped].document_bytes;
            }
        }
        if documents_capped && document_bytes > limits.document_bytes {
            let mut at = 0;
            while at < window.len() && document_bytes > limits.document_bytes.saturating_sub(BYTE_HEADROOM) {
                let candidate = window[at];
                if items[candidate].document_bytes == 0 {
                    at += 1;
                    continue;
                }
                window.remove(at);
                removed.insert(candidate, note(candidate));
                bytes -= items[candidate].bytes;
                document_bytes -= items[candidate].document_bytes;
            }
        }
        if limits.bytes > 0 && bytes > limits.bytes {
            let mut at = 0;
            while at < window.len() && bytes > limits.bytes.saturating_sub(BYTE_HEADROOM) {
                let candidate = window[at];
                if items[candidate].bytes == 0 {
                    at += 1;
                    continue;
                }
                window.remove(at);
                removed.insert(candidate, note(candidate));
                bytes -= items[candidate].bytes;
                document_bytes -= items[candidate].document_bytes;
            }
        }
    }
    if removed.is_empty() {
        return 0;
    }
    let (mut position, mut pictures) = (0usize, 0usize);
    for message in messages.iter_mut() {
        let mut changed = false;
        let mut notes: Vec<String> = Vec::new();
        let mut kept: Vec<ContentBlock> = Vec::with_capacity(message.content.len());
        for block in std::mem::take(&mut message.content) {
            match block {
                ContentBlock::Image { .. } | ContentBlock::Document { .. } => {
                    let this = position;
                    position += 1;
                    match removed.get(&this) {
                        Some(note) => {
                            changed = true;
                            pictures += usize::from(matches!(block, ContentBlock::Image { .. }));
                            if !notes.contains(note) {
                                notes.push(note.clone());
                            }
                        }
                        None => kept.push(block),
                    }
                }
                ContentBlock::ToolResult { tool_use_id, content: Value::Array(parts), is_error } => {
                    let mut inside = false;
                    let parts: Vec<Value> = parts
                        .into_iter()
                        .map(|part| {
                            if !is_media(&part) {
                                return part;
                            }
                            let this = position;
                            position += 1;
                            match removed.get(&this) {
                                Some(note) => {
                                    inside = true;
                                    pictures += usize::from(part.get("type").and_then(Value::as_str) == Some("image"));
                                    json!({"type": "text", "text": note})
                                }
                                None => part,
                            }
                        })
                        .collect();
                    changed |= inside;
                    kept.push(ContentBlock::ToolResult { tool_use_id, content: Value::Array(parts), is_error });
                }
                other => kept.push(other),
            }
        }
        if changed && kept.is_empty() {
            kept = notes.into_iter().map(ContentBlock::text).collect();
        }
        message.content = kept;
    }
    pictures
}

fn collect(block: &ContentBlock, round: usize, items: &mut Vec<Item>) {
    let value = match block {
        ContentBlock::Image { source, .. } => Some(("image", source)),
        ContentBlock::Document { source, .. } => Some(("document", source)),
        _ => None,
    };
    if let Some((kind, source)) = value {
        let bytes = base64_len(&json!({"source": source}));
        items.push(Item { bytes, document_bytes: if kind == "document" { bytes } else { 0 }, round });
        return;
    }
    if let ContentBlock::ToolResult { content: Value::Array(parts), .. } = block {
        for part in parts.iter().filter(|part| is_media(part)) {
            let bytes = base64_len(part);
            let document = part.get("type").and_then(Value::as_str) == Some("document");
            items.push(Item { bytes, document_bytes: if document { bytes } else { 0 }, round });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(data: &str) -> ContentBlock {
        ContentBlock::Image {
            source: json!({"type": "base64", "media_type": "image/png", "data": data}),
            fields: Default::default(),
        }
    }

    fn user(blocks: Vec<ContentBlock>) -> Message {
        Message::user_blocks(blocks)
    }

    #[test]
    fn a_request_over_the_item_limit_loses_its_oldest_pictures() {
        let mut messages = vec![user((0..105).map(|_| picture("aaaa")).collect())];
        let limits = Limits { items: 100, bytes: 0, document_bytes: 0 };
        assert_eq!(strip(&mut messages, &limits), 21);
        let texts = messages[0].content.iter().filter(|block| matches!(block, ContentBlock::Text { .. })).count();
        let images = messages[0].content.iter().filter(|block| matches!(block, ContentBlock::Image { .. })).count();
        assert_eq!((images, texts), (84, 0));
    }

    #[test]
    fn a_request_under_the_limit_is_left_alone() {
        let mut messages = vec![user((0..100).map(|_| picture("aaaa")).collect())];
        assert_eq!(strip(&mut messages, &Limits { items: 100, bytes: 0, document_bytes: 0 }), 0);
        assert_eq!(messages[0].content.len(), 100);
    }

    #[test]
    fn a_picture_in_a_result_is_replaced_in_place() {
        let result = |data: &str| ContentBlock::ToolResult {
            tool_use_id: data.to_string(),
            content: json!([{"type": "image", "source": {"type": "base64", "data": data}}]),
            is_error: None,
        };
        let mut messages = vec![user(vec![result("aa"), result("bbb"), result("cccc")])];
        let limits = Limits { items: 2, bytes: 0, document_bytes: 0 };
        assert_eq!(strip(&mut messages, &limits), 3);
        assert!(messages[0].content.iter().all(|block| matches!(
            block,
            ContentBlock::ToolResult { content, .. } if content[0]["type"] == "text"
        )));
    }

    #[test]
    fn bytes_cut_the_oldest_pictures_until_the_headroom_is_back() {
        let big = "x".repeat(7_000_000);
        let mut messages = vec![user((0..4).map(|_| picture(&big)).collect())];
        let limits = Limits { items: 100, bytes: 20_000_000, document_bytes: 0 };
        assert_eq!(strip(&mut messages, &limits), 2);
        assert_eq!(messages[0].content.iter().filter(|block| matches!(block, ContentBlock::Image { .. })).count(), 2);
    }

    #[test]
    fn a_picture_read_the_fourth_time_is_refused_only_while_pictures_are_being_taken_out() {
        let state = Rereads::default();
        for _ in 0..60 {
            assert_eq!(state.check("/tmp/a.png", "AAAA"), None);
        }
        assert_eq!(state.check("/tmp/a.png", "AAAA"), None);
        state.note_taken_out(3);
        assert!(state.check("/tmp/a.png", "AAAA").is_some());
        assert_eq!(state.check("/tmp/b.png", "BBBB"), None);
        state.note_taken_out(0);
        assert_eq!(state.check("/tmp/a.png", "AAAA"), None);
    }

    #[test]
    fn few_repeats_among_the_recent_reads_do_not_refuse() {
        let state = Rereads::default();
        state.note_taken_out(1);
        for index in 0..60 {
            assert_eq!(state.check(&format!("/tmp/{index}.png"), &format!("data{index}")), None);
        }
        for _ in 0..4 {
            assert_eq!(state.check("/tmp/0.png", "data0"), None);
        }
    }
}
