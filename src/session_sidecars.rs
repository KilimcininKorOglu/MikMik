use std::path::{Path, PathBuf};

fn iso_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn folder(project_dir: &Path, session: &str) -> PathBuf {
    project_dir.join(session)
}

pub fn custom_title_path(project_dir: &Path, session: &str) -> PathBuf {
    folder(project_dir, session).join("custom-title.json")
}

pub fn archived_path(project_dir: &Path, session: &str) -> PathBuf {
    folder(project_dir, session).join("archived.json")
}

fn write_private(path: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        use crate::platform::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
    }
    crate::config::write_private_atomic(path, text.as_bytes())
}

pub fn write_custom_title(project_dir: &Path, session: &str, title: &str, by: Option<&str>) {
    let mut body = serde_json::Map::new();
    body.insert("customTitle".into(), title.into());
    if let Some(by) = by {
        body.insert("by".into(), by.into());
        body.insert("at".into(), iso_now().into());
    }
    let text = serde_json::Value::Object(body).to_string();
    if let Err(error) = write_private(&custom_title_path(project_dir, session), &text) {
        crate::skills::debug_log_line(&format!("writeSessionTitleSidecar: {error}"));
    }
}

pub fn delete_custom_title(project_dir: &Path, session: &str) {
    if let Err(error) = std::fs::remove_file(custom_title_path(project_dir, session)) {
        if error.kind() != std::io::ErrorKind::NotFound {
            crate::skills::debug_log_line(&format!("deleteSessionTitleSidecar: {error}"));
        }
    }
}

pub fn read_custom_title(project_dir: &Path, session: &str) -> Option<String> {
    let text = std::fs::read_to_string(custom_title_path(project_dir, session)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let title = value.get("customTitle")?.as_str()?.trim();
    (!title.is_empty()).then(|| title.to_string())
}

pub fn write_archived(project_dir: &Path, session: &str, archived: bool, by: &str) -> anyhow::Result<()> {
    let text = serde_json::json!({"archived": archived, "at": iso_now(), "by": by}).to_string();
    write_private(&archived_path(project_dir, session), &text)
}

pub fn read_archived(project_dir: &Path, session: &str) -> Option<(bool, i64)> {
    let text = std::fs::read_to_string(archived_path(project_dir, session)).ok()?;
    if text.len() > 4096 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let archived = value.get("archived")?.as_bool()?;
    let at = chrono::DateTime::parse_from_rfc3339(value.get("at")?.as_str()?).ok()?.timestamp_millis();
    Some((archived, at))
}

pub fn unarchive_on_prompt(project_dir: &Path, session: &str, last_prompt_ms: Option<i64>, now_ms: i64) {
    let Some((true, archived_at)) = read_archived(project_dir, session) else { return };
    let Some(prompt) = last_prompt_ms else { return };
    if prompt <= archived_at && archived_at <= now_ms {
        return;
    }
    if let Err(error) = write_archived(project_dir, session, false, "cli") {
        crate::skills::debug_log_line(&format!("unarchiveOnPrompt: {error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::util::test_kit::scratch;

    #[test]
    fn the_title_sidecar_sits_in_the_session_folder_and_is_private() {
        let project = scratch("sidecars");
        write_custom_title(&project, "abc", "my name", None);
        let path = project.join("abc").join("custom-title.json");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"customTitle":"my name"}"#);
        #[cfg(unix)]
        assert_eq!(crate::platform::mode(&std::fs::metadata(&path).unwrap()) & 0o777, 0o600);
        #[cfg(unix)]
        assert_eq!(crate::platform::mode(&std::fs::metadata(path.parent().unwrap()).unwrap()) & 0o777, 0o700);
        write_custom_title(&project, "abc", "next", Some("user"));
        let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["customTitle"], "next");
        assert_eq!(value["by"], "user");
        assert!(value["at"].as_str().unwrap().ends_with('Z'));
        assert_eq!(read_custom_title(&project, "abc").as_deref(), Some("next"));
        delete_custom_title(&project, "abc");
        assert_eq!(read_custom_title(&project, "abc"), None);
        delete_custom_title(&project, "abc");
    }

    #[test]
    fn archived_is_read_back_and_a_later_prompt_clears_it() {
        let project = scratch("sidecars");
        write_archived(&project, "s1", true, "user").unwrap();
        let (archived, at) = read_archived(&project, "s1").unwrap();
        assert!(archived);
        unarchive_on_prompt(&project, "s1", Some(at - 1000), at + 10);
        assert!(read_archived(&project, "s1").unwrap().0);
        unarchive_on_prompt(&project, "s1", Some(at + 5000), at + 10_000);
        let (archived, _) = read_archived(&project, "s1").unwrap();
        assert!(!archived);
        let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(archived_path(&project, "s1")).unwrap()).unwrap();
        assert_eq!(value["by"], "cli");
        assert_eq!(read_archived(&project, "nobody"), None);
    }
}
