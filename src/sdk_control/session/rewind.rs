use crate::util::ValueExt;
use serde_json::{json, Map, Value};

use super::super::{Ctx, HandlerResult, Reply, Request};
use super::fail;

pub async fn rewind_files(ctx: Ctx, request: Request) -> HandlerResult {
    let dry_run = request.get("dry_run") == Some(&Value::Bool(true));
    let message = request.str_at("user_message_id").unwrap_or("").to_string();
    let rt = ctx.rt.clone();
    let result = tokio::task::spawn_blocking(move || crate::checkpoints::rewind_files(&rt, &message, dry_run))
        .await
        .map_err(|_| super::error("rewind_files failed"))?;
    if !result.can_rewind {
        let text = result.error.unwrap_or_else(|| "Unexpected error".into());
        let text = text.strip_prefix("Failed to rewind: ").map(str::to_string).unwrap_or(text);
        if dry_run {
            return Ok(Reply::body(json!({ "canRewind": false, "error": text })));
        }
        return fail(text);
    }
    let mut body = Map::new();
    body.insert("canRewind".into(), json!(true));
    if dry_run {
        if let Some(files) = result.files_changed {
            body.insert("filesChanged".into(), json!(files));
        }
        if let Some(insertions) = result.insertions {
            body.insert("insertions".into(), json!(insertions));
        }
        if let Some(deletions) = result.deletions {
            body.insert("deletions".into(), json!(deletions));
        }
    } else if let Some(skipped) = result.skipped_links {
        body.insert("skippedLinks".into(), json!(skipped));
    }
    Ok(Reply::body(Value::Object(body)))
}

fn refused(reason: &str) -> Value {
    let text = match reason {
        "commands_queued" => "commands queued",
        "prompt_pending" => "prompt pending",
        "turn_running" => "turn running",
        "stale_target" => "stale target",
        "unseen_later_turn" => "unseen later turn",
        "poll_tool_result_target" => "poll tool_result target",
        "target_splits_tool_call" => "target splits a tool call",
        "delivered_poll_events_in_range" => "delivered poll events in range",
        "persist_failed" => "failed to persist rewind anchor",
        "state_changed" => "state changed",
        "usage_limited" => "usage limited",
        "expired" => "expired",
        _ => "target not found",
    };
    json!({ "rewound": false, "prefillText": Value::Null, "precedingAssistantUuid": Value::Null, "error": text, "reason": reason })
}

const POLL_TOOL: &str = "Poll";

fn poll_tool_result_target(rows: &[Value], cut: usize) -> bool {
    let Some(blocks) = rows.get(cut).filter(|row| row.str_at("type") == Some("user"))
        .and_then(|row| row.pointer("/message/content")).and_then(Value::as_array) else { return false };
    let polls: std::collections::HashSet<&str> = rows[..cut].iter()
        .filter(|row| row.str_at("type") == Some("assistant"))
        .filter_map(|row| row.pointer("/message/content").and_then(Value::as_array))
        .flatten()
        .filter(|block| block.str_at("type") == Some("tool_use") && block.str_at("name") == Some(POLL_TOOL))
        .filter_map(|block| block.str_at("id"))
        .collect();
    !polls.is_empty() && blocks.iter().any(|block| {
        block.str_at("type") == Some("tool_result")
            && block.str_at("tool_use_id").is_some_and(|id| polls.contains(id))
    })
}

fn delivered_poll_events_in_range(rows: &[Value], cut: usize) -> bool {
    rows.iter().skip(cut).any(|row| {
        row.str_at("type") == Some("attachment")
            && row.pointer("/attachment/type").and_then(Value::as_str) == Some("poll_events")
    })
}

fn busy_reason(queued: bool, running: bool, prompt_up: bool) -> &'static str {
    if queued {
        "commands_queued"
    } else if !running && prompt_up {
        "prompt_pending"
    } else {
        "turn_running"
    }
}

fn carries_prompt(row: &Value) -> bool {
    is_prompt(row)
        || (row.str_at("type") == Some("attachment")
            && row.pointer("/attachment/type").and_then(Value::as_str) == Some("queued_command")
            && row.pointer("/attachment/origin/kind").and_then(Value::as_str).is_none_or(|kind| kind == "human"))
}

