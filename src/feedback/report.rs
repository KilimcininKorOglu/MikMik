use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope { Session, Day, Week }

pub struct ReportInput {
    pub description: String,
    pub scope: Scope,
    pub surface: String,
    pub survey: Option<Value>,
    pub whole_transcript: bool,
    pub exclude_third_party: bool,
}

pub struct Report {
    pub payload: Value,
    pub transcript_path: Option<PathBuf>,
    pub whole_transcript: bool,
}

pub fn build(rt: &crate::tools::Runtime, input: &ReportInput) -> anyhow::Result<Report> {
    build_with_messages(rt, input, &[])
}

pub fn build_with_messages(rt: &crate::tools::Runtime, input: &ReportInput, messages: &[crate::api::Message]) -> anyhow::Result<Report> {
    let (path, session_rows, leaf) = {
        let guard = rt.session.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(session) => (Some(session.path.clone()), session.transcript_rows(), session.record.last_uuid.clone()),
            None => (None, Vec::new(), None),
        }
    };
    let raw = path.as_deref().and_then(|p| read_tail(p, RAW_TAIL_BUDGET).ok());
    let changed = session_rows.iter().any(hook_changed) || path.as_deref().is_some_and(transcript_hook_changed);
    let host = super::host_protect::HostState::new(Some(super::host_protect::SESSION_HOST), false);
    let (rows, recovered) = conversation_rows(messages, raw.as_deref(), &session_rows, leaf.as_deref())?;
    let message_count = rows.len();
    let normalized = super::te::normalize(&super::host_protect::protect_rows(&rows, &host));
    let transcript = crate::redact_secrets::redact_transcript_value(&Value::Array(with_recovered(normalized.clone(), recovered.as_deref(), &host)));
    let (account_id, organization) = current_identity();
    let remote = crate::env_registry::env_bool("CLAUDE_CODE_REMOTE");
    let scope = if remote { Scope::Session } else { input.scope };
    let scope_name = match scope { Scope::Session => "session", Scope::Day => "day", Scope::Week => "week" };
    let cwd = rt.cwd.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let is_git = !remote && crate::config::git_is_repo(&cwd);
    let commit = if is_git {
        crate::config::git_read_command(&cwd).args(["rev-parse", "HEAD"]).output().ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|text| text.trim().to_owned()).filter(|text| !text.is_empty())
    } else { None };
    let mut latest_request_id = None;
    let mut latest_message_id = None;
    let mut last_interrupted_id = None;
    if let Some(raw) = &raw {
        for row in raw.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()) {
            if row.get("type").and_then(Value::as_str) == Some("assistant") {
                latest_request_id = row.get("requestId").and_then(Value::as_str).map(str::to_owned);
                latest_message_id = row.pointer("/message/id").and_then(Value::as_str).map(str::to_owned);
            } else if let Some(id) = row.get("interruptedMessageId").and_then(Value::as_str) {
                last_interrupted_id = Some(id.to_owned());
                continue;
            }
        }
    }
    if raw.as_deref().is_some_and(|text| ["account_memory", "cowork_memory", "projectsSession", "projectsUserTurn", "projects-relay", "inbound_origin"].iter().any(|marker| text.contains(marker))) {
        latest_request_id = None;
        latest_message_id = None;
        last_interrupted_id = None;
    }
    let last_api_request = if !changed {
        raw.as_deref()
            .filter(|raw| !input.exclude_third_party || !third_party(raw))
            .filter(|raw| !["account_memory", "cowork_memory", "projectsSession", "projectsUserTurn", "projects-relay", "inbound_origin"].iter().any(|marker| raw.contains(marker)))
            .and_then(last_request)
    } else { None };
    let mut payload = json!({
        "latestAssistantMessageId": latest_request_id,
        "latestAssistantAPIMessageId": latest_message_id,
        "lastInterruptedAssistantAPIMessageId": last_interrupted_id,
        "message_count": message_count,
        "datetime": crate::transcript::now_iso(),
        "description": input.description,
        "surface": input.surface,
        "scope": scope_name,
        "platform": crate::platform::node_platform(),
        "gitRepo": is_git,
        "commitSha": commit,
        "terminal": crate::runtime_env::var("TERM_PROGRAM").ok(),
        "version": crate::config::VERSION,
        "errors": crate::error_ring::feedback_errors(),
        "lastApiRequest": last_api_request
    });
    if remote { payload["remoteWorkspace"] = Value::Bool(true); }
    if rt.interactive { payload["replMode"] = Value::Bool(true); }
    if let Some(path) = crate::skills::debug_log_path() {
        if let Ok(mut text) = read_tail(&path, 2_097_152) {
            if let Ok(meta) = std::fs::metadata(&path) {
                if meta.len() > 2_097_152 {
                    text = format!("[debug log truncated to last 2097152 of {} bytes]\n{}", meta.len(), text);
                }
            }
            if !text.is_empty() { payload["debugLog"] = Value::String(crate::redact_secrets::redact_str(&text)); }
        }
    }
    if let Some(survey) = &input.survey {
        for (from, to) in [("appearanceId", "survey_appearance_id"), ("response", "survey_response"), ("surveyType", "survey_type")] {
            if let Some(value) = survey.get(from) { payload[to] = value.clone(); }
        }
    }
    let mut payload = crate::redact_secrets::redact_value(&payload);
    payload["transcript"] = transcript;
    if let Some(path) = &path {
        let subagents = subagent_transcripts(path, input.exclude_third_party, changed, &host);
        if !subagents.is_empty() { payload["subagentTranscripts"] = Value::Object(subagents); }
    }
    if let Some(raw) = raw.as_deref().filter(|raw| !raw.trim().is_empty() && !(input.exclude_third_party && third_party(raw))) {
        let filtered = filter_jsonl(raw, changed);
        let (protected, _) = super::host_protect::protect_jsonl(&filtered, &host);
        payload["rawTranscriptJsonl"] = Value::String(crate::redact_secrets::redact_jsonl(&protected));
    }
    if let Some(path) = &path {
        let recent = recent_sessions(path, scope, input.exclude_third_party, account_id.as_deref(), organization.as_deref());
        if !recent.is_empty() {
            let recent = recent.into_iter().map(|(id, value)| {
                let text = value.as_str().unwrap_or_default();
                let (protected, _) = super::host_protect::protect_jsonl(text, &host);
                (id, Value::String(crate::redact_secrets::redact_jsonl(&protected)))
            }).collect();
            payload["recentSessionTranscripts"] = Value::Object(recent);
        }
    }
    if recovered.is_some() && encoded_report_len(&payload) > 8_388_608 {
        payload["transcript"] = crate::redact_secrets::redact_transcript_value(&Value::Array(normalized));
    }
    Ok(Report { payload, transcript_path: path, whole_transcript: input.whole_transcript })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleWarning { TranscriptMissing, TranscriptIncomplete, TranscriptOverZipLimit }

