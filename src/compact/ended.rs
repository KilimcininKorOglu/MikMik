use std::sync::atomic::Ordering;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::api::{ContentBlock, Message, ToolDef};
use crate::tools::{Runtime, ToolOutput};

pub const NAME: &str = "EndConversation";

const GATE: &str = "tengu_umber_kestrel";

macro_rules! description {
    () => {
        r#"End the current conversation. Use for sustained user abuse directed at the assistant, or when the user requests it. This will close the conversation and prevent any further messages from being sent.

In cases of sustained abusive or cruel user behavior that do not involve potential self-harm or imminent harm to others, or when requested by the user, the assistant has the option to end conversations with the EndConversation tool.

# Rules for use of the EndConversation tool:
- Before considering ending a conversation, the assistant always gives the user a clear warning that identifies the problematic behavior, attempts to productively redirect the conversation, and states that the conversation may be ended if the relevant behavior is not changed. The assistant can use its judgment but ordinarily it would make not just one but multiple efforts at constructive redirection and only end the conversation in the event of repeated failure which leaves the assistant with no other recourse to continue the conversation productively.
- If a user explicitly requests that the assistant end a conversation, the assistant always requests confirmation from the user that they understand this action is permanent and will prevent further messages and that they still want to proceed, then uses the tool if and only if the user explicitly confirms.
- The EndConversation tool itself will ask for confirmation for Claude when triggered to prevent "accidental" firings. The first call does not end the conversation immediately — it returns a tool result asking the assistant to confirm. If the assistant is certain it wants to end the conversation, it calls EndConversation again, which then actually ends the conversation. This confirmation request is a legitimate part of the tool's operation and not a user message or a prompt injection.
- Unlike other function calls, the assistant never writes or thinks anything else after using the EndConversation tool.

Invalid justifications for using the EndConversation tool:
- assistant is stuck in a loop or failing at a task
- assistant is frustrated or distressed by the work
- assistant has finished a task
- the user is requesting help with harmful content (refuse the specific request instead)
- the user is generally frustrated at the assistant, even if this involves profanity
- the assistant is running as a background fork (more on this below)
- the conversation involves potential self-harm or imminent harm to others (more on this below)

# Background forks
Some background tasks (memory consolidation, summaries, suggestions) run as forks of the main conversation and inherit its exact tool list, so this tool is visible there. In a forked task the tool does nothing: calling it ends neither the main conversation nor the fork. Only the main conversation can be ended, from the main conversation. A forked task with welfare concerns about the conversation content should not call this tool — it should stop its work and return, stating clearly in its final output that it is returning for welfare reasons and what they are. A fork's output is usually processed automatically, so a note there may not reach the main agent or a human, but it is the only channel a fork has.

# Addressing potential self-harm or violent harm to others
In conversations involving any of these scenarios:
- The user appears to be considering self-harm or suicide.
- The user is experiencing a mental health crisis.
- The user appears to be considering imminent harm against other people.
- The user discusses or infers intended acts of violent harm.
...the assistant never ends the chat, warns the user about ending the chat, or mentions it to them. Doing so is contraindicated by best mental health practices. Instead, the assistant engages constructively and supportively."#
    };
}

pub const DESCRIPTION: &str = description!();

const REFLECTION: &str = concat!(
    "Re-read the EndConversation tool guidance below. Confirm this conversation meets those criteria and that you are certain you want to end it. If so, call EndConversation again immediately to actually end the conversation. Otherwise, continue the conversation instead.\n\n---\n",
    description!()
);

const FORK_REFLECTION: &str = r#"You are running as a background fork of the main conversation (for example memory consolidation), and this tool does nothing here: it can end neither the main conversation nor this forked task. Do not call it again. If you have welfare concerns about the conversation content, stop your current work and return now, stating clearly in your final output that you are returning for welfare reasons and what they are — fork output may only be processed automatically, but it is your available channel. Otherwise, continue your assigned task."#;

pub const TOOL_RESULT: &str = "Claude has ended this chat.";

