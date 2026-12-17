use super::start::{headers, server_message, transport_message};
use serde_json::{json, Map, Value};
use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const CALL_LIMIT_MS: u64 = 60_000;
pub(super) const POLL_TIMEOUT_MS: u64 = 10_000;
const LONG_POLL_EXTRA_MS: u64 = 6000;
const ID_MAX: usize = 256;

pub(super) fn safe_id(id: &str) -> bool {
    static SAFE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[a-zA-Z0-9_-]+$").unwrap());
    id.len() <= ID_MAX && SAFE.is_match(id)
}

#[derive(Debug, Clone, Default)]
pub(super) struct ApiError {
    pub message: String,
    pub status: Option<u16>,
    pub auth: bool,
    pub not_found: bool,
    pub epoch_mismatch: bool,
    pub session_not_active: bool,
    pub error_type: Option<String>,
    pub error_reason: Option<String>,
    pub server_message: Option<String>,
    pub resource_type: Option<String>,
    pub timeout: bool,
    pub transport_code: Option<&'static str>,
    pub retry_after: Option<Duration>,
    pub aborted: bool,
    pub final_: bool,
}

impl ApiError {
    fn plain(message: impl Into<String>) -> Self {
        ApiError { message: message.into(), final_: false, ..Default::default() }
    }

