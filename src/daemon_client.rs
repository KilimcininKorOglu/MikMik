use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{IsTerminal, Read, Write};
use crate::platform::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

pub(crate) const PROTO: u64 = 1;
const FIRST_REPLY: Duration = Duration::from_secs(10);
const NO_RESPONSE: Duration = Duration::from_secs(10);

pub const NOT_RESPONDING: &str = "Session isn't responding";
pub const HOST_DIED_DETAIL: &str = "terminal host process died \u{2014} press Enter to restart";

fn resolve_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path)
    };
    let mut out = PathBuf::from("/");
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

fn namespace() -> String {
    let dir = crate::config::config_dir();
    let composed = match dir.to_str() {
        Some(text) => PathBuf::from(crate::unicode_norm::nfc(text)),
        None => dir,
    };
    let resolved = resolve_path(&composed);
    let digest = Sha256::digest(resolved.as_os_str().as_encoded_bytes());
    digest[..4].iter().map(|byte| format!("{byte:02x}")).collect()
}

fn socket_root() -> PathBuf {
    let termux = crate::runtime_env::var("TERMUX_VERSION").is_ok_and(|value| !value.is_empty());
    match crate::runtime_env::var("PREFIX") {
        Ok(prefix) if termux && !prefix.is_empty() => PathBuf::from(prefix).join("tmp"),
        _ => PathBuf::from("/tmp"),
    }
}

pub fn control_socket() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(daemon_pipe("control").unwrap_or_else(|error| error))
    }
    #[cfg(not(windows))]
    {
        let uid = crate::platform::getuid().unwrap_or(0);
        socket_root().join(format!("cc-daemon-{uid}")).join(namespace()).join("control.sock")
    }
}

#[cfg(windows)]
pub(crate) fn daemon_pipe(name: &str) -> Result<String, String> {
    Ok(format!(r"\\.\pipe\cc-daemon-{}-{name}", pipe_key()?))
}

#[cfg(windows)]
fn pipe_key() -> Result<String, String> {
    static KEY: parking_lot::Mutex<Option<(PathBuf, String)>> = parking_lot::Mutex::new(None);
    let config = crate::config::config_dir();
    let mut held = KEY.lock();
    if let Some((_, key)) = held.as_ref().filter(|(dir, _)| *dir == config) {
        return Ok(key.clone());
    }
    let key = read_pipe_key(&config.join("daemon"))?;
    *held = Some((config, key.clone()));
    Ok(key)
}

#[cfg(windows)]
fn read_pipe_key(dir: &Path) -> Result<String, String> {
    let path = dir.join("pipe.key");
    let fresh = || {
        let mut bytes = [0u8; 8];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).map_err(|_| "no randomness".to_string())?;
        Ok::<String, String>(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    };
    let valid = |text: &str| text.len() == 16 && text.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    for attempt in 0..8 {
        let read = match std::fs::metadata(&path) {
            Ok(meta) if !meta.is_file() || meta.len() > 4096 => {
                let _ = if meta.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
                Some("invalid".to_string())
            }
            Ok(_) => Some(std::fs::read_to_string(&path).map_err(|error| error.to_string())?.trim().to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.to_string()),
        };
        match read {
            Some(text) if valid(&text) => return Ok(text),
            Some(text) if text.is_empty() && attempt < 3 => continue,
            Some(_) => {
                let key = fresh()?;
                crate::config::write_private_atomic(&path, key.as_bytes()).map_err(|error| error.to_string())?;
                return Ok(key);
            }
            None => {
                let key = fresh()?;
                std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
                match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                    Ok(mut file) => {
                        use std::io::Write;
                        file.write_all(key.as_bytes()).map_err(|error| error.to_string())?;
                        return Ok(key);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error.to_string()),
                }
            }
        }
    }
    Err("daemon pipe.key is not a valid nonce".into())
}

fn control_key() -> Option<String> {
    let path = crate::config::config_dir().join("daemon").join("control.key");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 4096 {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let key = text.trim();
    (!key.is_empty()).then(|| key.to_string())
}

pub fn service_name() -> &'static str {
    if crate::config::growthbook_feature("tengu_amber_anchor").and_then(|value| value.as_bool())
        == Some(true)
    {
        "daemon"
    } else {
        "background service"
    }
}

pub fn service_title() -> String {
    let name = service_name();
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn stalled_message() -> String {
    let hint = if service_name() == "daemon" {
        crate::daemon_cli::hint("restart")
    } else {
        let hint = crate::daemon_cli::hint("stop --any");
        if hint.is_empty() { hint } else { format!("{hint} (ends background sessions)") }
    };
    format!("{} did not respond \u{2014} it may be stalled{hint}", service_name())
}

fn errno_code(error: &std::io::Error) -> &'static str {
    match crate::platform::errno(&error) {
        Some(libc::ENOENT) => "ENOENT",
        Some(libc::ECONNREFUSED) => "ECONNREFUSED",
        Some(libc::ENOTSOCK) => "ENOTSOCK",
        Some(libc::EACCES) => "EACCES",
        Some(libc::EPERM) => "EPERM",
        Some(libc::ENOTDIR) => "ENOTDIR",
        Some(libc::ECONNRESET) => "ECONNRESET",
        Some(libc::ENAMETOOLONG) => "ENAMETOOLONG",
        Some(libc::ETIMEDOUT) => "ETIMEDOUT",
        Some(libc::EPIPE) => "EPIPE",
        Some(libc::ELOOP) => "ELOOP",
        Some(libc::EAGAIN) => "EAGAIN",
        Some(libc::EPROTOTYPE) => "EPROTOTYPE",
        Some(libc::EINVAL) => "EINVAL",
        Some(libc::EMFILE) => "EMFILE",
        Some(libc::ENFILE) => "ENFILE",
        _ => "UNKNOWN",
    }
}

static PIPE_NONCE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new("cc-daemon-[0-9a-f]{16}").expect("valid pattern"));
static DEVIN_PATH: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"appdata[\\/]local[\\/](programs[\\/])?devin[\\/]").expect("valid pattern")
});
static VERSION_RUN: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(\d+)(?:\.(\d+))?(?:\.(\d+))?").expect("valid pattern"));
static DOTTED_VERSION: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^(\d+)\.(\d+)\.(\d+)").expect("valid pattern"));
static ST_TERM: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^st(term)?(-|$)").expect("valid pattern"));
static RXVT_TERM: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^rxvt(-|$)").expect("valid pattern"));
static TEAMCITY: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^(9\.(0*[1-9]\d*)\.|\d{2,}\.)").expect("valid pattern"));

fn scrub(text: String) -> String {
    PIPE_NONCE.replace_all(&text, "cc-daemon-*").into_owned()
}

fn connect() -> Result<UnixStream, String> {
    let path = control_socket();
    let uid = crate::platform::getuid().unwrap_or(0);
    connect_trusted(&path, uid).map_err(scrub)
}

