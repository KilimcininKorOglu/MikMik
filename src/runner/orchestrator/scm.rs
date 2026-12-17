use super::health::Shared;
use crate::runner::start::Log;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const TUNNEL_PATH: &str = "/v1/code/scm-connectors/{provider}/{id}/tunnel";
const STANDBY_CLOSE: u16 = 4003;
const STANDBY_MS: u64 = 30_000;
const BACKOFF_MIN_MS: u64 = 1000;
const BACKOFF_MAX_MS: u64 = 30_000;
const OPEN_TIMEOUT_MS: u64 = 10_000;
const CHUNK: usize = 32_768;
const FORWARD_TIMEOUT_MS: u64 = 30_000;
const CA_READ_MS: u64 = 10_000;
const METHODS: [&str; 7] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];
const DROPPED_HEADERS: [&str; 4] = ["host", "connection", "content-length", "transfer-encoding"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Connector {
    pub host: String,
    pub port: u16,
    pub provider: String,
    pub id: i64,
    pub ca_file: Option<String>,
    pub rewrite: Option<(String, String, u16)>,
}

pub(super) fn parse_host(text: &str) -> Result<(String, u16), String> {
    if text.contains("://") || text.contains('/') || text.contains('@') {
        return Err("--scm-connector-host expects a bare hostname (e.g. ghe.example.com[:443]), not a URL".into());
    }
    let colon = text.rfind(':');
    let bracketed = text.starts_with('[');
    let (host, port) = match colon {
        Some(at) if at > 0 && (!bracketed || text.as_bytes()[at - 1] == b']') => {
            let digits = &text[at + 1..];
            let port = digits.parse::<u16>().ok().filter(|p| *p >= 1 && p.to_string() == digits);
            let Some(port) = port else { return Err("--scm-connector-host port must be an integer in [1, 65535]".into()) };
            (&text[..at], port)
        }
        _ => (text, 443),
    };
    if host.is_empty() {
        return Err("--scm-connector-host: hostname is empty".into());
    }
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        return Err("--scm-connector-host: hostname must be a bare hostname or [v6] literal".into());
    }
    Ok((host.to_string(), port))
}

pub(super) fn parse_rewrite(text: &str) -> Result<(String, String, u16), String> {
    let at = text.find('=').filter(|at| *at > 0 && *at < text.len() - 1).ok_or("--scm-connector-host-rewrite requires <from>=<to_host:to_port>")?;
    let from = text[..at].to_lowercase();
    let to = &text[at + 1..];
    if [from.as_str(), to].iter().any(|part| part.contains("://") || part.contains('/') || part.contains('@')) {
        return Err("--scm-connector-host-rewrite expects bare hostnames, not URLs".into());
    }
    let (host, port) = parse_host(to)?;
    Ok((from, host, port))
}

#[derive(Debug, Clone, Default)]
pub(super) struct Status {
    pub connected: bool,
    pub last_connected_at: f64,
    pub last_error: Option<String>,
    pub reconnects: u64,
    pub requests_forwarded: u64,
}

fn tunnel_url(api_url: &str, connector: &Connector) -> String {
    // `encodeURIComponent` leaves a provider (`^[a-z0-9-]{1,32}$`) as it is.
    let path = TUNNEL_PATH.replace("{provider}", &connector.provider).replace("{id}", &connector.id.to_string());
    let base = match api_url.strip_prefix("http") {
        Some(rest) => format!("ws{rest}"),
        None => api_url.to_string(),
    };
    format!("{}{path}", base.trim_end_matches('/'))
}

fn path_refusal(path: Option<&str>) -> Option<&'static str> {
    let Some(path) = path.filter(|p| !p.is_empty()) else { return Some("path must be a non-empty string") };
    if !path.starts_with('/') {
        return Some("path must start with /");
    }
    if path[1..].starts_with('/') {
        return Some("path must not start with // (scheme-relative)");
    }
    if path[1..].starts_with('@') {
        return Some("path must not start with /@");
    }
    path.contains('\\').then_some("path must not contain backslash")
}

fn target_url(host: &str, port: u16, path: &str) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(&format!("https://{host}:{port}/")).map_err(|_| "scm-connector dial host is not a valid URL host".to_string())?;
    let origin = url.origin();
    match path.split_once('?') {
        Some((path, query)) => {
            url.set_path(path);
            url.set_query(Some(query));
        }
        None => url.set_path(path),
    }
    if url.origin() != origin || !url.username().is_empty() || url.password().is_some() {
        return Err("path escaped the configured origin".into());
    }
    Ok(url)
}

type Writer = Arc<tokio::sync::Mutex<crate::ws::Writer>>;

