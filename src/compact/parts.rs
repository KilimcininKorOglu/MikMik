use serde_json::Value;

use crate::api::{ContentBlock, Message, MessagesRequest, StreamEvent, Usage};
use crate::tools::Runtime;

const GATE: &str = "tengu_curried_trinket";

pub const MIN_CONTEXT_TOKENS: u64 = 100_000;

const MAX_LIST_BYTES: u64 = 15_000;

const UNCACHED_SHARE: f64 = 0.1;

const STRAY_LIMIT: usize = 400;

const SCOPE: &str = "Keep this part to at most 800 words, and shorter where there is less to keep; text that must be kept verbatim does not count toward that.";

const PARTS: [(&[u32], &str, &str); 3] = [
    (&[1, 2, 7, 8, 9], "sections 1, 2, 7, 8 and 9", SCOPE),
    (&[3, 4, 5], "sections 3, 4 and 5", SCOPE),
    (&[6], "section 6", "List every user message, and add no commentary."),
];

fn mode() -> Option<String> {
    if let Ok(value) = crate::runtime_env::var("CLAUDE_CODE_CURRIED_TRINKET") {
        return Some(value);
    }
    let read = crate::config::growthbook_read(GATE, Default::default());
    (read.source == crate::config::growthbook_store::Source::Payload)
        .then_some(read.value)
        .flatten()
        .and_then(|value| value.as_str().map(str::to_string))
}

pub fn wanted(subagent: bool, kept_reply: bool) -> bool {
    match mode().as_deref() {
        Some("parts_all") => true,
        Some("parts_main") => !subagent,
        Some("parts") => !subagent && kept_reply,
        _ => false,
    }
}

pub fn part_suffix(index: usize) -> String {
    let (_, named, scope) = PARTS[index];
    format!(
        "\n\nFor this reply only: the summary is written in three parts at the same time, and this reply is one part. Write only {named}, with the numbers and names given above, inside <summary></summary> tags. The parts are then joined in order into one summary, so the reader will see every section. Sections 1, 2, 7, 8 and 9 are one part, sections 3, 4 and 5 are one part, and section 6 is one part. State each fact once, in the section where it belongs, and leave to the other parts what belongs in theirs. {scope} Everything else in the instructions above still holds. This paragraph is about how to write this summary. The user did not write it."
    )
}

fn tag_span<'a>(text: &'a str, tag: &str) -> Option<(usize, usize, &'a str)> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)?;
    let inner = start + open.len();
    let end = inner + text[inner..].find(&close)?;
    Some((start, end + close.len(), &text[inner..end]))
}

pub(super) fn without_analysis(text: &str) -> String {
    match tag_span(text, "analysis") {
        None => {
            let trimmed = text.trim();
            match text.find("<summary>") {
                Some(at) if trimmed.starts_with("<analysis>") && trimmed.ends_with("</summary>") && !text.contains("</analysis>") => text[at..].to_string(),
                _ => text.to_string(),
            }
        }
        Some((start, end, _)) => {
            if text[..start].contains("<summary>") {
                text.to_string()
            } else {
                format!("{}{}", &text[..start], &text[end..])
            }
        }
    }
}

pub fn opens_with_summary(text: &str) -> bool {
    let body = without_analysis(text);
    tag_span(&body, "summary").is_some_and(|(start, _, content)| !content.trim().is_empty() && body[..start].trim().is_empty())
}

fn headings(text: &str) -> Vec<(u32, usize)> {
    static HEADING: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?im)^[#* \t]*(?:1\.[* \t]*Primary Request|2\.[* \t]*Key Technical|3\.[* \t]*Files and Code|4\.[* \t]*Errors and fix|5\.[* \t]*Problem Solving|6\.[* \t]*All user messages|7\.[* \t]*Pending Tasks|8\.[* \t]*Current Work|9\.[* \t]*Optional Next)")
            .expect("valid heading pattern")
    });
    HEADING
        .find_iter(text)
        .filter_map(|found| {
            let digit = found.as_str().chars().find(char::is_ascii_digit)?;
            Some((digit.to_digit(10)?, found.start()))
        })
        .collect()
}

