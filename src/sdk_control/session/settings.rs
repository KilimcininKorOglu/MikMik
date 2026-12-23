use crate::util::ValueExt;
use serde_json::{json, Map, Value};

use super::super::{ControlError, Ctx, HandlerResult, Reply, Request};
use super::{fail, js_typeof};

fn overlay() -> Map<String, Value> {
    crate::config::flag_overlay()
}

fn flag_source(base: Option<&Value>) -> Option<Value> {
    let mut merged = base.and_then(Value::as_object).cloned().unwrap_or_default();
    let applied = overlay();
    for (key, value) in &applied {
        if value.is_null() {
            merged.remove(key);
        } else {
            merged.insert(key.clone(), value.clone());
        }
    }
    (base.is_some() || !applied.is_empty()).then_some(Value::Object(merged))
}

fn sources() -> Vec<(String, Value)> {
    let mut sources = crate::config::settings_sources();
    let base = sources.iter().position(|(name, _)| name == "flagSettings");
    match (flag_source(base.map(|at| &sources[at].1)), base) {
        (Some(flag), Some(at)) => sources[at].1 = flag,
        (Some(flag), None) => {
            let at = sources.iter().position(|(name, _)| name == "policySettings").unwrap_or(sources.len());
            sources.insert(at, ("flagSettings".into(), flag));
        }
        _ => {}
    }
    sources
}

