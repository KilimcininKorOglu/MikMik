use std::io::{IsTerminal, Write};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::console;

const DESIGN_CLIENT_ID: &str = "59637612-477b-4836-a601-b0589eda7704";
pub(crate) const DESIGN_SCOPES: [&str; 2] = ["user:design:read", "user:design:write"];
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
const BY_HAND: &str = "claude design-login --json is run by the VS Code extension, not by hand; use /design-login in a session";
const IN_SESSION: &str = "Claude Design cannot be signed in from inside a Claude Code session. Start the editor outside the session and try again.";
const UNCONFIGURED: &str = "The Claude Design sign-in is not configured in this build.";

pub fn stored_credential() -> Option<Value> {
    crate::oauth::read_credentials().get("designOauth").filter(|value| !value.is_null()).cloned()
}

pub(crate) fn client_id() -> String {
    crate::runtime_env::var("CLAUDE_CODE_DESIGN_OAUTH_CLIENT_ID").unwrap_or_else(|_| DESIGN_CLIENT_ID.to_string())
}

pub(crate) fn configured() -> bool {
    !client_id().starts_with("00000000-")
}

async fn available() -> bool {
    crate::policy_limits::await_cold_start().await;
    crate::policy_limits::allowed("allow_design_sync")
        && !crate::config::essential_traffic_only()
        && crate::mcp_login::first_party_provider()
}

pub(crate) fn manual_first() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"].iter().any(|name| crate::runtime_env::var_os(name).is_some_and(|value| !value.is_empty()))
        || crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
}

fn spawned_by_session() -> bool {
    ["CLAUDE_CODE_CHILD_SESSION", "CLAUDECODE"].iter().any(|name| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty()))
}

fn emit(value: &Value) {
    let mut stdout = std::io::stdout();
    let _ = writeln!(stdout, "{value}");
    let _ = stdout.flush();
}

fn parse(rest: &[String]) -> Result<bool, String> {
    let mut json = false;
    let mut status = false;
    let mut positionals = 0;
    let mut unknown = None;
    for arg in rest {
        match arg.as_str() {
            "--json" => json = true,
            "--status" => status = true,
            other if other.starts_with('-') && other.len() > 1 => {
                unknown.get_or_insert_with(|| other.to_string());
            }
            _ => positionals += 1,
        }
    }
    if !json {
        return Err("error: required option '--json' not specified".into());
    }
    if let Some(option) = unknown {
        return Err(format!("error: unknown option '{option}'"));
    }
    if positionals > 0 {
        return Err(format!("error: too many arguments for 'design-login'. Expected 0 arguments but got {positionals}."));
    }
    Ok(status)
}

