//! The rows of the calls that a running script makes.

pub(super) fn script_call_rows(calls: &[crate::code_mode::LiveCall], cwd: &std::path::Path, width: usize, bullet_on: bool, still: bool, theme: &super::markdown::Theme) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::style::{Modifier, Style};
    use ratatui::text::{Line, Span};
    let mut lines = Vec::new();
    for call in calls {
        let summary = super::tool_header_summary(&call.name, &call.input, cwd);
        let summary = summary.split('\n').next().unwrap_or("");
        let running = call.executing && !call.finished;
        let bullet = if !running {
            Span::styled("⏺", Style::default().fg(theme.success))
        } else if still {
            Span::styled("⏺", Style::default().fg(theme.text))
        } else {
            Span::styled(if bullet_on { "⏺" } else { " " }, Style::default().fg(theme.success).add_modifier(Modifier::DIM))
        };
        let mut header = vec![bullet, Span::raw(" "), Span::styled(super::tool_display_name(&call.name, &call.input), Style::default().add_modifier(Modifier::BOLD))];
        if !summary.is_empty() {
            header.push(Span::raw(format!("({summary})")));
        }
        lines.push(Line::from(""));
        lines.extend(super::wrap_styled(header, width, width.saturating_sub(6), "", "      ", theme));
        if running {
            lines.push(Line::from(Span::styled("  ⎿ \u{a0}Running…", theme.dim_style())));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use crate::tui::fold::{FoldAcc, FoldCall};

    fn row_text(acc: &FoldAcc, active: bool, hint: Option<&str>) -> Vec<String> {
        let theme = super::super::markdown::Theme::for_name("dark");
        let clock = super::super::group_clock::GroupClock::default();
        let git = super::super::git_clauses::GitClauses::default();
        super::super::collapsed_tools_line(acc, 0, active, false, 0, 0, 0, hint, None, &clock, &git, true, true, &theme, 120)
            .iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).collect()
    }

    #[test]
    fn settled_fold_appends_error_colored_failed_count() {
        let mut acc = FoldAcc::default();
        acc.push(FoldCall::Path("a.rs".into()));
        acc.push(FoldCall::Shell);
        let theme = super::super::markdown::Theme::for_name("dark");
        let clock = super::super::group_clock::GroupClock::default();
        let git = super::super::git_clauses::GitClauses::default();
        let settled = super::super::collapsed_tools_line(&acc, 0, false, true, 2, 0, 0, None, None, &clock, &git, true, true, &theme, 120);
        let text: String = settled[0].spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text.trim(), "Read 1 file, ran 1 shell command · 2 failed");
        let failed_span = settled[0].spans.iter().find(|span| span.content.as_ref() == "2 failed").expect("failed span");
        assert_eq!(failed_span.style.fg, Some(theme.error));
        let live = super::super::collapsed_tools_line(&acc, 0, true, true, 2, 0, 0, None, None, &clock, &git, true, true, &theme, 120);
        let live_text: String = live[0].spans.iter().map(|span| span.content.as_ref()).collect();
        assert!(!live_text.contains("failed"), "live row hides settled failed count: {live_text}");
    }

    #[test]
    fn a_running_script_works_under_the_row_and_counts_nothing() {
        let mut acc = FoldAcc::default();
        acc.push(super::super::fold_call("REPL", &serde_json::json!({"code": "1"}), false).expect("a script folds"));
        assert!(acc.counts_nothing());
        assert!(!acc.working());
        acc.work();
        assert_eq!(row_text(&acc, true, Some("$ npm test")), ["⏺ Working… ", "  ⎿  $ npm test"]);
        acc.push(FoldCall::Path("/a".into()));
        assert_eq!(row_text(&acc, true, None), ["⏺ Reading 1 file… "]);
    }

    #[test]
    fn an_absorbed_call_leaves_the_row_as_it_was() {
        let mut plain = FoldAcc::default();
        plain.push(FoldCall::Path("/a".into()));
        let mut with_poll = FoldAcc::default();
        with_poll.push(FoldCall::Path("/a".into()));
        with_poll.push(FoldCall::Absorbed);
        assert_eq!(row_text(&with_poll, false, None), row_text(&plain, false, None));
        let mut alone = FoldAcc::default();
        alone.push(FoldCall::Absorbed);
        assert!(alone.counts_nothing() && !alone.working());
    }

    #[test]
    fn a_script_call_names_what_it_does() {
        let call = |name: &str, input: serde_json::Value| crate::code_mode::LiveCall {
            id: "toolu_x-0".into(), name: name.into(), input, executing: true, started: std::time::Instant::now(), finished: false,
        };
        let cwd = std::path::Path::new("/repo");
        let hint = |name: &str, input: serde_json::Value| super::super::script_call_hint(&call(name, input), cwd);
        assert_eq!(hint("Bash", serde_json::json!({"command": "npm test"})).as_deref(), Some("$ npm test"));
        assert_eq!(hint("Bash", serde_json::json!({"command": "grep -r x ."})), None);
        assert_eq!(hint("Read", serde_json::json!({"file_path": "/repo/src/a.rs"})).as_deref(), Some("src/a.rs"));
        assert_eq!(hint("Write", serde_json::json!({"file_path": "/repo/b.txt", "content": "x"})).as_deref(), Some("Write(b.txt)"));
    }

    #[test]
    fn a_running_scripts_calls_draw_as_their_own_rows_in_the_transcript() {
        let theme = super::super::markdown::Theme::for_name("dark");
        let call = |name: &str, input: serde_json::Value, executing: bool, finished: bool| crate::code_mode::LiveCall {
            id: format!("toolu_x-{name}"), name: name.into(), input, executing, started: std::time::Instant::now(), finished,
        };
        let calls = [
            call("Bash", serde_json::json!({"command": "npm test"}), true, false),
            call("Read", serde_json::json!({"file_path": "/repo/src/a.rs"}), false, false),
            call("Glob", serde_json::json!({"pattern": "*.rs"}), true, true),
        ];
        let lines = super::script_call_rows(&calls, std::path::Path::new("/repo"), 80, true, false, &theme);
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(text[..5], ["", "⏺ Bash(npm test)", "  ⎿ \u{a0}Running…", "", "⏺ Read(src/a.rs)"]);
        assert_eq!(text.len(), 7, "an answered call draws no status line: {text:?}");
        assert!(text[6].starts_with("⏺ Glob("), "{text:?}");
        let bullet = |row: usize| lines[row].spans[0].style;
        assert!(bullet(1).add_modifier.contains(ratatui::style::Modifier::DIM), "in progress");
        assert!(!bullet(4).add_modifier.contains(ratatui::style::Modifier::DIM), "resolved");
        assert_eq!(bullet(4).fg, Some(theme.success));
        assert_eq!(bullet(6).fg, Some(theme.success), "answered");
        let off = super::script_call_rows(&calls[..1], std::path::Path::new("/repo"), 80, false, false, &theme);
        assert_eq!(off[1].spans[0].content, " ", "a blinking bullet's off phase");
        let still = super::script_call_rows(&calls[..1], std::path::Path::new("/repo"), 80, false, true, &theme);
        assert_eq!(still[1].spans[0].content, "⏺", "reduced motion never blinks");
        assert_eq!(still[1].spans[0].style.fg, Some(theme.text));
        assert!(!still[1].spans[0].style.add_modifier.contains(ratatui::style::Modifier::DIM));
    }
}
