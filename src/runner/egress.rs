use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::session::redact;
use super::start::Log;

const PROXY_NAMES: [&str; 4] = ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"];
pub(super) const COMMAND_VARIABLE: &str = "SELF_HOSTED_RUNNER_PROXY_AUTHORIZATION_COMMAND";
pub(super) const FILE_VARIABLE: &str = "SELF_HOSTED_RUNNER_PROXY_AUTHORIZATION_FILE";
const REALM: &str = "claude-self-hosted-runner";
const MINT_TIMEOUT_MS: u64 = 30_000;
const MAX_VALUE_BYTES: usize = 16_384;
const CLIENT_HEAD_MS: u64 = 30_000;
const CONNECT_MS: u64 = 30_000;
const UPSTREAM_HEAD_MS: u64 = 60_000;
const LINGER_MS: u64 = 2_000;
const MAX_INTERIM: usize = 8;
const CLIENT_HEAD_MAX: usize = 8_192;
const UPSTREAM_HEAD_MAX: usize = 16_384;
const MAX_PENDING: usize = 256;
const CLIENT_BUFFER_MAX: usize = 65_536;
const MAX_CHALLENGE_BYTES: usize = 4_096;
const MIN_REFLECTED_PART: usize = 16;
const PROXY_AUTH_RESPONSE_HEADERS: [&str; 2] = ["proxy-authenticate", "proxy-authentication-info"];
const LOG_LABEL: &str = "runner:egress-proxy";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Source {
    Command(String),
    File(String),
}

impl Source {
    fn kind(&self) -> &'static str {
        match self {
            Source::Command(_) => "command",
            Source::File(_) => "file",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Configured {
    pub(super) source: Source,
    pub(super) upstream: String,
}

fn has_control(text: &str) -> bool {
    text.chars().any(|c| matches!(c as u32, 0..=0x08 | 0x0a..=0x1f | 0x7f..=0x9f))
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn shown(text: &str) -> String {
    let clean: String = text.chars().filter(|c| !matches!(*c as u32, 0..=0x1f | 0x7f..=0x9f)).collect();
    clip(&clean, 200)
}

fn latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| (c as u32 & 0xff) as u8).collect()
}

fn from_latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

fn resolve(path: &str) -> String {
    let joined = if path.starts_with('/') { std::path::PathBuf::from(path) } else { std::env::current_dir().unwrap_or_default().join(path) };
    let mut out = std::path::PathBuf::from("/");
    for part in joined.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(name) => out.push(name),
            _ => {}
        }
    }
    out.to_string_lossy().into_owned()
}

pub(super) fn source(command: Option<&str>, file: Option<&str>, get: &dyn Fn(&str) -> Option<String>) -> Result<Option<Source>, String> {
    if command.is_some_and(|c| js_trim(c).is_empty()) || file.is_some_and(|f| js_trim(f).is_empty()) {
        return Err("--proxy-authorization-command / --proxy-authorization-file must not be empty".into());
    }
    let command = command.map(str::to_string).or_else(|| get(COMMAND_VARIABLE)).map(|c| js_trim(&c).to_string()).filter(|c| !c.is_empty());
    let file = file.map(str::to_string).or_else(|| get(FILE_VARIABLE)).map(|f| js_trim(&f).to_string()).filter(|f| !f.is_empty());
    match (command, file) {
        (Some(_), Some(_)) => Err("set only one of --proxy-authorization-command (SELF_HOSTED_RUNNER_PROXY_AUTHORIZATION_COMMAND) and --proxy-authorization-file (SELF_HOSTED_RUNNER_PROXY_AUTHORIZATION_FILE)".into()),
        (Some(command), None) => Ok(Some(Source::Command(command))),
        (None, Some(file)) => Ok(Some(Source::File(resolve(&file)))),
        (None, None) => Ok(None),
    }
}

pub(super) fn configured(command: Option<&str>, file: Option<&str>) -> Result<Option<Configured>, String> {
    configured_in(command, file, &|name| crate::runtime_env::var(name).ok())
}

fn configured_in(command: Option<&str>, file: Option<&str>, get: &dyn Fn(&str) -> Option<String>) -> Result<Option<Configured>, String> {
    let Some(source) = source(command, file, get)? else { return Ok(None) };
    let found = PROXY_NAMES.iter().find_map(|name| get(name).filter(|value| !value.is_empty()));
    let url = found.as_deref().and_then(|value| reqwest::Url::parse(value).ok()).filter(|url| url.host_str().is_some_and(|host| !host.is_empty()));
    if found.is_some() && url.is_none() {
        crate::api::transport::report_invalid_proxy();
    }
    let (Some(upstream), Some(url)) = (found, url) else {
        return Err("--proxy-authorization-command / --proxy-authorization-file require HTTPS_PROXY (or HTTP_PROXY) to be set to the upstream proxy URL that the Proxy-Authorization value is for (ALL_PROXY alone is not consulted)".into());
    };
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("--proxy-authorization-command / --proxy-authorization-file support http:// and https:// upstream proxies only (check the scheme of HTTPS_PROXY / HTTP_PROXY)".into());
    }
    Ok(Some(Configured { source, upstream }))
}

fn header_value(text: &str) -> Result<String, String> {
    let value = js_trim(text);
    if value.is_empty() {
        return Err("proxy authorization source returned an empty value".into());
    }
    if value.len() > MAX_VALUE_BYTES {
        return Err(format!("proxy authorization value exceeds {MAX_VALUE_BYTES} bytes"));
    }
    if has_control(value) {
        return Err("proxy authorization value must be a single header line (control characters such as CR/LF are not allowed)".into());
    }
    Ok(value.to_string())
}

fn signal_name(signal: i32) -> String {
    match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => return format!("SIG{signal}"),
    }
    .to_string()
}

