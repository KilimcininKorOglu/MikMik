use serde_json::{json, Map, Value};

use super::{ladder, post_compact, pre_compact, summarize, summary_section, tools_used, Fail, BLOCKED};
use crate::api::{BillingOrigin, ContentBlock, Message, MessagesRequest};
use crate::tools::Runtime;

const FROM_PROMPT: &str = include_str!("../../assets/compact_partial_from.txt");
const UP_TO_PROMPT: &str = include_str!("../../assets/compact_partial_up_to.txt");

const RETRIES: usize = 3;

pub const TOO_LONG: &str = "Conversation too long. Press esc twice to go up a few messages and try again.";
const NO_SUMMARY: &str = "Failed to generate conversation summary - response did not contain valid text content";
pub const NOT_IN_CONTEXT: &str = "That message is no longer in the active context. Choose a more recent message.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    From,
    UpTo,
}

impl Direction {
    pub fn name(self) -> &'static str {
        match self {
            Direction::From => "from",
            Direction::UpTo => "up_to",
        }
    }
}

pub fn prompt(direction: Direction, instructions: Option<&str>) -> String {
    let base = match direction {
        Direction::From => FROM_PROMPT,
        Direction::UpTo => UP_TO_PROMPT,
    };
    let Some(instructions) = instructions.filter(|text| !text.trim().is_empty()) else {
        return base.to_string();
    };
    let at = base.rfind("\n\nREMINDER: Do NOT call any tools.").unwrap_or(base.len());
    format!("{}\n\nAdditional Instructions:\n{instructions}{}", &base[..at], &base[at..])
}

