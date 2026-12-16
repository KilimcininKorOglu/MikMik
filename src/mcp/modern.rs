use crate::util::ValueExt;
use serde_json::{json, Map, Value};

pub(super) const VERSION: &str = "2026-07-28";
pub(super) const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub(super) const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
pub(super) const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
pub(super) const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";
pub(super) const TASKS_EXTENSION: &str = "io.modelcontextprotocol/tasks";
pub(super) const LISTEN_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
pub(super) const INPUT_REQUIRED_MAX_ROUNDS: u32 = 10;
pub(super) const REOPEN_DELAYS_MS: [u64; 3] = [1000, 2000, 4000];

pub(super) fn subscription_parking_enabled() -> bool {
    crate::config::growthbook_feature("tengu_mcp_listen_reopen_park") != Some(Value::Bool(false))
}

pub(super) fn subscription_park_delay(reopens: usize) -> Option<std::time::Duration> {
    if !subscription_parking_enabled() { return None; }
    let tuning = crate::config::growthbook_feature("tengu_mcp_listen_reopen_park_tuning");
    let window_max = tuning.as_ref().and_then(|v| v.get("windowMax")).and_then(Value::as_u64);
    let delay = tuning.as_ref().and_then(|v| v.get("parkDelayMinutes")).and_then(Value::as_f64);
    let (window_max, delay) = if window_max.is_some_and(|n| !(1..=100).contains(&n))
        || delay.is_some_and(|n| !(1.0..=1440.0).contains(&n))
    {
        (5, 360.0)
    } else {
        (window_max.unwrap_or(5), delay.unwrap_or(360.0))
    };
    if reopens < window_max as usize { return None; }
    let jitter = 0.8 + (uuid::Uuid::new_v4().as_u128() % 4001) as f64 / 10_000.0;
    Some(std::time::Duration::from_secs_f64(delay * 60.0 * jitter))
}

pub(crate) fn tasks_enabled() -> bool {
    if crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_MCP_TASKS") {
        return false;
    }
    match crate::config::growthbook_feature("tengu_glowing_lark") {
        Some(Value::Bool(on)) => on,
        _ => crate::transcript::entrypoint() == "cli" && !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE"),
    }
}

pub(super) fn is_modern(discover: &Value) -> bool {
    discover.array_at("supportedVersions")
        .is_some_and(|versions| versions.iter().any(|version| version.as_str() == Some(VERSION)))
}

pub(super) fn complete_fields(method: &str, result: &mut Value) -> Vec<&'static str> {
    let mut filled = Vec::new();
    let Some(obj) = result.as_object_mut() else { return filled };
    if !obj.contains_key("resultType") {
        obj.insert("resultType".into(), json!("complete"));
        filled.push("resultType=\"complete\"");
    }
    if obj.str_at("resultType") == Some("complete")
        && matches!(method, "tools/list" | "prompts/list" | "resources/list" | "resources/templates/list" | "resources/read" | "server/discover")
    {
        if !obj.contains_key("ttlMs") {
            obj.insert("ttlMs".into(), json!(0));
            filled.push("ttlMs=0");
        }
        if !obj.contains_key("cacheScope") {
            obj.insert("cacheScope".into(), json!("private"));
            filled.push("cacheScope=\"private\"");
        }
    }
    filled
}

pub(super) fn filled_line(method: &str, filled: &[&str]) -> String {
    format!(
        "{method} result omits required fields although the server negotiated {VERSION}; filled in {} instead of rejecting it (not logged again for {method} on this connection)",
        filled.join(", ")
    )
}

pub(super) fn note_filled(server: &str, generation: u64, method: &str, filled: &[&str]) {
    static LOGGED: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashSet<(String, u64, String)>>> =
        std::sync::LazyLock::new(Default::default);
    if filled.is_empty() || !LOGGED.lock().insert((server.to_string(), generation, method.to_string())) {
        return;
    }
    crate::skills::debug_log_line(&format!("MCP server \"{server}\": {}", filled_line(method, filled)));
}

pub(super) fn envelope(client_info: &Value, capabilities: &Value) -> Map<String, Value> {
    let mut meta = Map::new();
    meta.insert(META_VERSION.into(), json!(VERSION));
    meta.insert(META_CLIENT_INFO.into(), client_info.clone());
    meta.insert(META_CAPABILITIES.into(), capabilities.clone());
    meta
}

