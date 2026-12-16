use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::api::{ContentBlock, Message};

use super::Runtime;

pub const OPEN: &str = "<persisted-output>";
pub const CLOSE: &str = "</persisted-output>";
const CLEARED: &str = "[Old tool result content cleared]";
const PREVIEW_CHARS: usize = 2000;
const DEFAULT_CEILING: usize = 50_000;
const MESSAGE_BUDGET: usize = 200_000;
const PERSIST_BYTES: usize = 1_073_741_824;
const BASH_SETTING_MIN: usize = 4_000;
const BASH_SETTING_MAX: usize = 128_000;
const BASH_DEFAULT: usize = 30_000;
const BASH_ENV_MAX: usize = 150_000;
const MCP_CEILING: usize = 500_000;
pub const SHELL_FILE_BYTES: u64 = 67_108_864;
const ERROR_CHARS: usize = 10_000;
const ERROR_SLACK: usize = 1_024;

pub(crate) fn len16(text: &str) -> usize {
    text.encode_utf16().count()
}

pub(crate) fn prefix16(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, ch) in text.char_indices() {
        used += ch.len_utf16();
        if used > units {
            return &text[..at];
        }
    }
    text
}

pub(crate) fn suffix16(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, ch) in text.char_indices().rev() {
        used += ch.len_utf16();
        if used > units {
            return &text[at + ch.len_utf8()..];
        }
    }
    text
}

pub fn format_size(bytes: usize) -> String {
    let tenths = |value: f64| {
        let tenths = (value * 10.0 + 0.5).floor() as u64;
        let text = format!("{}.{}", tenths / 10, tenths % 10);
        text.strip_suffix(".0").map(str::to_string).unwrap_or(text)
    };
    let kb = bytes as f64 / 1024.0;
    if kb < 1.0 {
        return format!("{bytes} bytes");
    }
    if kb < 1024.0 {
        return format!("{}KB", tenths(kb));
    }
    let mb = kb / 1024.0;
    if mb < 1024.0 {
        return format!("{}MB", tenths(mb));
    }
    format!("{}GB", tenths(mb / 1024.0))
}

pub fn preview(text: &str, limit: usize) -> (&str, bool) {
    if len16(text) <= limit {
        return (text, false);
    }
    let head = prefix16(text, limit);
    let cut = match head.rfind('\n') {
        Some(at) if len16(&head[..at]) as f64 > limit as f64 * 0.5 => &head[..at],
        _ => head,
    };
    (cut, true)
}

pub fn persisted_message(path: &Path, original_size: usize, preview_text: &str, has_more: bool, truncated_at: Option<usize>) -> String {
    let mut text = format!("{OPEN}\n");
    match truncated_at {
        None => text.push_str(&format!(
            "Output too large ({}). Full output saved to: {}\n\n",
            format_size(original_size),
            path.display()
        )),
        Some(cap) => text.push_str(&format!(
            "Output exceeded the {cap} persist limit; only the first {cap} were saved to: {}\n\n",
            path.display(),
            cap = format_size(cap)
        )),
    }
    text.push_str(&format!("Preview (first {}):\n", format_size(PREVIEW_CHARS)));
    text.push_str(preview_text);
    text.push_str(if has_more { "\n...\n" } else { "\n" });
    text.push_str(CLOSE);
    text
}

pub fn shell_message(path: &Path, size: u64, stdout: &str) -> String {
    let (head, more) = preview(stdout, PREVIEW_CHARS);
    let truncated = (size >= SHELL_FILE_BYTES).then_some(SHELL_FILE_BYTES as usize);
    persisted_message(path, size as usize, head, more, truncated)
}

