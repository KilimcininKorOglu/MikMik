use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const MAX_HEAD: usize = 16 * 1024;

#[derive(Clone, Debug, Default)]
pub struct Headers(Vec<(String, String)>);

impl Headers {
    pub fn new() -> Self {
        Headers(Vec::new())
    }

    pub fn get(&self, name: &str) -> Option<String> {
        let name = name.to_ascii_lowercase();
        let values: Vec<&str> = self.0.iter().filter(|(key, _)| *key == name).map(|(_, value)| value.as_str()).collect();
        (!values.is_empty()).then(|| values.join(", "))
    }

    pub fn has(&self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        self.0.iter().any(|(key, _)| *key == name)
    }

    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        let name = name.to_ascii_lowercase();
        let value = value.into();
        if let Some(index) = self.0.iter().position(|(key, _)| *key == name) {
            self.0[index].1 = value;
            let mut seen = false;
            self.0.retain(|(key, _)| {
                if *key != name {
                    return true;
                }
                let keep = !seen;
                seen = true;
                keep
            });
        } else {
            self.0.push((name, value));
        }
    }

    pub fn append(&mut self, name: &str, value: impl Into<String>) {
        let name = name.to_ascii_lowercase();
        let value = value.into();
        match self.0.iter_mut().find(|(key, _)| *key == name) {
            Some(entry) if name != "set-cookie" => {
                entry.1 = format!("{}, {value}", entry.1);
            }
            _ => self.0.push((name, value)),
        }
    }

    pub fn delete(&mut self, name: &str) {
        let name = name.to_ascii_lowercase();
        self.0.retain(|(key, _)| *key != name);
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(key, value)| (key.as_str(), value.as_str()))
    }
}

pub enum Body {
    Empty,
    Full(Vec<u8>),
    Stream(BoxStream<'static, Result<Vec<u8>, String>>),
}

pub struct Request {
    pub method: String,
    pub url: String,
    pub headers: Headers,
    pub body: Vec<u8>,
    pub peer: Option<IpAddr>,
    pub signal: CancellationToken,
    pub body_skipped: bool,
}

impl Request {
    pub fn parsed_url(&self) -> reqwest::Url {
        reqwest::Url::parse(&self.url).unwrap_or_else(|_| reqwest::Url::parse("http://localhost/").expect("static URL"))
    }
}

pub struct Response {
    pub status: u16,
    pub status_text: Option<String>,
    pub headers: Headers,
    pub body: Body,
}

impl Response {
    pub fn text(status: u16, text: impl Into<String>) -> Response {
        let mut headers = Headers::new();
        headers.set("content-type", "text/plain;charset=utf-8");
        Response { status, status_text: None, headers, body: Body::Full(text.into().into_bytes()) }
    }

    pub fn empty(status: u16) -> Response {
        Response { status, status_text: None, headers: Headers::new(), body: Body::Empty }
    }

    pub fn json(status: u16, value: &serde_json::Value) -> Response {
        Response::json_text(status, value.to_string())
    }

    pub fn json_text(status: u16, text: String) -> Response {
        let mut headers = Headers::new();
        headers.set("content-type", "application/json;charset=utf-8");
        Response { status, status_text: None, headers, body: Body::Full(text.into_bytes()) }
    }

    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Response {
        self.headers.set(name, value);
        self
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub async fn bytes(self) -> Vec<u8> {
        match self.body {
            Body::Empty => Vec::new(),
            Body::Full(bytes) => bytes,
            Body::Stream(mut stream) => {
                let mut out = Vec::new();
                while let Some(Ok(chunk)) = stream.next().await {
                    out.extend_from_slice(&chunk);
                }
                out
            }
        }
    }
}

pub type Handler = Arc<dyn Fn(Request) -> BoxFuture<'static, Response> + Send + Sync>;

pub struct Server {
    pub hostname: String,
    pub port: u16,
    pending: Arc<AtomicUsize>,
    refuse: CancellationToken,
    cut: CancellationToken,
}

pub fn bind_error(port: u16, error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::AddrInUse => format!("Failed to start server. Is port {port} in use?"),
        _ => format!("Failed to start server: {error}"),
    }
}

impl Server {
    pub fn pending_requests(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }

    pub fn stop_now(&self) {
        self.refuse.cancel();
        self.cut.cancel();
    }

