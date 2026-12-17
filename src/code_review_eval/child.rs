use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::format::{dedupe, json};
use super::process::{exec, Exec, ExecResult};
use super::schema::{content_schema, stream_line_schema};
use super::signal::Signal;
use super::Fault;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    Retry,
    GiveUp,
    StopRun,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReviewFailure {
    pub(crate) message: String,
    pub(crate) cost_usd: Option<f64>,
    pub(crate) next: Next,
    pub(crate) wait_ms: u64,
    pub(crate) transcript: Option<String>,
}

impl ReviewFailure {
    pub(crate) fn new(message: impl Into<String>, cost_usd: Option<f64>, next: Next) -> ReviewFailure {
        ReviewFailure { message: message.into(), cost_usd, next, wait_ms: 0, transcript: None }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Thrown {
    Review(ReviewFailure),
    Fault(Fault),
}

impl Thrown {
    pub(crate) fn message(&self) -> String {
        match self {
            Thrown::Review(r) => r.message.clone(),
            Thrown::Fault(f) => f.message.clone(),
        }
    }
}

impl From<ReviewFailure> for Thrown {
    fn from(value: ReviewFailure) -> Thrown {
        Thrown::Review(value)
    }
}

impl From<Fault> for Thrown {
    fn from(value: Fault) -> Thrown {
        Thrown::Fault(value)
    }
}

pub(crate) const BASH: &str = "Bash";
pub(crate) const READ: &str = "Read";
pub(crate) const GREP: &str = "Grep";
pub(crate) const GLOB: &str = "Glob";
pub(crate) const AGENT: &str = "Agent";

#[derive(Clone, Debug)]
pub(crate) struct ChildRequest {
    pub(crate) cwd: PathBuf,
    pub(crate) prompt: String,
    pub(crate) model: String,
    pub(crate) effort: String,
    pub(crate) tools: Vec<&'static str>,
    pub(crate) project_settings: bool,
    pub(crate) json_schema: Option<Value>,
    pub(crate) timeout_ms: u64,
    pub(crate) signal: Signal,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ToolCall {
    pub(crate) input: Option<Value>,
    pub(crate) failed: bool,
    pub(crate) denied: bool,
    pub(crate) output: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ChildOutput {
    pub(crate) commands: Vec<String>,
    pub(crate) command: Option<String>,
    pub(crate) fork_prompt: Option<String>,
    pub(crate) fork_text: Option<String>,
    pub(crate) fork_status: Option<String>,
    pub(crate) structured: Option<Value>,
    pub(crate) tool_calls: Vec<ToolCall>,
    pub(crate) models: Vec<String>,
    pub(crate) failed_subagents: f64,
    pub(crate) cost_usd: Option<f64>,
    pub(crate) unpriced_usage: bool,
    pub(crate) transcript: String,
}

pub(crate) trait ChildRunner: Send + Sync {
    fn run(&self, request: &ChildRequest) -> Result<ChildOutput, ReviewFailure>;
}

const STOP_KINDS: [&str; 10] = [
    "authentication_failed", "oauth_org_not_allowed", "account_on_hold", "verification_required", "billing_error", "cloud_credential_error",
    "model_not_found", "usage_limit_reached", "model_requires_usage_credits", "claude_code_version_too_old",
];
const LIMIT_MESSAGES: [&str; 12] = [
    "You've hit your", "You've reached your", "You're out of usage credits", "Your org is out of usage \u{b7} add funds to continue",
    "Your org is out of usage \u{b7} contact your admin", "Your seat type doesn't include usage credits", "Your seat type doesn't include usage",
    "Your usage allocation has been disabled by your admin", "Your group's usage limit is set to $0", "Fable 5 requires usage credits",
    "You're out of extra usage", "Your seat type doesn't include extra usage",
];
const SIGN_IN_HINT: &str = " Reviews take apiKeyHelper and the cloud sign-in commands only from your user settings or your admin's, not from this repo's .claude settings. Put them in your user settings, run /login, or put the key or credentials in the environment.";

#[derive(Clone, Debug, Default)]
struct ApiError {
    api_status: Option<f64>,
    kind: Option<String>,
    cause: Option<String>,
    text: String,
}

fn status_of(e: &ApiError) -> Option<f64> {
    static STATUS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bAPI Error: ([0-9]{3})\b").expect("status"));
    e.api_status.or_else(|| STATUS.captures(&e.text).and_then(|c| c[1].parse::<f64>().ok()).filter(|n| *n != 0.0))
}

use regex::Regex;

fn policy_refusal(e: &ApiError) -> bool {
    static MONITOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\[[\w -]*monitor\]|\btool use denied\b").expect("monitor"));
    status_of(e) == Some(451.0) || matches!(e.cause.as_deref(), Some("safety_monitor_blocked" | "dlp_request_denied")) || MONITOR.is_match(&e.text)
}

fn next_after(e: &ApiError) -> Next {
    static USAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)usage limit reached|credit balance is too low|requires usage credits").expect("usage"));
    static LOGIN: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
        fancy_regex::Regex::new(r"(?i)(?:^|\s)/login(?![\w/-]|\.\w)|not logged in|failed to authenticate|invalid (?:api key|auth token)").expect("login")
    });
    static TOO_LONG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)prompt is too long").expect("too long"));
    if policy_refusal(e) {
        return Next::GiveUp;
    }
    let status = status_of(e);
    if matches!(status, Some(s) if s == 401.0 || s == 403.0 || s == 404.0)
        || [&e.kind, &e.cause].iter().any(|k| k.as_deref().is_some_and(|k| STOP_KINDS.contains(&k)))
        || USAGE.is_match(&e.text)
        || LIMIT_MESSAGES.iter().any(|m| e.text.contains(m))
        || LOGIN.is_match(&e.text).unwrap_or(false)
    {
        return Next::StopRun;
    }
    if matches!(status, Some(s) if s == 400.0 || s == 413.0) || e.kind.as_deref() == Some("invalid_request") || TOO_LONG.is_match(&e.text) {
        return Next::GiveUp;
    }
    Next::Retry
}

