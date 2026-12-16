use std::sync::Arc;

use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::api::{ContentBlock, Message, MessagesRequest, SystemBlock};
use crate::tools::Runtime;

const SDK_PREFIX: &str = "You are a Claude agent, built on Anthropic's Claude Agent SDK.";
const CLI_PREFIX: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const SYSTEM: &str = "Write a short summary label describing what these tool calls accomplished. It appears as a single-line row in a mobile app and truncates around 30 characters, so think git-commit-subject, not sentence.\n\nKeep the verb in past tense and the most distinctive noun. Drop articles, connectors, and long location context first.\n\nExamples:\n- Searched in auth/\n- Fixed NPE in UserService\n- Created signup endpoint\n- Read config.json\n- Ran failing tests";
const CLIP: usize = 300;
const INTENT: usize = 200;

pub fn enabled() -> bool {
    crate::env_registry::env_tri("CLAUDE_CODE_EMIT_TOOL_USE_SUMMARIES") == Some(true)
}

pub type Pending = JoinHandle<Option<Value>>;

fn clip(value: &Value) -> String {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "[unable to serialize]".into());
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= CLIP {
        return text;
    }
    format!("{}...", String::from_utf16_lossy(&units[..CLIP - 3]))
}

fn cut(text: &str, units: usize) -> String {
    let all: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16_lossy(&all[..all.len().min(units)])
}

fn prompt(messages: &[Message], calls: &[(String, String, Value)], results: &[ContentBlock], last_text: Option<&str>) -> String {
    let rows: Vec<String> = calls
        .iter()
        .map(|(id, name, input)| {
            let output = results
                .iter()
                .find_map(|block| match block {
                    ContentBlock::ToolResult { tool_use_id, content, .. } if tool_use_id == id => Some(content.clone()),
                    _ => None,
                })
                .unwrap_or(Value::Null);
            format!("Tool: {name}\nInput: {}\nOutput: {}", clip(input), clip(&output))
        })
        .collect();
    let intent = last_text
        .filter(|text| !text.is_empty())
        .map(|text| format!("User's intent (from assistant's last message): {}\n\n", cut(text, INTENT)))
        .unwrap_or_default();
    format!(
        "{}{intent}Tools completed:\n\n{}\n\nLabel:",
        crate::agent_summary::label_lines(messages, &[]),
        rows.join("\n\n")
    )
}

fn betas(model: &str) -> Vec<String> {
    let mut betas = Vec::new();
    if !crate::model::is_haiku_family(model) {
        betas.push("claude-code-20250219".to_string());
    }
    betas.push("interleaved-thinking-2025-05-14".into());
    if !crate::api::experimental_betas_off() {
        betas.push("thinking-token-count-2026-05-13".into());
        betas.push("context-management-2025-06-27".into());
    }
    if crate::api::per_turn_control(model) {
        betas.push("per-turn-control-2026-07-01".into());
    }
    if crate::api::mid_conv_tool_changes(model) {
        betas.push("mid-conversation-tool-changes-2026-07-01".into());
    }
    if crate::model::supports_effort(model) {
        betas.push("effort-2025-11-24".into());
    }
    betas
}

fn request(rt: &Arc<Runtime>, model: &str, text: String) -> anyhow::Result<MessagesRequest> {
    let scope = rt.api.request_scope()?;
    let messages = vec![Message::user(text)];
    let fingerprint = crate::prompt::first_user_text(&messages).map(crate::prompt::billing_fingerprint).unwrap_or_default();
    let header = crate::prompt::billing_line(&fingerprint, rt.api.entrypoint());
    let workload = rt.session.lock().ok().and_then(|guard| guard.as_ref().and_then(|session| session.record.fire.as_ref().map(|_| "cron")));
    let billing = crate::prompt::billing_with_turn(&header, &crate::prompt::BillingTurn { workload, ..Default::default() });
    let identity = if crate::tips::provider() == "vertex" { CLI_PREFIX } else { SDK_PREFIX };
    let mut output_config = serde_json::Map::new();
    if crate::model::supports_effort(model) {
        let level = crate::model::clamp_effort(model, rt.effort.lock().unwrap_or_else(|error| error.into_inner()).as_str());
        output_config.insert("effort".into(), json!(crate::thinking::held_effort(model, None, level)));
    }
    Ok(MessagesRequest {
        model: model.to_string(),
        max_tokens: crate::config::max_output_tokens(model),
        cache_breakpoints: false,
        compaction: None,
        prompt_suggestion: false,
        fold_system: false,
        auto_mode: false,
        bare: rt.bare,
        system: vec![SystemBlock::text(billing), SystemBlock::text(identity), SystemBlock::text(SYSTEM)],
        messages,
        tools: Some(Vec::new()),
        stream: true,
        temperature: None,
        metadata: Some(json!({
            "user_id": json!({
                "device_id": crate::config::seed_feature_cache(),
                "account_uuid": rt.api.account_uuid(),
                "session_id": scope.session_id(),
            }).to_string(),
        })),
        scope: Some(scope),
        thinking: (!crate::model::rejects_disabled_thinking(model)).then(|| json!({"type": "disabled"})),
        context_management: None,
        context_hint: None,
        safeguards: None,
        output_config: (!output_config.is_empty()).then_some(Value::Object(output_config)),
        diagnostics: None,
        cache_ttl_1h: false,
        skip_cache_write: false,
        prompt_id: None,
        refusal_fallback: None,
        fallback_credit_lane: false,
        fallback_model: None,
    })
}

