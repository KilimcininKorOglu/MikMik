use crate::util::ValueExt;
use std::path::Path;
use std::sync::LazyLock;

use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use super::{transport, ControlError, Ctx, HandlerResult, LoopState, Mode, Registration, Reply, Request};
use crate::handler;
use crate::prompt::PromptContext;
use crate::tools::Runtime;

pub fn handlers() -> Vec<Registration> {
    vec![("initialize", handler!(initialize), Mode::Ordered)]
}

#[derive(Clone, Default)]
pub struct LaunchPrompt {
    pub custom: Option<String>,
    pub append: Option<String>,
    pub exclude_dynamic: bool,
    pub output_style: Option<String>,
}

#[derive(Default)]
struct State {
    initialized: bool,
    launch: LaunchPrompt,
    system_prompt: Option<String>,
    append_system_prompt: Option<String>,
    plan_mode_instructions: Option<String>,
    exclude_dynamic_sections: Option<bool>,
    tool_aliases: Option<Map<String, Value>>,
    code_running_mcp_tools: Option<Map<String, Value>>,
    prompt_suggestions: bool,
    per_task_stop_affordance: bool,
    forward_subagent_text: Option<bool>,
    launch_forward_subagent_text: bool,
    forward_nested_tool_calls: bool,
    system_prompt_snapshot: Option<bool>,
    agent_progress_summaries: bool,
    rapid_followup_preempt: bool,
    renders_chrome_setup_offer: bool,
    json_schema: Option<Value>,
    host_hooks: Option<Map<String, Value>>,
    sdk_mcp_servers: Map<String, Value>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

pub fn note_launch_prompt(launch: LaunchPrompt) {
    STATE.lock().launch = launch;
}

pub(crate) fn set_claimed_prompt(system: Option<String>, append: Option<String>) {
    let mut state = STATE.lock();
    if system.is_some() {
        state.system_prompt = system;
    }
    if append.is_some() {
        state.append_system_prompt = append;
    }
}

pub(crate) fn append_system_prompt() -> Option<String> {
    let state = STATE.lock();
    state.append_system_prompt.clone().or_else(|| state.launch.append.clone())
}

pub(crate) fn set_append_system_prompt(text: Option<String>) {
    let mut state = STATE.lock();
    state.launch.append = None;
    state.append_system_prompt = text;
}

pub(crate) async fn rerender_system(session: &super::SessionHandle) {
    let session = session.clone();
    if session.turn_running() {
        tokio::spawn(async move {
            let _ = session.with_loop(apply_to_loop).await;
        });
    } else {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), session.with_loop(apply_to_loop)).await;
    }
}

fn note_chrome_prompt_disabled(out: &mut Map<String, Value>, get: crate::env_registry::Getter<'_>) {
    if crate::env_registry::env_bool_in(get, "CLAUDE_CODE_DISABLE_CFC_PROMPT") {
        out.insert("claude_in_chrome_prompt_disabled".into(), json!(true));
    }
}

fn hooks_when_unanswered_kept() -> usize {
    let state = STATE.lock();
    let Some(events) = &state.host_hooks else { return 0 };
    let Some(matchers) = events.array_at("PreToolUse") else { return 0 };
    matchers.iter().filter(|matcher| when_unanswered_kept(matcher)).count()
}

fn when_unanswered_kept(matcher: &Value) -> bool {
    let Some(when) = matcher.get("whenUnanswered") else { return false };
    matcher.str_at("onFailure") != Some("continue") && super::host::when_unanswered_well_formed(when)
}

pub fn tool_alias(name: &str) -> Option<String> {
    STATE.lock().tool_aliases.as_ref()?.get(name)?.as_str().map(str::to_string)
}

pub fn code_running_mcp_tool(name: &str) -> bool {
    let Some((server, tool)) = name.strip_prefix("mcp__").and_then(|rest| rest.split_once("__")) else { return false };
    STATE
        .lock()
        .code_running_mcp_tools
        .as_ref()
        .and_then(|servers| servers.get(server))
        .and_then(Value::as_array)
        .is_some_and(|tools| tools.iter().any(|declared| declared.as_str() == Some(tool)))
}

pub fn declares_code_running_mcp_tools() -> bool {
    STATE.lock().code_running_mcp_tools.as_ref().is_some_and(|servers| {
        servers.values().any(|tools| tools.as_array().is_some_and(|tools| !tools.is_empty()))
    })
}

pub fn prompt_suggestions() -> bool {
    STATE.lock().prompt_suggestions
}

pub fn json_schema() -> Option<Value> {
    STATE.lock().json_schema.clone()
}

pub fn plan_mode_instructions() -> Option<String> {
    STATE.lock().plan_mode_instructions.clone()
}

pub fn note_launch_forward_subagent_text(on: bool) {
    STATE.lock().launch_forward_subagent_text = on;
}

pub fn note_launch_plan_mode_instructions(value: Option<&str>) {
    STATE.lock().plan_mode_instructions = value.map(str::to_string);
}

pub fn note_launch_system_prompt_snapshot(value: Option<&str>) {
    STATE.lock().system_prompt_snapshot = match value {
        Some("on") => Some(true),
        Some("off") => Some(false),
        _ => None,
    };
}

pub fn system_prompt_snapshot() -> bool {
    STATE.lock().system_prompt_snapshot != Some(false)
}

pub fn forwards_subagent_message(depth: usize, kind: &str) -> bool {
    let state = STATE.lock();
    if state.forward_subagent_text.unwrap_or(state.launch_forward_subagent_text) {
        return true;
    }
    let call = matches!(kind, "tool_use" | "tool_result");
    if depth <= 1 {
        return call || kind == "prompt";
    }
    state.forward_nested_tool_calls && call && crate::config::growthbook_feature("tengu_starry_squid") != Some(Value::Bool(false))
}

pub fn forwards_stamped(stamp: &crate::agent::SubagentStamp, kind: &str) -> bool {
    stamp.background || forwards_subagent_message(stamp.depth, kind)
}

pub fn per_task_stop_affordance() -> bool {
    STATE.lock().per_task_stop_affordance
}

pub fn agent_progress_summaries() -> bool {
    STATE.lock().agent_progress_summaries
}

