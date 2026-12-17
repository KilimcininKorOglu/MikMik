use std::path::Path;

use chrono::{DateTime, Utc};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::markdown::Theme;
use super::UiItem;

const KEPT_CALLS: [&str; 2] = [crate::tools::brief::NAME, "SendUserFile"];
const SPEAKING_CALL: &str = crate::tools::brief::NAME;

pub(super) fn hidden(items: &[UiItem]) -> Vec<bool> {
    let mut turn = 0usize;
    let mut turns = Vec::with_capacity(items.len());
    let mut speaking = std::collections::HashSet::new();
    for item in items {
        match item {
            UiItem::User(_) => turn += 1,
            UiItem::Tool { name, .. } if name == SPEAKING_CALL => {
                speaking.insert(turn);
            }
            _ => {}
        }
        turns.push(turn);
    }
    items
        .iter()
        .zip(turns)
        .map(|(item, turn)| match item {
            UiItem::Tool { name, .. } => !KEPT_CALLS.contains(&name.as_str()),
            // The streamed preview is not drawn in the view (`Y && !He`).
            UiItem::Assistant { streaming, .. } => *streaming || speaking.contains(&turn),
            UiItem::HookNote(_)
            | UiItem::PreToolNote { .. }
            | UiItem::HookOutcome { .. }
            | UiItem::PromptAttachment(_)
            | UiItem::GoalStatus(_)
            | UiItem::PermissionInterrupted { .. } => true,
            _ => false,
        })
        .collect()
}

fn stamp(clock: &super::timefmt::Clock, at: Option<DateTime<Utc>>) -> Option<String> {
    at.map(|at| clock.done(at, Utc::now())).filter(|text| !text.is_empty())
}

