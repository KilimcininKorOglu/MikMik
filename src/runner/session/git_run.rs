use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use super::super::start::Log;

const SILENCE_MS: u64 = 120_000;
const RESOLVED_SILENCE_MS: u64 = 300_000;
const WORKTREE_SILENCE_MS: u64 = 600_000;
const CAP_DEFAULT_MS: u64 = 600_000;
const HARD_CAP_MS: u64 = 1_800_000;
const KILL_GRACE_MS: u64 = 5_000;
const LOG_MIN_MS: u64 = 500;
const LOG_EVERY_MS: u64 = 5_000;
const FAILURE_MAX: usize = 2_000;
const STDERR_KEEP: usize = 8_192;
const STDOUT_KEEP: usize = 10_485_760;
const LOOK_MS: u64 = 1_000;
const LOOK_AGAIN_MS: u64 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Cap {
    pub ms: u64,
    pub invalid: Option<String>,
    pub clamped: Option<String>,
}

pub(super) fn server_progress_cap(value: Option<&str>) -> Cap {
    let Some(value) = value else {
        return Cap { ms: CAP_DEFAULT_MS, invalid: None, clamped: None };
    };
    if value == "0" || value.to_lowercase() == "off" {
        return Cap { ms: 0, invalid: None, clamped: None };
    }
    let number = super::options::js_number(value);
    if number.is_finite() && number.fract() == 0.0 && number > 0.0 {
        let ms = number.clamp(SILENCE_MS as f64, HARD_CAP_MS as f64);
        return Cap { ms: ms as u64, invalid: None, clamped: (ms != number).then(|| value.to_string()) };
    }
    Cap { ms: CAP_DEFAULT_MS, invalid: Some(value.to_string()), clamped: None }
}

pub(super) fn current_cap() -> Cap {
    server_progress_cap(crate::runtime_env::var("CLAUDE_RUNNER_FETCH_SERVER_PROGRESS_CAP_MS").ok().as_deref())
}

pub(super) fn cap_notice(cap: &Cap) -> Option<String> {
    if let Some(invalid) = &cap.invalid {
        return Some(format!(
            "[byoc:git] Ignoring CLAUDE_RUNNER_FETCH_SERVER_PROGRESS_CAP_MS='{invalid}' \u{2014} expected a positive integer (milliseconds), '0' or 'off'; using default {CAP_DEFAULT_MS}"
        ));
    }
    let clamped = cap.clamped.as_ref()?;
    let side = if cap.ms == HARD_CAP_MS { "above the thirty-minute ceiling" } else { "below the two-minute floor" };
    Some(format!("[byoc:git] CLAUDE_RUNNER_FETCH_SERVER_PROGRESS_CAP_MS='{clamped}' is {side}; using {} ms", cap.ms))
}

static PROGRESS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^(Counting objects|Compressing objects|Receiving objects|Resolving deltas|Updating files|Checking out files|Filtering content):\s+(\d+)%(?:\s+\((\d+)/(\d+)\))?(?:, ([\d.]+) (KiB|MiB|GiB))?").expect("pattern")
});
static ENUMERATING: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(Enumerating objects): (\d{1,15})\b").expect("pattern"));

#[derive(Debug, Clone, PartialEq)]
struct Progress {
    label: String,
    pct: f64,
    done: Option<f64>,
    total: Option<f64>,
    bytes: Option<f64>,
    raw: String,
}

#[derive(Default)]
struct Parsed {
    display: Option<Progress>,
    client: Option<Progress>,
    server: Option<Progress>,
}