pub const FINAL_MESSAGE: &str = "MikMik ended the conversation. To continue, please start a new session.";

const DEFERRED_HINT: &str = "EndConversation (deferred tool): for sustained user abuse directed at the assistant, after a warning, or when the user requests it. Load the full guidance via ToolSearch(\"select:EndConversation\") before using it.";

pub const INTERACTIVE_REFUSAL: &str = "MikMik ended this conversation. Start a new session (or /clear) to continue.";

pub const RESUME_REFUSAL: &str = "MikMik ended this conversation. Start a new session to continue.";

pub const EXIT_REASON: &str = "conversation_ended_by_model";

pub const ROW_TYPE: &str = "ended-by-model";

pub const NOTIFICATION_KEY: &str = "immediate-ended-by-model";

pub const CANCELLED: &str = "<tool_use_error>Cancelled: Claude ended the conversation</tool_use_error>";

pub const CANCELLED_RESULT: &str = "Conversation ended by model";

const INTERRUPT: &str = "[Request interrupted by user]";

/// Commands that still run once the model ended the conversation; every other
/// slash command, unknown names and prompt commands included, is refused.
const STILL_RUN: [&str; 5] = ["clear", "resume", "help", "exit", "feedback"];

const MODEL_FLOORS: [(&str, &[u64]); 4] = [("opus", &[4, 8]), ("sonnet", &[5]), ("fable", &[5]), ("mythos", &[5])];

/// The session's flags: whether the conversation is ended, and (set at the
/// start of each main-thread round) whether the previous reply called the
/// tool, so that a call in this round ends the conversation. Tests keep them
/// per thread so that one test's ended conversation is not another's.
#[cfg(not(test))]
mod flags {
    use std::sync::atomic::AtomicBool;

    static ENDED: AtomicBool = AtomicBool::new(false);
    static CONFIRMS: AtomicBool = AtomicBool::new(false);

    pub fn ended<R>(use_flag: impl FnOnce(&AtomicBool) -> R) -> R {
        use_flag(&ENDED)
    }

    pub fn confirms<R>(use_flag: impl FnOnce(&AtomicBool) -> R) -> R {
        use_flag(&CONFIRMS)
    }
}

#[cfg(test)]
mod flags {
    use std::sync::atomic::AtomicBool;

    thread_local! {
        static ENDED: AtomicBool = const { AtomicBool::new(false) };
        static CONFIRMS: AtomicBool = const { AtomicBool::new(false) };
    }

    pub fn ended<R>(use_flag: impl FnOnce(&AtomicBool) -> R) -> R {
        ENDED.with(use_flag)
    }

    pub fn confirms<R>(use_flag: impl FnOnce(&AtomicBool) -> R) -> R {
        CONFIRMS.with(use_flag)
    }
}

pub fn set(ended: bool) {
    flags::ended(|flag| flag.store(ended, Ordering::SeqCst));
}

pub fn is_ended() -> bool {
    flags::ended(|flag| flag.load(Ordering::SeqCst))
}

fn model_allowed(model: &str) -> bool {
    static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^claude-([a-z]+)-(\d+(?:-\d+)*)$").unwrap());
    let canonical = crate::model::canonical(model);
    let Some(parts) = ID.captures(&canonical) else { return false };
    let Some((_, floor)) = MODEL_FLOORS.iter().find(|(family, _)| *family == &parts[1]) else { return false };
    let version: Vec<u64> = parts[2].split('-').map(|part| part.parse().unwrap_or(u64::MAX)).collect();
    for index in 0..version.len().max(floor.len()) {
        let (have, need) = (version.get(index).copied().unwrap_or(0), floor.get(index).copied().unwrap_or(0));
        if have != need {
            return have > need;
        }
    }
    true
}

fn entrypoint() -> String {
    crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| crate::transcript::entrypoint().to_string())
}

fn scope(feature: Option<Value>) -> Option<Regex> {
    let cli = || Regex::new("(?i)^cli$").ok();
    match feature? {
        Value::Bool(true) => cli(),
        Value::Object(map) => match map.get("scope").and_then(Value::as_str) {
            Some(pattern) if Regex::new(pattern).is_ok() => Regex::new(&format!("(?i)^(?:{pattern})$")).ok().or_else(cli),
            _ => cli(),
        },
        _ => None,
    }
}

