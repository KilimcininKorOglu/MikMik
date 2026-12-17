pub mod command;
pub mod iterm;
pub mod tmux;
#[cfg(all(test, unix))]
mod tests;

use crate::util::string_enum;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneError(pub String);

impl std::fmt::Display for PaneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub error: Option<String>,
}

pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) async fn exec(program: &str, args: &[String], timeout: Duration) -> Output {
    let mut command = crate::platform::command_async(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(timeout, command.output()).await {
        Err(_) => Output { code: 143, error: Some(format!("{program} timed out")), ..Output::default() },
        Ok(Err(error)) => {
            let reason = if error.kind() == std::io::ErrorKind::NotFound { "ENOENT".to_string() } else { error.to_string() };
            Output { code: 127, error: Some(format!("spawn {program} {reason}")), ..Output::default() }
        }
        Ok(Ok(output)) => Output {
            code: output.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            error: None,
        },
    }
}

fn debug(message: &str) {
    crate::skills::debug_log_line(message);
}

pub(crate) fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

pub(crate) fn refuse_control(command: &str) -> Result<(), PaneError> {
    match command.chars().find(|c| c.is_control()) {
        Some(c) => Err(PaneError(format!("Refusing to send command containing control character U+{:04X} to terminal pane", c as u32))),
        None => Ok(()),
    }
}

pub(crate) fn tmux_color(color: &str) -> Option<&'static str> {
    Some(match color {
        "red" => "red",
        "blue" => "blue",
        "green" => "green",
        "yellow" => "yellow",
        "purple" => "magenta",
        "orange" => "colour208",
        "pink" => "colour205",
        "cyan" => "cyan",
        _ => return None,
    })
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Kind {
        Tmux = "tmux",
        Iterm2 = "iterm2",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detection {
    pub backend: Kind,
    pub is_native: bool,
    pub needs_it2_setup: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Created {
    pub pane_id: String,
    pub is_first: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Env {
    pub tmux: Option<String>,
    pub tmux_pane: Option<String>,
    pub term_program: Option<String>,
    pub iterm_session_id: Option<String>,
    pub terminal: Option<String>,
    pub shell: Option<String>,
}

fn non_empty(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().filter(|value| !value.is_empty())
}

impl Env {
    pub fn from_process() -> Env {
        Env {
            tmux: non_empty("TMUX"),
            tmux_pane: non_empty("TMUX_PANE"),
            term_program: non_empty("TERM_PROGRAM"),
            iterm_session_id: non_empty("ITERM_SESSION_ID"),
            terminal: crate::terminal_io::terminal(),
            shell: login_shell(),
        }
    }
}

fn login_shell() -> Option<String> {
    let shell = non_empty("SHELL")?;
    if Path::new(&shell).is_absolute() {
        return Some(shell);
    }
    let bare = Path::new(&shell).file_name().is_some_and(|name| name == shell.as_str());
    if bare {
        if let Some(found) = crate::platform::which(&shell) {
            return Some(found.to_string_lossy().into_owned());
        }
    }
    debug("Ignoring SHELL: it must be an absolute path or a program name on PATH, and ~ is not expanded here. Using another shell.");
    None
}

pub(crate) fn no_backend_message(platform: crate::platform::Platform) -> &'static str {
    use crate::platform::Platform;
    match platform {
        Platform::Macos => "To use agent swarms, install tmux:\n  brew install tmux\nThen start a tmux session with: tmux new-session -s claude",
        Platform::Linux | Platform::Wsl => "To use agent swarms, install tmux:\n  sudo apt install tmux    # Ubuntu/Debian\n  sudo dnf install tmux    # Fedora/RHEL\nThen start a tmux session with: tmux new-session -s claude",
        Platform::Windows => "To use agent swarms, you need tmux which requires WSL (Windows Subsystem for Linux).\nInstall WSL first, then inside WSL run:\n  sudo apt install tmux\nThen start a tmux session with: tmux new-session -s claude",
        Platform::Unknown => "To use agent swarms, install tmux using your system's package manager.\nThen start a tmux session with: tmux new-session -s claude",
    }
}

const ITERM2_NOT_INSIDE: &str = "teammateMode is set to \"iterm2\" but this session is not running inside iTerm2. Launch Claude from iTerm2, or change teammateMode in settings.";
const ITERM2_NO_IT2: &str = "teammateMode is set to \"iterm2\" but the it2 CLI is not reachable. Install it with `pip install it2` and enable the Python API in iTerm2 (Preferences > General > Magic > Enable Python API).";
const ITERM2_NO_TMUX: &str = "iTerm2 detected but it2 CLI not installed. Install it2 with: pip install it2";

pub struct Registry {
    env: Env,
    platform: crate::platform::Platform,
    it2_name: String,
    detection: Mutex<Option<Detection>>,
    fallback: AtomicBool,
    in_iterm2: OnceLock<bool>,
    pub(crate) tmux: tmux::Tmux,
    pub(crate) iterm: iterm::Iterm,
}

impl Registry {
    pub(crate) fn new(env: Env, tmux_program: &str, it2_name: &str, platform: crate::platform::Platform) -> Registry {
        let tmux = tmux::Tmux::new(tmux_program, &env);
        let iterm = iterm::Iterm::new(it2_name, &env);
        Registry {
            env,
            platform,
            it2_name: it2_name.to_string(),
            detection: Mutex::new(None),
            fallback: AtomicBool::new(false),
            in_iterm2: OnceLock::new(),
            tmux,
            iterm,
        }
    }

    pub fn inside_tmux(&self) -> bool {
        self.env.tmux.is_some()
    }

    pub fn in_iterm2(&self) -> bool {
        *self.in_iterm2.get_or_init(|| {
            self.env.term_program.as_deref() == Some("iTerm.app")
                || self.env.iterm_session_id.is_some()
                || self.env.terminal.as_deref() == Some("iTerm.app")
        })
    }

    pub async fn tmux_available(&self) -> bool {
        self.tmux.version_ok().await
    }

    pub async fn it2_available(&self) -> bool {
        let shell = self.env.shell.clone().unwrap_or_else(|| "/bin/zsh".to_string());
        let probe = exec(&shell, &["-lc".to_string(), format!("command -v {}", self.it2_name)], Duration::from_secs(2)).await;
        let found = if probe.code == 0 {
            probe.stdout.lines().map(str::trim).filter(|line| !line.is_empty()).last().unwrap_or_default().to_string()
        } else {
            String::new()
        };
        let list = ["session".to_string(), "list".to_string()];
        let mut command = if found.is_empty() { self.it2_name.clone() } else { found.clone() };
        let mut answer = exec(&command, &list, DEFAULT_TIMEOUT).await;
        let missing = answer.code == 127 || answer.error.as_deref().is_some_and(|error| error.to_ascii_lowercase().contains("enoent"));
        if !found.is_empty() && answer.code != 0 && missing {
            command = self.it2_name.clone();
            answer = exec(&command, &list, DEFAULT_TIMEOUT).await;
        }
        if answer.code != 0 {
            let why = if !answer.stderr.is_empty() { answer.stderr.clone() } else { answer.error.clone().unwrap_or_else(|| "no stderr".into()) };
            let hint = if found.is_empty() {
                "it2 was not found on PATH (including login-shell PATH).".to_string()
            } else {
                "it2 was found on PATH \u{2014} check that the iTerm2 Python API is enabled (Preferences > General > Magic > Enable Python API).".to_string()
            };
            debug(&format!("[isIt2CliAvailable] '{command} session list' failed (code={}): {why}. {hint}", answer.code));
            return false;
        }
        self.iterm.set_command(&command);
        true
    }

    fn cache(&self, detection: Detection) -> Detection {
        *self.detection.lock().unwrap_or_else(|error| error.into_inner()) = Some(detection);
        detection
    }

    pub fn cached(&self) -> Option<Detection> {
        *self.detection.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub async fn detect(&self, mode: &str, prefer_tmux: bool) -> Result<Detection, String> {
        if let Some(cached) = self.cached() {
            debug(&format!("[BackendRegistry] Using cached backend: {}", cached.backend.as_str()));
            return Ok(cached);
        }
        debug("[BackendRegistry] Starting backend detection...");
        if mode == "iterm2" {
            if !self.in_iterm2() {
                return Err(ITERM2_NOT_INSIDE.to_string());
            }
            if !self.it2_available().await {
                return Err(ITERM2_NO_IT2.to_string());
            }
            debug("[BackendRegistry] Selected: iterm2 (explicit teammateMode)");
            return Ok(self.cache(Detection { backend: Kind::Iterm2, is_native: true, needs_it2_setup: false }));
        }
        let inside = self.inside_tmux();
        let iterm = self.in_iterm2();
        debug(&format!("[BackendRegistry] Environment: insideTmux={inside}, inITerm2={iterm}"));
        if inside {
            debug("[BackendRegistry] Selected: tmux (running inside tmux session)");
            return Ok(self.cache(Detection { backend: Kind::Tmux, is_native: true, needs_it2_setup: false }));
        }
        if iterm {
            if prefer_tmux {
                debug("[BackendRegistry] User prefers tmux over iTerm2, skipping iTerm2 detection");
            } else {
                let it2 = self.it2_available().await;
                debug(&format!("[BackendRegistry] iTerm2 detected, it2 CLI available: {it2}"));
                if it2 {
                    debug("[BackendRegistry] Selected: iterm2 (native iTerm2 with it2 CLI)");
                    return Ok(self.cache(Detection { backend: Kind::Iterm2, is_native: true, needs_it2_setup: false }));
                }
            }
            let tmux = self.tmux_available().await;
            debug(&format!("[BackendRegistry] it2 not available, tmux available: {tmux}"));
            if tmux {
                debug("[BackendRegistry] Selected: tmux (fallback in iTerm2, it2 setup recommended)");
                return Ok(self.cache(Detection { backend: Kind::Tmux, is_native: false, needs_it2_setup: !prefer_tmux }));
            }
            debug("[BackendRegistry] ERROR: iTerm2 detected but no it2 CLI and no tmux");
            return Err(ITERM2_NO_TMUX.to_string());
        }
        let tmux = self.tmux_available().await;
        debug(&format!("[BackendRegistry] Not in tmux or iTerm2, tmux available: {tmux}"));
        if tmux {
            debug("[BackendRegistry] Selected: tmux (external session mode)");
            return Ok(self.cache(Detection { backend: Kind::Tmux, is_native: false, needs_it2_setup: false }));
        }
        debug("[BackendRegistry] ERROR: No pane backend available");
        Err(no_backend_message(self.platform).to_string())
    }

    pub fn mark_fallback(&self) {
        debug("[BackendRegistry] Marking in-process fallback as active");
        self.fallback.store(true, Ordering::SeqCst);
    }

    pub fn reset(&self) {
        *self.detection.lock().unwrap_or_else(|error| error.into_inner()) = None;
        self.fallback.store(false, Ordering::SeqCst);
    }

    pub fn in_process_enabled(&self, interactive: bool, reads_fenced: bool, mode: &str) -> bool {
        if !interactive {
            debug("[BackendRegistry] isInProcessEnabled: true (non-interactive session)");
            return true;
        }
        if reads_fenced {
            debug("[BackendRegistry] isInProcessEnabled: true (permissions.blockFileToolReadsOutsideWorkingDirectories)");
            return true;
        }
        let enabled = match mode {
            "in-process" => true,
            "tmux" | "iterm2" => false,
            _ => {
                if self.fallback.load(Ordering::SeqCst) {
                    debug("[BackendRegistry] isInProcessEnabled: true (fallback after pane backend unavailable)");
                    return true;
                }
                !self.inside_tmux() && !self.in_iterm2()
            }
        };
        debug(&format!(
            "[BackendRegistry] isInProcessEnabled: {enabled} (mode={mode}, insideTmux={}, inITerm2={})",
            self.inside_tmux(),
            self.in_iterm2()
        ));
        enabled
    }

    pub async fn create_pane(&self, kind: Kind, name: &str, color: &str) -> Result<Created, PaneError> {
        match kind {
            Kind::Tmux => self.tmux.create_teammate_pane(name, color).await,
            Kind::Iterm2 => self.iterm.create_teammate_pane(name, color).await,
        }
    }

    pub async fn send_command(&self, kind: Kind, pane: &str, command: &str, external: bool) -> Result<(), PaneError> {
        match kind {
            Kind::Tmux => self.tmux.send_command(pane, command, external).await,
            Kind::Iterm2 => self.iterm.send_command(pane, command).await,
        }
    }

    pub async fn enable_border_status(&self, kind: Kind) {
        if kind == Kind::Tmux {
            self.tmux.enable_border_status(None, false).await;
        }
    }

    pub async fn kill_pane(&self, kind: Kind, pane: &str, external: bool) -> bool {
        match kind {
            Kind::Tmux => self.tmux.kill_pane(pane, external).await,
            Kind::Iterm2 => self.iterm.kill_pane(pane).await,
        }
    }
}

pub fn registry() -> &'static Registry {
    static REGISTRY: LazyLock<Registry> =
        LazyLock::new(|| Registry::new(Env::from_process(), "tmux", "it2", crate::platform::platform()));
    &REGISTRY
}

pub fn prefer_tmux() -> bool {
    crate::config::read_global_root().get("preferTmuxOverIterm2") == Some(&serde_json::Value::Bool(true))
}

pub fn reads_fenced() -> bool {
    crate::permissions::fence::Fence::current().file_tool_reads
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pane {
    pub kind: Kind,
    pub pane_id: String,
    pub inside_tmux: bool,
}

static SESSION_PANES: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static TEAMMATE_PANES: Mutex<Option<HashMap<String, Pane>>> = Mutex::new(None);

pub fn record_session_pane(kind: Kind, pane_id: &str) {
    if pane_id.is_empty() {
        return;
    }
    SESSION_PANES.lock().unwrap_or_else(|error| error.into_inner()).get_or_insert_with(HashSet::new).insert(format!("{}:{pane_id}", kind.as_str()));
}

fn opened_this_session(kind: Kind, pane_id: &str) -> bool {
    SESSION_PANES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .is_some_and(|panes| panes.contains(&format!("{}:{pane_id}", kind.as_str())))
}

pub fn remember_teammate_pane(name: &str, pane: Pane) {
    TEAMMATE_PANES.lock().unwrap_or_else(|error| error.into_inner()).get_or_insert_with(HashMap::new).insert(name.to_string(), pane);
}

pub fn teammate_pane(name: &str) -> Option<Pane> {
    TEAMMATE_PANES.lock().unwrap_or_else(|error| error.into_inner()).as_ref()?.get(name).cloned()
}

pub fn forget_teammate_pane(name: &str) -> Option<Pane> {
    TEAMMATE_PANES.lock().unwrap_or_else(|error| error.into_inner()).as_mut()?.remove(name)
}

pub fn teardown_teammate(name: &str) {
    let Some(pane) = forget_teammate_pane(name) else { return };
    let close = async move {
        let killed = registry().kill_pane(pane.kind, &pane.pane_id, !pane.inside_tmux).await;
        debug(&format!("[paneTeardown] killPane {} ({} {}) \u{2192} {killed}", pane.pane_id, pane.kind.as_str(), pane.pane_id));
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(close);
        }
        Err(_) => {
            if let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                runtime.block_on(close);
            }
        }
    }
}

pub async fn cleanup_session_panes() {
    let Some(team) = super::current_team() else { return };
    let Some(config) = super::store::read_config(&team) else { return };
    let members = config.get("members").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
    let panes: Vec<(String, Kind, String)> = members
        .iter()
        .filter_map(|member| {
            let name = member.get("name")?.as_str()?;
            let pane = member.get("tmuxPaneId")?.as_str()?;
            let kind = Kind::parse(member.get("backendType")?.as_str()?)?;
            (name != super::LEAD && !pane.is_empty() && opened_this_session(kind, pane)).then(|| (name.to_string(), kind, pane.to_string()))
        })
        .collect();
    if panes.is_empty() {
        return;
    }
    let external = !registry().inside_tmux();
    let kills = panes.into_iter().map(|(name, kind, pane)| async move {
        let killed = registry().kill_pane(kind, &pane, external).await;
        debug(&format!("cleanupSessionTeams: killPane {name} ({} {pane}) \u{2192} {killed}", kind.as_str()));
    });
    futures_util::future::join_all(kills).await;
}

static FALLBACK_SHOWN: AtomicBool = AtomicBool::new(false);
static FALLBACK_PENDING: Mutex<Option<bool>> = Mutex::new(None);

pub fn queue_fallback_notice(in_iterm2: bool) {
    if FALLBACK_SHOWN.swap(true, Ordering::SeqCst) {
        return;
    }
    *FALLBACK_PENDING.lock().unwrap_or_else(|error| error.into_inner()) = Some(in_iterm2);
}

pub fn take_fallback_notice() -> Option<bool> {
    FALLBACK_PENDING.lock().unwrap_or_else(|error| error.into_inner()).take()
}
