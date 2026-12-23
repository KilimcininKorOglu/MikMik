use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::server::TlsStream;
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

/// Decides from the method, the target and the headers alone. It gives the
/// largest body to read, or the refusal to send without reading the body.
pub type Admission = Arc<dyn Fn(&str, &str, &Headers) -> Result<usize, Response> + Send + Sync>;

/// Protection for a server that callers without a credential can reach.
#[derive(Clone)]
pub struct Guard {
    pub admit: Admission,
    /// The longest wait for a TLS handshake and for the rest of a request head.
    pub head_timeout: Duration,
    /// The longest wait for the first byte of a request.
    pub idle_timeout: Duration,
    /// The longest wait for a complete body.
    pub body_timeout: Duration,
}

pub async fn serve(
    hostname: &str,
    port: u16,
    tls: Option<tokio_rustls::TlsAcceptor>,
    max_body: usize,
    handler: Handler,
) -> Result<Server, String> {
    listen(hostname, port, tls, max_body, None, handler).await
}

pub async fn serve_guarded(
    hostname: &str,
    port: u16,
    tls: Option<tokio_rustls::TlsAcceptor>,
    guard: Guard,
    handler: Handler,
) -> Result<Server, String> {
    listen(hostname, port, tls, 0, Some(guard), handler).await
}

async fn accept_tls(acceptor: &tokio_rustls::TlsAcceptor, stream: TcpStream, limit: Option<Duration>) -> Option<TlsStream<TcpStream>> {
    let accepting = acceptor.accept(stream);
    match limit {
        Some(limit) => tokio::time::timeout(limit, accepting).await.ok()?.ok(),
        None => accepting.await.ok(),
    }
}