const BUSY_WAIT_MS: u64 = 60_000;

fn failure(message: String, cost: Option<f64>, e: &ApiError) -> ReviewFailure {
    static NOT_LOGGED_IN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)not logged in").expect("not logged in"));
    let next = next_after(e);
    let status = status_of(e).unwrap_or(0.0);
    let busy = status == 429.0 || status >= 500.0 || matches!(e.kind.as_deref(), Some("rate_limit" | "overloaded" | "server_error"));
    let message = if NOT_LOGGED_IN.is_match(&e.text) || e.kind.as_deref() == Some("cloud_credential_error") {
        format!("{message}{}{SIGN_IN_HINT}", if message.ends_with('.') { "" } else { "." })
    } else {
        message
    };
    ReviewFailure { message, cost_usd: cost, next, wait_ms: if next == Next::Retry && busy { BUSY_WAIT_MS } else { 0 }, transcript: None }
}

fn text_of(content: Option<&Value>) -> String {
    let parsed = content.and_then(|c| content_schema().parse(c).ok());
    match parsed {
        Some(Value::String(text)) => text,
        Some(Value::Array(blocks)) => blocks.iter().map(|b| b.get("text").and_then(Value::as_str).unwrap_or("")).collect(),
        _ => String::new(),
    }
}

fn blocks<'a>(lines: impl Iterator<Item = &'a Value>) -> Vec<&'a Value> {
    lines.flat_map(|l| l.get("message").and_then(|m| m.get("content")).and_then(Value::as_array).map(|a| a.iter().collect::<Vec<_>>()).unwrap_or_default()).collect()
}

fn api_error_of(line: &Value) -> ApiError {
    ApiError {
        api_status: line.get("api_error_status").and_then(Value::as_f64),
        kind: line.get("error").and_then(Value::as_str).map(str::to_string),
        cause: line.get("api_error").and_then(Value::as_str).map(str::to_string),
        text: text_of(line.get("message").and_then(|m| m.get("content"))),
    }
}

pub(crate) fn same_model(a: &str, b: &str) -> bool {
    crate::model::canonical(a) == crate::model::canonical(b)
}

const ERROR_LINE: usize = 200;
const FORK_PREFIX: &str = "forked-command-";

