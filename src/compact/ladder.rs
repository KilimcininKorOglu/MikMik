use super::{group_starts, message_tokens, rounds_for_gap, LEAD};
use crate::api::{ContentBlock, Message};
use serde_json::{json, Value};

pub const HEAD_PLACEHOLDER: &str = "[earlier conversation truncated for compaction retry]";

pub const MAX_HEAD_CUTS: usize = 3;

fn kept_attachment(text: &str) -> bool {
    text.starts_with("<system-reminder>\nToday's date is ")
        || text.starts_with("<system-reminder>\nAs you answer the user's questions, you can use the following context:")
}

fn is_summary(message: &Message) -> bool {
    message.role == "user"
        && message.content.iter().any(|block| matches!(block, ContentBlock::Text { text, .. } if super::summary_start(text).starts_with(LEAD)))
}

fn is_kept_attachments(message: &Message) -> bool {
    message.role == "user"
        && !message.content.is_empty()
        && message.content.iter().all(|block| matches!(block, ContentBlock::Text { text, .. } if kept_attachment(text)))
}

fn is_kept(message: &Message) -> bool {
    is_summary(message) || is_kept_attachments(message)
}

fn is_placeholder(message: &Message) -> bool {
    message.role == "user"
        && matches!(message.content.as_slice(), [ContentBlock::Text { text, .. }] if text == HEAD_PLACEHOLDER)
}

