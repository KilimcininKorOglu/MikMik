use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use base64::Engine;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::network::{self, Answer, Asks, Rules, Verdict};

const USER: &str = "srt";
const COMMAND_ID_CHARS: usize = 100;
const BLOCKED_BODY: &str = "Connection blocked by network allowlist";
const BLOCKED_MARK: &str = "blocked-by-allowlist";
const RUNTIME_MARK: &str = "blocked-by-sandbox-runtime";
const HEAD_CAP: usize = 65536;
const COMMANDS_KEPT: usize = 1024;
const NO_PROXY: &str = "localhost,127.0.0.1,::1,169.254.0.0/16,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16";
const METADATA: [&str; 9] = [
    "100.100.100.200", "168.63.129.16", "192.0.0.192", "fd00:ec2::/32", "fd20:ce::254", "fd00:c1::a9fe:a9fe",
    "fd00:42::42", "fd00:a9fe:a9fe::1", "fd00:100::100:200",
];

pub fn command_id(command: &str) -> String {
    let units: Vec<u16> = command.encode_utf16().take(COMMAND_ID_CHARS).collect();
    base64::engine::general_purpose::STANDARD.encode(String::from_utf16_lossy(&units).as_bytes())
}

fn user_for(id: &str) -> String {
    let name = format!("{USER}.{id}");
    if name.len() <= 255 { name } else { USER.to_string() }
}

fn id_from_user(user: &str) -> Option<String> {
    let id = user.strip_prefix(&format!("{USER}."))?;
    (!id.is_empty() && id.len() <= 255 - USER.len() - 1).then(|| id.to_string())
}

const COMMAND_ID_MIN_UNITS: usize = 22;

const ENTRY_RULE: &str = "Invalid domain pattern. Must be a valid domain (e.g., \"example.com\"), a wildcard (e.g., \"*.example.com\"), or a bracketed IPv6 literal (e.g., \"[::1]\", \"[2001:db8::1]:443\"). Overly broad patterns like \"*.com\" or \"*\" are not allowed for security reasons. An optional \":port\" suffix (1-65535) restricts the entry to that port.";

static COMMAND_LISTS: LazyLock<Mutex<HashMap<String, Vec<String>>>> = LazyLock::new(Default::default);

fn decoded_id(encoded: &str) -> String {
    String::from_utf8_lossy(&base64::engine::general_purpose::STANDARD.decode(encoded).unwrap_or_default()).into_owned()
}

pub fn register_command_network_lists(command_id: &str, allowed_domains: &[String]) -> Result<(), String> {
    let id = decoded_id(&self::command_id(command_id));
    if id.replace('\u{fffd}', "").encode_utf16().count() < COMMAND_ID_MIN_UNITS {
        return Err(format!("registerCommandNetworkLists: commandId must be a string of at least {COMMAND_ID_MIN_UNITS} characters, unpaired surrogates not counted. The id is the only thing that binds a proxy connection to this allow list, and the sandboxed process chooses which id it presents, so it must be random (at least 128 bits, e.g. 16 random bytes as base64url) and never derived from the command text, a counter or the time."));
    }
    if let Some(entry) = allowed_domains.iter().find(|entry| !network::valid_allowed_entry(entry)) {
        return Err(format!("registerCommandNetworkLists: invalid allowedDomains entry {}. {ENTRY_RULE}", serde_json::to_string(entry).unwrap_or_default()));
    }
    if let Ok(mut lists) = COMMAND_LISTS.lock() {
        lists.insert(id, allowed_domains.to_vec());
    }
    Ok(())
}

pub fn unregister_command_network_lists(command_id: &str) {
    if let Ok(mut lists) = COMMAND_LISTS.lock() {
        lists.remove(&decoded_id(&self::command_id(command_id)));
    }
}

fn command_lists(encoded: Option<&str>) -> Vec<String> {
    let Some(encoded) = encoded else { return Vec::new() };
    COMMAND_LISTS.lock().ok().and_then(|lists| lists.get(&decoded_id(encoded)).cloned()).unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    pub line: String,
    pub command_id: Option<String>,
}

#[derive(Default)]
pub struct Violations {
    entries: Mutex<Vec<Violation>>,
    commands: Mutex<Vec<(String, String)>>,
}

impl Violations {
    pub fn global() -> &'static Violations {
        static STORE: LazyLock<Violations> = LazyLock::new(Violations::default);
        &STORE
    }

    pub fn remember(&self, command_id_text: &str, command: &str) {
        let id = command_id(command_id_text);
        if let Ok(mut commands) = self.commands.lock() {
            commands.retain(|(seen, _)| seen != &id);
            commands.push((id, command.to_string()));
            let excess = commands.len().saturating_sub(COMMANDS_KEPT);
            commands.drain(..excess);
        }
    }

    fn command_text(&self, id: &str) -> Option<String> {
        self.commands.lock().ok()?.iter().find(|(seen, _)| seen == id).map(|(_, text)| text.clone())
    }

    pub fn add(&self, line: String, command_id: Option<String>, ignore: &HashMap<String, Vec<String>>) {
        let command = command_id.as_deref().and_then(|id| self.command_text(id));
        if ignored(&line, command.as_deref(), ignore) {
            return;
        }
        if let Ok(mut entries) = self.entries.lock() {
            entries.push(Violation { line, command_id });
        }
    }

    pub fn take_for(&self, command: &str) -> Vec<Violation> {
        let mut ids = vec![command_id(command)];
        if let Ok(commands) = self.commands.lock() {
            ids.extend(commands.iter().filter(|(_, text)| text == command).map(|(id, _)| id.clone()));
        }
        let Ok(mut entries) = self.entries.lock() else { return Vec::new() };
        let (mine, rest): (Vec<Violation>, Vec<Violation>) =
            entries.drain(..).partition(|entry| entry.command_id.as_ref().is_some_and(|id| ids.contains(id)));
        *entries = rest;
        mine
    }
}

pub fn ignored(line: &str, command: Option<&str>, ignore: &HashMap<String, Vec<String>>) -> bool {
    if ignore.get("*").is_some_and(|parts| parts.iter().any(|part| line.contains(part.as_str()))) {
        return true;
    }
    let Some(command) = command else { return false };
    ignore.iter().any(|(pattern, parts)| pattern != "*" && command.contains(pattern.as_str()) && parts.iter().any(|part| line.contains(part.as_str())))
}

