use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::future::Future;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use super::case::{Case, CaseSource, LoadError, OverrideValue};
use super::fence::{self, GrantOptions, PUBLISH_DIR};
use super::graders::{self, Arm, RunTrace, ToolCall};
use super::mocks;
use super::results::{self, Advisory, CaseReport, HookApprovals, PartialReason, RunResult, SuiteReport};
use super::{one_line, Refusal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ablation {
    Auto,
    None,
    WithWithout,
}

impl Ablation {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Ablation::Auto => "auto",
            Ablation::None => "none",
            Ablation::WithWithout => "with-without",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MocksMode {
    Record,
    Off,
}

pub(crate) type Sink = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub(crate) struct SuiteOptions {
    pub(crate) started_at: DateTime<Utc>,
    pub(crate) runs: Option<u32>,
    pub(crate) threshold: f64,
    pub(crate) concurrency: usize,
    pub(crate) max_cost_usd: Option<f64>,
    pub(crate) ablation: Ablation,
    pub(crate) allow_tools: Vec<String>,
    pub(crate) disallow_tools: Vec<String>,
    pub(crate) model: Option<String>,
    pub(crate) judge_model: Option<String>,
    pub(crate) no_scaffold: bool,
    pub(crate) keep_temp: bool,
    pub(crate) keep_failed_runs: bool,
    pub(crate) verbose: bool,
    pub(crate) mocks: MocksMode,
    pub(crate) allow_real_servers: bool,
    pub(crate) artifact_publish: Option<bool>,
    pub(crate) allow_flag_overrides: Option<Vec<String>>,
    pub(crate) eval_dir_segments: Vec<String>,
    pub(crate) frame_root: Option<PathBuf>,
    pub(crate) interrupt: Arc<AtomicBool>,
    pub(crate) on_line: Sink,
    pub(crate) on_notice: Sink,
}

pub(crate) use super::credentials::Preflight;

pub(crate) type GitCheck = Arc<dyn Fn(&BTreeMap<String, String>) -> Result<(), Refusal> + Send + Sync>;

pub(crate) type PreflightFuture = std::pin::Pin<Box<dyn Future<Output = Preflight> + Send>>;

pub(crate) type CredentialSource = Arc<dyn Fn(u64, &TokenGate) -> Option<super::credentials::Credential> + Send + Sync>;

fn resolve_session_credential(timeout_seconds: u64, gate: &TokenGate) -> Option<super::credentials::Credential> {
    let handle = tokio::runtime::Handle::current();
    handle.block_on(super::credentials::resolve_credential(timeout_seconds, |expiry, needed_by, refresh| {
        let mut refresh = Some(refresh);
        gate.rotate(expiry, needed_by, &mut || {
            let refresh = refresh.take()?;
            let (sender, receiver) = std::sync::mpsc::channel();
            handle.spawn(async move {
                let _ = sender.send(refresh.await);
            });
            receiver.recv().ok().flatten()
        });
        std::future::ready(())
    }))
}

const NOT_LOADABLE_NOTE: &str =
    "is not owned by you, is writable by other users, is a symlink, or could not be fully examined (see --debug)";

pub(crate) struct RunDeps {
    pub(crate) runner: Arc<dyn ChildRunner>,
    pub(crate) auth_preflight: Box<dyn Fn() -> PreflightFuture + Send + Sync>,
    pub(crate) judge: Arc<dyn graders::Judge>,
    pub(crate) mock_model: Arc<dyn mocks::responder::MockModel>,
    pub(crate) git_preflight: GitCheck,
    pub(crate) self_command: Vec<String>,
    pub(crate) credential: CredentialSource,
}

pub(crate) fn production_deps(api: Result<Arc<crate::api::ApiClient>, String>) -> RunDeps {
    let (judge, mock_model): (Arc<dyn graders::Judge>, Arc<dyn mocks::responder::MockModel>) = match api {
        Ok(api) => (Arc::new(graders::ApiJudge { api: api.clone() }), Arc::new(mocks::responder::ApiMockModel::new(api))),
        Err(reason) => (Arc::new(Unavailable(reason.clone())), Arc::new(Unavailable(reason))),
    };
    RunDeps {
        runner: Arc::new(ProcessRunner),
        auth_preflight: Box::new(|| Box::pin(async { super::credentials::auth_preflight(&crate::runtime_env::http_builder().build().unwrap_or_default()).await })),
        judge,
        mock_model,
        git_preflight: Arc::new(super::credentials::require_git_env_config),
        self_command: mocks::wiring::self_command(),
        credential: Arc::new(resolve_session_credential),
    }
}

struct Unavailable(String);

impl graders::Judge for Unavailable {
    fn ask<'a>(&'a self, _request: graders::JudgeRequest<'a>) -> graders::BoxFuture<'a, Result<graders::JudgeAnswer, String>> {
        Box::pin(async move { Err(format!("judge unavailable: {}", self.0)) })
    }
}

impl mocks::responder::MockModel for Unavailable {
    fn answer(&self, _system: &[String], _user: &str, _model: Option<&str>, _cancel: &AtomicBool) -> Result<mocks::responder::ModelAnswer, String> {
        Err(format!("mock responder unavailable: {}", self.0))
    }
}

pub(crate) struct SuiteOutcome {
    pub(crate) report: SuiteReport,
    pub(crate) exit_code: i32,
    pub(crate) errors: Vec<LoadError>,
    pub(crate) ablation: Ablation,
    pub(crate) root: PathBuf,
    pub(crate) suite: Option<PathBuf>,
    pub(crate) resolved_cases: Vec<(Case, CaseReport)>,
    pub(crate) auth_preflight_failed: bool,
    pub(crate) git_preflight_failed: bool,
}

use crate::util::plural;

fn plural_s(count: usize, one: &str) -> String {
    if count == 1 { one.to_string() } else { format!("{one}s") }
}

fn take_units(text: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if used + width > limit {
            break;
        }
        used += width;
        out.push(ch);
    }
    out
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn last_units(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut used = 0;
    let mut start = chars.len();
    while start > 0 {
        let width = chars[start - 1].len_utf16();
        if used + width > limit {
            break;
        }
        used += width;
        start -= 1;
    }
    chars[start..].iter().collect()
}

fn cut_noted(text: &str, limit: usize) -> String {
    if units(text) <= limit {
        return text.to_string();
    }
    let head = take_units(text, limit);
    format!("{head}\u{2026} [+{} chars]", units(text) - units(&head))
}

fn progress_text(text: &str) -> String {
    let joined = regex::Regex::new(r"\s*\n\s*").expect("valid").replace_all(text, " ").into_owned();
    cut_noted(&one_line(&joined), 200)
}

fn quoted(text: &str, limit: usize) -> String {
    let flat = one_line(text);
    let cut = if units(&flat) > limit { format!("{}\u{2026}", take_units(&flat, limit)) } else { flat };
    serde_json::to_string(&cut).unwrap_or_default()
}

fn message_of(error: &Refusal) -> String {
    error.message.clone()
}

fn code_or(error: &Refusal, fallback: &str) -> String {
    error.code.clone().unwrap_or_else(|| fallback.to_string())
}

fn env_truthy(name: &str) -> bool {
    crate::env_registry::env_bool(name)
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn debug_log(message: &str) {
    crate::skills::debug_log_line(message);
}

const SANDBOX_GIT_CONFIG: &str = "[core]\n\trepositoryformatversion = 0\n\tbare = false\n";

#[derive(Debug, Clone)]
pub(crate) struct Sandbox {
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub config_dir: PathBuf,
    pub home: PathBuf,
    pub out_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub operator_config_dir: PathBuf,
}

impl Sandbox {
    pub(crate) fn create() -> io::Result<Sandbox> {
        let (base, prefix) = if crate::terminal_io::platform() == "macos" {
            (PathBuf::from("/tmp"), "e-")
        } else {
            (crate::runtime_env::temp_dir(), "claude-eval-")
        };
        let made = make_temp_dir(&base, prefix)?;
        let root = crate::platform::canonicalize(&made)?;
        let config_dir = root.join("config");
        let home = root.join("home");
        let cwd = home.join("cwd");
        let out_dir = root.join("out");
        let tmp_dir = root.join("tmp");
        fs::create_dir_all(&cwd)?;
        fs::create_dir_all(&config_dir)?;
        fs::create_dir_all(&out_dir)?;
        fs::create_dir_all(&tmp_dir)?;
        set_mode(&tmp_dir, 0o700)?;
        write_new(
            &config_dir.join(".claude.json"),
            serde_json::to_string(&json!({ "hasCompletedOnboarding": true, "autoUpdates": false, "bypassPermissionsModeAccepted": false }))
                .unwrap_or_default()
                .as_bytes(),
        )?;
        write_new(&home.join(".gitconfig"), b"[user]\n\tname = Plugin Eval\n\temail = eval@example.invalid\n")?;
        let git = home.join(".git");
        for dir in ["objects", "refs/heads", "hooks", "glab-cli"] {
            fs::create_dir_all(git.join(dir))?;
        }
        write_new(&git.join("HEAD"), b"ref: refs/heads/main\n")?;
        write_new(&git.join("config"), SANDBOX_GIT_CONFIG.as_bytes())?;
        write_new(&git.join("commondir"), b".\n")?;
        Ok(Sandbox { root, cwd, config_dir, home, out_dir, tmp_dir, operator_config_dir: crate::config::config_dir() })
    }

    pub(crate) fn cleanup(&self) -> io::Result<()> {
        super::trust::restore_owner_access(&self.root, false);
        let mut last = Ok(());
        for _ in 0..3 {
            last = fs::remove_dir_all(&self.root);
            if last.is_ok() || !self.root.exists() {
                return Ok(());
            }
        }
        last
    }

    pub(crate) fn stub_publish_dir(&self) -> PathBuf {
        self.out_dir.join("stub-publishes")
    }
}

fn make_temp_dir(base: &Path, prefix: &str) -> io::Result<PathBuf> {
    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    for _ in 0..64 {
        let bytes = uuid::Uuid::new_v4().into_bytes();
        let suffix: String = bytes.iter().take(6).map(|b| LETTERS[*b as usize % LETTERS.len()] as char).collect();
        let path = base.join(format!("{prefix}{suffix}"));
        match fs::create_dir(&path) {
            Ok(()) => {
                set_mode(&path, 0o700)?;
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not create a unique temporary directory"))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)
}

fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            let _ = fs::remove_dir_all(path);
        }
    }
    write_new(path, bytes)
}

pub(crate) fn removal_command(root: &Path) -> String {
    let text = root.to_string_lossy();
    if crate::terminal_io::platform() == "windows" {
        format!("Remove-Item -Recurse -Force -LiteralPath '{}'", text.replace('\'', "''"))
    } else {
        let quoted = shlex::try_quote(&text).map(|q| q.into_owned()).unwrap_or_else(|_| text.to_string());
        format!("chmod -R u+rwX {quoted} && rm -rf {quoted}")
    }
}

const LISTING_DEPTH: usize = 32;
const LISTING_BUDGET: usize = 200_000;

fn replaced_run_dir() -> Refusal {
    Refusal::new(
        "the run directory (or a directory inside it) is no longer the one the harness listed, or cannot be listed \u{2014} moved, removed, replaced by a link, made unreadable, or too deep or too large to walk \u{2014} so its file evidence cannot be trusted",
        "eval run directory replaced",
    )
}

pub(crate) fn list_run_dir(dir: &Path) -> Result<HashSet<String>, Refusal> {
    let meta = fs::symlink_metadata(dir).map_err(|_| replaced_run_dir())?;
    if !meta.is_dir() || crate::platform::canonicalize(dir).ok().as_deref() != Some(dir) {
        return Err(replaced_run_dir());
    }
    let mut out = HashSet::new();
    let mut count = 0usize;
    walk_listing(dir, "", &mut out, 0, &mut count)?;
    Ok(out)
}

fn walk_listing(root: &Path, rel: &str, out: &mut HashSet<String>, depth: usize, count: &mut usize) -> Result<(), Refusal> {
    if depth > LISTING_DEPTH {
        return Err(replaced_run_dir());
    }
    let here = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
    let before = fs::symlink_metadata(&here).map_err(|_| replaced_run_dir())?;
    if !before.is_dir() || crate::platform::canonicalize(&here).ok().as_deref() != Some(here.as_path()) {
        return Err(replaced_run_dir());
    }
    let entries: Vec<fs::DirEntry> = fs::read_dir(&here).map_err(|_| replaced_run_dir())?.flatten().collect();
    let after = fs::symlink_metadata(&here).map_err(|_| replaced_run_dir())?;
    if same_file_id(&before) != same_file_id(&after) {
        return Err(replaced_run_dir());
    }
    *count += entries.len();
    if *count > LISTING_BUDGET {
        return Err(replaced_run_dir());
    }
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            walk_listing(root, &child, out, depth + 1, count)?;
        } else {
            out.insert(child);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn same_file_id(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn same_file_id(_meta: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

#[cfg(unix)]
fn link_count(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.nlink()
}

#[cfg(not(unix))]
fn link_count(_meta: &fs::Metadata) -> u64 {
    1
}

fn planted_publish_dir(cwd: &Path, listing: &mut HashSet<String>, phase: &str) -> Result<bool, Refusal> {
    let reserved = PUBLISH_DIR.to_lowercase();
    let state = match fs::metadata(cwd.join(PUBLISH_DIR)) {
        Ok(meta) if phase == "run" && meta.is_file() && meta.len() == 0 => "placeholder",
        Ok(_) => "present",
        Err(error) if error.kind() == io::ErrorKind::NotFound => "absent",
        Err(error) => {
            debug_log(&format!("eval: cannot examine the reserved publish name in {}: {error}", cwd.display()));
            return Err(Refusal::new(
                format!(
                    "the reserved {PUBLISH_DIR} name in the run's working directory could not be examined ({}), so its file evidence cannot be trusted",
                    super::errno_code(&error).unwrap_or_else(|| "unknown error".into())
                ),
                "eval reserved publish name unreadable",
            ));
        }
    };
    if state == "placeholder" {
        listing.remove(PUBLISH_DIR);
    }
    for path in listing.iter() {
        let lowered = path.to_lowercase().replace('\\', "/");
        if lowered.split('/').next() == Some(reserved.as_str()) {
            return Ok(true);
        }
    }
    Ok(state == "present")
}

fn created_files(before: &HashSet<String>, after: &HashSet<String>) -> String {
    let mut created: Vec<&String> = after.iter().filter(|path| !before.contains(*path)).collect();
    created.sort();
    created.iter().map(|path| path.as_str()).collect::<Vec<_>>().join("\n")
}

const ROTATE_BACKOFF_MS: i64 = 60_000;

pub(crate) struct TokenGate {
    state: Mutex<GateState>,
    changed: Condvar,
    retry_backoff_ms: i64,
}

struct GateState {
    holders: usize,
    rotating: bool,
    skip: Option<(i64, f64)>,
}

impl TokenGate {
    pub(crate) fn new() -> TokenGate {
        TokenGate::with_backoff(ROTATE_BACKOFF_MS)
    }

    pub(crate) fn with_backoff(retry_backoff_ms: i64) -> TokenGate {
        TokenGate { state: Mutex::new(GateState { holders: 0, rotating: false, skip: None }), changed: Condvar::new(), retry_backoff_ms }
    }

    pub(crate) fn enter(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.rotating {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.holders += 1;
    }

    pub(crate) fn leave(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.holders = state.holders.saturating_sub(1);
        self.changed.notify_all();
    }

    pub(crate) fn rotate(&self, expiry: i64, needed_by: i64, refresh: &mut dyn FnMut() -> Option<i64>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((skip_expiry, until)) = state.skip {
            if skip_expiry == expiry && (now_ms() as f64) < until {
                return;
            }
        }
        state.holders = state.holders.saturating_sub(1);
        self.changed.notify_all();
        if state.rotating {
            while state.rotating {
                state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        } else {
            state.rotating = true;
            while state.holders > 0 {
                state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            drop(state);
            let refreshed = refresh();
            state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let got = refreshed.unwrap_or(expiry);
            state.skip = if got <= expiry {
                Some((expiry, (now_ms() + self.retry_backoff_ms) as f64))
            } else if got < needed_by {
                Some((got, f64::INFINITY))
            } else {
                None
            };
            state.rotating = false;
            self.changed.notify_all();
        }
        state.holders += 1;
    }

    #[cfg(test)]
    pub(crate) fn holding(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).holders
    }
}

impl Default for TokenGate {
    fn default() -> Self {
        TokenGate::new()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ChildSpec {
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
    pub(crate) cwd: PathBuf,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) stdin: String,
    pub(crate) fd3: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ChildEvent {
    Stdout(String),
    Stderr(String),
    Exit { code: Option<i32>, signal: Option<String> },
    Failed(String),
    Idle,
}

pub(crate) trait ChildHandle: Send {
    fn next_event(&mut self, wait: Duration) -> ChildEvent;
    fn kill(&mut self);
}

pub(crate) trait ChildRunner: Send + Sync {
    fn launch(&self, spec: &ChildSpec) -> io::Result<Box<dyn ChildHandle>>;
}

pub(crate) struct ProcessRunner;

struct ProcessHandle {
    child: std::process::Child,
    events: std::sync::mpsc::Receiver<ChildEvent>,
    open_streams: usize,
    exited: Option<ChildEvent>,
}

impl ChildRunner for ProcessRunner {
    fn launch(&self, spec: &ChildSpec) -> io::Result<Box<dyn ChildHandle>> {
        use std::process::Stdio;
        let mut command = crate::platform::command(&spec.program);
        command.args(&spec.args).current_dir(&spec.cwd).env_clear().envs(&spec.env);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        let fd3_writer = {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
            if spec.fd3.is_some() {
                let mut fds = [0 as libc::c_int; 2];
                // SAFETY: `fds` holds two writable ints for pipe(2).
                if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                let (read_fd, write_fd) = (fds[0], fds[1]);
                // SAFETY: runs in the forked child before exec; dup2 and
                // close are async-signal-safe.
                unsafe {
                    command.pre_exec(move || {
                        if libc::dup2(read_fd, 3) < 0 {
                            return Err(io::Error::last_os_error());
                        }
                        if read_fd != 3 {
                            libc::close(read_fd);
                        }
                        libc::close(write_fd);
                        Ok(())
                    });
                }
                Some((read_fd, write_fd))
            } else {
                None
            }
        };
        let spawned = command.spawn();
        #[cfg(unix)]
        if let Some((read_fd, write_fd)) = fd3_writer {
            // SAFETY: the parent's copy of the read end is no longer needed.
            unsafe { libc::close(read_fd) };
            if spawned.is_ok() {
                if let Some(secret) = &spec.fd3 {
                    use std::os::fd::FromRawFd;
                    // SAFETY: `write_fd` came from pipe(2) above and is owned here.
                    let mut writer = unsafe { fs::File::from_raw_fd(write_fd) };
                    let _ = writer.write_all(format!("{secret}\n").as_bytes());
                }
            } else {
                // SAFETY: as above.
                unsafe { libc::close(write_fd) };
            }
        }
        let mut child = spawned?;
        if let Some(mut stdin) = child.stdin.take() {
            let prompt = spec.stdin.clone();
            std::thread::spawn(move || {
                let _ = stdin.write_all(prompt.as_bytes());
            });
        }
        let (sender, events) = std::sync::mpsc::channel();
        let mut open_streams = 0;
        if let Some(stdout) = child.stdout.take() {
            open_streams += 1;
            spawn_reader(stdout, sender.clone(), ChildEvent::Stdout);
        }
        if let Some(stderr) = child.stderr.take() {
            open_streams += 1;
            spawn_reader(stderr, sender, ChildEvent::Stderr);
        }
        Ok(Box::new(ProcessHandle { child, events, open_streams, exited: None }))
    }
}

fn spawn_reader<R: Read + Send + 'static>(mut stream: R, sender: std::sync::mpsc::Sender<ChildEvent>, wrap: fn(String) -> ChildEvent) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        let mut pending: Vec<u8> = Vec::new();
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    pending.extend_from_slice(&buf[..read]);
                    let valid = match std::str::from_utf8(&pending) {
                        Ok(_) => pending.len(),
                        Err(error) if error.error_len().is_none() => error.valid_up_to(),
                        Err(_) => pending.len(),
                    };
                    let chunk: Vec<u8> = pending.drain(..valid).collect();
                    if sender.send(wrap(String::from_utf8_lossy(&chunk).into_owned())).is_err() {
                        return;
                    }
                }
            }
        }
        if !pending.is_empty() {
            let _ = sender.send(wrap(String::from_utf8_lossy(&pending).into_owned()));
        }
        let _ = sender.send(ChildEvent::Idle);
    });
}

impl ChildHandle for ProcessHandle {
    fn next_event(&mut self, wait: Duration) -> ChildEvent {
        if self.open_streams > 0 {
            match self.events.recv_timeout(wait) {
                Ok(ChildEvent::Idle) => {
                    self.open_streams -= 1;
                    return ChildEvent::Idle;
                }
                Ok(event) => return event,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return ChildEvent::Idle,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => self.open_streams = 0,
            }
        }
        if let Some(exit) = self.exited.take() {
            return exit;
        }
        match self.child.try_wait() {
            Ok(Some(status)) => exit_event(status),
            Ok(None) => {
                std::thread::sleep(wait.min(Duration::from_millis(20)));
                ChildEvent::Idle
            }
            Err(error) => ChildEvent::Failed(error.to_string()),
        }
    }

    fn kill(&mut self) {
        // The child's own process group (`process.kill(-pid)`); on Windows
        // its tree.
        let _ = crate::platform::kill_group(self.child.id(), crate::platform::SIGKILL);
        let _ = self.child.kill();
    }
}

fn exit_event(status: std::process::ExitStatus) -> ChildEvent {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return ChildEvent::Exit { code: None, signal: Some(signal_name(signal)) };
        }
    }
    ChildEvent::Exit { code: status.code(), signal: None }
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    match signal {
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGTERM => "SIGTERM".into(),
        libc::SIGINT => "SIGINT".into(),
        libc::SIGSEGV => "SIGSEGV".into(),
        libc::SIGABRT => "SIGABRT".into(),
        libc::SIGHUP => "SIGHUP".into(),
        libc::SIGPIPE => "SIGPIPE".into(),
        other => format!("{other}"),
    }
}

const STDOUT_LIMIT: usize = 67_108_864;

fn skip_web_fetch_preflight() -> bool {
    crate::config::settings_sources()
        .iter()
        .rev()
        .find_map(|(_, value)| value.get("skipWebFetchPreflight").and_then(Value::as_bool))
        .unwrap_or(false)
}

pub(crate) fn child_args(
    case: &Case,
    sandbox: &Sandbox,
    allowed: &[String],
    disallowed: &[String],
    model_override: Option<&str>,
    mcp_config: Option<&Path>,
    add_dirs: &[PathBuf],
    scope: &fence::ReadScope,
) -> Result<Vec<String>, Refusal> {
    let mut args: Vec<String> = vec!["-p".into(), "--output-format".into(), "stream-json".into(), "--verbose".into()];
    args.extend(["--max-turns".into(), case.execution.max_turns.to_string()]);
    args.extend(["--permission-mode".into(), "dontAsk".into()]);
    args.extend(["--setting-sources".into(), "user".into()]);
    if skip_web_fetch_preflight() {
        let path = sandbox.config_dir.join("web-fetch-settings.json");
        replace_file(&path, br#"{"skipWebFetchPreflight":true}"#).map_err(|error| Refusal::plain(error.to_string()))?;
        args.push(format!("--settings={}", path.display()));
    }
    if let Some(model) = model_override.or(case.execution.model.as_deref()) {
        if !model.is_empty() {
            args.push(format!("--model={model}"));
        }
    }
    for dir in &case.plugin_dirs {
        args.extend(["--plugin-dir".into(), dir.to_string_lossy().into_owned()]);
    }
    let fenced = fence::with_real_paths(&dedup_paths(case.plugin_dirs_under_test.iter().cloned().chain([case.case_dir.clone()])));
    for path in std::iter::once(&sandbox.root).chain(fenced.iter()).chain(add_dirs.iter()) {
        fence::require_rule_safe(path, if *path == sandbox.root { "sandbox" } else { "plugin/case/add_dirs" })?;
    }
    let read_roots: Vec<PathBuf> =
        [sandbox.home.clone(), sandbox.tmp_dir.clone()].into_iter().chain(scope.read_roots.iter().cloned()).chain(add_dirs.iter().cloned()).collect();
    let mut allow = fence::scope_edit_grants(
        &fence::scope_read_grants(&fence::anchor_relative_rules(allowed, &sandbox.cwd), &read_roots, &scope.read_files),
        &[sandbox.cwd.clone(), sandbox.tmp_dir.clone()],
    );
    for dir in add_dirs {
        for tool in ["Read", "Glob", "Grep"] {
            allow.push(format!("{tool}({}/**)", fence::rule_path(dir)));
        }
    }
    let allow = dedup(allow);
    if !allow.is_empty() {
        args.push(format!("--allowed-tools={}", allow.join(",")));
    }
    let rp = fence::rule_path;
    let mut deny = vec![
        format!("Read({}/**)", rp(&sandbox.config_dir)),
        format!("Edit({}/**)", rp(&sandbox.config_dir)),
        format!("Read({}/**)", rp(&sandbox.out_dir)),
        format!("Edit({}/**)", rp(&sandbox.out_dir)),
    ];
    deny.extend(fenced.iter().map(|dir| format!("Edit({}/**)", rp(dir))));
    for name in fence::GIT_MARKERS {
        let path = sandbox.cwd.join(name);
        deny.push(format!("Edit({})", rp(&path)));
        deny.push(format!("Edit({}/**)", rp(&path)));
    }
    let publish = sandbox.cwd.join(PUBLISH_DIR);
    deny.push(format!("Edit({})", rp(&publish)));
    deny.push(format!("Edit({}/**)", rp(&publish)));
    deny.extend(scope.denies.iter().cloned());
    for path in &scope.deny_paths {
        deny.push(format!("Edit({})", rp(path)));
        deny.push(format!("Edit({}/**)", rp(path)));
    }
    if crate::terminal_io::platform() != "windows" {
        deny.push(fence::PROC_DENY.to_string());
    }
    deny.extend(fence::withheld_tools(allowed, disallowed));
    args.push(format!("--disallowed-tools={}", deny.join(",")));
    if let Some(history) = &case.context.history_file {
        args.extend(["--resume".into(), fence::case_file(case, history, "history_file")?.to_string_lossy().into_owned()]);
    }
    if let Some(prompt) = &case.execution.append_system_prompt {
        args.push(format!("--append-system-prompt={prompt}"));
    }
    if let Some(config) = mcp_config {
        args.push(format!("--mcp-config={}", config.display()));
    }
    Ok(args)
}

fn dedup(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|item| seen.insert(item.clone())).collect()
}

fn dedup_paths(items: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|item| seen.insert(item.clone())).collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ChildEnd {
    Ok,
    Error(String),
    Exit { code: String, stderr_tail: String },
}

const NO_STDERR: &str = "(no stderr)";
pub(crate) const SHELL_UNCONFINED: &str = "A shell tool (Bash or PowerShell) was granted but this machine cannot confine it (no sandbox backend on this platform, or it is not installed), so the run was refused rather than run unconfined \u{2014} drop the shell grant, or on Linux/macOS install the backend.";
const SANDBOX_REQUIRED: &str = "Sandbox required but unavailable";

fn prop<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|object| object.get(key))
}

