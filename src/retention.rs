use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const SENTINEL_FRESH: Duration = Duration::from_secs(86_400);
pub const STALE_CLEANUP_CATCHUP_DELAY: Duration = Duration::from_secs(5);
pub const DELAY_VERY_SLOW_OPERATIONS: Duration = Duration::from_secs(600);
pub const QUIET_MOMENT_RETRY_DELAY: Duration = Duration::from_secs(60);
pub const TRANSCRIPT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3600);

fn sentinel_path() -> PathBuf {
    crate::config::config_dir().join(".last-cleanup")
}

pub(crate) fn last_cleanup_sentinel_fresh() -> bool {
    sentinel_fresh_at(&sentinel_path(), SystemTime::now())
}

fn sentinel_fresh_at(path: &Path, now: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|modified| now.duration_since(modified).unwrap_or_default() < SENTINEL_FRESH)
}

pub(crate) fn start_background_housekeeping(
    cwd: PathBuf,
    setting_sources: Option<String>,
    interactive: bool,
    transcript: impl Fn() -> Option<PathBuf> + Send + 'static,
) {
    {
        let cwd = cwd.clone();
        std::thread::spawn(move || crate::config::housekeeping_local_settings_gitignore_rule(&cwd));
    }
    if interactive {
        std::thread::spawn(move || loop {
            if let Some(path) = transcript() {
                crate::session::touch_transcript(&path);
            }
            std::thread::sleep(TRANSCRIPT_HEARTBEAT_INTERVAL);
        });
    }
    std::thread::spawn(move || {
        std::thread::sleep(STALE_CLEANUP_CATCHUP_DELAY);
        let mut sentinel_checked = false;
        loop {
            if interactive && crate::notify::last_interaction().elapsed() < QUIET_MOMENT_RETRY_DELAY {
                std::thread::sleep(DELAY_VERY_SLOW_OPERATIONS);
                continue;
            }
            if !sentinel_checked {
                sentinel_checked = true;
                if last_cleanup_sentinel_fresh() {
                    std::thread::sleep(DELAY_VERY_SLOW_OPERATIONS);
                    continue;
                }
            }
            if sweep(&cwd, setting_sources.as_deref()) {
                let _ = std::fs::write(sentinel_path(), crate::transcript::now_iso());
            }
            return;
        }
    });
}

fn examine_failed(error: &std::io::Error, path: &Path) {
    let code = crate::node_path::error_code(error);
    if matches!(code.as_str(), "ENOENT" | "ENOTDIR") {
        return;
    }
    crate::skills::debug_log_at("ERROR", &format!("cleanup could not examine {}: {code}", path.display()));
}

fn entries(dir: &Path) -> Vec<std::fs::DirEntry> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.flatten().collect(),
        Err(error) => {
            examine_failed(&error, dir);
            Vec::new()
        }
    }
}

const RETENTION_KEYS: [&str; 2] = ["cleanupPeriodDays", "desktopSessionCleanupPeriodDays"];
const DEFAULT_PERIOD: Duration = Duration::from_secs(30 * 86_400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presence {
    Absent,
    Present,
    Unknowable,
}

#[derive(Debug, Default, Clone, Copy)]
struct SkipFacts {
    user_source_disabled: bool,
    period_set: bool,
    policy_sets_period: bool,
    empty_user_file: bool,
    retention_governed: bool,
    hipaa_or_zdr: bool,
    managed_unread: bool,
    settings_errors: bool,
    host_remote_awaited: bool,
}

fn skip_reason_from(facts: &SkipFacts, presence: impl Fn(&str, Option<&[&str]>) -> Presence) -> Option<&'static str> {
    if facts.user_source_disabled && !facts.period_set {
        crate::skills::debug_log_line("Skipping retention cleanup: userSettings source is disabled (--setting-sources) and no enabled source provides cleanupPeriodDays.");
        return Some("user_source_disabled");
    }
    if facts.policy_sets_period {
        return None;
    }
    if facts.empty_user_file && !facts.period_set && !(facts.retention_governed || facts.hipaa_or_zdr) {
        return Some("settings_unknowable");
    }
    if facts.managed_unread && !facts.hipaa_or_zdr {
        crate::skills::debug_log_line("Skipping retention cleanup: this computer's managed settings were not read in full, so cleanupPeriodDays may be set to a value that cannot be seen. A later process that reads it runs the cleanup.");
        return Some("settings_unknowable");
    }
    if facts.settings_errors {
        for key in RETENTION_KEYS {
            let sources: Option<&[&str]> = (key == "desktopSessionCleanupPeriodDays").then_some(&["userSettings", "flagSettings"][..]);
            match presence(key, sources) {
                Presence::Unknowable => {
                    crate::skills::debug_log_line(&format!("Skipping cleanup: a settings file could not be read or parsed, so {key} may be set to a value that cannot be seen. Fix the settings file (see /doctor) to re-enable cleanup."));
                    return Some("settings_unknowable");
                }
                Presence::Present => {
                    crate::skills::debug_log_line(&format!("Skipping cleanup: settings have validation errors but {key} was explicitly set. Fix settings errors to enable cleanup."));
                    return Some("settings_invalid_key_set");
                }
                Presence::Absent => {}
            }
        }
    }
    if facts.host_remote_awaited {
        crate::skills::debug_log_line("Skipping retention cleanup: this session reads no stored server-managed settings and holds none of its own (its request failed, has not finished, or returned nothing that could be applied), so cleanupPeriodDays may be set to a value that cannot be seen. A later process that is not paused for this reason runs the cleanup.");
        return Some("remote_settings_unknowable");
    }
    None
}