type Mint = Arc<tokio::sync::OnceCell<Result<String, String>>>;

pub(super) struct Minter {
    source: Source,
    upstream: String,
    host: Option<String>,
    timeout_ms: u64,
    command_env: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
    inflight: Mutex<HashMap<String, Mint>>,
    stalled: Mutex<Option<Arc<AtomicBool>>>,
}

impl Minter {
    pub(super) fn new(source: Source, upstream: &str, command_env: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>) -> Minter {
        Minter::with_timeout(source, upstream, command_env, MINT_TIMEOUT_MS)
    }

    fn with_timeout(source: Source, upstream: &str, command_env: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>, timeout_ms: u64) -> Minter {
        let host = reqwest::Url::parse(upstream).ok().and_then(|url| url.host_str().map(|h| if h.contains(':') && !h.starts_with('[') { format!("[{h}]") } else { h.to_string() }));
        Minter { source, upstream: upstream.to_string(), host, timeout_ms, command_env, inflight: Mutex::new(HashMap::new()), stalled: Mutex::new(None) }
    }

    pub(super) async fn mint(&self, remint: Option<Option<String>>) -> Result<String, String> {
        let key = match &remint {
            None => "plain".to_string(),
            Some(challenge) => format!("remint:{}", challenge.as_deref().unwrap_or("")),
        };
        let cell = self.inflight.lock().unwrap().entry(key.clone()).or_default().clone();
        let challenge = remint.flatten();
        let result = cell.get_or_init(|| self.mint_once(challenge)).await.clone();
        let mut inflight = self.inflight.lock().unwrap();
        if inflight.get(&key).is_some_and(|held| Arc::ptr_eq(held, &cell)) {
            inflight.remove(&key);
        }
        result
    }

    async fn mint_once(&self, challenge: Option<String>) -> Result<String, String> {
        match &self.source {
            Source::File(path) => self.read_file(path).await,
            Source::Command(command) => self.run_command(command, challenge).await,
        }
    }

    async fn read_file(&self, path: &str) -> Result<String, String> {
        if self.stalled.lock().unwrap().as_ref().is_some_and(|done| !done.load(Ordering::SeqCst)) {
            return Err("proxy authorization file could not be read: an earlier read has not returned yet (stalled mount?); not issuing another".into());
        }
        let done = Arc::new(AtomicBool::new(false));
        let task = {
            let done = done.clone();
            let path = path.to_string();
            tokio::task::spawn_blocking(move || {
                let read = (|| {
                    use std::io::Read;
                    let file = std::fs::File::open(&path)?;
                    let mut bytes = Vec::new();
                    file.take(MAX_VALUE_BYTES as u64 + 1).read_to_end(&mut bytes)?;
                    Ok::<Vec<u8>, std::io::Error>(bytes)
                })();
                done.store(true, Ordering::SeqCst);
                read.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).map_err(|error| super::start::node_read_error(&error, &path))
            })
        };
        match tokio::time::timeout(Duration::from_millis(self.timeout_ms), task).await {
            Ok(Ok(Ok(text))) => header_value(&text),
            Ok(Ok(Err(message))) => Err(format!("proxy authorization file could not be read: {}", redact(&message))),
            Ok(Err(error)) => Err(format!("proxy authorization file could not be read: {}", redact(&error.to_string()))),
            Err(_) => {
                if !done.load(Ordering::SeqCst) {
                    *self.stalled.lock().unwrap() = Some(done);
                }
                Err(format!("proxy authorization file could not be read: read timed out after {}ms", self.timeout_ms))
            }
        }
    }

    async fn run_command(&self, command: &str, challenge: Option<String>) -> Result<String, String> {
        use std::process::Stdio;
        let mut env = (self.command_env)();
        env.push(("CLAUDE_CODE_PROXY_URL".into(), self.upstream.clone()));
        if let Some(host) = self.host.as_ref().filter(|h| !h.is_empty()) {
            env.push(("CLAUDE_CODE_PROXY_HOST".into(), host.clone()));
        }
        if let Some(challenge) = challenge.filter(|c| !c.is_empty()) {
            env.push(("CLAUDE_CODE_PROXY_AUTHENTICATE".into(), challenge));
        }
        let spawned = crate::platform::command_async("/bin/sh")
            .arg("-c")
            .arg(command)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(_) => return Err("proxy authorization command exited abnormally".into()),
        };
        let collect = |pipe: Option<Box<dyn AsyncRead + Unpin + Send>>| {
            let out = Arc::new(Mutex::new(Vec::new()));
            let held = out.clone();
            let task = tokio::spawn(async move {
                let Some(mut pipe) = pipe else { return };
                let mut chunk = [0u8; 4096];
                while let Ok(n) = pipe.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    held.lock().unwrap().extend_from_slice(&chunk[..n]);
                }
            });
            (out, task)
        };
        let (stdout, stdout_task) = collect(child.stdout.take().map(|p| Box::new(p) as Box<dyn AsyncRead + Unpin + Send>));
        let (stderr, stderr_task) = collect(child.stderr.take().map(|p| Box::new(p) as Box<dyn AsyncRead + Unpin + Send>));
        let status = match tokio::time::timeout(Duration::from_millis(self.timeout_ms), child.wait()).await {
            Ok(status) => Some(status),
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                None
            }
        };
        for task in [stdout_task, stderr_task] {
            let _ = tokio::time::timeout(Duration::from_millis(1_000), task).await;
        }
        let text = |held: &Arc<Mutex<Vec<u8>>>| String::from_utf8_lossy(&held.lock().unwrap()).into_owned();
        let failure = match &status {
            None => Some(format!("timed out after {}ms", self.timeout_ms)),
            Some(Ok(status)) if status.success() => None,
            Some(Ok(status)) => {
                use std::os::unix::process::ExitStatusExt;
                Some(match (status.code(), status.signal()) {
                    (Some(code), _) => format!("exited {code}"),
                    (None, Some(signal)) => format!("exited {}", signal_name(signal)),
                    (None, None) => "exited abnormally".into(),
                })
            }
            Some(Err(_)) => Some("exited abnormally".into()),
        };
        if let Some(why) = failure {
            let stderr = text(&stderr);
            let stderr = js_trim(&stderr);
            let tail = if stderr.is_empty() { String::new() } else { format!(": {}", clip(&redact(stderr), 500)) };
            return Err(format!("proxy authorization command {why}{tail}"));
        }
        header_value(&text(&stdout))
    }
}