fn content_blocks(line: &Value) -> Vec<Value> {
    prop(line, "message").and_then(|message| prop(message, "content")).and_then(Value::as_array).cloned().unwrap_or_default()
}

pub(crate) fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item.as_object().and_then(|object| object.get("text")) {
                Some(Value::String(text)) => text.clone(),
                Some(other) => js_string(other),
                None => String::new(),
            })
            .collect(),
        _ => String::new(),
    }
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Array(items) => items.iter().map(|item| if item.is_null() { String::new() } else { js_string(item) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

pub(crate) fn parse_trace(trace: Vec<Value>, timed_out: bool, end: &ChildEnd, trace_path: &str, shell_granted: bool, restored_cost_usd: f64) -> RunTrace {
    let mut calls: Vec<ToolCall> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut last_text = String::new();
    let (mut turns, mut cost, mut usage_cost, mut messages) = (0u64, 0.0f64, 0.0f64, 0u64);
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut result_error: Option<String> = None;
    let (mut saw_result, mut auth_failed, mut api_error) = (false, false, false);
    for line in &trace {
        let kind = prop(line, "type").and_then(Value::as_str).unwrap_or("");
        if kind == "assistant" {
            let message = prop(line, "message");
            let id = message.and_then(|m| prop(m, "id")).and_then(Value::as_str).map(str::to_string);
            if id.as_ref().is_none_or(|id| !seen_ids.contains(id)) {
                if let Some(id) = &id {
                    seen_ids.insert(id.clone());
                }
                messages += 1;
                if let (Some(model), Some(usage)) = (message.and_then(|m| prop(m, "model")).and_then(Value::as_str), message.and_then(|m| prop(m, "usage"))) {
                    if usage.is_object() {
                        if let Ok(usage) = serde_json::from_value::<crate::api::Usage>(usage.clone()) {
                            usage_cost += crate::api::cost_usd(model, &usage);
                        }
                    }
                }
            }
            if let Some(content) = message.and_then(|m| prop(m, "content")).and_then(Value::as_array) {
                let mut texts = Vec::new();
                for block in content {
                    match prop(block, "type").and_then(Value::as_str) {
                        Some("tool_use") => {
                            let input = prop(block, "input").cloned().unwrap_or(Value::Null);
                            let input_text = if prop(block, "input").is_some() { serde_json::to_string(&input).unwrap_or_default() } else { String::new() };
                            let id = prop(block, "id").and_then(Value::as_str).map(str::to_string);
                            calls.push(ToolCall {
                                name: prop(block, "name").map(js_string).unwrap_or_default(),
                                input,
                                input_text,
                                ..Default::default()
                            });
                            if let Some(id) = id {
                                by_id.insert(id, calls.len() - 1);
                            }
                        }
                        Some("text") => texts.push(prop(block, "text").map(js_string).unwrap_or_default()),
                        _ => {}
                    }
                }
                if !texts.is_empty() {
                    last_text = texts.join("\n");
                }
            }
        } else if kind == "user" {
            for block in content_blocks(line) {
                if prop(&block, "type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let Some(id) = prop(&block, "tool_use_id").and_then(Value::as_str) else { continue };
                if let Some(&at) = by_id.get(id) {
                    calls[at].output = Some(prop(&block, "content").map(result_text).unwrap_or_default());
                    calls[at].is_error = Some(prop(&block, "is_error") == Some(&Value::Bool(true)));
                }
            }
            for meta in prop(line, "tool_result_meta").and_then(Value::as_array).cloned().unwrap_or_default() {
                let Some(id) = prop(&meta, "id").and_then(Value::as_str) else { continue };
                let approval = prop(&meta, "permission_decision").and_then(|d| prop(d, "plugin_approval")).cloned();
                if let (Some(&at), Some(approval)) = (by_id.get(id), approval) {
                    calls[at].plugin_approval = Some(approval);
                }
            }
        } else if kind == "result" {
            turns = prop(line, "num_turns").and_then(Value::as_u64).unwrap_or(turns);
            if let Some(total) = prop(line, "total_cost_usd").and_then(Value::as_f64) {
                cost = (total - restored_cost_usd).max(0.0);
            }
            saw_result = true;
            let is_error = prop(line, "is_error") == Some(&Value::Bool(true));
            api_error = is_error && prop(line, "api_error_status").is_some_and(Value::is_number);
            for denial in prop(line, "permission_denials").and_then(Value::as_array).cloned().unwrap_or_default() {
                if let Some(at) = prop(&denial, "tool_use_id").and_then(Value::as_str).and_then(|id| by_id.get(id)) {
                    calls[*at].denied_by_child = true;
                }
            }
            if is_error {
                if let Some(Value::String(text)) = prop(line, "result") {
                    result_error = Some(text.clone());
                } else if let Some(errors) = prop(line, "errors").and_then(Value::as_array).filter(|errors| !errors.is_empty()) {
                    let texts: Vec<String> = errors.iter().map(js_string).collect();
                    result_error = Some(if shell_granted && texts.iter().any(|text| text.starts_with(SANDBOX_REQUIRED)) {
                        let strip = regex::Regex::new(r"\s*Set sandbox\.failIfUnavailable=false[^.]*\.?").expect("valid");
                        format!("{SHELL_UNCONFINED} {}", texts.iter().map(|text| strip.replace(text, "").into_owned()).collect::<Vec<_>>().join(" "))
                    } else {
                        texts.join(" ")
                    });
                }
            }
        }
        if kind == "assistant"
            && prop(line, "parent_tool_use_id").is_none_or(Value::is_null)
            && matches!(prop(line, "error").and_then(Value::as_str), Some("authentication_failed") | Some("oauth_org_not_allowed"))
        {
            auth_failed = true;
        }
    }
    let error = match end {
        ChildEnd::Ok => None,
        ChildEnd::Error(message) => Some(message.clone()),
        ChildEnd::Exit { code, stderr_tail } => Some(match &result_error {
            Some(result) => {
                let tail = if stderr_tail.is_empty() { String::new() } else { format!(" \u{b7} stderr: {stderr_tail}") };
                format!("exit {code}: {}{tail}", cut_noted(result, 2000))
            }
            None => format!("exit {code}: {}", if stderr_tail.is_empty() { NO_STDERR } else { stderr_tail }),
        }),
    };
    if !saw_result {
        cost = usage_cost;
        if turns == 0 {
            turns = messages;
        }
    }
    let artifact_publishes = artifact_publishes(&trace);
    RunTrace {
        trace,
        tool_calls: calls,
        artifact_publishes,
        last_assistant_text: last_text,
        num_turns: turns,
        cost_usd: cost,
        timed_out,
        killed_in_flight: timed_out,
        auth_rejected: saw_result.then_some(auth_failed && error.is_some()),
        error,
        ended_on_api_error: api_error,
        trace_path: trace_path.to_string(),
        ..Default::default()
    }
}

const STUB_URL_PREFIX: &str = "eval-stub://artifact/";
const MAX_STUB_PUBLISHES: usize = 256;
const MAX_STUB_MANIFEST: u64 = 2_097_152;
const MAX_STUB_COPY: u64 = 33_554_432;
const LATEST_DIR: &str = "latest";

fn artifact_slug_re() -> &'static regex::Regex {
    static SLUG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").expect("valid")
    });
    &SLUG
}

