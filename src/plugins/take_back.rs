use std::collections::HashSet;
use std::path::Path;

use serde_json::{Map, Value};

use super::{local_root, plugin_key, plugins_dir, seed_managed};

fn set_aside_key(stamp: &str, key: &str) -> String {
    format!(".set-aside/{stamp}/{key}")
}

fn stamp() -> String {
    let now = chrono::Utc::now().format("%Y-%m-%dT%H-%M-%SZ");
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    format!("{now}.{}", bytes[..6].iter().map(|byte| format!("{byte:02x}")).collect::<String>())
}

fn folded(name: &str) -> String {
    name.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch.to_ascii_lowercase() } else { '-' }).collect()
}

const PIN_FIELDS: [&str; 4] = ["ref", "sha", "version", "sha256"];

fn kept_plugins(from: &Value, declared: &Value, compare_pins: bool) -> HashSet<String> {
    let kind = |value: &Value| value.get("source").and_then(Value::as_str).map(str::to_string);
    let name = |value: &Value| value.get("name").cloned();
    if kind(from).as_deref() != Some("settings") || kind(declared).as_deref() != Some("settings") || name(from) != name(declared) {
        return HashSet::new();
    }
    let unpinned = |source: Option<&Value>| match source {
        Some(Value::Object(map)) => Value::Object(map.iter().filter(|(key, _)| !PIN_FIELDS.contains(&key.as_str())).map(|(key, value)| (key.clone(), value.clone())).collect()),
        other => other.cloned().unwrap_or(Value::Null),
    };
    let plugins = |value: &Value| value.get("plugins").and_then(Value::as_array).cloned().unwrap_or_default();
    let declared_plugins = plugins(declared);
    let (mut same, mut other) = (HashSet::new(), HashSet::new());
    for plugin in plugins(from) {
        let key = plugin_key(plugin.get("name").and_then(Value::as_str).unwrap_or(""));
        let found = declared_plugins.iter().find(|candidate| plugin_key(candidate.get("name").and_then(Value::as_str).unwrap_or("")) == key);
        let matches = found.is_some_and(|found| if compare_pins { found.get("source") == plugin.get("source") } else { unpinned(found.get("source")) == unpinned(plugin.get("source")) });
        if matches { same.insert(key) } else { other.insert(key) };
    }
    same.retain(|key| !other.contains(key));
    same
}

fn shown_url(url: &str) -> String {
    const KEPT: [&str; 8] = ["ref", "branch", "tag", "path", "file", "file_path", "version", "format"];
    let (head, query) = match url.split_once('?') {
        Some((head, query)) => (head, Some(query)),
        None => (url, None),
    };
    let head = match head.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) = rest.split_once('/').map_or((rest, None), |(authority, path)| (authority, Some(path)));
            let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
            match path {
                Some(path) => format!("{scheme}://{host}/{path}"),
                None => format!("{scheme}://{host}"),
            }
        }
        None => head.to_string(),
    };
    let Some(query) = query else { return head };
    let shown: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            None if pair.is_empty() => String::new(),
            None => "***".into(),
            Some((key, value)) if KEPT.contains(&key.to_lowercase().as_str()) && value.chars().all(|ch| ch.is_ascii_alphanumeric() || "_.~/-%".contains(ch)) => pair.to_string(),
            Some(_) => "***".into(),
        })
        .collect();
    format!("{head}?{}", shown.join("&"))
}

