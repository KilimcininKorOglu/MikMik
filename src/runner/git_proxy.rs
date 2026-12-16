use std::path::{Path, PathBuf};

pub(super) fn safe_name(name: &str) -> bool {
    name != "." && name != ".." && !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Rewritten {
    pub(super) url: String,
    pub(super) owner: String,
    pub(super) repo: String,
}

pub(super) fn rewrite(url: &str, api_base: &str, session_id: &str, debug: &mut dyn FnMut(String)) -> Option<Rewritten> {
    static SHAPE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^https://[^/@]+/([^/]+)/([^/]+?)(?:\.git)?/?$").unwrap());
    let Some(found) = SHAPE.captures(url) else {
        if url.starts_with("https://") {
            debug(format!("[runner:git] git proxy: could not parse owner/repo from {url}; falling back to customer git auth for this source"));
        }
        return None;
    };
    let (owner, repo) = (found[1].to_string(), found[2].to_string());
    if !safe_name(&owner) || !safe_name(&repo) {
        debug(format!("[runner:git] git proxy: rejecting unsafe owner/repo in {url}; falling back to customer git auth for this source"));
        return None;
    }
    let proxied = format!("{}/v1/session_ingress/session/{session_id}/git_proxy/{owner}/{repo}.git", api_base.trim_end_matches('/'));
    debug(format!("[runner:git] rewrote {url} -> git_proxy/{owner}/{repo}.git (--use-anthropic-git-proxy)"));
    Some(Rewritten { url: proxied, owner, repo })
}

pub(super) fn helper_content() -> String {
    format!(
        "#!/bin/sh\ntest \"$1\" = get || exit 0\n{}\nprintf \"username=unused\\npassword=%s\\n\" \"$CLAUDE_CODE_SESSION_ACCESS_TOKEN\"\n",
        super::governed::token_from_file("CLAUDE_CODE_SESSION_ACCESS_TOKEN")
    )
}

pub(super) fn helper_path(base_dir: &str) -> PathBuf {
    Path::new(base_dir).join(".runner").join("git-proxy-cred")
}

pub(super) fn shell_quote(text: &str) -> String {
    text.replace('\'', "'\\''")
}

fn command_failed(args: &[&str], output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    format!("Command failed: git {}\n{stderr}", args.join(" "))
}

pub(super) fn run_git(args: &[&str]) -> Result<(), String> {
    let output = crate::platform::command("git").args(args).stdin(std::process::Stdio::null()).output().map_err(|error| format!("spawn git {}", super::start::errno_name(&error)))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command_failed(args, &output))
    }
}

pub(super) fn configure_credential(base_dir: &str, api_url: &str, log: &super::start::Log) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let base = api_url.trim_end_matches('/');
    let host = reqwest::Url::parse(base)
        .ok()
        .and_then(|url| url.host_str().map(|host| url.port().map_or_else(|| host.to_string(), |port| format!("{host}:{port}"))))
        .ok_or_else(|| format!("--use-anthropic-git-proxy: apiBaseUrl is not a valid URL: {base}"))?;
    let runner_dir = Path::new(base_dir).join(".runner");
    make_dirs(&runner_dir).map_err(|error| error.to_string())?;
    let helper = helper_path(base_dir);
    std::fs::write(&helper, helper_content()).map_err(|error| node_error(error, "open", &helper).to_string())?;
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).map_err(|error| node_error(error, "chmod", &helper).to_string())?;
    let helper_text = helper.to_string_lossy();
    let entries = [
        (format!("credential.https://{host}.helper"), format!("!'{}'", shell_quote(&helper_text))),
        (format!("credential.https://{host}.useHttpPath"), "false".to_string()),
        (format!("credential.https://{host}.username"), "unused".to_string()),
        (format!("http.https://{host}/.proactiveAuth"), "basic".to_string()),
    ];
    for (key, value) in &entries {
        run_git(&["config", "--global", "--replace-all", key.as_str(), value.as_str()])?;
    }
    log.line(&format!("[runner:git] --use-anthropic-git-proxy: credential helper registered for https://{host} ({helper_text})"));
    Ok(())
}

fn inside(parent: &Path, child: &Path, same: bool) -> bool {
    let (parent, child) = (normalize(parent), normalize(child));
    if parent == child {
        return same;
    }
    child.starts_with(&parent)
}

pub(super) fn normalize(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    let mut out = PathBuf::from("/");
    for part in joined.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(name) => out.push(name),
            _ => {}
        }
    }
    out
}

pub(super) fn node_error(error: std::io::Error, syscall: &str, path: &Path) -> std::io::Error {
    let code = super::start::errno_name(&error);
    let what = match code.as_str() {
        "ENOENT" => "no such file or directory".to_string(),
        "EACCES" => "permission denied".to_string(),
        "EPERM" => "operation not permitted".to_string(),
        "EEXIST" => "file already exists".to_string(),
        "ENOTDIR" => "not a directory".to_string(),
        "EISDIR" => "illegal operation on a directory".to_string(),
        "ENOSPC" => "no space left on device".to_string(),
        "EROFS" => "read-only file system".to_string(),
        _ => error.to_string().split(" (os error").next().unwrap_or_default().to_lowercase(),
    };
    std::io::Error::new(error.kind(), format!("{code}: {what}, {syscall} '{}'", path.display()))
}

pub(super) fn remove(path: &Path) -> std::io::Result<()> {
    let removed = match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    };
    removed.map_err(|error| node_error(error, "rm", path))
}

pub(super) fn make_dirs(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path).map_err(|error| node_error(error, "mkdir", path))
}