pub struct BundleOutcome {
    pub path: PathBuf,
    pub bundle_id: String,
    pub warnings: Vec<BundleWarning>,
}

// yZn (346199xxx): escape the serialized report directly into the outer JSON
// string rather than first allocating another full serialized report.
struct JsonStringWriter<'a>(&'a mut Vec<u8>);
impl Write for JsonStringWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for &b in buf {
            match b {
                b'"' => self.0.extend_from_slice(b"\\\""),
                b'\\' => self.0.extend_from_slice(b"\\\\"),
                0..=31 => self.0.extend_from_slice(format!("\\u{b:04x}").as_bytes()),
                _ => self.0.push(b),
            }
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

fn encoded_report_len(payload: &Value) -> usize {
    struct Counter(usize);
    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.iter().map(|b| match b { b'"' | b'\\' => 2, 0..=31 => 6, _ => 1 }).sum::<usize>();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }
    let mut counter = Counter(b"{\"content\":\"".len() + b"\"}".len());
    serde_json::to_writer(&mut counter, payload).expect("counting JSON cannot fail");
    counter.0
}

pub fn content_body(report: &Report) -> Vec<u8> {
    let mut out = b"{\"content\":\"".to_vec();
    serde_json::to_writer(JsonStringWriter(&mut out), &report.payload)
        .expect("serializing JSON into a vector cannot fail");
    out.extend_from_slice(b"\"}");
    out
}

struct RemoveOnDrop(Option<PathBuf>);
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(path) = &self.0 { let _ = std::fs::remove_file(path); }
    }
}

