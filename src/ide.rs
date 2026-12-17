use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

pub(crate) mod diagnostics;

#[cfg(test)]
pub(crate) static TEST_CONNECTION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Debug)]
pub struct Ide {
    pub name: String,
    pub url: String,
    pub port: u16,
    pub workspace_folders: Vec<String>,
    pub valid: bool,
    pub contains_cwd: bool,
    pub auth_token: Option<String>,
    pub running_in_windows: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Selection {
    pub line_count: i64,
    pub line_start: Option<i64>,
    pub text: Option<String>,
    pub file_path: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Mention {
    pub file_path: String,
    pub line_start: Option<i64>,
    pub line_end: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    None,
    Pending,
    Connected,
    Failed,
}

struct State {
    epoch: u64,
    status: Status,
    target: Option<Ide>,
    selection: Option<Selection>,
    dismissed: Option<String>,
    mentions: Vec<Mention>,
    superseded: bool,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State { epoch: 0, status: Status::None, target: None, selection: None, dismissed: None, mentions: Vec::new(), superseded: false })
});

fn state() -> MutexGuard<'static, State> {
    match STATE.lock() {
        Ok(guard) => guard,
        Err(error) => error.into_inner(),
    }
}

const RECONNECT_ATTEMPTS: u32 = 5;
const SEARCH_BUDGET: Duration = Duration::from_secs(30);

fn env_flag(name: &str) -> Option<bool> {
    let value = crate::runtime_env::var(name).ok()?;
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub fn supported_terminal() -> bool {
    crate::runtime_env::var("TERM_PROGRAM").is_ok_and(|value| value == "vscode")
        || crate::runtime_env::var("TERMINAL_EMULATOR").is_ok_and(|value| value == "JetBrains-JediTerm")
        || crate::env_registry::js_truthy("FORCE_CODE_TERMINAL")
}

fn sse_port() -> Option<u16> {
    crate::env_registry::env_int("CLAUDE_CODE_SSE_PORT").and_then(|port| u16::try_from(port).ok())
}

pub fn auto_connect_enabled(flag: bool) -> bool {
    let forced = crate::env_registry::env_tri("CLAUDE_CODE_AUTO_CONNECT_IDE");
    if forced == Some(false) {
        return false;
    }
    let configured = crate::config::read_global_root()
        .get("autoConnectIde")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    configured || flag || supported_terminal() || sse_port().is_some() || forced == Some(true)
}

fn lock_dirs() -> Vec<PathBuf> {
    let config_dir = crate::config::config_dir();
    let mut dirs = vec![config_dir.join("ide")];
    let moved = crate::runtime_env::var("CLAUDE_CONFIG_DIR").is_ok_and(|value| !value.is_empty())
        || config_dir.as_os_str().is_empty();
    if moved {
        if let Some(home) = crate::platform::home_dir() {
            dirs.push(home.join(".claude").join("ide"));
        }
    }
    #[cfg(target_os = "linux")]
    if wsl() {
        use crate::platform::wsl;
        let profile = crate::runtime_env::var("USERPROFILE").ok().filter(|value| !value.is_empty());
        if let Some(mounted) = profile.as_deref().and_then(wsl::mounted_drive_path) {
            dirs.push(Path::new(&mounted).join(".claude").join("ide"));
        }
        if let Ok(users) = std::fs::read_dir("/mnt/c/Users") {
            for user in users.flatten() {
                let Ok(kind) = user.file_type() else { continue };
                let name = user.file_name();
                if !(kind.is_dir() || kind.is_symlink()) || ["Public", "Default", "Default User", "All Users"].iter().any(|shared| name == *shared) {
                    continue;
                }
                dirs.push(Path::new("/mnt/c/Users").join(name).join(".claude").join("ide"));
            }
        }
        if profile.is_none() {
            if let Some(mounted) = wsl::windows_user_profile().as_deref().and_then(wsl::mounted_drive_path) {
                dirs.push(Path::new(&mounted).join(".claude").join("ide"));
            }
        }
    }
    if dirs.len() == 1 {
        return dirs;
    }
    let mut seen = Vec::new();
    dirs.into_iter()
        .filter(|dir| {
            let real = crate::platform::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            if seen.contains(&real) {
                return false;
            }
            seen.push(real);
            true
        })
        .collect()
}

fn wsl() -> bool {
    crate::platform::platform() == crate::platform::Platform::Wsl
}

fn lockfiles() -> Vec<PathBuf> {
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    for dir in lock_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.ends_with(".lock")) {
                continue;
            }
            if let Ok(modified) = std::fs::metadata(&path).and_then(|meta| meta.modified()) {
                files.push((modified, path));
            }
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.into_iter().map(|(_, path)| path).collect()
}

struct Lock {
    workspace_folders: Vec<String>,
    port: u16,
    pid: Option<i64>,
    ide_name: Option<String>,
    ws: bool,
    running_in_windows: bool,
    auth_token: Option<String>,
}

fn read_lock(path: &Path) -> Option<Lock> {
    let text = std::fs::read_to_string(path).ok()?;
    let port = path.file_stem()?.to_str()?.parse::<u16>().ok()?;
    let mut lock = Lock {
        workspace_folders: Vec::new(),
        port,
        pid: None,
        ide_name: None,
        ws: false,
        running_in_windows: false,
        auth_token: None,
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => {
            if let Some(folders) = value.get("workspaceFolders").and_then(Value::as_array) {
                lock.workspace_folders = folders.iter().filter_map(Value::as_str).map(str::to_string).collect();
            }
            lock.pid = value.get("pid").and_then(Value::as_i64);
            lock.ide_name = value.get("ideName").and_then(Value::as_str).map(str::to_string);
            lock.ws = value.get("transport").and_then(Value::as_str) == Some("ws");
            lock.running_in_windows = value.get("runningInWindows").and_then(Value::as_bool) == Some(true);
            lock.auth_token = value.get("authToken").and_then(Value::as_str).map(str::to_string);
        }
        Err(_) => lock.workspace_folders = text.split('\n').map(|line| line.trim().to_string()).collect(),
    }
    Some(lock)
}

fn pid_alive(pid: i64) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    pid > 0 && crate::platform::kill(pid, 0).is_ok()
}

