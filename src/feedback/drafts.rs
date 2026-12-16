use std::path::{Path, PathBuf};
use serde_json::{json, Value};
use anyhow::{Context, Result};

const MAX_SIZE: u64 = 32_768;
const MAX_AGE_DAYS: i64 = 30;
const MAX_QUEUED: usize = 10;

fn directory() -> PathBuf { crate::config::config_dir().join("feedback").join("drafts") }
fn draft_path(dir: &Path, id: &str) -> Result<PathBuf> {
    anyhow::ensure!(uuid::Uuid::parse_str(id).is_ok() && id.len() == 36, "invalid feedback draft id");
    Ok(dir.join(format!("{id}.json")))
}
fn valid(draft: &Value, id: &str) -> bool {
    draft.get("draft_id").and_then(Value::as_str) == Some(id)
        && draft.get("status").and_then(Value::as_str) == Some("queued")
        && draft.get("created_at").and_then(Value::as_str).and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).is_some()
        && ["source_session_id", "cwd", "model", "cli_version", "os", "title", "details", "trigger"].iter().all(|key| draft.get(key).is_some_and(Value::is_string))
        && draft.get("source_session_id").and_then(Value::as_str).is_some_and(|s| !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
        && draft.get("title").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        && matches!(draft.get("trigger").and_then(Value::as_str), Some("tool_error" | "user_frustration" | "missing_capability" | "model_judgment" | "exit_nudge" | "user_request"))
        && matches!(draft.get("type").and_then(Value::as_str), Some("bug" | "idea" | "missing_capability"))
        && draft.get("request_ids").is_some_and(Value::is_array)
}

pub fn enabled(cwd: &Path) -> bool {
    super::gate::drafts_enabled(cwd, &super::gate::select("/feedback"))
}

fn list_at(dir: &Path, now: chrono::DateTime<chrono::Utc>) -> Result<Vec<Value>> {
    let entries = match std::fs::read_dir(dir) { Ok(entries) => entries, Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()), Err(e) => return Err(e.into()) };
    let mut drafts = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = path.file_stem().and_then(|v| v.to_str()) else { continue };
        if path.extension().and_then(|v| v.to_str()) != Some("json") || draft_path(dir, id).is_err() { continue; }
        if entry.metadata().map_or(true, |m| !m.is_file() || m.len() > MAX_SIZE) { continue; }
        let Ok(bytes) = std::fs::read(&path) else { continue };
        if bytes.len() as u64 > MAX_SIZE { continue; }
        let Ok(draft) = serde_json::from_slice::<Value>(&bytes) else { continue };
        if !valid(&draft, id) { continue; }
        let created = chrono::DateTime::parse_from_rfc3339(draft["created_at"].as_str().unwrap()).unwrap();
        if now.signed_duration_since(created).num_seconds() > MAX_AGE_DAYS * 86_400 { let _ = std::fs::remove_file(path); continue; }
        drafts.push(draft);
    }
    drafts.sort_by(|a, b| b["created_at"].as_str().cmp(&a["created_at"].as_str()));
    Ok(drafts)
}

pub fn list() -> Result<Vec<Value>> { list_at(&directory(), chrono::Utc::now()) }
pub fn review(id: &str) -> Result<Option<Value>> { Ok(list()?.into_iter().find(|d| d["draft_id"] == id)) }
pub fn discard(id: &str) -> Result<bool> {
    match std::fs::remove_file(draft_path(&directory(), id)?) {
        Ok(()) => Ok(true), Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false), Err(e) => Err(e.into()),
    }
}

pub fn previous_transcript_path(draft: &Value) -> Option<PathBuf> {
    let session = draft.get("source_session_id")?.as_str()?;
    if session.is_empty() || session.len() > 128 || !session.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { return None; }
    let reference = draft.get("transcript_ref")?.as_object()?;
    let dir = match reference.get("project_dir_key").and_then(Value::as_str) {
        Some(key) if !key.is_empty() && key.len() <= 255 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') => crate::config::config_dir().join("projects").join(key),
        _ => crate::config::project_dir(Path::new(draft.get("cwd")?.as_str()?)),
    };
    Some(dir.join(format!("{session}.jsonl")))
}

