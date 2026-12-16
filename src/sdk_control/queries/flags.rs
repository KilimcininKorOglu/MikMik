use crate::util::ValueExt;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{invalid, invalid_type, object, zod_bool};
use crate::handler;
use crate::sdk_control::{ControlError, Ctx, HandlerResult, Mode, Registration, Reply, Request};

static PROMPT_SUGGESTIONS_PAUSED: AtomicBool = AtomicBool::new(false);
static HAS_SUBSCRIBERS: AtomicU8 = AtomicU8::new(2);
static MESSAGE_WAITING: AtomicBool = AtomicBool::new(false);
static HOST_PROMPT_OPEN_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);
type HookIdleKey = (String, String, Option<String>);

static HOOK_IDLE: LazyLock<Mutex<HashMap<HookIdleKey, bool>>> = LazyLock::new(Default::default);

const HOST_PROMPT_OPEN_FOR: Duration = Duration::from_secs(90);

pub fn prompt_suggestions_paused() -> bool {
    PROMPT_SUGGESTIONS_PAUSED.load(Ordering::SeqCst)
}

pub fn stream_events_watched() -> bool {
    HAS_SUBSCRIBERS.load(Ordering::SeqCst) != 0
}

pub fn message_waiting() -> bool {
    MESSAGE_WAITING.load(Ordering::SeqCst)
}

pub fn host_prompt_open() -> bool {
    HOST_PROMPT_OPEN_UNTIL.lock().unwrap().is_some_and(|until| Instant::now() < until)
}

pub fn hook_idle(event: &str, matcher: &str, agent_id: Option<&str>) -> bool {
    let key = (event.to_string(), matcher.to_string(), agent_id.map(str::to_string));
    HOOK_IDLE.lock().unwrap().get(&key).copied().unwrap_or(false)
}

pub fn note_turn_end() {
    HOOK_IDLE.lock().unwrap().clear();
    MESSAGE_WAITING.store(false, Ordering::SeqCst);
}

pub fn handlers() -> Vec<Registration> {
    vec![
        ("set_prompt_suggestions_paused", handler!(set_prompt_suggestions_paused), Mode::Ordered),
        ("set_has_subscribers", handler!(set_has_subscribers), Mode::Ordered),
        ("set_message_waiting", handler!(set_message_waiting), Mode::Ordered),
        ("set_host_prompt_open", handler!(set_host_prompt_open), Mode::Ordered),
        ("set_hook_idle", handler!(set_hook_idle), Mode::Ordered),
        ("decide_held_peer_message", handler!(decide_held_peer_message), Mode::Ordered),
        ("set_peer_delivery", handler!(set_peer_delivery), Mode::Ordered),
        ("prompt_draft_activity", handler!(prompt_draft_activity), Mode::Ordered),
    ]
}

async fn set_prompt_suggestions_paused(_ctx: Ctx, request: Request) -> HandlerResult {
    let paused = zod_bool(&request, "paused").map_err(|message| invalid("set_prompt_suggestions_paused", message))?;
    PROMPT_SUGGESTIONS_PAUSED.store(paused, Ordering::SeqCst);
    Ok(Reply::ack())
}

async fn set_has_subscribers(_ctx: Ctx, request: Request) -> HandlerResult {
    let value = match request.get("has_subscribers") {
        Some(Value::Bool(true)) => 1,
        Some(Value::Bool(false)) => 0,
        Some(Value::Null) => 2,
        _ => {
            return Err(ControlError::new("Invalid set_has_subscribers: has_subscribers must be true, false or null"));
        }
    };
    HAS_SUBSCRIBERS.store(value, Ordering::SeqCst);
    Ok(Reply::ack())
}

async fn set_message_waiting(_ctx: Ctx, request: Request) -> HandlerResult {
    let waiting = zod_bool(&request, "waiting")
        .map_err(|_| ControlError::new("Invalid set_message_waiting: waiting must be true or false"))?;
    MESSAGE_WAITING.store(waiting, Ordering::SeqCst);
    Ok(Reply::ack())
}

async fn set_host_prompt_open(_ctx: Ctx, request: Request) -> HandlerResult {
    let open = zod_bool(&request, "open")
        .map_err(|_| ControlError::new("Invalid set_host_prompt_open: open must be true or false"))?;
    *HOST_PROMPT_OPEN_UNTIL.lock().unwrap() = open.then(|| Instant::now() + HOST_PROMPT_OPEN_FOR);
    Ok(Reply::ack())
}

async fn set_hook_idle(_ctx: Ctx, request: Request) -> HandlerResult {
    const REFUSAL: &str = "Invalid set_hook_idle: event must be PostToolBatch or PostToolUse, matcher a non-empty string, idle true or false, and any agent_id a string";
    let event = request.str_at("event").filter(|event| matches!(*event, "PostToolBatch" | "PostToolUse"));
    let matcher = request.non_empty_str("matcher");
    let idle = request.bool_at("idle");
    let agent_id = match request.get("agent_id") {
        None => Some(None),
        Some(Value::String(id)) => Some(Some(id.clone())),
        Some(_) => None,
    };
    let (Some(event), Some(matcher), Some(idle), Some(agent_id)) = (event, matcher, idle, agent_id) else {
        return Err(ControlError::new(REFUSAL));
    };
    HOOK_IDLE.lock().unwrap().insert((event.to_string(), matcher.to_string(), agent_id), idle);
    Ok(Reply::ack())
}