fn parse(chunk: &str, continued: bool) -> Parsed {
    let mut parsed = Parsed::default();
    for (at, line) in chunk.split(['\r', '\n']).enumerate() {
        if (continued && at == 0) || line.is_empty() {
            continue;
        }
        let remote = line.starts_with("remote: ");
        let text = if remote { &line[8..] } else { line };
        let Some(found) = PROGRESS.captures(text) else {
            if remote {
                if let Some(found) = ENUMERATING.captures(text) {
                    let done: f64 = found[2].parse().unwrap_or(0.0);
                    parsed.server = Some(Progress { label: found[1].to_string(), pct: 0.0, done: Some(done), total: None, bytes: None, raw: format!("remote: {}: {}", &found[1], js_int(done)) });
                }
            }
            continue;
        };
        let number = |at: usize| found.get(at).map(|m| m.as_str().parse::<f64>().unwrap_or(f64::NAN));
        let pct = number(2).unwrap_or(0.0);
        let bytes = match (number(5), found.get(6).map(|m| m.as_str())) {
            (Some(amount), Some(unit)) => Some((amount * unit_bytes(unit)).round()),
            _ => None,
        };
        let shown = match (found.get(3), found.get(4)) {
            (Some(done), Some(total)) => format!(" ({}/{})", done.as_str(), total.as_str()),
            _ => String::new(),
        };
        let progress = Progress {
            label: found[1].to_string(),
            pct: pct.min(100.0),
            done: number(3),
            total: number(4),
            bytes,
            raw: format!("{}{}: {}%{shown}", if remote { "remote: " } else { "" }, &found[1], &found[2]),
        };
        parsed.display = Some(progress.clone());
        if remote {
            parsed.server = Some(progress);
        } else {
            parsed.client = Some(progress);
        }
    }
    parsed
}

fn unit_bytes(unit: &str) -> f64 {
    match unit {
        "KiB" => 1024.0,
        "MiB" => 1_048_576.0,
        _ => 1_073_741_824.0,
    }
}

fn js_int(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        value.to_string()
    }
}

fn client_advanced(last: Option<&Progress>, now: &Progress) -> bool {
    let Some(last) = last else { return true };
    if now.label != last.label {
        return true;
    }
    if let (Some(done), Some(before)) = (now.done, last.done) {
        return done > before || now.bytes.unwrap_or(0.0) > last.bytes.unwrap_or(0.0);
    }
    now.pct > last.pct
}

fn server_advanced(last: Option<&Progress>, seen: &HashSet<String>, now: &Progress) -> bool {
    match last {
        None => !seen.contains(&now.label),
        Some(last) if last.label != now.label => !seen.contains(&now.label),
        Some(last) => match (now.done, last.done) {
            (Some(done), Some(before)) => done > before,
            (None, None) => now.pct > last.pct,
            _ => false,
        },
    }
}

fn resolved(progress: &Progress) -> bool {
    progress.label == "Resolving deltas" && progress.pct == 100.0
}

#[derive(Debug)]
struct Watch {
    verb: String,
    silence: u64,
    first: u64,
    budget: u64,
    deadline: u64,
    forward_at: u64,
    client: Option<Progress>,
    server: Option<Progress>,
    phases: HashSet<String>,
    server_at: Option<u64>,
    cap: u64,
    open: bool,
    shown_label: Option<String>,
    shown_pct: f64,
    shown_at: u64,
}

impl Watch {
    fn new(verb: Option<&str>, cap: u64) -> Watch {
        let silence = if verb == Some("worktree") { WORKTREE_SILENCE_MS } else { SILENCE_MS };
        Watch {
            verb: verb.unwrap_or("git").to_string(),
            silence,
            first: silence,
            budget: silence,
            deadline: silence,
            forward_at: 0,
            client: None,
            server: None,
            phases: HashSet::new(),
            server_at: None,
            cap,
            open: false,
            shown_label: None,
            shown_pct: -1.0,
            shown_at: 0,
        }
    }