struct Link {
    writer: Writer,
    connector: Arc<Connector>,
    client: reqwest::Client,
    state: Shared,
    log: Log,
    in_flight: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl Link {
    fn status(&self, line: &str) {
        self.log.line(&format!("[runner:scm-connector] {line}"));
    }

    fn error(&self, text: String) {
        if let Some(scm) = self.state.lock().unwrap().scm.as_mut() {
            scm.last_error = Some(text);
        }
    }

    async fn send(&self, message: Value) {
        if let Err(error) = self.writer.lock().await.text(&message.to_string()).await {
            self.error(error.to_string());
            self.status(&format!("send failed: {error}"));
        }
    }

    async fn refuse(&self, id: &str, message: &str) {
        self.send(json!({"httpError": {"requestId": id, "errorMessage": message}})).await;
    }

    async fn forward(&self, request: &Value) {
        let Some(id) = request.get("requestId").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string) else { return };
        let connector = &self.connector;
        if let Some(port) = request.get("port").and_then(Value::as_i64).filter(|p| *p != 0 && *p != i64::from(connector.port)) {
            return self.refuse(&id, &format!("port {port} does not match this connector's configured port {}", connector.port)).await;
        }
        let path = request.get("path").and_then(Value::as_str);
        if let Some(why) = path_refusal(path) {
            return self.refuse(&id, why).await;
        }
        let method = request.get("method").and_then(Value::as_str).unwrap_or("GET").to_uppercase();
        if !METHODS.contains(&method.as_str()) {
            return self.refuse(&id, "method not allowed").await;
        }
        // The address names the configured host; a rewrite changes only
        // where it is dialed, so TLS still checks the configured name.
        let url = match target_url(&connector.host, dial(connector).1, path.unwrap_or_default()) {
            Ok(url) => url,
            Err(error) => return self.refuse(&id, &error).await,
        };
        let cancel = CancellationToken::new();
        self.in_flight.lock().unwrap().insert(id.clone(), cancel.clone());
        let mut headers = reqwest::header::HeaderMap::new();
        for header in request.get("headers").and_then(Value::as_array).into_iter().flatten() {
            let Some(name) = header.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { continue };
            if DROPPED_HEADERS.contains(&name.to_lowercase().as_str()) {
                continue;
            }
            let value = header.get("value").and_then(Value::as_str).unwrap_or_default();
            if let (Ok(name), Ok(value)) = (reqwest::header::HeaderName::from_bytes(name.as_bytes()), reqwest::header::HeaderValue::from_str(value)) {
                headers.append(name, value);
            }
        }
        let host_header = if connector.port == 443 { connector.host.clone() } else { format!("{}:{}", connector.host, connector.port) };
        if let Ok(value) = reqwest::header::HeaderValue::from_str(&host_header) {
            headers.insert(reqwest::header::HOST, value);
        }
        let body = request.get("body").and_then(Value::as_str).filter(|b| !b.is_empty()).map(|b| base64::engine::general_purpose::STANDARD.decode(b).unwrap_or_default());
        let mut builder = self.client.request(reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET), url).headers(headers);
        if let Some(body) = body {
            builder = builder.body(body);
        }
        let answer = tokio::select! {
            answer = tokio::time::timeout(Duration::from_millis(FORWARD_TIMEOUT_MS), builder.send()) => match answer {
                Ok(answer) => answer.map_err(|e| e.to_string()),
                Err(_) => Err("The operation was aborted.".to_string()),
            },
            _ = cancel.cancelled() => Err("The operation was aborted.".to_string()),
        };
        let response = match answer {
            Ok(response) => response,
            Err(error) => {
                self.in_flight.lock().unwrap().remove(&id);
                self.error(format!("forward to {}: {error}", connector.host));
                return self.refuse(&id, &error).await;
            }
        };
        let status = response.status();
        let headers: Vec<Value> = response.headers().iter().map(|(name, value)| json!({"name": name.as_str(), "value": String::from_utf8_lossy(value.as_bytes())})).collect();
        let mut sequence = 0u64;
        self.send(json!({"httpHeaders": {"requestId": id, "statusCode": status.as_u16(), "statusText": status.canonical_reason().map_or_else(|| status.as_u16().to_string(), str::to_string), "headers": headers, "sequenceNumber": sequence}})).await;
        sequence += 1;
        let mut response = response;
        let read = async {
            loop {
                let piece = tokio::select! {
                    piece = response.chunk() => piece.map_err(|e| e.to_string())?,
                    _ = cancel.cancelled() => return Ok(false),
                };
                let Some(piece) = piece else { return Ok::<bool, String>(true) };
                for part in piece.chunks(CHUNK) {
                    self.send(json!({"httpChunk": {"requestId": id, "data": base64::engine::general_purpose::STANDARD.encode(part), "isFinal": false, "sequenceNumber": sequence}})).await;
                    sequence += 1;
                }
            }
        };
        let read: Result<bool, String> = read.await;
        match read {
            Ok(_) => {
                self.send(json!({"httpChunk": {"requestId": id, "data": "", "isFinal": true, "sequenceNumber": sequence}})).await;
                if let Some(scm) = self.state.lock().unwrap().scm.as_mut() {
                    scm.requests_forwarded += 1;
                }
            }
            Err(error) => self.refuse(&id, &format!("error reading GHES response body: {error}")).await,
        }
        self.in_flight.lock().unwrap().remove(&id);
    }

    async fn handle(self: &Arc<Self>, text: &str) {
        let message: Value = match serde_json::from_str(text) {
            Ok(message) => message,
            Err(error) => return self.status(&format!("failed to parse tunnel request: {error}")),
        };
        if let Some(request) = message.get("httpRequest").filter(|v| !v.is_null()).cloned() {
            let link = self.clone();
            tokio::spawn(async move { link.forward(&request).await });
        } else if let Some(cancel) = message.get("httpCancel").filter(|v| !v.is_null()) {
            if let Some(id) = cancel.get("requestId").and_then(Value::as_str).filter(|id| !id.is_empty()) {
                if let Some(token) = self.in_flight.lock().unwrap().remove(id) {
                    token.cancel();
                }
            }
        } else if let Some(open) = message.get("wsOpen").filter(|v| !v.is_null()) {
            let tunnel = open.get("tunnelId").and_then(Value::as_str).unwrap_or_default();
            self.send(json!({"wsError": {"tunnelId": tunnel, "errorMessage": "WebSocket tunnel is not supported by the SCM connector"}})).await;
        } else if let Some(open) = message.get("ptyOpen").filter(|v| !v.is_null()) {
            let tunnel = open.get("tunnelId").and_then(Value::as_str).unwrap_or_default();
            self.send(json!({"ptyError": {"tunnelId": tunnel, "errorMessage": "PTY tunnel is not supported by the SCM connector"}})).await;
        }
    }
}

