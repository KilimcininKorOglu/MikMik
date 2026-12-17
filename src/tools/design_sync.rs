use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Map, Value};

use super::remote_trigger::{js_json, js_order};
use super::worktree::plain_error;
use super::{Runtime, ToolOutput};
use crate::design_login::DESIGN_SCOPES;
use crate::node_path::{node_error, resolve_from};
use crate::permissions::Mode;

const SERVICE: &str = "anthropic.omelette.api.v1alpha.OmeletteService";
const PROJECT_TYPE: &str = "PROJECT_TYPE_DESIGN_SYSTEM";
const RPC_TIMEOUT_MS: u64 = 60_000;
const CONSENT_TIMEOUT_MS: u64 = 15_000;
const TOKEN_TIMEOUT_MS: u64 = 30_000;
const MAX_BODY: usize = 33_554_432;
const GET_FILE_LIMIT: usize = 262_144;
const LOCAL_FILE_LIMIT: u64 = 12_582_912;
const MAX_PATH: usize = 256;
const MAX_WILDCARDS: usize = 3;
const READ_BATCH: usize = 32;
const LIST_PAGES: usize = 50;
const TEXT_EXTENSIONS: [&str; 19] =
    ["html", "css", "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "json", "svg", "xml", "md", "txt", "csv", "yaml", "yml", "toml"];
const CONSENT_BIT: &str = "agent_design_projects";
const CONSENT_PROMPT: &str = "Connect to Claude Design? Claude can read and edit your Design projects from this tool. Change anytime at claude.ai/design/settings or with /design revoke.";
const LOGIN_ASK: &str = "DesignSync needs design-system authorization for your claude.ai account. Approving opens your browser to authorize access to your org's design-system projects \u{2014} this session's own authentication is not changed.";
const STANDALONE_CLOSING: &str = "Standalone Claude Design (claude.ai/design) closes by December 14, 2026. Claude Design now lives in Claude.";
const INTERRUPTED: &str = "[Request interrupted by user for tool use]";
const LOCK_CONTENTION: &str = "OAuth refresh lock contention: another process is holding the refresh lock";
const PLAN_MISMATCH: &str = "Plan token is missing or does not match this project. Call finalize_plan first.";
const RESERVED_NOTE: &str = "CLAUDE.md, CLAUDE.local.md and .claude/ carry agent instructions and are blocked regardless of the plan.";

#[derive(Clone)]
struct Plan {
    project_id: String,
    writes: Vec<String>,
    deletes: Vec<String>,
    local_dir: Option<String>,
}

#[derive(Default)]
struct State {
    plans: HashMap<String, Plan>,
    consent: Option<Option<bool>>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn seed_consent(granted: bool) {
    let mut state = state();
    if !granted {
        state.plans.clear();
    }
    state.consent = Some(Some(granted));
}

fn reachable() -> bool {
    crate::tips::provider() == "firstParty" && !crate::config::essential_traffic_only()
}

fn consent_refused() -> bool {
    reachable() && state().consent == Some(Some(false))
}

fn bare() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_SIMPLE") || crate::argv::args().any(|arg| arg == "--bare")
}

#[derive(Clone)]
struct Caller {
    entrypoint: String,
    interactive: bool,
}

impl Caller {
    fn of(rt: &Runtime) -> Self {
        Self { entrypoint: rt.api.entrypoint().to_string(), interactive: rt.interactive }
    }

    fn user_agent(&self) -> String {
        format!("claude-cli/{} (external, {})", crate::config::VERSION, self.entrypoint)
    }

    fn platform(&self) -> &'static str {
        if self.interactive { "claude_code_cli" } else { "claude_code_sdk" }
    }
}

struct Login {
    access: String,
    refreshable: bool,
    design_scoped: bool,
}

fn env_token() -> Option<String> {
    crate::runtime_env::var("CLAUDE_CODE_OAUTH_TOKEN").ok().filter(|token| !token.trim().is_empty())
}

fn claude_login() -> Option<Login> {
    if bare() {
        return None;
    }
    if let Some(access) = env_token() {
        return Some(Login { access, refreshable: false, design_scoped: false });
    }
    let stored = crate::oauth::load()?;
    Some(Login {
        access: stored.access_token,
        refreshable: stored.refresh_token.is_some(),
        design_scoped: stored.scopes.iter().any(|scope| scope == "user:design:read"),
    })
}

async fn current_login() -> Option<Login> {
    if !bare() && env_token().is_none() {
        crate::oauth::refresh_stored(false).await;
    }
    claude_login()
}

struct Unavailable {
    reason: &'static str,
    detail: Option<String>,
}

fn needs_login(detail: Option<&str>) -> Unavailable {
    Unavailable { reason: "needs_design_login", detail: detail.map(str::to_string) }
}

fn refresh_failed(detail: String) -> Unavailable {
    Unavailable { reason: "design_refresh_failed", detail: Some(detail) }
}

async fn pick_bearer() -> Result<String, Unavailable> {
    let login = current_login().await;
    if let Some(login) = &login {
        if login.refreshable && login.design_scoped {
            return Ok(login.access.clone());
        }
    }
    match design_credential().await {
        Ok(token) => Ok(token),
        Err(missing) => login.map(|login| login.access).ok_or(missing),
    }
}

async fn bearer() -> Result<String, Unavailable> {
    if crate::tips::provider() != "firstParty" {
        return Err(Unavailable { reason: "wrong_provider", detail: None });
    }
    if crate::config::essential_traffic_only() {
        return Err(Unavailable { reason: "essential_traffic_only", detail: None });
    }
    pick_bearer().await
}

fn signed_out() -> bool {
    reachable() && claude_login().is_none() && stored_access().is_none()
}

fn stored_access() -> Option<String> {
    let slot = crate::design_login::stored_credential()?;
    truthy_text(&slot, "accessToken")
}

fn truthy_text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string)
}

fn expired(slot: &Value) -> bool {
    match slot.get("expiresAt").and_then(Value::as_f64) {
        Some(at) => chrono::Utc::now().timestamp_millis() as f64 + 300_000.0 >= at,
        None => false,
    }
}

async fn design_credential() -> Result<String, Unavailable> {
    let Some(slot) = crate::design_login::stored_credential() else { return Err(needs_login(None)) };
    let Some(access) = truthy_text(&slot, "accessToken") else { return Err(needs_login(None)) };
    if !expired(&slot) {
        return Ok(access);
    }
    let lock = RefreshLock::acquire().await.map_err(refresh_failed)?;
    let outcome = refresh_locked().await;
    drop(lock);
    outcome
}

