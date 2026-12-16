use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;

pub type Entry = (String, Option<String>);

const READ_TIMEOUT: Duration = Duration::from_millis(5000);
const MAX_OUTPUT: usize = 1048576;
pub const FILTER_ARGS_LIMIT: usize = 6000;

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    ConfigUnreadable,
    ConditionalInclude,
    UnsafeKey { key: String, lfs_key: Option<String> },
}

pub fn refusal_text(refusal: &Refusal) -> String {
    match refusal {
        Refusal::ConfigUnreadable => "git's configuration for the repository could not be read in full".to_string(),
        Refusal::ConditionalInclude => "the repository's own git config has a conditional include (includeIf), so what a spawn there would load cannot be determined".to_string(),
        Refusal::UnsafeKey { key, lfs_key } => {
            let named = match lfs_key {
                None => key.clone(),
                Some(lfs) => format!("{key}, an entry git-lfs reads as {lfs}"),
            };
            format!(
                "the repository's own git config sets {named}, which names a program git-lfs would run for any LFS path, on checkout and on status alike (if that setting is yours, move it to your global git config; if you don't recognize it, remove it from the repository's config, since a tool or checkout you don't trust may have written it)"
            )
        }
    }
}

pub(crate) fn comparable(key: &str) -> String {
    static MARKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{M}+").unwrap());
    MARKS.replace_all(&crate::unicode_norm::nfkd(key), "").to_lowercase()
}

pub(crate) fn displayed(key: &str) -> String {
    let flat: String = key.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat: String = flat.chars().filter(|c| !c.is_control()).collect();
    let chars: Vec<char> = flat.chars().collect();
    let shown = if chars.len() > 100 {
        format!("{}\u{2026}{}", chars[..60].iter().collect::<String>(), chars[chars.len() - 40..].iter().collect::<String>())
    } else {
        flat
    };
    format!("\u{201C}{shown}\u{201D}")
}

fn keys_laid_out(entry: &Entry) -> Vec<String> {
    let text = match &entry.1 {
        None => entry.0.clone(),
        Some(value) => format!("{}={value}", entry.0),
    };
    text.split('\n').filter_map(|line| line.find('=').map(|at| line[..at].trim().to_string())).collect()
}