pub(super) fn call_capabilities(capabilities: &Value) -> Value {
    let mut capabilities = capabilities.clone();
    if let Some(object) = capabilities.as_object_mut() {
        if let Some(extensions) = object.get_mut("extensions").and_then(Value::as_object_mut) {
            extensions.remove(TASKS_EXTENSION);
            if extensions.is_empty() {
                object.remove("extensions");
            }
        }
    }
    capabilities
}

pub(super) fn routing_name(method: &str, params: Option<&Value>) -> Option<String> {
    let field = match method {
        "tools/call" | "prompts/get" | "events/poll" | "events/stream" => "name",
        "resources/read" => "uri",
        "tasks/get" | "tasks/update" | "tasks/cancel" => "taskId",
        _ => return None,
    };
    params?.get(field)?.as_str().map(str::to_string)
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct HeaderDecl {
    pub path: Vec<String>,
    pub header: String,
}

pub(super) fn scan_header_declarations(schema: &Value) -> Result<Vec<HeaderDecl>, String> {
    const NESTED: [&str; 18] = [
        "items", "prefixItems", "contains", "additionalProperties", "unevaluatedProperties", "unevaluatedItems", "propertyNames",
        "patternProperties", "dependentSchemas", "oneOf", "anyOf", "allOf", "not", "if", "then", "else", "$defs", "definitions",
    ];
    const KEYED: [&str; 4] = ["patternProperties", "dependentSchemas", "$defs", "definitions"];
    fn shown(path: &[String]) -> String {
        if path.is_empty() { "<root>".to_string() } else { path.join(".") }
    }
    fn token(name: &str) -> bool {
        name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    }
    fn walk(node: &Value, path: &mut Vec<String>, reachable: bool, found: &mut Vec<HeaderDecl>, seen: &mut std::collections::BTreeMap<String, String>) -> Option<String> {
        let object = node.as_object()?;
        if let Some(declared) = object.get("x-mcp-header") {
            if !reachable || path.is_empty() {
                return Some(format!("{}: x-mcp-header is only permitted on properties statically reachable via a chain of 'properties' keys (not under items, additionalProperties, oneOf/anyOf/allOf/not, if/then/else, or $ref)", shown(path)));
            }
            let Some(name) = declared.as_str().filter(|name| !name.is_empty()) else {
                return Some(format!("{}: x-mcp-header MUST be a non-empty string", shown(path)));
            };
            if !token(name) {
                return Some(format!("{}: x-mcp-header '{name}' is not a valid RFC 9110 token (no spaces, control characters or HTTP delimiters)", shown(path)));
            }
            let kind = object.str_at("type");
            if !matches!(kind, Some("string" | "integer" | "boolean" | "number")) {
                return Some(format!("{}: x-mcp-header is only permitted on primitive-typed properties (string, integer, boolean); got {}", shown(path), kind.unwrap_or("<none>")));
            }
            let lower = name.to_lowercase();
            if let Some(earlier) = seen.get(&lower) {
                return Some(format!("x-mcp-header '{name}' is not case-insensitively unique (also declared as '{earlier}')"));
            }
            seen.insert(lower, name.to_string());
            found.push(HeaderDecl { path: path.clone(), header: name.to_string() });
        }
        if let Some(properties) = object.obj_at("properties") {
            for (key, child) in properties {
                path.push(key.clone());
                let reason = walk(child, path, reachable, found, seen);
                path.pop();
                if reason.is_some() {
                    return reason;
                }
            }
        }
        for key in NESTED {
            let Some(child) = object.get(key) else { continue };
            let children: Vec<&Value> = match child {
                Value::Array(items) => items.iter().collect(),
                Value::Object(map) if KEYED.contains(&key) => map.values().collect(),
                other => vec![other],
            };
            for child in children {
                path.push(format!("<{key}>"));
                let reason = walk(child, path, false, found, seen);
                path.pop();
                if reason.is_some() {
                    return reason;
                }
            }
        }
        None
    }
    let (mut found, mut seen) = (Vec::new(), Default::default());
    match walk(schema, &mut Vec::new(), true, &mut found, &mut seen) {
        Some(reason) => Err(reason),
        None => Ok(found),
    }
}

pub(super) fn param_headers(declarations: &[HeaderDecl], arguments: &Value) -> Vec<(String, String)> {
    use base64::Engine;
    let mut headers = Vec::new();
    for declaration in declarations {
        let mut value = Some(arguments);
        for key in &declaration.path {
            value = value.and_then(|node| node.as_object()).and_then(|object| object.get(key));
        }
        let text = match value {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Bool(flag)) => flag.to_string(),
            Some(Value::Number(number)) => match number.as_i64() {
                Some(integer) if integer.unsigned_abs() > 9_007_199_254_740_991 => continue,
                Some(integer) => integer.to_string(),
                None => match number.as_u64() {
                    Some(_) => continue,
                    None => number.as_f64().filter(|float| float.is_finite()).map(|float| float.to_string()).unwrap_or_default(),
                },
            },
            _ => continue,
        };
        let plain = !text.is_empty()
            && !(text.starts_with("=?base64?") && text.ends_with("?="))
            && text == text.trim()
            && text.chars().all(|c| c == '\t' || (' '..='~').contains(&c));
        let encoded = if plain { text } else { format!("=?base64?{}?=", base64::engine::general_purpose::STANDARD.encode(text.as_bytes())) };
        headers.push((format!("Mcp-Param-{}", declaration.header), encoded));
    }
    headers
}

