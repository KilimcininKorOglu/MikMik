use serde_json::{Map, Value};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::super::start::Log;

static FILENAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_-]{0,62}\.(py|sh)$").expect("pattern"));
const EVENTS: [&str; 9] = ["Stop", "SubagentStop", "UserPromptSubmit", "SessionStart", "SessionEnd", "PreToolUse", "PostToolUse", "PreCompact", "Notification"];
const SCRIPT_MAX: usize = 131_072;
const CHECKPOINT_HOOKS: [(&str, &str); 5] = [
    ("stop-hook-worktree-checkpoint.py", "Stop"),
    ("session-start-worktree-restore.py", "SessionStart"),
    ("stop-hook-scn-checkpoint.py", "Stop"),
    ("session-start-scn-restore.py", "SessionStart"),
    ("session-end-checkpoint.sh", "SessionEnd"),
];

fn shown(value: Option<&Value>) -> String {
    let text = value.map_or_else(|| "undefined".to_string(), |v| v.to_string());
    let bytes = text.len();
    if bytes <= 200 {
        return text;
    }
    let units: Vec<u16> = text.encode_utf16().take(200).collect();
    format!("{}\u{2026} (+{} bytes)", String::from_utf16_lossy(&units), bytes - 200)
}

pub(super) fn refusal(hooks: &Value) -> Option<String> {
    let Some(entries) = hooks.as_array() else {
        return Some(format!("launcher_hooks: not an array (got {})", shown(Some(hooks))));
    };
    let mut names: Vec<String> = Vec::new();
    for (at, entry) in entries.iter().enumerate() {
        if !(entry.is_object() || entry.is_array()) {
            return Some(format!("launcher_hooks[{at}]: not an object (got {})", shown(Some(entry))));
        }
        let event = entry.get("event");
        if !event.and_then(Value::as_str).is_some_and(|e| EVENTS.contains(&e)) {
            return Some(format!("launcher_hooks[{at}]: unknown event {}", shown(event)));
        }
        let filename = entry.get("filename");
        let Some(name) = filename.and_then(Value::as_str).filter(|name| FILENAME.is_match(name)) else {
            return Some(format!("launcher_hooks[{at}]: invalid filename {}", shown(filename)));
        };
        let lower = name.to_lowercase();
        if names.contains(&lower) {
            return Some(format!("launcher_hooks[{at}]: duplicate filename {} (case-insensitive)", Value::from(name)));
        }
        names.push(lower);
        let size = entry.get("script").and_then(Value::as_str).map_or(0, str::len);
        if size == 0 || size > SCRIPT_MAX {
            return Some(format!("launcher_hooks[{at}] {}: script size {size} out of range (1..{SCRIPT_MAX})", Value::from(name)));
        }
    }
    None
}