    fn stderr(&mut self, chunk: &str, now: u64) -> Option<String> {
        let parsed = parse(chunk, self.open);
        if !chunk.is_empty() {
            self.open = !chunk.ends_with(['\r', '\n']);
        }
        if let Some(client) = parsed.client {
            if self.silence < RESOLVED_SILENCE_MS && resolved(&client) {
                self.silence = RESOLVED_SILENCE_MS;
                self.budget = self.silence;
                self.deadline = now + self.silence;
            }
            if client_advanced(self.client.as_ref(), &client) {
                self.forward_at = now;
                self.budget = self.silence;
                self.deadline = now + self.silence;
            }
            self.client = Some(client);
        } else if let Some(server) = parsed.server.filter(|_| self.client.is_none()) {
            if server_advanced(self.server.as_ref(), &self.phases, &server) {
                self.server = Some(server.clone());
                let left = self.cap as i64 - now as i64;
                if self.cap > 0 && left > 0 {
                    self.server_at = Some(now);
                    let held = (self.silence as i64).min(left);
                    let first_left = self.first as i64 - now as i64;
                    self.budget = if held > first_left { self.silence } else { self.first };
                    self.deadline = now + held.max(first_left).max(0) as u64;
                }
            }
            self.phases.insert(server.label);
        }
        let shown = parsed.display?;
        if self.shown_label.as_deref() != Some(shown.label.as_str()) {
            self.shown_label = Some(shown.label.clone());
            self.shown_pct = -1.0;
        }
        let since = now.saturating_sub(self.shown_at);
        if since >= LOG_MIN_MS && (since >= LOG_EVERY_MS || (shown.pct / 10.0).floor() > (self.shown_pct / 10.0).floor()) {
            self.shown_at = now;
            self.shown_pct = shown.pct;
            return Some(format!("[byoc:git] {}: {}", self.verb, shown.raw));
        }
        None
    }

