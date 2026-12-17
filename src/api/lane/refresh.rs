use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::future::Future;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use futures_util::future::{BoxFuture, FutureExt, Shared, WeakShared};
use parking_lot::Mutex;
use tokio::sync::watch;

use super::{Creds, Lane};

mod aws;
pub(crate) use aws::AWS_SOURCE_WARNING;

pub(crate) const AWS_AUTH_REFRESH: &str = "awsAuthRefresh";
pub(crate) const AWS_CREDENTIAL_EXPORT: &str = "awsCredentialExport";
pub(crate) const GCP_AUTH_REFRESH: &str = "gcpAuthRefresh";

const REFRESH_TIMEOUT: Duration = Duration::from_secs(180);
const EXPORT_TIMEOUT: Duration = Duration::from_secs(600);
const AWS_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);
const HELPER_LIFETIME: Duration = Duration::from_secs(3600);
const EXPIRY_MARGIN: Duration = Duration::from_secs(300);
const EXPIRY_SLACK: Duration = Duration::from_secs(60);
const GCP_LIFETIME: Duration = Duration::from_secs(3600);
const GCP_CHECK_TIMEOUT: Duration = Duration::from_millis(5000);
const STS_TIMEOUT: Duration = Duration::from_millis(30_000);
const STATUS_DISMISS_AFTER: Duration = Duration::from_millis(15_000);
const STATUS_ENTRY_LIMIT: usize = 4000;
const STATUS_ENTRIES: usize = 200;

const AWS_TIMED_OUT: &str = "AWS auth refresh timed out after 3 minutes. Run your auth command manually in a separate terminal.";
const AWS_FAILED: &str = "Error running awsAuthRefresh (in settings or ~/.claude.json):";
const GCP_TIMED_OUT: &str = "GCP auth refresh timed out after 3 minutes. Run your auth command manually in a separate terminal.";
const GCP_FAILED: &str = "Error running gcpAuthRefresh (in settings or ~/.claude.json):";
const EXPORT_FAILED: &str = "Error getting AWS credentials from awsCredentialExport (in settings or ~/.claude.json):";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AuthStatus {
    pub(crate) authenticating: bool,
    pub(crate) output: Vec<String>,
    pub(crate) error: Option<String>,
    pub(crate) error_source: Option<&'static str>,
}

impl AuthStatus {
    pub(crate) fn shown(&self) -> Option<(&[String], Option<&str>)> {
        if !self.authenticating && self.error.is_none() {
            return None;
        }
        let tail = &self.output[self.output.len().saturating_sub(5)..];
        Some((tail, self.error.as_deref()))
    }
}

struct StatusCell {
    tx: watch::Sender<AuthStatus>,
    epoch: AtomicU64,
}

static STATUS: LazyLock<StatusCell> =
    LazyLock::new(|| StatusCell { tx: watch::channel(AuthStatus::default()).0, epoch: AtomicU64::new(0) });

fn status_cell() -> &'static StatusCell {
    &STATUS
}

pub(crate) fn subscribe() -> watch::Receiver<AuthStatus> {
    status_cell().tx.subscribe()
}

pub(crate) fn auth_status_frame(status: &AuthStatus, session_id: &str) -> serde_json::Value {
    let mut frame = serde_json::json!({
        "type": "auth_status",
        "isAuthenticating": status.authenticating,
        "output": status.output,
    });
    if let Some(error) = &status.error {
        frame["error"] = serde_json::json!(error);
    }
    if let Some(source) = status.error_source {
        frame["error_source"] = serde_json::json!(source);
    }
    frame["uuid"] = serde_json::json!(uuid::Uuid::new_v4().to_string());
    frame["session_id"] = serde_json::json!(session_id);
    frame
}

pub(crate) fn stream_auth_status(session_id: String) {
    let mut changes = subscribe();
    tokio::spawn(async move {
        let current = changes.borrow_and_update().clone();
        if current != AuthStatus::default() {
            let _ = crate::output::emit(&auth_status_frame(&current, &session_id));
        }
        while changes.changed().await.is_ok() {
            let status = changes.borrow_and_update().clone();
            let _ = crate::output::emit(&auth_status_frame(&status, &session_id));
        }
    });
}

fn status_start() {
    let cell = status_cell();
    cell.epoch.fetch_add(1, Ordering::SeqCst);
    cell.tx.send_replace(AuthStatus { authenticating: true, ..AuthStatus::default() });
}

fn status_output(text: &str) {
    let entry = status_entry(text);
    if entry.is_empty() {
        return;
    }
    status_cell().tx.send_modify(|status| {
        let keep = STATUS_ENTRIES - 1;
        if status.output.len() > keep {
            status.output.drain(..status.output.len() - keep);
        }
        status.output.push(entry);
    });
}

fn status_error(text: &str, source: Option<&'static str>) {
    let entry = status_entry(text);
    if entry.is_empty() {
        return;
    }
    status_cell().tx.send_modify(|status| {
        status.error = Some(entry);
        status.error_source = source;
    });
}

