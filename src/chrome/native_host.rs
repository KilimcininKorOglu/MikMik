use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

type ClientRead = Box<dyn AsyncRead + Send + Unpin>;
type ClientWrite = Box<dyn AsyncWrite + Send + Unpin>;

const VERSION: &str = "1.0.0";
const MAX_FRAME: u32 = 1_048_576;
const NAME_CAP: usize = 64;

fn log(message: &str) {
    eprintln!("[Claude Chrome Native Host] {message}");
}

pub fn user_name() -> String {
    crate::platform::user_name()
        .filter(|name| !name.is_empty())
        .or_else(|| crate::runtime_env::var("USER").ok().filter(|name| !name.is_empty()))
        .or_else(|| crate::runtime_env::var("USERNAME").ok().filter(|name| !name.is_empty()))
        .unwrap_or_else(|| "default".into())
}

pub fn socket_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/claude-mcp-browser-bridge-{}", user_name()))
}

fn socket_path() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(format!(r"\\.\pipe\claude-mcp-browser-bridge-{}", user_name()))
    } else {
        socket_dir().join(format!("{}.sock", std::process::id()))
    }
}

fn send_to_chrome(message: &Value) {
    let body = message.to_string();
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(&(body.len() as u32).to_le_bytes());
    let _ = out.write_all(body.as_bytes());
    let _ = out.flush();
}

fn clean_name(raw: &str) -> Option<String> {
    let stripped: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = stripped.trim();
    let cut = trimmed.len().wrapping_sub(6);
    let trimmed = if trimmed.len() >= 6 && trimmed.is_char_boundary(cut) && trimmed[cut..].eq_ignore_ascii_case(".local") {
        trimmed[..cut].trim()
    } else {
        trimmed
    };
    if trimmed.is_empty() {
        return None;
    }
    let mut units = 0;
    let mut out = String::new();
    for c in trimmed.chars() {
        let width = c.len_utf16();
        if units + width > NAME_CAP {
            break;
        }
        units += width;
        out.push(c);
    }
    Some(out)
}

fn host_name() -> Option<String> {
    clean_name(&crate::platform::hostname()?)
}

#[cfg(target_os = "macos")]
async fn scutil_name() -> Option<String> {
    let run = crate::platform::command_async("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let output = tokio::time::timeout(std::time::Duration::from_millis(2000), run).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    clean_name(&String::from_utf8_lossy(&output.stdout))
}

async fn lookup() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        scutil_name().await
    }
    #[cfg(windows)]
    {
        clean_name(&crate::runtime_env::var("COMPUTERNAME").unwrap_or_default())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        host_name()
    }
}

async fn computer_name(cache: &Mutex<Option<String>>) -> Option<String> {
    let mut cached = cache.lock().await;
    if let Some(name) = cached.as_ref() {
        return Some(name.clone());
    }
    if let Some(name) = lookup().await {
        *cached = Some(name.clone());
        return Some(name);
    }
    host_name()
}

fn shape_error(message: &Value) -> Option<String> {
    let received = |value: &Value| match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let issue = match message {
        Value::Object(object) => match object.get("type") {
            Some(Value::String(_)) => return None,
            Some(other) => json!({
                "expected": "string",
                "code": "invalid_type",
                "path": ["type"],
                "message": format!("Invalid input: expected string, received {}", received(other)),
            }),
            None => json!({
                "expected": "string",
                "code": "invalid_type",
                "path": ["type"],
                "message": "Invalid input: expected string, received undefined",
            }),
        },
        other => json!({
            "expected": "object",
            "code": "invalid_type",
            "path": [],
            "message": format!("Invalid input: expected object, received {}", received(other)),
        }),
    };
    Some(serde_json::to_string_pretty(&json!([issue])).unwrap_or_default())
}