pub(crate) fn read_output(result: &ExecResult, request: &ChildRequest, version: &str) -> Result<ChildOutput, ReviewFailure> {
    let stdout = String::from_utf8_lossy(&result.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    let schema = stream_line_schema();
    let lines: Vec<Value> = stdout.split('\n').filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter_map(|v| schema.parse(&v).ok()).collect();
    let is = |l: &Value, t: &str| l.get("type").and_then(Value::as_str) == Some(t);
    let last_result = lines.iter().rev().find(|l| is(l, "result"));
    let usage: Vec<(String, f64, Option<String>)> = last_result
        .and_then(|r| r.get("modelUsage"))
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.get("costUSD").and_then(Value::as_f64).unwrap_or(0.0), v.get("costBasis").and_then(Value::as_str).map(str::to_string)))
                .collect()
        })
        .unwrap_or_default();
    let priced: Vec<&(String, f64, Option<String>)> = usage.iter().filter(|(model, _, basis)| !(basis.as_deref() == Some("unknown") && !same_model(model, &request.model))).collect();
    let cost = if last_result.and_then(|r| r.get("modelUsage")).is_some() {
        Some(priced.iter().map(|(_, c, _)| c).sum())
    } else if lines.is_empty() && !result.timed_out && !request.signal.aborted() {
        Some(0.0)
    } else {
        None
    };
    let assistant: Vec<&Value> = lines.iter().filter(|l| is(l, "assistant")).collect();
    let errored: Vec<&Value> = assistant.iter().copied().filter(|l| l.get("is_api_error_message") == Some(&Value::Bool(true)) || l.get("error").is_some()).collect();
    if errored.iter().any(|l| policy_refusal(&api_error_of(l))) {
        return Err(ReviewFailure::new("A policy check refused a model call, so this is not tried again.", cost, Next::GiveUp));
    }
    if request.signal.aborted() {
        return Err(ReviewFailure::new("The run was stopped.", cost, Next::GiveUp));
    }
    if result.timed_out {
        return Err(ReviewFailure::new(
            format!("Claude Code gave no answer within {} minutes.", super::format::js_number((request.timeout_ms as f64 / 60_000.0).round())),
            cost,
            Next::Retry,
        ));
    }
    if result.max_buffer_exceeded {
        return Err(ReviewFailure::new("Claude Code printed more than an eval can read, so this review is left out.", cost, Next::GiveUp));
    }
    let forked: Vec<&Value> =
        lines.iter().filter(|l| l.get("parent_tool_use_id").and_then(Value::as_str).is_some_and(|p| p.starts_with(FORK_PREFIX))).collect();
    let fork_assistant: Vec<&Value> = forked.iter().copied().filter(|l| is(l, "assistant")).collect();
    let top: Vec<&Value> = assistant.iter().copied().filter(|l| l.get("parent_tool_use_id").is_none_or(Value::is_null)).collect();
    let last = if fork_assistant.is_empty() { top.last() } else { fork_assistant.last() }.copied();
    let failed_last = last.filter(|l| errored.iter().any(|e| std::ptr::eq(*e, *l)));
    let init = lines.iter().find(|l| l.get("subtype").and_then(Value::as_str) == Some("init"));
    let child_version = init.and_then(|i| i.get("claude_code_version")).and_then(Value::as_str);
    let is_error = last_result.and_then(|r| r.get("is_error")).and_then(Value::as_bool).unwrap_or(false);
    let subtype = last_result.and_then(|r| r.get("subtype")).and_then(Value::as_str);
    if last_result.is_none() || child_version.is_none() || is_error || subtype != Some("success") || failed_last.is_some() || result.code != 0 {
        let from_result = if is_error {
            last_result.and_then(|r| r.get("result").and_then(Value::as_str).map(str::to_string).or_else(|| r.get("errors").and_then(|e| e.get(0)).and_then(Value::as_str).map(str::to_string)))
        } else {
            None
        };
        let raw = from_result.unwrap_or_else(|| match failed_last {
            None => format!("{stderr}\n{}", result.error.clone().unwrap_or_default()),
            Some(l) => api_error_of(l).text,
        });
        static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w").expect("word"));
        let line = raw.split('\n').find(|l| WORD.is_match(l)).map(|l| super::format::cut_units(l.trim(), ERROR_LINE));
        let message = match &line {
            Some(l) => format!("Claude Code failed: {l}"),
            None if last_result.is_none() || child_version.is_none() => format!("Claude Code's output is incomplete (exit code {}).", result.code),
            None if subtype != Some("success") => format!("Claude Code ended with {}.", subtype.unwrap_or("undefined")),
            None => format!("Claude Code exited with code {}.", result.code),
        };
        let mut error = failed_last.map(api_error_of).unwrap_or_default();
        error.api_status = last_result.and_then(|r| r.get("api_error_status")).and_then(Value::as_f64).or(failed_last.and_then(|l| l.get("api_error_status")).and_then(Value::as_f64));
        error.text = line.unwrap_or_default();
        return Err(failure(message, cost, &error));
    }
    let result_line = last_result.expect("checked");
    let child_version = child_version.expect("checked");
    if child_version != version {
        return Err(ReviewFailure::new(
            format!("Claude Code changed from version {version} to {child_version} during the run. Run the eval again."),
            cost,
            Next::StopRun,
        ));
    }
    let models: Vec<String> = dedupe(
        top.iter()
            .chain(fork_assistant.iter())
            .filter_map(|l| l.get("message").and_then(|m| m.get("model")).and_then(Value::as_str))
            .filter(|m| !m.starts_with('<'))
            .map(str::to_string),
    );
    if let Some(other) = models.iter().find(|m| !same_model(m, &request.model)) {
        let stops = result_line.get("safety_stops").and_then(Value::as_f64).unwrap_or(0.0);
        return Err(ReviewFailure::new(
            format!("{other} answered, not {}, the model asked for.", request.model),
            cost,
            if stops > 0.0 { Next::GiveUp } else { Next::StopRun },
        ));
    }
    let results: Vec<&Value> = blocks(lines.iter().filter(|l| is(l, "user")));
    let denied: Vec<&str> = lines
        .iter()
        .flat_map(|l| l.get("permission_denials").and_then(Value::as_array).map(|a| a.iter().collect::<Vec<_>>()).unwrap_or_default())
        .filter_map(|d| d.get("tool_use_id").and_then(Value::as_str))
        .collect();
    let task = lines
        .iter()
        .find(|l| l.get("subtype").and_then(Value::as_str) == Some("task_started") && l.get("tool_use_id").is_none())
        .and_then(|l| l.get("task_id"))
        .and_then(Value::as_str);
    let tool_calls = blocks(assistant.iter().copied())
        .into_iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        .map(|b| {
            let id = b.get("id").and_then(Value::as_str);
            let answer = results.iter().find(|r| r.get("tool_use_id").and_then(Value::as_str) == id && id.is_some());
            ToolCall {
                input: b.get("input").cloned(),
                failed: answer.is_none_or(|a| a.get("is_error") == Some(&Value::Bool(true))),
                denied: id.is_some_and(|id| denied.contains(&id)),
                output: text_of(answer.and_then(|a| a.get("content"))),
            }
        })
        .collect();
    let stats = result_line.get("subagent_stats");
    Ok(ChildOutput {
        commands: init.and_then(|i| i.get("slash_commands")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default(),
        command: lines
            .iter()
            .find(|l| is(l, "result") && l.get("local_command").is_some_and(|c| !c.is_null()))
            .and_then(|l| l.get("local_command"))
            .and_then(Value::as_str)
            .map(str::to_string),
        fork_prompt: forked.iter().filter(|l| is(l, "user")).map(|l| text_of(l.get("message").and_then(|m| m.get("content")))).find(|t| !t.is_empty()),
        fork_text: blocks(fork_assistant.iter().copied()).last().and_then(|b| b.get("text")).and_then(Value::as_str).map(str::to_string),
        fork_status: lines
            .iter()
            .find(|l| l.get("subtype").and_then(Value::as_str) == Some("task_notification") && task.is_some() && l.get("task_id").and_then(Value::as_str) == task)
            .and_then(|l| l.get("status"))
            .and_then(Value::as_str)
            .map(str::to_string),
        structured: result_line.get("structured_output").cloned(),
        tool_calls,
        models,
        failed_subagents: stats.and_then(|s| s.get("failed")).and_then(Value::as_f64).unwrap_or(0.0)
            + stats.and_then(|s| s.get("killed")).and_then(|k| k.get("system")).and_then(Value::as_f64).unwrap_or(0.0),
        cost_usd: cost,
        unpriced_usage: priced.len() < usage.len(),
        transcript: String::new(),
    })
}