pub fn error_text(text: &str) -> String {
    let total = len16(text);
    if total <= ERROR_CHARS + ERROR_SLACK {
        return text.to_string();
    }
    let head = prefix16(text, ERROR_CHARS / 2);
    let tail = suffix16(text, ERROR_CHARS - ERROR_CHARS / 2);
    // A marker already inside the cut counts the characters it stood for.
    let cut = &text[head.len()..text.len() - tail.len()];
    let mut dropped = total - len16(head) - len16(tail);
    let mut rest = cut;
    const MARKER_TAIL: &str = " characters truncated] ...\n\n";
    while let Some(at) = rest.find("\n\n... [") {
        let after = &rest[at + 7..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || !after[digits..].starts_with(MARKER_TAIL) {
            rest = &rest[at + 1..];
            continue;
        }
        // The marker is ASCII: its length in bytes is its length in units.
        let marker = 7 + digits + MARKER_TAIL.len();
        if digits <= 15 {
            if let Ok(count) = after[..digits].parse::<usize>() {
                if count >= marker {
                    dropped += count - marker;
                }
            }
        }
        rest = &after[digits + MARKER_TAIL.len()..];
    }
    format!("{head}\n\n... [{dropped} characters truncated] ...\n\n{tail}")
}

fn bash_setting() -> Option<usize> {
    crate::config::settings_sources().iter().rev().find_map(|(_, source)| {
        let value = source.get("bashOutputMaxChars")?;
        let number = value.as_f64().filter(|n| *n > 0.0 && n.fract() == 0.0 && *n <= u64::MAX as f64)?;
        Some((number as usize).clamp(BASH_SETTING_MIN, BASH_SETTING_MAX))
    })
}

pub fn bash_inline_cap() -> usize {
    bash_setting().unwrap_or(BASH_DEFAULT)
}

pub fn bash_read_cap() -> usize {
    if let Some(setting) = bash_setting() {
        return setting;
    }
    match crate::env_registry::env_int("BASH_MAX_OUTPUT_LENGTH") {
        Some(value) if value > 0 => (value as usize).min(BASH_ENV_MAX),
        _ => BASH_DEFAULT,
    }
}

enum Max {
    Infinite,
    Chars(usize),
}

fn limits(name: &str) -> (Max, usize, bool) {
    if name.starts_with("mcp__") {
        // A sign-in stub is the client's own (`maxResultSizeChars: 1e4`); a
        // server's tool may name its own limit (`anthropic/maxResultSizeChars`).
        if crate::mcp::is_auth_stub(name) {
            return (Max::Chars(10_000), DEFAULT_CEILING, false);
        }
        return match crate::mcp::result_size_cap(name) {
            Some(cap) => (Max::Chars(cap.min(MCP_CEILING)), MCP_CEILING, false),
            None => (Max::Chars(100_000), DEFAULT_CEILING, false),
        };
    }
    match name {
        "Bash" | "PowerShell" => (Max::Chars(bash_inline_cap()), BASH_SETTING_MAX, false),
        "Read" => (Max::Infinite, DEFAULT_CEILING, false),
        "Grep" => (Max::Chars(20_000), DEFAULT_CEILING, false),
        "FetchInboxMessage" => (Max::Chars(20_000), DEFAULT_CEILING, true),
        "ReadNotifications" | super::read_app_message::NAME => {
            let max = super::read_notifications::RESULT_MAX;
            (Max::Chars(max), max, true)
        }
        "WebFetch" => (Max::Chars(DEFAULT_CEILING), DEFAULT_CEILING, true),
        "ReportFindings" => (Max::Chars(256), DEFAULT_CEILING, false),
        "ScheduleWakeup" | "PushNotification" | "ProposeGoal" => (Max::Chars(1_000), DEFAULT_CEILING, false),
        "ListAgents" | "WaitForMcpServers" => (Max::Chars(10_000), DEFAULT_CEILING, false),
        "RefreshMcpTools" => (Max::Chars(50_000), DEFAULT_CEILING, false),
        _ => (Max::Chars(100_000), DEFAULT_CEILING, false),
    }
}

pub fn threshold(name: &str) -> Option<usize> {
    let (max, ceiling, skip) = limits(name);
    let Max::Chars(max) = max else { return None };
    if !skip {
        let flagged = crate::config::growthbook_feature("tengu_velvet_ibis")
            .and_then(|map| map.get(name).and_then(Value::as_f64))
            .filter(|value| value.is_finite() && *value > 0.0);
        if let Some(value) = flagged {
            return Some(value as usize);
        }
    }
    Some(max.min(ceiling))
}

fn budget_exempt(name: &str) -> bool {
    let (max, _, skip) = limits(name);
    matches!(max, Max::Infinite) || skip
}

pub(crate) fn is_empty(content: &Value) -> bool {
    match content {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.iter().all(|item| {
            item.get("type").and_then(Value::as_str) == Some("text")
                && item.get("text").is_some_and(|text| text.as_str().is_none_or(|text| text.trim().is_empty()))
        }),
        _ => false,
    }
}

fn has_media(content: &Value) -> bool {
    content.as_array().is_some_and(|items| {
        items.iter().any(|item| matches!(item.get("type").and_then(Value::as_str), Some("image" | "document")))
    })
}

fn size(content: &Value) -> usize {
    match content {
        Value::String(text) => len16(text),
        Value::Array(items) => items
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .map(len16)
            .sum(),
        _ => 0,
    }
}

fn already_replaced(content: &Value) -> bool {
    content.as_str().is_some_and(|text| text.starts_with(OPEN) || text == CLEARED)
}

fn leaf_name(id: &str) -> String {
    fn encode(ch: char) -> String {
        let mut buf = [0u8; 4];
        ch.encode_utf8(&mut buf).bytes().map(|byte| format!("%{byte:02X}")).collect()
    }
    let mut out = String::new();
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || (ch == '.' && !out.is_empty()) {
            out.push(ch);
        } else {
            out.push_str(&encode(ch));
        }
    }
    if out.is_empty() {
        return "%".to_string();
    }
    let stem = out.split('.').next().unwrap_or("").trim_end_matches(' ').to_ascii_lowercase();
    let reserved = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || ((stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.chars().count() == 4
            && stem.chars().nth(3).is_some_and(|ch| ch.is_ascii_digit() || matches!(ch, '¹' | '²' | '³')));
    if reserved {
        let first = out.chars().next().unwrap_or('%');
        return format!("{}{}", encode(first), &out[first.len_utf8()..]);
    }
    out
}

pub fn results_dir(rt: &Runtime, session_id: &str) -> PathBuf {
    rt.project_dir.join(session_id).join("tool-results")
}

pub(super) fn ensure_dir(dir: &Path) -> Result<(), String> {
    let root = crate::config::config_dir();
    let Ok(relative) = dir.strip_prefix(&root) else {
        return std::fs::create_dir_all(dir).map_err(|error| error.to_string());
    };
    let mut at = root;
    for part in relative.components() {
        at.push(part);
        match std::fs::create_dir(&at) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
        let meta = std::fs::symlink_metadata(&at).map_err(|error| error.to_string())?;
        if !meta.is_dir() {
            return Err("tool-results path refused: a directory on the way is a link or not a directory".into());
        }
    }
    Ok(())
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_CLOEXEC).mode(0o666);
    }
    match options.open(path) {
        Ok(mut file) => file.write_all(bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(path)
                .map_err(|_| "tool result path could not be checked; not persisted".to_string())?;
            if meta.file_type().is_symlink() {
                return Err("tool result path is a link; not persisted".into());
            }
            if !meta.is_file() {
                return Err("tool result path is not a regular file; not persisted".into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() > 1 {
                    return Err("tool result path has another name; not persisted".into());
                }
            }
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn byte_prefix(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `name` is the tool the result came from: an MCP result whose blocks are all
/// plain text is saved as that text rather than as its JSON.
fn write_result(rt: &Runtime, session_id: &str, id: &str, name: &str, content: &Value) -> Result<(PathBuf, String, usize, Option<usize>), String> {
    let (text, json) = match content {
        Value::String(text) => (text.clone(), false),
        Value::Array(items) => match crate::mcp::result::singleton_text(name, content) {
            Some(text) => (text, false),
            None => {
                if items.iter().any(|item| item.get("type").and_then(Value::as_str) != Some("text")) {
                    return Err("Cannot persist tool results containing non-text content".into());
                }
                (serde_json::to_string_pretty(content).map_err(|error| error.to_string())?, true)
            }
        },
        _ => return Err("tool result was not saved".into()),
    };
    let dir = results_dir(rt, session_id);
    ensure_dir(&dir)?;
    let path = dir.join(format!("{}.{}", leaf_name(id), if json { "json" } else { "txt" }));
    let written = byte_prefix(&text, PERSIST_BYTES).len();
    write_new(&path, &text.as_bytes()[..written])?;
    let truncated = (written < text.len()).then_some(PERSIST_BYTES);
    Ok((path, text, written, truncated))
}

fn save(rt: &Runtime, session_id: &str, id: &str, name: &str, content: &Value) -> Result<String, String> {
    let (path, text, written, truncated) = write_result(rt, session_id, id, name, content)?;
    let (head, more) = preview(&text[..written], PREVIEW_CHARS);
    Ok(persisted_message(&path, len16(&text), head, more, truncated))
}

pub fn cleared_stand_in(rt: &Runtime, session_id: &str, id: &str, content: &Value) -> Option<String> {
    let (path, _, _, truncated) = write_result(rt, session_id, id, "", content).ok()?;
    let note = truncated.map_or_else(String::new, |cap| format!(" (truncated to the first {} of the output)", format_size(cap)));
    Some(format!("{OPEN}Tool result saved to: {}{note}\n\nUse Read to view{CLOSE}", path.display()))
}

pub fn save_text(rt: &Runtime, session_id: &str, id: &str, text: &str) -> Result<PathBuf, String> {
    save_text_in(&results_dir(rt, session_id), id, text)
}

pub fn save_text_in(dir: &Path, id: &str, text: &str) -> Result<PathBuf, String> {
    ensure_dir(dir)?;
    let path = dir.join(format!("{}.txt", leaf_name(id)));
    write_new(&path, text.as_bytes())?;
    Ok(path)
}

pub fn truncate_mcp_output(content: &Value) -> Option<Value> {
    let limit = crate::env_registry::env_int("MAX_MCP_OUTPUT_TOKENS")
        .and_then(|value| usize::try_from(value).ok()).filter(|value| *value > 0)
        .or_else(|| crate::config::growthbook_feature("tengu_velvet_ibis")
            .and_then(|value| value.get("mcp_tool").and_then(Value::as_u64))
            .and_then(|value| usize::try_from(value).ok()).filter(|value| *value > 0))
        .unwrap_or(25_000);
    truncate_mcp_to_limit(content, limit)
}

fn truncate_mcp_to_limit(content: &Value, limit: usize) -> Option<Value> {
    let cap = limit.saturating_mul(4);
    let marker = || format!("\n\n[OUTPUT TRUNCATED - exceeded {limit} token limit]\n\nThe tool output was truncated. If this MCP server provides pagination or filtering tools, use them to retrieve specific portions of the data. If pagination is not available, inform the user that you are working with truncated output and results may be incomplete.");
    match content {
        Value::String(text) if len16(text).saturating_add(2) / 4 > limit => {
            Some(Value::String(format!("{}{}", prefix16(text, cap), marker())))
        }
        Value::Array(items) => {
            let total: usize = items.iter().map(|item| match item.get("type").and_then(Value::as_str) {
                Some("text") => item.get("text").and_then(Value::as_str)
                    .map_or(0, |text| len16(text).saturating_add(2) / 4),
                Some("image") => 1_600,
                _ => 0,
            }).sum();
            if total <= limit { return None; }
            let mut kept = Vec::new();
            let mut remaining = cap;
            let mut omitted_images = 0;
            let mut image_note_at = None;
            let mut text_exhausted = false;
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") if !text_exhausted => {
                        let Some(text) = item.get("text").and_then(Value::as_str) else { continue };
                        if remaining == 0 { text_exhausted = true; continue; }
                        let head = prefix16(text, remaining);
                        let mut block = item.clone();
                        block["text"] = Value::String(head.to_owned());
                        kept.push(block);
                        remaining -= len16(head);
                        if head.len() < text.len() { text_exhausted = true; }
                    }
                    Some("text") => {}
                    Some("image") if !text_exhausted && remaining >= 6_400 => {
                        kept.push(item.clone());
                        remaining -= 6_400;
                    }
                    Some("image") => {
                        image_note_at.get_or_insert(kept.len());
                        omitted_images += 1;
                    }
                    _ if !text_exhausted => kept.push(item.clone()),
                    _ => {}
                }
            }
            if let Some(at) = image_note_at {
                let text = if omitted_images == 1 {
                    "[Image left out: it did not fit in the tool output limit]".to_string()
                } else {
                    format!("[{omitted_images} images left out: they did not fit in the tool output limit]")
                };
                kept.insert(at, json!({"type": "text", "text": text}));
            }
            kept.push(json!({"type": "text", "text": marker()}));
            Some(Value::Array(kept))
        }
        _ => None,
    }
}

pub fn tool_result(rt: &Runtime, session_id: &str, name: &str, id: &str, content: &Value) -> Option<Value> {
    if is_empty(content) {
        return Some(Value::String(format!("({name} completed with no output)")));
    }
    if name.starts_with("mcp__") && !crate::config::mcp_large_output_files_enabled() {
        return None;
    }
    let limit = threshold(name)?;
    if has_media(content) || size(content) <= limit {
        return None;
    }
    save(rt, session_id, id, name, content).ok().map(Value::String)
}

pub fn save_shell_output(rt: &Runtime, session_id: &str, task_id: &str, bytes: &[u8]) -> Option<PathBuf> {
    use std::io::Write;
    let dir = results_dir(rt, session_id);
    ensure_dir(&dir).ok()?;
    let path = dir.join(format!("{}.txt", leaf_name(task_id)));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_CLOEXEC).mode(0o666);
    }
    let mut file = options.open(&path).ok()?;
    let kept = &bytes[..bytes.len().min(SHELL_FILE_BYTES as usize)];
    file.write_all(kept).ok()?;
    Some(path)
}

