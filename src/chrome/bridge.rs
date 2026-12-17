use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, Notify};

const SERVER: &str = "Claude in Chrome";
const HANDSHAKE_MS: u64 = 30_000;
const KEEPALIVE_MS: u64 = 30_000;
const DEAD_MS: u64 = 90_000;
const LIST_MS: u64 = 5_000;
const PEER_WAIT_MS: u64 = 10_000;
const RETURN_WAIT_MS: u64 = 6_000;
fn device_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn log(level: &str, message: &str) {
    crate::skills::debug_log_at(level, message);
}

fn clean_label(value: Option<&Value>, cap: usize) -> Option<String> {
    let text = value?.as_str()?;
    let cleaned: String = text.chars().map(|c| if (c as u32) < 0x20 { ' ' } else { c }).collect();
    let trimmed = cleaned.trim();
    let units: Vec<u16> = trimmed.encode_utf16().collect();
    if units.len() > cap {
        Some(format!("{}\u{2026}", String::from_utf16_lossy(&units[..cap])))
    } else {
        Some(trimmed.to_string())
    }
}

pub fn platform_label() -> &'static str {
    "macOS"
}

#[derive(Clone, Debug)]
pub struct Extension {
    pub device_id: String,
    pub name: Option<String>,
    pub os_platform: Option<String>,
    pub connected_at: f64,
}

impl Extension {
    fn parse(value: &Value) -> Option<Extension> {
        let device_id = value.get("deviceId")?.as_str()?;
        if !device_id_ok(device_id) {
            return None;
        }
        Some(Extension {
            device_id: device_id.to_string(),
            name: clean_label(value.get("name"), 50),
            os_platform: clean_label(value.get("osPlatform"), 30),
            connected_at: value.get("connectedAt").and_then(Value::as_f64).unwrap_or(0.0),
        })
    }

    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("deviceId".into(), Value::String(self.device_id.clone()));
        if let Some(name) = &self.name {
            object.insert("name".into(), Value::String(name.clone()));
        }
        if let Some(platform) = &self.os_platform {
            object.insert("osPlatform".into(), Value::String(platform.clone()));
        }
        object.insert("connectedAt".into(), json!(self.connected_at));
        Value::Object(object)
    }

    pub fn is_local(&self) -> bool {
        self.os_platform.as_deref() == Some(platform_label())
    }
}

#[derive(Debug)]
pub enum CallError {
    Socket(String),
    NoExtension(String),
    RosterUnavailable,
    ConnectionLost,
    Timeout(String, Option<bool>),
    Disconnected(String),
}

pub enum Pick {
    None,
    Select(Extension, &'static str),
    Ask(Vec<Extension>, usize),
}

pub fn pick(extensions: &[Extension], persisted: Option<&str>, local: Option<&HashMap<String, &'static str>>) -> Pick {
    if extensions.is_empty() {
        return Pick::None;
    }
    if let Some(persisted) = persisted {
        if let Some(found) = extensions.iter().find(|ext| ext.device_id == persisted) {
            return Pick::Select(found.clone(), "persisted");
        }
    }
    if extensions.len() == 1 {
        return Pick::Select(extensions[0].clone(), "only");
    }
    let on_here: Vec<Extension> = match local {
        Some(local) => extensions.iter().filter(|ext| local.contains_key(&ext.device_id)).cloned().collect(),
        None => Vec::new(),
    };
    if on_here.len() == 1 && local.and_then(|local| local.get(&on_here[0].device_id)).copied() == Some("live") {
        return Pick::Select(on_here[0].clone(), "local");
    }
    let count = on_here.len();
    let mut candidates = on_here.clone();
    candidates.extend(extensions.iter().filter(|ext| !on_here.iter().any(|here| here.device_id == ext.device_id)).cloned());
    Pick::Ask(candidates, count)
}

pub type SiteQuestion = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Default, Clone)]
pub struct CallOptions {
    pub permission_mode: Option<String>,
    pub allowed_domains: Vec<String>,
    pub on_permission: Option<SiteQuestion>,
    pub session_scope: Option<String>,
    pub tab_group: Option<Value>,
}

struct PendingCall {
    reply: oneshot::Sender<Result<Value, CallError>>,
    tool: String,
    started: Instant,
    routing_ack: bool,
    on_permission: Option<SiteQuestion>,
    restart: Arc<Notify>,
}

#[derive(Default)]
struct Inner {
    outgoing: Option<mpsc::UnboundedSender<String>>,
    open: bool,
    connected: bool,
    authenticated: bool,
    connecting: bool,
    reconnect_scheduled: bool,
    reconnect_attempts: u32,
    generation: u64,
    connection_started: Option<Instant>,
    connection_established: Option<Instant>,
    last_pong: Option<tokio::time::Instant>,
    pending: HashMap<String, PendingCall>,
    timed_out: VecDeque<String>,
    selected: Option<String>,
    previous_selected: Option<String>,
    discovery_complete: bool,
    multi_pending: bool,
    pairing_in_progress: bool,
    pairing_request: Option<String>,
    list_waiter: Vec<oneshot::Sender<Vec<Value>>>,
    peer_waiters: Vec<oneshot::Sender<bool>>,
    switch_waiter: Option<oneshot::Sender<Option<(String, String)>>>,
    validated: Option<(String, String)>,
    account_mismatch: bool,
    last_list_other_org: bool,
}

pub fn bridge_url() -> &'static str {
    let set = crate::env_registry::env_bool;
    if set("USE_LOCAL_OAUTH") || set("LOCAL_BRIDGE") {
        "ws://localhost:8765"
    } else if set("USE_STAGING_OAUTH") {
        "wss://bridge-staging.claudeusercontent.com"
    } else {
        "wss://bridge.claudeusercontent.com"
    }
}

fn dev_user() -> bool {
    let set = crate::env_registry::env_bool;
    set("USE_LOCAL_OAUTH") || set("LOCAL_BRIDGE")
}

pub struct Bridge {
    inner: Mutex<Inner>,
    permission_mode: String,
    preferred: Option<String>,
    pub(super) responses: Option<mpsc::UnboundedSender<Value>>,
    sessions: Mutex<SessionBridges>,
}

#[derive(Default)]
struct SessionBridges {
    primary: Option<String>,
    others: HashMap<String, Shared>,
    host_key: Option<String>,
}

pub type Shared = Arc<Bridge>;

impl Bridge {
    pub fn new(permission_mode: Option<String>, env_paired_device: Option<String>) -> Shared {
        Self::with_transport(permission_mode, env_paired_device, None, None)
    }