pub fn merge(replies: &[String]) -> Option<String> {
    let mut leading = Vec::new();
    let mut trailing_sections = String::new();
    let mut after = Vec::new();
    for (index, reply) in replies.iter().enumerate() {
        if !opens_with_summary(reply) {
            return None;
        }
        let body = without_analysis(reply);
        let close = body.rfind("</summary>")?;
        let open = body.find("<summary>")? + "<summary>".len();
        let inner = body.get(open..close)?;
        let found = headings(inner);
        let wanted: &[u32] = PARTS.get(index).map(|(sections, _, _)| *sections).unwrap_or(&[]);
        let late = found.iter().find(|(section, _)| *section > 6).map_or(inner.len(), |(_, at)| *at);
        let stray = found.iter().find(|(section, _)| !wanted.contains(section));
        let stray_text = &inner[stray.map_or(late, |(_, at)| *at).min(late)..late];
        let out_of_order = found.iter().enumerate().any(|(at, (section, _))| *section <= at.checked_sub(1).map_or(0, |prev| found[prev].0));
        let stray_refused = stray.is_some()
            && (index > 0
                || stray_text.encode_utf16().count() > STRAY_LIMIT
                || stray_text.contains('"')
                || stray_text.contains('\u{201c}')
                || stray_text.starts_with([' ', '\t'])
                || out_of_order);
        let missing = wanted.iter().any(|section| *section != 7 && *section != 9 && !found.iter().any(|(seen, _)| seen == section));
        if stray_refused || missing {
            return None;
        }
        let head_end = stray.map_or(late, |(_, at)| *at).min(late);
        leading.push(inner[..head_end].trim().to_string());
        trailing_sections.push_str(inner[late..].trim());
        after.push(body[close + "</summary>".len()..].trim().to_string());
    }
    leading.push(trailing_sections);
    let joined = format!("<summary>\n{}\n</summary>", leading.join("\n\n").trim());
    let mut out = vec![joined];
    out.extend(after.into_iter().filter(|text| !text.is_empty()));
    Some(out.join("\n\n"))
}

fn prompt_bytes(text: &str) -> u64 {
    let head: String = text.chars().take(20_000).collect();
    let trimmed = head.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let units: Vec<u16> = trimmed.encode_utf16().take(1_000).collect();
    100 + String::from_utf16_lossy(&units).len() as u64
}

pub fn list_bytes(messages: &[Message]) -> u64 {
    messages
        .iter()
        .filter(|message| message.role == "user")
        .filter(|message| !message.content.iter().any(|block| matches!(block, ContentBlock::ToolResult { .. })))
        .filter_map(|message| {
            message.content.iter().rev().find_map(|block| match block {
                ContentBlock::Text { text, .. } if !text.starts_with("<system-reminder>") => Some(text.as_str()),
                _ => None,
            })
        })
        .map(prompt_bytes)
        .sum()
}

fn gave_way(reason: &str) {
    crate::skills::debug_log_line(&format!("compact_summary_in_parts: {reason}"));
}

struct PartReply {
    text: String,
    stop_reason: Option<String>,
    model: Option<String>,
    usage: Usage,
    failed: bool,
}

async fn send_part(rt: &Runtime, request: &MessagesRequest, mut on_start: impl FnMut(&Usage)) -> PartReply {
    let mut reply = PartReply { text: String::new(), stop_reason: None, model: None, usage: Usage::default(), failed: false };
    let result = rt
        .api
        .stream(request, None, |_, _| Ok(()), |event| match event {
            StreamEvent::MessageStart { usage, model, .. } => {
                on_start(&usage);
                reply.usage.input_tokens += usage.input_tokens;
                reply.usage.cache_creation_input_tokens += usage.cache_creation_input_tokens;
                reply.usage.cache_read_input_tokens += usage.cache_read_input_tokens;
                reply.model = Some(model);
            }
            StreamEvent::TextDelta { text, .. } => reply.text.push_str(&text),
            StreamEvent::MessageDelta { usage, stop_reason, .. } => {
                reply.usage.output_tokens += usage.output_tokens;
                reply.stop_reason = stop_reason;
            }
            StreamEvent::Error(_) => reply.failed = true,
            _ => {}
        })
        .await;
    reply.failed |= result.is_err();
    reply
}

impl PartReply {
    fn whole(&self) -> bool {
        !self.failed && self.stop_reason.as_deref() == Some("end_turn")
    }
}

