use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Weak};

use super::manager::Manager;
use crate::skills::{debug_log_at, debug_log_line};

const PER_FILE: usize = 10;
const TOTAL: usize = 30;
const DELIVERED_FILES: usize = 500;
const RENDER_LIMIT: usize = 4000;

struct PendingSet {
    server: String,
    files: Vec<Value>,
}

#[derive(Default)]
struct Registry {
    pending: IndexMap<String, PendingSet>,
    delivered: IndexMap<String, HashSet<String>>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

fn key(diagnostic: &Value) -> String {
    let or_null = |value: Option<&Value>| value.filter(|value| !value.is_null() && value.as_str() != Some("")).cloned().unwrap_or(Value::Null);
    json!({
        "message": diagnostic.get("message"),
        "severity": diagnostic.get("severity"),
        "range": diagnostic.get("range"),
        "source": or_null(diagnostic.get("source")),
        "code": or_null(diagnostic.get("code")),
    })
    .to_string()
}

fn rank(diagnostic: &Value) -> u8 {
    match diagnostic.get("severity").and_then(Value::as_str) {
        Some("Error") => 1,
        Some("Warning") => 2,
        Some("Info") => 3,
        _ => 4,
    }
}

fn register(server: &str, files: Vec<Value>) {
    let id = uuid::Uuid::new_v4().to_string();
    debug_log_line(&format!("LSP Diagnostics: Registering {} diagnostic file(s) from {server} (ID: {id})", files.len()));
    REGISTRY.lock().pending.insert(id, PendingSet { server: server.to_string(), files });
}

pub(crate) fn clear_delivered_for_file(path: &str) {
    if REGISTRY.lock().delivered.shift_remove(path).is_some() {
        debug_log_line(&format!("LSP Diagnostics: Clearing delivered diagnostics for {path}"));
    }
}

pub(crate) fn clear_pending_for_file(path: &str) {
    let mut registry = REGISTRY.lock();
    let mut purged = 0;
    registry.pending.retain(|_, set| {
        let before = set.files.len();
        set.files.retain(|file| file.get("uri").and_then(Value::as_str) != Some(path));
        if set.files.len() != before {
            purged += 1;
        }
        !set.files.is_empty()
    });
    if purged > 0 {
        debug_log_line(&format!("LSP Diagnostics: Purged {purged} pending entry(ies) referencing {path}"));
    }
}

fn take_pending() -> Option<(String, Vec<Value>)> {
    let mut registry = REGISTRY.lock();
    let mut servers: Vec<String> = Vec::new();
    let mut all: Vec<Value> = Vec::new();
    for set in registry.pending.values() {
        all.extend(set.files.iter().cloned());
        if !servers.contains(&set.server) {
            servers.push(set.server.clone());
        }
    }
    registry.pending.clear();
    if all.is_empty() {
        return None;
    }
    let mut by_file: IndexMap<String, (Vec<Value>, HashSet<String>)> = IndexMap::new();
    for file in all {
        let uri = file.get("uri").and_then(Value::as_str).unwrap_or_default().to_string();
        let previously: HashSet<String> = match registry.delivered.shift_remove(&uri) {
            Some(keys) => {
                registry.delivered.insert(uri.clone(), keys.clone());
                keys
            }
            None => HashSet::new(),
        };
        let entry = by_file.entry(uri).or_insert_with(|| (Vec::new(), HashSet::new()));
        for diagnostic in file.get("diagnostics").and_then(Value::as_array).into_iter().flatten() {
            let key = key(diagnostic);
            if entry.1.contains(&key) || previously.contains(&key) {
                continue;
            }
            entry.1.insert(key);
            entry.0.push(diagnostic.clone());
        }
    }
    let mut delivered_count = 0;
    let mut files = Vec::new();
    for (uri, (mut diagnostics, _)) in by_file {
        if diagnostics.is_empty() {
            continue;
        }
        diagnostics.sort_by_key(rank);
        diagnostics.truncate(PER_FILE);
        diagnostics.truncate(TOTAL - delivered_count);
        delivered_count += diagnostics.len();
        if diagnostics.is_empty() {
            continue;
        }
        let keys = registry.delivered.entry(uri.clone()).or_default();
        keys.extend(diagnostics.iter().map(key));
        let current = registry.delivered.shift_remove(&uri).unwrap_or_default();
        registry.delivered.insert(uri.clone(), current);
        while registry.delivered.len() > DELIVERED_FILES {
            registry.delivered.shift_remove_index(0);
        }
        files.push(json!({"uri": uri, "diagnostics": diagnostics}));
    }
    if files.is_empty() {
        debug_log_line("LSP Diagnostics: No new diagnostics to deliver (all filtered by deduplication)");
        return None;
    }
    debug_log_line(&format!(
        "LSP Diagnostics: Delivering {} file(s) with {delivered_count} diagnostic(s) from {} server(s)",
        files.len(),
        servers.len()
    ));
    Some((servers.join(", "), files))
}

fn severity_name(severity: Option<&Value>) -> &'static str {
    match severity.and_then(Value::as_i64) {
        Some(2) => "Warning",
        Some(3) => "Info",
        Some(4) => "Hint",
        _ => "Error",
    }
}

