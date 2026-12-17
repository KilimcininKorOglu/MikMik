mod health;
mod hook;
mod poll;
mod scm;

use super::api::Api;
use super::options::{js_number, parse_int, resolve_path};
use super::start::Log;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const HELP: &str = include_str!("../../assets/subhelp/self_hosted_runner_orchestrator.txt");
const USAGE_TAIL: &str = "Run 'claude self-hosted-runner orchestrator --help' for usage.";
const DEFAULT_API_URL: &str = "https://api.anthropic.com";
const DEFAULT_HEALTH_PORT: i64 = 8080;
const SPAWN_MARGIN_MS: f64 = 40_000.0;
const EXIT_SLACK_MS: f64 = 15_000.0;

struct Options {
    api_url: String,
    hooks_dir: Option<String>,
    pool_secret_file: Option<String>,
    health_port: i64,
    health_host: Option<String>,
    hook_concurrency: i64,
    hook_timeout_ms: f64,
    expected_spawn_seconds: i64,
    hook_labels: Vec<(String, hook::Allowed)>,
    min_idle: i64,
    scm_host: Option<(String, u16)>,
    scm_id: Option<i64>,
    scm_provider: Option<String>,
    scm_ca_file: Option<String>,
    scm_rewrite: Option<(String, String, u16)>,
    scm: Option<scm::Connector>,
    debug_dir: Option<String>,
    shutdown_drain_ms: f64,
    log_level: String,
    hook_env: Vec<(String, String)>,
}

