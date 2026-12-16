use crate::util::ValueExt;
use std::collections::BTreeMap;
use std::sync::LazyLock;

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::{RpcError, SharedClient};
use crate::api::ToolDef;

pub const LIST: &str = "ListMcpResourcesTool";
pub const READ: &str = "ReadMcpResourceTool";
pub const READ_DIR: &str = "ReadMcpResourceDirTool";
const TOOLS: [&str; 3] = [LIST, READ, READ_DIR];

pub const DIRECTORY_MIME: &str = "inode/directory";

const LIST_PROMPT: &str = "\nList available resources from configured MCP servers.\nEach returned resource will include all standard MCP resource fields plus a 'server' field \nindicating which server the resource belongs to.\n\nParameters:\n- server (optional): The name of a specific MCP server to get resources from. If not provided,\n  resources from all servers will be returned.\n";
const READ_PROMPT: &str = "\nReads a specific resource from an MCP server, identified by server name and resource URI.\n\nParameters:\n- server (required): The name of the MCP server from which to read the resource\n- uri (required): The URI of the resource to read\n";
const READ_DIR_PROMPT: &str = "\nList the direct children of a directory resource on an MCP server (`resources/directory/read`).\n\nParameters:\n- server (required): The name of the MCP server to read from\n- uri (required): The URI of the directory resource\n\nThe listing is not recursive. Each entry carries its own `uri`; subdirectories appear with mimeType \"inode/directory\" \u{2014} call this tool again on a subdirectory's `uri` to descend.\n\nOnly usable against a server that has declared support for directory listing; other servers return an error.\n";

const MAX_PAGES: usize = 20;
const RETRY_DELAYS_MS: [u64; 3] = [250, 500, 1000];

#[derive(Default)]
struct Server {
    generation: u64,
    capabilities: Value,
    listing: Option<Vec<Value>>,
}

static SERVERS: LazyLock<parking_lot::Mutex<BTreeMap<String, Server>>> = LazyLock::new(Default::default);

pub fn is_tool(name: &str) -> bool {
    TOOLS.contains(&name)
}

pub(super) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

fn declares_resources(capabilities: &Value) -> bool {
    truthy(capabilities.get("resources"))
}

fn declares_directory_read(capabilities: &Value) -> bool {
    capabilities
        .pointer("/extensions/io.modelcontextprotocol~1skills/directoryRead")
        .and_then(Value::as_bool)
        == Some(true)
}

pub(super) fn capabilities(server: &str) -> Option<Value> {
    SERVERS.lock().get(server).map(|entry| entry.capabilities.clone())
}

pub fn usable(server: &str) -> bool {
    matches!(super::status_of(server).as_deref(), Some("connected" | "cached"))
}

pub fn connected_with_resources(server: &str) -> bool {
    usable(server) && capabilities(server).is_some_and(|caps| declares_resources(&caps))
}

pub fn directory_reads(server: &str) -> bool {
    capabilities(server).is_some_and(|caps| declares_directory_read(&caps))
}

pub fn cached_listing(server: &str) -> Vec<Value> {
    SERVERS.lock().get(server).and_then(|entry| entry.listing.clone()).unwrap_or_default()
}

pub fn all_cached() -> Vec<Value> {
    let order: Vec<String> = super::server_order().lock().unwrap_or_else(|error| error.into_inner())
        .iter().map(|(name, _)| name.clone()).collect();
    let servers = SERVERS.lock();
    order.iter()
        .filter(|name| usable(name))
        .filter_map(|name| servers.get(name).and_then(|entry| entry.listing.clone()))
        .flatten()
        .collect()
}

pub fn invalidate(server: &str) {
    if let Some(entry) = SERVERS.lock().get_mut(server) {
        entry.listing = None;
    }
}

pub(super) fn apply(server: &str, generation: u64, rows: impl FnOnce() -> Vec<Value>) -> bool {
    let _publication = super::DISCOVERY_PUBLICATION.lock().unwrap_or_else(|error| error.into_inner());
    if !super::generation_is_current(server, generation) {
        return false;
    }
    let mut servers = SERVERS.lock();
    let Some(entry) = servers.get_mut(server).filter(|entry| entry.generation == generation) else { return false };
    entry.listing = Some(rows());
    true
}

pub(super) fn forget(server: &str) {
    SERVERS.lock().remove(server);
    super::discovery_cache::forget_templates(server);
}

pub(super) async fn list_at_connect(
    server: &str,
    shared: &SharedClient,
    generation: u64,
    capabilities: Option<&Value>,
) -> Option<Result<Vec<Value>>> {
    let declares = capabilities.is_some_and(declares_resources);
    if !declares {
        return None;
    }
    Some(match walk_list(server, shared, generation, "resources/list", "resources", normalize).await {
        Err(error) if method_not_found(&error) => Ok(Vec::new()),
        listing => listing,
    })
}