pub(super) fn has_checkpoint_hook(hooks: Option<&Value>) -> bool {
    hooks.and_then(Value::as_array).is_some_and(|entries| {
        entries.iter().any(|entry| {
            let name = entry.get("filename").and_then(Value::as_str);
            let event = entry.get("event").and_then(Value::as_str);
            CHECKPOINT_HOOKS.iter().any(|(file, on)| Some(*file) == name && Some(*on) == event)
        })
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Written {
    pub settings: PathBuf,
    pub registered: bool,
}

fn write_new(path: &Path, content: &str, mode: u32) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(path)?;
    file.write_all(content.as_bytes())
}

fn stage(config_dir: &Path, hooks: &Value, written: &mut Vec<PathBuf>, log: &Log) -> Result<Option<Map<String, Value>>, String> {
    if let Some(why) = refusal(hooks) {
        log.line(&format!("[runner:session] launcher_hooks validation failed \u{2014} dropping (CCR deploy regression, session continues without CCR-supplied hooks): {why}"));
        return Ok(None);
    }
    let folder = config_dir.join("hooks");
    match std::fs::symlink_metadata(&folder) {
        Ok(meta) if !meta.is_dir() => {
            log.line(&format!("[runner:session] {} exists and is not a plain directory \u{2014} not following", folder.display()));
            return Ok(None);
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("lstat {}: {error}", folder.display())),
    }
    let staged = folder.join(".ccr-launcher");
    match std::fs::remove_dir_all(&staged) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(format!("rm {}: {error}", staged.display())),
        _ => {}
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&staged).map_err(|error| format!("mkdir {}: {error}", staged.display()))?;
    let mut settings = Map::new();
    for entry in hooks.as_array().into_iter().flatten() {
        let name = entry["filename"].as_str().unwrap_or_default();
        let path = staged.join(name);
        written.push(path.clone());
        write_new(&path, entry["script"].as_str().unwrap_or_default(), 0o700).map_err(|error| format!("writeFile {}: {error}", path.display()))?;
        let event = entry["event"].as_str().unwrap_or_default();
        let registered = serde_json::json!({ "matcher": "", "hooks": [{ "type": "command", "command": path.to_string_lossy(), "args": [] }] });
        settings.entry(event.to_string()).or_insert_with(|| Value::Array(Vec::new())).as_array_mut().expect("array").push(registered);
    }
    Ok(Some(settings))
}

pub(super) fn write(config_dir: &Path, hooks: &Value, written: &mut Vec<PathBuf>, log: &Log) -> Result<Option<Written>, String> {
    let empty = hooks.as_array().is_some_and(Vec::is_empty);
    let staged = if empty { None } else { stage(config_dir, hooks, written, log)? };
    let Some(staged) = staged else { return Ok(None) };
    let events = staged.len();
    let text = serde_json::to_string_pretty(&serde_json::json!({ "hooks": staged })).expect("json");
    let path = config_dir.join("launcher-settings.json");
    written.push(path.clone());
    write_new(&path, &text, 0o600).map_err(|error| format!("writeFile {}: {error}", path.display()))?;
    log.debug(&format!("[runner:session] Wrote {} ({events} launcher hook event(s), autoMode block absent)", path.display()));
    Ok(Some(Written { settings: path, registered: true }))
}

pub(super) fn review_refusal(id: &str, why: &str) -> String {
    format!("Session {id} is a code review and is not started: the service sent launcher hooks that this runner cannot accept ({why}), and a code review needs them. That is a fault of the service, or an event newer than this runner's build.")
}

pub(super) fn review_not_set_up(id: &str) -> String {
    format!("Session {id} is a code review and is not started: the launcher hooks that the service sent for it could not be set up, and a code review does not go on without them. The [runner:session] line before this one says why.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_launcher_hook_list_is_refused_whole_for_one_bad_entry() {
        let good = json!({ "event": "Stop", "filename": "stop.sh", "script": "echo hi" });
        assert_eq!(refusal(&json!([good])), None);
        assert_eq!(refusal(&json!({})).as_deref(), Some("launcher_hooks: not an array (got {})"));
        assert_eq!(refusal(&json!([good, 3])).as_deref(), Some("launcher_hooks[1]: not an object (got 3)"));
        assert_eq!(refusal(&json!([{ "filename": "a.sh" }])).as_deref(), Some("launcher_hooks[0]: unknown event undefined"));
        assert_eq!(refusal(&json!([{ "event": "Stop", "filename": "../a.sh" }])).as_deref(), Some("launcher_hooks[0]: invalid filename \"../a.sh\""));
        assert_eq!(
            refusal(&json!([good, { "event": "Stop", "filename": "STOP.sh", "script": "x" }])).as_deref(),
            Some("launcher_hooks[1]: duplicate filename \"STOP.sh\" (case-insensitive)")
        );
        assert_eq!(refusal(&json!([{ "event": "Stop", "filename": "a.py", "script": "" }])).as_deref(), Some("launcher_hooks[0] \"a.py\": script size 0 out of range (1..131072)"));
        assert!(has_checkpoint_hook(Some(&json!([{ "event": "SessionEnd", "filename": "session-end-checkpoint.sh" }]))));
        assert!(!has_checkpoint_hook(Some(&json!([{ "event": "Stop", "filename": "session-end-checkpoint.sh" }]))));
    }

    #[test]
    fn server_hooks_are_staged_and_registered_for_the_child() {
        let dir = std::env::temp_dir().join(format!("claude-runner-launcher-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = Log::quiet();
        let mut written = Vec::new();
        assert_eq!(write(&dir, &json!([]), &mut written, &log).unwrap(), None);
        let hooks = json!([
            { "event": "Stop", "filename": "stop.sh", "script": "#!/bin/sh\necho stop\n" },
            { "event": "SessionStart", "filename": "start.py", "script": "print(1)\n" },
            { "event": "Stop", "filename": "again.sh", "script": "true\n" }
        ]);
        let done = write(&dir, &hooks, &mut written, &log).unwrap().unwrap();
        assert_eq!(done, Written { settings: dir.join("launcher-settings.json"), registered: true });
        let staged = dir.join("hooks/.ccr-launcher");
        assert_eq!(std::fs::read_to_string(staged.join("stop.sh")).unwrap(), "#!/bin/sh\necho stop\n");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(staged.join("stop.sh")).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&done.settings).unwrap().permissions().mode() & 0o777, 0o600);
        let settings: Value = serde_json::from_str(&std::fs::read_to_string(&done.settings).unwrap()).unwrap();
        let command = |name: &str| staged.join(name).to_string_lossy().into_owned();
        assert_eq!(
            settings,
            json!({ "hooks": {
                "Stop": [
                    { "matcher": "", "hooks": [{ "type": "command", "command": command("stop.sh"), "args": [] }] },
                    { "matcher": "", "hooks": [{ "type": "command", "command": command("again.sh"), "args": [] }] }
                ],
                "SessionStart": [{ "matcher": "", "hooks": [{ "type": "command", "command": command("start.py"), "args": [] }] }]
            }})
        );
        assert_eq!(write(&dir, &json!("nope"), &mut written, &log).unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
