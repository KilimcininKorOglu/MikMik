use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::client::{Client, RpcError, StartOptions};
use super::config::ServerConfig;
use crate::skills::{debug_log_at, debug_log_line};

const CONTENT_MODIFIED: i64 = -32801;
const RETRIES: u32 = 3;
const RETRY_BASE_MS: u64 = 500;
const REQUEST_TIMEOUT_MS: u64 = 60_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum State {
    Stopped,
    Starting,
    Running,
    Stopping,
    Error,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            State::Stopped => "stopped",
            State::Starting => "starting",
            State::Running => "running",
            State::Stopping => "stopping",
            State::Error => "error",
        }
    }
}

struct Status {
    state: State,
    last_error: Option<String>,
    crashes: u64,
    gave_up_logged: bool,
    start_failure_notice: Option<String>,
    failure_reported: bool,
    root_notice: Option<String>,
}

/// Where the session stands when a server starts: its current folder, the
/// folder it was started in, and the folders it was given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SessionFolders {
    pub cwd: PathBuf,
    pub original: PathBuf,
    pub roots: Vec<PathBuf>,
}

static FOLDERS: Mutex<Option<SessionFolders>> = parking_lot::const_mutex(None);

pub(crate) fn note_session_folders(folders: SessionFolders) {
    *FOLDERS.lock() = Some(folders);
}

/// The folder a server without a configured workspace starts in: the
/// session's current folder when it lies in a folder the session was given
/// or has a trust record, else the folder the session started in.
fn launch_root(folders: &SessionFolders, gated: bool, trusted: impl Fn(&Path) -> bool) -> PathBuf {
    if !gated {
        return folders.cwd.clone();
    }
    [&folders.cwd, &folders.original]
        .into_iter()
        .find(|candidate| crate::permissions::dir_inside_dirs(candidate, &folders.roots) || trusted(candidate))
        .map(|candidate| candidate.to_path_buf())
        .unwrap_or_else(|| folders.original.clone())
}

const NOTICE_PATH_MAX: usize = 300;

/// A path as notices show it: whitespace runs as one space, quote marks as
/// `'`, inside curly quotes, cut to fit `NOTICE_PATH_MAX` characters.
fn quoted_path(path: &str) -> String {
    static QUOTES: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"[\p{Pi}\p{Pf}"\u{2BB}\u{2BC}]"#).expect("valid quote pattern"));
    let flat = path.split_whitespace().collect::<Vec<_>>().join(" ");
    let shown = QUOTES.replace_all(&flat, "'").trim().to_string();
    let quoted = format!("\u{201c}{shown}\u{201d}");
    if quoted.chars().count() <= NOTICE_PATH_MAX {
        return quoted;
    }
    let head: String = shown.chars().take(NOTICE_PATH_MAX - 3).collect();
    format!("\u{201c}{head}\u{2026}\u{201d}")
}

const ROOT_MOVED_ADVICE: &str = "This session wasn't given the current folder, so the server may not work for files there. If you trust that folder, start Claude Code in it, or start with --add-dir and its path.";

fn root_moved_text(name: &str, root: &str, cwd: &str) -> String {
    format!(
        "Language server \"{}\" started in {}, not {}: {ROOT_MOVED_ADVICE}",
        quoted_name(name),
        quoted_path(root),
        quoted_path(cwd)
    )
}

fn root_moved_stream_text(name: &str) -> String {
    format!("Language server \"{}\" started somewhere other than the session's current folder: {ROOT_MOVED_ADVICE}", quoted_name(name))
}

fn still_starting_text(name: &str, waited_ms: u64) -> String {
    format!("LSP server '{name}' is still starting. It did not answer within {waited_ms}ms. Try again later, or run /reload-plugins.")
}

type StartResult = Option<Result<(), String>>;

#[derive(Clone)]
struct Launch {
    done: tokio::sync::watch::Receiver<StartResult>,
    began: std::time::Instant,
}

async fn launch_finished(mut done: tokio::sync::watch::Receiver<StartResult>) -> Result<(), String> {
    loop {
        if let Some(result) = done.borrow().clone() {
            return result;
        }
        if done.changed().await.is_err() {
            return done.borrow().clone().unwrap_or_else(|| Err("LSP server crashed during startup".into()));
        }
    }
}