pub fn annotate(command: &str, stderr: &str) -> String {
    let violations = Violations::global().take_for(command);
    if violations.is_empty() {
        return stderr.to_string();
    }
    let mut out = stderr.to_string();
    out.push('\n');
    out.push_str("<sandbox_violations>");
    out.push('\n');
    for violation in violations {
        out.push_str(&violation.line);
        out.push('\n');
    }
    out.push_str("</sandbox_violations>");
    out
}

pub struct Proxy {
    pub port: u16,
    pub token: Option<String>,
}

struct State {
    rules: Rules,
    ignore: HashMap<String, Vec<String>>,
    asks: Arc<Asks>,
}

static PROXY: OnceLock<Option<Proxy>> = OnceLock::new();

pub fn ensure(rules: &Rules, ignore: &HashMap<String, Vec<String>>, authenticated: bool) -> Option<&'static Proxy> {
    PROXY
        .get_or_init(|| {
            let token = if authenticated { Some(random_hex(16)?) } else { None };
            let state = Arc::new(State { rules: rules.clone(), ignore: ignore.clone(), asks: Asks::global().clone() });
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let thread_token = token.clone();
            std::thread::Builder::new()
                .name("sandbox-proxy".into())
                .spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() else {
                        let _ = ready_tx.send(None);
                        return;
                    };
                    runtime.block_on(async move {
                        let listener = match TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await {
                            Ok(listener) => listener,
                            Err(_) => {
                                let _ = ready_tx.send(None);
                                return;
                            }
                        };
                        let port = listener.local_addr().map(|addr| addr.port()).unwrap_or(0);
                        crate::skills::debug_log_line(&format!("Mux proxy (HTTP+SOCKS) listening on localhost:{port}"));
                        let _ = ready_tx.send(Some(port));
                        loop {
                            let Ok((stream, _)) = listener.accept().await else { continue };
                            let state = state.clone();
                            let token = thread_token.clone();
                            tokio::spawn(async move {
                                let _ = stream.set_nodelay(true);
                                serve(stream, state, token).await;
                            });
                        }
                    });
                })
                .ok()?;
            let port = ready_rx.recv().ok().flatten()?;
            Some(Proxy { port, token })
        })
        .as_ref()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    pub http: u16,
    pub socks: u16,
    pub token: Option<String>,
}

