use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

const STAMPS: [&str; 8] = ["cwd", "entrypoint", "gitBranch", "isSidechain", "parentUuid", "sessionId", "userType", "version"];
const USER_STAMPS: [&str; 8] = ["permissionMode", "promptId", "promptSource", "rowSource", "sentAtMs", "turnOrigin", "turnPosition", "turnPromptId"];
const NO_CONTENT: &str = "(no content)";
const EMPTY_TEXT_REMOVED: &str = "[Empty text removed]";
const NO_MESSAGE_CONTENT: &str = "[No message content]";
const BOOKKEEPING: [&str; 10] = [
    "thinking_drop", "tool_results_cut", "credential_org", "tool_offer_record", "attachment_answer",
    "prompt_snapshot", "prompt_render_point", "whole_texts_withdrawn", "blocked_prompts_withdrawn", "deferred_tools_record",
];

fn kind(row: &Value) -> &str { row.get("type").and_then(Value::as_str).unwrap_or_default() }

fn block_type(block: &Value) -> &str { block.get("type").and_then(Value::as_str).unwrap_or_default() }

fn text_of(block: &Value) -> &str { block.get("text").and_then(Value::as_str).unwrap_or_default() }

fn flag(row: &Value, key: &str) -> bool { row.get(key).and_then(Value::as_bool) == Some(true) }

fn message_id(row: &Value) -> Option<&str> { row.pointer("/message/id").and_then(Value::as_str) }

fn in_memory(row: &Value) -> Value {
    let mut map = row.as_object().cloned().unwrap_or_default();
    for key in STAMPS { map.remove(key); }
    if kind(row) == "user" { for key in USER_STAMPS { map.remove(key); } }
    Value::Object(map)
}

fn blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        Value::Array(items) => items.clone(),
        _ => Vec::new(),
    }
}

fn content_of(message: &Value) -> Vec<Value> { message.pointer("/message/content").map(blocks).unwrap_or_default() }

fn set_content(message: &mut Value, content: Vec<Value>) { message["message"]["content"] = Value::Array(content); }

fn is_thinking(block: &Value) -> bool { matches!(block_type(block), "thinking" | "redacted_thinking") }

fn substantive(block: &Value) -> bool {
    if is_thinking(block) { return false; }
    if block_type(block) != "text" { return true; }
    let text = text_of(block).trim();
    !text.is_empty() && text != NO_CONTENT && text != EMPTY_TEXT_REMOVED
}

fn whitespace_only(content: &[Value]) -> bool {
    let mut seen = false;
    for block in content {
        if !seen && is_thinking(block) { continue; }
        if block_type(block) != "text" { return false; }
        let text = text_of(block).trim();
        if !text.is_empty() && text != NO_CONTENT && text != EMPTY_TEXT_REMOVED { return false; }
        seen = true;
    }
    seen
}

fn array_content(message: &Value) -> Option<&Vec<Value>> { message.pointer("/message/content").and_then(Value::as_array) }

fn thinking_only(message: &Value) -> bool {
    kind(message) == "assistant" && array_content(message).is_some_and(|content| !content.is_empty() && content.iter().all(is_thinking))
}

fn carries_result(message: &Value) -> bool {
    kind(message) == "user" && array_content(message).is_some_and(|content| content.iter().any(|block| block_type(block) == "tool_result"))
}

fn synthetic_error(row: &Value) -> bool {
    kind(row) == "assistant" && flag(row, "isApiErrorMessage") && row.pointer("/message/model").and_then(Value::as_str) == Some("<synthetic>")
}

fn skipped(row: &Value) -> bool {
    match kind(row) {
        "progress" => true,
        "system" => row.get("subtype").and_then(Value::as_str) != Some("local_command") || flag(row, "isDisplayOnly"),
        "user" | "assistant" => flag(row, "isVirtual") || synthetic_error(row),
        "attachment" => row.pointer("/attachment/type").and_then(Value::as_str).is_some_and(|kind| BOOKKEEPING.contains(&kind)),
        _ => false,
    }
}

