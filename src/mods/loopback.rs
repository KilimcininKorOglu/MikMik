use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use futures_util::FutureExt;

use serde_json::{json, Map, Value};

use crate::gateway::http::{self, Request, Response};

const NOT_FOUND: u16 = 404;
const METHOD_NOT_ALLOWED: u16 = 405;
const MAX_BODY: usize = 128 * 1024 * 1024;

const PROTOCOL_VERSIONS: [&str; 5] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];

struct Bound {
    port: u16,
    secret: String,
    _server: http::Server,
}

static BOUND: tokio::sync::OnceCell<Bound> = tokio::sync::OnceCell::const_new();

static VERSIONS: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn versions() -> std::sync::MutexGuard<'static, HashMap<String, u64>> {
    VERSIONS.lock().unwrap_or_else(|error| error.into_inner())
}

async fn bound() -> Result<&'static Bound, String> {
    BOUND
        .get_or_try_init(|| async {
            let io = super::IO_RUNTIME.as_ref().ok_or_else(|| "no runtime to listen on".to_string())?;
            let secret = uuid::Uuid::new_v4().to_string();
            let wanted = secret.clone();
            let handler: http::Handler = Arc::new(move |request: Request| {
                let reply = answer(request, &wanted);
                async move { reply }.boxed()
            });
            let server = io
                .spawn(http::serve("127.0.0.1", 0, None, MAX_BODY, handler))
                .await
                .map_err(|error| error.to_string())??;
            crate::skills::debug_log_line(&format!("$.tool.register: loopback MCP server listening on 127.0.0.1:{}", server.port));
            Ok(Bound { port: server.port, secret, _server: server })
        })
        .await
}

fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(super) async fn served(plugin: &str, count: usize) -> Result<crate::mcp::ServerConfig, String> {
    let version = {
        let mut versions = versions();
        let version = versions.entry(plugin.to_string()).or_insert(0);
        *version += 1;
        *version
    };
    let bound = bound().await?;
    crate::skills::debug_log_line(&format!("$.tool.register ({plugin}): {count} tool(s) served at 127.0.0.1:{}/{plugin} v{version}", bound.port));
    Ok(crate::mcp::ServerConfig {
        kind: Some("http".into()),
        url: Some(format!("http://127.0.0.1:{}/{}?v={version}", bound.port, encode_component(plugin))),
        headers: [("Authorization".to_string(), format!("Bearer {}", bound.secret))].into(),
        ..crate::mcp::ServerConfig::default()
    })
}

pub(crate) fn serves(config: &crate::mcp::ServerConfig) -> bool {
    let Some(bound) = BOUND.get() else { return false };
    config.transport_name() == "http"
        && config.url.as_deref().and_then(|url| reqwest::Url::parse(url).ok()).is_some_and(|url| {
            url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port_or_known_default() == Some(bound.port)
        })
}

fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn answer(request: Request, secret: &str) -> Response {
    let url = request.parsed_url();
    let segment = url.path().split('/').nth(1).unwrap_or_default();
    let plugin = crate::mcp::policy::decode_uri_component(segment).ok();
    let version = plugin.as_ref().and_then(|plugin| versions().get(plugin).copied());
    let given = request.headers.get("authorization").unwrap_or_default();
    let wanted = format!("Bearer {secret}");
    let (Some(plugin), Some(version), true) = (plugin, version, same_bytes(given.as_bytes(), wanted.as_bytes())) else {
        return Response::text(NOT_FOUND, "not found");
    };
    if request.method != "POST" {
        return Response::text(METHOD_NOT_ALLOWED, "method not allowed").with_header("Allow", "POST");
    }
    exchange(&request, &plugin, version)
}

fn json_error(status: u16, code: i64, message: &str) -> Response {
    Response::json_text(status, json!({ "jsonrpc": "2.0", "error": { "code": code, "message": message }, "id": null }).to_string())
        .with_header("content-type", "application/json")
}

fn is_id(value: &Value) -> bool {
    value.is_string() || value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|number| number.fract() == 0.0)
}

fn has_only(message: &Map<String, Value>, keys: &[&str]) -> bool {
    message.keys().all(|key| keys.contains(&key.as_str()))
}

