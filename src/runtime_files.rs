use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const RUNTIME_GLOBS: [&str; 10] = [
    "**/.claude/scheduled_tasks.lock",
    "**/.claude/scheduled_tasks.json",
    "**/.claude/routines/.state/",
    "**/.claude/worktrees/",
    "**/.claude/checkpoints/",
    "**/.claude/mailbox/",
    "**/.claude/agent-registry.json",
    "**/.claude/agent-memory-local",
    "**/.claude/first-run",
    "**/.claude/assistant-daemon-state.json",
];

pub const MARKER: &str = "# claude-code-runtime";

pub fn block() -> String {
    let mut lines = vec![MARKER];
    lines.extend(RUNTIME_GLOBS);
    lines.push("");
    lines.join("\n")
}

static ENSURED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn claim(key: String) -> bool {
    let mut held = ENSURED.lock().unwrap_or_else(|poison| poison.into_inner());
    held.get_or_insert_with(HashSet::new).insert(key)
}

fn git_dir(dir: &Path) -> Option<PathBuf> {
    let root = dir.ancestors().find(|candidate| std::fs::symlink_metadata(candidate.join(".git")).is_ok())?;
    let dot_git = root.join(".git");
    if std::fs::metadata(&dot_git).ok()?.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        if let Some(target) = text.trim().strip_prefix("gitdir:") {
            let target = target.trim();
            if target.contains('\0') {
                return None;
            }
            return Some(root.join(target));
        }
    }
    Some(dot_git)
}

fn common_dir(git_dir: &Path) -> PathBuf {
    let named = std::fs::read_to_string(git_dir.join("commondir")).ok().map(|text| text.trim().to_string()).filter(|text| !text.is_empty() && !text.contains('\0'));
    match named {
        Some(path) => git_dir.join(path),
        None => git_dir.to_path_buf(),
    }
}

pub fn ensure_excluded(dir: &Path) {
    if !claim(format!("claude_runtime_exclude_ensured:{}", dir.display())) {
        return;
    }
    if let Err(error) = exclude_block(dir) {
        crate::skills::debug_log_line(&format!("ensureClaudeRuntimeFilesExcluded: {error}"));
    }
}

fn exclude_block(dir: &Path) -> io::Result<()> {
    let Some(git) = git_dir(dir) else { return Ok(()) };
    let info = common_dir(&git).join("info");
    let exclude = info.join("exclude");
    let mut existing = String::new();
    match std::fs::read_to_string(&exclude) {
        Ok(text) => {
            if text.contains(MARKER) {
                return Ok(());
            }
            existing = text;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => match std::fs::create_dir(&info) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        },
        Err(error) => return Err(error),
    }
    let lead = if !existing.is_empty() && !existing.ends_with('\n') { "\n" } else { "" };
    let mut file = std::fs::OpenOptions::new().append(true).create(true).open(&exclude)?;
    file.write_all(format!("{lead}{}", block()).as_bytes())
}