fn status_end(success: bool) {
    let cell = status_cell();
    let epoch = cell.epoch.fetch_add(1, Ordering::SeqCst) + 1;
    if success {
        cell.tx.send_replace(AuthStatus::default());
        return;
    }
    cell.tx.send_modify(|status| status.authenticating = false);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            tokio::time::sleep(STATUS_DISMISS_AFTER).await;
            if status_cell().epoch.load(Ordering::SeqCst) == epoch {
                status_dismiss();
            }
        });
    }
}

fn status_dismiss() {
    let cell = status_cell();
    cell.epoch.fetch_add(1, Ordering::SeqCst);
    cell.tx.send_replace(AuthStatus::default());
}

pub(crate) fn status_entry(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            } else {
                chars.next();
            }
            continue;
        }
        if ch.is_control() && ch != '\n' && ch != '\t' {
            continue;
        }
        clean.push(ch);
    }
    let clean = clean.trim();
    if clean.chars().count() <= STATUS_ENTRY_LIMIT {
        return clean.to_string();
    }
    let head: String = clean.chars().take(STATUS_ENTRY_LIMIT - 1).collect();
    let cut = head
        .rfind(char::is_whitespace)
        .map(|at| head[..at].trim_end().to_string())
        .filter(|word| word.chars().count() > STATUS_ENTRY_LIMIT / 2);
    format!("{}\u{2026}", cut.unwrap_or_else(|| head.trim_end().to_string()))
}

fn host_managed() -> bool {
    crate::runtime_env::var_os("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST").is_some_and(|value| !value.is_empty())
}

fn flag(name: &str) -> bool {
    crate::config::env_flag(name).unwrap_or(false)
}

fn configured(setting: &str) -> Option<String> {
    if host_managed() {
        return None;
    }
    crate::config::merged_setting(setting)
        .and_then(|value| value.as_str().map(str::to_string))
        .filter(|command| !command.is_empty())
}

fn named_by_folder(setting: &str, command: &str) -> bool {
    crate::helper_trust::named_by_folder(&crate::config::settings_sources(), setting, command)
}

fn folder_trusted() -> bool {
    std::env::current_dir().is_ok_and(|cwd| crate::config::project_trusted(&cwd))
}

fn may_run(setting: &str, command: &str) -> bool {
    if crate::helper_trust::refused(setting, command) {
        return false;
    }
    if named_by_folder(setting, command) && crate::transcript::interactive() && !folder_trusted() {
        crate::skills::debug_log_at("ERROR", &format!("{setting} invoked before trust check"));
        return false;
    }
    true
}

fn config_probe(setting: &str) -> bool {
    if crate::runtime_env::var_os("CLAUDE_CODE_CONFIG_PROBE").is_some_and(|value| !value.is_empty()) {
        crate::skills::debug_log_line(&format!("Skipping {setting} in the IDE config probe"));
        return true;
    }
    false
}

fn report(text: &str, detail: Option<&str>) {
    use std::io::IsTerminal;
    let red = if crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) > 0 {
        format!("\x1b[31m{text}\x1b[39m")
    } else {
        text.to_string()
    };
    match detail {
        Some(detail) => crate::console::error(&format!("{red} {detail}")),
        None => crate::console::error(&red),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    Ok,
    Failed,
    TimedOut,
    Signalled,
}

struct RunningCommand {
    pid: Option<u32>,
    done: bool,
}

impl Drop for RunningCommand {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        signal_group(self.pid);
        status_dismiss();
    }
}

fn signal_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        // A gone group is an `ESRCH`; on Windows the tree ends.
        let _ = crate::platform::kill_group(pid, crate::platform::SIGTERM);
    }
}

async fn pump(mut pipe: impl tokio::io::AsyncRead + Unpin, setting: &'static str, errors: bool) {
    use tokio::io::AsyncReadExt;
    let mut buffer = vec![0u8; 8192];
    while let Ok(read) = pipe.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        let chunk = String::from_utf8_lossy(&buffer[..read]);
        let chunk = chunk.trim();
        if chunk.is_empty() {
            continue;
        }
        if errors {
            status_error(chunk, Some(setting));
            crate::skills::debug_log_at("ERROR", chunk);
        } else {
            status_output(chunk);
            crate::skills::debug_log_line(chunk);
        }
    }
}

async fn run_refresh(setting: &'static str, command: &str) -> Ended {
    status_start();
    let mut child = crate::platform::shell::node_shell_async(command);
    child
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Ok(cwd) = std::env::current_dir() {
        child.current_dir(cwd);
    }
    crate::platform::process_group_async(&mut child);
    let Ok(mut child) = child.spawn() else {
        status_end(false);
        return Ended::Failed;
    };
    let mut running = RunningCommand { pid: child.id(), done: false };
    let stdout = child.stdout.take().map(|pipe| pump(pipe, setting, false));
    let stderr = child.stderr.take().map(|pipe| pump(pipe, setting, true));
    let output = async {
        tokio::join!(
            async {
                if let Some(stdout) = stdout {
                    stdout.await;
                }
            },
            async {
                if let Some(stderr) = stderr {
                    stderr.await;
                }
            },
        );
    };
    let waited = tokio::time::timeout(REFRESH_TIMEOUT, async {
        output.await;
        child.wait().await
    })
    .await;
    let ended = match waited {
        Ok(Ok(exit)) if exit.success() => Ended::Ok,
        Ok(Ok(exit)) if signalled(&exit) => Ended::Signalled,
        Ok(_) => Ended::Failed,
        Err(_) => {
            signal_group(running.pid);
            Ended::TimedOut
        }
    };
    running.done = true;
    status_end(ended == Ended::Ok);
    ended
}

