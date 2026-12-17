use serde_json::{json, Value};
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedSender;

use super::monitor::{emit_event_with, emit_task_end, human_duration, run_id, ws_task_id, FLUSH_WINDOW};
use super::{Runtime, TaskInfo, ToolOutput};

const MAX_MESSAGE: usize = 1_048_576;
const MAX_HEAD: usize = 16 * 1024;
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const BLOCKED: &str = "the address is in a private, link-local, or cloud-metadata range";
const RANGE: &str = "which is in a private, link-local, or cloud-metadata range";

pub(crate) fn ws_issues(ws: &Value) -> Vec<Value> {
    let mut issues = Vec::new();
    let Some(map) = ws.as_object() else {
        return issues;
    };
    match map.get("url") {
        None => issues.push(json!({
            "expected": "string",
            "code": "invalid_type",
            "path": ["ws", "url"],
            "message": "Invalid input: expected string, received undefined",
        })),
        Some(Value::String(url)) => {
            if url.chars().any(hidden_control) {
                issues.push(url_issue("url contains control characters that would be hidden in the approval dialog"));
            }
            if parse_url(url).is_none() {
                issues.push(url_issue("url must be a valid ASCII ws:// or wss:// URL with no userinfo or whitespace"));
            }
        }
        Some(other) => issues.push(json!({
            "expected": "string",
            "code": "invalid_type",
            "path": ["ws", "url"],
            "message": format!("Invalid input: expected string, received {}", super::js_type(other)),
        })),
    }
    match map.get("protocols") {
        None => {}
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                match item.as_str() {
                    Some(token) if is_token(token) => {}
                    Some(_) => issues.push(json!({
                        "origin": "string",
                        "code": "invalid_format",
                        "format": "regex",
                        "pattern": "/^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/",
                        "path": ["ws", "protocols", index],
                        "message": "protocol must be an RFC 6455 token",
                    })),
                    None => issues.push(json!({
                        "expected": "string",
                        "code": "invalid_type",
                        "path": ["ws", "protocols", index],
                        "message": format!("Invalid input: expected string, received {}", super::js_type(item)),
                    })),
                }
            }
            let mut seen = std::collections::HashSet::new();
            if !items.iter().all(|item| seen.insert(item.to_string())) {
                issues.push(json!({
                    "code": "custom",
                    "path": ["ws", "protocols"],
                    "message": "protocols must be unique",
                }));
            }
        }
        Some(other) => issues.push(json!({
            "expected": "array",
            "code": "invalid_type",
            "path": ["ws", "protocols"],
            "message": format!("Invalid input: expected array, received {}", super::js_type(other)),
        })),
    }
    issues
}

fn url_issue(message: &str) -> Value {
    json!({"code": "custom", "path": ["ws", "url"], "message": message})
}

fn hidden_control(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

fn is_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&b))
}

fn parse_url(raw: &str) -> Option<reqwest::Url> {
    if !raw.is_ascii() || raw.contains(['\t', '\n', '\r']) {
        return None;
    }
    let url = reqwest::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "ws" | "wss") || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    url.host_str()?;
    Some(url)
}

fn host_name(url: &reqwest::Url) -> String {
    url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_string()
}

pub(crate) fn blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 0
                || a == 10
                || (a == 100 && (64..128).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..32).contains(&b))
                || (a == 192 && b == 168)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return blocked(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            v6.is_unspecified() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

pub(crate) fn refusal(input: &Value) -> Option<(String, String)> {
    let raw = input.get("ws")?.get("url")?.as_str()?;
    if let Some(detail) = crate::policy_limits::denied_reason("allow_web_fetch", "Arbitrary-URL egress", "is", None) {
        return Some((format!("Monitor cannot open a WebSocket. {detail}"), "organization policy disables model-chosen URL egress".into()));
    }
    let url = parse_url(raw)?;
    let host = host_name(&url);
    if host.parse::<IpAddr>().is_ok_and(blocked) {
        return Some((format!("Monitor cannot open a WebSocket to {host}: {BLOCKED}."), "SSRF-blocked address range".into()));
    }
    let detail = crate::sandbox::Policy::session().network_refusal(&host, url.port_or_known_default().unwrap_or(80))?;
    Some((format!("Monitor cannot open a WebSocket to {host}: {detail}."), detail))
}

pub(crate) fn unresolved_host(host: &str, proxied: bool, proxy_resolves_hosts: bool) -> Result<(), String> {
    if !proxied || !proxy_resolves_hosts {
        return Err(format!("could not resolve {host}: getaddrinfo ENOTFOUND {host}"));
    }
    if crate::permissions::local_hosts::loopback_or_metadata(host)
        || host.strip_suffix('.').unwrap_or(host).split('.').any(str::is_empty)
    {
        return Err(format!(
            "{host} did not resolve here and is not left to the proxy: the name means loopback or cloud metadata, or has an empty label"
        ));
    }
    Ok(())
}

pub(crate) fn prompt(input: &Value) -> String {
    let ws = input.get("ws").cloned().unwrap_or(Value::Null);
    let url = ws.get("url").and_then(Value::as_str).unwrap_or_default();
    let protocols: Vec<String> = ws
        .get("protocols")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(|p| format!("\"{p}\"")).collect())
        .unwrap_or_default();
    if protocols.is_empty() {
        format!("Monitor will open a WebSocket to {url}")
    } else {
        format!("Monitor will open a WebSocket to {url} (subprotocols: {})", protocols.join(", "))
    }
}