fn code_text(code: &Value) -> String {
    match code {
        Value::String(text) => text.clone(),
        Value::Number(number) => match number.as_f64() {
            Some(float) if float.fract() == 0.0 && float.abs() < 1e21 => format!("{}", float as i64),
            _ => number.to_string(),
        },
        Value::Object(_) => "[object Object]".into(),
        other => other.to_string(),
    }
}

fn files_of(uri: &str, diagnostics: &[Value]) -> Vec<Value> {
    let path = if uri.starts_with("file://") {
        super::uri::file_url_to_path(uri).unwrap_or_else(|error| {
            debug_log_at("ERROR", &format!("Failed to convert URI to file path: {uri}. Error: {error}. Using original URI as fallback."));
            uri.to_string()
        })
    } else {
        uri.to_string()
    };
    let position = |value: Option<&Value>| json!({
        "line": value.and_then(|value| value.get("line")).cloned().unwrap_or(Value::Null),
        "character": value.and_then(|value| value.get("character")).cloned().unwrap_or(Value::Null),
    });
    let converted: Vec<Value> = diagnostics
        .iter()
        .map(|diagnostic| {
            let range = diagnostic.get("range");
            let mut out = Map::new();
            out.insert("message".into(), diagnostic.get("message").cloned().unwrap_or(Value::Null));
            out.insert("severity".into(), json!(severity_name(diagnostic.get("severity"))));
            out.insert("range".into(), json!({
                "start": position(range.and_then(|range| range.get("start"))),
                "end": position(range.and_then(|range| range.get("end"))),
            }));
            if let Some(source) = diagnostic.get("source").filter(|source| !source.is_null()) {
                out.insert("source".into(), source.clone());
            }
            if let Some(code) = diagnostic.get("code").filter(|code| !code.is_null()) {
                out.insert("code".into(), json!(code_text(code)));
            }
            Value::Object(out)
        })
        .collect();
    vec![json!({"uri": path, "diagnostics": converted})]
}

pub(crate) fn listen(manager: &Arc<Manager>) {
    let weak: Weak<Manager> = Arc::downgrade(manager);
    for (name, server) in manager.servers() {
        if server.config.diagnostics == Some(false) {
            debug_log_line(&format!("Diagnostics disabled for {name}, skipping"));
            continue;
        }
        let server_name = name.clone();
        let plugin_source = server.config.plugin_source.clone();
        let manager = weak.clone();
        server.on_notification(
            "textDocument/publishDiagnostics",
            Arc::new(move |params: Value| {
                let (Some(uri), Some(diagnostics)) =
                    (params.get("uri").and_then(Value::as_str), params.get("diagnostics").and_then(Value::as_array))
                else {
                    debug_log_at("ERROR", &format!("LSP server {server_name} sent invalid diagnostic params (missing uri or diagnostics): {params}"));
                    return;
                };
                debug_log_line(&format!("Received diagnostics from {server_name}: {} diagnostic(s) for {uri}", diagnostics.len()));
                if let Some(version) = params.get("version").and_then(Value::as_i64) {
                    let current = manager.upgrade().and_then(|manager| manager.document_version(uri));
                    if let Some(current) = current.filter(|current| version < *current) {
                        debug_log_line(&format!(
                            "LSP Diagnostics: Dropping stale publishDiagnostics from {server_name} for {uri} (server v{version} < current v{current})"
                        ));
                        return;
                    }
                }
                if diagnostics.is_empty() {
                    debug_log_line(&format!("Skipping empty diagnostics from {server_name} for {uri}"));
                    return;
                }
                register(&server_name, files_of(uri, diagnostics));
                crate::plugin_usage::record(&plugin_source);
            }),
        );
        debug_log_line(&format!("Registered diagnostics handler for {name}"));
    }
}