fn host_delivers_remote_settings() -> bool {
    use crate::env_registry::{env_bool, env_str};
    let entrypoint = env_str("CLAUDE_CODE_ENTRYPOINT");
    let desktop = matches!(entrypoint.as_deref(), Some("claude-desktop" | "claude-desktop-3p"));
    let gateway = env_bool("CLAUDE_CODE_USE_GATEWAY")
        && env_bool("CLAUDE_CODE_HOST_GATEWAY_LINEAGE")
        && env_str("CLAUDE_CODE_HOST_CREDS_FILE").is_some_and(|path| !path.is_empty());
    env_bool("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")
        && (desktop || gateway)
        && !matches!(entrypoint.as_deref(), Some("remote_cowork" | "remote_cowork_trigger"))
}

fn empty_user_settings_file(path: &Path, now: SystemTime) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| {
        meta.len() == 0 && meta.modified().is_ok_and(|modified| now.duration_since(modified).is_ok_and(|age| age < DEFAULT_PERIOD))
    })
}

fn key_presence(files: &[(&str, std::io::Result<String>)], key: &str, presence: Option<&[&str]>) -> Presence {
    let mut present = false;
    let mut unknowable = false;
    for (source, text) in files {
        let counts = *source != "policySettings" && presence.is_none_or(|sources| sources.contains(source));
        match text {
            Ok(text) if text.trim().is_empty() => {}
            Ok(text) => match serde_json::from_str::<serde_json::Value>(text) {
                Ok(serde_json::Value::Object(map)) => present |= counts && map.contains_key(key),
                _ => unknowable = true,
            },
            Err(error) if matches!(crate::node_path::error_code(error).as_str(), "ENOENT" | "ENOTDIR") => {}
            Err(_) => unknowable = true,
        }
    }
    if unknowable {
        Presence::Unknowable
    } else if present {
        Presence::Present
    } else {
        Presence::Absent
    }
}

fn settings_texts(cwd: &Path) -> Vec<(&'static str, std::io::Result<String>)> {
    use crate::config::setting_source_enabled;
    let mut texts = Vec::new();
    if setting_source_enabled("userSettings") {
        texts.push(("userSettings", std::fs::read_to_string(crate::config::config_dir().join("settings.json"))));
    }
    let project = crate::config::project_config_root().unwrap_or(cwd);
    if !crate::config::settings_folder_in_downloads(project) {
        if setting_source_enabled("projectSettings") {
            texts.push(("projectSettings", std::fs::read_to_string(project.join(".claude").join("settings.json"))));
        }
        if setting_source_enabled("localSettings") {
            for file in crate::config::legacy_local_settings_file(cwd).into_iter().chain([crate::config::local_settings_file(cwd)]) {
                texts.push(("localSettings", std::fs::read_to_string(file)));
            }
        }
    }
    if let Some(flag) = crate::config::launch_settings().0 {
        let text = if flag.trim_start().starts_with('{') { Ok(flag) } else { std::fs::read_to_string(&flag) };
        texts.push(("flagSettings", text));
    }
    let overlay = crate::config::flag_overlay();
    if !overlay.is_empty() {
        texts.push(("flagSettings", Ok(serde_json::Value::Object(overlay).to_string())));
    }
    texts.push(("policySettings", std::fs::read_to_string(crate::config::managed_settings_path())));
    texts
}

