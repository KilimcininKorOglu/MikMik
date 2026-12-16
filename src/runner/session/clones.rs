use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::super::start::Log;

pub(super) const REPOS: &str = "_repos";
const NO_SERVER: &str = "(none)";
const MAX_HOLD_NAME: usize = 200;
const HOLD_READ: usize = 4096;

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unusual(segment: &str) -> bool {
    static ADDRESS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^address-[0-9a-f]{16}$").expect("pattern"));
    segment.contains([':', '*', '?', '[', '\\']) || ADDRESS.is_match(segment)
}

fn address_parts(parts: &[&str]) -> Vec<String> {
    let Some(first) = parts.iter().position(|part| unusual(part)) else {
        return parts.iter().map(|part| part.to_string()).collect();
    };
    let last = parts.iter().rposition(|part| part.contains('@') || unusual(part)).unwrap_or(first);
    let hash = sha256_hex(&parts[first..=last].join("/"));
    let mut out: Vec<String> = parts[..first].iter().map(|part| part.to_string()).collect();
    out.push(format!("address-{}", &hash[..16]));
    out.extend(parts[last + 1..].iter().map(|part| part.to_string()));
    out
}

pub(super) fn repo_segments(repo: &str) -> Option<Vec<String>> {
    let parts: Vec<&str> = repo.split('/').filter(|part| !part.is_empty()).collect();
    (!parts.is_empty() && !parts.iter().any(|part| *part == "." || *part == "..")).then(|| address_parts(&parts))
}

pub(super) fn fold(text: &str) -> String {
    crate::unicode_norm::nfc(text).to_lowercase()
}

pub(super) fn in_runners_folder(segments: &[String]) -> bool {
    segments.first().is_some_and(|first| fold(first).trim_end_matches(['.', ' ']) == REPOS)
}

fn bare_host(host: &str) -> String {
    host.replace(['\t', '\n', '\r'], "").to_lowercase().trim_end_matches('.').to_string()
}

fn ssh_alias(host: &str) -> String {
    for (prefix, rest) in [("altssh.", "gitlab.com"), ("ssh.", "bitbucket.org"), ("altssh.", "bitbucket.org")] {
        if let Some(plain) = host.strip_prefix(prefix).filter(|plain| *plain == rest) {
            return plain.to_string();
        }
    }
    host.to_string()
}

fn server_name(host: &str) -> bool {
    static NAME: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:\[[0-9a-f:.]+\]|[a-z0-9_-][a-z0-9._-]*)$").expect("pattern"));
    NAME.is_match(host) || host == NO_SERVER
}

pub(super) fn server_of(url: &str) -> String {
    let host = if url.contains("://") {
        reqwest::Url::parse(url).ok().and_then(|parsed| parsed.host_str().filter(|host| !host.is_empty()).map(str::to_lowercase))
    } else {
        static SCP: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:[^@/:]+@)?(\[[^\]/@]+\]|[^:/@]+):.+$").expect("pattern"));
        SCP.captures(url).map(|found| found[1].to_string())
    };
    let Some(host) = host else { return NO_SERVER.to_string() };
    let host = bare_host(&host);
    let mut plain = host.as_str();
    while let Some(rest) = plain.strip_prefix("www.") {
        plain = rest;
    }
    if plain == "github.com" || host == "ssh.github.com" {
        return "github.com".to_string();
    }
    let host = ssh_alias(&host);
    if server_name(&host) {
        host
    } else {
        NO_SERVER.to_string()
    }
}

fn clones_dir(base: &Path, server: &str) -> PathBuf {
    let folder: String = server.chars().map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-') { c } else { '+' }).collect();
    base.join(REPOS).join("clones").join(folder)
}

fn relative(base: &Path, canonical: &Path) -> PathBuf {
    canonical.strip_prefix(base).map(Path::to_path_buf).unwrap_or_else(|_| canonical.to_path_buf())
}

pub(super) fn hold_file(base: &Path, canonical: &Path) -> PathBuf {
    let rel = relative(base, canonical);
    let rel = crate::unicode_norm::nfc(&rel.iter().map(|part| part.to_string_lossy()).collect::<Vec<_>>().join("/"));
    let encoded = crate::claudeai_plugins::uri_component(&rel);
    let name = if encoded.len() > MAX_HOLD_NAME { sha256_hex(&rel) } else { encoded };
    base.join(REPOS).join("servers").join(format!("{name}.server"))
}

fn not_found(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
}

