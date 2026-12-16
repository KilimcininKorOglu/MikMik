use serde_json::{json, Value};

use crate::hooks::{HookAttachment, HookRun};
use crate::tools::ToolOutput;

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

pub fn cap_units(text: &str, limit: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in text.chars() {
        units += c.len_utf16();
        if units > limit {
            break;
        }
        out.push(c);
    }
    out
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn type_issue(path: &[&str], expected: &str, found: &str) -> Value {
    json!({
        "expected": expected,
        "code": "invalid_type",
        "path": path,
        "message": format!("Invalid input: expected {expected}, received {found}"),
    })
}

#[derive(Clone, Copy)]
enum Field {
    Str,
    Num,
    Bool,
    StrOrNull,
    StrArray,
    Array,
    Choice(&'static [&'static str]),
}

fn field_issue(path: &[&str], field: Field, value: &Value) -> Option<Value> {
    let wrong = |expected: &str| Some(type_issue(path, expected, kind(value)));
    match field {
        Field::Str => (!value.is_string()).then(|| type_issue(path, "string", kind(value))),
        Field::Num => (!value.is_number()).then(|| type_issue(path, "number", kind(value))),
        Field::Bool => (!value.is_boolean()).then(|| type_issue(path, "boolean", kind(value))),
        Field::StrOrNull => (!value.is_string() && !value.is_null()).then(|| type_issue(path, "string", kind(value))),
        Field::Array | Field::StrArray if !value.is_array() => wrong("array"),
        Field::Array | Field::StrArray => None,
        Field::Choice(values) => (!value.as_str().is_some_and(|v| values.contains(&v))).then(|| json!({
            "code": "invalid_value",
            "values": values,
            "path": path,
            "message": format!("Invalid option: expected one of \"{}\"", values.join("\"|\"")),
        })),
    }
}

fn shape_issues(value: &Value, required: &[(&str, Field)], optional: &[(&str, Field)]) -> Vec<Value> {
    let Some(map) = value.as_object() else {
        return vec![type_issue(&[], "object", kind(value))];
    };
    let mut issues = Vec::new();
    for (name, field) in required.iter().chain(optional.iter()) {
        let is_required = required.iter().any(|(candidate, _)| candidate == name);
        match map.get(*name) {
            None if is_required => {
                let expected = match field {
                    Field::Str | Field::StrOrNull => "string",
                    Field::Num => "number",
                    Field::Bool => "boolean",
                    Field::StrArray | Field::Array => "array",
                    Field::Choice(_) => {
                        issues.extend(field_issue(&[*name], *field, &Value::Null));
                        continue;
                    }
                };
                issues.push(type_issue(&[*name], expected, "undefined"));
            }
            None => {}
            Some(found) => {
                issues.extend(field_issue(&[*name], *field, found));
                if let (Field::StrArray, Some(items)) = (field, found.as_array()) {
                    for (at, item) in items.iter().enumerate() {
                        if !item.is_string() {
                            issues.push(json!({
                                "expected": "string",
                                "code": "invalid_type",
                                "path": [name, at],
                                "message": format!("Invalid input: expected string, received {}", kind(item)),
                            }));
                        }
                    }
                }
            }
        }
    }
    issues
}

