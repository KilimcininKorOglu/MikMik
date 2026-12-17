use serde_json::{json, Map, Value};

use crate::api::{Message, ToolDef};
use crate::handler;
use crate::sdk_control::{ControlError, Ctx, HandlerResult, Mode, Registration, Reply, Request};
use crate::tools::Runtime;

pub fn handlers() -> Vec<Registration> {
    vec![
        ("get_context_usage", handler!(get_context_usage), Mode::Detached),
        ("get_session_cost", handler!(get_session_cost), Mode::Ordered),
        ("list_models", handler!(list_models), Mode::Ordered),
        ("get_usage", handler!(get_usage), Mode::DetachedIf(get_usage_detached)),
        ("get_status", handler!(get_status), Mode::Detached),
        ("export_conversation", handler!(export_conversation), Mode::Detached),
    ]
}

struct Inputs {
    system: Vec<String>,
    tools: Vec<ToolDef>,
    messages: Vec<Message>,
    cwd: std::path::PathBuf,
}

fn utf16(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

fn tokens(text: &str, per: u64) -> u64 {
    (2 * utf16(text) + per) / (2 * per)
}

fn tool_json(def: &ToolDef) -> String {
    let mut def = def.clone();
    def.defer_loading = false;
    serde_json::to_string(&def).unwrap_or_default()
}

fn array_units(entries: &[String]) -> u64 {
    if entries.is_empty() {
        return 2;
    }
    entries.iter().map(|entry| utf16(entry)).sum::<u64>() + entries.len() as u64 + 1
}

fn category(id: &str, name: &str, tokens: u64, color: &str, deferred: bool) -> Value {
    let mut entry = Map::new();
    entry.insert("id".into(), json!(id));
    entry.insert("name".into(), json!(name));
    entry.insert("tokens".into(), json!(tokens));
    entry.insert("color".into(), json!(color));
    if deferred {
        entry.insert("isDeferred".into(), json!(true));
    }
    Value::Object(entry)
}

fn kind_of(entry: &Value) -> &'static str {
    match entry["id"].as_str().unwrap_or_default() {
        "autocompact_buffer" | "compact_buffer" => "buffer",
        "free_space" => "free",
        _ if entry["isDeferred"].as_bool() == Some(true) => "deferred",
        _ => "used",
    }
}

async fn get_context_usage(ctx: Ctx, request: Request) -> HandlerResult {
    match request.get("detail") {
        None | Some(Value::Null) => {}
        Some(Value::String(detail)) if detail == "summary" || detail == "full" => {}
        _ => return Err(ControlError::new("get_context_usage: detail must be 'summary' or 'full'")),
    }
    let inputs = ctx
        .session
        .with_loop(|state| Inputs {
            system: state.opts.system.iter().map(|block| block.text.clone()).collect(),
            tools: state.opts.tools.clone(),
            messages: state.messages.clone(),
            cwd: state.cwd.to_path_buf(),
        })
        .await?;
    let rt = ctx.rt.clone();
    let usage = tokio::task::spawn_blocking(move || context_usage(&rt, &inputs))
        .await
        .map_err(|_| ControlError::new("get_context_usage failed"))?;
    Ok(Reply::body(usage))
}

fn source_label(source: &crate::skills::SkillSource) -> &'static str {
    use crate::skills::SkillSource::*;
    match source {
        User => "userSettings",
        Project => "projectSettings",
        Plugin => "plugin",
        Bundled => "built-in",
        Synced => "synced",
    }
}

