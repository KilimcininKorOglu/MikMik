use serde_json::json;

use crate::handler;
use crate::sdk_control::{Ctx, HandlerResult, Mode, Registration, Reply, Request};

pub fn handlers() -> Vec<Registration> {
    vec![
        ("list_cloud_sessions", handler!(cloud_session), Mode::Detached),
        ("get_cloud_session", handler!(cloud_session), Mode::Detached),
        ("get_cloud_session_transcript", handler!(cloud_session), Mode::Detached),
        ("update_cloud_session", handler!(cloud_session), Mode::Detached),
        ("log_host_events", handler!(cloud_session), Mode::Detached),
        ("dictate", handler!(dictate), Mode::Detached),
    ]
}

async fn dictate(_ctx: Ctx, request: Request) -> HandlerResult {
    let local_stdio = !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE");
    crate::voice_dictation::answer(&request, local_stdio, &crate::env_registry::process_env).map(Reply::body)
}

fn unavailable(reason: &str, message: &str) -> Reply {
    Reply::body(json!({ "status": "unavailable", "reason": reason, "message": message }))
}

const SIGN_IN: &str = "Run `claude auth login` (or /login in a local session), then try again.";

async fn cloud_session(_ctx: Ctx, _request: Request) -> HandlerResult {
    if crate::env_registry::js_truthy("CLAUDE_CODE_CHILD_SESSION") {
        return Ok(unavailable(
            "started_by_session",
            "Cloud sessions cannot be used from a program that was started inside a Claude Code session. Start it outside the session and try again.",
        ));
    }
    if !crate::mcp_login::first_party_provider() {
        return Ok(unavailable(
            "provider",
            "Cloud sessions aren't available with this API provider. They run on Anthropic's infrastructure and require an Anthropic account.",
        ));
    }
    if crate::env_registry::js_truthy("CLAUDE_CODE_EVAL_CONFINED") {
        return Ok(unavailable("evaluation_run", "Cloud sessions are unavailable in an evaluation run."));
    }
    if crate::env_registry::js_truthy("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC") {
        return Ok(unavailable(
            "nonessential_traffic",
            "Cloud sessions are unavailable while CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC is set.",
        ));
    }
    if crate::cloud::claude_ai_token().is_none() {
        return Ok(unavailable("not_signed_in", &format!("Cloud sessions need a sign-in with a Claude account. {SIGN_IN}")));
    }
    Ok(unavailable("failed", "Cloud sessions could not be read."))
}