    fn stuck(&self, reason: Kill, now: u64) -> String {
        let at = self.client.as_ref().map_or_else(String::new, |c| {
            let counts = match (c.total, c.done) {
                (Some(total), done) if total != 0.0 => format!(" ({}/{})", done.map_or("undefined".into(), js_int), js_int(total)),
                _ => String::new(),
            };
            format!(" at {} {}%{counts}", c.label, js_int(c.pct))
        });
        let quiet = now.saturating_sub(self.forward_at);
        let mut why = format!("no forward progress for {quiet}ms (budget {}ms){at}", self.budget);
        let mut server_part = String::new();
        if let (None, Some(server), Some(server_at)) = (&self.client, &self.server, self.server_at) {
            let counts = match server.done {
                Some(done) if server.pct > 0.0 => format!(" {}% ({}{})", js_int(server.pct), js_int(done), server.total.map_or(String::new(), |t| format!("/{}", js_int(t)))),
                Some(done) => format!(" {}", js_int(done)),
                None => format!(" {}%", js_int(server.pct)),
            };
            server_part = format!(" \u{2014} no pack data received; server-side progress last advanced {}ms ago at {}{counts}", now - server_at, server.label);
            why = if self.cap >= self.first && now >= self.cap {
                format!("pre-transfer cap {}ms reached with no client-side progress{server_part}", self.cap)
            } else {
                format!("no client-side progress for {now}ms and server-side progress stopped advancing (budget {}ms){server_part}", self.budget)
            };
        }
        match reason {
            Kill::Silence => why,
            Kill::HardCap => format!("hard cap {HARD_CAP_MS}ms after {now}ms{at}{server_part}"),
            Kill::Escalated => format!("did not exit within {KILL_GRACE_MS}ms of SIGTERM (D-state? \u{2014} last forward {quiet}ms ago){at}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kill {
    Silence,
    HardCap,
    Escalated,
}

impl Kill {
    fn word(self) -> &'static str {
        match self {
            Kill::Silence => "silence",
            Kill::HardCap => "hard-cap",
            Kill::Escalated => "escalated",
        }
    }
}

static FAILURE_LINE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^(remote:\s+)?(fatal|error):").expect("pattern"));

fn progress_line(line: &str) -> bool {
    let remote = line.starts_with("remote: ");
    let text = if remote { &line[8..] } else { line };
    PROGRESS.is_match(text) || (remote && ENUMERATING.is_match(text))
}

fn failure_first(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').filter(|line| FAILURE_LINE.is_match(line)).collect();
    if lines.is_empty() {
        return text.to_string();
    }
    let head = lines.join("\n");
    if text.starts_with(&head) {
        return text.to_string();
    }
    format!("{head}\n{text}")
}

fn failure_text(stderr: &str, cut: bool) -> String {
    let text = if cut { stderr.find(['\r', '\n']).map_or("", |at| &stderr[at + 1..]) } else { stderr };
    let kept: Vec<&str> = text.split(['\r', '\n']).filter(|line| !line.is_empty() && !progress_line(line)).collect();
    let shown = failure_first(&kept.join("\n"));
    let count = shown.chars().count();
    if FAILURE_LINE.is_match(&shown) {
        shown.chars().take(FAILURE_MAX).collect()
    } else {
        shown.chars().skip(count.saturating_sub(FAILURE_MAX)).collect()
    }
}

fn keep_tail(kept: &mut String, chunk: &str, cut: &mut bool) {
    kept.push_str(chunk);
    let count = kept.chars().count();
    if count > STDERR_KEEP {
        *cut = true;
        *kept = kept.chars().skip(count - STDERR_KEEP).collect();
    }
}

pub(super) async fn run(mut command: tokio::process::Command, cwd: Option<&Path>, args: &[&str], log: Option<&Log>, stop: &CancellationToken) -> Result<String, String> {
    run_capped(&mut command, cwd, args, log, stop, current_cap().ms).await
}

async fn run_capped(command: &mut tokio::process::Command, cwd: Option<&Path>, args: &[&str], log: Option<&Log>, stop: &CancellationToken, cap: u64) -> Result<String, String> {
    let protocols_off = command.as_std().get_envs().any(|(key, value)| key == "GIT_ALLOW_PROTOCOL" && value.is_some_and(|v| v == "none"));
    command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    command.envs([("GIT_TERMINAL_PROMPT", "0"), ("LC_ALL", "C"), ("GIT_PROGRESS_DELAY", "0")]);
    if !protocols_off {
        let ssh = crate::runtime_env::var("GIT_SSH_COMMAND").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "ssh".into());
        command.env("GIT_SSH_COMMAND", format!("{ssh} -o BatchMode=yes -o ConnectTimeout=30"));
    }
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let verb = super::git_verb(args);
    let failed = |why: &str, detail: String| format!("git {} failed{why}: {detail}", verb.unwrap_or("?"));
    let mut child = command.spawn().map_err(|e| failed("", e.to_string()))?;
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let reader = tokio::spawn(async move {
        let mut kept = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n) = stdout.read(&mut buf).await {
            if n == 0 {
                break;
            }
            if kept.len() < STDOUT_KEEP {
                kept.extend_from_slice(&buf[..n]);
            }
        }
        kept
    });
    let started = Instant::now();
    let elapsed = || started.elapsed().as_millis() as u64;
    let mut watch = Watch::new(verb, cap);
    let mut kept = String::new();
    let mut cut = false;
    let mut buf = [0u8; 8192];
    let mut stderr_open = true;
    let mut status = None;
    let mut killed: Option<(Kill, u64)> = None;
    loop {
        if status.is_some() && !stderr_open {
            break;
        }
        let deadline = match killed {
            Some((_, at)) => at + KILL_GRACE_MS,
            None => watch.deadline.min(HARD_CAP_MS),
        };
        let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(started + Duration::from_millis(deadline)));
        tokio::select! {
            read = stderr.read(&mut buf), if stderr_open => match read {
                Ok(0) | Err(_) => stderr_open = false,
                Ok(n) => {
                    let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                    keep_tail(&mut kept, &chunk, &mut cut);
                    if let Some(line) = watch.stderr(&chunk, elapsed()) {
                        if let Some(log) = log {
                            log.debug(&line);
                        }
                    }
                }
            },
            exited = child.wait(), if status.is_none() => {
                status = Some(exited.map_err(|e| failed("", e.to_string()))?);
            }
            _ = sleep, if status.is_none() => {
                let now = elapsed();
                match killed {
                    Some(_) => {
                        let _ = child.start_kill();
                        stuck_line(log, &watch, Kill::Escalated, now, args, cwd);
                        let detail = if kept.is_empty() { "git did not exit after SIGTERM".to_string() } else { failure_text(&kept, cut) };
                        return Err(failed(" (watchdog: escalated)", detail));
                    }
                    None => {
                        let reason = if now >= HARD_CAP_MS { Kill::HardCap } else { Kill::Silence };
                        if let Some(pid) = child.id() {
                            // SAFETY: `pid` is this run's own live child.
                            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                        }
                        killed = Some((reason, now));
                    }
                }
            }
            _ = stop.cancelled() => return Err("aborted".into()),
        }
    }
    let stdout = String::from_utf8_lossy(&reader.await.unwrap_or_default()).into_owned();
    let status = status.expect("exited");
    if let Some((reason, _)) = killed {
        stuck_line(log, &watch, reason, elapsed(), args, cwd);
        let detail = if kept.is_empty() { failure_first(&stdout).chars().take(FAILURE_MAX).collect() } else { failure_text(&kept, cut) };
        return Err(failed(&format!(" (watchdog: {})", reason.word()), detail));
    }
    if status.success() {
        return Ok(stdout);
    }
    let detail = if kept.is_empty() {
        let shown = if stdout.is_empty() { exit_text(&status) } else { stdout };
        failure_first(&shown).chars().take(FAILURE_MAX).collect()
    } else {
        failure_text(&kept, cut)
    };
    Err(failed("", detail))
}

