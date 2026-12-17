use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::debug;

const DATA: u64 = 0;
const HELLO: u64 = 1;
const HELLO_ACK: u64 = 2;
const FIN: u64 = 3;
const FIN_ACK: u64 = 4;
const VERSION: u64 = 2;
const FRAME_MAX: usize = 524_288;
const PING_EVERY: Duration = Duration::from_millis(30_000);
const FAILURES_KEPT: usize = 20;
const CLIENT_PROCESS: &str = "<non-linux>";
const NOT_CARRIED: &str = "this proxy carries only a fixed list of hosts and ports for this session; the one requested is not on it, and nothing was sent.";
const FEWER: &str = "Run fewer downloads or requests at once, or close idle connections, then retry.";

#[derive(Clone, Debug)]
pub(crate) struct Limits {
    pub open_timeout: Duration,
    pub open_max_attempts: u32,
    pub open_backoff_base_ms: u64,
    pub pending_bytes_cap: usize,
    pub pool_max: usize,
    pub pool_old_max: usize,
    pub pool_idle_ttl: Duration,
    pub pool_long_idle_max_age: Duration,
    pub pool_old_idle_ttl: Duration,
    pub pool_max_age: Duration,
    pub fin_grace: Duration,
    pub fin_grace_discard_bytes: usize,
    pub unproven_caller: Duration,
    pub unproven_callers_max: usize,
    pub max_client_connections: Option<usize>,
    pub request_head_timeout: Option<Duration>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            open_timeout: Duration::from_millis(10_000),
            open_max_attempts: 3,
            open_backoff_base_ms: 100,
            pending_bytes_cap: 33_554_432,
            pool_max: 8,
            pool_old_max: 4,
            pool_idle_ttl: Duration::from_millis(25_000),
            pool_long_idle_max_age: Duration::from_millis(60_000),
            pool_old_idle_ttl: Duration::from_millis(10_000),
            pool_max_age: Duration::from_millis(2_700_000),
            fin_grace: Duration::from_millis(10_000),
            fin_grace_discard_bytes: 1_048_576,
            unproven_caller: Duration::from_millis(10_000),
            unproven_callers_max: 256,
            max_client_connections: Some(8192),
            request_head_timeout: Some(Duration::from_millis(30_000)),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CarriesOnly {
    pub hosts: Vec<String>,
    pub ports: Vec<u16>,
}

pub(crate) type Status = Arc<dyn Fn() -> Map<String, Value> + Send + Sync>;

pub(crate) struct Config {
    pub ws_url: String,
    pub session_id: String,
    pub token: Arc<dyn Fn() -> String + Send + Sync>,
    pub selective: Option<Vec<String>>,
    pub carries_only: Option<CarriesOnly>,
    pub caller_secret: Option<String>,
    pub may_send: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub status: Status,
    pub limits: Limits,
}

struct Ctx {
    config: Config,
    failures: Mutex<VecDeque<Value>>,
    startup_error: Mutex<Option<String>>,
    upstream_opened: AtomicBool,
    client_connections: AtomicUsize,
    client_connections_peak: AtomicUsize,
    client_connections_refused: AtomicUsize,
    request_head_timeouts: AtomicUsize,
    unproven_callers: AtomicUsize,
    tunnels: AtomicUsize,
    tunnels_peak: AtomicUsize,
    pool: Mutex<Vec<Pooled>>,
}

pub(crate) struct Relay {
    pub port: u16,
    stop: CancellationToken,
    ctx: Arc<Ctx>,
}

impl Relay {
    pub fn stop(&self) {
        self.stop.cancel();
        self.ctx.pool.lock().unwrap().clear();
    }

    pub fn run_startup_checks(&self) {
        let ctx = self.ctx.clone();
        if ctx.config.may_send.as_ref().is_some_and(|may| !may()) {
            return;
        }
        tokio::spawn(async move {
            let attempts = ctx.config.limits.open_max_attempts;
            let mut last = String::new();
            for attempt in 0..attempts {
                match tokio::time::timeout(ctx.config.limits.open_timeout, WsConn::open(&ctx.config.ws_url, &(ctx.config.token)())).await {
                    Ok(Ok(conn)) => {
                        conn.close().await;
                        debug("[agent-proxy] startup reachability probe: ok");
                        return;
                    }
                    Ok(Err(error)) => last = error,
                    Err(_) => last = "handshake timeout".into(),
                }
                if attempt + 1 < attempts {
                    tokio::time::sleep(Duration::from_millis((200u64 << attempt).min(2000))).await;
                }
            }
            if ctx.upstream_opened.load(Ordering::SeqCst) {
                debug(&format!("[agent-proxy] startup reachability probe failed ({last}) after a tunnel already opened; ignoring"));
                return;
            }
            let text = clean(&format!("hosted agent-proxy unreachable at startup: {last}. Tunneled CONNECTs get one dial attempt and return 502 if that fails, until one reaches upstream (which clears this). A dial refused as busy may wait, then return 429 or 503. Inference is force-tunneled, so a session without the hosted proxy is non-functional regardless. Check network egress to the CCR base URL."));
            debug(&format!("[agent-proxy] {text}"));
            *ctx.startup_error.lock().unwrap() = Some(text);
        });
    }
}

pub(crate) async fn start(config: Config, held: Option<std::net::TcpListener>) -> std::io::Result<Relay> {
    let listener = match held {
        Some(held) => {
            let port = held.local_addr()?.port();
            drop(held);
            match std::net::TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => listener,
                Err(error) => {
                    debug(&format!("[agent-proxy] held port lost: {error}"));
                    std::net::TcpListener::bind(("127.0.0.1", 0))?
                }
            }
        }
        None => std::net::TcpListener::bind(("127.0.0.1", 0))?,
    };
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let ctx = Arc::new(Ctx {
        config,
        failures: Mutex::new(VecDeque::new()),
        startup_error: Mutex::new(None),
        upstream_opened: AtomicBool::new(false),
        client_connections: AtomicUsize::new(0),
        client_connections_peak: AtomicUsize::new(0),
        client_connections_refused: AtomicUsize::new(0),
        request_head_timeouts: AtomicUsize::new(0),
        unproven_callers: AtomicUsize::new(0),
        tunnels: AtomicUsize::new(0),
        tunnels_peak: AtomicUsize::new(0),
        pool: Mutex::new(Vec::new()),
    });
    let stop = CancellationToken::new();
    let (accept_ctx, accept_stop) = (ctx.clone(), stop.clone());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    std::thread::Builder::new().name("agent-proxy-relay".into()).spawn(move || {
        let local = tokio::task::LocalSet::new();
        local.block_on(&runtime, async move {
            let Ok(listener) = TcpListener::from_std(listener) else { return };
            loop {
                tokio::select! {
                    _ = accept_stop.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((socket, _)) = accepted else { continue };
                        let _ = socket.set_nodelay(true);
                        tokio::task::spawn_local(client(accept_ctx.clone(), socket, accept_stop.clone()));
                    }
                }
            }
        });
    })?;
    debug(&format!("[agent-proxy] relay listening on 127.0.0.1:{port}"));
    Ok(Relay { port, stop, ctx })
}

