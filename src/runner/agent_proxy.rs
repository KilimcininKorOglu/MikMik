use serde_json::Value;
use std::path::PathBuf;

const USAGE: &str = include_str!("../../assets/subhelp/self_hosted_agent_proxy.txt");
const NAME: &str = "claude self-hosted-agent-proxy";
const COMMANDS: [&str; 4] = ["run", "download", "status", "doctor"];
const KEY_ENV: &str = "SELF_HOSTED_AGENT_PROXY_KEY_FILE";
const API_ENV: &str = "SELF_HOSTED_AGENT_PROXY_API_URL";
const DEFAULT_KEY_FILE: &str = "/etc/agent-proxy/agent-proxy-key";
const REFUSED: i32 = 78;
const UPDATE_BASE: &str = "https://downloads.claude.ai/claude-code-releases";
const PINNED: &str = "0.3.0";

struct Usage(String);

struct Parsed {
    command: Option<&'static str>,
    help: bool,
    key_file: String,
    api_url: Option<(String, &'static str)>,
}

fn value_of(args: &[String], index: usize, flag: &str) -> Result<String, Usage> {
    match args.get(index + 1) {
        Some(value) if !value.starts_with('-') => Ok(value.clone()),
        _ => Err(Usage(format!("{flag} needs a value"))),
    }
}

fn env_value(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn parse(args: &[String]) -> Result<Parsed, Usage> {
    let mut rest: Vec<String> = args.to_vec();
    let mut command = None;
    if let Some(first) = rest.first().filter(|first| !first.starts_with('-')) {
        match COMMANDS.iter().find(|c| *c == first) {
            Some(found) => command = Some(*found),
            None => return Err(Usage(format!("unknown subcommand {first}"))),
        }
        rest.remove(0);
    }
    let mut help = false;
    let mut key_file = env_value(KEY_ENV);
    let mut api_url = env_value(API_ENV).map(|value| (value, API_ENV));
    let mut index = 0;
    while index < rest.len() {
        let flag = rest[index].clone();
        match flag.as_str() {
            "-h" | "--help" => help = true,
            "--key-file" => {
                key_file = Some(value_of(&rest, index, &flag)?);
                index += 1;
            }
            "--api-url" => {
                let value = value_of(&rest, index, &flag)?;
                api_url = Some((value, "--api-url"));
                index += 1;
            }
            other => return Err(Usage(format!("unknown flag {other}"))),
        }
        index += 1;
    }
    if command.is_none() && !help && !args.is_empty() {
        return Err(Usage(format!("name a command: {}", COMMANDS.join(", "))));
    }
    Ok(Parsed { command, help, key_file: key_file.unwrap_or_else(|| DEFAULT_KEY_FILE.to_string()), api_url })
}

fn api_origin(value: &str, name: &str) -> Result<String, Usage> {
    let Ok(url) = reqwest::Url::parse(value) else { return Err(Usage(format!("{name} is not a URL"))) };
    if url.scheme() != "https" && url.scheme() != "http" {
        return Err(Usage(format!("{name} must be an http or https URL")));
    }
    let path_ok = url.path() == "/" || url.path().is_empty();
    if !url.username().is_empty() || url.password().is_some() || !path_ok || url.query().is_some() || url.fragment().is_some() {
        return Err(Usage(format!("{name} must be a scheme and a host, with no path")));
    }
    Ok(url.origin().ascii_serialization())
}

fn platform() -> String {
    format!("{}-{}", crate::platform::node_platform(), crate::platform::node_arch())
}

fn published_platform() -> Option<String> {
    cfg!(target_os = "linux").then(platform)
}

fn refusal_platform() -> String {
    format!("the self-hosted agent proxy is published for Linux on x86-64 and arm64 only (this is {})", platform())
}

fn out(text: &str) {
    println!("{text}");
}

fn err(text: &str) {
    eprintln!("{text}");
}

fn account(uid: u32) -> Option<(String, u32, u32)> {
    let text = std::fs::read_to_string("/etc/passwd").ok()?;
    text.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        let (name, id, gid) = (fields.first()?, fields.get(2)?.parse::<u32>().ok()?, fields.get(3)?.parse::<u32>().ok()?);
        (id == uid).then(|| (name.to_string(), id, gid))
    })
}

