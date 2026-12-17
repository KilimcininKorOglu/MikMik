use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;

use super::{Runtime, ToolOutput};
use crate::api::ToolDef;

pub const NAME: &str = "LSP";

const DESCRIPTION: &str = "Interact with Language Server Protocol (LSP) servers to get code intelligence features.

Supported operations:
- goToDefinition: Find where a symbol is defined
- findReferences: Find all references to a symbol
- hover: Get hover information (documentation, type info) for a symbol
- documentSymbol: Get all symbols (functions, classes, variables) in a document
- workspaceSymbol: Search for symbols matching a query across the entire workspace
- goToImplementation: Find implementations of an interface or abstract method
- prepareCallHierarchy: Get call hierarchy item at a position (functions/methods)
- incomingCalls: Find all functions/methods that call the function at a position
- outgoingCalls: Find all functions/methods called by the function at a position

All operations require:
- filePath: The file to operate on
- line: The line number (1-based, as shown in editors)
- character: The character offset (1-based, as shown in editors)

The workspaceSymbol operation also takes:
- query: The symbol name or partial name to search for. Always provide it \u{2014} most language servers return no results for an empty query.

Note: LSP servers must be configured for the file type. If no server is available, an error will be returned.";

const OPERATIONS: [&str; 9] = [
    "goToDefinition",
    "findReferences",
    "hover",
    "documentSymbol",
    "workspaceSymbol",
    "goToImplementation",
    "prepareCallHierarchy",
    "incomingCalls",
    "outgoingCalls",
];

const SIZE_LIMIT: u64 = 10_000_000;
const SYMBOL_PEEK: usize = 65_536;

pub fn def() -> ToolDef {
    let position = |description: &str| json!({
        "description": description,
        "type": "integer",
        "exclusiveMinimum": 0,
        "maximum": 9007199254740991u64,
    });
    ToolDef {
        name: NAME.into(),
        description: DESCRIPTION.into(),
        input_schema: json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "operation": {"description": "The LSP operation to perform", "type": "string", "enum": OPERATIONS},
                "filePath": {"description": "The absolute or relative path to the file", "type": "string"},
                "line": position("The line number (1-based, as shown in editors)"),
                "character": position("The character offset (1-based, as shown in editors)"),
                "query": {
                    "description": "The symbol name or partial name to search for (workspaceSymbol only). Most language servers return no results for an empty query, so always provide it when using workspaceSymbol.",
                    "type": "string",
                },
            },
            "required": ["operation", "filePath", "line", "character"],
            "additionalProperties": false,
        }),
        defer_loading: true,
    }
}

pub fn enabled() -> bool {
    crate::lsp::has_ever_connected()
}

fn resolve(rt: &Runtime, raw: &str) -> String {
    let expanded = match raw.strip_prefix('~').filter(|rest| rest.is_empty() || rest.starts_with('/')) {
        Some(rest) => format!("{}{rest}", crate::platform::home_dir().unwrap_or_default().display()),
        None => raw.to_string(),
    };
    rt.resolve_path(&expanded).to_string_lossy().into_owned()
}

pub fn guard(rt: &Runtime, name: &str, input: &Value) -> Option<ToolOutput> {
    if name != NAME {
        return None;
    }
    let raw = input.get("filePath")?.as_str()?;
    let path = resolve(rt, raw);
    match std::fs::metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(ToolOutput::err(format!("File does not exist: {raw}"))),
        Err(error) => Some(ToolOutput::err(format!(
            "Cannot access file: {raw}. {}",
            crate::node_path::node_error(&error, "stat", &path)
        ))),
        Ok(meta) if !meta.is_file() => Some(ToolOutput::err(format!("Path is not a file: {raw}"))),
        Ok(_) => None,
    }
}

