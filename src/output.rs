use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc::unbounded_channel;
use uuid::Uuid;

use crate::agent::{self, AgentEvent, PermissionResponse, RunOptions, RunResult};
use crate::api::{ContentBlock, Message, Usage};
use crate::config::VERSION;
use crate::localcmd::LocalTurn;
use crate::tools::Runtime;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Text,
    Json,
    StreamJson,
}

impl OutputFormat {
    pub fn parse(value: &str) -> Result<OutputFormat> {
        match value {
            "text" => Ok(OutputFormat::Text),
            "json" => Ok(OutputFormat::Json),
            "stream-json" => Ok(OutputFormat::StreamJson),
            other => Err(anyhow!(
                "Invalid output format: {other}. Expected text, json, or stream-json."
            )),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputFormat {
    Text,
    StreamJson,
}

impl InputFormat {
    pub fn parse(value: &str) -> Result<InputFormat> {
        match value {
            "text" => Ok(InputFormat::Text),
            "stream-json" => Ok(InputFormat::StreamJson),
            other => Err(anyhow!(
                "Invalid input format: {other}. Expected text or stream-json."
            )),
        }
    }
}

#[derive(Clone)]
pub struct PrintConfig {
    pub format: OutputFormat,
    pub include_partial: bool,
    pub verbose: bool,
    pub include_hook_events: bool,
    pub max_budget_usd: Option<f64>,
    /// The turn limit as given (`--max-turns` or `CLAUDE_CODE_MAX_TURNS`).
    pub max_turns: Option<f64>,
    pub session_id: String,
    pub model: String,
    pub init_model: Option<String>,
    pub cwd: PathBuf,
    pub additional_dirs: Vec<PathBuf>,
    pub permission_mode: String,
    pub auth_source: String,
    pub mcp_servers: Vec<Value>,
    pub print_init: bool,
    pub bare: bool,
    pub announced_tools: Vec<String>,
    pub hold_result: bool,
    pub stream_input: bool,
    pub origin: Option<Value>,
    pub output_style: String,
    pub local: Option<crate::localcmd::LocalTurn>,
    pub inventory: Option<InitInventory>,
    pub disable_slash_commands: bool,
}

impl PrintConfig {
    pub fn input_open(&self, rt: &Runtime) -> bool {
        self.stream_input
            && !rt.inbound_eof.load(std::sync::atomic::Ordering::SeqCst)
            && rt.inbound_error.lock().map(|error| error.is_none()).unwrap_or(false)
    }
}

pub struct PrintOutcome {
    pub exit_code: i32,
    pub messages: Vec<Message>,
    pub text: String,
    pub usage: Usage,
    pub cost: f64,
    pub turns: usize,
    pub api_ms: u128,
    pub model_usage: std::collections::HashMap<String, crate::transcript::ModelUsage>,
    pub held_result: Option<Value>,
    pub last_usage: Usage,
    pub stop_reason: Option<String>,
    pub hook_stopped: bool,
    pub stop_prevented: bool,
    pub structured: Option<agent::StructuredOutcome>,
}

pub fn flush_task_events(rt: &Runtime, cfg: &PrintConfig) {
    if cfg.format != OutputFormat::StreamJson {
        return;
    }
    for event in rt.take_task_events() {
        let _ = emit(&event);
    }
}

pub fn streams_hook_lifecycle(include_hook_events: bool, hook_event: Option<&str>) -> bool {
    include_hook_events
        || match hook_event {
            Some("Stop") => crate::env_registry::env_bool("CLAUDE_CODE_EMIT_STOP_HOOK_EVENTS"),
            Some("UserPromptSubmit") => crate::env_registry::env_bool("CLAUDE_CODE_EMIT_USER_PROMPT_SUBMIT_HOOK_EVENTS"),
            _ => false,
        }
}

/// `--output-format json --verbose` gathers every message the run yields and
/// writes them as one JSON array when the result arrives.
static VERBOSE_JSON: std::sync::Mutex<Option<Vec<Value>>> = std::sync::Mutex::new(None);

const VERBOSE_JSON_SKIPPED_TYPES: [&str; 11] = [
    "control_response", "control_request", "control_cancel_request", "stream_event", "keep_alive", "prompt_suggestion",
    "conversation_reset", "transcript_mirror", "command_lifecycle", "active_goal", "autocompact_state",
];

const VERBOSE_JSON_SKIPPED_SYSTEM: [&str; 44] = [
    "session_state_changed", "permission_denied", "task_notification", "task_started", "task_updated", "task_progress",
    "background_tasks_changed", "feedback_draft_queued", "control_request_progress", "notification", "post_turn_summary",
    "task_summary", "session_metadata", "hook_started", "hook_progress", "hook_response", "commands_changed",
    "elicitation_complete", "files_persisted", "mirror_error", "code_change_published", "tool_host_result",
    "peer_message_hold", "ui_invalidate", "ui_log", "ui_toast", "ui_notify", "ui_notify_cancel", "ui_status", "ui_panes",
    "ui_placed", "ui_scroll", "ui_focus", "permission_check_status", "vcs_state_changed", "shell_cwd",
    "subagent_file_changes", "dev_intent", "task_list_statuses", "session_title_changed", "turn_preempted",
    "per_turn_effort_changed", "instruction_size_warning", "file_attachments_missing",
];

/// Whether a message joins the `json --verbose` array: host protocol traffic,
/// stream events, and progress-only system messages do not.
fn verbose_json_keeps(value: &Value) -> bool {
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    if VERBOSE_JSON_SKIPPED_TYPES.contains(&kind) {
        return false;
    }
    kind != "system" || !VERBOSE_JSON_SKIPPED_SYSTEM.contains(&value.get("subtype").and_then(Value::as_str).unwrap_or(""))
}

fn start_verbose_json() {
    *VERBOSE_JSON.lock().unwrap_or_else(|error| error.into_inner()) = Some(Vec::new());
}

/// Takes a message into the `json --verbose` array; false when no array is
/// being gathered.
fn gather_verbose_json(value: &Value) -> bool {
    let mut gathered = VERBOSE_JSON.lock().unwrap_or_else(|error| error.into_inner());
    let Some(messages) = gathered.as_mut() else { return false };
    if verbose_json_keeps(value) {
        messages.push(value.clone());
    }
    true
}

pub fn emit(value: &Value) -> Result<()> {
    if gather_verbose_json(value) {
        return Ok(());
    }
    let stamped;
    let value = if let Some(map) = value.as_object() {
        let has_timestamp = map.get("timestamp").is_some_and(Value::is_string);
        let has_written_at = map.contains_key("written_at");
        let ty = map.get("type").and_then(Value::as_str).unwrap_or("");
        let sub = map.get("subtype").and_then(Value::as_str).unwrap_or("");
        // `end_session` stops every background task and the session writes
        // nothing of what they report afterwards.
        if ty == "system"
            && matches!(sub, "task_updated" | "task_notification" | "background_tasks_changed")
            && crate::sdk_control::session::interrupt::ended()
        {
            return Ok(());
        }
        if ty == "result" || (ty == "system" && sub == "init") {
            crate::session_mirror::flush();
        }
        let skip = has_timestamp
            || has_written_at
            || matches!(
                ty,
                "stream_event"
                    | "control_request"
                    | "control_response"
                    | "control_cancel_request"
                    | "keep_alive"
                    | "transcript_mirror"
            )
            || (ty == "system" && sub == "thinking_tokens");
        if skip {
            value
        } else {
            let mut cloned = map.clone();
            cloned.insert("written_at".into(), json!(timestamp()));
            stamped = Value::Object(cloned);
            &stamped
        }
    } else {
        value
    };
    crate::send_now::print::note_frame(value);
    // An SDK session's Remote Control mirrors what a client shows.
    crate::bridge::sdk_bridge::tee(value);
    // A Remote Control session worker sends its output to the session.
    if let Some(child) = crate::bridge::worker::active() {
        child.output(value);
        return Ok(());
    }
    let line = serde_json::to_string(value)?;
    let line = crate::bash_ast::wtf::escape_line(&line);
    let line = escape_invisible(&line);
    let mut stdout = std::io::stdout().lock();
    tolerate_closed(stdout.write_all(line.as_bytes()))?;
    tolerate_closed(stdout.write_all(b"\n"))?;
    tolerate_closed(stdout.flush())?;
    Ok(())
}

pub(crate) fn emit_result(value: &Value, format: OutputFormat) -> Result<()> {
    let gathered = VERBOSE_JSON.lock().unwrap_or_else(|error| error.into_inner()).take();
    if let Some(mut messages) = gathered {
        messages.push(value.clone());
        return write_json_document(&Value::Array(messages));
    }
    if format != OutputFormat::Json {
        return emit(value);
    }
    write_json_document(value)
}

fn write_json_document(value: &Value) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    let line = serde_json::to_string(value)?;
    let line = crate::bash_ast::wtf::escape_line(&line);
    let mut line = escape_invisible(&line).into_owned().into_bytes();
    line.push(b'\n');
    tolerate_closed(stdout.write_all(&line))?;
    tolerate_closed(stdout.flush())?;
    Ok(())
}

pub(crate) fn escape_invisible(line: &str) -> std::borrow::Cow<'_, str> {
    static INVISIBLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\x{7F}-\x{9F}\x{2028}\x{2029}\p{Cf}]").expect("invisible pattern")
    });
    INVISIBLE.replace_all(line, |caps: &regex::Captures| {
        let mut units = [0u16; 2];
        caps[0]
            .chars()
            .flat_map(|c| c.encode_utf16(&mut units).to_vec())
            .map(|unit| format!("\\u{unit:04x}"))
            .collect::<String>()
    })
}

fn tolerate_closed(result: std::io::Result<()>) -> std::io::Result<()> {
    if let Err(error) = &result {
        note_stdout_error(error);
    }
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
            STDOUT_CLOSED.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
        other => other,
    }
}

static STDOUT_CLOSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static STDERR_CLOSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static READER_GONE_AT: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
static STDOUT_FULL_DISK: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
static CONFIG_FULL_DISK: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

fn note_stdout_error(error: &std::io::Error) {
    let errno = crate::platform::errno(&error);
    let gone = matches!(errno, Some(libc::EPIPE | libc::EIO | libc::ENXIO | libc::EBADF | libc::ECONNABORTED | libc::ECONNRESET | libc::ENOTCONN))
        || error.kind() == std::io::ErrorKind::BrokenPipe;
    if gone {
        let _ = READER_GONE_AT.set(std::time::Instant::now());
    }
    if let Some(code) = full_disk_code(errno) {
        let _ = STDOUT_FULL_DISK.set(code);
    }
}

fn full_disk_code(errno: Option<i32>) -> Option<&'static str> {
    match errno? {
        libc::ENOSPC => Some("ENOSPC"),
        #[cfg(unix)]
        libc::EDQUOT => Some("EDQUOT"),
        _ => None,
    }
}

pub(crate) fn note_global_config_save_failed(error: &anyhow::Error) {
    let errno = error.chain().find_map(|cause| cause.downcast_ref::<std::io::Error>()).and_then(std::io::Error::raw_os_error);
    if let Some(code) = full_disk_code(errno) {
        let _ = CONFIG_FULL_DISK.set(code);
    }
}

pub(crate) fn reader_gone_at() -> Option<std::time::Instant> {
    READER_GONE_AT.get().copied()
}

pub fn print_out(args: std::fmt::Arguments) {
    if cfg!(test) {
        std::print!("{args}");
        return;
    }
    write_fmt_to(&mut std::io::stdout(), &STDOUT_CLOSED, args);
}

pub fn eprint_out(args: std::fmt::Arguments) {
    if cfg!(test) {
        std::eprint!("{args}");
        return;
    }
    write_fmt_to(&mut std::io::stderr(), &STDERR_CLOSED, args);
}

fn write_fmt_to(out: &mut impl Write, closed: &std::sync::atomic::AtomicBool, args: std::fmt::Arguments) {
    use std::sync::atomic::Ordering;
    if closed.load(Ordering::Relaxed) {
        return;
    }
    if let Err(error) = out.write_fmt(args) {
        if std::ptr::eq(closed, &STDOUT_CLOSED) {
            note_stdout_error(&error);
        }
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            closed.store(true, Ordering::Relaxed);
        }
    }
}

pub(crate) fn emit_result_flushed(rt: &Runtime, value: &Value, format: OutputFormat) -> Result<()> {
    if let Ok(mut guard) = rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.flush_queue();
        }
    }
    emit_result(value, format)
}

