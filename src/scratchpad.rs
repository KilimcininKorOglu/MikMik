use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};

struct Current {
    original_cwd: PathBuf,
    session_id: String,
}

static CURRENT: Mutex<Option<Current>> = Mutex::new(None);

pub fn enabled() -> bool {
    let flag = crate::config::growthbook_feature("tengu_scratch");
    let flag_on = match flag {
        Some(serde_json::Value::Bool(on)) => on,
        Some(serde_json::Value::Null) | None => false,
        Some(serde_json::Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    };
    flag_on || crate::tools::artifact::eligible()
}

static TEMP_ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
    let base = crate::runtime_env::var_os("CLAUDE_CODE_TMPDIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let root = base.join(format!("claude-{}", uid()));
    let _ = private_dirs(&root);
    crate::platform::canonicalize(&root).unwrap_or(root)
});

#[cfg(unix)]
fn uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn uid() -> u32 {
    0
}

#[cfg(unix)]
fn private_dirs(path: &Path) -> std::io::Result<()> {
    use crate::platform::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

#[cfg(not(unix))]
fn private_dirs(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

fn project_folder(cwd: &Path) -> String {
    const MAX: usize = 200;
    let text = cwd.to_string_lossy();
    let units: Vec<u16> = text.encode_utf16().collect();
    let sanitized: String = units
        .iter()
        .map(|&unit| if unit < 128 && (unit as u8).is_ascii_alphanumeric() { unit as u8 as char } else { '-' })
        .collect();
    if units.len() <= MAX {
        return sanitized;
    }
    let mut hash: i32 = 0;
    for &unit in &units {
        hash = hash.wrapping_shl(5).wrapping_sub(hash).wrapping_add(unit as i32);
    }
    format!("{}-{}", &sanitized[..MAX], base36((hash as i64).unsigned_abs()))
}

fn base36(mut value: u64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while value > 0 {
        out.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

pub fn dir_for(session_id: &str) -> Option<PathBuf> {
    if let Ok(override_dir) = crate::runtime_env::var("CLAUDE_CODE_SCRATCHPAD_DIR") {
        if !override_dir.trim().is_empty() {
            return Some(PathBuf::from(override_dir));
        }
    }
    let original_cwd = CURRENT.lock().ok()?.as_ref()?.original_cwd.clone();
    Some(TEMP_ROOT.join(project_folder(&original_cwd)).join(session_id).join("scratchpad"))
}

fn current_session() -> Option<String> {
    CURRENT.lock().ok()?.as_ref().map(|current| current.session_id.clone())
}

pub fn project_temp_dir() -> Option<PathBuf> {
    let original_cwd = CURRENT.lock().ok()?.as_ref()?.original_cwd.clone();
    Some(TEMP_ROOT.join(project_folder(&original_cwd)))
}

pub fn current() -> Option<PathBuf> {
    let dir = dir_for(&current_session()?)?;
    enabled().then_some(dir)
}

pub fn field_for(session_id: &str) -> Option<String> {
    let dir = dir_for(session_id)?;
    enabled().then(|| dir.to_string_lossy().into_owned())
}

pub fn start(original_cwd: &Path, session_id: &str) {
    if let Ok(mut current) = CURRENT.lock() {
        *current = Some(Current { original_cwd: original_cwd.to_path_buf(), session_id: session_id.to_string() });
    }
    ensure();
}

pub fn switch(session_id: &str) {
    if let Ok(mut guard) = CURRENT.lock() {
        let Some(current) = guard.as_mut() else {
            return;
        };
        current.session_id = session_id.to_string();
    }
    ensure();
}

fn ensure() {
    let Some(dir) = current() else {
        return;
    };
    // The shared root must be ours before anything is made under it.
    if let Err(error) = crate::temp_root::ensure() {
        crate::skills::debug_log_line(&format!("ensureScratchpadDir failed: {error}"));
        return;
    }
    if let Err(error) = private_dirs(&dir) {
        crate::skills::debug_log_line(&format!("ensureScratchpadDir failed: {error}"));
    }
}

pub fn announced() -> Option<PathBuf> {
    if crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg") {
        return None;
    }
    current()
}

pub fn prompt_line(dir: &Path) -> String {
    format!(
        "Scratchpad directory: {} \u{2014} always use it for temporary files (intermediate results, scripts, outputs that don't belong in the project) instead of `/tmp` or other system temp directories; it is session-specific, isolated from the project, and can generally be used without permission prompts. A reboot or routine cleanup can clear it, so anything the user will want to keep belongs somewhere durable instead. Only use `/tmp` if the user explicitly asks. Whenever you name a file in it to the user, write the file's complete absolute path in one piece, not a bare filename, a path that starts at the scratchpad folder, or the directory followed by filenames: a shortened path is read against the working directory and leads nowhere.",
        dir.display()
    )
}

const GUARDED_NAMES: [&str; 19] = [
    ".git", "hooks", ".husky", ".githooks", "node_modules", ".vscode", ".idea", "head", "config", "objects",
    "refs", ".claude", "skills", "commands", "agents", ".cargo", ".devcontainer", ".yarn", ".mvn",
];

const GUARDED_FILES: [&str; 37] = [
    ".gitconfig", ".gitmodules", ".bashrc", ".bash_profile", ".zshrc", ".zprofile", ".profile", ".zshenv",
    ".zlogin", ".zlogout", ".bash_login", ".bash_aliases", ".bash_logout", ".envrc", ".ripgreprc", ".mcp.json",
    ".claude.json", ".npmrc", ".yarnrc", ".yarnrc.yml", ".pnp.cjs", ".pnp.loader.mjs", ".pnpmfile.cjs",
    "bunfig.toml", ".bunfig.toml", ".bazelrc", ".bazelversion", ".bazeliskrc", ".pre-commit-config.yaml",
    "lefthook.yml", ".lefthook.yml", "lefthook.yaml", ".lefthook.yaml", "gradle-wrapper.properties",
    "maven-wrapper.properties", ".devcontainer.json", "pyrightconfig.json",
];

fn fold(text: &str) -> String {
    text.to_lowercase().replace('\u{131}', "i").replace('\u{17f}', "s")
}

fn part_name(part: &str) -> String {
    let folded = fold(part);
    let visible: String = folded
        .chars()
        .filter(|c| !matches!(*c as u32, 0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff))
        .collect();
    let without_stream = visible.split(':').next().unwrap_or_default();
    let trimmed = without_stream.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() { folded } else { trimmed.to_string() }
}

fn screened(rest: &str) -> bool {
    let parts: Vec<&str> = rest.split('/').collect();
    let last = parts.len().saturating_sub(1);
    parts.iter().enumerate().any(|(index, part)| {
        let name = part_name(part);
        GUARDED_NAMES.contains(&name.as_str()) || (index == last && GUARDED_FILES.contains(&name.as_str()))
    })
}

fn absolute(cwd: &Path, raw: &str) -> PathBuf {
    let expanded = match raw.strip_prefix("~/") {
        Some(rest) => crate::platform::home_dir().map(|home| home.join(rest)).unwrap_or_else(|| PathBuf::from(raw)),
        None if raw == "~" => crate::platform::home_dir().unwrap_or_else(|| PathBuf::from(raw)),
        None => PathBuf::from(raw),
    };
    let joined = if expanded.is_absolute() { expanded } else { cwd.join(expanded) };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn contains(cwd: &Path, raw: &str) -> bool {
    let Some(dir) = current() else {
        return false;
    };
    let path = fold(&absolute(cwd, raw).to_string_lossy());
    let dir = fold(&dir.to_string_lossy());
    if path == dir {
        return true;
    }
    let prefix = format!("{dir}/");
    path.strip_prefix(&prefix).is_some_and(|rest| !screened(rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_project_paths_are_cut_and_hashed() {
        let short = Path::new("/Users/me/my project");
        assert_eq!(project_folder(short), "-Users-me-my-project");
        let long = PathBuf::from(format!("/{}", "a".repeat(250)));
        let folder = project_folder(&long);
        assert!(folder.starts_with(&format!("-{}", "a".repeat(199))));
        assert!(folder.len() > 201);
        assert_eq!(&folder[200..201], "-");
    }

    #[test]
    fn screened_parts_are_not_free() {
        assert!(screened(".git/config"));
        assert!(screened("notes/.bashrc"));
        assert!(screened("x/.CLAUDE/settings.json"));
        assert!(!screened("notes/plan.md"));
        assert!(!screened(".bashrc/notes.md"));
    }

    #[test]
    fn the_prompt_says_the_folder_can_be_cleared() {
        let line = prompt_line(Path::new("/tmp/claude-1/s"));
        assert!(line.starts_with("Scratchpad directory: /tmp/claude-1/s \u{2014} always use it"));
        assert!(line.contains("without permission prompts. A reboot or routine cleanup can clear it, so anything the user will want to keep belongs somewhere durable instead. Only use `/tmp`"));
    }
}