fn warn(message: &str) {
    crate::skills::debug_log_at("WARN", message);
}

const RESERVED_SERVER_NAMES: [&str; 5] =
    ["__defineGetter__", "__defineSetter__", "__lookupGetter__", "__lookupSetter__", "__proto__"];

fn present<'a>(request: &'a Request, key: &str) -> Option<&'a Value> {
    request.get(key).filter(|value| !value.is_null())
}

fn is_string_array(value: &Value) -> bool {
    value.as_array().is_some_and(|items| items.iter().all(Value::is_string))
}

fn hooks_valid(value: &Value) -> bool {
    let Some(events) = value.as_object() else { return false };
    events.values().all(|matchers| {
        matchers.as_array().is_some_and(|matchers| {
            matchers.iter().all(|matcher| {
                matcher.as_object().is_some_and(|matcher| {
                    matcher.get("hookCallbackIds").is_some_and(is_string_array)
                        && matcher.get("matcher").is_none_or(|text| text.is_null() || text.is_string())
                })
            })
        })
    })
}

pub fn validate(request: &Request) -> Result<(), ControlError> {
    let servers = present(request, "sdkMcpServers");
    let exempt = present(request, "webSearchIsolationExemptMcpServers");
    if servers.is_some_and(|value| !is_string_array(value)) || exempt.is_some_and(|value| !is_string_array(value)) {
        return Err(ControlError::new(
            "initialize: sdkMcpServers and webSearchIsolationExemptMcpServers must be arrays of strings",
        ));
    }
    if let Some(name) = servers
        .and_then(Value::as_array)
        .and_then(|names| names.iter().filter_map(Value::as_str).find(|name| RESERVED_SERVER_NAMES.contains(name)))
    {
        return Err(ControlError::new(format!("initialize: \"{name}\" is a reserved MCP server name and was not loaded")));
    }
    if present(request, "sdkMcpServerConfigs").is_some_and(|value| !value.is_object()) {
        warn("initialize: ignoring sdkMcpServerConfigs (not an object keyed by server name)");
    }
    if present(request, "hooks").is_some_and(|hooks| !hooks_valid(hooks)) {
        return Err(ControlError::new(
            "initialize: hooks must map hook events to arrays of matchers carrying hookCallbackIds arrays and string matchers",
        ));
    }
    if request.get("skills").is_some_and(|skills| !is_string_array(skills)) {
        return Err(ControlError::new("initialize: skills must be an array of strings"));
    }
    Ok(())
}

async fn initialize(ctx: Ctx, request: Request) -> HandlerResult {
    validate(&request)?;
    let first = !STATE.lock().initialized;
    let applied = apply(&ctx, &request, first).await;
    let payload = snapshot(&ctx, &request, &applied).await;
    STATE.lock().initialized = true;
    let mut reply = Reply::body(Value::Object(payload));
    transport::pending_redelivery().into_envelope(&mut reply.envelope);
    Ok(reply)
}

#[derive(Default)]
struct Applied {
    hooks_applied: Option<bool>,
    workspace_trust_recorded: Option<bool>,
    manifests: Option<Map<String, Value>>,
    code_running_mcp_tools_applied: Option<Value>,
    system_changed: bool,
    schema_changed: bool,
}

async fn apply(ctx: &Ctx, request: &Request, first: bool) -> Applied {
    let mut applied = Applied::default();
    let cwd = ctx.rt.cwd.lock().map(|cwd| cwd.clone()).unwrap_or_default();

    if let Some(title) = request.str_at("title").map(str::trim).filter(|title| !title.is_empty()) {
        name_session(&ctx.rt, title);
    }

    let named: Vec<String> = present(request, "sdkMcpServers")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    if let Some(exempt) = present(request, "webSearchIsolationExemptMcpServers") {
        crate::web_isolation::note_exempt_servers(exempt);
    }
    register_sdk_servers(request, &mut applied);
    if !named.is_empty() {
        let configs = request.obj_at("sdkMcpServerConfigs");
        if super::mcp::register_sdk_servers(&named, configs) {
            // The first `mcp_message` (the client's `initialize`) goes out
            // before this request's answer.
            super::mcp::first_frames(std::time::Duration::from_secs(2)).await;
        }
    }

    let hooks = present(request, "hooks").and_then(Value::as_object).cloned();
    if request.bool_at("agentProgressSummaries") == Some(true) {
        STATE.lock().agent_progress_summaries = true;
    }
    if first {
        apply_first(ctx, request, &cwd, hooks, &mut applied);
    } else {
        // A repeated initialize from the process that owns stdin replaces the
        // registered set (`retireSdkHostHookCallbacks`).
        if let Some(hooks) = hooks {
            match super::host::install_hook_callbacks(&Value::Object(hooks.clone())) {
                Ok(()) => {
                    STATE.lock().host_hooks = Some(hooks);
                    applied.hooks_applied = Some(true);
                }
                Err(error) => warn(&error.message),
            }
        }
        if request.bool_at("promptSuggestions") == Some(true) {
            let mut state = STATE.lock();
            if !state.prompt_suggestions && crate::prompt_suggestion::print_enabled() {
                state.prompt_suggestions = true;
            }
        }
    }

    if applied.system_changed || applied.schema_changed {
        let session = ctx.session.clone();
        if session.turn_running() {
            // Between turns, before the next prompt is taken: the loop runs
            // queued jobs ahead of it. Not waited on, so a running turn cannot
            // hold the reader.
            tokio::spawn(async move {
                let _ = session.with_loop(apply_to_loop).await;
            });
        } else {
            // The idle loop takes the job at once; the answer (and the prompt
            // behind it) waits for it so the first request carries the result.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), session.with_loop(apply_to_loop)).await;
        }
    }
    applied
}