fn context_usage(rt: &Runtime, inputs: &Inputs) -> Value {
    let model = rt.model.lock().map(|model| model.clone()).unwrap_or_default();
    let window_max = crate::config::catalog_or_assumed_window(&model);
    let divisor: u64 = if window_max >= 1_000_000 { 3 } else { 4 };
    let window = crate::runtime_env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
        .ok()
        .and_then(|value| parse_window(value.trim()))
        .map(|n| n.clamp(100_000, 1_000_000).min(window_max))
        .unwrap_or(window_max);

    // System prompt: the segments after the body blocks, as the dialog counts.
    let body = if inputs.system.len() > 2 { 2 } else { inputs.system.len().saturating_sub(1) };
    let system_prompt: u64 = inputs
        .system
        .iter()
        .skip(body)
        .flat_map(|text| crate::prompt::system_segments(text))
        .map(|segment| tokens(&segment, divisor))
        .sum();

    let (mcp, builtin): (Vec<&ToolDef>, Vec<&ToolDef>) = inputs.tools.iter().partition(|def| def.name.starts_with("mcp__"));
    let loaded: Vec<String> = builtin.iter().filter(|def| !def.defer_loading).map(|def| tool_json(def)).collect();
    let system_tools = if loaded.is_empty() { 0 } else { (2 * array_units(&loaded) + 2) / 4 + 500 };
    let system_deferred: Vec<&&ToolDef> = builtin.iter().filter(|def| def.defer_loading).collect();
    let deferred_tokens: u64 = system_deferred.iter().map(|def| tokens(&tool_json(def), 2)).sum();
    let mcp_loaded: Vec<(&ToolDef, u64)> = mcp.iter().filter(|def| !def.defer_loading).map(|def| (*def, tokens(&tool_json(def), 2))).collect();
    let mcp_deferred_tokens: u64 = mcp.iter().filter(|def| def.defer_loading).map(|def| tokens(&tool_json(def), 2)).sum();
    let mcp_tokens: u64 = mcp_loaded.iter().map(|(_, tokens)| *tokens).sum();

    let skill_enabled = rt.enabled_tools.iter().any(|name| name == "Skill");
    let discovered = if skill_enabled { crate::skills::discover(&inputs.cwd) } else { Vec::new() };
    let commands = if skill_enabled { crate::commands::load_custom_commands(&inputs.cwd) } else { Vec::new() };
    let entries = if skill_enabled { crate::skills::entries(&discovered, &commands) } else { Vec::new() };
    let mut skill_rows = Vec::new();
    for entry in &entries {
        let mut description = entry.description.clone();
        if description.chars().count() > 1536 {
            description = description.chars().take(1535).collect::<String>() + "\u{2026}";
        }
        let line = format!("- {}: {}", entry.display, description);
        let skill = discovered.iter().find(|skill| skill.name == entry.name);
        let command = commands.iter().find(|command| command.name.trim_start_matches('/') == entry.name);
        let mut row = Map::new();
        row.insert("name".into(), json!(entry.name));
        row.insert("source".into(), json!(match (skill, command) {
            (Some(skill), _) => source_label(&skill.source),
            (None, Some(_)) => "projectSettings",
            _ => "built-in",
        }));
        if let Some(path) = skill.and_then(|skill| skill.path.as_ref()) {
            row.insert("path".into(), json!(path.display().to_string()));
        }
        row.insert("tokens".into(), json!(tokens(&line, divisor)));
        skill_rows.push(Value::Object(row));
    }
    let skill_tokens: u64 = skill_rows.iter().map(|row| row["tokens"].as_u64().unwrap_or(0)).sum();

    let memory = crate::config::collect_memory(&inputs.cwd, rt.bare);
    let memory_rows: Vec<Value> = memory
        .iter()
        .map(|file| json!({ "path": file.path.display().to_string(), "type": file.kind.as_str(), "tokens": tokens(&file.text, divisor) }))
        .collect();
    let memory_tokens: u64 = memory_rows.iter().map(|row| row["tokens"].as_u64().unwrap_or(0)).sum();
    let agent_rows: Vec<Value> = crate::agents::discover(&inputs.cwd)
        .into_iter()
        .filter(|agent| !matches!(agent.source, crate::agents::AgentSource::BuiltIn))
        .map(|agent| {
            let text = format!("{} {}", agent.agent_type, agent.when_to_use);
            let source = match agent.source {
                crate::agents::AgentSource::User => "userSettings",
                crate::agents::AgentSource::Project => "projectSettings",
                crate::agents::AgentSource::Plugin => "plugin",
                crate::agents::AgentSource::Cli => "flagSettings",
                crate::agents::AgentSource::BuiltIn => "built-in",
            };
            let mut row = Map::new();
            row.insert("agentType".into(), json!(agent.agent_type));
            row.insert("source".into(), json!(source));
            if let Some(path) = &agent.path {
                row.insert("path".into(), json!(path.display().to_string()));
            }
            row.insert("tokens".into(), json!(tokens(&text, divisor)));
            Value::Object(row)
        })
        .collect();
    let agent_tokens: u64 = agent_rows.iter().map(|row| row["tokens"].as_u64().unwrap_or(0)).sum();

    let messages = crate::agent::estimate_tokens_with_pending(&inputs.messages, &[]) as u64;

    let mut list: Vec<Value> = Vec::new();
    if system_prompt > 0 {
        list.push(category("system_prompt", "System prompt", system_prompt, "promptBorder", false));
    }
    if system_tools > 0 {
        list.push(category("system_tools", "System tools", system_tools, "inactive", false));
    }
    if mcp_tokens > 0 {
        list.push(category("mcp_tools", "MCP tools", mcp_tokens, "cyan_FOR_SUBAGENTS_ONLY", false));
    }
    if mcp_deferred_tokens > 0 {
        list.push(category("mcp_tools_deferred", "MCP tools (deferred)", mcp_deferred_tokens, "inactive", true));
    }
    if deferred_tokens > 0 {
        list.push(category("system_tools_deferred", "System tools (deferred)", deferred_tokens, "inactive", true));
    }
    if agent_tokens > 0 {
        list.push(category("custom_agents", "Custom agents", agent_tokens, "permission", false));
    }
    if memory_tokens > 0 {
        list.push(category("memory_files", "Memory files", memory_tokens, "claude", false));
    }
    if skill_tokens > 0 {
        list.push(category("skills", "Skills", skill_tokens, "warning", false));
    }
    if messages > 0 {
        list.push(category("messages", "Messages", messages, "purple_FOR_SUBAGENTS_ONLY", false));
    }
    let used: u64 = list.iter().filter(|entry| entry["isDeferred"] != json!(true)).map(|entry| entry["tokens"].as_u64().unwrap_or(0)).sum();
    let auto_compact = rt_auto_compact_enabled();
    let buffer = 33_000u64.min(window);
    if auto_compact {
        list.push(category("autocompact_buffer", "Autocompact buffer", buffer, "inactive", false));
    }
    let free = window.saturating_sub(used + if auto_compact { buffer } else { 0 });
    list.push(category("free_space", "Free space", free, "promptBorder", false));
    let total = used;

    let grid = grid_rows(&list, window);
    let categories: Vec<Value> = list
        .iter()
        .map(|entry| {
            let mut entry = entry.clone();
            let kind = kind_of(&entry);
            entry["kind"] = json!(kind);
            entry
        })
        .collect();

    let fallback = rt.api.tool_search_refused();
    let tool_search = if fallback {
        json!({ "enabled": false, "mode": "standard", "reason": "tst_refused" })
    } else {
        json!({ "enabled": true, "mode": "tst", "reason": "tst_enabled" })
    };
    let mcp_tool_rows: Vec<Value> = mcp_loaded
        .iter()
        .map(|(def, tokens)| json!({ "name": def.name, "serverName": def.name.splitn(3, "__").nth(1).unwrap_or_default(), "tokens": tokens, "isLoaded": true }))
        .collect();
    let slash_tokens = inputs
        .tools
        .iter()
        .find(|def| def.name == "Skill")
        .map(|def| tokens(&tool_json(def), 2))
        .unwrap_or(0);
    let breakdown = message_breakdown(&inputs.messages, divisor, messages);

    let mut out = Map::new();
    out.insert("categories".into(), Value::Array(categories));
    out.insert("totalTokens".into(), json!(total));
    out.insert("maxTokens".into(), json!(window));
    out.insert("rawMaxTokens".into(), json!(window));
    out.insert("autocompactSource".into(), json!("model-default"));
    out.insert("percentage".into(), json!((total as f64 / window as f64 * 100.0).round() as u64));
    out.insert("gridRows".into(), grid);
    out.insert("model".into(), json!(crate::model::canonical(&model)));
    out.insert("memoryFiles".into(), Value::Array(memory_rows));
    out.insert("mcpTools".into(), Value::Array(mcp_tool_rows));
    out.insert("toolSearch".into(), tool_search);
    out.insert("mcpInstructions".into(), json!([]));
    out.insert("agents".into(), Value::Array(agent_rows));
    if slash_tokens > 0 {
        out.insert("slashCommands".into(), json!({ "totalCommands": skill_rows.len(), "includedCommands": skill_rows.len(), "tokens": slash_tokens }));
    }
    if skill_tokens > 0 {
        out.insert("skills".into(), json!({ "totalSkills": skill_rows.len(), "includedSkills": skill_rows.len(), "tokens": skill_tokens, "skillFrontmatter": skill_rows }));
    }
    out.insert("autoCompactThreshold".into(), json!(window.saturating_sub(buffer)));
    out.insert("isAutoCompactEnabled".into(), json!(auto_compact));
    out.insert("messageBreakdown".into(), breakdown);
    out.insert("apiUsage".into(), Value::Null);
    Value::Object(out)
}