pub async fn write_bundle(report: &Report, config_dir: &Path, cancel: &AtomicBool) -> Result<BundleOutcome, String> {
    use zip::write::SimpleFileOptions;
    use zip::CompressionMethod;
    #[cfg(unix)]
    use crate::platform::{DirBuilderExt, OpenOptionsExt};

    fn cancelled(cancel: &AtomicBool) -> Result<(), String> {
        if cancel.load(Ordering::Relaxed) { Err("Cancelled".into()) } else { Ok(()) }
    }
    cancelled(cancel)?;
    let dir = config_dir.join("feedback-bundles");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(&dir).map_err(|e| e.to_string())?;
    let id = format!("cc-{}-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"), &uuid::Uuid::new_v4().simple().to_string()[..6]);
    let path = dir.join(format!("{id}.zip"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(&path).map_err(|e| e.to_string())?;
    let mut cleanup = RemoveOnDrop(Some(path.clone()));
    let mut zip = zip::ZipWriter::new(file);
    let entry = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated).unix_permissions(0o600);
    zip.start_file("feedback.json", entry).map_err(|e| e.to_string())?;
    tokio::task::yield_now().await;
    cancelled(cancel)?;
    zip.write_all(&content_body(report)).map_err(|e| e.to_string())?;
    let mut warnings = Vec::new();
    if report.whole_transcript {
        let source = report.transcript_path.as_ref()
            .map(std::fs::File::open)
            .unwrap_or_else(|| Err(io::Error::new(io::ErrorKind::NotFound, "no transcript")));
        match source {
        Ok(source) => {
            let changed = report.transcript_path.as_deref().is_some_and(transcript_hook_changed);
            let mut reader = BufReader::new(source);
            let mut chunk = Vec::new();
            let mut line = Vec::new();
            let mut written = 0u64;
            let mut started = false;
            loop {
                tokio::task::yield_now().await;
                cancelled(cancel)?;
                line.clear();
                let read = match reader.read_until(b'\n', &mut line) {
                    Ok(n) => n,
                    Err(_) => { warnings.push(BundleWarning::TranscriptIncomplete); break; }
                };
                chunk.extend_from_slice(&line);
                if chunk.len() < 262_144 && read != 0 { continue; }
                if !chunk.is_empty() {
                    let text = String::from_utf8_lossy(&chunk);
                    let filtered = filter_jsonl(text.strip_suffix('\n').unwrap_or(&text), changed);
                    let (filtered, _) = super::host_protect::protect_jsonl(&filtered, &super::host_protect::HostState::new(Some(super::host_protect::SESSION_HOST), false));
                    let redacted = crate::redact_secrets::redact_jsonl(&filtered);
                    if !redacted.is_empty() {
                        let size = redacted.len() as u64 + 1;
                        if written + size > 3_758_096_384 {
                            warnings.push(BundleWarning::TranscriptOverZipLimit);
                            break;
                        }
                        if !started {
                            zip.start_file("transcript.jsonl", entry).map_err(|e| e.to_string())?;
                            started = true;
                        }
                        zip.write_all(redacted.as_bytes()).and_then(|_| zip.write_all(b"\n")).map_err(|e| e.to_string())?;
                        written += size;
                    }
                    chunk.clear();
                }
                if read == 0 { break; }
            }
        }
        Err(error) => {
            warnings.push(if error.kind() == io::ErrorKind::NotFound {
                BundleWarning::TranscriptMissing
            } else {
                BundleWarning::TranscriptIncomplete
            });
        }
        }
    }
    cancelled(cancel)?;
    zip.finish().map_err(|e| e.to_string())?;
    cancelled(cancel)?;
    cleanup.0 = None;
    Ok(BundleOutcome { path, bundle_id: id, warnings })
}

const RAW_TAIL_BUDGET: u64 = 4_194_304;
const RECENT_BUDGET: u64 = 1_048_576;
const THIRD_PARTY_MARKERS: &[&str] = &[
    "msg_bdrk_", "msg_vrtx_", "bolt-inf-", "toolu_bdrk_", "toolu_vrtx_",
    "srvtoolu_bdrk_", "srvtoolu_vrtx_", "req_bdrk_", "req_vrtx_",
    "\"type\":\"hybrid-organization\"",
];

fn third_party(text: &str) -> bool {
    text.contains("hybrid-organization") || THIRD_PARTY_MARKERS.iter().any(|marker| text.contains(marker))
}

fn current_identity() -> (Option<String>, Option<String>) {
    let stored = crate::oauth::load();
    let account = if stored.is_some() { crate::config::global_oauth_account() } else { None };
    let env_id = |key| crate::runtime_env::var(key).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let account_id = account.as_ref().and_then(|a| a.get("accountUuid")).and_then(Value::as_str)
        .map(str::to_owned).or_else(|| env_id("CLAUDE_CODE_ACCOUNT_UUID"));
    let org_id = stored.and_then(|s| s.organization_uuid)
        .or_else(|| account.as_ref().and_then(|a| a.get("organizationUuid")).and_then(Value::as_str).map(str::to_owned))
        .or_else(|| env_id("CLAUDE_CODE_ORGANIZATION_UUID"));
    (account_id, org_id)
}

pub fn previous_session_transcript(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > RECENT_BUDGET { return None; }
    let text = std::fs::read_to_string(path).ok()?;
    if text.len() as u64 != metadata.len() || third_party(&text) { return None; }
    let (account, organization) = current_identity();
    if !recorded_by_current_account(&text, account.as_deref(), organization.as_deref()) { return None; }
    let filtered = filter_jsonl(&text, transcript_hook_changed(path));
    let (protected, _) = super::host_protect::protect_jsonl(&filtered, &super::host_protect::HostState::conservative());
    Some(crate::redact_secrets::redact_jsonl(&protected))
}