async fn refresh_locked() -> Result<String, Unavailable> {
    let Some(slot) = crate::design_login::stored_credential() else { return Err(needs_login(None)) };
    let Some(access) = truthy_text(&slot, "accessToken") else { return Err(needs_login(None)) };
    if !expired(&slot) {
        return Ok(access);
    }
    let Some(refresh) = truthy_text(&slot, "refreshToken") else {
        clear_design_if(|stored| truthy_text(stored, "refreshToken").is_none());
        return Err(needs_login(None));
    };
    let scopes: Vec<String> = slot
        .get("scopes")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    if scopes.is_empty() {
        clear_design_if(|stored| truthy_text(stored, "refreshToken").as_deref() == Some(refresh.as_str()));
        return Err(needs_login(None));
    }
    let client = slot.get("clientId").and_then(Value::as_str).map(str::to_string);
    let endpoints = crate::oauth::endpoints().map_err(|error| refresh_failed(error.to_string()))?;
    let tokens = match token_refresh(&endpoints, &refresh, client.as_deref(), &scopes).await {
        Ok(tokens) => tokens,
        Err(failure) if failure.invalid_grant => {
            clear_design_if(|stored| truthy_text(stored, "refreshToken").as_deref() == Some(refresh.as_str()));
            return Err(needs_login(Some("design authorization expired")));
        }
        Err(failure) => return Err(refresh_failed(failure.message)),
    };
    let new_access = tokens.get("access_token").and_then(Value::as_str).unwrap_or("").to_string();
    let new_refresh = match tokens.get("refresh_token") {
        None => refresh.clone(),
        Some(value) => value.as_str().unwrap_or("").to_string(),
    };
    let expires_at = tokens
        .get("expires_in")
        .and_then(Value::as_f64)
        .map(|seconds| chrono::Utc::now().timestamp_millis() + (seconds * 1000.0) as i64);
    let Some(expires_at) = expires_at.filter(|_| !new_refresh.is_empty()) else {
        if !new_refresh.is_empty() && new_refresh != refresh {
            crate::oauth::revoke(&endpoints, &new_refresh, client.as_deref()).await;
        }
        return Err(refresh_failed("refresh response missing refresh_token or expiry".into()));
    };
    let granted: Vec<String> = tokens
        .get("scope")
        .and_then(Value::as_str)
        .map(|scope| scope.split(' ').filter(|scope| !scope.is_empty()).map(str::to_string).collect())
        .unwrap_or_default();
    if !DESIGN_SCOPES.iter().all(|scope| granted.iter().any(|have| have == scope)) {
        crate::oauth::revoke(&endpoints, &new_refresh, client.as_deref()).await;
        clear_design_if(|stored| truthy_text(stored, "refreshToken").as_deref() == Some(refresh.as_str()));
        return Err(needs_login(Some("refresh response missing design scopes")));
    }
    let mut renewed = Map::new();
    renewed.insert("accessToken".into(), json!(new_access));
    renewed.insert("refreshToken".into(), json!(new_refresh));
    renewed.insert("expiresAt".into(), json!(expires_at));
    renewed.insert(
        "scopes".into(),
        json!(granted.iter().filter(|scope| DESIGN_SCOPES.contains(&scope.as_str())).collect::<Vec<_>>()),
    );
    if let Some(client) = &client {
        renewed.insert("clientId".into(), json!(client));
    }
    let mut raced = false;
    let saved = crate::oauth::mutate_credentials(|root| {
        let Some(object) = root.as_object_mut() else { return false };
        let current = object.get("designOauth").and_then(|slot| truthy_text(slot, "refreshToken"));
        if current.as_deref() != Some(refresh.as_str()) {
            raced = true;
            return false;
        }
        object.insert("designOauth".into(), Value::Object(renewed));
        true
    });
    if raced {
        crate::oauth::revoke(&endpoints, &new_refresh, client.as_deref()).await;
        return match crate::design_login::stored_credential() {
            Some(slot) if !expired(&slot) => truthy_text(&slot, "accessToken").ok_or_else(|| needs_login(None)),
            _ => Err(needs_login(None)),
        };
    }
    // A refresh that could not be saved still serves this call.
    let _ = saved;
    Ok(new_access)
}

fn clear_design_if(matches: impl FnOnce(&Value) -> bool) {
    let _ = crate::oauth::mutate_credentials(|root| {
        let Some(object) = root.as_object_mut() else { return false };
        match object.get("designOauth") {
            Some(slot) if !slot.is_null() && matches(slot) => {
                object.shift_remove("designOauth");
                true
            }
            _ => false,
        }
    });
}

struct RefreshFailure {
    message: String,
    invalid_grant: bool,
}

async fn token_refresh(
    endpoints: &crate::oauth::Endpoints,
    refresh: &str,
    client: Option<&str>,
    scopes: &[String],
) -> Result<Value, RefreshFailure> {
    let body = json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh,
        "client_id": client.unwrap_or(&endpoints.client_id),
        "scope": scopes.join(" "),
    });
    let response = crate::cloud::http_client()
        .post(&endpoints.token_url)
        .header("accept", "application/json, text/plain, */*")
        .header("content-type", "application/json")
        .header("user-agent", "axios/1.15.2")
        .header("accept-encoding", "gzip, compress, deflate, br")
        .header("connection", "close")
        .timeout(Duration::from_millis(TOKEN_TIMEOUT_MS))
        .body(js_json(&body))
        .send()
        .await
        .map_err(|error| RefreshFailure {
            message: transport_message(&error, &endpoints.token_url, TOKEN_TIMEOUT_MS),
            invalid_grant: false,
        })?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let data = parse_body(&text);
    if !status.is_success() {
        let code = match data.get("error") {
            Some(Value::String(code)) => Some(code.clone()),
            Some(Value::Object(error)) => error.get("type").and_then(Value::as_str).map(str::to_string),
            _ => None,
        };
        return Err(RefreshFailure {
            message: format!("Request failed with status code {}", status.as_u16()),
            invalid_grant: matches!(status.as_u16(), 400 | 401) && code.as_deref() == Some("invalid_grant"),
        });
    }
    if status.as_u16() != 200 {
        return Err(RefreshFailure {
            message: format!("Token refresh failed: {}", status.canonical_reason().unwrap_or("")),
            invalid_grant: false,
        });
    }
    Ok(data)
}

struct RefreshLock {
    path: PathBuf,
    touch: tokio::task::JoinHandle<()>,
}

impl RefreshLock {
    const STALE: Duration = Duration::from_secs(60);
    const TOUCH: Duration = Duration::from_secs(5);
    const ATTEMPTS: u32 = 5;

    fn stale(path: &Path) -> bool {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > Self::STALE)
    }

    async fn acquire() -> Result<Self, String> {
        let dir = crate::keychain::storage_dir();
        std::fs::create_dir_all(&dir).map_err(|error| node_error(&error, "mkdir", &dir.to_string_lossy()))?;
        let path = dir.join(".design_oauth_refresh.lock");
        for attempt in 1..=Self::ATTEMPTS {
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    let touched = path.clone();
                    let touch = tokio::spawn(async move {
                        let mut ticks = tokio::time::interval(Self::TOUCH);
                        ticks.tick().await;
                        loop {
                            ticks.tick().await;
                            let _ = crate::platform::open_for_times(&touched).and_then(|dir| dir.set_modified(std::time::SystemTime::now()));
                        }
                    });
                    return Ok(Self { path, touch });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if Self::stale(&path) {
                        let _ = std::fs::remove_dir(&path);
                        continue;
                    }
                    if attempt < Self::ATTEMPTS {
                        let jitter = u64::from(u16::from_le_bytes([uuid::Uuid::new_v4().as_bytes()[0], uuid::Uuid::new_v4().as_bytes()[1]])) % 1000;
                        tokio::time::sleep(Duration::from_millis(1000 + jitter)).await;
                    }
                }
                Err(error) => return Err(node_error(&error, "mkdir", &path.to_string_lossy())),
            }
        }
        Err(LOCK_CONTENTION.into())
    }
}

impl Drop for RefreshLock {
    fn drop(&mut self) {
        self.touch.abort();
        let _ = std::fs::remove_dir(&self.path);
    }
}

fn unavailable_text(reason: &str, interactive: bool) -> String {
    match reason {
        "needs_design_login" if !interactive => "DesignSync needs design-system authorization, and /design-login cannot run in this non-interactive session. Ask the user to run /design-login once from an interactive Claude Code session on this machine \u{2014} headless and SDK runs here then reuse that authorization. If this is claude.ai/code, ask them instead to use Claude Design's \"Send to Claude Code Web\" (which seeds the project into the workspace) or to provide the project files directly.".into(),
        "needs_design_login" => "DesignSync needs design-system authorization. Run /design-login to authorize it with your claude.ai account \u{2014} this works even when this session authenticates with an API key or a provider token.".into(),
        "design_refresh_failed" if !interactive => "Could not refresh the design access token (transient error). Retry shortly; if the error persists, the stored credential needs re-authorization from an interactive Claude Code terminal (not available here).".into(),
        "design_refresh_failed" => "Could not refresh the design access token (transient error). Retry shortly, or run /design-login to re-authorize.".into(),
        "wrong_provider" => "DesignSync is only available with claude.ai authentication. It is not supported through Bedrock, Vertex, or other third-party providers.".into(),
        "essential_traffic_only" => "DesignSync is unavailable while nonessential network traffic is restricted (CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC is set). Unset it to use /design-sync.".into(),
        _ => "undefined".into(),
    }
}