pub fn scheduler_lock_path(dir: &Path) -> PathBuf {
    dir.join(".claude").join("scheduled_tasks.lock")
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LockBody {
    session_id: String,
    pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    proc_start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    machine_hash: Option<String>,
    acquired_at: i64,
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    crate::platform::process_exists(pid as i32)
}

fn read_lock(dir: &Path) -> Option<LockBody> {
    serde_json::from_str(&std::fs::read_to_string(scheduler_lock_path(dir)).ok()?).ok()
}

fn create_lock(dir: &Path, body: &LockBody) -> io::Result<bool> {
    let path = scheduler_lock_path(dir);
    let text = serde_json::to_string(body).map_err(io::Error::other)?;
    let write = |path: &Path| std::fs::OpenOptions::new().write(true).create_new(true).open(path).and_then(|mut file| file.write_all(text.as_bytes()));
    match write(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path.parent().unwrap_or(dir))?;
            match write(&path) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

#[derive(Default)]
pub struct SchedulerLock {
    owner: Option<String>,
    last_blocked_by: Option<String>,
}

static HELD: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

extern "C" fn release_at_exit() {
    let held = std::mem::take(&mut *HELD.lock().unwrap_or_else(|poison| poison.into_inner()));
    for (dir, session) in held {
        release_for(&dir, &session, std::process::id());
    }
}

fn register_cleanup(dir: &Path, session: &str) {
    let mut held = HELD.lock().unwrap_or_else(|poison| poison.into_inner());
    if held.is_empty() {
        // SAFETY: `release_at_exit` is an `extern "C"` function with no arguments.
        unsafe { libc::atexit(release_at_exit) };
    }
    held.retain(|(held_dir, _)| held_dir != dir);
    held.push((dir.to_path_buf(), session.to_string()));
}

impl SchedulerLock {
    pub fn acquire(&mut self, dir: &Path, session: &str) -> io::Result<bool> {
        ensure_excluded(dir);
        let body = LockBody { session_id: session.to_string(), pid: std::process::id(), proc_start: None, machine_hash: None, acquired_at: chrono::Utc::now().timestamp_millis() };
        if create_lock(dir, &body)? {
            self.last_blocked_by = None;
            self.owner = Some(session.to_string());
            register_cleanup(dir, session);
            crate::skills::debug_log_line(&format!("[ScheduledTasks] acquired scheduler lock (PID {})", body.pid));
            return Ok(true);
        }
        let current = read_lock(dir);
        if let Some(held) = &current {
            if held.session_id == session {
                if held.pid != body.pid || self.owner.is_none() {
                    std::fs::write(scheduler_lock_path(dir), serde_json::to_string(&body).map_err(io::Error::other)?)?;
                    self.owner = Some(session.to_string());
                    register_cleanup(dir, session);
                }
                return Ok(true);
            }
            if pid_alive(held.pid) {
                if self.last_blocked_by.as_deref() != Some(held.session_id.as_str()) {
                    self.last_blocked_by = Some(held.session_id.clone());
                    crate::skills::debug_log_line(&format!("[ScheduledTasks] scheduler lock held by session {} (PID {})", held.session_id, held.pid));
                }
                return Ok(false);
            }
            crate::skills::debug_log_line(&format!("[ScheduledTasks] recovering stale scheduler lock from PID {}", held.pid));
        }
        let _ = std::fs::remove_file(scheduler_lock_path(dir));
        if create_lock(dir, &body)? {
            self.last_blocked_by = None;
            self.owner = Some(session.to_string());
            register_cleanup(dir, session);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn release(&mut self, dir: &Path) {
        let Some(owner) = self.owner.take() else { return };
        self.last_blocked_by = None;
        release_for(dir, &owner, std::process::id());
        HELD.lock().unwrap_or_else(|poison| poison.into_inner()).retain(|(held_dir, _)| held_dir != dir);
    }
}

fn release_for(dir: &Path, owner: &str, pid: u32) {
    let Some(held) = read_lock(dir) else { return };
    if held.session_id != owner || (held.pid != pid && pid_alive(held.pid)) {
        return;
    }
    if std::fs::remove_file(scheduler_lock_path(dir)).is_ok() {
        crate::skills::debug_log_line("[ScheduledTasks] released scheduler lock");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::util::test_kit::scratch;

    fn repo() -> PathBuf {
        let dir = scratch("runtime-files");
        std::fs::create_dir_all(dir.join(".git").join("info")).unwrap();
        std::fs::write(dir.join(".git").join("info").join("exclude"), "# git ls-files\n*~").unwrap();
        dir
    }

    #[test]
    fn the_block_is_the_marker_and_the_ten_globs() {
        let text = block();
        assert!(text.starts_with("# claude-code-runtime\n**/.claude/scheduled_tasks.lock\n**/.claude/scheduled_tasks.json\n"));
        assert!(text.ends_with("**/.claude/assistant-daemon-state.json\n"));
        assert_eq!(text.lines().count(), 11);
    }

    #[test]
    fn exclude_appends_once_after_a_newline_for_a_file_without_one() {
        let dir = repo();
        exclude_block(&dir).unwrap();
        let text = std::fs::read_to_string(dir.join(".git/info/exclude")).unwrap();
        assert!(text.starts_with("# git ls-files\n*~\n# claude-code-runtime\n"), "{text}");
        exclude_block(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(".git/info/exclude")).unwrap(), text);
    }

    #[test]
    fn exclude_makes_a_missing_info_folder_and_follows_commondir() {
        let main = scratch("runtime-files");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        let linked = scratch("runtime-files");
        let admin = main.join(".git/worktrees/w");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(linked.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        exclude_block(&linked).unwrap();
        let text = std::fs::read_to_string(main.join(".git/info/exclude")).unwrap();
        assert_eq!(text, block());
    }

    #[test]
    fn a_folder_outside_git_gets_nothing() {
        let dir = scratch("runtime-files");
        exclude_block(&dir).unwrap();
        assert!(!dir.join(".git").exists());
    }

    #[test]
    fn the_lock_is_json_without_the_fields_the_reference_leaves_unset() {
        let dir = scratch("runtime-files");
        let mut scheduler = SchedulerLock::default();
        assert!(scheduler.acquire(&dir, "sess-a").unwrap());
        let text = std::fs::read_to_string(scheduler_lock_path(&dir)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let keys: Vec<&str> = value.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["sessionId", "pid", "acquiredAt"]);
        assert_eq!(value["pid"], std::process::id());
        assert!(scheduler.acquire(&dir, "sess-a").unwrap());
        let mut other = SchedulerLock::default();
        assert!(!other.acquire(&dir, "sess-b").unwrap());
        scheduler.release(&dir);
        assert!(!scheduler_lock_path(&dir).exists());
    }

    #[test]
    fn a_lock_of_a_dead_process_is_recovered_and_a_strangers_is_not_released() {
        let dir = scratch("runtime-files");
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(scheduler_lock_path(&dir), r#"{"sessionId":"gone","pid":2147483000,"acquiredAt":1}"#).unwrap();
        let mut scheduler = SchedulerLock::default();
        assert!(scheduler.acquire(&dir, "sess-c").unwrap());
        assert_eq!(read_lock(&dir).unwrap().session_id, "sess-c");
        std::fs::write(scheduler_lock_path(&dir), r#"{"sessionId":"sess-d","pid":1,"acquiredAt":1}"#).unwrap();
        scheduler.release(&dir);
        assert!(scheduler_lock_path(&dir).exists());
    }
}
