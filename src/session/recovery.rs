use super::{Message, Value, RESUME_UNKNOWN_TOOL_OUTCOME};
use crate::api::ContentBlock;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct Calls<'a> {
    sources: HashMap<&'a str, Option<&'a str>>,
    results: HashSet<&'a str>,
}

impl<'a> Calls<'a> {
    pub(super) fn read(records: &'a [Value]) -> Self {
        let mut calls = Self::default();
        for row in records {
            if row.get("isSidechain").and_then(Value::as_bool) == Some(true)
                || row.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let role = row.get("type").and_then(Value::as_str);
            let uuid = row.get("uuid").and_then(Value::as_str);
            for block in blocks(row) {
                match (role, block.get("type").and_then(Value::as_str)) {
                    (Some("assistant"), Some("tool_use")) => {
                        if let Some(id) = block.get("id").and_then(Value::as_str) {
                            calls.sources.entry(id).and_modify(|seen| {
                                if *seen != uuid { *seen = None; }
                            }).or_insert(uuid);
                        }
                    }
                    (Some("user"), Some("tool_result")) => {
                        if let Some(id) = block.get("tool_use_id").and_then(Value::as_str) {
                            calls.results.insert(id);
                        }
                    }
                    _ => {}
                }
            }
        }
        calls
    }

    pub(super) fn source(&self, id: &str) -> Option<String> {
        self.sources.get(id).copied().flatten().map(str::to_owned)
    }

    pub(super) fn pending(&self, messages: &[Message]) -> Option<Vec<String>> {
        if self.sources.is_empty() { return None; }
        let mut active = HashMap::new();
        let mut ordered = Vec::new();
        for message in messages {
            for block in &message.content {
                match (message.role.as_str(), block) {
                    ("assistant", ContentBlock::ToolUse { id, .. }) if self.sources.contains_key(id.as_str()) => {
                        active.entry(id.as_str()).or_insert_with(|| {
                            ordered.push(Some(id.as_str()));
                            ordered.len() - 1
                        });
                    }
                    ("user", ContentBlock::ToolResult { tool_use_id, .. }) if self.results.contains(tool_use_id.as_str()) => {
                        if let Some(slot) = active.remove(tool_use_id.as_str()) { ordered[slot] = None; }
                    }
                    _ => {}
                }
            }
        }
        (!active.is_empty()).then(|| ordered.into_iter().flatten().map(str::to_owned).collect())
    }
}

#[derive(Clone, Copy)]
pub(super) struct ResultTail {
    pub after: usize,
    pub next: usize,
    pub synthetic: bool,
    pub answered: bool,
}

#[derive(Default)]
pub(super) struct Rounds<'a> {
    pub calls: HashMap<&'a str, usize>,
    pub results: HashMap<&'a str, ResultTail>,
}

impl<'a> Rounds<'a> {
    pub(super) fn read(messages: &'a [Message]) -> Self {
        let mut rounds = Self::default();
        let mut tail = ResultTail { after: messages.len(), next: messages.len(), synthetic: false, answered: false };
        let mut round = 0;
        for (i, message) in messages.iter().enumerate().rev() {
            match message.role.as_str() {
                "assistant" => {
                    for block in &message.content {
                        if let ContentBlock::ToolUse { id, .. } = block { rounds.calls.insert(id, round); }
                    }
                    let synthetic = matches!(message.content.as_slice(), [ContentBlock::Text { text, .. }] if text == "No response requested.");
                    tail = ResultTail { after: i, next: i, synthetic, answered: !synthetic };
                }
                "user" => {
                    round += 1;
                    let mut only_results = true;
                    for block in &message.content {
                        if let ContentBlock::ToolResult { tool_use_id, .. } = block {
                            rounds.results.entry(tool_use_id).or_insert(tail);
                        } else {
                            only_results = false;
                        }
                    }
                    if !only_results {
                        tail = ResultTail { after: i, next: i, synthetic: false, answered: false };
                    }
                }
                _ => {
                    // Metadata stops a contiguous run of results but isn't the next turn.
                    tail.after = i;
                    if tail.next > i + 1 && messages[i + 1].role == "user" {
                        tail.next = i + 1;
                        tail.synthetic = false;
                        tail.answered = false;
                    }
                }
            }
        }
        rounds
    }
}

fn blocks(row: &Value) -> &[Value] {
    row.get("message").and_then(|m| m.get("content")).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

type Link<'a> = (&'a str, &'a str);

#[derive(Clone, Copy)]
enum Edge<'a> {
    Next(&'a str, Option<Link<'a>>),
    Closed,
    Stop,
}

#[derive(Clone, Copy)]
enum Visit<'a> {
    Visiting(usize),
    Done(Option<(&'a str, Option<Link<'a>>)>),
}