fn proxy_authorization_refusal(args: &[String]) -> Result<(), String> {
    let flag = args.iter().find(|arg| *arg == "--proxy-authorization-command" || *arg == "--proxy-authorization-file").cloned();
    let named = flag.or_else(|| {
        ["SELF_HOSTED_RUNNER_PROXY_AUTHORIZATION_COMMAND", "SELF_HOSTED_RUNNER_PROXY_AUTHORIZATION_FILE"]
            .into_iter()
            .find(|name| crate::runtime_env::var(name).is_ok_and(|v| !v.trim().is_empty()))
            .map(str::to_string)
    });
    match named {
        Some(name) => Err(format!(
            "{name} is not yet supported with the orchestrator subcommand (only worker runners mint Proxy-Authorization for their egress proxy today). Unset it for the orchestrator process; the runners it spawns can still use it."
        )),
        None => Ok(()),
    }
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        api_url: DEFAULT_API_URL.into(),
        hooks_dir: crate::runtime_env::var("SELF_HOSTED_RUNNER_HOOKS_DIR").ok().filter(|v| !v.is_empty()).map(|v| resolve_path(&v)),
        pool_secret_file: None,
        health_port: DEFAULT_HEALTH_PORT,
        health_host: None,
        hook_concurrency: 4,
        hook_timeout_ms: 60000.0,
        expected_spawn_seconds: 120,
        hook_labels: Vec::new(),
        min_idle: 0,
        scm_host: None,
        scm_id: None,
        scm_provider: None,
        scm_ca_file: None,
        scm_rewrite: None,
        scm: None,
        debug_dir: crate::runtime_env::var("SELF_HOSTED_RUNNER_DEBUG_DIR").ok(),
        shutdown_drain_ms: 0.0,
        log_level: "info".into(),
        hook_env: Vec::new(),
    };
    if let Ok(text) = crate::runtime_env::var("SELF_HOSTED_RUNNER_HEALTH_PORT") {
        if !text.is_empty() {
            match parse_int(&text) {
                Some(port) if (0..=65535).contains(&port) => options.health_port = port,
                _ => return Err(format!("SELF_HOSTED_RUNNER_HEALTH_PORT must be an integer in [0, 65535], got: \"{text}\"")),
            }
        }
    }
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let next = args.get(index + 1).map(String::as_str);
        let value = next.filter(|v| !v.is_empty());
        match flag {
            "--api-url" => {
                if let Some(url) = value {
                    options.api_url = url.to_string();
                    index += 1;
                }
            }
            "--debug-dir" => {
                if let Some(dir) = value {
                    options.debug_dir = Some(dir.to_string());
                    index += 1;
                }
            }
            "--pool-secret-file" | "--environment-secret-file" => {
                if flag == "--pool-secret-file" {
                    eprintln!("[runner:warn] --pool-secret-file is deprecated; use --environment-secret-file");
                }
                if let Some(path) = value {
                    options.pool_secret_file = Some(path.to_string());
                    index += 1;
                }
            }
            "--hooks-dir" => {
                if let Some(path) = value {
                    options.hooks_dir = Some(resolve_path(path));
                    index += 1;
                }
            }
            "--health-port" => {
                if let Some(text) = value {
                    match parse_int(text) {
                        Some(port) if (0..=65535).contains(&port) => options.health_port = port,
                        _ => return Err(format!("--health-port must be an integer in [0, 65535] (0 disables), got: {text}")),
                    }
                    index += 1;
                }
            }
            "--health-host" => {
                if next != Some("127.0.0.1") {
                    return Err("--health-host must be 127.0.0.1 (leave it out to listen on every network interface)".into());
                }
                options.health_host = Some("127.0.0.1".into());
                index += 1;
            }
            "--hook-concurrency" => {
                if let Some(text) = value {
                    match parse_int(text) {
                        Some(n) if (1..=100).contains(&n) => options.hook_concurrency = n,
                        _ => return Err(format!("--hook-concurrency must be an integer in [1, 100], got: {text}")),
                    }
                    index += 1;
                }
            }
            "--hook-timeout" => {
                if let Some(text) = value {
                    let n = js_number(text);
                    if !n.is_finite() || n <= 0.0 {
                        return Err(format!("--hook-timeout must be a positive number of seconds, got: {text}"));
                    }
                    options.hook_timeout_ms = n * 1000.0;
                    index += 1;
                }
            }
            "--expected-spawn-seconds" => {
                if let Some(text) = value {
                    match parse_int(text) {
                        Some(n) if (10..=3600).contains(&n) && n.to_string() == text.trim() => options.expected_spawn_seconds = n,
                        _ => return Err(format!("--expected-spawn-seconds must be an integer in [10, 3600], got: {text}")),
                    }
                    index += 1;
                }
            }
            "--hook-label" => {
                let (label, allowed) = hook::parse_label(next.unwrap_or_default())?;
                if args.get(index + 2).is_some_and(|word| !word.starts_with('-')) {
                    return Err("--hook-label takes one argument: put commas between the words, as in size=small,large, and give each label a flag of its own".into());
                }
                if options.hook_labels.iter().any(|(known, _)| *known == label) {
                    return Err("--hook-label names one label twice: give all its values in one flag, as in size=small,large".into());
                }
                options.hook_labels.push((label, allowed));
                index += 1;
            }
            "--min-idle" => {
                if let Some(text) = value {
                    match parse_int(text) {
                        Some(n) if (0..=200).contains(&n) && n.to_string() == text.trim() => options.min_idle = n,
                        _ => return Err("--min-idle must be an integer in [0, 200]".into()),
                    }
                    index += 1;
                }
            }
            "--scm-connector-host" => {
                let Some(text) = value else { return Err("--scm-connector-host requires HOST[:PORT]".into()) };
                options.scm_host = Some(scm::parse_host(text)?);
                index += 1;
            }
            "--scm-connector-id" => {
                let Some(text) = value else { return Err("--scm-connector-id requires an integer".into()) };
                match parse_int(text) {
                    Some(n) if n >= 1 && n.to_string() == text.trim() => options.scm_id = Some(n),
                    _ => return Err("--scm-connector-id must be a positive integer".into()),
                }
                index += 1;
            }
            "--scm-connector-provider" => {
                let Some(text) = value else { return Err("--scm-connector-provider requires a value".into()) };
                let valid = (1..=32).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
                if !valid {
                    return Err("--scm-connector-provider must match ^[a-z0-9-]{1,32}$".into());
                }
                options.scm_provider = Some(text.to_string());
                index += 1;
            }
            "--scm-connector-ca-file" => {
                let Some(path) = value else { return Err("--scm-connector-ca-file requires a path".into()) };
                options.scm_ca_file = Some(path.to_string());
                index += 1;
            }
            "--scm-connector-host-rewrite" => {
                let Some(text) = value else { return Err("--scm-connector-host-rewrite requires <from>=<to_host:to_port>".into()) };
                options.scm_rewrite = Some(scm::parse_rewrite(text)?);
                index += 1;
            }
            "--shutdown-drain-sec" => {
                if let Some(text) = value {
                    match parse_int(text) {
                        Some(n) if (0..=3600).contains(&n) && n.to_string() == text.trim() => options.shutdown_drain_ms = n as f64 * 1000.0,
                        _ => return Err("--shutdown-drain-sec must be a whole number of seconds from 0 to 3600 (0 turns the drain off)".into()),
                    }
                    index += 1;
                }
            }
            "--log-level" => {
                if let Some(text) = value {
                    options.log_level = text.to_string();
                    index += 1;
                }
            }
            "--agent-proxy-url" => {
                index += 1;
                match args.get(index) {
                    Some(url) if !url.trim().is_empty() && !url.starts_with("--") => {
                        super::start::agent_proxy_url(Some(url.clone()), "--agent-proxy-url")?;
                        options.hook_env.retain(|(name, _)| name != "SELF_HOSTED_RUNNER_AGENT_PROXY_URL");
                        options.hook_env.push(("SELF_HOSTED_RUNNER_AGENT_PROXY_URL".into(), url.clone()));
                    }
                    _ => return Err("--agent-proxy-url requires your proxy's https:// URL".into()),
                }
            }
            "--no-agent-proxy-session-tokens" => {
                options.hook_env.retain(|(name, _)| name != "SELF_HOSTED_RUNNER_NO_AGENT_PROXY_SESSION_TOKENS");
                options.hook_env.push(("SELF_HOSTED_RUNNER_NO_AGENT_PROXY_SESSION_TOKENS".into(), "1".into()));
            }
            other if other.starts_with("--") => return Err(format!("unknown flag {other}")),
            _ => {}
        }
        index += 1;
    }
    if let Some((host, port)) = options.scm_host.clone() {
        let Some(id) = options.scm_id else {
            return Err("--scm-connector-id is required when --scm-connector-host is set".into());
        };
        options.scm = Some(scm::Connector { host, port, provider: options.scm_provider.clone().unwrap_or_else(|| "ghe".into()), id, ca_file: options.scm_ca_file.clone(), rewrite: options.scm_rewrite.clone() });
    } else if options.scm_id.is_some() || options.scm_provider.is_some() || options.scm_ca_file.is_some() || options.scm_rewrite.is_some() {
        return Err("--scm-connector-id / --scm-connector-provider / --scm-connector-ca-file / --scm-connector-host-rewrite require --scm-connector-host".into());
    }
    if !options.hook_labels.is_empty() && options.min_idle > 0 {
        return Err("--hook-label cannot be used with --min-idle: a standby runner ignores the labels of the session that it takes. Remove one of the two".into());
    }
    if options.hook_timeout_ms + hook::KILL_GRACE_MS >= options.expected_spawn_seconds as f64 * 1000.0 {
        return Err(format!(
            "--hook-timeout ({}s) + {}s SIGKILL grace must be less than --expected-spawn-seconds ({}s) \u{2014} otherwise an HA replica re-claims the lease while this hook is still running and both spawn a runner",
            js_number_text(options.hook_timeout_ms / 1000.0),
            js_number_text(hook::KILL_GRACE_MS / 1000.0),
            options.expected_spawn_seconds
        ));
    }
    let proxy = options.hook_env.iter().find(|(name, _)| name == "SELF_HOSTED_RUNNER_AGENT_PROXY_URL").map(|(_, url)| url.clone()).or_else(|| crate::runtime_env::var("SELF_HOSTED_RUNNER_AGENT_PROXY_URL").ok());
    super::start::agent_proxy_url(proxy, "SELF_HOSTED_RUNNER_AGENT_PROXY_URL")?;
    Ok(options)
}

