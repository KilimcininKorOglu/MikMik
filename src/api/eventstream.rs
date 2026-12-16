use base64::Engine;
use serde_json::{json, Value};

const PRELUDE: usize = 12;
const MIN_FRAME: usize = 16;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    More,
    Ended,
}

type Headers = Vec<(String, Option<String>)>;

#[derive(Default)]
pub(crate) struct Decoder {
    pending: Vec<u8>,
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

fn be32(data: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

fn headers(frame: &[u8], end: usize) -> Result<Headers, String> {
    let range = || "Length out of range of buffer".to_string();
    let mut at = PRELUDE;
    let mut out = Headers::new();
    let take = |at: &mut usize, count: usize| -> Result<(usize, usize), String> {
        if *at + count > frame.len() {
            return Err(range());
        }
        let start = *at;
        *at += count;
        Ok((start, *at))
    };
    while at < end {
        let name_len = *frame.get(at).ok_or_else(range)? as usize;
        at += 1;
        let (start, stop) = take(&mut at, name_len)?;
        let name = String::from_utf8_lossy(&frame[start..stop]).into_owned();
        let kind = *frame.get(at).ok_or_else(range)?;
        at += 1;
        let mut value = None;
        match kind {
            0 | 1 => {}
            2 => {
                take(&mut at, 1)?;
            }
            3 => {
                take(&mut at, 2)?;
            }
            4 => {
                take(&mut at, 4)?;
            }
            5 | 8 => {
                take(&mut at, 8)?;
            }
            6 | 7 => {
                let (start, _) = take(&mut at, 2)?;
                let len = u16::from_be_bytes([frame[start], frame[start + 1]]) as usize;
                let (start, stop) = take(&mut at, len)?;
                if kind == 7 {
                    value = Some(String::from_utf8_lossy(&frame[start..stop]).into_owned());
                }
            }
            9 => {
                take(&mut at, 16)?;
            }
            _ => return Err("Unrecognized header type tag".to_string()),
        }
        out.push((name, value));
    }
    Ok(out)
}

fn header<'a>(headers: &'a Headers, name: &str) -> Result<&'a str, String> {
    headers
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_deref().unwrap_or(""))
        .ok_or_else(|| format!("Event stream message has no {name} header"))
}

enum Frame {
    Chunk(Vec<u8>),
    Skip,
    Named(Value),
}

fn frame(frame: &[u8]) -> Result<Frame, String> {
    let total = frame.len();
    let prelude_crc = crc32(&frame[..8]);
    if be32(frame, 8) != prelude_crc {
        return Err(format!("Event prelude checksum is {}, not {prelude_crc}.", be32(frame, 8)));
    }
    let message_crc = crc32(&frame[..total - 4]);
    if be32(frame, total - 4) != message_crc {
        return Err(format!("Event checksum is {}, not {message_crc}.", be32(frame, total - 4)));
    }
    let headers_end = PRELUDE + be32(frame, 4) as usize;
    if headers_end > total - 4 {
        return Err("Length out of range of buffer".to_string());
    }
    let headers = headers(&frame[..total - 4], headers_end)?;
    let body = &frame[headers_end..total - 4];
    let message_type = header(&headers, ":message-type")?;
    if message_type == "error" {
        let message = header(&headers, ":error-message").ok().filter(|text| !text.is_empty()).unwrap_or("UnknownError");
        let name = header(&headers, ":error-code")?;
        // A plain error under its own name reads as an SSE error event; one
        // named `Error` is not told apart from any other failure.
        return if name == "Error" || name.is_empty() {
            Err(message.to_string())
        } else {
            Ok(Frame::Named(json!({"type": name, "message": message})))
        };
    }
    if message_type == "exception" {
        let kind = header(&headers, ":exception-type")?;
        let known = [
            "internalServerException",
            "modelStreamErrorException",
            "modelTimeoutException",
            "serviceUnavailableException",
            "throttlingException",
            "validationException",
        ];
        if !known.contains(&kind) {
            return Ok(Frame::Named(json!({"type": kind, "message": String::from_utf8_lossy(body)})));
        }
        let text = String::from_utf8_lossy(body);
        let parsed: Value = if text.is_empty() { json!({}) } else { serde_json::from_str(&text).map_err(|error| error.to_string())? };
        let message = ["message", "Message"]
            .iter()
            .find_map(|key| parsed.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()))
            .unwrap_or("UnknownError");
        return Ok(Frame::Named(json!({"type": kind, "message": message})));
    }
    let event = header(&headers, ":event-type")?;
    if message_type != "event" {
        return Err(format!("Unrecognizable event type: {event}"));
    }
    if event != "chunk" {
        return Ok(Frame::Skip);
    }
    let text = String::from_utf8_lossy(body);
    let parsed: Value = if text.is_empty() { json!({}) } else { serde_json::from_str(&text).map_err(|error| error.to_string())? };
    let Some(bytes) = parsed.get("bytes").filter(|bytes| !bytes.is_null()) else { return Ok(Frame::Skip) };
    let Some(encoded) = bytes.as_str() else { return Err("Expected string, got non-string chunk bytes".to_string()) };
    if encoded.len() % 4 != 0 {
        return Err("Incorrect padding on base64 string.".to_string());
    }
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map(Frame::Chunk)
        .map_err(|_| "Invalid base64 string.".to_string())
}

fn lower_first(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map(|first| first.to_lowercase().chain(chars).collect()).unwrap_or_default()
}