const CONFINE: &str = "Work only inside the current working directory: don't read, list or search anything outside it, except a file in which a tool saved its own long output. Shell commands can only read, and a command with cd in it is refused: give paths from the current folder.";

fn disallowed() -> Vec<String> {
    let mut out: Vec<String> = vec!["WebFetch".into(), "WebSearch".into(), "mcp__*".into()];
    out.extend(
        [
            "gh", "glab", "docker", "dig", "nslookup", "host", "ping", "whois", "getent", "ssh-keyscan", "dscacheutil", "dns-sd", "resolvectl", "ss",
            "git ls-remote", "jq", "ps", "pstree", "pgrep", "top", "htop", "lsof", "env", "printenv", "set",
        ]
        .iter()
        .map(|c| format!("{BASH}({c}:*)")),
    );
    out.extend(
        [
            "wc *--f*", "diff *--*", "git blame *--ignore-revs-f*", "strings:*", "hexdump:*", "base64:*", "sha256sum:*", "sha1sum:*", "md5sum:*",
            "shasum:*", "sha512sum:*", "sha384sum:*", "sha224sum:*", "b2sum:*", "cksum:*", "git *--git-dir*", "git *--work-tree*", "git -C*",
            "git *--exec-path*", "git *--config-env*", "git *--upload-pack*",
        ]
        .iter()
        .map(|c| format!("{BASH}({c})")),
    );
    out.extend(["pdf", "png", "jpg", "jpeg", "gif", "webp"].iter().map(|e| format!("{READ}(**/*.{e})")));
    out
}

pub(crate) fn child_args(request: &ChildRequest, settings: &Path) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--output-format=stream-json".into(),
        "--verbose".into(),
        "--forward-subagent-text".into(),
        format!("--model={}", request.model),
        format!("--effort={}", request.effort),
        "--permission-mode=auto".into(),
        format!("--setting-sources={}", if request.project_settings { "project" } else { "" }),
        "--strict-mcp-config".into(),
        format!("--tools={}", request.tools.join(",")),
        format!("--disallowedTools={}", disallowed().join(",")),
        format!("--settings={}", settings.display()),
        "--no-session-persistence".into(),
        format!("--append-system-prompt={CONFINE}"),
        format!("--append-subagent-system-prompt={CONFINE}"),
    ];
    if let Some(schema) = &request.json_schema {
        args.push(format!("--json-schema={}", json(schema)));
    }
    args
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Confinement {
    pub(crate) deny_rules: Vec<String>,
    pub(crate) path: String,
}

fn user_settings() -> Map<String, Value> {
    settings_file(&crate::config::config_dir().join("settings.json")).0.unwrap_or_default()
}

pub(crate) fn child_settings(cwd: &Path, confinement: &Confinement) -> String {
    let user = user_settings();
    let mut map = Map::new();
    for key in ["apiKeyHelper", "proxyAuthHelper", "awsAuthRefresh", "awsCredentialExport", "gcpAuthRefresh", "modelOverrides", "disableAutoMode"] {
        if let Some(value) = user.get(key) {
            map.insert(key.into(), value.clone());
        }
    }
    let config = crate::config::config_dir();
    let memory = crate::runtime_env::var("CLAUDE_CODE_REMOTE_MEMORY_DIR").ok().filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| config.clone());
    let mut deny = confinement.deny_rules.clone();
    deny.extend([config, memory].iter().map(|dir| format!("Edit(/{}/**)", dir.display())));
    let mut permissions = Map::new();
    if let Some(value) = user.get("permissions").and_then(|p| p.get("disableAutoMode")) {
        permissions.insert("disableAutoMode".into(), value.clone());
    }
    permissions.insert("blockReadsOutsideWorkingDirectories".into(), true.into());
    permissions.insert("blockWritesOutsideWorkingDirectories".into(), true.into());
    permissions.insert("deny".into(), dedupe(deny).into());
    map.insert("permissions".into(), Value::Object(permissions));
    map.insert("sandbox".into(), json!({"autoAllowBashIfSandboxed": false}));
    let holder = cwd.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    map.insert("claudeMdExcludes".into(), json!([format!("!**/{holder}/**")]));
    json(&Value::Object(map))
}