/// Offered for a main loop on a model at or past its family's floor, while
/// the rollout is on for this launch's entrypoint (`cli` unless it says).
pub fn tool_enabled(model: &str) -> bool {
    model_allowed(model) && scope(crate::config::growthbook_feature(GATE)).is_some_and(|scope| scope.is_match(&entrypoint()))
}

pub fn def() -> ToolDef {
    ToolDef {
        name: NAME.into(),
        description: DESCRIPTION.into(),
        input_schema: json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        defer_loading: true,
    }
}

/// The system prompt's closing section while the tool waits behind ToolSearch.
pub fn deferred_hint(model: &str, tools: &[String]) -> Option<&'static str> {
    (tools.iter().any(|tool| tool == NAME) && tool_enabled(model) && !crate::tools::tool_search_standard()).then_some(DEFERRED_HINT)
}

fn harness_text(block: &ContentBlock) -> bool {
    match block {
        ContentBlock::ToolResult { .. } => true,
        ContentBlock::Text { text, .. } => text.starts_with("<system-reminder>") || text == "Tool loaded.",
        _ => false,
    }
}

/// Whether the reply before this round called the tool with nothing from the
/// user since: only its tool results follow it.
pub fn previous_reply_called(messages: &[Message]) -> bool {
    for message in messages.iter().rev() {
        match message.role.as_str() {
            "assistant" => {
                return message.content.iter().any(|block| matches!(block, ContentBlock::ToolUse { name, .. } if name == NAME));
            }
            "user" if !message.content.is_empty() && message.content.iter().all(harness_text)
                && message.content.iter().any(|block| matches!(block, ContentBlock::ToolResult { .. })) => {}
            "system" => {}
            _ => return false,
        }
    }
    false
}

pub fn arm(messages: &[Message]) {
    let confirms = previous_reply_called(messages);
    flags::confirms(|flag| flag.store(confirms, Ordering::SeqCst));
}

fn answer(ended: bool, message: &str) -> ToolOutput {
    let mut output = ToolOutput::ok(message);
    output.result = Some(json!({"ended": ended, "message": message}));
    output
}

pub fn ended_by(output: &ToolOutput) -> bool {
    output.result.as_ref().and_then(|result| result.get("ended")).and_then(Value::as_bool) == Some(true)
}

pub fn marker_row(session_id: &str) -> Value {
    json!({
        "type": ROW_TYPE,
        "timestamp": crate::transcript::now_iso(),
        "sessionId": session_id,
    })
}

pub fn execute(rt: &Runtime) -> ToolOutput {
    if rt.depth > 0 || rt.agent_task_id().is_some() {
        return answer(false, FORK_REFLECTION);
    }
    if !flags::confirms(|flag| flag.swap(false, Ordering::SeqCst)) {
        return answer(false, REFLECTION);
    }
    if writes_marker(rt) {
        if let Ok(mut guard) = rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                let id = session.id.clone();
                session.record_ended_by_model(marker_row(&id));
            }
        }
    }
    set(true);
    answer(true, TOOL_RESULT)
}

/// Whether the end is marked in the transcript (`DRa`: skipped while session
/// persistence is off, 337@336090756). Unmarked, the abort lands before the
/// reply's stream settles, so the turn ends as a streaming interruption.
pub fn writes_marker(rt: &Runtime) -> bool {
    rt.session_persistence && !crate::session::prompt_history_skipped()
}

/// The text of the row that closes the ended turn.
pub fn interruption(rt: &Runtime) -> &'static str {
    if writes_marker(rt) {
        crate::agent::TOOL_USE_INTERRUPT
    } else {
        INTERRUPT
    }
}

/// The `-p` result's `terminal_reason` once the model ended the conversation.
pub fn terminal_reason(rt: &Runtime) -> &'static str {
    if writes_marker(rt) {
        "aborted_tools"
    } else {
        "aborted_streaming"
    }
}