fn without_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        let at = word.rfind('@').map_or(0, |at| at + 1);
        out.push_str(&word[at..]);
        word.clear();
    };
    for c in text.chars() {
        if c.is_whitespace() {
            flush(&mut word, &mut out);
            out.push(c);
        } else {
            word.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

fn clean(text: &str) -> String {
    text.chars().map(|c| if (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)) { '?' } else { c }).collect()
}

impl Ctx {
    fn fail(&self, kind: &str, detail: &str, host: Option<&str>, status: Option<u16>) {
        let mut entry = Map::new();
        entry.insert("ts".into(), json!(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()));
        entry.insert("kind".into(), json!(kind));
        entry.insert("detail".into(), json!(clean(&without_userinfo(detail))));
        if let Some(host) = host.filter(|host| !host.is_empty()) {
            entry.insert("host".into(), json!(clean(&without_userinfo(host))));
        }
        if let Some(status) = status {
            entry.insert("httpStatus".into(), json!(status));
        }
        let mut failures = self.failures.lock().unwrap();
        failures.push_back(Value::Object(entry));
        if failures.len() > FAILURES_KEPT {
            failures.pop_front();
        }
    }

    fn fail_once(&self, kind: &str, detail: &str, extra: &str) {
        if self.config.caller_secret.is_none() {
            self.fail(kind, &format!("{detail}{extra}"), None, None);
        } else if !self.failures.lock().unwrap().iter().any(|f| f["kind"] == kind) {
            self.fail(kind, detail, None, None);
        }
    }

    fn may_send(&self) -> bool {
        self.config.may_send.as_ref().is_none_or(|may| may())
    }

    fn status(&self) -> Value {
        let mut out = (self.config.status)();
        let limits = &self.config.limits;
        let startup = self.startup_error.lock().unwrap().clone();
        if let Some(startup) = startup {
            out.insert("startupError".into(), json!(startup));
        }
        let failures: Vec<Value> = self.failures.lock().unwrap().iter().cloned().collect();
        let pooled = self.pool.lock().unwrap().len();
        let open = self.tunnels.load(Ordering::SeqCst) + pooled;
        for (key, value) in [
            ("recentRelayFailures", json!(failures)),
            ("downloadQueuedBytes", json!(0)),
            ("downloadQueuedPeakBytes", json!(0)),
            ("downloadReceivePauseSupported", json!(true)),
            ("downloadReceiveGateEnabled", json!(true)),
            ("uploadPausedClients", json!(0)),
            ("uploadPauses", json!(0)),
            ("uploadPauseSupported", json!(true)),
            ("uploadGateEnabled", json!(true)),
            ("maxClientConnections", json!(limits.max_client_connections)),
            ("clientConnections", json!(self.client_connections.load(Ordering::SeqCst))),
            ("clientConnectionsPeak", json!(self.client_connections_peak.load(Ordering::SeqCst))),
            ("clientConnectionsRefused", json!(self.client_connections_refused.load(Ordering::SeqCst))),
            ("requestHeadTimeoutMs", json!(limits.request_head_timeout.map(|d| d.as_millis() as u64))),
            ("requestHeadTimeouts", json!(self.request_head_timeouts.load(Ordering::SeqCst))),
            ("poolIdleTtlMs", json!(limits.pool_idle_ttl.as_millis() as u64)),
            ("poolMax", json!(limits.pool_max)),
            ("bufferedAmountTrusted", json!(true)),
            ("maxBusyTunnels", Value::Null),
            ("maxOpenTunnels", Value::Null),
            ("busyTunnels", Value::Null),
            ("busyTunnelsKeptForClaudeCode", Value::Null),
            ("openTunnels", json!(open)),
            ("openTunnelsPeak", json!(self.tunnels_peak.load(Ordering::SeqCst).max(open))),
            ("connectsWaitingForTunnel", json!(0)),
        ] {
            out.insert(key.into(), value);
        }
        Value::Object(out)
    }
}

async fn answer(sock: &mut TcpStream, code: u16, reason: &str, kind: &str, body: &str, retry_after: Option<u32>) {
    let retry = retry_after.map(|s| format!("Retry-After: {s}\r\n")).unwrap_or_default();
    let text = format!("HTTP/1.1 {code} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{retry}Connection: close\r\n\r\n{body}", body.len());
    let _ = sock.write_all(text.as_bytes()).await;
    let _ = sock.shutdown().await;
}

async fn refuse(sock: &mut TcpStream, code: u16, reason: &str, text: &str, retry_after: Option<u32>) {
    answer(sock, code, reason, "text/plain; charset=utf-8", &format!("agent-proxy relay: {text}\n"), retry_after).await;
}

fn destroy(sock: TcpStream) {
    reset_on_drop(&sock);
    drop(sock);
}

#[allow(deprecated)]
fn reset_on_drop(sock: &TcpStream) {
    let _ = sock.set_linger(Some(Duration::ZERO));
}

struct Held<'a>(&'a AtomicUsize);
impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) fn host_key(host: &str) -> String {
    if let Some(rest) = host.strip_prefix("*.") {
        return format!("*.{}", host_key(rest));
    }
    let lower = host.replace(['\u{3002}', '\u{ff0e}', '\u{ff61}'], ".").to_lowercase();
    let trimmed = lower.trim_end_matches('.').to_string();
    crate::sandbox::network::canonical_host(&trimmed).map(|h| h.trim_end_matches('.').to_string()).filter(|h| !h.is_empty()).unwrap_or(trimmed)
}