fn loads_code(name: &str) -> bool {
    const PATHS: [&str; 18] = [
        "PATH", "PYTHONPATH", "NODE_PATH", "RUBYLIB", "PERL5LIB", "PERLLIB", "GEM_PATH", "CLASSPATH", "DYLD_LIBRARY_PATH", "DYLD_FRAMEWORK_PATH",
        "LD_LIBRARY_PATH", "LIBRARY_PATH", "CPATH", "C_INCLUDE_PATH", "CPLUS_INCLUDE_PATH", "R_LIBS", "R_LIBS_USER", "R_LIBS_SITE",
    ];
    const LOADERS: &[&str] = &[
        "GOFLAGS", "RUSTFLAGS", "GIT_EDITOR", "GIT_SEQUENCE_EDITOR", "GIT_EXTERNAL_DIFF", "GIT_PROXY_COMMAND", "SUDO_ASKPASS", "ZDOTDIR", "NULLCMD",
        "READNULLCMD", "CDPATH", "GCONV_PATH", "NLSPATH", "DOTNET_STARTUP_HOOKS", "NPM_CONFIG_NODE_OPTIONS", "LESSOPEN", "LESSCLOSE", "MANPAGER",
        "MAVEN_OPTS", "MAVEN_ARGS", "MAVEN_CONFIG", "ANT_OPTS", "ANT_ARGS", "GRADLE_OPTS", "JAVA_OPTS", "JVM_OPTS", "LEIN_JVM_OPTS", "ES_JAVA_OPTS",
        "SBT_OPTS", "SONAR_SCANNER_OPTS", "SONAR_SCANNER_JAVA_OPTS", "MAKEFLAGS", "GNUMAKEFLAGS", "MFLAGS", "MAKEFILES", "AWKPATH", "AWKLIBPATH",
        "DEVELOPER_DIR", "CFLAGS", "CXXFLAGS", "CPPFLAGS", "LDFLAGS", "LDLIBS", "CC", "CXX", "CPP", "MAKE", "AR", "AS", "LD", "LEX", "YACC",
        "RANLIB", "ARFLAGS", "RANLIBFLAGS", "NM", "STRIP", "OBJCOPY", "OBJDUMP", "PKG_CONFIG", "FC", "F77", "FFLAGS", "FCFLAGS", "CGO_CFLAGS",
        "CGO_CPPFLAGS", "CGO_CXXFLAGS", "CGO_FFLAGS", "CGO_LDFLAGS", "HOST_CC", "HOST_CXX", "HOST_AR", "HOST_RANLIB", "HOST_ARFLAGS", "HOST_CFLAGS",
        "HOST_CXXFLAGS", "TARGET_RANLIB", "TARGET_ARFLAGS", "TARGET_CC", "TARGET_CXX", "TARGET_AR", "TARGET_CFLAGS", "TARGET_CXXFLAGS",
        "GCC_EXEC_PREFIX", "COMPILER_PATH", "DEPENDENCIES_OUTPUT", "SUNPRO_DEPENDENCIES", "GOAUTH", "GOTOOLCHAIN", "OPENSSL_ENGINES", "SHELLOPTS",
        "BASHOPTS", "PS4", "PROMPT_COMMAND", "GIT_SSH_COMMAND", "GIT_SSH", "GIT_EXEC_PATH", "GIT_ASKPASS", "SSH_ASKPASS", "GIT_PAGER", "PAGER",
        "EDITOR", "VISUAL", "BROWSER", "PYTHONWARNINGS", "PYTHONBREAKPOINT", "PERL5DB", "NODE_REPL_EXTERNAL_MODULE", "JAVA_TOOL_OPTIONS",
        "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS", "IBM_JAVA_OPTIONS", "OPENJ9_JAVA_OPTIONS", "NODE_OPTIONS", "NODE_COMPILE_CACHE", "PYTHONSTARTUP",
        "PYTHONHOME", "PYTHONUSERBASE", "BASH_ENV", "ENV", "PERL5OPT", "RUBYOPT", "GEM_HOME", "RUBYGEMS_GEMDEPS", "BUNDLE_GEMFILE", "OPENSSL_CONF",
        "OPENSSL_CONF_INCLUDE", "OPENSSL_MODULES", "DYLD_INSERT_LIBRARIES", "LD_PRELOAD", "LD_AUDIT", "BUN_OPTIONS", "NPM_CONFIG_SCRIPT_SHELL",
        "RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "RUSTDOC", "CARGO_BUILD_RUSTC", "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_RUSTDOC", "CARGO_BUILD_RUSTFLAGS", "RUSTDOCFLAGS", "CARGO_BUILD_RUSTDOCFLAGS",
        "CARGO_ENCODED_RUSTDOCFLAGS", "CARGO_ENCODED_RUSTFLAGS", "GOROOT", "PSMODULEPATH", "JAVA_HOME", "JAVACMD", "JDK_HOME", "DOTNET_ROOT",
        "COREPACK_HOME", "VIRTUAL_ENV", "CONDA_PREFIX", "PYENV_ROOT", "PYENV_VERSION", "VOLTA_HOME", "ASDF_DIR", "ASDF_DATA_DIR", "RBENV_ROOT",
        "RBENV_VERSION", "NODENV_ROOT", "NODENV_VERSION", "GOENV_ROOT", "GOENV_VERSION", "JENV_ROOT", "JENV_VERSION", "PLENV_ROOT", "PLENV_VERSION",
        "PERL5SHELL", "RUBYSHELL", "NODE_V8_COVERAGE", "NODE_REDIRECT_WARNINGS", "AWS_PAGER", "GH_PAGER", "CLOUDSDK_PYTHON", "CLOUDSDK_PYTHON_ARGS",
        "CLOUDSDK_GSUTIL_PYTHON", "CLOUDSDK_BQ_PYTHON", "UV_PYTHON", "GH_BROWSER", "SOPS_GPG_EXEC", "RSYNC_RSH", "CVS_RSH", "TAR_OPTIONS",
        "DOCKER_CLI_PLUGIN_EXTRA_DIRS", "R_PROFILE", "R_PROFILE_USER", "R_ENVIRON", "R_ENVIRON_USER",
    ];
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:DYLD_|LD_|BASH_FUNC_|GIT_CONFIG_|LUA_|BUN_INSPECT|TF_CLI_ARGS|CARGO_ALIAS_|CARGO_TARGET_[A-Z0-9_]+_(?:RUNNER|LINKER|RUSTFLAGS|RUSTDOCFLAGS)$|(?:CC|CXX|AR|RANLIB|(?:AR|RANLIB)FLAGS|FC?FLAGS|CFLAGS|CXXFLAGS|LDFLAGS)_(?:X86_64|I[3-6]86|AARCH64|ARM|RISCV|WASM|POWERPC|S390X|MIPS|SPARC|LOONGARCH|THUMB)[A-Z0-9_-]*$|[A-Z0-9][A-Z0-9_]*_(?:EXTERNAL_DIFF|PAGER|EDITOR)$)").expect("loaders")
    });
    let upper = name.to_uppercase().replace('-', "_");
    PATHS.contains(&upper.as_str()) || LOADERS.contains(&upper.as_str()) || PATTERN.is_match(&upper)
}

