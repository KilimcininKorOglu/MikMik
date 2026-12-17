use super::super::governed::trust::GitEnv;
use super::super::start::Log;
use super::{safe_ref, Auth, Source};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const PUSH_WINDOW_MS: u64 = 15 * 60_000;
const GIT_MS: u64 = 30_000;
const START_CHECKOUT_MS: u64 = 600_000;
const RESUME_FETCH_MS: u64 = 1_800_000;
const LOOK_FIRST_MS: u64 = 1000;
const LOOK_MS: u64 = 5000;
const STDOUT_MAX: usize = 4 * 1024 * 1024;

pub(super) const QUIET_CONFIG: [&str; 10] = ["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=", "-c", "core.askPass=", "-c", "gc.auto=0", "-c", "maintenance.auto=false"];

const PROTOCOLS: &str = "https:http:ssh";

fn push_key(repo: &str, branch: &str) -> String {
    format!("{} {branch}", repo.to_lowercase())
}

pub(super) fn own_pushes(raw: &Value) -> HashMap<String, String> {
    static SHA: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:[0-9a-f]{40}|[0-9a-f]{64})$").expect("pattern"));
    let mut map: HashMap<String, String> = HashMap::new();
    for entry in raw.get("own_pushes").and_then(Value::as_array).into_iter().flatten() {
        let (Some(repo), Some(branch)) = (entry.get("repository").and_then(Value::as_str), entry.get("branch").and_then(Value::as_str)) else { continue };
        let key = push_key(repo, branch);
        let commit = entry.get("commit").and_then(Value::as_str).filter(|c| SHA.is_match(c) && map.get(&key).is_none_or(|held| held.as_str() == *c));
        map.insert(key, commit.unwrap_or_default().to_string());
    }
    map.retain(|_, commit| !commit.is_empty());
    map
}

async fn quiet(path: &Path, args: &[&str], ms: u64) -> Option<String> {
    let mut command = crate::platform::command_async("git");
    command
        .args(QUIET_CONFIG)
        .args(["-c", "alias.remote-none=", "-c", "fetch.bundleURI=", "-c", "core.commitGraph=false", "-C"])
        .arg(path)
        .args(args)
        .env_remove("SELF_HOSTED_RUNNER_POOL_SECRET")
        .env_remove("SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET")
        .env_remove("CLAUDE_CODE_SESSION_ACCESS_TOKEN")
        .envs([("GIT_NO_LAZY_FETCH", "1"), ("GIT_ALLOW_PROTOCOL", "none"), ("GIT_SSH_COMMAND", "false"), ("GIT_NO_REPLACE_OBJECTS", "1"), ("GIT_TERMINAL_PROMPT", "0")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let read = async {
        let mut out = Vec::new();
        let mut chunk = [0u8; 65536];
        loop {
            let n = stdout.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
            if out.len() > STDOUT_MAX {
                return None;
            }
        }
        child.wait().await.ok()?.success().then(|| String::from_utf8(out).ok()).flatten()
    };
    tokio::time::timeout(Duration::from_millis(ms.max(1)), read).await.ok().flatten()
}

async fn quiet_trimmed(path: &Path, args: &[&str], ms: u64) -> Option<String> {
    quiet(path, args, ms).await.map(|out| out.trim().to_string())
}

async fn rev(path: &Path, name: &str, ms: u64) -> Option<String> {
    quiet_trimmed(path, &["rev-parse", "--verify", name], ms).await
}

async fn drop_ref(path: &Path, name: &str) -> bool {
    quiet(path, &["update-ref", "--no-deref", "-d", name], GIT_MS).await.is_some()
}

async fn is_ancestor(path: &Path, ancestor: &str, of: &str) -> bool {
    quiet(path, &["merge-base", "--is-ancestor", ancestor, of], GIT_MS).await.is_some()
}

fn folded(name: &str) -> String {
    let lower = name.to_lowercase().replace('\u{131}', "i").replace('\u{17f}', "s");
    let trimmed = lower.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() { lower.clone() } else { trimmed.to_string() }
}

fn acted_on(segment: &str) -> bool {
    const NAMES: [&str; 10] = [".claude", ".claude-plugin", ".mcpb-cache", ".mcp.json", ".claude.json", ".lsp.json", ".worktreeinclude", ".gitattributes", ".gitmodules", ".lfsconfig"];
    static SHORT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[^.~]{1,6}~\d+(\.[^.]{0,3})?$").expect("pattern"));
    let name = folded(segment);
    NAMES.contains(&name.as_str()) || SHORT.is_match(&name)
}

async fn compare(checkout: &Path, pushed: &str, last: &str) -> Option<&'static str> {
    if !is_ancestor(checkout, last, pushed).await {
        return Some(", which no longer holds the commit that this session last pushed to it");
    }
    let packs: Option<Vec<String>> = std::fs::read_dir(checkout.join(".git").join("objects").join("pack"))
        .ok()
        .map(|dir| dir.filter_map(Result::ok).map(|entry| entry.file_name().to_string_lossy().into_owned()).collect());
    if packs.as_ref().is_some_and(|names| names.iter().any(|name| name.ends_with(".promisor"))) {
        return Some(", whose files this partial clone may lack");
    }
    const UNKNOWN: &str = ", which could not be compared with its source: git failed, or too many files differ";
    let changed = quiet(checkout, &["diff-tree", "-r", "-z", "--raw", "--no-abbrev", "--no-renames", "--ignore-submodules=none", "HEAD", last], GIT_MS).await;
    let (Some(_), Some(changed)) = (packs, changed) else { return Some(UNKNOWN) };
    let mut fields = changed.split_terminator('\0');
    while let Some(record) = fields.next() {
        let Some(name) = fields.next() else { return Some(UNKNOWN) };
        if name.split(['/', '\\']).any(acted_on) {
            return Some(", which differs from its source in a file that Claude Code or git acts on by itself (in .claude, .mcp.json or the like)");
        }
        let mut parts = record.split_whitespace();
        let (Some(mode), Some(blob), Some(status)) = (parts.nth(1), parts.nth(1), parts.next()) else { return Some(UNKNOWN) };
        if !matches!(status, "A" | "D") {
            continue;
        }
        let mut path = checkout.to_path_buf();
        let mut components = name.split('/').peekable();
        while let Some(component) = components.next() {
            if matches!(component, "" | "." | ".." | ".git") {
                return Some(UNKNOWN);
            }
            path.push(component);
            let meta = match tokio::fs::symlink_metadata(&path).await {
                Ok(meta) => meta,
                Err(e) if missing(&e) => break,
                Err(_) => return Some(UNKNOWN),
            };
            if components.peek().is_some() {
                if !meta.is_dir() {
                    return Some(UNKNOWN);
                }
                continue;
            }
            if status == "D" {
                return Some(", where a file is on this disk, and the branch dropped it");
            }
            if mode == "120000" && meta.is_symlink() {
                let target = tokio::fs::read_link(&path).await.ok();
                let content = quiet(checkout, &["cat-file", "blob", blob], GIT_MS).await;
                if content.is_some() && target.as_deref().and_then(Path::to_str) == content.as_deref() {
                    break;
                }
                return Some(UNKNOWN);
            }
            if !meta.is_file() || !matches!(mode, "100644" | "100755") {
                return Some(UNKNOWN);
            }
            let Some(attrs) = quiet(checkout, &["check-attr", "-z", "ident", "filter", "--", name], GIT_MS).await else { return Some(UNKNOWN) };
            let mut values = attrs.split_terminator('\0').skip(2).step_by(3);
            for _ in 0..2 {
                if !matches!(values.next(), Some("unspecified" | "unset")) {
                    return Some(", where a file goes through ident or a filter such as Git LFS, so it cannot be compared");
                }
            }
            if quiet_trimmed(checkout, &["hash-object", "--no-filters", "--", name], GIT_MS).await.as_deref() != Some(blob) {
                return Some(", where a file on this disk has other text than the branch");
            }
        }
    }
    None
}

fn missing(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ENOTDIR)
}

