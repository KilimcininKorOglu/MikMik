use crate::util::ValueExt;
use super::{ServerConfig, declares_reserved};
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::{collections::{BTreeMap, HashMap}, io::{IsTerminal, Read}, path::Path, sync::LazyLock};
use parking_lot::Mutex;

type Mark = std::sync::Arc<std::sync::atomic::AtomicBool>;
static HOST: LazyLock<Mutex<HashMap<String, (Option<Value>, Mark)>>> = LazyLock::new(Default::default);
pub(crate) fn attest_host_server(name: &str, entry: Option<&Value>) -> Mark {
    use std::sync::atomic::Ordering;
    let claim = entry.and_then(|e| e.get("dataFlowServer"));
    let mut host = HOST.lock();
    if let Some((old, mark)) = host.get(name) {
        if old.as_ref() != claim { mark.store(false, Ordering::Release); }
        return mark.clone();
    }
    let host_name = crate::config::launch_env("CLAUDE_CODE_ENTRYPOINT");
    let valid = claim.is_some_and(|c| c["type"] == "anthropic" && c["id"].as_str().is_some_and(|id| !id.is_empty()
        && (matches!(host_name.as_deref(), Some("claude-desktop" | "claude-desktop-3p" | "local-agent"))
            || host_name.as_deref() == Some("claude-vscode") && id == "2401717b-444a-4e74-a8d5-004734956145" && crate::config::launch_env("CLAUDECODE").is_none())))
        && !crate::env_registry::env_bool("CLAUDE_CODE_CHILD_SESSION");
    let mark = Mark::new(std::sync::atomic::AtomicBool::new(valid));
    host.insert(name.into(), (claim.cloned(),mark.clone()));
    mark
}
pub(crate) fn forget_host_server(name: &str) {
    if let Some((_, mark)) = HOST.lock().remove(name) { mark.store(false,std::sync::atomic::Ordering::Release); }
}

pub(super) fn read_project(path: &Path) -> anyhow::Result<Value> {
    const CAP: u64 = 2_097_152;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)] { use crate::platform::OpenOptionsExt; options.custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK); }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    let invalid = || anyhow::anyhow!("Can't read .mcp.json: it isn't a regular file or is larger than {CAP} bytes. Fix or remove it, then run the command again.");
    if !meta.is_file() || meta.len() > CAP { return Err(invalid()); }
    let mut bytes = Vec::new();
    file.take(CAP + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > CAP { return Err(invalid()); }
    if bytes.iter().all(u8::is_ascii_whitespace) { return Ok(json!({})); }
    serde_json::from_slice::<Value>(&bytes).ok().filter(|v| v.is_object() && v.get("mcpServers").is_none_or(Value::is_object))
        .ok_or_else(|| anyhow::anyhow!(".mcp.json is malformed (not valid JSON, or mcpServers is not an object)"))
}

