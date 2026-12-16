use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

use crate::skills::{debug_log_at, debug_log_line};

const HEADER_LIMIT: usize = 65_536;
const BODY_LIMIT: usize = 33_554_432;

#[derive(Clone, Debug)]
pub(crate) struct RpcError {
    pub code: Option<i64>,
    pub message: String,
}

impl RpcError {
    fn plain(message: impl Into<String>) -> Self {
        RpcError { code: None, message: message.into() }
    }
}

pub(crate) type NotificationHandler = Arc<dyn Fn(Value) + Send + Sync>;
pub(crate) type RequestHandler = Arc<dyn Fn(Value) -> Value + Send + Sync>;
type Pending = oneshot::Sender<Result<Option<Value>, RpcError>>;

struct Connection {
    generation: u64,
    stdin: tokio::sync::Mutex<tokio::process::ChildStdin>,
    pending: Mutex<HashMap<i64, Pending>>,
    next_id: AtomicI64,
    pid: Option<u32>,
    exited: AtomicBool,
    closed: AtomicBool,
    stopping: AtomicBool,
}

impl Connection {
    async fn write(&self, message: &Value) -> Result<(), RpcError> {
        let body = serde_json::to_vec(message).map_err(|error| RpcError::plain(error.to_string()))?;
        let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        frame.extend_from_slice(&body);
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(&frame).await.map_err(|error| RpcError::plain(error.to_string()))?;
        stdin.flush().await.map_err(|error| RpcError::plain(error.to_string()))
    }

    fn kill(&self, force: bool) {
        if self.exited.load(Ordering::SeqCst) {
            return;
        }
        if let Some(pid) = self.pid {
            let _ = crate::platform::kill(pid as i32, if force { crate::platform::SIGKILL } else { crate::platform::SIGTERM });
        }
    }

    fn dispose(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let pending: Vec<Pending> = self.pending.lock().drain().map(|(_, sender)| sender).collect();
        for sender in pending {
            let _ = sender.send(Err(RpcError { code: Some(-32097), message: "Pending response rejected since connection got disposed".into() }));
        }
    }
}

#[derive(Default)]
struct State {
    connection: Option<Arc<Connection>>,
    initialized: bool,
    failed: bool,
    error: Option<String>,
}

pub(crate) struct Client {
    name: String,
    on_crash: Box<dyn Fn(String) + Send + Sync>,
    state: Mutex<State>,
    generation: AtomicU64,
    notification_handlers: Mutex<HashMap<String, NotificationHandler>>,
    request_handlers: Mutex<HashMap<String, RequestHandler>>,
}

pub(crate) struct StartOptions<'a> {
    pub env: &'a indexmap::IndexMap<String, String>,
    pub cwd: Option<&'a str>,
}