#[cfg(unix)]
pub(crate) fn check_socket_dirs(socket: &Path, uid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let namespace = socket.parent();
    let root = namespace.and_then(Path::parent);
    for dir in [root, namespace].into_iter().flatten() {
        let meta = match std::fs::symlink_metadata(dir) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("{}: {error}", dir.display())),
        };
        if !meta.file_type().is_dir() {
            return Err(format!("refusing untrusted daemon directory {}: not a directory", dir.display()));
        }
        if meta.uid() != uid {
            return Err(format!("refusing untrusted daemon directory {}: owned by uid {}", dir.display(), meta.uid()));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(format!(
                "refusing untrusted daemon directory {}: mode {:o}, group or other writable",
                dir.display(),
                meta.mode() & 0o777
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn connect_trusted(path: &Path, uid: u32) -> Result<UnixStream, String> {
    check_socket_dirs(path, uid)?;
    let stream = UnixStream::connect(path)
        .map_err(|error| format!("connect {} {}", errno_code(&error), path.display()))?;
    if !crate::bg_host::peer_is(&stream, uid) {
        return Err(format!("refusing daemon socket {}: listener is not owned by this user", path.display()));
    }
    Ok(stream)
}

#[cfg(windows)]
pub(crate) fn connect_trusted(path: &Path, _uid: u32) -> Result<UnixStream, String> {
    UnixStream::connect(path).map_err(|error| format!("connect {} {}", errno_code(&error), path.display()))
}

fn is_timeout(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

pub fn credential_pin(token: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(token.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn holds_credential(pin: &str) -> Option<bool> {
    let mut message = json!({"proto": PROTO, "op": "check-credential", "pin": pin});
    if let Some(key) = control_key() {
        message["auth"] = json!(key);
    }
    let reply = request_with_timeout(&message, Duration::from_secs(2));
    if truthy(reply.get("ok")) && reply.get("op").and_then(Value::as_str) == Some("check-credential") {
        reply.get("held").and_then(Value::as_bool)
    } else {
        None
    }
}

pub fn retire_if_empty(short: &str, session_id: &str) -> String {
    let mut message = json!({"proto": PROTO, "op": "retire-if-empty", "short": short, "sessionId": session_id});
    if let Some(key) = control_key() {
        message["auth"] = json!(key);
    }
    let reply = request_with_timeout(&message, Duration::from_millis(1500));
    if truthy(reply.get("ok")) {
        return if reply.get("retired") == Some(&Value::Bool(true)) { "ended" } else { "kept" }.to_string();
    }
    match reply.get("code").and_then(Value::as_str) {
        Some("ETIMEOUT") | None => "no_answer".to_string(),
        Some(code) => code.to_string(),
    }
}

pub fn request(message: &Value) -> Value {
    request_with_timeout(message, Duration::from_secs(5))
}

fn request_with_timeout(message: &Value, timeout: Duration) -> Value {
    let failure = |code: &str, error: String| json!({"ok": false, "code": code, "error": error});
    let mut stream = match connect() {
        Ok(stream) => stream,
        Err(error) => return failure("ENOCONN", error),
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    if let Err(error) = stream.write_all(format!("{message}\n").as_bytes()) {
        return failure("ENOCONN", scrub(format!("write {}", errno_code(&error))));
    }
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => {
                return failure(
                    "ENOCONN",
                    "connection dropped mid-request \u{2014} it may have restarted; retry".into(),
                )
            }
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
                    let line = String::from_utf8_lossy(&buffer[..end]).into_owned();
                    return serde_json::from_str::<Value>(&line)
                        .unwrap_or_else(|error| failure("ENOCONN", format!("JSON Parse error: {error}")));
                }
            }
            Err(error) if is_timeout(&error) => {
                return failure("ETIMEOUT", "control socket timeout".into())
            }
            Err(error) => return failure("ENOCONN", scrub(format!("read {}", errno_code(&error)))),
        }
    }
}

fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) => "null".into(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(other) => other.to_string(),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

pub fn snapshot_tail(short: &str, tail: u64) -> Result<Vec<String>, String> {
    let mut stream = connect()?;
    let message = json!({"proto": PROTO, "op": "subscribe", "short": short, "tail": tail});
    if let Err(error) = stream.write_all(format!("{message}\n").as_bytes()) {
        return Err(scrub(format!("write {}", errno_code(&error))));
    }
    let _ = stream.set_read_timeout(Some(FIRST_REPLY));
    let mut answered = false;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        let read = match stream.read(&mut chunk) {
            Ok(0) => return Err("control socket closed".into()),
            Ok(read) => read,
            Err(error) if is_timeout(&error) && !answered => return Err(stalled_message()),
            Err(error) if is_timeout(&error) => continue,
            Err(error) => return Err(scrub(format!("read {}", errno_code(&error)))),
        };
        buffer.extend_from_slice(&chunk[..read]);
        while let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=end).collect();
            if !answered {
                answered = true;
                let _ = stream.set_read_timeout(None);
            }
            let Ok(reply) = serde_json::from_slice::<Value>(&line[..line.len() - 1]) else {
                continue;
            };
            if reply.get("ok") == Some(&Value::Bool(false)) {
                return Err(js_string(reply.get("error")));
            }
            if reply.get("type").and_then(Value::as_str) == Some("snapshot") {
                let tail = match reply.get("streamTail") {
                    Some(Value::Array(items)) => items
                        .iter()
                        .map(|item| match item {
                            Value::Null => String::new(),
                            other => js_string(Some(other)),
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                return Ok(tail);
            }
        }
    }
}

pub fn replay(text: &str) -> (String, bool) {
    const KEPT_FINALS: &str = "ABCDEFGHJKLMPSTXZ@`adefm";
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut addressed = false;
    let mut index = 0;
    let c1 = |c: char| {
        matches!(c as u32, 0x00..=0x07 | 0x0e..=0x1a | 0x1c..=0x1f | 0x7f..=0x9f)
    };
    while index < chars.len() {
        let c = chars[index];
        if c != '\u{1b}' {
            if !c1(c) {
                out.push(c);
            }
            index += 1;
            continue;
        }
        let next = chars.get(index + 1).copied();
        // CSI with an optional private marker and digit/semicolon parameters.
        if next == Some('[') {
            let mut cursor = index + 2;
            let mut params = String::new();
            if let Some(&marker) = chars.get(cursor) {
                if ('<'..='?').contains(&marker) {
                    params.push(marker);
                    cursor += 1;
                }
            }
            while let Some(&p) = chars.get(cursor) {
                if p.is_ascii_digit() || p == ':' || p == ';' {
                    params.push(p);
                    cursor += 1;
                } else {
                    break;
                }
            }
            let mut intermediates = String::new();
            while let Some(&p) = chars.get(cursor) {
                if (' '..='/').contains(&p) {
                    intermediates.push(p);
                    cursor += 1;
                } else {
                    break;
                }
            }
            if let Some(&last) = chars.get(cursor) {
                if ('@'..='~').contains(&last) {
                    let sequence: String = chars[index..=cursor].iter().collect();
                    let marker = params.chars().next();
                    let private = matches!(marker, Some('?' | '>' | '<' | '='));
                    if marker == Some('?') && last == 'h' {
                        if params[1..]
                            .split(';')
                            .any(|mode| matches!(mode, "1049" | "1047" | "47"))
                        {
                            addressed = true;
                        }
                    } else if !private && intermediates.is_empty() && kept_csi(&params, last, KEPT_FINALS)
                    {
                        if last == 'H' || last == 'f' {
                            addressed = true;
                        }
                        out.push_str(&sequence);
                    }
                    index = cursor + 1;
                    continue;
                }
            }
            // An unterminated CSI at the very end is dropped whole.
            let mut tail = index + 2;
            while chars.get(tail).is_some_and(|p| ('0'..='?').contains(p)) {
                tail += 1;
            }
            while chars.get(tail).is_some_and(|p| (' '..='/').contains(p)) {
                tail += 1;
            }
            if tail == chars.len() {
                index = tail;
                continue;
            }
            // Otherwise `ESC [` is an ordinary two-character escape, below.
        }
        // OSC, DCS, SOS, PM, APC: dropped through their terminator.
        if matches!(next, Some(']' | 'P' | 'X' | '^' | '_')) {
            let mut cursor = index + 2;
            while let Some(&p) = chars.get(cursor) {
                if matches!(p, '\u{07}' | '\u{18}' | '\u{1a}' | '\u{1b}' | '\u{9c}') {
                    break;
                }
                cursor += 1;
            }
            match chars.get(cursor) {
                Some('\u{07}' | '\u{9c}') => cursor += 1,
                Some('\u{1b}') if chars.get(cursor + 1) == Some(&'\\') => cursor += 2,
                _ => {}
            }
            index = cursor;
            continue;
        }
        // ESC followed only by intermediates to the end of the text.
        let mut tail = index + 1;
        while chars.get(tail).is_some_and(|p| (' '..='/').contains(p)) {
            tail += 1;
        }
        if tail == chars.len() {
            index = tail;
            continue;
        }
        // A two-character escape: save/restore cursor and the index moves stay.
        if chars.get(tail).is_some_and(|p| ('0'..='~').contains(p)) {
            if tail == index + 1 && matches!(chars[tail], '7' | '8' | 'D' | 'E' | 'M') {
                out.push('\u{1b}');
                out.push(chars[tail]);
            }
            index = tail + 1;
            continue;
        }
        index += 1;
    }
    (out, addressed)
}

fn kept_csi(params: &str, last: char, kept: &str) -> bool {
    if !kept.contains(last) {
        return false;
    }
    if last != 'J' && last != 'T' {
        return true;
    }
    let values: Vec<Option<u64>> = params
        .split(';')
        .map(|part| {
            if part.bytes().all(|byte| byte.is_ascii_digit()) {
                Some(part.parse().unwrap_or(0))
            } else {
                None
            }
        })
        .collect();
    if last == 'J' {
        values.iter().all(|value| matches!(value, Some(0..=2)))
    } else {
        values.len() == 1 && values[0].is_some()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Detached,
    Disconnected,
    Error,
}

pub struct Ended {
    pub outcome: Outcome,
    pub msg: Option<String>,
    pub via_apc: bool,
}

impl Ended {
    pub fn error(msg: impl Into<String>) -> Ended {
        Ended { outcome: Outcome::Error, msg: Some(msg.into()), via_apc: false }
    }
}

enum Event {
    Stdin(Vec<u8>),
    StdinEnd,
    Sock(u64, Vec<u8>),
    SockClosed(u64),
    SockError(u64, String),
}

pub struct Terminal {
    tx: Sender<Event>,
    rx: Receiver<Event>,
    stop: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
    stdin_ended: bool,
    generation: u64,
}

impl Terminal {
    pub fn start() -> Terminal {
        let (tx, rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        // Windows: an attach cannot connect (no Unix sockets), so stdin is
        // never read for one.
        #[cfg(unix)]
        let reader_tx = tx.clone();
        #[cfg(unix)]
        let reader_stop = stop.clone();
        #[cfg(unix)]
        let reader = std::thread::spawn(move || {
            let mut buffer = [0u8; 65536];
            while !reader_stop.load(Ordering::Acquire) {
                let mut poll = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
                // SAFETY: one valid pollfd for the duration of the call.
                let ready = unsafe { libc::poll(&mut poll, 1, 100) };
                if reader_stop.load(Ordering::Acquire) {
                    return;
                }
                if ready == 0 {
                    continue;
                }
                if ready < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    let _ = reader_tx.send(Event::StdinEnd);
                    return;
                }
                // SAFETY: the buffer outlives the call and its length is passed.
                let read = unsafe { libc::read(0, buffer.as_mut_ptr().cast(), buffer.len()) };
                if read < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    let _ = reader_tx.send(Event::StdinEnd);
                    return;
                }
                if read == 0 {
                    let _ = reader_tx.send(Event::StdinEnd);
                    return;
                }
                if reader_tx.send(Event::Stdin(buffer[..read as usize].to_vec())).is_err() {
                    return;
                }
            }
        });
        #[cfg(not(unix))]
        let reader = None;
        #[cfg(unix)]
        let reader = Some(reader);
        Terminal { tx, rx, stop, reader, stdin_ended: false, generation: 0 }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }

    pub fn attach(&mut self, short: &str) -> Ended {
        self.generation += 1;
        let generation = self.generation;
        let tty_out = std::io::stdout().is_terminal();
        let tty_in = std::io::stdin().is_terminal();
        let (cols, rows) = terminal_size(tty_out);
        let mut stream = match connect() {
            Ok(stream) => stream,
            Err(error) => return Ended::error(error),
        };
        let mut message = Map::new();
        message.insert("proto".into(), json!(PROTO));
        message.insert("op".into(), json!("attach"));
        message.insert("short".into(), json!(short));
        if let Some(key) = control_key() {
            message.insert("auth".into(), json!(key));
        }
        let attach_id = uuid::Uuid::new_v4().to_string();
        message.insert("cols".into(), json!(cols));
        message.insert("rows".into(), json!(rows));
        message.insert("attachId".into(), json!(attach_id));
        message.insert("caps".into(), capabilities(tty_out));
        let line = format!("{}\n", Value::Object(message));
        if let Err(error) = stream.write_all(line.as_bytes()) {
            return Ended::error(scrub(format!("write {}", errno_code(&error))));
        }
        let Ok(reader) = stream.try_clone() else {
            return Ended::error("control socket closed");
        };
        spawn_socket_reader(reader, generation, self.tx.clone());

        let mut session = Session::new(short, attach_id, cols, rows, tty_out);
        let mut pending_stdin: VecDeque<Event> = VecDeque::new();
        let mut ack_buffer: Vec<u8> = Vec::new();
        let mut ack_deadline = Instant::now() + FIRST_REPLY;

        // Before the acknowledgement only the socket is read; keystrokes wait.
        let rest = loop {
            let wait = ack_deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(wait) {
                Ok(Event::Sock(id, data)) if id == generation => {
                    ack_deadline = Instant::now() + FIRST_REPLY;
                    ack_buffer.extend_from_slice(&data);
                    let Some(end) = ack_buffer.iter().position(|byte| *byte == b'\n') else {
                        continue;
                    };
                    let line = String::from_utf8_lossy(&ack_buffer[..end]).into_owned();
                    let rest = ack_buffer[end + 1..].to_vec();
                    let ack = match serde_json::from_str::<Value>(&line) {
                        Ok(ack) => ack,
                        Err(error) => {
                            return self.finish(&mut stream, &mut session, Outcome::Error, Some(format!("bad ack: JSON Parse error: {error}")), false)
                        }
                    };
                    if !matches!(ack, Value::Object(_) | Value::Array(_)) {
                        return self.finish(&mut stream, &mut session, Outcome::Error, Some("bad ack: non-object ack line".into()), false);
                    }
                    if !truthy(ack.get("ok")) {
                        let msg = format!("{}: {}", js_string(ack.get("code")), js_string(ack.get("error")));
                        return self.finish(&mut stream, &mut session, Outcome::Error, Some(msg), false);
                    }
                    session.acknowledge(&ack, tty_in);
                    break rest;
                }
                Ok(Event::SockClosed(id)) if id == generation => {
                    return self.finish(&mut stream, &mut session, Outcome::Error, Some("control socket closed".into()), false)
                }
                Ok(Event::SockError(id, error)) if id == generation => {
                    return self.finish(&mut stream, &mut session, Outcome::Error, Some(error), false)
                }
                Ok(event @ (Event::Stdin(_) | Event::StdinEnd)) => pending_stdin.push_back(event),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {
                    return self.finish(&mut stream, &mut session, Outcome::Error, Some(stalled_message()), false)
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return self.finish(&mut stream, &mut session, Outcome::Error, Some("control socket closed".into()), false)
                }
            }
        };

        let mut no_response = rest.is_empty().then(|| Instant::now() + NO_RESPONSE);
        let mut ended_now = self.stdin_ended;
        // Keystrokes typed during the handshake go first, then the bytes that
        // rode in with the acknowledgement.
        while let Some(event) = pending_stdin.pop_front() {
            match event {
                Event::Stdin(data) => {
                    if let Some(end) = session.input(&mut stream, &data) {
                        return self.finish(&mut stream, &mut session, end.0, end.1, end.2);
                    }
                }
                _ => {
                    self.stdin_ended = true;
                    ended_now = true;
                }
            }
        }
        if !rest.is_empty() {
            if let Some(end) = session.output(&rest) {
                return self.finish(&mut stream, &mut session, end.0, end.1, end.2);
            }
        }
        if ended_now {
            return self.finish(&mut stream, &mut session, Outcome::Detached, None, false);
        }
        #[cfg(unix)]
        let mut check_mode = Instant::now();
        loop {
            // Canonical input can buffer every key until Enter. Check even
            // when no input arrives, but never change another job's tty.
            #[cfg(unix)]
            if tty_in && check_mode.elapsed() >= Duration::from_millis(250) {
                check_mode = Instant::now();
                if session.raw_set || crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
                    repair_foreground_input();
                }
            }
            let mut wait = Duration::from_millis(if tty_out { 250 } else { 1000 });
            if let Some(deadline) = no_response {
                wait = wait.min(deadline.saturating_duration_since(Instant::now()));
            }
            if let Some(due) = session.resize_due {
                wait = wait.min(due.saturating_duration_since(Instant::now()));
            }
            match self.rx.recv_timeout(wait) {
                Ok(Event::Stdin(data)) => {
                    if let Some(end) = session.input(&mut stream, &data) {
                        return self.finish(&mut stream, &mut session, end.0, end.1, end.2);
                    }
                }
                Ok(Event::StdinEnd) => {
                    self.stdin_ended = true;
                    return self.finish(&mut stream, &mut session, Outcome::Detached, None, false);
                }
                Ok(Event::Sock(id, data)) if id == generation => {
                    no_response = None;
                    if let Some(end) = session.output(&data) {
                        return self.finish(&mut stream, &mut session, end.0, end.1, end.2);
                    }
                }
                Ok(Event::SockClosed(id)) if id == generation => {
                    return self.finish(&mut stream, &mut session, Outcome::Disconnected, Some("control socket closed".into()), false)
                }
                Ok(Event::SockError(id, error)) if id == generation => {
                    return self.finish(&mut stream, &mut session, Outcome::Error, Some(error), false)
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return self.finish(&mut stream, &mut session, Outcome::Detached, None, false)
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            if no_response.is_some_and(|deadline| Instant::now() >= deadline) {
                let msg = format!("ENORESPONSE: {NOT_RESPONDING}");
                return self.finish(&mut stream, &mut session, Outcome::Error, Some(msg), false);
            }
            session.poll_resize();
        }
    }

    fn finish(
        &mut self,
        stream: &mut UnixStream,
        session: &mut Session,
        outcome: Outcome,
        msg: Option<String>,
        via_apc: bool,
    ) -> Ended {
        session.restore();
        let _ = stream.shutdown(std::net::Shutdown::Both);
        // Late events from this connection are ignored from here on.
        self.generation += 1;
        Ended { outcome, msg, via_apc }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_socket_reader(mut reader: UnixStream, generation: u64, tx: Sender<Event>) {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 65536];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => {
                    let _ = tx.send(Event::SockClosed(generation));
                    return;
                }
                Ok(read) => {
                    if tx.send(Event::Sock(generation, buffer[..read].to_vec())).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => {
                    let message = scrub(format!("read {}", errno_code(&error)));
                    let _ = tx.send(Event::SockError(generation, message));
                    return;
                }
            }
        }
    });
}

fn terminal_size(tty_out: bool) -> (u16, u16) {
    if !tty_out {
        return (120, 30);
    }
    match crossterm::terminal::size() {
        Ok((cols, rows)) => (if cols == 0 { 120 } else { cols }, if rows == 0 { 30 } else { rows }),
        Err(_) => (120, 30),
    }
}

const DETACH_APC: &[u8] = b"\x1b_cc-daemon-detach\x1b\\";
const DETACH_MSG: &[u8] = b"\x1b_cc-detach-msg;";
const ST: &[u8] = b"\x1b\\";
const HINT: &[u8] = b"\x1b_cc-daemon-hint\x1b\\";
const IMARK: &[u8] = b"\x1b_cc-d-imark;";
const DAEMON_APC: &[u8] = b"\x1b_cc-d";
const WIN32_INPUT: &[u8] = b"\x1b[?9001";
const IMARK_MAX: usize = 512;
const TRACKED_MODES: [u32; 7] = [1000, 1002, 1003, 1004, 1006, 2004, 2031];

const CTRL_B: u8 = 2;
const CTRL_Z: u8 = 26;
const PREFIX_DETACH: u8 = b'd';

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| offset + from)
}

fn partial_suffix(data: &[u8], marker: &[u8]) -> usize {
    let longest = data.len().min(marker.len() - 1);
    (1..=longest)
        .rev()
        .find(|&len| data[data.len() - len..] == marker[..len])
        .unwrap_or(0)
}

fn ctrl_csi_u(data: &[u8], at: usize, code: u32) -> usize {
    if data.get(at) != Some(&0x1b) || data.get(at + 1) != Some(&b'[') {
        return 0;
    }
    let mut cursor = at + 2;
    let number = |cursor: &mut usize| -> i64 {
        let mut value: i64 = -1;
        for _ in 0..8 {
            match data.get(*cursor) {
                Some(digit @ b'0'..=b'9') => {
                    value = value.max(0) * 10 + i64::from(digit - b'0');
                    *cursor += 1;
                }
                _ => break,
            }
        }
        value
    };
    let primary = number(&mut cursor);
    if primary < 0 {
        return 0;
    }
    let mut alternate = -1;
    if data.get(cursor) == Some(&b':') {
        cursor += 1;
        number(&mut cursor);
        if data.get(cursor) == Some(&b':') {
            cursor += 1;
            alternate = number(&mut cursor);
        }
    }
    if data.get(cursor) != Some(&b';') || data.get(cursor + 1) != Some(&b'5') || data.get(cursor + 2) != Some(&b'u') {
        return 0;
    }
    let key = if primary > 127 && alternate >= 0 { alternate } else { primary };
    if key == i64::from(code) {
        cursor + 3 - at
    } else {
        0
    }
}