fn label(reply: &str) -> Option<String> {
    let first = reply.trim().lines().next().unwrap_or_default().trim_end();
    (!first.is_empty()).then(|| first.to_string())
}

pub async fn start(rt: &Arc<Runtime>, model: &str, messages: &[Message], calls: &[(String, String, Value)], session_id: String) -> Option<Pending> {
    if calls.is_empty() || !enabled() {
        return None;
    }
    // The round's own results are the last user message; the closing text of
    // the assistant turn before it names the intent.
    let results: Vec<ContentBlock> = messages.last().map(|message| message.content.clone()).unwrap_or_default();
    let assistant = messages.iter().rev().find(|message| message.role == "assistant");
    let last_text = assistant.and_then(|message| match message.content.last() {
        Some(ContentBlock::Text { text, .. }) => Some(text.as_str()),
        _ => None,
    });
    let text = prompt(messages, calls, &results, last_text);
    let ids: Vec<String> = calls.iter().map(|(id, _, _)| id.clone()).collect();
    let rt = rt.clone();
    let model = model.to_string();
    let opened = Arc::new(tokio::sync::Notify::new());
    let sent = opened.clone();
    let pending = tokio::spawn(async move {
        let request = request(&rt, &model, text).ok()?;
        let (body, _) = crate::api::prepared_body(&request, 1);
        let reply = rt.api.side_query(&body, &betas(&model), false, Some(&sent), request.scope.as_ref()).await.ok()?;
        let booked = if reply.model.is_empty() { request.model.as_str() } else { reply.model.as_str() };
        rt.add_aux_usage(&reply.usage, booked);
        let summary = label(&reply.text)?;
        Some(json!({
            "type": "tool_use_summary",
            "summary": summary,
            "preceding_tool_use_ids": ids,
            "uuid": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
        }))
    });
    let _ = tokio::time::timeout(std::time::Duration::from_millis(250), opened.notified()).await;
    Some(pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_inputs_are_clipped_with_an_ellipsis() {
        let clipped = clip(&json!({"command": "x".repeat(400)}));
        assert_eq!(clipped.encode_utf16().count(), 300);
        assert!(clipped.ends_with("..."));
        assert_eq!(clip(&json!("hi")), "\"hi\"");
    }

    #[test]
    fn a_label_is_the_first_line() {
        assert_eq!(label("  Ran tests  \n").as_deref(), Some("Ran tests"));
        assert_eq!(label("Ran tests\nsecond line").as_deref(), Some("Ran tests"));
        assert_eq!(label("   \n"), None);
    }

    #[test]
    fn the_prompt_names_the_tools_used_and_each_call() {
        let assistant = Message::assistant_blocks(vec![
            ContentBlock::ToolUse { id: "t1".into(), name: "Bash".into(), input: json!({"command": "echo a"}) },
            ContentBlock::ToolUse { id: "t2".into(), name: "Read".into(), input: json!({"file_path": "/x"}) },
        ]);
        let calls = vec![
            ("t1".to_string(), "Bash".to_string(), json!({"command": "echo a"})),
            ("t2".to_string(), "Read".to_string(), json!({"file_path": "/x"})),
        ];
        let results = vec![ContentBlock::tool_result("t1", json!("a"), false), ContentBlock::tool_result("t2", json!("body"), false)];
        let text = prompt(&[assistant], &calls, &results, Some("Looking"));
        assert_eq!(
            text,
            "<tools-used-before-summary>Bash, Read</tools-used-before-summary>\nUser's intent (from assistant's last message): Looking\n\nTools completed:\n\nTool: Bash\nInput: {\"command\":\"echo a\"}\nOutput: \"a\"\n\nTool: Read\nInput: {\"file_path\":\"/x\"}\nOutput: \"body\"\n\nLabel:"
        );
    }
}
