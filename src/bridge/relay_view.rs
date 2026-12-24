//! What a relay gets beyond the frames for claude.ai: the earlier
//! conversation and the results of the tools.

use serde_json::{json, Value};

use crate::util::ValueExt;

/// The most history that one connection sends, in serialized bytes.
const HISTORY_BYTES: usize = 16 * 1024 * 1024;

/// The newest rows of the conversation that a relay can show. A conversation
/// whose history is held back gives none.
pub fn history<'a>(cse: &str, rows: impl IntoIterator<Item = &'a Value> + Copy) -> Vec<Value> {
    if rows.into_iter().any(|row| row.str_at("type") == Some("history-suppression")) {
        return Vec::new();
    }
    let mut room = HISTORY_BYTES;
    let mut events: Vec<Value> = super::sdk_bridge::history(rows)
        .iter()
        .rev()
        .map(super::relay_rules::shorten)
        .take_while(|event| {
            let size = event.to_string().len();
            let fits = size <= room;
            room = room.saturating_sub(size);
            fits
        })
        .collect();
    events.reverse();
    for event in &mut events {
        event["session_id"] = json!(cse);
    }
    events
}

pub fn tool_result(cse: &str, id: &str, content: &str, is_error: bool, uuid: Option<&str>) -> Value {
    super::relay_rules::shorten(&json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": id, "content": content, "is_error": is_error}],
        },
        "parent_tool_use_id": null,
        "session_id": cse,
        "uuid": uuid.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, uuid: &str, content: Value) -> Value {
        json!({"type": kind, "uuid": uuid, "message": {"role": kind, "content": content}})
    }

    #[test]
    fn the_history_names_its_session_and_keeps_the_order() {
        let rows = [row("user", "u1", json!("Hello")), row("assistant", "a1", json!([{"type": "text", "text": "Hi"}]))];
        let events = history("cse_1", &rows);
        let shown: Vec<(&str, &str)> = events.iter().map(|event| (event["uuid"].as_str().unwrap(), event["session_id"].as_str().unwrap())).collect();
        assert_eq!(shown, [("u1", "cse_1"), ("a1", "cse_1")]);
        assert!(events.iter().all(|event| event["historical"] == true));
    }

    #[test]
    fn a_conversation_with_a_held_back_history_sends_none() {
        let rows = [row("user", "u1", json!("Hello")), json!({"type": "history-suppression"})];
        assert_eq!(history("cse_1", &rows), Vec::<Value>::new());
    }

    // The relay refuses a request body over 32 MB, and a refused batch would
    // lose the whole history.
    #[test]
    fn a_long_history_sends_its_newest_rows_within_the_limit() {
        let rows: Vec<Value> = (0..150)
            .map(|index| row("assistant", &format!("a{index}"), json!([{"type": "tool_use", "id": format!("t{index}"), "name": "Write", "input": {
                "a": "x".repeat(60_000), "b": "x".repeat(60_000), "c": "x".repeat(60_000), "content": "x".repeat(1_000_000),
            }}])))
            .collect();
        let events = history("cse_1", &rows);
        assert!(!events.is_empty() && events.len() < rows.len(), "{}", events.len());
        assert_eq!(events.last().unwrap()["uuid"], "a149");
        assert!(events.iter().map(|event| event.to_string().len()).sum::<usize>() <= HISTORY_BYTES + events.len() * 64);
    }
}