fn framed_without_type(message: &Map<String, Value>) -> Vec<u8> {
    let mut rest = message.clone();
    rest.remove("type");
    let body = Value::Object(rest).to_string();
    let mut frame = (body.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(body.as_bytes());
    frame
}

struct Host {
    clients: Mutex<BTreeMap<u64, ClientWrite>>,
    name: Mutex<Option<String>>,
}

impl Host {
    async fn handle(self: &Arc<Self>, text: &str) {
        let parsed: Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(_) => {
                let message = super::jsc_json::parse_error(text).unwrap_or_else(|| "JSON Parse error: Unable to parse JSON string".into());
                log(&format!("Invalid JSON from Chrome: {message}"));
                send_to_chrome(&json!({"type": "error", "error": "Invalid message format"}));
                return;
            }
        };
        if let Some(issues) = shape_error(&parsed) {
            log(&format!("Invalid message from Chrome: {issues}"));
            send_to_chrome(&json!({"type": "error", "error": "Invalid message format"}));
            return;
        }
        let Value::Object(message) = parsed else { return };
        let kind = message.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        log(&format!("Handling Chrome message type: {kind}"));
        match kind.as_str() {
            "ping" => {
                log("Responding to ping");
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis() as u64)
                    .unwrap_or(0);
                send_to_chrome(&json!({"type": "pong", "timestamp": now}));
            }
            "get_status" => {
                let host = self.clone();
                tokio::spawn(async move {
                    let mut reply = json!({"type": "status_response", "native_host_version": VERSION});
                    if let Some(name) = computer_name(&host.name).await {
                        reply["computer_name"] = Value::String(name);
                    }
                    send_to_chrome(&reply);
                });
            }
            "tool_response" | "notification" => {
                let mut clients = self.clients.lock().await;
                if clients.is_empty() {
                    return;
                }
                let what = if kind == "tool_response" { "tool response" } else { "notification" };
                log(&format!("Forwarding {what} to {} MCP clients", clients.len()));
                let frame = framed_without_type(&message);
                for (id, socket) in clients.iter_mut() {
                    if let Err(error) = socket.write_all(&frame).await {
                        let failed = if kind == "tool_response" { "send" } else { "send notification" };
                        log(&format!("Failed to {failed} to MCP client {id}: {error}"));
                    }
                }
            }
            other => {
                log(&format!("Unknown message type: {other}"));
                send_to_chrome(&json!({"type": "error", "error": format!("Unknown message type: {other}")}));
            }
        }
    }

    async fn serve_client(self: Arc<Self>, id: u64, mut read: ClientRead) {
        let mut buffer: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 65536];
        loop {
            let count = match read.read(&mut chunk).await {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) => {
                    log(&format!("MCP client {id} error: Error: {error}"));
                    break;
                }
            };
            buffer.extend_from_slice(&chunk[..count]);
            while buffer.len() >= 4 {
                let length = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
                if length == 0 || length > MAX_FRAME {
                    log(&format!("Invalid message length from MCP client {id}: {length}"));
                    self.drop_client(id).await;
                    return;
                }
                if buffer.len() < 4 + length as usize {
                    break;
                }
                let body: Vec<u8> = buffer[4..4 + length as usize].to_vec();
                buffer.drain(..4 + length as usize);
                match serde_json::from_slice::<Value>(&body) {
                    Ok(request) => {
                        let method = request.get("method").cloned();
                        let shown = match &method {
                            Some(Value::String(text)) => text.clone(),
                            Some(other) => other.to_string(),
                            None => "undefined".into(),
                        };
                        log(&format!("Forwarding tool request from MCP client {id}: {shown}"));
                        let mut forwarded = Map::new();
                        forwarded.insert("type".into(), Value::String("tool_request".into()));
                        if let Some(method) = method {
                            forwarded.insert("method".into(), method);
                        }
                        if let Some(params) = request.get("params") {
                            forwarded.insert("params".into(), params.clone());
                        }
                        send_to_chrome(&Value::Object(forwarded));
                    }
                    Err(error) => log(&format!("Failed to parse tool request from MCP client {id}: {error}")),
                }
            }
        }
        self.drop_client(id).await;
    }

    async fn drop_client(&self, id: u64) {
        let mut clients = self.clients.lock().await;
        let Some(mut socket) = clients.remove(&id) else { return };
        let _ = socket.shutdown().await;
        log(&format!("MCP client {id} disconnected. Remaining clients: {}", clients.len()));
        send_to_chrome(&json!({"type": "mcp_disconnected"}));
    }
}

#[cfg(unix)]
struct Listener(tokio::net::UnixListener);
#[cfg(windows)]
struct Listener {
    name: PathBuf,
    next: tokio::net::windows::named_pipe::NamedPipeServer,
}

impl Listener {
    async fn accept(&mut self) -> std::io::Result<(ClientRead, ClientWrite)> {
        #[cfg(unix)]
        {
            let (stream, _) = self.0.accept().await?;
            let (read, write) = stream.into_split();
            Ok((Box::new(read), Box::new(write)))
        }
        #[cfg(windows)]
        {
            self.next.connect().await?;
            let next = tokio::net::windows::named_pipe::ServerOptions::new().create(&self.name)?;
            let (read, write) = tokio::io::split(std::mem::replace(&mut self.next, next));
            Ok((Box::new(read), Box::new(write)))
        }
    }
}

