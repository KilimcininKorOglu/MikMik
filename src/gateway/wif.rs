use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};

use super::check::log;
use super::js::Js;

const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const TOKEN_PATH: &str = "/v1/oauth/token";
const EXCHANGE_BETAS: &str = "oauth-2025-04-20,oidc-federation-2026-04-01";
const SDK_VERSION: &str = "0.128.0";
const REFRESH_AHEAD: f64 = 120.0;
const EXPIRY_SKEW: f64 = 30.0;
const ADVISORY_BACKOFF: f64 = 5.0;
const ASSERTION_LIMIT: usize = 16_384;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);

fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

fn sanitize(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(sanitize_text(text)),
        Value::Object(map) => Value::Object(map.iter().filter(|(key, _)| matches!(key.as_str(), "error" | "error_description" | "error_uri")).map(|(key, value)| (key.clone(), value.clone())).collect()),
        _ => Value::Null,
    }
}

fn sanitize_text(text: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<Value>(text) {
        return sanitize(&parsed).to_string();
    }
    let length = text.encode_utf16().count();
    if length <= 2000 {
        return text.to_string();
    }
    format!("{}... <{} more chars>", String::from_utf16_lossy(&text.encode_utf16().take(2000).collect::<Vec<_>>()), length - 2000)
}

#[derive(Clone)]
struct Token {
    value: String,
    expires_at: Option<f64>,
}

#[derive(Default)]
struct State {
    cached: Option<Token>,
    next_force: bool,
    last_advisory_error: f64,
}

pub struct Federation {
    upstream: String,
    base_url: String,
    identity_file: String,
    federation_rule_id: String,
    organization_id: String,
    service_account_id: Option<String>,
    workspace_id: Option<String>,
    client: reqwest::Client,
    allow_loopback: bool,
    state: Mutex<State>,
    refreshing: tokio::sync::Mutex<()>,
}

impl Federation {
    pub fn new(upstream: &str, base_url: &str, auth: &Js, allow_loopback: bool) -> Federation {
        let text = |key: &str| auth.get(key).as_str().filter(|value| !value.is_empty()).map(str::to_string);
        Federation {
            upstream: upstream.to_string(),
            base_url: base_url.trim_end_matches('/').to_string(),
            identity_file: text("identity_token_file").unwrap_or_default(),
            federation_rule_id: text("federation_rule_id").unwrap_or_default(),
            organization_id: text("organization_id").unwrap_or_default(),
            service_account_id: text("service_account_id"),
            workspace_id: text("workspace_id"),
            client: crate::runtime_env::http_builder().redirect(reqwest::redirect::Policy::none()).build().unwrap_or_default(),
            allow_loopback,
            state: Mutex::new(State::default()),
            refreshing: tokio::sync::Mutex::new(()),
        }
    }

    pub fn invalidate(&self) {
        let mut state = self.state.lock().unwrap();
        state.cached = None;
        state.next_force = true;
    }

    pub async fn token(self: &Arc<Self>) -> Result<String, String> {
        let (force, cached) = {
            let mut state = self.state.lock().unwrap();
            (std::mem::take(&mut state.next_force), state.cached.clone())
        };
        let Some(cached) = cached.filter(|_| !force) else { return self.refresh().await.map(|token| token.value) };
        let Some(expires_at) = cached.expires_at else { return Ok(cached.value) };
        let left = expires_at - now();
        if left > REFRESH_AHEAD {
            return Ok(cached.value);
        }
        if left > EXPIRY_SKEW {
            self.background_refresh();
            return Ok(cached.value);
        }
        self.refresh().await.map(|token| token.value)
    }

    fn background_refresh(self: &Arc<Self>) {
        if now() - self.state.lock().unwrap().last_advisory_error < ADVISORY_BACKOFF {
            return;
        }
        let federation = self.clone();
        tokio::spawn(async move {
            if let Err(message) = federation.refresh().await {
                federation.state.lock().unwrap().last_advisory_error = now();
                log("warn", &format!("WIF advisory refresh ({}): {message}", federation.upstream));
            }
        });
    }