impl Client {
    pub(crate) fn new(name: &str, on_crash: impl Fn(String) + Send + Sync + 'static) -> Arc<Client> {
        Arc::new(Client {
            name: name.to_string(),
            on_crash: Box::new(on_crash),
            state: Mutex::new(State::default()),
            generation: AtomicU64::new(0),
            notification_handlers: Mutex::new(HashMap::new()),
            request_handlers: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn is_initialized(&self) -> bool {
        self.state.lock().initialized
    }

    fn check_failed(&self) -> Result<Arc<Connection>, RpcError> {
        let state = self.state.lock();
        let connection = state.connection.clone().ok_or_else(|| RpcError::plain("LSP client not started"))?;
        if state.failed {
            return Err(RpcError::plain(state.error.clone().unwrap_or_else(|| format!("LSP server {} failed to start", self.name))));
        }
        Ok(connection)
    }

    fn fail(self: &Arc<Self>, generation: u64, message: String, force: bool) {
        let connection = {
            let mut state = self.state.lock();
            let current = state.connection.as_ref().is_some_and(|connection| {
                connection.generation == generation && !connection.stopping.load(Ordering::SeqCst)
            });
            if !current {
                return;
            }
            state.failed = true;
            state.error = Some(message.clone());
            state.initialized = false;
            state.connection.take()
        };
        if let Some(connection) = connection {
            connection.dispose();
            connection.kill(force);
        }
        (self.on_crash)(message);
    }

    pub(crate) async fn start(self: &Arc<Self>, command: &str, args: &[String], options: StartOptions<'_>) -> Result<(), String> {
        {
            let mut state = self.state.lock();
            state.failed = false;
            state.error = None;
            state.initialized = false;
        }
        let mut child = crate::platform::command_async(command);
        child
            .args(args)
            .envs(options.env.iter())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(false);
        if let Some(cwd) = options.cwd {
            child.current_dir(cwd);
        }
        let mut child = match child.spawn() {
            Ok(child) => child,
            Err(error) => {
                let (code, message) = crate::node_path::spawn_error(&error, command, options.env.get("PATH").map(String::as_str), command);
                let mut spawned = command.to_string();
                for arg in args {
                    spawned.push(' ');
                    spawned.push_str(arg);
                }
                let message = format!("Command failed with {code}: {spawned}\n{message}");
                debug_log_at("ERROR", &format!("LSP server {} failed to start: {message}", self.name));
                return Err(message);
            }
        };
        let (Some(stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("LSP server process stdio not available".into());
        };
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let connection = Arc::new(Connection {
            generation,
            stdin: tokio::sync::Mutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicI64::new(0),
            pid: child.id(),
            exited: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
        });
        self.state.lock().connection = Some(connection.clone());

        if let Some(mut stderr) = child.stderr.take() {
            let name = self.name.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 8192];
                while let Ok(read) = stderr.read(&mut buffer).await {
                    if read == 0 {
                        break;
                    }
                    let text = String::from_utf8_lossy(&buffer[..read]);
                    let text = text.trim();
                    if !text.is_empty() {
                        debug_log_line(&format!("[LSP SERVER {name}] {text}"));
                    }
                }
            });
        }

        // The exit watcher: a non-zero exit or a signal is a crash unless a
        // stop asked for it.
        let watcher = Arc::downgrade(self);
        let exit_connection = connection.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
            exit_connection.exited.store(true, Ordering::SeqCst);
            let Some(client) = watcher.upgrade() else { return };
            let Ok(status) = status else { return };
            use crate::platform::ExitStatusExt;
            let crashed = status.code().is_none_or(|code| code != 0);
            if !crashed {
                return;
            }
            let how = match (status.code(), status.signal()) {
                (Some(code), _) => format!("exit code {code}"),
                (None, Some(signal)) => format!("killed by signal {}", signal_name(signal)),
                (None, None) => "exit code null".to_string(),
            };
            let message = format!("LSP server {} crashed with {how}", client.name);
            if !exit_connection.stopping.load(Ordering::SeqCst) {
                debug_log_at("ERROR", &message);
                client.fail(generation, message, false);
            }
        });

