use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::{emit_status, enabled, now_ms, notify, plan_mode, state, Summon};
use crate::tools::{Runtime, ToolOutput};

const COMPOSE_DEADLINE_MS: u64 = 180_000;
const SETTLE_MS: i64 = 15_000;
const MAX_SETTLE_MS: i64 = 60_000;
const KEPT_DETAILS: usize = 20;

pub(super) struct Turn {
    pub slug: String,
    pub url: String,
    pub name: String,
    pub thread: Value,
    pub trigger: &'static str,
    pub summons: Vec<Value>,
    pub trigger_comment: Option<String>,
    pub declare: bool,
    pub continues: Option<String>,
    pub recheck: Option<(Vec<String>, Vec<String>)>,
    pub not_by_rule: bool,
    pub summon: Summon,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Post {
    Posted(Option<String>),
    Refused { denial: bool },
    NoResult,
    NotActivated { page_owns: bool },
    AnsweredElsewhere,
    AnsweredPostTime,
    SummonForeign,
    UnexpectedShape,
}

impl Post {
    fn kind(&self) -> &'static str {
        match self {
            Post::Posted(_) => "posted",
            Post::Refused { .. } => "refused",
            Post::NoResult => "no_result",
            Post::NotActivated { .. } => "not_activated",
            Post::AnsweredElsewhere => "answered_elsewhere",
            Post::AnsweredPostTime => "answered_post_time",
            Post::SummonForeign => "summon_foreign",
            Post::UnexpectedShape => "unexpected_result_shape",
        }
    }
}

#[derive(Debug, PartialEq)]
enum Miss {
    Failed,
    UsageLimited,
}

fn next_seq() -> u64 {
    state(|state| {
        let seq = state.post_seq;
        state.post_seq += 1;
        seq
    })
}

async fn step(rt: &Runtime, name: &str, args: Value) -> Result<Value, String> {
    super::super::artifact_types::auto_reply_step(rt, name, args).await
}

pub(super) enum Called {
    Answer { text: String, stop_reason: Option<String>, output_tokens: u64 },
    ApiError { usage_limited: bool },
    TimedOut,
}

async fn call_model(rt: &Runtime, request: &Value, content: Value) -> Called {
    let model = request["model"].as_str().unwrap_or_default().to_string();
    let system: Vec<String> = request["system"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    let max_tokens = request["maxTokens"].as_u64().or_else(|| request["cap"].as_u64()).unwrap_or(1024);
    let effort = request["effort"].as_str();
    let body = request_body(rt, &model, &system, content, max_tokens, effort);
    let scope = rt.api.request_scope().ok();
    let betas = betas(&model);
    let call = rt.api.side_message(&body, &betas, scope.as_ref());
    match tokio::time::timeout(Duration::from_millis(COMPOSE_DEADLINE_MS), call).await {
        Err(_) => Called::TimedOut,
        Ok(Ok(reply)) => {
            let booked = if reply.model.is_empty() { model.as_str() } else { reply.model.as_str() };
            rt.add_aux_usage(&reply.usage, booked);
            Called::Answer { text: reply.text, stop_reason: reply.stop_reason, output_tokens: reply.usage.output_tokens }
        }
        Ok(Err(failure)) => Called::ApiError { usage_limited: matches!(&failure, crate::api::ApiFailure::Http { status: 429, message } if message.contains("rate_limit")) },
    }
}

fn betas(model: &str) -> Vec<String> {
    let mut betas = Vec::new();
    if !crate::model::is_haiku_family(model) {
        betas.push("claude-code-20250219".to_string());
    }
    if crate::model::supports_effort(model) {
        betas.push("effort-2025-11-24".into());
    }
    betas
}

fn request_body(rt: &Runtime, model: &str, system: &[String], content: Value, max_tokens: u64, effort: Option<&str>) -> Value {
    let fingerprint = match &content {
        Value::String(text) => crate::prompt::billing_fingerprint(text),
        _ => content.as_array().and_then(|blocks| blocks.first()).and_then(|block| block["text"].as_str()).map(crate::prompt::billing_fingerprint).unwrap_or_default(),
    };
    let header = crate::prompt::billing_line(&fingerprint, rt.api.entrypoint());
    let billing = crate::prompt::billing_with_turn(&header, &crate::prompt::BillingTurn::default());
    let mut blocks = vec![json!({"type": "text", "text": billing})];
    blocks.extend(system.iter().map(|text| json!({"type": "text", "text": text})));
    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens,
        "system": blocks,
        "messages": [{"role": "user", "content": content}],
        "tools": [],
        "metadata": {"user_id": json!({"device_id": crate::config::seed_feature_cache(), "account_uuid": rt.api.account_uuid(), "session_id": rt.owner_session_id}).to_string()},
    });
    if !crate::model::rejects_disabled_thinking(model) {
        body["thinking"] = json!({"type": "disabled"});
    }
    if let Some(effort) = effort.filter(|_| crate::model::supports_effort(model)) {
        body["output_config"] = json!({"effort": effort});
    }
    body
}