fn publish_calls(trace: &[Value]) -> HashMap<String, String> {
    let publish_tools: HashSet<String> = fence::artifact_server_tools(&fence::ARTIFACT_PUBLISH_TOOLS).into_iter().collect();
    let mut out = HashMap::new();
    for line in trace {
        for block in content_blocks(line) {
            if prop(&block, "type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let (Some(id), Some(name)) = (prop(&block, "id").and_then(Value::as_str), prop(&block, "name").and_then(Value::as_str)) else { continue };
            let action = prop(&block, "input").and_then(|input| prop(input, "action")).and_then(Value::as_str);
            let counts = if name == fence::ARTIFACT_TOOL { action.is_none_or(|action| action == "publish") } else { publish_tools.contains(name) };
            if counts {
                out.insert(id.to_string(), name.to_string());
            }
        }
    }
    out
}

fn publish_results(trace: &[Value]) -> Vec<(&Value, String)> {
    let calls = publish_calls(trace);
    if calls.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for line in trace {
        if prop(line, "type").and_then(Value::as_str) != Some("user") {
            continue;
        }
        for block in content_blocks(line) {
            if prop(&block, "type").and_then(Value::as_str) != Some("tool_result") || prop(&block, "is_error") == Some(&Value::Bool(true)) {
                continue;
            }
            if let Some(tool) = prop(&block, "tool_use_id").and_then(Value::as_str).and_then(|id| calls.get(id)) {
                out.push((line, tool.clone()));
            }
        }
    }
    out
}

fn published_url(message: &Value) -> Option<String> {
    let result = prop(message, "tool_use_result")?;
    let text = match result {
        Value::Object(object) => return object.get("url").and_then(Value::as_str).map(str::to_string),
        Value::String(text) => text.clone(),
        Value::Array(items) => items.first().and_then(|item| prop(item, "text")).and_then(Value::as_str)?.to_string(),
        _ => return None,
    };
    serde_json::from_str::<Value>(&text).ok().and_then(|parsed| prop(&parsed, "url").and_then(Value::as_str).map(str::to_string))
}

fn artifact_url(url: &str) -> Option<(String, &'static str)> {
    let page = regex::Regex::new(
        r"^https://(?:[a-z0-9-]+\.)?claude\.ai/(?:artifact|code/(?:artifact|frame))/(?:[A-Za-z0-9_-]*-)?([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})(?:[/?#]|$)",
    )
    .expect("valid");
    if let Some(found) = page.captures(url) {
        return Some((found[1].to_string(), "prod"));
    }
    let frame = regex::Regex::new(r"^https://([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.frame\.(staging\.)?claudeusercontent\.com(?:[/?#]|$)").expect("valid");
    frame.captures(url).map(|found| (found[1].to_string(), if found.get(2).is_some() { "staging" } else { "prod" }))
}

fn stub_slug(url: &str) -> Option<String> {
    let rest = url.strip_prefix(STUB_URL_PREFIX)?;
    let slug: String = rest.chars().take_while(|ch| !matches!(ch, '/' | '?' | '#')).collect();
    artifact_slug_re().is_match(&slug).then_some(slug)
}

fn artifact_publishes(trace: &[Value]) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (message, tool) in publish_results(trace) {
        if tool != fence::ARTIFACT_TOOL {
            continue;
        }
        let Some(url) = published_url(message) else { continue };
        let Some((slug, env)) = artifact_url(&url) else { continue };
        if seen.insert(slug.clone()) {
            out.push(json!({ "url": url, "slug": slug, "env": env }));
        }
    }
    out
}

fn corroborated_stub_slugs(trace: &[Value]) -> HashSet<String> {
    publish_results(trace).into_iter().filter_map(|(message, _)| published_url(message)).filter_map(|url| stub_slug(&url)).collect()
}

fn read_plain_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || link_count(&meta) != 1 || meta.len() > limit {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn index_stub_publishes(dir: &Path, corroborated: &HashSet<String>) -> Result<Vec<Value>, Refusal> {
    let names: Vec<String> = match fs::symlink_metadata(dir) {
        Ok(meta) if !meta.is_dir() => {
            return Err(Refusal::new("the stub publish directory is not a real directory", "eval: stub publish dir not a directory"))
        }
        Ok(_) => fs::read_dir(dir)
            .map_err(|error| unreadable_stub_dir(dir, &error))?
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(error) => return Err(unreadable_stub_dir(dir, &error)),
    };
    let names: Vec<String> = names.into_iter().filter(|name| artifact_slug_re().is_match(name) && corroborated.contains(name)).collect();
    if names.len() < corroborated.len() {
        return Err(Refusal::new(
            format!("a corroborated artifact publish is missing from the staging directory ({} of {})", corroborated.len() - names.len(), corroborated.len()),
            "eval: stub publish payload missing",
        ));
    }
    if names.len() > MAX_STUB_PUBLISHES {
        return Err(Refusal::new(
            format!("the run made more artifact publishes ({}) than the harness indexes ({MAX_STUB_PUBLISHES})", names.len()),
            "eval: too many stub publishes",
        ));
    }
    let mut records = Vec::new();
    for slug in names {
        let payload = dir.join(&slug);
        let manifest = payload.join("manifest.json");
        let unreadable = || {
            Refusal::new(
                format!("a corroborated artifact publish's payload is not a real directory holding a regular manifest (or is over {MAX_STUB_MANIFEST} bytes)"),
                "eval: stub publish manifest unreadable",
            )
        };
        let shaped = fs::metadata(&payload).is_ok_and(|meta| meta.is_dir()) && fs::metadata(&manifest).is_ok_and(|meta| meta.is_file());
        if !shaped {
            return Err(unreadable());
        }
        let bytes = read_plain_file(&manifest, MAX_STUB_MANIFEST).ok_or_else(unreadable)?;
        let invalid = || {
            Refusal::new(
                "a corroborated artifact publish's manifest is corrupt, or does not name its own slug and stub URL",
                "eval: stub publish manifest invalid",
            )
        };
        let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let (Some(url), Some(own)) = (prop(&parsed, "url").and_then(Value::as_str), prop(&parsed, "slug").and_then(Value::as_str)) else { return Err(invalid()) };
        let at = match prop(&parsed, "publishedAtMs") {
            None => 0.0,
            Some(value) => value.as_f64().ok_or_else(invalid)?,
        };
        if own != slug || url != format!("{STUB_URL_PREFIX}{slug}") {
            return Err(invalid());
        }
        records.push((at, json!({ "url": url, "slug": own, "env": "stub", "payloadDir": payload.to_string_lossy() })));
    }
    records.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    Ok(records.into_iter().map(|(_, record)| record).collect())
}

fn unreadable_stub_dir(dir: &Path, error: &io::Error) -> Refusal {
    debug_log(&format!("eval: cannot read stub publish dir {}: {error}", dir.display()));
    Refusal::new(
        format!("the stub publish directory could not be read ({})", super::errno_code(error).unwrap_or_else(|| "unknown error".into())),
        "eval: stub publish dir unreadable",
    )
}

fn write_publish_index(dir: &Path, records: &[Value]) -> io::Result<()> {
    match fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let index = dir.join("publishes.json");
    let latest = dir.join(LATEST_DIR);
    super::trust::restore_owner_access(&latest, true);
    let _ = fs::remove_dir_all(&latest);
    let _ = fs::remove_file(&latest);
    if records.is_empty() {
        let _ = fs::remove_file(&index);
        return Ok(());
    }
    replace_file(&index, serde_json::to_string_pretty(records).unwrap_or_default().as_bytes())?;
    if let Some(last) = records.last().filter(|record| prop(record, "env").and_then(Value::as_str) == Some("stub")) {
        fs::create_dir_all(&latest)?;
        let payload = PathBuf::from(prop(last, "payloadDir").and_then(Value::as_str).unwrap_or(""));
        for name in ["index.html", "manifest.json"] {
            if let Some(bytes) = read_plain_file(&payload.join(name), MAX_STUB_COPY) {
                replace_file(&latest.join(name), &bytes)?;
            }
        }
    }
    Ok(())
}

fn fold_stub_publishes(sandbox: &Sandbox, corroborated: &HashSet<String>) -> Result<Vec<Value>, Refusal> {
    let dir = sandbox.stub_publish_dir();
    let before = match fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound && corroborated.is_empty() => return Ok(Vec::new()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Refusal::new(
                format!(
                    "the run's artifact-publish staging directory is gone although the run published ({} corroborated) \u{2014} its publishes cannot be vouched for",
                    corroborated.len()
                ),
                "eval: stub publish staging dir missing",
            ))
        }
        Err(error) => {
            debug_log(&format!("eval: cannot examine {}: {error}", dir.display()));
            return Err(Refusal::new(
                format!(
                    "the run's artifact-publish staging directory could not be examined ({})",
                    super::errno_code(&error).unwrap_or_else(|| "unknown error".into())
                ),
                "eval: stub publish staging dir unreadable",
            ));
        }
    };
    let discard = |dir: &Path| {
        super::trust::restore_owner_access(dir, true);
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_file(dir);
    };
    if !before.is_dir() {
        discard(&dir);
        return Err(Refusal::new(
            "the run's artifact-publish staging directory was replaced by something that is not a directory, so its publishes (and their absence) cannot be trusted \u{2014} discarded, and the run is an error",
            "eval: stub publish staging dir replaced",
        ));
    }
    let indexed = (|| -> Result<Vec<Value>, Refusal> {
        let records = index_stub_publishes(&dir, corroborated)?;
        let kept: HashSet<String> = records
            .iter()
            .filter(|record| prop(record, "env").and_then(Value::as_str) == Some("stub"))
            .filter_map(|record| prop(record, "payloadDir").and_then(Value::as_str))
            .map(|payload| Path::new(payload).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default())
            .collect();
        let after = fs::symlink_metadata(&dir).map_err(|error| Refusal::plain(error.to_string()))?;
        if !after.is_dir() || same_file_id(&after) != same_file_id(&before) {
            return Err(Refusal::new(
                "the run's artifact-publish staging directory changed while it was being indexed",
                "eval: stub publish staging dir changed",
            ));
        }
        for entry in fs::read_dir(&dir).map_err(|error| Refusal::plain(error.to_string()))?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !kept.contains(&name) {
                let path = entry.path();
                let _ = fs::remove_dir_all(&path);
                let _ = fs::remove_file(&path);
            }
        }
        write_publish_index(&dir, &records).map_err(|error| Refusal::plain(error.to_string()))?;
        Ok(records)
    })();
    indexed.map_err(|error| {
        discard(&dir);
        debug_log(&format!("eval: stub publish index failed: {}", error.message));
        let why = if error.is_refusal() { error.message.clone() } else { error.code.clone().unwrap_or_else(|| "unexpected error".into()) };
        Refusal::new(
            format!("the run's artifact publishes could not be indexed ({why}), so they were discarded and the run is an error"),
            "eval: stub publish index failed",
        )
    })
}

#[derive(Clone, Debug)]
struct PolicyPlugin {
    name: String,
    marketplace: String,
    enabled: bool,
}

fn policy_plugins(enabled: Option<&Value>) -> Option<Vec<PolicyPlugin>> {
    let map = enabled?.as_object()?;
    let mut out = Vec::new();
    for (key, value) in map {
        let Some(enabled) = value.as_bool() else { continue };
        if !key.contains('@') {
            continue;
        }
        let at = key.rfind('@').unwrap_or(0);
        let (name, marketplace) = (&key[..at], &key[at + 1..]);
        if !name.is_empty() {
            out.push(PolicyPlugin { name: name.to_string(), marketplace: marketplace.to_string(), enabled });
        }
    }
    (!out.is_empty()).then_some(out)
}

enum Lock {
    Unmatched,
    Locked(PolicyPlugin),
    Admitted,
}

fn lock_outcome(list: Option<&[PolicyPlugin]>, name: &str, marketplace: Option<&str>) -> Lock {
    let Some(list) = list else { return Lock::Unmatched };
    let key = name.to_lowercase();
    let matching: Vec<&PolicyPlugin> = list.iter().filter(|entry| entry.name.to_lowercase() == key).collect();
    let Some(first) = matching.first() else { return Lock::Unmatched };
    if let Some(off) = matching.iter().find(|entry| !entry.enabled) {
        return Lock::Locked((*off).clone());
    }
    if let Some(marketplace) = marketplace {
        if matching.iter().any(|entry| !entry.marketplace.is_empty() && entry.marketplace.to_lowercase() == marketplace.to_lowercase()) {
            return Lock::Admitted;
        }
    }
    Lock::Locked((*first).clone())
}

fn policy_docs() -> Vec<Value> {
    let mut docs: Vec<Value> = crate::managed_settings::resolve().map(Value::Object).into_iter().collect();
    docs.extend(crate::managed_settings::all_tiers().into_iter().map(Value::Object));
    docs
}

fn policy_plugin_lists() -> Vec<Option<Vec<PolicyPlugin>>> {
    let policy = crate::managed_settings::resolve().map(Value::Object);
    let mut out = vec![policy_plugins(policy.as_ref().and_then(|doc| doc.get("enabledPlugins")))];
    for tier in crate::managed_settings::all_tiers() {
        let doc = Value::Object(tier);
        out.push(policy_plugins(Some(doc.get("enabledPlugins").cloned().unwrap_or(json!({}))).as_ref()));
    }
    out
}

fn policy_sets_plugin_dirs() -> bool {
    policy_docs().iter().any(|doc| {
        doc.get("env").and_then(Value::as_object).is_some_and(|env| env.keys().any(|key| key.to_uppercase() == "CLAUDE_CODE_PLUGIN_DIRS"))
    })
}

fn managed_lock_failure(init: &Value, case: &Case, may_be_case_plugin: &dyn Fn(&str) -> bool, is_managed: &dyn Fn(&str) -> bool) -> Option<String> {
    if prop(init, "type").and_then(Value::as_str) != Some("system") || prop(init, "subtype").and_then(Value::as_str) != Some("init") {
        return None;
    }
    let plugins = prop(init, "plugins").and_then(Value::as_array).cloned().unwrap_or_default();
    let loaded = |dir: &Path| plugins.iter().any(|plugin| prop(plugin, "path").and_then(Value::as_str) == Some(&*dir.to_string_lossy()));
    if !case.plugin_dirs.iter().any(|dir| !loaded(dir)) {
        return None;
    }
    let name_of = |id: &str| id.rfind('@').map_or(id, |at| &id[..at]).to_string();
    let inline_case = |entry: &Value| {
        let id = prop(entry, "plugin").and_then(Value::as_str).unwrap_or("");
        id.rfind('@').map(|at| &id[at + 1..]) == Some("inline") && may_be_case_plugin(&name_of(id))
    };
    let errors: Vec<Value> = prop(init, "plugin_errors").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().filter(|e| inline_case(e)).collect();
    let display = |name: &str| quote_name_display(name);
    if let Some(lock) = errors.iter().find_map(|error| prop(error, "managed_lock")) {
        let name = prop(lock, "name").and_then(Value::as_str).unwrap_or("");
        return Some(if prop(lock, "plugin_enabled") == Some(&Value::Bool(true)) {
            format!("enabledPlugins in managed settings requires {}, so the local copy of it did not load. Evaluate a copy with a different plugin name", display(name))
        } else {
            format!("enabledPlugins in managed settings turns off {}, so the local copy of it did not load", display(name))
        });
    }
    let shadowed = prop(init, "plugin_warnings").and_then(Value::as_array).and_then(|warnings| {
        warnings
            .iter()
            .find(|warning| {
                prop(warning, "type").and_then(Value::as_str) == Some("synced-plugin-shadowed") && inline_case(warning) && {
                    let name = name_of(prop(warning, "plugin").and_then(Value::as_str).unwrap_or(""));
                    !plugins.iter().any(|plugin| {
                        prop(plugin, "name").and_then(Value::as_str) == Some(name.as_str())
                            && case.plugin_dirs.iter().any(|dir| prop(plugin, "path").and_then(Value::as_str) == Some(&*dir.to_string_lossy()))
                    })
                }
            })
            .cloned()
    });
    if let Some(warning) = shadowed {
        let name = name_of(prop(&warning, "plugin").and_then(Value::as_str).unwrap_or(""));
        return Some(format!(
            "enabledPlugins in managed settings requires {}, and your organization's copy loaded instead of the local one. Evaluate a copy with a different plugin name",
            display(&name)
        ));
    }
    errors
        .iter()
        .filter(|error| {
            prop(error, "type").and_then(Value::as_str) == Some("generic-error")
                && !plugins.iter().any(|plugin| prop(plugin, "source") == prop(error, "plugin"))
        })
        .map(|error| name_of(prop(error, "plugin").and_then(Value::as_str).unwrap_or("")))
        .find(|name| is_managed(name))
        .map(|name| {
            format!("enabledPlugins in managed settings requires {}, so the local copy of it did not load. Evaluate a copy with a different plugin name", display(&name))
        })
}

fn quote_name_display(name: &str) -> String {
    super::quote_name(name)
}

fn restored_cost(history: &Path) -> f64 {
    let Ok(text) = fs::read_to_string(history) else { return 0.0 };
    text.lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|line| prop(&line, "costState").and_then(|state| prop(state, "totalCostUSD")).and_then(Value::as_f64))
        .unwrap_or(0.0)
}

pub(crate) struct LaunchRequest<'a> {
    pub(crate) case: &'a Case,
    pub(crate) plugins_under_test: &'a [super::discover::PluginIdentity],
    pub(crate) sandbox: &'a Sandbox,
    pub(crate) allowed_tools: &'a [String],
    pub(crate) disallowed_tools: &'a [String],
    pub(crate) operator_allowed_tools: &'a [String],
    pub(crate) model_override: Option<&'a str>,
    pub(crate) artifact_publish_granted: bool,
    pub(crate) growthbook_overrides: &'a Map<String, Value>,
    pub(crate) verbose: bool,
    pub(crate) mocks: Option<&'a mocks::wiring::RunMocks>,
    pub(crate) interrupt: &'a AtomicBool,
    pub(crate) credential: Option<&'a super::credentials::Credential>,
    pub(crate) runner: &'a dyn ChildRunner,
    pub(crate) self_command: &'a [String],
    pub(crate) git_preflight: &'a (dyn Fn(&BTreeMap<String, String>) -> Result<(), Refusal> + Send + Sync),
}