pub fn write_stdout_line(line: &str) {
    let line = crate::bash_ast::wtf::escape_line(line);
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(line.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

fn logical_cwd(cwd: &std::path::Path) -> PathBuf {
    if let Ok(pwd) = crate::runtime_env::var("PWD") {
        let candidate = PathBuf::from(&pwd);
        if candidate.is_absolute()
            && crate::platform::canonicalize(&candidate)
                .map(|real| real == cwd)
                .unwrap_or(false)
        {
            return candidate;
        }
    }
    cwd.to_path_buf()
}

#[derive(Clone)]
pub struct InitInventory {
    slash: Vec<String>,
    skills: Vec<String>,
    agents: Vec<String>,
}

impl InitInventory {
    pub fn into_parts(self) -> (Vec<String>, Vec<String>, Vec<String>) {
        (self.slash, self.skills, self.agents)
    }
}

pub fn init_inventory(cwd: &std::path::Path) -> InitInventory {
    // The process folder's skill settings and the Workflow gate, read once
    // for every check below.
    let gates = crate::commands::ListingGates::default();
    // A disabled built-in plugin removes its skill from the announcement too.
    // Skills and commands found on disk come first, in discovery order: the
    // config directory's, then the project's.
    let slash = crate::commands::announced_slash_in(cwd, &gates);
    let mut skills: Vec<String> = crate::skills::discover(cwd)
        .iter()
        .filter(|skill| skill.user_invocable)
        .map(|skill| skill.name.clone())
        .filter(|name| !crate::commands::BUILTIN_SKILLS.contains(&name.as_str()))
        // `/init`, `/security-review` and `/keybindings-help` are typable and
        // ride the prompt's listing, but the announcement leaves them out.
        .filter(|name| !matches!(name.as_str(), "init" | "security-review" | "keybindings-help"))
        .collect();
    if crate::commands::listed_skill_in("deep-research", &gates) {
        let at = skills.iter().position(|name| name.contains(':')).unwrap_or(skills.len());
        skills.insert(at, "deep-research".to_string());
    }
    let bundled_off = crate::skills::bundled_disabled(&crate::config::skills_settings_shared(cwd));
    for name in crate::commands::BUILTIN_SKILLS {
        if !crate::commands::listed_skill_in(name, &gates) {
            continue;
        }
        // A bundled skill is listed only while the session still carries it.
        if crate::skills::BUNDLED_SKILLS
            .iter()
            .any(|(bundled, _)| bundled == name)
            && !gates.bundled_listed(name)
        {
            continue;
        }
        if bundled_off && crate::commands::DISABLE_BUNDLED_HIDES.contains(name) {
            continue;
        }
        skills.push((*name).to_string());
    }
    if !gates.workflows() {
        skills.retain(|name| name != "workflow-authoring" && name != "deep-research");
    }
    let mut seen = std::collections::HashSet::new();
    skills.retain(|name| seen.insert(name.clone()));
    let agents = crate::agents::discover(cwd)
        .iter()
        .map(|agent| agent.agent_type.clone())
        .collect();
    InitInventory { slash, skills, agents }
}

fn init_plugin(name: &str, root: &std::path::Path, source: &str) -> Value {
    let mut plugin = json!({"name": name, "path": root.to_string_lossy(), "source": source});
    // The install record can carry a cache key even for a versionless manifest.
    if let Some(manifest) = crate::skills::plugin_manifest(root) {
        if let Some(version) = manifest.get("version").and_then(Value::as_str) {
            plugin["version"] = json!(version);
        }
    }
    plugin
}

fn init_event(cfg: &PrintConfig, tools: &[String]) -> Value {
    let analytics_off = crate::config::analytics_disabled();
    let feedback_off = crate::config::essential_traffic_only();
    let enabled = crate::config::enabled_builtin_plugins();
    let InitInventory { mut slash, mut skills, agents } = cfg.inventory.clone().unwrap_or_else(|| init_inventory(&cfg.cwd));
    if cfg.disable_slash_commands {
        slash.clear();
        skills.clear();
    }
    let order = crate::config::plugin_order();
    let mut plugins: Vec<Value> = crate::skills::enabled_installs(&cfg.cwd)
        .into_iter()
        .map(|(key, root, _)| init_plugin(key.split('@').next().unwrap_or(&key), &root, &key))
        .collect();
    let mut plugin_errors = Vec::new();
    plugins.extend(crate::skills::inline_entries().filter_map(|entry| match entry {
        Ok(plugin) => Some(plugin), Err(error) => { plugin_errors.push(error); None }
    })
        .map(|(name, root, id)| init_plugin(&name, &root, &id)));
    plugins.extend(enabled.iter().copied().map(|name| json!({
        "name": name.split('@').next().unwrap_or(name),
        "path": "builtin",
        "source": name,
    })));
    order.arrange(&mut plugins, |entry| entry["source"].as_str().expect("plugin source is an id"));
    plugin_errors.extend(crate::plugin_market::compatible::engine_errors(&cfg.cwd));
    let memory_paths = crate::config::auto_memory_path(&cfg.cwd, cfg.bare)
        .map(|path| json!({ "auto": format!("{}/", path.display()) }));
    let additional = crate::config::effective_additional_dirs(&cfg.cwd, &cfg.additional_dirs);
    // The announcement covers the whole registered catalog, not just the
    // schemas on the wire: deferred tools are listed too.
    let mut registered: Vec<String> = if cfg.announced_tools.is_empty() {
        let available: std::collections::HashSet<_> = tools.iter().collect();
        crate::tools::catalog_names(&cfg.model)
            .into_iter()
            .filter(|name| available.contains(name))
            .collect()
    } else {
        cfg.announced_tools.clone()
    };
    // Resource tools belong to the built-in catalog, before namespaced MCP tools.
    for name in crate::mcp::tool_names_in_server_order() {
        if crate::mcp::resources::is_tool(&name) {
            let at = registered.partition_point(|other| other == "Task" || other < &name);
            registered.insert(at, name);
        } else {
            registered.push(name);
        }
    }
    if cfg.disable_slash_commands {
        registered.retain(|name| name != "Skill");
    }
    let notification_capabilities = crate::tools::read_notifications::capabilities(&registered);
    let messaging_socket_path = crate::peer::active_socket_path();
    let mut event = json!({
        "type": "system",
        "subtype": "init",
        "cwd": cfg.cwd,
        "session_id": cfg.session_id,
        "tools": registered,
        "mcp_servers": cfg.mcp_servers,
        "model": cfg.init_model.as_deref().unwrap_or(&cfg.model),
        "permissionMode": cfg.permission_mode,
        "slash_commands": slash,
        "terminal_slash_commands": ["doctor", "color", "focus", "reload-plugins"],
        "apiKeySource": cfg.auth_source,
        "claude_code_version": VERSION,
        "output_style": cfg.output_style,
        "agents": agents,
        "skills": skills,
        "plugins": plugins,
        "capabilities": [
            "interrupt_receipt_v1",
            "interrupt_cancel_queued_v1",
            "interrupt_send_now_v1",
            "interrupt_requeue_taken_v1",
            "msg_lifecycle_v1",
            "request_marker_lists_v1",
            "ask_user_question_unanswered_v1",
            "lifecycle_wakeup_source_v1",
            "sdk_mcp_tools_list_changed",
            "sdk_mcp_manifests",
            "mcp_read_resource_v1",
            "mcp_tool_ui_meta_v1",
            "ui_surface_v1",
            "mcp_call_result_not_for_model_v1",
            "mcp_call_soft_error_result_v1",
            "mcp_call_check_permissions_v1",
            "voice_call_talk_line_v1",
            "withdrawn_files_note_v2",
            "withdrawn_tools_v1",
            "file_attachments_keep_existing_v1",
            "ui_pane_widget_v1",
            "reload_plugins_refuse_if_busy_v1",
            "get_usage_detached_v1",
            "rewind_replaces_restart_v1",
            "draft_activity_no_model_request_v1",
            "lifecycle_idle_v1",
            "comment_images_v1",
        ],
        "analytics_disabled": analytics_off,
        "product_feedback_disabled": feedback_off,
        "served_by_anthropic": crate::tips::provider() == "firstParty"
            && crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_none()
            && crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|base| !base.is_empty())
                .map_or(true, |base| reqwest::Url::parse(&base).is_ok_and(|url| url.host_str() == Some("api.anthropic.com"))),
        "uuid": Uuid::new_v4().to_string(),
        "sandbox_enabled": false,
        "memory_paths": memory_paths,
        "scratchpad_path": crate::scratchpad::field_for(&cfg.session_id),
        "original_cwd": cfg.cwd,
        "additional_directories": additional,
        "messaging_socket_path": messaging_socket_path,
        "fast_mode_state": Value::Null,
        "fast_mode_disabled_reason": Value::Null,
        "per_turn_effort_active": crate::api::per_turn_control(&cfg.model),
        "ultrathink_available": crate::ultrathink::available_to_host(&cfg.model),
        "ultrathink_typed_raises": crate::ultrathink::available_to_host(&cfg.model),
        "view_mode": "default",
        "written_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    let fields = event.as_object_mut().unwrap();
    if let Some(level) = crate::effort_command::locked(&cfg.model) {
        let at = fields.keys().position(|key| key == "memory_paths").unwrap_or(fields.len());
        fields.shift_insert(at, "locked_effort_level".into(), json!(level));
    }
    if !plugin_errors.is_empty() {
        let at = fields.keys().position(|key| key == "plugins").map_or(fields.len(), |at| at + 1);
        fields.shift_insert(at, "plugin_errors".into(), Value::Array(plugin_errors));
    }
    let warnings = crate::plugin_market::compatible::engine_warnings(&cfg.cwd);
    if !warnings.is_empty() {
        let at = fields.keys().position(|key| key == "plugin_errors").or_else(|| fields.keys().position(|key| key == "plugins")).map_or(fields.len(), |at| at + 1);
        fields.shift_insert(at, "plugin_warnings".into(), Value::Array(warnings));
    }
    let errors = crate::mcp::init_errors(&cfg.mcp_servers);
    if !errors.is_empty() {
        let at = fields.keys().position(|key| key == "capabilities").map_or(fields.len(), |at| at + 1);
        fields.shift_insert(at, "mcp_server_errors".into(), Value::Array(errors));
    }
    if crate::code_mode::startup::desktop_host() && tools.iter().any(|name| matches!(name.as_str(), "REPL" | "Eval")) {
        event["code_mode"] = Value::Bool(true);
    }
    crate::fast_mode::stamp_sdk_state(event.as_object_mut().unwrap(), &cfg.model);
    if let Some(Value::Array(capabilities)) = event.get_mut("capabilities") {
        let at = capabilities
            .iter()
            .position(|capability| capability.as_str() == Some("lifecycle_wakeup_source_v1"))
            .map_or(capabilities.len(), |at| at + 1);
        for (offset, capability) in notification_capabilities.iter().enumerate() {
            capabilities.insert(at + offset, json!(capability));
        }
    }
    if messaging_socket_path.is_none() {
        event.as_object_mut().unwrap().shift_remove("messaging_socket_path");
    }
    if event["scratchpad_path"].is_null() {
        event.as_object_mut().unwrap().shift_remove("scratchpad_path");
    }
    // A session with auto memory off has no memory folder to name.
    if event["memory_paths"].is_null() {
        event.as_object_mut().unwrap().shift_remove("memory_paths");
    }
    if cfg.disable_slash_commands {
        event.as_object_mut().unwrap().remove("terminal_slash_commands");
    }
    event
}

#[cfg(test)]
mod disabled_slash_init_tests {
    use super::*;

    #[test]
    fn disabled_init_filters_skills_but_keeps_agents() {
        let cfg = PrintConfig {
            format: OutputFormat::StreamJson,
            include_partial: false,
            verbose: false,
            include_hook_events: false,
            max_budget_usd: None,
            max_turns: None,
            session_id: "test".into(),
            model: "claude-haiku-5-5".into(),
            init_model: None,
            cwd: PathBuf::from("/"),
            additional_dirs: Vec::new(),
            permission_mode: "default".into(),
            auth_source: "none".into(),
            mcp_servers: Vec::new(),
            print_init: true,
            bare: false,
            announced_tools: vec!["Skill".into(), "Agent".into()],
            hold_result: false,
            stream_input: false,
            origin: None,
            output_style: "default".into(),
            local: None,
            inventory: Some(InitInventory {
                slash: vec!["help".into()],
                skills: vec!["example".into()],
                agents: vec!["example-agent".into()],
            }),
            disable_slash_commands: true,
        };
        let event = init_event(&cfg, &[]);
        assert_eq!(event["slash_commands"], json!([]));
        assert_eq!(event["skills"], json!([]));
        assert_eq!(event["agents"], json!(["example-agent"]));
        let keys: Vec<&str> = event.as_object().unwrap().keys().map(String::as_str).collect();
        let at = keys.iter().position(|key| *key == "per_turn_effort_active").unwrap();
        assert_eq!(keys[at..at + 4], ["per_turn_effort_active", "ultrathink_available", "ultrathink_typed_raises", "view_mode"]);
        assert!(event["ultrathink_available"].is_boolean());
        assert_eq!(event["ultrathink_typed_raises"], event["ultrathink_available"]);
        assert!(event["tools"].as_array().unwrap().iter().all(|name| name != "Skill"));
        assert!(event.get("terminal_slash_commands").is_none());
    }
}

fn text_of_blocks(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn normalize_recorded_input(name: &str, input: &Value) -> Value {
    match name {
        "Read" => {
            let Some(offset) = input.get("offset") else {
                return input.clone();
            };
            let Some(text) = offset.as_str() else {
                return input.clone();
            };
            let Ok(number) = text.trim().parse::<i64>() else {
                return input.clone();
            };
            let mut out = input.clone();
            out["offset"] = json!(number);
            out
        }
        "SendMessage" => normalize_send_input(input),
        "Bash" if crate::sandbox::Policy::session().command_network_lists_offered() => schema_ordered_input(
            input,
            &crate::tools::BASH_REWRITE_ORDER,
            &["command"],
            &[crate::tools::BASH_INPUT_KEYS.as_slice(), ["allowed_domains"].as_slice()].concat(),
        ),
        "Bash" => schema_ordered_input(
            input,
            &crate::tools::BASH_REWRITE_ORDER,
            &["command"],
            &crate::tools::BASH_INPUT_KEYS,
        ),
        "Write" => schema_ordered_input(
            input,
            &["file_path", "content"],
            &["file_path", "content"],
            &["file_path", "content"],
        ),
        _ => input.clone(),
    }
}

fn schema_ordered_input(
    input: &Value,
    order: &[&str],
    required: &[&str],
    known: &[&str],
) -> Value {
    let Some(object) = input.as_object() else {
        return input.clone();
    };
    if !required.iter().all(|key| object.contains_key(*key)) {
        return input.clone();
    }
    // A key the schema does not know fails validation, and the call keeps the
    // order it arrived in. A key the schema knows but the rewrite does not name
    // is appended after the named ones, still in arrival order.
    if object.keys().any(|key| !known.contains(&key.as_str())) {
        return input.clone();
    }
    let mut out = serde_json::Map::new();
    for key in order {
        if let Some(value) = object.get(*key) {
            out.insert((*key).to_string(), value.clone());
        }
    }
    for (key, value) in object {
        if !order.contains(&key.as_str()) {
            out.insert(key.clone(), value.clone());
        }
    }
    Value::Object(out)
}

pub(crate) fn trailing_space_needs_normalization(text: &str, file_path: &str) -> bool {
    let markdown = file_path.rsplit_once('.').is_some_and(|(_, extension)| {
        extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("mdx")
    });
    !markdown && text.split(['\r', '\n']).any(|line| line.trim_end() != line)
}

pub(crate) fn trailing_space_normalized(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut line = String::new();
    let mut chars = text.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        if ch == '\r' || ch == '\n' {
            let separator = if ch == '\r' && matches!(chars.peek(), Some((_, '\n'))) {
                chars.next();
                "\r\n"
            } else if ch == '\r' {
                "\r"
            } else {
                "\n"
            };
            out.push_str(line.trim_end());
            out.push_str(separator);
            line.clear();
        } else {
            line.push(ch);
        }
    }
    out.push_str(line.trim_end());
    out
}

fn normalize_send_input(input: &Value) -> Value {
    let Some(object) = input.as_object() else {
        return input.clone();
    };
    let Some(to) = object.get("to").and_then(Value::as_str) else {
        return input.clone();
    };
    if object.contains_key("recipient") {
        return input.clone();
    }
    let Some(message) = object.get("message").and_then(Value::as_str) else {
        return input.clone();
    };
    let mut out = object.clone();
    out.insert("type".into(), json!("message"));
    out.insert("recipient".into(), json!(to));
    out.insert(
        "recipient_kind".into(),
        json!(if to == "main" {
            "main"
        } else if crate::tools::task::is_agent_id(to) {
            "agent"
        } else {
            "name"
        }),
    );
    out.insert("content".into(), json!(message));
    Value::Object(out)
}

fn recorded_block(block: &ContentBlock) -> Value {
    match block {
        ContentBlock::ToolUse { id, name, input } => json!({
            "type": "tool_use",
            "id": id,
            "name": name,
            "input": normalize_recorded_input(name, input),
        }),
        other => serde_json::to_value(other).unwrap_or(Value::Null),
    }
}

pub fn recorded_content(content: &[ContentBlock]) -> Value {
    Value::Array(content.iter().map(recorded_block).collect())
}

fn timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn emit_restricted_start(cfg: &PrintConfig) -> Result<()> {
    match crate::model::access::take_restricted_start() {
        Some(text) => emit_auto_classifier_notice(cfg.format, &cfg.session_id, &text),
        None => Ok(()),
    }
}
pub(crate) fn emit_auto_classifier_notice(format: OutputFormat, session_id: &str, text: &str) -> Result<()> {
    if format == OutputFormat::StreamJson {
        let mut event = serde_json::Map::new();
        event.insert("type".into(), json!("system"));
        event.insert("subtype".into(), json!("informational"));
        event.insert("content".into(), json!(text));
        event.insert("isMeta".into(), json!(false));
        event.insert("timestamp".into(), json!(timestamp()));
        event.insert("uuid".into(), json!(Uuid::new_v4().to_string()));
        event.insert("level".into(), json!("warning"));
        event.insert("session_id".into(), json!(session_id));
        emit(&Value::Object(event))
    } else {
        writeln!(std::io::stderr().lock(), "{text}")?;
        Ok(())
    }
}

fn announce_classifier_fallback(cfg: &PrintConfig) -> Result<()> {
    match crate::api::take_classifier_fallback_notice() {
        Some(text) => emit_auto_classifier_notice(cfg.format, &cfg.session_id, &text),
        None => Ok(()),
    }
}

fn may_owe_classifier_notice(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::ResponseStarted
            | AgentEvent::ToolResult { .. }
            | AgentEvent::SyntheticUser { .. }
            | AgentEvent::SkillLoaded { .. }
            | AgentEvent::BackgroundTasksChanged { .. }
            | AgentEvent::AutoModeNotice { .. }
            | AgentEvent::PermissionRequest { .. }
            | AgentEvent::TaskStarted { .. }
            | AgentEvent::ToolProgress { .. }
            | AgentEvent::ForkStarted { .. }
            | AgentEvent::TaskProgress { .. }
            | AgentEvent::TaskUpdated { .. }
            | AgentEvent::TaskPatch { .. }
            | AgentEvent::TaskNotification { .. }
            | AgentEvent::SyntheticAssistant(_)
            | AgentEvent::RawSystem(_)
            | AgentEvent::Compaction(_)
            | AgentEvent::HookLifecycle(_)
            | AgentEvent::ApiRetry { .. }
            | AgentEvent::Notice(_)
            | AgentEvent::Error(_)
            | AgentEvent::ApiError { .. }
            | AgentEvent::Done { .. }
    )
}

pub fn recorded_wire_tool_inputs(content: &[ContentBlock]) -> Option<Value> {
    if !crate::config::echo_wire_tool_inputs() {
        return None;
    }
    let mut inputs = serde_json::Map::new();
    for block in content {
        let ContentBlock::ToolUse { id, input, .. } = block else {
            continue;
        };
        let value = match input {
            Value::Object(_) => input.clone(),
            Value::String(text) if text.is_empty() => json!({}),
            Value::String(text) => match serde_json::from_str::<Value>(text) {
                Ok(value @ Value::Object(_)) => value,
                Ok(Value::Null) => json!({}),
                _ => continue,
            },
            _ => continue,
        };
        inputs.insert(id.clone(), value);
    }
    (!inputs.is_empty()).then(|| Value::Object(inputs))
}

fn path_like(text: &str) -> bool {
    let rest = if let Some(rest) = text.strip_prefix('/') {
        rest
    } else {
        let bytes = text.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || !matches!(bytes[2], b'\\' | b'/')
        {
            return false;
        }
        &text[3..]
    };
    rest.encode_utf16().count() <= 1023
        && rest.chars().all(|c| {
            !crate::agent_import::is_js_space(c) && !"\"'`$;&|<>*?(){}[]!#".contains(c)
        })
}

pub fn strip_bash_cd_prefix(content: &mut [ContentBlock], cwd: &str) -> Option<Value> {
    strip_bash_cd_prefix_with_echo(content, cwd, crate::config::echo_wire_tool_inputs())
}

pub fn strip_bash_cd_prefix_recording(
    content: &mut [ContentBlock],
    cwd: &str,
) -> (Option<Value>, Option<Value>) {
    let recorded = strip_bash_cd_prefix_with_echo(content, cwd, true);
    let echoed = crate::config::echo_wire_tool_inputs().then(|| recorded.clone()).flatten();
    (echoed, recorded)
}

fn strip_bash_cd_prefix_with_echo(
    content: &mut [ContentBlock],
    cwd: &str,
    echo: bool,
) -> Option<Value> {
    if !path_like(cwd) {
        return None;
    }
    let prefix = format!("cd {cwd} && ");
    let mut contexts = serde_json::Map::new();
    for block in content.iter_mut() {
        let ContentBlock::ToolUse { id, name, input } = block else {
            continue;
        };
        if name != "Bash" {
            continue;
        }
        let Some(object) = input.as_object_mut() else {
            continue;
        };
        let Some(rest) = object
            .get("command")
            .and_then(Value::as_str)
            .and_then(|command| command.strip_prefix(&prefix))
            .map(str::to_string)
        else {
            continue;
        };
        object.insert("command".into(), json!(rest));
        if echo {
            contexts.insert(id.clone(), json!({ "cwd": cwd }));
        }
    }
    (!contexts.is_empty()).then(|| Value::Object(contexts))
}

#[cfg(test)]
mod ingest_context_tests {
    use super::*;

    #[test]
    fn bash_cd_stripping_is_independent_of_wire_echo() {
        for echo in [false, true] {
            let mut content = vec![
                ContentBlock::ToolUse {
                    id: "stripped".into(),
                    name: "Bash".into(),
                    input: json!({"command": "cd /work && printf hello"}),
                },
                ContentBlock::ToolUse {
                    id: "plain".into(),
                    name: "Bash".into(),
                    input: json!({"command": "printf hello"}),
                },
                ContentBlock::ToolUse {
                    id: "read".into(),
                    name: "Read".into(),
                    input: json!({"file_path": "/work/file"}),
                },
            ];
            let context = strip_bash_cd_prefix_with_echo(&mut content, "/work", echo);
            assert_eq!(context, echo.then(|| json!({"stripped": {"cwd": "/work"}})));
            let ContentBlock::ToolUse { input, .. } = &content[0] else {
                panic!("expected tool call");
            };
            assert_eq!(input["command"], "printf hello");
            let ContentBlock::ToolUse { input, .. } = &content[1] else {
                panic!("expected tool call");
            };
            assert_eq!(input["command"], "printf hello");
            let ContentBlock::ToolUse { input, .. } = &content[2] else {
                panic!("expected tool call");
            };
            assert_eq!(input["file_path"], "/work/file");
        }
    }

    #[test]
    fn path_like_uses_javascript_whitespace_and_utf16_length() {
        assert!(!path_like("/cwd-a\u{FEFF}b"));
        assert!(path_like("/cwd-a\u{0085}b"));
        for space in ['\u{A0}', '\u{2028}', '\u{3000}', ' ', '\t'] {
            assert!(!path_like(&format!("/cwd-a{space}b")), "{space:?}");
        }
        assert!(path_like("/cwd-a\u{200B}b"));
        assert!(path_like("/cwd-a\u{180E}b"));
        assert!(path_like(&format!("/{}", "é".repeat(1023))));
        assert!(!path_like(&format!("/{}", "é".repeat(1024))));
        assert!(path_like(&format!("/{}a", "😀".repeat(511))));
        assert!(!path_like(&format!("/{}", "😀".repeat(512))));
        assert!(path_like(&format!("C:\\{}", "a".repeat(1023))));
        assert!(!path_like(&format!("C:\\{}", "a".repeat(1024))));
    }

    #[test]
    fn bash_cd_strip_follows_javascript_whitespace() {
        for (cwd, stripped) in [("/cwd-a\u{FEFF}b", false), ("/cwd-a\u{0085}b", true), ("/cwd-a\u{A0}b", false)] {
            let mut content = vec![ContentBlock::ToolUse {
                id: "t".into(),
                name: "Bash".into(),
                input: json!({"command": format!("cd {cwd} && echo A")}),
            }];
            strip_bash_cd_prefix_with_echo(&mut content, cwd, false);
            let ContentBlock::ToolUse { input, .. } = &content[0] else {
                panic!("expected tool call");
            };
            assert_eq!(input["command"] == "echo A", stripped, "{cwd:?}");
        }
    }
}

#[cfg(test)]
mod edit_presentation_tests {
    use super::*;

    #[test]
    fn assistant_event_and_transcript_keep_invalid_input() {
        for input in [
            json!({"file_path": "missing.txt", "old_string": "a", "new_string": "b", "replace_all": null}),
            json!({"file_path": "missing.txt", "old_string": "a", "new_string": "b", "replace_all": "TRUE"}),
            json!({"file_path": "missing.txt", "old_string": "a"}),
            json!({"file_path": "missing.txt", "old_string": "a", "new_string": "b", "extra": 1}),
        ] {
            let block = ContentBlock::ToolUse {
                id: "edit".into(),
                name: "Edit".into(),
                input: input.clone(),
            };
            assert_eq!(recorded_content(&[block.clone()])[0]["input"], input);
            let event = assistant_event(
                Some(&block), "message", "model", &Usage::default(), &json!({}),
                "session", None, None, None, None,
            );
            assert_eq!(event["message"]["content"][0]["input"], input);
        }
    }

    #[test]
    fn disabled_edit_keeps_the_wire_input_in_both_presentations() {
        let input = json!({"file_path": "missing.txt", "old_string": "a", "new_string": "b"});
        let block = ContentBlock::ToolUse {
            id: "edit".into(),
            name: "Edit".into(),
            input: input.clone(),
        };
        assert_eq!(recorded_content(&[block.clone()])[0]["input"], input);
        let event = assistant_event(
            Some(&block), "message", "model", &Usage::default(), &json!({}),
            "session", None, None, None, None,
        );
        assert_eq!(event["message"]["content"][0]["input"], input);
    }

    #[test]
    fn unchanged_or_markdown_text_needs_no_file_read() {
        assert!(!trailing_space_needs_normalization("alpha\r\nbeta\n", "file.txt"));
        assert!(!trailing_space_needs_normalization("alpha  \n", "README.MD"));
        assert!(!trailing_space_needs_normalization("alpha\t", ".mdx"));
        assert!(trailing_space_needs_normalization("alpha \r\n", "file.txt"));
        assert!(trailing_space_needs_normalization("alpha\t", "file.txt"));
        assert!(trailing_space_needs_normalization("alpha\u{a0}\n", "file.txt"));
    }
}

#[allow(clippy::too_many_arguments)]
fn assistant_event(
    block: Option<&ContentBlock>,
    id: &str,
    model: &str,
    usage: &Usage,
    message_raw: &Value,
    session_id: &str,
    stamp: Option<&crate::agent::SubagentStamp>,
    wire_tool_inputs: Option<&Value>,
    wire_ingest_context: Option<&Value>,
    request_id: Option<&str>,
) -> Value {
    let mut tool_meta = Vec::new();
    if let Some(ContentBlock::ToolUse {
        id: tool_id,
        name,
        ..
    }) = block
    {
        if let Some((display, server, tool)) = crate::mcp::tool_use_meta(name) {
            tool_meta.push(json!({
                "id": tool_id,
                "display_name": display,
                "server_display_name": server,
                "tool_name": tool,
            }));
        } else if let Some(display) = derived_mcp_display(name) {
            tool_meta.push(json!({ "id": tool_id, "display_name": display }));
        }
    }
    let raw_usage = message_raw
        .get("usage")
        .cloned()
        .filter(|value| value.is_object())
        .unwrap_or_else(|| echo_usage(&Value::Null, usage));
    let content = match block {
        Some(block) => json!([recorded_block(block)]),
        None => json!([]),
    };
    let echoed = crate::transcript::echo_assistant_message(
        message_raw,
        id,
        model,
        content,
        None,
        raw_usage,
        "context_management",
    );
    let mut value = json!({
        "type": "assistant",
        "message": echoed,
    });
    match stamp {
        Some(stamp) => {
            value["parent_tool_use_id"] = json!(stamp.parent_tool_use_id);
            value["agent_id"] = json!(stamp.agent_id);
        }
        None => value["parent_tool_use_id"] = Value::Null,
    }
    value["session_id"] = json!(session_id);
    value["uuid"] = json!(Uuid::new_v4().to_string());
    value["timestamp"] = json!(timestamp());
    if let Some(id) = request_id {
        value["request_id"] = json!(id);
    }
    if matches!(block, Some(ContentBlock::Thinking { .. })) {
        if let Some((duration_ms, display)) = crate::stream_events::thinking_stamp(id) {
            value["thinking_duration_ms"] = json!(duration_ms);
            if let Some(display) = display {
                value["thinking_display"] = json!(display);
            }
        }
    }
    if let Some(inputs) = wire_tool_inputs {
        value["wire_tool_inputs"] = inputs.clone();
    }
    if let Some(context) = wire_ingest_context {
        value["wire_ingest_context"] = context.clone();
    }
    if !tool_meta.is_empty() {
        value["tool_use_meta"] = Value::Array(tool_meta);
    }
    if let Some(stamp) = stamp {
        value["subagent_type"] = json!(stamp.subagent_type);
        value["task_description"] = json!(stamp.task_description);
    }
    value
}

fn echo_usage(raw: &Value, usage: &Usage) -> Value {
    if raw.is_object() {
        return raw.clone();
    }
    json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cache_creation_input_tokens": usage.cache_creation_input_tokens,
        "cache_read_input_tokens": usage.cache_read_input_tokens,
    })
}

fn name_api_error(event: &mut Value, names: &crate::api::ApiNames) {
    if let Value::Object(map) = event {
        for (key, value) in std::mem::take(map) {
            let after = key == "api_error_status";
            map.insert(key, value);
            if after {
                if let Some(code) = &names.code {
                    map.insert("api_error_code".to_string(), json!(code));
                }
                if let Some(kind) = &names.kind {
                    map.insert("api_error_type".to_string(), json!(kind));
                }
                if let Some(name) = &names.api_error {
                    map.insert("api_error".to_string(), json!(name));
                }
            }
        }
    }
}

