use std::collections::{BTreeMap, BTreeSet};

pub const DEFAULT_API_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_BASE_DIR: &str = "/workspace";
pub const DEFAULT_HEALTH_PORT: i64 = 8080;
const MAX_MIN: f64 = 10080.0;
const MAX_DRAIN_GRACE_SEC: f64 = 604800.0;
const RETIRE_MIN: f64 = 1e9;
const RETIRE_MAX: f64 = 100000000000.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Gh {
    Default,
    On,
    Off,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub api_url: String,
    pub capacity: i64,
    pub base_dir: String,
    pub base_dir_from_default: bool,
    pub exec_path: Option<String>,
    pub log_level: String,
    pub log_file: Option<String>,
    pub log_file_no_follow: bool,
    pub health_port: i64,
    pub debug_token_dir: Option<String>,
    pub lock_to_account: Option<String>,
    pub client_label: Option<String>,
    pub git_ssh_rewrite_hosts: Vec<String>,
    pub git_host_rewrites: Vec<(String, String)>,
    pub use_anthropic_git_proxy: bool,
    pub no_clone_through_agent_proxy: bool,
    pub no_agent_proxy_session_tokens: bool,
    pub use_anthropic_gh: Gh,
    pub configure_git: bool,
    pub push_outcome_on_release: Option<bool>,
    pub trust_workspace: bool,
    pub remove_session_state: bool,
    pub diff_finds_nested_repository: bool,
    pub nested_model_access: bool,
    pub nested_model_call_budget: u64,
    pub nested_model_allow: Option<Vec<String>>,
    pub repository_folders: Vec<(String, String)>,
    pub confine_repo_settings: String,
    pub start_dirs: Vec<(String, String)>,
    pub server_auto_mode_lists: String,
    pub host_config_snapshot: String,
    pub pool_secret_file: Option<String>,
    pub proxy_authorization_command: Option<String>,
    pub proxy_authorization_file: Option<String>,
    pub env_set_by_flag: BTreeSet<String>,
    pub env: BTreeMap<String, String>,
}

impl Options {
    pub fn env(&self, name: &str) -> Option<String> {
        self.env.get(name).cloned().or_else(|| crate::runtime_env::var(name).ok())
    }

    fn set_env(&mut self, name: &str, value: String) {
        self.env.insert(name.to_string(), value);
    }

    fn set_env_by_flag(&mut self, name: &str, value: String) {
        self.env.insert(name.to_string(), value);
        self.env_set_by_flag.insert(name.to_string());
    }
}

pub fn quote(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| format!("\"{text}\""))
}

pub fn truthy(value: Option<&str>) -> bool {
    matches!(value.map(|v| v.trim().to_lowercase()).as_deref(), Some("1" | "true" | "yes" | "on"))
}

pub fn parse_int(text: &str) -> Option<i64> {
    let trimmed = text.trim_start();
    let (sign, rest) = match trimmed.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<i64>().ok().map(|n| n * sign)
}

pub fn js_number(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16).map(|n| n as f64).unwrap_or(f64::NAN);
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    if trimmed.chars().any(|c| c.is_alphabetic() && c != 'e' && c != 'E') {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

pub fn resolve_path(path: &str) -> String {
    let expanded = match path.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", crate::platform::home_string()),
        None if path == "~" => crate::platform::home_string(),
        None => path.to_string(),
    };
    let joined = if expanded.starts_with('/') {
        std::path::PathBuf::from(&expanded)
    } else {
        std::env::current_dir().unwrap_or_default().join(&expanded)
    };
    let mut out: Vec<std::ffi::OsString> = Vec::new();
    for part in joined.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str().to_os_string()),
        }
    }
    let mut result = std::path::PathBuf::new();
    for part in out {
        result.push(part);
    }
    result.to_string_lossy().into_owned()
}

fn health_port(value: Option<&str>) -> Result<i64, String> {
    match value {
        None | Some("") => Ok(DEFAULT_HEALTH_PORT),
        Some(text) => match parse_int(text) {
            Some(port) if (0..=65535).contains(&port) => Ok(port),
            _ => Err(format!("SELF_HOSTED_RUNNER_HEALTH_PORT must be an integer in [0, 65535] (0 disables), got: {}", quote(text))),
        },
    }
}

fn whole_number(name: &str, text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 9 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{name} must be a whole number from 0 to 999999999 (got: {})", quote(text)));
    }
    Ok(trimmed.parse().unwrap_or(0))
}

