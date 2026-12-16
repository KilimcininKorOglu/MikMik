//! What `$.model.complete({ from })` continues (d.ts 337→339
//! `ModelPrefixRequest`): the main conversation's last request as
//! `$.model.fork` reads it, or an agent's, kept for the 16 agents that
//! answered last, dropped at the agent's compaction, and kept only while a
//! mod that makes these calls is loaded.
//!
//! Refusals are the 2.1.346 pool's (@87688387): `nothing to read: no
//! request of that conversation is held`, `nothing to read: no such row in
//! its last request, or none to keep`.

use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::api::{ContentBlock, Message, MessagesRequest};

pub(super) const NOT_HELD: &str = "nothing to read: no request of that conversation is held";
pub(super) const NO_ROW: &str = "nothing to read: no such row in its last request, or none to keep";
pub(super) const NOT_BUILT: &str = "that conversation's request could not be built";

const AGENTS_KEPT: usize = 16;

struct Kept {
    agent: String,
    request: Arc<MessagesRequest>,
    replies: Vec<Message>,
}

/// Agents' last requests, the one that answered last at the end.
static AGENTS: Mutex<Vec<Kept>> = Mutex::new(Vec::new());

fn agents() -> std::sync::MutexGuard<'static, Vec<Kept>> {
    AGENTS.lock().unwrap_or_else(|error| error.into_inner())
}

/// An agent sent `request`: it is what a `from: { agentId }` call reads,
/// while a mod that makes such calls is loaded.
pub(crate) fn keep_agent_request(agent: &str, request: &Arc<MessagesRequest>) {
    let mut kept = agents();
    let at = kept.iter().position(|entry| entry.agent == agent);
    if !super::makes_model_calls() {
        if let Some(at) = at {
            kept.remove(at);
        }
        return;
    }
    match at {
        Some(at) => {
            kept[at].request = request.clone();
            kept[at].replies.clear();
        }
        None => {
            if kept.len() >= AGENTS_KEPT {
                kept.remove(0);
            }
            kept.push(Kept { agent: agent.to_string(), request: request.clone(), replies: Vec::new() });
        }
    }
}

/// An agent's reply: it moves to the end, the one that answered last.
pub(crate) fn keep_agent_reply(agent: &str, reply: &Message) {
    let mut kept = agents();
    let Some(at) = kept.iter().position(|entry| entry.agent == agent) else { return };
    if !super::makes_model_calls() {
        kept.remove(at);
        return;
    }
    let mut entry = kept.remove(at);
    entry.replies.push(reply.clone());
    kept.push(entry);
}

/// An agent compacted: until it sends again there is nothing to continue.
pub(crate) fn forget_agent(agent: &str) {
    agents().retain(|entry| entry.agent != agent);
}

/// The conversation `agent` names (none: the main one), its last request
/// with the replies it drew.
pub(super) fn snapshot(rt: &crate::tools::Runtime, agent: Option<&str>) -> Option<MessagesRequest> {
    let Some(agent) = agent else { return crate::agent::fork_snapshot(rt) };
    let kept = agents();
    let entry = kept.iter().find(|entry| entry.agent == agent)?;
    let mut request = MessagesRequest::clone(&entry.request);
    request.messages.extend(entry.replies.iter().cloned());
    request.scope = rt.api.request_scope().ok();
    Some(request)
}

/// Resolve the prefix before dispatching hooks and again after any rewrite.
pub(super) fn conversation(rt: &crate::tools::Runtime, from: &Value) -> Result<MessagesRequest, &'static str> {
    let agent = from.get("agentId").and_then(Value::as_str);
    let mut request = snapshot(rt, agent).ok_or(NOT_HELD)?;
    request.messages = match from.get("upTo").and_then(Value::as_str) {
        Some(uuid) => {
            let transcript = rt.session.try_lock().ok().and_then(|held| held.as_ref().map(|session| session.path.clone()));
            let row = super::rows::row(transcript, agent, uuid).ok_or(NO_ROW)?;
            up_to(&request.messages, &row).ok_or(NO_ROW)?
        }
        None => crate::agent::without_trailing_tool_uses(request.messages),
    };
    if request.messages.is_empty() {
        return Err(NO_ROW);
    }
    Ok(request)
}

/// Keep the turn's system context last so the wire encoder can join the
/// first new user message to the conversation's last user message.
pub(super) fn append(request: &mut MessagesRequest, added: impl IntoIterator<Item = Message>) -> usize {
    let messages = &mut request.messages;
    let at = messages.iter().rposition(|message| message.role != "system").map_or(0, |i| i + 1);
    let before = messages.len();
    messages.extend(added);
    let count = messages.len() - before;
    messages[at..].rotate_right(count);
    let merged = messages[at..at + count].windows(2).filter(|pair| pair[0].role == "user" && pair[1].role == "user").count();
    count - merged
}

