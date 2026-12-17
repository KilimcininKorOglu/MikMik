use super::*;
use crate::platform::{MetadataExt, Stat};

const OLD_ID: &str = "claude-test@builtin";
const RENAMED_ID: &str = "cc-plugin-claude-test@builtin";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Removed,
    Absent,
    NotDirectory,
    Shared,
    OwnerUnknown,
    Changed,
    InUse,
    Relocated,
    NotEmpty,
    Failed,
}

impl Outcome {
    fn words(self) -> &'static str {
        match self {
            Outcome::Removed => "removed",
            Outcome::NotDirectory => "left in place, it or the folder above it is a link or not a folder",
            Outcome::Shared => "left in place, it or the folder above it is not yours alone (owner, group or mode)",
            Outcome::OwnerUnknown => "left in place, the user id could not be read",
            Outcome::Changed => "left in place, it or the folder above it changed while it was checked; the next session tries again",
            Outcome::InUse => "left in place, an installed plugin uses it or the install list could not be read",
            Outcome::Relocated => "left in place, because it is in the plugins folder that CLAUDE_CODE_PLUGIN_CACHE_DIR names, and Claude Code does not remove it from there; delete it yourself if you no longer need it",
            Outcome::NotEmpty => "left in place, it is not empty",
            Outcome::Failed => "could not read it; the next session tries again",
            Outcome::Absent => "nothing to remove",
        }
    }
}

fn private(meta: &Stat) -> bool {
    let Some(uid) = crate::platform::getuid() else { return false };
    meta.uid() == uid && meta.mode() & 0o1002 == 0 && (meta.mode() & 0o020 == 0 || meta.gid() == uid && Some(meta.gid()) == crate::platform::getgid())
}

fn in_use(folder: &Path) -> bool {
    let Ok((_, installed)) = load_installed_state() else { return true };
    let lowered = folder.to_string_lossy().to_lowercase();
    installed.iter().any(|(id, records)| {
        records.as_array().is_some_and(|records| !records.is_empty())
            && crate::plugin_hooks::data_dir(id).to_string_lossy().to_lowercase() == lowered
    })
}

fn remove(id: &str, whole: bool) -> Outcome {
    let folder = crate::plugin_hooks::data_dir(id);
    let Ok(meta) = crate::platform::lstat(&folder) else {
        return match std::fs::symlink_metadata(&folder) {
            Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Outcome::Absent,
            _ => Outcome::Failed,
        };
    };
    if crate::runtime_env::var_os("CLAUDE_CODE_PLUGIN_CACHE_DIR").is_some_and(|dir| !dir.is_empty()) {
        return Outcome::Relocated;
    }
    let Some(parent) = folder.parent().map(Path::to_path_buf) else { return Outcome::Failed };
    let Ok(parent_meta) = crate::platform::lstat(&parent) else { return Outcome::Failed };
    if !meta.is_dir() || !parent_meta.is_dir() {
        return Outcome::NotDirectory;
    }
    // `process.getuid` is undefined on Windows.
    if crate::platform::getuid().is_none() {
        return Outcome::OwnerUnknown;
    }
    if !private(&meta) || !private(&parent_meta) {
        return Outcome::Shared;
    }
    if in_use(&folder) {
        return Outcome::InUse;
    }
    let (Ok(again), Ok(parent_again)) = (crate::platform::lstat(&folder), crate::platform::lstat(&parent)) else { return Outcome::Changed };
    if !again.is_dir() || !parent_again.is_dir() || (again.dev(), again.ino()) != (meta.dev(), meta.ino())
        || (parent_again.dev(), parent_again.ino()) != (parent_meta.dev(), parent_meta.ino()) || !private(&again) || !private(&parent_again)
    {
        return Outcome::Changed;
    }
    let removed = if whole { std::fs::remove_dir_all(&folder) } else { std::fs::remove_dir(&folder) };
    match removed {
        Ok(()) => Outcome::Removed,
        Err(error) if !whole && matches!(crate::platform::errno(&error), Some(libc::ENOTEMPTY | libc::EEXIST)) => Outcome::NotEmpty,
        Err(error) => {
            crate::skills::debug_log_at("WARN", &format!("Old claude-test plugin data folder {}: could not remove it ({error}); the next session tries again", folder.display()));
            Outcome::Failed
        }
    }
}

fn log(id: &str, outcome: Outcome) -> Outcome {
    if outcome != Outcome::Absent {
        crate::skills::debug_log_line(&format!("Old claude-test plugin data folder {}: {}", crate::plugin_hooks::data_dir(id).display(), outcome.words()));
    }
    outcome
}

pub(crate) fn run() -> Outcome {
    let outcome = log(OLD_ID, remove(OLD_ID, true));
    log(RENAMED_ID, remove(RENAMED_ID, false));
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wording_matches_the_reference() {
        assert_eq!(Outcome::NotEmpty.words(), "left in place, it is not empty");
        assert_eq!(Outcome::Absent.words(), "nothing to remove");
        assert!(Outcome::Relocated.words().contains("CLAUDE_CODE_PLUGIN_CACHE_DIR"));
    }
}
