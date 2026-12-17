use crate::runner::session::redact;
use crate::runner::start::Log;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use crate::platform::OpenOptionsExt;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

pub(in crate::runner) const KILL_GRACE_MS: f64 = 5000.0;
const TAIL_MAX: usize = 512;
const EXIT_SETTLE_MS: u64 = 1000;
const AFTER_EXIT_MAX: usize = 65_536;
const PARTIAL_MAX: usize = 65_536;
const USER_MESSAGE: &str = "user-message: ";
const DEBUG_KEEP_MS: u128 = 300_000;
const UNKNOWN_PLATFORM: &str = "unknown";

#[derive(Clone, Debug)]
pub(super) struct Claims {
    pub jti: String,
    pub session_id: String,
    pub attempt: Value,
    pub spawn_reason: String,
    pub pool_id: String,
    pub account_id: String,
    pub account_email: String,
    pub server_time: String,
    pub repo_sources: Vec<(String, String)>,
    pub primary_repo_url: String,
    pub primary_repo_revision: String,
    pub correlation_id: String,
    pub client_platform: String,
}

impl Claims {
    fn to_json(&self) -> Value {
        json!({
            "jti": self.jti,
            "session_id": self.session_id,
            "attempt": self.attempt,
            "spawn_reason": self.spawn_reason,
            "pool_id": self.pool_id,
            "account_id": self.account_id,
            "account_email": self.account_email,
            "server_time": self.server_time,
            "repo_sources": self.sources_json(),
            "primary_repo_url": self.primary_repo_url,
            "primary_repo_revision": self.primary_repo_revision,
            "correlation_id": self.correlation_id,
            "client_platform": self.client_platform,
        })
    }

    fn sources_json(&self) -> Value {
        Value::Array(self.repo_sources.iter().map(|(url, revision)| json!({"url": url, "revision": revision})).collect())
    }
}

fn attempt(value: Option<&Value>) -> Value {
    match value {
        None | Some(Value::Null) => json!(0),
        Some(Value::Number(n)) => Value::Number(n.clone()),
        Some(Value::String(text)) => {
            let digits = text.len() <= 15 && (text == "0" || (text.starts_with(|c: char| ('1'..='9').contains(&c)) && text.bytes().all(|b| b.is_ascii_digit())));
            if digits {
                json!(text.parse::<u64>().unwrap_or(0))
            } else {
                json!(text)
            }
        }
        Some(other) => json!(other.to_string()),
    }
}

pub(super) fn claims(hint: &Value, server_time: Option<&str>) -> Claims {
    let order = hint.get("work_order_jwt").and_then(Value::as_str).and_then(crate::runner::start::jwt_payload).filter(Value::is_object).unwrap_or_else(|| json!({}));
    let text = |key: &str| order.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let audience = match order.get("aud") {
        Some(Value::Array(items)) => items.iter().find_map(Value::as_str).unwrap_or_default().to_string(),
        Some(Value::String(aud)) => aud.clone(),
        _ => String::new(),
    };
    let pool_id = match text("ccr:pool_id") {
        id if !id.is_empty() => id,
        _ if audience.starts_with("ccpool_") => audience,
        _ => String::new(),
    };
    let either = |first: &str, second: &str| match text(first) {
        value if !value.is_empty() => value,
        _ => text(second),
    };
    let hint_text = |key: &str| hint.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let repo_sources: Vec<(String, String)> = hint
        .get("sources")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|s| (s.get("url").and_then(Value::as_str).unwrap_or_default().to_string(), s.get("revision").and_then(Value::as_str).unwrap_or_default().to_string())).collect())
        .unwrap_or_default();
    let jti = match hint_text("jti") {
        jti if !jti.is_empty() => jti,
        _ => text("jti"),
    };
    Claims {
        jti,
        session_id: hint_text("session_uuid"),
        attempt: attempt(hint.get("attempt")),
        spawn_reason: hint_text("spawn_reason"),
        pool_id,
        account_id: either("ccr:spawn_account_id", "account_id"),
        account_email: either("ccr:spawn_account_email", "account_email"),
        server_time: server_time.unwrap_or_default().to_string(),
        primary_repo_url: repo_sources.first().map(|s| s.0.clone()).unwrap_or_default(),
        primary_repo_revision: repo_sources.first().map(|s| s.1.clone()).unwrap_or_default(),
        repo_sources,
        correlation_id: hint_text("correlation_id"),
        client_platform: hint_text("client_platform"),
    }
}

