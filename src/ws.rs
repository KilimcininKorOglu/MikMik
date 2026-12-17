use anyhow::{anyhow, bail, Result};
use base64::Engine;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::TcpStream;

pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_MESSAGE: usize = 64 << 20;

pub struct Reader {
    stream: ReadHalf<Box<dyn Io>>,
    buffered: Vec<u8>,
    inflate: Option<InflateState>,
}

pub struct Writer {
    stream: WriteHalf<Box<dyn Io>>,
}

struct InflateState {
    window: Vec<u8>,
    takeover: bool,
}

pub enum Incoming {
    Text(String),
    Ping(Vec<u8>),
    Close(Option<(u16, String)>),
}

fn random_bytes<const N: usize>() -> [u8; N] {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; N];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    bytes
}

fn split_url(url: &str) -> Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("ws://")
        .ok_or_else(|| anyhow!("unsupported WebSocket URL: {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().map_err(|_| anyhow!("bad port in {url}"))?),
        None => (authority, 80),
    };
    Ok((host.trim_start_matches('[').trim_end_matches(']').to_string(), port, path.to_string()))
}

const PROXY_NAMES: [&str; 4] = ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"];

fn loopback(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]")
        || host.strip_prefix("127.").is_some_and(|rest| {
            let parts: Vec<&str> = rest.split('.').collect();
            parts.len() == 3 && parts.iter().all(|part| (1..=3).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()))
        })
}

fn no_proxy_value(get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let lower = get("no_proxy").filter(|value| !value.is_empty());
    let upper = get("NO_PROXY").filter(|value| !value.is_empty());
    if lower.as_deref() == Some("*") || upper.as_deref() == Some("*") {
        return Some("*".into());
    }
    match (lower, upper) {
        (Some(lower), Some(upper)) if lower != upper => Some(format!("{lower},{upper}")),
        (lower, upper) => lower.or(upper),
    }
}

fn no_proxy_covers(host: &str, port: u16, no_proxy: &str) -> bool {
    if no_proxy == "*" {
        return true;
    }
    let host = host.to_ascii_lowercase();
    let with_port = format!("{host}:{port}");
    no_proxy.to_ascii_lowercase().split(|c: char| c == ',' || c.is_whitespace()).filter(|entry| !entry.is_empty()).any(|entry| {
        if entry.contains(':') {
            with_port == entry
        } else if let Some(domain) = entry.strip_prefix('.') {
            host == domain || host.ends_with(entry)
        } else {
            host == entry
        }
    })
}

pub(crate) fn proxy_for(host: &str, port: u16, get: &dyn Fn(&str) -> Option<String>) -> Option<reqwest::Url> {
    if loopback(host) {
        return None;
    }
    let value = PROXY_NAMES.iter().find_map(|name| get(name).filter(|value| !value.is_empty()))?;
    let Some(proxy) = reqwest::Url::parse(&value).ok().filter(|url| url.host_str().is_some_and(|host| !host.is_empty())) else {
        crate::api::transport::report_invalid_proxy();
        return None;
    };
    if no_proxy_value(get).is_some_and(|no_proxy| no_proxy_covers(host, port, &no_proxy)) {
        return None;
    }
    Some(proxy)
}

fn proxy_authorization(proxy: &reqwest::Url) -> Option<String> {
    if proxy.username().is_empty() && proxy.password().is_none() {
        return None;
    }
    let decode = |text: &str| {
        let bytes = text.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            let escaped = (bytes[index] == b'%')
                .then(|| bytes.get(index + 1..index + 3))
                .flatten()
                .and_then(|hex| std::str::from_utf8(hex).ok().filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit())))
                .and_then(|hex| u8::from_str_radix(hex, 16).ok());
            match escaped {
                Some(byte) => {
                    out.push(byte);
                    index += 3;
                }
                None => {
                    out.push(bytes[index]);
                    index += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let login = format!("{}:{}", decode(proxy.username()), decode(proxy.password().unwrap_or_default()));
    Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(login)))
}

async fn tcp(host: &str, port: u16) -> Result<Box<dyn Io>> {
    let stream = TcpStream::connect((host, port)).await?;
    let _ = stream.set_nodelay(true);
    Ok(Box::new(stream))
}

