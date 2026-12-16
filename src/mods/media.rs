use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine as _;
use serde_json::{json, Value};

use crate::image_input::{self, Limits};

const SLICE_MAX: usize = 4_194_304;

const NOT_IN_FLIGHT: &str = "no prompt.submit in flight carries an attachment under that id";
const IMAGE_NOT_INLINE: &str = "the image is not held inline: its block names a URL or a file";
const DOCUMENT_NOT_INLINE: &str = "the document is not held as inline bytes: its block names a URL or a file, or nests other blocks";
const PASTED_EMPTY: &str = "the pasted image is empty";

#[derive(Clone, Debug, PartialEq)]
enum Read {
    Bytes { kind: &'static str, media_type: String, bytes: Vec<u8> },
    Unreadable(String),
    Deny(String),
}

enum Source {
    Image { bytes: Vec<u8>, limits: Limits },
    Document { media_type: String, bytes: Vec<u8> },
    Fixed(Read),
}

pub(crate) struct Item {
    attachment: Value,
    source: Source,
}

fn read_image_block(block: &Value) -> Read {
    if block.get("type").and_then(Value::as_str) == Some("text") {
        return Read::Unreadable(block.get("text").and_then(Value::as_str).unwrap_or_default().to_string());
    }
    let source = block.get("source").unwrap_or(&Value::Null);
    let data = source.get("data").and_then(Value::as_str).filter(|_| source.get("type").and_then(Value::as_str) == Some("base64"));
    match data.and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok()) {
        Some(bytes) => Read::Bytes {
            kind: "image",
            media_type: source.get("media_type").and_then(Value::as_str).unwrap_or_default().to_string(),
            bytes,
        },
        None => Read::Deny(IMAGE_NOT_INLINE.to_string()),
    }
}

impl Source {
    fn read(&self) -> Read {
        match self {
            Source::Image { bytes, limits } => read_image_block(&image_input::image_block(bytes, limits).block),
            Source::Document { media_type, bytes } => Read::Bytes { kind: "document", media_type: media_type.clone(), bytes: bytes.clone() },
            Source::Fixed(read) => read.clone(),
        }
    }
}

impl Item {
    pub(crate) fn pasted_image(bytes: Vec<u8>, filename: Option<String>, limits: Limits) -> Self {
        let mut attachment = json!({ "type": "image" });
        if let Some(media_type) = image_input::sniff(&bytes) {
            attachment["mediaType"] = json!(media_type);
        }
        if let Some(filename) = filename {
            attachment["filename"] = json!(filename);
        }
        let source = if bytes.is_empty() { Source::Fixed(Read::Unreadable(PASTED_EMPTY.to_string())) } else { Source::Image { bytes, limits } };
        Self { attachment, source }
    }

    pub(crate) fn from_block(block: &Value, limits: Limits) -> Option<Self> {
        let source = block.get("source").filter(|source| source.is_object());
        match block.get("type").and_then(Value::as_str)? {
            "image" => {
                let inline = source.filter(|source| source.get("type").and_then(Value::as_str) == Some("base64"));
                let mut attachment = json!({ "type": "image" });
                if let Some(media_type) = inline.and_then(|source| source.get("media_type")).filter(|value| value.is_string()) {
                    attachment["mediaType"] = media_type.clone();
                }
                let bytes = inline.and_then(|source| source.get("data")).and_then(Value::as_str).and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok());
                let source = match bytes {
                    Some(bytes) => Source::Image { bytes, limits },
                    None => Source::Fixed(Read::Deny(IMAGE_NOT_INLINE.to_string())),
                };
                Some(Self { attachment, source })
            }
            "document" => {
                let kind = source.and_then(|source| source.get("type")).and_then(Value::as_str);
                let data = source.and_then(|source| source.get("data")).and_then(Value::as_str);
                let bytes = match (kind, data) {
                    (Some("base64"), Some(data)) => base64::engine::general_purpose::STANDARD.decode(data).ok(),
                    (Some("text"), Some(data)) => Some(data.as_bytes().to_vec()),
                    _ => None,
                };
                let media_type = source.and_then(|source| source.get("media_type")).and_then(Value::as_str).unwrap_or("application/octet-stream").to_string();
                let source = match bytes {
                    Some(bytes) => Source::Document { media_type, bytes },
                    None => Source::Fixed(Read::Deny(DOCUMENT_NOT_INLINE.to_string())),
                };
                Some(Self { attachment: json!({ "type": "document" }), source })
            }
            _ => None,
        }
    }
}