fn js_number_text(value: f64) -> String {
    crate::plugin_eval::results::js_number(value)
}

fn spawn_hook(dir: Option<&str>) -> Result<String, String> {
    let Some(dir) = dir else {
        return Err("orchestrator requires --hooks-dir (or SELF_HOSTED_RUNNER_HOOKS_DIR) \u{2014} no spawn-runner hook directory configured".into());
    };
    let path = std::path::Path::new(dir).join("spawn-runner").to_string_lossy().into_owned();
    let meta = std::fs::metadata(&path).map_err(|error| {
        let detail = match crate::platform::errno(&error) {
            Some(2) => format!("ENOENT: no such file or directory, stat '{path}'"),
            _ => error.to_string(),
        };
        format!("spawn-runner hook not found at {path} \u{2014} the orchestrator cannot start without it ({detail})")
    })?;
    if !meta.is_file() {
        return Err(format!("spawn-runner hook at {path} is not a regular file"));
    }
    if meta.permissions().mode() & 0o111 == 0 {
        return Err(format!("spawn-runner hook at {path} is not executable (chmod +x {path})"));
    }
    Ok(path)
}

fn read_secret(options: &Options) -> Result<String, String> {
    if let Some(path) = options.pool_secret_file.as_deref() {
        return std::fs::read_to_string(path).map(|t| t.trim().to_string()).map_err(|error| match crate::platform::errno(&error) {
            Some(2) => format!("ENOENT: no such file or directory, open '{path}'"),
            _ => error.to_string(),
        });
    }
    if let Some(value) = crate::runtime_env::var("SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET").ok().filter(|v| !v.is_empty()) {
        return Ok(value.trim().to_string());
    }
    if let Some(value) = crate::runtime_env::var("SELF_HOSTED_RUNNER_POOL_SECRET").ok().filter(|v| !v.is_empty()) {
        eprintln!("[runner:warn] SELF_HOSTED_RUNNER_POOL_SECRET is deprecated; use SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET");
        return Ok(value.trim().to_string());
    }
    Err("No environment secret provided. Use --environment-secret-file or set SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET.".into())
}