fn starts(data: &[u8], at: usize, needle: &[u8]) -> bool {
    data.len() >= at + needle.len() && &data[at..at + needle.len()] == needle
}

#[derive(Default)]
pub(crate) struct Modes {
    pub(crate) on: Vec<u32>,
    carry: String,
}

impl Modes {
    pub(crate) fn feed(&mut self, text: &str) {
        static SET: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\x1b\[\?([\d;]+)([hl])").expect("valid pattern"));
        static PARTIAL: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"^\x1b(\[(\?[\d;]*)?)?$").expect("valid pattern"));
        let joined = format!("{}{text}", self.carry);
        let mut consumed = 0;
        for capture in SET.captures_iter(&joined) {
            let enable = &capture[2] == "h";
            for part in capture[1].split(';') {
                let Ok(mode) = part.parse::<u32>() else { continue };
                if !TRACKED_MODES.contains(&mode) {
                    continue;
                }
                let present = self.on.contains(&mode);
                if enable && !present {
                    self.on.push(mode);
                } else if !enable && present {
                    self.on.retain(|&existing| existing != mode);
                }
            }
            consumed = capture.get(0).map_or(consumed, |whole| whole.end());
        }
        let chars: Vec<char> = joined.chars().collect();
        let consumed_chars = joined[..consumed].chars().count();
        let window_start = consumed_chars.max(chars.len().saturating_sub(16));
        let window: String = chars[window_start..].iter().collect();
        self.carry = match window.rfind('\u{1b}') {
            Some(at) if PARTIAL.is_match(&window[at..]) => window[at..].to_string(),
            _ => String::new(),
        };
    }
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&byte| byte as char).collect()
}

fn write_out(bytes: &[u8]) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(bytes);
    let _ = stdout.flush();
}

struct Session {
    short: String,
    attach_id: String,
    acked: bool,
    raw_set: bool,
    tty_out: bool,
    modes: Modes,
    prefix_armed: bool,
    last_input: Instant,
    imark_carry: Vec<u8>,
    detach_carry: Vec<u8>,
    win32_carry: Vec<u8>,
    hint_carry: Vec<u8>,
    in_hint: bool,
    in_apc: bool,
    apc_escape: bool,
    cols: u16,
    rows: u16,
    burst_from: Option<(u16, u16)>,
    resize_due: Option<Instant>,
    progress: bool,
    unknown_sequence_bug: bool,
    extended_keys: bool,
    in_alt: bool,
    clear_first: bool,
}

static VIEW_ALT_SCREEN: AtomicBool = AtomicBool::new(false);

pub fn set_view_alt_screen(on: bool) {
    VIEW_ALT_SCREEN.store(on, Ordering::Release);
}

impl Session {
    fn new(short: &str, attach_id: String, cols: u16, rows: u16, tty_out: bool) -> Session {
        let terminal = terminal_name();
        let unknown_sequence_bug = prints_unknown_sequences();
        let extended_keys = extended_keys(terminal.as_deref());
        Session {
            short: short.to_string(),
            attach_id,
            acked: false,
            raw_set: false,
            tty_out,
            modes: Modes::default(),
            prefix_armed: false,
            last_input: Instant::now(),
            imark_carry: Vec::new(),
            detach_carry: Vec::new(),
            win32_carry: Vec::new(),
            hint_carry: Vec::new(),
            in_hint: false,
            in_apc: false,
            apc_escape: false,
            cols,
            rows,
            burst_from: None,
            resize_due: None,
            progress: progress_reporting(tty_out),
            unknown_sequence_bug,
            extended_keys,
            in_alt: VIEW_ALT_SCREEN.load(Ordering::Acquire),
            clear_first: false,
        }
    }

    fn acknowledge(&mut self, ack: &Value, tty_in: bool) {
        self.acked = true;
        let modes: String = if ack.get("op").and_then(Value::as_str) == Some("attach") {
            match ack.get("decModes") {
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| format!("\x1b[?{}h", js_string(Some(item))))
                    .collect(),
                _ => String::new(),
            }
        } else {
            String::new()
        };
        self.modes.feed(&modes);
        if tty_in && !crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
            self.raw_set = enable_raw_mode();
        }
        // A worker on another version gets the legacy kitty flags.
        let push = if !self.extended_keys {
            ""
        } else if ack.get("op").and_then(Value::as_str) == Some("attach")
            && ack.get("workerCliVersion").and_then(Value::as_str) == Some(crate::VERSION)
        {
            "\x1b[>5u\x1b[>4;2m"
        } else {
            "\x1b[>1u\x1b[>4;2m"
        };
        if self.in_alt {
            write_out(format!("\x1b[?25l{push}{modes}").as_bytes());
            self.clear_first = true;
        } else {
            write_out(format!("\x1b[?1049h\x1b[2J\x1b[H{push}{modes}\n  \x1b[2mAttaching\u{2026}\x1b[0m\n").as_bytes());
        }
        self.last_input = Instant::now();
        let (cols, rows) = terminal_size(self.tty_out);
        if (cols, rows) != (self.cols, self.rows) {
            self.schedule_resize(cols, rows);
        }
    }

    fn input(&mut self, stream: &mut UnixStream, data: &[u8]) -> Option<(Outcome, Option<String>, bool)> {
        if self.last_input.elapsed() > Duration::from_secs(5) {
            self.reassert_focus();
        }
        self.last_input = Instant::now();
        let mut start = 0;
        let mut index = 0;
        let send = |stream: &mut UnixStream, bytes: &[u8]| {
            let _ = stream.write_all(bytes);
        };
        while index < data.len() {
            let byte = data[index];
            if self.prefix_armed {
                self.prefix_armed = false;
                if index > start {
                    send(stream, &data[start..index]);
                }
                if byte == PREFIX_DETACH {
                    return Some((Outcome::Detached, None, false));
                }
                send(stream, &[CTRL_B, byte]);
                start = index + 1;
                index += 1;
                continue;
            }
            if byte == CTRL_Z || ctrl_csi_u(data, index, 122) > 0 || starts(data, index, b"\x1b[27;5;122~") {
                if index > start {
                    send(stream, &data[start..index]);
                }
                return Some((Outcome::Detached, None, false));
            }
            let prefix = if byte == CTRL_B {
                1
            } else {
                let csi = ctrl_csi_u(data, index, 98);
                if csi > 0 {
                    csi
                } else if starts(data, index, b"\x1b[27;5;98~") {
                    10
                } else {
                    0
                }
            };
            if prefix > 0 {
                if index > start {
                    send(stream, &data[start..index]);
                }
                index += prefix;
                start = index;
                self.prefix_armed = true;
                continue;
            }
            index += 1;
        }
        if start < data.len() {
            send(stream, &data[start..]);
        }
        None
    }

    fn output(&mut self, data: &[u8]) -> Option<(Outcome, Option<String>, bool)> {
        let cleaned = self.strip_imarks(data);
        let mut joined = std::mem::take(&mut self.detach_carry);
        joined.extend_from_slice(&cleaned);
        if let Some(at) = find(&joined, DETACH_APC, 0) {
            let before = joined[..at].to_vec();
            if !before.is_empty() {
                let shown = self.strip_win32(&before);
                if !shown.is_empty() {
                    self.render(&shown);
                }
            }
            self.win32_carry.clear();
            let msg = find(&before, DETACH_MSG, 0).and_then(|start| {
                let body = start + DETACH_MSG.len();
                find(&before, ST, body).map(|end| String::from_utf8_lossy(&before[body..end]).into_owned())
            });
            return Some((Outcome::Detached, msg, true));
        }
        let keep = partial_suffix(&joined, DETACH_APC);
        let body = &joined[..joined.len() - keep];
        if !body.is_empty() {
            let shown = self.strip_win32(body);
            if !shown.is_empty() {
                self.render(&shown);
            }
        }
        self.detach_carry = joined[joined.len() - keep..].to_vec();
        None
    }

    fn strip_imarks(&mut self, data: &[u8]) -> Vec<u8> {
        let mut buffer = std::mem::take(&mut self.imark_carry);
        buffer.extend_from_slice(data);
        let mut out = Vec::with_capacity(buffer.len());
        let mut copied = 0;
        let mut search = 0;
        while let Some(at) = find(&buffer, IMARK, search) {
            let body = at + IMARK.len();
            let Some(end) = find(&buffer, ST, body) else {
                let rest = &buffer[at..];
                let aborted = rest.len() > IMARK.len() + IMARK_MAX
                    || buffer[body..]
                        .iter()
                        .enumerate()
                        .any(|(offset, &byte)| byte == 24 || byte == 26 || (byte == 27 && body + offset < buffer.len() - 1));
                if aborted {
                    search = body;
                    continue;
                }
                out.extend_from_slice(&buffer[copied..at]);
                self.imark_carry = rest.to_vec();
                return out;
            };
            let is_mark = end - body <= IMARK_MAX
                && serde_json::from_slice::<Value>(&buffer[body..end]).is_ok_and(|value| {
                    matches!(value.get("kind").and_then(Value::as_str), Some("content_paint" | "prompt_idle"))
                });
            if is_mark {
                out.extend_from_slice(&buffer[copied..at]);
                copied = end + ST.len();
                search = copied;
            } else {
                search = body;
            }
        }
        let keep = partial_suffix(&buffer[search.min(buffer.len())..], IMARK);
        out.extend_from_slice(&buffer[copied..buffer.len() - keep]);
        self.imark_carry = buffer[buffer.len() - keep..].to_vec();
        out
    }

    fn strip_win32(&mut self, data: &[u8]) -> Vec<u8> {
        let mut buffer = std::mem::take(&mut self.win32_carry);
        buffer.extend_from_slice(data);
        let mut out = Vec::with_capacity(buffer.len());
        let mut copied = 0;
        let mut search = 0;
        while let Some(at) = find(&buffer, WIN32_INPUT, search) {
            let after = at + WIN32_INPUT.len();
            if after >= buffer.len() {
                out.extend_from_slice(&buffer[copied..at]);
                self.win32_carry = buffer[at..].to_vec();
                return out;
            }
            if matches!(buffer[after], b'h' | b'l') {
                out.extend_from_slice(&buffer[copied..at]);
                copied = after + 1;
                search = copied;
            } else {
                search = at + 1;
            }
        }
        let keep = partial_suffix(&buffer[copied..], WIN32_INPUT);
        out.extend_from_slice(&buffer[copied..buffer.len() - keep]);
        self.win32_carry = buffer[buffer.len() - keep..].to_vec();
        out
    }

    fn render(&mut self, data: &[u8]) {
        let mut buffer = std::mem::take(&mut self.hint_carry);
        buffer.extend_from_slice(data);
        let mut pieces: Vec<&[u8]> = Vec::new();
        let mut meaningful = false;
        let mut hinted = false;
        let mut from = 0;
        while let Some(at) = find(&buffer, HINT, from) {
            if at > from {
                pieces.push(&buffer[from..at]);
                if self.in_hint {
                    hinted = true;
                } else {
                    meaningful = self.has_content(&buffer[from..at]) || meaningful;
                }
            }
            self.in_hint = !self.in_hint;
            from = at + HINT.len();
        }
        let rest = &buffer[from..];
        let keep = partial_suffix(rest, HINT);
        let tail = &rest[..rest.len() - keep];
        let carry = rest[rest.len() - keep..].to_vec();
        if !tail.is_empty() {
            pieces.push(tail);
            if self.in_hint {
                hinted = true;
            } else {
                meaningful = self.has_content(tail) || meaningful;
            }
        }
        let out: Vec<u8> = pieces.concat();
        self.hint_carry = carry;
        if out.is_empty() {
            return;
        }
        if self.clear_first && (meaningful || hinted) {
            self.clear_first = false;
            write_out(b"\x1b[2J\x1b[H");
        }
        write_out(&out);
        if meaningful || hinted {
            self.modes.feed(&latin1(&out));
        }
    }

    fn has_content(&mut self, data: &[u8]) -> bool {
        let mut found = false;
        let mut index = 0;
        if self.apc_escape {
            self.apc_escape = false;
            self.in_apc = false;
            if data.first() == Some(&b'\\') {
                index = 1;
            }
        }
        while index < data.len() {
            if self.in_apc {
                let mut cursor = index;
                while cursor < data.len() && !matches!(data[cursor], 27 | 24 | 26) {
                    cursor += 1;
                }
                if cursor >= data.len() {
                    return found;
                }
                if data[cursor] != 27 {
                    self.in_apc = false;
                    index = cursor + 1;
                    continue;
                }
                if cursor == data.len() - 1 {
                    self.apc_escape = true;
                    return found;
                }
                self.in_apc = false;
                index = if data[cursor + 1] == b'\\' { cursor + 2 } else { cursor };
                continue;
            }
            let Some(at) = find(data, DAEMON_APC, index) else {
                return true;
            };
            found = found || at > index;
            self.in_apc = true;
            index = at + DAEMON_APC.len();
        }
        found
    }

    fn reassert_focus(&self) {
        if self.modes.on.contains(&1004) {
            let modes: String = self.modes.on.iter().map(|mode| format!("\x1b[?{mode}h")).collect();
            write_out(modes.as_bytes());
        }
    }

    fn schedule_resize(&mut self, cols: u16, rows: u16) {
        if self.resize_due.is_none() {
            self.burst_from = Some((self.cols, self.rows));
        }
        self.cols = cols;
        self.rows = rows;
        self.resize_due = Some(Instant::now() + Duration::from_millis(50));
    }

    fn poll_resize(&mut self) {
        if !self.acked || !self.tty_out {
            return;
        }
        let (cols, rows) = terminal_size(true);
        if (cols, rows) != (self.cols, self.rows) {
            self.schedule_resize(cols, rows);
        }
        let Some(due) = self.resize_due else { return };
        if Instant::now() < due {
            return;
        }
        self.resize_due = None;
        if let Some((from_cols, from_rows)) = self.burst_from.take() {
            if self.cols < from_cols || self.rows < from_rows {
                write_out(b"\x1b[2J\x1b[H");
            }
        }
        self.reassert_focus();
        let message = json!({
            "proto": PROTO,
            "op": "resize",
            "short": self.short,
            "cols": self.cols,
            "rows": self.rows,
            "attachId": self.attach_id,
        });
        std::thread::spawn(move || {
            request(&message);
        });
    }

    fn restore(&mut self) {
        if self.acked {
            let mut out = String::from("\x1b[?2026l");
            if !self.in_alt {
                out.push_str("\x1b[<u\x1b[?1049l");
                if !self.unknown_sequence_bug {
                    out.push_str("\x1b[>4m");
                }
            }
            // Reset the outer screen too: the attached process can change
            // terminal modes without the client observing every transition.
            out.push_str("\x1b(B\x0f\x1b[0m\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\
                          \x1b[?1004l\x1b[?2031l\x1b[?2004l\x1b[?7h\x1b[<u\x1b[?25h\x1b7\x1b[r\x1b8");
            if self.progress {
                out.push_str("\x1b]9;4;0;\x07");
            }
            write_out(out.as_bytes());
            self.acked = false;
        }
        if self.raw_set {
            let _ = crossterm::terminal::disable_raw_mode();
            self.raw_set = false;
        }
    }
}

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok()
}