fn split_repository(text: &str) -> Option<(String, String)> {
    static PATTERN: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^((?:[^/\\=*\s]+/)+(?:[^/\\=*\s]+|\*))=(.+)$").expect("repository pattern"));
    let captures = PATTERN.captures(text)?;
    let (left, right) = (captures.get(1)?.as_str(), captures.get(2)?.as_str());
    if left.split('/').any(|segment| segment == "." || segment == "..") {
        return None;
    }
    Some((left.to_string(), right.to_string()))
}

fn repository_folder(name: &str, text: &str) -> Result<(String, String), String> {
    let bad = || format!("{name} must be <owner>/<repo>=<folder>, or <owner>/*=<folder>/* (got: {})", quote(text));
    let Some((repository, dir)) = split_repository(text) else { return Err(bad()) };
    let wildcard = repository.ends_with("/*");
    let dir_wild = dir.ends_with("/*") || dir.ends_with("\\*");
    if wildcard != dir_wild {
        return Err(bad());
    }
    let folder = if wildcard { &dir[..dir.len() - 1] } else { &dir[..] };
    Ok((repository, resolve_path(folder)))
}

fn start_dir(name: &str, text: &str, into: &mut Vec<(String, String)>) -> Result<(), String> {
    match split_repository(text) {
        Some((repository, dir)) if !repository.ends_with("/*") && !into.iter().any(|(r, _)| *r == repository) => {
            into.push((repository, dir));
            Ok(())
        }
        _ => Err(format!("{name} must be <owner>/<repo>=<folder>, once for each repository (entry {} is not)", into.len() + 1)),
    }
}

fn repository_folders_env(text: Option<&str>) -> Result<Vec<(String, String)>, String> {
    text.unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| repository_folder("SELF_HOSTED_RUNNER_REPOSITORY_FOLDER", part))
        .collect()
}

fn model_list(name: &str, text: &str) -> Result<Vec<String>, String> {
    static PATTERN: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.:@/-]*\*?$").expect("model pattern"));
    let parts: Vec<String> = text.split(',').map(|part| part.trim().to_string()).collect();
    if !parts.iter().all(|part| PATTERN.is_match(part)) {
        return Err(format!(
            "{name} must be a comma-separated list of model ids, such as <model-id>,<prefix>*. Each id starts with a letter or digit, uses only letters, digits and . _ : @ / -, and may end in one * (got: {})",
            quote(text)
        ));
    }
    Ok(parts)
}

fn tri_bool(name: &str, value: Option<&str>, default: bool) -> Result<bool, String> {
    if crate::env_registry::defined_falsy(value) {
        return Ok(false);
    }
    if truthy(value) {
        return Ok(true);
    }
    match value {
        None => Ok(default),
        Some(text) if text.trim().is_empty() => Ok(default),
        Some(text) => Err(format!("{name} must be one of 1/true/yes/on or 0/false/no/off (got: {})", quote(text))),
    }
}

fn one_of(name: &str, value: Option<&str>, default: &str, allowed: &[&str]) -> Result<String, String> {
    match value {
        None => Ok(default.to_string()),
        Some(text) if text.trim().is_empty() => Ok(default.to_string()),
        Some(text) => {
            let lowered = text.trim().to_lowercase();
            if allowed.contains(&lowered.as_str()) {
                Ok(lowered)
            } else {
                Err(format!("{name} must be one of {} (got: {})", allowed.join("/"), quote(text)))
            }
        }
    }
}

fn minutes_flag(options: &mut Options, name: &str, env: &str, value: Option<&str>, what: &str) -> Result<bool, String> {
    // The flag takes the next word only when there is one.
    let Some(text) = value else { return Ok(false) };
    let number = js_number(text);
    if !number.is_finite() || number < 0.0 || number > MAX_MIN {
        return Err(format!("{name} must be a non-negative number of minutes ({what}, max {}), got: {text}", MAX_MIN as i64));
    }
    options.set_env_by_flag(env, js_ms(number * 60.0 * 1000.0));
    Ok(true)
}

fn js_ms(ms: f64) -> String {
    if ms.fract() == 0.0 && ms.abs() < 1e21 {
        format!("{}", ms as i128)
    } else {
        format!("{ms}")
    }
}

fn positive_seconds(name: &str, env: &str, options: &mut Options, value: Option<&str>) -> Result<(), String> {
    let number = value.map(js_number);
    match (value, number) {
        (Some(text), Some(number)) if !text.is_empty() && number.is_finite() && number > 0.0 => {
            options.set_env(env, js_ms(number * 1000.0));
            Ok(())
        }
        _ => Err(format!("{name} must be a positive number of seconds, got: {}", value.unwrap_or("undefined"))),
    }
}