fn config_list(cwd: &Path, scope: &str) -> Option<Vec<Entry>> {
    let mut cmd = crate::config::git_read_command(cwd);
    cmd.args(["config", scope, "--includes", "-z", "--list"]);
    let output = run(cmd)?;
    if output.stdout.len() >= MAX_OUTPUT {
        return None;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim_end_matches('\n');
    let fatal = Regex::new(r"(?m)^fatal: ").unwrap().find(stderr).map(|found| &stderr[found.start()..]).unwrap_or(stderr);
    let code = output.code;
    let missing = Regex::new(r"^fatal: unable to read config file '[^\n]*config(?:\.worktree)?': No such file or directory$").unwrap();
    if code == Some(128) && missing.is_match(fatal) {
        return Some(Vec::new());
    }
    if scope == "--worktree" && code == Some(128)
        && fatal == "fatal: --worktree cannot be used with multiple working trees unless the config\nextension worktreeConfig is enabled. Please read \"CONFIGURATION FILE\"\nsection in \"git help worktree\" for details"
    {
        return Some(Vec::new());
    }
    if scope == "--worktree" && code == Some(129) && stderr.contains("unknown option `worktree'") {
        return Some(Vec::new());
    }
    if code != Some(0) {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let entries: Vec<Entry> = text
        .split('\0')
        .filter(|item| !item.is_empty())
        .map(|item| match item.find('\n') {
            None => (item.to_string(), None),
            Some(at) => (item[..at].to_string(), Some(item[at + 1..].to_string())),
        })
        .collect();
    if entries.iter().any(|(key, _)| key.contains('\u{FFFD}')) {
        return None;
    }
    Some(entries)
}

/// The whole config as one `git config --show-scope --list` gives it: the
/// repository's own entries (local and worktree scope) and every entry.
pub struct Listing {
    pub own: Vec<Entry>,
    pub all: Vec<Entry>,
}

/// 2.1.346 lists the config once, with scopes, when the start folder is in an
/// ordinary checkout (`.git` a folder of its own at the checkout's top, not a
/// linked worktree's), and the status vetting and the git user are read from
/// that listing. Anywhere else, or when git cannot list with scopes, there is
/// no listing and each is asked of git on its own. [337-flow] 2.1.337: the
/// listing @332203859, its gate @337038488, the status and user that read it
/// @337040261 and @337047721.
pub fn listing(cwd: &Path) -> Option<Listing> {
    if !(cfg!(target_os = "linux") || cfg!(target_os = "macos")) || !crate::flags::on("tengu_mighty_yeti") {
        return None;
    }
    let git_dir = own_git_folder(cwd)?;
    let ceiling = git_dir.parent()?.parent()?;
    let mut cmd = crate::config::git_read_command(cwd);
    cmd.env("GIT_CEILING_DIRECTORIES", ceiling).args(["config", "--includes", "-z", "--show-scope", "--list"]);
    let output = run(cmd)?;
    if output.code != Some(0) || output.stdout.len() >= MAX_OUTPUT {
        return None;
    }
    parse_listing(&String::from_utf8_lossy(&output.stdout))
}

/// `config -z --show-scope --list` output: scope and entry, NUL after each.
fn parse_listing(text: &str) -> Option<Listing> {
    if text.contains('\u{FFFD}') {
        return None;
    }
    let parts: Vec<&str> = text.split('\0').collect();
    if parts.len() % 2 == 0 {
        return None;
    }
    let (mut own, mut all) = (Vec::new(), Vec::new());
    for pair in parts.chunks_exact(2) {
        let (scope, item) = (pair[0], pair[1]);
        let entry: Entry = match item.find('\n') {
            None => (item.to_string(), None),
            Some(at) => (item[..at].to_string(), Some(item[at + 1..].to_string())),
        };
        let last = entry.0.rsplit('.').next().unwrap_or_default();
        if last.chars().any(|c| c.is_ascii_uppercase()) {
            return None;
        }
        match scope {
            "local" | "worktree" => own.push(entry.clone()),
            "unknown" if matches!(entry.0.as_str(), "credential.helper" | "init.defaultbranch") => {}
            "system" | "global" | "command" => {}
            _ => return None,
        }
        all.push(entry);
    }
    (!own.is_empty()).then_some(Listing { own, all })
}

/// The `.git` folder of the checkout `cwd` is in: `cwd` is its own real path
/// with no `.git` part, no folder between it and the checkout's top holds a
/// HEAD, and the top's `.git` is a folder holding objects, refs, a config file
/// and a well-formed HEAD, and no commondir.
fn own_git_folder(cwd: &Path) -> Option<std::path::PathBuf> {
    static HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:ref: refs/\S+|[0-9a-f]{40}|[0-9a-f]{64})\n$").unwrap());
    if cwd.components().any(|part| part.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git")) {
        return None;
    }
    let root = crate::config::git_root(cwd)?;
    if crate::platform::canonicalize(cwd).ok().as_deref() != Some(cwd) {
        return None;
    }
    for folder in cwd.ancestors().take_while(|folder| *folder != root) {
        if std::fs::metadata(folder.join(".git")).is_ok() || std::fs::metadata(folder.join("HEAD")).is_ok() {
            return None;
        }
    }
    let dot = root.join(".git");
    let kind = |path: &Path| std::fs::metadata(path).ok();
    if !kind(&dot).is_some_and(|meta| meta.is_dir()) {
        return None;
    }
    let searchable = |name: &str| searchable_folder(&dot.join(name));
    let worktree_config_ok = match std::fs::metadata(dot.join("config.worktree")) {
        Ok(meta) => meta.is_file(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    };
    let head = {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(dot.join("HEAD"))
            .ok()
            .filter(|file| file.metadata().is_ok_and(|meta| meta.is_file()))
            .and_then(|file| file.take(256).read_to_end(&mut bytes).ok())
            .is_some_and(|read| read <= 255 && HEAD.is_match(&String::from_utf8_lossy(&bytes)))
    };
    let own = searchable("objects")
        && searchable("refs")
        && kind(&dot.join("config")).is_some_and(|meta| meta.is_file())
        && worktree_config_ok
        && std::fs::symlink_metadata(dot.join("commondir")).is_err()
        && head;
    own.then_some(dot)
}

#[cfg(unix)]
fn searchable_folder(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::fs::metadata(path).is_ok_and(|meta| meta.is_dir())
        && std::ffi::CString::new(path.as_os_str().as_bytes()).is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0)
}

#[cfg(not(unix))]
fn searchable_folder(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// The repository's own config entries, checked for anything that would run a
/// program or read another file. `listed` holds them when a scoped listing
/// already read them; otherwise git is asked for the local and worktree scopes.
pub fn vet(cwd: &Path, listed: Option<Vec<Entry>>) -> Result<Vec<Entry>, Refusal> {
    static CONDITIONAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^includeif\..*\.path$").unwrap());
    static PROGRAM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)lfs.customtransfer..+?.path|^lfs\.(?:.*\.)?standalonetransferagent$|^lfs\.extension\.").unwrap()
    });
    let entries = match listed {
        Some(entries) => entries,
        None => {
            let (local, worktree) = std::thread::scope(|scope| {
                let local = scope.spawn(|| config_list(cwd, "--local"));
                let worktree = scope.spawn(|| config_list(cwd, "--worktree"));
                (local.join().ok().flatten(), worktree.join().ok().flatten())
            });
            let (Some(mut entries), Some(worktree)) = (local, worktree) else { return Err(Refusal::ConfigUnreadable) };
            entries.extend(worktree);
            entries
        }
    };
    for entry in &entries {
        if CONDITIONAL.is_match(&comparable(&entry.0)) {
            return Err(Refusal::ConditionalInclude);
        }
        let mut seen: Vec<String> = Vec::new();
        for key in std::iter::once(entry.0.clone()).chain(keys_laid_out(entry)) {
            if seen.contains(&key) {
                continue;
            }
            if PROGRAM.is_match(&key) || PROGRAM.is_match(&comparable(&key)) {
                return Err(Refusal::UnsafeKey {
                    key: displayed(&entry.0),
                    lfs_key: (key != entry.0).then(|| displayed(&key)),
                });
            }
            seen.push(key);
        }
    }
    Ok(entries)
}