fn unseen_after(rows: &[Value], cut: usize, last_seen: Option<&str>, held: &[String]) -> Option<&'static str> {
    let uuid_of = |row: &Value| row.str_at("uuid").map(str::to_string);
    let seen_at = last_seen.and_then(|seen| rows.iter().position(|row| uuid_of(row).as_deref() == Some(seen)));
    let later = rows
        .iter()
        .enumerate()
        .filter(|(index, row)| *index > cut && seen_at.is_none_or(|at| *index > at) && carries_prompt(row))
        .map(|(_, row)| row)
        .collect::<Vec<_>>();
    if later.is_empty() {
        return None;
    }
    if last_seen.is_none() {
        return Some("stale_target");
    }
    let all_held = !held.is_empty() && later.iter().all(|row| uuid_of(row).is_some_and(|uuid| held.contains(&uuid)));
    (!all_held).then_some("unseen_later_turn")
}

fn splits_tool_call(rows: &[Value], cut: usize) -> bool {
    fn blocks<'a>(row: &'a Value, role: &str, kind: &'a str) -> impl Iterator<Item = &'a Value> {
        row.pointer("/message/content").and_then(Value::as_array)
            .filter(|_| row.str_at("type") == Some(role))
            .into_iter().flatten()
            .filter(move |block| block.str_at("type") == Some(kind))
    }

    if blocks(&rows[cut], "user", "tool_result").next().is_some() {
        return true;
    }
    let retained_calls: std::collections::HashSet<&str> = rows[..cut].iter()
        .flat_map(|row| blocks(row, "assistant", "tool_use"))
        .filter_map(|block| block.str_at("id"))
        .collect();
    !retained_calls.is_empty() && rows[cut..].iter()
        .flat_map(|row| blocks(row, "user", "tool_result"))
        .filter_map(|block| block.str_at("tool_use_id"))
        .any(|id| retained_calls.contains(id))
}

const LISTED: usize = 10;
const REMOVED_LISTED: usize = 200;