fn clean(value: &str, max: usize) -> String { crate::redact_secrets::redact_str(value).chars().take(max).collect() }
pub fn create(mut draft: Value) -> Result<(Value, Vec<Value>)> {
    let id = uuid::Uuid::new_v4().to_string();
    let map = draft.as_object_mut().context("draft must be an object")?;
    map.retain(|key, _| matches!(key.as_str(), "source_session_id" | "cwd" | "model" | "cli_version" | "os" | "request_ids" | "type" | "title" | "details" | "area" | "failure_mode" | "task_category" | "trigger" | "effort" | "thinking_type" | "thinking_budget" | "message_count" | "assistant_turn_count" | "subagent_count" | "transcript_ref"));
    map.insert("draft_id".into(), json!(id));
    map.insert("created_at".into(), json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)));
    map.insert("status".into(), json!("queued"));
    for (key, max) in [("title",200), ("details",10240), ("cwd",512), ("model",64), ("cli_version",32), ("os",64), ("area",64)] {
        if let Some(value) = map.get(key).and_then(Value::as_str) { map.insert(key.into(), json!(clean(value, max))); }
    }
    if let Some(ids) = map.get_mut("request_ids").and_then(Value::as_array_mut) {
        ids.retain(|v| v.as_str().is_some_and(|s| s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')));
        if ids.len() > 5 { ids.drain(..ids.len() - 5); }
    }
    if let Some(reference) = map.get_mut("transcript_ref").and_then(Value::as_object_mut) {
        reference.retain(|key, _| matches!(key.as_str(), "session_file" | "message_range" | "project_dir_key"));
        if let Some(path) = reference.get("session_file").and_then(Value::as_str) { reference.insert("session_file".into(), json!(clean(path, 4096))); }
    }
    for key in ["failure_mode", "task_category", "effort", "thinking_type"] {
        if let Some(value) = map.get(key).and_then(Value::as_str) { map.insert(key.into(), json!(clean(value, 64))); }
    }
    anyhow::ensure!(valid(&draft, &id), "invalid feedback draft");
    let bytes = serde_json::to_vec_pretty(&draft)?;
    anyhow::ensure!(bytes.len() as u64 <= MAX_SIZE, "feedback draft too large");
    let dir = directory();
    std::fs::create_dir_all(&dir)?;
    let path = draft_path(&dir, &id)?;
    let tmp = dir.join(format!(".{id}.tmp"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)] { use crate::platform::OpenOptionsExt; options.mode(0o600); }
    let result = (|| -> Result<()> { use std::io::Write; let mut file = options.open(&tmp)?; file.write_all(&bytes)?; file.flush()?; std::fs::rename(&tmp, &path)?; Ok(()) })();
    if result.is_err() { let _ = std::fs::remove_file(tmp); }
    result?;
    let queued = list_at(&dir, chrono::Utc::now())?;
    let mut evicted = Vec::new();
    for old in queued.iter().skip(MAX_QUEUED) {
        if let Some(id) = old["draft_id"].as_str() { let _ = std::fs::remove_file(draft_path(&dir, id)?); }
        evicted.push(old.clone());
    }
    Ok((draft, evicted))
}

#[derive(Clone, Debug)]
pub struct Notice {
    pub draft_id: String,
    pub title: String,
    pub kind: String,
    pub details_preview: String,
}

#[derive(Default)]
struct NoticeState {
    notice: Option<Notice>,
    prompted: usize,
    session_drafts: usize,
    seeded: bool,
}

static NOTICE: std::sync::Mutex<NoticeState> = std::sync::Mutex::new(NoticeState { notice: None, prompted: 0, session_drafts: 0, seeded: false });

fn notice_state() -> std::sync::MutexGuard<'static, NoticeState> {
    NOTICE.lock().unwrap_or_else(|error| error.into_inner())
}

fn prompt_cap() -> usize {
    crate::config::growthbook_feature("tengu_juniper_relay_config")
        .and_then(|config| config.get("maxDraftPromptsPerSession").and_then(Value::as_i64))
        .filter(|cap| (0..=20).contains(cap)).map_or(3, |cap| cap as usize)
}

