use crate::util::ValueExt;
use std::io::{Read, Seek, SeekFrom};

use serde_json::{json, Value};

use super::super::{ControlError, Ctx, HandlerResult, Reply, Request};
use super::fail;

const OUTPUT_TAIL: u64 = 8192;

pub async fn stop_task(ctx: Ctx, request: Request) -> HandlerResult {
    let Some(id) = request.str_at("task_id") else {
        return fail("stop_task: task_id must be a string");
    };
    let output = crate::tools::session::task_stop(&ctx.rt, &json!({ "task_id": id })).await;
    if output.is_error && !output.content.starts_with("No task found with ID") {
        return fail(output.content);
    }
    Ok(Reply::body(json!({})))
}

pub async fn background_tasks(_ctx: Ctx, request: Request) -> HandlerResult {
    match request.get("tool_use_id") {
        None | Some(Value::Null) => {}
        Some(Value::String(id)) if id.is_empty() => {}
        Some(Value::String(id)) => {
            return Ok(Reply::body(json!({ "backgrounded": crate::tools::bash::background_foreground_command(id) })));
        }
        Some(_) => return fail("background_tasks: tool_use_id must be a string"),
    }
    crate::tools::bash::background_foreground_commands();
    Ok(Reply::body(json!({})))
}

pub async fn get_task_output(ctx: Ctx, request: Request) -> HandlerResult {
    let Some(id) = request.str_at("task_id") else {
        return fail("get_task_output: task_id must be a string");
    };
    const NOT_FOUND: &str = "get_task_output: no shell or Monitor task with that task_id in this session";
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-') {
        return fail(NOT_FOUND);
    }
    if ctx.rt.running_tasks().iter().any(|task| task.task_id == id && task.task_type == "local_agent") {
        return fail(NOT_FOUND);
    }
    let dir = ctx.rt.tasks_dir();
    let path = crate::platform::canonicalize(&dir).unwrap_or(dir).join(format!("{id}.output"));
    let read = tokio::task::spawn_blocking(move || -> Result<Option<(Vec<u8>, u64)>, String> {
        let Some(file) = open_task_output(&path)? else { return Ok(None) };
        Ok(output_tail(file))
    })
    .await
    .unwrap_or(Ok(None));
    let read = match read {
        Ok(read) => read,
        Err(message) => return fail(message),
    };
    let Some((tail, total)) = read else {
        return fail(NOT_FOUND);
    };
    Ok(Reply::body(json!({
        "output": String::from_utf8_lossy(&tail),
        "total_bytes": total,
        "truncated": (tail.len() as u64) < total,
    })))
}

fn output_tail(mut file: std::fs::File) -> Option<(Vec<u8>, u64)> {
    let total = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(total.saturating_sub(OUTPUT_TAIL))).ok()?;
    let mut tail = Vec::new();
    file.take(OUTPUT_TAIL).read_to_end(&mut tail).ok()?;
    Some((tail, total))
}

fn open_task_output(path: &std::path::Path) -> Result<Option<std::fs::File>, String> {
    use crate::platform::{MetadataExt, OpenOptionsExt};
    let refuse = |why: &str| -> String {
        let message = format!("task output swap refused ({why}): {}", path.display());
        crate::skills::debug_log_at("ERROR", &message);
        message
    };
    let leaf = match crate::platform::lstat(path) {
        Ok(leaf) => leaf,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if leaf.file_type().is_symlink() {
        let registered = crate::tools::bash::linked_output(path);
        if registered.is_none() || std::fs::read_link(path).ok() != registered {
            return Err(refuse("output is an unregistered symlink made during this session"));
        }
        return match std::fs::File::open(path) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        };
    }
    if leaf.is_file() && leaf.nlink() == 0 {
        return Ok(None);
    }
    if !leaf.is_file() || leaf.nlink() != 1 {
        return Err(refuse("not a regular nlink-1 file"));
    }
    let file = match std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(refuse("open refused a swapped path")),
    };
    let opened = crate::platform::fstat(&file).map_err(|error| error.to_string())?;
    let recorded = crate::tools::bash::output_identity(path);
    if !opened.is_file()
        || opened.nlink() != 1
        || (opened.dev(), opened.ino()) != (leaf.dev(), leaf.ino())
        || recorded.is_some_and(|identity| identity != (opened.dev(), opened.ino()))
    {
        return Err(refuse("output file identity changed"));
    }
    Ok(Some(file))
}

