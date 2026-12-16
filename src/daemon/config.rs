use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_BYTES: u64 = 1_048_576;
const SCHEDULED_DELETES: &str = "scheduledDeletes";
pub const TASK_PERMISSION_MODES: [&str; 6] = ["dontAsk", "auto", "default", "acceptEdits", "plan", "bypassPermissions"];
const MAX_RUN_MINUTES: f64 = 10_080.0;
pub const REMOVE_NOTE: &str = "Removing a scheduled task doesn't delete transcripts of its past runs on this computer, or anything Anthropic stored from those runs.";

pub fn default_path() -> PathBuf {
    crate::config::config_dir().join("daemon.json")
}

pub fn read(path: &Path) -> Result<Map<String, Value>, String> {
    let text = match std::fs::metadata(path) {
        Ok(meta) => {
            if !meta.is_file() || meta.len() > MAX_BYTES {
                return Err(format!(
                    "{} is not a regular file (or exceeds 1MiB); refusing read-modify-write",
                    path.display()
                ));
            }
            match std::fs::read_to_string(path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(error) => return Err(error.to_string()),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.to_string()),
    };
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Ok(Map::new()),
        Err(_) => Err(format!("daemon.json is malformed: {}", path.display())),
    }
}

pub fn modify(path: &Path, change: impl FnOnce(&mut Map<String, Value>) -> bool) -> Result<(), String> {
    let parent_exists = path.parent().is_some_and(Path::is_dir);
    let _lock = if parent_exists {
        let options = crate::lockfile::Options {
            stale: Duration::from_secs(10),
            retries: 18,
            min_timeout: Duration::from_millis(100),
            max_timeout: Duration::from_millis(1000),
            ..crate::lockfile::Options::default()
        };
        match crate::lockfile::lock(path, &options) {
            Ok(lock) => Some(lock),
            Err(error) if crate::lockfile::is_locked(&error) => {
                return Err(format!(
                    "{shown} is being changed by another Claude Code process. Nothing was saved. Try again, or delete {shown}.lock if no other Claude Code process is running.",
                    shown = path.display()
                ));
            }
            Err(error) => return Err(format!("Couldn't lock {} ({error}). Nothing was saved. Try again.", path.display())),
        }
    } else {
        crate::skills::debug_log_at(
            "WARN",
            &format!("[daemon-config] lock unavailable (absent); changing {} without it", path.display()),
        );
        None
    };
    let mut config = read(path)?;
    if !change(&mut config) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let text = format!("{}\n", serde_json::to_string_pretty(&Value::Object(config)).unwrap_or_default());
    write_atomic(path, text.as_bytes()).map_err(|error| error.to_string())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("daemon.json");
    let temp = parent.join(format!("{name}.tmp.{}.{}", std::process::id(), uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn scheduled_entry(config: &Map<String, Value>) -> Map<String, Value> {
    let mut entry = match config.get("scheduled") {
        Some(Value::Array(items)) => items.first().and_then(Value::as_object).cloned().unwrap_or_default(),
        Some(Value::Object(entry)) => entry.clone(),
        _ => Map::new(),
    };
    if !entry.get("tasks").is_some_and(Value::is_array) {
        entry.insert("tasks".into(), json!([]));
    }
    entry
}

fn set_scheduled(config: &mut Map<String, Value>, entry: Map<String, Value>) {
    match config.get_mut("scheduled") {
        Some(Value::Array(items)) if !items.is_empty() => items[0] = Value::Object(entry),
        _ => {
            config.insert("scheduled".into(), Value::Object(entry));
        }
    }
}

pub fn validate_task(task: &Value) -> Option<Map<String, Value>> {
    const KEYS: [&str; 9] =
        ["id", "cron", "prompt", "directory", "enabled", "permissionMode", "model", "runTimeoutMinutes", "maxQueued"];
    let task = task.as_object()?;
    if task.keys().any(|key| !KEYS.contains(&key.as_str())) {
        return None;
    }
    let text = |key: &str| task.get(key).and_then(Value::as_str).filter(|value| !value.is_empty());
    let mut out = Map::new();
    out.insert("id".into(), json!(text("id")?));
    let cron = text("cron")?;
    if !crate::tools::cron::is_valid_cron(cron) {
        return None;
    }
    out.insert("cron".into(), json!(cron));
    out.insert("prompt".into(), json!(text("prompt")?));
    out.insert("directory".into(), json!(text("directory")?));
    out.insert("enabled".into(), match task.get("enabled") {
        None => json!(true),
        Some(Value::Bool(enabled)) => json!(enabled),
        Some(_) => return None,
    });
    let mode = match task.get("permissionMode") {
        None => "dontAsk",
        Some(Value::String(mode)) if mode == "manual" => "default",
        Some(Value::String(mode)) if TASK_PERMISSION_MODES.contains(&mode.as_str()) => mode.as_str(),
        Some(_) => return None,
    };
    out.insert("permissionMode".into(), json!(mode));
    match task.get("model") {
        None => {}
        Some(Value::String(model)) => {
            out.insert("model".into(), json!(model));
        }
        Some(_) => return None,
    }
    let minutes = match task.get("runTimeoutMinutes") {
        None => json!(30),
        Some(value) => {
            let minutes = value.as_f64()?;
            if minutes <= 0.0 || minutes > MAX_RUN_MINUTES {
                return None;
            }
            value.clone()
        }
    };
    out.insert("runTimeoutMinutes".into(), minutes);
    let queued = match task.get("maxQueued") {
        None => json!(1),
        Some(value) => {
            let queued = value.as_f64()?;
            if queued <= 0.0 || queued.fract() != 0.0 {
                return None;
            }
            value.clone()
        }
    };
    out.insert("maxQueued".into(), queued);
    Some(out)
}

pub fn scheduled_tasks(path: &Path) -> Result<Vec<Map<String, Value>>, String> {
    let config = read(path)?;
    if !config.contains_key("scheduled") {
        return Ok(Vec::new());
    }
    let entry = scheduled_entry(&config);
    Ok(entry
        .get("tasks")
        .and_then(Value::as_array)
        .map(|tasks| tasks.iter().filter_map(validate_task).collect())
        .unwrap_or_default())
}

fn task_is(task: &Value, id: &str) -> bool {
    task.get("id").and_then(Value::as_str) == Some(id)
}

pub fn remove_scheduled(path: &Path, id: &str) -> Result<bool, String> {
    let mut removed = false;
    let default_file = same_path(path, &default_path());
    modify(path, |config| {
        if !config.contains_key("scheduled") {
            return false;
        }
        let mut entry = scheduled_entry(config);
        let tasks = entry.get("tasks").and_then(Value::as_array).cloned().unwrap_or_default();
        let kept: Vec<Value> = tasks.iter().filter(|task| !task_is(task, id)).cloned().collect();
        if kept.len() == tasks.len() {
            return false;
        }
        if kept.is_empty() {
            match config.get_mut("scheduled") {
                Some(Value::Array(items)) if items.len() > 1 => {
                    items.remove(0);
                }
                _ => {
                    config.remove("scheduled");
                }
            }
        } else {
            entry.insert("tasks".into(), Value::Array(kept));
            set_scheduled(config, entry);
        }
        if default_file {
            let mut deletes = config.get(SCHEDULED_DELETES).and_then(Value::as_array).cloned().unwrap_or_default();
            deletes.push(json!({"id": id, "requestedAt": crate::transcript::now_iso()}));
            config.insert(SCHEDULED_DELETES.into(), Value::Array(deletes));
        }
        removed = true;
        true
    })?;
    Ok(removed)
}

fn same_path(a: &Path, b: &Path) -> bool {
    let absolute = |path: &Path| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(path)
        }
    };
    absolute(a) == absolute(b)
}