fn has_tool_result(message: &Message) -> bool {
    message.content.iter().any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

fn stripped_value(value: &Value) -> Option<Value> {
    match value.get("type").and_then(Value::as_str) {
        Some("image") => Some(json!({ "type": "text", "text": "[image]" })),
        Some("document") => Some(json!({ "type": "text", "text": "[document]" })),
        _ => None,
    }
}

pub(super) fn strip_media(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .map(|message| {
            if message.role != "user" {
                return message.clone();
            }
            let mut message = message.clone();
            for block in &mut message.content {
                match block {
                    ContentBlock::Image { .. } => *block = ContentBlock::text("[image]"),
                    ContentBlock::Document { .. } => *block = ContentBlock::text("[document]"),
                    ContentBlock::ToolResult { content: Value::Array(items), .. } => {
                        for item in items.iter_mut() {
                            if let Some(text) = stripped_value(item) {
                                *item = text;
                            }
                        }
                    }
                    _ => {}
                }
            }
            message
        })
        .collect()
}

pub(super) fn has_media(messages: &[Message]) -> bool {
    messages.iter().filter(|message| message.role == "user").any(|message| {
        message.content.iter().any(|block| match block {
            ContentBlock::Image { .. } | ContentBlock::Document { .. } => true,
            ContentBlock::ToolResult { content: Value::Array(items), .. } => items.iter().any(|item| stripped_value(item).is_some()),
            _ => false,
        })
    })
}

fn tokens(message: &Message, strip: bool) -> u64 {
    if strip && has_media(std::slice::from_ref(message)) {
        message_tokens(&strip_media(std::slice::from_ref(message))[0])
    } else {
        message_tokens(message)
    }
}

pub(super) fn substantive(messages: &[Message]) -> bool {
    if messages.iter().any(|message| message.role == "assistant" && message.content.iter().any(super::visible)) {
        return true;
    }
    let person: u64 = messages
        .iter()
        .filter(|message| message.role == "user" && !is_placeholder(message))
        .map(|message| {
            message
                .content
                .iter()
                .filter(|block| !matches!(block, ContentBlock::Text { text, .. } if text.starts_with("<system-reminder>")))
                .map(|block| {
                    message_tokens(&Message { content: vec![block.clone()], ..message.clone() })
                })
                .sum::<u64>()
        })
        .sum();
    person >= 1000
}

fn answered_end(messages: &[Message]) -> usize {
    let assistant = messages.iter().rposition(|message| message.role == "assistant");
    let result = messages.iter().rposition(|message| message.role == "user" && has_tool_result(message));
    1 + assistant.into_iter().chain(result).map(|index| index as isize).max().unwrap_or(-1) as usize
}

pub(super) fn keep_from(messages: &[Message]) -> usize {
    let from = answered_end(messages);
    (from..messages.len())
        .rev()
        .find(|&index| {
            let message = &messages[index];
            message.role == "user"
                && !has_tool_result(message)
                && !is_placeholder(message)
                && message.content.iter().any(|block| matches!(block, ContentBlock::Text { text, .. } if !text.starts_with("<system-reminder>")))
        })
        .unwrap_or(messages.len())
}

fn cut_head(messages: &[Message], gap: Option<u64>, strip: bool) -> Option<(usize, Vec<Message>)> {
    let offset = usize::from(messages.first().is_some_and(is_placeholder));
    let rest = &messages[offset..];
    let starts = group_starts(rest);
    if starts.len() < 2 {
        return None;
    }
    let mut dropped = match gap {
        Some(gap) => {
            let (mut sum, mut count) = (0u64, 0usize);
            for group in 0..starts.len() {
                let end = starts.get(group + 1).copied().unwrap_or(rest.len());
                sum += rest[starts[group]..end].iter().map(|message| tokens(message, strip)).sum::<u64>();
                count += 1;
                if sum >= gap {
                    break;
                }
            }
            count
        }
        None => 1.max(starts.len() * 20 / 100),
    };
    dropped = dropped.min(starts.len() - 1);
    if dropped < 1 {
        return None;
    }
    let cut = offset + starts[dropped];
    let mut note = Message::user(HEAD_PLACEHOLDER);
    note.billing_origin = crate::api::BillingOrigin::Meta;
    let mut out = vec![note];
    out.extend(messages[cut..].iter().cloned());
    Some((cut, out))
}

fn kept_head(dropped: &[Message]) -> Vec<Message> {
    let mut blocks = Vec::new();
    let mut kept = Vec::new();
    for message in dropped {
        if is_summary(message) {
            let mut summary = message.clone();
            summary.content.retain(|block| !matches!(block, ContentBlock::Text { text, .. }
                if text.starts_with("<system-reminder>\nAttribution for git commits")));
            if let Some(index) = summary.content.iter().position(|block| matches!(block, ContentBlock::Text { text, .. } if super::summary_start(text).starts_with(LEAD))) {
                summary.billing_origin = crate::api::BillingOrigin::User(Some(index));
                if let Some(ContentBlock::Text { text, .. }) = summary.content[..index].last_mut() {
                    if text.starts_with(super::INSTRUCTIONS_OPENING) && !text.ends_with('\n') {
                        text.push('\n');
                    }
                }
            }
            kept.push(summary);
        } else if is_kept_attachments(message) || (message.role == "system" && kept.last().is_some_and(is_summary)
            && matches!(message.content.as_slice(), [ContentBlock::Text { text, .. }] if text.starts_with("Today's date is "))) {
            kept.push(message.clone());
        } else if message.role == "user" {
            for block in &message.content {
                if matches!(block, ContentBlock::Text { text, .. } if kept_attachment(text)) {
                    blocks.push(block.clone());
                }
            }
        }
    }
    if !blocks.is_empty() {
        let mut message = Message::user(String::new());
        message.content = blocks;
        message.billing_origin = crate::api::BillingOrigin::Meta;
        kept.insert(0, message);
    }
    kept
}

pub(super) fn next_head(summarize: &[Message], keep: &[Message], cuts: usize, gap: Option<u64>, strip: bool) -> Option<Vec<Message>> {
    if cuts >= MAX_HEAD_CUTS {
        return None;
    }
    let with_keep = |messages: Vec<Message>| {
        let mut both = messages.clone();
        both.extend(keep.iter().cloned());
        substantive(&both).then_some(messages)
    };
    // The rounds are chosen among the messages that are no summary.
    let plain: Vec<Message> = summarize.iter().filter(|message| !is_kept(message)).cloned().collect();
    let first = cut_head(&plain, gap, strip).and_then(|(cut_plain, cut)| {
        // `cut_plain` indexes `plain`; map it back to `summarize`.
        let mut seen = 0usize;
        let at = summarize.iter().position(|message| {
            if is_kept(message) {
                return false;
            }
            seen += 1;
            seen > cut_plain
        })?;
        let dropped = &summarize[..at];
        let dropped_plain: Vec<Message> = dropped.iter().filter(|message| !is_kept(message)).cloned().collect();
        if dropped_plain.iter().map(|message| message_tokens(message)).sum::<u64>() == 0 {
            return None;
        }
        let mut out = if gap.is_some() { kept_head(dropped) } else { Vec::new() };
        let note = out.iter().rposition(is_summary).map_or(out.len(), |index| index + 1);
        out.insert(note, cut[0].clone());
        out.extend(summarize[at..].iter().cloned());
        Some(out)
    });
    first
        .and_then(&with_keep)
        .or_else(|| cut_head(summarize, gap, strip).map(|(_, out)| out).and_then(with_keep))
}

pub(super) fn step_after_refusal(sizes: &[u64], summarized: usize, gap: Option<u64>, via_credits: bool) -> usize {
    let tenth = if via_credits || gap.is_none() { sizes[..summarized.min(sizes.len())].iter().sum::<u64>().div_ceil(10) } else { 0 };
    if tenth > gap.unwrap_or(0) {
        return rounds_for_gap(sizes, summarized, tenth);
    }
    match gap {
        None => 1,
        Some(gap) => rounds_for_gap(sizes, summarized, gap),
    }
}

pub(super) fn seeded_rounds(sizes: &[u64], gap: u64, actual: u64, system: u64, prompt: u64) -> Option<usize> {
    let count = sizes.len();
    if count <= 3 {
        return None;
    }
    let total: u64 = sizes.iter().sum();
    let ratio = if total > 0 { ((actual as f64 - system as f64) / total as f64).max(1.0) } else { 1.0 };
    let to_go = gap as f64 / ratio + prompt as f64 - sizes[count - 1] as f64;
    if to_go <= 0.0 {
        return None;
    }
    let step = {
        let (mut sum, mut taken) = (0f64, 0usize);
        for index in (0..count - 1).rev() {
            sum += sizes[index] as f64;
            taken += 1;
            if sum >= to_go {
                break;
            }
        }
        if taken + 1 >= count - 1 { ((count - 1) / 2).max(1) } else { taken }
    };
    Some(1 + step)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Message {
        Message::user(text)
    }

    fn assistant(text: &str) -> Message {
        let mut message = Message::user(String::new());
        message.role = "assistant".into();
        message.content = vec![ContentBlock::text(text)];
        message
    }

    fn call(id: &str) -> Message {
        let mut message = assistant("");
        message.content = vec![ContentBlock::ToolUse { id: id.into(), name: "Bash".into(), input: json!({}) }];
        message
    }

    fn result(id: &str) -> Message {
        let mut message = user("");
        message.content = vec![ContentBlock::ToolResult { tool_use_id: id.into(), content: json!("ok"), is_error: None }];
        message
    }

    #[test]
    fn a_zero_gap_step_is_half_the_summarized_rounds_when_every_round_must_go() {
        assert_eq!(step_after_refusal(&[10, 10, 10, 10], 4, Some(100_000), false), 2);
        assert_eq!(step_after_refusal(&[10, 10], 2, Some(100_000), false), 1);
    }

    #[test]
    fn an_unnamed_gap_takes_one_round_unless_a_tenth_is_more() {
        assert_eq!(step_after_refusal(&[10, 10, 10, 10], 4, None, false), 2.min(rounds_for_gap(&[10, 10, 10, 10], 4, 4)));
        assert_eq!(step_after_refusal(&[1000, 10, 10, 10], 4, None, false), rounds_for_gap(&[1000, 10, 10, 10], 4, 258));
    }

    #[test]
    fn seeding_needs_more_than_three_rounds_and_a_positive_overshoot() {
        assert_eq!(seeded_rounds(&[10, 10, 10], 10_000, 210_000, 0, 0), None);
        assert_eq!(seeded_rounds(&[10, 10, 10, 10, 10], 1, 100, 0, 0), None);
        assert_eq!(seeded_rounds(&[10, 10, 10, 10, 10], 10_000, 210_000, 0, 1200), Some(3));
    }

    #[test]
    fn the_head_cut_leaves_the_note_and_the_newest_rounds() {
        let messages = vec![user("run"), call("1"), result("1"), call("2"), result("2"), call("3"), result("3")];
        let (cut, out) = cut_head(&messages, Some(1), false).unwrap();
        assert_eq!(cut, 1);
        assert!(is_placeholder(&out[0]));
        assert_eq!(out.len(), 1 + messages.len() - 1);
        assert!(cut_head(&[call("1"), result("1")], Some(1), false).is_none());
        assert!(cut_head(&out, None, false).is_some());
    }

    #[test]
    fn a_retry_preserves_the_summary_instructions_and_date_but_not_attribution() {
        let memory = format!("{} policy\n</system-reminder>", super::super::INSTRUCTIONS_OPENING);
        let mut summary = Message::user_blocks(vec![
            ContentBlock::text(memory.clone()),
            ContentBlock::text("<system-reminder>\nAttribution for git commits and PRs\n</system-reminder>\n"),
            ContentBlock::text(LEAD),
        ]);
        summary.billing_origin = crate::api::BillingOrigin::User(Some(2));
        let messages = [summary, Message::system("Today's date is 2026-12-13."), call("1"), result("1")];
        let out = next_head(&messages, &[], 0, Some(5000), false).unwrap();
        assert!(matches!(out[0].content.as_slice(), [ContentBlock::Text { text, .. }, ContentBlock::Text { text: lead, .. }]
            if text == &format!("{memory}\n") && lead == LEAD));
        assert!(matches!(out[0].billing_origin, crate::api::BillingOrigin::User(Some(1))));
        assert!(is_placeholder(&out[1]));
        assert_eq!(out[2].role, "system");
        assert!(has_tool_result(&out[4]));
    }

    #[test]
    fn three_cuts_are_the_most() {
        let messages = vec![user("run"), call("1"), result("1"), call("2"), result("2"), call("3"), result("3"), call("4"), result("4")];
        assert!(next_head(&messages, &[], MAX_HEAD_CUTS, Some(1), false).is_none());
        assert!(next_head(&messages, &[], 0, Some(1), false).is_some());
    }

    #[test]
    fn stripping_media_changes_only_the_media() {
        let mut message = user("see");
        message.content.push(ContentBlock::Image { source: json!({}), fields: Default::default() });
        assert!(has_media(std::slice::from_ref(&message)));
        let stripped = strip_media(std::slice::from_ref(&message));
        assert!(!has_media(&stripped));
        assert!(matches!(&stripped[0].content[1], ContentBlock::Text { text, .. } if text == "[image]"));
    }
}
