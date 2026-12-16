use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use crate::skills::{debug_log_at, debug_log_line};

const BASELINE_TIMEOUT: Duration = Duration::from_millis(500);
const BASELINE_TIMEOUT_LIMIT: u32 = 3;
const FETCH_TIMEOUT: Duration = Duration::from_millis(2000);
const JETBRAINS_PLUGIN: &str = "Claude Code JetBrains Plugin";
const URI_PREFIXES: [&str; 3] = ["file://", "_claude_fs_right:", "_claude_fs_left:"];

struct WorkspaceReply {
    text_hash: u64,
    baseline_count: usize,
    files: Vec<Value>,
}

#[derive(Default)]
struct Tracker {
    initialized: bool,
    client: Option<u64>,
    baseline: HashMap<String, Vec<Value>>,
    right_file_state: HashMap<String, Vec<Value>>,
    consecutive_baseline_timeouts: u32,
    fetch_in_flight: Option<u64>,
    fetches: u64,
    last_workspace_reply: Option<WorkspaceReply>,
}

impl Tracker {
    fn reset(&mut self) {
        self.baseline.clear();
        self.right_file_state.clear();
        self.fetch_in_flight = None;
        self.last_workspace_reply = None;
    }

    fn live(&self) -> bool {
        self.initialized && self.client.is_some() && self.client == connected_ide()
    }
}

static TRACKER: LazyLock<Mutex<Tracker>> = LazyLock::new(Default::default);