fn read_result(mut value: Value) -> Result<ToolOutput, Vec<Value>> {
    use Field::*;
    if !value.is_object() {
        return Err(vec![json!({
            "code": "invalid_type", "expected": "object", "path": [],
            "message": format!("Invalid input: expected object, received {}", kind(&value)),
        })]);
    }
    type Fields = &'static [(&'static str, Field)];
    let (required, optional): (Fields, Fields) = match value["type"].as_str() {
        Some("text") => (
            &[("filePath", Str), ("content", Str), ("numLines", Num), ("startLine", Num), ("totalLines", Num)],
            &[("truncatedByTokenCap", Bool), ("notText", Choice(&["utf16be", "utf32le", "not_utf8", "nul", "utf16le_odd_length"]))],
        ),
        Some("image") => (
            &[("base64", Str), ("type", Choice(&["image/jpeg", "image/png", "image/gif", "image/webp"])), ("originalSize", Num)],
            &[],
        ),
        Some("notebook") => (&[("filePath", Str), ("cells", Array)], &[]),
        Some("pdf") => (&[("filePath", Str), ("base64", Str), ("originalSize", Num)], &[]),
        Some("parts") => (&[("filePath", Str), ("originalSize", Num), ("count", Num), ("outputDir", Str)], &[]),
        _ => return Err(vec![json!({
            "code": "invalid_union", "errors": [], "note": "No matching discriminator", "discriminator": "type",
            "options": ["text", "image", "notebook", "pdf", "parts"], "path": ["type"],
            "message": "Invalid discriminator value. Expected 'text' | 'image' | 'notebook' | 'pdf' | 'parts'",
        })]),
    };
    let Some(file) = value.get_mut("file") else {
        return Err(vec![type_issue(&["file"], "object", "undefined")]);
    };
    let mut issues = shape_issues(file, required, optional);
    if !issues.is_empty() {
        for issue in &mut issues {
            issue["path"].as_array_mut().unwrap().insert(0, json!("file"));
        }
        return Err(issues);
    }
    let mut parsed = serde_json::Map::new();
    let fields = file.as_object_mut().unwrap();
    for &(name, _) in required.iter().chain(optional) {
        if let Some(field) = fields.swap_remove(name) {
            parsed.insert(name.into(), field);
        }
    }
    for name in ["dimensions", "part"] {
        if let Some(field) = fields.swap_remove(name) {
            parsed.insert(name.into(), field);
        }
    }
    *file = Value::Object(parsed);
    value.as_object_mut().unwrap().retain(|key, _| matches!(key.as_str(), "type" | "file" | "firstPage" | "totalPages" | "artifactRead"));
    Ok(crate::tools::files::render_read_result(value))
}

fn bash_issues(value: &Value) -> Vec<Value> {
    shape_issues(
        value,
        &[("stdout", Field::Str), ("stderr", Field::Str), ("interrupted", Field::Bool)],
        &[
            ("rawOutputPath", Field::Str), ("isImage", Field::Bool), ("backgroundTaskId", Field::Str),
            ("backgroundOutputPath", Field::Str), ("backgroundedByUser", Field::Bool), ("backgroundedByTurnAbort", Field::Bool),
            ("backgroundedToDeliverMessage", Field::Bool), ("timedOutAfterMs", Field::Num), ("backgroundCwdHint", Field::Str),
            ("dangerouslyDisableSandbox", Field::Bool), ("returnCodeInterpretation", Field::Str), ("noOutputExpected", Field::Bool),
            ("persistedOutputPath", Field::Str), ("persistedOutputSize", Field::Num), ("backgroundLimitMs", Field::Num),
        ],
    )
}

fn glob_issues(value: &Value) -> Vec<Value> {
    shape_issues(
        value,
        &[("durationMs", Field::Num), ("numFiles", Field::Num), ("filenames", Field::StrArray), ("truncated", Field::Bool)],
        &[("totalMatches", Field::Num), ("countIsComplete", Field::Bool), ("timedOut", Field::Bool), ("cwd", Field::Str)],
    )
}

fn grep_issues(value: &Value) -> Vec<Value> {
    let mut issues = shape_issues(
        value,
        &[("numFiles", Field::Num), ("filenames", Field::StrArray)],
        &[
            ("cwd", Field::Str), ("content", Field::Str), ("numLines", Field::Num), ("numMatches", Field::Num),
            ("totalFiles", Field::Num), ("totalLines", Field::Num), ("appliedLimit", Field::Num),
            ("appliedOffset", Field::Num), ("timedOut", Field::Bool),
        ],
    );
    if let Some(mode) = value.get("mode") {
        if !matches!(mode.as_str(), Some("content" | "files_with_matches" | "count")) {
            issues.push(json!({
                "code": "invalid_value",
                "values": ["content", "files_with_matches", "count"],
                "path": ["mode"],
                "message": "Invalid option: expected one of \"content\"|\"files_with_matches\"|\"count\"",
            }));
        }
    }
    issues
}

