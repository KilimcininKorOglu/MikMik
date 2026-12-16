use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use sha2::{Digest, Sha256};

fn notes_dir(base: &Path, cwd: &Path, session: &str) -> Option<PathBuf> {
    if session.len() != 36 || uuid::Uuid::parse_str(session).is_err() {
        return None;
    }
    let mut project = crate::config::encode_project_path(cwd);
    project.make_ascii_lowercase();
    let digest = Sha256::digest(project.as_bytes());
    let mut path = base.to_path_buf();
    let hash = format!("{:016x}", u64::from_be_bytes(digest[..8].try_into().unwrap()));
    for component in ["claude", &hash, session, "started"] {
        path.push(component);
        match std::fs::create_dir(&path) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(_) => return None,
        }
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_dir() || meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
    }
    Some(path)
}

pub(super) fn apply(child: &mut Command, cwd: &Path, session: &str, attended: &str) {
    child.env("CLAUDE_CODE_ENTRYPOINT", crate::config::startup_entrypoint(attended == "0"))
        .env("CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS", if super::reads_folder_settings() { "1" } else { "0" })
        .env_remove("CLAUDE_CODE_CHILD_NOTES_DIR");
    if crate::config::growthbook_feature("tengu_valiant_honey") != Some(false.into()) {
        if let Some(path) = notes_dir(&crate::platform::temp_base(), cwd, session) {
            child.env("CLAUDE_CODE_CHILD_NOTES_DIR", path);
        }
    }
}

pub(crate) fn shell(child: &mut Command, cwd: &Path, session: &str) {
    let attended = if super::ATTENDED.load(std::sync::atomic::Ordering::Relaxed) { "1" } else { "0" };
    apply(child, cwd, session, attended);
    child.env("CLAUDE_CODE_CHILD_SESSION", "1")
        .env("CLAUDE_CODE_SESSION_ATTENDED", attended)
        .env("CLAUDE_PID", std::process::id().to_string())
        .env("AI_AGENT", format!("claude-code_{}_agent", crate::config::VERSION.replace('.', "-")));
}

#[test]
fn windows_child_notes_are_project_scoped_and_do_not_follow_files() {
    let base = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&base).unwrap();
    let session = "3777159f-2077-42d5-9da7-275a939ada3b";
    let cwd = Path::new(r"Z:\root\work");
    assert!(notes_dir(&base, cwd, "..\\outside").is_none());
    let dir = notes_dir(&base, cwd, session).unwrap();
    assert_eq!(dir, base.join(r"claude\45e4324078f9a9e4").join(session).join("started"));
    std::fs::remove_dir(&dir).unwrap();
    std::fs::write(&dir, "occupied").unwrap();
    assert!(notes_dir(&base, cwd, session).is_none());
    std::fs::remove_dir_all(base).unwrap();
}