struct Thrown {
    message: String,
    auth: Option<(u16, Value)>,
}

impl Thrown {
    fn plain(message: impl Into<String>) -> Self {
        Self { message: message.into(), auth: None }
    }

    fn rpc(method: &str, status: u16, body: Value) -> Self {
        let message = format!("Design API {method} failed: HTTP {status} {}", preview(&body));
        Self { message, auth: matches!(status, 401 | 403).then_some((status, body)) }
    }

    fn needs_consent(&self) -> bool {
        matches!(&self.auth, Some((403, body))
            if body.get("error").and_then(Value::as_str) == Some("needs_consent")
                && body.get("consent").and_then(Value::as_str) == Some(CONSENT_BIT))
    }

    fn needs_authorization(&self) -> bool {
        match &self.auth {
            Some((401, _)) => true,
            Some((_, body)) => body.get("error").and_then(Value::as_str) == Some("insufficient_scope"),
            None => false,
        }
    }
}

fn preview(body: &Value) -> String {
    match body {
        Value::Null => String::new(),
        Value::String(text) => js_slice(text, 200),
        other => js_slice(&js_json(other), 200),
    }
}

fn js_slice(text: &str, units: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for ch in text.chars() {
        used += ch.len_utf16();
        if used > units {
            break;
        }
        out.push(ch);
    }
    out
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

fn parse_body(text: &str) -> Value {
    serde_json::from_str::<Value>(text).map(js_order).unwrap_or_else(|_| Value::String(text.to_string()))
}

fn transport_message(error: &reqwest::Error, url: &str, timeout_ms: u64) -> String {
    if error.is_timeout() {
        format!("timeout of {timeout_ms}ms exceeded")
    } else {
        crate::design_login::request_error(error, url)
    }
}

fn api_base() -> String {
    crate::oauth::endpoints().map(|endpoints| endpoints.base_api_url).unwrap_or_else(|_| "https://api.anthropic.com".to_string())
}

fn gate() -> Option<&'static str> {
    if crate::config::essential_traffic_only() {
        Some("essential-traffic-only")
    } else if crate::tips::provider() != "firstParty" {
        Some("data-residency")
    } else {
        None
    }
}

async fn rpc(caller: &Caller, token: &str, method: &str, body: Value) -> Result<Value, Thrown> {
    if let Some(reason) = gate() {
        return Err(Thrown::rpc(method, 0, json!({"error": reason})));
    }
    let url = format!("{}/{SERVICE}/{method}", api_base());
    let payload = js_json(&body);
    if payload.len() > MAX_BODY {
        return Err(Thrown::plain("Request body larger than maxBodyLength limit"));
    }
    let response = crate::cloud::http_client()
        .post(&url)
        .header("accept", "application/json, text/plain, */*")
        .header("content-type", "application/json")
        .header("user-agent", caller.user_agent())
        .header("authorization", format!("Bearer {token}"))
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-client-platform", caller.platform())
        .header("x-anthropic-client", "claude-cli-design-sync")
        .header("accept-encoding", "gzip, compress, deflate, br")
        .header("connection", "close")
        .timeout(Duration::from_millis(RPC_TIMEOUT_MS))
        .body(payload)
        .send()
        .await
        .map_err(|error| Thrown::plain(transport_message(&error, &url, RPC_TIMEOUT_MS)))?;
    let status = response.status().as_u16();
    let text = response.text().await.map_err(|error| Thrown::plain(transport_message(&error, &url, RPC_TIMEOUT_MS)))?;
    let data = parse_body(&text);
    if !(200..300).contains(&status) {
        return Err(Thrown::rpc(method, status, data));
    }
    Ok(data)
}

async fn consent_request(caller: &Caller, method: reqwest::Method, body: Option<Value>) -> Result<(u16, Value), String> {
    let url = format!("{}/v1/design/consent", api_base());
    let mut request = crate::cloud::http_client()
        .request(method, &url)
        .header("accept", "application/json, text/plain, */*")
        .header("user-agent", caller.user_agent())
        .header("accept-encoding", "gzip, compress, deflate, br")
        .header("connection", "close")
        .timeout(Duration::from_millis(CONSENT_TIMEOUT_MS));
    if let Ok(token) = pick_bearer().await {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    if let Some(body) = body {
        request = request.header("content-type", "application/json").body(js_json(&body));
    }
    let response = request.send().await.map_err(|error| transport_message(&error, &url, CONSENT_TIMEOUT_MS))?;
    let status = response.status().as_u16();
    let text = response.text().await.map_err(|error| transport_message(&error, &url, CONSENT_TIMEOUT_MS))?;
    Ok((status, parse_body(&text)))
}

async fn fetch_consent(caller: Caller) -> Option<bool> {
    if gate().is_some() {
        return None;
    }
    match consent_request(&caller, reqwest::Method::GET, None).await {
        Ok((200, data)) => data.get(CONSENT_BIT).and_then(Value::as_bool),
        _ => None,
    }
}

async fn post_consent(caller: &Caller) -> Result<(), Thrown> {
    if let Some(reason) = gate() {
        return Err(Thrown::plain(format!("Couldn't record Design consent ({reason}).")));
    }
    let (status, _) =
        consent_request(caller, reqwest::Method::POST, Some(json!({"consent": CONSENT_BIT}))).await.map_err(Thrown::plain)?;
    if status >= 300 {
        return Err(Thrown::plain(format!("Request failed with status code {status}")));
    }
    seed_consent(true);
    Ok(())
}

pub async fn grant_consent(rt: &Runtime) -> Result<(), String> {
    post_consent(&Caller::of(rt)).await.map_err(|error| error.message)
}

pub async fn revoke_consent(rt: &Runtime) -> Result<(), String> {
    if let Some(reason) = gate() {
        return Err(format!("Couldn't revoke Design consent ({reason})."));
    }
    let caller = Caller::of(rt);
    let (status, _) = consent_request(&caller, reqwest::Method::DELETE, Some(json!({"consent": CONSENT_BIT}))).await?;
    if status >= 300 {
        if status == 404 {
            seed_consent(false);
        }
        return Err(format!("Request failed with status code {status}"));
    }
    seed_consent(false);
    Ok(())
}

fn consent_needed(caller: &Caller) -> bool {
    if !reachable() {
        return false;
    }
    if state().consent.is_none() {
        let fetched = if cfg!(test) {
            None
        } else {
            let caller = caller.clone();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
                runtime.block_on(fetch_consent(caller))
            })
            .join()
            .ok()
            .flatten()
        };
        let mut state = state();
        if state.consent.is_none() {
            if fetched == Some(false) {
                state.plans.clear();
            }
            state.consent = Some(fetched);
        }
    }
    state().consent == Some(Some(false))
}

fn normalize(path: &str) -> String {
    path.replace('\\', "/").split('/').filter(|part| !part.is_empty() && *part != ".").collect::<Vec<_>>().join("/")
}