pub(crate) async fn open(host: &str, port: u16, proxy: Option<&reqwest::Url>) -> Result<Box<dyn Io>> {
    let Some(proxy) = proxy else {
        return tcp(host, port).await;
    };
    let proxy_host = proxy.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_string();
    let proxy_port = proxy.port_or_known_default().unwrap_or(80);
    let mut io = tcp(&proxy_host, proxy_port).await?;
    if proxy.scheme() == "https" {
        let config = crate::api::ca_certs::store::client_config()
            .ok_or_else(|| anyhow!("TLS setup failed"))
            .or_else(|_| crate::onboarding::aws_http::tls_config().map_err(|_| anyhow!("TLS setup failed")))?;
        let name = match proxy_host.parse::<std::net::IpAddr>() {
            Ok(ip) => tokio_rustls::rustls::pki_types::ServerName::IpAddress(ip.into()),
            Err(_) => tokio_rustls::rustls::pki_types::ServerName::try_from(proxy_host.clone())?,
        };
        io = Box::new(tokio_rustls::TlsConnector::from(config).connect(name, io).await?);
    }
    let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let mut head = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = proxy_authorization(proxy) {
        head.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    head.push_str("\r\n");
    io.write_all(head.as_bytes()).await?;
    let mut reply = Vec::new();
    let mut byte = [0u8; 1];
    while !reply.ends_with(b"\r\n\r\n") {
        if io.read(&mut byte).await? == 0 || reply.len() > 8192 {
            bail!("WebSocket proxy closed the tunnel");
        }
        reply.push(byte[0]);
    }
    let status = String::from_utf8_lossy(&reply).split_whitespace().nth(1).unwrap_or("none").to_string();
    if !status.starts_with('2') {
        bail!("WebSocket proxy refused the tunnel: {status}");
    }
    Ok(io)
}

pub async fn connect(url: &str, protocol: &str, headers: &[(&str, String)]) -> Result<(Reader, Writer)> {
    // `wss://` is the same request over TLS, on port 443 unless named.
    let (secure, plain) = match url.strip_prefix("wss://") {
        Some(rest) => (true, format!("ws://{rest}")),
        None => (false, url.to_string()),
    };
    let (host, mut port, path) = split_url(&plain)?;
    if secure && plain["ws://".len()..].split('/').next().is_none_or(|authority| authority.rsplit_once(':').is_none()) {
        port = 443;
    }
    let url_host = if host.contains(':') { format!("[{host}]") } else { host.clone() };
    let proxy = proxy_for(&url_host, port, &|name| crate::runtime_env::var(name).ok());
    let mut stream = open(&host, port, proxy.as_ref()).await?;
    if secure {
        let config = crate::api::ca_certs::store::client_config()
            .ok_or_else(|| anyhow!("TLS setup failed"))
            .or_else(|_| crate::onboarding::aws_http::tls_config().map_err(|_| anyhow!("TLS setup failed")))?;
        let name = match host.parse::<std::net::IpAddr>() {
            Ok(ip) => tokio_rustls::rustls::pki_types::ServerName::IpAddress(ip.into()),
            Err(_) => tokio_rustls::rustls::pki_types::ServerName::try_from(host.clone())?,
        };
        stream = Box::new(tokio_rustls::TlsConnector::from(config).connect(name, stream).await?);
    }
    let key = base64::engine::general_purpose::STANDARD.encode(random_bytes::<16>());
    let host_header = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n\
         Sec-WebSocket-Key: {key}\r\n"
    );
    // A client that names no subprotocol sends no `Sec-WebSocket-Protocol`.
    if !protocol.is_empty() {
        request.push_str(&format!("Sec-WebSocket-Protocol: {protocol}\r\n"));
    }
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    let (mut read, mut write) = tokio::io::split(stream);
    write.write_all(request.as_bytes()).await?;

    let mut head = Vec::new();
    let mut chunk = [0u8; 2048];
    let end = loop {
        if let Some(index) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break index + 4;
        }
        if head.len() > 16 * 1024 {
            bail!("WebSocket upgrade response too large");
        }
        let n = read.read(&mut chunk).await?;
        if n == 0 {
            bail!("WebSocket connection closed during the upgrade");
        }
        head.extend_from_slice(&chunk[..n]);
    };
    let text = String::from_utf8_lossy(&head[..end]).to_string();
    let mut lines = text.split("\r\n");
    let status = lines.next().unwrap_or("");
    if status.split_whitespace().nth(1) != Some("101") {
        bail!("Unexpected server response: {}", status.split_whitespace().nth(1).unwrap_or("none"));
    }
    let mut accept = None;
    let mut extensions = String::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        if name.eq_ignore_ascii_case("sec-websocket-accept") {
            accept = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("sec-websocket-extensions") {
            extensions = value.to_ascii_lowercase();
        }
    }
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, format!("{key}{GUID}").as_bytes());
    let expected = base64::engine::general_purpose::STANDARD.encode(digest.as_ref());
    if accept.as_deref() != Some(expected.as_str()) {
        bail!("Invalid Sec-WebSocket-Accept header");
    }
    let inflate = extensions.contains("permessage-deflate").then(|| InflateState {
        window: Vec::new(),
        takeover: !extensions.contains("server_no_context_takeover"),
    });
    Ok((
        Reader { stream: read, buffered: head[end..].to_vec(), inflate },
        Writer { stream: write },
    ))
}

