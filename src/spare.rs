use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::sdk_control::{ControlError, Request};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimState {
    None,
    Parked,
    Claiming,
    Claimed,
    Failed,
}

pub const WAITING: &str = "not_claimed: this process is a spare waiting for claim_session; send this request after the claim";
pub const FAILED: &str = "not_claimed: the claim of this spare failed; discard the process and start the session cold";
pub const MODEL_OR_AGENT: &str = "not_claimed: a spare takes no model or agent before claim_session, because the PreModelSwitch hooks that must vet them cannot run until then. Nothing in this request was applied: send model and agent after the claim, and any other settings it carried without them before it, or that claim is refused";
pub const MESSAGE_WAITING: &str = "not_claimed: this process was started with --await-claim and has not been claimed; send claim_session before the first message";
pub const MESSAGE_FAILED: &str = "not_claimed: the claim of this spare failed; discard it and start the session normally";
const NOT_A_SPARE: &str = "not_a_spare: claim_session is only accepted by a process started with --await-claim that has not been claimed yet";
const REFUSED_WHOLE: &str = "an apply_flag_settings that named a model or agent was refused whole while the spare was parked, so its other settings are not in force";
const WINDOWS_SANDBOX: &str = "this session needs the Windows sandbox, which has to start in the session's folder; start this session cold";
const ABOVE_PROMPT_DRAFT: &str = "above-prompt-draft";

const REFUSED_UNTIL_CLAIMED: &[&str] = &[
    "set_cwd", "update_settings", "add_directory", "remove_directory", "register_repo_root", "seed_read_state",
    "stage_file", "read_file", "get_task_output", "list_directory", "start_shell_task", "file_suggestions",
    "get_workspace_diff", "rewind_files", "list_cloud_sessions", "get_cloud_session", "get_cloud_session_transcript",
    "update_cloud_session", "log_host_events", "mcp_set_servers", "mcp_reconnect", "reload_connectors", "mcp_toggle",
    "mcp_read_resource", "set_model", "mcp_call", "side_question", "launch_fork", "ultrareview_launch",
    "fork_conversation", "rewind_conversation", "poll_event", "prefetch_attachments", "send_task_message",
    "decide_held_peer_message", "set_peer_delivery", "mcp_tasks_changed", "set_attached_project", "set_spend_tags", "get_spend_tags",
    "channel_enable", "remote_control", "set_color", "turn_handoff", "comparison_fork", "ui_attach", "ui_detach",
    "ui_render", "ui_press", "ui_input", "ui_select", "ui_panes", "ui_pane_show", "ui_pane_focus", "ui_close",
    "ui_scroll", "ui_focus", "ui_prompt_edit", "ui_prompt_autocomplete", "ui_client_module", "ui_client_press",
    "ui_message", "ui_client_fault",
];

const CLAIMABLE_ENV: [&str; 3] = ["CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_SESSION_ACCESS_TOKEN", "CLAUDE_CODE_HOST_SESSION_ID"];

#[derive(Clone, Debug)]
struct FlagRequest {
    id: String,
    answer: Option<FlagAnswer>,
    roots_object: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum FlagAnswer {
    NoEffect,
    Answered(Option<String>),
}

#[derive(Clone, Debug, PartialEq)]
enum StartFile {
    Absent,
    Unreadable,
    Read([u8; 32]),
}

struct Inner {
    state: ClaimState,
    parked_at: Option<Instant>,
    relocated: bool,
    mode_supplied: bool,
    flags: Vec<FlagRequest>,
    start_files: Vec<(PathBuf, StartFile)>,
    held_plugins: BTreeSet<String>,
    held_required: bool,
    held_agent: Option<String>,
    agent_keeps_project_memory: bool,
    agent_from_project_tier: bool,
    roots_pending: bool,
}

pub struct Spare {
    inner: Mutex<Inner>,
    settled: tokio::sync::watch::Sender<Option<bool>>,
}

impl Default for Spare {
    fn default() -> Self {
        Self::new()
    }
}

impl Spare {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                state: ClaimState::None,
                parked_at: None,
                relocated: false,
                mode_supplied: true,
                flags: Vec::new(),
                start_files: Vec::new(),
                held_plugins: BTreeSet::new(),
                held_required: false,
                held_agent: None,
                agent_keeps_project_memory: false,
                agent_from_project_tier: false,
                roots_pending: false,
            }),
            settled: tokio::sync::watch::channel(None).0,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn state(&self) -> ClaimState {
        self.lock().state
    }

    pub fn park(&self, mode_supplied: bool, parking_folder: &Path) {
        let mut inner = self.lock();
        if inner.state != ClaimState::Parked {
            self.settled.send_replace(None);
        }
        inner.state = ClaimState::Parked;
        inner.parked_at = Some(Instant::now());
        inner.mode_supplied = mode_supplied;
        inner.start_files = settings_files(parking_folder).into_iter().map(|(_, path)| {
            let read = read_start_file(&path);
            (path, read)
        }).collect();
    }

    pub fn parked(&self) -> bool {
        self.state() == ClaimState::Parked
    }

    pub fn parked_or_failed(&self) -> bool {
        matches!(self.state(), ClaimState::Parked | ClaimState::Failed)
    }

    pub fn not_a_session(&self) -> bool {
        let inner = self.lock();
        match inner.state {
            ClaimState::Parked | ClaimState::Failed => true,
            ClaimState::Claiming => !inner.relocated,
            _ => false,
        }
    }

    pub fn unclaimed(&self) -> bool {
        matches!(self.state(), ClaimState::Parked | ClaimState::Claiming | ClaimState::Failed)
    }

    fn begin_claim(&self) -> Option<u64> {
        let mut inner = self.lock();
        inner.state = ClaimState::Claiming;
        inner.relocated = false;
        inner.parked_at.map(|at| at.elapsed().as_millis() as u64)
    }

    fn mark_relocated(&self) {
        self.lock().relocated = true;
    }

    fn settle_claimed(&self) {
        self.lock().state = ClaimState::Claimed;
        self.settled.send_replace(Some(true));
    }

    fn settle_failed(&self) {
        self.lock().state = ClaimState::Failed;
        self.settled.send_replace(Some(false));
    }

    pub async fn wait_claim(&self) -> bool {
        if self.state() == ClaimState::None {
            return false;
        }
        let mut settled = self.settled.subscribe();
        let claimed = settled.wait_for(Option::is_some).await.map(|value| *value == Some(true)).unwrap_or(false);
        claimed
    }

    fn refusal_text(&self) -> &'static str {
        if self.state() == ClaimState::Failed { FAILED } else { WAITING }
    }

    pub fn message_refusal(&self) -> Option<&'static str> {
        match self.state() {
            ClaimState::Failed => Some(MESSAGE_FAILED),
            ClaimState::Parked | ClaimState::Claiming => Some(MESSAGE_WAITING),
            _ => None,
        }
    }

    pub fn gate(&self, id: &str, subtype: &str, request: &Request) -> Option<ControlError> {
        if subtype == "apply_flag_settings" {
            self.flags_received(id, request.get("settings"));
        }
        if self.unclaimed() && REFUSED_UNTIL_CLAIMED.contains(&subtype) && !self.draws_draft(subtype, request) {
            let refusal = self.refusal_text();
            return Some(ControlError::new(refusal));
        }
        if subtype == "apply_flag_settings" && self.parked_or_failed() {
            let settings = request.get("settings").and_then(Value::as_object)?;
            if !settings.contains_key("model") && !settings.contains_key("agent") {
                return None;
            }
            if crate::sdk_control::session::flag_settings_refusal(request.get("settings")).is_some() {
                return None;
            }
            let refusal = if self.state() == ClaimState::Failed { FAILED } else { MODEL_OR_AGENT };
            if settings.keys().all(|key| key == "model" || key == "agent") {
                self.flags_settle(id, FlagAnswer::NoEffect);
            } else {
                self.flags_settle(id, FlagAnswer::Answered(Some(REFUSED_WHOLE.to_string())));
            }
            return Some(ControlError::new(refusal));
        }
        None
    }

    fn draws_draft(&self, subtype: &str, request: &Request) -> bool {
        if !self.parked() || crate::config::project_config_root().is_some() || self.holds_managed_plugin(managed_plugins) {
            return false;
        }
        let text = |key: &str| request.get(key).and_then(Value::as_str);
        match subtype {
            "ui_render" => {
                text("surface") == Some("desktop") && text("component") == Some("AbovePrompt") && text("instance_id") == Some(ABOVE_PROMPT_DRAFT)
            }
            "ui_press" | "ui_input" => {
                text("surface") == Some("desktop")
                    && text("key").is_some_and(|key| !key.is_empty())
                    && request.get("component").is_none_or(|component| component.as_str() == Some("AbovePrompt"))
                    && request.get("instance_id").is_none_or(|instance| instance.as_str() == Some(ABOVE_PROMPT_DRAFT))
                    && ["render", "press_id", "client_id", "href"].iter().all(|key| !request.contains_key(*key))
            }
            _ => false,
        }
    }

    fn flags_received(&self, id: &str, settings: Option<&Value>) {
        let mut inner = self.lock();
        let last = inner.flags.iter().rposition(|request| matches!(request.answer, Some(FlagAnswer::Answered(_))));
        let mut index = 0;
        inner.flags.retain(|request| {
            let keep = last.is_none_or(|last| index >= last) || request.answer.is_none();
            index += 1;
            keep
        });
        let roots = settings.and_then(Value::as_object).and_then(|settings| settings.get("additionalDirectoryConfigRoots"));
        if roots.is_some_and(|roots| !roots.is_null()) {
            inner.roots_pending = true;
        }
        inner.flags.push(FlagRequest { id: id.to_string(), answer: None, roots_object: roots.is_some_and(Value::is_object) });
    }

    pub fn flags_answered(&self, id: &str, refusal: Option<String>) {
        self.flags_settle(id, FlagAnswer::Answered(refusal));
    }

    fn flags_settle(&self, id: &str, answer: FlagAnswer) {
        let mut inner = self.lock();
        let open = inner.flags.iter().position(|request| request.id == id && request.answer.is_none());
        let at = open.or_else(|| inner.flags.iter().rposition(|request| request.id == id));
        if let Some(at) = at {
            if answer == FlagAnswer::Answered(None) && inner.flags[at].roots_object {
                inner.roots_pending = false;
            }
            inner.flags[at].answer = Some(answer);
        }
    }

    fn claim_refusal(&self, flags: &Map<String, Value>) -> Option<String> {
        let roots_pending = {
            let inner = self.lock();
            if inner.flags.iter().any(|request| request.answer.is_none()) {
                return Some("an earlier apply_flag_settings is still unanswered; claim again once it is answered".to_string());
            }
            let last = inner.flags.iter().rev().find_map(|request| match &request.answer {
                Some(FlagAnswer::Answered(refusal)) => Some(refusal.clone()),
                _ => None,
            });
            if let Some(Some(refusal)) = last {
                return Some(refusal);
            }
            inner.roots_pending
        };
        flag_key_refusal(flags, roots_pending)
    }

    pub(crate) fn roots_pending(&self) -> bool {
        self.lock().roots_pending
    }

    pub fn holds(&self, id: &str) -> bool {
        self.lock().held_plugins.iter().any(|held| held.eq_ignore_ascii_case(id))
    }

    pub fn release_held_plugins(&self) {
        let mut inner = self.lock();
        inner.held_plugins.clear();
        inner.held_required = false;
    }

    #[cfg(test)]
    pub(crate) fn hold_for_test(&self, id: &str) {
        self.lock().held_plugins.insert(id.to_string());
    }

    #[cfg(test)]
    pub(crate) fn unhold_for_test(&self, id: &str) {
        self.lock().held_plugins.remove(id);
    }

    fn holds_managed_plugin(&self, managed: impl FnOnce() -> (bool, Vec<String>)) -> bool {
        let held: Vec<String> = {
            let inner = self.lock();
            if inner.held_required {
                return true;
            }
            inner.held_plugins.iter().cloned().collect()
        };
        if held.is_empty() {
            return false;
        }
        let (load_failed, named) = managed();
        load_failed || held.iter().any(|held| named.iter().any(|name| name.eq_ignore_ascii_case(held)))
    }

    fn changed_start_file(&self) -> Option<(PathBuf, bool)> {
        let inner = self.lock();
        inner.start_files.iter().find_map(|(path, then)| {
            let now = read_start_file(path);
            (now != *then).then(|| (path.clone(), *then == StartFile::Unreadable && now == StartFile::Unreadable))
        })
    }
}