fn environment_id(secret: &str) -> Result<String, String> {
    match super::start::jwt_payload(secret).as_ref().and_then(|c| c.get("ccr:pool_id")).and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
        Some(id) => Ok(id.to_string()),
        None => Err("environment secret is missing the ccr:pool_id claim \u{2014} cannot derive the environment ID for spawn-hint polling".into()),
    }
}

fn spawn_margin_warning(options: &Options) -> Option<String> {
    let margin = options.expected_spawn_seconds as f64 * 1000.0 - options.hook_timeout_ms;
    (options.hook_concurrency != 1 && margin < SPAWN_MARGIN_MS).then(|| {
        format!(
            "[runner:warn] --expected-spawn-seconds ({}s) is less than {}s above --hook-timeout ({}s): after a slow poll answer, a second hook may be started for a session whose hook hangs, before the first is killed",
            options.expected_spawn_seconds,
            js_number_text(SPAWN_MARGIN_MS / 1000.0),
            js_number_text(options.hook_timeout_ms / 1000.0)
        )
    })
}

struct Signals {
    log: Log,
    drain_ms: f64,
    abort: CancellationToken,
    drain: Option<poll::Drain>,
    drain_timer: Mutex<Option<tokio::task::JoinHandle<()>>>,
    signalled: std::sync::atomic::AtomicBool,
}