fn exit_text(status: &std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (_, Some(signal)) => format!("git exited on signal {}", super::signal_name(signal)),
        (Some(code), None) => format!("git exited with code {code}"),
        (None, None) => "git exited".into(),
    }
}

fn stuck_line(log: Option<&Log>, watch: &Watch, reason: Kill, now: u64, args: &[&str], cwd: Option<&Path>) {
    if let Some(log) = log {
        let dir = cwd.map_or_else(|| ".".to_string(), |d| d.to_string_lossy().into_owned());
        log.debug(&format!("[runner:stuck] git {} (dir={dir}) \u{2014} {} \u{2014} killing subprocess", super::redact(&args.join(" ")), watch.stuck(reason, now)));
    }
}

fn in_git_folder(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let start = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let across = crate::runtime_env::var_os("GIT_DISCOVERY_ACROSS_FILESYSTEM").is_some_and(|v| !v.is_empty());
    let device = match std::fs::metadata(&start) {
        Ok(meta) => meta.dev(),
        Err(error) => return !missing(&error),
    };
    let present = |path: &Path, test: &dyn Fn(&std::fs::Metadata) -> bool| match std::fs::symlink_metadata(path) {
        Ok(meta) => test(&meta),
        Err(error) => !missing(&error),
    };
    let mut at = start.as_path();
    loop {
        let head = present(&at.join("HEAD"), &|meta| !meta.is_dir() && !(meta.is_file() && meta.len() == 0));
        if head && (present(&at.join("refs"), &|_| true) || present(&at.join("commondir"), &|_| true)) {
            return true;
        }
        let Some(parent) = at.parent() else { return false };
        if !across {
            match std::fs::metadata(parent) {
                Ok(meta) if meta.dev() == device => {}
                Ok(_) => return false,
                Err(error) if missing(&error) => return false,
                Err(_) => {}
            }
        }
        at = parent;
    }
}

fn missing(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
}

async fn looks_in_git_folder(dir: &Path, ms: u64) -> bool {
    let dir = dir.to_path_buf();
    match tokio::time::timeout(Duration::from_millis(ms), tokio::task::spawn_blocking(move || in_git_folder(&dir))).await {
        Ok(Ok(found)) => found,
        _ => true,
    }
}