fn env_set(name: &str) -> bool {
    env(name).is_some_and(|value| !value.is_empty())
}

pub(crate) fn terminal_name() -> Option<String> {
    if env_set("CURSOR_TRACE_ID") {
        return Some("cursor".into());
    }
    let askpass = env("VSCODE_GIT_ASKPASS_MAIN").unwrap_or_default().to_lowercase();
    if askpass.contains("cursor") {
        return Some("cursor".into());
    }
    if askpass.contains("windsurf")
        || askpass.contains("devin.app")
        || askpass.contains("devin desktop")
        || askpass.contains("devin-desktop")
        || DEVIN_PATH.is_match(&askpass)
    {
        return Some("windsurf".into());
    }
    if askpass.contains("antigravity") {
        return Some("antigravity".into());
    }
    if let Some(bundle) = env("__CFBundleIdentifier").filter(|value| !value.is_empty()) {
        let bundle = bundle.to_lowercase();
        if bundle.contains("vscodium") {
            return Some("codium".into());
        }
        if bundle.contains("windsurf") || bundle.contains("devin") {
            return Some("windsurf".into());
        }
        if bundle.contains("com.google.android.studio") {
            return Some("androidstudio".into());
        }
        for ide in [
            "pycharm", "intellij", "webstorm", "phpstorm", "rubymine", "clion", "goland", "rider",
            "datagrip", "appcode", "dataspell", "aqua", "gateway", "fleet", "jetbrains", "androidstudio",
        ] {
            if bundle.contains(ide) {
                return Some(ide.into());
            }
        }
    }
    if env_set("VisualStudioVersion") {
        return Some("visualstudio".into());
    }
    if env("TERMINAL_EMULATOR").as_deref() == Some("JetBrains-JediTerm") {
        return Some("pycharm".into());
    }
    let term = env("TERM").unwrap_or_default();
    if term == "xterm-ghostty" {
        return Some("ghostty".into());
    }
    if term.contains("kitty") {
        return Some("kitty".into());
    }
    if let Some(program) = env("TERM_PROGRAM").filter(|value| !value.is_empty()) {
        let lower = program.to_lowercase();
        if lower == "devin" || lower == "devin desktop" || lower == "devin-desktop" {
            return Some("windsurf".into());
        }
        return Some(program);
    }
    for (name, label) in [
        ("TMUX", "tmux"),
        ("STY", "screen"),
        ("KONSOLE_VERSION", "konsole"),
        ("GNOME_TERMINAL_SERVICE", "gnome-terminal"),
        ("XTERM_VERSION", "xterm"),
        ("VTE_VERSION", "vte-based"),
        ("TERMINATOR_UUID", "terminator"),
        ("KITTY_WINDOW_ID", "kitty"),
        ("ALACRITTY_LOG", "alacritty"),
        ("TILIX_ID", "tilix"),
        ("WT_SESSION", "windows-terminal"),
    ] {
        if env_set(name) {
            return Some(label.into());
        }
    }
    if env_set("SESSIONNAME") && term == "cygwin" {
        return Some("cygwin".into());
    }
    if let Some(msystem) = env("MSYSTEM").filter(|value| !value.is_empty()) {
        return Some(msystem.to_lowercase());
    }
    if env_set("ConEmuANSI") || env_set("ConEmuPID") || env_set("ConEmuTask") {
        return Some("conemu".into());
    }
    if let Some(distro) = env("WSL_DISTRO_NAME").filter(|value| !value.is_empty()) {
        return Some(format!("wsl-{distro}"));
    }
    if ssh_session() {
        return Some("ssh-session".into());
    }
    if !term.is_empty() {
        for family in ["alacritty", "rxvt", "termite"] {
            if term.contains(family) {
                return Some(family.into());
            }
        }
        return Some(term);
    }
    if !std::io::stdout().is_terminal() {
        return Some("non-interactive".into());
    }
    None
}

fn ssh_session() -> bool {
    env_set("SSH_CONNECTION") || env_set("SSH_CLIENT") || env_set("SSH_TTY")
}

fn coerce_version(text: &str) -> Option<(u64, u64, u64)> {
    let capture = VERSION_RUN.captures(text)?;
    let part = |index: usize| -> Option<u64> { capture.get(index).map_or(Some(0), |m| m.as_str().parse().ok()) };
    Some((part(1)?, part(2)?, part(3)?))
}

fn progress_reporting(tty_out: bool) -> bool {
    if !tty_out || env_set("WT_SESSION") {
        return false;
    }
    if env_set("ConEmuANSI") || env_set("ConEmuPID") || env_set("ConEmuTask") {
        return true;
    }
    let Some(version) = env("TERM_PROGRAM_VERSION").and_then(|value| coerce_version(&value)) else {
        return false;
    };
    match env("TERM_PROGRAM").as_deref() {
        Some("ghostty") => version >= (1, 2, 0),
        Some("iTerm.app") => version >= (3, 6, 6),
        _ => false,
    }
}

pub(crate) fn prints_unknown_sequences() -> bool {
    let terminal = terminal_name();
    let vte = env_set("VTE_VERSION")
        && matches!(terminal.as_deref(), Some("vte-based" | "gnome-terminal"))
        && env("TERM").unwrap_or_default().trim().starts_with("xterm")
        && !env_set("TMUX")
        && !env_set("STY")
        && env("ZELLIJ").is_none()
        && ![
            "XTERM_VERSION",
            "ALACRITTY_WINDOW_ID",
            "ALACRITTY_LOG",
            "KITTY_WINDOW_ID",
            "WEZTERM_PANE",
            "INSIDE_EMACS",
            "VIM_TERMINAL",
            "NVIM",
        ]
        .iter()
        .any(|name| env_set(name));
    vte && env("VTE_VERSION").and_then(|value| value.trim().parse::<i64>().ok()).is_some_and(|value| value < 5300)
}

pub(crate) fn color_level(tty_out: bool) -> u8 {
    let forced = env("FORCE_COLOR").map(|value| match value.as_str() {
        "" | "true" => 1,
        "false" => 0,
        other => other.parse::<i64>().map_or(1, |level| level.clamp(0, 3) as u8),
    });
    if forced == Some(0) {
        return 0;
    }
    if env("TF_BUILD").is_some() && env("AGENT_NAME").is_some() {
        return 1;
    }
    if !tty_out && forced.is_none() {
        return 0;
    }
    let floor = forced.unwrap_or(0);
    let term = env("TERM").unwrap_or_default();
    if term == "dumb" {
        return floor;
    }
    if env("CI").is_some() {
        if ["GITHUB_ACTIONS", "GITEA_ACTIONS", "CIRCLECI"].iter().any(|name| env(name).is_some()) {
            return 3;
        }
        if ["TRAVIS", "APPVEYOR", "GITLAB_CI", "BUILDKITE", "DRONE"].iter().any(|name| env(name).is_some())
            || env("CI_NAME").as_deref() == Some("codeship")
        {
            return 1;
        }
        return floor;
    }
    if let Some(version) = env("TEAMCITY_VERSION") {
        return u8::from(TEAMCITY.is_match(&version));
    }
    if env("COLORTERM").as_deref() == Some("truecolor") {
        return 3;
    }
    if matches!(term.as_str(), "xterm-kitty" | "xterm-ghostty" | "wezterm") {
        return 3;
    }
    match env("TERM_PROGRAM").as_deref() {
        Some("iTerm.app") => {
            let major = env("TERM_PROGRAM_VERSION")
                .and_then(|value| value.split('.').next().and_then(|part| part.parse::<u64>().ok()))
                .unwrap_or(0);
            return if major >= 3 { 3 } else { 2 };
        }
        Some("Apple_Terminal") => return 2,
        _ => {}
    }
    let lower = term.to_lowercase();
    if lower.ends_with("-256") || lower.ends_with("-256color") {
        return 2;
    }
    let basic = ["screen", "xterm", "vt100", "vt220", "rxvt"].iter().any(|prefix| lower.starts_with(prefix))
        || ["color", "ansi", "cygwin", "linux"].iter().any(|part| lower.contains(part));
    if basic || crate::runtime_env::var_os("COLORTERM").is_some() {
        return 1;
    }
    floor
}

pub(crate) fn claude_color_level(tty_out: bool) -> u8 {
    let mut level = color_level(tty_out);
    let no_color = env_str("NO_COLOR").is_some();
    let forced = env("FORCE_COLOR").is_some();
    if no_color && !forced && level > 0 {
        level = 0;
    }
    if env_str("TERM_PROGRAM").as_deref() == Some("vscode") && level == 2 {
        level = 3;
    }
    let truecolor = ["alacritty", "contour", "foot", "ghostty", "rio", "wezterm", "xterm-ghostty", "xterm-kitty"];
    if tty_out && !no_color && !forced && env_str("TERM").is_some_and(|term| truecolor.contains(&term.as_str())) && level < 3 {
        level = 3;
    }
    if env_str("CLAUDE_CODE_TMUX_TRUECOLOR").is_none() && env_str("TMUX").is_some() && level > 2 {
        level = 2;
    }
    level
}

pub(crate) fn force_hyperlink() -> Option<bool> {
    let force = env("FORCE_HYPERLINK").filter(|value| !value.is_empty())?;
    Some(!(crate::env_registry::parse_tri(Some(&force)) == Some(false) || js_parse_int(&force) == Some(0)))
}

pub(crate) fn hyperlinks(tty_out: bool, colors: u8) -> bool {
    let supported = if let Some(force) = env("FORCE_HYPERLINK") {
        !(!force.is_empty() && force.trim().parse::<i64>() == Ok(0))
    } else if env_set("NETLIFY") {
        true
    } else if colors == 0 || !tty_out || env_set("CI") || env_set("TEAMCITY_VERSION") {
        false
    } else if let Some(program) = env("TERM_PROGRAM").filter(|value| !value.is_empty()) {
        let version = env("TERM_PROGRAM_VERSION").and_then(|value| coerce_version(&value)).unwrap_or((0, 0, 0));
        match program.as_str() {
            "iTerm.app" => if version.0 == 3 { version.1 >= 1 } else { version.0 > 3 },
            "WezTerm" => version.0 >= 20200620,
            "vscode" => version.0 > 1 || (version.0 == 1 && version.1 >= 72),
            "ghostty" => true,
            _ => false,
        }
    } else if let Some(vte) = env("VTE_VERSION").filter(|value| !value.is_empty()) {
        if vte == "0.50.0" {
            false
        } else {
            let version = coerce_version(&vte).unwrap_or((0, 0, 0));
            version.0 > 0 || version.1 >= 50
        }
    } else {
        false
    };
    if env("FORCE_HYPERLINK").is_some() || supported {
        return supported;
    }
    let program = env("TERM_PROGRAM").unwrap_or_default();
    if ["ghostty", "Hyper", "kitty", "alacritty", "iTerm.app", "iTerm2", "WarpTerminal"].contains(&program.as_str()) {
        return true;
    }
    if env("TERMINAL_EMULATOR").as_deref() == Some("JetBrains-JediTerm") {
        return true;
    }
    if env_set("WT_SESSION") && program != "tmux" && !env_set("TMUX") {
        return true;
    }
    if program == "tmux" {
        let version = env("TERM_PROGRAM_VERSION").unwrap_or_default();
        let mut parts = version.split('.');
        let major = parts.next().and_then(|part| part.parse::<i64>().ok());
        let minor = parts.next().and_then(|part| part.parse::<i64>().ok());
        if major.is_some_and(|major| major > 3) || (major == Some(3) && minor.is_some_and(|minor| minor >= 4)) {
            return true;
        }
    }
    let lc = env("LC_TERMINAL").unwrap_or_default();
    if ["ghostty", "Hyper", "kitty", "alacritty", "iTerm.app", "iTerm2", "WarpTerminal"].contains(&lc.as_str()) {
        return true;
    }
    env("TERM").unwrap_or_default().contains("kitty")
}

fn wheel_flood() -> bool {
    if crate::runtime_env::var_os("CURSOR_TRACE_ID").is_some() {
        return true;
    }
    if env("VSCODE_GIT_ASKPASS_MAIN").is_some_and(|value| value.contains("cursor")) {
        return true;
    }
    if env("TERM_PROGRAM").as_deref() == Some("vscode") {
        if let Some(capture) = env("TERM_PROGRAM_VERSION").as_deref().and_then(|value| DOTTED_VERSION.captures(value)) {
            let number = |index: usize| capture[index].parse::<u64>().unwrap_or(0);
            let packed = number(1) * 1_000_000 + number(2) * 1000 + number(3);
            return (1_092_000..1_105_000).contains(&packed);
        }
    }
    false
}