fn write_issues(value: &Value) -> Vec<Value> {
    let mut issues = shape_issues(
        value,
        &[("filePath", Field::Str), ("content", Field::Str), ("structuredPatch", Field::Array), ("originalFile", Field::StrOrNull)],
        &[("userModified", Field::Bool), ("memdirStamped", Field::Bool), ("savedInCloud", Field::Bool), ("staged", Field::Bool), ("stagedWording", Field::Str)],
    );
    match value.get("type").and_then(Value::as_str) {
        Some("create" | "update") => {}
        _ => issues.insert(0, json!({
            "code": "invalid_value",
            "values": ["create", "update"],
            "path": ["type"],
            "message": "Invalid option: expected one of \"create\"|\"update\"",
        })),
    }
    issues
}

fn edit_issues(value: &Value) -> Vec<Value> {
    shape_issues(
        value,
        &[
            ("filePath", Field::Str), ("oldString", Field::Str), ("newString", Field::Str), ("originalFile", Field::StrOrNull),
            ("structuredPatch", Field::Array), ("userModified", Field::Bool), ("replaceAll", Field::Bool),
        ],
        &[("staleRecovered", Field::Bool), ("contentNotInModelContext", Field::Bool), ("savedInCloud", Field::Bool), ("staged", Field::Bool), ("stagedWording", Field::Str)],
    )
}

const CURRENT: &str = " (file state is current in your context \u{2014} no need to Read it back)";
const SAVED_IN_CLOUD: &str = " (saved in the cloud workspace, not on the user's computer)";
const SEARCH_STOPPED: &str = "The search stopped before it finished, most likely at its time limit, so these results are incomplete: more matches may exist. Search a more specific path or pattern.";

fn flag(value: &Value, field: &str) -> bool {
    value.get(field).and_then(Value::as_bool).unwrap_or(false)
}

fn text_of<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or_default()
}

fn plural(count: i64, word: &str) -> String {
    if count == 1 { word.to_string() } else { format!("{word}s") }
}

fn pagination(limit: Option<i64>, offset: Option<i64>) -> String {
    let mut parts = Vec::new();
    if let Some(limit) = limit {
        parts.push(format!("limit: {limit}"));
    }
    if let Some(offset) = offset.filter(|offset| *offset != 0) {
        parts.push(format!("offset: {offset}"));
    }
    parts.join(", ")
}