#[derive(Debug)]
struct Head {
    start_line: String,
    header_lines: Vec<String>,
    rest: Vec<u8>,
}

fn header(lines: &[String], name: &str) -> Option<String> {
    lines.iter().find_map(|line| {
        let at = line.find(':').filter(|at| *at > 0)?;
        (js_trim(&line[..at]).to_lowercase() == name).then(|| js_trim(&line[at + 1..]).to_string())
    })
}

fn line_name(line: &str) -> Option<String> {
    line.find(':').filter(|at| *at > 0).map(|at| js_trim(&line[..at]).to_lowercase())
}

fn keep(lines: &[String], names: &[&str]) -> Vec<String> {
    lines.iter().filter(|line| line_name(line).is_some_and(|name| names.contains(&name.as_str()))).cloned().collect()
}

fn drop_named(lines: &[String], names: &[&str]) -> Vec<String> {
    lines.iter().filter(|line| !line_name(line).is_some_and(|name| names.contains(&name.as_str()))).cloned().collect()
}

fn joined(lines: &[String]) -> String {
    lines.iter().map(|line| format!("{line}\r\n")).collect()
}

async fn read_head<R: AsyncRead + Unpin>(stream: &mut R, limit: usize, initial: Vec<u8>) -> Result<Head, String> {
    let mut buffer = initial;
    let mut chunk = [0u8; 8192];
    loop {
        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            if at > limit {
                return Err("request/response head exceeded the size limit".into());
            }
            let text = from_latin1(&buffer[..at]);
            let mut lines = text.split("\r\n").map(str::to_string);
            let start_line = lines.next().unwrap_or_default();
            return Ok(Head { start_line, header_lines: lines.collect(), rest: buffer[at + 4..].to_vec() });
        }
        if buffer.len() > limit {
            return Err("request/response head exceeded the size limit".into());
        }
        let n = stream.read(&mut chunk).await.map_err(|error| error.to_string())?;
        if n == 0 {
            return Err("connection closed before the head was complete".into());
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
}

async fn read_head_within<R: AsyncRead + Unpin>(stream: &mut R, limit: usize, initial: Vec<u8>, ms: u64) -> Result<Head, String> {
    match tokio::time::timeout(Duration::from_millis(ms), read_head(stream, limit, initial)).await {
        Ok(head) => head,
        Err(_) => Err("timed out waiting for the request/response head".into()),
    }
}

fn status(head: &Head) -> u16 {
    static STATUS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^HTTP/1\.[01]\s+(\d{3})(?:\s|$)").unwrap());
    STATUS.captures(&head.start_line).and_then(|c| c[1].parse().ok()).unwrap_or(0)
}

fn reflects(head: &Head, value: &str) -> bool {
    let whole = from_latin1(value.as_bytes());
    let mut parts = vec![whole.clone()];
    if let Some(at) = whole.find([' ', '\t']).filter(|at| *at > 0) {
        let credential = js_trim(&whole[at..]).to_string();
        if credential.chars().count() >= MIN_REFLECTED_PART {
            parts.push(credential);
        }
    }
    std::iter::once(&head.start_line).chain(&head.header_lines).any(|line| parts.iter().any(|part| line.contains(part.as_str())))
}

fn usable_challenge(value: Option<String>) -> Option<String> {
    let value = value.filter(|v| !v.is_empty())?;
    if latin1(&value).len() > MAX_CHALLENGE_BYTES || has_control(&value) {
        return None;
    }
    Some(value)
}

fn plain_response(code: u16, reason: &str, body: &str) -> Vec<u8> {
    format!("HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
}

fn challenge_response() -> Vec<u8> {
    format!("HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"{REALM}\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
}

async fn end_with<S: AsyncRead + AsyncWrite + Unpin>(socket: &mut S, bytes: &[u8]) {
    let _ = tokio::time::timeout(Duration::from_millis(LINGER_MS), async {
        if !bytes.is_empty() {
            socket.write_all(bytes).await?;
        }
        socket.shutdown().await?;
        let mut sink = [0u8; 4096];
        while socket.read(&mut sink).await? > 0 {}
        Ok::<(), std::io::Error>(())
    })
    .await;
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

enum Fail {
    Mint(String),
    Gone,
    Other(String),
}

struct Client {
    stream: TcpStream,
    buffered: Vec<u8>,
    gone: bool,
}

impl Client {
    async fn meanwhile<T>(&mut self, op: impl Future<Output = T>) -> T {
        tokio::pin!(op);
        let mut chunk = [0u8; 16_384];
        loop {
            let reading = !self.gone && self.buffered.len() <= CLIENT_BUFFER_MAX;
            tokio::select! {
                out = &mut op => return out,
                read = self.stream.read(&mut chunk), if reading => match read {
                    Ok(0) | Err(_) => self.gone = true,
                    Ok(n) => self.buffered.extend_from_slice(&chunk[..n]),
                },
            }
        }
    }
}

struct Body {
    remaining: usize,
    warned: bool,
}

impl Body {
    async fn feed<W: AsyncWrite + Unpin>(&mut self, bytes: &[u8], upstream: &mut W, log: &Log) {
        if bytes.len() > self.remaining && !self.warned {
            self.warned = true;
            log.debug(&format!("[{LOG_LABEL}] client sent bytes past its declared Content-Length on a plain HTTP request; not forwarded"));
        }
        if self.remaining == 0 || bytes.is_empty() {
            return;
        }
        let take = bytes.len().min(self.remaining);
        self.remaining -= take;
        let _ = upstream.write_all(&bytes[..take]).await;
    }
}

struct Shared {
    host: String,
    port: u16,
    tls: Option<Arc<tokio_rustls::rustls::ClientConfig>>,
    minter: Arc<Minter>,
    expected: Vec<u8>,
    log: Log,
}

impl Shared {
    fn status(&self, text: &str) {
        self.log.line(&format!("[{LOG_LABEL}] {text}"));
    }

    fn debug(&self, text: &str) {
        self.log.debug(&format!("[{LOG_LABEL}] {text}"));
    }

    fn authorized(&self, lines: &[String]) -> bool {
        let Some(given) = header(lines, "proxy-authorization") else { return false };
        given.len() == self.expected.len() && given.bytes().zip(&self.expected).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
    }

    async fn connect(&self) -> Result<Box<dyn Io>, String> {
        let open = async {
            let tcp = TcpStream::connect((self.host.as_str(), self.port)).await.map_err(|error| node_connect_error(&error, &self.host, self.port))?;
            let Some(tls) = &self.tls else { return Ok(Box::new(tcp) as Box<dyn Io>) };
            use tokio_rustls::rustls::pki_types::ServerName;
            let name = match self.host.parse::<std::net::IpAddr>() {
                Ok(ip) => ServerName::IpAddress(ip.into()),
                Err(_) => ServerName::try_from(self.host.clone()).map_err(|error| error.to_string())?,
            };
            let stream = tokio_rustls::TlsConnector::from(tls.clone()).connect(name, tcp).await.map_err(|error| error.to_string())?;
            Ok(Box::new(stream) as Box<dyn Io>)
        };
        match tokio::time::timeout(Duration::from_millis(CONNECT_MS), open).await {
            Ok(result) => result,
            Err(_) => Err("timed out connecting to the upstream proxy".into()),
        }
    }

    async fn tunnel(&self, client: &mut Client, target: &str, forwarded: &[String], remint: Option<Option<String>>) -> Result<(Box<dyn Io>, Head, String), Fail> {
        let value = client.meanwhile(self.minter.mint(remint)).await.map_err(Fail::Mint)?;
        if client.gone {
            return Err(Fail::Gone);
        }
        let mut upstream = client.meanwhile(self.connect()).await.map_err(Fail::Other)?;
        if client.gone {
            return Err(Fail::Gone);
        }
        let mut request = latin1(&format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n"));
        request.extend_from_slice(format!("Proxy-Authorization: {value}\r\n").as_bytes());
        request.extend(latin1(&format!("{}\r\n", joined(forwarded))));
        let head = client
            .meanwhile(async {
                upstream.write_all(&request).await.map_err(|error| error.to_string())?;
                read_head_within(&mut upstream, UPSTREAM_HEAD_MAX, Vec::new(), UPSTREAM_HEAD_MS).await
            })
            .await
            .map_err(Fail::Other)?;
        if client.gone {
            return Err(Fail::Gone);
        }
        Ok((upstream, head, value))
    }

    async fn failed(&self, client: &mut Client, fail: Fail, what: &str) {
        let (line, body) = match fail {
            Fail::Gone => return,
            _ if client.gone => return,
            Fail::Mint(message) => (message, "proxy authorization could not be obtained (see the runner log)\n"),
            Fail::Other(message) => (format!("upstream proxy connection failed: {}", redact(&message)), "upstream proxy connection failed (see the runner log)\n"),
        };
        self.status(&format!("{line} ({} answered 502)", shown(what)));
        end_with(&mut client.stream, &plain_response(502, "Bad Gateway", body)).await;
    }

    async fn withheld(&self, client: &mut Client, what: &str, code: u16) {
        self.status(&format!("upstream response to {} (status {code}) reflected the minted Proxy-Authorization in its head; withheld, answering the client 502", shown(what)));
        end_with(&mut client.stream, &plain_response(502, "Bad Gateway", "upstream proxy response withheld: its head reflected the runner-minted Proxy-Authorization (see the runner log)\n")).await;
    }

    async fn connect_request(&self, client: &mut Client, target: &str, request: &Head) {
        let forwarded = keep(&request.header_lines, &["user-agent"]);
        let opened = async {
            let (mut upstream, mut head, mut value) = self.tunnel(client, target, &forwarded, None).await?;
            let mut code = status(&head);
            if code == 407 {
                let challenge = usable_challenge(header(&head.header_lines, "proxy-authenticate"));
                drop(upstream);
                self.debug(&format!("upstream answered 407 for CONNECT {target}; re-minting once"));
                (upstream, head, value) = self.tunnel(client, target, &forwarded, Some(challenge)).await?;
                code = status(&head);
            }
            Ok::<_, Fail>((upstream, head, value, code))
        };
        let (mut upstream, head, value, code) = match opened.await {
            Ok(opened) => opened,
            Err(fail) => return self.failed(client, fail, &format!("CONNECT {target}")).await,
        };
        if code != 200 && reflects(&head, &value) {
            drop(upstream);
            return self.withheld(client, &format!("CONNECT {target}"), code).await;
        }
        if code == 407 {
            drop(upstream);
            self.status(&format!("upstream proxy rejected the minted Proxy-Authorization for {} ({}); answering the client 502", shown(&format!("CONNECT {target}")), shown(&head.start_line)));
            return end_with(&mut client.stream, &plain_response(502, "Bad Gateway", "upstream proxy rejected the runner-minted Proxy-Authorization (407); see the runner log\n")).await;
        }
        if code < 100 {
            drop(upstream);
            self.status(&format!("upstream proxy sent an unparseable reply to CONNECT {}; answering the client 502", shown(target)));
            return end_with(&mut client.stream, &plain_response(502, "Bad Gateway", "unparseable reply from upstream proxy\n")).await;
        }
        if code == 200 {
            self.debug(&format!("tunnel established: CONNECT {target}"));
            let mut ready = b"HTTP/1.1 200 Connection Established\r\n\r\n".to_vec();
            ready.extend_from_slice(&head.rest);
            if client.stream.write_all(&ready).await.is_err() {
                return;
            }
            let held = std::mem::take(&mut client.buffered);
            if !held.is_empty() && upstream.write_all(&held).await.is_err() {
                return;
            }
            let _ = tokio::io::copy_bidirectional(&mut client.stream, &mut upstream).await;
            return;
        }
        drop(upstream);
        self.status(&format!("upstream proxy refused CONNECT {}: {}", shown(target), shown(&head.start_line)));
        let mut drop_names = vec!["connection", "proxy-connection", "keep-alive", "transfer-encoding", "content-length"];
        drop_names.extend(PROXY_AUTH_RESPONSE_HEADERS);
        let lines = drop_named(&head.header_lines, &drop_names);
        let answer = latin1(&format!("{}\r\n{}Content-Length: 0\r\nConnection: close\r\n\r\n", head.start_line, joined(&lines)));
        end_with(&mut client.stream, &answer).await;
    }

    async fn plain_request(&self, client: &mut Client, request: &Head) {
        let what = "plain HTTP request";
        let lines = drop_named(&request.header_lines, &["proxy-authorization", "proxy-connection", "connection", "keep-alive", "upgrade", "te", "trailer", "max-forwards"]);
        let declared: usize = header(&request.header_lines, "content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let value = match client.meanwhile(self.minter.mint(None)).await {
            Ok(value) => value,
            Err(message) => return self.failed(client, Fail::Mint(message), what).await,
        };
        if client.gone {
            return;
        }
        let upstream = match client.meanwhile(self.connect()).await {
            Ok(upstream) => upstream,
            Err(message) => return self.failed(client, Fail::Other(message), what).await,
        };
        if client.gone {
            return;
        }
        let (mut up_read, mut up_write) = tokio::io::split(upstream);
        let mut head_bytes = latin1(&format!("{}\r\n{}", request.start_line, joined(&lines)));
        head_bytes.extend_from_slice(format!("Proxy-Authorization: {value}\r\n").as_bytes());
        head_bytes.extend_from_slice(b"Connection: close\r\n\r\n");
        if let Err(error) = up_write.write_all(&head_bytes).await {
            return self.failed(client, Fail::Other(error.to_string()), what).await;
        }
        let mut body = (declared > 0).then_some(Body { remaining: declared, warned: false });
        if let Some(body) = body.as_mut() {
            let held = std::mem::take(&mut client.buffered);
            body.feed(&held, &mut up_write, &self.log).await;
        }
        let mut initial = Vec::new();
        let mut interim = 0;
        let mut head = loop {
            let read = self.pumping(client, &mut body, &mut up_write, read_head_within(&mut up_read, UPSTREAM_HEAD_MAX, std::mem::take(&mut initial), UPSTREAM_HEAD_MS)).await;
            let head = match read {
                Ok(head) => head,
                Err(message) => return self.failed(client, Fail::Other(message), what).await,
            };
            let code = status(&head);
            if !(100..200).contains(&code) || code == 101 {
                break head;
            }
            if client.gone {
                return;
            }
            if reflects(&head, &value) {
                return self.withheld(client, "a plain HTTP request", code).await;
            }
            interim += 1;
            if interim > MAX_INTERIM {
                self.status(&format!("upstream sent more than {MAX_INTERIM} interim responses to a plain HTTP request; answering the client 502"));
                return end_with(&mut client.stream, &plain_response(502, "Bad Gateway", "too many interim responses from upstream\n")).await;
            }
            let shown_lines = drop_named(&head.header_lines, &PROXY_AUTH_RESPONSE_HEADERS);
            if client.stream.write_all(&latin1(&format!("{}\r\n{}\r\n", head.start_line, joined(&shown_lines)))).await.is_err() {
                return;
            }
            initial = head.rest;
        };
        if client.gone {
            return;
        }
        let code = status(&head);
        if reflects(&head, &value) {
            return self.withheld(client, "a plain HTTP request", code).await;
        }
        if code == 407 {
            self.status(&format!(
                "upstream answered 407 to a plain HTTP request ({}); it may have come from the destination site rather than the proxy, and re-mint is only attempted for CONNECT tunnels; answering the client 502",
                shown(&head.start_line)
            ));
            return end_with(
                &mut client.stream,
                &plain_response(502, "Bad Gateway", "upstream answered 407 (Proxy Authentication Required) to a plain HTTP request; it may have come from the destination site rather than the proxy; see the runner log\n"),
            )
            .await;
        }
        if code < 100 {
            self.status("upstream proxy sent an unparseable reply to a plain HTTP request; answering the client 502");
            return end_with(&mut client.stream, &plain_response(502, "Bad Gateway", "unparseable reply from upstream proxy\n")).await;
        }
        if code >= 400 {
            self.status(&format!("upstream answered {} to a plain HTTP request; error body withheld from the client", shown(&head.start_line)));
            let mut drop_names = vec!["connection", "proxy-connection", "keep-alive", "transfer-encoding", "content-length"];
            drop_names.extend(PROXY_AUTH_RESPONSE_HEADERS);
            let lines = drop_named(&head.header_lines, &drop_names);
            return end_with(&mut client.stream, &latin1(&format!("{}\r\n{}Content-Length: 0\r\nConnection: close\r\n\r\n", head.start_line, joined(&lines)))).await;
        }
        let mut drop_names = vec!["connection", "proxy-connection", "keep-alive"];
        drop_names.extend(PROXY_AUTH_RESPONSE_HEADERS);
        let lines = drop_named(&head.header_lines, &drop_names);
        let mut answer = latin1(&format!("{}\r\n{}Connection: close\r\n\r\n", head.start_line, joined(&lines)));
        answer.append(&mut head.rest);
        if client.stream.write_all(&answer).await.is_err() {
            return;
        }
        // `F.pipe(o)`: the response streams to the client, which keeps
        // feeding the declared body; a client that is gone destroys upstream.
        let mut up_chunk = [0u8; 16_384];
        let mut client_chunk = [0u8; 16_384];
        let mut reading = !client.gone;
        loop {
            tokio::select! {
                read = up_read.read(&mut up_chunk) => match read {
                    Ok(0) | Err(_) => return end_with(&mut client.stream, b"").await,
                    Ok(n) => if client.stream.write_all(&up_chunk[..n]).await.is_err() { return },
                },
                read = client.stream.read(&mut client_chunk), if reading => match read {
                    // A half-closed client still takes the response.
                    Ok(0) => reading = false,
                    Err(_) => return,
                    Ok(n) => if let Some(body) = body.as_mut() { body.feed(&client_chunk[..n], &mut up_write, &self.log).await },
                },
            }
        }
    }

    async fn pumping<T, W: AsyncWrite + Unpin>(&self, client: &mut Client, body: &mut Option<Body>, upstream: &mut W, op: impl Future<Output = T>) -> T {
        let Some(body) = body.as_mut() else { return client.meanwhile(op).await };
        tokio::pin!(op);
        let mut chunk = [0u8; 16_384];
        loop {
            let reading = !client.gone;
            tokio::select! {
                out = &mut op => return out,
                read = client.stream.read(&mut chunk), if reading => match read {
                    Ok(0) | Err(_) => client.gone = true,
                    Ok(n) => body.feed(&chunk[..n], upstream, &self.log).await,
                },
            }
        }
    }

    async fn serve(&self, mut stream: TcpStream, pending: Arc<AtomicUsize>) {
        let read = {
            let mut seen = Vec::new();
            let result = tokio::time::timeout(Duration::from_millis(CLIENT_HEAD_MS), async {
                let mut chunk = [0u8; 8192];
                loop {
                    if seen.windows(4).any(|w| w == b"\r\n\r\n") || seen.len() > CLIENT_HEAD_MAX {
                        return read_head(&mut tokio::io::empty(), CLIENT_HEAD_MAX, seen.clone()).await;
                    }
                    let n = stream.read(&mut chunk).await.map_err(|error| error.to_string())?;
                    if n == 0 {
                        return Err("connection closed before the head was complete".to_string());
                    }
                    seen.extend_from_slice(&chunk[..n]);
                }
            })
            .await
            .unwrap_or_else(|_| Err("timed out waiting for the request/response head".into()));
            pending.fetch_sub(1, Ordering::SeqCst);
            result.map_err(|message| (message, !seen.is_empty()))
        };
        let request = match read {
            Ok(request) => request,
            Err((message, any)) => {
                self.debug(&format!("client: {message}"));
                if any {
                    end_with(&mut stream, &plain_response(400, "Bad Request", "malformed proxy request\n")).await;
                }
                return;
            }
        };
        static HEADER_NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[!#$%&'*+.^_`|~0-9A-Za-z-]+:").unwrap());
        static CONNECT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^CONNECT\s+(\S+)\s+HTTP/1\.[01]$").unwrap());
        static ABSOLUTE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^[A-Z]+\s+http://\S+\s+HTTP/1\.[01]$").unwrap());
        static TRACE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^TRACE\s").unwrap());
        static LENGTH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^content-length:[ \t]*\d{1,15}[ \t]*$").unwrap());
        if has_control(&request.start_line) || request.header_lines.iter().any(|line| has_control(line) || !HEADER_NAME.is_match(line)) {
            return end_with(&mut stream, &plain_response(400, "Bad Request", "malformed header line\n")).await;
        }
        let connect = CONNECT.captures(&request.start_line).map(|c| c[1].to_string());
        let absolute = connect.is_none() && ABSOLUTE.is_match(&request.start_line);
        if connect.is_none() && !absolute {
            return end_with(&mut stream, &plain_response(400, "Bad Request", "this is a forward proxy: expected CONNECT host:port or an absolute-form http:// request\n")).await;
        }
        if !self.authorized(&request.header_lines) {
            self.debug(&format!("client {} without valid loopback credentials \u{2192} 407 challenge", if connect.is_some() { "CONNECT" } else { "request" }));
            return end_with(&mut stream, &challenge_response()).await;
        }
        if absolute && TRACE.is_match(&request.start_line) {
            return end_with(&mut stream, &plain_response(405, "Method Not Allowed", "TRACE is not forwarded by this proxy\n")).await;
        }
        if absolute {
            let lengths = keep(&request.header_lines, &["content-length"]);
            if header(&request.header_lines, "transfer-encoding").is_some() {
                return end_with(&mut stream, &plain_response(501, "Not Implemented", "request bodies with Transfer-Encoding are not forwarded by this proxy; send a Content-Length\n")).await;
            }
            if lengths.len() > 1 || (lengths.len() == 1 && !LENGTH.is_match(&lengths[0])) {
                return end_with(&mut stream, &plain_response(400, "Bad Request", "a forwarded request may carry at most one numeric Content-Length\n")).await;
            }
        }
        let mut client = Client { stream, buffered: request.rest.clone(), gone: false };
        match connect {
            Some(target) => self.connect_request(&mut client, &target, &request).await,
            None => self.plain_request(&mut client, &request).await,
        }
    }
}

fn node_connect_error(error: &std::io::Error, host: &str, port: u16) -> String {
    let code = match error.kind() {
        std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
        std::io::ErrorKind::TimedOut => "ETIMEDOUT",
        std::io::ErrorKind::ConnectionReset => "ECONNRESET",
        _ => match crate::platform::errno(error) {
            Some(65) | Some(113) => "EHOSTUNREACH",
            Some(51) | Some(101) => "ENETUNREACH",
            _ => return format!("getaddrinfo ENOTFOUND {host}"),
        },
    };
    format!("connect {code} {host}:{port}")
}

pub(super) struct Listener {
    pub(super) url: String,
    pub(super) port: u16,
    stop: CancellationToken,
    accept: tokio::task::JoinHandle<()>,
}

impl Listener {
    pub(super) async fn close(self) {
        self.stop.cancel();
        let _ = self.accept.await;
    }
}

pub(super) async fn listen(upstream: &str, minter: Arc<Minter>, tls: Option<Arc<tokio_rustls::rustls::ClientConfig>>, log: Log) -> Result<Listener, String> {
    let url = reqwest::Url::parse(upstream).map_err(|error| format!("Invalid URL: {error}"))?;
    let secure = url.scheme() == "https";
    if url.scheme() != "http" && !secure {
        return Err("the upstream proxy URL must be http:// or https://".into());
    }
    let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_string();
    let port = url.port().unwrap_or(if secure { 443 } else { 80 });
    if !url.username().is_empty() || url.password().is_some() {
        log.line(&format!("[{LOG_LABEL}] note: the upstream proxy URL carries user:password credentials; they are replaced by the minted Proxy-Authorization value on every request to the upstream proxy"));
    }
    let secret = {
        use ring::rand::SecureRandom;
        let mut bytes = [0u8; 24];
        ring::rand::SystemRandom::new().fill(&mut bytes).map_err(|_| "could not draw the listener's credential".to_string())?;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    };
    let expected = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("runner:{secret}"))).into_bytes();
    let tls = if secure { Some(tls.ok_or_else(|| "TLS setup failed".to_string())?) } else { None };
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|error| format!("listen {}: {error}", super::start::errno_name(&error)))?;
    let bound = listener.local_addr().map_err(|error| error.to_string())?.port();
    let shared = Arc::new(Shared { host, port, tls, minter, expected, log: log.clone() });
    let stop = CancellationToken::new();
    let pending = Arc::new(AtomicUsize::new(0));
    let accept = {
        let stop = stop.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = stop.cancelled() => return,
                    accepted = listener.accept() => accepted,
                };
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        shared.status(&format!("listener error: {error}"));
                        continue;
                    }
                };
                if pending.load(Ordering::SeqCst) >= MAX_PENDING {
                    shared.debug("too many connections still sending a request head; refusing one");
                    drop(stream);
                    continue;
                }
                pending.fetch_add(1, Ordering::SeqCst);
                let (shared, pending, stop) = (shared.clone(), pending.clone(), stop.clone());
                tokio::spawn(async move {
                    tokio::select! {
                        _ = stop.cancelled() => {}
                        _ = shared.serve(stream, pending) => {}
                    }
                });
            }
        })
    };
    Ok(Listener { url: format!("http://runner:{secret}@127.0.0.1:{bound}"), port: bound, stop, accept })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Active {
    url: String,
    rewritten: Vec<&'static str>,
    original: BTreeMap<&'static str, String>,
}

