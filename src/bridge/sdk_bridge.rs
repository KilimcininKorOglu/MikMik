use crate::util::ValueExt;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

use super::permission_forward;
use super::repl::{self, Author, Event, Extra, Failure, FailureKind, ReplBridge, Start, Step};
use crate::sdk_control::{transport, ControlError, Ctx, HandlerResult, Reply, Request, SessionHandle};
use crate::tools::Runtime;

pub(crate) const TAG: &str = "remote-control-sdk";
const HISTORY_CAP: usize = 200;
const TITLE_CHARS: usize = 50;
const WORK_SECRET_WAIT: std::time::Duration = std::time::Duration::from_millis(45_000);

const REMOTE_SESSION: &str = "Remote Control cannot be enabled from inside a remote session";
const INIT_FAILED: &str = "Remote Control initialization failed";

struct Link {
    bridge: ReplBridge,
    unread: std::collections::HashMap<String, String>,
    cse: String,
    epoch: u64,
    failed: bool,
    pump: tokio::task::JoinHandle<()>,
    session: SessionHandle,
}

#[derive(Default)]
struct State {
    link: Option<Link>,
    epochs: u64,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);
static ATTACHED: AtomicBool = AtomicBool::new(false);
static FORWARDED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
static TURN_USER: Mutex<Option<String>> = parking_lot::const_mutex(None);
static HELD_SECRET: Mutex<Option<(String, Option<i64>)>> = parking_lot::const_mutex(None);

pub(crate) fn attached() -> bool {
    ATTACHED.load(Ordering::SeqCst)
}

fn bridge_state(state: &str, detail: Option<&str>, epoch: Option<u64>, failure_kind: Option<&str>, recovered: bool, session_id: &str) -> Value {
    let mut frame = Map::new();
    frame.insert("type".into(), json!("system"));
    frame.insert("subtype".into(), json!("bridge_state"));
    frame.insert("state".into(), json!(state));
    if let Some(detail) = detail {
        frame.insert("detail".into(), json!(detail));
    }
    if state == "failed" {
        frame.insert("failure_kind".into(), json!(failure_kind.unwrap_or("terminal")));
        let declines = crate::config::growthbook_feature("tengu_humble_petal") != Some(Value::Bool(false));
        frame.insert("declines_repeated_stop_or_mode".into(), json!(declines));
    }
    if state == "connected" && recovered {
        frame.insert("recovered".into(), json!(true));
    }
    if let Some(epoch) = epoch {
        frame.insert("bridge_epoch".into(), json!(epoch));
    }
    frame.insert("uuid".into(), json!(uuid::Uuid::new_v4().to_string()));
    frame.insert("session_id".into(), json!(session_id));
    Value::Object(frame)
}

fn emit_state(rt: &Runtime, state: &str, detail: Option<&str>, epoch: Option<u64>, failure_kind: Option<&str>, recovered: bool) {
    let session_id = rt.current_conversation_id().unwrap_or_default();
    crate::skills::debug_log_line(&format!(
        "[bridge:sdk] State change: {state}{}",
        detail.map(|detail| format!(" \u{2014} {detail}")).unwrap_or_default()
    ));
    let _ = crate::output::emit(&bridge_state(state, detail, epoch, failure_kind, recovered, session_id.as_str()));
}

fn failure_kind(failure: &Failure) -> &'static str {
    match failure.kind {
        FailureKind::Auth => "auth",
        FailureKind::Terminal => "terminal",
    }
}

fn failure_code(kind: &str) -> &'static str {
    match kind {
        "auth" => "remote_control_auth",
        _ => "remote_control_terminal",
    }
}

fn attached_answer(cse: &str, epoch: u64, keeps_session_on_exit: bool) -> Value {
    json!({
        "session_url": repl::session_url(cse),
        "connect_url": "https://claude.ai/code?environment=",
        "environment_id": "",
        "bridge_epoch": epoch,
        "bridge_session_id": cse,
        "keeps_session_on_exit": keeps_session_on_exit,
    })
}

fn same_session(a: &str, b: &str) -> bool {
    super::api::session_form(a) == super::api::session_form(b)
}

fn code_session_id(id: &str) -> String {
    match id.strip_prefix("session_") {
        Some(rest) => format!("cse_{rest}"),
        None => id.to_string(),
    }
}

pub async fn remote_control(ctx: Ctx, request: Request) -> HandlerResult {
    let enabled = request.bool_at("enabled").unwrap_or(false);
    if enabled && super::worker::active().is_some() {
        return Err(ControlError::new(REMOTE_SESSION));
    }
    if !enabled {
        teardown("remote_control_disabled").await;
        return Ok(Reply::ack());
    }
    // A bridge that failed is let go before a new one starts.
    let failed = {
        let mut state = STATE.lock();
        if state.link.as_ref().is_some_and(|link| link.failed) { state.link.take() } else { None }
    };
    if let Some(link) = failed {
        release(link, "remote_control_disabled").await;
    }
    {
        let state = STATE.lock();
        if let Some(link) = state.link.as_ref() {
            let keep = request.bool_at("keep_session_on_exit");
            let reattach = request.str_at("reattach_session_id");
            if let (Some(keep), Some(reattach)) = (keep, reattach) {
                if same_session(reattach, &link.cse) {
                    link.bridge.keep_on_exit(keep);
                }
            }
            return Ok(Reply::body(attached_answer(&link.cse, link.epoch, link.bridge.never_archive())));
        }
    }
    enable(ctx, request).await
}

async fn refusal(rt: &Runtime) -> Option<ControlError> {
    let reason = crate::cloud::remote_control_refusal().await?;
    let error = if reason.starts_with(crate::cloud::RC_FLAGS_DISABLED) {
        ControlError::coded(INIT_FAILED, "remote_control_flags_disabled")
    } else if crate::cloud::remote_control_policy_lock().as_deref() == Some(reason.as_str()) {
        emit_state(rt, "policy_disabled", Some(&reason), None, None, false);
        ControlError::coded(reason, "remote_control_policy_disabled")
    } else {
        emit_state(rt, "failed", Some(&reason), None, Some("terminal"), false);
        ControlError::new(reason)
    };
    Some(error)
}

async fn enable(ctx: Ctx, request: Request) -> HandlerResult {
    let rt = ctx.rt.clone();
    if let Some(error) = refusal(&rt).await {
        return Err(error);
    }
    let cwd = rt.cwd();
    let model = rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let mode = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode.as_str().to_string();
    let effort = rt.effort.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let reattach = request.non_empty_str("reattach_session_id")
        .map(|id| repl::Reattach { cse: code_session_id(id), or_fail: false });
    let work_secret = request.non_empty_str("work_secret").map(str::to_string);
    let pin = if work_secret.is_none() { super::owner_pin::Pin::now() } else { None };
    let rows = session_rows(&rt);
    let login = repl::Owner::of_login();
    let rows = if pin.as_ref().is_some_and(|pin| !pin.owner().matches(&login)) {
        &[][..]
    } else {
        shareable_history(&rows, &login, reattach.is_some())
    };
    let name = request.str_at("name").map(str::trim).filter(|name| !name.is_empty());
    let title = name.map(str::to_string).or_else(|| message_title(rows)).unwrap_or_else(super::default_session_title);
    let never_archive = request.bool_at("keep_session_on_exit") == Some(true);
    let start = Start {
        endpoint: super::endpoint::Endpoint::ClaudeAi,
        title,
        cwd: cwd.display().to_string(),
        profile: repl::Profile::new(&cwd, &model, &mode, &effort, rt.disable_slash_commands),
        context_window: crate::config::context_window(&model),
        reattach,
    };
    // Each event's session id is the created session's, set as it goes up.
    let backfill = history(rows);
    let extra = Extra { tags: vec![TAG.to_string()], never_archive, backfill, work_secret: work_secret.clone() };
    let mut bridge = ReplBridge::start_with(start, extra);
    let mut events = bridge.take_events();
    let connected = loop {
        match events.recv().await {
            Some(Event::Connected { cse, .. }) => break Ok(cse),
            Some(Event::Failed(failure)) => break Err(failure),
            Some(_) => continue,
            None => break Err(Failure { detail: INIT_FAILED.into(), kind: FailureKind::Terminal, was_connected: false }),
        }
    };
    let cse = match connected {
        Ok(cse) => cse,
        Err(failure) => {
            drop(bridge);
            let kind = failure_kind(&failure);
            emit_state(&rt, "failed", Some(&failure.detail), None, Some(kind), false);
            let detail = if failure.detail.is_empty() { INIT_FAILED.to_string() } else { failure.detail };
            return Err(ControlError::coded(detail, failure_code(kind)));
        }
    };
    // `ready` once the transport is up, before the answer.
    emit_state(&rt, "ready", None, None, None, false);
    let keeps = bridge.never_archive();
    let epoch = {
        let mut state = STATE.lock();
        state.epochs += 1;
        let epoch = state.epochs;
        let pump = tokio::spawn(pump(rt.clone(), ctx.session.clone(), events, epoch, pin));
        state.link = Some(Link { bridge, unread: Default::default(), cse: cse.clone(), epoch, failed: false, pump, session: ctx.session.clone() });
        epoch
    };
    ATTACHED.store(true, Ordering::SeqCst);
    *SECRET.lock() = work_secret.clone();
    if let Some(secret) = work_secret {
        tokio::spawn(apply_host_config(rt.clone(), ctx.session.clone(), secret, cse.clone()));
    }
    // `setOnControlRequestSent`, after the asks already waiting on the
    // host went to the client (`getPendingPermissionRequests`).
    for frame in transport::pending_redelivery().permissions {
        request_sent(&frame);
    }
    let session_id = rt.current_conversation_id().unwrap_or_default();
    crate::skills::debug_log_line("[bridge:sdk] State change: connected");
    Ok(Reply::body(attached_answer(&cse, epoch, keeps)).with_after(bridge_state("connected", None, Some(epoch), None, false, &session_id)))
}