fn quoted_name(text: &str) -> String {
    let shown: String = text
        .chars()
        .map(|c| match c {
            '`' | '\u{ff40}' | '\u{2cb}' | '\u{1fef}' | '\u{2035}' | '\'' | '\u{2bb}' | '\u{2bc}' => '\u{2019}',
            '"' => '\u{201d}',
            other => other,
        })
        .collect();
    if shown.chars().count() > 300 {
        format!("{}\u{2026}", shown.chars().take(300).collect::<String>())
    } else {
        shown
    }
}

pub(crate) fn start_failure_text(name: &str, command: &str, error: &str, timed_out_ms: Option<u64>, print: bool) -> String {
    let lead = format!("Language server \"{}\" couldn't start", quoted_name(name));
    let spaced = command.chars().any(char::is_whitespace);
    let base = std::path::Path::new(command).file_name().map(|base| base.to_string_lossy().into_owned()).unwrap_or_default();
    let program = if spaced { "its program".to_string() } else { format!("its program \"{}\"", quoted_name(&base)) };
    const DISABLE: &str = "If you don't need it, disable the plugin that provides it.";
    if let Some(ms) = timed_out_ms {
        return format!("{lead}: it timed out, with no answer within {ms}ms. If it needs longer, raise startupTimeout in the plugin's LSP config. {DISABLE}");
    }
    let code = error.strip_prefix("Command failed with ").and_then(|rest| rest.split_once(':')).map(|(code, _)| code);
    match code {
        Some("ENOENT") if spaced => format!("{lead}: {program} wasn't found. Check that it's installed at the path the plugin gives, and that any arguments are in \"args\", not in \"command\". {DISABLE}"),
        Some("ENOENT") if base == command => format!("{lead}: {program} wasn't found. Check that it's installed and on your PATH. {DISABLE}"),
        Some("ENOENT") => format!("{lead}: {program} wasn't found. Check that it's installed at the path the plugin gives. {DISABLE}"),
        Some("EACCES" | "EPERM") => format!("{lead}: {program} can't be run. Check that the file is executable and that you have permission to run it. {DISABLE}"),
        _ if print => format!("{lead}. Start claude --debug in a terminal and have Claude work on a file that server handles. The debug log may have the reason."),
        _ => format!("{lead}. The Errors tab in /plugin may have the reason."),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Heard {
    Stderr,
    Stream,
    Nowhere,
}

fn heard_by(format: Option<&str>, background: bool, unhosted: bool) -> Heard {
    match format {
        Some("text") if !background => Heard::Stderr,
        Some("stream-json") if !unhosted => Heard::Stream,
        _ => Heard::Nowhere,
    }
}

fn report_headless(key: String, text: &str, stream_text: &str) {
    if crate::transcript::interactive() {
        return;
    }
    let background = crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg");
    match heard_by(crate::skills::print_output_format(), background, crate::tools::task::unhosted_print_session()) {
        Heard::Stderr => crate::console::yellow_warning(text),
        Heard::Stream => STREAM_NOTICES.lock().push((key, stream_text.to_string())),
        Heard::Nowhere => {}
    }
}

static STREAM_NOTICES: Mutex<Vec<(String, String)>> = parking_lot::const_mutex(Vec::new());

pub(crate) fn take_stream_notices(session_id: &str) -> Vec<Value> {
    std::mem::take(&mut *STREAM_NOTICES.lock())
        .into_iter()
        .map(|(key, text)| {
            json!({
                "type": "system",
                "subtype": "notification",
                "key": key,
                "text": text,
                "priority": "high",
                "color": "warning",
                "session_id": session_id,
                "uuid": uuid::Uuid::new_v4().to_string(),
            })
        })
        .collect()
}

#[derive(Clone, Debug)]
pub(crate) struct ServerError {
    pub message: String,
}

pub(crate) struct Server {
    pub name: String,
    pub config: ServerConfig,
    client: Arc<Client>,
    status: Arc<Mutex<Status>>,
    launch: Mutex<Option<Launch>>,
}

fn section(settings: Option<&Value>, path: Option<&str>) -> Value {
    let Some(settings) = settings.filter(|value| !value.is_null()) else { return Value::Null };
    let Some(path) = path.filter(|path| !path.is_empty()) else { return settings.clone() };
    let mut current = settings;
    for step in path.split('.') {
        match current.as_object().and_then(|object| object.get(step)) {
            Some(next) => current = next,
            None => return Value::Null,
        }
    }
    current.clone()
}

fn registered_methods(registrations: Option<&Value>) -> String {
    match registrations.and_then(Value::as_array) {
        Some(items) if !items.is_empty() => items
            .iter()
            .map(|item| item.get("method").and_then(Value::as_str).unwrap_or("<malformed>"))
            .collect::<Vec<_>>()
            .join(", "),
        _ => "<none>".into(),
    }
}

impl Server {
    pub(crate) fn new(name: &str, config: ServerConfig) -> Arc<Server> {
        let status = Arc::new(Mutex::new(Status {
            state: State::Stopped,
            last_error: None,
            crashes: 0,
            gave_up_logged: false,
            start_failure_notice: None,
            failure_reported: false,
            root_notice: None,
        }));
        let crash_status = status.clone();
        let client = Client::new(name, move |error| {
            let mut status = crash_status.lock();
            status.state = State::Error;
            status.last_error = Some(error);
            status.crashes += 1;
        });
        Arc::new(Server { name: name.to_string(), config, client, status, launch: Mutex::new(None) })
    }

    pub(crate) fn state(&self) -> State {
        self.status.lock().state
    }

    pub(crate) fn start_failure_notice(&self) -> Option<String> {
        self.status.lock().start_failure_notice.clone()
    }

    pub(crate) fn is_healthy(&self) -> bool {
        self.state() == State::Running && self.client.is_initialized()
    }

    /// Starts the server, or joins a start already under way. Without a
    /// `startupTimeout`, a caller waits at most `requestTimeout` from when
    /// the start began; the start itself goes on, and a later call finds the
    /// server running.
    pub(crate) async fn start(self: &Arc<Self>) -> Result<(), String> {
        let (launch, joined) = {
            let mut slot = self.launch.lock();
            match slot.as_ref().filter(|launch| launch.done.borrow().is_none()) {
                Some(launch) => (launch.clone(), true),
                None => {
                    if self.state() == State::Running {
                        return Ok(());
                    }
                    let (done, receiver) = tokio::sync::watch::channel(None);
                    let server = self.clone();
                    tokio::spawn(async move {
                        let result = server.start_now().await;
                        let _ = done.send(Some(result));
                    });
                    let launch = Launch { done: receiver, began: std::time::Instant::now() };
                    *slot = Some(launch.clone());
                    (launch, false)
                }
            }
        };
        let limit_ms = self.config.request_timeout.unwrap_or(REQUEST_TIMEOUT_MS);
        let waited = if self.config.startup_timeout.is_some() {
            if !joined {
                return launch_finished(launch.done).await;
            }
            std::time::Duration::ZERO
        } else {
            launch.began.elapsed()
        };
        let Some(remaining) = std::time::Duration::from_millis(limit_ms).checked_sub(waited).filter(|left| !left.is_zero()) else {
            return Err(still_starting_text(&self.name, limit_ms));
        };
        tokio::time::timeout(remaining, launch_finished(launch.done))
            .await
            .unwrap_or_else(|_| Err(still_starting_text(&self.name, limit_ms)))
    }

    async fn start_now(&self) -> Result<(), String> {
        let max_restarts = self.config.max_restarts.unwrap_or(3);
        {
            let mut status = self.status.lock();
            if status.state == State::Error && status.crashes > 0 && self.config.restart_on_crash == Some(false) {
                return Err(status.last_error.clone().unwrap_or_else(|| format!("LSP server '{}' crashed (restartOnCrash is false)", self.name)));
            }
            if status.state == State::Error && status.crashes > max_restarts {
                if !status.gave_up_logged {
                    status.gave_up_logged = true;
                    let last = status.last_error.as_ref().map(|error| format!("; last crash: {error}")).unwrap_or_default();
                    status.last_error = Some(format!("LSP server '{}' exceeded max crash recovery attempts ({max_restarts}){last}", self.name));
                    debug_log_at("ERROR", status.last_error.as_deref().unwrap_or_default());
                }
                return Err(status.last_error.clone().unwrap_or_default());
            }
            status.state = State::Starting;
        }
        debug_log_line(&format!("Starting LSP server instance: {}", self.name));
        match self.handshake().await {
            Ok(moved) => {
                {
                    let mut status = self.status.lock();
                    if status.state != State::Starting {
                        drop(status);
                        return self.start_failed(None);
                    }
                    status.state = State::Running;
                    status.crashes = 0;
                    status.gave_up_logged = false;
                    status.start_failure_notice = None;
                }
                self.report_root(moved);
                if let Some(settings) = self.config.settings.clone().filter(|value| !value.is_null()) {
                    if let Err(error) = self.client.notify("workspace/didChangeConfiguration", json!({"settings": settings})).await {
                        debug_log_at("WARN", &format!("LSP: workspace/didChangeConfiguration push failed for {}: {}", self.name, error.message));
                    }
                }
                debug_log_line(&format!("LSP server instance started: {}", self.name));
                Ok(())
            }
            Err(error) => self.start_failed(Some(error)),
        }
    }

    fn start_failed(&self, error: Option<String>) -> Result<(), String> {
        let error = error.unwrap_or_else(|| {
            self.status.lock().last_error.clone().unwrap_or_else(|| "LSP server crashed during startup".into())
        });
        tokio::spawn(self.client.stop(self.config.shutdown_timeout.or(self.config.startup_timeout)));
        let timed_out = self.config.startup_timeout.filter(|ms| error == format!("LSP server '{}' timed out after {ms}ms during initialization", self.name));
        let notice = start_failure_text(&self.name, &self.config.command, &error, timed_out, !crate::transcript::interactive());
        let mut status = self.status.lock();
        status.state = State::Error;
        status.last_error = Some(error.clone());
        status.start_failure_notice = Some(notice.clone());
        let report = !std::mem::replace(&mut status.failure_reported, true);
        drop(status);
        if report {
            report_headless(format!("lsp-server-start-failed:{}", self.name), &notice, &notice);
        }
        debug_log_at("ERROR", &format!("Failed to start LSP server '{}': {error}", self.name));
        Err(error)
    }

    /// Tells a headless session once that the server started in another
    /// folder than the session's current one.
    fn report_root(&self, moved: Option<(String, String)>) {
        let Some((root, cwd)) = moved else {
            self.status.lock().root_notice = None;
            return;
        };
        let text = root_moved_text(&self.name, &root, &cwd);
        let mut status = self.status.lock();
        if status.root_notice.as_deref() == Some(text.as_str()) {
            return;
        }
        status.root_notice = Some(text.clone());
        drop(status);
        report_headless(format!("lsp-server-root-moved:{}", self.name), &text, &root_moved_stream_text(&self.name));
    }

    /// Starts the program and answers `initialize`. Returns the root and the
    /// session's folder when the server was started somewhere else.
    async fn handshake(&self) -> Result<Option<(String, String)>, String> {
        let workspace = self.config.workspace_folder.clone().filter(|folder| !folder.is_empty());
        let session = FOLDERS.lock().clone();
        let session_cwd = session
            .as_ref()
            .map(|folders| folders.cwd.to_string_lossy().into_owned())
            .unwrap_or_else(|| std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default());
        let root = match (&workspace, &session) {
            (Some(folder), _) => folder.clone(),
            (None, Some(folders)) => launch_root(
                folders,
                crate::config::growthbook_safe_gate("bot_protected_tengu_warm_heron", true),
                crate::config::persisted_project_trust,
            )
            .to_string_lossy()
            .into_owned(),
            (None, None) => session_cwd.clone(),
        };
        let moved = workspace.is_none() && root != session_cwd;
        let cwd = workspace.as_deref().or(moved.then_some(root.as_str()));
        self.client.start(&self.config.command, &self.config.args, StartOptions { env: &self.config.env, cwd }).await?;
        let name = self.name.clone();
        let settings = self.config.settings.clone();
        self.client.on_request("workspace/configuration", Arc::new(move |params: Value| {
            let items = params.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
            let sections: Vec<&str> = items.iter().map(|item| item.get("section").and_then(Value::as_str).unwrap_or("<root>")).collect();
            debug_log_line(&format!("LSP: Received workspace/configuration request from {name} for sections: {}", sections.join(", ")));
            Value::Array(items.iter().map(|item| section(settings.as_ref(), item.get("section").and_then(Value::as_str))).collect())
        }));
        for (method, field) in [("client/registerCapability", "registrations"), ("client/unregisterCapability", "unregisterations")] {
            let name = self.name.clone();
            self.client.on_request(method, Arc::new(move |params: Value| {
                debug_log_line(&format!("LSP: Ignoring {method} from {name} for: {}", registered_methods(params.get(field))));
                Value::Null
            }));
        }
        let root_uri = super::uri::path_to_file_url(&root);
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "Claude Code", "version": crate::config::VERSION},
            "initializationOptions": self.config.initialization_options.clone().unwrap_or_else(|| json!({})),
            "workspaceFolders": [{"uri": root_uri, "name": crate::node_path::basename(&root)}],
            "rootPath": root,
            "rootUri": root_uri,
            "capabilities": {
                "workspace": {
                    "configuration": self.config.settings.as_ref().is_some_and(|settings| !settings.is_null()),
                    "workspaceFolders": false,
                    "didChangeWatchedFiles": {"dynamicRegistration": false},
                },
                "textDocument": {
                    "synchronization": {"dynamicRegistration": false, "willSave": false, "willSaveWaitUntil": false, "didSave": true},
                    "publishDiagnostics": {
                        "relatedInformation": true,
                        "tagSupport": {"valueSet": [1, 2]},
                        "versionSupport": false,
                        "codeDescriptionSupport": true,
                        "dataSupport": false,
                    },
                    "hover": {"dynamicRegistration": false, "contentFormat": ["markdown", "plaintext"]},
                    "definition": {"dynamicRegistration": false, "linkSupport": true},
                    "references": {"dynamicRegistration": false},
                    "documentSymbol": {"dynamicRegistration": false, "hierarchicalDocumentSymbolSupport": true},
                    "callHierarchy": {"dynamicRegistration": false},
                },
                "general": {"positionEncodings": ["utf-16"]},
            },
        });
        let initialize = self.client.initialize(params);
        match self.config.startup_timeout {
            Some(ms) => tokio::time::timeout(std::time::Duration::from_millis(ms), initialize)
                .await
                .map_err(|_| format!("LSP server '{}' timed out after {ms}ms during initialization", self.name))??,
            None => initialize.await?,
        };
        Ok(moved.then_some((root, session_cwd)))
    }

    pub(crate) async fn stop(&self) -> Result<(), String> {
        {
            let mut status = self.status.lock();
            if matches!(status.state, State::Stopped | State::Stopping) {
                return Ok(());
            }
            status.state = State::Stopping;
        }
        match self.client.stop(self.config.shutdown_timeout).await {
            Ok(()) => {
                self.status.lock().state = State::Stopped;
                debug_log_line(&format!("LSP server instance stopped: {}", self.name));
                Ok(())
            }
            Err(error) => {
                let mut status = self.status.lock();
                status.state = State::Error;
                status.last_error = Some(error.clone());
                debug_log_at("ERROR", &format!("Failed to stop LSP server '{}': {error}", self.name));
                Err(error)
            }
        }
    }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Option<Value>, ServerError> {
        if !self.is_healthy() {
            let status = self.status.lock();
            let last = status.last_error.as_ref().map(|error| format!(", last error: {error}")).unwrap_or_default();
            let message = format!("Cannot send request to LSP server '{}': server is {}{last}", self.name, status.state.name());
            debug_log_at("ERROR", &message);
            return Err(ServerError { message });
        }
        let timeout = self.config.request_timeout.unwrap_or(REQUEST_TIMEOUT_MS);
        let mut last: Option<RpcError> = None;
        for attempt in 0..=RETRIES {
            let outcome = tokio::time::timeout(std::time::Duration::from_millis(timeout), self.client.request(method, params.clone()))
                .await
                .unwrap_or_else(|_| Err(RpcError { code: None, message: format!("no response after {timeout}ms") }));
            match outcome {
                Ok(result) => return Ok(result),
                Err(error) => {
                    let retry = error.code == Some(CONTENT_MODIFIED) && attempt < RETRIES;
                    last = Some(error);
                    if retry {
                        let delay = RETRY_BASE_MS * 2u64.pow(attempt);
                        debug_log_line(&format!(
                            "LSP request '{method}' to '{}' got ContentModified error, retrying in {delay}ms (attempt {}/{RETRIES})\u{2026}",
                            self.name,
                            attempt + 1
                        ));
                        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                        continue;
                    }
                    break;
                }
            }
        }
        let message = format!(
            "LSP request '{method}' failed for server '{}': {}",
            self.name,
            last.map(|error| error.message).unwrap_or_else(|| "unknown error".into())
        );
        debug_log_at("ERROR", &message);
        Err(ServerError { message })
    }

    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        if !self.is_healthy() {
            let message = format!("Cannot send notification to LSP server '{}': server is {}", self.name, self.state().name());
            debug_log_at("ERROR", &message);
            return Err(message);
        }
        self.client.notify(method, params).await.map_err(|error| {
            let message = format!("LSP notification '{method}' failed for server '{}': {}", self.name, error.message);
            debug_log_at("ERROR", &message);
            message
        })
    }

    pub(crate) fn on_notification(&self, method: &str, handler: super::client::NotificationHandler) {
        self.client.on_notification(method, handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_sections_follow_dotted_paths() {
        let settings = json!({"python": {"analysis": {"strict": true}}});
        assert_eq!(section(Some(&settings), Some("python.analysis")), json!({"strict": true}));
        assert_eq!(section(Some(&settings), Some("python.missing")), Value::Null);
        assert_eq!(section(Some(&settings), None), settings);
        assert_eq!(section(None, Some("python")), Value::Null);
    }

    #[test]
    fn a_failed_start_is_heard_where_the_headless_session_listens() {
        assert_eq!(heard_by(Some("text"), false, true), Heard::Stderr);
        assert_eq!(heard_by(Some("text"), true, true), Heard::Nowhere);
        assert_eq!(heard_by(Some("stream-json"), false, false), Heard::Stream);
        assert_eq!(heard_by(Some("stream-json"), false, true), Heard::Nowhere);
        assert_eq!(heard_by(Some("json"), false, false), Heard::Nowhere);
        let text = "Language server \"heard-rs\" couldn't start. Start claude --debug in a terminal and have Claude work on a file that server handles. The debug log may have the reason.";
        STREAM_NOTICES.lock().push(("lsp-server-start-failed:heard-rs".into(), text.into()));
        let lines = take_stream_notices("s1");
        let line = lines.iter().find(|line| line["key"] == "lsp-server-start-failed:heard-rs").expect("the stream owes the notice");
        assert_eq!(line["type"], "system");
        assert_eq!(line["subtype"], "notification");
        assert_eq!(line["text"], text);
        assert_eq!((line["priority"].as_str(), line["color"].as_str(), line["session_id"].as_str()), (Some("high"), Some("warning"), Some("s1")));
        assert!(take_stream_notices("s1").iter().all(|line| line["key"] != "lsp-server-start-failed:heard-rs"));
    }

    #[test]
    fn a_failed_start_says_what_to_check_for_each_cause() {
        let tail = "If you don't need it, disable the plugin that provides it.";
        assert_eq!(
            start_failure_text("pyright", "pyright-langserver", "Command failed with ENOENT: pyright-langserver --stdio\nExecutable not found in $PATH: \"pyright-langserver\"", None, false),
            format!("Language server \"pyright\" couldn't start: its program \"pyright-langserver\" wasn't found. Check that it's installed and on your PATH. {tail}")
        );
        assert_eq!(
            start_failure_text("ts", "/opt/ts/bin/tsserver", "Command failed with ENOENT: /opt/ts/bin/tsserver", None, false),
            format!("Language server \"ts\" couldn't start: its program \"tsserver\" wasn't found. Check that it's installed at the path the plugin gives. {tail}")
        );
        assert_eq!(
            start_failure_text("go", "gopls serve", "Command failed with ENOENT: gopls serve", None, false),
            format!("Language server \"go\" couldn't start: its program wasn't found. Check that it's installed at the path the plugin gives, and that any arguments are in \"args\", not in \"command\". {tail}")
        );
        assert_eq!(
            start_failure_text("rs", "/x/ra", "Command failed with EACCES: /x/ra", None, false),
            format!("Language server \"rs\" couldn't start: its program \"ra\" can't be run. Check that the file is executable and that you have permission to run it. {tail}")
        );
        assert_eq!(
            start_failure_text("rs", "/x/ra", "LSP server 'rs' timed out after 5000ms during initialization", Some(5000), false),
            format!("Language server \"rs\" couldn't start: it timed out, with no answer within 5000ms. If it needs longer, raise startupTimeout in the plugin's LSP config. {tail}")
        );
        assert_eq!(start_failure_text("rs", "/x/ra", "LSP server crashed during startup", None, false), "Language server \"rs\" couldn't start. The Errors tab in /plugin may have the reason.");
        assert_eq!(
            start_failure_text("a\"b", "/x/ra", "boom", None, true),
            "Language server \"a\u{201d}b\" couldn't start. Start claude --debug in a terminal and have Claude work on a file that server handles. The debug log may have the reason."
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_caller_waits_for_a_starting_server_only_as_long_as_a_request_may_take() {
        let config = ServerConfig {
            command: "/bin/sh".into(),
            args: vec!["-c".into(), "sleep 30".into()],
            extension_to_language: Default::default(),
            env: Default::default(),
            initialization_options: None,
            settings: None,
            workspace_folder: Some(std::env::temp_dir().to_string_lossy().into_owned()),
            startup_timeout: None,
            shutdown_timeout: Some(100),
            request_timeout: Some(300),
            restart_on_crash: None,
            max_restarts: None,
            diagnostics: None,
            plugin_source: "x@m".into(),
        };
        let server = Server::new("slow", config);
        let started = std::time::Instant::now();
        assert_eq!(
            server.start().await.unwrap_err(),
            "LSP server 'slow' is still starting. It did not answer within 300ms. Try again later, or run /reload-plugins."
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(server.state(), State::Starting, "the start goes on without the caller");
        assert_eq!(
            server.start().await.unwrap_err(),
            "LSP server 'slow' is still starting. It did not answer within 300ms. Try again later, or run /reload-plugins.",
            "a later caller joins the same start and gets no fresh wait"
        );
        let _ = server.stop().await;
    }

    #[test]
    fn a_server_starts_in_the_session_folder_only_when_the_session_was_given_it() {
        let folders = SessionFolders {
            cwd: PathBuf::from("/elsewhere/sub"),
            original: PathBuf::from("/work/repo"),
            roots: vec![PathBuf::from("/work/repo"), PathBuf::from("/extra")],
        };
        assert_eq!(launch_root(&folders, true, |_| false), PathBuf::from("/work/repo"));
        assert_eq!(launch_root(&folders, true, |dir| dir == Path::new("/elsewhere/sub")), PathBuf::from("/elsewhere/sub"), "a trust record counts");
        assert_eq!(launch_root(&folders, false, |_| false), PathBuf::from("/elsewhere/sub"), "with the gate off the current folder is used");
        let inside = SessionFolders { cwd: PathBuf::from("/extra/pkg"), ..folders };
        assert_eq!(launch_root(&inside, true, |_| false), PathBuf::from("/extra/pkg"));
    }

    #[test]
    fn a_moved_root_is_told_with_both_folders() {
        assert_eq!(
            root_moved_text("pyright", "/work/repo", "/elsewhere/sub"),
            "Language server \"pyright\" started in \u{201c}/work/repo\u{201d}, not \u{201c}/elsewhere/sub\u{201d}: This session wasn't given the current folder, so the server may not work for files there. If you trust that folder, start Claude Code in it, or start with --add-dir and its path."
        );
        assert_eq!(
            root_moved_stream_text("pyright"),
            "Language server \"pyright\" started somewhere other than the session's current folder: This session wasn't given the current folder, so the server may not work for files there. If you trust that folder, start Claude Code in it, or start with --add-dir and its path."
        );
        let long = format!("/{}", "d".repeat(400));
        let shown = quoted_path(&long);
        assert_eq!(shown.chars().count(), 300);
        assert!(shown.ends_with("\u{2026}\u{201d}"));
        assert_eq!(quoted_path("/a  \"b\""), "\u{201c}/a 'b'\u{201d}");
    }

    #[tokio::test]
    async fn a_server_whose_program_is_missing_keeps_the_notice_for_the_session() {
        let missing = std::env::temp_dir().join(format!("lsp-missing-{}", uuid::Uuid::new_v4())).join("bin").join("lsp-x");
        let config = ServerConfig {
            command: missing.to_string_lossy().into_owned(),
            args: Vec::new(),
            extension_to_language: Default::default(),
            env: Default::default(),
            initialization_options: None,
            settings: None,
            workspace_folder: None,
            startup_timeout: None,
            shutdown_timeout: None,
            request_timeout: None,
            restart_on_crash: None,
            max_restarts: None,
            diagnostics: None,
            plugin_source: "x@m".into(),
        };
        let server = Server::new("x", config);
        assert!(server.start().await.is_err());
        assert_eq!(server.state(), State::Error);
        assert_eq!(
            server.start_failure_notice().as_deref(),
            Some("Language server \"x\" couldn't start: its program \"lsp-x\" wasn't found. Check that it's installed at the path the plugin gives. If you don't need it, disable the plugin that provides it.")
        );
    }
}