#[derive(Default)]
struct Budget {
    seen: HashSet<String>,
    replacements: HashMap<String, String>,
}

static BUDGETS: std::sync::LazyLock<parking_lot::Mutex<HashMap<String, Budget>>> =
    std::sync::LazyLock::new(Default::default);

struct Candidate {
    id: String,
    content: Value,
    size: usize,
}

fn rounds(messages: &[Message]) -> Vec<Vec<Candidate>> {
    let mut rounds = Vec::new();
    let mut current = Vec::new();
    for message in messages {
        if message.role == "assistant" {
            if !current.is_empty() {
                rounds.push(std::mem::take(&mut current));
            }
            continue;
        }
        for block in &message.content {
            let ContentBlock::ToolResult { tool_use_id, content, .. } = block else { continue };
            if is_empty_value(content) || already_replaced(content) || has_media(content) {
                continue;
            }
            current.push(Candidate { id: tool_use_id.clone(), content: content.clone(), size: size(content) });
        }
    }
    if !current.is_empty() {
        rounds.push(current);
    }
    rounds
}

fn is_empty_value(content: &Value) -> bool {
    matches!(content, Value::Null) || content.as_str() == Some("")
}

fn call_names(messages: &[Message]) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for message in messages.iter().filter(|message| message.role == "assistant") {
        for block in &message.content {
            if let ContentBlock::ToolUse { id, name, .. } = block {
                names.insert(id.clone(), name.clone());
            }
        }
    }
    names
}