fn signalled(exit: &std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        matches!(exit.signal(), Some(libc::SIGINT | libc::SIGHUP | libc::SIGTERM))
    }
    #[cfg(not(unix))]
    {
        let _ = exit;
        false
    }
}

type Flight<T> = Shared<BoxFuture<'static, T>>;

struct Entry<T> {
    value: T,
    at: Instant,
    lifetime: Duration,
    refreshing: bool,
}

struct Memo<T: Clone> {
    entry: Mutex<Option<Entry<T>>>,
    pending: Mutex<Option<WeakShared<BoxFuture<'static, T>>>>,
}

impl<T: Clone + Send + Sync + 'static> Memo<T> {
    const fn new() -> Memo<T> {
        Memo { entry: Mutex::new(None), pending: Mutex::new(None) }
    }

    fn clear(&self) {
        *self.entry.lock() = None;
        *self.pending.lock() = None;
    }

    fn store(&'static self, value: T, lifetime: Duration) {
        *self.entry.lock() = Some(Entry { value, at: Instant::now(), lifetime, refreshing: false });
    }

    async fn get(
        &'static self,
        compute: fn() -> BoxFuture<'static, T>,
        lifetime: fn(&T) -> Duration,
    ) -> T {
        let stale = {
            let mut entry = self.entry.lock();
            match entry.as_mut() {
                Some(entry) if entry.at.elapsed() <= entry.lifetime || entry.refreshing => return entry.value.clone(),
                Some(entry) => {
                    entry.refreshing = true;
                    Some(entry.value.clone())
                }
                None => None,
            }
        };
        if let Some(stale) = stale {
            // Behind the stale answer: nobody waits, so the run is its own.
            let run = compute();
            tokio::spawn(async move {
                let value = run.await;
                self.store(value.clone(), lifetime(&value));
            });
            return stale;
        }
        let flight: Flight<T> = {
            let mut pending = self.pending.lock();
            match pending.as_ref().and_then(WeakShared::upgrade) {
                Some(flight) => flight,
                None => {
                    let run = compute();
                    let flight = async move {
                        let value = run.await;
                        self.store(value.clone(), lifetime(&value));
                        value
                    }
                    .boxed()
                    .shared();
                    *pending = flight.downgrade();
                    flight
                }
            }
        };
        flight.await
    }
}

struct Aws {
    last_refresh_at: Mutex<Option<Instant>>,
    helper: Memo<Option<Exported>>,
    refreshed: AtomicU64,
}

static AWS: Aws = Aws { last_refresh_at: Mutex::new(None), helper: Memo::new(), refreshed: AtomicU64::new(0) };

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Exported {
    pub(crate) creds: Creds,
    pub(crate) expires_at_ms: Option<i64>,
}

fn helper_lifetime(expires_at_ms: Option<i64>, now_ms: i64) -> Duration {
    let Some(expires) = expires_at_ms else { return HELPER_LIFETIME };
    let left = expires - now_ms;
    let floor = (EXPIRY_MARGIN + EXPIRY_SLACK).as_millis() as i64;
    if left <= floor {
        return HELPER_LIFETIME;
    }
    Duration::from_millis((left - EXPIRY_MARGIN.as_millis() as i64) as u64)
}

fn sts_client(host: &str, get: &dyn Fn(&str) -> Option<String>) -> Option<reqwest::Client> {
    let mut builder = crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder())
        .timeout(STS_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if let Some(proxy) = crate::ws::proxy_for(host, 443, get) {
        builder = builder.proxy(reqwest::Proxy::https(proxy).ok()?);
    }
    builder.build().ok()
}

