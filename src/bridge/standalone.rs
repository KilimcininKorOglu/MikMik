use crate::util::ValueExt;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

use super::api::{self, Api, BridgeError};
use crate::config;
use crate::console::console_error;

const DEFAULT_CAPACITY: usize = 32;
const POINTER_TTL_MS: u128 = 14_400_000;
const POINTER_IDENTITY_TTL_MS: u128 = 2_592_000_000;
const POINTER_DIR_MAX: usize = 4096;
const SESSION_TITLE_MAX: usize = 80;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
const STATUS_TICK: Duration = Duration::from_millis(1000);
const EXIT_UNREGISTERED: i32 = 69;
const EXIT_STOPPED_BY_ITSELF: i32 = 4;
const CONNECTING: [&str; 4] = ["\u{b7}|\u{b7}", "\u{b7}/\u{b7}", "\u{b7}\u{2014}\u{b7}", "\u{b7}\\\u{b7}"];
const CONNECTED: &str = "\u{b7}\u{2714}\u{fe0e}\u{b7}";
const PROJECTS_HINT: &str = "Or ask Claude to work in this folder from your projects on claude.ai";

const CHILD_ENV_STRIP: &[&str] = &[
    "CLAUDE_CODE_SESSION_ATTENDED", "CLAUDE_CODE_SESSION_ACCESS_TOKEN", "CLAUDE_CODE_WORKER_EPOCH",
    "CLAUDE_CODE_CCR_EARLY_HYDRATE_PREFETCH", "CLAUDE_CODE_CCR_EARLY_REMOTE_CONNECT", "CLAUDE_CODE_CCR_WORKER_SOCKET",
    "CLAUDE_CODE_CCR_OWN_CONNECTION_POOL", "CLAUDE_CODE_CCR_EARLY_PLUGINS_SYNC", "CLAUDE_CODE_CCR_EARLY_SKILLS_SYNC",
    "CLAUDE_CODE_CCR_EARLY_SYNC_AFTER_SETTINGS_REFUSAL", "CLAUDE_CODE_SYNC_PLUGINS_DOWNLOAD_CONCURRENCY",
    "CLAUDE_CODE_CCR_FOLD_FIRST_TURN_RESCAN", "CLAUDE_CODE_MCP_ALWAYS_LOAD_JOIN_BEFORE_INPUT",
    "CLAUDE_CODE_GROWTHBOOK_KICK_FROM_INIT", "CLAUDE_CODE_GROWTHBOOK_KICK_ON_WARM_CACHE", "CLAUDE_CODE_SLEEP_COMPACT",
    "CLAUDE_CODE_SLEEP_COMPACT_AFTER_MS", "CLAUDE_CODE_RESUME_SESSIONSTART_HOOKS_WAIT_MS",
    "CLAUDE_CODE_JIT_POLICY_AFTER_STARTUP", "CLAUDE_CODE_CCR_SKIP_FRESH_MIGRATIONS",
    "CLAUDE_CODE_ATTACHMENTS_IN_USER_DATA", "CLAUDE_CODE_TRANSCRIPT_SLIM_TOOL_RESULTS",
    "CLAUDE_CODE_MANAGED_CONFIG_PREFETCH", "CLAUDE_CODE_BRIDGE_SESSION_ID", "CLAUDE_CODE_BRIDGE_OWNER_ACCOUNT_UUID",
    "CLAUDE_CODE_BRIDGE_OWNER_ORG_UUID", "CLAUDE_CODE_BRIDGE_SOURCE_DIR", "CLAUDE_CODE_RESUME_INTERRUPTED_TURN",
    "CLAUDE_CODE_RESUME_INTERRUPTED_TURN_MAX_AGE_MS", "CLAUDE_CODE_RESUME_PROMPT",
    "CLAUDE_CODE_RESUME_SHOWS_CUT_OFF_CALLS", "CLAUDE_CODE_RESUME_REASON", "CLAUDE_RELAUNCH_SESSION_ADD_DIRS",
    "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_SESSION_ORIGIN", "CLAUDE_CODE_WITTY_DEWDROP", "CLAUDE_CHROME_TAB_GROUP_KEY",
    "SYSTEM_REMINDER_MEMORY_CONTEXT", "CLAUDE_CODE_MEMORY_SUBAGENT_APPEND", "CLAUDE_CODE_POST_TURN_MEMORY",
    "CLAUDE_CODE_POST_TURN_MEMORY_CONFIG", "CLAUDE_CODE_POST_TURN_MEMORY_SYNC", "CLAUDE_CODE_CCR_EVENT_FLUSH_POLICY",
    "CLAUDE_CODE_POLL_EVENT_DECLARATIONS", "CLAUDE_CODE_APPEND_PROMPT_HEAD", "CLAUDE_CODE_SYNC_SESSION_REFS",
    "CLAUDE_CODE_REMOTE_SESSION_ID", "CLAUDE_CODE_REMOTE_SDK_URL", "CLAUDE_CODE_TRIGGER_ID", "CLAUDE_CODE_BASE_REF",
    "CLAUDE_CODE_BASE_REFS", "CLAUDE_CODE_REPO_CHECKOUTS", "CLAUDE_CODE_DIAGNOSTICS_FILE",
    "CLAUDE_SESSION_INGRESS_TOKEN_FILE", "CLAUDE_CODE_WORKFLOW_LAUNCH_SHA256", "CLAUDE_CODE_COWORK_FRAME_ARTIFACTS",
    "CLAUDE_CODE_HOST_SCHEDULED_RUN", "CLAUDE_CODE_ARTIFACT_SHARE", "CLAUDE_CODE_ARTIFACT_VERSIONS",
    "CLAUDE_CODE_AUTOUPDATER_DISABLED_BY_HOST", "CLAUDE_CODE_REMOTE_TOOLS_HOST_ALLOWS_UNATTENDED",
    "CLAUDE_CODE_SKILL_PROPOSALS", "CLAUDE_CODE_EVAL_CONFINED", "CLAUDE_CODE_EVAL_ARTIFACT_STUB_DIR",
    "CLAUDE_CODE_EVAL_ALLOW_ARTIFACT_PUBLISH", "CLAUDE_CODE_EVAL_ALLOW_FLAG_OVERRIDES", "CLAUDE_CODE_QUESTION_EXTENDED",
    "CLAUDE_CODE_QUESTION_OPTIONAL_DESCRIPTIONS", "CLAUDE_CODE_MCP_APPS_HOST", "CLAUDE_CODE_ATTACHMENTS_BY_PATH",
    "CLAUDE_CODE_AGENT_PROGRESS_SUMMARIES", "CLAUDE_CODE_HOST_PROMPT_SUPERSEDES_RECORD", "CLAUDE_CODE_HOST_WORKTREE",
    "CLAUDE_CODE_HOST_WORKTREE_FENCE", "CLAUDE_CODE_SDK_HAS_OAUTH_REFRESH", "CLAUDE_CODE_SDK_READS_SESSION_STATE",
    "CLAUDE_CODE_SDK_READS_STARTUP_MARKS", "CLAUDE_CODE_BRIDGE_CHILD_AUTO_DEFAULT", "CLAUDE_CODE_BRIDGE_CHILD_ARTIFACT",
    "CLAUDE_CODE_BRIDGE_CHILD_MACHINE_SETTINGS", "CLAUDE_CODE_BRIDGE_CHILD_PROJECTS_ENTRYPOINT", "SESSION_INGRESS_URL",
    "CCR_SESSION_PROFILE", "CLAUDE_RUNNER_ALIVE_EVERY_MS", "CLAUDE_RUNNER_ACTIVITY_FD", "CLAUDE_RUNNER_UPDATE_BIN",
    "CLAUDE_CODE_REMOTE_MCP_CONFIG", "CLAUDE_CODE_WARN_DISK_FREE_GIB", "CLAUDE_CODE_WARN_MEMORY_FREE_GIB",
    "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_RESUME_FROM_SESSION", "CLAUDE_CODE_WEBSOCKET_AUTH_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR", "CCR_AGENT_PROXY_TOKEN_FILE_DESCRIPTOR", "CLAUDE_BG_AUTH_SNAPSHOT_PATH",
    "CLAUDE_CODE_ACCOUNT_UUID", "CLAUDE_CODE_ORGANIZATION_UUID", "CLAUDE_CODE_USER_EMAIL", "CCR_SESSION_ACCOUNT_EMAIL",
    "CLAUDE_CODE_EXIT_AFTER_STOP_DELAY",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SpawnMode {
    SingleSession,
    SameDir,
    Worktree,
}

impl SpawnMode {
    fn name(self) -> &'static str {
        match self {
            SpawnMode::SingleSession => "single-session",
            SpawnMode::SameDir => "same-dir",
            SpawnMode::Worktree => "worktree",
        }
    }

    fn parse_flag(value: Option<&str>) -> Result<Self, String> {
        match value {
            Some("session") => Ok(SpawnMode::SingleSession),
            Some("same-dir") => Ok(SpawnMode::SameDir),
            Some("worktree") => Ok(SpawnMode::Worktree),
            other => Err(format!(
                "--spawn requires one of: session, same-dir, worktree (got: {})",
                other.unwrap_or("<missing>")
            )),
        }
    }

    fn parse_saved(value: &str) -> Option<Self> {
        match value {
            "same-dir" => Some(SpawnMode::SameDir),
            "worktree" => Some(SpawnMode::Worktree),
            _ => None,
        }
    }
}

#[derive(Default, Debug)]
struct Options {
    verbose: bool,
    debug_file: Option<PathBuf>,
    permission_mode: Option<String>,
    chrome: Option<bool>,
    name: Option<String>,
    name_prefix: Option<String>,
    spawn: Option<SpawnMode>,
    capacity: Option<usize>,
    create_session_in_dir: Option<bool>,
    session_id: Option<String>,
    continue_session: bool,
    allow_unattended: bool,
    settings: Option<String>,
    settings_file: Option<String>,
    settings_binding: Option<String>,
}

fn first_settings_value(args: &[String]) -> Option<String> {
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word == "--settings" {
            return words.next().cloned();
        }
        if let Some(value) = word.strip_prefix("--settings=") {
            return Some(value.to_string());
        }
    }
    None
}

fn terminal_safe(text: &str) -> String {
    crate::policy_helpers::strip_ansi(text)
        .chars()
        .filter(|c| matches!(c, '\t' | '\n') || !(c.is_control() || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2028}' | '\u{2029}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}')))
        .collect()
}

fn pin_settings_file(args: &[String], value: &str) -> Result<(String, String), String> {
    if first_settings_value(args).as_deref() != Some(value) {
        return Err("Error: --settings follows `--` or an option that needs a value. Put it first.".into());
    }
    let (path, real) = super::settings_binding::resolve(value);
    let text = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(format!("Error: Settings file not found: {}", path.display())),
        Err(error) => return Err(format!("Error: Cannot use settings file ({error}): {}", path.display())),
    };
    let read = crate::managed_settings::read_settings_file(&real, &String::from_utf8_lossy(&text));
    if let Some(first) = read.errors.first() {
        let shown = [value, first.path.as_str(), first.message.as_str()].iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join(": ");
        return Err(format!("Error: Remote Control did not start, because sessions would skip part or all of the --settings file {}", terminal_safe(&shown)));
    }
    Ok((real.clone(), super::settings_binding::binding(&real, &text)))
}

fn settings_value(o: &mut Options, value: String) -> Result<(), String> {
    if value.is_empty() {
        return Err("--settings requires the path of a JSON settings file.".into());
    }
    if value.trim_start().starts_with('{') {
        return Err("--settings takes the path of a JSON settings file, not a JSON string.".into());
    }
    o.settings = Some(value);
    Ok(())
}

fn absolute(path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    }
}

fn parse_capacity(value: Option<&str>) -> Result<usize, String> {
    let parsed = value.and_then(|v| v.trim().parse::<f64>().ok()).filter(|n| n.is_finite() && *n >= 1.0);
    parsed.map(|n| n as usize).ok_or_else(|| {
        format!("--capacity requires a positive integer (got: {})", value.unwrap_or("<missing>"))
    })
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut enable_live_preview = false;
    let mut preview_ports = 0usize;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let next = |i: &mut usize| -> Option<String> {
            *i += 1;
            args.get(*i).cloned()
        };
        match arg {
            "--settings" => {
                let value = next(&mut i).unwrap_or_default();
                settings_value(&mut o, value)?;
            }
            "--help" | "-h" => {}
            "--verbose" | "-v" => o.verbose = true,
            "--sandbox" | "--no-sandbox" => {
                let hint = if arg == "--sandbox" {
                    "To sandbox sessions, set sandbox.enabled to true in settings."
                } else {
                    "Remove it from the command."
                };
                return Err(format!(
                    "{arg} is not supported by claude remote-control. The flag had no effect and was removed. {hint}"
                ));
            }
            "--debug-file" if i + 1 < args.len() => o.debug_file = next(&mut i).map(|p| absolute(&p)),
            "--debug" | "-d" => {}
            "--permission-mode" if i + 1 < args.len() => o.permission_mode = next(&mut i).map(manual_alias),
            "--chrome" => o.chrome = Some(true),
            "--no-chrome" => o.chrome = Some(false),
            "--name" if i + 1 < args.len() => o.name = next(&mut i),
            "--remote-control-session-name-prefix" if i + 1 < args.len() => o.name_prefix = next(&mut i),
            "--session-id" if i + 1 < args.len() => {
                let value = next(&mut i).unwrap_or_default();
                if value.is_empty() {
                    return Err("--session-id requires a value".into());
                }
                o.session_id = Some(value);
            }
            "--continue" | "-c" => o.continue_session = true,
            "--create-session-in-dir" => o.create_session_in_dir = Some(true),
            "--no-create-session-in-dir" => o.create_session_in_dir = Some(false),
            "--enable-live-preview" => enable_live_preview = true,
            "--allow-unattended-tool-calls" => o.allow_unattended = true,
            _ => {
                if let Some(value) = arg.strip_prefix("--debug-file=") {
                    o.debug_file = Some(absolute(value));
                } else if arg.starts_with("--debug=") {
                } else if let Some(value) = arg.strip_prefix("--permission-mode=") {
                    o.permission_mode = Some(manual_alias(value.to_string()));
                } else if let Some(value) = arg.strip_prefix("--settings=") {
                    settings_value(&mut o, value.to_string())?;
                } else if let Some(value) = arg.strip_prefix("--name=") {
                    o.name = Some(value.to_string());
                } else if let Some(value) = arg.strip_prefix("--remote-control-session-name-prefix=") {
                    o.name_prefix = Some(value.to_string());
                } else if let Some(value) = arg.strip_prefix("--session-id=") {
                    if value.is_empty() {
                        return Err("--session-id requires a value".into());
                    }
                    o.session_id = Some(value.to_string());
                } else if arg == "--spawn" || arg.starts_with("--spawn=") {
                    if o.spawn.is_some() {
                        return Err("--spawn may only be specified once".into());
                    }
                    let value = match arg.strip_prefix("--spawn=") {
                        Some(v) => Some(v.to_string()),
                        None => next(&mut i),
                    };
                    o.spawn = Some(SpawnMode::parse_flag(value.as_deref())?);
                } else if arg == "--capacity" || arg.starts_with("--capacity=") {
                    if o.capacity.is_some() {
                        return Err("--capacity may only be specified once".into());
                    }
                    let value = match arg.strip_prefix("--capacity=") {
                        Some(v) => Some(v.to_string()),
                        None => next(&mut i),
                    };
                    o.capacity = Some(parse_capacity(value.as_deref())?);
                } else if arg == "--preview-port" || arg.starts_with("--preview-port=") {
                    let value = match arg.strip_prefix("--preview-port=") {
                        Some(v) => Some(v.to_string()),
                        None => next(&mut i),
                    };
                    let port = value.as_deref().and_then(|v| v.parse::<f64>().ok());
                    match port {
                        Some(p) if p.fract() == 0.0 && (1024.0..=65535.0).contains(&p) => preview_ports += 1,
                        _ => {
                            return Err(format!(
                                "--preview-port requires an integer in [1024, 65535] (got: {})",
                                value.as_deref().unwrap_or("<missing>")
                            ))
                        }
                    }
                } else {
                    return Err(format!("Unknown argument: {arg}\nRun 'claude remote-control --help' for usage."));
                }
            }
        }
        i += 1;
    }
    if o.spawn == Some(SpawnMode::SingleSession) && o.capacity.is_some() {
        return Err("--capacity cannot be used with --spawn=session (single-session mode has fixed capacity 1).".into());
    }
    if (o.session_id.is_some() || o.continue_session)
        && (o.spawn.is_some() || o.capacity.is_some() || o.create_session_in_dir.is_some())
    {
        return Err("--session-id and --continue cannot be used with --spawn, --capacity, or --create-session-in-dir.".into());
    }
    if o.session_id.is_some() && o.continue_session {
        return Err("--session-id and --continue cannot be used together.".into());
    }
    if o.allow_unattended && (o.session_id.is_some() || o.continue_session || o.spawn == Some(SpawnMode::SingleSession)) {
        return Err("--allow-unattended-tool-calls cannot be used with --spawn=session, --session-id, or --continue.".into());
    }
    if enable_live_preview || preview_ports > 0 {
        return Err("--enable-live-preview and --preview-port are not available in this build.".into());
    }
    Ok(o)
}