pub(crate) fn on_list(host: &str, list: &[String]) -> bool {
    let host = host_key(host);
    list.iter().any(|entry| {
        let entry = host_key(entry);
        if entry.is_empty() {
            return false;
        }
        if entry == "*" {
            return true;
        }
        if let Some(domain) = entry.strip_prefix('*').filter(|_| entry.starts_with("*.")) {
            return host.ends_with(domain);
        }
        if !entry.contains('*') {
            return host == entry;
        }
        let pattern = entry.split('*').map(regex::escape).collect::<Vec<_>>().join("[^.]+");
        regex::Regex::new(&format!("^{pattern}$")).is_ok_and(|re| re.is_match(&host))
    })
}

fn address_class(host: &str) -> Option<&'static str> {
    let bytes = crate::gateway_signin::networks::bytes(host)?;
    let mapped = bytes.len() == 16 && bytes[..12].iter().enumerate().all(|(at, b)| *b == if at < 10 { 0 } else { 255 });
    let bytes = if mapped { bytes[12..].to_vec() } else { bytes };
    if bytes.len() == 16 {
        let (a, b) = (bytes[0], bytes[1]);
        if a == 252 || a == 253 {
            return Some("unique_local");
        }
        if a == 254 && (128..=191).contains(&b) {
            return Some("link_local");
        }
        if bytes[..15].iter().any(|b| *b != 0) {
            return None;
        }
        return match bytes[15] {
            0 => Some("unspecified"),
            1 => Some("loopback"),
            _ => None,
        };
    }
    let (a, b) = (bytes[0], bytes[1]);
    match a {
        0 => Some("this_network"),
        10 => Some("private"),
        100 if (64..=127).contains(&b) => Some("carrier_nat"),
        127 => Some("loopback"),
        169 if b == 254 => Some("link_local"),
        172 if (16..=31).contains(&b) => Some("private"),
        192 if b == 168 => Some("private"),
        _ => None,
    }
}

fn blocked_address(host: &str) -> Option<&'static str> {
    match address_class(host) {
        Some("this_network") => return Some("unspecified"),
        Some(class @ ("loopback" | "link_local")) => return Some(class),
        _ => {}
    }
    match host {
        "100.100.100.200" => Some("metadata_alibaba"),
        "168.63.129.16" => Some("metadata_azure"),
        "192.0.0.192" => Some("metadata_reserved"),
        _ => None,
    }
}

fn blocked_host(host: &str) -> Option<&'static str> {
    let host = host_key(host);
    if host.is_empty() {
        return Some("empty_host");
    }
    if matches!(host.as_str(), "localhost" | "ip6-localhost" | "ip6-loopback" | "metadata.google.internal" | "instance-data" | "instance-data.ec2.internal") || host.ends_with(".localhost") {
        return Some("blocked_hostname");
    }
    if host.contains('[') || host.contains(':') {
        return Some("ipv6_literal");
    }
    if crate::gateway_signin::networks::bytes(&host).is_none() {
        let numeric = host.split('.').count() <= 4 && host.split('.').all(|p| !p.is_empty() && (p.bytes().all(|b| b.is_ascii_digit()) || p.starts_with("0x")));
        return numeric.then_some("noncanonical_ipv4");
    }
    blocked_address(&host)
}

fn blocked_peer(address: &std::net::IpAddr) -> Option<&'static str> {
    match address {
        std::net::IpAddr::V4(v4) => blocked_address(&v4.to_string()),
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return blocked_address(&v4.to_string());
            }
            let octets = v6.octets();
            if octets[..15].iter().all(|b| *b == 0) && octets[15] == 1 {
                return Some("loopback");
            }
            if octets[0] & 224 == 32 {
                return None;
            }
            Some(address_class(&v6.to_string()).unwrap_or("v6_non_global"))
        }
    }
}

enum Route {
    Refuse,
    Tunnel,
    Direct,
}

fn route(ctx: &Ctx, host: &str) -> Route {
    let key = host_key(host);
    if let Some(only) = &ctx.config.carries_only {
        if !only.hosts.contains(&key) {
            return Route::Refuse;
        }
    }
    let private = address_class(&key).is_some_and(|c| c == "private" || c == "carrier_nat");
    let control = key.chars().any(|c| (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)));
    let v4 = key.parse::<std::net::Ipv4Addr>().is_ok();
    if control || v4 && !private || ctx.config.selective.as_ref().is_none_or(|list| on_list(&key, list)) {
        Route::Tunnel
    } else {
        Route::Direct
    }
}

