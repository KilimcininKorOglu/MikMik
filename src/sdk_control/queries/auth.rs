use crate::util::ValueExt;
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{json, Map, Value};
use tokio::sync::watch;

use crate::handler;
use crate::sdk_control::{ControlError, Ctx, HandlerResult, Mode, Registration, Reply, Request};

pub fn handlers() -> Vec<Registration> {
    vec![
        ("claude_authenticate", handler!(claude_authenticate), Mode::Ordered),
        ("claude_oauth_callback", handler!(claude_oauth_callback), Mode::Detached),
        ("claude_oauth_wait_for_completion", handler!(claude_oauth_callback), Mode::Detached),
        ("remote_control", handler!(remote_control), Mode::Detached),
        ("register_device_hooks", handler!(device_hooks), Mode::Ordered),
        ("upload_device_hook_template", handler!(device_hooks), Mode::Ordered),
        ("remote_tools_announce", handler!(remote_tools_announce), Mode::Ordered),
        ("turn_handoff", handler!(turn_handoff), Mode::Ordered),
    ]
}

struct Flow {
    state: String,
    verifier: String,
    endpoints: crate::oauth::Endpoints,
    redirect_manual: String,
    redirect_automatic: String,
    urls: Value,
    done: watch::Receiver<Option<Result<(), String>>>,
    finish: watch::Sender<Option<Result<(), String>>>,
}

static FLOW: LazyLock<Mutex<Option<Arc<Flow>>>> = LazyLock::new(Default::default);