fn is_message(value: &Value) -> bool {
    let Some(message) = value.as_object() else { return false };
    if message.get("jsonrpc") != Some(&json!("2.0")) {
        return false;
    }
    let params_ok = message.get("params").is_none_or(Value::is_object);
    let method_ok = message.get("method").is_some_and(Value::is_string);
    let id_ok = message.get("id").is_some_and(is_id);
    (method_ok && params_ok && id_ok && has_only(message, &["jsonrpc", "id", "method", "params"]))
        || (method_ok && params_ok && !message.contains_key("id") && has_only(message, &["jsonrpc", "method", "params"]))
        || (id_ok && message.get("result").is_some_and(Value::is_object) && has_only(message, &["jsonrpc", "id", "result"]))
        || (message.get("error").and_then(Value::as_object).is_some_and(|error| {
            error.get("code").is_some_and(|code| code.is_i64() || code.is_u64())
                && error.get("message").is_some_and(Value::is_string)
                && has_only(error, &["code", "message", "data"])
        }) && message.get("id").is_none_or(is_id)
            && has_only(message, &["jsonrpc", "id", "error"]))
}

fn is_request(value: &Value) -> bool {
    value.get("method").is_some_and(Value::is_string) && value.get("id").is_some_and(is_id)
}

fn is_initialize(value: &Value) -> bool {
    let params = value.get("params");
    is_request(value)
        && value.get("method") == Some(&json!("initialize"))
        && params.and_then(|params| params.get("protocolVersion")).is_some_and(Value::is_string)
        && params.and_then(|params| params.get("capabilities")).is_some_and(Value::is_object)
        && params.and_then(|params| params.get("clientInfo")).is_some_and(|info| {
            info.get("name").is_some_and(Value::is_string) && info.get("version").is_some_and(Value::is_string)
        })
}

fn exchange(request: &Request, plugin: &str, version: u64) -> Response {
    const ACCEPT: &str = "Not Acceptable: Client must accept both application/json and text/event-stream";
    let accept = request.headers.get("accept").unwrap_or_default();
    if !accept.contains("application/json") || !accept.contains("text/event-stream") {
        return json_error(406, -32000, ACCEPT);
    }
    if !request.headers.get("content-type").is_some_and(|kind| kind.contains("application/json")) {
        return json_error(415, -32000, "Unsupported Media Type: Content-Type must be application/json");
    }
    let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
        return json_error(400, -32700, "Parse error: Invalid JSON");
    };
    let messages = match body {
        Value::Array(messages) => messages,
        message => vec![message],
    };
    if !messages.iter().all(is_message) {
        return json_error(400, -32700, "Parse error: Invalid JSON-RPC message");
    }
    if messages.iter().any(is_initialize) {
        if messages.len() > 1 {
            return json_error(400, -32600, "Invalid Request: Only one initialization request is allowed");
        }
    } else if let Some(asked) = request.headers.get("mcp-protocol-version").filter(|asked| !PROTOCOL_VERSIONS.contains(&asked.as_str())) {
        let message = format!("Bad Request: Unsupported protocol version: {asked} (supported versions: {})", PROTOCOL_VERSIONS.join(", "));
        return json_error(400, -32000, &message);
    }
    let answers: Vec<Value> = messages.iter().filter(|message| is_request(message)).map(|message| respond(plugin, version, message)).collect();
    let body = match answers.len() {
        0 => return Response::empty(202),
        1 => answers[0].to_string(),
        _ => Value::Array(answers).to_string(),
    };
    Response::json_text(200, body).with_header("content-type", "application/json")
}

