use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{json, Value};

const TERMS: &str = "unattended-serving:v1:auto-arm-classifier";

pub(super) const ALLOWED: &str = "Allowed";
pub(super) const NOT_ALLOWED: &str = "Not allowed";
const NOT_ASKED: &str = "Not asked yet";

pub(super) const LABEL: &str = "Unattended commands from cloud sessions on this computer";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Unset,
    Accepted,
    Declined,
}

struct Record {
    choice: Choice,
    unreadable: bool,
    stale_yes: bool,
}

fn store() -> PathBuf {
    crate::platform::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".claude").join("state").join("unattended-serving-consent.json")
}

fn host_key(name: &str) -> String {
    let mut name = name.trim().to_lowercase();
    loop {
        let Some(stripped) = [".local", ".lan", ".home", ".localdomain"].iter().find_map(|suffix| name.strip_suffix(suffix)) else {
            return name;
        };
        name = stripped.to_string();
    }
}

fn read() -> Record {
    let unset = |unreadable| Record { choice: Choice::Unset, unreadable, stale_yes: false };
    let text = match std::fs::read_to_string(store()) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return unset(false),
        Err(_) => return unset(true),
    };
    let Ok(Value::Object(record)) = serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(&text)) else {
        return unset(true);
    };
    let text_field = |key: &str| record.get(key).and_then(Value::as_str);
    let choice = match text_field("choice") {
        Some("accepted") => Choice::Accepted,
        Some("declined") => Choice::Declined,
        _ => return unset(true),
    };
    let (Some(terms), Some(_), Some(host)) = (text_field("terms"), text_field("decidedAt"), text_field("hostname")) else {
        return unset(true);
    };
    if record.get("version") != Some(&json!(1)) {
        return unset(true);
    }
    let holds = choice == Choice::Declined || (host_key(host) == host_key(&crate::bridge::host_name()) && terms == TERMS);
    Record { choice: if holds { choice } else { Choice::Unset }, unreadable: false, stale_yes: !holds && choice == Choice::Accepted }
}

fn turned_off_by() -> Option<&'static str> {
    let off = |name: &str| {
        config_sources().iter().any(|(source, value)| source == name && value.get("allowUnattendedServing") == Some(&Value::Bool(false)))
    };
    if off("policySettings") {
        Some("managed")
    } else if off("userSettings") {
        Some("user")
    } else {
        None
    }
}

fn config_sources() -> Vec<(String, Value)> {
    crate::config::setting_by_source("remoteTools")
}

fn lock_reason() -> Option<&'static str> {
    turned_off_by().map(|by| match by {
        "user" => "Turned off in your user settings (remoteTools.allowUnattendedServing: false in ~/.claude/settings.json) \u{2014} remove it there to re-enable",
        _ => "Turned off by your organization's settings (remoteTools.allowUnattendedServing)",
    })
}

fn serving() -> bool {
    let flag = |name: &str| crate::config::growthbook_feature(name) == Some(Value::Bool(true));
    let switch_on = crate::runtime_env::var("CLAUDE_CODE_REMOTE_TOOLS_SERVE")
        .map_or(true, |value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    let from_home = std::env::current_dir().map_or(true, |cwd| launched_from_home(&cwd));
    flag("tengu_violin_wood") && !flag("tengu_violin_mute") && switch_on && !from_home
}

fn launched_from_home(cwd: &Path) -> bool {
    let Some(home) = crate::platform::home_dir() else { return true };
    let mut folders = vec![cwd.to_path_buf()];
    if let Ok(resolved) = crate::platform::canonicalize(cwd) {
        folders.push(resolved);
    }
    for folder in folders.clone() {
        if let Some(root) = folder.ancestors().find(|dir| dir.join(".git").exists()) {
            if std::fs::symlink_metadata(root.join(".git")).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return true;
            }
            folders.push(root.to_path_buf());
        }
    }
    let mut protected = vec![home.clone(), home.join(".claude"), crate::config::config_dir()];
    if let Ok(resolved) = crate::platform::canonicalize(&home) {
        protected.push(resolved);
    }
    protected.iter().any(|kept| folders.iter().any(|folder| kept.starts_with(folder)))
}

pub(super) fn row() -> Option<(&'static str, usize, Option<&'static str>)> {
    let record = read();
    if record.choice == Choice::Unset && !record.unreadable && !record.stale_yes && !serving() {
        return None;
    }
    let (value, index) = match record.choice {
        Choice::Accepted => (ALLOWED, 1),
        Choice::Declined => (NOT_ALLOWED, 0),
        Choice::Unset => (NOT_ASKED, 0),
    };
    Some((value, index, lock_reason()))
}

pub(super) fn save(accepted: bool) -> Result<()> {
    if accepted {
        if let Some(reason) = lock_reason() {
            anyhow::bail!("{reason}");
        }
    }
    let record = json!({
        "version": 1,
        "choice": if accepted { "accepted" } else { "declined" },
        "terms": TERMS,
        "decidedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "hostname": host_key(&crate::bridge::host_name()),
    });
    let path = store();
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let parent = path.parent().unwrap_or(&path);
        let mut folder = std::fs::DirBuilder::new();
        folder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
        folder.create(parent)?;
        let staged = path.with_extension(format!("json.tmp.{}", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&staged)?;
        file.write_all(format!("{}\n", serde_json::to_string_pretty(&record).unwrap_or_default()).as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&staged, &path)
    };
    write().map_err(|_| anyhow::anyhow!("The answer could not be saved; nothing was changed"))
}