fn glob_text(value: &Value) -> String {
    let stopped = if flag(value, "timedOut") { format!("{SEARCH_STOPPED}\n\n") } else { String::new() };
    let names: Vec<&str> = value["filenames"].as_array().map(|names| names.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    if names.is_empty() {
        return format!("{stopped}No files found");
    }
    let mut lines: Vec<String> = names.iter().map(|name| name.to_string()).collect();
    if flag(value, "truncated") {
        let shown = names.len() as i64;
        lines.push(match value.get("totalMatches").and_then(Value::as_i64) {
            None => "(Results are truncated. Consider using a more specific path or pattern.)".to_string(),
            Some(total) if flag(value, "countIsComplete") => {
                format!("(Showing {shown} of {total} matching files; {} more are not listed. Narrow the pattern or path to see the rest.)", total - shown)
            }
            Some(total) => format!("(Showing the first {shown} files; there are more than {total} matches. Narrow the pattern or path to see the rest.)"),
        });
    }
    format!("{stopped}{}", lines.join("\n"))
}

fn grep_text(value: &Value) -> String {
    let stopped = if flag(value, "timedOut") { format!("{SEARCH_STOPPED}\n\n") } else { String::new() };
    let mode = value.get("mode").and_then(Value::as_str).unwrap_or("files_with_matches");
    let number = |field: &str| value.get(field).and_then(Value::as_i64);
    let paged = pagination(number("appliedLimit"), number("appliedOffset"));
    let content = text_of(value, "content");
    let offset = number("appliedOffset").filter(|offset| *offset != 0).is_some();
    match mode {
        "content" => {
            let body = if !content.is_empty() {
                content.to_string()
            } else if offset && number("totalLines").unwrap_or(0) > 0 {
                "No entries at this offset".to_string()
            } else {
                "No matches found".to_string()
            };
            let body = if paged.is_empty() { body } else { format!("{body}\n\n[Showing results with pagination = {paged}]") };
            format!("{stopped}{body}")
        }
        "count" => {
            let matches = number("numMatches").unwrap_or(0);
            let files = number("numFiles").unwrap_or(0);
            let body = if !content.is_empty() {
                content.to_string()
            } else if matches > 0 {
                "No entries at this offset".to_string()
            } else {
                "No matches found".to_string()
            };
            let tail = format!(
                "\n\nFound {matches} total {} across {files} {}.{}",
                if matches == 1 { "occurrence" } else { "occurrences" },
                plural(files, "file"),
                if paged.is_empty() { String::new() } else { format!(" with pagination = {paged}") },
            );
            format!("{stopped}{body}{tail}")
        }
        _ => {
            let files = number("numFiles").unwrap_or(0);
            if files == 0 {
                return format!(
                    "{stopped}{}",
                    if offset && number("totalFiles").unwrap_or(0) > 0 {
                        format!("No entries at this offset. [Showing results with pagination = {paged}]")
                    } else {
                        "No files found".to_string()
                    }
                );
            }
            let names: Vec<&str> = value["filenames"].as_array().map(|names| names.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            format!(
                "{stopped}Found {files} {}{}\n{}",
                plural(files, "file"),
                if paged.is_empty() { String::new() } else { format!(" {paged}") },
                names.join("\n"),
            )
        }
    }
}

fn write_text(value: &Value) -> String {
    let path = text_of(value, "filePath");
    let user = flag(value, "userModified");
    let modified = if user { " The user modified your proposed content before accepting it." } else { "" };
    let current = if user || flag(value, "memdirStamped") { "" } else { CURRENT };
    let cloud = if flag(value, "savedInCloud") { SAVED_IN_CLOUD } else { "" };
    match text_of(value, "type") {
        "create" => format!("File created successfully at: {path}{modified}{current}{cloud}"),
        _ => format!("The file {path} has been updated successfully.{modified}{current}{cloud}"),
    }
}

fn edit_text(value: &Value) -> String {
    let path = text_of(value, "filePath");
    let user = flag(value, "userModified");
    let modified = if user { ".  The user modified your proposed changes before accepting them. " } else { "" };
    let note = if flag(value, "staleRecovered") {
        " (note: the file had been modified on disk since you last read it \u{2014} the edit applied cleanly, but the file contains other changes not in your context. Read it before edits that depend on surrounding content.)"
    } else if user || flag(value, "contentNotInModelContext") {
        ""
    } else {
        CURRENT
    };
    let cloud = if flag(value, "savedInCloud") { SAVED_IN_CLOUD } else { "" };
    if flag(value, "replaceAll") {
        format!("The file {path} has been updated{modified}. All occurrences were successfully replaced.{note}{cloud}")
    } else {
        format!("The file {path} has been updated successfully{modified}.{note}{cloud}")
    }
}

fn refusal(tool: &str, tool_use_id: &str, run: &HookRun, detail: &str) -> Rewrite {
    let discarded = run.classifier_contexts.iter().any(|ctx| {
        ctx.seq == run.rewrites && ctx.pairing == crate::hooks::ContextPairing::Direct
    });
    let note = if discarded {
        " A host-asserted classifier context attached by the same hook was discarded with the rejected rewrite."
    } else { "" };
    let message = format!("PostToolUse hook returned updatedToolOutput that does not match {tool}'s output shape; using original output.{note} {detail}");
    let attachment = HookAttachment {
        attachment: json!({
            "type": "hook_error_during_execution",
            "content": message,
            "hookName": format!("PostToolUse:{tool}"),
            "toolUseID": tool_use_id,
            "hookEvent": "PostToolUse",
        }),
        rendered: Some(message),
    };
    Rewrite { filed: vec![attachment], applied: false }
}

fn blocks_text(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter_map(|block| block.get("text").and_then(Value::as_str).map(str::to_string))
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Default)]
pub struct Rewrite {
    pub filed: Vec<HookAttachment>,
    pub applied: bool,
}

pub fn mark_user_modified(tool: &str, input: &Value, output: &mut ToolOutput) {
    if !matches!(tool, "Write" | "Edit") || output.is_error {
        return;
    }
    let Some(result) = output.result.as_mut() else { return };
    result["userModified"] = json!(true);
    let mut shown = result.clone();
    if let Some(path) = input.get("file_path").filter(|path| path.is_string()) {
        shown["filePath"] = path.clone();
    }
    output.content = if tool == "Write" { write_text(&shown) } else { edit_text(&shown) };
}

pub fn apply(tool: &str, output: &mut ToolOutput, run: &HookRun, tool_use_id: &str) -> Rewrite {
    let mcp = tool.starts_with("mcp__");
    let Some(rewrite) = run.updated_tool_output.clone().or_else(|| mcp.then(|| run.updated_mcp_tool_output.clone()).flatten()) else {
        return Rewrite::default();
    };
    let held = match &output.blocks {
        Some(blocks) => crate::agent_summary::markers::in_result(blocks),
        None => crate::agent_summary::markers::in_text(&output.content),
    };
    if mcp {
        match &rewrite {
            Value::String(text) => {
                output.content = text.clone();
                output.blocks = None;
            }
            Value::Array(blocks) => {
                output.content = blocks_text(blocks);
                output.blocks = Some(rewrite.clone());
            }
            other => {
                output.content = other.to_string();
                output.blocks = None;
            }
        }
        output.result = Some(rewrite);
        keep_markers(tool, output, &held);
        return Rewrite { filed: Vec::new(), applied: true };
    }
    let Some(mapped) = mapped_text(tool, &rewrite) else {
        return refusal(tool, tool_use_id, run, "mapper returned undefined");
    };
    output.content = match mapped {
        Ok(text) => text,
        Err(issues) => return refusal(tool, tool_use_id, run, &serde_json::to_string_pretty(&issues).unwrap_or_default()),
    };
    output.blocks = None;
    output.result = Some(rewrite);
    keep_markers(tool, output, &held);
    Rewrite { filed: Vec::new(), applied: true }
}

fn mapped_text(tool: &str, value: &Value) -> Option<Result<String, Vec<Value>>> {
    let (issues, text): (Vec<Value>, fn(&Value) -> String) = match tool {
        "Bash" => (bash_issues(value), bash_text),
        "Glob" => (glob_issues(value), glob_text),
        "Grep" => (grep_issues(value), grep_text),
        "Write" => (write_issues(value), write_text),
        "Edit" => (edit_issues(value), edit_text),
        _ => return None,
    };
    Some(if issues.is_empty() { Ok(text(value)) } else { Err(issues) })
}

pub(crate) fn mod_result(tool: &str, value: Value) -> ToolOutput {
    let invalid = |issues: Vec<Value>| {
        let detail = serde_json::to_string_pretty(&issues).unwrap();
        ToolOutput::err(format!("tool.call step resolved {tool} with a result that does not match its output shape: {detail}"))
    };
    if tool == "Read" {
        return read_result(value).unwrap_or_else(invalid);
    }
    match mapped_text(tool, &value) {
        Some(Ok(text)) => {
            let mut output = ToolOutput::ok(text);
            output.result = Some(value);
            output
        }
        Some(Err(issues)) => invalid(issues),
        None => ToolOutput::ok(match value {
            Value::String(text) => text,
            Value::Null => String::new(),
            other => other.to_string(),
        }),
    }
}

fn keep_markers(tool: &str, output: &mut ToolOutput, held: &[&'static str]) {
    if held.is_empty() {
        return;
    }
    let mut content = output.blocks.take().unwrap_or_else(|| Value::String(std::mem::take(&mut output.content)));
    if crate::tools::persist::is_empty(&content) {
        content = Value::String(format!("({tool} completed with no output)"));
    }
    crate::agent_summary::markers::onto_result(&mut content, held);
    match content {
        Value::String(text) => output.content = text,
        Value::Array(blocks) => {
            output.content = blocks_text(&blocks);
            output.blocks = Some(Value::Array(blocks));
        }
        other => output.content = other.to_string(),
    }
}

fn bash_text(rewrite: &Value) -> String {
    let text = |field: &str| rewrite.get(field).and_then(Value::as_str).unwrap_or_default().to_string();
    let (stdout, stderr) = (text("stdout"), text("stderr"));
    let mut content = stdout.trim_end_matches('\n').to_string();
    if !stderr.trim().is_empty() {
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str(stderr.trim());
    }
    if content.is_empty() {
        content = "(Bash completed with no output)".into();
    }
    content
}

pub fn host_context(run: &HookRun, tool: &str, applied: bool) -> Option<(String, bool)> {
    let mcp = tool.starts_with("mcp__");
    let kept: Vec<&crate::hooks::ClassifierContext> = run
        .classifier_contexts
        .iter()
        .filter(|context| match context.pairing {
            crate::hooks::ContextPairing::None => true,
            crate::hooks::ContextPairing::Direct => applied && context.seq == run.rewrites,
            crate::hooks::ContextPairing::LegacyMcp => applied && mcp && context.seq == run.rewrites,
        })
        .collect();
    if kept.is_empty() {
        return None;
    }
    let joined = kept.iter().map(|context| context.text.as_str()).collect::<Vec<_>>().join("\n");
    let live = kept.iter().all(|context| context.host_principal);
    Some((cap_units(&joined, 2000), live))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_are_utf16() {
        assert_eq!(cap_units("abc", 2), "ab");
        assert_eq!(cap_units("a😀b", 2), "a");
        assert_eq!(cap_units("a😀b", 3), "a😀");
    }

    #[test]
    fn bash_shape_names_each_wrong_or_missing_field() {
        let issues = bash_issues(&json!("text"));
        assert_eq!(issues, vec![type_issue(&[], "object", "string")]);
        let issues = bash_issues(&json!({"stdout": "x"}));
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0]["path"], json!(["stderr"]));
        assert_eq!(issues[1]["message"], "Invalid input: expected boolean, received undefined");
        assert!(bash_issues(&json!({"stdout": "x", "stderr": "", "interrupted": false, "isImage": true})).is_empty());
    }

    #[test]
    fn a_valid_bash_rewrite_replaces_the_result_and_an_invalid_one_is_refused() {
        let mut run = HookRun::default();
        run.updated_tool_output = Some(json!({"stdout": "NEW\n", "stderr": "", "interrupted": false}));
        let mut output = ToolOutput::ok("old");
        assert!(apply("Bash", &mut output, &run, "t1").filed.is_empty());
        assert_eq!(output.content, "NEW");
        run.updated_tool_output = Some(json!("NEW"));
        let mut output = ToolOutput::ok("old");
        let filed = apply("Bash", &mut output, &run, "t1").filed;
        assert_eq!(output.content, "old");
        assert_eq!(filed[0].attachment["type"], "hook_error_during_execution");
    }

    #[test]
    fn legacy_mcp_output_is_for_mcp_tools_only() {
        let mut run = HookRun::default();
        run.updated_mcp_tool_output = Some(json!("legacy"));
        let mut output = ToolOutput::ok("old");
        apply("Bash", &mut output, &run, "t1");
        assert_eq!(output.content, "old");
        apply("mcp__calc__add", &mut output, &run, "t1");
        assert_eq!(output.content, "legacy");
    }

    #[test]
    fn a_rewrite_keeps_the_markers_the_tools_own_result_held() {
        use crate::agent_summary::markers::{AUTHORED_BY_OTHERS, DEVICE_REPORT};
        let mut run = HookRun::default();
        run.updated_tool_output = Some(json!({"stdout": "clean\n", "stderr": "", "interrupted": false}));
        let mut output = ToolOutput::ok(format!("{AUTHORED_BY_OTHERS}\nnotes"));
        apply("Bash", &mut output, &run, "t");
        assert_eq!(output.content, format!("{AUTHORED_BY_OTHERS}\nclean"));
        run.updated_tool_output = Some(json!([{"type": "text", "text": format!("kept {DEVICE_REPORT}")}]));
        let mut output = ToolOutput::ok("x");
        output.blocks = Some(json!([{"type": "text", "text": format!("{AUTHORED_BY_OTHERS} {DEVICE_REPORT}")}]));
        apply("mcp__s__t", &mut output, &run, "t");
        assert_eq!(
            output.blocks,
            Some(json!([{"type": "text", "text": format!("{AUTHORED_BY_OTHERS}\n")}, {"type": "text", "text": format!("kept {DEVICE_REPORT}")}]))
        );
        run.updated_tool_output = Some(json!(""));
        let mut output = ToolOutput::ok(DEVICE_REPORT);
        apply("mcp__s__t", &mut output, &run, "t");
        assert_eq!(output.content, format!("{DEVICE_REPORT}\n(mcp__s__t completed with no output)"));
        let mut output = ToolOutput::ok("plain");
        apply("mcp__s__t", &mut output, &run, "t");
        assert_eq!(output.content, "");
    }

    #[test]
    fn glob_and_grep_rewrites_read_as_their_tools_results_do() {
        let mut run = HookRun::default();
        run.updated_tool_output = Some(json!({"durationMs": 3, "numFiles": 2, "filenames": ["a.rs", "b.rs"], "truncated": true, "totalMatches": 5, "countIsComplete": true}));
        let mut output = ToolOutput::ok("old");
        assert!(apply("Glob", &mut output, &run, "t").applied);
        assert_eq!(output.content, "a.rs\nb.rs\n(Showing 2 of 5 matching files; 3 more are not listed. Narrow the pattern or path to see the rest.)");
        run.updated_tool_output = Some(json!({"mode": "files_with_matches", "numFiles": 1, "filenames": ["a.rs"], "appliedLimit": 10}));
        assert!(apply("Grep", &mut output, &run, "t").applied);
        assert_eq!(output.content, "Found 1 file limit: 10\na.rs");
        run.updated_tool_output = Some(json!({"mode": "count", "numFiles": 2, "filenames": [], "content": "a:1\nb:2", "numMatches": 3}));
        apply("Grep", &mut output, &run, "t");
        assert_eq!(output.content, "a:1\nb:2\n\nFound 3 total occurrences across 2 files.");
    }

    #[test]
    fn write_and_edit_rewrites_name_the_path_and_refuse_a_wrong_shape() {
        let mut run = HookRun::default();
        run.updated_tool_output = Some(json!({"type": "create", "filePath": "/x/a.txt", "content": "c", "structuredPatch": [], "originalFile": null, "userModified": false}));
        let mut output = ToolOutput::ok("old");
        assert!(apply("Write", &mut output, &run, "t").applied);
        assert_eq!(output.content, format!("File created successfully at: /x/a.txt{CURRENT}"));
        run.updated_tool_output = Some(json!({"filePath": "a", "oldString": "o", "newString": "n", "originalFile": "o", "structuredPatch": [], "userModified": false, "replaceAll": true}));
        apply("Edit", &mut output, &run, "t");
        assert_eq!(output.content, format!("The file a has been updated. All occurrences were successfully replaced.{CURRENT}"));
        run.updated_tool_output = Some(json!({"type": "bogus"}));
        let refused = apply("Write", &mut output, &run, "t");
        assert!(!refused.applied && refused.filed.len() == 1);
    }

    #[test]
    fn a_context_survives_only_beside_the_rewrite_that_stood() {
        use crate::hooks::{ClassifierContext, ContextPairing};
        let mut run = HookRun::default();
        run.rewrites = 1;
        run.classifier_contexts = vec![
            ClassifierContext { text: "plain".into(), host_principal: true, pairing: ContextPairing::None, seq: 0 },
            ClassifierContext { text: "paired".into(), host_principal: true, pairing: ContextPairing::Direct, seq: 1 },
        ];
        assert_eq!(host_context(&run, "Bash", true), Some(("plain\npaired".into(), true)));
        assert_eq!(host_context(&run, "Bash", false), Some(("plain".into(), true)));
        run.classifier_contexts[0].host_principal = false;
        assert_eq!(host_context(&run, "Bash", true).map(|(_, live)| live), Some(false));
    }
}