fn present(path: &Path, test: impl Fn(&std::fs::Metadata) -> bool) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => test(&meta),
        Err(error) => !missing(&error),
    }
}

fn looks_bare(start: &Path) -> bool {
    let start = std::fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    let across = crate::runtime_env::var_os("GIT_DISCOVERY_ACROSS_FILESYSTEM").is_some_and(|v| !v.is_empty());
    let device = match std::fs::metadata(&start) {
        Ok(meta) => meta.dev(),
        Err(error) => return !missing(&error),
    };
    let mut at = start.as_path();
    loop {
        if present(&at.join("HEAD"), |meta| !meta.is_dir() && !(meta.is_file() && meta.len() == 0)) && (present(&at.join("refs"), |_| true) || present(&at.join("commondir"), |_| true)) {
            return true;
        }
        let Some(parent) = at.parent() else { return false };
        if !across {
            match std::fs::metadata(parent) {
                Ok(meta) if meta.dev() != device => return false,
                Err(error) if missing(&error) => return false,
                _ => {}
            }
        }
        at = parent;
    }
}

struct Look {
    task: Option<tokio::task::JoinHandle<bool>>,
    found: Option<bool>,
}

impl Look {
    fn start(path: &Path) -> Look {
        let path = path.to_path_buf();
        Look { task: Some(tokio::task::spawn_blocking(move || looks_bare(&path))), found: None }
    }

    async fn within(&mut self, ms: u64) -> bool {
        if let Some(found) = self.found {
            return found;
        }
        let Some(task) = self.task.as_mut() else { return true };
        match tokio::time::timeout(Duration::from_millis(ms.max(1)), task).await {
            Ok(done) => {
                let found = done.unwrap_or(true);
                self.found = Some(found);
                self.task = None;
                found
            }
            Err(_) => true,
        }
    }
}