pub async fn execute(
    rt: Arc<Runtime>,
    session_id: String,
    input: &Value,
    tool_use_id: &str,
    description: String,
    timeout_ms: u64,
    tx: UnboundedSender<crate::agent::AgentEvent>,
) -> ToolOutput {
    let ws = &input["ws"];
    if let Some((message, _)) = refusal(input) {
        return ToolOutput::err_bare(message);
    }
    let Some(url) = ws.get("url").and_then(Value::as_str).and_then(parse_url) else {
        return ToolOutput::err_bare("url must be a valid ASCII ws:// or wss:// URL with no userinfo or whitespace");
    };
    if url.fragment().is_some() {
        return ToolOutput::err_bare("The URL contains a fragment identifier");
    }
    let protocols: Vec<String> = ws
        .get("protocols")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let host = host_name(&url);
    let port = url.port_or_known_default().unwrap_or(80);
    let proxy = crate::ws::proxy_for(url.host_str().unwrap_or_default(), port, &|name| crate::runtime_env::var(name).ok());
    let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => match tokio::net::lookup_host((host.as_str(), port)).await {
            Ok(found) => found.collect(),
            Err(_) => Vec::new(),
        },
    };
    if addrs.is_empty() {
        match unresolved_host(&host, proxy.is_some(), crate::env_registry::env_bool("CLAUDE_CODE_PROXY_RESOLVES_HOSTS")) {
            Err(message) => return ToolOutput::err_bare(message),
            Ok(()) => crate::skills::debug_log_line(&format!(
                "[callWs] {host} did not resolve here (getaddrinfo ENOTFOUND {host}); left to the proxy"
            )),
        }
    }
    if let Some(bad) = addrs.iter().find(|addr| blocked(addr.ip())) {
        return ToolOutput::err_bare(format!("{host} resolves to {}, {RANGE}", bad.ip()));
    }

    let id = ws_task_id();
    let run_id = run_id();
    let dir = match rt.create_tasks_dir() {
        Ok(dir) => dir,
        Err(e) => return ToolOutput::err(format!("Could not create task directory: {e}")),
    };
    let dir = crate::platform::canonicalize(&dir).unwrap_or(dir);
    let output_path = dir.join(format!("{id}.output"));
    let file = match std::fs::File::create(&output_path) {
        Ok(f) => f,
        Err(e) => return ToolOutput::err(format!("Could not create output file: {e}")),
    };
    let running = rt.task_started(TaskInfo {
        task_id: id.clone(),
        run_id: run_id.clone(),
        description: description.clone(),
        task_type: "monitor_ws".into(),
        subagent_type: None,
    });
    let _ = tx.send(crate::agent::AgentEvent::BackgroundTasksChanged {
        tasks: running.iter().map(TaskInfo::json).collect(),
    });
    let _ = tx.send(crate::agent::AgentEvent::TaskStarted {
        task_id: id.clone(),
        run_id: run_id.clone(),
        tool_use_id: tool_use_id.to_string(),
        description: description.clone(),
        subagent_type: None,
        spawn_depth: None,
        parent_task_id: rt.agent_task_id().map(str::to_string),
        task_type: "monitor_ws".into(),
        prompt: None,
        forked: false,
        is_backgrounded: true,
    });

    let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
    let ends = super::monitor::ends_with_final_response(&rt);
    if ends {
        super::monitor_stop::end_with_owner(&id, rt.clone());
    }
    let stopped = super::monitor_stop::register(
        &id,
        super::monitor_stop::Running {
            source: super::monitor_stop::Source::Socket { close: close_tx },
            session_id: session_id.clone(),
            run_id: run_id.clone(),
            tool_use_id: tool_use_id.to_string(),
            output_path: output_path.clone(),
            description: description.clone(),
        },
    );
    let target = Target { url, host, addrs, protocols, proxy };
    let watch = Watch {
        rt,
        session_id,
        task_id: id.clone(),
        run_id,
        description,
        tool_use_id: tool_use_id.to_string(),
        output_path,
        timeout: Duration::from_millis(timeout_ms),
        stopped,
    };
    std::thread::spawn(move || watch.run(target, file, close_rx));

    let mut output = ToolOutput::ok(super::monitor::started_text(&id, timeout_ms, ends));
    let mut result = json!({"taskId": id, "timeoutMs": timeout_ms, "persistent": false});
    if ends {
        result["endsWithFinalResponse"] = json!(true);
    }
    output.result = Some(result);
    output
}