pub fn parse(args: &[String]) -> Result<Options, String> {
    let env = |name: &str| crate::runtime_env::var(name).ok();
    let base_dir_env = env("SELF_HOSTED_RUNNER_BASE_DIR").filter(|v| !v.is_empty());
    let mut options = Options {
        api_url: DEFAULT_API_URL.to_string(),
        capacity: 1,
        base_dir: resolve_path(base_dir_env.as_deref().unwrap_or(DEFAULT_BASE_DIR)),
        base_dir_from_default: base_dir_env.is_none(),
        exec_path: env("SELF_HOSTED_RUNNER_EXEC_PATH"),
        log_level: "info".into(),
        log_file: env("SELF_HOSTED_RUNNER_LOG_FILE").filter(|v| !v.is_empty()),
        log_file_no_follow: false,
        health_port: health_port(env("SELF_HOSTED_RUNNER_HEALTH_PORT").as_deref())?,
        debug_token_dir: env("SELF_HOSTED_RUNNER_DEBUG_TOKEN_DIR"),
        lock_to_account: env("SELF_HOSTED_RUNNER_LOCK_TO_ACCOUNT"),
        client_label: env("SELF_HOSTED_RUNNER_CLIENT_LABEL").map(|v| v.trim().to_string()).filter(|v| !v.is_empty()),
        git_ssh_rewrite_hosts: Vec::new(),
        git_host_rewrites: Vec::new(),
        use_anthropic_git_proxy: truthy(env("CLAUDE_RUNNER_USE_GIT_PROXY").as_deref()),
        no_clone_through_agent_proxy: false,
        no_agent_proxy_session_tokens: tri_bool(
            "SELF_HOSTED_RUNNER_NO_AGENT_PROXY_SESSION_TOKENS",
            env("SELF_HOSTED_RUNNER_NO_AGENT_PROXY_SESSION_TOKENS").as_deref(),
            truthy(env("SELF_HOSTED_RUNNER_SKIP_AGENT_PROXY_CHECK").as_deref()),
        )?,
        use_anthropic_gh: match env("SELF_HOSTED_RUNNER_USE_ANTHROPIC_GH").as_deref() {
            value if crate::env_registry::defined_falsy(value) => Gh::Off,
            value if truthy(value) => Gh::On,
            None => Gh::Default,
            Some(text) if text.trim().is_empty() => Gh::Default,
            Some(text) => {
                return Err(format!(
                    "SELF_HOSTED_RUNNER_USE_ANTHROPIC_GH must be one of 1/true/yes/on or 0/false/no/off (got: {})",
                    quote(text)
                ))
            }
        },
        configure_git: truthy(env("SELF_HOSTED_RUNNER_CONFIGURE_GIT").as_deref()),
        push_outcome_on_release: env("SELF_HOSTED_RUNNER_PUSH_OUTCOME_ON_RELEASE")
            .filter(|v| !v.trim().is_empty())
            .map(|v| truthy(Some(&v))),
        trust_workspace: tri_bool("SELF_HOSTED_RUNNER_TRUST_WORKSPACE", env("SELF_HOSTED_RUNNER_TRUST_WORKSPACE").as_deref(), true)?,
        remove_session_state: tri_bool("SELF_HOSTED_RUNNER_REMOVE_SESSION_STATE", env("SELF_HOSTED_RUNNER_REMOVE_SESSION_STATE").as_deref(), false)?,
        diff_finds_nested_repository: tri_bool(
            "SELF_HOSTED_RUNNER_DIFF_FINDS_NESTED_REPOSITORY",
            env("SELF_HOSTED_RUNNER_DIFF_FINDS_NESTED_REPOSITORY").as_deref(),
            false,
        )?,
        nested_model_access: tri_bool("SELF_HOSTED_RUNNER_NESTED_MODEL_ACCESS", env("SELF_HOSTED_RUNNER_NESTED_MODEL_ACCESS").as_deref(), false)?,
        nested_model_call_budget: 200,
        nested_model_allow: None,
        repository_folders: repository_folders_env(env("SELF_HOSTED_RUNNER_REPOSITORY_FOLDER").as_deref())?,
        confine_repo_settings: one_of(
            "SELF_HOSTED_RUNNER_CONFINE_REPO_SETTINGS",
            env("SELF_HOSTED_RUNNER_CONFINE_REPO_SETTINGS").as_deref(),
            "warn",
            &["enforce", "warn", "off"],
        )?,
        start_dirs: Vec::new(),
        server_auto_mode_lists: one_of(
            "SELF_HOSTED_RUNNER_SERVER_AUTO_MODE_LISTS",
            env("SELF_HOSTED_RUNNER_SERVER_AUTO_MODE_LISTS").as_deref(),
            "no-allow",
            &["all", "no-allow", "none"],
        )?,
        host_config_snapshot: one_of(
            "SELF_HOSTED_RUNNER_HOST_CONFIG_SNAPSHOT",
            env("SELF_HOSTED_RUNNER_HOST_CONFIG_SNAPSHOT").as_deref(),
            "disk",
            &["disk", "memory"],
        )?,
        pool_secret_file: None,
        proxy_authorization_command: None,
        proxy_authorization_file: None,
        env_set_by_flag: BTreeSet::new(),
        env: BTreeMap::new(),
    };
    if let Some(dir) = env("SELF_HOSTED_RUNNER_HOOKS_DIR").filter(|v| !v.is_empty()) {
        options.set_env("SELF_HOSTED_RUNNER_HOOKS_DIR", resolve_path(&dir));
    }
    let mut allow: Vec<String> = Vec::new();
    let mut budget_from_flag = false;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let next = args.get(index + 1).map(String::as_str);
        let has = |v: Option<&str>| v.is_some_and(|text| !text.is_empty());
        match flag {
            "--api-url" => {
                if has(next) {
                    options.api_url = next.unwrap().to_string();
                    index += 1;
                }
            }
            "--pool-secret-file" | "--environment-secret-file" => {
                if flag == "--pool-secret-file" {
                    eprintln!("[runner:warn] --pool-secret-file is deprecated; use --environment-secret-file");
                }
                if has(next) {
                    options.pool_secret_file = next.map(str::to_string);
                    index += 1;
                }
            }
            "--capacity" => {
                if has(next) {
                    let text = next.unwrap();
                    match parse_int(text) {
                        Some(n) if n >= 1 => options.capacity = n,
                        _ => return Err(format!("--capacity must be a positive integer, got: {text}")),
                    }
                    index += 1;
                }
            }
            "--base-dir" => {
                if has(next) {
                    options.base_dir = resolve_path(next.unwrap());
                    options.base_dir_from_default = false;
                    index += 1;
                }
            }
            "--exec-path" => {
                if has(next) {
                    options.exec_path = next.map(str::to_string);
                    index += 1;
                }
            }
            "--hooks-dir" => {
                if has(next) {
                    options.set_env("SELF_HOSTED_RUNNER_HOOKS_DIR", resolve_path(next.unwrap()));
                    index += 1;
                }
            }
            "--git-ssh-rewrite" => {
                let Some(host) = next.filter(|v| !v.is_empty()) else { return Err("--git-ssh-rewrite requires a hostname".into()) };
                options.git_ssh_rewrite_hosts.push(host.to_string());
                index += 1;
            }
            "--git-host-rewrite" => {
                let Some(text) = next.filter(|v| !v.is_empty()) else { return Err("--git-host-rewrite requires <from>=<to>".into()) };
                let eq = text.find('=');
                let Some(eq) = eq.filter(|eq| *eq > 0 && *eq < text.len() - 1) else {
                    return Err(format!("--git-host-rewrite requires <from>=<to>, got: {text}"));
                };
                let from = text[..eq].to_lowercase();
                let to = text[eq + 1..].to_string();
                if from.contains("://") || from.contains('/') || to.contains("://") || to.contains('/') {
                    return Err(format!("--git-host-rewrite expects bare hostnames (e.g. ext.example.com=int.example.com), not URLs. Got: {text}"));
                }
                if options.git_host_rewrites.iter().any(|(f, _)| *f == from) {
                    return Err(format!("duplicate --git-host-rewrite for '{from}'"));
                }
                options.git_host_rewrites.push((from, to));
                index += 1;
            }
            "--use-anthropic-git-proxy" => options.use_anthropic_git_proxy = true,
            "--use-anthropic-gh" => {
                if crate::env_registry::defined_falsy(next) {
                    options.use_anthropic_gh = Gh::Off;
                    index += 1;
                } else if truthy(next) {
                    options.use_anthropic_gh = Gh::On;
                    index += 1;
                } else {
                    options.use_anthropic_gh = Gh::On;
                }
            }
            "--configure-git" => options.configure_git = true,
            "--push-outcome-on-release" => {
                options.push_outcome_on_release = Some(match next {
                    Some("false" | "0") => {
                        index += 1;
                        false
                    }
                    Some("true" | "1") => {
                        index += 1;
                        true
                    }
                    _ => true,
                });
            }
            "--trust-workspace" | "--remove-session-state" | "--nested-model-access" | "--diff-finds-nested-repository" => {
                let value = match next {
                    Some("false" | "0") => {
                        index += 1;
                        false
                    }
                    Some("true" | "1") => {
                        index += 1;
                        true
                    }
                    _ => true,
                };
                match flag {
                    "--trust-workspace" => options.trust_workspace = value,
                    "--remove-session-state" => options.remove_session_state = value,
                    "--nested-model-access" => options.nested_model_access = value,
                    _ => options.diff_finds_nested_repository = value,
                }
            }
            "--nested-model-call-budget" => {
                options.nested_model_call_budget = whole_number(flag, next.unwrap_or(""))?;
                budget_from_flag = true;
                index += 1;
            }
            "--nested-model-allow" => {
                allow.extend(model_list(flag, next.unwrap_or(""))?);
                options.nested_model_allow = Some(allow.clone());
                index += 1;
            }
            "--repository-folder" => {
                let entry = repository_folder(flag, next.unwrap_or(""))?;
                options.repository_folders.push(entry);
                index += 1;
            }
            "--confine-repo-settings" => match next {
                Some(mode @ ("enforce" | "warn" | "off")) => {
                    options.confine_repo_settings = mode.to_string();
                    index += 1;
                }
                other => return Err(format!("--confine-repo-settings requires one of enforce/warn/off (got: {})", quote_option(other))),
            },
            "--start-dir" => {
                start_dir(flag, next.unwrap_or(""), &mut options.start_dirs)?;
                index += 1;
            }
            "--server-auto-mode-lists" => match next {
                Some(mode @ ("all" | "no-allow" | "none")) => {
                    options.server_auto_mode_lists = mode.to_string();
                    index += 1;
                }
                other => return Err(format!("--server-auto-mode-lists requires one of all/no-allow/none (got: {})", quote_option(other))),
            },
            "--host-config-snapshot" => match next {
                Some(mode @ ("disk" | "memory")) => {
                    options.host_config_snapshot = mode.to_string();
                    index += 1;
                }
                other => return Err(format!("--host-config-snapshot requires one of disk/memory (got: {})", quote_option(other))),
            },
            "--log-level" => {
                if has(next) {
                    options.log_level = next.unwrap().to_string();
                    index += 1;
                }
            }
            "--log-file" => {
                if has(next) {
                    options.log_file = next.map(str::to_string);
                    index += 1;
                }
            }
            "--log-file-no-follow" => options.log_file_no_follow = true,
            "--health-port" => {
                if has(next) {
                    let text = next.unwrap();
                    match parse_int(text) {
                        Some(port) if (0..=65535).contains(&port) => options.health_port = port,
                        _ => return Err(format!("--health-port must be an integer in [0, 65535] (0 disables), got: {text}")),
                    }
                    index += 1;
                }
            }
            "--kill-session-after-min" => {
                if minutes_flag(&mut options, flag, "SELF_HOSTED_RUNNER_MAX_LIFETIME_MS", next, "0 disables")? {
                    index += 1;
                }
            }
            "--exit-if-unused-min" => {
                if minutes_flag(&mut options, flag, "SELF_HOSTED_RUNNER_IDLE_SHUTDOWN_MS", next, "0 disables")? {
                    index += 1;
                }
            }
            "--startup-timeout-min" => {
                if minutes_flag(&mut options, flag, "SELF_HOSTED_RUNNER_STARTUP_TIMEOUT_MS", next, "0 disables")? {
                    index += 1;
                }
            }
            "--session-stop-grace-sec" => {
                index += 1;
                positive_seconds(flag, "SELF_HOSTED_RUNNER_SESSION_STOP_GRACE_MS", &mut options, args.get(index).map(String::as_str))?;
            }
            "--sigkill-timeout-sec" => {
                return Err("--sigkill-timeout-sec was renamed to --session-stop-grace-sec. It controls how long to wait for the Claude process to exit cleanly after a session ends, before force-killing it. The post-session hook runs after this.".into());
            }
            "--post-session-hook-timeout-sec" => {
                index += 1;
                positive_seconds(flag, "SELF_HOSTED_RUNNER_POST_SESSION_HOOK_TIMEOUT_MS", &mut options, args.get(index).map(String::as_str))?;
            }
            "--checkout-hook-timeout-min" => {
                index += 1;
                let value = args.get(index).map(String::as_str);
                let number = value.map(js_number);
                match (value, number) {
                    (Some(text), Some(n)) if !text.is_empty() && n.is_finite() && (0.0..=MAX_MIN).contains(&n) => {
                        options.set_env_by_flag("SELF_HOSTED_RUNNER_CHECKOUT_HOOK_TIMEOUT_MS", js_ms(n * 60.0 * 1000.0));
                    }
                    _ => {
                        return Err(format!(
                            "--checkout-hook-timeout-min must be a non-negative number of minutes (0 disables, max {}), got: {}",
                            MAX_MIN as i64,
                            value.unwrap_or("undefined")
                        ))
                    }
                }
            }
            "--drain-wait-bg-tasks-sec" | "--drain-wait-sec" => {
                if flag == "--drain-wait-bg-tasks-sec" {
                    eprintln!("[runner:warn] --drain-wait-bg-tasks-sec is deprecated; use --drain-wait-sec (it now also waits for an in-flight foreground turn, not only background tasks)");
                }
                index += 1;
                let value = args.get(index).map(String::as_str);
                match value.map(|text| (text, js_number(text))) {
                    Some((text, n)) if !text.is_empty() && n.is_finite() && (0.0..=86400.0).contains(&n) => {
                        options.set_env("SELF_HOSTED_RUNNER_DRAIN_WAIT_MS", js_ms(n * 1000.0));
                    }
                    _ => {
                        return Err(format!(
                            "{flag} must be a non-negative number of seconds (max 86400), got: {}",
                            value.unwrap_or("undefined")
                        ))
                    }
                }
            }
            "--drain-marker-file" => {
                index += 1;
                match args.get(index).map(String::as_str) {
                    Some(path) if !path.trim().is_empty() && !path.starts_with("--") => {
                        options.set_env("SELF_HOSTED_RUNNER_DRAIN_MARKER_FILE", resolve_path(path));
                    }
                    other => {
                        return Err(format!(
                            "{flag} requires a file path (the marker your host writes to announce a graceful drain), got: {}",
                            other.map(quote).unwrap_or_else(|| "nothing".into())
                        ))
                    }
                }
            }
            "--drain-grace-sec" => {
                if has(next) {
                    let text = next.unwrap();
                    let n = js_number(text);
                    if !n.is_finite() || !(0.0..=MAX_DRAIN_GRACE_SEC).contains(&n) {
                        return Err(format!(
                            "--drain-grace-sec must be a non-negative number of seconds (0 = immediate, max {}), got: {text}",
                            MAX_DRAIN_GRACE_SEC as i64
                        ));
                    }
                    options.set_env("SELF_HOSTED_RUNNER_DRAIN_GRACE_MS", js_ms(n * 1000.0));
                    index += 1;
                }
            }
            "--release-idle-session-min" => {
                if has(next) {
                    let text = next.unwrap();
                    let n = js_number(text);
                    if !n.is_finite() || !(0.0..=MAX_MIN).contains(&n) {
                        return Err(format!(
                            "--release-idle-session-min must be a non-negative number of minutes (0 disables, max {}), got: {text}",
                            MAX_MIN as i64
                        ));
                    }
                    if text.trim().is_empty() {
                        eprintln!("[runner:warn] --release-idle-session-min has a value of only spaces, which is read as 0: idle sessions are kept, whatever limit Anthropic's control plane sends. Give the flag a number of minutes to release them.");
                    }
                    options.set_env_by_flag("SELF_HOSTED_RUNNER_SESSION_IDLE_MS", js_ms(n * 60.0 * 1000.0));
                    index += 1;
                } else if next.is_none() {
                    eprintln!("[runner:warn] --release-idle-session-min is the last argument and has no value after it (an unset shell variable?), so it is ignored and sets no idle limit. A runner with no idle limit set follows the one that Anthropic's control plane sends for a session, if it sends one. Give the flag a number of minutes, or 0 to keep idle sessions.");
                }
            }
            "--hold-idle-file" => {
                index += 1;
                match args.get(index).map(String::as_str) {
                    Some(path) if !path.trim().is_empty() && !path.starts_with("--") => {
                        options.set_env_by_flag("SELF_HOSTED_RUNNER_HOLD_IDLE_FILE", resolve_path(path));
                    }
                    other => {
                        return Err(format!(
                            "{flag} requires a file path (a file your host keeps fresh while the session has processes left running), got: {}",
                            other.map(quote).unwrap_or_else(|| "nothing".into())
                        ))
                    }
                }
            }
            "--max-hold-min" => {
                index += 1;
                let value = args.get(index).map(String::as_str);
                match value.map(|text| (text, js_number(text))) {
                    Some((text, n)) if !text.trim().is_empty() && n.is_finite() && (0.0..=MAX_MIN).contains(&n) => {
                        options.set_env_by_flag("SELF_HOSTED_RUNNER_MAX_HOLD_MS", js_ms(n * 60.0 * 1000.0));
                    }
                    _ => {
                        return Err(format!(
                            "{flag} must be a non-negative number of minutes (0 disables, max {}), got: {}",
                            MAX_MIN as i64,
                            value.unwrap_or("undefined")
                        ))
                    }
                }
            }
            "--defer-shutdown-max-min" => {
                index += 1;
                let value = args.get(index).map(String::as_str);
                match value.map(|text| (text, js_number(text))) {
                    Some((text, n)) if !text.trim().is_empty() && n.is_finite() && (0.0..=MAX_MIN).contains(&n) => {
                        options.set_env_by_flag("SELF_HOSTED_RUNNER_DEFER_SHUTDOWN_MAX_MS", js_ms(n * 60.0 * 1000.0));
                    }
                    _ => {
                        return Err(format!(
                            "{flag} must be a non-negative number of minutes (0 disables, max {}), got: {}",
                            MAX_MIN as i64,
                            value.unwrap_or("undefined")
                        ))
                    }
                }
            }
            "--retire-at" => {
                index += 1;
                let value = args.get(index).map(String::as_str);
                let valid = value.and_then(|text| {
                    let n = js_number(text);
                    (!text.is_empty() && n.is_finite() && n.fract() == 0.0 && (RETIRE_MIN..=RETIRE_MAX).contains(&n)).then_some(n)
                });
                match valid {
                    Some(n) => options.set_env("SELF_HOSTED_RUNNER_RETIRE_AT", js_ms(n)),
                    None => {
                        return Err(format!(
                            "--retire-at must be an absolute Unix timestamp in whole SECONDS (e.g. the output of 'date +%s' plus the runner's intended lifetime \u{2014} not milliseconds, not a duration), got: {}",
                            value.unwrap_or("undefined")
                        ))
                    }
                }
            }
            "--lock-to-account" => {
                if has(next) {
                    options.lock_to_account = next.map(str::to_string);
                    index += 1;
                }
            }
            "--client-label" => {
                if let Some(text) = next.filter(|v| !v.is_empty() && !v.starts_with("--")) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        options.client_label = Some(trimmed.to_string());
                        index += 1;
                    }
                }
            }
            "--debug-token-dir" => {
                if has(next) {
                    options.debug_token_dir = next.map(str::to_string);
                    index += 1;
                }
            }
            "--agent-proxy-url" => {
                index += 1;
                match args.get(index).map(String::as_str) {
                    Some(url) if !url.trim().is_empty() && !url.starts_with("--") => {
                        options.set_env_by_flag("SELF_HOSTED_RUNNER_AGENT_PROXY_URL", url.to_string());
                    }
                    _ => return Err("--agent-proxy-url requires your proxy's https:// URL".into()),
                }
            }
            "--no-clone-through-agent-proxy" => options.no_clone_through_agent_proxy = true,
            "--no-agent-proxy-session-tokens" => options.no_agent_proxy_session_tokens = true,
            "--proxy-authorization-command" | "--proxy-authorization-file" => {
                let Some(value) = next.filter(|v| !v.starts_with("--")) else {
                    return Err("--proxy-authorization-command / --proxy-authorization-file requires a value".into());
                };
                if flag == "--proxy-authorization-command" {
                    options.proxy_authorization_command = Some(value.to_string());
                } else {
                    options.proxy_authorization_file = Some(value.to_string());
                }
                index += 1;
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("unknown flag {other}"));
                }
                if other.is_empty() {
                    return Err("empty argument \u{2014} a flag value may be unset (failed env/K8s substitution?)".into());
                }
                return Err(format!("unexpected argument '{other}' \u{2014} this command takes no positional arguments"));
            }
        }
        index += 1;
    }
    if options.start_dirs.is_empty() {
        let text = crate::runtime_env::var("SELF_HOSTED_RUNNER_START_DIR").unwrap_or_default();
        for part in text.split(',') {
            if !part.trim().is_empty() {
                start_dir("SELF_HOSTED_RUNNER_START_DIR", part.trim(), &mut options.start_dirs)?;
            }
        }
    }
    if options.nested_model_access {
        if let Some(text) = crate::runtime_env::var("SELF_HOSTED_RUNNER_NESTED_MODEL_CALL_BUDGET").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
            if !budget_from_flag {
                options.nested_model_call_budget = whole_number("SELF_HOSTED_RUNNER_NESTED_MODEL_CALL_BUDGET", &text)?;
            }
        }
        if allow.is_empty() {
            if let Ok(text) = crate::runtime_env::var("SELF_HOSTED_RUNNER_NESTED_MODEL_ALLOW") {
                options.nested_model_allow = Some(model_list("SELF_HOSTED_RUNNER_NESTED_MODEL_ALLOW", &text)?);
            }
        }
        if options.nested_model_allow.is_none() {
            return Err("--nested-model-access needs a list of models: set --nested-model-allow <models> or SELF_HOSTED_RUNNER_NESTED_MODEL_ALLOW to the comma-separated ids that a nested Claude Code may use, for example <model-id>,<prefix>*. Name every model that it uses: its main model, its small model for side tasks, and any subagent, fallback or advisor model. The runner forwards calls only to listed models, because it does not apply managed settings' model restrictions or ask before a model billed to usage credits.".into());
        }
    }
    let ssh_hosts: BTreeSet<String> = options.git_ssh_rewrite_hosts.iter().map(|h| h.to_lowercase()).collect();
    for (from, to) in &options.git_host_rewrites {
        if ssh_hosts.contains(from) {
            eprintln!("[runner:warn] --git-ssh-rewrite '{from}' will not match: --git-host-rewrite rewrites it to '{to}' first. Did you mean --git-ssh-rewrite '{to}'?");
        }
    }
    if options.diff_finds_nested_repository && options.capacity > 1 {
        return Err("--diff-finds-nested-repository requires --capacity 1. Turn the option off (the flag, or SELF_HOSTED_RUNNER_DIFF_FINDS_NESTED_REPOSITORY), or run every runner in this environment at --capacity 1. Why: another session's process, run by the same Unix user at the same time, could rewrite the checked copy of the repository's git settings after the check. In Claude Code's tests no rewritten setting made the git commands it runs under that copy start a program, but those tests cover one git version on Linux, so the runner also keeps other sessions out.".into());
    }
    Ok(options)
}