pub(crate) fn launch_child(request: &LaunchRequest) -> Result<RunTrace, Refusal> {
    let case = request.case;
    let sandbox = request.sandbox;
    let trace_path = sandbox.out_dir.join("trace.jsonl");
    let add_dirs = fence::add_dirs(case)?;
    let scope = fence::read_scope(case, &add_dirs)?;
    let args = child_args(
        case,
        sandbox,
        request.allowed_tools,
        request.disallowed_tools,
        request.model_override,
        request.mocks.map(|mocks| mocks.config_path.as_path()),
        &add_dirs,
        &scope,
    )?;
    let mut env = super::env::child_env(
        &case.name,
        &case.execution.env,
        sandbox,
        request.artifact_publish_granted,
        (!request.growthbook_overrides.is_empty()).then_some(request.growthbook_overrides),
        request.mocks.is_some(),
    )
    .map_err(Refusal::plain)?;
    if let Some(mocks) = request.mocks {
        env.insert("CLAUDE_CODE_EVAL_MOCKED_TOOLS".into(), mocks.mocked_tools.join(","));
    }
    (request.git_preflight)(&env)?;
    super::env::place_policy_snapshot(sandbox)?;
    let lists = policy_plugin_lists();
    let is_managed = |name: &str| lists.iter().any(|list| matches!(lock_outcome(list.as_deref(), name, None), Lock::Locked(_)));
    let dirs_pinned = policy_sets_plugin_dirs();
    let may_be_case_plugin = |name: &str| {
        !dirs_pinned
            || request
                .plugins_under_test
                .iter()
                .any(|plugin| case.plugin_dirs.contains(&plugin.path) && plugin.name.to_lowercase() == name.to_lowercase())
    };
    let standalone_plugin_mock = request.mocks.is_some_and(|mocks| {
        mocks.servers.iter().any(|server| server.kind == mocks::wiring::ServerKind::Standalone && server.segment.starts_with("plugin_"))
    });
    if !standalone_plugin_mock && request.plugins_under_test.iter().any(|plugin| is_managed(&plugin.name)) {
        env.insert("CLAUDE_CODE_EVAL_AWAIT_SETTINGS".into(), "1".into());
    }
    let case_plugins: Vec<&super::discover::PluginIdentity> =
        if standalone_plugin_mock { Vec::new() } else { request.plugins_under_test.iter().filter(|plugin| case.plugin_dirs.contains(&plugin.path)).collect() };
    let mut attribution = Map::new();
    for plugin in &case_plugins {
        let locked = lists.iter().find(|list| matches!(lock_outcome(list.as_deref(), &plugin.name, None), Lock::Locked(_)));
        let admitted = locked.and_then(|list| {
            list.as_ref()?.iter().find(|entry| {
                !entry.marketplace.is_empty() && matches!(lock_outcome(list.as_deref(), &plugin.name, Some(&entry.marketplace)), Lock::Admitted)
            })
        });
        let unique = case_plugins.iter().filter(|other| other.name.to_lowercase() == plugin.name.to_lowercase()).count() == 1;
        if let (Some(entry), true) = (admitted, unique) {
            attribution.insert(plugin.path.to_string_lossy().into_owned(), json!({ "marketplace_name": entry.marketplace }));
        }
    }
    if !attribution.is_empty() {
        env.insert("CLAUDE_CODE_PLUGIN_ATTRIBUTION".into(), Value::Object(attribution).to_string());
    }
    let restored = match &case.context.history_file {
        Some(history) => restored_cost(&fence::case_file(case, history, "history_file")?),
        None => 0.0,
    };
    let handoff = match request.credential {
        Some(credential) => Some(super::env::credential_handoff(credential).map_err(Refusal::plain)?),
        None => None,
    };
    let result = run_child(request, &args, env, &trace_path, handoff.as_ref(), restored, &add_dirs, &scope, &is_managed, &may_be_case_plugin);
    if let Some(dir) = handoff.as_ref().and_then(|handoff| handoff.cleanup_dir.as_ref()) {
        let _ = fs::remove_dir_all(dir);
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn run_child(
    request: &LaunchRequest,
    args: &[String],
    mut env: BTreeMap<String, String>,
    trace_path: &Path,
    handoff: Option<&super::env::Handoff>,
    restored_cost_usd: f64,
    add_dirs: &[PathBuf],
    scope: &fence::ReadScope,
    is_managed: &dyn Fn(&str) -> bool,
    may_be_case_plugin: &dyn Fn(&str) -> bool,
) -> Result<RunTrace, Refusal> {
    let case = request.case;
    let sandbox = request.sandbox;
    super::env::apply_credential(&mut env, handoff, request.credential);
    super::env::link_sso_caches(sandbox, &env);
    let mut home_dirs: Vec<PathBuf> = vec![sandbox.home.join(".config").join("git"), sandbox.home.join(".config").join("glab-cli"), sandbox.home.join(".local").join("lib")];
    home_dirs.extend(super::env::SSO_CACHE_DIRS.iter().map(|dir| sandbox.home.join(dir)));
    for dir in home_dirs {
        fs::create_dir_all(&dir).map_err(|error| Refusal::plain(error.to_string()))?;
    }
    fence::write_shell_sandbox_settings(sandbox, request.allowed_tools, request.operator_allowed_tools, case, &mut env, None, Some((add_dirs, scope)))?;
    let program = request.self_command.first().cloned().unwrap_or_else(|| {
        std::env::current_exe().map(|path| path.to_string_lossy().into_owned()).unwrap_or_else(|_| "claude".into())
    });
    let mut full_args: Vec<String> = request.self_command.iter().skip(1).cloned().collect();
    full_args.extend(args.iter().cloned());
    let fd3 = match (request.credential, handoff) {
        (Some(credential), Some(handoff)) if handoff.via_fd => Some(credential.secret().to_string()),
        _ => None,
    };
    let spec = ChildSpec { program, args: full_args, cwd: sandbox.cwd.clone(), env, stdin: case.execution.prompt.clone(), fd3 };
    let shell_granted = fence::SHELL_TOOLS.iter().any(|shell| fence::names_tool(request.allowed_tools, shell));
    let timeout = Duration::from_secs(u64::from(case.execution.timeout_seconds));
    let mut watcher = request.mocks.map(mocks::monitor::Watcher::new);

    let mut trace: Vec<Value> = Vec::new();
    let mut pending = String::new();
    let mut stdout_bytes = 0usize;
    let mut stderr = String::new();
    let (mut timed_out, mut oversize, mut interrupted) = (false, false, false);
    let mut stop: Option<mocks::monitor::Stop> = None;
    let mut managed_lock: Option<String> = None;
    let end: ChildEnd;
    match request.runner.launch(&spec) {
        Err(error) => end = ChildEnd::Error(error.to_string()),
        Ok(mut child) => {
            let started = Instant::now();
            let mut killed = false;
            loop {
                if !killed {
                    if request.interrupt.load(Ordering::SeqCst) {
                        interrupted = true;
                        killed = true;
                        child.kill();
                    } else if started.elapsed() >= timeout {
                        timed_out = true;
                        killed = true;
                        child.kill();
                    }
                }
                match child.next_event(Duration::from_millis(50)) {
                    ChildEvent::Idle => continue,
                    ChildEvent::Stderr(text) => {
                        if stderr.len() < 65536 {
                            stderr.push_str(&text);
                        }
                    }
                    ChildEvent::Stdout(text) => {
                        stdout_bytes += text.len();
                        if stdout_bytes > STDOUT_LIMIT {
                            if !oversize {
                                oversize = true;
                                killed = true;
                                child.kill();
                            }
                            continue;
                        }
                        pending.push_str(&text);
                        while let Some(at) = pending.find('\n') {
                            let line = pending[..at].trim().to_string();
                            pending.drain(..=at);
                            if line.is_empty() {
                                continue;
                            }
                            let Ok(parsed) = serde_json::from_str::<Value>(&line) else { continue };
                            if request.verbose {
                                debug_log(&format!("eval trace: {}", prop(&parsed, "type").map(js_string).unwrap_or_else(|| "undefined".into())));
                            }
                            if managed_lock.is_none() {
                                if let Some(failure) = managed_lock_failure(&parsed, case, may_be_case_plugin, is_managed) {
                                    managed_lock = Some(failure);
                                    killed = true;
                                    child.kill();
                                }
                            }
                            if stop.is_none() {
                                if let Some(found) = watcher.as_mut().and_then(|watcher| watcher.observe(&parsed)) {
                                    stop = Some(found);
                                    killed = true;
                                    child.kill();
                                }
                            }
                            trace.push(parsed);
                        }
                    }
                    ChildEvent::Failed(message) => {
                        end = ChildEnd::Error(message);
                        break;
                    }
                    ChildEvent::Exit { code, signal } => {
                        end = if interrupted {
                            ChildEnd::Error("interrupted".into())
                        } else if oversize {
                            ChildEnd::Error(format!("subprocess stdout exceeded {STDOUT_LIMIT} bytes \u{2014} killed"))
                        } else if let Some(stop) = &stop {
                            ChildEnd::Error(stop.message.clone())
                        } else if timed_out {
                            ChildEnd::Error(format!("timed out after {}s", case.execution.timeout_seconds))
                        } else if code == Some(0) {
                            ChildEnd::Ok
                        } else {
                            let code = code.map(|code| code.to_string()).unwrap_or_else(|| format!("signal {}", signal.unwrap_or_else(|| "unknown".into())));
                            ChildEnd::Exit { code, stderr_tail: last_units(&stderr, 2000) }
                        };
                        child.kill();
                        break;
                    }
                }
            }
        }
    }
    let mut run = parse_trace(trace, timed_out, &end, &trace_path.to_string_lossy(), shell_granted, restored_cost_usd);
    run.killed_in_flight = timed_out || interrupted || oversize;
    run.managed_lock_failure = managed_lock;
    let lines: Vec<String> = run.trace.iter().map(|line| line.to_string()).collect();
    let _ = fs::write(trace_path, lines.join("\n"));
    if let Some(mocks) = request.mocks {
        {
            let log = mocks::monitor::read_call_log(&mocks.call_log_path, &mocks.nonce);
                run.mock_calls = log.records.iter().map(|record| record.to_json(&mocks.nonce)).collect();
                mocks::monitor::tag_calls(&mut run.tool_calls, mocks);
                let stopped_or_killed = stop.is_some() || run.killed_in_flight;
                let provoke = if stop.is_some() || interrupted {
                    Some(mocks::monitor::Provoke::Unprovokable)
                } else if run.killed_in_flight {
                    Some(mocks::monitor::Provoke::Provokable)
                } else {
                    None
                };
                let unserved = mocks::monitor::unserved_check(&run.tool_calls, if log.truncated { None } else { Some(&log.records) }, mocks, provoke);
                if stop.is_none() {
                    if let Some(message) = unserved {
                        let message = match (&run.error, stopped_or_killed) {
                            (Some(error), true) => format!(
                                "{error} \u{b7} {message} (the child was killed before it reported which calls it refused itself; a call its own hook blocked is counted as unserved)"
                            ),
                            _ => message,
                        };
                        stop = Some(mocks::monitor::Stop { kind: mocks::monitor::StopKind::Integrity, message, abort: None });
                    }
                }
                match &stop {
                    Some(found) if found.kind != mocks::monitor::StopKind::Abort => {
                        let message = if found.kind == mocks::monitor::StopKind::Registration && !stderr.is_empty() {
                            format!("{} \u{b7} child stderr: {}", found.message, last_units(&stderr, 1000))
                        } else {
                            found.message.clone()
                        };
                        let api = if run.ended_on_api_error { run.error.clone() } else { None };
                        run.error = Some(match api {
                            Some(api) if !message.starts_with(&api) => format!("{api} \u{b7} {message}"),
                            _ => message,
                        });
                        run.mock_setup_failure = Some(found.kind.as_str().to_string());
                    }
                    Some(found) => {
                        run.aborted = Some(match &found.abort {
                            Some(abort) => graders::Aborted { server: abort.server.clone(), tool: abort.tool.clone(), reason: abort.reason.clone() },
                            None => graders::Aborted { server: "?".into(), tool: "?".into(), reason: found.message.clone() },
                        });
                        run.error = None;
                    }
                    None => {}
                }
                run.mock_tally = if mocks.mocked_tools.is_empty() {
                    None
                } else {
                    let tally = mocks::monitor::tally(&run.tool_calls, mocks);
                    Some(json!({
                        "total": tally.total,
                        "errors": tally.errors,
                        "unmocked": tally.unmocked.iter().map(|(tool, count)| json!({ "tool": tool, "count": count })).collect::<Vec<_>>(),
                    }))
                };
            }
        }
    if request.artifact_publish_granted {
        let init = run.trace.iter().find(|line| {
            prop(line, "type").and_then(Value::as_str) == Some("system") && prop(line, "subtype").and_then(Value::as_str) == Some("init")
        });
        let publish_tool = fence::artifact_server_tools(&fence::ARTIFACT_PUBLISH_TOOLS)[0].clone();
        if let Some(init) = init {
            let offered = prop(init, "tools").and_then(Value::as_array).is_some_and(|tools| tools.iter().any(|tool| tool.as_str() == Some(publish_tool.as_str())));
            if !offered {
                let error = Refusal::new(
                    format!("the run was granted artifact publishing but the child was not offered {publish_tool}, so the local Artifacts server did not attach: its grader counts would read 0"),
                    "eval: artifacts stand-in not offered",
                );
                debug_log(&format!("eval: folding stub publishes failed: {}", error.message));
                return Err(error);
            }
        }
        let corroborated = corroborated_stub_slugs(&run.trace);
        match fold_stub_publishes(sandbox, &corroborated) {
            Ok(records) => run.artifact_publishes.extend(records),
            Err(error) => {
                debug_log(&format!("eval: folding stub publishes failed: {}", error.message));
                return Err(error);
            }
        }
    }
    Ok(run)
}

pub(crate) fn run_scaffold(script: &Path, sandbox: &Sandbox, interrupt: &AtomicBool) -> (i32, String) {
    use std::process::Stdio;
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    env.insert("PATH".into(), crate::runtime_env::var("PATH").unwrap_or_default());
    let home = sandbox.home.to_string_lossy().into_owned();
    let tmp = sandbox.tmp_dir.to_string_lossy().into_owned();
    for (key, value) in [
        ("HOME", home.as_str()),
        ("USERPROFILE", home.as_str()),
        ("TMPDIR", tmp.as_str()),
        ("TMP", tmp.as_str()),
        ("TEMP", tmp.as_str()),
        ("TERM", "dumb"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("USER_TYPE", "external"),
        ("NODE_ENV", "production"),
    ] {
        env.insert(key.into(), value.into());
    }
    for (key, value) in super::env::git_env_config() {
        env.insert(key, value);
    }
    let mut command = crate::platform::command("bash");
    command.arg(script).current_dir(&sandbox.cwd).env_clear().envs(&env).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return (127, error.to_string()),
    };
    let stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut collected = String::new();
        if let Some(mut stderr) = stderr {
            let mut buf = [0u8; 8192];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if collected.len() < 16384 {
                            collected.push_str(&String::from_utf8_lossy(&buf[..read]));
                        }
                    }
                }
            }
        }
        collected
    });
    let started = Instant::now();
    let status = loop {
        if interrupt.load(Ordering::SeqCst) || started.elapsed() >= Duration::from_secs(120) {
            let _ = child.kill();
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break None,
        }
    };
    let stderr = reader.join().unwrap_or_default();
    let code = status.and_then(|status| status.code()).unwrap_or(-1);
    (code, stderr)
}

struct SuiteState {
    spent: f64,
    partial_reason: Option<PartialReason>,
    auth_backstop_armed: bool,
    cost_ceiling_announced: bool,
    harness_failures: usize,
}

#[derive(Clone)]
struct ArmPlan {
    arm: Arm,
    case: Case,
    allowed: Vec<String>,
}

struct CasePlan {
    case: Case,
    runs: u32,
    grant: Grant,
    mock_servers: Vec<mocks::wiring::MockServer>,
    mock_notes: Vec<String>,
    arms: Vec<ArmPlan>,
    results: Vec<(Arm, Vec<Option<RunResult>>)>,
    landed: usize,
    finalized: bool,
    case_index: usize,
}

#[derive(Clone)]
struct Grant {
    granted: bool,
    seeded_flags: Map<String, Value>,
}

pub(crate) fn arms_for(case: &Case, ablation: Ablation, auto: bool) -> Vec<Arm> {
    if ablation != Ablation::WithWithout || case.plugin_dirs.is_empty() {
        return vec![Arm::With];
    }
    if auto && case.context.history_file.is_some() {
        return vec![Arm::With];
    }
    vec![Arm::With, Arm::Without]
}

pub(crate) fn disallowed_for(case: &Case, opts: &SuiteOptions) -> Vec<String> {
    let mut out = fence::parse_disallowed(case.execution.disallowed_tools.as_deref().unwrap_or(&[])).tools;
    out.extend(opts.disallow_tools.iter().cloned());
    dedup(out)
}