pub(super) fn spawn_reason(reason: &str) -> Option<&str> {
    let bytes = reason.as_bytes();
    let ok = (1..=63).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
        && (bytes.len() == 1 || bytes[bytes.len() - 1] != b'_');
    ok.then_some(reason)
}

fn client_platform(platform: &str) -> Option<&str> {
    let ok = !platform.is_empty()
        && platform != UNKNOWN_PLATFORM
        && platform.encode_utf16().count() <= 64
        && platform.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && !platform.starts_with('-')
        && platform != "."
        && platform != "..";
    ok.then_some(platform)
}

fn shown(text: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().take(128).collect();
    String::from_utf16_lossy(&units).chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') { c.to_string() } else { format!("\\u{{{:x}}}", c as u32) }).collect()
}

fn has_control(text: &str) -> bool {
    text.chars().any(|c| (c as u32) < 32 || (127..=159).contains(&(c as u32)) || c == '\u{2028}' || c == '\u{2029}')
}

fn git_url(url: &str) -> bool {
    static SCP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]*@[^:]+:").unwrap());
    url.starts_with("https://") || url.starts_with("http://") || url.starts_with("ssh://") || (!url.contains("://") && SCP.is_match(url))
}

fn revision(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('-')
        && !text.starts_with('/')
        && !text.contains("..")
        && !text.split('/').any(|part| part == "." || part.is_empty())
        && text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '+' | '@' | '-'))
}

fn safe(id: &str, name: &str) -> Result<(), String> {
    if crate::runner::api::safe_id(id) {
        Ok(())
    } else {
        Err(format!("Invalid {name}: contains unsafe characters or exceeds 256 characters"))
    }
}

fn tagged_session(id: &str) -> Option<String> {
    let hex = id.replace('-', "");
    if hex.len() != 32 {
        return None;
    }
    let mut value = u128::from_str_radix(&hex, 16).ok()?;
    const ALPHABET: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let mut digits = [b'1'; 22];
    let mut at = 21usize;
    while value > 0 {
        digits[at] = ALPHABET[(value % 58) as usize];
        value /= 58;
        if at == 0 {
            break;
        }
        at -= 1;
    }
    Some(format!("session_01{}", String::from_utf8_lossy(&digits)))
}

fn clean(text: &str) -> String {
    redact(text).chars().filter(|c| !matches!(*c as u32, 0x00..=0x08 | 0x0b..=0x1f | 0x7f)).collect()
}

#[derive(Clone, Debug, Default)]
pub(super) struct Outcome {
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub exec_error: bool,
    pub stderr_tail: String,
    pub user_message: Option<String>,
    pub duration_ms: u64,
}

pub(super) struct Run {
    pub hook_path: String,
    pub jwt: String,
    pub claims: Claims,
    pub labels: Vec<(String, Option<String>)>,
    pub timeout_ms: f64,
    pub debug_dir: Option<std::sync::Arc<DebugFiles>>,
    pub extra_env: Vec<(String, String)>,
    pub stop: CancellationToken,
    pub log: Log,
    pub kill_grace_ms: f64,
}

struct Output {
    jti: String,
    log: Log,
    partial: [Vec<u8>; 2],
    skip_line: [bool; 2],
    after_exit: bool,
    after_bytes: usize,
    tail: String,
    user_message: Option<String>,
}

impl Output {
    fn over(&self) -> bool {
        self.after_exit && self.after_bytes > AFTER_EXIT_MAX
    }