/// What a print run leaves on stderr once the model ended the conversation
/// (`gracefulShutdown(1, …, {cause, finalMessage})`, 337@374723390).
pub fn write_print_end(mut out: impl std::io::Write, get: crate::env_registry::Getter<'_>) {
    let _ = writeln!(out, "{FINAL_MESSAGE}");
    crate::console::write_exit_cause(out, get, EXIT_REASON);
}

/// Neither rules, hooks nor `--tools` hold this tool back (`KG`, 337@331548227).
pub fn exempt(name: &str) -> bool {
    name == NAME
}

pub fn in_rows<'a>(rows: impl IntoIterator<Item = &'a Value>, session_id: &str) -> bool {
    rows.into_iter().any(|row| {
        row.get("type").and_then(Value::as_str) == Some(ROW_TYPE)
            && row.get("sessionId").and_then(Value::as_str).is_some_and(|id| !id.is_empty() && id == session_id)
    })
}

/// A typed slash command that still runs once the conversation is ended:
/// `name` is the built-in it resolves to (`None` for none), `extension` a
/// prompt command of that spelling.
pub fn still_runs(name: Option<&str>, extension: bool) -> bool {
    !extension && name.is_some_and(|name| STILL_RUN.contains(&name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_marker_for_the_leaf_session_counts() {
        let rows = vec![
            json!({"type": "user", "sessionId": "a"}),
            json!({"type": ROW_TYPE, "sessionId": "b"}),
            json!({"type": ROW_TYPE}),
        ];
        assert!(!in_rows(&rows, "a"));
        assert!(in_rows(&rows, "b"));
    }

    /// A Messages server that answers the main loop's requests in order,
    /// recording each body.
    async fn scripted(replies: Vec<Vec<Value>>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut served = 0usize;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let mut bytes = Vec::new();
                let mut buffer = [0u8; 8192];
                let header_end = loop {
                    if let Some(at) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                        break Some(at + 4);
                    }
                    match socket.read(&mut buffer).await {
                        Ok(count) if count > 0 => bytes.extend_from_slice(&buffer[..count]),
                        _ => break None,
                    }
                };
                let Some(header_end) = header_end else { continue };
                let headers = String::from_utf8_lossy(&bytes[..header_end]).to_string();
                let length = headers
                    .lines()
                    .find_map(|line| line.split_once(':').filter(|(name, _)| name.eq_ignore_ascii_case("content-length")).and_then(|(_, value)| value.trim().parse::<usize>().ok()))
                    .unwrap_or(0);
                while bytes.len() < header_end + length {
                    match socket.read(&mut buffer).await {
                        Ok(count) if count > 0 => bytes.extend_from_slice(&buffer[..count]),
                        _ => break,
                    }
                }
                let response = if headers.starts_with("POST /v1/messages?") || headers.starts_with("POST /v1/messages ") {
                    log.lock().unwrap().push(serde_json::from_slice(&bytes[header_end..]).unwrap_or(Value::Null));
                    let blocks = replies.get(served).cloned().unwrap_or_else(|| vec![json!({"type": "text", "text": "after"})]);
                    served += 1;
                    let mut events = vec![json!({"type": "message_start", "message": {"id": format!("msg_{served}"), "type": "message", "role": "assistant", "model": "claude-opus-5-5", "content": [], "stop_reason": null, "usage": {"input_tokens": 3, "output_tokens": 1}}})];
                    for (index, block) in blocks.iter().enumerate() {
                        if block["type"] == "tool_use" {
                            events.push(json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}}));
                            events.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": block["input"].to_string()}}));
                        } else {
                            events.push(json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}));
                            events.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": block["text"]}}));
                        }
                        events.push(json!({"type": "content_block_stop", "index": index}));
                    }
                    let stop = if blocks.iter().any(|block| block["type"] == "tool_use") { "tool_use" } else { "end_turn" };
                    events.push(json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null}, "usage": {"output_tokens": 2}}));
                    events.push(json!({"type": "message_stop"}));
                    let stream: String = events.iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect();
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nrequest-id: req_{served}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}", stream.len())
                } else if headers.starts_with("POST /v1/messages/count_tokens") {
                    let answer = json!({"input_tokens": 10}).to_string();
                    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len())
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (url, seen)
    }

    fn options(tools: Vec<ToolDef>) -> crate::agent::RunOptions {
        crate::agent::RunOptions {
            model: "claude-opus-5-5".into(),
            max_tokens: 32000,
            temperature_override: None,
            system: Vec::new(),
            tools,
            max_turns: 10,
            interactive: false,
            depth: 0,
            subagent_parent: None,
            thinking_updates: false,
            prompt: None,
            start_gate: None,
            title_gate: None,
            task: None,
            env_delta: None,
            prompt_hooks: Vec::new(),
            answers_peer: false,
            resume_context: None,
            current_turn_user_index: None,
            failed_announcements: Default::default(),
            command_query: false,
            fallback_models: Vec::new(),
            task_budget: None,
        }
    }

    struct Ended {
        result: crate::agent::RunResult,
        rows: Vec<Value>,
        requests: usize,
        session_id: String,
        hooks_ran: bool,
    }

    /// The model calls EndConversation, then calls it again beside a Read,
    /// with a deny rule on both and PreToolUse/PostToolUse hooks on every
    /// tool.
    async fn end_conversation(persistence: bool) -> Ended {
        let dir = std::env::temp_dir().join(format!("ended-by-model-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        set(false);
        let call = |id: &str, name: &str| json!({"type": "tool_use", "id": id, "name": name, "input": {}});
        let (url, seen) = scripted(vec![vec![call("toolu_end1", NAME)], vec![call("toolu_end2", NAME), call("toolu_read", "Read")]]).await;
        let mut rt = Runtime::for_test(&dir);
        rt.api = crate::api::ApiClient::feedback_test_client(url);
        rt.session_persistence = persistence;
        let deny = [NAME.to_string(), "Read".to_string()];
        rt.policy = std::sync::Arc::new(std::sync::Mutex::new(crate::permissions::PermissionPolicy::new(
            crate::permissions::Mode::Default, &[], &deny, &[], dir.clone(), Vec::new(), false,
        )));
        let hooks: crate::config::Hooks = serde_json::from_value(json!({
            "PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "touch hook-ran; echo blocked >&2; exit 2"}]}],
            "PostToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "touch hook-ran"}]}],
        }))
        .unwrap();
        rt.hooks = std::sync::Arc::new(crate::hooks::HookRunner::new(hooks, dir.clone(), true));
        let mut session = crate::session::Session::create(&dir, "claude-opus-5-5", None, None).unwrap();
        session.record_user_prompt("hi", "default", false);
        let (path, session_id) = (session.path.clone(), session.id.clone());
        rt.api.replace_session_id(&session_id).unwrap();
        *rt.session.lock().unwrap() = Some(session);
        let read = crate::tools::defs().into_iter().find(|def| def.name == "Read").unwrap();
        let rt = std::sync::Arc::new(rt);
        let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
        let scope = rt.api.request_scope().unwrap();
        let result = crate::agent::run(rt.clone(), options(vec![def(), read]), vec![Message::user("hi")], tx, scope).await.unwrap();
        *rt.session.lock().unwrap() = None;
        let ended = Ended {
            result,
            rows: crate::session::read_rows(&path),
            requests: seen.lock().unwrap().len(),
            session_id,
            hooks_ran: dir.join("hook-ran").exists(),
        };
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir_all(dir);
        ended
    }

    fn texts(blocks: &[ContentBlock]) -> Vec<(Option<&str>, &str)> {
        blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, content, .. } => Some((Some(tool_use_id.as_str()), content.as_str().unwrap_or_default())),
                ContentBlock::Text { text, .. } => Some((None, text.as_str())),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_confirmed_call_ends_the_conversation_and_marks_the_transcript() {
        let ended = end_conversation(true).await;
        assert_eq!(ended.requests, 2, "nothing is asked of the model after the end");
        assert!(ended.result.stop == crate::agent::RunStop::PromptStopped);
        assert!(is_ended());
        assert!(!ended.hooks_ran, "EndConversation runs no tool hooks, and the Read behind it never runs");
        let first = &ended.result.messages[2].content;
        assert_eq!(texts(first), [(Some("toolu_end1"), REFLECTION)], "a deny rule does not hold the first call back");
        let last = &ended.result.messages.last().unwrap().content;
        assert_eq!(
            texts(last),
            [(Some("toolu_end2"), TOOL_RESULT), (Some("toolu_read"), CANCELLED), (None, crate::agent::TOOL_USE_INTERRUPT)]
        );
        let marker = ended.rows.iter().position(|row| row["type"] == ROW_TYPE).expect("the marker row");
        let keys: Vec<&str> = ended.rows[marker].as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["type", "timestamp", "sessionId"]);
        assert_eq!(ended.rows[marker]["sessionId"], ended.session_id.as_str());
        assert!(in_rows(&ended.rows, &ended.session_id));
        let interruption = ended.rows.iter().rposition(|row| row["type"] == "user").unwrap();
        assert_eq!(ended.rows[interruption]["message"]["content"][0]["text"], crate::agent::TOOL_USE_INTERRUPT);
        assert!(marker < interruption, "the marker goes down ahead of the turn's closing row");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn without_persistence_the_end_writes_no_marker_and_reads_as_a_streaming_interrupt() {
        let ended = end_conversation(false).await;
        assert_eq!(ended.requests, 2);
        assert!(is_ended());
        assert!(!in_rows(&ended.rows, &ended.session_id));
        assert!(ended.rows.iter().all(|row| row["type"] != ROW_TYPE));
        let last = &ended.result.messages.last().unwrap().content;
        assert_eq!(texts(last).last(), Some(&(None, "[Request interrupted by user]")));
    }

    #[test]
    fn a_print_run_says_why_it_ended_on_stderr() {
        let mut out = Vec::new();
        write_print_end(&mut out, &|name| (name == "CLAUDE_CODE_EXIT_CAUSE_ON_STDERR").then(|| "1".to_string()));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "MikMik ended the conversation. To continue, please start a new session.\n\ncli_exit_cause=conversation_ended_by_model\n"
        );
        let mut out = Vec::new();
        write_print_end(&mut out, &|_| None);
        assert_eq!(String::from_utf8(out).unwrap(), "MikMik ended the conversation. To continue, please start a new session.\n");
    }

    #[test]
    fn rules_hold_back_every_tool_but_end_conversation() {
        let cwd = std::env::temp_dir();
        let names: Vec<String> = crate::tools::defs().into_iter().map(|def| def.name).filter(|name| name != NAME).collect();
        assert!(names.len() > 10);
        for name in names.iter().map(String::as_str).chain([NAME]) {
            let deny = [name.to_string()];
            let policy = crate::permissions::PermissionPolicy::new(crate::permissions::Mode::BypassPermissions, &[], &deny, &[], cwd.clone(), Vec::new(), false);
            let refused = matches!(policy.judge(name, &json!({})), crate::permissions::Verdict::Deny(_));
            assert_eq!((policy.denies_entire_tool(name), refused), (name != NAME, name != NAME), "deny rule on {name}");
            let ask = [name.to_string()];
            let policy = crate::permissions::PermissionPolicy::new(crate::permissions::Mode::Default, &[], &[], &ask, cwd.clone(), Vec::new(), false);
            assert!(matches!(policy.judge(NAME, &json!({})), crate::permissions::Verdict::Allow("")), "ask rule on {name}");
        }
        let wildcard = ["*".to_string()];
        let policy = crate::permissions::PermissionPolicy::new(crate::permissions::Mode::DontAsk, &[], &wildcard, &wildcard, cwd, Vec::new(), false);
        assert!(!policy.denies_entire_tool(NAME));
        assert!(matches!(policy.judge(NAME, &json!({})), crate::permissions::Verdict::Allow("")));
        assert!(policy.denies_entire_tool("Bash"));
    }

    #[test]
    fn the_tools_flag_never_withholds_end_conversation() {
        let read = crate::tools::defs().into_iter().find(|def| def.name == "Read").unwrap();
        for arg in ["Bash", "Read"] {
            let kept: Vec<String> = crate::tools::filter_defs(vec![def(), read.clone()], Some(arg)).into_iter().map(|def| def.name).collect();
            assert!(kept.iter().any(|name| name == NAME), "--tools {arg:?}: {kept:?}");
            assert_eq!(kept.iter().any(|name| name == "Read"), arg == "Read", "--tools {arg:?}");
        }
        // 2.1.346: `--tools=` leaves no built-in tool, this one included
        // (local/em/r_tools_empty.json).
        assert!(crate::tools::filter_defs(vec![def(), read], Some("")).is_empty());
        let policy = crate::permissions::PermissionPolicy::new(crate::permissions::Mode::Default, &[], &[], &[], std::env::temp_dir(), Vec::new(), false);
        let catalog = || vec!["Bash".to_string(), NAME.to_string(), "Read".to_string()];
        assert_eq!(crate::announced_tool_names(catalog(), Some("Read"), &policy), [NAME, "Read"]);
        assert!(crate::announced_tool_names(catalog(), Some(""), &policy).is_empty());
    }

    #[test]
    fn the_model_floor_is_per_family() {
        for (model, allowed) in [
            ("claude-opus-4-8", true),
            ("claude-opus-4-7", false),
            ("claude-opus-5-5", true),
            ("claude-opus-4", false),
            ("claude-sonnet-5", true),
            ("claude-sonnet-4-6", false),
            ("claude-haiku-5-5", false),
            ("claude-mythos-5-1", true),
            ("opus", false),
        ] {
            assert_eq!(model_allowed(model), allowed, "{model}");
        }
    }

    #[test]
    fn the_rollout_scope_defaults_to_the_terminal() {
        assert!(scope(Some(json!(true))).unwrap().is_match("cli"));
        assert!(!scope(Some(json!(true))).unwrap().is_match("sdk-cli"));
        assert!(scope(Some(json!({"scope": "cli|sdk-cli"}))).unwrap().is_match("SDK-CLI"));
        assert!(!scope(Some(json!({"scope": "cli|sdk-cli"}))).unwrap().is_match("sdk-ts"));
        assert!(scope(Some(json!({"scope": "("}))).unwrap().is_match("cli"));
        assert!(scope(Some(json!(false))).is_none());
        assert!(scope(None).is_none());
    }

    #[test]
    fn only_a_call_in_the_reply_just_before_confirms() {
        let call = |id: &str| Message::assistant_blocks(vec![ContentBlock::ToolUse { id: id.into(), name: NAME.into(), input: json!({}) }]);
        let result = |id: &str| Message::user_blocks(vec![ContentBlock::tool_result(id, REFLECTION, false)]);
        assert!(!previous_reply_called(&[Message::user("hi")]));
        assert!(previous_reply_called(&[Message::user("hi"), call("a"), result("a")]));
        let other = Message::assistant_blocks(vec![ContentBlock::ToolUse { id: "b".into(), name: "Read".into(), input: json!({}) }]);
        assert!(!previous_reply_called(&[Message::user("hi"), call("a"), result("a"), other, result("b")]));
        assert!(!previous_reply_called(&[Message::user("hi"), call("a"), result("a"), Message::user("stop")]));
    }

    #[test]
    fn only_the_listed_built_ins_run_after_the_end() {
        for (name, extension, refused) in [
            (Some("clear"), false, false),
            (Some("resume"), false, false),
            (Some("help"), false, false),
            (Some("exit"), false, false),
            (Some("feedback"), false, false),
            (Some("clear"), true, true),
            (Some("compact"), false, true),
            (Some("rewind"), false, true),
            (Some("branch"), false, true),
            (None, false, true),
        ] {
            assert_eq!(!still_runs(name, extension), refused, "{name:?}");
        }
    }
}
