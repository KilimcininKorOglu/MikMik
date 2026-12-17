use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::HookCommand;

const OFFER_TIMEOUT: Duration = Duration::from_millis(2000);

static FILLER: Mutex<Option<HookCommand>> = Mutex::new(None);

pub fn register(events: &serde_json::Map<String, Value>) {
    let mut filler = FILLER.lock().unwrap_or_else(|error| error.into_inner());
    *filler = None;
    let Some(Value::Array(matchers)) = events.get("HostWorktreeFill") else { return };
    let desktop = matches!(crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref(), Ok("claude-desktop" | "claude-desktop-3p"));
    if !desktop {
        return;
    }
    let first = matchers.first();
    let Some(id) = first.and_then(|matcher| matcher.get("hookCallbackIds")).and_then(Value::as_array).and_then(|ids| ids.first()).and_then(Value::as_str) else { return };
    let timeout = first.and_then(|matcher| matcher.get("timeout")).and_then(Value::as_f64).filter(|secs| *secs > 0.0);
    *filler = Some(HookCommand { kind: "callback".into(), command: id.to_string(), timeout, ..Default::default() });
}

pub async fn offered(session_id: &str, repo_root: &Path, worktree_path: &Path, branch: &str, commit: &str, cwd: &Path) -> bool {
    let Some(filler) = FILLER.lock().unwrap_or_else(|error| error.into_inner()).clone() else { return false };
    let on = |name: &str, default: bool| crate::config::growthbook_feature(name).map_or(default, |value| value.as_bool().unwrap_or(default));
    if !on("tengu_valiant_pelican", true) || !crate::config::growthbook_safe_gate("tengu_eager_balloon", true) || cfg!(windows) {
        return false;
    }
    let git_dir = repo_root.join(".git");
    let plain = git_dir.is_dir() && !git_dir.join("info").join("sparse-checkout").exists();
    if !plain || worktree_path.exists() || repo_root.join(".git").join("refs").join("heads").join(branch).exists() {
        return false;
    }
    let name = worktree_path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let input = json!({
        "session_id": session_id,
        "transcript_path": "",
        "cwd": cwd,
        "hook_event_name": "WorktreeCreate",
        "name": name,
        "step": "offer",
        "repository_root": repo_root,
        "worktree_path": worktree_path,
        "commit": commit,
    });
    let reply = crate::sdk_control::host::run_callback(&filler, &input, OFFER_TIMEOUT).await;
    if !reply.ok || reply.aborted {
        return false;
    }
    let Ok(answer) = serde_json::from_str::<Value>(&reply.body) else { return false };
    answer.pointer("/hookSpecificOutput/hookEventName").and_then(Value::as_str) == Some("WorktreeCreate")
        && answer.pointer("/hookSpecificOutput/worktreePath").and_then(Value::as_str) == Some(&worktree_path.to_string_lossy())
}
