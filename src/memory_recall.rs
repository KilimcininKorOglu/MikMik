use crate::agent::RunOptions;
use crate::memory_extract::{self, Listed};
use crate::tools::Runtime;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

const FEATURE: &str = "tengu_moth_copse";
const STORES_ENV: &str = "CLAUDE_MEMORY_STORES";
const SELECTOR_PROMPT: &str = include_str!("../assets/prompt/memory_selector.txt");
const ANSWER_TOKENS: u32 = 512;
const THINKING_HEADROOM: u32 = 2048;
const SESSION_BYTES: usize = 61_440;
const MAX_PICKED: usize = 5;
const NOTE_LINES: usize = 200;
const NOTE_BYTES: usize = 4096;
const FRESH_DAYS: u64 = 1;

#[derive(Clone)]
struct Candidate {
    name: String,
    path: PathBuf,
    mtime_ms: f64,
}

struct Selector {
    notes: Vec<Candidate>,
    messages: Vec<Value>,
}

#[derive(Default)]
struct Shown {
    paths: HashSet<PathBuf>,
    bytes: usize,
}

static SELECTOR: Mutex<Option<(String, Selector)>> = Mutex::new(None);
static SHOWN: Mutex<Option<Shown>> = Mutex::new(None);

fn selector() -> MutexGuard<'static, Option<(String, Selector)>> {
    SELECTOR.lock().unwrap_or_else(|error| error.into_inner())
}

