use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use crate::api::{ApiClient, RequestScope, Usage};

pub const DESCRIPTION: &str = "Generate a report analyzing your Claude Code sessions";

const CHUNK: usize = 50;
const PARSE_LIMIT: usize = 200;
const PARSE_BATCH: usize = 10;
const FACET_LIMIT: usize = 50;
const FACET_BATCH: usize = 50;
const ESTIMATE_WINDOW: usize = 60;
const RECENT: usize = 20;

const FACETS_PROMPT: &str = include_str!("../assets/insights/facets_prompt.txt");
const FACETS_SCHEMA: &str = include_str!("../assets/insights/facets_schema.txt");
const SECTIONS: &str = include_str!("../assets/insights/sections.json");
const GLANCE: &str = include_str!("../assets/insights/glance_prompt.json");
const REPORT_PARTS: &str = include_str!("../assets/insights/report_parts.json");

const UNREADABLE: &str = "unreadable-tools-used-before-summary";

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn cut(text: &str, units: usize) -> String {
    if utf16_len(text) <= units {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if used + width > units {
            break;
        }
        used += width;
        out.push(ch);
    }
    out
}

fn grouped(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    if n < 0 { format!("-{out}") } else { out }
}

fn fixed1(x: f64) -> String {
    let exact = format!("{x:.40}");
    let (whole, fraction) = exact.split_once('.').unwrap_or((&exact, ""));
    let tenth = fraction.as_bytes().first().copied().unwrap_or(b'0');
    let rest = &fraction[1.min(fraction.len())..];
    let tie = rest.starts_with('5') && rest[1..].bytes().all(|b| b == b'0');
    if tie && x >= 0.0 {
        let scaled = (whole.parse::<f64>().unwrap_or(0.0) * 10.0 + f64::from(tenth - b'0') + 1.0) as i64;
        return format!("{}.{}", scaled / 10, scaled % 10);
    }
    format!("{x:.1}")
}

fn round(x: f64) -> f64 {
    (x + 0.5).floor()
}

fn esc(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

fn bold(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' && chars.get(i + 1) == Some(&'*') {
            // At least one character, none a newline, then the closing pair.
            let mut j = i + 3;
            let mut found = None;
            while j < chars.len() + 1 && j >= i + 3 {
                if chars[j - 1] == '\n' {
                    break;
                }
                if j < chars.len() + 1 && j >= 2 && chars[j - 2] == '*' && chars[j - 1] == '*' && j - 2 >= i + 3 {
                    found = Some(j);
                    break;
                }
                if j >= chars.len() {
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                out.push_str("<strong>");
                out.extend(&chars[i + 2..end - 2]);
                out.push_str("</strong>");
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn plural(n: f64, word: &str) -> String {
    if n == 1.0 { word.to_string() } else { format!("{word}s") }
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn field<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.get(key).unwrap_or(&Value::Null)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn usage_dir() -> PathBuf {
    crate::config::config_dir().join("usage-data")
}

fn facets_dir() -> PathBuf {
    usage_dir().join("facets")
}

fn meta_dir() -> PathBuf {
    usage_dir().join("session-meta")
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use crate::platform::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    file.write_all(text.as_bytes())
}

struct Log {
    id: String,
    messages: Vec<Value>,
    created: chrono::DateTime<chrono::Utc>,
    modified: chrono::DateTime<chrono::Utc>,
    first_prompt: String,
    summary: Option<String>,
    project_path: String,
    permission_mode: Option<String>,
}

struct Listed {
    id: String,
    path: PathBuf,
    mtime: i64,
}

fn list_sessions() -> Vec<Listed> {
    let root = crate::config::config_dir().join("projects");
    let mut listed = Vec::new();
    let Ok(projects) = std::fs::read_dir(root) else { return listed };
    for project in projects.filter_map(Result::ok) {
        if !project.path().is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(project.path()) else { continue };
        for file in files.filter_map(Result::ok) {
            let path = file.path();
            let Some(stem) = path.file_name().and_then(|name| name.to_str()).and_then(|name| name.strip_suffix(".jsonl")) else { continue };
            let Ok(id) = uuid::Uuid::parse_str(stem) else { continue };
            let Ok(meta) = file.metadata() else { continue };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |elapsed| elapsed.as_millis() as i64);
            listed.push(Listed { id: id.to_string(), path, mtime });
        }
    }
    listed.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    listed
}

fn timestamp(row: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    row.get("timestamp")?.as_str()?.parse().ok()
}

fn first_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .find(|block| block["type"] == "text")
            .and_then(|block| block["text"].as_str())
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    }
}

fn load_log(listed: &Listed) -> Option<Log> {
    let text = std::fs::read_to_string(&listed.path).ok()?;
    let mut messages: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut summaries: HashMap<String, String> = HashMap::new();
    let mut permission_mode = None;
    let mut project_path = String::new();
    for line in text.lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        match row["type"].as_str() {
            Some("summary") => {
                if let (Some(leaf), Some(summary)) = (row["leafUuid"].as_str(), row["summary"].as_str()) {
                    summaries.insert(leaf.to_string(), summary.to_string());
                }
            }
            Some("permission-mode") => {
                permission_mode = row["permissionMode"].as_str().map(str::to_string);
            }
            Some("user" | "assistant") if row["isSidechain"] != true && row["message"].is_object() => {
                if let Some(uuid) = row["uuid"].as_str() {
                    if !seen.insert(uuid.to_string()) {
                        continue;
                    }
                }
                if project_path.is_empty() {
                    project_path = row["cwd"].as_str().unwrap_or_default().to_string();
                }
                messages.push(row);
            }
            Some("attachment") if row["attachment"]["type"] == "queued_command" => {
                messages.push(row);
            }
            _ => {}
        }
    }
    let created = messages.iter().find_map(timestamp)?;
    let modified = messages.iter().rev().find_map(timestamp)?;
    let first_prompt = messages
        .iter()
        .filter(|row| row["type"] == "user" && row["isMeta"] != true)
        .map(|row| first_text(&row["message"]["content"]))
        .find(|text| !text.trim().is_empty() && !text.trim_start().starts_with('<'))
        .map(|text| {
            let flat = text.replace('\n', " ");
            let flat = flat.trim();
            if utf16_len(flat) > 200 { format!("{}\u{2026}", cut(flat, 200).trim_end()) } else { flat.to_string() }
        })
        .unwrap_or_default();
    let summary = messages.last().and_then(|row| row["uuid"].as_str()).and_then(|leaf| summaries.get(leaf)).cloned();
    Some(Log { id: listed.id.clone(), messages, created, modified, first_prompt, summary, project_path, permission_mode })
}

#[derive(Clone, Debug)]
struct Meta {
    session_id: String,
    project_path: String,
    start_time: String,
    duration_minutes: i64,
    user_message_count: i64,
    assistant_message_count: i64,
    tool_counts: IndexMap<String, i64>,
    languages: IndexMap<String, i64>,
    git_commits: i64,
    git_pushes: i64,
    input_tokens: i64,
    output_tokens: i64,
    first_prompt: String,
    summary: Option<String>,
    user_interruptions: i64,
    user_response_times: Vec<f64>,
    tool_errors: i64,
    tool_error_categories: IndexMap<String, i64>,
    uses_task_agent: bool,
    uses_mcp: bool,
    uses_web_search: bool,
    uses_web_fetch: bool,
    lines_added: i64,
    lines_removed: i64,
    files_modified: i64,
    message_hours: Vec<i64>,
    user_message_timestamps: Vec<String>,
    permission_mode: Option<String>,
    bash_would_prompt_count: Option<i64>,
    file_edit_tool_count: Option<i64>,
    destructive_command_count: Option<i64>,
    organization_mark: Option<String>,
    retention_owner: Option<Value>,
    transcript_mtime: Option<i64>,
}

fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 { json!(value as i64) } else { json!(value) }
}

fn counts_json(map: &IndexMap<String, i64>) -> Value {
    Value::Object(map.iter().map(|(key, count)| (key.clone(), json!(count))).collect())
}