struct Target {
    url: reqwest::Url,
    host: String,
    addrs: Vec<SocketAddr>,
    protocols: Vec<String>,
    proxy: Option<reqwest::Url>,
}

struct Watch {
    rt: Arc<Runtime>,
    session_id: String,
    task_id: String,
    run_id: String,
    description: String,
    tool_use_id: String,
    output_path: PathBuf,
    timeout: Duration,
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

enum Item {
    Frame(String),
    Status(String),
    End,
}

impl Watch {
    fn run(self, target: Target, file: std::fs::File, stop_rx: tokio::sync::oneshot::Receiver<()>) {
        let (item_tx, item_rx) = mpsc::channel::<Item>();
        let is_stopped = || self.stopped.load(std::sync::atomic::Ordering::SeqCst);
        let reader = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                let _ = item_tx.send(Item::Status("[WebSocket error: could not start the socket runtime]".into()));
                let _ = item_tx.send(Item::Status("[WebSocket closed: 1006]".into()));
                let _ = item_tx.send(Item::End);
                return;
            };
            runtime.block_on(async move {
                tokio::select! {
                    _ = session(&target, &item_tx) => {}
                    _ = stop_rx => {}
                }
                let _ = item_tx.send(Item::End);
            });
        });

        let mut file = file;
        let started = Instant::now();
        let mut pending: Vec<String> = Vec::new();
        let mut delivered = 0usize;
        let flush = |pending: &mut Vec<String>, delivered: &mut usize| {
            if !pending.is_empty() && !is_stopped() {
                emit_event_with(&self.rt, &self.task_id, &self.description, &pending.join("\n"), None);
                *delivered += pending.len();
                pending.clear();
            }
        };
        // The reader ends once the close sender is dropped: by TaskStop, or
        // here when the watch takes its entry back.
        let expired = loop {
            if is_stopped() {
                break false;
            }
            let wait = self.timeout.saturating_sub(started.elapsed());
            if wait.is_zero() {
                break true;
            }
            match item_rx.recv_timeout(FLUSH_WINDOW.min(wait)) {
                Ok(Item::Frame(text)) => {
                    let _ = writeln!(file, "{text}");
                    pending.push(text);
                }
                Ok(Item::Status(line)) => {
                    let _ = writeln!(file, "{line}");
                    flush(&mut pending, &mut delivered);
                    if !is_stopped() {
                        emit_event_with(&self.rt, &self.task_id, &self.description, &line, None);
                    }
                }
                Ok(Item::End) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    flush(&mut pending, &mut delivered);
                    break false;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => flush(&mut pending, &mut delivered),
            }
        };
        let owned = super::monitor_stop::claim(&self.task_id).is_some();
        if !owned {
            let _ = file.flush();
            drop(file);
            let _ = reader.join();
            return;
        }
        if expired {
            let count = delivered + pending.len();
            let tail = if count == 0 {
                "Re-arm it if you still need the watch — and widen the filter if silence was unexpected."
            } else {
                "Re-arm it if you still need the watch."
            };
            let count_text = match count {
                0 => "no events delivered".to_string(),
                1 => "1 event delivered".to_string(),
                n => format!("{n} events delivered"),
            };
            let notice = format!(
                "[Monitor expired after {} with {count_text}. {tail}]",
                human_duration(self.timeout.as_millis() as u64)
            );
            let _ = writeln!(file, "{notice}");
            emit_event_with(&self.rt, &self.task_id, &self.description, &notice, None);
        }
        let _ = file.flush();
        drop(file);
        let _ = reader.join();
        emit_task_end(
            &self.rt,
            &self.session_id,
            &self.task_id,
            &self.run_id,
            &self.tool_use_id,
            &self.output_path,
            "killed",
            "stopped",
            &self.description,
        );
    }
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

