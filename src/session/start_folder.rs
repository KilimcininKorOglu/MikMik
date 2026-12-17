use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use crate::tools::Runtime;

static RECORDED: LazyLock<Mutex<HashMap<PathBuf, PathBuf>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn recorded() -> std::sync::MutexGuard<'static, HashMap<PathBuf, PathBuf>> {
    RECORDED.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn record_from_env(sdk_url: Option<&str>, launched_in: &Path, working_dirs: &[PathBuf]) {
    let named = crate::env_registry::env_str("CLAUDE_RUNNER_START_FOLDER");
    crate::runtime_env::remove_var("CLAUDE_RUNNER_START_FOLDER");
    let Some(named) = named.filter(|named| !named.is_empty()) else { return };
    if sdk_url.is_none_or(str::is_empty) || !self_hosted() {
        return;
    }
    match usable(&named, launched_in, working_dirs) {
        Some(folder) => {
            recorded().insert(launched_in.to_path_buf(), folder);
        }
        None => crate::skills::debug_log_at(
            "WARN",
            &format!(
                "Start folder {named} is gone, behind a link or outside the working directories; staying in {}",
                launched_in.display()
            ),
        ),
    }
}

fn self_hosted() -> bool {
    crate::env_registry::env_str("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE").as_deref() == Some("self_hosted")
}

fn usable(named: &str, cwd: &Path, working_dirs: &[PathBuf]) -> Option<PathBuf> {
    let spelled = Path::new(named);
    let real = crate::platform::canonicalize(if spelled.is_absolute() { spelled.to_path_buf() } else { cwd.join(spelled) }).ok()?;
    (real.to_str()? == crate::unicode_norm::nfc(named) && crate::permissions::dir_inside_dirs(&real, working_dirs)).then_some(real)
}

pub(crate) fn active(root: &Path) -> Option<PathBuf> {
    recorded().get(root).cloned()
}

pub(crate) fn recorded_for<'a>(dirs: impl IntoIterator<Item = &'a Path>) -> Option<(PathBuf, PathBuf)> {
    let recorded = recorded();
    dirs.into_iter().find_map(|dir| recorded.get(dir).map(|folder| (dir.to_path_buf(), folder.clone())))
}

fn still_there(folder: &Path) -> bool {
    crate::platform::canonicalize(folder).is_ok_and(|real| real == folder) && folder.is_dir()
}

pub(crate) fn enter(rt: &Runtime) -> bool {
    let root = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).root.clone();
    let Some(folder) = active(&root).filter(|folder| still_there(folder)) else { return false };
    rt.set_cwd(folder.clone());
    rt.policy.lock().unwrap_or_else(|error| error.into_inner()).cwd = folder;
    true
}

pub(crate) fn as_root(path: &Path, root: &Path) -> PathBuf {
    match active(root) {
        Some(folder) if folder == path => root.to_path_buf(),
        _ => path.to_path_buf(),
    }
}

pub(crate) fn instructions_trigger(root: &Path) -> Option<PathBuf> {
    active(root).map(|folder| folder.join("CLAUDE.md"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn real_temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("claude-start-folder-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::platform::canonicalize(dir).unwrap()
    }

    #[test]
    fn a_start_folder_counts_only_as_an_existing_unlinked_folder_inside_the_working_directories() {
        let root = real_temp();
        let outside = real_temp();
        std::fs::create_dir_all(root.join("pkg/app")).unwrap();
        let roots = vec![root.clone()];
        let named = root.join("pkg").join("app");
        assert_eq!(usable(named.to_str().unwrap(), &root, &roots), Some(named.clone()));
        assert_eq!(usable(root.join("pkg/missing").to_str().unwrap(), &root, &roots), None);
        #[cfg(unix)]
        {
            crate::platform::symlink(root.join("pkg"), root.join("linked")).unwrap();
            assert_eq!(usable(root.join("linked/app").to_str().unwrap(), &root, &roots), None);
        }
        assert_eq!(usable("pkg/app", &root, &roots), None);
        assert_eq!(usable(&format!("{}/", named.display()), &root, &roots), None);
        assert_eq!(usable(&format!("{}{}..{}app", named.display(), std::path::MAIN_SEPARATOR, std::path::MAIN_SEPARATOR), &root, &roots), None);
        assert_eq!(usable(outside.to_str().unwrap(), &root, &roots), None);
        assert_eq!(usable(outside.to_str().unwrap(), &root, &[root.clone(), outside.clone()]), Some(outside.clone()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn the_recorded_folder_holds_only_for_the_launch_directory_and_stands_for_it() {
        let root = real_temp();
        let folder = root.join("pkg/svc");
        std::fs::create_dir_all(&folder).unwrap();
        recorded().insert(root.clone(), folder.clone());
        assert_eq!(active(&root), Some(folder.clone()));
        assert_eq!(active(&folder), None);
        assert_eq!(as_root(&folder, &root), root);
        assert_eq!(as_root(&root.join("other"), &root), root.join("other"));
        assert_eq!(instructions_trigger(&root), Some(folder.join("CLAUDE.md")));
        let denies = crate::sandbox::write_denies(&crate::sandbox::Policy::default(), &root);
        for path in [folder.join(".claude/settings.json"), root.join("pkg/.mcp.json"), root.join(".claude/hooks"), folder.join(".claude/loop.md")] {
            assert!(denies.contains(&path), "{}", path.display());
        }
        assert!(still_there(&folder));
        std::fs::remove_dir(&folder).unwrap();
        assert!(!still_there(&folder));
        recorded().remove(&root);
        let _ = std::fs::remove_dir_all(&root);
    }
}