fn is_prompt(row: &Value) -> bool {
    row.str_at("type") == Some("user")
        && row.get("isMeta") != Some(&Value::Bool(true))
        && row.get("isCompactSummary") != Some(&Value::Bool(true))
        && !row
            .pointer("/message/content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| !blocks.is_empty() && blocks.iter().all(|block| block.str_at("type") == Some("tool_result")))
}

fn cut_lists(rows: &[Value], first: usize) -> Value {
    let uuid_of = |row: &Value| row.str_at("uuid").map(str::to_string);
    let removed = &rows[first..];
    let kept = &rows[..first];
    let removed_users: Vec<String> = removed.iter().filter(|row| is_prompt(row)).filter_map(uuid_of).collect();
    if removed_users.len() > REMOVED_LISTED {
        return json!({});
    }
    let first_removed: Vec<String> = removed
        .iter()
        .filter(|row| {
            !matches!(row.get("type").and_then(Value::as_str), Some("attachment" | "progress"))
                && !(row.str_at("type") == Some("user") && row.get("isMeta") == Some(&Value::Bool(true)))
        })
        .filter_map(uuid_of)
        .take(LISTED)
        .collect();
    let mut last_kept: Vec<String> = kept
        .iter()
        .filter(|row| matches!(row.get("type").and_then(Value::as_str), Some("user" | "assistant")))
        .filter_map(uuid_of)
        .collect();
    let skip = last_kept.len().saturating_sub(LISTED);
    last_kept.drain(..skip);
    json!({ "removedUserMessageUuids": removed_users, "firstRemovedUuids": first_removed, "lastKeptUuids": last_kept })
}

fn conversation_row(row: &Value) -> bool {
    matches!(row.get("type").and_then(Value::as_str), Some("user" | "assistant"))
}

fn summarized_cut(rows: &[Value], boundary: usize, target: &str) -> Option<usize> {
    let tail = &rows[boundary + 1..];
    let summary = boundary + 1 + tail.iter().rposition(|row| row.bool_at("isCompactSummary") == Some(true))?;
    if !rows[summary].get("summarizedTurnPromptUuids")?.as_array()?
        .iter().any(|uuid| uuid.as_str() == Some(target))
        || rows[summary + 1..].iter().any(carries_prompt)
    {
        return None;
    }
    let mut first = summary + 1;
    let marker = rows[boundary].get("compactMetadata")?;
    if let Some(preserved) = marker.get("preservedMessages") {
        if preserved.get("anchorUuid")?.as_str()? != rows[summary].get("uuid")?.as_str()? {
            return None;
        }
        let mut ids = std::collections::HashMap::new();
        for id in preserved.get("uuids")?.as_array()? { ids.insert(id.as_str()?, false); }
        if let Some(all) = preserved.get("allUuids") {
            for id in all.as_array()? { ids.insert(id.as_str()?, false); }
        }
        let kept_row = |row: &Value| row.str_at("uuid").is_some_and(|uuid| ids.contains_key(uuid));
        first += rows[first..].iter().take_while(|row| kept_row(row)).count();
        if rows[first..].iter().any(kept_row) { return None; }
        // Native compaction records the UUIDs in place, before the boundary;
        // imported transcripts may instead place them just after the summary.
        for row in rows[..boundary].iter().chain(&rows[summary + 1..first]) {
            if let Some(seen) = row.str_at("uuid").and_then(|uuid| ids.get_mut(uuid)) {
                if *seen || carries_prompt(row) { return None; }
                *seen = true;
            }
        }
        if ids.values().any(|seen| !seen) { return None; }
    } else if marker.get("preservedSegment").is_some() {
        return None;
    }
    Some(rows[first..].iter().position(conversation_row).map_or(rows.len(), |index| first + index))
}

pub async fn rewind_conversation(ctx: Ctx, request: Request) -> HandlerResult {
    rewind(ctx, request, None).await
}

pub(crate) async fn rewind_hosted(ctx: Ctx, request: Request, timing: crate::bridge::worker::RewindTiming) -> HandlerResult {
    rewind(ctx, request, Some(timing)).await
}

async fn rewind(ctx: Ctx, request: Request, timing: Option<crate::bridge::worker::RewindTiming>) -> HandlerResult {
    let Some(target) = request.str_at("target_message_uuid").map(str::to_string) else {
        return fail("rewind_conversation: target_message_uuid must be a string");
    };
    if timing.is_some_and(|timing| timing.expired(request.get("expires_at"))) {
        return Ok(Reply::body(refused("expired")));
    }
    let interrupt = request.get("interrupt_if_running") == Some(&Value::Bool(true));
    let queued = !ctx.rt.inbound.lock().unwrap_or_else(|error| error.into_inner()).is_empty();
    let running = ctx.session.turn_running();
    let prompt_up = crate::sdk_control::host::permission_prompt_up();
    if running || prompt_up {
        if !interrupt || queued || !running {
            return Ok(Reply::body(refused(busy_reason(queued, running, prompt_up))));
        }
        super::interrupt::stop_turn(&ctx, None);
    } else if queued {
        return Ok(Reply::body(refused("commands_queued")));
    }
    let allow_assistant = request.get("allow_assistant_target") == Some(&Value::Bool(true));
    let allow_summarized = request.get("allow_summarized_target") == Some(&Value::Bool(true));
    let last_seen = request.str_at("last_seen_user_message_uuid").map(str::to_string);
    let held: Vec<String> = request.array_at("held_user_message_uuids")
        .map(|uuids| uuids.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let outcome = ctx
        .session
        .with_loop(move |state| -> Value {
            // A new prompt may be queued while the active turn unwinds.
            if !state.rt.inbound.lock().unwrap_or_else(|error| error.into_inner()).is_empty() {
                return refused("commands_queued");
            }
            let Ok(mut session) = state.rt.session.lock() else { return refused("persist_failed"); };
            let Some(active) = session.as_mut() else { return refused("target_not_found"); };
            let path = active.path.clone();
            // No transcript is written before the first prompt: nothing to rewind to.
            if !path.exists() {
                return refused("target_not_found");
            }
            let Ok(snapshot) = active.rewind_snapshot() else { return refused("persist_failed"); };
            let rows = &snapshot.rows;
            let boundary = rows.iter().rposition(|row| {
                row.str_at("type") == Some("system")
                    && row.str_at("subtype") == Some("compact_boundary")
            });
            let start = boundary.map_or(0, |index| index + 1);
            let direct = crate::checkpoints::conversation_plan(&rows[start..], &target, allow_assistant)
                .filter(|plan| rows[start + plan.cut_index].get("isCompactSummary") != Some(&Value::Bool(true)));
            let (cut, draft, stand_in, after_summary) = if let Some(plan) = direct {
                (start + plan.cut_index, plan.draft, plan.stand_in, false)
            } else if let Some(cut) = boundary.filter(|_| allow_summarized).and_then(|index| summarized_cut(rows, index, &target)) {
                (cut, None, crate::checkpoints::stand_in_record(&target), true)
            } else {
                return refused("target_not_found");
            };
            if let Some(reason) = unseen_after(rows, cut, last_seen.as_deref(), &held) {
                return refused(reason);
            }
            if poll_tool_result_target(&rows[start..], cut - start) {
                return refused("poll_tool_result_target");
            }
            if cut < rows.len() && splits_tool_call(&rows[start..], cut - start) {
                return refused("target_splits_tool_call");
            }
            if delivered_poll_events_in_range(&rows[start..], cut - start) {
                return refused("delivered_poll_events_in_range");
            }
            let first = snapshot.first_removed(cut, &target);
            let preceding = if after_summary { Value::Null } else {
                rows[start..first].iter().rev()
                    .find(|row| row.str_at("type") == Some("assistant"))
                    .and_then(|row| row.get("uuid").cloned())
                    .unwrap_or(Value::Null)
            };
            // A cut just after the summary removes no prompt the host could
            // name, so the cut lists are left out.
            let lists = (!after_summary).then(|| cut_lists(&rows[start..], first - start));
            if active.apply_rewind(&snapshot, first, stand_in, draft.is_none()).is_err() {
                return refused("persist_failed");
            }
            drop(session);
            crate::checkpoints::forget_store(&path);
            match crate::session::read_session(&path) {
                Ok(loaded) => *state.messages = loaded.messages,
                Err(_) => return refused("persist_failed"),
            }
            state.rt.code_mode.reset();
            let mut body = json!({
                "rewound": true,
                "targetMessageUuid": target,
                "prefillText": draft.unwrap_or_default(),
                "precedingAssistantUuid": preceding,
            });
            if after_summary {
                body["resolution"] = json!("after_summary");
            }
            if let (Some(body), Some(Value::Object(lists))) = (body.as_object_mut(), lists) {
                body.extend(lists);
            }
            body
        })
        .await?;
    Ok(Reply::body(outcome))
}

pub async fn fork_conversation(_ctx: Ctx, request: Request) -> HandlerResult {
    if request.get("target_message_uuid").is_some_and(|value| !value.is_string()) {
        return fail("fork_conversation: target_message_uuid must be a string");
    }
    if request.get("title").is_some_and(|value| !value.is_string()) {
        return fail("fork_conversation: title must be a string");
    }
    Ok(Reply::body(json!({ "forked": false, "error": "unsupported", "reason": "unsupported" })))
}

pub async fn seed_read_state(ctx: Ctx, request: Request) -> HandlerResult {
    let (Some(path), Some(mtime)) = (request.str_at("path"), request.f64_at("mtime")) else {
        return Ok(Reply::ack());
    };
    let path = std::path::PathBuf::from(path);
    let path = if path.is_absolute() { path } else { ctx.rt.cwd().join(path) };
    let readable = {
        let policy = ctx.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        matches!(policy.judge("Read", &json!({ "file_path": path.display().to_string() })), crate::permissions::Verdict::Allow(_))
    };
    if readable {
        if let Ok(metadata) = std::fs::metadata(&path) {
            let modified = metadata.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
            if let Some(modified) = modified.filter(|_| metadata.is_file() && metadata.len() <= 10 * 1024 * 1024) {
                let millis = modified.as_millis() as i64;
                if (millis as f64) <= mtime {
                    if let Ok(mut files) = ctx.rt.read_files.lock() {
                        files.insert(
                            crate::tools::normalize(&path),
                            crate::tools::FileStamp { modified_nanos: modified.as_nanos(), len: metadata.len(), digest: None },
                        );
                    }
                    ctx.rt.record_read_state(
                        &path,
                        crate::tools::ReadState {
                            timestamp_ms: millis,
                            offset: None,
                            limit: None,
                            is_partial_view: false,
                            content_not_in_model_context: true,
                        },
                    );
                }
            }
        }
    }
    Ok(Reply::ack())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewind_keeps_tool_calls_and_their_results_together() {
        let rows = [
            json!({"type":"user", "message":{"content":"Read the note"}}),
            json!({"type":"assistant", "message":{"content":[{"type":"tool_use","id":"read"}]}}),
            json!({"type":"user", "message":{"content":"One more detail"}}),
            json!({"type":"user", "message":{"content":[{"type":"tool_result","tool_use_id":"read"}]}}),
            json!({"type":"user", "message":{"content":"Next question"}}),
            json!({"type":"assistant", "message":{"content":[{"type":"tool_use","id":"other"}]}}),
            json!({"type":"user", "message":{"content":[{"type":"tool_result","tool_use_id":"other"}]}}),
        ];
        assert!(splits_tool_call(&rows, 2));
        assert!(splits_tool_call(&rows, 3));
        assert!(!splits_tool_call(&rows, 0));
        assert!(!splits_tool_call(&rows, 4));
    }

    #[test]
    fn summarized_cut_requires_a_resolved_anchor_and_intact_kept_rows() {
        let mut rows = [
            json!({"type":"assistant","uuid":"kept"}),
            json!({"type":"system","subtype":"compact_boundary","compactMetadata":{
                "preservedMessages":{"anchorUuid":"summary","uuids":["kept"]}
            }}),
            json!({"type":"user","uuid":"summary","isCompactSummary":true,"summarizedTurnPromptUuids":["old"]}),
            json!({"type":"assistant","uuid":"reply"}),
        ];
        assert_eq!(summarized_cut(&rows, 1, "old"), Some(3));
        assert_eq!(summarized_cut(&rows, 1, "not-summarized"), None);
        rows[1]["compactMetadata"]["preservedMessages"]["anchorUuid"] = json!("other");
        assert_eq!(summarized_cut(&rows, 1, "old"), None);
        rows[1]["compactMetadata"]["preservedMessages"]["anchorUuid"] = json!("summary");
        rows[0]["uuid"] = json!("other");
        assert_eq!(summarized_cut(&rows, 1, "old"), None);
        rows[0]["uuid"] = json!("kept");
        rows[3] = json!({"type":"user","uuid":"new","message":{"content":"Next question"}});
        assert_eq!(summarized_cut(&rows, 1, "old"), None);
    }

    #[test]
    fn rewind_refuses_a_poll_result_target_and_delivered_poll_events() {
        let rows = [
            json!({"type":"user", "message":{"content":"Watch the build"}}),
            json!({"type":"assistant", "message":{"content":[{"type":"tool_use","id":"poll-1","name":"Poll","input":{}}]}}),
            json!({"type":"user", "message":{"content":[{"type":"tool_result","tool_use_id":"poll-1","content":"events"}]}}),
            json!({"type":"attachment", "attachment":{"type":"poll_events"}}),
            json!({"type":"user", "message":{"content":"Next question"}}),
            json!({"type":"assistant", "message":{"content":[{"type":"tool_use","id":"bash","name":"Bash","input":{}}]}}),
            json!({"type":"user", "message":{"content":[{"type":"tool_result","tool_use_id":"bash","content":"ok"}]}}),
        ];
        assert!(poll_tool_result_target(&rows, 2));
        assert!(!poll_tool_result_target(&rows, 6));
        assert!(!poll_tool_result_target(&rows, 0));
        assert!(delivered_poll_events_in_range(&rows, 0));
        assert!(delivered_poll_events_in_range(&rows, 3));
        assert!(!delivered_poll_events_in_range(&rows, 4));
    }

    #[test]
    fn busy_refusals_follow_the_reference_order() {
        assert_eq!(busy_reason(true, true, true), "commands_queued");
        assert_eq!(busy_reason(false, false, true), "prompt_pending");
        assert_eq!(busy_reason(false, true, true), "turn_running");
        assert_eq!(busy_reason(false, true, false), "turn_running");
        for (reason, text) in [
            ("prompt_pending", "prompt pending"),
            ("poll_tool_result_target", "poll tool_result target"),
            ("delivered_poll_events_in_range", "delivered poll events in range"),
            ("state_changed", "state changed"),
            ("usage_limited", "usage limited"),
        ] {
            assert_eq!(refused(reason)["error"], text);
            assert_eq!(refused(reason)["reason"], reason);
        }
    }
}