async fn session(target: &Target, out: &mpsc::Sender<Item>) {
    let status = |line: String| {
        let _ = out.send(Item::Status(line));
    };
    let mut stream = match open(target).await {
        Ok(stream) => stream,
        Err(Failure::Rejected(code)) => {
            status(format!("[WebSocket upgrade rejected: HTTP {code}]"));
            status("[WebSocket closed: 1006]".into());
            return;
        }
        Err(Failure::Error(message)) => {
            status(format!("[WebSocket error: {message}]"));
            status("[WebSocket closed: 1006]".into());
            return;
        }
    };
    let (mut io, mut buffer) = (stream.io, std::mem::take(&mut stream.leftover));
    let mut message: Vec<u8> = Vec::new();
    let mut message_text: Option<bool> = None;
    loop {
        let frame = match read_frame(&mut io, &mut buffer, message.len()).await {
            Ok(frame) => frame,
            Err(FrameError::Eof) => {
                status("[WebSocket closed: 1006]".into());
                return;
            }
            Err(FrameError::TooBig(size)) => {
                status(format!("[Dropped {size}-byte frame (exceeds {MAX_MESSAGE}); closing]"));
                let _ = send(&mut io, 0x8, &1009u16.to_be_bytes()).await;
                return;
            }
            Err(FrameError::Protocol(message, code)) => {
                let _ = send(&mut io, 0x8, &code.to_be_bytes()).await;
                status(format!("[WebSocket error: {message}]"));
                status("[WebSocket closed: 1006]".into());
                return;
            }
        };
        match frame.opcode {
            0x9 => {
                if send(&mut io, 0xA, &frame.payload).await.is_err() {
                    status("[WebSocket closed: 1006]".into());
                    return;
                }
            }
            0xA => {}
            0x8 => {
                let line = match frame.payload.len() {
                    0 => "[WebSocket closed: 1005]".to_string(),
                    1 => {
                        status("[WebSocket error: Invalid WebSocket frame: invalid payload length 1]".into());
                        "[WebSocket closed: 1006]".to_string()
                    }
                    _ => {
                        let code = u16::from_be_bytes([frame.payload[0], frame.payload[1]]);
                        match std::str::from_utf8(&frame.payload[2..]) {
                            Ok("") => format!("[WebSocket closed: {code}]"),
                            Ok(reason) => format!("[WebSocket closed: {code} {reason}]"),
                            Err(_) => {
                                status("[WebSocket error: Invalid WebSocket frame: invalid UTF-8 sequence]".into());
                                "[WebSocket closed: 1006]".to_string()
                            }
                        }
                    }
                };
                let _ = send(&mut io, 0x8, &frame.payload).await;
                let _ = io.shutdown().await;
                status(line);
                return;
            }
            0x0 | 0x1 | 0x2 => {
                if frame.opcode == 0x0 {
                    if message_text.is_none() {
                        let _ = send(&mut io, 0x8, &1002u16.to_be_bytes()).await;
                        status("[WebSocket error: Invalid WebSocket frame: invalid opcode 0]".into());
                        status("[WebSocket closed: 1006]".into());
                        return;
                    }
                } else if message_text.is_some() {
                    let _ = send(&mut io, 0x8, &1002u16.to_be_bytes()).await;
                    status(format!("[WebSocket error: Invalid WebSocket frame: invalid opcode {}]", frame.opcode));
                    status("[WebSocket closed: 1006]".into());
                    return;
                } else {
                    message_text = Some(frame.opcode == 0x1);
                }
                message.extend_from_slice(&frame.payload);
                if !frame.fin {
                    continue;
                }
                let text = message_text.take() == Some(true);
                let payload = std::mem::take(&mut message);
                if text {
                    match String::from_utf8(payload) {
                        Ok(text) if text.is_empty() => {}
                        Ok(text) => {
                            let _ = out.send(Item::Frame(text));
                        }
                        Err(_) => {
                            let _ = send(&mut io, 0x8, &1007u16.to_be_bytes()).await;
                            status("[WebSocket error: Invalid WebSocket frame: invalid UTF-8 sequence]".into());
                            status("[WebSocket closed: 1006]".into());
                            return;
                        }
                    }
                } else {
                    let _ = out.send(Item::Frame(format!("[binary frame, {} bytes]", payload.len())));
                }
            }
            other => {
                let _ = send(&mut io, 0x8, &1002u16.to_be_bytes()).await;
                status(format!("[WebSocket error: Invalid WebSocket frame: invalid opcode {other}]"));
                status("[WebSocket closed: 1006]".into());
                return;
            }
        }
    }
}