fn rendered(row: &Value) -> Option<Vec<Value>> {
    let entries = row.get("rendered")?.as_array().filter(|entries| !entries.is_empty())?;
    entries.iter().map(|entry| {
        let content = entry.get("content")?;
        let valid = match content {
            Value::String(text) => !text.is_empty(),
            Value::Array(parts) => !parts.is_empty() && parts.iter().all(|part| block_type(part) == "text" && !text_of(part).is_empty()),
            _ => false,
        };
        valid.then(|| content.clone())
    }).collect()
}

fn meta_message(content: Value, row: &Value) -> Value {
    let mut map = Map::new();
    map.insert("type".into(), json!("user"));
    map.insert("message".into(), json!({"role": "user", "content": content}));
    map.insert("isMeta".into(), json!(true));
    map.insert("uuid".into(), row.get("uuid").cloned().unwrap_or_else(|| json!(uuid::Uuid::new_v4().to_string())));
    if let Some(stamp) = row.get("timestamp") { map.insert("timestamp".into(), stamp.clone()); }
    Value::Object(map)
}

fn results_first(content: Vec<Value>) -> Vec<Value> {
    let (mut results, rest): (Vec<Value>, Vec<Value>) = content.into_iter().partition(|block| block_type(block) == "tool_result");
    results.extend(rest);
    results
}

fn carry_ephemeral(into: &mut Value, other: &Value) {
    if flag(other, "ephemeral") && !flag(into, "ephemeral") {
        into["ephemeral"] = json!(true);
    }
}

fn join_users(head: &Value, next: &Value) -> Value {
    let mut content = content_of(head);
    let after = content_of(next);
    if let (Some(last), Some(first)) = (content.last_mut(), after.first()) {
        if block_type(last) == "text" && block_type(first) == "text" {
            last["text"] = json!(format!("{}\n", text_of(last)));
        }
    }
    content.extend(after);
    let mut joined = head.clone();
    carry_ephemeral(&mut joined, next);
    if flag(head, "isMeta") {
        joined["uuid"] = next.get("uuid").cloned().unwrap_or(Value::Null);
    }
    set_content(&mut joined, results_first(content));
    joined
}

fn joined_result_text(existing: &str, texts: &[&str]) -> String {
    std::iter::once(existing.trim()).chain(texts.iter().map(|text| text.trim()))
        .filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n\n")
}

fn fold_blocks(mut content: Vec<Value>, added: Vec<Value>) -> Vec<Value> {
    let all_text = added.iter().all(|block| block_type(block) == "text");
    let Some(last) = content.last_mut().filter(|last| block_type(last) == "tool_result" && all_text) else {
        content.extend(added);
        return content;
    };
    let texts: Vec<&str> = added.iter().map(text_of).collect();
    match last.get("content") {
        None | Some(Value::Null) => last["content"] = json!(joined_result_text("", &texts)),
        Some(Value::String(existing)) => {
            let joined = joined_result_text(existing, &texts);
            last["content"] = json!(joined);
        }
        Some(Value::Array(parts)) if !parts.iter().any(|part| matches!(block_type(part), "tool_reference" | "search_result")) => {
            let mut parts = parts.clone();
            if let Some(tail) = parts.last_mut().filter(|tail| block_type(tail) == "text") {
                tail["text"] = json!(format!("{}\n", text_of(tail)));
            }
            parts.extend(added);
            last["content"] = Value::Array(parts);
        }
        _ => content.extend(added),
    }
    content
}

fn fold_attachment(head: &Value, next: &Value) -> Value {
    let mut folded = head.clone();
    carry_ephemeral(&mut folded, next);
    set_content(&mut folded, results_first(fold_blocks(content_of(head), content_of(next))));
    folded
}

