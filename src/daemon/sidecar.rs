use std::io::{Read, Write};
use crate::platform::OpenOptionsExt;
use std::path::{Path, PathBuf};

const CAUSE_FILE: &str = "exit-cause";
const DETAIL_FILE: &str = "exit-detail";
const DETAIL_MAX: usize = 20_000;
const READ_MAX: u64 = 65_536;

pub const SESSION_IN_USE: &str = "session_in_use";
pub const SIGN_IN_UNAVAILABLE: &str = "sign_in_unavailable";
pub const WORKSPACE_UNTRUSTED: &str = "workspace_untrusted";
pub const WORKSPACE_UNTRUSTED_STOP: &str = "This folder needs its own trust, so this session did not start.";

pub const SESSION_ID_TAKEN: &str =
    "session ID already belongs to another conversation \u{2014} open again to start with a new ID";
pub const PROFILE_UNAVAILABLE: &str = "Nothing was sent: this session's profile isn't here, changed organization, or is overruled by this folder's settings. Reopen it as you started it: same launcher, or same ANTHROPIC_PROFILE.";

pub fn workspace_untrusted_stop(folder: &str, resume: bool) -> String {
    if resume {
        format!("{WORKSPACE_UNTRUSTED_STOP} A Yes given earlier doesn't count here. If you trust {folder}, run `mikmik --resume` there, accept the trust prompt and pick this conversation.")
    } else {
        format!("{WORKSPACE_UNTRUSTED_STOP} A Yes given earlier doesn't count here. If you trust {folder}, run `mikmik` there once and accept the trust prompt, then reopen this session.")
    }
}

fn job_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .or_else(|| crate::runtime_env::var_os("CLAUDE_JOB_DIR").filter(|dir| !dir.is_empty()).map(PathBuf::from))
}

fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    file.write_all(text.as_bytes())
}

pub fn set_cause(cause: &str, dir: Option<&Path>) {
    if let Some(dir) = job_dir(dir) {
        let _ = replace(&dir.join(CAUSE_FILE), cause);
    }
}

pub fn set_detail(cause: &str, detail: &str, dir: Option<&Path>) {
    let detail = detail.trim();
    let Some(dir) = job_dir(dir) else { return };
    if detail.is_empty() || detail.encode_utf16().count() > DETAIL_MAX {
        return;
    }
    let _ = replace(&dir.join(DETAIL_FILE), &format!("{cause}\n{detail}"));
}

fn take(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > READ_MAX {
        if meta.is_dir() {
            let _ = std::fs::remove_dir_all(path);
        } else {
            let _ = std::fs::remove_file(path);
        }
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path).ok()?.read_to_string(&mut text).ok()?;
    let _ = std::fs::remove_file(path);
    Some(text)
}

pub fn discard(job_dir: &Path) {
    let _ = take(&job_dir.join(CAUSE_FILE));
    let _ = take(&job_dir.join(DETAIL_FILE));
}

pub fn take_cause(job_dir: &Path) -> Option<String> {
    take(&job_dir.join(CAUSE_FILE))
}

pub fn take_detail(job_dir: &Path, cause: &str) -> Option<String> {
    let text = take(&job_dir.join(DETAIL_FILE))?;
    let (named, detail) = text.split_once('\n')?;
    (named == cause).then(|| detail.to_string())
}

/// A background session asks for its folder's trust on its own screen, as a
/// terminal start does; it stops only where a Yes given earlier no longer
/// counts, the case its stop message explains.
pub fn refuse_untrusted_background(cwd: &Path) -> Option<i32> {
    if crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() != Ok("bg")
        || crate::config::project_trusted(cwd)
        || crate::runtime_env::var_os("CLAUDE_CODE_SANDBOXED").is_some()
        || !crate::config::trust_asked_again(cwd)
    {
        return None;
    }
    let home = crate::platform::home_dir();
    let at_home = home.as_deref().is_some_and(|home| same_folder(home, cwd));
    let message = workspace_untrusted_stop(&cwd.display().to_string(), at_home);
    eprintln!("\x1b[31m{message}\x1b[39m");
    set_cause(WORKSPACE_UNTRUSTED, None);
    set_detail(WORKSPACE_UNTRUSTED, &message, None);
    Some(1)
}

pub fn same_folder(a: &Path, b: &Path) -> bool {
    match (crate::platform::canonicalize(a), crate::platform::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sidecars_are_read_once_and_matched_to_their_cause() {
        let dir = std::env::temp_dir().join(format!("sidecar-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = TestDir(dir);
        set_cause(WORKSPACE_UNTRUSTED, Some(dir.path()));
        set_detail(WORKSPACE_UNTRUSTED, "  why  ", Some(dir.path()));
        assert_eq!(take_cause(dir.path()).as_deref(), Some(WORKSPACE_UNTRUSTED));
        assert_eq!(take_cause(dir.path()), None);
        assert_eq!(take_detail(dir.path(), SESSION_IN_USE), None);
        set_detail(WORKSPACE_UNTRUSTED, "why", Some(dir.path()));
        assert_eq!(take_detail(dir.path(), WORKSPACE_UNTRUSTED).as_deref(), Some("why"));
    }
}
