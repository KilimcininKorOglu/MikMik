use super::address;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

fn default_socket_dir(dir: &str, owner_uids: &[u32]) -> bool {
    static PATTERNS: LazyLock<[regex::Regex; 4]> = LazyLock::new(|| {
        [
            regex::Regex::new(r"^/tmp/cc-socks(?:-(0|[1-9]\d*))?$").expect("tmp pattern"),
            regex::Regex::new(r"^/private/tmp/cc-socks(?:-(0|[1-9]\d*))?$").expect("private pattern"),
            regex::Regex::new(r"^/run/user/(0|[1-9]\d*)/cc-socks$").expect("run pattern"),
            regex::Regex::new(r"^/data/data/com\.termux/files/usr/tmp/cc-socks(?:-(0|[1-9]\d*))?$").expect("termux pattern"),
        ]
    });
    PATTERNS.iter().any(|pattern| match pattern.captures(dir) {
        Some(captures) => captures.get(1).is_none_or(|uid| owner_uids.iter().any(|owner| owner.to_string() == uid.as_str())),
        None => false,
    })
}

fn default_socket(path: &Path, owner_uids: &[u32]) -> bool {
    static NAME: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^(\d+(-[0-9a-f]{8})?|[0-9a-f]{1,16})\.sock$").expect("socket name pattern"));
    let named = path.file_name().and_then(|name| name.to_str()).is_some_and(|name| NAME.is_match(name));
    named && path.parent().and_then(Path::to_str).is_some_and(|dir| default_socket_dir(dir, owner_uids))
}

pub(super) fn in_default_dir(socket: &str) -> bool {
    default_socket(Path::new(socket), &[own_uid()])
}

fn own_uid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::getuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

pub fn reply_target(from: &str, verified_pid: Option<u32>) -> Option<String> {
    reply_target_beside(from, verified_pid, &super::active_socket_path()?)
}

pub(super) fn reply_target_beside(from: &str, verified_pid: Option<u32>, own: &str) -> Option<String> {
    if !from.starts_with("uds:") || !address::qualified(from) {
        return None;
    }
    let target = address::uds_target(from)?;
    if target.is_empty() {
        return None;
    }
    let own = own.to_string();
    #[cfg(windows)]
    if crate::platform::local_socket::pipe_name(&own).is_some() {
        static PIPE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^(?:LOCAL\\)?cc-msg-[0-9a-f]{32}$").expect("session pipe pattern"));
        return crate::platform::local_socket::pipe_name(&target).filter(|name| PIPE.is_match(name)).map(|_| target);
    }
    let target_path = PathBuf::from(&target);
    let same_dir = target_path.parent().is_some_and(|dir| Some(dir) == Path::new(&own).parent());
    let vetted = if same_dir { target.ends_with(".sock") } else { verified_pid.is_some() && default_socket(&target_path, &[own_uid()]) };
    vetted.then_some(target)
}

fn token_for(socket: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    let suffix = format!(".{}.key", address::hex(&Sha256::digest(super::key_socket(socket).as_bytes())));
    let dir = crate::config::config_dir().join("sessions");
    let entry = std::fs::read_dir(dir).ok()?.flatten().find(|entry| entry.file_name().to_string_lossy().ends_with(&suffix))?;
    let text = std::fs::read_to_string(entry.path()).ok()?;
    serde_json::from_str::<Value>(&text).ok()?.get("peerToken")?.as_str().map(str::to_string)
}

#[cfg(target_os = "macos")]
pub(crate) fn peer_pid(fd: std::os::fd::RawFd) -> Option<u32> {
    let mut pid: libc::pid_t = 0;
    let mut length = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let status = unsafe {
        libc::getsockopt(fd, libc::SOL_LOCAL, libc::LOCAL_PEERPID, (&mut pid as *mut libc::pid_t).cast(), &mut length)
    };
    (status == 0 && pid > 0).then_some(pid as u32)
}

#[cfg(target_os = "linux")]
pub(crate) fn peer_pid(fd: std::os::fd::RawFd) -> Option<u32> {
    let mut credentials = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let status = unsafe {
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut credentials as *mut libc::ucred).cast(), &mut length)
    };
    (status == 0 && credentials.pid > 0).then_some(credentials.pid as u32)
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
pub(crate) fn peer_pid(_fd: std::os::fd::RawFd) -> Option<u32> {
    None
}

