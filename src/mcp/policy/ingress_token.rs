use std::io::Read;
use crate::platform::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::skills::{debug_log_at, debug_log_line};

const VAR: &str = "CLAUDE_CODE_WEBSOCKET_AUTH_FILE_DESCRIPTOR";
const REMOTE_DIR: &str = "/home/claude/.claude/remote";
const WELL_KNOWN: &str = "/home/claude/.claude/remote/.session_ingress_token";
const MAX_BYTES: usize = 65536;

static TOKEN: LazyLock<Option<String>> = LazyLock::new(read);

pub(super) fn present() -> bool {
    TOKEN.is_some()
}

pub(super) fn token() -> Option<String> {
    TOKEN.clone()
}

fn truthy(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn reads_directly() -> bool {
    !truthy("CLAUDE_CODE_REMOTE") || super::expand::self_hosted_review()
}

fn read() -> Option<String> {
    let read_path = crate::runtime_env::var_os("CLAUDE_SESSION_INGRESS_TOKEN_FILE").map_or_else(|| PathBuf::from(WELL_KNOWN), PathBuf::from);
    let Some(value) = crate::runtime_env::var(VAR).ok().filter(|value| !value.is_empty()) else {
        return from_file(&read_path);
    };
    let Some(fd) = parse_int(&value) else {
        debug_log_at("ERROR", &format!("{VAR} must be a valid file descriptor number, got: {value}"));
        return None;
    };
    let direct = reads_directly();
    if is_socket(fd) {
        let token = if direct { read_inherited(fd) } else { from_file(&read_path) };
        if direct {
            crate::runtime_env::remove_var(VAR);
            if let Some(token) = &token {
                persist(token);
            }
        }
        return token;
    }
    match read_bounded(Path::new(&format!("/dev/fd/{fd}")), false) {
        Ok(text) => {
            let token = text.trim();
            if token.is_empty() {
                debug_log_at("ERROR", "File descriptor contained empty token");
                return None;
            }
            debug_log_line(&format!("Successfully read token from file descriptor {fd}"));
            persist(token);
            Some(token.to_string())
        }
        Err(error) => {
            debug_log_at("ERROR", &format!("Failed to read token from file descriptor {fd}: {error}"));
            if let Some(token) = from_file(&read_path) {
                return Some(token);
            }
            if matches!(crate::platform::errno(&error), Some(libc::EACCES | libc::EPERM)) && direct {
                let token = read_inherited(fd);
                crate::runtime_env::remove_var(VAR);
                if let Some(token) = &token {
                    persist(token);
                }
                return token;
            }
            None
        }
    }
}

fn parse_int(value: &str) -> Option<i64> {
    let text = value.trim_start();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let digits: String = digits.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    let number = digits.parse::<i64>().unwrap_or(i64::MAX);
    Some(if negative { -number } else { number })
}

#[cfg(unix)]
const SOCKET: u32 = libc::S_IFSOCK as u32;
#[cfg(unix)]
const FIFO: u32 = libc::S_IFIFO as u32;
#[cfg(not(unix))]
const SOCKET: u32 = 0o140000;

#[cfg(unix)]
fn descriptor_kind(fd: i64) -> Option<u32> {
    let fd = i32::try_from(fd).ok()?;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd, &mut stat) } == 0).then_some(u32::from(stat.st_mode & libc::S_IFMT))
}

#[cfg(not(unix))]
fn descriptor_kind(_fd: i64) -> Option<u32> {
    None
}

fn is_socket(fd: i64) -> bool {
    descriptor_kind(fd) == Some(SOCKET)
}

#[cfg(unix)]
fn read_descriptor(fd: i64) -> Result<String, String> {
    if !matches!(descriptor_kind(fd), Some(SOCKET | FIFO)) {
        return Err(format!("refusing to read fd {fd}: not a pipe or socket"));
    }
    let raw = i32::try_from(fd).map_err(|error| error.to_string())?;
    let mut out = Vec::new();
    let mut buffer = [0u8; 8192];
    let result = loop {
        let count = unsafe { libc::read(raw, buffer.as_mut_ptr().cast(), buffer.len()) };
        if count < 0 {
            break Err(std::io::Error::last_os_error().to_string());
        }
        let count = count as usize;
        if count == 0 {
            break Ok(());
        }
        if out.len() + count > MAX_BYTES {
            break Err(format!("refusing to read fd {fd}: content exceeds {MAX_BYTES} byte limit"));
        }
        match buffer[..count].iter().position(|byte| *byte == b'\n') {
            Some(newline) => {
                out.extend_from_slice(&buffer[..=newline]);
                break Ok(());
            }
            None => out.extend_from_slice(&buffer[..count]),
        }
    };
    unsafe { libc::close(raw) };
    result.map(|()| String::from_utf8_lossy(&out).into_owned())
}

