use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::time::Duration;

use serde_json::{json, Value};

use crate::{cloud, config};

const GH_TIMEOUT: Duration = Duration::from_millis(5000);

pub(crate) struct GhToken(String);

impl GhToken {
    fn reveal(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for GhToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED:gh-token]")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkflowScope {
    Present,
    Missing,
    Unknown,
}

pub(crate) struct Ready {
    pub token: GhToken,
    pub existing_oauth: bool,
    pub workflow: WorkflowScope,
}

pub(crate) enum Checked {
    Finish(String),
    Confirm(Ready),
}

fn claude_ai_origin() -> String {
    match crate::oauth::endpoints() {
        Ok(endpoints) if endpoints.base_api_url != "https://api.anthropic.com" => endpoints.base_api_url,
        _ => "https://claude.ai".to_string(),
    }
}

fn code_url() -> String {
    format!("{}/code", claude_ai_origin())
}

pub(crate) fn connectors_url() -> String {
    format!("{}/customize/connectors", claude_ai_origin())
}

fn api_base() -> String {
    crate::oauth::endpoints().map(|endpoints| endpoints.base_api_url).unwrap_or_else(|_| "https://api.anthropic.com".to_string())
}

fn debug(level: &str, message: &str) {
    crate::skills::debug_log_at(level, message);
}

fn credentials() -> Option<(String, String)> {
    if crate::tips::provider() != "firstParty" {
        return None;
    }
    cloud::claude_ai_token().zip(cloud::organization_uuid())
}

fn org_request(builder: reqwest::RequestBuilder, token: &str, org: &str, timeout: Duration) -> reqwest::RequestBuilder {
    builder
        .header("accept", "application/json, text/plain, */*")
        .header("user-agent", config::user_agent())
        .bearer_auth(token)
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-client-platform", "claude_code_cli")
        .header("x-organization-uuid", org)
        .timeout(timeout)
}

async fn body(response: reqwest::Response) -> Value {
    let text = response.text().await.unwrap_or_default();
    serde_json::from_str(&text).unwrap_or(Value::String(text))
}

struct Ran {
    code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

fn on_path(program: &str) -> bool {
    crate::runtime_env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| std::fs::metadata(dir.join(program)).is_ok_and(|meta| meta.is_file()))
    })
}

async fn gh(args: &[&str], stdout: bool, stderr: bool) -> std::io::Result<Ran> {
    let pipe = |keep: bool| if keep { std::process::Stdio::piped() } else { std::process::Stdio::null() };
    let child = crate::platform::command_async("gh")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(pipe(stdout))
        .stderr(pipe(stderr))
        .kill_on_drop(true)
        .spawn()?;
    Ok(match tokio::time::timeout(GH_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) => Ran {
            code: output.status.code(),
            timed_out: false,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        },
        Ok(Err(error)) => return Err(error),
        Err(_) => Ran { code: None, timed_out: true, stdout: String::new(), stderr: String::new() },
    })
}

fn says(text: &str, phrase: &str) -> bool {
    text.to_lowercase().contains(phrase)
}

enum GhAuth {
    NotInstalled,
    NotAuthenticated,
    Unknown(String),
    Authenticated(bool),
}

async fn gh_auth_status() -> GhAuth {
    if !on_path("gh") {
        return GhAuth::NotInstalled;
    }
    let Ok(token) = gh(&["auth", "token"], false, true).await else { return GhAuth::NotInstalled };
    if token.code == Some(0) {
        return GhAuth::Authenticated(true);
    }
    if token.timed_out {
        return GhAuth::Unknown("`gh auth token` timed out".into());
    }
    if says(&token.stderr, "not logged in") || says(&token.stderr, "no oauth token") {
        return GhAuth::NotAuthenticated;
    }
    if says(&token.stderr, "unknown command") || token.code.is_some() && token.stderr.trim().is_empty() {
        let Ok(status) = gh(&["auth", "status"], false, true).await else { return GhAuth::NotInstalled };
        if status.code == Some(0) {
            return GhAuth::Authenticated(false);
        }
        if status.timed_out {
            return GhAuth::Unknown("`gh auth status` timed out".into());
        }
        if says(&status.stderr, "logged in to") {
            return GhAuth::Authenticated(false);
        }
        if says(&status.stderr, "not logged in") {
            return GhAuth::NotAuthenticated;
        }
        let error = status.stderr.trim();
        return GhAuth::Unknown(if error.is_empty() { "`gh auth status` failed to run".into() } else { error.to_string() });
    }
    let error = token.stderr.trim();
    GhAuth::Unknown(if error.is_empty() { "`gh auth token` failed to run".into() } else { error.to_string() })
}