fn manual_alias(mode: String) -> String {
    if mode == "manual" { "default".into() } else { mode }
}

const PERMISSION_MODES: &[&str] = &["acceptEdits", "auto", "bypassPermissions", "default", "dontAsk", "plan"];

static DEBUG_FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);

fn debug(message: &str) {
    if let Ok(mut guard) = DEBUG_FILE.lock() {
        if let Some(file) = guard.as_mut() {
            let stamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ");
            let _ = writeln!(file, "{stamp} [DEBUG] {message}");
        }
    }
}

fn stdin_tty() -> bool {
    unsafe { libc::isatty(0) == 1 }
}

fn stdout_tty() -> bool {
    unsafe { libc::isatty(1) == 1 }
}

#[cfg(unix)]
struct RawMode {
    saved: libc::termios,
}

#[cfg(unix)]
impl RawMode {
    fn enable() -> Option<RawMode> {
        unsafe {
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut saved) != 0 {
                return None;
            }
            let mut raw = saved;
            raw.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
            raw.c_oflag |= libc::ONLCR;
            raw.c_cflag |= libc::CS8;
            raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(0, libc::TCSADRAIN, &raw) != 0 {
                return None;
            }
            Some(RawMode { saved })
        }
    }
}

#[cfg(unix)]
impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(0, libc::TCSADRAIN, &self.saved);
        }
    }
}

#[cfg(not(unix))]
struct RawMode;

#[cfg(not(unix))]
impl RawMode {
    fn enable() -> Option<RawMode> {
        crossterm::terminal::enable_raw_mode().ok().map(|()| RawMode)
    }
}

#[cfg(not(unix))]
impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn screen_output(text: &str, terminal: bool) -> std::borrow::Cow<'_, str> {
    if !terminal && text.contains('\x1b') {
        terminal_safe(text).into()
    } else {
        text.into()
    }
}

fn out(text: &str) {
    let text = screen_output(text, stdout_tty());
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn question(prompt: &str) -> Option<String> {
    if stdout_tty() {
        let width = bun_width::width(prompt);
        out(&format!("\x1b[1G\x1b[0J{prompt}\x1b[{}G", width + 1));
    } else {
        out(prompt);
    }
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
    }
}

fn unanswered(question: &str, next: &str) -> i32 {
    crate::console::cli_failure(&unanswered_text(question, next));
    1
}

fn unanswered_text(question: &str, next: &str) -> String {
    format!("\nRemote Control did not start: \"{question}\" got no answer. {next}")
}

fn columns() -> usize {
    crossterm::terminal::size().ok().map(|(w, _)| w as usize).filter(|w| *w > 0).unwrap_or(80)
}

fn paint(open: &str, text: &str, close: &str) -> String {
    static STYLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::daemon_client::claude_color_level(stdout_tty()) > 0);
    if *STYLED {
        format!("{open}{text}{close}")
    } else {
        text.to_string()
    }
}

fn dim(text: &str) -> String {
    paint("\x1b[2m", text, "\x1b[22m")
}
fn dim_italic(text: &str) -> String {
    paint("\x1b[2m\x1b[3m", text, "\x1b[23m\x1b[22m")
}
fn yellow(text: &str) -> String {
    paint("\x1b[33m", text, "\x1b[39m")
}
fn green(text: &str) -> String {
    paint("\x1b[32m", text, "\x1b[39m")
}
fn cyan(text: &str) -> String {
    paint("\x1b[36m", text, "\x1b[39m")
}
fn red(text: &str) -> String {
    paint("\x1b[31m", text, "\x1b[39m")
}
fn white(text: &str) -> String {
    paint("\x1b[37m", text, "\x1b[39m")
}

fn clock() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

fn truncate(text: &str, max: usize) -> String {
    if bun_width::width(text) <= max {
        return text.to_string();
    }
    if max <= 1 {
        return "\u{2026}".into();
    }
    let mut width = 0;
    let mut kept = String::new();
    for grapheme in bun_width::graphemes::graphemes(text) {
        let w = bun_width::width(grapheme);
        if width + w > max - 1 {
            break;
        }
        kept.push_str(grapheme);
        width += w;
    }
    kept.push('\u{2026}');
    kept
}

pub fn duration(ms: u128) -> String {
    if ms < 60_000 {
        return if ms == 0 { "0s".into() } else { format!("{}s", ms / 1000) };
    }
    let mut days = ms / 86_400_000;
    let mut hours = ms % 86_400_000 / 3_600_000;
    let mut minutes = ms % 3_600_000 / 60_000;
    let mut seconds = ((ms % 60_000) as f64 / 1000.0).round() as u128;
    if seconds == 60 {
        seconds = 0;
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    if hours == 24 {
        hours = 0;
        days += 1;
    }
    if days > 0 {
        format!("{days}d {hours}h {minutes}m")
    } else if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else {
        format!("{minutes}m {seconds}s")
    }
}

fn seconds_label(ms: u64) -> String {
    if ms >= 1000 { format!("{:.1}s", ms as f64 / 1000.0) } else { format!("{ms}ms") }
}

fn hyperlink(text: &str, url: &str) -> String {
    format!("\x1b]8;;{url}\x07{text}\x1b]8;;\x07")
}

#[derive(Clone, PartialEq)]
enum Phase {
    Idle,
    Attached,
    Titled,
    Reconnecting { delay: String, elapsed: String },
}

#[derive(Clone)]
struct Activity {
    kind: &'static str,
    summary: String,
}

struct SessionRow {
    url: String,
    title: Option<String>,
    activity: Option<Activity>,
}

struct Display {
    verbose: bool,
    drawn: usize,
    phase: Phase,
    label: String,
    repo: String,
    branch: String,
    env_url: String,
    session_url: Option<String>,
    qr: Vec<String>,
    qr_for: String,
    qr_redraws: usize,
    show_qr: bool,
    active: usize,
    capacity: usize,
    spawn_mode: SpawnMode,
    toggle_mode: Option<SpawnMode>,
    sessions: Vec<(String, SessionRow)>,
    last_tool: Option<(String, Instant)>,
    spinner: Option<usize>,
    detached: bool,
    final_status: bool,
}

impl Display {
    fn new(verbose: bool) -> Self {
        Display {
            verbose,
            drawn: 0,
            phase: Phase::Idle,
            label: "Ready".into(),
            repo: String::new(),
            branch: String::new(),
            env_url: String::new(),
            session_url: None,
            qr: Vec::new(),
            qr_for: String::new(),
            qr_redraws: 0,
            show_qr: false,
            active: 0,
            capacity: 1,
            spawn_mode: SpawnMode::SingleSession,
            toggle_mode: None,
            sessions: Vec::new(),
            last_tool: None,
            spinner: None,
            detached: false,
            final_status: false,
        }
    }

    fn write(&self, text: &str) {
        if !self.detached {
            out(text);
        }
    }

    fn line_count(text: &str) -> usize {
        let cols = columns();
        let mut count: usize = 0;
        for line in text.split('\n') {
            if line.is_empty() {
                count += 1;
                continue;
            }
            count += bun_width::width(line).div_ceil(cols).max(1);
        }
        if text.ends_with('\n') {
            count = count.saturating_sub(1);
        }
        count
    }

    fn emit(&mut self, text: &str) {
        self.write(text);
        self.drawn += Self::line_count(text);
    }

    fn clear(&mut self) {
        if self.drawn == 0 {
            return;
        }
        self.write(&format!("\x1b[{}A", self.drawn));
        self.write("\x1b[J");
        self.drawn = 0;
    }

    fn set_qr_target(&mut self, url: &str) {
        if url == self.qr_for {
            return;
        }
        self.qr_for = url.to_string();
        self.qr = crate::qr::render_lines(url).into_iter().filter(|line| !line.is_empty()).collect();
        self.qr_redraws += 1;
    }

    fn qr_ready(&mut self) {
        for _ in 0..std::mem::take(&mut self.qr_redraws) {
            self.render();
        }
    }

    fn repo_suffix(&self, show_branch: bool) -> String {
        let mut suffix = String::new();
        if !self.repo.is_empty() {
            suffix += &dim(" \u{b7} ");
            suffix += &dim(&self.repo);
        }
        if !self.branch.is_empty() && show_branch {
            suffix += &dim(" \u{b7} ");
            suffix += &dim(&self.branch);
        }
        suffix
    }

    fn connecting(&mut self) {
        self.clear();
        let frame = CONNECTING[self.spinner.unwrap_or(0) % CONNECTING.len()];
        let line = format!("{} {}{}\n", yellow(frame), yellow("Connecting"), self.repo_suffix(true));
        self.emit(&line);
    }

    fn reconnecting_line(&mut self, delay: &str, elapsed: &str) {
        if self.show_qr {
            for line in self.qr.clone() {
                self.emit(&format!("{}\n", dim(&line)));
            }
        }
        let frame_index = self.spinner.unwrap_or(0);
        self.spinner = Some(frame_index + 1);
        let frame = CONNECTING[frame_index % CONNECTING.len()];
        let line = format!(
            "{} {} {} {} {} {}\n",
            yellow(frame),
            yellow("Reconnecting"),
            dim("\u{b7}"),
            dim(&format!("retrying in {delay}")),
            dim("\u{b7}"),
            dim(&format!("disconnected {elapsed}"))
        );
        self.emit(&line);
    }

    fn render(&mut self) {
        if matches!(self.phase, Phase::Reconnecting { .. }) {
            return;
        }
        self.clear();
        let idle = self.phase == Phase::Idle;
        if self.show_qr {
            for line in self.qr.clone() {
                self.emit(&format!("{}\n", dim(&line)));
            }
        }
        let paint = |text: &str| if idle { green(text) } else { cyan(text) };
        let status = format!(
            "{} {}{}\n",
            paint(CONNECTED),
            paint(&self.label),
            self.repo_suffix(self.spawn_mode != SpawnMode::Worktree)
        );
        self.emit(&status);
        let where_ = if self.spawn_mode == SpawnMode::Worktree {
            "New sessions will be created in an isolated worktree"
        } else {
            "New sessions will be created in the current directory"
        };
        if self.capacity > 1 {
            let line = format!("    {}\n", dim(&format!("Capacity: {}/{} \u{b7} {where_}", self.active, self.capacity)));
            self.emit(&line);
            let rows: Vec<String> = self
                .sessions
                .iter()
                .map(|(_, row)| {
                    let label = match &row.title {
                        Some(title) => truncate(title, 35),
                        None => dim("Attached"),
                    };
                    let activity = match &row.activity {
                        Some(a) if a.kind != "result" && a.kind != "error" => dim(&format!(" {}", truncate(&a.summary, 40))),
                        _ => String::new(),
                    };
                    format!("    {}{activity}\n", hyperlink(&label, &row.url))
                })
                .collect();
            for row in rows {
                self.emit(&row);
            }
        }
        if self.capacity == 1 {
            let text = match self.spawn_mode {
                SpawnMode::SingleSession => "Single session \u{b7} exits when complete".to_string(),
                _ => format!("Capacity: {}/1 \u{b7} {where_}", self.active),
            };
            self.emit(&format!("    {}\n", dim(&text)));
        }
        if self.capacity == 1 && !idle {
            if let Some((tool, at)) = &self.last_tool {
                if at.elapsed() < Duration::from_millis(30_000) {
                    let line = format!("  {}\n", dim(&truncate(tool, 60)));
                    self.emit(&line);
                }
            }
        }
        let link = self.session_url.clone().unwrap_or_else(|| self.env_url.clone());
        if !link.is_empty() {
            self.emit("\n");
            let text = if idle {
                format!("Code anywhere with the Claude mobile app or {link}")
            } else {
                format!("Continue coding in the Claude mobile app or {link}")
            };
            self.emit(&format!("{}\n", dim(&text)));
            if idle || self.capacity > 1 {
                self.emit(&format!("{}\n", dim(PROJECTS_HINT)));
            }
            let qr_hint = dim_italic(if self.show_qr { "space to hide QR code" } else { "space to show QR code" });
            let toggle = if self.toggle_mode.is_some() { dim_italic(" \u{b7} w to toggle spawn mode") } else { String::new() };
            self.emit(&format!("{qr_hint}{toggle}\n"));
        }
    }

    fn above(&mut self, text: &str) {
        self.clear();
        self.write(text);
        match self.phase.clone() {
            Phase::Reconnecting { delay, elapsed } => {
                if !self.final_status {
                    self.reconnecting_line(&delay, &elapsed)
                }
            }
            _ => self.render(),
        }
    }

    fn log_status(&mut self, text: &str) {
        self.above(&format!("{} {text}\n", dim(&format!("[{}]", clock()))));
    }

    fn log_verbose(&mut self, text: &str) {
        if self.verbose {
            self.above(&format!("{}\n", dim(&format!("[{}] {text}", clock()))));
        }
    }

    fn log_error(&mut self, text: &str) {
        self.above(&format!("{}\n", red(&format!("[{}] Error: {text}", clock()))));
    }

    fn log_warning(&mut self, text: &str) {
        self.above(&format!("{}\n", yellow(&format!("[{}] Warning: {text}", clock()))));
    }

    fn log_session_start(&mut self, id: &str, title: &str) {
        if self.verbose {
            let line = format!(
                "{} Session started: {} ({})\n",
                dim(&format!("[{}]", clock())),
                white(&format!("\"{}\"", truncate(title, 80))),
                dim(id)
            );
            self.above(&line);
        }
    }

    fn log_session_complete(&mut self, id: &str, ms: u128) {
        let line = format!(
            "{} Session {} ({}) {}\n",
            dim(&format!("[{}]", clock())),
            green("completed"),
            duration(ms),
            dim(id)
        );
        self.above(&line);
    }

    fn log_session_failed(&mut self, id: &str, why: &str) {
        let line = format!("{} Session {}: {why} {}\n", dim(&format!("[{}]", clock())), red("failed"), dim(id));
        self.above(&line);
    }

    fn log_reconnected(&mut self, ms: u128) {
        self.phase_after_reconnect();
        let line = format!("{} {} after {}\n", dim(&format!("[{}]", clock())), green("Reconnected"), duration(ms));
        self.above(&line);
    }

    fn phase_after_reconnect(&mut self) {
        if matches!(self.phase, Phase::Reconnecting { .. }) {
            self.phase = if self.label == "Ready" { Phase::Idle } else { Phase::Attached };
        }
    }

    fn banner(&mut self, environment: &str, spawn_mode: SpawnMode, capacity: usize) {
        self.env_url = format!("https://claude.ai/code?environment={environment}");
        let url = self.env_url.clone();
        self.set_qr_target(&url);
        if self.verbose {
            self.write(&format!("{} v{}\n", dim("Remote Control"), config::VERSION));
            if spawn_mode != SpawnMode::SingleSession {
                self.write(&format!("{}{}\n", dim("Spawn mode: "), spawn_mode.name()));
                self.write(&format!("{}{capacity}\n", dim("Max concurrent sessions: ")));
            }
            self.write(&format!("{}{environment}\n", dim("Environment ID: ")));
        }
        self.spinner = Some(0);
        self.connecting();
    }

    fn idle(&mut self) {
        self.spinner = None;
        self.phase = Phase::Idle;
        self.label = "Ready".into();
        self.last_tool = None;
        self.session_url = None;
        let url = self.env_url.clone();
        self.set_qr_target(&url);
        self.render();
    }

    fn attached(&mut self, session: &str) {
        self.spinner = None;
        self.phase = Phase::Attached;
        self.label = "Connected".into();
        self.last_tool = None;
        if self.capacity <= 1 {
            let url = session_link(session, None);
            self.session_url = Some(url.clone());
            self.set_qr_target(&url);
        }
        self.render();
    }

    fn reconnecting(&mut self, delay: String, elapsed: String) {
        self.spinner.get_or_insert(0);
        self.clear();
        self.phase = Phase::Reconnecting { delay: delay.clone(), elapsed: elapsed.clone() };
        self.reconnecting_line(&delay, &elapsed);
    }

    fn set_title(&mut self, session: &str, title: &str) {
        let title = title.trim().to_string();
        let Some((_, row)) = self.sessions.iter_mut().find(|(id, _)| id == session) else { return };
        row.title = Some(title.clone());
        if matches!(self.phase, Phase::Reconnecting { .. }) {
            return;
        }
        if self.capacity == 1 {
            self.phase = Phase::Titled;
            self.label = truncate(&title, 40);
        }
        self.render();
    }
}

fn session_link(session: &str, from_cli: Option<&str>) -> String {
    let id = api::session_form(session);
    match from_cli {
        Some(from) => format!("https://claude.ai/code/{id}?from={from}"),
        None => format!("https://claude.ai/code/{id}"),
    }
}

struct GitEvidence {
    branch: String,
    repo_url: Option<String>,
    default_branch: Option<String>,
    is_git: bool,
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = crate::sandbox::helper_env::launch(crate::platform::command("git")
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()))
        .output()
        .ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

fn git_evidence(cwd: &Path) -> GitEvidence {
    let is_git = git(cwd, &["rev-parse", "--show-toplevel"]).is_some();
    let branch = config::git_branch(cwd).unwrap_or_else(|| "HEAD".into());
    let repo_url = config::git_remote_url(cwd).map(|url| redact_credentials(&url));
    let default_branch = git(cwd, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"])
        .map(|r| r.trim_start_matches("origin/").to_string());
    GitEvidence { branch, repo_url, default_branch, is_git }
}

fn redact_credentials(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        if let Some((auth, host)) = rest.split_once('@') {
            if !auth.contains('/') {
                return format!("{scheme}://{host}");
            }
        }
    }
    url.to_string()
}

fn pointer_path(cwd: &Path) -> PathBuf {
    config::project_dir(cwd).join("bridge-pointer.json")
}

struct Pointer {
    session_id: String,
    environment_id: String,
    source: String,
    pid: Option<u32>,
    proc_start: Option<String>,
    dir: Option<String>,
    machine_id: Option<String>,
    account_uuid: Option<String>,
    organization_uuid: Option<String>,
    age_ms: u128,
}

struct Reuse {
    machine_id: String,
    account_uuid: Option<String>,
    organization_uuid: Option<String>,
}

fn environment_reuse() -> Reuse {
    Reuse {
        machine_id: machine_id(),
        account_uuid: crate::usage_limits::account_uuid(),
        organization_uuid: crate::usage_limits::organization_uuid(),
    }
}

fn identity_pointers() -> bool {
    config::growthbook_feature("tengu_hazy_origami").and_then(|value| value.as_bool()).unwrap_or(true)
}

fn pointer_ttl_ms(pointer: &Pointer, cwd: &Path, reuse: Option<&Reuse>) -> u128 {
    let Some(reuse) = reuse else { return POINTER_TTL_MS };
    let kept = pointer.source == "standalone"
        && pointer.dir.as_deref().is_some_and(|dir| Path::new(dir) == cwd)
        && pointer.machine_id.as_deref() == Some(reuse.machine_id.as_str())
        && pointer.account_uuid.is_some()
        && pointer.account_uuid == reuse.account_uuid
        && pointer.organization_uuid == reuse.organization_uuid.clone().filter(|org| !org.is_empty())
        && pointer.proc_start.is_some()
        && identity_pointers();
    if kept { POINTER_IDENTITY_TTL_MS } else { POINTER_TTL_MS }
}

fn pointer_from_elsewhere(pointer: &Pointer, cwd: &Path, reuse: &Reuse) -> bool {
    identity_pointers()
        && (pointer.dir.as_deref().is_some_and(|dir| Path::new(dir) != cwd)
            || pointer.machine_id.as_deref().is_some_and(|machine| machine != reuse.machine_id))
}

fn read_pointer(cwd: &Path, reuse: Option<&Reuse>) -> Option<Pointer> {
    let path = pointer_path(cwd);
    let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
    let value: Option<Value> = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok();
    let valid = value.as_ref().and_then(|v| {
        let source = v.get("source")?.as_str()?;
        if source != "standalone" && source != "repl" {
            return None;
        }
        let id = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
        Some(Pointer {
            session_id: v.get("sessionId")?.as_str()?.to_string(),
            environment_id: v.get("environmentId")?.as_str().filter(|s| !s.is_empty())?.to_string(),
            source: source.to_string(),
            pid: v.u64_at("pid").map(|p| p as u32),
            proc_start: id("procStart"),
            dir: id("dir").filter(|dir| dir.len() <= POINTER_DIR_MAX),
            machine_id: id("machineId").filter(|id| safe_id(id)),
            account_uuid: id("accountUuid").filter(|id| safe_id(id)),
            organization_uuid: id("organizationUuid").filter(|id| safe_id(id)),
            age_ms: 0,
        })
    });
    let Some(mut pointer) = valid else {
        debug(&format!("[bridge:pointer] invalid schema, clearing: {}", path.display()));
        clear_pointer(cwd);
        return None;
    };
    pointer.age_ms = modified.elapsed().map(|d| d.as_millis()).unwrap_or(0);
    if pointer.age_ms > pointer_ttl_ms(&pointer, cwd, reuse) {
        debug(&format!("[bridge:pointer] stale mtime, clearing: {}", path.display()));
        clear_pointer(cwd);
        return None;
    }
    Some(pointer)
}

fn pointer_identity(cwd: &Path, reuse: &Reuse) -> Option<Value> {
    let account = reuse.account_uuid.as_deref().filter(|id| safe_id(id))?;
    let org = reuse.organization_uuid.as_deref().filter(|org| !org.is_empty());
    let dir = cwd.to_string_lossy();
    if reuse.machine_id.is_empty() || org.is_some_and(|org| !safe_id(org)) || dir.len() > POINTER_DIR_MAX {
        return None;
    }
    let mut identity = json!({"dir": dir, "machineId": reuse.machine_id, "accountUuid": account});
    if let Some(org) = org {
        identity["organizationUuid"] = json!(org);
    }
    Some(identity)
}

fn write_pointer(cwd: &Path, session: &str, environment: &str) -> bool {
    let path = pointer_path(cwd);
    let mut body = json!({
        "sessionId": session,
        "environmentId": environment,
        "source": "standalone",
        "pid": std::process::id(),
    });
    if let Some(start) = crate::platform::process_start(std::process::id()) {
        body["procStart"] = Value::String(start);
    }
    if let (Some(body), Some(Value::Object(identity))) = (body.as_object_mut(), pointer_identity(cwd, &environment_reuse())) {
        body.extend(identity);
    }
    let written = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))
        .and_then(|_| std::fs::write(&path, body.to_string()));
    match written {
        Ok(()) => {
            debug(&format!("[bridge:pointer] wrote {}", path.display()));
            true
        }
        Err(error) => {
            debug(&format!("[bridge:pointer] write failed: {error}"));
            false
        }
    }
}