fn dial(connector: &Connector) -> (String, u16) {
    match &connector.rewrite {
        Some((from, to_host, to_port)) if *from == connector.host.to_lowercase() => (to_host.clone(), *to_port),
        _ => (connector.host.clone(), connector.port),
    }
}

async fn client(connector: &Connector, ca: Option<&str>) -> reqwest::Client {
    let mut builder = crate::runtime_env::http_builder().redirect(reqwest::redirect::Policy::none());
    if let Some(pem) = ca {
        match reqwest::Certificate::from_pem_bundle(pem.as_bytes()) {
            Ok(certificates) => {
                builder = builder.tls_built_in_root_certs(false);
                for certificate in certificates {
                    builder = builder.add_root_certificate(certificate);
                }
            }
            Err(_) => {}
        }
    }
    let (host, port) = dial(connector);
    if host != connector.host {
        let bare = host.trim_start_matches('[').trim_end_matches(']').to_string();
        if let Ok(Some(address)) = tokio::net::lookup_host((bare.as_str(), port)).await.map(|mut found| found.next()) {
            builder = builder.resolve(&connector.host, address);
        }
    }
    builder.build().unwrap_or_default()
}

const PING_MS: u64 = 30_000;

pub(super) fn start(connector: Connector, api_url: &str, secret: String, state: Shared, log: Log, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
    start_pinging(connector, api_url, secret, state, log, stop, Duration::from_millis(PING_MS))
}

