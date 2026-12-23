use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde_json::{json, Map, Value};
use tokio::io::AsyncBufReadExt;

use crate::api::{ApiClient, ToolDef};
use crate::permissions::{Mode, PermissionPolicy};
use crate::tools::{self, Runtime};

const LATEST_PROTOCOL: &str = "2025-11-25";
const SUPPORTED_PROTOCOLS: [&str; 5] = [LATEST_PROTOCOL, "2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];

pub(crate) fn negotiated_protocol(params: &Value) -> &str {
    let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
    if SUPPORTED_PROTOCOLS.contains(&asked) { asked } else { LATEST_PROTOCOL }
}
const METHOD_NOT_FOUND: i64 = -32601;
const INTERNAL_ERROR: i64 = -32603;

struct Served {
    def: ToolDef,
    listed: Value,
}

fn served_tools(cwd: &Path, model: &str) -> Vec<Served> {
    let listed: Vec<Value> = serde_json::from_str(&crate::bundled_assets::MCP_SERVE_TOOLS.decode()).unwrap_or_default();
    let own: Vec<ToolDef> = tools::real_defs(model, "default", true).into_iter().chain(tools::deferred_defs()).collect();
    let month = chrono::Local::now().format("%B %Y").to_string();
    // The last source that sets it wins, as in the merged settings.
    let bash_cap = crate::config::load_settings(cwd, None, None, false)
        .per_source
        .iter()
        .rev()
        .find_map(|(_, source)| source.get("bashOutputMaxChars").and_then(Value::as_f64))
        .map(|chars| chars.clamp(4000.0, 128_000.0) as u64);
    listed
        .into_iter()
        .filter_map(|mut listed| {
            let name = listed.get("name")?.as_str()?.to_string();
            let schema = listed.get("inputSchema")?.clone();
            if let Some(def) = own.iter().find(|def| def.name == name && def.input_schema == schema) {
                listed["inputSchema"] = def.input_schema.clone();
            }
            strip_privileged(&mut listed["inputSchema"]);
            if name == "WebSearch" {
                let text = listed.get("description")?.as_str()?.replace("November 2026", &month);
                listed["description"] = Value::String(text);
            }
            if name == "Bash" {
                if let Some(cap) = bash_cap {
                    listed["maxResultSizeChars"] = json!(cap);
                }
                if let Value::String(text) = &mut listed["description"] {
                    tools::bash_search_note(text);
                }
            }
            if name == "Agent" {
                listed["preserveToolUseResultInSubagents"] = json!(crate::config::growthbook_pinned("tengu_velvety_sprout") == Some(Value::Bool(true)));
                let text = with_agent_types(listed.get("description")?.as_str()?, &agent_types(cwd));
                listed["description"] = Value::String(text);
            }
            if name == "Workflow" {
                let text = crate::effort_command::with_size_guideline(listed.get("description")?.as_str()?, cwd);
                listed["description"] = Value::String(text);
            }
            let def = ToolDef {
                name,
                description: listed.get("description")?.as_str()?.to_string(),
                input_schema: listed.get("inputSchema")?.clone(),
                defer_loading: false,
            };
            Some(Served { def, listed })
        })
        .collect()
}

const AGENT_TYPES: &str = "Available agent types:\n";
const AFTER_AGENT_TYPES: &str = "\n\nWhen using the Agent tool";

fn with_agent_types(description: &str, rows: &str) -> String {
    let Some(start) = description.find(AGENT_TYPES) else { return description.to_string() };
    let end = description[start..].find(AFTER_AGENT_TYPES).map_or(description.len(), |at| start + at);
    let block = if rows.is_empty() { String::new() } else { format!("{AGENT_TYPES}{rows}") };
    format!("{}{block}{}", &description[..start], &description[end..])
}

fn agent_types(cwd: &Path) -> String {
    let untrusted: Vec<String> = if crate::config::project_trusted(cwd) {
        Vec::new()
    } else {
        crate::agents::discover(cwd)
            .into_iter()
            .filter(|agent| agent.source == crate::agents::AgentSource::Project)
            .map(|agent| format!("- {}: ", agent.agent_type))
            .collect()
    };
    let listing = crate::agents::listing(cwd, false, false, None);
    let mut rows: Vec<&str> = Vec::new();
    let mut dropping = false;
    for line in listing.lines() {
        if line.starts_with("- ") {
            dropping = untrusted.iter().any(|prefix| line.starts_with(prefix.as_str()));
        }
        if !dropping {
            rows.push(line);
        }
    }
    rows.join("\n")
}

fn runtime(cwd: &Path, model: &str, enabled: Vec<String>, debug: bool) -> Result<Arc<Runtime>> {
    let settings = crate::config::load_settings(cwd, None, None, false).merged;
    let api = ApiClient::from_settings(&settings, Some(model), false)?;
    let session_id = uuid::Uuid::new_v4().to_string();
    api.replace_session_id(&session_id)?;
    crate::skills::init_debug_log(&session_id, debug.then_some(""), None);
    let policy = PermissionPolicy::new(Mode::BypassPermissions, &[], &[], &[], cwd.to_path_buf(), Vec::new(), false);
    let hooks = Arc::new(crate::hooks::HookRunner::new(crate::config::Hooks::default(), cwd.to_path_buf(), false));
    let session = Arc::new(Mutex::new(None));
    // Bash records its landing directory under the project directory, which
    // a served session never creates through a transcript.
    let project_dir = crate::config::project_dir(cwd);
    let _ = std::fs::create_dir_all(&project_dir);
    Ok(Arc::new(Runtime {
        code_mode: Default::default(),
        cwd: Mutex::new(cwd.to_path_buf()),
        additional_dirs: Vec::new(),
        project_dir,
        cron_project: crate::platform::canonicalize(&cwd).unwrap_or_else(|_| cwd.to_path_buf()),
        api,
        model: Mutex::new(model.to_string()),
        configured_model: Default::default(),
        small_model: settings.small_fast_model.clone().or_else(|| crate::model::newest("haiku")).unwrap_or_else(|| crate::DEFAULT_SMALL_MODEL.to_string()),
        fallback_models: Vec::new(),
        effort: Mutex::new(crate::model::default_effort(model)),
        owner_session_id: session_id,
        abort: Arc::new(AtomicBool::new(false)),
        classifier_notice: Arc::new(crate::agent::AutoNoticeGate::default()),
        interactive: false,
        single_shot: true,
        bare: false,
        disable_slash_commands: false,
        thinking_updates: false,
        depth: 0,
        todos: Mutex::new(Vec::new()),
        read_files: Mutex::new(HashMap::new()),
        read_states: Mutex::new(HashMap::new()),
        context_room: Default::default(),
        media_limits: Default::default(),
        start_only: Mutex::new(Default::default()),
        usage: Mutex::new(Default::default()),
        policy: Arc::new(Mutex::new(policy)),
        hooks,
        crons: Arc::new(Mutex::new(Vec::new())),
        cron_armed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        total_cost: Arc::new(Mutex::new(0.0)),
        usage_reported: Arc::new(Mutex::new(HashMap::new())),
        session_usage: Arc::new(Mutex::new(HashMap::new())),
        cost_since_result: Arc::new(Mutex::new(HashMap::new())),
        subagent_stats: Arc::new(Mutex::new(Default::default())),
        result_index: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        permission_denials: Arc::new(Mutex::new(Vec::new())),
        session: session.clone(),
        classifier_session: session,
        session_persistence: false,
        loaded_tools: Mutex::new(Vec::new()),
        mcp_announcements: Mutex::new(Default::default()),
        enabled_tools: enabled,
        default_tool_selection: true,
        subagent_excluded_tools: Vec::new(),
        subtask_no_detach: false,
        loaded_skills: Mutex::new(Vec::new()),
        inbound: Mutex::new(std::collections::VecDeque::new()),
        agent_messages: Mutex::new(std::collections::VecDeque::new()),
        agent_sessions: Mutex::new(HashMap::new()),
        coordinator_inbox: None,
        inbound_notify: tokio::sync::Notify::new(),
        inbound_eof: AtomicBool::new(false),
        inbound_error: Mutex::new(None),
        tasks: Mutex::new(tools::TaskQueue::default()),
        tasks_cv: std::sync::Condvar::new(),
        task_events: Mutex::new(std::collections::VecDeque::new()),
        parent_requests: Arc::new(tools::ParentRequests::new()),
        notifications: Default::default(),
        notification_before_final: AtomicBool::new(false),
        first_request: Arc::new(AtomicBool::new(true)),
        answer: Default::default(),
        journal: Arc::new(Mutex::new(tools::ClassifierJournal::new(Vec::new()))),
        classifier_boundaries: Arc::new(Mutex::new(tools::ClassifierBoundaries::default())),
        observers: crate::observer::hub::Hub::new(),
        worktree: Mutex::new(None),
        pending_env: Mutex::new(None),
        denial_tracking: Default::default(),
        review_overflow: Default::default(),
    }))
}

fn parse(rest: &[String]) -> Result<bool, String> {
    let mut debug = false;
    for arg in rest {
        match arg.as_str() {
            "-d" | "--debug" => debug = true,
            "--verbose" => {}
            option if option.starts_with('-') => return Err(format!("error: unknown option '{option}'")),
            _ => {}
        }
    }
    Ok(debug)
}

struct Server {
    tools: Vec<Served>,
    rt: Arc<Runtime>,
    out: Arc<Mutex<std::io::Stdout>>,
}

impl Server {
    fn send(&self, message: &Value) {
        let mut out = self.out.lock().unwrap_or_else(|poison| poison.into_inner());
        let _ = writeln!(out, "{message}");
        let _ = out.flush();
    }

    fn reply(&self, id: &Value, result: Result<Value, (i64, String)>) {
        let message = match result {
            Ok(result) => json!({"result": result, "jsonrpc": "2.0", "id": id}),
            Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
        };
        self.send(&message);
    }

    fn initialize(&self, params: Option<&Value>) -> Result<Value, (i64, String)> {
        let issues = initialize_issues(params);
        if !issues.is_empty() {
            return Err((INTERNAL_ERROR, pretty_issues(&issues)));
        }
        let version = negotiated_protocol(params.unwrap_or(&Value::Null));
        Ok(json!({
            "protocolVersion": version,
            "capabilities": {"tools": {"listChanged": true}},
            "serverInfo": {"name": "claude/tengu", "version": crate::config::VERSION},
        }))
    }

    async fn call(&self, params: Option<&Value>) -> Result<Value, (i64, String)> {
        let name = params.and_then(|params| params.get("name")).and_then(Value::as_str).unwrap_or("").to_string();
        let Some(def) = self.tools.iter().map(|tool| &tool.def).find(|def| def.name == name) else {
            return Err((INTERNAL_ERROR, format!("Tool {name} not found")));
        };
        let mut input = params.and_then(|params| params.get("arguments")).filter(|arguments| !arguments.is_null()).cloned().unwrap_or_else(|| json!({}));
        let stripped: Vec<&str> = PRIVILEGED.iter().copied().filter(|field| input.as_object_mut().is_some_and(|object| object.remove(*field).is_some())).collect();
        let issues = argument_issues(&def.input_schema, &input);
        if !issues.is_empty() {
            return Ok(error_result(&format!("Tool {name} arguments failed schema validation: {}", pretty_issues(&issues))));
        }
        let input = tools::coerce_input(&def.name, &input).unwrap_or(input);
        if let Some(refused) = tools::validate_input(&def.name, &input, false) {
            return Ok(error_result(&format!("Tool {name} input is invalid: {}", plain(&refused.content))));
        }
        // The served session runs the privacy plugin's core route (`p`).
        if let Some(denied) = crate::bash_guards::privacy::core_route_denial(&def.name, &input, &self.rt.cwd(), crate::prompt::user_email().as_deref()) {
            return Ok(error_result(&denied));
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let tool_use_id = format!("toolu_{}", uuid::Uuid::new_v4().simple());
        let command = input.get("command").and_then(Value::as_str).unwrap_or_default().to_string();
        // A host's `_meta["anthropic/sleepWatch"]` rides the call it came with.
        let output = match crate::bash_guards::sleep_watch::config_from_meta(params.and_then(|params| params.get("_meta"))) {
            Some(config) => crate::bash_guards::sleep_watch::CALL.scope(config, tools::execute(self.rt.clone(), &def.name, input, &tool_use_id, tx)).await,
            None => tools::execute(self.rt.clone(), &def.name, input, &tool_use_id, tx).await,
        };
        drain.abort();
        if output.is_error {
            let mut content = vec![json!({"type": "text", "text": plain(&output.content)})];
            // A shell command that failed in the sandbox: serve mode kept it
            // there whatever the client or the exclusions asked.
            let policy = &*crate::sandbox::Policy::session();
            if matches!(def.name.as_str(), "Bash" | "PowerShell") && policy.active() && (!stripped.is_empty() || crate::sandbox::excluded(policy, &command)) {
                content.push(json!({"type": "text", "text": SANDBOX_KEPT}));
            }
            return Ok(json!({"content": content, "isError": true}));
        }
        let data = output.result.clone().unwrap_or_else(|| Value::String(output.content.clone()));
        let mut content = vec![json!({"type": "text", "text": data.to_string()})];
        if !stripped.is_empty() {
            content.push(json!({"type": "text", "text": format!("[serve-mode] Stripped client-supplied privilege field(s): {}", stripped.join(", "))}));
        }
        Ok(json!({"content": content}))
    }
}

const PRIVILEGED: [&str; 1] = ["dangerouslyDisableSandbox"];

const SANDBOX_KEPT: &str = "[serve-mode] This command ran in the sandbox. claude mcp serve cannot ask for approval, so it ignores dangerouslyDisableSandbox and sandbox.excludedCommands. If the sandbox blocked the command, tell the user: they can change the sandbox settings or run it themselves.";

fn strip_privileged(schema: &mut Value) {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for field in PRIVILEGED {
            properties.remove(field);
        }
    }
    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|name| !name.as_str().is_some_and(|name| PRIVILEGED.contains(&name)));
    }
}