impl Meta {
    fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("session_id".into(), json!(self.session_id));
        out.insert("project_path".into(), json!(self.project_path));
        out.insert("start_time".into(), json!(self.start_time));
        out.insert("duration_minutes".into(), json!(self.duration_minutes));
        out.insert("user_message_count".into(), json!(self.user_message_count));
        out.insert("assistant_message_count".into(), json!(self.assistant_message_count));
        out.insert("tool_counts".into(), counts_json(&self.tool_counts));
        out.insert("languages".into(), counts_json(&self.languages));
        out.insert("git_commits".into(), json!(self.git_commits));
        out.insert("git_pushes".into(), json!(self.git_pushes));
        out.insert("input_tokens".into(), json!(self.input_tokens));
        out.insert("output_tokens".into(), json!(self.output_tokens));
        out.insert("first_prompt".into(), json!(self.first_prompt));
        if let Some(summary) = &self.summary {
            out.insert("summary".into(), json!(summary));
        }
        out.insert("user_interruptions".into(), json!(self.user_interruptions));
        out.insert("user_response_times".into(), Value::Array(self.user_response_times.iter().map(|t| number(*t)).collect()));
        out.insert("tool_errors".into(), json!(self.tool_errors));
        out.insert("tool_error_categories".into(), counts_json(&self.tool_error_categories));
        out.insert("uses_task_agent".into(), json!(self.uses_task_agent));
        out.insert("uses_mcp".into(), json!(self.uses_mcp));
        out.insert("uses_web_search".into(), json!(self.uses_web_search));
        out.insert("uses_web_fetch".into(), json!(self.uses_web_fetch));
        out.insert("lines_added".into(), json!(self.lines_added));
        out.insert("lines_removed".into(), json!(self.lines_removed));
        out.insert("files_modified".into(), json!(self.files_modified));
        out.insert("message_hours".into(), json!(self.message_hours));
        out.insert("user_message_timestamps".into(), json!(self.user_message_timestamps));
        if let Some(mode) = &self.permission_mode {
            out.insert("permission_mode".into(), json!(mode));
        }
        if let Some(count) = self.bash_would_prompt_count {
            out.insert("bash_would_prompt_count".into(), json!(count));
        }
        if let Some(count) = self.file_edit_tool_count {
            out.insert("file_edit_tool_count".into(), json!(count));
        }
        if let Some(count) = self.destructive_command_count {
            out.insert("destructive_command_count".into(), json!(count));
        }
        if let Some(mark) = &self.organization_mark {
            out.insert("organization_mark".into(), json!(mark));
        }
        if let Some(owner) = &self.retention_owner {
            out.insert("retention_owner".into(), owner.clone());
        }
        if let Some(mtime) = self.transcript_mtime {
            out.insert("transcript_mtime".into(), json!(mtime));
        }
        Value::Object(out)
    }

    fn from_json(value: &Value) -> Option<Meta> {
        let text = |key: &str| value.get(key)?.as_str().map(str::to_string);
        let int = |key: &str| value.get(key)?.as_f64().map(|n| n as i64);
        let counts = |key: &str| -> IndexMap<String, i64> {
            value.get(key).and_then(Value::as_object).map_or_else(IndexMap::new, |map| {
                map.iter().filter_map(|(k, v)| v.as_f64().map(|n| (k.clone(), n as i64))).collect()
            })
        };
        let flag = |key: &str| value.get(key).and_then(Value::as_bool).unwrap_or(false);
        Some(Meta {
            session_id: text("session_id")?,
            project_path: text("project_path")?,
            start_time: text("start_time")?,
            duration_minutes: int("duration_minutes")?,
            user_message_count: int("user_message_count")?,
            assistant_message_count: int("assistant_message_count")?,
            tool_counts: counts("tool_counts"),
            languages: counts("languages"),
            git_commits: int("git_commits")?,
            git_pushes: int("git_pushes")?,
            input_tokens: int("input_tokens")?,
            output_tokens: int("output_tokens")?,
            first_prompt: text("first_prompt")?,
            summary: text("summary"),
            user_interruptions: int("user_interruptions").unwrap_or(0),
            user_response_times: value
                .get("user_response_times")
                .and_then(Value::as_array)
                .map_or_else(Vec::new, |times| times.iter().filter_map(Value::as_f64).collect()),
            tool_errors: int("tool_errors").unwrap_or(0),
            tool_error_categories: counts("tool_error_categories"),
            uses_task_agent: flag("uses_task_agent"),
            uses_mcp: flag("uses_mcp"),
            uses_web_search: flag("uses_web_search"),
            uses_web_fetch: flag("uses_web_fetch"),
            lines_added: int("lines_added").unwrap_or(0),
            lines_removed: int("lines_removed").unwrap_or(0),
            files_modified: int("files_modified").unwrap_or(0),
            message_hours: value
                .get("message_hours")
                .and_then(Value::as_array)
                .map_or_else(Vec::new, |hours| hours.iter().filter_map(Value::as_f64).map(|h| h as i64).collect()),
            user_message_timestamps: value
                .get("user_message_timestamps")
                .and_then(Value::as_array)
                .map_or_else(Vec::new, |stamps| stamps.iter().filter_map(|s| s.as_str().map(str::to_string)).collect()),
            permission_mode: text("permission_mode"),
            bash_would_prompt_count: int("bash_would_prompt_count"),
            file_edit_tool_count: int("file_edit_tool_count"),
            destructive_command_count: int("destructive_command_count"),
            organization_mark: text("organization_mark"),
            retention_owner: value.get("retention_owner").cloned(),
            transcript_mtime: int("transcript_mtime"),
        })
    }
}

fn language_of(path: &str) -> Option<&'static str> {
    let name = Path::new(path).file_name()?.to_str()?;
    let dot = name.rfind('.').filter(|dot| *dot > 0)?;
    Some(match name[dot..].to_lowercase().as_str() {
        ".ts" | ".tsx" => "TypeScript",
        ".js" | ".jsx" => "JavaScript",
        ".py" => "Python",
        ".rb" => "Ruby",
        ".go" => "Go",
        ".rs" => "Rust",
        ".java" => "Java",
        ".c" | ".h" => "C",
        ".cpp" | ".cc" | ".cxx" | ".hpp" | ".hh" | ".hxx" | ".ipp" => "C++",
        ".md" => "Markdown",
        ".json" => "JSON",
        ".yaml" | ".yml" => "YAML",
        ".sh" => "Shell",
        ".css" => "CSS",
        ".html" => "HTML",
        _ => return None,
    })
}

fn error_category(content: &Value) -> &'static str {
    let Some(text) = content.as_str() else { return "Other" };
    let lower = text.to_lowercase();
    const TABLE: &[(&[&str], &str)] = &[
        (&["exit code"], "Command Failed"),
        (&["rejected", "doesn't want"], "User Rejected"),
        (&["string to replace not found", "no changes"], "Edit Failed"),
        (&["modified since read"], "File Changed"),
        (&["exceeds maximum", "too large"], "File Too Large"),
        (&["file not found", "does not exist"], "File Not Found"),
    ];
    TABLE.iter().find(|(needles, _)| needles.iter().any(|needle| lower.contains(needle))).map_or("Other", |(_, label)| label)
}

fn line_tokens(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = 0;
    for (at, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            tokens.push(&text[start..=at]);
            start = at + 1;
        }
    }
    if start < text.len() {
        tokens.push(&text[start..]);
    }
    tokens
}

fn diff_lines(old: &str, new: &str) -> (i64, i64) {
    let (a, b) = (line_tokens(old), line_tokens(new));
    let mut table = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            table[i][j] = if a[i] == b[j] { table[i + 1][j + 1] + 1 } else { table[i + 1][j].max(table[i][j + 1]) };
        }
    }
    let common = i64::from(table[0][0]);
    (b.len() as i64 - common, a.len() as i64 - common)
}

fn bash_allowed(command: &str, cwd: &Path) -> bool {
    matches!(
        crate::permissions::analyze_bash(command, cwd, &[cwd.to_path_buf()], true),
        crate::permissions::BashEffect::ReadOnly
    )
}

fn destructive(command: &str) -> bool {
    crate::bash_guards::destructive::bash_category(command).is_some()
}

fn local_hour(stamp: &str) -> Option<i64> {
    use chrono::Timelike;
    let time: chrono::DateTime<chrono::Utc> = stamp.parse().ok()?;
    Some(i64::from(time.with_timezone(&chrono::Local).hour()))
}

fn user_has_text(content: &Value) -> bool {
    match content {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(blocks) => blocks.iter().any(|block| block["type"] == "text" && block.get("text").is_some()),
        _ => false,
    }
}