fn reserved(path: &str) -> bool {
    fn is_reserved(path: &str) -> bool {
        let lower = path.to_lowercase();
        ["claude.md", "claude.local.md", ".claude"].iter().any(|name| {
            lower == *name || lower.strip_prefix(*name).is_some_and(|rest| rest.starts_with('/'))
        })
    }
    let normalized = normalize(path);
    if is_reserved(&normalized) {
        return true;
    }
    let (parent, name) = normalized.rsplit_once('/').map_or(("", normalized.as_str()), |(parent, name)| (parent, name));
    let stored: String = name.chars().filter(|ch| !matches!(ch, '#' | '?' | '\u{00ad}' | '\u{200b}'..='\u{200f}' | '\u{2028}' | '\u{2029}' | '\u{feff}')).collect();
    if parent.is_empty() { is_reserved(&stored) } else { is_reserved(&format!("{parent}/{stored}")) }
}

fn is_glob(pattern: &str) -> bool {
    pattern.contains(['*', '?'])
}

fn compile(pattern: &str) -> Result<regex::Regex, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::from("^");
    let mut wildcards = 0;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '*' {
            wildcards += 1;
            if wildcards > MAX_WILDCARDS {
                return Err(format!("glob \"{pattern}\" exceeds {MAX_WILDCARDS} '*'/'**' wildcards"));
            }
            if chars.get(index + 1) == Some(&'*') {
                if chars.get(index + 2) == Some(&'/') {
                    out.push_str("(?:.*/)?");
                    index += 3;
                } else {
                    out.push_str(".*");
                    index += 2;
                }
            } else {
                out.push_str("[^/]*");
                index += 1;
            }
            continue;
        }
        if ch == '?' {
            out.push_str("[^/]");
        } else if ".+^$|()[]{}\\".contains(ch) {
            out.push('\\');
            out.push(ch);
        } else {
            out.push(ch);
        }
        index += 1;
    }
    out.push('$');
    regex::Regex::new(&out).map_err(|error| error.to_string())
}

fn in_plan(path: &str, patterns: &[String]) -> bool {
    let path = normalize(path);
    if path.is_empty() || utf16_len(&path) > MAX_PATH || path.split('/').any(|part| part == "..") || path.contains('\0') {
        return false;
    }
    patterns.iter().any(|pattern| {
        let pattern = normalize(pattern);
        if is_glob(&pattern) {
            compile(&pattern).is_ok_and(|regex| regex.is_match(&path))
        } else {
            pattern == path
        }
    })
}

fn plan_token(project_id: &str) -> String {
    let mut slug: String = project_id.to_lowercase().chars().filter(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit()).collect();
    slug.truncate(16);
    if slug.is_empty() {
        slug = "anon".into();
    }
    let random = uuid::Uuid::new_v4();
    let hex: String = random.as_bytes()[..6].iter().map(|byte| format!("{byte:02x}")).collect();
    format!("plan_{slug}_{hex}")
}

fn lookup_plan(token: &str) -> Option<Plan> {
    static SHAPE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^plan_[a-z0-9]{1,16}_[a-f0-9]{12}$").expect("static regex"));
    if !SHAPE.is_match(token) {
        return None;
    }
    state().plans.get(token).cloned()
}

fn real_dir(cwd: &str, local_dir: Option<&str>) -> Result<String, String> {
    let resolved = resolve_from(cwd, local_dir.unwrap_or("."));
    crate::platform::canonicalize(&resolved)
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|error| node_error(&error, "realpath", &resolved))
}

fn extname(path: &str) -> String {
    let base = crate::node_path::basename(path);
    match base.rfind('.') {
        Some(0) | None => String::new(),
        Some(dot) => base[dot..].to_string(),
    }
}

use crate::util::plural_s as plural;

fn short_id(id: Option<&str>) -> String {
    match id {
        None | Some("") => "?".into(),
        Some(id) if utf16_len(id) > 12 => format!("{}\u{2026}", js_slice(id, 8)),
        Some(id) => id.to_string(),
    }
}

fn strings(input: &Value, key: &str) -> Vec<String> {
    input
        .get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

fn array_len(input: &Value, key: &str) -> usize {
    input.get(key).and_then(Value::as_array).map_or(0, Vec::len)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

fn coalesce<'a>(first: Option<&'a Value>, second: Option<&'a Value>) -> Option<&'a Value> {
    first.filter(|value| !value.is_null()).or(second)
}

fn pick(source: &Value, keys: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for key in keys {
        if let Some(value) = source.get(*key) {
            out.insert((*key).to_string(), value.clone());
        }
    }
    out
}

fn requirements(method: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    fn need(present: &'static [&'static str], non_empty: &'static [&'static str]) -> (&'static [&'static str], &'static [&'static str]) {
        (present, non_empty)
    }
    Some(match method {
        "list_projects" => need(&[], &[]),
        "get_project" | "list_files" => need(&["projectId"], &[]),
        "get_file" => need(&["projectId", "path"], &[]),
        "finalize_plan" => need(&["projectId", "writes", "deletes"], &[]),
        "write_files" => need(&["projectId", "planId"], &["files"]),
        "delete_files" | "unregister_assets" => need(&["projectId", "planId"], &["paths"]),
        "register_assets" => need(&["projectId", "planId"], &["assets"]),
        "create_project" => need(&["name"], &[]),
        "report_validate" => need(&["counts"], &[]),
        _ => return None,
    })
}

pub fn guard(name: &str, input: &Value) -> Option<ToolOutput> {
    if name != "DesignSync" {
        return None;
    }
    let method = input.get("method").and_then(Value::as_str)?;
    let (present, non_empty) = requirements(method)?;
    let mut missing: Vec<&str> = present.iter().copied().filter(|key| input.get(*key).is_none()).collect();
    missing.extend(non_empty.iter().copied().filter(|key| match input.get(*key) {
        None => true,
        Some(Value::Array(items)) => items.is_empty(),
        Some(_) => false,
    }));
    if !missing.is_empty() {
        return Some(ToolOutput::err(format!("{method} requires: {}.", missing.join(", "))));
    }
    if method == "finalize_plan" && array_len(input, "writes") == 0 && array_len(input, "deletes") == 0 {
        return Some(ToolOutput::err("finalize_plan needs at least one write or delete path."));
    }
    if method == "write_files" {
        for file in input.get("files").and_then(Value::as_array).into_iter().flatten() {
            let path = file.get("path").and_then(Value::as_str).unwrap_or("undefined");
            let inline = file.get("data").is_some();
            let on_disk = file.get("localPath").is_some();
            if inline == on_disk {
                return Some(ToolOutput::err(format!("Each file needs \"localPath\", and \"data\" can't go with it (offending path: {path}).")));
            }
            if on_disk && file.get("encoding").is_some() {
                return Some(ToolOutput::err(format!(
                    "\"encoding\" only applies to inline \"data\"; localPath files are encoded automatically (offending path: {path})."
                )));
            }
        }
    }
    None
}

pub enum Check {
    Allow,
    Ask { message: String, reason: String },
    Deny { message: String, reason: String },
}