fn rt_auto_compact_enabled() -> bool {
    if crate::env_registry::env_bool("DISABLE_AUTO_COMPACT") {
        return false;
    }
    if crate::runtime_env::var("DISABLE_COMPACT").is_ok_and(|value| !matches!(value.as_str(), "" | "0" | "false")) {
        return false;
    }
    true
}

fn parse_window(value: &str) -> Option<u64> {
    if value.is_empty() || !value.is_ascii() {
        return None;
    }
    let (digits, multiplier) = match value.chars().last() {
        Some('k' | 'K') => (&value[..value.len() - 1], 1_000),
        Some('m' | 'M') => (&value[..value.len() - 1], 1_000_000),
        _ => (value, 1),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(multiplier).filter(|n| *n > 0)
}

fn grid_rows(list: &[Value], window: u64) -> Value {
    let million = window >= 1_000_000;
    let per_row: usize = if million { 20 } else { 10 };
    let rows: usize = 10;
    let squares_total = per_row * rows;
    let percent = |tokens: u64| (tokens as f64 / window as f64 * 100.0).round() as u64;
    struct Shown<'a> {
        entry: &'a Value,
        squares: usize,
        kind: &'static str,
    }
    let shown: Vec<Shown> = list
        .iter()
        .filter(|entry| entry["isDeferred"] != json!(true))
        .map(|entry| {
            let kind = kind_of(entry);
            let raw = entry["tokens"].as_u64().unwrap_or(0) as f64 / window as f64 * squares_total as f64;
            let squares = if kind == "free" { raw.round() as usize } else { (raw.round() as usize).max(1) };
            Shown { entry, squares, kind }
        })
        .collect();
    let squares_of = |item: &Shown| -> Vec<Value> {
        let tokens = item.entry["tokens"].as_u64().unwrap_or(0);
        let raw = tokens as f64 / window as f64 * squares_total as f64;
        let floor = raw.floor() as usize;
        let fraction = raw - raw.floor();
        (0..item.squares)
            .map(|index| {
                let fullness = if index == floor && fraction > 0.0 { fraction } else { 1.0 };
                json!({
                    "color": item.entry["color"],
                    "isFilled": true,
                    "categoryName": item.entry["name"],
                    "tokens": tokens,
                    "percentage": percent(tokens),
                    "squareFullness": (fullness * 10_000.0).round() / 10_000.0,
                })
            })
            .collect()
    };
    let mut cells: Vec<Value> = Vec::new();
    for item in shown.iter().filter(|item| item.kind == "used") {
        for cell in squares_of(item) {
            if cells.len() < squares_total {
                cells.push(cell);
            }
        }
    }
    let buffer = shown.iter().find(|item| item.kind == "buffer");
    let free = shown.iter().find(|item| item.kind == "free");
    let reserved = buffer.map_or(0, |item| item.squares);
    let free_tokens = free.map_or(0, |item| item.entry["tokens"].as_u64().unwrap_or(0));
    while cells.len() < squares_total.saturating_sub(reserved) {
        cells.push(json!({
            "color": "promptBorder",
            "isFilled": true,
            "categoryName": "Free space",
            "tokens": free_tokens,
            "percentage": free.map_or(0, |_| percent(free_tokens)),
            "squareFullness": 1,
        }));
    }
    if let Some(item) = buffer {
        for cell in squares_of(item) {
            if cells.len() < squares_total {
                cells.push(cell);
            }
        }
    }
    Value::Array(cells.chunks(per_row).map(|row| Value::Array(row.to_vec())).collect())
}

