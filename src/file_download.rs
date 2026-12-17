//! Session-scoped Files API downloads for `--file`.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::{stream, StreamExt};
use crate::config::{self, VERSION};
use crate::skills::{debug_log_at, debug_log_line};

pub(super) fn session_token() -> Option<String> {
    crate::runtime_env::var("CLAUDE_CODE_SESSION_ACCESS_TOKEN").ok().filter(|v| !v.is_empty())
        .or_else(crate::mcp::policy::session_ingress_token)
}

fn specs(args: &[String]) -> Vec<(String, String)> {
    args.iter().flat_map(|s| s.split(' ')).filter_map(|word| {
        let (id, path) = word.split_once(':')?;
        if id.is_empty() || path.is_empty() {
            debug_log_at("ERROR", &format!("[files-api] Invalid file spec: {word}. Both file_id and path are required"));
            return None;
        }
        Some((id.to_owned(), path.to_owned()))
    }).collect()
}

fn destination(cwd: &Path, session: &str, raw: &str) -> Option<PathBuf> {
    if Path::new(session).file_name()? != session {
        return None;
    }
    let mut normalized = PathBuf::new();
    for part in Path::new(raw).components() {
        match part {
            Component::ParentDir if !normalized.pop() && !normalized.has_root() => return None,
            Component::ParentDir | Component::CurDir => {}
            Component::Prefix(_) => return None,
            Component::RootDir | Component::Normal(_) => normalized.push(part),
        }
    }
    if normalized.to_string_lossy().starts_with("..") {
        return None;
    }
    let root = Path::new(session).join("uploads");
    let trailing = raw.ends_with(std::path::is_separator);
    let stripped = normalized.strip_prefix(cwd.join(&root))
        .or_else(|_| normalized.strip_prefix("/uploads"))
        .ok()
        .filter(|rest| trailing || !rest.as_os_str().is_empty());
    let suffix = stripped.unwrap_or_else(|| normalized.strip_prefix("/").unwrap_or(&normalized));
    if suffix.components().any(|part| !matches!(part, Component::Normal(_))) {
        return None;
    }
    if suffix.as_os_str().is_empty() {
        return Some(root);
    }
    let mut path = root.join(suffix);
    if trailing {
        path.push("");
    }
    Some(path)
}

fn endpoint() -> Result<String, String> {
    if crate::tips::provider() != "firstParty" {
        return Err("Files API is unavailable on third-party providers (data-residency)".into());
    }
    if let Some(reason) = crate::api::allowed_providers::route_refusal() {
        return Err(reason);
    }
    if crate::api::allowed_providers::gateway_required() {
        return Err("Files API is unavailable at your organization's gateway, which doesn't accept your own Anthropic sign-in".into());
    }
    if crate::policy_limits::tainted("hipaa") {
        return Err("File upload is disabled by your organization's policy.".into());
    }
    let socket = config::launch_env_os("CLAUDE_CODE_RUNNER_MODEL_SOCKET");
    let base = if socket.is_some() && socket == config::launch_env_os("ANTHROPIC_UNIX_SOCKET") {
        config::launch_env("SESSION_INGRESS_URL")
    } else {
        config::launch_env("ANTHROPIC_BASE_URL")
    };
    match base.filter(|v| !v.is_empty()) {
        Some(url) => Ok(url),
        None => crate::oauth::endpoints().map(|e| e.base_api_url).map_err(|e| e.to_string()),
    }
}

struct Batch {
    cwd: PathBuf,
    session: String,
    base: Result<String, String>,
    token: String,
    print: bool,
}

