use std::fs;
use std::io::Write;
use crate::platform::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde_json::Value;

use crate::config;

const MAX_BYTES: u64 = 8_388_608;

#[derive(Clone, Debug)]
pub(crate) enum Status {
    Fine,
    Corrupt { path: PathBuf, message: String, backup: Option<PathBuf> },
    Unreadable { path: PathBuf, notice: String },
    EmptyNoBackup { path: PathBuf },
    MissingWithBackup { path: PathBuf, backup: PathBuf },
    HostOwnedDefaults,
}

pub(crate) fn host_owned_folder() -> bool {
    host_owned(crate::runtime_env::var("CLAUDE_CODE_HOST_OWNED_CONFIG_DIR").ok().as_deref(), &config::config_dir().to_string_lossy())
}

fn host_owned(named: Option<&str>, config_dir: &str) -> bool {
    named.is_some_and(|dir| crate::platform::is_absolute(dir) && dir == config_dir)
}

static STATUS: LazyLock<Status> = LazyLock::new(load_and_report);

fn backups_dir() -> PathBuf {
    config::config_dir().join("backups")
}

fn restore_advice(path: &Path, backup: &Path) -> String {
    format!(
        "A backup file exists at: {}\nYou can manually restore it by running: cp -f \"{}\" \"{}\"\n",
        backup.display(),
        backup.display(),
        path.display()
    )
}

fn best_backup(candidates: &[PathBuf]) -> Option<PathBuf> {
    let (mut with_account, mut non_empty, mut unparsed) = (None, None, None);
    for path in candidates.iter().rev() {
        let Ok(bytes) = fs::read(path) else { continue };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if text.chars().all(|c| c.is_whitespace() || c == '\0') {
            continue;
        }
        if bytes.len() as u64 >= MAX_BYTES {
            return Some(path.clone());
        }
        let Some(object) = serde_json::from_str::<Value>(&text).ok().and_then(|value| value.as_object().cloned()) else {
            unparsed.get_or_insert_with(|| path.clone());
            continue;
        };
        for key in ["numStartups", "hasCompletedOnboarding", "mcpServers", "projects"] {
            let strong = match object.get(key) {
                Some(Value::Object(map)) => !map.is_empty(),
                Some(Value::Array(_)) => true,
                Some(Value::Null) | None => false,
                Some(Value::Bool(flag)) => *flag,
                Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
                Some(Value::String(text)) => !text.is_empty(),
            };
            if strong {
                return Some(path.clone());
            }
        }
        if object.contains_key("oauthAccount") {
            with_account.get_or_insert_with(|| path.clone());
        }
        if !object.is_empty() {
            non_empty.get_or_insert_with(|| path.clone());
        }
    }
    with_account.or(non_empty).or(unparsed)
}

fn backups_of(path: &Path) -> Vec<PathBuf> {
    let prefix = format!("{}.backup.", path.file_name().and_then(|name| name.to_str()).unwrap_or(".claude.json"));
    let Ok(entries) = fs::read_dir(backups_dir()) else { return Vec::new() };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.strip_prefix(&prefix).is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter(|entry| entry.metadata().is_ok_and(|meta| meta.is_file()))
        .map(|entry| entry.path())
        .collect();
    found.sort();
    found
}

fn keep_corrupt_copy(path: &Path, bytes: &[u8]) -> std::io::Result<(PathBuf, bool)> {
    let dir = backups_dir();
    let prefix = format!("{}.corrupted.", path.file_name().and_then(|name| name.to_str()).unwrap_or(".claude.json"));
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) && fs::read(entry.path()).is_ok_and(|held| held == bytes) {
                return Ok((entry.path(), false));
            }
        }
    }
    fs::create_dir_all(&dir)?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let target = dir.join(format!("{prefix}{stamp}"));
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode_0600().open(&target)?;
    file.write_all(bytes)?;
    Ok((target, true))
}

trait Mode0600 {
    fn mode_0600(&mut self) -> &mut Self;
}

