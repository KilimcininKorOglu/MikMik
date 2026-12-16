use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::tools::Runtime;

pub struct Meta {
    pub process_id: String,
    pub hook_name: String,
    pub hook_event: &'static str,
    pub command: String,
    pub plugin_id: Option<String>,
    pub tool_name: Option<String>,
}

struct Finished {
    meta: Meta,
    stdout: String,
    stderr: String,
    exit_code: i32,
}

static FINISHED: Mutex<Vec<Finished>> = Mutex::new(Vec::new());

pub fn finish(meta: Meta, stdout: String, stderr: String, exit_code: i32) {
    FINISHED.lock().unwrap_or_else(|error| error.into_inner()).push(Finished { meta, stdout, stderr, exit_code });
}

static RUNTIME: Mutex<Option<Arc<Runtime>>> = Mutex::new(None);
static STREAMING_INPUT: AtomicBool = AtomicBool::new(false);

pub fn bind(rt: Arc<Runtime>, streaming_input: bool) {
    *RUNTIME.lock().unwrap_or_else(|error| error.into_inner()) = Some(rt);
    STREAMING_INPUT.store(streaming_input, Ordering::Relaxed);
}

pub(crate) fn bound_runtime() -> Option<Arc<Runtime>> {
    RUNTIME.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

pub fn rewake_backgrounds() -> bool {
    crate::transcript::interactive() || STREAMING_INPUT.load(Ordering::Relaxed)
}

pub struct Rewake {
    pub hook_name: String,
    pub message: Option<String>,
    pub summary: Option<String>,
}

pub fn rewake(hook: Rewake, exit_code: i32, stdout: &str, stderr: &str) {
    if exit_code != 2 {
        return;
    }
    let Some(rt) = RUNTIME.lock().unwrap_or_else(|error| error.into_inner()).clone() else { return };
    let heading = hook.message.unwrap_or_else(|| format!("Stop hook blocking error from command \"{}\":", hook.hook_name));
    let summary = hook.summary.unwrap_or_else(|| "Stop hook feedback".to_string());
    let output = if stderr.is_empty() { stdout } else { stderr };
    let text = format!(
        "<task-notification>\n<summary>{summary}</summary>\n</task-notification>\n<system-reminder>\n{heading} {output}\n</system-reminder>"
    );
    rt.push_notification(text, json!({"kind": "task-notification", "producer": "session-task"}));
}

fn response_of(stdout: &str) -> Value {
    let whole = stdout.trim();
    if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(whole) {
        return value;
    }
    whole.lines().rev()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .find(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn feedback(event: &str, code: i32, stderr: &str) -> Option<String> {
    (code == 2 && !stderr.trim().is_empty()).then(|| {
        format!("{event} hook ran in the background and exited with code 2, so it didn't block anything. Its stderr: {}", stderr.trim())
    })
}

pub(crate) struct StartOutput {
    command: Option<String>,
    plugin: Option<String>,
    success: bool,
    texts: Vec<String>,
}

fn response_texts(response: &Value) -> impl Iterator<Item = &str> {
    [response["systemMessage"].as_str(), response.pointer("/hookSpecificOutput/additionalContext").and_then(Value::as_str)]
        .into_iter().flatten().filter(|text| !text.is_empty())
}

impl StartOutput {
    pub(crate) fn from_attachment(item: &Value) -> Option<Self> {
        if item["hookEvent"] != "SessionStart" { return None; }
        let mut command = None;
        let texts = match item["type"].as_str()? {
            "hook_additional_context" => item["content"].as_array()?.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            "hook_success" => item["content"].as_str().filter(|s| !s.is_empty()).map(str::to_owned).into_iter().collect(),
            "async_hook_response" => {
                command = item["command"].as_str().map(str::to_owned);
                response_texts(&item["response"]).map(str::to_owned).collect()
            }
            _ => return None,
        };
        Some(Self { command, plugin: item["pluginId"].as_str().map(str::to_owned), success: item["exitCode"] == 0, texts })
    }

    pub(crate) fn repeated(history: &[Self], item: &Value) -> bool {
        if item["hookEvent"] != "SessionStart" || response_texts(&item["response"]).next().is_none() { return false; }
        for old in history.iter().rev() {
            if old.command.is_some() && (old.command.as_deref() != item["command"].as_str() || old.plugin.as_deref() != item["pluginId"].as_str()) { continue; }
            if !old.texts.is_empty() {
                return response_texts(&item["response"]).all(|text| old.texts.iter().any(|prior| prior == text));
            }
            if old.command.is_some() && old.success { return false; }
        }
        false
    }
}

#[test]
fn repeated_session_start_respects_the_command_and_plugin() {
    let mut item = json!({"type":"async_hook_response", "hookEvent":"SessionStart", "command":"A", "pluginId":"a", "response":{"systemMessage":"ready"}});
    let history = [StartOutput::from_attachment(&item).unwrap()];
    assert!(StartOutput::repeated(&history, &item));
    item["pluginId"] = json!("b");
    assert!(!StartOutput::repeated(&history, &item));
    item["pluginId"] = json!("a");
    item["command"] = json!("B");
    assert!(!StartOutput::repeated(&history, &item));
}

fn context_response(event: &str, code: i32, stdout: &str) -> (Value, bool) {
    let mut response = response_of(stdout);
    if event != "SessionStart" || code != 0 || response["suppressOutput"] == true
        || response.get("systemMessage").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        || response.pointer("/hookSpecificOutput/additionalContext").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
        return (response, false);
    }
    let mut text = stdout.trim();
    if response["async"] == true {
        text = text.split_once('\n').map_or("", |(_, body)| body.trim());
    }
    if text.is_empty() || text.starts_with('{') { return (response, false); }
    let mut context = String::new();
    let mut units = 0;
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > 10_000 {
            context.push_str("\n[The hook printed more than is shown here.]");
            break;
        }
        context.push(ch);
    }
    response["hookSpecificOutput"] = json!({"hookEventName":"SessionStart", "additionalContext": context});
    (response, true)
}

fn rendered_context(hook: &str, plain: bool, text: &str) -> String {
    if plain { format!("{hook} hook success: {text}") } else { text.to_owned() }
}

#[test]
fn async_hook_response_prefixes_only_plain_success() {
    let (response, plain) = context_response("SessionStart", 0, "  plain output\n");
    let text = response["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert_eq!(rendered_context("SessionStart:startup", plain, text), "SessionStart:startup hook success: plain output");
    for (event, code) in [("SessionStart", 1), ("PostToolUse", 0)] {
        assert_eq!(context_response(event, code, "plain output"), (json!({}), false));
    }
    assert!(!context_response("SessionStart", 0, r#"{"suppressOutput":true}"#).1);
}

pub fn take() -> Vec<(Value, Vec<String>)> {
    let finished = std::mem::take(&mut *FINISHED.lock().unwrap_or_else(|error| error.into_inner()));
    finished
        .into_iter()
        .map(|item| {
            let (response, plain) = context_response(item.meta.hook_event, item.exit_code, &item.stdout);
            let mut texts = Vec::new();
            texts.extend(feedback(item.meta.hook_event, item.exit_code, &item.stderr));
            if let Some(text) = response.get("systemMessage").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                texts.push(text.to_string());
            }
            if let Some(text) = response.pointer("/hookSpecificOutput/additionalContext").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                texts.push(rendered_context(&item.meta.hook_name, plain, text));
            }
            let mut attachment = json!({
                "type": "async_hook_response",
                "processId": item.meta.process_id,
                "hookName": item.meta.hook_name,
                "hookEvent": item.meta.hook_event,
                "toolName": item.meta.tool_name,
                "response": response,
                "stdout": item.stdout,
                "stderr": item.stderr,
                "exitCode": item.exit_code,
            });
            if plain { attachment["isPlainOutput"] = json!(true); }
            if item.meta.hook_event == "SessionStart" {
                attachment["command"] = Value::String(item.meta.command);
                if let Some(plugin_id) = item.meta.plugin_id { attachment["pluginId"] = Value::String(plugin_id); }
            }
            (attachment, texts)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_background_exit_two_forwards_stderr_to_the_model() {
        assert!(feedback("PostToolUse", 2, "rerun tests\n").unwrap().ends_with("rerun tests"));
        for code in [0, 1, 126, 127] {
            assert_eq!(feedback("PostToolUse", code, "diagnostics"), None);
        }
    }

    #[test]
    fn the_answer_is_the_json_object_the_hook_printed() {
        assert_eq!(response_of(" {\"systemMessage\":\"a\"}\n"), json!({"systemMessage": "a"}));
        assert_eq!(response_of("noise\n{\"x\":1}\n"), json!({"x": 1}));
        assert_eq!(response_of("plain"), json!({}));
    }

    #[test]
    fn a_finished_hook_leaves_its_texts_once() {
        let meta = Meta { process_id: "async_hook_1".into(), hook_name: "PostToolUse:Bash".into(), hook_event: "PostToolUse", command: "run".into(), plugin_id: None, tool_name: Some("Bash".into()) };
        finish(meta, "{\"systemMessage\":\"s\",\"hookSpecificOutput\":{\"additionalContext\":\"c\"}}".into(), String::new(), 0);
        let taken = take();
        let ours = taken.iter().find(|(attachment, _)| attachment["processId"] == "async_hook_1").expect("delivered");
        assert_eq!(ours.1, vec!["s".to_string(), "c".to_string()]);
        assert!(take().iter().all(|(attachment, _)| attachment["processId"] != "async_hook_1"));
    }
}