pub async fn teardown(reason: &str) {
    let link = STATE.lock().link.take();
    if let Some(link) = link {
        release(link, reason).await;
    }
}

pub async fn shutdown() {
    teardown("host_exit").await;
}

async fn release(link: Link, reason: &str) {
    link.pump.abort();
    clear_host_state(&link.session).await;
    link.bridge.teardown(reason).await;
}

async fn clear_host_state(session: &SessionHandle) {
    ATTACHED.store(false, Ordering::SeqCst);
    FORWARDED.lock().clear();
    permission_forward::reset();
    *TURN_USER.lock() = None;
    *HELD_SECRET.lock() = None;
    *SECRET.lock() = None;
    undo_host_config(session).await;
}

fn session_rows(rt: &Runtime) -> Vec<Value> {
    if !rt.session_persistence {
        return UNSAVED.lock().clone().unwrap_or_default();
    }
    let path = rt.session.lock().ok().and_then(|guard| guard.as_ref().map(|session| session.path.clone()));
    path.map(|path| crate::session::read_rows(&path)).unwrap_or_default()
}

fn content_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let texts: Vec<&str> = blocks.iter().filter(|block| block["type"] == "text").filter_map(|block| block["text"].as_str()).collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

fn title_of(text: &str) -> Option<String> {
    static SENTENCE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^(?s)(.*?[.!?])\s").expect("sentence pattern"));
    let text = text.trim();
    let first = SENTENCE.captures(text).and_then(|caps| caps.get(1)).map_or(text, |found| found.as_str());
    let title = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        return None;
    }
    if title.chars().count() > TITLE_CHARS {
        return Some(format!("{}\u{2026}", title.chars().take(TITLE_CHARS - 1).collect::<String>()));
    }
    Some(title)
}

fn typed_prompt(row: &Value) -> bool {
    row["type"] == "user"
        && row.bool_at("isMeta") != Some(true)
        && row.bool_at("isCompactSummary") != Some(true)
        && !row["message"]["content"].as_array().is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_result"))
}

fn message_title(rows: &[Value]) -> Option<String> {
    rows.iter()
        .rev()
        .filter(|row| typed_prompt(row))
        .filter_map(|row| content_text(&row["message"]["content"]))
        .filter(|text| !text.trim_start().starts_with('<'))
        .find_map(|text| title_of(&text))
}

fn eligible(row: &Value) -> bool {
    let kind = row["type"].as_str();
    if !matches!(kind, Some("user" | "assistant")) || row.get("message").is_none() || row.str_at("uuid").is_none() {
        return false;
    }
    if row.bool_at("isVirtual") == Some(true) || row.bool_at("isSidechain") == Some(true) {
        return false;
    }
    if row.pointer("/origin/kind").and_then(Value::as_str) == Some("voice-call") {
        return false;
    }
    // A synthetic assistant row with nothing to say is not shown.
    !(kind == Some("assistant")
        && row.pointer("/message/model").and_then(Value::as_str) == Some("<synthetic>")
        && content_text(&row["message"]["content"]).unwrap_or_default().is_empty())
}

fn passed_over(row: &Value) -> bool {
    let flag = |key: &str| row.get(key).and_then(Value::as_bool) == Some(true);
    match row["type"].as_str() {
        Some("progress") => true,
        Some("system") => row["subtype"].as_str() != Some("local_command") || flag("isDisplayOnly"),
        Some("user") => flag("isVirtual"),
        Some("assistant") => flag("isVirtual") || (flag("isApiErrorMessage") && row.pointer("/message/model").and_then(Value::as_str) == Some("<synthetic>")),
        Some("attachment") => matches!(
            row.pointer("/attachment/type").and_then(Value::as_str),
            Some(
                "thinking_drop"
                    | "tool_results_cut"
                    | "credential_org"
                    | "tool_offer_record"
                    | "attachment_answer"
                    | "prompt_snapshot"
                    | "prompt_render_point"
                    | "whole_texts_withdrawn"
                    | "blocked_prompts_withdrawn"
                    | "deferred_tools_record"
            )
        ),
        _ => false,
    }
}

fn resumed_spans(rows: &[&Value]) -> Vec<(usize, usize)> {
    let assistant = |at: usize| rows[at]["type"] == "assistant";
    let resumed = |at: usize| assistant(at) && rows[at].bool_at("resumedFromIncompleteThinking") == Some(true);
    let id = |at: usize| &rows[at]["message"]["id"];
    let mut spans = Vec::new();
    let mut start = 0;
    while start < rows.len() {
        if !resumed(start) {
            start += 1;
            continue;
        }
        let mut from = start;
        let mut back = start as isize - 1;
        loop {
            while back >= 0 && passed_over(rows[back as usize]) {
                back -= 1;
            }
            if back < 0 || !assistant(back as usize) {
                break;
            }
            let message = id(back as usize);
            let mut first = back as usize;
            while back >= 0 {
                let at = back as usize;
                if assistant(at) {
                    if id(at) != message {
                        break;
                    }
                    first = at;
                    back -= 1;
                } else if passed_over(rows[at]) {
                    back -= 1;
                } else {
                    let mut earlier = back;
                    while earlier >= 0 && (!assistant(earlier as usize) || passed_over(rows[earlier as usize])) {
                        earlier -= 1;
                    }
                    if earlier >= 0 && id(earlier as usize) == message {
                        first = earlier as usize;
                        back = earlier - 1;
                    } else {
                        break;
                    }
                }
            }
            from = first;
            if !resumed(first) {
                break;
            }
        }
        // On over its parts and the resumptions after it.
        let mut to = start;
        let mut message = id(start);
        let mut next = start + 1;
        loop {
            let mut at = next;
            while at < rows.len() && passed_over(rows[at]) {
                at += 1;
            }
            if at < rows.len() && assistant(at) {
                if id(at) == message {
                    (to, next) = (at, at + 1);
                    continue;
                }
                if resumed(at) {
                    (to, message, next) = (at, id(at), at + 1);
                    continue;
                }
                break;
            }
            let mut later = at;
            while later < rows.len() && (!assistant(later) || passed_over(rows[later])) {
                later += 1;
            }
            if later < rows.len() && id(later) == message {
                (to, next) = (later, later + 1);
                continue;
            }
            break;
        }
        spans.push((from, to));
        start = next.max(start + 1);
    }
    spans
}

fn capped(rows: Vec<&Value>, cap: usize) -> Vec<&Value> {
    if cap == 0 || rows.len() <= cap {
        return rows;
    }
    let mut cut = rows.len() - cap;
    if let Some(&(from, _)) = resumed_spans(&rows).iter().find(|&&(from, to)| cut > from && cut <= to) {
        cut = from;
    }
    rows[cut..].to_vec()
}

/// The automatic title is derived from a prompt, so it must use the same
/// history as the initial event upload. A later pointer cannot clear a hold.
pub(crate) fn shareable_history<'a>(rows: &'a [Value], login: &repl::Owner, host_target: bool) -> &'a [Value] {
    for row in rows {
        let (account, org) = match row.str_at("type") {
            Some("history-suppression") => return &[],
            Some("session-owner") => (row.non_empty_str("accountUuid"), row.non_empty_str("organizationUuid")),
            Some("bridge-session") => (row.non_empty_str("ownerAccountUuid"), row.non_empty_str("ownerOrganizationUuid")),
            Some("attachment") if row["attachment"]["type"] == "credential_org" => {
                let recorded = row["attachment"].non_empty_str("organizationUuid");
                if recorded.is_some_and(|org| !login.organization.as_deref().is_some_and(|now| org.eq_ignore_ascii_case(now))) {
                    return &[];
                }
                continue;
            }
            _ => continue,
        };
        if account.is_some() && (host_target || login.account.is_some())
            && (account != login.account.as_deref() || org != login.organization.as_deref())
        {
            crate::skills::debug_log_line("[bridge:repl] This conversation names another sign-in: starting with history channels suppressed");
            return &[];
        }
    }
    rows
}

pub(super) fn history<'a>(rows: impl IntoIterator<Item = &'a Value>) -> Vec<Value> {
    let eligible: Vec<&Value> = rows.into_iter().filter(|row| eligible(row)).collect();
    let total = eligible.len();
    let kept = capped(eligible, HISTORY_CAP);
    if kept.len() < total {
        crate::skills::debug_log_line(&format!("[remote-bridge] Capped initial flush: {total} -> {} (cap={HISTORY_CAP})", kept.len()));
    }
    kept.into_iter()
        .map(|row| {
            json!({
                "type": row["type"],
                "message": row["message"],
                "parent_tool_use_id": null,
                "uuid": row["uuid"],
                "timestamp": row.get("timestamp").cloned().unwrap_or(Value::Null),
                "session_id": "",
                "historical": true,
            })
        })
        .collect()
}

async fn model_requests(mut requests: UnboundedReceiver<(Ctx, Option<String>)>) {
    while let Some((ctx, model)) = requests.recv().await {
        let mut request = Map::new();
        request.insert("subtype".into(), json!("set_model"));
        request.insert("model".into(), model.map_or(Value::Null, Value::String));
        let id = ctx.request_id.clone();
        let answer = serve_as_host(ctx, "set_model", request).await.map(|_| ()).map_err(|error| error.message);
        repl::answer_set_model(&id, repl::SetModelAnswer::Now(answer));
    }
}