// Select the live recorder's ancestry before recovering older compacted rows.
fn with_recovered(mut normalized: Vec<Value>, retained: Option<&[Value]>, host: &super::host_protect::HostState) -> Vec<Value> {
    let Some(retained) = retained else { return normalized };
    let at = normalized.iter().rposition(|row| row.get("isCompactSummary").and_then(Value::as_bool) == Some(true)).unwrap_or(0);
    let tail = normalized.split_off(at);
    normalized.extend(super::host_protect::protect_rows(retained, host));
    normalized.extend(tail);
    normalized
}

fn conversation_rows(messages: &[crate::api::Message], raw: Option<&str>, persisted: &[Value], leaf: Option<&str>) -> anyhow::Result<(Vec<Value>, Option<Vec<Value>>)> {
    let disk: Vec<(usize, Value)> = raw.into_iter().flat_map(str::lines)
        .filter_map(|line| serde_json::from_str::<Value>(line).ok().map(|row| (line.len(), row)))
        .collect();
    let usable = |row: &Value| matches!(row.get("type").and_then(Value::as_str), Some("user" | "assistant"))
        && row.get("isSidechain").and_then(Value::as_bool) != Some(true);
    let mut by_id = std::collections::HashMap::new();
    for row in persisted {
        if let Some(id) = row.get("uuid").and_then(Value::as_str) { by_id.insert(id, row); }
    }
    let mut current = Vec::new();
    let mut next = leaf;
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = next {
        if !seen.insert(id) { anyhow::bail!("Feedback transcript ancestry contains a cycle"); }
        let row = by_id.get(id).ok_or_else(|| anyhow::anyhow!("Feedback transcript ancestry is incomplete"))?;
        if row.get("isSidechain").and_then(Value::as_bool) != Some(true)
            && matches!(row.get("type").and_then(Value::as_str), Some("user" | "assistant" | "attachment" | "system"))
        { current.push((*row).clone()); }
        next = row.get("parentUuid").and_then(Value::as_str);
    }
    current.reverse();
    // The UI may be ahead of the recorder while an answer is streaming.
    // Append only messages after its last match against the selected chain.
    let mut last_match = None;
    let mut cursor = 0usize;
    for (index, message) in messages.iter().enumerate() {
        let wire = serde_json::to_value(message)?;
        let found = current.iter().enumerate().skip(cursor).find(|(_, row)| {
            if !usable(row) || row.get("type").and_then(Value::as_str) != Some(message.role.as_str()) { return false; }
            let disk_content = row.pointer("/message/content");
            let wire_content = wire.get("content");
            disk_content == wire_content || disk_content.and_then(Value::as_str).is_some_and(|text| {
                wire_content.and_then(Value::as_array).is_some_and(|blocks| blocks.len() == 1
                    && blocks[0].get("type").and_then(Value::as_str) == Some("text")
                    && blocks[0].get("text").and_then(Value::as_str) == Some(text))
            })
        });
        if let Some((position, _)) = found { cursor = position + 1; last_match = Some(index); }
    }
    let tail = last_match.map_or(0, |index| index + 1);
    for message in &messages[tail..] {
        current.push(json!({"type":message.role,"message":message}));
    }
    if !current.iter().any(|row| row.get("isCompactSummary").and_then(Value::as_bool) == Some(true)) {
        return Ok((current, None));
    }
    let Some(boundary) = disk.iter().rposition(|(_, row)| row.get("subtype").and_then(Value::as_str) == Some("compact_boundary")) else {
        return Ok((current, None));
    };
    let present: std::collections::HashSet<_> = current.iter().filter_map(|row| row.get("uuid").and_then(Value::as_str)).collect();
    let mut seen = std::collections::HashSet::new();
    let mut candidates = Vec::new();
    for (bytes, row) in &disk[..boundary] {
        if !usable(row) || row.get("message").is_none() || row.get("timestamp").and_then(Value::as_str).is_none() { continue; }
        let Some(id) = row.get("uuid").and_then(Value::as_str) else { continue };
        if present.contains(id) || !seen.insert(id.to_owned()) { continue; }
        let mut selected = serde_json::Map::new();
        for key in ["type", "uuid", "timestamp", "message", "isMeta", "toolUseResult", "isCompactSummary", "repeatsCompactSummary", "requestId"] {
            if let Some(value) = row.get(key) { selected.insert(key.to_owned(), value.clone()); }
        }
        candidates.push((*bytes, Value::Object(selected)));
    }
    let mut size = 0usize;
    let mut retained = Vec::new();
    for (bytes, row) in candidates.into_iter().rev() {
        if bytes > 2_097_152 { continue; }
        if size + bytes > 2_097_152 { break; }
        size += bytes;
        retained.push(row);
    }
    if retained.is_empty() { return Ok((current, None)); }
    retained.reverse();
    Ok((current, Some(retained)))
}