pub async fn summarize(rt: &Runtime, requests: [MessagesRequest; 3], list_bytes: u64) -> Option<(String, f64)> {
    if list_bytes > MAX_LIST_BYTES {
        gave_way("many_user_messages");
        return None;
    }
    let [first_request, second_request, third_request] = requests;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<Usage>();
    let mut started_tx = Some(started_tx);
    let first = send_part(rt, &first_request, move |usage| {
        if let Some(tx) = started_tx.take() {
            let _ = tx.send(usage.clone());
        }
    });
    tokio::pin!(first);
    let mut first_done = None;
    let start = tokio::select! {
        usage = started_rx => usage.ok(),
        done = &mut first => {
            first_done = Some(done);
            None
        }
    };
    if let Some(usage) = &start {
        let cached = (usage.cache_read_input_tokens + usage.cache_creation_input_tokens) as f64;
        if usage.input_tokens as f64 > UNCACHED_SHARE * cached {
            gave_way("prompt_not_cached");
            return None;
        }
    } else {
        let done = match first_done.take() {
            Some(done) => done,
            None => (&mut first).await,
        };
        if !done.whole() {
            gave_way("first_part_failed");
            return None;
        }
        first_done = Some(done);
    }
    let (first, second, third) = match first_done {
        Some(done) => {
            let (second, third) = tokio::join!(send_part(rt, &second_request, |_| {}), send_part(rt, &third_request, |_| {}));
            (done, second, third)
        }
        None => tokio::join!(first, send_part(rt, &second_request, |_| {}), send_part(rt, &third_request, |_| {})),
    };
    let replies = [first, second, third];
    let mut cost = 0.0;
    for (reply, request) in replies.iter().zip([&first_request, &second_request, &third_request]) {
        if reply.usage.input_tokens + reply.usage.output_tokens > 0 {
            cost += rt.add_aux_usage(&reply.usage, reply.model.as_deref().unwrap_or(&request.model));
        }
    }
    if !replies.iter().all(PartReply::whole) {
        gave_way("part_failed");
        return None;
    }
    let models: std::collections::HashSet<Option<&str>> = replies.iter().map(|reply| reply.model.as_deref()).collect();
    if models.len() > 1 {
        gave_way("models_differ");
        return None;
    }
    let texts: Vec<String> = replies.iter().map(|reply| reply.text.trim().to_string()).collect();
    let Some(merged) = merge(&texts) else {
        gave_way("parts_not_as_asked");
        return None;
    };
    Some((merged, cost))
}

#[allow(dead_code)]
fn usage_value(usage: &Usage) -> Value {
    serde_json::json!({
        "input_tokens": usage.input_tokens,
        "cache_creation_input_tokens": usage.cache_creation_input_tokens,
        "cache_read_input_tokens": usage.cache_read_input_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(body: &str) -> String {
        format!("<summary>\n{body}\n</summary>")
    }

    #[test]
    fn three_parts_join_in_section_order() {
        let replies = [
            part("1. Primary Request and Intent:\n   a\n\n2. Key Technical Concepts:\n   b\n\n7. Pending Tasks:\n   g\n\n8. Current Work:\n   h\n\n9. Optional Next Step:\n   i"),
            part("3. Files and Code Sections:\n   c\n\n4. Errors and fixes:\n   d\n\n5. Problem Solving:\n   e"),
            part("6. All user messages:\n   - f"),
        ]
        .map(String::from);
        let merged = merge(&replies).unwrap();
        let order: Vec<u32> = headings(&merged).into_iter().map(|(section, _)| section).collect();
        assert_eq!(order, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert!(merged.starts_with("<summary>\n1. Primary Request"));
        assert!(merged.ends_with("i\n</summary>"));
    }

    #[test]
    fn a_later_part_with_a_stray_section_is_refused() {
        let replies = [
            part("1. Primary Request and Intent:\n a\n2. Key Technical Concepts:\n b"),
            part("3. Files and Code Sections:\n c\n4. Errors and fixes:\n d\n5. Problem Solving:\n e\n6. All user messages:\n f"),
            part("6. All user messages:\n f"),
        ]
        .map(String::from);
        assert_eq!(merge(&replies), None);
    }

    #[test]
    fn a_missing_required_section_is_refused() {
        let replies = [part("1. Primary Request and Intent:\n a"), part("3. Files and Code:\n c"), part("6. All user messages:\n f")].map(String::from);
        assert_eq!(merge(&replies), None);
    }

    #[test]
    fn the_summary_must_open_the_reply() {
        assert!(opens_with_summary("<analysis>x</analysis>\n<summary>s</summary>"));
        assert!(!opens_with_summary("preamble <summary>s</summary>"));
        assert!(!opens_with_summary("<summary>  </summary>"));
    }

    #[test]
    fn each_part_names_its_sections() {
        assert!(part_suffix(1).contains("Write only sections 3, 4 and 5, with the numbers"));
        assert!(part_suffix(2).contains("List every user message, and add no commentary. Everything else in the instructions above still holds."));
    }
}