fn token_scopes(output: &str) -> Option<Vec<String>> {
    static HEADER: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?im)^x-oauth-scopes:[ \t]*(.*?)\r?$").expect("scopes header"));
    static BLANK: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\r?\n\r?\n").expect("blank line"));
    let text = crate::policy_helpers::strip_ansi(output);
    let head = BLANK.split(&text).next().unwrap_or("");
    let line = HEADER.captures(head)?;
    let scopes: Vec<String> =
        line[1].split(',').map(str::trim).filter(|scope| !scope.is_empty()).map(str::to_string).collect();
    (!scopes.is_empty()).then_some(scopes)
}

async fn workflow_scope() -> WorkflowScope {
    match gh(&["api", "--include", "user"], true, false).await {
        Ok(ran) if !ran.timed_out && ran.code == Some(0) => match token_scopes(&ran.stdout) {
            Some(scopes) if scopes.iter().any(|scope| scope == "workflow") => WorkflowScope::Present,
            Some(_) => WorkflowScope::Missing,
            None => WorkflowScope::Unknown,
        },
        _ => WorkflowScope::Unknown,
    }
}

async fn github_auth(timeout: Duration) -> Option<(bool, Option<String>)> {
    let (token, org) = credentials()?;
    let url = format!("{}/api/oauth/organizations/{org}/sync/github/auth", api_base());
    let response = org_request(cloud::http_client().get(url), &token, &org, timeout).send().await.ok()?;
    if response.status().as_u16() != 200 {
        return None;
    }
    let data = body(response).await;
    let source = data.get("auth_source").and_then(Value::as_str).filter(|source| matches!(*source, "oauth" | "cli_import"));
    Some((data.get("is_authenticated") == Some(&Value::Bool(true)), source.map(str::to_string)))
}

pub(crate) async fn github_token_synced() -> bool {
    github_auth(Duration::from_secs(15)).await.is_some_and(|(authenticated, _)| authenticated)
}

async fn github_auth_source() -> Option<String> {
    github_auth(Duration::from_secs(10)).await.filter(|(authenticated, _)| *authenticated).and_then(|(_, source)| source)
}

enum ImportError {
    NotSignedIn,
    InvalidToken(Option<String>),
    Server(u16),
    Network(Option<String>),
}

fn one_line(text: &str) -> String {
    static HIDDEN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}\x{2028}\x{2029}]").expect("hidden characters"));
    let first = text.split('\n').next().unwrap_or("");
    let shown = HIDDEN.replace_all(&crate::policy_helpers::strip_ansi(first), "").into_owned();
    let units: Vec<u16> = shown.encode_utf16().collect();
    if units.len() <= 200 {
        return shown;
    }
    let mut kept = units[..200].to_vec();
    if kept.last().is_some_and(|unit| (0xD800..0xDC00).contains(unit)) {
        kept.pop();
    }
    format!("{}\u{2026}", String::from_utf16_lossy(&kept))
}

fn error_message(data: &Value) -> Option<&str> {
    data.get("message").and_then(Value::as_str).or_else(|| data.pointer("/error/message").and_then(Value::as_str))
}

