use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Map, Value};

use super::{Runtime, ToolDef, ToolOutput};

pub const NAME: &str = "SendUserMessage";
pub const ALIAS: &str = "Brief";

const BRIEF_PROMPT: &str = "Send a message the user will read. Text outside this tool is visible in the detail view, but most won't open it \u{2014} the answer lives here.\n\n`message` supports markdown. `attachments` accepts two forms per entry: a file path string (absolute or cwd-relative) for a file you can read here \u{2014} images, diffs, logs \u{2014} or the exact {file_uuid, file_name, size, is_image} object a device tool like `attach_file` returned to you. Use the path form when the file is on your working filesystem; use the object form when the user's device already uploaded the file and handed you a reference \u{2014} pass that object through verbatim, don't try to path it.\n\n`status` labels intent: 'normal' when replying to what they just asked; 'proactive' when you're initiating \u{2014} a scheduled task finished, a blocker surfaced during background work, you need input on something they haven't asked about. Set it honestly; downstream routing uses it.";
const VERBATIM_PROMPT: &str = "Send a message the user will read verbatim. Use this for content they need to see exactly as written between tool calls \u{2014} a generated code snippet, a specific value, a direct reply to something they asked mid-task. Don't use it for routine narration of what you're about to do, or for your final answer \u{2014} normal text reaches them for those.";
const MESSAGE_DESCRIPTION: &str = "The message for the user. Supports markdown formatting.";

static OPT_IN: AtomicBool = AtomicBool::new(false);

pub fn entitled() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_BRIEF")
        || matches!(crate::config::growthbook_feature("tengu_kairos_brief"), Some(Value::Bool(true)))
}

fn pewter_owl(key: &str) -> bool {
    if let Some(value) = crate::env_registry::env_tri("CLAUDE_CODE_PEWTER_OWL") {
        return value;
    }
    if !crate::transcript::interactive() {
        return false;
    }
    let pinned = crate::config::growthbook_feature("tengu_pewter_owl_model")
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default();
    if !pinned.is_empty() {
        return false;
    }
    matches!(crate::config::growthbook_feature(&format!("tengu_{key}")), Some(Value::Bool(true)))
}

pub fn brief_mode() -> bool {
    (OPT_IN.load(Ordering::Relaxed) && entitled()) || pewter_owl("pewter_owl_brief")
}

pub fn set_opt_in(value: bool) {
    OPT_IN.store(value && entitled(), Ordering::Relaxed);
}

pub fn opted_in() -> bool {
    OPT_IN.load(Ordering::Relaxed)
}

fn verbatim_tool() -> bool {
    match crate::env_registry::env_tri("CLAUDE_CODE_PEWTER_OWL_TOOL") {
        Some(value) => value,
        None => pewter_owl("pewter_owl_tool"),
    }
}

pub fn enabled() -> bool {
    brief_mode() || verbatim_tool()
}

pub fn opt_in_at_launch(brief_flag: bool, tools_arg: Option<&str>, interactive: bool, default_view: Option<&str>) {
    let env = crate::env_registry::env_bool("CLAUDE_CODE_BRIEF");
    if (brief_flag || env) && entitled() {
        OPT_IN.store(true, Ordering::Relaxed);
    }
    let named = tools_arg.is_some_and(|arg| arg.split([',', ' ']).map(str::trim).any(|name| name == NAME || name == ALIAS));
    if named && !verbatim_tool() && entitled() {
        OPT_IN.store(true, Ordering::Relaxed);
    }
    if interactive && !OPT_IN.load(Ordering::Relaxed) && default_view == Some("chat") && entitled() {
        OPT_IN.store(true, Ordering::Relaxed);
    }
}