fn remove_unless_full(path: &Path) -> std::io::Result<&'static str> {
    match std::fs::remove_file(path) {
        Ok(()) => return Ok("removed"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok("absent"),
        Err(_) => {}
    }
    match std::fs::remove_dir(path) {
        Ok(()) => Ok("removed"),
        Err(error) => match crate::platform::errno(&error) {
            Some(66) | Some(39) | Some(17) => Ok("directory"),
            Some(2) => Ok("absent"),
            _ => Err(error),
        },
    }
}

fn tolerated(error: &std::io::Error) -> bool {
    matches!(crate::platform::errno(error), Some(16) | Some(22) | Some(13) | Some(1) | Some(30))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wiped {
    Wiped,
    Kept,
}

pub(super) struct Places<'a> {
    pub(super) global: &'a Path,
    pub(super) home_gitconfig: &'a Path,
    pub(super) xdg_git_dirs: &'a [PathBuf],
    pub(super) runner_dir: &'a Path,
}

pub(super) fn wipe(places: &Places<'_>) -> std::io::Result<Wiped> {
    let others: Vec<&Path> = std::iter::once(places.home_gitconfig).chain(places.xdg_git_dirs.iter().map(PathBuf::as_path)).chain(std::iter::once(places.runner_dir)).collect();
    let holds_another = others.iter().any(|other| inside(places.global, other, false));
    let mut full_folder = false;
    if !holds_another {
        match remove_unless_full(places.global) {
            Ok(outcome) => full_folder = outcome == "directory",
            Err(error) => {
                let is_dir = std::fs::symlink_metadata(places.global).is_ok_and(|m| m.is_dir());
                let real = |path: &Path| crate::platform::canonicalize(path).unwrap_or_else(|_| normalize(path));
                let global = real(places.global);
                if !is_dir || !tolerated(&error) || others.iter().any(|other| inside(&real(other), &global, true)) {
                    return Err(error);
                }
                full_folder = true;
            }
        }
    }
    remove(places.home_gitconfig)?;
    for dir in places.xdg_git_dirs {
        remove(dir)?;
    }
    remove(places.runner_dir)?;
    let still_there = || match std::fs::symlink_metadata(places.global) {
        Ok(_) => true,
        Err(error) => !matches!(crate::platform::errno(&error), Some(2) | Some(20)),
    };
    if holds_another || (full_folder && still_there()) {
        return Ok(Wiped::Kept);
    }
    if let Some(parent) = places.global.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(Wiped::Wiped)
}

#[derive(Debug, Clone)]
pub(super) struct Snapshot {
    pub(super) api_url: String,
    pub(super) global_config: PathBuf,
    pub(super) content: String,
    pub(super) helper: PathBuf,
}

pub(super) fn replace_file(path: &Path, content: &str, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    remove(path)?;
    if let Some(parent) = path.parent() {
        make_dirs(parent)?;
    }
    std::fs::write(path, content).map_err(|error| node_error(error, "open", path))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|error| node_error(error, "chmod", path))
}

const LOCAL_SETTINGS: &str = ".claude/settings.local.json";

pub(super) fn restore(snapshot: &Snapshot, signing: &[super::configure_git::Artifact], home: &Path, xdg_config: &Path, log: &super::start::Log) -> Result<(), String> {
    let home_gitconfig = home.join(".gitconfig");
    let xdg_git = xdg_config.join("git");
    let restored = (|| -> std::io::Result<()> {
        remove(&xdg_git)?;
        let ignore = xdg_git.join("ignore");
        if let Err(error) = replace_file(&ignore, &format!("**/{LOCAL_SETTINGS}\n"), 0o644) {
            log.line(&format!(
                "[runner:warn] could not write {}, so git may not ignore .claude/settings.local.json in this session and \"git add -A\" may commit it: {}",
                ignore.display(),
                error
            ));
        }
        if home_gitconfig != snapshot.global_config {
            remove(&home_gitconfig)?;
        }
        if let Some(folder) = snapshot.helper.parent() {
            match std::fs::symlink_metadata(folder) {
                Err(_) => make_dirs(folder)?,
                Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
                    remove(folder)?;
                    make_dirs(folder)?;
                }
                Ok(_) => {}
            }
        }
        replace_file(&snapshot.global_config, &snapshot.content, 0o644)?;
        for artifact in signing {
            replace_file(&artifact.path, &artifact.content, artifact.mode)?;
        }
        replace_file(&snapshot.helper, &helper_content(), 0o700)
    })();
    match restored {
        Ok(()) => {
            log.debug("[runner:session] restored ~/.gitconfig and git-proxy-cred to startup snapshot (git-proxy cross-session isolation)");
            Ok(())
        }
        Err(error) => Err(format!("git-proxy: could not sanitize runner HOME-level git state before prep \u{2014} {error}")),
    }
}

pub(super) fn repo_credential_steps(api_url: &str) -> (String, Vec<[String; 3]>) {
    let origin = reqwest::Url::parse(api_url).map(|url| url.origin().ascii_serialization()).unwrap_or_default();
    let steps = vec![
        ["--replace-all".to_string(), "credential.helper".to_string(), String::new()],
        ["--replace-all".to_string(), format!("credential.{origin}.helper"), String::new()],
        ["--add".to_string(), format!("credential.{origin}.helper"), super::governed::credential_helper("unused", "CLAUDE_CODE_SESSION_ACCESS_TOKEN")],
    ];
    (origin, steps)
}

#[cfg(test)]
mod tests;