impl Decoder {
    pub(crate) fn push(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<Step, String> {
        self.pending.extend_from_slice(chunk);
        let mut at = 0;
        let result = loop {
            if self.pending.len() - at < 4 {
                break Ok(Step::More);
            }
            let total = be32(&self.pending, at) as usize;
            if total < 4 {
                break Err("Out of bounds access".to_string());
            }
            if self.pending.len() - at < total {
                break Ok(Step::More);
            }
            if total < MIN_FRAME {
                break Err("Event message is too short.".to_string());
            }
            let decoded = frame(&self.pending[at..at + total]);
            at += total;
            match decoded {
                Ok(Frame::Skip) => {}
                Ok(Frame::Chunk(bytes)) => match emit(&bytes, out) {
                    Ok(()) => {}
                    Err(message) => break Err(message),
                },
                Ok(Frame::Named(error)) => {
                    out.extend_from_slice(error_event(&error).as_bytes());
                    break Ok(Step::Ended);
                }
                Err(message) => break Err(message),
            }
        };
        self.pending.drain(..at);
        result
    }

    pub(crate) fn finish(&self) -> Result<(), String> {
        if self.pending.len() >= 4 {
            return Err("Truncated event message received.".to_string());
        }
        Ok(())
    }
}

fn emit(bytes: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
    let text = String::from_utf8_lossy(bytes);
    let value: Value = serde_json::from_str(&text).map_err(|_| format!("Could not parse a Bedrock chunk into JSON: {text}"))?;
    if let Some(kind) = value.get("type").and_then(Value::as_str) {
        out.extend_from_slice(format!("event: {kind}\ndata: {value}\n\n").as_bytes());
    }
    Ok(())
}

fn error_event(error: &Value) -> String {
    let kind = error.get("type").and_then(Value::as_str).unwrap_or("");
    let error = json!({"type": lower_first(kind), "message": error.get("message").cloned().unwrap_or(Value::Null)});
    format!("event: error\ndata: {}\n\n", json!({"type": "error", "error": error}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_of(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
        let mut head = Vec::new();
        for (name, value) in headers {
            head.push(name.len() as u8);
            head.extend_from_slice(name.as_bytes());
            head.push(7);
            head.extend_from_slice(&(value.len() as u16).to_be_bytes());
            head.extend_from_slice(value.as_bytes());
        }
        let total = PRELUDE + head.len() + payload.len() + 4;
        let mut out = Vec::new();
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&(head.len() as u32).to_be_bytes());
        let prelude = crc32(&out);
        out.extend_from_slice(&prelude.to_be_bytes());
        out.extend_from_slice(&head);
        out.extend_from_slice(payload);
        let message = crc32(&out);
        out.extend_from_slice(&message.to_be_bytes());
        out
    }

    fn chunk(event: &Value) -> Vec<u8> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(event.to_string());
        frame_of(&[(":message-type", "event"), (":event-type", "chunk")], json!({"bytes": encoded}).to_string().as_bytes())
    }

    fn decode(frames: &[u8], split: usize) -> (Result<Step, String>, String) {
        let mut decoder = Decoder::default();
        let mut out = Vec::new();
        let mut last = Ok(Step::More);
        for piece in frames.chunks(split) {
            last = decoder.push(piece, &mut out);
            if last != Ok(Step::More) {
                break;
            }
        }
        if last == Ok(Step::More) {
            last = decoder.finish().map(|()| Step::More);
        }
        (last, String::from_utf8(out).unwrap())
    }

    #[test]
    fn chunks_become_named_sse_events_at_every_split() {
        let mut body = chunk(&json!({"type": "message_start", "message": {"id": "m"}}));
        body.extend(chunk(&json!({"type": "message_stop"})));
        for split in [1, 3, 7, 16, body.len()] {
            let (result, sse) = decode(&body, split);
            assert_eq!(result, Ok(Step::More), "split {split}");
            assert_eq!(
                sse,
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n\
                 event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                "split {split}"
            );
        }
    }

    #[test]
    fn a_named_exception_ends_the_stream_as_an_error_event() {
        let body = frame_of(&[(":message-type", "exception"), (":exception-type", "throttlingException")], br#"{"message":"slow down"}"#);
        let (result, sse) = decode(&body, 5);
        assert_eq!(result, Ok(Step::Ended));
        assert_eq!(sse, "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"throttlingException\",\"message\":\"slow down\"}}\n\n");
    }

    #[test]
    fn an_unnamed_exception_keeps_its_own_name_and_text() {
        let body = frame_of(&[(":message-type", "exception"), (":exception-type", "weirdException")], b"plain text");
        let (_, sse) = decode(&body, 100);
        assert!(sse.contains("\"type\":\"weirdException\"") && sse.contains("\"message\":\"plain text\""), "{sse}");
    }

    #[test]
    fn a_damaged_or_cut_frame_is_a_failure() {
        let mut body = chunk(&json!({"type": "ping"}));
        let last = body.len() - 1;
        body[last] ^= 1;
        assert!(decode(&body, 100).0.unwrap_err().starts_with("Event checksum is"));
        let mut body = chunk(&json!({"type": "ping"}));
        body[9] ^= 1;
        assert!(decode(&body, 100).0.unwrap_err().starts_with("Event prelude checksum is"));
        let body = chunk(&json!({"type": "ping"}));
        assert_eq!(decode(&body[..body.len() - 3], 100).0, Err("Truncated event message received.".to_string()));
        assert_eq!(decode(b"event: x\ndata: {}\n\n", 100).0, Err("Truncated event message received.".to_string()));
    }

    #[test]
    fn a_chunk_that_is_not_json_names_its_text() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("nope");
        let body = frame_of(&[(":message-type", "event"), (":event-type", "chunk")], json!({"bytes": encoded}).to_string().as_bytes());
        assert_eq!(decode(&body, 100).0, Err("Could not parse a Bedrock chunk into JSON: nope".to_string()));
    }
}