pub(super) fn random_hex(bytes: usize) -> Option<String> {
    use ring::rand::SecureRandom;
    let mut buf = vec![0u8; bytes];
    ring::rand::SystemRandom::new().fill(&mut buf).ok()?;
    Some(buf.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub fn random_command_id() -> Option<String> {
    random_hex(24)
}

fn ssh_proxy_command(port: u16, basic: &str) -> String {
    format!(
        "LC_ALL=C; no() {{ printf \"sandbox proxy: %s\\n\" \"$*\" >&2; exit 1; }}; case $1 in \"\"|*[!A-Za-z0-9._:-]*) no bad host;; *:*) set -- \"[$1]\" \"$2\";; esac; case $2 in \"\"|*[!0-9]*) no bad port;; esac; exec 3<&0; {{ printf \"CONNECT %s HTTP/1.1\\r\\nHost: %s\\r\\nProxy-Authorization: Basic {basic}\\r\\n\\r\\n\" \"$1:$2\" \"$1:$2\"; exec /bin/cat <&3; }} | /usr/bin/nc 127.0.0.1 {port} | {{ read -r v why; while read -r v; do case $v in \"\"|?) break;; esac; done; case $why in \"200 \"*) exec /bin/cat;; esac; why=\\${{why%?}}; no \"$1:$2: \\${{why:-no answer}}\"; }} & exec >&-; wait $!"
    )
}

pub fn environment(endpoints: Option<&Endpoints>, command: &str) -> Vec<(String, String)> {
    let mut env = vec![("SANDBOX_RUNTIME".to_string(), "1".to_string())];
    let Some(Endpoints { http: e, socks: t, token }) = endpoints else { return env };
    let (e, t) = (*e, *t);
    let user = user_for(&command_id(command));
    let encoded_user = if user == USER { user.clone() } else { encode_uri_component(&user) };
    let auth = token.as_deref().map_or(String::new(), |token| format!("{encoded_user}:{token}@"));
    let w = if token.is_some() { "127.0.0.1" } else { "localhost" };
    let s = if token.is_some() && e == t { "127.0.0.1" } else { "localhost" };
    env.push(("NO_PROXY".into(), NO_PROXY.into()));
    env.push(("no_proxy".into(), NO_PROXY.into()));
    let http = format!("http://{auth}{w}:{e}");
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        env.push((name.into(), http.clone()));
    }
    if token.is_some() {
        env.push(("GIT_CONFIG_PARAMETERS".into(), "'http.proxyAuthMethod=basic'".into()));
    }
    for name in ["ALL_PROXY", "all_proxy", "GRPC_PROXY", "grpc_proxy"] {
        env.push((name.into(), http.clone()));
    }
    match token.as_deref() {
        Some(token) if cfg!(target_os = "macos") && e == t => {
            let basic = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{token}"));
            env.push(("SRT_SSH_PROXY_COMMAND".into(), ssh_proxy_command(t, &basic)));
            env.push((
                "GIT_SSH_COMMAND".into(),
                "ssh -o ControlMaster=no -o ControlPath=none -o ProxyCommand=\"/bin/sh -c 'eval \\\"\\${SRT_SSH_PROXY_COMMAND:?unset, but GIT_SSH_COMMAND needs it}\\\"' sh '%h' %p\"".into(),
            ));
        }
        _ if cfg!(target_os = "macos") => {
            env.push(("GIT_SSH_COMMAND".into(), format!("ssh -o ControlMaster=no -o ControlPath=none -o ProxyCommand='nc -X 5 -x localhost:{t} %h %p'")));
        }
        _ => {
            let proxy_auth = token.as_deref().map_or(String::new(), |token| format!(",proxyauth={user}:{token}"));
            // The outer command is parsed by git's shell and the inner
            // ProxyCommand by ssh's shell. Quote the helper for both.
            let socat = super::bridge::quote(&[super::programs::SOCAT.command().to_string_lossy().replace('%', "%%")]);
            let proxy = super::bridge::quote(&[format!("{socat} - PROXY:{w}:%h:%p,proxyport={e},nodelay{proxy_auth}")]);
            env.push(("GIT_SSH_COMMAND".into(), format!("ssh -o ControlMaster=no -o ControlPath=none -o ProxyCommand={proxy}")));
        }
    }
    let socks = format!("socks5h://{auth}{s}:{t}");
    env.push(("FTP_PROXY".into(), socks.clone()));
    env.push(("ftp_proxy".into(), socks));
    env.push(("RSYNC_PROXY".into(), format!("{s}:{t}")));
    env.push(("DOCKER_HTTP_PROXY".into(), http.clone()));
    env.push(("DOCKER_HTTPS_PROXY".into(), http));
    env.push(("CLOUDSDK_PROXY_TYPE".into(), "http".into()));
    env.push(("CLOUDSDK_PROXY_ADDRESS".into(), w.into()));
    env.push(("CLOUDSDK_PROXY_PORT".into(), e.to_string()));
    if let Some(token) = token {
        env.push(("CLOUDSDK_PROXY_USERNAME".into(), user));
        env.push(("CLOUDSDK_PROXY_PASSWORD".into(), token.clone()));
    }
    env
}

pub(super) fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn status_phrase(reason: &str) -> String {
    let cleaned: String = reason
        .chars()
        .map(|c| if c.is_control() || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}') { ' ' } else { c })
        .filter(|c| *c != '<' && *c != '>')
        .collect();
    let trimmed: String = cleaned.trim().chars().take(500).collect();
    trimmed.trim_end().chars().map(|c| if (' '..='~').contains(&c) { c } else { '?' }).collect()
}

fn connect_refusal(body: &str, mark: &str, reason: Option<&str>) -> String {
    let phrase = reason.map(status_phrase).unwrap_or_else(|| "Forbidden".to_string());
    format!("HTTP/1.1 403 {phrase}\r\nContent-Type: text/plain\r\nX-Proxy-Error: {mark}\r\n\r\n{body}")
}

fn authenticate(header: Option<&str>, token: Option<&str>) -> Result<Option<String>, ()> {
    let Some(token) = token else { return Ok(None) };
    let header = header.ok_or(())?;
    let mut parts = header.trim().splitn(2, char::is_whitespace);
    let scheme = parts.next().unwrap_or("");
    let value = parts.next().unwrap_or("").trim();
    if !scheme.eq_ignore_ascii_case("basic") || value.is_empty() {
        return Err(());
    }
    let decoded = base64::engine::general_purpose::STANDARD.decode(value).map_err(|_| ())?;
    let colon = decoded.iter().position(|&b| b == b':').filter(|&at| at > 0).ok_or(())?;
    if !bool::from(decoded[colon + 1..].ct_eq(token.as_bytes())) {
        return Err(());
    }
    Ok(id_from_user(std::str::from_utf8(&decoded[..colon]).map_err(|_| ())?))
}

async fn serve(mut stream: TcpStream, state: Arc<State>, token: Option<String>) {
    let mut first = [0u8; 1];
    match stream.peek(&mut first).await {
        Ok(1) if first[0] == 5 => socks(stream, state, token).await,
        Ok(1) => http(&mut stream, state, token).await,
        _ => {}
    }
}

async fn check(state: &State, host: &str, port: u16, command: Option<&str>) -> Result<(), String> {
    let deny = |reason: String| -> Result<(), String> {
        Violations::global().add(network::violation_line(host, port, &reason), command.map(str::to_string), &state.ignore);
        Err(reason)
    };
    match network::decide(&state.rules, host, port, &command_lists(command), &state.asks.session_allowed()) {
        Verdict::Allow => Ok(()),
        Verdict::Deny(reason) => deny(reason),
        Verdict::Ask if super::command_lists::network_ask_refused(state.rules.managed_only) => {
            crate::skills::debug_log_line(&format!("No matching rule, denying: {host}:{port}"));
            deny(super::command_lists::NOT_LISTED.to_string())
        }
        Verdict::Ask if !state.asks.answered.load(std::sync::atomic::Ordering::Relaxed) => {
            crate::skills::debug_log_line(&format!("No matching rule, denying: {host}:{port}"));
            deny(network::NOT_ON_ALLOW_LIST.to_string())
        }
        Verdict::Ask if state.rules.managed_only => {
            crate::skills::debug_log_line(&format!("[sandbox] Blocked network request to {host} (allowManagedDomainsOnly)"));
            deny(network::MANAGED_ONLY_REASON.to_string())
        }
        Verdict::Ask => {
            if network::unpromptable(host) {
                return deny(network::USER_DENIED.to_string());
            }
            crate::skills::debug_log_line(&format!("No matching rule, asking user: {host}:{port}"));
            let receiver = state.asks.ask(host, port);
            match tokio::task::spawn_blocking(move || receiver.recv()).await {
                Ok(Ok(Answer::Allow { .. })) => {
                    crate::skills::debug_log_line(&format!("User allowed: {host}:{port}"));
                    Ok(())
                }
                Ok(Ok(Answer::Deny)) => {
                    crate::skills::debug_log_line(&format!("User denied: {host}:{port}"));
                    deny(network::USER_DENIED.to_string())
                }
                _ => deny(network::PROMPT_FAILED.to_string()),
            }
        }
    }
}

fn in_cidr(address: IpAddr, cidr: &str) -> bool {
    let (base, bits) = match cidr.split_once('/') {
        Some((base, bits)) => (base, bits.parse::<u32>().ok()),
        None => (cidr, None),
    };
    match (address, base.parse::<IpAddr>()) {
        (IpAddr::V4(address), Ok(IpAddr::V4(base))) => {
            let bits = bits.unwrap_or(32).min(32);
            let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
            u32::from(address) & mask == u32::from(base) & mask
        }
        (IpAddr::V6(address), Ok(IpAddr::V6(base))) => {
            let bits = bits.unwrap_or(128).min(128);
            let mask = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
            u128::from(address) & mask == u128::from(base) & mask
        }
        _ => false,
    }
}

fn address_refusal(rules: &Rules, name: &str, address: IpAddr, port: u16) -> Option<&'static str> {
    let address = address.to_canonical();
    let listed = |entries: &[String]| {
        entries.iter().any(|entry| {
            let (host, entry_port) = network::parse_entry(entry);
            entry_port.is_none_or(|wanted| wanted == port) && host.parse::<IpAddr>() == Ok(address)
        })
    };
    if listed(&rules.denied_domains) {
        return Some("a deny-listed address");
    }
    if listed(&rules.allowed_domains) {
        return None;
    }
    if name.eq_ignore_ascii_case("localhost") {
        return if address.is_loopback() { None } else { Some("a non-loopback address") };
    }
    let any = |ranges: &[&str]| ranges.iter().any(|range| in_cidr(address, range));
    if any(&["127.0.0.0/8", "::1/128"]) {
        return Some("a loopback address");
    }
    if any(&["0.0.0.0/8", "::/128"]) {
        return Some("an unspecified address");
    }
    if any(&["169.254.0.0/16", "fe80::/10"]) {
        return Some("a link-local address");
    }
    if any(&["224.0.0.0/4", "ff00::/8"]) {
        return Some("a multicast address");
    }
    if any(&["255.255.255.255"]) {
        return Some("the broadcast address");
    }
    if any(&METADATA) {
        return Some("a cloud metadata address");
    }
    None
}

