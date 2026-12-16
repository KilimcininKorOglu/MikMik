use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use serde_json::{json, Map, Value};

static NAME: OnceLock<Option<String>> = OnceLock::new();

const NONE: &str = "none";

pub fn set_at_launch(tool: Option<&str>, prompts: Option<&str>, sdk_url: bool) {
    let name = if prompts == Some(NONE) {
        Some(NONE.to_string())
    } else if sdk_url {
        Some("stdio".to_string())
    } else {
        tool.map(str::to_string)
    };
    let _ = NAME.set(name);
}

pub fn name() -> Option<&'static str> {
    NAME.get().and_then(Option::as_deref)
}

fn answers(name: Option<&str>) -> bool {
    name.is_some_and(|name| name != NONE)
}

pub fn someone_answers() -> bool {
    crate::transcript::interactive() || answers(name())
}

pub fn mcp_tool() -> Option<&'static str> {
    name().filter(|name| *name != NONE && *name != "stdio")
}

pub enum Host {
    Worker(&'static Arc<crate::bridge::worker::SdkChild>),
    Stdio,
    Mcp(&'static str),
}

pub fn host() -> Option<Host> {
    if let Some(child) = crate::bridge::worker::active() {
        return Some(Host::Worker(child));
    }
    match name()? {
        NONE => None,
        "stdio" => Some(Host::Stdio),
        tool => Some(Host::Mcp(tool)),
    }
}

pub enum Answer {
    Result(Value),
    Unanswered,
    Thrown(String),
}

impl Host {
    pub async fn ask(&self, tool: &str, input: &Value, tool_use_id: &str, metadata: Map<String, Value>) -> Answer {
        match self {
            Host::Worker(child) => match child.ask_permission(tool, input, tool_use_id, metadata).await {
                Some(answer) => Answer::Result(answer),
                None => Answer::Unanswered,
            },
            Host::Stdio => ask_stdio(tool, input, tool_use_id, metadata).await,
            Host::Mcp(prompt_tool) => ask_mcp(prompt_tool, tool, input, tool_use_id).await,
        }
    }
}

const STREAM_CLOSED: &str = crate::sdk_control::transport::STREAM_CLOSED;

fn request_failed(error: &str) -> Answer {
    deny(format!("Tool permission request failed: {error}"))
}

fn expected_shape() -> String {
    format!("Expected {{behavior: 'allow', updatedInput?: object}} or {{behavior: 'deny', message: string}}. updatedPermissions may hold at most {UPDATE_CAP} updates, rules and directories in all.")
}

async fn ask_stdio(tool: &str, input: &Value, tool_use_id: &str, metadata: Map<String, Value>) -> Answer {
    use crate::sdk_control::transport::HostError;
    // Dropped by an abort, the request is withdrawn with a
    // `control_cancel_request`.
    let result = crate::sdk_control::host::can_use_tool(tool, input, tool_use_id, metadata).await;
    match result {
        Ok(result) => match permission_result(result) {
            Some(answer) => Answer::Result(answer),
            None => deny(format!("The canUseTool callback returned an invalid permission result. {}", expected_shape())),
        },
        Err(HostError::Failed(error)) => request_failed(&format!("Error: {}", error.message)),
        Err(HostError::Closed | HostError::Aborted) => request_failed(STREAM_CLOSED),
    }
}

pub fn prompts_off() -> bool {
    name() == Some(NONE)
}

pub async fn ask_host(request: Map<String, Value>) -> Option<Value> {
    crate::sdk_control::host::ask_request(request).await.ok()
}

pub(crate) fn response_names_another_tool(response: &Value, tool: &str) -> bool {
    response.get("subtype").and_then(Value::as_str) == Some("success")
        && response.pointer("/response/toolName").and_then(Value::as_str).is_some_and(|name| name != tool)
}

static MCP_FOUND: AtomicBool = AtomicBool::new(false);

const UPDATE_CAP: usize = 4096;

fn deny(message: String) -> Answer {
    Answer::Result(json!({"behavior": "deny", "message": message}))
}

async fn ask_mcp(prompt_tool: &str, tool: &str, input: &Value, tool_use_id: &str) -> Answer {
    if !MCP_FOUND.load(Ordering::SeqCst) {
        let available = crate::mcp::tool_names();
        if !available.iter().any(|name| name == prompt_tool) {
            let listed = if available.is_empty() { "none".to_string() } else { available.join(", ") };
            eprintln!("Error: MCP tool {prompt_tool} (passed via --permission-prompt-tool) not found. Available MCP tools: {listed}\n");
            std::process::exit(1);
        }
        MCP_FOUND.store(true, Ordering::SeqCst);
    }
    let arguments = json!({"tool_name": tool, "input": input, "tool_use_id": tool_use_id});
    let result = match crate::mcp::call_tool(prompt_tool, arguments, None).await {
        Ok(result) if result.is_error => {
            return Answer::Thrown(result.content.as_str().unwrap_or_default().to_string());
        }
        Ok(result) => result,
        Err(crate::mcp::CallError::UnknownTool) => {
            return deny("The permission prompt tool is no longer available \u{2014} its MCP server is not connected in this session.".into());
        }
        Err(crate::mcp::CallError::Failed(message)) => return Answer::Thrown(message),
    };
    let text = match &result.content {
        Value::Array(blocks) => blocks.first().filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|block| block.get("text")).and_then(Value::as_str),
        _ => None,
    };
    let Some(text) = text else {
        return Answer::Thrown("Permission prompt tool returned an invalid result. Expected a single text block param with type=\"text\" and a string text value.".into());
    };
    let Some(answer) = serde_json::from_str::<Value>(text).ok().and_then(permission_result) else {
        return deny(format!("The permission prompt tool returned an invalid permission result. {}", expected_shape()));
    };
    let allowed = answer.get("behavior").and_then(Value::as_str) == Some("allow");
    if allowed && connector_named(tool) {
        return deny("This MCP server's name starts like a claude.ai connector's, so --permission-prompt-tool cannot approve its tools. To use them here, the server needs another name.".into());
    }
    if allowed && crate::mcp::requires_user_interaction(tool) {
        return deny("MCP tool requires user interaction; not supported via --permission-prompt-tool".into());
    }
    Answer::Result(answer)
}

fn permission_result(value: Value) -> Option<Value> {
    let Value::Object(map) = value else { return None };
    let tool_use_id = match map.get("toolUseID") {
        None => None,
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => return None,
    };
    let mut out = Map::new();
    match map.get("behavior").and_then(Value::as_str)? {
        "allow" => {
            out.insert("behavior".into(), json!("allow"));
            match map.get("updatedInput") {
                None => {}
                Some(Value::Object(input)) => {
                    out.insert("updatedInput".into(), Value::Object(input.clone()));
                }
                Some(_) => return None,
            }
            match map.get("updatedPermissions") {
                None => {}
                Some(Value::Array(updates)) if updates.len() <= UPDATE_CAP => {
                    out.insert("updatedPermissions".into(), Value::Array(updates.clone()));
                }
                Some(_) => return None,
            }
        }
        "deny" => {
            out.insert("behavior".into(), json!("deny"));
            out.insert("message".into(), json!(map.get("message")?.as_str()?));
            match map.get("interrupt") {
                None => {}
                Some(Value::Bool(interrupt)) => {
                    out.insert("interrupt".into(), json!(interrupt));
                }
                Some(_) => return None,
            }
        }
        _ => return None,
    }
    if let Some(id) = tool_use_id {
        out.insert("toolUseID".into(), json!(id));
    }
    Some(Value::Object(out))
}

fn connector_named(tool: &str) -> bool {
    let Some(server) = tool.strip_prefix("mcp__").and_then(|rest| rest.split("__").next()) else {
        return false;
    };
    server.starts_with("claude_ai_")
        && crate::mcp::server_config(server).is_none_or(|config| config.transport_name() != "claudeai-proxy")
}