    fn lines(&mut self, text: Vec<u8>, stderr: bool) -> Vec<u8> {
        let mut pieces: Vec<&[u8]> = text.split(|b| *b == b'\n').collect();
        let rest = pieces.pop().unwrap_or_default().to_vec();
        for raw in pieces {
            let line = String::from_utf8_lossy(raw).into_owned();
            let seen = clean(&line);
            if self.after_exit {
                self.after_bytes += seen.len() + 1;
                if self.over() {
                    self.log.line(&format!(
                        "[runner:orchestrator] spawn-runner jti={}: a process the hook left running has written more than {} KB since the hook exited; its further output is not logged.",
                        self.jti,
                        AFTER_EXIT_MAX / 1024
                    ));
                    return Vec::new();
                }
                self.log.line(&format!("[runner:hook:spawn-runner:after-exit jti={}] {seen}", self.jti));
                continue;
            }
            self.log.line(&format!("[runner:hook:spawn-runner] {seen}"));
            if stderr {
                let hidden = redact(&line);
                if line.chars().count() < PARTIAL_MAX && line.starts_with(USER_MESSAGE) {
                    let message = line.strip_suffix('\r').unwrap_or(&line);
                    let plain = hidden == line && redact(message) == message && !has_control(message);
                    self.user_message = if plain { Some(message[USER_MESSAGE.len()..].trim().to_string()).filter(|m| !m.is_empty()) } else { None };
                    if !plain {
                        self.log.line(&format!(
                            "[runner:orchestrator] spawn-runner jti={}: the user-message line above was not sent to the session's user, because it holds a control character (such as a color) or looks as if it holds a secret.",
                            self.jti
                        ));
                    }
                }
                self.tail.push_str(&clean(&hidden));
                self.tail.push('\n');
                let count = self.tail.chars().count();
                if count > TAIL_MAX {
                    self.tail = self.tail.chars().skip(count - TAIL_MAX).collect();
                }
            }
        }
        rest
    }

    fn take(&mut self, index: usize, mut chunk: Vec<u8>) {
        if self.over() {
            return;
        }
        if self.skip_line[index] {
            let Some(at) = chunk.iter().position(|b| *b == b'\n') else { return };
            self.skip_line[index] = false;
            chunk.drain(..=at);
        }
        let mut text = std::mem::take(&mut self.partial[index]);
        text.extend_from_slice(&chunk);
        let mut rest = self.lines(text, index == 1);
        if rest.len() > PARTIAL_MAX {
            rest.drain(..rest.len() - PARTIAL_MAX);
        }
        self.partial[index] = rest;
    }

    fn finish(&mut self, closed: bool, ended: [bool; 2]) {
        for (index, name) in [(0usize, "stdout"), (1usize, "stderr")] {
            let left = std::mem::take(&mut self.partial[index]);
            if left.is_empty() {
                continue;
            }
            if closed || ended[index] {
                let mut text = left;
                text.push(b'\n');
                self.lines(text, index == 1);
                continue;
            }
            let length = String::from_utf8_lossy(&left).encode_utf16().count();
            self.log.line(&format!(
                "[runner:hook:spawn-runner] (The last {length}{} characters written to {name} are not shown: they did not end in a newline, and a process still has {name} open, so the line may be incomplete. End each message the hook writes with a newline.)",
                if left.len() >= PARTIAL_MAX { " or more" } else { "" }
            ));
            self.skip_line[index] = true;
        }
        self.after_exit = true;
    }
}

fn signal_tree(pid: Option<u32>, signal: i32) {
    if let Some(pid) = pid.filter(|p| *p > 1) {
        let _ = crate::platform::kill_tree(pid, signal);
    }
}