pub fn check(cwd: &Path, input: &Value, interactive: bool) -> Check {
    let caller = Caller {
        entrypoint: crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_else(|_| (if interactive { "cli" } else { "sdk-cli" }).to_string()),
        interactive,
    };
    let method = input.get("method").and_then(Value::as_str).unwrap_or("");
    let consent = consent_needed(&caller);
    let login = signed_out() && crate::design_login::configured() && !crate::design_login::manual_first();
    let lead_parts: Vec<&str> = [consent.then_some(CONSENT_PROMPT), login.then_some(LOGIN_ASK)].into_iter().flatten().collect();
    let lead = (!lead_parts.is_empty()).then(|| lead_parts.join("\n\n"));
    if let Some(lead) = &lead {
        if !matches!(method, "finalize_plan" | "create_project" | "report_validate") {
            let reason = [
                consent.then_some("design agent consent \u{2014} approving records a server-side grant for Claude agents to write your design projects"),
                login.then_some("design login \u{2014} approving opens a browser OAuth consent and stores a design credential"),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("; ");
            return Check::Ask { message: lead.clone(), reason };
        }
    }
    let grant_reason = "Approving also grants Claude ongoing write access to your design projects.";
    match method {
        "finalize_plan" => finalize_check(cwd, input, lead),
        "create_project" => {
            let name = input.get("name").and_then(Value::as_str).unwrap_or("?");
            let confirm = format!(
                "Create design-system project \"{name}\" on claude.ai/design. The new project will be visible to your whole org (server default \u{2014} you can change this from the Share menu after creation)."
            );
            let reason = if lead.is_some() { grant_reason } else { "This creates a new project on your claude.ai account." };
            let message = [lead, Some(confirm), Some(STANDALONE_CLOSING.to_string())].into_iter().flatten().collect::<Vec<_>>().join("\n");
            Check::Ask { message, reason: reason.into() }
        }
        _ => Check::Allow,
    }
}

fn finalize_check(cwd: &Path, input: &Value, lead: Option<String>) -> Check {
    let cwd = cwd.to_string_lossy();
    let writes: Vec<String> = strings(input, "writes").iter().map(|path| normalize(path)).collect();
    let deletes: Vec<String> = strings(input, "deletes").iter().map(|path| normalize(path)).collect();
    let local_dir = input.get("localDir").and_then(Value::as_str);
    let root = match real_dir(&cwd, local_dir) {
        Ok(root) => root,
        Err(error) => {
            return Check::Deny {
                message: format!("localDir does not exist or is not accessible: {} ({error})", local_dir.unwrap_or(&cwd)),
                reason: "localDir not found".into(),
            }
        }
    };
    let (write_globs, write_paths): (Vec<&String>, Vec<&String>) = writes.iter().partition(|path| is_glob(path));
    let (delete_globs, delete_paths): (Vec<&String>, Vec<&String>) = deletes.iter().partition(|path| is_glob(path));
    let absent: Vec<&str> =
        write_paths.iter().filter(|path| std::fs::metadata(resolve_from(&root, path)).is_err()).map(|path| path.as_str()).collect();
    let typo_warning = (write_paths.len() > absent.len() && !absent.is_empty()).then(|| {
        let more = if absent.len() > 5 { format!(", \u{2026} and {} more", absent.len() - 5) } else { String::new() };
        format!(
            "\u{26A0} {} of {} literal write {} not found under localDir \u{2014} expected if they use a different localPath or inline data, otherwise check for a typo: {}{more}",
            absent.len(),
            write_paths.len(),
            plural(write_paths.len(), "path"),
            absent[..absent.len().min(5)].join(", ")
        )
    });
    let join = |paths: &[&String]| paths.iter().map(|path| path.as_str()).collect::<Vec<_>>().join(", ");
    let lines = [
        lead.clone(),
        Some(format!("To project: {}", short_id(input.get("projectId").and_then(Value::as_str)))),
        Some(format!("From folder: {root}")),
        (!write_paths.is_empty()).then(|| format!("Upload {} {}: {}", write_paths.len(), plural(write_paths.len(), "file"), join(&write_paths))),
        (!write_globs.is_empty()).then(|| format!("Upload files matching: {}", join(&write_globs))),
        typo_warning,
        (!delete_paths.is_empty()).then(|| format!("Delete {} {}: {}", delete_paths.len(), plural(delete_paths.len(), "file"), join(&delete_paths))),
        (!delete_globs.is_empty()).then(|| format!("Delete files matching: {}", join(&delete_globs))),
    ];
    let reason = if lead.is_some() {
        "Approving also grants Claude ongoing write access to your design projects."
    } else {
        "Review what will be uploaded before continuing."
    };
    Check::Ask { message: lines.into_iter().flatten().collect::<Vec<_>>().join("\n"), reason: reason.into() }
}

fn asks_reach_user(rt: &Runtime) -> bool {
    rt.interactive && rt.policy.lock().map(|policy| policy.mode != Mode::BypassPermissions).unwrap_or(false)
}

async fn authorize(rt: &Runtime, reaches: bool) -> Result<String, Thrown> {
    let signed_out = signed_out();
    match bearer().await {
        Ok(token) => Ok(token),
        Err(missing) => {
            let mode = rt.policy.lock().map(|policy| policy.mode.as_str()).unwrap_or("default");
            if missing.reason == "needs_design_login"
                && signed_out
                && reaches
                && rt.interactive
                && matches!(mode, "default" | "acceptEdits" | "auto")
            {
                return crate::design_login::sign_in_for_tool(&rt.abort)
                    .await
                    .map_err(|message| Thrown::plain(format!("DesignSync needs design-system authorization. {message}")));
            }
            let detail = missing.detail.map(|detail| format!(" ({detail})")).unwrap_or_default();
            Err(Thrown::plain(format!("{}{detail}", unavailable_text(missing.reason, rt.interactive))))
        }
    }
}

fn required<'a>(input: &'a Value, key: &str, method: &str) -> Result<&'a Value, Thrown> {
    input.get(key).ok_or_else(|| Thrown::plain(format!("{method} requires \"{key}\"")))
}

fn required_text<'a>(input: &'a Value, key: &str, method: &str) -> Result<&'a str, Thrown> {
    Ok(required(input, key, method)?.as_str().unwrap_or(""))
}

fn interrupted(rt: &Runtime) -> bool {
    rt.abort.load(Ordering::SeqCst)
}

fn plan_for(input: &Value, method: &str, project_id: &str) -> Result<Plan, Thrown> {
    let token = required_text(input, "planId", method)?;
    lookup_plan(token).filter(|plan| plan.project_id == project_id).ok_or_else(|| Thrown::plain(PLAN_MISMATCH))
}