fn icon(severity: Option<&str>) -> &'static str {
    match severity {
        Some("Error") => "\u{2718}",
        Some("Warning") => "\u{26A0}",
        Some("Info") => "\u{2139}",
        Some("Hint") => "\u{2605}",
        _ => "\u{25CF}",
    }
}

pub(crate) fn render(files: &[Value]) -> String {
    let sections: Vec<String> = files
        .iter()
        .map(|file| {
            let uri = file.get("uri").and_then(Value::as_str).unwrap_or_default();
            let name = uri.rsplit('/').next().filter(|name| !name.is_empty()).unwrap_or(uri);
            let lines: Vec<String> = file
                .get("diagnostics")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|diagnostic| {
                    let start = diagnostic.pointer("/range/start");
                    let number = |key: &str| start.and_then(|start| start.get(key)).and_then(Value::as_i64).unwrap_or(0) + 1;
                    let code = diagnostic.get("code").and_then(Value::as_str).filter(|code| !code.is_empty()).map(|code| format!(" [{code}]")).unwrap_or_default();
                    let source = diagnostic.get("source").and_then(Value::as_str).filter(|source| !source.is_empty()).map(|source| format!(" ({source})")).unwrap_or_default();
                    format!(
                        "  {} [Line {}:{}] {}{code}{source}",
                        icon(diagnostic.get("severity").and_then(Value::as_str)),
                        number("line"),
                        number("character"),
                        diagnostic.get("message").and_then(Value::as_str).unwrap_or_default(),
                    )
                })
                .collect();
            format!("{name}:\n{}", lines.join("\n"))
        })
        .collect();
    let mut body = sections.join("\n\n");
    let units: Vec<u16> = body.encode_utf16().collect();
    if units.len() > RENDER_LIMIT {
        body = String::from_utf16_lossy(&units[..RENDER_LIMIT - 12]) + "\u{2026}[truncated]";
    }
    format!("<new-diagnostics>The following new diagnostic issues were detected:\n\n{body}</new-diagnostics>")
}

pub(crate) fn take_attachments(can_edit: bool) -> Vec<(Value, String)> {
    if !can_edit {
        return Vec::new();
    }
    let Some((_server, files)) = take_pending() else { return Vec::new() };
    let text = render(&files);
    vec![(json!({"type": "diagnostics", "files": files, "isNew": true}), text)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendering_matches_the_reference() {
        let files = vec![json!({"uri": "/w/src/a.py", "diagnostics": [
            {"message": "undefined name 'x'", "severity": "Error", "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 5}}, "source": "fixture", "code": "E1"},
            {"message": "unused", "severity": "Hint", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}},
        ]})];
        assert_eq!(
            render(&files),
            "<new-diagnostics>The following new diagnostic issues were detected:\n\na.py:\n  \u{2718} [Line 3:5] undefined name 'x' [E1] (fixture)\n  \u{2605} [Line 1:1] unused</new-diagnostics>"
        );
    }

    #[test]
    fn published_diagnostics_take_the_registry_shape() {
        let files = files_of("file:///w/a%20b.py", &[json!({"message": "m", "severity": 2, "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 3}}, "code": 7})]);
        assert_eq!(files[0]["uri"], "/w/a b.py");
        let diagnostic = &files[0]["diagnostics"][0];
        assert_eq!(diagnostic["severity"], "Warning");
        assert_eq!(diagnostic["code"], "7");
        assert!(diagnostic.get("source").is_none());
        let keys: Vec<&str> = diagnostic.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["message", "severity", "range", "code"]);
    }
}