impl Signals {
    fn signal(&self, term: bool) -> bool {
        if let Some(drain) = self.drain.as_ref().filter(|_| !self.abort.is_cancelled()) {
            if term && !drain.stop.is_cancelled() {
                self.log.line(&format!(
                    "Received SIGTERM, stopping poll loop; the poll in flight and running hooks have up to {}s to end...",
                    js_number_text(self.drain_ms / 1000.0)
                ));
                *drain.abort_at.lock().unwrap() = Some(Instant::now() + Duration::from_millis(self.drain_ms as u64));
                let (log, abort, ms) = (self.log.clone(), self.abort.clone(), self.drain_ms);
                *self.drain_timer.lock().unwrap() = Some(tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(ms as u64)).await;
                    log.line("Shutdown drain time is over, stopping what is still running...");
                    abort.cancel();
                }));
                drain.stop.cancel();
                return true;
            }
            self.log.line(if drain.stop.is_cancelled() { "Received a second shutdown signal, stopping what is still running..." } else { "Received SIGINT, stopping poll loop and running hooks..." });
            if let Some(timer) = self.drain_timer.lock().unwrap().take() {
                timer.abort();
            }
            *drain.abort_at.lock().unwrap() = Some(Instant::now());
            drain.stop.cancel();
            self.abort.cancel();
            return true;
        }
        if self.signalled.load(std::sync::atomic::Ordering::SeqCst) || self.drain.is_some() {
            self.log.line("Forced shutdown");
            return false;
        }
        self.signalled.store(true, std::sync::atomic::Ordering::SeqCst);
        self.log.line("Received shutdown signal, stopping poll loop...");
        self.abort.cancel();
        true
    }
}

struct Serve {
    options: Options,
    hook_path: String,
    secret: String,
    pool_id: String,
    orchestrator_uuid: String,
    hostname: String,
    log: Log,
    poll_interval_ms: f64,
    kill_grace_ms: f64,
    real_signals: bool,
    test_signals: Option<tokio::sync::mpsc::UnboundedReceiver<&'static str>>,
}

async fn serve(s: Serve) -> i32 {
    let Serve { options, hook_path, secret, pool_id, orchestrator_uuid, hostname, log, poll_interval_ms, kill_grace_ms, real_signals, test_signals } = s;
    let debug_log = log.clone();
    let api = Arc::new(Api::new(&options.api_url, Vec::new(), Box::new(move |line| debug_log.debug(line))));
    let state: health::Shared = Arc::new(Mutex::new(health::State::new(&orchestrator_uuid, &hostname, &pool_id)));
    let page = (options.health_port > 0).then(|| health::listen(options.health_port as u16, options.health_host.clone(), state.clone(), log.clone()));
    let abort = CancellationToken::new();
    let drain = (options.shutdown_drain_ms > 0.0).then(|| poll::Drain { stop: CancellationToken::new(), abort_at: Arc::new(Mutex::new(None)) });
    let signals = Arc::new(Signals {
        log: log.clone(),
        drain_ms: options.shutdown_drain_ms,
        abort: abort.clone(),
        drain: drain.clone(),
        drain_timer: Mutex::new(None),
        signalled: std::sync::atomic::AtomicBool::new(false),
    });
    super::start::warn_expiry(&secret, "orchestrator", &log);
    let debug_dir = options.debug_dir.map(|dir| Arc::new(hook::DebugFiles::new(dir)));
    let mut watchers = Vec::new();
    if real_signals {
        use tokio::signal::unix::{signal, SignalKind};
        for (kind, term) in [(SignalKind::terminate(), true), (SignalKind::interrupt(), false)] {
            let Ok(mut stream) = signal(kind) else { continue };
            let debug = debug_dir.clone();
            let signals = signals.clone();
            watchers.push(tokio::spawn(async move {
                while stream.recv().await.is_some() {
                    if !signals.signal(term) {
                        if let Some(files) = &debug {
                            files.clean();
                        }
                        signals.log.flush();
                        std::process::exit(1);
                    }
                }
            }));
        }
    }
    if let Some(mut feed) = test_signals {
        let signals = signals.clone();
        watchers.push(tokio::spawn(async move {
            while let Some(name) = feed.recv().await {
                signals.signal(name == "SIGTERM");
            }
        }));
    }
    let settings = poll::Settings {
        hook_path,
        hook_concurrency: options.hook_concurrency.max(1) as usize,
        hook_timeout_ms: options.hook_timeout_ms,
        expected_spawn_seconds: options.expected_spawn_seconds,
        min_idle: options.min_idle,
        labels: options.hook_labels,
        debug_dir,
        extra_env: options.hook_env,
        kill_grace_ms,
        poll_interval_ms,
    };
    let tunnel_stop = CancellationToken::new();
    let tunnel = options.scm.clone().map(|connector| scm::start(connector, &options.api_url, secret.clone(), state.clone(), log.clone(), tunnel_stop.clone()));
    let ended = poll::run(api, secret, state, log.clone(), settings, abort, drain).await;
    tunnel_stop.cancel();
    if let Some(tunnel) = tunnel {
        let _ = tokio::time::timeout(Duration::from_millis(2000), tunnel).await;
    }
    if let Some(timer) = signals.drain_timer.lock().unwrap().take() {
        timer.abort();
    }
    for watcher in watchers {
        watcher.abort();
    }
    if let Some(page) = page {
        page.abort();
    }
    match ended {
        poll::Ended::Stopped => 0,
        poll::Ended::Fatal(message) => {
            log.stderr_line(&format!("[runner:fatal] {message}"));
            1
        }
    }
}