fn shown() -> MutexGuard<'static, Option<Shown>> {
    SHOWN.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn reset() {
    *selector() = None;
    *shown() = None;
    *RECALLED.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

static RECALLED: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

pub(crate) fn note_recalled(messages: &[crate::api::Message], count: usize) {
    if count == 0 {
        return;
    }
    let Some(id) = last_tool_use(messages) else { return };
    let mut guard = RECALLED.lock().unwrap_or_else(|error| error.into_inner());
    *guard.get_or_insert_with(HashMap::new).entry(id).or_default() += count;
}

pub fn recalled_after(tool_id: &str) -> usize {
    RECALLED.lock().unwrap_or_else(|error| error.into_inner()).as_ref().and_then(|held| held.get(tool_id).copied()).unwrap_or(0)
}

fn last_tool_use(messages: &[crate::api::Message]) -> Option<String> {
    messages.iter().rev().find(|message| message.role == "assistant")?.content.iter().rev().find_map(|block| match block {
        crate::api::ContentBlock::ToolUse { id, .. } => Some(id.clone()),
        _ => None,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Picked {
    pub path: PathBuf,
    pub content: String,
    pub mtime_ms: f64,
    pub header: String,
    pub limit: Option<usize>,
}

pub(crate) fn attachment(picked: &[Picked]) -> Value {
    let memories: Vec<Value> = picked
        .iter()
        .map(|note| {
            let mut entry = json!({
                "path": note.path.to_string_lossy(),
                "content": note.content,
                "mtimeMs": note.mtime_ms,
                "header": note.header,
            });
            if let Some(limit) = note.limit {
                entry["limit"] = json!(limit);
            }
            entry
        })
        .collect();
    json!({ "type": "relevant_memories", "memories": memories })
}

pub(crate) fn blocks(picked: &[Picked]) -> Vec<String> {
    memory_blocks(picked, false, cite_memories())
}

fn cite_memories() -> bool {
    crate::config::growthbook_feature("tengu_salt_marsh") == Some(Value::Bool(true))
}

fn memory_blocks(picked: &[Picked], index_batch: bool, cite: bool) -> Vec<String> {
    picked
        .iter()
        .enumerate()
        .map(|(index, note)| {
            let body = crate::memory_text::sanitize(&format!("{}\n\n{}", note.header, note.content));
            if index_batch || index != 0 {
                return body;
            }
            let rule = if cite {
                r#" When you use or cite content from one of these memories in your reply, wrap the entire sentence in <cc-memory filenames="{comma separated memory file names}">{sentence}</cc-memory> tags (never inside tool inputs)."#
            } else {
                ""
            };
            format!("Retrieved for possible relevance — use only if it actually applies to what the user asked.{rule}\n\n{body}")
        })
        .collect()
}

pub(crate) fn blocks_of(attachment: &Value) -> Vec<String> {
    let picked: Vec<Picked> = attachment
        .get("memories")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|entry| Picked {
            path: PathBuf::from(entry.get("path").and_then(Value::as_str).unwrap_or_default()),
            content: entry.get("content").and_then(Value::as_str).unwrap_or_default().to_string(),
            mtime_ms: entry.get("mtimeMs").and_then(Value::as_f64).unwrap_or_default(),
            header: entry.get("header").and_then(Value::as_str).unwrap_or_default().to_string(),
            limit: entry.get("limit").and_then(Value::as_u64).map(|limit| limit as usize),
        })
        .collect();
    memory_blocks(&picked, attachment["fromTools"] == "index", cite_memories())
}

fn header(path: &Path, mtime_ms: f64, now_ms: f64) -> String {
    let days = ((now_ms - mtime_ms) / 86_400_000.0).floor().max(0.0) as u64;
    let shown = crate::memory_text::sanitize(&path.to_string_lossy().replace(['\t', '\n', '\r', '\u{2028}', '\u{2029}'], ""));
    if days <= FRESH_DAYS {
        return format!("Memory: {shown}:");
    }
    format!(
        "This memory is {days} days old. Memories are point-in-time observations, not live state \u{2014} claims about code behavior or file:line citations may be outdated. Verify against current code before asserting as fact.\n\nMemory: {shown}:"
    )
}

fn millis(time: std::time::SystemTime) -> f64 {
    let since = time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    since.as_secs() as f64 * 1000.0 + f64::from(since.subsec_nanos()) / 1e6
}

fn now_ms() -> f64 {
    millis(std::time::SystemTime::now())
}

struct Read {
    text: String,
    lines: usize,
    cut_by_bytes: bool,
    cut: bool,
}

fn read_note(path: &Path) -> Option<Read> {
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let mut lines: Vec<&str> = text.split('\n').collect();
    let total = lines.len();
    let mut cut = false;
    let mut cut_by_bytes = false;
    if total > NOTE_LINES {
        lines.truncate(NOTE_LINES);
        cut = true;
    }
    let mut kept = lines.join("\n");
    if kept.len() > NOTE_BYTES {
        let mut end = NOTE_BYTES;
        while !kept.is_char_boundary(end) {
            end -= 1;
        }
        kept.truncate(end);
        cut = true;
        cut_by_bytes = true;
    }
    let lines = kept.split('\n').count();
    Some(Read { text: kept, lines, cut_by_bytes, cut })
}

fn pick(candidate: &Candidate) -> Option<Picked> {
    let read = read_note(&candidate.path)?;
    let clean = crate::memory_text::sanitize(&read.text);
    let content = if read.cut {
        format!(
            "{clean}\n\n> This memory file was truncated ({}). Use the Read tool to view the complete file at: {}",
            if read.cut_by_bytes { format!("{NOTE_BYTES} byte limit") } else { format!("first {NOTE_LINES} lines") },
            crate::memory_text::sanitize(&candidate.path.to_string_lossy().replace(['\t', '\n', '\r', '\u{2028}', '\u{2029}'], "")),
        )
    } else {
        clean.clone()
    };
    let limit = (read.cut || clean != read.text).then_some(read.lines);
    Some(Picked {
        path: candidate.path.clone(),
        header: header(&candidate.path, candidate.mtime_ms, now_ms()),
        content,
        mtime_ms: candidate.mtime_ms,
        limit,
    })
}

fn selection(reply: &str, known: &dyn Fn(&str) -> bool) -> Option<Vec<String>> {
    let text = reply.trim();
    let text = text.strip_prefix("```").map_or(text, |rest| rest.trim_start_matches(|c: char| c.is_ascii_alphabetic()).trim_start());
    let text = text.strip_suffix("```").unwrap_or(text).trim();
    let parsed: Value = serde_json::from_str(text).ok()?;
    let names = parsed.get("selected_memories")?.as_array()?;
    Some(
        names
            .iter()
            .filter_map(Value::as_str)
            .map(|name| if known(name) { name.to_string() } else { strip_type(name).to_string() })
            .filter(|name| known(name))
            .collect(),
    )
}

fn strip_type(name: &str) -> &str {
    for kind in ["user", "feedback", "project", "reference", "account"] {
        if let Some(rest) = name.strip_prefix('[').and_then(|rest| rest.strip_prefix(kind)).and_then(|rest| rest.strip_prefix(']')) {
            let trimmed = rest.trim_start();
            if trimmed.len() < rest.len() {
                return trimmed;
            }
        }
    }
    name
}

fn selector_model() -> String {
    crate::agent::family_default("sonnet").unwrap_or_else(|| crate::agent::resolve_model_alias("sonnet"))
}

fn selector_betas(rt: &Runtime, model: &str) -> Vec<String> {
    let mut betas = Vec::new();
    if !crate::model::is_haiku_family(model) {
        betas.push("claude-code-20250219");
    }
    betas.extend(["interleaved-thinking-2025-05-14", "redact-thinking-2026-02-12", "context-management-2025-06-27"]);
    if rt.api.is_bearer() {
        betas.push("prompt-caching-scope-2026-01-05");
    }
    betas.push("structured-outputs-2025-12-15");
    betas.into_iter().map(str::to_string).collect()
}

fn selector_body(rt: &Runtime, scope: &crate::api::RequestScope, model: &str, device_id: &str, messages: Vec<Value>) -> Value {
    let user_id = json!({
        "device_id": device_id,
        "account_uuid": rt.api.account_uuid(),
        "session_id": scope.session_id(),
    }).to_string();
    selector_payload(rt.api.entrypoint(), model, user_id, messages)
}

fn selector_payload(entrypoint: &str, model: &str, user_id: String, messages: Vec<Value>) -> Value {
    let first = messages
        .first()
        .and_then(|message| message.pointer("/content/0/text"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let header = crate::prompt::billing_header(&crate::prompt::billing_fingerprint(first), entrypoint);
    let rejects = crate::model::rejects_disabled_thinking(model);
    let mut body = json!({
        "model": model,
        "max_tokens": ANSWER_TOKENS + if rejects { THINKING_HEADROOM } else { 0 },
        "system": [
            {"type": "text", "text": header},
            {"type": "text", "text": SELECTOR_PROMPT, "cache_control": {"type": "ephemeral"}},
        ],
        "messages": messages,
        "output_config": {"format": {"type": "json_schema", "schema": {
            "type": "object",
            "properties": {"selected_memories": {"type": "array", "items": {"type": "string"}}},
            "required": ["selected_memories"],
            "additionalProperties": false,
        }}},
        "metadata": {"user_id": user_id},
    });
    if !rejects {
        body["thinking"] = json!({"type": "disabled"});
    }
    body
}

pub(crate) fn replaces_index() -> bool {
    matches!(crate::config::growthbook_feature(FEATURE), Some(Value::Bool(true)))
        || crate::runtime_env::var(STORES_ENV).is_ok_and(|value| !value.trim().is_empty())
}

pub(crate) fn without_index_step(section: &str) -> String {
    const POINTER: &str = "After writing the file, add a one-line pointer in `MEMORY.md`";
    const LINKING: &str = "it marks something worth writing later, not an error.";
    const LIMIT: &str = " Keep each memory file under 4KB including frontmatter (recall shows only the first 4KB) and the description to one specific line; when a file outgrows that, split or summarize it rather than continuing it in a second file.";
    let mut text = section.to_string();
    if let Some(start) = text.find(POINTER) {
        let end = text[start..].find("\n\n").map_or(text.len(), |at| start + at + 2);
        text.replace_range(start..end, "");
    }
    if let Some(at) = text.find(LINKING) {
        let end = at + LINKING.len();
        if !text[end..].starts_with(LIMIT) {
            text.insert_str(end, LIMIT);
        }
    }
    text
}

pub(crate) fn enabled(rt: &Runtime, opts: &RunOptions) -> bool {
    rt.depth == 0
        && opts.task.is_none()
        && !rt.bare
        && opts.interactive
        && crate::config::auto_memory_enabled()
        && replaces_index()
}

pub(crate) struct Prefetch {
    ready: Option<tokio::sync::oneshot::Receiver<Vec<Picked>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Prefetch {
    pub(crate) fn take(&mut self, rt: &Runtime) -> Option<Vec<Picked>> {
        let receiver = self.ready.as_mut()?;
        let picked = match receiver.try_recv() {
            Ok(picked) => picked,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return None,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                self.ready = None;
                return None;
            }
        };
        self.ready = None;
        let fresh: Vec<Picked> = picked.into_iter().filter(|note| !rt.was_read(&note.path)).collect();
        let mut guard = shown();
        let state = guard.get_or_insert_with(Shown::default);
        for note in &fresh {
            state.paths.insert(note.path.clone());
            state.bytes += note.content.len();
            rt.mark_read(&note.path);
            rt.record_read_state(
                &note.path,
                crate::tools::ReadState {
                    timestamp_ms: note.mtime_ms as i64,
                    offset: None,
                    limit: note.limit.map(|limit| limit as i64),
                    is_partial_view: false,
                    content_not_in_model_context: false,
                },
            );
        }
        (!fresh.is_empty()).then_some(fresh)
    }
}

fn query_for_prompt(prompt: Option<&str>, messages: &[crate::api::Message]) -> Option<String> {
    let explicit = prompt.map(str::trim).filter(|text| !text.is_empty());
    let typed = || {
        messages.iter().rev().filter(|message| message.role == "user").find_map(|message| {
            message.content.iter().find_map(|block| match block {
                crate::api::ContentBlock::Text { text, .. } if !text.trim().is_empty() && !text.trim_start().starts_with("<system-reminder>") => Some(text.trim()),
                _ => None,
            })
        })
    };
    let query = explicit.or_else(typed)?;
    query.contains(char::is_whitespace).then(|| query.to_string())
}

pub(crate) fn start(rt: &Arc<Runtime>, opts: &RunOptions, messages: &[crate::api::Message]) -> Option<Prefetch> {
    if !enabled(rt, opts) {
        return None;
    }
    let query = query_for_prompt(opts.prompt.as_deref(), messages)?;
    let (skip, bytes) = {
        let guard = shown();
        guard.as_ref().map(|state| (state.paths.clone(), state.bytes)).unwrap_or_default()
    };
    if bytes >= SESSION_BYTES {
        return None;
    }
    let cwd = rt.cwd.lock().map(|cwd| cwd.clone()).unwrap_or_default();
    let dir = crate::config::auto_memory_path(&cwd, rt.bare)?.to_string_lossy().into_owned();
    let device_id = crate::config::seed_feature_cache();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let rt = rt.clone();
    let task = tokio::spawn(async move {
        let picked = choose(&rt, &dir, &query, &skip, &device_id).await;
        let _ = sender.send(picked);
    });
    Some(Prefetch { ready: Some(receiver), task })
}

fn still_listed(dir: &str, notes: &[Candidate]) -> bool {
    notes.iter().all(|note| Path::new(dir).join(&note.name).is_file())
}

fn candidate(listed: &Listed) -> Candidate {
    Candidate { name: listed.name.clone(), path: listed.path.clone(), mtime_ms: millis(listed.mtime) }
}

async fn choose(rt: &Arc<Runtime>, dir: &str, query: &str, skip: &HashSet<PathBuf>, device_id: &str) -> Vec<Picked> {
    let (notes, history) = {
        let mut guard = selector();
        if guard.as_ref().is_some_and(|(held, state)| held == dir && !state.notes.is_empty() && !still_listed(dir, &state.notes)) {
            *guard = None;
        }
        if guard.as_ref().is_none_or(|(held, _)| held != dir) {
            let listed = memory_extract::scan(dir);
            if listed.is_empty() {
                return Vec::new();
            }
            let message = listing_message(&memory_extract::listing(&listed));
            *guard = Some((dir.to_string(), Selector { notes: listed.iter().map(candidate).collect(), messages: vec![message] }));
        }
        let (_, state) = guard.as_ref().expect("selector state was just set");
        (state.notes.clone(), state.messages.clone())
    };
    if !notes.iter().any(|note| !skip.contains(&note.path)) {
        return Vec::new();
    }
    let ask = format!("Select memories relevant to:\n{query}");
    let mut messages = history;
    messages.push(ask_message(&ask));
    let Ok(scope) = rt.api.request_scope() else { return Vec::new() };
    let model = selector_model();
    let mut body = selector_body(rt, &scope, &model, device_id, messages);
    let mut betas = selector_betas(rt, &model);
    betas.extend(crate::api::side_query_cache_ttl(SELECTOR_SOURCE, rt.api.cache_1h_eligible(), &mut body).map(str::to_string));
    let Ok(reply) = rt.api.side_message(&body, &betas, Some(&scope)).await else { return Vec::new() };
    rt.add_aux_usage(&reply.usage, if reply.model.is_empty() { &model } else { &reply.model });
    if reply.stop_reason.as_deref() == Some("max_tokens") {
        return Vec::new();
    }
    let known = |name: &str| notes.iter().any(|note| note.name == name);
    let Some(chosen) = selection(&reply.text, &known) else { return Vec::new() };
    if let Some((held, state)) = selector().as_mut() {
        if held == dir {
            state.messages.push(json!({"role": "user", "content": [{"type": "text", "text": ask}]}));
            state.messages.push(json!({"role": "assistant", "content": [{"type": "text", "text": reply.text}]}));
        }
    }
    chosen
        .iter()
        .filter_map(|name| notes.iter().find(|note| &note.name == name))
        .filter(|note| !skip.contains(&note.path) && !rt.was_read(&note.path) && !denied(rt, &note.path))
        .take(MAX_PICKED)
        .filter_map(pick)
        .collect()
}

const SELECTOR_SOURCE: &str = "memdir_relevance";

fn listing_message(listing: &str) -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": format!("Available memories:\n{listing}"), "cache_control": {"type": "ephemeral"}}]})
}

fn ask_message(ask: &str) -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": ask, "cache_control": {"type": "ephemeral"}}]})
}

fn denied(rt: &Runtime, path: &Path) -> bool {
    crate::turn_reminders::read_denied(rt, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_hour_cache_lane_stamps_the_selector_prompt_listing_and_question() {
        let messages = vec![listing_message("- note.md"), ask_message("Select memories relevant to:\nstyle")];
        let mut body = selector_payload("cli", "claude-sonnet-5", "{}".into(), messages);
        let beta = crate::api::hour_cache_lane(true, true, &mut body);
        assert_eq!(beta, Some("extended-cache-ttl-2025-04-11"));
        let system = body["system"].as_array().unwrap().iter();
        let blocks = body["messages"].as_array().unwrap().iter().flat_map(|message| message["content"].as_array().unwrap());
        let controls: Vec<&Value> = system.chain(blocks).filter_map(|block| block.get("cache_control")).collect();
        assert_eq!(controls.len(), 3, "{body}");
        assert!(controls.iter().all(|control| **control == json!({"type": "ephemeral", "ttl": "1h"})), "{controls:?}");
    }

    #[test]
    fn empty_tui_prompt_uses_the_latest_typed_message() {
        let messages = vec![
            crate::api::Message::user_blocks(vec![crate::api::ContentBlock::text("earlier question")]),
            crate::api::Message::user_blocks(vec![crate::api::ContentBlock::text("what style do you prefer")]),
        ];
        assert_eq!(query_for_prompt(Some(""), &messages).as_deref(), Some("what style do you prefer"));
        assert_eq!(query_for_prompt(Some("oneword"), &messages), None);
        assert_eq!(query_for_prompt(Some("explicit prompt"), &messages).as_deref(), Some("explicit prompt"));
        let short = vec![crate::api::Message::user_blocks(vec![crate::api::ContentBlock::text("tabs")])];
        assert_eq!(query_for_prompt(Some(""), &short), None);
    }

    #[test]
    fn recalled_notes_count_toward_the_rounds_last_call() {
        use crate::api::{ContentBlock, Message};
        let call = |id: &str| ContentBlock::ToolUse { id: id.into(), name: "Read".into(), input: json!({}) };
        let messages = vec![
            Message::user_blocks(vec![ContentBlock::text("what style do you prefer")]),
            Message::assistant_blocks(vec![ContentBlock::text("reading"), call("toolu_recall_a"), call("toolu_recall_b")]),
            Message::user_blocks(vec![ContentBlock::tool_result("toolu_recall_b", "1\tread me", false)]),
        ];
        note_recalled(&messages, 0);
        assert_eq!(recalled_after("toolu_recall_b"), 0);
        note_recalled(&messages, 2);
        note_recalled(&messages, 1);
        assert_eq!((recalled_after("toolu_recall_a"), recalled_after("toolu_recall_b")), (0, 3));
    }

    #[test]
    fn selection_keeps_known_names_and_drops_the_listed_type() {
        let known = |name: &str| matches!(name, "a.md" | "sub/b.md");
        let reply = "```json\n{\"selected_memories\": [\"a.md\", \"[feedback] sub/b.md\", \"[user]  nope.md\", \"c.md\", 7]}\n```";
        assert_eq!(selection(reply, &known), Some(vec!["a.md".to_string(), "sub/b.md".to_string()]));
        assert_eq!(selection("not json", &known), None);
        assert_eq!(selection("{\"other\": []}", &known), None);
        assert_eq!(selection("{\"selected_memories\": []}", &known), Some(Vec::new()));
    }

    #[test]
    fn the_saving_guidance_drops_the_pointer_step_and_gains_the_size_limit() {
        let section = "In the body, link to related memories with `[[name]]`. Link liberally; it marks something worth writing later, not an error.\n\nAfter writing the file, add a one-line pointer in `MEMORY.md` (`- [Title](file.md)`). More.\n\nBefore saving, check.";
        let out = without_index_step(section);
        assert_eq!(
            out,
            format!("In the body, link to related memories with `[[name]]`. Link liberally; it marks something worth writing later, not an error. Keep each memory file under 4KB including frontmatter (recall shows only the first 4KB) and the description to one specific line; when a file outgrows that, split or summarize it rather than continuing it in a second file.\n\nBefore saving, check.")
        );
        assert_eq!(without_index_step(&out), out);
    }

    #[test]
    fn the_type_prefix_needs_a_space_after_it() {
        assert_eq!(strip_type("[project] x.md"), "x.md");
        assert_eq!(strip_type("[project]x.md"), "[project]x.md");
        assert_eq!(strip_type("[other] x.md"), "[other] x.md");
    }

    #[test]
    fn a_note_a_day_old_has_no_warning_and_an_older_one_names_its_age() {
        let path = Path::new("/m/a.md");
        let day = 86_400_000.0;
        assert_eq!(header(path, 10.0 * day, 11.9 * day), "Memory: /m/a.md:");
        let old = header(path, 10.0 * day, 13.0 * day);
        assert!(old.starts_with("This memory is 3 days old. Memories are point-in-time observations"));
        assert!(old.ends_with("\n\nMemory: /m/a.md:"));
    }

    #[test]
    fn the_first_block_carries_the_standing_line_only() {
        let note = |name: &str| Picked {
            path: PathBuf::from(format!("/m/{name}")),
            content: "body\n".into(),
            mtime_ms: 1.0,
            header: format!("Memory: /m/{name}:"),
            limit: None,
        };
        let notes = [note("a.md"), note("b.md")];
        let mut index = attachment(&notes);
        index["fromTools"] = json!("index");
        assert_eq!(blocks_of(&index), ["Memory: /m/a.md:\n\nbody\n", "Memory: /m/b.md:\n\nbody\n"]);
        let cited = memory_blocks(&notes, false, true);
        assert_eq!(cited[0], "Retrieved for possible relevance — use only if it actually applies to what the user asked. When you use or cite content from one of these memories in your reply, wrap the entire sentence in <cc-memory filenames=\"{comma separated memory file names}\">{sentence}</cc-memory> tags (never inside tool inputs).\n\nMemory: /m/a.md:\n\nbody\n");
        assert_eq!(cited[1], "Memory: /m/b.md:\n\nbody\n");
        let blocks = memory_blocks(&notes, false, false);
        assert_eq!(blocks[0], "Retrieved for possible relevance \u{2014} use only if it actually applies to what the user asked.\n\nMemory: /m/a.md:\n\nbody\n");
        assert_eq!(blocks[1], "Memory: /m/b.md:\n\nbody\n");
    }

    #[test]
    fn the_attachment_names_a_limit_only_for_a_cut_note() {
        let mut note = Picked { path: PathBuf::from("/m/a.md"), content: "x".into(), mtime_ms: 2.5, header: "Memory: /m/a.md:".into(), limit: None };
        assert!(attachment(&[note.clone()]).pointer("/memories/0/limit").is_none());
        note.limit = Some(200);
        assert_eq!(attachment(&[note]).pointer("/memories/0/limit"), Some(&json!(200)));
    }

    #[test]
    fn a_long_note_is_cut_at_its_lines_and_its_bytes() {
        let dir = std::env::temp_dir().join(format!("recall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let long = dir.join("long.md");
        std::fs::write(&long, "line\n".repeat(300)).unwrap();
        let read = read_note(&long).unwrap();
        assert!(read.cut && !read.cut_by_bytes);
        assert_eq!(read.lines, NOTE_LINES);
        let wide = dir.join("wide.md");
        std::fs::write(&wide, "é".repeat(3000)).unwrap();
        let read = read_note(&wide).unwrap();
        assert!(read.cut && read.cut_by_bytes);
        assert!(read.text.len() <= NOTE_BYTES && read.text.chars().all(|c| c == 'é'));
        let short = dir.join("short.md");
        std::fs::write(&short, "a\nb\n").unwrap();
        let read = read_note(&short).unwrap();
        assert!(!read.cut);
        assert_eq!(read.text, "a\nb\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