struct Held {
    source: Source,
    read: OnceLock<Read>,
}

static HELD: std::sync::LazyLock<Mutex<HashMap<String, Arc<Held>>>> = std::sync::LazyLock::new(Default::default);

fn held() -> std::sync::MutexGuard<'static, HashMap<String, Arc<Held>>> {
    HELD.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) struct Holding {
    ids: Vec<String>,
}

impl Drop for Holding {
    fn drop(&mut self) {
        let mut held = held();
        for id in &self.ids {
            held.remove(id);
        }
    }
}

pub(crate) fn hold(items: Vec<Item>) -> (Vec<Value>, Holding) {
    let mut attachments = Vec::with_capacity(items.len());
    let mut ids = Vec::with_capacity(items.len());
    let mut map = held();
    for item in items {
        let id = format!("media_{}", uuid::Uuid::new_v4().simple());
        let mut attachment = item.attachment;
        attachment["id"] = json!(id);
        map.insert(id.clone(), Arc::new(Held { source: item.source, read: OnceLock::new() }));
        attachments.push(attachment);
        ids.push(id);
    }
    (attachments, Holding { ids })
}

pub(super) fn problem(args: &Value) -> Option<String> {
    let id = args.get("id").and_then(Value::as_str).is_some_and(|id| !id.is_empty());
    if !id {
        return Some("takes { id } (an attachment's id, from the prompt.submit in flight)".into());
    }
    let offset = args.get("offset");
    let whole = offset.is_none_or(|offset| offset.as_f64().is_some_and(|at| at.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&at)));
    (!whole).then(|| format!("takes offset, a whole number of bytes from 0 (got {})", super::js_string(offset.unwrap_or(&Value::Null))))
}

fn slice(read: Read, at: usize) -> Value {
    let (kind, media_type, bytes) = match read {
        Read::Bytes { kind, media_type, bytes } => (kind, media_type, bytes),
        Read::Unreadable(text) => return json!({ "unreadable": text }),
        Read::Deny(deny) => return json!({ "deny": deny }),
    };
    let size = bytes.len();
    if at > 0 && at >= size {
        return json!({ "deny": format!("offset {at} is at or past the item's {size} bytes") });
    }
    let reach = at.saturating_add(SLICE_MAX).min(size);
    let end = if reach < size { reach - (reach - at) % 3 } else { reach };
    let mut made = json!({
        "type": kind,
        "mediaType": media_type,
        "base64": base64::engine::general_purpose::STANDARD.encode(&bytes[at.min(end)..end]),
        "size": size,
    });
    if end < size {
        made["next"] = json!(end);
    }
    made
}