async fn assume_profile() -> Option<Exported> {
    let profile = super::env("AWS_PROFILE");
    if profile.is_none() && super::env_creds().is_some() {
        return None;
    }
    let fields = crate::onboarding::provider::aws_profile(profile.as_deref().unwrap_or("default"));
    let get = |key: &str| fields.iter().rev().find(|(name, _)| name == key).map(|(_, value)| value.as_str());
    let arn = get("role_arn")?;
    if get("mfa_serial").is_some() || get("web_identity_token_file").is_some() {
        return None;
    }
    let source = match (get("source_profile"), get("credential_source")) {
        (Some(name), None) => super::profile_creds(name)?,
        (None, Some("Environment")) => super::env_creds()?,
        _ => return None,
    };
    let region = super::aws_region();
    if region.is_empty() || !region.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-') {
        return None;
    }
    let suffix = if region.starts_with("cn-") { "amazonaws.com.cn" } else { "amazonaws.com" };
    let host = format!("sts.{region}.{suffix}");
    let client = sts_client(&host, &|key| crate::runtime_env::var(key).ok())?;
    let session = get("role_session_name").map(str::to_owned).unwrap_or_else(|| format!("aws-sdk-js-{}", chrono::Utc::now().timestamp_millis()));
    let (creds, expires) = crate::gateway::aws::Role::assume_role(
        &client, &format!("https://{host}"), &region, &source, arn, &session, get("external_id"),
    ).await.ok()?;
    Some(Exported { creds, expires_at_ms: Some(expires.timestamp_millis()) })
}

async fn caller_identity_valid() -> bool {
    let Some(creds) = super::chain_creds() else { return false };
    let region = super::aws_region();
    let host = format!("sts.{region}.amazonaws.com");
    let body = b"Action=GetCallerIdentity&Version=2011-06-15";
    let headers = vec![
        ("content-type".to_string(), "application/x-www-form-urlencoded; charset=utf-8".to_string()),
        ("host".to_string(), host.clone()),
    ];
    let (authorization, date) = super::sign(&creds, &region, "sts", "POST", "/", &headers, body);
    let Some(client) = sts_client(&host, &|key| crate::runtime_env::var(key).ok()) else {
        return false;
    };
    let mut request = client
        .post(format!("https://{host}/"))
        .header("content-type", "application/x-www-form-urlencoded; charset=utf-8")
        .header("authorization", authorization)
        .header("x-amz-date", date)
        .header("x-amz-content-sha256", super::payload_hash(body))
        .body(body.to_vec());
    if let Some(token) = &creds.session_token {
        request = request.header("x-amz-security-token", token);
    }
    let resolve = Duration::from_millis(crate::env_registry::env_int("CLAUDE_CODE_AWS_CHAIN_RESOLVE_TIMEOUT_MS").unwrap_or(60_000) as u64);
    matches!(tokio::time::timeout(resolve, request.send()).await, Ok(Ok(response)) if response.status().is_success())
}

async fn refresh_aws(aws: &Aws, command: String, identity_valid: impl Future<Output = bool>) -> bool {
    crate::skills::debug_log_line("Fetching AWS caller identity for AWS auth refresh command");
    if identity_valid.await {
        crate::skills::debug_log_line("Fetched AWS caller identity, skipping AWS auth refresh command");
        return false;
    }
    if aws.last_refresh_at.lock().is_some_and(|at| at.elapsed() < AWS_REFRESH_COOLDOWN) {
        return false;
    }
    crate::skills::debug_log_line("Running AWS auth refresh command");
    let ended = run_refresh(AWS_AUTH_REFRESH, &command).await;
    *aws.last_refresh_at.lock() = Some(Instant::now());
    match ended {
        Ended::Ok => {
            crate::skills::debug_log_line("AWS auth refresh completed successfully");
            aws.refreshed.fetch_add(1, Ordering::SeqCst);
            true
        }
        Ended::TimedOut => {
            report(AWS_TIMED_OUT, None);
            false
        }
        Ended::Failed => {
            report(AWS_FAILED, None);
            false
        }
        Ended::Signalled => false,
    }
}

fn sts_credentials(value: &serde_json::Value) -> Option<&serde_json::Value> {
    let shaped = |value: &serde_json::Value| {
        ["AccessKeyId", "SecretAccessKey", "SessionToken"]
            .iter()
            .all(|key| value.get(key).and_then(serde_json::Value::as_str).is_some())
    };
    if !value.is_object() {
        return None;
    }
    match value.get("Credentials") {
        Some(inner) if shaped(inner) => Some(inner),
        _ if shaped(value) => Some(value),
        _ => None,
    }
}

pub(crate) fn parse_export(stdout: &str) -> Result<Exported, String> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).map_err(|error| error.to_string())?;
    let credentials = sts_credentials(&value).ok_or("awsCredentialExport did not return valid AWS STS output structure")?;
    let text = |key: &str| credentials.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
    let expires_at_ms = credentials
        .get("Expiration")
        .and_then(serde_json::Value::as_str)
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.timestamp_millis());
    Ok(Exported {
        creds: Creds { access_key: text("AccessKeyId"), secret_key: text("SecretAccessKey"), session_token: Some(text("SessionToken")) },
        expires_at_ms,
    })
}

