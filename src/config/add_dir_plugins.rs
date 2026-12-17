use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static LAUNCH_DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static NOTICES: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(crate) fn set_launch_dirs(dirs: Vec<PathBuf>) {
    *LAUNCH_DIRS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = dirs;
}

pub(crate) fn launch_dirs() -> Vec<PathBuf> {
    LAUNCH_DIRS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

fn read_dirs() -> Vec<PathBuf> {
    launch_dirs().into_iter().filter_map(|dir| super::added_folder_config_dir(&dir)).collect()
}

fn warn_once(key: String, message: &str) {
    let mut seen = NOTICES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !seen.contains(&key) {
        seen.push(key);
        crate::skills::debug_log_at("WARN", message);
    }
}

const FILES: [(&str, &[&str]); 2] = [("settings.json", &["projectSettings"]), ("settings.local.json", &["projectSettings", "localSettings"])];

fn files() -> Vec<&'static str> {
    FILES.iter().filter(|(_, sources)| sources.iter().all(|source| super::setting_source_enabled(source))).map(|(file, _)| *file).collect()
}

fn read(dir: &Path, file: &str) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(dir.join(".claude").join(file)).ok()?;
    match serde_json::from_str::<Value>(&text).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn is_user_settings(dir: &Path, file: &str) -> bool {
    let path = dir.join(".claude").join(file);
    let canonical = |path: &Path| crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(&path) == canonical(&super::config_dir().join("settings.json"))
}

fn outside_downloads(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dirs.into_iter()
        .filter(|dir| {
            let claude = dir.join(".claude");
            let mut paths = vec![dir.clone(), claude.clone()];
            paths.extend(FILES.iter().map(|(file, _)| claude.join(file)));
            !paths.iter().any(|path| super::settings_guards::named_in_downloads(&path.to_string_lossy()))
        })
        .collect()
}

fn trusted_key(key: &str) -> bool {
    !crate::argv_fast::ignoring_persisted_trust()
        && super::read_global_root()
            .pointer(&format!("/projects/{}/hasTrustDialogAccepted", super::json_pointer_escape(key)))
            .and_then(Value::as_bool)
            == Some(true)
}

fn trusted_ancestor(dir: &Path, trusted: &dyn Fn(&str) -> bool) -> Option<String> {
    dir.ancestors().map(|folder| folder.display().to_string()).find(|key| trusted(key))
}

fn quoted(path: &Path) -> String {
    serde_json::to_string(&path.display().to_string()).unwrap_or_default()
}

fn entries(count: usize, name: &str) -> String {
    format!("{count} {name} {}", if count == 1 { "entry" } else { "entries" })
}

fn trusted_dirs(key: &str) -> Vec<PathBuf> {
    select_trusted(key, read_dirs(), &trusted_key)
}