fn git_dir_set() -> bool {
    crate::runtime_env::var_os("GIT_DIR").is_some_and(|v| !v.is_empty())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Bare {
    Plain,
    Guarded,
    Unreadable,
}

async fn bare_check(path: &Path, budget_ms: u64) -> Bare {
    if git_dir_set() {
        return Bare::Plain;
    }
    let deadline = Instant::now() + Duration::from_millis(budget_ms);
    let left = || (deadline.saturating_duration_since(Instant::now()).as_millis() as u64).max(1);
    let mut look = Look::start(path);
    if !look.within(LOOK_FIRST_MS.min(left())).await {
        return Bare::Plain;
    }
    if quiet(path, &["rev-parse", "--resolve-git-dir", ".git"], left()).await.is_some() {
        return Bare::Guarded;
    }
    if look.within(LOOK_MS.min(left())).await {
        Bare::Unreadable
    } else {
        Bare::Guarded
    }
}

fn ceiling(command: &mut tokio::process::Command, path: &Path) {
    let above = format!("{}/..", path.display());
    if above.contains(':') {
        return;
    }
    let held = crate::runtime_env::var("GIT_CEILING_DIRECTORIES").ok().filter(|v| !v.is_empty());
    command.env("GIT_CEILING_DIRECTORIES", held.map_or(above.clone(), |held| format!("{above}:{held}")));
}

fn apply_env(command: &mut tokio::process::Command, env: Option<&GitEnv>) {
    let Some(env) = env else { return };
    for (key, value) in &env.entries {
        command.arg("-c").arg(format!("{key}={value}"));
    }
    for name in &env.unset {
        command.env_remove(name);
    }
}

pub(in crate::runner) enum End {
    Exited(Option<i32>, String),
    TimedOut,
    SpawnFailed(String),
    Aborted,
}

fn exit_text(code: Option<i32>) -> String {
    code.map_or_else(|| "null".into(), |c| c.to_string())
}

async fn spawn_git(mut command: tokio::process::Command, ms: u64, stop: Option<&CancellationToken>) -> End {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return End::SpawnFailed(error.to_string()),
    };
    let never = CancellationToken::new();
    let stop = stop.unwrap_or(&never);
    tokio::select! {
        out = tokio::time::timeout(Duration::from_millis(ms.max(1)), child.wait_with_output()) => match out {
            Ok(Ok(out)) => End::Exited(out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned()),
            Ok(Err(error)) => End::SpawnFailed(error.to_string()),
            Err(_) => End::TimedOut,
        },
        _ = stop.cancelled() => End::Aborted,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Made {
    Ok,
    Failed,
    Unsettled,
}

#[allow(clippy::too_many_arguments)]
async fn try_branch(path: &Path, branch: &str, proxied: bool, pinned: bool, env: Option<&GitEnv>, before: &[&str], args: &[&str], label: &str, ms: u64, log: &Log, stop: &CancellationToken) -> Made {
    let mut command = super::outcome_command(proxied);
    command.args(QUIET_CONFIG).args(before);
    apply_env(&mut command, env);
    command.arg("-C").arg(path).args(args);
    command.env_remove("SELF_HOSTED_RUNNER_POOL_SECRET").env_remove("SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET").env("GIT_ALLOW_PROTOCOL", PROTOCOLS);
    if pinned {
        command.env("GIT_NO_REPLACE_OBJECTS", "1");
    }
    let shown = path.display();
    match spawn_git(command, ms, Some(stop)).await {
        End::Exited(Some(0), _) => {
            log.debug(&format!("[runner:session] created outcome branch '{branch}' in {shown} ({label})"));
            Made::Ok
        }
        End::Exited(code, stderr) => {
            log.debug(&format!("[runner:session] {label} in {shown} exited {}: {}", exit_text(code), stderr.trim()));
            Made::Failed
        }
        End::TimedOut => {
            log.debug(&format!("[runner:session] {label} in {shown} timed out after {ms}ms \u{2014} continuing on current HEAD"));
            Made::Unsettled
        }
        End::SpawnFailed(error) => {
            log.debug(&format!("[runner:session] {label} spawn failed: {error} \u{2014} continuing on current HEAD"));
            Made::Unsettled
        }
        End::Aborted => Made::Unsettled,
    }
}

async fn create_branch(path: &Path, branch: &str, proxied: bool, start: Option<&str>, env: Option<&GitEnv>, log: &Log, stop: &CancellationToken) -> Made {
    let mut start = start;
    loop {
        if stop.is_cancelled() {
            return Made::Unsettled;
        }
        if start.is_none() {
            let made = try_branch(path, branch, proxied, false, env, &["-c", "alias.switch="], &["switch", "-q", "-C", branch], &format!("switch -C '{branch}'"), GIT_MS, log, stop).await;
            if made != Made::Failed || stop.is_cancelled() {
                return made;
            }
            log.debug(&format!("[runner:session] retrying outcome branch '{branch}' as checkout -B"));
        }
        let mut args = vec!["checkout", "--no-overwrite-ignore", "-B", branch];
        args.extend(start);
        let ms = if start.is_some() { START_CHECKOUT_MS } else { GIT_MS };
        let made = try_branch(path, branch, proxied, start.is_some(), env, &[], &args, &format!("checkout -B '{branch}'"), ms, log, stop).await;
        if made == Made::Failed && start.is_some() && !stop.is_cancelled() {
            let held = rev(path, &format!("refs/heads/{branch}^{{commit}}"), GIT_MS).await;
            let at_head = match &held {
                None => true,
                Some(held) => is_ancestor(path, held, "HEAD").await,
            };
            if at_head {
                start = None;
                continue;
            }
        }
        if made == Made::Failed {
            log.debug(&format!("[runner:session] outcome branch '{branch}' not created in {} \u{2014} continuing on current HEAD", path.display()));
        }
        return made;
    }
}

fn source_args(url: &str, token_helper: bool) -> Vec<String> {
    let mut args: Vec<String> = QUIET_CONFIG.iter().map(|a| a.to_string()).collect();
    let origin = reqwest::Url::parse(url).ok().filter(|u| matches!(u.scheme(), "https" | "http")).map(|u| u.origin().ascii_serialization());
    let Some(origin) = origin else { return args };
    for entry in ["http.sslVerify=true".to_string(), format!("http.{origin}.sslVerify=true"), format!("http.{url}.sslVerify=true")] {
        args.extend(["-c".into(), entry]);
    }
    let proxy = super::https_proxy();
    if !proxy.is_empty() {
        for entry in [format!("http.proxy={proxy}"), format!("http.{origin}.proxy={proxy}"), format!("http.{url}.proxy={proxy}")] {
            args.extend(["-c".into(), entry]);
        }
    }
    if token_helper {
        let helper = super::super::governed::credential_helper("unused", super::FETCH_TOKEN_VARIABLE);
        for entry in ["credential.helper=".to_string(), format!("credential.{origin}.helper="), format!("credential.{origin}.helper={helper}")] {
            args.extend(["-c".into(), entry]);
        }
    }
    args
}

fn source_env(command: &mut tokio::process::Command, url: &str, token: Option<&str>) {
    let ssh = crate::runtime_env::var("GIT_SSH_COMMAND").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "ssh".into());
    let protocols = if url.starts_with("file://") { format!("file:{PROTOCOLS}") } else { PROTOCOLS.to_string() };
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("SELF_HOSTED_RUNNER_POOL_SECRET")
        .env_remove("SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET")
        .env("GIT_ALLOW_PROTOCOL", protocols)
        .env("GIT_SSH_COMMAND", format!("{ssh} -o BatchMode=yes -o ConnectTimeout=30"))
        .env_remove("SELF_HOSTED_RUNNER_HOST_CONFIG_DIR");
    if let Some(token) = token {
        command.env("GIT_CONFIG_GLOBAL", "/dev/null").env(super::FETCH_TOKEN_VARIABLE, token);
    }
}

fn scrub(text: &str, token: Option<&str>) -> String {
    static TOKENS: std::sync::LazyLock<Vec<regex::Regex>> = std::sync::LazyLock::new(|| {
        [
            r"sk-ant-ccsr-[A-Za-z0-9_.-]+",
            r"sk-ant-[A-Za-z0-9_.-]+",
            r"github_pat_[A-Za-z0-9_]+",
            r"gh[psour]_[A-Za-z0-9]+",
            r"gl(?:pat|dt|rt|ft|soat|oas|agent|ptt|cbt|imt|ffct)-[A-Za-z0-9_=-]+(?:\.[0-9a-z]{9})?",
        ]
        .iter()
        .map(|p| regex::Regex::new(p).expect("pattern"))
        .collect()
    });
    let mut text = match token.filter(|t| !t.is_empty()) {
        Some(token) => text.replace(token, "<token>"),
        None => text.to_string(),
    };
    for pattern in TOKENS.iter() {
        text = pattern.replace_all(&text, "<token>").into_owned();
    }
    text
}

fn source_auth<'a>(source: &'a Source, token: &'a str) -> Option<Auth<'a>> {
    (source.mount.is_some() || source.git_proxy).then(|| Auth { token, git_url: &source.url, env: source.mount.as_ref().and_then(|mount| mount.git_env.as_ref()) })
}

struct FetchFailure {
    message: String,
    timed_out: bool,
}

async fn fetch_once(path: &Path, args: &[String], auth: Option<&Auth<'_>>, deadline: Instant, stop: &CancellationToken) -> Result<(), FetchFailure> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
    match tokio::time::timeout(left, super::git_with(Some(path), &args, auth, stop)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(message)) => Err(FetchFailure { message, timed_out: false }),
        Err(_) => Err(FetchFailure { message: format!("git fetch timed out after {}ms", RESUME_FETCH_MS), timed_out: true }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_pushed(canonical: &Path, branch: &str, source: &Source, token: &str, depth: Option<u32>, dest: &str, log: &Log, stop: &CancellationToken) -> bool {
    if stop.is_cancelled() {
        return false;
    }
    if !safe_ref(branch) {
        log.debug(&format!("[runner:session] push-on-release resume: branch '{branch}' rejected by isSafeRefName (refspec metachar guard); skipping fetch"));
        return false;
    }
    let auth = source_auth(source, token);
    let deadline = Instant::now() + Duration::from_millis(RESUME_FETCH_MS);
    let prefix = if auth.is_some() { QUIET_CONFIG.iter().map(|a| a.to_string()).collect() } else { source_args(&source.url, false) };
    let reference = source.reference.clone().unwrap_or_else(|| "HEAD".into());
    let fetch_args = |spec: &str, depth: Option<u32>| -> Vec<String> {
        let mut args = prefix.clone();
        args.extend(["fetch", "--progress", "--no-tags", "--no-write-fetch-head"].map(String::from));
        if let Some(depth) = depth {
            args.extend(["--depth".into(), depth.to_string()]);
        }
        args.extend([source.url.clone(), spec.to_string()]);
        if depth.is_some() {
            args.push(reference.clone());
        }
        args
    };
    let refspec = format!("+refs/heads/{branch}:{dest}");
    let mut shallow = depth.is_some();
    let fetched = match fetch_once(canonical, &fetch_args(&refspec, depth), auth.as_ref(), deadline, stop).await {
        Ok(()) => Ok(()),
        Err(failure) => {
            let gone = failure.message.to_lowercase().contains("couldn't find remote ref") && failure.message.split_whitespace().any(|word| word == format!("refs/heads/{branch}"));
            if depth.is_none() || failure.timed_out || stop.is_cancelled() || gone {
                Err(failure)
            } else {
                shallow = false;
                fetch_once(canonical, &fetch_args(&refspec, None), auth.as_ref(), deadline, stop).await
            }
        }
    };
    if let Err(failure) = fetched {
        if stop.is_cancelled() {
            return false;
        }
        log.debug(&if failure.timed_out {
            format!("[runner:session] push-on-release resume: fetch '{branch}' timed out ({}); starting from source HEAD (best-effort)", failure.message)
        } else {
            format!("[runner:session] push-on-release resume: no prior '{branch}' on source remote ({}); starting from source HEAD", failure.message)
        });
        return false;
    }
    let roots = if shallow { quiet(canonical, &["rev-list", "--max-parents=0", dest, "^refs/remotes/origin/HEAD"], GIT_MS).await.unwrap_or_else(|| "unknown".into()) } else { String::new() };
    if let (Some(depth), false) = (depth, roots.is_empty()) {
        if let Err(failure) = fetch_once(canonical, &fetch_args(&format!("refs/heads/{branch}"), Some((20 * depth).max(1000))), auth.as_ref(), deadline, stop).await {
            log.debug(&format!("[runner:session] push-on-release resume: could not deepen '{branch}' ({})", failure.message));
        }
    }
    log.debug(&format!("[runner:session] push-on-release resume: fetched prior '{branch}' from source remote; starting from preserved work"));
    true
}

pub(in crate::runner) type PushTask = tokio::task::JoinHandle<End>;

pub(super) async fn wait_for_push(push: impl std::future::Future<Output = ()>, shutdown: &CancellationToken, id: &str, log: &Log) -> bool {
    let grace = Duration::from_millis(super::super::start::PUSH_OUTCOME_MS as u64);
    tokio::pin!(push);
    tokio::select! {
        biased;
        _ = &mut push => return true,
        _ = shutdown.cancelled() => {}
        _ = tokio::time::sleep(grace) => {
            log.line(&format!("[runner:session] push-on-release: {id} stays on this runner until its slow push ends"));
            tokio::select! {
                _ = &mut push => return true,
                _ = shutdown.cancelled() => {}
            }
        }
    }
    tokio::time::timeout(grace, push).await.is_ok()
}

async fn push(canonical: &Path, branch: &str, source: &Source, token: &str, budget_ms: u64, guarded: bool, log: &Log, task: &mut Option<PushTask>) -> bool {
    if !safe_ref(branch) {
        log.debug(&format!("[runner:session] push-on-release '{branch}' rejected by isSafeRefName (refspec metachar guard); skipping (best-effort)"));
        return false;
    }
    let mounted = source.mount.as_ref();
    let remote = mounted.filter(|mount| mount.push_url.is_some()).map(|_| format!("claude-runner-upstream-{}", uuid::Uuid::new_v4()));
    let url = mounted.map_or(source.url.as_str(), |mount| mount.upstream_url.as_str());
    let token = (mounted.is_none() && source.git_proxy).then_some(token);
    let mut command = crate::platform::command_async("git");
    command.args(source_args(url, token.is_some())).args(["-c", "push.negotiate=false"]);
    if guarded {
        command.args(["-c", "safe.bareRepository=explicit"]);
    }
    command.arg("-C").arg(canonical);
    match &remote {
        Some(name) => command.args(["-c".to_string(), format!("remote.{name}.url={url}"), "-c".to_string(), format!("remote.{name}.pushurl={url}"), "push".to_string(), name.clone()]),
        None => command.args(["push", url]),
    };
    command.arg(format!("refs/heads/{branch}^{{commit}}:refs/heads/{branch}"));
    source_env(&mut command, url, token);
    ceiling(&mut command, canonical);
    let from = canonical.display();
    let active = task.insert(tokio::spawn(spawn_git(command, budget_ms, None)));
    let result = active.await.expect("git push task");
    *task = None;
    match result {
        End::Exited(Some(0), _) => {
            log.debug(&format!("[runner:session] push-on-release pushed '{branch}' to source remote from {from}"));
            return true;
        }
        End::Exited(code, stderr) => {
            let governed = if mounted.is_some() {
                format!(
                    " \u{2014} governed git pushes --push-outcome-on-release branches to the plain upstream with customer-managed credentials (this runner-side push does not use the session's git-mount push URL); if this failed with an auth error, provide a git credential for the push target on the runner host or use the post-session hook{}",
                    if remote.is_some() { "; git skips every url.*.pushInsteadOf rule for this push (global and system ones too), so the credential must work without one" } else { "" }
                )
            } else {
                String::new()
            };
            log.debug(&format!("[runner:session] push-on-release '{branch}' from {from} exited {}: {} (best-effort){governed}", exit_text(code), scrub(&stderr, token).trim()));
        }
        End::TimedOut => log.debug(&format!("[runner:session] push-on-release '{branch}' from {from} timed out after {budget_ms}ms (best-effort)")),
        End::SpawnFailed(error) => log.debug(&format!("[runner:session] push-on-release '{branch}' spawn failed: {error} (best-effort)")),
        End::Aborted => {}
    }
    false
}

#[derive(Debug, Clone)]
pub(super) struct Pending {
    pub(super) canonical: PathBuf,
    branch: String,
    needs_detach: bool,
    created_sha: Option<String>,
    source: Source,
}

pub(super) struct Checkout<'a> {
    pub source: &'a Source,
    pub path: &'a Path,
    pub canonical: &'a Path,
    pub hook: bool,
    pub worktree: bool,
    pub depth: Option<u32>,
}

pub(super) struct Session<'a> {
    pub id: &'a str,
    pub push_on_release: Option<bool>,
    pub worktrees: bool,
    pub epoch: i64,
    pub own_pushes: &'a HashMap<String, String>,
    pub branches: &'a BTreeMap<String, Vec<String>>,
    pub token: &'a str,
    pub proxied: bool,
}

#[derive(Default)]
pub(super) struct Started {
    pub pending: Option<Pending>,
    pub notice: Option<String>,
}

pub(super) async fn start(session: &Session<'_>, checkout: &Checkout<'_>, log: &Log, stop: &CancellationToken) -> Started {
    let Some((branch, others)) = session.branches.get(&checkout.source.repo.to_lowercase()).and_then(|list| list.split_first()) else { return Started::default() };
    if !others.is_empty() {
        fetch_extra(session, checkout, others, log, stop).await;
    }
    let repo = &checkout.source.repo;
    let path = checkout.path;
    let canonical = checkout.canonical;
    let pushed_flag = session.push_on_release == Some(true);
    let env = if checkout.hook { None } else { checkout.source.mount.as_ref().and_then(|mount| mount.git_env.as_ref()) };
    let last = session.own_pushes.get(&push_key(repo, branch)).cloned();
    let asked = session.push_on_release.unwrap_or_else(|| {
        last.is_some() && !session.worktrees && checkout.source.reference.as_deref().map(|r| r.strip_prefix("refs/heads/").unwrap_or(r)) != Some(branch.as_str())
    });
    let mut resume = asked && session.epoch > 1 && !checkout.hook;
    if resume && !pushed_flag {
        resume = !is_ancestor(path, last.as_deref().unwrap_or_default(), "HEAD").await;
    }
    let tracking = format!("refs/remotes/origin/{branch}");
    let mut start_at: Option<String> = None;
    let mut why_not: Option<&'static str> = None;
    let mut remote_tip: Option<String> = None;
    if resume {
        let parked = format!("refs/claude-resume/{branch}");
        drop_ref(canonical, &parked).await;
        start_at = if fetch_pushed(canonical, branch, checkout.source, session.token, checkout.depth, &parked, log, stop).await {
            rev(canonical, &format!("{parked}^{{commit}}"), GIT_MS).await
        } else {
            None
        };
        let tracked = rev(canonical, &format!("{tracking}^{{commit}}"), GIT_MS).await;
        remote_tip = start_at.clone().or(tracked.clone());
        drop_ref(canonical, &parked).await;
        if !pushed_flag && is_ancestor(path, last.as_deref().unwrap_or_default(), "HEAD").await {
            resume = false;
            start_at = None;
        }
        if resume {
            let kept = !drop_ref(canonical, &tracking).await && tracked.is_some();
            if kept {
                log.line(&format!("[runner:warn] {} could not drop {tracking} in {repo}: a push with a lease could replace what stands on that branch", session.id));
            }
            if !pushed_flag {
                why_not = match &start_at {
                    None => Some(", which is gone or could not be fetched"),
                    Some(_) if kept => Some(", whose tracking ref git could not drop"),
                    Some(tip) => compare(path, tip, last.as_deref().unwrap_or_default()).await,
                };
                start_at = if why_not.is_none() { last.clone() } else { None };
                if let Some(commit) = &start_at {
                    if quiet(path, &["merge-base", "HEAD", commit], GIT_MS).await.is_none() {
                        log.line(&format!("[runner:session] {} starts at its pushed branch in {repo}, which shares no commit with its source in this clone: merging the source takes a deeper fetch first", session.id));
                    }
                }
            }
        }
    }
    let start_commit = start_at.as_ref().map(|commit| format!("{commit}^{{commit}}"));
    create_branch(path, branch, session.proxied, start_commit.as_deref(), env, log, stop).await;
    let mut notice = None;
    if resume && !stop.is_cancelled() {
        let head = rev(path, "HEAD", GIT_MS).await;
        let wanted = if pushed_flag { remote_tip.clone() } else { last.clone() };
        let at_wanted = wanted.is_some() && head == wanted;
        if at_wanted {
            let _ = quiet(canonical, &["update-ref", "--no-deref", &tracking, wanted.as_deref().unwrap_or_default()], GIT_MS).await;
        }
        if at_wanted && remote_tip == wanted {
            if pushed_flag {
                let _ = quiet(path, &["branch", "--set-upstream-to", &format!("origin/{branch}"), branch], GIT_MS).await;
            }
        } else if wanted.is_some() {
            let (what, more) = if at_wanted {
                (
                    "starts at the commit that it last pushed to its branch".to_string(),
                    ". The branch has newer commits, which Anthropic did not see this session push. Look at them, then merge them: until then an ordinary push of the branch is refused".to_string(),
                )
            } else {
                (
                    format!("{} not start at its pushed branch", if head.is_none() { "may" } else { "does" }),
                    format!("{}. If that branch is still on the remote, this checkout may lack its commits, and its next push may be refused", why_not.unwrap_or_default()),
                )
            };
            log.line(&format!("[runner:warn] {} {what} in {repo}{more}", session.id));
            notice = Some(format!("This session {what}{more}."));
        }
    }
    if checkout.hook {
        return Started { pending: None, notice };
    }
    let created_sha = if pushed_flag { rev(canonical, &format!("refs/heads/{branch}"), GIT_MS).await } else { None };
    Started { pending: Some(Pending { canonical: canonical.to_path_buf(), branch: branch.clone(), needs_detach: !checkout.worktree, created_sha, source: checkout.source.clone() }), notice }
}

const EXTRA_FETCH_MS: u64 = 60_000;

async fn fetch_extra(session: &Session<'_>, checkout: &Checkout<'_>, branches: &[String], log: &Log, stop: &CancellationToken) {
    let path = checkout.path;
    let shown = path.display();
    let proxy_url = (checkout.source.git_proxy && !checkout.hook).then_some(checkout.source.url.as_str());
    let mount_url = (checkout.source.mount.is_some() && !checkout.hook).then_some(checkout.source.url.as_str());
    let env = if checkout.hook { None } else { checkout.source.mount.as_ref().and_then(|mount| mount.git_env.as_ref()) };
    let mut fetched = 0;
    for branch in branches {
        let ceiling = super::git_run::ceiling(path);
        let pin = match super::git_run::pin_git_dir(path, &[], ceiling.as_deref(), stop).await {
            Ok(pin) => pin,
            Err(error) => {
                log.line(&format!("[runner:warn] fetch outcome branch not run: {error}"));
                return;
            }
        };
        if stop.is_cancelled() {
            return;
        }
        let mut command = crate::platform::command_async("git");
        command.arg("-C").arg(path).args(&pin);
        match (proxy_url, mount_url) {
            (Some(url), _) => {
                command.args(source_args(url, false));
            }
            (None, Some(url)) => {
                command.args(QUIET_CONFIG).args(super::mount_fetch_args(url)).env(super::FETCH_TOKEN_VARIABLE, session.token).env_remove("CLAUDE_CODE_SESSION_ACCESS_TOKEN");
            }
            (None, None) => {
                command.args(QUIET_CONFIG);
            }
        }
        apply_env(&mut command, env);
        let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
        command.args(["-c", "http.proxyAuthMethod=basic", "fetch", "--no-progress", "--no-tags", "--end-of-options", mount_url.unwrap_or("origin"), &refspec]);
        if let Some(ceiling) = &ceiling {
            command.env("GIT_CEILING_DIRECTORIES", ceiling);
        }
        source_env(&mut command, &checkout.source.url, None);
        if proxy_url.is_some() || mount_url.is_some() {
            command.env("GIT_CONFIG_GLOBAL", "/dev/null");
        }
        match spawn_git(command, EXTRA_FETCH_MS, Some(stop)).await {
            End::Exited(Some(0), _) => fetched += 1,
            End::Exited(code, stderr) => log.debug(&format!("[runner:session] fetch outcome branch in {shown} exited {}: {} \u{2014} continuing", exit_text(code), stderr.trim())),
            End::TimedOut => log.debug(&format!("[runner:session] fetch outcome branch in {shown} timed out after {EXTRA_FETCH_MS}ms \u{2014} continuing")),
            End::SpawnFailed(error) => log.debug(&format!("[runner:session] fetch outcome branch spawn failed: {error} \u{2014} continuing")),
            End::Aborted => return,
        }
    }
    log.debug(&format!("[runner:session] fetched {fetched}/{} outcome branch(es) in {shown}", branches.len()));
}

fn exhausted(log: &Log, branch: &str) {
    log.debug(&format!("[runner:session] push-on-release budget exhausted; skipping '{branch}' (best-effort)"));
}

pub(super) async fn push_on_release(id: &str, word: &str, pending: &[Pending], token: &str, guarded: &mut Vec<PathBuf>, log: &Log, task: &mut Option<PushTask>) {
    log.line(&format!("[runner:session] {id} {word}: --push-outcome-on-release pushing {} outcome branch(es) to the source remote", pending.len()));
    let deadline = Instant::now() + Duration::from_millis(PUSH_WINDOW_MS);
    let left = || deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
    for entry in pending {
        let branch = &entry.branch;
        let canonical = &entry.canonical;
        let budget = left();
        if budget == 0 {
            guarded.push(canonical.clone());
            exhausted(log, branch);
            continue;
        }
        if let Some(created) = &entry.created_sha {
            if rev(canonical, &format!("refs/heads/{branch}"), budget).await.as_ref() == Some(created) {
                log.debug(&format!("[runner:session] push-on-release '{branch}' has no commits since creation; skipping (best-effort)"));
                continue;
            }
        }
        let bare = if left() > 0 { bare_check(canonical, left()).await } else { Bare::Plain };
        if bare != Bare::Plain && !guarded.contains(canonical) {
            guarded.push(canonical.clone());
        }
        if bare == Bare::Unreadable {
            log.line(&format!(
                "[runner:warn] push-on-release: '{branch}' NOT pushed: git could not read the .git in {}, and could take the files beside or above it for a repository, or it could not be looked at in time. Repair the .git, or save what is needed from that folder",
                canonical.display()
            ));
            continue;
        }
        let budget = left();
        if budget == 0 {
            guarded.push(canonical.clone());
            exhausted(log, branch);
            continue;
        }
        if entry.source.mount.is_none() && entry.source.git_proxy && token.starts_with("sk-ant-apst01-") {
            guarded.push(canonical.clone());
            log.line(&format!("[runner:warn] push-on-release: '{branch}' NOT pushed: this push needs the real session token, which the self-hosted agent proxy keeps. Push from inside the session or save the commits in a post-session hook"));
            continue;
        }
        if bare == Bare::Guarded {
            log.line(&format!(
                "[runner:warn] push-on-release: '{branch}' is pushed from {} with safe.bareRepository=explicit, because git could take the files there, or in a folder above, for a repository, or it could not be looked at in time. A login helper that runs git in a bare repository must name it with --git-dir",
                canonical.display()
            ));
        }
        if !push(canonical, branch, &entry.source, token, budget, bare != Bare::Plain, log, task).await {
            guarded.push(canonical.clone());
            let commit = if left() > 0 { rev(canonical, &format!("refs/heads/{branch}"), left()).await } else { None };
            let last = commit.map_or_else(String::new, |oid| format!(" Its last commit is {oid}."));
            log.line(&format!("[runner:warn] push-on-release: '{branch}' was not pushed (--log-level debug logs why). The branch is kept on this disk.{last}"));
        }
    }
}

async fn cleanup_git(path: &Path, args: &[&str], label: &str, proxied: bool, env: Option<&GitEnv>, log: &Log) -> Option<i32> {
    let mut command = super::outcome_command(proxied);
    command.args(QUIET_CONFIG);
    apply_env(&mut command, env);
    command.arg("-C").arg(path).args(args);
    command.env_remove("SELF_HOSTED_RUNNER_POOL_SECRET").env_remove("SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET").env("GIT_ALLOW_PROTOCOL", PROTOCOLS);
    ceiling(&mut command, path);
    let shown = path.display();
    match spawn_git(command, GIT_MS, None).await {
        End::Exited(code, stderr) => {
            if code != Some(0) {
                log.debug(&format!("[runner:session] {label} in {shown} exited {}: {} (best-effort cleanup)", exit_text(code), stderr.trim()));
            }
            code
        }
        End::TimedOut => {
            log.debug(&format!("[runner:session] {label} in {shown} timed out after {GIT_MS}ms (best-effort cleanup)"));
            None
        }
        End::SpawnFailed(error) => {
            log.debug(&format!("[runner:session] {label} spawn failed: {error} (best-effort cleanup)"));
            None
        }
        End::Aborted => None,
    }
}

pub(super) async fn remove_branches(pending: &[Pending], guarded: &mut Vec<PathBuf>, proxied: bool, log: &Log) {
    for entry in pending {
        let branch = &entry.branch;
        let canonical = &entry.canonical;
        if guarded.contains(canonical) {
            log.line(&format!("[runner:warn] the work branch '{branch}' is not removed from {}: check that its commits are saved before removing it", canonical.display()));
            continue;
        }
        if !git_dir_set() && Look::start(canonical).within(GIT_MS).await {
            if !guarded.contains(canonical) {
                guarded.push(canonical.clone());
            }
            log.line(&format!(
                "[runner:warn] the work branch '{branch}' is not removed from {}: git could take the files there, or in a folder above, for a repository (a HEAD file beside refs or commondir, or it could not be looked at in time). Remove the branch, and any such files, if nothing needs them",
                canonical.display()
            ));
            continue;
        }
        let env = entry.source.mount.as_ref().and_then(|mount| mount.git_env.as_ref());
        if entry.needs_detach {
            cleanup_git(canonical, &["checkout", "--detach"], "checkout --detach", proxied, env, log).await;
        }
        if cleanup_git(canonical, &["branch", "-D", "--end-of-options", branch], &format!("branch -D '{branch}'"), proxied, env, log).await == Some(0) {
            log.debug(&format!("[runner:session] deleted outcome branch '{branch}' from {}", canonical.display()));
        }
    }
}

#[cfg(test)]
mod tests;