fn request_for(operation: &str, uri: &str, line: i64, character: i64, query: Option<&str>) -> (&'static str, Value) {
    let position = json!({"line": line - 1, "character": character - 1});
    let at = || json!({"textDocument": {"uri": uri}, "position": position});
    match operation {
        "goToDefinition" => ("textDocument/definition", at()),
        "findReferences" => (
            "textDocument/references",
            json!({"textDocument": {"uri": uri}, "position": position, "context": {"includeDeclaration": true}}),
        ),
        "hover" => ("textDocument/hover", at()),
        "documentSymbol" => ("textDocument/documentSymbol", json!({"textDocument": {"uri": uri}})),
        "workspaceSymbol" => ("workspace/symbol", json!({"query": query.unwrap_or_default()})),
        "goToImplementation" => ("textDocument/implementation", at()),
        _ => ("textDocument/prepareCallHierarchy", at()),
    }
}

fn data(operation: &str, result: String, file_path: &str, counts: Option<(usize, usize)>) -> ToolOutput {
    let mut record = json!({"operation": operation, "result": result, "filePath": file_path});
    if let Some((results, files)) = counts {
        record["resultCount"] = json!(results);
        record["fileCount"] = json!(files);
    }
    let mut output = ToolOutput::ok(result);
    output.result = Some(record);
    output
}

pub async fn execute(rt: &Runtime, input: &Value) -> ToolOutput {
    let operation = input.get("operation").and_then(Value::as_str).unwrap_or_default();
    let file_path = input.get("filePath").and_then(Value::as_str).unwrap_or_default();
    let line = input.get("line").and_then(Value::as_i64).unwrap_or(1);
    let character = input.get("character").and_then(Value::as_i64).unwrap_or(1);
    let path = resolve(rt, file_path);
    let cwd = rt.cwd().to_string_lossy().into_owned();
    {
        let policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        crate::lsp::note_session_folders(crate::lsp::SessionFolders { cwd: rt.cwd(), original: policy.root.clone(), roots: policy.roots() });
    }
    if crate::lsp::status() == crate::lsp::Status::Pending {
        crate::lsp::wait_for_initialization().await;
    }
    let Some(manager) = crate::lsp::get() else {
        if let crate::lsp::Status::Failed(error) = crate::lsp::status() {
            let text = format!("LSP initialization failed: {error}");
            crate::skills::debug_log_at("ERROR", &text);
            return data(operation, text, file_path, None);
        }
        crate::skills::debug_log_at("ERROR", "LSP server manager not initialized when tool was called");
        crate::error_ring::remember_message("LSP server manager not initialized when tool was called");
        return data(operation, "LSP server manager not initialized. This may indicate a startup issue.".into(), file_path, None);
    };
    let uri = crate::lsp::uri::path_to_file_url(&path);
    let (method, params) = request_for(operation, &uri, line, character, input.get("query").and_then(Value::as_str));
    match run(&manager, operation, &path, &cwd, method, params).await {
        Ok(Answer::Text(text)) => data(operation, text, file_path, None),
        Ok(Answer::Counted(text, results, files)) => data(operation, text, file_path, Some((results, files))),
        Err(message) => {
            crate::skills::debug_log_at("ERROR", &format!("LSP tool request failed for {operation} on {file_path}: {message}"));
            data(operation, format!("Error performing {operation}: {message}"), file_path, None)
        }
    }
}

enum Answer {
    Text(String),
    Counted(String, usize, usize),
}