pub(crate) fn publish_granted(case: &Case, opts: &SuiteOptions) -> bool {
    opts.artifact_publish.unwrap_or_else(|| env_truthy("CLAUDE_CODE_EVAL_ALLOW_ARTIFACT_PUBLISH")) && case.execution.artifact_publish == Some(true)
}

fn flag_overrides(case: &Case, opts: &SuiteOptions) -> (Vec<(String, Value)>, Map<String, Value>, Vec<String>) {
    let declared: Vec<(String, Value)> = case
        .execution
        .growthbook_overrides
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|(key, value)| {
            let value = match value {
                OverrideValue::Bool(flag) => Value::Bool(flag),
                OverrideValue::String(text) => Value::String(text),
                OverrideValue::Number(number) => serde_json::Number::from_f64(number).map(Value::Number).unwrap_or(Value::Null),
                OverrideValue::Null => Value::Null,
            };
            (key, value)
        })
        .collect();
    let allowed: HashSet<String> = match &opts.allow_flag_overrides {
        Some(list) => list.iter().cloned().collect(),
        None => crate::runtime_env::var("CLAUDE_CODE_EVAL_ALLOW_FLAG_OVERRIDES")
            .unwrap_or_default()
            .split(',')
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect(),
    };
    let mut seeded = Map::new();
    let mut dropped = Vec::new();
    for (key, value) in &declared {
        if allowed.contains(key) {
            seeded.insert(key.clone(), value.clone());
        } else {
            dropped.push(key.clone());
        }
    }
    (declared, seeded, dropped)
}

fn case_dir_label(root: &Path, case: &Case) -> String {
    let rel = super::target::relative(root, &case.case_dir).to_string_lossy().into_owned();
    if rel.is_empty() { ".".into() } else { rel }
}

fn hook_approvals(calls: &[ToolCall]) -> Option<HookApprovals> {
    let pick = |what: &str| -> Vec<String> {
        calls.iter().filter(|call| call.plugin_approval.as_ref().and_then(Value::as_str) == Some(what)).map(|call| one_line(&call.name)).collect()
    };
    let (approved, refused) = (pick("applied"), pick("refused"));
    (approved.len() + refused.len() > 0).then_some(HookApprovals { approved, refused })
}

fn failed_run(error: String, cost_usd: f64) -> RunResult {
    RunResult { score: 0.0, turns: 0, cost_usd, judge_cost_usd: 0.0, graders: Vec::new(), trace_path: String::new(), error: Some(error), ..Default::default() }
}

pub(crate) async fn run_suite(discovered: super::discover::Discovered, opts: SuiteOptions, deps: &RunDeps) -> SuiteOutcome {
    let started = opts.started_at;
    let concurrency = opts.concurrency.max(1);
    let user_line = opts.on_line.clone();
    let user_notice = opts.on_notice.clone();
    let on_line: Sink = Arc::new(move |line: &str| user_line(&one_line(line)));
    let on_notice: Sink = Arc::new(move |line: &str| user_notice(line));
    let super::discover::Discovered { cases, errors: mut load_errors, root, suite } = discovered;
    let mut opts = opts;
    let operator = fence::resolve_grants(&[], &opts.allow_tools, &GrantOptions::default());
    if !operator.denied.is_empty() {
        load_errors.push(LoadError {
            file: PathBuf::from("--allow-tools"),
            error: format!(
                "refused {} {}: malformed, a wildcard tool name the child does not support, or a tool never available in an evaluation (Monitor, EnterWorktree, ExitWorktree): {}",
                operator.denied.len(),
                plural(operator.denied.len(), "entry", "entries"),
                operator.denied.join(", ")
            ),
        });
    }
    opts.allow_tools = operator.allowed;
    let disallow = fence::parse_disallowed(&opts.disallow_tools);
    if !disallow.rejected.is_empty() {
        load_errors.push(LoadError { file: PathBuf::from("--disallow-tools"), error: format!("{} No case was run.", fence::disallow_refusal(&disallow.rejected)) });
    } else if !disallow.tools.is_empty() {
        on_notice(&format!("Removed from Claude's tools in every case (--disallow-tools): {}", disallow.tools.join(", ")));
    }
    opts.disallow_tools = disallow.tools;
    let candidates: Vec<Case> = if disallow.rejected.is_empty() { cases } else { Vec::new() };
    let policy = policy_plugins(crate::managed_settings::resolve().map(Value::Object).as_ref().and_then(|doc| doc.get("enabledPlugins")));
    let mut policy_refusals: HashMap<PathBuf, String> = HashMap::new();
    if policy.as_ref().is_some_and(|list| list.iter().any(|entry| !entry.enabled)) {
        let dirs: Vec<PathBuf> = candidates.iter().flat_map(|case| case.plugin_dirs.iter().cloned()).collect();
        for identity in super::discover::plugin_identities(&dirs, &root, opts.frame_root.as_deref()) {
            let checked = if identity.problem == Some(results::PluginProblem::IdentityUnverified) {
                vec![identity.clone()]
            } else {
                super::discover::plugin_identities(std::slice::from_ref(&identity.path), &root, opts.frame_root.as_deref())
            };
            for entry in checked {
                match lock_outcome(policy.as_deref(), &entry.name, None) {
                    Lock::Locked(lock) if !lock.enabled => {
                        policy_refusals.insert(
                            identity.path.clone(),
                            format!(
                                "your organization's policy turns off {}, so a plugin named {} cannot be evaluated",
                                quoted(&format!("{}@{}", lock.name, lock.marketplace), 160),
                                quoted(&entry.name, 160)
                            ),
                        );
                    }
                    _ if entry.problem == Some(results::PluginProblem::IdentityUnverified) => {
                        policy_refusals.insert(
                            identity.path.clone(),
                            format!(
                                "the plugin at {} could not be read, so it cannot be checked against the plugins your organization turns off: {}. If a link is the cause, replace it with the real file or folder",
                                quoted(&entry.path.to_string_lossy(), 1000),
                                quoted(entry.problem_detail.as_deref().unwrap_or(""), 300)
                            ),
                        );
                    }
                    _ => {}
                }
            }
        }
    }
    let mut kept: Vec<Case> = Vec::new();
    for case in candidates {
        let rejected = fence::parse_disallowed(case.execution.disallowed_tools.as_deref().unwrap_or(&[])).rejected;
        let refusal = case
            .plugin_dirs
            .iter()
            .find_map(|dir| policy_refusals.get(dir).cloned())
            .or_else(|| (!rejected.is_empty()).then(|| format!("disallowed_tools: {}", fence::disallow_refusal(&rejected))));
        match refusal {
            None => kept.push(case),
            Some(error) => load_errors.push(LoadError { file: if case.case_source == CaseSource::Prose { case.case_dir.clone() } else { case.case_file.clone() }, error }),
        }
    }
    for error in &load_errors {
        on_line(&format!("\u{2717} {}: {}", error.file.display(), error.error));
    }
    let ablation = match opts.ablation {
        Ablation::Auto => {
            if kept.iter().any(|case| !case.plugin_dirs.is_empty()) {
                Ablation::WithWithout
            } else {
                Ablation::None
            }
        }
        other => other,
    };
    let auto = opts.ablation == Ablation::Auto;
    if auto && ablation == Ablation::WithWithout {
        on_notice(concat!(
            "Ablation: defaulting to with-without \u{2014} a plugin resolved from this path, so each case also runs a no-plugin baseline arm (2\u{d7} runs) and reports \u{394}; ",
            "graders marked with-only (including `tool_used: Skill`) become a plugin-fired indicator rather than part of the score. Pass --ablation none for the previous single-arm run and scoring."
        ));
        let single: Vec<&Case> = kept.iter().filter(|case| arms_for(case, ablation, true).len() == 1).collect();
        if !single.is_empty() {
            on_notice(&format!(
                "{} {} {} single-arm (no \u{394}) \u{2014} no plugin to strip, or a replay case whose history carries the plugin into both arms: {}",
                single.len(),
                plural_s(single.len(), "case"),
                plural(single.len(), "runs", "run"),
                single.iter().map(|case| case.name.as_str()).collect::<Vec<_>>().join(", ")
            ));
        }
    }
    if opts.ablation == Ablation::WithWithout {
        let (bare, with): (Vec<Case>, Vec<Case>) = kept.into_iter().partition(|case| case.plugin_dirs.is_empty());
        for case in &bare {
            let error = format!(
                "ablation requested but no plugin resolved for this case: auto-detection found no plugin.json, .claude-plugin/plugin.json, or SKILL.md it may load between the case directory and the discovery root \u{2014} a manifest or skill folder that {} is not loaded. The with and without arms would run identical configs, so \u{394} would measure nothing. Fix: target the plugin directory itself (or run from within it), declare `plugins:` in the case pointing at a plugin or skill directory beneath the discovery root, or pass --ablation none for a single-arm eval.",
                NOT_LOADABLE_NOTE
            );
            load_errors.push(LoadError { file: if case.case_source == CaseSource::Prose { case.case_dir.clone() } else { case.case_file.clone() }, error: error.clone() });
            on_line(&format!("\u{2717} {}: {error}", case.name));
        }
        kept = with;
    }
    let version = crate::config::VERSION;
    let empty_outcome = |report: SuiteReport, exit_code: i32, errors: Vec<LoadError>| SuiteOutcome {
        report,
        exit_code,
        errors,
        ablation,
        root: root.clone(),
        suite: suite.clone(),
        resolved_cases: Vec::new(),
        auth_preflight_failed: false,
        git_preflight_failed: false,
    };
    if kept.is_empty() {
        let interrupted = opts.interrupt.load(Ordering::SeqCst);
        let report = results::suite_report(Vec::new(), started, interrupted.then_some(PartialReason::Interrupted), version, Vec::new(), Some(concurrency as u32));
        let code = if interrupted { 2 } else if load_errors.is_empty() { 0 } else { 1 };
        return empty_outcome(report, code, load_errors);
    }
    super::discover::warn_duplicate_names(&kept, &*on_line);
    let identities = super::discover::plugin_identities(&kept.iter().flat_map(|case| case.plugin_dirs.iter().cloned()).collect::<Vec<_>>(), &root, opts.frame_root.as_deref());
    if identities.is_empty() {
        on_line("Plugin under test: none resolved \u{2014} cases run against baseline Claude Code");
    }
    let two_arms = ablation == Ablation::WithWithout;
    let scope_word = if two_arms { "the with-arm" } else { "this eval" };
    for identity in &identities {
        let version_text = match &identity.version {
            None => "(no version)".to_string(),
            Some(version) => format!("version {}", quoted(version, 80)),
        };
        let line = format!("Plugin under test: {} {version_text} at {}", quoted(&identity.name, 160), quoted(&identity.path.to_string_lossy(), 1000));
        if identity.problem.is_none() { on_line(&line) } else { on_notice(&line) }
        let detail = identity.problem_detail.as_ref().map(|detail| {
            let flat = one_line(detail);
            if units(&flat) > 300 { format!("{}\u{2026}", take_units(&flat, 300)) } else { flat }
        });
        let detail_note = detail.as_ref().map(|detail| format!(" ({detail})")).unwrap_or_default();
        use results::PluginProblem;
        match identity.problem {
            None => {}
            Some(PluginProblem::ManifestInvalid) => on_notice(&if opts.mocks != MocksMode::Off && !opts.allow_real_servers {
                format!("  \u{26a0} its manifest is invalid{detail_note}: its cases are refused (record mode cannot enumerate the MCP servers it declares) \u{2014} fix the manifest, or pass --mocks off / --allow-real-servers to run {scope_word} WITHOUT this plugin")
            } else {
                format!("  \u{26a0} its manifest is invalid{detail_note}, so {scope_word} will run WITHOUT this plugin")
            }),
            Some(PluginProblem::IdentityUnverified) => on_notice(&format!(
                "  \u{26a0} identity not verified{detail_note}; the child decides at load time whether it loads{}",
                if two_arms { " \u{2014} read a zero \u{394} here as \"may not have loaded\"" } else { "" }
            )),
            Some(PluginProblem::DisabledByDefault) => on_notice(&format!(
                "  \u{26a0} its manifest sets defaultEnabled: false and nothing in the eval sandbox enables it, so {scope_word} will run WITHOUT this plugin"
            )),
            Some(PluginProblem::ArchiveNotProbed) => {
                on_notice("  \u{26a0} a plugin archive: its identity was not probed here \u{2014} the child extracts and loads what is inside it")
            }
            Some(PluginProblem::WillNotLoad) => {
                let why = detail.clone().unwrap_or_else(|| "nothing loadable at this path".into());
                on_notice(&format!("  \u{26a0} {why}, so {scope_word} will run WITHOUT this plugin"));
            }
        }
    }
    let plugins_for_report = || {
        identities
            .iter()
            .map(|identity| results::PluginUnderTest {
                name: identity.name.clone(),
                version: identity.version.clone(),
                path: identity.path.to_string_lossy().into_owned(),
                problem: identity.problem,
            })
            .collect::<Vec<_>>()
    };
    {
        let preflight = (deps.auth_preflight)().await;
        if opts.interrupt.load(Ordering::SeqCst) {
            let report = results::suite_report(Vec::new(), started, Some(PartialReason::Interrupted), version, plugins_for_report(), Some(concurrency as u32));
            return empty_outcome(report, 130, load_errors);
        }
        if !preflight.ok {
            let error = format!(
                "authentication check failed before running any case \u{2014} every run would use this same credential: {}",
                preflight.message.clone().unwrap_or_default()
            );
            load_errors.push(LoadError { file: root.clone(), error: error.clone() });
            on_line(&format!("\u{2717} {error}"));
            let report = results::suite_report(Vec::new(), started, Some(PartialReason::AuthFailed), version, plugins_for_report(), Some(concurrency as u32));
            let mut outcome = empty_outcome(report, 2, load_errors);
            outcome.auth_preflight_failed = true;
            return outcome;
        }
        if let Some(warning) = &preflight.warning {
            on_notice(&format!("Note: {warning}"));
        }
    }
    let host_env: BTreeMap<String, String> = crate::runtime_env::vars().collect();
    if let Err(error) = (deps.git_preflight)(&host_env) {
        let message = message_of(&error);
        load_errors.push(LoadError { file: root.clone(), error: message.clone() });
        on_line(&format!("\u{2717} {message}"));
        let report = results::suite_report(Vec::new(), started, None, version, plugins_for_report(), Some(concurrency as u32));
        let mut outcome = empty_outcome(report, 1, load_errors);
        outcome.git_preflight_failed = true;
        return outcome;
    }
    if opts.max_cost_usd.is_none() && kept.iter().any(|case| publish_granted(case, &opts)) {
        on_notice("Note: artifact publishing enabled with no --max-cost-usd; consider setting a cost ceiling");
    }
    let mut advisories: HashMap<usize, Vec<Advisory>> = HashMap::new();
    let mut prepared: HashMap<usize, Result<Vec<mocks::wiring::MockServer>, Refusal>> = HashMap::new();
    let mut prepared_notes: HashMap<usize, Vec<String>> = HashMap::new();
    if opts.mocks != MocksMode::Off {
        let mut ctx = mocks::wiring::PrepareCtx::new();
        for (index, case) in kept.iter().enumerate() {
            match mocks::wiring::prepare_case(&case.case_dir, &case.plugin_dirs, &root, &opts.eval_dir_segments, &mut ctx, opts.allow_real_servers) {
                Ok(done) => {
                    for note in &done.notes {
                        on_notice(&one_line(&format!("  {}: {note}", case.name)));
                    }
                    prepared.insert(index, Ok(done.servers));
                    prepared_notes.insert(index, done.notes);
                }
                Err(error) => {
                    let refusal = if error.is_refusal() {
                        Refusal { message: error.message.clone(), telemetry: error.telemetry.clone(), code: error.code.clone() }
                    } else {
                        Refusal::new(
                            format!("mocks: could not be prepared for this case ({})", error.code.clone().unwrap_or_else(|| "see --verbose".into())),
                            "mocks: preparation failed",
                        )
                    };
                    debug_log(&format!("eval mocks: {}", error.message));
                    prepared.insert(index, Err(refusal));
                }
            }
        }
    }
    let servers_of = |index: usize| -> Vec<mocks::wiring::MockServer> {
        match prepared.get(&index) {
            Some(Ok(servers)) => servers.clone(),
            _ => Vec::new(),
        }
    };
    for (index, case) in kept.iter().enumerate() {
        if case.context.scaffold_script.is_some() && opts.no_scaffold {
            on_notice(&format!(
                "\u{26a0} case \"{}\": its scaffold_script is not run without --scaffold (author-supplied bash that runs as you - pass it only for suites you trust); the case runs against an unstaged workspace",
                case.name
            ));
        }
        let servers = servers_of(index);
        let grants = fence::resolve_grants(&case.execution.allowed_tools, &opts.allow_tools, &GrantOptions {
            artifact_publish_granted: publish_granted(case, &opts),
            mocked_tools: mocks::wiring::mocked_tool_names(&servers),
            disallowed_tools: disallowed_for(case, &opts),
        });
        let disallowed = disallowed_for(case, &opts);
        let lint = graders::unsatisfiable_graders(case, &graders::LintInputs {
            allowed: &grants.allowed,
            withheld: &fence::withheld_tools(&grants.allowed, &disallowed),
            disallowed: &disallowed,
            scaffolded: case.context.scaffold_script.is_some() && !opts.no_scaffold,
            artifact_publish_granted: publish_granted(case, &opts),
            mocked_tools: &mocks::wiring::mocked_tool_names(&servers),
            withheld_servers: &mocks::wiring::withheld_segments(&servers),
        });
        if !lint.is_empty() {
            for advisory in &lint {
                on_notice(&format!("\u{26a0} case \"{}\": {}", case.name, advisory.text));
            }
            advisories.insert(index, lint);
        }
    }
    if ablation == Ablation::WithWithout {
        let total: u32 = kept.iter().map(|case| opts.runs.unwrap_or(case.runs) * arms_for(case, ablation, auto).len() as u32).sum();
        on_line(&format!("Ablation: 2 arms \u{d7} {} {} ({total} {})", kept.len(), plural_s(kept.len(), "case"), plural_s(total as usize, "run")));
    }
    if concurrency > 1 {
        on_line(&format!(
            "Concurrency: up to {concurrency} runs in flight (all children share your rate limit; progress lines interleave, results keep case order)"
        ));
    }

    let shared = Arc::new(Shared {
        opts: opts.clone(),
        on_line: on_line.clone(),
        on_notice: on_notice.clone(),
        root: root.clone(),
        ablation,
        auto,
        state: Mutex::new(SuiteState { spent: 0.0, partial_reason: None, auth_backstop_armed: true, cost_ceiling_announced: false, harness_failures: 0 }),
        gate: TokenGate::new(),
        agent_service: Mutex::new(None),
        plugins: identities.clone(),
        runner: deps.runner.clone(),
        judge: deps.judge.clone(),
        mock_model: deps.mock_model.clone(),
        self_command: deps.self_command.clone(),
        credential: deps.credential.clone(),
        planner: Mutex::new(Planner { cases: kept.clone(), next_case: 0, current: None, arm: 0, run: 0 }),
        plans: Mutex::new(Vec::new()),
        reports: Mutex::new(HashMap::new()),
        prepared: prepared.into_iter().map(|(index, servers)| (index, servers.map_err(|error| error.message))).collect(),
        notes: prepared_notes,
        advisories,
        runtime: tokio::runtime::Handle::current(),
    });
    let git_preflight: GitCheck = deps.git_preflight.clone();
    let mut workers = Vec::new();
    for _ in 0..concurrency {
        let shared = shared.clone();
        let git_preflight = git_preflight.clone();
        workers.push(tokio::task::spawn_blocking(move || worker(&shared, &*git_preflight)));
    }
    for worker in workers {
        if let Err(error) = worker.await {
            debug_log(&format!("eval worker: {error}"));
            shared.state.lock().unwrap_or_else(|e| e.into_inner()).harness_failures += 1;
        }
    }
    if let Some(service) = shared.agent_service.lock().unwrap_or_else(|e| e.into_inner()).take() {
        service.close();
    }
    let plan_count = shared.plans.lock().unwrap_or_else(|e| e.into_inner()).len();
    for index in 0..plan_count {
        finalize(&shared, index);
    }
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ceiling) = opts.max_cost_usd {
        if state.spent > ceiling && !state.cost_ceiling_announced {
            state.cost_ceiling_announced = true;
            on_notice(&format!(
                "\u{26a0} cost ceiling ${} exceeded: ${:.2} spent by runs already in flight when it was crossed; nothing was skipped",
                js_number(ceiling),
                state.spent
            ));
        }
    }
    let reports = shared.reports.lock().unwrap_or_else(|e| e.into_inner());
    let resolved: Vec<(Case, CaseReport)> = (0..kept.len()).filter_map(|index| reports.get(&index).cloned()).collect();
    if state.partial_reason.is_none() && opts.interrupt.load(Ordering::SeqCst) {
        state.partial_reason = Some(PartialReason::Interrupted);
    }
    let report = results::suite_report(resolved.iter().map(|(_, report)| report.clone()).collect(), started, state.partial_reason, version, plugins_for_report(), Some(concurrency as u32));
    let harness_failures = state.harness_failures;
    let (exit_code, notices) = results::suite_outcome(&report, load_errors.len(), harness_failures, opts.threshold);
    for notice in notices {
        on_notice(&notice);
    }
    SuiteOutcome {
        report,
        exit_code,
        errors: load_errors,
        ablation,
        root,
        suite,
        resolved_cases: resolved,
        auth_preflight_failed: false,
        git_preflight_failed: false,
    }
}