// A suffix without a recovery inherits the caller's tool, even across metadata rows.
fn resolve<'a>(start: &'a str, edges: &HashMap<&'a str, Edge<'a>>, visits: &mut HashMap<&'a str, Visit<'a>>,
    path: &mut Vec<(&'a str, Option<Link<'a>>)>) -> Option<(&'a str, Option<Link<'a>>)> {
    let mut at = start;
    let mut end = loop {
        match visits.get(at).copied() {
            Some(Visit::Done(end)) => break end,
            Some(Visit::Visiting(first)) => {
                // A cyclic walk stops at its own entry point, not a shared representative.
                let cycle = &path[first..];
                let mut last = cycle.iter().rev().find_map(|(_, call)| *call);
                let end = Some((at, last));
                for &(node, call) in cycle {
                    visits.insert(node, Visit::Done(Some((node, last))));
                    last = call.or(last);
                }
                path.truncate(first);
                break end;
            }
            None => {}
        }
        match edges.get(at).copied().unwrap_or(Edge::Stop) {
            Edge::Closed => break None,
            Edge::Stop => break Some((at, None)),
            Edge::Next(next, call) => {
                visits.insert(at, Visit::Visiting(path.len()));
                path.push((at, call));
                at = next;
            }
        }
    };
    while let Some((node, call)) = path.pop() {
        end = end.map(|(tail, last)| (tail, last.or(call)));
        visits.insert(node, Visit::Done(end));
    }
    end
}

pub(super) fn unclosed(records: &[Value], blobs: Option<&mut Vec<String>>) -> Vec<(String, String, String)> {
    if !records.iter().any(|row| row.get("toolDenialKind").and_then(Value::as_str) == Some("interrupted")) {
        return Vec::new();
    }
    // A persisted recovery can link to any assistant. Pending calls have stricter source rules.
    let mut sources = HashSet::new();
    for row in records.iter().filter(|r| r.get("type").and_then(Value::as_str) == Some("assistant")) {
        let Some(uuid) = row.get("uuid").and_then(Value::as_str) else { continue };
        for block in blocks(row) {
            if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                if let Some(id) = block.get("id").and_then(Value::as_str) { sources.insert((uuid, id)); }
            }
        }
    }
    let mut edges = HashMap::new();
    let mut starts = Vec::new();
    let mut recovered = indexmap::IndexSet::new();
    for row in records {
        if row.get("isSidechain").and_then(Value::as_bool) == Some(true) { continue; }
        let uuid = row.get("uuid").and_then(Value::as_str);
        let role = row.get("type").and_then(Value::as_str);
        let mut link = None;
        if role == Some("user") && row.get("toolDenialKind").and_then(Value::as_str) == Some("interrupted") {
            if let Some(source) = row.get("sourceToolAssistantUUID").and_then(Value::as_str) {
                let mut first = true;
                for block in blocks(row) {
                    let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else { continue };
                    if block.get("type").and_then(Value::as_str) != Some("tool_result")
                        || block.get("is_error").and_then(Value::as_bool) != Some(true)
                        || block.get("content").and_then(Value::as_str) != Some(RESUME_UNKNOWN_TOOL_OUTCOME) { continue; }
                    if sources.contains(&(source, id)) {
                        if blobs.is_some() { recovered.insert(id); }
                        if first { link = Some((id, source)); }
                    }
                    first = false;
                }
            }
        }
        if let (Some(uuid), Some(call)) = (uuid, link) { starts.push((uuid, call)); }
        let Some(parent) = row.get("parentUuid").and_then(Value::as_str) else { continue };
        let edge = if role == Some("assistant") {
            if row.pointer("/message/model").and_then(Value::as_str) == Some("<synthetic>")
                && row.pointer("/message/content/0/text").and_then(Value::as_str) == Some("No response requested.") {
                Edge::Closed
            } else { Edge::Stop }
        } else if let Some(uuid) = uuid { Edge::Next(uuid, link) } else { Edge::Stop };
        edges.entry(parent).and_modify(|edge| *edge = Edge::Stop).or_insert(edge);
    }
    if let Some(ids) = blobs {
        if !ids.is_empty() && !recovered.is_empty() {
            let known: HashSet<_> = ids.iter().map(String::as_str).collect();
            recovered.retain(|id| !known.contains(id));
        }
        ids.extend(recovered.into_iter().map(str::to_owned));
    }
    let mut visits = HashMap::new();
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    starts.into_iter().filter_map(|(start, call)| {
        let (tail, last) = resolve(start, &edges, &mut visits, &mut path)?;
        let (id, source) = last.unwrap_or(call);
        seen.insert(tail).then(|| (id.to_owned(), tail.to_owned(), source.to_owned()))
    }).collect()
}
