use crate::util::ValueExt;
use serde_json::{json, Map, Value};

use crate::api::{ContentBlock, Message};
use crate::handler;
use crate::sdk_control::{ControlError, Ctx, HandlerResult, Mode, Registration, Reply, Request};

pub fn handlers() -> Vec<Registration> {
    vec![
        ("submit_feedback", handler!(submit_feedback), Mode::Detached),
        ("submit_survey_feedback", handler!(submit_survey_feedback), Mode::Detached),
        ("side_question", handler!(side_question), Mode::Detached),
        ("ultrareview_launch", handler!(ultrareview_launch), Mode::Detached),
        ("message_rated", handler!(message_rated), Mode::Ordered),
    ]
}

async fn submit_feedback(ctx: Ctx, request: Request) -> HandlerResult {
    let messages = ctx.session.with_loop(|state| state.messages.clone()).await?;
    let body = crate::feedback::send::submit_feedback_control_with_messages(&ctx.rt, &Value::Object(request), &messages).await;
    Ok(Reply::body(body))
}

const SURVEY_PLAN_REQUIRED: &str = "Only Pro, Max, and Ultra plans can send the conversation with a rating. Nothing was sent.";

async fn submit_survey_feedback(ctx: Ctx, request: Request) -> HandlerResult {
    let text = |key: &str| request.get(key).and_then(Value::as_str);
    let valid = text("description").is_some()
        && text("appearance_id").is_some()
        && matches!(text("survey_response"), Some("bad" | "fine" | "good"))
        && matches!(text("survey_type"), Some("session" | "post_compact" | "memory" | "long_context"))
        && match request.get("surface") {
            None => true,
            Some(Value::String(surface)) => matches!(surface.as_str(), "cli" | "ccd" | "ccr" | "ide" | "sdk" | "cowork"),
            Some(_) => false,
        };
    if !valid {
        return Ok(Reply::body(json!({ "feedback_id": null, "unavailable_reason": "Malformed request." })));
    }
    crate::policy_limits::wait_for_load().await;
    let mode_refuses = match crate::feedback::gate::select("/feedback") {
        crate::feedback::gate::Mode::Post => false,
        crate::feedback::gate::Mode::Disabled { .. } => true,
        crate::feedback::gate::Mode::Bundle { cause, .. } => matches!(cause, "no_creds" | "provider" | "gateway" | "hybrid_organization"),
    };
    let rated_plan = crate::usage_limits::subscriber() && matches!(crate::usage_limits::plan().as_deref(), Some("max" | "pro"));
    if !mode_refuses && !rated_plan {
        return Ok(Reply::body(json!({ "feedback_id": null, "unavailable_reason": SURVEY_PLAN_REQUIRED })));
    }
    let mut forwarded = Map::new();
    forwarded.insert("description".into(), json!(text("description")));
    forwarded.insert("surface".into(), json!(text("surface").unwrap_or("sdk")));
    forwarded.insert(
        "survey".into(),
        json!({
            "appearanceId": text("appearance_id"),
            "response": text("survey_response"),
            "surveyType": text("survey_type"),
        }),
    );
    let messages = ctx.session.with_loop(|state| state.messages.clone()).await?;
    let body = crate::feedback::send::submit_feedback_control_with_messages(&ctx.rt, &Value::Object(forwarded), &messages).await;
    Ok(Reply::body(body))
}

const SIDE_QUESTION_PREAMBLE: &str = "<system-reminder>This is a side question from the user. You must answer this question directly in a single response.\n\nIMPORTANT CONTEXT:\n- You are a separate, lightweight agent spawned to answer this one question\n- The main agent is NOT interrupted - it continues working independently in the background\n- You share the conversation context but are a completely separate instance\n- Do NOT reference being interrupted or what you were \"previously doing\" - that framing is incorrect\n\nCRITICAL CONSTRAINTS:\n- You have NO tools available - you cannot read files, run commands, search, or take any actions\n- Do NOT write tool calls or tool output as text (for example invoke or function_calls XML blocks) - nothing you write here is executed; if answering would need reading files, running commands, or searching, say that can't be checked from a side question and suggest asking in the main conversation\n- This is a one-off response - there will be no follow-up turns\n- You can ONLY provide information based on what you already know from the conversation context\n- NEVER say things like \"Let me try...\", \"I'll now...\", \"Let me check...\", or promise to take any action\n- If you don't know the answer, say so - do not offer to look it up or investigate\n\nSimply answer the question with the information you have.</system-reminder>\n\n";