impl Mode0600 for fs::OpenOptions {
    fn mode_0600(&mut self) -> &mut Self {
        use crate::platform::OpenOptionsExt;
        self.mode(0o600)
    }
}

fn disk_fault(code: i32) -> bool {
    match code {
        libc::EIO | libc::ETIMEDOUT | libc::EDEADLK => true,
        #[cfg(unix)]
        libc::ESTALE => true,
        _ => false,
    }
}

fn unreadable_notice(path: &Path, error: &std::io::Error) -> Option<String> {
    let code = crate::platform::errno(&error);
    let fault = code.is_some_and(disk_fault);
    if fault {
        return Some(format!(
            "Couldn't read {}: disk or network error. This run uses default settings and saves nothing to the file while it can't be read. Start Claude Code again when the drive works. If other files on that drive open, rename this one. Backups may be in {}.",
            path.display(),
            backups_dir().display()
        ));
    }
    let meta = crate::platform::stat(path).ok()?;
    let owner_unreadable = meta.is_file() && Some(meta.uid()) == crate::platform::getuid() && meta.mode() & 0o400 == 0;
    owner_unreadable.then(|| {
        format!(
            "Claude Code can't read {} because of its permissions, so this run uses default settings and doesn't save changes to the file. Run this, then start Claude Code again: chmod u+rw {}",
            path.display(),
            shell_quote(&path.to_string_lossy())
        )
    })
}

fn shell_quote(text: &str) -> String {
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b)) {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn read_status() -> Status {
    let path = config::global_config_path();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return match best_backup(&backups_of(&path)) {
                Some(backup) => Status::MissingWithBackup { path, backup },
                None => Status::Fine,
            };
        }
        Err(error) => {
            return match unreadable_notice(&path, &error) {
                Some(notice) => Status::Unreadable { path, notice },
                None => Status::Fine,
            };
        }
    };
    if bytes.len() as u64 >= MAX_BYTES {
        return Status::Fine;
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let backup = best_backup(&backups_of(&path));
    let blank = text.chars().all(|c| c.is_whitespace() || c == '\0');
    if blank && backup.is_none() {
        return Status::EmptyNoBackup { path };
    }
    let message = if blank {
        Some("JSON Parse error: Unexpected EOF".to_string())
    } else {
        crate::chrome::jsc_json::parse_error(text.trim_start_matches('\u{feff}'))
    };
    match message {
        Some(message) => Status::Corrupt { path, message, backup },
        None => Status::Fine,
    }
}

fn load_and_report() -> Status {
    let status = read_status();
    if let Status::Corrupt { path, message, backup } = &status {
        let host_owned = host_owned_folder();
        let kept = fs::read(path).and_then(|bytes| keep_corrupt_copy(path, &bytes));
        let mut text = format!("\nClaude configuration file at {} is corrupted: {message}\n", path.display());
        match kept {
            Ok((copy, true)) => text.push_str(&format!("The corrupted file has been backed up to: {}\n", copy.display())),
            Ok((_, false)) => text.push_str("The corrupted file has already been backed up.\n"),
            Err(_) => {}
        }
        if let Some(backup) = backup.as_ref().filter(|_| !host_owned) {
            text.push_str(&restore_advice(path, backup));
        }
        eprintln!("{text}");
        if host_owned {
            eprint!("{}", host_owned_notice(path));
            crate::skills::debug_log_at("WARN", "Global config file does not parse and CLAUDE_CODE_HOST_OWNED_CONFIG_DIR names its folder: starting with defaults.");
            return Status::HostOwnedDefaults;
        }
    }
    status
}

fn host_owned_notice(path: &Path) -> String {
    format!(
        "Starting with default settings. The application that started Claude Code manages {}, as CLAUDE_CODE_HOST_OWNED_CONFIG_DIR says, so nothing needs to be done: a later save overwrites {}.\n",
        path.parent().unwrap_or(path).display(),
        path.display()
    )
}

pub(crate) fn enable() -> Result<(), ()> {
    match &*STATUS {
        Status::Corrupt { .. } => Err(()),
        _ => Ok(()),
    }
}

