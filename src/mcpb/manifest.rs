use serde_json::{Map, Value};

pub(super) fn parse_bytes(bytes: &[u8]) -> Result<Value, String> {
    parse_text(&super::decode_text(bytes))
}

pub(super) fn parse_text(text: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(text).map_err(|_| {
        let reason = crate::chrome::jsc_json::parse_error(text).unwrap_or_else(|| "JSON Parse error: Unable to parse JSON string".to_string());
        format!("Invalid JSON in manifest.json: {reason}")
    })?;
    validate(&value)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Valid,
    Dirty,
    Aborted,
}

enum Node {
    Str,
    Email,
    Url,
    Num,
    Bool,
    Enum(&'static [&'static str]),
    Array(Box<Node>),
    Record(Box<Node>),
    Object(Vec<(&'static str, Node, bool)>, bool),
    Scalar,
}

fn obj(fields: Vec<(&'static str, Node, bool)>) -> Node {
    Node::Object(fields, false)
}

fn arr(node: Node) -> Node {
    Node::Array(Box::new(node))
}

fn record(node: Node) -> Node {
    Node::Record(Box::new(node))
}

fn command_fields(optional: bool) -> Vec<(&'static str, Node, bool)> {
    vec![("command", Node::Str, optional), ("args", arr(Node::Str), true), ("env", record(Node::Str), true)]
}

fn schema() -> Node {
    let mut mcp_config = command_fields(false);
    mcp_config.push(("platform_overrides", record(obj(command_fields(true))), true));
    let option = obj(vec![
        ("type", Node::Enum(&["string", "number", "boolean", "directory", "file"]), false),
        ("title", Node::Str, false),
        ("description", Node::Str, false),
        ("required", Node::Bool, true),
        ("default", Node::Scalar, true),
        ("multiple", Node::Bool, true),
        ("sensitive", Node::Bool, true),
        ("min", Node::Num, true),
        ("max", Node::Num, true),
    ]);
    obj(vec![
        ("$schema", Node::Str, true),
        ("dxt_version", Node::Str, true),
        ("manifest_version", Node::Str, true),
        ("name", Node::Str, false),
        ("display_name", Node::Str, true),
        ("version", Node::Str, false),
        ("description", Node::Str, false),
        ("long_description", Node::Str, true),
        ("author", obj(vec![("name", Node::Str, false), ("email", Node::Email, true), ("url", Node::Url, true)]), false),
        ("repository", obj(vec![("type", Node::Str, false), ("url", Node::Url, false)]), true),
        ("homepage", Node::Url, true),
        ("documentation", Node::Url, true),
        ("support", Node::Url, true),
        ("icon", Node::Str, true),
        ("screenshots", arr(Node::Str), true),
        ("server", obj(vec![
            ("type", Node::Enum(&["python", "node", "binary"]), false),
            ("entry_point", Node::Str, false),
            ("mcp_config", Node::Object(mcp_config, false), false),
        ]), false),
        ("tools", arr(obj(vec![("name", Node::Str, false), ("description", Node::Str, true)])), true),
        ("tools_generated", Node::Bool, true),
        ("prompts", arr(obj(vec![
            ("name", Node::Str, false),
            ("description", Node::Str, true),
            ("arguments", arr(Node::Str), true),
            ("text", Node::Str, false),
        ])), true),
        ("prompts_generated", Node::Bool, true),
        ("keywords", arr(Node::Str), true),
        ("license", Node::Str, true),
        ("privacy_policies", arr(Node::Str), true),
        ("compatibility", Node::Object(vec![
            ("claude_desktop", Node::Str, true),
            ("platforms", arr(Node::Enum(&["darwin", "win32", "linux"])), true),
            ("runtimes", obj(vec![("python", Node::Str, true), ("node", Node::Str, true)]), true),
        ], true), true),
        ("user_config", record(option), true),
    ])
}

fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn join_values(values: &[&str]) -> String {
    values.iter().map(|value| format!("'{value}'")).collect::<Vec<_>>().join(" | ")
}

struct Issues {
    list: Vec<(Option<String>, String)>,
}

impl Issues {
    fn push(&mut self, path: &[String], message: String) {
        self.list.push((path.first().cloned(), message));
    }

    fn wrong_type(&mut self, path: &[String], expected: &str, value: Option<&Value>) {
        let message = if value.is_none() { "Required".to_string() } else { format!("Expected {expected}, received {}", received(value)) };
        self.push(path, message);
    }
}

fn email(text: &str) -> bool {
    static PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^([A-Z0-9_'+\-.]*)[A-Z0-9_+\-]@([A-Z0-9][A-Z0-9\-]*\.)+[A-Z]{2,}$").expect("valid regex")
    });
    !text.starts_with('.') && !text.contains("..") && PATTERN.is_match(text)
}

fn parse(node: &Node, value: Option<&Value>, path: &mut Vec<String>, issues: &mut Issues) -> (Status, Option<Value>) {
    match node {
        Node::Str | Node::Email | Node::Url => {
            let Some(Value::String(text)) = value else {
                issues.wrong_type(path, "string", value);
                return (Status::Aborted, None);
            };
            let bad = match node {
                Node::Email => (!email(text)).then_some("Invalid email"),
                Node::Url => reqwest::Url::parse(text).is_err().then_some("Invalid url"),
                _ => None,
            };
            if let Some(message) = bad {
                issues.push(path, message.to_string());
                return (Status::Dirty, Some(Value::String(text.clone())));
            }
            (Status::Valid, Some(Value::String(text.clone())))
        }
        Node::Num => match value {
            Some(Value::Number(_)) => (Status::Valid, value.cloned()),
            _ => {
                issues.wrong_type(path, "number", value);
                (Status::Aborted, None)
            }
        },
        Node::Bool => match value {
            Some(Value::Bool(_)) => (Status::Valid, value.cloned()),
            _ => {
                issues.wrong_type(path, "boolean", value);
                (Status::Aborted, None)
            }
        },
        Node::Enum(options) => match value {
            Some(Value::String(text)) if options.contains(&text.as_str()) => (Status::Valid, value.cloned()),
            Some(Value::String(text)) => {
                issues.push(path, format!("Invalid enum value. Expected {}, received '{text}'", join_values(options)));
                (Status::Aborted, None)
            }
            _ => {
                issues.wrong_type(path, &join_values(options), value);
                (Status::Aborted, None)
            }
        },
        Node::Scalar => match value {
            Some(Value::String(_) | Value::Number(_) | Value::Bool(_)) => (Status::Valid, value.cloned()),
            Some(Value::Array(items)) if items.iter().all(Value::is_string) => (Status::Valid, value.cloned()),
            None => {
                issues.wrong_type(path, "string", value);
                (Status::Aborted, None)
            }
            _ => {
                issues.push(path, "Invalid input".to_string());
                (Status::Aborted, None)
            }
        },
        Node::Array(item) => {
            let Some(Value::Array(items)) = value else {
                issues.wrong_type(path, "array", value);
                return (Status::Aborted, None);
            };
            let mut status = Status::Valid;
            let mut out = Vec::with_capacity(items.len());
            for (at, element) in items.iter().enumerate() {
                path.push(at.to_string());
                let (element_status, parsed) = parse(item, Some(element), path, issues);
                path.pop();
                status = status.max(element_status);
                out.extend(parsed);
            }
            if status == Status::Aborted { (status, None) } else { (status, Some(Value::Array(out))) }
        }
        Node::Record(item) => {
            let Some(Value::Object(entries)) = value else {
                issues.wrong_type(path, "object", value);
                return (Status::Aborted, None);
            };
            let mut status = Status::Valid;
            let mut out = Map::new();
            for (key, element) in entries {
                path.push(key.clone());
                let (element_status, parsed) = parse(item, Some(element), path, issues);
                path.pop();
                status = status.max(element_status);
                if let Some(parsed) = parsed {
                    out.insert(key.clone(), parsed);
                }
            }
            if status == Status::Aborted { (status, None) } else { (status, Some(Value::Object(out))) }
        }
        Node::Object(fields, passthrough) => {
            let Some(Value::Object(entries)) = value else {
                issues.wrong_type(path, "object", value);
                return (Status::Aborted, None);
            };
            let mut status = Status::Valid;
            let mut out = Map::new();
            for (name, field, optional) in fields {
                let given = entries.get(*name);
                if given.is_none() && *optional {
                    continue;
                }
                path.push((*name).to_string());
                let (field_status, parsed) = parse(field, given, path, issues);
                path.pop();
                status = status.max(field_status);
                if let Some(parsed) = parsed {
                    out.insert((*name).to_string(), parsed);
                }
            }
            if *passthrough {
                for (key, extra) in entries {
                    if !fields.iter().any(|(name, _, _)| name == key) {
                        out.insert(key.clone(), extra.clone());
                    }
                }
            }
            if status == Status::Aborted { (status, None) } else { (status, Some(Value::Object(out))) }
        }
    }
}

pub(super) fn validate(value: &Value) -> Result<Value, String> {
    let mut issues = Issues { list: Vec::new() };
    let (status, parsed) = parse(&schema(), Some(value), &mut Vec::new(), &mut issues);
    // The `.refine`: run on a manifest whose fields parsed, even with a
    // failed string check.
    if status != Status::Aborted {
        let set = |key: &str| parsed.as_ref().and_then(|parsed| parsed.get(key)).and_then(Value::as_str).is_some_and(|text| !text.is_empty());
        if !set("dxt_version") && !set("manifest_version") {
            issues.push(&[], "Either 'dxt_version' (deprecated) or 'manifest_version' must be provided".to_string());
        }
    }
    if issues.list.is_empty() {
        return Ok(parsed.unwrap_or(Value::Null));
    }
    let mut fields: Vec<(String, Vec<String>)> = Vec::new();
    let mut form = Vec::new();
    for (field, message) in issues.list {
        match field {
            Some(field) => match fields.iter_mut().find(|(name, _)| *name == field) {
                Some((_, messages)) => messages.push(message),
                None => fields.push((field, vec![message])),
            },
            None => form.push(message),
        }
    }
    let joined: Vec<String> = fields
        .into_iter()
        .map(|(field, messages)| format!("{field}: {}", messages.join(", ")))
        .chain(form)
        .filter(|part| !part.is_empty())
        .collect();
    Err(format!("Invalid manifest: {}", joined.join("; ")))
}

fn system_dirs() -> Vec<(&'static str, String)> {
    let home = crate::platform::home_dir().map(|home| home.to_string_lossy().into_owned()).unwrap_or_default();
    let join = |base: &str, name: &str| crate::node_path::join(base, name);
    let env = |name: &str| crate::runtime_env::var(name).ok().filter(|value| !value.is_empty());
    let (desktop, documents, downloads) = match crate::platform::platform().as_str() {
        "windows" => {
            let profile = env("USERPROFILE").unwrap_or_else(|| home.clone());
            (join(&profile, "Desktop"), join(&profile, "Documents"), join(&profile, "Downloads"))
        }
        "linux" | "wsl" => (
            env("XDG_DESKTOP_DIR").unwrap_or_else(|| join(&home, "Desktop")),
            env("XDG_DOCUMENTS_DIR").unwrap_or_else(|| join(&home, "Documents")),
            env("XDG_DOWNLOAD_DIR").unwrap_or_else(|| join(&home, "Downloads")),
        ),
        _ => (join(&home, "Desktop"), join(&home, "Documents"), join(&home, "Downloads")),
    };
    vec![("HOME", home), ("DESKTOP", desktop), ("DOCUMENTS", documents), ("DOWNLOADS", downloads)]
}

enum Replacement {
    Text(String),
    List(Vec<String>),
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => crate::plugin_eval::results::js_number(number.as_f64().unwrap_or(0.0)),
        Value::Null => "null".to_string(),
        Value::Array(items) => items.iter().map(|item| if item.is_null() { String::new() } else { js_string(item) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

fn expand(replacement: &str, matched: &str, before: &str, after: &str) -> String {
    let mut out = String::new();
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('$') => { chars.next(); out.push('$'); }
            Some('&') => { chars.next(); out.push_str(matched); }
            Some('`') => { chars.next(); out.push_str(before); }
            Some('\'') => { chars.next(); out.push_str(after); }
            _ => out.push('$'),
        }
    }
    out
}

fn substitute(value: &Value, vars: &[(String, Replacement, Option<regex::Regex>)]) -> Value {
    match value {
        Value::String(text) => {
            let mut text = text.clone();
            for (name, replacement, pattern) in vars {
                let Some(pattern) = pattern else { continue };
                if !pattern.is_match(&text) {
                    continue;
                }
                match replacement {
                    Replacement::List(_) => crate::skills::debug_log_at("WARN", &format!("Cannot replace {name} with array value in string context: \"{text}\"")),
                    Replacement::Text(replacement) => {
                        let mut out = String::new();
                        let mut last = 0;
                        for found in pattern.find_iter(&text) {
                            out.push_str(&text[last..found.start()]);
                            out.push_str(&expand(replacement, found.as_str(), &text[..found.start()], &text[found.end()..]));
                            last = found.end();
                        }
                        out.push_str(&text[last..]);
                        text = out;
                    }
                }
            }
            Value::String(text)
        }
        Value::Array(items) => {
            static WHOLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^\$\{user_config\.[^}]+\}$").expect("valid regex"));
            let mut out = Vec::new();
            for item in items {
                if let Some(text) = item.as_str().filter(|text| WHOLE.is_match(text)) {
                    let key = &text[2..text.len() - 1];
                    match vars.iter().find(|(name, _, _)| name == key).map(|(_, replacement, _)| replacement) {
                        Some(Replacement::List(list)) => out.extend(list.iter().cloned().map(Value::String)),
                        Some(Replacement::Text(value)) if !value.is_empty() => out.push(Value::String(value.clone())),
                        _ => out.push(item.clone()),
                    }
                } else {
                    out.push(substitute(item, vars));
                }
            }
            Value::Array(out)
        }
        Value::Object(entries) => Value::Object(entries.iter().map(|(key, item)| (key.clone(), substitute(item, vars))).collect()),
        other => other.clone(),
    }
}

fn blank(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null)) || value.and_then(Value::as_str) == Some("")
}