pub(crate) fn skip_reason(cwd: &Path, setting_sources: Option<&str>) -> Option<&'static str> {
    let by_source = crate::config::setting_by_source("cleanupPeriodDays");
    let tainted = |name: &str| crate::policy_limits::tainted(name);
    let facts = SkipFacts {
        user_source_disabled: setting_sources.is_some_and(|sources| !sources.split(',').any(|s| s.trim() == "user")),
        period_set: !by_source.is_empty(),
        policy_sets_period: by_source.iter().any(|(source, _)| source == "policySettings"),
        empty_user_file: empty_user_settings_file(&crate::config::config_dir().join("settings.json"), SystemTime::now()),
        retention_governed: crate::managed_settings::admin_sources_set("cleanupPeriodDays") || crate::managed_settings::load_records_name(&RETENTION_KEYS),
        hipaa_or_zdr: tainted("hipaa") || tainted("zdr"),
        managed_unread: crate::managed_settings::policy_unreadable(),
        settings_errors: crate::settings_errors::all().iter().any(crate::managed_settings::SettingsFileError::stops),
        host_remote_awaited: host_delivers_remote_settings() && crate::managed_settings::remote_settings_awaited(),
    };
    let texts = std::cell::LazyCell::new(|| settings_texts(cwd));
    skip_reason_from(&facts, |key, sources| key_presence(&texts, key, sources))
}

pub(crate) fn sweep(cwd: &Path, setting_sources: Option<&str>) -> bool {
    let days = crate::config::settings_value(cwd, "cleanupPeriodDays").as_ref().and_then(serde_json::Value::as_f64).unwrap_or(30.0);
    if skip_reason(cwd, setting_sources).is_some() || days <= 0.0 || !days.is_finite() {
        return false;
    }
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs_f64(days.min(100_000.0) * 86_400.0)) else {
        return false;
    };
    crate::config::sweep_old_transcripts(cwd);
    let root = crate::config::config_dir();
    for (dir, suffix, keep) in [
        ("plans", ".md", ""), ("shell-snapshots", ".sh", ""),
        ("debug", "", "latest"), ("backups", "", ""),
        ("telemetry", ".json", ""), ("traces", ".json", ""),
        ("startup-perf", ".txt", ""), ("startup-perf", ".json", ""),
        ("dump-prompts", ".jsonl", ""), ("feedback-bundles", ".zip", ""),
        ("usage-data/facets", ".json", ""), ("usage-data/session-meta", ".json", ""),
    ] {
        sweep_files(&root.join(dir), suffix, keep, cutoff);
    }
    for dir in ["file-history", "session-env", "tasks", "uploads"] {
        sweep_directories(&root.join(dir), cutoff);
    }
    remove_file_older(&crate::mcp::discover_verdicts::file(), cutoff);
    sweep_jobs(&root, cutoff);
    crate::mcpb::sweep(cutoff);
    let now = SystemTime::now();
    if let (Some(merged), Some(floor)) = (js_cutoff(days, now), floor_period().and_then(|floor| js_cutoff(floor, now))) {
        sweep_set_aside_data(&crate::plugin_hooks::plugins_dir().join("data").join(".set-aside"), merged.min(floor));
    }
    true
}

fn finished_job(dir: &Path) -> Option<(bool, serde_json::Value)> {
    let path = dir.join("state.json");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 8_388_608 {
        return None;
    }
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    let finished = matches!(state.get("state").and_then(serde_json::Value::as_str), Some("done" | "failed" | "stopped"))
        && state.get("tempo").and_then(serde_json::Value::as_str) != Some("active");
    Some((finished, state))
}

fn sweep_jobs(root: &Path, cutoff: SystemTime) {
    let jobs = root.join("jobs");
    let settled = jobs.join("settled");
    sweep_files(&settled, ".json", "", cutoff);
    let _ = std::fs::remove_dir(&settled);
    let (roster_read, live) = crate::bg_service::roster_live_workers();
    let mut keep = live.clone();
    keep.extend(crate::bg::load_pins().unwrap_or_default());
    for entry in entries(&jobs) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) || keep.contains(&name) {
            continue;
        }
        let dir = entry.path();
        if !std::fs::metadata(&dir).is_ok_and(|meta| meta.modified().is_ok_and(|time| time < cutoff)) {
            continue;
        }
        let Some((true, state)) = finished_job(&dir) else { continue };
        if let Some(worktree) = state.get("worktreePath").and_then(serde_json::Value::as_str).filter(|path| !path.is_empty()) {
            let text = |key: &str| state.get(key).and_then(serde_json::Value::as_str);
            let hook_based = state.get("worktreeHookBased") == Some(&serde_json::Value::Bool(true))
                || state.pointer("/worktreeCopy/madeBy").and_then(serde_json::Value::as_str) == Some("mod");
            crate::worktree_launch::reap_job_worktree(Path::new(worktree), text("worktreeBranch"), text("originCwd").map(Path::new), hook_based, cutoff);
        }
        let _ = remove_tree(&dir);
    }
    let _ = std::fs::remove_dir(&jobs);
    for log in ["daemon.log", "daemon.log.1"] {
        remove_file_older(&root.join(log), cutoff);
    }
    let daemon = root.join("daemon");
    let roster = daemon.join("roster.json");
    if roster_read && live.is_empty() {
        remove_file_older(&roster, cutoff);
    }
    for entry in entries(&daemon) {
        if entry.file_name().to_string_lossy().starts_with("roster.json.corrupt.") && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            remove_file_older(&entry.path(), cutoff);
        }
    }
}