fn message_breakdown(messages: &[Message], divisor: u64, total: u64) -> Value {
    use crate::api::ContentBlock;
    let mut call = 0u64;
    let mut result = 0u64;
    let mut assistant = 0u64;
    let mut user = 0u64;
    let mut by_type: std::collections::BTreeMap<String, (u64, u64)> = Default::default();
    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::Text { text, .. } => {
                    if message.role == "assistant" {
                        assistant += tokens(text, divisor);
                    } else {
                        user += tokens(text, divisor);
                    }
                }
                ContentBlock::ToolUse { name, input, .. } => {
                    let used = tokens(&format!("{name}{input}"), divisor);
                    call += used;
                    by_type.entry(name.clone()).or_default().0 += used;
                }
                ContentBlock::ToolResult { content, .. } => {
                    let text = content.as_str().map(str::to_string).unwrap_or_else(|| content.to_string());
                    result += tokens(&text, divisor);
                }
                _ => {}
            }
        }
    }
    let mut rows: Vec<(String, u64, u64)> = by_type.into_iter().map(|(name, (call, result))| (name, call, result)).collect();
    rows.sort_by(|a, b| (b.1 + b.2).cmp(&(a.1 + a.2)));
    let unattributed = total.saturating_sub(call + result + assistant + user);
    json!({
        "toolCallTokens": call,
        "toolResultTokens": result,
        "attachmentTokens": 0,
        "assistantMessageTokens": assistant,
        "userMessageTokens": user,
        "redirectedContextTokens": 0,
        "unattributedTokens": unattributed,
        "toolCallsByType": rows.into_iter().map(|(name, call, result)| json!({ "name": name, "callTokens": call, "resultTokens": result })).collect::<Vec<_>>(),
        "attachmentsByType": [],
    })
}

