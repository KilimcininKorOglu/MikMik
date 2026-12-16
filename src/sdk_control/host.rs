use crate::util::ValueExt;
use std::sync::LazyLock;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use super::{transport, ControlError, HostError, Registration};
use crate::config::HookCommand;
use crate::hook_kinds::Reply;

pub fn handlers() -> Vec<Registration> {
    Vec::new()
}

pub async fn ask(build: impl FnOnce(&str) -> Value + Send + 'static) -> Result<Value, HostError> {
    let token = CancellationToken::new();
    let guard = token.clone().drop_guard();
    let task = tokio::spawn(async move { transport::request_with(build, Some(&token)).await });
    let outcome = task.await.unwrap_or(Err(HostError::Closed));
    guard.disarm();
    outcome
}

pub fn control_frame(id: &str, request: &Map<String, Value>) -> Value {
    if flush_applies(request) {
        json!({ "type": "control_request", "request_id": id, "flush": true, "request": request })
    } else {
        json!({ "type": "control_request", "request_id": id, "request": request })
    }
}

pub fn flush_applies(request: &Map<String, Value>) -> bool {
    let subtype = request.str_at("subtype");
    let event = request.get("input").and_then(|input| input.get("hook_event_name")).and_then(Value::as_str);
    let callback = subtype == Some("hook_callback");
    let batch = callback && event == Some("PostToolBatch");
    if !(batch || subtype == Some("mcp_message") || callback && event == Some("PreToolUse")) {
        return false;
    }
    let drifting = crate::config::growthbook_feature("tengu_drifting_dream").and_then(|value| value.as_bool()).unwrap_or(false);
    let permission_hooks = crate::hooks::event_hooks("PermissionRequest").any || crate::hooks::event_hooks("PreToolUse").non_host;
    !(drifting || permission_hooks || batch && crate::hooks::event_hooks("PostToolBatch").non_host)
}

pub async fn ask_request(request: Map<String, Value>) -> Result<Value, HostError> {
    ask(move |id| control_frame(id, &request)).await
}

pub async fn can_use_tool(tool: &str, input: &Value, tool_use_id: &str, metadata: Map<String, Value>) -> Result<Value, HostError> {
    let (tool, input, tool_use_id) = (tool.to_string(), input.clone(), tool_use_id.to_string());
    // The session is `requires_action` while the host decides.
    let _waiting = crate::session_state::waiting();
    let _up = PromptUp::raise();
    ask(move |id| crate::bridge::worker::can_use_tool_request(id, &tool, &input, &tool_use_id, metadata)).await
}

static PROMPTS_UP: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct PromptUp;

impl PromptUp {
    fn raise() -> PromptUp {
        PROMPTS_UP.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        PromptUp
    }
}

