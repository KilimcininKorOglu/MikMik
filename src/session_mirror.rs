use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

static ENABLED: AtomicBool = AtomicBool::new(false);
static PENDING: LazyLock<Mutex<Vec<(PathBuf, Value)>>> = LazyLock::new(|| Mutex::new(Vec::new()));

pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

pub fn note_row(path: &Path, row: &Value) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    if matches!(row.get("type").and_then(Value::as_str), Some("api-request" | "api-request-shape" | "api-request-blob")) {
        return;
    }
    if let Ok(mut pending) = PENDING.lock() {
        pending.push((path.to_path_buf(), row.clone()));
    }
}

fn starts_batch(group: &[Value], row: &Value) -> bool {
    let Some(last) = group.last() else { return false };
    let last_kind = last.get("type").and_then(Value::as_str);
    match row.get("type").and_then(Value::as_str) {
        // The summary of the tools a turn used leads its assistant message's batch.
        Some("tools-used" | "last-prompt" | "cost-state") => true,
        Some("assistant") => last_kind != Some("tools-used"),
        _ => false,
    }
}

pub fn flush() {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let rows = match PENDING.lock() {
        Ok(mut pending) => std::mem::take(&mut *pending),
        Err(_) => return,
    };
    let mut path: Option<PathBuf> = None;
    let mut group: Vec<Value> = Vec::new();
    let send = |path: &Option<PathBuf>, group: &mut Vec<Value>| {
        if let (Some(path), false) = (path, group.is_empty()) {
            let _ = crate::output::emit(&json!({"type": "transcript_mirror", "filePath": path, "entries": std::mem::take(group)}));
        }
    };
    for (file, row) in rows {
        if path.as_ref() != Some(&file) || starts_batch(&group, &row) {
            send(&path, &mut group);
            path = Some(file);
        }
        group.push(row);
    }
    send(&path, &mut group);
}