pub(super) fn start(args: &[String], token: String, cwd: &Path, fresh_id: &str, print: bool) -> Option<tokio::task::JoinHandle<Option<String>>> {
    let files = specs(args);
    let total = files.len();
    if total == 0 {
        return None;
    }
    let session = crate::runtime_env::var("CLAUDE_CODE_REMOTE_SESSION_ID").ok().filter(|id| !id.is_empty()).unwrap_or_else(|| fresh_id.to_owned());
    debug_log_line(&format!("[files-api] Downloading {total} file(s) for session {session}"));
    let batch = Batch { cwd: cwd.to_owned(), session, token, print, base: endpoint() };
    Some(tokio::spawn(async move {
        let start = Instant::now();
        let saved = stream::iter(files).map(|(id, path)| batch.download(id, path))
            .buffer_unordered(5).filter(|ok| std::future::ready(*ok)).count().await;
        debug_log_line(&format!("[files-api] Downloaded {saved}/{total} file(s) in {}ms", start.elapsed().as_millis()));
        (saved < total).then(|| format!("{} of {total} {} didn't download.", total - saved, if total == 1 { "file" } else { "files" }))
    }))
}

impl Batch {
    async fn download(&self, id: String, path: String) -> bool {
        let Some(relative) = destination(&self.cwd, &self.session, &path) else {
            debug_log_at("ERROR", &format!("[files-api] Invalid file path: {path}. Path must not traverse above workspace"));
            return false;
        };
        match self.fetch(&id, &relative).await {
            Ok(size) => {
                debug_log_line(&format!("[files-api] Saved file {id} to {} ({size} bytes)", self.cwd.join(relative).display()));
                true
            }
            Err(error) => {
                debug_log_at("ERROR", &format!("[files-api] Failed to download file {id}: {error}"));
                false
            }
        }
    }

    fn request(&self, id: &str) -> Result<reqwest::RequestBuilder, String> {
        let base = self.base.as_ref().map_err(Clone::clone)?;
        if matches!(id, "" | "." | "..") {
            return Err("Invalid file ID".into());
        }
        let url = format!("{base}/v1/files/{}/content", crate::claudeai_plugins::uri_component(id));
        debug_log_line(&format!("[files-api] Downloading file {id} from {url}"));
        Ok(crate::cloud::http_client().get(url)
            .header("accept", "application/json, text/plain, */*")
            .header("user-agent", format!("claude-code/{VERSION}"))
            .bearer_auth(&self.token)
            .header("anthropic-client-os", crate::account_commands::client_os())
            .header("anthropic-client-platform", if self.print { "claude_code_sdk" } else { "claude_code_cli" })
            .header("anthropic-client-version", VERSION)
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("accept-encoding", "gzip, compress, deflate, br")
            .header("connection", "keep-alive")
            .timeout(Duration::from_secs(60)))
    }

