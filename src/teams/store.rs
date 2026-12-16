use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub fn sanitize(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect()
}

pub fn teams_dir() -> PathBuf {
    crate::config::config_dir().join("teams")
}

pub fn team_dir(team: &str) -> PathBuf {
    teams_dir().join(sanitize(team))
}

pub fn config_path(team: &str) -> PathBuf {
    team_dir(team).join("config.json")
}

pub fn inbox_path(team: &str, agent: &str) -> PathBuf {
    team_dir(team).join("inboxes").join(format!("{}.json", sanitize(agent)))
}

pub struct Lock(PathBuf);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

const STALE: Duration = Duration::from_secs(10);

pub fn lock(file: &Path) -> std::io::Result<Lock> {
    let mut name = file.as_os_str().to_owned();
    name.push(".lock");
    let path = PathBuf::from(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut wait = 5u64;
    for _ in 0..40 {
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(Lock(path)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::metadata(&path)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                    .is_some_and(|age| age > STALE);
                if stale {
                    let _ = std::fs::remove_dir(&path);
                    continue;
                }
                std::thread::sleep(Duration::from_millis(wait));
                wait = (wait * 2).min(100);
            }
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("could not lock {}", file.display())))
}

pub fn atomic_write(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), uuid::Uuid::new_v4().simple()));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    file.write_all(text.as_bytes())?;
    order_before_rename(&file);
    drop(file);
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn order_before_rename(file: &std::fs::File) {
    use std::os::fd::AsRawFd;
    // SAFETY: `fcntl` on a descriptor this function borrows open; it takes no pointers.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == -1 {
        file.sync_all().ok();
    }
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn order_before_rename(file: &std::fs::File) {
    file.sync_all().ok();
}

pub fn read_config(team: &str) -> Option<Value> {
    let text = std::fs::read_to_string(config_path(team)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.is_object().then_some(value)
}

fn pid_space() -> String {
    crate::platform::hostname().unwrap_or_else(|| "unknown".into())
}

pub fn create_team(team: &str, lead_id: &str, session_id: &str, cwd: &Path) {
    let now = super::now_ms();
    let config = json!({
        "name": team,
        "createdAt": now,
        "leadAgentId": lead_id,
        "leadSessionId": session_id,
        "leadProcess": { "pid": std::process::id(), "pidSpace": pid_space(), "claimedAt": now },
        "members": [{
            "agentId": lead_id,
            "name": super::LEAD,
            "agentType": super::LEAD,
            "joinedAt": now,
            "tmuxPaneId": "leader",
            "cwd": cwd.to_string_lossy(),
            "subscriptions": [],
            "backendType": "in-process",
        }],
    });
    let path = config_path(team);
    if let Ok(_guard) = lock(&path) {
        let _ = atomic_write(&path, &serde_json::to_string_pretty(&config).unwrap_or_default());
    }
    let _ = std::fs::create_dir_all(team_dir(team).join("inboxes"));
}

pub fn update_config<R>(team: &str, change: impl FnOnce(&mut Map<String, Value>) -> R) -> Option<R> {
    let path = config_path(team);
    let _guard = lock(&path).ok()?;
    let mut config = read_config(team)?;
    let result = change(config.as_object_mut()?);
    atomic_write(&path, &serde_json::to_string_pretty(&config).ok()?).ok()?;
    Some(result)
}

pub fn reserve_member(team: &str, wanted: &str, entry: impl FnOnce(&str, &str, &str) -> Map<String, Value>) -> Option<(String, String, &'static str)> {
    update_config(team, |config| {
        let members = config.entry("members").or_insert_with(|| json!([]));
        let taken: Vec<String> = members
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|member| member.get("name").and_then(Value::as_str).map(str::to_lowercase))
            .collect();
        let mut name = wanted.to_string();
        if taken.contains(&name.to_lowercase()) {
            let mut n = 2;
            while taken.contains(&format!("{wanted}-{n}").to_lowercase()) {
                n += 1;
            }
            name = format!("{wanted}-{n}");
        }
        let agent_id = format!("{name}@{team}");
        let list = members.as_array_mut()?;
        let color = super::assign_color(&agent_id)?;
        list.push(Value::Object(entry(&name, &agent_id, color)));
        Some((name, agent_id, color))
    })?
}

pub fn remove_member(team: &str, agent_id: &str) -> bool {
    update_config(team, |config| {
        let Some(members) = config.get_mut("members").and_then(Value::as_array_mut) else { return false };
        let before = members.len();
        members.retain(|member| member.get("agentId").and_then(Value::as_str) != Some(agent_id));
        members.len() != before
    })
    .unwrap_or(false)
}

pub fn set_member_pane(team: &str, agent_id: &str, pane_id: &str, backend: &str) -> bool {
    update_config(team, |config| {
        let Some(member) = config
            .get_mut("members")
            .and_then(Value::as_array_mut)
            .and_then(|members| members.iter_mut().find(|member| member.get("agentId").and_then(Value::as_str) == Some(agent_id)))
            .and_then(Value::as_object_mut)
        else {
            return false;
        };
        member.insert("tmuxPaneId".into(), json!(pane_id));
        member.insert("backendType".into(), json!(backend));
        true
    })
    .unwrap_or(false)
}

pub fn set_member_field(team: &str, name: &str, key: &str, value: Value) -> Option<bool> {
    update_config(team, |config| {
        let member = config
            .get_mut("members")
            .and_then(Value::as_array_mut)?
            .iter_mut()
            .find(|member| member.get("name").and_then(Value::as_str) == Some(name))?
            .as_object_mut()?;
        if member.get(key) == Some(&value) {
            return Some(false);
        }
        member.insert(key.into(), value);
        Some(true)
    })?
}

pub fn roster_names(team: &str) -> Vec<String> {
    read_config(team)
        .and_then(|config| config.get("members").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|member| member.get("name").and_then(Value::as_str).map(str::to_string))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teammates_starting_at_once_each_get_the_lock_in_turn() {
        let dir = std::env::temp_dir().join(format!("teams-lock-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.json");
        let held = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (file, held) = (file.clone(), held.clone());
                std::thread::spawn(move || {
                    let _guard = lock(&file).expect("the lock is waited for, not refused");
                    assert_eq!(held.fetch_add(1, std::sync::atomic::Ordering::SeqCst), 0, "one holder at a time");
                    std::thread::sleep(Duration::from_millis(20));
                    held.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(!dir.join("config.json.lock").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