pub async fn send_task_message(_ctx: Ctx, request: Request) -> HandlerResult {
    Err(unsupported(&request))
}

pub async fn start_shell_task(_ctx: Ctx, request: Request) -> HandlerResult {
    Err(unsupported(&request))
}

fn unsupported(request: &Request) -> ControlError {
    ControlError::unsupported(request.str_at("subtype").unwrap_or("undefined"))
}

const PREFETCH_USAGE: &str = "prefetch_attachments: files must be a list of at most 16 { file_uuid: UUID, file_size?: number }, issued_at a number (epoch milliseconds), and only_these, if present, a boolean";

fn uuid_of(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    uuid::Uuid::parse_str(text).ok().filter(|_| text.len() == 36).map(|_| text.to_ascii_lowercase())
}

pub async fn prefetch_attachments(_ctx: Ctx, request: Request) -> HandlerResult {
    let files = request.array_at("files").filter(|files| files.len() <= 16);
    let issued_at = request.get("issued_at").filter(|value| value.is_number());
    let only_these = request.get("only_these");
    let (Some(files), Some(_)) = (files, issued_at) else {
        return fail(PREFETCH_USAGE);
    };
    if only_these.is_some_and(|value| !value.is_null() && !value.is_boolean()) {
        return fail(PREFETCH_USAGE);
    }
    for file in files {
        let object = file.as_object();
        let valid = uuid_of(object.and_then(|file| file.get("file_uuid"))).is_some()
            && object.and_then(|file| file.get("file_size")).is_none_or(Value::is_number);
        if !valid {
            return fail(PREFETCH_USAGE);
        }
    }
    Ok(Reply::body(json!({ "accepted": 0 })))
}

pub async fn mcp_tasks_changed(_ctx: Ctx, _request: Request) -> HandlerResult {
    Ok(Reply::ack())
}

pub async fn set_attached_project(_ctx: Ctx, request: Request) -> HandlerResult {
    let project = request.get("project_uuid").unwrap_or(&Value::Null);
    if !project.is_null() && uuid_of(Some(project)).is_none() {
        return fail("set_attached_project: project_uuid must be a UUID or null");
    }
    if !request.contains_key("project_uuid") {
        return fail("set_attached_project: project_uuid must be a UUID or null");
    }
    fail("set_attached_project: this session does not read its Project through the service that hosts it")
}

pub async fn get_spend_tags(_ctx: Ctx, request: Request) -> HandlerResult {
    if request.get("search").is_some_and(|value| !value.is_string())
        || request.get("required_spend_tags").is_some_and(|value| !value.is_boolean())
    {
        return fail("get_spend_tags: malformed request");
    }
    fail("get_spend_tags: this session does not offer tags")
}

pub async fn set_spend_tags(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = match request.get("spend_tags") {
        Some(Value::Null) => true,
        Some(Value::String(tags)) => {
            tags.split(',').enumerate().all(|(index, pair)| {
                index < 5 && pair.split_once(':').is_some_and(|(key, value)| lower_uuid(key) && lower_uuid(value))
            })
        }
        _ => false,
    };
    if !valid {
        return fail("set_spend_tags: spend_tags must be null or up to five lowercase key_uuid:value_uuid pairs joined by commas");
    }
    fail("set_spend_tags: this session has no connection to the service that hosts sessions, and no panel that offers tags, so its tags were not changed")
}

#[tokio::test]
async fn spend_tags_without_a_panel_refuse_valid_updates_and_reject_six_pairs() {
    let ctx = Ctx {
        rt: std::sync::Arc::new(crate::tools::Runtime::for_test(&std::env::temp_dir())),
        session: Default::default(), request_id: "tags".into(), cancel: Default::default(),
    };
    let query = get_spend_tags(ctx.clone(), Request::new()).await.unwrap_err();
    assert_eq!(query.message, "get_spend_tags: this session does not offer tags");
    let id = "8c627fb9-d9c9-4c2e-9aae-5663c15f5670";
    let pair = format!("{id}:{id}");
    let update = |value| set_spend_tags(ctx.clone(), Request::from_iter([("spend_tags".into(), value)]));
    for tags in [Value::Null, Value::String([pair.as_str(); 5].join(","))] {
        assert!(update(tags).await.unwrap_err().message.contains("no panel that offers tags"));
    }
    for tags in [Value::String([pair.as_str(); 6].join(",")), Value::String(pair.to_uppercase())] {
        assert!(update(tags).await.unwrap_err().message.contains("up to five lowercase"));
    }
}

fn lower_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}