pub(crate) fn write_frame(target: &str, line: &str, expect_pid: Option<u32>) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        match std::fs::symlink_metadata(target) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err("UdsSendRefusedError: Refusing to send: reply target is a symlink".to_string());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("Error: ENOENT: no such file or directory, lstat '{target}'"));
            }
            Err(error) => {
                crate::skills::debug_log_line(&format!("[uds-client] reply target unvettable: {}", error.kind()));
                return Err("UdsSendRefusedError: Refusing to send: cannot vet reply target".to_string());
            }
        }
        let stream = crate::platform::UnixStream::connect(target).map_err(|error| match error.kind() {
            std::io::ErrorKind::ConnectionRefused => format!("Error: connect ECONNREFUSED {target}"),
            std::io::ErrorKind::NotFound => format!("Error: connect ENOENT {target}"),
            std::io::ErrorKind::PermissionDenied => format!("Error: connect EACCES {target}"),
            std::io::ErrorKind::WouldBlock => format!("Error: connect EAGAIN {target}"),
            _ if crate::platform::errno(&error) == Some(libc::EBUSY) => format!("Error: connect EBUSY {target}"),
            _ => format!("Error: {error}"),
        })?;
        if let Some(expected) = expect_pid {
            match peer_pid(stream.as_raw_fd()) {
                None => return Err("UdsSendRefusedError: Refusing to send: connected endpoint identity could not be read".to_string()),
                Some(pid) if pid != expected => {
                    crate::skills::debug_log_line(&format!("[uds-client] connected endpoint is pid {pid}, expected {expected} \u{2014} refusing to write"));
                    return Err("UdsSendRefusedError: Refusing to send: connected endpoint is not the expected process".to_string());
                }
                Some(_) => {}
            }
        }
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let auth = token_for(target).map(|token| format!("{}\n", json!({"type": "auth", "token": token}))).unwrap_or_default();
        let mut writer = &stream;
        writer
            .write_all(format!("{auth}{line}\n").as_bytes())
            .and_then(|()| writer.flush())
            .map_err(|error| format!("Error: {error}"))?;
        if cfg!(target_os = "macos") {
            std::thread::sleep(Duration::from_millis(150));
        }
        let _ = stream.shutdown(std::net::Shutdown::Both);
        crate::skills::debug_log_line(&format!("[uds-client] Sent to {}", address::loggable_short(target)));
        Ok(())
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        let _ = expect_pid;
        if crate::platform::local_socket::pipe_name(target).is_none() {
            return Err(format!("UdsSendRefusedError: Refusing to connect: not a usable local IPC path (remote/UNC host, or a pipe name with extra segments or a trailing dot/space): {target}"));
        }
        let Some(token) = token_for(target) else {
            return Err(format!("NoLiveInboxError: No running session has registered an inbox at {target} (ENOINBOX: no-key) \u{2014} refusing to send to an unvouched pipe"));
        };
        let stream = crate::platform::UnixStream::connect(target).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => format!("Error: connect ENOENT {target}"),
            _ => format!("Error: {error}"),
        })?;
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let auth = json!({"type": "auth", "token": token});
        let mut writer = &stream;
        writer.write_all(format!("{auth}\n{line}\n").as_bytes()).and_then(|()| writer.flush()).map_err(|error| format!("Error: {error}"))?;
        let _ = stream.shutdown(std::net::Shutdown::Both);
        crate::skills::debug_log_line(&format!("[uds-client] Sent to {}", address::loggable_short(target)));
        Ok(())
    }
}

pub fn well_formed_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|parsed| parsed.hyphenated().to_string() == id.to_ascii_lowercase())
}

struct Sent {
    id: String,
    target: String,
    pid: u32,
    conversation: String,
}

static SENT: std::sync::Mutex<std::collections::VecDeque<Sent>> = std::sync::Mutex::new(std::collections::VecDeque::new());

pub(super) fn sent(id: &str, session: &super::PeerSession, conversation: String) {
    let mut sent = SENT.lock().unwrap_or_else(|error| error.into_inner());
    if sent.len() == 512 { sent.pop_front(); }
    sent.push_back(Sent { id: id.to_owned(), target: super::key_socket(&session.socket), pid: session.pid, conversation });
}