    fn aborted() -> Self {
        ApiError { message: "canceled".into(), aborted: true, ..Default::default() }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn server_word(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    (!text.is_empty() && text.len() <= 64 && text.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')).then(|| text.to_string())
}

fn error_field(body: &Value, key: &str) -> Option<String> {
    body.get("error")?.get(key)?.as_str().map(str::to_string)
}

pub(super) fn check(status: u16, body: &Value, label: &str) -> Result<(), ApiError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let server = server_message(body);
    let suffix = server.as_ref().map(|m| format!(": {m}")).unwrap_or_default();
    let error_type = server_word(body.pointer("/error/type"));
    let error_reason = server_word(body.pointer("/error/reason"));
    let base = ApiError {
        status: Some(status),
        error_type: error_type.clone(),
        error_reason,
        server_message: server.clone(),
        ..Default::default()
    };
    let tidy = |text: String| text.replace("[REDACTED]. Check", "[REDACTED] Check");
    Err(match status {
        401 => ApiError { message: tidy(format!("{label}: Authentication failed (401){suffix}. Check your credentials.")), auth: true, ..base },
        403 => {
            let disabled = error_field(body, "resource").as_deref() == Some("self_hosted_runners_disabled_by_org");
            ApiError {
                message: format!(
                    "{label}: Access denied (403){suffix}. {}",
                    if disabled { "The organization is not enabled for self-hosted environments." } else { "Token may be revoked." }
                ),
                auth: true,
                ..base
            }
        }
        404 => ApiError {
            message: server.clone().unwrap_or_else(|| format!("{label}: Not found (404). The resource may not exist.")),
            not_found: true,
            error_type: error_field(body, "type"),
            resource_type: error_field(body, "resource_type"),
            ..base
        },
        409 if error_type.as_deref() == Some("session_not_active") => ApiError {
            message: "Session not active (409): the session was archived or deleted.".into(),
            epoch_mismatch: true,
            session_not_active: true,
            ..base
        },
        409 => ApiError { message: format!("{label}: Epoch conflict (409){suffix}. Another runner has taken over this session."), epoch_mismatch: true, ..base },
        429 => ApiError { message: format!("{label}: Rate limited (429). Polling too frequently."), ..base },
        other => ApiError { message: format!("{label}: Failed with status {other}{suffix}"), ..base },
    })
}

pub(super) fn retryable(error: &ApiError) -> bool {
    if error.aborted || error.final_ {
        return false;
    }
    match error.status {
        None => true,
        Some(status) => status == 429 || status >= 500,
    }
}

pub(super) fn failure_class(error: &ApiError) -> &'static str {
    if error.timeout {
        return "timeout";
    }
    match error.status {
        None => "transport",
        Some(status) if status >= 500 => "5xx",
        Some(429) => "429",
        Some(_) => "4xx",
    }
}

pub(super) fn session_gone(error: &ApiError) -> bool {
    error.session_not_active || (error.not_found && error.error_type.as_deref() == Some("not_found_error") && error.resource_type.as_deref() == Some("session"))
}

pub(super) async fn with_retry<T, F, Fut>(
    initial_ms: f64,
    max_ms: f64,
    attempts: u32,
    stop: &CancellationToken,
    mut on_retry: impl FnMut(u32, &ApiError),
    mut call: F,
) -> Result<Option<T>, ApiError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ApiError>>,
{
    let mut delay = initial_ms;
    let mut tried = 0;
    loop {
        if stop.is_cancelled() {
            return Ok(None);
        }
        tried += 1;
        match call().await {
            Ok(value) => return Ok(Some(value)),
            Err(error) => {
                if !retryable(&error) || tried >= attempts {
                    return Err(error);
                }
                on_retry(tried, &error);
                let wait = Duration::from_millis((delay * (0.75 + super::start::rand_unit() * 0.5)) as u64);
                tokio::select! {
                    _ = tokio::time::sleep(wait.max(error.retry_after.unwrap_or_default())) => {}
                    _ = stop.cancelled() => return Ok(None),
                }
                delay = (delay * 2.0).min(max_ms);
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Poll {
    pub assignment_ids: Vec<String>,
    pub lease_expires_at: Option<String>,
    pub session_assignments: Vec<Value>,
    pub poll_wait_seconds: Option<u64>,
    pub work_queued: bool,
    pub server_date: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToolsHost {
    pub api_base_url: String,
    pub cwd: Option<String>,
    pub git_token: Option<String>,
}

impl ToolsHost {
    pub fn read(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        // `tool_server_hosting`: a whole number from 1, or its digits.
        let hosting = match object.get("tool_server_hosting")? {
            Value::Number(n) => n.as_f64(),
            Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => s.parse::<f64>().ok(),
            _ => None,
        }?;
        if hosting.fract() != 0.0 || hosting < 1.0 || hosting > 9_007_199_254_740_991.0 {
            return None;
        }
        let api_base_url = object.get("api_base_url")?.as_str().filter(|s| !s.is_empty())?.to_string();
        let text = |name: &str| -> Option<Option<String>> {
            match object.get(name) {
                None | Some(Value::Null) => Some(None),
                Some(Value::String(s)) => Some(Some(s.clone()).filter(|s| !s.is_empty())),
                Some(_) => None,
            }
        };
        Some(Self { api_base_url, cwd: text("cwd")?, git_token: text("git_token")? })
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct RemoteConfig {
    pub raw: Value,
    pub api_base_url: String,
    pub sources: Vec<Value>,
    pub push_targets: Vec<Value>,
    pub claude_code_args: Map<String, Value>,
    pub environment_variables: Map<String, Value>,
    pub cwd: Option<String>,
}

impl RemoteConfig {
    pub fn env(&self, name: &str) -> Option<&str> {
        self.environment_variables.get(name).and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct SpawnHints {
    pub hints: Vec<Value>,
    pub warm_hints: Vec<Value>,
    pub pending_count: i64,
    pub backing_off_count: i64,
    pub circuit_broken_count: i64,
    pub pool_pending_session_count: i64,
    pub pool_active_session_count: i64,
    pub given_up_count: i64,
    pub slots: Option<i64>,
    pub server_date: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct Nack {
    pub session_uuid: String,
    pub attempt: Value,
    pub error: String,
    pub retryable: bool,
    pub failure_kind: Option<&'static str>,
    pub user_message: Option<String>,
}

pub(super) const NACK_TIMEOUT_MS: u64 = 15_000;
const NACK_ERROR_MAX: usize = 512;

pub(super) struct Api {
    http: std::sync::Mutex<reqwest::Client>,
    base_url: String,
    capabilities: Vec<&'static str>,
    on_debug: Box<dyn Fn(&str) + Send + Sync>,
    empty_polls: std::sync::Mutex<u64>,
    host_reports: std::sync::Mutex<Vec<(&'static str, String)>>,
    auto_mode_server_off: bool,
}

const EMPTY_POLL_EVERY: u64 = 30;

fn fresh_client() -> reqwest::Client {
    crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder()).connect_timeout(Duration::from_secs(15)).build().unwrap_or_default()
}

fn closes_connection(status: u16) -> bool {
    status >= 500 && status != 501 && status != 529
}

impl Api {
    pub fn new(base_url: &str, capabilities: Vec<&'static str>, on_debug: Box<dyn Fn(&str) + Send + Sync>) -> Api {
        Api {
            http: std::sync::Mutex::new(fresh_client()),
            base_url: base_url.trim_end_matches('/').to_string(),
            capabilities,
            on_debug,
            empty_polls: std::sync::Mutex::new(0),
            host_reports: std::sync::Mutex::new(Vec::new()),
            auto_mode_server_off: crate::env_registry::env_str("CLAUDE_CODE_AUTO_MODE_SERVER").is_some_and(|value| !crate::env_registry::parse_bool(Some(&value))),
        }
    }

    fn debug(&self, line: &str) {
        (self.on_debug)(line);
    }

    fn http(&self) -> reqwest::Client {
        self.http.lock().unwrap().clone()
    }

    pub fn set_host_reports(&self, reports: Vec<(&'static str, String)>) {
        *self.host_reports.lock().unwrap() = reports;
    }

    async fn send(&self, request: reqwest::RequestBuilder, timeout_ms: u64, stop: Option<&CancellationToken>) -> Result<(u16, Value, Option<String>), ApiError> {
        let request = request.timeout(Duration::from_millis(timeout_ms));
        let run = async {
            match request.send().await {
                Err(error) => Err(transport_error(&error, timeout_ms)),
                Ok(response) => {
                    let status = response.status().as_u16();
                    let date = response.headers().get("date").and_then(|v| v.to_str().ok()).map(str::to_string);
                    let retry_after = response.headers().get("retry-after").and_then(|value| value.to_str().ok()).and_then(|value| {
                        value.parse::<u64>().ok().or_else(|| {
                            let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
                            Some((date.timestamp() - chrono::Utc::now().timestamp()).max(0) as u64)
                        })
                    }).map(|seconds| Duration::from_secs(seconds.min(60)));
                    let text = response.text().await.map_err(|error| transport_error(&error, timeout_ms))?;
                    if status == 429 && retry_after.is_some() {
                        return Err(ApiError { message: "Rate limited (429). Polling too frequently.".into(), status: Some(status), retry_after, ..Default::default() });
                    }
                    if status >= 500 {
                        if closes_connection(status) {
                            *self.http.lock().unwrap() = fresh_client();
                        }
                        return Err(ApiError { message: format!("Request failed with status code {status}"), status: Some(status), retry_after, ..Default::default() });
                    }
                    Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null), date))
                }
            }
        };
        let limit = async {
            tokio::time::sleep(Duration::from_millis(CALL_LIMIT_MS)).await;
        };
        let never = CancellationToken::new();
        let stop = stop.unwrap_or(&never);
        tokio::select! {
            outcome = run => outcome,
            _ = limit => Err(ApiError {
                message: format!("no whole answer within {} seconds; if this host goes out through a proxy, check that the proxy answers", CALL_LIMIT_MS / 1000),
                timeout: true,
                transport_code: Some("ETIMEDOUT"),
                ..Default::default()
            }),
            _ = stop.cancelled() => Err(ApiError::aborted()),
        }
    }

    fn runner_post(&self, path: &str, token: &str) -> reqwest::RequestBuilder {
        self.http().post(format!("{}{path}", self.base_url)).headers(headers(token))
    }

    pub async fn poll_work(&self, token: &str, runner_id: &str, capacity: i64, stop: &CancellationToken, wait_seconds: u64) -> Result<Poll, ApiError> {
        if !safe_id(runner_id) {
            return Err(ApiError { final_: true, ..ApiError::plain(format!("Invalid runnerId: contains unsafe characters or exceeds {ID_MAX} characters")) });
        }
        let mut body = json!({ "available_capacity": capacity });
        if wait_seconds > 0 {
            body["poll_wait_seconds"] = json!(wait_seconds);
        }
        let timeout = if wait_seconds > 0 { wait_seconds * 1000 + LONG_POLL_EXTRA_MS } else { POLL_TIMEOUT_MS };
        let (status, data, server_date) = self.send(self.runner_post(&format!("/v1/code/runners/self-hosted/runners/{runner_id}/poll"), token).json(&body), timeout, Some(stop)).await?;
        check(status, &data, "PollWork")?;
        let Some(object) = data.as_object() else {
            return Err(ApiError::plain("PollWork: response body is not a JSON object (an intercepting proxy may have answered) \u{2014} rejecting the malformed poll response"));
        };
        let ids = object.get("assignment_ids");
        if let Some(ids) = ids.filter(|v| !v.is_null()) {
            let Some(list) = ids.as_array() else {
                return Err(ApiError::plain("PollWork: response assignment_ids is not an array \u{2014} rejecting the malformed poll response"));
            };
            if !list.iter().all(|id| id.as_str().is_some_and(safe_id)) {
                return Err(ApiError::plain("PollWork: response assignment_ids contains a malformed session id \u{2014} rejecting the malformed poll response"));
            }
        }
        let lease = object.get("lease_expires_at").and_then(Value::as_str).map(str::to_string);
        let lease_valid = lease.as_deref().is_some_and(|text| chrono::DateTime::parse_from_rfc3339(text).is_ok());
        if !ids.is_some_and(Value::is_array) && !lease_valid {
            return Err(ApiError::plain("PollWork: response has no assignment_ids array and no lease_expires_at date, so it most likely did not come from the API (check any proxy or gateway between this host and the API) \u{2014} rejecting the malformed poll response"));
        }
        let assignment_ids: Vec<String> = ids.and_then(Value::as_array).map(|list| list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
        {
            let mut empty = self.empty_polls.lock().unwrap();
            if assignment_ids.is_empty() {
                *empty += 1;
                if *empty == 1 || *empty % EMPTY_POLL_EVERY == 0 {
                    self.debug(&format!("[runner:api] PollWork -> {status} (no work, {} consecutive empty polls)", *empty));
                }
            } else {
                *empty = 0;
                self.debug(&format!("[runner:api] PollWork -> {status} assignments={}", assignment_ids.len()));
            }
        }
        Ok(Poll {
            assignment_ids,
            lease_expires_at: lease,
            session_assignments: object.get("session_assignments").and_then(Value::as_array).cloned().unwrap_or_default(),
            poll_wait_seconds: object.get("poll_wait_seconds").and_then(Value::as_u64).filter(|n| *n >= 1),
            work_queued: object.get("work_queued") == Some(&Value::Bool(true)),
            server_date,
        })
    }

    pub async fn issue_session_token(&self, token: &str, session: &str, stop: &CancellationToken) -> Result<(String, Option<ToolsHost>), ApiError> {
        let path = format!("/v1/code/runners/self-hosted/sessions/{}/token", encode(session));
        self.debug(&format!("[runner:api] POST {path}"));
        let (status, data, _) = self.send(self.runner_post(&path, token).json(&json!({})), 15_000, Some(stop)).await?;
        check(status, &data, "IssueSessionToken call")?;
        let Some(session_token) = data.get("session_token").and_then(Value::as_str).filter(|t| !t.is_empty()) else {
            return Err(ApiError::plain("IssueSessionToken call: response missing session_token"));
        };
        let tools_host = match data.get("tools_host").filter(|v| !v.is_null()) {
            None => None,
            Some(value) => Some(ToolsHost::read(value).ok_or_else(|| ApiError { final_: true, ..ApiError::plain("IssueSessionToken call: response holds a tools_host that this runner cannot read") })?),
        };
        self.debug(&format!("[runner:api] IssueSessionToken -> {status}"));
        Ok((session_token.to_string(), tools_host))
    }

    pub async fn remote_config(&self, session: &str, session_token: &str, stop: &CancellationToken) -> Result<RemoteConfig, ApiError> {
        self.debug(&format!("[runner:api] GET /v1/code/sessions/{session}/remote"));
        let mut request = self
            .http()
            .get(format!("{}/v1/code/sessions/{session}/remote", self.base_url))
            .header("accept", "application/json, text/plain, */*")
            .header("authorization", format!("Bearer {session_token}"))
            .header("content-type", "application/json")
            .header("anthropic-version", "2023-06-01")
            .header("user-agent", crate::bridge::api::user_agent());
        if !self.capabilities.is_empty() {
            request = request.header("x-self-hosted-runner-capabilities", self.capabilities.join(","));
        }
        // `params`: the host reports, then the runner's own switches.
        let mut params = self.host_reports.lock().unwrap().clone();
        if self.auto_mode_server_off {
            params.push(("auto_mode_server_off", "true".to_string()));
        }
        if !params.is_empty() {
            request = request.query(&params);
        }
        let (status, data, _) = self.send(request, 15_000, Some(stop)).await?;
        check(status, &data, "GetSessionRemoteConfig")?;
        let list = |key: &str| data.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
        let object = |key: &str| data.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
        Ok(RemoteConfig {
            api_base_url: data.get("api_base_url").and_then(Value::as_str).unwrap_or_default().to_string(),
            sources: list("sources"),
            push_targets: list("push_targets"),
            claude_code_args: object("claude_code_args"),
            environment_variables: object("environment_variables"),
            cwd: data.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_string),
            raw: data,
        })
    }

    fn session_request(&self, method: reqwest::Method, url: String, token: &str) -> reqwest::RequestBuilder {
        self.http()
            .request(method, url)
            .header("accept", "application/json, text/plain, */*")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("anthropic-version", "2023-06-01")
    }

    pub async fn register_worker(&self, api_base: &str, session: &str, token: &str, stop: &CancellationToken) -> Result<i64, ApiError> {
        if !safe_id(session) {
            return Err(ApiError { final_: true, ..ApiError::plain(format!("Invalid sessionId: contains unsafe characters or exceeds {ID_MAX} characters")) });
        }
        self.debug(&format!("[runner:api] POST {api_base}/v1/code/sessions/{session}/worker/register"));
        let request = self.session_request(reqwest::Method::POST, format!("{api_base}/v1/code/sessions/{session}/worker/register"), token).json(&json!({"session_id": session}));
        let (status, data, _) = self.send(request, 30_000, Some(stop)).await?;
        check(status, &data, "RegisterWorker")?;
        let raw = match data.get("worker_epoch") {
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
            None => "undefined".into(),
        };
        let Some(epoch) = super::options::parse_int(&raw) else {
            return Err(ApiError::plain(format!("RegisterWorker: invalid worker_epoch in response: {raw}")));
        };
        self.debug(&format!("[runner:api] RegisterWorker -> {status} worker_epoch={epoch}"));
        Ok(epoch)
    }

    pub async fn update_worker_state(&self, api_base: &str, session: &str, token: &str, epoch: i64, state: Option<&str>, stop: &CancellationToken) -> Result<(), ApiError> {
        self.debug(&format!("[runner:api] PUT {api_base}/v1/code/sessions/{session}/worker"));
        let mut body = json!({"worker_epoch": epoch});
        if let Some(state) = state {
            body["worker_status"] = json!(state);
        }
        let request = self.session_request(reqwest::Method::PUT, format!("{api_base}/v1/code/sessions/{session}/worker"), token).json(&body);
        let (status, data, _) = self.send(request, 15_000, Some(stop)).await?;
        check(status, &data, "UpdateSessionWorkerState")?;
        self.debug(&format!("[runner:api] UpdateSessionWorkerState -> {status}"));
        Ok(())
    }

    pub async fn heartbeat(&self, api_base: &str, session: &str, token: &str, epoch: i64, stop: &CancellationToken) -> Result<(), ApiError> {
        let request = self.session_request(reqwest::Method::POST, format!("{api_base}/v1/code/sessions/{session}/worker/heartbeat"), token).json(&json!({"worker_epoch": epoch}));
        let (status, data, _) = self.send(request, 10_000, Some(stop)).await?;
        check(status, &data, "Heartbeat")
    }

    pub async fn post_worker_events(&self, api_base: &str, session: &str, token: &str, epoch: i64, events: &[Value], stop: &CancellationToken) -> Result<(), ApiError> {
        let path = format!("/v1/code/sessions/{session}/worker/events");
        let noun = if events.len() == 1 { "event" } else { "events" };
        self.debug(&format!("[runner:api] POST {api_base}{path} ({} {noun})", events.len()));
        let body = json!({"worker_epoch": epoch, "events": events.iter().map(|event| json!({"payload": event})).collect::<Vec<_>>()});
        let request = self.session_request(reqwest::Method::POST, format!("{api_base}{path}"), token).json(&body);
        let (status, data, _) = self.send(request, 15_000, Some(stop)).await?;
        check(status, &data, "PostWorkerEvents")?;
        self.debug(&format!("[runner:api] PostWorkerEvents -> {status}"));
        Ok(())
    }

    pub async fn release_session(&self, token: &str, session: &str) -> Result<bool, ApiError> {
        self.debug(&format!("[runner:api] POST /v1/code/runners/self-hosted/sessions/{session}/release"));
        let (status, data, _) = self.send(self.runner_post(&format!("/v1/code/runners/self-hosted/sessions/{session}/release"), token).json(&json!({})), 15_000, None).await?;
        check(status, &data, "ReleaseSession")?;
        let released = data.get("released").and_then(Value::as_bool).unwrap_or(true);
        self.debug(&format!("[runner:api] ReleaseSession -> {status} released={released}"));
        Ok(released)
    }

    pub async fn report_session_failure(&self, token: &str, session: &str, reason: &str, setup_kind: Option<&str>, failure_kind: Option<&str>) -> Result<Value, ApiError> {
        self.debug(&format!(
            "[runner:api] POST /v1/code/runners/self-hosted/sessions/{session}/report-failure reason={reason}{}{}",
            setup_kind.map(|k| format!(" kind={k}")).unwrap_or_default(),
            failure_kind.map(|k| format!(" cause={k}")).unwrap_or_default()
        ));
        let mut body = json!({"reason": reason});
        if let Some(kind) = setup_kind {
            body["setup_failure_kind"] = json!(kind);
        }
        if let Some(kind) = failure_kind {
            body["failure_kind"] = json!(kind);
        }
        let (status, data, _) = self.send(self.runner_post(&format!("/v1/code/runners/self-hosted/sessions/{session}/report-failure"), token).json(&body), 15_000, None).await?;
        check(status, &data, "ReportSessionFailure")?;
        let shown = |key: &str| data.get(key).map(js_text).unwrap_or_else(|| "undefined".into());
        self.debug(&format!("[runner:api] ReportSessionFailure -> {status} excluded_count={} stuck={}", shown("excluded_count"), shown("stuck")));
        Ok(data)
    }

    pub async fn deregister(&self, token: &str, reason: &str, drain_hold: Option<Value>) -> Result<(), ApiError> {
        let hold = drain_hold.as_ref().map(|hold| {
            format!(
                " drain_hold={} held_ms={} busy_at_release={}",
                hold["outcome"].as_str().unwrap_or_default(),
                hold["held_ms"],
                hold["busy_session_ids_at_release"].as_array().map_or(0, Vec::len)
            )
        });
        self.debug(&format!("[runner:api] POST /v1/code/runners/self-hosted/deregister reason={reason}{}", hold.unwrap_or_default()));
        let mut body = json!({});
        if !reason.is_empty() {
            body["reason"] = json!(reason);
        }
        if let Some(hold) = drain_hold {
            body["drain_hold"] = hold;
        }
        let (status, data, _) = self.send(self.runner_post("/v1/code/runners/self-hosted/deregister", token).json(&body), 10_000, None).await?;
        check(status, &data, "DeregisterRunner")?;
        self.debug(&format!("[runner:api] DeregisterRunner -> {status}"));
        Ok(())
    }

    pub async fn refresh_token(&self, token: &str) -> Result<String, ApiError> {
        self.debug("[runner:api] POST /v1/code/auth/refresh");
        let (status, data, _) = self.send(self.runner_post("/v1/code/auth/refresh", token).json(&json!({})), 15_000, None).await?;
        check(status, &data, "RefreshToken call")?;
        let Some(fresh) = data.get("token").and_then(Value::as_str).filter(|t| !t.is_empty()) else {
            return Err(ApiError::plain("RefreshToken call: response missing token"));
        };
        self.debug(&format!("[runner:api] RefreshToken -> {status}"));
        Ok(fresh.to_string())
    }

    pub async fn poll_spawn_hints(&self, secret: &str, body: &Value, stop: &CancellationToken) -> Result<SpawnHints, ApiError> {
        let (status, data, server_date) = self.send(self.runner_post("/v1/code/runners/self-hosted/spawn-hints/poll", secret).json(body), 30_000, Some(stop)).await?;
        check(status, &data, "PollSpawnHints")?;
        let hint = |value: &Value| {
            let mut hint = value.as_object().cloned().unwrap_or_default();
            for (key, default) in [("session_uuid", json!("")), ("attempt", json!(0)), ("work_order_jwt", json!("")), ("sources", json!([]))] {
                if hint.get(key).is_none_or(Value::is_null) {
                    hint.insert(key.into(), default);
                }
            }
            Value::Object(hint)
        };
        let list = |key: &str| data.get(key).and_then(Value::as_array).map(|items| items.iter().map(hint).collect()).unwrap_or_default();
        let count = |key: &str| data.get(key).and_then(Value::as_i64).unwrap_or(0);
        let given_up = data.get("given_up_count").and_then(Value::as_f64).filter(|n| n.fract() == 0.0 && *n >= 0.0).map_or(0, |n| n as i64);
        let slots = data.get("slots").and_then(Value::as_f64).filter(|n| n.fract() == 0.0 && *n >= 1.0).map(|n| n as i64);
        let answer = SpawnHints {
            hints: list("hints"),
            warm_hints: list("warm_hints"),
            pending_count: count("pending_count"),
            backing_off_count: count("backing_off_count"),
            circuit_broken_count: count("circuit_broken_count"),
            pool_pending_session_count: count("pool_pending_session_count"),
            pool_active_session_count: count("pool_active_session_count"),
            given_up_count: given_up,
            slots,
            server_date,
        };
        self.debug(&format!(
            "[runner:api] PollSpawnHints -> {status} hints={} warm={} pending={} backing_off={} circuit_broken={} slots={}",
            answer.hints.len(),
            answer.warm_hints.len(),
            answer.pending_count,
            answer.backing_off_count,
            answer.circuit_broken_count,
            answer.slots.map_or_else(|| "-".to_string(), |n| n.to_string())
        ));
        Ok(answer)
    }

    pub async fn nack_spawn_hint(&self, secret: &str, nack: &Nack, stop: &CancellationToken) -> Result<bool, ApiError> {
        self.debug(&format!(
            "[runner:api] POST /v1/code/runners/self-hosted/spawn-hints/nack session={} attempt={} retryable={}{}",
            nack.session_uuid,
            js_text(&nack.attempt),
            nack.retryable,
            nack.failure_kind.map(|kind| format!(" cause={kind}")).unwrap_or_default()
        ));
        let error: String = if nack.error.encode_utf16().count() > NACK_ERROR_MAX { String::from_utf16_lossy(&nack.error.encode_utf16().take(NACK_ERROR_MAX).collect::<Vec<u16>>()) } else { nack.error.clone() };
        let mut body = json!({"session_uuid": nack.session_uuid, "attempt": nack.attempt, "error": error, "retryable": nack.retryable});
        if let Some(kind) = nack.failure_kind {
            body["failure_kind"] = json!(kind);
        }
        if let Some(message) = &nack.user_message {
            body["user_message"] = json!(message);
        }
        let (status, data, _) = self.send(self.runner_post("/v1/code/runners/self-hosted/spawn-hints/nack", secret).json(&body), NACK_TIMEOUT_MS, Some(stop)).await?;
        check(status, &data, "NackSpawnHint")?;
        self.debug(&format!("[runner:api] NackSpawnHint -> {status}"));
        Ok(data.get("gave_up") == Some(&Value::Bool(true)))
    }
}

fn js_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

fn encode(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')') { c.to_string() } else { format!("%{:02X}", c as u32) }).collect()
}

fn transport_error(error: &reqwest::Error, timeout_ms: u64) -> ApiError {
    if error.is_timeout() {
        return ApiError { message: format!("timeout of {timeout_ms}ms exceeded"), timeout: true, transport_code: Some("ECONNABORTED"), ..Default::default() };
    }
    let (message, code) = transport_message(error);
    ApiError { message, transport_code: code, ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_become_the_reference_errors() {
        let body = json!({"error": {"type": "not_found_error", "message": "no such runner", "resource_type": "self_hosted_runner"}});
        let error = check(404, &body, "PollWork").unwrap_err();
        assert!(error.not_found);
        assert_eq!(error.message, "no such runner");
        let error = check(404, &Value::Null, "PollWork").unwrap_err();
        assert_eq!(error.message, "PollWork: Not found (404). The resource may not exist.");
        let error = check(409, &json!({"error": {"type": "session_not_active"}}), "PostWorkerEvents").unwrap_err();
        assert!(error.session_not_active && error.epoch_mismatch);
        assert_eq!(error.message, "Session not active (409): the session was archived or deleted.");
        let error = check(403, &json!({"error": {"message": "nope"}}), "PollWork").unwrap_err();
        assert!(error.auth);
        assert_eq!(error.message, "PollWork: Access denied (403): nope. Token may be revoked.");
        assert_eq!(check(429, &Value::Null, "PollWork").unwrap_err().message, "PollWork: Rate limited (429). Polling too frequently.");
        assert!(check(204, &Value::Null, "PollWork").is_ok());
    }

    #[test]
    fn only_silence_429_and_5xx_are_tried_again() {
        assert!(retryable(&ApiError { status: None, ..Default::default() }));
        assert!(retryable(&ApiError { status: Some(429), ..Default::default() }));
        assert!(retryable(&ApiError { status: Some(503), ..Default::default() }));
        assert!(!retryable(&ApiError { status: Some(404), ..Default::default() }));
        assert!(!retryable(&ApiError { aborted: true, ..Default::default() }));
        assert_eq!(failure_class(&ApiError { timeout: true, ..Default::default() }), "timeout");
        assert_eq!(failure_class(&ApiError { status: Some(502), ..Default::default() }), "5xx");
    }

    async fn keep_alive_server(first: u16) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let connections = std::sync::Arc::new(AtomicUsize::new(0));
        let served = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = connections.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                let served = served.clone();
                tokio::spawn(async move {
                    let mut pending = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") else {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => pending.extend_from_slice(&chunk[..n]),
                            }
                            continue;
                        };
                        let head = String::from_utf8_lossy(&pending[..end]).to_ascii_lowercase();
                        let length: usize = head.lines().find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0))).unwrap_or(0);
                        while pending.len() < end + 4 + length {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => pending.extend_from_slice(&chunk[..n]),
                            }
                        }
                        pending.drain(..end + 4 + length);
                        let status = if served.fetch_add(1, Ordering::SeqCst) == 0 { first } else { 200 };
                        let body = r#"{"assignment_ids":[],"lease_expires_at":"2100-01-01T00:00:00.000Z"}"#;
                        let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len());
                        if stream.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (base, connections)
    }

    #[tokio::test]
    async fn token_failures_identify_the_call_in_operator_logs() {
        let (base, _) = keep_alive_server(403).await;
        let api = Api::new(&base, Vec::new(), Box::new(|_| {}));
        let stop = CancellationToken::new();
        let error = api.issue_session_token("test", "cse_ok", &stop).await.unwrap_err();
        assert_eq!(error.message, "IssueSessionToken call: Access denied (403). Token may be revoked.");
        assert_eq!(api.refresh_token("test").await.unwrap_err().message, "RefreshToken call: response missing token");
    }

    #[tokio::test]
    async fn a_server_error_other_than_501_or_529_is_not_followed_on_the_same_connection() {
        for (first, connections_after) in [(503u16, 2usize), (500, 2), (529, 1), (501, 1)] {
            let (base, connections) = keep_alive_server(first).await;
            let api = Api::new(&base, Vec::new(), Box::new(|_| {}));
            let stop = CancellationToken::new();
            let error = api.poll_work("token", "runner_1", 1, &stop, 0).await.unwrap_err();
            assert_eq!(error.status, Some(first));
            assert_eq!(error.message, format!("Request failed with status code {first}"));
            api.poll_work("token", "runner_1", 1, &stop, 0).await.unwrap();
            assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), connections_after, "after {first}");
        }
    }