fn js_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e21 { format!("{}", value as i64) } else { format!("{value}") }
}

struct Shared {
    opts: SuiteOptions,
    on_line: Sink,
    on_notice: Sink,
    root: PathBuf,
    ablation: Ablation,
    auto: bool,
    state: Mutex<SuiteState>,
    gate: TokenGate,
    agent_service: Mutex<Option<mocks::relay::AgentService>>,
    plugins: Vec<super::discover::PluginIdentity>,
    runner: Arc<dyn ChildRunner>,
    judge: Arc<dyn graders::Judge>,
    mock_model: Arc<dyn mocks::responder::MockModel>,
    self_command: Vec<String>,
    credential: CredentialSource,
    planner: Mutex<Planner>,
    plans: Mutex<Vec<CasePlan>>,
    reports: Mutex<HashMap<usize, (Case, CaseReport)>>,
    prepared: HashMap<usize, Result<Vec<mocks::wiring::MockServer>, String>>,
    notes: HashMap<usize, Vec<String>>,
    advisories: HashMap<usize, Vec<Advisory>>,
    runtime: tokio::runtime::Handle,
}

struct Planner {
    cases: Vec<Case>,
    next_case: usize,
    current: Option<(usize, usize)>,
    arm: usize,
    run: u32,
}

type Job = (usize, usize, usize, u32);

fn next_job(shared: &Shared) -> Option<Job> {
    let mut planner = shared.planner.lock().unwrap_or_else(|e| e.into_inner());
    let stopped = || {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.partial_reason.is_none() && shared.opts.interrupt.load(Ordering::SeqCst) {
            state.partial_reason = Some(PartialReason::Interrupted);
        }
        state.partial_reason.is_some()
    };
    loop {
        if let Some((plan_index, case_index)) = planner.current {
            let (arms, runs) = {
                let plans = shared.plans.lock().unwrap_or_else(|e| e.into_inner());
                (plans[plan_index].arms.len(), plans[plan_index].runs)
            };
            if planner.arm < arms {
                if planner.run < runs {
                    if stopped() {
                        return None;
                    }
                    let job = (plan_index, case_index, planner.arm, planner.run);
                    planner.run += 1;
                    if planner.run >= runs {
                        planner.run = 0;
                        planner.arm += 1;
                    }
                    return Some(job);
                }
                planner.run = 0;
                planner.arm += 1;
                continue;
            }
            planner.current = None;
        }
        if planner.next_case >= planner.cases.len() {
            return None;
        }
        if stopped() {
            return None;
        }
        let case_index = planner.next_case;
        planner.next_case += 1;
        let case = planner.cases[case_index].clone();
        match plan_case(shared, &case, case_index) {
            Ok(Some(plan)) => {
                let mut plans = shared.plans.lock().unwrap_or_else(|e| e.into_inner());
                plans.push(plan);
                planner.current = Some((plans.len() - 1, case_index));
                planner.arm = 0;
                planner.run = 0;
            }
            Ok(None) => {}
            Err(error) => {
                debug_log(&format!("eval case plan: {}", error.message));
                let why = if error.is_refusal() { error.message.clone() } else { code_or(&error, "unknown error") };
                store_failed_case(shared, &case, case_index, format!("case could not be planned ({why}) \u{2014} see the debug log"));
                shared.state.lock().unwrap_or_else(|e| e.into_inner()).harness_failures += 1;
            }
        }
    }
}

fn store_failed_case(shared: &Shared, case: &Case, case_index: usize, error: String) {
    let report = results::case_report(
        &case.name,
        &case_dir_label(&shared.root, case),
        case.case_source.as_str(),
        vec![failed_run(error, 0.0)],
        None,
        None,
    );
    shared.reports.lock().unwrap_or_else(|e| e.into_inner()).insert(case_index, (case.clone(), report));
}

fn plan_case(shared: &Shared, case: &Case, case_index: usize) -> Result<Option<CasePlan>, Refusal> {
    let opts = &shared.opts;
    let on_line = &*shared.on_line;
    let on_notice = &*shared.on_notice;
    let runs = opts.runs.unwrap_or(case.runs);
    let granted = publish_granted(case, opts);
    let servers = match shared.prepared.get(&case_index) {
        Some(Err(message)) => {
            let message = one_line(message);
            on_line(&format!("  {}: {message}", case.name));
            store_failed_case(shared, case, case_index, message);
            return Ok(None);
        }
        Some(Ok(servers)) => servers.clone(),
        None => Vec::new(),
    };
    if !servers.is_empty() {
        on_line(&format!("  {}: mocked: {}", case.name, mocks::wiring::summary(&servers)));
        if mocks::wiring::has_agent(&servers) {
            on_line(&format!(
                "  {}: mock budget = {}\u{d7}max_turns = {} agent-answered calls per run, shared by all mocked servers (model: {}, shared with --judge-model)",
                case.name,
                mocks::wiring::BUDGET_PER_TURN,
                mocks::wiring::call_budget(case.execution.max_turns),
                opts.judge_model.as_deref().map(normalize_model).unwrap_or_else(|| "default small model".into())
            ));
        }
    }
    let disallowed = disallowed_for(case, opts);
    let grants = fence::resolve_grants(&case.execution.allowed_tools, &opts.allow_tools, &GrantOptions {
        artifact_publish_granted: granted,
        mocked_tools: mocks::wiring::mocked_tool_names(&servers),
        disallowed_tools: disallowed.clone(),
    });
    let case_disallowed = fence::parse_disallowed(case.execution.disallowed_tools.as_deref().unwrap_or(&[])).tools;
    if !case_disallowed.is_empty() {
        on_notice(&one_line(&format!("  {}: removed from Claude's tools by the case's disallowed_tools: {}", case.name, case_disallowed.join(", "))));
    }
    if !grants.denied.is_empty() {
        on_line(&format!("  {}: not granted (missing --allow-tools grant, or a malformed entry): {}", case.name, grants.denied.join(", ")));
    }
    let names_artifact = |rules: &[String]| fence::split_rules(&[rules.join(",")]).iter().any(|rule| fence::rule_tool(rule) == fence::ARTIFACT_TOOL);
    if (names_artifact(&grants.denied) || names_artifact(&opts.allow_tools)) && !granted {
        on_line(&format!("  {}: the {} tool is not available inside eval runs; --allow-tools cannot enable it", case.name, fence::ARTIFACT_TOOL));
    }
    if case.execution.artifact_publish == Some(true) && !granted {
        on_line(&format!("  {}: requests artifact publishing; not granted (operator opt-in required) \u{2014} running without it", case.name));
    }
    let (declared, seeded, dropped) = flag_overrides(case, opts);
    if !declared.is_empty() {
        if !granted {
            on_line(&format!("  {}: growthbook_overrides not applied \u{2014} they seed only a run granted artifact publishing", case.name));
        } else {
            if !seeded.is_empty() {
                on_line(&format!("  {}: seeding growthbook_overrides {}", case.name, Value::Object(seeded.clone())));
            }
            if !dropped.is_empty() {
                on_line(&format!(
                    "  {}: growthbook_overrides dropped (operator allowlist required \u{2014} CLAUDE_CODE_EVAL_ALLOW_FLAG_OVERRIDES): {}",
                    case.name,
                    serde_json::to_string(&dropped).unwrap_or_default()
                ));
            }
        }
    }
    let arms: Vec<ArmPlan> = arms_for(case, shared.ablation, shared.auto)
        .into_iter()
        .map(|arm| {
            let without = arm == Arm::Without;
            let mut arm_case = case.clone();
            if without {
                arm_case.plugin_dirs = Vec::new();
            }
            let allowed = if without && !servers.is_empty() {
                fence::resolve_grants(&case.execution.allowed_tools, &opts.allow_tools, &GrantOptions {
                    artifact_publish_granted: granted,
                    mocked_tools: mocks::wiring::mocked_tool_names(&mocks::wiring::for_arm(&servers, true)),
                    disallowed_tools: disallowed.clone(),
                })
                .allowed
            } else {
                grants.allowed.clone()
            };
            ArmPlan { arm, case: arm_case, allowed }
        })
        .collect();
    let results = arms.iter().map(|arm| (arm.arm, vec![None; runs as usize])).collect();
    Ok(Some(CasePlan {
        case: case.clone(),
        runs,
        grant: Grant { granted, seeded_flags: seeded },
        mock_servers: servers,
        mock_notes: shared.notes.get(&case_index).cloned().unwrap_or_default(),
        arms,
        results,
        landed: 0,
        finalized: false,
        case_index,
    }))
}

fn normalize_model(model: &str) -> String {
    model.to_string()
}

fn worker(shared: &Shared, git_preflight: &(dyn Fn(&BTreeMap<String, String>) -> Result<(), Refusal> + Send + Sync)) {
    while let Some((plan_index, case_index, arm_index, run_index)) = next_job(shared) {
        {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if shared.opts.interrupt.load(Ordering::SeqCst) {
                state.partial_reason.get_or_insert(PartialReason::Interrupted);
            } else if let Some(ceiling) = shared.opts.max_cost_usd {
                if state.spent >= ceiling && state.partial_reason.is_none() {
                    state.partial_reason = Some(PartialReason::CostCeiling);
                }
            }
            if state.partial_reason == Some(PartialReason::CostCeiling) && !state.cost_ceiling_announced {
                state.cost_ceiling_announced = true;
                (shared.on_line)(&format!("\u{26a0} cost ceiling ${} hit; skipping remaining cases", js_number(shared.opts.max_cost_usd.unwrap_or(0.0))));
            }
            if state.partial_reason.is_some() {
                continue;
            }
        }
        let (arm, runs, arms, grant, servers, notes, locked) = {
            let plans = shared.plans.lock().unwrap_or_else(|e| e.into_inner());
            let plan = &plans[plan_index];
            let locked = plan.results.iter().find(|(arm, _)| *arm == Arm::With).is_some_and(|(_, runs)| runs.iter().flatten().any(|run| run.plugin_locked));
            (plan.arms[arm_index].clone(), plan.runs, plan.arms.len(), plan.grant.clone(), plan.mock_servers.clone(), plan.mock_notes.clone(), locked)
        };
        if locked {
            continue;
        }
        let arm_label = (arms > 1).then_some(arm.arm);
        let result = run_once(shared, &arm.case, run_index, runs, &arm.allowed, &grant, arm_label, &servers, &notes, git_preflight);
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                debug_log(&format!("eval run setup: {}", error.message));
                let why = if error.is_refusal() { error.message.clone() } else { code_or(&error, "unknown error") };
                shared.state.lock().unwrap_or_else(|e| e.into_inner()).harness_failures += 1;
                (shared.on_line)(&format!(
                    "  {} run {}/{runs}{}: score 0.00  $0.00  error: {}",
                    arm.case.name,
                    run_index + 1,
                    arm_label.map(|arm| format!(" [{}]", arm.as_str())).unwrap_or_default(),
                    progress_text(&format!("run could not start: {}", error.message))
                ));
                failed_run(format!("run could not start ({why}) \u{2014} see the debug log"), 0.0)
            }
        };
        let done = {
            let mut plans = shared.plans.lock().unwrap_or_else(|e| e.into_inner());
            let plan = &mut plans[plan_index];
            if let Some((_, slots)) = plan.results.iter_mut().find(|(slot_arm, _)| *slot_arm == arm.arm) {
                slots[run_index as usize] = Some(result);
            }
            plan.landed += 1;
            plan.landed == plan.arms.len() * plan.runs as usize
        };
        let _ = case_index;
        if done {
            finalize(shared, plan_index);
        }
    }
}

fn finalize(shared: &Shared, plan_index: usize) {
    let (case, with, without, case_index) = {
        let mut plans = shared.plans.lock().unwrap_or_else(|e| e.into_inner());
        let plan = &mut plans[plan_index];
        if plan.finalized {
            return;
        }
        plan.finalized = true;
        let pick = |arm: Arm| plan.results.iter().find(|(slot, _)| *slot == arm).map(|(_, runs)| runs.iter().flatten().cloned().collect::<Vec<RunResult>>());
        (plan.case.clone(), pick(Arm::With).unwrap_or_default(), pick(Arm::Without), plan.case_index)
    };
    let partial = shared.state.lock().unwrap_or_else(|e| e.into_inner()).partial_reason.is_some();
    if with.is_empty() && partial {
        return;
    }
    let report = results::case_report(
        &case.name,
        &case_dir_label(&shared.root, &case),
        case.case_source.as_str(),
        with,
        without.filter(|runs| !runs.is_empty()),
        shared.advisories.get(&case_index).cloned(),
    );
    let line = results::case_line(&report, shared.opts.threshold);
    shared.reports.lock().unwrap_or_else(|e| e.into_inner()).insert(case_index, (case.clone(), report));
    (shared.on_line)(&line);
}