async fn run_tool(rt: &Arc<Runtime>, id: &str, input: Value) -> Result<ToolOutput, String> {
    #[cfg(test)]
    if let Some(fake) = tests::fake_tool(rt, id, &input) {
        return fake;
    }
    let opts = pipeline_options(rt);
    // Nobody answers a dialog for a call the session did not make: an ask
    // goes unheard and the call is not run.
    let (tx, _) = tokio::sync::mpsc::unbounded_channel();
    crate::agent::execute_script_tool(rt, &opts, &tx, super::super::artifact::NAME.to_string(), id.to_string(), input, false, None, false).await
}

fn pipeline_options(rt: &Runtime) -> crate::agent::RunOptions {
    crate::agent::RunOptions {
        model: rt.model.lock().map(|model| model.clone()).unwrap_or_default(),
        max_tokens: 32000,
        temperature_override: None,
        system: Vec::new(),
        tools: vec![super::super::artifact_def::DEFINITION.clone()],
        max_turns: 1,
        interactive: rt.interactive,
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

async fn post(rt: &Arc<Runtime>, turn: &Turn, text: &str) -> Post {
    let thread_id = turn.summon.thread_id.as_str();
    if let Some((own, rows)) = &turn.recheck {
        let answered = step(rt, "recheck", json!({"slug": turn.slug, "url": turn.url, "threadId": thread_id, "ownReplyIds": own, "scanRowIds": rows})).await;
        if answered.is_ok_and(|answer| answer["answered"] == Value::Bool(true)) {
            return Post::AnsweredPostTime;
        }
    }
    let seq = next_seq();
    let id = format!("autoreact-{thread_id}-{}-{seq}", uuid::Uuid::new_v4());
    let mut open = json!({"slug": turn.slug, "threadId": thread_id, "toolUseId": id, "declare": turn.declare});
    if let (false, Some(reply)) = (turn.declare, &turn.continues) {
        open["continuesReplyId"] = json!(reply);
    }
    let _ = step(rt, "origin_open", open).await;
    let input = json!({"action": "reply", "url": turn.url, "thread_id": thread_id, "text": text});
    let ran = run_tool(rt, &id, input).await;
    let _ = step(rt, "origin_close", json!({"toolUseId": id})).await;
    read_post(ran)
}

fn read_post(ran: Result<ToolOutput, String>) -> Post {
    let output = match ran {
        Err(_) => return Post::Refused { denial: true },
        Ok(output) => output,
    };
    if output.is_error {
        return Post::Refused { denial: false };
    }
    let Some(result) = output.result.filter(Value::is_object) else { return Post::UnexpectedShape };
    match result.get("replied") {
        Some(Value::Bool(true)) => Post::Posted(result["comment_id"].as_str().map(str::to_string)),
        Some(Value::Bool(false)) if result["summon_answered"] == Value::Bool(true) => Post::AnsweredElsewhere,
        Some(Value::Bool(false)) if result["summon_foreign"] == Value::Bool(true) => Post::SummonForeign,
        Some(Value::Bool(false)) if result["already_answered"] == Value::Bool(true) => Post::AnsweredPostTime,
        Some(Value::Bool(false)) => Post::NotActivated { page_owns: result["page_owns_threads"] == Value::Bool(true) },
        _ => Post::UnexpectedShape,
    }
}

enum Notice {
    Direct { summary: String, detail: String },
    Coalesced { family: &'static str, detail: String },
}

fn send(turn: &Turn, rt: &Arc<Runtime>, notice: Notice) {
    match notice {
        Notice::Direct { summary, detail } => notify(rt, &turn.slug, &turn.name, &summary, &detail),
        Notice::Coalesced { family, detail } => coalesce(rt, &turn.slug, &turn.name, family, &turn.summon.thread_id, detail),
    }
}

fn after_post(rt: &Arc<Runtime>, turn: &Turn, post: &Post, notice: Notice, sibling_reset: bool) {
    let slug = turn.slug.as_str();
    let thread_id = turn.summon.thread_id.as_str();
    let bump = |by: u32| {
        state(|state| {
            if let Some(thread) = state.artifacts.get_mut(slug).and_then(|artifact| artifact.threads.get_mut(thread_id)) {
                thread.pipeline_denials += by;
            }
        })
    };
    match post {
        Post::Refused { denial } => {
            if *denial {
                bump(1);
            }
            if *denial {
                emit_status(&turn.summon, "declined", Some("blocked"));
            } else {
                emit_status(&turn.summon, "failed", Some("post_failed"));
            }
        }
        Post::NoResult | Post::UnexpectedShape => {
            bump(1);
            emit_status(&turn.summon, "declined", Some("blocked"));
        }
        Post::NotActivated { page_owns: true } => emit_status(&turn.summon, "declined", Some("blocked")),
        Post::NotActivated { page_owns: false } | Post::AnsweredElsewhere | Post::AnsweredPostTime | Post::SummonForeign => {}
        Post::Posted(comment_id) => {
            state(|state| {
                let Some(artifact) = state.artifacts.get_mut(slug) else { return };
                if sibling_reset {
                    for thread in artifact.threads.values_mut() {
                        thread.pipeline_denials = 0;
                    }
                    artifact.pipeline_denied_noticed = false;
                }
                if let Some(thread) = artifact.threads.get_mut(thread_id) {
                    thread.last_auto_reply_at = Some(now_ms());
                    match comment_id.as_deref().filter(|id| !id.is_empty()) {
                        Some(id) => {
                            thread.seen.insert(id.to_string());
                            thread.own_reply_ids.insert(id.to_string());
                        }
                        None => thread.own_reply_ids_incomplete = true,
                    }
                }
            });
            if enabled() {
                send(turn, rt, notice);
            }
        }
    }
}

async fn texts(rt: &Runtime, ids: &[Option<String>]) -> Value {
    let ids: Vec<&str> = ids.iter().flatten().map(String::as_str).collect();
    step(rt, "texts", json!({"ids": ids})).await.unwrap_or(Value::Null)
}

fn withheld_why(texts: &Value, post: &Post) -> String {
    let key = match post {
        Post::SummonForeign => "foreign",
        Post::AnsweredPostTime => "standing",
        Post::NotActivated { page_owns: true } => "pageOwns",
        _ => "answered",
    };
    texts[key].as_str().unwrap_or_default().to_string()
}

pub(super) async fn answer(rt: &Arc<Runtime>, turn: Turn) {
    let thread = &turn.thread;
    let edit_capable = thread["editCapable"] == Value::Bool(true);
    let resolved = thread["resolved"] == Value::Bool(true);
    let activated = thread["claudeActivated"] == Value::Bool(true);
    let newel = crate::config::growthbook_feature("tengu_sorrel_trellis_newel") == Some(Value::Bool(true));
    let source = if newel || (edit_capable && !resolved) { super::super::artifact_frame::local_source_path(&turn.slug) } else { None };
    let composes_edit = edit_capable && turn.not_by_rule;
    let hands_off = source.is_some() && turn.not_by_rule;
    let edits = activated && composes_edit && !resolved;
    let page_owns = step(rt, "page_owns", json!({"slug": turn.slug})).await.is_ok_and(|answer| answer["owns"] == Value::Bool(true));
    if page_owns && !hands_off && !composes_edit {
        emit_status(&turn.summon, "declined", Some("blocked"));
        return;
    }
    emit_status(&turn.summon, "working", None);
    let now = now_ms();
    if let Some(source) = source.filter(|_| hands_off) {
        state(|state| {
            if let Some(record) = state.artifacts.get_mut(&turn.slug).and_then(|artifact| artifact.threads.get_mut(&turn.summon.thread_id)) {
                record.last_auto_reply_at = Some(now);
            }
        });
        let args = json!({
            "trigger": turn.trigger,
            "summonCount": turn.summons.len(),
            "url": turn.url,
            "artifactName": turn.name,
            "threadId": turn.summon.thread_id,
            "sourcePath": source.to_string_lossy(),
            "resolved": resolved,
            "agentsMayHoldThreads": false,
        });
        if let Ok(notice) = step(rt, "hand_off", args).await {
            notify(rt, &turn.slug, &turn.name, notice["summary"].as_str().unwrap_or_default(), notice["detail"].as_str().unwrap_or_default());
        }
        return;
    }
    let reply = if edits {
        match edit(rt, &turn).await {
            Some(reply) => reply,
            None => return,
        }
    } else {
        compose_reply(rt, &turn, None, None).await
    };
    let reply = match reply {
        Ok(reply) => reply,
        Err(Miss::UsageLimited) => return emit_status(&turn.summon, "declined", Some("usage_limited")),
        Err(Miss::Failed) => return emit_status(&turn.summon, "failed", Some("compose_failed")),
    };
    let posted = post(rt, &turn, &reply).await;
    let texts = texts(rt, &[match &posted {
        Post::Posted(id) => id.clone(),
        _ => None,
    }])
    .await;
    let detail = format!(
        "Auto-replied to thread {} on artifact {} \u{2014} a reply only: it may answer a question, but nothing in the artifact was changed. If the thread asks for a change to the artifact, read the thread and make the change yourself if appropriate.{}",
        turn.summon.thread_id,
        turn.url,
        if resolved {
            " The acknowledgement reply is already in the thread \u{2014} do NOT post another; the thread stays resolved. Do not reply only to confirm that no change was needed \u{2014} the standing reply covers it.".to_string()
        } else {
            texts["jt"].as_str().unwrap_or_default().to_string()
        }
    );
    after_post(rt, &turn, &posted, Notice::Coalesced { family: "auto-replied", detail }, true);
}

async fn compose_reply(rt: &Runtime, turn: &Turn, source_read: Option<&Value>, page_foreign: Option<&Value>) -> Result<String, Miss> {
    let mut args = json!({"slug": turn.slug, "thread": turn.thread, "summons": turn.summons, "trigger": turn.trigger});
    if let Some(read) = source_read {
        args["sourceRead"] = read.clone();
    }
    if let Some(foreign) = page_foreign {
        args["pageForeign"] = foreign.clone();
    }
    let request = step(rt, "reply_prompt", args).await.map_err(|_| Miss::Failed)?;
    let called = call_model(rt, &request, request["content"].clone()).await;
    let mut finish = json!({"fence": request["fence"]});
    match called {
        Called::TimedOut => finish["timedOut"] = json!(true),
        Called::ApiError { usage_limited } => {
            finish["apiError"] = json!(true);
            finish["usageLimited"] = json!(usage_limited);
        }
        Called::Answer { text, stop_reason, .. } => {
            finish["text"] = json!(text);
            finish["stopReason"] = json!(stop_reason);
        }
    }
    let answer = step(rt, "reply_finish", finish).await.map_err(|_| Miss::Failed)?;
    match (answer["text"].as_str(), answer["miss"].as_str()) {
        (Some(text), _) => Ok(text.to_string()),
        (None, Some("usage_limited")) => Err(Miss::UsageLimited),
        _ => Err(Miss::Failed),
    }
}

fn paused(rt: &Runtime, turn: &Turn) -> bool {
    if !enabled() {
        emit_status(&turn.summon, "declined", Some("auto_reply_off"));
        return true;
    }
    if plan_mode(rt) {
        emit_status(&turn.summon, "declined", Some("plan_mode"));
        return true;
    }
    false
}

enum Composed {
    Reply(String),
    Edit { content: String, reply: String, source_ver: Option<String>, favicon: Option<String>, title: Option<String> },
    PatchFailed(&'static str),
    UsageLimited,
    Unavailable,
    Failed,
}

async fn edit(rt: &Arc<Runtime>, turn: &Turn) -> Option<Result<String, Miss>> {
    let editability = step(rt, "editability", json!({"slug": turn.slug})).await.unwrap_or_else(|_| json!({"editable": false}));
    if paused(rt, turn) {
        return None;
    }
    let read = editability.get("read").filter(|read| read.is_object()).cloned();
    let foreign = editability.get("pageForeign").cloned();
    let composed = if editability["editable"] == Value::Bool(true) { compose_edit(rt, turn, &editability).await } else { Composed::Unavailable };
    if paused(rt, turn) {
        return None;
    }
    match composed {
        Composed::Failed => {
            emit_status(&turn.summon, "failed", Some("compose_failed"));
            None
        }
        Composed::Unavailable => Some(compose_reply(rt, turn, read.as_ref(), foreign.as_ref()).await),
        Composed::UsageLimited => {
            emit_status(&turn.summon, "declined", Some("usage_limited"));
            None
        }
        Composed::Reply(text) => Some(Ok(text)),
        Composed::PatchFailed(reason) => {
            let texts = texts(rt, &[]).await;
            let reply = texts["unapplied"][reason].as_str().unwrap_or_default().to_string();
            let why = texts["unappliedNotice"][reason].as_str().unwrap_or_default().to_string();
            let posted = post(rt, turn, &reply).await;
            let ids = texts_ids(rt, &posted).await;
            let detail = format!("Auto-reply posted to thread {} on artifact {}: {why}{}", turn.summon.thread_id, turn.url, ids["jt"].as_str().unwrap_or_default());
            after_post(rt, turn, &posted, Notice::Direct { summary: format!("Auto-replied to comment thread on Artifact: {}", turn.name), detail }, false);
            None
        }
        Composed::Edit { content, reply, source_ver, favicon, title } => {
            publish_edit(rt, turn, &content, &reply, source_ver, favicon, title).await;
            None
        }
    }
}

async fn texts_ids(rt: &Runtime, posted: &Post) -> Value {
    texts(rt, &[match posted {
        Post::Posted(id) => id.clone(),
        _ => None,
    }])
    .await
}

async fn compose_edit(rt: &Runtime, turn: &Turn, editability: &Value) -> Composed {
    let args = json!({"slug": turn.slug, "thread": turn.thread, "summons": turn.summons, "trigger": turn.trigger, "pageForeign": editability["pageForeign"], "editability": editability});
    let Ok(prompt) = step(rt, "edit_prompt", args).await else { return Composed::Failed };
    let source_fence = prompt["sourceFence"].clone();
    let thread_fence = prompt["threadFence"].clone();
    let hatch = prompt["hatch"] == Value::Bool(true);
    let html = prompt["html"].as_str().unwrap_or_default().to_string();
    let read = &editability["read"];
    let mut source_block = json!({"type": "text", "text": prompt["source"]});
    if let Some(control) = prompt.get("cacheControl").filter(|control| control.is_object()) {
        source_block["cache_control"] = control.clone();
    }
    let ask = prompt["ask"].as_str().unwrap_or_default().to_string();
    let fence = source_fence.as_str().unwrap_or_default().to_string();
    let (mut again, mut reformatted, mut retried) = (String::new(), false, false);
    loop {
        let content = json!([source_block, {"type": "text", "text": format!("{ask}{again}")}]);
        let called = call_model(rt, &prompt, content).await;
        let text = match called {
            Called::TimedOut => return Composed::PatchFailed("timed_out"),
            Called::ApiError { usage_limited: true } => return Composed::UsageLimited,
            Called::ApiError { .. } => return Composed::Failed,
            Called::Answer { stop_reason, .. } if stop_reason.as_deref() == Some("max_tokens") => {
                if hatch {
                    let _ = step(rt, "edit_unavailable", json!({"slug": turn.slug, "ver": read["ver"], "cap": prompt["cap"]})).await;
                }
                return Composed::Unavailable;
            }
            Called::Answer { text, .. } => text.trim().to_string(),
        };
        if text.is_empty() {
            return Composed::Failed;
        }
        let decision = step(rt, "decision", json!({"text": text})).await.map(|answer| answer["decision"].clone()).unwrap_or(Value::Null);
        if decision.is_null() {
            if !reformatted && !paused_quietly(rt) {
                reformatted = true;
                let unfenced = step(rt, "unfence", json!({"text": text, "sourceFence": source_fence, "threadFence": thread_fence})).await.map(|answer| answer["text"].clone()).unwrap_or(Value::Null);
                let Some(unfenced) = unfenced.as_str() else { return Composed::Failed };
                again = step(rt, "reformat", json!({"text": unfenced})).await.ok().and_then(|answer| answer["text"].as_str().map(str::to_string)).unwrap_or_default();
                continue;
            }
            return Composed::Failed;
        }
        let reply_text = |key: &str| decision[key].as_str().unwrap_or_default().to_string();
        match decision["kind"].as_str() {
            Some("reply") => {
                let reply = reply_text("text");
                return if !fence.is_empty() && reply.contains(&fence) { Composed::Failed } else { Composed::Reply(reply) };
            }
            Some("patch") | Some("edit") => {}
            _ => return Composed::Failed,
        }
        let reply = reply_text("reply");
        if step(rt, "hidden", json!({"text": reply})).await.is_ok_and(|answer| answer["hidden"] == Value::Bool(true)) {
            return Composed::Failed;
        }
        let content = if decision["kind"] == "patch" {
            let applied = step(rt, "patch", json!({"html": html, "edits": decision["edits"]})).await.unwrap_or(Value::Null);
            if applied["ok"] != Value::Bool(true) {
                match applied["reason"].as_str() {
                    Some("noop") => return Composed::PatchFailed("noop"),
                    Some("malformed") => return Composed::PatchFailed("unapplied"),
                    Some(reason) if !retried => {
                        if paused_quietly(rt) {
                            return Composed::Failed;
                        }
                        let op = applied["op"].as_u64().unwrap_or(0) as usize;
                        let find = decision["edits"][op]["find"].clone();
                        let unfenced = step(rt, "unfence", json!({"text": find, "sourceFence": source_fence, "threadFence": thread_fence})).await.map(|answer| answer["text"].clone()).unwrap_or(Value::Null);
                        if !unfenced.is_string() {
                            return Composed::Failed;
                        }
                        retried = true;
                        again = step(rt, "patch_retry", json!({"find": unfenced, "reason": reason})).await.ok().and_then(|answer| answer["text"].as_str().map(str::to_string)).unwrap_or_default();
                        continue;
                    }
                    _ => return Composed::PatchFailed("unapplied"),
                }
            }
            let content = applied["content"].as_str().unwrap_or_default().to_string();
            if content.trim().is_empty() || content.len() > 262_144 * 2 {
                return Composed::PatchFailed("unapplied");
            }
            content
        } else {
            if !hatch {
                if !reformatted && !paused_quietly(rt) {
                    reformatted = true;
                    again = step(rt, "rewrite_reask", json!({})).await.ok().and_then(|answer| answer["text"].as_str().map(str::to_string)).unwrap_or_default();
                    continue;
                }
                return Composed::PatchFailed("rewrite_withheld");
            }
            reply_text("content")
        };
        if !fence.is_empty() && (content.contains(&fence) || reply.contains(&fence)) {
            return Composed::Failed;
        }
        let favicon = editability["favicon"].as_str().map(str::to_string);
        let title = read["title"].as_str().filter(|title| !title.is_empty()).map(str::to_string);
        return Composed::Edit { content, reply, source_ver: read["ver"].as_str().map(str::to_string), favicon, title };
    }
}

fn paused_quietly(rt: &Runtime) -> bool {
    !enabled() || plan_mode(rt)
}

async fn publish_edit(rt: &Arc<Runtime>, turn: &Turn, content: &str, reply: &str, source_ver: Option<String>, favicon: Option<String>, title: Option<String>) {
    let seq = next_seq();
    let id = format!("autoedit-{}-{seq}-{}", turn.summon.thread_id, uuid::Uuid::new_v4());
    let dir = crate::runtime_env::temp_dir().join(format!("autoedit-{}", uuid::Uuid::new_v4().simple()));
    let path = dir.join("artifact.html");
    let mut input = json!({"file_path": path.to_string_lossy(), "url": turn.url});
    if let Some(favicon) = &favicon {
        input["favicon"] = json!(favicon);
    }
    if let Some(title) = &title {
        input["title"] = json!(title);
    }
    let staged = super::StagedEdit {
        thread_id: turn.summon.thread_id.clone(),
        comment_id: turn.trigger_comment.clone().unwrap_or_default(),
        tool_use_id: id.clone(),
        base_version: source_ver,
        version_echo: None,
    };
    state(|state| state.staged_edits.insert(turn.slug.clone(), staged));
    let written = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, content));
    let ran = match written {
        Ok(()) => Some(run_tool(rt, &id, input).await),
        Err(_) => None,
    };
    let echo = state(|state| match state.staged_edits.get(&turn.slug) {
        Some(staged) if staged.tool_use_id == id => state.staged_edits.remove(&turn.slug).and_then(|staged| staged.version_echo),
        _ => None,
    });
    let _ = std::fs::remove_dir_all(&dir);
    let published = matches!(&ran, Some(Ok(output)) if !output.is_error
        && output.result.as_ref().is_some_and(|result| result["path"].is_string() && result["url"].as_str().and_then(super::super::artifact::slug_of) == Some(turn.slug.clone())));
    let texts = texts(rt, &[]).await;
    if !published {
        let (message, denial_kind, shape) = match &ran {
            None => ("publish pipeline error".to_string(), None, false),
            Some(Err(message)) => (message.clone(), Some("rule"), false),
            Some(Ok(output)) if output.is_error => (output.content.clone(), None, false),
            Some(Ok(_)) => (String::new(), None, true),
        };
        let kind = if shape {
            "unexpected_result_shape".to_string()
        } else {
            step(rt, "fail_kind", json!({"message": message, "denialKind": denial_kind})).await.ok().and_then(|answer| answer["kind"].as_str().map(str::to_string)).unwrap_or_else(|| "other".into())
        };
        let text = if kind == "summon_foreign" {
            if paused(rt, turn) {
                return;
            }
            match compose_reply(rt, turn, None, None).await {
                Ok(text) => text,
                Err(miss) => {
                    emit_status(&turn.summon, if miss == Miss::UsageLimited { "declined" } else { "failed" }, Some(if miss == Miss::UsageLimited { "usage_limited" } else { "compose_failed" }));
                    return;
                }
            }
        } else {
            texts["refused"][kind.as_str()].as_str().unwrap_or_default().to_string()
        };
        let posted = post(rt, turn, &text).await;
        if denial_kind.is_some() || matches!(kind.as_str(), "pin_paused" | "disabled" | "unexpected_result_shape" | "no_result") {
            state(|state| {
                if let Some(thread) = state.artifacts.get_mut(&turn.slug).and_then(|artifact| artifact.threads.get_mut(&turn.summon.thread_id)) {
                    thread.pipeline_denials += 1;
                }
            });
        }
        let ids = texts_ids(rt, &posted).await;
        let notice = if kind == "summon_foreign" {
            Notice::Coalesced {
                family: "auto-replied",
                detail: format!(
                    "Auto-replied to thread {} on artifact {} \u{2014} an acknowledgement only: the thread's edit grant belongs to another user, so the artifact was NOT changed. If the thread asks for a change to the artifact, read the thread and make the change yourself if appropriate.{}",
                    turn.summon.thread_id,
                    turn.url,
                    ids["jt"].as_str().unwrap_or_default()
                ),
            }
        } else {
            Notice::Direct {
                summary: format!("Auto-edit on Artifact: {} needs review", turn.name),
                detail: format!("A requested automatic edit on artifact {} (thread {}) was refused, so the artifact was NOT changed: {}{}", turn.url, turn.summon.thread_id, text, ids["jt"].as_str().unwrap_or_default()),
            }
        };
        after_post(rt, turn, &posted, notice, false);
        return;
    }
    let Some(echo) = echo else {
        let text = texts["refused"]["attribution_unverified"].as_str().unwrap_or_default().to_string();
        let posted = post(rt, turn, &text).await;
        let ids = texts_ids(rt, &posted).await;
        let detail = format!("Auto-edited artifact {} in response to thread {} and posted a summary reply{}. Review the change \u{2014} if it missed the mark, edit the artifact yourself and republish.", turn.url, turn.summon.thread_id, ids["mt"].as_str().unwrap_or_default());
        after_post(rt, turn, &posted, Notice::Direct { summary: format!("Auto-edit on Artifact: {} needs review", turn.name), detail }, false);
        return;
    };
    let posted = post(rt, turn, reply).await;
    let ids = texts_ids(rt, &posted).await;
    if !matches!(posted, Post::Posted(_)) {
        // `reply_failed`: the artifact changed and its summary did not post.
        let detail = match &posted {
            Post::AnsweredElsewhere | Post::AnsweredPostTime => format!(
                "Auto-edited artifact {} in response to thread {}, but the summary reply was withheld: {}. The artifact WAS changed \u{2014} review the change and the thread's existing reply.",
                turn.url,
                turn.summon.thread_id,
                withheld_why(&texts, &posted)
            ),
            Post::SummonForeign => format!("Auto-edited artifact {} in response to thread {}, but the summary reply was withheld: {}. The artifact WAS changed \u{2014} review the change.", turn.url, turn.summon.thread_id, withheld_why(&texts, &posted)),
            Post::NotActivated { page_owns: true } => format!(
                "Auto-edited artifact {} in response to thread {}, but the summary reply was withheld: {}. The artifact WAS changed \u{2014} review the change; an answer belongs in the page's own thread.",
                turn.url,
                turn.summon.thread_id,
                withheld_why(&texts, &posted)
            ),
            _ => format!(
                "Auto-edited artifact {} in response to thread {}, but the summary reply FAILED to post \u{2014} the artifact WAS changed with no reply in the thread. Review the change and reply or revert.{}",
                turn.url,
                turn.summon.thread_id,
                texts["be"].as_str().unwrap_or_default()
            ),
        };
        let summary = if matches!(posted, Post::AnsweredElsewhere | Post::AnsweredPostTime) {
            format!("Auto-edited Artifact: {} in response to a comment thread", turn.name)
        } else {
            format!("Auto-edited Artifact: {} \u{2014} review the change", turn.name)
        };
        after_post(rt, turn, &posted, Notice::Direct { summary: summary.clone(), detail: detail.clone() }, false);
        if enabled() {
            notify(rt, &turn.slug, &turn.name, &summary, &detail);
        }
        return;
    }
    let resolved = step(rt, "resolve", json!({"slug": turn.slug, "threadId": turn.summon.thread_id, "afterVersion": echo})).await;
    let review = format!(
        "Auto-edited artifact {} in response to thread {} and posted a summary reply{}. Review the change \u{2014} if it missed the mark, edit the artifact yourself and republish.",
        turn.url,
        turn.summon.thread_id,
        ids["mt"].as_str().unwrap_or_default()
    );
    let notice = if resolved.is_ok_and(|answer| answer["kind"] == "ok") {
        Notice::Coalesced { family: "auto-edited", detail: review }
    } else {
        Notice::Direct {
            summary: format!("Auto-edited Artifact: {} in response to a comment thread", turn.name),
            detail: format!(
                "{review} The thread may not be resolved \u{2014} check it (action \"comments\"); if the change is right and the thread is still open, resolve it (Artifact tool, action \"resolve\"). Do NOT post another reply \u{2014} the summary reply is already in the thread."
            ),
        }
    };
    after_post(rt, turn, &posted, notice, false);
}

pub(super) struct Coalesce {
    family: &'static str,
    slug: String,
    name: String,
    threads: std::collections::HashSet<String>,
    count: usize,
    first_at: i64,
    details: Vec<String>,
    dropped: usize,
    generation: u64,
}

fn coalesce(rt: &Arc<Runtime>, slug: &str, name: &str, family: &'static str, thread_id: &str, detail: String) {
    let key = format!("{family}\n{slug}");
    let now = now_ms();
    let (delay, generation) = state(|state| {
        state.notice_generation += 1;
        let generation = state.notice_generation;
        let entry = state.coalesced.entry(key.clone()).or_insert_with(|| Coalesce {
            family,
            slug: slug.to_string(),
            name: name.to_string(),
            threads: Default::default(),
            count: 0,
            first_at: now,
            details: Vec::new(),
            dropped: 0,
            generation,
        });
        entry.name = name.to_string();
        entry.threads.insert(thread_id.to_string());
        entry.count = entry.threads.len();
        entry.details.push(detail);
        if entry.details.len() > KEPT_DETAILS {
            entry.details.remove(0);
            entry.dropped += 1;
        }
        entry.generation = generation;
        ((SETTLE_MS).min(entry.first_at + MAX_SETTLE_MS - now).max(0), generation)
    });
    let rt = rt.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(delay as u64)).await;
        let due = state(|state| match state.coalesced.get(&key) {
            Some(entry) if entry.generation == generation => state.coalesced.remove(&key),
            _ => None,
        });
        if let Some(entry) = due {
            flush(&rt, entry);
        }
    });
}

