use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

const PRODUCERS_FRESH: Duration = Duration::from_millis(5000);
const INSTALLED_CAP: u64 = 4_194_304;

static PRODUCERS: Mutex<(Option<Instant>, BTreeSet<PathBuf>)> = Mutex::new((None, BTreeSet::new()));

fn cache_dir(cwd: &Path) -> PathBuf {
    crate::config::normalize_lexically(&cwd.join(crate::plugin_hooks::plugins_dir()))
}

fn plugin_config_dirs(cwd: &Path) -> Vec<PathBuf> {
    let config = crate::config::config_dir();
    let seeds = crate::runtime_env::var_os("CLAUDE_CODE_PLUGIN_SEED_DIR").unwrap_or_default();
    let mut dirs = vec![config.join("plugins"), config.join("cowork_plugins"), cache_dir(cwd)];
    dirs.extend(std::env::split_paths(&seeds).filter(|dir| !dir.as_os_str().is_empty()).map(|dir| crate::config::normalize_lexically(&cwd.join(dir))));
    let mut seen = BTreeSet::new();
    dirs.retain(|dir| seen.insert(dir.clone()));
    dirs
}

fn producers_in(installed: &Value, out: &mut BTreeSet<PathBuf>) {
    let Some(plugins) = installed.get("plugins").and_then(Value::as_object) else { return };
    for entries in plugins.values().filter_map(Value::as_array) {
        for entry in entries.iter().filter(|entry| entry.is_object()) {
            let current = entry.get("sourceProducerPath").and_then(Value::as_str);
            let previous = entry.get("previousProducerPaths").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
            for path in current.into_iter().chain(previous).map(Path::new).filter(|path| crate::platform::is_absolute(path)) {
                out.insert(crate::config::normalize_lexically(path));
            }
        }
    }
}

fn producers(cwd: &Path) -> Vec<PathBuf> {
    let mut guard = PRODUCERS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.0.is_none_or(|at| at.elapsed() >= PRODUCERS_FRESH) {
        for dir in plugin_config_dirs(cwd) {
            let path = dir.join("installed_plugins.json");
            let small = std::fs::metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() <= INSTALLED_CAP);
            let parsed = small.then(|| std::fs::read(&path).ok()).flatten().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            if let Some(installed) = parsed {
                producers_in(&installed, &mut guard.1);
            }
        }
        guard.0 = Some(Instant::now());
    }
    guard.1.iter().cloned().collect()
}

fn mcpb_dir(cwd: &Path) -> PathBuf {
    let named = crate::runtime_env::var_os("CLAUDE_CODE_PLUGIN_MCPB_DIR")
        .filter(|dir| crate::platform::is_absolute(dir))
        .map(|dir| crate::config::normalize_lexically(Path::new(&dir)))
        .filter(|dir| !cwd.starts_with(dir) && !dir.starts_with(cwd));
    named.unwrap_or_else(|| cache_dir(cwd).join("mcpb"))
}

pub(crate) fn prefixes(cwd: &Path) -> Vec<PathBuf> {
    if !crate::flags::on("tengu_parallel_lemur") {
        return Vec::new();
    }
    let mut folders: Vec<PathBuf> = crate::skills::cli_plugin_roots();
    folders.extend(producers(cwd));
    folders.push(mcpb_dir(cwd));
    not_holding(folders, cwd)
}

fn not_holding(folders: Vec<PathBuf>, cwd: &Path) -> Vec<PathBuf> {
    let real_cwd = crate::platform::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut out = Vec::new();
    for folder in folders {
        let real = crate::platform::canonicalize(&folder).ok();
        let holds_cwd = cwd.starts_with(&folder) || real.as_ref().is_some_and(|real| real_cwd.starts_with(real));
        if holds_cwd {
            continue;
        }
        out.extend(real.filter(|real| *real != folder));
        out.push(folder);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_producer_folder_an_install_records_is_owned() {
        let mut out = BTreeSet::new();
        producers_in(&json!({"version": 2, "plugins": {
            "a@m": [{"sourceProducerPath": "/src/a", "previousProducerPaths": ["/old/a", 3, "relative"]}],
            "b@m": [{"installPath": "/cache/b"}, "junk"],
        }}), &mut out);
        assert_eq!(out.into_iter().collect::<Vec<_>>(), [PathBuf::from("/old/a"), PathBuf::from("/src/a")]);
    }

    #[test]
    fn a_plugin_folder_is_owned_unless_the_session_started_in_it() {
        let base = std::env::temp_dir().join(format!("skill-owners-{}", uuid::Uuid::new_v4().simple()));
        let plugin = base.join("work").join("my-plugin");
        std::fs::create_dir_all(plugin.join("sub")).unwrap();
        let real_plugin = crate::platform::canonicalize(&plugin).unwrap();
        let above = not_holding(vec![plugin.clone()], &base.join("work"));
        assert!(above.contains(&plugin) && above.contains(&real_plugin), "{above:?}");
        assert!(not_holding(vec![plugin.clone()], &plugin).is_empty());
        assert!(not_holding(vec![plugin.clone()], &plugin.join("sub")).is_empty());
        std::fs::remove_dir_all(base).ok();
    }
}