pub(super) fn publish_locked(server: &str, generation: u64, capabilities: Option<Value>, listing: Option<Vec<Value>>) -> Vec<ToolDef> {
    let declares = listing.is_some();
    SERVERS.lock().insert(server.to_string(), Server {
        generation,
        capabilities: capabilities.unwrap_or(Value::Null),
        listing,
    });
    if !declares {
        return Vec::new();
    }
    let fresh = !super::tool_map().lock().unwrap().contains_key(LIST);
    register_tools(server, generation);
    super::context_schema_changed();
    if !fresh || !crate::tools::inline_deferred() {
        return Vec::new();
    }
    defs().into_iter()
        .filter(|def| !super::tool_denied(&def.name))
        .map(|mut def| {
            def.defer_loading = false;
            def
        })
        .collect()
}

pub fn defs() -> Vec<ToolDef> {
    let schema = |properties: Value, required: &[&str]| {
        let mut schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": properties,
        });
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        schema["additionalProperties"] = json!(false);
        schema
    };
    vec![
        ToolDef {
            name: LIST.into(),
            description: LIST_PROMPT.into(),
            input_schema: schema(json!({
                "server": {"description": "Optional server name to filter resources by", "type": "string"},
            }), &[]),
            defer_loading: true,
        },
        ToolDef {
            name: READ.into(),
            description: READ_PROMPT.into(),
            input_schema: schema(json!({
                "server": {"description": "The MCP server name", "type": "string"},
                "uri": {"description": "The resource URI to read", "type": "string"},
            }), &["server", "uri"]),
            defer_loading: true,
        },
        ToolDef {
            name: READ_DIR.into(),
            description: READ_DIR_PROMPT.into(),
            input_schema: schema(json!({
                "server": {"description": "The MCP server name", "type": "string"},
                "uri": {"description": "The directory resource URI to list", "type": "string"},
            }), &["server", "uri"]),
            defer_loading: true,
        },
    ]
}

fn search_hint(name: &str) -> &'static str {
    match name {
        LIST => "list resources from connected MCP servers",
        READ => "read a specific MCP resource by URI",
        _ => "list the children of an MCP directory resource",
    }
}

fn register_tools(server: &str, generation: u64) {
    let inline = crate::tools::inline_deferred();
    for mut def in defs() {
        let name = def.name.clone();
        def.defer_loading = !inline;
        super::registration_generations().lock().insert(name.clone(), generation);
        super::tool_map().lock().unwrap().insert(name.clone(), (server.to_string(), name.clone()));
        let mut always = super::always_load().lock().unwrap();
        if inline {
            always.insert(name.clone());
        } else {
            always.remove(&name);
        }
        drop(always);
        let mut search = super::search_registry().lock().unwrap();
        search.retain(|(entry, _, _)| entry != &name);
        search.push((name.clone(), def.description.clone(), search_hint(&name).to_string()));
        drop(search);
        let mut order = super::tool_order().lock().unwrap();
        if !order.contains(&name) {
            order.push(name.clone());
        }
        drop(order);
        super::def_registry().lock().unwrap().insert(name, def);
    }
}

async fn walk(server: &str, shared: &SharedClient, generation: u64) -> Vec<Value> {
    walk_list(server, shared, generation, "resources/list", "resources", normalize).await.unwrap_or_default()
}

pub(super) async fn walk_list(
    server: &str,
    shared: &SharedClient,
    generation: u64,
    method: &str,
    key: &str,
    parse: fn(&Value, &str) -> Result<Value>,
) -> Result<Vec<Value>> {
    let mut attempt = 0;
    loop {
        match walk_once(server, shared, generation, method, key, parse).await {
            Ok(rows) => return Ok(rows),
            Err(error) => {
                let Some(delay) = RETRY_DELAYS_MS.get(attempt).filter(|_| retryable(&error)) else {
                    return Err(error);
                };
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(*delay)).await;
            }
        }
    }
}

pub(super) fn method_not_found(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RpcError>().is_some_and(|rpc| rpc.code == Some(-32601))
}

