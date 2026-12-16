use base64::Engine;
use serde_json::{json, Value};

pub const NOT_INITIALIZED: &str = "Claude in Chrome bridge is not initialized in this session.";
pub const ABORTED: &str = "Claude in Chrome tool call aborted";

pub fn repl_refusal(code_mode_was_on_earlier: bool) -> String {
    use crate::code_mode::text::{start_command, NAME, TITLE};
    if code_mode_was_on_earlier {
        format!(
            "Claude in Chrome and computer use are not available until the user quits Claude Code: {TITLE} was on earlier in this run, and a background agent may still be working in it. If the user asks for either, tell them why, and to exit, {} (adding --chrome if they started with it) and choose this conversation.",
            start_command(0, Some("--resume"), true)
        )
    } else {
        format!(
            "Claude in Chrome and computer use are not available while this session is in {TITLE}, where the API does not yet add its safety rules for them. If the user asks for either, tell them why, and this: To use them, exit and start a new session with {NAME} off: {} (add --chrome, if you started with it). This conversation can only be continued in {NAME}.",
            start_command(0, None, false)
        )
    }
}

fn not_inlined(reason: &str) -> Value {
    json!({"type": "text", "text": format!("[Image from Claude in Chrome \u{2014} {reason}; not inlined]")})
}

fn inlinable(mime: Option<&str>) -> bool {
    let Some(mime) = mime.filter(|mime| !mime.is_empty()) else { return false };
    let base = mime.split(';').next().unwrap_or("").trim().to_lowercase();
    let base = if base == "image/jpg" { "image/jpeg".to_string() } else { base };
    matches!(base.as_str(), "image/png" | "image/jpeg" | "image/gif" | "image/webp")
}

pub fn result_blocks(content: &[Value]) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(content.len());
    for item in content {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => blocks.push(json!({"type": "text", "text": item.get("text").cloned().unwrap_or(Value::Null)})),
            Some("image") => {
                let mime = item.get("mimeType").and_then(Value::as_str);
                if !inlinable(mime) {
                    blocks.push(not_inlined(&format!("unsupported type {}", mime.unwrap_or("unknown"))));
                    continue;
                }
                let data = match item.get("data") {
                    Some(Value::String(data)) => data.clone(),
                    Some(other) => other.to_string(),
                    None => "undefined".to_string(),
                };
                let decoded = base64::engine::general_purpose::STANDARD.decode(data.as_bytes());
                match decoded.ok().and_then(|bytes| image::guess_format(&bytes).ok()) {
                    Some(_) => blocks.push(json!({
                        "type": "image",
                        "source": {"type": "base64", "media_type": mime.unwrap_or(""), "data": data}
                    })),
                    None => blocks.push(not_inlined("could not be decoded")),
                }
            }
            _ => {}
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_and_broken_images_become_notes() {
        let blocks = result_blocks(&[
            json!({"type": "text", "text": "ok"}),
            json!({"type": "image", "mimeType": "image/bmp", "data": "AA=="}),
            json!({"type": "image", "mimeType": "image/png", "data": "not base64!"}),
        ]);
        assert_eq!(blocks[0], json!({"type": "text", "text": "ok"}));
        assert_eq!(blocks[1]["text"], "[Image from Claude in Chrome \u{2014} unsupported type image/bmp; not inlined]");
        assert_eq!(blocks[2]["text"], "[Image from Claude in Chrome \u{2014} could not be decoded; not inlined]");
    }
}