fn label_line(label: &'static str, color: ratatui::style::Color, time: Option<String>, theme: &Theme) -> Line<'static> {
    let mut spans = vec![Span::raw("  "), Span::styled(label, Style::default().fg(color))];
    if let Some(time) = time {
        spans.push(Span::styled(format!(" {time}"), theme.dim_style()));
    }
    Line::from(spans)
}

pub(super) fn you_lines(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    sent_at: Option<DateTime<Utc>>,
    clock: &super::timefmt::Clock,
    width: u16,
    theme: &Theme,
) {
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    lines.push(label_line("You", theme.tokens.brief_you, stamp(clock, sent_at), theme));
    let inner = (width as usize).saturating_sub(2).max(1);
    for paragraph in super::prompt_paragraphs(text) {
        for row in super::misc_panels::wrap_ansi(paragraph, inner, false) {
            lines.push(Line::from(vec![Span::raw("  "), Span::styled(row, Style::default().fg(theme.text))]));
        }
    }
}

fn shown_path(path: &str, cwd: &Path) -> String {
    if let Ok(relative) = Path::new(path).strip_prefix(cwd) {
        if !relative.as_os_str().is_empty() {
            return relative.display().to_string();
        }
    }
    if let Some(home) = crate::platform::home_dir() {
        if let Ok(rest) = Path::new(path).strip_prefix(&home) {
            if !rest.as_os_str().is_empty() {
                return format!("~/{}", rest.display());
            }
        }
    }
    path.to_string()
}

fn attachment_lines(lines: &mut Vec<Line<'static>>, attachments: &[Value], cwd: &Path, theme: &Theme) {
    if attachments.is_empty() {
        return;
    }
    lines.push(Line::from(""));
    for attachment in attachments {
        let image = attachment.get("isImage").and_then(Value::as_bool) == Some(true);
        let path = attachment.get("path").and_then(Value::as_str).unwrap_or_default();
        let validated = attachment.get("pathValidated").and_then(Value::as_bool) == Some(true);
        let link = validated.then(|| super::md_link::path_link(path)).flatten().unwrap_or_default();
        let mut spans = vec![
            Span::raw("  "),
            Span::styled(format!("\u{203a} {} ", if image { "[image]" } else { "[file]" }), theme.dim_style()),
            Span::styled(shown_path(path, cwd), link),
        ];
        if let Some(size) = attachment.get("size").and_then(Value::as_u64) {
            spans.push(Span::styled(format!(" ({})", crate::tools::persist::format_size(size as usize)), theme.dim_style()));
        }
        lines.push(Line::from(spans));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reply_lines(
    lines: &mut Vec<Line<'static>>,
    markdown: Vec<(Line<'static>, bool)>,
    result: &Value,
    brief: bool,
    clock: &super::timefmt::Clock,
    cwd: &Path,
    width: u16,
    theme: &Theme,
) {
    let attachments = result.get("attachments").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    if markdown.is_empty() && attachments.is_empty() {
        return;
    }
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    if brief {
        let sent_at = result
            .get("sentAt")
            .and_then(Value::as_str)
            .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
            .map(|stamp| stamp.with_timezone(&Utc));
        lines.push(label_line("Claude", theme.tokens.brief_claude, stamp(clock, sent_at), theme));
    }
    for (index, (line, _)) in markdown.into_iter().enumerate() {
        let lead = if index == 0 && !brief {
            vec![Span::styled("\u{23fa}", Style::default().fg(theme.text)), Span::raw(" ")]
        } else {
            vec![Span::raw("  ")]
        };
        if line.spans.iter().all(|span| span.content.trim().is_empty()) && index > 0 {
            lines.push(Line::from(""));
            continue;
        }
        lines.extend(super::wrap_reply_line(line.spans, lead, width as usize));
    }
    attachment_lines(lines, attachments, cwd, theme);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str) -> UiItem {
        UiItem::Tool {
            id: name.into(),
            name: name.into(),
            input: json!({}),
            result: None,
            result_json: None,
            is_error: false,
            rejected: false,
            summary: None,
            subagent: String::new(),
            done: true,
            expanded: false,
            blink_at: std::time::Instant::now(),
            running_at: None,
            post_hooks: 0,
            ran: None,
            denial: None,
        }
    }

    fn reply(text: &str) -> UiItem {
        UiItem::Assistant { text: text.into(), thinking: String::new(), streaming: false, header: String::new(), restored: false }
    }

    fn text_of(line: &Line) -> String {
        line.spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn the_brief_view_keeps_prompts_messages_and_silent_turns_replies_under_labels() {
        let items = vec![
            UiItem::Banner,
            UiItem::User("fix the build".into()),
            reply("Looking at it."),
            tool("Bash"),
            UiItem::HookNote("hook said".into()),
            tool("SendUserMessage"),
            UiItem::User("thanks".into()),
            reply("You're welcome."),
            UiItem::System("Turned on brief-only mode".into()),
        ];
        assert_eq!(hidden(&items), [false, false, true, true, true, false, false, false, false]);

        let theme = Theme::for_name("dark");
        let clock = super::super::timefmt::Clock::new(Some("24-hour"), Some("UTC"));
        let mut lines = Vec::new();
        you_lines(&mut lines, "fix the build", Some(Utc::now()), &clock, 40, &theme);
        assert_eq!(lines[0].spans[1].content, "You");
        assert_eq!(lines[0].spans[1].style.fg, Some(theme.tokens.brief_you));
        assert!(text_of(&lines[0]).starts_with("  You "));
        assert_eq!(lines[0].spans[2].style, theme.dim_style());
        assert_eq!(text_of(&lines[1]), "  fix the build");

        let markdown = vec![(Line::from("Fixed."), true)];
        let result = json!({"message": "Fixed.", "sentAt": "2026-01-02T09:05:00.000Z", "attachments": [{"path": "/elsewhere/log.txt", "size": 2048, "isImage": false}]});
        let mut lines = Vec::new();
        reply_lines(&mut lines, markdown.clone(), &result, true, &clock, Path::new("/work"), 40, &theme);
        assert_eq!(lines[0].spans[1].content, "Claude");
        assert_eq!(lines[0].spans[1].style.fg, Some(theme.tokens.brief_claude));
        assert!(text_of(&lines[0]).ends_with(", Jan 2 at 9:05"), "{}", text_of(&lines[0]));
        assert_eq!(text_of(&lines[1]), "  Fixed.");
        assert_eq!(text_of(&lines[3]), "  \u{203a} [file] /elsewhere/log.txt (2KB)");
        let mut plain = Vec::new();
        reply_lines(&mut plain, markdown, &json!({"message": "Fixed."}), false, &clock, Path::new("/work"), 40, &theme);
        assert_eq!(text_of(&plain[0]), "\u{23fa} Fixed.");
    }
}
