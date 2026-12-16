use std::sync::Mutex;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{ContentBlock, MessagesRequest};

pub(super) const STRIPS_PER_QUERY: u32 = 2;

fn listed_path(path: &str) -> Option<Vec<usize>> {
    let parts: Vec<&str> = path.split('.').collect();
    let indices = match parts.as_slice() {
        ["messages", m, "content", c] => vec![m.parse().ok()?, c.parse().ok()?],
        ["messages", m, "content", c, "content", n] => vec![m.parse().ok()?, c.parse().ok()?, n.parse().ok()?],
        _ => return None,
    };
    parts.iter().skip(1).step_by(2).all(|digits| digits.bytes().all(|b| b.is_ascii_digit())).then_some(indices)
}

pub(super) struct Listing {
    paths: Vec<String>,
    max_side: Value,
}

pub(super) fn listing(status: u16, body: &str) -> Option<Listing> {
    if status != 400 {
        return None;
    }
    let parsed: Value = serde_json::from_str(body).ok()?;
    let details = parsed.pointer("/error/details")?;
    if details.get("error_code").and_then(Value::as_str) != Some("image_dimensions_too_large") {
        return None;
    }
    let paths = details.get("paths")?.as_array()?;
    if paths.is_empty() {
        return None;
    }
    let paths = paths.iter().map(|path| path.as_str().map(str::to_string)).collect::<Option<Vec<_>>>()?;
    let max_side = details.get("max_side_length_pixels").filter(|value| value.is_number())?.clone();
    Some(Listing { paths, max_side })
}

fn source_key(source: &Value) -> Option<String> {
    match source.get("type").and_then(Value::as_str) {
        Some("url") => source.get("url").and_then(Value::as_str).map(|url| format!("url:{url}")),
        Some("file") => source.get("file_id").and_then(Value::as_str).map(|id| format!("file:{id}")),
        Some("base64") => {
            let data = source.get("data").and_then(Value::as_str)?;
            Some(format!("base64:{}:{:x}", data.encode_utf16().count(), Sha256::digest(data.as_bytes())))
        }
        _ => None,
    }
}

fn placeholder(max_side: &Value) -> String {
    format!(
        "[Image removed: the API could not process this image (its longest side is over {max_side} pixels). The file may be unsupported or corrupt; do not retry reading it. If you need to inspect it, use a shell command instead.]"
    )
}

static REPLACED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn replaced() -> std::sync::MutexGuard<'static, Vec<(String, String)>> {
    REPLACED.lock().unwrap_or_else(|error| error.into_inner())
}

pub(super) fn strip_listed(request: &mut MessagesRequest, sent: &Value, listing: &Listing) -> bool {
    let mut keys: Vec<String> = Vec::new();
    for path in &listing.paths {
        let Some(indices) = listed_path(path) else { continue };
        let mut block = sent.get("messages").and_then(|messages| messages.get(indices[0])).and_then(|message| message.get("content")).and_then(|content| content.get(indices[1]));
        if let Some(&nested) = indices.get(2) {
            block = block.and_then(|block| block.get("content")).and_then(|content| content.get(nested));
        }
        let Some(block) = block.filter(|block| block.get("type").and_then(Value::as_str) == Some("image")) else { continue };
        if let Some(key) = block.get("source").and_then(|source| keyed_source("image", source)) {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    if keys.is_empty() {
        return false;
    }
    // A later listing keeps the first placeholder (`zW?.replacedImages.placeholder`).
    let text = {
        let mut recorded = replaced();
        let text = recorded.iter().find(|(_, text)| text.contains("its longest side is over")).map(|(_, text)| text.clone()).unwrap_or_else(|| placeholder(&listing.max_side));
        for key in &keys {
            if !recorded.iter().any(|(known, _)| known == key) {
                recorded.push((key.clone(), text.clone()));
            }
        }
        text
    };
    let pairs: Vec<(String, String)> = keys.into_iter().map(|key| (key, text.clone())).collect();
    replace(request, &pairs)
}

pub(super) fn strip_refused(request: &mut MessagesRequest, sent: &Value, message: &str) -> Option<String> {
    let kind = super::failures::media_kind(message)?;
    let lower = message.to_ascii_lowercase();
    let unsupported = kind == "document" && (lower.contains("does not support pdf input") || lower.contains("does not support pdfs"));
    static PATH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"messages[.\[](\d+)[\].]+content[.\[](\d+)[\].]+(?:tool_result[.\[]content[.\[](\d+)[\].]+)?(?:image|document|pdf)\b").unwrap()
    });
    let path = PATH.captures(message)?;
    let index = |i: usize| path.get(i)?.as_str().parse::<usize>().ok();
    let mut block = sent.get("messages")?.get(index(1)?)?.get("content")?.get(index(2)?)?;
    if let Some(nested) = index(3) { block = block.get("content")?.get(nested)?; }
    if block.get("type")?.as_str()? != kind { return None; }
    let key = source_key(block.get("source")?)?;
    let placeholder = if unsupported {
        "[Document removed: this model does not accept whole PDF documents. This is not a problem with the file; if it is a file on disk, read specific pages with the Read tool's pages parameter (returned as images), and do not read it again without pages.]".to_owned()
    } else {
        let (label, advice) = if kind == "image" { ("Image", "If you need to inspect it, use a shell command instead.") }
            else { ("Document", "Try reading the file a different way (e.g., extract text with pdftotext).") };
        format!("[{label} removed: the API could not process this {kind}. The file may be unsupported or corrupt; do not retry reading it. {advice}]")
    };
    let pair = (format!("{kind}:{key}"), placeholder);
    if !replace(request, std::slice::from_ref(&pair)) { return None; }
    if !unsupported { replaced().push(pair); }
    Some(if unsupported { super::failures::PDF_UNSUPPORTED.to_owned() } else { super::failures::media_removed(kind, !crate::transcript::interactive()) })
}

