use base64::Engine;
use serde_json::{json, Map, Value};

use super::{Runtime, ToolOutput};
use crate::mcp::resources::{self, ReadFailure, LIST, READ, READ_DIR};

pub(crate) const PERSIST_LIMIT: usize = 104_857_600;

pub async fn execute(rt: &Runtime, name: &str, input: &Value) -> ToolOutput {
    match name {
        LIST => list(input).await,
        READ => read(rt, input).await,
        _ => read_dir(input),
    }
}

pub fn display_name(name: &str) -> Option<&'static str> {
    match name {
        LIST => Some("listMcpResources"),
        READ => Some("readMcpResource"),
        READ_DIR => Some("readMcpResourceDir"),
        _ => None,
    }
}

pub fn use_message(name: &str, input: &Value) -> Option<String> {
    let text = |key: &str| input.get(key).and_then(Value::as_str).filter(|value| !value.is_empty());
    match name {
        LIST => Some(match text("server") {
            Some(server) => format!("List MCP resources from server \"{server}\""),
            None => "List all MCP resources".to_string(),
        }),
        READ => Some(match (text("uri"), text("server")) {
            (Some(uri), Some(server)) => format!("Read resource \"{uri}\" from server \"{server}\""),
            _ => String::new(),
        }),
        READ_DIR => Some(match (text("uri"), text("server")) {
            (Some(uri), Some(server)) => format!("List directory resource \"{uri}\" from server \"{server}\""),
            _ => String::new(),
        }),
        _ => None,
    }
}

fn not_found(wanted: &str, names: &[String]) -> String {
    format!("Server \"{wanted}\" not found. Available servers: {}", names.join(", "))
}

fn resource_server(wanted: &str) -> Result<String, String> {
    let names = resources::server_names();
    let Some(name) = resources::matching(&names, wanted).into_iter().next() else {
        return Err(not_found(wanted, &names));
    };
    if !resources::usable(&name) {
        return Err(format!("Server \"{name}\" is not connected"));
    }
    if !resources::connected_with_resources(&name) {
        return Err(format!("Server \"{name}\" does not support resources"));
    }
    Ok(name)
}

async fn list(input: &Value) -> ToolOutput {
    let names = resources::server_names();
    let chosen = match input.get("server").and_then(Value::as_str).filter(|server| !server.is_empty()) {
        Some(wanted) => {
            let found = resources::matching(&names, wanted);
            if found.is_empty() {
                return ToolOutput::err(not_found(wanted, &names));
            }
            found
        }
        None => names,
    };
    let mut rows = Vec::new();
    for name in &chosen {
        if !resources::connected_with_resources(name) {
            continue;
        }
        if crate::mcp::discovery_cache::ensure_connected(name, "MCP resource listing").await.is_err() {
            continue;
        }
        rows.extend(resources::listing(name).await.into_iter().filter(|row| !resources::is_app_ui(row)));
    }
    let content = if rows.is_empty() {
        "No resources found. MCP servers may still provide tools even if they have no resources.".to_string()
    } else {
        serde_json::to_string(&rows).unwrap_or_default()
    };
    let mut output = ToolOutput::ok(content);
    output.result = Some(Value::Array(rows));
    output
}

fn reported(data: Value) -> ToolOutput {
    let text = data.get("error").and_then(Value::as_str).unwrap_or_default().to_string();
    let mut output = ToolOutput::ok(text);
    output.result = Some(data);
    output
}

async fn read(rt: &Runtime, input: &Value) -> ToolOutput {
    let wanted = input.get("server").and_then(Value::as_str).unwrap_or_default();
    let uri = input.get("uri").and_then(Value::as_str).unwrap_or_default();
    let server = match resource_server(wanted) {
        Ok(server) => server,
        Err(message) => return ToolOutput::err(message),
    };
    crate::mcp::count_plugin_use(&server);
    if let Err(message) = crate::mcp::discovery_cache::ensure_connected(&server, "MCP resource read").await {
        return ToolOutput::err(message);
    }
    let result = match resources::read(&server, uri).await {
        Ok(result) => result,
        Err(ReadFailure::MethodNotFound) => {
            return reported(json!({
                "contents": [],
                "error": format!("Server \"{server}\" advertises resource support but does not implement resource reads."),
            }));
        }
        Err(ReadFailure::NotFound(_)) => {
            resources::invalidate(&server);
            let directory = if resources::directory_reads(&server) {
                format!(" If the URI is a directory resource, use {READ_DIR} instead.")
            } else {
                String::new()
            };
            return reported(json!({
                "contents": [],
                "error": format!("Resource not found: {uri} \u{2014} it may have been deleted or the URI is stale. Re-run {LIST} to refresh.{directory}"),
            }));
        }
        Err(ReadFailure::Other(message)) => return ToolOutput::err(message),
    };
    let items = result.get("contents").and_then(Value::as_array).cloned().unwrap_or_default();
    let contents: Vec<Value> = items.iter().enumerate().map(|(index, item)| content_row(rt, &server, index, item)).collect();
    let data = json!({ "contents": contents });
    let mut output = ToolOutput::ok(serde_json::to_string(&data).unwrap_or_default());
    output.result = Some(data);
    output
}

