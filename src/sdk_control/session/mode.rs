use crate::util::ValueExt;
use serde_json::{json, Value};

use super::super::{ControlError, Ctx, HandlerResult, Reply, Request};
use super::{error, fail, is_integer};
use crate::permissions::Mode;

const MODES: &str = "acceptEdits, auto, bypassPermissions, default, dontAsk, plan";

fn wire_mode(name: &str, interactive: bool) -> Option<Mode> {
    Some(match name {
        "acceptEdits" => Mode::AcceptEdits,
        "auto" => Mode::Auto,
        "bypassPermissions" => Mode::BypassPermissions,
        "default" if interactive => Mode::Manual,
        "default" => Mode::Default,
        "dontAsk" => Mode::DontAsk,
        "plan" => Mode::Plan,
        _ => return None,
    })
}

fn status_frame(mode: Mode, session_id: &str) -> Value {
    json!({
        "type": "system",
        "subtype": "status",
        "status": Value::Null,
        "permissionMode": mode.as_str(),
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": session_id,
    })
}

fn bypass_disabled() -> bool {
    crate::config::settings_sources()
        .iter()
        .rev()
        .find_map(|(_, source)| source.pointer("/permissions/disableBypassPermissionsMode"))
        .and_then(Value::as_str)
        == Some("disable")
}

pub(crate) fn bypass_refusal(available: bool) -> Option<(&'static str, &'static str)> {
    if crate::config::restricted() {
        Some(("bypassPermissions not supported in restricted mode", "bypass_restricted"))
    } else if bypass_disabled() {
        Some(("Cannot set permission mode to bypassPermissions because it is disabled by settings or configuration", "bypass_disabled"))
    } else if !available {
        Some((
            "Cannot set permission mode to bypassPermissions because the session was not launched with --dangerously-skip-permissions",
            "bypass_not_launched",
        ))
    } else {
        None
    }
}

fn auto_refusal(model: &str) -> Option<ControlError> {
    let reason = crate::tui::auto_gate::entry_refusal(model)?;
    let code = match reason {
        "auto mode disabled by settings" => "auto_mode_settings",
        "auto mode is unavailable for your plan" => "auto_mode_circuit_breaker",
        _ => "auto_mode_model",
    };
    Some(ControlError::coded(format!("Cannot set permission mode to auto: {reason}"), code))
}

fn leave_auto(rt: &crate::tools::Runtime, model: &str) -> Option<Mode> {
    crate::tui::auto_gate::closed_reason(model)?;
    let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
    let rest = if policy.interactive { Mode::Manual } else { Mode::Default };
    if policy.mode == Mode::Auto {
        policy.mode = rest;
        policy.settle_auto_strip();
        drop(policy);
        if let Ok(mut guard) = rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.set_permission_mode(rest.as_str());
            }
        }
        return Some(rest);
    }
    if policy.mode == Mode::Plan && policy.plan_return == Some(Mode::Auto) {
        policy.plan_return = Some(rest);
    }
    None
}

static SWITCHING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SWITCHED: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub struct Switching;

impl Drop for Switching {
    fn drop(&mut self) {
        SWITCHING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        SWITCHED.notify_waiters();
    }
}

pub fn switching(subtype: &str) -> Option<Switching> {
    (subtype == "set_model").then(|| {
        SWITCHING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Switching
    })
}

async fn behind_model_switch() {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
    loop {
        let settled = SWITCHED.notified();
        tokio::pin!(settled);
        settled.as_mut().enable();
        if SWITCHING.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            return;
        }
        if tokio::time::timeout_at(deadline, settled).await.is_err() {
            return;
        }
    }
}