fn may_write_hyperlinks(tty_out: bool) -> bool {
    if bg_worker() {
        return false;
    }
    if let Some(force) = env("FORCE_HYPERLINK").filter(|value| !value.is_empty()) {
        let value = force.trim().to_ascii_lowercase();
        return !matches!(value.as_str(), "false" | "no" | "off") && js_parse_int(&force) != Some(0);
    }
    let term = env("TERM").unwrap_or_default();
    let dumb = term == "dumb" || (term.is_empty() && !cfg!(windows));
    let screen = env_set("STY") || (term.starts_with("screen") && !env_set("TMUX"));
    tty_out && !dumb && !screen && !prints_unknown_sequences()
}

fn capabilities(tty_out: bool) -> Value {
    let colors = color_level(tty_out);
    let mux = if env_set("TMUX") {
        Value::from("tmux")
    } else if crate::runtime_env::var_os("ZELLIJ").is_some() {
        Value::from("zellij")
    } else if env_set("STY") {
        Value::from("screen")
    } else {
        Value::Null
    };
    let term = env("TERM");
    let key_dialect = match term.as_deref() {
        Some(value) if ST_TERM.is_match(value) => Value::from("st"),
        Some(value) if RXVT_TERM.is_match(value) => Value::from("rxvt"),
        _ => Value::Null,
    };
    let editor = env("VISUAL")
        .filter(|value| !value.is_empty())
        .or_else(|| env("EDITOR").filter(|value| !value.is_empty()));
    let mut caps = Map::new();
    caps.insert("imark".into(), json!(true));
    caps.insert("terminal".into(), json!(terminal_name()));
    caps.insert("mux".into(), mux);
    caps.insert("ssh".into(), json!(ssh_session()));
    caps.insert("wheelFlood".into(), json!(wheel_flood()));
    caps.insert("hyperlinks".into(), json!(hyperlinks(tty_out, colors)));
    caps.insert("mayWriteHyperlinks".into(), json!(may_write_hyperlinks(tty_out)));
    caps.insert("progressReporting".into(), json!(progress_reporting(tty_out)));
    caps.insert("printsUnknownSequences".into(), json!(prints_unknown_sequences()));
    caps.insert("wtSession".into(), json!(env_set("WT_SESSION")));
    caps.insert("isVscodeTerm".into(), json!(env("TERM_PROGRAM").as_deref() == Some("vscode")));
    caps.insert("isGhosttyXtv".into(), json!(false));
    caps.insert("keyDialect".into(), key_dialect);
    caps.insert("browser".into(), json!(env("BROWSER")));
    caps.insert("colorLevel".into(), json!(claude_color_level(tty_out)));
    caps.insert("programStatus".into(), json!(false));
    if let Some(sync) = sync_output(&env) {
        caps.insert("syncOutput".into(), json!(sync));
    }
    caps.insert("editor".into(), json!(editor));
    if let Some(theme) = crate::system_theme::current() {
        caps.insert("systemTheme".into(), json!(theme));
    }
    if let Some(tmux) = env("TMUX").filter(|value| !value.is_empty()) {
        let socket = tmux.split(',').next().unwrap_or_default().to_string();
        caps.insert("tmuxSocket".into(), json!(socket));
    }
    Value::Object(caps)
}

fn env_str(name: &str) -> Option<String> {
    env(name).map(|value| value.trim().to_string()).filter(|value| !value.is_empty())
}

fn truthy_text(value: Option<&str>) -> bool {
    value.is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn bg_worker() -> bool {
    env_str("CLAUDE_CODE_SESSION_KIND").as_deref() == Some("bg")
}

const EXTENDED_KEYS_TERMINALS: [&str; 7] = ["iTerm.app", "kitty", "WezTerm", "ghostty", "tmux", "windows-terminal", "WarpTerminal"];

pub(crate) fn extended_keys(terminal: Option<&str>) -> bool {
    !bg_worker() && terminal.is_some_and(|terminal| EXTENDED_KEYS_TERMINALS.contains(&terminal))
}

fn sync_output(get: &dyn Fn(&str) -> Option<String>) -> Option<bool> {
    let text = |name: &str| get(name).map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
    if text("TMUX").is_some() {
        return None;
    }
    // A session hosted by the service reads the attacher's caps, which an
    // attaching client never holds.
    if text("CLAUDE_BG_BACKEND").as_deref() == Some("daemon") {
        return Some(true);
    }
    if truthy_text(get("CLAUDE_CODE_FORCE_SYNC_OUTPUT").as_deref()) {
        return Some(true);
    }
    if get("TERMINAL_EMULATOR").as_deref() == Some("JetBrains-JediTerm") {
        return Some(true);
    }
    let program = text("TERM_PROGRAM").unwrap_or_default();
    let term = text("TERM").unwrap_or_default();
    let known = [
        "iTerm.app", "WezTerm", "WarpTerminal", "ghostty", "contour", "vscode", "alacritty", "mintty", "rio", "Tabby",
    ]
    .contains(&program.as_str())
        || term.contains("kitty")
        || text("KITTY_WINDOW_ID").is_some()
        || term == "xterm-ghostty"
        || term.starts_with("foot")
        || term.contains("alacritty")
        || text("ZED_TERM").is_some()
        || text("WT_SESSION").is_some()
        || text("VTE_VERSION").and_then(|value| js_parse_int(&value)).is_some_and(|version| version >= 6800);
    Some(known)
}

pub(crate) fn js_number(text: &str) -> f64 {
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if text.is_empty() {
        return 0.0;
    }
    let lower = text.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0.0, |total, c| total * radix as f64 + c.to_digit(radix).unwrap_or(0) as f64);
        }
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    if unsigned == "Infinity" {
        return if text.starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    let decimal = !unsigned.is_empty()
        && unsigned.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
        && unsigned.starts_with(|c: char| c.is_ascii_digit() || c == '.');
    if !decimal {
        return f64::NAN;
    }
    text.parse().unwrap_or(f64::NAN)
}

fn js_parse_int(text: &str) -> Option<i64> {
    let text = text.trim_start();
    let (negative, rest) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let value: i64 = digits.parse().ok()?;
    Some(if negative { -value } else { value })
}

#[cfg(unix)]
pub(crate) fn repair_foreground_input() {
    // SAFETY: these queries take only a descriptor or no arguments.
    if unsafe { libc::tcgetpgrp(0) == libc::getpgrp() } {
        repair_input_mode(0);
    }
}

#[cfg(unix)]
fn repair_input_mode(fd: libc::c_int) {
    // Crossterm caches the original mode, so calling enable again is a no-op.
    // Keep that snapshot intact for detach.
    unsafe {
        let mut mode: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut mode) == 0 && mode.c_lflag & (libc::ICANON | libc::ECHO) != 0 {
            let output = mode.c_oflag;
            libc::cfmakeraw(&mut mode);
            mode.c_oflag = output;
            libc::tcsetattr(fd, libc::TCSANOW, &mode);
        }
    }
}

pub(crate) fn enable_raw_mode() -> bool {
    // SAFETY: termios is plain data; tcgetattr fills it for fd 0.
    #[cfg(unix)]
    let mut before: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: a valid pointer to a termios for the duration of the call.
    #[cfg(unix)]
    let saved = unsafe { libc::tcgetattr(0, &mut before) } == 0;
    if crossterm::terminal::enable_raw_mode().is_err() {
        return false;
    }
    // Windows: crossterm's raw mode changes only the console's input modes,
    // so output keeps its newline handling there.
    #[cfg(unix)]
    if saved {
        // SAFETY: as above; the struct is fully initialised by tcgetattr.
        let mut now: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut now) } == 0 {
            now.c_oflag = before.c_oflag | libc::ONLCR;
            // SAFETY: a valid termios for fd 0.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, &now) };
        }
    }
    true
}

struct Spawned {
    child: Option<std::process::Child>,
    log: Option<PathBuf>,
    at: Instant,
    at_ms: u64,
    exit: Option<std::process::ExitStatus>,
    stderr: Option<String>,
    sibling: bool,
}

impl Spawned {
    fn stderr(&mut self, fresh: bool) -> &str {
        if self.stderr.is_none() || fresh {
            let text = self.log.as_ref().and_then(|path| {
                use std::io::Read;
                let mut bytes = Vec::new();
                std::fs::File::open(path).ok()?.take(1 << 20).read_to_end(&mut bytes).ok()?;
                Some(String::from_utf8_lossy(&bytes).chars().take(2000).collect::<String>())
            });
            self.stderr = Some(text.unwrap_or_default());
        }
        self.stderr.as_deref().unwrap_or_default()
    }

    fn exited(&mut self) -> Option<std::process::ExitStatus> {
        if self.exit.is_none() {
            self.exit = self.child.as_mut().and_then(|child| child.try_wait().ok().flatten());
        }
        self.exit
    }

    fn gave_up(&mut self) -> bool {
        let Some(exit) = self.exited() else { return false };
        if self.sibling || self.stderr(false).trim().is_empty() {
            return false;
        }
        if !crate::bg_env::process_wrapper_record().is_empty() && exit.success() {
            return false;
        }
        if sibling_holder(self.at_ms) {
            self.sibling = true;
            return false;
        }
        true
    }

    fn failure(&mut self, budget: Duration) -> String {
        let service = service_name();
        let text = self.stderr(true).to_string();
        let mut first = None;
        if !text.is_empty() {
            crate::skills::debug_log_at("ERROR", &format!("daemon: transient spawn stderr:\n{text}"));
            first = first_stderr_line(&text);
        }
        let seconds = budget.as_secs();
        if let Some(launcher) = crate::bg_env::process_wrapper().ok().and_then(|argv| argv.into_iter().next()) {
            let detail = match &first {
                Some(line) => format!(" \u{2014} {line}"),
                None => format!(" (nothing on stderr within {seconds}s)"),
            };
            return format!("launcher `{launcher}` ran but Claude Code never started{detail}");
        }
        let exit = if self.sibling { None } else { self.exited() };
        let Some(exit) = exit else {
            return format!("{service} did not become reachable within {seconds}s");
        };
        #[cfg(unix)]
        let signal = {
            use std::os::unix::process::ExitStatusExt;
            exit.signal().map(|signal| crate::bg_host::signal_name(signal).map_or_else(|| signal.to_string(), str::to_string))
        };
        // A Windows exit status carries no signal.
        #[cfg(not(unix))]
        let signal: Option<String> = None;
        let how = match signal {
            Some(signal) => format!("signal {signal}"),
            None => format!("exit code {}", exit.code().map_or_else(|| "?".to_string(), |code| code.to_string())),
        };
        match first {
            Some(line) => format!("{service} exited before it became reachable ({how}): {line}"),
            None => {
                let waited = self.at.elapsed().min(budget).as_millis();
                let waited = (waited + 500) / 1000;
                format!("{service} exited before it became reachable ({how}, nothing on stderr) and no other {service} answered within {waited}s")
            }
        }
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        if let Some(dir) = self.log.as_ref().and_then(|log| log.parent()) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn first_stderr_line(text: &str) -> Option<String> {
    let line = text.split('\n').map(|line| {
        let line = crate::policy_helpers::strip_ansi(line.strip_suffix('\r').unwrap_or(line));
        line.split_whitespace().collect::<Vec<_>>().join(" ")
    }).find(|line| !line.is_empty())?;
    Some(if line.chars().count() > 200 {
        format!("{}\u{2026}", line.chars().take(200).collect::<String>())
    } else {
        line
    })
}

fn sibling_holder(spawned_ms: u64) -> bool {
    let path = crate::config::config_dir().join("daemon.lock");
    std::fs::read_to_string(path).ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|holder| {
            holder.get("bgDisabled") != Some(&Value::Bool(true))
                && holder.get("startedAt").and_then(Value::as_u64).is_some_and(|at| at >= spawned_ms.saturating_sub(5000))
        })
}

#[cfg(unix)]
fn spawn_log() -> Option<(PathBuf, std::fs::File)> {
    let template = crate::runtime_env::temp_dir().join("cc-daemon-XXXXXX");
    let mut bytes = template.to_string_lossy().into_owned().into_bytes();
    bytes.push(0);
    // SAFETY: a writable NUL-terminated template for the call's duration.
    if unsafe { libc::mkdtemp(bytes.as_mut_ptr().cast()) }.is_null() {
        return None;
    }
    bytes.pop();
    let dir = PathBuf::from(String::from_utf8_lossy(&bytes).into_owned());
    let path = dir.join("stderr.log");
    match std::fs::File::create(&path) {
        Ok(file) => Some((path, file)),
        Err(_) => {
            let _ = std::fs::remove_dir_all(&dir);
            None
        }
    }
}

#[cfg(windows)]
fn spawn_log() -> Option<(PathBuf, std::fs::File)> {
    let dir = crate::plugin_eval::trust::make_temp_dir(&crate::runtime_env::temp_dir(), "cc-daemon-").ok()?;
    let path = dir.join("stderr.log");
    match std::fs::File::create(&path) {
        Ok(file) => Some((path, file)),
        Err(_) => {
            let _ = std::fs::remove_dir_all(&dir);
            None
        }
    }
}

#[cfg(windows)]
fn wmi_quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|ch| ch.is_whitespace() || ch == '"') {
        return arg.to_string();
    }
    let chars: Vec<char> = arg.chars().collect();
    let mut out = String::from("\"");
    let mut index = 0;
    while index < chars.len() {
        let mut slashes = 0;
        while chars.get(index) == Some(&'\\') {
            slashes += 1;
            index += 1;
        }
        match chars.get(index) {
            None => out.push_str(&"\\".repeat(slashes * 2)),
            Some('"') => {
                out.push_str(&"\\".repeat(slashes * 2 + 1));
                out.push('"');
                index += 1;
            }
            Some(&ch) => {
                out.push_str(&"\\".repeat(slashes));
                out.push(ch);
                index += 1;
            }
        }
    }
    out.push('"');
    out
}

#[cfg(windows)]
fn wmi_script(argv: &[String]) -> Result<String, String> {
    let line = argv.iter().map(|arg| wmi_quote(arg)).collect::<Vec<_>>().join(" ");
    if line.contains(['\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}']) {
        return Err("unsupported Unicode single-quote in command line".into());
    }
    let quoted = format!("'{}'", line.replace('\'', "''"));
    Ok([
        "$ErrorActionPreference = \"Stop\"".to_string(),
        "$e = [string[]](Get-ChildItem Env: | ForEach-Object { \"$($_.Name)=$($_.Value)\" })".to_string(),
        "$s = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{ EnvironmentVariables = $e; ShowWindow = [uint16]0; CreateFlags = [uint32]8 }".to_string(),
        format!("$r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{ CommandLine = {quoted}; CurrentDirectory = $env:USERPROFILE; ProcessStartupInformation = $s }}"),
        "exit $r.ReturnValue".to_string(),
    ]
    .join("\n"))
}