fn clear_pointer(cwd: &Path) {
    let path = pointer_path(cwd);
    if std::fs::remove_file(&path).is_ok() {
        debug(&format!("[bridge:pointer] cleared {}", path.display()));
    }
}

fn process_running(pid: u32) -> bool {
    i32::try_from(pid).is_ok_and(crate::platform::process_exists)
}

fn same_process(pointer: &Pointer) -> bool {
    let Some(pid) = pointer.pid else { return false };
    if pid == std::process::id() || !process_running(pid) {
        return false;
    }
    match (&pointer.proc_start, crate::platform::process_start(pid)) {
        (Some(recorded), Some(now)) => recorded == &now,
        _ => true,
    }
}

fn machine_id() -> String {
    if let Some(id) = config::read_global_root().str_at("remoteControlMachineId") {
        if !id.is_empty() {
            return id.to_string();
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    config::set_global_setting("remoteControlMachineId", Value::String(id.clone()));
    id
}

fn session_model(cwd: &Path) -> String {
    if let Ok(model) = std::env::var("ANTHROPIC_MODEL") {
        if !model.trim().is_empty() {
            return crate::agent::resolve_model_alias(model.trim());
        }
    }
    if let Some(model) = config::load_settings(cwd, None, None, false).merged.model.filter(|m| !m.trim().is_empty()) {
        return crate::agent::resolve_model_alias(model.trim()).trim_end_matches("[1m]").to_string();
    }
    crate::agent::default_model().trim_end_matches("[1m]").to_string()
}

fn git_session_context(git: &GitEvidence) -> (Vec<Value>, Vec<Value>) {
    let Some(repo) = git.repo_url.as_deref().and_then(crate::cloud::github_repo) else {
        return (Vec::new(), Vec::new());
    };
    let revision = if git.branch != "HEAD" { git.branch.clone() } else { git.default_branch.clone().unwrap_or_default() };
    let mut source = json!({"type": "git_repository", "url": format!("https://github.com/{repo}")});
    if !revision.is_empty() {
        source["revision"] = Value::String(revision);
    }
    let outcome = json!({"type": "git_repository", "git_info": {"type": "github", "repo": repo, "branches": []}});
    (vec![source], vec![outcome])
}

pub(crate) struct WorkSecret {
    pub(crate) session_ingress_token: String,
    api_base_url: String,
    claude_code_args: Vec<String>,
}

pub(crate) fn decode_secret(secret: &str) -> Result<WorkSecret, &'static str> {
    use base64::Engine;
    let trimmed = secret.trim_end_matches('=');
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(trimmed)
        .map_err(|_| "secret_did_not_decode")?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| "secret_did_not_decode")?;
    if value.i64_at("version") != Some(1) {
        return Err("unsupported_version");
    }
    let token = value.str_at("session_ingress_token").ok_or("missing_session_ingress_token")?;
    let base = value.str_at("api_base_url").ok_or("missing_api_base_url")?;
    let args = value.obj_at("claude_code_args")
        .map(|args| {
            let mut out = Vec::new();
            for key in ["model", "fallback-model", "effort"] {
                if let Some(v) = args.get(key).and_then(Value::as_str) {
                    out.push(format!("--{key}={v}"));
                }
            }
            out
        })
        .unwrap_or_default();
    Ok(WorkSecret { session_ingress_token: token.to_string(), api_base_url: base.to_string(), claude_code_args: args })
}

fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn file_safe(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

fn folder_missing(dir: &Path) -> Option<bool> {
    match std::fs::metadata(dir) {
        Ok(meta) => Some(!meta.is_dir()),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Some(true),
        Err(_) => None,
    }
}

static FOLDER_CHECK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

const FOLDER_CHECK_WAIT: Duration = Duration::from_millis(1000);

async fn folder_missing_within(dir: &Path, wait: Duration) -> Option<bool> {
    use std::sync::atomic::Ordering;
    if FOLDER_CHECK.swap(true, Ordering::AcqRel) {
        return None;
    }
    let dir = dir.to_path_buf();
    let check = tokio::task::spawn_blocking(move || {
        let missing = folder_missing(&dir);
        FOLDER_CHECK.store(false, Ordering::Release);
        missing
    });
    tokio::time::timeout(wait, check).await.ok().and_then(Result::ok).flatten()
}

fn spawn_error_text(message: &str, not_found: bool, folder_missing: Option<bool>, dir: &str, program: &str) -> String {
    match (not_found, folder_missing) {
        (_, Some(true)) => format!("working folder not found: '{dir}'"),
        (true, None) => format!("spawn error: {message}; check that the program and the working folder '{dir}' exist"),
        (true, Some(false)) => format!("program not found: '{program}'. An update may have removed it. Restart Remote Control."),
        (false, _) => format!("spawn error: {message}"),
    }
}

fn activity_from_line(line: &str, session: &str) -> Vec<Activity> {
    let Ok(value) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    let mut found = Vec::new();
    match value.str_at("type") {
        Some("assistant") => {
            let Some(content) = value.pointer("/message/content").and_then(Value::as_array) else { return found };
            for block in content {
                match block.str_at("type") {
                    Some("tool_use") => {
                        let name = block.str_at("name").unwrap_or("Tool");
                        let input = block.get("input").cloned().unwrap_or(json!({}));
                        found.push(Activity { kind: "tool_start", summary: tool_summary(name, &input) });
                        debug(&format!("[bridge:activity] sessionId={session} tool_use name={name}"));
                    }
                    Some("text") => {
                        let text = block.str_at("text").unwrap_or("");
                        if !text.is_empty() {
                            found.push(Activity { kind: "text", summary: text.chars().take(80).collect() });
                        }
                    }
                    _ => {}
                }
            }
        }
        Some("result") => match value.str_at("subtype") {
            Some("success") => found.push(Activity { kind: "result", summary: "Session completed".into() }),
            Some(subtype) => {
                let summary = value
                    .pointer("/errors/0")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Error: {subtype}"));
                found.push(Activity { kind: "error", summary });
            }
            None => {}
        },
        _ => {}
    }
    found
}

fn tool_summary(name: &str, input: &Value) -> String {
    let verb = match name {
        "Read" | "FileReadTool" => "Reading",
        "Write" | "FileWriteTool" => "Writing",
        "Edit" | "MultiEdit" | "FileEditTool" => "Editing",
        "Bash" | "BashTool" => "Running",
        "Glob" | "Grep" | "WebSearch" | "GlobTool" | "GrepTool" => "Searching",
        "WebFetch" => "Fetching",
        "Task" => "Running task",
        "NotebookEditTool" => "Editing notebook",
        "LSP" => "LSP",
        other => other,
    };
    let field = |key: &str| input.get(key).and_then(Value::as_str).map(str::to_string);
    let target = field("file_path")
        .or_else(|| field("filePath"))
        .or_else(|| field("pattern"))
        .or_else(|| field("command").map(|c| c.chars().take(60).collect()))
        .or_else(|| field("url"))
        .or_else(|| field("query"))
        .unwrap_or_default();
    if target.is_empty() { verb.to_string() } else { format!("{verb} {target}") }
}

pub(super) fn name_given(line: &str) -> Option<(String, bool)> {
    if !line.contains("\"session_title_changed\"") {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    if value.str_at("type") != Some("system") || value.str_at("subtype") != Some("session_title_changed") {
        return None;
    }
    let given_by = value.str_at("given_by")?;
    let title = crate::session_title::clean(value.str_at("title")?);
    (!title.is_empty()).then(|| (title, given_by == "session_start"))
}

fn first_user_text(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.str_at("type") != Some("user") {
        return None;
    }
    if !value.get("parent_tool_use_id").is_none_or(Value::is_null)
        || value.bool_at("isSynthetic") == Some(true)
        || value.bool_at("isReplay") == Some(true)
    {
        return None;
    }
    let content = value.pointer("/message/content")?;
    let text = match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .find(|b| b.str_at("type") == Some("text"))
            .and_then(|b| b.str_at("text"))?
            .to_string(),
        _ => return None,
    };
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[derive(Debug, Clone)]
struct SessionWorktree {
    path: PathBuf,
    branch: String,
    git_root: PathBuf,
    head: Option<String>,
}

fn same_session(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let tail = |id: &str| id[id.rfind('_').map_or(0, |at| at + 1)..].to_string();
    let (left, right) = (tail(a), tail(b));
    left.len() >= 4 && left == right
}

fn tree_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = crate::sandbox::helper_env::launch(crate::platform::command("git")
        .arg("-C")
        .arg(cwd)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor="])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null()))
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim_end().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn session_worktree(cwd: &Path, session: &str) -> Result<SessionWorktree, String> {
    let slug: String = session.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    let name = format!("bridge-{slug}");
    let root = crate::tools::worktree::root_of(cwd).ok_or_else(|| format!("{} is not in a git repository", cwd.display()))?;
    let branch = format!("worktree-{name}");
    let wanted = root.join(".claude").join("worktrees").join(&name);
    let (path, head) = if wanted.exists() {
        let common = |dir: &Path| tree_git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).ok().map(|out| crate::platform::canonicalize(&out).unwrap_or_else(|_| PathBuf::from(out)));
        if common(&wanted).is_none() || common(&wanted) != common(&root) {
            return Err(format!(
                "The worktree directory at {} belongs to a different repository. Remove it if it has no work to keep, or choose a different worktree name.",
                wanted.display()
            ));
        }
        debug(&format!("Resuming existing agent worktree at: {}", wanted.display()));
        let head = crate::worktree_launch::recorded_base(&wanted).or_else(|| {
            let main = tree_git(&root, &["rev-parse", "HEAD"]).ok()?;
            tree_git(&wanted, &["merge-base", "HEAD", &main]).ok().filter(|sha| !sha.is_empty())
        });
        (wanted, head)
    } else {
        let path = crate::tools::worktree::create_agent_worktree(cwd, &name).map_err(|error| error.to_string())?;
        debug(&format!("Created agent worktree at: {} on branch: {branch}", path.display()));
        crate::worktree_launch::post_create(&root, &path);
        let head = tree_git(&path, &["rev-parse", "HEAD"]).ok().filter(|sha| !sha.is_empty());
        if let Some(sha) = &head {
            crate::worktree_launch::record_base(&path, sha);
        }
        (path, head)
    };
    let pid = std::process::id();
    let reason = match crate::platform::process_start(pid) {
        Some(start) => format!("claude agent {name} (pid {pid} start {start})"),
        None => format!("claude agent {name} (pid {pid})"),
    };
    if let Err(error) = tree_git(&root, &["worktree", "lock", "--reason", &reason, &path.to_string_lossy()]) {
        debug(&format!("[worktree] failed to lock agent worktree {}: {error}", path.display()));
    }
    Ok(SessionWorktree { path, branch, git_root: root, head })
}

struct TreeChanges {
    dirty: bool,
    commits_ahead: u64,
    git_error: bool,
    downloads: Option<(crate::tools::worktree::Downloads, bool)>,
}

fn tree_changes(tree: &SessionWorktree) -> TreeChanges {
    let failed = TreeChanges { dirty: true, commits_ahead: 0, git_error: true, downloads: None };
    let Ok(status) = tree_git(&tree.path, &["--no-optional-locks", "status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=dirty"]) else {
        return failed;
    };
    let mut changes = TreeChanges { dirty: !status.trim().is_empty(), commits_ahead: 0, git_error: false, downloads: None };
    if let Some(head) = &tree.head {
        match tree_git(&tree.path, &["rev-list", "--count", &format!("{head}..HEAD")]) {
            Ok(count) => changes.commits_ahead = count.trim().parse().unwrap_or(0),
            Err(_) => return failed,
        }
    }
    let downloads = crate::tools::worktree::connector_downloads(&tree.path);
    if downloads != crate::tools::worktree::Downloads::Count(0) {
        changes.downloads = Some((downloads, !changes.dirty));
        changes.dirty = true;
    }
    changes
}

fn dirty_cause(downloads: &Option<(crate::tools::worktree::Downloads, bool)>) -> String {
    let Some((items, alone)) = downloads else { return "uncommitted changes".to_string() };
    let what = match items {
        crate::tools::worktree::Downloads::Count(1) => "1 item in connector-downloads folder".to_string(),
        crate::tools::worktree::Downloads::Count(count) => format!("{count} items in connector-downloads folder"),
        crate::tools::worktree::Downloads::Unknown => "connector-downloads folder couldn't be checked".to_string(),
    };
    if *alone { what } else { format!("uncommitted changes \u{b7} {what}") }
}

fn settle_worktree(tree: &SessionWorktree, may_return: bool, force: bool) -> String {
    let changes = if force { TreeChanges { dirty: false, commits_ahead: 0, git_error: false, downloads: None } } else { tree_changes(tree) };
    let TreeChanges { dirty, commits_ahead, git_error, .. } = changes;
    let unchanged = !dirty && commits_ahead == 0;
    let path = tree.path.display().to_string();
    if !unchanged || may_return {
        let commits = format!("{commits_ahead} {}", if commits_ahead == 1 { "commit" } else { "commits" });
        let why = if unchanged {
            "session can resume".to_string()
        } else if git_error {
            "git error checking changes".to_string()
        } else if dirty && commits_ahead > 0 {
            format!("{} \u{b7} {commits}", dirty_cause(&changes.downloads))
        } else if dirty {
            dirty_cause(&changes.downloads)
        } else {
            commits
        };
        let _ = tree_git(&tree.git_root, &["worktree", "unlock", &path]);
        debug(&format!("[bridge:worktree] kept {path} dirty={dirty} commitsAhead={commits_ahead} gitError={git_error} checkFailed=false"));
        return format!("kept worktree {path} \u{b7} {why}");
    }
    match remove_session_worktree(tree) {
        Removal::Removed => format!("removed worktree {path}"),
        Removal::LeftInPlace => format!("worktree directory left at {path} (git no longer recognized it)"),
        Removal::Failed => format!("worktree removal failed, kept: {path}"),
    }
}

enum Removal {
    Removed,
    LeftInPlace,
    Failed,
}

fn remove_session_worktree(tree: &SessionWorktree) -> Removal {
    let path = tree.path.to_string_lossy().into_owned();
    let _ = tree_git(&tree.git_root, &["worktree", "unlock", &path]);
    let changed = match tree_git(&tree.path, &["--no-optional-locks", "status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=dirty"]) {
        Ok(status) => {
            let count = status.lines().filter(|line| !line.is_empty()).count();
            (count > 0).then(|| format!("{count} changed file(s) would be lost"))
        }
        Err(_) if tree.path.join(".git").exists() => Some("could not verify the worktree is clean (git status failed or repository git config unpinnable)".to_string()),
        Err(_) => None,
    };
    if let Some(why) = changed {
        debug(&format!("removeAgentWorktree: aborted bridge removal \u{2014} {why}, kept {path}"));
        return Removal::Failed;
    }
    let checked_out = tree_git(&tree.path, &["symbolic-ref", "--short", "-q", "HEAD"]).ok();
    if let Err(error) = tree_git(&tree.git_root, &["worktree", "remove", &path]) {
        if error.contains("is not a working tree") {
            let _ = tree_git(&tree.git_root, &["worktree", "prune"]);
            debug(&format!("removeAgentWorktree: git's registration no longer matches {path} ({error}) \u{2014} left the directory in place"));
            return Removal::LeftInPlace;
        }
        debug(&format!("removeAgentWorktree: removal failed, kept {path}: {error}"));
        return Removal::Failed;
    }
    debug(&format!("Removed agent worktree at: {path}"));
    if checked_out.as_deref() != Some(tree.branch.as_str()) {
        debug(&format!(
            "removeAgentWorktree: kept branch {} \u{2014} not the checked-out branch ({}), so no safety check ever verified it",
            tree.branch,
            checked_out.as_deref().unwrap_or("detached or dir gone")
        ));
        return Removal::Removed;
    }
    if let Err(error) = tree_git(&tree.git_root, &["branch", "-D", "--end-of-options", &tree.branch]) {
        debug(&format!("Could not delete agent worktree branch: {error}"));
    }
    Removal::Removed
}

enum Event {
    Key(u8),
    Interrupt(&'static str),
    Hangup,
    ChildLine { session: String, line: String },
    ChildStderr { session: String, line: String },
    ChildExit { session: String, status: &'static str },
    Title { session: String, title: String, expected: Option<String> },
    Status(String),
}

struct Child {
    work_id: String,
    token: String,
    started: Instant,
    pid: Option<u32>,
    stdin: Option<tokio::process::ChildStdin>,
    stderr_tail: Vec<String>,
    activities: Vec<Activity>,
    killed: bool,
    titled: bool,
    display_id: String,
}

struct Ctx {
    api: Api,
    base: String,
    cwd: PathBuf,
    opts: Options,
    environment: String,
    secret: String,
    spawn_mode: SpawnMode,
    capacity: usize,
    owner: Option<(String, Option<String>)>,
    display: Display,
    children: HashMap<String, Child>,
    completed_work: HashSet<String>,
    unsupported_work: HashSet<String>,
    background: Vec<tokio::task::JoinHandle<()>>,
    events: mpsc::UnboundedSender<Event>,
    initial_session: Option<String>,
    preserve: bool,
    owns_pointer: bool,
    fatal: bool,
    ticking: bool,
    shown_idle: bool,
    stop: Arc<tokio::sync::Notify>,
    stopping: bool,
    signalled: bool,
    worktrees: HashMap<String, SessionWorktree>,
}

fn plugin_sandbox_exception(plan: Option<&str>, managed: Option<&Value>, unreadable: bool) -> Result<(), &'static str> {
    if unreadable {
        return Err("Your admin's settings couldn't be read.");
    }
    match managed {
        Some(Value::Bool(true)) => Ok(()),
        Some(_) => Err("Your admin requires a sandbox, so --dangerously-skip-sandbox can't be used (remoteTools.allowWithoutSandbox in managed settings)."),
        None if matches!(plan, Some("pro" | "max" | "free")) => Ok(()),
        None => Err("On a Team or Enterprise plan, your admin has to allow that first."),
    }
}

fn plugin_host_refusal(args: &[String]) -> Option<&'static str> {
    let index = args.iter().position(|arg| arg == "--only-plugins" || arg.starts_with("--only-plugins="))?;
    let plugins = args[index].strip_prefix("--only-plugins=").or_else(|| args.get(index + 1).map(String::as_str));
    if plugins.is_none_or(|names| names.split(',').any(|name| name.trim().is_empty() || name.starts_with('-'))) {
        return Some("Usage: claude remote-control --only-plugins <plugin>[,<plugin>], plugins of your claude.ai catalog (or <plugin>@claudeai-<marketplace>), with no other option but --here, --config claude-science.work_folder=<folder>, --switch-account, and --stop");
    }
    if cfg!(windows) {
        return Some("--only-plugins does not work on Windows.");
    }
    if args.iter().any(|arg| arg == "--dangerously-skip-sandbox") {
        let policy = crate::managed_settings::resolve();
        let managed = policy.as_ref().and_then(|doc| doc.get("remoteTools")).and_then(|tools| tools.get("allowWithoutSandbox"));
        let account = crate::oauth::load();
        if let Err(reason) = plugin_sandbox_exception(
            account.as_ref().and_then(|login| login.subscription_type.as_deref()),
            managed, crate::managed_settings::policy_unreadable(),
        ) {
            return Some(reason);
        }
    }
    // A normal Remote Control host would expose more than the selected plugins.
    Some("No MCP server of these plugins can be offered here: they are off, or not allowed.")
}

pub async fn run(args: &[String]) -> i32 {
    if let Some(reason) = plugin_host_refusal(args) {
        console_error!("{reason}");
        return 1;
    }
    let mut opts = match parse_args(args) {
        Ok(opts) => opts,
        Err(error) => {
            console_error!("Error: {error}");
            return 1;
        }
    };
    if let Some(mode) = &opts.permission_mode {
        if !PERMISSION_MODES.contains(&mode.as_str()) {
            let shown: Vec<&str> = PERMISSION_MODES.iter().map(|m| if *m == "default" { "manual" } else { m }).collect();
            console_error!("Error: Invalid permission mode '{mode}'. Valid modes: {}", shown.join(", "));
            return 1;
        }
    }
    if opts.allow_unattended && (!stdin_tty() || !stdout_tty() || std::env::var("CLAUDE_CODE_CHILD_SESSION").is_ok()) {
        console_error!("Error: --allow-unattended-tool-calls needs you at a terminal: it cannot start from a script, a pipe, or a Claude Code session.");
        return 1;
    }
    if let Some(prefix) = &opts.name_prefix {
        // SAFETY: still single-threaded with respect to environment access;
        // nothing else reads or writes the environment concurrently here.
        unsafe { std::env::set_var("CLAUDE_REMOTE_CONTROL_SESSION_NAME_PREFIX", prefix) };
    }
    if let Some(path) = &opts.debug_file {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            if let Ok(mut slot) = DEBUG_FILE.lock() {
                *slot = Some(file);
            }
        }
    }
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{}", include_str!("../../assets/subhelp/remote_control.txt"));
        return 0;
    }
    if let Some(value) = opts.settings.clone() {
        match pin_settings_file(args, &value) {
            Ok((file, binding)) => {
                opts.settings_file = Some(file);
                opts.settings_binding = Some(binding);
            }
            Err(message) => {
                console_error!("{message}");
                return 1;
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    if let Err(message) = super::trust_dialog::ensure_trusted(&cwd) {
        console_error!("{message}");
        return 1;
    }
    if api::access_token().await.is_none() {
        console_error!("Error: You must be logged in to use Remote Control.\n\nRemote Control is only available with claude.ai subscriptions. Run `claude auth login` to sign in with your claude.ai account.");
        return 1;
    }
    if config::read_global_root().bool_at("remoteDialogSeen") != Some(true) {
        println!(
            "\nTake this session with you and pick up right where you left off on any device.\nOpen the Code tab in the Claude mobile app, visit claude.ai/code in a browser,\nor ask Claude to work in this folder from one of your projects on claude.ai.\n\nThe session keeps running on this machine. Use your other devices as a remote\ncontrol · ctrl+c to stop\n"
        );
        let Some(answer) = question("Enable Remote Control? (y/n) ") else {
            let at = if stdin_tty() { "" } else { " at a terminal" };
            return unanswered("Enable Remote Control?", &format!("Run `claude remote-control`{at} and answer y once; it won't ask again."));
        };
        let answer = answer.to_lowercase();
        if answer != "y" && answer != "yes" {
            return 0;
        }
        config::set_global_setting("remoteDialogSeen", Value::Bool(true));
    }
    let mut resume_session = opts.session_id.clone();
    let mut resume_dir: Option<PathBuf> = None;
    if opts.continue_session {
        match read_pointer(&cwd, None) {
            Some(pointer) => {
                let minutes = (pointer.age_ms as f64 / 60_000.0).round() as u128;
                let age = if minutes < 60 { format!("{minutes}m") } else { format!("{}h", (minutes as f64 / 60.0).round() as u128) };
                console_error!("Resuming session {} ({age} ago)\u{2026}", pointer.session_id);
                resume_session = Some(pointer.session_id.clone());
                resume_dir = Some(cwd.clone());
            }
            None => {
                console_error!("Error: No recent session found in this directory or its worktrees. Run `claude remote-control` to start a new one.");
                return 1;
            }
        }
    }
    let base = std::env::var("CLAUDE_BRIDGE_BASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://api.anthropic.com".to_string());
    if base.starts_with("http://") && !base.contains("localhost") && !base.contains("127.0.0.1") {
        console_error!("Error: Remote Control base URL uses HTTP. Only HTTPS or localhost HTTP is allowed.");
        return 1;
    }
    let git = git_evidence(&cwd);
    let worktree_possible = git.is_git;
    let project_key = config::project_config_key(&cwd);
    let mut saved = config::read_global_root()
        .get("projects")
        .and_then(|projects| projects.get(&project_key))
        .and_then(|project| project.get("remoteControlSpawnMode"))
        .and_then(Value::as_str)
        .and_then(SpawnMode::parse_saved);
    if saved == Some(SpawnMode::Worktree) && !worktree_possible {
        console_error!("Warning: Saved spawn mode is worktree but this directory is not a git repository. Falling back to same-dir.");
        saved = None;
        config::set_global_path(&["projects", &project_key, "remoteControlSpawnMode"], None);
    }
    if saved.is_none() && worktree_possible && opts.spawn.is_none() && resume_session.is_none() && stdin_tty() && stdout_tty() {
        println!(
            "\nRemote Control lets you start new sessions in this project from claude.ai/code or the Claude mobile app. Learn more: https://code.claude.com/docs/en/remote-control\n\nSpawn mode for this project:\n  [1] same-dir \u{2014} sessions share the current directory (default)\n  [2] worktree \u{2014} each session gets an isolated git worktree\n\nYou can change this later, or set it with --spawn=same-dir or --spawn=worktree.\n"
        );
        let Some(answer) = question("Choose [1/2] (default: 1): ") else {
            return unanswered("Choose [1/2] (default: 1):", "You can run `claude remote-control` and choose, or pass --spawn=same-dir or --spawn=worktree.");
        };
        let chosen = if answer.trim() == "2" { SpawnMode::Worktree } else { SpawnMode::SameDir };
        config::set_global_path(&["projects", &project_key, "remoteControlSpawnMode"], Some(Value::String(chosen.name().into())));
        saved = Some(chosen);
    }
    let (spawn_mode, source) = if resume_session.is_some() {
        (SpawnMode::SingleSession, "resume")
    } else if let Some(mode) = opts.spawn {
        (mode, "flag")
    } else if let Some(mode) = saved {
        (mode, "saved")
    } else {
        (SpawnMode::SameDir, "gate_default")
    };
    if source == "saved" && worktree_possible {
        let hint = if stdin_tty() && stdout_tty() { "; press w to change" } else { "" };
        println!("Spawn mode: {} (saved for this folder{hint})", spawn_mode.name());
    }
    let capacity = if spawn_mode == SpawnMode::SingleSession { 1 } else { opts.capacity.unwrap_or(DEFAULT_CAPACITY) };
    let create_in_dir = opts.create_session_in_dir.unwrap_or(true);

    let mut reuse_env: Option<String> = None;
    let mut prior_session: Option<String> = None;
    let mut pointer_held_elsewhere = false;
    let reuse = environment_reuse();
    if resume_session.is_none() && create_in_dir {
        if let Some(pointer) = read_pointer(&cwd, Some(&reuse)) {
            if same_process(&pointer) {
                pointer_held_elsewhere = true;
                debug(&format!(
                    "[bridge:init] Pointer writer pid {} still running; registering a fresh env and deferring pointer write",
                    pointer.pid.unwrap_or(0)
                ));
            } else if pointer_from_elsewhere(&pointer, &cwd, &reuse) {
                debug("[bridge:init] The pointer names an environment of another folder or machine id; registering a fresh env");
            } else if pointer.source == "standalone" {
                reuse_env = Some(pointer.environment_id.clone());
                if !pointer.session_id.is_empty() {
                    prior_session = Some(pointer.session_id.clone());
                }
                debug(&format!(
                    "[bridge:init] Found prior environment {} in pointer (ageMs={}); requesting reuse on registration",
                    pointer.environment_id, pointer.age_ms
                ));
            }
        }
    }
    if spawn_mode == SpawnMode::Worktree && !worktree_possible {
        console_error!("Error: Worktree mode requires a git repository or WorktreeCreate hooks configured. Use --spawn=session for single-session mode.");
        return 1;
    }
    if opts.allow_unattended {
        console_error!("Cloud sessions cannot use this folder: --allow-unattended-tool-calls could not start. Remote Control runs without it.");
    }
    let api = Api::new(&base);
    let mut resume_env: Option<String> = None;
    if let Some(id) = resume_session.clone() {
        if let Some(pointer) = read_pointer(resume_dir.as_deref().unwrap_or(&cwd), Some(&reuse)) {
            if pointer.pid.is_some_and(|pid| pid != std::process::id()) && same_process(&pointer) {
                if api::same_session(&pointer.session_id, &id) {
                    console_error!(
                        "Error: Session {id} is already being served by another `claude remote-control` instance (pid {}) in {}. Use that terminal, or stop it first.",
                        pointer.pid.unwrap_or(0),
                        cwd.display()
                    );
                    return 1;
                }
                pointer_held_elsewhere = true;
            }
        }
        if !safe_id(&id) {
            console_error!("Error: Invalid session ID \"{id}\". Session IDs must not contain unsafe characters.");
            return 1;
        }
        match api::get_session(&base, &id).await {
            Ok(session) => {
                let Some(env) = session.non_empty_str("environment_id") else {
                    if resume_dir.is_some() {
                        clear_pointer(&cwd);
                    }
                    console_error!("Error: Session {id} has no environment_id. It may never have been attached to a bridge.");
                    return 1;
                };
                resume_env = Some(env.to_string());
                debug(&format!("[bridge:init] Resuming session {id} on environment {env}"));
            }
            Err(status) => {
                let not_found = status == Some(404);
                if not_found && resume_dir.is_some() {
                    clear_pointer(&cwd);
                }
                if not_found {
                    console_error!("Error: Session {id} not found. It may have been archived or expired.");
                } else {
                    console_error!("Error: Could not reach the server to look up session {id}. Check your network or run `claude /login`, then try again.");
                }
                return 1;
            }
        }
    }
    let requested_env = resume_env.clone().or(reuse_env.clone());
    let machine_name = super::host_name();
    let machine = machine_id();
    let bridge_id = uuid::Uuid::new_v4().to_string();
    debug(&format!(
        "[bridge:init] bridgeId={bridge_id}{} dir={} branch={} gitRepoUrl={} machine={machine_name}",
        requested_env.as_deref().map(|e| format!(" reuseEnvironmentId={e}")).unwrap_or_default(),
        cwd.display(),
        git.branch,
        git.repo_url.as_deref().unwrap_or("null")
    ));
    debug(&format!("[bridge:init] apiBaseUrl={base} sessionIngressUrl={base}"));
    let mut body = json!({
        "machine_name": machine_name,
        "machine_id": machine,
        "directory": cwd.to_string_lossy(),
        "branch": git.branch,
        "git_repo_url": git.repo_url,
        "max_sessions": capacity,
        "metadata": {"worker_type": "claude_code", "machine_id": machine},
    });
    if let Some(env) = &requested_env {
        body["metadata"]["tool_host"] = json!("");
        body["metadata"]["tool_host_cc_version"] = json!("");
        body["metadata"]["tool_host_platform"] = json!("");
        body["metadata"]["tool_host_blocker"] = json!("");
        body["environment_id"] = json!(env);
    }
    debug(&format!("[bridge:api] POST /v1/environments/bridge bridgeId={bridge_id}"));
    let registered = match api.register(&body).await {
        Ok(registered) => registered,
        Err(error) => {
            let message = if error.status == 404 {
                "Remote Control environments are not available for your account.".to_string()
            } else if error.status != 401 && error.expired() {
                format!("Error: {}", reconnect_hint(&error.message))
            } else {
                format!("Error: {}", error.message)
            };
            let interactive = stdin_tty();
            let wait = if !interactive && error.status != 0 { jitter(60_000) } else { 0 };
            if wait > 0 {
                console_error!("{message}\nExiting in about {} seconds.", (wait as f64 / 1000.0).round() as u64);
                tokio::time::sleep(Duration::from_millis(wait)).await;
            } else {
                console_error!("{message}");
            }
            return EXIT_UNREGISTERED;
        }
    };
    let environment = registered.str_at("environment_id").unwrap_or_default().to_string();
    let secret = registered.str_at("environment_secret").unwrap_or_default().to_string();
    debug(&format!("[bridge:api] POST /v1/environments/bridge -> 200 environment_id={environment}"));

    let mut preserve = false;
    let mut owns_pointer = false;
    let mut adopted: Option<String> = None;
    if let Some(requested) = reuse_env.as_ref().filter(|_| resume_session.is_none()) {
        if &environment != requested {
            debug(&format!("Bridge env reuse mismatch: requested {requested}, backend returned {environment}."));
            eprintln!("Warning: Could not reuse the previous environment. Existing claude.ai/code sessions from the previous run will not reconnect.");
            clear_pointer(&cwd);
        } else {
            preserve = write_pointer(&cwd, prior_session.as_deref().unwrap_or(""), &environment);
            owns_pointer = preserve;
            if let Some(session) = prior_session.clone() {
                let code = api::code_session_form(&session);
                let candidates = if code == session { vec![session.clone()] } else { vec![session.clone(), code] };
                let mut all_fatal = true;
                for candidate in candidates {
                    match api.reconnect_session(&environment, &candidate).await {
                        Ok(()) => {
                            debug(&format!("[bridge:init] Adopted session {candidate} re-queued via bridge/reconnect"));
                            adopted = Some(session.clone());
                            break;
                        }
                        Err(error) => {
                            if error.status == 0 {
                                all_fatal = false;
                            }
                            debug(&format!("[bridge:init] reconnectSession({candidate}) failed: {error}"));
                        }
                    }
                }
                if adopted.is_none() && !all_fatal {
                    adopted = Some(session);
                }
            }
        }
    }
    let mut resumed: Option<String> = None;
    if let Some(id) = resume_session.clone() {
        if resume_env.as_deref().is_some_and(|env| env != environment) {
            debug(&format!(
                "Bridge resume env mismatch: requested {}, backend returned {environment}. Falling back to fresh session.",
                resume_env.as_deref().unwrap_or_default()
            ));
            eprintln!("Warning: Could not resume session {id} \u{2014} its environment has expired. Creating a fresh session instead.");
        } else {
            let code = api::code_session_form(&id);
            let candidates = if code == id { vec![id.clone()] } else { vec![id.clone(), code] };
            let mut last: Option<BridgeError> = None;
            for candidate in candidates {
                match api.reconnect_session(&environment, &candidate).await {
                    Ok(()) => {
                        debug(&format!("[bridge:init] Session {candidate} re-queued via bridge/reconnect"));
                        resumed = Some(id.clone());
                        preserve = true;
                        owns_pointer = false;
                        last = None;
                        break;
                    }
                    Err(error) => {
                        debug(&format!("[bridge:init] reconnectSession({candidate}) failed: {error}"));
                        last = Some(error);
                    }
                }
            }
            if let Some(error) = last {
                if error.status != 0 && resume_dir.is_some() {
                    clear_pointer(&cwd);
                }
                if error.status != 0 {
                    if error.status != 401 && error.expired() {
                        console_error!("Error: {}", reconnect_hint(&error.message));
                    } else {
                        console_error!("Error: {}", error.message);
                    }
                } else {
                    console_error!("Error: Failed to reconnect session {id}: {}\nThe session may still be resumable \u{2014} try running the same command again.", error.message);
                }
                return 1;
            }
        }
    }
    debug(&format!("[bridge:init] Registered, server environmentId={environment}"));

    let owner = match api::access_token().await {
        Some(token) => api::validate_owner(&base, &token).await,
        None => None,
    };
    if owner.is_none() {
        debug("[bridge:owner-pin] daemon owner not declared: no bootstrap stamp, and the daemon credential is absent or was not attributed by the server in time \u{2014} spawned sessions run the unverified inbox path");
    }

    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<Event>();
    let mut display = Display::new(opts.verbose);
    let repo_name = git
        .repo_url
        .as_deref()
        .and_then(crate::cloud::github_repo)
        .and_then(|r| r.rsplit('/').next().map(str::to_string))
        .unwrap_or_else(|| cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    display.repo = repo_name;
    display.branch = if git.is_git { git.branch.clone() } else { String::new() };
    let toggle = spawn_mode != SpawnMode::SingleSession && worktree_possible;
    if toggle {
        display.toggle_mode = Some(spawn_mode);
        display.spawn_mode = spawn_mode;
    }

    let raw = if stdin_tty() && stdout_tty() { RawMode::enable() } else { None };
    if raw.is_some() {
        let tx = events_tx.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 64];
            let mut stdin = std::io::stdin();
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(Event::Key(buf[0])).is_err() {
                            break;
                        }
                        let _ = n;
                    }
                }
            }
        });
    }
    #[cfg(unix)]
    for (kind, name) in [
        (tokio::signal::unix::SignalKind::interrupt(), "SIGINT"),
        (tokio::signal::unix::SignalKind::terminate(), "SIGTERM"),
        (tokio::signal::unix::SignalKind::hangup(), "SIGHUP"),
    ] {
        if let Ok(mut signal) = tokio::signal::unix::signal(kind) {
            let tx = events_tx.clone();
            tokio::spawn(async move {
                while signal.recv().await.is_some() {
                    let event = if name == "SIGHUP" { Event::Hangup } else { Event::Interrupt(name) };
                    if tx.send(event).is_err() {
                        break;
                    }
                }
            });
        }
    }
    #[cfg(windows)]
    {
        if let Ok(mut signal) = tokio::signal::windows::ctrl_c() {
            let tx = events_tx.clone();
            tokio::spawn(async move {
                while signal.recv().await.is_some() {
                    if tx.send(Event::Interrupt("SIGINT")).is_err() {
                        break;
                    }
                }
            });
        }
        if let Ok(mut signal) = tokio::signal::windows::ctrl_close() {
            let tx = events_tx.clone();
            tokio::spawn(async move {
                while signal.recv().await.is_some() {
                    if tx.send(Event::Hangup).is_err() {
                        break;
                    }
                }
            });
        }
    }

    let mut initial = resumed.clone().or(adopted.clone());
    if create_in_dir && resumed.is_none() && adopted.is_none() {
        let title = opts.name.clone().unwrap_or_else(super::default_session_title);
        let (sources, outcomes) = git_session_context(&git);
        let mut events = Vec::new();
        if let Some(mode) = &opts.permission_mode {
            events.push(json!({"type": "event", "data": {"type": "control_request", "request_id": format!("set-mode-{}", uuid::Uuid::new_v4()), "request": {"subtype": "set_permission_mode", "mode": mode}}}));
        }
        let body = json!({
            "title": title,
            "environment_id": environment,
            "events": events,
            "tags": ["remote-control-cli", format!("machine-id:{machine}")],
            "config": {
                "sources": sources,
                "outcomes": outcomes,
                "model": session_model(&cwd),
                "cwd": cwd.to_string_lossy(),
                "reuse_outcome_branches": true,
            },
        });
        match api::create_session(&base, &body).await {
            Some(id) => {
                debug(&format!("[bridge:init] Created initial session {id}"));
                initial = Some(id);
            }
            None => debug("[bridge:init] Session creation failed (non-fatal)"),
        }
    }
    let pointer_session = initial.clone().or_else(|| {
        if preserve { Some(prior_session.clone().unwrap_or_default()) } else if create_in_dir { Some(String::new()) } else { None }
    });
    if let Some(session) = pointer_session.filter(|_| !pointer_held_elsewhere) {
        if write_pointer(&cwd, &session, &environment) {
            preserve = true;
            owns_pointer = true;
        }
    }

    let mut ctx = Ctx {
        api,
        base: base.clone(),
        cwd: cwd.clone(),
        opts,
        environment,
        secret,
        spawn_mode,
        capacity,
        owner,
        display,
        children: HashMap::new(),
        completed_work: HashSet::new(),
        unsupported_work: HashSet::new(),
        background: Vec::new(),
        events: events_tx.clone(),
        initial_session: initial.clone(),
        preserve,
        owns_pointer,
        fatal: false,
        ticking: false,
        shown_idle: false,
        stop: Arc::new(tokio::sync::Notify::new()),
        stopping: false,
        signalled: false,
        worktrees: HashMap::new(),
    };
    out("\n");
    debug(&format!(
        "[bridge:work] Starting poll loop spawnMode={} maxSessions={capacity} environmentId={}",
        spawn_mode.name(),
        ctx.environment
    ));
    ctx.display.banner(&ctx.environment.clone(), spawn_mode, capacity);
    ctx.display.capacity = capacity;
    ctx.display.spawn_mode = spawn_mode;
    ctx.display.active = 0;
    if let Some(session) = initial.clone() {
        ctx.display.attached(&session);
    } else {
        ctx.ticking = true;
    }
    let mut ticker = tokio::time::interval(STATUS_TICK);
    ticker.tick().await;
    if initial.is_none() {
        ctx.tick();
    }
    ctx.display.qr_ready();
    let mut backoff = Backoff::default();
    let mut next_poll = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(next_poll), if !ctx.stopping => {
                let wait = ctx.poll_once(&mut backoff).await;
                match wait {
                    Some(wait) => next_poll = tokio::time::Instant::now() + wait,
                    None => ctx.stopping = true,
                }
            }
            event = events_rx.recv() => {
                let Some(event) = event else { break };
                ctx.handle(event).await;
            }
            _ = ticker.tick(), if ctx.ticking => ctx.tick(),
        }
        if ctx.stopping {
            break;
        }
        ctx.display.qr_ready();
    }
    let code = ctx.shutdown(&mut events_rx).await;
    drop(raw);
    code
}