pub fn has_include_path(entries: &[Entry]) -> bool {
    entries.iter().any(|(key, _)| key == "include.path")
}

pub fn filter_switches(entries: &[Entry]) -> Option<Vec<String>> {
    static FILTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)^filter\.(.*)\.(?:clean|smudge|process|required)$").unwrap());
    let mut names: Vec<String> = Vec::new();
    for (key, _) in entries {
        if let Some(found) = FILTER.captures(key) {
            let name = found[1].to_string();
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    if names.iter().any(|name| name.contains('=') || name.contains('\n')) {
        return None;
    }
    Some(
        names
            .iter()
            .flat_map(|name| {
                [("clean", ""), ("smudge", ""), ("process", ""), ("required", "false")]
                    .into_iter()
                    .flat_map(move |(variable, value)| ["-c".to_string(), format!("filter.{name}.{variable}={value}")])
            })
            .collect(),
    )
}

pub struct Run {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub fn run(mut cmd: std::process::Command) -> Option<Run> {
    for name in [
        "GIT_TRACE", "GIT_TRACE_SETUP", "GIT_TRACE_PACKET", "GIT_TRACE_PACKFILE", "GIT_TRACE_PACK_ACCESS", "GIT_TRACE_PERFORMANCE",
        "GIT_TRACE_SHALLOW", "GIT_TRACE_CURL", "GIT_TRACE_REFS", "GIT_TRACE_FSMONITOR", "GIT_TRACE_WORKING_TREE_ENCODING",
        "GIT_TRACE2", "GIT_TRACE2_EVENT", "GIT_TRACE2_PERF",
    ] {
        cmd.env(name, "0");
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let mut out = child.stdout.take()?;
    let mut err = child.stderr.take()?;
    let stdout = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = out.by_ref().take(MAX_OUTPUT as u64 + 1).read_to_end(&mut bytes);
        bytes
    });
    let stderr = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = err.by_ref().take(MAX_OUTPUT as u64 + 1).read_to_end(&mut bytes);
        bytes
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < READ_TIMEOUT => std::thread::sleep(Duration::from_millis(2)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    Some(Run { code: status.and_then(|status| status.code()), stdout, stderr })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str, value: &str) -> Entry {
        (key.to_string(), Some(value.to_string()))
    }

    #[test]
    fn filter_drivers_are_switched_off_once_each() {
        let entries = vec![entry("filter.lfs.clean", "git-lfs clean"), entry("filter.lfs.smudge", "x"), entry("core.bare", "false")];
        assert_eq!(
            filter_switches(&entries).unwrap(),
            ["-c", "filter.lfs.clean=", "-c", "filter.lfs.smudge=", "-c", "filter.lfs.process=", "-c", "filter.lfs.required=false"]
        );
    }

    #[test]
    fn a_scoped_listing_keeps_the_repository_s_own_entries_apart() {
        let text = "system\0core.autocrlf\ninput\0global\0user.name\nAda\0local\0core.bare\nfalse\0worktree\0filter.lfs.clean\ngit-lfs clean\0local\0user.name\nBea\0";
        let listing = parse_listing(text).expect("a listing");
        assert_eq!(listing.own, [entry("core.bare", "false"), entry("filter.lfs.clean", "git-lfs clean"), entry("user.name", "Bea")]);
        assert_eq!(listing.all.len(), 5);
        assert!(parse_listing("system\0core.autocrlf\ninput\0").is_none(), "no entry of the repository's own");
        assert!(parse_listing("local\0core.bare\nfalse\0blob\0x.y\n1\0").is_none(), "a scope git does not name");
        assert!(parse_listing("local\0core.ignoreCase\ntrue\0").is_none(), "an upper-case variable name");
        assert!(parse_listing("local\0core.bare\nfalse\0unknown\0init.defaultbranch\nmain\0").is_some());
    }

    #[test]
    fn a_filter_name_that_cannot_be_written_is_refused() {
        assert!(filter_switches(&[entry("filter.a=b.clean", "cat")]).is_none());
        assert!(filter_switches(&[entry("filter.a\nb.clean", "cat")]).is_none());
    }

    #[test]
    fn a_value_with_lines_lays_out_its_own_keys() {
        let keys = keys_laid_out(&entry("x.y", "1\nlfs.extension.evil=2"));
        assert_eq!(keys, ["x.y", "lfs.extension.evil"]);
    }

    #[test]
    fn refusal_names_the_entry_and_the_key_git_lfs_reads() {
        let text = refusal_text(&Refusal::UnsafeKey { key: "\u{201C}a\u{201D}".into(), lfs_key: Some("\u{201C}lfs.extension.b\u{201D}".into()) });
        assert!(text.starts_with("the repository's own git config sets \u{201C}a\u{201D}, an entry git-lfs reads as \u{201C}lfs.extension.b\u{201D}, which names a program"));
    }
}