fn write_work_order(jti: &str, jwt: &str) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    let random = uuid::Uuid::new_v4();
    let random = &random.as_bytes()[..6];
    let path = crate::runtime_env::temp_dir().join(format!("work-order-{jti}-{}", random.iter().map(|b| format!("{b:02x}")).collect::<String>()));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
    if let Err(error) = file.write_all(jwt.as_bytes()) {
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

pub(super) struct DebugFiles {
    dir: String,
    written: std::sync::Mutex<Vec<(std::path::PathBuf, u64, u64)>>,
}

impl DebugFiles {
    pub(super) fn new(dir: String) -> Self {
        Self { dir, written: Default::default() }
    }

    pub(super) fn clean(&self) {
        use std::os::unix::fs::MetadataExt;
        for (path, dev, ino) in self.written.lock().unwrap().drain(..) {
            if std::fs::symlink_metadata(&path).is_ok_and(|m| m.dev() == dev && m.ino() == ino) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

impl Drop for DebugFiles {
    fn drop(&mut self) {
        self.clean();
    }
}

fn write_debug(files: &DebugFiles, claims: &Claims, jwt: &str, tail: &str, log: &Log) {
    let dir = &files.dir;
    let base = std::path::Path::new(dir).join(&claims.jti);
    let write = |suffix: &str, content: &str| -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;
        let path = std::path::PathBuf::from(format!("{}.{suffix}", base.display()));
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        let meta = file.metadata()?;
        files.written.lock().unwrap().push((path, meta.dev(), meta.ino()));
        file.write_all(content.as_bytes())
    };
    let pretty = serde_json::to_string_pretty(&claims.to_json()).unwrap_or_default();
    if let Err(error) = write("jwt", jwt).and_then(|()| write("json", &pretty)).and_then(|()| write("stderr", tail)) {
        log.debug(&format!("[runner:orchestrator] debug-dir write failed: {error}"));
    }
    static NAME: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.(jwt|json|stderr)$").unwrap());
    match std::fs::read_dir(dir) {
        Err(error) => log.debug(&format!("[runner:orchestrator] debug-dir prune failed: {error}")),
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !NAME.is_match(&name) {
                    continue;
                }
                let old = entry.metadata().ok().filter(std::fs::Metadata::is_file).and_then(|m| m.modified().ok()).and_then(|m| m.elapsed().ok()).is_some_and(|age| age.as_millis() > DEBUG_KEEP_MS);
                if old {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
}

pub(super) async fn run(mut spec: Run) -> Result<Outcome, String> {
    let claims = &mut spec.claims;
    safe(&claims.jti, "spawn-hint jti")?;
    if !claims.session_id.is_empty() {
        safe(&claims.session_id, "spawn-hint session_id")?;
    }
    if !claims.pool_id.is_empty() {
        safe(&claims.pool_id, "spawn-hint environment_id")?;
    }
    if !claims.account_id.is_empty() {
        safe(&claims.account_id, "spawn-hint account_id")?;
    }
    if has_control(&claims.account_email) {
        return Err("spawn-hint account_email: control character".into());
    }
    for (url, rev) in &claims.repo_sources {
        if !url.is_empty() && (!git_url(url) || has_control(url)) {
            return Err("spawn-hint repo_sources: unsafe git URL".into());
        }
        if !rev.is_empty() && !revision(rev) {
            return Err("spawn-hint repo_sources: unsafe revision".into());
        }
    }
    if has_control(&claims.correlation_id) || claims.correlation_id.starts_with('-') || claims.correlation_id.chars().any(char::is_whitespace) {
        return Err("spawn-hint correlation_id: unsafe value".into());
    }
    if has_control(&claims.server_time) {
        return Err("spawn-hint server_time: unsafe value".into());
    }
    if !claims.attempt.as_f64().is_some_and(|n| n.fract() == 0.0 && n >= 0.0) {
        return Err("spawn-hint attempt: unsafe value".into());
    }
    let platform = client_platform(&claims.client_platform).map(str::to_string);
    if !claims.client_platform.is_empty() && claims.client_platform != UNKNOWN_PLATFORM && platform.is_none() {
        let seen = shown(&claims.client_platform);
        spec.log.debug(&format!(
            "[runner:orchestrator] spawn-hint client_platform rejected by the env-export gate (CLAUDE_RUNNER_CLIENT_PLATFORM left unset): \"{seen}\" (len={})",
            claims.client_platform.encode_utf16().count()
        ));
        claims.client_platform = seen;
    }
    let reason = spawn_reason(&claims.spawn_reason).map(str::to_string);
    if !claims.spawn_reason.is_empty() && reason.is_none() {
        let seen = shown(&claims.spawn_reason);
        spec.log.debug(&format!(
            "[runner:orchestrator] spawn-hint spawn_reason rejected by the env-export gate (CLAUDE_RUNNER_SPAWN_REASON left unset): \"{seen}\" (len={})",
            claims.spawn_reason.encode_utf16().count()
        ));
        claims.spawn_reason = seen;
    }
    if spec.jwt.is_empty() || !spec.jwt.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
        return Err("spawn-hint work_order_jwt: unsafe character (not base64url + dot)".into());
    }
    let started = Instant::now();
    let order = write_work_order(&claims.jti, &spec.jwt).map_err(|error| error.to_string())?;
    spec.log.debug(&format!("[runner:orchestrator] spawn-runner jti={} workOrderFile={}", claims.jti, order.display()));
    let mut env: BTreeMap<String, String> = crate::runtime_env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())).collect();
    for (name, value) in &spec.extra_env {
        env.insert(name.clone(), value.clone());
    }
    env.remove("SELF_HOSTED_RUNNER_POOL_SECRET");
    env.remove("SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET");
    let mut put = |name: &str, value: Option<String>| match value {
        Some(value) => {
            env.insert(name.into(), value);
        }
        None => {
            env.remove(name);
        }
    };
    put("CLAUDE_RUNNER_WORK_ORDER_FILE", Some(order.to_string_lossy().into_owned()));
    put("CLAUDE_RUNNER_ORDER_ID", Some(claims.jti.clone()));
    put("CLAUDE_RUNNER_SESSION_ID", Some(tagged_session(&claims.session_id).unwrap_or_else(|| claims.session_id.clone())));
    put("CLAUDE_RUNNER_SESSION_UUID", Some(claims.session_id.clone()));
    put("CLAUDE_CODE_REMOTE_SESSION_UUID", Some(claims.session_id.clone()));
    put("CLAUDE_RUNNER_ATTEMPT", Some(claims.attempt.to_string()));
    put("CLAUDE_RUNNER_SPAWN_REASON", reason);
    put("CLAUDE_RUNNER_POOL_ID", Some(claims.pool_id.clone()));
    put("CLAUDE_RUNNER_ACCOUNT_EMAIL", Some(claims.account_email.clone()));
    put("CLAUDE_RUNNER_ACCOUNT_ID", Some(claims.account_id.clone()));
    put("CLAUDE_RUNNER_ORDER_SERVER_TIME", Some(claims.server_time.clone()));
    put("CLAUDE_RUNNER_PRIMARY_REPO_URL", Some(claims.primary_repo_url.clone()));
    put("CLAUDE_RUNNER_PRIMARY_REPO_REVISION", Some(claims.primary_repo_revision.clone()));
    put("CLAUDE_RUNNER_REPO_SOURCES", Some(if claims.repo_sources.is_empty() { String::new() } else { claims.sources_json().to_string() }));
    put("CLAUDE_RUNNER_CORRELATION_ID", Some(claims.correlation_id.clone()));
    put("CLAUDE_RUNNER_CLIENT_PLATFORM", platform);
    for (name, value) in &spec.labels {
        put(name, value.clone());
    }
    let outcome = watch(&spec, &env).await;
    if let Err(error) = std::fs::remove_file(&order) {
        spec.log.debug(&format!("[runner:orchestrator] failed to delete {}: {error}", order.display()));
    }
    let (exit_code, timed_out, exec_error, mut tail, user_message) = outcome;
    if timed_out && tail.is_empty() {
        tail = format!("spawn-runner hook timed out after {}ms", spec.timeout_ms);
    }
    if let Some(dir) = &spec.debug_dir {
        write_debug(dir, &spec.claims, &spec.jwt, &tail, &spec.log);
    }
    Ok(Outcome { ok: exit_code == Some(0) && !timed_out && !exec_error, exit_code, timed_out, exec_error, stderr_tail: tail, user_message, duration_ms: started.elapsed().as_millis() as u64 })
}

async fn watch(spec: &Run, env: &BTreeMap<String, String>) -> (Option<i32>, bool, bool, String, Option<String>) {
    let jti = spec.claims.jti.clone();
    let log = spec.log.clone();
    let mut command = crate::platform::command_async(&spec.hook_path);
    command.env_clear().envs(env).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let tail = if error.kind() == std::io::ErrorKind::NotFound {
                "spawn-runner hook missing (ENOENT)".to_string()
            } else {
                let code = match crate::platform::errno(&error) {
                    Some(libc::EACCES) => "EACCES".to_string(),
                    Some(libc::ENOEXEC) => "ENOEXEC".to_string(),
                    _ => error.to_string(),
                };
                format!("spawn-runner hook exec failed: spawn {} {code}", spec.hook_path)
            };
            return (None, false, true, tail, None);
        }
    };
    let pid = child.id();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(usize, Option<Vec<u8>>)>();
    fn pump<R: tokio::io::AsyncRead + Unpin + Send + 'static>(mut reader: R, index: usize, tx: tokio::sync::mpsc::UnboundedSender<(usize, Option<Vec<u8>>)>) {
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 8192];
            loop {
                match reader.read(&mut buffer).await {
                    Ok(0) | Err(_) => {
                        let _ = tx.send((index, None));
                        return;
                    }
                    Ok(n) => {
                        let _ = tx.send((index, Some(buffer[..n].to_vec())));
                    }
                }
            }
        });
    }
    let mut ended = [true, true];
    if let Some(out) = child.stdout.take() {
        ended[0] = false;
        pump(out, 0, tx.clone());
    }
    if let Some(err) = child.stderr.take() {
        ended[1] = false;
        pump(err, 1, tx.clone());
    }
    drop(tx);
    let mut output = Output { jti: jti.clone(), log: log.clone(), partial: [Vec::new(), Vec::new()], skip_line: [false, false], after_exit: false, after_bytes: 0, tail: String::new(), user_message: None };
    let grace = Duration::from_millis(spec.kill_grace_ms as u64);
    let far = || Instant::now() + Duration::from_secs(86_400 * 365);
    let mut timeout_at = Some(Instant::now() + Duration::from_millis(spec.timeout_ms as u64));
    let mut kill_at: Option<Instant> = None;
    let mut abandon_at: Option<Instant> = None;
    let mut abort_kill_at: Option<Instant> = None;
    let mut settle_at: Option<Instant> = None;
    let mut watching_stop = true;
    let mut term_sent = false;
    let mut timed_out = false;
    let mut exited = false;
    let mut code: Option<i32> = None;
    let sigterm = |reason: String, term_sent: &mut bool| {
        let first = !*term_sent;
        *term_sent = true;
        log.line(&if first { format!("{reason}, sending SIGTERM to process tree") } else { format!("{reason}; its process tree was already sent SIGTERM, so it is not sent another") });
        if first {
            signal_tree(pid, libc::SIGTERM);
        }
    };
    let closed = loop {
        let next = [timeout_at, kill_at, abandon_at, abort_kill_at, settle_at].into_iter().flatten().min().unwrap_or_else(far);
        tokio::select! {
            received = rx.recv(), if !(ended[0] && ended[1]) => match received {
                Some((index, Some(chunk))) => output.take(index, chunk),
                Some((index, None)) => ended[index] = true,
                None => ended = [true, true],
            },
            status = child.wait(), if !exited => {
                exited = true;
                let status = status.ok();
                code = status.and_then(|s| s.code());
                let by_signal = status.is_some_and(|s| s.code().is_none());
                if !term_sent && !by_signal {
                    timeout_at = None;
                    watching_stop = false;
                    settle_at = Some(Instant::now() + Duration::from_millis(EXIT_SETTLE_MS));
                }
            },
            _ = spec.stop.cancelled(), if watching_stop => {
                watching_stop = false;
                sigterm(format!("[runner:orchestrator] spawn-runner jti={jti} aborted by shutdown"), &mut term_sent);
                abort_kill_at = Some(Instant::now() + grace);
            },
            _ = tokio::time::sleep_until(next.into()) => {
                let now = Instant::now();
                if timeout_at.is_some_and(|at| at <= now) {
                    timeout_at = None;
                    timed_out = true;
                    sigterm(format!("[runner:orchestrator] spawn-runner jti={jti} timed out after {}ms", spec.timeout_ms), &mut term_sent);
                    kill_at = Some(now + grace);
                }
                if kill_at.is_some_and(|at| at <= now) {
                    kill_at = None;
                    signal_tree(pid, libc::SIGKILL);
                    abandon_at = Some(now + grace);
                }
                if abort_kill_at.is_some_and(|at| at <= now) {
                    abort_kill_at = None;
                    signal_tree(pid, libc::SIGKILL);
                }
                if abandon_at.is_some_and(|at| at <= now) {
                    if !exited {
                        log.line(&format!(
                            "[runner:orchestrator] spawn-runner jti={jti} did not exit after SIGKILL within {}ms (likely D-state); abandoning child and resolving as timed out",
                            spec.kill_grace_ms
                        ));
                    }
                    break false;
                }
                if settle_at.is_some_and(|at| at <= now) {
                    break false;
                }
            },
        }
        if exited && ended[0] && ended[1] {
            break true;
        }
    };
    output.finish(closed, ended);
    if !closed {
        if exited {
            log.line(&format!(
                "[runner:orchestrator] spawn-runner jti={jti} exited, but a process it started still has the hook's stdout or stderr open. Up to {} KB more of that output is logged as [runner:hook:spawn-runner:after-exit jti={jti}]. Send a runner's output to a file: once the orchestrator exits, writes there fail.",
                AFTER_EXIT_MAX / 1024
            ));
        }
        let tail = output.tail.clone();
        let message = output.user_message.clone();
        tokio::spawn(async move {
            while let Some((index, chunk)) = rx.recv().await {
                if let Some(chunk) = chunk {
                    output.take(index, chunk);
                }
                if output.over() {
                    return;
                }
            }
        });
        return (code, timed_out, false, tail, message);
    }
    (code, timed_out, false, output.tail, output.user_message)
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Allowed {
    Words(Vec<String>),
    Range(u64, u64),
}