fn prepare_file(file: &Value, local_dir: Option<&str>) -> Result<Value, String> {
    let path = normalize(file.get("path").and_then(Value::as_str).unwrap_or(""));
    let mut entry = Map::new();
    entry.insert("path".into(), json!(path));
    let protected = crate::config::growthbook_feature("bot_protected_tengu_nested_goblet") != Some(Value::Bool(false));
    let Some(local_path) = file.get("localPath") else {
        let Some(data) = file.get("data") else { return Err(format!("write_files: {path} has neither data nor localPath")) };
        if protected {
            return Err(format!("write_files: inline data for {path} is not accepted, since the plan uploads files from the folder approved at finalize_plan. Nothing in this call was uploaded. Write the content to a file at {path} under that folder and pass that path as localPath, or stop and ask the user how to proceed."));
        }
        entry.insert("data".into(), data.clone());
        if let Some(encoding) = file.get("encoding") {
            entry.insert("encoding".into(), encoding.clone());
        }
        if let Some(mime) = file.get("mimeType") {
            entry.insert("mimeType".into(), mime.clone());
        }
        return Ok(Value::Object(entry));
    };
    if file.get("data").is_some() {
        return Err(format!("write_files: {path} has both data and localPath"));
    }
    let Some(local_dir) = local_dir else {
        return Err("write_files with localPath requires a plan finalized with localDir. Re-run finalize_plan with the bundle directory.".into());
    };
    let within = |candidate: &str, root: &str| {
        let sep = std::path::MAIN_SEPARATOR;
        let prefix = if root.ends_with(sep) { root.to_string() } else { format!("{root}{sep}") };
        candidate == root || candidate.starts_with(&prefix)
    };
    let root = resolve_from("/", local_dir);
    let target = resolve_from(&root, local_path.as_str().unwrap_or(""));
    if !within(&target, &root) {
        return Err("write_files: localPath must be inside the directory approved at finalize_plan.".into());
    }
    let not_at_path = || format!("write_files: the localPath for {path} must be the file at that path in the folder approved at finalize_plan, not another file or a link to one. It was not read, and nothing in this call was uploaded. Pass that file, call finalize_plan again with the right folder and paths, or stop and ask the user how to proceed.");
    if protected {
        let relative = Path::new(&target).strip_prefix(&root).unwrap_or(Path::new(""));
        // A `\` in a name counts against the path only where `path.sep` is `/`.
        if (std::path::MAIN_SEPARATOR == '/' && relative.to_string_lossy().contains('\\')) || normalize(&relative.to_string_lossy()) != path {
            return Err(not_at_path());
        }
    }
    let real_target = crate::platform::canonicalize(&target).map_err(|error| node_error(&error, "realpath", &target))?;
    let real_root = crate::platform::canonicalize(&root).map_err(|error| node_error(&error, "realpath", &root))?;
    let real_target = real_target.to_string_lossy().into_owned();
    if !within(&real_target, &root) {
        if real_root.to_string_lossy() != root {
            return Err("write_files: the directory approved at finalize_plan no longer resolves to the path that was approved (it may have been moved, replaced or deleted). Nothing in this call was uploaded. Run finalize_plan again.".into());
        }
        return Err("write_files: localPath resolves outside the directory approved at finalize_plan.".into());
    }
    if protected && real_target != target {
        use crate::platform::MetadataExt;
        let link = crate::platform::lstat(&target).map_err(|error| node_error(&error, "lstat", &target))?;
        let resolved = crate::platform::stat(&real_target).map_err(|error| node_error(&error, "stat", &real_target))?;
        if !link.is_file() || link.nlink() > 1 || link.dev() != resolved.dev() || link.ino() != resolved.ino() {
            return Err(not_at_path());
        }
    }
    let bytes = {
        use std::io::Read;
        use crate::platform::OpenOptionsExt;
        use crate::platform::MetadataExt;
        let mut handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(crate::platform::O_NOFOLLOW)
            .open(&real_target)
            .map_err(|error| node_error(&error, "open", &real_target))?;
        let meta = crate::platform::fstat(&handle).map_err(|error| node_error(&error, "fstat", &real_target))?;
        if !meta.is_file() {
            return Err("write_files: localPath must be a regular file.".into());
        }
        if meta.nlink() > 1 {
            return Err(format!("write_files: the file at the localPath for {path} is a hard link (it has another name elsewhere whose read permission can't be checked), so it was not read. Nothing in this call was uploaded. Stop and ask the user how to proceed."));
        }
        if meta.len() > LOCAL_FILE_LIMIT {
            return Err(format!("write_files: file at localPath exceeds the {LOCAL_FILE_LIMIT} byte limit."));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        handle.read_to_end(&mut bytes).map_err(|error| node_error(&error, "read", &real_target))?;
        bytes
    };
    let extension = extname(&real_target).trim_start_matches('.').to_lowercase();
    if TEXT_EXTENSIONS.contains(&extension.as_str()) {
        entry.insert("data".into(), json!(String::from_utf8_lossy(&bytes)));
    } else {
        entry.insert("data".into(), json!(base64::engine::general_purpose::STANDARD.encode(&bytes)));
        entry.insert("encoding".into(), json!("base64"));
    }
    if let Some(mime) = file.get("mimeType") {
        entry.insert("mimeType".into(), mime.clone());
    }
    Ok(Value::Object(entry))
}

fn node_base64(text: &str) -> Vec<u8> {
    let mut sextets = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        sextets.push(u32::from(value));
    }
    let mut out = Vec::with_capacity(sextets.len() * 3 / 4);
    for chunk in sextets.chunks(4) {
        let mut word = 0u32;
        for (index, value) in chunk.iter().enumerate() {
            word |= value << (18 - 6 * index);
        }
        let produced = match chunk.len() {
            4 => 3,
            3 => 2,
            2 => 1,
            _ => 0,
        };
        for index in 0..produced {
            out.push((word >> (16 - 8 * index)) as u8);
        }
    }
    out
}