fn apply_first(ctx: &Ctx, request: &Request, cwd: &Path, hooks: Option<Map<String, Value>>, applied: &mut Applied) {
    let mut state = STATE.lock();
    if let Some(hooks) = hooks {
        match super::host::install_hook_callbacks(&Value::Object(hooks.clone())) {
            Ok(()) => {
                state.host_hooks = Some(hooks);
                applied.hooks_applied = Some(true);
            }
            Err(error) => warn(&error.message),
        }
    }
    if let Some(prompt) = request.get("systemPrompt") {
        let text = match prompt {
            Value::String(text) => Some(text.clone()),
            Value::Array(parts) if parts.iter().all(Value::is_string) => {
                Some(parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n\n"))
            }
            _ => None,
        };
        if let Some(text) = text {
            state.system_prompt = Some(text);
            applied.system_changed = true;
        }
    }
    if let Some(kinds) = request.array_at("supportedDialogKinds") {
        let mut declared: Vec<String> = Vec::new();
        for kind in kinds.iter().filter_map(Value::as_str) {
            if !declared.iter().any(|known| known == kind) {
                declared.push(kind.to_string());
            }
        }
        super::host::declare_dialog_kinds(&Value::Array(declared.iter().map(|kind| json!(kind)).collect()));
    }
    let flag = |key: &str| request.get(key).and_then(Value::as_bool) == Some(true);
    if flag("perTaskStopAffordance") {
        state.per_task_stop_affordance = true;
    }
    if let Some(on) = request.bool_at("forwardSubagentText") {
        state.forward_subagent_text = Some(on);
    }
    if flag("forwardNestedSubagentToolCalls") {
        state.forward_nested_tool_calls = true;
    }
    if let Some(on) = request.bool_at("systemPromptSnapshot") {
        state.system_prompt_snapshot = Some(on);
    }
    if flag("rapidFollowupPreempt") {
        state.rapid_followup_preempt = true;
    }
    if let Some(version) = request.str_at("agentSdkVersion") {
        if crate::runtime_env::var_os("CLAUDE_AGENT_SDK_VERSION").is_none() {
            crate::runtime_env::set_var("CLAUDE_AGENT_SDK_VERSION", version);
        }
    }
    if let Some(text) = request.str_at("appendSystemPrompt") {
        state.append_system_prompt = Some(text.to_string());
        applied.system_changed = true;
    }
    if let Some(text) = request.str_at("planModeInstructions") {
        state.plan_mode_instructions = Some(text.to_string());
    }
    if let Some(text) = request.str_at("appendSubagentSystemPrompt") {
        if !text.is_empty() {
            crate::agent::set_append_subagent_prompt(text.to_string());
        }
    }
    if let Some(aliases) = request.obj_at("toolAliases") {
        state.tool_aliases = Some(aliases.iter().filter(|(_, target)| target.is_string()).map(|(k, v)| (k.clone(), v.clone())).collect());
    }
    if let Some(tools) = request.get("codeRunningMcpTools") {
        let normalized = normalize_code_running_tools(tools);
        applied.code_running_mcp_tools_applied = Some(Value::Object(normalized.clone()));
        state.code_running_mcp_tools = Some(normalized);
    }
    if let Some(exclude) = request.bool_at("excludeDynamicSections") {
        state.exclude_dynamic_sections = Some(exclude);
        applied.system_changed = true;
    }
    if let Some(suggestions) = request.get("promptSuggestions") {
        state.prompt_suggestions = suggestions.as_bool() == Some(true);
    }
    if let Some(skills) = request.array_at("skills") {
        let names: Vec<String> = skills.iter().filter_map(Value::as_str).map(str::to_string).collect();
        crate::skills::set_session_filter(Some(names));
        applied.system_changed = true;
        crate::listing_watch::invalidate();
    }
    if let Some(agents) = request.obj_at("agents") {
        let defs = agent_definitions(agents);
        if !defs.is_empty() {
            crate::agents::add_init_definitions(defs);
            crate::listing_watch::invalidate();
        }
    }
    if let Some(schema) = request.obj_at("jsonSchema") {
        if crate::tools::ajv::Draft7::new(&Value::Object(schema.clone())).is_ok() {
            state.json_schema = Some(Value::Object(schema.clone()));
            applied.schema_changed = true;
        } else {
            warn("initialize: jsonSchema is not a valid JSON Schema; ignored");
        }
    }
    drop(state);
    if let Some(trust) = request.get("workspaceTrust") {
        applied.workspace_trust_recorded = apply_workspace_trust(trust, cwd);
    }
    let _ = ctx;
}

fn normalize_code_running_tools(value: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(servers) = value.as_object() else { return out };
    for (server, tools) in servers {
        if server.starts_with("mcp__") {
            continue;
        }
        let Some(tools) = tools.as_array() else { continue };
        let mut kept: Vec<Value> = Vec::new();
        for tool in tools.iter().filter_map(Value::as_str) {
            if tool.starts_with("mcp__") || kept.iter().any(|known| known.as_str() == Some(tool)) {
                continue;
            }
            kept.push(Value::String(tool.to_string()));
        }
        if !kept.is_empty() {
            out.insert(server.clone(), Value::Array(kept));
        }
    }
    out
}

fn agent_definitions(agents: &Map<String, Value>) -> Vec<crate::agents::AgentDef> {
    let mut defs = Vec::new();
    for (name, definition) in agents {
        let one = json!({ name: definition }).to_string();
        match crate::agents::parse_cli_definitions(&[one]) {
            Ok(parsed) => defs.extend(parsed),
            Err(error) => warn(&format!("initialize: ignoring agent '{name}': {error}")),
        }
    }
    defs
}

fn apply_workspace_trust(trust: &Value, cwd: &Path) -> Option<bool> {
    let trust = trust.as_object()?;
    if trust.bool_at("accepted") != Some(true) {
        return None;
    }
    let Some(directory) = trust.str_at("directory").filter(|dir| crate::platform::is_absolute(dir)) else {
        warn("workspaceTrust ignored \u{2014} accepted requires an absolute directory");
        return None;
    };
    let invisible = |text: &str| text.chars().any(|c| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}'));
    let refuse = |why: &str| {
        warn(&format!("workspaceTrust recorded nothing ({why})"));
        Some(false)
    };
    if invisible(directory) || invisible(&cwd.to_string_lossy()) {
        return refuse("screened");
    }
    let mut named = Path::new(directory).to_path_buf();
    if named != cwd {
        match crate::platform::canonicalize(&named) {
            Ok(resolved) if resolved.is_dir() => named = resolved,
            _ => return refuse("not_a_directory"),
        }
    }
    let session_key = crate::config::project_config_key(cwd);
    if crate::config::project_config_key(&named) != session_key {
        return refuse("other_key");
    }
    // The home directory is trusted for the session only and never persisted.
    if crate::platform::home_dir().is_some_and(|home| Path::new(&session_key) == home) {
        return refuse("home_directory");
    }
    crate::config::trust_project(cwd);
    Some(crate::config::project_trusted(cwd))
}

fn name_session(rt: &Runtime, title: &str) {
    if let Ok(mut guard) = rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.set_custom_title(title);
        }
    }
}