fn last_request(raw: &str) -> Option<Value> {
    let mut shapes = std::collections::HashMap::new();
    let mut last = None;
    for row in raw.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()) {
        match row.get("type").and_then(Value::as_str) {
            Some("api-request-shape") => {
                if let (Some(hash), Some(shape)) = (row.get("shapeHash").and_then(Value::as_str), row.get("shape")) {
                    shapes.insert(hash.to_owned(), shape.clone());
                }
            }
            Some("api-request") => last = Some(row),
            _ => {}
        }
    }
    let request = last?;
    let shape = shapes.get(request.get("shapeHash")?.as_str()?)?;
    let params = request.get("params")?.as_object()?;
    let mut result = serde_json::Map::new();
    for key in ["model", "system", "tools", "tool_choice", "betas", "max_tokens", "thinking", "temperature", "context_management", "output_config"] {
        let value = if matches!(key, "system" | "tools") { shape.get(key) } else { params.get(key) };
        if let Some(value) = value { result.insert(key.to_owned(), value.clone()); }
    }
    Some(Value::Object(result))
}

fn subagent_transcripts(path: &Path, exclude_third_party: bool, changed: bool, host: &super::host_protect::HostState) -> serde_json::Map<String, Value> {
    let Some(stem) = path.file_stem() else { return serde_json::Map::new() };
    let Ok(entries) = std::fs::read_dir(path.with_file_name(stem).join("subagents")) else { return serde_json::Map::new() };
    let mut result = serde_json::Map::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(id) = name.strip_prefix("agent-").and_then(|s| s.strip_suffix(".jsonl")) else { continue };
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        if exclude_third_party && third_party(&text) { continue; }
        let filtered = filter_jsonl(&text, changed || transcript_hook_changed(&entry.path()));
        let (protected, _) = super::host_protect::protect_jsonl(&filtered, host);
        let rows: Vec<Value> = protected.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| matches!(row.get("type").and_then(Value::as_str), Some("user" | "assistant" | "attachment" | "system" | "progress")))
            .collect();
        let rows = super::host_protect::protect_rows(&rows, host);
        if !rows.is_empty() {
            result.insert(id.to_owned(), crate::redact_secrets::redact_transcript_value(&Value::Array(rows)));
        }
    }
    result
}

fn read_tail(path: &Path, budget: u64) -> io::Result<String> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let start = size.saturating_sub(budget);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(budget).read_to_end(&mut bytes)?;
    let bytes = if start > 0 {
        match bytes.iter().position(|b| *b == b'\n') {
            Some(index) => &bytes[index + 1..],
            None => &[],
        }
    } else { &bytes[..] };
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

fn recorded_by_current_account(text: &str, account: Option<&str>, organization: Option<&str>) -> bool {
    let mut identified = false;
    let mut assistant_uuids = Vec::new();
    let mut boundary_seen = false;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(row) = serde_json::from_str::<Value>(line) else { return false };
        let Some(object) = row.as_object() else { return false };
        match object.get("type").and_then(Value::as_str) {
            Some("history-suppression") => return false,
            Some("session-owner") => {
                let owner_account = object.get("accountUuid").and_then(Value::as_str);
                let owner_org = object.get("organizationUuid").and_then(Value::as_str);
                if account.is_none() || owner_account != account || owner_org != organization { return false; }
                identified = true;
            }
            Some("attachment") if row.pointer("/attachment/type").and_then(Value::as_str) == Some("credential_org") => {
                let org = row.pointer("/attachment/organizationUuid").and_then(Value::as_str)
                    .or_else(|| object.get("organizationUuid").and_then(Value::as_str));
                if organization.is_none() || !org.zip(organization).is_some_and(|(a,b)| a.eq_ignore_ascii_case(b)) { return false; }
                identified = true;
            }
            Some("assistant") if !boundary_seen && row.pointer("/message/model").and_then(Value::as_str) != Some("<synthetic>") => {
                if let Some(id) = object.get("uuid").and_then(Value::as_str) { assistant_uuids.push(id.to_owned()); }
            }
            _ => {}
        }
        if !boundary_seen && object.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
            let covers_start = row.pointer("/compactMetadata/preCompactOrganizationsCoverStart").and_then(Value::as_bool) == Some(true);
            if !covers_start {
                let pieces: std::collections::HashSet<_> = line.split('"').collect();
                if assistant_uuids.iter().all(|id| pieces.contains(id.as_str())) { return false; }
            }
            boundary_seen = true;
        }
    }
    identified
}