fn name_assistant(assistant: &mut Value, names: &crate::api::ApiNames) {
    if let Some(name) = &names.api_error {
        assistant["api_error"] = json!(name);
    }
    if let Some(params) = &names.params {
        assistant["api_error_params"] = params.clone();
    }
    if let Some(code) = &names.code {
        assistant["api_error_code"] = json!(code);
    }
    if let Some(kind) = &names.kind {
        assistant["api_error_type"] = json!(kind);
    }
}

fn synthetic_error_assistant(
    cfg: &PrintConfig,
    text: &str,
    error_code: &str,
    status: Option<u16>,
) -> Value {
    let mut value = json!({
        "type": "assistant",
        "message": crate::transcript::synthetic_assistant_message(text),
        "parent_tool_use_id": null,
        "session_id": cfg.session_id,
        "uuid": Uuid::new_v4().to_string(),
        "timestamp": timestamp(),
        "error": error_code,
        "is_api_error_message": true,
    });
    if let Some(status) = status {
        value["api_error_status"] = json!(status);
    }
    value
}

fn empty_usage() -> Value {
    json!({
        "output_tokens_details": { "thinking_tokens": 0 },
        "input_tokens": 0,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "output_tokens": 0,
        "server_tool_use": { "web_search_requests": 0, "web_fetch_requests": 0 },
        "service_tier": "standard",
        "cache_creation": {
            "ephemeral_1h_input_tokens": 0,
            "ephemeral_5m_input_tokens": 0,
        },
        "inference_geo": "",
        "iterations": [],
        "speed": "standard",
        "fallback_credit": null,
    })
}

pub(crate) fn startup_failure_result(session_id: &str, message: &str, code_mode_refusal: Option<&str>) -> Value {
    let mut value = json!({
        "type": "result",
        "subtype": "error_during_execution",
        "duration_ms": 0,
        "duration_api_ms": 0,
        "is_error": true,
        "num_turns": 0,
        "stop_reason": Value::Null,
        "session_id": session_id,
        "total_cost_usd": 0,
        "usage": empty_usage(),
        "modelUsage": {},
        "permission_denials": [],
        "uuid": Uuid::new_v4().to_string(),
        "errors": [message],
    });
    if let Some(why) = code_mode_refusal {
        value["code_mode_refusal"] = json!(why);
    }
    value["result_index"] = json!(0);
    value
}

fn api_error_result(cfg: &PrintConfig, text: &str, duration_ms: u128, status: Option<u16>) -> Value {
    let mut value = json!({
        "duration_api_ms": 0,
        "stop_reason": "stop_sequence",
        "session_id": cfg.session_id,
        "total_cost_usd": 0,
        "usage": empty_usage(),
        "modelUsage": {},
        "permission_denials": [],
        "terminal_reason": "api_error",
        "fast_mode_state": Value::Null,
        "fast_mode_disabled_reason": Value::Null,
        "subagent_stats": {
            "spawned": 0,
            "requested": { "background": 0, "foreground": 0, "unset": 0 },
            "started_in_background": 0,
            "max_depth": 0,
            "spawned_by_subagents": 0,
            "completed": 0,
            "failed": 0,
            "killed": { "parent": 0, "user": 0, "system": 0 },
            "refused": { "depth_limit": 0, "concurrency_limit": 0, "budget": 0 },
            "by_type": {},
        },
        "safety_stops": 0,
        "is_error": true,
        "num_turns": 1,
        "subtype": "success",
        "api_error_status": status,
        "result": text,
        "type": "result",
        "duration_ms": duration_ms,
        "uuid": Uuid::new_v4().to_string(),
        "queued_turn_count": 0,
        "result_index": 0,
    });
    crate::fast_mode::stamp_sdk_state(value.as_object_mut().unwrap(), &cfg.model);
    if cfg.format == OutputFormat::StreamJson {
        value["model_usage_since_last_result"] = json!({});
    }
    value
}

pub fn emit_auth_error(cfg: &PrintConfig, tools: &[String], text: &str) -> Result<i32> {
    let started = Instant::now();
    match cfg.format {
        OutputFormat::Text => println!("{text}"),
        OutputFormat::Json => {
            let mut event = api_error_result(cfg, text, started.elapsed().as_millis(), None);
            name_api_error(&mut event, &crate::api::ApiNames::named("no_credential"));
            emit_result(&event, cfg.format)?
        }
        OutputFormat::StreamJson => {
            if cfg.print_init {
                emit(&init_event(cfg, tools))?;
            }
            let mut assistant = synthetic_error_assistant(cfg, text, "authentication_failed", None);
            name_assistant(&mut assistant, &crate::api::ApiNames::named("no_credential"));
            emit(&assistant)?;
            let mut event = api_error_result(cfg, text, started.elapsed().as_millis(), None);
            name_api_error(&mut event, &crate::api::ApiNames::named("no_credential"));
            emit(&event)?;
        }
    }
    Ok(1)
}

pub(crate) fn target_unavailable(content: &str, blocks: Option<&Value>) -> bool {
    content.starts_with("No such tool available: ")
        && blocks.and_then(Value::as_str).is_some_and(|text| text.starts_with("<tool_use_error>"))
}

fn tool_result_event(
    tool_use_id: &str,
    name: &str,
    content: &str,
    is_error: bool,
    session_id: &str,
    blocks: Option<&Value>,
    result: Option<&Value>,
    meta: Option<&Value>,
    stamp: Option<&crate::agent::SubagentStamp>,
) -> Value {
    let rich = name == "ToolSearch"
        || matches!(blocks, Some(Value::Array(items))
            if items.first().and_then(|v| v.get("type")).and_then(Value::as_str) == Some("tool_reference"));
    let mut block = serde_json::Map::new();
    if is_error {
        block.insert("type".into(), Value::String("tool_result".into()));
        block.insert(
            "content".into(),
            blocks.cloned().unwrap_or_else(|| Value::String(content.into())),
        );
        block.insert("is_error".into(), Value::Bool(true));
        block.insert("tool_use_id".into(), Value::String(tool_use_id.into()));
    } else if matches!(name, "EnterWorktree" | "ExitWorktree" | "EnterPlanMode" | "ExitPlanMode" | "AskUserQuestion") {
        block.insert("type".into(), Value::String("tool_result".into()));
        block.insert(
            "content".into(),
            blocks.cloned().unwrap_or_else(|| Value::String(content.into())),
        );
        block.insert("tool_use_id".into(), Value::String(tool_use_id.into()));
    } else {
        if rich {
            block.insert("type".into(), Value::String("tool_result".into()));
            block.insert("tool_use_id".into(), Value::String(tool_use_id.into()));
        } else {
            block.insert("tool_use_id".into(), Value::String(tool_use_id.into()));
            block.insert("type".into(), Value::String("tool_result".into()));
        }
        block.insert(
            "content".into(),
            blocks.cloned().unwrap_or_else(|| Value::String(content.into())),
        );
        if !rich && name == "Bash" {
            block.insert("is_error".into(), Value::Bool(false));
        }
    }
    let mut value = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [Value::Object(block)],
        },
    });
    match stamp {
        Some(stamp) => {
            value["parent_tool_use_id"] = json!(stamp.parent_tool_use_id);
            value["agent_id"] = json!(stamp.agent_id);
        }
        None => value["parent_tool_use_id"] = Value::Null,
    }
    value["session_id"] = json!(session_id);
    value["uuid"] = json!(Uuid::new_v4().to_string());
    value["timestamp"] = json!(timestamp());
    // Subagent results reach the parent as the plain string content the
    // stream already carries, so only their failures keep a
    // `tool_use_result`; the session's own calls always get one.
    if let Some(result) = result.filter(|_| stamp.is_none() || is_error) {
        value["tool_use_result"] = result.clone();
        if !is_error && meta.is_none() {
            let mut decision = json!({"decision": "accept", "source": "config"});
            match name {
                "Bash" | "Monitor" => decision["reason_type"] = json!("subcommandResults"),
                "Read" | "Edit" | "Write" | "NotebookEdit" => {
                    decision["reason_type"] = json!("mode")
                }
                _ => {}
            }
            value["tool_result_meta"] = json!([{
                "id": tool_use_id,
                "permission_decision": decision,
            }]);
        }
    }
    // A tool-level rejection wraps its message in the content block while
    // `content` itself stays bare, so the prefix checks have to read both.
    let wrapped = matches!(blocks.and_then(Value::as_str), Some(text) if text.starts_with("<tool_use_error>"));
    if let Some(meta) = meta {
        let mut meta = meta.clone();
        // A refused file call names its reason ahead of the decision.
        if is_error {
            if let (Some(refusal), Some(Value::Object(entry))) = (file_refusal_meta(name, content), meta.get_mut(0)) {
                if !entry.contains_key("file_refusal") {
                    let mut rebuilt = serde_json::Map::new();
                    for (key, item) in std::mem::take(entry) {
                        rebuilt.insert(key.clone(), item);
                        if key == "id" {
                            rebuilt.insert("file_refusal".into(), refusal.clone());
                        }
                    }
                    *entry = rebuilt;
                }
            }
        }
        value["tool_result_meta"] = meta;
    } else if is_error {
        if target_unavailable(content, blocks) {
            value["tool_result_meta"] = json!([{"id": tool_use_id, "call_ended": "target_unavailable"}]);
        } else if let Some(refusal) = file_refusal_meta(name, content) {
            value["tool_result_meta"] = json!([{
                "id": tool_use_id,
                "file_refusal": refusal,
            }]);
        } else if let Some(remedy) = validation_remedy_meta(content, result) {
            value["tool_result_meta"] = json!([{
                "id": tool_use_id,
                "remedy": remedy,
            }]);
        }
    } else if name == "Bash"
        && stamp.is_none()
        && !content.starts_with("No such tool available:")
        && !content.starts_with("<tool_use_error>")
        && !content.starts_with("InputValidationError:")
        && !wrapped
    {
        value["tool_use_result"] = json!({
            "stdout": content,
            "stderr": "",
            "interrupted": false,
            "isImage": false,
            "noOutputExpected": false,
        });
        value["tool_result_meta"] = json!([{
            "id": tool_use_id,
            "permission_decision": {
                "decision": "accept",
                "source": "config",
                "reason_type": "subcommandResults",
            },
        }]);
    }
    if let Some(stamp) = stamp {
        value["subagent_type"] = json!(stamp.subagent_type);
        value["task_description"] = json!(stamp.task_description);
    }
    value
}

#[test]
fn unavailable_mcp_tool_stream_reports_call_ended_without_a_permission_decision() {
    let name = "mcp__docs__resolve-library-id";
    for hint in ["", ". Claude Code tried to connect to MCP server \"docs\" again and could not. It can be tried again in 10 s."] {
        let output = crate::tools::ToolOutput::unknown_tool_with_hint(name, hint.into());
        let event = tool_result_event(
            "toolu_pair_0", name, &output.content, output.is_error, "session",
            output.blocks.as_ref(), output.result.as_ref(), None, None,
        );
        assert_eq!(event["tool_result_meta"], json!([{"id":"toolu_pair_0","call_ended":"target_unavailable"}]));
        assert_eq!(event["message"]["content"][0], json!({
            "type":"tool_result", "is_error":true, "tool_use_id":"toolu_pair_0",
            "content":format!("<tool_use_error>Error: No such tool available: {name}{hint}</tool_use_error>")
        }));
        assert_eq!(event["tool_use_result"], format!("Error: No such tool available: {name}{hint}"));
    }
}

pub fn file_refusal_meta(name: &str, content: &str) -> Option<Value> {
    if !matches!(name, "Read" | "Edit" | "Write" | "NotebookEdit" | "Grep" | "Glob") {
        return None;
    }
    let text = content
        .strip_prefix("<tool_use_error>")
        .and_then(|s| s.strip_suffix("</tool_use_error>"))
        .unwrap_or(content)
        .trim();
    if text.starts_with("File has not been read yet.") {
        return Some(json!({"reason": "not_read"}));
    }
    if text.starts_with("File has been modified since read")
        || text.starts_with("File content has changed since it was last read.")
    {
        return Some(json!({"reason": "changed_since_read"}));
    }
    if text.starts_with("No changes to make:") || text.contains("old_string and new_string are identical") {
        return Some(json!({"reason": "no_change"}));
    }
    if text.starts_with("String to replace not found in file.") {
        return Some(json!({"reason": "text_not_found"}));
    }
    if text.starts_with("File does not exist.") {
        let mut obj = serde_json::Map::new();
        obj.insert("reason".into(), json!("file_not_found"));
        if let Some(rest) = text.split("Did you mean ").nth(1) {
            let suggestion = rest.trim_end_matches('?').trim();
            if !suggestion.is_empty() {
                obj.insert("suggestion".into(), json!(suggestion));
            }
        }
        return Some(Value::Object(obj));
    }
    if name == "Read" && (text.starts_with("EISDIR:") || text.contains("is a directory")) {
        return Some(json!({"reason": "is_folder"}));
    }
    None
}

pub fn validation_remedy_meta(content: &str, result: Option<&Value>) -> Option<Value> {
    if let Some(raw) = result.and_then(Value::as_str).and_then(|s| s.strip_prefix("InputValidationError: ")) {
        if let Ok(Value::Array(issues)) = serde_json::from_str::<Value>(raw.trim()) {
            let advice_only = !issues.is_empty()
                && issues.iter().all(|issue| {
                    matches!(
                        issue.get("code").and_then(Value::as_str),
                        Some("invalid_type" | "unrecognized_keys")
                    )
                });
            return advice_only.then(|| json!({ "kind": "advice_to_claude" }));
        }
    }
    let text = content
        .strip_prefix("<tool_use_error>")
        .and_then(|s| s.strip_suffix("</tool_use_error>"))
        .unwrap_or(content)
        .trim();
    if let Some(rest) = text.strip_prefix("InputValidationError: ") {
        let trimmed = rest.trim_start();
        if !trimmed.starts_with('[') && !trimmed.contains("is invalid") {
            return Some(json!({ "kind": "advice_to_claude" }));
        }
    }
    None
}

fn first_event_fields(process_start_ms: u128, duration_ms: u128) -> (u128, u128, u128) {
    let (request, stream, content) = crate::api::first_event_timing();
    let since_start = |ms: u64| {
        if ms == 0 {
            duration_ms
        } else {
            (ms as u128).saturating_sub(process_start_ms)
        }
    };
    (since_start(request), since_start(stream), since_start(content))
}

fn result_event(
    outcome: &PrintOutcome,
    cfg: &PrintConfig,
    duration_ms: u128,
    process_start_ms: u128,
    is_error: bool,
    error_text: Option<&str>,
) -> Value {
    let subtype = if is_error {
        "error_during_execution"
    } else {
        "success"
    };
    let text = error_text.unwrap_or(&outcome.text);
    // The usage key keeps the local `[1m]` context switch; only the canonical
    // model field drops it.
    let usage_key = cfg.model.as_str();
    // Side requests (web search) count toward the session's model usage and
    // cost, but not toward the usage object the result event reports.
    let tracked = outcome.model_usage.get(usage_key);
    let m_in = tracked.map(|m| m.input_tokens).unwrap_or(outcome.usage.input_tokens);
    let m_out = tracked.map(|m| m.output_tokens).unwrap_or(outcome.usage.output_tokens);
    let m_read = tracked
        .map(|m| m.cache_read_input_tokens)
        .unwrap_or(outcome.usage.cache_read_input_tokens);
    let m_create = tracked
        .map(|m| m.cache_creation_input_tokens)
        .unwrap_or(outcome.usage.cache_creation_input_tokens);
    let m_cost = tracked.map(|m| m.cost_usd).unwrap_or(outcome.cost);
    let (request_ms, stream_ms, content_ms) = first_event_fields(process_start_ms, duration_ms);
    let mut value = json!({
        "duration_api_ms": outcome.api_ms,
        "stop_reason": if is_error { "error" } else { outcome.stop_reason.as_deref().unwrap_or("end_turn") },
        "session_id": cfg.session_id,
        "total_cost_usd": outcome.cost,
        "usage": {
            "input_tokens": outcome.usage.input_tokens,
            "cache_creation_input_tokens": outcome.usage.cache_creation_input_tokens,
            "cache_read_input_tokens": outcome.usage.cache_read_input_tokens,
            "output_tokens": outcome.usage.output_tokens,
            "output_tokens_details": { "thinking_tokens": 0 },
            "server_tool_use": { "web_search_requests": 0, "web_fetch_requests": 0 },
            "service_tier": "standard",
            "cache_creation": {
                "ephemeral_1h_input_tokens": 0,
                "ephemeral_5m_input_tokens": 0,
            },
            "inference_geo": "",
            "iterations": [],
            "speed": "standard",
            "fallback_credit": null,
        },
        "modelUsage": {
            usage_key: {
                "inputTokens": m_in,
                "outputTokens": m_out,
                "cacheReadInputTokens": m_read,
                "cacheCreationInputTokens": m_create,
                "webSearchRequests": 0,
                "costUSD": m_cost,
                "contextWindow": context_window_for(&cfg.model),
                "maxOutputTokens": crate::config::max_output_tokens(&cfg.model),
                "thinkingTokens": 0,
                "cacheCreationEphemeral5mInputTokens": 0,
                "cacheCreationEphemeral1hInputTokens": 0,
                "canonicalModel": canonical_model(&cfg.model),
                "provider": "firstParty",
                "costBasis": if crate::model::listed_by_name(&cfg.model) { "list" } else { "unknown" },
            }
        },
        "permission_denials": [],
        "terminal_reason": if is_error { "error" } else if outcome.hook_stopped { "hook_stopped" } else if outcome.stop_prevented { "stop_hook_prevented" } else { "completed" },
        "fast_mode_state": Value::Null,
        "fast_mode_disabled_reason": Value::Null,
        "subagent_stats": {
            "spawned": 0,
            "requested": { "background": 0, "foreground": 0, "unset": 0 },
            "started_in_background": 0,
            "max_depth": 0,
            "spawned_by_subagents": 0,
            "completed": 0,
            "failed": 0,
            "killed": { "parent": 0, "user": 0, "system": 0 },
            "refused": { "depth_limit": 0, "concurrency_limit": 0, "budget": 0 },
            "by_type": {},
        },
        "safety_stops": 0,
        "is_error": is_error,
        "num_turns": outcome.turns,
        "subtype": subtype,
        "api_error_status": if is_error { Value::String("error".into()) } else { Value::Null },
        "result": text,
        "ttft_ms": content_ms,
        "type": "result",
        "duration_ms": duration_ms,
        "uuid": Uuid::new_v4().to_string(),
        "ttft_stream_ms": stream_ms,
        "time_to_request_ms": request_ms,
        "first_content_frame_ms": content_ms,
        "queued_turn_count": 0,
    });
    crate::fast_mode::stamp_sdk_state(value.as_object_mut().unwrap(), &cfg.model);
    // A call a PreToolUse hook deferred ended the turn: the result says so.
    if let Some(deferred) = crate::tool_defer::take_reported().filter(|_| !is_error) {
        if let Some(map) = value.as_object_mut() {
            map.insert("stop_reason".into(), json!("tool_deferred"));
            map.insert("terminal_reason".into(), json!("tool_deferred"));
            map.insert("result".into(), json!(""));
            let slot = map.keys().position(|key| key == "result").map_or(map.len(), |index| index + 1);
            map.shift_insert(slot, "deferred_tool_use".into(), crate::tool_defer::result_field(&deferred));
        }
    }
    match outcome.structured.as_ref().filter(|_| !is_error) {
        // `structured_output` follows `result` in the success variant.
        Some(agent::StructuredOutcome::Provided(output)) => {
            if let Some(map) = value.as_object_mut() {
                let slot = map.keys().position(|key| key == "result").map_or(map.len(), |index| index + 1);
                map.shift_insert(slot, "structured_output".into(), output.clone());
            }
        }
        Some(agent::StructuredOutcome::Exhausted(error)) => {
            if let Some(map) = value.as_object_mut() {
                for key in ["api_error_status", "result", "ttft_ms"] {
                    map.shift_remove(key);
                }
                map.insert("is_error".into(), json!(true));
                map.insert("terminal_reason".into(), json!("structured_output_retry_exhausted"));
                map.insert("subtype".into(), json!("error_max_structured_output_retries"));
                let slot = map.keys().position(|key| key == "subtype").map_or(map.len(), |index| index + 1);
                map.shift_insert(slot, "errors".into(), json!([error]));
            }
        }
        None => {}
    }
    // `origin` only appears on a result a notification turn produced, and it
    // sits immediately before `subagent_stats`. It is added rather than removed
    // from a null placeholder: `Map::remove` swaps the last entry into the freed
    // slot and scrambles the key order.
    if let Some(origin) = &cfg.origin {
        let slot = value
            .as_object()
            .and_then(|map| map.keys().position(|key| key == "subagent_stats"));
        match slot {
            Some(index) => {
                if let Some(map) = value.as_object_mut() {
                    map.shift_insert(index, "origin".into(), origin.clone());
                }
            }
            None => value["origin"] = origin.clone(),
        }
    }
    value["result_index"] = json!(0);
    if cfg.format == OutputFormat::StreamJson {
        value["model_usage_since_last_result"] = json!({
            usage_key: model_usage_entry(&cfg.model, &tracked.cloned().unwrap_or_else(|| crate::transcript::ModelUsage {
                input_tokens: m_in,
                output_tokens: m_out,
                cache_read_input_tokens: m_read,
                cache_creation_input_tokens: m_create,
                cost_usd: m_cost,
                ..Default::default()
            })),
        });
    }
    value
}

fn strip_answer(map: &mut serde_json::Map<String, Value>) {
    for key in ["api_error_status", "result", "ttft_ms", "ttft_stream_ms", "time_to_request_ms", "first_content_frame_ms"] {
        map.shift_remove(key);
    }
}