static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);

fn rewrite(url: &str, get: &dyn Fn(&str) -> Option<String>, set: &mut dyn FnMut(&str, &str)) -> Active {
    let mut original = BTreeMap::new();
    let mut rewritten = Vec::new();
    for name in PROXY_NAMES {
        let value = get(name);
        if let Some(value) = &value {
            original.insert(name, value.clone());
        }
        if value.is_some_and(|v| !v.is_empty()) {
            set(name, url);
            rewritten.push(name);
        }
    }
    Active { url: url.to_string(), rewritten, original }
}

pub(super) fn active() -> bool {
    ACTIVE.lock().unwrap().is_some()
}

fn original_env(active: Option<&Active>, current: impl Iterator<Item = (String, String)>) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = current.collect();
    if let Some(active) = active {
        for name in PROXY_NAMES {
            if let Some(value) = active.original.get(name) {
                env.insert(name.to_string(), value.clone());
            }
        }
    }
    env
}

fn process_vars() -> impl Iterator<Item = (String, String)> {
    crate::runtime_env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
}

fn command_env() -> Vec<(String, String)> {
    let active = ACTIVE.lock().unwrap().clone();
    let mut env = original_env(active.as_ref(), process_vars());
    env.remove("SELF_HOSTED_RUNNER_POOL_SECRET");
    env.remove("SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET");
    env.into_iter().collect()
}

