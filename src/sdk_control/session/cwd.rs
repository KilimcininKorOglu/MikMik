use crate::util::ValueExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::super::{Ctx, HandlerResult, Reply, Request};
use super::fail;

fn response(value: Value) -> HandlerResult {
    Ok(Reply::body(value))
}

fn rejected(reason: &str, message: impl Into<String>) -> HandlerResult {
    response(json!({ "status": "rejected", "reason": reason, "message": message.into() }))
}

fn has_invisible(text: &str) -> bool {
    crate::tools::path_display::holds_hidden(text)
}

fn repository_root(dir: &Path) -> Option<PathBuf> {
    let mut at = Some(dir);
    while let Some(path) = at {
        if path.join(".git").exists() {
            return (path != dir).then(|| path.to_path_buf());
        }
        at = path.parent();
    }
    None
}

pub async fn set_cwd(ctx: Ctx, request: Request) -> HandlerResult {
    if crate::tools::bridge_child() && crate::config::growthbook_safe_gate("tengu_idempotent_blossom", true) {
        return rejected(
            "remote_origin",
            "This Remote Control session stays in the folder it was started in. To work in another folder, start a new session there.",
        );
    }
    let busy = |ctx: &Ctx| {
        ctx.session.turn_running() || !ctx.rt.inbound.lock().unwrap_or_else(|error| error.into_inner()).is_empty()
    };
    if busy(&ctx) {
        return rejected(
            "busy",
            "A turn is in progress \u{2014} the working directory can only change while the session is idle. Wait for the turn to finish (or interrupt it), then retry.",
        );
    }
    let Some(raw) = request.str_at("path").filter(|path| !path.trim().is_empty()) else {
        return fail("set_cwd: invalid request \u{2014} path must be a non-empty string");
    };
    let trust_accepted = request.get("trust_accepted") == Some(&Value::Bool(true));
    let trusted_directory = request.str_at("trusted_directory");
    if trust_accepted && trusted_directory.is_none() {
        return fail("set_cwd: invalid request \u{2014} trust_accepted requires trusted_directory (echo the directory from the needs_trust response)");
    }
    if raw.trim_start().starts_with("//") || raw.trim_start().starts_with("\\\\") {
        return rejected(
            "unsafe_path",
            "The target is a network path or an obfuscated spelling, which cannot be set as the working directory from a remote host. The path is deliberately not echoed back.",
        );
    }
    let current = ctx.rt.cwd();
    let absolute = {
        let path = Path::new(raw.trim());
        if path.is_absolute() { path.to_path_buf() } else { current.join(path) }
    };
    let shown = absolute.display().to_string();
    if has_invisible(&shown) {
        return rejected(
            "unsafe_path",
            "The target path contains invisible or non-printing characters (control, formatting, zero-width, or non-standard space characters such as the narrow no-break space macOS puts in screenshot folder names), so it cannot safely cross the trust boundary. The path is deliberately not echoed back.",
        );
    }
    let Ok(metadata) = std::fs::metadata(&absolute) else {
        return rejected("not_found", format!("Couldn't find a directory at {shown}."));
    };
    if !metadata.is_dir() {
        return rejected("not_a_directory", format!("{shown} is not a directory."));
    }
    let directory = crate::platform::canonicalize(&absolute).unwrap_or(absolute);
    let here = crate::platform::canonicalize(&current).unwrap_or(current.clone());
    if directory == here {
        return response(json!({
            "status": "ok",
            "cwd": directory.display().to_string(),
            "changed": false,
            "transcript_relocated": true,
        }));
    }
    let text = directory.display().to_string();
    if !crate::config::project_trusted(&directory) {
        let root = repository_root(&directory);
        let needs = |root: &Option<PathBuf>| match root {
            Some(root) => json!({ "status": "needs_trust", "directory": text, "trust_root": root.display().to_string() }),
            None => json!({ "status": "needs_trust", "directory": text }),
        };
        if has_invisible(&root.as_ref().map(|root| root.display().to_string()).unwrap_or_default()) {
            return rejected(
                "unsafe_path",
                "The repository the target path belongs to has a root path with invisible or non-printing characters, so trust for it cannot be shown or recorded here. The path is deliberately not echoed back. To use the folder, trust it from a terminal session started there, or move the repository to a path without such characters.",
            );
        }
        if !trust_accepted || trusted_directory != Some(text.as_str()) {
            return response(needs(&root));
        }
        crate::config::trust_project(&directory);
    }
    if busy(&ctx) {
        return rejected("busy", "A turn started while the request was being validated. Retry when the session is idle.");
    }
    let moved = directory.clone();
    let by = request.str_at("by").filter(|by| matches!(*by, "model" | "person")).map(str::to_string);
    let relocated = ctx.session.with_loop(move |state| relocate(state.rt, &moved, by.as_deref())).await?;
    // The directory's skills, commands and agents differ: the interface is told
    // to draw again before the answer.
    ctx.emit(&json!({
        "type": "system",
        "subtype": "ui_invalidate",
        "event": "ui.render",
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": ctx.rt.current_conversation_id().unwrap_or_default(),
        "written_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }));
    // `cwd:uO(_)?s:_`: the directory the person named stands in for a working
    // directory the move left with hidden characters.
    let now = ctx.rt.cwd().display().to_string();
    response(json!({
        "status": "ok",
        "cwd": if has_invisible(&now) { directory.display().to_string() } else { now },
        "changed": true,
        "transcript_relocated": relocated,
    }))
}

fn relocate(rt: &crate::tools::Runtime, path: &Path, by: Option<&str>) -> bool {
    if by == Some("model") {
        crate::sandbox::root_move_hold::hold_through_hosts_move();
    }
    let relocated = rt.change_project(path).is_ok();
    {
        let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        policy.cwd = path.to_path_buf();
        policy.root = path.to_path_buf();
    }
    if by == Some("person") {
        crate::sandbox::root_move_hold::release();
    }
    crate::config::reload_settings();
    relocated
}

pub async fn claim_session(ctx: Ctx, request: Request) -> HandlerResult {
    crate::spare::claim_session(ctx, request).await
}