fn calls_last(content: Vec<Value>) -> Vec<Value> {
    let (mut first_call, mut after_call, mut interleaved, mut prev_thinking, mut prev_call) = (None, false, false, false, false);
    for (index, block) in content.iter().enumerate() {
        if block_type(block) == "tool_use" {
            first_call.get_or_insert(index);
            prev_call = true;
        } else {
            if first_call.is_some() { after_call = true; }
            let thinking = is_thinking(block);
            if thinking && prev_thinking && prev_call { interleaved = true; }
            prev_thinking = thinking;
            prev_call = false;
        }
    }
    if !after_call || interleaved { return content; }
    let (calls, mut rest): (Vec<Value>, Vec<Value>) = content.into_iter().partition(|block| block_type(block) == "tool_use");
    rest.extend(calls);
    rest
}

fn without_block_order(message: &mut Value) {
    if let Some(map) = message.as_object_mut() {
        map.remove("apiBlockIndex");
        map.remove("apiBlockIndices");
    }
}

fn join_assistant(head: &Value, next: &Value) -> Value {
    let mut all = content_of(head);
    all.extend(content_of(next));
    let kept: Vec<Value> = all.iter().enumerate().filter(|(index, block)| {
        let text = text_of(block);
        if block_type(block) != "text" || text.is_empty() || !text.trim().is_empty() { return true; }
        let around = |at: Option<usize>| at.and_then(|at| all.get(at)).is_some_and(is_thinking);
        around(index.checked_sub(1)) && around(Some(index + 1))
    }).map(|(_, block)| block.clone()).collect();
    let content = if kept.iter().any(|block| !is_thinking(block)) { kept } else { all };
    let mut joined = head.clone();
    without_block_order(&mut joined);
    set_content(&mut joined, calls_last(content));
    joined
}

fn join_adjacent_users(messages: Vec<Value>) -> Vec<Value> {
    if !messages.windows(2).any(|pair| kind(&pair[0]) == "user" && kind(&pair[1]) == "user") { return messages; }
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for message in messages {
        match out.last_mut() {
            Some(last) if kind(last) == "user" && kind(&message) == "user" => *last = join_users(last, &message),
            _ => out.push(message),
        }
    }
    out
}

fn ids_with_reply(messages: &[Value]) -> HashSet<String> {
    messages.iter().filter(|message| kind(message) == "assistant")
        .filter(|message| array_content(message).is_some_and(|content| content.iter().any(|block| !is_thinking(block))))
        .filter_map(|message| message_id(message).map(str::to_owned)).collect()
}

fn drop_orphaned_thinking(messages: Vec<Value>) -> Vec<Value> {
    if !messages.iter().any(thinking_only) { return messages; }
    let replied = ids_with_reply(&messages);
    messages.into_iter().filter(|message| !thinking_only(message) || message_id(message).is_some_and(|id| replied.contains(id))).collect()
}

fn drop_whitespace_replies(messages: Vec<Value>, join: bool) -> Vec<Value> {
    let any = messages.iter().any(|message| kind(message) == "assistant" && array_content(message).is_some_and(|content| !content.is_empty() && whitespace_only(content)));
    if !any { return messages; }
    let said: HashSet<String> = messages.iter().filter(|message| kind(message) == "assistant")
        .filter(|message| array_content(message).is_some_and(|content| content.iter().any(substantive)))
        .filter_map(|message| message_id(message).map(str::to_owned)).collect();
    let kept: Vec<Value> = messages.into_iter().filter(|message| {
        if kind(message) != "assistant" || message_id(message).is_some_and(|id| said.contains(id)) { return true; }
        !array_content(message).is_some_and(|content| !content.is_empty() && whitespace_only(content))
    }).collect();
    if !join { return kept; }
    let mut out: Vec<Value> = Vec::with_capacity(kept.len());
    for message in kept {
        match out.last_mut() {
            Some(last) if kind(last) == "user" && kind(&message) == "user" && !flag(last, "interruptedByShutdown") && !flag(&message, "interruptedByShutdown") => {
                *last = join_users(last, &message);
            }
            _ => out.push(message),
        }
    }
    out
}