pub fn def() -> ToolDef {
    let brief = brief_mode();
    let input_schema = if brief {
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "message": {"description": MESSAGE_DESCRIPTION, "type": "string"},
                "attachments": {
                    "description": "Optional attachments for the user to see alongside your message. Each entry is either a file path (absolute or relative to cwd) for a file you can read locally, or a pre-resolved {file_uuid, file_name, size, is_image} object you obtained from a device tool such as attach_file.",
                    "type": "array",
                    "items": {
                        "anyOf": [
                            {"type": "string"},
                            {
                                "description": "A file already uploaded to the filestore (e.g. by the device attach_file tool). Passed through without local stat or upload.",
                                "type": "object",
                                "properties": {
                                    "file_uuid": {"type": "string"},
                                    "file_name": {"type": "string"},
                                    "size": {"type": "number"},
                                    "is_image": {"type": "boolean"},
                                    "media_type": {"type": "string"}
                                },
                                "required": ["file_uuid", "file_name", "size", "is_image"],
                                "additionalProperties": false
                            }
                        ]
                    }
                },
                "status": {
                    "description": "Use 'proactive' when you're surfacing something the user hasn't asked for and needs to see now \u{2014} task completion while they're away, a blocker you hit, an unsolicited status update. Use 'normal' when replying to something the user just said.",
                    "type": "string",
                    "enum": ["normal", "proactive"]
                }
            },
            "required": ["message", "status"],
            "additionalProperties": false
        })
    } else {
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "message": {"description": MESSAGE_DESCRIPTION, "type": "string"}
            },
            "required": ["message"],
            "additionalProperties": false
        })
    };
    ToolDef {
        name: NAME.into(),
        description: if brief { BRIEF_PROMPT } else { VERBATIM_PROMPT }.into(),
        input_schema,
        defer_loading: false,
    }
}

pub async fn execute(rt: &Runtime, input: &Value) -> ToolOutput {
    let message = input.get("message").and_then(Value::as_str).unwrap_or_default().to_string();
    let sent_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let attachments: Vec<Value> = if brief_mode() {
        input.get("attachments").and_then(Value::as_array).cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut result = Map::new();
    result.insert("message".into(), json!(message));
    if attachments.is_empty() {
        result.insert("sentAt".into(), json!(sent_at));
        let mut out = ToolOutput::ok("Message delivered to user.");
        out.result = Some(Value::Object(result));
        return out;
    }
    if let Some(refusal) = attachments.iter().filter_map(Value::as_str).find_map(|raw| super::user_files::refusal(rt, raw)) {
        return ToolOutput::err(refusal);
    }
    let records = super::user_files::resolve(rt, &attachments, super::user_files::lane(), false).await;
    let (content, failed) = result_text(&records);
    result.insert("attachments".into(), Value::Array(records.into_iter().map(Value::Object).collect()));
    result.insert("sentAt".into(), json!(sent_at));
    let mut out = ToolOutput::ok(content);
    out.is_error = failed;
    out.result = Some(Value::Object(result));
    out
}

fn result_text(records: &[super::user_files::Attachment]) -> (String, bool) {
    use super::user_files::{entities, escaped, failure_reason, plural, scaled_note, temporary_note};
    let shown: Vec<super::user_files::Attachment> = records
        .iter()
        .map(|record| {
            let mut record = record.clone();
            if let Some(text) = record.get("path").and_then(Value::as_str).map(entities) {
                record.insert("path".into(), json!(text));
            }
            if let Some(text) = record.get("upload_error").and_then(Value::as_str).map(escaped) {
                record.insert("upload_error".into(), json!(text));
            }
            record
        })
        .collect();
    let failed: Vec<super::user_files::Attachment> =
        shown.iter().filter(|record| record.contains_key("upload_error")).cloned().collect();
    let included = shown.len() - failed.len();
    let mut tail = if included == 0 {
        String::new()
    } else {
        format!(" ({included} {} included)", plural(included, "attachment", "attachments"))
    };
    if let Some(note) = scaled_note(&shown) {
        tail.push('\n');
        tail.push_str(&note);
    }
    if failed.is_empty() {
        return (format!("Message delivered to user.{tail}"), false);
    }
    let rows: Vec<String> = failed
        .iter()
        .map(|record| {
            format!(
                "  {}: {}",
                record.get("path").and_then(Value::as_str).unwrap_or_default(),
                failure_reason(record)
            )
        })
        .collect();
    (
        format!(
            "Message delivered to user.{tail}\n{} {} could NOT be delivered:\n{}\nTell the user the {} not delivered and why.{}",
            failed.len(),
            plural(failed.len(), "attachment", "attachments"),
            rows.join("\n"),
            plural(failed.len(), "attachment was", "attachments were"),
            temporary_note(&failed)
        ),
        true,
    )
}
