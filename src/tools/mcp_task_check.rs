use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};

use super::{Runtime, ToolOutput};
use crate::api::ToolDef;
use crate::mcp::tasks::{ask, Asked};

pub const NAME: &str = "McpTaskCheck";

const PROMPT: &str = "Asks the MCP server one time for the status of a background MCP task, also of one that was stopped. Use it only when the user asks about the task: how it is going, whether it has finished, or whether a stop worked. Never use it to wait for a task or to poll it: the result comes in a task notification.";

const REUSE: Duration = Duration::from_secs(30);

const LIMIT: usize = 3;

pub fn checks_since_user(messages: &[crate::api::Message], task_id: &str) -> usize {
    use crate::api::ContentBlock;
    let mut ids = std::collections::HashSet::new();
    let mut count = 0;
    for message in messages {
        if message.role == "user" && is_user_prompt(&message.content) {
            count = 0;
        }
        for block in &message.content {
            match block {
                ContentBlock::ToolUse { id, name, input } if name == NAME && input.get("task_id").and_then(Value::as_str) == Some(task_id) => {
                    ids.insert(id.as_str());
                }
                ContentBlock::ToolResult { tool_use_id, .. } if ids.contains(tool_use_id.as_str()) => count += 1,
                _ => {}
            }
        }
    }
    count
}

fn is_user_prompt(content: &[crate::api::ContentBlock]) -> bool {
    content.iter().any(|block| match block {
        crate::api::ContentBlock::Text { text, .. } => {
            let text = text.trim_start();
            !text.is_empty() && !text.starts_with("<system-reminder>") && !text.starts_with("<task-notification>")
        }
        _ => false,
    })
}

pub fn enabled() -> bool {
    crate::mcp::modern::tasks_enabled() && !crate::config::bare_session() && crate::config::growthbook_feature("tengu_fuzzy_teapot") == Some(Value::Bool(true))
}

pub fn def() -> ToolDef {
    ToolDef {
        name: NAME.into(),
        description: PROMPT.into(),
        input_schema: json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": { "task_id": { "description": "The id of the background task, the same as for TaskStop.", "type": "string" } },
            "required": ["task_id"],
            "additionalProperties": false,
        }),
        defer_loading: true,
    }
}

pub fn search_hint() -> &'static str {
    "get the status of a background MCP task"
}

struct Reused {
    at: Instant,
    answer: (String, Option<String>),
    following: bool,
}

static ANSWERS: LazyLock<Mutex<HashMap<String, HashMap<String, Reused>>>> = LazyLock::new(Default::default);

fn follower_line(follower: &str) -> &'static str {
    match follower {
        "this_session" => "The result comes in a task notification, as the tool result that started the task says.",
        "nobody" => "The task was stopped here or its end was already reported, so no notification will come.",
        _ => "This session is not following the task now, so a notification may not come.",
    }
}

fn status_words(status: &str) -> &'static str {
    match status {
        "working" => "is still running",
        "input_required" => "is waiting for input from the user",
        "completed" => "has completed",
        "failed" => "has failed",
        _ => "was cancelled",
    }
}

fn message(outcome: &Asked, follower: &str, task_id: &str, ago_seconds: u64) -> (String, bool) {
    match outcome {
        Asked::UnknownId => (format!("Task {task_id} cannot be checked: this conversation does not hold a server's id for a background MCP task with that id."), true),
        Asked::PlainCall => (format!("Task {task_id} is an MCP tool call that is still running in the background. Its server gives no status for it. What the tool result that moved it to the background says about its result still holds. Tell the user, and do not check again unless they ask again."), false),
        Asked::EndedHere => (format!("Task {task_id} is not running here any more. Its task notification, or the result of its stop, says what is known."), false),
        Asked::Unreachable => (format!("The status of task {task_id} is not known: its server is not connected or gave no usable answer (the user may need to sign in to it again). {} Tell the user, and do not check again unless they ask again.", follower_line(follower)), true),
        Asked::UnknownToServer => {
            let line = if follower == "this_session" { "A task notification comes once the outcome is known or the task is given up." } else { follower_line(follower) };
            (format!("The status of task {task_id} is not known: the server rejected the task's id, which normally means that it no longer knows the task. {line} Tell the user, and do not check again unless they ask again."), true)
        }
        Asked::Refused => (format!("The status of task {task_id} is not known: this session has an MCP server with the same name as the task's server, but it is configured differently from the one the task started on, so Claude Code does not send it the task's id. {} Tell the user, and do not check again unless they ask again.", follower_line(follower)), true),
        Asked::Answered { status, note } => {
            let unfollowed = follower != "this_session" && matches!(status.as_str(), "working" | "input_required");
            let ago = if ago_seconds > 0 { format!(" (its answer of {ago_seconds} s ago; it is asked at most once in 30 s)") } else { String::new() };
            let note = match note {
                Some(note) => format!(" {note}\n"),
                None => " ".to_string(),
            };
            let cancel = if unfollowed { " If it was stopped, the server has not cancelled it so far: a cancel can take time, and a server can ignore it." } else { "" };
            (format!("The server says that task {task_id} {}{ago}.{note}{}{cancel} Tell the user, and do not check again unless they ask again.", status_words(status), follower_line(follower)), false)
        }
    }
}