enum Failure {
    Rejected(u16),
    Error(String),
}

struct Opened {
    io: Box<dyn Io>,
    leftover: Vec<u8>,
}

fn connect_error(error: &std::io::Error, addr: SocketAddr) -> String {
    use std::io::ErrorKind;
    let code = match error.kind() {
        ErrorKind::ConnectionRefused => "ECONNREFUSED",
        ErrorKind::ConnectionReset => "ECONNRESET",
        ErrorKind::TimedOut => "ETIMEDOUT",
        ErrorKind::HostUnreachable => "EHOSTUNREACH",
        ErrorKind::NetworkUnreachable => "ENETUNREACH",
        ErrorKind::PermissionDenied => "EPERM",
        _ => return format!("connect {error}"),
    };
    format!("connect {code} {}:{}", addr.ip(), addr.port())
}

async fn open(target: &Target) -> Result<Opened, Failure> {
    let tcp: Box<dyn Io> = match &target.proxy {
        Some(proxy) => {
            let port = target.url.port_or_known_default().unwrap_or(80);
            Box::new(crate::ws::open(&target.host, port, Some(proxy)).await.map_err(|error| Failure::Error(error.to_string()))?)
        }
        None => {
            let mut last = None;
            let mut tcp = None;
            for addr in &target.addrs {
                match tokio::net::TcpStream::connect(addr).await {
                    Ok(stream) => {
                        tcp = Some(stream);
                        break;
                    }
                    Err(error) => last = Some(connect_error(&error, *addr)),
                }
            }
            let Some(tcp) = tcp else {
                return Err(Failure::Error(last.unwrap_or_else(|| "connect failed".into())));
            };
            let _ = tcp.set_nodelay(true);
            Box::new(tcp)
        }
    };
    let mut io: Box<dyn Io> = if target.url.scheme() == "wss" {
        let config = crate::onboarding::aws_http::tls_config().map_err(|error| match error {
            crate::onboarding::aws_http::Error::Network(message) => Failure::Error(message),
            crate::onboarding::aws_http::Error::Timeout => Failure::Error("TLS setup timed out".into()),
        })?;
        let name = match target.host.parse::<IpAddr>() {
            Ok(ip) => tokio_rustls::rustls::pki_types::ServerName::IpAddress(ip.into()),
            Err(_) => tokio_rustls::rustls::pki_types::ServerName::try_from(target.host.clone())
                .map_err(|error| Failure::Error(error.to_string()))?,
        };
        let stream = tokio_rustls::TlsConnector::from(config)
            .connect(name, tcp)
            .await
            .map_err(|error| Failure::Error(error.to_string()))?;
        Box::new(stream)
    } else {
        Box::new(tcp)
    };

    let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, random::<16>());
    let mut path = target.url.path().to_string();
    if let Some(query) = target.url.query() {
        path.push('?');
        path.push_str(query);
    }
    let authority = match target.url.port() {
        Some(port) => format!("{}:{port}", target.url.host_str().unwrap_or_default()),
        None => target.url.host_str().unwrap_or_default().to_string(),
    };
    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n"
    );
    if !target.protocols.is_empty() {
        request.push_str(&format!("Sec-WebSocket-Protocol: {}\r\n", target.protocols.join(",")));
    }
    request.push_str("\r\n");
    io.write_all(request.as_bytes()).await.map_err(|error| Failure::Error(error.to_string()))?;

    let mut buffer = Vec::new();
    let end = loop {
        if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break at;
        }
        if buffer.len() > MAX_HEAD {
            return Err(Failure::Error("Parse Error: Header overflow".into()));
        }
        let mut chunk = [0u8; 4096];
        let read = io.read(&mut chunk).await.map_err(|error| Failure::Error(error.to_string()))?;
        if read == 0 {
            return Err(Failure::Error("socket hang up".into()));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..end]).to_string();
    let leftover = buffer[end + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| Failure::Error("Parse Error: Invalid status line".into()))?;
    if status != 101 {
        return Err(Failure::Rejected(status));
    }
    let header = |name: &str| {
        head.split("\r\n").skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
        })
    };
    if !header("upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket")) {
        return Err(Failure::Error("Invalid Upgrade header".into()));
    }
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, format!("{key}{GUID}").as_bytes());
    let expected = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, digest.as_ref());
    if header("sec-websocket-accept").as_deref() != Some(expected.as_str()) {
        return Err(Failure::Error("Invalid Sec-WebSocket-Accept header".into()));
    }
    match header("sec-websocket-protocol") {
        Some(_) if target.protocols.is_empty() => {
            return Err(Failure::Error("Server sent a subprotocol but none was requested".into()));
        }
        Some(chosen) if !target.protocols.iter().any(|offered| offered == &chosen) => {
            return Err(Failure::Error("Server sent an invalid subprotocol".into()));
        }
        None if !target.protocols.is_empty() => {
            return Err(Failure::Error("Server sent no subprotocol".into()));
        }
        _ => {}
    }
    if header("sec-websocket-extensions").is_some() {
        return Err(Failure::Error("Server sent a Sec-WebSocket-Extensions header but no extension was requested".into()));
    }
    Ok(Opened { io, leftover })
}