fn missing_required(manifest: &Value, user_config: &Map<String, Value>) -> bool {
    let Some(schema) = manifest.get("user_config").and_then(Value::as_object) else { return false };
    schema.iter().any(|(key, option)| {
        option.get("required").and_then(Value::as_bool) == Some(true) && {
            let value = user_config.get(key);
            blank(value) || value.and_then(Value::as_array).is_some_and(|items| items.is_empty() || items.iter().any(|item| blank(Some(item))))
        }
    })
}

fn mcp_config(manifest: &Value, extracted: &str, user_config: &Map<String, Value>) -> Option<Value> {
    let base = manifest.get("server")?.get("mcp_config")?.as_object()?;
    let mut config = base.clone();
    if let Some(over) = base.get("platform_overrides").and_then(|overrides| overrides.get(crate::platform::node_platform())) {
        let truthy = |value: Option<&Value>| value.filter(|value| !value.is_null() && value.as_str() != Some("")).cloned();
        for key in ["command", "args", "env"] {
            match truthy(over.get(key)).or_else(|| config.get(key).cloned()) {
                Some(value) => { config.insert(key.to_string(), value); }
                None => { config.shift_remove(key); }
            }
        }
    }
    if missing_required(manifest, user_config) {
        let name = manifest.get("name").and_then(Value::as_str).unwrap_or("");
        crate::skills::debug_log_at("WARN", &format!("Extension {name} has missing required configuration, skipping MCP config"));
        return None;
    }
    let mut vars: Vec<(String, Replacement)> = vec![
        ("__dirname".into(), Replacement::Text(extracted.to_string())),
        ("pathSeparator".into(), Replacement::Text("/".into())),
        ("/".into(), Replacement::Text("/".into())),
    ];
    vars.extend(system_dirs().into_iter().map(|(name, path)| (name.to_string(), Replacement::Text(path))));
    let mut values: Map<String, Value> = Map::new();
    for (key, option) in manifest.get("user_config").and_then(Value::as_object).into_iter().flatten() {
        if let Some(default) = option.get("default") {
            values.insert(key.clone(), default.clone());
        }
    }
    for (key, value) in user_config {
        values.insert(key.clone(), value.clone());
    }
    for (key, value) in &values {
        let replacement = match value {
            Value::Array(items) => Replacement::List(items.iter().map(js_string).collect()),
            Value::Bool(flag) => Replacement::Text(if *flag { "true" } else { "false" }.into()),
            other => Replacement::Text(js_string(other)),
        };
        vars.push((format!("user_config.{key}"), replacement));
    }
    // `new RegExp("\\$\\{" + name + "\\}", "g")`: the name is a pattern.
    let vars: Vec<(String, Replacement, Option<regex::Regex>)> = vars
        .into_iter()
        .map(|(name, replacement)| {
            let pattern = regex::Regex::new(&format!(r"\$\{{{name}\}}")).ok();
            (name, replacement, pattern)
        })
        .collect();
    Some(substitute(&Value::Object(config), &vars))
}

pub(super) fn server_config(manifest: &Value, extracted: &std::path::Path, user_config: &Map<String, Value>) -> Result<Value, String> {
    let name = manifest.get("name").and_then(Value::as_str).unwrap_or("");
    let Some(Value::Object(mut config)) = mcp_config(manifest, &extracted.to_string_lossy(), user_config) else {
        return Err(format!("Failed to generate MCP server configuration from manifest \"{name}\""));
    };
    let written = manifest.get("server").and_then(|server| server.get("mcp_config")).cloned().unwrap_or(Value::Null);
    let args = written.get("args").and_then(Value::as_array).cloned().unwrap_or_default();
    let same = written.get("command") == config.get("command")
        && config.get("args").and_then(Value::as_array).map_or(args.is_empty(), |resolved| *resolved == args);
    if !same {
        config.insert("configuredCommand".into(), serde_json::json!({ "command": written.get("command").cloned().unwrap_or(Value::Null), "args": args }));
    }
    Ok(Value::Object(config))
}
