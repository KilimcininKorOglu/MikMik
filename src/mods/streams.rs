use std::future::Future;
use std::sync::Arc;

use serde_json::{json, Value};

use super::engine::Answer;

pub(super) enum Item {
    Piece(Value),
    End(Answer),
}

pub(super) type Sink = tokio::sync::mpsc::UnboundedSender<Item>;

pub(super) struct HostStream {
    pieces: Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Item>>>,
    work: tokio::task::JoinHandle<()>,
}

impl Drop for HostStream {
    fn drop(&mut self) {
        self.work.abort();
    }
}

pub(super) fn start<F, Fut>(io: &tokio::runtime::Runtime, work: F) -> HostStream
where
    F: FnOnce(Sink) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (sink, pieces) = tokio::sync::mpsc::unbounded_channel();
    HostStream { pieces: Arc::new(tokio::sync::Mutex::new(pieces)), work: io.spawn(work(sink)) }
}

pub(super) fn reader(stream: &HostStream) -> Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Item>>> {
    stream.pieces.clone()
}

pub(super) async fn next(pieces: Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Item>>>, op: &str) -> Answer {
    match pieces.lock().await.recv().await {
        Some(Item::Piece(value)) => Ok(Some(json!({ "done": false, "value": value }))),
        Some(Item::End(Ok(value))) => Ok(Some(json!({ "done": true, "value": value.unwrap_or(Value::Null) }))),
        Some(Item::End(Err(error))) => Err(error),
        None => Err(format!("$.{op}: the stream was let go")),
    }
}

pub(super) fn decode(carry: &mut Vec<u8>, chunk: &[u8]) -> String {
    carry.extend_from_slice(chunk);
    let cut = match std::str::from_utf8(carry) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => carry.len(),
    };
    let text = String::from_utf8_lossy(&carry[..cut]).into_owned();
    carry.drain(..cut);
    text
}

pub(super) fn piece(chunk: &[u8], as_bytes: bool, carry: &mut Vec<u8>) -> Option<Value> {
    if as_bytes {
        return (!chunk.is_empty()).then(|| json!({ "base64": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, chunk) }));
    }
    let text = decode(carry, chunk);
    (!text.is_empty()).then(|| json!({ "text": text }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_split_across_pieces_is_held_until_it_is_whole() {
        let mut carry = Vec::new();
        let bytes = "aé".as_bytes();
        assert_eq!(piece(&bytes[..2], false, &mut carry), Some(json!({ "text": "a" })));
        assert_eq!(piece(&bytes[2..], false, &mut carry), Some(json!({ "text": "é" })));
        assert!(carry.is_empty());
        assert_eq!(piece(b"hi", true, &mut carry), Some(json!({ "base64": "aGk=" })));
    }
}