pub static SPARE: LazyLock<Spare> = LazyLock::new(Spare::new);

pub fn settings_flag_blocks_file_reads(raw: Option<&str>) -> bool {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else { return false };
    let text = if raw.starts_with('{') { raw.to_string() } else { std::fs::read_to_string(raw).unwrap_or_default() };
    if !text.contains("blockFileToolReadsOutsideWorkingDirectories") && !text.contains("\\u") {
        return false;
    }
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|value| value.pointer("/permissions/blockFileToolReadsOutsideWorkingDirectories").cloned())
        == Some(Value::Bool(true))
}

fn read_start_file(path: &Path) -> StartFile {
    match std::fs::read(path) {
        Ok(bytes) => StartFile::Read(Sha256::digest(&bytes).into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => StartFile::Absent,
        Err(_) => StartFile::Unreadable,
    }
}

fn settings_files(dir: &Path) -> Vec<(&'static str, PathBuf)> {
    vec![
        ("settings.json", dir.join(".claude").join("settings.json")),
        ("settings.local.json", dir.join(".claude").join("settings.local.json")),
    ]
}

fn settings_object(path: &Path) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn set_string(settings: &Map<String, Value>, key: &str) -> bool {
    settings.get(key).and_then(Value::as_str).is_some_and(|text| !text.is_empty())
}

fn startup_keys(settings: &Map<String, Value>) -> Vec<&'static str> {
    let mut keys = Vec::new();
    if settings.get("env").and_then(Value::as_object).is_some_and(|env| !env.is_empty()) {
        keys.push("env");
    }
    if set_string(settings, "model") {
        keys.push("model");
    }
    if settings.get("fallbackModel").and_then(Value::as_array).is_some_and(|models| !models.is_empty()) {
        keys.push("fallbackModel");
    }
    if settings.get("permissions").and_then(Value::as_object).and_then(|permissions| permissions.get("defaultMode")).is_some_and(Value::is_string) {
        keys.push("permissions.defaultMode");
    }
    keys
}

fn shown(text: &str) -> String {
    let mut buf = [0u8; 4];
    text.chars()
        .take(4096)
        .filter(|ch| !crate::tools::path_display::holds_hidden(ch.encode_utf8(&mut buf)))
        .take(1024)
        .collect()
}

fn expand_home(raw: &str) -> PathBuf {
    let home = || crate::platform::home_dir().unwrap_or_default();
    if raw == "~" {
        home()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(raw)
    }
}

fn network_path(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with("//") || text.starts_with("\\\\")
}