fn remove_file_older(path: &Path, cutoff: SystemTime) {
    if std::fs::metadata(path).and_then(|meta| meta.modified()).is_ok_and(|modified| modified < cutoff) {
        let _ = std::fs::remove_file(path);
    }
}

#[derive(Debug)]
pub(crate) enum RemoveTreeError {
    Io(std::io::Error),
    StillThere(String),
}

impl std::fmt::Display for RemoveTreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoveTreeError::Io(error) => write!(f, "{error}"),
            RemoveTreeError::StillThere(message) => f.write_str(message),
        }
    }
}

const REMOVE_TREE_RETRY_STEP: Duration = Duration::from_millis(50);

pub(crate) fn remove_tree(path: &Path) -> Result<(), RemoveTreeError> {
    remove_tree_with(path, |path| std::fs::remove_dir_all(path))
}

fn remove_tree_with(path: &Path, mut rm: impl FnMut(&Path) -> std::io::Result<()>) -> Result<(), RemoveTreeError> {
    let mut attempt = 1u32;
    loop {
        match rm(path) {
            Ok(()) => {}
            Err(error) if matches!(crate::node_path::error_code(&error).as_str(), "ENOTEMPTY" | "ENOENT") => {}
            // remove_dir_all can return the child's EACCES instead of the
            // parent's ENOTEMPTY when a readable folder cannot be emptied.
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied
                && real_directory(path)
                && std::fs::read_dir(path).is_ok_and(|mut entries| matches!(entries.next(), Some(Ok(_)))) => {}
            Err(error) => return Err(RemoveTreeError::Io(error)),
        }
        match std::fs::symlink_metadata(path) {
            Ok(_) => {}
            Err(error) if matches!(crate::node_path::error_code(&error).as_str(), "ENOENT" | "ENOTDIR") => return Ok(()),
            Err(error) => return Err(RemoveTreeError::Io(error)),
        }
        if attempt == 3 {
            return Err(RemoveTreeError::StillThere(format!(
                "'{}' is still on disk after three tries to delete it. A program may be writing to it, such as a running Claude Code session, or you may not have permission to change it. Stop that program or fix the permissions, then delete it yourself.",
                path.display()
            )));
        }
        std::thread::sleep(REMOVE_TREE_RETRY_STEP * attempt);
        attempt += 1;
    }
}

fn real_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn sweep_files(dir: &Path, suffix: &str, keep: &str, cutoff: SystemTime) {
    if !real_directory(dir) { return; }
    for entry in entries(dir) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == keep || !name.ends_with(suffix) || !entry.file_type().is_ok_and(|t| t.is_file()) { continue; }
        remove_file_older(&entry.path(), cutoff);
    }
}

fn sweep_directories(dir: &Path, cutoff: SystemTime) {
    if !real_directory(dir) { return; }
    for entry in entries(dir) {
        if entry.file_type().is_ok_and(|t| t.is_dir())
            && entry.metadata().is_ok_and(|m| m.modified().is_ok_and(|t| t < cutoff))
        {
            let _ = remove_tree(&entry.path());
        }
    }
}

fn js_cutoff(days: f64, now: SystemTime) -> Option<SystemTime> {
    const LIMIT_MS: f64 = 8.64e15;
    let now_ms = match now.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => after.as_millis() as f64,
        Err(before) => -(before.duration().as_millis() as f64),
    };
    let at = now_ms - days * 86_400_000.0;
    if !at.is_finite() || at.abs() > LIMIT_MS {
        return None;
    }
    let span = Duration::from_millis(at.abs() as u64);
    if at >= 0.0 { SystemTime::UNIX_EPOCH.checked_add(span) } else { SystemTime::UNIX_EPOCH.checked_sub(span) }
}