    async fn refresh(&self) -> Result<Token, String> {
        let _flight = self.refreshing.lock().await;
        let token = self.exchange().await?;
        self.state.lock().unwrap().cached = Some(token.clone());
        Ok(token)
    }

    async fn exchange(&self) -> Result<Token, String> {
        let text = std::fs::read(&self.identity_file).map_err(|error| format!("Failed to read identity token file at {}: Error: {}", self.identity_file, super::node_error(&error, "open", &self.identity_file)))?;
        let assertion = String::from_utf8_lossy(&text).trim().to_string();
        if assertion.is_empty() {
            return Err(format!("Identity token file at {} is empty", self.identity_file));
        }
        let length = assertion.encode_utf16().count();
        if length > ASSERTION_LIMIT {
            return Err(format!("Identity token is {} KiB, exceeds the 16 KiB assertion limit", length.div_ceil(1024)));
        }
        let mut body = Map::new();
        body.insert("grant_type".into(), GRANT_TYPE.into());
        body.insert("assertion".into(), assertion.into());
        body.insert("federation_rule_id".into(), self.federation_rule_id.clone().into());
        body.insert("organization_id".into(), self.organization_id.clone().into());
        if let Some(account) = &self.service_account_id {
            body.insert("service_account_id".into(), account.clone().into());
        }
        if let Some(workspace) = &self.workspace_id {
            body.insert("workspace_id".into(), workspace.clone().into());
        }
        let url = format!("{}{TOKEN_PATH}", self.base_url);
        let request = self
            .client
            .post(&url)
            .timeout(EXCHANGE_TIMEOUT)
            .header("content-type", "application/json")
            .header("anthropic-beta", EXCHANGE_BETAS)
            .header("user-agent", format!("anthropic-sdk-typescript/{SDK_VERSION} oidcFederationProvider"))
            .body(Value::Object(body).to_string());
        let response = super::upstream::checked(&self.client, request, &url, self.allow_loopback).await.map_err(|message| format!("Failed to reach token endpoint {url}: TypeError: {message}"))?;
        let status = response.status().as_u16();
        let request_id = response.headers().get("request-id").and_then(|value| value.to_str().ok()).map(|id| format!(" (request-id {id})")).unwrap_or_default();
        let text = response.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            let hint = if status == 401 {
                format!(
                    " Ensure your federation rule matches your identity token. {}View your authentication events in the Workload identity page of Claude Console for more details.",
                    if self.workspace_id.is_some() { "" } else { "If your federation rule is scoped to multiple workspaces, set the ANTHROPIC_WORKSPACE_ID environment variable, the 'workspace_id' config key, or the `workspaceId` option. " }
                )
            } else {
                String::new()
            };
            return Err(format!("Token exchange failed with status {status}{request_id}: {}{hint}", sanitize_text(&text)));
        }
        let parsed: Value = serde_json::from_str(&text).map_err(|_| format!("Token endpoint returned non-JSON response (status {status})"))?;
        let Some(access) = parsed.get("access_token").and_then(Value::as_str).filter(|token| !token.is_empty()) else {
            return Err(format!("Token endpoint response missing access_token: {}", sanitize(&parsed)));
        };
        if let Some(kind) = parsed.get("token_type").and_then(Value::as_str).filter(|kind| !kind.is_empty()) {
            if kind.to_lowercase() != "bearer" {
                return Err(format!("Token endpoint response: unsupported token_type \"{kind}\" (want Bearer)"));
            }
        }
        let lifetime = match parsed.get("expires_in") {
            Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
            Some(Value::String(text)) => text.trim().parse().unwrap_or(f64::NAN),
            _ => f64::NAN,
        };
        if !lifetime.is_finite() {
            return Err(format!("Token endpoint response missing required fields: {}", sanitize(&parsed)));
        }
        Ok(Token { value: access.to_string(), expires_at: Some(now() + lifetime) })
    }
}