fn joined_instructions(hooks: Option<String>, context: Option<&str>) -> Option<String> {
    let own = context.map(|text| format!("User context: {text}"));
    match (hooks.filter(|text| !text.is_empty()), own) {
        (Some(hooks), Some(own)) => Some(format!("{hooks}\n\n{own}")),
        (hooks, own) => hooks.or(own),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct RowPlan {
    pub summarized: usize,
    pub kept: Vec<String>,
    pub logical_parent: Option<String>,
    pub later_twins: usize,
    pub text: String,
}

fn row_type(row: &Value) -> Option<&str> {
    row.get("type").and_then(Value::as_str)
}

fn is_boundary(row: &Value) -> bool {
    row_type(row) == Some("system") && row.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
}

fn first_text(row: &Value) -> Option<String> {
    match row.pointer("/message/content")? {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => blocks
            .iter()
            .find(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|block| block.get("text").and_then(Value::as_str))
            .map(str::to_string),
        _ => None,
    }
}

fn is_prompt(row: &Value) -> bool {
    row_type(row) == Some("user")
        && ![ "isMeta", "isCompactSummary", "isSidechain" ].iter().any(|key| row.get(*key).and_then(Value::as_bool) == Some(true))
        && first_text(row).is_some()
}

pub fn row_plan(rows: &[Value], uuid: &str, direction: Direction) -> Option<RowPlan> {
    let start = rows.iter().rposition(is_boundary).map_or(0, |at| at + 1);
    let mut window: Vec<&Value> = rows[start..]
        .iter()
        .filter(|row| matches!(row_type(row), Some("user" | "assistant" | "attachment" | "system")))
        .filter(|row| row.get("isSidechain").and_then(Value::as_bool) != Some(true))
        .filter(|row| row.get("uuid").and_then(Value::as_str).is_some())
        .collect();
    // A previous partial summary splices earlier rows back into the active
    // conversation at its anchor. Their physical position is before the boundary.
    if let Some(boundary) = start.checked_sub(1).and_then(|i| rows.get(i)) {
        if let Some(preserved) = boundary.pointer("/compactMetadata/preservedMessages") {
            let anchor = preserved["anchorUuid"].as_str()?;
            let insert = if boundary["uuid"] == anchor { 0 } else { window.iter().position(|row| row["uuid"] == anchor)? + 1 };
            let by_id: std::collections::HashMap<_, _> = rows[..start - 1].iter()
                .filter(|row| row["isSidechain"] != true && !is_boundary(row))
                .filter_map(|row| Some((row["uuid"].as_str()?, row))).collect();
            let kept = preserved["uuids"].as_array()?.iter()
                .map(|id| by_id.get(id.as_str()?).copied()).collect::<Option<Vec<_>>>()?;
            window.splice(insert..insert, kept);
        }
    }
    let at = window.iter().rposition(|row| row.get("uuid").and_then(Value::as_str) == Some(uuid))?;
    let picked = window[at];
    if !is_prompt(picked) {
        return None;
    }
    let text = first_text(picked)?;
    let uuids = |rows: &[&Value]| -> Vec<String> {
        rows.iter().filter_map(|row| row.get("uuid").and_then(Value::as_str).map(str::to_string)).collect()
    };
    let (summarized, kept) = match direction {
        Direction::From => (window.len() - at, uuids(&window[..at])),
        // The kept tail leaves out boundaries and earlier summaries.
        Direction::UpTo => {
            let tail: Vec<&Value> = window[at..]
                .iter()
                .copied()
                .filter(|row| !is_boundary(row) && row.get("isCompactSummary").and_then(Value::as_bool) != Some(true))
                .collect();
            (at, uuids(&tail))
        }
    };
    let later_twins = window[at + 1..].iter().filter(|row| is_prompt(row) && first_text(row).as_deref() == Some(text.as_str())).count();
    Some(RowPlan {
        summarized,
        kept,
        logical_parent: window[..at].last().and_then(|row| row.get("uuid").and_then(Value::as_str)).map(str::to_string),
        later_twins,
        text,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Split {
    pub message: usize,
    pub block: usize,
}

pub fn locate(messages: &[Message], text: &str, later_twins: usize) -> Option<Split> {
    messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, message)| message.role == "user")
        .filter_map(|(index, message)| {
            let block = message.content.iter().position(|block| matches!(block, ContentBlock::Text { text: own, .. } if own == text))?;
            Some(Split { message: index, block })
        })
        .nth(later_twins)
}

fn halves(messages: &[Message], split: Split) -> (Vec<Message>, Vec<Message>) {
    let mut before = messages[..split.message].to_vec();
    let mut after = Vec::with_capacity(messages.len() - split.message);
    let picked = &messages[split.message];
    if split.block > 0 {
        let mut lead = picked.clone();
        lead.content.truncate(split.block);
        lead.billing_origin = BillingOrigin::Meta;
        before.push(lead);
    }
    let mut rest = picked.clone();
    rest.content.drain(..split.block);
    rest.billing_origin = match picked.billing_origin {
        BillingOrigin::User(Some(index)) => BillingOrigin::User(Some(index.saturating_sub(split.block))),
        other => other,
    };
    after.push(rest);
    after.extend(messages[split.message + 1..].iter().cloned());
    (before, after)
}

fn rebuilt(direction: Direction, before: Vec<Message>, after: Vec<Message>, text: &str) -> Vec<Message> {
    match direction {
        Direction::From => {
            let mut out = before;
            match out.last_mut().filter(|message| message.role == "user") {
                Some(last) => last.content.push(ContentBlock::text(text)),
                None => out.push(Message::user(text)),
            }
            out
        }
        Direction::UpTo => {
            let mut rest = after.into_iter();
            let mut out = Vec::new();
            let mut summary = Message::user(text);
            if let Some(first) = rest.next() {
                if first.role == "user" {
                    summary.content.extend(first.content);
                    out.push(summary);
                } else {
                    out.push(summary);
                    out.push(first);
                }
            } else {
                out.push(summary);
            }
            out.extend(rest);
            out
        }
    }
}

pub struct Summarized {
    pub messages: Vec<Message>,
    pub cost: f64,
    pub summary: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    Blocked(String),
    Failed(String),
}

impl Refused {
    pub fn text(&self) -> &str {
        match self {
            Refused::Blocked(text) | Refused::Failed(text) => text,
        }
    }
}

pub async fn run(
    rt: &std::sync::Arc<Runtime>,
    template: &MessagesRequest,
    messages: &[Message],
    split: Split,
    plan: &RowPlan,
    direction: Direction,
    context: Option<&str>,
) -> Result<Summarized, Refused> {
    let started = std::time::Instant::now();
    let (before, after) = halves(messages, split);
    if plan.summarized == 0 || (direction == Direction::UpTo && before.is_empty()) {
        return Err(Refused::Failed(match direction {
            Direction::UpTo => "Nothing to summarize before the selected message.",
            Direction::From => "Nothing to summarize after the selected message.",
        }.into()));
    }
    let pre = pre_compact(rt, "manual", None).await;
    if let Some(blocked) = pre.blocked_by {
        crate::skills::debug_log_at("WARN", &format!("{BLOCKED}: {blocked}"));
        return Err(Refused::Blocked(format!("{BLOCKED}: {blocked}")));
    }
    let instructions = joined_instructions(pre.instructions, context);
    let prompt = prompt(direction, instructions.as_deref());
    let mut request = std::borrow::Cow::Borrowed(match direction {
        Direction::From => messages,
        Direction::UpTo => before.as_slice(),
    });
    let mut stripped = false;
    let mut cuts = 0usize;
    let (raw, cost) = loop {
        let strip_helps = !stripped && ladder::has_media(&request);
        let without_media = stripped.then(|| ladder::strip_media(&request));
        let sent = without_media.as_deref().unwrap_or(&request);
        match summarize(rt, template, sent, &prompt, "manual", strip_helps).await {
            Ok(done) => break done,
            Err(Fail::Failed(reason)) if reason == super::EMPTY_SUMMARY || reason == super::NO_ASSISTANT_MESSAGE => {
                return Err(Refused::Failed(NO_SUMMARY.into()))
            }
            Err(Fail::Failed(reason)) => return Err(Refused::Failed(reason)),
            Err(Fail::MediaTooLarge) if !stripped => stripped = true,
            Err(Fail::MediaTooLarge) => return Err(Refused::Failed(TOO_LONG.into())),
            Err(Fail::PromptTooLong { gap }) => {
                let next = (cuts < RETRIES).then(|| ladder::next_head(&request, &[], cuts, gap, stripped)).flatten();
                let Some(next) = next else { return Err(Refused::Failed(TOO_LONG.into())) };
                request = std::borrow::Cow::Owned(next);
                cuts += 1;
            }
        }
    };
    let start_hooks = super::session_start(rt, None, &template.model, &mut |_: Value| {}).await;
    let start_texts = super::session_start_texts(&start_hooks);
    post_compact(rt, "manual", &raw).await;
    let (kept_side, summarized_side) = match direction {
        Direction::From => (&before, &after),
        Direction::UpTo => (&after, &before),
    };
    let restored = super::restore_read_files(rt, summarized_side, kept_side).await;
    let running_shells = super::task_status::attachments(rt.api.session_id().as_deref(), rt.api.agent_id(), template.tools.as_deref().unwrap_or_default());
    let invoked_skills = crate::skills::invoked::compaction_attachment(rt, &template.model, kept_side, messages);
    let setup = crate::prompt::first_week::carry(rt, messages, kept_side);
    let cwd = rt.cwd();
    let model = template.model.clone();
    let split_layout = crate::model::split_context(&model);
    let permission_mode = rt.policy.lock().map(|policy| policy.mode.as_str().to_string()).unwrap_or_default();
    let plan_path = rt.policy.lock().ok().and_then(|policy| policy.plan_file.clone());
    let enabled = crate::tool_pool::enabled(rt);
    let mut sections = crate::prompt::environment_sections_for(rt, &cwd, &model, &permission_mode, plan_path.as_deref(), &enabled);
    sections.after_summary(rt);
    let mut listings: Vec<(&'static str, &str)> = Vec::new();
    for (kind, text) in [
        ("deferred_tools_delta", sections.deferred_tools.as_deref()),
        ("agent_listing_delta", sections.agents.as_deref()),
        ("skill_listing", sections.skills.as_deref()),
        ("environment", Some(sections.environment.as_str())),
        ("model", Some(sections.model.as_str())),
    ] {
        if let Some(text) = text.filter(|text| !text.is_empty() && !carries(kept_side, text)) {
            listings.push((kind, text));
        }
    }

    let session_id = template.scope.as_ref().map(|scope| scope.session_id().to_string()).ok_or_else(|| Refused::Failed("the session is no longer current".into()))?;
    let prior_scope = template.scope.as_ref().ok_or_else(|| Refused::Failed("the session is no longer current".into()))?;
    let mut identity = rt.api.session_identity_guard().map_err(|error| Refused::Failed(error.to_string()))?;
    if !identity.matches_scope(prior_scope) {
        return Err(Refused::Failed("The conversation changed. Try again.".into()));
    }
    let tools = tools_used(messages);
    {
        let mut guard = rt.session.lock().map_err(|_| Refused::Failed("Session transcript is unavailable".into()))?;
        let session = guard.as_mut().ok_or_else(|| Refused::Failed("Session transcript is unavailable".into()))?;
        if session.id != session_id {
            return Err(Refused::Failed("The conversation changed. Try again.".into()));
        }
        let text = summary_section(&raw, &tools, &session.path, &request);
        if session.record.slug.is_none() {
            session.ensure_plan_path(None);
        }
        let rerecorded: &[String] = if super::rerecords_kept_rows(rt.interactive, session.write_failed()) { &plan.kept } else { &[] };
        session.compaction_save(rerecorded);
        super::clear_precomputed(&session_id);
        crate::autonomous_loop::reset();
        let pre_tokens = session.record.context.tokens(4, &[]);
        let mut next = rebuilt(direction, before, after, &text);
        let post_tokens = super::tokens_of(next.iter(), 4.0);
        let summary_uuid = uuid::Uuid::new_v4().to_string();
        let mut metadata = Map::new();
        metadata.insert("trigger".into(), json!("manual"));
        metadata.insert("preTokens".into(), json!(pre_tokens));
        if let Some(context) = context {
            metadata.insert("userContext".into(), json!(context));
        }
        metadata.insert("messagesSummarized".into(), json!(plan.summarized));
        {
            let rows = session.transcript_rows();
            let start = rows.iter().rposition(|row| row.get("subtype").and_then(Value::as_str) == Some("compact_boundary")).unwrap_or(0);
            let discovered = super::discovered_tools(rt, &rows[start..]);
            if !discovered.is_empty() {
                metadata.insert("preCompactDiscoveredTools".into(), json!(discovered));
            }
        }
        metadata.insert("durationMs".into(), json!(started.elapsed().as_millis() as u64));
        metadata.insert("postTokens".into(), json!(post_tokens));
        let boundary_uuid_slot = "__boundary__";
        if let (Some(head), Some(tail)) = (plan.kept.first(), plan.kept.last()) {
            let anchor = match direction {
                Direction::From => boundary_uuid_slot.to_string(),
                Direction::UpTo => summary_uuid.clone(),
            };
            metadata.insert("preservedSegment".into(), json!({ "headUuid": head, "anchorUuid": anchor, "tailUuid": tail }));
            metadata.insert("preservedMessages".into(), json!({ "anchorUuid": anchor, "uuids": plan.kept, "allUuids": plan.kept }));
        }
        let mut boundary = session.build_compact_boundary(Value::Object(metadata), plan.logical_parent.as_deref(), true);
        let boundary_uuid = boundary.get("uuid").and_then(Value::as_str).unwrap_or_default().to_string();
        if direction == Direction::From {
            for pointer in ["/compactMetadata/preservedSegment/anchorUuid", "/compactMetadata/preservedMessages/anchorUuid"] {
                if let Some(slot) = boundary.pointer_mut(pointer) {
                    *slot = json!(boundary_uuid);
                }
            }
        }
        session.write_record(boundary);
        let summary = session.build_compact_summary(&summary_uuid, &text, None, false);
        session.write_record(with_summarize_metadata(summary, !plan.kept.is_empty(), plan.summarized, context, direction));
        for item in &restored {
            session.record_attachment_blocks_as(item.attachment.clone(), Some(&item.rendered()), item.compact_role());
        }
        let plan_reminder = (rt.api.agent_id().is_none()).then(|| session.ensure_plan_path(None)).and_then(|path| {
            super::plan_reference(&path.to_string_lossy(), std::fs::read_to_string(&path).ok()?)
        });
        for (attachment, text) in running_shells.iter().chain(&plan_reminder).chain(&invoked_skills).chain(&setup) {
            session.record_attachment(attachment.clone(), Some(text), "system", false);
        }
        let kinds: Vec<&str> = listings.iter().map(|(kind, _)| *kind).collect();
        crate::record_section_attachments(rt, session, &model, &cwd, &sections, &kinds, true);
        for item in &start_hooks {
            session.record_attachment(item.attachment.clone(), item.rendered.as_deref(), "system", false);
        }
        // The re-announced listing names its tools: the next request's delta
        // has nothing to add for them.
        if kinds.contains(&"deferred_tools_delta") {
            if let Ok(mut announced) = rt.mcp_announcements.lock() {
                announced.names.extend(sections.deferred_tool_names.iter().cloned());
            }
        }
        for item in restored.iter().filter(|item| !item.blocks.is_empty()) {
            next.push(Message::user_blocks(item.blocks.clone()));
        }
        let reminders = running_shells.iter().chain(&plan_reminder).chain(&invoked_skills).map(|(_, text)| text.as_str())
            .chain(listings.iter().map(|(_, text)| *text))
            .chain(setup.iter().map(|(_, text)| text.as_str()))
            .chain(start_texts.iter().copied());
        for text in reminders {
            if split_layout {
                crate::agent::push_system_text(&mut next, text);
            } else {
                crate::agent::attach_to_tool_result(&mut next, text);
            }
        }
        if rt.depth == 0 {
            crate::instructions_loaded::arm("compact");
        }
        if let Some(marker) = (rt.depth == 0).then(crate::goal::compaction_marker).flatten() {
            session.record_attachment(marker, None, "system", false);
        }
        session.record.begin_compacted();
        session.record.compact_snapshot = true;
        crate::advisor::reset(&session_id);
        if session.transcript_failed() {
            identity.advance_classifier_epoch_preserving_beta();
        } else {
            identity.reset_classifier_beta();
        }
        if rt.api.agent_id().is_none() {
            identity.arm_context_compacted("manual");
            crate::prompt_cache::compacted(&session_id, crate::transcript::now_millis());
        }
        identity.refresh_scope(prior_scope).map_err(|error| Refused::Failed(error.to_string()))?;
        drop(guard);
        drop(identity);
        Ok(Summarized { messages: next, cost, summary: text })
    }
}

fn with_summarize_metadata(row: Value, kept: bool, summarized: usize, context: Option<&str>, direction: Direction) -> Value {
    if !kept {
        return row;
    }
    let Value::Object(fields) = row else { return row };
    let mut meta = Map::new();
    meta.insert("messagesSummarized".into(), json!(summarized));
    if let Some(context) = context {
        meta.insert("userContext".into(), json!(context));
    }
    meta.insert("direction".into(), json!(direction.name()));
    let mut out = Map::new();
    for (key, value) in fields {
        if key == "isVisibleInTranscriptOnly" {
            continue;
        }
        let summary = key == "isCompactSummary";
        out.insert(key, value);
        if summary {
            out.insert("summarizeMetadata".into(), Value::Object(meta.clone()));
        }
    }
    Value::Object(out)
}

fn carries(messages: &[Message], text: &str) -> bool {
    messages.iter().flat_map(|message| &message.content).any(|block| match block {
        ContentBlock::Text { text: seen, .. } => seen.contains(text),
        ContentBlock::ToolResult { content, .. } => match content {
            Value::String(seen) => seen.contains(text),
            Value::Array(items) => items.iter().any(|item| item.get("text").and_then(Value::as_str).is_some_and(|seen| seen.contains(text))),
            _ => false,
        },
        _ => false,
    })
}

pub fn hint_suffix(summary: &str, key: &str) -> String {
    if summary.contains("\nIf you need specific details from before compaction (like exact code snippets, error messages, or content you generated), read the full transcript at: ") {
        format!(" ({key} for the summary)")
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_row(uuid: &str, text: &str) -> Value {
        json!({"type": "user", "uuid": uuid, "message": {"role": "user", "content": text}})
    }

    fn assistant_row(uuid: &str) -> Value {
        json!({"type": "assistant", "uuid": uuid, "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}]}})
    }

    #[test]
    fn the_prompts_carry_the_direction_and_the_context() {
        assert!(prompt(Direction::From, None).contains("summary of the RECENT portion of the conversation"));
        assert!(prompt(Direction::UpTo, None).contains("This summary will be placed at the start of a continuing session"));
        let with = prompt(Direction::From, joined_instructions(Some("hook says".into()), Some("keep the API notes")).as_deref());
        assert!(with.contains("\n\nAdditional Instructions:\nhook says\n\nUser context: keep the API notes\n\nREMINDER: Do NOT call any tools."));
        assert!(with.ends_with("Tool calls will be rejected and you will fail the task."));
        assert_eq!(joined_instructions(None, None), None);
        assert_eq!(joined_instructions(None, Some("x")).as_deref(), Some("User context: x"));
    }

    #[test]
    fn the_row_plan_splits_the_active_context_at_the_prompt() {
        let rows = vec![
            user_row("old", "before the compaction"),
            json!({"type": "system", "subtype": "compact_boundary", "uuid": "b"}),
            user_row("u1", "first"),
            assistant_row("a1"),
            json!({"type": "progress", "uuid": "p"}),
            user_row("u2", "again"),
            assistant_row("a2"),
            user_row("u3", "again"),
            assistant_row("a3"),
        ];
        let from = row_plan(&rows, "u2", Direction::From).unwrap();
        assert_eq!((from.summarized, from.kept.clone(), from.logical_parent.as_deref(), from.later_twins), (4, vec!["u1".to_string(), "a1".into()], Some("a1"), 1));
        let up_to = row_plan(&rows, "u2", Direction::UpTo).unwrap();
        assert_eq!((up_to.summarized, up_to.kept), (2, vec!["u2".to_string(), "a2".into(), "u3".into(), "a3".into()]));
        assert_eq!(row_plan(&rows, "old", Direction::From), None);
        assert_eq!(row_plan(&rows, "a1", Direction::From), None);
    }

    #[test]
    fn summarize_from_before_an_earlier_summary_keeps_the_prefix() {
        let rows = vec![
            user_row("u1", "keep"), assistant_row("a1"), user_row("u2", "start here"),
            user_row("gone", "already summarized"),
            json!({"type":"system","subtype":"compact_boundary","uuid":"b","compactMetadata":{
                "preservedMessages":{"anchorUuid":"b","uuids":["u1","a1","u2"]}}}),
            json!({"type":"user","uuid":"s","isCompactSummary":true,"message":{"content":"previous summary"}}),
            user_row("u3", "later"),
        ];
        let plan = row_plan(&rows, "u2", Direction::From).unwrap();
        assert_eq!(plan.kept, ["u1", "a1"]);
        assert_eq!(plan.summarized, 3);
        assert!(row_plan(&rows, "gone", Direction::From).is_none());
    }

    #[test]
    fn twins_are_told_apart_from_the_end() {
        let mut lead = Message::user_blocks(vec![ContentBlock::text("<system-reminder>ctx</system-reminder>"), ContentBlock::text("again")]);
        lead.billing_origin = BillingOrigin::User(Some(1));
        let messages = vec![
            Message::user("first"),
            Message::assistant_blocks(vec![ContentBlock::text("ok")]),
            lead,
            Message::assistant_blocks(vec![ContentBlock::text("ok")]),
            Message::user("again"),
        ];
        assert_eq!(locate(&messages, "again", 0), Some(Split { message: 4, block: 0 }));
        let earlier = locate(&messages, "again", 1).unwrap();
        assert_eq!(earlier, Split { message: 2, block: 1 });
        assert_eq!(locate(&messages, "again", 2), None);
        let (before, after) = halves(&messages, earlier);
        assert_eq!(before.len(), 3);
        assert_eq!(before[2].content.len(), 1);
        assert_eq!(after[0].content.len(), 1);
        assert!(matches!(after[0].billing_origin, BillingOrigin::User(Some(0))));
        assert_eq!(after.len(), 3);
    }

    #[test]
    fn the_summary_lands_on_its_side_of_the_kept_messages() {
        let before = vec![Message::user("first"), Message::assistant_blocks(vec![ContentBlock::text("ok")])];
        let after = vec![Message::user("again"), Message::assistant_blocks(vec![ContentBlock::text("done")])];
        let from = rebuilt(Direction::From, before.clone(), after.clone(), "SUMMARY");
        assert_eq!(from.len(), 3);
        assert_eq!(from[2].role, "user");
        assert_eq!(from[2].text(), "SUMMARY");
        let up_to = rebuilt(Direction::UpTo, before, after, "SUMMARY");
        assert_eq!(up_to.len(), 2);
        assert_eq!(up_to[0].content.len(), 2);
        assert!(matches!(&up_to[0].content[0], ContentBlock::Text { text, .. } if text == "SUMMARY"));
        assert!(matches!(up_to[0].billing_origin, BillingOrigin::User(Some(0))));
    }

    #[test]
    fn a_summary_with_kept_messages_carries_its_metadata() {
        let row = json!({"type": "user", "message": {}, "isVisibleInTranscriptOnly": true, "isCompactSummary": true, "uuid": "s"});
        let marked = with_summarize_metadata(row.clone(), true, 4, Some("ctx"), Direction::UpTo);
        assert_eq!(marked.get("isVisibleInTranscriptOnly"), None);
        assert_eq!(marked["summarizeMetadata"], json!({"messagesSummarized": 4, "userContext": "ctx", "direction": "up_to"}));
        let keys: Vec<&str> = marked.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["type", "message", "isCompactSummary", "summarizeMetadata", "uuid"]);
        assert_eq!(with_summarize_metadata(row.clone(), false, 4, None, Direction::From), row);
    }

    #[test]
    fn the_hint_points_at_the_summary() {
        let text = summary_section("<summary>did things</summary>", &["Bash".into()], std::path::Path::new("/t/s.jsonl"), &[]);
        assert!(text.starts_with(crate::compact::LEAD));
        assert!(text.contains("\nSummary:\ndid things\n\nIf you need specific details"));
        assert!(text.ends_with("read the full transcript at: /t/s.jsonl"));
        assert_eq!(hint_suffix(&text, "ctrl+o"), " (ctrl+o for the summary)");
        assert_eq!(hint_suffix("no transcript line", "ctrl+o"), "");
    }
}