pub async fn run(rest: &[String]) -> i32 {
    let status = match parse(rest) {
        Ok(status) => status,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    if std::io::stdin().is_terminal() {
        console::cli_error!("{BY_HAND}");
        return 1;
    }
    if spawned_by_session() {
        console::cli_error!("{IN_SESSION}");
        return 1;
    }
    if status {
        let mut answer = Map::new();
        answer.insert("available".into(), json!(available().await));
        answer.insert("signed_in".into(), json!(stored_credential().is_some()));
        answer.insert("can_sign_in_here".into(), json!(configured()));
        if !configured() {
            answer.insert("reason".into(), json!(UNCONFIGURED));
        }
        emit(&Value::Object(answer));
        return 0;
    }
    if !available().await {
        emit(&json!({"event": "done", "ok": false, "message": "Claude Design sync is not available in this session."}));
        return 1;
    }
    let outcome = sign_in().await;
    match outcome {
        Ok(()) => {
            emit(&json!({"event": "done", "ok": true}));
            0
        }
        Err(failure) => {
            emit(&json!({"event": "done", "ok": false, "message": failure.message()}));
            1
        }
    }
}

enum SignInFailure {
    Interrupted,
    Unconfigured,
    TimedOut,
    Failed(String),
    Invalid,
    SaveFailed,
}

impl SignInFailure {
    fn message(&self) -> String {
        match self {
            Self::Interrupted => "The sign-in was cancelled.".into(),
            Self::Unconfigured => UNCONFIGURED.into(),
            Self::TimedOut => "The browser sign-in timed out after five minutes. Try again.".into(),
            Self::Failed(cause) => format!("The browser sign-in failed ({cause}). Try again."),
            Self::Invalid => "The sign-in did not return a usable credential. Try again.".into(),
            Self::SaveFailed => "The credential could not be saved to secure storage. Try again.".into(),
        }
    }
}

fn form(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn random_b64() -> String {
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn authorize_url(base: &str, client: &str, redirect: &str, challenge: &str, state: &str) -> String {
    format!(
        "{base}?code=true&client_id={}&response_type=code&redirect_uri={}&scope={}&code_challenge={challenge}&code_challenge_method=S256&state={state}",
        form(client),
        form(redirect),
        form(&DESIGN_SCOPES.join(" "))
    )
}

enum Code {
    Browser(String),
    Pasted(String),
}

fn query_value(target: &str, key: &str) -> Option<String> {
    let url = reqwest::Url::parse(&format!("http://localhost{target}")).ok()?;
    url.query_pairs().find(|(name, _)| name == key).map(|(_, value)| value.into_owned())
}

async fn respond(socket: &mut tokio::net::TcpStream, status: &str, headers: &str, body: &str) {
    let response = format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

async fn serve_callback(
    listener: tokio::net::TcpListener,
    state: String,
    codes: tokio::sync::mpsc::UnboundedSender<(Code, Option<tokio::net::TcpStream>)>,
) {
    let mut received = false;
    loop {
        let Ok((mut socket, _)) = listener.accept().await else { return };
        let mut head = vec![0u8; 16 * 1024];
        let read = match tokio::time::timeout(Duration::from_secs(10), socket.read(&mut head)).await {
            Ok(Ok(read)) => read,
            _ => continue,
        };
        let text = String::from_utf8_lossy(&head[..read]).into_owned();
        let target = text.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or("/").to_string();
        if !target.split('?').next().is_some_and(|path| path == "/callback") {
            respond(&mut socket, "404 Not Found", "", "").await;
            continue;
        }
        let code = query_value(&target, "code").filter(|code| !code.is_empty());
        let given = query_value(&target, "state");
        if given.as_deref() == Some(state.as_str()) && received {
            respond(&mut socket, "200 OK", "Content-Type: text/plain; charset=utf-8\r\n", "Sign-in is already finishing. You can close this window.").await;
            continue;
        }
        let Some(code) = code else {
            respond(&mut socket, "400 Bad Request", "", "Authorization code not found").await;
            continue;
        };
        if given.as_deref() != Some(state.as_str()) {
            respond(&mut socket, "400 Bad Request", "", "Invalid state parameter").await;
            continue;
        }
        received = true;
        let _ = codes.send((Code::Browser(code), Some(socket)));
    }
}

fn read_pasted(codes: tokio::sync::mpsc::UnboundedSender<(Code, Option<tokio::net::TcpStream>)>, closed: tokio::sync::oneshot::Sender<()>) {
    std::thread::spawn(move || {
        use std::io::BufRead;
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let pasted = serde_json::from_str::<Value>(line).ok().and_then(|value| value.get("code").and_then(Value::as_str).map(|code| code.trim().to_string()));
            if let Some(pasted) = pasted.filter(|pasted| !pasted.is_empty()) {
                let code = pasted.split_once('#').map_or(pasted.as_str(), |(code, _)| code).to_string();
                let _ = codes.send((Code::Pasted(code), None));
            }
        }
        let _ = closed.send(());
    });
}

async fn sign_in() -> Result<(), SignInFailure> {
    if !configured() {
        return Err(SignInFailure::Unconfigured);
    }
    let mut endpoints = crate::oauth::endpoints().map_err(|error| SignInFailure::Failed(error.to_string()))?;
    let client = client_id();
    endpoints.client_id = client.clone();
    let verifier = random_b64();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_b64();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.ok();
    let port = listener.as_ref().and_then(|listener| listener.local_addr().ok()).map_or(0, |address| address.port());
    let manual = authorize_url(&endpoints.claude_ai_authorize_url, &client, &endpoints.manual_redirect_url, &challenge, &state);
    let automatic = listener.as_ref().map(|_| authorize_url(&endpoints.claude_ai_authorize_url, &client, &format!("http://localhost:{port}/callback"), &challenge, &state));
    let (codes_tx, mut codes) = tokio::sync::mpsc::unbounded_channel();
    let (closed_tx, mut closed) = tokio::sync::oneshot::channel();
    read_pasted(codes_tx.clone(), closed_tx);
    let serving = listener.map(|listener| tokio::spawn(serve_callback(listener, state.clone(), codes_tx)));
    emit(&json!({
        "event": "pages",
        "url": automatic.clone().unwrap_or_else(|| manual.clone()),
        "manual_url": manual,
        "manual_first": manual_first(),
    }));
    let received = tokio::select! {
        received = codes.recv() => received.ok_or(SignInFailure::Interrupted),
        _ = &mut closed => Err(SignInFailure::Interrupted),
        _ = tokio::signal::ctrl_c() => Err(SignInFailure::Interrupted),
        _ = tokio::time::sleep(SIGN_IN_TIMEOUT) => Err(SignInFailure::TimedOut),
    };
    let (code, mut pending) = match received {
        Ok(received) => received,
        Err(failure) => {
            if let Some(serving) = &serving {
                serving.abort();
            }
            return Err(failure);
        }
    };
    let (code, redirect, pasted) = match code {
        Code::Browser(code) => (code, format!("http://localhost:{port}/callback"), false),
        Code::Pasted(code) => (code, endpoints.manual_redirect_url.clone(), true),
    };
    let exchanged = exchange_code(&endpoints, &code, &verifier, &state, &redirect, None, pasted).await;
    if let Some(mut socket) = pending.take() {
        let location = format!("Location: {}\r\n", endpoints.claude_ai_success_url);
        respond(&mut socket, "302 Found", &location, "").await;
    }
    if let Some(serving) = serving {
        serving.abort();
    }
    let tokens = exchanged.map_err(|error| SignInFailure::Failed(error.to_string()))?;
    let slot = checked_slot(&endpoints, &tokens, &client).await.map_err(|_| SignInFailure::Invalid)?;
    match save_slot(slot) {
        Ok(true) => Ok(()),
        _ => Err(SignInFailure::SaveFailed),
    }
}

async fn checked_slot(endpoints: &crate::oauth::Endpoints, tokens: &Value, client: &str) -> Result<Value, String> {
    let text = |key: &str| tokens.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let granted: Vec<String> = text("scope").split(' ').filter(|scope| !scope.is_empty()).map(str::to_string).collect();
    let refresh = text("refresh_token");
    let expires_in = tokens.get("expires_in").and_then(Value::as_f64);
    let missing: Vec<&str> = DESIGN_SCOPES.iter().copied().filter(|scope| !granted.iter().any(|have| have == scope)).collect();
    if !missing.is_empty() {
        crate::oauth::revoke(endpoints, &refresh, Some(client)).await;
        return Err(format!(
            "The authorization server did not grant the design scopes (missing: {}) \u{2014} the Claude Design app registration may be incomplete or out of date.",
            missing.join(", ")
        ));
    }
    let Some(expires_in) = expires_in.filter(|_| !refresh.is_empty()) else {
        crate::oauth::revoke(endpoints, &refresh, Some(client)).await;
        return Err("The token response was missing a refresh token or expiry \u{2014} cannot store a usable design credential.".into());
    };
    let expires_at = chrono::Utc::now().timestamp_millis() + (expires_in * 1000.0) as i64;
    let scopes: Vec<&String> = granted.iter().filter(|scope| DESIGN_SCOPES.contains(&scope.as_str())).collect();
    Ok(json!({
        "accessToken": text("access_token"),
        "refreshToken": refresh,
        "expiresAt": expires_at,
        "scopes": scopes,
        "clientId": client,
    }))
}

fn save_slot(slot: Value) -> anyhow::Result<bool> {
    crate::oauth::mutate_credentials(|root| {
        let Some(object) = root.as_object_mut() else { return false };
        object.insert("designOauth".into(), slot);
        true
    })
}

pub(crate) async fn sign_in_for_tool(abort: &std::sync::atomic::AtomicBool) -> Result<String, String> {
    use std::sync::atomic::Ordering;
    const INTERRUPTED: &str = "Design login was interrupted.";
    let failed = |cause: &str| format!("The browser authorization failed ({cause}). Run /design-login to retry with the manual flow.");
    if abort.load(Ordering::SeqCst) {
        return Err(INTERRUPTED.into());
    }
    if !configured() {
        return Err("The Claude Design OAuth client is not configured in this build. Set CLAUDE_CODE_DESIGN_OAUTH_CLIENT_ID to the registered client id, or update to a build with the registered client.".into());
    }
    if manual_first() {
        return Err("This session is remote, so the browser can't reach the local sign-in listener. Run /design-login instead \u{2014} it supports pasting the authorization code manually.".into());
    }
    let mut endpoints = crate::oauth::endpoints().map_err(|error| failed(&error.to_string()))?;
    let client = client_id();
    endpoints.client_id = client.clone();
    let verifier = random_b64();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_b64();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.map_err(|error| failed(&error.to_string()))?;
    let port = listener.local_addr().map_err(|error| failed(&error.to_string()))?.port();
    let redirect = format!("http://localhost:{port}/callback");
    let url = authorize_url(&endpoints.claude_ai_authorize_url, &client, &redirect, &challenge, &state);
    let (codes_tx, mut codes) = tokio::sync::mpsc::unbounded_channel();
    let serving = tokio::spawn(serve_callback(listener, state.clone(), codes_tx));
    crate::setup_token::open_browser(&url);
    let deadline = tokio::time::sleep(SIGN_IN_TIMEOUT);
    tokio::pin!(deadline);
    let received = loop {
        tokio::select! {
            received = codes.recv() => break received.ok_or_else(|| failed("the sign-in listener stopped")),
            _ = &mut deadline => break Err("The browser authorization timed out after 5 minutes. Retry, or run /design-login for the manual flow.".to_string()),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                if abort.load(Ordering::SeqCst) {
                    break Err(INTERRUPTED.to_string());
                }
            }
        }
    };
    let (code, mut pending, pasted) = match received {
        Ok((Code::Browser(code), pending)) => (code, pending, false),
        Ok((Code::Pasted(code), pending)) => (code, pending, true),
        Err(message) => {
            serving.abort();
            return Err(message);
        }
    };
    let exchanged = exchange_code(&endpoints, &code, &verifier, &state, &redirect, None, pasted).await;
    if let Some(mut socket) = pending.take() {
        let location = format!("Location: {}\r\n", endpoints.claude_ai_success_url);
        respond(&mut socket, "302 Found", &location, "").await;
    }
    serving.abort();
    let tokens = exchanged.map_err(|cause| failed(&cause.to_string()))?;
    let slot = checked_slot(&endpoints, &tokens, &client).await?;
    let refresh = slot["refreshToken"].as_str().unwrap_or("").to_string();
    if abort.load(Ordering::SeqCst) {
        crate::oauth::revoke(&endpoints, &refresh, Some(&client)).await;
        return Err(INTERRUPTED.into());
    }
    let access = slot["accessToken"].as_str().unwrap_or("").to_string();
    if !matches!(save_slot(slot), Ok(true)) {
        crate::oauth::revoke(&endpoints, &refresh, Some(&client)).await;
        return Err("Could not save the design credential to secure storage. Retry, or run /design-login.".into());
    }
    Ok(access)
}

pub(crate) async fn exchange_code(
    endpoints: &crate::oauth::Endpoints,
    code: &str,
    verifier: &str,
    state: &str,
    redirect: &str,
    expires_in: Option<i64>,
    pasted: bool,
) -> anyhow::Result<Value> {
    const TIMEOUT: Duration = Duration::from_secs(30);
    let mut body = json!({
        "grant_type": "authorization_code",
        "code": code,
        "redirect_uri": redirect,
        "client_id": endpoints.client_id,
        "code_verifier": verifier,
        "state": state,
    });
    if let Some(expires_in) = expires_in {
        body["expires_in"] = json!(expires_in);
    }
    let client = crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder()).build()?;
    let response = client
        .post(&endpoints.token_url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/plain, */*")
        .header("user-agent", "axios/1.15.2")
        .header("connection", "close")
        .timeout(TIMEOUT)
        .json(&body)
        .send()
        .await
        .map_err(|error| anyhow::Error::new(crate::oauth::UnansweredRequest::new(&error, &endpoints.token_url, TIMEOUT)))?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let text = response.text().await.unwrap_or_default();
        let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        let refusal = crate::oauth::RefreshRefusal { status, body };
        if pasted && refusal.invalid_grant() {
            return Err(anyhow::anyhow!(crate::oauth::PASTED_CODE_REFUSED));
        }
        return Err(anyhow::Error::new(refusal));
    }
    Ok(response.json::<Value>().await?)
}

pub(crate) fn request_error(error: &reqwest::Error, url: &str) -> String {
    use std::net::ToSocketAddrs;
    if let Some(reason) = crate::bridge::proxy::refusal(error) {
        return reason.to_string();
    }
    if crate::api::connection_code(error) != Some("ECONNREFUSED") {
        return error.to_string();
    }
    let target = reqwest::Url::parse(url).ok().and_then(|url| {
        let host = url.host_str()?.to_string();
        let bypassed = crate::runtime_env::var("NO_PROXY")
            .or_else(|_| crate::runtime_env::var("no_proxy"))
            .is_ok_and(|list| list.split(',').map(str::trim).any(|entry| !entry.is_empty() && (entry == "*" || host == entry.trim_start_matches('.') || host.ends_with(&format!(".{}", entry.trim_start_matches('.'))))));
        let proxy = ["HTTPS_PROXY", "https_proxy"]
            .iter()
            .find_map(|name| crate::runtime_env::var(name).ok().filter(|value| !value.is_empty()))
            .filter(|_| url.scheme() == "https" && !bypassed)
            .and_then(|proxy| reqwest::Url::parse(&proxy).ok());
        match proxy {
            Some(proxy) => Some(format!("{}:{}", proxy.host_str()?, proxy.port_or_known_default()?)),
            None => Some(format!("{host}:{}", url.port_or_known_default()?)),
        }
    });
    if let Some(address) = target.and_then(|target| target.to_socket_addrs().ok()?.next()) {
        return format!("connect ECONNREFUSED {address}");
    }
    error.to_string()
}

#[derive(Debug)]
pub(crate) enum ScreenReport {
    Waiting(String),
    CodeReceived,
    Processing,
    Saved,
    Failed { message: String, retry: bool },
}

pub(crate) struct ScreenFlow {
    pub(crate) reports: tokio::sync::mpsc::UnboundedReceiver<ScreenReport>,
    pasted: tokio::sync::mpsc::UnboundedSender<String>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ScreenFlow {
    pub(crate) fn paste_code(&self, code: String) {
        let _ = self.pasted.send(code);
    }
}

impl Drop for ScreenFlow {
    fn drop(&mut self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) fn start_screen_flow() -> ScreenFlow {
    use crate::setup_token::Incoming;
    use std::sync::atomic::Ordering;
    let (report, reports) = tokio::sync::mpsc::unbounded_channel();
    let (pasted, mut codes) = tokio::sync::mpsc::unbounded_channel::<String>();
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = cancelled.clone();
    tokio::spawn(async move {
        let fail = |message: String, retry: bool| ScreenReport::Failed { message, retry };
        if !configured() {
            let _ = report.send(fail("The Claude Design OAuth client is not configured in this build. Set CLAUDE_CODE_DESIGN_OAUTH_CLIENT_ID to the registered client id, or update to a build with the registered client.".into(), false));
            return;
        }
        let mut endpoints = match crate::oauth::endpoints() {
            Ok(endpoints) => endpoints,
            Err(error) => {
                let _ = report.send(fail(error.to_string(), true));
                return;
            }
        };
        let client = client_id();
        endpoints.client_id = client.clone();
        let verifier = random_b64();
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = random_b64();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.ok();
        let port = listener.as_ref().and_then(|listener| listener.local_addr().ok()).map_or(0, |address| address.port());
        let manual = authorize_url(&endpoints.claude_ai_authorize_url, &client, &endpoints.manual_redirect_url, &challenge, &state);
        let (deliver, mut incoming) = tokio::sync::mpsc::unbounded_channel();
        let serving = listener.map(|listener| tokio::spawn(crate::setup_token::serve_callback(listener, state.clone(), deliver.clone())));
        let _held = deliver;
        let _ = report.send(ScreenReport::Waiting(manual));
        if serving.is_some() {
            crate::setup_token::open_browser(&authorize_url(&endpoints.claude_ai_authorize_url, &client, &format!("http://localhost:{port}/callback"), &challenge, &state));
        }
        let stop = |serving: &Option<tokio::task::JoinHandle<()>>| {
            if let Some(serving) = serving {
                serving.abort();
            }
        };
        let (code, socket) = loop {
            tokio::select! {
                arrived = incoming.recv() => match arrived {
                    Some(Incoming::Code(code, socket)) => break (code, socket),
                    Some(Incoming::Failed(message)) => {
                        stop(&serving);
                        let _ = report.send(fail(message, true));
                        return;
                    }
                    Some(Incoming::Denied { error, description, uri }) => {
                        stop(&serving);
                        let failure = if description.as_deref() == Some(crate::setup_token::ACCOUNT_ON_HOLD) {
                            let url = crate::oauth::on_hold_url(uri.as_deref());
                            fail(format!("This Claude Design account is on hold and can't sign in. View details or appeal: {url}"), false)
                        } else {
                            fail(crate::setup_token::denial_message(&error, description.as_deref()), true)
                        };
                        let _ = report.send(failure);
                        return;
                    }
                    None => {}
                },
                code = codes.recv() => match code {
                    Some(code) => break (code, None),
                    None => {
                        stop(&serving);
                        return;
                    }
                },
            }
        };
        let _ = report.send(ScreenReport::CodeReceived);
        let pasted = socket.is_none();
        let redirect = if pasted { endpoints.manual_redirect_url.clone() } else { format!("http://localhost:{port}/callback") };
        let exchanged = exchange_code(&endpoints, &code, &verifier, &state, &redirect, None, pasted).await;
        if let Some(mut socket) = socket {
            let location = format!("Location: {}\r\n", endpoints.claude_ai_success_url);
            respond(&mut socket, "302 Found", &location, "").await;
        }
        stop(&serving);
        let tokens = match exchanged {
            Ok(tokens) => tokens,
            Err(error) => {
                let message = error.to_string();
                crate::skills::debug_log_at("ERROR", &format!("Design login failed: {message}"));
                let _ = report.send(fail(message, true));
                return;
            }
        };
        let refresh = tokens.get("refresh_token").and_then(Value::as_str).unwrap_or("").to_string();
        if flag.load(Ordering::SeqCst) {
            if !refresh.is_empty() {
                crate::oauth::revoke(&endpoints, &refresh, Some(&client)).await;
            }
            return;
        }
        let _ = report.send(ScreenReport::Processing);
        let slot = match checked_slot(&endpoints, &tokens, &client).await {
            Ok(slot) => slot,
            Err(message) => {
                let _ = report.send(fail(message, true));
                return;
            }
        };
        if flag.load(Ordering::SeqCst) {
            crate::oauth::revoke(&endpoints, &refresh, Some(&client)).await;
            return;
        }
        let failure = match save_slot(slot) {
            Ok(true) => None,
            Ok(false) => Some("Couldn't save the design credential to secure storage."),
            Err(error) => {
                crate::skills::debug_log_at("ERROR", &format!("Failed to save design OAuth tokens: {error}"));
                Some("Failed to save design OAuth tokens")
            }
        };
        if let Some(message) = failure {
            crate::oauth::revoke(&endpoints, &refresh, Some(&client)).await;
            let _ = report.send(fail(message.into(), true));
            return;
        }
        let _ = report.send(ScreenReport::Saved);
    });
    ScreenFlow { reports, pasted, cancelled }
}