#[cfg(windows)]
fn wmi_spawn(argv: &[String]) -> Result<(), String> {
    use base64::Engine;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = wmi_script(argv)?;
    let Some(powershell) = crate::platform::shell::powershell() else { return Err("no-powershell".into()) };
    let encoded: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut command = crate::runtime_env::command(powershell);
    command
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &base64::engine::general_purpose::STANDARD.encode(encoded)])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    for &name in crate::bg_env::COMMAND_MARKS {
        command.env_remove(name);
    }
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound { "enoent".to_string() } else { error.to_string() }
    })?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.code() == Some(0) => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!("Win32_Process.Create rc={}", status.code().map_or_else(|| "undefined".to_string(), |code| code.to_string())))
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                return Err("timeout".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Whether `launchctl asuser` can place a process in the user's login
/// (Aqua) session here: the reference runs `/usr/bin/true` through it first
/// and starts the service directly when that fails, is refused (a sandbox,
/// a session without a GUI) or takes 5 s (2.1.337 `Ee` at 344038898
/// [337-flow]; 2.1.346 keeps `tengu_bg_daemon_macos_aqua_wrap` at 87371867).
fn login_session_reachable(launchctl: &Path, uid: u32) -> bool {
    let Ok(mut probe) = crate::platform::command(launchctl)
        .args(["asuser", &uid.to_string(), "/usr/bin/true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match probe.try_wait() {
            Ok(Some(status)) => return status.code() == Some(0),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = probe.kill();
                let _ = probe.wait();
                return false;
            }
        }
    }
}

/// The reference wraps only a program it can run, so a missing one fails as
/// itself and the fallbacks still try theirs (2.1.337 `R`/`_dt` at 344036266).
fn service_command(program: &Path, aqua_uid: Option<u32>) -> std::process::Command {
    match aqua_uid.filter(|_| crate::updater::executable(program) && !npm_stub(program)) {
        Some(uid) => {
            let mut command = crate::platform::command("/bin/launchctl");
            command.arg("asuser").arg(uid.to_string()).arg(program);
            command
        }
        None => crate::platform::command(program),
    }
}

/// An npm package's placeholder for the native binary: small, under the
/// package's own folder (2.1.337 `f1o` and its 65,536-byte floor `Tnr`).
fn npm_stub(program: &Path) -> bool {
    program.to_string_lossy().replace('\\', "/").contains("/node_modules/@anthropic-ai/")
        && std::fs::metadata(program).is_ok_and(|meta| meta.len() < 65_536)
}

fn start_service() -> Result<Spawned, String> {
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;
    let refused = |reason: String| format!("spawn {}: {reason}", service_name());
    crate::bg_env::process_wrapper().map_err(refused)?;
    if !crate::bg_env::launcher_runnable() {
        return Err(refused(crate::bg_env::launcher_gone()));
    }
    let exe = std::env::current_exe().map_err(|error| refused(error.to_string()))?;
    let argv = crate::bg_env::launch_command(&exe);
    let at_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |at| at.as_millis() as u64);
    #[cfg(windows)]
    {
        let mut wmi = vec![exe.display().to_string()];
        wmi.extend(["daemon", "run", "--origin", "transient", "--spawned-by"].map(str::to_string));
        wmi.push(crate::daemon_cli::spawned_by().to_string());
        match wmi_spawn(&wmi) {
            Ok(()) => return Ok(Spawned { child: None, log: None, at: Instant::now(), at_ms, exit: None, stderr: None, sibling: false }),
            Err(reason) => crate::skills::debug_log_at(
                "WARN",
                &format!("daemon: WMI spawn failed ({reason}); falling back to direct spawn \u{2014} daemon will not survive SSH/terminal close"),
            ),
        }
    }
    let (log, stderr) = match spawn_log() {
        Some((path, file)) => (Some(path), Some(file)),
        None => (None, None),
    };
    let aqua_uid = if cfg!(target_os = "macos") {
        crate::platform::getuid().filter(|uid| login_session_reachable(Path::new("/bin/launchctl"), *uid))
    } else {
        None
    };
    let spawn = |program: &Path, args: &[String]| -> std::io::Result<std::process::Child> {
        let mut command = service_command(program, aqua_uid);
        command
            .args(args)
            .args(["daemon", "run", "--origin", "transient", "--spawned-by"])
            .arg(crate::daemon_cli::spawned_by().to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(stderr.as_ref().and_then(|file| file.try_clone().ok()).map_or_else(std::process::Stdio::null, std::process::Stdio::from));
        // The service is shared by every session, never part of the command
        // (say a Bash tool call running `claude --bg`) that happened to start it.
        for &name in crate::bg_env::COMMAND_MARKS {
            command.env_remove(name);
        }
        // SAFETY: setsid is async-signal-safe and touches no shared state.
        #[cfg(unix)]
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        // libuv's `detached: true`: no console, a process group of its own.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};
            command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        command.spawn()
    };
    let mut spawned = spawn(Path::new(&argv[0]), &argv[1..]);
    if argv.len() == 1 {
        if let Err(error) = &spawned {
            if matches!(crate::platform::errno(&error), Some(libc::ENOENT) | Some(libc::EACCES)) {
                let mut tried = vec![exe.clone()];
                for (fallback, settle) in spawn_fallbacks(&exe) {
                    if tried.contains(&fallback) {
                        continue;
                    }
                    tried.push(fallback.clone());
                    let attempt = spawn(&fallback, &[]);
                    let done = match &attempt {
                        Ok(_) => true,
                        Err(error) => match settle {
                            Settle::OnSuccess => false,
                            Settle::UnlessMissing => crate::platform::errno(&error) != Some(libc::ENOENT),
                            Settle::Always => true,
                        },
                    };
                    if done {
                        spawned = attempt;
                        break;
                    }
                }
            }
        }
    }
    match spawned {
        Ok(child) => Ok(Spawned { child: Some(child), log, at: Instant::now(), at_ms, exit: None, stderr: None, sibling: false }),
        Err(error) => {
            if let Some(dir) = log.as_ref().and_then(|log| log.parent()) {
                let _ = std::fs::remove_dir_all(dir);
            }
            Err(refused(error.to_string()))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Settle {
    OnSuccess,
    UnlessMissing,
    Always,
}

fn spawn_fallbacks(exe: &Path) -> Vec<(PathBuf, Settle)> {
    let mut fallbacks = Vec::new();
    if let Some(link) = homebrew_link(exe) {
        fallbacks.push((link, Settle::OnSuccess));
    }
    if let Some(home) = crate::platform::home_dir() {
        fallbacks.push((home.join(".local").join("bin").join(crate::updater::LAUNCHER), Settle::UnlessMissing));
    }
    let versions = crate::runtime_env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| crate::platform::home_dir().map(|home| home.join(".local").join("share")))
        .map(|data| data.join("claude").join("versions"));
    if let Some(newest) = versions.and_then(|dir| newest_installed(&dir)) {
        fallbacks.push((newest, Settle::Always));
    }
    fallbacks
}

fn newest_installed(dir: &Path) -> Option<PathBuf> {
    static PARTIAL: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\.tmp\.\d+\.\d+(\.\d+)?$").expect("valid regex"));
    let mut versions: Vec<(crate::updater::Version, String)> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !PARTIAL.is_match(name))
        .filter_map(|name| crate::updater::Version::parse(&name).map(|version| (version, name)))
        .collect();
    versions.sort_by(|(a, _), (b, _)| b.order(a));
    versions
        .into_iter()
        .map(|(_, name)| dir.join(name))
        .find(|path| std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0))
}