        let reader = Arc::downgrade(self);
        let read_connection = connection.clone();
        tokio::spawn(async move {
            let mut framer = Framer::default();
            let mut buffer = vec![0u8; 65_536];
            loop {
                let read = match stdout.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => read,
                };
                for event in framer.push(&buffer[..read]) {
                    let Some(client) = reader.upgrade() else { return };
                    match event {
                        Frame::Message(message) => client.dispatch(&read_connection, message).await,
                        Frame::Violation(message) => {
                            if !read_connection.stopping.load(Ordering::SeqCst) && !read_connection.exited.load(Ordering::SeqCst) {
                                debug_log_at("ERROR", &format!("LSP server {} protocol violation, stopping process: {message}", client.name));
                                client.fail(generation, message, true);
                            }
                            return;
                        }
                    }
                }
            }
            if let Some(client) = reader.upgrade() {
                let mut state = client.state.lock();
                if !read_connection.stopping.load(Ordering::SeqCst)
                    && state.connection.as_ref().is_some_and(|connection| connection.generation == generation)
                {
                    state.initialized = false;
                    drop(state);
                    debug_log_line(&format!("LSP server {} connection closed", client.name));
                }
            }
            read_connection.closed.store(true, Ordering::SeqCst);
        });
        debug_log_line(&format!("LSP client started for {}", self.name));
        Ok(())
    }

    async fn dispatch(self: &Arc<Self>, connection: &Arc<Connection>, message: Value) {
        let method = message.get("method").and_then(Value::as_str).map(str::to_string);
        let id = message.get("id").cloned().filter(|id| !id.is_null());
        match (method, id) {
            (None, Some(id)) => {
                let Some(id) = id.as_i64() else { return };
                let Some(sender) = connection.pending.lock().remove(&id) else { return };
                let outcome = match message.get("error") {
                    Some(error) => Err(RpcError {
                        code: error.get("code").and_then(Value::as_i64),
                        message: error.get("message").and_then(Value::as_str).unwrap_or_default().to_string(),
                    }),
                    None => match message.get("result") {
                        Some(result) => Ok(Some(result.clone())),
                        None => Err(RpcError::plain("The received response has neither a result nor an error property.")),
                    },
                };
                let _ = sender.send(outcome);
            }
            (Some(method), Some(id)) => {
                let handler = self.request_handlers.lock().get(&method).cloned();
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                let reply = match handler {
                    Some(handler) => json!({"jsonrpc": "2.0", "id": id, "result": handler(params)}),
                    None => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Unhandled method {method}")}}),
                };
                let _ = connection.write(&reply).await;
            }
            (Some(method), None) => {
                let handler = self.notification_handlers.lock().get(&method).cloned();
                if let Some(handler) = handler {
                    handler(message.get("params").cloned().unwrap_or(Value::Null));
                }
            }
            (None, None) => {}
        }
    }

    async fn request_on(connection: &Arc<Connection>, method: &str, params: Option<Value>) -> Result<Option<Value>, RpcError> {
        if connection.closed.load(Ordering::SeqCst) {
            return Err(RpcError::plain("Connection is closed."));
        }
        let id = connection.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        connection.pending.lock().insert(id, sender);
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        if let Err(error) = connection.write(&message).await {
            connection.pending.lock().remove(&id);
            return Err(error);
        }
        receiver.await.unwrap_or_else(|_| Err(RpcError::plain("Pending response rejected since connection got disposed")))
    }

    pub(crate) async fn initialize(&self, params: Value) -> Result<Option<Value>, String> {
        let connection = self.check_failed().map_err(|error| error.message)?;
        let outcome = Self::request_on(&connection, "initialize", Some(params)).await;
        let result = match outcome {
            Ok(result) => {
                let _ = connection.write(&json!({"jsonrpc": "2.0", "method": "initialized", "params": {}})).await;
                self.check_failed().map_err(|error| error.message)?;
                result
            }
            Err(error) => {
                debug_log_at("ERROR", &format!("LSP server {} initialize failed: {}", self.name, error.message));
                let state = self.state.lock();
                return Err(if state.failed { state.error.clone().unwrap_or(error.message) } else { error.message });
            }
        };
        self.state.lock().initialized = true;
        debug_log_line(&format!("LSP server {} initialized", self.name));
        Ok(result)
    }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Option<Value>, RpcError> {
        let connection = self.check_failed()?;
        if !self.is_initialized() {
            return Err(RpcError::plain("LSP server not initialized"));
        }
        Self::request_on(&connection, method, Some(params)).await.inspect_err(|error| {
            debug_log_at("ERROR", &format!("LSP server {} request {method} failed: {}", self.name, error.message));
        })
    }

    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        let connection = self.check_failed()?;
        if let Err(error) = connection.write(&json!({"jsonrpc": "2.0", "method": method, "params": params})).await {
            debug_log_at("ERROR", &format!("LSP server {} notification {method} failed (continuing): {}", self.name, error.message));
        }
        Ok(())
    }

    pub(crate) fn on_notification(&self, method: &str, handler: NotificationHandler) {
        self.notification_handlers.lock().insert(method.to_string(), handler);
    }

    pub(crate) fn on_request(&self, method: &str, handler: RequestHandler) {
        self.request_handlers.lock().insert(method.to_string(), handler);
    }

    pub(crate) fn stop(self: &Arc<Self>, timeout: Option<u64>) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let connection = self.state.lock().connection.clone();
        if let Some(connection) = &connection {
            connection.stopping.store(true, Ordering::SeqCst);
        }
        let client = self.clone();
        async move {
            let mut failure = None;
            if let Some(connection) = connection.clone() {
                let farewell = async {
                    let shutdown = Self::request_on(&connection, "shutdown", None).await.err();
                    let exit = connection.write(&json!({"jsonrpc": "2.0", "method": "exit"})).await.err();
                    match (shutdown, exit) {
                        (Some(error), _) | (None, Some(error)) => Err(error.message),
                        (None, None) => Ok(()),
                    }
                };
                let outcome = match timeout {
                    Some(ms) => tokio::time::timeout(std::time::Duration::from_millis(ms), farewell)
                        .await
                        .unwrap_or_else(|_| Err(format!("LSP server '{}' timed out after {ms}ms during shutdown", client.name))),
                    None => farewell.await,
                };
                if let Err(error) = outcome {
                    debug_log_at("ERROR", &format!("LSP server {} stop failed: {error}", client.name));
                    failure = Some(error);
                }
                connection.dispose();
                connection.kill(false);
            }
            {
                let mut state = client.state.lock();
                let same = match (&state.connection, &connection) {
                    (Some(current), Some(stopped)) => current.generation == stopped.generation,
                    (None, None) => true,
                    _ => false,
                };
                if same {
                    state.connection = None;
                    state.initialized = false;
                    if let Some(error) = &failure {
                        state.failed = true;
                        state.error = Some(error.clone());
                    }
                }
            }
            debug_log_line(&format!("LSP client stopped for {}", client.name));
            failure.map_or(Ok(()), Err)
        }
    }
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    match signal {
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGTERM => "SIGTERM".into(),
        libc::SIGSEGV => "SIGSEGV".into(),
        libc::SIGABRT => "SIGABRT".into(),
        libc::SIGINT => "SIGINT".into(),
        libc::SIGHUP => "SIGHUP".into(),
        libc::SIGBUS => "SIGBUS".into(),
        libc::SIGPIPE => "SIGPIPE".into(),
        other => other.to_string(),
    }
}