#[cfg(test)]
thread_local! {
    static OWNED_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn reachable() -> bool {
    #[cfg(test)]
    {
        OWNED_HERE.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        true
    }
}

fn connected_ide() -> Option<u64> {
    super::connected().map(|_| super::epoch())
}

pub(crate) fn query_started(ide: Option<u64>) {
    if !reachable() {
        return;
    }
    let mut tracker = TRACKER.lock();
    tracker.reset();
    if let Some(ide) = ide {
        if !(tracker.initialized && tracker.client == Some(ide)) {
            tracker.initialized = true;
            tracker.client = Some(ide);
            tracker.consecutive_baseline_timeouts = 0;
        }
    }
}

enum Failure {
    Timeout,
    ParseFailed,
    Error,
}

async fn get_diagnostics(arguments: Value, limit: Duration, settled: impl FnOnce() + Send + 'static) -> Result<Value, Failure> {
    let call = tokio::spawn(async move {
        let result = crate::mcp::call_ide_rpc("getDiagnostics", arguments).await;
        settled();
        result
    });
    match tokio::time::timeout(limit, call).await {
        Err(_) => Err(Failure::Timeout),
        Ok(Err(_) | Ok(Err(_))) => Err(Failure::Error),
        Ok(Ok(Ok(result))) if result.get("isError").and_then(Value::as_bool) == Some(true) => Err(Failure::Error),
        Ok(Ok(Ok(result))) => Ok(result.get("content").cloned().unwrap_or(Value::Null)),
    }
}

fn reply_text(content: &Value) -> Option<&Value> {
    content.as_array()?.iter().find(|block| block.get("type").and_then(Value::as_str) == Some("text"))?.get("text")
}

fn files_of(content: &Value) -> Result<Vec<Value>, Failure> {
    let Some(text) = reply_text(content) else { return Ok(Vec::new()) };
    let parsed: Value = serde_json::from_str(text.as_str().ok_or(Failure::ParseFailed)?).map_err(|_| Failure::ParseFailed)?;
    match parsed {
        Value::Array(files) => Ok(files),
        // "IDE diagnostics reply is not a list of files".
        _ => Err(Failure::ParseFailed),
    }
}

fn valid_file(file: &Value) -> bool {
    file.is_object()
        && file.get("uri").is_some_and(Value::is_string)
        && file.get("diagnostics").and_then(Value::as_array).is_some_and(|diagnostics| diagnostics.iter().all(Value::is_object))
}

fn diagnostics_of(file: &Value) -> Vec<Value> {
    file.get("diagnostics").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn key(diagnostic: &Value) -> String {
    let field = |pointer: &str| diagnostic.pointer(pointer).cloned().unwrap_or(Value::Null);
    json!([
        field("/message"),
        field("/severity"),
        field("/source"),
        field("/code"),
        field("/range/start/line"),
        field("/range/start/character"),
        field("/range/end/line"),
        field("/range/end/character"),
    ])
    .to_string()
}

fn same_diagnostics(left: &[Value], right: &[Value]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let left: HashSet<String> = left.iter().map(key).collect();
    let right: HashSet<String> = right.iter().map(key).collect();
    left == right
}

fn file_uri(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\') {
        format!("file:///{}", path.replace('\\', "/"))
    } else {
        format!("file://{path}")
    }
}

fn normalize_uri(uri: &str) -> String {
    let prefix = URI_PREFIXES.iter().find(|prefix| uri.starts_with(**prefix));
    let rest = prefix.map_or(uri, |prefix| &uri[prefix.len()..]);
    let bytes = rest.as_bytes();
    let drive = bytes.len() >= 4
        && matches!(bytes[0], b'/' | b'\\')
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && matches!(bytes[3], b'/' | b'\\');
    let rest = if prefix.is_some() && drive { &rest[1..] } else { rest };
    let normalized = crate::config::normalize_lexically(Path::new(rest)).to_string_lossy().into_owned();
    if cfg!(windows) {
        normalized.replace('/', "\\").to_lowercase()
    } else {
        normalized
    }
}

pub(crate) async fn before_file_edited(path: &Path) {
    if !reachable() {
        return;
    }
    let path = path.to_string_lossy().into_owned();
    let timeouts = {
        let tracker = TRACKER.lock();
        if !tracker.live()
            || crate::mcp::server_name(crate::mcp::IDE_SERVER).as_deref() == Some(JETBRAINS_PLUGIN)
            || tracker.consecutive_baseline_timeouts >= BASELINE_TIMEOUT_LIMIT
        {
            return;
        }
        tracker.consecutive_baseline_timeouts
    };
    let reply = get_diagnostics(json!({"uri": file_uri(&path)}), BASELINE_TIMEOUT, || {}).await;
    let first = reply.and_then(|content| match files_of(&content)?.into_iter().next() {
        Some(file) if !valid_file(&file) => Err(Failure::ParseFailed),
        first => Ok(first),
    });
    let mut tracker = TRACKER.lock();
    match first {
        Ok(first) => {
            let normalized = normalize_uri(&path);
            if let Some(uri) = first.as_ref().and_then(|file| file.get("uri")).and_then(Value::as_str) {
                if normalize_uri(uri) != normalized {
                    debug_log_at("ERROR", &format!("Diagnostics file path mismatch: expected {path}, got {uri}"));
                    return;
                }
            }
            let diagnostics = first.as_ref().map(diagnostics_of).unwrap_or_default();
            tracker.baseline.insert(normalized, diagnostics);
            tracker.consecutive_baseline_timeouts = 0;
        }
        Err(Failure::Timeout) if tracker.consecutive_baseline_timeouts == timeouts => {
            tracker.consecutive_baseline_timeouts += 1;
            if tracker.consecutive_baseline_timeouts == BASELINE_TIMEOUT_LIMIT {
                debug_log_line(&format!("IDE diagnostics baselines disabled after {BASELINE_TIMEOUT_LIMIT} consecutive timeouts"));
            }
        }
        Err(Failure::Timeout | Failure::ParseFailed | Failure::Error) => {}
    }
}

fn hash_text(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

async fn new_diagnostics() -> Vec<Value> {
    let fetch = {
        let mut tracker = TRACKER.lock();
        if !tracker.live() || tracker.baseline.is_empty() || tracker.fetch_in_flight.is_some() {
            return Vec::new();
        }
        tracker.fetches += 1;
        let fetch = tracker.fetches;
        tracker.fetch_in_flight = Some(fetch);
        fetch
    };
    let reply = get_diagnostics(json!({}), FETCH_TIMEOUT, move || {
        let mut tracker = TRACKER.lock();
        if tracker.fetch_in_flight == Some(fetch) {
            tracker.fetch_in_flight = None;
        }
    })
    .await;
    let Ok(content) = reply else { return Vec::new() };
    let text_hash = reply_text(&content).and_then(Value::as_str).map(hash_text);
    let mut tracker = TRACKER.lock();
    let tracker = &mut *tracker;
    let files = match &tracker.last_workspace_reply {
        Some(last) if Some(last.text_hash) == text_hash && last.baseline_count == tracker.baseline.len() => last.files.clone(),
        _ => match files_of(&content) {
            Ok(files) => files.into_iter().filter(valid_file).collect(),
            Err(_) => return Vec::new(),
        },
    };
    let mut left = Vec::new();
    let mut right: HashMap<String, Value> = HashMap::new();
    let mut kept = Vec::new();
    for file in files {
        let uri = file.get("uri").and_then(Value::as_str).unwrap_or_default();
        let is_left = uri.starts_with("file://");
        if !is_left && !uri.starts_with("_claude_fs_right:") {
            continue;
        }
        let normalized = normalize_uri(uri);
        if !tracker.baseline.contains_key(&normalized) {
            continue;
        }
        kept.push(file.clone());
        if is_left {
            left.push((file, normalized));
        } else {
            right.insert(normalized, file);
        }
    }
    let baseline_count = tracker.baseline.len();
    tracker.last_workspace_reply = text_hash.map(|text_hash| WorkspaceReply { text_hash, baseline_count, files: kept });
    let mut found = Vec::new();
    for (file, normalized) in left {
        let baseline = tracker.baseline.get(&normalized).cloned().unwrap_or_default();
        let mut current = diagnostics_of(&file);
        if let Some(right_file) = right.get(&normalized) {
            let right_diagnostics = diagnostics_of(right_file);
            if tracker.right_file_state.get(&normalized).is_none_or(|seen| !same_diagnostics(seen, &right_diagnostics)) {
                current = right_diagnostics.clone();
            }
            tracker.right_file_state.insert(normalized.clone(), right_diagnostics);
        }
        let known: HashSet<String> = baseline.iter().map(key).collect();
        let new: Vec<Value> = current.iter().filter(|diagnostic| !known.contains(&key(diagnostic))).cloned().collect();
        if !new.is_empty() {
            found.push(json!({"uri": file["uri"], "diagnostics": new}));
        }
        tracker.baseline.insert(normalized, current);
    }
    found
}

fn severity_name(severity: Option<&Value>) -> Option<&'static str> {
    match severity?.as_str()?.to_lowercase().as_str() {
        "error" => Some("Error"),
        "warning" => Some("Warning"),
        "info" | "information" => Some("Info"),
        "hint" => Some("Hint"),
        _ => None,
    }
}

fn shown_files(files: &[Value]) -> Vec<Value> {
    let (mut dropped_files, mut dropped_diagnostics) = (0, 0);
    let mut shown = Vec::new();
    for file in files {
        let (Some(uri), Some(diagnostics)) = (file.get("uri").and_then(Value::as_str), file.get("diagnostics").and_then(Value::as_array)) else {
            dropped_files += 1;
            continue;
        };
        let kept: Vec<Value> = diagnostics
            .iter()
            .filter_map(|diagnostic| {
                let message = diagnostic.get("message").and_then(Value::as_str)?;
                let start = diagnostic.pointer("/range/start")?;
                let (line, character) = (start.get("line").filter(|value| value.is_number())?, start.get("character").filter(|value| value.is_number())?);
                let end = diagnostic.pointer("/range/end");
                let end = match end.map(|end| (end.get("line").filter(|value| value.is_number()), end.get("character").filter(|value| value.is_number()))) {
                    Some((Some(end_line), Some(end_character))) => json!({"line": end_line, "character": end_character}),
                    _ => json!({"line": line, "character": character}),
                };
                let mut out = serde_json::Map::new();
                out.insert("message".into(), json!(message));
                if let Some(severity) = severity_name(diagnostic.get("severity")) {
                    out.insert("severity".into(), json!(severity));
                }
                out.insert("range".into(), json!({"start": {"line": line, "character": character}, "end": end}));
                for field in ["code", "source"] {
                    if let Some(value) = diagnostic.get(field).filter(|value| value.is_string()) {
                        out.insert(field.into(), value.clone());
                    }
                }
                Some(Value::Object(out))
            })
            .collect();
        dropped_diagnostics += diagnostics.len() - kept.len();
        if kept.is_empty() {
            dropped_files += 1;
            continue;
        }
        shown.push(json!({"uri": uri, "diagnostics": kept}));
    }
    if dropped_files > 0 || dropped_diagnostics > 0 {
        debug_log_line(&format!("Dropped {dropped_files} malformed file(s) and {dropped_diagnostics} malformed diagnostic(s) from a replayed diagnostics attachment"));
    }
    shown
}

pub(crate) async fn take_attachment(reaches: bool) -> Option<(Value, Option<String>)> {
    if !reaches || !reachable() {
        return None;
    }
    let files = new_diagnostics().await;
    if files.is_empty() {
        return None;
    }
    let shown = shown_files(&files);
    let text = (!shown.is_empty()).then(|| crate::lsp::diagnostics::render(&shown));
    Some((json!({"type": "diagnostics", "files": files, "isNew": true}), text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    const BOUND: Duration = Duration::from_secs(10);

    #[derive(Default)]
    struct Script {
        files: HashMap<String, Value>,
        workspace: Value,
        held: Option<oneshot::Receiver<()>>,
        baseline_calls: usize,
        workspace_calls: usize,
    }

    fn reply(files: &Value) -> Value {
        json!({"content": [{"type": "text", "text": files.to_string()}]})
    }

    async fn fake_ide(server_name: &'static str, script: Arc<Mutex<Script>>) -> (super::super::Ide, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut key = String::new();
            loop {
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("sec-websocket-key") {
                        key = value.trim().to_string();
                    }
                }
            }
            let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
            let accept = base64::engine::general_purpose::STANDARD.encode(digest.as_ref());
            socket
                .get_mut()
                .write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: mcp\r\n\r\n").as_bytes())
                .await
                .unwrap();
            loop {
                let mut header = [0u8; 2];
                if socket.read_exact(&mut header).await.is_err() {
                    break;
                }
                let mut len = u64::from(header[1] & 0x7f);
                if len == 126 {
                    let mut bytes = [0; 2];
                    socket.read_exact(&mut bytes).await.unwrap();
                    len = u16::from_be_bytes(bytes) as u64;
                } else if len == 127 {
                    let mut bytes = [0; 8];
                    socket.read_exact(&mut bytes).await.unwrap();
                    len = u64::from_be_bytes(bytes);
                }
                let mut mask = [0; 4];
                if header[1] & 0x80 != 0 {
                    socket.read_exact(&mut mask).await.unwrap();
                }
                let mut payload = vec![0; len as usize];
                socket.read_exact(&mut payload).await.unwrap();
                if header[1] & 0x80 != 0 {
                    for (index, byte) in payload.iter_mut().enumerate() {
                        *byte ^= mask[index % 4];
                    }
                }
                if header[0] & 0x0f == 8 {
                    break;
                }
                let request: Value = serde_json::from_slice(&payload).unwrap();
                if request.get("id").is_none() {
                    continue;
                }
                let result = match request["method"].as_str().unwrap_or("") {
                    "initialize" => json!({"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}, "serverInfo": {"name": server_name, "version": "1"}}),
                    "tools/list" => json!({"tools": []}),
                    "tools/call" if request["params"]["name"] == "getDiagnostics" => match request["params"]["arguments"]["uri"].as_str() {
                        Some(uri) => {
                            let files = {
                                let mut script = script.lock();
                                script.baseline_calls += 1;
                                script.files.get(uri).cloned().unwrap_or_else(|| json!([]))
                            };
                            reply(&files)
                        }
                        None => {
                            let held = {
                                let mut script = script.lock();
                                script.workspace_calls += 1;
                                script.held.take()
                            };
                            if let Some(held) = held {
                                let _ = held.await;
                            }
                            let workspace = script.lock().workspace.clone();
                            reply(&workspace)
                        }
                    },
                    _ => json!({"content": []}),
                };
                let bytes = json!({"jsonrpc": "2.0", "id": request["id"], "result": result}).to_string().into_bytes();
                let mut frame = vec![0x81];
                if bytes.len() < 126 {
                    frame.push(bytes.len() as u8);
                } else {
                    frame.push(126);
                    frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                }
                frame.extend_from_slice(&bytes);
                socket.get_mut().write_all(&frame).await.unwrap();
            }
        });
        let ide = super::super::Ide {
            name: "fixture".into(),
            url: format!("ws://{address}/"),
            port: address.port(),
            workspace_folders: vec![],
            valid: true,
            contains_cwd: true,
            auth_token: None,
            running_in_windows: false,
        };
        (ide, server)
    }

    fn diagnostic(message: &str, line: i64) -> Value {
        json!({"message": message, "severity": "Error", "range": {"start": {"line": line, "character": 4}, "end": {"line": line, "character": 9}}, "source": "fixture", "code": "E1"})
    }

    fn release_tracker() {
        *TRACKER.lock() = Tracker::default();
        OWNED_HERE.with(|owned| owned.set(false));
    }

    #[tokio::test]
    async fn edits_in_a_row_share_one_wait_and_a_late_problem_comes_with_a_later_request() {
        let _connection = super::super::TEST_CONNECTION.lock().await;
        OWNED_HERE.with(|owned| owned.set(true));
        let script = Arc::new(Mutex::new(Script::default()));
        let (ide, server) = fake_ide("Claude Code VSCode", script.clone()).await;
        tokio::time::timeout(BOUND, super::super::connect(ide)).await.unwrap().unwrap();
        query_started(connected_ide());

        let (old, new, later) = (diagnostic("old problem", 0), diagnostic("new problem", 2), diagnostic("later problem", 5));
        let uri = "file:///w/src/a.py";
        script.lock().files.insert(uri.into(), json!([{"uri": uri, "diagnostics": [old]}]));
        assert!(take_attachment(true).await.is_none());
        before_file_edited(Path::new("/w/src/a.py")).await;
        assert_eq!(script.lock().baseline_calls, 1);

        script.lock().workspace = json!([
            {"uri": uri, "diagnostics": [old, new]},
            {"uri": "file:///w/other.py", "diagnostics": [diagnostic("elsewhere", 1)]},
        ]);
        let (attachment, text) = take_attachment(true).await.unwrap();
        assert_eq!(attachment, json!({"type": "diagnostics", "files": [{"uri": uri, "diagnostics": [new]}], "isNew": true}));
        assert_eq!(
            text.as_deref(),
            Some("<new-diagnostics>The following new diagnostic issues were detected:\n\na.py:\n  \u{2718} [Line 3:5] new problem [E1] (fixture)</new-diagnostics>")
        );
        assert!(take_attachment(true).await.is_none());
        assert_eq!(script.lock().workspace_calls, 2);
        assert!(take_attachment(false).await.is_none());
        assert_eq!(script.lock().workspace_calls, 2);

        let (release, held) = oneshot::channel();
        {
            let mut script = script.lock();
            script.held = Some(held);
            script.workspace = json!([{"uri": uri, "diagnostics": [old, new, later]}]);
        }
        let started = std::time::Instant::now();
        assert!(take_attachment(true).await.is_none());
        assert!(started.elapsed() >= FETCH_TIMEOUT);
        assert!(take_attachment(true).await.is_none());
        assert_eq!(script.lock().workspace_calls, 3);
        release.send(()).unwrap();
        tokio::time::timeout(BOUND, async {
            while TRACKER.lock().fetch_in_flight.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let (attachment, _) = take_attachment(true).await.unwrap();
        assert_eq!(attachment["files"], json!([{"uri": uri, "diagnostics": [later]}]));
        assert_eq!(script.lock().workspace_calls, 4);

        query_started(connected_ide());
        assert!(take_attachment(true).await.is_none());
        assert_eq!(script.lock().workspace_calls, 4);

        tokio::time::timeout(BOUND, super::super::disconnect()).await.unwrap();
        server.abort();
        release_tracker();
    }

    #[tokio::test]
    async fn the_jetbrains_plugin_is_not_asked_for_baselines() {
        let _connection = super::super::TEST_CONNECTION.lock().await;
        OWNED_HERE.with(|owned| owned.set(true));
        let script = Arc::new(Mutex::new(Script::default()));
        let (ide, server) = fake_ide(JETBRAINS_PLUGIN, script.clone()).await;
        tokio::time::timeout(BOUND, super::super::connect(ide)).await.unwrap().unwrap();
        query_started(connected_ide());
        before_file_edited(Path::new("/w/src/a.py")).await;
        assert!(take_attachment(true).await.is_none());
        let calls = {
            let script = script.lock();
            (script.baseline_calls, script.workspace_calls)
        };
        assert_eq!(calls, (0, 0));
        tokio::time::timeout(BOUND, super::super::disconnect()).await.unwrap();
        server.abort();
        release_tracker();
    }

    #[test]
    fn uris_name_the_same_file_whatever_their_scheme() {
        assert_eq!(file_uri("/w/a.py"), "file:///w/a.py");
        assert_eq!(file_uri("C:\\w\\a.py"), "file:///C:/w/a.py");
        assert_eq!(normalize_uri("file:///w/src/../a.py"), normalize_uri("/w/a.py"));
        assert_eq!(normalize_uri("_claude_fs_right:/w/a.py/"), normalize_uri("/w/a.py"));
        assert_eq!(normalize_uri("file:///C:/w/a.py"), normalize_uri("C:/w/a.py"));
    }

    #[test]
    fn the_attachment_shows_only_well_formed_diagnostics() {
        let files = vec![
            json!({"uri": "file:///w/a.py", "diagnostics": [
                {"message": "kept", "severity": "information", "range": {"start": {"line": 1, "character": 2}}, "code": 7},
                {"severity": "Error", "range": {"start": {"line": 0, "character": 0}}},
            ]}),
            json!({"uri": "file:///w/b.py", "diagnostics": [{"message": "no range"}]}),
        ];
        assert_eq!(
            shown_files(&files),
            vec![json!({"uri": "file:///w/a.py", "diagnostics": [
                {"message": "kept", "severity": "Info", "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 2}}},
            ]})]
        );
    }
}