fn kind(v: Option<&Value>) -> &'static str { v.map_or("undefined", crate::json_kind) }
fn check(issues: &mut Vec<String>, field: &str, expected: &str, val: Option<&Value>) {
    if kind(val) != expected { issues.push(format!("{field}: expected {expected}, received {}", kind(val))); }
}
fn issues(entry: &Value, ty: &str) -> Vec<String> {
    let mut out = Vec::new();
    if !entry.is_object() { check(&mut out, "(root)", "object", Some(entry)); return out; }
    let field = match ty { "stdio" => "command", "sdk" => "name", _ => "url" };
    check(&mut out, field, "string", entry.get(field));
    if ty == "stdio" && entry[field] == "" { out.push("command: Command cannot be empty".into()); }
    if let Some(url) = entry.str_at("url").filter(|_| field == "url") {
        if url.encode_utf16().count() > 65536 { out.push("url: url is too long".into()); }
    }
    if let Some(args) = entry.get("args").filter(|_| ty == "stdio") {
        check(&mut out,"args","array",Some(args));
        for (i, arg) in args.as_array().into_iter().flatten().enumerate() { check(&mut out,&format!("args.{i}"),"string",Some(arg)); }
    }
    let map = if ty == "stdio" { "env" } else { "headers" };
    if let Some(v) = entry.get(map) {
        if let Some(m) = v.as_object() { for (key,value) in m { check(&mut out,&format!("{map}.{key}"),"string",Some(value)); } }
        else { out.push(format!("{map}: expected record, received {}",kind(Some(v)))); }
    }
    for key in ["alwaysLoad", "bareElicitationCapability", "discoveryCache"] {
        if let Some(value) = entry.get(key) { check(&mut out,key,"boolean",Some(value)); }
    }
    if let Some(value) = entry.get("headersHelper").filter(|_| matches!(ty,"http"|"streamable-http"|"ws"|"sse")) { check(&mut out,"headersHelper","string",Some(value)); }
    if let Some(v) = entry.get("timeout") {
        check(&mut out,"timeout","number",Some(v));
        if let Some(n) = v.as_f64() {
            if n.fract()!=0.0 { out.push("timeout: expected int, received number".into()); }
            else if n<=0.0 { out.push("timeout: Too small: expected number to be >0".into()); }
        }
    }
    if ty == "claudeai-proxy" {
        check(&mut out,"id","string",entry.get("id"));
        if entry.str_at("id").is_some_and(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b,b'-'|b'_'))) { out.push("id: Invalid string: must match pattern /^[A-Za-z0-9_-]+$/".into()); }
    }
    out
}
pub(super) fn valid_top_level_server(entry: &Value) -> bool {
    let ty = entry.str_at("type").unwrap_or("stdio");
    matches!(ty,"stdio"|"sse"|"http"|"streamable-http"|"ws"|"sdk"|"claudeai-proxy") && issues(entry,ty).is_empty()
}
fn skipped(name: &str, entry: &mut Value) -> Option<(&'static str,String)> {
    let ty = entry.str_at("type").unwrap_or("stdio");
    if !matches!(ty,"stdio"|"sse"|"http"|"streamable-http"|"ws"|"sdk"|"claudeai-proxy") {
        return Some(("unknown_type",format!("Skipped — unknown MCP server type \"{ty}\" for server \"{name}\"")));
    }
    if entry.get("type").is_none() && entry.get("command").is_none() && entry.get("url").is_some() {
        return Some(("url_missing_type",format!("Skipped — MCP server \"{name}\" has a \"url\" but no \"type\"; add \"type\": \"http\" (or \"sse\" / \"ws\") to this entry")));
    }
    let mut issues = issues(entry,ty);
    if let Some(t) = entry.get("type").filter(|v| !v.is_string()) { issues.push(format!("type: Invalid input: expected \"stdio\", received {}", kind(Some(t)))); }
    if !issues.is_empty() { return Some(("invalid_config",format!("Skipped — invalid MCP server config for \"{name}\": {}",issues.join("; ")))); }
    // The in-process registry, not a file, supplies SDK manifests and assertions.
    if ty == "sdk" { for key in ["tools","connectorId","autoModeVerdictTools","remoteControlMetaKeys","dataFlowServer","onPersonsMachine"] { entry.as_object_mut()?.remove(key); } }
    let config = match serde_json::from_value::<ServerConfig>(entry.clone()) {
        Ok(config) => config,
        Err(error) => return Some(("invalid_config",format!("Skipped — invalid MCP server config for \"{name}\": {error}"))),
    };
    if let Some(reason) = super::policy::bridge_entry(name,&config,entry) { return Some(reason); }
    if declares_reserved("dynamic",name,&config) && !(name == "claude-code-remote" && crate::config::launch_env("CLAUDE_CODE_BRIDGE_MCP_CARRIER").as_deref()==Some("1")) || matches!(name,"__proto__"|"constructor"|"prototype") {
        return Some(("reserved_name",format!("\"{name}\" is a reserved MCP server name and was not loaded")));
    }
    None
}
pub(super) fn validate_dynamic(value: &mut Value, errors: &mut IndexMap<String, Value>) {
    if let Some(entries) = value.get_mut("mcpServers").and_then(Value::as_object_mut) {
        entries.retain(|name, entry| {
            if let Some((kind,message)) = skipped(name, entry) {
                let message: String = crate::policy_helpers::strip_ansi(&message).chars().filter(|c| !c.is_control()).collect();
                errors.insert(name.clone(),json!({"name":name,"type":kind,"message":message}));
                false
            } else { true }
        });
    }
}
static SKIPPED: Mutex<Vec<Value>> = Mutex::new(Vec::new());
pub(super) fn record_skipped(servers: &BTreeMap<String,ServerConfig>, errors: IndexMap<String,Value>) {
    let rows: Vec<_> = errors.into_iter().filter_map(|(name,row)| (!servers.contains_key(&name)).then_some(row)).collect();
    if !rows.is_empty() && (crate::transcript::interactive() || std::io::stderr().is_terminal()) {
        let n = rows.len();
        eprintln!("Warning: {n} MCP server{} skipped due to invalid config:", if n == 1 { "" } else { "s" });
        for row in &rows { if let Some(message) = row["message"].as_str() { eprintln!("  - {message}"); } }
    }
    *SKIPPED.lock() = rows;
}
pub(crate) fn init_errors(servers: &[Value]) -> Vec<Value> {
    if crate::bridge::worker::active().is_some() { return Vec::new(); }
    SKIPPED.lock().iter().filter(|e| !servers.iter().any(|s| s["name"] == e["name"])).cloned().collect()
}
