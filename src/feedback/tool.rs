use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};

use crate::api::ToolDef;
use crate::tools::{Runtime, ToolOutput};

pub const NAME: &str = "SendFeedback";

const DEFAULT_CALLS: usize = 10;
const MAX_CALLS: i64 = 50;
const MAX_QUEUED: usize = 10;

static CALLS: AtomicUsize = AtomicUsize::new(0);

pub fn enabled() -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    super::gate::drafts_enabled(&cwd, &super::gate::select("/feedback"))
}

pub fn enabled_cached() -> bool {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static LAST: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    match *last {
        Some((at, value)) if at.elapsed() < Duration::from_secs(5) => value,
        _ => {
            let value = enabled();
            *last = Some((Instant::now(), value));
            value
        }
    }
}

fn config() -> Value {
    crate::config::growthbook_feature("tengu_juniper_relay_config").unwrap_or_else(|| json!({}))
}

fn call_cap() -> usize {
    config().get("maxToolCallsPerSession").and_then(Value::as_i64)
        .filter(|cap| (1..=MAX_CALLS).contains(cap)).map_or(DEFAULT_CALLS, |cap| cap as usize)
}

pub fn def() -> Option<ToolDef> {
    let defs: Vec<ToolDef> = serde_json::from_str(crate::bundled_assets::INTERACTIVE_TOOLS).ok()?;
    let mut def = defs.into_iter().find(|def| def.name == NAME)?;
    if let Some(text) = config().get("prompt").and_then(Value::as_str).filter(|text| !text.is_empty()) {
        def.description = text.to_string();
    }
    Some(def)
}

fn sanitized(value: &str, limit: usize) -> String {
    crate::redact_secrets::redact_str(value).chars().take(limit).collect()
}

fn os_label() -> String {
    format!("{} {}", crate::platform::node_platform(), crate::platform::node_arch())
}

fn result(success: bool, message: &str) -> ToolOutput {
    let mut output = ToolOutput::ok(message);
    output.is_error = !success;
    output.result = Some(json!({"success": success, "message": message}));
    output
}

fn subagent_count(rows: &[Value]) -> usize {
    rows.iter().filter(|row| row.get("type").and_then(Value::as_str) == Some("assistant"))
        .flat_map(|row| row.pointer("/message/content").and_then(Value::as_array).into_iter().flatten())
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use")
            && matches!(block.get("name").and_then(Value::as_str), Some("Task" | "Agent")))
        .count()
}

fn unique<'a>(ids: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    ids.filter(|id| seen.insert(*id)).collect()
}