fn recent_sessions(path: &Path, scope: Scope, exclude_third_party: bool, account: Option<&str>, organization: Option<&str>) -> serde_json::Map<String, Value> {
    let age = match scope {
        Scope::Session => return serde_json::Map::new(),
        Scope::Day => std::time::Duration::from_secs(86_400),
        Scope::Week => std::time::Duration::from_secs(604_800),
    };
    let Some(dir) = path.parent() else { return serde_json::Map::new() };
    let Ok(entries) = std::fs::read_dir(dir) else { return serde_json::Map::new() };
    let cutoff = std::time::SystemTime::now().checked_sub(age).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let candidate = entry.path();
        if candidate == path || candidate.extension().is_none_or(|ext| ext != "jsonl") { continue; }
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(modified) = meta.modified() else { continue };
        if meta.is_file() && modified >= cutoff { candidates.push((modified, meta.len(), candidate)); }
    }
    candidates.sort_by(|a,b| b.0.cmp(&a.0));
    let mut result = serde_json::Map::new();
    let mut used = 0;
    for (_, size, candidate) in candidates {
        if size == 0 || used + size > RECENT_BUDGET { continue; }
        let Ok(bytes) = std::fs::read(&candidate) else { continue };
        if bytes.len() as u64 != size { continue; }
        let Ok(text) = String::from_utf8(bytes) else { continue };
        if exclude_third_party && (third_party(&text) || !recorded_by_current_account(&text, account, organization)) { continue; }
        let Some(id) = candidate.file_stem().and_then(|s| s.to_str()) else { continue };
        let filtered = filter_jsonl(&text, transcript_hook_changed(&candidate));
        result.insert(id.to_owned(), Value::String(filtered));
        used += size;
    }
    result
}

fn hook_changed(row: &Value) -> bool {
    let Some(change) = row.get("requestHookChanged") else { return false };
    let Some(what) = change.get("what").and_then(Value::as_array) else { return true };
    what.iter().any(|item| !matches!(item.as_str(), Some("beta-header" | "destination" | "thread" | "version-header")))
}

pub(crate) fn transcript_hook_changed(path: &Path) -> bool {
    if scan_file(path) { return true; }
    let Some(stem) = path.file_stem() else { return true };
    let agents = path.with_file_name(stem).join("subagents");
    scan_tree(&agents, 3)
}

fn scan_file(path: &Path) -> bool {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => return error.kind() != io::ErrorKind::NotFound,
    };
    if !file.metadata().map(|m| m.is_file()).unwrap_or(false) { return true; }
    for line in BufReader::new(file).split(b'\n') {
        let Ok(line) = line else { return true };
        if !line.windows(b"\"requestHookChanged\"".len()).any(|w| w == b"\"requestHookChanged\"") { continue; }
        let Ok(row) = serde_json::from_slice::<Value>(&line) else { return true };
        if !row.is_object() || hook_changed(&row) { return true; }
    }
    false
}

fn scan_tree(path: &Path, depth: usize) -> bool {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) => return error.kind() != io::ErrorKind::NotFound,
    };
    for entry in entries {
        let Ok(entry) = entry else { return true };
        let Ok(kind) = entry.file_type() else { return true };
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "jsonl") {
            if scan_file(&path) { return true; }
        } else if depth > 1 && !kind.is_file() && scan_tree(&path, depth - 1) {
            return true;
        }
    }
    false
}

fn withhold_hook_fields(row: &mut Value) {
    let Some(attachment) = row.get_mut("attachment").and_then(Value::as_object_mut) else { return };
    let kind = attachment.get("type").and_then(Value::as_str).map(str::to_owned);
    if matches!(kind.as_deref(), Some("prompt_snapshot" | "deferred_tools_record")) {
        attachment.clear();
        attachment.insert("type".into(), Value::String(kind.unwrap()));
        attachment.insert("withheld".into(), Value::String("hook_changed".into()));
    } else if attachment.remove("surfacedDefinitions").is_some() {
        attachment.insert("withheld".into(), Value::String("hook_changed".into()));
    }
}

fn strip_accounts(value: &mut Value) -> bool {
    static HASH: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new("[0-9a-f]{64}").expect("account hash pattern"));
    match value {
        Value::Object(map) => {
            if map.get("account").and_then(Value::as_str).is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))) {
                map.remove("account");
            }
            map.values_mut().all(strip_accounts)
        }
        Value::Array(items) => items.iter_mut().all(strip_accounts),
        Value::String(text) if text.contains("account") && HASH.is_match(text) => {
            let Ok(mut nested) = serde_json::from_str::<Value>(text) else { return false };
            if !nested.is_object() && !nested.is_array() { return false; }
            if !strip_accounts(&mut nested) { return false; }
            *text = nested.to_string();
            true
        }
        _ => true,
    }
}