async fn claude_authenticate(_ctx: Ctx, request: Request) -> HandlerResult {
    let login_with_claude_ai = request.bool_at("loginWithClaudeAi").unwrap_or(true);
    let console_profile = request.bool_at("consoleProfile") == Some(true);
    if let Some(message) = force_login_method_refusal(login_with_claude_ai) {
        crate::skills::debug_log_at("WARN", "sdk_claude_authenticate: force_login_method_refused");
        return Err(ControlError::new(message));
    }
    let mut endpoints = crate::oauth::endpoints().map_err(|error| ControlError::new(error.to_string()))?;
    if login_with_claude_ai && crate::agent::vscode_owned_session() {
        endpoints.also_request_settings_grant();
    }
    // A flow already waiting for the same login is joined, not restarted.
    if let Some(flow) = FLOW.lock().unwrap().clone() {
        if flow.done.borrow().is_none() {
            return Ok(Reply::body(with_profile(flow.urls.clone(), console_profile)));
        }
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.map_err(|error| ControlError::new(error.to_string()))?;
    let port = listener.local_addr().map_err(|error| ControlError::new(error.to_string()))?.port();
    let verifier = random_pkce();
    let state = random_pkce();
    let options = |manual: bool| crate::oauth::AuthOptions {
        manual,
        port,
        login_with_claude_ai,
        login_hint: None,
        login_method: None,
        org_uuid: None,
    };
    let manual = crate::oauth::build_auth_url_with(&endpoints, &options(true), verifier.clone(), state.clone());
    let automatic = crate::oauth::build_auth_url_with(&endpoints, &options(false), verifier.clone(), state.clone());
    let urls = json!({ "manualUrl": manual.url, "automaticUrl": automatic.url });
    let (finish, done) = watch::channel(None);
    let flow = Arc::new(Flow {
        state,
        verifier,
        redirect_manual: endpoints.manual_redirect_url.clone(),
        redirect_automatic: format!("http://localhost:{port}/callback"),
        endpoints,
        urls: urls.clone(),
        done,
        finish,
    });
    *FLOW.lock().unwrap() = Some(flow.clone());
    tokio::spawn(listen(listener, flow));
    Ok(Reply::body(with_profile(urls, console_profile)))
}

fn with_profile(mut urls: Value, console_profile: bool) -> Value {
    if console_profile {
        urls["consoleProfile"] = json!(true);
    }
    urls
}

pub(crate) fn force_login_method_refusal(login_with_claude_ai: bool) -> Option<String> {
    if crate::runtime_env::var_os("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST").is_some_and(|value| !value.is_empty()) {
        return None;
    }
    let method = if crate::managed_settings::gateway_login() {
        Some(("policySettings".to_string(), "gateway".to_string()))
    } else {
        crate::config::settings_sources()
            .into_iter()
            .rev()
            .find_map(|(source, value)| value.str_at("forceLoginMethod").map(|method| (source, method.to_string())))
            .filter(|(_, method)| method != "gateway")
    };
    let (source, method) = method?;
    if method == "gateway" {
        return Some("Managed settings on this machine configure a Cloud gateway sign-in; run /login from an interactive terminal to authenticate.".into());
    }
    if login_with_claude_ai == (method == "claudeai") {
        return None;
    }
    let place = if source == "policySettings" { "managed settings" } else { "settings" };
    Some(if method == "claudeai" {
        format!("forceLoginMethod is 'claudeai' in {place}; log in with a Claude.ai subscription account instead.")
    } else {
        format!("forceLoginMethod is 'console' in {place}; log in with an Anthropic Console account instead.")
    })
}

async fn listen(listener: tokio::net::TcpListener, flow: Arc<Flow>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Ok((mut stream, _)) = listener.accept().await else { return };
    let mut buffer = vec![0u8; 8192];
    let read = stream.read(&mut buffer).await.unwrap_or(0);
    let text = String::from_utf8_lossy(&buffer[..read]).to_string();
    let target = text.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or("/").to_string();
    let query = target.split_once('?').map(|(_, query)| query).unwrap_or_default();
    let param = |name: &str| query.split('&').find_map(|pair| pair.strip_prefix(&format!("{name}=")).map(str::to_string));
    let outcome = match (param("code"), param("state")) {
        (Some(code), Some(state)) => complete(&flow, &code, &state, &flow.redirect_automatic).await,
        _ => Err("The sign-in redirect carried no authorization code".to_string()),
    };
    let location = if outcome.is_ok() { flow.endpoints.claude_ai_success_url.clone() } else { flow.endpoints.manual_redirect_url.clone() };
    let _ = stream.write_all(format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
    let _ = flow.finish.send(Some(outcome));
}

async fn complete(flow: &Flow, code: &str, state: &str, redirect: &str) -> Result<(), String> {
    if state != flow.state {
        return Err("Invalid state parameter".into());
    }
    let tokens = crate::oauth::exchange_code(&flow.endpoints, code, &flow.verifier, state, redirect).await.map_err(|error| error.to_string())?;
    let profile = crate::oauth::fetch_profile(&flow.endpoints, &tokens.access_token).await;
    crate::oauth::store_tokens(&tokens, profile.as_ref()).map_err(|error| error.to_string())?;
    Ok(())
}

async fn claude_oauth_callback(ctx: Ctx, request: Request) -> HandlerResult {
    let Some(flow) = FLOW.lock().unwrap().clone() else {
        return Err(ControlError::new("No active claude_authenticate flow"));
    };
    if request.str_at("subtype") == Some("claude_oauth_callback") {
        let code = request.str_at("authorizationCode").unwrap_or_default().to_string();
        let state = request.str_at("state").unwrap_or_default().to_string();
        let outcome = complete(&flow, &code, &state, &flow.redirect_manual).await;
        let _ = flow.finish.send(Some(outcome));
    }
    let mut done = flow.done.clone();
    let outcome = loop {
        if let Some(outcome) = done.borrow().clone() {
            break outcome;
        }
        tokio::select! {
            changed = done.changed() => if changed.is_err() { return Err(ControlError::new("No active claude_authenticate flow")) },
            _ = ctx.cancel.cancelled() => return Err(ControlError::new("cancelled")),
        }
    };
    match outcome {
        // `state` mismatches reach the host with an empty message.
        Err(message) if message == "Invalid state parameter" => Err(ControlError::new("")),
        Err(message) => Err(ControlError::new(message)),
        Ok(()) => {
            let mut out = Map::new();
            out.insert("account".into(), super::super::initialize::account_snapshot(&ctx.rt.cwd()));
            Ok(Reply::body(Value::Object(out)))
        }
    }
}

fn random_pkce() -> String {
    use base64::Engine;
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

async fn remote_control(ctx: Ctx, request: Request) -> HandlerResult {
    crate::bridge::sdk_bridge::remote_control(ctx, request).await
}

const NOT_MANAGED: &str = "not_managed_cloud_worker";

async fn device_hooks(_ctx: Ctx, _request: Request) -> HandlerResult {
    Err(ControlError::new(format!("hook_forwarding_disabled: {NOT_MANAGED}")))
}

async fn remote_tools_announce(_ctx: Ctx, _request: Request) -> HandlerResult {
    Err(ControlError::new(format!("remote_tools_disabled: {NOT_MANAGED}")))
}

async fn turn_handoff(_ctx: Ctx, _request: Request) -> HandlerResult {
    Err(ControlError::new(format!("turn_handoff_disabled: {NOT_MANAGED}")))
}