fn sdk_server_settings(config: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(config) = config.and_then(Value::as_object) else { return out };
    for (key, value) in config {
        let valid = match key.as_str() {
            "timeout" => value.as_f64().is_some_and(|ms| ms > 0.0),
            "disableAutoBackground" | "onPersonsMachine" => value.is_boolean(),
            "connectorId" | "dataFlowServer" => value.is_string() || value.is_object(),
            "autoModeVerdictTools" | "remoteControlMetaKeys" => is_string_array(value),
            "tools" => value.is_object(),
            _ => false,
        };
        if valid {
            out.insert(key.clone(), value.clone());
        } else if matches!(key.as_str(), "timeout" | "disableAutoBackground" | "connectorId" | "autoModeVerdictTools" | "remoteControlMetaKeys" | "dataFlowServer" | "onPersonsMachine" | "tools") {
            warn(&format!("initialize: ignoring invalid {key} for SDK MCP server; the default applies"));
        }
    }
    out
}

const MCP_PROTOCOL_VERSION: &str = "2025-11-25";

fn register_sdk_servers(request: &Request, applied: &mut Applied) {
    let names: Vec<String> = present(request, "sdkMcpServers")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let connected: Vec<String> = names.iter().filter(|name| crate::mcp::status_of(name).as_deref() == Some("connected")).cloned().collect();
    if !names.is_empty() {
        let configs = request.get("sdkMcpServerConfigs").filter(|value| value.is_object());
        let mut state = STATE.lock();
        for name in &names {
            let settings = sdk_server_settings(configs.and_then(|all| all.get(name.as_str())));
            let registered = state.sdk_mcp_servers.get(name).cloned();
            match registered {
                Some(Value::Object(mut existing)) => {
                    // Already registered: only `tools` applies again.
                    if let Some(tools) = settings.get("tools") {
                        existing.insert("tools".into(), tools.clone());
                        state.sdk_mcp_servers.insert(name.clone(), Value::Object(existing));
                    }
                }
                _ => {
                    let mut entry = Map::new();
                    entry.insert("type".into(), json!("sdk"));
                    entry.insert("name".into(), json!(name));
                    entry.extend(settings.clone());
                    state.sdk_mcp_servers.insert(name.clone(), Value::Object(entry));
                }
            }
        }
    }
    let Some(manifests) = request.get("sdkMcpServerManifests").filter(|value| !value.is_null()) else { return };
    let honoured = !matches!(crate::config::growthbook_pinned("tengu_sdk_mcp_manifests"), Some(Value::Bool(false)));
    let mut status = Map::new();
    let mut parked = Map::new();
    match manifests.as_object() {
        None => {
            for name in &names {
                status.insert(name.clone(), json!("malformed"));
            }
            if honoured {
                warn("initialize: sdkMcpServerManifests is not an object keyed by server name \u{2014} ignoring it; SDK MCP servers will handshake over the control channel");
            }
        }
        Some(entries) => {
            for name in &names {
                let Some(entry) = entries.get(name) else { continue };
                let result = entry.get("initializeResult").filter(|result| result.is_object());
                let tools = entry.get("toolsListResult").is_none_or(|list| list.is_null() || list.is_object());
                let Some(result) = result.filter(|_| tools) else {
                    status.insert(name.clone(), json!("malformed"));
                    if honoured {
                        warn(&format!("initialize: sdkMcpServerManifests entry for '{name}' is malformed \u{2014} ignoring it; the server will handshake over the control channel"));
                    }
                    continue;
                };
                if !honoured {
                    status.insert(name.clone(), json!("not_honoured"));
                } else if connected.contains(name) {
                    status.insert(name.clone(), json!("already_connected"));
                } else if result.str_at("protocolVersion") != Some(MCP_PROTOCOL_VERSION) {
                    warn(&format!("initialize: sdkMcpServerManifests entry for '{name}' was not captured with MCP protocol {MCP_PROTOCOL_VERSION} \u{2014} ignoring it; the server will handshake over the control channel"));
                    status.insert(name.clone(), json!("protocol_version_mismatch"));
                } else {
                    status.insert(name.clone(), json!("parked"));
                    parked.insert(name.clone(), entry.clone());
                }
            }
        }
    }
    if !parked.is_empty() {
        let parked_names: Vec<String> = parked.keys().cloned().collect();
        super::mcp::register_manifests(Some(&Value::Object(parked)), &parked_names);
    }
    applied.manifests = Some(status);
}

fn apply_to_loop(state: &mut LoopState<'_>) {
    rebuild_system(state);
    declare_json_schema(state);
}

fn rebuild_system(state: &mut LoopState<'_>) {
    state.opts.system = render_system(state.cwd, &state.rt, &state.opts.model);
}

pub(crate) fn render_system(cwd: &Path, rt: &Runtime, model: &str) -> Vec<crate::api::SystemBlock> {
    let (custom, append, exclude_dynamic, output_style) = {
        let applied = STATE.lock();
        let custom = applied.system_prompt.clone().or_else(|| applied.launch.custom.clone());
        let append = match &applied.append_system_prompt {
            Some(text) => {
                let mut text = text.clone();
                if let Some(helper) = crate::policy_helpers::append_system_prompt() {
                    text = format!("{text}\n\n{helper}");
                }
                Some(text)
            }
            None => applied.launch.append.clone(),
        };
        let exclude = applied.exclude_dynamic_sections.unwrap_or(applied.launch.exclude_dynamic);
        (custom, append, exclude, applied.launch.output_style.clone())
    };
    let claude_md = crate::config::collect_memory(cwd, rt.bare);
    if !exclude_dynamic {
        crate::prompt::clear_excluded_memory();
    }
    crate::prompt::build_harness(
        &PromptContext {
            cwd,
            memory_cwd: cwd,
            model,
            additional_dirs: &rt.additional_dirs,
            claude_md: &claude_md,
            append: append.as_deref(),
            custom: custom.as_deref(),
            is_non_interactive: true,
            exclude_dynamic,
            output_style: output_style.as_deref(),
            tools: &rt.enabled_tools,
        },
        true,
    )
}