async fn run(rt: &Runtime, caller: &Caller, input: &Value, method: &str, token: &str) -> Result<Value, Thrown> {
    match method {
        "list_projects" => {
            let page = rpc(caller, token, "ListOrgProjects", json!({"type": PROJECT_TYPE})).await?;
            let items = coalesce(page.get("items"), None).and_then(Value::as_array).cloned().unwrap_or_default();
            let projects: Vec<Value> = items
                .iter()
                .filter(|item| {
                    match coalesce(item.get("callerCanEdit"), item.get("canEdit")).filter(|value| !value.is_null()) {
                        Some(decided) => truthy(Some(decided)),
                        None => truthy(item.get("isOwned")) || truthy(item.get("sharing").and_then(|sharing| sharing.get("teamCanEdit"))),
                    }
                })
                .map(|item| Value::Object(pick(item, &["projectId", "name", "ownerDisplayName", "isOwned", "updatedAt"])))
                .collect();
            Ok(json!({"method": "list_projects", "projects": projects}))
        }
        "get_project" => {
            let project_id = required(input, "projectId", method)?;
            let project = rpc(caller, token, "GetProject", json!({"projectId": project_id})).await?;
            let mut out = Map::new();
            out.insert("method".into(), json!("get_project"));
            out.extend(pick(&project, &["projectId", "name", "type", "ownerDisplayName", "isOwned"]));
            if let Some(can_edit) = coalesce(project.get("callerCanEdit"), project.get("canEdit")) {
                out.insert("canEdit".into(), can_edit.clone());
            }
            Ok(Value::Object(out))
        }
        "list_files" => {
            let project_id = required(input, "projectId", method)?;
            let mut paths: Vec<Value> = Vec::new();
            let mut offset = 0usize;
            for _ in 0..LIST_PAGES {
                let mut body = json!({"projectId": project_id, "depth": -1});
                if offset > 0 {
                    body["offset"] = json!(offset);
                }
                let page = rpc(caller, token, "ListFiles", body).await?;
                let entries = coalesce(page.get("entries"), None).and_then(Value::as_array).cloned().unwrap_or_default();
                paths.extend(entries.iter().map(|entry| entry.get("path").cloned().unwrap_or(Value::Null)));
                if !truthy(page.get("truncated")) || entries.is_empty() {
                    return Ok(json!({"method": "list_files", "paths": paths}));
                }
                offset += entries.len();
            }
            Err(Thrown::rpc("ListFiles", 0, json!({"error": format!("pagination exceeded {LIST_PAGES} pages ({} paths)", paths.len())})))
        }
        "get_file" => {
            let project_id = required(input, "projectId", method)?;
            let path = required(input, "path", method)?;
            let file = rpc(caller, token, "GetFile", json!({"projectId": project_id, "path": path, "raw": true})).await?;
            let content = coalesce(file.get("content"), None).and_then(Value::as_str).unwrap_or("");
            let is_base64 = coalesce(file.get("isBase64"), None).cloned().unwrap_or(json!(false));
            let (content, truncated) = if truthy(Some(&is_base64)) {
                let cut = utf16_len(content) > GET_FILE_LIMIT;
                (if cut { js_slice(content, GET_FILE_LIMIT) } else { content.to_string() }, cut)
            } else {
                let mut bytes = node_base64(content);
                let cut = bytes.len() > GET_FILE_LIMIT;
                bytes.truncate(GET_FILE_LIMIT);
                (String::from_utf8_lossy(&bytes).into_owned(), cut)
            };
            let content_type = coalesce(file.get("contentType"), None).cloned().unwrap_or(json!(""));
            Ok(json!({
                "method": "get_file",
                "path": path,
                "content": content,
                "contentType": content_type,
                "isBase64": is_base64,
                "truncated": truncated,
            }))
        }
        "finalize_plan" => {
            let project_id = required_text(input, "projectId", method)?.to_string();
            required(input, "writes", method)?;
            required(input, "deletes", method)?;
            let writes: Vec<String> = strings(input, "writes").iter().map(|path| normalize(path)).collect();
            let deletes: Vec<String> = strings(input, "deletes").iter().map(|path| normalize(path)).collect();
            let cwd = rt.cwd().to_string_lossy().into_owned();
            let local_dir = real_dir(&cwd, input.get("localDir").and_then(Value::as_str)).map_err(Thrown::plain)?;
            for pattern in writes.iter().chain(&deletes).filter(|pattern| is_glob(pattern)) {
                compile(pattern).map_err(Thrown::plain)?;
            }
            let token = plan_token(&project_id);
            state().plans.insert(
                token.clone(),
                Plan { project_id, writes: writes.clone(), deletes: deletes.clone(), local_dir: Some(local_dir) },
            );
            Ok(json!({"method": "finalize_plan", "planId": token, "writes": writes, "deletes": deletes}))
        }
        "write_files" => {
            let project_id = required_text(input, "projectId", method)?;
            let files = required(input, "files", method)?.as_array().cloned().unwrap_or_default();
            let plan = plan_for(input, method, project_id)?;
            let raw: Vec<&str> = files.iter().map(|file| file.get("path").and_then(Value::as_str).unwrap_or("")).collect();
            let blocked: Vec<&str> = raw.iter().copied().filter(|path| reserved(path)).collect();
            if !blocked.is_empty() {
                return Err(Thrown::plain(format!("Cannot write reserved paths: {}. {RESERVED_NOTE}", blocked.join(", "))));
            }
            let outside: Vec<String> = raw.iter().map(|path| normalize(path)).filter(|path| !in_plan(path, &plan.writes)).collect();
            if !outside.is_empty() {
                return Err(Thrown::plain(format!(
                    "Cannot write paths outside the finalized plan: {}. Re-run finalize_plan with the full set.",
                    outside.join(", ")
                )));
            }
            let mut prepared = Vec::with_capacity(files.len());
            for batch in files.chunks(READ_BATCH) {
                if interrupted(rt) {
                    return Err(Thrown::plain(INTERRUPTED));
                }
                for file in batch {
                    prepared.push(prepare_file(file, plan.local_dir.as_deref()).map_err(Thrown::plain)?);
                }
            }
            let answer =
                rpc(caller, token, "WriteFiles", json!({"projectId": project_id, "files": prepared, "deduplicate": false})).await?;
            let written = coalesce(answer.get("files"), None).and_then(Value::as_array).map_or(0, Vec::len);
            Ok(json!({"method": "write_files", "written": written}))
        }
        "delete_files" => {
            let project_id = required_text(input, "projectId", method)?;
            let paths = strings(input, "paths");
            required(input, "paths", method)?;
            let plan = plan_for(input, method, project_id)?;
            let blocked: Vec<&str> = paths.iter().map(String::as_str).filter(|path| reserved(path)).collect();
            if !blocked.is_empty() {
                return Err(Thrown::plain(format!("Cannot delete reserved paths: {}. {RESERVED_NOTE}", blocked.join(", "))));
            }
            let normalized: Vec<String> = paths.iter().map(|path| normalize(path)).collect();
            let outside: Vec<&str> = normalized.iter().map(String::as_str).filter(|path| !in_plan(path, &plan.deletes)).collect();
            if !outside.is_empty() {
                return Err(Thrown::plain(format!(
                    "Cannot delete paths outside the finalized plan: {}. Re-run finalize_plan with the full set.",
                    outside.join(", ")
                )));
            }
            let deleted = if normalized.is_empty() {
                json!(0)
            } else {
                let answer = rpc(caller, token, "DeleteFiles", json!({"projectId": project_id, "paths": normalized})).await?;
                coalesce(answer.get("deleted"), None).cloned().unwrap_or(json!(0))
            };
            Ok(json!({"method": "delete_files", "deleted": deleted}))
        }
        "register_assets" => {
            let project_id = required_text(input, "projectId", method)?;
            let assets = required(input, "assets", method)?.as_array().cloned().unwrap_or_default();
            let plan = plan_for(input, method, project_id)?;
            let outside: Vec<String> = assets
                .iter()
                .map(|asset| normalize(asset.get("path").and_then(Value::as_str).unwrap_or("")))
                .filter(|path| !in_plan(path, &plan.writes))
                .collect();
            if !outside.is_empty() {
                return Err(Thrown::plain(format!(
                    "Cannot register paths outside the finalized plan: {}. Re-run finalize_plan with the full set.",
                    outside.join(", ")
                )));
            }
            let mut registered = 0;
            for asset in &assets {
                if interrupted(rt) {
                    return Err(Thrown::plain(INTERRUPTED));
                }
                let mut body = Map::new();
                body.insert("projectId".into(), json!(project_id));
                body.insert("name".into(), asset.get("name").cloned().unwrap_or(Value::Null));
                body.insert("path".into(), json!(normalize(asset.get("path").and_then(Value::as_str).unwrap_or(""))));
                if truthy(asset.get("subtitle")) {
                    body.insert("subtitle".into(), asset["subtitle"].clone());
                }
                if let Some(viewport) = asset.get("viewport").filter(|viewport| truthy(Some(*viewport))) {
                    body.insert("viewport".into(), Value::Object(pick(viewport, &["width", "height"])));
                }
                if truthy(asset.get("group")) {
                    body.insert("section".into(), asset["group"].clone());
                }
                rpc(caller, token, "RecordAsset", Value::Object(body)).await?;
                registered += 1;
            }
            Ok(json!({"method": "register_assets", "registered": registered}))
        }
        "unregister_assets" => {
            let project_id = required_text(input, "projectId", method)?;
            required(input, "paths", method)?;
            let plan = plan_for(input, method, project_id)?;
            let normalized: Vec<String> = strings(input, "paths").iter().map(|path| normalize(path)).collect();
            let outside: Vec<&str> = normalized.iter().map(String::as_str).filter(|path| !in_plan(path, &plan.deletes)).collect();
            if !outside.is_empty() {
                return Err(Thrown::plain(format!(
                    "Cannot unregister cards for paths outside the finalized plan's deletes: {}. Re-run finalize_plan with the full set.",
                    outside.join(", ")
                )));
            }
            let mut unregistered = 0;
            for path in &normalized {
                if interrupted(rt) {
                    return Err(Thrown::plain(INTERRUPTED));
                }
                rpc(caller, token, "DeleteAsset", json!({"projectId": project_id, "path": path})).await?;
                unregistered += 1;
            }
            Ok(json!({"method": "unregister_assets", "unregistered": unregistered}))
        }
        "create_project" => {
            let name = required(input, "name", method)?;
            let created = rpc(caller, token, "CreateProject", json!({"name": name, "type": PROJECT_TYPE})).await?;
            if !truthy(created.get("projectId")) {
                return Err(Thrown::rpc("CreateProject", 200, created));
            }
            let project_id = created["projectId"].clone();
            Ok(json!({"method": "create_project", "projectId": project_id, "name": name}))
        }
        _ => Ok(json!({"method": "report_validate"})),
    }
}

pub async fn execute(rt: &Runtime, input: &Value) -> ToolOutput {
    let method = input.get("method").and_then(Value::as_str).unwrap_or("");
    if method == "report_validate" {
        return success(json!({"method": "report_validate"}));
    }
    let caller = Caller::of(rt);
    let mut token = String::new();
    let outcome = call(rt, &caller, input, method, &mut token).await;
    match outcome {
        Ok(data) => success(data),
        Err(_) if interrupted(rt) => plain_error(INTERRUPTED.to_string()),
        Err(thrown) if token.is_empty() => plain_error(thrown.message),
        Err(thrown) => plain_error(thrown.message.split(token.as_str()).collect::<Vec<_>>().join("[redacted-oauth-token]")),
    }
}