async fn client(ctx: Arc<Ctx>, mut sock: TcpStream, stop: CancellationToken) {
    let limits = ctx.config.limits.clone();
    let open = ctx.client_connections.load(Ordering::SeqCst);
    if limits.max_client_connections.is_some_and(|max| open >= max) {
        ctx.client_connections_refused.fetch_add(1, Ordering::SeqCst);
        let text = format!("this proxy already has {open} connections open, the most it allows, so it refused this one. Run fewer downloads or requests at once, or stop a program that leaves connections open, then retry.");
        debug(&format!("[agent-proxy] refused a client connection: {open} already open, the most allowed (maxClientConnections)"));
        refuse(&mut sock, 429, "Too Many Requests", &text, Some(5)).await;
        ctx.fail("too_many_connections", &text, None, None);
        return;
    }
    let now = ctx.client_connections.fetch_add(1, Ordering::SeqCst) + 1;
    ctx.client_connections_peak.fetch_max(now, Ordering::SeqCst);
    let _place = Held(&ctx.client_connections);
    let mut unproven = None;
    if ctx.config.caller_secret.is_some() {
        if ctx.unproven_callers.load(Ordering::SeqCst) >= limits.unproven_callers_max {
            destroy(sock);
            ctx.fail_once("unproven_callers_full", "too many connected callers had not presented the secret", "");
            return;
        }
        ctx.unproven_callers.fetch_add(1, Ordering::SeqCst);
        unproven = Some(Held(&ctx.unproven_callers));
    }
    let opened = Instant::now();
    let head_deadline = limits.request_head_timeout.map(|t| opened + t);
    let proof_deadline = unproven.as_ref().map(|_| opened + limits.unproven_caller);
    let mut buf: Vec<u8> = Vec::new();
    let end = loop {
        if buf.first() == Some(&22) {
            debug("[agent-proxy] client sent TLS to the relay port (HTTPS_PROXY must be an http:// URL)");
            ctx.fail_once("tls_to_relay", "client opened TLS to the relay port; HTTPS_PROXY must be an http:// URL pointing at this port", "");
            let _ = sock.shutdown().await;
            return;
        }
        let at = buf.windows(4).position(|w| w == b"\r\n\r\n");
        if at.unwrap_or(buf.len()) > 8192 {
            refuse(&mut sock, 400, "Bad Request", "request headers exceeded 8 KiB before the end of the CONNECT request", None).await;
            ctx.fail_once("header_too_long", "headers exceeded 8 KiB", "");
            return;
        }
        if let Some(at) = at {
            break at;
        }
        let deadline = [head_deadline, proof_deadline].into_iter().flatten().min();
        let mut chunk = [0u8; 8192];
        let read = async {
            match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline.into(), sock.read(&mut chunk)).await.ok(),
                None => Some(sock.read(&mut chunk).await),
            }
        };
        let read = tokio::select! {
            _ = stop.cancelled() => return,
            read = read => read,
        };
        match read {
            Some(Ok(0)) | Some(Err(_)) => return,
            Some(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
            None if proof_deadline.is_some_and(|p| Instant::now() >= p) => {
                destroy(sock);
                ctx.fail_once("unproven_caller_late", "a connected caller did not present the secret in time", "");
                return;
            }
            None => {
                let secs = limits.request_head_timeout.map_or(0, |t| t.as_secs());
                ctx.request_head_timeouts.fetch_add(1, Ordering::SeqCst);
                debug(&format!("[agent-proxy] closed a client connection that sent no complete request within {secs} s"));
                refuse(&mut sock, 408, "Request Timeout", &format!("no complete CONNECT request arrived within {secs} s after this connection opened, so the proxy closed it. Open a new connection to retry."), None).await;
                ctx.fail("request_head_timeout", &format!("no complete request within {secs} s ({} bytes received)", buf.len()), None, None);
                return;
            }
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let line = head.split("\r\n").next().unwrap_or_default().to_string();
    let connect = regex::Regex::new(r"(?i)^CONNECT\s+(\S+)\s+HTTP/1\.[01]$").expect("pattern");
    let Some(authority) = connect.captures(&line).map(|c| c[1].to_string()) else {
        if regex::Regex::new(r"(?i)^GET\s+/__agentproxy/status(\?\S*)?\s+HTTP/1\.[01]$").expect("pattern").is_match(&line) {
            let body = serde_json::to_string_pretty(&ctx.status()).unwrap_or_default() + "\n";
            answer(&mut sock, 200, "OK", "application/json", &body, None).await;
            return;
        }
        refuse(&mut sock, 405, "Method Not Allowed", "this proxy only accepts HTTPS CONNECT tunnels. Plain-HTTP/absolute-form requests are not supported \u{2014} common causes are axios releases before 1.16.1 (broken HTTPS proxy handling) or a tool configured with HTTP_PROXY pointing at this relay.", None).await;
        let mut words = line.split_whitespace();
        let (method, target) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
        let shown = match reqwest::Url::parse(target) {
            Ok(url) if url.host_str().is_some() => format!("{method} {}//{}{}", url.scheme().to_string() + ":", url.host_str().unwrap_or_default(), url.port().map(|p| format!(":{p}")).unwrap_or_default()),
            _ => method.to_string(),
        };
        let shown: String = without_userinfo(&shown).chars().take(120).collect();
        ctx.fail_once("not_connect", "non-CONNECT request", &format!(": {shown}"));
        return;
    };
    if let Some(secret) = &ctx.config.caller_secret {
        if !super::secret_proves(&head, secret) {
            let text = "agent-proxy relay: this port serves only the session that started it, and this request did not present that session's secret.\n";
            let reply = format!(
                "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"agent-proxy relay\"\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
            let _ = sock.write_all(reply.as_bytes()).await;
            let _ = sock.shutdown().await;
            ctx.fail_once("caller_secret_missing", "a CONNECT did not present this session's secret", "");
            return;
        }
    }
    drop(unproven);
    let pending = buf[end + 4..].to_vec();
    let mut connect_line = line;
    if ctx.config.carries_only.is_some() || ctx.config.selective.is_some() {
        let colon = authority.rfind(':').filter(|at| *at > 0);
        let name = colon.map_or(authority.as_str(), |at| &authority[..at]);
        let host = host_key(name.trim_start_matches('[').trim_end_matches(']'));
        let port_text = colon.map_or("443", |at| &authority[at + 1..]);
        let port = port_text.parse::<u32>().ok().filter(|_| port_text.len() <= 5 && port_text.bytes().all(|b| b.is_ascii_digit()));
        if let Some(only) = &ctx.config.carries_only {
            let Some(port) = port.filter(|p| (1..=65535).contains(p)) else {
                refuse(&mut sock, 400, "Bad Request", "invalid CONNECT port", None).await;
                ctx.fail("bad_connect_port", "invalid CONNECT port", Some(&authority), None);
                return;
            };
            if !only.ports.contains(&(port as u16)) {
                return not_carried(&ctx, &mut sock, &authority).await;
            }
        }
        match route(&ctx, &host) {
            Route::Refuse => return not_carried(&ctx, &mut sock, &authority).await,
            Route::Direct => return direct(&ctx, sock, &authority, &host, port.unwrap_or(0), pending).await,
            Route::Tunnel => {
                if host.chars().any(|c| (c as u32) < 0x20) {
                    ctx.fail("selective_invalid_host", "control byte in CONNECT host", Some(&host), None);
                }
                if ctx.config.carries_only.is_some() {
                    let shown = if host.contains(':') { format!("[{host}]") } else { host.clone() };
                    connect_line = format!("CONNECT {shown}:{} HTTP/1.1", port.unwrap_or(443));
                }
            }
        }
    }
    let now = ctx.tunnels.fetch_add(1, Ordering::SeqCst) + 1 + ctx.pool.lock().unwrap().len();
    ctx.tunnels_peak.fetch_max(now, Ordering::SeqCst);
    let _tunnel = Held(&ctx.tunnels);
    tunnel(&ctx, sock, &authority, connect_line, pending).await;
}

async fn not_carried(ctx: &Ctx, sock: &mut TcpStream, authority: &str) {
    refuse(sock, 403, "Forbidden", NOT_CARRIED, None).await;
    ctx.fail("host_not_carried", "not a host and port that this proxy carries for this session", Some(authority), None);
}

async fn direct(ctx: &Ctx, mut sock: TcpStream, authority: &str, host: &str, port: u32, pending: Vec<u8>) {
    if let Some(why) = blocked_host(host) {
        refuse(&mut sock, 403, "Forbidden", &format!("agent-proxy selective relay: normal-networking refused {host} ({why})"), None).await;
        ctx.fail("direct_blocked", why, Some(authority), None);
        return;
    }
    if !(1..=65535).contains(&port) {
        refuse(&mut sock, 400, "Bad Request", "invalid CONNECT port", None).await;
        ctx.fail("bad_connect_port", "invalid CONNECT port", Some(authority), None);
        return;
    }
    let timeout = ctx.config.limits.open_timeout;
    let mut upstream = match tokio::time::timeout(timeout, TcpStream::connect((host, port as u16))).await {
        Err(_) => {
            refuse(&mut sock, 504, "Gateway Timeout", &format!("agent-proxy selective relay: direct dial to {host}:{port} timed out after {}ms", timeout.as_millis()), None).await;
            ctx.fail("direct_dial_timeout", &format!("{host}:{port}"), Some(authority), None);
            return;
        }
        Ok(Err(error)) => {
            refuse(&mut sock, 502, "Bad Gateway", &format!("normal-networking dial failed: {error}"), None).await;
            ctx.fail("direct_dial_failed", &error.to_string(), Some(authority), None);
            return;
        }
        Ok(Ok(upstream)) => upstream,
    };
    if let Some(why) = upstream.peer_addr().ok().and_then(|peer| blocked_peer(&peer.ip())) {
        refuse(&mut sock, 403, "Forbidden", &format!("agent-proxy selective relay: normal-networking refused {host} \u{2014} resolved to a blocked address ({why})"), None).await;
        ctx.fail("direct_peer_blocked", why, Some(authority), None);
        return;
    }
    if sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.is_err() || upstream.write_all(&pending).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut sock, &mut upstream).await;
}

pub(crate) fn data_frame(data: &[u8]) -> Vec<u8> {
    let mut out = vec![10];
    let mut n = data.len();
    while n > 127 {
        out.push((n & 127) as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
    out.extend_from_slice(data);
    out
}

pub(crate) fn control_frame(control: u64, version: u64) -> Vec<u8> {
    let mut out = vec![16, control as u8];
    if version != 0 {
        out.extend([24, version as u8]);
    }
    out
}

pub(crate) fn parse_frame(bytes: &[u8]) -> Option<(Vec<u8>, u64, u64)> {
    fn varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *bytes.get(*at)?;
            *at += 1;
            value |= u64::from(byte & 127) << shift;
            if byte & 128 == 0 {
                return Some(value);
            }
        }
        None
    }
    let (mut data, mut control, mut version) = (Vec::new(), DATA, 0);
    let mut at = 0;
    while at < bytes.len() {
        let key = varint(bytes, &mut at)?;
        let (field, wire) = (key >> 3, key & 7);
        match wire {
            0 => {
                let value = varint(bytes, &mut at)?;
                match field {
                    2 => control = value,
                    3 => version = value,
                    _ => {}
                }
            }
            1 => at = at.checked_add(8).filter(|end| *end <= bytes.len())?,
            2 => {
                let len = usize::try_from(varint(bytes, &mut at)?).ok()?;
                let end = at.checked_add(len).filter(|end| *end <= bytes.len())?;
                if field == 1 {
                    data = bytes[at..end].to_vec();
                }
                at = end;
            }
            5 => at = at.checked_add(4).filter(|end| *end <= bytes.len())?,
            _ => return None,
        }
    }
    Some((data, control, version))
}

struct Pooled {
    conn: WsConn,
    idle_since: Instant,
}

enum Lost {
    Error(String),
    Closed(u16, String),
}

enum Outcome {
    Redial(Vec<u8>),
    Done,
}

async fn tunnel(ctx: &Ctx, mut sock: TcpStream, authority: &str, connect_line: String, pending: Vec<u8>) {
    if !ctx.may_send() {
        return may_not_send(ctx, &mut sock, authority).await;
    }
    if let Some(kept) = take_pooled(ctx) {
        match drive(ctx, &mut sock, authority, kept, true, &connect_line, pending).await {
            Outcome::Done => return,
            Outcome::Redial(pending) => return fresh(ctx, sock, authority, &connect_line, pending).await,
        }
    }
    fresh(ctx, sock, authority, &connect_line, pending).await
}

async fn may_not_send(ctx: &Ctx, sock: &mut TcpStream, authority: &str) {
    refuse(sock, 403, "Forbidden", "this session may send nothing through this proxy now: its model provider is not Anthropic's own API, its nonessential traffic is disabled, or its settings restrict Claude's GitHub tools. Nothing was sent.", None).await;
    ctx.fail("session_may_not_send", "another model provider, nonessential traffic disabled, or GitHub tools restricted", Some(authority), None);
    ctx.pool.lock().unwrap().clear();
}

fn take_pooled(ctx: &Ctx) -> Option<WsConn> {
    let limits = &ctx.config.limits;
    let mut pool = ctx.pool.lock().unwrap();
    while let Some(kept) = pool.pop() {
        let age = kept.conn.opened_at.elapsed();
        let ttl = if age > limits.pool_long_idle_max_age { limits.pool_old_idle_ttl } else { limits.pool_idle_ttl };
        if kept.idle_since.elapsed() > ttl || age > limits.pool_max_age {
            continue;
        }
        return Some(kept.conn);
    }
    None
}

async fn fresh(ctx: &Ctx, mut sock: TcpStream, authority: &str, connect_line: &str, pending: Vec<u8>) {
    if !ctx.may_send() {
        return may_not_send(ctx, &mut sock, authority).await;
    }
    let probe_error = ctx.startup_error.lock().unwrap().clone();
    let attempts = if probe_error.is_some() { 1 } else { ctx.config.limits.open_max_attempts };
    let mut tried = 0;
    let conn = loop {
        let opened = tokio::time::timeout(ctx.config.limits.open_timeout, WsConn::open(&ctx.config.ws_url, &(ctx.config.token)())).await;
        let error = match opened {
            Ok(Ok(conn)) => break conn,
            Ok(Err(error)) => error,
            Err(_) => {
                debug("[agent-proxy] ws open timeout");
                "handshake timeout".to_string()
            }
        };
        tried += 1;
        if tried < attempts {
            let wait = ctx.config.limits.open_backoff_base_ms << (tried - 1);
            debug(&format!("[agent-proxy] ws open failed ({error}); retry {tried}/{} in {wait}ms", attempts - 1));
            tokio::time::sleep(Duration::from_millis(wait)).await;
            continue;
        }
        debug(&format!("[agent-proxy] ws open failed ({error}); attempts exhausted"));
        let status = regex::Regex::new(r"(?:Expected 101 status code|Proxy connection failed): (\d{3})\b").expect("pattern").captures(&error).and_then(|c| c[1].parse::<u16>().ok());
        let noun = if tried == 1 { "attempt" } else { "attempts" };
        let short: String = error.chars().take(120).collect();
        let text = format!("could not open the WebSocket tunnel to the CCR agent-proxy ({short}) after {tried} {noun}");
        let text = match probe_error {
            Some(probe) => format!("{text}. Also: {probe}"),
            None => text,
        };
        refuse(&mut sock, 502, "Bad Gateway", &text, None).await;
        ctx.fail("ws_open_failed", &format!("tunnel open failed after {tried} {noun}: {short}"), Some(authority), status);
        return;
    };
    *ctx.startup_error.lock().unwrap() = None;
    ctx.upstream_opened.store(true, Ordering::SeqCst);
    if conn.send(&control_frame(HELLO, VERSION)).await.is_err() {
        refuse(&mut sock, 502, "Bad Gateway", "the WebSocket tunnel to the CCR agent-proxy closed before a response was received", None).await;
        ctx.fail("ws_error", "tunnel closed before response", Some(authority), None);
        return;
    }
    let _ = drive(ctx, &mut sock, authority, conn, false, connect_line, pending).await;
}

async fn drive(ctx: &Ctx, sock: &mut TcpStream, authority: &str, conn: WsConn, pooled: bool, connect_line: &str, pending: Vec<u8>) -> Outcome {
    let limits = &ctx.config.limits;
    let token = (ctx.config.token)();
    let proof = base64::engine::general_purpose::STANDARD.encode(format!("{}:{token}", ctx.config.session_id));
    let head = format!("{connect_line}\r\nProxy-Authorization: Basic {proof}\r\nX-Agent-Proxy-Client-Process: {CLIENT_PROCESS}\r\n\r\n");
    let mut sent = conn.send(&data_frame(head.as_bytes())).await.is_ok();
    for chunk in pending.chunks(FRAME_MAX) {
        sent = sent && conn.send(&data_frame(chunk)).await.is_ok();
    }
    let mut conn = conn;
    let mut v2 = pooled;
    let mut redial = pooled.then(|| pending.clone());
    // `helloAckDeadline` on a fresh tunnel, `pooledDeadline` on a kept one.
    let mut deadline = Some(tokio::time::Instant::now() + limits.open_timeout);
    let mut fin_deadline: Option<tokio::time::Instant> = None;
    let (mut established, mut rejected, mut local_closed) = (false, false, false);
    let (mut uploaded, mut downloaded, mut discarded) = (0usize, 0usize, 0usize);
    let started = Instant::now();
    let mut chunk = vec![0u8; 65536];
    let lost = if !sent {
        Lost::Error("send failed".into())
    } else {
        loop {
            let timer = deadline.or(fin_deadline);
            tokio::select! {
                read = sock.read(&mut chunk), if !local_closed => match read {
                    Ok(n) if n > 0 => {
                        redial = None;
                        uploaded += n;
                        for part in chunk[..n].chunks(FRAME_MAX) {
                            if conn.send(&data_frame(part)).await.is_err() {
                                break;
                            }
                        }
                    }
                    _ => {
                        if v2 && established {
                            local_closed = true;
                            redial = None;
                            deadline = None;
                            fin_deadline = Some(tokio::time::Instant::now() + limits.fin_grace);
                        } else {
                            conn.close().await;
                            return Outcome::Done;
                        }
                    }
                },
                message = conn.next() => match message {
                    Ok(bytes) => {
                        let Some((data, control, version)) = parse_frame(&bytes) else { continue };
                        if control == HELLO_ACK {
                            if !v2 {
                                if version != VERSION {
                                    return v2_failed(ctx, sock, authority, conn, &format!("server acknowledged protocol version {version}, expected {VERSION}")).await;
                                }
                                v2 = true;
                                if !pooled {
                                    deadline = None;
                                }
                                debug("[agent-proxy] tunnel protocol v2 negotiated");
                            }
                            continue;
                        }
                        if control != DATA {
                            if v2 && control == FIN {
                                let _ = conn.send(&control_frame(FIN_ACK, 0)).await;
                                if !local_closed {
                                    let _ = sock.shutdown().await;
                                }
                                keep(ctx, conn, established);
                                return Outcome::Done;
                            }
                            continue;
                        }
                        if data.is_empty() {
                            continue;
                        }
                        if !v2 {
                            return v2_failed(ctx, sock, authority, conn, "server sent data before HELLO_ACK").await;
                        }
                        if local_closed {
                            discarded += data.len();
                            if discarded > limits.fin_grace_discard_bytes {
                                conn.terminate();
                                return Outcome::Done;
                            }
                            continue;
                        }
                        if !established {
                            established = true;
                            redial = None;
                            if pooled {
                                deadline = None;
                            }
                            let start = String::from_utf8_lossy(&data[..data.len().min(16)]).into_owned();
                            if let Some(code) = regex::Regex::new(r"^HTTP/1\.[01] ([45]\d\d)").expect("pattern").captures(&start).map(|c| c[1].to_string()) {
                                rejected = true;
                                let unreachable = code == "502";
                                let detail = format!(
                                    "gateway answered {code} to CONNECT ({})",
                                    if unreachable { "host allowed, but the gateway could not connect to it" } else { "policy denial or other refusal" }
                                );
                                ctx.fail(if unreachable { "connect_unreachable" } else { "connect_rejected" }, &detail, Some(authority), code.parse().ok());
                            }
                        }
                        downloaded += data.len();
                        if sock.write_all(&data).await.is_err() {
                            local_closed = true;
                            fin_deadline = Some(tokio::time::Instant::now() + limits.fin_grace);
                        }
                    }
                    Err(lost) => break lost,
                },
                _ = async { match timer { Some(t) => tokio::time::sleep_until(t).await, None => std::future::pending().await } } => {
                    if local_closed {
                        if discarded > 0 {
                            conn.terminate();
                        } else {
                            conn.close().await;
                        }
                        return Outcome::Done;
                    }
                    if !pooled {
                        return v2_failed(ctx, sock, authority, conn, &format!("no HELLO_ACK within {}ms", limits.open_timeout.as_millis())).await;
                    }
                    conn.close().await;
                    if let Some(pending) = redial.take() {
                        debug("[agent-proxy] pooled ws failed before response (pooled ws unresponsive); falling through to fresh dial");
                        return Outcome::Redial(pending);
                    }
                    refuse(sock, 502, "Bad Gateway", "the pooled tunnel to the CCR agent-proxy became unresponsive before a response was received", None).await;
                    ctx.fail("ws_error", "pooled tunnel unresponsive before first response", Some(authority), None);
                    return Outcome::Done;
                }
            }
        }
    };
    let what = match &lost {
        Lost::Error(message) => format!("ws error: {message}"),
        Lost::Closed(..) => "closed before response".into(),
    };
    if let Lost::Error(message) = &lost {
        debug(&format!("[agent-proxy] ws error: {message}"));
    }
    if !established {
        if let Some(pending) = redial.take() {
            debug(&format!("[agent-proxy] pooled ws failed before response ({what}); falling through to fresh dial"));
            return Outcome::Redial(pending);
        }
    }
    if local_closed {
        return Outcome::Done;
    }
    if !established {
        let (text, detail) = match &lost {
            Lost::Error(message) => {
                let short: String = message.chars().take(120).collect();
                (format!("the WebSocket tunnel to the CCR agent-proxy reported an error ({short})"), format!("tunnel error before response: {short}"))
            }
            Lost::Closed(..) => ("the WebSocket tunnel to the CCR agent-proxy closed before a response was received".into(), "tunnel closed before response".into()),
        };
        refuse(sock, 502, "Bad Gateway", &text, None).await;
        ctx.fail("ws_error", &detail, Some(authority), None);
        return Outcome::Done;
    }
    if !rejected {
        let cut = |text: &str| -> String { text.chars().take(120).collect() };
        let why = match &lost {
            Lost::Error(message) => format!("tunnel error: {}", cut(message)),
            Lost::Closed(code, reason) if reason.is_empty() => format!("tunnel closed (code {code})"),
            Lost::Closed(code, reason) => format!("tunnel closed (code {code}, {})", cut(reason)),
        };
        let secs = started.elapsed().as_secs_f64().round();
        ctx.fail("ws_closed_mid_exchange", &format!("{why} after {secs}s; {uploaded} B sent, {downloaded} B received, client reading, 0 B still queued in the relay"), Some(authority), None);
    }
    reset_on_drop(sock);
    let _ = sock.shutdown().await;
    Outcome::Done
}

async fn v2_failed(ctx: &Ctx, sock: &mut TcpStream, authority: &str, conn: WsConn, why: &str) -> Outcome {
    debug(&format!("[agent-proxy] tunnel protocol v2 negotiation failed: {why}"));
    refuse(sock, 502, "Bad Gateway", &format!("requires tunnel protocol v2; the server did not acknowledge the negotiation ({why}) \u{2014} server too old or connection broken"), None).await;
    ctx.fail("v2_not_acked", &format!("tunnel protocol v2 not acknowledged: {why}"), Some(authority), None);
    conn.close().await;
    Outcome::Done
}

fn keep(ctx: &Ctx, conn: WsConn, established: bool) {
    let limits = &ctx.config.limits;
    let age = conn.opened_at.elapsed();
    if !established || age > limits.pool_max_age {
        tokio::spawn(async move { conn.close().await });
        return;
    }
    let mut pool = ctx.pool.lock().unwrap();
    if pool.len() >= limits.pool_max || pool.len() >= limits.pool_old_max && age > limits.pool_long_idle_max_age {
        drop(pool);
        tokio::spawn(async move { conn.close().await });
        return;
    }
    pool.push(Pooled { conn, idle_since: Instant::now() });
}

use crate::ws::Io;

struct WsConn {
    reader: ReadHalf<Box<dyn Io>>,
    buffered: Vec<u8>,
    partial: Vec<u8>,
    writer: Arc<tokio::sync::Mutex<WriteHalf<Box<dyn Io>>>>,
    pinger: tokio::task::JoinHandle<()>,
    opened_at: Instant,
}

impl Drop for WsConn {
    fn drop(&mut self) {
        self.pinger.abort();
    }
}

fn mask_key() -> [u8; 4] {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 4];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    bytes
}