fn start_pinging(connector: Connector, api_url: &str, secret: String, state: Shared, log: Log, stop: CancellationToken, ping: Duration) -> tokio::task::JoinHandle<()> {
    let url = tunnel_url(api_url, &connector);
    state.lock().unwrap().scm = Some(Status::default());
    let connector = Arc::new(connector);
    tokio::spawn(async move {
        let status = |line: String| log.line(&format!("[runner:scm-connector] {line}"));
        let set_error = |text: String| {
            if let Some(scm) = state.lock().unwrap().scm.as_mut() {
                scm.last_error = Some(text);
            }
        };
        status(format!("starting provider={} connector_id={} url={url}", connector.provider, connector.id));
        let (dial_host, dial_port) = dial(&connector);
        let mut ca: Option<String> = None;
        let mut backoff = BACKOFF_MIN_MS;
        loop {
            if stop.is_cancelled() {
                break;
            }
            if let (Some(file), None) = (&connector.ca_file, &ca) {
                match tokio::time::timeout(Duration::from_millis(CA_READ_MS), tokio::fs::read_to_string(file)).await {
                    Ok(Ok(text)) => ca = Some(text),
                    Ok(Err(error)) => {
                        set_error(format!("reading --scm-connector-ca-file: {error}"));
                        status(format!("reading --scm-connector-ca-file: {error}"));
                    }
                    Err(_) => {
                        let error = format!("--scm-connector-ca-file read from {file} timed out");
                        set_error(format!("reading --scm-connector-ca-file: {error}"));
                        status(format!("reading --scm-connector-ca-file: {error}"));
                    }
                }
            }
            let headers = [("Authorization", format!("Bearer {secret}"))];
            let opened = tokio::select! {
                opened = tokio::time::timeout(Duration::from_millis(OPEN_TIMEOUT_MS), crate::ws::connect(&url, "", &headers)) => Some(opened),
                _ = stop.cancelled() => None,
            };
            let Some(opened) = opened else { break };
            let mut close_code: u16 = 1006;
            let mut connected_at: Option<Instant> = None;
            match opened {
                Err(_) => set_error("WebSocket open timeout".into()),
                Ok(Err(error)) => {
                    set_error(error.to_string());
                    status(format!("closed code={close_code} reason=(none)"));
                }
                Ok(Ok((mut reader, writer))) => {
                    {
                        let mut held = state.lock().unwrap();
                        if let Some(scm) = held.scm.as_mut() {
                            scm.connected = true;
                            scm.last_connected_at = super::health::now_ms();
                            scm.last_error = None;
                        }
                    }
                    connected_at = Some(Instant::now());
                    let shown_dial = if dial_host != connector.host { format!(" (dial={dial_host}:{dial_port})") } else { String::new() };
                    status(format!("connected provider={} connector_id={} forward={}:{}{shown_dial}", connector.provider, connector.id, connector.host, connector.port));
                    let link = Arc::new(Link {
                        writer: Arc::new(tokio::sync::Mutex::new(writer)),
                        connector: connector.clone(),
                        client: client(&connector, ca.as_deref()).await,
                        state: state.clone(),
                        log: log.clone(),
                        in_flight: Arc::new(Mutex::new(HashMap::new())),
                    });
                    let pinger = {
                        let writer = link.writer.clone();
                        tokio::spawn(async move {
                            let mut every = tokio::time::interval_at(tokio::time::Instant::now() + ping, ping);
                            loop {
                                every.tick().await;
                                if writer.lock().await.ping(&[]).await.is_err() {
                                    break;
                                }
                            }
                        })
                    };
                    let mut reason = String::new();
                    loop {
                        let next = tokio::select! {
                            next = reader.next() => next,
                            _ = stop.cancelled() => break,
                        };
                        match next {
                            Ok(crate::ws::Incoming::Text(text)) => link.handle(&text).await,
                            Ok(crate::ws::Incoming::Ping(payload)) => {
                                let _ = link.writer.lock().await.pong(&payload).await;
                            }
                            Ok(crate::ws::Incoming::Close(frame)) => {
                                if let Some((code, text)) = frame {
                                    close_code = code;
                                    reason = text;
                                }
                                break;
                            }
                            Err(error) => {
                                set_error(error.to_string());
                                break;
                            }
                        }
                    }
                    pinger.abort();
                    if let Some(scm) = state.lock().unwrap().scm.as_mut() {
                        scm.connected = false;
                    }
                    for (_, token) in link.in_flight.lock().unwrap().drain() {
                        token.cancel();
                    }
                    if stop.is_cancelled() {
                        let _ = link.writer.lock().await.close().await;
                        break;
                    }
                    if close_code != STANDBY_CLOSE {
                        status(format!("closed code={close_code} reason={}", if reason.is_empty() { "(none)" } else { reason.as_str() }));
                    }
                }
            }
            if let Some(scm) = state.lock().unwrap().scm.as_mut() {
                scm.reconnects += 1;
            }
            let wait = if close_code == STANDBY_CLOSE {
                status(format!("standby (close code {close_code}): another orchestrator holds connector {}; retrying in {}s", connector.id, STANDBY_MS / 1000));
                STANDBY_MS
            } else {
                if connected_at.is_some_and(|at| at.elapsed() > Duration::from_millis(BACKOFF_MAX_MS)) {
                    backoff = BACKOFF_MIN_MS;
                }
                let wait = backoff + (crate::runner::start::rand_unit() * (backoff / 2) as f64) as u64;
                backoff = (backoff * 2).min(BACKOFF_MAX_MS);
                log.debug(&format!("[runner:scm-connector] reconnecting in {wait}ms"));
                wait
            };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(wait)) => {}
                _ = stop.cancelled() => break,
            }
        }
        if let Some(scm) = state.lock().unwrap().scm.as_mut() {
            scm.connected = false;
        }
        status("stopped".into());
    })
}

#[cfg(test)]
mod tests;