pub fn note_created(draft: &Value, announces: bool) {
    let mut state = notice_state();
    state.session_drafts += 1;
    if !announces { return; }
    let card = Notice {
        draft_id: draft["draft_id"].as_str().unwrap_or_default().to_owned(),
        title: draft["title"].as_str().unwrap_or_default().to_owned(),
        kind: draft["type"].as_str().unwrap_or("bug").to_owned(),
        details_preview: draft["details"].as_str().unwrap_or_default().to_owned(),
    };
    if state.notice.is_some() {
        state.notice = Some(card);
    } else if state.prompted < prompt_cap() {
        state.prompted += 1;
        state.notice = Some(card);
    }
}

pub fn notice() -> Option<Notice> { notice_state().notice.clone() }
pub fn clear_notice(draft_id: Option<&str>) {
    let mut state = notice_state();
    if draft_id.is_none_or(|id| state.notice.as_ref().is_some_and(|notice| notice.draft_id == id)) { state.notice = None; }
}

pub fn session_count(session_id: &str) -> usize {
    let mut state = notice_state();
    if !state.seeded {
        state.seeded = true;
        let on_disk = list().map_or(0, |drafts| drafts.iter().filter(|draft| draft["source_session_id"] == session_id).count());
        state.session_drafts = state.session_drafts.max(on_disk);
    }
    state.session_drafts
}

pub fn note_removed(count: usize) {
    let mut state = notice_state();
    state.session_drafts = state.session_drafts.saturating_sub(count);
}

pub fn session_id(rt: &crate::tools::Runtime) -> String {
    rt.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or_else(|| rt.owner_session_id.clone(), |session| session.id.clone())
}

const AVAILABILITY_TAIL: u64 = 262_144;
pub const TRANSCRIPT_LIMIT: u64 = 4_194_304;

fn transcript_state(draft: &Value, current_session: &str) -> (bool, bool) {
    use std::io::{Read, Seek, SeekFrom};
    if draft.get("transcript_ref").is_none_or(Value::is_null) { return (false, false); }
    let Some(path) = previous_transcript_path(draft) else { return (false, false) };
    let session = draft["source_session_id"].as_str().unwrap_or_default();
    if session == current_session {
        return (std::fs::metadata(&path).is_ok(), false);
    }
    let Ok(mut file) = std::fs::File::open(&path) else { return (false, false) };
    let Ok(size) = file.metadata().map(|meta| meta.len()) else { return (false, false) };
    let start = size.saturating_sub(AVAILABILITY_TAIL);
    let mut tail = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err() || file.take(AVAILABILITY_TAIL).read_to_end(&mut tail).is_err() { return (false, false); }
    let text = String::from_utf8_lossy(&tail);
    let cwd = draft["cwd"].as_str().unwrap_or_default();
    let corroborated = text.split('\n').filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|row| row.get("sessionId").and_then(Value::as_str) == Some(session) && row.get("cwd").and_then(Value::as_str) == Some(cwd));
    if !corroborated { return (false, false); }
    if size > TRANSCRIPT_LIMIT { (false, true) } else { (true, false) }
}

pub fn list_with_availability(current_session: &str) -> Vec<Value> {
    let mut drafts = list().unwrap_or_default();
    for draft in &mut drafts {
        let (available, too_large) = transcript_state(draft, current_session);
        draft["transcriptAvailable"] = json!(available);
        if too_large { draft["transcriptTooLarge"] = json!(true); }
    }
    drafts
}

pub fn save(draft: &Value) -> Result<()> {
    let mut stored = draft.clone();
    if let Some(map) = stored.as_object_mut() {
        map.remove("transcriptAvailable");
        map.remove("transcriptTooLarge");
    }
    let id = stored["draft_id"].as_str().context("draft has no id")?.to_owned();
    anyhow::ensure!(valid(&stored, &id), "invalid feedback draft");
    let bytes = serde_json::to_vec_pretty(&stored)?;
    anyhow::ensure!(bytes.len() as u64 <= MAX_SIZE, "feedback draft too large");
    let dir = directory();
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".{id}.tmp"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)] { use crate::platform::OpenOptionsExt; options.mode(0o600); }
    let result = (|| -> Result<()> { use std::io::Write; let mut file = options.open(&tmp)?; file.write_all(&bytes)?; file.flush()?; std::fs::rename(&tmp, draft_path(&dir, &id)?)?; Ok(()) })();
    if result.is_err() { let _ = std::fs::remove_file(&tmp); }
    result
}