    async fn fetch(&self, id: &str, relative: &Path) -> Result<usize, String> {
        let request = self.request(id)?;
        for attempt in 1..=3 {
            let error = match request.try_clone().expect("bodyless GET").send().await {
                Err(e) => e.without_url().to_string(),
                Ok(response) => match response.status().as_u16() {
                    200 => {
                        if relative.as_os_str().as_encoded_bytes().ends_with(std::path::MAIN_SEPARATOR_STR.as_bytes()) {
                            return Err(format!("ENOENT: no such file or directory, open '{}'", self.cwd.join(relative).display()));
                        }
                        let limit = crate::mcp::file_uploads::task_files::MAX_SAVED as usize;
                        match save(&self.cwd, relative, response, limit).await {
                            Ok(size) => {
                                debug_log_line(&format!("[files-api] Downloaded file {id} ({size} bytes)"));
                                return Ok(size);
                            }
                            Err(error) if error.is::<reqwest::Error>() => error.to_string(),
                            Err(error) => return Err(error.to_string()),
                        }
                    }
                    401 => return Err("Authentication failed: invalid or missing API key".into()),
                    403 => return Err(format!("Access denied to file: {id}")),
                    404 => return Err(format!("File not found: {id}")),
                    status if status >= 500 => format!("Request failed with status code {status}"),
                    status => format!("status {status}"),
                },
            };
            debug_log_line(&format!("[files-api] Download file {id} attempt {attempt}/3 failed: {error}"));
            if attempt == 3 {
                return Err(format!("{error} after 3 attempts"));
            }
            let delay = 500 * attempt;
            debug_log_line(&format!("[files-api] Retrying Download file {id} in {delay}ms..."));
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        unreachable!()
    }
}

// A download can also be cancelled while awaiting another chunk.
struct RemovePartial<F: Fn()>(Option<F>);

impl<F: Fn()> Drop for RemovePartial<F> {
    fn drop(&mut self) {
        if let Some(remove) = self.0.take() {
            remove();
        }
    }
}

// The workspace may already contain links. Walk only real directories and
// replace the leaf atomically rather than truncating a link's target.
#[cfg(unix)]
async fn save(cwd: &Path, relative: &Path, response: reqwest::Response, limit: usize) -> anyhow::Result<usize> {
    use std::ffi::CString;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let mut dir = File::open(cwd)?;
    for part in relative.parent().unwrap() {
        let name = CString::new(part.as_bytes())?;
        if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
        }
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        dir = unsafe { File::from_raw_fd(fd) };
    }
    let parent = dir.as_raw_fd();
    let leaf = CString::new(relative.file_name().unwrap().as_bytes())?;
    let tmp = CString::new(format!(".download-{}", uuid::Uuid::new_v4()))?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(parent, tmp.as_ptr(), flags, 0o600) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut cleanup = RemovePartial(Some(|| {
        unsafe { libc::unlinkat(parent, tmp.as_ptr(), 0) };
    }));
    let mut file = unsafe { File::from_raw_fd(fd) };
    let size = crate::util::copy_bounded_body(response, limit, &mut file).await?;
    if unsafe { libc::renameat(parent, tmp.as_ptr(), parent, leaf.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    cleanup.0 = None;
    Ok(size)
}

#[cfg(windows)]
async fn save(cwd: &Path, relative: &Path, response: reqwest::Response, limit: usize) -> anyhow::Result<usize> {
    use std::os::windows::fs::MetadataExt;
    let mut dir = cwd.to_owned();
    for part in relative.parent().unwrap() {
        dir.push(part);
        if let Err(error) = std::fs::create_dir(&dir) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
        }
        let metadata = dir.symlink_metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
        }
    }
    let temp = dir.join(format!(".download-{}", uuid::Uuid::new_v4()));
    let file = std::fs::File::create_new(&temp)?;
    let mut cleanup = RemovePartial(Some(|| {
        let _ = std::fs::remove_file(&temp);
    }));
    let mut file = file;
    let size = crate::util::copy_bounded_body(response, limit, &mut file).await?;
    drop(file);
    std::fs::rename(&temp, cwd.join(relative))?;
    cleanup.0 = None;
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_separated_specs_split_only_at_the_first_colon() {
        assert_eq!(specs(&["bare  ~/id:x:y :a b:".into(), "c:a\tb".into()]),
            [("~/id".into(), "x:y".into()), ("c".into(), "a\tb".into())]);
    }

    #[test]
    fn paths_stay_below_the_session_uploads_directory() {
        let cwd = Path::new("/repo");
        for input in ["a/../b", "/uploads/b", "/repo/session/uploads/b", "/b"] {
            assert_eq!(destination(cwd, "session", input).unwrap(), Path::new("session/uploads/b"));
        }
        for input in ["../b", "a/../../b", "..bad"] {
            assert!(destination(cwd, "session", input).is_none());
        }
        assert!(destination(cwd, "../other", "b").is_none());
        assert_eq!(destination(cwd, "session", "/uploads").unwrap(), Path::new("session/uploads/uploads"));
        assert_eq!(destination(cwd, "session", "/uploads/").unwrap(), Path::new("session/uploads"));
        assert_eq!(destination(cwd, "session", "~/b").unwrap(), Path::new("session/uploads/~/b"));
    }