const REASON_ORDER: [&str; 9] = [
    "a deny-listed address", "a loopback address", "an unspecified address", "a link-local address", "a multicast address",
    "the broadcast address", "a cloud metadata address", "a non-loopback address", "an unparsable address",
];

enum Dial {
    Connected(TcpStream),
    Refused { message: String, reason: String },
    Failed,
}

async fn dial(rules: &Rules, host: &str, port: u16) -> Dial {
    let bare = network::unbracket(host);
    // lookup_host handles literals too. Always check the actual socket address before connecting.
    let Ok(resolved) = tokio::net::lookup_host((bare, port)).await else { return Dial::Failed };
    let mut permitted = Vec::new();
    let mut reasons = Vec::new();
    let mut refused = Vec::new();
    for addr in resolved {
        match address_refusal(rules, bare, addr.ip(), port) {
            None => permitted.push(addr),
            Some(reason) => {
                refused.push(addr.ip().to_string());
                if !reasons.contains(&reason) {
                    reasons.push(reason);
                }
            }
        }
    }
    if !refused.is_empty() {
        let ordered: Vec<&str> = REASON_ORDER.iter().copied().filter(|reason| reasons.contains(reason)).collect();
        crate::skills::debug_log_line(&format!("Denied address(es) for {bare}:{port}: {} ({})", refused.join(", "), ordered.join("; ")));
        if permitted.is_empty() {
            let reason = format!("resolved to {}", ordered.join(" / "));
            return Dial::Refused { message: format!("Connection to {bare} blocked: {reason}"), reason };
        }
    }
    for addr in permitted {
        if let Ok(stream) = TcpStream::connect(addr).await {
            return Dial::Connected(stream);
        }
    }
    Dial::Failed
}

async fn read_head(stream: &mut (impl AsyncRead + Unpin)) -> Option<(Vec<u8>, usize)> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    while buf.len() < HEAD_CAP {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        let start = buf.len();
        buf.extend_from_slice(&chunk[..read]);
        for i in start..buf.len().min(HEAD_CAP) {
            let after_cr = i > 0 && buf[i - 1] == b'\r';
            if after_cr != (buf[i] == b'\n') {
                return None;
            }
            if after_cr && i >= 3 && &buf[i - 3..i - 1] == b"\r\n" {
                return Some((buf, i + 1));
            }
        }
    }
    None
}

fn is_token(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

#[derive(Clone, Copy)]
enum Body {
    Empty,
    Length(u64),
    Chunked,
}

struct Request<'a> {
    method: &'a str,
    target: &'a str,
    version: &'a str,
    authorization: Option<&'a str>,
    headers: Vec<(&'a str, &'a str)>,
    connection: HashSet<String>,
    body: Body,
}

fn parse_head(head: &[u8]) -> Option<Request<'_>> {
    let mut lines = std::str::from_utf8(head).ok()?.split("\r\n");
    let mut parts = lines.next()?.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if !is_token(method) || target.is_empty() || target.bytes().any(|b| b.is_ascii_control())
        || !matches!(version, "HTTP/1.0" | "HTTP/1.1") || parts.next().is_some()
    {
        return None;
    }
    let mut headers = Vec::new();
    let mut authorization = None;
    let mut connection = HashSet::new();
    let mut body = None;
    let mut has_host = false;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        if !is_token(name) || value.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return None;
        }
        let value = value.trim_matches([' ', '\t']);
        match name.to_ascii_lowercase().as_str() {
            "content-length" => {
                if body.is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                body = Some(Body::Length(value.parse().ok()?));
            }
            "transfer-encoding" => {
                if body.is_some() || version != "HTTP/1.1" || !value.eq_ignore_ascii_case("chunked") {
                    return None;
                }
                body = Some(Body::Chunked);
            }
            "connection" | "proxy-connection" => {
                for option in value.split(',') {
                    let option = option.trim_matches([' ', '\t']).to_ascii_lowercase();
                    if !is_token(&option) || matches!(option.as_str(), "content-length" | "transfer-encoding") {
                        return None;
                    }
                    connection.insert(option);
                }
            }
            "proxy-authorization" => {
                if authorization.replace(value).is_some() {
                    return None;
                }
            }
            "host" => {
                if has_host {
                    return None;
                }
                has_host = true;
            }
            lower if !HOP_BY_HOP.contains(&lower) => headers.push((name, value)),
            _ => {}
        }
    }
    if method == "CONNECT" && !matches!(body, None | Some(Body::Length(0))) {
        return None;
    }
    Some(Request { method, target, version, authorization, headers, connection, body: body.unwrap_or(Body::Empty) })
}