pub(super) fn session_env() -> Vec<(&'static str, Option<String>)> {
    let Some(active) = ACTIVE.lock().unwrap().clone() else { return Vec::new() };
    session_env_for(&active, &|name| crate::env_registry::process_env(name))
}

fn session_env_for(active: &Active, get: &dyn Fn(&str) -> Option<String>) -> Vec<(&'static str, Option<String>)> {
    let mut env = vec![
        (COMMAND_VARIABLE, None),
        (FILE_VARIABLE, None),
        ("NO_PROXY", get("NO_PROXY")),
        ("no_proxy", get("no_proxy")),
        ("CLAUDE_CODE_ENABLE_PROXY_AUTH_HELPER", None),
        ("ALL_PROXY", None),
        ("all_proxy", None),
    ];
    for name in PROXY_NAMES {
        env.push((name, active.rewritten.contains(&name).then(|| active.url.clone())));
    }
    env
}

pub(super) async fn start(configured: &Configured, log: &Log) -> Result<Listener, String> {
    let minter = Arc::new(Minter::new(configured.source.clone(), &configured.upstream, Box::new(command_env)));
    let tls = crate::api::ca_certs::store::client_config();
    let listener = listen(&configured.upstream, minter, tls, log.clone()).await?;
    let active = rewrite(&listener.url, &|name| crate::runtime_env::var(name).ok(), &mut |name, value| crate::runtime_env::set_var(name, value));
    let named: HashSet<&String> = active.rewritten.iter().filter_map(|name| active.original.get(name)).collect();
    if named.len() > 1 {
        log.line(&format!(
            "[runner:egress-proxy] note: {} named different proxies; all of them now go through the listener to {} (the one this runner resolves for its own traffic)",
            active.rewritten.join("/"),
            redact(&configured.upstream)
        ));
    }
    let rewritten = active.rewritten.join(", ");
    *ACTIVE.lock().unwrap() = Some(active);
    if crate::runtime_env::var("CLAUDE_CODE_ENABLE_PROXY_AUTH_HELPER").is_ok_and(|v| !v.is_empty()) {
        log.line("[runner:egress-proxy] note: CLAUDE_CODE_ENABLE_PROXY_AUTH_HELPER is set on the runner; it is cleared for sessions while --proxy-authorization-* is active (the runner now mints Proxy-Authorization for all proxied traffic, and a session-side proxyAuthHelper header would be refused by the loopback listener)");
    }
    log.line(&format!(
        "[runner:egress-proxy] enabled: minting Proxy-Authorization from the configured {} for every CONNECT to the upstream proxy {}; this runner and its sessions now use the loopback listener 127.0.0.1:{} (rewrote {rewritten})",
        configured.source.kind(),
        redact(&configured.upstream),
        listener.port
    ));
    Ok(listener)
}