    pub(super) fn with_transport(
        permission_mode: Option<String>,
        paired: Option<String>,
        responses: Option<mpsc::UnboundedSender<Value>>,
        host_key: Option<String>,
    ) -> Shared {
        let host_key = host_key.filter(|key| {
            let Some(id) = key.strip_prefix("chat:") else { return false };
            uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id)
        });
        Arc::new(Bridge {
            inner: Mutex::new(Inner::default()),
            permission_mode: permission_mode.unwrap_or_else(|| "ask".into()),
            preferred: paired.or_else(super::paired_device_id),
            responses,
            sessions: Mutex::new(SessionBridges { host_key, ..Default::default() }),
        })
    }

    pub(super) fn for_session(self: &Arc<Self>, scope: &str) -> Shared {
        let mut sessions = self.sessions.lock().unwrap_or_else(|error| error.into_inner());
        if scope.is_empty() || sessions.primary.get_or_insert_with(|| scope.to_owned()).as_str() == scope {
            return self.clone();
        }
        if let Some(bridge) = sessions.others.get(scope) {
            return bridge.clone();
        }
        sessions.host_key = None;
        let bridge = Arc::new(Bridge {
            inner: Mutex::new(Inner::default()),
            permission_mode: self.permission_mode.clone(),
            preferred: self.preferred.clone(),
            responses: self.responses.clone(),
            sessions: Mutex::default(),
        });
        sessions.others.insert(scope.to_owned(), bridge.clone());
        bridge
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn account_mismatch(&self) -> bool {
        self.lock().account_mismatch
    }

    pub fn browser_in_other_organization(&self) -> bool {
        let inner = self.lock();
        inner.last_list_other_org && inner.connected && inner.authenticated && inner.open
    }

    pub(crate) fn persisted_device(&self) -> Option<String> {
        self.preferred.clone()
    }

    pub fn is_connected(&self) -> bool {
        let inner = self.lock();
        inner.connected && inner.authenticated && inner.open
    }

    pub fn has_active_selection(&self) -> bool {
        self.lock().selected.is_some()
    }

    pub fn selected_device(&self) -> Option<String> {
        let inner = self.lock();
        inner.selected.clone().or_else(|| inner.previous_selected.clone()).or_else(|| self.persisted_device())
    }

    fn send(&self, message: Value) -> bool {
        let inner = self.lock();
        match (&inner.outgoing, inner.open) {
            (Some(sender), true) => sender.send(message.to_string()).is_ok(),
            _ => false,
        }
    }

    pub async fn ensure_connected(self: &Arc<Self>) -> bool {
        {
            let inner = self.lock();
            log(
                "INFO",
                &format!(
                    "[{SERVER}] ensureConnected called, connected={}, authenticated={}, wsState={}",
                    inner.connected,
                    inner.authenticated,
                    if inner.outgoing.is_none() { "undefined".to_string() } else if inner.open { "1".into() } else { "0".into() }
                ),
            );
            if inner.connected && inner.authenticated && inner.open {
                log("INFO", &format!("[{SERVER}] Already connected and authenticated"));
                return true;
            }
        }
        let idle = {
            let inner = self.lock();
            !inner.connecting && !inner.reconnect_scheduled
        };
        if idle {
            log("INFO", &format!("[{SERVER}] Not connecting, starting connection..."));
            self.clone().connect().await;
        } else {
            log("INFO", &format!("[{SERVER}] Connect in progress or reconnect scheduled, waiting..."));
        }
        let deadline = Instant::now() + Duration::from_millis(10_000);
        loop {
            {
                let inner = self.lock();
                if inner.connected && inner.authenticated {
                    log("INFO", &format!("[{SERVER}] Connection successful"));
                    return true;
                }
                if !inner.connecting && !inner.reconnect_scheduled {
                    log("INFO", &format!("[{SERVER}] No longer connecting, giving up"));
                    return false;
                }
            }
            if Instant::now() >= deadline {
                let inner = self.lock();
                log(
                    "INFO",
                    &format!("[{SERVER}] Connection timeout, connected={}, authenticated={}", inner.connected, inner.authenticated),
                );
                return false;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn user_id(&self) -> Option<String> {
        let persisted = super::global_config()
            .pointer("/oauthAccount/accountUuid")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .or_else(|| crate::runtime_env::var("CLAUDE_CODE_ACCOUNT_UUID").ok().filter(|id| !id.is_empty()));
        if crate::tips::provider() != "firstParty" {
            self.lock().account_mismatch = false;
            return persisted;
        }
        let Some(token) = super::access_token() else {
            self.lock().account_mismatch = false;
            return persisted;
        };
        let cached = self.lock().validated.clone().filter(|(seen, _)| *seen == token).map(|(_, account)| account);
        let account = match cached {
            Some(account) => account,
            None => match validate(&token).await {
                Some(account) => {
                    self.lock().validated = Some((token.clone(), account.clone()));
                    account
                }
                None => {
                    self.lock().account_mismatch = false;
                    return persisted;
                }
            },
        };
        let mismatch = persisted.as_ref().is_some_and(|persisted| persisted.to_lowercase() != account);
        let mut inner = self.lock();
        if mismatch && !inner.account_mismatch {
            log("WARN", "The OAuth token in use resolves to a different claude.ai account than the persisted Claude Code login. Using the token-derived account for the browser bridge. If CLAUDE_CODE_OAUTH_TOKEN is set, unset it or re-mint it for this account, then /logout and /login.");
        }
        inner.account_mismatch = mismatch;
        Some(account)
    }

    async fn connect(self: Arc<Self>) {
        let generation = {
            let mut inner = self.lock();
            if inner.connecting {
                return;
            }
            inner.connecting = true;
            inner.authenticated = false;
            inner.connection_started = Some(Instant::now());
            drop(inner);
            self.close_socket();
            let mut inner = self.lock();
            inner.generation += 1;
            inner.generation
        };
        {
            let bridge = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(HANDSHAKE_MS)).await;
                let stuck = {
                    let inner = bridge.lock();
                    inner.generation == generation && inner.connecting
                };
                if stuck {
                    let state = if bridge.lock().outgoing.is_some() { "0" } else { "undefined" };
                    log("WARN", &format!("[{SERVER}] Bridge connect stuck after {HANDSHAKE_MS}ms (ws_state={state})"));
                    if bridge.lock().outgoing.is_none() {
                        return;
                    }
                    bridge.lock().connecting = false;
                    bridge.close_socket();
                    bridge.schedule_reconnect();
                }
            });
        }
        let started = Instant::now();
        let (user, token) = if dev_user() {
            log("DEBUG", &format!("[{SERVER}] Using dev user ID for bridge connection"));
            ("dev_user_local".to_string(), None)
        } else {
            log("DEBUG", &format!("[{SERVER}] Fetching user ID for bridge connection"));
            let Some(user) = self.user_id().await else {
                log("ERROR", &format!("[{SERVER}] No user ID available after {}ms", started.elapsed().as_millis()));
                self.lock().connecting = false;
                self.schedule_reconnect();
                return;
            };
            log("DEBUG", &format!("[{SERVER}] Fetching OAuth token for bridge connection"));
            let token = super::server::bridge_token().await;
            let Some(token) = token.filter(|token| !token.is_empty()) else {
                log("ERROR", &format!("[{SERVER}] No OAuth token available after {}ms", started.elapsed().as_millis()));
                self.lock().connecting = false;
                self.schedule_reconnect();
                return;
            };
            (user, Some(token))
        };
        let url = format!("{}/chrome/{user}", bridge_url());
        log("INFO", &format!("[{SERVER}] Connecting to bridge: {url}"));
        match open(&url).await {
            Ok((reader, writer)) => self.run_socket(generation, reader, writer, token),
            Err(message) => {
                log("ERROR", &format!("[{SERVER}] Bridge WebSocket error after {}ms: {message}", started.elapsed().as_millis()));
                {
                    let mut inner = self.lock();
                    inner.connected = false;
                    inner.authenticated = false;
                    inner.connecting = false;
                }
                self.reject_pending(|| CallError::Socket(format!("Bridge connection error: {message}")));
                self.on_close(generation, 1006);
            }
        }
    }

    fn run_socket(self: Arc<Self>, generation: u64, mut reader: Reader, mut writer: Writer, token: Option<String>) {
        let (sender, mut receiver) = mpsc::unbounded_channel::<String>();
        {
            let mut inner = self.lock();
            inner.outgoing = Some(sender.clone());
            inner.open = true;
        }
        log("INFO", &format!("[{SERVER}] WebSocket connected, sending connect message"));
        let mut hello = json!({"type": "connect", "client_type": "claude-code"});
        match token {
            Some(token) => hello["oauth_token"] = Value::String(token),
            None => hello["dev_user_id"] = Value::String("dev_user_local".into()),
        }
        let _ = sender.send(hello.to_string());
        tokio::spawn(async move {
            while let Some(text) = receiver.recv().await {
                if send_frame(&mut writer, 0x1, text.as_bytes()).await.is_err() {
                    break;
                }
            }
            let _ = send_frame(&mut writer, 0x8, &[]).await;
        });
        let bridge = self.clone();
        tokio::spawn(async move {
            let mut buffer = Vec::new();
            let mut message = Vec::new();
            let code = loop {
                match read_frame(&mut reader, &mut buffer).await {
                    Ok((fin, opcode, payload)) => match opcode {
                        0x1 | 0x2 | 0x0 => {
                            message.extend_from_slice(&payload);
                            if fin {
                                let text = String::from_utf8_lossy(&message).to_string();
                                message.clear();
                                if bridge.lock().generation != generation {
                                    break 1000;
                                }
                                bridge.on_text(&text);
                            }
                        }
                        0x8 => {
                            break if payload.len() >= 2 { u16::from_be_bytes([payload[0], payload[1]]) } else { 1005 };
                        }
                        0x9 => {
                            if let Some(sender) = bridge.lock().outgoing.clone() {
                                let _ = sender.send(String::new());
                            }
                        }
                        _ => {}
                    },
                    Err(_) => break 1006,
                }
            };
            bridge.on_close(generation, code);
        });
    }

    fn on_close(self: &Arc<Self>, generation: u64, code: u16) {
        let duration = {
            let mut inner = self.lock();
            if inner.generation != generation {
                return;
            }
            let duration = inner.connection_established.map(|at| at.elapsed().as_millis()).unwrap_or(0);
            inner.connected = false;
            inner.authenticated = false;
            inner.connecting = false;
            inner.open = false;
            inner.outgoing = None;
            inner.connection_established = None;
            duration
        };
        log("INFO", &format!("[{SERVER}] Bridge connection closed (code: {code}, duration: {duration}ms)"));
        self.close_socket();
        self.reject_pending(|| CallError::ConnectionLost);
        self.schedule_reconnect();
    }

    fn schedule_reconnect(self: &Arc<Self>) {
        let (attempt, delay) = {
            let mut inner = self.lock();
            if inner.reconnect_scheduled {
                return;
            }
            inner.reconnect_attempts += 1;
            if inner.reconnect_attempts > 100 {
                log("WARN", &format!("[{SERVER}] Giving up bridge reconnection after 100 attempts"));
                inner.reconnect_attempts = 0;
                return;
            }
            let attempt = inner.reconnect_attempts;
            let delay = (2000.0 * 1.5f64.powi(attempt as i32 - 1)).min(30_000.0);
            inner.reconnect_scheduled = true;
            (attempt, delay)
        };
        if attempt <= 10 || attempt % 10 == 0 {
            log("INFO", &format!("[{SERVER}] Bridge reconnecting in {}ms (attempt {attempt})", delay.round() as u64));
        }
        let bridge = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay as u64)).await;
            bridge.lock().reconnect_scheduled = false;
            bridge.connect().await;
        });
    }

    fn close_socket(&self) {
        let (switch, list, peers) = {
            let mut inner = self.lock();
            inner.outgoing = None;
            inner.open = false;
            inner.connected = false;
            inner.authenticated = false;
            inner.last_pong = None;
            if let Some(selected) = inner.selected.take() {
                inner.previous_selected = Some(selected);
            }
            inner.discovery_complete = false;
            inner.multi_pending = false;
            inner.last_list_other_org = false;
            inner.pairing_request = None;
            inner.pairing_in_progress = false;
            (inner.switch_waiter.take(), std::mem::take(&mut inner.list_waiter), std::mem::take(&mut inner.peer_waiters))
        };
        if let Some(switch) = switch {
            let _ = switch.send(None);
        }
        drop(list);
        for waiter in peers {
            let _ = waiter.send(false);
        }
    }

    fn reject_pending(&self, error: impl Fn() -> CallError) {
        let pending: Vec<PendingCall> = self.lock().pending.drain().map(|(_, call)| call).collect();
        for call in pending {
            let _ = call.reply.send(Err(error()));
        }
    }

    fn start_keepalive(self: &Arc<Self>, generation: u64) {
        self.lock().last_pong = Some(tokio::time::Instant::now());
        let bridge = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(KEEPALIVE_MS)).await;
                let dead = {
                    let inner = bridge.lock();
                    if inner.generation != generation || !inner.open {
                        return;
                    }
                    inner.last_pong.is_some_and(|at| at.elapsed() > Duration::from_millis(DEAD_MS))
                };
                bridge.send(json!({"type": "ping"}));
                if dead {
                    log("WARN", &format!("[{SERVER}] No pong received in {DEAD_MS}ms, closing dead connection"));
                    bridge.reject_pending(|| CallError::ConnectionLost);
                    bridge.close_socket();
                    bridge.lock().generation += 1;
                    bridge.schedule_reconnect();
                    return;
                }
            }
        });
    }

    #[cfg(test)]
    pub(super) fn test_socket(&self) -> mpsc::UnboundedReceiver<String> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut inner = self.lock();
        inner.outgoing = Some(sender);
        inner.connected = true;
        inner.open = true;
        inner.authenticated = true;
        receiver
    }

    pub(super) fn on_text(self: &Arc<Self>, text: &str) {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            log("ERROR", &format!("[{SERVER}] Failed to parse bridge message:"));
            return;
        };
        let kind = message.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        if matches!(kind.as_str(), "external_message" | "external_message_result" | "external_config") {
            log("DEBUG", &format!("[{SERVER}] Bridge received: {kind} (ok={})", message.get("ok").map(|ok| ok.to_string()).unwrap_or_else(|| "undefined".into())));
        } else {
            log("DEBUG", &format!("[{SERVER}] Bridge received: {message}"));
        }
        match kind.as_str() {
            "paired" | "waiting" => {
                let generation = {
                    let mut inner = self.lock();
                    let elapsed = inner.connection_started.map(|at| at.elapsed().as_millis()).unwrap_or(0);
                    if kind == "paired" {
                        log("INFO", &format!("[{SERVER}] Paired with Chrome extension (duration: {elapsed}ms)"));
                    } else {
                        log("INFO", &format!("[{SERVER}] Waiting for Chrome extension to connect (duration: {elapsed}ms)"));
                    }
                    inner.connected = true;
                    inner.authenticated = true;
                    inner.connecting = false;
                    inner.reconnect_attempts = 0;
                    inner.connection_established = Some(Instant::now());
                    inner.generation
                };
                self.start_keepalive(generation);
            }
            "peer_connected" => {
                log("INFO", &format!("[{SERVER}] Chrome extension connected to bridge"));
                let waiters = {
                    let mut inner = self.lock();
                    inner.last_list_other_org = false;
                    if inner.selected.is_none() {
                        inner.discovery_complete = false;
                    }
                    let device = message.get("deviceId").and_then(Value::as_str);
                    if inner.previous_selected.is_some() && device == inner.previous_selected.as_deref() && inner.switch_waiter.is_none() {
                        log("INFO", &format!("[{SERVER}] Previously selected extension reconnected, auto-reselecting"));
                        let previous = inner.previous_selected.take();
                        inner.selected = previous.clone();
                        inner.multi_pending = false;
                        if let Some(previous) = previous {
                            log("INFO", &format!("[{SERVER}] Selected Chrome extension: {}...", &previous[..previous.len().min(8)]));
                        }
                    }
                    std::mem::take(&mut inner.peer_waiters)
                };
                for waiter in waiters {
                    let _ = waiter.send(true);
                }
            }
            "peer_disconnected" => {
                let device = message.get("deviceId").and_then(Value::as_str).map(str::to_string);
                let mut inner = self.lock();
                log(
                    "INFO",
                    &format!(
                        "[{SERVER}] Chrome extension disconnected from bridge (deviceId={}, selected={})",
                        device.as_deref().unwrap_or("none"),
                        inner.selected.as_deref().unwrap_or("none")
                    ),
                );
                if device.is_some() && device == inner.selected {
                    log("INFO", &format!("[{SERVER}] Selected extension disconnected, clearing selection"));
                    inner.previous_selected = inner.selected.take();
                    inner.discovery_complete = false;
                    let pending: Vec<PendingCall> = inner.pending.drain().map(|(_, call)| call).collect();
                    drop(inner);
                    for call in pending {
                        let _ = call.reply.send(Err(CallError::Disconnected("Chrome extension disconnected mid-call".into())));
                    }
                } else if inner.selected.is_none() && inner.multi_pending {
                    inner.discovery_complete = false;
                    inner.multi_pending = false;
                }
            }
            "routing_ack" => {
                let id = message.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                if let Some(call) = self.lock().pending.get_mut(id) {
                    call.routing_ack = true;
                }
            }
            "extensions_list" => {
                let Some(list) = message.get("extensions").and_then(Value::as_array) else { return };
                let waiters = {
                    let mut inner = self.lock();
                    let waiters = std::mem::take(&mut inner.list_waiter);
                    // Only an answer to a pending discovery counts (`pendingDiscovery`).
                    if !waiters.is_empty() {
                        inner.last_list_other_org = message.get("other_org") == Some(&Value::Bool(true));
                    }
                    waiters
                };
                for waiter in waiters {
                    let _ = waiter.send(list.clone());
                }
            }
            "pairing_response" => {
                let request = message.get("request_id").and_then(Value::as_str).map(str::to_string);
                let mut inner = self.lock();
                if request.is_none() || inner.pairing_request != request {
                    return;
                }
                if message.get("dismissed") == Some(&Value::Bool(true)) {
                    log("INFO", &format!("[{SERVER}] Pairing prompt dismissed in extension"));
                    return;
                }
                let device = message.get("device_id").and_then(Value::as_str).filter(|id| device_id_ok(id)).map(str::to_string);
                let name = clean_label(message.get("name"), 50).filter(|name| !name.is_empty());
                if let (Some(device), Some(name)) = (device, name) {
                    inner.pairing_request = None;
                    inner.pairing_in_progress = false;
                    inner.selected = Some(device.clone());
                    inner.previous_selected = None;
                    inner.multi_pending = false;
                    log("INFO", &format!("[{SERVER}] Selected Chrome extension: {}...", &device[..device.len().min(8)]));
                    let switch = inner.switch_waiter.take();
                    drop(inner);
                    on_paired(&device, &name);
                    log("INFO", &format!("[{SERVER}] Paired with \"{name}\" ({})", &device[..device.len().min(8)]));
                    if let Some(switch) = switch {
                        let _ = switch.send(Some((device, name)));
                    }
                }
            }
            "ping" => {
                self.send(json!({"type": "pong"}));
            }
            "pong" => self.lock().last_pong = Some(tokio::time::Instant::now()),
            "tool_result" => self.on_tool_result(&message),
            "external_message_result" => {
                let id = message.get("requestId").and_then(Value::as_str);
                log(
                    "DEBUG",
                    &format!("[{SERVER}] external_message_result for unknown request: {}", id.map(|id| &id[..id.len().min(8)]).unwrap_or("none")),
                );
            }
            "external_message" | "external_config" => {}
            "permission_request" => self.on_permission_request(&message),
            "notification" => {
                if !message.get("method").is_some_and(Value::is_string) {
                    log("WARN", &format!("[{SERVER}] Dropped a notification whose method is not a string"));
                } else {
                    super::server::forward_notification(self, &message);
                }
            }
            "error" => {
                log("WARN", &format!("[{SERVER}] Bridge error: {}", message.get("error").map(js_string).unwrap_or_else(|| "undefined".into())));
                let selected = self.lock().selected.clone();
                if let Some(selected) = selected {
                    let bridge = self.clone();
                    tokio::spawn(async move { bridge.clear_selection_if_gone(&selected).await });
                }
            }
            other => log("WARN", &format!("[{SERVER}] Unrecognized bridge message type: {}", if other.is_empty() { "undefined" } else { other })),
        }
    }

    fn on_permission_request(&self, message: &Value) {
        let tool_use = message.get("tool_use_id").and_then(Value::as_str);
        let request = message.get("request_id").and_then(Value::as_str);
        let (Some(tool_use), Some(request)) = (tool_use, request) else {
            log("WARN", &format!("[{SERVER}] permission_request missing tool_use_id or request_id"));
            return;
        };
        let handler = {
            let inner = self.lock();
            inner.pending.get(tool_use).and_then(|call| call.on_permission.clone().map(|ask| (ask, call.restart.clone())))
        };
        let Some((ask, restart)) = handler else {
            log(
                "DEBUG",
                &format!("[{SERVER}] Ignoring permission_request for unknown tool_use_id {} (not our call)", &tool_use[..tool_use.len().min(8)]),
            );
            return;
        };
        let url = message.get("url").and_then(Value::as_str).unwrap_or("");
        let allowed = ask(url);
        let mut response = json!({"type": "permission_response", "request_id": request, "allowed": allowed});
        if let Some(selected) = self.lock().selected.clone() {
            response["target_device_id"] = Value::String(selected);
        }
        self.send(response);
        restart.notify_one();
    }

    fn on_tool_result(self: &Arc<Self>, message: &Value) {
        let Some(id) = message.get("tool_use_id").and_then(Value::as_str) else {
            log("WARN", &format!("[{SERVER}] Received tool_result without tool_use_id"));
            return;
        };
        let call = self.lock().pending.remove(id);
        let Some(call) = call else {
            log("DEBUG", &format!("[{SERVER}] Received tool_result for unknown call: {}", &id[..id.len().min(8)]));
            let mut inner = self.lock();
            if let Some(at) = inner.timed_out.iter().position(|seen| seen == id) {
                inner.timed_out.remove(at);
            }
            return;
        };
        let elapsed = call.started.elapsed().as_millis();
        let normalized = normalize(message);
        let failed = message.get("is_error").is_some_and(|value| value.as_bool() == Some(true)) || normalized.get("error").is_some();
        if failed {
            log("WARN", &format!("[{SERVER}] Tool call error: {} ({}) after {elapsed}ms", call.tool, &id[..id.len().min(8)]));
            let (selected, pairing) = {
                let inner = self.lock();
                (inner.selected.is_some(), inner.pairing_in_progress)
            };
            if !selected && !pairing {
                self.lock().discovery_complete = false;
                let _ = call.reply.send(Err(CallError::Disconnected(format!("[{SERVER}] Extension disconnected during tool call: {}", call.tool))));
                return;
            }
        } else {
            log("DEBUG", &format!("[{SERVER}] Tool call completed: {} ({}) in {elapsed}ms", call.tool, &id[..id.len().min(8)]));
        }
        let _ = call.reply.send(Ok(normalized));
    }

    pub async fn query_extensions(&self) -> Result<Vec<Extension>, CallError> {
        let (sender, receiver) = oneshot::channel();
        let first = {
            let mut inner = self.lock();
            inner.list_waiter.retain(|waiter| !waiter.is_closed());
            inner.list_waiter.push(sender);
            inner.list_waiter.len() == 1
        };
        if first && !self.send(json!({"type": "list_extensions"})) {
            self.lock().list_waiter.clear();
            return Err(CallError::RosterUnavailable);
        }
        // Only an extensions_list frame can establish that no browsers are present.
        let listed = tokio::time::timeout(Duration::from_millis(LIST_MS), receiver)
            .await
            .ok()
            .and_then(Result::ok)
            .filter(|_| self.is_connected())
            .ok_or(CallError::RosterUnavailable)?;
        let mut newest: Vec<(String, Value)> = Vec::new();
        for entry in listed {
            let Some(id) = entry.get("deviceId").and_then(Value::as_str).map(str::to_string) else { continue };
            let at = entry.get("connectedAt").and_then(Value::as_f64).unwrap_or(0.0);
            match newest.iter_mut().find(|(seen, _)| *seen == id) {
                Some(slot) => {
                    if at > slot.1.get("connectedAt").and_then(Value::as_f64).unwrap_or(0.0) {
                        slot.1 = entry;
                    }
                }
                None => newest.push((id, entry)),
            }
        }
        Ok(newest.iter().filter_map(|(_, entry)| Extension::parse(entry)).collect())
    }

    pub(crate) async fn wait_for_peer(&self, ms: u64) -> bool {
        let (sender, receiver) = oneshot::channel();
        {
            let mut inner = self.lock();
            inner.peer_waiters.retain(|waiter| !waiter.is_closed());
            inner.peer_waiters.push(sender);
        }
        matches!(tokio::time::timeout(Duration::from_millis(ms), receiver).await, Ok(Ok(true)))
    }

    fn select(&self, device: &str) {
        let mut inner = self.lock();
        inner.selected = Some(device.to_string());
        inner.previous_selected = None;
        inner.multi_pending = false;
        log("INFO", &format!("[{SERVER}] Selected Chrome extension: {}...", &device[..device.len().min(8)]));
    }

    async fn discover(self: &Arc<Self>) -> Result<(), CallError> {
        let generation = self.lock().generation;
        let mut listed = self.query_extensions().await?;
        let previous = self.lock().previous_selected.clone();
        if previous.as_ref().is_some_and(|id| !listed.iter().any(|ext| &ext.device_id == id)) {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(RETURN_WAIT_MS);
            while self.wait_for_peer(deadline.saturating_duration_since(tokio::time::Instant::now()).as_millis() as u64).await {
                if self.has_active_selection() {
                    return Ok(());
                }
            }
        } else if listed.is_empty() && self.wait_for_peer(PEER_WAIT_MS).await {
            listed = self.query_extensions().await?;
        }
        let mut inner = self.lock();
        if inner.generation != generation || !inner.open {
            return Err(CallError::RosterUnavailable);
        }
        if inner.selected.is_some() || inner.switch_waiter.is_some() {
            return Ok(());
        }
        // A reconnect must not silently transfer the session's tabs to the only
        // remaining browser, even if another session paired it in the meantime.
        if let Some(id) = &inner.previous_selected {
            if !listed.iter().any(|ext| &ext.device_id == id) {
                return Err(CallError::NoExtension(format!("[{SERVER}] No Chrome extension connected after discovery")));
            }
        }
        inner.discovery_complete = true;
        match pick(&listed, inner.previous_selected.as_deref().or(self.preferred.as_deref()), None) {
            Pick::None => {
                log("INFO", &format!("[{SERVER}] No extensions found after waiting"));
                inner.multi_pending = false;
            }
            Pick::Select(extension, reason) => {
                let which = match reason {
                    "persisted" => "the last-picked",
                    "only" => "the only connected",
                    _ => "this computer's",
                };
                let shown = extension.name.clone().filter(|name| !name.is_empty()).unwrap_or_else(|| extension.device_id[..extension.device_id.len().min(8)].to_string());
                log("INFO", &format!("[{SERVER}] Auto-connecting to {which} extension: {shown}"));
                inner.selected = Some(extension.device_id);
                inner.previous_selected = None;
                inner.multi_pending = false;
            }
            Pick::Ask(..) => inner.multi_pending = true,
        }
        Ok(())
    }

    async fn clear_selection_if_gone(&self, device: &str) {
        let Ok(listed) = self.query_extensions().await else { return };
        let mut inner = self.lock();
        if inner.selected.as_deref() != Some(device) || listed.iter().any(|ext| ext.device_id == device) {
            return;
        }
        log("INFO", &format!("[{SERVER}] Selected extension {} absent from bridge roster after error; clearing selection", &device[..device.len().min(8)]));
        inner.previous_selected = inner.selected.take();
        inner.discovery_complete = false;
    }

    pub async fn call_tool(self: &Arc<Self>, tool: &str, args: &Value, timeout_ms: u64, options: &CallOptions) -> Result<Value, CallError> {
        if !self.lock().open {
            return Err(CallError::Socket(format!("[{SERVER}] Bridge not connected")));
        }
        let needs_discovery = {
            let inner = self.lock();
            inner.selected.is_none() && (!inner.discovery_complete || inner.multi_pending)
        };
        if needs_discovery {
            self.discover().await?;
        }
        let selected = self.lock().selected.clone().ok_or_else(|| {
            CallError::NoExtension(format!("[{SERVER}] No Chrome extension connected after discovery"))
        })?;
        let id = uuid::Uuid::new_v4().to_string();
        let mut request = json!({
            "type": "tool_call",
            "tool_use_id": id,
            "client_type": "claude-code",
            "tool": tool,
            "args": args,
            "supports_tool_result_notices": true,
        });
        request["target_device_id"] = Value::String(selected);
        let mode = options.permission_mode.clone().unwrap_or_else(|| self.permission_mode.clone());
        if !mode.is_empty() {
            request["permission_mode"] = Value::String(mode);
        }
        if !options.allowed_domains.is_empty() {
            request["allowed_domains"] = json!(options.allowed_domains);
        }
        if options.on_permission.is_some() {
            request["handle_permission_prompts"] = Value::Bool(true);
        }
        if let Some(scope) = &options.session_scope {
            let sessions = self.sessions.lock().unwrap_or_else(|error| error.into_inner());
            let key = sessions.host_key.as_deref().unwrap_or(scope);
            let from = if crate::runtime_env::var("CLAUDE_CODE_CHROME_SIDE_PANEL").as_deref() == Ok("1") {
                "none"
            } else if sessions.host_key.is_some() || super::cowork_chat() {
                "chat"
            } else if crate::env_registry::env_bool("CLAUDE_CODE_IS_COWORK") {
                "cowork"
            } else {
                "claude_code"
            };
            request["session_scope"] = json!({"sessionId": key, "startedFrom": from});
            if let Some(group) = &options.tab_group {
                request["session_scope"]["tabGroupId"] = group.clone();
            }
        }
        let (sender, mut receiver) = oneshot::channel();
        let restart = Arc::new(Notify::new());
        self.lock().pending.insert(
            id.clone(),
            PendingCall {
                reply: sender,
                tool: tool.to_string(),
                started: Instant::now(),
                routing_ack: false,
                on_permission: options.on_permission.clone(),
                restart: restart.clone(),
            },
        );
        log("DEBUG", &format!("[{SERVER}] Sending tool_call: {} ({})", js_quote(tool), &id[..8]));
        if !self.send(request) {
            self.lock().pending.remove(&id);
            return Err(CallError::Socket(format!("[{SERVER}] Bridge not connected")));
        }
        let mut deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let answered = loop {
            tokio::select! {
                answer = &mut receiver => break Some(answer),
                _ = restart.notified() => deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms),
                _ = tokio::time::sleep_until(deadline) => break None,
            }
        };
        match answered {
            Some(Ok(result)) => result,
            Some(Err(_)) => Err(CallError::Socket(format!("[{SERVER}] Bridge client disconnected"))),
            None => {
                let call = self.lock().pending.remove(&id);
                let routed = call.as_ref().map(|call| call.routing_ack).unwrap_or(false);
                {
                    let mut inner = self.lock();
                    inner.timed_out.push_back(id.clone());
                    if inner.timed_out.len() > 200 {
                        inner.timed_out.pop_front();
                    }
                }
                log(
                    "WARN",
                    &format!(
                        "[{SERVER}] Tool call timeout: {tool} ({}) after {timeout_ms}ms, pending calls: {}",
                        &id[..8],
                        self.lock().pending.len()
                    ),
                );
                if self.is_connected() {
                    Err(CallError::Timeout(format!("[{SERVER}] Tool call timed out: {tool}"), Some(routed)))
                } else {
                    Err(CallError::ConnectionLost)
                }
            }
        }
    }

    pub async fn list_connected(&self) -> Result<Vec<(Extension, bool)>, CallError> {
        Ok(self.query_extensions().await?.into_iter().map(|ext| {
            let local = ext.is_local();
            (ext, local)
        }).collect())
    }

    pub fn select_by_id(&self, device: &str, name: &str) {
        let switch = {
            let mut inner = self.lock();
            inner.discovery_complete = true;
            inner.pairing_in_progress = false;
            inner.pairing_request = None;
            inner.switch_waiter.take()
        };
        self.select(device);
        on_paired(device, name);
        if let Some(switch) = switch {
            let _ = switch.send(Some((device.to_string(), name.to_string())));
        }
    }

    pub async fn switch_browser(&self) -> Result<Option<(String, String)>, CallError> {
        let listed = self.query_extensions().await?;
        let current = {
            let inner = self.lock();
            inner.selected.clone().or_else(|| inner.previous_selected.clone())
        };
        if listed.is_empty() || (listed.len() == 1 && current.as_deref().is_none_or(|current| listed[0].device_id == current)) {
            return Err(CallError::NoExtension("no_other_browsers".into()));
        }
        let request = uuid::Uuid::new_v4().to_string();
        let (sender, receiver) = oneshot::channel();
        {
            let mut inner = self.lock();
            if let Some(selected) = inner.selected.take() {
                inner.previous_selected = Some(selected);
            }
            inner.discovery_complete = false;
            inner.pairing_in_progress = true;
            inner.pairing_request = Some(request.clone());
            if !inner.open {
                return Ok(None);
            }
            if let Some(previous) = inner.switch_waiter.replace(sender) {
                let _ = previous.send(None);
            }
        }
        self.send(json!({"type": "pairing_request", "request_id": request, "client_type": "claude-code"}));
        match tokio::time::timeout(Duration::from_millis(120_000), receiver).await {
            Ok(Ok(picked)) => Ok(picked),
            _ => {
                let mut inner = self.lock();
                if inner.pairing_request.as_deref() == Some(request.as_str()) {
                    inner.pairing_request = None;
                    inner.pairing_in_progress = false;
                    inner.switch_waiter = None;
                }
                Ok(None)
            }
        }
    }
}