fn flush(rt: &Runtime, entry: Coalesce) {
    let summary = match (entry.family, entry.count) {
        ("auto-edited", 1) => format!("Auto-edited Artifact: {} in response to a comment thread", entry.name),
        ("auto-edited", count) => format!("Auto-edited Artifact: {} in response to {count} comment threads", entry.name),
        (_, 1) => format!("Auto-replied to comment thread on Artifact: {}", entry.name),
        (_, count) => format!("Auto-replied to {count} comment threads on Artifact: {}", entry.name),
    };
    let dropped = if entry.dropped > 0 {
        format!("\n\n({} earlier {} in this burst omitted \u{2014} newest {KEPT_DETAILS} kept.)", entry.dropped, if entry.dropped == 1 { "notice" } else { "notices" })
    } else {
        String::new()
    };
    let body = format!("\n{}", super::escape(&format!("{}{dropped}", entry.details.join("\n\n"))));
    let text = format!("<task-notification>\n<task-type>artifact-auto-react</task-type>\n<summary>{}</summary>{body}\n</task-notification>", super::escape(&summary));
    rt.push_notification(
        text,
        json!({"kind": "task-notification", "source": "artifact-auto-react", "slug": entry.slug, "displayName": entry.name, "coalesced": {"family": entry.family, "count": entry.count}}),
    );
}

#[cfg(test)]
#[path = "artifact_autoreact_reply_tests.rs"]
mod tests;