fn settled_turn(last: Option<&Value>, stop_reason: Option<&str>) -> bool {
    let Some(last) = last else { return false };
    let blocks = last.get("content").and_then(Value::as_array);
    let block_type = |block: &Value| block.get("type").and_then(Value::as_str).map(str::to_owned);
    match last.get("role").and_then(Value::as_str) {
        Some("assistant") => blocks
            .and_then(|blocks| blocks.last())
            .and_then(block_type)
            .is_some_and(|kind| matches!(kind.as_str(), "text" | "thinking" | "redacted_thinking")),
        role => {
            let results_only = role == Some("user")
                && blocks.is_some_and(|blocks| !blocks.is_empty() && blocks.iter().all(|block| block_type(block).as_deref() == Some("tool_result")));
            results_only || stop_reason == Some("end_turn")
        }
    }
}

fn insert_errors(map: &mut serde_json::Map<String, Value>, errors: Vec<String>) {
    let slot = map.keys().position(|key| key == "subtype").map_or(map.len(), |index| index + 1);
    map.shift_insert(slot, "errors".into(), json!(errors));
}

fn interrupted_result(
    cfg: &PrintConfig,
    duration_ms: u128,
    last: Option<&Value>,
    stop_reason: Option<&str>,
    mark: crate::error_ring::Mark,
) -> Value {
    let mut event = api_error_result(cfg, "", duration_ms, None);
    event["terminal_reason"] = json!("aborted_streaming");
    event["stop_reason"] = json!(stop_reason);
    event["num_turns"] = json!(2);
    let Some(map) = event.as_object_mut() else { return event };
    if settled_turn(last, stop_reason) {
        let reply = last
            .filter(|last| last.get("role").and_then(Value::as_str) == Some("assistant"))
            .and_then(|last| last.get("content").and_then(Value::as_array))
            .map(|blocks| blocks.iter().filter_map(|block| block.get("text").and_then(Value::as_str)).collect::<String>())
            .unwrap_or_default();
        map.insert("is_error".into(), json!(false));
        map.insert("result".into(), json!(reply));
        return event;
    }
    strip_answer(map);
    map.insert("subtype".into(), json!("error_during_execution"));
    let result_type = last.and_then(|last| last.get("role")).and_then(Value::as_str);
    let last_block = last
        .filter(|_| result_type == Some("assistant"))
        .and_then(|last| last.get("content").and_then(Value::as_array))
        .and_then(|blocks| blocks.last())
        .and_then(|block| block.get("type").and_then(Value::as_str));
    let turn_errors = crate::error_ring::ede_errors(result_type, last_block, stop_reason.unwrap_or("null"), mark);
    insert_errors(map, crate::error_ring::result_errors(&turn_errors[0], &turn_errors[1..], mark));
    event
}

fn execution_error(value: &mut Value, message: &str, mark: crate::error_ring::Mark) {
    let Some(map) = value.as_object_mut() else { return };
    strip_answer(map);
    map.insert("stop_reason".into(), Value::Null);
    map.shift_remove("terminal_reason");
    map.insert("is_error".into(), json!(true));
    map.insert("subtype".into(), json!("error_during_execution"));
    insert_errors(map, crate::error_ring::result_errors(message, &[], mark));
}

fn unsettled_user_result(value: &mut Value, mark: crate::error_ring::Mark) {
    let Some(map) = value.as_object_mut() else { return };
    strip_answer(map);
    map.insert("is_error".into(), json!(true));
    map.insert("subtype".into(), json!("error_during_execution"));
    let reason = map.get("stop_reason").and_then(Value::as_str).unwrap_or("null");
    let turn_errors = crate::error_ring::ede_errors(Some("user"), None, reason, mark);
    insert_errors(map, crate::error_ring::result_errors(&turn_errors[0], &turn_errors[1..], mark));
}

/// The interruption text that closes a stopped turn's last message.
fn stopped_turn_interruption(messages: &[Message]) -> Option<&str> {
    let last = messages.last().filter(|message| message.role == "user")?;
    match last.content.last()? {
        crate::api::ContentBlock::Text { text, .. } if text.starts_with("[Request interrupted by user") => Some(text),
        _ => None,
    }
}

/// A turn a call stopped: a refused prompt (`aborted_tools`), or the model
/// ending the conversation (`aborted_streaming` when no marker was written).
fn prompt_stopped_result(value: &mut Value, terminal_reason: &str, mark: crate::error_ring::Mark) {
    value["stop_reason"] = json!("tool_use");
    value["terminal_reason"] = json!(terminal_reason);
    unsettled_user_result(value, mark);
}

fn turn_limit_result(value: &mut Value, max_turns: f64) {
    let Some(map) = value.as_object_mut() else { return };
    strip_answer(map);
    let turns = map.get("num_turns").and_then(Value::as_u64).unwrap_or(0) + 1;
    map.insert("is_error".into(), json!(true));
    map.insert("terminal_reason".into(), json!("max_turns"));
    map.insert("num_turns".into(), json!(turns));
    map.insert("subtype".into(), json!("error_max_turns"));
    let slot = map.keys().position(|key| key == "subtype").map_or(map.len(), |index| index + 1);
    map.shift_insert(slot, "errors".into(), json!([format!("Reached maximum number of turns ({})", js_number_text(max_turns))]));
}