async fn run(manager: &crate::lsp::Manager, operation: &str, path: &str, cwd: &str, method: &str, params: Value) -> Result<Answer, String> {
    if !manager.is_file_open(path) {
        let size = std::fs::metadata(path).map_err(|error| crate::node_path::node_error(&error, "open", path))?.len();
        if size > SIZE_LIMIT {
            return Ok(Answer::Text(format!("File too large for LSP analysis ({}MB exceeds 10MB limit)", size.div_ceil(1_000_000))));
        }
        let bytes = std::fs::read(path).map_err(|error| crate::node_path::node_error(&error, "open", path))?;
        manager.open_file(path, &String::from_utf8_lossy(&bytes)).await?;
    }
    let Some(mut result) = manager.request(path, method, params).await.map_err(|error| error.message)? else {
        let extension = crate::lsp::uri::extname(path);
        crate::skills::debug_log_line(&format!("No LSP server available for file type {extension} for operation {operation} on file {path}"));
        return Ok(Answer::Text(format!("No LSP server available for file type: {extension}")));
    };
    if let Some(server) = manager.server_for_file(path) {
        crate::plugin_usage::record(&server.config.plugin_source);
    }
    if matches!(operation, "incomingCalls" | "outgoingCalls") {
        let Some(item) = result.as_array().and_then(|items| items.first()).cloned() else {
            return Ok(Answer::Counted("No call hierarchy item found at this position".into(), 0, 0));
        };
        let follow = if operation == "incomingCalls" { "callHierarchy/incomingCalls" } else { "callHierarchy/outgoingCalls" };
        result = match manager.request(path, follow, json!({"item": item})).await.map_err(|error| error.message)? {
            Some(value) => value,
            None => {
                crate::skills::debug_log_line(&format!("LSP server returned undefined for {follow} on {path}"));
                Value::Null
            }
        };
    }
    if let Some(items) = result.as_array().filter(|_| matches!(operation, "findReferences" | "goToDefinition" | "goToImplementation" | "workspaceSymbol")) {
        let uri_of = |item: &Value| -> Option<String> {
            let location = if operation == "workspaceSymbol" { item.get("location") } else { Some(item) };
            let location = location.map(as_location)?;
            location.get("uri").and_then(Value::as_str).filter(|uri| !uri.is_empty()).map(str::to_string)
        };
        let uris: Vec<String> = items.iter().filter_map(uri_of).collect();
        let ignored = ignored_uris(&uris, cwd).await;
        if !ignored.is_empty() {
            result = Value::Array(items.iter().filter(|item| uri_of(item).is_none_or(|uri| !ignored.contains(&uri))).cloned().collect());
        }
    }
    let (text, results, files) = summarize(operation, &result, cwd)?;
    Ok(Answer::Counted(text, results, files))
}

async fn ignored_uris(uris: &[String], cwd: &str) -> HashSet<String> {
    let mut paths: Vec<(String, String)> = Vec::new();
    for uri in uris {
        if !paths.iter().any(|(known, _)| known == uri) {
            paths.push((uri.clone(), crate::lsp::uri::loose_path(uri)));
        }
    }
    let mut unique: Vec<String> = Vec::new();
    for (_, path) in &paths {
        if !unique.contains(path) {
            unique.push(path.clone());
        }
    }
    let mut ignored_paths: HashSet<String> = HashSet::new();
    for batch in unique.chunks(50) {
        let mut command = crate::platform::command_async("git");
        command.arg("check-ignore").args(batch).current_dir(cwd).stdin(std::process::Stdio::null()).kill_on_drop(true);
        let Ok(Ok(output)) = tokio::time::timeout(std::time::Duration::from_millis(5000), crate::sandbox::helper_env::launch(&mut command).output()).await else { continue };
        if output.status.code() == Some(0) {
            ignored_paths.extend(String::from_utf8_lossy(&output.stdout).lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_string));
        }
    }
    paths.into_iter().filter(|(_, path)| ignored_paths.contains(path)).map(|(uri, _)| uri).collect()
}