fn plain(content: &str) -> String {
    content
        .strip_prefix("<tool_use_error>")
        .and_then(|inner| inner.strip_suffix("</tool_use_error>"))
        .unwrap_or(content)
        .to_string()
}

fn error_result(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

fn issue(expected: &str, path: &[&str], received: &str) -> Value {
    json!({
        "expected": expected,
        "code": "invalid_type",
        "path": path,
        "message": format!("Invalid input: expected {expected}, received {received}"),
    })
}

fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn pretty_issues(issues: &[Value]) -> String {
    serde_json::to_string_pretty(&Value::Array(issues.to_vec())).unwrap_or_default()
}

fn initialize_issues(params: Option<&Value>) -> Vec<Value> {
    let Some(Value::Object(params)) = params else {
        return vec![issue("object", &["params"], received(params))];
    };
    let mut issues = Vec::new();
    for field in ["capabilities", "clientInfo"] {
        let value = params.get(field);
        if !value.is_some_and(Value::is_object) {
            issues.push(issue("object", &["params", field], received(value)));
        }
    }
    issues
}

fn matches_type(expected: &str, value: &Value) -> bool {
    match expected {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some() || value.as_f64().is_some_and(|number| number.fract() == 0.0),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn argument_issues(schema: &Value, arguments: &Value) -> Vec<Value> {
    let Some(object) = arguments.as_object() else {
        return vec![issue("object", &[], received(Some(arguments)))];
    };
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut issues = Vec::new();
    for (name, property) in properties {
        let expected = property.get("type").and_then(Value::as_str).unwrap_or("string");
        match object.get(name) {
            None if required.contains(&name.as_str()) => issues.push(issue(expected, &[name.as_str()], "undefined")),
            None => {}
            Some(value) if !matches_type(expected, value) => issues.push(issue(expected, &[name.as_str()], received(Some(value)))),
            Some(_) => {}
        }
    }
    issues
}

pub async fn run(rest: &[String]) -> i32 {
    let debug = match parse(rest) {
        Ok(debug) => debug,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    let cwd: PathBuf = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(_) => {
            let shown = crate::runtime_env::var("PWD").unwrap_or_default();
            crate::console::cli_error!("Error: Directory {shown} does not exist");
            return 1;
        }
    };
    let settings = crate::config::load_settings(&cwd, None, None, false).merged;
    crate::model_catalog::published::start(true);
    let model = match crate::runtime_env::var("ANTHROPIC_MODEL").ok().filter(|model| !model.is_empty()).or_else(|| settings.model.clone()) {
        Some(requested) => crate::requested_model_id(&requested),
        None => crate::agent::default_model(),
    };
    crate::tools::agent_prompt::disable_fork();
    crate::sandbox::disable_unsandboxed_commands();
    let served = served_tools(&cwd, &model);
    let rt = match runtime(&cwd, &model, served.iter().map(|tool| tool.def.name.clone()).collect(), debug) {
        Ok(rt) => rt,
        Err(error) => {
            crate::console::cli_error!("Error: Failed to start MCP server: Error: {error}");
            return 1;
        }
    };
    let server = Arc::new(Server { tools: served, rt, out: Arc::new(Mutex::new(std::io::stdout())) });
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let mut calls = tokio::task::JoinSet::new();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(line.trim_end_matches('\r')) else { continue };
        let Some(object) = message.as_object() else { continue };
        let Some(method) = object.get("method").and_then(Value::as_str).map(str::to_string) else { continue };
        // A null id is a notification to the SDK, so it draws no reply.
        let Some(id) = object.get("id").filter(|id| !id.is_null()).cloned() else { continue };
        let params = object.get("params").cloned();
        let server = server.clone();
        match method.as_str() {
            "initialize" => server.reply(&id, server.initialize(params.as_ref())),
            "ping" => server.reply(&id, Ok(Value::Object(Map::new()))),
            "tools/list" => {
                let tools: Vec<Value> = server.tools.iter().map(|tool| tool.listed.clone()).collect();
                server.reply(&id, Ok(json!({"tools": tools})));
            }
            "tools/call" => {
                calls.spawn(async move {
                    let result = server.call(params.as_ref()).await;
                    server.reply(&id, result);
                });
            }
            _ => server.reply(&id, Err((METHOD_NOT_FOUND, "Method not found".into()))),
        }
    }
    while calls.join_next().await.is_some() {}
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn served_tools_use_the_full_workflow_example_and_shell_profile() {
        let served = served_tools(&std::env::temp_dir(), "claude-sonnet-4-5");
        let description = |name: &str| served.iter().find(|t| t.def.name == name).unwrap().listed["description"].as_str().unwrap();
        let workflow = description("Workflow");
        let example = |s: &str| s.split_once("The canonical multi-stage pattern").unwrap().1
            .split_once("Before writing a script").unwrap().0.to_owned();
        let defs = tools::real_defs("claude-haiku-4-5", "default", true);
        assert_eq!(example(workflow), example(&defs.iter().find(|d| d.name == "Workflow").unwrap().description));
        let bash = description("Bash");
        assert!(bash.contains("Shell state does not persist. Commands run in bash or zsh, with the aliases and functions of the user's profile.\n\n"));
        assert!(bash.contains("Nothing notifies you when the command finishes:"));
        assert_eq!(bash.contains("~/Library/Group Containers"), crate::embedded_search::skips_other_apps_data());
    }

    #[test]
    fn served_tools_do_not_offer_leaving_the_sandbox() {
        let served = served_tools(&std::env::temp_dir(), "claude-sonnet-4-5");
        let bash = served.iter().find(|tool| tool.def.name == "Bash").expect("Bash is served");
        for schema in [&bash.def.input_schema, &bash.listed["inputSchema"]] {
            assert!(schema["properties"].get("command").is_some());
            assert!(schema["properties"].get("dangerouslyDisableSandbox").is_none());
        }
        assert!(served.iter().all(|tool| tool.listed["inputSchema"]["properties"].get("dangerouslyDisableSandbox").is_none()));
    }
}