impl Reader {
    async fn fill(&mut self, want: usize) -> Result<()> {
        let mut chunk = [0u8; 8192];
        while self.buffered.len() < want {
            let n = self.stream.read(&mut chunk).await?;
            if n == 0 {
                bail!("WebSocket connection closed");
            }
            self.buffered.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    }

    async fn take(&mut self, n: usize) -> Result<Vec<u8>> {
        self.fill(n).await?;
        let rest = self.buffered.split_off(n);
        Ok(std::mem::replace(&mut self.buffered, rest))
    }

    async fn frame(&mut self) -> Result<(bool, bool, u8, Vec<u8>)> {
        let head = self.take(2).await?;
        let (fin, rsv1, opcode) = (head[0] & 0x80 != 0, head[0] & 0x40 != 0, head[0] & 0x0f);
        let masked = head[1] & 0x80 != 0;
        let mut len = (head[1] & 0x7f) as usize;
        if len == 126 {
            let ext = self.take(2).await?;
            len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
        } else if len == 127 {
            let ext = self.take(8).await?;
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&ext);
            len = usize::try_from(u64::from_be_bytes(bytes)).unwrap_or(usize::MAX);
        }
        if len > MAX_MESSAGE {
            bail!("WebSocket frame too large");
        }
        let mask = if masked { Some(self.take(4).await?) } else { None };
        let mut payload = self.take(len).await?;
        if let Some(mask) = mask {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        Ok((fin, rsv1, opcode, payload))
    }

    pub async fn next(&mut self) -> Result<Incoming> {
        let mut message: Option<(bool, Vec<u8>)> = None;
        loop {
            let (fin, rsv1, opcode, payload) = self.frame().await?;
            match opcode {
                0x8 => {
                    let close = (payload.len() >= 2)
                        .then(|| (u16::from_be_bytes([payload[0], payload[1]]), String::from_utf8_lossy(&payload[2..]).into_owned()));
                    return Ok(Incoming::Close(close));
                }
                0x9 => return Ok(Incoming::Ping(payload)),
                0xA => continue,
                0x1 | 0x2 => message = Some((rsv1, payload)),
                0x0 => match message.as_mut() {
                    Some((_, data)) => data.extend_from_slice(&payload),
                    None => bail!("WebSocket continuation without a message"),
                },
                other => bail!("WebSocket opcode {other} is not supported"),
            }
            if !fin {
                if message.as_ref().is_some_and(|(_, data)| data.len() > MAX_MESSAGE) {
                    bail!("WebSocket message too large");
                }
                continue;
            }
            let Some((compressed, data)) = message.take() else { continue };
            let data = if compressed {
                let state = self
                    .inflate
                    .as_mut()
                    .ok_or_else(|| anyhow!("compressed WebSocket frame without permessage-deflate"))?;
                let mut input = data;
                input.extend_from_slice(&[0, 0, 0xff, 0xff]);
                let history = if state.takeover { std::mem::take(&mut state.window) } else { Vec::new() };
                let skip = history.len();
                let out = inflate_raw(&input, history)?;
                if state.takeover {
                    let keep = out.len().saturating_sub(32 * 1024);
                    state.window = out[keep..].to_vec();
                }
                out[skip..].to_vec()
            } else {
                data
            };
            return Ok(Incoming::Text(String::from_utf8(data).map_err(|_| anyhow!("WebSocket text is not UTF-8"))?));
        }
    }
}

impl Writer {
    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<()> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len < 65536 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = random_bytes::<4>();
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(index, byte)| byte ^ mask[index % 4]));
        self.stream.write_all(&frame).await?;
        Ok(())
    }

    pub async fn text(&mut self, text: &str) -> Result<()> {
        self.send_frame(0x1, text.as_bytes()).await
    }

    pub async fn binary(&mut self, data: &[u8]) -> Result<()> {
        self.send_frame(0x2, data).await
    }

    pub async fn pong(&mut self, payload: &[u8]) -> Result<()> {
        self.send_frame(0xA, payload).await
    }

    pub async fn ping(&mut self, payload: &[u8]) -> Result<()> {
        self.send_frame(0x9, payload).await
    }

    pub async fn close(&mut self) -> Result<()> {
        self.send_frame(0x8, &[]).await?;
        let _ = self.stream.shutdown().await;
        Ok(())
    }
}