fn key_problem(path: &str) -> Option<String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            return Some(if error.kind() == std::io::ErrorKind::NotFound {
                format!("no agent proxy key at {path}. Issue one in claude.ai Admin settings \u{2192} Cloud environments \u{2192} your self-hosted environment \u{2192} Configuration \u{2192} Agent proxy keys, store it in that file (or point {KEY_ENV} or --key-file at it), then run this again")
            } else {
                let code = match crate::platform::errno(&error) {
                    Some(13) => "EACCES",
                    Some(21) => "EISDIR",
                    _ => "EIO",
                };
                format!("cannot read the agent proxy key file {path} ({code}). Run as a user that can read it")
            })
        }
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Some(format!("the agent proxy key file {path} is empty"));
    }
    if !trimmed.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Some(format!("the agent proxy key file {path} holds bytes that cannot be a key"));
    }
    None
}

fn claude_command() -> String {
    std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "claude".into())
}

fn cache_root() -> PathBuf {
    let base = env_value("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| {
        crate::platform::home_dir().unwrap_or_default().join(".local").join("share")
    });
    base.join("claude-agent-proxy")
}

fn health_address() -> (String, u16) {
    let raw = env_value("SELF_HOSTED_AGENT_PROXY_HEALTH_ADDR").or_else(|| env_value("SELF_HOSTED_AGENT_PROXY_LISTEN")).unwrap_or_else(|| ":8081".into());
    let split = raw.rfind(':').unwrap_or(0);
    let host = raw[..split].trim_start_matches('[').trim_end_matches(']').to_string();
    let port = raw[split + 1..].parse().unwrap_or(0);
    let host = match host.as_str() {
        "" | "0.0.0.0" => "127.0.0.1".to_string(),
        "::" => "::1".to_string(),
        other => other.to_string(),
    };
    (host, port)
}

async fn health() -> (bool, String) {
    let (host, port) = health_address();
    let shown = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let local = host.eq_ignore_ascii_case("localhost") || host == "::1" || host.starts_with("127.");
    let status = if port == 0 {
        "no answer from its health listener"
    } else if !local {
        return (true, format!("proxy on this machine ({shown}): not probed: it is not on this machine"));
    } else {
        let url = format!("http://{shown}/readyz");
        match crate::bridge::api::client().get(&url).timeout(std::time::Duration::from_secs(3)).send().await {
            Ok(response) if response.status().as_u16() == 200 => "ready",
            Ok(_) => "running, not ready",
            Err(_) => "no answer from its health listener",
        }
    };
    (status == "ready", format!("proxy on this machine ({shown}): {status}"))
}

async fn probe_update_host() -> Option<String> {
    if crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC") {
        return Some("not checked: nonessential traffic is turned off, so nothing was sent".into());
    }
    let url = format!("{UPDATE_BASE}/latest");
    match crate::bridge::api::client().get(&url).timeout(std::time::Duration::from_secs(30)).send().await {
        Ok(response) => match response.status().as_u16() {
            200 => None,
            407 => Some("the egress proxy refused the request (HTTP 407, proxy authentication required)".into()),
            status => Some(format!("HTTP {status}")),
        },
        Err(error) => Some(error.to_string()),
    }
}

fn autoupdater_disabled() -> bool {
    if crate::env_registry::env_bool("DISABLE_AUTOUPDATER") {
        return true;
    }
    let Some(settings) = std::fs::read_to_string(crate::config::config_dir().join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return false;
    };
    match settings.get("env").and_then(|env| env.get("DISABLE_AUTOUPDATER")) {
        Some(Value::String(text)) => crate::runner::options::truthy(Some(text)),
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|n| n != 0),
        _ => false,
    }
}