fn quote_option(value: Option<&str>) -> String {
    value.map(quote).unwrap_or_else(|| "undefined".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn capacity_reads_like_parse_int() {
        assert_eq!(parse(&args(&["--capacity", "2.5"])).unwrap().capacity, 2);
        assert_eq!(parse(&args(&["--capacity", "1e1"])).unwrap().capacity, 1);
        assert_eq!(
            parse(&args(&["--capacity", "0"])).unwrap_err(),
            "--capacity must be a positive integer, got: 0"
        );
        assert_eq!(parse(&args(&["--capacity"])).unwrap().capacity, 1);
    }

    #[test]
    fn unknown_and_positional_words_are_refused() {
        assert_eq!(parse(&args(&["--bogus"])).unwrap_err(), "unknown flag --bogus");
        assert!(parse(&args(&["worker"])).unwrap_err().starts_with("unexpected argument 'worker'"));
        assert!(parse(&args(&[""])).unwrap_err().starts_with("empty argument"));
    }

    #[test]
    fn host_rewrites_are_checked() {
        assert_eq!(
            parse(&args(&["--git-host-rewrite", "A=b", "--git-host-rewrite", "a=c"])).unwrap_err(),
            "duplicate --git-host-rewrite for 'a'"
        );
        assert!(parse(&args(&["--git-host-rewrite", "a=b/c"])).unwrap_err().contains("bare hostnames"));
    }

    #[test]
    fn minute_flags_write_milliseconds() {
        let options = parse(&args(&["--kill-session-after-min", "60", "--release-idle-session-min", "0.5"])).unwrap();
        assert_eq!(options.env("SELF_HOSTED_RUNNER_MAX_LIFETIME_MS").as_deref(), Some("3600000"));
        assert_eq!(options.env("SELF_HOSTED_RUNNER_SESSION_IDLE_MS").as_deref(), Some("30000"));
    }

    #[test]
    fn repository_folders_pair_wildcards() {
        assert!(repository_folder("f", "a/b=/x").is_ok());
        assert!(repository_folder("f", "a/*=/x/*").is_ok());
        assert!(repository_folder("f", "a/*=/x").is_err());
        assert!(repository_folder("f", "x").is_err());
    }
}