fn received(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn schema_issue(request: &Request) -> Option<(String, String)> {
    let expected = |path: String, kind: &str, value: Option<&Value>| {
        Some((path, format!("Invalid input: expected {kind}, received {}", value.map_or("undefined", received))))
    };
    let string = |key: &str, required: bool| match request.get(key) {
        None if !required => None,
        Some(Value::String(_)) => None,
        other => expected(key.to_string(), "string", other),
    };
    let strings = |key: &str| match request.get(key) {
        None => None,
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .find(|(_, item)| !item.is_string())
            .and_then(|(index, item)| expected(format!("{key}.{index}"), "string", Some(item))),
        other => expected(key.to_string(), "array", other),
    };
    string("cwd", true)
        .or_else(|| match request.get("env") {
            None => None,
            Some(Value::Object(env)) => env
                .iter()
                .find(|(_, value)| !value.is_string())
                .and_then(|(key, value)| expected(format!("env.{key}"), "string", Some(value))),
            other => expected("env".into(), "record", other),
        })
        .or_else(|| strings("additional_directories"))
        .or_else(|| string("permission_mode", false))
        .or_else(|| strings("system_prompt"))
        .or_else(|| string("append_system_prompt", false))
        .or_else(|| match request.get("agents") {
            None | Some(Value::Object(_)) => None,
            other => expected("agents".into(), "record", other),
        })
        .or_else(|| string("title", false))
        .or_else(|| strings("sdk_mcp_servers"))
        .or_else(|| match request.get("include_initialize") {
            None | Some(Value::Bool(_)) => None,
            other => expected("include_initialize".into(), "boolean", other),
        })
        .or_else(|| match request.get("workspace_trust") {
            None => None,
            Some(Value::Object(trust)) => match trust.get("accepted") {
                Some(Value::Bool(_)) => None,
                other => expected("workspace_trust.accepted".into(), "boolean", other),
            }
            .or_else(|| match trust.get("directory") {
                Some(Value::String(_)) => None,
                other => expected("workspace_trust.directory".into(), "string", other),
            }),
            other => expected("workspace_trust".into(), "object", other),
        })
}

fn reserved_server_name(name: &str) -> bool {
    matches!(
        name,
        "__proto__" | "constructor" | "__defineGetter__" | "__defineSetter__" | "__lookupGetter__" | "__lookupSetter__"
            | "hasOwnProperty" | "isPrototypeOf" | "propertyIsEnumerable" | "toLocaleString" | "toString" | "valueOf"
    )
}

type Refusal = (String, Option<&'static str>);

fn refuse(message: impl Into<String>) -> Refusal {
    (message.into(), None)
}

fn refuse_coded(message: impl Into<String>, code: &'static str) -> Refusal {
    (message.into(), Some(code))
}

const COLD: &str = "project_settings_not_claimable";
const HELD_MANAGED_PLUGIN: &str = "project_settings_not_claimable: this spare held back a plugin that managed settings name, or that is marked as the organization's, while it waited, so its hooks may not have been in force; start this session cold";

fn claimed_folder_refusal(dir: &Path, host: &dyn ClaimHost, mode_supplied: bool, modes: &BTreeSet<String>) -> Option<String> {
    for (label, path) in settings_files(dir) {
        let settings = settings_object(&path);
        let refuse = |what: &str| {
            Some(format!(
                "project_settings_not_claimable: {label} in the claimed directory sets {what}, which a cold start applies during start-up and a claim cannot; start this session cold"
            ))
        };
        let keys = startup_keys(&settings);
        if keys.contains(&"env") {
            return refuse("env");
        }
        if set_string(&settings, "agent") {
            return refuse("agent");
        }
        if host.env_on("CLAUDE_CODE_ENABLE_PROXY_AUTH_HELPER") && set_string(&settings, "proxyAuthHelper") {
            return refuse("proxyAuthHelper");
        }
        if !host.bare() && set_string(&settings, "apiKeyHelper") {
            return refuse("apiKeyHelper");
        }
        if set_string(&settings, "otelHeadersHelper") {
            return refuse("otelHeadersHelper");
        }
        if !host.first_party() && !host.bare() && ["awsAuthRefresh", "awsCredentialExport", "gcpAuthRefresh"].iter().any(|key| set_string(&settings, key)) {
            return refuse("a credential command for the cloud provider");
        }
        for key in &keys {
            if matches!(*key, "model" | "fallbackModel") {
                return refuse(*key);
            }
            if *key == "permissions.defaultMode" && !mode_supplied {
                return refuse("permissions.defaultMode (no permission mode was given: neither --permission-mode on the spare nor permission_mode in the claim)");
            }
        }
        let permissions = settings.get("permissions").and_then(Value::as_object);
        let disables = |map: Option<&Map<String, Value>>, key: &str| map.and_then(|map| map.get(key)).and_then(Value::as_str) == Some("disable");
        if disables(permissions, "disableBypassPermissionsMode") && modes.contains("bypassPermissions") {
            return refuse("permissions.disableBypassPermissionsMode while the session would run in, or could return to, bypassPermissions mode");
        }
        if (disables(permissions, "disableAutoMode") || disables(Some(&settings), "disableAutoMode")) && modes.contains("auto") {
            return refuse("disableAutoMode while the session would run in, or could return to, auto mode");
        }
    }
    None
}

fn parking_folder_keys(dir: &Path) -> Vec<(&'static str, &'static str)> {
    let home = crate::platform::home_dir();
    let mut found = Vec::new();
    for (label, path) in settings_files(dir) {
        // The home folder's settings.json is the person's own settings.
        if label == "settings.json" && home.as_deref() == Some(dir) {
            continue;
        }
        for key in startup_keys(&settings_object(&path)) {
            found.push((label, key));
        }
    }
    found
}

fn parking_folder_set(dir: &Path, key: &str) -> bool {
    settings_files(dir).iter().any(|(_, path)| set_string(&settings_object(path), key))
}

#[derive(Clone, Debug, Default)]
pub struct PromptOptions {
    pub system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    pub title: Option<String>,
    pub agents: Option<Map<String, Value>>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait ClaimHost: Send + Sync {
    fn is_busy(&self) -> bool;
    fn is_fresh_session(&self) -> BoxFuture<'_, bool>;
    fn env(&self, key: &str) -> Option<String>;
    fn set_env(&self, key: &str, value: Option<&str>);
    fn env_on(&self, key: &str) -> bool {
        self.env(key).is_some_and(|value| !matches!(value.trim().to_ascii_lowercase().as_str(), "" | "0" | "false" | "no" | "off"))
    }
    fn first_party(&self) -> bool {
        !["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY", "CLAUDE_CODE_USE_ANTHROPIC_AWS"]
            .iter()
            .any(|key| self.env_on(key))
    }
    fn scrub(&self) -> bool;
    fn windows_sandbox(&self) -> bool;
    fn launcher_started(&self) -> bool {
        self.env_on("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") && self.env("CLAUDE_CODE_HOST_AUTH_ENV_VAR").is_some_and(|name| !name.is_empty())
    }
    fn bare(&self) -> bool;
    fn parked_cwd(&self) -> PathBuf;
    fn permission_modes(&self) -> (String, Option<String>);
    fn check_permission_mode(&self, mode: &str) -> Option<String>;
    fn relocate(&self, cwd: &Path, additional: &[PathBuf]) -> BoxFuture<'_, Result<(), String>>;
    fn start_deferred_mcp_servers(&self, cwd: &Path) -> BoxFuture<'_, ()>;
    fn apply_permission_mode(&self, mode: &str) -> Option<String>;
    fn apply_workspace_trust(&self, trust: &Value, cwd: &Path) -> Option<bool>;
    fn apply_prompt_options(&self, options: PromptOptions, cwd: &Path) -> BoxFuture<'_, ()>;
    fn set_sdk_mcp_servers(&self, names: &[String]);
    fn sdk_mcp_settled(&self) -> BoxFuture<'_, bool>;
    fn start_session_start_hooks(&self, cwd: &Path) -> BoxFuture<'_, ()>;
    fn build_initialize_payload(&self, trust: Option<bool>) -> BoxFuture<'_, Result<Value, String>>;
    fn session_id(&self) -> String;
    fn flag_layer(&self) -> Map<String, Value>;
    fn managed_plugins(&self) -> (bool, Vec<String>);
    fn config_root_pinned(&self) -> bool {
        crate::config::project_config_root().is_some()
    }
}

pub async fn claim(spare: &Spare, host: &dyn ClaimHost, request: &Request) -> Result<Value, ControlError> {
    let request = request.clone();
    match validate(spare, host, &request).await {
        Err((message, code)) => Err(match code {
            Some(code) => ControlError::coded(message, code),
            None => ControlError::new(message),
        }),
        Ok(checked) => match commit(spare, host, &request, checked).await {
            Ok(response) => Ok(response),
            Err(error) => {
                let detail = shown(&error);
                crate::skills::debug_log_at("ERROR", &format!("claim_session: {error}"));
                if spare.state() == ClaimState::Claiming {
                    spare.settle_failed();
                    Err(ControlError::new(format!("claim_failed: {detail} \u{2014} discard this spare")))
                } else {
                    Err(ControlError::new(format!("rejected: {detail} \u{2014} the spare is still parked")))
                }
            }
        },
    }
}

struct Checked {
    cwd: PathBuf,
    additional: Vec<PathBuf>,
    env: Vec<(String, String)>,
}

async fn validate(spare: &Spare, host: &dyn ClaimHost, request: &Request) -> Result<Checked, Refusal> {
    if !spare.parked() {
        return Err(refuse(NOT_A_SPARE));
    }
    if let Some(refusal) = spare.claim_refusal(&host.flag_layer()) {
        return Err(refuse(format!("settings_not_applied: {refusal} \u{2014} nothing was claimed; start the session with query()")));
    }
    if host.is_busy() {
        return Err(refuse("busy: a turn is in progress"));
    }
    if !host.is_fresh_session().await {
        return Err(refuse("turn_started: the spare already ran a turn and cannot be claimed"));
    }
    if host.scrub() {
        return Err(refuse("scrub_mode: a spare cannot be claimed while CLAUDE_CODE_SUBPROCESS_ENV_SCRUB is on \u{2014} its sandbox paths are pinned to the launch directory"));
    }
    if host.windows_sandbox() {
        return Err(refuse(format!("windows_sandbox: {WINDOWS_SANDBOX}")));
    }
    if let Some((path, message)) = schema_issue(request) {
        let path = if path.is_empty() { "(root)".to_string() } else { path };
        return Err(refuse(format!("invalid_request: {} \u{2014} {}", shown(&path), shown(&message))));
    }
    let env: Vec<(String, String)> = request
        .get("env")
        .and_then(Value::as_object)
        .map(|env| env.iter().map(|(key, value)| (key.clone(), value.as_str().unwrap_or_default().to_string())).collect())
        .unwrap_or_default();
    if let Some((key, _)) = env.iter().find(|(key, _)| !CLAIMABLE_ENV.contains(&key.as_str())) {
        return Err(refuse(format!("env_key_not_claimable: {} is read during start-up; pass it in the spare's spawn env instead", shown(key))));
    }
    if env.iter().any(|(key, _)| key == "CLAUDE_CODE_OAUTH_TOKEN") && host.launcher_started() {
        return Err(refuse("env_key_not_claimable: CLAUDE_CODE_OAUTH_TOKEN in a process an organization's launcher started; such a process takes the sign-in only by asking its host at start-up (oauth_token_refresh)"));
    }
    if let Some(name) = request.get("sdk_mcp_servers").and_then(Value::as_array).and_then(|names| names.iter().filter_map(Value::as_str).find(|name| reserved_server_name(name))) {
        return Err(refuse(format!("invalid_request: sdk_mcp_servers \u{2014} \"{name}\" is a reserved MCP server name and was not loaded")));
    }
    let raw = request.get("cwd").and_then(Value::as_str).unwrap_or_default();
    if raw.trim().is_empty() {
        return Err(refuse("invalid_request: cwd \u{2014} must be a non-empty string"));
    }
    let expanded = expand_home(raw);
    if network_path(raw) || network_path(&expanded.to_string_lossy()) {
        return Err(refuse("unsafe_path: the claim cwd is a network path or an obfuscated spelling"));
    }
    if !expanded.is_absolute() {
        return Err(refuse("invalid_request: cwd \u{2014} must be an absolute path (or ~/\u{2026})"));
    }
    match std::fs::metadata(&expanded) {
        Ok(metadata) if !metadata.is_dir() => return Err(refuse("cwd_not_a_directory: the claim cwd is not a directory")),
        Ok(_) => {}
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                crate::skills::debug_log_at("ERROR", &format!("claim_session: unexpected stat errno for the claim cwd: {error}"));
            }
            return Err(refuse("cwd_not_found: the claim cwd does not exist or is not accessible"));
        }
    }
    let cwd = crate::platform::canonicalize(&expanded).unwrap_or(expanded);
    if network_path(&cwd.to_string_lossy()) {
        return Err(refuse("unsafe_path: the claim cwd resolved to a network path or an obfuscated spelling"));
    }
    let mut additional = Vec::new();
    for raw in request.get("additional_directories").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        let expanded = expand_home(raw);
        let dir = if expanded.is_absolute() { expanded } else { cwd.join(expanded) };
        if network_path(raw) || network_path(&dir.to_string_lossy()) {
            return Err(refuse("unsafe_path: an additional directory is a network path or an obfuscated spelling"));
        }
        match std::fs::metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => additional.push(dir),
            Ok(_) => crate::skills::debug_log_at("WARN", &format!("claim_session: additional directory {} is not a directory \u{2014} skipped", dir.display())),
            Err(_) => {}
        }
    }
    let requested_mode = request.get("permission_mode").and_then(Value::as_str);
    let (current, pre_plan) = host.permission_modes();
    let modes: BTreeSet<String> = [Some(requested_mode.map(str::to_string).unwrap_or_else(|| current.clone())), Some(current), pre_plan].into_iter().flatten().collect();
    let mode_supplied = spare.lock().mode_supplied || requested_mode.is_some();
    if let Some(refusal) = claimed_folder_refusal(&cwd, host, mode_supplied, &modes) {
        return Err(refuse_coded(refusal, COLD));
    }
    let held_agent = spare.lock().held_agent.clone();
    if let Some(agent) = held_agent {
        let named = if crate::tools::path_display::holds_hidden(&agent) { String::new() } else { format!(" ({})", shown(&agent)) };
        return Err(refuse_coded(
            format!("project_settings_not_claimable: the settings name a main agent{named} that this spare could not seat by that name while parked (a plugin or skills folder it holds until claimed may supply it); start this session cold"),
            COLD,
        ));
    }
    if spare.holds_managed_plugin(|| host.managed_plugins()) {
        return Err(refuse_coded(HELD_MANAGED_PLUGIN, COLD));
    }
    if let Some(mode) = requested_mode {
        if let Some(why) = host.check_permission_mode(mode) {
            return Err(refuse(format!("permission_mode_not_claimable: {why}")));
        }
    }
    let parked = host.parked_cwd();
    if host.env_on("CLAUDE_CODE_ENABLE_PROXY_AUTH_HELPER") && parking_folder_set(&parked, "proxyAuthHelper") {
        return Err(refuse_coded(
            "proxy_auth_helper_not_claimable: the proxy credential comes from a helper that the project names, which a parked process does not run; start this session cold",
            "proxy_auth_helper_not_claimable",
        ));
    }
    if !host.bare() && parking_folder_set(&parked, "apiKeyHelper") {
        return Err(refuse_coded(
            "api_key_helper_not_claimable: the API key comes from a helper that the project names, which a parked process does not run; start this session cold",
            "api_key_helper_not_claimable",
        ));
    }
    let (keeps_project_memory, from_project_tier) = {
        let inner = spare.lock();
        (inner.agent_keeps_project_memory, inner.agent_from_project_tier)
    };
    let pinned = host.config_root_pinned();
    if keeps_project_memory && (pinned || cwd != parked) {
        return Err(refuse_coded(
            "project_settings_not_claimable: the main agent keeps project-scoped memory, which a parked process placed where it was parked; start this session cold",
            COLD,
        ));
    }
    if from_project_tier && !pinned && cwd != parked {
        return Err(refuse_coded(
            "project_settings_not_claimable: the main agent was chosen by the project settings or a .claude/agents folder of the directory this process was parked in (or of an added directory), not by the directory being claimed; start this session cold",
            COLD,
        ));
    }
    let changed = spare.changed_start_file();
    let parking_keys = if pinned { Vec::new() } else { parking_folder_keys(&parked) };
    if let Some((file, key)) = parking_keys.into_iter().find(|(_, key)| *key != "permissions.defaultMode" || !mode_supplied) {
        let hint = if key == "permissions.defaultMode" {
            " (no permission mode was given: neither --permission-mode on the spare nor permission_mode in the claim)"
        } else {
            ""
        };
        return Err(refuse_coded(
            format!("project_settings_not_claimable: {file} in the folder where this process was parked sets {key}, which only a fresh start applies{hint}; start this session cold"),
            COLD,
        ));
    }
    if let Some((path, unreadable_still)) = changed {
        let text = path.display().to_string();
        let named = if crate::tools::path_display::holds_hidden(&text) { "a settings or agent file of the project".to_string() } else { text };
        return Err(if unreadable_still {
            refuse_coded(format!("project_settings_not_claimable: {named} cannot be read as a settings or agent file; start this session cold"), COLD)
        } else {
            refuse(format!("start_file_changed: {named} differs from what this process read at start-up; start this session cold"))
        });
    }
    if !host.first_party() && ["awsAuthRefresh", "awsCredentialExport", "gcpAuthRefresh"].iter().any(|key| parking_folder_set(&parked, key)) {
        return Err(refuse_coded(
            "provider_credentials_not_claimable: the project names a credential command for the cloud provider, which a parked process does not run; start this session cold",
            "provider_credentials_not_claimable",
        ));
    }
    if spare.holds_managed_plugin(|| host.managed_plugins()) {
        return Err(refuse_coded(HELD_MANAGED_PLUGIN, COLD));
    }
    Ok(Checked { cwd, additional, env })
}