async fn import_token(token: &GhToken, api_token: &str, org: &str) -> Result<String, ImportError> {
    let url = format!("{}/v1/code/github/import-token", api_base());
    let sent = org_request(cloud::http_client().post(url), api_token, org, Duration::from_secs(15))
        .header("anthropic-beta", "ccr-byoc-2025-07-29")
        .json(&json!({"token": token.reveal()}))
        .send()
        .await;
    let response = match sent {
        Ok(response) => response,
        Err(error) => {
            let code = crate::api::tls_certificate_code(&error);
            debug("ERROR", &format!("import-token network error: {}", code.unwrap_or("unknown")));
            let hint = code.filter(|code| crate::api::is_certificate_code(code)).map(|code| {
                format!("SSL certificate error ({code}). If you are behind a corporate proxy or TLS-intercepting firewall, set NODE_EXTRA_CA_CERTS to your CA bundle path, or ask IT to allowlist *.anthropic.com. Run `claude doctor` for details.")
            });
            return Err(ImportError::Network(hint));
        }
    };
    let status = response.status().as_u16();
    let data = body(response).await;
    match status {
        200 => Ok(match data.get("github_username") {
            Some(Value::String(name)) => name.clone(),
            Some(other) if !other.is_null() => other.to_string(),
            _ => "undefined".to_string(),
        }),
        400 => {
            let message = one_line(error_message(&data).unwrap_or(""));
            Err(ImportError::InvalidToken((!message.is_empty()).then_some(message)))
        }
        401 => Err(ImportError::NotSignedIn),
        _ => {
            debug("ERROR", &format!("import-token returned {status}"));
            Err(ImportError::Server(status))
        }
    }
}

fn import_failure(error: &ImportError, code_url: &str) -> String {
    match error {
        ImportError::NotSignedIn => format!("Login failed. Please visit {code_url} and login using the GitHub App"),
        ImportError::InvalidToken(Some(message)) => {
            format!("{message} Add the repo scope to your GitHub CLI login, then run /web-setup again.")
        }
        ImportError::InvalidToken(None) => "GitHub rejected that token. Run `gh auth login` and try again.".into(),
        ImportError::Server(status) => format!("Server error ({status}). Try again in a moment."),
        ImportError::Network(Some(hint)) => format!("Couldn't reach the server. {hint}"),
        ImportError::Network(None) => {
            let proxy = ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"]
                .into_iter()
                .find(|name| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty()));
            match proxy {
                Some(name) => format!("Couldn't reach the server. Check your connection and the proxy set in {name}."),
                None => "Couldn't reach the server. Check your connection.".into(),
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Connection {
    Connected,
    NotConnected,
    Unknown,
}

impl Connection {
    fn word(self) -> &'static str {
        match self {
            Connection::Connected => "connected",
            Connection::NotConnected => "not_connected",
            Connection::Unknown => "unknown",
        }
    }
}

struct ConnectionCache {
    status: Option<Connection>,
    in_flight: bool,
    generation: u64,
}

static CONNECTION: std::sync::Mutex<ConnectionCache> =
    std::sync::Mutex::new(ConnectionCache { status: None, in_flight: false, generation: 0 });

fn connection_cache() -> std::sync::MutexGuard<'static, ConnectionCache> {
    CONNECTION.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cache_owner() -> Option<(String, String)> {
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.trim().is_empty());
    if set("CLAUDE_CODE_OAUTH_TOKEN") || set("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR") || crate::oauth::load().is_none() {
        return None;
    }
    let account = config::global_oauth_account()?;
    let field = |key: &str| account.get(key).and_then(Value::as_str).filter(|value| !value.is_empty()).map(str::to_string);
    let org_uuid = field("organizationUuid")?;
    if crate::runtime_env::var("CLAUDE_CODE_ORGANIZATION_UUID").is_ok_and(|pinned| !pinned.is_empty() && pinned != org_uuid) {
        return None;
    }
    Some((field("accountUuid").unwrap_or_default(), org_uuid))
}

fn persisted(owner: &(String, String)) -> Option<Connection> {
    let root = config::read_global_root();
    let cache = root.get("githubWebConnectionStatusCache")?;
    let text = |key: &str| cache.get(key).and_then(Value::as_str);
    if text("accountUuid")? != owner.0 || text("orgUuid")? != owner.1 {
        return None;
    }
    match text("status")? {
        "connected" => Some(Connection::Connected),
        "not_connected" => Some(Connection::NotConnected),
        _ => None,
    }
}

fn persist(status: Connection) {
    let Some(owner) = cache_owner() else { return };
    if persisted(&owner) == Some(status) {
        return;
    }
    let entry = json!({"accountUuid": owner.0, "orgUuid": owner.1, "status": status.word()});
    config::set_global_setting("githubWebConnectionStatusCache", entry);
}

async fn fetch_connection() -> Connection {
    match github_auth(Duration::from_secs(3)).await {
        Some((true, _)) => Connection::Connected,
        Some((false, _)) => Connection::NotConnected,
        None => Connection::Unknown,
    }
}

pub(crate) fn connection_peek() -> Option<Connection> {
    let mut cache = connection_cache();
    if cache.status.is_none() && !cache.in_flight {
        cache.status = cache_owner().and_then(|owner| persisted(&owner));
    }
    let held_back = config::growthbook_feature("tengu_cheerful_horizon")
        .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)) && value != json!(0) && value != json!(""));
    if cache.status.is_none() && !cache.in_flight && !held_back {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let generation = cache.generation;
            cache.in_flight = true;
            runtime.spawn(async move {
                let status = fetch_connection().await;
                let mut cache = connection_cache();
                if cache.generation != generation {
                    return;
                }
                cache.in_flight = false;
                if status == Connection::Unknown {
                    cache.status.get_or_insert(status);
                    return;
                }
                cache.status = Some(status);
                drop(cache);
                persist(status);
            });
        }
    }
    cache.status
}