fn write_draft(rt: &Runtime, input: &Value) -> Result<Value, bool> {
    let (session_id, path, rows) = {
        let guard = rt.session.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(session) => (session.id.clone(), Some(session.path.clone()), session.transcript_rows()),
            None => (rt.owner_session_id.clone(), None, Vec::new()),
        }
    };
    let assistant: Vec<&Value> = rows.iter().filter(|row| row.get("type").and_then(Value::as_str) == Some("assistant")).collect();
    let requests: Vec<&str> = assistant.iter().filter_map(|row| row.get("requestId").and_then(Value::as_str)).collect();
    let succeeded: Vec<&str> = assistant.iter()
        .filter(|row| row.get("isApiErrorMessage").and_then(Value::as_bool) != Some(true))
        .filter_map(|row| row.get("requestId").and_then(Value::as_str)).collect();
    let all = unique(requests.iter().copied());
    let recent: Vec<&str> = all.iter().rev().take(3).rev().copied().collect();
    let unrequested: std::collections::HashSet<&str> = assistant.iter()
        .filter(|row| row.get("requestId").is_none() && row.get("isVirtual").and_then(Value::as_bool) != Some(true)
            && row.pointer("/message/model").and_then(Value::as_str) != Some("<synthetic>"))
        .filter_map(|row| row.pointer("/message/id").and_then(Value::as_str)).collect();
    let turns = all.len().max(unique(succeeded.iter().copied()).len() + unrequested.len());
    let model = rt.model.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let thinking = crate::thinking::request_field(&model, 0, json!("updates"));
    let thinking_type = thinking.as_ref().and_then(|field| field.get("type")).and_then(Value::as_str).map(str::to_owned);
    let project_dir_key = path.as_deref().and_then(|file| file.parent()).and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str()).filter(|name| !name.is_empty() && name.len() <= 255
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')).map(str::to_owned);
    let mut draft = json!({
        "type": input["type"], "title": input["title"], "details": input["details"],
        "trigger": "model_judgment",
        "request_ids": recent,
        "source_session_id": session_id,
        "cwd": rt.cwd.lock().unwrap_or_else(|e| e.into_inner()).to_string_lossy(),
        "model": model.chars().filter(|c| c.is_ascii_alphanumeric() || ".:_/@[]-".contains(*c)).take(64).collect::<String>(),
        "cli_version": crate::config::VERSION,
        "os": os_label(),
        "effort": rt.effort.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        "message_count": rows.iter().filter(|row| matches!(row.get("type").and_then(Value::as_str), Some("user" | "assistant" | "attachment" | "system"))).count(),
        "assistant_turn_count": turns,
        "subagent_count": subagent_count(&rows),
        "transcript_ref": path.as_ref().map(|file| json!({"session_file": file.to_string_lossy(), "message_range": null, "project_dir_key": project_dir_key})),
    });
    for key in ["area", "failure_mode", "task_category"] {
        if let Some(value) = input.get(key).filter(|value| value.is_string()) { draft[key] = value.clone(); }
    }
    if let Some(kind) = thinking_type { draft["thinking_type"] = json!(kind); }
    let (draft, evicted) = super::drafts::create(draft).map_err(|error| error.to_string().contains("too large"))?;
    let own = evicted.iter().filter(|old| old["source_session_id"] == draft["source_session_id"]).count();
    if own > 0 { super::drafts::note_removed(own); }
    Ok(draft)
}

pub async fn execute(rt: &Runtime, input: &Value) -> ToolOutput {
    if !enabled() {
        return result(false, if super::gate::refusal("/feedback").is_none() || super::gate::policy_cache_miss() {
            "SendFeedback is not enabled in this session."
        } else {
            "No draft was written: feedback is off here, so do not call SendFeedback again this session."
        });
    }
    let cap = call_cap();
    if CALLS.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n < cap).then_some(n + 1)).is_err() {
        return result(false, &format!("SendFeedback has reached its limit of {cap} calls per session. Do not call it again this session; drafts already queued are unaffected and the user can review them with /feedback."));
    }
    match write_draft(rt, input) {
        Ok(draft) => {
            super::drafts::note_created(&draft, true);
            result(true, &format!("Feedback draft queued locally (max {MAX_QUEUED} kept). Claude Code normally lets the user know it is waiting; they can review and send it with /feedback, and nothing is sent without their approval."))
        }
        Err(too_large) => result(false, if too_large { "Draft too large. Shorten the details and try once more." } else { "Could not write the feedback draft to disk." }),
    }
}

pub fn use_line(input: &Value) -> String {
    input.get("title").and_then(Value::as_str).map(|title| sanitized(title, 200)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #[test]
    fn model_behavior_drafts_need_a_mistake_that_cost_the_user() {
        let def = super::def().expect("SendFeedback is declared");
        let criteria = "when you hit a high-signal moment. That includes both PRODUCT issues and MODEL-BEHAVIOR issues:\n\
            - a reproducible failure of a Claude Code tool or feature was just resolved or abandoned\n\
            - the user clearly expressed frustration with Claude Code or with how you handled the task\n\
            - you hit a missing capability that blocked a reasonable request\n\
            - you notice, or the user points out, that your own behavior in this session went wrong in a way that cost them something\n\n\
            The draft is QUEUED LOCALLY.";
        assert!(def.description.contains(criteria), "{}", def.description);
        assert_eq!(def.description.matches("your own behavior").count(), 1);
    }
}
