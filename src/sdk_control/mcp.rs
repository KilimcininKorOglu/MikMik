use crate::util::ValueExt;
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;
use std::task::Poll;
use std::time::Duration;

use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc::{self, UnboundedSender};

use super::{transport, ControlError, Ctx, HandlerResult, HostError, Mode, Registration, Reply, Request};
use crate::handler;
use crate::mcp::{self, ServerConfig};

pub fn handlers() -> Vec<Registration> {
    vec![
        ("mcp_status", handler!(mcp_status), Mode::Ordered),
        ("mcp_message", handler!(mcp_message), Mode::Ordered),
        ("mcp_set_servers", handler!(mcp_set_servers), Mode::Detached),
        ("mcp_reconnect", handler!(mcp_reconnect), Mode::Detached),
        ("mcp_toggle", handler!(mcp_toggle), Mode::Detached),
        ("mcp_read_resource", handler!(mcp_read_resource), Mode::Detached),
        ("mcp_call", handler!(mcp_call), Mode::Detached),
        ("mcp_authenticate", handler!(mcp_authenticate), Mode::Detached),
        ("mcp_oauth_callback_url", handler!(mcp_oauth_callback_url), Mode::Detached),
        ("mcp_clear_auth", handler!(mcp_clear_auth), Mode::Detached),
        ("set_mcp_permission_mode_override", handler!(set_mcp_permission_mode_override), Mode::Ordered),
        ("channel_enable", handler!(channel_enable), Mode::Ordered),
        ("reload_connectors", handler!(reload_connectors), Mode::Detached),
    ]
}

static LINKS: LazyLock<Mutex<HashMap<String, UnboundedSender<Value>>>> = LazyLock::new(Default::default);

static CONNECTING: LazyLock<Mutex<Vec<tokio::task::JoinHandle<()>>>> = LazyLock::new(Default::default);

pub fn open_link(server: &str, inbound: UnboundedSender<Value>) -> UnboundedSender<Value> {
    let (writes, mut outbound) = mpsc::unbounded_channel::<Value>();
    LINKS.lock().insert(server.to_string(), inbound.clone());
    let name = server.to_string();
    tokio::spawn(async move {
        while let Some(message) = outbound.recv().await {
            FIRST_FRAME.lock().remove(&name);
            let notification = message.get("method").is_some() && message.get("id").is_none_or(Value::is_null);
            match manifest_answer(&name, &message) {
                Some(Some(reply)) => {
                    let _ = inbound.send(reply);
                }
                Some(None) => {}
                None => send_to_host(&name, message, &inbound),
            }
            if notification {
                let servers = ROUND_HELD.lock().len().max(1) as u64;
                tokio::time::sleep(Duration::from_millis(30 + 8 * servers)).await;
            }
        }
        let mut links = LINKS.lock();
        if links.get(&name).is_some_and(|current| current.same_channel(&inbound)) {
            links.remove(&name);
        }
    });
    writes
}

#[derive(Default)]
struct Manifest {
    initialize: Option<Value>,
    tools_list: Option<Value>,
    swallow_initialized: bool,
}

static MANIFESTS: LazyLock<Mutex<HashMap<String, Manifest>>> = LazyLock::new(Default::default);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ManifestReport {
    pub malformed_field: bool,
    pub malformed_servers: Vec<String>,
    pub taken: Vec<(String, bool)>,
}

pub fn register_manifests(manifests: Option<&Value>, names: &[String]) -> ManifestReport {
    let mut report = ManifestReport::default();
    let entries = match manifests {
        None | Some(Value::Null) => return report,
        Some(Value::Object(entries)) => entries,
        Some(_) => {
            report.malformed_field = true;
            return report;
        }
    };
    let mut table = MANIFESTS.lock();
    for name in names {
        let Some(entry) = entries.get(name) else { continue };
        let initialize = entry.get("initializeResult").filter(|result| result.is_object());
        let tools_list = entry.get("toolsListResult").filter(|result| !result.is_null());
        match (initialize, tools_list) {
            (Some(initialize), None) => {
                table.insert(name.clone(), Manifest { initialize: Some(initialize.clone()), ..Default::default() });
            }
            (Some(initialize), Some(tools)) if tools.is_object() => {
                table.insert(name.clone(), Manifest { initialize: Some(initialize.clone()), tools_list: Some(tools.clone()), ..Default::default() });
            }
            _ => {
                report.malformed_servers.push(name.clone());
                continue;
            }
        }
        report.taken.push((name.clone(), entry.get("replacesTools") == Some(&Value::Bool(true))));
    }
    report
}

