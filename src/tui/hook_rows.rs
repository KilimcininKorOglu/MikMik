use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::markdown::Theme;

const MISSING_PROGRAM: &str = "Exit 127, likely a missing program: The check may not have run. See /hooks.";
const VERBOSE_CAP: usize = 10_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HookRow {
    pub headline: String,
    pub warning: bool,
    pub reason: String,
    pub full_reason: String,
    pub under_tool: bool,
}

fn capped(text: &str, cap: usize) -> String {
    let count = text.encode_utf16().count();
    if count <= cap {
        return text.to_string();
    }
    let mut used = 0;
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        if used + ch.len_utf16() > cap {
            break;
        }
        used += ch.len_utf16();
        end = index + ch.len_utf8();
    }
    format!("{}\u{2026} [+{} chars]", &text[..end], count - used)
}

pub(crate) fn reason(stderr: &str, stdout: &str, verbose: bool) -> String {
    static PLACE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"^(?:\S+|(?:/|[A-Za-z]:\\).*):\d+$|^Traceback \(most recent call last\):$|^File ".*", line \d+$"#).expect("static regex")
    });
    static ERROR_LINE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^[\w.]*(?:Error|Exception)(?: \[\w+\])?(?::|\s*$)").expect("static regex"));
    let output = if !stderr.trim().is_empty() {
        stderr
    } else if !stdout.trim().is_empty() {
        stdout
    } else {
        return String::new();
    };
    let output = output.split("\n\nExpected schema:").next().unwrap_or_default().trim();
    if verbose {
        return capped(output, VERBOSE_CAP);
    }
    let first = output.split('\n').next().unwrap_or_default().trim();
    let tail = first[first.rfind(": ").map_or(0, |at| at + 1)..].trim();
    let shown = match PLACE.is_match(tail).then(|| output.split('\n').rev().find(|line| ERROR_LINE.is_match(line))).flatten() {
        Some(line) => format!("{}{}", first.strip_suffix(tail).unwrap_or(first), line.trim()),
        None => first.to_string(),
    };
    if shown.encode_utf16().count() > 200 {
        let cut: String = String::from_utf16_lossy(&shown.encode_utf16().take(200).collect::<Vec<_>>());
        format!("{cut}\u{2026}")
    } else {
        shown
    }
}

pub(crate) fn outcome(attachment: &Value) -> Option<HookRow> {
    let field = |key: &str| attachment.get(key).and_then(Value::as_str).unwrap_or_default();
    let hook = field("hookName");
    let event = field("hookEvent");
    let pre_tool = event == "PreToolUse";
    let row = |headline: String, warning: bool, reason: String, full_reason: String, under_tool: bool| HookRow { headline, warning, reason, full_reason, under_tool };
    match field("type") {
        "hook_blocking_error" if !matches!(event, "Stop" | "SubagentStop") => {
            let reason = attachment.pointer("/blockingError/blockingError").and_then(Value::as_str).unwrap_or_default().trim().to_string();
            Some(row(format!("{hook} hook reported a problem"), false, reason.clone(), reason, false))
        }
        "hook_non_blocking_error" if event != "Stop" => {
            let missing = pre_tool && attachment.get("exitCode").and_then(Value::as_i64) == Some(127);
            let with_note = |text: String| if missing { format!("{text} {MISSING_PROGRAM}").trim().to_string() } else { text };
            Some(row(
                format!("{hook} hook failed"),
                false,
                with_note(reason(field("stderr"), field("stdout"), false)),
                with_note(reason(field("stderr"), field("stdout"), true)),
                pre_tool,
            ))
        }
        "hook_cancelled" if event == "UserPromptSubmit" && attachment.get("timedOut").and_then(Value::as_bool) == Some(true) => {
            let after = attachment.get("timeoutMs").and_then(Value::as_u64).filter(|ms| *ms > 0).map(|ms| {
                if ms < 1000 { format!("{ms}ms") } else { super::bash_footer::duration_text(ms, true) }
            });
            let command = field("command");
            let headline = format!(
                "{hook} hook{} timed out{}",
                if command.is_empty() { String::new() } else { format!(" [{command}]") },
                after.map(|after| format!(" after {after}")).unwrap_or_default()
            );
            let reason = "Its output was discarded. Raise the hook's \"timeout\" to allow more time.".to_string();
            Some(row(headline, false, reason.clone(), reason, false))
        }
        "hook_error_during_execution" if event != "Stop" => Some(row(
            format!("{hook} hook failed"),
            false,
            reason(field("content"), "", false),
            reason(field("content"), "", true),
            pre_tool,
        )),
        "hook_stopped_continuation" if !matches!(event, "Stop" | "SubagentStop") => {
            let message = field("message").trim().to_string();
            Some(row(format!("{hook} hook stopped MikMik"), true, message.clone(), message, pre_tool))
        }
        "hook_deferred_tool" => {
            let reason = "Resume with -p --resume to continue.".to_string();
            Some(row(format!("{hook} hook deferred {}", field("toolName")), true, reason.clone(), reason, pre_tool))
        }
        _ => None,
    }
}

fn shown_reason(reason: &str) -> &str {
    reason.strip_prefix("Failed with non-blocking status code: ").unwrap_or(reason)
}