fn inflate_raw(input: &[u8], mut out: Vec<u8>) -> Result<Vec<u8>> {
    let mut bits = Bits { data: input, pos: 0, bit: 0, count: 0 };
    loop {
        if bits.pos >= input.len() && bits.count < 3 {
            return Ok(out);
        }
        let last = bits.read(1)? == 1;
        match bits.read(2)? {
            0 => {
                bits.align();
                let header = bits.bytes(4)?;
                let len = u16::from_le_bytes([header[0], header[1]]) as usize;
                let nlen = u16::from_le_bytes([header[2], header[3]]) as usize;
                if len != !nlen & 0xffff {
                    bail!("corrupt stored block");
                }
                out.extend_from_slice(bits.bytes(len)?);
            }
            1 => {
                let mut lengths = [0u8; 288];
                lengths[..144].fill(8);
                lengths[144..256].fill(9);
                lengths[256..280].fill(7);
                lengths[280..].fill(8);
                let lit = Huffman::new(&lengths);
                let dist = Huffman::new(&[5u8; 30]);
                codes(&mut bits, &mut out, &lit, &dist)?;
            }
            2 => {
                let nlen = bits.read(5)? as usize + 257;
                let ndist = bits.read(5)? as usize + 1;
                let ncode = bits.read(4)? as usize + 4;
                const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
                let mut code_lengths = [0u8; 19];
                for &index in ORDER.iter().take(ncode) {
                    code_lengths[index] = bits.read(3)? as u8;
                }
                let code = Huffman::new(&code_lengths);
                let mut lengths = vec![0u8; nlen + ndist];
                let mut index = 0;
                while index < nlen + ndist {
                    let symbol = code.decode(&mut bits)?;
                    let (value, repeat) = match symbol {
                        0..=15 => (symbol as u8, 1),
                        16 => {
                            let previous = *lengths.get(index.wrapping_sub(1)).ok_or_else(|| anyhow!("corrupt lengths"))?;
                            (previous, 3 + bits.read(2)? as usize)
                        }
                        17 => (0, 3 + bits.read(3)? as usize),
                        _ => (0, 11 + bits.read(7)? as usize),
                    };
                    if index + repeat > lengths.len() {
                        bail!("corrupt lengths");
                    }
                    lengths[index..index + repeat].fill(value);
                    index += repeat;
                }
                let lit = Huffman::new(&lengths[..nlen]);
                let dist = Huffman::new(&lengths[nlen..]);
                codes(&mut bits, &mut out, &lit, &dist)?;
            }
            _ => bail!("invalid deflate block type"),
        }
        if out.len() > MAX_MESSAGE * 2 {
            bail!("inflated WebSocket message too large");
        }
        if last {
            return Ok(out);
        }
    }
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
    count: u32,
}

impl Bits<'_> {
    fn read(&mut self, need: u32) -> Result<u32> {
        while self.count < need {
            let byte = *self.data.get(self.pos).ok_or_else(|| anyhow!("deflate input ended early"))?;
            self.pos += 1;
            self.bit |= (byte as u32) << self.count;
            self.count += 8;
        }
        let value = self.bit & ((1u32 << need) - 1);
        self.bit >>= need;
        self.count -= need;
        Ok(value)
    }

    fn align(&mut self) {
        self.bit = 0;
        self.count = 0;
    }

    fn bytes(&mut self, n: usize) -> Result<&[u8]> {
        let slice = self.data.get(self.pos..self.pos + n).ok_or_else(|| anyhow!("deflate input ended early"))?;
        self.pos += n;
        Ok(slice)
    }
}

struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Huffman {
        let mut counts = [0u16; 16];
        for &len in lengths {
            counts[len as usize] += 1;
        }
        counts[0] = 0;
        let mut offsets = [0u16; 16];
        for len in 1..16 {
            offsets[len] = offsets[len - 1] + counts[len - 1];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (symbol, &len) in lengths.iter().enumerate() {
            if len != 0 {
                symbols[offsets[len as usize] as usize] = symbol as u16;
                offsets[len as usize] += 1;
            }
        }
        Huffman { counts, symbols }
    }

    fn decode(&self, bits: &mut Bits) -> Result<u16> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= bits.read(1)? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                return self
                    .symbols
                    .get((index + code - first) as usize)
                    .copied()
                    .ok_or_else(|| anyhow!("corrupt huffman code"));
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        bail!("corrupt huffman code")
    }
}