fn take_drop(sent: &mut std::collections::VecDeque<Sent>, frame: &Value, pid: Option<u32>, conversation: &str) -> bool {
    if frame.get("status").and_then(Value::as_str) != Some("dropped") { return false; }
    let Some(id) = frame.get("orig_msg_id").and_then(Value::as_str) else { return false };
    let Some(target) = frame.get("from").and_then(Value::as_str).and_then(address::uds_target) else { return false };
    let target = super::key_socket(&target);
    let Some(index) = sent.iter().position(|item| item.id == id && item.target == target
        && pid.is_none_or(|pid| item.pid == pid) && item.conversation == conversation) else { return false };
    sent.remove(index);
    true
}

pub(super) fn dropped(frame: &Value, pid: Option<u32>, conversation: &str) -> bool {
    take_drop(&mut SENT.lock().unwrap_or_else(|error| error.into_inner()), frame, pid, conversation)
}

#[derive(Clone)]
pub(super) struct Route {
    from: String,
    msg_id: Option<String>,
    verified_pid: Option<u32>,
}

impl Route {
    pub(super) fn of(message: &super::PeerMessage) -> Option<Self> {
        Some(Self { from: message.from.clone()?, msg_id: message.msg_id.clone(), verified_pid: message.verified_pid })
    }
}

pub fn status(message: &super::PeerMessage, status: &str) -> Option<std::thread::JoinHandle<()>> {
    send_status(&Route::of(message)?, status, &super::active_socket_path()?)
}

pub(super) fn send_status(message: &Route, status: &str, own: &str) -> Option<std::thread::JoinHandle<()>> {
    let from = message.from.as_str();
    let Some(target) = reply_target_beside(from, message.verified_pid, own) else {
        crate::skills::debug_log_line(&format!(
            "[uds-messaging] hold-receipt skipped: reply address unshaped or outside our socket namespace ({})",
            address::loggable_short(from)
        ));
        return None;
    };
    let mut frame = json!({"type": "control", "action": "peer_message_status"});
    let fields = frame.as_object_mut().expect("frame object");
    if status == "refused" {
        fields.insert("status".into(), json!("expired"));
        fields.insert("status_detail".into(), json!("refused"));
    } else {
        fields.insert("status".into(), json!(status));
    }
    fields.insert("reason".into(), json!(super::inbound::receipt_reason(status)));
    fields.insert("from".into(), json!(address::uds(&own)));
    if let Some(id) = message.msg_id.as_deref().filter(|id| well_formed_id(id)) {
        fields.insert("orig_msg_id".into(), json!(id));
    }
    fields.insert("msgV".into(), json!(1));
    fields.insert("msg_id".into(), json!(uuid::Uuid::new_v4().to_string()));
    let expect = message.verified_pid;
    let from = from.to_string();
    crate::skills::debug_log_line(&format!(
        "[uds-client] Sending control:peer_message_status to {}",
        address::loggable_short(&target)
    ));
    let line = frame.to_string();
    Some(std::thread::spawn(move || {
        if let Err(error) = write_frame(&target, &line, expect) {
            crate::skills::debug_log_line(&format!(
                "[uds-messaging] hold-receipt send failed to {}: {}",
                address::loggable_short(&from),
                address::loggable_error(&error)
            ));
        }
    }))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unread_drop_reaches_only_its_sender_once() {
        let mut sent = std::collections::VecDeque::from([Sent { id: "m".into(), target: "/tmp/cc-socks/42.sock".into(), pid: 42, conversation: "c".into() }]);
        let frame = json!({"status":"dropped","from":"uds:/tmp/cc-socks/42.sock","orig_msg_id":"m"});
        assert!(!take_drop(&mut sent, &frame, Some(43), "c"));
        assert!(!take_drop(&mut sent, &frame, Some(42), "other"));
        assert!(take_drop(&mut sent, &frame, Some(42), "c"));
        assert!(!take_drop(&mut sent, &frame, Some(42), "c"));
    }

    #[test]
    fn default_socket_directories_take_owned_uids() {
        assert!(default_socket(Path::new("/tmp/cc-socks/123.sock"), &[501]));
        assert!(default_socket(Path::new("/tmp/cc-socks-501/123.sock"), &[501]));
        assert!(!default_socket(Path::new("/tmp/cc-socks-502/123.sock"), &[501]));
        assert!(!default_socket(Path::new("/tmp/other/123.sock"), &[501]));
        assert!(!default_socket(Path::new("/tmp/cc-socks/peer.sock"), &[501]));
    }
}