pub(crate) fn child_env(cwd: &Path, confinement: &Confinement) -> BTreeMap<String, String> {
    let base = super::git::environment(cwd, true);
    let mut env = base.clone();
    env.insert("GIT_CONFIG_GLOBAL".into(), "/dev/null".into());
    env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    for key in ["GIT_GRAFT_FILE"] {
        env.remove(key);
    }
    if env.contains_key("PATH") {
        let kept: Vec<&str> = confinement.path.split(':').filter(|e| e.starts_with('/')).collect();
        env.insert("PATH".into(), if kept.is_empty() { "/dev/null".into() } else { kept.join(":") });
    } else {
        env.insert("PATH".into(), confinement.path.clone());
    }
    let mut pins = super::git::pinned_config();
    pins.push(("safe.bareRepository".into(), "explicit".into()));
    super::git::add_config(&mut env, &pins);
    env.insert("GIT_PROXY_COMMAND".into(), String::new());
    static GIT_KEEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^GIT_(CONFIG_|SSH_COMMAND$|PROXY_COMMAND$)").expect("git keep"));
    let drop: Vec<String> = base
        .keys()
        .filter(|k| !GIT_KEEP.is_match(k) && k.to_uppercase() != "PATH" && (loads_code(k) || k.to_uppercase() == "RIPGREP_CONFIG_PATH"))
        .cloned()
        .collect();
    for key in drop {
        env.remove(&key);
    }
    for key in [
        "BASH_ENV", "ENV", "ZDOTDIR", "CLAUDE_ENV_FILE", "CLAUDE_CODE_SHELL_PREFIX", "GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_PLUGIN_DIRS", "CLAUDE_CODE_EFFORT_LEVEL", "CLAUDE_CODE_REPORT_FINDINGS", "CLAUDE_CODE_COORDINATOR_MODE",
        "ANTHROPIC_MODEL", "CLAUDE_CODE_SUBAGENT_MODEL", "CLAUDE_CODE_SUBAGENT_MODEL_FORCE",
    ] {
        env.remove(key);
    }
    env.insert("DISABLE_AUTOUPDATER".into(), "1".into());
    env.insert("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into());
    env.insert("CLAUDE_CODE_EVAL_CONFINED".into(), "1".into());
    env
}

const MAX_OUTPUT: usize = 67_108_864;

fn managed_auto_allow() -> bool {
    crate::config::settings_sources()
        .iter()
        .any(|(name, source)| name == "policySettings" && source.pointer("/sandbox/autoAllowBashIfSandboxed") == Some(&Value::Bool(true)))
}

pub(crate) struct ClaudeChild {
    pub(crate) confinement: Confinement,
    pub(crate) version: String,
}

impl ChildRunner for ClaudeChild {
    fn run(&self, request: &ChildRequest) -> Result<ChildOutput, ReviewFailure> {
        if managed_auto_allow() {
            return Err(ReviewFailure::new(
                "Reviews can't be confined here: managed settings turn on sandbox.autoAllowBashIfSandboxed. Use a machine without it, or ask your admin.",
                Some(0.0),
                Next::StopRun,
            ));
        }
        let holder = request.cwd.parent().unwrap_or(&request.cwd);
        let settings = holder.join(format!(".settings-{}.json", uuid::Uuid::new_v4()));
        let written = {
            use std::io::Write;
            use crate::platform::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&settings)
                .and_then(|mut f| f.write_all(child_settings(&request.cwd, &self.confinement).as_bytes()))
        };
        if let Err(error) = written {
            return Err(ReviewFailure::new(error.to_string(), Some(0.0), Next::GiveUp));
        }
        let program = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("claude"));
        let args = child_args(request, &settings);
        let env = child_env(&request.cwd, &self.confinement);
        let result = exec(&Exec {
            program: &program,
            args: &args,
            cwd: &request.cwd,
            env: &env,
            input: Some(request.prompt.as_bytes()),
            signal: &request.signal,
            timeout: Duration::from_millis(request.timeout_ms),
            max_buffer: MAX_OUTPUT,
            own_group: true,
        });
        let _ = std::fs::remove_file(&settings);
        let transcript = String::from_utf8_lossy(&result.stdout).into_owned();
        match read_output(&result, request, &self.version) {
            Ok(mut out) => {
                out.transcript = transcript;
                Ok(out)
            }
            Err(mut failure) => {
                failure.transcript = Some(transcript);
                Err(failure)
            }
        }
    }
}

fn settings_file(path: &Path) -> (Option<Map<String, Value>>, bool) {
    match std::fs::read_to_string(path) {
        Err(_) => (None, false),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => (Some(map), false),
            _ => (None, true),
        },
    }
}