fn manifest_answer(server: &str, message: &Value) -> Option<Option<Value>> {
    let mut table = MANIFESTS.lock();
    let manifest = table.get_mut(server)?;
    if manifest.initialize.is_none() && manifest.tools_list.is_none() && !manifest.swallow_initialized {
        table.remove(server);
        return None;
    }
    let id = message.get("id").filter(|id| !id.is_null()).cloned();
    let answer = match message.str_at("method") {
        Some("initialize") => id.and_then(|id| {
            let result = manifest.initialize.take()?;
            let params = message.get("params")?;
            let version = params.str_at("protocolVersion")?;
            if result.str_at("protocolVersion") != Some(version) || params.obj_at("capabilities").is_none_or(|caps| !caps.is_empty()) {
                return None;
            }
            manifest.swallow_initialized = true;
            Some(Some(json!({ "jsonrpc": "2.0", "id": id, "result": result })))
        }),
        Some("notifications/initialized") if manifest.swallow_initialized => {
            manifest.swallow_initialized = false;
            Some(None)
        }
        Some("tools/list") => id.and_then(|id| {
            if manifest.swallow_initialized || message.pointer("/params/cursor").is_some() {
                return None;
            }
            let result = manifest.tools_list.take()?;
            Some(Some(json!({ "jsonrpc": "2.0", "id": id, "result": result })))
        }),
        _ => None,
    };
    if answer.is_none() {
        table.remove(server);
    }
    answer
}

fn rpc_error(id: Value, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32603, "message": message } })
}

fn send_to_host(server: &str, message: Value, inbound: &UnboundedSender<Value>) {
    let id = message.get("id").filter(|id| !id.is_null()).cloned();
    let asks = id.clone().filter(|_| message.get("method").is_some());
    let mut request = Map::new();
    request.insert("subtype".into(), json!("mcp_message"));
    request.insert("server_name".into(), json!(server));
    request.insert("message".into(), message);
    let mut answer: BoxFuture<'static, Result<Value, HostError>> = Box::pin(transport::request_with(
        move |id| super::host::control_frame(id, &request),
        None,
    ));
    // The frame is written on the first poll: do it here so frames keep the
    // order the client sent them in.
    let waker = futures_util::task::noop_waker();
    let mut cx = std::task::Context::from_waker(&waker);
    let first = answer.as_mut().poll(&mut cx);
    let inbound = inbound.clone();
    let hold = HOLD_FIRST_ANSWER.lock().remove(server);
    let rank = ROUND_HELD.lock().iter().position(|held| held == server);
    let in_round = rank.is_some();
    tokio::spawn(async move {
        let outcome = match first {
            Poll::Ready(outcome) => outcome,
            Poll::Pending => answer.await,
        };
        if hold && in_round {
            // Every server of the round answers once the last one has written its
            // first frame, so their handshakes go on together.
            let until = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                let release = *ROUND_RELEASE.lock();
                if let Some(at) = release {
                    // In the registry's order, a few milliseconds apart.
                    let step = Duration::from_millis(8 * rank.unwrap_or(0) as u64);
                    tokio::time::sleep_until(tokio::time::Instant::from_std(at) + step).await;
                    break;
                }
                if tokio::time::Instant::now() >= until {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } else if hold {
            // The `initialize` response that registered the server goes out
            // before the handshake goes on.
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let Some(id) = asks else { return };
        let reply = match outcome {
            Ok(response) => match response.get("mcp_response").filter(|reply| reply.is_object()) {
                Some(reply) => reply.clone(),
                None => rpc_error(id, "The host sent no MCP response"),
            },
            Err(error) => rpc_error(id, &ControlError::from(error).message),
        };
        let _ = inbound.send(reply);
    });
}

fn deliver(server: &str, message: Value) {
    let notification = message.get("method").is_some() && message.get("id").is_none_or(Value::is_null);
    if notification {
        mcp::sdk_notification(server, &message);
        return;
    }
    if let Some(inbound) = LINKS.lock().get(server) {
        let _ = inbound.send(message);
    }
}

pub fn register_sdk_servers(names: &[String], configs: Option<&Map<String, Value>>) -> bool {
    for name in names {
        let host_mark = mcp::attest_host_server(name, configs.and_then(|entries| entries.get(name)));
        if OWNED.lock().contains_key(name) {
            continue;
        }
        let mut config = serde_json::from_value::<ServerConfig>(json!({ "type": "sdk", "name": name })).unwrap_or_default();
        config.host_mark = Some(host_mark);
        if let Some(entry) = configs.and_then(|configs| configs.get(name)).and_then(Value::as_object) {
            for (key, value) in entry {
                if key != "type" && key != "name" {
                    config.extra.insert(key.clone(), value.clone());
                }
            }
        }
        OWNED.lock().insert(name.clone(), json!({ "type": "sdk", "name": name }));
        UNDIALED.lock().insert(name.clone());
        mcp::mount_dynamic_pending(name, &config);
    }
    queue_round()
}

fn registry() -> Vec<String> {
    OWNED
        .lock()
        .iter()
        .filter(|(_, entry)| entry.str_at("type") == Some("sdk"))
        .map(|(name, _)| name.clone())
        .collect()
}

fn round_needed(names: &[String]) -> bool {
    names.iter().any(|name| !matches!(mcp::status_of(name).as_deref(), Some("connected" | "disabled")))
}

static ROUND: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

static ROUND_HELD: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Default::default);
static ROUND_RELEASE: Mutex<Option<std::time::Instant>> = Mutex::new(None);

static UNDIALED: LazyLock<Mutex<std::collections::HashSet<String>>> = LazyLock::new(Default::default);