#[allow(clippy::too_many_arguments)]
fn run_once(
    shared: &Shared,
    case: &Case,
    index: u32,
    runs: u32,
    allowed: &[String],
    grant: &Grant,
    arm: Option<Arm>,
    servers: &[mocks::wiring::MockServer],
    notes: &[String],
    git_preflight: &(dyn Fn(&BTreeMap<String, String>) -> Result<(), Refusal> + Send + Sync),
) -> Result<RunResult, Refusal> {
    let started = Utc::now();
    let clock = Instant::now();
    let mut result = run_case_once(shared, case, allowed, grant, servers, notes, arm, git_preflight)?;
    result.started_at = Some(started.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    result.duration_seconds = Some((clock.elapsed().as_secs_f64()).round());
    shared.state.lock().unwrap_or_else(|e| e.into_inner()).spent += result.cost_usd;
    let arm_note = arm.map(|arm| format!(" [{}]", arm.as_str())).unwrap_or_default();
    let tail = if let Some(error) = &result.error {
        format!("  error: {}", progress_text(error))
    } else if let Some(aborted) = &result.aborted {
        format!("  aborted by mock {}/{}: {}", aborted.server, aborted.tool, progress_text(&one_line(&aborted.reason)))
    } else {
        String::new()
    };
    (shared.on_line)(&format!("  {} run {}/{runs}{arm_note}: score {:.2}  ${:.2}{tail}", case.name, index + 1, result.score, result.cost_usd));
    for grader in &result.graders {
        let weight = if grader.with_only { " [with-only, not scored]".to_string() } else { format!(" (weight {})", js_number(grader.weight)) };
        (shared.on_line)(&format!(
            "    {} {}{weight}: {}",
            if grader.passed { "\u{2713}" } else { "\u{2717}" },
            one_line(&grader.name),
            progress_text(&grader.explanation)
        ));
    }
    if let Some(approvals) = &result.plugin_hook_approvals {
        for line in results::plugin_hook_lines(&approvals.approved, &approvals.refused) {
            (shared.on_line)(&format!("    \u{26a0} {line}"));
        }
    }
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    let armed = state.auth_backstop_armed;
    if result.auth_rejected.is_some() {
        state.auth_backstop_armed = false;
    }
    if armed && result.auth_rejected == Some(true) && state.partial_reason.is_none() {
        state.partial_reason = Some(PartialReason::AuthFailed);
        (shared.on_line)("\u{26a0} a run could not authenticate \u{2014} every remaining run would fail the same way, so the suite stops here. Fix the credential above and re-run.");
    }
    Ok(result)
}

const AGENT_SERVICE_TRIES: usize = 2;
const AGENT_SETTLE: Duration = Duration::from_millis(5000);

#[allow(clippy::too_many_arguments)]
fn run_case_once(
    shared: &Shared,
    case: &Case,
    allowed: &[String],
    grant: &Grant,
    servers: &[mocks::wiring::MockServer],
    notes: &[String],
    arm: Option<Arm>,
    git_preflight: &(dyn Fn(&BTreeMap<String, String>) -> Result<(), Refusal> + Send + Sync),
) -> Result<RunResult, Refusal> {
    let opts = &shared.opts;
    let sandbox = Sandbox::create().map_err(|error| Refusal::plain(error.to_string()).with_code(super::errno_code(&error)))?;
    let mut failed = false;
    let mut holding = false;
    let mut cost_so_far = 0.0;
    let mut approvals: Option<HookApprovals> = None;
    let mut run_mocks: Option<mocks::wiring::RunMocks> = None;
    let without = arm == Some(Arm::Without);
    let outcome = (|| -> Result<RunResult, Refusal> {
        if let (Some(script), false) = (&case.context.scaffold_script, opts.no_scaffold) {
            let path = fence::case_path(case, script)?;
            (shared.on_line)(&one_line(&format!("  scaffold: {}", path.display())));
            let (code, stderr) = run_scaffold(&path, &sandbox, &opts.interrupt);
            if code != 0 {
                failed = true;
                return Ok(failed_run(one_line(&format!("scaffold failed (exit {code}): {}", last_units(&stderr, 500))), 0.0));
            }
        }
        shared.gate.enter();
        holding = true;
        let credential = (shared.credential)(u64::from(case.execution.timeout_seconds), &shared.gate);
        if let Some(warning) = credential.as_ref().and_then(|credential| credential.warning()) {
            (shared.on_line)(&format!("  \u{26a0} {warning}"));
        }
        let arm_servers = mocks::wiring::for_arm(servers, without);
        let mocks_result = (|| -> Result<Option<mocks::wiring::RunMocks>, mocks::MockError> {
            if mocks::wiring::has_agent(&arm_servers) {
                let mut tries = 0;
                let mut service = shared.agent_service.lock().unwrap_or_else(|e| e.into_inner());
                while service.is_none() {
                    tries += 1;
                    match mocks::relay::AgentService::start(shared.mock_model.clone()) {
                        Ok(started) => *service = Some(started),
                        Err(error) if tries >= AGENT_SERVICE_TRIES => {
                            return Err(mocks::MockError::plain(error.to_string()).with_code(super::errno_code(&error)))
                        }
                        Err(_) => {}
                    }
                }
            }
            let service = shared.agent_service.lock().unwrap_or_else(|e| e.into_inner());
            mocks::wiring::write_run_mocks(servers, without, &sandbox.out_dir, mocks::wiring::RunMockOptions {
                max_turns: case.execution.max_turns,
                model: opts.judge_model.as_deref().map(normalize_model),
                service: service.as_ref(),
                self_command: shared.self_command.clone(),
            })
        })();
        run_mocks = match mocks_result {
            Ok(found) => found,
            Err(error) if error.is_policy() => return Err(error.into_refusal()),
            Err(error) => {
                debug_log(&format!("eval mocks: {}", error.message));
                return Err(Refusal::new(
                    format!("mocks: could not set up this run's stand-ins ({}) \u{2014} see the debug log", error.code.clone().unwrap_or_else(|| "unknown error".into())),
                    "mocks: run setup failed",
                ));
            }
        };
        let mut before = list_run_dir(&sandbox.cwd)?;
        if planted_publish_dir(&sandbox.cwd, &mut before, "scaffold")? {
            return Err(Refusal::new(
                format!("the case's scaffold created {PUBLISH_DIR}/ in the run's working directory \u{2014} that name is reserved for the run's artifact publishes; have the scaffold use another name"),
                "eval scaffold created the reserved publish directory",
            ));
        }
        let disallowed = disallowed_for(case, opts);
        let launched = launch_child(&LaunchRequest {
            case,
            plugins_under_test: &shared.plugins,
            sandbox: &sandbox,
            allowed_tools: allowed,
            disallowed_tools: &disallowed,
            operator_allowed_tools: &opts.allow_tools,
            model_override: opts.model.as_deref(),
            artifact_publish_granted: grant.granted,
            growthbook_overrides: &grant.seeded_flags,
            verbose: opts.verbose,
            mocks: run_mocks.as_ref(),
            interrupt: &opts.interrupt,
            credential: credential.as_ref(),
            runner: &*shared.runner,
            self_command: &shared.self_command,
            git_preflight,
        });
        holding = false;
        shared.gate.leave();
        let mut run = launched?;
        cost_so_far = run.cost_usd;
        approvals = hook_approvals(&run.tool_calls);
        let mut in_flight_kill = false;
        let mut extra_warnings: Vec<String> = Vec::new();
        let agent_state = run_mocks.as_ref().and_then(|mocks| mocks.agent_run.as_ref()).map(|agent| {
            let in_flight = agent.state().in_flight;
            agent.dispose();
            agent.settled(AGENT_SETTLE);
            (agent.state(), in_flight)
        });
        if let (Some((state, in_flight)), Some(mocks)) = (&agent_state, &run_mocks) {
            if run.aborted.is_none() {
                if let Some(aborted) = &state.aborted {
                    run.aborted = Some(graders::Aborted { server: aborted.server.clone(), tool: aborted.tool.clone(), reason: aborted.reason.clone() });
                }
            }
            run.cost_usd += state.cost_usd;
            cost_so_far = run.cost_usd;
            let check = mocks::monitor::answers_integrity(&state.answers, &run.tool_calls, run.killed_in_flight, mocks);
            if check.denied_by_child > 0 {
                let n = check.denied_by_child;
                extra_warnings.push(format!(
                    "{n} agent-mock {} {} refused by the child itself (a permission rule or the plugin's own PreToolUse hook) \u{2014} never relayed, so abort_when was not judged for {} and the model read the refusal text, not a mock answer",
                    plural_s(n, "call"),
                    plural(n, "was", "were"),
                    plural(n, "it", "them")
                ));
            }
            if check.inputs_rewritten > 0 {
                let n = check.inputs_rewritten;
                extra_warnings.insert(0, format!(
                    "{n} agent-mock {} reached the mock with arguments different from the model's tool_use (rewritten before dispatch, e.g. by a plugin PreToolUse hook) \u{2014} abort_when and the responder judged the rewritten arguments; the transcript shows the model's",
                    plural_s(n, "call")
                ));
            }
            if run.aborted.is_none() && run.mock_setup_failure.is_none() {
                if let Some(mismatch) = &check.mismatch {
                    run.mock_setup_failure = Some("integrity".into());
                    run.error = Some(match &run.error {
                        None => mismatch.clone(),
                        Some(error) => format!("{error} \u{b7} {mismatch}"),
                    });
                } else if check.absorbed_in_flight_answer || *in_flight > 0 {
                    run.mock_setup_failure = Some("integrity".into());
                    in_flight_kill = true;
                    run.error = Some(format!(
                        "{} \u{b7} mocks: an agent mock call was in flight when the child was killed (its answer or abort_when verdict never reached the run) \u{2014} the run is not graded",
                        run.error.clone().unwrap_or_else(|| "ended".into())
                    ));
                }
            }
            if run.aborted.is_none() && run.mock_setup_failure.is_none() && run.error.is_none() {
                run.mock_recordings = state.recordings.iter().map(|recording| recording.to_json()).collect();
            }
        }
        cost_so_far = run.cost_usd;
        if run_mocks.is_some() && !in_flight_kill {
            let event = mocks::monitor::outcome_event(
                run.mock_setup_failure.as_deref().and_then(stop_kind),
                run.aborted.as_ref().map(|aborted| aborted.reason.as_str()),
            );
            debug_log(&format!("cli_plugin_eval_mocks: {event}"));
        }
        let mocks_json = run_mocks.as_ref().map(|mocks| {
            let mut warnings: Vec<String> = notes.to_vec();
            warnings.extend(mocks::wiring::listing_warnings(&mocks::wiring::for_arm(servers, without)));
            warnings.extend(extra_warnings.iter().cloned());
            let warnings: Vec<String> = warnings.iter().map(|warning| one_line(warning)).collect();
            let tally = run.mock_tally.as_ref().map(|_| mocks::monitor::tally(&run.tool_calls, mocks));
            let (cost, replay) = agent_state.as_ref().map_or((0.0, mocks::relay::ReplayTally::default()), |(state, _)| (state.cost_usd, state.replay));
            mocks.report_json(&warnings, tally.as_ref(), cost, replay)
        });
        if let Some(failure) = run.managed_lock_failure.clone() {
            failed = true;
            return Ok(RunResult {
                turns: run.num_turns,
                cost_usd: run.cost_usd,
                trace_path: run.trace_path.clone(),
                error: Some(failure),
                plugin_locked: true,
                mocks: mocks_json,
                plugin_hook_approvals: approvals.clone(),
                ..Default::default()
            });
        }
        if run.aborted.is_some() || run.mock_setup_failure.is_some() {
            if run.mock_setup_failure.is_some() {
                failed = true;
            }
            if run.aborted.as_ref().is_some_and(|aborted| aborted.reason.starts_with(mocks::RELAY_FAILED)) {
                failed = true;
            }
            return Ok(RunResult {
                turns: run.num_turns,
                cost_usd: run.cost_usd,
                trace_path: run.trace_path.clone(),
                error: if run.mock_setup_failure.is_some() { run.error.as_deref().map(one_line) } else { None },
                aborted: run.aborted.as_ref().map(|aborted| graders::Aborted {
                    server: one_line(&aborted.server),
                    tool: one_line(&aborted.tool),
                    reason: one_line(&aborted.reason),
                }),
                mocks: mocks_json,
                auth_rejected: run.auth_rejected,
                ended_on_api_error: run.ended_on_api_error,
                plugin_hook_approvals: approvals.clone(),
                ..Default::default()
            });
        }
        if run.ended_on_api_error {
            failed = true;
            return Ok(RunResult {
                turns: run.num_turns,
                cost_usd: run.cost_usd,
                trace_path: run.trace_path.clone(),
                error: run.error.as_deref().map(one_line),
                ended_on_api_error: true,
                mocks: mocks_json,
                auth_rejected: run.auth_rejected,
                plugin_hook_approvals: approvals.clone(),
                ..Default::default()
            });
        }
        let mut after = list_run_dir(&sandbox.cwd)?;
        if planted_publish_dir(&sandbox.cwd, &mut after, "run")? {
            return Err(Refusal::new(
                format!("the run created {PUBLISH_DIR}/ in its working directory \u{2014} that name is reserved for the run's artifact publishes, so its file evidence cannot be trusted"),
                "eval run planted the reserved publish directory",
            ));
        }
        if grant.granted {
            let staged = sandbox.stub_publish_dir();
            match fs::metadata(&staged) {
                Ok(_) => {
                    for path in list_run_dir(&staged)? {
                        after.insert(format!("{PUBLISH_DIR}/{path}"));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    debug_log(&format!("eval: cannot examine {}: {error}", staged.display()));
                    return Err(Refusal::new(
                        format!(
                            "the run's artifact-publish staging directory could not be examined ({}), so its file evidence cannot be trusted",
                            super::errno_code(&error).unwrap_or_else(|| "unknown error".into())
                        ),
                        "eval stub publish staging dir unreadable",
                    ));
                }
            }
        }
        let cwd_diff = created_files(&before, &after);
        let skip_paid = {
            let spent = shared.state.lock().unwrap_or_else(|e| e.into_inner()).spent;
            opts.max_cost_usd.is_some_and(|ceiling| run.cost_usd >= ceiling - spent)
        };
        let graded = shared.runtime.block_on(graders::grade(&graders::GradeCtx {
            case_: case,
            run: &run,
            arm,
            cwd_diff: Some(cwd_diff),
            sandbox_cwd: sandbox.cwd.clone(),
            stub_publish_dir: grant.granted.then(|| sandbox.stub_publish_dir()),
            judge: &*shared.judge,
            judge_model: opts.judge_model.clone(),
            skip_paid_graders: skip_paid,
            mock_calls_with_only: arm.is_some() && mocks::wiring::with_only(servers),
            cancel: None,
        }));
        if run.error.is_some() {
            failed = true;
        }
        Ok(RunResult {
            score: results::run_score(&graded.results),
            turns: run.num_turns,
            cost_usd: run.cost_usd + graded.judge_cost_usd,
            judge_cost_usd: graded.judge_cost_usd,
            graders: graded.results,
            trace_path: run.trace_path.clone(),
            error: run.error.as_deref().map(one_line),
            mocks: mocks_json,
            mock_recordings: (!run.mock_recordings.is_empty()).then(|| run.mock_recordings.clone()),
            skipped_paid_graders: graded.paid_graders_skipped,
            auth_rejected: run.auth_rejected,
            plugin_hook_approvals: approvals.clone(),
            ..Default::default()
        })
    })();
    let result = match outcome {
        Ok(result) => Ok(result),
        Err(error) => {
            failed = true;
            let cost = if cost_so_far > 0.0 {
                cost_so_far
            } else {
                run_mocks.as_ref().and_then(|mocks| mocks.agent_run.as_ref()).map_or(0.0, |agent| agent.state().cost_usd)
            };
            let mut run = failed_run(one_line(&error.message), cost);
            run.plugin_hook_approvals = approvals.clone();
            Ok(run)
        }
    };
    if holding {
        shared.gate.leave();
    }
    if let Some(agent) = run_mocks.as_ref().and_then(|mocks| mocks.agent_run.as_ref()) {
        agent.dispose();
    }
    let _ = fs::remove_dir_all(sandbox.out_dir.join(mocks::RECORDINGS_DIR));
    let _ = fs::remove_file(sandbox.config_dir.join(mocks::MOCK_CONFIG_FILE));
    let keep_failed = failed && opts.keep_failed_runs && !opts.interrupt.load(Ordering::SeqCst);
    if opts.keep_temp || keep_failed {
        let sealed = super::credentials::seal(&sandbox);
        (shared.on_line)(&format!("  kept temp{}: {}", if keep_failed && !opts.keep_temp { " (run failed)" } else { "" }, sandbox.root.display()));
        (shared.on_notice)(&match sealed {
            Ok(sealed) => format!("\u{26a0} kept {}: {}", sandbox.root.display(), super::credentials::sealed_note(&sandbox, &sealed)),
            Err(error) => format!(
                "\u{26a0} kept {}: could NOT seal what the plugin under test wrote ({}) \u{2014} everything in it except out/ and config/ may be agent-written, wherever it now sits (modes were closed as far as possible); read out/ if you need it, do not run git or anything that loads configuration from a working directory anywhere inside, and remove it (`{}`)",
                sandbox.root.display(),
                error.message,
                removal_command(&sandbox.root)
            ),
        });
    } else if let Err(error) = sandbox.cleanup() {
        (shared.on_notice)(&format!(
            "\u{26a0} could not remove {} ({error}); it holds what the plugin under test wrote \u{2014} do not run git or anything that loads configuration from a working directory inside it, and remove it (`{}`)",
            sandbox.root.display(),
            removal_command(&sandbox.root)
        ));
    }
    result
}

fn stop_kind(name: &str) -> Option<mocks::monitor::StopKind> {
    use mocks::monitor::StopKind;
    match name {
        "registration" => Some(StopKind::Registration),
        "identity" => Some(StopKind::Identity),
        "tools_missing" => Some(StopKind::ToolsMissing),
        "integrity" => Some(StopKind::Integrity),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_eval::case::{Context, Execution, Focus, Grader, GraderKind, RegexMatch};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("evalc-run-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        crate::platform::canonicalize(&dir).unwrap()
    }

    fn case_at(dir: &Path) -> Case {
        Case {
            schema_version: "1".into(),
            name: "demo".into(),
            description: None,
            tags: Vec::new(),
            plugins: None,
            context: Context::default(),
            execution: Execution {
                prompt: "say done".into(),
                max_turns: 4,
                timeout_seconds: 60,
                model: None,
                allowed_tools: Vec::new(),
                disallowed_tools: None,
                artifact_publish: None,
                growthbook_overrides: None,
                append_system_prompt: None,
                env: Vec::new(),
            },
            runs: 1,
            graders: vec![Grader {
                name: "says-done".into(),
                weight: 1.0,
                arm: None,
                kind: GraderKind::Regex { target: Focus::LastMessage, pattern: "done".into(), flags: String::new(), match_: RegexMatch::Contains },
            }],
            expected_outcome: None,
            case_file: dir.join("case.yaml"),
            case_dir: dir.to_path_buf(),
            case_source: CaseSource::CaseYaml,
            plugin_dirs: Vec::new(),
            plugin_dirs_under_test: Vec::new(),
            eval_dir_segments: vec!["evals".into()],
        }
    }

    fn lines(text: &str) -> Vec<Value> {
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    #[test]
    fn a_trace_yields_calls_results_turns_and_cost() {
        let trace = lines(concat!(
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"looking"},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/x"}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"body"}]}]},"tool_result_meta":[{"id":"t1","permission_decision":{"plugin_approval":"applied"}}]}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"all"},{"type":"text","text":"done"}]}}"#,
            "\n",
            r#"{"type":"result","num_turns":2,"total_cost_usd":0.5,"is_error":false,"permission_denials":[{"tool_use_id":"t1"}]}"#,
        ));
        let run = parse_trace(trace, false, &ChildEnd::Ok, "/out/trace.jsonl", false, 0.2);
        assert_eq!(run.num_turns, 2);
        assert!((run.cost_usd - 0.3).abs() < 1e-9);
        assert_eq!(run.last_assistant_text, "all\ndone");
        assert_eq!(run.tool_calls.len(), 1);
        let call = &run.tool_calls[0];
        assert_eq!((call.name.as_str(), call.input_text.as_str()), ("Read", r#"{"file_path":"/x"}"#));
        assert_eq!(call.output.as_deref(), Some("body"));
        assert_eq!(call.is_error, Some(false));
        assert_eq!(call.plugin_approval, Some(json!("applied")));
        assert!(call.denied_by_child);
        assert_eq!(run.auth_rejected, Some(false));
        assert_eq!(run.error, None);
        assert_eq!(hook_approvals(&run.tool_calls), Some(HookApprovals { approved: vec!["Read".into()], refused: Vec::new() }));
    }

    #[test]
    fn a_failed_exit_reports_the_result_error_and_stderr() {
        let trace = lines(concat!(
            r#"{"type":"assistant","error":"authentication_failed","message":{"content":[]}}"#,
            "\n",
            r#"{"type":"result","is_error":true,"result":"Invalid API key","api_error_status":401}"#,
        ));
        let end = ChildEnd::Exit { code: "1".into(), stderr_tail: "boom".into() };
        let run = parse_trace(trace, false, &end, "", false, 0.0);
        assert_eq!(run.error.as_deref(), Some("exit 1: Invalid API key \u{b7} stderr: boom"));
        assert_eq!(run.auth_rejected, Some(true));
        assert!(run.ended_on_api_error);
        let bare = parse_trace(Vec::new(), true, &ChildEnd::Exit { code: "signal SIGKILL".into(), stderr_tail: String::new() }, "", false, 0.0);
        assert_eq!(bare.error.as_deref(), Some("exit signal SIGKILL: (no stderr)"));
        assert_eq!(bare.auth_rejected, None);
        assert!(bare.timed_out && bare.killed_in_flight);
    }

    #[test]
    fn a_missing_shell_sandbox_names_the_refusal() {
        let trace = lines(r#"{"type":"result","is_error":true,"errors":["Sandbox required but unavailable: no backend. Set sandbox.failIfUnavailable=false to run anyway."]}"#);
        let end = ChildEnd::Exit { code: "1".into(), stderr_tail: String::new() };
        let run = parse_trace(trace, false, &end, "", true, 0.0);
        assert_eq!(run.error.unwrap(), format!("exit 1: {SHELL_UNCONFINED} Sandbox required but unavailable: no backend."));
    }

    #[test]
    fn the_run_directory_listing_finds_created_files_and_the_reserved_name() {
        let dir = scratch("listing");
        fs::write(dir.join("before.txt"), "x").unwrap();
        let before = list_run_dir(&dir).unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("new.txt"), "y").unwrap();
        fs::write(dir.join("a.txt"), "z").unwrap();
        let mut after = list_run_dir(&dir).unwrap();
        assert_eq!(created_files(&before, &after), "a.txt\nsub/new.txt");
        assert!(!planted_publish_dir(&dir, &mut after, "run").unwrap());
        fs::write(dir.join(PUBLISH_DIR), "").unwrap();
        let mut after = list_run_dir(&dir).unwrap();
        assert!(!planted_publish_dir(&dir, &mut after, "run").unwrap());
        assert!(planted_publish_dir(&dir, &mut list_run_dir(&dir).unwrap(), "scaffold").unwrap());
        assert_eq!(list_run_dir(&dir.join("missing")).unwrap_err().telemetry.as_deref(), Some("eval run directory replaced"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_token_gate_rotates_once_every_holder_has_left() {
        let gate = Arc::new(TokenGate::with_backoff(60_000));
        gate.enter();
        let other = gate.clone();
        let holder = std::thread::spawn(move || {
            other.enter();
            std::thread::sleep(Duration::from_millis(50));
            other.leave();
        });
        std::thread::sleep(Duration::from_millis(10));
        let mut calls = 0;
        gate.rotate(1_000, 2_000, &mut || {
            calls += 1;
            Some(5_000)
        });
        holder.join().unwrap();
        assert_eq!(calls, 1);
        assert_eq!(gate.holding(), 1);
        let mut again = 0;
        gate.rotate(5_000, 9_000, &mut || {
            again += 1;
            None
        });
        assert_eq!(again, 1);
        gate.rotate(5_000, 9_000, &mut || {
            again += 1;
            None
        });
        assert_eq!(again, 1, "a failed refresh backs off for the same expiry");
        gate.leave();
        assert_eq!(gate.holding(), 0);
    }

    #[test]
    fn arms_follow_the_ablation_and_the_plugin() {
        let dir = scratch("arms");
        let mut case = case_at(&dir);
        assert_eq!(arms_for(&case, Ablation::WithWithout, false), vec![Arm::With]);
        case.plugin_dirs = vec![dir.clone()];
        assert_eq!(arms_for(&case, Ablation::WithWithout, false), vec![Arm::With, Arm::Without]);
        assert_eq!(arms_for(&case, Ablation::None, false), vec![Arm::With]);
        case.context.history_file = Some("h.jsonl".into());
        assert_eq!(arms_for(&case, Ablation::WithWithout, true), vec![Arm::With]);
        assert_eq!(arms_for(&case, Ablation::WithWithout, false), vec![Arm::With, Arm::Without]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_child_runs_print_mode_with_fenced_tools() {
        let dir = scratch("args");
        let sandbox = Sandbox {
            root: dir.clone(),
            cwd: dir.join("home/cwd"),
            config_dir: dir.join("config"),
            home: dir.join("home"),
            out_dir: dir.join("out"),
            tmp_dir: dir.join("tmp"),
            operator_config_dir: dir.join("operator"),
        };
        let case_dir = dir.join("case");
        fs::create_dir_all(&case_dir).unwrap();
        let mut case = case_at(&case_dir);
        case.execution.append_system_prompt = Some("be brief".into());
        let args = child_args(&case, &sandbox, &["Read".into()], &["Agent".into()], Some("haiku"), Some(Path::new("/m.json")), &[], &fence::ReadScope::default()).unwrap();
        let rp = |path: &Path| fence::rule_path(path);
        assert_eq!(&args[..10], ["-p", "--output-format", "stream-json", "--verbose", "--max-turns", "4", "--permission-mode", "dontAsk", "--setting-sources", "user"]);
        assert!(args.contains(&"--model=haiku".to_string()));
        let allowed = args.iter().find(|arg| arg.starts_with("--allowed-tools=")).unwrap();
        assert!(allowed.contains(&format!("Read({}/**)", rp(&sandbox.home))));
        let denied = args.iter().find(|arg| arg.starts_with("--disallowed-tools=")).unwrap();
        assert!(denied.contains(&format!("Read({}/**)", rp(&sandbox.config_dir))));
        assert!(denied.contains(&format!("Edit({}/**)", rp(&case_dir))));
        assert!(denied.contains(&format!("Edit({})", rp(&sandbox.cwd.join(PUBLISH_DIR)))));
        assert!(denied.ends_with(",Agent") || denied.contains(",Agent,"));
        assert!(denied.contains(",Bash,"));
        assert_eq!(&args[args.len() - 2..], ["--append-system-prompt=be brief", "--mcp-config=/m.json"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_managed_plugin_lock_reads_enabled_plugins() {
        let list = policy_plugins(Some(&json!({ "tool@corp": false, "kit@market": true, "bare": true, "x@y": "yes" }))).unwrap();
        assert!(matches!(lock_outcome(Some(&list), "Tool", None), Lock::Locked(entry) if !entry.enabled));
        assert!(matches!(lock_outcome(Some(&list), "kit", Some("MARKET")), Lock::Admitted));
        assert!(matches!(lock_outcome(Some(&list), "kit", None), Lock::Locked(entry) if entry.enabled));
        assert!(matches!(lock_outcome(Some(&list), "other", None), Lock::Unmatched));
    }

    struct ScriptedRunner {
        stdout: String,
        code: i32,
        specs: Mutex<Vec<ChildSpec>>,
    }

    struct ScriptedChild {
        events: Vec<ChildEvent>,
    }

    impl ChildHandle for ScriptedChild {
        fn next_event(&mut self, _wait: Duration) -> ChildEvent {
            if self.events.is_empty() { ChildEvent::Idle } else { self.events.remove(0) }
        }
        fn kill(&mut self) {}
    }

    impl ChildRunner for ScriptedRunner {
        fn launch(&self, spec: &ChildSpec) -> io::Result<Box<dyn ChildHandle>> {
            self.specs.lock().unwrap().push(spec.clone());
            Ok(Box::new(ScriptedChild { events: vec![ChildEvent::Stdout(self.stdout.clone()), ChildEvent::Exit { code: Some(self.code), signal: None }] }))
        }
    }

    fn deps(runner: Arc<ScriptedRunner>, auth_ok: bool) -> RunDeps {
        let unavailable = || Arc::new(Unavailable("test".into()));
        RunDeps {
            runner,
            auth_preflight: Box::new(move || {
                Box::pin(async move { Preflight { ok: auth_ok, message: (!auth_ok).then(|| "no login".to_string()), warning: None } })
            }),
            judge: unavailable(),
            mock_model: unavailable(),
            git_preflight: Arc::new(|_: &BTreeMap<String, String>| Ok(())),
            self_command: vec!["/bin/claude-under-test".into()],
            credential: Arc::new(|_, _: &TokenGate| None),
        }
    }

    fn options(lines: Arc<Mutex<Vec<String>>>) -> SuiteOptions {
        let sink = lines.clone();
        let notices = lines;
        SuiteOptions {
            started_at: Utc::now(),
            runs: None,
            threshold: 1.0,
            concurrency: 1,
            max_cost_usd: None,
            ablation: Ablation::Auto,
            allow_tools: Vec::new(),
            disallow_tools: Vec::new(),
            model: None,
            judge_model: None,
            no_scaffold: true,
            keep_temp: false,
            keep_failed_runs: false,
            verbose: false,
            mocks: MocksMode::Off,
            allow_real_servers: false,
            artifact_publish: Some(false),
            allow_flag_overrides: Some(Vec::new()),
            eval_dir_segments: vec!["evals".into()],
            frame_root: None,
            interrupt: Arc::new(AtomicBool::new(false)),
            on_line: Arc::new(move |line: &str| sink.lock().unwrap().push(line.to_string())),
            on_notice: Arc::new(move |line: &str| notices.lock().unwrap().push(line.to_string())),
        }
    }

    const PASSING_TRACE: &str = concat!(
        r#"{"type":"system","subtype":"init","tools":["Read"],"plugins":[]}"#,
        "\n",
        r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"all done"}]}}"#,
        "\n",
        r#"{"type":"result","num_turns":1,"total_cost_usd":0.25,"is_error":false}"#,
        "\n",
    );

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_suite_runs_each_case_in_a_fresh_sandbox_and_grades_it() {
        let dir = scratch("suite");
        let case = case_at(&dir);
        let runner = Arc::new(ScriptedRunner { stdout: PASSING_TRACE.into(), code: 0, specs: Mutex::new(Vec::new()) });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let discovered = super::super::discover::Discovered { cases: vec![case], errors: Vec::new(), root: dir.clone(), suite: None };
        let outcome = run_suite(discovered, options(seen.clone()), &deps(runner.clone(), true)).await;
        let seen = seen.lock().unwrap().clone();
        assert_eq!(outcome.exit_code, 0, "{seen:?}");
        assert_eq!(outcome.ablation, Ablation::None);
        assert!(seen.contains(&"Plugin under test: none resolved \u{2014} cases run against baseline Claude Code".to_string()));
        assert!(seen.contains(&"  demo run 1/1: score 1.00  $0.25".to_string()), "{seen:?}");
        assert!(seen.iter().any(|line| line.starts_with("    \u{2713} says-done (weight 1): ")), "{seen:?}");
        assert!(seen.contains(&"\u{2713} demo  score 1.00  (1 run)  $0.25".to_string()), "{seen:?}");
        let specs = runner.specs.lock().unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].program, "/bin/claude-under-test");
        assert_eq!(specs[0].stdin, "say done");
        assert!(!specs[0].cwd.exists(), "the run directory is removed after the run");
        let (case, report) = &outcome.resolved_cases[0];
        assert_eq!((case.name.as_str(), report.runs.len(), report.score), ("demo", 1, 1.0));
        assert!(report.runs[0].started_at.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_auth_preflight_stops_before_any_run() {
        let dir = scratch("auth");
        let runner = Arc::new(ScriptedRunner { stdout: PASSING_TRACE.into(), code: 0, specs: Mutex::new(Vec::new()) });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let discovered = super::super::discover::Discovered { cases: vec![case_at(&dir)], errors: Vec::new(), root: dir.clone(), suite: None };
        let outcome = run_suite(discovered, options(seen.clone()), &deps(runner.clone(), false)).await;
        assert_eq!(outcome.exit_code, 2);
        assert!(outcome.auth_preflight_failed);
        assert_eq!(outcome.report.partial_reason, Some(PartialReason::AuthFailed));
        assert!(runner.specs.lock().unwrap().is_empty());
        let seen = seen.lock().unwrap().clone();
        assert!(seen.contains(&"\u{2717} authentication check failed before running any case \u{2014} every run would use this same credential: no login".to_string()), "{seen:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_cost_ceiling_skips_the_remaining_runs_and_exits_2() {
        let dir = scratch("ceiling");
        let mut case = case_at(&dir);
        case.runs = 3;
        let runner = Arc::new(ScriptedRunner { stdout: PASSING_TRACE.into(), code: 0, specs: Mutex::new(Vec::new()) });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut opts = options(seen.clone());
        opts.max_cost_usd = Some(0.2);
        let discovered = super::super::discover::Discovered { cases: vec![case], errors: Vec::new(), root: dir.clone(), suite: None };
        let outcome = run_suite(discovered, opts, &deps(runner.clone(), true)).await;
        assert_eq!(outcome.exit_code, 2);
        assert_eq!(runner.specs.lock().unwrap().len(), 1);
        let seen = seen.lock().unwrap().clone();
        assert!(seen.contains(&"\u{26a0} cost ceiling $0.2 hit; skipping remaining cases".to_string()), "{seen:?}");
        assert_eq!(outcome.report.partial_reason, Some(PartialReason::CostCeiling));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failing_child_is_kept_scored_zero_and_exits_1() {
        let dir = scratch("failing");
        let runner = Arc::new(ScriptedRunner { stdout: String::new(), code: 3, specs: Mutex::new(Vec::new()) });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut opts = options(seen.clone());
        opts.disallow_tools = vec!["Bash(rm:*)".into()];
        let discovered = super::super::discover::Discovered { cases: vec![case_at(&dir)], errors: Vec::new(), root: dir.clone(), suite: None };
        let outcome = run_suite(discovered, opts, &deps(runner.clone(), true)).await;
        assert_eq!(outcome.exit_code, 1);
        assert!(runner.specs.lock().unwrap().is_empty(), "a refused --disallow-tools entry runs no case");
        assert_eq!(outcome.errors[0].file, PathBuf::from("--disallow-tools"));
        assert!(outcome.errors[0].error.ends_with(" No case was run."));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let discovered = super::super::discover::Discovered { cases: vec![case_at(&dir)], errors: Vec::new(), root: dir.clone(), suite: None };
        let outcome = run_suite(discovered, options(seen.clone()), &deps(runner.clone(), true)).await;
        assert_eq!(outcome.exit_code, 1);
        let seen = seen.lock().unwrap().clone();
        assert!(seen.contains(&"  demo run 1/1: score 0.00  $0.00  error: exit 3: (no stderr)".to_string()), "{seen:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