async fn write_frame(writer: &tokio::sync::Mutex<WriteHalf<Box<dyn Io>>>, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | opcode);
    match payload.len() {
        len if len < 126 => frame.push(0x80 | len as u8),
        len if len < 65536 => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    let mask = mask_key();
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().enumerate().map(|(at, byte)| byte ^ mask[at % 4]));
    writer.lock().await.write_all(&frame).await
}

impl WsConn {
    async fn open(url: &str, token: &str) -> Result<WsConn, String> {
        let (tls, rest) = match url.split_once("://") {
            Some(("wss", rest)) => (true, rest),
            Some(("ws", rest)) => (false, rest),
            _ => return Err(format!("unsupported WebSocket URL: {url}")),
        };
        let (authority, path) = rest.find('/').map_or((rest, "/"), |at| (&rest[..at], &rest[at..]));
        let (host, port) = match authority.rsplit_once(':').filter(|(h, _)| !h.ends_with('\\')) {
            Some((host, port)) if !host.contains(':') || host.ends_with(']') => (host.to_string(), port.parse::<u16>().map_err(|_| format!("bad port in {url}"))?),
            _ => (authority.to_string(), if tls { 443 } else { 80 }),
        };
        let bare = host.trim_start_matches('[').trim_end_matches(']').to_string();
        let proxy = crate::ws::proxy_for(&host, port, &|name| crate::runtime_env::var(name).ok());
        let mut io: Box<dyn Io> = crate::ws::open(&bare, port, proxy.as_ref()).await.map_err(|e| e.to_string())?;
        if tls {
            let config = crate::onboarding::aws_http::tls_config().map_err(|_| "TLS setup failed".to_string())?;
            let name = match bare.parse::<std::net::IpAddr>() {
                Ok(ip) => tokio_rustls::rustls::pki_types::ServerName::IpAddress(ip.into()),
                Err(_) => tokio_rustls::rustls::pki_types::ServerName::try_from(bare.clone()).map_err(|e| e.to_string())?,
            };
            io = Box::new(tokio_rustls::TlsConnector::from(config).connect(name, io).await.map_err(|e| e.to_string())?);
        }
        let key = base64::engine::general_purpose::STANDARD.encode(mask_key().repeat(4));
        let host_header = if port == if tls { 443 } else { 80 } { host.clone() } else { format!("{host}:{port}") };
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\nContent-Type: application/proto\r\nAuthorization: Bearer {token}\r\n\r\n"
        );
        io.write_all(request.as_bytes()).await.map_err(|e| e.to_string())?;
        let mut head = Vec::new();
        let mut chunk = [0u8; 2048];
        let end = loop {
            if let Some(at) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            if head.len() > 16 * 1024 {
                return Err("WebSocket upgrade response too large".into());
            }
            let n = io.read(&mut chunk).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("WebSocket connection closed during the upgrade".into());
            }
            head.extend_from_slice(&chunk[..n]);
        };
        let text = String::from_utf8_lossy(&head[..end]).into_owned();
        let status = text.split_whitespace().nth(1).unwrap_or("none").to_string();
        if status != "101" {
            return Err(format!("Expected 101 status code: {status}"));
        }
        let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
        let expected = base64::engine::general_purpose::STANDARD.encode(digest.as_ref());
        let accepted = text.split("\r\n").filter_map(|line| line.split_once(':')).any(|(name, value)| name.eq_ignore_ascii_case("sec-websocket-accept") && value.trim() == expected);
        if !accepted {
            return Err("Invalid Sec-WebSocket-Accept header".into());
        }
        let (reader, writer) = tokio::io::split(io);
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let ping_writer = writer.clone();
        let pinger = tokio::spawn(async move {
            loop {
                tokio::time::sleep(PING_EVERY).await;
                if write_frame(&ping_writer, 0x2, &data_frame(&[])).await.is_err() {
                    break;
                }
            }
        });
        Ok(WsConn { reader, buffered: head[end..].to_vec(), partial: Vec::new(), writer, pinger, opened_at: Instant::now() })
    }

    fn send<'a>(&self, payload: &'a [u8]) -> impl std::future::Future<Output = std::io::Result<()>> + Send + 'a {
        let writer = self.writer.clone();
        async move { write_frame(&writer, 0x2, payload).await }
    }

    fn frame(&mut self) -> Result<Option<(bool, u8, Vec<u8>)>, Lost> {
        let buf = &self.buffered;
        if buf.len() < 2 {
            return Ok(None);
        }
        let (fin, opcode, masked) = (buf[0] & 0x80 != 0, buf[0] & 0x0f, buf[1] & 0x80 != 0);
        let (mut len, mut at) = ((buf[1] & 0x7f) as usize, 2);
        if len == 126 {
            let Some(ext) = buf.get(2..4) else { return Ok(None) };
            len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
            at = 4;
        } else if len == 127 {
            let Some(ext) = buf.get(2..10) else { return Ok(None) };
            len = usize::try_from(u64::from_be_bytes(ext.try_into().unwrap_or([0xff; 8]))).unwrap_or(usize::MAX);
            at = 10;
        }
        if len > 64 << 20 {
            return Err(Lost::Error("WebSocket frame too large".into()));
        }
        let mask: Option<[u8; 4]> = if masked {
            let Some(key) = buf.get(at..at + 4) else { return Ok(None) };
            at += 4;
            Some([key[0], key[1], key[2], key[3]])
        } else {
            None
        };
        if buf.len() < at + len {
            return Ok(None);
        }
        let mut payload = buf[at..at + len].to_vec();
        if let Some(mask) = mask {
            for (i, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[i % 4];
            }
        }
        self.buffered.drain(..at + len);
        Ok(Some((fin, opcode, payload)))
    }

    async fn next(&mut self) -> Result<Vec<u8>, Lost> {
        let mut chunk = [0u8; 16384];
        loop {
            while let Some((fin, opcode, payload)) = self.frame()? {
                match opcode {
                    0x8 => {
                        let code = if payload.len() >= 2 { u16::from_be_bytes([payload[0], payload[1]]) } else { 1005 };
                        let reason = payload.get(2..).map(|r| String::from_utf8_lossy(r).into_owned()).unwrap_or_default();
                        return Err(Lost::Closed(code, reason));
                    }
                    0x9 => {
                        let writer = self.writer.clone();
                        tokio::spawn(async move { write_frame(&writer, 0xA, &payload).await });
                    }
                    0xA => {}
                    _ => {
                        self.partial.extend_from_slice(&payload);
                        if fin {
                            return Ok(std::mem::take(&mut self.partial));
                        }
                    }
                }
            }
            match self.reader.read(&mut chunk).await {
                Ok(0) => return Err(Lost::Closed(1006, String::new())),
                Ok(n) => self.buffered.extend_from_slice(&chunk[..n]),
                Err(error) => return Err(Lost::Error(error.to_string())),
            }
        }
    }

    async fn close(self) {
        let _ = write_frame(&self.writer, 0x8, &[]).await;
        let _ = self.writer.lock().await.shutdown().await;
    }

    fn terminate(self) {
        drop(self);
    }
}