async fn export_aws(command: String) -> Option<Exported> {
    crate::skills::debug_log_line("Running AWS credential export command");
    let mut child = crate::platform::shell::node_shell_async(&command);
    child.stdin(std::process::Stdio::null()).kill_on_drop(true);
    if let Ok(cwd) = std::env::current_dir() {
        child.current_dir(cwd);
    }
    let result = match tokio::time::timeout(EXPORT_TIMEOUT, child.output()).await {
        Err(_) => Err("awsCredentialExport timed out after 10 minutes".to_string()),
        Ok(Ok(output)) if output.status.success() && !output.stdout.is_empty() => parse_export(&String::from_utf8_lossy(&output.stdout)),
        Ok(_) => Err("awsCredentialExport did not return a valid value".to_string()),
    };
    match result {
        Ok(exported) => {
            crate::skills::debug_log_line("AWS credentials retrieved from awsCredentialExport");
            Some(exported)
        }
        Err(message) => {
            report(EXPORT_FAILED, Some(&message));
            None
        }
    }
}

fn aws_helper() -> BoxFuture<'static, Option<Exported>> {
    async {
        let started = Instant::now();
        crate::skills::debug_log_line("[API:auth] AWS credential resolve start");
        if let Some(command) = configured(AWS_AUTH_REFRESH) {
            if !config_probe(AWS_AUTH_REFRESH) && may_run(AWS_AUTH_REFRESH, &command) {
                refresh_aws(&AWS, command, caller_identity_valid()).await;
            }
        }
        let exported = match configured(AWS_CREDENTIAL_EXPORT) {
            Some(command) if may_run(AWS_CREDENTIAL_EXPORT, &command) => export_aws(command).await,
            _ => assume_profile().await,
        };
        crate::skills::debug_log_line(&format!("[API:auth] AWS credential resolve done in {}ms", started.elapsed().as_millis()));
        exported
    }
    .boxed()
}

fn aws_helper_lifetime(exported: &Option<Exported>) -> Duration {
    helper_lifetime(exported.as_ref().and_then(|exported| exported.expires_at_ms), chrono::Utc::now().timestamp_millis())
}

struct Gcp {
    rejected_by_api: AtomicBool,
    memo: Memo<bool>,
    refreshed: AtomicU64,
}

static GCP: Gcp = Gcp { rejected_by_api: AtomicBool::new(false), memo: Memo::new(), refreshed: AtomicU64::new(0) };

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GcpCheck {
    Refused,
    Valid,
    Invalid,
    Timeout,
}

pub(super) fn gcloud_token() -> Result<Option<String>, String> {
    super::google_credentials::check_adc()?;
    Ok(crate::platform::command("gcloud")
        .args(["auth", "application-default", "print-access-token"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty()))
}

async fn gcp_check() -> GcpCheck {
    let started = Instant::now();
    let probe = tokio::task::spawn_blocking(gcloud_token);
    match tokio::time::timeout(GCP_CHECK_TIMEOUT, probe).await {
        Ok(Ok(Ok(Some(_)))) => GcpCheck::Valid,
        Ok(Ok(Err(reason))) => {
            crate::skills::debug_log_at("ERROR", &format!("Refusing to use Google credentials: {reason}"));
            GcpCheck::Refused
        }
        Ok(_) => {
            crate::skills::debug_log_line(&format!("GCP credentials check failed after {}ms: Could not load the default credentials", started.elapsed().as_millis()));
            GcpCheck::Invalid
        }
        Err(_) => {
            crate::skills::debug_log_at("WARN", &format!("GCP credentials check did not finish within {}ms", started.elapsed().as_millis()));
            GcpCheck::Timeout
        }
    }
}

async fn refresh_gcp(gcp: &Gcp, command: String, check: impl Future<Output = GcpCheck>) -> bool {
    let rejected = gcp.rejected_by_api.swap(false, Ordering::SeqCst);
    crate::skills::debug_log_line("Checking GCP credentials validity for auth refresh");
    match check.await {
        GcpCheck::Valid => {
            crate::skills::debug_log_line("GCP credentials are valid, skipping auth refresh command");
            return false;
        }
        GcpCheck::Timeout if !rejected => {
            crate::skills::debug_log_line("GCP credentials check timed out, skipping auth refresh command until the API rejects the credentials");
            return false;
        }
        GcpCheck::Refused => return false,
        GcpCheck::Timeout | GcpCheck::Invalid => {}
    }
    crate::skills::debug_log_line("Running GCP auth refresh command");
    let ended = run_refresh(GCP_AUTH_REFRESH, &command).await;
    match ended {
        Ended::Ok => {
            crate::skills::debug_log_line("GCP auth refresh completed successfully");
            gcp.refreshed.fetch_add(1, Ordering::SeqCst);
            true
        }
        Ended::TimedOut => {
            report(GCP_TIMED_OUT, None);
            false
        }
        Ended::Failed => {
            report(GCP_FAILED, None);
            false
        }
        Ended::Signalled => false,
    }
}

fn gcp_helper() -> BoxFuture<'static, bool> {
    async {
        let Some(command) = configured(GCP_AUTH_REFRESH) else { return false };
        if config_probe(GCP_AUTH_REFRESH) || !may_run(GCP_AUTH_REFRESH, &command) {
            return false;
        }
        refresh_gcp(&GCP, command, gcp_check()).await
    }
    .boxed()
}

pub(crate) fn note_gcp_rejected() {
    GCP.memo.clear();
    GCP.rejected_by_api.store(true, Ordering::SeqCst);
}