fn read_hold(file: &Path) -> Result<Vec<String>, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let text = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(file) {
        Ok(handle) => {
            let mut bytes = Vec::new();
            handle.take(HOLD_READ as u64).read_to_end(&mut bytes).map_err(|error| super::super::start::errno_name(&error))?;
            String::from_utf8_lossy(&bytes).into_owned()
        }
        Err(error) if not_found(&error) => String::new(),
        Err(error) => return Err(super::super::start::errno_name(&error)),
    };
    let words: Vec<String> = text.to_lowercase().split_whitespace().map(str::to_string).collect();
    static PORT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r":\d+$").expect("pattern"));
    let servers: Vec<String> = words.iter().map(|word| ssh_alias(&PORT.replace(word, ""))).filter(|word| server_name(word)).collect();
    if !words.is_empty() && servers.is_empty() {
        return Err("it names no git server".into());
    }
    Ok(servers)
}

fn look(answer: std::io::Result<bool>) -> Option<bool> {
    match answer {
        Ok(found) => Some(found),
        Err(error) if not_found(&error) => Some(false),
        Err(_) => None,
    }
}

fn clone_at(path: &Path) -> std::io::Result<bool> {
    std::fs::symlink_metadata(path.join(".git")).map(|_| true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToHold {
    pub clone_there: bool,
    pub before: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Placement {
    pub path: PathBuf,
    pub holder: Option<String>,
    pub to_hold: Option<ToHold>,
}

fn locate(base: &Path, canonical: &Path, server: &str, log: &Log) -> Placement {
    let second = clones_dir(base, server).join(relative(base, canonical));
    let file = hold_file(base, canonical);
    let at = |path: PathBuf| Placement { path, holder: None, to_hold: None };
    let held = match read_hold(&file) {
        Ok(servers) => Some(servers),
        Err(error) => {
            log.line(&format!(
                "[runner:warn] could not read {} ({error}), so it isn't known which git server {} is held for, and {server} uses {} unless it has a clone in {}. Check that it is a plain file with the server's host name alone, and that the runner's user can read it.",
                file.display(),
                canonical.display(),
                canonical.display(),
                second.display()
            ));
            None
        }
    };
    if held.as_ref().is_some_and(|servers| servers.iter().any(|s| s == server)) {
        return at(canonical.to_path_buf());
    }
    let held_by_other = held.as_ref().is_some_and(|servers| !servers.is_empty());
    if held_by_other && look(std::fs::read_dir(canonical).map(|mut entries| entries.next().is_some())) != Some(false) {
        return Placement { path: second, holder: held.and_then(|servers| servers.into_iter().next()), to_hold: None };
    }
    let second_clone = look(clone_at(&second));
    if second_clone.unwrap_or(held_by_other) {
        return at(second);
    }
    if second_clone.is_none() {
        log.line(&format!(
            "[runner:warn] could not look for a clone in {}, so {} is used. Check that the disk answers and that the runner's user can look there.",
            second.display(),
            canonical.display()
        ));
    }
    let (Some(before), Some(_)) = (held, second_clone) else { return at(canonical.to_path_buf()) };
    let clone_there = look(clone_at(canonical)) == Some(true);
    Placement { path: canonical.to_path_buf(), holder: None, to_hold: Some(ToHold { clone_there, before }) }
}

fn plain_folders(base: &Path, target: &Path) -> bool {
    let Ok(rest) = target.strip_prefix(base) else { return false };
    let mut at = base.to_path_buf();
    for part in rest.iter() {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => return false,
            Ok(_) => {}
            Err(error) if not_found(&error) => {
                if let Err(error) = std::fs::create_dir(&at) {
                    if error.kind() != std::io::ErrorKind::AlreadyExists || !std::fs::symlink_metadata(&at).is_ok_and(|meta| meta.is_dir()) {
                        return false;
                    }
                }
            }
            Err(_) => return false,
        }
    }
    true
}

pub(super) fn place(base: &Path, canonical: &Path, repo: &str, server: &str, log: &Log) -> Result<Placement, String> {
    let placed = locate(base, canonical, server, log);
    if placed.path == canonical {
        return Ok(placed);
    }
    let usable = placed.path.parent().is_some_and(|parent| plain_folders(base, parent))
        && match std::fs::symlink_metadata(&placed.path) {
            Ok(meta) => meta.is_dir(),
            Err(error) => not_found(&error),
        };
    if !usable {
        return Err(format!(
            "Cannot prepare {repo}: its clone is kept in {}, apart from another git server's repository of that name, and the runner could not use that folder. Check that the runner's user can write there, and that neither it nor a folder above it, up to {}, is a symbolic link or a file.",
            placed.path.display(),
            base.join(REPOS).display()
        ));
    }
    let held = placed.holder.as_ref().map_or(String::new(), |holder| format!(": that path is held for {holder}, by {}", hold_file(base, canonical).display()));
    log.line(&format!(
        "[runner:warn] {repo} of {server}: its clone is in {}, not at {}. Rules, hooks, and scripts that name {} don't reach it{held}",
        placed.path.display(),
        canonical.display(),
        canonical.display()
    ));
    Ok(placed)
}

fn write_hold(file: &Path, server: &str) -> std::io::Result<()> {
    use std::io::Write;
    let temp = PathBuf::from(format!("{}.{}", file.display(), &uuid::Uuid::new_v4().to_string()[..8]));
    let written = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp).and_then(|mut handle| handle.write_all(format!("{server}\n").as_bytes())).and_then(|()| std::fs::rename(&temp, file));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

pub(super) struct Hold {
    file: PathBuf,
    server: String,
}

impl Hold {
    pub(super) fn release(self) {
        if read_hold(&self.file).is_ok_and(|servers| servers == [self.server.clone()]) {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

pub(super) fn claim(base: &Path, canonical: &Path, to_hold: &ToHold, repo: &str, server: &str, log: &Log) -> Option<Hold> {
    let file = hold_file(base, canonical);
    let written = match file.parent() {
        Some(parent) if plain_folders(base, parent) => write_hold(&file, server).map_err(|error| super::super::start::errno_name(&error)),
        _ => Err("the folder is a link or a file, or cannot be made".to_string()),
    };
    if let Err(error) = written {
        log.line(&format!(
            "[runner:warn] {repo}: could not write {} ({error}), so another git server's repository of that name would use this clone too. Check that the runner's user can write there.",
            file.display()
        ));
        return None;
    }
    if to_hold.clone_there {
        log.line(&format!(
            "[runner:session] {repo}: nothing said which git server the clone in {} is of, so it is used as {server}'s; {} says so",
            canonical.display(),
            file.display()
        ));
    }
    if !to_hold.before.is_empty() {
        log.line(&format!(
            "[runner:warn] {repo}: {} was held for {}, by {}, but nothing is there, so it is held for {server} now. If a clone should be there (a volume that is not mounted, for example), stop the runner, mount it, and write its server's name into that file again.",
            canonical.display(),
            to_hold.before.join(", "),
            file.display()
        ));
        return None;
    }
    Some(Hold { file, server: server.to_string() })
}

#[derive(Debug)]
pub(super) struct WorktreeFailure {
    pub message: String,
    pub not_moved: bool,
}

impl WorktreeFailure {
    fn plain(message: impl Into<String>) -> Self {
        WorktreeFailure { message: message.into(), not_moved: false }
    }

    fn not_moved(message: String) -> Self {
        WorktreeFailure { message, not_moved: true }
    }
}

static MOVING: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> = std::sync::LazyLock::new(Default::default);

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

async fn common_dir(dir: &Path, stop: &tokio_util::sync::CancellationToken) -> Result<PathBuf, String> {
    let out = super::git(Some(dir), &["rev-parse", "--git-common-dir"], stop).await?;
    std::fs::canonicalize(dir.join(out.trim())).map_err(|error| super::super::start::errno_name(&error))
}

async fn other_clone(canonical: &Path, folder: &Path, worktree: &Path, stop: &tokio_util::sync::CancellationToken) -> Result<Option<PathBuf>, String> {
    if let Err(error) = std::fs::canonicalize(folder) {
        if !(canonical.starts_with(folder) && canonical != folder) {
            return if not_found(&error) { Ok(None) } else { Err(super::super::start::errno_name(&error)) };
        }
    }
    let theirs = common_dir(worktree, stop).await?;
    let parent = std::fs::canonicalize(worktree.parent().unwrap_or(worktree)).map_err(|error| super::super::start::errno_name(&error))?;
    let own = parent.join(worktree.file_name().unwrap_or_default()).join(".git");
    let shared = common_dir(canonical, stop).await?;
    Ok((theirs != own && theirs != shared).then_some(theirs))
}

pub(super) async fn add_worktree(
    canonical: &Path,
    fetched: &str,
    second_clones: Option<&Path>,
    worktree: &Path,
    on_warning: &mut (dyn FnMut(String) + Send),
    log: &Log,
    stop: &tokio_util::sync::CancellationToken,
) -> Result<(), WorktreeFailure> {
    if worktree == canonical {
        return Err(WorktreeFailure::plain("addSessionWorktree: worktreePath must not equal canonicalRepoPath"));
    }
    let shown = worktree.display().to_string();
    if MOVING.lock().unwrap().contains(worktree) {
        return Err(WorktreeFailure::not_moved(format!(
            "The session did not start: an earlier start on this runner has not finished moving {shown} aside. Ask whoever runs this runner to check that disk and, once it answers, to restart the runner."
        )));
    }
    let own_git = worktree.join(".git").to_string_lossy().into_owned();
    let mut head = match super::git(Some(worktree), &["--git-dir", &own_git, "rev-parse", "HEAD"], stop).await {
        Ok(out) => Some(out.trim().to_string()),
        Err(error) if stop.is_cancelled() => return Err(WorktreeFailure::plain(error)),
        Err(_) => None,
    };
    if let Some(folder) = second_clones.filter(|_| head.as_deref() == Some(fetched)) {
        let other = match other_clone(canonical, folder, worktree, stop).await {
            Ok(other) => other,
            Err(error) => {
                if stop.is_cancelled() {
                    return Err(WorktreeFailure::plain("aborted"));
                }
                log.debug(&format!("[byoc:git] look at {shown} failed: {}", super::super::configure_git::quote_for_log(&error)));
                on_warning(format!(
                    "could not tell which clone {shown} belongs to, so it is used as it is. If its .git file names a clone other than {}, its git push and fetch can go to another git server: copy its changes, then stop the session and start it again.",
                    canonical.display()
                ));
                None
            }
        };
        if let Some(other) = other {
            let aside = PathBuf::from(format!("{shown}.left-{}", &uuid::Uuid::new_v4().to_string()[..8]));
            let named = super::super::configure_git::quote_for_log(&other.to_string_lossy());
            MOVING.lock().unwrap().insert(worktree.to_path_buf());
            let moved = std::fs::rename(worktree, &aside);
            MOVING.lock().unwrap().remove(worktree);
            if let Err(error) = moved {
                return Err(WorktreeFailure::not_moved(format!(
                    "The session did not start: the checkout that an earlier start left at {shown} belongs to another clone ({named}), which may be another git server's, and could not be renamed to {} ({}). With --remove-session-state its uncommitted changes are deleted now. Otherwise ask whoever runs this runner to copy them out of {}, close what holds that folder or move it away (once the disk answers), and restart the runner.",
                    aside.display(),
                    super::super::start::errno_name(&error),
                    worktree.parent().unwrap_or(worktree).display()
                )));
            }
            on_warning(format!(
                "the checkout that an earlier start left at {shown} belongs to another clone ({named}), which may be another git server's. It is now at {}, and the session starts in a new checkout without its uncommitted changes. Copy the files that you need (do not run git there), then delete it: until then a server-supplied idle limit does not release the session. With --remove-session-state it is deleted when this session stops.",
                aside.display()
            ));
            head = None;
            if std::fs::rename(aside.join(".git"), aside.join(".git.left")).is_err() {
                on_warning(format!("could not rename the .git in {}, so a git push from there can still go to another git server. Do not run git there.", aside.display()));
            }
        }
    }
    if head.as_deref() == Some(fetched) {
        let dir = super::git(Some(worktree), &["rev-parse", "--absolute-git-dir"], stop).await.map_err(WorktreeFailure::plain)?;
        let _ = std::fs::write(Path::new(dir.trim()).join("FETCH_HEAD"), format!("{fetched}\n"));
        log.debug(&format!("[byoc:git] Worktree {shown} already at {} \u{2014} keeping", short(&fetched)));
        return Ok(());
    }
    log.debug(&match &head {
        Some(head) => format!("[byoc:git] Worktree {shown} at wrong commit {}, clearing before re-add", short(head)),
        None => format!("[byoc:git] Clearing {shown} before worktree add"),
    });
    let cleared = match std::fs::symlink_metadata(worktree) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(worktree),
        Ok(_) => std::fs::remove_file(worktree),
        Err(error) if not_found(&error) => Ok(()),
        Err(error) => Err(error),
    };
    if let Err(error) = cleared {
        log.debug(&format!("[byoc:git] rm {shown} failed (continuing): {error}"));
    }
    super::git(Some(canonical), &["worktree", "add", "--detach", "--force", &worktree.to_string_lossy(), &fetched], stop).await.map_err(WorktreeFailure::plain)?;
    let dir = super::git(Some(worktree), &["rev-parse", "--absolute-git-dir"], stop).await.map_err(WorktreeFailure::plain)?;
    std::fs::write(Path::new(dir.trim()).join("FETCH_HEAD"), format!("{fetched}\n")).map_err(|error| WorktreeFailure::plain(format!("write FETCH_HEAD: {}", super::super::start::errno_name(&error))))?;
    log.debug(&format!("[byoc:git] Added worktree {shown} at {} (detached)", short(&fetched)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::util::test_kit::scratch;

    #[test]
    fn an_address_with_unusual_segments_is_spelled_by_its_hash() {
        assert_eq!(repo_segments("acme/web"), Some(vec!["acme".to_string(), "web".to_string()]));
        assert_eq!(repo_segments("acme/../web"), None);
        assert_eq!(repo_segments("//"), None);
        let hash = sha256_hex("scm:7999");
        assert_eq!(repo_segments("scm:7999/team/web"), Some(vec![format!("address-{}", &hash[..16]), "team".to_string(), "web".to_string()]));
        let hash = sha256_hex("a:b/git@x/c?d");
        assert_eq!(repo_segments("o/a:b/git@x/c?d/web"), Some(vec!["o".to_string(), format!("address-{}", &hash[..16]), "web".to_string()]));
        assert!(in_runners_folder(&["_REPOS. ".to_string(), "x".to_string()]));
        assert!(!in_runners_folder(&["_repos2".to_string()]));
    }

    #[test]
    fn the_server_of_an_address_is_its_host_with_github_and_ssh_aliases_folded() {
        assert_eq!(server_of("https://www.GitHub.com/acme/web.git"), "github.com");
        assert_eq!(server_of("git@ssh.github.com:acme/web.git"), "github.com");
        assert_eq!(server_of("ssh://git@altssh.gitlab.com:443/acme/web.git"), "gitlab.com");
        assert_eq!(server_of("git@ghe.corp.:acme/web"), "ghe.corp");
        assert_eq!(server_of("https://[::1]:8080/acme/web"), "[::1]");
        assert_eq!(server_of("/srv/git/web"), "(none)");
    }

    #[test]
    fn a_second_servers_repository_of_the_same_name_is_cloned_apart_and_nothing_moves() {
        let base = scratch("runner-clones");
        let log = Log::quiet();
        let canonical = base.join("acme").join("web");
        let first = place(&base, &canonical, "acme/web", "github.com", &log).unwrap();
        assert_eq!(first.path, canonical);
        let to_hold = first.to_hold.clone().expect("held once cloned");
        assert_eq!(to_hold, ToHold { clone_there: false, before: vec![] });
        std::fs::create_dir_all(canonical.join(".git")).unwrap();
        claim(&base, &canonical, &to_hold, "acme/web", "github.com", &log).expect("a hold to release");
        let file = hold_file(&base, &canonical);
        assert_eq!(file, base.join("_repos/servers/acme%2Fweb.server"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "github.com\n");
        assert_eq!(place(&base, &canonical, "acme/web", "github.com", &log).unwrap().path, canonical);
        let second = place(&base, &canonical, "acme/web", "ghe.corp", &log).unwrap();
        assert_eq!(second.path, base.join("_repos/clones/ghe.corp/acme/web"));
        assert_eq!(second.holder.as_deref(), Some("github.com"));
        assert!(base.join("_repos/clones/ghe.corp/acme").is_dir());
        assert!(log.lines().iter().any(|line| line.contains("[runner:warn] acme/web of ghe.corp: its clone is in") && line.ends_with(&format!(": that path is held for github.com, by {}", file.display()))));
        assert!(canonical.join(".git").is_dir(), "the first clone stays where it was");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn an_unheld_clone_is_claimed_and_a_hold_on_nothing_is_taken_over() {
        let base = scratch("runner-clones");
        let log = Log::quiet();
        let canonical = base.join("acme").join("web");
        std::fs::create_dir_all(canonical.join(".git")).unwrap();
        let placed = place(&base, &canonical, "acme/web", "github.com", &log).unwrap();
        let to_hold = placed.to_hold.unwrap();
        assert!(to_hold.clone_there);
        let hold = claim(&base, &canonical, &to_hold, "acme/web", "github.com", &log).unwrap();
        assert!(log.lines().iter().any(|line| line.contains("nothing said which git server the clone in")));
        hold.release();
        assert!(!hold_file(&base, &canonical).exists(), "a released hold is gone");
        std::fs::remove_dir_all(&canonical).unwrap();
        let file = hold_file(&base, &canonical);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "ghe.corp:443\n").unwrap();
        let placed = place(&base, &canonical, "acme/web", "github.com", &log).unwrap();
        assert_eq!(placed.path, canonical);
        let to_hold = placed.to_hold.unwrap();
        assert_eq!(to_hold.before, vec!["ghe.corp".to_string()]);
        assert!(claim(&base, &canonical, &to_hold, "acme/web", "github.com", &log).is_none());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "github.com\n");
        std::fs::write(&file, "!!\n").unwrap();
        let placed = place(&base, &canonical, "acme/web", "github.com", &log).unwrap();
        assert_eq!(placed, Placement { path: canonical.clone(), holder: None, to_hold: None });
        assert!(log.lines().iter().any(|line| line.contains("(it names no git server)")));
        std::fs::remove_dir_all(&base).unwrap();
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[tokio::test]
    async fn a_leftover_worktree_of_another_clone_is_moved_aside_and_one_at_the_commit_is_kept() {
        let base = std::fs::canonicalize(scratch("runner-clones")).unwrap();
        let log = Log::quiet();
        let stop = tokio_util::sync::CancellationToken::new();
        let canonical = base.join("acme").join("web");
        std::fs::create_dir_all(&canonical).unwrap();
        run_git(&canonical, &["init", "-q"]);
        run_git(&canonical, &["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", "one"]);
        let sha = run_git(&canonical, &["rev-parse", "HEAD"]);
        std::fs::write(canonical.join(".git/FETCH_HEAD"), "stale\n").unwrap();
        let session = base.join("_sessions").join("cse_1");
        std::fs::create_dir_all(&session).unwrap();
        let worktree = session.join("acme-web");
        let worktree_text = worktree.to_string_lossy().into_owned();
        let second = base.join(REPOS).join("clones");
        let mut warnings: Vec<String> = Vec::new();

        add_worktree(&canonical, &sha, Some(&second), &worktree, &mut |w| warnings.push(w), &log, &stop).await.unwrap();
        assert_eq!(run_git(&worktree, &["rev-parse", "HEAD"]), sha);
        assert!(log.lines().contains(&format!("[byoc:git] Added worktree {worktree_text} at {} (detached)", &sha[..12])), "{:#?}", log.lines());

        std::fs::write(worktree.join("note"), "kept").unwrap();
        add_worktree(&canonical, &sha, Some(&second), &worktree, &mut |w| warnings.push(w), &log, &stop).await.unwrap();
        assert_eq!(std::fs::read_to_string(worktree.join("note")).unwrap(), "kept");
        assert!(log.lines().contains(&format!("[byoc:git] Worktree {worktree_text} already at {} \u{2014} keeping", &sha[..12])));
        assert!(warnings.is_empty(), "{warnings:?}");

        let other = second.join("ghe.corp").join("acme").join("web");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        run_git(&base, &["clone", "-q", &canonical.to_string_lossy(), &other.to_string_lossy()]);
        run_git(&canonical, &["worktree", "remove", "--force", &worktree_text]);
        run_git(&other, &["worktree", "add", "-q", "--detach", &worktree_text, &sha]);
        std::fs::write(worktree.join("note"), "theirs").unwrap();
        add_worktree(&canonical, &sha, Some(&second), &worktree, &mut |w| warnings.push(w), &log, &stop).await.unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let aside = std::fs::read_dir(&session).unwrap().map(|entry| entry.unwrap().path()).find(|path| path.file_name().unwrap().to_string_lossy().starts_with("acme-web.left-")).expect("moved aside");
        assert_eq!(
            warnings[0],
            format!(
                "the checkout that an earlier start left at {worktree_text} belongs to another clone (\"{}\"), which may be another git server's. It is now at {}, and the session starts in a new checkout without its uncommitted changes. Copy the files that you need (do not run git there), then delete it: until then a server-supplied idle limit does not release the session. With --remove-session-state it is deleted when this session stops.",
                other.join(".git").display(),
                aside.display()
            )
        );
        assert_eq!(std::fs::read_to_string(aside.join("note")).unwrap(), "theirs");
        assert!(aside.join(".git.left").exists() && !aside.join(".git").exists());
        assert!(!worktree.join("note").exists());
        let common = run_git(&worktree, &["rev-parse", "--git-common-dir"]);
        assert_eq!(std::fs::canonicalize(worktree.join(common)).unwrap(), canonical.join(".git"));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