async fn walk_once(
    server: &str,
    shared: &SharedClient,
    generation: u64,
    method: &str,
    key: &str,
    parse: fn(&Value, &str) -> Result<Value>,
) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    let mut cursor: Option<String> = None;
    let mut sent = std::collections::HashSet::new();
    for _ in 0..MAX_PAGES {
        let params = cursor.as_ref().map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }));
        let Some(result) = super::session_call(server, shared, method, generation, params, None, false).await? else {
            return Ok(Vec::new());
        };
        let Some(page) = result.get(key).and_then(Value::as_array) else {
            anyhow::bail!("{method} returned no {key} array");
        };
        for row in page {
            rows.push(parse(row, server)?);
        }
        if let Some(previous) = cursor.take() {
            sent.insert(previous);
        }
        cursor = match result.get("nextCursor") {
            None | Some(Value::Null) => None,
            Some(Value::String(next)) => Some(next.clone()),
            Some(_) => anyhow::bail!("{method} returned a non-string nextCursor"),
        };
        match &cursor {
            None => return Ok(rows),
            Some(next) if sent.contains(next) => return Ok(rows),
            Some(_) => {}
        }
    }
    Ok(rows)
}

fn normalize(resource: &Value, server: &str) -> Result<Value> {
    let object = resource.as_object().ok_or_else(|| anyhow::anyhow!("resource is not an object"))?;
    let string = |key: &str, required: bool| -> Result<Option<Value>> {
        match object.get(key) {
            Some(Value::String(text)) => Ok(Some(Value::String(text.clone()))),
            None if !required => Ok(None),
            _ => anyhow::bail!("resource {key} is not a string"),
        }
    };
    let mut out = Map::new();
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(value) = value {
            out.insert(key.to_string(), value);
        }
    };
    put("name", string("name", true)?);
    put("title", string("title", false)?);
    put("icons", match object.get("icons") {
        None => None,
        Some(Value::Array(icons)) => Some(Value::Array(icons.iter().map(icon).collect::<Result<_>>()?)),
        Some(_) => anyhow::bail!("resource icons is not an array"),
    });
    put("uri", string("uri", true)?);
    put("description", string("description", false)?);
    put("mimeType", string("mimeType", false)?);
    put("size", match object.get("size") {
        None => None,
        Some(Value::Number(size)) => Some(Value::Number(size.clone())),
        Some(_) => anyhow::bail!("resource size is not a number"),
    });
    put("annotations", match object.get("annotations") {
        None => None,
        Some(annotations) => Some(normalize_annotations(annotations)?),
    });
    put("_meta", match object.get("_meta") {
        None => None,
        Some(meta @ Value::Object(_)) => Some(meta.clone()),
        Some(_) => anyhow::bail!("resource _meta is not an object"),
    });
    out.insert("server".into(), Value::String(server.to_string()));
    Ok(Value::Object(out))
}

pub(super) fn icon(value: &Value) -> Result<Value> {
    let object = value.as_object().ok_or_else(|| anyhow::anyhow!("icon is not an object"))?;
    let mut out = Map::new();
    let Some(Value::String(src)) = object.get("src") else { anyhow::bail!("icon src is not a string") };
    out.insert("src".into(), Value::String(src.clone()));
    match object.get("mimeType") {
        None => {}
        Some(Value::String(mime)) => { out.insert("mimeType".into(), Value::String(mime.clone())); }
        Some(_) => anyhow::bail!("icon mimeType is not a string"),
    }
    match object.get("sizes") {
        None => {}
        Some(Value::Array(sizes)) if sizes.iter().all(Value::is_string) => { out.insert("sizes".into(), Value::Array(sizes.clone())); }
        Some(_) => anyhow::bail!("icon sizes is not a string array"),
    }
    match object.get("theme") {
        None => {}
        Some(Value::String(theme)) if matches!(theme.as_str(), "light" | "dark") => { out.insert("theme".into(), Value::String(theme.clone())); }
        Some(_) => anyhow::bail!("icon theme is not light or dark"),
    }
    Ok(Value::Object(out))
}

pub(super) fn normalize_annotations(value: &Value) -> Result<Value> {
    let object = value.as_object().ok_or_else(|| anyhow::anyhow!("annotations is not an object"))?;
    let mut out = Map::new();
    match object.get("audience") {
        None => {}
        Some(Value::Array(roles)) if roles.iter().all(|role| matches!(role.as_str(), Some("user" | "assistant"))) => {
            out.insert("audience".into(), Value::Array(roles.clone()));
        }
        Some(_) => anyhow::bail!("annotations audience is invalid"),
    }
    match object.get("priority") {
        None => {}
        Some(Value::Number(priority)) if priority.as_f64().is_some_and(|p| (0.0..=1.0).contains(&p)) => {
            out.insert("priority".into(), Value::Number(priority.clone()));
        }
        Some(_) => anyhow::bail!("annotations priority is invalid"),
    }
    match object.get("lastModified") {
        None => {}
        Some(Value::String(stamp)) => { out.insert("lastModified".into(), Value::String(stamp.clone())); }
        Some(_) => anyhow::bail!("annotations lastModified is not a string"),
    }
    Ok(Value::Object(out))
}