pub async fn execute(rt: &Runtime, input: &Value, messages: &[crate::api::Message]) -> ToolOutput {
    let Some(task_id) = input.get("task_id").and_then(Value::as_str) else {
        return ToolOutput::err("The required parameter `task_id` is missing");
    };
    if checks_since_user(messages, task_id) >= LIMIT {
        let mut output = ToolOutput::err_bare(format!("Task {task_id} was not checked: you have checked it enough times since the user last wrote. Do not check it or wait for it. Go on with other work, or end your turn."));
        output.summary = None;
        return output;
    }
    let Ok(session_id) = rt.current_conversation_id() else {
        let mut output = ToolOutput::err_bare(format!("This session cannot check tasks now, so the status of task {task_id} is not known."));
        output.summary = None;
        return output;
    };
    let following = crate::mcp::tasks::follows(&session_id, task_id);
    let reused = {
        let answers = ANSWERS.lock();
        answers.get(&session_id).and_then(|tasks| tasks.get(task_id))
            .filter(|kept| kept.following == following && kept.at.elapsed() < REUSE)
            .map(|kept| (kept.at.elapsed().as_secs(), kept.answer.clone()))
    };
    let (outcome, follower, ago) = match reused {
        Some((ago, (status, note))) => (Asked::Answered { status, note }, if following { "this_session" } else { "nobody" }, ago),
        _ => {
            let (outcome, follows) = ask(&session_id, task_id).await;
            let follower = if follows { "this_session" } else if matches!(outcome, Asked::UnknownId) { "nobody_now" } else { "nobody" };
            if let Asked::Answered { status, note } = &outcome {
                ANSWERS.lock().entry(session_id).or_default().insert(task_id.to_string(), Reused {
                    at: Instant::now(), answer: (status.clone(), note.clone()), following: follows,
                });
            } else if let Some(tasks) = ANSWERS.lock().get_mut(&session_id) {
                tasks.remove(task_id);
            }
            (outcome, follower, 0)
        }
    };
    let (text, is_error) = message(&outcome, follower, task_id, ago);
    let mut output = if is_error { ToolOutput::err_bare(text) } else { ToolOutput::ok(text) };
    output.summary = None;
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ContentBlock, Message};

    fn check(id: &str, task: &str) -> Message {
        Message { role: "assistant".into(), content: vec![ContentBlock::ToolUse { id: id.into(), name: NAME.into(), input: json!({"task_id": task}) }], ..Message::user("") }
    }

    fn result(id: &str) -> Message {
        Message::user_blocks(vec![ContentBlock::tool_result(id, "ok", false)])
    }

    #[test]
    fn the_user_writing_resets_the_count() {
        let mut history = vec![Message::user("start")];
        for n in 0..3 {
            history.push(check(&format!("t{n}"), "ka"));
            history.push(result(&format!("t{n}")));
        }
        assert_eq!(checks_since_user(&history, "ka"), 3);
        assert_eq!(checks_since_user(&history, "kb"), 0);
        history.push(Message::user("how is it going?"));
        assert_eq!(checks_since_user(&history, "ka"), 0);
        history.push(check("t9", "ka"));
        history.push(result("t9"));
        assert_eq!(checks_since_user(&history, "ka"), 1);
    }

    #[test]
    fn notifications_and_reminders_are_not_the_user() {
        let history = vec![check("a", "ka"), result("a"), Message::user("<task-notification>x</task-notification>"), Message::user("<system-reminder>y</system-reminder>")];
        assert_eq!(checks_since_user(&history, "ka"), 1);
    }
}