fn on_paired(device: &str, name: &str) {
    let _ = crate::config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            let same = object.get("chromeExtension").is_some_and(|ext| {
                ext.get("pairedDeviceId").and_then(Value::as_str) == Some(device)
                    && ext.get("pairedDeviceName").and_then(Value::as_str) == Some(name)
            });
            if !same {
                object.insert("chromeExtension".into(), json!({"pairedDeviceId": device, "pairedDeviceName": name}));
            }
        }
        Ok(())
    });
    log("INFO", &format!("Paired with \"{name}\" ({})", &device[..device.len().min(8)]));
}

fn sanitize_notices(value: Option<&Value>) -> Option<Vec<Value>> {
    let items = value?.as_array()?;
    let mut kept: Vec<(String, Value)> = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else { continue };
        let Some(kind) = object.get("kind").and_then(Value::as_str) else { continue };
        if kind.is_empty() || kind.len() > 64 || !kind.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let kind = kind.to_lowercase();
        let (key, entry) = match object.get("domain") {
            None => (format!("{kind}:"), json!({"kind": kind})),
            Some(Value::String(domain))
                if domain.len() <= 253 && !domain.is_empty() && domain.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') =>
            {
                let domain = domain.to_lowercase();
                let domain = domain.strip_suffix('.').unwrap_or(&domain).to_string();
                if domain.is_empty() {
                    continue;
                }
                (format!("{kind}:{domain}"), json!({"kind": kind, "domain": domain}))
            }
            _ => continue,
        };
        if let Some(slot) = kept.iter_mut().find(|(seen, _)| *seen == key) {
            slot.1 = entry;
            continue;
        }
        if kept.len() >= 4 {
            log("WARN", &format!("[{SERVER}] sanitizeBridgeNotices: notice cap (4) reached; dropping entry"));
            continue;
        }
        kept.push((key, entry));
    }
    (!kept.is_empty()).then(|| kept.into_iter().map(|(_, entry)| entry).collect())
}