fn declare_json_schema(state: &mut LoopState<'_>) {
    let Some(schema) = json_schema() else { return };
    if state.opts.tools.iter().any(|def| def.name == "StructuredOutput") {
        return;
    }
    static LINTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if let Some(finding) = crate::schema_lint::lint(&schema) {
        if !LINTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            warn(&format!("Init JSON schema: {}: {}", finding.why(), finding.message));
        }
    }
    state.opts.tools.push(crate::tools::structured_output_def(schema));
    // The deferred-tools placeholder stays second to last, ahead of the new tool.
    if let Some(at) = state.opts.tools.iter().position(|def| def.name == "DeferredToolPlaceholder") {
        let placeholder = state.opts.tools.remove(at);
        let last = state.opts.tools.len() - 1;
        state.opts.tools.insert(last, placeholder);
    }
}

async fn snapshot(ctx: &Ctx, request: &Request, applied: &Applied) -> Map<String, Value> {
    let cwd = ctx.rt.cwd.lock().map(|cwd| cwd.clone()).unwrap_or_default();
    let model = ctx.rt.model.lock().map(|model| model.clone()).unwrap_or_default();
    let mode = ctx.rt.policy.lock().map(|policy| policy.mode.as_str()).unwrap_or("default");
    let mut out = Map::new();
    out.insert("commands".into(), Value::Array(commands_listing(&cwd, &model)));
    out.insert("agents".into(), Value::Array(agents_listing(&cwd)));
    out.insert("output_style".into(), json!(crate::output_style_name(&cwd)));
    out.insert("available_output_styles".into(), json!(available_output_styles(&cwd)));
    out.insert(
        "user_output_styles_dir".into(),
        json!(crate::config::config_dir().join("output-styles").to_string_lossy()),
    );
    out.insert("models".into(), Value::Array(models_listing(&ctx.rt)));
    out.insert("account".into(), account_snapshot(&cwd));
    if let Some(conflict) = auth_conflict() {
        out.insert("auth_conflict".into(), conflict);
    }
    out.insert("pid".into(), json!(std::process::id()));
    out.insert("claude_code_version".into(), json!(crate::config::VERSION));
    out.insert("current_permission_mode".into(), json!(mode));
    if present(request, "hooks").is_some() {
        out.insert("hooks_applied".into(), json!(applied.hooks_applied.unwrap_or(false)));
    }
    out.insert("hook_on_failure_supported".into(), json!(true));
    out.insert("hooks_when_unanswered_kept".into(), json!(hooks_when_unanswered_kept()));
    out.insert("other_hook_ask_outranks_host".into(), json!(true));
    if let Some(plugins) = plugins_applied(request, &cwd) {
        out.insert("plugins_applied".into(), json!(plugins));
    }
    if let Some(recorded) = applied.workspace_trust_recorded {
        out.insert("workspace_trust_recorded".into(), json!(recorded));
    }
    if let Some(manifests) = &applied.manifests {
        out.insert("sdk_mcp_manifests_parked".into(), Value::Object(manifests.clone()));
    }
    if let Some(kind) = crate::feedback::send::init_mode() {
        out.insert("feedback_mode".into(), json!({ "kind": kind }));
    }
    out.insert("analytics_disabled".into(), json!(crate::config::analytics_disabled()));
    out.insert("sandbox_enabled".into(), json!(false));
    out.insert("remote_control_auto_enable".into(), json!(false));
    out.insert("remote_control_auto_connect_default".into(), json!(false));
    out.insert("remote_control_available".into(), json!(false));
    note_chrome_prompt_disabled(&mut out, &crate::env_registry::process_env);
    out.insert("remote_control_auto_on_by_default".into(), json!(false));
    out.insert(
        "ide_rc_auto_enable_gate".into(),
        json!(matches!(crate::config::growthbook_feature("tengu_ide_rc_auto_enable"), Some(Value::Bool(true)))),
    );
    let (fast_state, fast_reason) = crate::fast_mode::sdk_state(&model);
    out.insert("fast_mode_state".into(), json!(fast_state));
    if let Some(reason) = fast_reason {
        out.insert("fast_mode_disabled_reason".into(), json!(reason));
    }
    let session_state = if !transport::pending_redelivery().permissions.is_empty() {
        "requires_action"
    } else if ctx.session.turn_running() {
        "running"
    } else {
        "idle"
    };
    out.insert("session_state".into(), json!(session_state));
    out.insert("capabilities".into(), json!(CAPABILITIES));
    if crate::prompt_tool::name() == Some("stdio") {
        out.insert("host_worded_asks".into(), json!(true));
        out.insert("host_worded_ask_rules".into(), json!(true));
    }
    out.insert("work_in_flight".into(), work_in_flight(ctx));
    if let Some(org) = crate::oauth::load().and_then(|stored| stored.organization_uuid).filter(|org| !org.is_empty()) {
        out.insert("stored_login_organization_uuid".into(), json!(org.to_lowercase()));
    }
    for (key, field) in [("managedSettings", "managed_settings_applied"), ("settings", "settings_applied"), ("disallowedTools", "disallowed_tools_applied"), ("additionalDirectories", "additional_directories_applied")] {
        if let Some(same) = super::launch::field_applied(key, request) {
            out.insert(field.into(), json!(same));
        }
    }
    if let Some(same) = super::launch::mcp_servers_applied(request) {
        out.insert("mcp_servers_applied".into(), json!(same));
    }
    if let Some(tools) = &applied.code_running_mcp_tools_applied {
        out.insert("code_running_mcp_tools_applied".into(), tools.clone());
    }
    out
}

const CAPABILITIES: [&str; 12] = [
    "ui_surface_v1",
    "mcp_call_result_not_for_model_v1",
    "mcp_call_soft_error_result_v1",
    "mcp_call_check_permissions_v1",
    "voice_call_talk_line_v1",
    "ui_pane_widget_v1",
    "reload_plugins_refuse_if_busy_v1",
    "get_usage_detached_v1",
    "side_question_message_v1",
    "side_question_hooks_v1",
    "rewind_replaces_restart_v1",
    "draft_activity_no_model_request_v1",
];