fn drop_empty_texts(messages: Vec<Value>) -> Vec<Value> {
    let empty = |block: &Value| block_type(block) == "text" && block.get("text").and_then(Value::as_str) == Some("");
    let holds_empty = |message: &Value| kind(message) == "assistant" && array_content(message).is_some_and(|content| content.iter().any(empty));
    if !messages.iter().any(holds_empty) { return messages; }
    let mut counts: HashMap<String, usize> = HashMap::new();
    for id in messages.iter().filter(|message| kind(message) == "assistant").filter_map(message_id) {
        *counts.entry(id.to_owned()).or_default() += 1;
    }
    let real = |block: &Value| !is_thinking(block) && !empty(block);
    let speaking: HashSet<String> = messages.iter().filter(|message| kind(message) == "assistant")
        .filter(|message| array_content(message).is_some_and(|content| content.iter().any(real)))
        .filter_map(|message| message_id(message).map(str::to_owned)).collect();
    let before = messages.len();
    let out: Vec<Value> = messages.into_iter().filter_map(|message| {
        if !holds_empty(&message) { return Some(message); }
        let content = array_content(&message).cloned().unwrap_or_default();
        let id = message_id(&message);
        if whitespace_only(&content) && id.is_none_or(|id| counts.get(id) == Some(&1)) { return Some(message); }
        let says = content.iter().any(real) || id.is_some_and(|id| speaking.contains(id));
        let kept: Vec<Value> = content.iter().enumerate().filter_map(|(index, block)| {
            if !empty(block) { return Some(block.clone()); }
            let previous = index.checked_sub(1).and_then(|at| content.get(at));
            let next = content.iter().skip(index + 1).find(|block| !empty(block));
            (says && previous.is_some_and(is_thinking) && next.is_some_and(is_thinking))
                .then(|| json!({"type": "text", "text": EMPTY_TEXT_REMOVED, "citations": []}))
        }).collect();
        if kept.is_empty() { return None; }
        let mut message = message;
        without_block_order(&mut message);
        set_content(&mut message, kept);
        Some(message)
    }).collect();
    if out.len() == before { out } else { join_adjacent_users(out) }
}

fn trim_trailing_thinking(mut messages: Vec<Value>) -> Vec<Value> {
    let Some(last) = messages.last_mut().filter(|last| kind(last) == "assistant") else { return messages };
    let content = content_of(last);
    if !content.last().is_some_and(is_thinking) { return messages; }
    let keep = content.iter().rposition(|block| !is_thinking(block)).map_or(0, |index| index + 1);
    let trimmed = if keep == 0 { vec![json!({"type": "text", "text": NO_MESSAGE_CONTENT, "citations": []})] } else { content[..keep].to_vec() };
    let indices = last.get("apiBlockIndices").and_then(Value::as_array).filter(|indices| keep > 0 && indices.len() == content.len()).map(|indices| indices[..keep].to_vec());
    if let Some(map) = last.as_object_mut() { map.shift_remove("apiBlockIndices"); }
    if let Some(indices) = indices { last["apiBlockIndices"] = Value::Array(indices); }
    set_content(last, trimmed);
    messages
}

fn fill_empty_replies(mut messages: Vec<Value>) -> Vec<Value> {
    let end = messages.len().saturating_sub(1);
    for message in messages.iter_mut().take(end) {
        if kind(message) == "assistant" && array_content(message).is_some_and(Vec::is_empty) {
            set_content(message, vec![json!({"type": "text", "text": NO_CONTENT, "citations": []})]);
        }
    }
    messages
}

fn error_results_as_text(mut messages: Vec<Value>) -> Vec<Value> {
    for message in messages.iter_mut().filter(|message| kind(message) == "user") {
        let Some(content) = message.pointer_mut("/message/content").and_then(Value::as_array_mut) else { continue };
        for block in content.iter_mut().filter(|block| block_type(block) == "tool_result" && flag(block, "is_error")) {
            let Some(parts) = block.get("content").and_then(Value::as_array) else { continue };
            if parts.iter().all(|part| block_type(part) == "text") { continue; }
            let texts: Vec<&str> = parts.iter().filter(|part| block_type(part) == "text").map(text_of).collect();
            block["content"] = if texts.is_empty() { json!([]) } else { json!([{"type": "text", "text": texts.join("\n\n")}]) };
        }
    }
    messages
}