async fn get_session_cost(ctx: Ctx, _request: Request) -> HandlerResult {
    // `hr(ift())`: the text `/usage` prints non-interactively, ANSI-stripped.
    let text = crate::localcmd::usage_text(&ctx.rt);
    Ok(Reply::body(json!({ "text": strip_ansi(&text) })))
}

fn strip_ansi(text: &str) -> String {
    static ANSI: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new("\u{1b}\\[[0-9;?]*[ -/]*[@-~]").unwrap());
    ANSI.replace_all(text, "").into_owned()
}

async fn list_models(ctx: Ctx, _request: Request) -> HandlerResult {
    Ok(Reply::body(json!({ "models": super::super::initialize::models_listing(&ctx.rt) })))
}

fn get_usage_detached(request: &Request) -> bool {
    request.get("detached") == Some(&Value::Bool(true)) && request.get("skip_behaviors") == Some(&Value::Bool(true))
}

async fn get_usage(ctx: Ctx, request: Request) -> HandlerResult {
    for key in ["skip_behaviors", "detached"] {
        match request.get(key) {
            None | Some(Value::Null) | Some(Value::Bool(_)) => {}
            Some(_) => return Err(ControlError::new(format!("get_usage: {key} must be a boolean"))),
        }
    }
    let rt = ctx.rt.clone();
    let session = session_totals(&rt);
    let subscriber = crate::usage_limits::subscriber();
    let available = subscriber && crate::usage_limits::profile_scope();
    let include_behaviors = request.get("skip_behaviors") != Some(&Value::Bool(true));
    let model = rt.model.lock().map(|model| model.clone()).unwrap_or_default();
    let effort = rt.effort.lock().map(|effort| effort.clone()).unwrap_or_default();
    let live = crate::tui::effort_live(&model, &effort, &crate::config::read_config_root());
    let behaviors = async {
        if !(include_behaviors && subscriber && crate::usage_limits::contributing::allowed()) {
            return Value::Null;
        }
        tokio::task::spawn_blocking(move || {
            crate::usage_limits::contributing::report(&crate::usage_limits::contributing::scan(), Some(&live))
        })
        .await
        .unwrap_or(Value::Null)
    };
    let read = async {
        if available { Some(crate::usage_limits::last_known::read().await) } else { None }
    };
    let (read, behaviors) = tokio::join!(read, behaviors);
    Ok(Reply::body(json!({
        "session": session,
        "subscription_type": crate::usage_limits::plan(),
        "rate_limits_available": available,
        "rate_limits": read.as_ref().map_or(Value::Null, rate_limits),
        "behaviors": behaviors,
    })))
}