async fn listen() -> std::io::Result<Listener> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = socket_dir();
        let _ = tokio::fs::remove_file(&dir).await;
        {
            let mut builder = std::fs::DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.recursive(true);
            builder.create(&dir)?;
        }
        let _ = tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).await;
        if let Ok(mut entries) = tokio::fs::read_dir(&dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name().to_string_lossy().to_string();
                let Some(stem) = name.strip_suffix(".sock") else { continue };
                let digits: String = stem.chars().take_while(|c| c.is_ascii_digit()).collect();
                let Ok(pid) = digits.parse::<i32>() else { continue };
                if !crate::platform::process_exists(pid) {
                    let _ = tokio::fs::remove_file(dir.join(&name)).await;
                    log(&format!("Removed stale socket for PID {pid}"));
                }
            }
        }
    }
    let path = socket_path();
    log(&format!("Creating socket listener: {}", path.display()));
    #[cfg(unix)]
    let bound = tokio::net::UnixListener::bind(&path).map(Listener);
    #[cfg(windows)]
    let bound = tokio::net::windows::named_pipe::ServerOptions::new()
        .first_pipe_instance(true)
        .create(&path)
        .map(|next| Listener { name: path.clone(), next });
    let listener = match bound {
        Ok(listener) => listener,
        Err(error) => {
            log(&format!("Socket server error: Error: {error}"));
            return Err(error);
        }
    };
    log("Socket server listening for connections");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await {
            Ok(()) => log("Socket permissions set to 0600"),
            Err(error) => log(&format!("Failed to set socket permissions: Error: {error}")),
        }
    }
    Ok(listener)
}

async fn read_message(stdin: &mut tokio::io::Stdin, buffer: &mut Vec<u8>) -> Option<String> {
    let mut chunk = [0u8; 65536];
    loop {
        if buffer.len() >= 4 {
            let length = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
            if length == 0 || length > MAX_FRAME {
                log(&format!("Invalid message length: {length}"));
                return None;
            }
            if buffer.len() >= 4 + length as usize {
                let body = String::from_utf8_lossy(&buffer[4..4 + length as usize]).to_string();
                buffer.drain(..4 + length as usize);
                return Some(body);
            }
        }
        match stdin.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(count) => buffer.extend_from_slice(&chunk[..count]),
        }
    }
}

pub async fn run() -> i32 {
    log("Initializing...");
    let mut listener = match listen().await {
        Ok(listener) => listener,
        Err(_) => return 1,
    };
    let host = Arc::new(Host { clients: Mutex::new(BTreeMap::new()), name: Mutex::new(None) });
    let accepting = {
        let host = host.clone();
        tokio::spawn(async move {
            let mut next = 1u64;
            loop {
                let Ok((read, write)) = listener.accept().await else { continue };
                let id = next;
                next += 1;
                let count = {
                    let mut clients = host.clients.lock().await;
                    clients.insert(id, write);
                    clients.len()
                };
                log(&format!("MCP client {id} connected. Total clients: {count}"));
                send_to_chrome(&json!({"type": "mcp_connected"}));
                tokio::spawn(host.clone().serve_client(id, read));
            }
        })
    };
    let mut stdin = tokio::io::stdin();
    let mut buffer = Vec::new();
    while let Some(message) = read_message(&mut stdin, &mut buffer).await {
        host.handle(&message).await;
    }
    accepting.abort();
    {
        let mut clients = host.clients.lock().await;
        for socket in clients.values_mut() {
            let _ = socket.shutdown().await;
        }
        clients.clear();
    }
    if cfg!(unix) {
        if tokio::fs::remove_file(socket_path()).await.is_ok() {
            log("Cleaned up socket file");
        }
        let dir = socket_dir();
        if let Ok(mut entries) = tokio::fs::read_dir(&dir).await {
            if entries.next_entry().await.ok().flatten().is_none() && tokio::fs::remove_dir(&dir).await.is_ok() {
                log("Removed empty socket directory");
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_drop_the_local_suffix_and_controls() {
        assert_eq!(clean_name("Studio.local\n").as_deref(), Some("Studio"));
        assert_eq!(clean_name(" \u{7}\n").as_deref(), None);
        assert_eq!(clean_name(&"x".repeat(80)).map(|name| name.len()), Some(64));
    }

    #[test]
    fn shape_errors_follow_zod() {
        assert!(shape_error(&json!({"type": "ping"})).is_none());
        let missing = shape_error(&json!({})).unwrap();
        assert!(missing.contains("\"path\": [\n      \"type\"\n    ]"));
        assert!(shape_error(&json!(5)).unwrap().contains("expected object, received number"));
    }
}