fn homebrew_link(target: &Path) -> Option<PathBuf> {
    static CASK: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^(.+)/Caskroom/[^/]+/[^/]+/claude$").expect("valid regex"));
    let text = target.to_str()?;
    let prefix = CASK.captures(text)?.get(1)?.as_str().to_string();
    let upgrading = target.parent().is_some_and(|dir| Path::new(&format!("{}.upgrading", dir.display())).exists());
    let link = || {
        let link = Path::new(&prefix).join("bin").join("claude");
        let resolved = crate::platform::canonicalize(&link).ok()?;
        (resolved != target && resolved.starts_with(Path::new(&prefix).join("Caskroom"))).then_some(link)
    };
    let started = Instant::now();
    loop {
        let found = link().filter(|link| !upgrading || crate::updater::executable(link));
        if found.is_some() || !upgrading || started.elapsed() >= Duration::from_secs(10) {
            return found;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn launcher_refusal(daemon_wrapped: bool) -> Option<String> {
    if daemon_wrapped {
        return None;
    }
    if let Err(error) = crate::bg_env::process_wrapper() {
        return Some(error);
    }
    (!crate::bg_env::process_wrapper_record().is_empty() && !crate::bg_env::launcher_runnable())
        .then(crate::bg_env::launcher_gone)
}

pub fn ensure_up(spawn_intent: bool) -> Result<(), String> {
    ensure_up_mode(spawn_intent, false)
}

pub fn ensure_up_quiet(spawn_intent: bool) -> Result<(), String> {
    ensure_up_mode(spawn_intent, true)
}

fn retire_stale_service() {
    let path = crate::config::config_dir().join("daemon.lock");
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let Ok(holder) = serde_json::from_str::<Value>(&text) else { return };
    if holder.get("origin").and_then(Value::as_str) != Some("transient") {
        return;
    }
    let Some(started_at) = holder.get("startedAt").and_then(Value::as_u64) else { return };
    let Ok(exe) = std::env::current_exe() else { return };
    let ours = holder.get("launchTarget").and_then(Value::as_str)
        .is_some_and(|target| crate::platform::canonicalize(&exe).map(|exe| exe == std::path::Path::new(target)).unwrap_or(false));
    if !ours {
        return;
    }
    let Ok(modified) = exe.metadata().and_then(|meta| meta.modified()) else { return };
    let Ok(age) = modified.duration_since(std::time::UNIX_EPOCH) else { return };
    // A second of slack: the file is written before the daemon starts.
    if age.as_millis() as u64 <= started_at.saturating_add(1000) {
        return;
    }
    let pid = holder.get("pid").and_then(Value::as_u64).unwrap_or_default();
    crate::skills::debug_log_line(&format!(
        "bg: {} pid {} runs an older build of this binary; retired the stale {} so new sessions use the current binary",
        service_name(), pid, service_name()
    ));
    let reply = request(&json!({"proto": PROTO, "op": "yield"}));
    let yielded = reply.get("ok") == Some(&Value::Bool(true))
        && reply.get("yielding") == Some(&Value::Bool(true));
    let mut deadline = Instant::now() + Duration::from_secs(5);
    while yielded && holders_lock(&path, pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if holders_lock(&path, pid) && matches_daemon_start(&holder, pid) {
        let Ok(pid) = i32::try_from(pid) else { return };
        let _ = crate::platform::kill(pid, crate::platform::SIGTERM);
        deadline = Instant::now() + Duration::from_secs(3);
        while holders_lock(&path, u64::try_from(pid).unwrap_or_default()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if holders_lock(&path, pid as u64) && matches_daemon_start(&holder, pid as u64) {
            let _ = crate::platform::kill(pid, crate::platform::SIGKILL);
            let deadline = Instant::now() + Duration::from_secs(2);
            while holders_lock(&path, u64::try_from(pid).unwrap_or_default()) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn matches_daemon_start(holder: &Value, pid: u64) -> bool {
    let Some(start) = holder.get(crate::bg_service::LOCK_START_KEY).and_then(Value::as_str) else { return false };
    pid > 1 && pid <= i32::MAX as u64 && crate::platform::process_start(pid as u32).as_deref() == Some(start)
}

fn holders_lock(path: &std::path::Path, pid: u64) -> bool {
    std::fs::read_to_string(path).ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|holder| holder.get("pid").and_then(Value::as_u64) == Some(pid))
}

pub(crate) struct StoodDown {
    pub(crate) via_service: bool,
}

pub(crate) fn ensure_up_or_stand_down(spawn_intent: bool, quiet: bool) -> Result<Result<(), String>, StoodDown> {
    ensure_up_inner(spawn_intent, quiet, true)
}

fn ensure_up_mode(spawn_intent: bool, quiet: bool) -> Result<(), String> {
    ensure_up_inner(spawn_intent, quiet, false).unwrap_or_else(|_| Err("this process is exiting".into()))
}

fn ensure_up_inner(spawn_intent: bool, quiet: bool, stands_down: bool) -> Result<Result<(), String>, StoodDown> {
    retire_stale_service();
    let refuse = |reason: String| Ok(if spawn_intent { Err(reason) } else { Ok(()) });
    const ANSWERED: Duration = Duration::from_secs(30);
    const UNANSWERED: Duration = Duration::from_secs(10);
    const REACHABLE: Duration = Duration::from_secs(45);
    let mut started = Instant::now();
    let mut spawned_at: Option<Instant> = None;
    let mut answered = false;
    let mut spawn: Option<Spawned> = None;
    loop {
        let budget = if spawned_at.filter(|at| started.duration_since(*at) >= Duration::from_secs(30)).is_some() {
            REACHABLE
        } else if spawn.is_some() || answered {
            ANSWERED
        } else {
            UNANSWERED
        };
        if started.elapsed() >= budget || spawn.as_mut().is_some_and(Spawned::gave_up) {
            return Ok(Err(match spawn.as_mut() {
                Some(spawn) => spawn.failure(budget),
                None => format!("{} did not become reachable within {}s", service_name(), budget.as_secs()),
            }));
        }
        let reply = request(&json!({"proto": PROTO, "op": "nudge"}));
        let ok = reply.get("ok") == Some(&Value::Bool(true));
        if ok && reply.get("op").and_then(Value::as_str) == Some("nudge") {
            answered = true;
            if !truthy(reply.get("restarting")) {
                let daemon_wrapped = reply.get("processWrapper").and_then(Value::as_str).is_some_and(|record| !record.is_empty());
                return launcher_refusal(daemon_wrapped).map_or(Ok(Ok(())), refuse);
            }
        } else if !ok && reply.get("code").and_then(Value::as_str) == Some("ETIMEOUT") {
            answered = true;
        } else if !ok && reply.get("code").and_then(Value::as_str) == Some("ENOCONN") {
            if spawn.is_none() {
                if stands_down && exiting() {
                    crate::skills::debug_log_line("daemon: not started, because this process is exiting");
                    return Err(StoodDown { via_service: false });
                }
                if !quiet {
                    eprintln!("Starting {}\u{2026}", service_name());
                }
                spawn = match start_service() {
                    Ok(spawned) => Some(spawned),
                    Err(reason) => return Ok(Err(reason)),
                };
                spawned_at = Some(Instant::now());
                started = Instant::now();
            }
        } else {
            return launcher_refusal(false).map_or(Ok(Ok(())), refuse);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn session_absent(short: &str) -> bool {
    let reply = request(&json!({"proto": PROTO, "op": "has", "short": short}));
    reply.get("ok") == Some(&Value::Bool(true))
        && reply.get("op").and_then(Value::as_str) == Some("has")
        && reply.get("present") == Some(&Value::Bool(false))
}

pub fn session_alive(short: &str) -> bool {
    let reply = request(&json!({"proto": PROTO, "op": "has", "short": short}));
    reply.get("ok") == Some(&Value::Bool(true)) && reply.get("alive") == Some(&Value::Bool(true))
}

pub fn dispatch(dispatch: Value) -> Value {
    let mut message = Map::new();
    message.insert("proto".into(), json!(PROTO));
    message.insert("op".into(), json!("dispatch"));
    message.insert("d".into(), dispatch);
    message.insert("timeoutMs".into(), json!(5000));
    if let Some(key) = control_key() {
        message.insert("auth".into(), json!(key));
    }
    request(&Value::Object(message))
}

pub(crate) struct Lease {
    released: Arc<AtomicBool>,
    stream: Arc<std::sync::Mutex<Option<UnixStream>>>,
}

pub(crate) fn lease(label: &'static str) -> Lease {
    lease_over(label, connect)
}

fn lease_over(label: &'static str, connect: impl Fn() -> Result<UnixStream, String> + Send + 'static) -> Lease {
    let released = Arc::new(AtomicBool::new(false));
    let slot: Arc<std::sync::Mutex<Option<UnixStream>>> = Arc::new(std::sync::Mutex::new(None));
    let cwd = std::env::current_dir().map(|dir| dir.display().to_string()).unwrap_or_default();
    let line = format!("{}\n", json!({"proto": PROTO, "op": "lease", "client": {"label": label, "cwd": cwd, "pid": std::process::id()}}));
    let (held, current) = (released.clone(), slot.clone());
    std::thread::spawn(move || {
        while !held.load(Ordering::SeqCst) {
            if let Ok(mut stream) = connect() {
                if let Ok(mut slot) = current.lock() {
                    *slot = stream.try_clone().ok();
                }
                // Released while connecting: the slot is not seen again.
                if held.load(Ordering::SeqCst) {
                    break;
                }
                if stream.write_all(line.as_bytes()).is_ok() {
                    let mut buffer = [0u8; 256];
                    while matches!(stream.read(&mut buffer), Ok(read) if read > 0) {}
                }
                if let Ok(mut slot) = current.lock() {
                    *slot = None;
                }
            }
            if held.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    Lease { released, stream: slot }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.released.store(true, Ordering::SeqCst);
        if let Some(stream) = self.stream.lock().ok().and_then(|mut slot| slot.take()) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

pub(crate) const SESSIONS_STOP_NOTICE: &str = "Background sessions still running will stop in about a minute. Run 'claude agents' to keep them.";

static EXITING: AtomicBool = AtomicBool::new(false);
static EXIT_HOLDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static EXIT_NOTICE: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);

pub(crate) fn exiting() -> bool {
    EXITING.load(Ordering::SeqCst)
}

pub(crate) fn commit_exit() {
    EXITING.store(true, Ordering::SeqCst);
}

pub(crate) fn take_exit_notice() -> Option<&'static str> {
    EXIT_NOTICE.lock().ok().and_then(|mut notice| notice.take())
}

pub(crate) fn hold_at_exit(site: &str, stood_down: Option<StoodDown>) -> ! {
    EXIT_HOLDS.fetch_add(1, Ordering::SeqCst);
    let ping = stood_down.is_none()
        .then(|| request_with_timeout(&json!({"proto": PROTO, "op": "ping"}), Duration::from_millis(300)));
    crate::skills::debug_log_line(&format!("[bg-attach] held: this process is exiting ({site})"));
    if let Some(notice) = exit_notice(ping.as_ref(), stood_down.as_ref(), std::io::stdout().is_terminal()) {
        if VIEW_ALT_SCREEN.load(Ordering::Acquire) {
            if let Ok(mut held) = EXIT_NOTICE.lock() {
                *held = Some(notice);
            }
        } else {
            write_out(format!("{notice}\n").as_bytes());
        }
    }
    EXIT_HOLDS.fetch_sub(1, Ordering::SeqCst);
    loop {
        std::thread::park();
    }
}

fn exit_notice(ping: Option<&Value>, stood_down: Option<&StoodDown>, tty: bool) -> Option<&'static str> {
    let (up, restarted) = match stood_down {
        Some(StoodDown { via_service }) => (false, *via_service && !cfg!(target_os = "macos")),
        None => (ping.is_some_and(|ping| truthy(ping.get("ok")) || ping.get("code").and_then(Value::as_str) == Some("ETIMEOUT")), false),
    };
    (!up && !restarted && !cfg!(windows) && tty).then_some(SESSIONS_STOP_NOTICE)
}

#[cfg(unix)]
static EXIT_SIGNAL_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn on_exit_signal(signal: libc::c_int) {
    let fd = EXIT_SIGNAL_PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = signal as u8;
        // SAFETY: write(2) is async-signal-safe; the byte outlives the call.
        unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
    }
}

pub(crate) fn exit_on_signals() {
    #[cfg(unix)]
    {
        static INSTALLED: std::sync::Once = std::sync::Once::new();
        INSTALLED.call_once(|| {
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: `fds` holds the two descriptors pipe(2) fills in.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return;
            }
            EXIT_SIGNAL_PIPE.store(fds[1], Ordering::Relaxed);
            for signal in [libc::SIGHUP, libc::SIGTERM] {
                // SAFETY: the handler only calls the async-signal-safe write(2).
                unsafe { libc::signal(signal, on_exit_signal as *const () as libc::sighandler_t) };
            }
            let read_fd = fds[0];
            std::thread::spawn(move || {
                let mut byte = 0u8;
                // SAFETY: one byte into a live buffer from the pipe this owns.
                while unsafe { libc::read(read_fd, (&mut byte as *mut u8).cast(), 1) } < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {}
                let code = if i32::from(byte) == libc::SIGHUP { 129 } else { 143 };
                commit_exit();
                let deadline = Instant::now() + Duration::from_secs(1);
                while EXIT_HOLDS.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                give_back_terminal();
                if let Some(notice) = take_exit_notice() {
                    write_out(format!("{notice}\n").as_bytes());
                }
                std::process::exit(code);
            });
        });
    }
}

#[cfg(unix)]
fn give_back_terminal() {
    if std::io::stdout().is_terminal() {
        write_out(b"\x1b[?2026l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?2004l\x1b[?7h\x1b[0m\x1b[?25h\x1b7\x1b[r\x1b8\x1b[<u\x1b[?1049l");
        if !prints_unknown_sequences() {
            write_out(b"\x1b[>4m");
        }
    }
    let _ = crossterm::terminal::disable_raw_mode();
}

pub(crate) enum KillMode<'a> {
    Stop,
    GuardedEvict { identity: &'a Value, version: &'a Value },
}

fn guarded_evict_capable(reply: &Value) -> bool {
    reply.get("ok") == Some(&Value::Bool(true))
        && reply.get("op").and_then(Value::as_str) == Some("nudge")
        && reply.get("guardedEvict").and_then(Value::as_u64) == Some(1)
}

pub(crate) fn kill(short: &str, mode: KillMode<'_>) -> Value {
    let key = control_key();
    kill_with(short, mode, key.as_deref(), request_with_timeout)
}

fn kill_with(short: &str, mode: KillMode<'_>, key: Option<&str>, mut send: impl FnMut(&Value, Duration) -> Value) -> Value {
    let mut message = Map::new();
    message.insert("proto".into(), json!(PROTO));
    match mode {
        KillMode::Stop => { message.insert("op".into(), json!("kill")); }
        KillMode::GuardedEvict { identity, version } => {
            let capability = send(&json!({"proto": PROTO, "op": "nudge"}), Duration::from_secs(5));
            if !guarded_evict_capable(&capability) {
                let error = if capability.get("ok") == Some(&Value::Bool(true)) {
                    "background service does not support guarded eviction".to_string()
                } else {
                    format!("couldn't establish guarded eviction capability: {}",
                        capability.get("error").and_then(Value::as_str).unwrap_or("no reply"))
                };
                return json!({"ok": false, "code": "ECAPABILITY", "error": error});
            }
            message.insert("op".into(), json!("guarded-evict-v1"));
            message.insert("evict".into(), json!(true));
            message.insert("identity".into(), identity.clone());
            message.insert("version".into(), version.clone());
        }
    }
    message.insert("short".into(), json!(short));
    if let Some(key) = key {
        message.insert("auth".into(), json!(key));
    }
    let timeout = if message.get("op").and_then(Value::as_str) == Some("guarded-evict-v1") {
        Duration::from_secs(20)
    } else { Duration::from_secs(5) };
    send(&Value::Object(message), timeout)
}

fn reply(short: &str, text: &str, next_turn: bool) -> Value {
    let mut message = Map::new();
    message.insert("proto".into(), json!(PROTO));
    message.insert("op".into(), json!("reply"));
    message.insert("short".into(), json!(short));
    message.insert("text".into(), json!(text));
    if let Some(key) = control_key() {
        message.insert("auth".into(), json!(key));
    }
    if next_turn {
        message.insert("nextTurn".into(), json!(true));
    }
    request(&Value::Object(message))
}

pub fn reply_with_ensure(short: &str, text: &str, next_turn: bool) -> Value {
    let connected = std::cell::Cell::new(false);
    let send = || {
        if next_turn {
            let ping = request(&json!({"proto": PROTO, "op": "ping"}));
            if !truthy(ping.get("ok")) {
                return ping;
            }
            if ping.get("op").and_then(Value::as_str) != Some("ping") || ping.get("version").and_then(Value::as_str) != Some(crate::VERSION) {
                return json!({"ok": false, "error": "its background service runs a different Claude Code version", "code": "ESKEW"});
            }
        }
        let response = reply(short, text, next_turn);
        if !truthy(response.get("ok")) && response.get("connected") == Some(&Value::Bool(true)) {
            connected.set(true);
        }
        response
    };
    let settle_starting = |mut response: Value| -> Value {
        let mut cap = 10u32;
        let mut tries = 0u32;
        while !truthy(response.get("ok")) {
            let code = response.get("code").and_then(Value::as_str).unwrap_or_default();
            if !matches!(code, "ESTARTING" | "ENOREPLY" | "ERESPAWNING") || tries >= cap {
                break;
            }
            if code == "ERESPAWNING" {
                cap = 60;
            }
            tries += 1;
            std::thread::sleep(Duration::from_millis(200));
            response = send();
        }
        response
    };
    let mut response = settle_starting(send());
    if response.get("code").and_then(Value::as_str) == Some("EAUTH") {
        response = settle_starting(send());
    }
    if !truthy(response.get("ok"))
        && matches!(response.get("code").and_then(Value::as_str), Some("ENOCONN") | Some("ETIMEOUT"))
        && !(next_turn && connected.get())
    {
        let _ = ensure_up_quiet(false);
        response = settle_starting(send());
    }
    if connected.get() {
        if let Value::Object(map) = &mut response {
            map.insert("connected".into(), json!(true));
        }
    }
    response
}

pub fn shutdown(reap_workers: bool) -> Value {
    let mut message = Map::new();
    message.insert("proto".into(), json!(PROTO));
    message.insert("op".into(), json!("shutdown"));
    message.insert("reapWorkers".into(), json!(reap_workers));
    if let Some(key) = control_key() {
        message.insert("auth".into(), json!(key));
    }
    request(&Value::Object(message))
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn daemon_retirement_refuses_missing_or_reused_process_identity() {
        let pid = u64::from(std::process::id());
        let mut lock = serde_json::json!({"pid": pid});
        assert!(!super::matches_daemon_start(&lock, pid));
        lock[crate::bg_service::LOCK_START_KEY] = serde_json::json!("another process");
        assert!(!super::matches_daemon_start(&lock, pid));
        lock[crate::bg_service::LOCK_START_KEY] = serde_json::json!(crate::platform::process_start(std::process::id()).unwrap());
        assert!(super::matches_daemon_start(&lock, pid));
    }

    use super::*;

    fn temp_root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dc-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("ns")).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn transient_service_enters_the_login_domain_without_shell_parsing() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_root();
        let program = root.join("Claude Code");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let wrapped = service_command(&program, Some(501));
        assert_eq!(wrapped.get_program(), "/bin/launchctl");
        assert_eq!(wrapped.get_args().collect::<Vec<_>>(), ["asuser".as_ref(), "501".as_ref(), program.as_os_str()]);
        assert_eq!(service_command(&program, None).get_program(), program.as_os_str());
        // A program that cannot run is started as itself, so it fails as itself.
        let missing = root.join("missing");
        assert_eq!(service_command(&missing, Some(501)).get_program(), missing.as_os_str());
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn the_login_session_wrap_is_used_only_when_its_probe_succeeds() {
        // A sandbox that refuses `launchctl` leaves the service to start directly.
        assert!(login_session_reachable(Path::new("/usr/bin/true"), 501));
        assert!(!login_session_reachable(Path::new("/usr/bin/false"), 501));
        assert!(!login_session_reachable(Path::new("/nonexistent/launchctl"), 501));
    }

    #[cfg(unix)]
    #[test]
    fn attach_recovers_canonical_input_without_waiting_for_enter() {
        use std::os::fd::FromRawFd;
        unsafe {
            let (mut master, mut slave) = (-1, -1);
            assert_eq!(libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()), 0);
            let _master = std::fs::File::from_raw_fd(master);
            let _slave = std::fs::File::from_raw_fd(slave);
            let mut mode: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave, &mut mode), 0);
            mode.c_lflag |= libc::ICANON | libc::ECHO;
            assert_eq!(libc::tcsetattr(slave, libc::TCSANOW, &mode), 0);
            repair_input_mode(slave);
            assert_eq!(libc::tcgetattr(slave, &mut mode), 0);
            assert_eq!(mode.c_lflag & (libc::ICANON | libc::ECHO), 0);
            assert_eq!(mode.c_cc[libc::VMIN], 1);
        }
    }

    #[test]
    fn an_in_place_attach_clears_only_before_the_first_drawn_frame() {
        let mut session = Session::new("abc", "id".into(), 80, 24, false);
        session.in_alt = true;
        session.acknowledge(&json!({"ok": true, "op": "attach"}), false);
        assert!(session.clear_first);
        session.render(b"\x1b_cc-d-mark\x1b\\");
        assert!(session.clear_first, "the service's own APC strings draw nothing");
        session.render(b"hello");
        assert!(!session.clear_first);
        let mut plain = Session::new("abc", "id".into(), 80, 24, false);
        plain.acknowledge(&json!({"ok": true, "op": "attach"}), false);
        assert!(!plain.clear_first);
    }
    #[test]
    fn guarded_eviction_requires_explicit_versioned_capability() {
        assert!(guarded_evict_capable(&json!({"ok": true, "op": "nudge", "guardedEvict": 1})));
        for reply in [
            json!({"ok": true, "op": "nudge"}),
            json!({"ok": true, "op": "nudge", "guardedEvict": 2}),
            json!({"ok": false, "op": "nudge", "guardedEvict": 1}),
            json!({"ok": true, "op": "ping", "guardedEvict": 1}),
        ] {
            assert!(!guarded_evict_capable(&reply));
        }
    }

    #[test]
    fn eviction_capability_controls_destructive_request() {
        let identity = json!({"inode": 1});
        let version = json!({"stamp": [1, 2]});
        let mut sent = Vec::new();
        let reply = kill_with("12345678", KillMode::GuardedEvict { identity: &identity, version: &version }, Some("key"),
            |message, _| { sent.push(message.clone()); json!({"ok": true, "op": "nudge"}) });
        assert_eq!(reply["code"], "ECAPABILITY");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["op"], "nudge");
        sent.clear();
        let reply = kill_with("12345678", KillMode::GuardedEvict { identity: &identity, version: &version }, Some("key"),
            |message, _| {
                sent.push(message.clone());
                if message["op"] == "nudge" { json!({"ok": true, "op": "nudge", "guardedEvict": 1}) }
                else { json!({"ok": false, "code": "EFIXTURE", "error": "refused"}) }
            });
        assert_eq!(reply["code"], "EFIXTURE");
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1]["op"], "guarded-evict-v1");
        assert_eq!(sent[1]["auth"], "key");
        assert_eq!(sent[1]["evict"], true);
        assert_eq!(sent[1]["identity"], identity);
        assert_eq!(sent[1]["version"], version);
        sent.clear();
        kill_with("12345678", KillMode::Stop, Some("key"), |message, _| {
            sent.push(message.clone());
            json!({"ok": true, "op": "kill"})
        });
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["op"], "kill");
        assert!(sent[0].get("evict").is_none());
    }

    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn socket_dirs_must_be_private_and_owned() {
        let uid = unsafe { libc::getuid() };
        let root = temp_root();
        let socket = root.join("ns").join("control.sock");
        chmod(&root, 0o700);
        chmod(&root.join("ns"), 0o700);
        assert!(check_socket_dirs(&socket, uid).is_ok());
        assert!(check_socket_dirs(&socket, uid + 1).unwrap_err().contains("owned by uid"));
        chmod(&root.join("ns"), 0o755);
        assert!(check_socket_dirs(&socket, uid).is_ok());
        chmod(&root.join("ns"), 0o775);
        assert!(check_socket_dirs(&socket, uid).unwrap_err().contains("group or other writable"));
        assert!(check_socket_dirs(&root.join("missing").join("control.sock"), uid).is_ok());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn symlinked_socket_dir_is_refused() {
        let uid = unsafe { libc::getuid() };
        let root = temp_root();
        chmod(&root, 0o700);
        chmod(&root.join("ns"), 0o700);
        crate::platform::symlink(root.join("ns"), root.join("link")).unwrap();
        let error = check_socket_dirs(&root.join("link").join("control.sock"), uid).unwrap_err();
        assert!(error.contains("not a directory"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn connect_trusted_accepts_own_listener() {
        let uid = unsafe { libc::getuid() };
        let root = temp_root();
        chmod(&root, 0o700);
        chmod(&root.join("ns"), 0o700);
        let socket = root.join("ns").join("c.sock");
        let Ok(_listener) = crate::platform::UnixListener::bind(&socket) else {
            std::fs::remove_dir_all(&root).unwrap();
            return;
        };
        if let Err(error) = UnixStream::connect(&socket) {
            assert!(matches!(crate::platform::errno(&error), Some(libc::EPERM | libc::EACCES)), "{error}");
            std::fs::remove_dir_all(&root).unwrap();
            return;
        }
        assert!(connect_trusted(&socket, uid).is_ok());
        assert!(connect_trusted(&socket, uid + 1).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_lease_is_held_open_until_it_is_dropped() {
        let (client, mut stream) = UnixStream::pair().unwrap();
        let client = std::sync::Mutex::new(Some(client));
        let lease = lease_over("claude agents", move || {
            Ok(client.lock().unwrap().take().expect("the lease connects once"))
        });
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while stream.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
            line.push(byte[0]);
        }
        let request: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(request["op"], "lease");
        assert_eq!(request["proto"], json!(PROTO));
        assert_eq!(request["client"]["label"], "claude agents");
        assert_eq!(request["client"]["pid"], json!(std::process::id()));
        stream.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        assert!(matches!(stream.read(&mut byte).unwrap_err().kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut));
        // Darwin rejects SO_RCVTIMEO once the peer has shut down.
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        drop(lease);
        assert_eq!(stream.read(&mut byte).unwrap(), 0);
    }

    #[test]
    fn js_number_follows_javascript() {
        assert_eq!(js_number(" 7 "), 7.0);
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number("0x1f"), 31.0);
        assert_eq!(js_number("0b101"), 5.0);
        assert_eq!(js_number("0o17"), 15.0);
        assert_eq!(js_number("+3"), 3.0);
        assert_eq!(js_number(".5"), 0.5);
        assert_eq!(js_number("-Infinity"), f64::NEG_INFINITY);
        for nan in ["0x", "+0x1", "inf", "nan", "1_0", "1e", ".", "7a"] {
            assert!(js_number(nan).is_nan(), "{nan}");
        }
        assert_eq!(js_parse_int(" 6800abc"), Some(6800));
        assert_eq!(js_parse_int("x"), None);
    }

    #[test]
    fn sync_output_without_asking() {
        let reading = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            sync_output(&move |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
        };
        assert_eq!(reading(&[("TERM", "xterm-256color")]), Some(false));
        assert_eq!(reading(&[("TERM_PROGRAM", "iTerm.app")]), Some(true));
        assert_eq!(reading(&[("TERM", "xterm-ghostty")]), Some(true));
        assert_eq!(reading(&[("TERM", "xterm-256color"), ("TERM_PROGRAM", "Apple_Terminal")]), Some(false));
        assert_eq!(reading(&[("TERM_PROGRAM", "ghostty")]), Some(true));
        assert_eq!(reading(&[("TMUX", "/tmp/tmux-1/default,1,0"), ("TERM_PROGRAM", "iTerm.app")]), None);
        assert_eq!(reading(&[("CLAUDE_CODE_FORCE_SYNC_OUTPUT", "0")]), Some(false));
        assert_eq!(reading(&[("CLAUDE_CODE_FORCE_SYNC_OUTPUT", " True ")]), Some(true));
        assert_eq!(reading(&[("TERMINAL_EMULATOR", "JetBrains-JediTerm")]), Some(true));
        assert_eq!(reading(&[("VTE_VERSION", "6800")]), Some(true));
        assert_eq!(reading(&[("VTE_VERSION", "6799")]), Some(false));
        assert_eq!(reading(&[("TERM", "foot-extra")]), Some(true));
        assert_eq!(reading(&[("CLAUDE_BG_BACKEND", "daemon")]), Some(true));
    }

    #[test]
    fn kitty_keyboard_gates() {
        assert!(extended_keys(Some("iTerm.app")) || bg_worker());
        assert!(!extended_keys(Some("xterm-256color")));
        assert!(!extended_keys(None));
    }

    #[test]
    fn replay_keeps_motion_and_drops_modes() {
        let tail = "^[[I\x1b7\x1b[r\x1b8\x1b[?25h\x1b[?2004h\x1b]0;T\x07\x1b[?1049h\x1b[2J\x1b[H hello \x1b[3;5H\x1b[31mred\x1b[0m\x1b[K\x1b[?25l\x1b[2J\x1b[3J\x1b[1;2;3J\x1b[5T\x1b[2;3T\x1b[>0q\x1b[c\x1b(B\x1b=\x1b7\x1b8\x1bM\x1bD\x1bE\x01\x7f\u{9b}\x1b_apc\x1b\\tail\x1b[";
        let (out, addressed) = replay(tail);
        assert_eq!(
            out,
            "^[[I\x1b7\x1b8\x1b[2J\x1b[H hello \x1b[3;5H\x1b[31mred\x1b[0m\x1b[K\x1b[2J\x1b[5T\x1b7\x1b8\x1bM\x1bD\x1bEtail"
        );
        assert!(addressed);
    }

    #[test]
    fn modes_follow_insertion_order() {
        let mut modes = Modes::default();
        modes.feed("\x1b[?2004h\x1b[?1004h");
        modes.feed("x\x1b[?10");
        modes.feed("00h\x1b[?2004l\x1b[?9999h");
        assert_eq!(modes.on, vec![1004, 1000]);
    }

    #[test]
    fn ctrl_letter_csi_u_forms() {
        assert_eq!(ctrl_csi_u(b"\x1b[122;5u", 0, 122), 8);
        assert_eq!(ctrl_csi_u(b"\x1b[1103:1103:122;5u", 0, 122), 18);
        assert_eq!(ctrl_csi_u(b"\x1b[98;5u", 0, 122), 0);
    }

    fn spawned(script: &str) -> Spawned {
        let (log, file) = spawn_log().expect("cc-daemon- folder");
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .stderr(std::process::Stdio::from(file))
            .spawn()
            .expect("sh");
        let mut spawn = Spawned { child: Some(child), log: Some(log), at: Instant::now(), at_ms: 0, exit: None, stderr: None, sibling: false };
        while spawn.exited().is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        spawn
    }

    #[test]
    fn a_missing_binary_falls_back_to_the_newest_whole_install_and_the_cask_link() {
        let root = crate::platform::canonicalize(std::env::temp_dir()).unwrap().join(format!("spawn-fallback-{}", uuid::Uuid::new_v4()));
        let versions = root.join("versions");
        std::fs::create_dir_all(&versions).unwrap();
        for (name, body) in [("2.1.300", "x"), ("2.1.337", ""), ("2.1.310", "x"), ("2.1.400.tmp.12.34", "x"), ("notes", "x")] {
            std::fs::write(versions.join(name), body).unwrap();
        }
        assert_eq!(newest_installed(&versions), Some(versions.join("2.1.310")));
        let cask = root.join("Caskroom").join("claude-code").join("2.1.337");
        std::fs::create_dir_all(&cask).unwrap();
        std::fs::write(cask.join("claude"), "x").unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        crate::platform::symlink(cask.join("claude"), root.join("bin").join("claude")).unwrap();
        let gone = root.join("Caskroom").join("claude-code").join("2.1.300").join("claude");
        assert_eq!(homebrew_link(&gone), Some(root.join("bin").join("claude")));
        assert_eq!(homebrew_link(&cask.join("claude")), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn transient_exit_reports_first_stderr_line() {
        let mut spawn = spawned("printf '\\n  \\033[31mboom:\\033[0m   bad   thing\\nsecond\\n' >&2; exit 3");
        let dir = spawn.log.as_ref().and_then(|log| log.parent()).map(Path::to_path_buf).unwrap();
        assert!(dir.file_name().unwrap().to_string_lossy().starts_with("cc-daemon-"));
        assert_eq!(
            spawn.failure(Duration::from_secs(45)),
            format!("{} exited before it became reachable (exit code 3): boom: bad thing", service_name())
        );
        drop(spawn);
        assert!(!dir.exists());

        let mut silent = spawned("kill -9 $$");
        assert_eq!(
            silent.failure(Duration::from_secs(45)),
            format!(
                "{0} exited before it became reachable (signal SIGKILL, nothing on stderr) and no other {0} answered within 0s",
                service_name()
            )
        );
        let long = "x".repeat(250);
        assert_eq!(first_stderr_line(&long).unwrap(), format!("{}\u{2026}", "x".repeat(200)));
    }

    #[test]
    fn the_exit_says_sessions_will_stop_only_when_the_service_is_gone() {
        let gone = json!({"ok": false, "code": "ENOCONN", "error": "connect ENOENT"});
        assert_eq!(exit_notice(Some(&gone), None, true), Some(SESSIONS_STOP_NOTICE));
        assert_eq!(exit_notice(Some(&gone), None, false), None, "not to a pipe");
        assert_eq!(exit_notice(Some(&json!({"ok": true, "op": "ping"})), None, true), None);
        assert_eq!(exit_notice(Some(&json!({"ok": false, "code": "ETIMEOUT"})), None, true), None, "a slow service is up");
        assert_eq!(exit_notice(None, Some(&StoodDown { via_service: false }), true), Some(SESSIONS_STOP_NOTICE));
        assert_eq!(SESSIONS_STOP_NOTICE, "Background sessions still running will stop in about a minute. Run 'claude agents' to keep them.");
    }
}