async fn commit(spare: &Spare, host: &dyn ClaimHost, request: &Request, checked: Checked) -> Result<Value, String> {
    let parked_ms = spare.begin_claim();
    let settled = host.sdk_mcp_settled().await;
    let before: Vec<(String, Option<String>)> = checked.env.iter().map(|(key, _)| (key.clone(), host.env(key))).collect();
    let applied = async {
        for (key, value) in &checked.env {
            host.set_env(key, Some(value));
        }
        host.relocate(&checked.cwd, &checked.additional).await?;
        spare.mark_relocated();
        if host.windows_sandbox() {
            return Err(WINDOWS_SANDBOX.to_string());
        }
        host.start_deferred_mcp_servers(&checked.cwd).await;
        if let Some(mode) = request.get("permission_mode").and_then(Value::as_str) {
            if let Some(why) = host.apply_permission_mode(mode) {
                return Err(format!("permission mode not applied after relocation: {why}"));
            }
        }
        let trust = request.get("workspace_trust").and_then(|trust| host.apply_workspace_trust(trust, &checked.cwd));
        let options = PromptOptions {
            system_prompt: request.get("system_prompt").and_then(Value::as_array).map(|parts| {
                parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n\n")
            }),
            append_system_prompt: request.get("append_system_prompt").and_then(Value::as_str).map(str::to_string),
            title: request.get("title").and_then(Value::as_str).map(str::trim).filter(|title| !title.is_empty()).map(str::to_string),
            agents: request.get("agents").and_then(Value::as_object).cloned(),
        };
        host.apply_prompt_options(options, &checked.cwd).await;
        if let Some(names) = request.get("sdk_mcp_servers").and_then(Value::as_array) {
            let names: Vec<String> = names.iter().filter_map(Value::as_str).map(str::to_string).collect();
            host.set_sdk_mcp_servers(&names);
        }
        host.start_session_start_hooks(&checked.cwd).await;
        Ok(trust)
    }
    .await;
    let trust = match applied {
        Ok(trust) => trust,
        Err(error) => {
            for (key, value) in &before {
                host.set_env(key, value.as_deref());
            }
            return Err(error);
        }
    };
    spare.settle_claimed();
    let initialize = if request.get("include_initialize") == Some(&Value::Bool(true)) {
        match host.build_initialize_payload(trust).await {
            Ok(payload) => Some(payload),
            Err(error) => {
                crate::skills::debug_log_at("ERROR", &format!("claim_session: building the initialize payload failed (continuing without it): {error}"));
                None
            }
        }
    } else {
        None
    };
    let mut response = Map::new();
    response.insert("status".into(), json!("ok"));
    let shown_cwd = checked.cwd.display().to_string();
    if !crate::tools::path_display::holds_hidden(&shown_cwd) {
        response.insert("cwd".into(), json!(shown_cwd));
    }
    response.insert("session_id".into(), json!(host.session_id()));
    if let Some(ms) = parked_ms {
        response.insert("parked_ms".into(), json!(ms));
    }
    response.insert("sdk_mcp_settled".into(), json!(settled));
    if let Some(initialize) = initialize {
        response.insert("initialize".into(), initialize);
    }
    if let Some(recorded) = trust {
        response.insert("workspace_trust_recorded".into(), json!(recorded));
    }
    Ok(Value::Object(response))
}

const MODE_NAMES: &str = "Cannot set permission mode: must be one of acceptEdits, auto, bypassPermissions, default, dontAsk, plan";

fn wire_mode(name: &str, interactive: bool) -> Option<crate::permissions::Mode> {
    use crate::permissions::Mode;
    Some(match name {
        "acceptEdits" => Mode::AcceptEdits,
        "auto" => Mode::Auto,
        "bypassPermissions" => Mode::BypassPermissions,
        "default" if interactive => Mode::Manual,
        "default" => Mode::Default,
        "dontAsk" => Mode::DontAsk,
        "plan" => Mode::Plan,
        _ => return None,
    })
}

struct LiveSession {
    ctx: crate::sdk_control::Ctx,
}

impl LiveSession {
    fn rt(&self) -> &crate::tools::Runtime {
        &self.ctx.rt
    }

    async fn render_system(&self, cwd: &Path) {
        let cwd = cwd.to_path_buf();
        let _ = self
            .ctx
            .session
            .with_loop(move |state| {
                state.opts.system = crate::sdk_control::initialize::render_system(&cwd, state.rt, &state.opts.model);
            })
            .await;
    }
}

impl ClaimHost for LiveSession {
    fn is_busy(&self) -> bool {
        self.ctx.session.turn_running() || !self.rt().inbound.lock().unwrap_or_else(|error| error.into_inner()).is_empty()
    }