fn reconnect_hint(message: &str) -> String {
    let trimmed = message.trim_end();
    let trimmed = trimmed.strip_suffix(['.', '!', '?']).unwrap_or(trimmed);
    format!("{trimmed}. Re-run `claude remote-control` to reconnect.")
}

#[derive(Default)]
struct Backoff {
    conn_delay: u64,
    general_delay: u64,
    conn_since: Option<Instant>,
    general_since: Option<Instant>,
    disconnected_at: Option<Instant>,
    last_failure: Option<std::time::SystemTime>,
}

const SLEEP_GAP_MS: u128 = 2 * 120_000;

impl Backoff {
    fn note_failure(&mut self, now: std::time::SystemTime) -> Option<u128> {
        let gap = self.last_failure.and_then(|last| now.duration_since(last).ok()).map(|gap| gap.as_millis()).filter(|gap| *gap > SLEEP_GAP_MS);
        if gap.is_some() {
            self.conn_since = None;
            self.conn_delay = 0;
            self.general_since = None;
            self.general_delay = 0;
        }
        self.last_failure = Some(now);
        gap
    }
}

fn jitter(ms: u64) -> u64 {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let unit = (nanos % 1000) as f64 / 1000.0;
    let value = ms as f64 + ms as f64 * 0.25 * (2.0 * unit - 1.0);
    value.max(0.0) as u64
}