impl Drop for PromptUp {
    fn drop(&mut self) {
        PROMPTS_UP.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub fn permission_prompt_up() -> bool {
    PROMPTS_UP.load(std::sync::atomic::Ordering::SeqCst) > 0
}

static DIALOG_KINDS: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Default::default);

pub fn declare_dialog_kinds(kinds: &Value) {
    *DIALOG_KINDS.lock() = kinds.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    follow_network_dialog();
}

pub fn supports_dialog(kind: &str) -> bool {
    DIALOG_KINDS.lock().iter().any(|declared| declared == kind)
}

const DIALOG_DEADLINE_MS: u64 = 300_000;
const DIALOG_DEADLINE_CAP_MS: f64 = 2_147_483_647.0;

pub fn dialog_deadline(park_ms: Option<f64>) -> Option<Duration> {
    match park_ms.filter(|ms| !ms.is_nan()) {
        Some(ms) if ms <= 0.0 || ms == f64::INFINITY => None,
        Some(ms) => Some(Duration::from_millis(ms.min(DIALOG_DEADLINE_CAP_MS) as u64)),
        None => {
            let from_env = crate::env_registry::env_int("CLAUDE_CODE_USER_DIALOG_TIMEOUT_MS").map(|ms| ms as f64);
            let from_setting = || {
                let sources = crate::config::settings_sources();
                let first = ["policySettings", "flagSettings", "userSettings"]
                    .iter()
                    .find_map(|name| sources.iter().find(|(source, _)| source == name).and_then(|(_, doc)| doc.get("dialogExpiry")).cloned());
                match first.as_ref().and_then(Value::as_str) {
                    Some("60s") => Some(60_000.0),
                    Some("5m") => Some(300_000.0),
                    Some("10m") => Some(600_000.0),
                    Some("never") => Some(0.0),
                    _ => None,
                }
            };
            match from_env.or_else(from_setting) {
                Some(ms) if ms <= 0.0 => None,
                Some(ms) => Some(Duration::from_millis(ms.min(DIALOG_DEADLINE_CAP_MS) as u64)),
                None => Some(Duration::from_millis(DIALOG_DEADLINE_MS)),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Dialog {
    Completed(Value),
    Cancelled { deadline: bool },
}

pub async fn request_user_dialog(
    kind: &str,
    payload: Value,
    tool_use_id: Option<&str>,
    park_ms: Option<f64>,
    abort: &std::sync::atomic::AtomicBool,
) -> Option<Dialog> {
    if !supports_dialog(kind) {
        return None;
    }
    let mut request = Map::new();
    request.insert("subtype".into(), json!("request_user_dialog"));
    request.insert("dialog_kind".into(), json!(kind));
    request.insert("payload".into(), payload);
    if let Some(tool_use_id) = tool_use_id {
        request.insert("tool_use_id".into(), json!(tool_use_id));
    }
    let sent_id = std::sync::Arc::new(Mutex::new(None::<String>));
    let recorded = sent_id.clone();
    let withdraws_after = kind == ENUM_PROMPT && transport::is_open() && !abort.load(std::sync::atomic::Ordering::SeqCst);
    let token = CancellationToken::new();
    let waiting = token.clone();
    let mut task = tokio::spawn(async move {
        transport::request_with(
            move |id| {
                *recorded.lock() = Some(id.to_string());
                control_frame(id, &request)
            },
            Some(&waiting),
        )
        .await
    });
    let deadline = dialog_deadline(park_ms).map(|limit| tokio::time::Instant::now() + limit);
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    let answered = loop {
        tokio::select! {
            joined = &mut task => break joined.unwrap_or(Err(HostError::Closed)),
            _ = tick.tick() => {
                let expired = deadline.is_some_and(|at| tokio::time::Instant::now() >= at);
                if expired || abort.load(std::sync::atomic::Ordering::SeqCst) {
                    token.cancel();
                    let _ = task.await;
                    return Some(Dialog::Cancelled { deadline: expired });
                }
            }
        }
    };
    let settled = match answered {
        Ok(answer) => match answer.str_at("behavior") {
            Some("completed") => Dialog::Completed(answer.get("result").cloned().unwrap_or(Value::Null)),
            _ => Dialog::Cancelled { deadline: false },
        },
        Err(_) => Dialog::Cancelled { deadline: false },
    };
    if withdraws_after {
        if let Some(id) = sent_id.lock().take() {
            transport::write_frame(&json!({ "type": "control_cancel_request", "request_id": id }));
        }
    }
    Some(settled)
}

const ENUM_PROMPT: &str = "enum_prompt";

const SANDBOX_NETWORK_ACCESS: &str = "sandbox_network_access";

static NETWORK_ASKS_ANSWERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn follow_network_dialog() {
    use std::sync::atomic::Ordering;
    let declared = supports_dialog(SANDBOX_NETWORK_ACCESS);
    if NETWORK_ASKS_ANSWERED.swap(declared, Ordering::SeqCst) == declared {
        return;
    }
    crate::sandbox::network::Asks::global().answered.store(declared, Ordering::SeqCst);
    if !declared {
        return;
    }
    static PUMP: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        PUMP.get_or_init(|| {
            runtime.spawn(answer_network_asks());
        });
    }
}

async fn answer_network_asks() {
    let asks = crate::sandbox::network::Asks::global();
    let never = std::sync::atomic::AtomicBool::new(false);
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tick.tick().await;
        while let Some((host, port)) = asks.front() {
            let answer = match request_user_dialog(SANDBOX_NETWORK_ACCESS, json!({ "host": host, "port": port }), None, None, &never).await {
                Some(Dialog::Completed(result)) => {
                    keep_network_rule(&result);
                    network_answer(&result)
                }
                _ => crate::sandbox::network::Answer::Deny,
            };
            asks.answer(answer);
        }
    }
}

fn network_answer(result: &Value) -> crate::sandbox::network::Answer {
    use crate::sandbox::network::Answer;
    match result.bool_at("allow") {
        Some(true) => Answer::Allow {
            persist: result.bool_at("persistToSettings") == Some(true) && result.get("persistRow").is_some_and(|row| !row.is_null()),
        },
        _ => Answer::Deny,
    }
}

fn persisted_updates(result: &Value) -> Vec<crate::agent::PermissionUpdate> {
    if network_answer(result) != (crate::sandbox::network::Answer::Allow { persist: true }) {
        return Vec::new();
    }
    crate::agent::host_permission_updates(result.pointer("/persistRow/applies"))
}

fn keep_network_rule(result: &Value) {
    let updates = persisted_updates(result);
    if updates.is_empty() {
        return;
    }
    match crate::async_hooks::bound_runtime() {
        Some(rt) => {
            crate::agent::apply_permission_updates(&rt, &updates);
        }
        None => crate::skills::debug_log_line("[sandbox] a network rule the host asked to keep was not applied: no session is bound"),
    }
}

const AUTO_MODE_SERVER_FALLBACK: &str = "auto_mode_server_fallback";

const AUTO_MODE_BILLING_URL: &str = "https://code.claude.com/docs/en/auto-mode-classifier-billing";

pub fn shows_server_fallback_notice() -> bool {
    supports_dialog(AUTO_MODE_SERVER_FALLBACK)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerFallbackNotice {
    Continue,
    Interrupt,
}

fn server_fallback_payload(gateway_host: &str) -> Value {
    json!({
        "gatewayHost": gateway_host,
        "title": "We're changing auto mode to no longer charge for classifier requests in Claude Code.",
        "paragraphs": [
            format!("However, this session isn't eligible because your requests go through {gateway_host}, which isn't compatible with this update."),
            "Auto mode works for now, and its classifier requests are billed as before. These classifier requests will end. After that, in sessions like this one, you'll be asked to approve each action that needs a check, or it will be denied.",
            format!("To fix it and access the new version of auto mode, ask your gateway to implement: {AUTO_MODE_BILLING_URL}"),
        ],
        "helpUrl": AUTO_MODE_BILLING_URL,
    })
}

pub async fn server_fallback_notice(gateway_host: &str, abort: &std::sync::atomic::AtomicBool) -> Option<ServerFallbackNotice> {
    let answer = request_user_dialog(AUTO_MODE_SERVER_FALLBACK, server_fallback_payload(gateway_host), None, None, abort).await?;
    Some(match answer {
        Dialog::Completed(result) if result.as_str() == Some("continue") => {
            crate::config::acknowledge_auto_classifier_notice();
            ServerFallbackNotice::Continue
        }
        _ => ServerFallbackNotice::Interrupt,
    })
}

const SHAPE: &str = "initialize: hooks must map hook events to arrays of matchers carrying hookCallbackIds arrays and string matchers";

pub fn install_hook_callbacks(hooks: &Value) -> Result<(), ControlError> {
    let layer = hook_layer(hooks)?;
    if let Value::Object(events) = hooks {
        crate::worktree_fill::register(events);
    }
    crate::hooks::replace_sdk_host_hooks(layer);
    Ok(())
}

pub fn hook_layer(hooks: &Value) -> Result<crate::config::Hooks, ControlError> {
    let Value::Object(events) = hooks else { return Err(ControlError::new(SHAPE)) };
    let mut layer = Map::new();
    for (event, matchers) in events {
        let Value::Array(matchers) = matchers else { return Err(ControlError::new(SHAPE)) };
        let mut groups = Vec::new();
        for matcher in matchers {
            let Value::Object(matcher) = matcher else { return Err(ControlError::new(SHAPE)) };
            let ids = match matcher.get("hookCallbackIds") {
                Some(Value::Array(ids)) if ids.iter().all(Value::is_string) => ids,
                _ => return Err(ControlError::new(SHAPE)),
            };
            if !matches!(matcher.get("matcher"), None | Some(Value::Null | Value::String(_))) {
                return Err(ControlError::new(SHAPE));
            }
            let on_failure = match matcher.str_at("onFailure") {
                None => None,
                Some("continue") => Some("continue"),
                Some(_) => Some("block"),
            };
            let timeout = matcher.u64_at("timeout").filter(|secs| *secs > 0);
            let commands: Vec<Value> = ids
                .iter()
                .map(|id| {
                    let mut hook = Map::new();
                    hook.insert("type".into(), json!("callback"));
                    hook.insert("command".into(), id.clone());
                    if let Some(timeout) = timeout {
                        hook.insert("timeout".into(), json!(timeout));
                    }
                    if let Some(on_failure) = on_failure {
                        hook.insert("onFailure".into(), json!(on_failure));
                    }
                    if let Some(unanswered) = matcher.get("whenUnanswered").filter(|_| event == "PreToolUse") {
                        hook.insert("whenUnanswered".into(), unanswered.clone());
                    }
                    Value::Object(hook)
                })
                .collect();
            let mut group = Map::new();
            group.insert("matcher".into(), matcher.get("matcher").cloned().unwrap_or(Value::Null));
            group.insert("hooks".into(), Value::Array(commands));
            groups.push(Value::Object(group));
        }
        layer.insert(event.clone(), Value::Array(groups));
    }
    serde_json::from_value(Value::Object(layer)).map_err(|_| ControlError::new(SHAPE))
}

pub(crate) async fn run_callback(hook: &HookCommand, input: &Value, timeout: Duration) -> Reply {
    let callback_id = hook.command.clone();
    let mut request = Map::new();
    request.insert("subtype".into(), json!("hook_callback"));
    request.insert("callback_id".into(), json!(callback_id));
    request.insert("input".into(), input.clone());
    // A tool event names its call; any other event's hook run gets an id of its own.
    let tool_use_id = input.non_empty_str("tool_use_id").map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
    request.insert("tool_use_id".into(), json!(tool_use_id));
    let unanswered = hook.when_unanswered.as_ref().filter(|_| input.str_at("hook_event_name") == Some("PreToolUse") && hook.on_failure.as_deref() != Some("continue")).and_then(Unanswered::parse);
    let in_scope = unanswered.as_ref().is_some_and(|rule| rule.covers(input));
    let wait = match &unanswered {
        Some(rule) if in_scope => rule.wait.min(timeout),
        _ => timeout,
    };
    let token = CancellationToken::new();
    let _guard = token.clone().drop_guard();
    let build = move |id: &str| control_frame(id, &request);
    let waiting = token.clone();
    let mut task = tokio::spawn(async move { transport::request_with(build, Some(&waiting)).await });
    let answer = match tokio::time::timeout(wait, &mut task).await {
        Err(_) => {
            // The request is withdrawn (its `control_cancel_request` written)
            // before anything else follows from the timeout.
            token.cancel();
            let _ = task.await;
            if unanswered.is_some() && in_scope {
                return Reply { ok: true, body: "{}".into(), ..Default::default() };
            }
            if unanswered.is_some() {
                let output = json!({ "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": format!("{WHOLE_MESSAGE}{UNANSWERED_REFUSAL}"),
                }});
                return Reply { ok: true, body: output.to_string(), ..Default::default() };
            }
            return Reply { aborted: true, ..Default::default() };
        }
        Ok(joined) => joined.unwrap_or(Err(HostError::Closed)),
    };
    match answer {
        Ok(Value::Object(output)) => Reply { ok: true, body: Value::Object(output).to_string(), ..Default::default() },
        Ok(Value::Null) => Reply { ok: true, body: "{}".into(), ..Default::default() },
        Ok(_) | Err(_) if hook.on_failure.as_deref() != Some("block") => Reply { ok: true, body: "{}".into(), ..Default::default() },
        Ok(_) | Err(_) => {
            let reason = format!(
                "[callback]: failed; blocking because onFailure is \"block\"\nHook callback {callback_id} failed: the SDK host replied with an error or an invalid answer."
            );
            Reply { ok: true, body: json!({ "decision": "block", "reason": reason }).to_string(), ..Default::default() }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_callback_ids_become_callback_hooks() {
        let layer = hook_layer(&json!({
            "PreToolUse": [{ "matcher": "Bash", "onFailure": "block", "timeout": 5, "hookCallbackIds": ["a", "b"] }],
            "Stop": [{ "matcher": null, "hookCallbackIds": [] }],
        }))
        .unwrap();
        let hooks = &layer.pre_tool_use[0].hooks;
        assert_eq!(layer.pre_tool_use[0].matcher.as_deref(), Some("Bash"));
        assert_eq!(hooks.iter().map(|hook| hook.command.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(hooks.iter().all(|hook| hook.kind == "callback" && hook.timeout == Some(5.0) && hook.on_failure.as_deref() == Some("block")));
        assert!(layer.stop[0].hooks.is_empty());
    }

    #[test]
    fn a_malformed_hooks_map_is_refused_whole() {
        for bad in [
            json!([]),
            json!({ "PreToolUse": {} }),
            json!({ "PreToolUse": [1] }),
            json!({ "PreToolUse": [{ "matcher": 3, "hookCallbackIds": [] }] }),
            json!({ "PreToolUse": [{ "hookCallbackIds": [1] }] }),
            json!({ "PreToolUse": [{}] }),
        ] {
            let error = hook_layer(&bad).unwrap_err();
            assert_eq!(error.message, SHAPE, "{bad}");
        }
    }

    #[test]
    fn a_park_timeout_follows_the_reference_rules() {
        assert_eq!(dialog_deadline(Some(1500.0)), Some(Duration::from_millis(1500)));
        assert_eq!(dialog_deadline(Some(0.0)), None);
        assert_eq!(dialog_deadline(Some(-1.0)), None);
        assert_eq!(dialog_deadline(Some(f64::INFINITY)), None);
        assert_eq!(dialog_deadline(Some(1e12)), Some(Duration::from_millis(2_147_483_647)));
    }

    #[tokio::test]
    async fn an_undeclared_dialog_kind_sends_nothing() {
        let abort = std::sync::atomic::AtomicBool::new(false);
        assert!(request_user_dialog("never_declared_kind", json!({}), None, Some(50.0), &abort).await.is_none());
    }

    #[test]
    fn only_the_requests_that_gate_a_call_are_marked_flush() {
        let frame = |request: Value| control_frame("id", request.as_object().unwrap());
        for ungated in [
            json!({ "subtype": "can_use_tool", "tool_name": "Bash" }),
            json!({ "subtype": "request_user_dialog", "dialog_kind": "k", "payload": {} }),
            json!({ "subtype": "hook_callback", "input": { "hook_event_name": "Stop" } }),
            json!({ "subtype": "hook_callback", "input": { "hook_event_name": "PostToolUse" } }),
        ] {
            assert!(frame(ungated).get("flush").is_none());
        }
        let line = frame(json!({ "subtype": "mcp_message", "server_name": "s", "message": {} })).to_string();
        assert!(
            line.starts_with(r#"{"type":"control_request","request_id":"id","flush":true,"request":"#)
                || line.starts_with(r#"{"type":"control_request","request_id":"id","request":"#),
            "{line}"
        );
    }

    #[test]
    fn a_hook_beside_the_hosts_is_told_apart() {
        let event = "TeammateIdle";
        assert_eq!(crate::hooks::event_hooks(event), crate::hooks::EventHooks::default());
        install_hook_callbacks(&json!({ event: [{ "hookCallbackIds": ["cb"] }] })).unwrap();
        assert_eq!(crate::hooks::event_hooks(event), crate::hooks::EventHooks { any: true, non_host: false });
        let settings: crate::config::Hooks = serde_json::from_value(json!({ event: [{ "hooks": [{ "type": "command", "command": "true" }] }] })).unwrap();
        crate::hooks::HookRunner::new(settings, std::path::PathBuf::new(), true).serve_session();
        assert_eq!(crate::hooks::event_hooks(event), crate::hooks::EventHooks { any: true, non_host: true });
        install_hook_callbacks(&json!({})).unwrap();
        crate::hooks::HookRunner::new(Default::default(), std::path::PathBuf::new(), true).serve_session();
        assert_eq!(crate::hooks::event_hooks(event), crate::hooks::EventHooks::default());
    }

    #[test]
    fn a_dialog_kind_is_sent_only_when_declared() {
        let _kinds = DECLARED_KINDS_TEST.lock();
        declare_dialog_kinds(&json!(["plan_review", 7]));
        assert!(supports_dialog("plan_review"));
        assert!(!supports_dialog("7"));
        assert!(!supports_dialog("other"));
    }

    static DECLARED_KINDS_TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn a_network_dialog_answer_allows_only_an_explicit_allow() {
        use crate::sandbox::network::Answer;
        assert_eq!(network_answer(&json!({"allow": true, "persistToSettings": false})), Answer::Allow { persist: false });
        assert_eq!(network_answer(&json!({"allow": true, "persistToSettings": true, "persistRow": {"applies": []}})), Answer::Allow { persist: true });
        assert_eq!(network_answer(&json!({"allow": true, "persistToSettings": true})), Answer::Allow { persist: false });
        assert_eq!(network_answer(&json!({"allow": false, "persistToSettings": true})), Answer::Deny);
        assert_eq!(network_answer(&json!("cancelled")), Answer::Deny);
        assert_eq!(network_answer(&json!({"allow": "yes"})), Answer::Deny);
    }

    #[test]
    fn a_kept_network_answer_applies_its_rows_updates() {
        let rule = json!({"type": "addRules", "rules": [{"toolName": "WebFetch", "ruleContent": "domain:example.com"}], "behavior": "allow", "destination": "localSettings"});
        let kept = json!({"allow": true, "persistToSettings": true, "persistRow": {"applies": [rule]}});
        let updates = persisted_updates(&kept);
        assert_eq!(updates.len(), 1);
        let crate::agent::PermissionUpdate::Host(update) = &updates[0] else { panic!("{updates:?}") };
        assert!(update.persistent_grant(), "saved to the local settings file");
        assert!(persisted_updates(&json!({"allow": true, "persistToSettings": false, "persistRow": {"applies": [rule]}})).is_empty());
        assert!(persisted_updates(&json!({"allow": false, "persistToSettings": true, "persistRow": {"applies": [rule]}})).is_empty());
    }

    #[tokio::test]
    async fn declaring_the_network_dialog_turns_the_sandbox_asks_on() {
        use std::sync::atomic::Ordering;
        let _kinds = DECLARED_KINDS_TEST.lock();
        let answered = || crate::sandbox::network::Asks::global().answered.load(Ordering::SeqCst);
        declare_dialog_kinds(&json!(["sandbox_network_access"]));
        assert!(answered());
        declare_dialog_kinds(&json!(["plan_review"]));
        assert!(!answered());
    }
}

pub const WHOLE_MESSAGE: &str = "\u{1}";

const UNANSWERED_REFUSAL: &str = "PreToolUse hook did not respond before its timeout (host client may be unreachable). The tool call was not executed; other configured hooks may not have completed. Until the host client answers, file tools read only inside the folders that it allowed for this session and write only in those that it did not mark read-only; other tools under this hook do not run. Retrying this call will not help: work inside those folders, or go on with other work.";

struct Unanswered {
    wait: Duration,
    within: Vec<std::path::PathBuf>,
    reads_also_within: Vec<std::path::PathBuf>,
    no_writes_within: Vec<std::path::PathBuf>,
}

pub fn when_unanswered_well_formed(rule: &Value) -> bool {
    Unanswered::parse(rule).is_some()
}

impl Unanswered {
    fn parse(rule: &Value) -> Option<Self> {
        let rule = rule.as_object()?;
        let seconds = rule.get("afterSeconds")?.as_f64().filter(|seconds| *seconds > 0.0 && seconds.is_finite())?;
        let folders = |key: &str, required: bool| -> Option<Vec<std::path::PathBuf>> {
            let Some(list) = rule.get(key) else { return (!required).then(Vec::new) };
            list.as_array()?
                .iter()
                .map(|folder| {
                    let folder = folder.as_str()?;
                    let path = std::path::Path::new(folder);
                    let plain = crate::platform::is_absolute(folder)
                        && folder.trim() == folder
                        && path.components().all(|part| !matches!(part, std::path::Component::CurDir | std::path::Component::ParentDir));
                    plain.then(|| path.to_path_buf())
                })
                .collect()
        };
        Some(Self {
            wait: Duration::from_secs_f64(seconds),
            within: folders("within", true)?,
            reads_also_within: folders("readsAlsoWithin", false)?,
            no_writes_within: folders("noWritesWithin", false)?,
        })
    }

    fn covers(&self, input: &Value) -> bool {
        let Some(tool) = input.str_at("tool_name") else { return false };
        let arguments = input.get("tool_input");
        let write = match tool {
            "Read" | "Glob" | "Grep" => false,
            "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => true,
            _ => return false,
        };
        let Some(path) = ["file_path", "notebook_path", "path"].iter().find_map(|key| arguments?.get(key)?.as_str()) else { return false };
        let path = std::path::Path::new(path);
        let normalized = path.is_absolute() && path.components().all(|part| !matches!(part, std::path::Component::CurDir | std::path::Component::ParentDir));
        if !normalized {
            return false;
        }
        let inside = |folders: &[std::path::PathBuf]| folders.iter().any(|folder| path.starts_with(folder));
        if write {
            inside(&self.within) && !inside(&self.no_writes_within)
        } else {
            inside(&self.within) || inside(&self.reads_also_within)
        }
    }
}