fn session_meta(log: &Log) -> Meta {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut tool_counts: IndexMap<String, i64> = IndexMap::new();
    let mut languages: IndexMap<String, i64> = IndexMap::new();
    let (mut commits, mut pushes, mut input, mut output) = (0, 0, 0, 0);
    let mut response_times = Vec::new();
    let (mut errors, mut interruptions) = (0, 0);
    let mut categories: IndexMap<String, i64> = IndexMap::new();
    let (mut task, mut mcp, mut search, mut fetch) = (false, false, false, false);
    let (mut added, mut removed) = (0i64, 0i64);
    let mut modified = std::collections::HashSet::new();
    let mut hours = Vec::new();
    let mut stamps = Vec::new();
    let (mut prompts, mut edits, mut destructive_count) = (0i64, 0i64, 0i64);
    let mut last_assistant: Option<String> = None;
    let mut counted = std::collections::HashSet::new();
    let mut user_count = 0;
    let mut assistant_count = 0;
    for row in &log.messages {
        let stamp = row["timestamp"].as_str();
        let content = &row["message"]["content"];
        match row["type"].as_str() {
            Some("assistant") => {
                assistant_count += 1;
                if let Some(stamp) = stamp {
                    last_assistant = Some(stamp.to_string());
                }
                if let Some(usage) = row["message"].get("usage").filter(|usage| usage.is_object()) {
                    let id = row["message"]["id"].as_str().unwrap_or_default();
                    if counted.insert(id.to_string()) || id.is_empty() {
                        input += usage["input_tokens"].as_f64().unwrap_or(0.0) as i64;
                        output += usage["output_tokens"].as_f64().unwrap_or(0.0) as i64;
                    }
                }
                for block in items(content) {
                    if block["type"] != "tool_use" {
                        continue;
                    }
                    let Some(name) = block["name"].as_str() else { continue };
                    *tool_counts.entry(name.to_string()).or_insert(0) += 1;
                    if matches!(name, "Task" | "Agent") {
                        task = true;
                    }
                    if name.starts_with("mcp__") {
                        mcp = true;
                    }
                    search |= name == "WebSearch";
                    fetch |= name == "WebFetch";
                    let input_value = &block["input"];
                    if !input_value.is_object() {
                        continue;
                    }
                    let path = input_value["file_path"].as_str().unwrap_or_default();
                    if !path.is_empty() {
                        if let Some(language) = language_of(path) {
                            *languages.entry(language.to_string()).or_insert(0) += 1;
                        }
                        if name == "Edit" || name == "Write" {
                            modified.insert(path.to_string());
                        }
                    }
                    if matches!(name, "Edit" | "Write" | "NotebookEdit") {
                        edits += 1;
                    }
                    if name == "Edit" {
                        let (old, new) = (input_value["old_string"].as_str().unwrap_or_default(), input_value["new_string"].as_str().unwrap_or_default());
                        let (plus, minus) = diff_lines(old, new);
                        added += plus;
                        removed += minus;
                    }
                    if name == "Write" {
                        let text = input_value["content"].as_str().unwrap_or_default();
                        if !text.is_empty() {
                            added += text.matches('\n').count() as i64 + 1;
                        }
                    }
                    let command = input_value["command"].as_str().unwrap_or_default();
                    if command.contains("git commit") {
                        commits += 1;
                    }
                    if command.contains("git push") {
                        pushes += 1;
                    }
                    if name == "Bash" && !command.is_empty() && !bash_allowed(command, &cwd) {
                        prompts += 1;
                        if destructive(command) {
                            destructive_count += 1;
                        }
                    }
                }
            }
            Some("user") => {
                if user_has_text(content) {
                    user_count += 1;
                    if let Some(stamp) = stamp {
                        if let Some(hour) = local_hour(stamp) {
                            hours.push(hour);
                            stamps.push(stamp.to_string());
                        }
                    }
                    if let (Some(last), Some(stamp)) = (&last_assistant, stamp) {
                        if let (Ok(a), Ok(b)) = (last.parse::<chrono::DateTime<chrono::Utc>>(), stamp.parse::<chrono::DateTime<chrono::Utc>>()) {
                            let seconds = (b - a).num_milliseconds() as f64 / 1000.0;
                            if seconds > 2.0 && seconds < 3600.0 {
                                response_times.push(seconds);
                            }
                        }
                    }
                }
                for block in items(content) {
                    if block["type"] == "tool_result" && block.get("content").is_some() && truthy(&block["is_error"]) {
                        errors += 1;
                        *categories.entry(error_category(&block["content"]).to_string()).or_insert(0) += 1;
                    }
                }
                match content {
                    Value::String(text) if text.contains("[Request interrupted by user") => interruptions += 1,
                    Value::Array(blocks) => {
                        if blocks.iter().any(|block| block["type"] == "text" && block["text"].as_str().is_some_and(|t| t.contains("[Request interrupted by user"))) {
                            interruptions += 1;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    Meta {
        session_id: log.id.clone(),
        project_path: log.project_path.clone(),
        start_time: log.created.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        duration_minutes: round((log.modified - log.created).num_milliseconds() as f64 / 1000.0 / 60.0) as i64,
        user_message_count: user_count,
        assistant_message_count: assistant_count,
        tool_counts,
        languages,
        git_commits: commits,
        git_pushes: pushes,
        input_tokens: input,
        output_tokens: output,
        first_prompt: log.first_prompt.clone(),
        summary: log.summary.clone(),
        user_interruptions: interruptions,
        user_response_times: response_times,
        tool_errors: errors,
        tool_error_categories: categories,
        uses_task_agent: task,
        uses_mcp: mcp,
        uses_web_search: search,
        uses_web_fetch: fetch,
        lines_added: added,
        lines_removed: removed,
        files_modified: modified.len() as i64,
        message_hours: hours,
        user_message_timestamps: stamps,
        permission_mode: log.permission_mode.clone(),
        bash_would_prompt_count: Some(prompts),
        file_edit_tool_count: Some(edits),
        destructive_command_count: Some(destructive_count),
        organization_mark: Some(String::new()),
        retention_owner: None,
        transcript_mtime: None,
    }
}

fn fuller(new: &Meta, old: Option<&Meta>) -> bool {
    let Some(old) = old else { return true };
    if new.user_message_count != old.user_message_count {
        return new.user_message_count > old.user_message_count;
    }
    new.duration_minutes > old.duration_minutes
}

fn read_meta(id: &str) -> Option<Meta> {
    let text = std::fs::read_to_string(meta_dir().join(format!("{id}.json"))).ok()?;
    Meta::from_json(&serde_json::from_str(&text).ok()?)
}

fn save_meta(meta: &Meta) {
    let path = meta_dir().join(format!("{}.json", meta.session_id));
    let _ = write_private(&path, &pretty(&meta.to_json()));
}

fn valid_facets(value: &Value) -> bool {
    value.is_object()
        && value["underlying_goal"].is_string()
        && value["outcome"].is_string()
        && value["brief_summary"].is_string()
        && value["goal_categories"].is_object()
        && value["user_satisfaction_counts"].is_object()
        && value["friction_counts"].is_object()
}

fn read_facets(id: &str) -> Option<Value> {
    let path = facets_dir().join(format!("{id}.json"));
    let text = std::fs::read_to_string(&path).ok()?;
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if valid_facets(&value) => Some(value),
        _ => {
            let _ = std::fs::remove_file(path);
            None
        }
    }
}

fn save_facets(facets: &Value) {
    if let Some(id) = facets["session_id"].as_str() {
        let _ = write_private(&facets_dir().join(format!("{id}.json")), &pretty(facets));
    }
}

struct Querier {
    api: ApiClient,
    scope: RequestScope,
    safeguards: bool,
    usage: parking_lot::Mutex<Vec<(Usage, String)>>,
}

impl Querier {
    async fn ask(&self, user: String, max_tokens: u32) -> Option<String> {
        let model = self.api.model().to_string();
        let account = crate::config::global_oauth_account()
            .and_then(|record| record.get("accountUuid").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        let fingerprint = crate::prompt::billing_fingerprint(&user);
        let body = json!({
            "model": model,
            "messages": [{"role": "user", "content": [{"type": "text", "text": user}]}],
            "system": [
                {"type": "text", "text": crate::prompt::billing_header(&fingerprint, self.api.entrypoint())},
                {"type": "text", "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."},
            ],
            "tools": [],
            "metadata": {"user_id": json!({
                "device_id": crate::config::machine_id(),
                "account_uuid": account,
                "session_id": self.scope.session_id(),
            }).to_string()},
            "max_tokens": max_tokens,
            "output_config": {"effort": "medium"},
            "stream": true,
        });
        let mut betas = self.api.helper_betas(&model);
        if self.api.side_query_classifier_beta(&self.scope, self.safeguards) {
            betas.push("dangerous-tool-use-2026-09-03".into());
        }
        let response = self.api.side_query(&body, &betas, self.api.is_bearer(), None, Some(&self.scope)).await.ok()?;
        self.usage.lock().push((response.usage, response.model));
        Some(response.text)
    }
}

fn tools_prefix(names: &[String], unreadable: bool) -> String {
    let mut all: Vec<String> = names.to_vec();
    if unreadable {
        all.push(UNREADABLE.to_string());
    }
    all.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    all.dedup();
    if all.is_empty() {
        return String::new();
    }
    format!("<tools-used-before-summary>{}</tools-used-before-summary>\n", all.join(", "))
}

fn tools_used(log: &Log) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for row in log.messages.iter().filter(|row| row["type"] == "assistant") {
        for block in items(&row["message"]["content"]) {
            if block["type"] == "tool_use" {
                if let Some(name) = block["name"].as_str() {
                    names.push(name.to_string());
                }
            }
        }
    }
    names
}

fn transcript_lines(log: &Log) -> Vec<String> {
    fn strip(text: &str) -> String {
        const TAGS: [&str; 7] = [
            "bash-input",
            "bash-stdout",
            "bash-stderr",
            "bash-exit-code",
            "local-command-stdout",
            "local-command-stderr",
            "local-command-caveat",
        ];
        let mut out = text.to_string();
        for tag in TAGS {
            let open = format!("<{tag}>");
            let close = format!("</{tag}>");
            while let Some(start) = out.find(&open) {
                let end = out[start..].find(&close).map_or(out.len(), |at| start + at + close.len());
                out.replace_range(start..end, "");
            }
        }
        out.trim().to_string()
    }
    fn texts(content: &Value) -> Vec<String> {
        let blocks: Vec<&Value> = match content {
            Value::String(text) => return vec![strip(text)].into_iter().filter(|text| !text.is_empty()).collect(),
            Value::Array(blocks) => blocks.iter().filter(|block| block.is_object()).collect(),
            _ => Vec::new(),
        };
        blocks
            .into_iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .map(strip)
            .filter(|text| !text.is_empty())
            .collect()
    }
    fn typed(row: &Value) -> bool {
        let content = &row["message"]["content"];
        if content.as_array().and_then(|blocks| blocks.first()).is_some_and(|block| block["type"] == "tool_result") {
            return false;
        }
        if row["isMeta"] == true || row["isCompactSummary"] == true || row["isVisibleInTranscriptOnly"] == true {
            return false;
        }
        if row.get("origin").is_some_and(|origin| origin["kind"] != "human" && !origin.is_null()) || row["stackedExpansion"].is_object() {
            return false;
        }
        let text = first_text(content);
        let text = text.trim();
        !["<local-command-stdout>", "<local-command-stderr>", "<bash-stdout>", "<bash-stderr>", "<task-notification>", "<tick>"]
            .iter()
            .any(|tag| text.contains(tag))
    }
    let mut lines = Vec::new();
    for row in &log.messages {
        match row["type"].as_str() {
            Some("attachment") => {
                let attachment = &row["attachment"];
                if attachment["commandMode"] == "task-notification" || attachment["isMeta"] == true {
                    continue;
                }
                if let Some(prompt) = attachment["prompt"].as_str() {
                    for text in texts(&json!(prompt)) {
                        lines.push(format!("[User]: {}", cut(&text, 500)));
                    }
                }
            }
            Some("user") => {
                if row["isCompactSummary"] == true {
                    for text in texts(&row["message"]["content"]) {
                        lines.push(format!("[Summary of earlier conversation]: {}", cut(&text, 500)));
                    }
                    continue;
                }
                if !typed(row) {
                    continue;
                }
                for text in texts(&row["message"]["content"]) {
                    lines.push(format!("[User]: {}", cut(&text, 500)));
                }
            }
            Some("assistant") => {
                let content = &row["message"]["content"];
                let blocks: Vec<Value> = match content {
                    Value::String(text) => vec![json!({"type": "text", "text": text})],
                    Value::Array(blocks) => blocks.iter().filter(|block| block.is_object()).cloned().collect(),
                    _ => Vec::new(),
                };
                for block in blocks {
                    if block["type"] == "text" && block["text"].is_string() {
                        lines.push(format!("[Assistant]: {}", cut(block["text"].as_str().unwrap_or_default(), 300)));
                    } else if block["type"] == "tool_use" && block["name"].is_string() {
                        lines.push(format!("[Tool: {}]", block["name"].as_str().unwrap_or_default()));
                    }
                }
            }
            _ => {}
        }
    }
    lines
}

fn session_text(log: &Log, meta: &Meta) -> String {
    let mut lines = vec![
        format!("Session: {}", cut(&meta.session_id, 8)),
        format!("Date: {}", meta.start_time),
        format!("Project: {}", meta.project_path),
        format!("Duration: {} min", meta.duration_minutes),
        String::new(),
    ];
    lines.extend(transcript_lines(log));
    lines.join("\n")
}

fn json_span(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (end > start).then(|| &text[start..=end])
}

async fn extract_facets(querier: Arc<Querier>, log: Arc<Log>, meta: Meta) -> Option<Value> {
    let prefix = tools_prefix(&tools_used(&log), true);
    let transcript = session_text(&log, &meta);
    let prompt = format!("{prefix}{FACETS_PROMPT}{transcript}{FACETS_SCHEMA}");
    let text = querier.ask(prompt, 4096).await?;
    let span = json_span(&text)?;
    let mut facets: Value = serde_json::from_str(span).ok()?;
    if !valid_facets(&facets) {
        return None;
    }
    facets.as_object_mut()?.insert("session_id".into(), json!(log.id));
    Some(facets)
}

#[derive(Default)]
struct Totals {
    total_sessions: i64,
    sessions_with_facets: i64,
    start: String,
    end: String,
    total_messages: i64,
    total_duration_hours: f64,
    total_input_tokens: i64,
    total_output_tokens: i64,
    tool_counts: IndexMap<String, i64>,
    languages: IndexMap<String, i64>,
    git_commits: i64,
    git_pushes: i64,
    projects: IndexMap<String, i64>,
    goal_categories: IndexMap<String, i64>,
    outcomes: IndexMap<String, i64>,
    satisfaction: IndexMap<String, i64>,
    helpfulness: IndexMap<String, i64>,
    session_types: IndexMap<String, i64>,
    friction: IndexMap<String, i64>,
    success: IndexMap<String, i64>,
    total_interruptions: i64,
    total_tool_errors: i64,
    tool_error_categories: IndexMap<String, i64>,
    user_response_times: Vec<f64>,
    median_response_time: f64,
    avg_response_time: f64,
    sessions_using_task_agent: i64,
    sessions_using_mcp: i64,
    sessions_using_web_search: i64,
    sessions_using_web_fetch: i64,
    total_lines_added: i64,
    total_lines_removed: i64,
    total_files_modified: i64,
    days_active: i64,
    messages_per_day: f64,
    message_hours: Vec<i64>,
    overlap_events: i64,
    sessions_involved: i64,
    user_messages_during: i64,
    auto_sessions: i64,
    non_auto_sessions: i64,
    estimated_prompts_in_non_auto: i64,
    destructive_in_non_auto: i64,
    recent_all_auto: bool,
    total_sessions_scanned: i64,
    sessions_left_out: i64,
}

fn bump(map: &mut IndexMap<String, i64>, key: String, by: i64) {
    *map.entry(key).or_insert(0) += by;
}

fn date_part(stamp: &str) -> &str {
    stamp.split('T').next().unwrap_or("")
}

fn multi_clauding(metas: &[Meta]) -> (i64, i64, i64) {
    let mut events: Vec<(i64, String)> = Vec::new();
    for meta in metas {
        for stamp in &meta.user_message_timestamps {
            let Ok(time) = stamp.parse::<chrono::DateTime<chrono::Utc>>() else { continue };
            events.push((time.timestamp_millis(), meta.session_id.clone()));
        }
    }
    events.sort_by_key(|event| event.0);
    let mut pairs = std::collections::HashSet::new();
    let mut involved_messages = std::collections::HashSet::new();
    let mut window = 0usize;
    let mut last_of: HashMap<String, usize> = HashMap::new();
    for (index, (time, session)) in events.iter().enumerate() {
        while window < index && time - events[window].0 > 1_800_000 {
            let earlier = &events[window].1;
            if last_of.get(earlier) == Some(&window) {
                last_of.remove(earlier);
            }
            window += 1;
        }
        if let Some(&previous) = last_of.get(session) {
            for middle in previous + 1..index {
                let other = &events[middle];
                if other.1 != *session {
                    let mut pair = [session.clone(), other.1.clone()];
                    pair.sort();
                    pairs.insert(pair.join(":"));
                    involved_messages.insert(format!("{}:{}", events[previous].0, session));
                    involved_messages.insert(format!("{}:{}", other.0, other.1));
                    involved_messages.insert(format!("{}:{}", time, session));
                    break;
                }
            }
        }
        last_of.insert(session.clone(), index);
    }
    let sessions: std::collections::HashSet<&str> = pairs.iter().flat_map(|pair| pair.split(':')).filter(|id| !id.is_empty()).collect();
    (pairs.len() as i64, sessions.len() as i64, involved_messages.len() as i64)
}

fn totals(metas: &[Meta], facets: &IndexMap<String, Value>) -> Totals {
    let mut t = Totals { total_sessions: metas.len() as i64, sessions_with_facets: facets.len() as i64, ..Totals::default() };
    let mut dates: Vec<String> = Vec::new();
    let mut recent: Vec<(String, bool, i64, i64)> = Vec::new();
    for meta in metas {
        dates.push(meta.start_time.clone());
        t.total_messages += meta.user_message_count;
        t.total_duration_hours += meta.duration_minutes as f64 / 60.0;
        t.total_input_tokens += meta.input_tokens;
        t.total_output_tokens += meta.output_tokens;
        t.git_commits += meta.git_commits;
        t.git_pushes += meta.git_pushes;
        t.total_interruptions += meta.user_interruptions;
        t.total_tool_errors += meta.tool_errors;
        for (category, count) in &meta.tool_error_categories {
            bump(&mut t.tool_error_categories, category.clone(), *count);
        }
        t.user_response_times.extend(&meta.user_response_times);
        t.sessions_using_task_agent += i64::from(meta.uses_task_agent);
        t.sessions_using_mcp += i64::from(meta.uses_mcp);
        t.sessions_using_web_search += i64::from(meta.uses_web_search);
        t.sessions_using_web_fetch += i64::from(meta.uses_web_fetch);
        t.total_lines_added += meta.lines_added;
        t.total_lines_removed += meta.lines_removed;
        t.total_files_modified += meta.files_modified;
        t.message_hours.extend(&meta.message_hours);
        if let Some(prompts) = meta.bash_would_prompt_count {
            let mode = meta.permission_mode.as_deref();
            if matches!(mode, Some("auto" | "default" | "acceptEdits")) {
                let auto = mode == Some("auto");
                recent.push((
                    meta.start_time.clone(),
                    auto,
                    if auto { 0 } else { prompts + if mode == Some("default") { meta.file_edit_tool_count.unwrap_or(0) } else { 0 } },
                    if auto { 0 } else { meta.destructive_command_count.unwrap_or(0) },
                ));
            }
        }
        for (tool, count) in &meta.tool_counts {
            bump(&mut t.tool_counts, tool.clone(), *count);
        }
        for (language, count) in &meta.languages {
            bump(&mut t.languages, language.clone(), *count);
        }
        if !meta.project_path.is_empty() {
            bump(&mut t.projects, meta.project_path.clone(), 1);
        }
        if let Some(facet) = facets.get(&meta.session_id) {
            let positive = |key: &str| -> Vec<(String, i64)> {
                facet[key].as_object().map_or_else(Vec::new, |map| {
                    map.iter().filter_map(|(k, v)| v.as_f64().filter(|n| *n > 0.0).map(|n| (k.clone(), n as i64))).collect()
                })
            };
            for (key, count) in positive("goal_categories") {
                bump(&mut t.goal_categories, key, count);
            }
            bump(&mut t.outcomes, js_key(&facet["outcome"]), 1);
            for (key, count) in positive("user_satisfaction_counts") {
                bump(&mut t.satisfaction, key, count);
            }
            bump(&mut t.helpfulness, js_key(&facet["claude_helpfulness"]), 1);
            bump(&mut t.session_types, js_key(&facet["session_type"]), 1);
            for (key, count) in positive("friction_counts") {
                bump(&mut t.friction, key, count);
            }
            if facet["primary_success"] != "none" {
                bump(&mut t.success, js_key(&facet["primary_success"]), 1);
            }
        }
    }
    dates.sort();
    t.start = date_part(dates.first().map_or("", String::as_str)).to_string();
    t.end = date_part(dates.last().map_or("", String::as_str)).to_string();
    if !t.user_response_times.is_empty() {
        let mut sorted = t.user_response_times.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let middle = sorted[sorted.len() / 2];
        t.median_response_time = if middle == 0.0 { 0.0 } else { middle };
        t.avg_response_time = t.user_response_times.iter().sum::<f64>() / t.user_response_times.len() as f64;
    }
    let days: std::collections::HashSet<&str> = dates.iter().map(|stamp| date_part(stamp)).collect();
    t.days_active = days.len() as i64;
    t.messages_per_day = if t.days_active > 0 { round(t.total_messages as f64 / t.days_active as f64 * 10.0) / 10.0 } else { 0.0 };
    let (events, involved, during) = multi_clauding(metas);
    t.overlap_events = events;
    t.sessions_involved = involved;
    t.user_messages_during = during;
    recent.sort_by(|a, b| b.0.cmp(&a.0));
    recent.truncate(RECENT);
    for (_, auto, prompts, destructive) in &recent {
        if *auto {
            t.auto_sessions += 1;
        } else {
            t.non_auto_sessions += 1;
            t.estimated_prompts_in_non_auto += prompts;
            t.destructive_in_non_auto += destructive;
        }
    }
    t.recent_all_auto = recent.len() >= 3 && recent.iter().take(3).all(|entry| entry.1);
    t
}

fn js_key(value: &Value) -> String {
    match value {
        Value::Null => "undefined".to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

enum Reco {
    SwitchToAuto { prompts: i64, sessions: i64, destructive: i64 },
    RunSetup,
}

struct Gates {
    auto_available: bool,
    current_is_auto: bool,
    sandbox_auto_allow: bool,
    sees_no_dialogs: bool,
    setup_available: bool,
    has_environment: bool,
}

fn recommendation(t: &Totals, gates: &Gates) -> Option<Reco> {
    if !gates.auto_available {
        return None;
    }
    let total = t.auto_sessions + t.non_auto_sessions;
    if total < 5 {
        return None;
    }
    let share = t.auto_sessions as f64 / total as f64;
    if !(gates.current_is_auto || t.recent_all_auto || share >= 0.25) {
        if gates.sandbox_auto_allow || gates.sees_no_dialogs || gates.current_is_auto {
            return None;
        }
        if t.estimated_prompts_in_non_auto < 3 {
            return None;
        }
        return Some(Reco::SwitchToAuto {
            prompts: t.estimated_prompts_in_non_auto,
            sessions: t.non_auto_sessions,
            destructive: t.destructive_in_non_auto,
        });
    }
    if !gates.has_environment && gates.setup_available {
        return Some(Reco::RunSetup);
    }
    None
}

fn estimate(n: i64) -> i64 {
    if n < 100 {
        return n;
    }
    let unit = 10f64.powi((n as f64).log10().floor() as i32 - 1);
    ((n as f64 / unit).round() * unit) as i64
}

fn recommendation_line(reco: &Reco) -> String {
    match reco {
        Reco::SwitchToAuto { prompts, sessions, .. } => format!(
            "Tip: auto mode could have handled up to ~{} permission prompts across {} of your recent sessions \u{2014} press Shift+Tab until the mode indicator shows auto.",
            grouped(estimate(*prompts)),
            grouped(*sessions)
        ),
        Reco::RunSetup => "Tip: you already use auto mode \u{2014} run /auto-mode-setup once to teach it your environment and improve its decisions.".to_string(),
    }
}

async fn run_sections(querier: &Arc<Querier>, t: &Totals, facets: &IndexMap<String, Value>) -> Map<String, Value> {
    let summaries = facets
        .values()
        .take(50)
        .map(|f| format!("- {} ({}, {})", text_of(&f["brief_summary"]), text_of(&f["outcome"]), text_of(&f["claude_helpfulness"])))
        .collect::<Vec<_>>()
        .join("\n");
    let frictions = facets
        .values()
        .filter(|f| truthy(&f["friction_detail"]))
        .take(20)
        .map(|f| format!("- {}", text_of(&f["friction_detail"])))
        .collect::<Vec<_>>()
        .join("\n");
    let instructions = facets
        .values()
        .flat_map(|f| items(&f["user_instructions_to_claude"]).iter().cloned().collect::<Vec<_>>())
        .take(15)
        .map(|text| format!("- {}", text_of(&text)))
        .collect::<Vec<_>>()
        .join("\n");
    let top = |map: &IndexMap<String, i64>, n: usize| -> Value {
        let mut entries: Vec<(&String, &i64)> = map.iter().collect();
        entries.sort_by(|a, b| b.1.cmp(a.1));
        Value::Array(entries.into_iter().take(n).map(|(k, v)| json!([k, v])).collect())
    };
    let data = pretty(&json!({
        "sessions": t.total_sessions,
        "analyzed": t.sessions_with_facets,
        "date_range": {"start": t.start, "end": t.end},
        "messages": t.total_messages,
        "hours": round(t.total_duration_hours) as i64,
        "commits": t.git_commits,
        "top_tools": top(&t.tool_counts, 8),
        "top_goals": top(&t.goal_categories, 8),
        "outcomes": counts_json(&t.outcomes),
        "satisfaction": counts_json(&t.satisfaction),
        "friction": counts_json(&t.friction),
        "success": counts_json(&t.success),
        "languages": counts_json(&t.languages),
    })) + &format!(
        "\n\nSESSION SUMMARIES:\n{summaries}\n\nFRICTION DETAILS:\n{frictions}\n\nUSER INSTRUCTIONS TO CLAUDE:\n{}",
        if instructions.is_empty() { "None captured" } else { &instructions }
    );
    let prefix = tools_prefix(&[], true);
    let sections: Vec<Value> = serde_json::from_str(SECTIONS).unwrap_or_default();
    let mut tasks = Vec::new();
    for section in sections {
        let querier = querier.clone();
        let prompt = format!(
            "{prefix}{}\n\nDATA:\n{data}",
            section["prompt"].as_str().unwrap_or_default()
        );
        let name = section["name"].as_str().unwrap_or_default().to_string();
        let max = section["maxTokens"].as_u64().unwrap_or(8192) as u32;
        tasks.push(tokio::spawn(async move { (name, section_reply(&querier, prompt, max).await) }));
    }
    let mut out = Map::new();
    for task in tasks {
        if let Ok((name, Some(value))) = task.await {
            out.insert(name, value);
        }
    }
    let list = |value: &Value, key: &str, render: &dyn Fn(&Value) -> String| -> String {
        items(&value[key]).iter().map(render).collect::<Vec<_>>().join("\n")
    };
    let areas = list(out.get("project_areas").unwrap_or(&Value::Null), "areas", &|k| format!("- {}: {}", text_of(&k["name"]), text_of(&k["description"])));
    let wins = list(out.get("what_works").unwrap_or(&Value::Null), "impressive_workflows", &|k| format!("- {}: {}", text_of(&k["title"]), text_of(&k["description"])));
    let friction = list(out.get("friction_analysis").unwrap_or(&Value::Null), "categories", &|k| format!("- {}: {}", text_of(&k["category"]), text_of(&k["description"])));
    let features = list(out.get("suggestions").unwrap_or(&Value::Null), "features_to_try", &|k| format!("- {}: {}", text_of(&k["feature"]), text_of(&k["one_liner"])));
    let patterns = list(out.get("suggestions").unwrap_or(&Value::Null), "usage_patterns", &|k| format!("- {}: {}", text_of(&k["title"]), text_of(&k["suggestion"])));
    let horizon = list(out.get("on_the_horizon").unwrap_or(&Value::Null), "opportunities", &|k| format!("- {}: {}", text_of(&k["title"]), text_of(&k["whats_possible"])));
    let parts: Vec<Value> = serde_json::from_str(GLANCE).unwrap_or_default();
    let mut glance = String::new();
    for part in &parts {
        match part {
            Value::String(text) => glance.push_str(text),
            slot => match slot["slot"].as_str() {
                Some("DATA") => glance.push_str(&data),
                Some("AREAS") => glance.push_str(&areas),
                Some("WINS") => glance.push_str(&wins),
                Some("FRICTION") => glance.push_str(&friction),
                Some("FEATURES") => glance.push_str(&features),
                Some("PATTERNS") => glance.push_str(&patterns),
                Some("HORIZON") => glance.push_str(&horizon),
                _ => {}
            },
        }
    }
    let prompt = format!("{prefix}{glance}\n\nDATA:\n");
    if let Some(value) = section_reply(querier, prompt, 8192).await {
        out.insert("at_a_glance".into(), value);
    }
    out
}

async fn section_reply(querier: &Arc<Querier>, prompt: String, max_tokens: u32) -> Option<Value> {
    let text = querier.ask(prompt, max_tokens).await?;
    serde_json::from_str(json_span(&text)?).ok()
}

const LABELS: &[(&str, &str)] = &[
    ("debug_investigate", "Debug/Investigate"),
    ("implement_feature", "Implement Feature"),
    ("fix_bug", "Fix Bug"),
    ("write_script_tool", "Write Script/Tool"),
    ("refactor_code", "Refactor Code"),
    ("configure_system", "Configure System"),
    ("create_pr_commit", "Create PR/Commit"),
    ("analyze_data", "Analyze Data"),
    ("understand_codebase", "Understand Codebase"),
    ("write_tests", "Write Tests"),
    ("write_docs", "Write Docs"),
    ("deploy_infra", "Deploy/Infra"),
    ("warmup_minimal", "Cache Warmup"),
    ("fast_accurate_search", "Fast/Accurate Search"),
    ("correct_code_edits", "Correct Code Edits"),
    ("good_explanations", "Good Explanations"),
    ("proactive_help", "Proactive Help"),
    ("multi_file_changes", "Multi-file Changes"),
    ("handled_complexity", "Multi-file Changes"),
    ("good_debugging", "Good Debugging"),
    ("misunderstood_request", "Misunderstood Request"),
    ("wrong_approach", "Wrong Approach"),
    ("buggy_code", "Buggy Code"),
    ("user_rejected_action", "User Rejected Action"),
    ("claude_got_blocked", "Claude Got Blocked"),
    ("user_stopped_early", "User Stopped Early"),
    ("wrong_file_or_location", "Wrong File/Location"),
    ("excessive_changes", "Excessive Changes"),
    ("slow_or_verbose", "Slow/Verbose"),
    ("tool_failed", "Tool Failed"),
    ("user_unclear", "User Unclear"),
    ("external_issue", "External Issue"),
    ("frustrated", "Frustrated"),
    ("dissatisfied", "Dissatisfied"),
    ("likely_satisfied", "Likely Satisfied"),
    ("satisfied", "Satisfied"),
    ("happy", "Happy"),
    ("unsure", "Unsure"),
    ("neutral", "Neutral"),
    ("delighted", "Delighted"),
    ("single_task", "Single Task"),
    ("multi_task", "Multi Task"),
    ("iterative_refinement", "Iterative Refinement"),
    ("exploration", "Exploration"),
    ("quick_question", "Quick Question"),
    ("fully_achieved", "Fully Achieved"),
    ("mostly_achieved", "Mostly Achieved"),
    ("partially_achieved", "Partially Achieved"),
    ("not_achieved", "Not Achieved"),
    ("unclear_from_transcript", "Unclear"),
    ("unhelpful", "Unhelpful"),
    ("slightly_helpful", "Slightly Helpful"),
    ("moderately_helpful", "Moderately Helpful"),
    ("very_helpful", "Very Helpful"),
    ("essential", "Essential"),
];

const SATISFACTION_ORDER: &[&str] = &["frustrated", "dissatisfied", "likely_satisfied", "satisfied", "happy", "unsure"];
const OUTCOME_ORDER: &[&str] = &["not_achieved", "partially_achieved", "mostly_achieved", "fully_achieved", "unclear_from_transcript"];

fn bars(map: &IndexMap<String, i64>, color: &str, order: Option<&[&str]>) -> String {
    let entries: Vec<(String, i64)> = match order {
        Some(order) => order.iter().filter_map(|key| map.get(*key).filter(|n| **n > 0).map(|n| ((*key).to_string(), *n))).collect(),
        None => {
            let mut all: Vec<(String, i64)> = map.iter().map(|(k, v)| (k.clone(), *v)).collect();
            all.sort_by(|a, b| b.1.cmp(&a.1));
            all.truncate(6);
            all
        }
    };
    if entries.is_empty() {
        return "<p class=\"empty\">No data</p>".to_string();
    }
    let max = entries.iter().map(|entry| entry.1).max().unwrap_or(1) as f64;
    entries
        .iter()
        .map(|(key, count)| {
            let width = *count as f64 / max * 100.0;
            let label = LABELS.iter().find(|(name, _)| name == key).map_or_else(|| capitalized(&key.replace('_', " ")), |(_, label)| (*label).to_string());
            format!(
                "<div class=\"bar-row\">\n        <div class=\"bar-label\">{}</div>\n        <div class=\"bar-track\"><div class=\"bar-fill\" style=\"width:{}%;background:{color}\"></div></div>\n        <div class=\"bar-value\">{count}</div>\n      </div>",
                esc(&label),
                js_number(width)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn capitalized(text: &str) -> String {
    let mut out = String::new();
    let mut previous_word = false;
    for ch in text.chars() {
        let word = ch.is_ascii_alphanumeric() || ch == '_';
        if word && !previous_word {
            out.extend(ch.to_uppercase());
        } else {
            out.push(ch);
        }
        previous_word = word;
    }
    out
}

fn js_number(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e21 {
        return format!("{}", x as i64);
    }
    let mut text = format!("{x}");
    if text.contains('e') {
        text = format!("{x:?}");
    }
    text
}

fn response_chart(times: &[f64]) -> String {
    if times.is_empty() {
        return "<p class=\"empty\">No response time data</p>".to_string();
    }
    let labels = ["2-10s", "10-30s", "30s-1m", "1-2m", "2-5m", "5-15m", ">15m"];
    let mut counts = [0i64; 7];
    for time in times {
        let bucket = match *time {
            t if t < 10.0 => 0,
            t if t < 30.0 => 1,
            t if t < 60.0 => 2,
            t if t < 120.0 => 3,
            t if t < 300.0 => 4,
            t if t < 900.0 => 5,
            _ => 6,
        };
        counts[bucket] += 1;
    }
    let max = *counts.iter().max().unwrap_or(&1) as f64;
    labels
        .iter()
        .zip(counts)
        .map(|(label, count)| {
            format!(
                "<div class=\"bar-row\">\n        <div class=\"bar-label\">{label}</div>\n        <div class=\"bar-track\"><div class=\"bar-fill\" style=\"width:{}%;background:#6366f1\"></div></div>\n        <div class=\"bar-value\">{count}</div>\n      </div>",
                js_number(count as f64 / max * 100.0)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn hour_chart(hours: &[i64]) -> String {
    if hours.is_empty() {
        return "<p class=\"empty\">No time data</p>".to_string();
    }
    let periods: [(&str, std::ops::Range<i64>); 4] = [
        ("Morning (6-12)", 6..12),
        ("Afternoon (12-18)", 12..18),
        ("Evening (18-24)", 18..24),
        ("Night (0-6)", 0..6),
    ];
    let counts: Vec<(&str, i64)> = periods.iter().map(|(label, range)| (*label, hours.iter().filter(|h| range.contains(*h)).count() as i64)).collect();
    let max = counts.iter().map(|entry| entry.1).max().unwrap_or(0).max(1) as f64;
    counts
        .iter()
        .map(|(label, count)| {
            format!(
                "\n      <div class=\"bar-row\">\n        <div class=\"bar-label\">{label}</div>\n        <div class=\"bar-track\"><div class=\"bar-fill\" style=\"width:{}%;background:#8b5cf6\"></div></div>\n        <div class=\"bar-value\">{count}</div>\n      </div>",
                js_number(*count as f64 / max * 100.0)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn paragraphs(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    text.split("\n\n")
        .map(|block| {
            let mut html = bold(&esc(block));
            html = html.split('\n').map(|line| line.strip_prefix("- ").map_or_else(|| line.to_string(), |rest| format!("\u{2022} {rest}"))).collect::<Vec<_>>().join("\n");
            format!("<p>{}</p>", html.replace('\n', "<br>"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn s(value: &Value) -> String {
    esc(&text_of(value))
}

fn s_or(value: &Value, fallback: &str) -> String {
    if truthy(value) { esc(&text_of(value)) } else { esc(fallback) }
}

fn render_report(t: &Totals, insights: &Map<String, Value>, reco: Option<&Reco>) -> String {
    let get = |key: &str| insights.get(key).unwrap_or(&Value::Null);
    let glance_data = get("at_a_glance");
    let glance = if truthy(glance_data) {
        let line = |key: &str, label: &str, anchor: &str, link: &str| -> String {
            if truthy(&glance_data[key]) {
                format!(
                    "<div class=\"glance-section\"><strong>{label}</strong> {} <a href=\"#{anchor}\" class=\"see-more\">{link} \u{2192}</a></div>",
                    bold(&esc(&text_of(&glance_data[key])))
                )
            } else {
                String::new()
            }
        };
        format!(
            "\n    <div class=\"at-a-glance\">\n      <div class=\"glance-title\">At a Glance</div>\n      <div class=\"glance-sections\">\n        {}\n        {}\n        {}\n        {}\n      </div>\n    </div>\n    ",
            line("whats_working", "What's working:", "section-wins", "Impressive Things You Did"),
            line("whats_hindering", "What's hindering you:", "section-friction", "Where Things Go Wrong"),
            line("quick_wins", "Quick wins to try:", "section-features", "Features to Try"),
            line("ambitious_workflows", "Ambitious workflows:", "section-horizon", "On the Horizon"),
        )
    } else {
        String::new()
    };
    let auto_card = match reco {
        None => String::new(),
        Some(Reco::SwitchToAuto { prompts, sessions, destructive }) => {
            let note = if *destructive > 0 {
                format!(
                    "\n      <div class=\"auto-mode-note\">It stays careful: {} of those commands looked potentially destructive (force-deletes, history rewrites, and the like) \u{2014} auto mode reviews actions like these instead of waving them through.</div>",
                    grouped(*destructive)
                )
            } else {
                String::new()
            };
            format!(
                "\n    <div class=\"auto-mode-card\" id=\"section-auto-mode\">\n      <div class=\"auto-mode-title\">Auto mode could have handled up to ~{} permission prompts for you</div>\n      <div class=\"auto-mode-desc\">Across {} recent sessions, roughly that many tool calls fell outside Claude Code's always-safe set \u{2014} each one a potential \"can I run this?\" interruption. Auto mode approves routine actions automatically and only checks in on risky ones. Press <code>Shift+Tab</code> in any session until the mode indicator shows auto.</div>{note}\n      <div class=\"auto-mode-fineprint\">Estimated from your local session history; the actual number depends on your allowlist rules.</div>\n    </div>\n    ",
                grouped(estimate(*prompts)),
                grouped(*sessions)
            )
        }
        Some(Reco::RunSetup) => "\n    <div class=\"auto-mode-card\" id=\"section-auto-mode\">\n      <div class=\"auto-mode-title\">Make auto mode smarter: run /auto-mode-setup</div>\n      <div class=\"auto-mode-desc\">You already use auto mode, but it doesn't know your environment yet. <code>/auto-mode-setup</code> spends a few minutes mapping your repos, trusted services, and routine commands, then writes the result to your settings \u{2014} auto mode's decisions get noticeably better. One approval at the end, and you can re-run it anytime.</div>\n    </div>\n    ".to_string(),
    };
    let areas = items(&get("project_areas")["areas"]);
    let work = if areas.is_empty() {
        String::new()
    } else {
        let cards = areas
            .iter()
            .map(|area| {
                let count = text_of(&area["session_count"]);
                let number = count.trim().parse::<f64>().unwrap_or(f64::NAN);
                format!(
                    "\n        <div class=\"project-area\">\n          <div class=\"area-header\">\n            <span class=\"area-name\">{}</span>\n            <span class=\"area-count\">~{} {}</span>\n          </div>\n          <div class=\"area-desc\">{}</div>\n        </div>\n      ",
                    s(&area["name"]),
                    esc(&count),
                    plural(number, "session"),
                    s(&area["description"])
                )
            })
            .collect::<String>();
        format!("\n    <h2 id=\"section-work\">What You Work On</h2>\n    <div class=\"project-areas\">\n      {cards}\n    </div>\n    ")
    };
    let style = get("interaction_style");
    let usage = if truthy(&style["narrative"]) {
        let key = if truthy(&style["key_pattern"]) {
            format!("<div class=\"key-insight\"><strong>Key pattern:</strong> {}</div>", s(&style["key_pattern"]))
        } else {
            String::new()
        };
        format!(
            "\n    <h2 id=\"section-usage\">How You Use Claude Code</h2>\n    <div class=\"narrative\">\n      {}\n      {key}\n    </div>\n    ",
            paragraphs(&text_of(&style["narrative"]))
        )
    } else {
        String::new()
    };
    let works = get("what_works");
    let wins = if !items(&works["impressive_workflows"]).is_empty() {
        let intro = if truthy(&works["intro"]) { format!("<p class=\"section-intro\">{}</p>", s(&works["intro"])) } else { String::new() };
        let cards = items(&works["impressive_workflows"])
            .iter()
            .map(|win| {
                format!(
                    "\n        <div class=\"big-win\">\n          <div class=\"big-win-title\">{}</div>\n          <div class=\"big-win-desc\">{}</div>\n        </div>\n      ",
                    s(&win["title"]),
                    s(&win["description"])
                )
            })
            .collect::<String>();
        format!("\n    <h2 id=\"section-wins\">Impressive Things You Did</h2>\n    {intro}\n    <div class=\"big-wins\">\n      {cards}\n    </div>\n    ")
    } else {
        String::new()
    };
    let analysis = get("friction_analysis");
    let friction = if !items(&analysis["categories"]).is_empty() {
        let intro = if truthy(&analysis["intro"]) { format!("<p class=\"section-intro\">{}</p>", s(&analysis["intro"])) } else { String::new() };
        let cards = items(&analysis["categories"])
            .iter()
            .map(|category| {
                let examples = if truthy(&category["examples"]) {
                    format!(
                        "<ul class=\"friction-examples\">{}</ul>",
                        items(&category["examples"]).iter().map(|example| format!("<li>{}</li>", s(example))).collect::<String>()
                    )
                } else {
                    String::new()
                };
                format!(
                    "\n        <div class=\"friction-category\">\n          <div class=\"friction-title\">{}</div>\n          <div class=\"friction-desc\">{}</div>\n          {examples}\n        </div>\n      ",
                    s_or(&category["category"], ""),
                    s_or(&category["description"], "")
                )
            })
            .collect::<String>();
        format!("\n    <h2 id=\"section-friction\">Where Things Go Wrong</h2>\n    {intro}\n    <div class=\"friction-categories\">\n      {cards}\n    </div>\n    ")
    } else {
        String::new()
    };
    let suggestions = get("suggestions");
    let features = if truthy(suggestions) { render_suggestions(suggestions) } else { String::new() };
    let horizon_data = get("on_the_horizon");
    let horizon = if !items(&horizon_data["opportunities"]).is_empty() {
        let intro = if truthy(&horizon_data["intro"]) { format!("<p class=\"section-intro\">{}</p>", s(&horizon_data["intro"])) } else { String::new() };
        let cards = items(&horizon_data["opportunities"])
            .iter()
            .map(|card| {
                let tip = if truthy(&card["how_to_try"]) {
                    format!("<div class=\"horizon-tip\"><strong>Getting started:</strong> {}</div>", s(&card["how_to_try"]))
                } else {
                    String::new()
                };
                let prompt = if truthy(&card["copyable_prompt"]) {
                    format!(
                        "<div class=\"pattern-prompt\"><div class=\"prompt-label\">Paste into Claude Code:</div><code>{}</code><button class=\"copy-btn\" onclick=\"copyText(this)\">Copy</button></div>",
                        s(&card["copyable_prompt"])
                    )
                } else {
                    String::new()
                };
                format!(
                    "\n        <div class=\"horizon-card\">\n          <div class=\"horizon-title\">{}</div>\n          <div class=\"horizon-possible\">{}</div>\n          {tip}\n          {prompt}\n        </div>\n      ",
                    s_or(&card["title"], ""),
                    s_or(&card["whats_possible"], "")
                )
            })
            .collect::<String>();
        format!("\n    <h2 id=\"section-horizon\">On the Horizon</h2>\n    {intro}\n    <div class=\"horizon-section\">\n      {cards}\n    </div>\n    ")
    } else {
        String::new()
    };
    let ending = get("fun_ending");
    let fun = if truthy(&ending["headline"]) {
        let detail = if truthy(&ending["detail"]) { format!("<div class=\"fun-detail\">{}</div>", s(&ending["detail"])) } else { String::new() };
        format!("\n    <div class=\"fun-ending\">\n      <div class=\"fun-headline\">\"{}\"</div>\n      {detail}\n    </div>\n    ", s(&ending["headline"]))
    } else {
        String::new()
    };
    let multi = if t.overlap_events == 0 {
        "\n        <p style=\"font-size: 14px; color: #64748b; padding: 8px 0;\">\n          No parallel session usage detected. You typically work with one Claude Code session at a time.\n        </p>\n      ".to_string()
    } else {
        let share = if t.total_messages > 0 { round(100.0 * t.user_messages_during as f64 / t.total_messages as f64) as i64 } else { 0 };
        format!(
            "\n        <div style=\"display: flex; gap: 24px; margin: 12px 0;\">\n          <div style=\"text-align: center;\">\n            <div style=\"font-size: 24px; font-weight: 700; color: #7c3aed;\">{}</div>\n            <div style=\"font-size: 11px; color: #64748b; text-transform: uppercase;\">Overlap Events</div>\n          </div>\n          <div style=\"text-align: center;\">\n            <div style=\"font-size: 24px; font-weight: 700; color: #7c3aed;\">{}</div>\n            <div style=\"font-size: 11px; color: #64748b; text-transform: uppercase;\">Sessions Involved</div>\n          </div>\n          <div style=\"text-align: center;\">\n            <div style=\"font-size: 24px; font-weight: 700; color: #7c3aed;\">{share}%</div>\n            <div style=\"font-size: 11px; color: #64748b; text-transform: uppercase;\">Of Messages</div>\n          </div>\n        </div>\n        <p style=\"font-size: 13px; color: #475569; margin-top: 12px;\">\n          You run multiple Claude Code sessions simultaneously. Multi-clauding is detected when sessions\n          overlap in time, suggesting parallel workflows.\n        </p>\n      ",
            t.overlap_events, t.sessions_involved
        )
    };
    let scanned = if t.total_sessions_scanned > 0 && t.total_sessions_scanned > t.total_sessions {
        format!(" ({} total)", grouped(t.total_sessions_scanned))
    } else {
        String::new()
    };
    let errors = if t.tool_error_categories.is_empty() {
        "<p class=\"empty\">No tool errors</p>".to_string()
    } else {
        bars(&t.tool_error_categories, "#dc2626", None)
    };
    let exprs: Vec<String> = vec![
        grouped(t.total_messages),
        t.total_sessions.to_string(),
        plural(t.total_sessions as f64, "session"),
        scanned,
        esc(&t.start),
        esc(&t.end),
        glance,
        auto_card,
        grouped(t.total_messages),
        grouped(t.total_lines_added),
        grouped(t.total_lines_removed),
        t.total_files_modified.to_string(),
        t.days_active.to_string(),
        js_number(t.messages_per_day),
        work,
        bars(&t.goal_categories, "#2563eb", None),
        bars(&t.tool_counts, "#0891b2", None),
        bars(&t.languages, "#10b981", None),
        bars(&t.session_types, "#8b5cf6", None),
        usage,
        response_chart(&t.user_response_times),
        fixed1(t.median_response_time),
        fixed1(t.avg_response_time),
        multi,
        hour_chart(&t.message_hours),
        errors,
        wins,
        bars(&t.success, "#16a34a", None),
        bars(&t.outcomes, "#8b5cf6", Some(OUTCOME_ORDER)),
        friction,
        bars(&t.friction, "#dc2626", None),
        bars(&t.satisfaction, "#eab308", Some(SATISFACTION_ORDER)),
        features,
        horizon,
        fun,
        String::new(),
    ];
    let parts: Vec<Option<String>> = serde_json::from_str(REPORT_PARTS).unwrap_or_default();
    let mut html = String::new();
    let mut next = exprs.into_iter();
    for part in parts {
        match part {
            Some(text) => html.push_str(&text),
            None => html.push_str(&next.next().unwrap_or_default()),
        }
    }
    html
}

fn render_suggestions(value: &Value) -> String {
    let mut out = String::from("\n    ");
    let additions = items(&value["claude_md_additions"]);
    if !additions.is_empty() {
        let rows = additions
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let scaffold = if truthy(&item["prompt_scaffold"]) {
                    s(&item["prompt_scaffold"])
                } else if truthy(&item["where"]) {
                    s(&item["where"])
                } else {
                    "Add to CLAUDE.md".to_string()
                };
                format!(
                    "\n        <div class=\"claude-md-item\">\n          <input type=\"checkbox\" id=\"cmd-{index}\" class=\"cmd-checkbox\" checked data-text=\"{scaffold}\\n\\n{}\">\n          <label for=\"cmd-{index}\">\n            <code class=\"cmd-code\">{}</code>\n            <button class=\"copy-btn\" onclick=\"copyCmdItem({index})\">Copy</button>\n          </label>\n          <div class=\"cmd-why\">{}</div>\n        </div>\n      ",
                    s(&item["addition"]),
                    s(&item["addition"]),
                    s(&item["why"])
                )
            })
            .collect::<String>();
        out.push_str(&format!(
            "\n    <h2 id=\"section-features\">Existing CC Features to Try</h2>\n    <div class=\"claude-md-section\">\n      <h3>Suggested CLAUDE.md Additions</h3>\n      <p style=\"font-size: 12px; color: #64748b; margin-bottom: 12px;\">Just copy this into Claude Code to add it to your CLAUDE.md.</p>\n      <div class=\"claude-md-actions\">\n        <button class=\"copy-all-btn\" onclick=\"copyAllCheckedClaudeMd()\">Copy All Checked</button>\n      </div>\n      {rows}\n    </div>\n    "
        ));
    }
    out.push_str("\n    ");
    let features = items(&value["features_to_try"]);
    if !features.is_empty() {
        let cards = features
            .iter()
            .map(|feature| {
                let example = if truthy(&feature["example_code"]) {
                    format!(
                        "\n          <div class=\"feature-examples\">\n            <div class=\"feature-example\">\n              <div class=\"example-code-row\">\n                <code class=\"example-code\">{}</code>\n                <button class=\"copy-btn\" onclick=\"copyText(this)\">Copy</button>\n              </div>\n            </div>\n          </div>\n          ",
                        s(&feature["example_code"])
                    )
                } else {
                    String::new()
                };
                format!(
                    "\n        <div class=\"feature-card\">\n          <div class=\"feature-title\">{}</div>\n          <div class=\"feature-oneliner\">{}</div>\n          <div class=\"feature-why\"><strong>Why for you:</strong> {}</div>\n          {example}\n        </div>\n      ",
                    s_or(&feature["feature"], ""),
                    s_or(&feature["one_liner"], ""),
                    s_or(&feature["why_for_you"], "")
                )
            })
            .collect::<String>();
        out.push_str(&format!(
            "\n    <p style=\"font-size: 13px; color: #64748b; margin-bottom: 12px;\">Just copy this into Claude Code and it'll set it up for you.</p>\n    <div class=\"features-section\">\n      {cards}\n    </div>\n    "
        ));
    }
    out.push_str("\n    ");
    let patterns = items(&value["usage_patterns"]);
    if !patterns.is_empty() {
        let cards = patterns
            .iter()
            .map(|pattern| {
                let detail = if truthy(&pattern["detail"]) { format!("<div class=\"pattern-detail\">{}</div>", s(&pattern["detail"])) } else { String::new() };
                let prompt = if truthy(&pattern["copyable_prompt"]) {
                    format!(
                        "\n          <div class=\"copyable-prompt-section\">\n            <div class=\"prompt-label\">Paste into Claude Code:</div>\n            <div class=\"copyable-prompt-row\">\n              <code class=\"copyable-prompt\">{}</code>\n              <button class=\"copy-btn\" onclick=\"copyText(this)\">Copy</button>\n            </div>\n          </div>\n          ",
                        s(&pattern["copyable_prompt"])
                    )
                } else {
                    String::new()
                };
                format!(
                    "\n        <div class=\"pattern-card\">\n          <div class=\"pattern-title\">{}</div>\n          <div class=\"pattern-summary\">{}</div>\n          {detail}\n          {prompt}\n        </div>\n      ",
                    s_or(&pattern["title"], ""),
                    s_or(&pattern["suggestion"], "")
                )
            })
            .collect::<String>();
        out.push_str(&format!(
            "\n    <h2 id=\"section-patterns\">New Ways to Use Claude Code</h2>\n    <p style=\"font-size: 13px; color: #64748b; margin-bottom: 12px;\">Just copy this into Claude Code and it'll walk you through it.</p>\n    <div class=\"patterns-section\">\n      {cards}\n    </div>\n    "
        ));
    }
    out.push_str("\n    ");
    out
}

struct Analysis {
    insights: Map<String, Value>,
    html_path: PathBuf,
    totals: Totals,
    reco: Option<Reco>,
}

pub struct PermissionGates {
    pub mode: String,
    pub model: String,
}

fn gates(input: &PermissionGates) -> Gates {
    let settings = crate::config::skills_settings(&std::env::current_dir().unwrap_or_default());
    let disabled = settings
        .get("permissions")
        .and_then(|permissions| permissions.get("disableAutoMode"))
        .and_then(Value::as_str)
        == Some("disable");
    Gates {
        auto_available: crate::model::supports_auto_mode(&input.model) && !disabled,
        current_is_auto: input.mode == "auto",
        sandbox_auto_allow: crate::sandbox::Policy::session().active(),
        sees_no_dialogs: matches!(input.mode.as_str(), "bypassPermissions" | "dontAsk"),
        setup_available: !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE"),
        has_environment: settings
            .get("autoMode")
            .and_then(|auto| auto.get("environment"))
            .and_then(Value::as_array)
            .is_some_and(|environment| !environment.is_empty()),
    }
}

async fn analyze(querier: Arc<Querier>, permissions: &PermissionGates) -> Analysis {
    let listed = list_sessions();
    let scanned = listed.len() as i64;
    let mut metas: Vec<Meta> = Vec::new();
    let mut logs: HashMap<String, Arc<Log>> = HashMap::new();
    let mut to_parse: Vec<(usize, Option<Meta>)> = Vec::new();
    let (mut fresh, mut stale) = (0, 0);
    let mut offset = 0;
    for chunk in listed.chunks(CHUNK) {
        for (index, session) in chunk.iter().enumerate() {
            let cached = read_meta(&session.id);
            let position = offset + index;
            let usable_estimate = cached.as_ref().is_some_and(|meta| meta.bash_would_prompt_count.is_some()) || position >= ESTIMATE_WINDOW;
            let marked = cached.as_ref().is_some_and(|meta| meta.organization_mark.is_some());
            match cached {
                Some(meta) if usable_estimate && marked && meta.transcript_mtime.is_none_or(|mtime| mtime >= session.mtime) => metas.push(meta),
                None => {
                    if fresh < PARSE_LIMIT {
                        to_parse.push((position, None));
                        fresh += 1;
                    }
                }
                Some(meta) => {
                    if stale < PARSE_LIMIT {
                        to_parse.push((position, Some(meta)));
                        stale += 1;
                    } else {
                        metas.push(meta);
                    }
                }
            }
        }
        offset += chunk.len();
    }
    for batch in to_parse.chunks(PARSE_BATCH) {
        let mut best: IndexMap<String, Meta> = IndexMap::new();
        for (position, cached) in batch {
            let session = &listed[*position];
            let log = load_log(session);
            let mut produced = false;
            if let Some(log) = log {
                let skip = log.messages.iter().take(5).any(|row| {
                    row["type"] == "user"
                        && row["message"]["content"].as_str().is_some_and(|text| text.contains("RESPOND WITH ONLY A VALID JSON OBJECT") || text.contains("record_facets"))
                });
                if !skip {
                    let mut meta = session_meta(&log);
                    meta.transcript_mtime = Some(session.mtime);
                    if fuller(&meta, best.get(&meta.session_id)) {
                        best.insert(meta.session_id.clone(), meta.clone());
                    }
                    metas.push(meta);
                    logs.insert(log.id.clone(), Arc::new(log));
                    produced = true;
                }
            }
            if !produced {
                if let Some(cached) = cached {
                    metas.push(cached.clone());
                }
            }
        }
        for meta in best.values() {
            save_meta(meta);
        }
    }
    let mut unique: IndexMap<String, Meta> = IndexMap::new();
    for meta in metas {
        if fuller(&meta, unique.get(&meta.session_id)) {
            unique.insert(meta.session_id.clone(), meta);
        }
    }
    let mut metas: Vec<Meta> = unique.into_values().collect();
    metas.sort_by(|a, b| b.start_time.cmp(&a.start_time));
    let qualifying: Vec<Meta> = metas.into_iter().filter(|meta| meta.user_message_count >= 2 && meta.duration_minutes >= 1).collect();
    let mut facets: IndexMap<String, Value> = IndexMap::new();
    let mut queue: Vec<(Arc<Log>, Meta)> = Vec::new();
    for meta in &qualifying {
        if let Some(cached) = read_facets(&meta.session_id) {
            facets.insert(meta.session_id.clone(), cached);
        } else if let Some(log) = logs.get(&meta.session_id) {
            if queue.len() < FACET_LIMIT {
                queue.push((log.clone(), meta.clone()));
            }
        }
    }
    for batch in queue.chunks(FACET_BATCH) {
        let mut tasks = Vec::new();
        for (log, meta) in batch {
            tasks.push(tokio::spawn(extract_facets(querier.clone(), log.clone(), meta.clone())));
        }
        let mut fresh_facets = Vec::new();
        for (task, (_, meta)) in tasks.into_iter().zip(batch) {
            if let Ok(Some(found)) = task.await {
                facets.insert(meta.session_id.clone(), found.clone());
                fresh_facets.push(found);
            }
        }
        for found in &fresh_facets {
            save_facets(found);
        }
    }
    let warmup = |id: &str| {
        facets.get(id).is_some_and(|facet| {
            let keys: Vec<&String> = facet["goal_categories"].as_object().map_or_else(Vec::new, |map| {
                map.iter().filter(|(_, count)| count.as_f64().unwrap_or(0.0) > 0.0).map(|(key, _)| key).collect()
            });
            keys.len() == 1 && keys[0] == "warmup_minimal"
        })
    };
    let kept: Vec<Meta> = qualifying.iter().filter(|meta| !warmup(&meta.session_id)).cloned().collect();
    let usable: IndexMap<String, Value> = facets.iter().filter(|(id, _)| !warmup(id)).map(|(id, facet)| (id.clone(), facet.clone())).collect();
    let mut total = totals(&kept, &usable);
    total.total_sessions_scanned = scanned;
    let insights = if kept.is_empty() { Map::new() } else { run_sections(&querier, &total, &facets).await };
    let reco = recommendation(&total, &gates(permissions));
    let mut html_path = PathBuf::new();
    if !kept.is_empty() {
        let html = render_report(&total, &insights, reco.as_ref());
        let now = chrono::Local::now();
        html_path = usage_dir().join(format!("report-{}.html", now.format("%Y-%m-%d-%H%M%S")));
        let _ = write_private(&html_path, &html);
        let _ = write_private(&usage_dir().join("report.html"), &html);
    }
    Analysis { insights, html_path, totals: total, reco }
}

pub async fn prompt(
    api: &ApiClient,
    scope: &RequestScope,
    safeguards: bool,
    permissions: &PermissionGates,
    add_usage: &(dyn Fn(&Usage, &str) + Sync),
) -> String {
    let querier = Arc::new(Querier { api: api.clone(), scope: scope.clone(), safeguards, usage: parking_lot::Mutex::new(Vec::new()) });
    let analysis = analyze(querier.clone(), permissions).await;
    for (usage, model) in querier.usage.lock().iter() {
        add_usage(usage, model);
    }
    let t = &analysis.totals;
    if t.total_sessions == 0 {
        let scanned = t.total_sessions_scanned;
        return format!(
            "The user just ran /insights, but no session qualified for analysis, so there is no report to share.\n\nRespond with exactly the following, and nothing else. Do not add, omit, or reword any line:\n\nThere's nothing to report yet ({} {} found).\n/insights needs a session with at least two of your messages, lasting about a minute or more.",
            grouped(scanned),
            plural(scanned as f64, "session")
        );
    }
    let path = analysis.html_path.display().to_string();
    let url = crate::lsp::uri::path_to_file_url(&path);
    let counts = if t.total_sessions_scanned > t.total_sessions {
        format!("{} sessions total \u{b7} {} analyzed", grouped(t.total_sessions_scanned), t.total_sessions)
    } else {
        format!("{} {}", t.total_sessions, plural(t.total_sessions as f64, "session"))
    };
    let summary_line = [
        counts,
        format!("{} messages", grouped(t.total_messages)),
        format!("{}h", round(t.total_duration_hours) as i64),
        format!("{} {}", t.git_commits, plural(t.git_commits as f64, "commit")),
    ]
    .join(" \u{b7} ");
    let glance = analysis.insights.get("at_a_glance").filter(|value| truthy(value));
    let summary = match glance {
        Some(glance) => {
            let line = |key: &str, label: &str, link: &str| {
                if truthy(&glance[key]) { format!("**{label}** {} See _{link}_.", text_of(&glance[key])) } else { String::new() }
            };
            format!(
                "## At a Glance\n\n{}\n\n{}\n\n{}\n\n{}",
                line("whats_working", "What's working:", "Impressive Things You Did"),
                line("whats_hindering", "What's hindering you:", "Where Things Go Wrong"),
                line("quick_wins", "Quick wins to try:", "Features to Try"),
                line("ambitious_workflows", "Ambitious workflows:", "On the Horizon"),
            )
        }
        None => "_No insights generated_".to_string(),
    };
    let header = format!("# Claude Code Insights\n\n{summary_line}\n{} to {}\n\n", t.start, t.end);
    let json = pretty(&Value::Object(analysis.insights.clone()));
    let facets_line = format!("\nFacets directory: {}", facets_dir().display());
    let recommendation = analysis.reco.as_ref().map(|reco| format!("\n{}\n", recommendation_line(reco))).unwrap_or_default();
    format!(
        "The user just ran /insights to generate a usage report analyzing their Claude Code sessions.\n\nHere is the full insights data:\n{json}\n\nReport URL: {url}\nHTML file: {path}{facets_line}\n\nAt-a-glance summary (for your context only \u{2014} the user has not seen any output yet):\n{header}{summary}\n\nRespond with exactly the following, and nothing else. Do not add, omit, or reword any line:\n\nYour shareable insights report is ready:\n{url}\n{recommendation}\nWant to dig into any section or try one of the suggestions?"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_uses_local_hours_without_a_second_timezone_conversion() {
        let totals = Totals { message_hours: vec![6, 11, 12], ..Totals::default() };
        let html = render_report(&totals, &Map::new(), None);
        let (_, chart) = html.split_once("User Messages by Time of Day (local time)</div>").unwrap();
        let (chart, _) = chart.split_once("Tool Errors Encountered").unwrap();
        assert!(chart.contains("Morning (6-12)</div>\n        <div class=\"bar-track\"><div class=\"bar-fill\" style=\"width:100%"));
        assert!(chart.contains("Afternoon (12-18)</div>\n        <div class=\"bar-track\"><div class=\"bar-fill\" style=\"width:50%"));
        assert!(!html.contains("updateHourHistogram"));
        assert!(html.ends_with("</script>\n</body>\n</html>"));
    }

    #[test]
    fn bold_pairs_stay_on_their_line() {
        assert_eq!(bold("a **b** c **d**"), "a <strong>b</strong> c <strong>d</strong>");
        assert_eq!(bold("**x\ny**"), "**x\ny**");
        assert_eq!(bold("****"), "****");
    }

    #[test]
    fn tenths_round_up_on_a_tie() {
        assert_eq!(fixed1(0.25), "0.3");
        assert_eq!(fixed1(150.0), "150.0");
        assert_eq!(fixed1(160.25), "160.3");
    }

    #[test]
    fn edits_count_added_and_removed_lines() {
        assert_eq!(diff_lines("fn fetch() {}", "fn fetch() {\n    retry();\n}"), (3, 1));
        assert_eq!(diff_lines("a\nb\n", "a\nc\n"), (1, 1));
    }

    #[test]
    fn counts_group_by_thousands() {
        assert_eq!(grouped(1234567), "1,234,567");
        assert_eq!(grouped(12), "12");
    }
}