fn floor_period_days(trusted: Option<f64>, user_file: Option<f64>, admin_tier: Option<f64>) -> Option<f64> {
    const DEFAULT_DAYS: f64 = 30.0;
    let own = trusted.unwrap_or(match user_file {
        Some(days) if days > DEFAULT_DAYS => days,
        _ => DEFAULT_DAYS,
    });
    let tier = admin_tier.unwrap_or(own);
    let days = if own == 0.0 || tier == 0.0 { 0.0 } else { own.max(tier) };
    (days != 0.0).then_some(days)
}

fn floor_period() -> Option<f64> {
    const KEY: &str = "cleanupPeriodDays";
    let by_source = crate::config::setting_by_source(KEY);
    let days = |value: &serde_json::Value| value.as_f64();
    let trusted = ["policySettings", "flagSettings", "userSettings"]
        .iter()
        .find_map(|wanted| by_source.iter().find(|(source, _)| source == wanted).and_then(|(_, value)| days(value)));
    let user_file = by_source.iter().find(|(source, _)| source == "userSettings").map(|(_, value)| value.clone()).or_else(|| {
        let text = std::fs::read_to_string(crate::config::config_dir().join("settings.json")).ok()?;
        serde_json::from_str::<serde_json::Value>(&text).ok()?.get(KEY).cloned()
    });
    let admin_tier = crate::managed_settings::admin_tier_value(KEY);
    floor_period_days(trusted, user_file.as_ref().and_then(days), admin_tier.as_ref().and_then(days))
}

fn set_aside_stamp(name: &str) -> Option<SystemTime> {
    static STAMP: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^(\d{4})-(\d{2})-(\d{2})T(\d{2})-(\d{2})-(\d{2})Z\.[0-9a-f]{12}$").unwrap());
    let parts = STAMP.captures(name)?;
    let field = |index: usize| parts[index].parse::<u32>().ok();
    let (year, month, day, hour, minute, second) = (field(1)?, field(2)?, field(3)?, field(4)?, field(5)?, field(6)?);
    let fits = (1..=12).contains(&month) && (1..=31).contains(&day) && minute < 60 && second < 60 && (hour < 24 || hour == 24 && minute == 0 && second == 0);
    if !fits {
        return None;
    }
    let start = chrono::NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month, 1)?.and_hms_opt(0, 0, 0)?;
    let offset = chrono::Duration::days(i64::from(day) - 1) + chrono::Duration::seconds(i64::from(hour * 3600 + minute * 60 + second));
    let ms = (start + offset).and_utc().timestamp_millis();
    let span = Duration::from_millis(ms.unsigned_abs());
    if ms >= 0 { SystemTime::UNIX_EPOCH.checked_add(span) } else { SystemTime::UNIX_EPOCH.checked_sub(span) }
}

fn sweep_set_aside_data(dir: &Path, cutoff: SystemTime) {
    for entry in entries(dir) {
        let Some(stamped) = entry.file_name().to_str().and_then(set_aside_stamp) else { continue };
        if stamped >= cutoff || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let _ = std::fs::remove_dir_all(entry.path());
    }
    if real_directory(dir) {
        let _ = std::fs::remove_dir(dir);
    }
}

fn remove_temp_entry(path: &Path) -> Result<(), ()> {
    match std::fs::symlink_metadata(path) {
        Err(error) if matches!(crate::node_path::error_code(&error).as_str(), "ENOENT" | "ENOTDIR") => Ok(()),
        Err(_) => Err(()),
        Ok(meta) if meta.is_dir() => remove_tree(path).map_err(|_| ()),
        Ok(_) => std::fs::remove_file(path).map_err(|_| ()),
    }
}

pub(crate) struct SessionTemps {
    root: Option<PathBuf>,
    left: std::collections::HashMap<String, i64>,
    plain: bool,
}

impl SessionTemps {
    pub(crate) fn open() -> SessionTemps {
        SessionTemps::at(crate::temp_root::ensure().ok())
    }

    fn at(root: Option<PathBuf>) -> SessionTemps {
        SessionTemps { root: root.filter(|root| real_directory(root)), left: Default::default(), plain: true }
    }

    pub(crate) fn other_entry(&mut self, is_file: bool) {
        self.plain &= is_file;
    }

    pub(crate) fn count(&mut self, stem: &str) {
        *self.left.entry(stem.to_string()).or_insert(0) += 1;
    }

    pub(crate) fn removed(&mut self, project: &str, stem: &str, session: bool, cutoff: SystemTime) {
        *self.left.entry(stem.to_string()).or_insert(1) -= 1;
        let Some(root) = self.root.as_ref().filter(|_| session) else { return };
        let folder = root.join(project);
        let Ok(meta) = std::fs::symlink_metadata(&folder) else { return };
        if !meta.is_dir() {
            return;
        }
        if remove_temp_entry(&folder.join(stem)).is_err() {
            return;
        }
        if meta.modified().is_ok_and(|modified| modified < cutoff) {
            let _ = std::fs::remove_dir(&folder);
        }
    }