pub(super) async fn stop(listener: Listener) {
    listener.close().await;
    *ACTIVE.lock().unwrap() = None;
}

const STANDALONE: &str = "agent_proxy_standalone";
const RUNNER_PROXY_SETTING: &str = "--agent-proxy-url / SELF_HOSTED_RUNNER_AGENT_PROXY_URL";

fn reads_off(value: &str) -> bool {
    matches!(js_trim(value).to_lowercase().as_str(), "0" | "false" | "no" | "off")
}

fn relay_mismatch(server: Option<&serde_json::Map<String, serde_json::Value>>) -> Option<&'static str> {
    let Some(server) = server else { return Some("no_server_config") };
    let text = |name: &str| server.get(name).filter(|v| !v.is_null()).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string));
    let mode = text("CCR_AGENT_PROXY_RELAY_MODE").map(|m| js_trim(&m).to_string());
    match mode.as_deref() {
        Some("selective" | "all") => return Some("hosted_relay"),
        Some(mode) if !mode.is_empty() && mode != "off" && mode != STANDALONE => return Some("unknown_relay_mode"),
        _ => {}
    }
    let enabled = ["CCR_AGENT_PROXY_ENABLED", "CCR_EGRESS_GATEWAY_ENABLED", "CCR_UPSTREAM_PROXY_ENABLED"].iter().any(|name| {
        text(name).is_some_and(|value| {
            let value = js_trim(&value);
            !value.is_empty() && !reads_off(value)
        })
    });
    enabled.then_some("hosted_relay")
}