fn deny_of(map: Option<&Map<String, Value>>) -> Vec<String> {
    map.and_then(|m| m.get("permissions"))
        .and_then(|p| p.get("deny"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

static PROJECT_ROOTED: LazyLock<fancy_regex::Regex> =
    LazyLock::new(|| fancy_regex::Regex::new(r"^(Read|Edit|Write|Glob|Grep)\(/(?!/)").expect("project rooted"));

fn reaches(pattern: &[&str], path: &[String]) -> bool {
    for (index, part) in path.iter().enumerate() {
        let Some(want) = pattern.get(index) else { return true };
        if *want == "**" {
            return true;
        }
        let (have, want) = (part.to_lowercase(), want.to_lowercase());
        if !want.contains(['*', '?', '[', ']', '{', '}', '\\']) {
            if want != have {
                return false;
            }
            continue;
        }
        if want.contains(['[', ']', '{', '}', '\\']) {
            continue;
        }
        if !glob_part(&want, &have) {
            return false;
        }
    }
    true
}

fn glob_part(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut s, mut star, mut mark, mut y) = (0usize, None::<usize>, 0usize, 0usize);
    while y < t.len() {
        if s < p.len() && p[s] == '*' {
            s += 1;
            star = Some(s);
            mark = y;
        } else if s < p.len() && (p[s] == '?' || p[s] == t[y]) {
            s += 1;
            y += 1;
        } else if let Some(after) = star {
            s = after;
            mark += 1;
            y = mark;
        } else {
            return false;
        }
    }
    p[s.min(p.len())..].iter().all(|c| *c == '*')
}

fn covering_rule(repo: &[PathBuf], rules: &[String]) -> Option<(String, String)> {
    let home = crate::platform::home_dir().unwrap_or_default();
    for rule in rules {
        let Some((tool, content)) = rule.strip_suffix(')').and_then(|r| r.split_once('(')) else { continue };
        if tool != "Read" {
            continue;
        }
        let (root, relative) = if let Some(rest) = content.strip_prefix("//") {
            (PathBuf::from("/"), rest.to_string())
        } else if let Some(rest) = content.strip_prefix("~/") {
            (home.clone(), rest.to_string())
        } else {
            continue;
        };
        if relative.starts_with('!') {
            continue;
        }
        let parts: Vec<&str> = relative.split('/').filter(|p| !p.is_empty()).collect();
        let everything = parts.len() <= 1 && !relative.starts_with('/') || relative == "**";
        for dir in repo {
            let rel = super::place::relative(&root, dir);
            let segments: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).filter(|s| !s.is_empty() && s != ".").collect();
            if segments.first().is_some_and(|s| s == "..") {
                if !super::place::relative(dir, &root).components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                    return Some((tool.to_string(), content.to_string()));
                }
                continue;
            }
            if everything || reaches(&parts, &segments) {
                return Some((tool.to_string(), content.to_string()));
            }
        }
    }
    None
}