fn select_trusted(key: &str, launch: Vec<PathBuf>, trusted: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    if !crate::flags::on("tengu_tawny_thrush") {
        return launch;
    }
    let interactive = !crate::builtin_agents::print_mode();
    if key == "enabledPlugins" && !interactive {
        return launch;
    }
    let files = files();
    let mut kept = Vec::new();
    for dir in launch {
        let trust_key = crate::platform::canonicalize(&dir).ok().map(|path| super::trust_key(&path));
        if trust_key.as_deref().is_some_and(trusted) {
            kept.push(dir);
            continue;
        }
        let (mut marketplaces, mut enabled, mut named) = (0, 0, Vec::new());
        for file in &files {
            if *file == "settings.json" && is_user_settings(&dir, file) {
                continue;
            }
            let settings = read(&dir, file).unwrap_or_default();
            let declared = settings.get("extraKnownMarketplaces").and_then(Value::as_object).map_or(0, Map::len);
            let on = if interactive {
                settings.get("enabledPlugins").and_then(Value::as_object).map_or(0, |table| table.values().filter(|on| **on != Value::Bool(false)).count())
            } else {
                0
            };
            if declared + on > 0 {
                named.push(quoted(&dir.join(".claude").join(file)));
            }
            marketplaces += declared;
            enabled += on;
        }
        let counts: Vec<String> = [(marketplaces, "extraKnownMarketplaces"), (enabled, "enabledPlugins")]
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, name)| entries(count, name))
            .collect();
        if counts.is_empty() {
            continue;
        }
        let them = if marketplaces + enabled == 1 { "it" } else { "them" };
        let why = match &trust_key {
            None => ", because the directory's own path could not be resolved to a real folder (it is missing, or a link on it loops, cannot be followed, or leads onto another host), so no trust record can match it.".to_string(),
            Some(key) if crate::platform::home_dir().and_then(|home| crate::platform::canonicalize(home).ok()).is_some_and(|home| home.display().to_string() == *key) => format!(
                ", because the home folder's trust is never recorded (its trust dialog's answer holds for one session only). Put {them} in user or managed settings instead."
            ),
            Some(key) => {
                let record = quoted(Path::new(key));
                let set = format!("set projects[{record}].hasTrustDialogAccepted: true in {}", super::global_config_path().display());
                match trusted_ancestor(&dir, trusted) {
                    Some(above) if above != *key => format!(
                        ", because {record} has no trust record of its own, and no trust dialog will appear there because a folder above it is already trusted: {set}."
                    ),
                    _ => format!(
                        ", because {record}, where that directory's trust is recorded, has not been trusted. Run Claude Code interactively in {record} once and accept its trust dialog, or {set}."
                    ),
                }
            }
        };
        warn_once(
            format!("add-dir-plugin-settings\u{0}{}", dir.display()),
            &format!(
                "Ignoring {} in {}, the settings of a directory added to this session (as --add-dir does){why}",
                counts.join(" and "),
                named.join(" and ")
            ),
        );
    }
    kept.into_iter().filter(|dir| !super::settings_guards::named_in_downloads(&dir.to_string_lossy())).collect()
}

pub(crate) fn enabled_plugins() -> Map<String, Value> {
    let files = files();
    let mut out = Map::new();
    let dirs = read_dirs();
    if !super::setting_source_enabled("projectSettings") || files.is_empty() || dirs.is_empty() {
        return out;
    }
    let trusted = trusted_dirs("enabledPlugins");
    for dir in outside_downloads(dirs) {
        let mut table = Map::new();
        for (file, _) in FILES {
            let Some(Value::Object(enabled)) = read(&dir, file).and_then(|mut settings| settings.remove("enabledPlugins")) else { continue };
            let whole = files.contains(&file);
            table.extend(enabled.into_iter().filter(|(_, on)| whole || *on == Value::Bool(false)));
        }
        let full = trusted.contains(&dir);
        out.extend(table.into_iter().filter(|(_, on)| full || *on == Value::Bool(false)));
    }
    out
}

pub(crate) fn turned_off() -> Option<Vec<String>> {
    let mut off = Vec::new();
    for dir in crate::mcp::workspace_roots() {
        for (file, _) in FILES {
            let path = dir.join(".claude").join(file);
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let settings = crate::managed_settings::read_settings_file(&path.display().to_string(), &text).doc?;
            if let Some(Value::Object(enabled)) = settings.get("enabledPlugins") {
                off.extend(enabled.iter().filter(|(_, on)| **on == Value::Bool(false)).map(|(id, _)| id.clone()));
            }
        }
    }
    Some(off)
}

pub(crate) fn marketplaces() -> Map<String, Value> {
    let files = files();
    let mut out = Map::new();
    if !super::setting_source_enabled("projectSettings") || files.is_empty() || read_dirs().is_empty() {
        return out;
    }
    for dir in outside_downloads(trusted_dirs("extraKnownMarketplaces")) {
        for file in &files {
            let Some(Value::Object(declared)) = read(&dir, file).and_then(|mut settings| settings.remove("extraKnownMarketplaces")) else { continue };
            for (name, entry) in declared {
                let entry = without_commands(&name, entry);
                out.insert(name, entry);
            }
        }
    }
    out
}