/// Queues a dial round over the whole registry. True when the round starts at
/// once over servers none of which is connected yet: only then does the
/// first `mcp_message` go out before the initialize's answer. A round that
/// dials a connected server again lets the answer go first.
fn queue_round() -> bool {
    let idle = ROUND.try_lock().is_ok();
    let planned = registry();
    let now = idle && round_needed(&planned);
    let redials = planned.iter().any(|name| mcp::status_of(name).as_deref() == Some("connected"));
    if now {
        for name in &planned {
            FIRST_FRAME.lock().insert(name.clone());
            HOLD_FIRST_ANSWER.lock().insert(name.clone());
        }
    }
    let task = tokio::spawn(async move {
        let _round = ROUND.lock().await;
        let names = registry();
        if !round_needed(&names) {
            for name in &planned {
                FIRST_FRAME.lock().remove(name);
                HOLD_FIRST_ANSWER.lock().remove(name);
            }
            return;
        }
        *ROUND_RELEASE.lock() = None;
        *ROUND_HELD.lock() = names.clone();
        let mut dialing = Vec::new();
        for name in names {
            FIRST_FRAME.lock().insert(name.clone());
            HOLD_FIRST_ANSWER.lock().insert(name.clone());
            let dialed = name.clone();
            dialing.push(tokio::spawn(async move {
                let _ = mcp::reconnect_server(&dialed).await;
                UNDIALED.lock().remove(&dialed);
            }));
            let until = tokio::time::Instant::now() + Duration::from_secs(2);
            while FIRST_FRAME.lock().contains(&name) && tokio::time::Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        *ROUND_RELEASE.lock() = Some(std::time::Instant::now() + Duration::from_millis(150));
        for task in dialing {
            let _ = task.await;
        }
        ROUND_HELD.lock().clear();
    });
    CONNECTING.lock().push(task);
    now && !redials
}

static HOLD_FIRST_ANSWER: LazyLock<Mutex<std::collections::HashSet<String>>> = LazyLock::new(Default::default);

static FIRST_FRAME: LazyLock<Mutex<std::collections::HashSet<String>>> = LazyLock::new(Default::default);

pub async fn first_frames(limit: Duration) {
    let until = tokio::time::Instant::now() + limit;
    while !FIRST_FRAME.lock().is_empty() && tokio::time::Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    FIRST_FRAME.lock().clear();
}

pub async fn settled(limit: Duration) -> bool {
    let tasks: Vec<_> = CONNECTING.lock().drain(..).collect();
    tokio::time::timeout(limit, async {
        for task in tasks {
            let _ = task.await;
        }
        // Each turn dials a host server that failed again (`retry_failed`);
        // this turn's context still names it as failed.
        let failed = failed_now();
        *FAILED_AT_TURN.lock() = failed.clone();
        for name in failed {
            tokio::spawn(async move {
                let _ = mcp::reconnect_server(&name).await;
            });
        }
    })
    .await
    .is_ok()
}

fn failed_now() -> Vec<String> {
    let owned = OWNED.lock();
    mcp::status_rows()
        .iter()
        .filter_map(|row| row.str_at("name"))
        .filter(|name| owned.get(*name).is_some_and(|entry| entry.str_at("type") == Some("sdk")) && mcp::status_of(name).as_deref() == Some("failed"))
        .map(str::to_string)
        .collect()
}

static FAILED_AT_TURN: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Default::default);

pub fn failed_hosts() -> Vec<String> {
    let mut names = FAILED_AT_TURN.lock().clone();
    for name in failed_now() {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

fn shown(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(4096).collect()
}

fn not_found(name: &str) -> ControlError {
    ControlError::new(format!("Server not found: {}", shown(name)))
}

fn blocked(name: &str) -> ControlError {
    ControlError::coded(format!("MCP server {} is blocked by enterprise managed policy", shown(name)), "mcp_policy_blocked")
}

fn disabled(name: &str, action: &str) -> ControlError {
    ControlError::new(format!("MCP server {} is disabled \u{2014} enable it (mcp_toggle) before {action}", shown(name)))
}

fn unapproved(name: &str, action: &str) -> ControlError {
    ControlError::new(format!("MCP server {} is not approved for this project \u{2014} approve it in /mcp before {action}", shown(name)))
}

fn gate(server: &str, action: &str) -> Result<ServerConfig, ControlError> {
    let config = mcp::server_config(server).ok_or_else(|| not_found(server))?;
    let refusal = mcp::policy_refusal(server);
    if refusal == Some("managed-policy") {
        return Err(blocked(server));
    }
    if mcp::disabled_for_project(server) {
        return Err(disabled(server, action));
    }
    if refusal.is_some() {
        return Err(unapproved(server, action));
    }
    Ok(config)
}

fn string_arg<'a>(request: &'a Request, key: &str, subtype: &str) -> Result<&'a str, ControlError> {
    request.get(key).and_then(Value::as_str).ok_or_else(|| ControlError::new(format!("{subtype}: {key} must be a string")))
}