fn as_location(value: &Value) -> Value {
    match value.get("targetUri") {
        Some(uri) if value.is_object() => json!({
            "uri": uri,
            "range": value.get("targetSelectionRange").filter(|range| truthy(range)).or_else(|| value.get("targetRange")).cloned().unwrap_or(Value::Null),
        }),
        _ => value.clone(),
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

fn uri_text(value: &Value) -> Option<&str> {
    value.get("uri").and_then(Value::as_str).filter(|uri| !uri.is_empty())
}

fn display_uri(uri: Option<&str>, cwd: &str) -> String {
    let Some(uri) = uri.filter(|uri| !uri.is_empty()) else {
        crate::skills::debug_log_at("WARN", "formatUri called with undefined URI - indicates malformed LSP server response");
        return "<unknown location>".into();
    };
    let mut path = uri.strip_prefix("file://").unwrap_or(uri).to_string();
    if crate::lsp::uri::drive_prefixed(&path) {
        path.remove(0);
    }
    path = crate::lsp::uri::decode_component(&path).unwrap_or(path);
    let relative = crate::ide::relative(Path::new(cwd), &path).replace('\\', "/");
    if relative.encode_utf16().count() < path.encode_utf16().count() && !relative.starts_with("../../") {
        return relative;
    }
    path.replace('\\', "/")
}

fn number(value: Option<&Value>) -> i64 {
    value.and_then(Value::as_i64).unwrap_or(0)
}

fn start_line(range: Option<&Value>) -> i64 {
    number(range.and_then(|range| range.pointer("/start/line"))) + 1
}

fn start_character(range: Option<&Value>) -> i64 {
    number(range.and_then(|range| range.pointer("/start/character"))) + 1
}

fn position_text(location: &Value, cwd: &str) -> String {
    let range = location.get("range");
    format!("{}:{}:{}", display_uri(location.get("uri").and_then(Value::as_str), cwd), start_line(range), start_character(range))
}

fn kind_name(kind: Option<&Value>) -> &'static str {
    const NAMES: [&str; 26] = [
        "File", "Module", "Namespace", "Package", "Class", "Method", "Property", "Field", "Constructor", "Enum",
        "Interface", "Function", "Variable", "Constant", "String", "Number", "Boolean", "Array", "Object", "Key",
        "Null", "EnumMember", "Struct", "Event", "Operator", "TypeParameter",
    ];
    match kind.and_then(Value::as_i64) {
        Some(kind @ 1..=26) => NAMES[kind as usize - 1],
        _ => "Unknown",
    }
}

use crate::util::plural_s as plural;

fn by_file<'a>(items: impl Iterator<Item = (&'a Value, Option<&'a str>)>, cwd: &str) -> Vec<(String, Vec<&'a Value>)> {
    let mut groups: Vec<(String, Vec<&'a Value>)> = Vec::new();
    for (item, uri) in items {
        let file = display_uri(uri, cwd);
        match groups.iter_mut().find(|(known, _)| *known == file) {
            Some((_, members)) => members.push(item),
            None => groups.push((file, vec![item])),
        }
    }
    groups
}

const NO_DEFINITION: &str = "No definition found. This may occur if the cursor is not on a symbol, or if the definition is in an external library not indexed by the LSP server.";
const NO_REFERENCES: &str = "No references found. This may occur if the symbol has no usages, or if the LSP server has not fully indexed the workspace.";
const NO_WORKSPACE_SYMBOLS: &str = "No symbols found in workspace. This may occur if the workspace is empty, or if the LSP server has not finished indexing the project.";

fn format_definition(result: &Value, cwd: &str) -> String {
    if !truthy(result) {
        return NO_DEFINITION.into();
    }
    let Some(items) = result.as_array() else {
        return format!("Defined in {}", position_text(&as_location(result), cwd));
    };
    let valid: Vec<Value> = items.iter().map(as_location).filter(|location| uri_text(location).is_some()).collect();
    match valid.len() {
        0 => NO_DEFINITION.into(),
        1 => format!("Defined in {}", position_text(&valid[0], cwd)),
        count => format!(
            "Found {count} definitions:\n{}",
            valid.iter().map(|location| format!("  {}", position_text(location, cwd))).collect::<Vec<_>>().join("\n")
        ),
    }
}

fn format_references(result: &Value, cwd: &str) -> String {
    let items = result.as_array().map(Vec::as_slice).unwrap_or_default();
    let valid: Vec<&Value> = items.iter().filter(|item| uri_text(item).is_some()).collect();
    match valid.len() {
        0 => NO_REFERENCES.into(),
        1 => format!("Found 1 reference:\n  {}", position_text(valid[0], cwd)),
        count => {
            let groups = by_file(valid.iter().map(|item| (*item, uri_text(item))), cwd);
            let mut lines = vec![format!("Found {count} references across {} files:", groups.len())];
            for (file, members) in groups {
                lines.push(format!("\n{file}:"));
                for member in members {
                    let range = member.get("range");
                    lines.push(format!("  Line {}:{}", start_line(range), start_character(range)));
                }
            }
            lines.join("\n")
        }
    }
}

fn hover_text(contents: Option<&Value>) -> Result<String, String> {
    let not_an_object = |value: &str| format!("{value} is not an Object. (evaluating '\"kind\" in e')");
    let contents = contents.ok_or_else(|| not_an_object("undefined"))?;
    match contents {
        Value::Array(items) => Ok(items
            .iter()
            .map(|item| item.as_str().map(str::to_string).unwrap_or_else(|| item.get("value").and_then(Value::as_str).unwrap_or_default().to_string()))
            .collect::<Vec<_>>()
            .join("\n\n")),
        Value::String(text) => Ok(text.clone()),
        Value::Object(_) => Ok(contents.get("value").and_then(Value::as_str).unwrap_or("undefined").to_string()),
        other => {
            let shown = if other.is_null() { "null".to_string() } else { other.to_string() };
            Err(not_an_object(&shown))
        }
    }
}

fn format_hover(result: &Value) -> Result<String, String> {
    if !truthy(result) {
        return Ok("No hover information available. This may occur if the cursor is not on a symbol, or if the LSP server has not fully indexed the file.".into());
    }
    let text = hover_text(result.get("contents"))?;
    Ok(match result.get("range").filter(|range| truthy(range)) {
        Some(range) => format!("Hover info at {}:{}:\n\n{text}", start_line(Some(range)), start_character(Some(range))),
        None => text,
    })
}

fn symbol_lines(symbol: &Value, depth: usize, out: &mut Vec<String>) {
    let mut line = format!(
        "{}{} ({})",
        "  ".repeat(depth),
        symbol.get("name").and_then(Value::as_str).unwrap_or("undefined"),
        kind_name(symbol.get("kind"))
    );
    if let Some(detail) = symbol.get("detail").and_then(Value::as_str).filter(|detail| !detail.is_empty()) {
        line.push_str(&format!(" {detail}"));
    }
    line.push_str(&format!(" - Line {}", start_line(symbol.get("range"))));
    out.push(line);
    for child in symbol.get("children").and_then(Value::as_array).into_iter().flatten() {
        symbol_lines(child, depth + 1, out);
    }
}

fn format_document_symbols(result: &Value, cwd: &str) -> String {
    let items = result.as_array().map(Vec::as_slice).unwrap_or_default();
    let Some(first) = items.first() else {
        return "No symbols found in document. This may occur if the file is empty, not supported by the LSP server, or if the server has not fully indexed the file.".into();
    };
    if first.get("location").is_some() {
        return format_workspace_symbols(result, cwd);
    }
    let mut lines = vec!["Document symbols:".to_string()];
    for symbol in items {
        symbol_lines(symbol, 0, &mut lines);
    }
    lines.join("\n")
}

fn symbol_uri(symbol: &Value) -> Option<&str> {
    symbol.get("location").and_then(uri_text)
}

fn format_workspace_symbols(result: &Value, cwd: &str) -> String {
    let items = result.as_array().map(Vec::as_slice).unwrap_or_default();
    let valid: Vec<&Value> = items.iter().filter(|item| symbol_uri(item).is_some()).collect();
    if valid.is_empty() {
        return NO_WORKSPACE_SYMBOLS.into();
    }
    let mut lines = vec![format!("Found {} {} in workspace:", valid.len(), plural(valid.len(), "symbol"))];
    for (file, members) in by_file(valid.iter().map(|item| (*item, symbol_uri(item))), cwd) {
        lines.push(format!("\n{file}:"));
        for member in members {
            let mut line = format!(
                "  {} ({}) - Line {}",
                member.get("name").and_then(Value::as_str).unwrap_or("undefined"),
                kind_name(member.get("kind")),
                start_line(member.pointer("/location/range"))
            );
            if let Some(container) = member.get("containerName").and_then(Value::as_str).filter(|name| !name.is_empty()) {
                line.push_str(&format!(" in {container}"));
            }
            lines.push(line);
        }
    }
    lines.join("\n")
}

fn call_item(item: &Value, cwd: &str) -> String {
    let name = item.get("name").and_then(Value::as_str).unwrap_or("undefined");
    let kind = kind_name(item.get("kind"));
    let Some(uri) = uri_text(item) else {
        crate::skills::debug_log_at("WARN", "formatCallHierarchyItem: CallHierarchyItem has undefined URI");
        return format!("{name} ({kind}) - <unknown location>");
    };
    let mut text = format!("{name} ({kind}) - {}:{}", display_uri(Some(uri), cwd), start_line(item.get("range")));
    if let Some(detail) = item.get("detail").and_then(Value::as_str).filter(|detail| !detail.is_empty()) {
        text.push_str(&format!(" [{detail}]"));
    }
    text
}

fn format_prepare(result: &Value, cwd: &str) -> String {
    let items = result.as_array().map(Vec::as_slice).unwrap_or_default();
    match items {
        [] => "No call hierarchy item found at this position".into(),
        [item] => format!("Call hierarchy item: {}", call_item(item, cwd)),
        _ => {
            let mut lines = vec![format!("Found {} call hierarchy items:", items.len())];
            lines.extend(items.iter().map(|item| format!("  {}", call_item(item, cwd))));
            lines.join("\n")
        }
    }
}

fn format_calls(result: &Value, cwd: &str, incoming: bool) -> String {
    let items = result.as_array().map(Vec::as_slice).unwrap_or_default();
    if items.is_empty() {
        return if incoming {
            "No incoming calls found (nothing calls this function)".into()
        } else {
            "No outgoing calls found (this function calls nothing)".into()
        };
    }
    let (end, direction, label) = if incoming { ("from", "incoming", "calls at") } else { ("to", "outgoing", "called from") };
    let mut lines = vec![format!("Found {} {direction} {}:", items.len(), plural(items.len(), "call"))];
    let ends: Vec<(&Value, Option<&str>)> = items
        .iter()
        .filter(|item| {
            let present = item.get(end).is_some_and(truthy);
            if !present {
                crate::skills::debug_log_at("WARN", &format!(
                    "format{}CallsResult: CallHierarchy{}Call has undefined {end} field",
                    if incoming { "Incoming" } else { "Outgoing" },
                    if incoming { "Incoming" } else { "Outgoing" },
                ));
            }
            present
        })
        .map(|item| (item, item.get(end).and_then(|other| other.get("uri")).and_then(Value::as_str)))
        .collect();
    for (file, members) in by_file(ends.into_iter(), cwd) {
        lines.push(format!("\n{file}:"));
        for member in members {
            let other = &member[end];
            let mut line = format!(
                "  {} ({}) - Line {}",
                other.get("name").and_then(Value::as_str).unwrap_or("undefined"),
                kind_name(other.get("kind")),
                start_line(other.get("range"))
            );
            if let Some(ranges) = member.get("fromRanges").and_then(Value::as_array).filter(|ranges| !ranges.is_empty()) {
                let at: Vec<String> = ranges
                    .iter()
                    .map(|range| format!("{}:{}", number(range.pointer("/start/line")) + 1, number(range.pointer("/start/character")) + 1))
                    .collect();
                line.push_str(&format!(" [{label}: {}]", at.join(", ")));
            }
            lines.push(line);
        }
    }
    lines.join("\n")
}

fn count_symbols(items: &[Value]) -> usize {
    items.len()
        + items
            .iter()
            .filter_map(|item| item.get("children").and_then(Value::as_array).filter(|children| !children.is_empty()))
            .map(|children| count_symbols(children))
            .sum::<usize>()
}

fn distinct<'a>(uris: impl Iterator<Item = Option<&'a str>>) -> usize {
    uris.flatten().collect::<HashSet<_>>().len()
}