fn content_row(rt: &Runtime, server: &str, index: usize, item: &Value) -> Value {
    let mut row = Map::new();
    if let Some(uri) = item.get("uri") {
        row.insert("uri".into(), uri.clone());
    }
    if let Some(mime) = item.get("mimeType") {
        row.insert("mimeType".into(), mime.clone());
    }
    if let Some(text) = item.get("text") {
        row.insert("text".into(), text.clone());
        return Value::Object(row);
    }
    let Some(blob) = item.get("blob").and_then(Value::as_str) else {
        return Value::Object(row);
    };
    let mime = item.get("mimeType").and_then(Value::as_str);
    let uri = item.get("uri").and_then(Value::as_str).unwrap_or_default();
    match save_blob(rt, &decode_base64(blob), mime, index) {
        Ok((path, size)) => {
            let shown = mime.filter(|mime| !mime.is_empty()).unwrap_or("unknown type");
            row.insert("blobSavedTo".into(), Value::String(path.clone()));
            row.insert("text".into(), Value::String(format!(
                "[Resource from {server} at {uri}] Binary content ({shown}, {}) saved to {path}",
                super::files::human_bytes(size as u64),
            )));
        }
        Err(error) => {
            row.insert("text".into(), Value::String(format!("Binary content could not be saved to disk: {error}")));
        }
    }
    Value::Object(row)
}

pub(crate) fn decode_base64(blob: &str) -> Vec<u8> {
    let mut clean: String = blob.chars()
        .filter_map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '+' | '/' => Some(c),
            '-' => Some('+'),
            '_' => Some('/'),
            _ => None,
        })
        .collect();
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    engine.decode(clean).unwrap_or_default()
}

pub(crate) fn extension(mime: Option<&str>) -> &'static str {
    let Some(mime) = mime.filter(|mime| !mime.is_empty()) else {
        return "bin";
    };
    match mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "application/pdf" => "pdf",
        "application/json" => "json",
        "text/csv" => "csv",
        "text/plain" => "txt",
        "text/html" => "html",
        "text/markdown" => "md",
        "application/zip" => "zip",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "application/msword" => "doc",
        "application/vnd.ms-excel" => "xls",
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        "audio/ogg" => "ogg",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "text/css" => "css",
        "text/javascript" | "application/javascript" => "js",
        "application/xml" | "text/xml" => "xml",
        "application/manifest+json" => "webmanifest",
        "font/woff2" | "application/font-woff2" => "woff2",
        "font/woff" | "application/font-woff" => "woff",
        "font/ttf" => "ttf",
        "font/otf" => "otf",
        "application/wasm" => "wasm",
        _ => "bin",
    }
}

fn save_blob(rt: &Runtime, bytes: &[u8], mime: Option<&str>, index: usize) -> Result<(String, usize), String> {
    if bytes.len() > PERSIST_LIMIT {
        return Err(format!("content is {} bytes, over the {PERSIST_LIMIT} byte persist limit", bytes.len()));
    }
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let mut random = u128::from_le_bytes(*uuid::Uuid::new_v4().as_bytes());
    let suffix: String = (0..6)
        .map(|_| {
            let digit = (random % 36) as u32;
            random /= 36;
            std::char::from_digit(digit, 36).unwrap_or('0')
        })
        .collect();
    let dir = super::persist::results_dir(rt, &rt.owner_session_id);
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let path = dir.join(format!("mcp-resource-{millis}-{index}-{suffix}.{}", extension(mime)));
    std::fs::write(&path, bytes).map_err(|error| error.to_string())?;
    Ok((path.display().to_string(), bytes.len()))
}

fn read_dir(input: &Value) -> ToolOutput {
    let wanted = input.get("server").and_then(Value::as_str).unwrap_or_default();
    if let Err(message) = resource_server(wanted) {
        return ToolOutput::err(message);
    }
    reported(json!({
        "resources": [],
        "error": "Directory listing is not enabled in this build.",
    }))
}