fn always_choice(value: Option<&Value>, path: &str) -> Result<(String, String), String> {
    let Some(Value::Object(map)) = value else {
        return Err(path.to_string());
    };
    let scope = match map.str_at("scope") {
        Some(scope @ ("mine" | "anyone")) => scope,
        _ => return Err(format!("{path}.scope")),
    };
    let made_in = match map.str_at("made_in") {
        Some(made_in @ ("prompting" | "bypass")) => made_in,
        _ => return Err(format!("{path}.made_in")),
    };
    Ok((scope.to_string(), made_in.to_string()))
}

fn always_deliver(ctx: &Ctx) -> Value {
    use crate::peer::inbound;
    let session = match inbound::always_deliver() {
        Some(choice) => json!({
            "scope": if choice.scope == inbound::Scope::Mine { "mine" } else { "anyone" },
            "made_in": choice.made_in,
            "session_id": ctx.rt.owner_session_id,
            "paused": inbound::always_paused(),
        }),
        None => Value::Null,
    };
    json!({"session": session, "account": inbound::account_always_delivers()})
}

fn always_from(scope: &str, made_in: &str) -> crate::peer::inbound::AlwaysDeliver {
    use crate::peer::inbound::{AlwaysDeliver, Scope};
    AlwaysDeliver {
        scope: if scope == "mine" { Scope::Mine } else { Scope::Anyone },
        made_in: if made_in == "bypass" { "bypass" } else { "prompting" },
    }
}

async fn decide_held_peer_message(ctx: Ctx, request: Request) -> HandlerResult {
    // `person.decide`: the headless hold watch settles the message its
    // `hold_id` names; an unknown hold answers `gone`.
    let hold = request.get("hold_id");
    let decision = request.str_at("decision");
    let always = request.get("always");
    let check = (|| -> Result<(), String> {
        if !matches!(hold, Some(Value::String(_))) {
            return Err("hold_id".into());
        }
        if !matches!(decision, Some("deliver" | "drop")) {
            return Err("decision".into());
        }
        if let Some(always) = always.filter(|value| !value.is_null()) {
            always_choice(Some(always), "always")?;
        } else if matches!(always, Some(Value::Null)) {
            return Err("always".into());
        }
        Ok(())
    })();
    if let Err(path) = check {
        return Err(ControlError::new(format!("Invalid decide_held_peer_message: check {path}")));
    }
    if always.is_some() && decision == Some("drop") {
        return Err(ControlError::new("Invalid decide_held_peer_message: always goes only with deliver"));
    }
    let always = always.filter(|value| !value.is_null()).and_then(|value| always_choice(Some(value), "always").ok());
    let outcome = held_decision(hold.and_then(Value::as_str).unwrap_or_default(), decision == Some("deliver"), always);
    Ok(Reply::body(object(vec![("outcome", json!(outcome)), ("always_deliver", always_deliver(&ctx))])))
}

fn held_decision(hold_id: &str, deliver: bool, always: Option<(String, String)>) -> &'static str {
    let always = always.map(|(scope, made_in)| always_from(&scope, &made_in));
    crate::peer::headless::decide(hold_id, deliver, always).unwrap_or("gone")
}

async fn set_peer_delivery(ctx: Ctx, request: Request) -> HandlerResult {
    let shows = match request.get("shows_held_messages") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        other => {
            let _ = invalid_type("boolean", other);
            return Err(ControlError::new("Invalid set_peer_delivery: check shows_held_messages"));
        }
    };
    let session = match request.get("session") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(value) => {
            let choice = always_choice(Some(value), "session")
                .map_err(|path| ControlError::new(format!("Invalid set_peer_delivery: check {path}")))?;
            let id = value.get("session_id");
            if !matches!(id, Some(Value::String(_))) {
                return Err(ControlError::new("Invalid set_peer_delivery: check session.session_id"));
            }
            Some(Some((choice, id.and_then(Value::as_str).unwrap_or_default().to_string())))
        }
    };
    let account = match request.get("account") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        _ => return Err(ControlError::new("Invalid set_peer_delivery: check account")),
    };
    match session {
        Some(None) => crate::peer::inbound::end_always_deliver(),
        Some(Some(((scope, made_in), id))) if id == ctx.rt.owner_session_id => {
            crate::peer::inbound::set_always_deliver(always_from(&scope, &made_in));
        }
        _ => {}
    }
    if let Some(account) = account {
        crate::peer::inbound::set_account_always_deliver(account);
    }
    if let Some(shows) = shows {
        crate::peer::headless::show_held(shows);
    }
    Ok(Reply::body(object(vec![("always_deliver", always_deliver(&ctx))])))
}

async fn prompt_draft_activity(_ctx: Ctx, _request: Request) -> HandlerResult {
    Ok(Reply::ack())
}