fn summarize(operation: &str, result: &Value, cwd: &str) -> Result<(String, usize, usize), String> {
    let list = || result.as_array().map(Vec::as_slice).unwrap_or_default();
    match operation {
        "goToDefinition" | "goToImplementation" => {
            let locations: Vec<Value> = match result {
                Value::Array(items) => items.iter().map(as_location).collect(),
                value if truthy(value) => vec![as_location(value)],
                _ => Vec::new(),
            };
            let invalid = locations.iter().filter(|location| uri_text(location).is_none()).count();
            if invalid > 0 {
                crate::skills::debug_log_at("ERROR", &format!(
                    "LSP server returned {invalid} location(s) with undefined URI for {operation} on {cwd}. This indicates malformed data from the LSP server."
                ));
            }
            let valid: Vec<&Value> = locations.iter().filter(|location| uri_text(location).is_some()).collect();
            Ok((format_definition(result, cwd), valid.len(), distinct(valid.iter().map(|location| uri_text(location)))))
        }
        "findReferences" => {
            let valid: Vec<&Value> = list().iter().filter(|item| uri_text(item).is_some()).collect();
            Ok((format_references(result, cwd), valid.len(), distinct(valid.iter().map(|item| uri_text(item)))))
        }
        "hover" => {
            let found = usize::from(truthy(result));
            Ok((format_hover(result)?, found, found))
        }
        "documentSymbol" => {
            let items = list();
            let count = match items.first() {
                Some(first) if first.get("range").is_some() => count_symbols(items),
                _ => items.len(),
            };
            Ok((format_document_symbols(result, cwd), count, usize::from(!items.is_empty())))
        }
        "workspaceSymbol" => {
            let valid: Vec<&Value> = list().iter().filter(|item| symbol_uri(item).is_some()).collect();
            Ok((format_workspace_symbols(result, cwd), valid.len(), distinct(valid.iter().map(|item| symbol_uri(item)))))
        }
        "prepareCallHierarchy" => {
            let items = list();
            Ok((format_prepare(result, cwd), items.len(), distinct(items.iter().map(uri_text))))
        }
        "incomingCalls" | "outgoingCalls" => {
            let incoming = operation == "incomingCalls";
            let end = if incoming { "from" } else { "to" };
            let items = list();
            Ok((format_calls(result, cwd, incoming), items.len(), distinct(items.iter().map(|item| item.get(end).and_then(uri_text)))))
        }
        _ => Ok((String::new(), 0, 0)),
    }
}