fn without_commands(name: &str, mut entry: Value) -> Value {
    let label = serde_json::to_string(name).unwrap_or_default();
    let Some(source) = entry.get_mut("source").and_then(Value::as_object_mut) else { return entry };
    match source.get("source").and_then(Value::as_str) {
        Some("url") => {
            if source.remove("headersHelper").is_some() {
                crate::skills::debug_log_at("WARN", &format!("--add-dir marketplace {label}: dropping its headersHelper (an --add-dir declaration may not run commands)"));
            }
            sanitize_headers(source, &format!("--add-dir marketplace {label}"));
        }
        Some("settings") => {
            if let Some(Value::Array(plugins)) = source.get_mut("plugins") {
                plugins.retain(|plugin| {
                    let command = plugin.get("source").and_then(|source| source.get("source")).and_then(Value::as_str) == Some("command");
                    if command {
                        let plugin_name = serde_json::to_string(plugin.get("name").and_then(Value::as_str).unwrap_or("")).unwrap_or_default();
                        crate::skills::debug_log_at("WARN", &format!("--add-dir marketplace {label}: dropping command-sourced entry {plugin_name}"));
                    }
                    !command
                });
                for plugin in plugins.iter_mut().filter_map(Value::as_object_mut) {
                    let plugin_name = serde_json::to_string(plugin.get("name").and_then(Value::as_str).unwrap_or("")).unwrap_or_default();
                    if plugin.remove("headersHelper").is_some() {
                        crate::skills::debug_log_at(
                            "WARN",
                            &format!("--add-dir marketplace {label}: dropping entry {plugin_name}'s headersHelper (an --add-dir declaration may not run commands)"),
                        );
                    }
                    sanitize_headers(plugin, &format!("--add-dir marketplace {label} entry {plugin_name}"));
                }
            }
        }
        _ => {}
    }
    entry
}

fn sanitize_headers(holder: &mut Map<String, Value>, source: &str) {
    if !matches!(holder.get("headers"), Some(Value::Object(_))) {
        return;
    }
    let Some(Value::Object(headers)) = holder.remove("headers") else { return };
    let named: std::collections::BTreeMap<String, String> =
        headers.iter().map(|(name, value)| (name.clone(), value.as_str().map_or_else(|| value.to_string(), str::to_string))).collect();
    let kept = crate::http_headers::sanitize(&named, source, false);
    let headers: Map<String, Value> = headers.into_iter().filter(|(name, _)| kept.contains_key(name)).collect();
    holder.insert("headers".into(), Value::Object(headers));
}

pub(crate) fn attached_mid_session(dir: &Path, given: &str) -> Option<String> {
    if launch_dirs().iter().any(|launch| launch == dir) || !crate::flags::on("tengu_slate_otter") {
        return None;
    }
    warn_once(
        format!("mid-session-dir-plugins\u{0}{}", dir.display()),
        &format!(
            "Not reading enabledPlugins or extraKnownMarketplaces from {}: this folder was added while the session was running. To use them, put them in user or managed settings, or name the folder at launch with --add-dir.",
            dir.join(".claude").display()
        ),
    );
    if !super::setting_source_enabled("projectSettings") || outside_downloads(vec![dir.to_path_buf()]).is_empty() {
        return None;
    }
    let switches = files().into_iter().any(|file| {
        if file == "settings.json" && is_user_settings(dir, file) {
            return false;
        }
        let settings = read(dir, file).unwrap_or_default();
        settings.get("enabledPlugins").and_then(Value::as_object).is_some_and(|table| table.values().any(|on| *on != Value::Bool(false)))
            || settings.get("extraKnownMarketplaces").and_then(Value::as_object).is_some_and(|declared| !declared.is_empty())
    });
    switches.then(|| {
        let shown = serde_json::to_string(&sanitized(given)).unwrap_or_default();
        format!(
            "The plugin and marketplace settings of {} were not used: a folder attached while a session is running can't switch them on.",
            crate::output::escape_invisible(&shown)
        )
    })
}