pub async fn set_permission_mode(ctx: Ctx, request: Request) -> HandlerResult {
    let interactive = ctx.rt.interactive;
    let Some(next) = request.str_at("mode").and_then(|name| wire_mode(name, interactive)) else {
        return Err(ControlError::coded(format!("Cannot set permission mode: must be one of {MODES}"), "invalid_mode"));
    };
    if next == Mode::Auto {
        behind_model_switch().await;
    }
    let session_id = ctx.rt.current_conversation_id().unwrap_or_default();
    let (changed, plan_file) = {
        let mut policy = ctx.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        if next == Mode::BypassPermissions {
            if let Some((error, code)) = bypass_refusal(policy.bypass_available) {
                return Err(ControlError::coded(error, code));
            }
        }
        if next == Mode::Auto {
            let model = ctx.rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
            if let Some(refusal) = auto_refusal(&model) {
                return Err(refusal);
            }
        }
        let changed = policy.mode.as_str() != next.as_str();
        let entering_plan = changed && next == Mode::Plan;
        if entering_plan {
            policy.plan_return = Some(policy.mode);
        }
        if changed && policy.mode == Mode::Plan {
            policy.plan_return = None;
        }
        if changed {
            crate::turn_reminders::note_mode(policy.mode, next);
        }
        policy.mode = next;
        policy.settle_auto_strip();
        (changed, entering_plan.then(|| policy.plan_file.is_none()))
    };
    if let Ok(mut guard) = ctx.rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            if plan_file == Some(true) {
                let path = session.ensure_plan_path(None);
                let mut policy = ctx.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
                if policy.plan_file.is_none() {
                    policy.plan_file = Some(path);
                }
            }
            if changed {
                session.set_permission_mode(next.as_str());
            }
        }
    }
    // The terminal UI notices the entry itself.
    if changed && next == Mode::Auto && !interactive {
        crate::managed_settings::recheck_on_auto_mode_entry();
    }
    let mut reply = Reply::body(json!({ "mode": next.as_str() }));
    if changed {
        reply = reply.with_after(status_frame(next, &session_id));
    }
    Ok(reply)
}

const LEVELS: [&str; 3] = ["ask", "default", "proactive"];

fn shown(value: Option<&Value>, quote_strings: bool) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) if quote_strings => format!("{text:?}"),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

pub async fn set_proactivity_level(_ctx: Ctx, request: Request) -> HandlerResult {
    let level = request.get("level");
    if !level.and_then(Value::as_str).is_some_and(|level| LEVELS.contains(&level)) {
        return fail(format!(
            "Cannot set proactivity: unrecognized level {} (expected one of {})",
            shown(level, false),
            LEVELS.join(", ")
        ));
    }
    let offer = request.get("offer_bypass");
    if offer.is_some_and(|value| !value.is_boolean() && !value.is_null()) {
        return fail(format!("Cannot set proactivity: offer_bypass must be a boolean when present (got {})", shown(offer, true)));
    }
    fail("Cannot set proactivity: levels are not enabled for this session (the host must send proactivity: true on initialize, with no kill switch set)")
}

const THINKING_USAGE: &str = "set_max_thinking_tokens: max_thinking_tokens must be an integer or null and thinking_display must be \"summarized\", \"omitted\", \"highlights\", or null";

pub async fn set_max_thinking_tokens(_ctx: Ctx, request: Request) -> HandlerResult {
    let tokens = match request.get("max_thinking_tokens") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(value) if is_integer(value) => {
            let number = value.as_f64().unwrap_or(0.0);
            Some((number > 0.0).then_some(number as u64).or((number == 0.0).then_some(0)))
        }
        Some(_) => return fail(THINKING_USAGE),
    };
    let display = match request.get("thinking_display") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(display)) if matches!(display.as_str(), "summarized" | "omitted" | "highlights") => Some(Some(display.as_str())),
        Some(_) => return fail(THINKING_USAGE),
    };
    crate::thinking::set_host_budget(tokens, display);
    Ok(Reply::ack())
}

fn unrecognized(name: &str) -> bool {
    name.trim().is_empty()
}

fn restricted_code(refusal: &str) -> Option<&'static str> {
    (refusal.contains("restricted by your organization") || refusal.contains("Your organization restricts model selection"))
        .then_some("restricted_by_org")
}