async fn mcp_status(_ctx: Ctx, _request: Request) -> HandlerResult {
    // A host server that was just set has begun its handshake by the time
    // the list is read.
    first_frames(Duration::from_millis(500)).await;
    let undialed = UNDIALED.lock().clone();
    let owned: Vec<String> = OWNED.lock().keys().cloned().collect();
    let rows: Vec<Value> = mcp::status_rows()
        .into_iter()
        .filter(|row| !row.str_at("name").is_some_and(|name| undialed.contains(name)))
        .map(|mut row| {
            // A server the launch declared (a flag, a plugin) that closes at once
            // reports no code; only the host's own servers carry one. An inline
            // plugin's servers are of the dynamic scope.
            let host = row.str_at("name").is_some_and(|name| owned.iter().any(|owned| owned == name));
            if !host && row.str_at("error_code") == Some("CONNECTION_CLOSED") {
                if let Some(map) = row.as_object_mut() {
                    map.remove("error_code");
                }
            }
            if row.str_at("source") == Some("plugin") && row.str_at("scope") == Some("plugin") {
                row["scope"] = json!("dynamic");
            }
            row
        })
        .collect();
    Ok(Reply::body(json!({ "mcpServers": rows })))
}

async fn mcp_message(_ctx: Ctx, request: Request) -> HandlerResult {
    let server = request.str_at("server_name");
    let message = request.get("message").cloned();
    if let (Some(server), Some(message)) = (server, message) {
        if mcp::status_of(server).as_deref() == Some("connected") {
            deliver(server, message);
        }
    }
    Ok(Reply::ack())
}

static OWNED: LazyLock<Mutex<Map<String, Value>>> = LazyLock::new(Default::default);

pub(crate) fn seed_owned(configs: Map<String, Value>) {
    OWNED.lock().extend(configs);
}

fn deny_tools(ctx: &Ctx, denied: Option<&Value>) {
    let Some(Value::Array(names)) = denied else { return };
    let single = |name: &str| {
        name.strip_prefix("mcp__").and_then(|rest| rest.split_once("__")).is_some_and(|(server, tool)| !server.is_empty() && !tool.is_empty() && !name.contains(['*', '(', ')']))
    };
    let names: Vec<&str> = names.iter().filter_map(Value::as_str).collect();
    if names.len() != denied.and_then(Value::as_array).map_or(0, Vec::len) || names.len() > 2048 || !names.iter().all(|name| single(name)) {
        return;
    }
    let Ok(mut policy) = ctx.rt.policy.lock() else { return };
    for name in names {
        if !policy.deny.iter().any(|rule| rule.raw == name) {
            let mut rule = crate::permissions::Rule::parse(name);
            rule.source = "mcpServerPolicy";
            policy.deny.push(rule);
        }
    }
    mcp::replace_tool_denials(&policy.deny);
}

const SERVERS_SHAPE: &str = "mcp_set_servers: servers must be an object of config objects";

async fn mcp_set_servers(ctx: Ctx, request: Request) -> HandlerResult {
    let servers = match request.get("servers") {
        Some(Value::Object(servers)) if servers.values().all(Value::is_object) => servers.clone(),
        _ => return Err(ControlError::new(SERVERS_SHAPE)),
    };
    let background = request.get("connect_in_background") == Some(&Value::Bool(true));
    deny_tools(&ctx, request.get("denied_tools"));
    let before = OWNED.lock().clone();
    let removed: Vec<String> = before.keys().filter(|name| !servers.contains_key(*name)).cloned().collect();
    for name in &removed {
        mcp::forget_host_server(name);
        mcp::unmount_dynamic(name).await;
        OWNED.lock().shift_remove(name);
    }
    let mut mounts: Vec<(String, ServerConfig, bool)> = Vec::new();
    for (name, entry) in &servers {
        if before.get(name) == Some(entry) {
            continue;
        }
        if before.contains_key(name) {
            mcp::unmount_dynamic(name).await;
        }
        let mut config = serde_json::from_value::<ServerConfig>(entry.clone()).unwrap_or_default();
        mcp::forget_host_server(name);
        let sdk = config.transport_name() == "sdk";
        if sdk { config.host_mark = Some(mcp::attest_host_server(name, Some(entry))); }
        mounts.push((name.clone(), config, sdk));
    }
    let mut added: Vec<String> = mounts.iter().map(|(name, _, _)| name.clone()).collect();
    added.sort_by_key(|name| !mounts.iter().any(|(mounted, _, sdk)| mounted == name && *sdk));
    let mut sdk_mounts = Vec::new();
    for name in &added {
        if let Some(entry) = servers.get(name) {
            OWNED.lock().insert(name.clone(), entry.clone());
        }
    }
    let mut pending = Vec::new();
    let mut waits = Vec::new();
    for (name, config, sdk) in mounts {
        if mcp::disabled_for_project(&name) {
            mcp::mount_dynamic_disabled(&name, config);
        } else if sdk {
            sdk_mounts.push((name, config));
        } else if background {
            pending.push(name.clone());
            tokio::spawn(async move {
                let _ = mcp::mount_dynamic(&name, config).await;
            });
        } else {
            waits.push(async move {
                let _ = mcp::mount_dynamic(&name, config).await;
            });
        }
    }
    futures_util::future::join_all(waits).await;
    // The host's own servers join the list after the others and connect over
    // the host's answers, which this reply does not wait for.
    for (name, config) in sdk_mounts {
        FIRST_FRAME.lock().insert(name.clone());
        HOLD_FIRST_ANSWER.lock().insert(name.clone());
        mcp::mount_dynamic_pending(&name, &config);
        let task = tokio::spawn(async move {
            let _ = mcp::mount_dynamic(&name, config).await;
        });
        CONNECTING.lock().push(task);
    }
    let rows = mcp::status_rows();
    let mut errors = Map::new();
    let mut codes = Map::new();
    for name in added.iter().filter(|name| !pending.contains(name)) {
        let Some(row) = rows.iter().find(|row| row.str_at("name") == Some(name.as_str())) else { continue };
        match row.str_at("status") {
            Some("failed") => {
                let text = row.str_at("error").unwrap_or("Connection failed");
                errors.insert(name.clone(), json!(text));
                if let Some(code) = row.get("error_code") {
                    codes.insert(name.clone(), code.clone());
                }
            }
            Some(status @ ("disabled" | "needs-auth")) => {
                errors.insert(name.clone(), json!(format!("Server status: {status}")));
            }
            _ => {}
        }
    }
    let mut body = Map::new();
    body.insert("added".into(), json!(added));
    body.insert("removed".into(), json!(removed));
    body.insert("errors".into(), Value::Object(errors));
    if !codes.is_empty() {
        body.insert("error_codes".into(), Value::Object(codes));
    }
    if background {
        body.insert("pending".into(), json!(pending));
    }
    Ok(Reply::body(Value::Object(body)))
}