struct Frame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

enum FrameError {
    Eof,
    TooBig(u64),
    Protocol(String, u16),
}

async fn fill(io: &mut Box<dyn Io>, buffer: &mut Vec<u8>, want: usize) -> Result<(), FrameError> {
    while buffer.len() < want {
        let mut chunk = [0u8; 8192];
        let read = io.read(&mut chunk).await.map_err(|_| FrameError::Eof)?;
        if read == 0 {
            return Err(FrameError::Eof);
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    Ok(())
}

async fn read_frame(io: &mut Box<dyn Io>, buffer: &mut Vec<u8>, partial: usize) -> Result<Frame, FrameError> {
    fill(io, buffer, 2).await?;
    let (b0, b1) = (buffer[0], buffer[1]);
    let fin = b0 & 0x80 != 0;
    let opcode = b0 & 0x0f;
    if b0 & 0x70 != 0 {
        let bit = if b0 & 0x40 != 0 { "RSV1" } else if b0 & 0x20 != 0 { "RSV2" } else { "RSV3" };
        return Err(FrameError::Protocol(format!("Invalid WebSocket frame: {bit} must be clear"), 1002));
    }
    if b1 & 0x80 != 0 {
        return Err(FrameError::Protocol("Invalid WebSocket frame: MASK must be clear".into(), 1002));
    }
    let control = opcode >= 0x8;
    if control && !fin {
        return Err(FrameError::Protocol("Invalid WebSocket frame: FIN must be set".into(), 1002));
    }
    let (length, offset) = match b1 & 0x7f {
        126 => {
            fill(io, buffer, 4).await?;
            (u16::from_be_bytes([buffer[2], buffer[3]]) as u64, 4)
        }
        127 => {
            fill(io, buffer, 10).await?;
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&buffer[2..10]);
            (u64::from_be_bytes(bytes), 10)
        }
        short => (short as u64, 2),
    };
    if control && length > 125 {
        return Err(FrameError::Protocol(format!("Invalid WebSocket frame: invalid payload length {length}"), 1002));
    }
    let total = length + partial as u64;
    if total > MAX_MESSAGE as u64 {
        return Err(FrameError::TooBig(total));
    }
    let length = length as usize;
    fill(io, buffer, offset + length).await?;
    let payload = buffer[offset..offset + length].to_vec();
    buffer.drain(..offset + length);
    Ok(Frame { fin, opcode, payload })
}

async fn send(io: &mut Box<dyn Io>, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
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

    #[test]
    fn blocked_ranges_match_the_reference_probes() {
        for ip in ["0.1.2.3", "10.0.0.1", "100.64.0.1", "100.100.100.200", "169.254.169.254", "172.16.0.1", "192.168.1.1", "::", "fe80::1", "febf::1", "fc00::1", "fd00:ec2::254", "::ffff:10.0.0.1", "::ffff:0.0.0.0"] {
            assert!(blocked(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["127.0.0.1", "127.0.0.2", "::1", "::ffff:127.0.0.1", "100.63.255.255", "100.128.0.1", "172.15.255.255", "172.32.0.1", "224.0.0.1", "255.255.255.255", "198.18.0.1", "192.0.2.1", "fe7f::1", "fec0::1", "::a00:1", "ff02::1", "64:ff9b::a00:1"] {
            assert!(!blocked(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn an_unresolvable_host_is_left_to_a_resolving_proxy_unless_it_means_a_local_name() {
        let not_found = |host: &str| Err(format!("could not resolve {host}: getaddrinfo ENOTFOUND {host}"));
        let kept = |host: &str| {
            Err(format!(
                "{host} did not resolve here and is not left to the proxy: the name means loopback or cloud metadata, or has an empty label"
            ))
        };
        assert_eq!(unresolved_host("internal.corp", false, true), not_found("internal.corp"));
        assert_eq!(unresolved_host("internal.corp", true, false), not_found("internal.corp"));
        assert_eq!(unresolved_host("internal.corp", false, false), not_found("internal.corp"));
        for host in ["internal.corp", "internal.corp.", "svc", "a.b.c.example"] {
            assert_eq!(unresolved_host(host, true, true), Ok(()), "{host}");
        }
        for host in ["localhost", "LOCALHOST.", "app.localhost", "metadata.google.internal", "a..b", ".corp", "corp.."] {
            assert_eq!(unresolved_host(host, true, true), kept(host), "{host}");
        }
    }

    #[test]
    fn url_checks_follow_the_whatwg_parse() {
        for ok in ["ws://127.0.0.1:9/", "WS://h/", "ws:127.0.0.1:9", " ws://h/", "ws://h/x y", "wss://h/#f"] {
            assert!(parse_url(ok).is_some(), "{ok}");
        }
        for bad in ["http://h/", "wss://u:p@h/", "ws://h/\u{e9}", "ws://h/a\tb", "ws://h:99999/", "ws://[zz]/"] {
            assert!(parse_url(bad).is_none(), "{bad}");
        }
        let issues = ws_issues(&json!({"url": "ws://a\u{1}b/"}));
        assert_eq!(issues.len(), 2);
        let issues = ws_issues(&json!({"url": "ws://h/", "protocols": ["a b", "a b"]}));
        assert_eq!(issues.len(), 3);
        assert_eq!(issues[2]["message"], "protocols must be unique");
    }

    #[test]
    fn a_refused_address_names_the_serialized_host() {
        if !crate::policy_limits::rerun_without_auth("tools::monitor_ws::tests::a_refused_address_names_the_serialized_host") {
            return;
        }
        let (message, reason) = refusal(&json!({"ws": {"url": "ws://[::ffff:10.0.0.1]/"}})).unwrap();
        assert_eq!(message, "Monitor cannot open a WebSocket to ::ffff:a00:1: the address is in a private, link-local, or cloud-metadata range.");
        assert_eq!(reason, "SSRF-blocked address range");
        assert!(refusal(&json!({"ws": {"url": "ws://localhost/"}})).is_none());
    }

    #[test]
    fn a_proxied_socket_tunnels_to_the_url_host() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy = reqwest::Url::parse(&format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port())).unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut seen = Vec::new();
                let mut byte = [0u8; 1];
                while !seen.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).await.unwrap();
                    seen.push(byte[0]);
                }
                stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.unwrap();
                let mut upgrade = vec![0u8; 512];
                let read = stream.read(&mut upgrade).await.unwrap();
                (String::from_utf8_lossy(&seen).into_owned(), String::from_utf8_lossy(&upgrade[..read]).into_owned())
            });
            let target = Target {
                url: parse_url("ws://192.0.2.1:8080/feed").unwrap(),
                host: "192.0.2.1".into(),
                addrs: vec!["192.0.2.1:8080".parse().unwrap()],
                protocols: Vec::new(),
                proxy: Some(proxy),
            };
            let failure = open(&target).await.err().unwrap();
            let (connect, upgrade) = server.await.unwrap();
            assert!(connect.starts_with("CONNECT 192.0.2.1:8080 HTTP/1.1\r\n"), "{connect}");
            assert!(upgrade.starts_with("GET /feed HTTP/1.1\r\nHost: 192.0.2.1:8080\r\n"), "{upgrade}");
            assert!(matches!(failure, Failure::Error(message) if message == "socket hang up"));
        });
    }
}