#[cfg(not(unix))]
fn read_descriptor(fd: i64) -> Result<String, String> {
    Err(format!("refusing to read fd {fd}: not a pipe or socket"))
}

fn read_inherited(fd: i64) -> Option<String> {
    debug_log_line(&format!("Reading token from inherited descriptor {fd} (until newline or end-of-stream)"));
    match read_descriptor(fd) {
        Ok(text) if text.trim().is_empty() => {
            debug_log_at("ERROR", &format!("File descriptor {fd} contained empty token"));
            None
        }
        Ok(text) => {
            debug_log_line(&format!("Successfully read token directly from inherited descriptor {fd}"));
            Some(text.trim().to_string())
        }
        Err(error) => {
            debug_log_at("ERROR", &format!("Failed to read token directly from descriptor {fd}: {error}"));
            None
        }
    }
}

fn read_bounded(path: &Path, regular_only: bool) -> std::io::Result<String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    if regular_only {
        options.custom_flags(crate::platform::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if regular_only && !file.metadata()?.is_file() {
        return Err(crate::platform::errno_error(libc::EINVAL));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(std::io::Error::other(format!("refusing to read {}: content exceeds {MAX_BYTES} byte limit", path.display())));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn from_file(path: &Path) -> Option<String> {
    if super::expand::self_hosted_review() {
        return None;
    }
    let well_known = path.to_string_lossy().starts_with(&format!("{REMOTE_DIR}/"));
    if well_known && (!cfg!(target_os = "linux") || (!truthy("CLAUDE_CODE_REMOTE") && crate::sandbox::automount::is_automount_root(Path::new("/home")))) {
        return None;
    }
    match read_bounded(path, true) {
        Ok(text) => {
            let token = text.trim();
            if token.is_empty() {
                return None;
            }
            debug_log_line(&format!("Read session ingress token from well-known file {}", path.display()));
            Some(token.to_string())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            debug_log_line(&format!("Failed to read session ingress token from {}: {error}", path.display()));
            None
        }
    }
}

fn persist(token: &str) {
    if !truthy("CLAUDE_CODE_REMOTE") {
        return;
    }
    if crate::runtime_env::var("CLAUDE_CODE_REMOTE_SESSION_ORIGIN").as_deref() == Ok("review") {
        debug_log_line("Skipping session ingress token disk persistence in review-origin session");
        return;
    }
    let written = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(REMOTE_DIR)
        .and_then(|()| {
            let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(WELL_KNOWN)?;
            std::io::Write::write_all(&mut file, token.as_bytes())
        });
    match written {
        Ok(()) => debug_log_line(&format!("Persisted session ingress token to {WELL_KNOWN} for subprocess access")),
        Err(error) => debug_log_at("ERROR", &format!("Failed to persist session ingress token to disk (non-fatal): {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{is_socket, parse_int, read_inherited};

    #[test]
    fn descriptor_numbers_parse_as_parse_int() {
        assert_eq!(parse_int(" 7"), Some(7));
        assert_eq!(parse_int("007x"), Some(7));
        assert_eq!(parse_int("-3"), Some(-3));
        assert_eq!(parse_int("x7"), None);
        assert_eq!(parse_int(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn inherited_descriptors_read_to_the_first_newline() {
        let mut pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        let written = b"tok\nrest";
        assert_eq!(unsafe { libc::write(pipe[1], written.as_ptr().cast(), written.len()) }, written.len() as isize);
        unsafe { libc::close(pipe[1]) };
        assert!(!is_socket(pipe[0].into()));
        assert_eq!(read_inherited(pipe[0].into()).as_deref(), Some("tok"));

        let mut pair = [0; 2];
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, pair.as_mut_ptr()) }, 0);
        assert!(is_socket(pair[0].into()));
        let written = b"  sock-token  ";
        assert_eq!(unsafe { libc::write(pair[1], written.as_ptr().cast(), written.len()) }, written.len() as isize);
        unsafe { libc::close(pair[1]) };
        assert_eq!(read_inherited(pair[0].into()).as_deref(), Some("sock-token"));
    }
}