fn respond(plugin: &str, version: u64, request: &Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    let made = match request.get("method").and_then(Value::as_str).unwrap_or_default() {
        "initialize" => initialize(plugin, version, &params),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": super::registry::served_tools(plugin) })),
        "tools/call" => call(plugin, &params),
        _ => Err((-32601, "Method not found".to_string())),
    };
    match made {
        Ok(result) => json!({ "result": result, "jsonrpc": "2.0", "id": id }),
        Err((code, message)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
    }
}

fn initialize(plugin: &str, version: u64, params: &Value) -> Result<Value, (i64, String)> {
    let Some(asked) = params.get("protocolVersion").and_then(Value::as_str) else {
        return Err((-32603, "Invalid initialize request: protocolVersion is a string".into()));
    };
    let protocol = if PROTOCOL_VERSIONS.contains(&asked) { asked } else { PROTOCOL_VERSIONS[0] };
    Ok(json!({
        "protocolVersion": protocol,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": plugin, "version": format!("plugin-tools-{version}") },
        "instructions": format!("Tools registered by the {plugin} plugin through $.tool.register."),
    }))
}

fn call(plugin: &str, params: &Value) -> Result<Value, (i64, String)> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err((-32602, "Invalid tools/call request: params.name is a string".into()));
    };
    let text = super::registry::unanswered(plugin, name);
    Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registered_tool_is_served_over_mcp_and_refused_without_its_secret() {
        let plugin = "zz-loopback";
        let io = super::super::IO_RUNTIME.as_ref().expect("the hooks runtime");
        io.block_on(async {
            let spec = json!({ "name": "lookup", "description": "Look up", "inputSchema": { "properties": { "q": { "type": "string" } } }, "isDeferred": false });
            let made = super::super::registry::register_tool(plugin, "zz-loopback@m", spec).await.expect("registered");
            let visible = "mcp__zz-loopback__lookup";
            assert_eq!(made, json!({ "tool": visible }));
            assert!(crate::mcp::registered(visible), "the tool lists once its server connects");
            assert!(super::super::registry::servers().contains(&(plugin.to_string(), "zz-loopback@m".to_string())));
            let row = crate::mcp::status_rows().into_iter().find(|row| row["name"] == plugin).expect("the server's /mcp row");
            assert_eq!((row["scope"].as_str(), row["status"].as_str()), (Some("dynamic"), Some("connected")));
            let called = crate::mcp::call_server_tool(plugin, "lookup", json!({ "q": "x" })).await.expect("connected").expect("answered");
            let unanswered = "zz-loopback registered the tool lookup but no hook answered this call: add on(\"tool.run\", { tool: \"mcp__zz-loopback__lookup\" }, ($, e) => ({ result: ... })) to the plugin.";
            assert_eq!(called, json!({ "content": [{ "type": "text", "text": unanswered }], "isError": true }));

            let config = crate::mcp::server_config(plugin).expect("mounted");
            assert!(serves(&config));
            let url = config.url.clone().expect("a url");
            let bearer = config.headers["Authorization"].clone();
            let client = reqwest::Client::builder().no_proxy().build().expect("client");
            let list = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list" }).to_string();
            let post = |authorization: Option<&str>| {
                let request = client.post(&url).header("content-type", "application/json").header("accept", "application/json, text/event-stream").body(list.clone());
                match authorization {
                    Some(value) => request.header("authorization", value),
                    None => request,
                }
            };
            for refused in [post(None), post(Some("Bearer not-the-secret-at-all-0000000000"))] {
                let answer = refused.send().await.expect("answered");
                assert_eq!(answer.status().as_u16(), 404);
                assert_eq!(answer.text().await.expect("body"), "not found");
            }
            let got = client.get(&url).header("authorization", &bearer).send().await.expect("answered");
            assert_eq!((got.status().as_u16(), got.headers()["allow"].to_str().ok()), (405, Some("POST")));
            let listed: Value = post(Some(&bearer)).send().await.expect("answered").json().await.expect("json");
            assert_eq!(listed, json!({ "result": { "tools": [{
                "name": "lookup", "description": "Look up",
                "inputSchema": { "properties": { "q": { "type": "string" } }, "type": "object" },
                "_meta": { "anthropic/alwaysLoad": true },
            }] }, "jsonrpc": "2.0", "id": 7 }));

            assert!(super::super::registry::dispose(plugin, "tool", visible));
            assert!(super::super::registry::dispose_tool(plugin, visible).await);
            assert!(!crate::mcp::registered(visible));
            assert!(crate::mcp::server_config(plugin).is_none());
        });
    }
}