pub fn description(draft: &Value) -> String {
    let get = |key: &str| draft.get(key).and_then(Value::as_str).unwrap_or("");
    let mut lines = vec![format!("[{}] {}", get("type"), clean(get("title"), 200)), String::new(), clean(get("details"), 10240), String::new(), "---".into(), format!("{}; reviewed and approved by the user before sending.", if get("trigger") == "model_judgment" { "Drafted by Claude via the SendFeedback tool" } else { "Drafted by a Claude Code mod" }), format!("trigger: {}", get("trigger"))];
    for key in ["area", "failure_mode", "task_category", "draft_id", "created_at", "source_session_id", "model", "cli_version", "os", "effort"] {
        let value = get(key); if !value.is_empty() { lines.push(format!("{}: {}", if key == "created_at" { "drafted_at" } else { key }, clean(value, 512))); }
    }
    let number = |key: &str| draft.get(key).and_then(Value::as_u64).filter(|n| *n <= 1_000_000);
    if matches!(get("thinking_type"), "adaptive" | "enabled" | "disabled") {
        let mut thinking = format!("thinking: {}", get("thinking_type"));
        if let Some(budget) = number("thinking_budget") { thinking.push_str(&format!(" (budget {budget})")); }
        lines.push(thinking);
    }
    if let Some(turns) = number("assistant_turn_count") {
        let mut text = format!("turns: {turns} assistant");
        if let Some(messages) = number("message_count") { text.push_str(&format!(" / {messages} messages")); }
        if let Some(subagents) = number("subagent_count").filter(|n| *n > 0) { text.push_str(&format!(", {subagents} subagent{}", if subagents == 1 { "" } else { "s" })); }
        lines.push(text);
    }
    if let Some(ids) = draft.get("request_ids").and_then(Value::as_array) {
        let ids: Vec<_> = ids.iter().filter_map(Value::as_str).filter(|s| s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')).map(crate::redact_secrets::redact_str).collect();
        if !ids.is_empty() { lines.push(format!("request_ids: {}", ids.join(", "))); }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_non_uuid_and_traversal() { assert!(draft_path(Path::new("."), "../escape").is_err()); }
    #[test]
    fn rejects_mismatched_file_id() {
        let id = "4ef3ab36-66dc-4e72-a3a5-49cb0cb99999";
        let draft = json!({"draft_id":id,"status":"queued","created_at":"2026-01-01T00:00:00Z","type":"bug","source_session_id":"s","cwd":"/","model":"m","cli_version":"v","os":"o","title":"t","details":"d","trigger":"user_request","request_ids":[]});
        assert!(valid(&draft,id)); assert!(!valid(&draft,"00000000-0000-0000-0000-000000000000"));
    }
    #[test]
    fn list_ignores_invalid_files_and_expires_old_drafts() {
        let dir = std::env::temp_dir().join(format!("feedback-drafts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let make = |id: &str, date: &str| json!({"draft_id":id,"status":"queued","created_at":date,"type":"bug","source_session_id":"s","cwd":"/","model":"m","cli_version":"v","os":"o","title":"t","details":"d","trigger":"user_request","request_ids":[]});
        let newer = "4ef3ab36-66dc-4e72-a3a5-49cb0cb99999";
        let older = "4ef3ab36-66dc-4e72-a3a5-49cb0cb99998";
        let expired = "4ef3ab36-66dc-4e72-a3a5-49cb0cb99997";
        for (id, date) in [(newer, "2026-01-25T00:00:00Z"), (older, "2026-01-15T00:00:00Z"), (expired, "2025-12-01T00:00:00Z")] {
            std::fs::write(dir.join(format!("{id}.json")), make(id,date).to_string()).unwrap();
        }
        std::fs::write(dir.join("4ef3ab36-66dc-4e72-a3a5-49cb0cb99996.json"), "{}").unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-30T00:00:00Z").unwrap().to_utc();
        let drafts = list_at(&dir, now).unwrap();
        assert_eq!(drafts.iter().map(|d| d["draft_id"].as_str().unwrap()).collect::<Vec<_>>(), [newer, older]);
        assert!(!dir.join(format!("{expired}.json")).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