fn next_turn_model(ctx: &Ctx) -> String {
    ctx.rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

fn refusal(ctx: &Ctx, message: impl Into<String>, code: Option<&str>) -> ControlError {
    let error = match code {
        Some(code) => ControlError::coded(message, code),
        None => error(message),
    };
    error.with_envelope("model", json!(next_turn_model(ctx)))
}

fn invalid(ctx: &Ctx, message: &str) -> ControlError {
    refusal(ctx, message, Some("invalid_request"))
}

fn model_override(remote: bool, before: &str, after: &str) -> Option<String> {
    (remote && before != after).then(|| {
        let model = crate::prompt::model_display_name(after);
        format!("<system-reminder>The model for this session has been changed to {model}. You are now running as {model}.</system-reminder>")
    })
}

#[test]
fn model_override_only_for_remote_changes() {
    assert_eq!(model_override(false, "first", "second"), None);
    assert_eq!(model_override(true, "first", "first"), None);
    assert_eq!(model_override(true, "first", "second").as_deref(), Some("<system-reminder>The model for this session has been changed to second. You are now running as second.</system-reminder>"));
}

pub async fn set_model(ctx: Ctx, request: Request) -> HandlerResult {
    let model = match request.get("model") {
        None | Some(Value::Null) => None,
        Some(Value::String(model)) => Some(model.clone()),
        Some(_) => return Err(invalid(&ctx, "set_model: model must be a string")),
    };
    let system_prompt = match request.get("system_prompt") {
        None => None,
        Some(Value::String(prompt)) if !prompt.is_empty() => Some(prompt.clone()),
        Some(_) => return Err(invalid(&ctx, "set_model: system_prompt must be a non-empty string when present")),
    };
    let only_if_current = match request.get("only_if_model_is_current") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(invalid(&ctx, "set_model: only_if_model_is_current must be true, false or absent")),
    };
    if only_if_current {
        let Some(prompt) = system_prompt else {
            return Err(invalid(&ctx, "set_model: when only_if_model_is_current is true, system_prompt is required."));
        };
        let named = model.as_deref().unwrap_or("");
        if named.trim().is_empty() || named.trim().eq_ignore_ascii_case("default") {
            return Err(invalid(
                &ctx,
                "set_model: when only_if_model_is_current is true, model must be a model name. It cannot be absent, empty or 'default'.",
            ));
        }
        let held = next_turn_model(&ctx);
        let same = crate::requested_model_id(named) == held || named == held;
        if !same || ctx.session.turn_running() {
            return Err(refusal(
                &ctx,
                "set_model: only_if_model_is_current is true, and the session cannot confirm that it runs the model named. The request changed nothing. Name the model that the session runs. If a turn is in progress, send the request again after that turn ends.",
                Some("model_not_current"),
            ));
        }
        ctx.session.with_loop(move |state| replace_system(state.opts, prompt)).await?;
        return Ok(Reply::body(json!({ "model": held })));
    }
    let name = match model {
        Some(name) if !name.trim().eq_ignore_ascii_case("default") => name,
        _ => "default".to_string(),
    };
    if unrecognized(&name) {
        return Err(refusal(
            &ctx,
            "Model \"(unrecognized model name)\" is not a recognized model id. Run /model to see available models.",
            Some("catalog_unknown"),
        ));
    }
    let checked = tokio::select! {
        _ = ctx.cancel.cancelled() => return Err(refusal(&ctx, "set_model failed", Some("internal_error"))),
        checked = crate::model::access::switch(name.trim(), &ctx.rt.api) => checked,
    };
    let pick = match checked {
        Ok(pick) => pick,
        Err(message) => {
            let code = restricted_code(&message);
            return Err(refusal(&ctx, message, code));
        }
    };
    let resolved = pick.model.as_deref().map_or_else(crate::agent::default_model, crate::requested_model_id);
    let mut notices = Vec::new();
    if crate::model_switch::asked(&ctx.rt) {
        let mode = ctx.rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode;
        let before = next_turn_model(&ctx);
        let setting = crate::plan_model::setting();
        let context_tokens = crate::agent::context_tokens(&ctx.rt);
        let asks = crate::model_switch::asks(&ctx.rt, mode, (setting.as_deref(), &before), (pick.model.as_deref(), &resolved), "sdk", context_tokens);
        if !asks.is_empty() {
            let verdict = crate::model_switch::ask(ctx.rt.hooks.clone(), asks).await;
            if !matches!(verdict.decision, crate::model_switch::Decision::Proceed) {
                return Err(refusal(&ctx, hook_refusal(&verdict), Some("blocked_by_hook")));
            }
            notices = verdict.messages.iter().map(|message| crate::model_switch::hook_text(message)).collect();
        }
    }
    let applied = resolved.clone();
    let requested = name.trim().to_string();
    let kicked = ctx
        .session
        .with_loop(move |state| {
            let before = state.rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
            crate::tools::retarget(&mut state.opts.tools, state.rt, &before, &applied);
            *state.rt.model.lock().unwrap_or_else(|error| error.into_inner()) = applied.clone();
            state.opts.max_tokens = crate::config::max_output_tokens(&applied);
            state.opts.model = applied.clone();
            if let Some(prompt) = system_prompt {
                replace_system(state.opts, prompt);
            }
            breadcrumb(state.rt, &before, &applied, &requested, state.session_id);
            if let Some(note) = model_override(crate::env_registry::env_bool("CLAUDE_CODE_REMOTE"), &before, &applied) {
                if let Some(session) = state.rt.session.lock().unwrap().as_mut() {
                    session.record_harness_meta(&note);
                }
                let mut message = crate::api::Message::user(note);
                message.billing_origin = crate::api::BillingOrigin::Meta;
                state.messages.push(message);
            }
            crate::plan_model::set_setting(pick.model.as_deref());
            leave_auto(state.rt, &applied)
        })
        .await?;
    crate::refusal_fallback::unlatch_model();
    for notice in &notices {
        inform(&ctx.rt, notice);
    }
    // The status line of a session taken out of auto mode precedes the answer.
    if let Some(mode) = kicked {
        let _ = crate::output::emit(&status_frame(mode, &ctx.rt.current_conversation_id().unwrap_or_default()));
    }
    Ok(Reply::body(json!({ "model": resolved.strip_suffix("[1m]").unwrap_or(&resolved) })))
}