    pub(crate) fn finish(self) {
        let current = crate::runtime_env::var("CLAUDE_SESSION_ID").unwrap_or_default();
        let registry = crate::config::config_dir().join("sessions");
        let live = || (!crate::desktop_launch::registry_unreadable(&registry)).then(|| crate::registry_names::live_names().into_iter().map(|live| live.session_id).collect::<Vec<String>>());
        self.finish_with(&current, live);
    }

    fn finish_with(self, current: &str, live: impl FnOnce() -> Option<Vec<String>>) {
        let plain = self.plain;
        let Some(root) = self.root.filter(|_| plain) else { return };
        let mut gone: std::collections::HashSet<String> =
            self.left.into_iter().filter(|(stem, left)| *left == 0 && uuid::Uuid::parse_str(stem).is_ok()).map(|(stem, _)| stem).collect();
        if gone.is_empty() {
            return;
        }
        let Some(live) = live() else {
            return;
        };
        gone.remove(current);
        for session in live {
            gone.remove(&session);
        }
        if gone.is_empty() {
            return;
        }
        let Ok(folders) = std::fs::read_dir(&root) else {
            return;
        };
        for folder in folders.flatten() {
            if !folder.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let path = folder.path();
            let held: Vec<std::ffi::OsString> = match std::fs::read_dir(&path) {
                Ok(entries) => entries.flatten().map(|entry| entry.file_name()).filter(|name| name.to_str().is_some_and(|name| gone.contains(name))).collect(),
                Err(_) => continue,
            };
            if held.is_empty() || !real_directory(&path) {
                continue;
            }
            for name in held {
                let _ = remove_temp_entry(&path.join(name));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sentinel_is_fresh_for_a_day() {
        let path = std::env::temp_dir().join(format!("last-cleanup-{}", uuid::Uuid::new_v4()));
        let now = SystemTime::now();
        assert!(!sentinel_fresh_at(&path, now));
        std::fs::write(&path, "2026-01-01T00:00:00.000Z").unwrap();
        assert!(sentinel_fresh_at(&path, now));
        assert!(!sentinel_fresh_at(&path, now + SENTINEL_FRESH + Duration::from_secs(1)));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_folder_still_there_is_tried_three_times_then_reported() {
        let root = std::env::temp_dir().join(format!("remove-tree-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("held/inner")).unwrap();
        let mut tries = 0;
        let outcome = remove_tree_with(&root.join("held"), |_| {
            tries += 1;
            Ok(())
        });
        assert_eq!(tries, 3);
        match outcome {
            Err(RemoveTreeError::StillThere(message)) => assert!(message.starts_with(&format!("'{}' is still on disk after three tries", root.join("held").display()))),
            other => panic!("expected StillThere, got {other:?}"),
        }
        let mut tries = 0;
        let outcome = remove_tree_with(&root.join("held"), |path| {
            tries += 1;
            if tries == 1 {
                return Err(crate::platform::errno_error(libc::ENOTEMPTY));
            }
            std::fs::remove_dir_all(path)
        });
        assert!(outcome.is_ok());
        assert_eq!(tries, 2);
        assert!(!root.join("held").exists());
        std::fs::create_dir_all(root.join("held")).unwrap();
        let mut tries = 0;
        let outcome = remove_tree_with(&root.join("held"), |_| {
            tries += 1;
            Err(crate::platform::errno_error(libc::EACCES))
        });
        assert!(matches!(outcome, Err(RemoveTreeError::Io(_))));
        assert_eq!(tries, 1);
        std::fs::write(root.join("held/child"), "kept").unwrap();
        let outcome = remove_tree_with(&root.join("held"), |_| Err(crate::platform::errno_error(libc::EACCES)));
        assert!(matches!(outcome, Err(RemoveTreeError::StillThere(_))));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_sweep_pauses_for_each_reason_the_reference_gives() {
        let none = |_: &str, _: Option<&[&str]>| Presence::Absent;
        let decide = |facts: SkipFacts| skip_reason_from(&facts, none);
        assert_eq!(decide(SkipFacts::default()), None);
        assert_eq!(decide(SkipFacts { user_source_disabled: true, ..SkipFacts::default() }), Some("user_source_disabled"));
        assert_eq!(decide(SkipFacts { user_source_disabled: true, period_set: true, ..SkipFacts::default() }), None);
        let all = SkipFacts { policy_sets_period: true, period_set: true, empty_user_file: true, managed_unread: true, settings_errors: true, host_remote_awaited: true, ..SkipFacts::default() };
        assert_eq!(skip_reason_from(&all, |_, _| Presence::Unknowable), None);
        assert_eq!(decide(SkipFacts { empty_user_file: true, ..SkipFacts::default() }), Some("settings_unknowable"));
        assert_eq!(decide(SkipFacts { empty_user_file: true, retention_governed: true, ..SkipFacts::default() }), None);
        assert_eq!(decide(SkipFacts { empty_user_file: true, hipaa_or_zdr: true, ..SkipFacts::default() }), None);
        assert_eq!(decide(SkipFacts { managed_unread: true, ..SkipFacts::default() }), Some("settings_unknowable"));
        assert_eq!(decide(SkipFacts { managed_unread: true, hipaa_or_zdr: true, ..SkipFacts::default() }), None);
        let errors = SkipFacts { settings_errors: true, ..SkipFacts::default() };
        assert_eq!(decide(errors), None);
        assert_eq!(skip_reason_from(&errors, |_, _| Presence::Unknowable), Some("settings_unknowable"));
        assert_eq!(skip_reason_from(&errors, |_, _| Presence::Present), Some("settings_invalid_key_set"));
        let asked = std::cell::RefCell::new(Vec::new());
        let desktop_only = skip_reason_from(&errors, |key, sources| {
            asked.borrow_mut().push((key.to_string(), sources.map(|sources| sources.iter().map(|source| source.to_string()).collect::<Vec<String>>())));
            if key == "desktopSessionCleanupPeriodDays" { Presence::Present } else { Presence::Absent }
        });
        assert_eq!(desktop_only, Some("settings_invalid_key_set"));
        assert_eq!(
            asked.into_inner(),
            [("cleanupPeriodDays".to_string(), None), ("desktopSessionCleanupPeriodDays".to_string(), Some(vec!["userSettings".to_string(), "flagSettings".to_string()]))]
        );
        assert_eq!(decide(SkipFacts { host_remote_awaited: true, ..SkipFacts::default() }), Some("remote_settings_unknowable"));
        assert_eq!(decide(SkipFacts { managed_unread: true, host_remote_awaited: true, ..SkipFacts::default() }), Some("settings_unknowable"));
    }

    #[test]
    fn a_key_is_present_absent_or_unknowable_as_the_files_are_written() {
        let missing = || Err(crate::platform::errno_error(libc::ENOENT));
        let key = "cleanupPeriodDays";
        let files = vec![("userSettings", Ok("{\"cleanupPeriodDays\": \"x\"}".to_string())), ("projectSettings", missing()), ("localSettings", Ok("  ".to_string()))];
        assert_eq!(key_presence(&files, key, None), Presence::Present);
        assert_eq!(key_presence(&files, key, Some(&["flagSettings"])), Presence::Absent);
        let managed = vec![("userSettings", Ok("{}".to_string())), ("policySettings", Ok("{\"cleanupPeriodDays\": 9}".to_string()))];
        assert_eq!(key_presence(&managed, key, None), Presence::Absent);
        let broken = vec![("userSettings", Ok("{\"cleanupPeriodDays\": 9}".to_string())), ("policySettings", Ok("{".to_string()))];
        assert_eq!(key_presence(&broken, key, None), Presence::Unknowable);
        assert_eq!(key_presence(&[("flagSettings", Ok("[1]".to_string()))], key, None), Presence::Unknowable);
        assert_eq!(key_presence(&[("userSettings", Err(crate::platform::errno_error(libc::EACCES)))], key, None), Presence::Unknowable);
    }

    #[test]
    fn an_empty_settings_file_written_lately_counts_as_unknowable() {
        let dir = std::env::temp_dir().join(format!("retention-empty-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let now = SystemTime::now();
        assert!(!empty_user_settings_file(&path, now));
        std::fs::write(&path, "").unwrap();
        assert!(empty_user_settings_file(&path, now + Duration::from_secs(1)));
        assert!(!empty_user_settings_file(&path, now + DEFAULT_PERIOD + Duration::from_secs(1)));
        assert!(!empty_user_settings_file(&path, now - Duration::from_secs(3600)), "written in the future");
        std::fs::write(&path, "{}").unwrap();
        assert!(!empty_user_settings_file(&path, now + Duration::from_secs(1)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn set_aside_plugin_data_goes_once_its_stamp_is_past_the_longer_period() {
        assert_eq!(floor_period_days(None, None, None), Some(30.0));
        assert_eq!(floor_period_days(None, Some(90.0), None), Some(90.0));
        assert_eq!(floor_period_days(None, Some(7.0), None), Some(30.0));
        assert_eq!(floor_period_days(Some(7.0), Some(90.0), None), Some(7.0));
        assert_eq!(floor_period_days(Some(7.0), None, Some(60.0)), Some(60.0));
        assert_eq!(floor_period_days(Some(7.0), None, Some(0.0)), None);

        let millis = |name: &str| set_aside_stamp(name).map(|at| at.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis());
        assert_eq!(millis("2026-02-30T00-00-00Z.0123456789ab"), Some(1_772_409_600_000));
        assert_eq!(millis("2026-01-01T24-00-00Z.0123456789ab"), Some(1_767_312_000_000));
        assert_eq!(millis("2026-13-01T00-00-00Z.0123456789ab"), None);
        assert_eq!(millis("2026-01-32T00-00-00Z.0123456789ab"), None);
        assert_eq!(millis("2026-01-01T23-60-00Z.0123456789ab"), None);
        assert_eq!(millis("2026-01-01T00-00-00Z.0123456789AB"), None);

        let now = SystemTime::now();
        assert_eq!(js_cutoff(1e9, now), None, "out of a JavaScript date's range");
        let cutoff = js_cutoff(30.0, now).unwrap();
        assert_eq!(now.duration_since(cutoff).unwrap().as_secs(), 30 * 86_400);

        let dir = std::env::temp_dir().join(format!("retention-set-aside-{}", uuid::Uuid::new_v4())).join(".set-aside");
        let old = dir.join("2020-01-01T00-00-00Z.0123456789ab");
        let fresh = dir.join("2999-01-01T00-00-00Z.0123456789ab");
        let unstamped = dir.join("not-a-stamp");
        for folder in [&old, &fresh, &unstamped] {
            std::fs::create_dir_all(folder.join("plugin")).unwrap();
        }
        std::fs::write(dir.join("2020-01-02T00-00-00Z.0123456789ab"), "a file").unwrap();
        sweep_set_aside_data(&dir, cutoff);
        assert!(!old.exists() && fresh.exists() && unstamped.exists());
        for leftover in [fresh, unstamped, dir.join("2020-01-02T00-00-00Z.0123456789ab")] {
            let _ = std::fs::remove_dir_all(&leftover).or_else(|_| std::fs::remove_file(&leftover));
        }
        sweep_set_aside_data(&dir, cutoff);
        assert!(!dir.exists(), "an empty .set-aside goes");
        sweep_set_aside_data(&dir, cutoff);
        assert!(!dir.exists());
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn expired_sessions_lose_their_temp_folders_under_every_working_directory() {
        let root = std::env::temp_dir().join(format!("retention-temps-{}", uuid::Uuid::new_v4()));
        let [moved, kept, live, current] = std::array::from_fn::<_, 4, _>(|_| uuid::Uuid::new_v4().to_string());
        for (project, session) in [("-a", &moved), ("-b", &moved), ("-b", &kept), ("-b", &live), ("-b", &current)] {
            std::fs::create_dir_all(root.join(project).join(session).join("images")).unwrap();
        }
        std::fs::write(root.join("-a").join(&moved).join("images").join("1.png"), "png").unwrap();
        let later = SystemTime::now() + Duration::from_secs(3600);
        let mut temps = SessionTemps::at(Some(root.clone()));
        for session in [&moved, &kept, &kept, &live, &current] {
            temps.count(session);
        }
        temps.count("agent-a1");
        for session in [&moved, &kept, &live, &current] {
            temps.removed("-a", session, true, later);
        }
        temps.removed("-a", "agent-a1", false, later);
        assert!(!root.join("-a").exists(), "the project's temp folder goes once empty and past the cutoff");
        temps.finish_with(&current, || Some(vec![live.clone()]));
        assert!(!root.join("-b").join(&moved).exists(), "left under another working directory");
        for session in [&kept, &live, &current] {
            assert!(root.join("-b").join(session).exists(), "{session} stays");
        }

        let mut unread = SessionTemps::at(Some(root.clone()));
        unread.count(&kept);
        unread.removed("-c", &kept, true, later);
        unread.finish_with(&current, || None);
        assert!(root.join("-b").join(&kept).exists());

        let mut odd = SessionTemps::at(Some(root.clone()));
        odd.other_entry(false);
        odd.count(&kept);
        odd.removed("-c", &kept, true, later);
        odd.finish_with(&current, || Some(Vec::new()));
        assert!(root.join("-b").join(&kept).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