pub(crate) fn filter_jsonl(input: &str, changed: bool) -> String {
    let mut output = Vec::new();
    for line in input.split('\n') {
        let trimmed = line.trim_start_matches(['\0', '\u{feff}']);
        if trimmed.trim().is_empty() { output.push(line.to_owned()); continue; }
        let mut row: Value = match serde_json::from_str(trimmed) {
            Ok(Value::Object(map)) => Value::Object(map),
            _ => { output.push(json!({"type":"line-withheld","bytes":line.len()}).to_string()); continue; }
        };
        let Some(kind) = row.get("type").and_then(Value::as_str) else {
            output.push(json!({"type":"line-withheld","bytes":line.len()}).to_string());
            continue;
        };
        if kind.starts_with("api-request") { continue; }
        if line.contains("\"type\":\"api-request") {
            output.push(json!({"type":"line-withheld","bytes":line.len()}).to_string());
            continue;
        }
        if (line.contains("api-request") || line.contains("cacheControl")) && !strip_accounts(&mut row) {
            output.push(json!({"type":"line-withheld","bytes":line.len()}).to_string());
            continue;
        }
        if changed { withhold_hook_fields(&mut row); }
        output.push(row.to_string());
    }
    output.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precompact_history_is_recovered_without_repeating_current_rows() {
        let summary = crate::api::Message::user("summary");
        let previous = json!({"type":"user","uuid":"old","timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"old"}});
        let boundary = json!({"type":"system","subtype":"compact_boundary"});
        let current = json!({"type":"user","uuid":"new","timestamp":"2026-01-01T01:00:00Z","isCompactSummary":true,"message":summary});
        let raw = format!("{previous}\n{boundary}\n{current}\n");
        let (rows, recovered) = conversation_rows(&[summary], Some(&raw), &[current], Some("new")).unwrap();
        assert_eq!(rows.len(), 1);
        let recovered = recovered.unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0]["uuid"], "old");
        let host = crate::feedback::host_protect::HostState::conservative();
        let merged = with_recovered(rows.clone(), Some(&recovered), &host);
        assert_eq!(merged.iter().map(|row| row["uuid"].as_str().unwrap()).collect::<Vec<_>>(), ["old", "new"]);
    }

    #[test]
    fn report_selects_the_live_chain_including_attachments() {
        let rows = vec![
            json!({"type":"user","uuid":"u","parentUuid":null,"message":{"role":"user","content":"start"}}),
            json!({"type":"attachment","uuid":"a","parentUuid":"u","attachment":{"type":"queued_command","prompt":"context"}}),
            json!({"type":"assistant","uuid":"branch","parentUuid":"u","message":{"role":"assistant","content":[]}}),
            json!({"type":"assistant","uuid":"leaf","parentUuid":"a","message":{"role":"assistant","content":[]}}),
        ];
        let (selected, _) = conversation_rows(&[], None, &rows, Some("leaf")).unwrap();
        let ids: Vec<_> = selected.iter().map(|r| r["uuid"].as_str().unwrap()).collect();
        assert_eq!(ids, ["u", "a", "leaf"]);
        assert!(conversation_rows(&[], None, &rows, Some("missing")).is_err());
    }

    #[test]
    fn recent_sessions_skip_oversized_files_without_spending_budget() {
        let dir = std::env::temp_dir().join(format!("feedback-recent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let current = dir.join("current.jsonl");
        std::fs::write(dir.join("too-large.jsonl"), vec![b'x'; RECENT_BUDGET as usize + 1]).unwrap();
        std::fs::write(dir.join("small.jsonl"), b"{\"type\":\"user\",\"message\":\"hello\"}\n").unwrap();
        assert!(recent_sessions(&current, Scope::Session, false, None, None).is_empty());
        let recent = recent_sessions(&current, Scope::Day, false, None, None);
        assert!(recent.contains_key("small"));
        assert!(!recent.contains_key("too-large"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn last_request_never_includes_unlisted_fields() {
        let shape = json!({"type":"api-request-shape","shapeHash":"h","shape":{"system":"sys","tools":[]}});
        let request = json!({"type":"api-request","shapeHash":"h","params":{"model":"m","max_tokens":50,"messages":["private"],"metadata":{"secret":"x"}}});
        let report = last_request(&format!("{shape}\n{request}")).unwrap();
        assert_eq!(report, json!({"model":"m","system":"sys","tools":[],"max_tokens":50}));
    }

    #[tokio::test]
    async fn bundle_has_private_modes_and_filtered_members() {
        let dir = std::env::temp_dir().join(format!("feedback-bundle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("session.jsonl");
        std::fs::write(&source, "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n{\"type\":\"api-request\",\"secret\":\"do-not-include\"}\n").unwrap();
        let payload = json!({"description":"example"});
        let report = Report { payload: payload.clone(), transcript_path: Some(source), whole_transcript: true };
        let outcome = write_bundle(&report, &dir, &AtomicBool::new(false)).await.unwrap();
        assert!(outcome.warnings.is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&outcome.path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(dir.join("feedback-bundles")).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&outcome.path).unwrap()).unwrap();
        assert_eq!(archive.len(), 2);
        let mut body = String::new();
        archive.by_name("feedback.json").unwrap().read_to_string(&mut body).unwrap();
        let outer: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(serde_json::from_str::<Value>(outer["content"].as_str().unwrap()).unwrap(), payload);
        let mut transcript = String::new();
        archive.by_name("transcript.jsonl").unwrap().read_to_string(&mut transcript).unwrap();
        assert!(!transcript.contains("do-not-include"));
        assert!(transcript.contains("hello"));
        drop(archive);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn cancelled_bundle_does_not_leave_an_archive() {
        let dir = std::env::temp_dir().join(format!("feedback-cancel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let report = Report { payload: json!({}), transcript_path: None, whole_transcript: false };
        assert!(write_bundle(&report, &dir, &AtomicBool::new(true)).await.is_err());
        assert!(!dir.join("feedback-bundles").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn cancellation_after_archive_creation_removes_partial_file() {
        let dir = std::env::temp_dir().join(format!("feedback-cancel-mid-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("session.jsonl");
        std::fs::write(&source, "{\"type\":\"user\",\"message\":\"hello\"}\n").unwrap();
        let report = Report { payload: json!({}), transcript_path: Some(source), whole_transcript: true };
        let cancel = AtomicBool::new(false);
        let (result, ()) = tokio::join!(write_bundle(&report, &dir, &cancel), async {
            tokio::task::yield_now().await;
            cancel.store(true, Ordering::Relaxed);
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read_dir(dir.join("feedback-bundles")).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn feedback_body_contains_json_as_a_string() {
        let payload = json!({"description":"quote \" and newline\n", "n": 7});
        let report = Report { payload: payload.clone(), transcript_path: None, whole_transcript: false };
        let outer: Value = serde_json::from_slice(&content_body(&report)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(outer["content"].as_str().unwrap()).unwrap(), payload);
    }

    #[test]
    fn tail_discards_the_partial_first_line() {
        let path = std::env::temp_dir().join(format!("feedback-tail-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"first\nsecond\nthird\n").unwrap();
        assert_eq!(read_tail(&path, 12).unwrap(), "third\n");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn recent_history_requires_matching_origin_when_posting() {
        let row = json!({"type":"session-owner","accountUuid":"a","organizationUuid":"o"}).to_string();
        assert!(recorded_by_current_account(&row, Some("a"), Some("o")));
        assert!(!recorded_by_current_account(&row, Some("b"), Some("o")));
        assert!(!recorded_by_current_account(&row, None, Some("o")));
        assert!(!recorded_by_current_account("{", Some("a"), Some("o")));
        let boundary = json!({"type":"system","subtype":"compact_boundary","compactMetadata":{"preCompactOrganizationsCoverStart":true}});
        let other = json!({"type":"session-owner","accountUuid":"other","organizationUuid":"o"});
        assert!(!recorded_by_current_account(&format!("{row}\n{boundary}\n{other}"), Some("a"), Some("o")));
    }

    #[test]
    fn drops_request_and_withholds_malformed_and_hook_data() {
        let input = "{\"type\":\"api-request-shape\",\"secret\":\"x\"}\nnot json\n{\"type\":\"attachment\",\"attachment\":{\"type\":\"prompt_snapshot\",\"prompt\":\"sensitive\"}}";
        let result = filter_jsonl(input, true);
        let rows: Vec<Value> = result.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(rows, [json!({"type":"line-withheld","bytes":8}), json!({"type":"attachment","attachment":{"type":"prompt_snapshot","withheld":"hook_changed"}})]);
    }

    #[test]
    fn account_hash_is_not_included_in_cache_records() {
        let hash = "a".repeat(64);
        let line = json!({"type":"cacheControl", "account": hash, "other":"kept"}).to_string();
        let row: Value = serde_json::from_str(&filter_jsonl(&line, false)).unwrap();
        assert_eq!(row, json!({"type":"cacheControl", "other":"kept"}));
    }

    #[test]
    fn nested_account_hashes_are_removed_or_withheld() {
        let hash = "a".repeat(64);
        let nested = json!({"account":hash,"keep":1}).to_string();
        let line = json!({"type":"cacheControl","nested":nested}).to_string();
        let filtered = filter_jsonl(&line, false);
        assert!(!filtered.contains(&hash));
        let malformed = json!({"type":"cacheControl","nested":format!("account={hash}")}).to_string();
        let row: Value = serde_json::from_str(&filter_jsonl(&malformed, false)).unwrap();
        assert_eq!(row["type"], "line-withheld");
    }

    #[test]
    fn hook_transport_changes_are_safe_but_unknown_changes_are_not() {
        assert!(!hook_changed(&json!({"requestHookChanged":{"what":["thread", "beta-header"]}})));
        assert!(hook_changed(&json!({"requestHookChanged":{"what":["messages"]}})));
        assert!(hook_changed(&json!({"requestHookChanged":null})));
    }
}