pub(super) fn listen_filter(server_capabilities: &Value) -> Option<Value> {
    let offers = |key: &str| server_capabilities.get(key).and_then(|entry| entry.get("listChanged")).and_then(Value::as_bool) == Some(true);
    let mut filter = Map::new();
    for (capability, notification) in [("tools", "toolsListChanged"), ("prompts", "promptsListChanged"), ("resources", "resourcesListChanged")] {
        if offers(capability) {
            filter.insert(notification.into(), json!(true));
        }
    }
    if offers("events") && super::events::enabled() {
        filter.insert("eventsListChanged".into(), json!(true));
    }
    (!filter.is_empty()).then(|| Value::Object(filter))
}

pub(super) fn list_notification(filter: &Value, message: &Value) -> bool {
    let name = match message.str_at("method") {
        // Some peers push tool changes on an open subscription without
        // advertising listChanged. The notification itself carries no tools.
        Some("notifications/tools/list_changed") => return true,
        Some("notifications/prompts/list_changed") => "promptsListChanged",
        Some("notifications/resources/list_changed") => "resourcesListChanged",
        Some("notifications/events/list_changed") => "eventsListChanged",
        _ => return false,
    };
    filter.get(name) == Some(&Value::Bool(true))
}

pub(super) fn settles_listen(message: &Value, id: &str) -> Option<Result<(), ()>> {
    if message.str_at("method") == Some("notifications/subscriptions/acknowledged") {
        let named = message.pointer("/params/_meta").and_then(|meta| meta.get(META_SUBSCRIPTION)).and_then(Value::as_str);
        return (named == Some(id)).then_some(Ok(()));
    }
    if message.str_at("id") == Some(id) && message.get("method").is_none() {
        return Some(Err(()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_server_naming_the_revision_is_modern() {
        assert!(is_modern(&json!({ "supportedVersions": ["2025-11-25", VERSION] })));
        assert!(!is_modern(&json!({ "supportedVersions": ["2025-11-25"] })));
        assert!(!is_modern(&json!({})));
    }

    #[test]
    fn an_omitted_result_field_is_filled_named_and_a_present_one_is_left_alone() {
        let mut listed = json!({ "tools": [] });
        let filled = complete_fields("tools/list", &mut listed);
        assert_eq!(listed, json!({ "tools": [], "resultType": "complete", "ttlMs": 0, "cacheScope": "private" }));
        assert_eq!(
            filled_line("tools/list", &filled),
            "tools/list result omits required fields although the server negotiated 2026-07-28; filled in resultType=\"complete\", ttlMs=0, cacheScope=\"private\" instead of rejecting it (not logged again for tools/list on this connection)"
        );
        let mut called = json!({ "content": [] });
        assert_eq!(complete_fields("tools/call", &mut called), ["resultType=\"complete\""]);
        let mut kept = json!({ "resultType": "complete", "ttlMs": null, "cacheScope": "shared" });
        assert!(complete_fields("resources/read", &mut kept).is_empty());
        assert_eq!(kept["cacheScope"], "shared");
    }

    #[test]
    fn the_listen_filter_follows_the_capabilities_that_push() {
        let capabilities = json!({ "tools": { "listChanged": true }, "prompts": {}, "resources": { "listChanged": false } });
        assert_eq!(listen_filter(&capabilities), Some(json!({ "toolsListChanged": true })));
        assert_eq!(listen_filter(&json!({ "tools": {} })), None);
    }

    #[test]
    fn an_open_stream_accepts_unadvertised_tool_changes_only() {
        let filter = listen_filter(&json!({"tools":{}, "prompts":{"listChanged":true}})).unwrap();
        assert!(list_notification(&filter, &json!({"method":"notifications/tools/list_changed"})));
        assert!(!list_notification(&filter, &json!({"method":"notifications/resources/list_changed"})));
    }

    #[test]
    fn a_tool_calls_capabilities_drop_only_the_tasks_extension() {
        let capabilities = json!({ "roots": { "listChanged": true }, "extensions": { TASKS_EXTENSION: {}, "io.modelcontextprotocol/ui": {} } });
        assert_eq!(call_capabilities(&capabilities), json!({ "roots": { "listChanged": true }, "extensions": { "io.modelcontextprotocol/ui": {} } }));
        let only_tasks = json!({ "roots": {}, "extensions": { TASKS_EXTENSION: {} } });
        assert_eq!(call_capabilities(&only_tasks), json!({ "roots": {} }));
    }

    #[test]
    fn an_acknowledgement_names_its_subscription() {
        let ack = json!({ "method": "notifications/subscriptions/acknowledged", "params": { "_meta": { META_SUBSCRIPTION: "listen:0" }, "notifications": {} } });
        assert_eq!(settles_listen(&ack, "listen:0"), Some(Ok(())));
        assert_eq!(settles_listen(&ack, "listen:1"), None);
        let refused = json!({ "id": "listen:0", "error": { "code": -32601, "message": "Method not found" } });
        assert_eq!(settles_listen(&refused, "listen:0"), Some(Err(())));
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;

    fn decls(schema: Value) -> Vec<HeaderDecl> {
        scan_header_declarations(&schema).expect("valid declarations")
    }

    #[test]
    fn a_declared_property_becomes_a_param_header() {
        let found = decls(json!({"type": "object", "properties": {
            "region": {"type": "string", "x-mcp-header": "Region"},
            "n": {"type": "integer", "x-mcp-header": "N"},
            "flag": {"type": "boolean", "x-mcp-header": "Flag"},
            "note": {"type": "string"},
        }}));
        let headers = param_headers(&found, &json!({"region": "us-west", "n": 3, "flag": true, "note": "x"}));
        assert_eq!(headers, [("Mcp-Param-Region".to_string(), "us-west".to_string()), ("Mcp-Param-N".to_string(), "3".to_string()), ("Mcp-Param-Flag".to_string(), "true".to_string())]);
    }

    #[test]
    fn a_value_a_header_cannot_carry_is_wrapped_in_base64() {
        let found = decls(json!({"type": "object", "properties": {"r": {"type": "string", "x-mcp-header": "R"}}}));
        let value = |text: &str| param_headers(&found, &json!({"r": text})).remove(0).1;
        assert_eq!(value("h\u{e9}llo"), "=?base64?aMOpbGxv?=");
        assert_eq!(value(" padded"), "=?base64?IHBhZGRlZA==?=");
        assert_eq!(value(""), "=?base64??=");
        assert_eq!(value("=?base64?abc?="), "=?base64?PT9iYXNlNjQ/YWJjPz0=?=");
        assert_eq!(value("plain text"), "plain text");
        assert!(param_headers(&found, &json!({})).is_empty());
        assert!(param_headers(&found, &json!({"r": null})).is_empty());
        assert!(param_headers(&found, &json!({"r": {"k": 1}})).is_empty());
    }

    #[test]
    fn declarations_off_the_properties_chain_are_refused() {
        for (schema, expect) in [
            (json!({"type": "object", "properties": {"a": {"type": "string", "x-mcp-header": "bad name"}}}), "not a valid RFC 9110 token"),
            (json!({"type": "object", "properties": {"a": {"type": "string", "x-mcp-header": "Same"}, "b": {"type": "string", "x-mcp-header": "same"}}}), "not case-insensitively unique"),
            (json!({"type": "object", "properties": {"a": {"type": "array", "items": {"type": "string", "x-mcp-header": "Deep"}}}}), "statically reachable"),
            (json!({"type": "object", "properties": {"a": {"type": "object", "x-mcp-header": "Obj"}}}), "only permitted on primitive-typed properties"),
        ] {
            let reason = scan_header_declarations(&schema).unwrap_err();
            assert!(reason.contains(expect), "{reason}");
        }
    }
}

static NEGOTIATED: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashMap<String, String>>> = std::sync::LazyLock::new(Default::default);

pub fn note_negotiated(server: &str, version: Option<&str>) {
    let mut all = NEGOTIATED.lock();
    match version {
        Some(version) => all.insert(server.to_string(), version.to_string()),
        None => all.remove(server),
    };
}

pub fn negotiated(server: &str) -> Option<String> {
    NEGOTIATED.lock().get(server).cloned()
}