fn normalize(message: &Value) -> Value {
    let mut rest = message.as_object().cloned().unwrap_or_default();
    let notices = sanitize_notices(rest.remove("notices").as_ref());
    let with_notices = |mut value: Map<String, Value>| {
        if let Some(notices) = &notices {
            value.insert("notices".into(), Value::Array(notices.clone()));
        }
        Value::Object(value)
    };
    if rest.contains_key("result") || rest.contains_key("error") {
        return with_notices(rest);
    }
    if let Some(content) = rest.get("content").cloned() {
        let is_error = rest.get("is_error").is_some_and(|value| value.as_bool() == Some(true));
        let mut shaped = Map::new();
        shaped.insert(if is_error { "error" } else { "result" }.into(), json!({"content": content}));
        return with_notices(shaped);
    }
    with_notices(rest)
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

pub fn js_quote(name: &str) -> String {
    let units: Vec<u16> = name.encode_utf16().take(64).collect();
    Value::String(String::from_utf16_lossy(&units)).to_string()
}

async fn validate(token: &str) -> Option<String> {
    let base = crate::oauth::endpoints().ok()?.base_api_url;
    let response = crate::cloud::http_client()
        .post(format!("{base}/api/oauth/validate"))
        .header("User-Agent", crate::config::user_agent())
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .timeout(Duration::from_millis(10_000))
        .send()
        .await;
    let response = match response {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            log("ERROR", &format!("Failed to validate OAuth token: Error: Request failed with status code {}", response.status().as_u16()));
            return None;
        }
        Err(error) => {
            log("ERROR", &format!("Failed to validate OAuth token: {error}"));
            return None;
        }
    };
    let body: Value = response.json().await.ok()?;
    body.get("account_uuid").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_lowercase)
}

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
type Reader = tokio::io::ReadHalf<Box<dyn Io>>;
type Writer = tokio::io::WriteHalf<Box<dyn Io>>;