pub(crate) fn hook_refusal(verdict: &crate::model_switch::Verdict) -> String {
    use crate::model_switch::{hook_text, Decision};
    let why = match &verdict.decision {
        Decision::Block(reason) | Decision::Ask(Some(reason)) => format!(": {}", hook_text(reason)),
        Decision::Ask(None) => ": confirmation required, and this session cannot ask".to_string(),
        Decision::Proceed => String::new(),
    };
    std::iter::once(format!("Model switch blocked by a PreModelSwitch hook{why}"))
        .chain(verdict.messages.iter().map(|message| hook_text(message)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn inform(rt: &crate::tools::Runtime, text: &str) {
    let row = rt.session.lock().ok().and_then(|mut guard| guard.as_mut().map(|session| session.record_system(
        vec![("subtype", json!("informational")), ("content", json!(text)), ("isMeta", json!(false))],
        vec![("level", json!("notice"))],
    )));
    let uuid = row.as_ref().and_then(|row| row.get("uuid").cloned()).unwrap_or_else(|| json!(uuid::Uuid::new_v4().to_string()));
    let _ = crate::output::emit(&json!({
        "type": "system",
        "subtype": "informational",
        "content": text,
        "level": "notice",
        "uuid": uuid,
        "session_id": rt.current_conversation_id().unwrap_or_default(),
    }));
}

fn replace_system(opts: &mut crate::agent::RunOptions, prompt: String) {
    let header = opts.system.first().filter(|block| block.text.contains(crate::prompt::FINGERPRINT_MARKER)).cloned();
    opts.system = header.into_iter().chain(std::iter::once(crate::api::SystemBlock::text(prompt))).collect();
}

fn family(model: &str) -> &str {
    ["opus", "sonnet", "haiku", "fable"].into_iter().find(|name| model.contains(name)).unwrap_or(model)
}

fn conversation_model(rows: &[Value]) -> Option<String> {
    rows.iter().rev().find_map(|row| {
        if row.str_at("type") == Some("assistant") {
            return row.pointer("/message/model").and_then(Value::as_str).filter(|model| *model != "<synthetic>").map(str::to_string);
        }
        let text = row.pointer("/message/content").and_then(Value::as_str)?;
        let named = text.strip_prefix("<local-command-stdout>Set model to `")?.strip_suffix("`</local-command-stdout>")?;
        let id = named.rsplit_once('(').map_or(named, |(_, id)| id.trim_end_matches(')'));
        Some(id.to_string())
    })
}

fn breadcrumb(rt: &crate::tools::Runtime, before: &str, after: &str, requested: &str, session_id: &str) {
    let Some(path) = rt.session.lock().ok().and_then(|guard| guard.as_ref().map(|session| session.path.clone())) else {
        return;
    };
    let Some(conversation) = conversation_model(&crate::session::read_rows(&path)) else {
        return;
    };
    let moved = family(&conversation) != family(after) || (family(before) == family(after) && before != after);
    if !moved || conversation == after {
        return;
    }
    let shown = if requested != "default" && requested != after { format!("{requested} ({after})") } else { after.to_string() };
    let content = format!("<local-command-stdout>Set model to `{shown}`</local-command-stdout>");
    let args = if requested.is_empty() { "default" } else { requested };
    let now = crate::transcript::now_iso();
    let prompt_id = uuid::Uuid::new_v4().to_string();
    let caveat_uuid = uuid::Uuid::new_v4().to_string();
    let output_uuid = uuid::Uuid::new_v4().to_string();
    if let Ok(mut guard) = rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            let (cwd, id, branch) = (session.cwd.clone(), session.id.clone(), session.branch().to_string());
            let row = |uuid: &str, parent: Value, content: &str, meta: bool| {
                let mut row = json!({
                    "parentUuid": parent,
                    "isSidechain": false,
                    "promptId": prompt_id,
                    "type": "user",
                    "message": { "role": "user", "content": content },
                    "uuid": uuid,
                    "timestamp": now,
                    "userType": "external",
                    "entrypoint": "sdk-cli",
                    "cwd": cwd,
                    "sessionId": id,
                    "version": crate::config::VERSION,
                    "gitBranch": branch,
                });
                if meta {
                    row["isMeta"] = json!(true);
                    row["rowSource"] = json!("harness");
                } else {
                    row["rowSource"] = json!("local");
                }
                row
            };
            let parent = session.record.last_uuid.clone().map_or(Value::Null, Value::String);
            let caveat = "<local-command-caveat>The command below was run directly in Claude Code, not sent to you as a request, and its output goes straight to the user. It's recorded here as context for later messages.</local-command-caveat>";
            session.write_record(row(&caveat_uuid, parent, caveat, true));
            session.write_record(row(&output_uuid, json!(caveat_uuid), &content, false));
            session.record.last_uuid = Some(output_uuid.clone());
        }
    }
    let _ = crate::output::emit(&json!({
        "type": "user",
        "message": { "role": "user", "content": content },
        "session_id": session_id,
        "parent_tool_use_id": Value::Null,
        "uuid": output_uuid,
        "timestamp": now,
        "isReplay": true,
        "local_command_run": { "command": "model", "args": args },
    }));
}

#[cfg(test)]
mod tests {
    use super::hook_refusal;
    use crate::model_switch::{Decision, Verdict};

    #[test]
    fn hook_refusal_says_why_then_each_message() {
        let verdict = |decision| Verdict { decision, messages: vec!["note".into()], skip_confirm: false };
        assert_eq!(hook_refusal(&verdict(Decision::Block("over budget".into()))), "Model switch blocked by a PreModelSwitch hook: over budget\nnote");
        assert_eq!(
            hook_refusal(&verdict(Decision::Ask(None))),
            "Model switch blocked by a PreModelSwitch hook: confirmation required, and this session cannot ask\nnote"
        );
        assert_eq!(hook_refusal(&verdict(Decision::Ask(Some("sure?".into())))), "Model switch blocked by a PreModelSwitch hook: sure?\nnote");
    }
}