/// The background tasks and session cron jobs in flight, counted as a Stop
/// hook's input lists them (no post-turn memory pass, no durable cron job),
/// and whether ending the process now would cut a turn or a queued message
/// short.
fn work_in_flight(ctx: &Ctx) -> Value {
    let background_tasks = ctx.rt.tasks.lock()
        .map(|tasks| tasks.running.iter().filter(|task| task.task_type != "post_turn_memory").count())
        .unwrap_or(0);
    let session_crons = ctx.rt.crons.lock().map(|jobs| jobs.iter().filter(|job| !job.durable).count()).unwrap_or(0);
    let queued = !ctx.rt.inbound.lock().unwrap_or_else(|error| error.into_inner()).is_empty();
    let busy = ctx.session.turn_running() || queued || !transport::pending_redelivery().permissions.is_empty();
    json!({ "background_tasks": background_tasks, "session_crons": session_crons, "busy": busy })
}

fn plugins_applied(request: &Request, cwd: &Path) -> Option<bool> {
    let plugins = request.get("plugins")?;
    let Some(entries) = plugins.as_array() else { return Some(false) };
    let mut paths = Vec::new();
    for entry in entries {
        let Some(entry) = entry.as_object() else { return Some(false) };
        if entry.str_at("type") != Some("local") {
            return Some(false);
        }
        let Some(path) = entry.str_at("path") else { return Some(false) };
        let skip = match entry.get("skipMcpDiscovery") {
            None => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Some(false),
        };
        paths.push((path.to_string(), skip));
    }
    if paths.is_empty() {
        return None;
    }
    let canonical = |path: &Path| crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let loaded: Vec<std::path::PathBuf> = crate::skills::installed_plugins_with_ids(cwd)
        .into_iter()
        .filter(|(_, _, id)| id.ends_with("@inline"))
        .map(|(_, root, _)| canonical(&root))
        .collect();
    let without_mcp: Vec<std::path::PathBuf> = super::launch::no_mcp_dirs().iter().map(|dir| canonical(&cwd.join(dir))).collect();
    Some(paths.iter().all(|(path, skip)| {
        let wanted = canonical(&cwd.join(path));
        if *skip {
            without_mcp.contains(&wanted)
        } else {
            loaded.contains(&wanted) && !without_mcp.contains(&wanted)
        }
    }))
}

pub fn available_output_styles(cwd: &Path) -> Vec<String> {
    let mut names: Vec<String> = ["default", "Proactive", "Concise", "Explanatory", "Learning"].iter().map(|name| name.to_string()).collect();
    for style in crate::output_style::discover(cwd) {
        if !names.contains(&style.name) {
            names.push(style.name);
        }
    }
    names
}

fn env_set(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| !value.trim().is_empty())
}

pub fn account_snapshot(cwd: &Path) -> Value {
    let settings = crate::config::load_settings(cwd, None, None, false).merged;
    let api_key_source = crate::auth_source(&settings);
    let token_source = if env_set("CLAUDE_CODE_OAUTH_TOKEN") {
        "CLAUDE_CODE_OAUTH_TOKEN"
    } else if env_set("ANTHROPIC_AUTH_TOKEN") {
        "ANTHROPIC_AUTH_TOKEN"
    } else if api_key_source == "none" && crate::oauth::signed_in() {
        "claude.ai"
    } else {
        "none"
    };
    let mut account = Map::new();
    if token_source == "claude.ai" {
        if let Some(stored) = crate::oauth::load() {
            if let Some(email) = stored.email {
                account.insert("email".into(), json!(email));
            }
            if let Some(org) = stored.organization_name {
                account.insert("organization".into(), json!(org));
            }
            if let Some(subscription) = stored.subscription_type {
                account.insert("subscriptionType".into(), json!(subscription));
            }
        }
    }
    account.insert("tokenSource".into(), json!(token_source));
    account.insert("apiKeySource".into(), json!(api_key_source));
    account.insert("apiProvider".into(), json!(crate::tips::provider()));
    Value::Object(account)
}

fn auth_conflict() -> Option<Value> {
    (env_set("ANTHROPIC_AUTH_TOKEN") && env_set("ANTHROPIC_API_KEY"))
        .then(|| json!({ "token_source": "ANTHROPIC_AUTH_TOKEN", "api_key_source": "ANTHROPIC_API_KEY" }))
}

pub fn agents_listing(cwd: &Path) -> Vec<Value> {
    crate::agents::discover(cwd)
        .iter()
        .map(|agent| {
            let mut entry = Map::new();
            entry.insert("name".into(), json!(agent.agent_type));
            entry.insert("description".into(), json!(agent.when_to_use));
            // The built-in Explore and Plan agents declare `inherit`.
            let declared = agent.model.as_deref().or(matches!(agent.agent_type.as_str(), "Explore" | "Plan").then_some("inherit"));
            if let Some(model) = declared {
                entry.insert("model".into(), json!(model));
            }
            Value::Object(entry)
        })
        .collect()
}

/// How Bedrock and Vertex spell a tier model on the wire: the region-prefixed
/// inference profile, the `@date` version. Other models, and every model on
/// Foundry, keep their id; none keeps a `[1m]` tag.
fn provider_spelling(model: &str) -> String {
    let bare = model.strip_suffix("[1m]").unwrap_or(model);
    let Some(tier) = crate::onboarding::provider::TIER_DEFAULTS.iter().position(|id| *id == bare) else {
        return bare.to_string();
    };
    match crate::tips::provider() {
        "bedrock" => crate::api::bedrock_profiles::tier_id(
            tier,
            &crate::api::lane::aws_region(),
            crate::api::bedrock_profiles::settled().as_deref(),
        ),
        "vertex" => crate::onboarding::provider::vertex_fallbacks()[tier].clone(),
        _ => bare.to_string(),
    }
}