fn host(running_in_windows: bool, port: u16) -> String {
    if let Some(host) = crate::runtime_env::var("CLAUDE_CODE_IDE_HOST_OVERRIDE").ok().filter(|value| !value.is_empty()) {
        return host;
    }
    #[cfg(target_os = "linux")]
    if running_in_windows && wsl() {
        static HOSTS: LazyLock<Mutex<BTreeMap<u16, String>>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));
        let mut hosts = HOSTS.lock().unwrap_or_else(|poison| poison.into_inner());
        return hosts.entry(port).or_insert_with(|| crate::platform::wsl::windows_host_address(port, reachable)).clone();
    }
    let _ = (running_in_windows, port);
    "127.0.0.1".to_string()
}

fn reachable(host: &str, port: u16) -> bool {
    let Ok(mut addresses) = std::net::ToSocketAddrs::to_socket_addrs(&(host, port)) else { return false };
    addresses.next().is_some_and(|address| {
        std::net::TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok()
    })
}

pub fn cleanup_stale() {
    for path in lockfiles() {
        let stale = match read_lock(&path) {
            None => true,
            Some(lock) => {
                let port_closed = || !reachable(&host(lock.running_in_windows, lock.port), lock.port);
                match lock.pid {
                    Some(pid) if pid_alive(pid) => false,
                    Some(_) if !wsl() => true,
                    _ => port_closed(),
                }
            }
        };
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn path_under(child: &str, parent: &str) -> bool {
    if child == parent {
        return true;
    }
    let sep = if parent.starts_with('/') { '/' } else { '\\' };
    let prefix = if parent.ends_with(sep) { parent.to_string() } else { format!("{parent}{sep}") };
    child.starts_with(&prefix)
}

fn resolve(path: &str, cwd: &Path) -> String {
    let joined = cwd.join(path);
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out.to_string_lossy().to_string()
}

#[cfg(unix)]
fn ancestors() -> Vec<i64> {
    let mut out = Vec::new();
    let mut pid = i64::from(crate::platform::parent_pid());
    for _ in 0..10 {
        if pid <= 1 {
            break;
        }
        out.push(pid);
        let Ok(output) = crate::sandbox::helper_env::launch(crate::platform::command("ps").args(["-o", "ppid=", "-p", &pid.to_string()])).output() else {
            break;
        };
        match String::from_utf8_lossy(&output.stdout).trim().parse::<i64>() {
            Ok(parent) => pid = parent,
            Err(_) => break,
        }
    }
    out
}

#[cfg(windows)]
fn ancestors() -> Vec<i64> {
    let script = format!(
        "$currentPid = {}\n      $ancestors = @()\n      for ($i = 0; $i -lt 10; $i++) {{\n        $proc = Get-CimInstance Win32_Process -Filter \"ProcessId=$currentPid\" -ErrorAction SilentlyContinue\n        if (-not $proc -or -not $proc.ParentProcessId -or $proc.ParentProcessId -eq 0) {{ break }}\n        $currentPid = $proc.ParentProcessId\n        $ancestors += $currentPid\n      }}\n      $ancestors -join ','",
        std::process::id()
    );
    let mut command = crate::runtime_env::command("powershell.exe");
    command.args(["-NoProfile", "-Command", &script]);
    let Ok(run) = crate::plugin_market::git_env::run_with_timeout(&mut command, Some(std::time::Duration::from_millis(3000))) else { return Vec::new() };
    if run.timed_out || !run.output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&run.output.stdout).trim().split(',').filter(|part| !part.is_empty()).filter_map(|part| part.parse().ok()).collect()
}

fn display_name(ide_name: Option<&str>) -> String {
    match ide_name {
        Some(name) => regex::Regex::new("(?i)windsurf")
            .map(|re| re.replace_all(name, "Devin Desktop").to_string())
            .unwrap_or_else(|_| name.to_string()),
        None => "IDE".to_string(),
    }
}

pub fn detect(include_invalid: bool) -> Vec<Ide> {
    let sse = sse_port();
    let process_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cwd = crate::unicode_norm::nfc(&process_cwd.to_string_lossy());
    let skip_check = crate::env_registry::env_bool("CLAUDE_CODE_IDE_SKIP_VALID_CHECK");
    let terminal = supported_terminal() && !wsl();
    #[cfg(target_os = "linux")]
    let distro = crate::runtime_env::var("WSL_DISTRO_NAME").ok().filter(|value| !value.is_empty() && wsl());
    let mut parents: Option<Vec<i64>> = None;
    let mut out = Vec::new();
    for path in lockfiles() {
        let Some(lock) = read_lock(&path) else { continue };
        let mut relation = "unrelated";
        if skip_check || Some(lock.port) == sse {
            relation = "contains-cwd";
        } else {
            for folder in &lock.workspace_folders {
                if folder.is_empty() {
                    continue;
                }
                #[cfg(target_os = "linux")]
                let local = match distro.as_deref().filter(|_| lock.running_in_windows) {
                    Some(distro) => {
                        if !crate::platform::wsl::same_distro(folder, distro) {
                            continue;
                        }
                        if path_under(&cwd, &crate::unicode_norm::nfc(&resolve(folder, &process_cwd))) {
                            relation = "contains-cwd";
                            break;
                        }
                        Some(crate::platform::wsl::to_local_path(folder, Some(distro)))
                    }
                    None => None,
                };
                #[cfg(not(target_os = "linux"))]
                let local: Option<String> = None;
                let folder = local.as_deref().unwrap_or(folder);
                let resolved = crate::unicode_norm::nfc(&resolve(folder, &process_cwd));
                if path_under(&cwd, &resolved) {
                    relation = "contains-cwd";
                    break;
                }
                if path_under(&resolved, &cwd) && crate::platform::is_absolute(folder) {
                    relation = "inside-cwd";
                }
            }
        }
        let valid = relation != "unrelated";
        if !valid && !include_invalid {
            continue;
        }
        // Inside an IDE terminal only the IDE that hosts this process counts.
        if terminal && Some(lock.port) != sse {
            let Some(pid) = lock.pid.filter(|pid| pid_alive(*pid)) else { continue };
            if i64::from(crate::platform::parent_pid()) != pid
                && !parents.get_or_insert_with(ancestors).contains(&pid)
            {
                continue;
            }
        }
        let address = host(lock.running_in_windows, lock.port);
        let url = if lock.ws {
            format!("ws://{address}:{}", lock.port)
        } else {
            format!("http://{address}:{}/sse", lock.port)
        };
        out.push(Ide {
            name: display_name(lock.ide_name.as_deref()),
            url,
            port: lock.port,
            workspace_folders: lock.workspace_folders,
            valid,
            contains_cwd: relation == "contains-cwd",
            auth_token: lock.auth_token,
            running_in_windows: lock.running_in_windows,
        });
    }
    if !include_invalid {
        if let Some(port) = sse {
            let chosen: Vec<Ide> = out.iter().filter(|ide| ide.valid && ide.port == port).cloned().collect();
            if chosen.len() == 1 {
                return chosen;
            }
        }
    }
    out
}

pub async fn search() -> Option<Ide> {
    let _ = tokio::task::spawn_blocking(cleanup_stale).await;
    let started = Instant::now();
    while started.elapsed() < SEARCH_BUDGET {
        let found = tokio::task::spawn_blocking(|| detect(false)).await.unwrap_or_default();
        let matching: Vec<Ide> = found.into_iter().filter(|ide| ide.contains_cwd).collect();
        if matching.len() == 1 {
            return matching.into_iter().next();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    None
}

pub fn start_auto_connect(flag: bool) {
    if !auto_connect_enabled(flag) {
        return;
    }
    tokio::spawn(async move {
        let Some(ide) = search().await else { return };
        let expected = {
            let state = state();
            if state.status != Status::None {
                return;
            }
            state.epoch
        };
        let _ = attempt(&ide, Some(expected)).await;
    });
}

fn server_config(ide: &Ide) -> crate::mcp::ServerConfig {
    let mut extra = BTreeMap::new();
    extra.insert("ideName".to_string(), json!(ide.name));
    if let Some(token) = &ide.auth_token {
        extra.insert("authToken".to_string(), json!(token));
    }
    if ide.running_in_windows {
        extra.insert("ideRunningInWindows".to_string(), json!(true));
    }
    let kind = if ide.url.starts_with("ws:") { "ws-ide" } else { "sse-ide" };
    crate::mcp::ServerConfig {
        kind: Some(kind.to_string()),
        url: Some(ide.url.clone()),
        extra,
        ..Default::default()
    }
}

pub fn epoch() -> u64 {
    state().epoch
}

pub(crate) fn connection_pending(epoch: u64) -> bool {
    let state = state();
    state.epoch == epoch && state.status == Status::Pending
}

pub(crate) fn with_current_epoch<T>(epoch: u64, pending: bool, action: impl FnOnce() -> T) -> Option<T> {
    let state = state();
    if state.epoch != epoch || (pending && state.status != Status::Pending) {
        return None;
    }
    Some(action())
}

pub(crate) fn publish_connection(epoch: u64, publish: impl FnOnce()) -> bool {
    let mut state = state();
    if state.epoch != epoch || state.status != Status::Pending {
        return false;
    }
    publish();
    state.status = Status::Connected;
    true
}

async fn attempt(ide: &Ide, expected: Option<u64>) -> anyhow::Result<u64> {
    let epoch = {
        let mut state = state();
        if expected.is_some_and(|expected| state.epoch != expected) {
            return Err(anyhow::anyhow!("IDE connection superseded"));
        }
        state.epoch += 1;
        state.status = Status::Pending;
        state.target = Some(ide.clone());
        state.selection = None;
        state.superseded = false;
        state.epoch
    };
    let result = crate::mcp::connect_ide(server_config(ide), epoch).await;
    let mut state = state();
    if state.epoch == epoch && result.is_err() {
        state.status = Status::Failed;
    }
    result.map(|_| epoch)
}

pub async fn connect(ide: Ide) -> anyhow::Result<()> {
    attempt(&ide, None).await.map(|_| ())
}

pub async fn disconnect() {
    let epoch = {
        let mut state = state();
        state.epoch += 1;
        state.status = Status::None;
        state.target = None;
        state.superseded = false;
        state.selection = None;
        state.mentions.clear();
        state.epoch
    };
    crate::mcp::disconnect_ide(epoch).await;
}

pub fn connected() -> Option<Ide> {
    let state = state();
    (state.status == Status::Connected).then(|| state.target.clone()).flatten()
}

pub fn footer_status() -> (Status, Option<String>, bool) {
    let state = state();
    let held = state.status == Status::Failed && state.superseded;
    (state.status, state.target.as_ref().map(|ide| ide.name.clone()), held)
}

pub fn query_started(pending_diff: bool) {
    let ide = connected().map(|_| epoch());
    diagnostics::query_started(ide);
    if ide.is_none() || pending_diff {
        return;
    }
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async {
            let _ = crate::mcp::call_ide_rpc("closeAllDiffTabs", json!({})).await;
        });
    }
}

const SUPERSEDED_CODE: u16 = 4001;
const SUPERSEDED_REASON: &str = "Another Claude Code session connected to this IDE";

pub fn on_closed(epoch: u64, close: Option<(u16, String)>) {
    let ide = {
        let mut state = state();
        if state.epoch != epoch {
            return;
        }
        if close.as_ref().is_some_and(|(code, reason)| *code == SUPERSEDED_CODE && reason == SUPERSEDED_REASON) {
            crate::skills::debug_log_line(
                "MCP server \"ide\": Another Claude Code session connected to the IDE. Not reconnecting until /ide or /mcp reconnect ide.",
            );
            state.status = Status::Failed;
            state.superseded = true;
            state.selection = None;
            return;
        }
        if state.status == Status::Pending {
            state.status = Status::Failed;
            state.selection = None;
            return;
        }
        if state.status != Status::Connected {
            return;
        }
        state.status = Status::Pending;
        state.selection = None;
        state.target.clone()
    };
    let Some(ide) = ide else { return };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    runtime.spawn(async move {
        let mut expected = epoch;
        for attempt_number in 1..=RECONNECT_ATTEMPTS {
            if state().epoch != expected {
                return;
            }
            match attempt(&ide, Some(expected)).await {
                Ok(_) => return,
                Err(_) => {
                    let current = state().epoch;
                    if current != expected + 1 {
                        return;
                    }
                    expected = current;
                }
            }
            if attempt_number < RECONNECT_ATTEMPTS {
                let delay = 1000u64.saturating_mul(1 << (attempt_number - 1)).min(30_000);
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
        }
        let mut state = state();
        if state.epoch == expected {
            state.status = Status::Failed;
        }
    });
}

pub fn on_notification(epoch: u64, message: &Value) {
    let mut state = state();
    if state.epoch != epoch {
        return;
    }
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    match message.get("method").and_then(Value::as_str) {
        Some("selection_changed") => {
            let Some(range) = params.get("selection").filter(|range| range.is_object()) else { return };
            let line = |point: &str, key: &str| range.get(point).and_then(|p| p.get(key)).and_then(Value::as_i64);
            let (Some(start), Some(end)) = (line("start", "line"), line("end", "line")) else { return };
            let mut line_count = end - start + 1;
            if line("end", "character") == Some(0) {
                line_count -= 1;
            }
            let selection = Selection {
                line_count,
                line_start: Some(start + 1),
                text: params.get("text").and_then(Value::as_str).map(str::to_string),
                file_path: params.get("filePath").and_then(Value::as_str).map(str::to_string),
            };
            if state.dismissed.as_deref() == Some(selection_key(&selection).as_str()) {
                return;
            }
            state.dismissed = None;
            state.selection = Some(selection);
        }
        Some("at_mentioned") => {
            let Some(file_path) = params.get("filePath").and_then(Value::as_str) else { return };
            state.mentions.push(Mention {
                file_path: file_path.to_string(),
                line_start: params.get("lineStart").and_then(Value::as_i64).map(|line| line + 1),
                line_end: params.get("lineEnd").and_then(Value::as_i64).map(|line| line + 1),
            });
        }
        _ => {}
    }
}

pub fn take_mentions() -> Vec<Mention> {
    std::mem::take(&mut state().mentions)
}

fn selection_key(selection: &Selection) -> String {
    let base = format!("ide|{}", selection.file_path.as_deref().unwrap_or(""));
    match selection.text.as_deref().filter(|text| !text.is_empty()) {
        Some(text) => format!(
            "{base}|{}|{}|{}",
            selection.line_start.map(|line| (line - 1).to_string()).unwrap_or_default(),
            selection.line_count,
            text.encode_utf16().count()
        ),
        None => base,
    }
}

pub fn dismiss_selection() -> bool {
    let mut state = state();
    let Some(selection) = state.selection.take() else { return false };
    state.dismissed = Some(selection_key(&selection));
    true
}

fn lines_word(count: i64) -> &'static str {
    if count == 1 { "line" } else { "lines" }
}

fn chip_file_name(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.chars()
        .filter(|ch| !ch.is_control() && !matches!(*ch, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .collect()
}

pub fn chip() -> Option<String> {
    let state = state();
    if state.status != Status::Connected {
        return None;
    }
    let selection = state.selection.as_ref()?;
    let label = if selection.text.as_deref().is_some_and(|text| !text.is_empty()) && selection.line_count > 0 {
        format!("\u{29c9} {} {} selected", selection.line_count, lines_word(selection.line_count))
    } else {
        format!("\u{29c9} In {}", chip_file_name(selection.file_path.as_deref().filter(|path| !path.is_empty())?))
    };
    let label = label.replace(']', ")").replace(['\r', '\n'], " ");
    Some(crate::unicode_norm::nfc(&truncate_middle(&label, 32)))
}

fn truncate_middle(text: &str, columns: usize) -> String {
    use bun_width::StringWidth;
    if text.width() <= columns {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let half = columns / 2;
    let head: String = chars.iter().take(half).collect();
    let tail_len = columns - half - 1;
    let tail: String = chars[chars.len().saturating_sub(tail_len)..].iter().collect();
    format!("{head}\u{2026}{tail}")
}

pub struct PromptAttachment {
    pub text: String,
    pub line: Option<Vec<(String, bool)>>,
}

const SELECTION_CAP: usize = 2000;

pub fn take_prompt_attachment(cwd: &Path) -> Option<PromptAttachment> {
    let (ide, selection) = {
        let mut state = state();
        if state.status != Status::Connected {
            return None;
        }
        let selection = state.selection.take()?;
        (state.target.clone()?, selection)
    };
    let file_path = selection.file_path.clone().filter(|path| !path.is_empty())?;
    match selection.text.as_deref().filter(|text| !text.is_empty()) {
        Some(text) => {
            let line_start = selection.line_start?;
            let line_end = line_start + selection.line_count - 1;
            let content = if text.chars().count() > SELECTION_CAP {
                format!("{}\n... (truncated)", text.chars().take(SELECTION_CAP).collect::<String>())
            } else {
                text.to_string()
            };
            let display = relative(cwd, &file_path);
            Some(PromptAttachment {
                text: format!(
                    "The user selected the lines {line_start} to {line_end} from {file_path}:\n{content}\n\nThis may or may not be related to the current task."
                ),
                line: Some(vec![
                    ("\u{29c9} Selected ".to_string(), false),
                    ((line_end - line_start + 1).to_string(), true),
                    (" lines from ".to_string(), false),
                    (display, true),
                    (format!(" in {}", ide.name), false),
                ]),
            })
        }
        None => Some(PromptAttachment {
            text: format!(
                "The user opened the file {file_path} in the IDE. This may or may not be related to the current task."
            ),
            line: None,
        }),
    }
}

pub fn relative(cwd: &Path, path: &str) -> String {
    let target = Path::new(path);
    let from: Vec<_> = cwd.components().collect();
    let to: Vec<_> = target.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for part in &to[common..] {
        out.push(part);
    }
    out.to_string_lossy().to_string()
}

pub fn mention_text(mention: &Mention, cwd: &Path, before: Option<char>) -> String {
    let path = relative(cwd, &mention.file_path);
    let mut text = match (mention.line_start, mention.line_end) {
        (Some(start), Some(end)) if start != 0 && end != 0 => {
            if start == end {
                format!("@{path}#L{start} ")
            } else {
                format!("@{path}#L{start}-{end} ")
            }
        }
        _ => format!("@{path} "),
    };
    if before.is_some_and(|ch| !ch.is_whitespace()) {
        text.insert(0, ' ');
    }
    text
}

pub fn format_workspace_folders(folders: &[String], width: usize, cwd: &Path) -> String {
    if folders.is_empty() {
        return String::new();
    }
    let shown: Vec<&String> = folders.iter().take(2).collect();
    let more = folders.len() > 2;
    let separators = (shown.len() - 1) * 2;
    let budget = width.saturating_sub(separators + if more { 3 } else { 0 });
    let each = budget / shown.len();
    let cwd = crate::unicode_norm::nfc(&cwd.to_string_lossy());
    let mut text = shown
        .into_iter()
        .map(|folder| {
            let normalized = crate::unicode_norm::nfc(folder);
            let prefix = format!("{cwd}{}", std::path::MAIN_SEPARATOR);
            let folder = match normalized.strip_prefix(&prefix) {
                Some(rest) => rest.to_string(),
                None => folder.clone(),
            };
            let chars: Vec<char> = folder.chars().collect();
            if chars.len() <= each {
                folder
            } else {
                let keep = each.saturating_sub(1);
                format!("\u{2026}{}", chars[chars.len() - keep..].iter().collect::<String>())
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    if more {
        text.push_str(", \u{2026}");
    }
    text
}

fn diff_tool_is_auto(configured: Option<&str>) -> bool {
    configured.unwrap_or("auto") == "auto"
}

fn diff_tool_auto() -> bool {
    diff_tool_is_auto(
        crate::config::read_global_root()
            .get("diffTool")
            .and_then(Value::as_str),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffEligibility {
    pub ide_name: String,
    pub file_path: String,
    pub local_path: PathBuf,
    pub old_content: String,
    pub new_content: String,
    pub running_in_windows: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffOutcome {
    Saved { old_content: String, new_content: String },
    Accepted { old_content: String, new_content: String },
    Rejected,
}

fn diff_eligibility(
    tool: &str,
    input: &Value,
    cwd: &Path,
    for_remote_execution: bool,
) -> Option<DiffEligibility> {
    let ide = connected()?;
    diff_eligibility_for(&ide, diff_tool_auto(), tool, input, cwd, for_remote_execution)
}

fn diff_eligibility_for(
    ide: &Ide,
    auto_diff: bool,
    tool: &str,
    input: &Value,
    cwd: &Path,
    for_remote_execution: bool,
) -> Option<DiffEligibility> {
    if for_remote_execution || !auto_diff {
        return None;
    }
    if !matches!(tool, "Edit" | "Write") {
        return None;
    }
    let file_path = input.get("file_path").and_then(Value::as_str)?.trim();
    let notebook = |path: &str| Path::new(path).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ipynb"));
    if file_path.is_empty() || notebook(file_path) {
        return None;
    }
    let local_path = {
        let p = Path::new(file_path);
        if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
    };
    let old_content = match std::fs::read_to_string(&local_path) {
        Ok(text) => text,
        Err(err) if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::IsADirectory) => String::new(),
        Err(_) => return None,
    };
    let new_content = match tool {
        "Edit" => {
            let old_string = input.get("old_string").and_then(Value::as_str)?;
            let new_string = input.get("new_string").and_then(Value::as_str)?;
            let replace_all = input.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
            apply_edit_preview(&old_content, old_string, new_string, replace_all)?
        }
        "Write" => input.get("content").and_then(Value::as_str)?.to_string(),
        _ => return None,
    };
    Some(DiffEligibility {
        ide_name: ide.name.clone(),
        file_path: file_path.to_string(),
        local_path,
        old_content,
        new_content,
        running_in_windows: ide.running_in_windows,
    })
}

fn apply_edit_preview(
    old_content: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Option<String> {
    if old_string.is_empty() {
        return old_content.is_empty().then(|| new_string.to_string());
    }
    if replace_all {
        return old_content
            .contains(old_string)
            .then(|| old_content.replace(old_string, new_string));
    }
    let at = old_content.find(old_string)?;
    let mut out = String::with_capacity(old_content.len() - old_string.len() + new_string.len());
    out.push_str(&old_content[..at]);
    out.push_str(new_string);
    out.push_str(&old_content[at + old_string.len()..]);
    Some(out)
}

pub fn diff_tab_name(file_path: &str) -> String {
    let base = Path::new(file_path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(file_path);
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("\u{273B} [Claude Code] {base} ({}) \u{29C9}", &id[..6])
}

fn preserve_bom(planned_new: &str, saved_text: &str, old_content: &str) -> String {
    if planned_new.starts_with('\u{feff}') && !saved_text.is_empty() && old_content.starts_with('\u{feff}') && !saved_text.starts_with('\u{feff}') {
        format!("\u{feff}{saved_text}")
    } else {
        saved_text.to_string()
    }
}

pub fn parse_open_diff_response(
    result: &Value,
    old_content: &str,
    planned_new: &str,
) -> anyhow::Result<DiffOutcome> {
    let items: Vec<&Value> = if let Some(arr) = result.get("content").and_then(Value::as_array) {
        arr.iter().collect()
    } else if let Some(arr) = result.as_array() {
        arr.iter().collect()
    } else {
        vec![result]
    };
    let first_text = items
        .first()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
        .and_then(|item| item.get("text").and_then(Value::as_str));
    match first_text {
        Some("FILE_SAVED" | "DIFF_ENDED") => {
            let saved = items
                .get(1)
                .and_then(|item| item.get("text").and_then(Value::as_str))
                .ok_or_else(|| anyhow::anyhow!("Not accepted"))?;
            Ok(DiffOutcome::Saved {
                old_content: old_content.to_string(),
                new_content: preserve_bom(planned_new, saved, old_content),
            })
        }
        Some("TAB_CLOSED") => Ok(DiffOutcome::Accepted {
            old_content: old_content.to_string(),
            new_content: planned_new.to_string(),
        }),
        Some("DIFF_REJECTED") => Ok(DiffOutcome::Rejected),
        _ => Err(anyhow::anyhow!("Not accepted")),
    }
}

pub fn apply_diff_outcome_to_input(
    tool: &str,
    input: &Value,
    old_content: &str,
    new_content: &str,
) -> Value {
    let mut out = input.clone();
    if let Some(obj) = out.as_object_mut() {
        match tool {
            "Edit" => {
                obj.insert("old_string".into(), Value::String(old_content.to_string()));
                obj.insert("new_string".into(), Value::String(new_content.to_string()));
                obj.insert("replace_all".into(), Value::Bool(false));
            }
            "Write" => {
                obj.insert("content".into(), Value::String(new_content.to_string()));
            }
            _ => {}
        }
    }
    out
}

fn ide_path_for_diff(local_path: &Path, running_in_windows: bool) -> String {
    let raw = local_path.to_string_lossy().into_owned();
    if !(wsl() && running_in_windows && crate::runtime_env::var("WSL_DISTRO_NAME").is_ok_and(|distro| !distro.is_empty())) {
        return raw;
    }
    if let Ok(output) = crate::platform::command("wslpath")
        .args(["-w", &raw])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !text.is_empty() {
                return text;
            }
        }
    }
    if let Some(rest) = raw.strip_prefix("/mnt/") {
        let mut chars = rest.chars();
        if let (Some(drive), Some('/')) = (chars.next(), chars.next()) {
            if drive.is_ascii_alphabetic() {
                let tail = chars.as_str().replace('/', "\\");
                return format!("{}:\\{tail}", drive.to_ascii_uppercase());
            }
        }
    }
    if let Ok(distro) = crate::runtime_env::var("WSL_DISTRO_NAME") {
        if !distro.is_empty() {
            let tail = raw.trim_start_matches('/').replace('/', "\\");
            return format!("\\\\wsl.localhost\\{distro}\\{tail}");
        }
    }
    raw
}

pub async fn close_diff_tab(tab_name: &str) {
    if connected().is_none() {
        return;
    }
    let _ = crate::mcp::call_ide_rpc("close_tab", json!({ "tab_name": tab_name })).await;
}

#[derive(Clone, Debug, PartialEq)]
pub enum DiffAnswer {
    Allow(Value),
    Deny,
}

fn diff_answer(tool: &str, input: &Value, outcome: DiffOutcome) -> DiffAnswer {
    match outcome {
        DiffOutcome::Saved { old_content, new_content } | DiffOutcome::Accepted { old_content, new_content } if old_content != new_content => {
            DiffAnswer::Allow(apply_diff_outcome_to_input(tool, input, &old_content, &new_content))
        }
        _ => DiffAnswer::Deny,
    }
}

pub struct IdeDiff {
    tab: String,
    answer: tokio::sync::oneshot::Receiver<Option<DiffAnswer>>,
    settled: bool,
}

impl IdeDiff {
    pub fn open(tool: &str, input: &Value, cwd: &Path) -> Option<IdeDiff> {
        let eligibility = diff_eligibility(tool, input, cwd, false)?;
        let tab = diff_tab_name(&eligibility.file_path);
        let (reply, answer) = tokio::sync::oneshot::channel();
        let (tool, input, name) = (tool.to_string(), input.clone(), tab.clone());
        tokio::spawn(async move {
            let answer = match open_diff_rpc(&eligibility, &name).await {
                Ok(outcome) => Some(diff_answer(&tool, &input, outcome)),
                Err(error) => {
                    crate::skills::debug_log_line(&format!("IDE diff view failed: {error}"));
                    None
                }
            };
            let _ = reply.send(answer);
        });
        Some(IdeDiff { tab, answer, settled: false })
    }

    pub(crate) fn pending(&self) -> bool {
        !self.settled
    }

    pub(crate) async fn terminal_approval(mut self) -> Option<DiffAnswer> {
        self.settled = true;
        // Closing just this tab releases openDiff with the buffer the user edited.
        // An extension which doesn't reply mustn't hold the terminal open.
        let finish = async {
            tokio::select! {
                biased;
                answer = &mut self.answer => answer.ok().flatten(),
                _ = close_diff_tab(&self.tab) => (&mut self.answer).await.ok().flatten(),
            }
        };
        tokio::time::timeout(Duration::from_secs(2), finish).await.ok().flatten()
    }

    pub fn poll(&mut self) -> Option<DiffAnswer> {
        if self.settled {
            return None;
        }
        match self.answer.try_recv() {
            Ok(answer) => {
                self.settled = true;
                answer
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                self.settled = true;
                None
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => None,
        }
    }
}

impl Drop for IdeDiff {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let tab = std::mem::take(&mut self.tab);
            runtime.spawn(async move { close_diff_tab(&tab).await });
        }
    }
}

async fn open_diff_rpc(eligibility: &DiffEligibility, tab_name: &str) -> anyhow::Result<DiffOutcome> {
    if connected().is_none() {
        anyhow::bail!("IDE client not available");
    }
    let ide_path = ide_path_for_diff(&eligibility.local_path, eligibility.running_in_windows);
    let result = crate::mcp::call_ide_rpc(
        "openDiff",
        json!({
            "old_file_path": ide_path,
            "new_file_path": ide_path,
            "new_file_contents": eligibility.new_content,
            "tab_name": tab_name,
        }),
    )
    .await;
    close_diff_tab(tab_name).await;
    let value = result?;
    parse_open_diff_response(&value, &eligibility.old_content, &eligibility.new_content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_relation_follows_path_prefixes() {
        assert!(path_under("/a/b", "/a"));
        assert!(path_under("/a", "/a"));
        assert!(!path_under("/ab", "/a"));
    }

    #[test]
    fn mention_text_matches_the_reference() {
        let (cwd, file, shown) = if cfg!(windows) { ("C:\\r", "C:\\r\\src\\a.py", "src\\a.py") } else { ("/r", "/r/src/a.py", "src/a.py") };
        let cwd = Path::new(cwd);
        let mention = Mention { file_path: file.into(), line_start: Some(2), line_end: Some(3) };
        assert_eq!(mention_text(&mention, cwd, None), format!("@{shown}#L2-3 "));
        assert_eq!(mention_text(&mention, cwd, Some('x')), format!(" @{shown}#L2-3 "));
        let whole = Mention { file_path: file.into(), line_start: None, line_end: None };
        assert_eq!(mention_text(&whole, cwd, Some(' ')), format!("@{shown} "));
    }

    #[test]
    fn folders_shorten_like_the_reference() {
        let (cwd, sub, other) = if cfg!(windows) { ("C:\\r", "C:\\r\\sub", "D:\\other") } else { ("/r", "/r/sub", "/tmp/other") };
        assert_eq!(format_workspace_folders(&[sub.into(), other.into()], 100, Path::new(cwd)), format!("sub, {other}"));
        assert_eq!(truncate_middle("abcdefghij", 5), "ab\u{2026}ij");
    }

    #[tokio::test]
    async fn disconnect_cancels_stalled_ide_protocol_requests() {
        use base64::Engine;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        use tokio::sync::oneshot;

        const BOUND: Duration = Duration::from_secs(5);
        let _connection = TEST_CONNECTION.lock().await;
        for held_method in ["initialize", "tools/list", "tools/call"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (seen_tx, seen_rx) = oneshot::channel();
            let (closed_tx, closed_rx) = oneshot::channel();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut key = String::new();
                loop {
                    let mut line = String::new();
                    socket.read_line(&mut line).await.unwrap();
                    if line == "\r\n" { break; }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("sec-websocket-key") {
                            key = value.trim().to_string();
                        }
                    }
                }
                let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
                    format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
                let accept = base64::engine::general_purpose::STANDARD.encode(digest.as_ref());
                socket.get_mut().write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: mcp\r\n\r\n").as_bytes()).await.unwrap();
                let mut seen = Some(seen_tx);
                loop {
                    let mut header = [0u8; 2];
                    if socket.read_exact(&mut header).await.is_err() { break; }
                    let mut len = u64::from(header[1] & 0x7f);
                    if len == 126 {
                        let mut bytes = [0; 2];
                        socket.read_exact(&mut bytes).await.unwrap();
                        len = u16::from_be_bytes(bytes) as u64;
                    } else if len == 127 {
                        let mut bytes = [0; 8];
                        socket.read_exact(&mut bytes).await.unwrap();
                        len = u64::from_be_bytes(bytes);
                    }
                    let mut mask = [0; 4];
                    if header[1] & 0x80 != 0 { socket.read_exact(&mut mask).await.unwrap(); }
                    let mut payload = vec![0; len as usize];
                    socket.read_exact(&mut payload).await.unwrap();
                    if header[1] & 0x80 != 0 {
                        for (index, byte) in payload.iter_mut().enumerate() { *byte ^= mask[index % 4]; }
                    }
                    if header[0] & 0x0f == 8 { break; }
                    let request: Value = serde_json::from_slice(&payload).unwrap();
                    let method = request["method"].as_str().unwrap_or("");
                    if method == held_method {
                        seen.take().unwrap().send(()).unwrap();
                        continue;
                    }
                    if request.get("id").is_none() { continue; }
                    let result = match method {
                        "initialize" => json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}),
                        "tools/list" => json!({"tools":[]}),
                        _ => json!({}),
                    };
                    let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string();
                    let bytes = reply.as_bytes();
                    let mut frame = vec![0x81];
                    if bytes.len() < 126 {
                        frame.push(bytes.len() as u8);
                    } else {
                        frame.push(126);
                        frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                    }
                    frame.extend_from_slice(bytes);
                    socket.get_mut().write_all(&frame).await.unwrap();
                }
                let _ = closed_tx.send(());
            });
            let ide = Ide {
                name: "fixture".into(), url: format!("ws://{address}/"), port: address.port(),
                workspace_folders: vec![], valid: true, contains_cwd: true,
                auth_token: None, running_in_windows: false,
            };
            let connecting = tokio::spawn(connect(ide));
            if held_method == "tools/call" {
                tokio::time::timeout(BOUND, connecting).await.unwrap().unwrap().unwrap();
                let rpc = tokio::spawn(crate::mcp::call_ide_rpc("closeAllDiffTabs", json!({})));
                tokio::time::timeout(BOUND, seen_rx).await.unwrap().unwrap();
                tokio::time::timeout(BOUND, disconnect()).await.unwrap();
                assert!(tokio::time::timeout(BOUND, rpc).await.unwrap().unwrap().is_err());
            } else {
                tokio::time::timeout(BOUND, seen_rx).await.unwrap().unwrap();
                tokio::time::timeout(BOUND, disconnect()).await.unwrap();
                assert!(tokio::time::timeout(BOUND, connecting).await.unwrap().unwrap().is_err());
            }
            tokio::time::timeout(BOUND, closed_rx).await.unwrap().unwrap();
            server.abort();
        }
    }

    #[test]
    fn diff_tool_auto_defaults_and_terminal_suppresses_eligibility() {
        assert!(diff_tool_is_auto(None));
        assert!(diff_tool_is_auto(Some("auto")));
        assert!(!diff_tool_is_auto(Some("terminal")));

        let dir = std::env::temp_dir().join(format!("claude-ide-diff-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.rs");
        std::fs::write(&file, "fn a() { let x = 1; }\n").unwrap();
        let ide = Ide {
            name: "VS Code".into(),
            url: "ws://127.0.0.1:9999/".into(),
            port: 9999,
            workspace_folders: vec![dir.display().to_string()],
            valid: true,
            contains_cwd: true,
            auth_token: None,
            running_in_windows: false,
        };
        let edit_input = json!({
            "file_path": file.display().to_string(),
            "old_string": "let x = 1;",
            "new_string": "let x = 2;",
        });
        assert!(diff_eligibility_for(&ide, false, "Edit", &edit_input, &dir, false).is_none());
        assert!(diff_eligibility_for(&ide, true, "Edit", &edit_input, &dir, true).is_none());
        assert!(diff_eligibility_for(&ide, true, "Bash", &edit_input, &dir, false).is_none());
        let eligible = diff_eligibility_for(&ide, true, "Edit", &edit_input, &dir, false).unwrap();
        assert_eq!(eligible.old_content, "fn a() { let x = 1; }\n");
        assert_eq!(eligible.new_content, "fn a() { let x = 2; }\n");

        let write_input = json!({
            "file_path": dir.join("brand_new.rs").display().to_string(),
            "content": "pub const N: usize = 42;\n",
        });
        let eligible_write = diff_eligibility_for(&ide, true, "Write", &write_input, &dir, false).unwrap();
        assert_eq!(eligible_write.old_content, "");
        assert_eq!(eligible_write.new_content, "pub const N: usize = 42;\n");
        let notebook = json!({"file_path": dir.join("a.IPYNB").display().to_string(), "content": "{}"});
        assert!(diff_eligibility_for(&ide, true, "Write", &notebook, &dir, false).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_open_diff_response_and_input_update_match_reference() {
        let saved = json!({
            "content": [
                {"type": "text", "text": "FILE_SAVED"},
                {"type": "text", "text": "edited body"}
            ]
        });
        assert_eq!(
            parse_open_diff_response(&saved, "\u{feff}old", "\u{feff}planned").unwrap(),
            DiffOutcome::Saved {
                old_content: "\u{feff}old".into(),
                new_content: "\u{feff}edited body".into(),
            }
        );
        assert_eq!(
            parse_open_diff_response(&saved, "old", "\u{feff}planned").unwrap(),
            DiffOutcome::Saved { old_content: "old".into(), new_content: "edited body".into() }
        );
        let closed = json!({"content": [{"type": "text", "text": "TAB_CLOSED"}]});
        assert_eq!(
            parse_open_diff_response(&closed, "old", "planned").unwrap(),
            DiffOutcome::Accepted {
                old_content: "old".into(),
                new_content: "planned".into(),
            }
        );
        let rejected = json!({"content": [{"type": "text", "text": "DIFF_REJECTED"}]});
        assert_eq!(
            parse_open_diff_response(&rejected, "old", "planned").unwrap(),
            DiffOutcome::Rejected
        );
        assert!(parse_open_diff_response(&json!({"content": []}), "old", "planned").is_err());

        let updated_edit = apply_diff_outcome_to_input(
            "Edit",
            &json!({"file_path": "/a.rs", "old_string": "x", "new_string": "y", "replace_all": true}),
            "old",
            "edited body",
        );
        assert_eq!(updated_edit["old_string"], "old");
        assert_eq!(updated_edit["new_string"], "edited body");
        assert_eq!(updated_edit["replace_all"], false);

        let updated_write = apply_diff_outcome_to_input(
            "Write",
            &json!({"file_path": "/a.rs", "content": "y"}),
            "old",
            "edited body",
        );
        assert_eq!(updated_write["content"], "edited body");

        let tab = diff_tab_name("/repo/src/lib.rs");
        assert!(tab.starts_with("\u{273B} [Claude Code] lib.rs ("));
        assert!(tab.ends_with(") \u{29C9}"));

        let write = json!({"file_path": "/a.rs", "content": "y"});
        assert_eq!(diff_answer("Write", &write, DiffOutcome::Rejected), DiffAnswer::Deny);
        assert_eq!(diff_answer("Write", &write, DiffOutcome::Accepted { old_content: "same".into(), new_content: "same".into() }), DiffAnswer::Deny);
        assert_eq!(
            diff_answer("Write", &write, DiffOutcome::Saved { old_content: "a".into(), new_content: "b".into() }),
            DiffAnswer::Allow(json!({"file_path": "/a.rs", "content": "b"}))
        );
    }

    #[tokio::test]
    async fn terminal_approval_keeps_the_edited_buffer_from_the_closing_tab() {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let diff = IdeDiff { tab: "fixture".into(), answer, settled: false };
        let input = json!({"file_path":"file", "content":"planned"});
        let saved = json!({"content":[{"type":"text","text":"DIFF_ENDED"},{"type":"text","text":"edited"}]});
        let outcome = parse_open_diff_response(&saved, "old", "planned").unwrap();
        reply.send(Some(diff_answer("Write", &input, outcome))).unwrap();
        assert_eq!(diff.terminal_approval().await, Some(DiffAnswer::Allow(json!({"file_path":"file","content":"edited"}))));
    }

    #[tokio::test]
    async fn open_diff_rpc_sends_open_diff_and_closes_tab() {
        use base64::Engine;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let _serial = TEST_CONNECTION.lock().await;
        const BOUND: Duration = Duration::from_secs(5);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (seen_close_tx, seen_close_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(stream);
            let mut key = String::new();
            loop {
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                if line == "\r\n" { break; }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("sec-websocket-key") {
                        key = value.trim().to_string();
                    }
                }
            }
            let digest = ring::digest::digest(
                &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
                format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
            );
            let accept = base64::engine::general_purpose::STANDARD.encode(digest.as_ref());
            socket
                .get_mut()
                .write_all(
                    format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: mcp\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut close_tx = Some(seen_close_tx);
            loop {
                let mut header = [0u8; 2];
                if socket.read_exact(&mut header).await.is_err() { break; }
                let mut len = u64::from(header[1] & 0x7f);
                if len == 126 {
                    let mut bytes = [0; 2];
                    socket.read_exact(&mut bytes).await.unwrap();
                    len = u16::from_be_bytes(bytes) as u64;
                } else if len == 127 {
                    let mut bytes = [0; 8];
                    socket.read_exact(&mut bytes).await.unwrap();
                    len = u64::from_be_bytes(bytes);
                }
                let mut mask = [0; 4];
                if header[1] & 0x80 != 0 { socket.read_exact(&mut mask).await.unwrap(); }
                let mut payload = vec![0; len as usize];
                socket.read_exact(&mut payload).await.unwrap();
                if header[1] & 0x80 != 0 {
                    for (index, byte) in payload.iter_mut().enumerate() { *byte ^= mask[index % 4]; }
                }
                if header[0] & 0x0f == 8 { break; }
                let request: Value = serde_json::from_slice(&payload).unwrap();
                let method = request["method"].as_str().unwrap_or("");
                if request.get("id").is_none() { continue; }
                let result = match method {
                    "initialize" => json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}),
                    "tools/list" => json!({"tools":[]}),
                    "tools/call" => {
                        let name = request["params"]["name"].as_str().unwrap_or("");
                        if name == "openDiff" {
                            json!({
                                "content": [
                                    {"type": "text", "text": "FILE_SAVED"},
                                    {"type": "text", "text": "saved-from-ide"}
                                ]
                            })
                        } else if name == "close_tab" {
                            if let Some(tx) = close_tx.take() {
                                let _ = tx.send(request["params"]["arguments"]["tab_name"].as_str().unwrap_or("").to_string());
                            }
                            json!({"content": []})
                        } else {
                            json!({})
                        }
                    }
                    _ => json!({}),
                };
                let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string();
                let bytes = reply.as_bytes();
                let mut frame = vec![0x81];
                if bytes.len() < 126 {
                    frame.push(bytes.len() as u8);
                } else {
                    frame.push(126);
                    frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                }
                frame.extend_from_slice(bytes);
                socket.get_mut().write_all(&frame).await.unwrap();
            }
        });
        let ide = Ide {
            name: "fixture".into(),
            url: format!("ws://{address}/"),
            port: address.port(),
            workspace_folders: vec![],
            valid: true,
            contains_cwd: true,
            auth_token: None,
            running_in_windows: false,
        };
        tokio::time::timeout(BOUND, connect(ide)).await.unwrap().unwrap();
        let eligibility = DiffEligibility {
            ide_name: "fixture".into(),
            file_path: "/tmp/demo.rs".into(),
            local_path: PathBuf::from("/tmp/demo.rs"),
            old_content: "before".into(),
            new_content: "after".into(),
            running_in_windows: false,
        };
        let tab = diff_tab_name("/tmp/demo.rs");
        let outcome = tokio::time::timeout(BOUND, open_diff_rpc(&eligibility, &tab))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            DiffOutcome::Saved {
                old_content: "before".into(),
                new_content: "saved-from-ide".into(),
            }
        );
        let closed_tab = tokio::time::timeout(BOUND, seen_close_rx).await.unwrap().unwrap();
        assert_eq!(closed_tab, tab);
        tokio::time::timeout(BOUND, disconnect()).await.unwrap();
        server.abort();
    }
}