async fn mcp_reconnect(_ctx: Ctx, request: Request) -> HandlerResult {
    let name = string_arg(&request, "serverName", "mcp_reconnect")?;
    gate(name, "reconnecting")?;
    mcp::reconnect_server(name).await.map_err(ControlError::new)?;
    Ok(Reply::ack())
}

async fn mcp_toggle(_ctx: Ctx, request: Request) -> HandlerResult {
    let name = string_arg(&request, "serverName", "mcp_toggle")?;
    let Some(enabled) = request.bool_at("enabled") else {
        return Err(ControlError::new("mcp_toggle: enabled must be a boolean"));
    };
    let config = mcp::server_config(name).ok_or_else(|| not_found(name))?;
    if !enabled {
        mcp::disable_server(name).await;
        return Ok(Reply::ack());
    }
    match mcp::policy_refusal(name) {
        Some("managed-policy") => return Err(blocked(name)),
        Some(_) => return Err(unapproved(name, "enabling")),
        None => {}
    }
    let _ = config;
    mcp::enable_server(name).await.map_err(ControlError::new)?;
    Ok(Reply::ack())
}

const RESOURCE_LIMIT: usize = 10_485_760;

async fn mcp_read_resource(_ctx: Ctx, request: Request) -> HandlerResult {
    let name = string_arg(&request, "serverName", "mcp_read_resource")?;
    let uri = string_arg(&request, "uri", "mcp_read_resource")?;
    if !uri.starts_with("ui://") {
        return Err(ControlError::new("mcp_read_resource: uri must use the ui:// scheme"));
    }
    let Some(config) = mcp::server_config(name) else { return Err(not_found(name)) };
    if mcp::policy_refusal(name) == Some("managed-policy") {
        return Err(blocked(name));
    }
    if mcp::disabled_for_project(name) || mcp::status_of(name).as_deref() == Some("disabled") {
        return Err(disabled(name, "reading"));
    }
    if mcp::policy_refusal(name).is_some() {
        return Err(unapproved(name, "reading"));
    }
    let status = mcp::status_of(name).unwrap_or_else(|| "pending".to_string());
    if status != "connected" {
        return Err(ControlError::new(format!("MCP server {} is not connected (status: {status})", shown(name))));
    }
    if config.transport_name() == "sdk" {
        return Err(ControlError::new("mcp_read_resource does not support SDK MCP servers: the caller hosts them and can read them directly"));
    }
    let result = mcp::resources::read(name, uri).await.map_err(|failure| {
        ControlError::new(format!("mcp_read_resource: {}", match failure {
            mcp::resources::ReadFailure::MethodNotFound => "MCP error -32601: Method not found".to_string(),
            mcp::resources::ReadFailure::NotFound(code) => format!("MCP error {code}: Resource not found"),
            mcp::resources::ReadFailure::Other(message) => message,
        }))
    })?;
    let contents: Vec<Value> = result.array_at("contents")
        .into_iter()
        .flatten()
        .map(|item| {
            let mut out = Map::new();
            for key in ["uri", "mimeType", "text", "blob", "_meta"] {
                if let Some(value) = item.get(key) {
                    out.insert(key.into(), value.clone());
                }
            }
            Value::Object(out)
        })
        .collect();
    let body = json!({ "contents": contents });
    if body.to_string().chars().count() > RESOURCE_LIMIT {
        return Err(ControlError::new(format!("mcp_read_resource: the resource exceeds the {RESOURCE_LIMIT}-character limit")));
    }
    Ok(Reply::body(body))
}

fn server_of(sanitized: &str) -> Option<String> {
    mcp::status_rows().iter().filter_map(|row| row.str_at("name")).find(|name| mcp::sanitize(name) == sanitized).map(str::to_string)
}