pub(crate) fn deny_rules(repo: &Path, real: &Path) -> Result<Vec<String>, Fault> {
    let project = [repo.join(".claude").join("settings.json"), repo.join(".claude").join("settings.local.json")];
    let user_path = crate::config::config_dir().join("settings.json");
    for path in project.iter().chain(std::iter::once(&user_path)) {
        let (_, broken) = settings_file(path);
        if broken {
            return Err(Fault::new(
                format!("{} can't be read as settings, so the reviews would run without its deny rules. Fix the file: \"claude doctor\" names the fault.", path.display()),
                "a settings file did not load for a code review eval",
            ));
        }
    }
    let managed = crate::config::managed_settings_path();
    if managed.exists() && settings_file(&managed).1 {
        return Err(Fault::new(
            format!(
                "Your admin's managed settings didn't load ({}), so the reviews would run without their deny rules. Ask your admin to fix them, or run the eval on a machine where they load.",
                managed.display()
            ),
            "managed settings did not load for a code review eval",
        ));
    }
    let local_project: Vec<String> = project
        .iter()
        .flat_map(|p| deny_of(settings_file(p).0.as_ref()))
        .map(|rule| PROJECT_ROOTED.replace(&rule, "$1(./").into_owned())
        .collect();
    let policy: Vec<String> = crate::config::settings_sources()
        .iter()
        .filter(|(name, _)| name == "policySettings")
        .flat_map(|(_, source)| deny_of(source.as_object()))
        .collect();
    let mut all = local_project;
    all.extend(deny_of(Some(&user_settings())));
    all.extend(policy.iter().cloned());
    let spellings: Vec<String> = dedupe([repo, real].iter().map(|p| p.to_string_lossy().into_owned()));
    let home = crate::platform::home_dir().map(|h| h.to_string_lossy().into_owned()).unwrap_or_default();
    let rewritten: Vec<String> = all
        .iter()
        .map(|rule| {
            spellings.iter().fold(rule.clone(), |acc, dir| {
                let acc = acc.replacen(&format!("(/{dir}/"), "(./", 1);
                acc.replacen(&format!("({}/", dir.replacen(&home, "~", 1)), "(./", 1)
            })
        })
        .collect();
    let managed_only = crate::config::settings_sources()
        .iter()
        .any(|(name, source)| name == "policySettings" && source.get("allowManagedPermissionRulesOnly") == Some(&Value::Bool(true)));
    if managed_only && rewritten[rewritten.len() - policy.len()..].iter().zip(&policy).any(|(a, b)| a != b) {
        return Err(Fault::new(
            "An admin's deny rule names this repo by its path, and their settings set allowManagedPermissionRulesOnly. Each review runs in a copy of the repo, and that setting keeps the rule from reaching the copy, so the files it protects could be read. Use a machine without that setting, or ask your admin.",
            "a managed deny rule could not reach a code review eval",
        ));
    }
    static ABSOLUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\w+\((//|~/)").expect("absolute rule"));
    let absolute: Vec<String> = all.iter().zip(&rewritten).filter(|(a, b)| a == b && ABSOLUTE.is_match(a)).map(|(a, _)| a.clone()).collect();
    if let Some((tool, content)) = covering_rule(&[repo.to_path_buf()], &absolute) {
        return Err(Fault::new(
            format!(
                "The deny rule {tool}({content}) can cover files of this repo, and it may not reach the copy of the repo that each review runs in, so those files could be read. Write the rule as the repo's full path and what lies under it, ending in /** for a folder, or run the eval where the rule isn't set."
            ),
            "a deny rule could not reach a code review eval",
        ));
    }
    Ok(dedupe(rewritten))
}

pub(crate) fn confined_path(repo: &Path) -> String {
    let path = crate::runtime_env::var("PATH").unwrap_or_default();
    let mut roots: Vec<PathBuf> = vec![repo.to_path_buf()];
    if let Some(root) = super::place::git_root(repo) {
        roots.push(root);
    }
    let roots: Vec<PathBuf> = dedupe(roots.into_iter().map(|r| crate::platform::canonicalize(&r).unwrap_or(r)));
    path.split(':').filter(|e| !e.is_empty() && e.starts_with('/')).filter(|entry| !leads_inside(entry, &roots)).collect::<Vec<_>>().join(":")
}

fn leads_inside(entry: &str, roots: &[PathBuf]) -> bool {
    let unsafe_dir = |p: &Path| {
        static TMP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:/private)?/tmp(?:/|$)").expect("tmp"));
        TMP.is_match(&p.to_string_lossy())
    };
    let under = |p: &Path| {
        let shown = format!("{}/", p.to_string_lossy().to_lowercase());
        roots.iter().any(|r| shown.starts_with(&format!("{}/", r.to_string_lossy().to_lowercase())))
    };
    let mut parts: std::collections::VecDeque<String> = entry.split('/').filter(|p| !p.is_empty()).map(str::to_string).collect();
    let mut at = PathBuf::from("/");
    let mut hops = 0;
    while let Some(part) = parts.pop_front() {
        at = if part == ".." { at.parent().map_or(PathBuf::from("/"), Path::to_path_buf) } else { at.join(&part) };
        if under(&at) || unsafe_dir(&at) {
            return true;
        }
        if let Ok(target) = std::fs::read_link(&at) {
            hops += 1;
            if hops > 40 {
                return true;
            }
            let text = target.to_string_lossy().into_owned();
            let segments: Vec<String> = text.split('/').filter(|p| !p.is_empty()).map(str::to_string).collect();
            for segment in segments.into_iter().rev() {
                parts.push_front(segment);
            }
            at = if target.is_absolute() { PathBuf::from("/") } else { at.parent().map_or(PathBuf::from("/"), Path::to_path_buf) };
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> ChildRequest {
        ChildRequest {
            cwd: PathBuf::from("/tmp/x/repo"),
            prompt: String::new(),
            model: "claude-opus-5-5".into(),
            effort: "high".into(),
            tools: vec![],
            project_settings: false,
            json_schema: None,
            timeout_ms: 2_700_000,
            signal: Signal::never(),
        }
    }

    fn result(stdout: &str, code: i32) -> ExecResult {
        ExecResult { code, exit_code: Some(code), stdout: stdout.as_bytes().to_vec(), ..ExecResult::default() }
    }

    #[test]
    fn a_success_line_with_another_version_stops_the_run() {
        let out = "{\"type\":\"system\",\"subtype\":\"init\",\"claude_code_version\":\"9.9.9\"}\n{\"type\":\"result\",\"subtype\":\"success\",\"modelUsage\":{\"claude-opus-5-5\":{\"costUSD\":0.5}}}\n";
        let failure = read_output(&result(out, 0), &request(), "2.1.337").unwrap_err();
        assert_eq!(failure.next, Next::StopRun);
        assert_eq!(failure.cost_usd, Some(0.5));
        assert_eq!(failure.message, "Claude Code changed from version 2.1.337 to 9.9.9 during the run. Run the eval again.");
    }

    #[test]
    fn rate_limits_wait_and_retry() {
        let out = "{\"type\":\"system\",\"subtype\":\"init\",\"claude_code_version\":\"2.1.337\"}\n{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"result\":\"API Error: 529 overloaded\"}\n";
        let failure = read_output(&result(out, 1), &request(), "2.1.337").unwrap_err();
        assert_eq!((failure.next, failure.wait_ms), (Next::Retry, 60_000));
        assert_eq!(failure.message, "Claude Code failed: API Error: 529 overloaded");
    }

    #[test]
    fn a_login_failure_stops_the_run_and_says_where_keys_come_from() {
        let out = "{\"type\":\"system\",\"subtype\":\"init\",\"claude_code_version\":\"2.1.337\"}\n{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"result\":\"Not logged in \u{b7} Please run /login\"}\n";
        let failure = read_output(&result(out, 1), &request(), "2.1.337").unwrap_err();
        assert_eq!(failure.next, Next::StopRun);
        assert!(failure.message.starts_with("Claude Code failed: Not logged in \u{b7} Please run /login. Reviews take apiKeyHelper"));
    }

    #[test]
    fn deny_rule_reach() {
        assert!(reaches(&["Users", "**"], &["Users".into(), "me".into(), "repo".into()]));
        assert!(!reaches(&["Users", "me", "secret", "**"], &["Users".into(), "me".into(), "repo".into()]));
        assert!(reaches(&["Users", "m*", "repo"], &["Users".into(), "me".into(), "repo".into()]));
    }
}