fn proxy_for(host: &str, secure: bool) -> Option<reqwest::Url> {
    let names: &[&str] = if secure { &["HTTPS_PROXY", "https_proxy"] } else { &["HTTP_PROXY", "http_proxy"] };
    let proxy = names.iter().find_map(|name| crate::runtime_env::var(name).ok().filter(|value| !value.is_empty()))?;
    let exempt = ["NO_PROXY", "no_proxy"].iter().find_map(|name| crate::runtime_env::var(name).ok()).unwrap_or_default();
    for entry in exempt.split(',').map(str::trim).filter(|entry| !entry.is_empty()) {
        if entry == "*" {
            return None;
        }
        let entry = entry.split(':').next().unwrap_or(entry).trim_start_matches('*');
        let bare = entry.trim_start_matches('.');
        if host == bare || host.ends_with(&format!(".{bare}")) {
            return None;
        }
    }
    reqwest::Url::parse(&proxy).ok()
}

async fn open(url: &str) -> Result<(Reader, Writer), String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    let secure = parsed.scheme() == "wss";
    let host = parsed.host_str().unwrap_or_default().to_string();
    let port = parsed.port().unwrap_or(if secure { 443 } else { 80 });
    let proxy = proxy_for(&host, secure);
    let tcp = match &proxy {
        Some(proxy) => {
            let proxy_host = proxy.host_str().unwrap_or_default().to_string();
            let proxy_port = proxy.port_or_known_default().unwrap_or(80);
            let mut stream = tokio::net::TcpStream::connect((proxy_host.as_str(), proxy_port))
                .await
                .map_err(|error| format!("connect {error}"))?;
            let request = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
            stream.write_all(request.as_bytes()).await.map_err(|error| error.to_string())?;
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).await.map_err(|error| error.to_string())? == 0 {
                    return Err("socket hang up".into());
                }
                head.push(byte[0]);
                if head.len() > 16 * 1024 {
                    return Err("Parse Error: Header overflow".into());
                }
            }
            let status = String::from_utf8_lossy(&head).split_whitespace().nth(1).unwrap_or("").to_string();
            if status != "200" {
                return Err(format!("Unexpected server response: {status}"));
            }
            stream
        }
        None => tokio::net::TcpStream::connect((host.as_str(), port)).await.map_err(|error| format!("connect {error}"))?,
    };
    let _ = tcp.set_nodelay(true);
    let mut io: Box<dyn Io> = if secure {
        let config = crate::onboarding::aws_http::tls_config().map_err(|_| "TLS setup failed".to_string())?;
        let name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.clone()).map_err(|error| error.to_string())?;
        Box::new(tokio_rustls::TlsConnector::from(config).connect(name, tcp).await.map_err(|error| error.to_string())?)
    } else {
        Box::new(tcp)
    };
    let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, random::<16>());
    let mut path = parsed.path().to_string();
    if let Some(query) = parsed.query() {
        path.push('?');
        path.push_str(query);
    }
    let authority = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.clone(),
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.map_err(|error| error.to_string())?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if io.read(&mut byte).await.map_err(|error| error.to_string())? == 0 {
            return Err("socket hang up".into());
        }
        head.push(byte[0]);
        if head.len() > 16 * 1024 {
            return Err("Parse Error: Header overflow".into());
        }
    }
    let text = String::from_utf8_lossy(&head).to_string();
    let status = text.split_whitespace().nth(1).unwrap_or("").to_string();
    if status != "101" {
        return Err(format!("Unexpected server response: {status}"));
    }
    Ok(tokio::io::split(io))
}