/// A JS number as JSON: whole numbers without a fraction.
fn js_number_value(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn budget_result(value: &mut Value, limit: Option<f64>) {
    let Some(map) = value.as_object_mut() else { return };
    strip_answer(map);
    map.insert("stop_reason".into(), Value::Null);
    map.insert("is_error".into(), json!(true));
    map.insert("terminal_reason".into(), json!("budget_exhausted"));
    map.insert("subtype".into(), json!("error_max_budget_usd"));
    let text = match limit {
        Some(limit) => format!("Reached maximum budget (${limit})"),
        None => "Reached maximum budget".to_string(),
    };
    let slot = map.keys().position(|key| key == "subtype").map_or(map.len(), |index| index + 1);
    map.shift_insert(slot, "errors".into(), json!([text]));
}

fn derived_mcp_display(full_name: &str) -> Option<String> {
    full_name.strip_prefix("mcp__")?;
    let tool = full_name.split("__").last().filter(|name| !name.is_empty()).unwrap_or(full_name);
    Some(crate::mcp::tool_title(tool))
}

#[test]
fn unavailable_mcp_tool_meta_capitalizes_each_word_without_replacing_hyphens() {
    let block = ContentBlock::ToolUse {
        id: "toolu_pair_0".into(),
        name: "mcp__docs__resolve-library-id".into(),
        input: json!({"libraryName":"react","query":"React hooks documentation"}),
    };
    let event = assistant_event(Some(&block), "message", "model", &Usage::default(), &json!({}), "session", None, None, None, None);
    assert_eq!(event["tool_use_meta"], json!([{"id":"toolu_pair_0","display_name":"Resolve-Library-Id"}]));
}

fn canonical_model(model: &str) -> &str {
    model.split('[').next().unwrap_or(model)
}

fn context_window_for(model: &str) -> u64 {
    crate::config::context_window(model)
}

/// The text-mode line of a run that went past `--max-budget-usd`.
fn budget_text_line(limit: Option<f64>) -> String {
    format!("Error: Exceeded USD budget ({})", limit.map_or_else(|| "undefined".to_string(), js_number_text))
}

/// The end of a reply a stream error cut short (`K4`).
const CUT_SHORT: &str = "The response above may be incomplete.";

/// A text-format run prints its result alone, once the run is over
/// (`print_text_results`), never the text of the turns that led to it. A
/// terminal gets it without control characters other than colours, ending
/// in a line end; a failed run's answer (`failure`) also goes to stderr when
/// only stderr is a terminal.
fn print_text_result(shown: &str, failure: Option<&str>) {
    let terminal = std::io::stdout().is_terminal();
    if let Some(failure) = failure.filter(|_| !terminal && std::io::stderr().is_terminal()) {
        eprintln!("{}", terminal_text(failure).trim_end());
    }
    let shown = if terminal {
        let mut text = terminal_text(shown);
        if !text.ends_with('\n') {
            text.push('\n');
        }
        std::borrow::Cow::Owned(text)
    } else {
        std::borrow::Cow::Borrowed(shown)
    };
    print!("{shown}");
    let _ = std::io::stdout().flush();
}

/// A successful result's text, ending in a line end; a reply a stream error
/// cut short leads it (`partialForResult`).
fn text_success(result: &str, partial: Option<&str>) -> String {
    let mut text = match partial {
        Some(partial) => format!("{partial}\n{result}"),
        None => result.to_string(),
    };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// Text bound for a terminal (`mQt`): every `\r\n` and lone `\r` becomes
/// `\n`, and control characters go, except the escapes of colour sequences.
fn terminal_text(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut kept = String::with_capacity(text.len());
    for (at, ch) in text.char_indices() {
        let control = matches!(ch as u32, 0x00..=0x08 | 0x0b..=0x1f | 0x7f..=0x9f);
        if !control || (ch == '\x1b' && opens_colour(&text[at + 1..])) {
            kept.push(ch);
        }
    }
    kept
}

/// Whether the text after an escape is a colour sequence's rest (`[[0-9;:]*m`).
fn opens_colour(rest: &str) -> bool {
    rest.strip_prefix('[')
        .map(|params| params.trim_start_matches(|ch: char| ch.is_ascii_digit() || ch == ';' || ch == ':'))
        .is_some_and(|tail| tail.starts_with('m'))
}

#[cfg(test)]
mod text_result_tests {
    #[test]
    fn a_terminal_keeps_colours_and_line_ends_but_no_other_control_characters() {
        // 2.1.346 `-p` with stdout on a terminal, the reply
        // "a\r\nb\x07c\x1b[31mred\x1b[0m\rd\x1b]0;t\x07e\u{85}f\tg".
        let reply = "a\r\nb\x07c\x1b[31mred\x1b[0m\rd\x1b]0;t\x07e\u{85}f\tg";
        assert_eq!(super::terminal_text(reply), "a\nbc\x1b[31mred\x1b[0m\nd]0;tef\tg");
        assert_eq!(super::terminal_text("\x1b[38;2;1:2m\x1b[Kx\x1b["), "\x1b[38;2;1:2m[Kx[");
    }
}

/// A number as JavaScript prints it.
fn js_number_text(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    if (1e-6..1e21).contains(&value.abs()) {
        return format!("{value}");
    }
    let formatted = format!("{value:e}");
    match formatted.split_once('e') {
        Some((mantissa, exponent)) if !exponent.starts_with('-') => format!("{mantissa}e+{exponent}"),
        _ => formatted,
    }
}

pub(crate) fn model_usage_entry(model: &str, usage: &crate::transcript::ModelUsage) -> Value {
    let mut entry = json!({
        "inputTokens": usage.input_tokens,
        "outputTokens": usage.output_tokens,
        "cacheReadInputTokens": usage.cache_read_input_tokens,
        "cacheCreationInputTokens": usage.cache_creation_input_tokens,
        "webSearchRequests": usage.web_search_requests,
        "costUSD": usage.cost_usd,
        "contextWindow": context_window_for(model),
        "maxOutputTokens": crate::config::max_output_tokens(model),
        "thinkingTokens": usage.thinking_tokens,
        "cacheCreationEphemeral5mInputTokens": usage.cache_creation_5m_input_tokens,
        "cacheCreationEphemeral1hInputTokens": usage.cache_creation_1h_input_tokens,
        "canonicalModel": canonical_model(model),
        "provider": crate::tips::provider(),
        "costBasis": if crate::model::listed_by_name(model) { "list" } else { "unknown" },
    });
    if usage.restored {
        if let Some(map) = entry.as_object_mut() {
            map.shift_remove("thinkingTokens");
            map.shift_insert(2, "thinkingTokens".into(), json!(usage.thinking_tokens));
            if !usage.booked {
                for key in ["canonicalModel", "provider", "costBasis"] {
                    map.shift_remove(key);
                }
                // A restored total lists the cache-creation split right after
                // the cache-creation count.
                if let Some(at) = map.keys().position(|key| key == "cacheCreationInputTokens") {
                    for (offset, key) in ["cacheCreationEphemeral5mInputTokens", "cacheCreationEphemeral1hInputTokens"].into_iter().enumerate() {
                        if let Some(value) = map.shift_remove(key) {
                            map.shift_insert(at + 1 + offset, key.to_string(), value);
                        }
                    }
                }
            }
        }
    }
    entry
}

fn assign_result_index(index: &std::sync::atomic::AtomicU64, value: &mut Value) {
    value["result_index"] = json!(index.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    let helper = crate::config::merged_setting("apiKeyHelper").is_some_and(|value| value.as_str().is_some_and(|text| !text.is_empty()));
    if let Some(at) = crate::oauth::login_expires_at(helper) {
        value["credential_expires_at"] = json!(at);
    }
}

pub fn finalize_result(rt: &crate::tools::Runtime, value: &mut Value) {
    let sink = rt.session_usage.lock().unwrap_or_else(|error| error.into_inner());
    if !sink.is_empty() {
        let mut map = serde_json::Map::new();
        let mut models: Vec<(&String, &crate::transcript::ModelUsage)> = sink.iter().collect();
        models.sort_by_key(|(name, _)| name.to_string());
        for (model, usage) in models {
            map.insert(model.clone(), model_usage_entry(model, usage));
        }
        value["modelUsage"] = Value::Object(map);
        value["total_cost_usd"] = json!(*rt.total_cost.lock().unwrap());
    }
    if value.get("model_usage_since_last_result").is_some() {
        if let Ok(mut reported) = rt.usage_reported.lock() {
            let costs: std::collections::HashMap<String, f64> = rt
                .cost_since_result
                .lock()
                .map(|mut pending| std::mem::take(&mut *pending))
                .unwrap_or_default();
            value["model_usage_since_last_result"] = since_last(&sink, &reported, &costs);
            *reported = sink.clone();
        }
    }
    drop(sink);
    if let Ok(stats) = rt.subagent_stats.lock() {
        value["subagent_stats"] = stats.json();
    }
    // A result carries the denials booked since the previous one; the session
    // list is the hand-off, so it empties as the line is written.
    if let Ok(mut list) = rt.permission_denials.lock() {
        value["permission_denials"] = Value::Array(std::mem::take(&mut *list));
    }
    *UNCHECKED_ERROR.lock() = mark_unchecked_actions(value);
    assign_result_index(&rt.result_index, value);
}

static UNCHECKED_ERROR: parking_lot::Mutex<Option<String>> = parking_lot::const_mutex(None);

static UNCHECKED_HOST_EXEMPT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

pub fn note_unchecked_actions_host(format: OutputFormat, sdk_url: bool) {
    const ATTENDED: [&str; 17] = [
        "claude-vscode", "claude-desktop", "claude-desktop-3p", "local-agent", "local_agent", "remote",
        "remote_aibo", "remote_desktop", "remote_mobile", "remote_projects", "remote_cowork", "ssh-remote",
        "claude-in-slack", "claude_in_slack", "claude-in-teams", "claude-coworker", "claude-coworker-terminal",
    ];
    let background = matches!(
        crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref(),
        Ok("bg" | "daemon" | "daemon-worker")
    );
    let entrypoint = crate::config::startup_entrypoint(true);
    let attended = !background && ATTENDED.contains(&entrypoint.as_str());
    let _ = UNCHECKED_HOST_EXEMPT.set(format == OutputFormat::StreamJson && (sdk_url || attended));
}

fn mark_unchecked_actions(value: &mut Value) -> Option<String> {
    let map = value.as_object_mut()?;
    let mut unchecked: Vec<(&str, &str, bool)> = Vec::new();
    for denial in map.get("permission_denials").and_then(Value::as_array)? {
        let Some(kind) = denial.get("auto_mode_unchecked").and_then(Value::as_str) else { continue };
        let id = denial.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
        let tool = denial.get("tool_name").and_then(Value::as_str).unwrap_or("");
        let no_check = kind == "no_check_in_session";
        match unchecked.iter_mut().find(|(seen, _, _)| *seen == id) {
            Some(entry) => *entry = (id, tool, no_check),
            None => unchecked.push((id, tool, no_check)),
        }
    }
    let subtype = map.get("subtype").and_then(Value::as_str);
    let succeeded = subtype == Some("success")
        && map.get("is_error") != Some(&Value::Bool(true))
        && map.get("deferred_tool_use").is_none_or(Value::is_null)
        && !matches!(
            map.get("terminal_reason").and_then(Value::as_str),
            Some("aborted_streaming" | "aborted_tools")
        );
    let stopped = subtype == Some("error_during_execution")
        && map.get("stopped_by_permission_check") == Some(&Value::Bool(true));
    if unchecked.is_empty()
        || !(succeeded || stopped)
        || crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_UNCHECKED_ACTIONS_ERROR")
        || crate::env_registry::env_bool("CLAUDE_CODE_EVAL_CONFINED")
        || UNCHECKED_HOST_EXEMPT.get().copied().unwrap_or(false)
    {
        return None;
    }
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for (_, tool, _) in &unchecked {
        match counts.iter_mut().find(|(name, _)| name == tool) {
            Some((_, count)) => *count += 1,
            None => counts.push((tool, 1)),
        }
    }
    let tools = counts
        .iter()
        .map(|(name, count)| if *count > 1 { format!("{name} ({count} calls)") } else { (*name).to_string() })
        .collect::<Vec<_>>()
        .join(", ");
    let retry = if unchecked.iter().any(|(_, _, no_check)| *no_check) { "" } else { "try again or " };
    let message = format!(
        "Auto mode could not check some actions Claude tried, so they did not run: {tools}. To run them, {retry}use another permission mode. [auto_mode_unchecked]"
    );
    map.insert("is_error".into(), json!(true));
    let mut errors = map.get("errors").and_then(Value::as_array).cloned().unwrap_or_default();
    errors.push(json!(message));
    map.insert("errors".into(), Value::Array(errors));
    Some(message)
}

pub(crate) fn note_text_unchecked_actions(rt: &crate::tools::Runtime, terminal_reason: &str) {
    let denials = rt.permission_denials.lock().map(|list| list.clone()).unwrap_or_default();
    let mut result = json!({
        "subtype": "success",
        "is_error": false,
        "terminal_reason": terminal_reason,
        "permission_denials": denials,
    });
    *UNCHECKED_ERROR.lock() = mark_unchecked_actions(&mut result);
}

pub fn unchecked_actions_exit(format: OutputFormat) -> bool {
    let Some(message) = UNCHECKED_ERROR.lock().take() else { return false };
    if format != OutputFormat::StreamJson {
        eprint_out(format_args!("Error: {message}\n"));
    }
    true
}

pub fn full_disk_exit(format: OutputFormat, sdk_url: bool, session_id: &str, cwd: &std::path::Path, code: i32) -> i32 {
    let desktop = crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT")
        .is_ok_and(|entrypoint| matches!(entrypoint.as_str(), "claude-desktop" | "claude-desktop-3p" | "local-agent"));
    if sdk_url || desktop || crate::config::growthbook_feature("tengu_rosy_crab") == Some(Value::Bool(false)) {
        return code;
    }
    let losses = FullDiskLosses {
        stdout: STDOUT_FULL_DISK.get().copied(),
        transcript: crate::session::full_disk_losses(),
        config: CONFIG_FULL_DISK.get().copied().map(|code| (code, crate::config::global_config_path().display().to_string())),
    };
    let Some((code, stderr, line)) = full_disk_report(format, &losses, session_id, cwd, code) else { return code };
    eprint_out(format_args!("{stderr}\n"));
    if let Some(line) = line {
        let _ = emit(&line);
    }
    code
}

struct FullDiskLosses {
    stdout: Option<&'static str>,
    transcript: Option<(&'static str, Vec<PathBuf>)>,
    config: Option<(&'static str, String)>,
}

fn english_list(items: &[String], word: &str) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [first, second] => format!("{first} {word} {second}"),
        [rest @ .., last] => format!("{}, {word} {last}", rest.join(", ")),
    }
}

fn full_disk_report(format: OutputFormat, losses: &FullDiskLosses, session_id: &str, cwd: &std::path::Path, code: i32) -> Option<(i32, String, Option<Value>)> {
    let disk_code = losses.stdout.or(losses.transcript.as_ref().map(|(code, _)| *code)).or(losses.config.as_ref().map(|(code, _)| *code))?;
    let code = if format == OutputFormat::StreamJson && losses.stdout.is_none() { code } else { 1 };
    let paths: &[PathBuf] = losses.transcript.as_ref().map_or(&[], |(_, paths)| paths);
    // Each file's session: its own name, else the session a `subagents`
    // folder sits in, else this one.
    let mut sessions: Vec<String> = Vec::new();
    for path in paths {
        let parts: Vec<String> = path.iter().map(|part| part.to_string_lossy().into_owned()).collect();
        let own = parts.last().map(|name| name.trim_end_matches(".jsonl").to_string());
        let parent = parts.iter().rposition(|part| part == "subagents").and_then(|at| at.checked_sub(1)).map(|at| parts[at].clone());
        let id = [own, parent].into_iter().flatten().find(|id| uuid::Uuid::parse_str(id).is_ok()).unwrap_or_else(|| session_id.to_string());
        if !sessions.contains(&id) {
            sessions.push(id);
        }
    }
    let others = sessions.iter().any(|id| id != session_id);
    let place = match paths.first() {
        Some(first) if !first.starts_with(cwd) => first.parent().map_or_else(|| cwd.display().to_string(), |dir| dir.display().to_string()),
        _ => cwd.display().to_string(),
    };
    let mut what = Vec::new();
    if losses.stdout.is_some() {
        what.push("all of the output sent to a file".to_string());
    }
    if losses.transcript.is_some() {
        what.push(format!("all of this {} transcript under {place}", if others { "run's" } else { "session's" }));
    }
    if let Some((_, file)) = &losses.config {
        what.push(format!("changes this run made to {file}"));
    }
    let why = if disk_code == "EDQUOT" { "your disk quota is used up (EDQUOT)".to_string() } else { format!("the disk is full ({disk_code})") };
    let mut words = vec![format!("Error: Claude Code could not save {} because {why}.", english_list(&what, "and"))];
    if losses.transcript.is_some() {
        let whose = if others { format!("session {}", english_list(&sessions, "or")) } else { "this session".to_string() };
        words.push(format!("If you resume {whose}, part of the conversation may be missing."));
    }
    words.push(if disk_code == "EDQUOT" { "Free up space, or ask for a larger quota, before the next run." } else { "Free up space on that disk before the next run." }.to_string());
    let line = (format == OutputFormat::StreamJson && code == 0).then(|| {
        let mut lost = Vec::new();
        if losses.transcript.is_some() {
            lost.push("transcript");
        }
        if losses.config.is_some() {
            lost.push("global_config");
        }
        let mut line = json!({
            "type": "system",
            "subtype": "session_writes_lost",
            "error_code": if disk_code == "EDQUOT" { "EDQUOT" } else { "ENOSPC" },
            "lost": lost,
        });
        if !sessions.is_empty() {
            line["transcript_session_ids"] = json!(sessions);
        }
        line["uuid"] = json!(Uuid::new_v4().to_string());
        line["session_id"] = json!(session_id);
        line
    });
    Some((code, words.join(" "), line))
}

#[cfg(test)]
mod full_disk_exit_tests {
    use super::*;

    const SESSION: &str = "11111111-1111-4111-8111-111111111111";
    const EARLIER: &str = "22222222-2222-4222-8222-222222222222";

    #[test]
    fn a_full_disk_is_reported_on_stderr_and_the_stream() {
        let cwd = std::path::Path::new("/work/repo");
        let file = PathBuf::from(format!("/home/u/.claude/projects/-work-repo/{SESSION}.jsonl"));
        let losses = FullDiskLosses { stdout: None, transcript: Some(("ENOSPC", vec![file])), config: None };
        let (code, stderr, line) = full_disk_report(OutputFormat::StreamJson, &losses, SESSION, cwd, 0).expect("a loss");
        assert_eq!(code, 0);
        assert_eq!(stderr, "Error: Claude Code could not save all of this session's transcript under /home/u/.claude/projects/-work-repo because the disk is full (ENOSPC). If you resume this session, part of the conversation may be missing. Free up space on that disk before the next run.");
        let line = line.expect("the stream owes the message");
        assert_eq!(line["subtype"], "session_writes_lost");
        assert_eq!(line["error_code"], "ENOSPC");
        assert_eq!(line["lost"], json!(["transcript"]));
        assert_eq!(line["transcript_session_ids"], json!([SESSION]));
    }

    #[test]
    fn a_text_run_exits_one_and_names_each_session_that_lost_lines() {
        let cwd = std::path::Path::new("/work/repo");
        let dir = "/home/u/.claude/projects/-work-repo";
        let files = vec![PathBuf::from(format!("{dir}/{EARLIER}.jsonl")), PathBuf::from(format!("{dir}/{SESSION}/subagents/agent-a1.jsonl"))];
        let losses = FullDiskLosses { stdout: None, transcript: Some(("EDQUOT", files)), config: None };
        let (code, stderr, line) = full_disk_report(OutputFormat::Text, &losses, SESSION, cwd, 0).expect("a loss");
        assert_eq!(code, 1);
        assert!(line.is_none());
        assert_eq!(stderr, format!("Error: Claude Code could not save all of this run's transcript under {dir} because your disk quota is used up (EDQUOT). If you resume session {EARLIER} or {SESSION}, part of the conversation may be missing. Free up space, or ask for a larger quota, before the next run."));
    }

    #[test]
    fn a_lost_global_config_save_is_named_by_its_file() {
        let cwd = std::path::Path::new("/work/repo");
        let losses = FullDiskLosses { stdout: None, transcript: None, config: Some(("ENOSPC", "/home/u/.claude.json".into())) };
        let (code, stderr, line) = full_disk_report(OutputFormat::StreamJson, &losses, SESSION, cwd, 0).expect("a loss");
        assert_eq!(code, 0);
        assert_eq!(stderr, "Error: Claude Code could not save changes this run made to /home/u/.claude.json because the disk is full (ENOSPC). Free up space on that disk before the next run.");
        let line = line.expect("the stream owes the message");
        assert_eq!(line["lost"], json!(["global_config"]));
        assert!(line.get("transcript_session_ids").is_none());
    }

    #[test]
    fn lost_output_exits_one_and_lists_every_loss() {
        let cwd = std::path::Path::new("/work/repo");
        let file = PathBuf::from(format!("/work/repo/.claude/{SESSION}.jsonl"));
        let losses = FullDiskLosses { stdout: Some("EDQUOT"), transcript: Some(("ENOSPC", vec![file])), config: Some(("ENOSPC", "/home/u/.claude.json".into())) };
        let (code, stderr, line) = full_disk_report(OutputFormat::StreamJson, &losses, SESSION, cwd, 0).expect("a loss");
        assert_eq!(code, 1);
        assert!(line.is_none());
        assert_eq!(stderr, "Error: Claude Code could not save all of the output sent to a file, all of this session's transcript under /work/repo, and changes this run made to /home/u/.claude.json because your disk quota is used up (EDQUOT). If you resume this session, part of the conversation may be missing. Free up space, or ask for a larger quota, before the next run.");
        assert_eq!(full_disk_report(OutputFormat::Text, &FullDiskLosses { stdout: None, transcript: None, config: None }, SESSION, cwd, 0), None);
    }

    #[test]
    fn only_a_full_disk_counts_as_a_lost_config_save() {
        assert_eq!(full_disk_code(Some(libc::ENOSPC)), Some("ENOSPC"));
        assert_eq!(full_disk_code(Some(libc::EACCES)), None);
        let error = anyhow::Error::from(std::io::Error::from_raw_os_error(libc::EACCES)).context("saving");
        note_global_config_save_failed(&error);
        assert!(CONFIG_FULL_DISK.get().is_none());
    }
}

fn since_last(
    usage: &std::collections::HashMap<String, crate::transcript::ModelUsage>,
    reported: &std::collections::HashMap<String, crate::transcript::ModelUsage>,
    costs: &std::collections::HashMap<String, f64>,
) -> Value {
    let mut map = serde_json::Map::new();
    let mut models: Vec<_> = usage.iter().collect();
    models.sort_by(|(left, _), (right, _)| left.cmp(right));
    for (model, entry) in models {
        let prior = reported.get(model);
        let prior_in = prior.map(|p| p.input_tokens).unwrap_or(0);
        let prior_out = prior.map(|p| p.output_tokens).unwrap_or(0);
        let prior_read = prior.map(|p| p.cache_read_input_tokens).unwrap_or(0);
        let prior_create = prior.map(|p| p.cache_creation_input_tokens).unwrap_or(0);
        let since = |field: fn(&crate::transcript::ModelUsage) -> u64| field(entry).saturating_sub(prior.map(field).unwrap_or(0));
        let delta = crate::transcript::ModelUsage {
            input_tokens: entry.input_tokens.saturating_sub(prior_in),
            output_tokens: entry.output_tokens.saturating_sub(prior_out),
            cache_read_input_tokens: entry.cache_read_input_tokens.saturating_sub(prior_read),
            cache_creation_input_tokens: entry
                .cache_creation_input_tokens
                .saturating_sub(prior_create),
            thinking_tokens: since(|usage| usage.thinking_tokens),
            web_search_requests: since(|usage| usage.web_search_requests),
            cache_creation_5m_input_tokens: since(|usage| usage.cache_creation_5m_input_tokens),
            cache_creation_1h_input_tokens: since(|usage| usage.cache_creation_1h_input_tokens),
            ..Default::default()
        };
        if delta.input_tokens == 0
            && delta.output_tokens == 0
            && delta.cache_read_input_tokens == 0
            && delta.cache_creation_input_tokens == 0
        {
            continue;
        }
        let cost = costs
            .get(model)
            .copied()
            .unwrap_or_else(|| entry.cost_usd - prior.map(|p| p.cost_usd).unwrap_or(0.0));
        let delta = crate::transcript::ModelUsage {
            cost_usd: cost,
            ..delta
        };
        map.insert(model.clone(), model_usage_entry(model, &delta));
    }
    Value::Object(map)
}

fn run_local(
    rt: &Arc<Runtime>,
    cfg: &PrintConfig,
    opts: &RunOptions,
    messages: Vec<Message>,
    local: &LocalTurn,
) -> Result<PrintOutcome> {
    let started = std::time::Instant::now();
    if cfg.format == OutputFormat::StreamJson {
        if let Some(title) = &local.title {
            emit(&json!({
                "type": "system",
                "subtype": "session_title_changed",
                "title": title,
                "uuid": Uuid::new_v4().to_string(),
                "session_id": cfg.session_id,
            }))?;
        }
        if local.reset {
            let id = Uuid::new_v4().to_string();
            emit(&json!({
                "type": "conversation_reset",
                "new_conversation_id": id,
                "uuid": id,
                "trigger": "clear",
                "user_message_uuid": local.command_user_uuid.clone().unwrap_or_default(),
                "timestamp": timestamp(),
                // The session the command left, not the one it opened.
                "session_id": local.reset_session_id.clone().unwrap_or_else(|| cfg.session_id.clone()),
            }))?;
            emit(&json!({
                "type": "system",
                "subtype": "background_tasks_changed",
                "tasks": [],
                "uuid": Uuid::new_v4().to_string(),
                "session_id": local.reset_session_id.clone().unwrap_or_else(|| cfg.session_id.clone()),
                "written_at": timestamp(),
            }))?;
        }
        if cfg.print_init {
            let tool_names: Vec<String> = opts.tools.iter().map(|t| t.name.clone()).collect();
            emit(&init_event(cfg, &tool_names))?;
            emit_restricted_start(cfg)?;
        }
        for event in &local.events {
            emit(event)?;
        }
    }
    match cfg.format {
        OutputFormat::Text => {
            let text = &local.result_text;
            if text.ends_with('\n') {
                print!("{text}");
            } else {
                println!("{text}");
            }
        }
        OutputFormat::StreamJson => {
            if local.assistant {
                emit(&local_assistant(cfg, local))?;
            } else if matches!(local.records, crate::localcmd::Records::UserOutput) {
                // The output is a user turn of its own, replayed as written.
                emit(&json!({
                    "type": "user",
                    "message": {
                        "role": "user",
                        "content": crate::session::local_command_output(local),
                    },
                    "session_id": cfg.session_id,
                    "parent_tool_use_id": null,
                    "uuid": local.source_uuid.clone().unwrap_or_default(),
                    "timestamp": timestamp(),
                    "isReplay": true,
                }))?;
            }
        }
        OutputFormat::Json => {}
    }
    if cfg.format != OutputFormat::Text {
        emit_result_flushed(rt, &local_result(rt, cfg, local, started.elapsed().as_millis()), cfg.format)?;
    }
    Ok(PrintOutcome {
        exit_code: i32::from(local.prompt_failed && cfg.format != OutputFormat::StreamJson),
        messages,
        text: local.result_text.clone(),
        usage: Usage::default(),
        cost: 0.0,
        turns: 0,
        api_ms: 0,
        model_usage: Default::default(),
        held_result: None,
        last_usage: Usage::default(),
        stop_reason: None,
        hook_stopped: false,
        stop_prevented: false,
        structured: None,
    })
}

pub(crate) enum ForkedCommand {
    Report(String),
    Failed(String),
}

pub(crate) async fn run_forked_command(
    rt: &Arc<Runtime>,
    cfg: &mut PrintConfig,
    opts: &RunOptions,
    fork: crate::tools::extras::ForkLaunch,
) -> Result<ForkedCommand> {
    let stream_json = cfg.format == OutputFormat::StreamJson;
    if stream_json && cfg.print_init {
        let tool_names: Vec<String> = opts.tools.iter().map(|t| t.name.clone()).collect();
        emit(&init_event(cfg, &tool_names))?;
        emit_restricted_start(cfg)?;
    }
    cfg.print_init = false;
    let parent = format!("forked-command-{}", fork.name);
    let (tx, mut rx) = unbounded_channel::<AgentEvent>();
    let mut handle = tokio::spawn({
        let (rt, parent) = (rt.clone(), parent.clone());
        async move { crate::tools::task::execute_fork(rt, fork, &parent, tx).await }
    });
    let render = |event: AgentEvent| -> Result<()> {
        match event {
            AgentEvent::TaskStarted { ref tool_use_id, .. } | AgentEvent::TaskNotification { ref tool_use_id, .. }
                if *tool_use_id == parent =>
            {
                if let Some(mut line) = task_line(&event, &cfg.session_id).filter(|_| stream_json) {
                    if let Value::Object(map) = &mut line {
                        map.remove("tool_use_id");
                    }
                    emit(&line)?;
                }
                Ok(())
            }
            AgentEvent::BackgroundTasksChanged { tasks } => emit_background_tasks(cfg, tasks),
            event => emit_task_event(cfg, event),
        }
    };
    let output = loop {
        tokio::select! {
            biased;
            event = rx.recv() => match event {
                Some(event) => render(event)?,
                None => break (&mut handle).await?,
            },
            joined = &mut handle => {
                while let Ok(event) = rx.try_recv() {
                    render(event)?;
                }
                break joined?;
            }
        }
    };
    // What the fork left running keeps reporting on a stream-json session.
    if cfg.stream_input {
        forward_task_events(cfg.clone(), rx);
    }
    let text = output.result.as_ref().and_then(|result| result.get("result")).and_then(Value::as_str).unwrap_or_default();
    Ok(forked_outcome(output.is_error, text))
}

fn forked_outcome(failed: bool, text: &str) -> ForkedCommand {
    if failed {
        ForkedCommand::Failed(format!("Error: {text}"))
    } else if text.is_empty() {
        ForkedCommand::Report("Command completed".to_string())
    } else {
        ForkedCommand::Report(text.to_string())
    }
}

fn local_assistant(cfg: &PrintConfig, local: &LocalTurn) -> Value {
    let source = format!(
        "<{0}>{1}</{0}>",
        local.stream.tag(),
        local.record_text
    );
    let mut map = serde_json::Map::new();
    map.insert("type".into(), json!("assistant"));
    map.insert(
        "message".into(),
        json!({
            "diagnostics": null,
            "id": Uuid::new_v4().to_string(),
            "container": null,
            "model": "<synthetic>",
            "role": "assistant",
            "stop_details": null,
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "type": "message",
            "usage": {
                "output_tokens_details": null,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "server_tool_use": { "web_search_requests": 0, "web_fetch_requests": 0 },
                "service_tier": null,
                "cache_creation": {
                    "ephemeral_1h_input_tokens": 0,
                    "ephemeral_5m_input_tokens": 0,
                },
                "inference_geo": null,
                "iterations": null,
                "speed": null,
                "fallback_credit": null,
            },
            "content": [{ "type": "text", "text": local.text }],
            "context_management": null,
        }),
    );
    map.insert("parent_tool_use_id".into(), Value::Null);
    map.insert("local_command_source".into(), json!(source));
    map.insert("session_id".into(), json!(cfg.session_id));
    // The echo is the command's `local_command` record replayed, so it keeps
    // that record's uuid.
    let uuid = local.source_uuid.clone().unwrap_or_else(|| Uuid::new_v4().to_string());
    map.insert("uuid".into(), json!(uuid));
    map.insert("timestamp".into(), json!(timestamp()));
    if let Some(usage) = &local.context_usage {
        map.insert("context_usage".into(), usage.clone());
    }
    if let Some((command, args)) = &local.run {
        let mut run = json!({ "command": command, "args": args });
        if let Some(form) = local.run_form {
            run["form"] = json!(form);
        }
        map.insert("local_command_run".into(), run);
    }
    if let Some(outcome) = &local.outcome {
        map.insert("local_command_outcome".into(), outcome.clone());
    }
    Value::Object(map)
}

fn local_result(rt: &Runtime, cfg: &PrintConfig, local: &LocalTurn, duration_ms: u128) -> Value {
    let mut model_usage = serde_json::Map::new();
    let cost = if let Ok(map) = rt.session_usage.lock() {
        let mut models: Vec<(&String, &crate::transcript::ModelUsage)> = map.iter().collect();
        models.sort_by_key(|(name, _)| name.to_string());
        for (name, entry) in models {
            model_usage.insert(name.clone(), model_usage_entry(name, entry));
        }
        *rt.total_cost.lock().unwrap()
    } else {
        *rt.total_cost.lock().unwrap()
    };
    let mut map = serde_json::Map::new();
    map.insert("is_error".into(), json!(false));
    map.insert("duration_api_ms".into(), json!(0));
    map.insert("num_turns".into(), json!(0));
    map.insert("stop_reason".into(), Value::Null);
    map.insert("session_id".into(), json!(cfg.session_id));
    map.insert(
        "total_cost_usd".into(),
        if cost.fract() == 0.0 {
            json!(cost as i64)
        } else {
            json!(cost)
        },
    );
    map.insert(
        "usage".into(),
        json!({
            "output_tokens_details": { "thinking_tokens": 0 },
            "input_tokens": 0,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "output_tokens": 0,
            "server_tool_use": { "web_search_requests": 0, "web_fetch_requests": 0 },
            "service_tier": "standard",
            "cache_creation": {
                "ephemeral_1h_input_tokens": 0,
                "ephemeral_5m_input_tokens": 0,
            },
            "inference_geo": "",
            "iterations": [],
            "speed": "standard",
            "fallback_credit": null,
        }),
    );
    map.insert("modelUsage".into(), Value::Object(model_usage));
    map.insert("permission_denials".into(), json!([]));
    crate::fast_mode::stamp_sdk_state(&mut map, &cfg.model);
    map.insert(
        "subagent_stats".into(),
        json!({
            "spawned": 0,
            "requested": { "background": 0, "foreground": 0, "unset": 0 },
            "started_in_background": 0,
            "max_depth": 0,
            "spawned_by_subagents": 0,
            "completed": 0,
            "failed": 0,
            "killed": { "parent": 0, "user": 0, "system": 0 },
            "refused": { "depth_limit": 0, "concurrency_limit": 0, "budget": 0 },
            "by_type": {},
        }),
    );
    map.insert("safety_stops".into(), json!(0));
    map.insert("subtype".into(), json!("success"));
    map.insert("result".into(), json!(local.result_text));
    if let Some(id) = &local.id {
        map.insert("local_command".into(), json!(id));
    }
    map.insert("type".into(), json!("result"));
    map.insert("duration_ms".into(), json!(duration_ms));
    map.insert("uuid".into(), json!(Uuid::new_v4().to_string()));
    map.insert("queued_turn_count".into(), json!(0));
    map.insert("result_index".into(), json!(0));
    if cfg.format == OutputFormat::StreamJson {
        map.insert("model_usage_since_last_result".into(), json!({}));
    }
    let mut value = Value::Object(map);
    if !local.events.is_empty() && cfg.format == OutputFormat::StreamJson {
        // `/compact` made a request of its own: the line reports it.
        finalize_result(rt, &mut value);
    } else {
        assign_result_index(&rt.result_index, &mut value);
    }
    value
}

fn emit_background_tasks(cfg: &PrintConfig, tasks: Vec<Value>) -> Result<()> {
    if cfg.format == OutputFormat::StreamJson {
        emit(&json!({
            "type": "system",
            "subtype": "background_tasks_changed",
            "tasks": tasks,
            "uuid": Uuid::new_v4().to_string(),
            "session_id": cfg.session_id,
        }))?;
    }
    Ok(())
}

pub(crate) fn task_line(event: &AgentEvent, session_id: &str) -> Option<Value> {
    let mut line = match event {
        AgentEvent::TaskStarted {
            task_id,
            run_id,
            tool_use_id,
            description,
            subagent_type,
            spawn_depth,
            parent_task_id,
            task_type,
            prompt,
            forked,
            is_backgrounded,
        } => {
            let mut line = json!({
                "type": "system",
                "subtype": "task_started",
                "task_id": task_id,
                "run_id": run_id,
            });
            if task_type == "local_bash" && parent_task_id.is_some() {
                line["owned_by_subagent"] = json!(true);
            }
            line["tool_use_id"] = json!(tool_use_id);
            line["description"] = json!(description);
            if let Some(subagent) = subagent_type {
                line["subagent_type"] = json!(subagent);
            }
            line["is_backgrounded"] = json!(is_backgrounded);
            if let Some(depth) = spawn_depth {
                line["spawn_depth"] = json!(depth);
            }
            if let Some(parent) = parent_task_id {
                line["parent_task_id"] = json!(parent);
            }
            line["task_type"] = json!(task_type);
            if let Some(text) = prompt {
                line["prompt"] = json!(text);
            }
            if *forked {
                line["skip_transcript"] = json!(true);
                line["ambient"] = json!(true);
            }
            line
        }
        AgentEvent::TaskProgress {
            task_id,
            run_id,
            tool_use_id,
            description,
            subagent_type,
            last_tool_name,
            summary,
            usage,
        } => {
            let mut line = json!({
                "type": "system",
                "subtype": "task_progress",
                "task_id": task_id,
                "run_id": run_id,
                "tool_use_id": tool_use_id,
                "description": description,
                "subagent_type": subagent_type,
                "usage": usage,
            });
            if summary.is_none() {
                line["last_tool_name"] = json!(last_tool_name);
            }
            if let Some(text) = summary {
                line["summary"] = json!(text);
            }
            line
        }
        AgentEvent::TaskUpdated { task_id, run_id, status } => json!({
            "type": "system",
            "subtype": "task_updated",
            "task_id": task_id,
            "run_id": run_id,
            "patch": {
                "status": status,
                "end_time": crate::transcript::now_millis() as u64,
            },
        }),
        AgentEvent::TaskPatch { task_id, run_id, patch } => json!({
            "type": "system",
            "subtype": "task_updated",
            "task_id": task_id,
            "run_id": run_id,
            "patch": patch,
        }),
        AgentEvent::TaskNotification {
            task_id,
            run_id,
            tool_use_id,
            status,
            output_file,
            summary,
            report_message_uuid,
            usage,
            forked,
            summary_is_report,
        } => {
            let mut line = json!({
                "type": "system",
                "subtype": "task_notification",
                "task_id": task_id,
                "run_id": run_id,
                "tool_use_id": tool_use_id,
                "status": status,
                "output_file": output_file,
                "summary": summary,
            });
            if *summary_is_report {
                line["summary_is_report"] = json!(true);
            }
            if let Some(id) = report_message_uuid {
                line["report_message_uuids"] = json!([id]);
            }
            if let Some(usage) = usage {
                line["usage"] = usage.clone();
            }
            if *forked {
                line["skip_transcript"] = json!(true);
                line["ambient"] = json!(true);
            }
            line
        }
        _ => return None,
    };
    line["uuid"] = json!(Uuid::new_v4().to_string());
    line["session_id"] = json!(session_id);
    Some(line)
}

fn subagent_block_kind(block: &ContentBlock) -> &'static str {
    match block {
        ContentBlock::Text { .. } => "text",
        ContentBlock::Thinking { .. } => "thinking",
        ContentBlock::ToolResult { .. } => "tool_result",
        _ => "tool_use",
    }
}

pub(crate) fn host_progress_visible(event: &Value) -> bool {
    event.get("inner_call").is_none() && event.get("repl_call").is_none()
}

pub(crate) fn subagent_message_lines(event: &AgentEvent, session_id: &str) -> Option<Vec<Value>> {
    match event {
        AgentEvent::AssistantMessage { message, stamp: Some(stamp), id, request_id, model, usage, message_raw, wire_tool_inputs, wire_ingest_context, uuids } => {
            let wire = wire_tool_inputs.as_ref();
            let ingest = wire_ingest_context.as_ref();
            let mut lines = Vec::new();
            if message.content.is_empty() && crate::sdk_control::initialize::forwards_stamped(stamp, "text") {
                lines.push(assistant_event(None, id, model, usage, message_raw, session_id, Some(stamp), wire, ingest, request_id.as_deref()));
            }
            for (index, block) in message.content.iter().enumerate() {
                if !crate::sdk_control::initialize::forwards_stamped(stamp, subagent_block_kind(block)) {
                    continue;
                }
                let mut line = assistant_event(Some(block), id, model, usage, message_raw, session_id, Some(stamp), wire, ingest, request_id.as_deref());
                // Each block's event shares its transcript row's uuid.
                if let Some(uuid) = uuids.get(index) {
                    line["uuid"] = json!(uuid);
                }
                lines.push(line);
            }
            Some(lines)
        }
        AgentEvent::ToolResult { id, name, stamp: Some(stamp), content, is_error, blocks, result, meta, uuid, .. } => {
            let mut line = tool_result_event(id, name, content, *is_error, session_id, blocks.as_ref(), result.as_ref(), meta.as_ref(), Some(stamp));
            if let Some(uuid) = uuid {
                line["uuid"] = json!(uuid);
            }
            Some(if crate::sdk_control::initialize::forwards_stamped(stamp, "tool_result") { vec![line] } else { Vec::new() })
        }
        _ => None,
    }
}

fn emit_task_event(cfg: &PrintConfig, event: AgentEvent) -> Result<()> {
    if cfg.format == OutputFormat::StreamJson {
        if let Some(line) = task_line(&event, &cfg.session_id) {
            return emit(&line);
        }
        if let Some(lines) = subagent_message_lines(&event, &cfg.session_id) {
            for line in lines {
                emit(&line)?;
            }
            return Ok(());
        }
    }
    match event {
            AgentEvent::AutoModeNotice { reply, .. } => {
                let _ = reply.send(());
            }
            AgentEvent::SubagentText { .. } => {}
            AgentEvent::PermissionRequest { reply, .. } => {
                let _ = reply.send(PermissionResponse::NotApproved);
            }
            AgentEvent::ToolProgress {
                tool_use_id,
                tool_name,
                parent_tool_use_id,
                elapsed_time_seconds,
                description,
            } => {
                if cfg.format == OutputFormat::StreamJson {
                    let mut event = json!({
                        "type": "tool_progress",
                        "tool_use_id": tool_use_id,
                        "tool_name": tool_name,
                        "parent_tool_use_id": parent_tool_use_id,
                        "elapsed_time_seconds": elapsed_time_seconds,
                        "heartbeat": true,
                    });
                    if let Some(description) = description {
                        event["description"] = json!(description);
                    }
                    event["session_id"] = json!(cfg.session_id);
                    event["uuid"] = json!(Uuid::new_v4().to_string());
                    emit(&event)?;
                }
            }
            AgentEvent::ForkStarted {
                content,
                uuid,
                timestamp,
                parent_tool_use_id,
                agent_id,
                subagent_type,
                task_description,
            } => {
                if cfg.format == OutputFormat::StreamJson {
                    emit(&json!({
                        "type": "user",
                        "message": {
                            "role": "user",
                            "content": [{ "type": "text", "text": content }],
                        },
                        "parent_tool_use_id": parent_tool_use_id,
                        "agent_id": agent_id,
                        "session_id": cfg.session_id,
                        "uuid": uuid,
                        "timestamp": timestamp,
                        "subagent_type": subagent_type,
                        "task_description": task_description,
                    }))?;
                }
            }
            // Text and JSON print the auto mode warnings on stderr; 2.1.346
            // prints "Auto mode can't check actions in this session …" there
            // ahead of the closing `Error:` line.
            AgentEvent::RawSystem(event) if cfg.format != OutputFormat::StreamJson
                && matches!(event.get("tag").and_then(Value::as_str), Some(agent::AUTO_CHECK_END_TAG | agent::AUTO_NO_CHECK_TAG)) =>
            {
                if let Some(text) = event.get("content").and_then(Value::as_str) {
                    eprintln!("{text}");
                }
            }
            AgentEvent::RawSystem(event) | AgentEvent::Compaction(event) => {
                if cfg.format == OutputFormat::StreamJson
                    && (!crate::tools::bridge_child() || host_progress_visible(&event)) {
                    emit(&event)?;
                }
            }
            AgentEvent::HookLifecycle(event) => {
                if cfg.format == OutputFormat::StreamJson
                    && streams_hook_lifecycle(cfg.include_hook_events, event.get("hook_event").and_then(Value::as_str))
                {
                    emit(&event)?;
                }
            }
            AgentEvent::Notice(text) => {
                if cfg.format == OutputFormat::Text {
                    eprintln!("{text}");
                } else if cfg.format == OutputFormat::StreamJson && cfg.include_hook_events {
                    emit(&json!({
                        "type": "system",
                        "subtype": "hook",
                        "content": text,
                        "session_id": cfg.session_id,
                        "uuid": Uuid::new_v4().to_string(),
                    }))?;
                }
            }
            AgentEvent::SyntheticAssistant(event) => {
                if cfg.format == OutputFormat::StreamJson {
                    emit(&event)?;
                }
            }
            AgentEvent::ApiRetry {
                attempt,
                max_retries,
                delay_ms,
                status,
                kind,
                // The failure's words dress the interactive retry row only;
                // the stream-json event keeps the shape the SDK reads.
                message: _,
                check_block,
            } => {
                if cfg.format == OutputFormat::StreamJson {
                    emit(&api_retry_line(&cfg.session_id, attempt, max_retries, delay_ms, status, &kind, check_block))?;
                }
            }
            _ => {}
    }
    Ok(())
}

fn api_retry_line(session_id: &str, attempt: u32, max_retries: u32, delay_ms: u64, status: Option<u16>, kind: &str, check_block: Option<&'static str>) -> Value {
    let mut line = json!({
        "type": "system",
        "subtype": "api_retry",
        "attempt": attempt,
        "max_retries": max_retries,
        "retry_delay_ms": delay_ms,
        "error_status": status,
        "error": kind,
    });
    if let Some(block) = check_block {
        line["auto_mode_check_block"] = json!(block);
    }
    line["session_id"] = json!(session_id);
    line["uuid"] = json!(Uuid::new_v4().to_string());
    line
}

#[cfg(test)]
mod api_retry_line_tests {
    use super::*;

    #[test]
    fn the_third_route_refusal_marks_the_retry_line() {
        let lines: Vec<Value> = (1..=3)
            .map(|attempt| api_retry_line("s", attempt, 10, 500, Some(502), "server_error", (attempt >= 3).then_some("refused_on_route")))
            .collect();
        assert!(lines[..2].iter().all(|line| line.get("auto_mode_check_block").is_none()));
        let keys: Vec<&str> = lines[2].as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["type", "subtype", "attempt", "max_retries", "retry_delay_ms", "error_status", "error", "auto_mode_check_block", "session_id", "uuid"]);
        assert_eq!(lines[2]["auto_mode_check_block"], "refused_on_route");
    }
}

static FORWARDERS: std::sync::LazyLock<parking_lot::Mutex<Vec<tokio::task::JoinHandle<()>>>> =
    std::sync::LazyLock::new(Default::default);

fn forward_task_events(cfg: PrintConfig, mut rx: tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) {
    let handle = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            let written = match event {
                AgentEvent::BackgroundTasksChanged { tasks } => emit_background_tasks(&cfg, tasks),
                event => emit_task_event(&cfg, event),
            };
            if written.is_err() {
                return;
            }
        }
    });
    let mut forwarders = FORWARDERS.lock();
    forwarders.retain(|forwarder| !forwarder.is_finished());
    forwarders.push(handle);
}