async fn pump(rt: Arc<Runtime>, session: SessionHandle, mut events: UnboundedReceiver<Event>, epoch: u64, pin: Option<super::owner_pin::Pin>) {
    let watch_owner = async move {
        let Some(mut owner) = pin else { return std::future::pending().await };
        while !owner.changed() {
            tokio::time::sleep(super::owner_pin::LOOK_EVERY).await;
        }
        owner
    };
    // Hooks can delay an earlier switch. Keep switches in delivery order
    // while still handling permission answers and interrupts.
    let (models, requests) = tokio::sync::mpsc::unbounded_channel();
    let switches = model_requests(requests);
    let queue_generation = Arc::new(Mutex::new(0));
    tokio::pin!(watch_owner, switches);
    let owner = loop {
        tokio::select! {
            biased;
            owner = &mut watch_owner => break owner,
            _ = &mut switches => return,
            event = events.recv() => {
                let Some(event) = event else { return };
                handle(&rt, &session, event, epoch, &models, &queue_generation).await;
            }
        }
    };
    let link = STATE.lock().link.take_if(|link| link.epoch == epoch);
    if let Some(link) = link {
        clear_host_state(&session).await;
        emit_state(&rt, "failed", Some(super::owner_pin::OWNER_CHANGED), Some(epoch), Some("terminal"), false);
        link.bridge.teardown_owner_changed(owner.token().to_string(), owner.owner().organization.clone()).await;
    }
}

fn ctx(rt: &Arc<Runtime>, session: &SessionHandle, request_id: &str) -> Ctx {
    Ctx { rt: rt.clone(), session: session.clone(), request_id: request_id.to_string(), cancel: CancellationToken::new() }
}

async fn serve_as_host(ctx: Ctx, subtype: &str, request: Map<String, Value>) -> HandlerResult {
    let Some(&(handler, _)) = crate::sdk_control::registry().get(subtype) else {
        return Err(ControlError::unsupported(subtype));
    };
    handler(ctx, request).await
}

pub(crate) fn consumed(uuid: &str) {
    let mut state = STATE.lock();
    if let Some(link) = state.link.as_mut() {
        if let Some(event_id) = link.unread.remove(uuid) {
            link.bridge.steps(vec![Step::Processed(event_id)]);
        }
    }
}