static BEDROCK_PROVIDER: tokio::sync::Mutex<Option<Exported>> = tokio::sync::Mutex::const_new(None);

pub(crate) fn note_aws_refused() {
    AWS.helper.clear();
    if let Ok(mut cached) = BEDROCK_PROVIDER.try_lock() {
        *cached = None;
    }
}

// Discovery and the default-model checks resolve independently on failure,
// but share a successful session and refresh it before expiration.
async fn bedrock_provider() -> Option<Exported> {
    let mut cached = BEDROCK_PROVIDER.lock().await;
    let renew_at = chrono::Utc::now().timestamp_millis() + EXPIRY_MARGIN.as_millis() as i64;
    if cached.as_ref().is_none_or(|session| session.expires_at_ms.is_some_and(|at| at <= renew_at)) {
        *cached = aws::resolve().await;
    }
    cached.clone()
}

struct Current {
    aws: Option<AwsCurrent>,
    gcp: Option<(u64, Option<String>)>,
}

enum AwsCurrent {
    Exported(Creds),
    Chain { after: u64, creds: Option<Creds> },
}

static CURRENT: Mutex<Current> = Mutex::new(Current { aws: None, gcp: None });

pub(crate) fn current_aws() -> Option<Creds> {
    match &CURRENT.lock().aws {
        Some(AwsCurrent::Exported(creds)) => Some(creds.clone()),
        Some(AwsCurrent::Chain { creds, .. }) => creds.clone(),
        None => None,
    }
}