impl Ctx {
    fn poll_setting(key: &str, default: u64) -> u64 {
        config::growthbook_feature("tengu_bridge_poll_interval_config")
            .and_then(|c| c.get(key).and_then(Value::as_u64))
            .unwrap_or(default)
    }

    fn at_capacity_interval() -> u64 {
        Self::poll_setting("multisession_poll_interval_ms_at_capacity", 600_000)
    }

    fn poll_interval(&self) -> u64 {
        if self.children.len() >= self.capacity {
            Self::at_capacity_interval()
        } else if self.children.is_empty() {
            Self::poll_setting("multisession_poll_interval_ms_not_at_capacity", 2000)
        } else {
            Self::poll_setting("multisession_poll_interval_ms_partial_capacity", 2000)
        }
    }

    fn reclaim_ms(&self) -> u64 {
        Self::poll_setting("reclaim_older_than_ms", 5000)
    }

    async fn poll_once(&mut self, backoff: &mut Backoff) -> Option<Duration> {
        let interval = self.poll_interval();
        let result = self.api.poll(&self.environment, &self.secret, self.reclaim_ms(), interval).await;
        let item = match result {
            Ok(item) => {
                if let Some(since) = backoff.disconnected_at.take() {
                    let ms = since.elapsed().as_millis();
                    self.display.log_reconnected(ms);
                    debug(&format!("[bridge:poll] Reconnected after {}", duration(ms)));
                }
                *backoff = Backoff::default();
                item
            }
            Err(error) => return self.poll_failed(error, backoff),
        };
        let Some(work) = item else {
            return Some(Duration::from_millis(self.poll_interval()));
        };
        // Capacity as it stood when the item arrived: a full bridge waits out
        // the at-capacity interval, otherwise the next poll follows at once
        // (a second later for an item it skips).
        let at_capacity = self.children.len() >= self.capacity;
        let pause = self.handle_work(work).await;
        Some(if at_capacity { Duration::from_millis(Self::at_capacity_interval()) } else { pause })
    }

    fn poll_failed(&mut self, error: BridgeError, backoff: &mut Backoff) -> Option<Duration> {
        if error.status != 0 && error.status != 429 && error.status < 500 {
            debug(&format!("[bridge:work] Fatal bridge error: {}", error.message));
            if error.status != 401 && error.expired() {
                self.display.log_status(&reconnect_hint(&error.message));
            } else if error.gone() && !error.expired() {
                self.display.log_status("This environment was cleaned up while the machine was offline and can't be resumed.");
                self.display.log_status("Run `claude remote-control` to start a fresh environment.");
                self.owns_pointer_clear();
            } else {
                self.display.log_error(&error.message);
            }
            self.fatal = true;
            return None;
        }
        let now = Instant::now();
        backoff.disconnected_at.get_or_insert(now);
        if let Some(gap) = backoff.note_failure(std::time::SystemTime::now()) {
            debug(&format!("[bridge:work] Detected system sleep ({}s gap), resetting error budget", (gap as f64 / 1000.0).round() as u64));
        }
        let connection = error.status == 0;
        let (delay, elapsed_ms) = if connection {
            let since = *backoff.conn_since.get_or_insert(now);
            backoff.general_since = None;
            backoff.general_delay = 0;
            let elapsed = since.elapsed().as_millis() as u64;
            if elapsed >= 600_000 {
                self.display.log_error(&format!("Server unreachable for {} minutes, giving up.", elapsed / 60_000));
                self.fatal = true;
                return None;
            }
            backoff.conn_delay = if backoff.conn_delay == 0 { 2000 } else { (backoff.conn_delay * 2).min(120_000) };
            (jitter(backoff.conn_delay), elapsed)
        } else {
            let since = *backoff.general_since.get_or_insert(now);
            backoff.conn_since = None;
            backoff.conn_delay = 0;
            let elapsed = since.elapsed().as_millis() as u64;
            if elapsed >= 600_000 {
                self.display.log_error(&format!("Persistent errors for {} minutes, giving up.", elapsed / 60_000));
                self.fatal = true;
                return None;
            }
            backoff.general_delay = if backoff.general_delay == 0 { 500 } else { (backoff.general_delay * 2).min(30_000) };
            (jitter(backoff.general_delay), elapsed)
        };
        let label = seconds_label(delay);
        if connection {
            self.display.log_verbose(&format!("Connection error, retrying in {label} ({}s elapsed): {}", elapsed_ms / 1000, error.message));
        } else {
            self.display.log_verbose(&format!("Poll failed, retrying in {label} ({}s elapsed): {}", elapsed_ms / 1000, error.message));
        }
        self.display.reconnecting(label, duration(elapsed_ms as u128));
        Some(Duration::from_millis(delay))
    }

    fn session_may_return(&self) -> bool {
        self.preserve && !self.fatal
    }

    fn owns_pointer_clear(&mut self) {
        if self.owns_pointer {
            clear_pointer(&self.cwd);
        }
    }

    async fn handle_work(&mut self, work: Value) -> Duration {
        let work_id = work.str_at("id").unwrap_or_default().to_string();
        let kind = work.pointer("/data/type").and_then(Value::as_str).unwrap_or_default().to_string();
        debug(&format!(
            "[bridge:api] GET .../work/poll -> 200 workId={work_id} type={kind}{}",
            work.pointer("/data/id").and_then(Value::as_str).map(|id| format!(" sessionId={id}")).unwrap_or_default()
        ));
        if work.pointer("/data/mode").is_some_and(|m| !m.is_null()) {
            if !self.unsupported_work.insert(work_id.clone()) {
                return Duration::from_secs(1);
            }
            debug(&format!("[bridge:work] Stopping work item with an unsupported mode workId={work_id}"));
            self.stop_work_retrying(work_id);
            return Duration::ZERO;
        }
        if self.completed_work.contains(&work_id) {
            debug(&format!("[bridge:work] Skipping already-completed workId={work_id}"));
            return Duration::from_secs(1);
        }
        let secret = match decode_secret(work.str_at("secret").unwrap_or_default()) {
            Ok(secret) => secret,
            Err(reason) => {
                self.display.log_error(&format!("Failed to decode work secret for workId={work_id}: {reason}"));
                self.completed_work.insert(work_id.clone());
                self.stop_work_retrying(work_id);
                return Duration::ZERO;
            }
        };
        let ack = |api: &Api, environment: String, work_id: String, token: String| {
            let api = Api::new(&api.base);
            async move {
                debug(&format!("[bridge:work] Acknowledging workId={work_id}"));
                if let Err(error) = api.acknowledge(&environment, &work_id, &token).await {
                    debug(&format!("[bridge:work] Acknowledge failed workId={work_id}: {error}"));
                }
            }
        };
        match kind.as_str() {
            "healthcheck" => {
                ack(&self.api, self.environment.clone(), work_id.clone(), secret.session_ingress_token.clone()).await;
                debug("[bridge:work] Healthcheck received");
                self.display.log_verbose("Healthcheck received");
            }
            "session" => {
                let session = work.pointer("/data/id").and_then(Value::as_str).unwrap_or_default().to_string();
                if !safe_id(&session) {
                    ack(&self.api, self.environment.clone(), work_id.clone(), secret.session_ingress_token.clone()).await;
                    self.display.log_error(&format!("Invalid session_id received: {session}"));
                    return Duration::ZERO;
                }
                if let Some(child) = self.children.get_mut(&session) {
                    child.work_id = work_id.clone();
                    child.token = secret.session_ingress_token.clone();
                    if let Some(stdin) = child.stdin.as_mut() {
                        use tokio::io::AsyncWriteExt;
                        let line = json!({"type": "update_environment_variables", "variables": {"CLAUDE_CODE_SESSION_ACCESS_TOKEN": secret.session_ingress_token}});
                        let _ = stdin.write_all(format!("{line}\n").as_bytes()).await;
                    }
                    debug(&format!("[bridge:work] Updated access token for existing sessionId={session} workId={work_id}"));
                    ack(&self.api, self.environment.clone(), work_id, secret.session_ingress_token).await;
                    return Duration::ZERO;
                }
                if self.children.len() >= self.capacity {
                    debug(&format!(
                        "[bridge:work] At capacity ({}/{}), cannot spawn new session for workId={work_id}",
                        self.children.len(),
                        self.capacity
                    ));
                    return Duration::ZERO;
                }
                ack(&self.api, self.environment.clone(), work_id.clone(), secret.session_ingress_token.clone()).await;
                self.start_session(session, work_id, secret).await;
            }
            other => {
                ack(&self.api, self.environment.clone(), work_id, secret.session_ingress_token).await;
                debug(&format!("[bridge:work] Unknown work type: {other}, skipping"));
            }
        }
        Duration::ZERO
    }