fn resumed(messages: &[Message], rows: &[Value], session_id: &str, agent_id: Option<&str>) -> Budget {
    let mut budget = Budget::default();
    budget.seen = rounds(messages).into_iter().flatten().map(|candidate| candidate.id).collect();
    for row in rows {
        if row.get("type").and_then(Value::as_str) != Some("content-replacement")
            || row.get("agentId").and_then(Value::as_str) != agent_id
            || (agent_id.is_none() && row.get("sessionId").and_then(Value::as_str) != Some(session_id))
        {
            continue;
        }
        for item in row.get("replacements").and_then(Value::as_array).into_iter().flatten() {
            let (Some("tool-result"), Some(id), Some(text)) = (
                item.get("kind").and_then(Value::as_str),
                item.get("toolUseId").and_then(Value::as_str),
                item.get("replacement").and_then(Value::as_str),
            ) else {
                continue;
            };
            if budget.seen.contains(id) {
                budget.replacements.insert(id.to_string(), text.to_string());
            }
        }
    }
    budget
}

pub fn enforce_message_budget(rt: &Runtime, messages: &mut [Message], record: bool) {
    if crate::config::growthbook_feature("tengu_hawthorn_steeple") != Some(Value::Bool(true)) {
        return;
    }
    let Ok(session_id) = rt.current_conversation_id() else { return };
    let agent_id = rt.api.agent_id().map(str::to_string);
    let key = format!("{session_id}\u{0}{}", agent_id.as_deref().unwrap_or(""));
    let mut budgets = BUDGETS.lock();
    let budget = budgets.entry(key).or_insert_with(|| {
        let rows = rt.session.lock().ok().and_then(|guard| guard.as_ref().map(|session| session.transcript_rows())).unwrap_or_default();
        resumed(messages, &rows, &session_id, agent_id.as_deref())
    });
    let names = call_names(messages);
    let exempt = |id: &str| names.get(id).is_some_and(|name| budget_exempt(name));
    let mut apply: HashMap<String, String> = HashMap::new();
    let mut chosen: Vec<Candidate> = Vec::new();
    for round in rounds(messages) {
        let mut frozen = 0usize;
        let mut fresh = Vec::new();
        for candidate in round {
            if let Some(text) = budget.replacements.get(&candidate.id) {
                apply.insert(candidate.id.clone(), text.clone());
            } else if budget.seen.contains(&candidate.id) {
                if !exempt(&candidate.id) {
                    frozen += candidate.size;
                }
            } else if exempt(&candidate.id) {
                budget.seen.insert(candidate.id);
            } else {
                fresh.push(candidate);
            }
        }
        let fresh_size: usize = fresh.iter().map(|candidate| candidate.size).sum();
        let mut total = frozen + fresh_size;
        if total <= MESSAGE_BUDGET {
            budget.seen.extend(fresh.into_iter().map(|candidate| candidate.id));
            continue;
        }
        fresh.sort_by(|a, b| b.size.cmp(&a.size));
        for candidate in fresh {
            if total > MESSAGE_BUDGET {
                total -= candidate.size;
                chosen.push(candidate);
            } else {
                budget.seen.insert(candidate.id);
            }
        }
    }
    let mut recorded = Vec::new();
    for candidate in chosen {
        budget.seen.insert(candidate.id.clone());
        let name = names.get(&candidate.id).map_or("", String::as_str);
        let Ok(text) = save(rt, &session_id, &candidate.id, name, &candidate.content) else { continue };
        apply.insert(candidate.id.clone(), text.clone());
        budget.replacements.insert(candidate.id.clone(), text.clone());
        recorded.push(json!({"kind": "tool-result", "toolUseId": candidate.id, "replacement": text}));
    }
    drop(budgets);
    if apply.is_empty() {
        return;
    }
    for message in messages.iter_mut().filter(|message| message.role != "assistant") {
        for block in &mut message.content {
            if let ContentBlock::ToolResult { tool_use_id, content, .. } = block {
                if let Some(text) = apply.get(tool_use_id) {
                    *content = Value::String(text.clone());
                }
            }
        }
    }
    if record && !recorded.is_empty() {
        let mut row = serde_json::Map::new();
        row.insert("type".into(), json!("content-replacement"));
        row.insert("sessionId".into(), json!(session_id));
        if let Some(agent_id) = agent_id {
            row.insert("agentId".into(), json!(agent_id));
        }
        row.insert("replacements".into(), Value::Array(recorded));
        if let Ok(mut guard) = rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.write_record(Value::Object(row));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_truncation_preserves_utf16_boundaries_and_reports_omitted_images() {
        let content = json!([
            {"type": "text", "text": "abc😀defgh"},
            {"type": "image", "source": {}}
        ]);
        let result = truncate_mcp_to_limit(&content, 2).unwrap();
        assert_eq!(result[0]["text"], "abc😀def");
        assert_eq!(result[1]["text"], "[Image left out: it did not fit in the tool output limit]");
        assert!(result[2]["text"].as_str().unwrap().contains("exceeded 2 token limit"));
        assert!(truncate_mcp_to_limit(&json!("short"), 2).is_none());
    }

    #[test]
    fn sizes_print_as_the_reference_prints_them() {
        assert_eq!(format_size(900), "900 bytes");
        assert_eq!(format_size(2000), "2KB");
        assert_eq!(format_size(40_000), "39.1KB");
        assert_eq!(format_size(1280), "1.3KB");
        assert_eq!(format_size(3 * 1024 * 1024), "3MB");
    }

    #[test]
    fn the_preview_ends_at_a_line_break_past_halfway() {
        let text = format!("{}\n{}", "a".repeat(1500), "b".repeat(1000));
        assert_eq!(preview(&text, 2000), ("a".repeat(1500).as_str(), true));
        let flat = "c".repeat(2500);
        assert_eq!(preview(&flat, 2000).0.len(), 2000);
        let early = format!("{}\n{}", "a".repeat(10), "b".repeat(2500));
        assert_eq!(preview(&early, 2000).0.len(), 2000);
    }

    #[test]
    fn the_stand_in_reads_as_the_reference_writes_it() {
        let text = persisted_message(Path::new("/p/t.txt"), 40_000, "x", true, None);
        assert_eq!(text, "<persisted-output>\nOutput too large (39.1KB). Full output saved to: /p/t.txt\n\nPreview (first 2KB):\nx\n...\n</persisted-output>");
    }

    #[test]
    fn errors_keep_both_ends() {
        let text = "x".repeat(20_000);
        let cut = error_text(&text);
        assert!(cut.starts_with(&"x".repeat(5000)));
        assert!(cut.contains("\n\n... [10000 characters truncated] ...\n\n"));
        assert_eq!(error_text("short"), "short");
    }

    #[test]
    fn leaf_names_encode_what_a_file_name_cannot_hold() {
        assert_eq!(leaf_name("toolu_01AbC-9"), "toolu_01AbC-9");
        assert_eq!(leaf_name("a/b"), "a%2Fb");
        assert_eq!(leaf_name(".x"), "%2Ex");
        assert_eq!(leaf_name("con"), "%63on");
    }

    #[test]
    fn empty_results_are_noticed() {
        assert!(is_empty(&json!("  ")));
        assert!(is_empty(&json!([])));
        assert!(is_empty(&json!([{"type": "text", "text": ""}])));
        assert!(!is_empty(&json!([{"type": "image", "source": {}}])));
    }
}