pub(super) fn ceiling(dir: &Path) -> Option<String> {
    let parent = std::fs::canonicalize(dir.join("..")).ok()?;
    let mut parts = vec![parent.to_string_lossy().into_owned()];
    if let Some(existing) = crate::runtime_env::var("GIT_CEILING_DIRECTORIES").ok().filter(|v| !v.is_empty()) {
        parts.push(existing);
    }
    Some(parts.join(":"))
}

pub(super) fn unreadable_dot_git(dir: &Path) -> String {
    format!(
        "Git cannot read the .git in {} as a repository. The next start sets it up anew. If the folder is still there, save what is needed from it first. If that start fails too, whoever runs this runner can repair it, or remove that folder when no session is using it. The next session will clone it again.",
        dir.display()
    )
}

pub(super) async fn pin_git_dir(dir: &Path, prefix: &[&str], ceiling: Option<&str>, stop: &CancellationToken) -> Result<Vec<&'static str>, String> {
    if crate::runtime_env::var_os("GIT_DIR").is_some() || !looks_in_git_folder(dir, LOOK_MS).await {
        return Ok(Vec::new());
    }
    let check = |pin: bool| {
        let mut command = crate::platform::command_async("git");
        command.args(prefix);
        if pin {
            command.args(["--git-dir", ".git"]);
        }
        command.envs([("GIT_NO_LAZY_FETCH", "1"), ("GIT_ALLOW_PROTOCOL", "none"), ("GIT_SSH_COMMAND", "false"), ("GIT_NO_REPLACE_OBJECTS", "1"), ("GIT_TERMINAL_PROMPT", "0")]).env_remove("CLAUDE_CODE_SESSION_ACCESS_TOKEN");
        if let Some(ceiling) = ceiling {
            command.env("GIT_CEILING_DIRECTORIES", ceiling);
        }
        command
    };
    let checked = async {
        run(check(true), Some(dir), &["rev-parse", "--git-dir"], None, stop).await?;
        run(check(false), Some(dir), &["rev-parse", "--git-dir"], None, stop).await
    };
    match checked.await {
        Ok(_) => Ok(vec!["--git-dir", ".git"]),
        Err(error) => {
            if stop.is_cancelled() {
                return Err(error);
            }
            if !looks_in_git_folder(dir, LOOK_AGAIN_MS).await {
                return Ok(Vec::new());
            }
            if error.to_lowercase().contains("fatal: not a git repository") {
                Err(unreadable_dot_git(dir))
            } else {
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_progress_cap_is_read_clamped_or_ignored_with_a_notice() {
        assert_eq!(server_progress_cap(None), Cap { ms: 600_000, invalid: None, clamped: None });
        assert_eq!(server_progress_cap(Some("0")).ms, 0);
        assert_eq!(server_progress_cap(Some("OFF")).ms, 0);
        assert_eq!(server_progress_cap(Some("900000")), Cap { ms: 900_000, invalid: None, clamped: None });
        let low = server_progress_cap(Some("1000"));
        assert_eq!(low.ms, 120_000);
        assert_eq!(cap_notice(&low).unwrap(), "[byoc:git] CLAUDE_RUNNER_FETCH_SERVER_PROGRESS_CAP_MS='1000' is below the two-minute floor; using 120000 ms");
        let high = server_progress_cap(Some("1e7"));
        assert_eq!(cap_notice(&high).unwrap(), "[byoc:git] CLAUDE_RUNNER_FETCH_SERVER_PROGRESS_CAP_MS='1e7' is above the thirty-minute ceiling; using 1800000 ms");
        for bad in ["soon", "-5", "1.5", ""] {
            let cap = server_progress_cap(Some(bad));
            assert_eq!(cap.ms, 600_000, "{bad}");
            assert_eq!(
                cap_notice(&cap).unwrap(),
                format!("[byoc:git] Ignoring CLAUDE_RUNNER_FETCH_SERVER_PROGRESS_CAP_MS='{bad}' \u{2014} expected a positive integer (milliseconds), '0' or 'off'; using default 600000")
            );
        }
        assert_eq!(cap_notice(&server_progress_cap(Some("off"))), None);
    }

    #[test]
    fn server_progress_holds_a_fetch_open_only_up_to_the_cap() {
        let mut held = Watch::new(Some("fetch"), 600_000);
        assert_eq!(held.deadline, 120_000);
        held.stderr("remote: Enumerating objects: 10\n", 100_000);
        assert_eq!(held.deadline, 220_000);
        held.stderr("remote: Counting objects:  50% (5/10)\r", 200_000);
        assert_eq!(held.deadline, 320_000);
        held.stderr("remote: Counting objects:  50% (5/10)\r", 300_000);
        assert_eq!(held.deadline, 320_000);
        held.stderr("remote: Counting objects:  60% (6/10)\r", 550_000);
        assert_eq!(held.deadline, 600_000, "the cap ends the hold");
        held.stderr("remote: Counting objects:  70% (7/10)\r", 600_000);
        assert_eq!(held.deadline, 600_000);
        assert_eq!(
            held.stuck(Kill::Silence, 600_000),
            "pre-transfer cap 600000ms reached with no client-side progress \u{2014} no pack data received; server-side progress last advanced 50000ms ago at Counting objects 70% (7/10)"
        );

        let mut off = Watch::new(Some("fetch"), 0);
        off.stderr("remote: Counting objects:  50% (5/10)\r", 100_000);
        assert_eq!(off.deadline, 120_000, "with the cap off server progress holds nothing");

        let mut client = Watch::new(Some("fetch"), 0);
        client.stderr("Receiving objects:  10% (1/10), 1.00 MiB | 1 MiB/s\r", 100_000);
        assert_eq!(client.deadline, 220_000);
        let line = client.stderr("Resolving deltas: 100% (4/4)\n", 150_000);
        assert_eq!(client.deadline, 450_000, "resolved deltas get five minutes");
        assert_eq!(line.as_deref(), Some("[byoc:git] fetch: Resolving deltas: 100% (4/4)"));
        client.stderr("remote: Counting objects: 100% (9/9)\n", 400_000);
        assert_eq!(client.deadline, 450_000);
        assert_eq!(client.stuck(Kill::Silence, 450_000), "no forward progress for 300000ms (budget 300000ms) at Resolving deltas 100% (4/4)");
        assert_eq!(Watch::new(Some("worktree"), 0).deadline, 600_000);
    }

    #[test]
    fn a_failure_leaves_out_progress_and_leads_with_the_fatal_line() {
        let stderr = "remote: Enumerating objects: 5\rremote: Counting objects: 100% (5/5)\nwarning: shallow\nfatal: couldn't find remote ref nope\n";
        assert_eq!(failure_text(stderr, false), "fatal: couldn't find remote ref nope\nwarning: shallow\nfatal: couldn't find remote ref nope");
        assert_eq!(failure_text("partial line\nfatal: gone\n", true), "fatal: gone");
    }

    #[tokio::test]
    async fn a_checkout_that_looks_like_a_git_folder_is_pinned_to_its_own_dot_git() {
        let root = std::env::temp_dir().join(format!("claude-runner-pin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let status = std::process::Command::new("git").args(["init", "-q"]).current_dir(&root).status().unwrap();
        assert!(status.success());
        let stop = CancellationToken::new();
        let ceiling = ceiling(&root);
        assert!(pin_git_dir(&root, &[], ceiling.as_deref(), &stop).await.unwrap().is_empty());
        std::fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(root.join("refs")).unwrap();
        assert_eq!(pin_git_dir(&root, &[], ceiling.as_deref(), &stop).await.unwrap(), vec!["--git-dir", ".git"]);
        std::fs::remove_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        assert_eq!(pin_git_dir(&root, &[], ceiling.as_deref(), &stop).await.unwrap_err(), unreadable_dot_git(&root));
        let _ = std::fs::remove_dir_all(&root);
    }
}