    async fn start_session(&mut self, session: String, work_id: String, secret: WorkSecret) {
        let sdk_url = api::sdk_url(&self.base, &session);
        let mut epoch = None;
        for attempt in 1..=2 {
            match api::register_worker(&sdk_url, &secret.session_ingress_token).await {
                Ok(value) => {
                    debug(&format!("[bridge:session] CCR v2: registered worker sessionId={session} epoch={value} attempt={attempt}"));
                    epoch = Some(value);
                    break;
                }
                Err(error) => {
                    if attempt < 2 {
                        debug(&format!("[bridge:session] CCR v2: registerWorker attempt {attempt} failed, retrying: {error}"));
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    self.display.log_error(&format!("CCR v2 worker registration failed for session {session}: {error}"));
                    self.completed_work.insert(work_id.clone());
                    self.stop_work_retrying(work_id);
                    return;
                }
            }
        }
        let Some(epoch) = epoch else { return };
        let display_id = api::session_form(&session);
        // The session's record (its tags), read once more after a short
        // pause when the first read fails.
        if api::get_code_session(&self.base, &session).await.is_err() {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = api::get_code_session(&self.base, &session).await;
        }
        let mut dir = self.cwd.clone();
        let initial = self.initial_session.as_deref().is_some_and(|initial| same_session(&session, initial));
        if self.spawn_mode == SpawnMode::Worktree && !initial {
            match session_worktree(&self.cwd, &session) {
                Ok(tree) => {
                    debug(&format!("[bridge:session] Created worktree for sessionId={session} at {}", tree.path.display()));
                    dir = tree.path.clone();
                    self.worktrees.insert(session.clone(), tree);
                }
                Err(error) => {
                    self.display.log_error(&format!("Failed to create worktree for session {session}: {error}"));
                    debug(&format!("Worktree creation failed for session {session}: {error}"));
                    self.completed_work.insert(work_id.clone());
                    self.stop_work_retrying(work_id);
                    return;
                }
            }
        }
        debug(&format!("[bridge:session] Spawning sessionId={session} sdkUrl={sdk_url}"));
        let child_debug = self.opts.debug_file.as_ref().map(|path| {
            let text = path.to_string_lossy().into_owned();
            let id = file_safe(&session);
            match text.rfind('.') {
                Some(dot) if dot > 0 => format!("{}-{id}{}", &text[..dot], &text[dot..]),
                _ => format!("{text}-{id}"),
            }
        });
        let child_debug = child_debug.or_else(|| {
            self.opts.verbose.then(|| std::env::temp_dir().join(format!("bridge-session-{}.log", file_safe(&session))).to_string_lossy().into_owned())
        });
        let mut args: Vec<String> = vec![
            "--print".into(),
            "--sdk-url".into(),
            sdk_url.clone(),
            "--session-id".into(),
            session.clone(),
            "--input-format".into(),
            "stream-json".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--replay-user-messages".into(),
            format!("--resume={sdk_url}"),
        ];
        if self.opts.verbose {
            args.push("--verbose".into());
        }
        if let Some(path) = &child_debug {
            args.push("--debug-file".into());
            args.push(path.clone());
        }
        if let Some(mode) = &self.opts.permission_mode {
            args.push("--permission-mode".into());
            args.push(mode.clone());
        }
        if let Some(chrome) = self.opts.chrome {
            args.push(if chrome { "--chrome".into() } else { "--no-chrome".into() });
        }
        if let Some(file) = &self.opts.settings_file {
            args.push(format!("--settings={file}"));
        }
        args.extend(secret.claude_code_args.iter().cloned());
        debug(&format!("[bridge:session] Child args: {}", args.join(" ")));
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("claude"));
        let mut command = crate::platform::command_async(&exe);
        command.args(&args).current_dir(&dir).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        for name in CHILD_ENV_STRIP {
            command.env_remove(name);
        }
        command.env("CLAUDE_CODE_ENVIRONMENT_KIND", "bridge");
        if let Some(base) = self.worktrees.get(&session).and_then(|tree| tree.head.as_deref()) {
            command.env("CLAUDE_CODE_BASE_REF", base);
        }
        command.env("CLAUDE_CODE_SESSION_ACCESS_TOKEN", &secret.session_ingress_token);
        command.env("CLAUDE_CODE_WORKER_EPOCH", epoch.to_string());
        match &self.opts.settings_binding {
            Some(binding) => command.env(super::settings_binding::VARIABLE, binding),
            None => command.env_remove(super::settings_binding::VARIABLE),
        };
        if epoch > 1 {
            command.env("CLAUDE_CODE_RESUME_INTERRUPTED_TURN", "1");
        }
        if let Some((account, org)) = &self.owner {
            command.env("CLAUDE_CODE_BRIDGE_OWNER_ACCOUNT_UUID", account);
            if let Some(org) = org {
                command.env("CLAUDE_CODE_BRIDGE_OWNER_ORG_UUID", org);
            }
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                debug(&format!("[bridge:session] sessionId={session} spawn error: {error}"));
                let not_found = error.kind() == std::io::ErrorKind::NotFound;
                let folder_missing = if not_found { folder_missing_within(&dir, FOLDER_CHECK_WAIT).await } else { None };
                let why = spawn_error_text(&error.to_string(), not_found, folder_missing, &dir.display().to_string(), &exe.display().to_string());
                if !self.stopping {
                    self.display.log_session_failed(&session, &why);
                }
                self.completed_work.insert(work_id.clone());
                self.stop_work_retrying(work_id);
                if let Some(tree) = self.worktrees.remove(&session) {
                    let line = settle_worktree(&tree, false, true);
                    self.display.log_status(&line);
                }
                return;
            }
        };
        let pid = child.id();
        debug(&format!("[bridge:session] sessionId={session} pid={}", pid.unwrap_or(0)));
        let transcript = self.opts.debug_file.as_ref().map(|path| {
            path.parent().unwrap_or(Path::new(".")).join(format!("bridge-transcript-{}.jsonl", file_safe(&session)))
        });
        if let Some(stdout) = child.stdout.take() {
            let tx = self.events.clone();
            let id = session.clone();
            let verbose = self.opts.verbose;
            tokio::spawn(async move {
                let mut transcript = transcript.and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(file) = transcript.as_mut() {
                        let _ = writeln!(file, "{line}");
                    }
                    if verbose {
                        eprintln!("{line}");
                    }
                    if tx.send(Event::ChildLine { session: id.clone(), line }).is_err() {
                        break;
                    }
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let tx = self.events.clone();
            let id = session.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if tx.send(Event::ChildStderr { session: id.clone(), line }).is_err() {
                        break;
                    }
                }
            });
        }
        let stdin = child.stdin.take();
        {
            let tx = self.events.clone();
            let id = session.clone();
            tokio::spawn(async move {
                let status = child.wait().await;
                let status = match status {
                    Ok(status) => {
                        #[cfg(unix)]
                        let signal = {
                            use std::os::unix::process::ExitStatusExt;
                            status.signal()
                        };
                        // A Windows exit status carries no signal.
                        #[cfg(not(unix))]
                        let signal: Option<i32> = None;
                        match (status.code(), signal) {
                            (_, Some(sig)) if sig == crate::platform::SIGTERM || sig == crate::platform::SIGINT => "interrupted",
                            (Some(0), _) => "completed",
                            _ => "failed",
                        }
                    }
                    Err(_) => "failed",
                };
                let _ = tx.send(Event::ChildExit { session: id, status });
            });
        }
        self.children.insert(
            session.clone(),
            Child {
                work_id: work_id.clone(),
                token: secret.session_ingress_token.clone(),
                started: Instant::now(),
                pid,
                stdin,
                stderr_tail: Vec::new(),
                activities: Vec::new(),
                killed: false,
                titled: false,
                display_id: display_id.clone(),
            },
        );
        self.display.log_session_start(&session, &format!("Session {session}"));
        if let Some(path) = &child_debug {
            self.display.log_verbose(&format!("Debug log: {path}"));
        }
        self.display.sessions.push((
            display_id.clone(),
            SessionRow { url: session_link(&display_id, Some("cli")), title: None, activity: None },
        ));
        self.ticking = true;
        self.tick();
        self.display.attached(&display_id);
        // The server's title for the session, unless the first prompt names it first.
        let tx = self.events.clone();
        let base = self.base.clone();
        let id = display_id.clone();
        tokio::spawn(async move {
            match api::get_session(&base, &id).await {
                Ok(record) => {
                    if let Some(title) = record.non_empty_str("title") {
                        let _ = tx.send(Event::Title { session: id, title: title.to_string(), expected: None });
                    }
                }
                Err(_) => {}
            }
        });
    }

    fn track(&mut self, task: tokio::task::JoinHandle<()>) {
        self.background.retain(|task| !task.is_finished());
        self.background.push(task);
    }

    fn stop_work_retrying(&mut self, work_id: String) {
        let api = Api::new(&self.api.base);
        let environment = self.environment.clone();
        let secret = self.secret.clone();
        let task = tokio::spawn(async move {
            for attempt in 1..=3 {
                match api.stop_work(&environment, &work_id, &secret, false).await {
                    Ok(()) => {
                        debug(&format!("[bridge:work] stopWork succeeded for workId={work_id} on attempt {attempt}/3"));
                        return;
                    }
                    Err(error) => {
                        if error.gone() {
                            debug(&format!("[bridge:work] stopWork skipped for {work_id} \u{2014} environment gone: {error}"));
                            return;
                        }
                        if error.status != 0 {
                            debug(&format!("[bridge:work] Failed to stop work {work_id}: {error}"));
                            return;
                        }
                        if attempt < 3 {
                            tokio::time::sleep(Duration::from_millis(1000 * (1 << (attempt - 1)))).await;
                        }
                    }
                }
            }
        });
        self.track(task);
    }

    fn tick(&mut self) {
        self.display.active = self.children.len();
        self.display.capacity = self.capacity;
        for (id, child) in &self.children {
            if let Some(activity) = child.activities.last() {
                if let Some((_, row)) = self.display.sessions.iter_mut().find(|(sid, _)| sid == &child.display_id || sid == id) {
                    row.activity = Some(activity.clone());
                }
            }
        }
        if self.children.is_empty() {
            if !self.shown_idle {
                self.shown_idle = true;
                self.display.idle();
            }
            return;
        }
        self.shown_idle = false;
        let latest = self.children.values().max_by_key(|c| c.started);
        let Some(child) = latest else { return };
        match child.activities.last() {
            Some(activity) if activity.kind != "result" && activity.kind != "error" => {
                if activity.kind == "tool_start" {
                    self.display.last_tool = Some((activity.summary.clone(), Instant::now()));
                }
                self.display.render();
            }
            _ => {
                if self.capacity > 1 {
                    self.display.render();
                }
            }
        }
    }

    async fn handle(&mut self, event: Event) {
        match event {
            Event::Key(byte) => match byte {
                3 | 4 => {
                    debug("[bridge:shutdown] SIGINT received, shutting down");
                    self.signalled = true;
                    self.stopping = true;
                }
                b' ' => {
                    self.display.show_qr = !self.display.show_qr;
                    self.display.render();
                }
                b'w' => {
                    if self.display.toggle_mode.is_none() {
                        return;
                    }
                    let next = if self.spawn_mode == SpawnMode::SameDir { SpawnMode::Worktree } else { SpawnMode::SameDir };
                    self.spawn_mode = next;
                    let text = if next == SpawnMode::Worktree {
                        "worktree (new sessions get isolated git worktrees)"
                    } else {
                        "same-dir (new sessions share the current directory)"
                    };
                    self.display.log_status(&format!("Spawn mode: {text}. Saved for this folder; w switches back."));
                    self.display.toggle_mode = Some(next);
                    self.display.spawn_mode = next;
                    self.display.render();
                    let key = config::project_config_key(&self.cwd);
                    config::set_global_path(&["projects", &key, "remoteControlSpawnMode"], Some(Value::String(next.name().into())));
                }
                _ => {}
            },
            Event::Interrupt(name) => {
                debug(&format!("[bridge:shutdown] {name} received, shutting down"));
                self.signalled = true;
                self.stopping = true;
            }
            Event::Hangup => {
                debug("[bridge:shutdown] SIGHUP received, shutting down");
                self.display.detached = true;
                self.signalled = true;
                self.stopping = true;
            }
            Event::ChildLine { session, line } => {
                debug(&format!("[bridge:ws] sessionId={session} <<< {}", truncate(&line, 2000)));
                let found = activity_from_line(&line, &session);
                let first = first_user_text(&line);
                let Some(child) = self.children.get_mut(&session) else { return };
                for activity in found {
                    if child.activities.len() >= 10 {
                        child.activities.remove(0);
                    }
                    child.activities.push(activity);
                }
                if let Some((title, at_start)) = name_given(&line) {
                    let named = self.opts.name.is_some() && self.initial_session.as_deref().is_some_and(|initial| same_session(&session, initial));
                    if !(at_start && named) {
                        child.titled = true;
                        let id = child.display_id.clone();
                        self.display.set_title(&id, &title);
                        let base = self.base.clone();
                        tokio::spawn(async move {
                            if api::update_session_title(&base, &id, &title).await.is_none() {
                                debug(&format!("[bridge:title] failed to update title for {id}"));
                            }
                        });
                    }
                }
                if let (Some(text), false) = (first, child.titled) {
                    child.titled = true;
                    let id = child.display_id.clone();
                    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    let title = truncate(&collapsed, SESSION_TITLE_MAX);
                    self.display.set_title(&id, &title);
                    debug(&format!("[bridge:title] derived title for {id}: {title}"));
                    let base = self.base.clone();
                    let events = self.events.clone();
                    tokio::spawn(async move {
                        if let Some(remote) = sync_title(&base, &id, &title).await {
                            let _ = events.send(Event::Title { session: id, title: remote, expected: Some(title) });
                        }
                    });
                }
            }
            Event::ChildStderr { session, line } => {
                if self.opts.verbose {
                    eprintln!("{line}");
                }
                if let Some(child) = self.children.get_mut(&session) {
                    if child.stderr_tail.len() >= 10 {
                        child.stderr_tail.remove(0);
                    }
                    child.stderr_tail.push(line);
                }
            }
            Event::Title { session, title, expected } => {
                let Some(child) = self.children.values_mut().find(|c| c.display_id == session) else { return };
                let shown = self.display.sessions.iter().find(|(id, _)| *id == session).and_then(|(_, row)| row.title.as_ref());
                let title = crate::session_title::clean(&title);
                if title.is_empty() || shown != expected.as_ref() || (expected.is_none() && child.titled) {
                    return;
                }
                child.titled = true;
                self.display.set_title(&session, &title);
                if let Some(stdin) = child.stdin.as_mut() {
                    use tokio::io::AsyncWriteExt;
                    let line = json!({"type":"control_request","request_id":uuid::Uuid::new_v4().to_string(),
                        "request":{"subtype":"rename_session","source":"remote","title":title}});
                    let _ = stdin.write_all(format!("{line}\n").as_bytes()).await;
                }
                debug(&format!("[bridge:title] server title for {session}: {title}"));
            }
            Event::ChildExit { session, status } => self.session_done(session, status).await,
            Event::Status(line) => self.display.log_status(&line),
        }
    }

    async fn session_done(&mut self, session: String, status: &'static str) {
        let Some(child) = self.children.remove(&session) else { return };
        let status = if child.killed && status == "failed" { "interrupted" } else { status };
        let ms = child.started.elapsed().as_millis();
        debug(&format!(
            "[bridge:session] sessionId={session} workId={} exited status={status} duration={}",
            child.work_id,
            duration(ms)
        ));
        self.display.clear();
        self.display.sessions.retain(|(id, _)| id != &child.display_id);
        match status {
            "completed" => self.display.log_session_complete(&session, ms),
            "failed" if !self.stopping => {
                let why = if child.stderr_tail.is_empty() { "Process exited with error".to_string() } else { child.stderr_tail.join("\n") };
                self.display.log_session_failed(&session, &why);
            }
            "interrupted" => self.display.log_verbose(&format!("Session {session} interrupted")),
            _ => {}
        }
        if status != "interrupted" {
            self.completed_work.insert(child.work_id.clone());
            self.stop_work_retrying(child.work_id.clone());
        }
        if let Some(tree) = self.worktrees.remove(&session) {
            if status == "failed" && !self.stopping && !self.fatal {
                self.display.log_status(&format!("kept worktree {} \u{b7} session crashed", tree.path.display()));
            } else {
                let may_return = self.stopping && self.session_may_return();
                let events = self.events.clone();
                let task = tokio::spawn(async move {
                    if let Ok(line) = tokio::task::spawn_blocking(move || settle_worktree(&tree, may_return, false)).await {
                        let _ = events.send(Event::Status(line));
                    }
                });
                self.track(task);
            }
        }
        if status != "interrupted" && !self.stopping {
            if self.spawn_mode != SpawnMode::SingleSession {
                if status == "completed" {
                    let api = Api::new(&self.api.base);
                    let id = child.display_id.clone();
                    let task = tokio::spawn(async move {
                        let _ = api.archive_session(&id).await;
                    });
                    self.track(task);
                }
                debug(&format!("[bridge:session] Session {status}, returning to idle (multi-session mode)"));
            } else {
                debug(&format!("[bridge:session] Session {status}, aborting poll loop to tear down environment"));
                self.stopping = true;
                return;
            }
        }
        if !self.stopping {
            self.ticking = true;
            self.tick();
        }
    }

    async fn shutdown(&mut self, events: &mut mpsc::UnboundedReceiver<Event>) -> i32 {
        self.ticking = false;
        self.display.clear();
        self.display.final_status = true;
        if !self.children.is_empty() {
            debug(&format!("[bridge:shutdown] Shutting down {} active session(s)", self.children.len()));
            self.display.log_status(&format!("Shutting down {} active session(s)\u{2026}", self.children.len()));
            let mut stops = Vec::new();
            for (id, child) in self.children.iter_mut() {
                debug(&format!("[bridge:shutdown] Sending SIGTERM to sessionId={id}"));
                if let Some(pid) = child.pid {
                    child.killed = true;
                    let _ = crate::platform::kill(pid as i32, crate::platform::SIGTERM);
                }
                let api = Api::new(&self.api.base);
                let (environment, work, secret) = (self.environment.clone(), child.work_id.clone(), self.secret.clone());
                stops.push(tokio::spawn(async move { api.stop_work(&environment, &work, &secret, true).await }));
            }
            let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
            while !self.children.is_empty() {
                match tokio::time::timeout_at(deadline, events.recv()).await {
                    Ok(Some(Event::ChildExit { session, status })) => self.session_done(session, status).await,
                    Ok(Some(Event::Status(line))) => self.display.log_status(&line),
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            for (id, child) in &self.children {
                debug(&format!("[bridge:shutdown] Force-killing stuck sessionId={id}"));
                if let Some(pid) = child.pid {
                    let _ = crate::platform::kill(pid as i32, crate::platform::SIGKILL);
                }
            }
            if !self.worktrees.is_empty() {
                let trees: Vec<SessionWorktree> = self.worktrees.drain().map(|(_, tree)| tree).collect();
                debug(&format!("[bridge:shutdown] Cleaning up {} worktree(s)", trees.len()));
                let may_return = self.session_may_return();
                for tree in trees {
                    let line = settle_worktree(&tree, may_return, false);
                    self.display.log_status(&line);
                }
            }
            for stop in stops {
                let _ = stop.await;
            }
        }
        for task in std::mem::take(&mut self.background) {
            let _ = task.await;
        }
        // What the settled worktrees said while the host was stopping.
        while let Ok(event) = events.try_recv() {
            if let Event::Status(line) = event {
                self.display.log_status(&line);
            }
        }
        self.display.clear();
        if self.session_may_return() {
            let message = if self.spawn_mode == SpawnMode::SingleSession && self.initial_session.is_some() {
                if self.owns_pointer {
                    "Resume this session by running `claude remote-control --continue`".to_string()
                } else {
                    format!(
                        "Resume this session by running `claude remote-control --session-id {}`",
                        self.initial_session.as_deref().unwrap_or_default()
                    )
                }
            } else {
                "Environment preserved. Restart `claude remote-control` to reconnect existing sessions.".to_string()
            };
            self.display.log_status(&message);
            debug(&format!(
                "[bridge:shutdown] Skipping archive+deregister to allow resume (env {}, spawnMode {})",
                self.environment,
                self.spawn_mode.name()
            ));
            match self.api.mark_offline(&self.environment, &self.secret).await {
                Ok(()) => debug("[bridge:shutdown] Environment marked offline"),
                Err(error) => {
                    let text = if error.status == 401 {
                        "Failed to mark environment offline: the environment credential was rejected".to_string()
                    } else {
                        format!("Failed to mark environment offline: {error}")
                    };
                    self.display.log_verbose(&text);
                }
            }
            return self.exit_code();
        }
        let mut archive: Vec<String> = Vec::new();
        if let Some(initial) = &self.initial_session {
            archive.push(initial.clone());
        }
        if !archive.is_empty() {
            debug(&format!("[bridge:shutdown] Archiving {} session(s)", archive.len()));
            for id in &archive {
                if let Err(error) = self.api.archive_session(id).await {
                    self.display.log_verbose(&format!("Failed to archive session {id}: {error}"));
                }
            }
        }
        match self.api.deregister(&self.environment).await {
            Ok(()) => {
                debug("[bridge:shutdown] Environment deregistered, bridge offline");
                self.display.log_verbose("Environment deregistered.");
            }
            Err(error) => self.display.log_verbose(&format!("Failed to deregister environment: {error}")),
        }
        if self.owns_pointer {
            clear_pointer(&self.cwd);
        }
        self.display.log_verbose("Environment offline.");
        self.exit_code()
    }

    fn exit_code(&self) -> i32 {
        if !self.signalled && self.spawn_mode != SpawnMode::SingleSession {
            EXIT_STOPPED_BY_ITSELF
        } else {
            0
        }
    }
}

async fn sync_title(base: &str, id: &str, derived: &str) -> Option<String> {
    let record = api::get_session(base, id).await.ok()?;
    if let Some(title) = record.str_at("title").filter(|t| !t.is_empty() && *t != derived) {
        debug(&format!("[bridge:title] remote rename for {id}: {title}"));
        return Some(title.to_string());
    }
    let _ = api::update_session_title(base, id, derived).await;
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_redirected_screen_keeps_text_without_cursor_or_links() {
        let text = format!("\x1b[3A\x1b[J{}\n", hyperlink("session", "https://example.test"));
        assert_eq!(screen_output(&text, false), "session\n");
        assert_eq!(screen_output(&text, true), text);
    }

    #[test]
    fn remote_worktree_keeps_creation_base_when_parent_changes_branch() {
        let repo = git_repo("base");
        tree_git(&repo, &["switch", "-c", "feature"]).unwrap();
        tree_git(&repo, &["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "commit", "--allow-empty", "-m", "feature"]).unwrap();
        let feature = tree_git(&repo, &["rev-parse", "HEAD"]).unwrap();
        let tree = session_worktree(&repo, "cse_base").unwrap();
        tree_git(&repo, &["switch", "main"]).unwrap();
        let resumed = session_worktree(&repo, "cse_base").unwrap();
        assert_eq!(resumed.head.as_ref(), Some(&feature));
        assert_eq!(tree.head, resumed.head);
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn only_plugins_never_opens_an_unrestricted_host_or_overrides_managed_policy() {
        for plan in [Some("team"), Some("enterprise"), None] {
            assert!(plugin_sandbox_exception(plan, None, false).is_err());
            assert!(plugin_sandbox_exception(plan, Some(&Value::Bool(true)), false).is_ok());
        }
        assert!(plugin_sandbox_exception(Some("pro"), None, false).is_ok());
        assert!(plugin_sandbox_exception(Some("max"), Some(&Value::Bool(false)), false).is_err());
        assert!(plugin_sandbox_exception(Some("max"), Some(&Value::Bool(true)), true).is_err());
        assert!(plugin_host_refusal(&["--only-plugins".into(), "--dangerously-skip-sandbox".into()]).unwrap().starts_with("Usage:"));
        assert!(plugin_host_refusal(&["--only-plugins=foo".into()]).is_some());
        assert!(plugin_host_refusal(&["--spawn=session".into()]).is_none());
    }

    #[test]
    fn parses_spawn_and_capacity() {
        let args: Vec<String> = ["--spawn=worktree", "--capacity", "4"].iter().map(|s| s.to_string()).collect();
        let opts = parse_args(&args).unwrap();
        assert_eq!(opts.spawn, Some(SpawnMode::Worktree));
        assert_eq!(opts.capacity, Some(4));
        let bad: Vec<String> = ["--spawn=session", "--capacity=2"].iter().map(|s| s.to_string()).collect();
        assert!(parse_args(&bad).unwrap_err().starts_with("--capacity cannot be used"));
        let unknown: Vec<String> = vec!["--bogus".into()];
        assert_eq!(
            parse_args(&unknown).unwrap_err(),
            "Unknown argument: --bogus\nRun 'claude remote-control --help' for usage."
        );
    }

    #[test]
    fn a_poll_failure_after_a_sleep_starts_the_error_budget_over() {
        let start = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut backoff = Backoff { conn_delay: 120_000, conn_since: Some(Instant::now()), ..Backoff::default() };
        assert_eq!(backoff.note_failure(start), None);
        assert_eq!(backoff.note_failure(start + Duration::from_secs(240)), None, "a gap at the cap's double is no sleep");
        assert_eq!(backoff.conn_delay, 120_000);
        assert_eq!(backoff.note_failure(start + Duration::from_secs(600)), Some(360_000));
        assert_eq!((backoff.conn_delay, backoff.conn_since, backoff.general_delay), (0, None, 0));
    }

    #[test]
    fn remote_control_settings_take_a_file_read_once() {
        let strings = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<String>>();
        assert_eq!(parse_args(&strings(&["--settings"])).unwrap_err(), "--settings requires the path of a JSON settings file.");
        assert_eq!(parse_args(&strings(&["--settings= {\"a\":1}"])).unwrap_err(), "--settings takes the path of a JSON settings file, not a JSON string.");
        assert_eq!(parse_args(&strings(&["--settings", "/x/rc.json"])).unwrap().settings.as_deref(), Some("/x/rc.json"));
        let dir = std::env::temp_dir().join(format!("claude-rc-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("rc.json");
        std::fs::write(&good, "{\"model\":\"haiku\"}").unwrap();
        let good_text = good.to_string_lossy().into_owned();
        let (file, binding) = pin_settings_file(&strings(&["--settings", &good_text]), &good_text).unwrap();
        assert_eq!(file, good_text);
        assert_eq!(binding, super::super::settings_binding::binding(&good_text, b"{\"model\":\"haiku\"}"));
        let bad = dir.join("bad.json");
        std::fs::write(&bad, "{not json").unwrap();
        let bad_text = bad.to_string_lossy().into_owned();
        assert!(pin_settings_file(&strings(&["--settings", &bad_text]), &bad_text)
            .unwrap_err()
            .starts_with(&format!("Error: Remote Control did not start, because sessions would skip part or all of the --settings file {bad_text}: ")));
        let missing = dir.join("missing.json").to_string_lossy().into_owned();
        assert_eq!(pin_settings_file(&strings(&["--settings", &missing]), &missing).unwrap_err(), format!("Error: Settings file not found: {missing}"));
        assert_eq!(
            pin_settings_file(&strings(&["--settings", "/x/first.json", "--settings", &good_text]), &good_text).unwrap_err(),
            "Error: --settings follows `--` or an option that needs a value. Put it first."
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decodes_work_secret() {
        use base64::Engine;
        let raw = br#"{"version":1,"session_ingress_token":"tok","api_base_url":"https://api.anthropic.com"}"#;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        let secret = decode_secret(&encoded).unwrap();
        assert_eq!(secret.session_ingress_token, "tok");
        assert_eq!(decode_secret("@@@").err(), Some("secret_did_not_decode"));
    }

    #[test]
    fn formats_durations() {
        assert_eq!(duration(0), "0s");
        assert_eq!(duration(45_300), "45s");
        assert_eq!(duration(185_000), "3m 5s");
        assert_eq!(duration(3_605_000), "1h 0m 5s");
    }

    #[test]
    fn a_missing_working_folder_is_named_when_a_session_fails_to_start() {
        let gone = std::env::temp_dir().join(format!("rc-gone-{}", std::process::id()));
        assert_eq!(folder_missing(&gone), Some(true));
        assert_eq!(folder_missing(&std::env::temp_dir()), Some(false));
        assert_eq!(spawn_error_text("ENOENT", true, Some(true), "/w/gone", "/bin/claude"), "working folder not found: '/w/gone'");
        assert_eq!(
            spawn_error_text("ENOENT", true, Some(false), "/w", "/bin/claude"),
            "program not found: '/bin/claude'. An update may have removed it. Restart Remote Control."
        );
        assert_eq!(spawn_error_text("ENOENT", true, None, "/w", "/bin/claude"), "spawn error: ENOENT; check that the program and the working folder '/w' exist");
        assert_eq!(spawn_error_text("EACCES", false, None, "/w", "/bin/claude"), "spawn error: EACCES");
    }

    #[tokio::test]
    async fn a_folder_check_on_a_stalled_disk_does_not_hold_the_host() {
        use std::sync::atomic::Ordering;
        let gone = std::env::temp_dir().join(format!("rc-gone-within-{}", std::process::id()));
        assert_eq!(folder_missing_within(&gone, Duration::from_secs(5)).await, Some(true));
        FOLDER_CHECK.store(true, Ordering::Release);
        let started = Instant::now();
        assert_eq!(folder_missing_within(&gone, Duration::from_secs(5)).await, None);
        assert!(started.elapsed() < Duration::from_secs(1));
        FOLDER_CHECK.store(false, Ordering::Release);
        assert_eq!(folder_missing_within(&std::env::temp_dir(), Duration::from_secs(5)).await, Some(false));
    }

    #[test]
    fn a_tool_call_whose_command_is_not_text_is_summarized_by_its_verb() {
        for command in ["42", "true", "{\"argv\":[\"ls\"]}", "null"] {
            let line = format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Bash","input":{{"command":{command}}}}}]}}}}"#);
            let found = activity_from_line(&line, "session_1");
            assert_eq!(found.len(), 1, "{line}");
            assert_eq!((found[0].kind, found[0].summary.as_str()), ("tool_start", "Running"));
        }
        let found = activity_from_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo build"}}]}}"#, "session_1");
        assert_eq!(found[0].summary, "Running cargo build");
    }

    #[test]
    fn an_unanswered_first_run_question_says_what_to_do_next() {
        assert_eq!(
            unanswered_text("Enable Remote Control?", "Run `claude remote-control` at a terminal and answer y once; it won't ask again."),
            "\nRemote Control did not start: \"Enable Remote Control?\" got no answer. Run `claude remote-control` at a terminal and answer y once; it won't ask again."
        );
    }

    #[test]
    fn a_pointer_keeps_its_identity_for_thirty_days() {
        let cwd = Path::new("/w/project");
        let reuse = Reuse { machine_id: "m-1".into(), account_uuid: Some("acct-1".into()), organization_uuid: Some("org-1".into()) };
        let pointer = |dir: &str, machine: &str, org: Option<&str>, start: Option<&str>| Pointer {
            session_id: "s".into(),
            environment_id: "e".into(),
            source: "standalone".into(),
            pid: Some(1),
            proc_start: start.map(str::to_string),
            dir: Some(dir.into()),
            machine_id: Some(machine.into()),
            account_uuid: Some("acct-1".into()),
            organization_uuid: org.map(str::to_string),
            age_ms: 0,
        };
        let mine = pointer("/w/project", "m-1", Some("org-1"), Some("Mon Dec  7 10:00:00 2026"));
        assert_eq!(pointer_ttl_ms(&mine, cwd, Some(&reuse)), 2_592_000_000);
        assert_eq!(pointer_ttl_ms(&mine, cwd, None), 14_400_000);
        assert_eq!(pointer_ttl_ms(&pointer("/w/project", "m-1", None, Some("x")), cwd, Some(&reuse)), 14_400_000);
        assert_eq!(pointer_ttl_ms(&pointer("/w/project", "m-1", Some("org-1"), None), cwd, Some(&reuse)), 14_400_000);
        assert!(!pointer_from_elsewhere(&mine, cwd, &reuse));
        assert!(pointer_from_elsewhere(&pointer("/w/other", "m-1", Some("org-1"), None), cwd, &reuse));
        assert!(pointer_from_elsewhere(&pointer("/w/project", "m-2", Some("org-1"), None), cwd, &reuse));
        let identity = pointer_identity(cwd, &reuse).unwrap();
        assert_eq!(identity, json!({"dir": "/w/project", "machineId": "m-1", "accountUuid": "acct-1", "organizationUuid": "org-1"}));
        assert!(pointer_identity(cwd, &Reuse { machine_id: "m-1".into(), account_uuid: None, organization_uuid: None }).is_none());
    }

    fn git_repo(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
        let dir = std::env::temp_dir().join(format!("rc-wt-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = crate::platform::canonicalize(&dir).unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(status.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&status.stderr));
        };
        run(&["init", "-q"]);
        std::fs::write(dir.join(".gitignore"), ".env\n.claude/\n").unwrap();
        std::fs::write(dir.join("README"), "hi\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
        dir
    }

    fn worktree_ctx(cwd: &Path, preserve: bool) -> (Ctx, mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let ctx = Ctx {
            api: Api::new("http://127.0.0.1:9"),
            base: "http://127.0.0.1:9".into(),
            cwd: cwd.to_path_buf(),
            opts: parse_args(&[]).unwrap(),
            environment: "env_test".into(),
            secret: "secret".into(),
            spawn_mode: SpawnMode::Worktree,
            capacity: 4,
            owner: None,
            display: Display::new(false),
            children: HashMap::new(),
            completed_work: HashSet::new(),
            unsupported_work: HashSet::new(),
            background: Vec::new(),
            events: tx,
            initial_session: None,
            preserve,
            owns_pointer: false,
            fatal: false,
            ticking: false,
            shown_idle: false,
            stop: Arc::new(tokio::sync::Notify::new()),
            stopping: false,
            signalled: false,
            worktrees: HashMap::new(),
        };
        (ctx, rx)
    }

    fn child(pid: Option<u32>, session: &str) -> Child {
        Child {
            work_id: format!("work-{session}"),
            token: "tok".into(),
            started: Instant::now(),
            pid,
            stdin: None,
            stderr_tail: Vec::new(),
            activities: Vec::new(),
            killed: false,
            titled: false,
            display_id: session.into(),
        }
    }

    #[tokio::test]
    async fn remote_offline_rename_replaces_only_the_derived_title() {
        let (mut ctx, _events) = worktree_ctx(Path::new("/work"), false);
        let id = "cse_rename";
        ctx.display.detached = true;
        ctx.children.insert(id.into(), child(None, id));
        ctx.display.sessions.push((id.into(), SessionRow { url: String::new(), title: Some("derived".into()), activity: None }));
        let result = |title: &str| Event::Title { session: id.into(), title: title.into(), expected: Some("derived".into()) };
        ctx.handle(result("mobile")).await;
        assert_eq!(ctx.display.sessions[0].1.title.as_deref(), Some("mobile"));
        ctx.display.set_title(id, "newer");
        ctx.handle(result("stale")).await;
        assert_eq!(ctx.display.sessions[0].1.title.as_deref(), Some("newer"));
    }

    #[tokio::test]
    async fn a_running_sessions_ignored_files_survive_the_server_stopping() {
        let repo = git_repo("stop");
        let (mut ctx, mut events) = worktree_ctx(&repo, true);
        let session = "cse_01runningsession";
        let tree = session_worktree(&repo, session).unwrap();
        assert_eq!(tree.path, repo.join(".claude/worktrees/bridge-cse_01runningsession"));
        std::fs::write(tree.path.join(".env"), "TOKEN=kept\n").unwrap();
        assert_eq!(tree_git(&tree.path, &["status", "--porcelain", "--untracked-files=normal"]).unwrap(), "");
        #[cfg(unix)]
        let mut running = tokio::process::Command::new("sleep").arg("30").current_dir(&tree.path).spawn().unwrap();
        #[cfg(windows)]
        let mut running = tokio::process::Command::new("git").args(["cat-file", "--batch"]).stdin(std::process::Stdio::piped()).current_dir(&tree.path).spawn().unwrap();
        let pid = running.id();
        let tx = ctx.events.clone();
        tokio::spawn(async move {
            let _ = running.wait().await;
            let _ = tx.send(Event::ChildExit { session: session.into(), status: "interrupted" });
        });
        ctx.children.insert(session.into(), child(pid, session));
        ctx.worktrees.insert(session.into(), tree.clone());
        ctx.stopping = true;
        ctx.signalled = true;
        assert_eq!(ctx.shutdown(&mut events).await, 0);
        assert_eq!(std::fs::read_to_string(tree.path.join(".env")).unwrap(), "TOKEN=kept\n");
        let listed = if cfg!(windows) { tree.path.display().to_string().replace('\\', "/") } else { tree.path.display().to_string() };
        assert!(tree_git(&repo, &["worktree", "list", "--porcelain"]).unwrap().contains(&listed));
        assert!(ctx.worktrees.is_empty());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn a_server_that_stops_by_itself_exits_4_and_a_signalled_one_0() {
        let dir = std::env::temp_dir().join(format!("rc-exit-{}", std::process::id()));
        let (mut ctx, _events) = worktree_ctx(&dir, false);
        assert_eq!(ctx.exit_code(), 4);
        ctx.spawn_mode = SpawnMode::SingleSession;
        assert_eq!(ctx.exit_code(), 0);
        ctx.spawn_mode = SpawnMode::SameDir;
        ctx.handle(Event::Interrupt("SIGTERM")).await;
        assert!(ctx.stopping);
        assert_eq!(ctx.exit_code(), 0);
        let (mut keyed, _events) = worktree_ctx(&dir, false);
        keyed.handle(Event::Key(3)).await;
        assert_eq!(keyed.exit_code(), 0);
    }

    #[tokio::test]
    async fn an_ended_session_settles_only_its_own_worktree() {
        let repo = git_repo("end");
        let (mut ctx, mut events) = worktree_ctx(&repo, false);
        let (first, second, third) = ("cse_01firstsession", "cse_01secondsession", "cse_01thirdsession");
        for session in [first, second, third] {
            let tree = session_worktree(&repo, session).unwrap();
            ctx.children.insert(session.into(), child(None, session));
            ctx.worktrees.insert(session.into(), tree);
        }
        let first_tree = ctx.worktrees[first].clone();
        let second_tree = ctx.worktrees[second].clone();
        std::fs::write(second_tree.path.join("notes.txt"), "work\n").unwrap();
        ctx.session_done(first.into(), "interrupted").await;
        assert!(!ctx.children.contains_key(first), "the slot is free before the worktree is settled");
        for task in std::mem::take(&mut ctx.background) {
            task.await.unwrap();
        }
        assert!(!first_tree.path.exists());
        assert_eq!(tree_git(&repo, &["branch", "--list", "worktree-bridge-cse_01firstsession"]).unwrap(), "");
        let said = std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
            Event::Status(line) => Some(line),
            _ => None,
        });
        assert_eq!(said, Some(format!("removed worktree {}", first_tree.path.display())));
        ctx.session_done(second.into(), "interrupted").await;
        for task in std::mem::take(&mut ctx.background) {
            task.await.unwrap();
        }
        assert!(second_tree.path.join("notes.txt").exists());
        assert!(ctx.worktrees.contains_key(third) && ctx.worktrees[third].path.exists());
        assert_eq!(settle_worktree(&second_tree, false, false), format!("kept worktree {} \u{b7} uncommitted changes", second_tree.path.display()));
        let _ = std::fs::remove_dir_all(&repo);
    }
}