const SIDE_QUESTION_DEADLINE: std::time::Duration = std::time::Duration::from_millis(660_000);
const SIDE_QUESTION_TIMED_OUT: &str = "side_question timed out: the host did not answer in time";

const SIDE_QUESTION_MALFORMED: &str = "side_question: question must be a string and history an array of {question, response} strings";

fn side_history(request: &Request) -> Option<Vec<(String, String, Option<String>)>> {
    let Some(rows) = request.get("history").filter(|history| !history.is_null()) else {
        return Some(Vec::new());
    };
    rows.as_array()?
        .iter()
        .map(|row| {
            Some((
                row.get("question")?.as_str()?.to_string(),
                row.get("response")?.as_str()?.to_string(),
                row.str_at("fallback_notice").map(str::to_string),
            ))
        })
        .collect()
}

async fn side_question(ctx: Ctx, request: Request) -> HandlerResult {
    let (Some(question), Some(history)) = (request.str_at("question").map(str::to_string), side_history(&request)) else {
        return Err(ControlError::new(SIDE_QUESTION_MALFORMED));
    };
    let _ = crate::output::emit(&json!({
        "type": "system",
        "subtype": "control_request_progress",
        "request_id": ctx.request_id,
        "status": "started",
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": ctx.rt.owner_session_id,
    }));
    let (opts, mut messages) = ctx.session.with_loop(|state| (state.opts.clone(), state.messages.clone())).await?;
    for (asked, answered, notice) in history {
        messages.push(Message::user(asked));
        let shown = match notice {
            Some(notice) => format!("\u{26a0} {notice}\n\n{answered}"),
            None => answered,
        };
        messages.push(Message::assistant_blocks(vec![ContentBlock::text(shown)]));
    }
    let scope = ctx.rt.api.request_scope().map_err(|error| ControlError::new(error.to_string()))?;
    let last = Message::user_blocks(vec![ContentBlock::text(SIDE_QUESTION_PREAMBLE), ContentBlock::text(question)]);
    let mut on_retry = |_: u32, _: u32, _: u64, _: Option<u16>| {};
    let fork = crate::agent::side_fork_answer(&ctx.rt, &opts, &messages, std::slice::from_ref(&last), false, &scope, &mut on_retry);
    let result = tokio::select! {
        result = tokio::time::timeout(SIDE_QUESTION_DEADLINE, fork) => match result {
            Ok(result) => result,
            Err(_) => {
                crate::skills::debug_log_at("ERROR", &format!("side_question: no answer by the deadline, giving the run up (request_id {})", ctx.request_id));
                return Err(ControlError::new(SIDE_QUESTION_TIMED_OUT));
            }
        },
        _ = ctx.cancel.cancelled() => return Err(ControlError::new("Side question cancelled")),
    };
    Ok(Reply::body(side_answer_body(result)))
}

fn side_answer_body(result: Result<crate::agent::ForkAnswer, Option<String>>) -> Value {
    match result {
        Ok(answer) => {
            let text: String = answer
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let text = text.trim();
            let mut body = json!({ "response": if text.is_empty() { Value::Null } else { json!(text) }, "synthetic": false });
            if let (Some(fallback), false) = (answer.refusal_fallback, text.is_empty()) {
                body["refusal_fallback"] = json!({
                    "original_model": fallback.original_model,
                    "fallback_model": fallback.fallback_model,
                    "content": fallback.content,
                });
            }
            body
        }
        Err(Some(error)) => json!({ "response": format!("(API error: {error})"), "synthetic": true }),
        Err(None) => json!({ "response": null, "synthetic": false }),
    }
}

#[cfg(test)]
mod side_question_tests {
    use super::*;
    use crate::agent::{ForkAnswer, ForkFallback};