fn retryable(error: &anyhow::Error) -> bool {
    if let Some(rpc) = error.downcast_ref::<RpcError>() {
        return !matches!(rpc.code, Some(-32001 | -32601 | -32600 | -32602));
    }
    if error.downcast_ref::<super::NeedsAuth>().is_some()
        || error.downcast_ref::<super::ConfiguredAuthorizationRejected>().is_some()
        || super::is_provider_error(error)
    {
        return false;
    }
    if let Some(http) = error.downcast_ref::<super::HttpError>() {
        return !http.status.is_client_error();
    }
    true
}

pub(super) async fn session(server: &str) -> Option<(SharedClient, u64)> {
    let shared = super::clients().lock().await.get(server).cloned()?;
    let generation = super::lifecycle_state(server).borrow().generation;
    Some((shared, generation))
}

pub async fn listing(server: &str) -> Vec<Value> {
    let generation = {
        let servers = SERVERS.lock();
        let Some(entry) = servers.get(server) else { return Vec::new() };
        if !super::generation_is_current(server, entry.generation) { return Vec::new(); }
        if let Some(rows) = &entry.listing {
            return rows.clone();
        }
        entry.generation
    };
    let Some((shared, current)) = session(server).await else { return Vec::new() };
    if current != generation { return Vec::new(); }
    let rows = walk(server, &shared, generation).await;
    if apply(server, generation, || rows.clone()) { rows } else { Vec::new() }
}

pub enum ReadFailure {
    MethodNotFound,
    NotFound(i64),
    Other(String),
}

pub async fn read(server: &str, uri: &str) -> Result<Value, ReadFailure> {
    let Some((shared, generation)) = session(server).await else {
        return Err(ReadFailure::Other("Connection closed".to_string()));
    };
    match super::session_call(server, &shared, "resources/read", generation, json!({ "uri": uri }), None, false).await {
        Ok(Some(result)) => Ok(result),
        Ok(None) => Err(ReadFailure::Other("Connection closed".to_string())),
        Err(error) => Err(match error.downcast_ref::<RpcError>() {
            Some(RpcError { code: Some(-32601), .. }) => ReadFailure::MethodNotFound,
            Some(RpcError { code: Some(code @ (-32002 | -32602)), .. }) => ReadFailure::NotFound(*code),
            Some(RpcError { code: Some(code), message, .. }) => ReadFailure::Other(format!("MCP error {code}: {message}")),
            Some(RpcError { code: None, message, .. }) => ReadFailure::Other(message.clone()),
            None if error.downcast_ref::<super::SessionSuperseded>().is_some() => ReadFailure::Other("Connection closed".to_string()),
            None => ReadFailure::Other(error.to_string()),
        }),
    }
}

pub fn is_app_ui(resource: &Value) -> bool {
    let uri = resource.str_at("uri").unwrap_or("");
    if uri.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("ui://")) {
        return true;
    }
    let Some(mime) = resource.str_at("mimeType") else {
        return false;
    };
    if mime.len() > 1024 {
        return false;
    }
    let mut parts = mime.split(';');
    let essence = parts.next().unwrap_or("").trim_start_matches([' ', '\t']);
    let Some((kind, subtype)) = essence.split_once('/') else {
        return false;
    };
    let token = |text: &str| !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+.^_`|~-".contains(c));
    let subtype = subtype.trim_end();
    if !token(kind) || !token(subtype) || !kind.eq_ignore_ascii_case("text") || !subtype.eq_ignore_ascii_case("html") {
        return false;
    }
    parts.any(|parameter| {
        let Some((name, value)) = parameter.split_once('=') else { return false };
        let value = value.trim();
        let value = value.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).map_or_else(
            || value.to_string(),
            |quoted| quoted.replace("\\\"", "\"").replace("\\\\", "\\"),
        );
        name.trim().eq_ignore_ascii_case("profile") && value.eq_ignore_ascii_case("mcp-app")
    })
}

pub fn server_names() -> Vec<String> {
    super::server_order().lock().unwrap_or_else(|error| error.into_inner())
        .iter().map(|(name, _)| name.clone()).collect()
}

pub fn matching(names: &[String], wanted: &str) -> Vec<String> {
    let exact: Vec<String> = names.iter().filter(|name| name.as_str() == wanted).cloned().collect();
    if !exact.is_empty() {
        return exact;
    }
    let normalized = super::sanitize(wanted);
    names.iter().filter(|name| super::sanitize(name) == normalized).cloned().collect()
}

pub fn has_any_resources() -> bool {
    SERVERS.lock().values().any(|entry| declares_resources(&entry.capabilities))
}