fn first_on_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    crate::runtime_env::var("PATH").ok()?.split(':').filter(|dir| !dir.is_empty()).map(|dir| PathBuf::from(dir).join(name)).find(|path| {
        std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
}

async fn doctor(parsed: &Parsed) -> (String, bool) {
    let mut checks: Vec<(bool, String)> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let platform = published_platform();
    checks.push((platform.is_some(), format!("platform: {}", platform.clone().unwrap_or_else(|| format!("{} (not published)", self::platform())))));
    let uid = unsafe { libc::geteuid() };
    let login = account(uid);
    match &login {
        None => checks.push((false, format!("login: no account has uid {uid} (getent passwd, then /etc/passwd)"))),
        Some((name, id, gid)) => checks.push((true, format!("login: {name} (uid {id}, gid {gid})"))),
    }
    let command = claude_command();
    notes.push(format!("  claude: {command}, version {}", crate::config::VERSION));
    notes.push(format!("  this Claude Code's pinned version: {PINNED}"));
    notes.push(format!("  cache: {}", cache_root().display()));
    notes.push("  other cached versions: none".to_string());
    let key = key_problem(&parsed.key_file);
    match &key {
        Some(problem) => checks.push((false, format!("agent proxy key: {problem}"))),
        None => checks.push((true, format!("agent proxy key: readable at {}", parsed.key_file))),
    }
    match probe_update_host().await {
        None => checks.push((true, "update host: downloads.claude.ai answered, so `claude update` can reach it".into())),
        Some(reason) => checks.push((false, format!("update host: downloads.claude.ai did not answer ({reason}), so `claude update` cannot move the pin from this machine"))),
    }
    let disabled = autoupdater_disabled();
    checks.push((
        disabled,
        if disabled {
            "DISABLE_AUTOUPDATER is set in this process's environment or your Claude settings".to_string()
        } else {
            "DISABLE_AUTOUPDATER is not set in this process's environment or your Claude settings, so Claude Code updates itself and the proxy moves to a new pin at its next restart. Set it under env in this account's ~/.claude/settings.json, or in a container's environment".to_string()
        },
    ));
    match first_on_path("claude") {
        None => notes.push(format!("  PATH: no claude on this login's PATH, so update this one by its full path: {command} update")),
        Some(found) => {
            let same = crate::platform::canonicalize(&found).ok() == crate::platform::canonicalize(&command).ok();
            checks.push((
                same,
                if same {
                    format!("PATH: the first claude is this one ({})", found.display())
                } else {
                    format!("PATH: the first claude is {}, not this one, so `claude update` may update another claude than the proxy runs", found.display())
                },
            ));
        }
    }
    notes.push("  service: systemd has no agent-proxy service, for the system or for you".to_string());
    let (ready, line) = health().await;
    if line.contains("not probed") {
        notes.push(format!("  {line}"));
    } else {
        checks.push((ready, line));
    }
    let ok = checks.iter().all(|(passed, _)| *passed);
    let mut lines: Vec<String> = checks.iter().map(|(passed, line)| format!("{} {line}", if *passed { "\u{2713}" } else { "\u{2717}" })).collect();
    lines.extend(notes);
    (lines.join("\n"), ok)
}

pub async fn run(args: &[String]) -> i32 {
    let usage_code = if args.first().map(String::as_str) == Some("run") { REFUSED } else { 2 };
    let parsed = match parse(args) {
        Ok(parsed) => parsed,
        Err(Usage(message)) => {
            err(&format!("{NAME}: {message}"));
            err(&format!("Run '{NAME} --help' for usage."));
            return usage_code;
        }
    };
    if parsed.help || parsed.command.is_none() {
        print!("{USAGE}");
        return 0;
    }
    let outcome: Result<i32, Usage> = async {
        match parsed.command {
            Some("run") => {
                if let Some((value, name)) = &parsed.api_url {
                    api_origin(value, name)?;
                }
                err(&format!("{NAME}: {}", refusal_platform_or_unported()));
                Ok(REFUSED)
            }
            Some("download") | Some("status") => {
                err(&format!("{NAME}: {}", refusal_platform_or_unported()));
                Ok(REFUSED)
            }
            Some("doctor") => {
                let (text, ok) = doctor(&parsed).await;
                out(&text);
                Ok(if ok { 0 } else { 1 })
            }
            _ => Ok(0),
        }
    }
    .await;
    match outcome {
        Ok(code) => code,
        // A refusal after parsing is reported without the usage line.
        Err(Usage(message)) => {
            err(&format!("{NAME}: {message}"));
            usage_code
        }
    }
}

fn refusal_platform_or_unported() -> String {
    if published_platform().is_some() {
        "this build cannot download or start the self-hosted agent proxy on this host".to_string()
    } else {
        refusal_platform()
    }
}