pub(crate) fn current_gcp_token() -> Option<String> {
    CURRENT.lock().gcp.as_ref().and_then(|(_, token)| token.clone())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Waits {
    Aws,
    Gcp,
}

pub(crate) fn waits(lane: &Lane) -> Option<Waits> {
    if host_managed() || (matches!(lane, Lane::Vertex(..)) && crate::gateway_signin::idp::active().is_some()) {
        return None;
    }
    let credential_refusal = |refusal: &Option<super::Refusal>| refusal.as_ref().is_none_or(super::credential_refusal);
    match lane {
        Lane::Bedrock(bedrock, refusal) => {
            (!matches!(bedrock.auth, super::BedrockAuth::Bearer(_)) && !flag("CLAUDE_CODE_SKIP_BEDROCK_AUTH") && credential_refusal(refusal)).then_some(Waits::Aws)
        }
        Lane::Mantle(aws, refusal) => {
            (!matches!(aws.auth, super::BedrockAuth::Bearer(_)) && !flag("CLAUDE_CODE_SKIP_MANTLE_AUTH") && credential_refusal(refusal)).then_some(Waits::Aws)
        }
        Lane::AnthropicAws(aws, refusal) => {
            (!matches!(aws.auth, super::BedrockAuth::Bearer(_)) && !flag("CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH") && credential_refusal(refusal)).then_some(Waits::Aws)
        }
        Lane::Vertex(_, refusal) => (!flag("CLAUDE_CODE_SKIP_VERTEX_AUTH") && credential_refusal(refusal)).then_some(Waits::Gcp),
        Lane::AnthropicGoogleCloud(_, refusal) => {
            (!flag("CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH") && credential_refusal(refusal)).then_some(Waits::Gcp)
        }
        Lane::FirstParty | Lane::Gateway | Lane::Foundry(..) => None,
    }
}

pub(crate) async fn prepare(lane: &Lane) {
    match waits(lane) {
        Some(Waits::Aws) => {
            let mut exported = AWS.helper.get(aws_helper, aws_helper_lifetime).await;
            if exported.is_none() && matches!(lane, Lane::Bedrock(..)) {
                aws::warn_conflicting_sources();
            }
            let refreshed = AWS.refreshed.load(Ordering::SeqCst);
            if exported.is_none() && matches!(lane, Lane::Bedrock(_, Some(_))) {
                if refreshed > 0 {
                    if let Some(creds) = super::chain_creds() {
                        CURRENT.lock().aws = Some(AwsCurrent::Chain { after: refreshed, creds: Some(creds) });
                        return;
                    }
                }
                exported = bedrock_provider().await;
            }
            let mut current = CURRENT.lock();
            match exported {
                Some(exported) => current.aws = Some(AwsCurrent::Exported(exported.creds)),
                // No command ran: the lane signs with the chain it started with.
                None if refreshed == 0 => current.aws = None,
                None if matches!(current.aws, Some(AwsCurrent::Chain { after, .. }) if after == refreshed) => {}
                None => {
                    drop(current);
                    let creds = super::chain_creds();
                    CURRENT.lock().aws = Some(AwsCurrent::Chain { after: refreshed, creds });
                }
            }
        }
        Some(Waits::Gcp) => {
            GCP.memo.get(gcp_helper, |_| GCP_LIFETIME).await;
            let refreshed = GCP.refreshed.load(Ordering::SeqCst);
            let stale = CURRENT.lock().gcp.as_ref().is_none_or(|(seen, _)| *seen != refreshed);
            if refreshed > 0 && stale {
                let token = tokio::task::spawn_blocking(gcloud_token).await.ok().and_then(Result::ok).flatten();
                CURRENT.lock().gcp = Some((refreshed, token));
            }
        }
        None => {}
    }
}

pub(crate) fn prefetch() {
    if crate::gateway_signin::idp::active().is_some() {
        return;
    }
    if crate::runtime_env::var_os("CLAUDE_CODE_EXIT_AFTER_FIRST_RENDER").is_some_and(|value| !value.is_empty())
        || crate::runtime_env::var_os("CLAUDE_CODE_CONFIG_PROBE").is_some_and(|value| !value.is_empty())
    {
        return;
    }
    let (waits, skip) = match crate::tips::provider() {
        "bedrock" => (Waits::Aws, "CLAUDE_CODE_SKIP_BEDROCK_AUTH"),
        "anthropicAws" => (Waits::Aws, "CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH"),
        "mantle" => (Waits::Aws, "CLAUDE_CODE_SKIP_MANTLE_AUTH"),
        "vertex" => (Waits::Gcp, "CLAUDE_CODE_SKIP_VERTEX_AUTH"),
        "anthropicGoogleCloud" => (Waits::Gcp, "CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH"),
        _ => return,
    };
    if flag(skip) {
        return;
    }
    let settings: &[&str] = match waits {
        Waits::Aws => &[AWS_AUTH_REFRESH, AWS_CREDENTIAL_EXPORT],
        Waits::Gcp => &[GCP_AUTH_REFRESH],
    };
    let commands: Vec<(&str, String)> = settings.iter().filter_map(|setting| configured(setting).map(|command| (*setting, command))).collect();
    if commands.is_empty() {
        return;
    }
    let folder_named = commands.iter().any(|(setting, command)| named_by_folder(setting, command));
    if folder_named && crate::transcript::interactive() && !folder_trusted() {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    handle.spawn(async move {
        match waits {
            Waits::Aws => {
                AWS.helper.get(aws_helper, aws_helper_lifetime).await;
            }
            Waits::Gcp => {
                GCP.memo.get(gcp_helper, |_| GCP_LIFETIME).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sts_routes_role_requests_through_the_configured_proxy() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let client = sts_client("sts.us-east-1.amazonaws.com", &|name| (name == "HTTPS_PROXY").then(|| proxy.clone())).unwrap();
        let source = Creds { access_key: "source".into(), secret_key: "secret".into(), session_token: None };
        let request = crate::gateway::aws::Role::assume_role(
            &client, "https://sts.us-east-1.amazonaws.com", "us-east-1", &source, "arn:aws:iam::123456789012:role/test", "test", None,
        );
        let receive = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream).read_line(&mut line).await.unwrap();
            assert_eq!(line, "CONNECT sts.us-east-1.amazonaws.com:443 HTTP/1.1\r\n");
            stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(request, receive) }).await.unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn a_credential_lapsing_soon_is_kept_an_hour_and_a_later_one_until_five_minutes_before() {
        let now = 1_000_000_000;
        assert_eq!(helper_lifetime(None, now), HELPER_LIFETIME);
        assert_eq!(helper_lifetime(Some(now + 6 * 60_000), now), HELPER_LIFETIME);
        assert_eq!(helper_lifetime(Some(now + 30 * 60_000), now), Duration::from_secs(25 * 60));
    }

    #[test]
    fn the_export_reads_sts_output_whole_or_under_credentials() {
        let nested = r#"{"Credentials":{"AccessKeyId":"AK","SecretAccessKey":"SK","SessionToken":"ST","Expiration":"2030-01-01T00:00:00Z"}}"#;
        let exported = parse_export(nested).unwrap();
        assert_eq!(exported.creds, Creds { access_key: "AK".into(), secret_key: "SK".into(), session_token: Some("ST".into()) });
        assert_eq!(exported.expires_at_ms, Some(1_893_456_000_000));
        let flat = r#"{"AccessKeyId":"AK","SecretAccessKey":"SK","SessionToken":"ST"}"#;
        assert_eq!(parse_export(flat).unwrap().expires_at_ms, None);
        assert_eq!(
            parse_export(r#"{"Credentials":{"AccessKeyId":"AK"}}"#).unwrap_err(),
            "awsCredentialExport did not return valid AWS STS output structure"
        );
        assert!(parse_export("not json").is_err());
    }

    #[test]
    fn status_entries_lose_escapes_and_are_cut_at_a_word() {
        assert_eq!(status_entry("\x1b[32m  Opening browser\x07 \x1b[0m"), "Opening browser");
        let long = format!("{} tail", "word ".repeat(1000));
        let cut = status_entry(&long);
        assert!(cut.ends_with('\u{2026}'));
        assert!(cut.chars().count() <= STATUS_ENTRY_LIMIT);
        assert!(!cut.contains("tail"));
    }

    #[test]
    fn an_auth_status_frame_names_its_error_source_only_with_an_error() {
        let running = AuthStatus { authenticating: true, output: vec!["Opening browser".into()], ..AuthStatus::default() };
        let frame = auth_status_frame(&running, "s1");
        let keys: Vec<&str> = frame.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["type", "isAuthenticating", "output", "uuid", "session_id"]);
        assert_eq!(frame["output"], serde_json::json!(["Opening browser"]));
        let failed = AuthStatus { error: Some("denied".into()), error_source: Some(GCP_AUTH_REFRESH), ..AuthStatus::default() };
        let frame = auth_status_frame(&failed, "s1");
        assert_eq!(frame["isAuthenticating"], false);
        assert_eq!(frame["error"], "denied");
        assert_eq!(frame["error_source"], "gcpAuthRefresh");
    }

    #[test]
    fn the_box_shows_while_running_or_after_an_error_with_the_last_five_lines() {
        let idle = AuthStatus { output: vec!["left".into()], ..AuthStatus::default() };
        assert_eq!(idle.shown(), None);
        let running = AuthStatus { authenticating: true, output: (1..=7).map(|n| n.to_string()).collect(), ..AuthStatus::default() };
        let (tail, error) = running.shown().unwrap();
        assert_eq!(tail, ["3", "4", "5", "6", "7"]);
        assert_eq!(error, None);
        let failed = AuthStatus { error: Some("denied".into()), error_source: Some(AWS_AUTH_REFRESH), ..AuthStatus::default() };
        assert_eq!(failed.shown().unwrap().1, Some("denied"));
    }

    fn aws_state() -> Aws {
        Aws { last_refresh_at: Mutex::new(None), helper: Memo::new(), refreshed: AtomicU64::new(0) }
    }

    const SUCCEEDS: &str = if cfg!(windows) { "exit 0" } else { "true" };

    #[tokio::test]
    async fn a_valid_identity_runs_nothing_and_a_refused_one_runs_the_command_once_per_cooldown() {
        let marker = std::env::temp_dir().join(format!("claude-aws-refresh-{}", uuid::Uuid::new_v4()));
        let command = if cfg!(windows) {
            format!("echo signing in& echo run>>\"{}\"", marker.display())
        } else {
            format!("echo signing in; echo run >> '{}'", marker.display())
        };
        let aws = &aws_state();
        assert!(!refresh_aws(aws, command.clone(), async { true }).await);
        assert!(!marker.exists());
        assert!(refresh_aws(aws, command.clone(), async { false }).await);
        assert_eq!(aws.refreshed.load(Ordering::SeqCst), 1);
        assert!(!refresh_aws(aws, command, async { false }).await);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), if cfg!(windows) { "run\r\n" } else { "run\n" });
        let _ = std::fs::remove_file(&marker);
    }

    #[tokio::test]
    async fn a_failing_command_is_not_counted_and_its_error_is_kept() {
        let aws = &aws_state();
        let failing = if cfg!(windows) { "echo nope 1>&2& exit 3" } else { "echo nope >&2; exit 3" };
        assert!(!refresh_aws(aws, failing.into(), async { false }).await);
        assert_eq!(aws.refreshed.load(Ordering::SeqCst), 0);
        assert!(aws.last_refresh_at.lock().is_some());
    }

    #[tokio::test]
    async fn a_timed_out_gcp_check_runs_the_command_only_after_the_api_refused() {
        let gcp = &Gcp { rejected_by_api: AtomicBool::new(false), memo: Memo::new(), refreshed: AtomicU64::new(0) };
        assert!(!refresh_gcp(gcp, SUCCEEDS.into(), async { GcpCheck::Timeout }).await);
        assert!(!refresh_gcp(gcp, SUCCEEDS.into(), async { GcpCheck::Valid }).await);
        gcp.rejected_by_api.store(true, Ordering::SeqCst);
        assert!(refresh_gcp(gcp, SUCCEEDS.into(), async { GcpCheck::Timeout }).await);
        assert!(!gcp.rejected_by_api.load(Ordering::SeqCst));
        assert!(refresh_gcp(gcp, SUCCEEDS.into(), async { GcpCheck::Invalid }).await);
        assert_eq!(gcp.refreshed.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn the_memo_computes_once_and_shares_the_run() {
        static RUNS: AtomicU64 = AtomicU64::new(0);
        static MEMO: Memo<u64> = Memo::new();
        let memo = &MEMO;
        fn compute() -> BoxFuture<'static, u64> {
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                RUNS.fetch_add(1, Ordering::SeqCst) + 1
            }
            .boxed()
        }
        let (a, b) = tokio::join!(memo.get(compute, |_| Duration::from_secs(60)), memo.get(compute, |_| Duration::from_secs(60)));
        assert_eq!((a, b), (1, 1));
        assert_eq!(memo.get(compute, |_| Duration::from_secs(60)).await, 1);
        assert_eq!(RUNS.load(Ordering::SeqCst), 1);
        memo.clear();
        assert_eq!(memo.get(compute, |_| Duration::from_secs(60)).await, 2);
    }
}