#[cfg(not(unix))]
fn signal_name(signal: i32) -> String {
    signal.to_string()
}

enum Frame {
    Message(Value),
    Violation(String),
}

#[derive(Default)]
struct Framer {
    buffer: Vec<u8>,
    body_length: Option<usize>,
    stopped: bool,
}

impl Framer {
    fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        let mut out = Vec::new();
        if self.stopped {
            return out;
        }
        self.buffer.extend_from_slice(chunk);
        loop {
            match self.body_length {
                None => {
                    let Some(end) = self.buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
                        if self.buffer.len() > HEADER_LIMIT {
                            self.stopped = true;
                            out.push(Frame::Violation("LSP server exceeded the header size limit without a message header \u{2014} it is likely printing logs or other non-protocol output to stdout instead of stderr".into()));
                        }
                        return out;
                    };
                    let header: String = self.buffer[..end].iter().map(|&byte| byte as char).collect();
                    self.buffer.drain(..end + 4);
                    match content_length(&header) {
                        Ok(length) => self.body_length = Some(length),
                        Err(message) => {
                            self.stopped = true;
                            out.push(Frame::Violation(message.into()));
                            return out;
                        }
                    }
                }
                Some(length) => {
                    if self.buffer.len() < length {
                        return out;
                    }
                    let body: Vec<u8> = self.buffer.drain(..length).collect();
                    self.body_length = None;
                    match serde_json::from_slice::<Value>(&body) {
                        Ok(value) if value.is_object() => out.push(Frame::Message(value)),
                        Ok(_) => debug_log_at("WARN", "LSP: dropped message body that is not an object"),
                        Err(error) => debug_log_at("WARN", &format!("LSP: dropped unparseable message body: {error}")),
                    }
                }
            }
        }
    }
}

fn content_length(header: &str) -> Result<usize, &'static str> {
    static FIELD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^([!#$%&'*+.^_`|~0-9A-Za-z-]+)[ \t]*:[ \t]*([^\r\n]*)$").expect("static regex")
    });
    let mut length = None;
    for line in header.split("\r\n") {
        let Some(caps) = FIELD.captures(line) else {
            return Err("LSP server sent non-protocol output in the header block \u{2014} its stdout is desynchronized from the base protocol (logs/banners on stdout instead of stderr?)");
        };
        let name = caps[1].to_ascii_lowercase();
        if name != "content-length" && name != "content-type" {
            return Err("LSP server sent non-protocol output in the header block \u{2014} its stdout is desynchronized from the base protocol (logs/banners on stdout instead of stderr?)");
        }
        if name == "content-length" {
            length = Some(caps[2].trim().to_string());
        }
    }
    let Some(length) = length else {
        return Err("LSP server sent a header block without a Content-Length \u{2014} its stdout is desynchronized from the base protocol (non-protocol output on stdout?)");
    };
    if length.is_empty() || !length.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("LSP server sent a Content-Length that is not a number \u{2014} its stdout is desynchronized from the base protocol");
    }
    match length.parse::<usize>() {
        Ok(length) if length <= BODY_LIMIT => Ok(length),
        _ => Err("LSP server declared a message larger than the size limit \u{2014} refusing to buffer it"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_split_across_chunks() {
        let mut framer = Framer::default();
        let body = br#"{"jsonrpc":"2.0","id":0,"result":null}"#;
        let frame = [format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes(), body].concat();
        let (head, tail) = frame.split_at(10);
        assert!(framer.push(head).is_empty());
        let frames = framer.push(tail);
        assert!(matches!(frames.as_slice(), [Frame::Message(value)] if value["id"] == 0));
    }

    #[test]
    fn stdout_noise_is_a_violation() {
        let mut framer = Framer::default();
        let frames = framer.push(b"starting server...\r\n\r\n");
        assert!(matches!(frames.as_slice(), [Frame::Violation(message)] if message.contains("non-protocol output")));
        assert_eq!(content_length("Content-Length: 12\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8"), Ok(12));
        assert!(content_length("Content-Length: x").is_err());
    }
}