async fn listen(
    hostname: &str,
    port: u16,
    tls: Option<tokio_rustls::TlsAcceptor>,
    max_body: usize,
    guard: Option<Guard>,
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
            let guard = guard.clone();
            tokio::spawn(async move {
                let limit = guard.as_ref().map(|guard| guard.head_timeout);
                let conn = Conn { handler, pending, cut, refuse, scheme, default_host, peer: peer.ip(), max_body, guard };
                match tls {
                    Some(acceptor) => {
                        if let Some(stream) = accept_tls(&acceptor, stream, limit).await {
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
    guard: Option<Guard>,
}

struct Head {
    method: String,
    target: String,
    headers: Headers,
    framing: Framing,
    close: bool,
}

#[derive(Clone, Copy)]
enum Framing {
    Empty,
    Length(usize),
    Chunked,
}

/// Reads how the body is delimited. A request that says it in two ways, or in a
/// way that a proxy in front of the server can read differently, is refused:
/// the two would split one connection into different requests (RFC 9112, 6.3).
fn framing(headers: &Headers) -> Option<Framing> {
    match (headers.get("transfer-encoding"), headers.get("content-length")) {
        (None, None) => Some(Framing::Empty),
        (Some(coding), None) => coding.eq_ignore_ascii_case("chunked").then_some(Framing::Chunked),
        (None, Some(length)) if length.bytes().all(|byte| byte.is_ascii_digit()) => length.parse().ok().map(Framing::Length),
        _ => None,
    }
}

fn parse_request_line(line: &str) -> Option<(&str, &str, &str)> {
    let mut parts = line.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    let whole = parts.next().is_none() && version.starts_with("HTTP/1.") && !method.is_empty() && !target.is_empty();
    whole.then_some((method, target, version))
}

fn parse_header(line: &str) -> Option<(String, String)> {
    let (name, value) = line.split_once(':')?;
    let token = !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte));
    let one_line = !value.contains(['\r', '\n', '\0']);
    (token && one_line).then(|| (name.to_ascii_lowercase(), value.trim().to_string()))
}

fn parse_head(raw: &[u8]) -> Option<Head> {
    let text = std::str::from_utf8(raw).ok()?;
    let mut lines = text.split("\r\n");
    let (method, target, version) = parse_request_line(lines.next()?)?;
    let headers = Headers(lines.filter(|line| !line.is_empty()).map(parse_header).collect::<Option<Vec<_>>>()?);
    let framing = framing(&headers)?;
    let connection = headers.get("connection").unwrap_or_default().to_ascii_lowercase();
    let close = if version == "HTTP/1.0" { !connection.contains("keep-alive") } else { connection.contains("close") };
    Some(Head { method: method.to_string(), target: target.to_string(), headers, framing, close })
}

enum Taken {
    Body(Vec<u8>),
    Skipped,
    Gone,
}

fn origin_form(target: &str) -> String {
    if target.starts_with('/') {
        return target.to_string();
    }
    match reqwest::Url::parse(target) {
        Ok(url) => format!("{}{}", url.path(), url.query().map(|query| format!("?{query}")).unwrap_or_default()),
        Err(_) => format!("/{target}"),
    }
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
        409 => "Conflict",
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
        while self.exchange(&mut reader, &mut writer, &mut buffer).await {}
    }

    /// Serves one request. False ends the connection.
    async fn exchange<R, W>(&self, reader: &mut R, writer: &mut W, buffer: &mut Vec<u8>) -> bool
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let head = match self.await_head(reader, buffer).await {
            Ok(head) => head,
            Err(None) => return false,
            Err(Some(status)) => {
                let refusal = format!("HTTP/1.1 {status} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", reason(status));
                let _ = writer.write_all(refusal.as_bytes()).await;
                return false;
            }
        };
        let max_body = match self.admitted(&head) {
            Ok(max_body) => max_body,
            Err(refusal) => {
                write_response(writer, refusal, true, head.method == "HEAD", &self.cut, &self.cut).await;
                let _ = writer.shutdown().await;
                linger(reader).await;
                return false;
            }
        };
        let (body, body_skipped) = match self.await_body(head.framing, max_body, reader, buffer).await {
            Taken::Body(body) => (body, false),
            Taken::Skipped => (Vec::new(), true),
            Taken::Gone => return false,
        };
        let close = head.close || body_skipped;
        let head_only = head.method == "HEAD";
        let signal = self.cut.child_token();
        let request = self.request(head, body, body_skipped, signal.clone());
        self.pending.fetch_add(1, Ordering::SeqCst);
        let guard = PendingGuard(self.pending.clone());
        let Some(response) = self.answer(request, reader, buffer, &signal).await else { return false };
        let written = write_response(writer, response, close, head_only, &self.cut, &signal).await;
        drop(guard);
        if !written || close || signal.is_cancelled() {
            let _ = writer.shutdown().await;
            if body_skipped {
                linger(reader).await;
            }
            return false;
        }
        true
    }

    fn admitted(&self, head: &Head) -> Result<usize, Response> {
        match &self.guard {
            Some(guard) => (guard.admit)(&head.method, &head.target, &head.headers),
            None => Ok(self.max_body),
        }
    }

    async fn await_head<R: AsyncRead + Unpin + Send>(&self, reader: &mut R, buffer: &mut Vec<u8>) -> Result<Head, Option<u16>> {
        let Some(guard) = &self.guard else { return self.read_head(reader, buffer).await };
        if buffer.is_empty() && !tokio::time::timeout(guard.idle_timeout, self.read_head_part(reader, buffer)).await.unwrap_or(false) {
            return Err(None);
        }
        tokio::time::timeout(guard.head_timeout, self.read_head(reader, buffer)).await.unwrap_or(Err(None))
    }

    async fn await_body<R: AsyncRead + Unpin + Send>(&self, framing: Framing, max: usize, reader: &mut R, buffer: &mut Vec<u8>) -> Taken {
        let reading = read_body(framing, max, reader, buffer);
        match &self.guard {
            Some(guard) => tokio::time::timeout(guard.body_timeout, reading).await.unwrap_or(Taken::Gone),
            None => reading.await,
        }
    }

    /// An error holds the status to refuse with, or none when the client left.
    async fn read_head<R: AsyncRead + Unpin + Send>(&self, reader: &mut R, buffer: &mut Vec<u8>) -> Result<Head, Option<u16>> {
        let end = loop {
            if let Some(end) = find_head_end(buffer) {
                break end;
            }
            if buffer.len() > MAX_HEAD {
                return Err(Some(431));
            }
            if !self.read_head_part(reader, buffer).await {
                return Err(None);
            }
        };
        let head = parse_head(&buffer[..end]).ok_or(Some(400))?;
        buffer.drain(..end + 4);
        Ok(head)
    }

    async fn read_head_part<R: AsyncRead + Unpin + Send>(&self, reader: &mut R, buffer: &mut Vec<u8>) -> bool {
        let mut chunk = [0u8; 8192];
        let read = tokio::select! {
            _ = self.cut.cancelled() => return false,
            _ = self.refuse.cancelled(), if buffer.is_empty() => return false,
            read = reader.read(&mut chunk) => read,
        };
        match read {
            Ok(0) | Err(_) => false,
            Ok(count) => {
                buffer.extend_from_slice(&chunk[..count]);
                true
            }
        }
    }

    fn request(&self, head: Head, body: Vec<u8>, body_skipped: bool, signal: CancellationToken) -> Request {
        let host = head.headers.get("host").filter(|host| !host.is_empty()).unwrap_or_else(|| self.default_host.clone());
        Request {
            url: format!("{}://{host}{}", self.scheme, origin_form(&head.target)),
            method: head.method,
            headers: head.headers,
            body,
            peer: Some(self.peer),
            signal,
            body_skipped,
        }
    }

    async fn answer<R: AsyncRead + Unpin + Send>(
        &self,
        request: Request,
        reader: &mut R,
        buffer: &mut Vec<u8>,
        signal: &CancellationToken,
    ) -> Option<Response> {
        let mut answer = (self.handler)(request);
        loop {
            let mut chunk = [0u8; 4096];
            tokio::select! {
                biased;
                _ = self.cut.cancelled() => { signal.cancel(); return None; }
                response = &mut answer => return Some(response),
                read = reader.read(&mut chunk), if !signal.is_cancelled() => match read {
                    Ok(0) | Err(_) => signal.cancel(),
                    Ok(count) => buffer.extend_from_slice(&chunk[..count]),
                },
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

async fn read_body<R: AsyncRead + Unpin>(framing: Framing, max: usize, reader: &mut R, buffer: &mut Vec<u8>) -> Taken {
    match framing {
        Framing::Empty => Taken::Body(Vec::new()),
        Framing::Chunked => read_chunked(reader, buffer, max).await.map_or(Taken::Skipped, Taken::Body),
        Framing::Length(length) if length > max => Taken::Skipped,
        Framing::Length(length) => match fill(reader, buffer, length).await {
            Some(()) => Taken::Body(buffer.drain(..length).collect()),
            None => Taken::Gone,
        },
    }
}

/// Discards what a refused client still sends. A close with unread bytes would
/// reset the connection, and the client could lose the refusal.
async fn linger<R: AsyncRead + Unpin>(reader: &mut R) {
    let discard = async {
        let mut chunk = [0u8; 8192];
        while matches!(reader.read(&mut chunk).await, Ok(count) if count > 0) {}
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), discard).await;
}

/// Reads until the buffer holds `wanted` bytes.
async fn fill<R: AsyncRead + Unpin>(reader: &mut R, buffer: &mut Vec<u8>, wanted: usize) -> Option<()> {
    while buffer.len() < wanted {
        let mut chunk = vec![0u8; (wanted - buffer.len()).min(65536)];
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(count) => buffer.extend_from_slice(&chunk[..count]),
        }
    }
    Some(())
}

/// Takes one line of a chunked body. A line is held to the size of a head, so
/// a client cannot grow the buffer with a line that never ends.
async fn read_line<R: AsyncRead + Unpin>(reader: &mut R, buffer: &mut Vec<u8>) -> Option<String> {
    loop {
        if let Some(end) = buffer.windows(2).position(|window| window == b"\r\n") {
            let line = String::from_utf8_lossy(&buffer[..end]).into_owned();
            buffer.drain(..end + 2);
            return Some(line);
        }
        if buffer.len() > MAX_HEAD {
            return None;
        }
        let mut chunk = [0u8; 4096];
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(count) => buffer.extend_from_slice(&chunk[..count]),
        }
    }
}

fn chunk_size(line: &str) -> Option<usize> {
    let size = line.split(';').next()?.trim();
    size.bytes().all(|byte| byte.is_ascii_hexdigit()).then(|| usize::from_str_radix(size, 16).ok()).flatten()
}

async fn skip_trailers<R: AsyncRead + Unpin>(reader: &mut R, buffer: &mut Vec<u8>) -> Option<()> {
    let mut read = 0;
    while read <= MAX_HEAD {
        let line = read_line(reader, buffer).await?;
        if line.is_empty() {
            return Some(());
        }
        read += line.len();
    }
    None
}

async fn read_chunked<R: AsyncRead + Unpin>(reader: &mut R, buffer: &mut Vec<u8>, max: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let size = chunk_size(&read_line(reader, buffer).await?)?;
        if size == 0 {
            return skip_trailers(reader, buffer).await.map(|()| body);
        }
        if size > max - body.len() {
            return None;
        }
        fill(reader, buffer, size + 2).await?;
        if &buffer[size..size + 2] != b"\r\n" {
            return None;
        }
        body.extend_from_slice(&buffer[..size]);
        buffer.drain(..size + 2);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A server that answers 200 and records the path and body of each request
    /// that reaches its handler.
    async fn recording() -> (Server, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let handler: Handler = Arc::new(move |request: Request| {
            let path = request.parsed_url().path().to_string();
            let body = if request.body_skipped { "(skipped)".into() } else { String::from_utf8_lossy(&request.body) };
            record.lock().unwrap().push(format!("{path} {body}"));
            Box::pin(async { Response::text(200, "ok") })
        });
        (serve("127.0.0.1", 0, None, 1024, handler).await.unwrap(), seen)
    }

    async fn exchange(port: u16, raw: &[u8]) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        // The server can refuse and close before it has read everything.
        let _ = stream.write_all(raw).await;
        let mut answer = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut answer)).await;
        let _ = read.expect("the server ends the connection");
        String::from_utf8_lossy(&answer).into_owned()
    }

    // RFC 9112, 6.3: a proxy that trusts one header and a server that trusts
    // the other would disagree on where the next request starts.
    #[tokio::test]
    async fn a_request_with_an_ambiguous_body_length_reaches_no_handler() {
        let (server, seen) = recording().await;
        let smuggled = "0\r\n\r\nGET /smuggled HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n";
        for framing in [
            "Content-Length: 5\r\nTransfer-Encoding: chunked",
            "Transfer-Encoding: chunked\r\nContent-Length: 5",
            "Content-Length: 5\r\nContent-Length: 6",
            "Content-Length: +5",
            "Content-Length: 5x",
            "Content-Length: 99999999999999999999999999",
            "Transfer-Encoding: xchunked",
            "Transfer-Encoding: chunked, identity",
            "Transfer-Encoding\t: chunked",
            "X-Note: a\nTransfer-Encoding: chunked",
        ] {
            let answer = exchange(server.port, format!("POST /first HTTP/1.1\r\nHost: a\r\n{framing}\r\n\r\n{smuggled}").as_bytes()).await;
            assert!(answer.starts_with("HTTP/1.1 400 "), "{framing:?}: {answer}");
            assert_eq!(answer.matches("HTTP/1.1 ").count(), 1, "{framing:?}: {answer}");
        }
        assert_eq!(*seen.lock().unwrap(), Vec::<String>::new());
        server.stop_now();
    }

    #[tokio::test]
    async fn a_chunked_body_with_a_trailer_leaves_the_next_request_whole() {
        let (server, seen) = recording().await;
        let raw = "POST /first HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: Chunked\r\n\r\n3\r\nabc\r\n2;x=1\r\nde\r\n0\r\nX-Sum: 1\r\n\r\nPOST /second HTTP/1.1\r\nHost: a\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi";
        let answer = exchange(server.port, raw.as_bytes()).await;
        assert_eq!(answer.matches("HTTP/1.1 200 ").count(), 2, "{answer}");
        assert_eq!(*seen.lock().unwrap(), ["/first abcde", "/second hi"]);
        server.stop_now();
    }

    // A chunk size near the integer limit wrapped around the size check, and a
    // size line without an end grew the buffer for as long as the client sent.
    #[tokio::test]
    async fn a_malformed_or_endless_chunk_ends_the_connection_without_its_bytes() {
        let (server, seen) = recording().await;
        let endless = format!("1\r\na\r\n{}", "0".repeat(256 * 1024));
        for body in ["1\r\na\r\nffffffffffffffff\r\nb", "1\r\nab\r\n0\r\n\r\n", "+1\r\na\r\n0\r\n\r\n", endless.as_str()] {
            let raw = format!("POST /chunked HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n{body}");
            exchange(server.port, raw.as_bytes()).await;
        }
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen, ["/chunked (skipped)"; 4]);
        server.stop_now();
    }

    // A caller without a credential must not hold a connection for as long as
    // it likes. `exchange` fails when the server keeps the connection.
    #[tokio::test]
    async fn a_guarded_server_cuts_a_client_that_stops_sending() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let handler: Handler = Arc::new(move |request: Request| {
            record.lock().unwrap().push(request.body);
            Box::pin(async { Response::text(200, "ok") })
        });
        let limit = Duration::from_millis(200);
        let guard = Guard { admit: Arc::new(|_, _, _| Ok(8)), head_timeout: limit, idle_timeout: limit, body_timeout: limit };
        let server = serve_guarded("127.0.0.1", 0, None, guard, handler).await.unwrap();
        for raw in ["", "GET / HTTP/1.1\r\nHost: a\r\n", "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\n\r\nab"] {
            assert_eq!(exchange(server.port, raw.as_bytes()).await, "", "{raw:?}");
        }
        assert_eq!(*seen.lock().unwrap(), Vec::<Vec<u8>>::new());
        let whole = "POST / HTTP/1.1\r\nHost: a\r\nConnection: close\r\nContent-Length: 2\r\n\r\nab";
        assert!(exchange(server.port, whole.as_bytes()).await.starts_with("HTTP/1.1 200 "));
        assert_eq!(*seen.lock().unwrap(), [b"ab".to_vec()]);
        server.stop_now();
    }
}
