use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};

pub const VARIABLE: &str = "CLAUDE_CODE_BRIDGE_SETTINGS_BINDING";

fn resolved(path: &str) -> PathBuf {
    let joined = std::env::current_dir().unwrap_or_default().join(path);
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn resolve(value: &str) -> (PathBuf, String) {
    let path = resolved(value);
    let known = if Path::new(value).is_absolute() { path.clone() } else { crate::platform::canonicalize(&path).unwrap_or_else(|_| path.clone()) };
    (path, known.to_string_lossy().into_owned())
}

pub fn binding(path: &str, content: &[u8]) -> String {
    let digest: String = Sha256::digest(content).iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{digest}:{path}")
}

fn restart_hint() -> String {
    let job = crate::runtime_env::var("CLAUDE_JOB_DIR").unwrap_or_default();
    let job = Path::new(&job).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let background = crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg");
    if background && job.len() == 8 && job.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) {
        format!("Run `mikmik respawn {job}` in a terminal")
    } else {
        "Restart `mikmik remote-control`".into()
    }
}

pub fn refusal(value: &str, recorded: Option<&str>) -> Option<String> {
    let recorded = recorded?;
    let (path, known) = resolve(value);
    let content = std::fs::read(&path).ok()?;
    let recorded_path = recorded.find(':').map_or(recorded, |at| &recorded[at + 1..]);
    let digest_shaped = recorded.len() > 65 && recorded.as_bytes()[64] == b':' && recorded[..64].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !(digest_shaped && crate::platform::is_absolute(recorded_path)) {
        return Some(format!(
            "Error: The settings file {value} can't be checked, because what Remote Control recorded of it is damaged, so this session did not start. {} to use it as it is now.",
            restart_hint()
        ));
    }
    if (value == recorded_path || known == recorded_path) && binding(&known, &content) != recorded {
        return Some(format!("Error: The settings file {value} has changed since Remote Control started, so this session did not start. {} to use it as it is now.", restart_hint()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_refuses_a_settings_file_changed_since_remote_control_read_it() {
        let dir = std::env::temp_dir().join(format!("claude-settings-binding-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("rc.json");
        std::fs::write(&file, "{\"model\":\"haiku\"}").unwrap();
        let path = file.to_string_lossy().into_owned();
        let (_, known) = resolve(&path);
        let pinned = binding(&known, b"{\"model\":\"haiku\"}");
        assert!(pinned.ends_with(&format!(":{path}")));
        assert_eq!(pinned.len(), 65 + path.len());
        assert_eq!(refusal(&path, Some(pinned.as_str())), None);
        assert_eq!(refusal(&path, None), None);
        std::fs::write(&file, "{\"model\":\"opus\"}").unwrap();
        let changed = refusal(&path, Some(pinned.as_str())).unwrap();
        assert!(changed.starts_with(&format!("Error: The settings file {path} has changed since Remote Control started, so this session did not start. ")));
        assert!(changed.ends_with(" to use it as it is now."));
        let damaged = refusal(&path, Some("nothex:/x")).unwrap();
        assert!(damaged.starts_with(&format!("Error: The settings file {path} can't be checked, because what Remote Control recorded of it is damaged")));
        let other = dir.join("other.json");
        std::fs::write(&other, "{}").unwrap();
        assert_eq!(refusal(&other.to_string_lossy(), Some(pinned.as_str())), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