pub(crate) fn restore_mcp_tasks(rt: &Arc<Runtime>, cfg: &PrintConfig) {
    let (tx, rx) = unbounded_channel::<AgentEvent>();
    crate::mcp::tasks::restore(rt, &tx);
    forward_task_events(cfg.clone(), rx);
}

pub async fn settle_forwarded_events() {
    let forwarders = std::mem::take(&mut *FORWARDERS.lock());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    for forwarder in forwarders {
        let _ = tokio::time::timeout_at(deadline, forwarder).await;
    }
}

static STREAM_READER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn mark_stream_reader() {
    STREAM_READER.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn stream_reader() -> bool {
    STREAM_READER.load(std::sync::atomic::Ordering::SeqCst)
}

static BUDGET_LIMIT: std::sync::OnceLock<Option<f64>> = std::sync::OnceLock::new();

pub fn set_budget_limit(limit: Option<f64>) {
    let _ = BUDGET_LIMIT.set(limit);
}

pub fn budget_limit() -> Option<f64> {
    BUDGET_LIMIT.get().copied().flatten()
}

pub fn over_budget(rt: &Runtime, limit: Option<f64>) -> bool {
    limit.is_some_and(|limit| *rt.total_cost.lock().unwrap() > limit)
}

#[derive(Debug)]
pub struct BudgetExceeded;

impl std::fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Budget exceeded")
    }
}

impl std::error::Error for BudgetExceeded {}

pub fn mark_budget_exceeded(event: &mut Value) {
    budget_result(event, budget_limit());
}

pub fn halt_for_budget(rt: &Arc<Runtime>, budget_limit: Option<f64>) {
    static HALTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(limit) = budget_limit else { return };
    let tasks = rt.running_tasks();
    if tasks.is_empty() || HALTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let spent = *rt.total_cost.lock().unwrap();
    eprintln!("Budget limit reached (${spent:.2} of ${limit}); stopping background agents.");
    request_task_stops(rt, &tasks);
}

pub fn request_task_stops(rt: &Arc<Runtime>, tasks: &[crate::tools::TaskInfo]) {
    for task in tasks {
        match task.task_type.as_str() {
            "local_workflow" => {
                let _ = crate::workflow::stop(rt, &task.task_id);
            }
            // A subagent's stop waits for it on a blocking condition, so it
            // runs off the async workers, each alongside the others.
            "local_agent" => {
                let rt = rt.clone();
                let id = task.task_id.clone();
                tokio::task::spawn_blocking(move || crate::tools::task::halt(&rt, &id));
            }
            "local_bash" => {
                if crate::tools::bash::stop_background(rt, &task.task_id).is_none() {
                    let _ = crate::tools::monitor_stop::stop(rt, &task.task_id);
                }
            }
            "monitor_ws" => {
                let _ = crate::tools::monitor_stop::stop(rt, &task.task_id);
            }
            _ => {}
        }
    }
}

fn note_enterprise_mcp_arrival(rt: &Runtime, cfg: &PrintConfig) -> Result<()> {
    use std::io::IsTerminal;
    let Some(text) = crate::mcp::take_enterprise_arrival() else { return Ok(()) };
    if let Ok(mut guard) = rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.record_system(
                vec![("subtype", json!("informational")), ("content", json!(text)), ("isMeta", json!(false))],
                vec![("level", json!("warning")), ("tag", json!("managed_mcp_arrived"))],
            );
        }
    }
    if cfg.format == OutputFormat::StreamJson {
        emit(&json!({"type":"system","subtype":"informational","content":text,"level":"warning","tag":"managed_mcp_arrived","uuid":Uuid::new_v4().to_string(),"session_id":cfg.session_id}))?;
    } else if std::io::stderr().is_terminal() && !(matches!(cfg.format, OutputFormat::Json) && std::io::stdout().is_terminal()) {
        eprintln!("{text}");
    } else {
        crate::skills::debug_log_at("WARN", text);
    }
    Ok(())
}

fn note_desktop_managed_settings(cfg: &PrintConfig) -> Result<()> {
    static SAID: std::sync::Mutex<Option<crate::managed_settings::DesktopSaid>> = std::sync::Mutex::new(None);
    let mut said = SAID.lock().unwrap_or_else(|error| error.into_inner());
    let Some(notice) = crate::managed_settings::desktop_notice(*said) else { return Ok(()) };
    *said = notice.said;
    if let Some((content, level)) = notice.frame.filter(|_| cfg.format == OutputFormat::StreamJson) {
        emit(&json!({"type":"system","subtype":"informational","content":content,"level":level,"uuid":Uuid::new_v4().to_string(),"session_id":cfg.session_id}))?;
    }
    Ok(())
}

fn note_unloaded_managed_hooks(cfg: &PrintConfig) -> Result<()> {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if SAID.load(std::sync::atomic::Ordering::SeqCst) || crate::managed_settings::unloaded_hooks() == 0 {
        return Ok(());
    }
    SAID.store(true, std::sync::atomic::Ordering::SeqCst);
    if cfg.format == OutputFormat::StreamJson {
        emit(&json!({"type":"system","subtype":"informational","content":crate::managed_settings::UNLOADED_HOOKS_NOTICE,"level":"warning","tag":"managed_hooks_not_loaded","uuid":Uuid::new_v4().to_string(),"session_id":cfg.session_id}))?;
    }
    Ok(())
}

fn late_commands(cfg: &PrintConfig, pending: &mut Vec<String>) -> Option<Value> {
    let mut added = false;
    pending.retain(|name| {
        match crate::mcp::status_of(name).as_deref() {
            Some("pending" | "cached") => return true,
            Some("connected") => {
                added |= !crate::mcp::prompts::commands_for(name).is_empty()
                    || crate::mcp::skills::commands().iter().any(|skill| skill.server == *name && skill.user_invocable);
            }
            _ => {}
        }
        false
    });
    if !added {
        return None;
    }
    Some(json!({
        "type":"system", "subtype":"commands_changed",
        "commands":crate::sdk_control::initialize::commands_listing(&cfg.cwd, &cfg.model),
        "session_id":cfg.session_id, "uuid":Uuid::new_v4().to_string()
    }))
}