async fn connected(server: &str, ctx: &Ctx) -> bool {
    let until = tokio::time::Instant::now() + Duration::from_secs(30);
    while mcp::status_of(server).as_deref() == Some("pending") && tokio::time::Instant::now() < until && !ctx.cancel.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    mcp::status_of(server).as_deref() == Some("connected")
}

async fn mcp_call(ctx: Ctx, request: Request) -> HandlerResult {
    let Some(tool) = request.str_at("tool") else {
        return Err(ControlError::new("mcp_call: tool must be a string"));
    };
    let Some((sanitized, tool_part)) = tool.strip_prefix("mcp__").and_then(|rest| rest.split_once("__")).filter(|(server, tool)| !server.is_empty() && !tool.is_empty()) else {
        return Err(ControlError::new(format!("Not a fully-qualified MCP tool name: {}", shown(tool))));
    };
    let arguments = request.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let Some(server) = server_of(sanitized) else {
        return Err(ControlError::new(format!("MCP server not connected: {}", shown(sanitized))));
    };
    if !connected(&server, &ctx).await {
        if ctx.cancel.is_cancelled() {
            return Err(ControlError::new(format!("mcp_call cancelled by client: {}", shown(&server))));
        }
        return Err(ControlError::new(format!("MCP server not connected: {}", shown(&server))));
    }
    if mcp::policy_refusal(&server) == Some("managed-policy") {
        return Err(blocked(&server));
    }
    if mcp::disabled_for_project(&server) {
        return Err(disabled(&server, "calling"));
    }
    if mcp::server_config(&server).is_some_and(|config| config.transport_name() == "sdk") {
        return Err(ControlError::new(format!(
            "mcp_call does not support SDK MCP servers. SDK servers are caller-provided \u{2014} invoke {} directly.",
            shown(&server)
        )));
    }
    let own_name = mcp::server_tools(&server).iter().find(|detail| detail.full_name == tool).map_or_else(|| tool_part.to_string(), |detail| detail.name.clone());
    let call = mcp::call_server_tool(&server, &own_name, arguments);
    let outcome = tokio::select! {
        outcome = call => outcome,
        _ = ctx.cancel.cancelled() => return Err(ControlError::new(format!("mcp_call cancelled by client: {}", shown(&server)))),
    };
    let result = match outcome {
        None => return Err(ControlError::new(format!("MCP server not connected: {}", shown(&server)))),
        Some(Err(message)) => {
            let message: String = message.chars().take(2000).collect();
            return Err(ControlError::new(message));
        }
        Some(Ok(result)) => result,
    };
    if result.bool_at("isError") == Some(true) {
        let text = result.array_at("content")
            .map(|blocks| blocks.iter().filter_map(|block| block.str_at("text")).collect::<Vec<_>>().join("\n"))
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "MCP tool returned an error".to_string());
        return Err(ControlError::new(text));
    }
    let mut body = Map::new();
    for key in ["content", "structuredContent", "_meta"] {
        if let Some(value) = result.get(key) {
            body.insert(key.into(), value.clone());
        }
    }
    Ok(Reply::body(Value::Object(body)))
}

fn query_param(url: &str, key: &str) -> Option<String> {
    reqwest::Url::parse(url).ok()?.query_pairs().find(|(name, _)| name == key).map(|(_, value)| value.into_owned())
}

async fn mcp_authenticate(_ctx: Ctx, request: Request) -> HandlerResult {
    let name = request.str_at("serverName").unwrap_or_default();
    let config = gate(name, "authenticating")?;
    match config.transport_name().as_str() {
        "claudeai-proxy" => {
            let org = crate::oauth::load().and_then(|stored| stored.organization_uuid);
            let id = config.extra.str_at("id");
            let (Some(org), Some(id)) = (org, id) else {
                return Err(ControlError::new("Unable to build claude.ai connector auth URL (missing org or server id)"));
            };
            let origin = crate::runtime_env::var("CLAUDE_AI_ORIGIN").unwrap_or_else(|_| "https://claude.ai".to_string());
            let url = format!("{origin}/api/organizations/{org}/mcp/start-auth/{id}?product_surface={}", crate::transcript::entrypoint());
            return Ok(Reply::body(json!({ "authUrl": url, "requiresUserAction": true, "callbackExpected": false })));
        }
        "http" | "streamable-http" | "sse" => {}
        other => return Err(ControlError::new(format!("Server type \"{other}\" does not support OAuth authentication"))),
    }
    if mcp::status_of(name).as_deref() == Some("connected") {
        return Ok(Reply::body(json!({ "requiresUserAction": false, "callbackExpected": false })));
    }
    let flow = crate::mcp_oauth::start_flow(name, &config, true);
    let url = match crate::mcp_oauth::url_or_finish(&flow).await {
        Ok(url) => url,
        Err((message, _)) => return Err(ControlError::new(message)),
    };
    let server = name.to_string();
    let finished = flow.clone();
    tokio::spawn(async move {
        if finished.finished().await.is_ok() && mcp::policy_refusal(&server).is_none() && !mcp::disabled_for_project(&server) {
            let _ = mcp::reconnect_server(&server).await;
        }
    });
    let Some(url) = url else {
        return Ok(Reply::body(json!({ "requiresUserAction": false, "callbackExpected": false })));
    };
    let mut body = Map::new();
    body.insert("authUrl".into(), json!(url));
    body.insert("requiresUserAction".into(), json!(true));
    body.insert("callbackExpected".into(), json!(true));
    body.insert("redirectScheme".into(), json!("localhost"));
    if let Some(state) = query_param(&url, "state") {
        body.insert("state".into(), json!(state));
    }
    if let Some(port) = query_param(&url, "redirect_uri").and_then(|redirect| reqwest::Url::parse(&redirect).ok()).and_then(|redirect| redirect.port()) {
        body.insert("callbackPort".into(), json!(port));
    }
    Ok(Reply::body(Value::Object(body)))
}