fn display_path(raw: &str, cwd: &Path) -> String {
    let absolute = crate::node_path::resolve_from(&cwd.to_string_lossy(), raw);
    let relative = crate::ide::relative(cwd, &absolute);
    if !relative.is_empty() && !relative.starts_with("..") {
        return relative;
    }
    if let Some(home) = crate::platform::home_dir() {
        let home = home.to_string_lossy().into_owned();
        if let Some(rest) = raw.strip_prefix(&format!("{home}/")) {
            return format!("~/{rest}");
        }
    }
    raw.to_string()
}

fn symbol_at(path: &str, line: i64, character: i64) -> Option<String> {
    use std::io::Read;
    let mut buffer = vec![0u8; SYMBOL_PEEK];
    let mut file = std::fs::File::open(path).ok()?;
    let mut read = 0;
    while read < SYMBOL_PEEK {
        match file.read(&mut buffer[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(_) => return None,
        }
    }
    let text = String::from_utf8_lossy(&buffer[..read]);
    let lines: Vec<&str> = text.split('\n').collect();
    let index = usize::try_from(line).ok().filter(|index| *index < lines.len())?;
    if read == SYMBOL_PEEK && index == lines.len() - 1 {
        return None;
    }
    let units: Vec<u16> = lines[index].encode_utf16().collect();
    let at = usize::try_from(character).ok().filter(|at| *at < units.len())?;
    let word = |unit: u16| unit < 128 && (unit as u8 as char).is_ascii_alphanumeric() || matches!(unit, 0x5F | 0x24 | 0x27 | 0x21);
    let operator = |unit: u16| matches!(unit, 0x2B | 0x2D | 0x2A | 0x2F | 0x25 | 0x26 | 0x7C | 0x5E | 0x7E | 0x3C | 0x3E | 0x3D);
    let class: &dyn Fn(u16) -> bool = if word(units[at]) {
        &word
    } else if operator(units[at]) {
        &operator
    } else {
        return None;
    };
    let mut start = at;
    while start > 0 && class(units[start - 1]) {
        start -= 1;
    }
    let mut end = at + 1;
    while end < units.len() && class(units[end]) {
        end += 1;
    }
    let symbol = String::from_utf16_lossy(&units[start..end]);
    Some(if symbol.chars().count() <= 30 { symbol } else { format!("{}\u{2026}", symbol.chars().take(29).collect::<String>()) })
}

pub fn use_line(input: &Value, cwd: &Path, verbose: bool) -> String {
    let Some(operation) = input.get("operation").and_then(Value::as_str).filter(|operation| !operation.is_empty()) else {
        return String::new();
    };
    let file = input.get("filePath").and_then(Value::as_str).filter(|path| !path.is_empty());
    let shown = |path: &str| if verbose { path.to_string() } else { display_path(path, cwd) };
    let positional = matches!(operation, "goToDefinition" | "findReferences" | "hover" | "goToImplementation");
    if let (true, Some(path), Some(line), Some(character)) =
        (positional, file, input.get("line").and_then(Value::as_i64), input.get("character").and_then(Value::as_i64))
    {
        let absolute = crate::node_path::resolve_from(&cwd.to_string_lossy(), path);
        return match symbol_at(&absolute, line - 1, character - 1) {
            Some(symbol) => format!("operation: \"{operation}\", symbol: \"{symbol}\", in: \"{}\"", shown(path)),
            None => format!("operation: \"{operation}\", file: \"{}\", position: {line}:{character}", shown(path)),
        };
    }
    let mut parts = vec![format!("operation: \"{operation}\"")];
    if let Some(path) = file {
        parts.push(format!("file: \"{}\"", shown(path)));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_and_references_read_like_the_reference() {
        let cwd = "/w";
        let one = json!([{"uri": "file:///w/src/a.ts", "range": {"start": {"line": 4, "character": 2}, "end": {"line": 4, "character": 5}}}]);
        assert_eq!(summarize("goToDefinition", &one, cwd).unwrap(), ("Defined in src/a.ts:5:3".into(), 1, 1));
        let link = json!({"targetUri": "file:///w/b.ts", "targetRange": {"start": {"line": 0, "character": 0}}, "targetSelectionRange": {"start": {"line": 1, "character": 1}}});
        assert_eq!(format_definition(&link, cwd), "Defined in b.ts:2:2");
        assert_eq!(summarize("goToDefinition", &json!([]), cwd).unwrap(), (NO_DEFINITION.into(), 0, 0));
        let refs = json!([
            {"uri": "file:///w/a.ts", "range": {"start": {"line": 0, "character": 0}}},
            {"uri": "file:///w/b.ts", "range": {"start": {"line": 9, "character": 4}}},
            {"uri": "file:///w/a.ts", "range": {"start": {"line": 2, "character": 1}}},
        ]);
        assert_eq!(
            summarize("findReferences", &refs, cwd).unwrap(),
            ("Found 3 references across 2 files:\n\na.ts:\n  Line 1:1\n  Line 3:2\n\nb.ts:\n  Line 10:5".into(), 3, 2)
        );
        assert_eq!(display_uri(Some("file:///elsewhere/x.ts"), cwd), "/elsewhere/x.ts");
    }

    #[test]
    fn hover_symbols_and_calls() {
        let hover = json!({"contents": {"kind": "markdown", "value": "```ts\nfoo(): void\n```"}, "range": {"start": {"line": 1, "character": 3}}});
        assert_eq!(format_hover(&hover).unwrap(), "Hover info at 2:4:\n\n```ts\nfoo(): void\n```");
        assert!(format_hover(&json!("nope")).unwrap_err().contains("is not an Object"));
        let symbols = json!([{"name": "A", "kind": 5, "detail": "class", "range": {"start": {"line": 0}}, "children": [{"name": "m", "kind": 6, "range": {"start": {"line": 1}}}]}]);
        assert_eq!(summarize("documentSymbol", &symbols, "/w").unwrap(), ("Document symbols:\nA (Class) class - Line 1\n  m (Method) - Line 2".into(), 2, 1));
        let calls = json!([{"from": {"name": "main", "kind": 12, "uri": "file:///w/m.ts", "range": {"start": {"line": 3}}}, "fromRanges": [{"start": {"line": 4, "character": 2}}]}]);
        assert_eq!(
            summarize("incomingCalls", &calls, "/w").unwrap(),
            ("Found 1 incoming call:\n\nm.ts:\n  main (Function) - Line 4 [calls at: 5:3]".into(), 1, 1)
        );
        let workspace = json!([{"name": "foo", "kind": 12, "location": {"uri": "file:///w/a.ts", "range": {"start": {"line": 0}}}, "containerName": "mod"}]);
        assert_eq!(summarize("workspaceSymbol", &workspace, "/w").unwrap(), ("Found 1 symbol in workspace:\n\na.ts:\n  foo (Function) - Line 1 in mod".into(), 1, 1));
    }
}