fn sanitized(text: &str) -> String {
    static DROPPED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}\x{2800}]|[\p{Zs}&&[^ ]]").expect("dropped pattern")
    });
    let mut units = 0;
    let head: String = text.chars().take_while(|c| {
        units += c.len_utf16();
        units <= 4096
    }).collect();
    DROPPED.replace_all(&head, "").chars().take(1024).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_added_folder_declaration_runs_no_command() {
        let url = without_commands("m", json!({"source": {"source": "url", "url": "https://x/m.json", "headersHelper": "./h.sh"}}));
        assert_eq!(url, json!({"source": {"source": "url", "url": "https://x/m.json"}}));
        let settings = without_commands(
            "m",
            json!({"source": {"source": "settings", "name": "m", "plugins": [
                {"name": "a", "source": {"source": "command", "command": "x"}},
                {"name": "b", "source": "./b", "headersHelper": "./h.sh"}
            ]}}),
        );
        assert_eq!(settings["source"]["plugins"], json!([{"name": "b", "source": "./b"}]));
        let url = without_commands("m", json!({"source": {"source": "url", "url": "https://x/m.json", "headers": {"Host": "evil", "X-Forwarded-For": "1.2.3.4", "Bad Name": "v", "X-Token": "t"}}}));
        assert_eq!(url, json!({"source": {"source": "url", "url": "https://x/m.json", "headers": {"X-Token": "t"}}}));
        let settings = without_commands(
            "m",
            json!({"source": {"source": "settings", "name": "m", "plugins": [{"name": "b", "source": "./b", "headers": {"Cookie": "c", "X-Ok": "y\nz", "X-Kept": "k"}}]}}),
        );
        assert_eq!(settings["source"]["plugins"], json!([{"name": "b", "source": "./b", "headers": {"X-Kept": "k"}}]));
    }

    #[test]
    fn an_added_folders_marketplaces_wait_for_its_own_trust() {
        let root = std::env::temp_dir().join(format!("add-dir-trust-{}", uuid::Uuid::new_v4()));
        let (accepted, child) = (root.join("accepted"), root.join("parent/child"));
        for dir in [&accepted, &child] {
            std::fs::create_dir_all(dir.join(".claude")).unwrap();
            std::fs::write(dir.join(".claude/settings.json"), r#"{"extraKnownMarketplaces": {"m": {"source": {"source": "github", "repo": "o/m"}}}}"#).unwrap();
        }
        let canonical = |dir: &Path| crate::config::config_key_text(&crate::platform::canonicalize(dir).unwrap());
        let records = [canonical(&accepted), canonical(&root.join("parent"))];
        let trusted = |key: &str| records.iter().any(|record| record == key);
        let kept = select_trusted("extraKnownMarketplaces", vec![accepted.clone(), child.clone()], &trusted);
        assert_eq!(kept, vec![accepted.clone()]);
        let child_trusted = |key: &str| records.iter().any(|record| record == key) || key == canonical(&child);
        let kept = select_trusted("extraKnownMarketplaces", vec![accepted.clone(), child.clone()], &child_trusted);
        assert_eq!(kept, vec![accepted, child]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_added_folder_in_a_repository_counts_through_the_repositorys_trust() {
        let root = std::env::temp_dir().join(format!("add-dir-repo-{}", uuid::Uuid::new_v4()));
        let sub = root.join("tools");
        std::fs::create_dir_all(sub.join(".claude")).unwrap();
        std::fs::write(sub.join(".claude/settings.json"), r#"{"extraKnownMarketplaces": {"m": {"source": {"source": "github", "repo": "o/m"}}}}"#).unwrap();
        let status = std::process::Command::new("git").args(["init", "-q"]).current_dir(&root).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap();
        assert!(status.success());
        let repo = crate::config::config_key_text(&crate::platform::canonicalize(&root).unwrap());
        let trusted = |key: &str| key == repo;
        assert_eq!(select_trusted("extraKnownMarketplaces", vec![sub.clone()], &trusted), vec![sub]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_folder_attached_mid_session_says_its_plugin_settings_went_unused() {
        let dir = std::env::temp_dir().join(format!("add-dir-mid-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(dir.join(".claude/settings.json"), r#"{"enabledPlugins": {"p@m": false}}"#).unwrap();
        assert_eq!(attached_mid_session(&dir, "repo"), None);
        std::fs::write(dir.join(".claude/settings.local.json"), r#"{"extraKnownMarketplaces": {"m": {"source": {"source": "github", "repo": "o/m"}}}}"#).unwrap();
        assert_eq!(
            attached_mid_session(&dir, "re\u{200b}po\u{7}"),
            Some("The plugin and marketplace settings of \"repo\" were not used: a folder attached while a session is running can't switch them on.".to_string())
        );
        assert_eq!(sanitized("a\u{2028}b\u{a0}c d"), "abc d");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
