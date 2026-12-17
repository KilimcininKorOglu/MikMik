use std::path::{Path, PathBuf};

const LOCAL_FILE: &str = ".claude/settings.local.json";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub written: bool,
    pub effective: bool,
    pub reason: Option<&'static str>,
}

fn git(dir: &Path) -> std::process::Command {
    let mut command = super::git_read_command(dir);
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR"] {
        command.env_remove(name);
    }
    command
}

fn ignored(path: &str, dir: &Path) -> bool {
    git(dir).args(["check-ignore", "--", path]).output().is_ok_and(|out| out.status.success())
}

fn tracked(path: &str, dir: &Path) -> bool {
    git(dir).args(["ls-files", "--error-unmatch", "--", path]).output().is_ok_and(|out| out.status.success())
}

fn excludes_path(configured: &str, home: &Path, xdg: Option<&str>) -> PathBuf {
    let configured = configured.trim();
    if !configured.is_empty() {
        if configured == "~" || configured.starts_with("~/") {
            return home.join(configured.get(2..).unwrap_or(""));
        }
        if crate::platform::is_absolute(configured) {
            return PathBuf::from(configured);
        }
    }
    if let Some(xdg) = xdg.filter(|xdg| crate::platform::is_absolute(xdg)) {
        return Path::new(xdg).join("git").join("ignore");
    }
    home.join(".config").join("git").join("ignore")
}

fn excludes_file(dir: &Path) -> PathBuf {
    let output = crate::sandbox::helper_env::launch(crate::platform::command("git")
        .args(["--git-dir=/dev/null", "config", "--no-includes", "core.excludesfile"])
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1"))
        .output();
    let configured = match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => String::new(),
    };
    let home = crate::platform::home_dir().unwrap_or_default();
    excludes_path(&configured, &home, crate::runtime_env::var("XDG_CONFIG_HOME").ok().as_deref())
}

fn why(reason: &str, path: &str) -> String {
    if reason == "already_tracked" {
        format!("'{path}' is tracked in the index; gitignore rules do not apply to tracked files")
    } else {
        "core.excludesfile may point elsewhere".to_string()
    }
}

fn ensure_rule(path: &str, in_repo: bool, excludes: &Path, ignored: &dyn Fn() -> bool, tracked: &dyn Fn() -> bool) -> Outcome {
    let none = Outcome { written: false, effective: false, reason: None };
    let path = path.replace('\\', "/");
    let rule = format!("**/{path}");
    if in_repo && ignored() {
        return Outcome { written: false, effective: true, reason: None };
    }
    let attempt = || -> std::io::Result<Outcome> {
        if let Some(parent) = excludes.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::read_to_string(excludes) {
            Ok(content) => {
                if !in_repo && content.contains(&rule) {
                    return Ok(Outcome { written: false, effective: content.split('\n').any(|line| line.trim() == rule), reason: None });
                }
                if content.contains(&rule) {
                    let reason = if tracked() { "already_tracked" } else { "excludesfile_not_read" };
                    crate::skills::debug_log_at(
                        "WARN",
                        &format!("[gitignore] '{rule}' already present in {} but git check-ignore reports not-ignored \u{2014} {}", excludes.display(), why(reason, &path)),
                    );
                    return Ok(Outcome { written: false, effective: false, reason: Some(reason) });
                }
                use std::io::Write;
                std::fs::OpenOptions::new().append(true).open(excludes)?.write_all(format!("\n{rule}\n").as_bytes())?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => std::fs::write(excludes, format!("{rule}\n"))?,
            Err(error) => return Err(error),
        }
        if !in_repo {
            return Ok(Outcome { written: true, effective: true, reason: None });
        }
        if !ignored() {
            let reason = if tracked() { "already_tracked" } else { "excludesfile_not_read" };
            crate::skills::debug_log_at(
                "WARN",
                &format!("[gitignore] wrote '{rule}' to {} but git check-ignore still reports not-ignored \u{2014} {}", excludes.display(), why(reason, &path)),
            );
            return Ok(Outcome { written: true, effective: false, reason: Some(reason) });
        }
        Ok(Outcome { written: true, effective: true, reason: None })
    };
    attempt().unwrap_or_else(|error| {
        crate::skills::debug_log_at("ERROR", &format!("Failed to add gitignore entry to global gitignore: {error}"));
        none
    })
}

pub(crate) fn queue_local_settings_rule(cwd: &Path) -> Outcome {
    // Unit tests drive `ensure_rule` with their own file: the queued rule
    // edits the person's global excludes file.
    if cfg!(test) {
        return Outcome { written: false, effective: false, reason: None };
    }
    let in_repo = super::git_is_repo(cwd);
    let dir = if in_repo {
        git(cwd)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
            .unwrap_or_else(|| cwd.to_path_buf())
    } else {
        cwd.to_path_buf()
    };
    let excludes = excludes_file(&dir);
    ensure_rule(LOCAL_FILE, in_repo, &excludes, &|| ignored(LOCAL_FILE, &dir), &|| tracked(LOCAL_FILE, &dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_excludes_file_follows_git_then_xdg_then_home() {
        let home = Path::new("/h");
        assert_eq!(excludes_path("~/.gitignore_global\n", home, None), Path::new("/h/.gitignore_global"));
        assert_eq!(excludes_path("/etc/ignore", home, Some("/x")), Path::new("/etc/ignore"));
        assert_eq!(excludes_path("relative", home, Some("/x")), Path::new("/x/git/ignore"));
        assert_eq!(excludes_path("", home, Some("rel")), Path::new("/h/.config/git/ignore"));
    }

    #[test]
    fn the_rule_is_appended_once_and_reported() {
        let dir = std::env::temp_dir().join(format!("gitignore-rule-{}", uuid::Uuid::new_v4()));
        let excludes = dir.join("git").join("ignore");
        let made = ensure_rule(LOCAL_FILE, false, &excludes, &|| false, &|| false);
        assert_eq!(made, Outcome { written: true, effective: true, reason: None });
        assert_eq!(std::fs::read_to_string(&excludes).unwrap(), "**/.claude/settings.local.json\n");
        let again = ensure_rule(LOCAL_FILE, false, &excludes, &|| false, &|| false);
        assert_eq!(again, Outcome { written: false, effective: true, reason: None });
        std::fs::write(&excludes, "*.log").unwrap();
        let skip = ensure_rule(LOCAL_FILE, true, &excludes, &|| true, &|| false);
        assert_eq!(skip, Outcome { written: false, effective: true, reason: None });
        assert_eq!(std::fs::read_to_string(&excludes).unwrap(), "*.log");
        let tracked = ensure_rule(LOCAL_FILE, true, &excludes, &|| false, &|| true);
        assert_eq!(tracked, Outcome { written: true, effective: false, reason: Some("already_tracked") });
        assert_eq!(std::fs::read_to_string(&excludes).unwrap(), "*.log\n**/.claude/settings.local.json\n");
        let present = ensure_rule(LOCAL_FILE, true, &excludes, &|| false, &|| false);
        assert_eq!(present, Outcome { written: false, effective: false, reason: Some("excludesfile_not_read") });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