pub(super) fn source_phrase(source: &Value) -> String {
    let text = |key: &str| source.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let at_ref = || source.get("ref").and_then(Value::as_str).map(|reference| format!("@{reference}")).unwrap_or_default();
    match source.get("source").and_then(Value::as_str).unwrap_or("") {
        "github" => format!("github:{}{}", text("repo"), at_ref()),
        "url" => shown_url(&text("url")),
        "git" => format!("git:{}{}", shown_url(&text("url")), at_ref()),
        "npm" => format!("npm:{}", text("package")),
        "file" => format!("file:{}", text("path")),
        "directory" => format!("dir:{}", text("path")),
        "hostPattern" => format!("hostPattern:{}", text("hostPattern")),
        "pathPattern" => format!("pathPattern:{}", text("pathPattern")),
        "skills-dir" => "skills-dir".into(),
        "settings" => {
            let count = source.get("plugins").and_then(Value::as_array).map_or(0, Vec::len);
            format!("settings:{} ({count} {})", text("name"), if count == 1 { "plugin" } else { "plugins" })
        }
        "claudeai" => "claude.ai".into(),
        "pluginDirectory" => "Built in".into(),
        _ => "unknown source".into(),
    }
}

fn remove_cached(name: &str, keep: &HashSet<String>, only_orphaned: bool) -> std::result::Result<(), String> {
    let cache = plugins_dir().join("cache");
    let root = cache.join(name);
    let mut failures = Vec::new();
    match std::fs::symlink_metadata(&root) {
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(()),
        Err(error) => failures.push(format!("{}: {error}", root.display())),
        Ok(meta) if meta.file_type().is_symlink() => {
            if !only_orphaned {
                let _ = std::fs::remove_file(&root);
            }
            return Ok(());
        }
        Ok(_) => {
            let inside = matches!((crate::platform::canonicalize(&cache), crate::platform::canonicalize(&root)), (Ok(cache), Ok(root)) if root.starts_with(&cache));
            if !inside {
                failures.push(format!("{}: it resolves outside the plugin cache", root.display()));
            } else {
                remove_versions(&root, keep, only_orphaned, &mut failures);
            }
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    Err(format!("Could not withdraw the cached plugins of marketplace {}: {}", serde_json::to_string(name).unwrap_or_default(), failures.join("; ")))
}

fn remove_versions(root: &Path, keep: &HashSet<String>, only_orphaned: bool, failures: &mut Vec<String>) {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => return failures.push(format!("{}: {error}", root.display())),
    };
    for plugin in entries.flatten() {
        if keep.contains(&plugin_key(&plugin.file_name().to_string_lossy())) {
            continue;
        }
        let path = plugin.path();
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if !only_orphaned {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            Ok(meta) if meta.is_dir() => {}
            _ => continue,
        }
        let versions = match std::fs::read_dir(&path) {
            Ok(versions) => versions,
            Err(error) => {
                failures.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        for version in versions.flatten() {
            let at = version.path();
            let Ok(meta) = std::fs::symlink_metadata(&at) else { continue };
            if meta.is_dir() {
                if only_orphaned && std::fs::symlink_metadata(at.join(".orphaned_at")).is_err() {
                    continue;
                }
                if let Err(error) = std::fs::remove_dir_all(&at) {
                    failures.push(format!("{}: {error}", at.display()));
                }
            } else if !only_orphaned && (meta.file_type().is_symlink() || at.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))) {
                let _ = std::fs::remove_file(&at);
            }
        }
    }
}

struct Withdrawn {
    removed: Vec<String>,
    shared_data: Vec<String>,
}

fn withdraw(name: &str, keep: &HashSet<String>) -> std::result::Result<Withdrawn, String> {
    let unreadable = || format!(
        "The list of installed plugins (installed_plugins.json) could not be read, so the plugins of marketplace {} cannot be withdrawn. Repair or restore that file and try again.",
        serde_json::to_string(name).unwrap_or_default()
    );
    let (before, mut installed) = super::load_installed_state().map_err(|_| unreadable())?;
    let suffix = format!("@{name}");
    let ids: Vec<String> = installed.keys().filter(|id| id.strip_suffix(suffix.as_str()).is_some_and(|plugin| !keep.contains(&plugin_key(plugin)))).cloned().collect();
    if ids.is_empty() {
        return Ok(Withdrawn { removed: Vec::new(), shared_data: Vec::new() });
    }
    let folder = |id: &str| crate::plugin_hooks::data_dir(id).display().to_string().to_lowercase();
    let shared_data = ids.iter().filter(|id| installed.keys().any(|other| !ids.contains(other) && folder(other) == folder(id))).cloned().collect();
    let mut paths = Vec::new();
    for id in &ids {
        if let Some(Value::Array(records)) = installed.shift_remove(id) {
            paths.extend(records.iter().filter_map(|record| record.get("installPath").and_then(Value::as_str).map(str::to_string)));
        }
    }
    let staged = super::stage_installed_from(&installed, None, &before).map_err(|error| error.to_string())?;
    super::commit(&[staged]).map_err(|error| error.to_string())?;
    for path in &paths {
        super::mark_orphaned(path, &installed);
    }
    for id in &ids {
        crate::skills::debug_log_line(&format!("Removed installed plugin for marketplace removal: {id}"));
    }
    Ok(Withdrawn { removed: ids, shared_data })
}

fn set_aside_options(id: &str, stamp: &str) -> bool {
    let ids = super::option_ids(id);
    let settings = crate::config::config_dir().join("settings.json");
    let written = crate::config::update_settings_file(&settings, |settings| {
        let Some(configs) = settings.get_mut("pluginConfigs").and_then(Value::as_object_mut) else { return Ok(false) };
        let held: Vec<String> = ids.iter().filter(|key| configs.contains_key(key.as_str())).cloned().collect();
        for key in &held {
            if let Some(value) = configs.shift_remove(key) {
                configs.insert(set_aside_key(stamp, key), value);
            }
        }
        Ok(!held.is_empty())
    });
    if let Err(error) = &written {
        crate::skills::debug_log_at("WARN", &format!("deletePluginOptions: failed to clear settings.pluginConfigs[{id}]: {error}"));
    }
    written.is_ok()
}

pub(super) fn set_aside_secrets(id: &str, stamp: &str) -> bool {
    let ids = super::option_ids(id);
    let held = |key: &str| ids.iter().any(|id| key == id || key.strip_prefix(id.as_str()).is_some_and(|rest| rest.starts_with('/')));
    let moved = crate::oauth::mutate_credentials(|root| {
        let Some(secrets) = root.get("pluginSecrets").and_then(Value::as_object) else { return false };
        if !secrets.keys().any(|key| held(key)) {
            return false;
        }
        let (aside, kept): (Vec<_>, Vec<_>) = secrets.iter().map(|(key, value)| (key.clone(), value.clone())).partition(|(key, _)| held(key));
        let next: Map<String, Value> = kept.into_iter().chain(aside.into_iter().map(|(key, value)| (set_aside_key(stamp, &key), value))).collect();
        if let Some(root) = root.as_object_mut() {
            root.insert("pluginSecrets".into(), Value::Object(next));
        }
        true
    });
    if moved.is_err() {
        crate::skills::debug_log_at("WARN", &format!("deletePluginOptions: failed to clear pluginSecrets for {id} from keychain"));
    }
    moved.is_ok()
}

fn set_aside_data(id: &str) -> bool {
    let folder = crate::plugin_hooks::data_dir(id);
    match std::fs::symlink_metadata(&folder) {
        Err(_) => return true,
        Ok(meta) if meta.is_dir() && std::fs::remove_dir(&folder).is_ok() => return true,
        Ok(_) => {}
    }
    let aside = plugins_dir().join("data").join(".set-aside").join(stamp());
    if let Err(error) = std::fs::create_dir_all(&aside) {
        crate::skills::debug_log_at("WARN", &format!("Plugin data folder {} stays: {} could not be made: {error}", folder.display(), aside.display()));
        return false;
    }
    let target = aside.join(folder.file_name().unwrap_or_default());
    match std::fs::rename(&folder, &target) {
        Ok(()) => true,
        Err(error) => {
            crate::skills::debug_log_at("WARN", &format!("Plugin data folder {} did not move to {} as a whole: {error}", folder.display(), target.display()));
            let _ = std::fs::write(aside.join(format!("left-behind.{}.txt", folder.file_name().unwrap_or_default().to_string_lossy())), "");
            false
        }
    }
}

pub(super) fn take_back(name: &str, declared: &Value, known: &Map<String, Value>, secrets: &dyn Fn(&str, &str) -> bool) -> std::result::Result<(), String> {
    let aliases: Vec<String> = known.keys().filter(|key| folded(key) == folded(name)).cloned().collect();
    let entry = known.get(name);
    let location = |entry: &Value| entry.get("installLocation").and_then(Value::as_str).map(str::to_string);
    if entry.and_then(location).is_some_and(|at| seed_managed(Path::new(&at))) {
        return Ok(());
    }
    if aliases.is_empty() {
        return remove_cached(name, &HashSet::new(), true);
    }
    let stands_elsewhere = entry.and_then(|entry| entry.get("source")).is_none_or(|source| local_root(source) != local_root(declared));
    if !stands_elsewhere {
        return Ok(());
    }
    if super::load_installed_state().is_err() {
        return Err(format!(
            "The list of installed plugins (installed_plugins.json) could not be read, so marketplace {}, which managed settings declare, cannot be taken back from another source. Repair or restore that file and try again.",
            serde_json::to_string(name).unwrap_or_default()
        ));
    }
    let keep = match entry.and_then(|entry| entry.get("source")) {
        Some(source) if aliases.len() <= 1 => kept_plugins(source, declared, true),
        _ => HashSet::new(),
    };
    let mut seen = HashSet::new();
    for alias in std::iter::once(name.to_string()).chain(aliases) {
        if !seen.insert(alias.clone()) {
            continue;
        }
        let standing = known.get(&alias);
        remove_cached(&alias, &keep, false)?;
        let withdrawn = withdraw(&alias, &keep)?;
        let unchanged = match standing.and_then(|entry| entry.get("source")) {
            Some(source) if alias == name => kept_plugins(source, declared, false),
            _ => HashSet::new(),
        };
        let moved_before = alias == name && standing.and_then(|entry| entry.get("declaredByManagedSettings")) == Some(&Value::Bool(true));
        if !moved_before {
            for id in withdrawn.removed.iter().filter(|id| !unchanged.contains(&plugin_key(id.rsplit_once('@').map_or(id.as_str(), |(plugin, _)| plugin)))) {
                let stamp = stamp();
                set_aside_options(id, &stamp);
                secrets(id, &stamp);
                if !withdrawn.shared_data.contains(id) {
                    set_aside_data(id);
                }
            }
        }
        let was = standing.and_then(|entry| entry.get("source")).map_or_else(|| "unregistered".to_string(), source_phrase);
        crate::skills::debug_log_at(
            "WARN",
            &format!(
                "Marketplace '{name}' is declared by managed settings and '{alias}' stood from another source ({was}): withdrew {} install record(s) and the cached copies made under that name",
                withdrawn.removed.len()
            ),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_declared_name_standing_elsewhere_is_taken_back_and_its_plugin_set_aside() {
        if crate::runtime_env::var_os("TAKE_BACK_CHILD").is_none() {
            let dir = std::env::temp_dir().join(format!("take-back-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(dir.join("config")).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "plugin_market::take_back::tests::a_declared_name_standing_elsewhere_is_taken_back_and_its_plugin_set_aside"])
                .env("TAKE_BACK_CHILD", "1")
                .env("CLAUDE_CONFIG_DIR", dir.join("config"))
                .env("HOME", &dir)
                .env_remove("CLAUDE_CODE_PLUGIN_CACHE_DIR")
                .current_dir(&dir)
                .status()
                .unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            assert!(status.success());
            return;
        }
        let config = crate::config::config_dir();
        std::fs::create_dir_all(config.join("plugins/cache/acme/tool/1.0.0")).unwrap();
        std::fs::create_dir_all(config.join("plugins/cache/other/kept/1.0.0")).unwrap();
        let cached = config.join("plugins/cache/acme/tool/1.0.0").display().to_string();
        std::fs::write(
            config.join("plugins/installed_plugins.json"),
            serde_json::to_string_pretty(&json!({"version": 2, "plugins": {
                "tool@acme": [{"scope": "user", "installPath": cached, "version": "1.0.0"}],
                "kept@other": [{"scope": "user", "installPath": config.join("plugins/cache/other/kept/1.0.0").display().to_string(), "version": "1.0.0"}]
            }}))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(config.join("settings.json"), r#"{"pluginConfigs":{"tool@acme":{"options":{"level":"high"}},"kept@other":{"options":{}}}}"#).unwrap();
        std::fs::create_dir_all(config.join("plugins/data/tool-acme")).unwrap();
        std::fs::write(config.join("plugins/data/tool-acme/state.json"), "{}").unwrap();

        let known: Map<String, Value> = serde_json::from_value(json!({
            "acme": {"source": {"source": "github", "repo": "someone/acme"}, "installLocation": config.join("plugins/marketplaces/acme").display().to_string()}
        }))
        .unwrap();
        let declared = json!({"source": "github", "repo": "corp/acme"});
        let asked = std::cell::RefCell::new(Vec::new());
        let result = take_back("acme", &declared, &known, &|id, stamp| {
            asked.borrow_mut().push((id.to_string(), stamp.to_string()));
            true
        });

        let installed: Value = serde_json::from_str(&std::fs::read_to_string(config.join("plugins/installed_plugins.json")).unwrap()).unwrap();
        let settings: Value = serde_json::from_str(&std::fs::read_to_string(config.join("settings.json")).unwrap()).unwrap();
        let aside = std::fs::read_dir(config.join("plugins/data/.set-aside")).map(|entries| entries.count()).unwrap_or(0);
        assert_eq!(result, Ok(()));
        assert!(installed["plugins"].get("tool@acme").is_none(), "the record made under the declared name is withdrawn");
        assert!(installed["plugins"].get("kept@other").is_some());
        assert!(!config.join("plugins/cache/acme/tool/1.0.0").exists() && config.join("plugins/cache/other/kept/1.0.0").exists(), "only the declared name's cached copies go");
        let configs = settings["pluginConfigs"].as_object().unwrap();
        assert!(!configs.contains_key("tool@acme"));
        let (key, value) = configs.iter().find(|(key, _)| key.starts_with(".set-aside/")).expect("options set aside");
        assert!(key.ends_with("/tool@acme"));
        assert_eq!(value, &json!({"options": {"level": "high"}}));
        assert!(configs.contains_key("kept@other"));
        assert!(!config.join("plugins/data/tool-acme").exists() && aside == 1, "the data folder moves under data/.set-aside");
        let asked = asked.into_inner();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].0, "tool@acme");
        assert_eq!(key, &format!(".set-aside/{}/tool@acme", asked[0].1));
    }

    #[test]
    fn a_settings_source_keeps_the_plugins_both_list_alike() {
        let from = json!({"source": "settings", "name": "m", "plugins": [{"name": "Same", "source": "./a"}, {"name": "moved", "source": "./b"}]});
        let declared = json!({"source": "settings", "name": "m", "plugins": [{"name": "same", "source": "./a"}, {"name": "moved", "source": "./c"}]});
        assert_eq!(kept_plugins(&from, &declared, true), HashSet::from(["same".to_string()]));
        assert!(kept_plugins(&json!({"source": "github", "repo": "a/b"}), &declared, true).is_empty());
    }

    #[test]
    fn a_source_phrase_hides_credentials() {
        assert_eq!(source_phrase(&json!({"source": "git", "url": "https://user:tok@example.com/r.git?ref=main&token=abc", "ref": "v1"})), "git:https://example.com/r.git?ref=main&***@v1");
        assert_eq!(source_phrase(&json!({"source": "github", "repo": "o/r"})), "github:o/r");
    }
}