fn keyed_source(kind: &str, source: &Value) -> Option<String> {
    Some(format!("{kind}:{}", source_key(source)?))
}

pub(super) fn apply_recorded(request: &mut std::borrow::Cow<'_, MessagesRequest>) {
    let recorded = replaced().clone();
    if recorded.is_empty() || !request.messages.iter().any(|message| message.content.iter().any(|block| holds_recorded(block, &recorded))) {
        return;
    }
    replace(request.to_mut(), &recorded);
}

fn holds_recorded(block: &ContentBlock, recorded: &[(String, String)]) -> bool {
    match block {
        ContentBlock::Image { source, .. } => keyed_source("image", source).is_some_and(|key| recorded.iter().any(|(known, _)| *known == key)),
        ContentBlock::Document { source, .. } => keyed_source("document", source).is_some_and(|key| recorded.iter().any(|(known, _)| *known == key)),
        ContentBlock::ToolResult { content: Value::Array(items), .. } => items.iter().any(|item| nested_placeholder(item, recorded).is_some()),
        _ => false,
    }
}

fn nested_placeholder<'a>(item: &Value, recorded: &'a [(String, String)]) -> Option<&'a str> {
    let kind = item.get("type")?.as_str()?;
    if !matches!(kind, "image" | "document") { return None; }
    let key = keyed_source(kind, item.get("source")?)?;
    recorded.iter().find(|(known, _)| *known == key).map(|(_, text)| text.as_str())
}

fn replace(request: &mut MessagesRequest, pairs: &[(String, String)]) -> bool {
    let mut changed = false;
    for message in request.messages.iter_mut().filter(|message| message.role == "user") {
        for block in message.content.iter_mut() {
            match block {
                ContentBlock::Image { .. } | ContentBlock::Document { .. } => {
                    let key = match block {
                        ContentBlock::Image { source, .. } => keyed_source("image", source),
                        ContentBlock::Document { source, .. } => keyed_source("document", source),
                        _ => unreachable!(),
                    };
                    if let Some((_, text)) = pairs.iter().find(|(known, _)| Some(known) == key.as_ref()) {
                        *block = ContentBlock::text(text.clone());
                        changed = true;
                    }
                }
                ContentBlock::ToolResult { content: Value::Array(items), .. } => {
                    for item in items.iter_mut() {
                        if let Some(text) = nested_placeholder(item, pairs) {
                            *item = serde_json::json!({"type": "text", "text": text});
                            changed = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusing_a_pdf_warns_and_keeps_an_image_with_the_same_source() {
        let mut request = crate::api::text_request("claude-haiku-5-5", None, "read", 100, None, None);
        let source = serde_json::json!({"type":"file", "file_id":"pdf-refusal-fixture"});
        request.messages[0].content = vec![
            ContentBlock::Image { source: source.clone(), fields: Default::default() },
            ContentBlock::Document { source, fields: Default::default() },
        ];
        let sent = serde_json::to_value(&request).unwrap();
        let notice = strip_refused(&mut request, &sent, "messages.0.content.1.document: this model does not support PDF input").unwrap();
        assert!(notice.contains("a PDF in the conversation was removed"));
        assert!(matches!(request.messages[0].content[0], ContentBlock::Image { .. }));
        assert!(request.messages[0].text().contains("read specific pages"));
        assert!(strip_refused(&mut request, &sent, "messages.0.content.1.document: this model does not support PDF input").is_none());
    }

    #[test]
    fn a_listing_needs_the_code_paths_and_a_numeric_limit() {
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"too big","details":{"error_code":"image_dimensions_too_large","paths":["messages.0.content.1"],"max_side_length_pixels":8000}}}"#;
        assert!(listing(400, body).is_some());
        assert!(listing(413, body).is_none());
        assert!(listing(400, &body.replace("8000", "\"8000\"")).is_none());
        assert!(listing(400, &body.replace(r#"["messages.0.content.1"]"#, "[]")).is_none());
        assert_eq!(listed_path("messages.2.content.0.content.3"), Some(vec![2, 0, 3]));
        assert_eq!(listed_path("messages.2.content.x"), None);
        assert_eq!(listed_path("system.0"), None);
    }
}