pub async fn run(
    rt: Arc<Runtime>,
    opts: RunOptions,
    messages: Vec<Message>,
    cfg: PrintConfig,
) -> Result<PrintOutcome> {
    // Result timings count from the turn's start; a session-less run falls
    // back to process start.
    let process_start_ms = crate::api::turn_start().unwrap_or_else(|| {
        rt.session
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|s| s.record.started_ms))
            .unwrap_or_else(crate::transcript::now_millis)
    });
    // A `json --verbose` run writes what a `stream-json` one would, gathered
    // into the array its result writes.
    let mut cfg = cfg;
    if cfg.format == OutputFormat::Json && cfg.verbose {
        start_verbose_json();
        cfg.format = OutputFormat::StreamJson;
    }
    let errors_mark = crate::error_ring::mark();
    let (tx, mut rx) = unbounded_channel::<AgentEvent>();
    let mut client_stamps = crate::stream_events::Stamps::take();

    if let Some(local) = cfg.local.as_ref().filter(|local| local.query.is_none()) {
        return run_local(&rt, &cfg, &opts, messages, local);
    }

    let stream_json = cfg.format == OutputFormat::StreamJson;
    if stream_json {
        crate::stream_events::enable(cfg.include_partial);
    }
    let mut held_partials = crate::stream_events::Held::new(cfg.include_partial);
    let mut pending_commands = Vec::new();
    if stream_json && cfg.print_init && !cfg.disable_slash_commands {
        pending_commands.extend(cfg.mcp_servers.iter()
            .filter(|row| row["status"] == "pending")
            .filter_map(|row| row["name"].as_str().map(str::to_owned)));
    }
    let mut updates = (!pending_commands.is_empty()).then(crate::mcp::startup_updates);
    if cfg.format == OutputFormat::StreamJson && cfg.print_init {
        let tool_names: Vec<String> = opts.tools.iter().map(|t| t.name.clone()).collect();
        let mut init = init_event(&cfg, &tool_names);
        client_stamps.apply(&mut init);
        emit(&init)?;
        emit_restricted_start(&cfg)?;
        if crate::code_mode::resume::leaving() {
            emit(&json!({
                "type": "system", "subtype": "informational",
                "content": crate::code_mode::resume::leaving_notice(), "level": "warning",
                "uuid": Uuid::new_v4().to_string(), "session_id": cfg.session_id,
            }))?;
        }
    }
    // A skill's inline shell commands the PreSkillShellCommand hooks held
    // back or let run anyway tell the person after `system:init`.
    for frame in crate::skill_shell_hook::take_frames(&cfg.session_id) {
        if stream_json {
            emit(&frame)?;
        }
    }
    for mut frame in crate::sdk_control::session::lifecycle::take_replay() {
        if cfg.format == OutputFormat::StreamJson {
            frame["session_id"] = json!(cfg.session_id);
            emit(&frame)?;
        }
    }
    note_enterprise_mcp_arrival(&rt, &cfg)?;
    note_desktop_managed_settings(&cfg)?;
    note_unloaded_managed_hooks(&cfg)?;
    // A command that answers locally and then asks the model echoes its
    // output first; the turn and its `result` are the model's. Text output
    // prints only the model's reply.
    if let Some(local) = cfg.local.as_ref() {
        if cfg.format == OutputFormat::StreamJson && local.assistant {
            emit(&local_assistant(&cfg, local))?;
        }
    }

    let turn_model = {
        let mode = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode;
        crate::plan_model::resolve(mode, &rt.model.lock().unwrap_or_else(|error| error.into_inner()), false)
    };
    crate::model_client_data::wait_for_model(&turn_model, rt.single_shot).await;
    let scope = rt.api.request_scope()?;
    let handle = tokio::spawn({
        let rt = rt.clone();
        let opts = opts.clone();
        let messages = messages.clone();
        async move { agent::run(rt, opts, messages, tx, scope).await }
    });

    // The text of the run's last assistant message that had any, which leads
    // a stream error's answer in text output (`latched`).
    let mut latched_text: Option<String> = None;
    let mut error_text: Option<String> = None;
    let mut budget_exceeded = false;
    let mut last_stop: Option<String> = None;
    let mut last_rate_limit_info = None;
    let mut done_pending = false;
    let display_hooks = crate::message_display::active(&rt);
    let display_turn = crate::message_display::new_id();
    let mut displayed_last: Option<String> = None;

    loop {
        // While a finished one-shot turn waits for its background tasks,
        // spend they push past `--max-budget-usd` stops them at once, and the
        // turn's result reports the exceeded budget.
        let check_budget = done_pending && cfg.max_budget_usd.is_some();
        let event = if check_budget || !pending_commands.is_empty() {
            tokio::select! {
                biased;
                _ = async { updates.as_mut().unwrap().changed().await }, if !pending_commands.is_empty() => {
                    if let Some(frame) = late_commands(&cfg, &mut pending_commands) {
                        emit(&frame)?;
                    }
                    continue;
                }
                event = rx.recv() => event,
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)), if check_budget => {
                    if over_budget(&rt, cfg.max_budget_usd) {
                        budget_exceeded = true;
                        halt_for_budget(&rt, cfg.max_budget_usd);
                    }
                    continue;
                }
            }
        } else {
            rx.recv().await
        };
        let Some(event) = event else { break };
        note_enterprise_mcp_arrival(&rt, &cfg)?;
        if may_owe_classifier_notice(&event) {
            announce_classifier_fallback(&cfg)?;
        }
        if !crate::stream_events::keeps_held(&event) {
            for mut line in held_partials.flush(&cfg.session_id) {
                client_stamps.apply(&mut line);
                emit(&line)?;
            }
        }
        match event {
            AgentEvent::ResponseStarted | AgentEvent::ResponseStopped => {}
            AgentEvent::RateLimit(info) => {
                if cfg.format == OutputFormat::StreamJson && last_rate_limit_info.as_ref() != Some(&info) {
                    emit(&json!({
                        "type": "rate_limit_event",
                        "rate_limit_info": info,
                        "uuid": Uuid::new_v4().to_string(),
                        "session_id": cfg.session_id,
                    }))?;
                    last_rate_limit_info = Some(info);
                }
            }
            AgentEvent::TextDelta(_) | AgentEvent::ThinkingDelta(_) => {}
            AgentEvent::Partial(partial) => {
                if stream_json {
                    if let Some(ready) = held_partials.take(partial) {
                        let mut line = crate::stream_events::line(&ready, &cfg.session_id);
                        client_stamps.apply(&mut line);
                        emit(&line)?;
                    }
                }
            }
            AgentEvent::ToolStart { .. } | AgentEvent::ToolInputDelta { .. } => {}
            AgentEvent::ToolReady { .. } | AgentEvent::ToolRunning { .. } => {}
            AgentEvent::AssistantMessage {
                message,
                stamp,
                id,
                request_id,
                model,
                usage,
                message_raw,
                wire_tool_inputs,
                wire_ingest_context,
                uuids,
            } => {
                if stamp.is_none() {
                    // Each block is an assistant message of its own.
                    if let Some(text) = message.content.iter().rev().find_map(|block| match block {
                        ContentBlock::Text { text, .. } if !text.is_empty() => Some(text),
                        _ => None,
                    }) {
                        latched_text = Some(text.clone());
                    }
                }
                let mut shown: Vec<Option<String>> = vec![None; message.content.len()];
                if display_hooks && stamp.is_none() {
                    for (index, block) in message.content.iter().enumerate() {
                        if let ContentBlock::Text { text, .. } = block {
                            let (display, records) = crate::message_display::completed(&rt, &display_turn, text).await;
                            if stream_json && cfg.include_hook_events {
                                for record in &records {
                                    emit(&record.stream_event(&cfg.session_id))?;
                                }
                            }
                            shown[index] = display;
                        }
                    }
                    displayed_last = shown.last().cloned().flatten()
                        .filter(|_| matches!(message.content.last(), Some(ContentBlock::Text { .. })));
                }
                if cfg.format == OutputFormat::StreamJson {
                    let wire = wire_tool_inputs.clone();
                    let mut lines = Vec::new();
                    if message.content.is_empty()
                        && stamp.as_ref().is_none_or(|stamp| crate::sdk_control::initialize::forwards_stamped(stamp, "text"))
                    {
                        lines.push(assistant_event(
                            None,
                            &id,
                            &model,
                            &usage,
                            &message_raw,
                            &cfg.session_id,
                            stamp.as_ref(),
                            wire.as_ref(),
                            wire_ingest_context.as_ref(),
                            request_id.as_deref(),
                        ));
                    }
                    for (index, block) in message.content.iter().enumerate() {
                        if matches!(block, ContentBlock::ToolUse { name, .. } if crate::code_mode::tool::host_hidden(name)) {
                            continue;
                        }
                        if let Some(stamp) = &stamp {
                            if !crate::sdk_control::initialize::forwards_stamped(stamp, subagent_block_kind(block)) {
                                continue;
                            }
                        }
                        let mut event = assistant_event(
                            Some(block),
                            &id,
                            &model,
                            &usage,
                            &message_raw,
                            &cfg.session_id,
                            stamp.as_ref(),
                            wire.as_ref(),
                            wire_ingest_context.as_ref(),
                            request_id.as_deref(),
                        );
                        // Each block's event shares its transcript row's uuid.
                        if let Some(uuid) = uuids.get(index) {
                            event["uuid"] = json!(uuid);
                        }
                        lines.push(event);
                        if let Some(display) = &shown[index] {
                            if let Some(last) = lines.last_mut() {
                                last["message"]["content"][0]["text"] = json!(display);
                            }
                        }
                    }
                    // A main-thread block's line goes out just ahead of its
                    // held `content_block_stop`.
                    if stamp.is_none() {
                        lines = held_partials.release(lines, &cfg.session_id);
                    }
                    for line in &mut lines {
                        client_stamps.apply(line);
                        emit(line)?;
                    }
                }
            }
            AgentEvent::ToolResult {
                id,
                name,
                stamp,
                content,
                is_error,
                blocks,
                result,
                meta,
                system,
                uuid,
                ..
            } => {
                if stamp.is_none() {
                    displayed_last = None;
                }
                if cfg.format == OutputFormat::StreamJson {
                    if let Some(Value::Object(system)) = system {
                        let mut event = serde_json::Map::new();
                        event.insert("type".into(), json!("system"));
                        event.insert("subtype".into(), json!("permission_denied"));
                        event.extend(system.iter().map(|(k, v)| (k.clone(), v.clone())));
                        event.insert("uuid".into(), json!(Uuid::new_v4().to_string()));
                        event.insert("session_id".into(), json!(cfg.session_id));
                        emit(&Value::Object(event))?;
                    }
                    if crate::code_mode::tool::host_hidden(&name) {
                        continue;
                    }
                    // A moved shell can finish before its foreground reader
                    // returns. Its completion events precede the tool result.
                    let task_events_due = match name.as_str() {
                        "Bash" | "PowerShell" => result.as_ref().is_some_and(|value| value.get("backgroundTaskId").is_some()),
                        "TaskStop" | "KillShell" => matches!(
                            result.as_ref().and_then(|value| value.get("task_type")).and_then(Value::as_str),
                            Some("local_workflow" | "local_bash" | "monitor_ws")
                        ),
                        _ => false,
                    };
                    if !is_error && task_events_due {
                        flush_task_events(&rt, &cfg);
                    }
                    let mut event = tool_result_event(
                        &id,
                        &name,
                        &content,
                        is_error,
                        &cfg.session_id,
                        blocks.as_ref(),
                        result.as_ref(),
                        meta.as_ref(),
                        stamp.as_ref(),
                    );
                    if let Some(uuid) = &uuid {
                        event["uuid"] = json!(uuid);
                    }
                    if stamp.as_ref().is_none_or(|stamp| crate::sdk_control::initialize::forwards_stamped(stamp, "tool_result")) {
                        emit(&event)?;
                    }
                }
            }
            // Spend past the budget ends the run before its next request
            // (the agent loop checks the shared total); nothing is aborted,
            // so subagents sharing this runtime keep their own outcome.
            AgentEvent::Usage { .. } => {
                if over_budget(&rt, cfg.max_budget_usd) {
                    budget_exceeded = true;
                }
            }
            AgentEvent::TurnEnd { stop_reason } => last_stop = Some(stop_reason.clone()),
            AgentEvent::HookRecord(_) => {}
            AgentEvent::SyntheticUser { stamp, content, uuid, timestamp } => {
                if cfg.format == OutputFormat::StreamJson {
                    let mut event = json!({
                        "type": "user",
                        "message": { "role": "user", "content": content },
                        "parent_tool_use_id": null,
                        "session_id": cfg.session_id,
                        "uuid": uuid,
                        "timestamp": timestamp,
                        "isSynthetic": true,
                    });
                    if let Some(stamp) = stamp {
                        event["parent_tool_use_id"] = json!(stamp.parent_tool_use_id);
                        event["agent_id"] = json!(stamp.agent_id);
                        event["subagent_type"] = json!(stamp.subagent_type);
                        event["task_description"] = json!(stamp.task_description);
                    }
                    emit(&event)?;
                }
            }
            AgentEvent::SkillLoaded { text } => {
                if cfg.format == OutputFormat::StreamJson {
                    emit(&json!({
                        "type": "user",
                        "message": {
                            "role": "user",
                            "content": [{ "type": "text", "text": text }],
                        },
                        "parent_tool_use_id": null,
                        "isSynthetic": true,
                    }))?;
                }
            }
            AgentEvent::Compacted { .. } => latched_text = None,
            AgentEvent::BackgroundTasksChanged { tasks } => {
                emit_background_tasks(&cfg, tasks)?;
                if done_pending && rt.running_tasks().is_empty() {
                    break;
                }
            }
            AgentEvent::AutoModeNotice { host, reply, .. }
                if cfg.stream_input && crate::sdk_control::host::shows_server_fallback_notice() =>
            {
                let abort = rt.abort.clone();
                tokio::spawn(async move {
                    match crate::sdk_control::host::server_fallback_notice(&host, &abort).await {
                        Some(crate::sdk_control::host::ServerFallbackNotice::Continue) => {
                            let _ = reply.send(());
                        }
                        _ => abort.store(true, std::sync::atomic::Ordering::SeqCst),
                    }
                });
            }
            event @ (AgentEvent::AutoModeNotice { .. }
            | AgentEvent::PermissionRequest { .. }
            | AgentEvent::SubagentText { .. }
            | AgentEvent::TaskStarted { .. }
            | AgentEvent::ToolProgress { .. }
            | AgentEvent::ForkStarted { .. }
            | AgentEvent::TaskProgress { .. }
            | AgentEvent::TaskUpdated { .. }
            | AgentEvent::TaskPatch { .. }
            | AgentEvent::TaskNotification { .. }
            | AgentEvent::SyntheticAssistant(_)
            | AgentEvent::RawSystem(_)
            | AgentEvent::Compaction(_)
            | AgentEvent::HookLifecycle(_)
            | AgentEvent::ApiRetry { .. }
            | AgentEvent::Notice(_)) => emit_task_event(&cfg, event)?,
            AgentEvent::QueuedUserReplay(mut frame) => {
                if stream_json {
                    frame["session_id"] = json!(cfg.session_id);
                    emit(&frame)?;
                }
            }
            AgentEvent::NotificationsAbsorbed(_) | AgentEvent::QueuedFolded { .. } | AgentEvent::ScriptCallsLanded { .. } => {}
            AgentEvent::Error(text) | AgentEvent::ApiError { text, .. } => {
                error_text = Some(text);
            }
            AgentEvent::Done { .. } => {
                if cfg.stream_input || rt.running_tasks().is_empty() {
                    break;
                }
                done_pending = true;
            }
        }
    }
    if cfg.stream_input {
        forward_task_events(cfg.clone(), rx);
    }
    let result = match handle.await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => {
            // A host's `interrupt` aborted this turn: the interruption marker
            // joins the conversation and the turn ends as a stopped one, with
            // no failure for the session.
            if e.to_string() == "Interrupted by user" && crate::sdk_control::session::take_interrupt(&rt) {
                if let Some(label) = crate::interrupt_hook::take() {
                    crate::interrupt_hook::fire(&rt, label);
                }
                let marker = "[Request interrupted by user]";
                if cfg.format == OutputFormat::StreamJson {
                    emit(&json!({
                        "type": "user",
                        "message": { "role": "user", "content": [{ "type": "text", "text": marker }] },
                        "parent_tool_use_id": null,
                        "session_id": cfg.session_id,
                        "uuid": Uuid::new_v4().to_string(),
                        "timestamp": timestamp(),
                    }))?;
                    let last = json!({"role": "user", "content": [{"type": "text", "text": marker}]});
                    let mut event = interrupted_result(
                        &cfg,
                        crate::transcript::now_millis().saturating_sub(process_start_ms),
                        Some(&last),
                        None,
                        errors_mark,
                    );
                    assign_result_index(&rt.result_index, &mut event);
                    emit_result_flushed(&rt, &event, cfg.format)?;
                }
                let mut history = e
                    .downcast_ref::<agent::TurnHistory>()
                    .map(|history| history.messages.clone())
                    .unwrap_or(messages);
                history.push(Message::user_blocks(vec![ContentBlock::text(marker)]));
                return Ok(PrintOutcome {
                    exit_code: 0,
                    messages: history,
                    text: String::new(),
                    usage: Usage::default(),
                    cost: 0.0,
                    turns: 0,
                    api_ms: 0,
                    model_usage: Default::default(),
                    held_result: None,
                    last_usage: Usage::default(),
                    stop_reason: None,
                    hook_stopped: false,
                    stop_prevented: false,
                    structured: None,
                });
            }
            // A run that stopped for the budget reports the exceeded budget,
            // and the background work it leaves is stopped here. Any other
            // failure (a transcript write, an API error) is reported as itself
            // even when the turn's spend had passed the budget.
            let budget = e.is::<BudgetExceeded>();
            if budget {
                halt_for_budget(&rt, cfg.max_budget_usd);
            }
            let api_status = e
                .chain()
                .find_map(|cause| cause.downcast_ref::<crate::api::ApiStatusError>());
            let (message, status, kind) = match api_status {
                Some(api) => (api.text.clone(), Some(api.status), Some(api.kind().to_string())),
                None if budget => (BudgetExceeded.to_string(), None, None),
                None => (error_text.unwrap_or_else(|| e.to_string()), None, None),
            };
            let outcome = PrintOutcome {
                exit_code: 1,
                messages: e
                    .downcast_ref::<agent::TurnHistory>()
                    .map(|history| history.messages.clone())
                    .unwrap_or(messages),
                text: String::new(),
                usage: Usage::default(),
                cost: 0.0,
                turns: 0,
                api_ms: 0,
                model_usage: Default::default(),
                held_result: None,
                last_usage: Usage::default(),
                stop_reason: None,
                hook_stopped: false,
                stop_prevented: false,
                structured: None,
            };
            // A refusal no fallback answered ends the turn as an API error;
            // its assistant frame went out with the turn.
            let refused = e.downcast_ref::<agent::RefusalStop>().is_some();
            if cfg.format == OutputFormat::Json || cfg.format == OutputFormat::StreamJson {
                if let Some(status) = status {
                    if cfg.format == OutputFormat::StreamJson {
                        let code = kind.as_deref().unwrap_or_else(|| crate::transcript::synthetic_api_error_kind(status));
                        // A failure with no HTTP status of its own (status
                        // 0) reports none.
                        let mut assistant = synthetic_error_assistant(&cfg, &message, code, Some(status).filter(|status| *status != 0));
                        if let Some(api) = api_status {
                            name_assistant(&mut assistant, &api.names);
                        }
                        emit(&assistant)?;
                    }
                    let mut event = api_error_result(
                        &cfg,
                        &message,
                        crate::transcript::now_millis().saturating_sub(process_start_ms),
                        Some(status).filter(|status| *status != 0),
                    );
                    if let Some(api) = api_status {
                        name_api_error(&mut event, &api.names);
                    }
                    if let Some(history) = e.downcast_ref::<agent::TurnHistory>() {
                        event["usage"]["input_tokens"] = json!(history.usage.input_tokens);
                        event["usage"]["cache_creation_input_tokens"] = json!(history.usage.cache_creation_input_tokens);
                        event["usage"]["cache_read_input_tokens"] = json!(history.usage.cache_read_input_tokens);
                        event["usage"]["output_tokens"] = json!(history.usage.output_tokens);
                        event["num_turns"] = json!(history.turns);
                    }
                    client_stamps.result_fields(&mut event);
                    finalize_result(&rt, &mut event);
                    emit_result_flushed(&rt, &event, cfg.format)?;
                } else if refused {
                    let mut event = api_error_result(
                        &cfg,
                        &message,
                        crate::transcript::now_millis().saturating_sub(process_start_ms),
                        None,
                    );
                    event["stop_reason"] = json!("refusal");
                    client_stamps.result_fields(&mut event);
                    assign_result_index(&rt.result_index, &mut event);
                    emit_result_flushed(&rt, &event, cfg.format)?;
                } else {
                    let mut event = result_event(
                        &outcome,
                        &cfg,
                        crate::transcript::now_millis().saturating_sub(process_start_ms),
                        process_start_ms,
                        true,
                        Some(&message),
                    );
                    client_stamps.result_fields(&mut event);
                    // The budget result carries the session's spend and the
                    // usage and denials booked since the last result.
                    if budget {
                        event["usage"] = empty_usage();
                        budget_result(&mut event, cfg.max_budget_usd);
                        let answered = e
                            .downcast_ref::<agent::TurnHistory>()
                            .map_or(0, |history| history.turns);
                        event["num_turns"] = json!(answered.max(1));
                        finalize_result(&rt, &mut event);
                    } else {
                        execution_error(&mut event, &message, errors_mark);
                        assign_result_index(&rt.result_index, &mut event);
                    }
                    emit_result_flushed(&rt, &event, cfg.format)?;
                }
            } else if budget {
                let line = budget_text_line(cfg.max_budget_usd);
                print_text_result(&line, Some(&line));
            } else if status.is_some() || refused {
                // API failures are the turn's answer, so they go to stdout,
                // after the reply a stream error cut short.
                let partial = latched_text.as_deref().filter(|_| message.ends_with(CUT_SHORT));
                print_text_result(&text_success(&message, partial), Some(&message));
            } else {
                eprintln!("{message}");
            }
            return Ok(outcome);
        }
        Err(e) => return Err(anyhow!("Agent task failed: {e}")),
    };

    // A run the turn limit stopped before its next request reports the limit
    // as an error, counting the round it refused. The limit is named as it
    // was given: a fraction allows its whole part but reads as given.
    let max_turns_stop = match result.stop {
        agent::RunStop::TurnLimit { max_turns, last_round_had_tools: true } => Some(max_turns),
        _ => None,
    };
    let shown_limit = max_turns_stop.map(|rounds| cfg.max_turns.unwrap_or(rounds as f64));
    if let (Some(rounds), Some(limit)) = (max_turns_stop, shown_limit) {
        if let Ok(mut guard) = rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.record_attachment(
                    json!({"type": "max_turns_reached", "maxTurns": js_number_value(limit), "turnCount": rounds + 1, "exitCommitted": false}),
                    None, "system", false,
                );
            }
        }
    }
    let prompt_stopped = result.stop == agent::RunStop::PromptStopped;
    if prompt_stopped {
        // The stop answered the host's interrupt, if one came: it is spent.
        crate::sdk_control::session::take_interrupt(&rt);
    }
    let mut outcome = PrintOutcome {
        exit_code: if budget_exceeded
            || prompt_stopped
            || result.stop == agent::RunStop::Unsettled
            || max_turns_stop.is_some()
            || matches!(result.structured, Some(agent::StructuredOutcome::Exhausted(_)))
        {
            1
        } else {
            0
        },
        messages: result.messages,
        text: result.text.clone(),
        usage: result.usage,
        cost: result.cost,
        turns: result.turns,
        api_ms: rt
            .session
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|s| s.record.api_ms))
            .unwrap_or(0),
        model_usage: rt
            .session_usage
            .lock()
            .map(|usage| usage.clone())
            .unwrap_or_default(),
        held_result: None,
        last_usage: result.turn_usage,
        stop_reason: last_stop,
        hook_stopped: result.hook_stopped,
        stop_prevented: result.stop_prevented,
        structured: result.structured,
    };
    if let Some(text) = displayed_last {
        outcome.text = text;
    }

    match cfg.format {
        OutputFormat::Text => {
            let limit_line = if budget_exceeded {
                Some(budget_text_line(cfg.max_budget_usd))
            } else {
                shown_limit.map(|limit| format!("Error: Reached max turns ({})", js_number_text(limit)))
            };
            if let Some(agent::StructuredOutcome::Exhausted(error)) = &outcome.structured {
                // The text result of an error variant is its error (`print`).
                let line = format!("Error: {error}");
                print_text_result(&line, Some(&line));
            } else if let Some(line) = limit_line.or_else(|| prompt_stopped.then(|| "Execution error".to_string())) {
                print_text_result(&line, Some(&line));
            } else {
                print_text_result(&text_success(&outcome.text, None), None);
                if !budget_exceeded && max_turns_stop.is_none() {
                    note_text_unchecked_actions(&rt, "completed");
                }
            }
        }
        OutputFormat::Json | OutputFormat::StreamJson => {
            if prompt_stopped && cfg.format == OutputFormat::StreamJson {
                // The row that closes a stopped turn streams as a user
                // message of its own, after the call results.
                if let Some(text) = stopped_turn_interruption(&outcome.messages) {
                    emit(&json!({
                        "type": "user",
                        "message": { "role": "user", "content": [{ "type": "text", "text": text }] },
                        "parent_tool_use_id": null,
                        "session_id": cfg.session_id,
                        "uuid": Uuid::new_v4().to_string(),
                        "timestamp": timestamp(),
                    }))?;
                }
            }
            let mut event = result_event(
                &outcome,
                &cfg,
                crate::transcript::now_millis().saturating_sub(process_start_ms),
                process_start_ms,
                budget_exceeded,
                if budget_exceeded {
                    Some("Budget exceeded")
                } else {
                    None
                },
            );
            if budget_exceeded {
                budget_result(&mut event, cfg.max_budget_usd);
            }
            if let Some(limit) = shown_limit {
                turn_limit_result(&mut event, limit);
            }
            if prompt_stopped {
                let reason = if crate::compact::ended::is_ended() { crate::compact::ended::terminal_reason(&rt) } else { "aborted_tools" };
                prompt_stopped_result(&mut event, reason, errors_mark);
            } else if result.stop == agent::RunStop::Unsettled {
                unsettled_user_result(&mut event, errors_mark);
            }
            client_stamps.result_fields(&mut event);
            if cfg.hold_result {
                outcome.held_result = Some(event);
            } else {
                let mut event = event;
                finalize_result(&rt, &mut event);
                emit_result_flushed(&rt, &event, cfg.format)?;
            }
        }
    }
    if prompt_stopped && !rt.interactive && crate::compact::ended::is_ended() {
        // The model ended the conversation: the run ends here (`gracefulShutdown`).
        crate::compact::ended::write_print_end(std::io::stderr(), &crate::env_registry::process_env);
    }
    Ok(outcome)
}

pub fn parse_stream_json_line(line: &str) -> Result<Option<crate::transcript::InputContent>> {
    Ok(parse_stream_json_frame(line)?.map(|(content, _)| content))
}

pub fn parse_stream_json_frame(line: &str) -> Result<Option<(crate::transcript::InputContent, Option<String>)>> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(None);
    }
    let value: Value =
        serde_json::from_str(line).map_err(|e| anyhow!("Invalid stream-json input: {e}"))?;
    user_frame_from_value(value)
}