    pub async fn stop_gracefully(&self) {
        self.refuse.cancel();
        while self.pending_requests() > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

pub async fn serve(
    hostname: &str,
    port: u16,
    tls: Option<tokio_rustls::TlsAcceptor>,
    max_body: usize,
    handler: Handler,
) -> Result<Server, String> {
    let bind_host = hostname.trim_start_matches('[').trim_end_matches(']');
    let listener = TcpListener::bind((bind_host, port)).await.map_err(|error| bind_error(port, &error))?;
    let local = listener.local_addr().map_err(|error| bind_error(port, &error))?;
    let pending = Arc::new(AtomicUsize::new(0));
    let refuse = CancellationToken::new();
    let cut = CancellationToken::new();
    let scheme = if tls.is_some() { "https" } else { "http" };
    let accept_pending = pending.clone();
    let accept_refuse = refuse.clone();
    let accept_cut = cut.clone();
    let default_host = format!("{}:{}", display_host(local), local.port());
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = accept_refuse.cancelled() => break,
                accepted = listener.accept() => accepted,
            };
            let Ok((stream, peer)) = accepted else { continue };
            let _ = stream.set_nodelay(true);
            let handler = handler.clone();
            let pending = accept_pending.clone();
            let cut = accept_cut.clone();
            let refuse = accept_refuse.clone();
            let default_host = default_host.clone();
            let tls = tls.clone();
            tokio::spawn(async move {
                let conn = Conn { handler, pending, cut, refuse, scheme, default_host, peer: peer.ip(), max_body };
                match tls {
                    Some(acceptor) => {
                        if let Ok(stream) = acceptor.accept(stream).await {
                            conn.run(stream).await;
                        }
                    }
                    None => conn.run(stream).await,
                }
            });
        }
    });
    Ok(Server { hostname: hostname.to_string(), port: local.port(), pending, refuse, cut })
}

fn display_host(addr: SocketAddr) -> String {
    match addr.ip() {
        IpAddr::V6(ip) => format!("[{ip}]"),
        IpAddr::V4(ip) => ip.to_string(),
    }
}

struct Conn {
    handler: Handler,
    pending: Arc<AtomicUsize>,
    cut: CancellationToken,
    refuse: CancellationToken,
    scheme: &'static str,
    default_host: String,
    peer: IpAddr,
    max_body: usize,
}

struct Head {
    method: String,
    target: String,
    headers: Headers,
    close: bool,
}

fn parse_head(raw: &[u8]) -> Option<Head> {
    let text = std::str::from_utf8(raw).ok()?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split(' ');
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let version = parts.next()?;
    if parts.next().is_some() || !version.starts_with("HTTP/1.") || method.is_empty() || target.is_empty() {
        return None;
    }
    let mut headers = Headers::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':')?;
        if name.is_empty() || name.contains(' ') {
            return None;
        }
        headers.0.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    let connection = headers.get("connection").unwrap_or_default().to_ascii_lowercase();
    let close = if version == "HTTP/1.0" { !connection.contains("keep-alive") } else { connection.contains("close") };
    Some(Head { method, target, headers, close })
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        499 => "Client Closed Request",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        529 => "Site Overloaded",
        _ => "",
    }
}

fn http_date() -> String {
    chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

impl Conn {
    async fn run<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(self, stream: S) {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut buffer: Vec<u8> = Vec::new();
        loop {
            let head_end = loop {
                if let Some(end) = find_head_end(&buffer) {
                    break Some(end);
                }
                if buffer.len() > MAX_HEAD {
                    let _ = writer.write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                let mut chunk = [0u8; 8192];
                let read = tokio::select! {
                    _ = self.cut.cancelled() => return,
                    _ = self.refuse.cancelled(), if buffer.is_empty() => return,
                    read = reader.read(&mut chunk) => read,
                };
                match read {
                    Ok(0) | Err(_) => break None,
                    Ok(count) => buffer.extend_from_slice(&chunk[..count]),
                }
            };
            let Some(head_end) = head_end else { return };
            let Some(head) = parse_head(&buffer[..head_end]) else {
                let _ = writer.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                return;
            };
            buffer.drain(..head_end + 4);
            let mut close = head.close;
            let length = head.headers.get("content-length").and_then(|value| value.trim().parse::<usize>().ok());
            let chunked = head.headers.get("transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
            let mut body_skipped = false;
            let body = if chunked && length.is_none() {
                match read_chunked(&mut reader, &mut buffer, self.max_body).await {
                    Some(body) => body,
                    None => {
                        body_skipped = true;
                        close = true;
                        Vec::new()
                    }
                }
            } else if let Some(length) = length {
                if length > self.max_body {
                    body_skipped = true;
                    close = true;
                    Vec::new()
                } else {
                    while buffer.len() < length {
                        let mut chunk = vec![0u8; (length - buffer.len()).min(65536)];
                        match reader.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(count) => buffer.extend_from_slice(&chunk[..count]),
                        }
                    }
                    buffer.drain(..length).collect()
                }
            } else {
                Vec::new()
            };
            let host = head.headers.get("host").filter(|host| !host.is_empty()).unwrap_or_else(|| self.default_host.clone());
            let target = if head.target.starts_with('/') {
                head.target.clone()
            } else {
                reqwest::Url::parse(&head.target).map(|url| format!("{}{}", url.path(), url.query().map(|query| format!("?{query}")).unwrap_or_default())).unwrap_or_else(|_| format!("/{}", head.target))
            };
            let signal = self.cut.child_token();
            let request = Request {
                method: head.method.clone(),
                url: format!("{}://{host}{target}", self.scheme),
                headers: head.headers,
                body,
                peer: Some(self.peer),
                signal: signal.clone(),
                body_skipped,
            };
            self.pending.fetch_add(1, Ordering::SeqCst);
            let guard = PendingGuard(self.pending.clone());
            let handler = self.handler.clone();
            let mut answer = Box::pin(handler(request));
            let response = loop {
                let mut chunk = [0u8; 4096];
                tokio::select! {
                    biased;
                    _ = self.cut.cancelled() => { signal.cancel(); break None; }
                    response = &mut answer => break Some(response),
                    read = reader.read(&mut chunk), if !signal.is_cancelled() => match read {
                        Ok(0) | Err(_) => signal.cancel(),
                        Ok(count) => buffer.extend_from_slice(&chunk[..count]),
                    },
                }
            };
            let Some(response) = response else {
                drop(guard);
                return;
            };
            let head_only = head.method == "HEAD";
            let written = write_response(&mut writer, response, close, head_only, &self.cut, &signal).await;
            drop(guard);
            if !written || close || signal.is_cancelled() {
                let _ = writer.shutdown().await;
                return;
            }
        }
    }
}

struct PendingGuard(Arc<AtomicUsize>);

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn read_chunked<R: AsyncRead + Unpin>(reader: &mut R, buffer: &mut Vec<u8>, max: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_end = loop {
            if let Some(end) = buffer.windows(2).position(|window| window == b"\r\n") {
                break end;
            }
            let mut chunk = [0u8; 4096];
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => return None,
                Ok(count) => buffer.extend_from_slice(&chunk[..count]),
            }
        };
        let size_text = String::from_utf8_lossy(&buffer[..line_end]).to_string();
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        buffer.drain(..line_end + 2);
        if body.len() + size > max {
            return None;
        }
        while buffer.len() < size + 2 {
            let mut chunk = [0u8; 8192];
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => return None,
                Ok(count) => buffer.extend_from_slice(&chunk[..count]),
            }
        }
        body.extend_from_slice(&buffer[..size]);
        buffer.drain(..size + 2);
        if size == 0 {
            return Some(body);
        }
    }
}