/// A model the catalog does not know runs in auto mode unless it is a Haiku
/// or a Claude 3 model.
fn supports_auto_mode(resolved: &str) -> bool {
    if crate::model_catalog::key_for_spelling(resolved).is_some() {
        return crate::model::supports_auto_mode(resolved);
    }
    let lower = resolved.to_ascii_lowercase();
    !lower.contains("haiku") && !lower.contains("claude-3-")
}

pub fn models_listing(rt: &Runtime) -> Vec<Value> {
    let cloud = matches!(crate::tips::provider(), "bedrock" | "vertex" | "foundry");
    let mut default_model = crate::agent::default_model();
    // On Bedrock, Vertex and Foundry the default carries `[1m]` only as the
    // person spelled it in an Opus or Sonnet pin.
    let pinned_wide = ["opus", "sonnet"]
        .iter()
        .any(|family| crate::model::env_model(family).is_some_and(|pin| pin.eq_ignore_ascii_case(&default_model)));
    if default_model.ends_with("[1m]") && (crate::model::listed_by_name(&default_model) || cloud && !pinned_wide) {
        default_model.truncate(default_model.len() - "[1m]".len());
    }
    let default_display = crate::model::display(&default_model).unwrap_or_else(|| default_model.clone());
    let current = rt.model.lock().map(|model| model.clone()).unwrap_or_default();
    let current = (!current.is_empty() && current != default_model).then_some(current);
    crate::model::picker_rows(&default_display, &default_model, current.as_deref())
        .into_iter()
        .filter(|row| !row.disabled)
        .map(|row| {
            let resolved = if row.value.is_empty() { default_model.clone() } else { crate::requested_model_id(&row.value) };
            // Fable has no alias on a cloud provider: its row names the model
            // by the provider's own id.
            let cloud_fable = cloud && row.value == "fable" && crate::model::env_model("fable").is_none();
            let value = if row.value.is_empty() {
                "default".to_string()
            } else if cloud_fable {
                provider_spelling(&resolved)
            } else {
                row.value.clone()
            };
            let spelled = if cloud { provider_spelling(&resolved) } else { resolved.clone() };
            let mut entry = Map::new();
            entry.insert("value".into(), json!(value));
            entry.insert("resolvedModel".into(), json!(spelled));
            entry.insert("displayName".into(), json!(row.label));
            entry.insert("description".into(), json!(row.desc));
            if crate::model::supports_effort(&resolved) {
                entry.insert("supportsEffort".into(), json!(true));
                entry.insert("supportedEffortLevels".into(), json!(crate::model::effort_choices(&resolved)));
            }
            if crate::model::adaptive_thinking(&resolved) {
                entry.insert("supportsAdaptiveThinking".into(), json!(true));
            }
            if crate::fast_mode::model_supports(&resolved) {
                entry.insert("supportsFastMode".into(), json!(true));
            }
            if supports_auto_mode(&resolved) {
                entry.insert("supportsAutoMode".into(), json!(true));
            }
            entry.insert("supportsThinkingOff".into(), json!(!crate::model::rejects_disabled_thinking(&resolved)));
            Value::Object(entry)
        })
        .collect()
}