fn rate_limits(read: &crate::usage_limits::last_known::Read) -> Value {
    use crate::usage_limits::last_known::Read;
    let Some(usage) = crate::usage_limits::last_known::utilization(read) else { return Value::Null };
    let limits = usage.get("limits");
    let scoped: Vec<Value> = crate::tui::usage_tab::model_weeks(limits, &crate::tui::usage_tab::overage_included_models())
        .into_iter()
        .map(|(_, name, limit)| {
            let mut entry = Map::new();
            entry.insert("display_name".into(), Value::String(name));
            entry.insert("utilization".into(), limit.get("utilization").cloned().unwrap_or(Value::Null));
            if let Some(precise) = limit.get("utilization_precise").filter(|value| value.is_number()) {
                entry.insert("utilization_precise".into(), precise.clone());
            }
            let resets_at = match limit.get("resets_at") {
                Some(Value::Number(seconds)) => seconds.as_f64().and_then(iso_seconds).map_or(Value::Null, Value::String),
                Some(other) => other.clone(),
                None => Value::Null,
            };
            entry.insert("resets_at".into(), resets_at);
            Value::Object(entry)
        })
        .collect();
    let mut shown = usage.clone();
    if matches!(read, Read::Seeded { .. }) {
        if let Some(object) = shown.as_object_mut() {
            object.remove("limits");
        }
    }
    let unscoped = || {
        matches!(read, Read::Ok(_))
            && (usage.get("five_hour").is_some_and(|window| !window.is_null()) || usage.get("seven_day").is_some_and(|window| !window.is_null()))
            && limits.and_then(Value::as_array).is_some_and(|limits| {
                !limits.iter().any(|limit| !limit.is_object() || limit.pointer("/scope/model").is_some_and(|model| !model.is_null()))
            })
    };
    if !scoped.is_empty() || unscoped() {
        if let Some(object) = shown.as_object_mut() {
            object.insert("model_scoped".into(), Value::Array(scoped));
        }
    }
    shown
}

fn iso_seconds(seconds: f64) -> Option<String> {
    use chrono::TimeZone;
    chrono::Utc
        .timestamp_millis_opt((seconds * 1000.0) as i64)
        .single()
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn session_totals(rt: &Runtime) -> Value {
    let cost = *rt.total_cost.lock().unwrap_or_else(|error| error.into_inner());
    let per_model = rt.session_usage.lock().map(|usage| usage.clone()).unwrap_or_default();
    let mut model_usage = Map::new();
    let mut names: Vec<&String> = per_model.keys().collect();
    names.sort();
    for name in names {
        model_usage.insert(name.clone(), crate::output::model_usage_entry(name, &per_model[name]));
    }
    let (api_ms, started) = rt
        .session
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|session| (session.record.api_ms, session.record.started_ms)))
        .unwrap_or((0, 0));
    let wall = crate::transcript::now_millis().saturating_sub(started);
    json!({
        "total_cost_usd": cost,
        "total_api_duration_ms": api_ms,
        "total_duration_ms": wall,
        "total_lines_added": 0,
        "total_lines_removed": 0,
        "model_usage": model_usage,
    })
}

fn row(label: &str, value: impl Into<String>) -> Value {
    json!({ "label": label, "value": value.into() })
}

async fn get_status(ctx: Ctx, _request: Request) -> HandlerResult {
    if crate::sdk_control::connection::refuses_views() {
        return Err(super::unavailable_on_connection("get_status"));
    }
    let rt = ctx.rt.clone();
    let sections = tokio::task::spawn_blocking(move || status_sections(&rt)).await.map_err(|_| ControlError::new("get_status failed"))?;
    Ok(Reply::body(json!({ "sections": sections })))
}