fn settle_rows(rows: &[Value]) -> Vec<Value> {
    let mut rows: Vec<Value> = rows.iter().map(|row| {
        let Some(text) = row.pointer("/message/content").and_then(Value::as_str).filter(|_| kind(row) == "assistant") else { return row.clone() };
        let mut row = row.clone();
        set_content(&mut row, vec![json!({"type": "text", "text": if text.is_empty() { NO_CONTENT } else { text }})]);
        row
    }).collect();
    loop {
        let next = drop_whitespace_replies(drop_orphaned_thinking(rows.clone()), false);
        if next.len() == rows.len() { return rows; }
        rows = next;
    }
}

fn attachments_up(rows: Vec<Value>) -> Vec<Value> {
    let placed = |run: Vec<Value>, passed: bool| -> Vec<Value> {
        if !passed || !run.iter().any(|row| row.get("placement").and_then(Value::as_str) == Some("next_to_message")) { return run; }
        let (mut first, rest): (Vec<Value>, Vec<Value>) = run.into_iter().partition(|row| row.get("placement").and_then(Value::as_str) == Some("next_to_message"));
        first.extend(rest);
        first
    };
    let mut out = Vec::with_capacity(rows.len());
    let mut run: Vec<Value> = Vec::new();
    let mut passed = false;
    for row in rows.into_iter().rev() {
        let row_kind = kind(&row).to_owned();
        if row_kind == "attachment" && row.pointer("/attachment/type").and_then(Value::as_str) != Some("message_pdf_reads") {
            run.push(row);
            continue;
        }
        let first_result = row.pointer("/message/content/0/type").and_then(Value::as_str) == Some("tool_result");
        let stop = row_kind == "assistant" || row_kind == "attachment" || (row_kind == "user" && (first_result || row.get("taskDelivery").is_some()));
        let is_virtual = matches!(row_kind.as_str(), "user" | "assistant") && flag(&row, "isVirtual");
        if stop && !run.is_empty() {
            out.extend(placed(std::mem::take(&mut run), passed));
        }
        passed = !stop && (passed || (row_kind == "user" && !is_virtual));
        if !is_virtual { out.push(row); }
    }
    out.extend(placed(run, passed));
    out.reverse();
    out
}