async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: Response,
    close: bool,
    head_only: bool,
    cut: &CancellationToken,
    signal: &CancellationToken,
) -> bool {
    let Response { status, status_text, mut headers, body } = response;
    let text = status_text.unwrap_or_else(|| reason(status).to_string());
    headers.delete("content-length");
    headers.delete("transfer-encoding");
    headers.delete("connection");
    let mut head = format!("HTTP/1.1 {status} {text}\r\n");
    for (name, value) in headers.iter() {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !headers.has("date") {
        head.push_str(&format!("date: {}\r\n", http_date()));
    }
    if close {
        head.push_str("connection: close\r\n");
    }
    let no_body = status == 204 || status == 304 || (100..200).contains(&status);
    match body {
        Body::Stream(mut stream) if !no_body && !head_only => {
            head.push_str("transfer-encoding: chunked\r\n\r\n");
            if writer.write_all(head.as_bytes()).await.is_err() {
                return false;
            }
            let _ = writer.flush().await;
            loop {
                let next = tokio::select! {
                    _ = cut.cancelled() => return false,
                    _ = signal.cancelled() => return false,
                    next = stream.next() => next,
                };
                match next {
                    Some(Ok(chunk)) if chunk.is_empty() => continue,
                    Some(Ok(chunk)) => {
                        let mut frame = format!("{:x}\r\n", chunk.len()).into_bytes();
                        frame.extend_from_slice(&chunk);
                        frame.extend_from_slice(b"\r\n");
                        if writer.write_all(&frame).await.is_err() || writer.flush().await.is_err() {
                            signal.cancel();
                            return false;
                        }
                    }
                    Some(Err(_)) => return false,
                    None => break,
                }
            }
            writer.write_all(b"0\r\n\r\n").await.is_ok() && writer.flush().await.is_ok()
        }
        body => {
            let bytes = match body {
                Body::Empty | Body::Stream(_) => Vec::new(),
                Body::Full(bytes) => bytes,
            };
            if !no_body {
                head.push_str(&format!("content-length: {}\r\n", bytes.len()));
            }
            head.push_str("\r\n");
            let mut out = head.into_bytes();
            if !no_body && !head_only {
                out.extend_from_slice(&bytes);
            }
            writer.write_all(&out).await.is_ok() && writer.flush().await.is_ok()
        }
    }
}

pub fn tls_acceptor(cert_pem: &str, key_pem: &str) -> Result<tokio_rustls::TlsAcceptor, String> {
    use tokio_rustls::rustls;
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|error| format!("listen.tls.cert: {error}"))?;
    if certs.is_empty() {
        return Err("listen.tls.cert: no certificate found".into());
    }
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).map_err(|error| format!("listen.tls.key: {error}"))?;
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|error| error.to_string())?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

pub fn once(bytes: Vec<u8>) -> BoxStream<'static, Result<Vec<u8>, String>> {
    futures_util::stream::once(async move { Ok(bytes) }).boxed()
}