fn setting_sources_label() -> String {
    let sources = crate::config::settings_sources();
    let helper_serves = crate::managed_settings::last_resolution().is_some_and(|resolution| resolution.helper_serves());
    sources
        .iter()
        .filter_map(|(name, value)| {
            let shown = value.as_object().is_some_and(|object| !object.is_empty()) || (name == "policySettings" && helper_serves);
            if !shown {
                return None;
            }
            match name.as_str() {
                "userSettings" => Some("User settings".to_string()),
                "projectSettings" => Some("Shared project settings".to_string()),
                "localSettings" => Some("Project local settings".to_string()),
                "flagSettings" => Some("Command line arguments".to_string()),
                "policySettings" => crate::managed_settings::last_resolution().map(|resolution| resolution.status_label()),
                _ => None,
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn status_sections(rt: &Runtime) -> Value {
    let cwd = rt.cwd();
    let settings = crate::config::load_settings(&cwd, None, None, false).merged;
    let (session_id, name) = rt
        .session
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|session| (session.id.clone(), session.name.clone())))
        .unwrap_or_else(|| (rt.owner_session_id.clone(), None));
    let mut session = vec![row("Version", crate::config::VERSION)];
    if let Some(name) = name.filter(|name| !name.is_empty()) {
        session.push(row("Session name", name));
    }
    session.push(row("Session ID", session_id));
    session.push(row(
        "Session kind",
        if !crate::bg_rv::background_session() {
            "interactive"
        } else if crate::bg_rv::attacher().is_some() {
            "background job \u{b7} attached"
        } else {
            "background job \u{b7} unattended"
        },
    ));
    session.push(row("Peer address", format!("uds:{}", crate::peer::socket_path())));
    session.push(row("cwd", cwd.display().to_string()));
    let regimes = crate::policy_limits::configuration_names();
    if !regimes.is_empty() {
        session.push(row("Organization configuration", regimes.join(", ")));
    }
    if crate::oauth::signed_in() {
        session.push(row("Auth token", "present"));
    }
    let source = crate::auth_source(&settings);
    if source != "none" {
        session.push(row("API key", source));
    }
    if let Some(project) = crate::api::attribution_project::status_value() {
        session.push(row("claude.ai Project", project));
    }
    session.push(row("Anthropic base URL", rt.api.base_url().to_string()));

    let model = rt.model.lock().map(|model| model.clone()).unwrap_or_default();
    let mut environment = vec![row("Model", model)];
    environment.push(row("Setting sources", setting_sources_label()));
    if let Some(remote) = crate::managed_settings::status_line() {
        environment.push(row("Managed settings (remote)", remote));
    }
    environment.push(row("Organization policy", crate::policy_limits::status_line()));
    let auto = rt.policy.lock().is_ok_and(|policy| policy.mode == crate::permissions::Mode::Auto);
    let serving = crate::classifier::server::serves(&rt.api, auto);
    environment.push(row("Auto mode server", crate::classifier::server::status_value(serving, crate::classifier::server::check_declined())));
    if let Some((label, value)) = crate::code_mode::status_row() {
        environment.push(row(&label, value));
    }
    json!([{ "title": "Session", "rows": session }, { "title": "Environment", "rows": environment }])
}

async fn export_conversation(ctx: Ctx, _request: Request) -> HandlerResult {
    let messages = ctx.session.with_loop(|state| state.messages.clone()).await?;
    let text = conversation_text(&messages);
    let first = first_prompt(&messages);
    Ok(Reply::body(json!({ "text": text, "default_filename": default_filename(first.as_deref()) })))
}

fn user_text(message: &Message) -> String {
    use crate::api::ContentBlock;
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } if !text.starts_with("<system-reminder>") => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn first_prompt(messages: &[Message]) -> Option<String> {
    messages.iter().filter(|message| message.role == "user").map(user_text).find(|text| !text.trim().is_empty())
}

fn conversation_text(messages: &[Message]) -> String {
    use crate::api::ContentBlock;
    let mut parts: Vec<String> = Vec::new();
    for message in messages {
        if message.role == "user" {
            let text = user_text(message);
            if !text.trim().is_empty() {
                parts.push(format!("\u{276f} {text}"));
            }
            for block in &message.content {
                if let ContentBlock::ToolResult { content, .. } = block {
                    let text = content.as_str().map(str::to_string).unwrap_or_else(|| content.to_string());
                    let mut lines = text.lines();
                    let mut shown = format!("  \u{23bf}  {}", lines.next().unwrap_or_default());
                    for line in lines {
                        shown.push_str(&format!("\n     {line}"));
                    }
                    parts.push(shown);
                }
            }
        } else {
            for block in &message.content {
                match block {
                    ContentBlock::Text { text, .. } if !text.trim().is_empty() => parts.push(format!("\u{23fa} {text}")),
                    ContentBlock::ToolUse { name, input, .. } => {
                        let summary = input
                            .as_object()
                            .and_then(|map| ["command", "file_path", "pattern", "path", "url", "description"].iter().find_map(|key| map.get(*key).and_then(Value::as_str)))
                            .unwrap_or_default();
                        parts.push(format!("\u{23fa} {name}({summary})"));
                    }
                    _ => {}
                }
            }
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("\n{}", parts.join("\n\n"))
    }
}

fn default_filename(first: Option<&str>) -> String {
    let now = chrono::Local::now().format("%Y-%m-%d-%H%M%S");
    let slug: String = first
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or_default()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let slug: String = slug.chars().take(50).collect::<String>().trim_matches('-').to_string();
    if slug.is_empty() {
        format!("conversation-{now}.txt")
    } else {
        format!("{now}-{slug}.txt")
    }
}