fn row_texts(row: &Value) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut uses = Vec::new();
    let mut results = Vec::new();
    let mut texts = Vec::new();
    match row.pointer("/message/content") {
        Some(Value::String(text)) => texts.push(text.clone()),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                let text = |key: &str| block.get(key).and_then(Value::as_str).map(str::to_string);
                match block.get("type").and_then(Value::as_str) {
                    Some("tool_use") => uses.extend(text("id")),
                    Some("tool_result") => results.extend(text("tool_use_id")),
                    Some("text") => texts.extend(text("text")),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    texts.retain(|text| !text.trim().is_empty());
    (uses, results, texts)
}

/// The messages up to the block that holds `row` (`upTo`), less a tool
/// call answered past it; `None` where no block holds it or none is left.
pub(super) fn up_to(messages: &[Message], row: &Value) -> Option<Vec<Message>> {
    let role = row.pointer("/message/role").and_then(Value::as_str).or_else(|| row.get("type").and_then(Value::as_str))?;
    let (uses, results, texts) = row_texts(row);
    let holds = |block: &ContentBlock| match block {
        ContentBlock::ToolUse { id, .. } => uses.iter().any(|anchor| anchor == id),
        ContentBlock::ToolResult { tool_use_id, .. } => results.iter().any(|anchor| anchor == tool_use_id),
        ContentBlock::Text { text, .. } => texts.iter().any(|anchor| text.contains(anchor.as_str())),
        _ => false,
    };
    let (at, block) = messages.iter().enumerate().rev().filter(|(_, message)| message.role == role).find_map(|(at, message)| {
        message.content.iter().rposition(&holds).map(|block| (at, block))
    })?;
    let mut kept: Vec<Message> = messages[..at].to_vec();
    let mut last = messages[at].clone();
    last.content.truncate(block + 1);
    kept.push(last);
    let answered: Vec<String> = kept
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect();
    for message in &mut kept {
        message.content.retain(|block| !matches!(block, ContentBlock::ToolUse { id, .. } if !answered.contains(id)));
    }
    kept.retain(|message| !message.content.is_empty());
    (!kept.is_empty()).then_some(kept)
}

/// The caller's messages as the conversation takes them after its own.
pub(super) fn appended(messages: &[Value]) -> Option<Vec<Message>> {
    super::model_messages::wire_messages(messages, false)
        .into_iter()
        .map(|message| {
            let blocks: Vec<ContentBlock> = message["content"]
                .as_array()?
                .iter()
                .map(|block| {
                    serde_json::from_value::<ContentBlock>(block.clone()).unwrap_or_else(|_| ContentBlock::text(block.to_string()))
                })
                .collect();
            Some(match message["role"].as_str() {
                Some("assistant") => Message::assistant_blocks(blocks),
                _ => Message::user_blocks(blocks),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(role: &str, content: Value) -> Value {
        json!({ "type": role, "uuid": "r", "message": { "role": role, "content": content } })
    }

    #[test]
    fn up_to_a_row_keeps_what_was_sent_through_it_and_drops_calls_answered_later() {
        let messages = vec![
            Message::user("first question"),
            Message::assistant_blocks(vec![ContentBlock::text("looking"), ContentBlock::ToolUse { id: "u1".into(), name: "Read".into(), input: json!({}) }]),
            Message::user_blocks(vec![ContentBlock::tool_result("u1", "file", false)]),
            Message::assistant_blocks(vec![ContentBlock::text("done")]),
        ];
        let through_text = up_to(&messages, &row("assistant", json!([{ "type": "text", "text": "looking" }]))).unwrap();
        assert_eq!(through_text.len(), 2);
        assert!(through_text[1].content.iter().all(|block| matches!(block, ContentBlock::Text { .. })));
        let through_result = up_to(&messages, &row("user", json!([{ "type": "tool_result", "tool_use_id": "u1" }]))).unwrap();
        assert_eq!(through_result.len(), 3);
        assert!(matches!(&through_result[1].content[1], ContentBlock::ToolUse { id, .. } if id == "u1"));
        assert!(up_to(&messages, &row("user", json!("never said"))).is_none());
        assert!(up_to(&messages, &json!({ "type": "attachment", "uuid": "r" })).is_none());
    }

    #[test]
    fn appended_messages_drop_their_marks() {
        let made = appended(&[json!({ "role": "user", "content": [{ "type": "text", "text": "Risks?", "cache_control": { "type": "ephemeral" } }] })]).unwrap();
        assert!(matches!(&made[0].content[0], ContentBlock::Text { text, cache_control: None } if text == "Risks?"));
    }
}