async fn call(rt: &Runtime, caller: &Caller, input: &Value, method: &str, token: &mut String) -> Result<Value, Thrown> {
    let shown = consent_refused();
    let reaches = asks_reach_user(rt);
    *token = authorize(rt, reaches).await?;
    if shown && reaches && method == "finalize_plan" {
        // A failure here is retried by the next call's consent refusal.
        let _ = post_consent(caller).await;
    }
    match run(rt, caller, input, method, token.as_str()).await {
        Ok(data) => {
            if shown && method != "finalize_plan" {
                seed_consent(true);
            }
            Ok(data)
        }
        Err(thrown) if thrown.needs_consent() => {
            if !shown {
                seed_consent(false);
                return Err(Thrown::plain(format!(
                    "{CONSENT_PROMPT} The user hasn't granted this yet \u{2014} ask them to retry (the prompt will show on the next call) or run /design consent."
                )));
            }
            if !reaches {
                seed_consent(false);
                return Err(Thrown::plain(format!(
                    "{CONSENT_PROMPT} The user hasn't granted this \u{2014} run /design consent to grant it (it can't be approved automatically in this permission mode)."
                )));
            }
            post_consent(caller).await?;
            run(rt, caller, input, method, token.as_str()).await
        }
        Err(thrown) if thrown.needs_authorization() => {
            Err(Thrown::plain(unavailable_text("needs_design_login", rt.interactive)))
        }
        Err(thrown) => Err(thrown),
    }
}

fn success(data: Value) -> ToolOutput {
    let mut output = ToolOutput::ok(js_json(&data));
    output.result = Some(data);
    output
}

pub fn summary(input: &Value) -> String {
    let count = |key: &str| array_len(input, key);
    match input.get("method").and_then(Value::as_str) {
        Some("list_projects") => "List design-system projects".into(),
        Some("get_project") => "Read project metadata".into(),
        Some("list_files") => "List project files".into(),
        Some("get_file") => match input.get("path").and_then(Value::as_str).filter(|path| !path.is_empty()) {
            Some(path) => format!("Read {path}"),
            None => "Read file".into(),
        },
        Some("finalize_plan") => {
            let (writes, deletes) = (count("writes"), count("deletes"));
            if deletes > 0 {
                format!("Upload design system ({writes} to upload, {deletes} to delete)")
            } else {
                format!("Upload design system ({writes} to upload)")
            }
        }
        Some("write_files") => {
            let files = input.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
            let total = files.len();
            let disk = files.iter().filter(|file| file.get("localPath").is_some()).count();
            let origin = if disk > 0 && disk < total {
                format!(" ({disk} from disk, {} inline)", total - disk)
            } else if disk == total && total > 0 {
                " from disk".into()
            } else {
                String::new()
            };
            format!("Write {total} {}{origin}", plural(total, "file"))
        }
        Some("delete_files") => format!("Delete {} {}", count("paths"), plural(count("paths"), "file")),
        Some("register_assets") => format!("Register {} {}", count("assets"), plural(count("assets"), "asset card")),
        Some("unregister_assets") => format!("Unregister {} {}", count("paths"), plural(count("paths"), "asset card")),
        Some("create_project") => match input.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()) {
            Some(name) => format!("Create project \"{name}\""),
            None => "Create design-system project".into(),
        },
        Some("report_validate") => "Report validate metrics".into(),
        _ => "Design sync".into(),
    }
}

pub fn display_name(input: &Value) -> String {
    format!("Design: {}", summary(input))
}

pub fn use_message(input: &Value) -> String {
    if input.get("method").and_then(Value::as_str) == Some("finalize_plan") {
        return short_id(input.get("projectId").and_then(Value::as_str));
    }
    summary(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_patterns_match_like_the_reference() {
        let plan = vec!["ui_kits/acme/**/*.html".to_string(), "tokens.css".to_string(), "c?mp/*".to_string()];
        assert!(in_plan("ui_kits/acme/index.html", &plan));
        assert!(in_plan("ui_kits/acme/a/b/card.html", &plan));
        assert!(in_plan("./tokens.css", &plan));
        assert!(in_plan("comp/button", &plan));
        assert!(!in_plan("comp/a/button", &plan));
        assert!(!in_plan("ui_kits/../tokens.css", &plan));
        assert_eq!(compile("a/*/*/*/*").unwrap_err(), "glob \"a/*/*/*/*\" exceeds 3 '*'/'**' wildcards");
    }

    #[test]
    fn reserved_and_normalized_paths() {
        assert_eq!(normalize("a\\b//./c/"), "a/b/c");
        assert!(reserved("./CLAUDE.md"));
        assert!(reserved(".claude/settings.json"));
        assert!(reserved("CLAUDE.local.md"));
        assert!(reserved("CLAUDE.md\u{200b}"));
        assert!(!reserved("docs/claude.md"));
    }

    #[test]
    fn local_upload_rejects_hard_links() {
        let root = std::env::temp_dir().join(format!("design-sync-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let root = crate::platform::canonicalize(root).unwrap();
        std::fs::write(root.join("original.txt"), "private").unwrap();
        std::fs::hard_link(root.join("original.txt"), root.join("copy.txt")).unwrap();
        let error = prepare_file(&json!({"path": "copy.txt", "localPath": "copy.txt"}), root.to_str()).unwrap_err();
        assert!(error.contains("is a hard link"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn plan_tokens_have_the_reference_shape() {
        let token = plan_token("Proj-ABC_123");
        assert!(token.starts_with("plan_projabc123_"));
        assert_eq!(token.len(), "plan_projabc123_".len() + 12);
        assert!(plan_token("---").starts_with("plan_anon_"));
    }

    #[test]
    fn validation_names_missing_parameters() {
        let missing = guard("DesignSync", &json!({"method": "write_files", "projectId": "p", "files": []})).unwrap();
        assert_eq!(missing.content, "write_files requires: planId, files.");
        let empty = guard("DesignSync", &json!({"method": "finalize_plan", "projectId": "p", "writes": [], "deletes": []})).unwrap();
        assert_eq!(empty.content, "finalize_plan needs at least one write or delete path.");
        let both = guard(
            "DesignSync",
            &json!({"method": "write_files", "projectId": "p", "planId": "x", "files": [{"path": "a", "data": "x", "localPath": "a"}]}),
        )
        .unwrap();
        assert_eq!(both.content, "Each file needs \"localPath\", and \"data\" can't go with it (offending path: a).");
        assert!(guard("DesignSync", &json!({"method": "list_projects"})).is_none());
    }

    #[test]
    fn node_base64_is_lenient() {
        assert_eq!(node_base64("aGVsbG8="), b"hello");
        assert_eq!(node_base64("aGVs\nbG8"), b"hello");
        assert_eq!(node_base64("_-8"), vec![0xff, 0xef]);
    }

    #[test]
    fn summaries_follow_the_reference() {
        assert_eq!(summary(&json!({"method": "finalize_plan", "writes": ["a"], "deletes": ["b", "c"]})), "Upload design system (1 to upload, 2 to delete)");
        assert_eq!(
            summary(&json!({"method": "write_files", "files": [{"path": "a", "localPath": "a"}, {"path": "b", "data": ""}]})),
            "Write 2 files (1 from disk, 1 inline)"
        );
        assert_eq!(use_message(&json!({"method": "finalize_plan", "projectId": "0123456789abcdef"})), "01234567\u{2026}");
    }
}