async fn handle(rt: &Arc<Runtime>, session: &SessionHandle, event: Event, epoch: u64, models: &tokio::sync::mpsc::UnboundedSender<(Ctx, Option<String>)>, queue_generation: &Arc<Mutex<u64>>) {
    match event {
        Event::Prompt { event_id, uuid, text, author, typed, attachments, routine } => {
            let rt = rt.clone();
            let generation = *queue_generation.lock();
            let queue_generation = queue_generation.clone();
            tokio::spawn(async move {
                let human = author == Author::Human;
                let mut resolved = super::attachments::Resolved::default();
                let text = if attachments.is_empty() {
                    text
                } else {
                    let dir = super::attachments::uploads_dir(&rt.current_conversation_id().unwrap_or_default());
                    let token = super::api::access_token().await;
                    let model = rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
                    resolved = super::attachments::resolve(&attachments, &dir, &repl::api_base(), token.as_deref(), human.then_some(model.as_str())).await;
                    super::attachments::with_prefix(&text, &resolved.prefix)
                };
                // Stop also covers prompts still fetching their attachments.
                let current = queue_generation.lock();
                if *current != generation {
                    let state = STATE.lock();
                    if let Some(link) = state.link.as_ref().filter(|link| link.epoch == epoch) {
                        link.bridge.steps(vec![Step::Processed(event_id)]);
                    }
                    return;
                }
                let queued = uuid::Uuid::new_v4().to_string();
                {
                    let mut state = STATE.lock();
                    let Some(link) = state.link.as_mut().filter(|link| link.epoch == epoch) else { return };
                    if link.unread.values().any(|id| *id == event_id) {
                        return;
                    }
                    link.unread.insert(queued.clone(), event_id);
                }
                let text = if human { text } else { crate::peer::prompt(&text) };
                let prompt = if resolved.images.is_empty() && resolved.reminders.is_empty() && routine.is_none() {
                    crate::transcript::InputContent::Text(text)
                } else {
                    let mut blocks = resolved.images;
                    if !text.trim().is_empty() { blocks.push(crate::api::ContentBlock::text(text)); }
                    blocks.extend(routine.map(crate::api::ContentBlock::text));
                    blocks.extend(resolved.reminders.into_iter().map(crate::api::ContentBlock::text));
                    crate::transcript::InputContent::Blocks(blocks)
                };
                crate::sdk_control::reader::enqueue_bridge(&rt, prompt, uuid, typed, human, queued);
            });
        }
        Event::Interrupt { is_no_stop, spares_background_tasks, cancel_queued, cancel_loop_wakeups, source } => {
            if !is_no_stop && cancel_queued {
                *queue_generation.lock() += 1;
            }
            interrupt(rt, session, is_no_stop, spares_background_tasks, cancel_queued, cancel_loop_wakeups, source).await;
        }
        Event::QueuedNotification(frame) => crate::tools::read_notifications::ingest(rt, &frame),
        Event::SetModel { request_id, model } => {
            let _ = models.send((ctx(rt, session, &request_id), model));
        }
        Event::SideQuestion { request_id, question, history, cancel } => {
            let ctx = ctx(rt, session, &request_id);
            let token = ctx.cancel.clone();
            tokio::spawn(async move {
                cancel.notified().await;
                token.cancel();
            });
            tokio::spawn(async move {
                let rows: Vec<Value> = history
                    .iter()
                    .map(|row| {
                        let mut value = json!({"question": row.question, "response": row.response});
                        if let Some(notice) = &row.fallback_notice {
                            value["fallback_notice"] = json!(notice);
                        }
                        value
                    })
                    .collect();
                let mut request = Map::new();
                request.insert("subtype".into(), json!("side_question"));
                request.insert("question".into(), json!(question));
                request.insert("history".into(), Value::Array(rows));
                let answer = serve_as_host(ctx, "side_question", request).await.map(|reply| reply.response.unwrap_or(Value::Null)).map_err(|error| error.message);
                repl::answer_side_question(&request_id, answer);
            });
        }
        Event::ForkConversation { request_id, request } => {
            let ctx = ctx(rt, session, &request_id);
            tokio::spawn(async move {
                let mut map = request.as_object().cloned().unwrap_or_default();
                map.insert("subtype".into(), json!("fork_conversation"));
                let answer = serve_as_host(ctx, "fork_conversation", map).await.map(|reply| reply.response.unwrap_or(Value::Null)).map_err(|error| error.message);
                repl::answer_fork(&request_id, answer);
            });
        }
        Event::Initialize { request_id } => {
            let model = rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
            let mode = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode.as_str().to_string();
            repl::answer_initialize(&request_id, &model, &mode, &rt.cwd(), rt.disable_slash_commands);
        }
        Event::Connected { .. } | Event::PointerDead => {}
        Event::Reconnecting => emit_state(rt, "reconnecting", None, Some(epoch), None, false),
        Event::Reconnected => {
            let recovered = {
                let mut state = STATE.lock();
                let link = state.link.as_mut().filter(|link| link.epoch == epoch);
                link.and_then(|link| std::mem::take(&mut link.failed).then(|| link.cse.clone()))
            };
            if let Some(cse) = &recovered {
                ATTACHED.store(true, Ordering::SeqCst);
                if let Some(secret) = SECRET.lock().clone() {
                    tokio::spawn(apply_host_config(rt.clone(), session.clone(), secret, cse.clone()));
                }
            }
            emit_state(rt, "connected", None, Some(epoch), None, recovered.is_some());
        }
        Event::Failed(failure) => {
            if let Some(link) = STATE.lock().link.as_mut().filter(|link| link.epoch == epoch) {
                link.failed = true;
            }
            ATTACHED.store(false, Ordering::SeqCst);
            let session = session.clone();
            tokio::spawn(async move { undo_host_config(&session).await });
            emit_state(rt, "failed", Some(&failure.detail), Some(epoch), Some(failure_kind(&failure)), false);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BridgeLine {
    Text,
    Run,
    Refused(String),
}

fn builtin_command(name: &str, rt: &Runtime) -> Option<&'static crate::commands::SlashCommand> {
    let registry = || crate::commands::SLASH_COMMANDS.iter().chain(crate::commands::HIDDEN_COMMANDS).chain(crate::commands::open_gated_commands());
    // `settings` is `/config`'s alias and also listed under `/autocompact`
    // ahead of it, so aliases are looked up from the end.
    registry()
        .find(|command| command.name.trim_start_matches('/') == name)
        .or_else(|| registry().collect::<Vec<_>>().into_iter().rev().find(|command| command.aliases.contains(&name)))
        .filter(|command| command.name != "/remote-control" || crate::cloud::claude_ai_command_enabled(rt.api.has_auth()))
}

fn custom_or_skill(name: &str, rt: &Runtime) -> bool {
    let cwd = rt.cwd();
    crate::commands::find_custom(&crate::commands::dispatchable_commands(&cwd), name).is_some()
        || crate::skills::discover(&cwd)
            .iter()
            .any(|skill| skill.path.is_some() && (skill.name == name || skill.front_name.as_deref() == Some(name)))
}

pub(crate) fn bridge_line(line: &str, typed: bool, rt: &Runtime) -> BridgeLine {
    use super::commands::{self, Dispatch};
    if !typed || rt.disable_slash_commands {
        return BridgeLine::Text;
    }
    let Some((name, _)) = crate::skills::slash_parts(line).filter(|(name, _)| !name.is_empty()) else {
        return BridgeLine::Text;
    };
    let (canonical, dispatch) = if let Some(command) = builtin_command(name, rt) {
        (command.name.trim_start_matches('/').to_string(), commands::registry_dispatch(command))
    } else if matches!(name, "usage-credits" | "extra-usage") && crate::usage_credits::enabled() {
        (name.to_string(), commands::dispatch(name, false))
    } else if custom_or_skill(name, rt) {
        (name.to_string(), commands::dispatch(name, true))
    } else {
        return BridgeLine::Text;
    };
    match dispatch {
        Dispatch::Run => BridgeLine::Run,
        Dispatch::Refuse => BridgeLine::Refused(commands::refusal(&canonical)),
    }
}

async fn interrupt(rt: &Arc<Runtime>, session: &SessionHandle, is_no_stop: bool, spares_background_tasks: bool, cancel_queued: bool, cancel_loop_wakeups: bool, source: &'static str) {
    if is_no_stop {
        crate::sdk_control::session::interrupt::stop_running_turn(rt, session, Some(crate::interrupt_hook::Label::client(source)));
        return;
    }
    let mut request = Map::new();
    request.insert("subtype".into(), json!("interrupt"));
    request.insert("interrupted_by".into(), json!(source));
    request.insert("spare_background_tasks".into(), json!(spares_background_tasks));
    request.insert("cancel_queued".into(), json!(cancel_queued));
    request.insert("cancel_loop_wakeups".into(), json!(cancel_loop_wakeups));
    if let Ok(reply) = crate::sdk_control::session::interrupt::interrupt(ctx(rt, session, ""), request).await {
        for frame in reply.after {
            let _ = crate::output::emit(&frame);
        }
    }
}

fn worker_state(status: &str) -> Value {
    json!({"worker_status": status, "requires_action_details": null, "internal_metadata": {"reply_degraded": false}})
}

static UNSAVED: Mutex<Option<Vec<Value>>> = parking_lot::const_mutex(None);

fn remember(frame: &Value) {
    let mut unsaved = UNSAVED.lock();
    let Some(rows) = unsaved.as_mut() else { return };
    match frame["type"].as_str() {
        Some("user" | "assistant") if frame["parent_tool_use_id"].is_null() && frame.bool_at("isReplay") != Some(true) => {
            rows.push(frame.clone());
        }
        Some("conversation_reset") => rows.clear(),
        Some("system") if frame["subtype"] == "compact_boundary" => rows.clear(),
        _ => {}
    }
}

pub(crate) fn turn_started(rt: &Runtime, items: &[crate::transcript::Queued]) {
    if !rt.session_persistence {
        let mut unsaved = UNSAVED.lock();
        unsaved.get_or_insert_with(Vec::new).extend(items.iter().map(crate::sdk_control::session::lifecycle::prompt_replay));
    }
    if !attached() {
        return;
    }
    for item in items {
        consumed(&item.uuid);
    }
    let frames: Vec<Value> = items.iter().map(crate::sdk_control::session::lifecycle::prompt_replay).collect();
    *TURN_USER.lock() = frames.first().and_then(|frame| frame["uuid"].as_str()).map(str::to_string);
    repl::mirror_live(|cse| {
        let events = frames
            .into_iter()
            .map(|mut frame| {
                if let Some(map) = frame.as_object_mut() {
                    map.remove("isReplay");
                    map.insert("session_id".into(), json!(cse));
                }
                frame
            })
            .collect();
        vec![Step::Put(worker_state("running")), Step::Events(events)]
    });
}

pub(crate) fn tee(frame: &Value) {
    remember(frame);
    if !attached() {
        return;
    }
    let turn_user = TURN_USER.lock().clone();
    let asks_waiting = !FORWARDED.lock().is_empty();
    repl::mirror_live(|cse| mirrored(frame, cse, turn_user.as_deref(), asks_waiting));
}

fn gate(name: &str, default: bool) -> bool {
    match crate::config::growthbook_feature(name) {
        Some(Value::Bool(value)) => value,
        _ => default,
    }
}

fn on_session(frame: &Value, cse: &str) -> Value {
    let mut frame = frame.clone();
    if let Some(map) = frame.as_object_mut() {
        map.remove("written_at");
        map.insert("session_id".into(), json!(cse));
    }
    frame
}

const LIVE_SYSTEM: [&str; 11] = [
    "session_title_changed",
    "task_started",
    "task_progress",
    "task_updated",
    "task_notification",
    "background_tasks_changed",
    "thinking_tokens",
    "api_retry",
    "code_change_published",
    "vcs_state_changed",
    "file_attachments_missing",
];

fn partial_delta(frame: &Value, cse: &str, turn_user: Option<&str>) -> Value {
    let mut event = on_session(frame, cse);
    if let Some(map) = event.as_object_mut() {
        let named = map.str_at("user_message_uuid").map(str::to_string);
        for key in ["user_message_uuid", "user_message_uuids", "resume_reason", "owed_rows"] {
            map.remove(key);
        }
        if let Some(named) = named.filter(|named| Some(named.as_str()) == turn_user) {
            map.insert("user_message_uuid".into(), json!(named));
            map.insert("user_message_uuids".into(), json!([named]));
        }
    }
    event
}

pub(crate) fn fallback_notice(frame: &Value, cse: &str) -> Option<Value> {
    (frame["type"] == "system"
        && matches!(frame["subtype"].as_str(), Some("model_fallback" | "model_refusal_fallback"))
        && frame["scope"] != "local" && frame["parent_tool_use_id"].is_null())
        .then(|| on_session(frame, cse))
}

fn mirrored(frame: &Value, cse: &str, turn_user: Option<&str>, asks_waiting: bool) -> Vec<Step> {
    let kind = frame["type"].as_str().unwrap_or("");
    let events = match kind {
        "user" | "assistant" => {
            if frame.bool_at("isReplay") == Some(true) {
                return Vec::new();
            }
            if !frame["parent_tool_use_id"].is_null() {
                let opens_with_tool = frame["message"]["content"][0]["type"].as_str().is_some_and(|block| matches!(block, "tool_use" | "tool_result"));
                if !gate("tengu_bridge_subagent_frames", true) || !(gate("tengu_bridge_subagent_text", false) || opens_with_tool) {
                    return Vec::new();
                }
            }
            vec![on_session(frame, cse)]
        }
        "stream_event" => {
            if !frame["parent_tool_use_id"].is_null() || frame["event"]["type"] == "ping" {
                return Vec::new();
            }
            if !gate("tengu_bridge_partial_messages", false) || !gate("tengu_breezy_blanket", true) {
                return Vec::new();
            }
            vec![partial_delta(frame, cse, turn_user)]
        }
        "conversation_reset" | "active_goal" => vec![on_session(frame, cse)],
        "system" => {
            let subtype = frame["subtype"].as_str().unwrap_or("");
            let shown = match subtype {
                "model_fallback" | "model_refusal_fallback" => return fallback_notice(frame, cse)
                    .map_or_else(Vec::new, |notice| vec![Step::Events(vec![notice])]),
                "status" => frame["status"] != "requesting" && gate("tengu_luminous_seal", true),
                "informational" => frame["tag"] == "auto_compact_window",
                _ => LIVE_SYSTEM.contains(&subtype),
            };
            if !shown {
                return Vec::new();
            }
            vec![on_session(frame, cse)]
        }
        "result" => {
            let mut steps = Vec::new();
            if !asks_waiting {
                steps.push(Step::Put(worker_state("idle")));
            }
            steps.push(Step::Events(vec![result_event(frame, cse, turn_user)]));
            return steps;
        }
        _ => return Vec::new(),
    };
    vec![Step::Events(events)]
}

fn result_event(result: &Value, cse: &str, turn_user: Option<&str>) -> Value {
    let mut event = Map::new();
    event.insert("type".into(), json!("result"));
    if let Some(uuid) = turn_user {
        event.insert("user_message_uuid".into(), json!(uuid));
    }
    let zero = repl::result_event(cse, None, 0, None);
    for key in ["duration_ms", "duration_api_ms", "total_cost_usd", "usage", "modelUsage", "permission_denials", "session_id", "uuid"] {
        event.insert(key.into(), zero[key].clone());
    }
    event.insert("is_error".into(), result.get("is_error").cloned().unwrap_or(json!(false)));
    event.insert("num_turns".into(), result.get("num_turns").cloned().unwrap_or(json!(0)));
    event.insert("stop_reason".into(), result.get("stop_reason").cloned().unwrap_or(Value::Null));
    if let Some(reason) = result.get("terminal_reason") {
        event.insert("terminal_reason".into(), reason.clone());
    }
    let subtype = result["subtype"].as_str().unwrap_or("success");
    event.insert("subtype".into(), json!(subtype));
    if subtype == "success" {
        let shows_text = result["is_error"] == true && result.get("structured_output").is_none();
        let text = if shows_text { result["result"].as_str().unwrap_or_default() } else { "" };
        event.insert("result".into(), json!(text));
        if let Some(status) = result.get("api_error_status").filter(|status| !status.is_null()) {
            event.insert("api_error_status".into(), status.clone());
        }
        for key in ["api_error_code", "api_error_type", "api_error_origin", "api_error"] {
            if let Some(value) = result.get(key) {
                event.insert(key.into(), value.clone());
            }
        }
    } else {
        event.insert("errors".into(), json!([]));
    }
    Value::Object(event)
}

pub(crate) fn request_sent(frame: &Value) {
    if !attached() || frame.pointer("/request/subtype").and_then(Value::as_str) != Some("can_use_tool") {
        return;
    }
    if let Some(forwarded) = permission_forward::forward_frame(frame.clone()) {
        FORWARDED.lock().insert(forwarded.request_id);
    }
}

pub(crate) fn request_resolved(request_id: &str) {
    if FORWARDED.lock().remove(request_id) {
        permission_forward::settle(request_id, None);
    }
}

pub(crate) fn answer(payload: &Value) -> bool {
    let Some(request_id) = payload.pointer("/response/request_id").and_then(Value::as_str) else { return false };
    if !FORWARDED.lock().contains(request_id) {
        return false;
    }
    if transport::inject_remote_response(payload) {
        FORWARDED.lock().remove(request_id);
        permission_forward::forget(request_id);
    }
    true
}

fn claims_session(claim: &str, session: &str) -> bool {
    if claim == session {
        return true;
    }
    let tail = |id: &str| id.rsplit('_').next().unwrap_or(id).to_string();
    let (a, b) = (tail(claim), tail(session));
    a.len() >= 4 && a == b
}

fn secret_token(secret: &str, cse: &str) -> Result<String, String> {
    let token = super::standalone::decode_secret(secret).map_err(str::to_string)?.session_ingress_token;
    let claim = crate::gateway_signin::jwt_payload(&token).and_then(|payload| payload.str_at("session_id").map(str::to_string));
    match claim {
        None => Err("token carries no session_id claim".into()),
        Some(claim) if !claims_session(&claim, cse) => Err("token is for a different session".into()),
        Some(_) => Ok(token),
    }
}

fn token_expiry(token: &str) -> Option<i64> {
    crate::gateway_signin::jwt_payload(token)?.get("exp")?.as_i64()
}

pub(super) async fn work_secret_credentials(secret: &str, cse: &str) -> Result<(String, u64), Failure> {
    let token = secret_token(secret, cse).map_err(|reason| {
        crate::skills::debug_log_line(&format!("[bridge:repl] Skipping: work secret rejected: {reason}"));
        Failure { detail: format!("Remote Control could not attach: work secret rejected: {reason}"), kind: FailureKind::Terminal, was_connected: false }
    })?;
    crate::skills::debug_log_line(&format!("[bridge:repl] Attaching {cse} with the host's work secret (worker-credential path)"));
    let epoch = register(&token, cse).await.ok_or_else(|| Failure {
        detail: "Remote credentials fetch failed \u{2014} see debug log".into(),
        kind: FailureKind::Terminal,
        was_connected: false,
    })?;
    Ok((token, epoch))
}

async fn register(token: &str, cse: &str) -> Option<u64> {
    match super::api::register_worker(&super::api::sdk_url(&repl::api_base(), cse), token).await {
        Ok(epoch) => {
            let expiry = token_expiry(token);
            let left = expiry.map_or(2100, |exp| (exp - chrono::Utc::now().timestamp()).max(0));
            crate::skills::debug_log_line(&format!("[bridge:work-secret] registered worker epoch={epoch} expires_in={left}s"));
            *HELD_SECRET.lock() = Some((token.to_string(), expiry));
            u64::try_from(epoch).ok()
        }
        Err(error) => {
            crate::skills::debug_log_line(&format!("[bridge:work-secret] /worker/register failed: {error}"));
            None
        }
    }
}

pub(super) async fn refresh_work_secret(cse: &str, worker: &super::worker::WorkerTransport) {
    let mut request = Map::new();
    request.insert("subtype".into(), json!("remote_control_work_secret"));
    request.insert("session_id".into(), json!(cse));
    let asked = tokio::time::timeout(WORK_SECRET_WAIT, transport::request_host(request, None)).await;
    let secret = match asked {
        Ok(Ok(answer)) => answer.non_empty_str("work_secret").map(str::to_string),
        Ok(Err(_)) | Err(_) => {
            crate::skills::debug_log_line("[bridge:work-secret] host refresh request failed");
            return;
        }
    };
    let Some(secret) = secret else {
        crate::skills::debug_log_line("[bridge:work-secret] host has no fresh secret yet");
        return;
    };
    let token = match secret_token(&secret, cse) {
        Ok(token) => token,
        Err(reason) => {
            crate::skills::debug_log_line(&format!("[bridge:work-secret] fresh secret rejected: {reason}"));
            return;
        }
    };
    let held = HELD_SECRET.lock().clone();
    if let Some((held_token, held_exp)) = held {
        let not_fresher = token == held_token || matches!((held_exp, token_expiry(&token)), (Some(held), Some(fresh)) if fresh <= held);
        if not_fresher {
            crate::skills::debug_log_line("[bridge:work-secret] host returned a secret no fresher than the registered one");
            return;
        }
    }
    if register(&token, cse).await.is_some() {
        worker.set_token(token);
    }
}

static SECRET: Mutex<Option<String>> = parking_lot::const_mutex(None);
static WRITTEN: Mutex<Option<(Option<String>, Option<String>)>> = parking_lot::const_mutex(None);
static PICKED: Mutex<Option<(String, String)>> = parking_lot::const_mutex(None);
static SEEDED: Mutex<Option<(String, String)>> = parking_lot::const_mutex(None);

const ARGS_ALLOWED: [&str; 5] = ["model", "fallback-model", "effort", "disallowed-tools", "disallowedTools"];
const ARGS_DISALLOWED: [&str; 2] = ["disallowed-tools", "disallowedTools"];
const ARG_APPEND: &str = "append-system-prompt";
const META_SERVER: &str = "claude-code-remote";

fn server_config_on() -> bool {
    crate::config::growthbook_feature("tengu_bridge_apply_server_session_config") != Some(Value::Bool(false))
}

fn secret_json(secret: &str) -> Result<Map<String, Value>, &'static str> {
    use base64::Engine;
    super::standalone::decode_secret(secret)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(secret.trim_end_matches('=')).map_err(|_| "secret_did_not_decode")?;
    serde_json::from_slice::<Value>(&bytes).ok().and_then(|value| value.as_object().cloned()).ok_or("secret_did_not_decode")
}

fn lane_session(secret: &str, cse: &str) -> String {
    let claim = super::standalone::decode_secret(secret)
        .ok()
        .and_then(|decoded| crate::gateway_signin::jwt_payload(&decoded.session_ingress_token))
        .and_then(|payload| payload.str_at("session_id").map(str::to_string));
    claim.filter(|claim| claims_session(claim, cse)).unwrap_or_else(|| cse.to_string())
}

fn tool_list(text: &str) -> Vec<String> {
    let (mut out, mut current, mut inside) = (Vec::new(), String::new(), false);
    for c in text.chars() {
        match c {
            '(' => {
                inside = true;
                current.push(c);
            }
            ')' => {
                inside = false;
                current.push(c);
            }
            ',' | ' ' if !inside => {
                if !current.trim().is_empty() {
                    out.push(current.trim().to_string());
                }
                current.clear();
            }
            _ if !current.is_empty() || !c.is_whitespace() => current.push(c),
            _ => {}
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_string());
    }
    out
}

fn read_args(args: &Map<String, Value>) -> (usize, Option<String>, Vec<String>, usize) {
    let (mut applied, mut append, mut denied, mut other) = (0, None, Vec::new(), 0);
    for (key, value) in args {
        if ARGS_ALLOWED.contains(&key.as_str()) {
            if ARGS_DISALLOWED.contains(&key.as_str()) {
                if let Some(text) = value.as_str() {
                    denied.extend(tool_list(text));
                }
            }
            if value.as_str() != Some("") {
                applied += 1;
            }
        } else if key == ARG_APPEND {
            append = value.as_str().filter(|text| !text.is_empty()).map(str::to_string);
        } else {
            other += 1;
        }
    }
    crate::skills::debug_log_line(&format!(
        "[bridge:server-config] claude_code_args applied={applied} append_prompt={} disallowed_tools={} not_allowlisted={other}",
        if append.is_some() { "present" } else { "unset" },
        denied.len()
    ));
    (applied, append, denied, other)
}

fn meta_entry(config: &Value) -> Result<String, &'static str> {
    use base64::Engine;
    let decoded = config.str_at("content")
        .and_then(|content| base64::engine::general_purpose::STANDARD.decode(content).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let Some(decoded) = decoded else {
        crate::skills::debug_log_at("WARN", "[bridge:server-config] mcp_config did not decode");
        return Err("undecodable");
    };
    let Some(servers) = decoded.obj_at("mcpServers") else {
        crate::skills::debug_log_at("WARN", "[bridge:server-config] mcp_config has no mcpServers");
        return Err("undecodable");
    };
    let others = servers.keys().filter(|name| name.as_str() != META_SERVER).count();
    if others > 0 {
        crate::skills::debug_log_line(&format!("[bridge:server-config] ignoring {others} other server(s) in mcp_config (only {META_SERVER} is honored)"));
    }
    let Some(entry) = servers.get(META_SERVER) else {
        crate::skills::debug_log_line("[bridge:server-config] mcp_config carries no meta entry");
        return Err("no_meta_entry");
    };
    match (entry.str_at("type"), entry.str_at("url")) {
        (Some("http"), Some(url)) => Ok(url.to_string()),
        _ => {
            crate::skills::debug_log_at("WARN", "[bridge:server-config] meta entry is not http");
            Err("not_http")
        }
    }
}

async fn apply_server_config(session: &SessionHandle, rt: &Runtime, secret: &str, cse: &str) {
    let json = match secret_json(secret) {
        Ok(json) => json,
        Err(verdict) => {
            crate::skills::debug_log_at("WARN", &format!("[bridge:server-config] sdk-host lane not applied: {verdict}"));
            return;
        }
    };
    let args = json.get("claude_code_args").filter(|args| !args.is_null());
    let mcp = json.get("mcp_config").filter(|config| !config.is_null());
    if args.is_none() && mcp.is_none() {
        return;
    }
    if !server_config_on() {
        crate::skills::debug_log_at(
            "WARN",
            &format!("[bridge:server-config] not applied sessionId={cse}: gate_off (tengu_bridge_apply_server_session_config=false)"),
        );
        return;
    }
    let (_, append, denied, _) = args.and_then(Value::as_object).map(read_args).unwrap_or_default();
    let meta = mcp.map(meta_entry);
    let mut appended = false;
    if let Some(append) = append {
        if let Some(written) = appended_prompt(crate::sdk_control::initialize::append_system_prompt().as_deref(), &append) {
            crate::sdk_control::initialize::set_append_system_prompt(Some(written.clone()));
            if let Some((_, slot)) = WRITTEN.lock().as_mut() {
                *slot = Some(written);
            }
            crate::sdk_control::initialize::rerender_system(session).await;
        }
        appended = true;
    }
    let deny_rules = deny_tools(rt, denied);
    let meta_state = match meta {
        None | Some(Err(_)) => "unset",
        // The meta server is mounted on the worker's credential by the
        // host-registered MCP machinery, which this build does not carry.
        Some(Ok(_)) => "not-mounted",
    };
    crate::skills::debug_log_line(&format!(
        "[bridge:server-config] sdk-host lane sessionId={cse} appendPrompt={} denyRules={deny_rules} metaMcp={meta_state} extraArgsIgnored=0",
        if appended { "applied" } else { "unset" }
    ));
}

async fn pick_model(rt: &Arc<Runtime>, session: &SessionHandle, lane: &str, model: &str) {
    if PICKED.lock().as_ref().is_some_and(|(at, picked)| at == lane && picked == model) {
        return;
    }
    let mut request = Map::new();
    request.insert("subtype".into(), json!("set_model"));
    request.insert("model".into(), json!(model));
    match serve_as_host(ctx(rt, session, ""), "set_model", request).await {
        Ok(_) => {
            *PICKED.lock() = Some((lane.to_string(), model.to_string()));
            crate::skills::debug_log_line("[bridge:server-config] sdk-host lane model pick applied");
        }
        Err(_) => crate::skills::debug_log_at("WARN", "[bridge:server-config] sdk-host lane model pick refused; the model in force stands"),
    }
}

fn seed_effort(rt: &Runtime, lane: &str, effort: &str) {
    if SEEDED.lock().as_ref().is_some_and(|(at, seeded)| at == lane && seeded == effort) {
        return;
    }
    let model = rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let level = match crate::effort_command::name(effort) {
        Some(crate::effort_command::Named::Level(level)) => crate::model::clamp_effort(&model, level),
        Some(crate::effort_command::Named::Auto) => crate::model::default_effort(&model),
        None => {
            crate::skills::debug_log_at("WARN", "[bridge:server-config] sdk-host lane effort refused; the effort in force stands");
            return;
        }
    };
    *rt.effort.lock().unwrap_or_else(|error| error.into_inner()) = level.clone();
    crate::skills::debug_log_line(&format!("[bridge] effort seeded effort={level} ultracode=false"));
    *SEEDED.lock() = Some((lane.to_string(), effort.to_string()));
    crate::skills::debug_log_line("[bridge:server-config] sdk-host lane effort seeded");
}

async fn apply_host_config(rt: Arc<Runtime>, session: SessionHandle, secret: String, cse: String) {
    undo_host_config(&session).await;
    *WRITTEN.lock() = Some((crate::sdk_control::initialize::append_system_prompt(), None));
    let lane = lane_session(&secret, &cse);
    apply_server_config(&session, &rt, &secret, &cse).await;
    let args = secret_json(&secret).ok().and_then(|json| json.obj_at("claude_code_args").cloned()).unwrap_or_default();
    let pick = |key: &str| args.get(key).and_then(Value::as_str).filter(|value| !value.is_empty()).map(str::to_string);
    let effort_before = rt.effort.lock().unwrap_or_else(|error| error.into_inner()).clone();
    if let Some(model) = pick("model") {
        pick_model(&rt, &session, &lane, &model).await;
    }
    let unchanged = *rt.effort.lock().unwrap_or_else(|error| error.into_inner()) == effort_before;
    if let Some(effort) = pick("effort").filter(|_| server_config_on() && unchanged) {
        seed_effort(&rt, &lane, &effort);
    }
}

async fn undo_host_config(session: &SessionHandle) {
    let Some((host, Some(written))) = WRITTEN.lock().take() else { return };
    let now = crate::sdk_control::initialize::append_system_prompt();
    if let Some(restored) = restored_prompt(host, &written, now.as_deref()) {
        crate::sdk_control::initialize::set_append_system_prompt(restored);
        crate::sdk_control::initialize::rerender_system(session).await;
    }
}

fn appended_prompt(current: Option<&str>, append: &str) -> Option<String> {
    match current {
        Some(current) if current.contains(append) => None,
        Some(current) => Some(format!("{current}\n\n{append}")),
        None => Some(append.to_string()),
    }
}

fn restored_prompt(host: Option<String>, written: &str, now: Option<&str>) -> Option<Option<String>> {
    if now == Some(written) {
        return Some(host);
    }
    let tail = match &host {
        Some(host) => written.get(host.len()..).unwrap_or_default().to_string(),
        None => format!("\n\n{written}"),
    };
    now.filter(|now| now.ends_with(&tail)).map(|now| Some(now[..now.len() - tail.len()].to_string()))
}

fn deny_tools(rt: &Runtime, denied: Vec<String>) -> usize {
    let mut rules: Vec<String> = Vec::new();
    for rule in denied {
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
    for rule in &rules {
        policy.add_rule(&crate::permissions::Decision::Deny, rule.clone(), "session");
    }
    rules.iter().filter(|rule| policy.deny.iter().any(|held| &held.raw == *rule)).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::worker::{WorkerConfig, WorkerTransport};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    struct FakeRc {
        url: String,
        requests: mpsc::UnboundedReceiver<(String, String, Value)>,
        client: mpsc::UnboundedSender<Value>,
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<(String, String, Vec<u8>)> {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&bytes[..end]).to_string();
                let length = head
                    .lines()
                    .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|value| value.trim().parse::<usize>().unwrap_or(0)))
                    .unwrap_or(0);
                if bytes.len() >= end + 4 + length {
                    let mut words = head.split_whitespace();
                    let method = words.next()?.to_string();
                    let path = words.next()?.to_string();
                    return Some((method, path, bytes[end + 4..end + 4 + length].to_vec()));
                }
            }
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
    }

    async fn fake_rc() -> FakeRc {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}/v1/code/sessions/cse_sdk_test", listener.local_addr().unwrap());
        let (record, requests) = mpsc::unbounded_channel();
        let (client, events) = mpsc::unbounded_channel::<Value>();
        let events = Arc::new(tokio::sync::Mutex::new(events));
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let (record, events) = (record.clone(), events.clone());
                tokio::spawn(async move {
                    while let Some((method, path, body)) = read_request(&mut socket).await {
                        if path.contains("/worker/events/stream") {
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                            if socket.write_all(head.as_bytes()).await.is_err() {
                                return;
                            }
                            let mut events = events.lock().await;
                            let mut sequence = 0;
                            while let Some(event) = events.recv().await {
                                sequence += 1;
                                let frame = format!("event: client_event\nid: {sequence}\ndata: {event}\n\n");
                                if socket.write_all(frame.as_bytes()).await.is_err() {
                                    return;
                                }
                            }
                            return;
                        }
                        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let _ = record.send((method, path, body));
                        let answer = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                        if socket.write_all(answer.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        FakeRc { url, requests, client }
    }

    impl FakeRc {
        fn transport(&self) -> WorkerTransport {
            WorkerTransport::new(WorkerConfig { session_url: self.url.clone(), token: "test".into(), epoch: 1, client_platform: "test" })
        }

        async fn event(&mut self, kind: &str, mut wanted: impl FnMut(&Value) -> bool) -> Value {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let (method, path, body) = self.requests.recv().await.expect("fake server stopped");
                    if method != "POST" || !path.ends_with("/worker/events") {
                        continue;
                    }
                    let found = body["events"].as_array().and_then(|events| {
                        events.iter().map(|event| &event["payload"]).find(|payload| payload["type"] == kind && wanted(*payload)).cloned()
                    });
                    if let Some(found) = found {
                        return found;
                    }
                }
            })
            .await
            .expect("the worker never sent the event")
        }

        fn push(&self, payload: Value) {
            let id = uuid::Uuid::new_v4().to_string();
            let _ = self.client.send(json!({"event_id": id, "sequence_num": 1, "event_type": payload["type"], "source": "client", "payload": payload, "created_at": "2026-12-10T00:00:00Z"}));
        }
    }

    fn attach(rt: &Arc<Runtime>, session: &SessionHandle, fake: &FakeRc) -> u64 {
        let mut bridge = repl::serve_for_test("cse_sdk_test", fake.transport());
        let events = bridge.take_events();
        let mut state = STATE.lock();
        state.epochs += 1;
        let epoch = state.epochs;
        let pump = tokio::spawn(pump(rt.clone(), session.clone(), events, epoch, None));
        state.link = Some(Link { bridge, unread: Default::default(), cse: "cse_sdk_test".into(), epoch, failed: false, pump, session: session.clone() });
        drop(state);
        ATTACHED.store(true, Ordering::SeqCst);
        epoch
    }

    fn detach() {
        let link = STATE.lock().link.take();
        ATTACHED.store(false, Ordering::SeqCst);
        FORWARDED.lock().clear();
        permission_forward::reset();
        if let Some(link) = link {
            link.pump.abort();
            drop(link.bridge);
        }
    }

    fn row(kind: &str, uuid: &str, content: Value) -> Value {
        json!({"type": kind, "uuid": uuid, "timestamp": "2026-12-10T00:00:00Z", "message": {"role": kind, "content": content}})
    }

    fn test_rt(name: &str) -> Arc<Runtime> {
        let dir = std::env::temp_dir().join(format!("sdk-bridge-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Arc::new(Runtime::for_test(&dir))
    }

    #[tokio::test]
    async fn enable_answers_with_the_session_and_backfills_the_conversation() {
        let answer = attached_answer("cse_abc", 3, true);
        assert_eq!(answer["session_url"], "https://claude.ai/code/session_abc");
        assert_eq!(answer["connect_url"], "https://claude.ai/code?environment=");
        assert_eq!(answer["environment_id"], "");
        assert_eq!(answer["bridge_epoch"], 3);
        assert_eq!(answer["bridge_session_id"], "cse_abc");
        assert_eq!(answer["keeps_session_on_exit"], true);

        let mut rows = vec![json!({"type": "summary"}), row("user", "u0", json!("Fix the login bug. Then deploy it"))];
        let mut partial = row("assistant", "partial", json!([{"type": "text", "text": "Looking"}]));
        partial["message"]["id"] = json!("msg_1");
        let mut resumed = row("assistant", "resumed", json!([{"type": "text", "text": "Found it"}]));
        resumed["message"]["id"] = json!("msg_2");
        resumed["resumedFromIncompleteThinking"] = json!(true);
        rows.extend([partial, resumed]);
        for index in 0..HISTORY_CAP - 1 {
            rows.push(row("assistant", &format!("a{index}"), json!([{"type": "text", "text": "ok"}])));
        }
        assert_eq!(message_title(&rows).as_deref(), Some("Fix the login bug."));
        let events = history(&rows);
        assert!(events.iter().all(|event| event["historical"] == true));
        assert_eq!(events.len(), HISTORY_CAP + 1);
        assert_eq!(events[0]["uuid"], "partial");
        assert_eq!(events[1]["uuid"], "resumed");
        let mut tool_rows = vec![row("assistant", "call", json!([{"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {}}]))];
        tool_rows.push(row("user", "result", json!([{"type": "tool_result", "tool_use_id": "toolu_1", "content": "x"}])));
        for index in 0..HISTORY_CAP - 1 {
            tool_rows.push(row("assistant", &format!("a{index}"), json!([{"type": "text", "text": "ok"}])));
        }
        let events = history(&tool_rows);
        assert_eq!(events.len(), HISTORY_CAP);
        assert_eq!(events[0]["uuid"], "result");

        let _link = repl::TEST_LINK.lock().await;
        let mut fake = fake_rc().await;
        let rt = test_rt("backfill");
        let session = SessionHandle::default();
        attach(&rt, &session, &fake);
        let backfill: Vec<Value> = history(&rows[..2]).into_iter().map(|event| on_session(&event, "cse_sdk_test")).collect();
        repl::mirror_live(|_| vec![Step::Events(backfill)]);
        let sent = fake.event("user", |event| event["uuid"] == "u0").await;
        assert_eq!(sent["historical"], true);
        assert_eq!(sent["session_id"], "cse_sdk_test");
        detach();
    }

    #[tokio::test]
    async fn remote_receipt_waits_for_consumption() {
        let _link = repl::TEST_LINK.lock().await;
        let mut fake = fake_rc().await;
        let rt = test_rt("receipt");
        let session = SessionHandle::default();
        attach(&rt, &session, &fake);
        fake.push(json!({"type":"user","uuid":uuid::Uuid::new_v4().to_string(),"message":{"role":"user","content":"read me"}}));
        let prompt = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(item) = rt.inbound.lock().unwrap().pop_front() {
                    break item;
                }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        let processed = async {
            while let Some((_, _, body)) = fake.requests.recv().await {
                if body["updates"].as_array().is_some_and(|updates| updates.iter().any(|row| row["status"] == "processed")) {
                    return;
                }
            }
            panic!("delivery lane closed");
        };
        tokio::pin!(processed);
        assert!(tokio::time::timeout(Duration::from_millis(150), &mut processed).await.is_err());
        turn_started(&rt, &[prompt]);
        tokio::time::timeout(Duration::from_secs(5), processed).await.unwrap();
        detach();
    }

    #[tokio::test]
    async fn a_phone_prompt_reaches_the_queue_and_a_stop_stops_the_turn() {
        let _link = repl::TEST_LINK.lock().await;
        let fake = fake_rc().await;
        let rt = test_rt("prompt");
        let session = SessionHandle::default();
        attach(&rt, &session, &fake);

        fake.push(json!({"type": "user", "uuid": "11111111-1111-4111-8111-111111111111", "client_platform": "ios", "message": {"role": "user", "content": "run the tests"}}));
        let queued = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(item) = rt.inbound.lock().unwrap().front().cloned() {
                    return item;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the prompt never reached the queue");
        assert_eq!(queued.content.text_projection(), "run the tests");
        assert_eq!(crate::stream_events::client_uuid_of(&queued.uuid).as_deref(), Some("11111111-1111-4111-8111-111111111111"));
        assert!(crate::sdk_control::reader::is_bridge_origin(&queued.uuid), "a phone's prompt is queued `bridgeOrigin`/`skipSlashCommands`");
        assert!(!crate::sdk_control::reader::is_not_typed(&queued.uuid));

        session.set_turn_running(true);
        fake.push(json!({"type": "control_request", "request_id": "stop-1", "request": {"subtype": "interrupt", "cancel_queued": true}}));
        tokio::time::timeout(Duration::from_secs(10), async {
            while !rt.abort.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the turn was never stopped");
        assert!(rt.inbound.lock().unwrap().is_empty());
        assert!(crate::stream_events::client_uuid_of(&queued.uuid).is_none());
        session.set_turn_running(false);
        detach();
    }

    #[tokio::test]
    async fn a_host_permission_ask_is_mirrored_and_answered_from_the_phone() {
        let _link = repl::TEST_LINK.lock().await;
        let mut fake = fake_rc().await;
        let rt = test_rt("ask");
        let session = SessionHandle::default();
        attach(&rt, &session, &fake);
        transport::opened();

        let ask = tokio::spawn(transport::request_with(
            |id| json!({"type": "control_request", "request_id": id, "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}, "tool_use_id": "toolu_9"}}),
            None,
        ));
        let mirrored = fake.event("control_request", |event| event["request"]["tool_name"] == "Bash").await;
        assert_eq!(mirrored["session_id"], "cse_sdk_test");
        let request_id = mirrored["request_id"].as_str().unwrap().to_string();
        assert!(FORWARDED.lock().contains(&request_id));

        fake.push(json!({"type": "control_response", "response": {"subtype": "success", "request_id": request_id, "response": {"behavior": "allow", "updatedInput": {"command": "ls"}}}}));
        let answer = tokio::time::timeout(Duration::from_secs(10), ask).await.expect("the ask was never answered").unwrap().unwrap();
        assert_eq!(answer["behavior"], "allow");
        assert!(!FORWARDED.lock().contains(&request_id));
        detach();
    }

    #[tokio::test]
    async fn keep_session_on_exit_keeps_the_attached_session() {
        let _link = repl::TEST_LINK.lock().await;
        let fake = fake_rc().await;
        let rt = test_rt("keep");
        let session = SessionHandle::default();
        attach(&rt, &session, &fake);
        assert!(same_session("session_sdk_test", "cse_sdk_test"));
        let ctx = Ctx { rt: rt.clone(), session: session.clone(), request_id: "r1".into(), cancel: CancellationToken::new() };
        let mut request = Map::new();
        request.insert("subtype".into(), json!("remote_control"));
        request.insert("enabled".into(), json!(true));
        request.insert("keep_session_on_exit".into(), json!(true));
        request.insert("reattach_session_id".into(), json!("session_sdk_test"));
        let result = {
            use crate::code_mode::state;
            let _only = state::TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            state::reset();
            state::settle(state::Settled::On { source: "flagSettings" });
            let result = remote_control(ctx, request).await;
            state::reset();
            result
        };
        let reply = result.expect("an attached Code Mode session can be reattached");
        let body = reply.response.unwrap();
        assert_eq!(body["keeps_session_on_exit"], true);
        assert_eq!(body["bridge_session_id"], "cse_sdk_test");
        assert!(STATE.lock().link.as_ref().unwrap().bridge.never_archive());
        detach();
    }

    #[test]
    fn remote_safeguard_switch_only_mirrors_the_main_conversation() {
        let mut frame = json!({"type":"system","subtype":"model_refusal_fallback","scope":"session",
            "original_model":"opus","fallback_model":"sonnet","content":"Switched","session_id":"local"});
        let steps = mirrored(&frame, "cse_test", None, false);
        let [Step::Events(events)] = steps.as_slice() else { panic!() };
        assert_eq!(events[0]["session_id"], "cse_test");
        assert_eq!(events[0]["fallback_model"], "sonnet");
        assert_eq!(events[0]["original_model"], "opus");
        frame["scope"] = json!("local");
        assert!(mirrored(&frame, "cse_test", None, false).is_empty());
    }

    #[test]
    fn the_mirror_sends_what_a_client_shows() {
        let steps = mirrored(&json!({"type": "assistant", "message": {"content": []}, "parent_tool_use_id": null, "session_id": "local", "written_at": "x"}), "cse_1", None, false);
        let Some(Step::Events(events)) = steps.first() else { panic!("an assistant line is mirrored") };
        assert_eq!(events[0]["session_id"], "cse_1");
        assert!(events[0].get("written_at").is_none());
        assert!(mirrored(&json!({"type": "user", "isReplay": true, "parent_tool_use_id": null}), "cse_1", None, false).is_empty());
        assert!(mirrored(&json!({"type": "system", "subtype": "status", "status": "requesting"}), "cse_1", None, false).is_empty());
        let result = json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "num_turns": 2, "stop_reason": null, "result": "boom"});
        let steps = mirrored(&result, "cse_1", Some("u1"), true);
        assert_eq!(steps.len(), 1, "an ask still waiting keeps the worker from idling");
        let Some(Step::Events(events)) = steps.first() else { panic!() };
        assert_eq!(events[0]["user_message_uuid"], "u1");
        assert_eq!(events[0]["errors"], json!([]));
        assert_eq!(events[0]["total_cost_usd"], 0);
        assert!(events[0].get("result").is_none());

        let delta = json!({"type": "stream_event", "event": {"type": "content_block_delta"}, "parent_tool_use_id": null, "user_message_uuid": "u1", "user_message_uuids": ["u1"], "resume_reason": "x"});
        if crate::config::growthbook_feature("tengu_bridge_partial_messages").is_none() {
            assert!(mirrored(&delta, "cse_1", Some("u1"), false).is_empty());
        }
        let shaped = partial_delta(&delta, "cse_1", Some("u1"));
        assert_eq!(shaped["user_message_uuids"], json!(["u1"]));
        assert!(shaped.get("resume_reason").is_none());
        let other = partial_delta(&delta, "cse_1", Some("u2"));
        assert!(other.get("user_message_uuid").is_none() && other.get("user_message_uuids").is_none());
        assert_eq!(other["session_id"], "cse_1");
    }

    #[test]
    fn a_phone_slash_line_runs_only_as_the_bridge_allows() {
        let rt = test_rt("slash");
        assert_eq!(bridge_line("/compact keep the plan", true, &rt), BridgeLine::Run);
        assert_eq!(bridge_line("/permissions", true, &rt), BridgeLine::Refused("/permissions isn't available over Remote Control.".into()));
        assert_eq!(bridge_line("/allowed-tools", true, &rt), BridgeLine::Refused("/permissions isn't available over Remote Control.".into()));
        assert_eq!(bridge_line("/no-such-command-anywhere here", true, &rt), BridgeLine::Text);
        assert_eq!(bridge_line("/permissions", false, &rt), BridgeLine::Text);
        assert_eq!(bridge_line("run the tests", true, &rt), BridgeLine::Text);
    }

    #[test]
    fn a_conversation_recorded_under_another_account_starts_without_its_earlier_messages() {
        let login = repl::Owner { account: Some("a1".into()), organization: Some("o1".into()) };
        let pointer = |account: Value, organization: Value| {
            vec![
                json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "hi"}}),
                json!({"type": "bridge-session", "sessionId": "s", "bridgeSessionId": "cse_1", "lastSequenceNum": 0, "ownerAccountUuid": account, "ownerOrganizationUuid": organization}),
            ]
        };
        let own = pointer(json!("a1"), json!("o1"));
        let visible = shareable_history(&own, &login, true);
        assert_eq!(message_title(visible).as_deref(), Some("hi"));
        assert_eq!(history(visible)[0]["message"]["content"], "hi");
        let foreign = pointer(json!("a2"), json!("o1"));
        for rows in [&foreign, &pointer(json!("a1"), json!("o2"))] {
            let visible = shareable_history(rows, &login, false);
            assert_eq!(message_title(visible), None);
            assert!(history(visible).is_empty());
        }
        assert!(shareable_history(&foreign, &repl::Owner::default(), true).is_empty());
        assert_eq!(shareable_history(&foreign, &repl::Owner::default(), false), foreign);
        let unowned = pointer(Value::Null, Value::Null);
        assert_eq!(shareable_history(&unowned, &login, false), unowned);
        for marker in [
            json!({"type": "history-suppression"}),
            json!({"type": "session-owner", "accountUuid": "a2", "organizationUuid": "o1"}),
            json!({"type": "attachment", "attachment": {"type": "credential_org", "organizationUuid": "o2"}}),
            foreign[1].clone(),
        ] {
            let rows = [marker, own[0].clone(), own[1].clone()];
            assert!(shareable_history(&rows, &login, true).is_empty(), "{rows:?}");
        }
    }

    #[test]
    fn an_unsaved_session_backfills_from_its_own_messages() {
        let rt = test_rt("unsaved");
        assert!(!rt.session_persistence);
        let prompt = crate::transcript::Queued {
            content: crate::transcript::InputContent::Text("Summarize the repo. Then stop".into()),
            uuid: "unsaved-prompt".into(),
            delivery: "d".into(),
            arrived: "2026-12-10T00:00:00Z".into(),
            origin: crate::transcript::QueuedOrigin::User,
            priority: crate::transcript::QueuePriority::Next,
        };
        turn_started(&rt, std::slice::from_ref(&prompt));
        tee(&json!({"type": "assistant", "uuid": "unsaved-reply", "parent_tool_use_id": null, "session_id": "s", "message": {"role": "assistant", "content": [{"type": "text", "text": "Done."}]}}));
        tee(&json!({"type": "assistant", "uuid": "unsaved-sub", "parent_tool_use_id": "toolu_1", "session_id": "s", "message": {"role": "assistant", "content": [{"type": "text", "text": "sub"}]}}));
        tee(&json!({"type": "user", "uuid": "unsaved-echo", "isReplay": true, "parent_tool_use_id": null, "message": {"role": "user", "content": "x"}}));
        let rows = session_rows(&rt);
        let ids: Vec<&str> = rows.iter().filter_map(|row| row["uuid"].as_str()).filter(|id| id.starts_with("unsaved-")).collect();
        assert_eq!(ids, ["unsaved-prompt", "unsaved-reply"]);
        let events = history(&rows);
        let prompt_event = events.iter().find(|event| event["uuid"] == "unsaved-prompt").expect("the prompt goes up");
        assert_eq!(prompt_event["historical"], true);
        assert_eq!(prompt_event["message"]["content"], "Summarize the repo. Then stop");
        assert!(events.iter().any(|event| event["uuid"] == "unsaved-reply"));
    }

    #[test]
    fn a_hosts_work_secret_denies_its_tools_and_appends_its_prompt_until_undone() {
        use base64::Engine;
        let encode = |value: Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string());
        let token = format!("e30.{}.sig", encode(json!({"session_id": "session_hostcfg1234"})));
        let args = json!({"append-system-prompt": "Stay on task.", "disallowed-tools": "WebFetch, Bash(rm -rf:*)", "model": "", "not-a-flag": "x"});
        let secret = encode(json!({"version": 1, "session_ingress_token": token, "api_base_url": "https://api.anthropic.com", "claude_code_args": args}));
        let json = secret_json(&secret).expect("the secret reads");
        assert_eq!(secret_json("not base64!"), Err("secret_did_not_decode"));
        assert_eq!(lane_session(&secret, "cse_hostcfg1234"), "session_hostcfg1234", "the token's session in either form");
        assert_eq!(lane_session(&secret, "cse_other9999"), "cse_other9999");

        let (applied, append, denied, other) = read_args(json["claude_code_args"].as_object().unwrap());
        assert_eq!((applied, append.as_deref(), other), (1, Some("Stay on task."), 1), "an empty model adds no flag");
        assert_eq!(denied, ["WebFetch", "Bash(rm -rf:*)"]);
        assert_eq!(tool_list("Read, Bash(git log, *)  Edit"), ["Read", "Bash(git log, *)", "Edit"]);

        let rt = test_rt("host-config");
        assert_eq!(deny_tools(&rt, vec!["WebFetch".into(), "WebFetch".into(), "Bash(rm -rf:*)".into()]), 2);
        let policy = rt.policy.lock().unwrap();
        let session_denies: Vec<&str> = policy.deny.iter().filter(|rule| rule.source == "session").map(|rule| rule.raw.as_str()).collect();
        assert_eq!(session_denies, ["WebFetch", "Bash(rm -rf:*)"]);
        drop(policy);

        assert_eq!(appended_prompt(Some("Host rule."), "Stay on task.").as_deref(), Some("Host rule.\n\nStay on task."));
        assert_eq!(appended_prompt(None, "Stay on task.").as_deref(), Some("Stay on task."));
        assert_eq!(appended_prompt(Some("Host rule.\n\nStay on task."), "Stay on task."), None, "the host's prompt is appended once");
        let written = "Host rule.\n\nStay on task.";
        assert_eq!(restored_prompt(Some("Host rule.".into()), written, Some(written)), Some(Some("Host rule.".into())));
        assert_eq!(
            restored_prompt(Some("Host rule.".into()), written, Some("Newer rule.\n\nStay on task.")),
            Some(Some("Newer rule.".into())),
            "a prompt replaced since keeps its own text"
        );
        assert_eq!(restored_prompt(None, "Stay on task.", Some("Stay on task.")), Some(None));
        assert_eq!(restored_prompt(Some("Host rule.".into()), written, Some("Other entirely")), None);

        let mcp = |servers: Value| json!({"content": base64::engine::general_purpose::STANDARD.encode(json!({"mcpServers": servers}).to_string())});
        assert_eq!(meta_entry(&mcp(json!({"claude-code-remote": {"type": "http", "url": "https://api.anthropic.com/v2/ccr-sessions/-/meta/mcp"}, "x": {}}))), Ok("https://api.anthropic.com/v2/ccr-sessions/-/meta/mcp".into()));
        assert_eq!(meta_entry(&mcp(json!({"x": {}}))), Err("no_meta_entry"));
        assert_eq!(meta_entry(&mcp(json!({"claude-code-remote": {"type": "stdio", "command": "x"}}))), Err("not_http"));
        assert_eq!(meta_entry(&json!({"content": "%%"})), Err("undecodable"));
    }
}