// Forward one request only. Bytes after its body are not part of the authorized request.
async fn forward_body(mut input: impl AsyncRead + Unpin, output: &mut (impl AsyncWrite + Unpin), body: Body) -> std::io::Result<()> {
    if matches!(body, Body::Empty | Body::Length(0)) {
        return Ok(());
    }
    if let Body::Length(length) = body {
        if tokio::io::copy(&mut input.take(length), output).await? != length {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        return Ok(());
    }
    let mut input = BufReader::new(&mut input);
    let mut line = Vec::with_capacity(18);
    let mut end = [0; 2];
    loop {
        line.clear();
        (&mut input).take(18).read_until(b'\n', &mut line).await?;
        let size = line.strip_suffix(b"\r\n").filter(|s| !s.is_empty() && s.iter().all(u8::is_ascii_hexdigit))
            .and_then(|s| u64::from_str_radix(std::str::from_utf8(s).ok()?, 16).ok())
            .ok_or(std::io::ErrorKind::InvalidData)?;
        if size > 0 {
            output.write_all(&line).await?;
            if tokio::io::copy_buf(&mut (&mut input).take(size), output).await? != size {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
        }
        input.read_exact(&mut end).await?;
        if end != *b"\r\n" {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        if size == 0 {
            return output.write_all(b"0\r\n\r\n").await;
        }
        output.write_all(&end).await?;
    }
}

const HOP_BY_HOP: [&str; 9] = [
    "connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "proxy-connection", "te", "trailer",
    "transfer-encoding", "upgrade",
];

fn split_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        host.parse::<Ipv6Addr>().ok()?;
        let port = match &rest[close + 1..] {
            "" => default_port,
            suffix => network::port_of(suffix.strip_prefix(':')?)?,
        };
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => Some((host.to_string(), network::port_of(port)?)),
        Some(_) => None,
        None => Some((authority.to_string(), default_port)),
    }
}

async fn http(stream: &mut TcpStream, state: Arc<State>, token: Option<String>) {
    let bad_request = b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n";
    let Some((buf, end)) = read_head(stream).await else {
        let _ = stream.write_all(bad_request).await;
        return;
    };
    let Some(Request { method, target, version, authorization, headers, connection, body }) = parse_head(&buf[..end - 4]) else {
        let _ = stream.write_all(bad_request).await;
        return;
    };
    let rest = &buf[end..];
    let command = match authenticate(authorization, token.as_deref()) {
        Ok(id) => id,
        Err(()) => {
            let answer = if method == "CONNECT" {
                "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"srt\"\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"srt\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            };
            let _ = stream.write_all(answer.as_bytes()).await;
            return;
        }
    };
    if method == "CONNECT" {
        let Some((host, port)) = split_host_port(target, 443).filter(|(host, _)| network::valid_host(host)) else {
            crate::skills::debug_log_line(&format!("Invalid CONNECT request: {target}"));
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            return;
        };
        if let Err(reason) = check(&state, &host, port, command.as_deref()).await {
            crate::skills::debug_log_line(&format!("Connection blocked to {host}:{port}"));
            let _ = stream.write_all(connect_refusal(BLOCKED_BODY, BLOCKED_MARK, Some(reason.as_str())).as_bytes()).await;
            return;
        }
        let mut upstream = match dial(&state.rules, &host, port).await {
            Dial::Connected(upstream) => upstream,
            Dial::Refused { message, reason } => {
                let _ = stream.write_all(connect_refusal(&message, RUNTIME_MARK, Some(reason.as_str())).as_bytes()).await;
                return;
            }
            Dial::Failed => {
                let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                return;
            }
        };
        if stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.is_err() {
            return;
        }
        if !rest.is_empty() && upstream.write_all(rest).await.is_err() {
            return;
        }
        let _ = tokio::io::copy_bidirectional(stream, &mut upstream).await;
        return;
    }
    // Absolute-form request: `http://host[:port]/path`.
    let (scheme, after) = match target.split_once("://") {
        Some((scheme, after)) => (scheme.to_ascii_lowercase(), after),
        None => {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n").await;
            return;
        }
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (authority, path) = match after.find(['/', '?']) {
        Some(at) => (&after[..at], &after[at..]),
        None => (after, "/"),
    };
    let path = if path.starts_with('?') { format!("/{path}") } else { path.to_string() };
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let Some((host, port)) = split_host_port(authority, default_port) else {
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n").await;
        return;
    };
    if let Err(_reason) = check(&state, &host, port, command.as_deref()).await {
        crate::skills::debug_log_line(&format!("HTTP request blocked to {host}:{port}"));
        let body = format!("{BLOCKED_BODY}\n");
        let answer = format!(
            "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nX-Proxy-Error: {BLOCKED_MARK}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(answer.as_bytes()).await;
        return;
    }
    let mut upstream = match dial(&state.rules, &host, port).await {
        Dial::Connected(upstream) => upstream,
        Dial::Refused { message, .. } => {
            let body = format!("{message}\n");
            let answer = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nX-Proxy-Error: {RUNTIME_MARK}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
            return;
        }
        Dial::Failed => {
            let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nContent-Length: 11\r\nConnection: close\r\n\r\nBad Gateway").await;
            return;
        }
    };
    let mut out = format!("{method} {path} {version}\r\nhost: {authority}\r\n");
    for (name, value) in headers {
        if !connection.is_empty() && connection.contains(&name.to_ascii_lowercase()) {
            continue;
        }
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    match body {
        Body::Empty => {}
        Body::Length(length) => out.push_str(&format!("Content-Length: {length}\r\n")),
        Body::Chunked => out.push_str("Transfer-Encoding: chunked\r\n"),
    }
    out.push_str("Connection: close\r\n\r\n");
    if upstream.write_all(out.as_bytes()).await.is_err() {
        return;
    }
    let (client_read, mut client_write) = stream.split();
    let (mut server_read, mut server_write) = upstream.split();
    // Relay interim and early responses even while the client is still uploading.
    let response = tokio::io::copy(&mut server_read, &mut client_write);
    tokio::pin!(response);
    tokio::select! {
        _ = &mut response => {}
        result = forward_body(rest.chain(client_read), &mut server_write, body) => {
            if result.is_ok() {
                let _ = response.await;
            }
        }
    }
}

async fn socks(mut stream: TcpStream, state: Arc<State>, token: Option<String>) {
    let mut greeting = [0u8; 2];
    if stream.read_exact(&mut greeting).await.is_err() {
        return;
    }
    let mut methods = vec![0u8; greeting[1] as usize];
    if stream.read_exact(&mut methods).await.is_err() {
        return;
    }
    let Some(token) = token else {
        if !methods.contains(&0) {
            let _ = stream.write_all(&[5, 0xff]).await;
            return;
        }
        if stream.write_all(&[5, 0]).await.is_ok() {
            socks_request(stream, state, None).await;
        }
        return;
    };
    if !methods.contains(&2) {
        let _ = stream.write_all(&[5, 0xff]).await;
        return;
    }
    if stream.write_all(&[5, 2]).await.is_err() {
        return;
    }
    let mut version = [0u8; 2];
    if stream.read_exact(&mut version).await.is_err() {
        return;
    }
    let mut user = vec![0u8; version[1] as usize];
    if stream.read_exact(&mut user).await.is_err() {
        return;
    }
    let mut length = [0u8; 1];
    if stream.read_exact(&mut length).await.is_err() {
        return;
    }
    let mut password = vec![0u8; length[0] as usize];
    if stream.read_exact(&mut password).await.is_err() {
        return;
    }
    let user = String::from_utf8_lossy(&user).into_owned();
    if !(user == USER || user.starts_with(&format!("{USER}."))) || !bool::from(password.as_slice().ct_eq(token.as_bytes())) {
        crate::skills::debug_log_line("SOCKS auth rejected");
        let _ = stream.write_all(&[1, 1]).await;
        return;
    }
    if stream.write_all(&[1, 0]).await.is_err() {
        return;
    }
    socks_request(stream, state, id_from_user(&user)).await;
}

async fn socks_request(mut stream: TcpStream, state: Arc<State>, command: Option<String>) {
    let mut request = [0u8; 4];
    if stream.read_exact(&mut request).await.is_err() {
        return;
    }
    let host = match request[3] {
        1 => {
            let mut octets = [0u8; 4];
            if stream.read_exact(&mut octets).await.is_err() {
                return;
            }
            Ipv4Addr::from(octets).to_string()
        }
        3 => {
            let mut len = [0u8; 1];
            if stream.read_exact(&mut len).await.is_err() {
                return;
            }
            let mut name = vec![0u8; len[0] as usize];
            if stream.read_exact(&mut name).await.is_err() {
                return;
            }
            String::from_utf8_lossy(&name).into_owned()
        }
        4 => {
            let mut octets = [0u8; 16];
            if stream.read_exact(&mut octets).await.is_err() {
                return;
            }
            Ipv6Addr::from(octets).to_string()
        }
        _ => return,
    };
    let mut port = [0u8; 2];
    if stream.read_exact(&mut port).await.is_err() {
        return;
    }
    let port = u16::from_be_bytes(port);
    let reply = |code: u8| [5, code, 0, 1, 0, 0, 0, 0, 0, 0];
    if request[1] != 1 {
        let _ = stream.write_all(&reply(7)).await;
        return;
    }
    if !network::valid_host(&host) {
        crate::skills::debug_log_line(&format!("Rejecting malformed SOCKS host: {}", serde_json::to_string(&host).unwrap_or_default()));
        let _ = stream.write_all(&reply(2)).await;
        return;
    }
    crate::skills::debug_log_line(&format!("Connection request to {host}:{port}"));
    if check(&state, &host, port, command.as_deref()).await.is_err() {
        crate::skills::debug_log_line(&format!("Connection blocked to {host}:{port}"));
        let _ = stream.write_all(&reply(2)).await;
        return;
    }
    crate::skills::debug_log_line(&format!("Connection allowed to {host}:{port}"));
    let mut upstream = match dial(&state.rules, &host, port).await {
        Dial::Connected(upstream) => upstream,
        Dial::Refused { .. } => {
            let _ = stream.write_all(&reply(2)).await;
            return;
        }
        Dial::Failed => {
            let _ = stream.write_all(&reply(4)).await;
            return;
        }
    };
    if stream.write_all(&reply(0)).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn literal_addresses_pass_through_the_same_filter_as_dns_answers() {
        let rules = Rules::default();
        for host in ["127.0.0.1", "::1", "::ffff:7f00:1", "[::ffff:127.0.0.1]"] {
            assert!(matches!(dial(&rules, host, 80).await, Dial::Refused { reason, .. } if reason == "resolved to a loopback address"));
        }
        for (ip, reason) in [
            ("::ffff:0.0.0.0", "an unspecified address"),
            ("::ffff:169.254.169.254", "a link-local address"),
            ("::ffff:100.100.100.200", "a cloud metadata address"),
            ("::ffff:224.0.0.1", "a multicast address"),
            ("::ffff:255.255.255.255", "the broadcast address"),
        ] {
            assert_eq!(address_refusal(&rules, ip, ip.parse().unwrap(), 80), Some(reason));
        }
        let mapped = "::ffff:127.0.0.1".parse().unwrap();
        assert_eq!(address_refusal(&rules, "localhost", mapped, 80), None);
        let rules = Rules {
            allowed_domains: vec!["127.0.0.1:80".into(), "127.0.0.1:443".into()],
            denied_domains: vec!["[::ffff:7f00:1]:443".into()],
            ..rules
        };
        assert_eq!(address_refusal(&rules, "test.example", mapped, 80), None);
        assert_eq!(address_refusal(&rules, "test.example", mapped, 8080), Some("a loopback address"));
        assert_eq!(address_refusal(&rules, "test.example", IpAddr::V4(Ipv4Addr::LOCALHOST), 443), Some("a deny-listed address"));
    }

    #[tokio::test]
    async fn only_crlf_terminates_lines_and_body_bytes_are_opaque() {
        for bad in ["GET / HTTP/1.1\nX: x", "GET / HTTP/1.1\r\nX: a\rb", "GET / HTTP/1.1\r\nX: a\nb"] {
            let wire = format!("{bad}\r\n\r\n");
            assert!(read_head(&mut wire.as_bytes()).await.is_none());
        }
        let mut wire = vec![b'a'; HEAD_CAP - 4];
        wire.extend_from_slice(b"\r\n\r\n");
        assert_eq!(read_head(&mut wire.as_slice()).await.unwrap().1, HEAD_CAP);
        wire.insert(0, b'a');
        assert!(read_head(&mut wire.as_slice()).await.is_none());
        let prefix = &b"GET / HTTP/1.1\r\nX: test\r"[..];
        let mut input = prefix.chain(&b"\n\r\n\n\r\xff"[..]);
        let (buf, end) = read_head(&mut input).await.unwrap();
        assert_eq!(&buf[end..], b"\n\r\xff");
    }

    #[test]
    fn ambiguous_request_framing_is_rejected_before_dialing() {
        for fields in [
            "Content-Length: 1\r\nTransfer-Encoding: chunked",
            "Transfer-Encoding: chunked\r\ncontent-length: 0",
            "Content-Length: 1\r\nCONTENT-LENGTH: 1",
            "Content-Length: 0, 1",
            "Content-Length: +1",
            "Content-Length: 18446744073709551616",
            "Content-Length : 1",
            "Content-Length: 1\r\nConnection: close, Content-Length",
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked",
            "Transfer-Encoding: gzip, chunked",
            "Transfer-Encoding: chunked\r\nProxy-Connection: transfer-encoding",
            "X: a\r\n Content-Length: 1",
            "X: a\0b",
            "Host: a\r\nHost: b",
            "Proxy-Authorization: Basic x\r\nProxy-Authorization: Basic y",
            "Missing colon",
        ] {
            let head = format!("POST http://test.example/ HTTP/1.1\r\n{fields}");
            assert!(parse_head(head.as_bytes()).is_none(), "{fields}");
        }
        assert!(parse_head(b"CONNECT test.example:443 HTTP/1.1\r\nContent-Length: 1").is_none());
        assert!(parse_head(b"GET http://test.example/ HTTP/1.1 extra").is_none());
        assert!(split_host_port("[::1]junk", 80).is_none());
        assert_eq!(split_host_port("[::1]:443", 80), Some(("::1".into(), 443)));
    }

    #[tokio::test]
    async fn only_one_framed_body_reaches_the_upstream() {
        for (header, data) in [
            ("Content-Length: 3", "x\ny"),
            ("Transfer-Encoding: Chunked", "3\r\nx\ny\r\n0\r\n\r\n"),
            ("Host: test.example", ""),
        ] {
            let head = format!("POST http://test.example/ HTTP/1.1\r\n{header}");
            let request = parse_head(head.as_bytes()).unwrap();
            let wire = format!("{data}GET / HTTP/1.1\r\n\r\n");
            let mut sent = Vec::new();
            forward_body(wire.as_bytes(), &mut sent, request.body).await.unwrap();
            assert_eq!(sent, data.as_bytes());
        }
        for malformed in ["+1\r\nx\r\n0\r\n\r\n", "1\nx\r\n0\r\n\r\n", "1\r\nx\n\n", "0\r\nX: trailer\r\n\r\n"] {
            assert!(forward_body(malformed.as_bytes(), &mut Vec::new(), Body::Chunked).await.is_err());
        }
        assert!(forward_body(&b"x"[..], &mut Vec::new(), Body::Length(2)).await.is_err());
    }

    #[test]
    fn basic_auth_requires_the_entire_token() {
        for password in ["t0ken", "T0ken", "t0keN", "t0ke", "t0ken:"] {
            let value = base64::engine::general_purpose::STANDARD.encode(format!("srt.id:{password}"));
            let result = authenticate(Some(&format!("Basic {value}")), Some("t0ken"));
            assert_eq!(result, if password == "t0ken" { Ok(Some("id".into())) } else { Err(()) });
        }
    }

    #[test]
    fn the_command_id_is_base64_of_the_first_hundred_units() {
        assert_eq!(command_id("ls"), "bHM=");
        let long = "x".repeat(150);
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(command_id(&long)).unwrap().len(), 100);
        assert_eq!(id_from_user(&user_for("bHM=")).as_deref(), Some("bHM="));
    }

    #[test]
    fn a_connect_refusal_carries_the_reason_as_its_status() {
        let answer = connect_refusal(BLOCKED_BODY, BLOCKED_MARK, Some("host is not on the allow list"));
        assert!(answer.starts_with("HTTP/1.1 403 host is not on the allow list\r\n"));
        assert!(answer.ends_with("\r\n\r\nConnection blocked by network allowlist"));
    }

    #[test]
    fn names_resolving_to_loopback_are_refused_unless_allowed() {
        let rules = Rules::default();
        assert_eq!(address_refusal(&rules, "evil.test", "127.0.0.1".parse().unwrap(), 80), Some("a loopback address"));
        assert_eq!(address_refusal(&rules, "localhost", "127.0.0.1".parse().unwrap(), 80), None);
        let allowed = Rules { allowed_domains: vec!["127.0.0.1:80".into()], ..Rules::default() };
        assert_eq!(address_refusal(&allowed, "evil.test", "127.0.0.1".parse().unwrap(), 80), None);
    }

    #[test]
    fn violations_are_kept_per_command_and_annotated() {
        let store = Violations::default();
        store.remember("curl example.com", "curl example.com");
        store.add("deny network-outbound example.com:443 (host is not on the allow list)".into(), Some(command_id("curl example.com")), &HashMap::new());
        let taken = store.take_for("curl example.com");
        assert_eq!(taken.len(), 1);
        assert!(store.take_for("curl example.com").is_empty());
    }

    async fn tunnel(rules: Rules, target: &str, command: &str) -> String {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.unwrap();
        let proxy_port = listener.local_addr().unwrap().port();
        let state = Arc::new(State { rules, ignore: HashMap::new(), asks: Arc::new(Asks::default()) });
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            serve(stream, state, Some("t0ken".into())).await;
        });
        let mut client = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{}:t0ken", user_for(&command_id(command))));
        client.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: Basic {basic}\r\n\r\n").as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let mut chunk = [0u8; 512];
        while !answer.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = client.read(&mut chunk).await.unwrap();
            assert!(read > 0, "the proxy closed without answering");
            answer.extend_from_slice(&chunk[..read]);
        }
        let head = String::from_utf8_lossy(&answer).lines().next().unwrap_or_default().to_string();
        if !head.contains(" 200 ") {
            return head;
        }
        client.write_all(b"ping").await.unwrap();
        let mut echoed = [0u8; 4];
        client.read_exact(&mut echoed).await.unwrap();
        format!("{head} {}", String::from_utf8_lossy(&echoed))
    }

    #[tokio::test]
    async fn the_proxy_tunnels_listed_hosts_and_refuses_the_rest_with_a_violation() {
        let upstream = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).await.unwrap();
            stream.write_all(&buf).await.unwrap();
        });
        let listed = format!("127.0.0.1:{upstream_port}");
        let rules = Rules { allowed_domains: vec![listed.clone()], denied_domains: vec!["blocked.example".into()], ..Rules::default() };
        let command = "curl proxy-test-7f3a";
        Violations::global().remember(command, command);

        assert_eq!(tunnel(rules.clone(), &listed, command).await, "HTTP/1.1 200 Connection Established ping");
        assert_eq!(tunnel(rules.clone(), "blocked.example:443", command).await, "HTTP/1.1 403 host is on the deny list");
        assert_eq!(tunnel(rules.clone(), "unlisted.example:443", command).await, "HTTP/1.1 403 host is not on the allow list", "no one answers asks here");
        let managed = Rules { managed_only: true, ..rules };
        assert_eq!(tunnel(managed, "unlisted.example:443", command).await, "HTTP/1.1 403 host is not on the allow list");

        let annotated = annotate(command, "curl: (56) CONNECT tunnel failed, response 403");
        assert_eq!(
            annotated,
            "curl: (56) CONNECT tunnel failed, response 403\n<sandbox_violations>\ndeny network-outbound blocked.example:443 (host is on the deny list)\ndeny network-outbound unlisted.example:443 (host is not on the allow list)\ndeny network-outbound unlisted.example:443 (host is not on the allow list)\n</sandbox_violations>"
        );
        assert_eq!(annotate(command, "x"), "x", "violations are reported once");
    }

    fn var<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
        env.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    #[test]
    fn external_proxy_ports_reach_the_command_without_credentials() {
        let external = Endpoints { http: 8080, socks: 1080, token: None };
        let env = environment(Some(&external), "curl example.com");
        assert_eq!(var(&env, "HTTPS_PROXY"), Some("http://localhost:8080"));
        assert_eq!(var(&env, "ALL_PROXY"), Some("http://localhost:8080"));
        assert_eq!(var(&env, "FTP_PROXY"), Some("socks5h://localhost:1080"));
        assert_eq!(var(&env, "RSYNC_PROXY"), Some("localhost:1080"));
        assert_eq!(var(&env, "CLOUDSDK_PROXY_ADDRESS"), Some("localhost"));
        assert_eq!(var(&env, "CLOUDSDK_PROXY_PORT"), Some("8080"));
        assert_eq!(var(&env, "GIT_CONFIG_PARAMETERS"), None);
        assert_eq!(var(&env, "CLOUDSDK_PROXY_PASSWORD"), None);
        if cfg!(target_os = "macos") {
            assert_eq!(var(&env, "GIT_SSH_COMMAND"), Some("ssh -o ControlMaster=no -o ControlPath=none -o ProxyCommand='nc -X 5 -x localhost:1080 %h %p'"));
            assert_eq!(var(&env, "SRT_SSH_PROXY_COMMAND"), None);
        }
        let own = Endpoints { http: 4000, socks: 4000, token: Some("t0ken".into()) };
        let env = environment(Some(&own), "ls");
        let user = encode_uri_component(&user_for(&command_id("ls")));
        assert_eq!(var(&env, "HTTP_PROXY"), Some(format!("http://{user}:t0ken@127.0.0.1:4000").as_str()));
        assert_eq!(var(&env, "RSYNC_PROXY"), Some("127.0.0.1:4000"));
        assert_eq!(var(&env, "GIT_CONFIG_PARAMETERS"), Some("'http.proxyAuthMethod=basic'"));
    }

    #[tokio::test]
    async fn socks_auth_requires_the_entire_token() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let state = Arc::new(State { rules: Rules::default(), ignore: HashMap::new(), asks: Arc::new(Asks::default()) });
        for password in ["t0ken", "T0ken", "t0keN", "t0ke"] {
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (server, _) = listener.accept().await.unwrap();
            let task = tokio::spawn(socks(server, state.clone(), Some("t0ken".into())));
            client.write_all(&[5, 1, 2]).await.unwrap();
            let mut reply = [0; 2];
            client.read_exact(&mut reply).await.unwrap();
            assert_eq!(reply, [5, 2]);
            client.write_all(&[1, 3, b's', b'r', b't', password.len() as u8]).await.unwrap();
            client.write_all(password.as_bytes()).await.unwrap();
            client.read_exact(&mut reply).await.unwrap();
            assert_eq!(reply, [1, u8::from(password != "t0ken")]);
            drop(client);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_proxy_with_no_token_serves_socks_without_credentials() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(State { rules: Rules::default(), ignore: HashMap::new(), asks: Arc::new(Asks::default()) });
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            serve(stream, state, None).await;
        });
        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client.write_all(&[5, 1, 0]).await.unwrap();
        let mut choice = [0u8; 2];
        client.read_exact(&mut choice).await.unwrap();
        assert_eq!(choice, [5, 0]);
        assert_eq!(authenticate(None, None), Ok(None));
        assert_eq!(authenticate(None, Some("t0ken")), Err(()));
    }

    #[tokio::test]
    async fn a_commands_own_list_lets_only_its_connections_through() {
        let state = State { rules: Rules::default(), ignore: HashMap::new(), asks: Arc::new(Asks::default()) };
        let id = random_command_id().unwrap();
        let other = random_command_id().unwrap();
        let host = "lists-test-5c1e.example";
        assert!(register_command_network_lists("too-short-an-id", &[host.into()])
            .unwrap_err()
            .starts_with("registerCommandNetworkLists: commandId must be a string of at least 22 characters"));
        assert_eq!(
            register_command_network_lists(&id, &["*.com".into()]).unwrap_err(),
            format!("registerCommandNetworkLists: invalid allowedDomains entry \"*.com\". {ENTRY_RULE}")
        );
        register_command_network_lists(&id, &[format!("{host}:443")]).unwrap();
        let presented = command_id(&id);
        assert_eq!(check(&state, host, 443, Some(&presented)).await, Ok(()));
        assert_eq!(check(&state, host, 80, Some(&presented)).await, Err(network::NOT_ON_ALLOW_LIST.to_string()));
        assert_eq!(check(&state, host, 443, Some(&command_id(&other))).await, Err(network::NOT_ON_ALLOW_LIST.to_string()));
        assert_eq!(check(&state, host, 443, None).await, Err(network::NOT_ON_ALLOW_LIST.to_string()));
        let strict = State { rules: Rules { strict_allowlist: true, ..Rules::default() }, ignore: HashMap::new(), asks: Arc::new(Asks::default()) };
        assert_eq!(check(&strict, host, 443, Some(&presented)).await, Err(network::NOT_ON_ALLOW_LIST.to_string()));
        unregister_command_network_lists(&id);
        assert_eq!(check(&state, host, 443, Some(&presented)).await, Err(network::NOT_ON_ALLOW_LIST.to_string()));
    }
}