pub async fn run(args: &[String]) -> i32 {
    crate::runtime_env::remove_var("CLAUDE_CODE_REMOTE_SDK_URL");
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{HELP}");
        return 0;
    }
    let options = match proxy_authorization_refusal(args).and_then(|()| parse(args)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("error: {message}");
            eprintln!("{USAGE_TAIL}");
            return 2;
        }
    };
    let log = Log::new(options.log_level == "debug");
    let hook_path = match spawn_hook(options.hooks_dir.as_deref()) {
        Ok(hook) => hook,
        Err(message) => {
            log.line(&format!("[runner:fatal] {message}"));
            return 1;
        }
    };
    log.line(&format!("[runner:hook] spawn-runner hook found at {hook_path}"));
    let secret = match read_secret(&options) {
        Ok(secret) => secret,
        Err(message) => {
            log.line(&format!("[runner:fatal] {message}"));
            return 1;
        }
    };
    if let Some(dir) = &options.debug_dir {
        use crate::platform::DirBuilderExt;
        if let Err(error) = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) {
            log.line(&format!("[runner:warn] failed to create --debug-dir {dir}: {error} \u{2014} continuing without debug artifacts"));
        }
    }
    let orchestrator_uuid = uuid::Uuid::new_v4().to_string();
    let hostname = crate::bridge::host_name();
    log.line(&format!(
        "[runner:orchestrator] starting orchestrator_uuid={orchestrator_uuid} hostname={hostname} hook-concurrency={} hook-timeout={}ms",
        options.hook_concurrency,
        js_number_text(options.hook_timeout_ms)
    ));
    if let Some(warning) = spawn_margin_warning(&options) {
        log.line(&warning);
    }
    if options.shutdown_drain_ms > 0.0 {
        let seconds = options.shutdown_drain_ms / 1000.0;
        log.line(&format!(
            "[runner:orchestrator] shutdown drain: {}s after SIGTERM; SIGINT or a second SIGTERM ends it early. Allow up to {}s for the exit, longer if a hook cannot be killed",
            js_number_text(seconds),
            js_number_text(seconds + EXIT_SLACK_MS / 1000.0)
        ));
        let least = options.hook_timeout_ms + 2.0 * hook::KILL_GRACE_MS;
        if options.shutdown_drain_ms < least {
            log.line(&format!(
                "[runner:warn] --shutdown-drain-sec ({}s) is less than --hook-timeout + {}s ({}s): a hook that is running at SIGTERM may be stopped before it ends, and every spawn request that arrives after SIGTERM is handed back to the server",
                js_number_text(seconds),
                js_number_text(2.0 * hook::KILL_GRACE_MS / 1000.0),
                js_number_text(least / 1000.0)
            ));
        }
    }
    let pool_id = match environment_id(&secret) {
        Ok(id) => id,
        Err(message) => {
            log.line(&format!("[runner:fatal] {message}"));
            return 1;
        }
    };
    log.line(&format!("[runner:orchestrator] environment_id={pool_id}"));
    serve(Serve {
        options,
        hook_path,
        secret,
        pool_id,
        orchestrator_uuid,
        hostname,
        log,
        poll_interval_ms: poll::POLL_INTERVAL_MS,
        kill_grace_ms: hook::KILL_GRACE_MS,
        real_signals: true,
        test_signals: None,
    })
    .await
}

#[cfg(test)]
mod tests;