pub(super) fn parse_label(text: &str) -> Result<(String, Allowed), String> {
    static LABEL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[a-z][a-z0-9]*(?:_[a-z0-9]+)*$").unwrap());
    static WORD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9]+(?:[._-][A-Za-z0-9]+)*$").unwrap());
    static RANGE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(0|[1-9][0-9]{0,8})\.\.(0|[1-9][0-9]{0,8})$").unwrap());
    static RESERVED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:any|[0-9]+-[0-9]+)$").unwrap());
    let mut parts = text.split('=');
    let (label, values) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    if LABEL.is_match(label) && parts.next().is_none() {
        match RANGE.captures(values) {
            None => {
                let words: Vec<&str> = values.split(',').collect();
                if words.iter().all(|w| WORD.is_match(w) && !RESERVED.is_match(w)) {
                    return Ok((label.into(), Allowed::Words(words.into_iter().map(str::to_string).collect())));
                }
            }
            Some(found) => {
                let (low, high) = (found[1].parse::<u64>().unwrap_or(0), found[2].parse::<u64>().unwrap_or(0));
                if low <= high {
                    return Ok((label.into(), Allowed::Range(low, high)));
                }
            }
        }
    }
    Err(format!(
        "--hook-label cannot read \"{text}\". It takes words, as in size=small,large, or a range from low to high, as in cpus=1..64, of up to nine digits with no leading zero. A label: lower-case letters and digits, single \"_\" between, first a letter. A word: letters and digits, single \".\", \"_\" or \"-\" between, not \"any\" or 1-64."
    ))
}