fn mark_connected() {
    {
        let mut cache = connection_cache();
        cache.generation += 1;
        cache.in_flight = false;
        cache.status = Some(Connection::Connected);
    }
    persist(Connection::Connected);
}

pub(crate) fn gh_signed_in() -> Option<bool> {
    static SIGNED_IN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static STARTED: AtomicBool = AtomicBool::new(false);
    if let Some(answer) = SIGNED_IN.get() {
        return Some(*answer);
    }
    if !STARTED.swap(true, Ordering::SeqCst) {
        std::thread::spawn(|| {
            let _ = SIGNED_IN.set(gh_token_command_succeeds());
        });
    }
    None
}

fn gh_token_command_succeeds() -> bool {
    if !on_path("gh") {
        return false;
    }
    let Ok(mut child) = crate::platform::command("gh")
        .args(["auth", "token"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = std::time::Instant::now() + GH_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn onboarding_url() -> String {
    format!("{}/onboarding?step=alt-auth", code_url())
}

enum GhLogin {
    NotInstalled,
    NotAuthenticated,
    TooOld,
    CheckFailed(String),
    Token(GhToken),
}

async fn gh_login() -> GhLogin {
    match gh_auth_status().await {
        GhAuth::NotInstalled => GhLogin::NotInstalled,
        GhAuth::NotAuthenticated => GhLogin::NotAuthenticated,
        GhAuth::Unknown(error) => GhLogin::CheckFailed(error),
        GhAuth::Authenticated(false) => GhLogin::TooOld,
        GhAuth::Authenticated(true) => {
            let stdout = gh(&["auth", "token"], true, false).await.map(|ran| ran.stdout).unwrap_or_default();
            match stdout.trim() {
                "" => GhLogin::NotAuthenticated,
                token => GhLogin::Token(GhToken(token.to_string())),
            }
        }
    }
}

pub(crate) async fn check(cancelled: &AtomicBool) -> Option<Checked> {
    let gone = || cancelled.load(Ordering::SeqCst);
    if credentials().is_none() {
        return (!gone()).then(|| Checked::Finish("Not signed in to Claude. Run /login first.".into()));
    };
    let login = gh_login().await;
    if gone() {
        return None;
    }
    let url = onboarding_url();
    let blocked = match login {
        GhLogin::Token(token) => {
            let (source, workflow) = tokio::join!(github_auth_source(), workflow_scope());
            if gone() {
                return None;
            }
            return Some(Checked::Confirm(Ready { token, existing_oauth: source.as_deref() == Some("oauth"), workflow }));
        }
        GhLogin::CheckFailed(error) => {
            debug("ERROR", &format!("/web-setup: couldn't check gh auth status: {error}"));
            let detail = one_line(&error);
            let detail = detail.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
            let detail = if detail.is_empty() { String::new() } else { format!(" ({detail})") };
            return Some(Checked::Finish(format!(
                "Couldn't check GitHub CLI login status{detail}. Run `gh auth status` to check, or connect GitHub on the web: {url}"
            )));
        }
        GhLogin::NotInstalled => format!("GitHub CLI not found. Install it via https://cli.github.com/, then run `gh auth login`, or connect GitHub on the web: {url}"),
        GhLogin::NotAuthenticated => format!("GitHub CLI not authenticated. Run `gh auth login` and try again, or connect GitHub on the web: {url}"),
        GhLogin::TooOld => format!("GitHub CLI is logged in, but this version is too old to share its login (`gh auth token` needs GitHub CLI 2.17.0 or newer). Update it via https://cli.github.com/, or connect GitHub on the web: {url}"),
    };
    crate::usage_credits::open_browser(&url).await;
    (!gone()).then_some(Checked::Finish(blocked))
}

pub(crate) async fn connect(token: GhToken, cancelled: &AtomicBool) -> Option<String> {
    let gone = || cancelled.load(Ordering::SeqCst);
    let url = code_url();
    let Some((api_token, org)) = credentials() else {
        return (!gone()).then(|| import_failure(&ImportError::NotSignedIn, &url));
    };
    let imported = import_token(&token, &api_token, &org).await;
    if imported.is_ok() {
        mark_connected();
    }
    if gone() {
        return None;
    }
    let username = match imported {
        Ok(username) => username,
        Err(error) => return Some(import_failure(&error, &url)),
    };
    let none = cloud::list_environments(&api_token, &org, false).await.map_or(true, |environments| environments.is_empty());
    if gone() {
        return None;
    }
    if none {
        if let Err(error) = cloud::create_default_environment(&api_token, &org, false).await {
            debug("WARN", &format!("[web-setup] Failed to create default environment: {error}"));
        }
        if gone() {
            return None;
        }
    }
    crate::usage_credits::open_browser(&url).await;
    if gone() {
        return None;
    }
    Some(format!("Connected as {username}. Opened {url}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_come_from_the_first_header_block() {
        let output = "HTTP/2.0 200 OK\r\nX-Oauth-Scopes: gist, read:org, repo, workflow\r\n\r\n{\"x-oauth-scopes\": \"none\"}";
        assert_eq!(token_scopes(output), Some(vec!["gist".into(), "read:org".into(), "repo".into(), "workflow".into()]));
        assert_eq!(token_scopes("HTTP/2.0 200 OK\nX-Oauth-Scopes: \n\n"), None);
        assert_eq!(token_scopes("HTTP/2.0 200 OK\n\nx-oauth-scopes: repo"), None);
    }

    #[test]
    fn one_line_keeps_the_first_line_within_200_units() {
        assert_eq!(one_line("bad token\nsecond"), "bad token");
        assert_eq!(one_line("\u{1b}[31mred\u{1b}[0m\u{200b}"), "red");
        let long = "x".repeat(250);
        assert_eq!(one_line(&long), format!("{}\u{2026}", "x".repeat(200)));
    }

    #[test]
    fn the_token_never_prints() {
        assert_eq!(format!("{:?}", GhToken("gho_secret".into())), "[REDACTED:gh-token]");
    }
}