async fn mcp_oauth_callback_url(_ctx: Ctx, request: Request) -> HandlerResult {
    let name = request.str_at("serverName").unwrap_or_default();
    let callback = request.str_at("callbackUrl").unwrap_or_default();
    let Some(submit) = crate::mcp_oauth::callback_submitter(name) else {
        return Err(ControlError::new(format!("No active OAuth flow for server: {}", shown(name))));
    };
    let carries_result = reqwest::Url::parse(callback).is_ok_and(|url| url.query_pairs().any(|(key, _)| key == "code" || key == "error"));
    if !carries_result {
        return Err(ControlError::new("Invalid callback URL: missing authorization code. Please paste the full redirect URL including the code parameter."));
    }
    let flow = crate::mcp_oauth::active_flow(name);
    if !submit(callback) {
        return Err(ControlError::new("Callback URL not accepted: it belongs to a different sign-in attempt (OAuth state mismatch) or carries no authorization code. The sign-in in progress is still waiting; submit the redirect URL from its own browser page."));
    }
    if let Some(flow) = flow {
        flow.finished().await.map_err(|(message, _)| ControlError::new(message))?;
    }
    Ok(Reply::ack())
}

async fn mcp_clear_auth(_ctx: Ctx, request: Request) -> HandlerResult {
    let name = request.str_at("serverName").unwrap_or_default();
    let config = mcp::server_config(name).ok_or_else(|| not_found(name))?;
    let transport = config.transport_name();
    if !matches!(transport.as_str(), "http" | "streamable-http" | "sse") {
        return Err(ControlError::new(format!("Cannot clear auth for server type \"{transport}\"")));
    }
    crate::mcp_oauth::revoke_server_tokens(name, &config).await;
    if mcp::policy_refusal(name).is_none() && !mcp::disabled_for_project(name) {
        let _ = mcp::reconnect_server(name).await;
    }
    Ok(Reply::body(json!({})))
}

#[derive(Clone)]
pub struct PermissionOverride {
    pub mode: String,
    pub ask_for_tools: Vec<String>,
}

static OVERRIDES: LazyLock<Mutex<BTreeMap<String, PermissionOverride>>> = LazyLock::new(Default::default);

pub fn permission_override(sanitized_server: &str) -> Option<PermissionOverride> {
    OVERRIDES.lock().get(sanitized_server).cloned()
}

const MODES: [&str; 6] = ["acceptEdits", "auto", "bypassPermissions", "default", "dontAsk", "plan"];
const ASK_SHAPE: &str = "set_mcp_permission_mode_override: askForTools must be a list of at most 32 {name} entries, each name 1 to 64 letters, digits, underscores or hyphens";

async fn set_mcp_permission_mode_override(_ctx: Ctx, request: Request) -> HandlerResult {
    let name = string_arg(&request, "serverName", "set_mcp_permission_mode_override")?;
    let mode = match request.get("mode") {
        Some(Value::Null) => None,
        Some(Value::String(mode)) if MODES.contains(&mode.as_str()) => Some(mode.clone()),
        _ => return Err(ControlError::new(format!("Cannot set permission mode: must be one of {}", MODES.join(", ")))),
    };
    if let Some(mode) = mode.as_deref().filter(|mode| !matches!(*mode, "default" | "auto")) {
        return Err(ControlError::new(format!(
            "Permission mode override over the control channel is tighten-only ('default', 'auto', or null); rejected '{mode}'"
        )));
    }
    let key = mcp::sanitize(name);
    let prefix = format!("mcp__{key}__");
    let mut ask_for_tools = Vec::new();
    match request.get("askForTools") {
        None | Some(Value::Null) => {}
        Some(Value::Array(entries)) if entries.len() <= 32 => {
            for entry in entries {
                let tool = entry.str_at("name").filter(|tool| {
                    (1..=64).contains(&tool.len()) && tool.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                });
                let Some(tool) = tool else { return Err(ControlError::new(ASK_SHAPE)) };
                let tool = tool.strip_prefix(&prefix).unwrap_or(tool);
                if !tool.is_empty() && !ask_for_tools.iter().any(|known: &String| known == tool) {
                    ask_for_tools.push(tool.to_string());
                }
            }
        }
        Some(_) => return Err(ControlError::new(ASK_SHAPE)),
    }
    let known = mcp::server_config(name).is_some();
    let had = OVERRIDES.lock().contains_key(&key);
    match mode {
        None => {
            OVERRIDES.lock().remove(&key);
        }
        Some(mode) => {
            let ask_for_tools = if mode == "default" { ask_for_tools } else { Vec::new() };
            OVERRIDES.lock().insert(key, PermissionOverride { mode, ask_for_tools });
        }
    }
    if known {
        return Ok(Reply::ack());
    }
    let shown_name = shown(name);
    let warning = if OVERRIDES.lock().contains_key(&mcp::sanitize(name)) {
        format!("MCP server '{shown_name}' is not yet known; override stored but will not apply until a server with that exact name connects.")
    } else if had {
        format!("MCP server '{shown_name}' is not known; its stored override was cleared.")
    } else {
        format!("MCP server '{shown_name}' is not known; no override was present to clear.")
    };
    Ok(Reply::body(json!({ "warning": warning })))
}