/// 2.1.337 `processLine` (@375677734 [337-flow]): a blank line is skipped, a
/// leading byte order mark is dropped (`ns`), then the line is parsed as JSON,
/// which allows the same surrounding whitespace `JSON.parse` does.
pub fn parse_inbound_frame(line: &str) -> Result<crate::sdk_control::InboundFrame> {
    use crate::sdk_control::InboundFrame;
    if crate::bash_ast::rules::js_trim(line).is_empty() {
        return Ok(InboundFrame::Ignored);
    }
    let line = line.strip_prefix('\u{feff}').unwrap_or(line);
    let value: Value = serde_json::from_str(line).map_err(|_| anyhow!(input_line_failure(line)))?;
    Ok(match value.get("type").and_then(Value::as_str) {
        Some("control_request") => {
            let id = value.get("request_id").and_then(Value::as_str);
            match (id, value.get("request").and_then(Value::as_object)) {
                (Some(id), Some(request)) => {
                    let mut request = request.clone();
                    if request.get("subtype").and_then(Value::as_str) == Some("interrupt") {
                        if let Some(by) = value.get("interrupted_by") {
                            request.insert("interrupted_by".into(), by.clone());
                        }
                    }
                    InboundFrame::Request { id: id.to_string(), request }
                }
                _ => InboundFrame::Ignored,
            }
        }
        Some("control_response") => InboundFrame::Response(value),
        Some("control_cancel_request") => match value.get("request_id").and_then(Value::as_str) {
            Some(id) => InboundFrame::Cancel(id.to_string()),
            None => InboundFrame::Ignored,
        },
        Some("keep_alive") => InboundFrame::KeepAlive,
        Some("queued_notification") => InboundFrame::QueuedNotification,
        _ => {
            let denied = crate::sdk_control::turn_deny::frame_list(&value);
            match user_frame_from_value(value)? {
                Some((content, client_uuid)) => InboundFrame::User(content, client_uuid, denied),
                None => InboundFrame::Ignored,
            }
        }
    })
}

/// A line `JSON.parse` refuses: 2.1.337 `it` (@375708687 [337-flow]; text at
/// 2.1.346 @84292674) names the frame's `type` as the first match of
/// `/"type"\s*:\s*"([\w-]{1,40})"/`, the line's length in UTF-16 units and
/// the error's name.
fn input_line_failure(line: &str) -> String {
    let js_space = |c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}';
    let typed = |at: usize| {
        let rest = line[at + "\"type\"".len()..].trim_start_matches(js_space).strip_prefix(':')?;
        let rest = rest.trim_start_matches(js_space).strip_prefix('"')?;
        let word = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).unwrap_or(rest.len());
        ((1..=40).contains(&word) && rest[word..].starts_with('"')).then(|| &rest[..word])
    };
    // Every start, overlapping ones included, as the regex tries them.
    let kind = line.match_indices('"').filter(|(at, _)| line[*at..].starts_with("\"type\"")).find_map(|(at, _)| typed(at));
    format!("Error parsing streaming input line (type={}, {} chars): SyntaxError", kind.unwrap_or("unknown"), line.encode_utf16().count())
}

fn user_frame_from_value(mut value: Value) -> Result<Option<(crate::transcript::InputContent, Option<String>)>> {
    use crate::transcript::InputContent;
    {
        let text = match value.pointer("/message/content").or_else(|| value.get("content")) {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(blocks)) => blocks.iter().filter_map(|block| block.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
            _ => String::new(),
        };
        crate::ultrathink::note_typed_claim(&value, &text);
    }
    if value.get("type").and_then(Value::as_str).is_some_and(|kind| kind != "user")
        || value.pointer("/message/role").and_then(Value::as_str).is_some_and(|role| role != "user")
    {
        return Ok(None);
    }
    let client_uuid = value.get("uuid").and_then(Value::as_str).filter(|uuid| !uuid.is_empty()).map(str::to_string);
    let content = if value.pointer("/message/content").is_some() {
        value.pointer_mut("/message/content")
    } else {
        value.get_mut("content")
    };
    let Some(content) = content else { return Ok(None) };
    let parsed = match std::mem::take(content) {
        Value::String(text) if !text.trim().is_empty() => Ok(Some(InputContent::Text(text))),
        Value::String(_) => Ok(None),
        Value::Array(values) => {
            let mut blocks = Vec::with_capacity(values.len());
            let mut meaningful = false;
            for value in values {
                let kind = value.get("type").and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("Invalid stream-json content block type"))?;
                match kind {
                    "text" => {
                        let text = value.get("text").and_then(Value::as_str)
                            .ok_or_else(|| anyhow!("Invalid stream-json text block"))?;
                        meaningful |= !text.trim().is_empty();
                    }
                    "image" | "document" => {
                        let source = value.get("source").and_then(Value::as_object)
                            .ok_or_else(|| anyhow!("Invalid stream-json {kind} source"))?;
                        let source_type = source.get("type").and_then(Value::as_str)
                            .ok_or_else(|| anyhow!("Invalid stream-json {kind} source type"))?;
                        let valid = match source_type {
                            "base64" => source.get("media_type").and_then(Value::as_str).is_some()
                                && source.get("data").and_then(Value::as_str).is_some(),
                            "url" => source.get("url").and_then(Value::as_str).is_some(),
                            "text" if kind == "document" => source.get("media_type").and_then(Value::as_str).is_some()
                                && source.get("data").and_then(Value::as_str).is_some(),
                            "content" if kind == "document" => source.get("content").is_some_and(|content| {
                                content.is_string() || content.as_array().is_some_and(|blocks| {
                                    blocks.iter().all(|block| match block.get("type").and_then(Value::as_str) {
                                        Some("text") => block.get("text").and_then(Value::as_str).is_some(),
                                        Some("image") => block.get("source").and_then(Value::as_object).is_some_and(|source| {
                                            match source.get("type").and_then(Value::as_str) {
                                                Some("base64") => source.get("media_type").and_then(Value::as_str).is_some()
                                                    && source.get("data").and_then(Value::as_str).is_some(),
                                                Some("url") => source.get("url").and_then(Value::as_str).is_some(),
                                                _ => false,
                                            }
                                        }),
                                        _ => false,
                                    })
                                })
                            }),
                            _ => false,
                        };
                        if !valid {
                            return Err(anyhow!("Invalid stream-json {kind} source"));
                        }
                        meaningful = true;
                    }
                    _ => return Err(anyhow!("Unsupported stream-json content block: {kind}")),
                }
                blocks.push(serde_json::from_value(value)
                    .map_err(|e| anyhow!("Invalid stream-json content block: {e}"))?);
            }
            Ok(meaningful.then_some(InputContent::Blocks(blocks)))
        }
        _ => Err(anyhow!("Invalid stream-json message content")),
    };
    Ok(parsed?.map(|content| (content, client_uuid)))
}

#[cfg(test)]
mod stream_input_tests {
    use super::*;

    #[test]
    fn retains_ordered_media_and_media_only() {
        let frame = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"before"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"aW1hZ2U="},"extra":7},{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"cGRm"}},{"type":"text","text":"after"}]}}"#;
        let parsed = parse_stream_json_line(frame).unwrap().unwrap().as_value();
        let expected: Value = serde_json::from_str(frame).unwrap();
        assert_eq!(parsed, expected["message"]["content"]);
        let only = r#"{"type":"user","message":{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"aW1hZ2U="}}]}}"#;
        assert!(parse_stream_json_line(only).unwrap().is_some());
    }

    #[test]
    fn rejects_malformed_media_and_ignores_controls() {
        assert!(parse_stream_json_line(r#"{"type":"user","message":{"role":"user","content":[{"type":"image","source":{"type":"base64"}}]}}"#).is_err());
        assert!(parse_stream_json_line(r#"{"type":"user","message":{"role":"user","content":[{"type":"document","source":{"type":"content","content":[{"type":"text"}]}}]}}"#).is_err());
        assert!(parse_stream_json_line(r#"{"type":"control_request","message":{"role":"user","content":"not a prompt"}}"#).unwrap().is_none());
    }

    #[test]
    fn a_prompt_frame_carries_the_tools_it_denies_for_its_turn() {
        let frame = r#"{"type":"user","uuid":"u1","disallowed_tools":["mcp__srv__run","Bash"],"message":{"role":"user","content":"hi"}}"#;
        let crate::sdk_control::InboundFrame::User(_, client, denied) = parse_inbound_frame(frame).unwrap() else {
            panic!("a prompt frame");
        };
        assert_eq!(client.as_deref(), Some("u1"));
        assert_eq!(denied, Some(vec!["mcp__srv__run".to_string()]));
        let plain = r#"{"type":"user","message":{"role":"user","content":"hi"}}"#;
        let crate::sdk_control::InboundFrame::User(_, _, denied) = parse_inbound_frame(plain).unwrap() else {
            panic!("a prompt frame");
        };
        assert_eq!(denied, None);
    }
}

#[cfg(test)]
mod result_variant_tests {
    use super::*;

    fn keys(value: &Value) -> Vec<&str> {
        value.as_object().unwrap().keys().map(String::as_str).collect()
    }

    #[test]
    fn a_thrown_typed_fork_answers_with_the_error_prefix() {
        assert!(matches!(forked_outcome(true, "API Error: 500 boom"), ForkedCommand::Failed(text) if text == "Error: API Error: 500 boom"));
        assert!(matches!(forked_outcome(false, ""), ForkedCommand::Report(text) if text == "Command completed"));
        assert!(matches!(forked_outcome(false, "done"), ForkedCommand::Report(text) if text == "done"));
    }

    #[test]
    fn invisible_characters_leave_as_escapes_and_parse_back_the_same() {
        let value = json!({"t": "a\u{7f}b\u{85}c\u{2028}d\u{200b}e\u{e0001}f\u{e9}"});
        let line = serde_json::to_string(&value).unwrap();
        let escaped = escape_invisible(&line);
        assert_eq!(escaped, r#"{"t":"a\u007fb\u0085c\u2028d\u200be\udb40\udc01fé"}"#);
        assert_eq!(serde_json::from_str::<Value>(&escaped).unwrap(), value);
    }

    #[test]
    fn unchecked_refusals_turn_a_clean_success_into_an_error_naming_the_tools() {
        let mut event = json!({
            "subtype": "success", "is_error": false, "terminal_reason": "completed",
            "permission_denials": [
                {"tool_name": "Bash", "tool_use_id": "a", "tool_input": {}, "auto_mode_unchecked": "no_verdict"},
                {"tool_name": "Bash", "tool_use_id": "b", "tool_input": {}, "auto_mode_unchecked": "no_verdict"},
                {"tool_name": "Write", "tool_use_id": "c", "tool_input": {}, "auto_mode_unchecked": "no_verdict"},
                {"tool_name": "Edit", "tool_use_id": "d", "tool_input": {}},
            ],
        });
        let message = mark_unchecked_actions(&mut event).unwrap();
        assert_eq!(
            message,
            "Auto mode could not check some actions Claude tried, so they did not run: Bash (2 calls), Write. To run them, try again or use another permission mode. [auto_mode_unchecked]"
        );
        assert_eq!(event["is_error"], true);
        assert_eq!(event["errors"], json!([message]));
        assert_eq!(keys(&event).last(), Some(&"errors"));

        let mut no_check = json!({
            "subtype": "success", "is_error": false, "terminal_reason": "completed",
            "permission_denials": [{"tool_name": "Bash", "tool_use_id": "a", "auto_mode_unchecked": "no_check_in_session"}],
        });
        assert!(mark_unchecked_actions(&mut no_check).unwrap().ends_with("To run them, use another permission mode. [auto_mode_unchecked]"));

        let mut interrupted = json!({
            "subtype": "success", "is_error": false, "terminal_reason": "aborted_tools",
            "permission_denials": [{"tool_name": "Bash", "tool_use_id": "a", "auto_mode_unchecked": "no_verdict"}],
        });
        assert_eq!(mark_unchecked_actions(&mut interrupted), None);
        assert_eq!(interrupted["is_error"], false);
    }

    #[test]
    fn a_conversation_the_model_ended_reports_an_execution_error() {
        // 2.1.346 `-p --output-format=json`, local/em/o_json.json (marker
        // written) and o_np1.json (`--no-session-persistence`).
        for reason in ["aborted_tools", "aborted_streaming"] {
            let mark = crate::error_ring::mark();
            let mut event = json!({
                "duration_api_ms": 1, "stop_reason": "tool_use", "session_id": "s",
                "total_cost_usd": 0.0, "usage": {}, "modelUsage": {}, "permission_denials": [],
                "terminal_reason": "completed", "is_error": false, "num_turns": 4,
                "subtype": "success", "api_error_status": null, "result": "", "ttft_ms": 1,
                "type": "result", "duration_ms": 2, "uuid": "u", "ttft_stream_ms": 1,
                "time_to_request_ms": 1, "first_content_frame_ms": 1, "queued_turn_count": 0,
                "result_index": 0,
            });
            prompt_stopped_result(&mut event, reason, mark);
            assert_eq!(
                keys(&event),
                [
                    "duration_api_ms", "stop_reason", "session_id", "total_cost_usd", "usage",
                    "modelUsage", "permission_denials", "terminal_reason", "is_error", "num_turns",
                    "subtype", "errors", "type", "duration_ms", "uuid", "queued_turn_count",
                    "result_index",
                ]
            );
            assert_eq!((event["subtype"].as_str(), event["is_error"].as_bool(), event["num_turns"].as_u64()), (Some("error_during_execution"), Some(true), Some(4)));
            assert_eq!((event["stop_reason"].as_str(), event["terminal_reason"].as_str()), (Some("tool_use"), Some(reason)));
            assert_eq!(event["errors"], json!(["[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=tool_use"]));
        }
    }

    #[test]
    fn a_turn_limit_result_names_the_limit_in_errors() {
        let mut event = json!({
            "duration_api_ms": 1, "stop_reason": "tool_use", "session_id": "s",
            "total_cost_usd": 0.0, "usage": {}, "modelUsage": {}, "permission_denials": [],
            "terminal_reason": "completed", "is_error": false, "num_turns": 1,
            "subtype": "success", "api_error_status": null, "result": "", "ttft_ms": 1,
            "type": "result", "duration_ms": 2, "uuid": "u", "ttft_stream_ms": 1,
            "time_to_request_ms": 1, "first_content_frame_ms": 1, "queued_turn_count": 0,
            "result_index": 0,
        });
        turn_limit_result(&mut event, 1.0);
        assert_eq!(
            keys(&event),
            [
                "duration_api_ms", "stop_reason", "session_id", "total_cost_usd", "usage",
                "modelUsage", "permission_denials", "terminal_reason", "is_error", "num_turns",
                "subtype", "errors", "type", "duration_ms", "uuid", "queued_turn_count",
                "result_index",
            ]
        );
        assert_eq!(event["errors"], json!(["Reached maximum number of turns (1)"]));
        assert_eq!((event["is_error"].as_bool(), event["num_turns"].as_u64()), (Some(true), Some(2)));
        assert_eq!((event["stop_reason"].as_str(), event["terminal_reason"].as_str()), (Some("tool_use"), Some("max_turns")));
        let mut fractional = json!({"num_turns": 2, "subtype": "success"});
        turn_limit_result(&mut fractional, 2.5);
        assert_eq!(fractional["errors"], json!(["Reached maximum number of turns (2.5)"]));
    }

    #[test]
    fn a_budget_result_names_the_limit_in_errors() {
        let mut event = json!({
            "duration_api_ms": 1, "stop_reason": "error", "session_id": "s",
            "total_cost_usd": 0.0, "usage": {}, "modelUsage": {}, "permission_denials": [],
            "terminal_reason": "error", "is_error": true, "num_turns": 1,
            "subtype": "error_during_execution", "api_error_status": "error",
            "result": "Budget exceeded", "ttft_ms": 1, "type": "result", "duration_ms": 2,
            "uuid": "u", "ttft_stream_ms": 1, "time_to_request_ms": 1,
            "first_content_frame_ms": 1, "queued_turn_count": 0, "result_index": 0,
        });
        budget_result(&mut event, Some(0.0001));
        assert_eq!(
            keys(&event),
            [
                "duration_api_ms", "stop_reason", "session_id", "total_cost_usd", "usage",
                "modelUsage", "permission_denials", "terminal_reason", "is_error", "num_turns",
                "subtype", "errors", "type", "duration_ms", "uuid", "queued_turn_count",
                "result_index",
            ]
        );
        assert_eq!(event["errors"], json!(["Reached maximum budget ($0.0001)"]));
        assert!(event["stop_reason"].is_null());
        assert_eq!(event["subtype"], "error_max_budget_usd");
        assert_eq!(event["terminal_reason"], "budget_exhausted");
    }

    pub(super) fn print_config() -> PrintConfig {
        PrintConfig {
            format: OutputFormat::StreamJson,
            include_partial: false,
            verbose: false,
            include_hook_events: false,
            max_budget_usd: None,
            max_turns: None,
            session_id: "s".into(),
            model: "claude-haiku-5-5".into(),
            init_model: None,
            cwd: PathBuf::from("/"),
            additional_dirs: Vec::new(),
            permission_mode: "default".into(),
            auth_source: "none".into(),
            mcp_servers: Vec::new(),
            print_init: false,
            bare: false,
            announced_tools: Vec::new(),
            hold_result: false,
            stream_input: false,
            origin: None,
            output_style: "default".into(),
            local: None,
            inventory: None,
            disable_slash_commands: false,
        }
    }

    fn interrupted(last: Value, stop_reason: Option<&str>) -> Value {
        interrupted_result(&print_config(), 5, Some(&last), stop_reason, crate::error_ring::mark())
    }

    #[test]
    fn an_interrupt_after_the_prompt_reports_the_diagnostic_and_the_errors_since_the_turn_began() {
        let mark = crate::error_ring::mark();
        crate::error_ring::remember_message("hook threw");
        let last = json!({"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user]"}]});
        let event = interrupted_result(&print_config(), 5, Some(&last), None, mark);
        let mut expected = vec!["[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=null".to_string()];
        expected.extend(crate::error_ring::since(mark));
        assert_eq!(event["errors"], json!(expected));
        assert_eq!((event["subtype"].as_str(), event["is_error"].as_bool()), (Some("error_during_execution"), Some(true)));
        assert_eq!(event["terminal_reason"], "aborted_streaming");
        let keys = keys(&event);
        assert_eq!(keys[keys.iter().position(|key| *key == "subtype").unwrap() + 1], "errors");
        assert!(event.get("result").is_none() && event.get("api_error_status").is_none());
    }

    #[test]
    fn blockless_unknown_stop_preserves_the_reason_in_the_execution_error() {
        for reason in ["malformed_tool_use", "malformed_tool_call"] {
            let mut event = json!({"stop_reason":reason,"terminal_reason":"completed","num_turns":1,"result":"","api_error_status":null});
            unsettled_user_result(&mut event, crate::error_ring::mark());
            assert_eq!(event["errors"][0], format!("[ede_diagnostic] result_type=user last_content_type=n/a stop_reason={reason}"));
            assert_eq!(event["subtype"], "error_during_execution");
            assert_eq!(event["is_error"], true);
            assert_eq!(event["stop_reason"], reason);
            assert_eq!(event["terminal_reason"], "completed");
            assert!(event.get("result").is_none() && event.get("api_error_status").is_none());
        }
    }

    #[test]
    fn an_interrupted_reply_that_stopped_on_a_call_names_it() {
        let last = json!({"role": "assistant", "content": [{"type": "text", "text": "reading"}, {"type": "tool_use", "id": "t", "name": "Read", "input": {}}]});
        let event = interrupted(last, Some("tool_use"));
        assert_eq!(event["errors"][0], "[ede_diagnostic] result_type=assistant last_content_type=tool_use stop_reason=tool_use");
        assert_eq!(event["subtype"], "error_during_execution");
        assert_eq!(event["stop_reason"], "tool_use");
    }

    #[test]
    fn an_interrupted_reply_ending_in_text_or_thinking_is_a_success() {
        let thinking = json!({"type": "thinking", "thinking": "hmm", "signature": "s"});
        for (tail, text) in [(json!({"type": "text", "text": " done"}), "partial done"), (thinking, "partial")] {
            let last = json!({"role": "assistant", "content": [{"type": "text", "text": "partial"}, tail]});
            let event = interrupted(last, None);
            assert_eq!((event["subtype"].as_str(), event["is_error"].as_bool()), (Some("success"), Some(false)));
            assert_eq!(event["result"], text);
            assert!(event["api_error_status"].is_null() && event.get("errors").is_none());
            assert_eq!(event["terminal_reason"], "aborted_streaming");
        }
    }

    #[test]
    fn an_interrupt_after_tool_results_only_is_a_success() {
        let last = json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "done"}]});
        let event = interrupted(last, None);
        assert_eq!((event["subtype"].as_str(), event["result"].as_str()), (Some("success"), Some("")));
    }

    #[test]
    fn an_interrupt_after_an_end_turn_stop_is_a_success() {
        let last = json!({"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user]"}]});
        assert_eq!(interrupted(last.clone(), Some("end_turn"))["subtype"], "success");
        assert_eq!(interrupted(last, Some("max_tokens"))["subtype"], "error_during_execution");
    }

    #[test]
    fn a_turn_that_failed_names_its_error_then_the_remembered_ones() {
        let mark = crate::error_ring::mark();
        crate::error_ring::remember_safe("background auto-mode setup crashed: boom");
        let outcome = PrintOutcome {
            exit_code: 1, messages: Vec::new(), text: String::new(), usage: Usage::default(), cost: 0.0, turns: 0,
            api_ms: 0, model_usage: Default::default(), held_result: None, last_usage: Usage::default(),
            stop_reason: None, hook_stopped: false, stop_prevented: false, structured: None,
        };
        let mut event = result_event(&outcome, &print_config(), 5, 0, true, Some("Transcript write failed"));
        execution_error(&mut event, "Transcript write failed", mark);
        let mut expected = vec!["Transcript write failed".to_string()];
        expected.extend(crate::error_ring::since(mark));
        assert_eq!(event["errors"], json!(expected));
        assert_eq!(event["subtype"], "error_during_execution");
        assert!(event["stop_reason"].is_null());
        for gone in ["terminal_reason", "result", "api_error_status", "ttft_ms", "ttft_stream_ms", "time_to_request_ms", "first_content_frame_ms"] {
            assert!(event.get(gone).is_none(), "{gone} stays");
        }
    }
}

pub fn usage_from(result: &RunResult) -> Usage {
    result.usage.clone()
}

#[cfg(test)]
#[path = "output_client_data_wait_tests.rs"]
mod client_data_wait_tests;

#[cfg(all(test, unix))]
#[path = "output_mcp_init_tests.rs"]
mod mcp_init_tests;