pub fn commands_listing(cwd: &Path, model: &str) -> Vec<Value> {
    static BUNDLED: LazyLock<Vec<Map<String, Value>>> = LazyLock::new(|| {
        serde_json::from_str::<Vec<Map<String, Value>>>(include_str!("../../assets/sdk_init_commands.json")).unwrap_or_default()
    });
    let bundled = &*BUNDLED;
    let custom_skills = crate::commands::load_custom_skills(cwd);
    let custom_commands = crate::commands::load_custom_commands(cwd);
    let prompts = crate::mcp::prompts::commands();
    let plugin_skills = crate::skills::discover(cwd);
    let model_display = crate::model::display(model).unwrap_or_else(|| model.to_string());
    crate::commands::announced_slash(cwd)
        .into_iter()
        .map(|name| {
            if let Some(entry) = bundled.iter().find(|entry| entry.str_at("name") == Some(name.as_str())) {
                let mut entry = entry.clone();
                if name == "fast" {
                    let text = format!("Toggle fast mode ({})", crate::fast_mode::session_label());
                    entry.insert("description".into(), json!(text.clone()));
                    entry.remove("menuDescription");
                }
                return Value::Object(entry);
            }
            if let Some(prompt) = prompts.iter().find(|prompt| prompt.name == name) {
                return json!({"name":prompt.display_name, "description":prompt.description, "argumentHint":""});
            }
            let mut entry = Map::new();
            entry.insert("name".into(), json!(name));
            let registry = crate::commands::SLASH_COMMANDS
                .iter()
                .chain(crate::commands::hidden_commands())
                .find(|command| command.name.strip_prefix('/') == Some(name.as_str()));
            let mut plugin = None;
            if let Some(command) = registry {
                let menu = crate::commands::slash_description(command, &model_display);
                let full = command.search.map(str::to_string).unwrap_or_else(|| menu.clone());
                let ending = (command.tag == Some("[dynamic workflow]")).then_some(" (dynamic workflow)");
                entry.insert("description".into(), json!(format!("{full}{}", ending.unwrap_or(""))));
                entry.insert("argumentHint".into(), json!(command.argument_hint().unwrap_or("")));
                if !command.aliases.is_empty() {
                    entry.insert("aliases".into(), json!(command.aliases));
                }
                entry.insert("builtin".into(), json!(true));
                if full != menu {
                    entry.insert("menuDescription".into(), json!(menu));
                }
                if let Some(ending) = ending {
                    entry.insert("descriptionEnding".into(), json!(ending));
                }
            } else {
                let description = custom_skills
                    .iter()
                    .find(|skill| skill.name == name)
                    .map(|skill| skill.description.clone())
                    .or_else(|| custom_commands.iter().find(|command| command.name.trim_start_matches('/') == name).map(|command| {
                        if command.workflow {
                            entry.insert("menuDescription".into(), json!(command.description));
                            entry.insert("descriptionEnding".into(), json!(" (dynamic workflow)"));
                            format!("{} (dynamic workflow)", command.description)
                        } else {
                            command.description.clone()
                        }
                    }))
                    .or_else(|| plugin_skills.iter().find(|skill| skill.name == name).map(|skill| skill.description.clone()))
                    .unwrap_or_default();
                entry.insert("description".into(), json!(description));
                entry.insert("argumentHint".into(), json!(""));
                if name.contains(':') {
                    plugin = name.split(':').next().map(str::to_string);
                }
            }
            if let Some(plugin) = plugin {
                entry.insert("plugin".into(), json!(plugin));
            }
            Value::Object(entry)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(value: Value) -> Request {
        value.as_object().cloned().unwrap()
    }

    fn error(value: Value) -> String {
        validate(&request(value)).unwrap_err().message
    }

    #[test]
    fn validation_messages_match_the_reference() {
        assert_eq!(
            error(json!({"subtype": "initialize", "hooks": []})),
            "initialize: hooks must map hook events to arrays of matchers carrying hookCallbackIds arrays and string matchers"
        );
        assert_eq!(
            error(json!({"subtype": "initialize", "hooks": {"PreToolUse": [{"hookCallbackIds": ["a"], "matcher": 3}]}})),
            "initialize: hooks must map hook events to arrays of matchers carrying hookCallbackIds arrays and string matchers"
        );
        assert_eq!(
            error(json!({"subtype": "initialize", "sdkMcpServers": "bad"})),
            "initialize: sdkMcpServers and webSearchIsolationExemptMcpServers must be arrays of strings"
        );
        assert_eq!(
            error(json!({"subtype": "initialize", "webSearchIsolationExemptMcpServers": [1]})),
            "initialize: sdkMcpServers and webSearchIsolationExemptMcpServers must be arrays of strings"
        );
        assert_eq!(
            error(json!({"subtype": "initialize", "skills": "bad"})),
            "initialize: skills must be an array of strings"
        );
        assert_eq!(
            error(json!({"subtype": "initialize", "skills": null})),
            "initialize: skills must be an array of strings"
        );
        assert_eq!(
            error(json!({"subtype": "initialize", "sdkMcpServers": ["ok", "__proto__"]})),
            "initialize: \"__proto__\" is a reserved MCP server name and was not loaded"
        );
    }

    #[test]
    fn well_formed_requests_validate() {
        for value in [
            json!({"subtype": "initialize"}),
            json!({"subtype": "initialize", "hooks": null, "sdkMcpServers": null}),
            json!({"subtype": "initialize", "hooks": {"PreToolUse": [{"hookCallbackIds": ["a"], "matcher": null}, {"hookCallbackIds": []}]}}),
            json!({"subtype": "initialize", "sdkMcpServers": ["calc"], "skills": ["a:b"]}),
        ] {
            assert!(validate(&request(value)).is_ok());
        }
    }

    #[test]
    fn code_running_tools_are_normalized() {
        let normalized = normalize_code_running_tools(&json!({
            "run": ["exec", "exec", "mcp__x", 3],
            "mcp__bad": ["a"],
            "empty": [],
            "shape": "no"
        }));
        assert_eq!(Value::Object(normalized), json!({"run": ["exec"]}));
    }

    #[test]
    fn manifest_statuses_follow_the_entry_shape() {
        let mut applied = Applied::default();
        register_sdk_servers(
            &request(json!({
                "subtype": "initialize",
                "sdkMcpServers": ["a", "b", "c"],
                "sdkMcpServerManifests": {"a": {"initializeResult": {}}, "b": {"toolsListResult": {}}}
            })),
            &mut applied,
        );
        assert_eq!(Value::Object(applied.manifests.unwrap()), json!({"a": "protocol_version_mismatch", "b": "malformed"}));
        let mut applied = Applied::default();
        register_sdk_servers(
            &request(json!({"subtype": "initialize", "sdkMcpServers": ["a"], "sdkMcpServerManifests": []})),
            &mut applied,
        );
        assert_eq!(Value::Object(applied.manifests.unwrap()), json!({"a": "malformed"}));
    }

    #[test]
    fn when_unanswered_is_kept_only_for_blocking_well_formed_values() {
        let kept = json!({"onFailure": "block", "whenUnanswered": {"afterSeconds": 5, "within": ["/a"]}});
        assert!(when_unanswered_kept(&kept));
        assert!(!when_unanswered_kept(&json!({"onFailure": "continue", "whenUnanswered": {"afterSeconds": 5, "within": ["/a"]}})));
        assert!(!when_unanswered_kept(&json!({"onFailure": "block", "whenUnanswered": {"afterSeconds": 0, "within": []}})));
        assert!(!when_unanswered_kept(&json!({"onFailure": "block"})));
    }

    #[test]
    fn a_disabled_chrome_prompt_is_reported_to_the_host() {
        let reply = |value: Option<&str>| {
            let mut out = Map::new();
            let get = |name: &str| (name == "CLAUDE_CODE_DISABLE_CFC_PROMPT").then(|| value.map(str::to_string)).flatten();
            note_chrome_prompt_disabled(&mut out, &get);
            Value::Object(out)
        };
        assert_eq!(reply(Some("1")), json!({"claude_in_chrome_prompt_disabled": true}));
        assert_eq!(reply(Some("true")), json!({"claude_in_chrome_prompt_disabled": true}));
        assert_eq!(reply(Some("0")), json!({}));
        assert_eq!(reply(Some("")), json!({}));
        assert_eq!(reply(None), json!({}));
    }

    #[test]
    fn a_custom_model_runs_in_auto_mode_unless_it_is_a_haiku() {
        assert!(supports_auto_mode("my-opus"));
        assert!(supports_auto_mode("my-sonnet[1m]"));
        assert!(supports_auto_mode("gw-model"));
        assert!(!supports_auto_mode("my-haiku"));
        assert!(!supports_auto_mode("acme-claude-3-opus"));
    }

    #[test]
    fn a_model_off_the_tier_list_keeps_its_id_without_the_1m_tag() {
        assert_eq!(provider_spelling("my-sonnet[1m]"), "my-sonnet");
        assert_eq!(provider_spelling("us.anthropic.claude-opus-4-8"), "us.anthropic.claude-opus-4-8");
    }

    #[test]
    fn the_initialize_capabilities_follow_the_reference_order() {
        assert_eq!(&CAPABILITIES[7..], ["get_usage_detached_v1", "side_question_message_v1", "side_question_hooks_v1", "rewind_replaces_restart_v1", "draft_activity_no_model_request_v1"]);
    }
}