fn merge(into: &mut Value, layer: &Value) {
    match (into, layer) {
        (Value::Object(into), Value::Object(layer)) => {
            for (key, value) in layer {
                match into.get_mut(key) {
                    Some(held) => merge(held, value),
                    None => {
                        into.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (Value::Array(into), Value::Array(layer)) => {
            for value in layer {
                if !into.contains(value) {
                    into.push(value.clone());
                }
            }
        }
        (into, layer) => *into = layer.clone(),
    }
}

fn refused_paths(candidate: &Map<String, Value>) -> Vec<String> {
    let read = |layer: &Map<String, Value>| {
        let present: Map<String, Value> = layer.iter().filter(|(_, value)| !value.is_null()).map(|(key, value)| (key.clone(), value.clone())).collect();
        crate::managed_settings::read_settings_file("flagSettings", &Value::Object(present).to_string())
    };
    let merged = read(candidate);
    if merged.doc.is_some() || read(&overlay()).doc.is_none() {
        return Vec::new();
    }
    let mut paths: Vec<String> = Vec::new();
    for error in merged.errors.iter().filter(|error| error.stops()) {
        // A rejected entry is named by the setting it sits in (`permissions`,
        // not `permissions.allow`).
        let setting = error.path.split('.').next().unwrap_or_default().to_string();
        if !paths.contains(&setting) {
            paths.push(setting);
        }
    }
    paths
}

const MAX_DEPTH: usize = 32;

fn nests_deeper(settings: &Map<String, Value>, limit: usize) -> bool {
    let mut open: Vec<(&Value, usize)> = settings.values().map(|value| (value, 2)).collect();
    while let Some((value, depth)) = open.pop() {
        let children: Vec<&Value> = match value {
            Value::Object(map) => map.values().collect(),
            Value::Array(items) => items.iter().collect(),
            _ => continue,
        };
        if depth > limit {
            return true;
        }
        open.extend(children.into_iter().map(|child| (child, depth + 1)));
    }
    false
}

pub(crate) fn refusal(settings: Option<&Value>) -> Option<String> {
    let Some(Value::Object(settings)) = settings else {
        return Some(format!("apply_flag_settings requires `settings` to be an object, got {}", js_typeof(settings)));
    };
    if nests_deeper(settings, MAX_DEPTH) {
        return Some(format!("apply_flag_settings: settings nest deeper than {MAX_DEPTH} levels"));
    }
    let mut candidate = overlay();
    for (key, value) in settings {
        candidate.insert(key.clone(), value.clone());
    }
    let bad = refused_paths(&candidate);
    (!bad.is_empty()).then(|| {
        format!(
            "apply_flag_settings: nothing in this request was applied and earlier settings stay in force. Fix or remove these invalid settings and send it again: {}",
            bad.join(", ")
        )
    })
}

pub(crate) fn flag_layer() -> Map<String, Value> {
    let base = crate::config::settings_sources().into_iter().find(|(name, _)| name == "flagSettings").map(|(_, layer)| layer);
    match flag_source(base.as_ref()) {
        Some(Value::Object(layer)) => layer,
        _ => Map::new(),
    }
}

pub async fn apply_flag_settings(ctx: Ctx, request: Request) -> HandlerResult {
    if let Some(error) = refusal(request.get("settings")) {
        return fail(error);
    }
    let settings = request.obj_at("settings").cloned().unwrap_or_default();
    let mut candidate = overlay();
    for (key, value) in &settings {
        candidate.insert(key.clone(), value.clone());
    }
    crate::config::set_flag_overlay(candidate);
    let rt = ctx.rt.clone();
    // The watcher's own reload takes the layers into the session: hooks,
    // permission rules, directories. A session that does not watch (`--bare`)
    // takes the rules directly.
    if !crate::config::reload_settings() {
        let sources = sources();
        let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        policy.replace_settings_rules(&sources);
        crate::mcp::replace_tool_denials(&policy.deny);
        policy.leave_disabled_bypass_mode(&sources);
    }
    if let Some(level) = settings.get("effortLevel") {
        match level.as_str() {
            Some(level) => {
                let model = rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
                *rt.effort.lock().unwrap_or_else(|error| error.into_inner()) = crate::model::clamp_effort(&model, level);
            }
            None if level.is_null() => {
                let model = rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
                *rt.effort.lock().unwrap_or_else(|error| error.into_inner()) = crate::model::default_effort(&model);
            }
            None => {}
        }
    }
    if let Some(model) = settings.get("model") {
        apply_model(&ctx, model).await?;
    }
    Ok(Reply::ack())
}

async fn apply_model(ctx: &Ctx, model: &Value) -> Result<(), ControlError> {
    let named = match model {
        Value::String(name) if !name.trim().eq_ignore_ascii_case("default") => Some(name.clone()),
        _ => None,
    };
    let resolved = named.as_deref().map_or_else(crate::agent::default_model, crate::requested_model_id);
    ctx.session
        .with_loop(move |state| {
            let before = state.rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
            crate::tools::retarget(&mut state.opts.tools, state.rt, &before, &resolved);
            *state.rt.model.lock().unwrap_or_else(|error| error.into_inner()) = resolved.clone();
            state.opts.max_tokens = crate::config::max_output_tokens(&resolved);
            state.opts.model = resolved;
            crate::plan_model::set_setting(named.as_deref());
        })
        .await
}

pub async fn get_settings(ctx: Ctx, _request: Request) -> HandlerResult {
    let sources = sources();
    let mut effective = json!({});
    for (_, layer) in &sources {
        merge(&mut effective, layer);
    }
    let listed: Vec<Value> = sources.iter().map(|(name, settings)| json!({ "source": name, "settings": settings })).collect();
    let model = ctx.rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let effort = ctx.rt.effort.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let mut body = json!({
        "effective": effective,
        "sources": listed,
        "served_settings_state": "ineligible",
        "applied": {
            "model": model,
            "effort": crate::model::transcript_effort(&model, &effort),
            "advisor": Value::Null,
            "ultracode": false,
            "ultracodeRequested": false,
            "ultracodeAvailable": true,
            "ultrathinkAvailable": crate::ultrathink::available_to_host(&model),
            "outsideFileToolReadsBlocked": false,
            "outsideFileToolWritesBlocked": false,
            "outsideBlocksCountLaunchFoldersOnly": false,
            "launchEnvLeftOwnFilesInPlace": false,
            "apiProvider": "firstParty",
        },
    });
    if !crate::sdk_control::connection::stores_answers() && !crate::policy_limits::tainted("hipaa") {
        let withheld = crate::added_folder_roots::withheld_report();
        if !withheld.is_empty() {
            body["applied"]["additionalDirectoryConfigRootsWithheld"] = Value::Array(withheld);
        }
    }
    if crate::sdk_control::connection::stores_answers() {
        let known = crate::sdk_control::connection::known_names();
        let cut = crate::sdk_control::connection::cut_settings(&body["effective"], &sources, None, &known);
        if let Some(map) = body.as_object_mut() {
            map.extend(cut);
        }
        if let Some(applied) = body["applied"].as_object_mut() {
            applied.remove("apiProvider");
        }
    }
    Ok(Reply::body(body))
}

pub async fn update_settings(ctx: Ctx, request: Request) -> HandlerResult {
    let source = request.str_at("source");
    let settings = match request.get("settings") {
        Some(Value::Object(settings)) => settings,
        other => {
            return fail(format!(
                "update_settings requires `settings` to be an object, got {}",
                js_typeof(other)
            ));
        }
    };
    let allowed: &[&str] = match source {
        Some("localSettings") => &["outputStyle"],
        Some("userSettings") => &["effortLevel"],
        other => return fail(format!("update_settings: unsupported source {}", other.unwrap_or("undefined"))),
    };
    if !crate::config::setting_source_enabled(source.unwrap_or_default()) {
        return fail(format!("update_settings: the {} source is disabled for this session (--setting-sources)", source.unwrap_or_default()));
    }
    if settings.is_empty() {
        return fail("update_settings requires at least one key");
    }
    let mut refused: Vec<&str> = settings.keys().map(String::as_str).filter(|key| !allowed.contains(key)).collect();
    if !refused.is_empty() {
        refused.sort_unstable();
        return fail(format!("update_settings keys not allowed: {}", refused.join(", ")));
    }
    let mut not_strings: Vec<&str> = settings.iter().filter(|(_, value)| !value.is_string()).map(|(key, _)| key.as_str()).collect();
    if !not_strings.is_empty() {
        not_strings.sort_unstable();
        return fail(format!("update_settings values must be strings (deletion is not supported): {}", not_strings.join(", ")));
    }
    if source == Some("userSettings") {
        let Some(crate::effort_command::Named::Level(level)) = crate::effort_command::name(settings["effortLevel"].as_str().unwrap_or("")) else {
            return Err(ControlError::coded(
                "update_settings: effortLevel must be one of low, medium, high, xhigh, max",
                "invalid_effort_level",
            ));
        };
        let model = ctx.rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
        let mut held = crate::config::read_config_root().get("modelSettings").cloned().unwrap_or_else(|| json!({}));
        if let Some(map) = held.as_object_mut() {
            let entry = map.entry(model.clone()).or_insert_with(|| json!({}));
            entry["effortLevel"] = json!(level);
        }
        crate::config::set_config_setting("modelSettings", held);
        *ctx.rt.effort.lock().unwrap_or_else(|error| error.into_inner()) = crate::model::clamp_effort(&model, level);
        return Ok(Reply::body(json!({})));
    }
    let style = settings["outputStyle"].clone();
    match crate::config::transact_local_settings(&ctx.rt.cwd(), |map| {
        map.insert("outputStyle".into(), style);
        Ok(())
    }) {
        Ok(()) => Ok(Reply::body(json!({}))),
        Err(error) => fail(error.to_string()),
    }
}

const CATALOG: [(&str, &str, bool); 35] = [
    ("PreToolUse", "Before tool execution", true),
    ("PostToolUse", "After tool execution", true),
    ("PostToolUseFailure", "After tool execution fails", true),
    ("PostToolBatch", "After a batch of tool calls resolves", false),
    ("PermissionDenied", "After auto mode denies a tool call", true),
    ("Notification", "When notifications are sent", true),
    ("UserPromptSubmit", "When the user submits a prompt", false),
    ("UserPromptExpansion", "When a user-typed slash command expands into a prompt", true),
    ("SessionStart", "When a new session is started", true),
    ("Stop", "Right before Claude concludes its response", false),
    ("StopFailure", "When the turn ends due to an API error", true),
    ("Interrupt", "When the main conversation's turn is interrupted", true),
    ("SubagentStart", "When a subagent (Agent tool call) is started", true),
    ("SubagentStop", "Right before a subagent (Agent tool call) concludes its response", true),
    ("PreCompact", "Before conversation compaction", true),
    ("PostCompact", "After conversation compaction", true),
    ("PreModelSwitch", "Before a requested model switch (/model, model picker, set_model)", true),
    ("PostModelSwitch", "After the session model changes (any cause)", true),
    ("SessionEnd", "When a session is ending", true),
    ("PermissionRequest", "When a permission dialog is displayed", true),
    ("Setup", "Repo setup hooks for init and maintenance", true),
    ("TeammateIdle", "When a teammate is about to go idle", false),
    ("TaskCreated", "When a task is being created", false),
    ("TaskCompleted", "When a task is being marked as completed", false),
    ("Elicitation", "When an MCP server requests user input (elicitation)", true),
    ("ElicitationResult", "After a user responds to an MCP elicitation", true),
    ("ConfigChange", "When configuration files change during a session", true),
    ("InstructionsLoaded", "When an instruction file (CLAUDE.md or rule) is loaded", true),
    ("WorktreeCreate", "Create an isolated worktree for VCS-agnostic isolation", false),
    ("WorktreeRemove", "Remove a previously created worktree", false),
    ("CwdChanged", "After the working directory changes", false),
    ("FileChanged", "When a watched file changes", true),
    ("DirectoryAdded", "After a working directory is added mid-session", true),
    ("MessageDisplay", "While assistant message text is displayed", false),
    ("PreSkillShellCommand", "Before a skill's inline shell command runs", true),
];

fn source_label(source: &str) -> &'static str {
    match source {
        "userSettings" => "User settings (~/.claude/settings.json)",
        "projectSettings" => "Project settings (.claude/settings.json)",
        "localSettings" => "Local settings (.claude/settings.local.json)",
        "flagSettings" => "Command line arguments",
        "policySettings" => "Managed settings (set by your organization)",
        _ => "Settings",
    }
}

fn hook_text(config: &Value) -> String {
    let text = |key: &str| config.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    match config.str_at("type") {
        Some("command") => text("command"),
        Some("prompt" | "agent") => text("prompt"),
        Some("http") => text("url"),
        Some("mcp_tool") => format!("{}/{}", text("server"), text("tool")),
        Some("script") => config.str_at("file").map(str::to_string).unwrap_or_else(|| text("script")),
        _ => String::new(),
    }
}

fn content_label(config: &Value) -> &'static str {
    match config.str_at("type") {
        Some("command") => "Command",
        Some("prompt" | "agent") => "Prompt",
        Some("http") => "URL",
        Some("mcp_tool") => "MCP tool",
        Some("script") if config.get("file").is_some() => "Script file",
        Some("script") => "Script",
        _ => "Definition",
    }
}

pub async fn get_hooks_listing(_ctx: Ctx, _request: Request) -> HandlerResult {
    if crate::sdk_control::connection::refuses_views() {
        return Err(crate::sdk_control::queries::unavailable_on_connection("get_hooks_listing"));
    }
    let sources = sources();
    let policy = sources.iter().find(|(name, _)| name == "policySettings").map(|(_, value)| value);
    let flag = |key: &str, from: Option<&Value>| from.and_then(|value| value.get(key)) == Some(&Value::Bool(true));
    let mut events = Vec::new();
    let mut hooks = Vec::new();
    for (name, summary, matcher) in CATALOG {
        let mut listed = Vec::new();
        let mut matchers = std::collections::BTreeSet::new();
        for (source, document) in &sources {
            let Some(entries) = document.pointer(&format!("/hooks/{name}")).and_then(Value::as_array) else { continue };
            for entry in entries {
                let group = if matcher || name == "FileChanged" {
                    entry.str_at("matcher").unwrap_or("").to_string()
                } else {
                    String::new()
                };
                matchers.insert(group.clone());
                for config in entry.array_at("hooks").into_iter().flatten() {
                    let editable = matches!(source.as_str(), "userSettings" | "projectSettings" | "localSettings");
                    let mut row = Map::new();
                    row.insert("event".into(), json!(name));
                    row.insert("matcher".into(), json!(entry.get("matcher").and_then(Value::as_str).unwrap_or("")));
                    row.insert("source".into(), json!(source));
                    row.insert("sourceLabel".into(), json!(source_label(source)));
                    row.insert("type".into(), config.get("type").cloned().unwrap_or(Value::Null));
                    row.insert("displayText".into(), json!(hook_text(config)));
                    row.insert("commandText".into(), json!(hook_text(config)));
                    row.insert("contentLabel".into(), json!(content_label(config)));
                    if let Some(condition) = config.get("if").filter(|value| !value.is_null()) {
                        row.insert("condition".into(), condition.clone());
                    }
                    if let Some(timeout) = config.get("timeout").filter(|value| value.is_number()) {
                        row.insert("timeout".into(), timeout.clone());
                    }
                    if let Some(status) = config.non_empty_str("statusMessage") {
                        row.insert("statusMessage".into(), json!(status));
                    }
                    if config.get("once") == Some(&Value::Bool(true)) {
                        row.insert("runsOnce".into(), json!(true));
                    }
                    if config.str_at("type") == Some("command")
                        && (config.get("async") == Some(&Value::Bool(true)) || config.get("asyncRewake") == Some(&Value::Bool(true)))
                    {
                        row.insert("runsInBackground".into(), json!(true));
                    }
                    if editable {
                        row.insert("editable".into(), json!({ "matcher": entry.get("matcher").and_then(Value::as_str).unwrap_or(""), "config": config }));
                    }
                    listed.push(Value::Object(row));
                }
            }
        }
        if !listed.is_empty() {
            events.push(json!({
                "name": name,
                "summary": summary,
                "supportsMatcher": matcher || listed.iter().any(|row| row["matcher"] != ""),
                "hookCount": listed.len(),
            }));
            hooks.extend(listed);
        }
    }
    let catalog: Vec<Value> = CATALOG
        .iter()
        .map(|(name, summary, matcher)| json!({ "name": name, "summary": summary, "supportsMatcher": *matcher || *name == "FileChanged" }))
        .collect();
    let policy_hooks: usize = policy
        .and_then(|value| value.get("hooks")?.as_object())
        .map(|events| events.values().filter_map(Value::as_array).flatten().map(|entry| entry.array_at("hooks").map_or(0, Vec::len)).sum())
        .unwrap_or(0);
    Ok(Reply::body(json!({
        "events": events,
        "hooks": hooks,
        "eventCatalog": catalog,
        "policy": {
            "disabledByPolicy": flag("disableAllHooks", policy),
            "managedOnly": flag("allowManagedHooksOnly", policy),
            "pluginOnly": false,
            "allDisabled": sources.iter().any(|(_, value)| flag("disableAllHooks", Some(value))),
            "policyHookCount": policy_hooks,
        },
    })))
}

fn describe(rule: &crate::permissions::Rule) -> Option<Value> {
    match (&rule.spec, rule.tool.as_str()) {
        (None, tool) => Some(json!({ "prefix": "Any use of the ", "emphasis": tool, "suffix": " tool" })),
        (Some(spec), "Bash") => spec
            .strip_suffix(":*")
            .map(|prefix| json!({ "prefix": "Any Bash command starting with ", "emphasis": prefix })),
        _ => None,
    }
}

pub async fn list_permission_rules(ctx: Ctx, _request: Request) -> HandlerResult {
    if crate::sdk_control::connection::bridge_worker() {
        return Err(crate::sdk_control::queries::unavailable_on_connection("list_permission_rules"));
    }
    let sources = crate::config::settings_sources();
    let (rules, directories, root) = {
        let policy = ctx.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        let mut rules = Vec::new();
        for (behavior, list) in [("allow", &policy.allow), ("ask", &policy.ask), ("deny", &policy.deny)] {
            let mut ordered: Vec<&crate::permissions::Rule> = list.iter().collect();
            ordered.sort_by_key(|rule| match rule.source {
                "userSettings" => 0,
                "projectSettings" => 1,
                "localSettings" => 2,
                "flagSettings" => 3,
                "policySettings" => 4,
                "cliArg" => 5,
                _ => 6,
            });
            for rule in ordered {
                let mut row = json!({ "behavior": behavior, "source": rule.source, "rule": rule.raw });
                if let Some(description) = describe(rule) {
                    row["description"] = description;
                }
                row["editability"] = json!(match rule.source {
                    "userSettings" | "projectSettings" | "localSettings" => "persistent",
                    "mcpServerPolicy" | "policySettings" | "flagSettings" => "readonly",
                    _ => "session",
                });
                rules.push(row);
            }
        }
        let directories: Vec<Value> = policy
            .additional_dirs
            .iter()
            .map(|dir| {
                let source = policy.host_directory_sources.get(dir).copied().or_else(|| {
                    sources.iter().rev().find_map(|(source, value)| {
                        value.pointer("/permissions/additionalDirectories")?.as_array()?
                            .iter().filter_map(Value::as_str)
                            .any(|listed| crate::config::normalize_lexically(&policy.cwd.join(listed)) == *dir)
                            .then_some(source.as_str())
                    })
                }).unwrap_or_else(|| if ctx.rt.additional_dirs.contains(dir) { "cliArg" } else { "projectSettings" });
                json!({ "path": dir.display().to_string(), "source": source })
            })
            .collect();
        (rules, directories, policy.root.display().to_string())
    };
    let state = json!({
        "rules": rules,
        "workspaceDirectories": directories,
        "originalCwd": root,
        "managedOnly": crate::permissions::managed_permission_rules_only(&sources),
        "fileReach": { "userSettings": ["every_project"], "projectSettings": ["shared_with_project"] },
    });
    let state = if crate::sdk_control::connection::stores_answers() {
        crate::sdk_control::connection::cut_rules(&state, &crate::sdk_control::connection::known_names())
    } else {
        state
    };
    Ok(Reply::body(json!({ "state": state })))
}