async fn read_frame(io: &mut Reader, buffer: &mut Vec<u8>) -> std::io::Result<(bool, u8, Vec<u8>)> {
    async fn fill(io: &mut Reader, buffer: &mut Vec<u8>, want: usize) -> std::io::Result<()> {
        let mut chunk = [0u8; 8192];
        while buffer.len() < want {
            let read = io.read(&mut chunk).await?;
            if read == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        Ok(())
    }
    fill(io, buffer, 2).await?;
    let fin = buffer[0] & 0x80 != 0;
    let opcode = buffer[0] & 0x0f;
    let (length, offset) = match buffer[1] & 0x7f {
        126 => {
            fill(io, buffer, 4).await?;
            (u16::from_be_bytes([buffer[2], buffer[3]]) as usize, 4)
        }
        127 => {
            fill(io, buffer, 10).await?;
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&buffer[2..10]);
            (u64::from_be_bytes(bytes) as usize, 10)
        }
        short => (short as usize, 2),
    };
    if length > 64 << 20 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    fill(io, buffer, offset + length).await?;
    let payload = buffer[offset..offset + length].to_vec();
    buffer.drain(..offset + length);
    Ok((fin, opcode, payload))
}

async fn send_frame(io: &mut Writer, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let opcode = if opcode == 0x1 && payload.is_empty() { 0xA } else { opcode };
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | opcode);
    match payload.len() {
        n if n < 126 => frame.push(0x80 | n as u8),
        n if n < 65536 => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    let mask = random::<4>();
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().enumerate().map(|(i, byte)| byte ^ mask[i % 4]));
    io.write_all(&frame).await?;
    io.flush().await
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn unanswered_keepalive_marks_an_inflight_call_as_connection_lost() {
        let bridge = Bridge::new(None, Some("work".into()));
        let _frames = bridge.test_socket();
        bridge.select("work");
        bridge.start_keepalive(0);
        let result = bridge.call_tool("browser_batch", &json!({}), 150_000, &CallOptions::default()).await;
        assert!(matches!(result, Err(CallError::ConnectionLost)));
        assert!(!bridge.is_connected());
        assert_eq!(bridge.selected_device().as_deref(), Some("work"));
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_sessions_route_tabs_only_to_their_own_browser() {
        let root = Bridge::new(None, Some("work".into()));
        let work = root.for_session("first");
        let home = root.for_session("second");
        let mut work_frames = work.test_socket();
        let mut home_frames = home.test_socket();
        work.select("work");
        home.select("home");
        let send = |scope: &'static str| {
            let bridge = root.for_session(scope);
            async move {
                let options = CallOptions { session_scope: Some(scope.into()), ..Default::default() };
                bridge.call_tool("read_page", &json!({"tabId": 7}), 1000, &options).await
            }
        };
        let (a, b, ()) = tokio::join!(send("first"), send("second"), async {
            for (bridge, frames, device, scope) in [
                (&home, &mut home_frames, "home", "second"),
                (&work, &mut work_frames, "work", "first"),
            ] {
                let frame: Value = serde_json::from_str(&frames.recv().await.unwrap()).unwrap();
                assert_eq!(frame["target_device_id"], device);
                assert_eq!(frame["session_scope"]["sessionId"], scope);
                bridge.on_text(&json!({"type":"tool_result","tool_use_id":frame["tool_use_id"],"content":[device]}).to_string());
            }
        });
        assert_eq!(a.unwrap()["result"]["content"][0], "work");
        assert_eq!(b.unwrap()["result"]["content"][0], "home");

        work.on_text(r#"{"type":"peer_disconnected","deviceId":"work"}"#);
        let (lost, ()) = tokio::join!(send("first"), async {
            let frame: Value = serde_json::from_str(&work_frames.recv().await.unwrap()).unwrap();
            assert_eq!(frame["type"], "list_extensions");
            work.on_text(r#"{"type":"extensions_list","extensions":[{"deviceId":"home"}]}"#);
        });
        assert!(matches!(lost, Err(CallError::NoExtension(_))));
        assert!(work_frames.try_recv().is_err());
        assert_eq!(home.selected_device().as_deref(), Some("home"));
    }

    fn ext(id: &str) -> Extension {
        Extension { device_id: id.into(), name: None, os_platform: None, connected_at: 0.0 }
    }

    #[test]
    fn pick_prefers_the_persisted_then_the_only_one() {
        assert!(matches!(pick(&[], None, None), Pick::None));
        assert!(matches!(pick(&[ext("a"), ext("b")], Some("b"), None), Pick::Select(found, "persisted") if found.device_id == "b"));
        assert!(matches!(pick(&[ext("a")], None, None), Pick::Select(_, "only")));
        assert!(matches!(pick(&[ext("a"), ext("b")], None, None), Pick::Ask(candidates, 0) if candidates.len() == 2));
    }

    #[test]
    fn notices_are_capped_and_lowercased() {
        let notices = sanitize_notices(Some(&json!([{"kind": "Blocked", "domain": "Example.COM."}, {"kind": "bad kind"}]))).unwrap();
        assert_eq!(notices, vec![json!({"kind": "blocked", "domain": "example.com"})]);
    }

    #[test]
    fn normalize_moves_content_under_result_or_error() {
        assert_eq!(normalize(&json!({"tool_use_id": "x", "content": [1]})), json!({"result": {"content": [1]}}));
        assert_eq!(normalize(&json!({"content": [1], "is_error": true})), json!({"error": {"content": [1]}}));
    }
}