const DEFAULT_CONFIG: &str = r#"{"numStartups":0,"theme":"dark","preferredNotifChannel":"auto","verbose":false,"editorMode":"normal","autoCompactEnabled":true,"autoScrollEnabled":true,"showTurnDuration":true,"externalEditorContext":false,"showMessageTimestamps":false,"hasSeenTasksHint":false,"hasUsedStash":false,"hasUsedBackgroundTask":false,"queuedCommandUpHintCount":0,"diffTool":"auto","customApiKeyResponses":{"approved":[],"rejected":[]},"env":{},"tipsHistory":{},"memoryUsageCount":0,"promptQueueUseCount":0,"btwUseCount":0,"todoFeatureEnabled":true,"showExpandedTodos":false,"briefTranscript":false,"messageIdleNotifThresholdMs":60000,"autoConnectIde":false,"autoInstallIdeExtension":true,"fileCheckpointingEnabled":true,"terminalProgressBarEnabled":true,"cachedDynamicConfigs":{},"cachedFeatureFlags":{},"respectGitignore":true,"copyFullResponse":false}"#;

pub(crate) fn default_config_text() -> String {
    let value: Value = serde_json::from_str(DEFAULT_CONFIG).unwrap_or(Value::Null);
    serde_json::to_string_pretty(&value).unwrap_or_default()
}

pub(crate) fn report_at_init(dialog: bool) {
    match &*STATUS {
        Status::Corrupt { path, message, .. } if dialog => crate::tui::invalid_settings::config_error(path, message),
        Status::Corrupt { path, message, backup } => {
            let mut text = format!("Configuration error in {}: {message}\n", path.display());
            if backup.is_none() {
                text.push_str("No backup of this file was found.\nFix the JSON in ");
                text.push_str(&format!("{}, or move the file aside to start with default settings.\n", path.display()));
            }
            eprint!("{text}");
            std::process::exit(1);
        }
        Status::Unreadable { notice, .. } => eprintln!("\n{notice}"),
        Status::EmptyNoBackup { path } => {
            eprintln!("Claude configuration file at {} was empty and no backup holds anything: starting with defaults.", path.display());
        }
        Status::MissingWithBackup { path, backup } => {
            let text = format!("\nClaude configuration file not found at: {}\n{}", path.display(), restore_advice(path, backup));
            eprintln!("{text}");
            eprintln!("{text}");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_advice_names_backup_and_target() {
        let text = restore_advice(Path::new("/c/.claude.json"), Path::new("/c/backups/.claude.json.backup.1"));
        assert_eq!(
            text,
            "A backup file exists at: /c/backups/.claude.json.backup.1\nYou can manually restore it by running: cp -f \"/c/backups/.claude.json.backup.1\" \"/c/.claude.json\"\n"
        );
    }

    #[test]
    fn shell_quote_leaves_plain_paths_and_quotes_others() {
        assert_eq!(shell_quote("/a/b-c.json"), "/a/b-c.json");
        assert_eq!(shell_quote("/a b/it's"), "'/a b/it'\\''s'");
    }

    #[test]
    fn a_host_owned_config_folder_starts_on_defaults() {
        assert!(host_owned(Some("/h/.claude"), "/h/.claude"));
        assert!(!host_owned(Some("/h/.claude/"), "/h/.claude"));
        assert!(!host_owned(Some(".claude"), ".claude"));
        assert!(!host_owned(None, "/h/.claude"));
        assert_eq!(
            host_owned_notice(Path::new("/h/.claude/.claude.json")),
            "Starting with default settings. The application that started Claude Code manages /h/.claude, as CLAUDE_CODE_HOST_OWNED_CONFIG_DIR says, so nothing needs to be done: a later save overwrites /h/.claude/.claude.json.\n"
        );
        assert_eq!(crate::config::global_root_for_update("{ broken", true).unwrap(), serde_json::json!({}));
        assert!(crate::config::global_root_for_update("{ broken", false).is_err());
        assert_eq!(crate::config::global_root_for_update(r#"{"a":1}"#, true).unwrap(), serde_json::json!({"a": 1}));
    }
}