pub(super) fn read(args: &Value) -> Value {
    let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
    let listed = args.get("listed").and_then(Value::as_array).is_some_and(|listed| listed.iter().any(|item| item.as_str() == Some(id)));
    let item = held().get(id).cloned();
    let Some(item) = item.filter(|_| listed) else { return json!({ "deny": NOT_IN_FLIGHT }) };
    let read = item.read.get_or_init(|| item.source.read()).clone();
    let at = args.get("offset").and_then(Value::as_f64).unwrap_or(0.0) as usize;
    // The item let go while it was read answers as no longer held.
    if !held().contains_key(id) {
        return json!({ "deny": NOT_IN_FLIGHT });
    }
    slice(read, at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_submit_hook_reads_the_bytes_its_attachments_list() {
        let (dir, engine, rt) = super::super::prompt_box::started("reader", "export const register = (on) => {\n\
              on('prompt.submit', async ($, e, next) => {\n\
                const [item] = e.attachments\n\
                const read = await $.prompt.media({ id: item.id })\n\
                const other = await $.prompt.media({ id: 'media_none' })\n\
                const bad = await $.prompt.media({}).catch((error) => String(error.message))\n\
                const said = [item.type, read.type, read.mediaType, read.size, read.base64, other.deny, bad].join('|')\n\
                return next({ ...e, text: said, attachments: [] })\n\
              })\n\
            }\n");
        let block = json!({ "type": "document", "source": { "type": "base64", "media_type": "text/plain", "data": "aGVsbG8=" } });
        let item = Item::from_block(&block, crate::image_input::limits_for("claude-test")).expect("a document attaches");
        let (attachments, holding) = hold(vec![item]);
        let id = attachments[0]["id"].as_str().unwrap().to_string();
        assert!(id.starts_with("media_") && attachments[0]["type"] == "document");
        let prompt = super::super::Prompt { text: "look".into(), wait: false, origin: json!({ "kind": "user" }), command: None, attachments };
        let session = super::super::Session { cwd: dir.clone(), session_id: "s1".into(), interactive: true, model: "claude-test".into(), runtime: std::sync::Weak::new() };
        let outcome = rt.block_on(engine.prompt_submit(&session, &prompt, |_, _| async { None }));
        let Some(super::super::PromptOutcome::Arrived { text, .. }) = outcome else { panic!("the prompt did not arrive: {outcome:?}") };
        assert_eq!(text, format!("document|document|text/plain|5|aGVsbG8=|{NOT_IN_FLIGHT}|prompt.media: takes {{ id }} (an attachment's id, from the prompt.submit in flight) (host check)"));
        drop(holding);
        assert_eq!(read(&json!({ "id": id, "listed": [id] })), json!({ "deny": NOT_IN_FLIGHT }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_slice_ends_on_whole_base64_groups_and_names_where_the_next_starts() {
        let read = || Read::Bytes { kind: "document", media_type: "text/plain".into(), bytes: vec![7u8; SLICE_MAX + 10] };
        let first = slice(read(), 0);
        assert_eq!(first["next"], json!(SLICE_MAX - 1), "4 MiB less the bytes past the last whole group of three");
        assert_eq!(first["size"], json!(SLICE_MAX + 10));
        let rest = slice(read(), SLICE_MAX - 1);
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(rest["base64"].as_str().unwrap()).unwrap().len(), 11);
        assert!(rest.get("next").is_none());
        assert_eq!(slice(read(), SLICE_MAX + 10), json!({ "deny": format!("offset {} is at or past the item's {} bytes", SLICE_MAX + 10, SLICE_MAX + 10) }));
        let empty = Read::Bytes { kind: "document", media_type: "text/plain".into(), bytes: Vec::new() };
        assert_eq!(slice(empty, 0), json!({ "type": "document", "mediaType": "text/plain", "base64": "", "size": 0 }));
    }

    #[test]
    fn the_host_check_names_a_missing_id_and_a_bad_offset() {
        assert_eq!(problem(&json!({})).as_deref(), Some("takes { id } (an attachment's id, from the prompt.submit in flight)"));
        assert_eq!(problem(&json!({ "id": "m", "offset": -1 })).as_deref(), Some("takes offset, a whole number of bytes from 0 (got -1)"));
        assert_eq!(problem(&json!({ "id": "m", "offset": 1.5 })).as_deref(), Some("takes offset, a whole number of bytes from 0 (got 1.5)"));
        assert_eq!(problem(&json!({ "id": "m", "offset": 3 })), None);
    }
}