pub(super) struct Standalone<'a> {
    pub(super) session_id: &'a str,
    pub(super) server_env: Option<&'a serde_json::Map<String, serde_json::Value>>,
    pub(super) runner_proxy_url: Option<String>,
    pub(super) governed_git: bool,
    pub(super) git_config_armed: bool,
    pub(super) egress_listener: bool,
}

pub(super) fn standalone_refusal(s: &Standalone<'_>) -> Option<String> {
    let from_runner = s.runner_proxy_url.is_some();
    let mode = s.server_env.and_then(|env| env.get("CCR_AGENT_PROXY_RELAY_MODE")).and_then(serde_json::Value::as_str);
    if !(mode.is_some_and(|m| js_trim(m) == STANDALONE) || from_runner) {
        return None;
    }
    let id = s.session_id;
    let setting = RUNNER_PROXY_SETTING;
    if let Some(why) = from_runner.then(|| relay_mismatch(s.server_env)).flatten() {
        let what = match why {
            "hosted_relay" => "This environment sends sessions through Anthropic's relay",
            "unknown_relay_mode" => "This environment names a relay mode this runner does not recognize",
            _ => "The server sent no session config to check the relay mode against",
        };
        return Some(format!("Session {id}: {what}, so a runner started with {setting} can't run it. Remove {setting} from this runner, or change the environment's relay mode"));
    }
    if s.governed_git && !s.git_config_armed {
        return Some(format!(
            "Session {id} uses Anthropic-managed git (governed git) through your self-hosted agent proxy without its git setup, which this runner refuses: without it, git would not trust the proxy's route to GitHub"
        ));
    }
    if s.egress_listener {
        return Some(if from_runner {
            format!("Session {id} routes through the proxy that {setting} names, which this runner cannot combine with its --proxy-authorization-command / --proxy-authorization-file egress listener: the session would reach that proxy without the listener. Start this runner with only one of {setting} and --proxy-authorization-command / --proxy-authorization-file")
        } else {
            format!("Session {id} routes through your self-hosted agent proxy, as the pool's relay mode asks, which this runner cannot combine with its --proxy-authorization-command / --proxy-authorization-file egress listener: the session would reach that proxy without the listener. Run this pool's sessions on a runner started with {setting} and without --proxy-authorization-command / --proxy-authorization-file, or change the pool's relay mode")
        });
    }
    None
}

#[cfg(test)]
mod tests;