fn allows(allowed: &Allowed, value: &Value) -> bool {
    let Some(text) = value.as_str() else { return false };
    match allowed {
        Allowed::Range(low, high) => {
            let digits = text == "0" || (text.len() <= 9 && text.starts_with(|c: char| ('1'..='9').contains(&c)) && text.bytes().all(|b| b.is_ascii_digit()));
            digits && text.parse::<u64>().is_ok_and(|n| n >= *low && n <= *high)
        }
        Allowed::Words(words) => words.iter().any(|w| w == text),
    }
}

#[derive(Debug)]
pub(super) struct LabelRefused {
    pub label: String,
}

impl LabelRefused {
    pub(super) fn message(&self) -> String {
        format!("the session's label \"{}\" has a value that --hook-label does not allow", self.label)
    }

    pub(super) fn user_message(&self) -> String {
        format!(
            "This environment does not allow the value this session has for \"{}\". You can start a new session with another value. Or ask an environment admin to allow this one, then send a new message here.",
            self.label
        )
    }
}

pub(super) fn labels(rules: &[(String, Allowed)], metadata: Option<&Value>) -> Result<Vec<(String, Option<String>)>, LabelRefused> {
    let mut out = Vec::new();
    for (label, allowed) in rules {
        let value = metadata.and_then(|m| m.get(label)).and_then(|entry| entry.get("value"));
        if let Some(value) = value {
            if !allows(allowed, value) {
                return Err(LabelRefused { label: label.clone() });
            }
        }
        out.push((format!("CLAUDE_RUNNER_META_{}", label.to_uppercase()), value.and_then(Value::as_str).map(str::to_string)));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_labels_read_words_and_ranges_and_gate_the_session_value() {
        assert_eq!(parse_label("size=small,large").unwrap(), ("size".into(), Allowed::Words(vec!["small".into(), "large".into()])));
        assert_eq!(parse_label("cpus=1..64").unwrap(), ("cpus".into(), Allowed::Range(1, 64)));
        for bad in ["size", "Size=a", "size=any", "size=1-64", "cpus=64..1", "cpus=01..2", "a=b=c", "size=a,,b"] {
            let error = parse_label(bad).unwrap_err();
            assert!(error.starts_with(&format!("--hook-label cannot read \"{bad}\". It takes words")), "{error}");
        }
        let rules = vec![parse_label("size=small,large").unwrap(), parse_label("cpus=1..64").unwrap()];
        let metadata = json!({"size": {"value": "small"}, "cpus": {"value": "8"}});
        assert_eq!(
            labels(&rules, Some(&metadata)).unwrap(),
            vec![("CLAUDE_RUNNER_META_SIZE".into(), Some("small".into())), ("CLAUDE_RUNNER_META_CPUS".into(), Some("8".into()))]
        );
        assert_eq!(labels(&rules, None).unwrap(), vec![("CLAUDE_RUNNER_META_SIZE".into(), None), ("CLAUDE_RUNNER_META_CPUS".into(), None)]);
        let refused = labels(&rules, Some(&json!({"cpus": {"value": "65"}}))).unwrap_err();
        assert_eq!(refused.message(), "the session's label \"cpus\" has a value that --hook-label does not allow");
        assert!(labels(&rules, Some(&json!({"cpus": {"value": "08"}}))).is_err());
        assert!(labels(&rules, Some(&json!({"size": {"value": 3}}))).is_err());
    }

    #[test]
    fn a_session_uuid_becomes_its_tagged_id() {
        assert_eq!(tagged_session("00000000-0000-0000-0000-000000000000").as_deref(), Some("session_011111111111111111111111"));
        assert_eq!(tagged_session("00000000-0000-0000-0000-00000000003a").as_deref(), Some("session_011111111111111111111121"));
        assert_eq!(tagged_session("not-a-uuid"), None);
    }

    #[test]
    fn debug_cleanup_only_unlinks_our_own_files() {
        let root = crate::util::test_kit::scratch("orchestrator-debug");
        let files = DebugFiles::new(root.to_string_lossy().into_owned());
        let mut hint = claims(&json!({}), None);
        hint.jti = "order".into();
        write_debug(&files, &hint, "test", "tail", &Log::quiet());
        assert!(root.join("order.jwt").is_file());
        std::fs::write(root.join("replacement"), "other").unwrap();
        std::fs::rename(root.join("replacement"), root.join("order.json")).unwrap();
        drop(files);
        assert!(!root.join("order.jwt").exists());
        assert!(!root.join("order.stderr").exists());
        assert_eq!(std::fs::read_to_string(root.join("order.json")).unwrap(), "other");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn claims_come_from_the_work_order_and_the_hint() {
        use base64::Engine;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"jti":"j-order","aud":["ccpool_1"],"ccr:spawn_account_email":"a@b.c","account_id":"acct_1"}"#);
        let hint = json!({"work_order_jwt": format!("h.{payload}.s"), "session_uuid": "s1", "attempt": "3", "sources": [{"url": "https://github.com/a/b", "revision": "main"}]});
        let claims = claims(&hint, Some("Tue, 01 Dec 2026 00:00:00 GMT"));
        assert_eq!(claims.jti, "j-order");
        assert_eq!(claims.pool_id, "ccpool_1");
        assert_eq!(claims.account_email, "a@b.c");
        assert_eq!(claims.account_id, "acct_1");
        assert_eq!(claims.attempt, json!(3));
        assert_eq!(claims.primary_repo_url, "https://github.com/a/b");
        assert_eq!(attempt(Some(&json!("03"))), json!("03"));
    }
}