async fn channel_enable(_ctx: Ctx, request: Request) -> HandlerResult {
    let name = request.str_at("serverName").unwrap_or_default();
    if mcp::status_of(name).as_deref() != Some("connected") {
        return Err(ControlError::new(format!("server {} is not connected", shown(name))));
    }
    let config = mcp::server_config(name);
    if config.as_ref().is_none_or(|config| config.plugin_source.is_none()) {
        return Err(ControlError::new(format!(
            "server {} is not plugin-sourced; channel_enable requires a marketplace plugin",
            shown(name)
        )));
    }
    let declared = mcp::status_rows().iter().find(|row| row.str_at("name") == Some(name)).is_some_and(|row| row.pointer("/capabilities/experimental/claude~1channel").is_some());
    if !declared {
        return Err(ControlError::new("server did not declare claude/channel capability"));
    }
    Err(ControlError::new("channels feature is not currently available"))
}

async fn reload_connectors(ctx: Ctx, _request: Request) -> HandlerResult {
    let session = crate::startup_fetch::Session { print: true, claude_ai: ctx.rt.api.claude_ai_login(), api_key: ctx.rt.api.api_key() };
    if ctx.rt.bare || matches!(crate::startup_fetch::connectors_disabled(&session), Some("env var" | "setting" | "safe mode" | "third-party provider")) {
        return Err(ControlError::new("This session does not load claude.ai connectors."));
    }
    if !session.claude_ai {
        return Err(ControlError::new("The list of claude.ai connectors could not be read, so nothing changed."));
    }
    let list = crate::startup_fetch::claude_ai_connectors(&session).await;
    let session_id = crate::runtime_env::var("CLAUDE_SESSION_ID").unwrap_or_default();
    mcp::remount_claudeai_connectors(list, &session_id).await;
    Ok(Reply::ack())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(server: &str, version: &str, tools: bool) {
        let mut entry = json!({ "initializeResult": { "protocolVersion": version, "capabilities": {}, "serverInfo": { "name": "m", "version": "1" } } });
        if tools {
            entry["toolsListResult"] = json!({ "tools": [] });
        }
        let report = register_manifests(Some(&json!({ server: entry })), &[server.to_string()]);
        assert_eq!(report.taken, [(server.to_string(), false)]);
    }

    fn initialize(version: &str, capabilities: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": version, "capabilities": capabilities } })
    }

    #[test]
    fn a_manifest_answers_the_handshake_and_the_first_listing_only() {
        manifest("manifest_replay", "2025-11-25", true);
        let reply = manifest_answer("manifest_replay", &initialize("2025-11-25", json!({}))).unwrap().unwrap();
        assert_eq!(reply["id"], json!(0));
        assert_eq!(reply["result"]["serverInfo"]["name"], json!("m"));
        assert_eq!(manifest_answer("manifest_replay", &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })), Some(None));
        let listing = manifest_answer("manifest_replay", &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).unwrap().unwrap();
        assert_eq!(listing["result"], json!({ "tools": [] }));
        assert!(manifest_answer("manifest_replay", &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).is_none());
    }

    #[test]
    fn a_handshake_the_manifest_did_not_capture_goes_to_the_host() {
        manifest("manifest_version", "2025-11-25", true);
        assert!(manifest_answer("manifest_version", &initialize("2025-03-26", json!({}))).is_none());
        assert!(manifest_answer("manifest_version", &initialize("2025-11-25", json!({}))).is_none());
        manifest("manifest_caps", "2025-11-25", false);
        assert!(manifest_answer("manifest_caps", &initialize("2025-11-25", json!({ "roots": {} }))).is_none());
    }

    #[test]
    fn a_malformed_manifest_entry_is_reported_and_not_taken() {
        let report = register_manifests(
            Some(&json!({ "a": { "toolsListResult": {} }, "b": { "initializeResult": {}, "toolsListResult": 1 }, "c": { "initializeResult": {}, "replacesTools": true } })),
            &["a".into(), "b".into(), "c".into()],
        );
        assert_eq!(report.malformed_servers, ["a", "b"]);
        assert_eq!(report.taken, [("c".to_string(), true)]);
        assert!(register_manifests(Some(&json!([])), &["a".into()]).malformed_field);
    }
}