    fn is_fresh_session(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.ctx.session.with_loop(|state| state.messages.is_empty()).await.unwrap_or(false) })
    }

    fn env(&self, key: &str) -> Option<String> {
        crate::runtime_env::var(key).ok()
    }

    fn set_env(&self, key: &str, value: Option<&str>) {
        match value {
            Some(value) => crate::runtime_env::set_var(key, value),
            None => crate::runtime_env::remove_var(key),
        }
    }

    fn scrub(&self) -> bool {
        crate::env_registry::env_tri_in(&|name| crate::runtime_env::var(name).ok(), "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB") == Some(true)
    }

    fn windows_sandbox(&self) -> bool {
        cfg!(windows)
            && crate::config::settings_sources().iter().rev().find_map(|(_, source)| source.pointer("/sandbox/enabled")).and_then(Value::as_bool)
                == Some(true)
    }

    fn bare(&self) -> bool {
        self.rt().bare
    }

    fn parked_cwd(&self) -> PathBuf {
        self.rt().cwd()
    }

    fn permission_modes(&self) -> (String, Option<String>) {
        let policy = self.rt().policy.lock().unwrap_or_else(|error| error.into_inner());
        (policy.mode.as_str().to_string(), policy.plan_return.map(|mode| mode.as_str().to_string()))
    }

    fn check_permission_mode(&self, mode: &str) -> Option<String> {
        let Some(next) = wire_mode(mode, self.rt().interactive) else { return Some(MODE_NAMES.to_string()) };
        match next {
            crate::permissions::Mode::BypassPermissions => {
                let available = self.rt().policy.lock().unwrap_or_else(|error| error.into_inner()).bypass_available;
                crate::sdk_control::session::bypass_refusal(available).map(|(error, _)| error.to_string())
            }
            crate::permissions::Mode::Auto => {
                let model = self.rt().model.lock().unwrap_or_else(|error| error.into_inner()).clone();
                crate::tui::auto_gate::closed_reason(&model).map(|reason| format!("Cannot set permission mode to auto: {reason}"))
            }
            _ => None,
        }
    }

    fn relocate(&self, cwd: &Path, additional: &[PathBuf]) -> BoxFuture<'_, Result<(), String>> {
        let (cwd, additional) = (cwd.to_path_buf(), additional.to_vec());
        Box::pin(async move {
            let rt = self.rt();
            std::env::set_current_dir(&cwd).map_err(|error| format!("could not enter {}: {error}", cwd.display()))?;
            rt.set_cwd(cwd.clone());
            rt.hooks.set_cwd(cwd.clone());
            {
                let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
                policy.cwd = cwd.clone();
                policy.root = cwd.clone();
                for dir in additional {
                    if !policy.additional_dirs.contains(&dir) {
                        policy.additional_dirs.push(dir);
                    }
                }
            }
            let branch = crate::config::git_branch(&cwd).unwrap_or_else(|| "HEAD".to_string());
            if let Ok(mut guard) = rt.session.lock() {
                if let Some(session) = guard.as_mut() {
                    session.set_location(cwd.clone(), branch);
                }
            }
            // The claimed folder's settings apply as a cold start's would.
            crate::config::reload_settings();
            self.render_system(&cwd).await;
            Ok(())
        })
    }

    fn start_deferred_mcp_servers(&self, cwd: &Path) -> BoxFuture<'_, ()> {
        let cwd = cwd.to_path_buf();
        Box::pin(async move {
            let servers = crate::mcp::load_servers(&cwd, &[]);
            let held: Vec<_> = servers
                .into_iter()
                .filter(|(name, _)| held_scope(crate::mcp::find_scope(&cwd, name)) && crate::mcp::status_of(name).is_none())
                .collect();
            let mounts = held.into_iter().map(|(name, config)| async move {
                if let Err(error) = crate::mcp::mount_dynamic(&name, config).await {
                    crate::skills::debug_log_at("ERROR", &format!("claim_session: starting the held-back MCP server {name} failed (continuing): {error}"));
                }
            });
            futures_util::future::join_all(mounts).await;
        })
    }

    fn apply_permission_mode(&self, mode: &str) -> Option<String> {
        let rt = self.rt();
        let Some(next) = wire_mode(mode, rt.interactive) else { return Some(MODE_NAMES.to_string()) };
        {
            let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
            if policy.mode.as_str() == next.as_str() {
                return None;
            }
            if next == crate::permissions::Mode::Auto {
                if let Some(reason) = crate::tui::auto_gate::managed_entry_refusal() {
                    return Some(format!("Cannot set permission mode to auto: {reason}"));
                }
            }
            policy.plan_return = (next == crate::permissions::Mode::Plan).then_some(policy.mode);
            policy.mode = next;
            policy.settle_auto_strip();
        }
        if let Ok(mut guard) = rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.set_permission_mode(next.as_str());
            }
        }
        None
    }

    fn apply_workspace_trust(&self, trust: &Value, cwd: &Path) -> Option<bool> {
        if trust.get("accepted").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let refuse = |why: &str| {
            crate::skills::debug_log_at("WARN", &format!("workspace_trust recorded nothing ({why})"));
            Some(false)
        };
        let directory = trust.get("directory").and_then(Value::as_str).filter(|dir| crate::platform::is_absolute(dir))?;
        if crate::tools::path_display::holds_hidden(directory) || crate::tools::path_display::holds_hidden(&cwd.to_string_lossy()) {
            return refuse("screened");
        }
        let named = match crate::platform::canonicalize(Path::new(directory)) {
            Ok(resolved) if resolved.is_dir() => resolved,
            _ => return refuse("not_a_directory"),
        };
        let key = crate::config::project_config_key(cwd);
        if crate::config::project_config_key(&named) != key {
            return refuse("other_key");
        }
        if crate::platform::home_dir().is_some_and(|home| Path::new(&key) == home) {
            return refuse("home_directory");
        }
        crate::config::trust_project(cwd);
        Some(crate::config::project_trusted(cwd))
    }

    fn apply_prompt_options(&self, options: PromptOptions, cwd: &Path) -> BoxFuture<'_, ()> {
        let cwd = cwd.to_path_buf();
        Box::pin(async move {
            if options.system_prompt.is_some() || options.append_system_prompt.is_some() {
                crate::sdk_control::initialize::set_claimed_prompt(options.system_prompt, options.append_system_prompt);
            }
            if let Some(title) = options.title {
                if let Ok(mut guard) = self.rt().session.lock() {
                    if let Some(session) = guard.as_mut() {
                        session.set_custom_title(&title);
                    }
                }
            }
            if let Some(agents) = options.agents {
                let mut defs = Vec::new();
                for (name, definition) in agents {
                    match crate::agents::parse_cli_definitions(&[json!({ name.clone(): definition }).to_string()]) {
                        Ok(parsed) => defs.extend(parsed),
                        Err(error) => crate::skills::debug_log_at("WARN", &format!("claim_session: ignoring agent '{name}': {error}")),
                    }
                }
                if !defs.is_empty() {
                    crate::agents::add_init_definitions(defs);
                    crate::listing_watch::invalidate();
                }
            }
            self.render_system(&cwd).await;
        })
    }

    fn set_sdk_mcp_servers(&self, names: &[String]) {
        crate::sdk_control::mcp::register_sdk_servers(names, None);
    }

    fn sdk_mcp_settled(&self) -> BoxFuture<'_, bool> {
        Box::pin(crate::sdk_control::mcp::settled(std::time::Duration::ZERO))
    }

    fn start_session_start_hooks(&self, cwd: &Path) -> BoxFuture<'_, ()> {
        let cwd = cwd.to_path_buf();
        Box::pin(async move {
            let session_id = self.session_id();
            crate::run_session_start(&self.rt().hooks, &session_id, &cwd, true).await;
            if let Some(text) = crate::hook_fields::take_initial_user_message() {
                crate::sdk_control::reader::enqueue_remote(self.rt(), crate::transcript::InputContent::Text(text), None, true);
            }
        })
    }

    fn build_initialize_payload(&self, trust: Option<bool>) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            let Some(&(handler, _)) = crate::sdk_control::registry().get("initialize") else {
                return Err("initialize is not served".to_string());
            };
            let mut request = Request::new();
            request.insert("subtype".into(), json!("initialize"));
            let reply = handler(self.ctx.clone(), request).await.map_err(|error| error.message)?;
            let mut payload = reply.response.unwrap_or_else(|| json!({}));
            if let (Some(recorded), Some(map)) = (trust, payload.as_object_mut()) {
                map.insert("workspace_trust_recorded".into(), json!(recorded));
            }
            Ok(payload)
        })
    }

    fn session_id(&self) -> String {
        self.rt().current_conversation_id().unwrap_or_default()
    }

    fn flag_layer(&self) -> Map<String, Value> {
        crate::sdk_control::session::flag_layer()
    }

    fn managed_plugins(&self) -> (bool, Vec<String>) {
        managed_plugins()
    }
}

pub fn held_scope(scope: Option<&str>) -> bool {
    matches!(scope, Some("project" | "local"))
}

const CHECKED_FLAG_KEYS: [&str; 9] = [
    "allowManagedMcpServersOnly", "allowedMcpServers", "deniedMcpServers", "disabledMcpjsonServers", "enabledMcpjsonServers",
    "enableAllProjectMcpServers", "disableClaudeAiConnectors", "managedMcpServers", "enabledPlugins",
];

fn flag_key_refusal(flags: &Map<String, Value>, roots_pending: bool) -> Option<String> {
    let read = |layer: &Map<String, Value>| crate::managed_settings::read_settings_file("flagSettings", &Value::Object(layer.clone()).to_string());
    let mut flags = flags.clone();
    for key in ["enabledMcpjsonServers", "disabledMcpjsonServers"] {
        if let Some(Value::String(name)) = flags.get(key) {
            if !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-') {
                let list = json!([name]);
                flags.insert(key.to_string(), list);
            }
        }
    }
    let flags = &flags;
    let mut whole: Option<bool> = None;
    let mut layer_invalid = || *whole.get_or_insert_with(|| read(flags).doc.is_none());
    for key in CHECKED_FLAG_KEYS {
        let Some(value) = flags.get(key) else { continue };
        let mut alone = Map::new();
        alone.insert(key.to_string(), value.clone());
        if layer_invalid() || read(&alone).doc.is_none() {
            return Some(format!("the flag settings' {key} would not be in force, because it or another key is invalid"));
        }
    }
    if roots_pending {
        return Some("the flag settings' additionalDirectoryConfigRoots would not be in force: a request that carried it was not accepted, and none carrying an object for it has been accepted since".to_string());
    }
    let roots = flags.get("additionalDirectoryConfigRoots").filter(|roots| !roots.is_null())?;
    if layer_invalid() {
        return Some("the flag settings' additionalDirectoryConfigRoots would not be in force, because another key is invalid".to_string());
    }
    let shaped = roots.as_object().is_some_and(|roots| roots.iter().all(|(dir, root)| crate::platform::is_absolute(dir) && root.is_string()));
    (!shaped).then(|| {
        "the flag settings' additionalDirectoryConfigRoots would not be in force: it must be an object whose keys are absolute paths and whose values are strings".to_string()
    })
}