pub fn normalize(rows: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut candidates: HashMap<String, usize> = HashMap::new();
    let mut scanned = 0;
    let mut mode = "default".to_owned();
    for row in attachments_up(settle_rows(rows)) {
        if kind(&row) == "user" {
            if let Some(next) = row.get("permissionMode").and_then(Value::as_str) { mode = next.to_owned(); }
        }
        if skipped(&row) { continue; }
        match kind(&row) {
            "system" => {
                let mut map = Map::new();
                map.insert("type".into(), json!("user"));
                map.insert("message".into(), json!({"role": "user", "content": row.get("content").cloned().unwrap_or_else(|| json!(NO_CONTENT))}));
                for key in ["uuid", "timestamp"] {
                    if let Some(value) = row.get(key) { map.insert(key.into(), value.clone()); }
                }
                let message = Value::Object(map);
                match out.last_mut() {
                    Some(last) if kind(last) == "user" => *last = join_users(last, &message),
                    _ => out.push(message),
                }
            }
            "user" => {
                let message = in_memory(&row);
                match out.last_mut() {
                    Some(last) if kind(last) == "user" => *last = join_users(last, &message),
                    _ => out.push(message),
                }
            }
            "assistant" => {
                for (index, earlier) in out.iter().enumerate().skip(scanned) {
                    if kind(earlier) == "assistant" {
                        if let Some(id) = message_id(earlier) { candidates.insert(id.to_owned(), index); }
                    } else if kind(earlier) == "user" && !carries_result(earlier) {
                        candidates.clear();
                    }
                }
                scanned = out.len();
                let message = in_memory(&row);
                if let Some(index) = message_id(&message).and_then(|id| candidates.get(id)).copied().filter(|index| kind(&out[*index]) == "assistant") {
                    out[index] = join_assistant(&out[index], &message);
                    continue;
                }
                let mut message = message;
                let content = content_of(&message);
                let ordered = calls_last(content.clone());
                if ordered != content {
                    without_block_order(&mut message);
                    set_content(&mut message, ordered);
                }
                if message.get("permissionModeAtRequest").is_none() {
                    message["permissionModeAtRequest"] = json!({"mode": mode, "autoClassifierActive": false, "launchAllowsAtRequest": []});
                }
                out.push(message);
            }
            "attachment" => {
                let attachment = row.pointer("/attachment/type").and_then(Value::as_str).unwrap_or_default();
                let only_system = attachment == "critical_system_reminder" && row.pointer("/attachment/onlyAsSystemMessage").and_then(Value::as_bool) == Some(true);
                if only_system || matches!(attachment, "batching_reminder" | "secondary_reminder" | "output_limit_note") { continue; }
                let Some(entries) = rendered(&row) else { continue };
                let messages: Vec<Value> = entries.into_iter().map(|content| meta_message(content, &row)).collect();
                match out.last_mut() {
                    Some(last) if kind(last) == "user" => {
                        for message in &messages { *last = fold_attachment(last, message); }
                    }
                    _ => out.extend(messages),
                }
            }
            _ => {}
        }
    }
    let out = drop_empty_texts(out);
    let before = out.len();
    let out = {
        let mut dropped = drop_orphaned_thinking(out);
        if dropped.len() != before { dropped = join_adjacent_users(dropped); }
        dropped
    };
    let out = drop_whitespace_replies(trim_trailing_thinking(out), true);
    error_results_as_text(fill_empty_replies(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attachment(text: &str) -> Value {
        json!({"type": "attachment", "uuid": "a", "attachment": {"type": "date"}, "rendered": [{"content": text}], "renderedRole": "system"})
    }

    fn assistant(uuid: &str, id: &str, content: Value) -> Value {
        json!({"type": "assistant", "uuid": uuid, "message": {"id": id, "role": "assistant", "content": content}})
    }

    #[test]
    fn reminders_move_in_front_of_the_human_prompt() {
        let rows = vec![
            json!({"type": "user", "uuid": "u", "sessionId": "s", "promptId": "p", "message": {"role": "user", "content": "hi"}}),
            attachment("<system-reminder>\none\n</system-reminder>"),
            attachment("<system-reminder>\ntwo\n</system-reminder>"),
            json!({"type": "attachment", "uuid": "b", "attachment": {"type": "prompt_snapshot"}}),
        ];
        let out = normalize(&rows);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], json!({"type": "user", "uuid": "u", "isMeta": true, "message": {"role": "user", "content": [
            {"type": "text", "text": "<system-reminder>\none\n</system-reminder>"},
            {"type": "text", "text": "<system-reminder>\ntwo\n</system-reminder>\n"},
            {"type": "text", "text": "hi"},
        ]}}));
    }

    #[test]
    fn reminders_after_a_tool_result_join_its_text() {
        let rows = vec![
            assistant("a1", "m1", json!([{"type": "tool_use", "id": "t", "name": "Read", "input": {}}])),
            json!({"type": "user", "uuid": "u2", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "1\tx\n2\t"}]}}),
            attachment("<system-reminder>\ntokens\n</system-reminder>"),
        ];
        let out = normalize(&rows);
        assert_eq!(out[1]["message"]["content"][0]["content"], json!("1\tx\n2\n\n<system-reminder>\ntokens\n</system-reminder>"));
        assert_eq!(out[0]["permissionModeAtRequest"]["mode"], json!("default"));
    }

    #[test]
    fn blocks_of_one_api_message_become_one_assistant_message() {
        let rows = vec![
            assistant("a1", "m", json!([{"type": "text", "text": "x"}])),
            assistant("a2", "m", json!([{"type": "tool_use", "id": "t", "name": "Read", "input": {}}])),
        ];
        let out = normalize(&rows);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["message"]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_prompt_after_an_interrupted_call_joins_its_result() {
        let rows = vec![
            json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "go"}}),
            assistant("a1", "m1", json!([{"type": "tool_use", "id": "t", "name": "Bash", "input": {}}])),
            json!({"type": "user", "uuid": "u2", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "interrupted", "is_error": true}]}}),
            json!({"type": "user", "uuid": "u3", "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user for tool use]"}]}}),
            json!({"type": "user", "uuid": "u4", "message": {"role": "user", "content": "try again"}}),
        ];
        let out = normalize(&rows);
        assert_eq!(out.len(), 3);
        assert_eq!(out[2]["uuid"], json!("u2"));
        assert_eq!(out[2]["message"]["content"], json!([
            {"type": "tool_result", "tool_use_id": "t", "content": "interrupted", "is_error": true},
            {"type": "text", "text": "[Request interrupted by user for tool use]\n"},
            {"type": "text", "text": "try again"},
        ]));
    }

    #[test]
    fn parallel_calls_split_by_results_join_with_calls_last() {
        let rows = vec![
            json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "read both"}}),
            assistant("a1", "m", json!([{"type": "tool_use", "id": "t1", "name": "Read", "input": {}}])),
            json!({"type": "user", "uuid": "r1", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "one"}]}}),
            assistant("a2", "m", json!([{"type": "text", "text": "and"}])),
            assistant("a3", "m", json!([{"type": "tool_use", "id": "t2", "name": "Read", "input": {}}])),
        ];
        let out = normalize(&rows);
        assert_eq!(out.len(), 3);
        let kinds: Vec<&str> = out[1]["message"]["content"].as_array().unwrap().iter().map(block_type).collect();
        assert_eq!(kinds, ["text", "tool_use", "tool_use"]);
    }

    #[test]
    fn thinking_is_trimmed_the_way_the_request_is() {
        let thinking = json!({"type": "thinking", "thinking": "hmm", "signature": "s"});
        let rows = vec![
            json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "one"}}),
            assistant("a1", "orphan", json!([thinking])),
            json!({"type": "user", "uuid": "u2", "message": {"role": "user", "content": "two"}}),
            assistant("a2", "m2", json!([thinking, {"type": "text", "text": ""}, thinking, {"type": "text", "text": "ok"}])),
            json!({"type": "user", "uuid": "u3", "message": {"role": "user", "content": "three"}}),
            assistant("a3", "m3", json!([{"type": "text", "text": "partial"}, thinking])),
        ];
        let out = normalize(&rows);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0]["message"]["content"], json!([{"type": "text", "text": "one\n"}, {"type": "text", "text": "two"}]));
        assert_eq!(out[1]["message"]["content"][1], json!({"type": "text", "text": "[Empty text removed]", "citations": []}));
        assert_eq!(out[3]["message"]["content"], json!([{"type": "text", "text": "partial"}]));
    }

    #[test]
    fn synthetic_api_errors_and_local_commands_take_their_request_shape() {
        let rows = vec![
            json!({"type": "system", "subtype": "local_command", "uuid": "c", "content": "<local-command-stdout>ok</local-command-stdout>"}),
            json!({"type": "user", "uuid": "u", "message": {"role": "user", "content": "hi"}}),
            json!({"type": "assistant", "uuid": "e", "isApiErrorMessage": true, "message": {"id": "x", "model": "<synthetic>", "role": "assistant", "content": [{"type": "text", "text": "API Error"}]}}),
        ];
        let out = normalize(&rows);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["uuid"], json!("c"));
        assert_eq!(out[0]["message"]["content"], json!([
            {"type": "text", "text": "<local-command-stdout>ok</local-command-stdout>\n"},
            {"type": "text", "text": "hi"},
        ]));
    }
}