    #[test]
    fn session_auth_and_literal_file_id_are_independent_of_model_auth() {
        let batch = Batch {
            cwd: PathBuf::new(), session: "session".into(), base: Ok("https://example.invalid".into()), token: "dummy".into(), print: true,
        };
        let req = batch.request("~/a?#").unwrap().build().unwrap();
        assert_eq!(req.method(), "GET");
        assert_eq!(req.url().path(), "/v1/files/~%2Fa%3F%23/content");
        assert_eq!(req.headers()["authorization"], "Bearer dummy");
        assert_eq!(req.headers()["anthropic-beta"], "oauth-2025-04-20");
        assert_eq!(req.headers()["anthropic-client-platform"], "claude_code_sdk");
        assert!(!req.headers().contains_key("x-api-key"));
        assert!(batch.request("..").is_err());
    }

    #[tokio::test]
    async fn authentication_and_missing_files_stop_immediately_but_throttling_and_server_errors_retry() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let batch = Batch {
            cwd: PathBuf::new(), session: "session".into(), base: Ok(format!("http://{}", listener.local_addr().unwrap())),
            token: "dummy".into(), print: true,
        };
        let server = tokio::spawn(async move {
            for status in [401, 403, 404, 429, 500, 503] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0; 2048];
                let mut n = 0;
                while !buf[..n].ends_with(b"\r\n\r\n") {
                    let count = socket.read(&mut buf[n..]).await.unwrap();
                    assert_ne!(count, 0);
                    n += count;
                }
                let response = format!("HTTP/1.1 {status} Error\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        for message in [
            "Authentication failed: invalid or missing API key",
            "Access denied to file: abc",
            "File not found: abc",
            "Request failed with status code 503 after 3 attempts",
        ] {
            assert_eq!(batch.fetch("abc", Path::new("unused")).await.unwrap_err(), message);
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_or_oversized_downloads_never_publish_partial_files() {
        let cwd = crate::util::test_kit::scratch("partial-download");
        let file = Path::new("session/uploads/item");
        let first = reqwest::Response::from(http::Response::new("old"));
        assert_eq!(save(&cwd, file, first, 3).await.unwrap(), 3);
        let dir = cwd.join(file.parent().unwrap());
        let check = || {
            assert_eq!(std::fs::read(cwd.join(file)).unwrap(), b"old");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        };
        let chunks = stream::iter([Ok::<_, io::Error>("new"), Ok("!")]);
        let body = reqwest::Response::from(http::Response::new(reqwest::Body::wrap_stream(chunks)));
        assert!(save(&cwd, file, body, 3).await.unwrap_err().is::<crate::util::BodyTooLarge>());
        check();
        {
            let pending = stream::iter([Ok::<_, io::Error>("new")]).chain(stream::pending());
            let body = reqwest::Response::from(http::Response::new(reqwest::Body::wrap_stream(pending)));
            let mut download = std::pin::pin!(save(&cwd, file, body, 3));
            assert!(futures_util::poll!(&mut download).is_pending());
        }
        check();
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[tokio::test]
    async fn nested_downloads_replace_bytes_without_following_links() {
        let response = |bytes: &'static [u8]| reqwest::Response::from(http::Response::new(bytes));
        let cwd = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&cwd).unwrap();
        let file = Path::new("session/uploads/sub/file");
        save(&cwd, file, response(b"first"), 5).await.unwrap();
        std::fs::hard_link(cwd.join(file), cwd.join("original")).unwrap();
        save(&cwd, file, response(b"\0\xff"), 5).await.unwrap();
        assert_eq!(std::fs::read(cwd.join(file)).unwrap(), b"\0\xff");
        assert_eq!(std::fs::read(cwd.join("original")).unwrap(), b"first");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&cwd, cwd.join("session/uploads/link")).unwrap();
            assert!(save(&cwd, Path::new("session/uploads/link/other"), response(b"bad"), 5).await.is_err());
            assert!(!cwd.join("other").exists());
        }
        std::fs::remove_dir_all(cwd).unwrap();
    }
}