fn managed_tiers(sources: &[(String, Value)]) -> Vec<Map<String, Value>> {
    let mut tiers = crate::managed_settings::admin_tiers();
    tiers.extend(sources.iter().filter(|(name, _)| name == "policySettings").filter_map(|(_, layer)| layer.as_object().cloned()));
    tiers
}

fn managed_enabled(tiers: &[Map<String, Value>]) -> Vec<String> {
    tiers
        .iter()
        .flat_map(|tier| tier.get("enabledPlugins").and_then(Value::as_object).into_iter().flatten())
        .filter(|(id, on)| id.contains('@') && **on == Value::Bool(true))
        .map(|(id, _)| id.clone())
        .collect()
}

pub fn managed_plugins() -> (bool, Vec<String>) {
    let tiers = managed_tiers(&crate::config::settings_sources());
    let mut named = managed_enabled(&tiers);
    for tier in &tiers {
        for key in ["prependPlugins", "appendPlugins"] {
            named.extend(tier.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
        }
    }
    (crate::managed_settings::load_failed(), named)
}

fn marketplace(id: &str) -> Option<&str> {
    id.rsplit_once('@').map(|(_, marketplace)| marketplace).filter(|marketplace| !marketplace.is_empty())
}

fn source_read(name: &str) -> bool {
    !matches!(name, "userSettings" | "projectSettings" | "localSettings") || crate::config::setting_source_enabled(name)
}

fn enabled_at(sources: &[(String, Value)], tiers: &[&str], extra: Option<&Map<String, Value>>, id: &str) -> bool {
    sources
        .iter()
        .rev()
        .filter(|(name, _)| tiers.contains(&name.as_str()) && source_read(name))
        .filter_map(|(_, layer)| layer.get("enabledPlugins").and_then(Value::as_object))
        .chain(extra)
        .find_map(|plugins| plugins.iter().find(|(key, _)| key.eq_ignore_ascii_case(id)).map(|(_, on)| on))
        .is_some_and(|on| *on == Value::Bool(true) || on.get("enabled") == Some(&Value::Bool(true)))
}

fn within(path: &Path, dir: &Path) -> bool {
    let fold = |path: &Path| crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().to_lowercase();
    let (path, dir) = (fold(path), fold(dir));
    let dir = dir.trim_end_matches(std::path::MAIN_SEPARATOR);
    path == dir || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with(std::path::MAIN_SEPARATOR))
}

fn folder_plugin(cwd: &Path, id: &str, root: &Path, sources: &[(String, Value)]) -> bool {
    if managed_enabled(&managed_tiers(sources)).iter().any(|managed| managed.eq_ignore_ascii_case(id)) {
        return false;
    }
    let marketplace = marketplace(id);
    if marketplace == Some("skills-dir") && within(root, &cwd.join(".claude").join("skills")) {
        return true;
    }
    if marketplace == Some("builtin") {
        return false;
    }
    let dirs = crate::config::add_dir_plugins::launch_dirs();
    if std::iter::once(cwd).chain(dirs.iter().map(PathBuf::as_path)).any(|dir| within(root, dir)) {
        return true;
    }
    if !enabled_at(sources, &["userSettings", "flagSettings", "policySettings"], None, id)
        && (!matches!(marketplace, Some("inline" | "skills-dir" | "synced"))
            || enabled_at(sources, &["projectSettings", "localSettings"], Some(&crate::config::add_dir_plugins::enabled_plugins()), id))
    {
        return true;
    }
    let Some(marketplace) = marketplace else { return false };
    sources
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "projectSettings" | "localSettings") && source_read(name))
        .filter_map(|(_, layer)| layer.get("extraKnownMarketplaces").and_then(Value::as_object).cloned())
        .chain(std::iter::once(crate::config::add_dir_plugins::marketplaces()))
        .any(|declared| declared.keys().any(|name| name.eq_ignore_ascii_case(marketplace)))
}

pub fn holds_plugin(cwd: &Path, id: &str, root: &Path, install: &Value, required: bool) -> bool {
    let parked = {
        let inner = SPARE.lock();
        if inner.held_plugins.iter().any(|held| held.eq_ignore_ascii_case(id)) {
            return true;
        }
        match inner.state {
            ClaimState::Parked => true,
            ClaimState::Failed => false,
            ClaimState::Claiming if !inner.relocated => false,
            _ => return false,
        }
    };
    let sources = crate::config::settings_sources();
    if !parked {
        return marketplace(id) != Some("builtin") && !managed_enabled(&managed_tiers(&sources)).iter().any(|managed| managed.eq_ignore_ascii_case(id));
    }
    if !folder_plugin(cwd, id, root, &sources) {
        return false;
    }
    let synced_required = marketplace(id) == Some("synced") && install.get("installationPreference").and_then(Value::as_str) == Some("required");
    let mut inner = SPARE.lock();
    inner.held_plugins.insert(id.to_string());
    if required || synced_required {
        inner.held_required = true;
    }
    true
}

pub fn note_launch_agent(cwd: &Path, flag: Option<&str>, setting: Option<&str>) {
    if !SPARE.parked() {
        return;
    }
    let mut held = crate::skills::held_plugin_agent(cwd);
    let seated = crate::main_agent::current();
    let mut setting_source = None;
    if let (None, Some(name)) = (flag, setting) {
        setting_source = crate::config::settings_sources().into_iter().rev().find(|(_, layer)| layer.get("agent").is_some()).map(|(source, _)| source);
        if seated.as_ref().map(|agent| agent.agent_type.as_str()) != Some(name) {
            held = Some(name.to_string());
        }
    }
    let mut inner = SPARE.lock();
    if held.is_some() {
        inner.held_agent = held;
    }
    let Some(agent) = seated else { return };
    if agent.memory.is_some_and(|scope| scope != crate::agent_memory::MemoryScope::User) {
        inner.agent_keeps_project_memory = true;
    }
    let project_is_user = cwd.join(".claude").join("settings.json") == crate::config::config_dir().join("settings.json");
    let chosen_session_wide = match setting_source.as_deref() {
        None | Some("userSettings" | "flagSettings" | "policySettings") => true,
        Some("projectSettings") => crate::config::setting_source_enabled("userSettings") && project_is_user,
        Some(_) => false,
    };
    let defined_session_wide = agent.source != crate::agents::AgentSource::Project;
    if !chosen_session_wide || !defined_session_wide {
        inner.agent_from_project_tier = true;
    }
}