    #[test]
    fn a_fallback_answer_carries_its_refusal_fallback() {
        let fallback = ForkFallback { original_model: "claude-opus-5-5".into(), fallback_model: "claude-sonnet-5".into(), content: "Switched.".into() };
        let answered = side_answer_body(Ok(ForkAnswer { blocks: vec![ContentBlock::text(" It is the cache. ")], spent: 9, refusal_fallback: Some(fallback) }));
        assert_eq!(
            answered,
            json!({
                "response": "It is the cache.",
                "synthetic": false,
                "refusal_fallback": {"original_model": "claude-opus-5-5", "fallback_model": "claude-sonnet-5", "content": "Switched."},
            })
        );
        let plain = side_answer_body(Ok(ForkAnswer { blocks: vec![ContentBlock::text("Yes.")], spent: 3, refusal_fallback: None }));
        assert_eq!(plain, json!({"response": "Yes.", "synthetic": false}));
        assert_eq!(side_answer_body(Err(Some("overloaded".into()))), json!({"response": "(API error: overloaded)", "synthetic": true}));
    }

    fn request(value: Value) -> Request {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn history_must_hold_question_and_response_strings() {
        assert_eq!(side_history(&request(json!({"question": "q"}))), Some(Vec::new()));
        assert_eq!(
            side_history(&request(json!({"history": [{"question": "q1", "response": "a1"}]}))),
            Some(vec![("q1".to_string(), "a1".to_string(), None)])
        );
        assert_eq!(side_history(&request(json!({"history": "q1"}))), None);
        assert_eq!(side_history(&request(json!({"history": [{"question": "q1"}]}))), None);
        assert_eq!(side_history(&request(json!({"history": [{"question": "q1", "response": 2}]}))), None);
    }
}

async fn ultrareview_launch(ctx: Ctx, request: Request) -> HandlerResult {
    let args = request.str_at("args").unwrap_or_default().to_string();
    let confirm = request.bool_at("confirm").unwrap_or(false);
    if let Some((blocker, entitlement)) = crate::ultrareview::gate_blocker() {
        let mut out = Map::new();
        out.insert("status".into(), json!("error"));
        out.insert("message".into(), json!("Ultrareview is currently unavailable."));
        out.insert("gate_blocker".into(), json!(blocker));
        if let Some(entitlement) = entitlement {
            out.insert("entitlement_blocker".into(), json!(entitlement));
        }
        return Ok(Reply::body(Value::Object(out)));
    }
    let cwd = ctx.rt.cwd();
    match crate::ultrareview::prepare(&cwd, &args, &ctx.rt.owner_session_id, false).await {
        crate::ultrareview::Prepared::Message(message) => Ok(Reply::body(json!({ "status": "error", "message": message }))),
        crate::ultrareview::Prepared::Dialog(plan) => {
            if !confirm {
                return Ok(Reply::body(json!({ "status": "needs-confirm", "body": plan.subtitle, "billingNote": "" })));
            }
            match crate::ultrareview::launch_plan(*plan, false).await {
                crate::ultrareview::Launch::Started { text, review, .. } => Ok(Reply::body(json!({
                    "status": "launched",
                    "sessionId": review.session_id,
                    "title": review.title,
                    "message": text.trim(),
                    "billingNote": "",
                }))),
                crate::ultrareview::Launch::Failed(message) => Ok(Reply::body(json!({ "status": "error", "message": message }))),
            }
        }
    }
}

async fn message_rated(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("messageUuid").is_some_and(Value::is_string)
        && matches!(request.get("sentiment").and_then(Value::as_str), Some("positive" | "negative"))
        && match request.get("surface") {
            None => true,
            Some(Value::String(surface)) => matches!(surface.as_str(), "tool_use" | "assistant_text"),
            Some(_) => false,
        }
        && request.get("cleared").is_none_or(Value::is_boolean);
    if !valid {
        return Err(ControlError::new(
            "message_rated: messageUuid must be a string, sentiment \"positive\" or \"negative\", surface \"tool_use\" or \"assistant_text\", and cleared a boolean",
        ));
    }
    // The rating is a telemetry event; first-party analytics are omitted.
    Ok(Reply::body(json!({})))
}