    #[tokio::test]
    async fn a_rate_limited_session_start_respects_retry_after_and_can_be_cancelled() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = Api::new(&format!("http://{}", listener.local_addr().unwrap()), Vec::new(), Box::new(|_| {}));
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut input = [0; 4096];
            let _request_len = stream.read(&mut input).await.unwrap();
            stream.write_all(b"HTTP/1.1 429 Busy\r\nRetry-After: 12\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });
        let stop = CancellationToken::new();
        let mut attempts = 0;
        let result = with_retry(0.0, 0.0, 2, &stop, |_, error| {
            attempts += 1;
            assert_eq!(error.retry_after, Some(Duration::from_secs(12)));
            stop.cancel();
        }, || api.issue_session_token("test", "cse_test", &stop)).await.unwrap();
        assert!(result.is_none());
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn a_remote_read_carries_the_host_reports() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (seen_tx, seen) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut chunk = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut chunk).await.unwrap();
                head.extend_from_slice(&chunk[..n]);
            }
            let _ = seen_tx.send(String::from_utf8_lossy(&head).lines().next().unwrap_or_default().to_string());
            let body = r#"{"api_base_url":"http://x"}"#;
            let reply = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            stream.write_all(reply.as_bytes()).await.unwrap();
        });
        let api = Api::new(&base, Vec::new(), Box::new(|_| {}));
        api.set_host_reports(vec![("third_party_provider", "true".into()), ("host_default_mode", "plan".into())]);
        api.remote_config("cse_1", "session-token", &CancellationToken::new()).await.unwrap();
        assert_eq!(seen.await.unwrap(), "GET /v1/code/sessions/cse_1/remote?third_party_provider=true&host_default_mode=plan HTTP/1.1");
    }
}