pub async fn claim_session(ctx: crate::sdk_control::Ctx, request: Request) -> crate::sdk_control::HandlerResult {
    let host = LiveSession { ctx };
    claim(&SPARE, &host, &request).await.map(crate::sdk_control::Reply::body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct FakeSession {
        busy: AtomicBool,
        ran_turn: AtomicBool,
        fail_relocate: AtomicBool,
        parked: PathBuf,
        env: Mutex<HashMap<String, String>>,
        calls: Mutex<Vec<String>>,
        flags: Mutex<Map<String, Value>>,
        managed: Mutex<(bool, Vec<String>)>,
    }

    impl FakeSession {
        fn at(parked: &Path) -> Self {
            Self { parked: parked.to_path_buf(), ..Self::default() }
        }

        fn note(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ClaimHost for FakeSession {
        fn is_busy(&self) -> bool {
            self.busy.load(Ordering::SeqCst)
        }
        fn is_fresh_session(&self) -> BoxFuture<'_, bool> {
            Box::pin(async move { !self.ran_turn.load(Ordering::SeqCst) })
        }
        fn env(&self, key: &str) -> Option<String> {
            self.env.lock().unwrap().get(key).cloned()
        }
        fn set_env(&self, key: &str, value: Option<&str>) {
            let mut env = self.env.lock().unwrap();
            match value {
                Some(value) => env.insert(key.to_string(), value.to_string()),
                None => env.remove(key),
            };
        }
        fn scrub(&self) -> bool {
            self.env_on("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB")
        }
        fn windows_sandbox(&self) -> bool {
            false
        }
        fn bare(&self) -> bool {
            false
        }
        fn parked_cwd(&self) -> PathBuf {
            self.parked.clone()
        }
        fn permission_modes(&self) -> (String, Option<String>) {
            ("default".into(), None)
        }
        fn check_permission_mode(&self, mode: &str) -> Option<String> {
            (mode == "bypassPermissions").then(|| "Cannot set permission mode to bypassPermissions because the session was not launched with --dangerously-skip-permissions".to_string())
        }
        fn relocate(&self, cwd: &Path, additional: &[PathBuf]) -> BoxFuture<'_, Result<(), String>> {
            let call = format!("relocate {} +{}", cwd.display(), additional.len());
            Box::pin(async move {
                self.note(call);
                if self.fail_relocate.load(Ordering::SeqCst) {
                    return Err("the transcript could not move".to_string());
                }
                Ok(())
            })
        }
        fn start_deferred_mcp_servers(&self, _cwd: &Path) -> BoxFuture<'_, ()> {
            Box::pin(async move { self.note("mcp".into()) })
        }
        fn apply_permission_mode(&self, mode: &str) -> Option<String> {
            self.note(format!("mode {mode}"));
            None
        }
        fn apply_workspace_trust(&self, trust: &Value, _cwd: &Path) -> Option<bool> {
            trust.get("accepted").and_then(Value::as_bool)
        }
        fn apply_prompt_options(&self, options: PromptOptions, _cwd: &Path) -> BoxFuture<'_, ()> {
            Box::pin(async move { self.note(format!("prompt {:?} {:?}", options.system_prompt, options.title)) })
        }
        fn set_sdk_mcp_servers(&self, names: &[String]) {
            self.note(format!("sdk {}", names.join(",")));
        }
        fn sdk_mcp_settled(&self) -> BoxFuture<'_, bool> {
            Box::pin(async { true })
        }
        fn start_session_start_hooks(&self, _cwd: &Path) -> BoxFuture<'_, ()> {
            Box::pin(async move { self.note("hooks".into()) })
        }
        fn build_initialize_payload(&self, trust: Option<bool>) -> BoxFuture<'_, Result<Value, String>> {
            Box::pin(async move { Ok(json!({ "commands": [], "workspace_trust_recorded": trust })) })
        }
        fn session_id(&self) -> String {
            "sess-spare".into()
        }
        fn flag_layer(&self) -> Map<String, Value> {
            self.flags.lock().unwrap().clone()
        }
        fn managed_plugins(&self) -> (bool, Vec<String>) {
            self.managed.lock().unwrap().clone()
        }
        fn config_root_pinned(&self) -> bool {
            false
        }
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("spare-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::platform::canonicalize(&dir).unwrap()
    }

    fn request(value: Value) -> Request {
        let mut map = value.as_object().unwrap().clone();
        map.insert("subtype".into(), json!("claim_session"));
        map
    }

    fn parked_spare(parking: &Path) -> Spare {
        let spare = Spare::new();
        spare.park(false, parking);
        spare
    }

    #[tokio::test]
    async fn a_process_that_never_parked_is_not_a_spare() {
        let parking = folder("never");
        let session = FakeSession::at(&parking);
        let error = claim(&Spare::new(), &session, &request(json!({ "cwd": "/" }))).await.unwrap_err();
        assert_eq!(error.message, NOT_A_SPARE);
        assert!(session.calls().is_empty());
    }

    #[test]
    fn a_parked_spare_takes_only_the_requests_it_admits() {
        let parking = folder("gate");
        let spare = parked_spare(&parking);
        assert_eq!(spare.message_refusal(), Some(MESSAGE_WAITING));
        assert_eq!(spare.gate("1", "set_cwd", &Request::new()).unwrap().message, WAITING);
        assert_eq!(spare.gate("2", "mcp_call", &Request::new()).unwrap().message, WAITING);
        assert_eq!(spare.gate("tags", "get_spend_tags", &Request::new()).unwrap().message, WAITING);
        assert!(spare.gate("3", "initialize", &Request::new()).is_none());
        assert!(spare.gate("4", "get_context_usage", &Request::new()).is_none());
        let draft = request(json!({ "surface": "desktop", "component": "AbovePrompt", "instance_id": "above-prompt-draft" }));
        assert!(spare.gate("5", "ui_render", &draft).is_none());
        assert!(spare.not_a_session() && spare.unclaimed());
        spare.settle_failed();
        assert_eq!(spare.message_refusal(), Some(MESSAGE_FAILED));
        assert_eq!(spare.gate("6", "set_cwd", &Request::new()).unwrap().message, FAILED);
        assert_eq!(spare.gate("7", "ui_render", &draft).unwrap().message, FAILED);
    }

    #[tokio::test]
    async fn a_flag_settings_refused_while_parked_refuses_the_claim() {
        let parking = folder("flags");
        let target = folder("flags-target");
        let session = FakeSession::at(&parking);
        let spare = parked_spare(&parking);
        let only_model = request(json!({ "settings": { "model": "opus" } }));
        assert_eq!(spare.gate("a", "apply_flag_settings", &only_model).unwrap().message, MODEL_OR_AGENT);
        assert!(spare.claim_refusal(&Map::new()).is_none());
        let mixed = request(json!({ "settings": { "model": "opus", "fastMode": true } }));
        assert_eq!(spare.gate("b", "apply_flag_settings", &mixed).unwrap().message, MODEL_OR_AGENT);
        let error = claim(&spare, &session, &request(json!({ "cwd": target.display().to_string() }))).await.unwrap_err();
        assert_eq!(error.message, format!("settings_not_applied: {REFUSED_WHOLE} \u{2014} nothing was claimed; start the session with query()"));
        assert!(spare.gate("c", "apply_flag_settings", &request(json!({ "settings": { "fastMode": true } }))).is_none());
        assert_eq!(spare.claim_refusal(&Map::new()).as_deref(), Some("an earlier apply_flag_settings is still unanswered; claim again once it is answered"));
        spare.flags_answered("c", None);
        assert!(spare.claim_refusal(&Map::new()).is_none());
        assert_eq!(spare.state(), ClaimState::Parked);
    }

    #[tokio::test]
    async fn a_malformed_or_unsafe_claim_leaves_the_spare_parked() {
        let parking = folder("checks");
        let target = folder("checks-target");
        let session = FakeSession::at(&parking);
        let spare = parked_spare(&parking);
        let refusal = |value: Value| {
            let spare = &spare;
            let session = &session;
            async move { claim(spare, session, &request(value)).await.unwrap_err() }
        };
        assert_eq!(refusal(json!({})).await.message, "invalid_request: cwd \u{2014} Invalid input: expected string, received undefined");
        let cwd = target.display().to_string();
        assert_eq!(
            refusal(json!({ "cwd": cwd, "additional_directories": ["/a", 3] })).await.message,
            "invalid_request: additional_directories.1 \u{2014} Invalid input: expected string, received number"
        );
        assert_eq!(
            refusal(json!({ "cwd": cwd, "env": { "ANTHROPIC_BASE_URL": "http://x" } })).await.message,
            "env_key_not_claimable: ANTHROPIC_BASE_URL is read during start-up; pass it in the spare's spawn env instead"
        );
        assert_eq!(
            refusal(json!({ "cwd": cwd, "sdk_mcp_servers": ["toString"] })).await.message,
            "invalid_request: sdk_mcp_servers \u{2014} \"toString\" is a reserved MCP server name and was not loaded"
        );
        assert_eq!(refusal(json!({ "cwd": "  " })).await.message, "invalid_request: cwd \u{2014} must be a non-empty string");
        assert_eq!(refusal(json!({ "cwd": "//fileserver/share" })).await.message, "unsafe_path: the claim cwd is a network path or an obfuscated spelling");
        assert_eq!(refusal(json!({ "cwd": "relative/dir" })).await.message, "invalid_request: cwd \u{2014} must be an absolute path (or ~/\u{2026})");
        assert_eq!(
            refusal(json!({ "cwd": target.join("missing").display().to_string() })).await.message,
            "cwd_not_found: the claim cwd does not exist or is not accessible"
        );
        assert_eq!(
            refusal(json!({ "cwd": cwd, "permission_mode": "bypassPermissions" })).await.message,
            "permission_mode_not_claimable: Cannot set permission mode to bypassPermissions because the session was not launched with --dangerously-skip-permissions"
        );
        session.busy.store(true, Ordering::SeqCst);
        assert_eq!(refusal(json!({ "cwd": cwd })).await.message, "busy: a turn is in progress");
        session.busy.store(false, Ordering::SeqCst);
        session.ran_turn.store(true, Ordering::SeqCst);
        assert_eq!(refusal(json!({ "cwd": cwd })).await.message, "turn_started: the spare already ran a turn and cannot be claimed");
        assert_eq!(spare.state(), ClaimState::Parked);
        assert!(session.calls().is_empty());
    }

    #[tokio::test]
    async fn the_claimed_folders_startup_settings_refuse_the_claim() {
        let parking = folder("cold");
        let target = folder("cold-target");
        std::fs::create_dir_all(target.join(".claude")).unwrap();
        let session = FakeSession::at(&parking);
        let spare = parked_spare(&parking);
        let cwd = target.display().to_string();
        std::fs::write(target.join(".claude/settings.json"), r#"{"model":"opus"}"#).unwrap();
        let error = claim(&spare, &session, &request(json!({ "cwd": cwd }))).await.unwrap_err();
        assert_eq!(error.code.as_deref(), Some("project_settings_not_claimable"));
        assert_eq!(
            error.message,
            "project_settings_not_claimable: settings.json in the claimed directory sets model, which a cold start applies during start-up and a claim cannot; start this session cold"
        );
        std::fs::write(target.join(".claude/settings.json"), r#"{"permissions":{"defaultMode":"plan"}}"#).unwrap();
        let error = claim(&spare, &session, &request(json!({ "cwd": cwd }))).await.unwrap_err();
        assert!(error.message.contains("sets permissions.defaultMode (no permission mode was given"), "{}", error.message);
        let claimed = claim(&spare, &session, &request(json!({ "cwd": cwd, "permission_mode": "acceptEdits" }))).await.unwrap();
        assert_eq!(claimed["status"], "ok");
    }

    #[tokio::test]
    async fn a_parking_folder_settings_file_changed_since_launch_refuses_the_claim() {
        let parking = folder("changed");
        let target = folder("changed-target");
        let session = FakeSession::at(&parking);
        let spare = parked_spare(&parking);
        std::fs::create_dir_all(parking.join(".claude")).unwrap();
        std::fs::write(parking.join(".claude/settings.local.json"), r#"{"permissions":{"allow":["Bash"]}}"#).unwrap();
        let error = claim(&spare, &session, &request(json!({ "cwd": target.display().to_string() }))).await.unwrap_err();
        assert_eq!(
            error.message,
            format!("start_file_changed: {} differs from what this process read at start-up; start this session cold", parking.join(".claude").join("settings.local.json").display())
        );
    }

    #[tokio::test]
    async fn a_claim_binds_the_spare_to_its_session() {
        let parking = folder("ok");
        let target = folder("ok-target");
        let extra = folder("ok-extra");
        let session = FakeSession::at(&parking);
        let spare = parked_spare(&parking);
        let waiter = {
            let mut settled = spare.settled.subscribe();
            tokio::spawn(async move {
                let settled = settled.wait_for(Option::is_some).await.map(|value| *value).ok().flatten();
                settled
            })
        };
        let response = claim(&spare, &session, &request(json!({
            "cwd": target.display().to_string(),
            "env": { "CLAUDE_CODE_HOST_SESSION_ID": "host-1" },
            "additional_directories": [extra.display().to_string(), target.join("absent").display().to_string()],
            "permission_mode": "acceptEdits",
            "system_prompt": ["You are", "terse."],
            "title": "  Spare  ",
            "sdk_mcp_servers": ["host-tools"],
            "include_initialize": true,
            "workspace_trust": { "accepted": true, "directory": target.display().to_string() },
        }))).await.unwrap();
        let keys: Vec<&str> = response.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["status", "cwd", "session_id", "parked_ms", "sdk_mcp_settled", "initialize", "workspace_trust_recorded"]);
        assert_eq!(response["cwd"], target.display().to_string());
        assert_eq!(response["session_id"], "sess-spare");
        assert_eq!(response["workspace_trust_recorded"], true);
        assert_eq!(response["initialize"]["workspace_trust_recorded"], true);
        assert_eq!(
            session.calls(),
            vec![
                format!("relocate {} +1", target.display()),
                "mcp".to_string(),
                "mode acceptEdits".to_string(),
                "prompt Some(\"You are\\n\\nterse.\") Some(\"Spare\")".to_string(),
                "sdk host-tools".to_string(),
                "hooks".to_string(),
            ]
        );
        assert_eq!(session.env("CLAUDE_CODE_HOST_SESSION_ID").as_deref(), Some("host-1"));
        assert_eq!(spare.state(), ClaimState::Claimed);
        assert!(!spare.unclaimed() && !spare.not_a_session() && spare.message_refusal().is_none());
        assert_eq!(waiter.await.unwrap(), Some(true));
        let again = claim(&spare, &session, &request(json!({ "cwd": target.display().to_string() }))).await.unwrap_err();
        assert_eq!(again.message, NOT_A_SPARE);
    }

    #[tokio::test]
    async fn a_claim_that_fails_midway_fails_the_spare() {
        let parking = folder("fail");
        let target = folder("fail-target");
        let session = FakeSession::at(&parking);
        session.fail_relocate.store(true, Ordering::SeqCst);
        let spare = parked_spare(&parking);
        let error = claim(&spare, &session, &request(json!({
            "cwd": target.display().to_string(),
            "env": { "CLAUDE_CODE_SESSION_ACCESS_TOKEN": "tok" },
        }))).await.unwrap_err();
        assert_eq!(error.message, "claim_failed: the transcript could not move \u{2014} discard this spare");
        assert_eq!(spare.state(), ClaimState::Failed);
        assert!(session.env("CLAUDE_CODE_SESSION_ACCESS_TOKEN").is_none());
        assert!(!spare.wait_claim().await);
        assert_eq!(spare.message_refusal(), Some(MESSAGE_FAILED));
    }

    #[test]
    fn a_settings_flag_that_blocks_file_reads_outside_the_folders_is_found() {
        assert!(settings_flag_blocks_file_reads(Some(r#"{"permissions":{"blockFileToolReadsOutsideWorkingDirectories":true}}"#)));
        assert!(!settings_flag_blocks_file_reads(Some(r#"{"permissions":{"blockFileToolReadsOutsideWorkingDirectories":false}}"#)));
        assert!(!settings_flag_blocks_file_reads(None));
    }

    #[test]
    fn flag_settings_the_checks_refuse_are_answered_by_them() {
        let parking = folder("flag-checks");
        let spare = parked_spare(&parking);
        let mut deep = json!("leaf");
        for _ in 0..40 {
            deep = json!({ "x": deep });
        }
        let settings = json!({ "model": "opus", "statusLine": deep });
        assert_eq!(
            crate::sdk_control::session::flag_settings_refusal(Some(&settings)).as_deref(),
            Some("apply_flag_settings: settings nest deeper than 32 levels")
        );
        assert!(spare.gate("d", "apply_flag_settings", &request(json!({ "settings": settings }))).is_none());
        spare.flags_answered("d", Some("apply_flag_settings: settings nest deeper than 32 levels".into()));
        assert_eq!(spare.claim_refusal(&Map::new()).as_deref(), Some("apply_flag_settings: settings nest deeper than 32 levels"));
    }

    #[tokio::test]
    async fn a_flag_layer_key_that_would_not_be_in_force_refuses_the_claim() {
        let parking = folder("flag-keys");
        let target = folder("flag-keys-target");
        let session = FakeSession::at(&parking);
        let spare = parked_spare(&parking);
        let cwd = target.display().to_string();
        let refused = |what: &str| format!("settings_not_applied: {what} \u{2014} nothing was claimed; start the session with query()");
        *session.flags.lock().unwrap() = json!({ "enabledMcpjsonServers": 5 }).as_object().unwrap().clone();
        let error = claim(&spare, &session, &request(json!({ "cwd": cwd }))).await.unwrap_err();
        assert_eq!(error.message, refused("the flag settings' enabledMcpjsonServers would not be in force, because it or another key is invalid"));
        *session.flags.lock().unwrap() = json!({ "enabledMcpjsonServers": "github" }).as_object().unwrap().clone();
        assert!(spare.claim_refusal(&session.flag_layer()).is_none());
        *session.flags.lock().unwrap() = json!({ "additionalDirectoryConfigRoots": { "relative": "x" } }).as_object().unwrap().clone();
        assert_eq!(
            spare.claim_refusal(&session.flag_layer()).as_deref(),
            Some("the flag settings' additionalDirectoryConfigRoots would not be in force: it must be an object whose keys are absolute paths and whose values are strings")
        );
        session.flags.lock().unwrap().clear();
        let roots = request(json!({ "settings": { "additionalDirectoryConfigRoots": { "/srv/a": "/srv/a/.claude" } } }));
        assert!(spare.gate("r1", "apply_flag_settings", &roots).is_none());
        spare.flags_answered("r1", Some("refused".into()));
        assert!(spare.gate("r2", "apply_flag_settings", &request(json!({ "settings": { "fastMode": true } }))).is_none());
        spare.flags_answered("r2", None);
        assert_eq!(
            spare.claim_refusal(&Map::new()).as_deref(),
            Some("the flag settings' additionalDirectoryConfigRoots would not be in force: a request that carried it was not accepted, and none carrying an object for it has been accepted since")
        );
        assert!(spare.gate("r3", "apply_flag_settings", &roots).is_none());
        spare.flags_answered("r3", None);
        assert!(spare.claim_refusal(&Map::new()).is_none());
    }

    #[test]
    fn the_parking_folders_own_plugins_are_held() {
        let parking = folder("plugins");
        let elsewhere = folder("plugins-elsewhere");
        let sources: Vec<(String, Value)> = vec![
            ("userSettings".into(), json!({ "enabledPlugins": { "mine@market": true, "declared@proj-market": true } })),
            ("projectSettings".into(), json!({ "enabledPlugins": { "theirs@market": true, "managed@market": true }, "extraKnownMarketplaces": { "proj-market": {} } })),
            ("policySettings".into(), json!({ "enabledPlugins": { "managed@market": true } })),
        ];
        let outside = elsewhere.join("p");
        assert!(!folder_plugin(&parking, "mine@market", &outside, &sources));
        assert!(folder_plugin(&parking, "theirs@market", &outside, &sources));
        assert!(folder_plugin(&parking, "declared@proj-market", &outside, &sources));
        assert!(!folder_plugin(&parking, "managed@market", &outside, &sources));
        assert!(folder_plugin(&parking, "local@inline", &parking.join("plugins").join("local"), &sources));
        assert!(!folder_plugin(&parking, "far@inline", &outside, &sources));
        assert!(folder_plugin(&parking, "kit@skills-dir", &parking.join(".claude").join("skills").join("kit"), &sources));
    }

    #[tokio::test]
    async fn what_the_spare_held_while_parked_refuses_the_claim() {
        let parking = folder("held");
        let target = folder("held-target");
        let session = FakeSession::at(&parking);
        let spare = parked_spare(&parking);
        let cwd = target.display().to_string();
        spare.lock().held_plugins.insert("tools@corp".into());
        *session.managed.lock().unwrap() = (false, vec!["Tools@Corp".into()]);
        let error = claim(&spare, &session, &request(json!({ "cwd": cwd }))).await.unwrap_err();
        assert_eq!((error.message.as_str(), error.code.as_deref()), (HELD_MANAGED_PLUGIN, Some("project_settings_not_claimable")));
        *session.managed.lock().unwrap() = (false, Vec::new());
        spare.lock().held_required = true;
        assert_eq!(claim(&spare, &session, &request(json!({ "cwd": cwd }))).await.unwrap_err().message, HELD_MANAGED_PLUGIN);
        spare.release_held_plugins();
        assert!(!spare.holds("tools@corp"));
        spare.lock().held_agent = Some("reviewer".into());
        assert_eq!(
            claim(&spare, &session, &request(json!({ "cwd": cwd }))).await.unwrap_err().message,
            "project_settings_not_claimable: the settings name a main agent (reviewer) that this spare could not seat by that name while parked (a plugin or skills folder it holds until claimed may supply it); start this session cold"
        );
        spare.lock().held_agent = None;
        spare.lock().agent_keeps_project_memory = true;
        assert_eq!(
            claim(&spare, &session, &request(json!({ "cwd": cwd }))).await.unwrap_err().message,
            "project_settings_not_claimable: the main agent keeps project-scoped memory, which a parked process placed where it was parked; start this session cold"
        );
        spare.lock().agent_keeps_project_memory = false;
        assert_eq!(claim(&spare, &session, &request(json!({ "cwd": cwd }))).await.unwrap()["status"], "ok");
    }
}