pub(crate) fn lines(row: &HookRow, width: u16, verbose: bool, theme: &Theme) -> Vec<Line<'static>> {
    let colour = if row.warning { theme.warning } else { theme.error };
    let dim = theme.dim_style();
    let reason = shown_reason(if verbose { &row.full_reason } else { &row.reason });
    let indent = if row.under_tool { 5 } else { 2 };
    let room = (width as usize).saturating_sub(indent).max(1);
    let headline_style = if row.under_tool {
        Style::default().fg(colour)
    } else if row.warning {
        dim.add_modifier(Modifier::ITALIC)
    } else {
        Style::default().fg(colour).add_modifier(Modifier::ITALIC)
    };
    let mut out = Vec::new();
    if !row.under_tool {
        out.push(Line::from(""));
    }
    let rows = super::misc_panels::wrap_ansi(&row.headline, room, false)
        .into_iter()
        .map(|text| (text, headline_style))
        .chain(reason.split('\n').flat_map(|line| super::misc_panels::wrap_ansi(line, room, false)).map(|text| (text, dim)).filter(|_| !reason.is_empty()));
    for (index, (text, style)) in rows.enumerate() {
        let gutter = match (index, row.under_tool) {
            (0, true) => Span::styled("  \u{23bf} \u{a0}", dim),
            (0, false) => Span::styled("\u{2237} ", Style::default().fg(colour)),
            (_, under) => Span::raw(" ".repeat(if under { 5 } else { 2 })),
        };
        out.push(Line::from(vec![gutter, Span::styled(text, style)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    #[test]
    fn hook_outcomes_draw_in_their_colour_with_the_reason_under_them() {
        let theme = Theme::for_name("dark");
        let failed = outcome(&json!({"type": "hook_non_blocking_error", "hookName": "UserPromptSubmit", "hookEvent": "UserPromptSubmit", "stderr": "boom\nmore", "stdout": ""})).unwrap();
        let lines = lines(&failed, 80, false, &theme);
        assert_eq!(text(&lines), vec!["", "\u{2237} UserPromptSubmit hook failed", "  boom"]);
        assert_eq!(lines[1].spans[0].style.fg, Some(theme.error));
        assert_eq!(lines[1].spans[1].style.fg, Some(theme.error));
        assert!(lines[1].spans[1].style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(lines[2].spans[1].style, theme.dim_style());

        let blocked = outcome(&json!({"type": "hook_blocking_error", "hookName": "UserPromptSubmit", "hookEvent": "UserPromptSubmit", "blockingError": {"blockingError": " no secrets \n"}})).unwrap();
        assert_eq!(text(&super::lines(&blocked, 80, false, &theme))[1..], ["\u{2237} UserPromptSubmit hook reported a problem", "  no secrets"]);

        let stopped = outcome(&json!({"type": "hook_stopped_continuation", "hookName": "PostToolUse", "hookEvent": "PostToolUse", "message": "Build broke"})).unwrap();
        let lines = super::lines(&stopped, 80, false, &theme);
        assert_eq!(text(&lines)[1..], ["\u{2237} PostToolUse hook stopped MikMik", "  Build broke"]);
        assert_eq!(lines[1].spans[0].style.fg, Some(theme.warning));

        let under = outcome(&json!({"type": "hook_stopped_continuation", "hookName": "PreToolUse:Bash", "hookEvent": "PreToolUse", "message": "No"})).unwrap();
        let lines = super::lines(&under, 80, false, &theme);
        assert_eq!(text(&lines), vec!["  \u{23bf} \u{a0}PreToolUse:Bash hook stopped MikMik", "     No"]);
        assert_eq!(lines[0].spans[1].style.fg, Some(theme.warning));

        let timed = outcome(&json!({"type": "hook_cancelled", "hookName": "UserPromptSubmit", "hookEvent": "UserPromptSubmit", "command": "slow.sh", "timedOut": true, "timeoutMs": 500})).unwrap();
        assert_eq!(timed.headline, "UserPromptSubmit hook [slow.sh] timed out after 500ms");
        assert_eq!(timed.reason, "Its output was discarded. Raise the hook's \"timeout\" to allow more time.");
        assert!(outcome(&json!({"type": "hook_stopped_continuation", "hookName": "Stop", "hookEvent": "Stop", "message": "x"})).is_none());
    }

    #[test]
    fn a_reason_is_its_first_line_unless_that_only_points_at_a_place() {
        assert_eq!(reason("  \n", "out line\nsecond", false), "out line");
        assert_eq!(reason("Traceback (most recent call last):\n  File \"x.py\", line 3\nValueError: bad", "", false), "ValueError: bad");
        assert_eq!(reason("bad\n\nExpected schema:\n{}", "", true), "bad");
        assert_eq!(reason(&"x".repeat(250), "", false), format!("{}\u{2026}", "x".repeat(200)));
        let missing = outcome(&json!({"type": "hook_non_blocking_error", "hookName": "PreToolUse:Bash", "hookEvent": "PreToolUse", "exitCode": 127, "stderr": "sh: nope: not found"})).unwrap();
        assert_eq!(missing.reason, format!("sh: nope: not found {MISSING_PROGRAM}"));
        assert!(missing.under_tool);
    }
}