fn codes(bits: &mut Bits, out: &mut Vec<u8>, lit: &Huffman, dist: &Huffman) -> Result<()> {
    const LEN_BASE: [u16; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
    const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
    const DIST_BASE: [u16; 30] = [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
    const DIST_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
    loop {
        let symbol = lit.decode(bits)? as usize;
        if symbol < 256 {
            out.push(symbol as u8);
            continue;
        }
        if symbol == 256 {
            return Ok(());
        }
        let index = symbol - 257;
        if index >= 29 {
            bail!("corrupt length symbol");
        }
        let len = LEN_BASE[index] as usize + bits.read(LEN_EXTRA[index] as u32)? as usize;
        let dsym = dist.decode(bits)? as usize;
        if dsym >= 30 {
            bail!("corrupt distance symbol");
        }
        let distance = DIST_BASE[dsym] as usize + bits.read(DIST_EXTRA[dsym] as u32)? as usize;
        if distance > out.len() {
            bail!("deflate distance too far back");
        }
        let start = out.len() - distance;
        for offset in 0..len {
            let byte = out[start + offset];
            out.push(byte);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{inflate_raw, proxy_authorization, proxy_for, split_url};

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect();
        move |name| pairs.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
    }

    fn proxied(host: &str, port: u16, get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        proxy_for(host, port, get).map(|url| url.to_string())
    }

    #[test]
    fn a_socket_goes_through_the_environment_proxy_unless_exempt() {
        let https = env(&[("HTTPS_PROXY", "http://proxy.corp:3128"), ("http_proxy", "http://other:1")]);
        assert_eq!(proxied("mcp.example.com", 443, &https), Some("http://proxy.corp:3128/".into()));
        for host in ["localhost", "127.0.0.1", "127.4.5.6", "[::1]"] {
            assert_eq!(proxied(host, 80, &https), None, "{host}");
        }
        assert_eq!(proxied("mcp.example.com", 443, &env(&[])), None);
        assert_eq!(proxied("mcp.example.com", 443, &env(&[("ALL_PROXY", "http://all:1")])), None);
        let no_proxy = |value: &str| env(&[("https_proxy", "http://p:8"), ("NO_PROXY", value)]);
        assert_eq!(proxied("mcp.example.com", 443, &no_proxy("mcp.example.com")), None);
        assert_eq!(proxied("a.example.com", 443, &no_proxy(".example.com")), None);
        assert_eq!(proxied("example.com", 443, &no_proxy(".example.com")), None);
        assert_eq!(proxied("badexample.com", 443, &no_proxy("example.com")), Some("http://p:8/".into()));
        assert_eq!(proxied("h.test", 9000, &no_proxy("h.test:9000")), None);
        assert_eq!(proxied("h.test", 9001, &no_proxy("h.test:9000")), Some("http://p:8/".into()));
        assert_eq!(proxied("h.test", 1, &no_proxy("*")), None);
        let login = reqwest::Url::parse("http://us%40er:p%3Ass@proxy:8080").unwrap();
        assert_eq!(proxy_authorization(&login).as_deref(), Some("Basic dXNAZXI6cDpzcw=="));
        assert_eq!(proxy_authorization(&reqwest::Url::parse("http://proxy:8080").unwrap()), None);
    }

    #[test]
    fn splits_ide_urls() {
        assert_eq!(split_url("ws://127.0.0.1:5123").unwrap(), ("127.0.0.1".into(), 5123, "/".into()));
        assert_eq!(split_url("ws://[::1]:9/x").unwrap(), ("::1".into(), 9, "/x".into()));
    }

    #[test]
    fn inflates_fixed_stored_and_dynamic_blocks() {
        let fixed = [0xca, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x90, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff];
        assert_eq!(inflate_raw(&fixed, Vec::new()).unwrap(), b"hello hello hello");
        let stored = [0x01, 0x03, 0x00, 0xfc, 0xff, b'a', b'b', b'c'];
        assert_eq!(inflate_raw(&stored, Vec::new()).unwrap(), b"abc");
        let hex = "eccb4101c0400c02302bb50694827f05333009977f002107835cb63a4a5ecc46eb98707dd713834b26de322de73c2a5e7ffdaf7f000000ffff";
        let dynamic: Vec<u8> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
        let expected: Vec<u8> = (0u64..600).map(|i| b"abcdefgh "[((i * i * 31 + i * i * i * 5 + i / 7) % 9) as usize]).collect();
        assert_eq!(inflate_raw(&dynamic, Vec::new()).unwrap(), expected);
    }
}
