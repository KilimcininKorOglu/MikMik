use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

use super::ToolOutput;
use crate::api::ToolDef;

pub const NAME: &str = "WaitForMcpServers";

const PROMPT: &str = "Wait for MCP servers that are still connecting and whose tools are not\nyet in your tool list. Pass `servers` to wait for specific ones, or omit\nit to wait for all pending servers (once none is pending, a call without\n`servers` reports any server that failed to connect or is not configured).\n\nIf the user's request needs tools from a still-connecting server, call this\ntool to wait for it. Once it connects, its tools will be added to your tool\nlist and you can use them directly. Returns ready=true when servers are\nready, ready=false if they failed to connect, need authentication, or are\ndisabled.\n\nYou do not need to ask the user for confirmation to use this tool.";

const WAIT_LIMIT: Duration = Duration::from_millis(5000);
const POLL: Duration = Duration::from_millis(50);

const TOOL_SEARCH_UNSUPPORTED: [&str; 6] = [
    "claude-3-opus",
    "claude-3-sonnet",
    "claude-3-haiku",
    "claude-3-5-sonnet",
    "claude-3-5-haiku",
    "claude-3-7-sonnet",
];

static DECLARED: AtomicBool = AtomicBool::new(false);

pub fn def() -> ToolDef {
    ToolDef {
        name: NAME.into(),
        description: PROMPT.into(),
        input_schema: json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "servers": {
                    "description": "Server names to wait for (default: all pending)",
                    "type": "array",
                    "items": {"type": "string"},
                },
            },
            "additionalProperties": false,
        }),
        defer_loading: false,
    }
}

fn status(name: &str) -> String {
    crate::mcp::status_of(name).unwrap_or_else(|| "pending".to_string())
}

fn configured() -> Vec<String> {
    crate::mcp::resources::server_names()
}

fn pending() -> Vec<String> {
    configured().into_iter().filter(|name| status(name) == "pending").collect()
}

fn tool_search_model(model: &str) -> bool {
    let model = model.to_lowercase();
    let unsupported = crate::config::growthbook_feature("tengu_tool_search_unsupported_models")
        .and_then(|value| value.as_array().map(|names| names.iter().filter_map(Value::as_str).map(str::to_lowercase).collect::<Vec<_>>()))
        .unwrap_or_else(|| TOOL_SEARCH_UNSUPPORTED.iter().map(|name| name.to_string()).collect());
    !unsupported.iter().any(|name| model.contains(name.as_str()))
}

pub fn enabled(model: &str) -> bool {
    if !super::tool_search_standard() && tool_search_model(model) {
        return false;
    }
    DECLARED.load(Ordering::Relaxed) || !pending().is_empty()
}

pub fn reconcile(tools: &mut Vec<ToolDef>, model: &str, main_thread: bool, allowed: bool) {
    let wanted = allowed
        && !tools.iter().any(|tool| tool.name == "ToolSearch")
        && enabled(model);
    let present = tools.iter().position(|tool| tool.name == NAME);
    match (wanted, present) {
        (true, None) => {
            tools.push(def());
            super::sort_defs(tools);
        }
        (false, Some(index)) => {
            tools.remove(index);
        }
        _ => {}
    }
    if wanted && main_thread && crate::config::growthbook_gate("tengu_foamy_spring") {
        DECLARED.store(true, Ordering::Relaxed);
    }
}

pub fn use_message(input: &Value) -> String {
    let servers: Vec<&str> = input.get("servers").and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if servers.is_empty() {
        "Wait for pending MCP servers to connect".to_string()
    } else {
        format!("Wait for MCP servers to connect: {}", servers.join(", "))
    }
}

pub const DISPLAY_NAME: &str = "MCP Wait For Servers";

pub async fn execute(input: &Value) -> ToolOutput {
    let named: Vec<String> = input.get("servers").and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let requested = if !named.is_empty() {
        named
    } else {
        let waiting = pending();
        if waiting.is_empty() {
            configured().into_iter().filter(|name| status(name) == "failed").collect()
        } else {
            waiting
        }
    };
    let normalized: Vec<String> = requested.iter().map(|name| crate::mcp::sanitize(name)).collect();
    let watched = || -> Vec<String> {
        configured().into_iter()
            .filter(|name| requested.contains(name) || normalized.contains(&crate::mcp::sanitize(name)))
            .collect()
    };
    let deadline = tokio::time::Instant::now() + WAIT_LIMIT;
    while watched().iter().any(|name| status(name) == "pending") && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(POLL).await;
    }
    let servers = watched();
    let (mut connected, mut cached, mut failed, mut still_pending, mut needs_auth, mut disabled, mut unconfigured) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for name in &servers {
        match status(name).as_str() {
            "connected" => connected.push(name.clone()),
            "cached" => cached.push(name.clone()),
            "failed" if crate::mcp::unconfigured(name) => unconfigured.push(name.clone()),
            "failed" => failed.push(name.clone()),
            "pending" => still_pending.push(name.clone()),
            "needs-auth" => needs_auth.push(name.clone()),
            "disabled" => disabled.push(name.clone()),
            _ => {}
        }
    }
    let known: Vec<String> = servers.iter().map(|name| crate::mcp::sanitize(name)).collect();
    let unknown: Vec<String> = requested.iter().filter(|name| !known.contains(&crate::mcp::sanitize(name))).cloned().collect();
    let ready = still_pending.is_empty() && failed.is_empty() && needs_auth.is_empty() && disabled.is_empty() && unknown.is_empty();
    let line = |label: &str, names: &[String]| (!names.is_empty()).then(|| format!("{label}: {}", names.join(", ")));
    let named = |names: &[String]| names.iter().filter(|name| !crate::mcp::is_reply_server(name)).cloned().collect::<Vec<_>>();
    let (shown_failed, shown_needs_auth) = (named(&failed), named(&needs_auth));
    let reply_server = if shown_failed.len() < failed.len() {
        Some(crate::mcp::reply_server_note(crate::mcp::ReplyServerLoss::Failed))
    } else if shown_needs_auth.len() < needs_auth.len() {
        Some(crate::mcp::reply_server_note(crate::mcp::ReplyServerLoss::NeedsAuth))
    } else {
        None
    };
    let lines: Vec<String> = [
        Some(format!("ready: {ready}")),
        line("Connected (their tools are now available \u{2014} call them directly)", &connected),
        line("Cached (their tools are available now; connects on first call)", &cached),
        line("Failed to connect", &shown_failed),
        line("Still connecting (try again or proceed without)", &still_pending),
        line("Needs authentication (ask the user to run /mcp)", &shown_needs_auth),
        reply_server,
        line("Disabled (ask the user to enable via /mcp)", &disabled),
        line("Not configured (no URL set \u{2014} retrying will not help; the user must configure the server first)", &unconfigured),
        line("Unknown (no MCP server with this name is configured)", &unknown),
    ].into_iter().flatten().collect();
    ToolOutput {
        content: lines.join("\n"),
        is_error: !ready,
        summary: None,
        loaded_tools: Vec::new(),
        blocks: None,
        result: Some(json!({
            "ready": ready,
            "connected": connected,
            "cached": cached,
            "failed": failed,
            "stillPending": still_pending,
            "needsAuth": needs_auth,
            "disabled": disabled,
            "unconfigured": unconfigured,
            "unknown": unknown,
        })),
        launch: None,
        aux_cost: 0.0,
        thrown: None,
    }
}
