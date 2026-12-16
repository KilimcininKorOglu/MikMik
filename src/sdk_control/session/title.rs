use std::future::Future;

use crate::util::ValueExt;
use serde_json::{json, Value};

use super::super::{Ctx, HandlerResult, Reply, Request};
use super::fail;

fn announce(session_id: &str, title: &str) {
    let _ = crate::output::emit(&json!({
        "type": "system",
        "subtype": "session_title_changed",
        "title": title,
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": session_id,
    }));
}

pub async fn rename_session(ctx: Ctx, request: Request) -> HandlerResult {
    let Some(title) = request.str_at("title") else {
        return fail("rename_session: title must be a string");
    };
    match request.get("source") {
        None | Some(Value::Null) => {}
        Some(Value::String(source)) if matches!(source.as_str(), "remote" | "host" | "model") => {}
        Some(_) => return fail("rename_session: source must be 'remote', 'host' or 'model'"),
    }
    if request.get("names_chrome_tab_group").is_some_and(|value| !value.is_boolean()) {
        return fail("rename_session: names_chrome_tab_group must be a boolean");
    }
    let cleaned = crate::session_title::clean(title);
    if cleaned.is_empty() {
        return fail("title must be non-empty");
    }
    let session_id = ctx.rt.current_conversation_id().map_err(|error| super::error(error.to_string()))?;
    if request.get("session_id").is_some_and(|id| id.as_str() != Some(session_id.as_str())) {
        return fail("session_id is not the current session");
    }
    if let Ok(mut guard) = ctx.rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.set_custom_title(&cleaned);
        }
    }
    announce(&session_id, &cleaned);
    Ok(Reply::ack())
}

pub fn generate_session_title(ctx: Ctx, request: Request) -> impl Future<Output = HandlerResult> {
    let from_reply = request.get("from_reply") == Some(&Value::Bool(true));
    let conflict = from_reply && request.get("persist").is_some_and(|v| !matches!(v, Value::Bool(false) | Value::Null));
    let pending = (from_reply && !conflict).then(|| ctx.session.next_reply());
    async move {
        if conflict {
            return fail("generate_session_title: send from_reply without persist");
        }
        let text;
        let description = if let Some(pending) = pending {
            text = tokio::select! {
                _ = ctx.cancel.cancelled() => None,
                reply = pending => reply.ok(),
            };
            let Some(reply) = text.as_deref() else {
                return Ok(Reply::body(json!({ "title": Value::Null })));
            };
            reply
        } else {
            let Some(description) = request.str_at("description") else {
                return fail("generate_session_title: description must be a string");
            };
            description
        };
        generate(ctx, &request, description).await
    }
}

async fn generate(ctx: Ctx, request: &Request, description: &str) -> HandlerResult {
    let persist = match request.get("persist") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(persist)) => *persist,
        Some(_) => return fail("generate_session_title: persist must be a boolean"),
    };
    let session_id = ctx.rt.current_conversation_id().map_err(|error| super::error(error.to_string()))?;
    if persist {
        let shown = ctx
            .rt
            .session
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().and_then(|session| session.titles().shown().map(str::to_string)));
        if let Some(title) = shown {
            return Ok(Reply::body(json!({ "title": title })));
        }
    }
    let Ok(scope) = ctx.rt.api.request_scope() else {
        return Ok(Reply::body(json!({ "title": Value::Null })));
    };
    let safeguards = ctx.rt.policy.lock().map(|policy| policy.mode == crate::permissions::Mode::Auto).unwrap_or(false);
    let generated = tokio::select! {
        _ = ctx.cancel.cancelled() => None,
        generated = crate::session_title::generate(&ctx.rt.api, &scope, description, safeguards, None) => generated,
    };
    // A conversation cleared while the title was being made is not named.
    let still_current = ctx
        .rt
        .api
        .session_identity_guard()
        .ok()
        .is_some_and(|identity| identity.as_deref() == Some(scope.session_id()));
    if let Some(result) = &generated {
        ctx.rt.add_aux_usage(&result.usage, &result.model);
    }
    let title = generated.and_then(|result| result.value).filter(|_| still_current && scope.session_id() == session_id);
    if persist {
        if let Some(title) = &title {
            let applied = ctx
                .rt
                .session
                .lock()
                .ok()
                .and_then(|mut guard| {
                    let session = guard.as_mut()?;
                    session.titles().shown().is_none().then(|| session.set_ai_title(title))
                })
                .is_some();
            if applied {
                announce(&session_id, title);
            }
        }
    }
    Ok(Reply::body(json!({ "title": title })))
}
